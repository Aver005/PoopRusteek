//! Отложенное удаление временных сессий: «создал и сразу удалил» — признак скрипта.
//! Пачка уходит через [`DELAY`] после последней сдачи, по одной с шагом [`SPACING`].

use super::DeepseekProvider;
use crate::debug_log;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::time::Instant;

const DELAY: Duration = Duration::from_secs(5 * 60);
/// Дольше пачка не копится, даже если сдачи идут без перерыва (`/serve`).
const MAX_HOLD: Duration = Duration::from_secs(15 * 60);
const SPACING: Duration = Duration::from_secs(3);

struct Pending {
    id: String,
    provider: Arc<DeepseekProvider>,
}

struct Queue<T> {
    pending: Vec<T>,
    /// Когда разбирать пачку; каждая новая сдача отодвигает срок.
    due: Option<Instant>,
    /// Первая сдача текущей пачки.
    since: Option<Instant>,
}

impl<T> Default for Queue<T> {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            due: None,
            since: None,
        }
    }
}

impl<T> Queue<T> {
    fn push(&mut self, item: T, now: Instant) {
        self.pending.push(item);
        let since = *self.since.get_or_insert(now);
        self.due = Some((now + DELAY).min(since + MAX_HOLD));
    }

    /// Вся пачка, если срок настал; `Err` — сколько ещё ждать.
    fn take_due(&mut self, now: Instant) -> Result<Vec<T>, Option<Instant>> {
        match self.due {
            Some(due) if now >= due => Ok(self.take_all()),
            other => Err(other),
        }
    }

    fn take_all(&mut self) -> Vec<T> {
        self.due = None;
        self.since = None;
        std::mem::take(&mut self.pending)
    }
}

#[derive(Default)]
struct Shared {
    queue: Queue<Pending>,
    worker: Option<tokio::task::JoinHandle<()>>,
}

static SHARED: LazyLock<Mutex<Shared>> = LazyLock::new(Mutex::default);

/// Сдать сессию на удаление. Без рантайма tokio она ждёт [`flush`].
pub(super) fn enqueue(id: String, provider: Arc<DeepseekProvider>) {
    let Ok(mut shared) = SHARED.lock() else {
        return;
    };
    debug_log::log("session.discard.queued", format!("id={id}"));
    shared.queue.push(Pending { id, provider }, Instant::now());
    let running = shared.worker.as_ref().is_some_and(|w| !w.is_finished());
    if !running && let Ok(runtime) = tokio::runtime::Handle::try_current() {
        shared.worker = Some(runtime.spawn(work()));
    }
}

/// Удалить всё отложенное сейчас: на выходе из процесса ждать некому.
pub async fn flush() {
    let batch = match SHARED.lock() {
        Ok(mut shared) => shared.queue.take_all(),
        Err(_) => return,
    };
    delete_all(batch, Duration::ZERO).await;
}

async fn work() {
    loop {
        let step = {
            let Ok(mut shared) = SHARED.lock() else {
                return;
            };
            match shared.queue.take_due(Instant::now()) {
                Ok(batch) => Ok(batch),
                Err(Some(due)) => Err(due),
                // Под тем же замком, что и проверка в `enqueue`: новая сдача запустит новый цикл.
                Err(None) => {
                    shared.worker = None;
                    return;
                }
            }
        };
        match step {
            Ok(batch) => delete_all(batch, SPACING).await,
            Err(due) => tokio::time::sleep_until(due).await,
        }
    }
}

async fn delete_all(batch: Vec<Pending>, spacing: Duration) {
    for (index, item) in batch.into_iter().enumerate() {
        if index > 0 && !spacing.is_zero() {
            tokio::time::sleep(spacing).await;
        }
        match item.provider.delete_remote_session(&item.id).await {
            Ok(()) => debug_log::log("session.discard", format!("deleted {}", item.id)),
            Err(error) => debug_log::log(
                "session.discard.failed",
                format!("id={} error={error}", item.id),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_due_before_the_delay() {
        let start = Instant::now();
        let mut queue = Queue::default();
        queue.push("a", start);
        assert_eq!(queue.take_due(start + DELAY / 2), Err(Some(start + DELAY)));
        assert_eq!(queue.take_due(start + DELAY), Ok(vec!["a"]));
        assert_eq!(queue.take_due(start + DELAY * 2), Err(None));
    }

    /// Пачка копится, пока сдачи идут чаще [`DELAY`].
    #[test]
    fn a_new_session_postpones_the_whole_batch() {
        let start = Instant::now();
        let mut queue = Queue::default();
        queue.push("a", start);
        queue.push("b", start + DELAY / 2);
        assert!(queue.take_due(start + DELAY).is_err());
        assert_eq!(
            queue.take_due(start + DELAY / 2 + DELAY),
            Ok(vec!["a", "b"])
        );
    }

    #[test]
    fn a_steady_stream_of_sessions_still_flushes() {
        let start = Instant::now();
        let mut queue = Queue::default();
        let step = DELAY / 2;
        let mut now = start;
        while now < start + MAX_HOLD {
            queue.push(0, now);
            now += step;
        }
        assert_eq!(queue.due, Some(start + MAX_HOLD));
    }
}

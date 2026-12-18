//! Сторож тишины: ход, который долго вызывает инструменты молча, просят отчитаться,
//! а оставленные без ответа просьбы останавливают его.

/// Шагов с вызовами без единого слова модели до просьбы отчитаться.
pub(super) const SILENT_STEPS: usize = 100;

/// Столько просьб подряд без ответа — и ход останавливается.
const NUDGES_BEFORE_STOP: usize = 3;

pub(super) enum Silence {
    Fine,
    /// Попросить отчёт: модель молчит столько шагов.
    Nudge(usize),
    /// Просьбы не помогли: ход останавливается.
    Stop(usize),
}

#[derive(Default)]
pub(super) struct SilenceGuard {
    silent: usize,
}

impl SilenceGuard {
    /// Отметить шаг с вызовами; `spoke` — модель написала в нём хоть что-то.
    pub(super) fn step(&mut self, spoke: bool) -> Silence {
        if spoke {
            self.silent = 0;
            return Silence::Fine;
        }
        self.silent += 1;
        if !self.silent.is_multiple_of(SILENT_STEPS) {
            Silence::Fine
        } else if self.silent >= SILENT_STEPS * NUDGES_BEFORE_STOP {
            Silence::Stop(self.silent)
        } else {
            Silence::Nudge(self.silent)
        }
    }
}

/// Просьба к модели: отчёт и следующий шаг в одном сообщении, чтобы ход не кончился ответом.
pub(super) fn nudge_message(steps: usize) -> String {
    format!(
        "You have made {steps} tool calls in a row without writing a word. In your next message, \
        first write 2–3 sentences: what is done, what is left, and what you do next — then continue \
        with the next tool call in the same message. If you keep reading the same files, stop: \
        their contents are already above, so write the change or the answer."
    )
}

pub(super) fn stop_reason(steps: usize) -> String {
    format!(
        "Stopped: the model made {steps} tool calls without a single word and ignored \
        {NUDGES_BEFORE_STOP} requests for a status, so the turn was most likely going in circles."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_is_nudged_every_hundred_steps_and_stopped_after_three() {
        let mut guard = SilenceGuard::default();
        let mut nudges = Vec::new();
        let mut stopped = None;
        for step in 1..=SILENT_STEPS * NUDGES_BEFORE_STOP {
            match guard.step(false) {
                Silence::Fine => {}
                Silence::Nudge(n) => nudges.push(n),
                Silence::Stop(n) => stopped = Some((step, n)),
            }
        }
        assert_eq!(nudges, [SILENT_STEPS, SILENT_STEPS * 2]);
        assert_eq!(stopped, Some((SILENT_STEPS * 3, SILENT_STEPS * 3)));
    }

    #[test]
    fn a_word_from_the_model_starts_the_count_over() {
        let mut guard = SilenceGuard::default();
        for _ in 0..SILENT_STEPS - 1 {
            assert!(matches!(guard.step(false), Silence::Fine));
        }
        assert!(matches!(guard.step(true), Silence::Fine));
        for _ in 0..SILENT_STEPS - 1 {
            assert!(matches!(guard.step(false), Silence::Fine));
        }
        assert!(matches!(guard.step(false), Silence::Nudge(SILENT_STEPS)));
    }
}

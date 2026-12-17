//! Generation status and last-turn stats.
//!
//! While the agent is streaming a reply the TUI shows a spinner, elapsed time
//! and, once finished, the token count / duration / model of the last turn.
//! These eight fields were scattered across the `AppState` god-object (several
//! of them read only by the renderer); grouping them here keeps the
//! generation lifecycle in one place.

use std::time::Instant;

/// Live generation status plus stats from the most recent completed turn.
#[derive(Default)]
pub struct GenerationState {
    /// Whether the agent is currently streaming a reply.
    pub active: bool,
    /// When the current generation started, for the elapsed-time display.
    pub start_time: Option<Instant>,
    /// Spinner animation counter, advanced on each tick while `active`.
    pub animation_tick: u64,
    /// Token count of the last completed turn.
    pub last_tokens: u32,
    /// Wall-clock duration of the last completed turn, in seconds.
    pub last_duration_secs: f64,
    /// Model that produced the last turn.
    pub last_model: String,
    /// Status string of the last assistant message (e.g. finish reason).
    pub last_status: Option<String>,
    /// Токены и секунды потока закрытых шагов хода.
    streamed: Speed,
    /// То же для шага, который сейчас идёт.
    step: Speed,
}

#[derive(Default, Clone, Copy)]
struct Speed {
    tokens: u32,
    secs: f64,
}

/// Меньше секунды потока — скорость ещё шум, её не показываем.
const MIN_SPEED_SECS: f64 = 1.0;

impl GenerationState {
    /// Mark a generation as started and begin the elapsed timer. The caller
    /// passes `now` (rather than reading the clock here) so the timer logic is
    /// testable.
    pub fn begin(&mut self, now: Instant) {
        self.active = true;
        self.start_time = Some(now);
        self.streamed = Speed::default();
        self.step = Speed::default();
    }

    /// Новое показание потока шага; закрытый шаг уходит в итог хода.
    pub fn record_speed(&mut self, tokens: u32, secs: f64, finished: bool) {
        if finished {
            self.streamed.tokens = self.streamed.tokens.saturating_add(tokens);
            self.streamed.secs += secs.max(0.0);
            self.step = Speed::default();
        } else {
            self.step = Speed { tokens, secs };
        }
    }

    /// Сколько токенов модель выдала за ход.
    pub fn streamed_tokens(&self) -> u32 {
        self.streamed.tokens.saturating_add(self.step.tokens)
    }

    /// Скорость вывода модели: токены на секунды потока, без ожидания инструментов.
    pub fn tokens_per_sec(&self) -> f64 {
        let secs = self.streamed.secs + self.step.secs;
        if secs < MIN_SPEED_SECS {
            return 0.0;
        }
        f64::from(self.streamed_tokens()) / secs
    }

    /// Take the elapsed seconds since [`begin`](Self::begin), clearing the
    /// timer. Returns `None` if no generation was in progress.
    pub fn take_elapsed(&mut self) -> Option<f64> {
        self.start_time
            .take()
            .map(|start| start.elapsed().as_secs_f64())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn begin_marks_active_and_starts_timer() {
        let mut g = GenerationState::default();
        g.begin(Instant::now());
        assert!(g.active);
        assert!(g.start_time.is_some());
    }

    #[test]
    fn take_elapsed_returns_and_clears() {
        let mut g = GenerationState::default();
        assert_eq!(g.take_elapsed(), None); // nothing in progress

        g.begin(Instant::now());
        let elapsed = g.take_elapsed();
        assert!(elapsed.is_some_and(|e| e >= 0.0));
        assert!(g.start_time.is_none()); // timer cleared

        assert_eq!(g.take_elapsed(), None); // idempotent once taken
    }

    /// 80 t/s в потоке остаются 80 t/s, сколько бы ни работали команды между шагами.
    #[test]
    fn speed_counts_stream_time_only_and_sums_the_steps() {
        let mut g = GenerationState::default();
        g.begin(Instant::now());
        g.record_speed(40, 0.5, false);
        assert_eq!(g.tokens_per_sec(), 0.0, "under a second is noise");
        g.record_speed(160, 2.0, true);
        g.record_speed(80, 1.0, false);
        assert_eq!(g.streamed_tokens(), 240);
        assert!((g.tokens_per_sec() - 80.0).abs() < 1e-9);
        g.begin(Instant::now());
        assert_eq!(g.streamed_tokens(), 0, "a new turn starts from zero");
    }
}

//! Сторож повторов. Тот же вызов с тем же ответом подряд третий раз не исполняется;
//! один и тот же ответ на разные вызовы подряд получает пометку «прогресса нет».

/// Сколько одинаковых ответов подряд терпим, прежде чем вмешаться.
const SAME_RESULTS_ALLOWED: usize = 2;

/// Столько отказов подряд — и ход останавливается: модель объяснений не слышит.
const REFUSALS_BEFORE_STOP: usize = 5;

/// Последний вызов хода, его ответ и длина серий одинаковых ответов.
#[derive(Default)]
pub(super) struct RepeatGuard {
    last_call: Option<String>,
    last_result: Option<String>,
    /// Тот же вызов и тот же ответ подряд.
    same_call: usize,
    /// Тот же ответ подряд, вызовы могут отличаться.
    same_result: usize,
    /// Отказы подряд, без единого исполненного вызова между ними.
    refusals: usize,
}

impl RepeatGuard {
    /// `Some(n)`, если вызов уже `n` раз подряд дал один ответ и исполнять его снова незачем.
    pub(super) fn refuses(&self, name: &str, arguments: &serde_json::Value) -> Option<usize> {
        (self.same_call >= SAME_RESULTS_ALLOWED
            && self.last_call.as_deref() == Some(call_key(name, arguments).as_str()))
        .then_some(self.same_call)
    }

    /// Отметить отказ: модель прислала вызов, который ей уже не исполнили.
    pub(super) fn note_refusal(&mut self) {
        self.refusals += 1;
    }

    /// Ход пора остановить: отказы подряд модель не останавливают.
    pub(super) fn stuck(&self) -> bool {
        self.refusals >= REFUSALS_BEFORE_STOP
    }

    /// Запомнить исполненный вызов. `Some(n)` — ответ тот же, что у `n - 1` вызовов
    /// перед ним, хотя аргументы менялись: модель топчется на месте.
    pub(super) fn record(
        &mut self,
        name: &str,
        arguments: &serde_json::Value,
        result: &str,
    ) -> Option<usize> {
        self.refusals = 0;
        let key = call_key(name, arguments);
        let same_result = self.last_result.as_deref() == Some(result);
        let same_call = same_result && self.last_call.as_deref() == Some(key.as_str());
        self.same_call = if same_call { self.same_call + 1 } else { 1 };
        self.same_result = if same_result { self.same_result + 1 } else { 1 };
        self.last_call = Some(key);
        self.last_result = Some(result.to_owned());
        (self.same_result > SAME_RESULTS_ALLOWED).then_some(self.same_result)
    }
}

fn call_key(name: &str, arguments: &serde_json::Value) -> String {
    format!("{name}\u{0}{arguments}")
}

/// `tool_result` отказанного повтора: модель должна понять, что ответ уже у неё.
pub(super) fn refusal_message(name: &str, times: usize) -> String {
    format!(
        "Not run: `{name}` with these exact arguments already ran {times} times in a row and \
        returned the same result each time. Use that result, or change the arguments or the approach."
    )
}

/// Пометка к ответу, который повторился при других аргументах.
pub(super) fn no_progress_note(times: usize) -> String {
    format!(
        "\n\n[Note: the last {times} tool calls all returned exactly this output. Varying the \
        same search is not making progress — step back and try a different approach.]"
    )
}

/// Причина остановки хода, который застрял на отказанных повторах.
pub(super) fn stuck_message() -> String {
    format!(
        "Stopped: the model sent {REFUSALS_BEFORE_STOP} tool calls in a row that had already been refused         as exact repeats, so the turn was going nowhere."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_third_identical_call_with_the_same_result_is_refused() {
        let mut guard = RepeatGuard::default();
        let args = json!({"command": "ls"});
        assert_eq!(guard.refuses("bash", &args), None);
        guard.record("bash", &args, "a b");
        assert_eq!(guard.refuses("bash", &args), None);
        guard.record("bash", &args, "a b");
        assert_eq!(guard.refuses("bash", &args), Some(2));
    }

    #[test]
    fn a_changing_result_keeps_the_call_allowed() {
        let mut guard = RepeatGuard::default();
        let args = json!({"command": "cat build.log"});
        guard.record("bash", &args, "building");
        guard.record("bash", &args, "building 50%");
        assert_eq!(guard.record("bash", &args, "done"), None);
        assert_eq!(guard.refuses("bash", &args), None);
    }

    #[test]
    fn another_call_in_between_resets_the_count() {
        let mut guard = RepeatGuard::default();
        let args = json!({"path": "a.rs"});
        guard.record("read_file", &args, "x");
        guard.record("read_file", &args, "x");
        guard.record("edit", &json!({"path": "a.rs"}), "ok");
        assert_eq!(guard.refuses("read_file", &args), None);
        assert_eq!(guard.refuses("edit", &json!({"path": "b.rs"})), None);
    }

    #[test]
    fn the_same_output_from_varied_calls_is_flagged_from_the_third() {
        let mut guard = RepeatGuard::default();
        assert_eq!(
            guard.record("bash", &json!({"command": "grep a"}), "i=1 j=-1"),
            None
        );
        assert_eq!(
            guard.record("bash", &json!({"command": "grep b"}), "i=1 j=-1"),
            None
        );
        assert_eq!(
            guard.record("bash", &json!({"command": "grep c"}), "i=1 j=-1"),
            Some(3)
        );
        assert_eq!(guard.refuses("bash", &json!({"command": "grep d"})), None);
    }

    #[test]
    fn repeated_refusals_stop_the_turn_and_a_real_call_resets_them() {
        let mut guard = RepeatGuard::default();
        for _ in 0..REFUSALS_BEFORE_STOP - 1 {
            guard.note_refusal();
        }
        assert!(!guard.stuck());
        guard.record("bash", &json!({"command": "ls"}), "a");
        guard.note_refusal();
        assert!(!guard.stuck());
        for _ in 0..REFUSALS_BEFORE_STOP {
            guard.note_refusal();
        }
        assert!(guard.stuck());
    }

    #[test]
    fn the_messages_name_the_tool_and_the_count() {
        let text = refusal_message("powershell", 2);
        assert!(text.contains("`powershell`") && text.contains("2 times"));
        assert!(no_progress_note(4).contains("last 4 tool calls"));
    }
}

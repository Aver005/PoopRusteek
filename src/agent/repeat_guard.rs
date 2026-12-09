//! Сторож повторов: тот же вызов с тем же ответом подряд третий раз не исполняется.
//! Локальная модель на длинном контексте застревала на одной команде сотню шагов.

/// Сколько одинаковых ответов подряд терпим, прежде чем отказать следующему такому же вызову.
const SAME_RESULTS_ALLOWED: usize = 2;

/// Последний вызов хода и сколько раз подряд он вернул один и тот же ответ.
#[derive(Default)]
pub(super) struct RepeatGuard {
    last_call: Option<String>,
    last_result: Option<String>,
    streak: usize,
}

impl RepeatGuard {
    /// `Some(n)`, если вызов уже `n` раз подряд дал один ответ и исполнять его снова незачем.
    pub(super) fn refuses(&self, name: &str, arguments: &serde_json::Value) -> Option<usize> {
        (self.streak >= SAME_RESULTS_ALLOWED
            && self.last_call.as_deref() == Some(call_key(name, arguments).as_str()))
        .then_some(self.streak)
    }

    /// Запомнить исполненный вызов. Другой вызов или другой ответ начинают счёт заново.
    pub(super) fn record(&mut self, name: &str, arguments: &serde_json::Value, result: &str) {
        let key = call_key(name, arguments);
        let same = self.last_call.as_deref() == Some(key.as_str())
            && self.last_result.as_deref() == Some(result);
        self.streak = if same { self.streak + 1 } else { 1 };
        self.last_call = Some(key);
        self.last_result = Some(result.to_owned());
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
        guard.record("bash", &args, "done");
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
    fn the_refusal_names_the_tool_and_the_count() {
        let text = refusal_message("powershell", 2);
        assert!(text.contains("`powershell`") && text.contains("2 times"));
    }
}

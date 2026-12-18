//! Сторож повторов. Вызов, продолжающий цикл из тех же вызовов с теми же ответами
//! (A, A или A, B, A, B), не исполняется; одинаковый ответ на разные вызовы получает пометку.

use std::collections::VecDeque;

/// Сколько раз цикл может пройти целиком, прежде чем следующий его вызов отказан.
const CYCLE_REPEATS: usize = 2;

/// Самый длинный цикл, который сторож узнаёт.
const MAX_PERIOD: usize = 4;

/// Сколько одинаковых ответов на разные вызовы подряд терпим без пометки.
const SAME_RESULTS_ALLOWED: usize = 2;

/// Столько отказов подряд — и ход останавливается: модель объяснений не слышит.
const REFUSALS_BEFORE_STOP: usize = 5;

/// Вызов и отпечаток его ответа.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Step {
    call: String,
    result: u64,
}

/// Отказ повтору: сколько раз прошёл цикл, его длина и шаг, которым отказ встаёт в историю.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Refusal {
    pub times: usize,
    pub period: usize,
    step: Step,
}

/// Последние вызовы хода и длина серии одинаковых ответов.
#[derive(Default)]
pub(super) struct RepeatGuard {
    history: VecDeque<Step>,
    last_result: Option<u64>,
    /// Тот же ответ подряд, вызовы могут отличаться.
    same_result: usize,
    /// Отказы подряд, без единого исполненного вызова между ними.
    refusals: usize,
}

impl RepeatGuard {
    /// `Some`, если вызов продолжает цикл, который уже прошёл `CYCLE_REPEATS` раз с теми же ответами.
    pub(super) fn refuses(&self, name: &str, arguments: &serde_json::Value) -> Option<Refusal> {
        let call = call_key(name, arguments);
        let steps: Vec<&Step> = self.history.iter().collect();
        (1..=MAX_PERIOD).find_map(|period| {
            let span = period * CYCLE_REPEATS;
            if steps.len() < span {
                return None;
            }
            let tail = &steps[steps.len() - span..];
            let periodic = (period..span).all(|i| tail[i] == tail[i - period]);
            let next = tail[span - period];
            (periodic && next.call == call).then(|| Refusal {
                times: CYCLE_REPEATS,
                period,
                step: next.clone(),
            })
        })
    }

    /// Отказанный вызов встаёт в историю как исполненный: цикл, который модель не
    /// разорвала, остаётся циклом и доводит ход до остановки.
    pub(super) fn note_refusal(&mut self, refusal: Refusal) {
        self.refusals += 1;
        self.push(refusal.step);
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
        let result = fingerprint(result);
        let same_result = self.last_result == Some(result);
        self.same_result = if same_result { self.same_result + 1 } else { 1 };
        self.last_result = Some(result);
        self.push(Step {
            call: call_key(name, arguments),
            result,
        });
        (self.same_result > SAME_RESULTS_ALLOWED).then_some(self.same_result)
    }

    fn push(&mut self, step: Step) {
        if self.history.len() == MAX_PERIOD * CYCLE_REPEATS {
            self.history.pop_front();
        }
        self.history.push_back(step);
    }
}

fn call_key(name: &str, arguments: &serde_json::Value) -> String {
    format!("{name}\u{0}{arguments}")
}

fn fingerprint(result: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    result.hash(&mut hasher);
    hasher.finish()
}

/// `tool_result` отказанного повтора: модель должна понять, что ответ уже у неё.
pub(super) fn refusal_message(name: &str, refusal: &Refusal) -> String {
    if refusal.period == 1 {
        return format!(
            "Not run: `{name}` with these exact arguments already ran {} times in a row and \
            returned the same result each time. Use that result, or change the arguments or the approach.",
            refusal.times
        );
    }
    format!(
        "Not run: you are going in a circle — the same {} tool calls with the same results \
        have already repeated {} times, and `{name}` is the next one. Their results are above: \
        use them and move on (write the change, or answer), or try a different approach.",
        refusal.period, refusal.times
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
        let refusal = guard.refuses("bash", &args).expect("refused");
        assert_eq!((refusal.times, refusal.period), (2, 1));
    }

    /// Петля сессии 2026-12-18: два чтения по очереди 639 раз. Пятый вызов отказан,
    /// а модель, продолжающая круг, останавливает ход отказами.
    #[test]
    fn an_alternating_pair_is_a_cycle_and_ends_the_turn() {
        let mut guard = RepeatGuard::default();
        let a = json!({"command": "sed -n 1,60p browser.rs"});
        let b = json!({"command": "sed -n 1,60p paste.rs"});
        for _ in 0..2 {
            assert!(guard.refuses("bash", &a).is_none());
            guard.record("bash", &a, "browser");
            assert!(guard.refuses("bash", &b).is_none());
            guard.record("bash", &b, "paste");
        }
        let mut refused = 0;
        for args in [&a, &b, &a, &b, &a] {
            let refusal = guard.refuses("bash", args).expect("the cycle goes on");
            assert_eq!(refusal.period, 2);
            guard.note_refusal(refusal);
            refused += 1;
        }
        assert_eq!(refused, REFUSALS_BEFORE_STOP);
        assert!(guard.stuck());
    }

    /// Цикл, в котором ответ меняется (сборка после правки), — работа, а не петля.
    #[test]
    fn a_cycle_with_a_changing_result_is_allowed() {
        let mut guard = RepeatGuard::default();
        let build = json!({"command": "cargo build"});
        let read = json!({"path": "a.rs"});
        for result in ["error 1", "error 2"] {
            guard.record("bash", &build, result);
            guard.record("read_file", &read, "a");
        }
        assert!(guard.refuses("bash", &build).is_none());
    }

    #[test]
    fn a_cycle_of_three_is_caught_and_a_break_resets_it() {
        let mut guard = RepeatGuard::default();
        let calls = [json!({"p": 1}), json!({"p": 2}), json!({"p": 3})];
        for _ in 0..2 {
            for (i, args) in calls.iter().enumerate() {
                guard.record("read_file", args, &i.to_string());
            }
        }
        assert_eq!(
            guard.refuses("read_file", &calls[0]).map(|r| r.period),
            Some(3)
        );
        assert!(
            guard.refuses("read_file", &calls[1]).is_none(),
            "not the next one"
        );
        guard.record("edit", &json!({"path": "x"}), "ok");
        assert!(guard.refuses("read_file", &calls[0]).is_none());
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
        let refusal = || Refusal {
            times: 2,
            period: 1,
            step: Step {
                call: "x".to_string(),
                result: 0,
            },
        };
        for _ in 0..REFUSALS_BEFORE_STOP - 1 {
            guard.note_refusal(refusal());
        }
        assert!(!guard.stuck());
        guard.record("bash", &json!({"command": "ls"}), "a");
        guard.note_refusal(refusal());
        assert!(!guard.stuck());
        for _ in 0..REFUSALS_BEFORE_STOP {
            guard.note_refusal(refusal());
        }
        assert!(guard.stuck());
    }

    #[test]
    fn the_messages_name_the_tool_and_the_count() {
        let step = Step {
            call: String::new(),
            result: 0,
        };
        let once = Refusal {
            times: 2,
            period: 1,
            step: step.clone(),
        };
        let text = refusal_message("powershell", &once);
        assert!(text.contains("`powershell`") && text.contains("2 times"));
        let cycle = Refusal {
            times: 2,
            period: 2,
            step,
        };
        assert!(refusal_message("bash", &cycle).contains("going in a circle"));
        assert!(no_progress_note(4).contains("last 4 tool calls"));
    }
}

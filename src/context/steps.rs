//! Rung 3 inside one turn: old steps of a long autonomous turn are folded into
//! a summary. `/compact` cuts on turn boundaries and never helps a single
//! `exec` turn; this cuts on step boundaries instead.
//!
//! The span is named by two tool-call ids, not indices: the loop's copy of the
//! history and the app's copy differ (retries, UI notes), the ids do not.

use crate::context::budget::budget_tokens;
use crate::context::compact::SUMMARY_PREFIX;
use crate::context::summary;
use crate::provider::{ChatMessage, CompletionRequest, LLMProvider, Role};
use std::ops::Range;
use std::sync::Arc;

/// Same ceiling as `/compact`: a reasoning model left unbounded returns no text.
const SUMMARY_MAX_TOKENS: u32 = 4_096;

/// Folded steps: from the step holding `first_id` to the one holding `last_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepSpan {
    pub first_id: String,
    pub last_id: String,
}

fn is_summary(message: &ChatMessage) -> bool {
    message.role == Role::User && !message.ui_only && message.content.starts_with(SUMMARY_PREFIX)
}

fn tool_index(messages: &[ChatMessage], id: &str) -> Option<usize> {
    messages
        .iter()
        .position(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some(id))
}

/// Where `span` lies in this copy. The step starts at the assistant message that
/// issued the first call; a summary right before it is taken in as well.
pub fn span_range(messages: &[ChatMessage], span: &StepSpan) -> Option<Range<usize>> {
    let first = tool_index(messages, &span.first_id)?;
    let last = tool_index(messages, &span.last_id)?;
    let mut start = (0..first)
        .rev()
        .find(|&i| messages[i].role == Role::Assistant && !messages[i].ui_only)?;
    if let Some(before) = (0..start).rev().find(|&i| !messages[i].ui_only)
        && is_summary(&messages[before])
    {
        start = before;
    }
    (start <= last).then_some(start..last + 1)
}

/// Swap `range` for `summary`. UI-only notes stay where they were: they never
/// reach the model, so folding them away would only blank the chat.
pub fn replace_range(messages: &mut Vec<ChatMessage>, range: Range<usize>, summary: ChatMessage) {
    let start = range.start;
    let notes: Vec<ChatMessage> = messages
        .drain(range)
        .filter(|message| message.ui_only)
        .collect();
    let insert_at = start + notes.len();
    messages.splice(start..start, notes);
    messages.insert(insert_at, summary);
}

fn tokens(messages: &[ChatMessage]) -> u32 {
    messages
        .iter()
        .filter(|m| !m.ui_only)
        .map(|m| budget_tokens(&m.content))
        .sum()
}

/// Steps worth folding: those after `from` that end before the protected tail
/// of `protect` tokens, at most `max_tokens` of them. `None` — nothing to fold.
pub fn plan(
    messages: &[ChatMessage],
    from: usize,
    protect: u32,
    max_tokens: u32,
) -> Option<(StepSpan, Range<usize>)> {
    let mut tail_start = messages.len();
    let mut kept = 0u32;
    while tail_start > from {
        let next = &messages[tail_start - 1];
        let cost = if next.ui_only {
            0
        } else {
            budget_tokens(&next.content)
        };
        if kept.saturating_add(cost) > protect {
            break;
        }
        kept = kept.saturating_add(cost);
        tail_start -= 1;
    }
    let first = (from..tail_start).find(|&i| messages[i].role == Role::Tool)?;
    let first_id = messages[first].tool_call_id.clone()?;
    // Конец шага: последний результат перед следующим сообщением не-инструментом.
    let step_ends = (first..tail_start).rev().filter(|&i| {
        messages[i].role == Role::Tool
            && messages[i].tool_call_id.is_some()
            && messages
                .get(i + 1)
                .is_none_or(|next| next.role != Role::Tool)
    });
    for last in step_ends {
        let span = StepSpan {
            first_id: first_id.clone(),
            last_id: messages[last].tool_call_id.clone()?,
        };
        let range = span_range(messages, &span)?;
        if tokens(&messages[range.clone()]) <= max_tokens {
            return Some((span, range));
        }
    }
    None
}

/// Ask the model for the summary of `steps`. A summary at their head goes in as
/// the prior one, so a second fold merges instead of summarising a summary.
pub async fn summarize(
    provider: &Arc<dyn LLMProvider>,
    steps: &[ChatMessage],
    model: &str,
) -> Result<ChatMessage, String> {
    let (prior, material) = match steps.split_first() {
        Some((head, rest)) if is_summary(head) => (Some(head.content.as_str()), rest),
        _ => (None, steps),
    };
    let request = summary::build_request(material, prior);
    let response = provider
        .complete(CompletionRequest {
            messages: vec![
                ChatMessage::system(&request.system_prompt),
                ChatMessage::user(&request.user_prompt),
            ],
            tools: Vec::new(),
            model: model.to_string(),
            temperature: 0.2,
            max_tokens: SUMMARY_MAX_TOKENS,
            stream: false,
        })
        .await
        .map_err(|e| format!("summariser call failed: {e}"))?;
    let text = summary::validate(&response.content).map_err(|e| e.to_string())?;
    Ok(ChatMessage::user(&format!(
        "{SUMMARY_PREFIX}Earlier steps of this task, folded to save context.\n{text}{}",
        summary::observed_facts(material)
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str, body: usize) -> [ChatMessage; 2] {
        let mut result = ChatMessage::tool(id, &"r".repeat(body));
        result.name = Some("read_file".to_string());
        [ChatMessage::assistant(&format!("call {id}")), result]
    }

    /// Задача, затем шаги по одному вызову, каждый с телом `body` знаков.
    fn turn(steps: usize, body: usize) -> Vec<ChatMessage> {
        let mut messages = vec![ChatMessage::user("do the task")];
        for n in 0..steps {
            messages.extend(call(&format!("c{n}"), body));
        }
        messages
    }

    #[test]
    fn the_task_and_the_recent_steps_stay_and_the_old_steps_fold() {
        let messages = turn(10, 4_000);
        let (span, range) = plan(&messages, 1, 3_000, u32::MAX).expect("old steps fold");
        assert_eq!(span.first_id, "c0");
        assert_eq!(range.start, 1, "the task message is kept");
        assert!(range.end < messages.len(), "a tail is kept");
        assert_eq!(
            messages[range.end].role,
            Role::Assistant,
            "the tail starts a step"
        );
    }

    #[test]
    fn nothing_folds_when_everything_fits_the_protected_tail() {
        let messages = turn(3, 100);
        assert!(plan(&messages, 1, 10_000, u32::MAX).is_none());
    }

    #[test]
    fn the_span_shrinks_to_what_the_summariser_can_read() {
        let messages = turn(10, 4_000);
        let (_, all) = plan(&messages, 1, 3_000, u32::MAX).unwrap();
        let (_, capped) = plan(&messages, 1, 3_000, 3_500).unwrap();
        assert!(capped.end < all.end);
        assert!(plan(&messages, 1, 3_000, 10).is_none());
    }

    /// Обе копии истории сворачиваются одинаково, хотя в одной есть лишнее.
    #[test]
    fn both_copies_fold_the_same_steps_and_ui_notes_stay() {
        let mut runner = turn(6, 4_000);
        let mut app = runner.clone();
        // У цикла — повтор, которого приложение не видело; у приложения — заметка.
        runner.insert(3, ChatMessage::user("retry feedback"));
        runner.insert(3, ChatMessage::assistant("garbled"));
        app.insert(3, ChatMessage::ui_system("retrying"));
        let (span, range) = plan(&runner, 1, 6_000, u32::MAX).unwrap();
        let summary = ChatMessage::user(&format!("{SUMMARY_PREFIX}folded"));
        replace_range(&mut runner, range, summary.clone());
        let app_range = span_range(&app, &span).unwrap();
        replace_range(&mut app, app_range, summary);

        let sent = |m: &[ChatMessage]| -> Vec<String> {
            m.iter()
                .filter(|m| !m.ui_only)
                .map(|m| m.content.clone())
                .collect()
        };
        assert_eq!(sent(&runner), sent(&app));
        assert!(app.iter().any(|m| m.ui_only && m.content == "retrying"));
    }

    /// Вторая свёртка забирает первую сводку и отдаёт её как прежнюю.
    #[test]
    fn a_second_fold_takes_the_previous_summary_in() {
        let mut messages = turn(10, 4_000);
        let (_, range) = plan(&messages, 1, 3_000, u32::MAX).unwrap();
        replace_range(
            &mut messages,
            range,
            ChatMessage::user(&format!("{SUMMARY_PREFIX}first")),
        );
        messages.extend(call("late0", 4_000));
        messages.extend(call("late1", 4_000));
        let (_, again) = plan(&messages, 1, 3_000, u32::MAX).unwrap();
        assert_eq!(again.start, 1, "the old summary is part of the new span");
    }
}

//! Очередь запросов к человеку: одно на экране, остальные ждут в FIFO.
//! Перезапись занятого слота осиротила бы предыдущий запрос на `Notify`.

use super::events::{
    Modal, PendingInteraction, QuestionRequest, QuestionState, ToolApprovalRequest,
};
use super::{App, conversation};

impl App {
    /// Запрос на подтверждение инструмента: разрешить сразу, поставить в
    /// очередь или показать.
    pub(super) async fn on_tool_approval_requested(&mut self, mut request: ToolApprovalRequest) {
        // Называем правило, а не просто «auto-approved»: с областями человеку
        // важно видеть, какое именно разрешение сработало.
        if let Some(shown) = self.whitelisted(&request) {
            request.resolve(true).await;
            self.state.status_message = format!("Running {shown} (auto-approved)");
            return;
        }
        // Спрашивает не чат на экране — модалка обязана это сказать.
        if request.origin.is_none() && request.conversation != self.state.conversations.focused_id()
        {
            request.origin = self
                .state
                .conversations
                .get(request.conversation)
                .map(|conv| {
                    format!(
                        "background chat «{}»",
                        crate::util::one_line_label(&conv.title, 60)
                    )
                });
        }
        if self.slot_is_busy() {
            self.state
                .pending_interactions
                .push_back(PendingInteraction::Approval(request));
            self.state.status_message = format!(
                "{} interaction(s) queued",
                self.state.pending_interactions.len()
            );
            return;
        }
        self.present_tool_approval(request);
    }

    /// Вопрос от модели — та же развилка, но без списка разрешённых.
    pub(super) fn on_question_requested(&mut self, request: QuestionRequest, state: QuestionState) {
        if self.slot_is_busy() {
            // Строку состояния не трогаем: на экране висит модалка, и её
            // текст нужнее счётчика очереди.
            self.state
                .pending_interactions
                .push_back(PendingInteraction::Question(request, state));
            return;
        }
        self.present_question(request, state);
    }

    /// Включить или снять bypass и записать его в общий конфиг: он держится и после перезапуска.
    pub(crate) fn set_bypass(&mut self, on: bool) {
        use crate::commands::defs::bypass::{BYPASS_OFF, BYPASS_ON};
        self.state.bypass_approvals = on;
        self.config.agent.bypass_approvals = on;
        self.state
            .push_ui_system(if on { BYPASS_ON } else { BYPASS_OFF });
        if let Err(message) = crate::config::save_or_message(&self.config) {
            self.state.push_ui_system(&message);
        }
    }

    /// Правило белого списка, которое разрешает этот запрос. Bypass снимает все
    /// вопросы, `always_ask` тоже; без него такой вызов решает только человек.
    fn whitelisted(&self, request: &ToolApprovalRequest) -> Option<String> {
        if self.state.bypass_approvals {
            return Some(format!("{} · bypass", request.tool_name));
        }
        if request.always_ask {
            return None;
        }
        self.state
            .approved_tools
            .matching(&request.tool_name, request.scope.as_ref())
            .map(|rule| rule.describe())
    }

    /// Занят ли экран чем-то, что ждёт ответа человека.
    fn slot_is_busy(&self) -> bool {
        self.state.modal.is_some()
            || self.state.pending_tool_approval.is_some()
            || self.state.pending_question.is_some()
    }

    /// Показать запрос подтверждения: модалка плюс текущий слот. Флаг занятости
    /// не трогаем: ход, ждущий человека, всё ещё идёт — и он не обязательно фокусный.
    fn present_tool_approval(&mut self, request: ToolApprovalRequest) {
        self.state.status_message = format!("Approve tool {}?", request.tool_name);
        self.state.modal = Some(Modal::ToolApproval {
            tool_name: request.tool_name.clone(),
            arguments: request.arguments.clone(),
            origin: request.origin.clone(),
            scroll_offset: 0,
            grant: super::events::Grant::default(),
            scope: request.scope.clone(),
        });
        self.state.pending_tool_approval = Some(request);
    }

    /// То же для вопроса от модели.
    fn present_question(&mut self, request: QuestionRequest, state: QuestionState) {
        self.state.pending_question = Some(request);
        self.state.modal = Some(Modal::Question(state));
        self.state.status_message = "Question pending...".to_string();
    }

    /// Достать следующее из очереди. Разрешённое тем временем подтверждение
    /// закрывается само, не показываясь.
    pub(crate) async fn present_next_interaction(&mut self) {
        while let Some(next) = self.state.pending_interactions.pop_front() {
            match next {
                PendingInteraction::Approval(request) => {
                    if self.whitelisted(&request).is_some() {
                        request.resolve(true).await;
                        continue;
                    }
                    self.present_tool_approval(request);
                    return;
                }
                PendingInteraction::Question(request, state) => {
                    self.present_question(request, state);
                    return;
                }
            }
        }
    }

    /// Отклонить и выбросить все ожидания этой беседы: её ход отменяют, а
    /// оставленный запрос спрашивал бы про задачу, которой уже нет.
    pub(crate) async fn purge_interactions_for(
        &mut self,
        conversation: conversation::ConversationId,
    ) {
        let mut kept = std::collections::VecDeque::new();
        while let Some(item) = self.state.pending_interactions.pop_front() {
            match item {
                PendingInteraction::Approval(request) if request.conversation == conversation => {
                    request.resolve(false).await;
                }
                other => kept.push_back(other),
            }
        }
        self.state.pending_interactions = kept;

        let current_is_target = self
            .state
            .pending_tool_approval
            .as_ref()
            .is_some_and(|r| r.conversation == conversation);
        if current_is_target {
            if let Some(request) = self.state.pending_tool_approval.take() {
                request.resolve(false).await;
            }
            if matches!(self.state.modal, Some(Modal::ToolApproval { .. })) {
                self.state.modal = None;
            }
            self.present_next_interaction().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_app() -> App {
        let mut config = crate::config::Config::default();
        config.semantic.enabled = false;
        config.update.auto = false;
        App::new(config).await.expect("the app starts")
    }

    fn request(app: &App, always: bool) -> ToolApprovalRequest {
        let conversation = app.state.conversations.focused_id();
        ToolApprovalRequest::new(conversation, "bash".into(), "{}".into(), None)
            .asking_always(always)
    }

    #[tokio::test]
    async fn bypass_answers_every_request_even_the_always_ask_ones() {
        let mut app = test_app().await;
        app.state.bypass_approvals = true;
        for always in [false, true] {
            let asked = request(&app, always);
            app.on_tool_approval_requested(asked.clone()).await;
            assert!(asked.wait().await, "always_ask = {always}");
            assert!(app.state.modal.is_none(), "always_ask = {always}");
        }
    }

    #[tokio::test]
    async fn without_bypass_an_always_ask_request_reaches_the_person() {
        let mut app = test_app().await;
        app.on_tool_approval_requested(request(&app, true)).await;
        assert!(matches!(app.state.modal, Some(Modal::ToolApproval { .. })));
    }
}

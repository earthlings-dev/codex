//! Schedules cache maintenance for a loaded conversation independently of its clients.

use crate::config_manager::ConfigManager;
use codex_core::CodexThread;
use codex_protocol::openai_models::ModelOrigin;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use std::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

const REQUEST_AFTER: Duration = Duration::from_secs(/*secs*/ 20 * 60);
// The provider does not expose cache expiry. Bound delayed starts from when
// the thread became idle or began waiting for input.
const START_BEFORE_SECS: i64 = 29 * 60;

#[derive(Default)]
pub(super) struct IdleCompaction {
    turn: Option<ObservedTurn>,
}

struct ObservedTurn {
    id: String,
    model: String,
    idle: Option<IdleWindow>,
}

struct IdleWindow {
    request_at: Instant,
    start_before: i64,
    pending_question_id: Option<Uuid>,
}

struct DueCompaction {
    previous_turn_id: String,
    model: String,
    start_before: i64,
    pending_question_id: Option<Uuid>,
}

impl IdleCompaction {
    pub(super) async fn observe(&mut self, thread: &CodexThread, event: &Event) {
        match &event.msg {
            EventMsg::TurnStarted(started) => {
                self.turn = None;
                if started.turn_attribution.is_some() {
                    // A short turn can finish before the listener sees its start.
                    let model = match thread.current_turn_model(&event.id).await {
                        Some(model) => model,
                        None => thread.configured_snapshot().await.model,
                    };
                    self.note_turn_started(event.id.clone(), model);
                }
            }
            EventMsg::TurnComplete(completed)
                if completed.error.is_none()
                    && (completed.last_agent_message.is_some()
                        || completed.time_to_first_token_ms.is_some())
                    && thread.idle_compaction_eligible().await =>
            {
                self.arm(
                    &event.id,
                    chrono::Utc::now().timestamp(),
                    /*pending_question_id*/ None,
                );
            }
            EventMsg::RequestUserInput(question)
                if question.turn_id == event.id
                    && let Some(reply_id) = question.reply_id =>
            {
                // The tool can ask while its model response is still settling usage.
                // Core checks the latest usage when the timer submits compaction.
                self.arm(&event.id, chrono::Utc::now().timestamp(), Some(reply_id));
            }
            EventMsg::TurnAborted(_) | EventMsg::TurnComplete(_)
                if self.turn.as_ref().is_some_and(|turn| turn.id == event.id) =>
            {
                self.turn = None;
            }
            _ => {}
        }
    }

    fn note_turn_started(&mut self, id: String, model: String) {
        self.turn = Some(ObservedTurn {
            id,
            model,
            idle: None,
        });
    }

    fn arm(&mut self, turn_id: &str, now: i64, pending_question_id: Option<Uuid>) {
        if let Some(turn) = self.turn.as_mut().filter(|turn| turn.id == turn_id) {
            turn.idle = Some(IdleWindow {
                request_at: Instant::now() + REQUEST_AFTER,
                start_before: now.saturating_add(START_BEFORE_SECS),
                pending_question_id,
            });
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        Some(self.turn.as_ref()?.idle.as_ref()?.request_at)
    }

    fn take_request(&mut self, now: i64) -> Option<DueCompaction> {
        let turn = self.turn.as_mut()?;
        let idle = turn
            .idle
            .take_if(|idle| idle.request_at <= Instant::now())?;
        (now < idle.start_before).then(|| DueCompaction {
            previous_turn_id: turn.id.clone(),
            model: turn.model.clone(),
            start_before: idle.start_before,
            pending_question_id: idle.pending_question_id,
        })
    }

    pub(super) async fn submit_due(
        &mut self,
        thread: &CodexThread,
        config_manager: &ConfigManager,
    ) -> bool {
        let Some(DueCompaction {
            previous_turn_id,
            model,
            start_before,
            pending_question_id,
        }) = self.take_request(chrono::Utc::now().timestamp())
        else {
            return false;
        };
        let config = thread.config().await;
        if thread
            .model_info(&model, &config.to_models_manager_config())
            .await
            .origin
            == ModelOrigin::Synthetic
        {
            return false;
        }
        if let Err(error) = config_manager.check_thread_model_provider(&config).await {
            tracing::debug!(%error, "idle compaction provider policy check failed");
            return false;
        }
        let op = Op::CompactIfIdle {
            previous_turn_id,
            model,
            start_before,
            pending_question_id,
        };
        match thread.submit(op).await {
            Ok(_) => true,
            Err(error) => {
                tracing::debug!(%error, "could not submit idle compaction");
                false
            }
        }
    }
}

#[cfg(test)]
#[path = "idle_compaction_tests.rs"]
mod tests;

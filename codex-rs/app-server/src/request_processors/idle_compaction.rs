//! Schedules cache maintenance for a loaded conversation independently of its clients.

use crate::config_manager::ConfigManager;
use codex_core::CodexThread;
use codex_protocol::openai_models::ModelOrigin;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use std::time::Duration;
use tokio::time::Instant;

// The provider does not expose cache expiry. Use the observed sampling turn's
// start to estimate the window even when the completion or question arrives late.
const REQUEST_AFTER_SECS: i64 = 20 * 60;
const START_BEFORE_SECS: i64 = 29 * 60;

#[derive(Default)]
pub(super) struct IdleCompaction {
    turn: Option<ObservedTurn>,
}

struct ObservedTurn {
    id: String,
    model: String,
    started_at: i64,
    request_at: Option<Instant>,
    attempted: bool,
}

struct DueCompaction {
    previous_turn_id: String,
    model: String,
    start_before: i64,
}

impl IdleCompaction {
    pub(super) async fn observe(&mut self, thread: &CodexThread, event: &Event) {
        match &event.msg {
            EventMsg::TurnStarted(started) => {
                self.turn = None;
                if let Some(started_at) = started.started_at
                    && started.turn_attribution.is_some()
                {
                    // A short turn can finish before the listener sees its start.
                    let model = match thread.current_turn_model(&event.id).await {
                        Some(model) => model,
                        None => thread.configured_snapshot().await.model,
                    };
                    self.note_turn_started(event.id.clone(), model, started_at);
                }
            }
            EventMsg::TurnComplete(completed)
                if completed.error.is_none()
                    && (completed.last_agent_message.is_some()
                        || completed.time_to_first_token_ms.is_some())
                    && thread.idle_compaction_eligible().await =>
            {
                self.arm(&event.id, chrono::Utc::now().timestamp());
            }
            EventMsg::RequestUserInput(question) if question.turn_id == event.id => {
                // The tool can ask while its model response is still settling usage.
                // Core checks the latest usage when the timer submits compaction.
                self.arm(&event.id, chrono::Utc::now().timestamp());
            }
            EventMsg::TurnAborted(_) | EventMsg::TurnComplete(_)
                if self.turn.as_ref().is_some_and(|turn| turn.id == event.id) =>
            {
                self.turn = None;
            }
            _ => {}
        }
    }

    fn note_turn_started(&mut self, id: String, model: String, started_at: i64) {
        self.turn = Some(ObservedTurn {
            id,
            model,
            started_at,
            request_at: None,
            attempted: false,
        });
    }

    fn arm(&mut self, turn_id: &str, now: i64) {
        let Some(turn) = self.turn.as_mut().filter(|turn| {
            turn.id == turn_id
                && !turn.attempted
                && turn.request_at.is_none()
                && turn.started_at <= now
                && now < turn.started_at.saturating_add(START_BEFORE_SECS)
        }) else {
            return;
        };
        let request_at = turn.started_at.saturating_add(REQUEST_AFTER_SECS);
        let delay = u64::try_from(request_at.saturating_sub(now)).unwrap_or_default();
        turn.request_at = Some(Instant::now() + Duration::from_secs(delay));
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.turn.as_ref()?.request_at
    }

    fn take_request(&mut self, now: i64) -> Option<DueCompaction> {
        let turn = self.turn.as_mut()?;
        if turn.request_at? > Instant::now() {
            return None;
        }
        turn.request_at = None;
        turn.attempted = true;
        let start_before = turn.started_at.saturating_add(START_BEFORE_SECS);
        (now < start_before).then(|| DueCompaction {
            previous_turn_id: turn.id.clone(),
            model: turn.model.clone(),
            start_before,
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

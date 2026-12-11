//! Schedules maintenance for the displayed conversation's estimated prompt cache window.

use std::time::Duration;

use codex_app_server_protocol::ThreadCompactIfIdleParams;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnStatus;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_protocol::ThreadId;
use tokio_util::task::AbortOnDropHandle;

use super::App;
use crate::app_event::AppEvent;
use crate::app_server_session::AppServerSession;

// The default GPT-6.2 cache lifetime is 30 minutes. Give admission and provider
// dispatch time to run before the end of that window.
const REQUEST_AFTER_SECS: i64 = 20 * 60;
const START_BEFORE_SECS: i64 = 29 * 60;

#[derive(Default)]
pub(super) struct IdleCompaction {
    timer: Option<AbortOnDropHandle<()>>,
    submitted_turn: Option<(ThreadId, String)>,
    started_turn: Option<(ThreadId, String, i64)>,
    attempted_turn: Option<(ThreadId, String)>,
}

impl IdleCompaction {
    fn attempted(&self, thread_id: ThreadId, turn_id: &str) -> bool {
        self.attempted_turn
            .as_ref()
            .is_some_and(|(thread, attempted)| *thread == thread_id && attempted == turn_id)
    }
}

impl App {
    pub(super) fn note_idle_compaction_turn_started(&mut self, thread_id: ThreadId, turn: &Turn) {
        self.idle_compaction.timer = None;
        self.idle_compaction.started_turn = turn
            .started_at
            .map(|started_at| (thread_id, turn.id.clone(), started_at));
    }

    pub(super) fn schedule_compaction_for_input_wait(
        &mut self,
        thread_id: ThreadId,
        turn_id: &str,
    ) {
        let Some((active_thread, active_turn, started_at)) = &self.idle_compaction.started_turn
        else {
            return;
        };
        if *active_thread == thread_id && active_turn == turn_id {
            self.schedule_idle_compaction(thread_id, turn_id, Some(*started_at));
        }
    }

    /// Returns whether this is the completion of our maintenance turn. Such a
    /// turn leaves the conversation's recap deadline and turn count alone.
    pub(super) fn observe_idle_compaction_turn(
        &mut self,
        thread_id: ThreadId,
        turn: &Turn,
    ) -> bool {
        if self
            .idle_compaction
            .submitted_turn
            .as_ref()
            .is_some_and(|(thread, submitted)| *thread == thread_id && submitted == &turn.id)
        {
            self.idle_compaction.submitted_turn = None;
            return true;
        }

        self.idle_compaction.timer = None;
        if turn.status == TurnStatus::Completed
            && turn
                .item_payloads()
                .any(|item| matches!(item, ThreadItemPayload::AgentMessage { .. }))
        {
            self.schedule_idle_compaction(thread_id, &turn.id, turn.started_at);
        }
        false
    }

    fn schedule_idle_compaction(
        &mut self,
        thread_id: ThreadId,
        turn_id: &str,
        started_at: Option<i64>,
    ) {
        let config = self.chat_widget.config_ref();
        if config.model_provider_id != OPENAI_PROVIDER_ID
            || config.model_provider.base_url.is_some()
            || self.idle_compaction.attempted(thread_id, turn_id)
        {
            return;
        }
        let Some((delay, params)) = scheduled_request(
            thread_id,
            turn_id,
            started_at,
            self.chat_widget.current_model(),
            chrono::Utc::now().timestamp(),
        ) else {
            return;
        };
        let app_event_tx = self.app_event_tx.clone();
        let sleep = tokio::time::sleep(delay);
        self.idle_compaction.timer = Some(AbortOnDropHandle::new(tokio::spawn(async move {
            sleep.await;
            app_event_tx.send(AppEvent::IdleCompactionDue { thread_id, params });
        })));
    }

    pub(super) async fn compact_idle_thread(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        params: ThreadCompactIfIdleParams,
    ) {
        if self.current_displayed_thread_id() != Some(thread_id)
            || self.chat_widget.last_turn_id() != Some(params.previous_turn_id.as_str())
            || self.chat_widget.current_model() != params.model
            || self.reconnect.offline
            || self.chat_widget.is_read_only_view()
            || self
                .idle_compaction
                .attempted(thread_id, &params.previous_turn_id)
            || chrono::Utc::now().timestamp() >= params.start_before
        {
            return;
        }

        self.idle_compaction.attempted_turn = Some((thread_id, params.previous_turn_id.clone()));
        match app_server.thread_compact_if_idle(params).await {
            Ok(turn_id) => self.idle_compaction.submitted_turn = Some((thread_id, turn_id)),
            Err(error) => tracing::debug!(%thread_id, %error, "could not request idle compaction"),
        }
    }
}

fn scheduled_request(
    thread_id: ThreadId,
    turn_id: &str,
    started_at: Option<i64>,
    model: &str,
    now: i64,
) -> Option<(Duration, ThreadCompactIfIdleParams)> {
    if !matches!(model, "gpt-6.2-sol" | "gpt-6.2-astra") {
        return None;
    }
    // The service does not expose a per-prefix expiry. Turn start bounds the
    // request time from below, so work within the turn cannot extend our estimate.
    let started_at = started_at.filter(|started_at| *started_at <= now)?;
    let start_before = started_at.checked_add(START_BEFORE_SECS)?;
    if now >= start_before {
        return None;
    }
    let request_at = started_at.checked_add(REQUEST_AFTER_SECS)?;
    let remaining = u64::try_from(request_at.saturating_sub(now).max(0)).ok()?;
    Some((
        Duration::from_secs(remaining),
        ThreadCompactIfIdleParams {
            thread_id: thread_id.to_string(),
            previous_turn_id: turn_id.to_string(),
            model: model.to_string(),
            start_before,
        },
    ))
}

#[cfg(test)]
#[path = "idle_compaction_tests.rs"]
mod tests;

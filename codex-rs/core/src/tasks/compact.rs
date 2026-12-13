use std::sync::Arc;

use super::SessionTask;
use super::SessionTaskResult;
use super::emit_compact_metric;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::state::TaskKind;
use crate::turn_timing::now_unix_timestamp_ms;
use codex_analytics::CompactionReason;
use codex_analytics::CompactionTrigger;
use codex_features::Feature;
use codex_model_provider::RemoteCompactionSupport;
use codex_user_input::ResolvedUserInput;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Default)]
pub(crate) struct CompactTask {
    pub(crate) start_before: Option<i64>,
}

impl CompactTask {
    pub(crate) fn before_deadline(self) -> bool {
        self.start_before
            .is_none_or(|deadline| now_unix_timestamp_ms() / 1_000 < deadline)
    }
}

impl SessionTask for CompactTask {
    fn kind(&self) -> TaskKind {
        TaskKind::Compact
    }

    fn span_name(&self) -> &'static str {
        "session_task.compact"
    }

    async fn run(
        self: Arc<Self>,
        session: Arc<Session>,
        ctx: Arc<TurnContext>,
        _input: Vec<TurnInput>,
        cancellation_token: CancellationToken,
    ) -> SessionTaskResult {
        let _profile_guard = ctx.turn_timing_state.begin_compaction();
        let _compaction_span = tracing::trace_span!(
            "codex.compaction",
            codex.turn.phase = "compaction",
            conversation.id = %session.thread_id,
            turn.id = %ctx.sub_id,
        );
        // Preparation errors must reach the task runner, which reports them to the client.
        session.emit_turn_started(&ctx, TaskKind::Compact).await;
        if !self.before_deadline()
            || (self.start_before.is_some() && !session.idle_compaction_context_eligible().await)
        {
            return Ok(None);
        }
        session.check_rollout_budget()?;
        let step_context = session
            .capture_step_context(Arc::clone(&ctx), &cancellation_token)
            .await?;
        let world_state = Arc::new(
            session
                .build_world_state_for_step(&step_context, /*new_window*/ true)
                .await?,
        );
        if ctx.config.features.enabled(Feature::TokenBudget) {
            // Preparing the context may wait; this reset never sends a model request.
            session.check_rollout_budget()?;
            crate::compact_token_budget::run_manual_compact_task(
                session,
                step_context,
                world_state,
            )
            .await?;
            return Ok(None);
        }

        if !self.before_deadline() {
            return Ok(None);
        }
        let manual = self.start_before.is_none();
        let result = match ctx.provider.capabilities().remote_compaction {
            RemoteCompactionSupport::V2 => {
                emit_compact_metric(&session.services.session_telemetry, "remote_v2", manual);
                crate::compact_remote_v2::run_remote_compact_task(
                    session.clone(),
                    step_context,
                    world_state,
                    if manual {
                        CompactionTrigger::Manual
                    } else {
                        CompactionTrigger::Auto
                    },
                    if manual {
                        CompactionReason::UserRequested
                    } else {
                        CompactionReason::IdleCacheWindow
                    },
                )
                .await
            }
            RemoteCompactionSupport::Unsupported => {
                emit_compact_metric(&session.services.session_telemetry, "local", manual);
                let input = vec![ResolvedUserInput::text(
                    ctx.config
                        .compact_prompt
                        .as_deref()
                        .unwrap_or(crate::compact::SUMMARIZATION_PROMPT)
                        .to_string(),
                )];
                crate::compact::run_compact_task(session.clone(), step_context, world_state, input)
                    .await
            }
        };
        if let Err(err) = result {
            if super::ends_turn_as_interrupted(&err) {
                return Err(err);
            }
            let error = err.to_codex_protocol_error();
            if error.is_usage_limit() {
                // Compaction already emitted the error; notify extensions without emitting it twice.
                session
                    .emit_turn_error_lifecycle(ctx.as_ref(), error, err.details())
                    .await;
            }
        }
        Ok(None)
    }
}

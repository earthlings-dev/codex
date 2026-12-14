//! Compacts history before a turn while its `request_user_input` is outstanding.
//! The tool owns the response receiver and keeps the active turn and all its items intact.

use std::sync::Arc;

use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_analytics::CompactionTrigger;
use codex_features::Feature;
use codex_model_provider::RemoteCompactionSupport;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::IDLE_COMPACTION_CONTEXT_REMAINING_PERCENT;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::AcceptedUserInputResponse;
use super::CompactionPrefix;
use super::Session;
use super::step_context::StepContext;
use crate::compact_remote_v2::BackgroundCompactionCandidate;
use crate::compact_remote_v2::capture_background_input;
use crate::compact_remote_v2::install_compaction_prefix;
use crate::compact_remote_v2::run_background_compaction;
use crate::hook_runtime::PreCompactHookOutcome;
use crate::hook_runtime::run_post_compact_hooks;
use crate::hook_runtime::run_pre_compact_hooks;
use crate::state::ActiveTurn;
use crate::state::TaskKind;
use crate::tasks::CompactTask;

pub(crate) struct ManualCompactionRequest(watch::Sender<Option<String>>);

impl Default for ManualCompactionRequest {
    fn default() -> Self {
        Self(watch::channel(None).0)
    }
}

impl ManualCompactionRequest {
    pub(super) fn submit(&self, id: String) {
        self.0.send_replace(Some(id));
    }

    pub(crate) fn take(&self) -> Option<String> {
        self.0.send_replace(None)
    }

    pub(super) async fn wait(&self) {
        let mut receiver = self.0.subscribe();
        let _ = receiver.wait_for(Option::is_some).await;
    }
}

pub(crate) struct InputWaitCompaction {
    session: Arc<Session>,
    step: Arc<StepContext>,
    prefix: CompactionPrefix,
    deadline: CompactTask,
}

impl Session {
    pub(crate) async fn idle_compaction_eligible(&self) -> bool {
        self.allows_auto_compaction()
            && !self.enabled(Feature::TokenBudget)
            && self.check_rollout_budget().is_ok()
            && self.idle_compaction_context_eligible().await
    }

    pub(crate) async fn capture_compaction_prefix_at_turn_start(&self) -> CompactionPrefix {
        let state = self.state.lock().await;
        CompactionPrefix::capture(&state.history, self.services.model_client.auth_owner())
    }

    pub(crate) async fn idle_compaction_context_eligible(&self) -> bool {
        self.token_usage_info().await.is_some_and(|usage| {
            usage.model_context_window.is_some_and(|window| {
                usage
                    .last_token_usage
                    .percent_of_context_window_remaining(window)
                    <= IDLE_COMPACTION_CONTEXT_REMAINING_PERCENT
            })
        })
    }
}

pub(super) async fn notify_pending_question(
    session: &Arc<Session>,
    active: &ActiveTurn,
    expected_turn: &str,
    expected_model: &str,
    pending_question_id: Option<uuid::Uuid>,
    deadline: CompactTask,
) {
    let Some(task) = active
        .task
        .as_ref()
        .filter(|task| task.kind == TaskKind::Regular && task.turn_context.sub_id == expected_turn)
    else {
        return;
    };
    if task.turn_context.provider.capabilities().remote_compaction != RemoteCompactionSupport::V2 {
        return;
    }
    let state = active.turn_state.lock().await;
    let (Some(step), Some(prefix)) = (
        state.last_known_step_context.clone(),
        state.history_before_turn.clone(),
    ) else {
        return;
    };
    if prefix.len == 0 || step.settings.model_info.slug != expected_model {
        return;
    }
    if let Some(sender) = active.prompts.questions.find_map(|id, question| {
        if question.turn_id == expected_turn
            && pending_question_id.is_none_or(|pending| pending == id)
        {
            question.compaction.take()
        } else {
            None
        }
    }) {
        let _ = sender.send(InputWaitCompaction {
            session: Arc::clone(session),
            step,
            prefix,
            deadline,
        });
    }
}

pub(super) async fn wait_for_input(
    answer: impl Future<Output = Option<AcceptedUserInputResponse>>,
    compaction: oneshot::Receiver<InputWaitCompaction>,
    answer_admitted: CancellationToken,
) -> Option<AcceptedUserInputResponse> {
    tokio::pin!(answer);
    let request = tokio::select! {
        biased;
        response = &mut answer => return response,
        request = compaction => request.ok(),
    };
    if let Some(request) = request {
        let prepared = tokio::select! {
            biased;
            response = &mut answer => return response,
            _ = answer_admitted.cancelled() => return answer.await,
            candidate = prepare(&request.session, &request) => candidate,
        };
        // Once installation starts, finish publishing it before allowing the tool
        // to return an answer and the turn to sample again. The live suffix contains
        // the original question's tool call so the answer remains paired with it.
        match prepared {
            Ok(Some(candidate)) => {
                if let Err(error) = install(&request.session, &request, candidate).await {
                    tracing::debug!(%error, "could not install compaction while waiting for input");
                }
            }
            Ok(None) => {}
            Err(error) => tracing::debug!(%error, "could not compact while waiting for input"),
        }
    }
    answer.await
}

async fn prepare(
    sess: &Arc<Session>,
    request: &InputWaitCompaction,
) -> CodexResult<Option<BackgroundCompactionCandidate>> {
    if !request.deadline.before_deadline() || !sess.idle_compaction_context_eligible().await {
        return Ok(None);
    }
    prepare_compaction_prefix(
        sess,
        &request.step,
        &request.prefix,
        CompactionReason::IdleCacheWindow,
        request.deadline,
        /*turn_state*/ None,
    )
    .await
}

pub(super) async fn prepare_compaction_prefix(
    sess: &Arc<Session>,
    step: &Arc<StepContext>,
    prefix: &CompactionPrefix,
    reason: CompactionReason,
    deadline: CompactTask,
    turn_state: Option<String>,
) -> CodexResult<Option<BackgroundCompactionCandidate>> {
    if matches!(
        run_pre_compact_hooks(sess, &step.turn, reason.trigger()).await,
        PreCompactHookOutcome::Stopped
    ) {
        return Ok(None);
    }
    let (snapshot, window) = {
        let state = sess.state.lock().await;
        if state.history.history_version() != prefix.generation
            || state.history.annotated_items().len() < prefix.len
            || sess.services.model_client.auth_owner() != prefix.auth_owner
        {
            return Ok(None);
        }
        (
            state.history.compaction_prefix_snapshot(prefix.len),
            sess.current_window_from_state(&state),
        )
    };
    let instructions = sess.get_prompt_base_instructions().await;
    let world_state = Arc::new(
        sess.build_world_state_for_step(step, /*new_window*/ false)
            .await?,
    );
    let input = capture_background_input(
        sess,
        step,
        snapshot,
        instructions,
        turn_state,
        prefix.auth_owner.clone(),
        window,
    )
    .await;
    if !deadline.before_deadline() {
        return Ok(None);
    }
    let cancellation = super::async_compaction::shutdown_cancellation(sess).await;
    run_background_compaction(
        sess,
        Arc::clone(step),
        world_state,
        CompactionPhase::MidTurn,
        reason,
        input,
        &cancellation,
    )
    .await
    .map(Some)
}

async fn install(
    sess: &Arc<Session>,
    request: &InputWaitCompaction,
    candidate: BackgroundCompactionCandidate,
) -> CodexResult<()> {
    if sess.idle_compaction_context_eligible().await
        && install_compaction_prefix(
            sess,
            &request.step,
            candidate,
            CompactionReason::IdleCacheWindow,
        )
        .await?
    {
        // The hook can report its outcome without cancelling the outstanding input request.
        let _ = run_post_compact_hooks(sess, &request.step.turn, CompactionTrigger::Auto).await;
    }
    Ok(())
}

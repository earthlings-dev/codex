use super::scheduled_request;
use crate::app::test_support::make_test_app;
use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnStatus;
use codex_protocol::ThreadId;
use pretty_assertions::assert_eq;
use std::time::Duration;

#[test]
fn uses_the_main_turn_time_and_rejects_an_expired_cache_window() {
    let thread_id = ThreadId::new();
    let (delay, request) =
        scheduled_request(thread_id, "turn", Some(10_000), "gpt-6.2-sol", 10_060)
            .expect("cache window is open");
    assert_eq!(delay, Duration::from_secs(/*secs*/ 19 * 60));
    assert_eq!(request.previous_turn_id, "turn");
    assert_eq!(request.start_before, 11_740);
    assert!(scheduled_request(thread_id, "turn", Some(10_000), "gpt-6.2-sol", 11_740).is_none());
    assert!(scheduled_request(thread_id, "turn", Some(10_000), "other-model", 10_060).is_none());
}

#[tokio::test]
async fn waiting_for_input_schedules_compaction_with_recaps_disabled() {
    let mut app = make_test_app().await;
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(sender);
    app.local_settings.tui.auto_recap = false;
    app.chat_widget.set_model("gpt-6.2-sol");
    let thread_id = ThreadId::new();
    let turn = Turn {
        id: "question-turn".to_string(),
        client_turn_id: None,
        root_turn_id: None,
        items: Vec::new(),
        items_view: Default::default(),
        status: TurnStatus::InProgress,
        error: None,
        started_at: Some(chrono::Utc::now().timestamp()),
        completed_at: None,
        duration_ms: None,
    };
    tokio::time::pause();
    app.note_idle_compaction_turn_started(thread_id, &turn);
    app.schedule_compaction_for_input_wait(thread_id, &turn.id);

    tokio::time::advance(Duration::from_secs(/*secs*/ 19 * 60)).await;
    assert!(events.try_recv().is_err());
    tokio::time::advance(Duration::from_secs(/*secs*/ 60)).await;
    let Some(AppEvent::IdleCompactionDue {
        thread_id: due_thread,
        params,
    }) = events.recv().await
    else {
        panic!("expected idle compaction event");
    };
    assert_eq!(due_thread, thread_id);
    assert_eq!(params.previous_turn_id, turn.id);
}

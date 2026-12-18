use super::IdleCompaction;
use pretty_assertions::assert_eq;
use std::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

#[tokio::test(start_paused = true)]
async fn idle_compaction_waits_twenty_minutes_after_a_long_turn_finishes() {
    let mut maintenance = IdleCompaction::default();
    maintenance.note_turn_started("turn".to_string(), "next-catalog-model".to_string());
    tokio::time::advance(Duration::from_secs(/*secs*/ 25 * 60)).await;
    assert!(maintenance.take_request(11_500).is_none());

    maintenance.arm("turn", 11_500, /*pending_question_id*/ None);
    assert_eq!(
        maintenance.deadline(),
        Some(Instant::now() + Duration::from_secs(/*secs*/ 20 * 60))
    );

    tokio::time::advance(Duration::from_secs(/*secs*/ 20 * 60 - 1)).await;
    assert!(maintenance.take_request(12_699).is_none());
    tokio::time::advance(Duration::from_secs(/*secs*/ 1)).await;
    let request = maintenance.take_request(12_700).expect("request is due");
    assert_eq!(request.previous_turn_id, "turn");
    assert_eq!(request.model, "next-catalog-model");
    assert_eq!(request.start_before, 13_240);
    assert_eq!(request.pending_question_id, None);
    assert!(maintenance.take_request(12_700).is_none());
}

#[tokio::test(start_paused = true)]
async fn idle_compaction_drops_superseded_and_expired_requests() {
    let mut maintenance = IdleCompaction::default();
    maintenance.note_turn_started("old".to_string(), "model".to_string());
    maintenance.arm("old", 10_000, /*pending_question_id*/ None);
    maintenance.note_turn_started("new".to_string(), "model".to_string());
    maintenance.arm("old", 10_060, /*pending_question_id*/ None);
    assert!(maintenance.deadline().is_none());

    maintenance.arm("new", 10_060, /*pending_question_id*/ None);
    tokio::time::advance(Duration::from_secs(/*secs*/ 29 * 60)).await;
    assert!(maintenance.take_request(11_800).is_none());
    assert!(maintenance.deadline().is_none());
}

#[tokio::test(start_paused = true)]
async fn idle_compaction_restarts_the_countdown_for_new_questions_and_completion() {
    let mut maintenance = IdleCompaction::default();
    maintenance.note_turn_started("turn".to_string(), "model".to_string());
    maintenance.arm("turn", 10_000, Some(Uuid::from_u128(1)));

    tokio::time::advance(Duration::from_secs(/*secs*/ 19 * 60)).await;
    let latest_question = Uuid::from_u128(2);
    maintenance.arm("turn", 11_140, Some(latest_question));
    tokio::time::advance(Duration::from_secs(/*secs*/ 60)).await;
    assert!(maintenance.take_request(11_200).is_none());

    tokio::time::advance(Duration::from_secs(/*secs*/ 19 * 60)).await;
    let request = maintenance.take_request(12_340).expect("question is due");
    assert_eq!(request.pending_question_id, Some(latest_question));

    maintenance.arm("turn", 12_340, Some(Uuid::from_u128(3)));
    tokio::time::advance(Duration::from_secs(/*secs*/ 19 * 60)).await;
    maintenance.arm("turn", 13_480, /*pending_question_id*/ None);
    tokio::time::advance(Duration::from_secs(/*secs*/ 60)).await;
    assert!(maintenance.take_request(13_540).is_none());

    tokio::time::advance(Duration::from_secs(/*secs*/ 19 * 60)).await;
    let request = maintenance.take_request(14_680).expect("completion is due");
    assert_eq!(request.pending_question_id, None);
}

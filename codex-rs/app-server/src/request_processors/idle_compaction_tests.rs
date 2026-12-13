use super::IdleCompaction;
use pretty_assertions::assert_eq;
use std::time::Duration;
use tokio::time::Instant;

#[tokio::test(start_paused = true)]
async fn idle_compaction_uses_the_observed_turn_start_and_attempts_only_once() {
    let mut maintenance = IdleCompaction::default();
    maintenance.note_turn_started("turn".to_string(), "next-catalog-model".to_string(), 10_000);
    maintenance.arm("turn", 10_060);
    assert_eq!(
        maintenance.deadline(),
        Some(Instant::now() + Duration::from_secs(/*secs*/ 19 * 60))
    );

    tokio::time::advance(Duration::from_secs(/*secs*/ 18 * 60)).await;
    assert!(maintenance.take_request(11_140).is_none());
    tokio::time::advance(Duration::from_secs(/*secs*/ 60)).await;
    let request = maintenance.take_request(11_200).expect("request is due");
    assert_eq!(request.previous_turn_id, "turn");
    assert_eq!(request.model, "next-catalog-model");
    assert_eq!(request.start_before, 11_740);

    maintenance.arm("turn", 11_200);
    assert!(maintenance.deadline().is_none());
}

#[tokio::test(start_paused = true)]
async fn idle_compaction_drops_superseded_and_expired_requests() {
    let mut maintenance = IdleCompaction::default();
    maintenance.note_turn_started("old".to_string(), "model".to_string(), 10_000);
    maintenance.arm("old", 10_000);
    maintenance.note_turn_started("new".to_string(), "model".to_string(), 10_060);
    maintenance.arm("old", 10_060);
    assert!(maintenance.deadline().is_none());

    maintenance.arm("new", 10_060);
    tokio::time::advance(Duration::from_secs(/*secs*/ 29 * 60)).await;
    assert!(maintenance.take_request(11_800).is_none());
    assert!(maintenance.deadline().is_none());
}

//! Organizational time and durable events run without a model or free inference slot.
use ai_company_persistence::Database;
use std::sync::Arc;

pub async fn run(db: Arc<Database>) {
    let mut clock = tokio::time::interval(std::time::Duration::from_millis(500));
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        clock.tick().await;
        if let Err(error) = db.advance_deliveries().await {
            tracing::error!(%error, "cannot advance meetings and deliveries");
        }
        if let Err(error) = db.advance_plans().await {
            tracing::error!(%error, "cannot advance personal plans");
        }
    }
}

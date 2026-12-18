use super::{
    employees::{profile, setup},
    with_db,
};
use ai_company_application::{
    meeting::{Booking, MeetingError, MeetingStore, Response},
    message::MessageService,
    organization::Assignment,
    runtime::{Outcome, RuntimeStore, Step},
};
use ai_company_persistence::Database;
use chrono::{Duration, Utc};

#[tokio::test]
async fn meeting_reservations() {
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let job = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let (_, a) = org.hire(profile("甲"), job).await.unwrap();
        let (_, b) = org.hire(profile("乙"), job).await.unwrap();
        let (a, b) = (a.snapshot().id, b.snapshot().id);
        let start = Utc::now() + Duration::hours(1);
        let booking = |offset: i64| Booking {
            topic: "测试".into(),
            kind: "delivery".into(),
            starts_at: start + Duration::minutes(offset),
            ends_at: start + Duration::minutes(offset + 10),
            invitees: vec![b.into_uuid()],
        };
        let (x, y) = tokio::join!(db.book(boss, booking(0)), db.book(a, booking(0)));
        let (id, host, other) = match (x, y) {
            (Ok(id), Err(MeetingError::Conflict)) => (id, boss, a),
            (Err(MeetingError::Conflict), Ok(id)) => (id, a, boss),
            result => panic!("{result:?}"),
        };
        assert_eq!(
            MessageService::new(db, b).pending(10).await.unwrap().len(),
            1
        );
        for offset in [-14, 14] {
            assert!(matches!(
                db.book(other, booking(offset)).await,
                Err(MeetingError::Conflict)
            ));
        }
        let next = db.book(other, booking(15)).await.unwrap();
        db.respond(b, next, Response::Decline).await.unwrap();
        assert_eq!(db.meetings(b).await.unwrap().as_array().unwrap().len(), 1);
        db.respond(b, id, Response::Accept).await.unwrap();
        db.advance_deliveries().await.unwrap();
        assert!(db.ready_agents().await.unwrap().is_empty());
        // Advance this booking into its active window without sleeping.
        sqlx::query("UPDATE meetings SET starts_at=now()-interval '1 minute',ends_at=now()+interval '9 minutes' WHERE id=$1")
            .bind(id).execute(db.pool()).await.unwrap();
        db.advance_deliveries().await.unwrap();
        db.advance_deliveries().await.unwrap();
        let ready = db.ready_agents().await.unwrap();
        assert_eq!(ready.len(), 1);
        let turn = db.next_job(ready[0]).await.unwrap().unwrap();
        assert_eq!(turn.employment, host);
        db.checkpoint(
            &turn,
            &Step {
                outcome: Outcome::Done,
                progress: "主持人发言".into(),
                input_tokens: 1,
                output_tokens: 1,
            },
        )
        .await
        .unwrap();
        let ready = db.ready_agents().await.unwrap();
        assert_eq!(ready.len(), 1);
        let guest = db.next_job(ready[0]).await.unwrap().unwrap();
        assert_eq!(guest.employment, b);
        assert!(guest.prompt.contains("主持人发言"));
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM runtime_jobs WHERE meeting_id=$1")
                .bind(id)
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(count, 2);
        sqlx::query("UPDATE meetings SET starts_at=now()-interval '11 minutes',ends_at=now()-interval '1 minute' WHERE id=$1")
            .bind(id).execute(db.pool()).await.unwrap();
        assert!(db.ready_agents().await.unwrap().is_empty());
    }
    with_db(check).await;
}

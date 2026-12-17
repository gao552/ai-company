use super::{
    employees::{profile, setup},
    organization::{audits, human},
    with_db,
};
use ai_company_application::{
    calendar::{CalendarError, CalendarService, CalendarStore},
    organization::Assignment,
    ports::StoreError,
};
use ai_company_domain::{task::Participant::*, HumanId};
use ai_company_persistence::Database;
use chrono::{Duration, NaiveDate, NaiveTime};

#[tokio::test]
async fn calendar_policy_and_delivery() {
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let (_, worker) = org
            .hire(
                profile("员工"),
                Assignment {
                    manager_id: Some(boss),
                    ..root
                },
            )
            .await
            .unwrap();
        let id = worker.snapshot().id;
        let owner = HumanId::from_uuid(
            sqlx::query_scalar("SELECT owner_id FROM companies")
                .fetch_one(db.pool())
                .await
                .unwrap(),
        );
        let admin = CalendarService::new(db, Human(owner));
        let staff = CalendarService::new(db, Employee(id));
        let outsider = CalendarService::new(db, Human(human(db).await));
        let mut policy = staff.policy().await.unwrap();
        let monday = NaiveDate::from_ymd_opt(2099, 1, 5).unwrap();
        let sunday = monday - Duration::days(1);
        let at = monday.and_hms_opt(10, 0, 0).unwrap().and_utc();
        assert_eq!(policy.due(at), Some((monday, at)));
        assert!(!policy.is_workday(sunday));
        assert!(matches!(
            staff.update(policy.clone()).await,
            Err(CalendarError::Forbidden)
        ));
        assert!(matches!(
            outsider.update(policy.clone()).await,
            Err(CalendarError::Forbidden)
        ));
        let before = audits(db).await;
        policy.holidays.push(monday);
        policy.extra_days.push(monday);
        assert!(matches!(
            admin.update(policy.clone()).await,
            Err(CalendarError::Invalid)
        ));
        policy.extra_days = vec![sunday];
        policy.report_at = NaiveTime::from_hms_opt(17, 0, 0);
        let mut updated = admin.update(policy.clone()).await.unwrap();
        assert!(matches!(
            admin.update(policy).await,
            Err(CalendarError::Store(StoreError::StaleVersion))
        ));
        assert_eq!(audits(db).await, before + 1);
        assert_eq!(db.schedule_reports(at).await.unwrap(), 0);
        let due = at - Duration::hours(25);
        assert_eq!(
            db.schedule_reports(due - Duration::seconds(1))
                .await
                .unwrap(),
            0
        );
        let (x, y) = tokio::join!(db.schedule_reports(due), db.schedule_reports(due));
        assert_eq!(x.unwrap() + y.unwrap(), 2);
        assert_eq!(staff.reminder(sunday).await.unwrap(), Some(due));
        assert_eq!(staff.reminder(monday).await.unwrap(), None);
        org.suspend(id, 1).await.unwrap();
        assert!(matches!(
            staff.reminder(sunday).await,
            Err(CalendarError::Forbidden)
        ));
        assert_eq!(
            db.schedule_reports(at + Duration::days(1)).await.unwrap(),
            1
        );
        updated.report_at = None;
        admin.update(updated).await.unwrap();
        assert_eq!(
            db.schedule_reports(at + Duration::days(2)).await.unwrap(),
            0
        );
    }
    with_db(check).await;
}

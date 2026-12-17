use super::{
    employees::{profile, setup},
    with_db,
};
use ai_company_application::{
    message::{MessageError, MessageService},
    organization::Assignment,
    ports::{Page, StoreError},
};
use ai_company_persistence::Database;
use uuid::Uuid;

#[tokio::test]
async fn directed_messages_survive_reconnect_and_require_recipient_ack() {
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let job = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let (_, a) = org.hire(profile("甲"), job).await.unwrap();
        let (agent, b) = org.hire(profile("乙"), job).await.unwrap();
        let a = a.snapshot().id;
        let b = b.snapshot().id;
        let schema: String = sqlx::query_scalar("SELECT current_schema()")
            .fetch_one(db.pool())
            .await
            .unwrap();
        let url = std::env::var("TEST_DATABASE_URL").unwrap();
        let sep = if url.contains('?') { '&' } else { '?' };
        let url = format!("{url}{sep}options[search_path]={schema}");
        let writer = Database::connect(&url, 2).await.unwrap();
        let sender = MessageService::new(&writer, a);
        let request = Uuid::new_v4();
        let body = "是否可以先确认地图格式？";
        let (left, right) =
            tokio::join!(sender.send(b, request, body), sender.send(b, request, body));
        let id = left.unwrap();
        assert_eq!(id, right.unwrap());
        assert!(matches!(
            sender.send(b, request, "不同内容").await,
            Err(MessageError::Store(StoreError::IdempotencyConflict))
        ));
        assert!(matches!(
            sender.send(b, Uuid::new_v4(), "  ").await,
            Err(MessageError::Invalid)
        ));
        writer.pool().close().await;
        let reader = Database::connect(&url, 2).await.unwrap();
        let manager = MessageService::new(&reader, boss);
        let receiver = MessageService::new(&reader, b);
        let page = Page {
            offset: 0,
            limit: 10,
        };
        assert!(manager.inbox(page).await.unwrap().is_empty());
        assert!(matches!(
            manager.acknowledge(id).await,
            Err(MessageError::NotFound)
        ));
        let pending = receiver.pending(10).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].sender, a);
        assert_eq!(pending[0].body, body);
        assert_eq!(receiver.pending(1).await.unwrap()[0].id, id);
        org.suspend(b, 1).await.unwrap();
        assert!(matches!(
            receiver.pending(1).await,
            Err(MessageError::Inactive)
        ));
        assert!(matches!(
            receiver.acknowledge(id).await,
            Err(MessageError::Inactive)
        ));
        assert!(matches!(
            manager.send(b, Uuid::new_v4(), body).await,
            Err(MessageError::Inactive)
        ));
        assert!(matches!(
            receiver.send(a, Uuid::new_v4(), body).await,
            Err(MessageError::Inactive)
        ));
        org.resume(b, 2).await.unwrap();
        receiver.acknowledge(id).await.unwrap();
        receiver.acknowledge(id).await.unwrap();
        assert!(receiver.pending(1).await.unwrap().is_empty());
        assert!(receiver.inbox(page).await.unwrap()[0]
            .acknowledged_at
            .is_some());
        manager.send(b, Uuid::new_v4(), "待处理").await.unwrap();
        org.end_employment(b, 3).await.unwrap();
        let new = org.rehire(agent.id, job).await.unwrap();
        assert!(matches!(
            receiver.inbox(page).await,
            Err(MessageError::Inactive)
        ));
        assert!(MessageService::new(&reader, new.snapshot().id)
            .inbox(page)
            .await
            .unwrap()
            .is_empty());
        reader.pool().close().await;
    }
    with_db(check).await;
}

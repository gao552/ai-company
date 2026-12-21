#[path = "postgres/agenda.rs"]
mod agenda;
#[path = "postgres/api.rs"]
mod api;
#[path = "postgres/approval.rs"]
mod approval;
#[path = "postgres/calendar.rs"]
mod calendar;
#[path = "postgres/document.rs"]
mod document;
#[path = "postgres/employees.rs"]
mod employees;
#[path = "postgres/goals.rs"]
mod goals;
#[path = "postgres/input_delivery.rs"]
mod input_delivery;
#[path = "postgres/input_reminders.rs"]
mod input_reminders;
#[path = "postgres/inspection.rs"]
mod inspection;
#[path = "postgres/meeting.rs"]
mod meeting;
#[path = "postgres/memory.rs"]
mod memory;
#[path = "postgres/message.rs"]
mod message;
#[path = "postgres/organization.rs"]
mod organization;
#[path = "postgres/policy.rs"]
mod policy;
#[path = "postgres/preparation.rs"]
mod preparation;
#[path = "postgres/project.rs"]
mod project;
#[path = "postgres/reporting.rs"]
mod reporting;
#[path = "postgres/runtime.rs"]
mod runtime;
#[path = "postgres/semantic.rs"]
mod semantic;
#[path = "postgres/task.rs"]
mod task;
#[path = "postgres/team.rs"]
mod team;

use ai_company_application::ports::{
    Actor, AuditEntry, OrganizationStore, OrganizationTransaction, StoreError,
};
use ai_company_domain::*;
use ai_company_persistence::Database;
use chrono::Utc;
use serde_json::json;
use sqlx::{Executor, PgPool};
use tokio::sync::Barrier;
use uuid::Uuid;

const MIGRATIONS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../migrations");

// Each test owns a fresh schema, including its own SQLx migration history.
async fn with_db(test: impl AsyncFnOnce(&Database)) {
    let url = std::env::var("TEST_DATABASE_URL")
        .expect("set TEST_DATABASE_URL to a dedicated PostgreSQL 16+ test database");
    let schema = format!("org_{}", Uuid::new_v4().simple());
    let sep = if url.contains('?') { '&' } else { '?' };
    let db = Database::connect(&format!("{url}{sep}options[search_path]={schema}"), 5)
        .await
        .unwrap();
    db.pool()
        .execute(format!("CREATE SCHEMA {schema}").as_str())
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT current_schema()")
            .fetch_one(db.pool())
            .await
            .unwrap(),
        schema
    );
    db.migrate(MIGRATIONS).await.unwrap();
    test(&db).await;
    db.pool()
        .execute(format!("DROP SCHEMA {schema} CASCADE").as_str())
        .await
        .unwrap();
    db.pool().close().await;
}

async fn rejected(pool: &PgPool, sql: &str, code: &str) {
    let err = pool.execute(sql).await.unwrap_err();
    assert_eq!(
        err.as_database_error().unwrap().code().as_deref(),
        Some(code),
        "{sql}"
    );
}

#[tokio::test]
async fn migration_is_repeatable_and_enforces_constraints() {
    async fn check(db: &Database) {
        db.migrate(MIGRATIONS).await.unwrap();
        let pool = db.pool();
        let applied: Vec<i64> = sqlx::query_scalar(
            "SELECT version FROM _sqlx_migrations WHERE success ORDER BY version",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        let migrations = sqlx::migrate::Migrator::new(std::path::Path::new(MIGRATIONS))
            .await
            .unwrap();
        let expected: Vec<_> = migrations.iter().map(|m| m.version).collect();
        assert_eq!(applied, expected);
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_tables
            WHERE schemaname=current_schema() AND tablename <> '_sqlx_migrations'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(count, 57);
        let fields: Vec<String> = sqlx::query_scalar(
            "SELECT column_name::text FROM information_schema.columns
             WHERE table_schema=current_schema() AND table_name='role_training'
               AND column_name IN ('completed_at','passed_at')",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(fields, ["completed_at"]);
        pool.execute("INSERT INTO human_principals(display_name) VALUES ('owner')")
            .await
            .unwrap();
        let create =
            "INSERT INTO companies(owner_id,name) SELECT id,'company' FROM human_principals";
        pool.execute(create).await.unwrap();
        rejected(pool, create, "23505").await;
        pool.execute("INSERT INTO departments(name) VALUES ('root')")
            .await
            .unwrap();
        rejected(
            pool,
            "INSERT INTO departments(name) VALUES ('duplicate')",
            "23505",
        )
        .await;
        rejected(pool, "UPDATE departments SET parent_id=id", "23514").await;
        rejected(
            pool,
            "INSERT INTO positions(title,responsibilities) VALUES ('role','{}')",
            "23514",
        )
        .await;
        rejected(
            pool,
            "INSERT INTO agents(name,version) VALUES ('a',0)",
            "23514",
        )
        .await;
        rejected(
            pool,
            "INSERT INTO audit_records(actor_type,action,target_type,target_id)
            VALUES ('human','create','agent',gen_random_uuid())",
            "23514",
        )
        .await;
        for sql in [
            "UPDATE audit_records SET action='rewrite'",
            "DELETE FROM audit_records",
            "TRUNCATE audit_records",
        ] {
            rejected(pool, sql, "42501").await;
        }
        let key="INSERT INTO api_idempotency_keys(principal_type,principal_id,idempotency_key,
            request_method,request_path,request_hash)
                 SELECT 'human',id,'key','POST','/v1/company',decode(repeat('00',32),'hex') FROM human_principals";
        pool.execute(key).await.unwrap();
        rejected(pool, key, "23505").await;
        rejected(
            pool,
            "UPDATE api_idempotency_keys SET state='completed'",
            "23514",
        )
        .await;
    }
    with_db(check).await;
}

async fn setup(db: &Database) -> (Company, Department, Position, Agent) {
    let now = Utc::now();
    let owner_id = HumanId::from_uuid(
        sqlx::query_scalar(
            "INSERT INTO human_principals(display_name) VALUES ('owner') RETURNING id",
        )
        .fetch_one(db.pool())
        .await
        .unwrap(),
    );
    let mut tx = db.begin().await.unwrap();
    assert!(tx.company().await.unwrap().is_none());
    let company = tx
        .insert_company(&Company {
            id: CompanyId::generate(),
            owner_id,
            name: "公司".into(),
            description: String::new(),
            status: EntityStatus::Active,
            version: 1,
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    let dept = tx
        .insert_department(&Department {
            id: DepartmentId::generate(),
            parent_id: None,
            name: "管理层".into(),
            description: String::new(),
            leader_employment_id: None,
            status: EntityStatus::Active,
            version: 1,
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    let position = tx
        .insert_position(&Position {
            id: PositionId::generate(),
            title: "CEO".into(),
            responsibilities: vec!["运营".into()],
            status: EntityStatus::Active,
            version: 1,
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    let agent = tx
        .insert_agent(&Agent {
            id: AgentId::generate(),
            name: "Alice".into(),
            biography: String::new(),
            personality: String::new(),
            version: 1,
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    tx.commit().await.unwrap();
    (company, dept, position, agent)
}

#[tokio::test]
async fn repositories_round_trip_and_rollback_stale_writes() {
    async fn check(db: &Database) {
        let (mut company, mut dept, mut pos, mut agent) = setup(db).await;
        let mut tx = db.begin().await.unwrap();
        assert_eq!(tx.company().await.unwrap().unwrap(), company);
        company.name = "新名称".into();
        company = tx.update_company(&company).await.unwrap();
        pos.responsibilities.push("招聘".into());
        pos = tx.update_position(&pos).await.unwrap();
        let old = agent.clone();
        agent.name = "Alice II".into();
        agent = tx.update_agent(&agent).await.unwrap();
        assert_eq!(agent.version, 2);
        assert!(agent.updated_at > old.updated_at);
        let hire = Employment::new(agent.id, dept.id, pos.id, None, Utc::now()).unwrap();
        let mut hire = tx.insert_employment(&hire).await.unwrap();
        let id = hire.snapshot().id;
        dept.leader_employment_id = Some(id);
        dept = tx.update_department(&dept).await.unwrap();
        let audit = AuditEntry {
            actor: Actor::Human(company.owner_id),
            action: "rename".into(),
            target_type: "agent".into(),
            target_id: agent.id.into_uuid(),
            before: Some(json!({"name":old.name})),
            after: Some(json!({"name":agent.name})),
            reason: None,
            request_id: Uuid::new_v4(),
        };
        tx.append_audit(&audit).await.unwrap();
        tx.commit().await.unwrap();

        let mut tx = db.begin().await.unwrap();
        assert_eq!(tx.company().await.unwrap().unwrap(), company);
        assert_eq!(tx.department(dept.id).await.unwrap().unwrap(), dept);
        assert_eq!(tx.position(pos.id).await.unwrap().unwrap(), pos);
        assert_eq!(tx.employment(id).await.unwrap().unwrap(), hire);
        tx.append_audit(&audit).await.unwrap();
        tx.update_position(&pos).await.unwrap();
        assert!(matches!(
            tx.update_agent(&old).await,
            Err(StoreError::StaleVersion)
        ));
        tx.rollback().await.unwrap();

        let mut tx = db.begin().await.unwrap();
        assert_eq!(tx.agent(agent.id).await.unwrap().unwrap(), agent);
        assert_eq!(tx.position(pos.id).await.unwrap().unwrap(), pos);
        dept.leader_employment_id = None;
        tx.update_department(&dept).await.unwrap();
        hire.suspend().unwrap();
        hire = tx.update_employment(&hire).await.unwrap();
        assert_eq!(hire.snapshot().version, 2);
        let second = Employment::new(agent.id, dept.id, pos.id, None, Utc::now()).unwrap();
        tx.commit().await.unwrap();
        let mut tx = db.begin().await.unwrap();
        assert!(matches!(
            tx.insert_employment(&second).await,
            Err(StoreError::EmploymentConflict)
        ));
        tx.rollback().await.unwrap();

        let mut tx = db.begin().await.unwrap();
        hire.end(Utc::now()).unwrap();
        let ended = tx.update_employment(&hire).await.unwrap();
        assert_eq!(ended.snapshot().status, EmploymentStatus::Ended);
        let new = tx
            .insert_employment(
                &Employment::new(agent.id, dept.id, pos.id, None, Utc::now()).unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(new.snapshot().id, id);
        tx.commit().await.unwrap();
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_records WHERE request_id=$1 AND after->>'name'='Alice II'",
        )
        .bind(audit.request_id)
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(count, 1);
    }
    with_db(check).await;
}

async fn race(pool: &PgPool, sql: &str, constraint: &str) {
    let gate = Barrier::new(2);
    let attempt = async || {
        let mut conn = pool.acquire().await.unwrap();
        gate.wait().await;
        conn.execute(sql).await
    };
    let (left, right) = tokio::join!(attempt(), attempt());
    let error = match (left, right) {
        (Ok(_), Err(e)) | (Err(e), Ok(_)) => e,
        result => panic!("expected one successful insert: {result:?}"),
    };
    assert_eq!(
        error.as_database_error().unwrap().constraint(),
        Some(constraint)
    );
}

#[tokio::test]
async fn concurrent_inserts_and_invalid_employment_edges() {
    async fn check(db: &Database) {
        let (_, dept, pos, agent) = setup(db).await;
        let pool = db.pool();
        let mut tx = db.begin().await.unwrap();
        rejected(pool, "SELECT id FROM companies FOR UPDATE NOWAIT", "55P03").await;
        assert!(tx.company().await.unwrap().is_some());
        tx.commit().await.unwrap();
        let ids = format!("'{}','{}','{}'", agent.id, dept.id, pos.id);
        race(
            pool,
            &format!(
                "INSERT INTO employments(agent_id,department_id,position_id,status)
            VALUES ({ids},'suspended')"
            ),
            "employments_one_unended_per_agent_uq",
        )
        .await;
        for invalid in [
            "status='ended'",
            "ended_at=now()",
            "status='ended',ended_at=joined_at-interval '1 day'",
            "manager_employment_id=id",
        ] {
            rejected(pool, &format!("UPDATE employments SET {invalid}"), "23514").await;
        }
        rejected(
            pool,
            "UPDATE employments SET position_id=gen_random_uuid()",
            "23503",
        )
        .await;
        pool.execute("INSERT INTO departments(name,parent_id) SELECT 'child',id FROM departments")
            .await
            .unwrap();
        rejected(
            pool,
            "UPDATE departments SET leader_employment_id=(SELECT id FROM employments)
            WHERE parent_id IS NOT NULL",
            "23503",
        )
        .await;
        race(
            pool,
            &format!(
                "WITH added AS (INSERT INTO agents(name) VALUES ('boss') RETURNING id)
            INSERT INTO employments(agent_id,department_id,position_id)
            SELECT id,'{}','{}' FROM added",
                dept.id, pos.id
            ),
            "employments_one_active_root_uq",
        )
        .await;
    }
    with_db(check).await;
}

#[tokio::test]
async fn credential_lifecycle() {
    async fn check(db: &Database) {
        let token = db.init_owner("owner").await.unwrap();
        use ai_company_application::ports::CredentialStore;
        assert_eq!(token.len(), 64);
        assert!(db.authenticate(&token).await.unwrap().unwrap().owner);
        assert!(db.init_owner("duplicate").await.is_err());
        let stored: String = sqlx::query_scalar("SELECT secret_hash FROM human_credentials")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_ne!(stored, token);
        let second = db.rotate_owner_token().await.unwrap();
        assert_ne!(second, token);
        assert!(db.authenticate(&token).await.unwrap().is_none());
        assert!(db.authenticate(&second).await.unwrap().is_some());
        db.revoke_owner_tokens().await.unwrap();
        assert!(db.authenticate(&second).await.unwrap().is_none());
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM human_credentials WHERE revoked_at IS NULL")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(count, 0);
    }
    with_db(check).await;
}
#[tokio::test]
async fn idempotent_request_commits_only_with_response() {
    use ai_company_application::{
        ports::CredentialStore,
        request::{RequestStore, SavedResponse, WriteRequest},
    };
    async fn check(db: &Database) {
        let token = db.init_owner("owner").await.unwrap();
        let p = db.authenticate(&token).await.unwrap().unwrap();
        let req = WriteRequest {
            key: "init".into(),
            method: "POST".into(),
            path: "/company".into(),
            hash: [1; 32],
        };
        let begin = async || {
            RequestStore::start(db.begin().await.unwrap(), p, Uuid::new_v4(), Some(&req))
                .await
                .unwrap()
        };
        let abandoned = begin().await.ok().unwrap();
        abandoned
            .service()
            .initialize("公司", "", "根")
            .await
            .unwrap();
        drop(abandoned);
        let live = begin().await.ok().unwrap();
        live.service().initialize("公司", "", "根").await.unwrap();
        live.commit(Some((
            &req.key,
            &SavedResponse {
                status: 200,
                body: json!({"first":true}),
            },
        )))
        .await
        .unwrap();
        let replay = begin().await.err().unwrap();
        assert_eq!(replay.body, json!({"first":true}));
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM audit_records")
                .fetch_one(db.pool())
                .await
                .unwrap(),
            1
        );
    }
    with_db(check).await;
}

#[tokio::test]
async fn dropped_connection_releases_company_lock_and_discards_uncommitted_rows() {
    use sqlx::Connection;
    async fn check(db: &Database) {
        let (company, _, _, _) = setup(db).await;
        let mut interrupted = db.pool().acquire().await.unwrap().detach();
        interrupted.execute("BEGIN").await.unwrap();
        interrupted
            .execute("UPDATE companies SET name='uncommitted',version=version+1")
            .await
            .unwrap();
        interrupted
            .execute(
                "INSERT INTO audit_records(actor_type,action,target_type,target_id)
            SELECT 'system','interrupted','company',id FROM companies",
            )
            .await
            .unwrap();
        rejected(
            db.pool(),
            "SELECT id FROM companies FOR UPDATE NOWAIT",
            "55P03",
        )
        .await;
        // 仅关闭本测试持有的连接，让 PostgreSQL 回滚未结束事务。
        interrupted.close_hard().await.unwrap();
        let mut other = db.pool().begin().await.unwrap();
        other.execute("SET LOCAL lock_timeout='5s'").await.unwrap();
        let row: (String, i32) = sqlx::query_as("SELECT name,version FROM companies FOR UPDATE")
            .fetch_one(&mut *other)
            .await
            .unwrap();
        assert_eq!(row, (company.name, company.version));
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM audit_records WHERE action='interrupted'")
                .fetch_one(&mut *other)
                .await
                .unwrap();
        assert_eq!(count, 0);
        other.commit().await.unwrap();
    }
    with_db(check).await;
}

use ai_company_application::ports::{
    Actor, AuditEntry, EmploymentFilter, OrganizationStore, OrganizationTransaction, Page,
    StoreError, StoreResult,
};
use ai_company_application::request::{SavedResponse, WriteRequest};
use ai_company_domain::{
    Agent, AgentId, Company, CompanyId, Department, DepartmentId, Employment, EmploymentId,
    EmploymentSnapshot, EmploymentStatus, EntityStatus, HumanId, Position, PositionId,
};
use async_trait::async_trait;
use sqlx::{postgres::PgRow, types::Json, Postgres, Row, Transaction};
use uuid::Uuid;

use crate::Database;

pub struct PgOrganization<'db> {
    pub(super) tx: Transaction<'db, Postgres>,
    pub(super) company: Option<Company>,
    pub(super) db: Database,
    pub(super) fulfilled: Option<Uuid>,
}

pub(super) fn db_error(error: sqlx::Error) -> StoreError {
    if let Some(db) = error.as_database_error() {
        if db.code().as_deref() == Some("55P03") {
            return StoreError::LockUnavailable;
        }
        if let Some(name) = db.constraint() {
            return match name {
                "companies_singleton_uq" | "companies_pkey" => StoreError::CompanyExists,
                "departments_one_root_uq" => StoreError::RootDepartmentConflict,
                "employments_one_active_root_uq" => StoreError::RootLeaderConflict,
                "employments_one_unended_per_agent_uq" => StoreError::EmploymentConflict,
                _ => StoreError::Constraint(name.to_owned()),
            };
        }
    }
    StoreError::Database(Box::new(error))
}

fn status_name(status: EntityStatus) -> &'static str {
    match status {
        EntityStatus::Active => "active",
        EntityStatus::Archived => "archived",
    }
}

fn employment_status_name(status: EmploymentStatus) -> &'static str {
    match status {
        EmploymentStatus::Active => "active",
        EmploymentStatus::Suspended => "suspended",
        EmploymentStatus::Ended => "ended",
    }
}

fn status(row: &PgRow) -> StoreResult<EntityStatus> {
    match row.try_get("status").map_err(db_error)? {
        "active" => Ok(EntityStatus::Active),
        "archived" => Ok(EntityStatus::Archived),
        _ => Err(StoreError::Constraint("invalid entity status".into())),
    }
}

fn employment_status(row: &PgRow) -> StoreResult<EmploymentStatus> {
    match row.try_get("status").map_err(db_error)? {
        "active" => Ok(EmploymentStatus::Active),
        "suspended" => Ok(EmploymentStatus::Suspended),
        "ended" => Ok(EmploymentStatus::Ended),
        _ => Err(StoreError::Constraint("invalid employment status".into())),
    }
}

fn read_company(row: PgRow) -> StoreResult<Company> {
    Ok(Company {
        id: CompanyId::from_uuid(row.try_get("id").map_err(db_error)?),
        owner_id: HumanId::from_uuid(row.try_get("owner_id").map_err(db_error)?),
        name: row.try_get("name").map_err(db_error)?,
        description: row.try_get("description").map_err(db_error)?,
        status: status(&row)?,
        version: row.try_get("version").map_err(db_error)?,
        created_at: row.try_get("created_at").map_err(db_error)?,
        updated_at: row.try_get("updated_at").map_err(db_error)?,
    })
}

fn read_agent(row: PgRow) -> StoreResult<Agent> {
    Ok(Agent {
        id: AgentId::from_uuid(row.try_get("id").map_err(db_error)?),
        name: row.try_get("name").map_err(db_error)?,
        biography: row.try_get("biography").map_err(db_error)?,
        personality: row.try_get("personality").map_err(db_error)?,
        version: row.try_get("version").map_err(db_error)?,
        created_at: row.try_get("created_at").map_err(db_error)?,
        updated_at: row.try_get("updated_at").map_err(db_error)?,
    })
}

fn read_department(row: PgRow) -> StoreResult<Department> {
    Ok(Department {
        id: DepartmentId::from_uuid(row.try_get("id").map_err(db_error)?),
        parent_id: row
            .try_get::<Option<Uuid>, _>("parent_id")
            .map_err(db_error)?
            .map(DepartmentId::from_uuid),
        name: row.try_get("name").map_err(db_error)?,
        description: row.try_get("description").map_err(db_error)?,
        leader_employment_id: row
            .try_get::<Option<Uuid>, _>("leader_employment_id")
            .map_err(db_error)?
            .map(EmploymentId::from_uuid),
        status: status(&row)?,
        version: row.try_get("version").map_err(db_error)?,
        created_at: row.try_get("created_at").map_err(db_error)?,
        updated_at: row.try_get("updated_at").map_err(db_error)?,
    })
}

fn read_position(row: PgRow) -> StoreResult<Position> {
    Ok(Position {
        id: PositionId::from_uuid(row.try_get("id").map_err(db_error)?),
        title: row.try_get("title").map_err(db_error)?,
        responsibilities: row
            .try_get::<Json<Vec<String>>, _>("responsibilities")
            .map_err(db_error)?
            .0,
        status: status(&row)?,
        version: row.try_get("version").map_err(db_error)?,
        created_at: row.try_get("created_at").map_err(db_error)?,
        updated_at: row.try_get("updated_at").map_err(db_error)?,
    })
}

fn read_employment(row: PgRow) -> StoreResult<Employment> {
    Ok(Employment::restore(EmploymentSnapshot {
        id: EmploymentId::from_uuid(row.try_get("id").map_err(db_error)?),
        agent_id: AgentId::from_uuid(row.try_get("agent_id").map_err(db_error)?),
        department_id: DepartmentId::from_uuid(row.try_get("department_id").map_err(db_error)?),
        position_id: PositionId::from_uuid(row.try_get("position_id").map_err(db_error)?),
        manager_employment_id: row
            .try_get::<Option<Uuid>, _>("manager_employment_id")
            .map_err(db_error)?
            .map(EmploymentId::from_uuid),
        status: employment_status(&row)?,
        joined_at: row.try_get("joined_at").map_err(db_error)?,
        ended_at: row.try_get("ended_at").map_err(db_error)?,
        version: row.try_get("version").map_err(db_error)?,
        created_at: row.try_get("created_at").map_err(db_error)?,
        updated_at: row.try_get("updated_at").map_err(db_error)?,
    })?)
}

#[async_trait]
impl OrganizationStore for Database {
    type Transaction = PgOrganization<'static>;

    async fn begin(&self) -> StoreResult<Self::Transaction> {
        let mut tx = self.pool.begin().await.map_err(db_error)?;
        let company = sqlx::query("SELECT * FROM companies FOR UPDATE")
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?
            .map(read_company)
            .transpose()?;
        Ok(PgOrganization {
            tx,
            company,
            db: self.clone(),
            fulfilled: None,
        })
    }
}

#[async_trait]
impl OrganizationTransaction for PgOrganization<'_> {
    async fn valid_owner(
        &mut self,
        principal: ai_company_application::ports::Principal,
    ) -> StoreResult<bool> {
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM human_principals h JOIN human_credentials c ON h.id=c.human_id
           WHERE h.id=$1 AND h.is_owner AND h.status='active' AND c.id=$2 AND c.revoked_at IS NULL
           AND c.credential_type='bearer_token' AND (c.expires_at IS NULL OR c.expires_at>clock_timestamp()) FOR SHARE)")
            .bind(principal.human.into_uuid()).bind(principal.credential).fetch_one(&mut *self.tx).await.map_err(db_error)
    }

    async fn active_human(&mut self, id: HumanId) -> StoreResult<bool> {
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM human_principals WHERE id=$1 AND status='active' FOR SHARE)")
            .bind(id.into_uuid()).fetch_one(&mut *self.tx).await.map_err(db_error)
    }

    async fn company(&mut self) -> StoreResult<Option<Company>> {
        Ok(self.company.clone())
    }

    async fn insert_company(&mut self, value: &Company) -> StoreResult<Company> {
        if self.company.is_some() {
            return Err(StoreError::CompanyExists);
        }

        let row = sqlx::query(
            "INSERT INTO companies (id, owner_id, name, description, status)
             VALUES ($1, $2, $3, $4, $5) RETURNING *",
        )
        .bind(value.id.into_uuid())
        .bind(value.owner_id.into_uuid())
        .bind(&value.name)
        .bind(&value.description)
        .bind(status_name(value.status))
        .fetch_one(&mut *self.tx)
        .await
        .map_err(db_error)?;
        let company = read_company(row)?;
        self.company = Some(company.clone());
        Ok(company)
    }

    async fn update_company(&mut self, value: &Company) -> StoreResult<Company> {
        self.company.as_ref().ok_or(StoreError::NotInitialized)?;

        let row = sqlx::query(
            "UPDATE companies SET name = $1, description = $2, status = $3,
             version = version + 1, updated_at = clock_timestamp()
             WHERE id = $4 AND version = $5 RETURNING *",
        )
        .bind(&value.name)
        .bind(&value.description)
        .bind(status_name(value.status))
        .bind(value.id.into_uuid())
        .bind(value.version)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_error)?
        .ok_or(StoreError::StaleVersion)?;
        let company = read_company(row)?;
        self.company = Some(company.clone());
        Ok(company)
    }

    async fn agent(&mut self, id: AgentId) -> StoreResult<Option<Agent>> {
        sqlx::query("SELECT * FROM agents WHERE id = $1")
            .bind(id.into_uuid())
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(db_error)?
            .map(read_agent)
            .transpose()
    }

    async fn insert_agent(&mut self, value: &Agent) -> StoreResult<Agent> {
        self.company.as_ref().ok_or(StoreError::NotInitialized)?;

        let row = sqlx::query(
            "INSERT INTO agents (id, name, biography, personality)
             VALUES ($1, $2, $3, $4) RETURNING *",
        )
        .bind(value.id.into_uuid())
        .bind(&value.name)
        .bind(&value.biography)
        .bind(&value.personality)
        .fetch_one(&mut *self.tx)
        .await
        .map_err(db_error)?;
        read_agent(row)
    }

    async fn update_agent(&mut self, value: &Agent) -> StoreResult<Agent> {
        self.company.as_ref().ok_or(StoreError::NotInitialized)?;

        let row = sqlx::query(
            "UPDATE agents SET name = $1, biography = $2, personality = $3,
             version = version + 1, updated_at = clock_timestamp()
             WHERE id = $4 AND version = $5 RETURNING *",
        )
        .bind(&value.name)
        .bind(&value.biography)
        .bind(&value.personality)
        .bind(value.id.into_uuid())
        .bind(value.version)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_error)?
        .ok_or(StoreError::StaleVersion)?;
        read_agent(row)
    }

    async fn departments(&mut self) -> StoreResult<Vec<Department>> {
        sqlx::query("SELECT * FROM departments ORDER BY name, id")
            .fetch_all(&mut *self.tx)
            .await
            .map_err(db_error)?
            .into_iter()
            .map(read_department)
            .collect()
    }

    async fn department_in_use(&mut self, id: DepartmentId) -> StoreResult<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM departments WHERE parent_id=$1 AND status='active')
            OR EXISTS(SELECT 1 FROM employments WHERE department_id=$1 AND ended_at IS NULL)",
        )
        .bind(id.into_uuid())
        .fetch_one(&mut *self.tx)
        .await
        .map_err(db_error)
    }

    async fn department(&mut self, id: DepartmentId) -> StoreResult<Option<Department>> {
        sqlx::query("SELECT * FROM departments WHERE id = $1")
            .bind(id.into_uuid())
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(db_error)?
            .map(read_department)
            .transpose()
    }

    async fn insert_department(&mut self, value: &Department) -> StoreResult<Department> {
        self.company.as_ref().ok_or(StoreError::NotInitialized)?;
        value.validate()?;
        let row = sqlx::query("INSERT INTO departments (id, parent_id, name, description, leader_employment_id, status)
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING *")
        .bind(value.id.into_uuid())
        .bind(value.parent_id.map(DepartmentId::into_uuid))
        .bind(&value.name)
        .bind(&value.description)
        .bind(value.leader_employment_id.map(EmploymentId::into_uuid))
        .bind(status_name(value.status))
        .fetch_one(&mut *self.tx).await.map_err(db_error)?;
        read_department(row)
    }

    async fn update_department(&mut self, value: &Department) -> StoreResult<Department> {
        self.company.as_ref().ok_or(StoreError::NotInitialized)?;
        value.validate()?;
        let row = sqlx::query("UPDATE departments SET parent_id = $1, name = $2, description = $3, leader_employment_id = $4, status = $5,
             version = version + 1, updated_at = clock_timestamp()
             WHERE id = $6 AND version = $7 RETURNING *")
        .bind(value.parent_id.map(DepartmentId::into_uuid))
        .bind(&value.name)
        .bind(&value.description)
        .bind(value.leader_employment_id.map(EmploymentId::into_uuid))
        .bind(status_name(value.status))
        .bind(value.id.into_uuid()).bind(value.version)
        .fetch_optional(&mut *self.tx).await.map_err(db_error)?.ok_or(StoreError::StaleVersion)?;
        read_department(row)
    }

    async fn positions(&mut self) -> StoreResult<Vec<Position>> {
        sqlx::query("SELECT * FROM positions ORDER BY title, id")
            .fetch_all(&mut *self.tx)
            .await
            .map_err(db_error)?
            .into_iter()
            .map(read_position)
            .collect()
    }

    async fn position_in_use(&mut self, id: PositionId) -> StoreResult<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM employments WHERE position_id=$1 AND ended_at IS NULL)",
        )
        .bind(id.into_uuid())
        .fetch_one(&mut *self.tx)
        .await
        .map_err(db_error)
    }

    async fn position(&mut self, id: PositionId) -> StoreResult<Option<Position>> {
        sqlx::query("SELECT * FROM positions WHERE id = $1")
            .bind(id.into_uuid())
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(db_error)?
            .map(read_position)
            .transpose()
    }

    async fn insert_position(&mut self, value: &Position) -> StoreResult<Position> {
        self.company.as_ref().ok_or(StoreError::NotInitialized)?;

        let row = sqlx::query(
            "INSERT INTO positions (id, title, responsibilities, status)
             VALUES ($1, $2, $3, $4) RETURNING *",
        )
        .bind(value.id.into_uuid())
        .bind(&value.title)
        .bind(Json(&value.responsibilities))
        .bind(status_name(value.status))
        .fetch_one(&mut *self.tx)
        .await
        .map_err(db_error)?;
        read_position(row)
    }

    async fn update_position(&mut self, value: &Position) -> StoreResult<Position> {
        self.company.as_ref().ok_or(StoreError::NotInitialized)?;

        let row = sqlx::query(
            "UPDATE positions SET title = $1, responsibilities = $2, status = $3,
             version = version + 1, updated_at = clock_timestamp()
             WHERE id = $4 AND version = $5 RETURNING *",
        )
        .bind(&value.title)
        .bind(Json(&value.responsibilities))
        .bind(status_name(value.status))
        .bind(value.id.into_uuid())
        .bind(value.version)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_error)?
        .ok_or(StoreError::StaleVersion)?;
        read_position(row)
    }

    async fn agents(&mut self, filter: EmploymentFilter, page: Page) -> StoreResult<Vec<Agent>> {
        // 先选定当前任职（离职后取最后一份），再过滤，避免旧任职重复命中。
        sqlx::query(
            "SELECT a.* FROM agents a LEFT JOIN LATERAL (
            SELECT department_id, position_id, status FROM employments WHERE agent_id=a.id
            ORDER BY (ended_at IS NULL) DESC, joined_at DESC, created_at DESC, id DESC LIMIT 1
        ) e ON true WHERE ($1::uuid IS NULL OR a.id=$1)
            AND ($2::uuid IS NULL OR e.department_id=$2)
            AND ($3::uuid IS NULL OR e.position_id=$3)
            AND ($4::text IS NULL OR e.status=$4)
            ORDER BY a.created_at, a.id LIMIT $5 OFFSET $6",
        )
        .bind(filter.agent_id.map(AgentId::into_uuid))
        .bind(filter.department_id.map(DepartmentId::into_uuid))
        .bind(filter.position_id.map(PositionId::into_uuid))
        .bind(filter.status.map(employment_status_name))
        .bind(i64::from(page.limit))
        .bind(i64::from(page.offset))
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_error)?
        .into_iter()
        .map(read_agent)
        .collect()
    }

    async fn employment_history(
        &mut self,
        filter: EmploymentFilter,
        page: Page,
    ) -> StoreResult<Vec<Employment>> {
        sqlx::query(
            "SELECT * FROM employments WHERE ($1::uuid IS NULL OR agent_id=$1)
            AND ($2::uuid IS NULL OR department_id=$2)
            AND ($3::uuid IS NULL OR position_id=$3)
            AND ($4::text IS NULL OR status=$4)
            ORDER BY joined_at DESC, created_at DESC, id DESC LIMIT $5 OFFSET $6",
        )
        .bind(filter.agent_id.map(AgentId::into_uuid))
        .bind(filter.department_id.map(DepartmentId::into_uuid))
        .bind(filter.position_id.map(PositionId::into_uuid))
        .bind(filter.status.map(employment_status_name))
        .bind(i64::from(page.limit))
        .bind(i64::from(page.offset))
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_error)?
        .into_iter()
        .map(read_employment)
        .collect()
    }

    async fn current_employment(&mut self, agent: AgentId) -> StoreResult<Option<Employment>> {
        sqlx::query("SELECT * FROM employments WHERE agent_id=$1 AND ended_at IS NULL")
            .bind(agent.into_uuid())
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(db_error)?
            .map(read_employment)
            .transpose()
    }

    async fn counts(&mut self) -> StoreResult<ai_company_application::ports::OrganizationCounts> {
        let row = sqlx::query(
            "SELECT
            (SELECT count(*) FROM departments WHERE status='active') AS departments,
            (SELECT count(*) FROM positions WHERE status='active') AS positions,
            count(*) FILTER (WHERE ended_at IS NULL) AS employees,
            count(*) FILTER (WHERE status='active') AS active,
            count(*) FILTER (WHERE status='suspended') AS suspended,
            count(*) FILTER (WHERE status='ended') AS ended,
            (SELECT count(*) FROM approval_requests WHERE status='pending') AS pending,
            (SELECT a.name FROM employments e JOIN agents a ON a.id=e.agent_id
                WHERE e.status='active' AND e.manager_employment_id IS NULL) AS leader
            FROM employments",
        )
        .fetch_one(&mut *self.tx)
        .await
        .map_err(db_error)?;
        Ok(ai_company_application::ports::OrganizationCounts {
            departments: row.try_get("departments").map_err(db_error)?,
            positions: row.try_get("positions").map_err(db_error)?,
            employees: row.try_get("employees").map_err(db_error)?,
            active: row.try_get("active").map_err(db_error)?,
            suspended: row.try_get("suspended").map_err(db_error)?,
            ended: row.try_get("ended").map_err(db_error)?,
            pending: row.try_get("pending").map_err(db_error)?,
            leader: row.try_get("leader").map_err(db_error)?,
        })
    }

    async fn current_agents(&mut self) -> StoreResult<Vec<Agent>> {
        sqlx::query(
            "SELECT a.* FROM agents a JOIN employments e ON e.agent_id=a.id
            WHERE e.ended_at IS NULL ORDER BY a.name,a.id",
        )
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_error)?
        .into_iter()
        .map(read_agent)
        .collect()
    }

    async fn unended_employments(&mut self) -> StoreResult<Vec<Employment>> {
        sqlx::query("SELECT * FROM employments WHERE ended_at IS NULL ORDER BY id")
            .fetch_all(&mut *self.tx)
            .await
            .map_err(db_error)?
            .into_iter()
            .map(read_employment)
            .collect()
    }

    async fn active_root(&mut self) -> StoreResult<Option<EmploymentId>> {
        sqlx::query_scalar(
            "SELECT id FROM employments WHERE status='active' AND manager_employment_id IS NULL",
        )
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_error)
        .map(|id| id.map(EmploymentId::from_uuid))
    }

    async fn has_reports(&mut self, manager: EmploymentId) -> StoreResult<bool> {
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM employments WHERE manager_employment_id=$1 AND ended_at IS NULL)")
            .bind(manager.into_uuid()).fetch_one(&mut *self.tx).await.map_err(db_error)
    }

    async fn employment(&mut self, id: EmploymentId) -> StoreResult<Option<Employment>> {
        sqlx::query("SELECT * FROM employments WHERE id = $1")
            .bind(id.into_uuid())
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(db_error)?
            .map(read_employment)
            .transpose()
    }

    async fn insert_employment(&mut self, value: &Employment) -> StoreResult<Employment> {
        self.company.as_ref().ok_or(StoreError::NotInitialized)?;
        let value = value.snapshot();
        let row = sqlx::query("INSERT INTO employments (id, agent_id, department_id, position_id, manager_employment_id, status, joined_at, ended_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING *")
        .bind(value.id.into_uuid())
        .bind(value.agent_id.into_uuid())
        .bind(value.department_id.into_uuid())
        .bind(value.position_id.into_uuid())
        .bind(value.manager_employment_id.map(EmploymentId::into_uuid))
        .bind(employment_status_name(value.status))
        .bind(value.joined_at)
        .bind(value.ended_at)
        .fetch_one(&mut *self.tx).await.map_err(db_error)?;
        read_employment(row)
    }

    async fn update_employment(&mut self, value: &Employment) -> StoreResult<Employment> {
        self.company.as_ref().ok_or(StoreError::NotInitialized)?;
        let value = value.snapshot();
        let row = sqlx::query("UPDATE employments SET department_id = $1, position_id = $2, manager_employment_id = $3, status = $4, ended_at = $5,
             version = version + 1, updated_at = clock_timestamp()
             WHERE id = $6 AND version = $7 AND status <> 'ended' AND agent_id = $8 RETURNING *")
        .bind(value.department_id.into_uuid())
        .bind(value.position_id.into_uuid())
        .bind(value.manager_employment_id.map(EmploymentId::into_uuid))
        .bind(employment_status_name(value.status))
        .bind(value.ended_at)
        .bind(value.id.into_uuid()).bind(value.version).bind(value.agent_id.into_uuid())
        .fetch_optional(&mut *self.tx).await.map_err(db_error)?.ok_or(StoreError::StaleVersion)?;
        read_employment(row)
    }

    async fn reserve(
        &mut self,
        principal: HumanId,
        req: &WriteRequest,
    ) -> StoreResult<Option<SavedResponse>> {
        let inserted = sqlx::query(
            "INSERT INTO api_idempotency_keys
            (principal_type,principal_id,idempotency_key,request_method,request_path,request_hash)
            VALUES ('human',$1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
        )
        .bind(principal.into_uuid())
        .bind(&req.key)
        .bind(&req.method)
        .bind(&req.path)
        .bind(req.hash.as_slice())
        .execute(&mut *self.tx)
        .await
        .map_err(db_error)?
        .rows_affected();
        if inserted == 1 {
            return Ok(None);
        }
        let row = sqlx::query(
            "SELECT response_status,response_body FROM api_idempotency_keys
            WHERE principal_type='human' AND principal_id=$1 AND idempotency_key=$2
              AND request_method=$3 AND request_path=$4 AND request_hash=$5 AND state='completed'",
        )
        .bind(principal.into_uuid())
        .bind(&req.key)
        .bind(&req.method)
        .bind(&req.path)
        .bind(req.hash.as_slice())
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_error)?
        .ok_or(StoreError::IdempotencyConflict)?;
        Ok(Some(SavedResponse {
            status: row.try_get("response_status").map_err(db_error)?,
            body: row.try_get("response_body").map_err(db_error)?,
        }))
    }

    async fn complete(
        &mut self,
        principal: HumanId,
        key: &str,
        response: &SavedResponse,
    ) -> StoreResult<()> {
        sqlx::query("UPDATE api_idempotency_keys SET state='completed',response_status=$3,
             response_body=$4,completed_at=clock_timestamp()
             WHERE principal_type='human' AND principal_id=$1 AND idempotency_key=$2 AND state='in_progress' RETURNING principal_id")
            .bind(principal.into_uuid()).bind(key).bind(response.status).bind(&response.body)
            .fetch_one(&mut *self.tx).await.map_err(db_error)?;
        Ok(())
    }

    async fn audits(
        &mut self,
        page: Page,
    ) -> StoreResult<Vec<ai_company_application::ports::AuditRecord>> {
        use ai_company_application::ports::AuditRecord;
        let rows = sqlx::query(
            "SELECT * FROM audit_records ORDER BY occurred_at DESC,id DESC LIMIT $1 OFFSET $2",
        )
        .bind(i64::from(page.limit))
        .bind(i64::from(page.offset))
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_error)?;
        rows.into_iter()
            .map(|r| {
                let actor = match r.try_get("actor_type").map_err(db_error)? {
                    "human" => Actor::Human(HumanId::from_uuid(
                        r.try_get("actor_human_id").map_err(db_error)?,
                    )),
                    "agent" => Actor::Agent(AgentId::from_uuid(
                        r.try_get("actor_agent_id").map_err(db_error)?,
                    )),
                    "system" => Actor::System,
                    _ => return Err(StoreError::Constraint("audit_actor_shape_check".into())),
                };
                Ok(AuditRecord {
                    id: r.try_get("id").map_err(db_error)?,
                    occurred_at: r.try_get("occurred_at").map_err(db_error)?,
                    entry: AuditEntry {
                        actor,
                        action: r.try_get("action").map_err(db_error)?,
                        target_type: r.try_get("target_type").map_err(db_error)?,
                        target_id: r.try_get("target_id").map_err(db_error)?,
                        before: r.try_get("before").map_err(db_error)?,
                        after: r.try_get("after").map_err(db_error)?,
                        reason: r.try_get("reason").map_err(db_error)?,
                        request_id: r.try_get("request_id").map_err(db_error)?,
                    },
                })
            })
            .collect()
    }

    async fn append_audit(&mut self, entry: &AuditEntry) -> StoreResult<()> {
        self.company.as_ref().ok_or(StoreError::NotInitialized)?;
        let (kind, human, agent) = match entry.actor {
            Actor::Human(id) => ("human", Some(id.into_uuid()), None),
            Actor::Agent(id) => ("agent", None, Some(id.into_uuid())),
            Actor::System => ("system", None, None),
        };
        sqlx::query(
            "INSERT INTO audit_records (actor_type,actor_human_id,actor_agent_id,action,
                     target_type,target_id,before,after,reason,request_id)
                     VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
        )
        .bind(kind)
        .bind(human)
        .bind(agent)
        .bind(&entry.action)
        .bind(&entry.target_type)
        .bind(entry.target_id)
        .bind(&entry.before)
        .bind(&entry.after)
        .bind(&entry.reason)
        .bind(entry.request_id)
        .execute(&mut *self.tx)
        .await
        .map_err(db_error)?;
        Ok(())
    }
    async fn issue_employee_token(
        &mut self,
        owner: HumanId,
        request_id: Uuid,
        employment: EmploymentId,
        ttl_seconds: i64,
    ) -> StoreResult<Option<String>> {
        crate::employee::issue_token_in_tx(&mut self.tx, owner, request_id, employment, ttl_seconds)
            .await
    }
    async fn revoke_employee_tokens(
        &mut self,
        owner: HumanId,
        request_id: Uuid,
        employment: EmploymentId,
    ) -> StoreResult<bool> {
        crate::employee::revoke_tokens_in_tx(&mut self.tx, owner, request_id, employment).await
    }
    async fn hiring_requests(
        &mut self,
        status: Option<ai_company_application::employee::HiringRequestStatus>,
        page: Page,
    ) -> StoreResult<Vec<ai_company_application::employee::HiringRequest>> {
        crate::employee::list_hiring_in_tx(&mut self.tx, status, page).await
    }
    async fn resolve_hiring_request(
        &mut self,
        owner: HumanId,
        id: Uuid,
        expected: i32,
        status: ai_company_application::employee::HiringRequestStatus,
        request_id: Uuid,
    ) -> Result<
        ai_company_application::employee::HiringRequest,
        ai_company_application::employee::EmployeeToolError,
    > {
        let result = crate::employee::resolve_hiring_in_tx(
            &mut self.tx,
            owner,
            id,
            expected,
            status,
            request_id,
        )
        .await?;
        if status == ai_company_application::employee::HiringRequestStatus::Fulfilled {
            self.fulfilled = Some(id);
        }
        Ok(result)
    }
    async fn commit(self) -> StoreResult<()> {
        self.tx.commit().await.map_err(db_error)?;
        if let Some(id) = self.fulfilled {
            self.db.import_training(Some(id)).await;
        }
        Ok(())
    }
    async fn rollback(self) -> StoreResult<()> {
        self.tx.rollback().await.map_err(db_error)
    }
}

// The reservation and resource creation commit together. A conflicting insert
// waits for the first writer, then reads the committed resource ID.
pub(super) async fn reserve_tool(
    tx: &mut Transaction<'_, Postgres>,
    kind: &str,
    actor: Uuid,
    key: &str,
    payload: serde_json::Value,
    id: Uuid,
) -> StoreResult<Option<Uuid>> {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(payload.to_string().as_bytes()).to_vec();
    let inserted = sqlx::query(
        "INSERT INTO tool_requests(actor_kind,actor_id,request_key,fingerprint,resource_id)
        VALUES ($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
    )
    .bind(kind)
    .bind(actor)
    .bind(key)
    .bind(&digest)
    .bind(id)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    if inserted.rows_affected() == 1 {
        return Ok(None);
    }
    let existing=sqlx::query_scalar("SELECT resource_id FROM tool_requests WHERE actor_kind=$1 AND actor_id=$2 AND request_key=$3 AND fingerprint=$4")
        .bind(kind).bind(actor).bind(key).bind(&digest).fetch_optional(&mut **tx).await.map_err(db_error)?;
    existing.map(Some).ok_or(StoreError::IdempotencyConflict)
}

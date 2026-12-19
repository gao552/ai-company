use crate::{repository::db_error, Database};
use ai_company_application::{
    employee::{EmployeeToolError as Error, Result},
    material::{valid_ids, MaterialStore, Preview, Upload, MAX_IMAGES, MAX_TEXT},
    ports::{StoreError, StoreResult},
};
use ai_company_domain::{task::Participant, EmploymentId};
use async_trait::async_trait;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

type Tx<'a> = Transaction<'a, Postgres>;

pub(super) async fn principal(
    tx: &mut Tx<'_>,
    actor: Participant,
) -> Result<(Option<Uuid>, Option<Uuid>)> {
    match actor {
        Participant::Human(h) => {
            crate::employee::require_owner(tx, h).await?;
            Ok((Some(h.into_uuid()), None))
        }
        Participant::Employee(e) => {
            sqlx::query("SELECT id FROM employments WHERE id=$1 AND status='active' FOR SHARE")
                .bind(e.into_uuid())
                .fetch_optional(&mut **tx)
                .await
                .map_err(db_error)?
                .ok_or(Error::Forbidden)?;
            Ok((None, Some(e.into_uuid())))
        }
    }
}

// Only authors or explicitly authorized consultation recipients may share.
pub(super) async fn can_share(
    tx: &mut Tx<'_>,
    host: Option<Uuid>,
    ids: &[Uuid],
) -> StoreResult<bool> {
    can_discuss(tx, host, ids, None).await
}

pub(super) async fn can_discuss(
    tx: &mut Tx<'_>,
    host: Option<Uuid>,
    ids: &[Uuid],
    origin: Option<Uuid>,
) -> StoreResult<bool> {
    if !valid_ids(ids) {
        return Ok(false);
    }
    if ids.is_empty() {
        return Ok(true);
    }
    let row = sqlx::query(
        "SELECT count(*) AS n,sum(jsonb_array_length(previews)) AS images,
         sum(char_length(excerpt)) AS chars FROM meeting_materials
         WHERE id=ANY($1) AND (author IS NOT DISTINCT FROM $2 OR EXISTS(
             SELECT FROM employee_plans p JOIN material_shares s ON p.id=s.plan_id
             WHERE p.job_id=$3 AND p.employment_id=$2 AND p.closed_at IS NULL AND p.allow_sharing
                 AND s.material_id=meeting_materials.id))",
    )
    .bind(ids)
    .bind(host)
    .bind(origin)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(row.get::<i64, _>("n") == ids.len() as i64
        && row.get::<i64, _>("images") <= MAX_IMAGES as i64
        && row.get::<i64, _>("chars") <= MAX_TEXT as i64)
}

pub(super) async fn share(
    tx: &mut Tx<'_>,
    meeting: Option<Uuid>,
    opening: Option<Uuid>,
    ids: &[Uuid],
) -> StoreResult<()> {
    if !ids.is_empty() {
        sqlx::query(
            "INSERT INTO material_shares(material_id,meeting_id,opening_job,ordinal)
            SELECT id,$1,$2,n FROM unnest($3::uuid[]) WITH ORDINALITY AS s(id,n)",
        )
        .bind(meeting)
        .bind(opening)
        .bind(ids)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    }
    Ok(())
}

#[async_trait]
impl MaterialStore for Database {
    async fn upload(&self, actor: Participant, upload: Upload) -> Result<Value> {
        let item = upload.validate()?;
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let (owner, author) = principal(&mut tx, actor).await?;
        let hash = hex::encode(Sha256::digest(&item.bytes));
        let id:Uuid=sqlx::query_scalar("INSERT INTO meeting_materials(owner_id,author,name,kind,content,sha256,excerpt,previews)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8) RETURNING id")
            .bind(owner).bind(author).bind(&item.name).bind(&item.kind).bind(&item.bytes).bind(&hash)
            .bind(&item.excerpt).bind(json!(&item.previews)).fetch_one(&mut *tx).await.map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        Ok(
            json!({"id":id,"name":item.name,"kind":item.kind,"size":item.bytes.len(),"sha256":hash,
            "labels": item.previews.iter().map(|p| &p.label).collect::<Vec<_>>(),"chars":item.excerpt.chars().count()}),
        )
    }

    async fn original(&self, actor: Participant, id: Uuid) -> Result<Vec<u8>> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let (owner, employee) = principal(&mut tx, actor).await?;
        let data=sqlx::query_scalar("SELECT content FROM meeting_materials WHERE id=$1 AND
             (owner_id=$2 OR EXISTS(SELECT FROM project_library d JOIN projects p ON p.id=d.project_id WHERE d.material_id=$1 AND p.owner_id=$2) OR EXISTS(SELECT FROM material_readers WHERE material_id=$1 AND employment_id=$3))")
            .bind(id).bind(owner).bind(employee).fetch_optional(&mut *tx).await.map_err(db_error)?.ok_or(Error::NotFound)?;
        tx.commit().await.map_err(db_error)?;
        Ok(data)
    }

    async fn preview(&self, actor: Participant, id: Uuid) -> Result<Value> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let (owner, employee) = principal(&mut tx, actor).await?;
        let data = sqlx::query_scalar(
            "SELECT jsonb_build_object('excerpt',excerpt,'previews',previews)
            FROM meeting_materials WHERE id=$1 AND (owner_id=$2 OR EXISTS(SELECT FROM project_library d JOIN projects p ON p.id=d.project_id WHERE d.material_id=$1 AND p.owner_id=$2) OR EXISTS(
                SELECT FROM material_readers WHERE material_id=$1 AND employment_id=$3))",
        )
        .bind(id)
        .bind(owner)
        .bind(employee)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?
        .ok_or(Error::NotFound)?;
        tx.commit().await.map_err(db_error)?;
        Ok(data)
    }

    async fn materials(&self, actor: Participant) -> Result<Value> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let (owner, employee) = principal(&mut tx, actor).await?;
        let items = sqlx::query_scalar(
            "SELECT coalesce(jsonb_agg(to_jsonb(v) ORDER BY v.created_at DESC),'[]')
            FROM (SELECT id,name,kind,sha256,created_at,octet_length(content) AS size,
             coalesce(author=$2 OR owner_id=$1,false) AS can_share
             FROM meeting_materials m WHERE owner_id=$1 OR EXISTS(
                 SELECT FROM material_readers r WHERE r.material_id=m.id AND r.employment_id=$2)
             ORDER BY created_at DESC LIMIT 200) v",
        )
        .bind(owner)
        .bind(employee)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        Ok(items)
    }

    async fn attach(&self, host: EmploymentId, meeting: Uuid, ids: &[Uuid]) -> Result<()> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let (_, author) = principal(&mut tx, Participant::Employee(host)).await?;
        sqlx::query(
            "SELECT id FROM meetings WHERE id=$1 AND host=$2 AND NOT cancelled
              AND starts_at>clock_timestamp() FOR UPDATE",
        )
        .bind(meeting)
        .bind(author)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?
        .ok_or(Error::Forbidden)?;
        if !can_share(&mut tx, author, ids).await? {
            return Err(Error::Invalid);
        }
        sqlx::query("DELETE FROM material_shares WHERE meeting_id=$1")
            .bind(meeting)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
        share(&mut tx, Some(meeting), None, ids).await?;
        tx.commit().await.map_err(db_error).map_err(Into::into)
    }
}

impl Database {
    /// Retrieve bytes from actual job grants only. Never resolve an ID from model text.
    pub async fn project_inputs(
        &self,
        job: &ai_company_application::runtime::Job,
    ) -> StoreResult<Vec<(String, Vec<u8>)>> {
        sqlx::query_as("SELECT m.name,m.content FROM job_materials a
            JOIN meeting_materials m ON m.id=a.material_id JOIN scoped_runtime_jobs j ON j.id=a.job_id
            WHERE j.id=$1 AND j.employment_id=$2 AND j.steps=$3 AND j.state='ready'
              AND (j.purpose IN ('execute','integrate') OR EXISTS(
               SELECT FROM employee_plans p JOIN live_support s ON s.id=p.id WHERE p.job_id=j.id AND p.support_tools))
              ORDER BY a.ordinal")
            .bind(job.id).bind(job.employment.into_uuid()).bind(job.steps)
            .fetch_all(self.pool()).await.map_err(db_error)
    }

    pub(super) async fn material_context(
        &self,
        job: Uuid,
        actor: EmploymentId,
        steps: i64,
        prompt: &mut String,
    ) -> StoreResult<Vec<Preview>> {
        let rows=sqlx::query("SELECT m.id,m.name,m.kind,m.sha256,m.excerpt,m.previews,octet_length(m.content) AS size,d.title,d.revision,d.document
            FROM job_materials a JOIN meeting_materials m ON m.id=a.material_id
            JOIN scoped_runtime_jobs j ON j.id=a.job_id
            LEFT JOIN project_job_scope s ON s.job_id=j.id
            LEFT JOIN project_readers r ON r.project_id=s.project_id AND r.material_id=m.id AND r.employee=s.employee
            LEFT JOIN project_library d ON d.project_id=r.project_id AND d.material_id=r.material_id
            WHERE j.id=$1 AND j.employment_id=$2 AND j.steps=$3 AND j.state='ready' ORDER BY a.ordinal")
            .bind(job).bind(actor.into_uuid()).bind(steps).fetch_all(self.pool()).await.map_err(db_error)?;
        let mut images = Vec::new();
        if rows.is_empty() {
            return Ok(images);
        }
        let mut info = Vec::new();
        for row in rows {
            let previews: Vec<Preview> = serde_json::from_value(row.get("previews"))
                .map_err(|_| StoreError::Constraint("invalid preview".into()))?;
            let labels: Vec<_> = previews
                .iter()
                .enumerate()
                .map(|(i, p)| json!({"image":images.len()+i+1,"label":p.label}))
                .collect();
            info.push(json!({"id":row.get::<Uuid,_>("id"),"title":row.get::<Option<String>,_>("title"),
                "revision":row.get::<Option<i32>,_>("revision"),"document":row.get::<Option<Uuid>,_>("document"),"name":row.get::<String,_>("name"),"kind":row.get::<String,_>("kind"),
                "sha256":row.get::<String,_>("sha256"),"size":row.get::<i32,_>("size"),
                "excerpt":row.get::<String,_>("excerpt"),"previews":labels}));
            images.extend(previews);
        }
        let mut data: Value = serde_json::from_str(prompt)
            .map_err(|_| StoreError::Constraint("invalid meeting prompt".into()))?;
        data["materials"] = Value::Array(info);
        *prompt = data.to_string();
        Ok(images)
    }
}

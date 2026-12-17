use crate::{repository::db_error, Database};
use ai_company_application::{
    document::{Change, DocumentError, DocumentStore, Reader, Result},
    ports::StoreError,
};
use ai_company_domain::{
    document::{Audience, Document, DocumentHeader},
    identity::DocumentId,
    DepartmentId, HumanId, PositionId,
};
use async_trait::async_trait;
use sqlx::{postgres::PgRow, Postgres, QueryBuilder, Row};
use uuid::Uuid;

fn header(row: &PgRow) -> DocumentHeader {
    let department = row
        .get::<Option<Uuid>, _>("department_id")
        .map(DepartmentId::from_uuid);
    let position = row
        .get::<Option<Uuid>, _>("position_id")
        .map(PositionId::from_uuid);
    DocumentHeader {
        id: DocumentId::from_uuid(row.get("id")),
        title: row.get("title"),
        version: row.get("version"),
        audience: match (department, position) {
            (None, None) => Audience::Company,
            (Some(d), None) => Audience::Department(d),
            (None, Some(p)) => Audience::Position(p),
            (Some(d), Some(p)) => Audience::Assignment(d, p),
        },
    }
}

const OWNER: &str = "SELECT c.owner_id FROM companies c JOIN human_principals h ON h.id=c.owner_id
    WHERE c.status='active' AND h.status='active' AND h.id=";

// Apply the same visibility predicate before returning either titles or bodies.
fn visible(reader: Reader, full: bool) -> QueryBuilder<'static, Postgres> {
    let mut q = QueryBuilder::new("SELECT d.id,d.title,d.version,d.department_id,d.position_id");
    if full {
        q.push(",d.content");
    }
    q.push(" FROM documents d WHERE NOT d.withdrawn AND EXISTS (");
    match reader {
        Reader::Owner(id) => {
            q.push(OWNER).push_bind(id.into_uuid());
        }
        Reader::Employee(id) => {
            q.push(
                "SELECT 1 FROM employments e WHERE e.status='active'
                AND (d.department_id IS NULL OR d.department_id=e.department_id)
                AND (d.position_id IS NULL OR d.position_id=e.position_id)
                AND e.id=",
            )
            .push_bind(id.into_uuid());
        }
    }
    q.push(")");
    q
}

#[async_trait]
impl DocumentStore for Database {
    async fn catalog(&self, reader: Reader) -> Result<Vec<DocumentHeader>> {
        let rows = visible(reader, false)
            .push(" ORDER BY d.updated_at DESC,d.id")
            .build()
            .fetch_all(self.pool())
            .await
            .map_err(db_error)?;
        Ok(rows.iter().map(header).collect())
    }

    async fn read(&self, reader: Reader, id: DocumentId) -> Result<Option<Document>> {
        let row = visible(reader, true)
            .push(" AND d.id=")
            .push_bind(id.into_uuid())
            .build()
            .fetch_optional(self.pool())
            .await
            .map_err(db_error)?;
        Ok(row.map(|r| Document {
            header: header(&r),
            content: r.get("content"),
        }))
    }

    async fn change(&self, owner: HumanId, change: Change<'_>) -> Result<DocumentHeader> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        QueryBuilder::new(OWNER)
            .push_bind(owner.into_uuid())
            .push(" FOR SHARE")
            .build()
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?
            .ok_or(DocumentError::Forbidden)?;
        let publish = matches!(change, Change::Publish(_));
        let (action, id, version, draft) = match change {
            Change::Publish(d) => ("document.publish", DocumentId::generate(), 0, Some(d)),
            Change::Revise(id, v, d) => ("document.revise", id, v, Some(d)),
            Change::Withdraw(id, v) => ("document.withdraw", id, v, None),
        };
        let row=if let Some(draft)=draft{
            let (dept,pos)=match draft.audience{
                Audience::Company=>(None,None),
                Audience::Department(d)=>(Some(d.into_uuid()),None),
                Audience::Position(p)=>(None,Some(p.into_uuid())),
                Audience::Assignment(d,p)=>(Some(d.into_uuid()),Some(p.into_uuid())),
            };
            for (target,sql) in [
                (dept,"SELECT id FROM departments WHERE id=$1 AND status='active' FOR SHARE"),
                (pos,"SELECT id FROM positions WHERE id=$1 AND status='active' FOR SHARE"),
            ]{
                if let Some(target)=target{
                    sqlx::query(sql).bind(target).fetch_optional(&mut *tx).await.map_err(db_error)?
                        .ok_or(DocumentError::Invalid)?;
                }
            }
            let mut q=match publish {
                true=>sqlx::query("INSERT INTO documents(title,content,department_id,position_id,id)
                    VALUES ($1,$2,$3,$4,$5) RETURNING *"),
                _=>sqlx::query("UPDATE documents SET title=$1,content=$2,department_id=$3,position_id=$4,
                    version=version+1,updated_at=now() WHERE id=$5 AND version=$6 AND NOT withdrawn RETURNING *"),
            }.bind(draft.title.trim()).bind(draft.content).bind(dept).bind(pos).bind(id.into_uuid());
            if !publish{q=q.bind(version);}
            q.fetch_optional(&mut *tx).await
        }else{
            sqlx::query("UPDATE documents SET withdrawn=true,version=version+1,updated_at=now()
                WHERE id=$1 AND version=$2 AND NOT withdrawn RETURNING *")
                .bind(id.into_uuid()).bind(version).fetch_optional(&mut *tx).await
        }.map_err(db_error)?.ok_or(StoreError::StaleVersion)?;
        let result = header(&row);
        sqlx::query("INSERT INTO audit_records(actor_type,actor_human_id,action,target_type,target_id,after)
            VALUES ('human',$1,$2,'document',$3,jsonb_build_object('version',$4::integer))")
            .bind(owner.into_uuid()).bind(action).bind(id.into_uuid()).bind(result.version)
            .execute(&mut *tx).await.map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        Ok(result)
    }
}

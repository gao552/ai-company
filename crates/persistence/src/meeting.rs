use crate::{repository::db_error, Database};
use ai_company_application::{
    meeting::{Booking, MeetingError, MeetingStore, Response, Result, GAP, KICKOFF_DURATION},
    ports::StoreResult,
};
use ai_company_domain::EmploymentId;
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde_json::Value;
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

type Tx<'a> = Transaction<'a, Postgres>;

// Lock all calendars in the same order before checking and reserving a slot.
async fn free_slot(
    tx: &mut Tx<'_>,
    people: &[Uuid],
    mut start: DateTime<Utc>,
    duration: Duration,
) -> StoreResult<Option<DateTime<Utc>>> {
    let locked=sqlx::query("SELECT id FROM employments WHERE id=ANY($1) AND status='active' ORDER BY id FOR NO KEY UPDATE")
        .bind(people).fetch_all(&mut **tx).await.map_err(db_error)?;
    if locked.len() != people.len() {
        return Ok(None);
    }
    let busy:Vec<(DateTime<Utc>,DateTime<Utc>)>=sqlx::query_as(
        "SELECT starts_at,ends_at FROM meetings WHERE NOT cancelled AND participants && $1 AND ends_at>$2 ORDER BY starts_at")
        .bind(people).bind(start-GAP).fetch_all(&mut **tx).await.map_err(db_error)?;
    for (from, to) in busy {
        if start + duration + GAP <= from {
            break;
        }
        start = start.max(to + GAP);
    }
    Ok(Some(start))
}

async fn notify(tx: &mut Tx<'_>, id: Uuid) -> StoreResult<()> {
    sqlx::query("INSERT INTO employee_messages(sender_id,recipient_id,request_id,body)
        SELECT host,p,gen_random_uuid(),jsonb_build_object('meeting_id',id,'kind',kind,'topic',topic,
            'starts_at',starts_at,'ends_at',ends_at,'cancelled',cancelled,'mandatory',task_id IS NOT NULL)::text
        FROM meetings CROSS JOIN LATERAL unnest(participants) p WHERE id=$1 AND p<>host")
        .bind(id).execute(&mut **tx).await.map_err(db_error)?;
    Ok(())
}

#[async_trait]
impl MeetingStore for Database {
    async fn book(&self, host: EmploymentId, booking: Booking) -> Result<Uuid> {
        let people = booking.participants(host)?;
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let start = free_slot(
            &mut tx,
            &people,
            booking.starts_at,
            booking.ends_at - booking.starts_at,
        )
        .await?
        .ok_or(MeetingError::Forbidden)?;
        if start != booking.starts_at {
            return Err(MeetingError::Conflict);
        }
        let id=sqlx::query_scalar("INSERT INTO meetings(host,kind,topic,starts_at,ends_at,participants,accepted)
            SELECT $1,$2,$3,$4,$5,$6,ARRAY[$1::uuid] WHERE $4::timestamptz>clock_timestamp() RETURNING id")
            .bind(host.into_uuid()).bind(booking.kind).bind(booking.topic).bind(start).bind(booking.ends_at).bind(people)
            .fetch_optional(&mut *tx).await.map_err(db_error)?.ok_or(MeetingError::Invalid)?;
        notify(&mut tx, id).await?;
        tx.commit().await.map_err(db_error)?;
        Ok(id)
    }

    async fn meetings(&self, actor: EmploymentId) -> Result<Value> {
        sqlx::query_scalar(
            "SELECT COALESCE(jsonb_agg(to_jsonb(m) ORDER BY m.starts_at,m.id),'[]')
            FROM meetings m JOIN employments e ON e.id=$1 AND e.status='active'
            WHERE e.id=ANY(m.participants) AND NOT m.cancelled AND m.ends_at>now()",
        )
        .bind(actor.into_uuid())
        .fetch_one(self.pool())
        .await
        .map_err(db_error)
        .map_err(Into::into)
    }

    async fn respond(&self, actor: EmploymentId, id: Uuid, response: Response) -> Result<()> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let actor = actor.into_uuid();
        let host: Uuid = sqlx::query_scalar(
            "SELECT m.host FROM meetings m JOIN employments e ON e.id=$1 AND e.status='active'
            WHERE m.id=$2 AND e.id=ANY(m.participants) AND m.task_id IS NULL FOR UPDATE OF m",
        )
        .bind(actor)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?
        .ok_or(MeetingError::Forbidden)?;
        let sql=match response {
            Response::Cancel if host==actor=>"UPDATE meetings SET cancelled=true WHERE id=$1 AND host=$2",
            Response::Accept if host!=actor=>"UPDATE meetings SET accepted=array_append(accepted,$2) WHERE id=$1 AND NOT ($2=ANY(accepted))",
            Response::Decline if host!=actor=>"UPDATE meetings SET participants=array_remove(participants,$2),accepted=array_remove(accepted,$2) WHERE id=$1",
            _=>return Err(MeetingError::Forbidden),
        };
        let changed = sqlx::query(&format!(
            "{sql} AND NOT cancelled AND starts_at>clock_timestamp()"
        ))
        .bind(id)
        .bind(actor)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
        if changed.rows_affected() == 0 {
            return Err(MeetingError::Conflict);
        }
        if matches!(response, Response::Cancel) {
            notify(&mut tx, id).await?;
        }
        tx.commit().await.map_err(db_error)?;
        Ok(())
    }
}

impl Database {
    pub(super) async fn schedule_meetings(&self) -> StoreResult<()> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        // A previously staffed team may have requested extra help after its first kickoff.
        let staffed=sqlx::query("SELECT t.id,t.assignee FROM tasks t JOIN staffed_plans p ON p.id=t.id AND p.version=t.version
            ORDER BY t.id FOR UPDATE OF t SKIP LOCKED").fetch_all(&mut *tx).await.map_err(db_error)?;
        for row in staffed {
            let id: Uuid = row.get("id");
            sqlx::query("UPDATE tasks SET pending_kickoff=CASE WHEN EXISTS(
                SELECT 1 FROM departments WHERE leader_employment_id=tasks.assignee AND status='active')
                THEN 'department' ELSE 'team' END,version=version+1 WHERE id=$1")
                .bind(id).execute(&mut *tx).await.map_err(db_error)?;
            crate::task::record(
                &mut tx,
                ai_company_domain::task::Participant::Employee(EmploymentId::from_uuid(
                    row.get("assignee"),
                )),
                ai_company_domain::identity::TaskId::from_uuid(id),
                "staffed",
                "",
            )
            .await?;
        }
        // A changed assignment must not keep its future reservation.
        sqlx::query(
            "UPDATE meetings m SET cancelled=true WHERE task_id IS NOT NULL AND NOT cancelled
            AND starts_at>now() AND NOT EXISTS (SELECT 1 FROM current_kickoffs k WHERE k.id=m.id)",
        )
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
        let tasks=sqlx::query("SELECT t.id,t.version,t.assignee,t.objective,now() AS earliest,
            ARRAY(SELECT id FROM employments WHERE status='active' AND (id=t.assignee OR manager_employment_id=t.assignee)
                ORDER BY (id=t.assignee) DESC,created_at,id) AS people
            FROM tasks t JOIN employments h ON t.assignee=h.id AND h.status='active'
            WHERE t.autonomous AND t.state='working' AND t.pending_kickoff IS NOT NULL
            AND EXISTS (SELECT 1 FROM employments r WHERE r.manager_employment_id=t.assignee AND r.status='active')
            AND NOT EXISTS (SELECT 1 FROM hiring_requests h WHERE h.related_task_id=t.id AND h.status='pending')
            AND NOT EXISTS (SELECT 1 FROM current_kickoffs k WHERE k.task_id=t.id AND k.ends_at>now())
            ORDER BY t.id FOR UPDATE OF t SKIP LOCKED")
            .fetch_all(&mut *tx).await.map_err(db_error)?;
        for task in tasks {
            let people: Vec<Uuid> = task.get("people");
            let Some(start) =
                free_slot(&mut tx, &people, task.get("earliest"), KICKOFF_DURATION).await?
            else {
                continue;
            };
            let task_id: Uuid = task.get("id");
            let version: i32 = task.get("version");
            let id=sqlx::query_scalar("INSERT INTO meetings(host,kind,topic,starts_at,ends_at,participants,accepted,task_id,task_version)
                VALUES($1,'kickoff',$2,$3,$4,$5,$5,$6,$7)
                ON CONFLICT(task_id,task_version) WHERE NOT cancelled AND task_id IS NOT NULL
                DO UPDATE SET starts_at=excluded.starts_at,ends_at=excluded.ends_at,participants=excluded.participants,accepted=excluded.accepted
                RETURNING id")
                .bind(task.get::<Uuid,_>("assignee")).bind(task.get::<String,_>("objective")).bind(start).bind(start+KICKOFF_DURATION)
                .bind(people).bind(task_id).bind(version).fetch_one(&mut *tx).await.map_err(db_error)?;
            notify(&mut tx, id).await?;
        }
        sqlx::query("INSERT INTO runtime_jobs(employment_id,prompt,meeting_turn,purpose,meeting_id)
            SELECT e.id,jsonb_build_object('topic',m.topic,'kind',m.kind,'host',m.host,'meeting_id',m.id)::text,true,'meeting',m.id
            FROM meetings m JOIN employments e ON e.id=ANY(m.accepted) AND e.status='active'
            JOIN employments h ON h.id=m.host AND h.status='active'
            WHERE m.task_id IS NULL AND NOT m.cancelled AND m.starts_at<=now() AND now()<m.ends_at
            AND EXISTS (SELECT 1 FROM employments guest WHERE guest.id=ANY(m.accepted)
                        AND guest.id<>m.host AND guest.status='active')
            AND NOT EXISTS (SELECT 1 FROM runtime_jobs j WHERE j.meeting_id=m.id AND j.employment_id=e.id)
            ON CONFLICT DO NOTHING").execute(&mut *tx).await.map_err(db_error)?;
        tx.commit().await.map_err(db_error)
    }
}

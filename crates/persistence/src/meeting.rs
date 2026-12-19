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

/// Finalization shares the last speaker's transaction. A slow scheduler, restart
/// or a full worker pool must not keep a completed meeting on the calendar.
pub(super) async fn finish_turn(tx: &mut Tx<'_>, job: Uuid) -> StoreResult<()> {
    let Some((id, open, dialogue)) = sqlx::query_as::<_, (Uuid, bool, bool)>(
        "SELECT m.id,NOT m.cancelled AND m.ends_at>clock_timestamp(),j.dialogue_round IS NOT NULL
        FROM meetings m JOIN runtime_jobs j
        ON j.meeting_id=m.id WHERE j.id=$1 FOR UPDATE OF m",
    )
    .bind(job)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    else {
        // Owner-led opening turns have no calendar reservation.
        return Ok(());
    };
    if !open {
        return Err(ai_company_application::ports::StoreError::StaleVersion);
    }
    if dialogue {
        return crate::dialogue::advance(tx, Some(id)).await;
    }
    sqlx::query(
        "UPDATE meetings m SET ends_at=least(ends_at,clock_timestamp())
        WHERE id=$1 AND starts_at<clock_timestamp() AND NOT EXISTS(
          SELECT FROM runtime_jobs j JOIN employments e ON e.id=j.employment_id
          WHERE j.meeting_id=m.id AND e.status='active' AND j.state<>'done')",
    )
    .bind(id)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(())
}

pub(super) async fn finish_kickoff(tx: &mut Tx<'_>, job: Uuid) -> StoreResult<()> {
    use ai_company_application::ports::StoreError;
    use ai_company_domain::{
        identity::TaskId,
        task::{Action, Participant},
    };
    let row = sqlx::query(
        "SELECT t.id,t.assignee,t.version FROM runtime_jobs j JOIN tasks t
        ON t.id=j.task_id AND t.version=j.task_version AND t.assignee=j.employment_id
        WHERE j.id=$1 AND t.pending_kickoff IS NOT NULL FOR UPDATE OF t",
    )
    .bind(job)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?;
    let Some(row) = row else { return Ok(()) };
    let id = TaskId::from_uuid(row.get("id"));
    let version: i32 = row.get("version");
    let actor = Participant::Employee(EmploymentId::from_uuid(row.get("assignee")));
    let minutes: Option<String> = sqlx::query_scalar(
        "SELECT string_agg(name || ' ' || progress,E'\n' ORDER BY ordinal)
        FROM kickoff_speakers WHERE id=$1 AND version=$2
        HAVING count(*)>0 AND count(*)=count(*) FILTER (WHERE state='done')",
    )
    .bind(id.into_uuid())
    .bind(version)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?;
    let Some(minutes) = minutes else {
        return Ok(());
    };
    let mut task = crate::task::visible(tx, actor, id)
        .await
        .map_err(|_| StoreError::StaleVersion)?;
    let (event, note) = task
        .apply(actor, Action::RecordKickoff(minutes), false)
        .map_err(|_| StoreError::StaleVersion)?;
    sqlx::query("UPDATE tasks SET pending_kickoff=NULL,version=$2 WHERE id=$1")
        .bind(id.into_uuid())
        .bind(task.version)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    crate::task::record(tx, actor, id, event, &note).await?;
    sqlx::query(
        "UPDATE meetings SET ends_at=least(ends_at,clock_timestamp())
        WHERE task_id=$1 AND task_version=$2 AND NOT cancelled AND starts_at<clock_timestamp()",
    )
    .bind(id.into_uuid())
    .bind(version)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(())
}

// Lock all calendars in the same order before checking and reserving a slot.
pub(super) async fn free_slot(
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

pub(super) async fn notify(tx: &mut Tx<'_>, id: Uuid) -> StoreResult<()> {
    sqlx::query("INSERT INTO employee_messages(sender_id,recipient_id,request_id,system_notice,body)
        SELECT host,p,gen_random_uuid(),true,jsonb_build_object('meeting_id',id,'kind',kind,'topic',topic,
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
        if matches!(response, Response::End) {
            if host != actor {
                return Err(MeetingError::Forbidden);
            }
            let active:bool=sqlx::query_scalar("SELECT NOT cancelled AND starts_at<now() AND ends_at>now() FROM meetings WHERE id=$1")
                .bind(id).fetch_one(&mut *tx).await.map_err(db_error)?;
            if !active {
                return Err(MeetingError::Conflict);
            }
            if sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM project_dialogues WHERE id=$1 AND closed_at IS NULL)",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_error)?
            {
                crate::dialogue::close(
                    &mut tx,
                    id,
                    "召集人已提前结束会议，未登记新的决定。",
                    false,
                )
                .await?;
            } else {
                sqlx::query("UPDATE meetings SET ends_at=now() WHERE id=$1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_error)?;
                notify(&mut tx, id).await?;
            }
            tx.commit().await.map_err(db_error)?;
            return Ok(());
        }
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
            crate::dialogue::advance(&mut tx, Some(id)).await?;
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
            WHERE NOT EXISTS (SELECT FROM project_dialogues d JOIN runtime_jobs j ON j.id=d.origin WHERE j.task_id=t.id AND d.blocking AND d.closed_at IS NULL)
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
                ORDER BY (id=t.assignee) ASC,created_at,id) AS people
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
            WHERE m.task_id IS NULL AND NOT EXISTS (SELECT FROM project_dialogues d WHERE d.id=m.id) AND NOT m.cancelled AND m.starts_at<=now() AND now()<m.ends_at
            AND EXISTS (SELECT 1 FROM employments guest WHERE guest.id=ANY(m.accepted)
                        AND guest.id<>m.host AND guest.status='active')
            AND NOT EXISTS (SELECT 1 FROM runtime_jobs j WHERE j.meeting_id=m.id AND j.employment_id=e.id)
            ON CONFLICT DO NOTHING").execute(&mut *tx).await.map_err(db_error)?;
        crate::dialogue::advance(&mut tx, None).await?;
        tx.commit().await.map_err(db_error)
    }
}

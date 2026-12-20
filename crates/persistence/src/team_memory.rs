//! Notes belong to the manager alone and refer to a stable colleague identity.
//! Access to people and work records is resolved from the current assignment.
use crate::{repository::db_error, Database};
use ai_company_application::{
    action::{valid_colleague_note, valid_team_query},
    ports::{StoreError, StoreResult},
    runtime::Job,
};
use serde_json::{json, Value};
use sqlx::{Acquire, Postgres, Transaction};
use uuid::Uuid;
type Tx<'a> = Transaction<'a, Postgres>;

/// Resolve the selector, the latest profile and the manager's own active
/// revision in one snapshot. Only the requested page leaves PostgreSQL.
pub(crate) async fn context(db: &Database, job: &Job) -> StoreResult<Option<Value>> {
    if job.coordination.is_none()
        || !matches!(
            job.purpose.as_str(),
            "plan" | "integrate" | "review" | "unblock"
        )
    {
        return Ok(None);
    }
    sqlx::query_scalar(
        "WITH request AS (
            SELECT j.*, (r.team_lookup->>'step')::bigint=j.steps AS queried,
                   r.team_lookup->>'query' AS term, (r.team_lookup->>'employee')::uuid AS employee,
                   (r.team_lookup->>'offset')::bigint AS skip
            FROM team_jobs j JOIN runtime_jobs r ON r.id=j.id
            WHERE j.id=$1 AND j.employment_id=$2 AND j.steps=$3 AND j.state='ready'
              AND j.purpose=$4
        ), search AS (
            SELECT id,employment_id,agent_id,department_id,scope_task,objective,
                   COALESCE(queried,false) AS queried,
                   CASE WHEN queried THEN term ELSE '' END AS term,
                   CASE WHEN queried THEN employee END AS employee,
                   CASE WHEN queried THEN employee ELSE focus END AS target,
                   CASE WHEN queried THEN skip ELSE 0 END AS skip
            FROM request
        ), candidates AS (
            SELECT e.id,a.name,p.title AS position,d.name AS department,
                   CASE WHEN e.department_id=s.department_id THEN 'team' ELSE 'department' END AS scope,
                   COALESCE(i.introduction,'') AS introduction,
                   COALESCE(m.content,'') AS note,COALESCE(m.version,0) AS version
            FROM search s CROSS JOIN LATERAL task_recipients(s.scope_task,s.employment_id) eligible
            JOIN employments e ON e.id=eligible AND e.status='active'
            JOIN agents a ON a.id=e.agent_id JOIN positions p ON p.id=e.position_id
            JOIN departments d ON d.id=e.department_id
            LEFT JOIN professional_introductions i ON i.agent_id=e.agent_id
            LEFT JOIN memory_entries m ON m.agent_id=s.agent_id AND m.layer='work'
                AND m.entry_key='cooperation/'||e.agent_id::text AND m.status='active'
            WHERE (s.target IS NULL OR s.target=e.id)
              AND (s.term='' OR strpos(lower(concat_ws(' ',a.name,p.title,d.name,i.introduction,m.content)),
                                       lower(s.term))>0)
        ), keywords AS (
            -- Match words and adjacent Han characters without a profession dictionary.
            SELECT word FROM search s,
                regexp_split_to_table(lower(left(s.objective,256)), '[^a-z0-9]+') word
            WHERE length(word)>=2
            UNION
            SELECT substring(s.objective,n,2) FROM search s,
                generate_series(1,least(length(s.objective)-1,255)) n
            WHERE substring(s.objective,n,2) ~ '^[一-鿿]{2}$'
        ), page AS (
            SELECT c.*,row_number() OVER (ORDER BY
                (c.note<>'' AND EXISTS(SELECT FROM keywords WHERE strpos(lower(c.note),word)>0)) DESC,
                c.id) AS ordinal
            FROM candidates c ORDER BY ordinal LIMIT 6 OFFSET (SELECT skip FROM search)
        )
        SELECT jsonb_build_object(
            'queried',s.queried,'query',s.term,'employee',s.employee,'offset',s.skip,
            'total',(SELECT count(*) FROM candidates),
            'members',COALESCE((SELECT jsonb_agg(
                (to_jsonb(p)-'ordinal') || CASE WHEN s.employee IS NULL THEN jsonb_build_object(
                    'introduction',left(p.introduction,96),'introduction_truncated',length(p.introduction)>96,
                    'note',left(p.note,96),'note_truncated',length(p.note)>96)
                ELSE jsonb_build_object('introduction_truncated',false,
                    'note',left(p.note,480),'note_truncated',length(p.note)>480,
                    'records',ARRAY(
                        SELECT jsonb_build_object('task_id',ev.task_id,'version',ev.version,
                            'objective',left(ev.snapshot->>'objective',120),'action',ev.action,
                            'author',ev.actor_employment,'occurred_at',ev.occurred_at,
                            'feedback',CASE WHEN ev.action IN ('approve','return') THEN
                                left(coalesce(nullif(ev.note,''),(
                                    SELECT CASE WHEN r.progress IS JSON OBJECT THEN
                                        CASE WHEN r.progress::jsonb->>'action'=ev.action THEN r.progress::jsonb->>'progress' END
                                    END FROM runtime_jobs r WHERE r.task_id=ev.task_id AND r.task_version=ev.version-1
                                        AND r.purpose='review' AND r.employment_id=ev.actor_employment
                                        AND r.state='done' ORDER BY r.updated_at DESC LIMIT 1)),160) END,
                            'submission_version',(SELECT max(v.version) FROM task_events v
                                WHERE v.task_id=ev.task_id AND v.version<=ev.version
                                  AND v.action='submit' AND v.actor_employment=p.id))
                        FROM tasks parent JOIN tasks t ON t.parent_id=parent.id
                        JOIN task_events ev ON ev.task_id=t.id
                        WHERE parent.assignee=s.employment_id AND ev.snapshot->>'assignee'=p.id::text
                          AND ev.action IN ('accept','submit','return','approve')
                          AND (t.project_id IS NULL OR EXISTS(
                              SELECT FROM active_project_members am WHERE am.project_id=t.project_id
                                AND am.employee=s.employment_id AND am.support_until IS NULL
                                AND am.department_id=parent.project_department_id))
                        ORDER BY ev.occurred_at DESC,ev.task_id,ev.version DESC LIMIT 3))
                END ORDER BY p.ordinal) FROM page p),'[]'::jsonb))
        FROM search s"
    )
    .bind(job.id)
    .bind(job.employment.into_uuid())
    .bind(job.steps)
    .bind(&job.purpose)
    .fetch_optional(db.pool())
    .await
    .map_err(db_error)
}

/// Called inside checkpoint_session after the guarded step increment.
pub(crate) async fn lookup(
    tx: &mut Tx<'_>,
    job: &Job,
    query: &str,
    employee: Option<Uuid>,
    offset: u32,
) -> StoreResult<()> {
    if !valid_team_query(query) {
        return Err(StoreError::Constraint("invalid team query".into()));
    }
    let selector = json!({
        "step":job.steps+1,"query":query.trim(),"employee":employee,
        "offset":if employee.is_some() {0} else {offset}
    });
    sqlx::query(
        "UPDATE runtime_jobs r SET team_lookup=$5 FROM team_jobs j
         WHERE r.id=j.id AND j.id=$1 AND j.employment_id=$2 AND j.purpose=$3 AND j.steps=$4
           AND ($6::uuid IS NULL OR $6 IN (SELECT task_recipients(j.scope_task,j.employment_id)))
         RETURNING r.id",
    )
    .bind(job.id)
    .bind(job.employment.into_uuid())
    .bind(&job.purpose)
    .bind(job.steps + 1)
    .bind(selector)
    .bind(employee)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(StoreError::StaleVersion)?;
    Ok(())
}

pub(crate) async fn remember(
    tx: &mut Tx<'_>,
    job: &Job,
    employee: Uuid,
    expected: i32,
    note: &str,
) -> StoreResult<()> {
    if !valid_colleague_note(expected, note) {
        return Err(StoreError::Constraint("invalid cooperation note".into()));
    }
    let (owner, subject): (Uuid, Uuid) = sqlx::query_as(
        "SELECT h.agent_id,e.agent_id FROM team_jobs j
         JOIN employments h ON h.id=j.employment_id AND h.status='active'
         JOIN employments e ON e.id=$5 AND e.status='active'
         WHERE j.id=$1 AND j.employment_id=$2 AND j.purpose=$3 AND j.steps=$4
           AND e.id IN (SELECT task_recipients(j.scope_task,j.employment_id))
         FOR SHARE OF h,e",
    )
    .bind(job.id)
    .bind(job.employment.into_uuid())
    .bind(&job.purpose)
    .bind(job.steps + 1)
    .bind(employee)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(StoreError::StaleVersion)?;
    let key = format!("cooperation/{subject}");
    if expected == 0 && note.trim().is_empty() {
        return Err(StoreError::StaleVersion);
    }
    // The caller can acknowledge a conflict and let the job continue. Roll
    // back any partial revision independently of that acknowledgement.
    let mut edit = tx.begin().await.map_err(db_error)?;
    if expected > 0 {
        sqlx::query(
            "UPDATE memory_entries SET status='superseded' WHERE agent_id=$1 AND layer='work'
             AND entry_key=$2 AND version=$3 AND status='active' RETURNING id",
        )
        .bind(owner)
        .bind(&key)
        .bind(expected)
        .fetch_optional(&mut *edit)
        .await
        .map_err(db_error)?
        .ok_or(StoreError::StaleVersion)?;
    }
    // Clearing removes the active revision from all searches. A later new
    // entry continues the revision sequence, so old edits cannot overwrite it.
    if !note.trim().is_empty() {
        sqlx::query(
            "INSERT INTO memory_entries(agent_id,layer,entry_key,content,version)
             SELECT $1,'work',$2,$3,COALESCE(max(version),0)+1 FROM memory_entries
             WHERE agent_id=$1 AND layer='work' AND entry_key=$2
             ON CONFLICT DO NOTHING RETURNING id",
        )
        .bind(owner)
        .bind(key)
        .bind(note.trim())
        .fetch_optional(&mut *edit)
        .await
        .map_err(db_error)?
        .ok_or(StoreError::StaleVersion)?;
    }
    edit.commit().await.map_err(db_error)
}

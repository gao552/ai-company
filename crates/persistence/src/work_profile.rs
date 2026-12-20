use crate::{repository::db_error, Database};
use ai_company_application::{
    employee::{EmployeeToolError as Error, Result},
    ports::{StoreError, StoreResult},
    work_profile::{valid_introduction, ProfileStore, ProfileUpdate},
};
use ai_company_domain::{EmploymentId, HumanId};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

pub(super) async fn set_introduction(
    tx: &mut Transaction<'_, Postgres>,
    actor: EmploymentId,
    expected: i32,
    introduction: &str,
) -> StoreResult<i32> {
    if !valid_introduction(expected, introduction) {
        return Err(StoreError::Constraint("invalid introduction".into()));
    }
    let agent: Uuid = sqlx::query_scalar(
        "SELECT agent_id FROM employments WHERE id=$1 AND status='active' FOR SHARE",
    )
    .bind(actor.into_uuid())
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(StoreError::StaleVersion)?;
    let write = if expected == 0 {
        sqlx::query_scalar(
            "INSERT INTO professional_introductions(agent_id,introduction)
             VALUES($1,$2) ON CONFLICT DO NOTHING RETURNING version",
        )
        .bind(agent)
        .bind(introduction.trim())
    } else {
        sqlx::query_scalar(
            "UPDATE professional_introductions SET introduction=$2,version=version+1
             WHERE agent_id=$1 AND version=$3 RETURNING version",
        )
        .bind(agent)
        .bind(introduction.trim())
        .bind(expected)
    };
    let version: i32 = write
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?
        .ok_or(StoreError::StaleVersion)?;
    // Attribute the change without copying withdrawn text to the audit trail.
    sqlx::query(
        "INSERT INTO audit_records(actor_type,actor_agent_id,action,target_type,target_id,after)
         VALUES('agent',$1,'introduction.update','agent',$1,jsonb_build_object('version',$2::int))",
    )
    .bind(agent)
    .bind(version)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(version)
}

#[async_trait]
impl ProfileStore for Database {
    async fn work_profile(&self, actor: EmploymentId) -> Result<Value> {
        sqlx::query_scalar(
            "SELECT profile || CASE WHEN h.handbook IS NULL THEN '{}'::jsonb
                ELSE jsonb_build_object('training',h.handbook) END
            FROM employee_professional_profiles p LEFT JOIN current_handbooks h USING(employment_id)
            WHERE p.employment_id=$1",
        )
        .bind(actor.into_uuid())
        .fetch_optional(self.pool())
        .await
        .map_err(db_error)?
        .ok_or(Error::Forbidden)
    }

    async fn update_introduction(
        &self,
        actor: EmploymentId,
        expected: i32,
        introduction: &str,
    ) -> Result<i32> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let version = set_introduction(&mut tx, actor, expected, introduction)
            .await
            .map_err(|error| match error {
                StoreError::StaleVersion => Error::Conflict,
                StoreError::Constraint(_) => Error::Invalid,
                other => Error::Store(other),
            })?;
        tx.commit().await.map_err(db_error)?;
        Ok(version)
    }

    async fn update_work_profile(
        &self,
        owner: HumanId,
        actor: EmploymentId,
        input: ProfileUpdate,
    ) -> Result<Value> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        crate::employee::require_owner(&mut tx, owner).await?;
        let id = actor.into_uuid();
        // Serialize changes to shared position defaults, including their first insert.
        let agent: Uuid = sqlx::query_scalar(
            "SELECT e.agent_id FROM employments e JOIN positions p ON p.id=e.position_id
            WHERE e.id=$1 AND e.position_id=$2 AND e.status='active' FOR UPDATE OF p,e",
        )
        .bind(id)
        .bind(input.position_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?
        .ok_or(Error::Conflict)?;
        let before: Value =
            sqlx::query_scalar("SELECT profile FROM employee_work_profiles WHERE employment_id=$1")
                .bind(id)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_error)?;
        for (name, position, person, change) in [
            ("duty", Some(input.position_id), None, input.duty),
            ("initiative", None, Some(agent), input.initiative),
        ] {
            let time = change.time(position.is_some()).ok_or(Error::Invalid)?;
            let current = &before[name];
            if current["version"] != change.version {
                return Err(Error::Conflict);
            }
            if current["local_time"] == change.local_time
                && current["cadence"] == change.cadence
                && current["automatic"] == change.automatic
                && current["description"] == change.description.trim()
            {
                continue;
            }
            let pattern: Uuid = if change.version == 0 {
                sqlx::query_scalar("INSERT INTO work_patterns(position_id,agent_id,description,cadence,local_time,automatic)
                  VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING RETURNING id")
                  .bind(position).bind(person).bind(change.description.trim()).bind(change.cadence).bind(time)
                  .bind(change.automatic).fetch_optional(&mut *tx).await.map_err(db_error)?.ok_or(Error::Conflict)?
            } else {
                sqlx::query_scalar("UPDATE work_patterns SET description=$3,cadence=$4,local_time=$5,automatic=$6,version=version+1
                   WHERE (position_id=$1 OR agent_id=$2) AND version=$7 RETURNING id")
                  .bind(position).bind(person).bind(change.description.trim()).bind(change.cadence).bind(time)
                  .bind(change.automatic).bind(change.version).fetch_optional(&mut *tx).await.map_err(db_error)?.ok_or(Error::Conflict)?
            };
            sqlx::query("UPDATE employee_plans SET closed_at=now(),outcome='obsolete' WHERE pattern_id=$1 AND closed_at IS NULL")
                .bind(pattern).execute(&mut *tx).await.map_err(db_error)?;
        }
        let after: Value =
            sqlx::query_scalar("SELECT profile FROM employee_work_profiles WHERE employment_id=$1")
                .bind(id)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_error)?;
        if before != after {
            sqlx::query("INSERT INTO audit_records(actor_type,actor_human_id,action,target_type,target_id,before,after)
                VALUES('human',$1,'work_profile.update','employment',$2,$3,$4)")
                .bind(owner.into_uuid()).bind(id).bind(&before).bind(&after).execute(&mut *tx).await.map_err(db_error)?;
        }
        tx.commit().await.map_err(db_error)?;
        Ok(after)
    }
}

// Open at most one occurrence per appointment and day. No backfill of missed days.
// An optional opportunity waits for an idle employee. It never substitutes for a duty.
pub(super) async fn open_routines(
    tx: &mut Transaction<'_, Postgres>,
    now: DateTime<Utc>,
) -> StoreResult<()> {
    let policy = crate::calendar::decode(
        sqlx::query("SELECT * FROM work_policy")
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?,
    );
    let today = (now + chrono::Duration::hours(8)).date_naive();
    // An unused free slot isn't a debt. Keep sessions that have already taken
    // a step (e.g. called a meeting), and keep all unfinished official duties.
    sqlx::query(
        "UPDATE employee_plans p SET closed_at=now(),outcome='obsolete'
        FROM work_patterns w WHERE w.id=p.pattern_id AND w.agent_id IS NOT NULL
        AND p.closed_at IS NULL AND p.plan_day<$1 AND (p.job_id IS NULL OR EXISTS(
            SELECT FROM runtime_jobs j WHERE j.id=p.job_id AND j.state='ready' AND j.steps=0))",
    )
    .bind(today)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    let workday = policy.is_workday(today);
    let first = workday
        && !today
            .week(chrono::Weekday::Mon)
            .first_day()
            .iter_days()
            .take_while(|day| *day < today)
            .any(|day| policy.is_workday(day));
    sqlx::query("WITH due AS MATERIALIZED (
        SELECT w.id,w.position_id,w.agent_id,w.description,w.automatic,($1::date+w.local_time) AT TIME ZONE 'Asia/Shanghai' AS at_time
        FROM work_patterns w WHERE (w.cadence='daily' OR (w.cadence='workdays' AND $2) OR (w.cadence='weekly' AND $3))
         AND ($1::date+w.local_time) AT TIME ZONE 'Asia/Shanghai'<=$4 FOR SHARE
    ), eligible AS (
        SELECT e.id employee,d.* FROM due d JOIN employments e ON (e.position_id=d.position_id OR e.agent_id=d.agent_id)
        WHERE e.status='active' AND NOT EXISTS (SELECT FROM employee_plans a WHERE a.employment_id=e.id AND a.pattern_id=d.id
            AND a.outcome IS DISTINCT FROM 'obsolete' AND (a.closed_at IS NULL OR a.plan_day=$1))
        AND (d.position_id IS NOT NULL OR (
          NOT EXISTS(SELECT FROM due other WHERE other.position_id=e.position_id AND NOT EXISTS(
             SELECT FROM employee_plans x WHERE x.pattern_id=other.id AND x.employment_id=e.id AND x.plan_day=$1 AND x.outcome IS DISTINCT FROM 'obsolete'))
          AND NOT EXISTS(SELECT FROM employee_plans a WHERE a.employment_id=e.id AND a.closed_at IS NULL
             AND (a.ready_at IS NOT NULL OR a.due_at<=$4))
          AND NOT EXISTS(SELECT FROM scoped_runtime_jobs j WHERE j.employment_id=e.id AND j.state='ready')
          AND NOT EXISTS(SELECT FROM meetings m WHERE e.id=ANY(m.participants) AND NOT m.cancelled AND m.starts_at<=$4 AND m.ends_at>$4)
        ))
        FOR SHARE OF e SKIP LOCKED
    )
    INSERT INTO employee_plans(employment_id,request_id,title,due_at,automatic,pattern_id,plan_day)
    SELECT employee,gen_random_uuid(),CASE WHEN position_id IS NULL THEN '个人自主时段' ELSE description END,
        at_time,automatic,id,$1 FROM eligible ON CONFLICT DO NOTHING")
        .bind(today).bind(workday).bind(first).bind(now).execute(&mut **tx).await.map_err(db_error)?;
    Ok(())
}

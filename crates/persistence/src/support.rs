//! A bounded request for independent help, never a transfer or a team invitation.
use crate::repository::db_error;
use ai_company_application::{ports::StoreResult, runtime::Job};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

type Tx<'a> = Transaction<'a, Postgres>;

pub(super) async fn request(
    tx: &mut Tx<'_>,
    job: &Job,
    recipients: &[Uuid],
    topic: &str,
    materials: &[Uuid],
    minutes: u32,
) -> StoreResult<bool> {
    let host = job.employment.into_uuid();
    let permitted: bool = sqlx::query_scalar(
        "SELECT EXISTS(
        SELECT FROM project_job_scope s JOIN runtime_jobs j ON j.id=s.job_id
        WHERE s.job_id=$1 AND s.employee=$2 AND s.support_until IS NULL AND j.task_id IS NOT NULL)",
    )
    .bind(job.id)
    .bind(host)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_error)?;
    if !permitted || !crate::material::can_share(tx, Some(host), materials).await? {
        return Ok(false);
    }
    let staff = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM employments WHERE id=ANY($1) AND status='active' ORDER BY id FOR SHARE",
    )
    .bind(recipients)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_error)?;
    if staff.len() != recipients.len() {
        return Ok(false);
    }
    let group = Uuid::new_v4();
    let plans:Vec<Uuid>=sqlx::query_scalar(
        "INSERT INTO employee_plans(employment_id,request_id,title,due_at,automatic,consultation,
           support_origin,support_step,support_until,support_department)
         SELECT e.id,$1,$2,now(),true,$1,j.id,j.steps,now()+$3::bigint*interval '1 minute',e.department_id
         FROM employments e CROSS JOIN runtime_jobs j
         WHERE e.id=ANY($4) AND j.id=$5 RETURNING id")
        .bind(group).bind(topic.trim()).bind(i64::from(minutes)).bind(&staff).bind(job.id)
        .fetch_all(&mut **tx).await.map_err(db_error)?;
    sqlx::query(
        "INSERT INTO material_shares(plan_id,material_id,ordinal)
        SELECT p.id,f.id,n FROM unnest($1::uuid[]) p(id)
        CROSS JOIN unnest($2::uuid[]) WITH ORDINALITY f(id,n)",
    )
    .bind(plans)
    .bind(materials)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(true)
}

/// Resume the requester once all replies are in or the deadline elapses.
/// Step identity prevents a late reply from resuming a different wait.
pub(super) async fn advance(tx: &mut Tx<'_>) -> StoreResult<()> {
    // The normal scheduler tick should not join every worker and project when
    // there is no outstanding request.
    let waiting: bool = sqlx::query_scalar(
        "SELECT EXISTS(
        SELECT FROM employee_plans p JOIN runtime_jobs j ON j.id=p.support_origin
        WHERE p.support_origin IS NOT NULL AND (p.closed_at IS NULL
          OR (j.state='waiting' AND j.steps=p.support_step)))",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(db_error)?;
    if !waiting {
        return Ok(());
    }
    let jobs: Vec<Option<Uuid>> = sqlx::query_scalar(
        "UPDATE employee_plans p SET closed_at=now(),outcome='obsolete'
         WHERE p.support_origin IS NOT NULL AND p.closed_at IS NULL
         AND NOT EXISTS(SELECT FROM live_support a WHERE a.id=p.id) RETURNING p.job_id",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(db_error)?;
    for job in jobs.into_iter().flatten() {
        crate::dialogue::advance_origin(tx, job).await?;
        sqlx::query("UPDATE runtime_jobs SET state='done',progress='' WHERE id=$1")
            .bind(job)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
    }
    sqlx::query("UPDATE runtime_jobs j SET state='ready',queue_position=DEFAULT,updated_at=now()
        FROM scoped_runtime_jobs r WHERE j.id=r.id AND j.state='waiting'
        AND EXISTS(SELECT FROM employee_plans p WHERE p.support_origin=j.id AND p.support_step=j.steps)
        AND NOT EXISTS(SELECT FROM employee_plans p WHERE p.support_origin=j.id AND p.support_step=j.steps
          AND p.closed_at IS NULL)")
        .execute(&mut **tx).await.map_err(db_error)?;
    Ok(())
}

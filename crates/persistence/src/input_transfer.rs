//! The planner and the follow-up agenda share the same authorization checks.
use crate::repository::db_error;
use ai_company_application::{
    ports::{StoreError, StoreResult},
    runtime::ForwardInput,
};
use sqlx::{types::Json, Postgres, Transaction};
use uuid::Uuid;

pub(super) const INVALID_TRANSFER: &str = "unavailable or conflicting input";

pub(crate) async fn forward(
    tx: &mut Transaction<'_, Postgres>,
    parent: Uuid,
    manager: Uuid,
    child: Uuid,
    inputs: &[ForwardInput],
) -> StoreResult<()> {
    if inputs.is_empty() || !ForwardInput::valid_list(inputs) {
        return Err(StoreError::Constraint("invalid input selection".into()));
    }
    // Serialize with reassignment, submission and sibling bindings. Do not
    // invalidate a running employee's job by changing the task version.
    sqlx::query("SELECT id FROM tasks WHERE id=$1 AND assignee=$2 FOR UPDATE")
        .bind(parent)
        .bind(manager)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?
        .ok_or(StoreError::StaleVersion)?;
    let employee: Uuid = sqlx::query_scalar(
        "SELECT a.employee FROM input_handoff_children a
         JOIN tasks c ON c.id=a.task_id
         JOIN employments h ON h.id=a.manager
         JOIN employments e ON e.id=a.employee
         WHERE a.parent_id=$1 AND a.manager=$2 AND a.task_id=$3
         FOR UPDATE OF c FOR SHARE OF h,e",
    )
    .bind(parent)
    .bind(manager)
    .bind(child)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(StoreError::StaleVersion)?;

    // Validate the whole batch before writing. Pending sources may be selected,
    // but no name can overwrite a local binding or weaken implicit inheritance.
    let valid: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS(
            SELECT FROM jsonb_to_recordset($3) AS i(name text,required_at text)
            LEFT JOIN input_routes r ON r.target=$1 AND r.input_name=i.name AND r.permitted
            LEFT JOIN task_input_transfers f ON f.target=$2 AND f.input_name=i.name
            WHERE r.target IS NULL OR f.required_at<>i.required_at
               OR EXISTS(SELECT FROM task_bindings b WHERE b.target=$2 AND b.input_name=i.name)
               OR (r.required_at='execute' AND i.required_at<>'execute'
                   AND EXISTS(SELECT FROM whole_assignments WHERE id=$2)))",
    )
    .bind(parent)
    .bind(child)
    .bind(Json(inputs))
    .fetch_one(&mut **tx)
    .await
    .map_err(db_error)?;
    if !valid {
        return Err(StoreError::Constraint(INVALID_TRANSFER.into()));
    }
    sqlx::query(
        "INSERT INTO task_input_transfers(target,input_name,required_at,manager,employee)
         SELECT $1,name,required_at,$2,$3 FROM jsonb_to_recordset($4) AS i(name text,required_at text)
         ON CONFLICT (target,input_name) DO NOTHING",
    )
    .bind(child)
    .bind(manager)
    .bind(employee)
    .bind(Json(inputs))
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(())
}

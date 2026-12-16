use crate::{
    company::department,
    employees::{employment, Job},
    error::ApiError,
    request::{Context, Version},
};
use ai_company_application::{
    organization::{DepartmentNode, Departure, ManagerChange, Succession},
    ports::OrganizationTransaction,
};
use ai_company_domain::{EmploymentId, PositionId};
use axum::{
    extract::Path,
    routing::{get, post},
    Extension, Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;
type Reply = Result<Json<Value>, ApiError>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    employment_id: Uuid,
    version: i32,
    manager_employment_id: Uuid,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
enum Exit {
    End,
    Suspend,
    Transfer(Job),
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Handover {
    successor_id: Uuid,
    successor_version: i32,
    successor_position_id: Option<Uuid>,
    department_version: Option<i32>,
    departure: Exit,
}

async fn batch<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Json(changes): Json<Vec<Change>>,
) -> Reply {
    let changes: Vec<_> = changes
        .into_iter()
        .map(|c| ManagerChange {
            employee: EmploymentId::from_uuid(c.employment_id),
            version: c.version,
            manager: EmploymentId::from_uuid(c.manager_employment_id),
        })
        .collect();
    Ok(Json(Value::Array(
        ctx.service()
            .reassign_reports(&changes)
            .await?
            .iter()
            .map(employment)
            .collect(),
    )))
}
async fn handover<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
    Extension(Version(v)): Extension<Version>,
    Json(h): Json<Handover>,
) -> Reply {
    let plan = Succession {
        outgoing: EmploymentId::from_uuid(id),
        outgoing_version: v,
        successor: EmploymentId::from_uuid(h.successor_id),
        successor_version: h.successor_version,
        successor_position: h.successor_position_id.map(PositionId::from_uuid),
        department_version: h.department_version,
        departure: match h.departure {
            Exit::End => Departure::End,
            Exit::Suspend => Departure::Suspend,
            Exit::Transfer(a) => Departure::Transfer(a.into()),
        },
    };
    Ok(Json(employment(&ctx.service().handover(plan).await?)))
}
async fn chain<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
) -> Reply {
    Ok(Json(Value::Array(
        ctx.service()
            .reporting_chain(EmploymentId::from_uuid(id))
            .await?
            .iter()
            .map(employment)
            .collect(),
    )))
}
async fn reports<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
) -> Reply {
    Ok(Json(Value::Array(
        ctx.service()
            .direct_reports(EmploymentId::from_uuid(id))
            .await?
            .iter()
            .map(employment)
            .collect(),
    )))
}
fn node(n: &DepartmentNode) -> Value {
    json!({"department":department(&n.department),"children":n.children.iter().map(node).collect::<Vec<_>>()})
}
async fn chart<T: OrganizationTransaction>(Extension(ctx): Context<T>) -> Reply {
    let svc = ctx.service();
    let tree = svc.department_tree().await?;
    let staff = svc.current_employments().await?;
    Ok(Json(
        json!({"department_tree":node(&tree),"root_leader_id":svc.root_leader().await?.map(EmploymentId::into_uuid),
        "employments":staff.iter().map(employment).collect::<Vec<_>>() }),
    ))
}
pub fn routes<T: OrganizationTransaction + 'static>() -> Router {
    Router::new()
        .route("/org-chart", get(chart::<T>))
        .route("/employments/{id}/reporting-chain", get(chain::<T>))
        .route("/employments/{id}/direct-reports", get(reports::<T>))
        .route("/employments/{id}/handover", post(handover::<T>))
        .route("/employments/reassign-reports", post(batch::<T>))
}

use crate::{
    company::{department, position},
    employees::{agent, employment, Job},
    error::ApiError,
    request::{Context, Version},
};
use ai_company_application::{
    organization::{DepartmentNode, Departure, ManagerChange, Succession},
    ports::OrganizationTransaction,
};
use ai_company_domain::DepartmentId;
use ai_company_domain::{EmploymentId, PositionId};
use axum::{
    extract::Path,
    routing::{get, post},
    Extension, Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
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
#[derive(Default)]
struct Members {
    ids: Vec<Uuid>,
    active: usize,
}

fn node(n: &DepartmentNode, members: &mut HashMap<DepartmentId, Members>) -> Value {
    let group = members.remove(&n.department.id).unwrap_or_default();
    json!({"department":department(&n.department),"member_employment_ids":group.ids,
        "active_count":group.active,"children":n.children.iter().map(|child|node(child,members)).collect::<Vec<_>>()})
}
async fn chart<T: OrganizationTransaction>(Extension(ctx): Context<T>) -> Reply {
    let svc = ctx.service();
    let tree = svc.department_tree().await?;
    let staff = svc.current_employments().await?;
    let agents = svc.current_agents().await?;
    let positions = svc.positions().await?;
    let mut members: HashMap<DepartmentId, Members> = HashMap::new();
    let mut reports: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for item in &staff {
        let row = item.snapshot();
        let group = members.entry(row.department_id).or_default();
        group.ids.push(row.id.into_uuid());
        group.active += usize::from(item.is_active());
        let id = row.id.into_uuid();
        reports.entry(id).or_default();
        if let Some(manager) = row.manager_employment_id {
            reports.entry(manager.into_uuid()).or_default().push(id);
        }
    }
    Ok(Json(json!({
        "department_tree":node(&tree,&mut members),
        "root_leader_id":staff.iter().find(|e|e.is_active_root()).map(|e|e.snapshot().id.into_uuid()),
        "employments":staff.iter().map(employment).collect::<Vec<_>>(),
        "direct_reports":reports,
        "agents":agents.iter().map(agent).collect::<Vec<_>>(),
        "positions":positions.iter().filter(|p|p.status.is_active()).map(position).collect::<Vec<_>>()
    })))
}
pub fn routes<T: OrganizationTransaction + 'static>() -> Router {
    Router::new()
        .route("/org-chart", get(chart::<T>))
        .route("/employments/{id}/reporting-chain", get(chain::<T>))
        .route("/employments/{id}/direct-reports", get(reports::<T>))
        .route("/employments/{id}/handover", post(handover::<T>))
        .route("/employments/reassign-reports", post(batch::<T>))
}

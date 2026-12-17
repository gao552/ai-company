use crate::{
    error::ApiError,
    request::{Context, Version},
};
use ai_company_application::ports::OrganizationTransaction;
use ai_company_domain::{
    Company, Department, DepartmentId, EmploymentId, EntityStatus, Position, PositionId,
};
use axum::{
    extract::Path,
    routing::{get, post, put},
    Extension, Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

type Reply = Result<Json<Value>, ApiError>;
fn status(s: EntityStatus) -> &'static str {
    if s.is_active() {
        "active"
    } else {
        "archived"
    }
}
fn company(c: &Company) -> Value {
    json!({"id":c.id.to_string(),"owner_id":c.owner_id.to_string(),"name":c.name,"description":c.description,
        "status":status(c.status),"version":c.version,"created_at":c.created_at.to_rfc3339(),"updated_at":c.updated_at.to_rfc3339()})
}
pub(crate) fn department(d: &Department) -> Value {
    json!({"id":d.id.to_string(),"name":d.name,"description":d.description,
    "parent_id":d.parent_id.map(DepartmentId::into_uuid),"leader_employment_id":d.leader_employment_id.map(EmploymentId::into_uuid),
    "status":status(d.status),"version":d.version,"created_at":d.created_at.to_rfc3339(),"updated_at":d.updated_at.to_rfc3339()})
}
pub(super) fn position(p: &Position) -> Value {
    json!({"id":p.id.to_string(),"title":p.title,"responsibilities":p.responsibilities,
    "status":status(p.status),"version":p.version,"created_at":p.created_at.to_rfc3339(),"updated_at":p.updated_at.to_rfc3339()})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Init {
    name: String,
    #[serde(default)]
    description: String,
    root_name: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewDepartment {
    name: String,
    #[serde(default)]
    description: String,
    parent_id: Uuid,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditDepartment {
    name: Option<String>,
    description: Option<String>,
    #[serde(default, deserialize_with = "crate::present")]
    parent_id: Option<Option<Uuid>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Leader {
    #[serde(deserialize_with = "Option::deserialize")]
    leader_employment_id: Option<Uuid>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewPosition {
    title: String,
    #[serde(default)]
    responsibilities: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditPosition {
    title: Option<String>,
    responsibilities: Option<Vec<String>>,
}

async fn init<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Json(data): Json<Init>,
) -> Reply {
    let (c, d) = ctx
        .service()
        .initialize(&data.name, &data.description, &data.root_name)
        .await?;
    Ok(Json(
        json!({"company":company(&c),"root_department":department(&d)}),
    ))
}
async fn info<T: OrganizationTransaction>(Extension(ctx): Context<T>) -> Reply {
    Ok(Json(company(&ctx.service().company().await?)))
}
async fn new_dept<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Json(d): Json<NewDepartment>,
) -> Reply {
    Ok(Json(department(
        &ctx.service()
            .create_department(
                DepartmentId::from_uuid(d.parent_id),
                &d.name,
                &d.description,
            )
            .await?,
    )))
}
async fn departments<T: OrganizationTransaction>(Extension(ctx): Context<T>) -> Reply {
    Ok(Json(Value::Array(
        ctx.service()
            .departments()
            .await?
            .iter()
            .map(department)
            .collect(),
    )))
}
async fn dept<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
) -> Reply {
    Ok(Json(department(
        &ctx.service()
            .department(DepartmentId::from_uuid(id))
            .await?,
    )))
}
async fn edit_dept<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
    Extension(Version(v)): Extension<Version>,
    Json(d): Json<EditDepartment>,
) -> Reply {
    let s = ctx.service();
    let old = s.department(DepartmentId::from_uuid(id)).await?;
    let parent = d
        .parent_id
        .map(|p| p.map(DepartmentId::from_uuid))
        .unwrap_or(old.parent_id);
    Ok(Json(department(
        &s.update_department(
            old.id,
            v,
            d.name.as_deref().unwrap_or(&old.name),
            d.description.as_deref().unwrap_or(&old.description),
            parent,
        )
        .await?,
    )))
}
async fn leader<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
    Extension(Version(v)): Extension<Version>,
    Json(d): Json<Leader>,
) -> Reply {
    Ok(Json(department(
        &ctx.service()
            .set_department_leader(
                DepartmentId::from_uuid(id),
                v,
                d.leader_employment_id.map(EmploymentId::from_uuid),
            )
            .await?,
    )))
}
async fn archive_dept<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
    Extension(Version(v)): Extension<Version>,
) -> Reply {
    Ok(Json(department(
        &ctx.service()
            .archive_department(DepartmentId::from_uuid(id), v)
            .await?,
    )))
}
async fn new_pos<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Json(p): Json<NewPosition>,
) -> Reply {
    Ok(Json(position(
        &ctx.service()
            .create_position(&p.title, p.responsibilities)
            .await?,
    )))
}
async fn positions<T: OrganizationTransaction>(Extension(ctx): Context<T>) -> Reply {
    Ok(Json(Value::Array(
        ctx.service()
            .positions()
            .await?
            .iter()
            .map(position)
            .collect(),
    )))
}
async fn pos<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
) -> Reply {
    Ok(Json(position(
        &ctx.service().position(PositionId::from_uuid(id)).await?,
    )))
}
async fn edit_pos<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
    Extension(Version(v)): Extension<Version>,
    Json(p): Json<EditPosition>,
) -> Reply {
    let s = ctx.service();
    let old = s.position(PositionId::from_uuid(id)).await?;
    Ok(Json(position(
        &s.update_position(
            old.id,
            v,
            p.title.as_deref().unwrap_or(&old.title),
            p.responsibilities.unwrap_or(old.responsibilities),
        )
        .await?,
    )))
}
async fn archive_pos<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
    Extension(Version(v)): Extension<Version>,
) -> Reply {
    Ok(Json(position(
        &ctx.service()
            .archive_position(PositionId::from_uuid(id), v)
            .await?,
    )))
}
async fn overview<T: OrganizationTransaction>(Extension(ctx): Context<T>) -> Reply {
    let (company, c) = ctx.service().overview().await?;
    Ok(Json(json!({
        "company_name":company.name,"department_count":c.departments,"position_count":c.positions,
        "employee_count":c.employees,"active_employees":c.active,"suspended_employees":c.suspended,
        "ended_employments":c.ended,"pending_approvals":c.pending,"root_leader":c.leader
    })))
}
pub fn routes<T: OrganizationTransaction + 'static>() -> Router {
    Router::new()
        .route("/company/overview", get(overview::<T>))
        .route("/company", get(info::<T>).post(init::<T>))
        .route("/departments", get(departments::<T>).post(new_dept::<T>))
        .route("/departments/{id}", get(dept::<T>).patch(edit_dept::<T>))
        .route("/departments/{id}/leader", put(leader::<T>))
        .route("/departments/{id}/archive", post(archive_dept::<T>))
        .route("/positions", get(positions::<T>).post(new_pos::<T>))
        .route("/positions/{id}", get(pos::<T>).patch(edit_pos::<T>))
        .route("/positions/{id}/archive", post(archive_pos::<T>))
}

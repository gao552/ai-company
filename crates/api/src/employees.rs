use crate::{
    error::ApiError,
    request::{Context, Version},
};
use ai_company_application::{
    organization::{Assignment, EmployeeProfile},
    ports::{EmploymentFilter, OrganizationTransaction, Page},
};
use ai_company_domain::{
    Agent, AgentId, DepartmentId, Employment, EmploymentId, EmploymentStatus, PositionId,
};
use axum::{
    extract::{Path, Query},
    http::StatusCode,
    routing::{get, patch, post},
    Extension, Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;
type Reply = Result<Json<Value>, ApiError>;

pub(super) fn agent(a: &Agent) -> Value {
    json!({"id":a.id.to_string(),"name":a.name,"biography":a.biography,"personality":a.personality,
        "version":a.version,"created_at":a.created_at.to_rfc3339(),"updated_at":a.updated_at.to_rfc3339()})
}
pub(super) fn employment(e: &Employment) -> Value {
    let s = e.snapshot();
    let status = match s.status {
        EmploymentStatus::Active => "active",
        EmploymentStatus::Suspended => "suspended",
        EmploymentStatus::Ended => "ended",
    };
    json!({"id":s.id.to_string(),"agent_id":s.agent_id.to_string(),"department_id":s.department_id.to_string(),"position_id":s.position_id.to_string(),
        "manager_employment_id":s.manager_employment_id.map(EmploymentId::into_uuid),"status":status,
        "version":s.version,"joined_at":s.joined_at.to_rfc3339(),"ended_at":s.ended_at.map(|t|t.to_rfc3339()),
        "created_at":s.created_at.to_rfc3339(),"updated_at":s.updated_at.to_rfc3339()})
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Job {
    department_id: Uuid,
    position_id: Uuid,
    manager_employment_id: Option<Uuid>,
}
impl From<Job> for Assignment {
    fn from(j: Job) -> Self {
        Self {
            department_id: DepartmentId::from_uuid(j.department_id),
            position_id: PositionId::from_uuid(j.position_id),
            manager_id: j.manager_employment_id.map(EmploymentId::from_uuid),
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hire {
    name: String,
    #[serde(default)]
    biography: String,
    #[serde(default)]
    personality: String,
    assignment: Job,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    name: Option<String>,
    biography: Option<String>,
    personality: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rehire {
    agent_id: Uuid,
    assignment: Job,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Move {
    department_id: Option<Uuid>,
    position_id: Option<Uuid>,
    #[serde(default, deserialize_with = "crate::present")]
    manager_employment_id: Option<Option<Uuid>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Filter {
    agent_id: Option<Uuid>,
    department_id: Option<Uuid>,
    position_id: Option<Uuid>,
    status: Option<String>,
    limit: Option<u32>,
    offset: Option<u32>,
}

pub(super) fn page(limit: Option<u32>, offset: Option<u32>) -> Result<Page, ApiError> {
    let limit = limit.unwrap_or(50);
    if !(1..=200).contains(&limit) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "INVALID_LIMIT"));
    }
    Ok(Page {
        limit,
        offset: offset.unwrap_or(0),
    })
}

impl Filter {
    fn parse(self) -> Result<(EmploymentFilter, Page), ApiError> {
        let status = match self.status.as_deref() {
            None => None,
            Some("active") => Some(EmploymentStatus::Active),
            Some("suspended") => Some(EmploymentStatus::Suspended),
            Some("ended") => Some(EmploymentStatus::Ended),
            _ => return Err(ApiError(StatusCode::BAD_REQUEST, "INVALID_STATUS")),
        };
        Ok((
            EmploymentFilter {
                agent_id: self.agent_id.map(AgentId::from_uuid),
                department_id: self.department_id.map(DepartmentId::from_uuid),
                position_id: self.position_id.map(PositionId::from_uuid),
                status,
            },
            page(self.limit, self.offset)?,
        ))
    }
}

async fn hire<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Json(h): Json<Hire>,
) -> Reply {
    let (a, e) = ctx
        .service()
        .hire(
            EmployeeProfile {
                name: h.name,
                biography: h.biography,
                personality: h.personality,
            },
            h.assignment.into(),
        )
        .await?;
    Ok(Json(json!({"agent":agent(&a),"current":employment(&e)})))
}
async fn detail<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
) -> Reply {
    let d = ctx.service().employee(AgentId::from_uuid(id)).await?;
    Ok(Json(
        json!({"agent":agent(&d.agent),"current":d.current.as_ref().map(employment)}),
    ))
}
async fn edit<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
    Extension(Version(v)): Extension<Version>,
    Json(input): Json<Edit>,
) -> Reply {
    let svc = ctx.service();
    let old = svc.employee(AgentId::from_uuid(id)).await?.agent;
    let p = EmployeeProfile {
        name: input.name.unwrap_or(old.name),
        biography: input.biography.unwrap_or(old.biography),
        personality: input.personality.unwrap_or(old.personality),
    };
    Ok(Json(agent(&svc.update_profile(old.id, v, p).await?)))
}
async fn list<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Query(query): Query<Filter>,
) -> Reply {
    let (f, p) = query.parse()?;
    Ok(Json(Value::Array(
        ctx.service()
            .employees(f, p)
            .await?
            .iter()
            .map(agent)
            .collect(),
    )))
}
async fn history<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Query(query): Query<Filter>,
) -> Reply {
    let (f, p) = query.parse()?;
    Ok(Json(Value::Array(
        ctx.service()
            .employment_history(f, p)
            .await?
            .iter()
            .map(employment)
            .collect(),
    )))
}
async fn rehire<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Json(h): Json<Rehire>,
) -> Reply {
    Ok(Json(employment(
        &ctx.service()
            .rehire(AgentId::from_uuid(h.agent_id), h.assignment.into())
            .await?,
    )))
}
async fn reassign<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
    Extension(Version(v)): Extension<Version>,
    Json(m): Json<Move>,
) -> Reply {
    let svc = ctx.service();
    let id = EmploymentId::from_uuid(id);
    let old = svc.employment(id).await?;
    let s = old.snapshot();
    let job = Assignment {
        department_id: m
            .department_id
            .map(DepartmentId::from_uuid)
            .unwrap_or(s.department_id),
        position_id: m
            .position_id
            .map(PositionId::from_uuid)
            .unwrap_or(s.position_id),
        manager_id: m
            .manager_employment_id
            .map(|id| id.map(EmploymentId::from_uuid))
            .unwrap_or(s.manager_employment_id),
    };
    Ok(Json(employment(&svc.reassign(id, v, job).await?)))
}
async fn suspend<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
    Extension(Version(v)): Extension<Version>,
) -> Reply {
    Ok(Json(employment(
        &ctx.service()
            .suspend(EmploymentId::from_uuid(id), v)
            .await?,
    )))
}
async fn resume<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
    Extension(Version(v)): Extension<Version>,
) -> Reply {
    Ok(Json(employment(
        &ctx.service().resume(EmploymentId::from_uuid(id), v).await?,
    )))
}
async fn end_employment<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
    Extension(Version(v)): Extension<Version>,
) -> Reply {
    Ok(Json(employment(
        &ctx.service()
            .end_employment(EmploymentId::from_uuid(id), v)
            .await?,
    )))
}
pub fn routes<T: OrganizationTransaction + 'static>() -> Router {
    Router::new()
        .route("/agents", get(list::<T>).post(hire::<T>))
        .route("/agents/{id}", get(detail::<T>).patch(edit::<T>))
        .route("/employments", get(history::<T>).post(rehire::<T>))
        .route("/employments/{id}", patch(reassign::<T>))
        .route("/employments/{id}/suspend", post(suspend::<T>))
        .route("/employments/{id}/resume", post(resume::<T>))
        .route("/employments/{id}/end", post(end_employment::<T>))
}

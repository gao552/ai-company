use crate::{
    employees::page,
    error::ApiError,
    request::{Context, Version},
};
use ai_company_application::ports::OrganizationTransaction;
use ai_company_domain::approval::ApprovalId;
use axum::{
    extract::{Path, Query},
    routing::{get, post, put},
    Extension, Json, Router,
};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

type Reply = Result<Json<Value>, ApiError>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyInput {
    action: String,
    name: String,
    required: bool,
    steps: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditPolicy {
    name: String,
    required: bool,
    steps: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Application {
    action: String,
    title: String,
    reason: String,
    payload: Value,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Note {
    #[serde(default)]
    comment: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Filter {
    status: Option<String>,
    limit: Option<u32>,
    offset: Option<u32>,
}

async fn policies<T: OrganizationTransaction>(Extension(ctx): Context<T>) -> Reply {
    Ok(Json(Value::Array(ctx.service().approval_policies().await?)))
}
async fn create_policy<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Json(p): Json<PolicyInput>,
) -> Reply {
    Ok(Json(
        ctx.service()
            .configure_policy(&p.action, &p.name, p.required, p.steps, None)
            .await?,
    ))
}
async fn update_policy<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(action): Path<String>,
    Extension(Version(v)): Extension<Version>,
    Json(p): Json<EditPolicy>,
) -> Reply {
    Ok(Json(
        ctx.service()
            .configure_policy(&action, &p.name, p.required, p.steps, Some(v))
            .await?,
    ))
}
async fn submit<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Json(a): Json<Application>,
) -> Reply {
    Ok(Json(
        ctx.service()
            .submit_approval(&a.action, &a.title, &a.reason, a.payload)
            .await?,
    ))
}
async fn list<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Query(f): Query<Filter>,
) -> Reply {
    Ok(Json(Value::Array(
        ctx.service()
            .approval_requests(f.status.as_deref(), page(f.limit, f.offset)?)
            .await?,
    )))
}
async fn detail<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
) -> Reply {
    Ok(Json(
        ctx.service()
            .approval_detail(ApprovalId::from_uuid(id))
            .await?,
    ))
}

async fn approve<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
    Extension(Version(v)): Extension<Version>,
    Json(note): Json<Note>,
) -> Reply {
    Ok(Json(
        ctx.service()
            .review_approval(ApprovalId::from_uuid(id), v, true, &note.comment)
            .await?,
    ))
}
async fn reject<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
    Extension(Version(v)): Extension<Version>,
    Json(note): Json<Note>,
) -> Reply {
    Ok(Json(
        ctx.service()
            .review_approval(ApprovalId::from_uuid(id), v, false, &note.comment)
            .await?,
    ))
}
async fn withdraw<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
    Extension(Version(v)): Extension<Version>,
    Json(note): Json<Note>,
) -> Reply {
    Ok(Json(
        ctx.service()
            .withdraw_approval(ApprovalId::from_uuid(id), v, &note.comment)
            .await?,
    ))
}
async fn cancel<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
    Extension(Version(v)): Extension<Version>,
    Json(note): Json<Note>,
) -> Reply {
    Ok(Json(
        ctx.service()
            .cancel_approval(ApprovalId::from_uuid(id), v, &note.comment)
            .await?,
    ))
}

async fn execute<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
    Extension(Version(v)): Extension<Version>,
    body: axum::body::Bytes,
) -> Reply {
    if !body.is_empty()
        && !matches!(serde_json::from_slice::<Value>(&body),Ok(Value::Object(map)) if map.is_empty())
    {
        return Err(ApiError(
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "IMMUTABLE_APPROVAL",
        ));
    }
    Ok(Json(
        ctx.service()
            .execute_approval(ApprovalId::from_uuid(id), v)
            .await?,
    ))
}

pub fn routes<T: OrganizationTransaction + 'static>() -> Router {
    Router::new()
        .route(
            "/approval-policies",
            get(policies::<T>).post(create_policy::<T>),
        )
        .route("/approval-policies/{action}", put(update_policy::<T>))
        .route("/approvals", get(list::<T>).post(submit::<T>))
        .route("/approvals/{id}", get(detail::<T>))
        .route("/approvals/{id}/approve", post(approve::<T>))
        .route("/approvals/{id}/reject", post(reject::<T>))
        .route("/approvals/{id}/withdraw", post(withdraw::<T>))
        .route("/approvals/{id}/cancel", post(cancel::<T>))
        .route("/approvals/{id}/execute", post(execute::<T>))
}

use crate::{
    auth::{authenticate, bearer},
    employees::page,
    error::{envelope, ApiError},
    request::{Context, Version},
};
use ai_company_application::{
    agenda::{AgendaStore, Consultation, NewPlan, PlanAction},
    context::{Requirement, Source, TaskBrief},
    delivery::{Binding, DeliveryStore, FileDraft, Outputs},
    document::{DocumentService, DocumentStore, Reader},
    employee::{
        Colleague, EmployeeCredentialStore, EmployeePrincipal, EmployeeToolError, FoundingPlan,
        FoundingStore, HiringRequest, HiringRequestDraft, HiringRequestService,
        HiringRequestStatus, HiringRequestStore, RosterStore,
    },
    inspection::{InspectionStore, OpenInspection},
    knowledge::{Knowledge, KnowledgeStore},
    material::{MaterialStore, Upload},
    meeting::{Booking, MeetingStore, Response as MeetingResponse},
    memory::{Draft as MemoryDraft, MemoryService, MemoryStore},
    message::{MessageService, MessageStore},
    ports::{CredentialStore, OrganizationStore, OrganizationTransaction, Page, Principal},
    project::{Change, NewProject, ProjectStore, Publication},
    runtime::RuntimeStore,
    task::{Proposal, TaskService, TaskStore},
    work_profile::{ProfileStore, ProfileUpdate},
};
use ai_company_domain::{
    calendar::Kickoff,
    document::{Audience, Document, DocumentHeader},
    identity::{DocumentId, MemoryId, MessageId, TaskId},
    memory::{Layer, Memory, Retire},
    message::Message,
    task::{Action, Participant, Task},
    EmploymentId,
};
use axum::{
    extract::{Path, Query, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::{from_fn, from_fn_with_state, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Extension, Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

type Reply = Result<Json<Value>, ApiError>;

const DEFAULT_TOKEN_TTL_SECONDS: i64 = 3600;

async fn authenticate_employee<S: EmployeeCredentialStore>(
    State(store): State<Arc<S>>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(token) = bearer(&request) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let principal = match store.authenticate_employee(token).await {
        Ok(Some(p)) => p,
        Ok(None) => return StatusCode::UNAUTHORIZED.into_response(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    request
        .extensions_mut()
        .insert(Participant::Employee(principal.employment));
    request.extensions_mut().insert(principal);
    next.run(request).await
}

fn project_routes<S: ProjectStore + 'static>() -> Router<Arc<S>> {
    Router::new()
        .route("/projects", get(projects::<S>))
        .route(
            "/projects/{id}",
            get(project::<S>).post(change_project::<S>),
        )
        .route("/projects/{id}/iterations", post(project_iteration::<S>))
        .route("/projects/{id}/library", post(publish_material::<S>))
        .route(
            "/projects/{id}/library/{material}/seen",
            post(acknowledge_material::<S>),
        )
}

async fn operations<S: ProjectStore>(
    State(s): State<Arc<S>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<Uuid>,
) -> Reply {
    Ok(Json(s.operations(p.human, id, None).await?))
}
async fn control<S: ProjectStore>(
    State(s): State<Arc<S>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<Uuid>,
    Json(input): Json<ai_company_application::project::Operation>,
) -> Reply {
    Ok(Json(s.operations(p.human, id, Some(input)).await?))
}
async fn create_project<S: ProjectStore>(
    State(s): State<Arc<S>>,
    Extension(p): Extension<Principal>,
    Json(input): Json<NewProject>,
) -> Reply {
    Ok(Json(json!({"id":s.create_project(p.human,input).await?})))
}
async fn projects<S: ProjectStore>(
    State(s): State<Arc<S>>,
    Extension(actor): Extension<Participant>,
) -> Reply {
    Ok(Json(s.projects(actor).await?))
}
async fn project<S: ProjectStore>(
    State(s): State<Arc<S>>,
    Extension(actor): Extension<Participant>,
    Path(id): Path<Uuid>,
) -> Reply {
    Ok(Json(s.project(actor, id).await?))
}
async fn change_project<S: ProjectStore>(
    State(s): State<Arc<S>>,
    Extension(actor): Extension<Participant>,
    Path(id): Path<Uuid>,
    Json(input): Json<Change>,
) -> Reply {
    s.change_project(actor, id, input).await?;
    Ok(Json(json!({"id":id})))
}
async fn project_iteration<S: ProjectStore>(
    State(s): State<Arc<S>>,
    Extension(actor): Extension<Participant>,
    Path(id): Path<Uuid>,
    Json(command): Json<ai_company_application::project::Iteration>,
) -> Reply {
    Ok(Json(s.iteration(actor, id, command).await?))
}
async fn publish_material<S: ProjectStore>(
    State(s): State<Arc<S>>,
    Extension(actor): Extension<Participant>,
    Path(id): Path<Uuid>,
    Json(input): Json<Publication>,
) -> Reply {
    Ok(Json(s.publish_material(actor, id, input).await?))
}
async fn acknowledge_material<S: ProjectStore>(
    State(s): State<Arc<S>>,
    Extension(actor): Extension<Participant>,
    Path((id, material)): Path<(Uuid, Uuid)>,
) -> Reply {
    s.acknowledge_material(actor, id, material).await?;
    Ok(Json(json!({"seen":true})))
}

fn material_routes<S: MaterialStore + 'static>() -> Router<Arc<S>> {
    Router::new()
        .route(
            "/materials",
            get(list_materials::<S>).post(upload_material::<S>),
        )
        .route("/materials/{id}", get(download_material::<S>))
        .route("/materials/{id}/preview", get(preview_material::<S>))
        .layer(axum::extract::DefaultBodyLimit::max(92 * 1024 * 1024))
}

async fn list_materials<S: MaterialStore>(
    State(s): State<Arc<S>>,
    Extension(actor): Extension<Participant>,
) -> Reply {
    Ok(Json(s.materials(actor).await?))
}
async fn preview_material<S: MaterialStore>(
    State(s): State<Arc<S>>,
    Extension(actor): Extension<Participant>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    Ok((
        [("cache-control", "no-store")],
        Json(s.preview(actor, id).await?),
    )
        .into_response())
}
async fn upload_material<S: MaterialStore>(
    State(s): State<Arc<S>>,
    Extension(actor): Extension<Participant>,
    Json(upload): Json<Upload>,
) -> Reply {
    Ok(Json(s.upload(actor, upload).await?))
}
async fn download_material<S: MaterialStore>(
    State(s): State<Arc<S>>,
    Extension(actor): Extension<Participant>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let bytes = s.original(actor, id).await?;
    Ok((
        [
            ("content-type", "application/octet-stream"),
            ("content-disposition", "attachment"),
            ("cache-control", "no-store"),
            ("x-content-type-options", "nosniff"),
        ],
        bytes,
    )
        .into_response())
}
async fn attach<S: MaterialStore>(
    State(s): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
    Json(ids): Json<Vec<Uuid>>,
) -> Reply {
    s.attach(p.employment, id, &ids).await?;
    Ok(Json(json!({"id":id})))
}
async fn owner_material_actor(
    Extension(p): Extension<Principal>,
    mut request: Request,
    next: Next,
) -> Response {
    request.extensions_mut().insert(Participant::Human(p.human));
    next.run(request).await
}

fn participant_json(p: Participant) -> Value {
    match p {
        Participant::Human(h) => json!({"type": "human", "id": h.to_string()}),
        Participant::Employee(e) => json!({"type": "employee", "id": e.to_string()}),
    }
}

fn task_json(t: &Task) -> Value {
    let kickoff = t.pending_kickoff.map(|k| match k {
        Kickoff::Department => "department",
        Kickoff::Team => "team",
    });
    json!({
        "id": t.id.to_string(),
        "parent_id": t.parent.map(TaskId::into_uuid),
        "reviewer": participant_json(t.reviewer),
        "objective": t.objective,
        "criteria": t.criteria,
        "amendment": t.amendment.as_ref().map(|a| json!({"objective": a.objective, "criteria": a.criteria})),
        "candidate": t.candidate.map(EmploymentId::into_uuid),
        "assignee": t.assignee.map(EmploymentId::into_uuid),
        "state": t.state.name(),
        "pending_kickoff": kickoff,
        "delivery": t.delivery,
        "dependencies": t.dependencies.iter().map(|d| d.into_uuid()).collect::<Vec<_>>(),
        "version": t.version,
    })
}

fn colleague_json(c: &Colleague) -> Value {
    json!({
        "employment_id": c.employment_id.to_string(),
        "agent_id": c.agent_id.to_string(),
        "name": c.name,
        "department_id": c.department_id.to_string(),
        "department": c.department,
        "position_id": c.position_id.to_string(),
        "position": c.position,
        "manager_employment_id": c.manager_employment_id.map(EmploymentId::into_uuid),
        "is_direct_report": c.is_direct_report,
        "is_manager": c.is_manager,
    })
}

fn message_json(m: &Message) -> Value {
    json!({
        "id": m.id.to_string(),
        "sender_employment_id": m.sender.to_string(),
        "recipient_employment_id": m.recipient.to_string(),
        "body": m.body,
        "sent_at": m.sent_at.to_rfc3339(),
        "acknowledged_at": m.acknowledged_at.map(|t| t.to_rfc3339()),
    })
}

fn doc_header_json(h: &DocumentHeader) -> Value {
    let audience = match h.audience {
        Audience::Company => json!({"scope": "company"}),
        Audience::Department(d) => json!({"scope": "department", "department_id": d.to_string()}),
        Audience::Position(p) => json!({"scope": "position", "position_id": p.to_string()}),
        Audience::Assignment(d, p) => {
            json!({"scope": "assignment", "department_id": d.to_string(), "position_id": p.to_string()})
        }
    };
    json!({
        "id": h.id.to_string(),
        "title": h.title,
        "version": h.version,
        "audience": audience,
    })
}

fn doc_json(d: &Document) -> Value {
    json!({
        "id": d.header.id.to_string(),
        "title": d.header.title,
        "version": d.header.version,
        "audience": doc_header_json(&d.header)["audience"],
        "content": d.content,
    })
}

fn memory_json(m: &Memory) -> Value {
    json!({
        "id": m.id.to_string(),
        "layer": m.layer.name(),
        "key": m.key,
        "content": m.content,
        "sources": m.sources.iter().map(|s| s.into_uuid()).collect::<Vec<_>>(),
        "version": m.version,
        "created_at": m.created_at.to_rfc3339(),
    })
}

fn hiring_json(h: &HiringRequest) -> Value {
    json!({
        "id": h.id.to_string(),
        "requester_employment_id": h.requester_employment_id.map(EmploymentId::into_uuid),
        "owner_id":h.owner_id,"lead_department_id":h.lead_department_id,"candidate_name":h.candidate_name,
        "related_task_id": h.related_task_id.map(TaskId::into_uuid),
        "role_title": h.role_title,
        "responsibilities": h.responsibilities,
        "requesting_department_id": h.requesting_department_id,
        "origin": h.origin,
        "skills_required": h.skills_required,
        "reason": h.reason,
        "status": h.status.as_str(),
        "version": h.version,
        "created_at": h.created_at.to_rfc3339(),
        "updated_at": h.updated_at.to_rfc3339(),
    })
}

fn parse_layer(value: &str) -> Result<Layer, ApiError> {
    match value {
        "experience" => Ok(Layer::Experience),
        "atom" => Ok(Layer::Atom),
        "scene" => Ok(Layer::Scene),
        "profile" => Ok(Layer::Profile),
        "work" => Ok(Layer::Work),
        _ => Err(ApiError(StatusCode::UNPROCESSABLE_ENTITY, "INVALID_LAYER")),
    }
}

async fn me<S: ProfileStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
) -> Reply {
    Ok(Json(store.work_profile(p.employment).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IntroductionUpdate {
    expected: i32,
    introduction: String,
}

async fn update_introduction<S: ProfileStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Json(input): Json<IntroductionUpdate>,
) -> Reply {
    let version = store
        .update_introduction(p.employment, input.expected, &input.introduction)
        .await?;
    Ok(Json(json!({"introduction_version":version})))
}

async fn owner_profile<S: ProfileStore>(
    State(store): State<Arc<S>>,
    Extension(_): Extension<Principal>,
    Path(id): Path<Uuid>,
) -> Reply {
    Ok(Json(store.work_profile(EmploymentId::from_uuid(id)).await?))
}

async fn update_profile<S: ProfileStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<Uuid>,
    Json(input): Json<ProfileUpdate>,
) -> Reply {
    Ok(Json(
        store
            .update_work_profile(p.human, EmploymentId::from_uuid(id), input)
            .await?,
    ))
}

async fn roster<S: RosterStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
) -> Reply {
    let list = store.roster(p.employment).await?;
    Ok(Json(Value::Array(
        list.iter().map(colleague_json).collect(),
    )))
}

async fn tasks<S: TaskStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
) -> Reply {
    let svc = TaskService::new(store.as_ref(), Participant::Employee(p.employment));
    let items = svc.tasks().await?;
    Ok(Json(Value::Array(items.iter().map(task_json).collect())))
}

async fn task_history<S: TaskStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
) -> Reply {
    let svc = TaskService::new(store.as_ref(), Participant::Employee(p.employment));
    let events = svc.history(TaskId::from_uuid(id)).await?;
    Ok(Json(Value::Array(
        events
            .into_iter()
            .map(|e| {
                json!({
                    "actor": participant_json(e.actor),
                    "version": e.version,
                    "action": e.action,
                    "note": e.note,
                    "snapshot": e.snapshot,
                    "occurred_at": e.occurred_at.to_rfc3339(),
                })
            })
            .collect(),
    )))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedBody {
    expected: i32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TextActionBody {
    expected: i32,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReasonActionBody {
    expected: i32,
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KickoffBody {
    expected: i32,
    minutes: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmitBody {
    verification: Option<ai_company_application::delivery::Verification>,
    #[serde(default)]
    outputs: Outputs,
    expected: i32,
    delivery: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewBody {
    expected: i32,
    decision: String,
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubtaskBody {
    brief: Option<TaskBrief>,
    candidate: Uuid,
    objective: String,
    #[serde(default)]
    criteria: String,
    #[serde(default)]
    dependencies: Vec<Uuid>,
}

async fn apply_task_action<S: TaskStore>(
    store: &S,
    actor: EmploymentId,
    id: Uuid,
    expected: i32,
    action: Action,
) -> Reply {
    let svc = TaskService::new(store, Participant::Employee(actor));
    let updated = svc.change(TaskId::from_uuid(id), expected, action).await?;
    Ok(Json(task_json(&updated)))
}

async fn accept_task<S: TaskStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
    Json(body): Json<ExpectedBody>,
) -> Reply {
    apply_task_action(
        store.as_ref(),
        p.employment,
        id,
        body.expected,
        Action::Accept,
    )
    .await
}

async fn decline_task<S: TaskStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
    Json(body): Json<ReasonActionBody>,
) -> Reply {
    apply_task_action(
        store.as_ref(),
        p.employment,
        id,
        body.expected,
        Action::Decline(body.reason),
    )
    .await
}

async fn kickoff_task<S: TaskStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
    Json(body): Json<KickoffBody>,
) -> Reply {
    apply_task_action(
        store.as_ref(),
        p.employment,
        id,
        body.expected,
        Action::RecordKickoff(body.minutes),
    )
    .await
}

async fn discuss_task<S: TaskStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
    Json(body): Json<TextActionBody>,
) -> Reply {
    apply_task_action(
        store.as_ref(),
        p.employment,
        id,
        body.expected,
        Action::Discuss(body.text),
    )
    .await
}

async fn block_task<S: TaskStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
    Json(body): Json<ReasonActionBody>,
) -> Reply {
    apply_task_action(
        store.as_ref(),
        p.employment,
        id,
        body.expected,
        Action::Block(body.reason),
    )
    .await
}

async fn resume_task<S: TaskStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
    Json(body): Json<ExpectedBody>,
) -> Reply {
    apply_task_action(
        store.as_ref(),
        p.employment,
        id,
        body.expected,
        Action::Resume,
    )
    .await
}

async fn submit_task<S: TaskStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
    Json(body): Json<SubmitBody>,
) -> Reply {
    let svc = TaskService::new(store.as_ref(), Participant::Employee(p.employment));
    let t = svc
        .submit_checked(
            TaskId::from_uuid(id),
            body.expected,
            body.delivery,
            body.outputs,
            body.verification,
        )
        .await?;
    Ok(Json(task_json(&t)))
}

async fn review_task<S: TaskStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
    Json(body): Json<ReviewBody>,
) -> Reply {
    let action = match body.decision.as_str() {
        "approve" => Action::Approve(body.reason),
        "return" => Action::Return(body.reason.unwrap_or_default()),
        _ => {
            return Err(ApiError(
                StatusCode::UNPROCESSABLE_ENTITY,
                "INVALID_DECISION",
            ))
        }
    };
    apply_task_action(store.as_ref(), p.employment, id, body.expected, action).await
}

struct Reviewer(Participant);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for Reviewer {
    type Rejection = ApiError;
    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, ApiError> {
        if let Some(p) = parts.extensions.get::<EmployeePrincipal>() {
            return Ok(Self(Participant::Employee(p.employment)));
        }
        parts
            .extensions
            .get::<Principal>()
            .filter(|p| p.owner)
            .map(|p| Self(Participant::Human(p.human)))
            .ok_or(ApiError(StatusCode::FORBIDDEN, "FORBIDDEN"))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviseBody {
    expected: i32,
    candidate: Uuid,
    objective: String,
    criteria: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferBody {
    expected: i32,
    candidate: Uuid,
}

async fn revise<S: TaskStore>(
    State(store): State<Arc<S>>,
    Reviewer(actor): Reviewer,
    Path(id): Path<Uuid>,
    Json(body): Json<ReviseBody>,
) -> Reply {
    let action = Action::Revise {
        candidate: EmploymentId::from_uuid(body.candidate),
        objective: body.objective,
        criteria: body.criteria,
    };
    let task = TaskService::new(store.as_ref(), actor)
        .change(TaskId::from_uuid(id), body.expected, action)
        .await?;
    Ok(Json(task_json(&task)))
}

async fn offer_transfer<S: TaskStore>(
    State(store): State<Arc<S>>,
    Reviewer(actor): Reviewer,
    Path(id): Path<Uuid>,
    Json(body): Json<TransferBody>,
) -> Reply {
    let action = Action::OfferTransfer(EmploymentId::from_uuid(body.candidate));
    let task = TaskService::new(store.as_ref(), actor)
        .change(TaskId::from_uuid(id), body.expected, action)
        .await?;
    Ok(Json(task_json(&task)))
}

async fn cancel_transfer<S: TaskStore>(
    State(store): State<Arc<S>>,
    Reviewer(actor): Reviewer,
    Path(id): Path<Uuid>,
    Json(body): Json<ExpectedBody>,
) -> Reply {
    let task = TaskService::new(store.as_ref(), actor)
        .change(TaskId::from_uuid(id), body.expected, Action::CancelTransfer)
        .await?;
    Ok(Json(task_json(&task)))
}

fn creation_key(headers: &HeaderMap) -> Result<Option<&str>, ApiError> {
    let key = crate::request::header(headers, "idempotency-key")?;
    if key.is_some_and(|k| k.trim().is_empty() || k.len() > 200) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "INVALID_IDEMPOTENCY_KEY"));
    }
    Ok(key)
}

async fn delegate_subtask<S: TaskStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(parent_id): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<SubtaskBody>,
) -> Reply {
    let svc = TaskService::new(store.as_ref(), Participant::Employee(p.employment));
    let created = svc
        .propose_brief(
            creation_key(&headers)?,
            Proposal {
                parent: Some(TaskId::from_uuid(parent_id)),
                candidate: EmploymentId::from_uuid(body.candidate),
                objective: body.objective,
                criteria: body.criteria,
                dependencies: body
                    .dependencies
                    .into_iter()
                    .map(TaskId::from_uuid)
                    .collect(),
            },
            body.brief,
        )
        .await?;
    Ok(Json(task_json(&created)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendMessageBody {
    recipient: Uuid,
    body: String,
    request_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MessageQuery {
    #[serde(default)]
    pending_only: bool,
    limit: Option<u32>,
    offset: Option<u32>,
}

async fn current_work<S: RuntimeStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
) -> Reply {
    let Some(job) = store
        .next_job(p.agent)
        .await
        .map_err(EmployeeToolError::from)?
        .filter(|j| j.employment == p.employment)
    else {
        return Ok(Json(Value::Null));
    };
    let context =
        serde_json::from_str::<Value>(&job.assignment_for_employee()).unwrap_or(Value::Null);
    Ok(Json(
        json!({"id":job.id,"step":job.steps,"purpose":if job.study().is_some() { "study" } else if job.is_knowledge() { "knowledge" } else { &job.purpose },"actions":ai_company_application::action::available(&job),
        "assignment":context,"coordination":job.coordination,"progress":job.progress}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkReply {
    step: i64,
    decision: Value,
}

async fn work_reply<S: RuntimeStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
    Json(input): Json<WorkReply>,
) -> Reply {
    let job = store
        .next_job(p.agent)
        .await
        .map_err(EmployeeToolError::from)?
        .filter(|j| j.employment == p.employment && j.id == id && j.steps == input.step)
        .ok_or(EmployeeToolError::Conflict)?;
    let (outcome, progress) =
        ai_company_application::inspection::external_decision(&job, &input.decision)
            .ok_or(EmployeeToolError::Invalid)?;
    store
        .checkpoint(
            &job,
            &ai_company_application::runtime::Step {
                outcome,
                progress,
                input_tokens: 0,
                output_tokens: 0,
            },
        )
        .await
        .map_err(EmployeeToolError::from)?;
    Ok(Json(json!({"id":id,"step":job.steps+1})))
}

async fn agenda<S: AgendaStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
) -> Reply {
    Ok(Json(store.agenda(p.employment).await?))
}

#[derive(Deserialize)]
struct InspectionPage {
    #[serde(default)]
    offset: u32,
}

async fn inspectable_work<S: InspectionStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Query(page): Query<InspectionPage>,
) -> Reply {
    Ok(Json(
        store.inspectable_work(p.employment, page.offset).await?,
    ))
}

async fn inspect_work<S: InspectionStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Json(input): Json<OpenInspection>,
) -> Reply {
    Ok(Json(store.inspect_work(p.employment, input).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectionFeedback {
    feedback: String,
}

async fn inspection_feedback<S: InspectionStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
    Json(input): Json<InspectionFeedback>,
) -> Reply {
    store
        .inspection_feedback(p.employment, id, &input.feedback)
        .await?;
    Ok(Json(json!({"inspection":id})))
}

async fn create_plan<S: AgendaStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Json(body): Json<NewPlan>,
) -> Reply {
    Ok(Json(
        json!({"id":store.create_plan(p.employment,body).await?}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanNote {
    note: Option<String>,
}

async fn act_on_plan<S: AgendaStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path((id, action)): Path<(Uuid, PlanAction)>,
    body: Option<Json<PlanNote>>,
) -> Reply {
    store
        .act_on_plan(p.employment, id, action, body.and_then(|v| v.0.note))
        .await?;
    Ok(Json(json!({"id":id})))
}

async fn book_meeting<S: MeetingStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Json(body): Json<Booking>,
) -> Reply {
    Ok(Json(json!({"id":store.book(p.employment,body).await?})))
}
async fn meetings<S: MeetingStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
) -> Reply {
    Ok(Json(store.meetings(p.employment).await?))
}
async fn respond_meeting<S: MeetingStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path((id, action)): Path<(Uuid, MeetingResponse)>,
) -> Reply {
    store.respond(p.employment, id, action).await?;
    Ok(Json(json!({"id":id})))
}

async fn send_message<S: MessageStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Json(body): Json<SendMessageBody>,
) -> Reply {
    let svc = MessageService::new(store.as_ref(), p.employment);
    let request_id = body.request_id.unwrap_or_else(Uuid::new_v4);
    let id = svc
        .send(
            EmploymentId::from_uuid(body.recipient),
            request_id,
            &body.body,
        )
        .await?;
    Ok(Json(json!({
        "id": id.to_string(),
        "request_id": request_id.to_string(),
    })))
}

async fn list_messages<S: MessageStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Query(q): Query<MessageQuery>,
) -> Reply {
    let svc = MessageService::new(store.as_ref(), p.employment);
    let items = if q.pending_only {
        svc.pending(q.limit.unwrap_or(50)).await?
    } else {
        svc.inbox(Page {
            limit: q.limit.unwrap_or(50),
            offset: q.offset.unwrap_or(0),
        })
        .await?
    };
    Ok(Json(Value::Array(items.iter().map(message_json).collect())))
}

async fn ack_message<S: MessageStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
) -> Reply {
    let svc = MessageService::new(store.as_ref(), p.employment);
    svc.acknowledge(MessageId::from_uuid(id)).await?;
    Ok(Json(json!({"acknowledged": true, "id": id.to_string()})))
}

async fn document_catalog<S: DocumentStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
) -> Reply {
    let svc = DocumentService::new(store.as_ref(), Reader::Employee(p.employment));
    let docs = svc.catalog().await?;
    Ok(Json(Value::Array(
        docs.iter().map(doc_header_json).collect(),
    )))
}

async fn read_document<S: DocumentStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
) -> Reply {
    let svc = DocumentService::new(store.as_ref(), Reader::Employee(p.employment));
    let doc = svc
        .read(DocumentId::from_uuid(id))
        .await?
        .ok_or(ApiError(StatusCode::NOT_FOUND, "DOCUMENT_NOT_FOUND"))?;
    Ok(Json(doc_json(&doc)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MemoryQuery {
    layer: Option<String>,
    key: Option<String>,
    keyword: Option<String>,
    limit: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveMemoryBody {
    layer: String,
    key: String,
    content: String,
    #[serde(default)]
    sources: Vec<Uuid>,
    #[serde(default)]
    expected: i32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RetireMemoryBody {
    action: String,
}

async fn knowledge<S: KnowledgeStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Json(command): Json<Knowledge>,
) -> Reply {
    Ok(Json(store.knowledge(p.employment, &command).await?))
}

async fn query_memories<S: MemoryStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Query(q): Query<MemoryQuery>,
) -> Reply {
    let svc = MemoryService::new(store.as_ref(), p.employment);
    let layer = parse_layer(q.layer.as_deref().unwrap_or("work"))?;
    if let Some(key) = q.key {
        let items: Vec<Value> = svc
            .current(layer, &key)
            .await?
            .iter()
            .map(memory_json)
            .collect();
        return Ok(Json(Value::Array(items)));
    }
    let items = svc
        .search(
            layer,
            q.keyword.as_deref().unwrap_or(""),
            q.limit.unwrap_or(20),
        )
        .await?;
    Ok(Json(Value::Array(items.iter().map(memory_json).collect())))
}

async fn memory_revision<S: MemoryStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
) -> Reply {
    let svc = MemoryService::new(store.as_ref(), p.employment);
    let item = svc
        .revision(MemoryId::from_uuid(id))
        .await?
        .ok_or(ApiError(StatusCode::NOT_FOUND, "MEMORY_NOT_FOUND"))?;
    Ok(Json(memory_json(&item)))
}

async fn save_memory<S: MemoryStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Json(body): Json<SaveMemoryBody>,
) -> Reply {
    let svc = MemoryService::new(store.as_ref(), p.employment);
    let layer = parse_layer(&body.layer)?;
    let sources: Vec<MemoryId> = body.sources.into_iter().map(MemoryId::from_uuid).collect();
    let saved = svc
        .save(MemoryDraft {
            layer,
            key: &body.key,
            content: &body.content,
            sources: &sources,
            expected: body.expected,
        })
        .await?;
    Ok(Json(memory_json(&saved)))
}

async fn retire_memory<S: MemoryStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
    Json(body): Json<RetireMemoryBody>,
) -> Reply {
    let action = match body.action.as_str() {
        "archive" => Retire::Archive,
        "forget" => Retire::Forget,
        _ => {
            return Err(ApiError(
                StatusCode::UNPROCESSABLE_ENTITY,
                "INVALID_RETIRE_ACTION",
            ))
        }
    };
    let svc = MemoryService::new(store.as_ref(), p.employment);
    svc.retire(MemoryId::from_uuid(id), action).await?;
    Ok(Json(json!({"retired": true, "id": id.to_string()})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HiringSubmitBody {
    related_task_id: Option<Uuid>,
    role_title: String,
    responsibilities: Option<String>,
    skills_required: String,
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PageQuery {
    limit: Option<u32>,
    offset: Option<u32>,
}

async fn submit_hiring_request<S: HiringRequestStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    headers: HeaderMap,
    Json(body): Json<HiringSubmitBody>,
) -> Reply {
    let svc = HiringRequestService::new(store.as_ref());
    let created = svc
        .submit(
            p.employment,
            HiringRequestDraft {
                key: creation_key(&headers)?,
                related_task_id: body.related_task_id.map(TaskId::from_uuid),
                role_title: &body.role_title,
                responsibilities: body.responsibilities.as_deref(),
                skills_required: &body.skills_required,
                reason: &body.reason,
            },
        )
        .await?;
    Ok(Json(hiring_json(&created)))
}

async fn list_employee_hiring_requests<S: HiringRequestStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Query(q): Query<PageQuery>,
) -> Reply {
    let svc = HiringRequestService::new(store.as_ref());
    let items = svc
        .list_for_employee(p.employment, page(q.limit, q.offset)?)
        .await?;
    Ok(Json(Value::Array(items.iter().map(hiring_json).collect())))
}

async fn bind_input<S: DeliveryStore>(
    State(s): State<Arc<S>>,
    Reviewer(actor): Reviewer,
    Path(id): Path<Uuid>,
    Json(b): Json<Binding>,
) -> Reply {
    Ok(Json(task_json(
        &s.bind_input(actor, TaskId::from_uuid(id), b).await?,
    )))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmissionQuery {
    version: Option<i32>,
}
async fn submission<S: DeliveryStore>(
    State(s): State<Arc<S>>,
    Reviewer(actor): Reviewer,
    Path(id): Path<Uuid>,
    Query(q): Query<SubmissionQuery>,
) -> Reply {
    Ok(Json(
        s.submission(actor, TaskId::from_uuid(id), q.version)
            .await?,
    ))
}
async fn inputs<S: DeliveryStore>(
    State(s): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path((id, phase)): Path<(Uuid, String)>,
) -> Reply {
    Ok(Json(
        s.task_inputs(p.employment, TaskId::from_uuid(id), &phase)
            .await?,
    ))
}
async fn new_file<S: DeliveryStore>(
    State(s): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Json(d): Json<FileDraft>,
) -> Reply {
    Ok(Json(s.save_file(p.employment, None, d).await?))
}
async fn update_file<S: DeliveryStore>(
    State(s): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
    Json(d): Json<FileDraft>,
) -> Reply {
    Ok(Json(s.save_file(p.employment, Some(id), d).await?))
}
async fn read_file<S: DeliveryStore>(
    State(s): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
) -> Reply {
    Ok(Json(s.files(p.employment, Some(id)).await?))
}
async fn list_files<S: DeliveryStore>(
    State(s): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
) -> Reply {
    Ok(Json(s.files(p.employment, None).await?))
}
async fn execute_task<S: RuntimeStore>(
    State(s): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
) -> Reply {
    let job = s
        .enqueue(
            p.employment,
            ai_company_application::runtime::Work::Execute(TaskId::from_uuid(id)),
        )
        .await
        .map_err(EmployeeToolError::from)?;
    Ok(Json(json!({"job_id":job})))
}
async fn work_files<S: RuntimeStore>(
    State(s): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
) -> Reply {
    Ok(Json(
        s.work_files(p.employment, TaskId::from_uuid(id))
            .await
            .map_err(EmployeeToolError::from)?,
    ))
}
async fn pause_job<S: RuntimeStore>(
    State(s): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
) -> Reply {
    s.pause(p.employment, id)
        .await
        .map_err(EmployeeToolError::from)?;
    Ok(Json(json!({"paused":true})))
}
async fn resume_job<S: RuntimeStore>(
    State(s): State<Arc<S>>,
    Extension(p): Extension<EmployeePrincipal>,
    Path(id): Path<Uuid>,
) -> Reply {
    s.resume_execution(p.employment, id)
        .await
        .map_err(EmployeeToolError::from)?;
    Ok(Json(json!({"resumed":true})))
}

pub fn employee_tools<S>(store: Arc<S>) -> Router
where
    S: EmployeeCredentialStore
        + DeliveryStore
        + RuntimeStore
        + RosterStore
        + HiringRequestStore
        + TaskStore
        + AgendaStore
        + ProfileStore
        + MaterialStore
        + ProjectStore
        + MeetingStore
        + MessageStore
        + DocumentStore
        + KnowledgeStore
        + MemoryStore
        + 'static,
{
    let routes = Router::new()
        .merge(project_routes::<S>())
        .merge(material_routes::<S>())
        .route("/meetings/{id}/materials", axum::routing::put(attach::<S>))
        .route("/me", get(me::<S>))
        .route(
            "/me/introduction",
            axum::routing::put(update_introduction::<S>),
        )
        .route("/work", get(current_work::<S>))
        .route("/work/{id}", post(work_reply::<S>))
        .route(
            "/inspections",
            get(inspectable_work::<S>).post(inspect_work::<S>),
        )
        .route("/inspections/{id}/feedback", post(inspection_feedback::<S>))
        .route("/plans", get(agenda::<S>).post(create_plan::<S>))
        .route("/plans/{id}/{action}", post(act_on_plan::<S>))
        .route("/meetings", get(meetings::<S>).post(book_meeting::<S>))
        .route("/meetings/{id}/{action}", post(respond_meeting::<S>))
        .route("/tasks/{id}/execute", post(execute_task::<S>))
        .route("/tasks/{id}/work-files", get(work_files::<S>))
        .route("/jobs/{id}/pause", post(pause_job::<S>))
        .route("/jobs/{id}/resume", post(resume_job::<S>))
        .route("/tasks/{id}/inputs/{phase}", get(inputs::<S>))
        .route("/files", get(list_files::<S>).post(new_file::<S>))
        .route("/files/{id}", get(read_file::<S>).put(update_file::<S>))
        .route("/roster", get(roster::<S>))
        .route("/tasks", get(tasks::<S>))
        .route("/tasks/{id}/bindings", post(bind_input::<S>))
        .route("/tasks/{id}/submission", get(submission::<S>))
        .route("/tasks/{id}/brief", get(task_brief::<S>))
        .route("/tasks/{id}/revise", post(revise::<S>))
        .route("/tasks/{id}/offer-transfer", post(offer_transfer::<S>))
        .route("/tasks/{id}/cancel-transfer", post(cancel_transfer::<S>))
        .route("/tasks/{id}/history", get(task_history::<S>))
        .route("/tasks/{id}/accept", post(accept_task::<S>))
        .route("/tasks/{id}/decline", post(decline_task::<S>))
        .route("/tasks/{id}/kickoff", post(kickoff_task::<S>))
        .route("/tasks/{id}/discuss", post(discuss_task::<S>))
        .route("/tasks/{id}/block", post(block_task::<S>))
        .route("/tasks/{id}/resume", post(resume_task::<S>))
        .route("/tasks/{id}/submit", post(submit_task::<S>))
        .route("/tasks/{id}/review", post(review_task::<S>))
        .route("/tasks/{id}/subtasks", post(delegate_subtask::<S>))
        .route("/messages", get(list_messages::<S>).post(send_message::<S>))
        .route("/messages/{id}/ack", post(ack_message::<S>))
        .route("/documents", get(document_catalog::<S>))
        .route("/documents/{id}", get(read_document::<S>))
        .route("/knowledge", post(knowledge::<S>))
        .route("/memories", get(query_memories::<S>).post(save_memory::<S>))
        .route("/memories/{id}", get(memory_revision::<S>))
        .route("/memories/{id}/retire", post(retire_memory::<S>))
        .route(
            "/hiring-requests",
            get(list_employee_hiring_requests::<S>).post(submit_hiring_request::<S>),
        )
        .with_state(store.clone())
        .fallback(|| async { StatusCode::NOT_FOUND })
        .layer(from_fn_with_state(store, authenticate_employee::<S>))
        .layer(from_fn(envelope));
    Router::new().nest("/employee/v1", routes)
}

// ---------------------------------------------------------------------------
// Owner management endpoints (mounted under /v1 inside management)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IssueTokenBody {
    ttl_seconds: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HiringFilterQuery {
    status: Option<String>,
    limit: Option<u32>,
    offset: Option<u32>,
}

async fn issue_token<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
    body: Option<Json<IssueTokenBody>>,
) -> Reply {
    let ttl = body
        .and_then(|b| b.0.ttl_seconds)
        .unwrap_or(DEFAULT_TOKEN_TTL_SECONDS);
    if !(1..=86_400 * 30).contains(&ttl) {
        return Err(ApiError(StatusCode::UNPROCESSABLE_ENTITY, "INVALID_TTL"));
    }
    let mut tx = ctx.begin().await.map_err(EmployeeToolError::from)?;
    let token = tx
        .issue_employee_token(
            ctx.human_id(),
            ctx.request_id(),
            EmploymentId::from_uuid(id),
            ttl,
        )
        .await
        .map_err(EmployeeToolError::from)?;
    ctx.finish(tx).await.map_err(EmployeeToolError::from)?;
    let token = token.ok_or(ApiError(StatusCode::NOT_FOUND, "EMPLOYMENT_NOT_FOUND"))?;
    Ok(Json(json!({
        "employment_id": id.to_string(),
        "token": token,
        "expires_in_seconds": ttl,
    })))
}

async fn revoke_tokens<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
) -> Reply {
    let mut tx = ctx.begin().await.map_err(EmployeeToolError::from)?;
    let found = tx
        .revoke_employee_tokens(
            ctx.human_id(),
            ctx.request_id(),
            EmploymentId::from_uuid(id),
        )
        .await
        .map_err(EmployeeToolError::from)?;
    ctx.finish(tx).await.map_err(EmployeeToolError::from)?;
    if !found {
        return Err(ApiError(StatusCode::NOT_FOUND, "EMPLOYMENT_NOT_FOUND"));
    }
    Ok(Json(json!({
        "employment_id": id.to_string(),
        "revoked": true,
    })))
}

async fn owner_list_hiring_requests<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Query(q): Query<HiringFilterQuery>,
) -> Reply {
    let status = match q.status.as_deref() {
        None => None,
        Some(s) => Some(
            HiringRequestStatus::parse(s)
                .ok_or(ApiError(StatusCode::BAD_REQUEST, "INVALID_STATUS"))?,
        ),
    };
    let mut tx = ctx.begin().await.map_err(EmployeeToolError::from)?;
    let rows = tx
        .hiring_requests(status, page(q.limit, q.offset)?)
        .await
        .map_err(EmployeeToolError::from)?;
    ctx.finish(tx).await.map_err(EmployeeToolError::from)?;
    Ok(Json(Value::Array(rows.iter().map(hiring_json).collect())))
}

async fn resolve_hiring<T: OrganizationTransaction>(
    ctx: Arc<ai_company_application::request::RequestStore<T>>,
    id: Uuid,
    expected: i32,
    status: HiringRequestStatus,
) -> Reply {
    let owner = ctx.human_id();
    let request_id = ctx.request_id();
    let mut tx = ctx.begin().await.map_err(EmployeeToolError::from)?;
    let updated = tx
        .resolve_hiring_request(owner, id, expected, status, request_id)
        .await?;
    ctx.finish(tx).await.map_err(EmployeeToolError::from)?;
    Ok(Json(hiring_json(&updated)))
}

async fn dismiss_hiring_request<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
    Extension(Version(v)): Extension<Version>,
) -> Reply {
    resolve_hiring(ctx, id, v, HiringRequestStatus::Dismissed).await
}

async fn fulfill_hiring_request<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Path(id): Path<Uuid>,
    Extension(Version(v)): Extension<Version>,
) -> Reply {
    resolve_hiring(ctx, id, v, HiringRequestStatus::Fulfilled).await
}

pub(super) fn owner_routes<T: OrganizationTransaction + 'static>() -> Router {
    Router::new()
        .route("/employments/{id}/tokens", post(issue_token::<T>))
        .route("/employments/{id}/tokens/revoke", post(revoke_tokens::<T>))
        .route("/hiring-requests", get(owner_list_hiring_requests::<T>))
        .route(
            "/hiring-requests/{id}/dismiss",
            post(dismiss_hiring_request::<T>),
        )
        .route(
            "/hiring-requests/{id}/fulfill",
            post(fulfill_hiring_request::<T>),
        )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerProposeBody {
    #[serde(default)]
    autonomous: bool,
    brief: Option<TaskBrief>,
    candidate: Uuid,
    objective: String,
    #[serde(default)]
    criteria: String,
}

async fn owner_list_tasks<S: TaskStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<Principal>,
) -> Reply {
    let svc = TaskService::new(store.as_ref(), Participant::Human(p.human));
    let items = svc.tasks().await?;
    Ok(Json(Value::Array(items.iter().map(task_json).collect())))
}

async fn owner_propose_task<S: TaskStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<Principal>,
    headers: HeaderMap,
    Json(body): Json<OwnerProposeBody>,
) -> Reply {
    let svc = TaskService::new(store.as_ref(), Participant::Human(p.human));
    let created = svc
        .propose_delivery(
            creation_key(&headers)?,
            Proposal {
                parent: None,
                candidate: EmploymentId::from_uuid(body.candidate),
                objective: body.objective,
                criteria: body.criteria,
                dependencies: vec![],
            },
            body.brief,
            body.autonomous,
        )
        .await?;
    Ok(Json(task_json(&created)))
}

async fn owner_task_history<S: TaskStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<Uuid>,
) -> Reply {
    let svc = TaskService::new(store.as_ref(), Participant::Human(p.human));
    let events = svc.history(TaskId::from_uuid(id)).await?;
    Ok(Json(Value::Array(
        events
            .into_iter()
            .map(|e| {
                json!({
                    "actor": participant_json(e.actor),
                    "version": e.version,
                    "action": e.action,
                    "note": e.note,
                    "snapshot": e.snapshot,
                    "occurred_at": e.occurred_at.to_rfc3339(),
                })
            })
            .collect(),
    )))
}

async fn owner_review_task<S: TaskStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<Uuid>,
    Json(body): Json<ReviewBody>,
) -> Reply {
    let action = match body.decision.as_str() {
        "approve" => Action::Approve(body.reason),
        "return" => Action::Return(body.reason.unwrap_or_default()),
        _ => {
            return Err(ApiError(
                StatusCode::UNPROCESSABLE_ENTITY,
                "INVALID_DECISION",
            ))
        }
    };
    let svc = TaskService::new(store.as_ref(), Participant::Human(p.human));
    let updated = svc
        .change(TaskId::from_uuid(id), body.expected, action)
        .await?;
    Ok(Json(task_json(&updated)))
}

async fn publish_requirement<S: TaskStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<Principal>,
    Path((id, version)): Path<(Uuid, i32)>,
    Json(doc): Json<Requirement>,
) -> Reply {
    let source = Source { id, version };
    store
        .publish_requirement(Participant::Human(p.human), source.clone(), doc)
        .await?;
    Ok(Json(json!(source)))
}

async fn task_brief<S: TaskStore>(
    State(store): State<Arc<S>>,
    Reviewer(actor): Reviewer,
    Path(id): Path<Uuid>,
) -> Reply {
    Ok(Json(json!(
        store.task_brief(actor, TaskId::from_uuid(id)).await?
    )))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpeningTurn {
    #[serde(default)]
    summarize: bool,
    #[serde(default)]
    prior_jobs: Vec<Uuid>,
    #[serde(default)]
    materials: Vec<Uuid>,
    source: Uuid,
    speaker: Uuid,
    topic: String,
    discussion: String,
}

async fn opening_turn<S: RuntimeStore>(
    State(store): State<Arc<S>>,
    Extension(_owner): Extension<Principal>,
    Json(turn): Json<OpeningTurn>,
) -> Reply {
    if turn.topic.trim().is_empty() {
        return Err(ApiError(StatusCode::UNPROCESSABLE_ENTITY, "EMPTY_TOPIC"));
    }
    let id = store
        .enqueue(
            EmploymentId::from_uuid(turn.speaker),
            ai_company_application::runtime::Work::Opening {
                summarize: turn.summarize,
                source: turn.source,
                topic: &turn.topic,
                discussion: &turn.discussion,
                prior_jobs: &turn.prior_jobs,
                materials: &turn.materials,
            },
        )
        .await
        .map_err(EmployeeToolError::from)?;
    Ok(Json(json!({"job_id":id})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AssistanceReply {
    step: i64,
    completed: bool,
}

async fn assistance_requests<S: RuntimeStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<Principal>,
) -> Reply {
    Ok(Json(store.assistance_requests(p.human).await?))
}

async fn answer_assistance<S: RuntimeStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<Uuid>,
    Json(input): Json<AssistanceReply>,
) -> Reply {
    store
        .answer_assistance(p.human, id, input.step, input.completed)
        .await?;
    Ok(Json(json!({"id":id})))
}

async fn reserve_leadership<S: FoundingStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<Principal>,
    Json(plan): Json<FoundingPlan>,
) -> Reply {
    store.reserve_leadership(p.human, plan).await?;
    Ok(Json(json!({"reserved":true})))
}

async fn prepare<S: AgendaStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<Principal>,
    Json(input): Json<ai_company_application::agenda::OpeningResearch>,
) -> Reply {
    Ok(Json(json!({"plans":store.prepare(p.human,input).await?})))
}

async fn control_preparation<S: AgendaStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<Principal>,
    Json(input): Json<ai_company_application::agenda::ControlPreparation>,
) -> Reply {
    store.control_preparation(p.human, input).await?;
    Ok(Json(json!({"updated":true})))
}

async fn consult<S: AgendaStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<Principal>,
    Json(input): Json<Consultation>,
) -> Reply {
    Ok(Json(json!({"plans":store.consult(p.human,input).await?})))
}
async fn consultations<S: AgendaStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<Principal>,
    Path(source): Path<Uuid>,
) -> Reply {
    Ok(Json(store.consultations(p.human, source).await?))
}
async fn close_consultations<S: AgendaStore>(
    State(store): State<Arc<S>>,
    Extension(p): Extension<Principal>,
    Path(source): Path<Uuid>,
) -> Reply {
    store.close_consultations(p.human, source).await?;
    Ok(Json(json!({"closed":true})))
}

pub fn owner_tasks<S>(store: Arc<S>) -> Router
where
    S: CredentialStore
        + DeliveryStore
        + TaskStore
        + RuntimeStore
        + ProfileStore
        + MaterialStore
        + ProjectStore
        + AgendaStore
        + FoundingStore
        + 'static,
{
    let routes = Router::new()
        .route(
            "/employments/{id}/work-profile",
            get(owner_profile::<S>).put(update_profile::<S>),
        )
        .merge(
            project_routes::<S>()
                .route("/projects", post(create_project::<S>))
                .merge(material_routes::<S>())
                .layer(from_fn(owner_material_actor)),
        )
        .route(
            "/projects/{id}/operations",
            get(operations::<S>).post(control::<S>),
        )
        .route("/consultations", post(consult::<S>))
        .route("/opening-research", post(prepare::<S>))
        .route("/opening-research/control", post(control_preparation::<S>))
        .route(
            "/consultations/{source}",
            get(consultations::<S>).delete(close_consultations::<S>),
        )
        .route("/assistance", get(assistance_requests::<S>))
        .route("/leadership", post(reserve_leadership::<S>))
        .route("/jobs/{id}/assistance", post(answer_assistance::<S>))
        .route("/meetings/turn", post(opening_turn::<S>))
        .route(
            "/requirements/{id}/versions/{version}",
            axum::routing::put(publish_requirement::<S>),
        )
        .route(
            "/tasks",
            get(owner_list_tasks::<S>).post(owner_propose_task::<S>),
        )
        .route("/tasks/{id}/bindings", post(bind_input::<S>))
        .route("/tasks/{id}/submission", get(submission::<S>))
        .route("/tasks/{id}/brief", get(task_brief::<S>))
        .route("/tasks/{id}/revise", post(revise::<S>))
        .route("/tasks/{id}/offer-transfer", post(offer_transfer::<S>))
        .route("/tasks/{id}/cancel-transfer", post(cancel_transfer::<S>))
        .route("/tasks/{id}/history", get(owner_task_history::<S>))
        .route("/tasks/{id}/review", post(owner_review_task::<S>))
        .with_state(store.clone())
        .fallback(|| async { StatusCode::NOT_FOUND })
        .layer(from_fn_with_state(store, authenticate::<S>))
        .layer(from_fn(envelope));
    Router::new().nest("/owner/v1", routes)
}

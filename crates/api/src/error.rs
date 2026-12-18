use ai_company_application::{
    document::DocumentError, employee::EmployeeToolError, meeting::MeetingError,
    memory::MemoryError, message::MessageError, organization::OrganizationError as Org,
    ports::StoreError, task::TaskError,
};
use axum::{
    extract::Request,
    http::{header::WWW_AUTHENTICATE, StatusCode as Status},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub struct ApiError(pub Status, pub &'static str);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut res = self.0.into_response();
        res.extensions_mut().insert(self);
        res
    }
}

impl From<Org> for ApiError {
    fn from(error: Org) -> Self {
        let code = match error {
            Org::Store(StoreError::IdempotencyConflict) => "IDEMPOTENCY_KEY_CONFLICT",
            Org::Store(StoreError::MissingTransaction) | Org::Store(StoreError::Database(_)) => {
                return Self(Status::INTERNAL_SERVER_ERROR, "DATABASE_ERROR")
            }
            Org::Store(StoreError::LockUnavailable) => {
                return Self(Status::SERVICE_UNAVAILABLE, "LOCK_UNAVAILABLE")
            }
            Org::Store(StoreError::StaleVersion) => {
                return Self(Status::PRECONDITION_FAILED, "STALE_RESOURCE_VERSION")
            }
            Org::Store(StoreError::NotInitialized) => {
                return Self(Status::NOT_FOUND, "COMPANY_NOT_INITIALIZED")
            }
            Org::Store(StoreError::CompanyExists) => "COMPANY_EXISTS",
            Org::Store(StoreError::RootDepartmentConflict) => "ROOT_DEPARTMENT_CONFLICT",
            Org::Store(StoreError::RootLeaderConflict) => "ROOT_LEADER_CONFLICT",
            Org::Store(StoreError::EmploymentConflict) => "EMPLOYMENT_CONFLICT",
            Org::Store(StoreError::Constraint(_)) => "CONSTRAINT_VIOLATION",
            Org::Store(StoreError::Invalid(_)) | Org::InvalidEmployment(_) => "INVALID_EMPLOYMENT",
            Org::ApprovalRequired => "APPROVAL_REQUIRED",
            Org::ApprovalNotFound => return Self(Status::NOT_FOUND, "APPROVAL_NOT_FOUND"),
            Org::InvalidApproval => return Self(Status::UNPROCESSABLE_ENTITY, "INVALID_APPROVAL"),
            Org::InvalidTransition => "INVALID_APPROVAL_STATE",
            Org::Forbidden => return Self(Status::FORBIDDEN, "FORBIDDEN"),
            Org::AgentNotFound
            | Org::EmploymentNotFound
            | Org::DepartmentNotFound
            | Org::PositionNotFound => return Self(Status::NOT_FOUND, "NOT_FOUND"),
            Org::BlankName | Org::InvalidBatch => {
                return Self(Status::UNPROCESSABLE_ENTITY, "INVALID_INPUT")
            }
            Org::NoCurrentEmployment => "UNENDED_EMPLOYMENT_REQUIRED",
            Org::InactiveManager => "ACTIVE_EMPLOYMENT_REQUIRED",
            Org::InvalidRootLeader => "ROOT_LEADER_REQUIRED",
            Org::InvalidSuccessor => "INVALID_SUCCESSOR",
            Org::ReportingCycle => "REPORTING_CYCLE",
            Org::HasReports => "ACTIVE_SUBORDINATES",
            Org::DepartmentLeader => "DEPARTMENT_LEADER",
            Org::InvalidDepartmentLeader => "INVALID_DEPARTMENT_LEADER",
            Org::Archived => "ARCHIVED",
            Org::InvalidRoot => "INVALID_ROOT",
            Org::DepartmentCycle => "DEPARTMENT_CYCLE",
            Org::ArchiveBlocked => "ARCHIVE_BLOCKED",
        };
        Self(Status::CONFLICT, code)
    }
}

fn store_error(err: StoreError) -> ApiError {
    match err {
        StoreError::IdempotencyConflict => ApiError(Status::CONFLICT, "IDEMPOTENCY_KEY_CONFLICT"),
        StoreError::LockUnavailable => ApiError(Status::SERVICE_UNAVAILABLE, "LOCK_UNAVAILABLE"),
        StoreError::StaleVersion => ApiError(Status::PRECONDITION_FAILED, "STALE_RESOURCE_VERSION"),
        StoreError::NotInitialized => ApiError(Status::NOT_FOUND, "COMPANY_NOT_INITIALIZED"),
        StoreError::Invalid(_) => ApiError(Status::UNPROCESSABLE_ENTITY, "INVALID_INPUT"),
        StoreError::Constraint(_) => ApiError(Status::CONFLICT, "CONSTRAINT_VIOLATION"),
        StoreError::MissingTransaction | StoreError::Database(_) => {
            ApiError(Status::INTERNAL_SERVER_ERROR, "DATABASE_ERROR")
        }
        _ => ApiError(Status::CONFLICT, "CONFLICT"),
    }
}

impl From<TaskError> for ApiError {
    fn from(error: TaskError) -> Self {
        match error {
            TaskError::KickoffRequired => Self(Status::CONFLICT, "KICKOFF_REQUIRED"),
            TaskError::Forbidden => Self(Status::FORBIDDEN, "FORBIDDEN"),
            TaskError::Invalid => Self(Status::UNPROCESSABLE_ENTITY, "INVALID_TASK_ACTION"),
            TaskError::NotFound => Self(Status::NOT_FOUND, "TASK_NOT_FOUND"),
            TaskError::Unfinished => Self(Status::CONFLICT, "UNFINISHED_DEPENDENCIES"),
            TaskError::Store(e) => store_error(e),
        }
    }
}

impl From<MessageError> for ApiError {
    fn from(error: MessageError) -> Self {
        match error {
            MessageError::Inactive => Self(Status::FORBIDDEN, "ACTIVE_EMPLOYMENT_REQUIRED"),
            MessageError::Invalid => Self(Status::UNPROCESSABLE_ENTITY, "INVALID_MESSAGE"),
            MessageError::NotFound => Self(Status::NOT_FOUND, "MESSAGE_NOT_FOUND"),
            MessageError::Store(e) => store_error(e),
        }
    }
}

impl From<DocumentError> for ApiError {
    fn from(error: DocumentError) -> Self {
        match error {
            DocumentError::Forbidden => Self(Status::FORBIDDEN, "FORBIDDEN"),
            DocumentError::Invalid => Self(Status::UNPROCESSABLE_ENTITY, "INVALID_DOCUMENT"),
            DocumentError::Store(e) => store_error(e),
        }
    }
}

impl From<MemoryError> for ApiError {
    fn from(error: MemoryError) -> Self {
        match error {
            MemoryError::Inactive => Self(Status::FORBIDDEN, "ACTIVE_EMPLOYMENT_REQUIRED"),
            MemoryError::Invalid => Self(Status::UNPROCESSABLE_ENTITY, "INVALID_MEMORY"),
            MemoryError::Conflict => Self(Status::CONFLICT, "MEMORY_CONFLICT"),
            MemoryError::Store(e) => store_error(e),
        }
    }
}

impl From<EmployeeToolError> for ApiError {
    fn from(error: EmployeeToolError) -> Self {
        match error {
            EmployeeToolError::Forbidden => Self(Status::FORBIDDEN, "FORBIDDEN"),
            EmployeeToolError::NotFound => Self(Status::NOT_FOUND, "NOT_FOUND"),
            EmployeeToolError::Invalid => Self(Status::UNPROCESSABLE_ENTITY, "INVALID_INPUT"),
            EmployeeToolError::Conflict => Self(Status::CONFLICT, "CONFLICT"),
            EmployeeToolError::Store(e) => store_error(e),
        }
    }
}

/// 在最外层统一处理提取器、认证和业务错误，禁止回显请求原文和数据库错误。
pub async fn envelope(mut request: Request, next: Next) -> Response {
    let id = Uuid::new_v4();
    request.extensions_mut().insert(id);
    let mut res = next.run(request).await;
    let status = res.status();
    if status.is_client_error() || status.is_server_error() {
        let code = res
            .extensions()
            .get::<ApiError>()
            .map(|e| e.1)
            .unwrap_or(match status {
                Status::UNAUTHORIZED => "UNAUTHENTICATED",
                Status::FORBIDDEN => "FORBIDDEN",
                Status::NOT_FOUND => "NOT_FOUND",
                Status::METHOD_NOT_ALLOWED => "METHOD_NOT_ALLOWED",
                s if s.is_server_error() => "INTERNAL_ERROR",
                _ => "INVALID_REQUEST",
            });
        res=(status,Json(json!({"error":{"code":code,"message":status.canonical_reason().unwrap_or("Error"),"request_id":id.to_string()}}))).into_response();
        if status == Status::UNAUTHORIZED {
            res.headers_mut()
                .insert(WWW_AUTHENTICATE, "Bearer".parse().unwrap());
        }
    }
    res.headers_mut()
        .insert("x-request-id", id.to_string().parse().unwrap());
    res
}

impl From<MeetingError> for ApiError {
    fn from(error: MeetingError) -> Self {
        match error {
            MeetingError::Invalid => Self(Status::UNPROCESSABLE_ENTITY, "INVALID_MEETING"),
            MeetingError::Forbidden => Self(Status::FORBIDDEN, "MEETING_UNAVAILABLE"),
            MeetingError::Conflict => Self(Status::CONFLICT, "MEETING_CONFLICT"),
            MeetingError::Store(e) => store_error(e),
        }
    }
}

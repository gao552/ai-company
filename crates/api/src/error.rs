use ai_company_application::{organization::OrganizationError as Org, ports::StoreError};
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

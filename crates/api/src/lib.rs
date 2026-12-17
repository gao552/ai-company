//! HTTP 传输层。

mod approvals;
mod audit;
pub mod auth;
mod company;
mod employee;
mod employees;
pub mod error;
mod reporting;
pub mod request;

pub use employee::{employee_tools, owner_tasks};

use std::sync::Arc;

use ai_company_application::HealthProbe;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Json;
use axum::routing::get;
use axum::Router;
use serde::Serialize;

#[derive(Clone)]
pub struct AppState {
    health: Arc<dyn HealthProbe>,
}

impl AppState {
    pub fn new(health: Arc<dyn HealthProbe>) -> Self {
        Self { health }
    }
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    status: &'static str,
    database: &'static str,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .with_state(state)
}

async fn health(State(state): State<AppState>) -> (StatusCode, Json<HealthResponse>) {
    match state.health.check().await {
        Ok(()) => (
            StatusCode::OK,
            Json(HealthResponse {
                status: "ok",
                database: "up",
            }),
        ),
        Err(error) => {
            tracing::warn!(%error, "readiness check failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(HealthResponse {
                    status: "degraded",
                    database: "down",
                }),
            )
        }
    }
}

// 区分 PATCH 中省略的字段和显式 null。
fn present<'de, D: serde::Deserializer<'de>, T: serde::Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

pub fn management<S>(store: Arc<S>) -> Router
where
    S: ai_company_application::ports::OrganizationStore
        + ai_company_application::ports::CredentialStore
        + 'static,
    S::Transaction: 'static,
{
    use axum::middleware::{from_fn, from_fn_with_state};
    let routes = company::routes::<S::Transaction>()
        .route("/audit-records", get(audit::list::<S::Transaction>))
        .merge(approvals::routes::<S::Transaction>())
        .merge(reporting::routes::<S::Transaction>())
        .merge(employees::routes::<S::Transaction>())
        .merge(employee::owner_routes::<S::Transaction>())
        .fallback(|| async { StatusCode::NOT_FOUND })
        .layer(from_fn_with_state(store.clone(), request::transaction::<S>))
        .layer(from_fn_with_state(store, auth::authenticate::<S>))
        .layer(from_fn(error::envelope));
    Router::new().nest("/v1", routes)
}

#[cfg(test)]
mod tests {
    use ai_company_application::HealthError;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;

    struct FakeProbe {
        result: Result<(), &'static str>,
    }

    #[async_trait]
    impl HealthProbe for FakeProbe {
        async fn check(&self) -> Result<(), HealthError> {
            self.result.map_err(HealthError::new)
        }
    }

    fn app(result: Result<(), &'static str>) -> Router {
        router(AppState::new(Arc::new(FakeProbe { result })))
    }

    async fn json_body(response: axum::response::Response) -> Value {
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body must be readable")
            .to_bytes();
        serde_json::from_slice(&bytes).expect("body must be JSON")
    }

    #[tokio::test]
    async fn health_returns_200_when_database_is_up() {
        let response = app(Ok(()))
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert_eq!(body["status"], "ok");
        assert_eq!(body["database"], "up");
    }

    #[tokio::test]
    async fn health_returns_503_when_database_is_down() {
        let response = app(Err("database unavailable"))
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = json_body(response).await;
        assert_eq!(body["status"], "degraded");
        assert_eq!(body["database"], "down");
    }

    #[tokio::test]
    async fn unknown_route_returns_404() {
        let response = app(Ok(()))
            .oneshot(
                Request::builder()
                    .uri("/missing")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}

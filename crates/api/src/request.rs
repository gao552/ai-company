use crate::error::ApiError;
use ai_company_application::{
    organization::OrganizationError,
    ports::{OrganizationStore, Principal},
    request::{RequestStore, SavedResponse, WriteRequest},
};
use axum::{
    body::{to_bytes, Body},
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode as Status},
    middleware::Next,
    response::{IntoResponse, Response},
    Extension, Json,
};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use uuid::Uuid;

pub type Context<T> = Extension<Arc<RequestStore<T>>>;
#[derive(Clone, Copy)]
pub struct Version(pub i32);

pub(crate) fn header<'a>(headers: &'a HeaderMap, key: &str) -> Result<Option<&'a str>, ApiError> {
    let mut values = headers.get_all(key).iter();
    let first = values
        .next()
        .map(|v| v.to_str())
        .transpose()
        .map_err(|_| ApiError(Status::BAD_REQUEST, "INVALID_HEADER"))?;
    if values.next().is_some() {
        return Err(ApiError(Status::BAD_REQUEST, "DUPLICATE_HEADER"));
    }
    Ok(first)
}

fn version(value: &str) -> Result<i32, ApiError> {
    let raw = value
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(value);
    raw.parse::<i32>()
        .ok()
        .filter(|v| *v > 0)
        .ok_or(ApiError(Status::BAD_REQUEST, "INVALID_VERSION"))
}

pub async fn transaction<S: OrganizationStore + 'static>(
    State(store): State<Arc<S>>,
    Extension(principal): Extension<Principal>,
    Extension(id): Extension<Uuid>,
    mut req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let write = if matches!(
        *req.method(),
        Method::POST | Method::PATCH | Method::PUT | Method::DELETE
    ) {
        let key = header(req.headers(), "idempotency-key")?
            .filter(|k| !k.trim().is_empty() && k.len() <= 200)
            .ok_or(ApiError(Status::BAD_REQUEST, "IDEMPOTENCY_KEY_REQUIRED"))?
            .to_owned();
        let expected = header(req.headers(), "if-match")?
            .map(version)
            .transpose()?;
        if let Some(n) = expected {
            req.extensions_mut().insert(Version(n));
        } else if req.method() != Method::POST
            || [
                "/archive",
                "/suspend",
                "/resume",
                "/end",
                "/handover",
                "/approve",
                "/reject",
                "/withdraw",
                "/cancel",
                "/execute",
                "/dismiss",
                "/fulfill",
            ]
            .iter()
            .any(|suffix| req.uri().path().ends_with(suffix))
        {
            return Err(ApiError(Status::PRECONDITION_REQUIRED, "VERSION_REQUIRED"));
        }
        let (parts, body) = req.into_parts();
        let bytes = to_bytes(body, 2 * 1024 * 1024)
            .await
            .map_err(|_| ApiError(Status::PAYLOAD_TOO_LARGE, "BODY_TOO_LARGE"))?;
        let mut hash = Sha256::new();
        hash.update(expected.unwrap_or_default().to_be_bytes());
        hash.update(&bytes);
        req = Request::from_parts(parts, Body::from(bytes));
        Some(WriteRequest {
            key,
            method: req.method().to_string(),
            path: req.uri().to_string(),
            hash: hash.finalize().into(),
        })
    } else {
        None
    };
    let tx = store.begin().await.map_err(OrganizationError::from)?;
    let scope = match RequestStore::start(tx, principal, id, write.as_ref()).await? {
        Ok(scope) => Arc::new(scope),
        Err(saved) => {
            return Ok((
                Status::from_u16(saved.status as u16).unwrap_or(Status::INTERNAL_SERVER_ERROR),
                Json(saved.body),
            )
                .into_response())
        }
    };
    req.extensions_mut().insert(scope.clone());
    let res = next.run(req).await;
    if !res.status().is_success() {
        return Ok(res);
    }
    if let Some(write) = write {
        let (mut parts, body) = res.into_parts();
        let bytes = to_bytes(body, usize::MAX)
            .await
            .map_err(|_| ApiError(Status::INTERNAL_SERVER_ERROR, "INVALID_RESPONSE"))?;
        let mut saved = SavedResponse {
            status: parts.status.as_u16().into(),
            body: serde_json::from_slice(&bytes)
                .map_err(|_| ApiError(Status::INTERNAL_SERVER_ERROR, "INVALID_RESPONSE"))?,
        };
        // A successful issuance can be acknowledged again, but never replay its secret.
        if let Some(fields) = saved.body.as_object_mut() {
            if fields.remove("token").is_some() {
                parts.headers.insert(
                    axum::http::header::CACHE_CONTROL,
                    axum::http::HeaderValue::from_static("no-store"),
                );
                fields.insert("already_issued".into(), true.into());
            }
        }
        scope
            .commit(Some((&write.key, &saved)))
            .await
            .map_err(OrganizationError::from)?;
        Ok(Response::from_parts(parts, Body::from(bytes)))
    } else {
        scope.commit(None).await.map_err(OrganizationError::from)?;
        Ok(res)
    }
}

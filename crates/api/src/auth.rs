use ai_company_application::ports::{CredentialStore, Principal};
use axum::{
    extract::{Request, State},
    http::{header::AUTHORIZATION, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::sync::Arc;

pub(crate) fn bearer(request: &Request) -> Option<&str> {
    let mut headers = request.headers().get_all(AUTHORIZATION).iter();
    let (scheme, value) = headers.next()?.to_str().ok()?.split_once(' ')?;
    if headers.next().is_some()
        || !scheme.eq_ignore_ascii_case("bearer")
        || value.is_empty()
        || value.contains(char::is_whitespace)
    {
        return None;
    }
    Some(value)
}

pub async fn authenticate<S: CredentialStore>(
    State(store): State<Arc<S>>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(token) = bearer(&request) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let principal: Principal = match store.authenticate(token).await {
        Ok(Some(p)) => p,
        Ok(None) => return StatusCode::UNAUTHORIZED.into_response(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if !principal.owner {
        return StatusCode::FORBIDDEN.into_response();
    }
    request.extensions_mut().insert(principal);
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_missing_and_ambiguous_credentials() {
        let mut req = Request::new(axum::body::Body::empty());
        assert_eq!(bearer(&req), None);
        req.headers_mut()
            .insert(AUTHORIZATION, "Bearer example".parse().unwrap());
        assert_eq!(bearer(&req), Some("example"));
        req.headers_mut()
            .append(AUTHORIZATION, "Bearer other".parse().unwrap());
        assert_eq!(bearer(&req), None);
    }
}

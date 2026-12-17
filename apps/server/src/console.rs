//! 只提供静态管理页面。数据和写操作均走已有的 /v1 认证接口。
use axum::{http::header, response::Html, routing::get, Router};

const CSP: &str = "default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'";

pub fn routes() -> Router {
    Router::new()
        .route(
            "/",
            get(|| async {
                (
                    [
                        (header::CONTENT_SECURITY_POLICY, CSP),
                        (header::REFERRER_POLICY, "no-referrer"),
                    ],
                    Html(include_str!("../web/index.html")),
                )
            }),
        )
        .route(
            "/console.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../web/console.css"),
                )
            }),
        )
        .route(
            "/console.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/console.js"),
                )
            }),
        )
}

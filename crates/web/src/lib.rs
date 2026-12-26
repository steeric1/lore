//! Read-only, mobile-first web companion for `lore`.

pub mod format;
pub mod markdown;
pub mod query;
pub mod routes;
pub mod templates;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::extract::Request;
use axum::http::HeaderValue;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::get;

/// Content-Security-Policy applied to every `lore-web` response.
pub const CSP_HEADER_VALUE: &str = "default-src 'none'; style-src 'self' 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'";

struct AppStateInner {
    db_path: PathBuf,
    repos_dir: Option<PathBuf>,
}

/// Shared, cheaply cloneable state passed to all `lore-web` route handlers.
#[derive(Clone)]
pub struct AppState {
    inner: Arc<AppStateInner>,
}

impl AppState {
    pub fn new(db_path: PathBuf, repos_dir: Option<PathBuf>) -> Self {
        Self {
            inner: Arc::new(AppStateInner { db_path, repos_dir }),
        }
    }

    pub fn db_path(&self) -> &Path {
        &self.inner.db_path
    }

    pub fn repos_dir(&self) -> Option<&Path> {
        self.inner.repos_dir.as_deref()
    }
}

async fn security_headers(req: Request, next: Next) -> Response {
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static(CSP_HEADER_VALUE),
    );
    response
}

/// Builds the strictly read-only (`GET`/`HEAD` only) Axum router for `lore-web`.
pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(routes::list_items))
        .route("/items/{id}", get(routes::get_item))
        .route("/style.css", get(routes::style_css))
        .route("/healthz", get(routes::healthz))
        .fallback(routes::not_found)
        .with_state(state)
        .layer(middleware::from_fn(security_headers))
}

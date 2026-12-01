//! HTTP layer: GitLab's REST API v4 and labrat's test endpoints.

pub mod cache;
pub mod ctx;
pub mod demo;
pub mod entities;
pub mod files;
pub mod find;
pub mod git_http;
pub mod hooks;
pub mod graphql;
pub mod jobs;
pub mod markdown;
pub mod oauth_web;
pub mod pagination;
pub mod params;
pub mod request_log;
pub mod routes;
pub mod web;

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use labrat_core::App;
use labrat_core::model::User;
use labrat_core::services::{tokens, users};
use serde_json::json;
use std::sync::Arc;

/// Creates the root user (and its fixed token, if configured) on an empty database.
pub fn bootstrap(app: &App) -> labrat_core::Result<()> {
    labrat_core::init();
    app.db.tx(|c| {
        let root = users::ensure_root(c, &app.config.root_password)?;
        if let Some(value) = &app.config.root_token
            && tokens::find_by_value(c, value)?.is_none() {
                tokens::create(
                    c,
                    &root,
                    tokens::NewToken {
                        name: "labrat-root",
                        description: None,
                        scopes: &[
                            "api".to_string(),
                            "sudo".to_string(),
                            "admin_mode".to_string(),
                        ],
                        expires_at: None,
                        impersonation: false,
                        value: Some(value),
                    },
                )?;
            }
        let _: Option<User> = None;
        Ok(())
    })
}

async fn api_not_found() -> impl IntoResponse {
    ctx::json_response(StatusCode::NOT_FOUND, &json!({"error": "404 Not Found"}))
}

/// Everything outside `/api/v4`: git over HTTP, then the web UI.
async fn fallback(
    axum::extract::State(app): axum::extract::State<Arc<App>>,
    req: axum::extract::Request,
) -> axum::response::Response {
    let (parts, body) = req.into_parts();
    let path = parts.uri.path().to_string();
    let query = parts.uri.query().unwrap_or("").to_string();
    let bytes = axum::body::to_bytes(body, 1 << 30)
        .await
        .unwrap_or_default();
    if git_http::split_git_path(&path).is_some() {
        return git_http::handle(app, parts.method, &path, &query, parts.headers, bytes).await;
    }
    if let Some(r) = oauth_web::handle(app.clone(), parts.method.clone(), &path, &query, parts.headers.clone(), &bytes).await {
        return r;
    }
    web::handle(app, parts.method, &path, &query, parts.headers, &bytes).await
}

pub fn router(app: Arc<App>) -> Router {
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::spawn(jobs::scheduled_merges(Arc::downgrade(&app)));
    }
    routes(app.clone()).layer(axum::middleware::from_fn_with_state(app, request_log::record))
}

/// Every route, without the request log; [`demo`] calls these in-process.
pub(crate) fn routes(app: Arc<App>) -> Router {
    let api = Router::new()
        .merge(routes::meta::routes())
        .merge(routes::users::routes())
        .merge(routes::access_tokens::routes())
        .merge(routes::applications::routes())
        .merge(routes::namespaces::routes())
        .merge(routes::repo_extras::routes())
        .merge(routes::groups::routes())
        .merge(routes::projects::routes())
        .merge(routes::project_extras::routes())
        .merge(routes::members::routes())
        .merge(routes::repository::routes())
        .merge(routes::archive::routes())
        .merge(routes::repo_health::routes())
        .merge(routes::changelog::routes())
        .merge(routes::merge_requests::routes())
        .merge(routes::todos::routes())
        .merge(routes::notes::routes())
        .merge(routes::hooks::routes())
        .merge(routes::labels::routes())
        .merge(routes::milestones::routes())
        .merge(routes::commit_notes::routes())
        .merge(routes::pipelines::routes())
        .merge(routes::jobs::routes())
        .merge(routes::events::routes())
        .merge(routes::context_commits::routes())
        .merge(routes::search::routes())
        .merge(routes::uploads::routes())
        .merge(routes::templates::routes());
    // EE-only routes; on CE they are unknown routes.
    let api = if app.config.is_ee() { api.merge(routes::approvals::routes()).merge(routes::merge_trains::routes()).merge(routes::mr_blocks::routes()) } else { api };
    let api = api
        .fallback(api_not_found)
        // GitLab's catch-all API route answers a method mismatch with 404, not 405.
        .method_not_allowed_fallback(api_not_found);
    Router::new()
        .nest("/api/v4", api)
        .merge(routes::labrat::routes())
        .merge(routes::labrat::oauth_routes())
        .merge(graphql::routes())
        .fallback(fallback)
        .layer(axum::middleware::from_fn_with_state(app.clone(), kick_jobs))
        .layer(axum::middleware::from_fn(path_traversal_check))
        .layer(axum::middleware::from_fn(malformed_strings_check))
        .with_state(app)
}

/// `Gitlab::Middleware::HandleMalformedStrings`: a NUL byte or invalid UTF-8 in the path, the
/// referer, the credentials or a parameter (three levels deep) is a plain 400.
async fn malformed_strings_check(req: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    fn malformed(bytes: &[u8]) -> bool {
        bytes.contains(&0) || std::str::from_utf8(bytes).is_err()
    }
    fn unescape(s: &[u8]) -> Vec<u8> {
        let plus: Vec<u8> = s.iter().map(|&b| if b == b'+' { b' ' } else { b }).collect();
        percent_encoding::percent_decode(&plus).collect()
    }
    fn value_malformed(v: &serde_json::Value, depth: usize) -> bool {
        if depth > 2 {
            return false;
        }
        match v {
            serde_json::Value::String(s) => s.contains('\0'),
            serde_json::Value::Object(m) => m.values().any(|v| value_malformed(v, depth + 1)),
            serde_json::Value::Array(a) => a.iter().any(|v| value_malformed(v, depth + 1)),
            _ => false,
        }
    }
    let bad = || (StatusCode::BAD_REQUEST, [(axum::http::header::CONTENT_TYPE, "text/plain")], "Bad Request").into_response();
    let (parts, body) = req.into_parts();
    if malformed(&unescape(parts.uri.path().as_bytes())) {
        return bad();
    }
    if let Some(r) = parts.headers.get(axum::http::header::REFERER)
        && malformed(&unescape(r.as_bytes()))
    {
        return bad();
    }
    if let Some(a) = parts.headers.get(axum::http::header::AUTHORIZATION) {
        let a = a.as_bytes();
        let creds = match a.strip_prefix(b"Basic ") {
            Some(b64) => {
                use base64::Engine;
                base64::engine::general_purpose::STANDARD.decode(b64).unwrap_or_default()
            }
            None => a.to_vec(),
        };
        if malformed(&creds) {
            return bad();
        }
    }
    // Query and form parameters (values only), and JSON bodies.
    let pairs_malformed = |q: &[u8]| q.split(|&b| b == b'&').any(|pair| {
        let v = pair.splitn(2, |&b| b == b'=').nth(1).unwrap_or(b"");
        malformed(&unescape(v))
    });
    if pairs_malformed(parts.uri.query().unwrap_or("").as_bytes()) {
        return bad();
    }
    let ctype = parts.headers.get(axum::http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let form = ctype.starts_with("application/x-www-form-urlencoded");
    let json = ctype.starts_with("application/json");
    let body = if form || json {
        let Ok(bytes) = axum::body::to_bytes(body, 250 * 1024 * 1024).await else { return bad() };
        if form && pairs_malformed(&bytes) {
            return bad();
        }
        if json && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && let serde_json::Value::Object(m) = &v
            && m.values().any(|v| value_malformed(v, 0))
        {
            return bad();
        }
        axum::body::Body::from(bytes)
    } else {
        body
    };
    next.run(axum::extract::Request::from_parts(parts, body)).await
}

/// `Gitlab::Middleware::PathTraversalCheck`: a request whose decoded path and query (less a
/// few free-text parameters) contain `/../` and the like is refused before anything else.
async fn path_traversal_check(req: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    const EXCLUDED: &[&str] = &["search", "search_title", "search_query", "term", "name", "filter", "filter_projects", "note", "body", "commit_message", "content", "description"];
    let uri = req.uri();
    let unescape = |s: &str| percent_encoding::percent_decode_str(&s.replace('+', " ")).decode_utf8_lossy().into_owned();
    let mut full = unescape(uri.path());
    if let Some(q) = uri.query() {
        let kept: Vec<String> = q
            .split('&')
            .filter(|pair| !pair.is_empty())
            .filter(|pair| {
                let key = unescape(pair.split('=').next().unwrap_or(""));
                let top = key.split('[').next().unwrap_or("");
                !EXCLUDED.contains(&top)
            })
            .map(unescape)
            .collect();
        if !kept.is_empty() {
            full.push('?');
            full.push_str(&kept.join("&"));
        }
    }
    static RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\A\.{1,2}\z|\A\.\.[/\\]|[/\\]\.\.\z|[/\\]\.\.[/\\]").unwrap());
    if RE.is_match(&full) {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            [(axum::http::header::CONTENT_TYPE, "text/plain")],
            "Potential path traversal attempt detected. Feedback issue: https://gitlab.com/gitlab-org/gitlab/-/issues/520714.",
        )
            .into_response();
    }
    next.run(req).await
}

/// Wakes the job worker after every write request, so queued work (webhooks, MR jobs) runs.
async fn kick_jobs(
    axum::extract::State(app): axum::extract::State<Arc<App>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let write = req.method() != axum::http::Method::GET && req.method() != axum::http::Method::HEAD;
    let resp = next.run(req).await;
    if write {
        jobs::kick(&app);
    }
    resp
}

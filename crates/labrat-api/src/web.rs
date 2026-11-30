//! The web UI: a single-page app (built from `web/` and embedded in the binary) that talks to
//! labrat only through the GitLab-compatible APIs, plus the few non-API pieces it needs.
//!
//! - `POST /users/sign_in` and `POST /users/sign_out` manage a cookie session, as GitLab's web
//!   sign-in does. The API accepts that session (see `ctx::Req::authenticate`) like GitLab's
//!   frontend does, with a CSRF token on every write.
//! - `/-/project/<id>/uploads/...` serves files attached to descriptions and comments.
//! - `/assets/spa/...` serves the app's static files; every other path serves `index.html`, so
//!   GitLab's URL paths (and `web_url`s from the API) open the right page.

use crate::params::parse_query;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use labrat_core::App;
use labrat_core::model::{Project, User};
use labrat_core::services::users;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

/// The session cookie (HttpOnly).
pub const SESSION_COOKIE: &str = "_labrat_session";
/// The CSRF token cookie. The app reads it and sends it back as `X-CSRF-Token` on writes.
pub const CSRF_COOKIE: &str = "_labrat_csrf";

mod assets {
    include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));
}

struct Session {
    app: usize,
    user_id: i64,
    csrf: String,
    /// A flash notice for the next page, as Rails' `flash[:notice]`.
    flash: Option<String>,
}

/// Where the sign-in page returns to (GitLab keeps `user_return_to` in the session).
pub const RETURN_COOKIE: &str = "_labrat_return_to";

/// A signed-in browser session: its id, user and CSRF token.
pub struct WebSession {
    pub id: String,
    pub user: User,
    pub csrf: String,
}

/// The request's session, whatever the method (form posts check the CSRF token themselves).
pub fn session(app: &Arc<App>, headers: &HeaderMap) -> Option<WebSession> {
    let sid = cookie(headers, SESSION_COOKIE)?;
    let (user_id, csrf) = {
        let sessions = SESSIONS.lock();
        let s = sessions.get(sid)?;
        if s.app != app_key(app) {
            return None;
        }
        (s.user_id, s.csrf.clone())
    };
    let user = app.db.read(|c| User::find(c, user_id)).ok().flatten();
    // Devise signs out a user who can no longer sign in (blocked, deactivated); the session
    // itself, and its CSRF token, stay.
    let Some(user) = user.filter(|u| u.state == "active") else {
        sign_out_session(sid);
        return None;
    };
    Some(WebSession { id: sid.to_string(), user, csrf })
}

pub fn set_flash(sid: &str, msg: &str) {
    if let Some(s) = SESSIONS.lock().get_mut(sid) {
        s.flash = Some(msg.to_string());
    }
}

pub fn take_flash(sid: &str) -> Option<String> {
    SESSIONS.lock().get_mut(sid).and_then(|s| s.flash.take())
}

/// Signed-in sessions by cookie value. Sessions do not survive a restart.
static SESSIONS: LazyLock<Mutex<HashMap<String, Session>>> = LazyLock::new(Default::default);

fn app_key(app: &Arc<App>) -> usize {
    Arc::as_ptr(app) as usize
}

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .map(str::trim)
        .find_map(|c| c.strip_prefix(name)?.strip_prefix('='))
}

/// Whether the request carries a session cookie (used to keep the app's own calls out of the
/// request log).
pub fn has_session_cookie(headers: &HeaderMap) -> bool {
    cookie(headers, SESSION_COOKIE).is_some()
}

/// The active user of the request's session. Writes must also carry the session's CSRF token
/// in `X-CSRF-Token`; like GitLab, a write without it is treated as anonymous.
pub fn session_user(app: &Arc<App>, method: &Method, headers: &HeaderMap) -> Option<User> {
    let sid = cookie(headers, SESSION_COOKIE)?;
    let user_id = {
        let sessions = SESSIONS.lock();
        let s = sessions.get(sid)?;
        if s.app != app_key(app) {
            return None;
        }
        if !matches!(*method, Method::GET | Method::HEAD) {
            let sent = headers.get("x-csrf-token").and_then(|v| v.to_str().ok());
            if sent != Some(s.csrf.as_str()) {
                return None;
            }
        }
        s.user_id
    };
    let user = app.db.read(|c| User::find(c, user_id)).ok().flatten();
    // Devise signs out a user who can no longer sign in (blocked, deactivated).
    if !user.as_ref().is_some_and(|u| u.state == "active") {
        sign_out_session(sid);
        return None;
    }
    user
}

/// Signs a session's user out, keeping the session (and its CSRF token).
fn sign_out_session(sid: &str) {
    if let Some(s) = SESSIONS.lock().get_mut(sid) {
        s.user_id = 0;
    }
}

/// The CSRF token of the request's session, signed in or not.
pub fn session_csrf(app: &Arc<App>, headers: &HeaderMap) -> Option<String> {
    let sid = cookie(headers, SESSION_COOKIE)?;
    let sessions = SESSIONS.lock();
    let s = sessions.get(sid)?;
    (s.app == app_key(app)).then(|| s.csrf.clone())
}

fn redirect(to: &str) -> Response {
    (StatusCode::FOUND, [(header::LOCATION, to.to_string())]).into_response()
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, [(header::CONTENT_TYPE, "text/plain; charset=utf-8")], "404 Not Found").into_response()
}

/// Only same-site relative paths, so the sign-in form can't redirect elsewhere.
fn safe_redirect(to: &str) -> &str {
    if to.starts_with('/') && !to.starts_with("//") && !to.starts_with("/\\") { to } else { "/" }
}

/// A form field; `user[login]` style names arrive nested (`{"user": {"login": …}}`).
fn form_str(form: &Map<String, Value>, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|k| match k.split_once('[') {
            Some((head, rest)) => form.get(head)?.get(rest.trim_end_matches(']'))?.as_str(),
            None => form.get(*k)?.as_str(),
        })
        .unwrap_or_default()
        .to_string()
}

fn sign_in(app: &Arc<App>, form: &Map<String, Value>, return_to: Option<&str>) -> Response {
    let login = form_str(form, &["user[login]", "login"]);
    let password = form_str(form, &["user[password]", "password"]);
    let back = form_str(form, &["redirect"]);
    let user = app.db.read(|c| {
        let u = match User::find_by_username(c, &login)? {
            Some(u) => Some(u),
            None => {
                let id: Option<i64> = c
                    .query_row("SELECT id FROM users WHERE lower(email) = lower(?1)", [&login], |r| r.get(0))
                    .ok();
                id.map(|i| User::find(c, i)).transpose()?.flatten()
            }
        };
        Ok::<_, labrat_core::Error>(u)
    });
    match user {
        Ok(Some(u)) if u.state == "active" && users::check_password(&u, &password) => {
            let sid = hex::encode(rand::random::<[u8; 20]>());
            let csrf = hex::encode(rand::random::<[u8; 20]>());
            SESSIONS
                .lock()
                .insert(sid.clone(), Session { app: app_key(app), user_id: u.id, csrf: csrf.clone(), flash: None });
            let _ = app.db.tx(|c| users::track_sign_in(c, &u));
            let back = if back.is_empty() {
                return_to.map(|r| percent_encoding::percent_decode_str(r).decode_utf8_lossy().into_owned()).unwrap_or_default()
            } else {
                back
            };
            let mut r = redirect(safe_redirect(&back));
            let h = r.headers_mut();
            h.append(
                header::SET_COOKIE,
                HeaderValue::from_str(&format!("{SESSION_COOKIE}={sid}; Path=/; HttpOnly; SameSite=Lax")).unwrap(),
            );
            h.append(
                header::SET_COOKIE,
                HeaderValue::from_str(&format!("{CSRF_COOKIE}={csrf}; Path=/; SameSite=Strict")).unwrap(),
            );
            h.append(header::SET_COOKIE, HeaderValue::from_str(&format!("{RETURN_COOKIE}=; Path=/; Max-Age=0")).unwrap());
            r
        }
        _ => {
            let mut to = "/users/sign_in?error=invalid".to_string();
            if !back.is_empty() {
                to.push_str("&redirect=");
                to.push_str(&percent_encoding::utf8_percent_encode(&back, percent_encoding::NON_ALPHANUMERIC).to_string());
            }
            redirect(&to)
        }
    }
}

fn sign_out(headers: &HeaderMap, form: &Map<String, Value>) -> Response {
    if let Some(sid) = cookie(headers, SESSION_COOKIE) {
        let mut sessions = SESSIONS.lock();
        // Only a form carrying the session's CSRF token may end it.
        let token = form_str(form, &["authenticity_token"]);
        if sessions.get(sid).is_some_and(|s| s.csrf == token) {
            sessions.remove(sid);
        }
    }
    let mut r = redirect("/users/sign_in");
    let h = r.headers_mut();
    for name in [SESSION_COOKIE, CSRF_COOKIE] {
        h.append(
            header::SET_COOKIE,
            HeaderValue::from_str(&format!("{name}=; Path=/; Max-Age=0")).unwrap(),
        );
    }
    r
}

/// Entry point from the router's fallback for every path that isn't the API or git.
pub async fn handle(app: Arc<App>, method: Method, path: &str, _query: &str, headers: HeaderMap, body: &[u8]) -> Response {
    if method == Method::POST {
        let mut form = Map::new();
        parse_query(&String::from_utf8_lossy(body), &mut form);
        return match path {
            "/users/sign_in" => sign_in(&app, &form, cookie(&headers, RETURN_COOKIE)),
            "/users/sign_out" => sign_out(&headers, &form),
            _ => not_found(),
        };
    }
    if method != Method::GET && method != Method::HEAD {
        return not_found();
    }
    let user = session_user(&app, &method, &headers);
    if let Some(resp) = upload_file(&app, user.as_ref(), &method, path) {
        return resp;
    }
    if let Some(resp) = raw_file(&app, user.as_ref(), path, _query) {
        return resp;
    }
    if let Some(rel) = path.strip_prefix("/assets/spa/") {
        return match asset(&format!("assets/spa/{rel}")) {
            Some((data, ctype)) => (
                [
                    (header::CONTENT_TYPE, ctype),
                    // File names carry a content hash.
                    (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
                ],
                data,
            )
                .into_response(),
            None => not_found(),
        };
    }
    if let Some((data, ctype)) = asset(path.trim_start_matches('/')).filter(|_| path != "/" && !path.ends_with(".html")) {
        // Top-level files from `web/public` (the favicon).
        return ([(header::CONTENT_TYPE, ctype)], data).into_response();
    }
    match asset("index.html") {
        Some((data, _)) => (
            [(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-cache")],
            data,
        )
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "The web UI was not built into this binary. Install pnpm (and Node.js 20.19+), then rebuild labrat.\n",
        )
            .into_response(),
    }
}

fn asset(rel: &str) -> Option<(&'static [u8], &'static str)> {
    let data = assets::ASSETS.iter().find(|(p, _)| *p == rel)?.1;
    let ext = rel.rsplit_once('.').map(|(_, e)| e).unwrap_or_default();
    let ctype = match ext {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "json" => "application/json",
        _ => "application/octet-stream",
    };
    Some((data, ctype))
}

/// Markdown uploads, as `Banzai::UploadsController` serves them:
/// `/-/project/<id>/uploads/<secret>/<name>`, for anyone who can read the project (session
/// cookie only; tokens don't count on web routes).
///
/// GitLab no longer serves uploads made since it switched to id-based links (all of labrat's) at
/// `/<project path>/uploads/...` or `/uploads/...`. Those answer 404, or send an anonymous user
/// to sign in where GitLab does.
fn upload_file(app: &Arc<App>, user: Option<&User>, method: &Method, path: &str) -> Option<Response> {
    if let Some(rest) = path.strip_prefix("/uploads/-/system/project/avatar/") {
        return Some(project_avatar(app, user, method, rest));
    }
    if let Some(rest) = path.strip_prefix("/-/project/")
        && rest.contains("/uploads/")
    {
        return Some(project_upload(app, user, method, rest));
    }
    // Group uploads (labrat has none).
    if let Some(rest) = path.strip_prefix("/-/group/")
        && rest.split('/').nth(1) == Some("uploads")
    {
        return Some(upload_not_found(rest.rsplit('/').next().unwrap_or_default()));
    }
    let (head, tail) = match path.strip_prefix("/uploads/") {
        Some(t) => ("", t),
        None => path.trim_start_matches('/').split_once("/uploads/")?,
    };
    let (secret, name) = tail.split_once('/')?;
    if secret.len() != 32 || !secret.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    if user.is_some() {
        // No route matches the bare path; the project path's controller refuses new uploads.
        return Some(if head.is_empty() { html_not_found("no-cache") } else { upload_not_found(name) });
    }
    // Anonymous: the bare path, and a project GitLab doesn't show anonymously, ask to sign in.
    let public = head.is_empty()
        || app
            .db
            .read(|c| match Project::find_by_full_path(c, head)? {
                Some(p) => labrat_core::perms::ProjectPerms::load(c, None, &p).map(|perms| perms.read_project()),
                None => Ok(true),
            })
            .unwrap_or(true);
    Some(if head.is_empty() || !public { sign_in_redirect(app) } else { upload_not_found(name) })
}

/// Repository files as browsers load them (`Projects::RawController#show`):
/// `/<project>/-/raw/<ref>/<path>`, for anyone who can read the project's code with a
/// session (tokens don't count, as on other web routes). Images and videos in Markdown that
/// point at repository files load from here.
fn raw_file(app: &Arc<App>, user: Option<&User>, path: &str, query: &str) -> Option<Response> {
    let (project_path, rest) = path.trim_start_matches('/').split_once("/-/raw/")?;
    let rest = percent_encoding::percent_decode_str(rest).decode_utf8_lossy().into_owned();
    let inline = !url::form_urlencoded::parse(query.as_bytes()).any(|(k, v)| k == "inline" && v == "false");
    enum Found {
        File(String, Vec<u8>, bool, bool),
        Missing,
        Hidden,
    }
    let found = app.db.read(|c| {
        let Some(p) = Project::find_by_full_path(c, project_path)? else { return Ok::<_, labrat_core::Error>(Found::Hidden) };
        let perms = labrat_core::perms::ProjectPerms::load(c, user, &p)?;
        if !perms.read_code(&p) {
            return Ok(Found::Hidden);
        }
        let r = labrat_core::repo::repo(c, &p);
        // `ExtractsRef#extract_ref`: the first segment if it names a ref, else the longest
        // ref the path starts with, else the first segment.
        let id = if rest.ends_with('/') { rest.clone() } else { format!("{rest}/") };
        let (first, after) = id.split_once('/').unwrap_or((&id, ""));
        let names: Vec<String> = r.branches()?.into_iter().chain(r.tags()?).map(|(n, _)| n.rsplit_once("refs/heads/").map(|(_, b)| b.to_string()).or_else(|| n.strip_prefix("refs/tags/").map(str::to_string)).unwrap_or(n)).collect();
        let (rf, file) = if names.iter().any(|n| n == first) {
            (first.to_string(), after.to_string())
        } else if let Some(best) = names.iter().filter(|n| id.starts_with(&format!("{n}/"))).max_by_key(|n| n.len()) {
            (best.clone(), id[best.len() + 1..].to_string())
        } else {
            (first.to_string(), after.to_string())
        };
        let file = file.trim_end_matches('/').to_string();
        let Some(oid) = r.resolve(&rf)? else { return Ok(Found::Missing) };
        let commit = r.commit(&oid)?;
        let Some(entry) = r.entry_at(&commit.tree, &file)?.filter(|e| !e.is_tree() && !file.is_empty()) else { return Ok(Found::Missing) };
        let data = r.blob(&entry.oid)?;
        let name = file.rsplit('/').next().unwrap_or(&file).to_string();
        Ok(Found::File(name, data, rf == oid.hex(), p.visibility_level == labrat_core::model::visibility::PUBLIC))
    });
    Some(match found {
        Ok(Found::File(name, data, immutable, public)) => {
            let (ctype, disposition) = crate::files::raw_served_as(&name, &data, inline);
            // `SendsBlob#cached_blob?`: a minute, or an hour by commit sha.
            let cache = format!(
                "max-age={}, {}, must-revalidate, stale-while-revalidate=60, stale-if-error=300, s-maxage=60",
                if immutable { 3600 } else { 60 },
                if public { "public" } else { "private" }
            );
            (
                [
                    (header::CONTENT_TYPE, ctype.to_string()),
                    (header::CONTENT_DISPOSITION, disposition),
                    (header::CACHE_CONTROL, cache),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
                ],
                data,
            )
                .into_response()
        }
        Ok(Found::Hidden) if user.is_none() => sign_in_redirect(app),
        _ => html_not_found("no-cache"),
    })
}

/// GitLab's redirect of an anonymous user to the sign-in page.
fn sign_in_redirect(app: &Arc<App>) -> Response {
    let to = app.config.url("/users/sign_in");
    (
        StatusCode::FOUND,
        [
            (header::LOCATION, to.clone()),
            (header::CONTENT_TYPE, "text/html; charset=utf-8".into()),
            (header::CACHE_CONTROL, "no-cache".into()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
        ],
        format!("<html><body>You are being <a href=\"{to}\">redirected</a>.</body></html>"),
    )
        .into_response()
}

/// GitLab's 404 for a missing upload named `name` (its extension picks the format).
fn upload_not_found(name: &str) -> Response {
    if name.rsplit_once('.').is_some_and(|(_, e)| e == "json") {
        return (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "application/json"), (header::CACHE_CONTROL, "no-cache"), (header::X_CONTENT_TYPE_OPTIONS, "nosniff")],
            "",
        )
            .into_response();
    }
    html_not_found(crate::files::not_found_cache_control(name))
}

/// GitLab's HTML 404 page, reduced.
/// A project's avatar at `/uploads/-/system/project/avatar/<id>/<name>` (`UploadsController`).
fn project_avatar(app: &Arc<App>, user: Option<&User>, method: &Method, rest: &str) -> Response {
    let Some((id, name)) = rest.split_once('/') else { return html_not_found("no-cache, no-store, max-age=0, must-revalidate") };
    let name = percent_encoding::percent_decode_str(name).decode_utf8_lossy().into_owned();
    let id: i64 = id.parse().unwrap_or(-1);
    let found = app.db.read(|c| {
        let Some(p) = Project::find(c, id)? else { return Ok::<_, labrat_core::Error>(Err(false)) };
        if !labrat_core::perms::ProjectPerms::load(c, user, &p)?.read_project() {
            return Ok(Err(user.is_none()));
        }
        Ok(match labrat_core::services::project_social::avatar(c, p.id)? {
            Some((n, data)) if n == name => Ok(data),
            _ => Err(false),
        })
    });
    match found {
        Ok(Ok(data)) => {
            let ctype = crate::files::rails_content_type(&name);
            let body = if *method == Method::HEAD { vec![] } else { data };
            Response::builder()
                .status(200)
                .header(header::CONTENT_TYPE, ctype)
                .header(header::CONTENT_DISPOSITION, crate::files::content_disposition("inline", &name))
                .header(header::CACHE_CONTROL, "max-age=300, private, must-revalidate")
                .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
                .body(axum::body::Body::from(body))
                .unwrap()
        }
        // An anonymous visitor of a project they can't see is asked to sign in.
        Ok(Err(true)) => (
            StatusCode::UNAUTHORIZED,
            [(header::CONTENT_TYPE, format!("{}; charset=utf-8", crate::files::rails_content_type(&name))), (header::CACHE_CONTROL, "no-cache".to_string())],
            "Sign in or sign up before continuing. Don't have an account yet? Register now to get started.",
        )
            .into_response(),
        _ => html_not_found("no-cache, no-store, max-age=0, must-revalidate"),
    }
}

fn html_not_found(cache_control: &'static str) -> Response {
    (
        StatusCode::NOT_FOUND,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, cache_control),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        "<!DOCTYPE html>\n<html><head><title>Not Found</title></head><body><h1>404</h1><p>Page not found</p></body></html>\n",
    )
        .into_response()
}

/// `<id>/uploads/<secret>/<name>` under `/-/project/`.
fn project_upload(app: &Arc<App>, user: Option<&User>, method: &Method, rest: &str) -> Response {
    let mut parts = rest.splitn(4, '/');
    // Rails' route: a numeric id, `uploads`, the secret and a name without `/`.
    let (Some(id), Some("uploads"), Some(secret), Some(raw_name)) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return html_not_found("no-cache");
    };
    // A trailing slash is ignored, as Rails does.
    let raw_name = raw_name.strip_suffix('/').unwrap_or(raw_name);
    if raw_name.is_empty() || raw_name.contains('/') || id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return html_not_found("no-cache");
    }
    let Ok(name) = percent_encoding::percent_decode_str(raw_name).decode_utf8() else { return html_not_found("no-cache") };
    // `.` and `..` are resolved away before the request reaches Rails.
    if name == "." || name == ".." {
        return html_not_found("no-cache");
    }
    if name.contains('\0') {
        return (StatusCode::BAD_REQUEST, [(header::CONTENT_TYPE, "text/html")], "").into_response();
    }
    if crate::files::path_traversal(&name) {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/plain")],
            "Potential path traversal attempt detected. Feedback issue: https://gitlab.com/gitlab-org/gitlab/-/issues/520714.",
        )
            .into_response();
    }
    let id: i64 = id.parse().unwrap_or(-1);
    let found = app.db.read(|c| {
        let Some(p) = Project::find(c, id)? else { return Ok::<_, labrat_core::Error>(None) };
        if !labrat_core::perms::ProjectPerms::load(c, user, &p)?.read_project() {
            return Ok(None);
        }
        Ok(c.query_row(
            "SELECT filename, data FROM uploads WHERE project_id = ?1 AND secret = ?2 AND filename = ?3",
            rusqlite::params![p.id, secret, name.as_ref()],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)),
        )
        .ok())
    });
    let Ok(Some((filename, data))) = found else { return upload_not_found(&name) };
    let (ctype, disposition) = if *method == Method::HEAD {
        (crate::files::rails_content_type(&filename), crate::files::content_disposition(crate::files::rails_disposition(&filename), &filename))
    } else {
        crate::files::served_as(&filename, &data)
    };
    (
        [
            (header::CONTENT_TYPE, ctype.to_string()),
            (header::CONTENT_DISPOSITION, disposition),
            (header::CACHE_CONTROL, "max-age=0, private, must-revalidate".to_string()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
        ],
        data,
    )
        .into_response()
}

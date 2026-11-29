//! The OAuth provider's web endpoints, as GitLab serves them through Doorkeeper
//! (`config/routes.rb`, `use_doorkeeper`, `use_doorkeeper_openid_connect`,
//! `use_doorkeeper_device_authorization_grant`):
//!
//! - `/oauth/authorize`: the consent page (`Oauth::AuthorizationsController`), approving and
//!   denying;
//! - `/oauth/token`, `/oauth/revoke`, `/oauth/introspect`, `/oauth/token/info`;
//! - the device flow: `/oauth/authorize_device`, `/oauth/device`, `/oauth/device/confirm`;
//! - OpenID Connect: `/oauth/userinfo`, `/oauth/discovery/keys` and the `.well-known`
//!   documents; dynamic client registration (`/oauth/register`);
//! - revoking an authorized application (`/oauth/authorized_applications/:id`).
//!
//! The pages are labrat's own, reduced to what a browser acts on (the forms and their fields,
//! messages and flash notices), with GitLab's wording.

use crate::params::parse_query;
use crate::web::{self, WebSession};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use labrat_core::App;
use labrat_core::model::User;
use labrat_core::services::oauth::{self, AccessToken, Application, DeviceGrant, Grant};
use labrat_core::services::{oidc, users};
use serde_json::{Map, Value, json};
use std::sync::Arc;

const INVALID_CLIENT: &str = "Client authentication failed due to unknown client, no client authentication included, or unsupported authentication method.";
const INVALID_GRANT: &str = "The provided authorization grant is invalid, expired, revoked, does not match the redirection URI used in the authorization request, or was issued to another client.";
const INVALID_SCOPE: &str = "The requested scope is invalid, unknown, or malformed.";
const INVALID_REDIRECT: &str = "The redirect URI included is not valid.";
const UNSUPPORTED_GRANT: &str = "The authorization grant type is not supported by the authorization server.";
const UNSUPPORTED_RESPONSE: &str = "The authorization server does not support this response type.";
const ACCESS_DENIED: &str = "The resource owner or authorization server denied the request.";
const SERVER_ERROR: &str = "The authorization server encountered an unexpected condition which prevented it from fulfilling the request.";
const INVALID_TOKEN: &str = "The access token is invalid";
const PKCE_METHODS: &str = "The code_challenge_method must be one of plain, S256.";

/// Parameters from the query and the body (a form or JSON).
struct Input {
    method: Method,
    headers: HeaderMap,
    params: Map<String, Value>,
}

impl Input {
    fn str(&self, k: &str) -> Option<String> {
        match self.params.get(k)? {
            Value::String(s) => Some(s.clone()),
            Value::Null => None,
            other => Some(other.to_string()),
        }
    }
    fn present(&self, k: &str) -> Option<String> {
        self.str(k).filter(|s| !s.trim().is_empty())
    }
}

/// labrat's clock (tests move it per database).
fn now(app: &App) -> i64 {
    app.db.read(|_| Ok::<_, labrat_core::Error>(labrat_core::time::now())).unwrap_or(0)
}

fn json_resp(status: u16, body: &Value) -> Response {
    let mut r = (StatusCode::from_u16(status).unwrap(), body.to_string()).into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"));
    r
}

fn with(mut r: Response, k: header::HeaderName, v: &str) -> Response {
    r.headers_mut().insert(k, HeaderValue::from_str(v).unwrap());
    r
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// A Doorkeeper token-endpoint error (`ErrorResponse#headers`): a `WWW-Authenticate` challenge
/// and `Cache-Control: no-store`.
fn oauth_error(status: u16, error: &str, description: &str) -> Response {
    let r = json_resp(status, &json!({"error": error, "error_description": description}));
    let r = with(r, header::WWW_AUTHENTICATE, &format!("Bearer realm=\"Doorkeeper\", error=\"{error}\", error_description=\"{description}\""));
    with(r, header::CACHE_CONTROL, "no-store")
}

fn invalid_token() -> Response {
    let r = json_resp(401, &json!({"error": "invalid_token", "error_description": INVALID_TOKEN, "state": "unauthorized"}));
    with(r, header::WWW_AUTHENTICATE, &format!("Bearer realm=\"Doorkeeper\", error=\"invalid_token\", error_description=\"{INVALID_TOKEN}\""))
}

/// Rails' `redirect_to`.
fn redirect(to: &str) -> Response {
    let r = (StatusCode::FOUND, format!("<html><body>You are being <a href=\"{}\">redirected</a>.</body></html>", esc(to))).into_response();
    let r = with(r, header::LOCATION, to);
    with(r, header::CONTENT_TYPE, "text/html; charset=utf-8")
}

/// To the sign-in page, coming back here afterwards.
fn sign_in_first(app: &App, back: &str) -> Response {
    let r = redirect(&app.config.url("/users/sign_in"));
    let mut r = r;
    let enc = percent_encoding::utf8_percent_encode(back, percent_encoding::NON_ALPHANUMERIC).to_string();
    r.headers_mut().append(header::SET_COOKIE, HeaderValue::from_str(&format!("{}={enc}; Path=/; HttpOnly; SameSite=Lax", web::RETURN_COOKIE)).unwrap());
    r
}

fn brand(app: &App) -> &'static str {
    if app.config.is_ee() { "GitLab Enterprise Edition" } else { "GitLab Community Edition" }
}

/// A page in GitLab's minimal layout.
fn page(app: &App, status: u16, title: &str, csrf: Option<&str>, flash: Option<&str>, body: &str) -> Response {
    let csrf = csrf.map(|t| format!("<meta name=\"csrf-token\" content=\"{}\">", esc(t))).unwrap_or_default();
    let flash = flash
        .map(|f| format!("<div class=\"flash-container\"><div class=\"gl-alert flash-notice gl-alert-info\" role=\"alert\"><div class=\"gl-alert-body\">{}</div></div></div>", esc(f)))
        .unwrap_or_default();
    let html = format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<title>{title} · {brand}</title>\n{csrf}\n<style>{STYLE}</style>\n</head>\n<body>\n<header class=\"top\"><a href=\"/\">labrat</a></header>\n{flash}\n<div class=\"container\">\n{body}\n</div>\n</body>\n</html>\n",
        title = esc(title),
        brand = brand(app),
    );
    let r = (StatusCode::from_u16(status).unwrap(), html).into_response();
    with(r, header::CONTENT_TYPE, "text/html; charset=utf-8")
}

const STYLE: &str = "body{font-family:-apple-system,'Segoe UI',Roboto,'Noto Sans',Ubuntu,sans-serif;margin:0;color:#333238;background:#fff}\
.top{background:#fbfafd;border-bottom:1px solid #ececef;padding:10px 16px;font-weight:600}.top a{color:#333238;text-decoration:none}\
.container{max-width:640px;margin:32px auto;padding:0 16px}h1{font-size:1.5rem;font-weight:600;margin:0 0 16px}\
.flash-container{max-width:640px;margin:16px auto 0;padding:0 16px}.gl-alert{background:#e9f3fc;border-radius:4px;padding:12px 16px}\
.scope{border-bottom:1px solid #ececef;padding:8px 0}.scope strong{display:block}.scope span{color:#626168;font-size:.875rem}\
.warn{color:#9e5400}.btn{display:inline-block;border-radius:4px;padding:8px 12px;border:1px solid #bfbfc3;background:#fff;font-size:.875rem;cursor:pointer;margin-right:8px}\
.btn-confirm{background:#1f75cb;border-color:#1068bf;color:#fff}form.inline{display:inline-block}pre{white-space:pre-wrap;background:#fbfafd;padding:12px;border-radius:4px}\
input[type=text]{padding:8px;border:1px solid #89888d;border-radius:4px;font-size:1rem;margin:8px 0;display:block}";

fn hidden(name: &str, value: &str) -> String {
    format!("<input type=\"hidden\" name=\"{name}\" id=\"{name}\" value=\"{}\" autocomplete=\"off\" />", esc(value))
}

/// Rails' 422 page (`public/422.html`): what a failed CSRF check or an unprocessable request
/// shows.
fn rejected() -> Response {
    let html = "<!DOCTYPE html>\n<html>\n<head>\n  <meta content=\"width=device-width, initial-scale=1\" name=\"viewport\">\n  <title>The change you requested was rejected (422)</title>\n</head>\n<body>\n  <h1>422</h1>\n  <h2>The change you requested was rejected.</h2>\n  <p>Make sure you have access to the thing you tried to change.</p>\n</body>\n</html>\n";
    let r = (StatusCode::UNPROCESSABLE_ENTITY, html).into_response();
    let r = with(r, header::CONTENT_TYPE, "text/html; charset=utf-8");
    let r = with(r, header::CACHE_CONTROL, "no-cache, no-store, max-age=0, must-revalidate");
    with(r, header::PRAGMA, "no-cache")
}

/// Rails' 500 page.
fn server_error_page() -> Response {
    let html = "<!DOCTYPE html>\n<html>\n<head>\n  <meta content=\"width=device-width, initial-scale=1\" name=\"viewport\">\n  <title>Something went wrong (500)</title>\n</head>\n<body>\n  <h1>500</h1>\n  <h2>Something went wrong on our end.</h2>\n</body>\n</html>\n";
    let r = (StatusCode::INTERNAL_SERVER_ERROR, html).into_response();
    with(r, header::CONTENT_TYPE, "text/html; charset=utf-8")
}

fn scope_title(s: &str) -> &'static str {
    match s {
        "api" => "Access the API on your behalf",
        "read_api" => "Read Api",
        "read_user" => "Read your personal information",
        "read_repository" => "Allows read-only access to the repository",
        "write_repository" => "Allows read-write access to the repository",
        "read_registry" => "Grants permission to read container registry images",
        "read_virtual_registry" => "Grants read-only access to container images through the dependency proxy.",
        "write_virtual_registry" => "Grants read, write, and delete access to container images through the dependency proxy.",
        "read_observability" => "Allows read-only access to GitLab Observability",
        "write_observability" => "Allows read-write access to GitLab Observability",
        "openid" => "Authenticate using OpenID Connect",
        "sudo" => "Perform API actions as any user in the system",
        "profile" => "Allows read-only access to the user's personal information using OpenID Connect",
        "email" => "Allows read-only access to the user's primary email address using OpenID Connect",
        "admin_mode" => "Admin Mode is a functionality designed to limit the access level of administrator's personal access tokens.",
        "create_runner" => "Grants create access to the runners",
        "manage_runner" => "Grants access to manage the runners",
        "mcp" => "Grants read-write access to MCP server",
        "mcp_orbit" => "Grants access to Orbit Knowledge Graph MCP server",
        "k8s_proxy" => "Grants permission to perform Kubernetes API calls using the agent for Kubernetes.",
        "ai_features" => "Access to API endpoints needed for GitLab Duo features",
        "read_service_ping" => "Grant access to download Service Ping payload via API when authenticated as an admin user",
        "self_rotate" => "Grants permission for token to rotate itself",
        _ => "",
    }
}

fn scope_desc(s: &str) -> &'static str {
    match s {
        "api" => "Grants complete read/write access to the API, including all groups and projects, the container registry, the dependency proxy, and the package registry.",
        "read_api" => "Grants read access to the API, including all groups and projects, the container registry, and the package registry.",
        "read_user" => "Grants read-only access to your profile through the /user API endpoint, which includes username, public email, and full name. Also grants access to read-only API endpoints under /users.",
        "read_repository" => "Grants read-only access to repositories on private projects using Git-over-HTTP or the Repository Files API.",
        "write_repository" => "Grants read-write access to repositories on private projects using Git-over-HTTP (not using the API).",
        "openid" => "Grants permission to authenticate with GitLab using OpenID Connect. Also gives read-only access to the user's profile and group memberships.",
        "sudo" => "Grants permission to perform API actions as any user in the system, when authenticated as an administrator user.",
        "profile" => "Grants read-only access to the user's profile data using OpenID Connect.",
        "email" => "Grants read-only access to the user's primary email address using OpenID Connect.",
        "admin_mode" => "Grants permission to perform API actions as an administrator, when Admin Mode is enabled.",
        "create_runner" => "Grants create access to the runners.",
        "manage_runner" => "Grants access to manage the runners.",
        "mcp" => "Grants read-write access to remote Model Context Protocol (MCP) server for tools execution.",
        "k8s_proxy" => "Grants permission to perform Kubernetes API calls using the agent for Kubernetes.",
        "self_rotate" => "Grants permission for token to rotate itself.",
        _ => "",
    }
}

fn read_input(method: &Method, query: &str, headers: &HeaderMap, body: &[u8]) -> Input {
    let mut params = Map::new();
    parse_query(query, &mut params);
    let ctype = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    if !body.is_empty() {
        if ctype.starts_with("application/json") {
            if let Ok(Value::Object(o)) = serde_json::from_slice::<Value>(body) {
                params.extend(o);
            }
        } else {
            parse_query(&String::from_utf8_lossy(body), &mut params);
        }
    }
    Input { method: method.clone(), headers: headers.clone(), params }
}

/// Entry point from the router's fallback; `None` for paths that aren't OAuth's.
pub async fn handle(app: Arc<App>, method: Method, path: &str, query: &str, headers: HeaderMap, body: &[u8]) -> Option<Response> {
    if !(path.starts_with("/oauth/") || path.starts_with("/.well-known/")) {
        return None;
    }
    let mut input = read_input(&method, query, &headers, body);
    // Rails' `_method` override in forms.
    if method == Method::POST
        && let Some(m) = input.str("_method")
    {
        input.method = Method::from_bytes(m.to_ascii_uppercase().as_bytes()).unwrap_or(Method::POST);
    }
    let m = input.method.clone();
    let r = match (m.as_str(), path) {
        ("GET", "/oauth/authorize") => authorize_page(&app, &input, query),
        ("POST", "/oauth/authorize") => authorize_decide(&app, &input, true),
        ("DELETE", "/oauth/authorize") => authorize_decide(&app, &input, false),
        ("POST", "/oauth/token") => token(&app, &input, body),
        ("GET", "/oauth/token") => sign_in_or_404(&app, &input, path),
        ("POST", "/oauth/revoke") => revoke(&app, &input),
        ("POST", "/oauth/introspect") => introspect(&app, &input),
        ("GET", "/oauth/token/info") => token_info(&app, &input),
        ("GET" | "POST", "/oauth/userinfo") => userinfo(&app, &input),
        ("GET", "/oauth/discovery/keys") => keys(&app),
        ("GET", "/.well-known/openid-configuration") => discovery(&app, false),
        ("GET", "/.well-known/oauth-authorization-server") => discovery(&app, true),
        ("GET", "/.well-known/oauth-protected-resource") => protected_resource(&app),
        ("GET", "/.well-known/webfinger") => webfinger(&app, &input),
        ("POST", "/oauth/authorize_device") => authorize_device(&app, &input),
        ("GET", "/oauth/device") => device_page(&app, &input),
        ("POST", "/oauth/device/confirm") => device_confirm(&app, &input),
        ("POST", "/oauth/device") => device_authorize(&app, &input),
        ("POST", "/oauth/register") => register(&app, body),
        ("DELETE", p) if p.starts_with("/oauth/authorized_applications/") => revoke_authorized(&app, &input, &p["/oauth/authorized_applications/".len()..]),
        _ => return None,
    };
    Some(r)
}

fn sign_in_or_404(app: &Arc<App>, input: &Input, path: &str) -> Response {
    match web::session(app, &input.headers) {
        Some(_) => (StatusCode::NOT_FOUND, "").into_response(),
        None => sign_in_first(app, path),
    }
}

// --- Client authentication --------------------------------------------------------------

/// `client_credentials_methods`: HTTP Basic first, then `client_id`/`client_secret`.
fn credentials(input: &Input) -> Option<(String, Option<String>)> {
    if let Some(v) = input.headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok())
        && let Some(enc) = v.strip_prefix("Basic ").or_else(|| v.strip_prefix("basic "))
        && let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(enc.trim())
    {
        let raw = String::from_utf8_lossy(&raw).into_owned();
        let (u, p) = raw.split_once(':').unwrap_or((&raw, ""));
        let dec = |s: &str| percent_encoding::percent_decode_str(&s.replace('+', " ")).decode_utf8_lossy().into_owned();
        return Some((dec(u), Some(dec(p))));
    }
    let id = input.present("client_id")?;
    Some((id, input.str("client_secret")))
}

/// `server.client`: the application the request authenticates as.
fn client(app: &App, input: &Input) -> Option<Application> {
    let (id, secret) = credentials(input)?;
    app.db.read(|c| Application::authenticate(c, &id, secret.as_deref())).ok().flatten()
}

// --- Authorization endpoint -------------------------------------------------------------

struct PreAuth {
    client: Application,
    redirect_uri: String,
    response_type: String,
    response_mode: Option<String>,
    state: String,
    scope: String,
    nonce: String,
    code_challenge: String,
    code_challenge_method: String,
}

/// `Doorkeeper::OAuth::PreAuthorization` validations, in order; the error and its message.
fn pre_authorize(app: &App, input: &Input) -> Result<PreAuth, (&'static str, String, Option<Application>)> {
    let Some(client_id) = input.present("client_id") else {
        return Err(("invalid_request", "Missing required parameter: client_id.".into(), None));
    };
    let Some(client) = app.db.read(|c| Application::by_uid(c, &client_id)).ok().flatten() else {
        return Err(("invalid_client", INVALID_CLIENT.into(), None));
    };
    let redirect_uri = input.str("redirect_uri").unwrap_or_default();
    if !oauth::redirect_uri_allowed(&redirect_uri, &client.redirect_uri) {
        return Err(("invalid_redirect_uri", INVALID_REDIRECT.into(), Some(client)));
    }
    let Some(response_type) = input.present("response_type") else {
        return Err(("invalid_request", "Missing required parameter: response_type.".into(), Some(client)));
    };
    if response_type != "code" {
        return Err(("unsupported_response_type", UNSUPPORTED_RESPONSE.into(), Some(client)));
    }
    let response_mode = input.present("response_mode");
    if let Some(m) = &response_mode
        && !["query", "fragment", "form_post"].contains(&m.as_str())
    {
        return Err(("unsupported_response_mode", "The authorization server does not support this response mode.".into(), Some(client)));
    }
    let scope = input.present("scope").unwrap_or_else(|| oauth::default_scopes_for(&client.scopes).join(" "));
    if !oauth::scopes_valid(&scope, &client.scopes) {
        return Err(("invalid_scope", INVALID_SCOPE.into(), Some(client)));
    }
    let code_challenge = input.str("code_challenge").unwrap_or_default();
    let code_challenge_method = input.str("code_challenge_method").unwrap_or_default();
    if !code_challenge.trim().is_empty() && !["plain", "S256"].contains(&code_challenge_method.as_str()) {
        return Err(("invalid_code_challenge_method", PKCE_METHODS.into(), Some(client)));
    }
    Ok(PreAuth {
        client,
        redirect_uri,
        response_type,
        response_mode,
        state: input.str("state").unwrap_or_default(),
        scope,
        nonce: input.str("nonce").unwrap_or_default(),
        code_challenge,
        code_challenge_method,
    })
}

fn error_page(app: &App, s: &WebSession, message: &str) -> Response {
    let body = format!("<h1>An error has occurred</h1>\n<main role=\"main\">\n<pre>{}</pre>\n</main>", esc(message));
    page(app, 200, "An error has occurred", Some(&s.csrf), web::take_flash(&s.id).as_deref(), &body)
}

/// `ErrorResponse#redirect_uri`: the error in the client's redirect URI (`state` kept).
fn error_redirect_uri(uri: &str, error: &str, description: &str, state: &str, fragment: bool) -> String {
    let params = [("error", error), ("error_description", description), ("state", state)];
    if fragment { uri_with_fragment(uri, &params) } else { oauth::uri_with_query(uri, &params) }
}

fn uri_with_fragment(uri: &str, params: &[(&str, &str)]) -> String {
    let base = uri.split('#').next().unwrap_or(uri);
    let q = params.iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| format!("{}={}", oauth::rack_escape(k), oauth::rack_escape(v))).collect::<Vec<_>>().join("&");
    format!("{base}#{q}")
}

/// GitLab's tweaks before Doorkeeper sees the parameters (`pre_auth_params`): dynamic MCP
/// applications always get their scope; "sign in with GitLab" asks only for `read_user`.
fn adjust_params(app: &App, input: &mut Input, new_page: bool) {
    let Some(client) = input.present("client_id").and_then(|id| app.db.read(|c| Application::by_uid(c, &id)).ok().flatten()) else { return };
    if client.dynamic && client.scopes.len() == 1 && (client.scopes[0] == "mcp" || client.scopes[0] == "mcp_orbit") {
        input.params.insert("scope".into(), json!(client.scopes[0]));
    }
    if new_page && input.str("gl_auth_type").as_deref() == Some("login") {
        input.params.remove("gl_auth_type");
        let has = |s: &str| client.scopes.iter().any(|x| x == s);
        let api_like = ["api", "read_api", "read_user", "create_runner", "manage_runner", "k8s_proxy", "self_rotate", "mcp", "mcp_orbit", "granular"].iter().any(|s| has(s));
        if !has("read_user") && api_like {
            let mut scopes = client.scopes.clone();
            scopes.push("read_user".into());
            let _ = app.db.tx(|c| {
                c.execute("UPDATE oauth_applications SET scopes = ?1 WHERE id = ?2", rusqlite::params![scopes.join(" "), client.id])?;
                Ok::<_, labrat_core::Error>(())
            });
            input.params.insert("scope".into(), json!("read_user"));
        } else if has("read_user") {
            input.params.insert("scope".into(), json!("read_user"));
        }
    }
}

/// `validate_pkce_for_dynamic_applications`.
fn dynamic_pkce_error(app: &App, input: &Input) -> Option<String> {
    let client = input.present("client_id").and_then(|id| app.db.read(|c| Application::by_uid(c, &id)).ok().flatten())?;
    if !client.dynamic {
        return None;
    }
    if input.present("code_challenge").is_none() {
        return Some("PKCE code_challenge is required for dynamic OAuth applications.".into());
    }
    if let Some(m) = input.present("code_challenge_method")
        && m != "S256"
    {
        // The error key has plural forms, so the page shows the whole translation hash.
        return Some("{:zero=>\"The authorization server does not support PKCE as there are no accepted code_challenge_method values.\", :one=>\"The code_challenge_method must be %{challenge_methods}.\", :other=>\"The code_challenge_method must be one of %{challenge_methods}.\"}".into());
    }
    None
}

/// The code for an approved request, and where it sends the browser.
fn issue_code(app: &App, user: &User, pre: &PreAuth) -> String {
    let code = app
        .db
        .tx(|c| {
            oauth::create_grant(
                c,
                oauth::NewGrant {
                    app: &pre.client,
                    user,
                    redirect_uri: &pre.redirect_uri,
                    scopes: &pre.scope,
                    code_challenge: Some(&pre.code_challenge),
                    code_challenge_method: Some(&pre.code_challenge_method),
                    nonce: Some(&pre.nonce),
                },
            )
        })
        .unwrap_or_default();
    let params = [("code", code.as_str()), ("state", pre.state.as_str())];
    if pre.response_mode.as_deref() == Some("fragment") { uri_with_fragment(&pre.redirect_uri, &params) } else { oauth::uri_with_query(&pre.redirect_uri, &params) }
}

fn authorize_page(app: &Arc<App>, input: &Input, query: &str) -> Response {
    let Some(s) = web::session(app, &input.headers) else {
        return sign_in_first(app, &format!("/oauth/authorize?{query}"));
    };
    let mut input = Input { method: input.method.clone(), headers: input.headers.clone(), params: input.params.clone() };
    adjust_params(app, &mut input, true);
    if let Some(msg) = dynamic_pkce_error(app, &input) {
        return error_page(app, &s, &msg);
    }
    let pre = match pre_authorize(app, &input) {
        Ok(p) => p,
        Err((_, msg, _)) => return error_page(app, &s, &msg),
    };
    let scopes = oauth::scopes_from_string(&pre.scope);
    let matching = app.db.read(|c| oauth::matching_token(c, pre.client.id, s.user.id, &scopes)).unwrap_or(false);
    if pre.client.trusted || (matching && pre.client.confidential) {
        let to = issue_code(app, &s.user, &pre);
        let body = format!("<h1>Redirecting</h1>\n<div>\n<a href=\"{0}\">Click here to redirect to {0}</a>\n</div>\n<script>window.location = {1};</script>", esc(&to), serde_json::to_string(&to).unwrap());
        return page(app, 200, "Redirecting", Some(&s.csrf), None, &body);
    }
    // The consent page names the redirect's host, which a URI without one doesn't have.
    let Some(target) = oauth::parse_uri(&pre.redirect_uri) else { return server_error_page() };
    if target.host.is_none() {
        return server_error_page();
    }
    let name = esc(&pre.client.name);
    let mut body = format!("<h1><strong>{name}</strong> is requesting access to your account on {}.</h1>\n", brand(app));
    body.push_str(&format!("<p><strong>{}</strong> · <span>@{}</span></p>\n", esc(&s.user.name), esc(&s.user.username)));
    if s.user.admin {
        body.push_str(&format!("<div class=\"gl-alert gl-alert-warning\" role=\"alert\"><div class=\"gl-alert-body\">You are an administrator, which means authorizing access to <strong>{name}</strong> will allow it to interact with GitLab as an administrator as well.</div></div>\n"));
    }
    for sc in &scopes {
        body.push_str(&format!("<div class=\"scope\"><strong>{}</strong><span>{}</span></div>\n", esc(if scope_title(sc).is_empty() { sc } else { scope_title(sc) }), esc(scope_desc(sc))));
    }
    body.push_str(&format!("<p class=\"warn\">Make sure you trust <strong>{name}</strong> before authorizing.</p>\n"));
    let host = target.host.unwrap_or_default();
    let domain = host.strip_prefix("www.").unwrap_or(&host);
    if (pre.redirect_uri.starts_with("http://") || pre.redirect_uri.starts_with("https://")) && domain != "localhost" {
        body.push_str(&format!("<p>You will be redirected to <strong>{}</strong> after authorizing.</p>\n", esc(domain)));
    }
    let fields = |s: &WebSession| {
        [
            hidden("authenticity_token", &s.csrf),
            hidden("client_id", &pre.client.uid),
            hidden("redirect_uri", &pre.redirect_uri),
            hidden("state", &pre.state),
            hidden("response_type", &pre.response_type),
            hidden("scope", &pre.scope),
            hidden("nonce", &pre.nonce),
            hidden("code_challenge", &pre.code_challenge),
            hidden("code_challenge_method", &pre.code_challenge_method),
        ]
        .join("\n")
    };
    body.push_str(&format!(
        "<div>\n<form class=\"inline\" action=\"/oauth/authorize\" accept-charset=\"UTF-8\" method=\"post\">{}\n<button type=\"submit\" class=\"btn btn-confirm\">Authorize {name}</button></form>",
        fields(&s)
    ));
    body.push_str(&format!(
        "<form class=\"inline\" action=\"/oauth/authorize\" accept-charset=\"UTF-8\" method=\"post\"><input type=\"hidden\" name=\"_method\" value=\"delete\" autocomplete=\"off\" />{}\n<button type=\"submit\" class=\"btn\">Cancel</button></form>\n</div>",
        fields(&s)
    ));
    page(app, 200, "Authorize application", Some(&s.csrf), web::take_flash(&s.id).as_deref(), &body)
}

/// The session posting a form, if its CSRF token is right.
fn form_session(app: &Arc<App>, input: &Input) -> Result<WebSession, Response> {
    // Rails checks the CSRF token first (`protect_from_forgery`), then `authenticate_user!`
    // sends a signed-out session to the sign-in page.
    let sent = input.str("authenticity_token").or_else(|| input.headers.get("x-csrf-token").and_then(|v| v.to_str().ok()).map(str::to_string));
    let expected = web::session_csrf(app, &input.headers);
    if expected.is_none() || sent != expected {
        return Err(rejected());
    }
    web::session(app, &input.headers).ok_or_else(|| redirect(&app.config.url("/users/sign_in")))
}

/// `AuthorizationsController#create` (approve) and `#destroy` (deny).
fn authorize_decide(app: &Arc<App>, input: &Input, approve: bool) -> Response {
    let s = match form_session(app, input) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let mut input = Input { method: input.method.clone(), headers: input.headers.clone(), params: input.params.clone() };
    adjust_params(app, &mut input, false);
    let state = input.str("state").unwrap_or_default();
    let fragment = input.str("response_mode").as_deref() == Some("fragment");
    if !approve {
        let uri = input.str("redirect_uri").unwrap_or_default();
        if uri.is_empty() {
            return json_resp(400, &json!({"error": "invalid_redirect_uri", "error_description": INVALID_REDIRECT, "state": state}));
        }
        return redirect(&error_redirect_uri(&uri, "access_denied", ACCESS_DENIED, &state, fragment));
    }
    if let Some(msg) = dynamic_pkce_error(app, &input) {
        return error_page(app, &s, &msg);
    }
    match pre_authorize(app, &input) {
        Ok(pre) => redirect(&issue_code(app, &s.user, &pre)),
        Err((error, msg, _)) => match error {
            "invalid_redirect_uri" => json_resp(400, &json!({"error": error, "error_description": msg, "state": state})),
            "invalid_client" => json_resp(401, &json!({"error": error, "error_description": msg, "state": state})),
            "invalid_request" if input.present("redirect_uri").is_none() => json_resp(400, &json!({"error": error, "error_description": msg, "state": state})),
            _ => redirect(&error_redirect_uri(&input.str("redirect_uri").unwrap_or_default(), error, &msg, &state, fragment)),
        },
    }
}

// --- Token endpoint ---------------------------------------------------------------------

/// `TokenResponse#body`, with the ID token when the scopes include `openid`.
fn token_response(app: &App, issued: &oauth::Issued, client_uid: Option<&str>, user: Option<&User>, nonce: Option<&str>) -> Response {
    let t = &issued.token;
    let mut body = Map::new();
    body.insert("access_token".into(), json!(issued.access_token));
    body.insert("token_type".into(), json!("Bearer"));
    body.insert("expires_in".into(), json!(t.expires_in));
    if let Some(r) = &issued.refresh_token {
        body.insert("refresh_token".into(), json!(r));
    }
    body.insert("scope".into(), json!(t.scope_string()));
    body.insert("created_at".into(), json!(t.created_at / 1000));
    if t.has_scope("openid")
        && let (Some(uid), Some(u)) = (client_uid, user)
    {
        let base = app.config.external_url.trim_end_matches('/').to_string();
        if let Ok(id) = app.db.tx(|c| oidc::id_token(c, &base, uid, u, &t.scopes, nonce)) {
            body.insert("id_token".into(), json!(id));
        }
    }
    let r = json_resp(200, &Value::Object(body));
    let r = with(r, header::CACHE_CONTROL, "no-store");
    with(r, header::PRAGMA, "no-cache")
}

fn token(app: &Arc<App>, input: &Input, _body: &[u8]) -> Response {
    let Some(grant_type) = input.present("grant_type") else {
        return oauth_error(400, "invalid_request", "Missing required parameter: grant_type.");
    };
    match grant_type.as_str() {
        "authorization_code" => authorization_code(app, input),
        "refresh_token" => refresh(app, input),
        "password" => password(app, input),
        "client_credentials" => match client(app, input) {
            // GitLab's tokens need an owner; the request fails before a token is made.
            Some(_) => rejected(),
            None => oauth_error(401, "invalid_client", INVALID_CLIENT),
        },
        "urn:ietf:params:oauth:grant-type:device_code" => device_token(app, input),
        _ => oauth_error(400, "unsupported_grant_type", UNSUPPORTED_GRANT),
    }
}

fn authorization_code(app: &App, input: &Input) -> Response {
    let Some(code) = input.present("code") else {
        return oauth_error(400, "invalid_request", "Missing required parameter: code.");
    };
    let client = client(app, input);
    let verifier = input.present("code_verifier");
    if let Some(c) = &client
        && c.dynamic
        && verifier.is_none()
    {
        let r = json_resp(400, &json!({"error": "invalid_request", "error_description": "PKCE code_verifier is required for dynamic OAuth applications"}));
        return with(r, header::CACHE_CONTROL, "no-cache");
    }
    let grant = app.db.read(|c| Grant::by_code(c, &code)).ok().flatten();
    if grant.as_ref().is_some_and(|g| g.code_challenge.is_some()) && verifier.is_none() {
        return oauth_error(400, "invalid_request", "Missing required parameter: code_verifier.");
    }
    let Some(redirect_uri) = input.present("redirect_uri") else {
        return oauth_error(400, "invalid_request", "Missing required parameter: redirect_uri.");
    };
    let Some(client) = client else {
        return oauth_error(401, "invalid_client", INVALID_CLIENT);
    };
    let Some(grant) = grant.filter(|g| g.application_id == client.id && g.accessible(now(app))) else {
        return oauth_error(400, "invalid_grant", INVALID_GRANT);
    };
    if !oauth::redirect_uri_allowed(&redirect_uri, &grant.redirect_uri) {
        return oauth_error(400, "invalid_grant", INVALID_GRANT);
    }
    let verifier_ok = match (&verifier, &grant.code_challenge) {
        (None, ch) => ch.is_none(),
        (Some(v), Some(ch)) => match grant.code_challenge_method.as_deref() {
            Some("S256") => {
                use sha2::Digest;
                &base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(v.as_bytes())) == ch
            }
            Some("plain") => v == ch,
            _ => false,
        },
        (Some(_), None) => false,
    };
    if !verifier_ok {
        return oauth_error(400, "invalid_grant", INVALID_GRANT);
    }
    let issued = app.db.tx(|c| {
        oauth::revoke_grant(c, &grant)?;
        oauth::create_token(c, Some(client.id), Some(grant.resource_owner_id), &grant.scopes, true)
    });
    let Ok(issued) = issued else { return oauth_error(400, "invalid_grant", INVALID_GRANT) };
    let user = app.db.read(|c| User::find(c, grant.resource_owner_id)).ok().flatten();
    token_response(app, &issued, Some(&client.uid), user.as_ref(), grant.nonce.as_deref())
}

fn refresh(app: &App, input: &Input) -> Response {
    let Some(value) = input.present("refresh_token") else {
        return oauth_error(400, "invalid_request", "Missing required parameter: refresh_token.");
    };
    let old = app.db.read(|c| AccessToken::by_refresh(c, &value)).ok().flatten();
    let Some(old) = old.filter(|t| t.revoked_at.is_none()) else {
        return oauth_error(400, "invalid_grant", INVALID_GRANT);
    };
    let creds = credentials(input);
    let client = client(app, input);
    if creds.is_some() && client.is_none() {
        return oauth_error(401, "invalid_client", INVALID_CLIENT);
    }
    if let Some(app_id) = old.application_id
        && client.as_ref().map(|c| c.id) != Some(app_id)
    {
        return oauth_error(400, "invalid_grant", INVALID_GRANT);
    }
    let scopes = match input.present("scope").or_else(|| input.present("scopes")) {
        Some(s) => {
            if !oauth::scopes_valid(&s, &old.scopes) {
                return oauth_error(400, "invalid_scope", INVALID_SCOPE);
            }
            oauth::scopes_from_string(&s)
        }
        None => old.scopes.clone(),
    };
    let issued = app.db.tx(|c| {
        oauth::revoke_token(c, &old)?;
        oauth::create_token(c, old.application_id, old.resource_owner_id, &scopes, true)
    });
    let Ok(issued) = issued else { return oauth_error(400, "invalid_grant", INVALID_GRANT) };
    let user = old.resource_owner_id.and_then(|id| app.db.read(|c| User::find(c, id)).ok().flatten());
    token_response(app, &issued, client.as_ref().map(|c| c.uid.as_str()), user.as_ref(), None)
}

/// The user a password grant names (`resource_owner_from_credentials`): by username or
/// email, with the right password, allowed to sign in.
fn password_owner(app: &App, login: &str, password: &str) -> Option<User> {
    let user = app
        .db
        .read(|c| {
            Ok::<_, labrat_core::Error>(match User::find_by_username(c, login)? {
                Some(u) => Some(u),
                None => {
                    let id: Option<i64> = c.query_row("SELECT id FROM users WHERE lower(email) = lower(?1)", [login], |r| r.get(0)).ok();
                    match id {
                        Some(id) => User::find(c, id)?,
                        None => None,
                    }
                }
            })
        })
        .ok()
        .flatten()?;
    (user.state == "active" && users::check_password(&user, password)).then_some(user)
}

fn password(app: &App, input: &Input) -> Response {
    let creds = credentials(input);
    let client = client(app, input);
    // `ropc_without_client_credentials`: no client at all is fine; a client that fails to
    // authenticate is not.
    if client.is_none() && creds.is_some() {
        return oauth_error(401, "invalid_client", INVALID_CLIENT);
    }
    let Some(user) = password_owner(app, &input.str("username").unwrap_or_default(), &input.str("password").unwrap_or_default()) else {
        return oauth_error(400, "invalid_grant", INVALID_GRANT);
    };
    let app_scopes = client.as_ref().map(|c| c.scopes.clone()).unwrap_or_default();
    let scopes = match input.present("scope") {
        Some(s) => oauth::scopes_from_string(&s),
        None => oauth::default_scopes_for(&app_scopes),
    };
    if !scopes.is_empty() && !oauth::scopes_valid(&scopes.join(" "), &app_scopes) {
        return oauth_error(400, "invalid_scope", INVALID_SCOPE);
    }
    let Ok(issued) = app.db.tx(|c| oauth::create_token(c, client.as_ref().map(|c| c.id), Some(user.id), &scopes, true)) else {
        return oauth_error(400, "invalid_grant", INVALID_GRANT);
    };
    token_response(app, &issued, client.as_ref().map(|c| c.uid.as_str()), Some(&user), None)
}

fn device_token(app: &App, input: &Input) -> Response {
    let Some(client) = client(app, input) else {
        return oauth_error(401, "invalid_client", INVALID_CLIENT);
    };
    let grant = input.present("device_code").and_then(|code| app.db.read(|c| DeviceGrant::by_device_code(c, &code)).ok().flatten());
    let Some(grant) = grant.filter(|g| g.application_id == client.id) else {
        return oauth_error(400, "invalid_grant", INVALID_GRANT);
    };
    if grant.expired(now(app)) {
        let _ = app.db.tx(|c| oauth::delete_device_grant(c, &grant));
        return oauth_error(400, "expired_token", SERVER_ERROR);
    }
    let now = now(app);
    if grant.last_polling_at.is_some_and(|t| t > now - oauth::DEVICE_POLL_INTERVAL_S * 1000) {
        return oauth_error(400, "slow_down", SERVER_ERROR);
    }
    let _ = app.db.tx(|c| oauth::touch_device_poll(c, &grant));
    let Some(owner) = grant.resource_owner_id.filter(|_| grant.user_code.is_none()) else {
        return oauth_error(400, "authorization_pending", SERVER_ERROR);
    };
    let scopes = oauth::scopes_from_string(&grant.scopes);
    let Ok(issued) = app.db.tx(|c| {
        oauth::delete_device_grant(c, &grant)?;
        oauth::create_token(c, Some(client.id), Some(owner), &scopes, true)
    }) else {
        return oauth_error(400, "invalid_grant", INVALID_GRANT);
    };
    let user = app.db.read(|c| User::find(c, owner)).ok().flatten();
    token_response(app, &issued, Some(&client.uid), user.as_ref(), None)
}

// --- Revocation, introspection, token info ----------------------------------------------

/// The token a request presents to the token-info and userinfo endpoints (`access_token`
/// param, `Authorization: Bearer`, `bearer_token` param).
fn presented_token(input: &Input) -> Option<String> {
    if let Some(t) = input.present("access_token") {
        return Some(t);
    }
    if let Some(v) = input.headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        let mut p = v.splitn(2, ' ');
        if p.next().is_some_and(|s| s.eq_ignore_ascii_case("bearer")) {
            return p.next().map(|t| t.trim().to_string());
        }
    }
    input.present("bearer_token")
}

fn find_any_token(app: &App, value: &str, refresh_first: bool) -> Option<AccessToken> {
    app.db
        .read(|c| {
            if refresh_first {
                Ok::<_, labrat_core::Error>(AccessToken::by_refresh(c, value)?.or(AccessToken::by_token(c, value)?))
            } else {
                Ok(AccessToken::by_token(c, value)?.or(AccessToken::by_refresh(c, value)?))
            }
        })
        .ok()
        .flatten()
}

fn revoke(app: &App, input: &Input) -> Response {
    let client = client(app, input);
    let value = input.present("token");
    // `Doorkeeper::TokensController#token`: a `refresh_token` hint looks only at refresh
    // tokens; otherwise access tokens, then refresh tokens.
    let token = value.as_deref().and_then(|v| {
        if input.str("token_type_hint").as_deref() == Some("refresh_token") {
            app.db.read(|c| AccessToken::by_refresh(c, v)).ok().flatten()
        } else {
            find_any_token(app, v, false)
        }
    });
    let Some(token) = token else { return json_resp(200, &json!({})) };
    let token_app = token.application_id.and_then(|id| app.db.read(|c| Application::find(c, id)).ok().flatten());
    let allowed = match &token_app {
        Some(a) if a.confidential => client.as_ref().is_some_and(|c| c.id == a.id),
        _ => true,
    };
    if !allowed {
        return json_resp(403, &json!({"error": "unauthorized_client", "error_description": "You are not authorized to revoke this token"}));
    }
    let _ = app.db.tx(|c| oauth::revoke_token(c, &token));
    json_resp(200, &json!({}))
}

fn introspect(app: &App, input: &Input) -> Response {
    let creds = credentials(input);
    let client = client(app, input);
    let bearer = presented_token(input).filter(|_| creds.is_none());
    let value = input.str("token").unwrap_or_default();
    let token = find_any_token(app, &value, false);
    if creds.is_some() {
        if client.is_none() {
            return oauth_error(401, "invalid_client", INVALID_CLIENT);
        }
    } else if let Some(b) = bearer {
        let auth = app.db.read(|c| AccessToken::by_token(c, &b)).ok().flatten();
        let ok = auth.as_ref().is_some_and(|a| a.accessible(now(app)) && token.as_ref().is_none_or(|t| t.id != a.id));
        if !ok {
            return invalid_token();
        }
    } else {
        return oauth_error(400, "invalid_request", "Request need to be authorized. Required parameter for authorizing request is missing or invalid.");
    }
    let visible = token.as_ref().filter(|t| t.accessible(now(app))).filter(|t| match (&client, t.application_id) {
        (Some(c), Some(a)) => c.id == a,
        (Some(_), None) => true,
        (None, _) => true,
    });
    let Some(t) = visible else { return json_resp(200, &json!({"active": false})) };
    let uid = t.application_id.and_then(|id| app.db.read(|c| Application::find(c, id)).ok().flatten()).map(|a| a.uid);
    json_resp(
        200,
        &json!({"active": true, "scope": t.scope_string(), "client_id": uid, "token_type": "Bearer", "exp": (t.created_at / 1000) + t.expires_in.unwrap_or(0), "iat": t.created_at / 1000}),
    )
}

fn token_info(app: &App, input: &Input) -> Response {
    let token = presented_token(input).and_then(|v| app.db.read(|c| AccessToken::by_token(c, &v)).ok().flatten());
    let Some(t) = token.filter(|t| t.accessible(now(app))) else { return invalid_token() };
    let uid = t.application_id.and_then(|id| app.db.read(|c| Application::find(c, id)).ok().flatten()).map(|a| a.uid);
    let left = t.expires_in_seconds(now(app));
    json_resp(
        200,
        &json!({"resource_owner_id": t.resource_owner_id, "scope": t.scopes, "expires_in": left, "application": {"uid": uid}, "created_at": t.created_at / 1000, "scopes": t.scopes, "expires_in_seconds": left}),
    )
}

// --- OpenID Connect ---------------------------------------------------------------------

fn userinfo(app: &App, input: &Input) -> Response {
    let token = presented_token(input).and_then(|v| app.db.read(|c| AccessToken::by_token(c, &v)).ok().flatten());
    // `InvalidTokenResponse.from_access_token`: why the token doesn't work.
    let reason = match &token {
        Some(t) if t.revoked(now(app)) => Some("The access token was revoked"),
        Some(t) if t.expired(now(app)) => Some("The access token expired"),
        Some(_) => None,
        None => Some(INVALID_TOKEN),
    };
    if let Some(reason) = reason {
        let r = with((StatusCode::UNAUTHORIZED, "").into_response(), header::CONTENT_TYPE, "text/html");
        return with(r, header::WWW_AUTHENTICATE, &format!("Bearer realm=\"Doorkeeper\", error=\"invalid_token\", error_description=\"{reason}\""));
    }
    let Some(t) = token else { return server_error_page() };
    if !t.has_scope("openid") {
        return with((StatusCode::FORBIDDEN, "").into_response(), header::CONTENT_TYPE, "text/html");
    }
    let user = t.resource_owner_id.and_then(|id| app.db.read(|c| User::find(c, id)).ok().flatten()).filter(|u| u.active());
    let Some(user) = user else { return (StatusCode::UNAUTHORIZED, "").into_response() };
    let base = app.config.external_url.trim_end_matches('/').to_string();
    let Ok(claims) = app.db.tx(|c| oidc::claims(c, &base, &user, &t.scopes, oidc::Response::UserInfo)) else {
        return server_error_page();
    };
    let mut body = Map::new();
    body.insert("sub".into(), json!(user.id.to_string()));
    body.extend(claims);
    json_resp(200, &Value::Object(body))
}

fn keys(app: &App) -> Response {
    match app.db.tx(|c| oidc::jwks(c, app.config.is_ee())) {
        Ok(v) => with(json_resp(200, &v), header::CACHE_CONTROL, "max-age=86400, public, must-revalidate, no-transform=true"),
        Err(_) => server_error_page(),
    }
}

fn discovery(app: &App, oauth_metadata: bool) -> Response {
    let b = app.config.external_url.trim_end_matches('/').to_string();
    let mut v = json!({
        "issuer": b,
        "authorization_endpoint": format!("{b}/oauth/authorize"),
        "token_endpoint": format!("{b}/oauth/token"),
        "revocation_endpoint": format!("{b}/oauth/revoke"),
        "introspection_endpoint": format!("{b}/oauth/introspect"),
        "userinfo_endpoint": format!("{b}/oauth/userinfo"),
        "jwks_uri": format!("{b}/oauth/discovery/keys"),
        "scopes_supported": oauth::SERVER_SCOPES,
        "response_types_supported": ["code"],
        "response_modes_supported": ["query", "fragment", "form_post"],
        "grant_types_supported": ["authorization_code", "password", "client_credentials", "device_code", "refresh_token"],
        "token_endpoint_auth_methods_supported": ["client_secret_basic", "client_secret_post"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["RS256"],
        "claim_types_supported": ["normal"],
        "claims_supported": ["iss", "sub", "aud", "exp", "iat", "sub_legacy", "name", "nickname", "preferred_username", "email", "email_verified", "website", "profile", "picture", "groups", "groups_direct", "https://gitlab.org/claims/groups/owner", "https://gitlab.org/claims/groups/maintainer", "https://gitlab.org/claims/groups/developer", "project_path", "ci_config_ref_uri", "ref_path", "sha", "environment", "jti"],
        "code_challenge_methods_supported": ["plain", "S256"],
    });
    let cache = if oauth_metadata {
        v["registration_endpoint"] = json!(format!("{b}/oauth/register"));
        "max-age=86400, public, must-revalidate, no-transform=true"
    } else {
        "max-age=0, private, must-revalidate"
    };
    with(json_resp(200, &v), header::CACHE_CONTROL, cache)
}

fn protected_resource(app: &App) -> Response {
    let b = app.config.external_url.trim_end_matches('/').to_string();
    let v = json!({"resource": [format!("{b}/api/v4/mcp"), format!("{b}/api/v4/orbit/mcp")], "authorization_servers": [b], "scopes_supported": ["mcp", "mcp_orbit"]});
    with(json_resp(200, &v), header::CACHE_CONTROL, "max-age=86400, public, must-revalidate, no-transform=true")
}

fn webfinger(app: &App, input: &Input) -> Response {
    let Some(resource) = input.present("resource") else {
        return with((StatusCode::BAD_REQUEST, "").into_response(), header::CONTENT_TYPE, "text/html; charset=utf-8");
    };
    let b = app.config.external_url.trim_end_matches('/').to_string();
    let v = json!({"subject": resource, "links": [{"rel": "http://openid.net/specs/connect/1.0/issuer", "href": format!("{b}/")}]});
    with(json_resp(200, &v), header::CACHE_CONTROL, "max-age=0, private, must-revalidate")
}

/// `Oauth::DynamicRegistrationsController#create`.
fn register(app: &App, body: &[u8]) -> Response {
    let err = |msg: &str| with(json_resp(400, &json!({"error": "invalid_client_metadata", "error_description": msg})), header::CACHE_CONTROL, "no-cache");
    let meta: Map<String, Value> = match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(o)) => o,
        Ok(_) => Map::new(),
        Err(e) => return err(&e.to_string()),
    };
    let name = meta.get("client_name").and_then(Value::as_str).unwrap_or("");
    if name.trim().is_empty() || name.chars().count() >= 200 {
        return err("client_name is too long");
    }
    let resource = meta.get("resource").and_then(Value::as_str).unwrap_or("");
    let requested = meta.get("scope").and_then(Value::as_str).and_then(|s| s.split_whitespace().next()).unwrap_or("");
    let scope = if resource.ends_with("/api/v4/orbit/mcp") {
        "mcp_orbit"
    } else if resource.ends_with("/api/v4/mcp") {
        "mcp"
    } else if requested == "mcp" || requested == "mcp_orbit" {
        requested
    } else {
        "mcp"
    };
    let uris: Vec<String> = match meta.get("redirect_uris") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).collect(),
        _ => vec![],
    };
    let full_name = format!("[Unverified Dynamic Application] {name}");
    let redirect_uri = uris.join("\n");
    let created = app.db.tx(|c| {
        oauth::create(
            c,
            oauth::NewApplication { name: &full_name, redirect_uri: &redirect_uri, scopes: scope, confidential: false, trusted: false, device_code_enabled: false, dynamic: true, owner: None },
        )
    });
    match created {
        Ok((a, _)) => {
            let r = json_resp(
                201,
                &json!({"client_id": a.uid, "client_id_issued_at": a.created_at / 1000, "redirect_uris": a.redirect_uri.split('\n').collect::<Vec<_>>(), "token_endpoint_auth_method": "none", "grant_types": ["authorization_code"], "require_pkce": true, "client_name": a.name, "scope": scope, "dynamic": true}),
            );
            with(r, header::CACHE_CONTROL, "max-age=0, private, must-revalidate")
        }
        Err(labrat_core::Error::Validation(errs)) => {
            let label = |f: &str| match f {
                "redirect_uri" => "Redirect URI".to_string(),
                f => {
                    let mut c = f.replace('_', " ");
                    c[..1].make_ascii_uppercase();
                    c
                }
            };
            err(&errs.iter().map(|(f, m)| format!("{} {m}", label(f))).collect::<Vec<_>>().join(", "))
        }
        Err(_) => server_error_page(),
    }
}

// --- Device flow ------------------------------------------------------------------------

fn authorize_device(app: &App, input: &Input) -> Response {
    let Some(client) = client(app, input) else {
        return oauth_error(401, "invalid_client", INVALID_CLIENT);
    };
    if !client.device_code_enabled {
        return oauth_error(400, "access_denied", ACCESS_DENIED);
    }
    let scope = input.present("scope").unwrap_or_else(|| oauth::default_scopes_for(&client.scopes).join(" "));
    if scope.trim().is_empty() || !oauth::scopes_valid(&scope, &client.scopes) {
        return oauth_error(400, "invalid_scope", INVALID_SCOPE);
    }
    let Ok((device_code, user_code)) = app.db.tx(|c| oauth::create_device_grant(c, &client, &oauth::scopes_from_string(&scope).join(" "))) else {
        return server_error_page();
    };
    let base = app.config.external_url.trim_end_matches('/').to_string();
    let r = json_resp(
        200,
        &json!({"device_code": device_code, "user_code": user_code, "verification_uri": format!("{base}/oauth/device"), "verification_uri_complete": format!("{base}/oauth/device?user_code={user_code}"), "expires_in": oauth::DEVICE_CODE_TTL_S, "interval": oauth::DEVICE_POLL_INTERVAL_S}),
    );
    let r = with(r, header::CACHE_CONTROL, "no-store");
    with(r, header::PRAGMA, "no-cache")
}

fn device_page(app: &Arc<App>, input: &Input) -> Response {
    let Some(s) = web::session(app, &input.headers) else {
        return sign_in_first(app, "/oauth/device");
    };
    let code = input.str("user_code").unwrap_or_default();
    let body = format!(
        "<h1>Authorize device to access to your GitLab account.</h1>\n<form class=\"inline\" action=\"/oauth/device/confirm\" accept-charset=\"UTF-8\" method=\"post\">{}\n<label for=\"user_code\">User code</label>\n<input type=\"text\" name=\"user_code\"{} />\n<button type=\"submit\" class=\"btn btn-confirm\">Authorize</button></form>",
        hidden("authenticity_token", &s.csrf),
        if code.is_empty() { String::new() } else { format!(" value=\"{}\"", esc(&code)) }
    );
    page(app, 200, "Authorize device", Some(&s.csrf), web::take_flash(&s.id).as_deref(), &body)
}

fn device_confirm(app: &Arc<App>, input: &Input) -> Response {
    let s = match form_session(app, input) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let code = input.str("user_code").unwrap_or_default();
    let grant = app.db.read(|c| DeviceGrant::by_user_code(c, &code)).ok().flatten();
    let mut body = "<h1>Authorize device to access to your GitLab account.</h1>\n<p>Please make sure that you intended to authorize this device.</p>\n".to_string();
    body.push_str(&format!("<p><strong>{}</strong> · <span>@{}</span></p>\n", esc(&s.user.name), esc(&s.user.username)));
    if s.user.admin {
        body.push_str("<div class=\"gl-alert gl-alert-warning\" role=\"alert\"><div class=\"gl-alert-body\">You are an administrator, which means authorizing access will allow it to interact with GitLab as an administrator as well.</div></div>\n");
    }
    if let Some(g) = grant.filter(|g| !g.scopes.is_empty()) {
        body.push_str(&format!("<p><strong>Scopes associated with this request: {}</strong></p>\n", esc(&g.scopes)));
    }
    body.push_str(&format!(
        "<form class=\"inline\" action=\"{}\" accept-charset=\"UTF-8\" method=\"post\">{}\n<input value=\"{}\" autocomplete=\"off\" type=\"hidden\" name=\"user_code\" id=\"user_code\" />\n<button type=\"submit\" class=\"btn btn-confirm\">Confirm</button></form>",
        app.config.url("/oauth/device"),
        hidden("authenticity_token", &s.csrf),
        esc(&code)
    ));
    page(app, 200, "Authorize device", Some(&s.csrf), web::take_flash(&s.id).as_deref(), &body)
}

fn device_authorize(app: &Arc<App>, input: &Input) -> Response {
    let s = match form_session(app, input) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let json = input.headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()).is_some_and(|a| a.contains("application/json"));
    let code = input.str("user_code").unwrap_or_default();
    let grant = app.db.read(|c| DeviceGrant::by_user_code(c, &code)).ok().flatten();
    let notice = match grant {
        None => Err("The user code is invalid"),
        Some(g) if g.expired(now(app)) => Err("The user code is expired"),
        Some(g) => {
            let _ = app.db.tx(|c| oauth::authorize_device(c, &g, &s.user));
            Ok("Device successfully authorized")
        }
    };
    if json {
        return match notice {
            Ok(_) => {
                let mut r = Response::new(axum::body::Body::empty());
                *r.status_mut() = StatusCode::NO_CONTENT;
                r
            }
            Err(_) => rejected(),
        };
    }
    web::set_flash(&s.id, notice.unwrap_or_else(|e| e));
    redirect(&app.config.url("/oauth/device"))
}

/// User settings > Applications > Revoke (`Oauth::AuthorizedApplicationsController#destroy`):
/// every token the user gave the application.
fn revoke_authorized(app: &Arc<App>, input: &Input, id: &str) -> Response {
    let s = match form_session(app, input) {
        Ok(s) => s,
        Err(r) => return r,
    };
    if let Ok(id) = id.parse::<i64>() {
        let _ = app.db.tx(|c| oauth::revoke_all_for(c, id, s.user.id));
    }
    web::set_flash(&s.id, "The application was revoked access.");
    redirect(&app.config.url("/-/user_settings/applications"))
}

//! The per-request context: parameters, the authenticated user and response helpers.

use crate::params::{Params, parse_query};
use axum::extract::{FromRequest, FromRequestParts, OriginalUri, RawPathParams, Request};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use labrat_core::model::{Token, User};
use labrat_core::services::tokens;
use labrat_core::{App, Error, Result};
use serde_json::{Map, Value, json};
use std::sync::Arc;

pub struct Req {
    pub app: Arc<App>,
    pub method: Method,
    pub path: String,
    pub query: String,
    pub headers: HeaderMap,
    pub params: Params,
    pub path_params: Vec<(String, String)>,
    /// File parts of a multipart request.
    pub files: Vec<crate::params::UploadedFile>,
    pub user: Option<User>,
    pub token: Option<Token>,
    /// The OAuth access token the request authenticated with.
    pub oauth: Option<labrat_core::services::oauth::AccessToken>,
    /// Set when the request authenticated with a token that failed (expired, revoked, ...).
    auth_error: Option<ApiError>,
    /// The request body as sent (Workhorse hands some endpoints the body itself).
    pub body: Vec<u8>,
}

impl Req {
    /// A copy of this request with other parameters, to reuse REST filters from GraphQL.
    pub fn with_params(&self, params: Params) -> Req {
        Req {
            app: self.app.clone(),
            method: self.method.clone(),
            path: self.path.clone(),
            query: String::new(),
            headers: self.headers.clone(),
            params,
            path_params: vec![],
            files: vec![],
            user: self.user.clone(),
            token: self.token.clone(),
            oauth: self.oauth.clone(),
            auth_error: None,
            body: vec![],
        }
    }

    /// This request with `name` given as an array parameter in the query (`name[]=`), as Grape
    /// coerces an `Array` parameter, so pagination links show it that way.
    pub fn with_array_query(&self, name: &str) -> Req {
        let mut r = self.with_params(self.params.clone());
        r.path_params = self.path_params.clone();
        let arr = format!("{name}[]");
        r.query = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(url::form_urlencoded::parse(self.query.as_bytes()).map(|(k, v)| (if k == name { arr.clone() } else { k.into_owned() }, v.into_owned())))
            .finish();
        r
    }

    /// This request with its query values rewritten by `f(name, value)` (for pagination links).
    pub fn with_query(&self, f: impl Fn(&str, &str) -> String) -> Req {
        let mut r = self.with_params(self.params.clone());
        r.path_params = self.path_params.clone();
        r.query = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(url::form_urlencoded::parse(self.query.as_bytes()).map(|(k, v)| (k.to_string(), f(&k, &v))))
            .finish();
        r
    }

    /// `check_unmodified_since!`: 412 when the resource changed after `If-Unmodified-Since`.
    pub fn check_unmodified_since(&self, last_modified_ms: i64) -> Result<(), ApiError> {
        let Some(h) = self.headers.get("if-unmodified-since").and_then(|v| v.to_str().ok()) else { return Ok(()) };
        let since = chrono::DateTime::parse_from_rfc2822(h)
            .map(|t| t.timestamp_millis())
            .ok()
            .or_else(|| labrat_core::time::parse_time(h));
        match since {
            Some(t) if last_modified_ms > t => Err(Error::message(412, "412 Precondition Failed").into()),
            _ => Ok(()),
        }
    }

    pub fn app(&self) -> &App {
        &self.app
    }

    pub fn path_param(&self, name: &str) -> &str {
        self.path_params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .unwrap_or("")
    }

    /// The current user, or 401 if the request is anonymous.
    pub fn user(&self) -> Result<&User, ApiError> {
        if let Some(e) = &self.auth_error {
            return Err(e.clone());
        }
        self.user
            .as_ref()
            .ok_or_else(|| Error::Unauthorized(None).into())
    }

    /// The current user if any; fails only if a supplied token was rejected.
    pub fn maybe_user(&self) -> Result<Option<&User>, ApiError> {
        if let Some(e) = &self.auth_error {
            return Err(e.clone());
        }
        Ok(self.user.as_ref())
    }

    pub fn admin(&self) -> Result<&User, ApiError> {
        let u = self.user()?;
        if u.admin {
            Ok(u)
        } else {
            Err(Error::forbidden().into())
        }
    }

    pub fn is_admin(&self) -> bool {
        self.user.as_ref().is_some_and(|u| u.admin)
    }

    pub fn url(&self, path: &str) -> String {
        self.app.config.url(path)
    }
}

/// Error wrapper that renders GitLab's error bodies.
#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: u16,
    pub body: Value,
    pub headers: Vec<(String, String)>,
}

impl From<Error> for ApiError {
    fn from(e: Error) -> Self {
        if let Error::Internal(err) = &e {
            tracing::error!("internal error: {err:#}");
        }
        ApiError {
            status: e.status(),
            body: e.body(),
            headers: vec![],
        }
    }
}

impl From<labrat_git::Error> for ApiError {
    fn from(e: labrat_git::Error) -> Self {
        Error::from(e).into()
    }
}

impl From<rusqlite::Error> for ApiError {
    fn from(e: rusqlite::Error) -> Self {
        Error::from(e).into()
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut r = json_response(StatusCode::from_u16(self.status).unwrap(), &self.body);
        for (k, v) in self.headers {
            if let (Ok(k), Ok(v)) = (HeaderName::try_from(k), HeaderValue::try_from(v)) {
                r.headers_mut().insert(k, v);
            }
        }
        r
    }
}

pub type ApiResult = Result<Resp, ApiError>;

/// A successful API response.
pub struct Resp {
    pub status: StatusCode,
    pub body: Option<Value>,
    pub headers: Vec<(String, String)>,
}

impl Resp {
    pub fn ok(body: Value) -> Resp {
        Resp {
            status: StatusCode::OK,
            body: Some(body),
            headers: vec![],
        }
    }

    pub fn created(body: Value) -> Resp {
        Resp {
            status: StatusCode::CREATED,
            body: Some(body),
            headers: vec![],
        }
    }

    pub fn status(status: u16, body: Value) -> Resp {
        Resp {
            status: StatusCode::from_u16(status).unwrap(),
            body: Some(body),
            headers: vec![],
        }
    }

    pub fn no_content() -> Resp {
        Resp {
            status: StatusCode::NO_CONTENT,
            body: None,
            headers: vec![],
        }
    }

    pub fn header(mut self, k: &str, v: impl Into<String>) -> Resp {
        self.headers.push((k.to_string(), v.into()));
        self
    }
}

impl IntoResponse for Resp {
    fn into_response(self) -> Response {
        let mut r = match &self.body {
            Some(b) => json_response(self.status, b),
            None => {
                let mut r = Response::new(axum::body::Body::empty());
                *r.status_mut() = self.status;
                r
            }
        };
        for (k, v) in self.headers {
            if let (Ok(k), Ok(v)) = (HeaderName::try_from(k), HeaderValue::try_from(v)) {
                r.headers_mut().append(k, v);
            }
        }
        r
    }
}

pub fn json_response(status: StatusCode, body: &Value) -> Response {
    let mut r = Response::new(axum::body::Body::from(serde_json::to_vec(body).unwrap()));
    *r.status_mut() = status;
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    r
}

/// The token a request carries, and whether it may be an OAuth token: `PRIVATE-TOKEN` and
/// `private_token` take personal (and project, group, impersonation) tokens only; `Bearer`
/// and `access_token` take OAuth access tokens too (`Gitlab::Auth::AuthFinders`).
fn token_from_request(headers: &HeaderMap, params: &Params) -> Option<(String, bool)> {
    if let Some(v) = headers.get("private-token").and_then(|v| v.to_str().ok()) {
        return Some((v.to_string(), false));
    }
    if let Some(v) = params.str("private_token") {
        return Some((v, false));
    }
    if let Some(v) = params.str("access_token") {
        return Some((v, true));
    }
    if let Some(v) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let mut parts = v.splitn(2, ' ');
        let scheme = parts.next().unwrap_or("");
        if scheme.eq_ignore_ascii_case("bearer") {
            return parts.next().map(|t| (t.trim().to_string(), true));
        }
    }
    None
}

fn oauth_error(status: u16, error: &str, description: &str) -> ApiError {
    let mut body = Map::new();
    body.insert("error".into(), json!(error));
    body.insert("error_description".into(), json!(description));
    ApiError {
        status,
        body: Value::Object(body),
        headers: vec![(
            "WWW-Authenticate".into(),
            format!(
                "Bearer realm=\"Protected by OAuth 2.0\", error=\"{error}\", error_description=\"{description}\""
            ),
        )],
    }
}

impl FromRequest<Arc<App>> for Req {
    type Rejection = ApiError;

    async fn from_request(req: Request, app: &Arc<App>) -> Result<Self, Self::Rejection> {
        let (mut parts, body) = req.into_parts();
        let path_params: Vec<(String, String)> =
            match RawPathParams::from_request_parts(&mut parts, app).await {
                Ok(p) => p
                    .iter()
                    .map(|(k, v)| {
                        let decoded = percent_encoding::percent_decode_str(v)
                            .decode_utf8_lossy()
                            .into_owned();
                        (k.to_string(), decoded)
                    })
                    .collect(),
                Err(_) => vec![],
            };
        // Grape's path params never match an empty segment (`/discussions//notes`): the
        // request falls through to the catch-all route.
        if path_params.iter().any(|(_, v)| v.is_empty()) {
            return Err(Error::Body(404, serde_json::json!({"error": "404 Not Found"})).into());
        }
        let query = parts.uri.query().unwrap_or("").to_string();
        let mut map = Map::new();
        parse_query(&query, &mut map);
        // Grape's formatter takes `?format=` as the response format before anything else runs:
        // JSON everywhere, plain text too where an API declares `content_type :txt` (of those
        // labrat serves, only `lib/api/repositories.rb`, which then answers Ruby's `inspect`
        // of its entities; labrat answers JSON).
        let full = parts.extensions.get::<OriginalUri>().map(|u| u.0.path().to_string()).unwrap_or_else(|| parts.uri.path().to_string());
        if let Some(f) = map.get("format").filter(|_| full.starts_with("/api/v4/")) {
            let f = match f {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let txt = repositories_api_path(&full);
            if f != "json" && !(txt && f == "txt") {
                return Err(ApiError {
                    status: 406,
                    body: json!({"error": format!("The requested format '{f}' is not supported.")}),
                    headers: vec![],
                });
            }
        }
        let mut files = vec![];
        // Omnibus nginx accepts bodies up to `client_max_body_size 250m`; axum's default (2 MB)
        // would turn a large commit or GraphQL document into a bare 400.
        let bytes = axum::body::to_bytes(body, 250 * 1024 * 1024)
            .await
            .map_err(|_| ApiError::from(Error::BadRequest(None)))?;
        // Rack leaves the body of a HEAD request unread.
        if !bytes.is_empty() && parts.method != Method::HEAD {
            let ctype = parts
                .headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if ctype.starts_with("application/json") {
                match serde_json::from_slice::<Value>(&bytes) {
                    Ok(Value::Object(o)) => map.extend(o),
                    // Rails puts non-object JSON bodies under `_json` (batched GraphQL).
                    Ok(other) => {
                        map.insert("_json".into(), other);
                    }
                    // Workhorse stores the body of a file write for Rails to read itself.
                    Err(_) if files_write(&parts.method, &full) => {}
                    Err(_) => {
                        return Err(ApiError {
                            status: 400,
                            body: json!({"error": "The provided content-type 'application/json' is not supported."}),
                            headers: vec![],
                        });
                    }
                }
            } else if ctype.starts_with("multipart/form-data") {
                files = crate::params::parse_multipart(ctype, &bytes, &mut map);
            } else {
                parse_query(&String::from_utf8_lossy(&bytes), &mut map);
            }
        }
        for (k, v) in &path_params {
            map.insert(k.clone(), Value::String(v.clone()));
        }
        let params = Params { map };
        let mut r = Req {
            app: app.clone(),
            method: parts.method.clone(),
            path: parts
                .extensions
                .get::<OriginalUri>()
                .map(|u| u.0.path().to_string())
                .unwrap_or_else(|| parts.uri.path().to_string()),
            query,
            headers: parts.headers.clone(),
            params,
            path_params,
            files,
            user: None,
            token: None,
            oauth: None,
            auth_error: None,
            body: if files_write(&parts.method, &full) { bytes.to_vec() } else { vec![] },
        };
        if let Some(crate::demo::InternalUser(id)) = parts.extensions.get::<crate::demo::InternalUser>() {
            // A request labrat makes to itself (demo data), acting as this user. Outside clients
            // can't set request extensions.
            let id = *id;
            r.user = app.db.read(|c| User::find(c, id))?;
            return Ok(r);
        }
        if let Err(e) = r.authenticate() {
            // GraphQL answers a token that doesn't sign anyone in itself:
            // `GraphqlController#authorize_access_api!` (401 `Invalid token`).
            if r.path == "/api/graphql" {
                r.user = None;
                r.token = None;
                r.oauth = None;
                r.auth_error = Some(e);
                return Ok(r);
            }
            return Err(e);
        }
        Ok(r)
    }
}

impl Req {
    fn authenticate(&mut self) -> Result<(), ApiError> {
        let Some((value, oauth_ok)) = token_from_request(&self.headers, &self.params) else {
            if self.params.str("sudo").is_some() || self.headers.contains_key("sudo") {
                return Err(Error::Unauthorized(None).into());
            }
            // The web UI's session, as GitLab's API accepts its own web session (writes need
            // the CSRF token; without it the request is anonymous).
            self.user = crate::web::session_user(&self.app, &self.method, &self.headers);
            return Ok(());
        };
        let app = self.app.clone();
        if oauth_ok && app.db.read(|c| tokens::find_by_value(c, &value))?.is_none() {
            return self.authenticate_oauth(&value);
        }
        let (user, token) = app.db.tx(|c| {
            let Some(token) = tokens::find_by_value(c, &value)? else {
                return Ok::<_, Error>((None, None));
            };
            let mut user = User::find(c, token.user_id)?;
            // Expiry is judged here, on the database's clock (tests move it), not after the
            // transaction on the bare system clock.
            let expired = token.expired();
            if token.active() {
                tokens::touch(c, &token)?;
                if let Some(u) = &user
                    && u.active() {
                        labrat_core::services::users::touch_activity(c, u)?;
                        user = User::find(c, u.id)?;
                    }
            }
            Ok((user, Some((token, expired))))
        })?;
        let (Some(user), Some((token, expired))) = (user, token) else {
            return Err(Error::Unauthorized(None).into());
        };
        if token.revoked {
            return Err(oauth_error(
                401,
                "invalid_token",
                "Token was revoked. You have to re-authorize from the user.",
            ));
        }
        if expired {
            return Err(oauth_error(
                401,
                "invalid_token",
                "Token is expired. You can either do re-authorization or token refresh.",
            ));
        }
        self.check_user_state(&user)?;
        if let Err(e) = self.check_scopes(&|s| token.has_scope(s)) {
            return self.scope_failure(e);
        }
        self.user = Some(user);
        self.token = Some(token);
        self.sudo()?;
        Ok(())
    }

    /// An OAuth access token (`validate_and_save_access_token!`): revoked and expired tokens
    /// are told apart; then the same scope rules as personal access tokens.
    fn authenticate_oauth(&mut self, value: &str) -> Result<(), ApiError> {
        use labrat_core::services::oauth::AccessToken;
        let app = self.app.clone();
        let found = app.db.tx(|c| {
            let Some(t) = AccessToken::by_token(c, value)? else { return Ok::<_, Error>(None) };
            let user = match t.resource_owner_id {
                Some(id) => User::find(c, id)?,
                None => None,
            };
            let now = labrat_core::time::now();
            if t.accessible(now)
                && let Some(u) = &user
                && u.active()
            {
                labrat_core::services::users::touch_activity(c, u)?;
            }
            Ok(Some((t, user, now)))
        })?;
        let Some((t, user, now)) = found else {
            return Err(Error::Unauthorized(None).into());
        };
        if t.revoked(now) {
            return Err(oauth_error(401, "invalid_token", "Token was revoked. You have to re-authorize from the user."));
        }
        if t.expired(now) {
            return Err(oauth_error(401, "invalid_token", "Token is expired. You can either do re-authorization or token refresh."));
        }
        let Some(user) = user else {
            return Err(Error::Unauthorized(None).into());
        };
        self.check_user_state(&user)?;
        if let Err(e) = self.check_scopes(&|s| t.has_scope(s)) {
            return self.scope_failure(e);
        }
        self.user = app.db.read(|c| User::find(c, user.id))?.or(Some(user));
        self.oauth = Some(t);
        self.sudo()?;
        Ok(())
    }

    /// A token without the scope: refused, except that GraphQL answers it itself (401
    /// `Invalid token`).
    fn scope_failure(&mut self, e: ApiError) -> Result<(), ApiError> {
        if self.path == "/api/graphql" {
            self.auth_error = Some(e);
            return Ok(());
        }
        Err(e)
    }

    fn check_user_state(&self, user: &User) -> Result<(), ApiError> {
        match user.state.as_str() {
            "active" => {}
            "blocked" | "ldap_blocked" => {
                return Err(Error::Forbidden(Some("Your account has been blocked.".into())).into());
            }
            "blocked_pending_approval" => {
                return Err(Error::Forbidden(Some(
                    "Your account is pending approval from your administrator and hence blocked."
                        .into(),
                ))
                .into());
            }
            "deactivated" => {
                return Err(Error::Forbidden(Some(format!(
                    "Your account has been deactivated by your administrator. Please log back in from a web browser to reactivate your account at {}",
                    self.app.config.external_url
                )))
                .into());
            }
            _ => return Err(Error::Unauthorized(None).into()),
        }
        Ok(())
    }

    /// API-wide scope rules: `api` allows everything, `read_api` allows reads; some API
    /// classes register extra scopes (e.g. `read_user` on the users API).
    fn check_scopes(&self, has: &dyn Fn(&str) -> bool) -> Result<(), ApiError> {
        let read = self.method == Method::GET || self.method == Method::HEAD;
        let p = self.path.trim_start_matches("/api/v4");
        if p == "/personal_access_tokens/self" || p.starts_with("/personal_access_tokens/self/") {
            return Ok(());
        }
        // GraphQL takes `api` and `read_api` tokens (`GraphqlController#authorize_access_api!`).
        if self.path == "/api/graphql" {
            return if has("api") || has("read_api") { Ok(()) } else { Err(Error::Unauthorized(None).into()) };
        }
        let users_api =
            p == "/user" || p.starts_with("/user/") || p == "/users" || p.starts_with("/users/");
        let ai_api = users_api
            || p == "/projects"
            || p.starts_with("/projects/")
            || p == "/groups"
            || p.starts_with("/groups/");
        // `API::Metadata` and `API::Version`; `API::Events`; `API::Files`.
        let meta_api = p == "/version" || p == "/metadata";
        let events_api = p == "/events" || (p.starts_with("/projects/") && p.ends_with("/events") && p.matches('/').count() == 3);
        let files_api = p.starts_with("/projects/") && p.contains("/repository/files/");
        if has("api") || (read && has("read_api")) {
            return Ok(());
        }
        if (users_api || meta_api || events_api) && read && has("read_user") {
            return Ok(());
        }
        if files_api && read && has("read_repository") {
            return Ok(());
        }
        // Registered scopes in registration order: the endpoint class first, then API::API's.
        let generic_members = p.contains("/members") || p.starts_with("/personal_access_tokens");
        let scopes = if meta_api {
            "read_user ai_features api read_api"
        } else if events_api {
            "read_user api read_api"
        } else if files_api {
            "read_repository ai_workflows api read_api"
        } else if users_api {
            "read_user ai_workflows api read_api"
        } else if ai_api && !generic_members {
            "ai_workflows api read_api"
        } else {
            "api read_api"
        };
        let mut body = Map::new();
        body.insert("error".into(), json!("insufficient_scope"));
        body.insert(
            "error_description".into(),
            json!("The request requires higher privileges than provided by the access token."),
        );
        body.insert("scope".into(), json!(scopes));
        Err(ApiError {
            status: 403,
            body: Value::Object(body),
            headers: vec![],
        })
    }

    fn sudo(&mut self) -> Result<(), ApiError> {
        let ident = self.params.str("sudo").or_else(|| {
            self.headers
                .get("sudo")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        });
        let Some(ident) = ident else { return Ok(()) };
        let user = self.user.as_ref().unwrap();
        if !user.admin {
            return Err(Error::Forbidden(Some("Must be admin to use sudo".into())).into());
        }
        let sudo_scope = match (&self.token, &self.oauth) {
            (Some(t), _) => t.has_scope("sudo"),
            (None, Some(t)) => t.has_scope("sudo"),
            _ => false,
        };
        if !sudo_scope {
            let mut body = Map::new();
            body.insert("error".into(), json!("insufficient_scope"));
            body.insert(
                "error_description".into(),
                json!("The request requires higher privileges than provided by the access token."),
            );
            body.insert("scope".into(), json!("sudo"));
            return Err(ApiError {
                status: 403,
                body: Value::Object(body),
                headers: vec![],
            });
        }
        let found = self.app.db.read(|c| match ident.parse::<i64>() {
            Ok(id) => User::find(c, id),
            Err(_) => User::find_by_username(c, &ident),
        })?;
        match found {
            Some(u) => {
                self.user = Some(u);
                Ok(())
            }
            None => Err(Error::Api(
                404,
                json!(format!("404 User with ID or username '{ident}' Not Found")),
            )
            .into()),
        }
    }
}

/// Whether `path` (`/api/v4/...`) is one of `lib/api/repositories.rb`'s routes.
fn repositories_api_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/v4/projects/") else { return false };
    let Some((_, rest)) = rest.split_once("/repository/") else { return false };
    let first = rest.split('/').next().unwrap_or("");
    let first = first.split('.').next().unwrap_or("");
    matches!(first, "tree" | "blobs" | "archive" | "compare" | "health" | "contributors" | "merge_base" | "changelog")
}

/// `POST` and `PUT /projects/:id/repository/files/:file_path`, whose body Rails reads from
/// the file Workhorse saved it to (`file_params_from_body_upload`).
pub fn files_write(method: &Method, path: &str) -> bool {
    (*method == Method::POST || *method == Method::PUT)
        && path.strip_prefix("/api/v4/projects/").and_then(|r| r.split_once("/repository/files/")).is_some_and(|(_, f)| !f.is_empty() && !f.contains('/'))
}

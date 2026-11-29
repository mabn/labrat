//! GitLab as an OAuth 2 provider: Doorkeeper as `config/initializers/doorkeeper.rb` sets it up
//! (authorization code with PKCE, refresh tokens, password, client credentials and device
//! code grants; access tokens live two hours; secrets are stored hashed).
//!
//! Applications belong to the instance (`owner_type` NULL), a user or a group. Access tokens
//! and their refresh tokens share one row, as in Doorkeeper's `oauth_access_tokens`.

use crate::model::User;
use crate::{Error, Result, time};
use rand::RngExt;
use rusqlite::{Connection, OptionalExtension, Row, params};
use sha2::{Digest, Sha256};

/// `Doorkeeper.configuration.scopes`: the default scopes, then the optional ones, as
/// discovery lists them (`scopes_supported`).
pub const SERVER_SCOPES: &[&str] = &[
    "api",
    "read_api",
    "read_user",
    "create_runner",
    "manage_runner",
    "k8s_proxy",
    "self_rotate",
    "mcp",
    "mcp_orbit",
    "read_repository",
    "write_repository",
    "read_virtual_registry",
    "write_virtual_registry",
    "read_observability",
    "write_observability",
    "ai_features",
    "sudo",
    "admin_mode",
    "read_service_ping",
    "openid",
    "profile",
    "email",
    "ai_workflows",
    "user:*",
];

/// `Gitlab::Auth::DEFAULT_SCOPES`: what a request without `scope` gets.
pub const DEFAULT_SCOPES: &[&str] = &["api"];

/// `access_token_expires_in 7200`.
pub const ACCESS_TOKEN_TTL_S: i64 = 7200;
/// Doorkeeper's `authorization_code_expires_in` default.
pub const GRANT_TTL_S: i64 = 600;
/// The device authorization grant's defaults: codes live five minutes, devices poll every 5 s.
pub const DEVICE_CODE_TTL_S: i64 = 300;
pub const DEVICE_POLL_INTERVAL_S: i64 = 5;
/// `oidc_provider.openid_id_token_expire_in_seconds`.
pub const ID_TOKEN_TTL_S: i64 = 120;

pub fn digest(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

/// Doorkeeper's `default_generator_method :hex`: 32 random bytes as hex.
pub fn generate_hex() -> String {
    hex::encode(rand::random::<[u8; 32]>())
}

/// `Gitlab::DoorkeeperSecretStoring::Token::UniqueApplicationToken`.
pub fn generate_secret() -> String {
    format!("gloas-{}", generate_hex())
}

/// A device flow user code: eight characters a person can type.
fn generate_user_code() -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut rng = rand::rng();
    (0..8).map(|_| CHARS[rng.random_range(0..CHARS.len())] as char).collect()
}

/// `Doorkeeper::OAuth::Scopes.from_string`: whitespace-separated, without repeats.
pub fn scopes_from_string(s: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for p in s.split_whitespace() {
        if !out.iter().any(|x| x == p) {
            out.push(p.to_string());
        }
    }
    out
}

/// `ScopeChecker.valid?`: present, no tabs or newlines, and all within the allowed scopes
/// (the application's, or the server's when the application has none).
pub fn scopes_valid(scope_str: &str, app_scopes: &[String]) -> bool {
    if scope_str.trim().is_empty() || scope_str.contains(['\n', '\r', '\t']) {
        return false;
    }
    let wanted = scopes_from_string(scope_str);
    wanted.iter().all(|w| {
        if app_scopes.is_empty() {
            SERVER_SCOPES.contains(&w.as_str()) || dynamic_user_scope(w)
        } else {
            app_scopes.iter().any(|a| a == w || (a == "user:*" && dynamic_user_scope(w)))
        }
    })
}

/// `enable_dynamic_scopes`: `user:<id>` matches `user:*`.
fn dynamic_user_scope(s: &str) -> bool {
    s.strip_prefix("user:").is_some_and(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()))
}

/// The default scopes allowed for an application (`default_scopes.allowed(client_scopes)`).
pub fn default_scopes_for(app_scopes: &[String]) -> Vec<String> {
    if app_scopes.is_empty() {
        return DEFAULT_SCOPES.iter().map(|s| s.to_string()).collect();
    }
    DEFAULT_SCOPES.iter().filter(|d| app_scopes.iter().any(|a| a == *d)).map(|s| s.to_string()).collect()
}

// --- URIs -------------------------------------------------------------------------------

/// The parts of a URI as Ruby's `URI.parse` sees them, for the cases Doorkeeper checks.
#[derive(Debug, Clone, PartialEq)]
pub struct Uri {
    pub scheme: Option<String>,
    pub host: Option<String>,
    pub port: Option<String>,
    pub userinfo: Option<String>,
    pub path: String,
    pub opaque: Option<String>,
    pub query: Option<String>,
    pub fragment: Option<String>,
}

/// Characters `URI::RFC3986_Parser` rejects.
fn invalid_uri_chars(s: &str) -> bool {
    s.chars().any(|c| c.is_whitespace() || c.is_control() || "<>\"{}|\\^`".contains(c) || !c.is_ascii())
}

pub fn parse_uri(s: &str) -> Option<Uri> {
    if invalid_uri_chars(s) {
        return None;
    }
    let (rest, fragment) = match s.split_once('#') {
        Some((a, f)) => (a, Some(f.to_string())),
        None => (s, None),
    };
    if fragment.as_ref().is_some_and(|f| f.contains('#')) {
        return None;
    }
    let scheme_end = rest.find(':').filter(|&i| {
        let sch = &rest[..i];
        !sch.is_empty() && sch.chars().next().unwrap().is_ascii_alphabetic() && sch.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    });
    let (scheme, after) = match scheme_end {
        Some(i) => (Some(rest[..i].to_ascii_lowercase()), &rest[i + 1..]),
        None => (None, rest),
    };
    let (body, query) = match after.split_once('?') {
        Some((b, q)) => (b, Some(q.to_string())),
        None => (after, None),
    };
    let mut uri = Uri { scheme: scheme.clone(), host: None, port: None, userinfo: None, path: String::new(), opaque: None, query, fragment };
    if let Some(auth_and_path) = body.strip_prefix("//") {
        let (authority, path) = match auth_and_path.find('/') {
            Some(i) => (&auth_and_path[..i], &auth_and_path[i..]),
            None => (auth_and_path, ""),
        };
        let hostport = match authority.rsplit_once('@') {
            Some((u, h)) => {
                uri.userinfo = Some(u.to_string());
                h
            }
            None => authority,
        };
        let (host, port) = if hostport.starts_with('[') {
            match hostport.find(']') {
                Some(i) => (&hostport[..=i], hostport[i + 1..].strip_prefix(':')),
                None => return None,
            }
        } else {
            match hostport.rsplit_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (hostport, None),
            }
        };
        if let Some(p) = port
            && !p.chars().all(|c| c.is_ascii_digit())
        {
            return None;
        }
        uri.host = Some(host.to_ascii_lowercase()).filter(|h| !h.is_empty());
        uri.port = port.filter(|p| !p.is_empty()).map(str::to_string);
        uri.path = path.to_string();
    } else if scheme.is_some() && !body.is_empty() && !body.starts_with('/') {
        // `mailto:x`, `javascript:...`: everything after the scheme is opaque.
        uri.opaque = Some(body.to_string());
        if uri.query.is_some() {
            uri.opaque = Some(format!("{body}?{}", uri.query.take().unwrap()));
        }
    } else {
        uri.path = body.to_string();
    }
    Some(uri)
}

/// `Doorkeeper::RedirectUriValidator` on an application's `redirect_uri`; the messages of
/// `doorkeeper.en.yml`, without repeats.
pub fn validate_redirect_uris(value: &str) -> Vec<String> {
    let mut errs: Vec<String> = vec![];
    let mut add = |m: &str| {
        if !errs.iter().any(|e| e == m) {
            errs.push(m.to_string());
        }
    };
    if value.trim().is_empty() {
        add("can't be blank");
        return errs;
    }
    for val in value.split_whitespace() {
        if val == "urn:ietf:wg:oauth:2.0:oob" || val == "urn:ietf:wg:oauth:2.0:oob:auto" {
            continue;
        }
        let Some(uri) = parse_uri(val) else {
            add("must be a valid URI.");
            break;
        };
        let scheme = uri.scheme.as_deref().unwrap_or("");
        if ["data", "vbscript", "javascript"].contains(&scheme) {
            add("is forbidden by the server.");
        }
        if uri.fragment.is_some() {
            add("cannot contain a fragment.");
        }
        if uri.opaque.is_some() || scheme == "localhost" {
            add("must specify a scheme.");
        }
        if uri.scheme.is_none() && uri.host.is_none() {
            add("must be an absolute URI.");
        }
        if (scheme == "http" || scheme == "https") && uri.host.is_none() {
            add("must be a valid URI.");
        }
    }
    errs
}

/// `URIChecker.valid?`: a usable redirect target.
fn uri_valid(url: &str) -> bool {
    let Some(u) = parse_uri(url) else { return false };
    let scheme = u.scheme.as_deref().unwrap_or("");
    !scheme.is_empty() && scheme != "localhost" && !((scheme == "http" || scheme == "https") && u.host.is_none()) && u.fragment.is_none() && u.opaque.is_none()
}

fn loopback(host: Option<&str>) -> bool {
    match host {
        Some(h) => {
            let h = h.trim_start_matches('[').trim_end_matches(']');
            h.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
        }
        None => false,
    }
}

/// `URIChecker.matches?`: equal apart from the query (unless the registered URI has one) and
/// the port of loopback addresses.
fn uri_matches(url: &str, registered: &str) -> bool {
    let (Some(mut a), Some(mut b)) = (parse_uri(url), parse_uri(registered)) else { return false };
    if let Some(bq) = b.query.take() {
        let sorted = |q: &str| {
            let mut v: Vec<&str> = q.split('&').collect();
            v.sort();
            v.join("&")
        };
        let ok = match &a.query {
            Some(aq) => (aq.is_empty() && bq.is_empty()) || sorted(aq) == sorted(&bq),
            None => bq.is_empty(),
        };
        if !ok {
            return false;
        }
    }
    if loopback(a.host.as_deref()) && loopback(b.host.as_deref()) {
        a.port = None;
        b.port = None;
    }
    a.query = None;
    let norm_port = |u: &mut Uri| {
        if (u.scheme.as_deref() == Some("http") && u.port.as_deref() == Some("80")) || (u.scheme.as_deref() == Some("https") && u.port.as_deref() == Some("443")) {
            u.port = None;
        }
    };
    norm_port(&mut a);
    norm_port(&mut b);
    a == b
}

/// `URIChecker.valid_for_authorization?`.
pub fn redirect_uri_allowed(url: &str, registered: &str) -> bool {
    !url.is_empty() && uri_valid(url) && registered.split_whitespace().any(|r| uri_matches(url, r))
}

/// `URIBuilder.uri_with_query`: the URL with `params` merged into its query (blank values
/// left out), encoded as Rack does.
pub fn uri_with_query(url: &str, params: &[(&str, &str)]) -> String {
    let (base, fragment) = match url.split_once('#') {
        Some((a, f)) => (a, Some(f)),
        None => (url, None),
    };
    let (path, query) = match base.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (base, None),
    };
    let mut pairs: Vec<(String, String)> = query.map(|q| url::form_urlencoded::parse(q.as_bytes()).into_owned().collect()).unwrap_or_default();
    for (k, v) in params {
        match pairs.iter_mut().find(|(n, _)| n == k) {
            Some(p) => p.1 = v.to_string(),
            None => pairs.push((k.to_string(), v.to_string())),
        }
    }
    pairs.retain(|(_, v)| !v.is_empty());
    let q = pairs.iter().map(|(k, v)| format!("{}={}", rack_escape(k), rack_escape(v))).collect::<Vec<_>>().join("&");
    let mut out = path.to_string();
    if !q.is_empty() {
        out.push('?');
        out.push_str(&q);
    }
    if let Some(f) = fragment {
        out.push('#');
        out.push_str(f);
    }
    out
}

/// `Rack::Utils.escape` (`URI.encode_www_form_component`).
pub fn rack_escape(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// --- Applications -----------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Application {
    pub id: i64,
    pub name: String,
    pub uid: String,
    pub secret_digest: String,
    pub redirect_uri: String,
    pub scopes: Vec<String>,
    /// `User`, `Group` or none (an instance application).
    pub owner_type: Option<String>,
    pub owner_id: Option<i64>,
    pub trusted: bool,
    pub confidential: bool,
    pub device_code_enabled: bool,
    pub dynamic: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

const APP_COLUMNS: &str = "id, name, uid, secret_digest, redirect_uri, scopes, owner_type, owner_id, trusted, confidential, device_code_enabled, dynamic, created_at, updated_at";

impl Application {
    fn from_row(r: &Row) -> rusqlite::Result<Application> {
        let scopes: String = r.get(5)?;
        Ok(Application {
            id: r.get(0)?,
            name: r.get(1)?,
            uid: r.get(2)?,
            secret_digest: r.get(3)?,
            redirect_uri: r.get(4)?,
            scopes: scopes_from_string(&scopes),
            owner_type: r.get(6)?,
            owner_id: r.get(7)?,
            trusted: r.get(8)?,
            confidential: r.get(9)?,
            device_code_enabled: r.get(10)?,
            dynamic: r.get(11)?,
            created_at: r.get(12)?,
            updated_at: r.get(13)?,
        })
    }

    pub fn find(c: &Connection, id: i64) -> Result<Option<Application>> {
        Ok(c.query_row(&format!("SELECT {APP_COLUMNS} FROM oauth_applications WHERE id = ?1"), [id], Self::from_row).optional()?)
    }

    pub fn by_uid(c: &Connection, uid: &str) -> Result<Option<Application>> {
        Ok(c.query_row(&format!("SELECT {APP_COLUMNS} FROM oauth_applications WHERE uid = ?1"), [uid], Self::from_row).optional()?)
    }

    /// `Application.by_uid_and_secret`: a public application needs no secret; a confidential
    /// one needs the right one.
    pub fn authenticate(c: &Connection, uid: &str, secret: Option<&str>) -> Result<Option<Application>> {
        let Some(app) = Self::by_uid(c, uid)? else { return Ok(None) };
        let secret = secret.unwrap_or("");
        if secret.is_empty() {
            return Ok((!app.confidential).then_some(app));
        }
        Ok((digest(secret) == app.secret_digest).then_some(app))
    }

    pub fn list(c: &Connection, owner_type: Option<&str>, owner_id: Option<i64>) -> Result<Vec<Application>> {
        let mut st = match owner_type {
            None => c.prepare(&format!("SELECT {APP_COLUMNS} FROM oauth_applications WHERE owner_type IS NULL ORDER BY id"))?,
            Some(_) => c.prepare(&format!("SELECT {APP_COLUMNS} FROM oauth_applications WHERE owner_type = ?1 AND owner_id = ?2 ORDER BY id"))?,
        };
        let rows = match owner_type {
            None => st.query_map([], Self::from_row)?.collect::<rusqlite::Result<Vec<_>>>()?,
            Some(t) => st.query_map(params![t, owner_id], Self::from_row)?.collect::<rusqlite::Result<Vec<_>>>()?,
        };
        Ok(rows)
    }

    pub fn scope_string(&self) -> String {
        self.scopes.join(" ")
    }
}

pub struct NewApplication<'a> {
    pub name: &'a str,
    pub redirect_uri: &'a str,
    pub scopes: &'a str,
    pub confidential: bool,
    pub trusted: bool,
    pub device_code_enabled: bool,
    pub dynamic: bool,
    pub owner: Option<(&'a str, i64)>,
}

/// The model validations of `Authn::OauthApplication`, by attribute.
pub fn validate(name: &str, redirect_uri: &str, scopes: &str) -> Vec<(String, String)> {
    let mut errs = vec![];
    if name.trim().is_empty() {
        errs.push(("name".to_string(), "can't be blank".to_string()));
    }
    for e in validate_redirect_uris(redirect_uri) {
        errs.push(("redirect_uri".to_string(), e));
    }
    let wanted = scopes_from_string(scopes);
    if wanted.iter().any(|s| !SERVER_SCOPES.contains(&s.as_str())) {
        errs.push(("scopes".to_string(), "doesn't match configured on the server.".to_string()));
    }
    errs
}

/// Creates an application; returns it with its secret (shown once).
pub fn create(c: &Connection, new: NewApplication) -> Result<(Application, String)> {
    let errs = validate(new.name, new.redirect_uri, new.scopes);
    if !errs.is_empty() {
        return Err(Error::Validation(errs));
    }
    let secret = generate_secret();
    let now = time::now();
    c.execute(
        "INSERT INTO oauth_applications (name, uid, secret_digest, redirect_uri, scopes, owner_type, owner_id, trusted, confidential, device_code_enabled, dynamic, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)",
        params![
            new.name,
            generate_hex(),
            digest(&secret),
            new.redirect_uri,
            scopes_from_string(new.scopes).join(" "),
            new.owner.map(|o| o.0),
            new.owner.map(|o| o.1),
            new.trusted,
            new.confidential,
            new.device_code_enabled,
            new.dynamic,
            now
        ],
    )?;
    let app = Application::find(c, c.last_insert_rowid())?.expect("just inserted");
    Ok((app, secret))
}

pub struct AppUpdate<'a> {
    pub name: &'a str,
    pub redirect_uri: &'a str,
    pub scopes: &'a str,
    pub confidential: bool,
    pub trusted: bool,
    pub device_code_enabled: bool,
}

pub fn update(c: &Connection, app: &Application, u: AppUpdate) -> Result<Application> {
    let errs = validate(u.name, u.redirect_uri, u.scopes);
    if !errs.is_empty() {
        return Err(Error::Validation(errs));
    }
    c.execute(
        "UPDATE oauth_applications SET name = ?1, redirect_uri = ?2, scopes = ?3, confidential = ?4, trusted = ?5, device_code_enabled = ?6, updated_at = ?7 WHERE id = ?8",
        params![u.name, u.redirect_uri, scopes_from_string(u.scopes).join(" "), u.confidential, u.trusted, u.device_code_enabled, time::now(), app.id],
    )?;
    Ok(Application::find(c, app.id)?.expect("exists"))
}

/// `renew_secret`: a new secret; tokens already issued keep working.
pub fn renew_secret(c: &Connection, app: &Application) -> Result<String> {
    let secret = generate_secret();
    c.execute("UPDATE oauth_applications SET secret_digest = ?1, updated_at = ?2 WHERE id = ?3", params![digest(&secret), time::now(), app.id])?;
    Ok(secret)
}

/// Deletes an application with its grants and tokens (`dependent: :delete_all`).
pub fn destroy(c: &Connection, app: &Application) -> Result<()> {
    c.execute("DELETE FROM oauth_access_tokens WHERE application_id = ?1", [app.id])?;
    c.execute("DELETE FROM oauth_access_grants WHERE application_id = ?1", [app.id])?;
    c.execute("DELETE FROM oauth_device_grants WHERE application_id = ?1", [app.id])?;
    c.execute("DELETE FROM oauth_applications WHERE id = ?1", [app.id])?;
    Ok(())
}

// --- Authorization grants (codes) -------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Grant {
    pub id: i64,
    pub application_id: i64,
    pub resource_owner_id: i64,
    pub redirect_uri: String,
    pub scopes: Vec<String>,
    pub created_at: i64,
    pub revoked_at: Option<i64>,
    pub code_challenge: Option<String>,
    pub code_challenge_method: Option<String>,
    pub nonce: Option<String>,
}

impl Grant {
    fn from_row(r: &Row) -> rusqlite::Result<Grant> {
        let scopes: String = r.get(4)?;
        Ok(Grant {
            id: r.get(0)?,
            application_id: r.get(1)?,
            resource_owner_id: r.get(2)?,
            redirect_uri: r.get(3)?,
            scopes: scopes_from_string(&scopes),
            created_at: r.get(5)?,
            revoked_at: r.get(6)?,
            code_challenge: r.get(7)?,
            code_challenge_method: r.get(8)?,
            nonce: r.get(9)?,
        })
    }

    pub fn by_code(c: &Connection, code: &str) -> Result<Option<Grant>> {
        Ok(c
            .query_row(
                "SELECT id, application_id, resource_owner_id, redirect_uri, scopes, created_at, revoked_at, code_challenge, code_challenge_method, nonce FROM oauth_access_grants WHERE token_digest = ?1",
                [digest(code)],
                Self::from_row,
            )
            .optional()?)
    }

    /// Unrevoked and unexpired at `now` (labrat's clock: `time::now()` inside a database
    /// closure).
    pub fn accessible(&self, now: i64) -> bool {
        self.revoked_at.is_none() && now < self.created_at + GRANT_TTL_S * 1000
    }
}

pub struct NewGrant<'a> {
    pub app: &'a Application,
    pub user: &'a User,
    pub redirect_uri: &'a str,
    pub scopes: &'a str,
    pub code_challenge: Option<&'a str>,
    pub code_challenge_method: Option<&'a str>,
    pub nonce: Option<&'a str>,
}

/// Issues an authorization code.
pub fn create_grant(c: &Connection, g: NewGrant) -> Result<String> {
    let code = generate_hex();
    c.execute(
        "INSERT INTO oauth_access_grants (application_id, resource_owner_id, token_digest, redirect_uri, scopes, created_at, code_challenge, code_challenge_method, nonce)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            g.app.id,
            g.user.id,
            digest(&code),
            g.redirect_uri,
            scopes_from_string(g.scopes).join(" "),
            time::now(),
            g.code_challenge.filter(|s| !s.is_empty()),
            g.code_challenge_method.filter(|s| !s.is_empty()),
            g.nonce.filter(|s| !s.is_empty())
        ],
    )?;
    Ok(code)
}

pub fn revoke_grant(c: &Connection, g: &Grant) -> Result<()> {
    c.execute("UPDATE oauth_access_grants SET revoked_at = ?1 WHERE id = ?2", params![time::now(), g.id])?;
    Ok(())
}

// --- Access tokens ----------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct AccessToken {
    pub id: i64,
    pub application_id: Option<i64>,
    pub resource_owner_id: Option<i64>,
    pub scopes: Vec<String>,
    pub expires_in: Option<i64>,
    pub created_at: i64,
    pub revoked_at: Option<i64>,
    pub has_refresh: bool,
}

const TOKEN_COLUMNS: &str = "id, application_id, resource_owner_id, scopes, expires_in, created_at, revoked_at, refresh_digest IS NOT NULL";

impl AccessToken {
    fn from_row(r: &Row) -> rusqlite::Result<AccessToken> {
        let scopes: String = r.get(3)?;
        Ok(AccessToken {
            id: r.get(0)?,
            application_id: r.get(1)?,
            resource_owner_id: r.get(2)?,
            scopes: scopes_from_string(&scopes),
            expires_in: r.get(4)?,
            created_at: r.get(5)?,
            revoked_at: r.get(6)?,
            has_refresh: r.get(7)?,
        })
    }

    pub fn find(c: &Connection, id: i64) -> Result<Option<AccessToken>> {
        Ok(c.query_row(&format!("SELECT {TOKEN_COLUMNS} FROM oauth_access_tokens WHERE id = ?1"), [id], Self::from_row).optional()?)
    }

    pub fn by_token(c: &Connection, value: &str) -> Result<Option<AccessToken>> {
        Ok(c.query_row(&format!("SELECT {TOKEN_COLUMNS} FROM oauth_access_tokens WHERE token_digest = ?1"), [digest(value)], Self::from_row).optional()?)
    }

    pub fn by_refresh(c: &Connection, value: &str) -> Result<Option<AccessToken>> {
        Ok(c.query_row(&format!("SELECT {TOKEN_COLUMNS} FROM oauth_access_tokens WHERE refresh_digest = ?1"), [digest(value)], Self::from_row).optional()?)
    }

    // Times are labrat's clock (`time::now()` inside a database closure).

    pub fn revoked(&self, now: i64) -> bool {
        self.revoked_at.is_some_and(|t| t <= now)
    }

    pub fn expired(&self, now: i64) -> bool {
        self.expires_in.is_some_and(|e| now >= self.created_at + e * 1000)
    }

    pub fn accessible(&self, now: i64) -> bool {
        !self.revoked(now) && !self.expired(now)
    }

    /// Seconds left (`expires_in_seconds`), never below zero.
    pub fn expires_in_seconds(&self, now: i64) -> Option<i64> {
        self.expires_in.map(|e| ((self.created_at + e * 1000 - now) as f64 / 1000.0).round().max(0.0) as i64)
    }

    pub fn has_scope(&self, s: &str) -> bool {
        self.scopes.iter().any(|x| x == s)
    }

    pub fn scope_string(&self) -> String {
        self.scopes.join(" ")
    }
}

/// A new access token (with a refresh token) and its secret values.
pub struct Issued {
    pub token: AccessToken,
    pub access_token: String,
    pub refresh_token: Option<String>,
}

pub fn create_token(c: &Connection, app_id: Option<i64>, user_id: Option<i64>, scopes: &[String], refresh: bool) -> Result<Issued> {
    let access = generate_hex();
    let refresh_value = refresh.then(generate_hex);
    c.execute(
        "INSERT INTO oauth_access_tokens (application_id, resource_owner_id, token_digest, refresh_digest, scopes, expires_in, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![app_id, user_id, digest(&access), refresh_value.as_deref().map(digest), scopes.join(" "), ACCESS_TOKEN_TTL_S, time::now()],
    )?;
    let token = AccessToken::find(c, c.last_insert_rowid())?.expect("just inserted");
    Ok(Issued { token, access_token: access, refresh_token: refresh_value })
}

pub fn revoke_token(c: &Connection, t: &AccessToken) -> Result<()> {
    if t.revoked_at.is_none() {
        c.execute("UPDATE oauth_access_tokens SET revoked_at = ?1 WHERE id = ?2", params![time::now(), t.id])?;
    }
    Ok(())
}

/// Revokes every token of `user` for `app` (User settings > Applications > Revoke).
pub fn revoke_all_for(c: &Connection, app_id: i64, user_id: i64) -> Result<()> {
    c.execute(
        "UPDATE oauth_access_tokens SET revoked_at = ?1 WHERE application_id = ?2 AND resource_owner_id = ?3 AND revoked_at IS NULL",
        params![time::now(), app_id, user_id],
    )?;
    c.execute(
        "UPDATE oauth_access_grants SET revoked_at = ?1 WHERE application_id = ?2 AND resource_owner_id = ?3 AND revoked_at IS NULL",
        params![time::now(), app_id, user_id],
    )?;
    Ok(())
}

/// Whether `user` holds an accessible token from `app` with exactly these scopes
/// (`matching_token?`, which lets a confidential application skip the consent page).
pub fn matching_token(c: &Connection, app_id: i64, user_id: i64, scopes: &[String]) -> Result<bool> {
    let mut st = c.prepare(&format!("SELECT {TOKEN_COLUMNS} FROM oauth_access_tokens WHERE application_id = ?1 AND resource_owner_id = ?2 AND revoked_at IS NULL ORDER BY id DESC"))?;
    let rows = st.query_map(params![app_id, user_id], AccessToken::from_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut want: Vec<&String> = scopes.iter().collect();
    want.sort();
    Ok(rows.iter().any(|t| {
        let mut have: Vec<&String> = t.scopes.iter().collect();
        have.sort();
        have == want
    }))
}

/// The applications `user` has authorized, with when they first did (User settings >
/// Applications > Authorized applications).
pub fn authorized_applications(c: &Connection, user_id: i64) -> Result<Vec<(Application, i64, Vec<String>)>> {
    let mut st = c.prepare(
        "SELECT application_id, MIN(created_at), MAX(id) FROM oauth_access_tokens WHERE resource_owner_id = ?1 AND revoked_at IS NULL AND application_id IS NOT NULL GROUP BY application_id ORDER BY MAX(id) DESC",
    )?;
    let rows = st.query_map([user_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = vec![];
    for (app_id, at, last) in rows {
        if let (Some(app), Some(t)) = (Application::find(c, app_id)?, AccessToken::find(c, last)?) {
            out.push((app, at, t.scopes));
        }
    }
    Ok(out)
}

// --- Device grants ----------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DeviceGrant {
    pub id: i64,
    pub application_id: i64,
    pub resource_owner_id: Option<i64>,
    pub user_code: Option<String>,
    pub scopes: String,
    pub created_at: i64,
    pub last_polling_at: Option<i64>,
}

const DEVICE_COLUMNS: &str = "id, application_id, resource_owner_id, user_code, scopes, created_at, last_polling_at";

impl DeviceGrant {
    fn from_row(r: &Row) -> rusqlite::Result<DeviceGrant> {
        Ok(DeviceGrant {
            id: r.get(0)?,
            application_id: r.get(1)?,
            resource_owner_id: r.get(2)?,
            user_code: r.get(3)?,
            scopes: r.get(4)?,
            created_at: r.get(5)?,
            last_polling_at: r.get(6)?,
        })
    }

    pub fn by_device_code(c: &Connection, code: &str) -> Result<Option<DeviceGrant>> {
        Ok(c.query_row(&format!("SELECT {DEVICE_COLUMNS} FROM oauth_device_grants WHERE device_code_digest = ?1"), [digest(code)], Self::from_row).optional()?)
    }

    pub fn by_user_code(c: &Connection, code: &str) -> Result<Option<DeviceGrant>> {
        Ok(c.query_row(&format!("SELECT {DEVICE_COLUMNS} FROM oauth_device_grants WHERE user_code = ?1"), [code], Self::from_row).optional()?)
    }

    pub fn expired(&self, now: i64) -> bool {
        now >= self.created_at + DEVICE_CODE_TTL_S * 1000
    }
}

/// Issues a device code and its user code.
pub fn create_device_grant(c: &Connection, app: &Application, scopes: &str) -> Result<(String, String)> {
    let device_code = generate_hex();
    let mut user_code = generate_user_code();
    while DeviceGrant::by_user_code(c, &user_code)?.is_some() {
        user_code = generate_user_code();
    }
    c.execute(
        "INSERT INTO oauth_device_grants (application_id, device_code_digest, user_code, scopes, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![app.id, digest(&device_code), user_code, scopes, time::now()],
    )?;
    Ok((device_code, user_code))
}

/// The user confirmed the code: the grant is theirs and the code can't be used again.
pub fn authorize_device(c: &Connection, g: &DeviceGrant, user: &User) -> Result<()> {
    c.execute("UPDATE oauth_device_grants SET user_code = NULL, resource_owner_id = ?1 WHERE id = ?2", params![user.id, g.id])?;
    Ok(())
}

pub fn touch_device_poll(c: &Connection, g: &DeviceGrant) -> Result<()> {
    c.execute("UPDATE oauth_device_grants SET last_polling_at = ?1 WHERE id = ?2", params![time::now(), g.id])?;
    Ok(())
}

pub fn delete_device_grant(c: &Connection, g: &DeviceGrant) -> Result<()> {
    c.execute("DELETE FROM oauth_device_grants WHERE id = ?1", [g.id])?;
    Ok(())
}

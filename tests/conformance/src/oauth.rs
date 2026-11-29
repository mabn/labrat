//! OAuth and other web (non-API) steps: `/oauth/*` endpoints, the authorization and device
//! pages a browser goes through, and applications created through the web forms.
//!
//! - JSON responses are recorded as they are. HTML pages are reduced to what decides the flow
//!   (see [`summarize_html`]): the consent page's form fields, an error page's message, a flash
//!   notice.
//! - Writes made with a session send its CSRF token, as a browser's form does: the one the
//!   last page fetched with that session carried (a page is fetched for it if there is none).
//! - Applications owned by a user or a group, and admin options the applications API doesn't
//!   take (`trusted`, `device_code_enabled`), are created through GitLab's web forms while
//!   recording (unrecorded) and through `/-/labrat/oauth/applications` when replaying.

use crate::{Res, Scenario};
use reqwest::Method;
use serde_json::{Map, Value, json};

/// A request to a web path.
#[derive(Default, Clone)]
pub struct Web {
    pub method: Option<Method>,
    pub path: String,
    /// Sent as `application/x-www-form-urlencoded` (or as the query of a GET).
    pub form: Vec<(String, String)>,
    /// Sent as JSON instead of the form.
    pub json: Option<Value>,
    /// HTTP Basic credentials (client authentication).
    pub basic: Option<(String, String)>,
    /// `Authorization: Bearer`.
    pub bearer: Option<String>,
    /// A session cookie from `web_sign_in`; writes also send the session's CSRF token.
    pub session: Option<String>,
    pub accept: Option<String>,
    /// Response headers recorded besides the usual ones.
    pub headers: Vec<String>,
}

impl Web {
    pub fn get(path: &str) -> Web {
        Web { method: Some(Method::GET), path: path.into(), ..Default::default() }
    }
    pub fn post(path: &str) -> Web {
        Web { method: Some(Method::POST), path: path.into(), ..Default::default() }
    }
    pub fn method(method: Method, path: &str) -> Web {
        Web { method: Some(method), path: path.into(), ..Default::default() }
    }
    pub fn form(mut self, pairs: &[(&str, &str)]) -> Web {
        self.form.extend(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        self
    }
    pub fn field(mut self, k: &str, v: &str) -> Web {
        self.form.push((k.into(), v.into()));
        self
    }
    pub fn json(mut self, v: Value) -> Web {
        self.json = Some(v);
        self
    }
    pub fn basic(mut self, user: &str, password: &str) -> Web {
        self.basic = Some((user.into(), password.into()));
        self
    }
    pub fn bearer(mut self, token: &str) -> Web {
        self.bearer = Some(token.into());
        self
    }
    pub fn session(mut self, cookie: &str) -> Web {
        self.session = Some(cookie.into());
        self
    }
    pub fn accept(mut self, v: &str) -> Web {
        self.accept = Some(v.into());
        self
    }
    pub fn header(mut self, h: &str) -> Web {
        self.headers.push(h.to_ascii_lowercase());
        self
    }
    /// Also records `Cache-Control` and `Pragma`, which RFC 6749 sets on token responses.
    pub fn cache_headers(self) -> Web {
        self.header("cache-control").header("pragma")
    }
}

/// Who owns an application created with [`Scenario::web_application`].
#[derive(Clone)]
pub enum Owner<'a> {
    /// The signed-in user (User settings > Applications).
    User,
    /// A group the signed-in user owns (Group settings > Applications), by full path.
    Group(&'a str),
    /// An instance application made by a signed-in admin (Admin area > Applications).
    Admin,
}

/// An application's settings for [`Scenario::web_application`].
#[derive(Clone)]
pub struct AppSpec<'a> {
    pub name: &'a str,
    pub redirect_uri: &'a str,
    pub scopes: &'a [&'a str],
    pub confidential: bool,
    pub device_code: bool,
    /// Admin applications only.
    pub trusted: bool,
}

/// What a created application is known by.
#[derive(Clone, Debug)]
pub struct App {
    pub id: i64,
    pub uid: String,
    pub secret: String,
}

fn unescape(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn squash(s: &str) -> String {
    let no_tags = regex::Regex::new(r"<[^>]*>").unwrap().replace_all(s, "");
    unescape(&no_tags).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Hidden fields of each form posting to `action`, in page order.
fn forms(html: &str, action: &str) -> Vec<Map<String, Value>> {
    let re = regex::Regex::new(r#"(?s)<form[^>]*action="([^"]*)"[^>]*>(.*?)</form>"#).unwrap();
    let input = regex::Regex::new(r#"<input type="hidden" name="([^"]+)"(?: id="[^"]*")?(?: value="([^"]*)")?"#).unwrap();
    re.captures_iter(html)
        .filter(|c| {
            let a = &c[1];
            a == action || a.ends_with(action) && a.contains("://")
        })
        .map(|c| {
            let mut m = Map::new();
            for i in input.captures_iter(&c[2]) {
                m.insert(i[1].to_string(), json!(unescape(i.get(2).map(|v| v.as_str()).unwrap_or(""))));
            }
            m
        })
        .collect()
}

/// The CSRF token a page hands its forms.
fn page_csrf(html: &str) -> Option<String> {
    let re = regex::Regex::new(r#"name="csrf-token" content="([^"]*)""#).unwrap();
    let re2 = regex::Regex::new(r#"name="authenticity_token" value="([^"]*)""#).unwrap();
    re.captures(html).or_else(|| re2.captures(html)).map(|c| unescape(&c[1]))
}

/// What a browser would act on in an HTML page:
/// - the consent page (`/oauth/authorize`): the application's name and the approve form's
///   fields (without the CSRF token);
/// - the device pages: the heading, the scopes line and the next form's target;
/// - an error page's message (`<pre>`), the "redirecting" page's target, a flash notice;
/// - otherwise the page's title.
pub fn summarize_html(html: &str) -> Value {
    let mut out = Map::new();
    let flash = regex::Regex::new(r#"(?s)class="gl-alert-body">(.*?)</div>"#).unwrap();
    if let Some(c) = flash.captures(html) {
        out.insert("flash".into(), json!(squash(&c[1])));
    }
    let auth = forms(html, "/oauth/authorize");
    if !auth.is_empty() {
        let client = regex::Regex::new(r"<strong>([^<]*)</strong> is requesting access").unwrap();
        out.insert("page".into(), json!("consent"));
        out.insert("client".into(), json!(client.captures(html).map(|c| unescape(&c[1]))));
        let mut fields = auth[0].clone();
        fields.remove("authenticity_token");
        out.insert("fields".into(), Value::Object(fields));
        let deny = auth.get(1).map(|f| f.get("_method").cloned().unwrap_or(Value::Null));
        out.insert("deny".into(), json!(deny));
        return Value::Object(out);
    }
    // The device pages: entering a code (posts to `/oauth/device/confirm`) and confirming it
    // (posts to `/oauth/device`).
    let form_action = regex::Regex::new(r#"<form[^>]*action="([^"]*)""#).unwrap();
    let actions: Vec<String> = form_action.captures_iter(html).map(|c| c[1].to_string()).collect();
    let device = actions.iter().find_map(|a| {
        if a.ends_with("/oauth/device/confirm") {
            Some("device")
        } else if a.ends_with("/oauth/device") {
            Some("device_confirm")
        } else {
            None
        }
    });
    if let Some(page) = device {
        out.insert("page".into(), json!(page));
        let scopes = regex::Regex::new(r"Scopes associated with this request:([^<]*)").unwrap();
        if let Some(c) = scopes.captures(html) {
            out.insert("scopes".into(), json!(unescape(c[1].trim())));
        }
        let input = regex::Regex::new(r#"<input[^>]*name="user_code"[^>]*>"#).unwrap();
        let value = regex::Regex::new(r#"value="([^"]*)""#).unwrap();
        let code = input.find(html).and_then(|m| value.captures(m.as_str()).map(|c| unescape(&c[1])));
        out.insert("user_code".into(), json!(code));
        return Value::Object(out);
    }
    let pre = regex::Regex::new(r"(?s)<pre>(.*?)</pre>").unwrap();
    if let Some(c) = pre.captures(html) {
        out.insert("page".into(), json!("error"));
        out.insert("error".into(), json!(unescape(&c[1])));
        return Value::Object(out);
    }
    let redirect = regex::Regex::new(r#"Click here to redirect to ([^<]*)</a>"#).unwrap();
    if let Some(c) = redirect.captures(html) {
        out.insert("page".into(), json!("redirect"));
        out.insert("to".into(), json!(unescape(c[1].trim())));
        return Value::Object(out);
    }
    if html.contains("Administrators are not permitted to connect applications") {
        out.insert("page".into(), json!("forbidden"));
        return Value::Object(out);
    }
    if html.starts_with("<html><body>You are being <a href=") {
        out.insert("page".into(), json!("redirected"));
        return Value::Object(out);
    }
    let title = regex::Regex::new(r"(?s)<title>(.*?)</title>").unwrap();
    out.insert("title".into(), json!(title.captures(html).map(|c| squash(&c[1]))));
    Value::Object(out)
}

/// A query parameter of a URL (such as `code` in a redirect's `Location`).
pub fn query_param(url: &str, name: &str) -> Option<String> {
    let u = url::Url::parse(url).or_else(|_| url::Url::parse(&format!("http://x{url}"))).ok()?;
    u.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned())
}

/// The `Location` header of a response.
pub fn location(r: &Res) -> String {
    r.headers.get("location").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string()
}

impl Scenario {
    /// Sends a web request (not recorded) and returns the response; HTML bodies are
    /// summarized and remembered CSRF tokens refreshed.
    pub async fn send_web(&mut self, w: &Web) -> Res {
        let method = w.method.clone().unwrap_or(Method::GET);
        let mut url = format!("{}{}", self.target.base, w.path);
        let mut rb;
        let is_write = method != Method::GET && method != Method::HEAD;
        if !is_write && !w.form.is_empty() {
            let q = url::form_urlencoded::Serializer::new(String::new()).extend_pairs(&w.form).finish();
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str(&q);
            rb = self.http.request(method.clone(), &url);
        } else {
            rb = self.http.request(method.clone(), &url);
            let mut form = w.form.clone();
            if is_write
                && let Some(s) = &w.session
                && !form.iter().any(|(k, _)| k == "authenticity_token")
            {
                let t = self.csrf_token(s).await;
                form.insert(0, ("authenticity_token".into(), t));
            }
            if let Some(j) = &w.json {
                rb = rb.json(j);
            } else if is_write {
                rb = rb.form(&form);
            }
        }
        if let Some((u, p)) = &w.basic {
            rb = rb.basic_auth(u, Some(p));
        }
        if let Some(t) = &w.bearer {
            rb = rb.bearer_auth(t);
        }
        if let Some(s) = &w.session {
            rb = rb.header(reqwest::header::COOKIE, s);
            if is_write {
                let t = self.csrf_token(s).await;
                rb = rb.header("X-CSRF-Token", t);
            }
        }
        if let Some(a) = &w.accept {
            rb = rb.header(reqwest::header::ACCEPT, a);
        }
        let resp = rb.send().await.expect("request failed");
        let status = resp.status().as_u16();
        let mut headers = resp.headers().clone();
        if let Some(loc) = headers.get("location").and_then(|v| v.to_str().ok()).map(str::to_string) {
            // The instance's own pages are recorded as paths: behind a proxy it may name itself
            // by another scheme or host. Other targets (redirect URIs) stay whole.
            let host = self.target.base.split_once("://").map(|(_, h)| h.to_string()).unwrap_or_default();
            let own = [self.target.base.clone(), self.target.public_base.clone(), format!("http://{host}"), format!("https://{host}")];
            if let Some(rest) = own.iter().find_map(|b| loc.strip_prefix(b.as_str())) {
                let p = if rest.is_empty() { "/".to_string() } else { rest.to_string() };
                headers.insert("location", p.parse().unwrap());
            }
        }
        let ctype = headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let bytes = resp.bytes().await.unwrap();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let body = if bytes.is_empty() {
            Value::Null
        } else if ctype.starts_with("text/html") || text.trim_start().starts_with('<') {
            if let (Some(s), Some(t)) = (&w.session, page_csrf(&text)) {
                self.csrf.insert(s.clone(), t);
            }
            self.last_html = Some(text.clone());
            summarize_html(&text)
        } else {
            serde_json::from_str(&text).unwrap_or(Value::String(text))
        };
        Res { status, headers, body }
    }

    /// A web request recorded as a step.
    pub async fn step_web_req(&mut self, label: &str, w: Web) -> Res {
        self.sync_clock_pub().await;
        let res = self.send_web(&w).await;
        let method = w.method.clone().unwrap_or(Method::GET);
        let mut path = w.path.clone();
        if method == Method::GET && !w.form.is_empty() {
            let q = url::form_urlencoded::Serializer::new(String::new()).extend_pairs(&w.form).finish();
            path.push(if path.contains('?') { '&' } else { '?' });
            path.push_str(&q);
        }
        self.extra_compared = w.headers.clone();
        self.record(label, &method, &path, &res, "oauth");
        self.extra_compared.clear();
        res
    }

    /// The CSRF token of a session: labrat's cookie, or the last one a GitLab page gave it
    /// (fetching a page for it if there is none yet).
    pub async fn csrf_token(&mut self, session: &str) -> String {
        // labrat's pages carry the token as GitLab's do, so both are asked the same way.
        if let Some(t) = self.csrf.get(session) {
            return t.clone();
        }
        let r = self.http.get(format!("{}/oauth/device", self.target.base)).header(reqwest::header::COOKIE, session).send().await.expect("page");
        let html = r.text().await.unwrap_or_default();
        // A session that ended (its user was blocked) gets no token; its posts fail as a
        // browser's would.
        let t = page_csrf(&html).unwrap_or_default();
        self.csrf.insert(session.to_string(), t.clone());
        t
    }

    /// `GET /oauth/authorize` with `params`, as a browser with `session` (or anonymously).
    pub async fn oauth_authorize(&mut self, label: &str, session: Option<&str>, params: &[(&str, &str)]) -> Res {
        let mut w = Web::get("/oauth/authorize").form(params);
        w.session = session.map(str::to_string);
        self.step_web_req(label, w).await
    }

    /// Approves (or denies) the consent page `page` from `oauth_authorize`, as its buttons do.
    pub async fn oauth_decide(&mut self, label: &str, session: &str, page: &Res, approve: bool) -> Res {
        let fields = page.body["fields"].as_object().cloned().unwrap_or_default();
        let mut w = Web::post("/oauth/authorize").session(session);
        if !approve {
            w = w.field("_method", "delete");
        }
        for (k, v) in fields {
            w = w.field(&k, v.as_str().unwrap_or(""));
        }
        self.step_web_req(label, w).await
    }

    /// The whole authorization-code dance for a trusted user: authorize, approve if asked,
    /// and return the code from the redirect (all recorded).
    pub async fn oauth_code(&mut self, label: &str, session: &str, params: &[(&str, &str)]) -> String {
        let page = self.oauth_authorize(&format!("{label} authorize"), Some(session), params).await;
        let loc = if page.body["page"] == "consent" {
            let r = self.oauth_decide(&format!("{label} approve"), session, &page, true).await;
            location(&r)
        } else {
            page.body["to"].as_str().map(str::to_string).unwrap_or_else(|| location(&page))
        };
        query_param(&loc, "code").unwrap_or_else(|| panic!("no code in {loc} ({})", page.body))
    }

    /// `POST /oauth/token` with `form`, recorded with its cache headers.
    pub async fn oauth_token(&mut self, label: &str, form: &[(&str, &str)]) -> Res {
        self.step_web_req(label, Web::post("/oauth/token").form(form).cache_headers()).await
    }

    /// Creates an OAuth application through the web forms (recording; unrecorded) or labrat's
    /// test endpoint (replaying). `session` is the owner's (an admin's for `Owner::Admin`).
    pub async fn web_application(&mut self, session: &str, owner: Owner<'_>, spec: AppSpec<'_>) -> App {
        let app = if self.target.recording {
            let (form_path, prefix) = match owner {
                Owner::User => ("/oauth/applications".to_string(), "authn_oauth_application"),
                Owner::Group(g) => (format!("/groups/{g}/-/settings/applications"), "authn_oauth_application"),
                Owner::Admin => ("/admin/applications".to_string(), "authn_oauth_application"),
            };
            // A page first, for the CSRF token.
            let page = match owner {
                Owner::User => "/-/user_settings/applications".to_string(),
                Owner::Group(g) => format!("/groups/{g}/-/settings/applications"),
                Owner::Admin => "/admin/applications/new".to_string(),
            };
            self.csrf.remove(session);
            let _ = self.send_web(&Web::get(&page).session(session)).await;
            let mut w = Web::post(&form_path).session(session).form(&[
                (&format!("{prefix}[name]"), spec.name),
                (&format!("{prefix}[redirect_uri]"), spec.redirect_uri),
                (&format!("{prefix}[confidential]"), if spec.confidential { "1" } else { "0" }),
                (&format!("{prefix}[device_code_enabled]"), if spec.device_code { "1" } else { "0" }),
            ]);
            if matches!(owner, Owner::Admin) {
                w = w.field(&format!("{prefix}[trusted]"), if spec.trusted { "1" } else { "0" });
            }
            for s in spec.scopes {
                w = w.field(&format!("{prefix}[scopes][]"), s);
            }
            let r = self.send_web(&w).await;
            let html = self.last_html.clone().unwrap_or_default();
            // Admin creation redirects to the application's page, which shows the secret once.
            let html = if r.status == 302 {
                let loc = location(&r);
                let _ = self.send_web(&Web::get(&loc).session(session)).await;
                self.last_html.clone().unwrap_or_default()
            } else {
                html
            };
            let uid = regex::Regex::new(r#"data-clipboard-text="([0-9a-f]{64})""#).unwrap().captures(&html).map(|c| c[1].to_string());
            let secret = regex::Regex::new(r#"data-initial-secret="([^"]+)""#).unwrap().captures(&html).map(|c| c[1].to_string());
            let id = regex::Regex::new(r#"name="id_of_application" id="id_of_application" value="(\d+)""#)
                .unwrap()
                .captures(&html)
                .map(|c| c[1].parse().unwrap())
                .or_else(|| regex::Regex::new(r"/applications/(\d+)").unwrap().captures(&location(&r)).map(|c| c[1].parse().unwrap()));
            // The page set a flash notice for the next one; show it here, not in a recorded step.
            let _ = self.send_web(&Web::get(&page).session(session)).await;
            match (id, uid, secret) {
                (Some(id), Some(uid), Some(secret)) => App { id, uid, secret },
                other => panic!("creating application {} failed ({} {other:?}): {}", spec.name, r.status, r.body),
            }
        } else {
            let mut body = json!({
                "name": spec.name, "redirect_uri": spec.redirect_uri, "scopes": spec.scopes.join(" "),
                "confidential": spec.confidential, "device_code_enabled": spec.device_code, "trusted": spec.trusted,
            });
            match owner {
                Owner::User => body["owner"] = json!("user"),
                Owner::Group(g) => {
                    body["owner"] = json!("group");
                    body["group"] = json!(g);
                }
                Owner::Admin => body["owner"] = json!("instance"),
            }
            let r = self.send_web(&Web::post("/-/labrat/oauth/applications").session(session).json(body)).await;
            assert_eq!(r.status, 201, "creating application {}: {}", spec.name, r.body);
            App {
                id: r.body["id"].as_i64().unwrap(),
                uid: r.body["application_id"].as_str().unwrap().to_string(),
                secret: r.body["secret"].as_str().unwrap().to_string(),
            }
        };
        self.norm.register_secret(&app.uid);
        self.norm.register_secret(&app.secret);
        app
    }
}

impl Scenario {
    /// Recording: deletes the instance applications earlier scenario runs left behind (their
    /// names carry a run token), so `GET /applications` lists only this run's. Refuses to go
    /// on if the instance has applications that scenarios didn't make.
    pub async fn oauth_clear_instance_applications(&mut self) {
        if !self.target.recording {
            return;
        }
        let token = self.target.admin_token.clone();
        let run = regex::Regex::new(r"r[0-9a-f]{6}").unwrap();
        let r = self.send(Method::GET, "/applications?per_page=100", Some(&token), Value::Null).await;
        let mut foreign = vec![];
        for a in r.body.as_array().cloned().unwrap_or_default() {
            let name = a["application_name"].as_str().unwrap_or_default();
            if run.is_match(name) {
                let id = a["id"].as_i64().unwrap();
                self.send(Method::DELETE, &format!("/applications/{id}"), Some(&token), Value::Null).await;
            } else {
                foreign.push(name.to_string());
            }
        }
        assert!(foreign.is_empty(), "the instance has OAuth applications no scenario made: {foreign:?}; list steps would record them");
    }
}

/// The password of users made with [`Scenario::oauth_user`].
pub const PASSWORD: &str = "Password-123-labrat";

impl Scenario {
    /// Creates a user (an admin with `admin`) and an `api` personal access token for them, both
    /// recorded; returns `(id, username, token)`.
    pub async fn oauth_user(&mut self, base: &str, admin: bool) -> (i64, String, String) {
        let root = self.admin();
        let username = self.name(base);
        let id = self
            .step(base, Method::POST, "/users", Some(&root), json!({"username": username, "name": base, "email": format!("{username}@example.com"), "password": PASSWORD, "skip_confirmation": true, "admin": admin}), "user")
            .await
            .id();
        let t = self.step(&format!("{base} token"), Method::POST, &format!("/users/{id}/personal_access_tokens"), Some(&root), json!({"name": "t", "scopes": ["api"]}), "token").await;
        (id, username, t.get("token").as_str().unwrap_or_default().to_string())
    }

    /// Creates an instance application through the API (recorded); returns it.
    pub async fn oauth_app(&mut self, label: &str, name: &str, redirect_uri: &str, scopes: &str, confidential: bool) -> App {
        let root = self.admin();
        let name = self.name(name);
        let r = self
            .step(label, Method::POST, "/applications", Some(&root), json!({"name": name, "redirect_uri": redirect_uri, "scopes": scopes, "confidential": confidential}), "application")
            .await;
        App { id: r.id(), uid: r.get("application_id").as_str().unwrap_or_default().to_string(), secret: r.get("secret").as_str().unwrap_or_default().to_string() }
    }
}

impl Scenario {
    /// A git smart-HTTP ref advertisement (`info/refs?service=...`) with HTTP Basic
    /// credentials, as `git clone` (`git-upload-pack`) or `git push` (`git-receive-pack`) starts.
    /// Records the status and authentication headers; the body only when it isn't the
    /// advertisement itself.
    pub async fn git_auth(&mut self, label: &str, full_path: &str, service: &str, login: Option<(&str, &str)>) -> Res {
        self.sync_clock_pub().await;
        let path = format!("/{full_path}.git/info/refs?service={service}");
        let mut rb = self.http.get(format!("{}{}", self.target.base, path));
        if let Some((u, p)) = login {
            rb = rb.basic_auth(u, Some(p));
        }
        let resp = rb.send().await.expect("request failed");
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let text = resp.text().await.unwrap_or_default();
        let body = if status == 200 { Value::Null } else { Value::String(text) };
        let res = Res { status, headers, body };
        self.record(label, &Method::GET, &path, &res, "git");
        res
    }
}

impl Scenario {
    /// Waits `ms` while recording (for GitLab's clock-based rules, such as the device flow's
    /// polling interval); replaying, labrat's clock already follows the recorded step times.
    pub async fn wait_recording(&mut self, ms: u64) {
        if self.target.recording {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        }
    }
}

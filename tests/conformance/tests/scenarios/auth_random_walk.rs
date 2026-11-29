//! Fixed-seed random walks over authentication: OAuth applications, consent, every grant,
//! refreshing and revoking, tokens used on REST, GraphQL and git, personal access tokens and
//! their lifecycle, and users being blocked. They find interactions that hand-written
//! scenarios miss.

use labrat_conformance::Scenario;
use labrat_conformance::oauth::{PASSWORD, Web, location, query_param};
use reqwest::Method;
use serde_json::json;

const GET: Method = Method::GET;
const POST: Method = Method::POST;
const DELETE: Method = Method::DELETE;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn pick(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

struct App {
    id: i64,
    uid: String,
    secret: String,
    confidential: bool,
    scopes: Vec<&'static str>,
    deleted: bool,
}

struct Tok {
    access: String,
    refresh: String,
    app: usize,
    user: usize,
}

const SCOPE_SETS: &[&[&str]] = &[&["api"], &["read_user"], &["read_api", "read_repository"], &["openid", "profile", "email"], &["api", "read_user", "openid"], &["write_repository"]];
const REQUEST_SCOPES: &[&str] = &["api", "read_user", "read_api", "read_repository", "write_repository", "openid", "openid email", "profile", "api read_user", "sudo"];

async fn walk(name: &str, seed: u64, steps: usize) {
    walk_with(name, seed, steps, false).await
}

/// `extended` adds the operations of later rounds (earlier walks keep their paths).
async fn walk_with(name: &str, seed: u64, steps: usize, extended: bool) {
    let mut s = Scenario::new(name).await;
    let admin = s.admin();
    s.oauth_clear_instance_applications().await;
    let mut users = vec![];
    for base in ["ana", "ben"] {
        let (id, login, pat) = s.oauth_user(base, false).await;
        users.push((id, login, pat));
    }
    let gpath = s.name("aw");
    let g = s.step("group", POST, "/groups", Some(&admin), json!({"name": gpath, "path": gpath, "visibility": "private"}), "namespace").await;
    let p = s.step("project", POST, "/projects", Some(&admin), json!({"name": "app", "namespace_id": g.id(), "initialize_with_readme": true, "visibility": "private"}), "project").await;
    let (pid, full) = (p.id(), format!("{gpath}/app"));
    s.step("ana developer", POST, &format!("/projects/{pid}/members"), Some(&admin), json!({"user_id": users[0].0, "access_level": 30}), "user").await;
    s.settle().await;
    let mut sessions = vec![];
    for (_, login, _) in &users {
        sessions.push(s.web_sign_in(login, PASSWORD).await);
    }
    let mut rng = Rng(seed);
    let mut apps: Vec<App> = vec![];
    let mut toks: Vec<Tok> = vec![];
    let mut pats: Vec<(usize, i64, String)> = vec![];
    let mut blocked = [false, false];
    let cb = "http://cb.example/cb";
    for step in 0..steps {
        let live: Vec<usize> = (0..apps.len()).filter(|i| !apps[*i].deleted).collect();
        // Only operations that can run now, so every step does something.
        let mut ops: Vec<usize> = vec![12, 13];
        if apps.len() < 6 {
            ops.extend([0, 1]);
        }
        if !live.is_empty() {
            ops.extend([2, 3, 4, 5, 11, 16]);
        }
        if !toks.is_empty() {
            ops.extend([6, 7, 8, 9, 10]);
        }
        if !pats.is_empty() {
            ops.push(14);
        }
        if step % 7 == 6 {
            ops.push(15);
        }
        if extended {
            if !pats.is_empty() {
                ops.push(17);
            }
            if !toks.is_empty() {
                ops.extend([18, 19]);
            }
            if !live.is_empty() {
                ops.push(20);
            }
        }
        let op = ops[rng.pick(ops.len())];
        let label = format!("{step:02} op{op}");
        match op {
            // A new instance application.
            0 | 1 => {
                let scopes = SCOPE_SETS[rng.pick(SCOPE_SETS.len())];
                let confidential = rng.pick(3) != 0;
                let n = s.name(&format!("walk{step}"));
                let r = s.step(&label, POST, "/applications", Some(&admin), json!({"name": n, "redirect_uri": cb, "scopes": scopes.join(" "), "confidential": confidential}), "application").await;
                if r.status == 201 {
                    apps.push(App { id: r.id(), uid: r.get("application_id").as_str().unwrap_or_default().into(), secret: r.get("secret").as_str().unwrap_or_default().into(), confidential, scopes: scopes.to_vec(), deleted: false });
                }
            }
            // Authorize in the browser, maybe deny, and exchange the code.
            2..=4 => {
                let a = live[rng.pick(live.len())];
                let u = rng.pick(2);
                let scope = if rng.pick(3) == 0 { REQUEST_SCOPES[rng.pick(REQUEST_SCOPES.len())].to_string() } else { apps[a].scopes.join(" ") };
                let pkce = rng.pick(2) == 0;
                let mut params = vec![("client_id", apps[a].uid.clone()), ("redirect_uri", cb.to_string()), ("response_type", "code".to_string()), ("state", format!("s{step}")), ("scope", scope)];
                if pkce {
                    params.push(("code_challenge", "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM".into()));
                    params.push(("code_challenge_method", "S256".into()));
                }
                let pairs: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();
                let page = s.oauth_authorize(&format!("{label} authorize"), Some(&sessions[u].clone()), &pairs).await;
                let loc = match page.body["page"].as_str() {
                    Some("consent") => {
                        let approve = rng.pick(5) != 0;
                        let r = s.oauth_decide(&format!("{label} decide"), &sessions[u].clone(), &page, approve).await;
                        location(&r)
                    }
                    Some("redirect") => page.body["to"].as_str().unwrap_or_default().to_string(),
                    _ => String::new(),
                };
                if let Some(code) = query_param(&loc, "code") {
                    let mut f = vec![("grant_type", "authorization_code".to_string()), ("code", code), ("redirect_uri", cb.to_string()), ("client_id", apps[a].uid.clone())];
                    if apps[a].confidential || rng.pick(4) == 0 {
                        f.push(("client_secret", apps[a].secret.clone()));
                    }
                    if pkce && rng.pick(6) != 0 {
                        f.push(("code_verifier", "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".into()));
                    }
                    let pairs: Vec<(&str, &str)> = f.iter().map(|(k, v)| (*k, v.as_str())).collect();
                    let t = s.oauth_token(&format!("{label} exchange"), &pairs).await;
                    if t.status == 200 {
                        toks.push(Tok { access: t.get("access_token").as_str().unwrap_or_default().into(), refresh: t.get("refresh_token").as_str().unwrap_or_default().into(), app: a, user: u });
                    }
                }
            }
            // Password grant, sometimes without the client or with a wrong password.
            5 => {
                let a = live[rng.pick(live.len())];
                let u = rng.pick(2);
                let wrong = rng.pick(5) == 0;
                let scope = REQUEST_SCOPES[rng.pick(REQUEST_SCOPES.len())];
                let mut f = vec![("grant_type", "password".to_string()), ("username", users[u].1.clone()), ("password", if wrong { "nope".into() } else { PASSWORD.to_string() }), ("scope", scope.to_string()), ("client_id", apps[a].uid.clone())];
                if apps[a].confidential {
                    f.push(("client_secret", apps[a].secret.clone()));
                }
                let pairs: Vec<(&str, &str)> = f.iter().map(|(k, v)| (*k, v.as_str())).collect();
                let t = s.oauth_token(&label, &pairs).await;
                if t.status == 200 {
                    toks.push(Tok { access: t.get("access_token").as_str().unwrap_or_default().into(), refresh: t.get("refresh_token").as_str().unwrap_or_default().into(), app: a, user: u });
                }
            }
            // Refresh a token, with or without the client's secret or a narrower scope.
            6 => {
                let i = rng.pick(toks.len());
                let a = toks[i].app;
                let mut f = vec![("grant_type", "refresh_token".to_string()), ("refresh_token", toks[i].refresh.clone()), ("client_id", apps[a].uid.clone())];
                if apps[a].confidential && rng.pick(5) != 0 {
                    f.push(("client_secret", apps[a].secret.clone()));
                }
                if rng.pick(3) == 0 {
                    f.push(("scope", REQUEST_SCOPES[rng.pick(REQUEST_SCOPES.len())].to_string()));
                }
                let pairs: Vec<(&str, &str)> = f.iter().map(|(k, v)| (*k, v.as_str())).collect();
                let t = s.oauth_token(&label, &pairs).await;
                if t.status == 200 {
                    toks[i].access = t.get("access_token").as_str().unwrap_or_default().into();
                    toks[i].refresh = t.get("refresh_token").as_str().unwrap_or_default().into();
                }
            }
            // Revoke an access or refresh token.
            7 => {
                let i = rng.pick(toks.len());
                let a = toks[i].app;
                let value = if rng.pick(2) == 0 { toks[i].access.clone() } else { toks[i].refresh.clone() };
                let mut w = Web::post("/oauth/revoke").field("token", &value).field("client_id", &apps[a].uid);
                if apps[a].confidential {
                    w = w.field("client_secret", &apps[a].secret);
                }
                s.step_web_req(&label, w).await;
            }
            // Use a token somewhere.
            8..=10 => {
                let i = rng.pick(toks.len());
                let t = toks[i].access.clone();
                let bearer = format!("Bearer {t}");
                match rng.pick(7) {
                    0 => {
                        s.step(&label, GET, "/user", Some(&bearer), json!(null), "user").await;
                    }
                    1 => {
                        s.step(&label, GET, &format!("/projects/{pid}"), Some(&bearer), json!(null), "project").await;
                    }
                    2 => {
                        s.graphql(&label, Some(&bearer), "query { currentUser { username } project(fullPath: \"x/y\") { id } }", json!(null)).await;
                    }
                    3 => {
                        s.git_auth(&label, &full, if rng.pick(2) == 0 { "git-upload-pack" } else { "git-receive-pack" }, Some(("oauth2", &t))).await;
                    }
                    4 => {
                        s.step_web_req(&label, Web::get("/oauth/token/info").bearer(&t)).await;
                    }
                    5 => {
                        s.step_web_req(&label, Web::get("/oauth/userinfo").bearer(&t)).await;
                    }
                    _ => {
                        let a = toks[i].app;
                        let mut w = Web::post("/oauth/introspect").field("token", &t).field("client_id", &apps[a].uid);
                        if apps[a].confidential {
                            w = w.field("client_secret", &apps[a].secret);
                        }
                        s.step_web_req(&label, w).await;
                    }
                }
            }
            // Renew an application's secret, or delete it.
            11 => {
                let a = live[rng.pick(live.len())];
                if rng.pick(4) == 0 {
                    s.step(&label, DELETE, &format!("/applications/{}", apps[a].id), Some(&admin), json!(null), "application").await;
                    apps[a].deleted = true;
                } else {
                    let r = s.step(&label, POST, &format!("/applications/{}/renew-secret", apps[a].id), Some(&admin), json!(null), "application").await;
                    if let Some(sec) = r.get("secret").as_str() {
                        apps[a].secret = sec.to_string();
                    }
                }
            }
            // Personal access tokens: create, rotate, revoke, use, list.
            12 | 13 => {
                let u = rng.pick(2);
                match rng.pick(5) {
                    0 | 1 if pats.len() < 6 => {
                        let scopes = SCOPE_SETS[rng.pick(SCOPE_SETS.len())].iter().filter(|s| !["openid", "profile", "email"].contains(s)).copied().collect::<Vec<_>>();
                        let scopes = if scopes.is_empty() { vec!["read_user"] } else { scopes };
                        let r = s.step(&label, POST, &format!("/users/{}/personal_access_tokens", users[u].0), Some(&admin), json!({"name": format!("pat{step}"), "scopes": scopes}), "token").await;
                        if r.status == 201 {
                            pats.push((u, r.id(), r.get("token").as_str().unwrap_or_default().into()));
                        }
                    }
                    2 if !pats.is_empty() => {
                        let i = rng.pick(pats.len());
                        let (owner, id, value) = pats[i].clone();
                        let r = s.step(&label, POST, &format!("/personal_access_tokens/{id}/rotate"), Some(&users[owner].2.clone()), json!(null), "token").await;
                        if r.status == 200 {
                            pats[i] = (owner, r.id(), r.get("token").as_str().unwrap_or_default().into());
                        }
                        let _ = value;
                    }
                    3 if !pats.is_empty() => {
                        let i = rng.pick(pats.len());
                        let (_, id, _) = pats[i].clone();
                        let who = users[rng.pick(2)].2.clone();
                        s.step(&label, DELETE, &format!("/personal_access_tokens/{id}"), Some(&who), json!(null), "token").await;
                    }
                    _ => {
                        let sorts = ["created_asc", "name_desc", "expires_asc", "last_used_desc"];
                        let state = ["active", "inactive"][rng.pick(2)];
                        let sort = sorts[rng.pick(sorts.len())];
                        let q = json!({"state": state, "sort": sort});
                        s.step(&label, GET, "/personal_access_tokens", Some(&users[u].2.clone()), q, "token").await;
                    }
                }
            }
            // A personal token on its own endpoints or on git.
            14 => {
                let i = rng.pick(pats.len());
                let t = pats[i].2.clone();
                match rng.pick(3) {
                    0 => s.step(&label, GET, "/personal_access_tokens/self", Some(&t), json!(null), "token").await,
                    1 => s.git_auth(&label, &full, "git-upload-pack", Some(("me", &t))).await,
                    _ => s.step(&label, GET, &format!("/projects/{pid}/repository/files/README.md/raw"), Some(&t), json!({"ref": "main"}), "file").await,
                };
            }
            // Block or unblock a user, then see what their tokens do.
            15 => {
                let u = rng.pick(2);
                let action = if blocked[u] { "unblock" } else { "block" };
                s.step(&label, POST, &format!("/users/{}/{action}", users[u].0), Some(&admin), json!(null), "user").await;
                blocked[u] = !blocked[u];
                // A blocked user's session ends; sign in again once unblocked.
                if !blocked[u] {
                    s.settle().await;
                    sessions[u] = s.web_sign_in(&users[u].1.clone(), PASSWORD).await;
                }
                if let Some(t) = toks.iter().find(|t| t.user == u) {
                    let b = format!("Bearer {}", t.access);
                    s.step(&format!("{label} token"), GET, "/user", Some(&b), json!(null), "user").await;
                }
            }
            // Revoke an application's access from the user's settings.
            16 => {
                let a = live[rng.pick(live.len())];
                let u = rng.pick(2);
                s.step_web_req(&label, Web::post(&format!("/oauth/authorized_applications/{}", apps[a].id)).session(&sessions[u].clone()).field("_method", "delete")).await;
            }
            // A personal token passed the OAuth ways: `Bearer` and `access_token`.
            17 => {
                let i = rng.pick(pats.len());
                let t = pats[i].2.clone();
                if rng.pick(2) == 0 {
                    s.step(&label, GET, "/user", Some(&format!("Bearer {t}")), json!(null), "user").await;
                } else {
                    s.step(&label, GET, &format!("/user?access_token={t}"), None, json!(null), "user").await;
                }
            }
            // An OAuth token where only personal tokens work, or introspecting a refresh token.
            18 => {
                let i = rng.pick(toks.len());
                if rng.pick(2) == 0 {
                    s.step(&label, GET, "/personal_access_tokens/self", Some(&format!("Bearer {}", toks[i].access)), json!(null), "token").await;
                } else {
                    let a = toks[i].app;
                    let mut w = Web::post("/oauth/introspect").field("token", &toks[i].refresh).field("client_id", &apps[a].uid);
                    if apps[a].confidential {
                        w = w.field("client_secret", &apps[a].secret);
                    }
                    s.step_web_req(&label, w).await;
                }
            }
            // Revoke with the other kind's hint, or as another application.
            19 => {
                let i = rng.pick(toks.len());
                let other = rng.pick(apps.len());
                let mut w = Web::post("/oauth/revoke").field("token", &toks[i].access).field("token_type_hint", "refresh_token").field("client_id", &apps[other].uid);
                if apps[other].confidential {
                    w = w.field("client_secret", &apps[other].secret);
                }
                s.step_web_req(&label, w).await;
            }
            // A malformed authorization request.
            20 => {
                let a = live[rng.pick(live.len())];
                let u = rng.pick(2);
                let bad = [("redirect_uri", "http://cb.example/elsewhere"), ("scope", "nonsense"), ("response_type", "token"), ("code_challenge_method", "S1")];
                let (k, v) = bad[rng.pick(bad.len())];
                let mut params = vec![("client_id", apps[a].uid.clone()), ("redirect_uri", cb.to_string()), ("response_type", "code".to_string()), ("state", "x".to_string()), ("code_challenge", "abc".to_string())];
                params.retain(|(n, _)| *n != k);
                params.push((k, v.to_string()));
                let pairs: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();
                s.oauth_authorize(&label, Some(&sessions[u].clone()), &pairs).await;
            }
            _ => unreachable!(),
        }
    }
    s.oauth_clear_instance_applications().await;
    s.finish();
}

#[tokio::test]
async fn auth_random_walk() {
    walk("auth_random_walk", 0x2545f4914f6cdd1d, 60).await;
}

#[tokio::test]
async fn auth_random_walk_2() {
    walk("auth_random_walk_2", 0x9e3779b97f4a7c15, 60).await;
}

#[tokio::test]
async fn auth_random_walk_3() {
    walk("auth_random_walk_3", 0xd1b54a32d192ed03, 60).await;
}

// Round 2.
#[tokio::test]
async fn auth_random_walk_4() {
    walk("auth_random_walk_4", 0x6a09e667f3bcc909, 80).await;
}

#[tokio::test]
async fn auth_random_walk_5() {
    walk("auth_random_walk_5", 0xbb67ae8584caa73b, 80).await;
}

#[tokio::test]
async fn auth_random_walk_6() {
    walk("auth_random_walk_6", 0x3c6ef372fe94f82b, 80).await;
}

// Round 3: more operations.
#[tokio::test]
async fn auth_random_walk_7() {
    walk_with("auth_random_walk_7", 0xa54ff53a5f1d36f1, 80, true).await;
}

#[tokio::test]
async fn auth_random_walk_8() {
    walk_with("auth_random_walk_8", 0x510e527fade682d1, 80, true).await;
}

#[tokio::test]
async fn auth_random_walk_9() {
    walk_with("auth_random_walk_9", 0x9b05688c2b3e6c1f, 80, true).await;
}

// Round 4.
#[tokio::test]
async fn auth_random_walk_10() {
    walk_with("auth_random_walk_10", 0x1f83d9abfb41bd6b, 80, true).await;
}

#[tokio::test]
async fn auth_random_walk_11() {
    walk_with("auth_random_walk_11", 0x5be0cd19137e2179, 80, true).await;
}

#[tokio::test]
async fn auth_random_walk_12() {
    walk_with("auth_random_walk_12", 0xcbbb9d5dc1059ed8, 80, true).await;
}

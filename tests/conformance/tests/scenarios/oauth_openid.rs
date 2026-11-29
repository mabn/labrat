//! GitLab as an OpenID Connect provider: discovery documents, signing keys, ID tokens and
//! their claims, and the userinfo endpoint; also dynamic client registration
//! (`/oauth/register`), which discovery advertises.

use labrat_conformance::Scenario;
use labrat_conformance::oauth::{PASSWORD, Web, location, query_param};
use reqwest::Method;
use serde_json::json;

const POST: Method = Method::POST;
const PUT: Method = Method::PUT;

#[tokio::test]
async fn oauth_openid() {
    let mut s = Scenario::new("oauth_openid").await;
    let admin = s.admin();
    s.oauth_clear_instance_applications().await;
    let (ana_id, ana, _) = s.oauth_user("ana", false).await;
    s.step("ana profile", PUT, &format!("/users/{ana_id}"), Some(&admin), json!({"website_url": "https://ana.example", "name": "Ana Example", "public_email": format!("{ana}@example.com")}), "user").await;
    let gpath = s.name("oidc");
    let g = s.step("group", POST, "/groups", Some(&admin), json!({"name": gpath, "path": gpath}), "namespace").await;
    let sub = s.step("subgroup", POST, "/groups", Some(&admin), json!({"name": "sub", "path": "sub", "parent_id": g.id()}), "namespace").await;
    let other = s.name("oidc-dev");
    let g2 = s.step("group 2", POST, "/groups", Some(&admin), json!({"name": other, "path": other}), "namespace").await;
    s.step("ana owner", POST, &format!("/groups/{}/members", g.id()), Some(&admin), json!({"user_id": ana_id, "access_level": 50}), "user").await;
    s.step("ana developer", POST, &format!("/groups/{}/members", g2.id()), Some(&admin), json!({"user_id": ana_id, "access_level": 30}), "user").await;
    let _ = sub;
    let cb = "http://cb.example/cb";
    let app = s.oauth_app("app", "Oidc", cb, "openid profile email read_user api", true).await;
    s.settle().await;

    // Discovery.
    for (label, path) in [
        ("openid configuration", "/.well-known/openid-configuration"),
        ("authorization server metadata", "/.well-known/oauth-authorization-server"),
        ("protected resource metadata", "/.well-known/oauth-protected-resource"),
        ("signing keys", "/oauth/discovery/keys"),
        ("webfinger", "/.well-known/webfinger?resource=acct:someone@example.com"),
        ("webfinger without resource", "/.well-known/webfinger"),
    ] {
        s.step_web_req(label, Web::get(path).header("cache-control").header("access-control-allow-origin")).await;
    }

    // ID tokens and userinfo by scope.
    let grant = async |s: &mut Scenario, scope: &str| {
        s.oauth_token(&format!("token {scope}"), &[("grant_type", "password"), ("username", &ana), ("password", PASSWORD), ("client_id", &app.uid), ("client_secret", &app.secret), ("scope", scope)]).await
    };
    for scope in ["openid", "openid profile", "openid email", "openid profile email", "profile email", "read_user", "api"] {
        let t = grant(&mut s, scope).await;
        let at = t.get("access_token").as_str().unwrap_or_default().to_string();
        s.step_web_req(&format!("userinfo {scope}"), Web::get("/oauth/userinfo").bearer(&at).header("www-authenticate")).await;
    }
    let t = grant(&mut s, "openid").await;
    let at = t.get("access_token").as_str().unwrap_or_default().to_string();
    let rt = t.get("refresh_token").as_str().unwrap_or_default().to_string();
    s.step_web_req("userinfo by POST", Web::post("/oauth/userinfo").bearer(&at)).await;
    s.step_web_req("userinfo by param", Web::get(&format!("/oauth/userinfo?access_token={at}"))).await;
    s.step_web_req("userinfo without token", Web::get("/oauth/userinfo").header("www-authenticate")).await;
    s.step_web_req("userinfo with a refresh token", Web::get("/oauth/userinfo").bearer(&rt)).await;
    s.oauth_token("refresh an openid token", &[("grant_type", "refresh_token"), ("refresh_token", &rt), ("client_id", &app.uid), ("client_secret", &app.secret)]).await;

    // The authorization code flow with a nonce.
    let ana_s = s.web_sign_in(&ana, PASSWORD).await;
    let code = s.oauth_code("nonce", &ana_s, &[("client_id", &app.uid), ("redirect_uri", cb), ("response_type", "code"), ("state", "s"), ("scope", "openid email"), ("nonce", "n-0S6_WzA2Mj")]).await;
    s.oauth_token("code with nonce", &[("grant_type", "authorization_code"), ("code", &code), ("redirect_uri", cb), ("client_id", &app.uid), ("client_secret", &app.secret)]).await;
    let code = s.oauth_code("no nonce", &ana_s, &[("client_id", &app.uid), ("redirect_uri", cb), ("response_type", "code"), ("state", "s"), ("scope", "openid profile")]).await;
    s.oauth_token("code without nonce", &[("grant_type", "authorization_code"), ("code", &code), ("redirect_uri", cb), ("client_id", &app.uid), ("client_secret", &app.secret)]).await;

    // Dynamic client registration.
    let reg = async |s: &mut Scenario, label: &str, body: serde_json::Value| s.step_web_req(label, Web::post("/oauth/register").json(body).cache_headers()).await;
    reg(&mut s, "register nothing", json!({})).await;
    reg(&mut s, "register without redirect uris", json!({"client_name": "x"})).await;
    reg(&mut s, "register bad redirect uri", json!({"client_name": "x", "redirect_uris": ["javascript:alert(1)"]})).await;
    let (n1, n2) = (s.name("Dynamic"), s.name("Dynamic2"));
    let d = reg(&mut s, "register", json!({"client_name": n1, "redirect_uris": [cb, "http://localhost:4321/cb"], "scope": "read_user", "grant_types": ["authorization_code", "refresh_token"]})).await;
    // GitLab allows five registrations an hour from one address.
    let _ = n2;
    let did = d.get("client_id").as_str().unwrap_or_default().to_string();
    let base = vec![("client_id", did.clone()), ("redirect_uri", cb.to_string()), ("response_type", "code".to_string()), ("state", "s".to_string())];
    fn pairs<'a>(v: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
        v.iter().map(|(k, x)| (*k, x.as_str())).collect()
    }
    s.oauth_authorize("dynamic without pkce", Some(&ana_s), &pairs(&base)).await;
    let mut p = base.clone();
    p.push(("code_challenge", "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM".into()));
    p.push(("code_challenge_method", "plain".into()));
    s.oauth_authorize("dynamic with plain pkce", Some(&ana_s), &pairs(&p)).await;
    let mut p = base.clone();
    p.push(("code_challenge", "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM".into()));
    p.push(("code_challenge_method", "S256".into()));
    p.push(("scope", "api".into()));
    let page = s.oauth_authorize("dynamic with pkce", Some(&ana_s), &pairs(&p)).await;
    let ok = s.oauth_decide("dynamic approve", &ana_s, &page, true).await;
    let code = query_param(&location(&ok), "code").unwrap_or_default();
    s.oauth_token("dynamic exchange without verifier", &[("grant_type", "authorization_code"), ("code", &code), ("redirect_uri", cb), ("client_id", &did)]).await;
    s.oauth_token("dynamic exchange", &[("grant_type", "authorization_code"), ("code", &code), ("redirect_uri", cb), ("client_id", &did), ("code_verifier", "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk")]).await;
    s.step("dynamic apps are not listed", Method::GET, "/applications", Some(&admin), json!(null), "application").await;
    s.oauth_clear_instance_applications().await;
    s.finish();
}

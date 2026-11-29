//! The instance OAuth applications API (`/applications`, admins only): creating with GitLab's
//! validation, listing, renewing the secret and deleting, and what deleting does to the
//! application's tokens.

use labrat_conformance::Scenario;
use labrat_conformance::oauth::query_param;
use reqwest::Method;
use serde_json::json;

const GET: Method = Method::GET;
const POST: Method = Method::POST;
const DELETE: Method = Method::DELETE;
const PUT: Method = Method::PUT;

const PASSWORD: &str = "Password-123-labrat";

#[tokio::test]
async fn oauth_applications() {
    let mut s = Scenario::new("oauth_applications").await;
    let admin = s.admin();
    s.oauth_clear_instance_applications().await;
    let username = s.name("ola");
    let ola = s
        .step("ola", POST, "/users", Some(&admin), json!({"username": username, "name": "Ola", "email": format!("{username}@example.com"), "password": PASSWORD, "skip_confirmation": true}), "user")
        .await
        .id();
    let ola_t = s.step("ola token", POST, &format!("/users/{ola}/personal_access_tokens"), Some(&admin), json!({"name": "t", "scopes": ["api"]}), "token").await.get("token").as_str().unwrap().to_string();

    let apps = "/applications";
    s.step("empty list", GET, apps, Some(&admin), json!(null), "application").await;
    // Validation.
    let cb = "http://cb.example/cb";
    let cases = [
        ("nothing", json!({})),
        ("no name", json!({"redirect_uri": cb, "scopes": "api"})),
        ("blank scopes", json!({"name": "x", "redirect_uri": cb, "scopes": ""})),
        ("blank name", json!({"name": "", "redirect_uri": cb, "scopes": "api"})),
        ("unknown scope", json!({"name": "x", "redirect_uri": cb, "scopes": "api nonsense"})),
        ("javascript uri", json!({"name": "x", "redirect_uri": "javascript:alert(1)", "scopes": "api"})),
        ("data uri", json!({"name": "x", "redirect_uri": "data:text/html,hi", "scopes": "api"})),
        ("relative uri", json!({"name": "x", "redirect_uri": "/cb", "scopes": "api"})),
        ("not a uri", json!({"name": "x", "redirect_uri": "not a uri", "scopes": "api"})),
        ("uri with fragment", json!({"name": "x", "redirect_uri": "http://cb.example/cb#frag", "scopes": "api"})),
        ("blank uri", json!({"name": "x", "redirect_uri": "", "scopes": "api"})),
        ("bad confidential", json!({"name": "x", "redirect_uri": cb, "scopes": "api", "confidential": "maybe"})),
        ("scopes array", json!({"name": "x", "redirect_uri": cb, "scopes": ["api", "read_user"]})),
        ("comma scopes", json!({"name": "x", "redirect_uri": cb, "scopes": "api,read_user"})),
    ];
    for (label, body) in cases {
        s.step(&format!("create: {label}"), POST, apps, Some(&admin), body, "application").await;
    }
    let a = s.step("create", POST, apps, Some(&admin), json!({"name": s.name("Probe app"), "redirect_uri": cb, "scopes": "api read_user openid"}), "application").await;
    let a_id = a.id();
    s.step("create public with uris", POST, apps, Some(&admin), json!({"name": s.name("Public app"), "redirect_uri": "http://cb.example/one\nhttps://cb.example/two\ncom.example.app:/oauth", "scopes": "read_user  read_api\tprofile", "confidential": false}), "application").await;
    s.step("create custom scheme", POST, apps, Some(&admin), json!({"name": s.name("Native"), "redirect_uri": "com.example.app:/oauth2redirect", "scopes": "read_repository write_repository", "confidential": "false"}), "application").await;
    s.step("create duplicate name", POST, apps, Some(&admin), json!({"name": s.name("Probe app"), "redirect_uri": cb, "scopes": "sudo admin_mode"}), "application").await;
    s.step("create localhost", POST, apps, Some(&admin), json!({"name": s.name("Local"), "redirect_uri": "http://localhost:3000/callback", "scopes": "email"}), "application").await;
    s.step("list", GET, apps, Some(&admin), json!(null), "application").await;
    s.step("list paginated", GET, apps, Some(&admin), json!({"per_page": 2, "page": 2}), "application").await;

    // Who may use the API.
    s.step("non-admin list", GET, apps, Some(&ola_t), json!(null), "application").await;
    s.step("non-admin create", POST, apps, Some(&ola_t), json!({"name": "x", "redirect_uri": cb, "scopes": "api"}), "application").await;
    s.step("anonymous list", GET, apps, None, json!(null), "application").await;
    s.step("non-admin renew", POST, &format!("{apps}/{a_id}/renew-secret"), Some(&ola_t), json!(null), "application").await;
    s.step("non-admin delete", DELETE, &format!("{apps}/{a_id}"), Some(&ola_t), json!(null), "application").await;

    // A token issued to the application, to see what renewing and deleting do to it.
    let app_id = a.get("application_id").as_str().unwrap_or_default().to_string();
    let secret = a.get("secret").as_str().unwrap_or_default().to_string();
    let t = s.oauth_token("password grant", &[("grant_type", "password"), ("username", &username), ("password", PASSWORD), ("client_id", &app_id), ("client_secret", &secret), ("scope", "api")]).await;
    let at = t.get("access_token").as_str().unwrap_or_default().to_string();
    let rt = t.get("refresh_token").as_str().unwrap_or_default().to_string();
    s.step("token works", GET, "/user", Some(&format!("Bearer {at}")), json!(null), "user").await;
    let r = s.step("renew", POST, &format!("{apps}/{a_id}/renew-secret"), Some(&admin), json!(null), "application").await;
    let secret2 = r.get("secret").as_str().unwrap_or_default().to_string();
    s.step("token after renew", GET, "/user", Some(&format!("Bearer {at}")), json!(null), "user").await;
    s.oauth_token("old secret after renew", &[("grant_type", "refresh_token"), ("refresh_token", &rt), ("client_id", &app_id), ("client_secret", &secret)]).await;
    let t2 = s.oauth_token("new secret after renew", &[("grant_type", "refresh_token"), ("refresh_token", &rt), ("client_id", &app_id), ("client_secret", &secret2)]).await;
    let at2 = t2.get("access_token").as_str().unwrap_or_default().to_string();
    s.step("renew again", POST, &format!("{apps}/{a_id}/renew-secret"), Some(&admin), json!(null), "application").await;
    s.step("renew unknown", POST, &format!("{apps}/0/renew-secret"), Some(&admin), json!(null), "application").await;
    s.step("renew bad id", POST, &format!("{apps}/abc/renew-secret"), Some(&admin), json!(null), "application").await;
    s.step("update is not routed", PUT, &format!("{apps}/{a_id}"), Some(&admin), json!({"name": "x"}), "application").await;
    s.step("show is not routed", GET, &format!("{apps}/{a_id}"), Some(&admin), json!(null), "application").await;
    s.step("delete", DELETE, &format!("{apps}/{a_id}"), Some(&admin), json!(null), "application").await;
    s.step("token after delete", GET, "/user", Some(&format!("Bearer {at2}")), json!(null), "user").await;
    s.step("delete again", DELETE, &format!("{apps}/{a_id}"), Some(&admin), json!(null), "application").await;
    s.step("delete bad id", DELETE, &format!("{apps}/abc"), Some(&admin), json!(null), "application").await;
    s.oauth_token("password grant after delete", &[("grant_type", "password"), ("username", &username), ("password", PASSWORD), ("client_id", &app_id), ("client_secret", &secret2)]).await;
    s.step("list after delete", GET, apps, Some(&admin), json!(null), "application").await;
    let _ = query_param;
    s.oauth_clear_instance_applications().await;
    s.finish();
}

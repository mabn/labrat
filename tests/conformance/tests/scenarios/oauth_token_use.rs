//! Using OAuth access tokens: where a token may be passed, what each scope allows on REST,
//! GraphQL and git over HTTP, `Sudo`, blocked owners, and revoking an application's access
//! from the user's authorized applications.

use labrat_conformance::Scenario;
use labrat_conformance::oauth::{PASSWORD, Web};
use reqwest::Method;
use serde_json::json;

const GET: Method = Method::GET;
const POST: Method = Method::POST;

#[tokio::test]
async fn oauth_token_use() {
    let mut s = Scenario::new("oauth_token_use").await;
    let admin = s.admin();
    s.oauth_clear_instance_applications().await;
    let (ana_id, ana, _) = s.oauth_user("ana", false).await;
    let (_, adm, _) = s.oauth_user("adm", true).await;
    let gpath = s.name("ot");
    let g = s.step("group", POST, "/groups", Some(&admin), json!({"name": gpath, "path": gpath, "visibility": "private"}), "namespace").await;
    let p = s.step("project", POST, "/projects", Some(&admin), json!({"name": "app", "namespace_id": g.id(), "initialize_with_readme": true, "visibility": "private"}), "project").await;
    let pid = p.id();
    let full = format!("{gpath}/app");
    s.step("ana developer", POST, &format!("/projects/{pid}/members"), Some(&admin), json!({"user_id": ana_id, "access_level": 30}), "user").await;
    let all = "api read_api read_user read_repository write_repository openid profile email sudo admin_mode";
    let app = s.oauth_app("app", "All", "http://cb.example/cb", all, true).await;
    s.settle().await;
    let grant = async |s: &mut Scenario, user: &str, scope: &str| {
        let who = if user.starts_with("adm") { "adm" } else { "ana" };
        let r = s.oauth_token(&format!("token {who} {scope}"), &[("grant_type", "password"), ("username", user), ("password", PASSWORD), ("client_id", &app.uid), ("client_secret", &app.secret), ("scope", scope)]).await;
        r.get("access_token").as_str().unwrap_or_default().to_string()
    };

    // Where the token goes.
    let at = grant(&mut s, &ana, "api").await;
    s.step("bearer header", GET, "/user", Some(&format!("Bearer {at}")), json!(null), "user").await;
    s.step("access_token param", GET, &format!("/user?access_token={at}"), None, json!(null), "user").await;
    s.step("private_token param", GET, &format!("/user?private_token={at}"), None, json!(null), "user").await;
    s.step("PRIVATE-TOKEN header", GET, "/user", Some(&at), json!(null), "user").await;
    s.step_web_req("lowercase bearer", Web::get("/api/v4/user").header("www-authenticate").bearer(&at)).await;
    s.step("unknown bearer", GET, "/user", Some("Bearer 0000"), json!(null), "user").await;
    s.step("personal token endpoint", GET, "/personal_access_tokens/self", Some(&format!("Bearer {at}")), json!(null), "token").await;
    s.step("personal token list", GET, "/personal_access_tokens", Some(&format!("Bearer {at}")), json!(null), "token").await;

    // What each scope allows.
    let scopes = ["api", "read_api", "read_user", "read_repository", "write_repository", "openid", "profile email", "read_user read_repository"];
    for scope in scopes {
        let t = grant(&mut s, &ana, scope).await;
        let b = format!("Bearer {t}");
        s.step(&format!("{scope}: user"), GET, "/user", Some(&b), json!(null), "user").await;
        s.step(&format!("{scope}: users"), GET, &format!("/users/{ana_id}"), Some(&b), json!(null), "user").await;
        s.step(&format!("{scope}: project"), GET, &format!("/projects/{pid}"), Some(&b), json!(null), "project").await;
        s.step(&format!("{scope}: version"), GET, "/version", Some(&b), json!(null), "version").await;
        s.step(&format!("{scope}: create branch"), POST, &format!("/projects/{pid}/repository/branches"), Some(&b), json!({"branch": format!("b-{}", scope.replace(' ', "-")), "ref": "main"}), "branch").await;
        s.graphql(&format!("{scope}: graphql query"), Some(&b), "query { currentUser { username } }", json!(null)).await;
        s.graphql(&format!("{scope}: graphql mutation"), Some(&b), "mutation { awardEmojiAdd(input: {awardableId: \"gid://gitlab/MergeRequest/0\", name: \"thumbsup\"}) { errors } }", json!(null)).await;
        s.git_auth(&format!("{scope}: git fetch"), &full, "git-upload-pack", Some(("oauth2", &t))).await;
        s.git_auth(&format!("{scope}: git push"), &full, "git-receive-pack", Some(("oauth2", &t))).await;
    }
    let rt = grant(&mut s, &ana, "read_repository").await;
    s.git_auth("git with another user name", &full, "git-upload-pack", Some((&ana, &rt))).await;
    s.git_auth("git with no user name", &full, "git-upload-pack", Some(("", &rt))).await;
    s.git_auth("git with a bad token", &full, "git-upload-pack", Some(("oauth2", "0000"))).await;

    // Sudo and admin scopes.
    let su = grant(&mut s, &adm, "api sudo").await;
    s.step_web_req("sudo", Web::get(&format!("/api/v4/user?sudo={ana}")).bearer(&su)).await;
    let nosu = grant(&mut s, &adm, "api").await;
    s.step_web_req("sudo without the scope", Web::get(&format!("/api/v4/user?sudo={ana}")).bearer(&nosu)).await;
    s.step("admin endpoint", GET, "/applications", Some(&format!("Bearer {nosu}")), json!(null), "application").await;
    let am = grant(&mut s, &adm, "read_api admin_mode").await;
    s.step("admin endpoint with read_api", GET, "/users", Some(&format!("Bearer {am}")), json!({"username": ana}), "user").await;

    // A blocked owner.
    let bt = grant(&mut s, &ana, "api").await;
    s.step("block", POST, &format!("/users/{ana_id}/block"), Some(&admin), json!(null), "user").await;
    s.step("blocked owner", GET, "/user", Some(&format!("Bearer {bt}")), json!(null), "user").await;
    s.git_auth("blocked owner: git", &full, "git-upload-pack", Some(("oauth2", &bt))).await;
    s.step("unblock", POST, &format!("/users/{ana_id}/unblock"), Some(&admin), json!(null), "user").await;
    s.step("unblocked owner", GET, "/user", Some(&format!("Bearer {bt}")), json!(null), "user").await;

    // Revoking the application's access (User settings > Applications > Revoke).
    s.settle().await;
    let ana_s = s.web_sign_in(&ana, PASSWORD).await;
    s.step_web_req("revoke authorized application", Web::post(&format!("/oauth/authorized_applications/{}", app.id)).session(&ana_s).field("_method", "delete")).await;
    s.step("token after revoking the application", GET, "/user", Some(&format!("Bearer {bt}")), json!(null), "user").await;
    s.step_web_req("info after revoking the application", Web::get("/oauth/token/info").bearer(&bt)).await;
    let after = grant(&mut s, &ana, "api").await;
    s.step("a new token after revoking", GET, "/user", Some(&format!("Bearer {after}")), json!(null), "user").await;
    s.step_web_req("revoke unknown application", Web::post("/oauth/authorized_applications/0").session(&ana_s).field("_method", "delete")).await;
    s.oauth_clear_instance_applications().await;
    s.finish();
}

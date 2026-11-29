//! Personal access tokens and impersonation tokens through the API, beyond the basics in
//! `basics`: every list filter and sort, who may see, rotate and revoke which token, the
//! token's own endpoints (`self`, `self/associations`, `self/rotate`), creation rules and how
//! impersonation tokens act.

use labrat_conformance::Scenario;
use reqwest::Method;
use serde_json::json;

const GET: Method = Method::GET;
const POST: Method = Method::POST;
const DELETE: Method = Method::DELETE;

#[tokio::test]
async fn personal_access_tokens_api() {
    let mut s = Scenario::new("personal_access_tokens_api").await;
    let admin = s.admin();
    let (al, al_name, al_t) = s.oauth_user("al", false).await;
    let (bo, _, bo_t) = s.oauth_user("bo", false).await;
    let soon = s.date_in(5);
    let later = s.date_in(40);
    let far = s.date_in(200);
    let yesterday = s.date_in(-1);
    let tomorrow = s.date_in(2);
    let too_far = s.date_in(400);
    let pats = format!("/users/{al}/personal_access_tokens");

    // Creating tokens (admins, for any user) and what's refused.
    let cases = [
        ("no name", json!({"scopes": ["api"]})),
        ("no scopes", json!({"name": "x"})),
        ("empty scopes", json!({"name": "x", "scopes": []})),
        ("unknown scope", json!({"name": "x", "scopes": ["api", "nope"]})),
        ("scope string", json!({"name": "x", "scopes": "api"})),
        ("past expiry", json!({"name": "x", "scopes": ["api"], "expires_at": yesterday})),
        ("expiry beyond a year", json!({"name": "x", "scopes": ["api"], "expires_at": too_far})),
        ("bad expiry", json!({"name": "x", "scopes": ["api"], "expires_at": "soon"})),
        ("openid scope", json!({"name": "x", "scopes": ["openid"]})),
        ("ai_workflows scope", json!({"name": "x", "scopes": ["ai_workflows"]})),
    ];
    for (label, body) in cases {
        s.step(&format!("create: {label}"), POST, &pats, Some(&admin), body, "token").await;
    }
    let t_soon = s.step("create soon", POST, &pats, Some(&admin), json!({"name": "deploy bot", "scopes": ["read_api"], "expires_at": soon, "description": "For deploys"}), "token").await;
    let t_later = s.step("create later", POST, &pats, Some(&admin), json!({"name": "CI helper", "scopes": ["read_repository", "write_repository"], "expires_at": later}), "token").await;
    let t_far = s.step("create far", POST, &pats, Some(&admin), json!({"name": "alpha", "scopes": ["api", "read_user"], "expires_at": far}), "token").await;
    let t_none = s.step("create without expiry", POST, &pats, Some(&admin), json!({"name": "zeta", "scopes": ["read_user"]}), "token").await;
    let t_gone = s.step("create to revoke", POST, &pats, Some(&admin), json!({"name": "gone", "scopes": ["api"], "expires_at": later}), "token").await;
    let (soon_id, later_id, far_id, none_id, gone_id) = (t_soon.id(), t_later.id(), t_far.id(), t_none.id(), t_gone.id());
    let far_t = t_far.get("token").as_str().unwrap_or_default().to_string();
    s.step("revoke one", DELETE, &format!("/personal_access_tokens/{gone_id}"), Some(&admin), json!(null), "token").await;
    s.step("create for oneself as non-admin", POST, "/user/personal_access_tokens", Some(&al_t), json!({"name": "mine", "scopes": ["k8s_proxy"]}), "token").await;
    s.step("create for oneself with api", POST, "/user/personal_access_tokens", Some(&al_t), json!({"name": "mine", "scopes": ["api"]}), "token").await;
    s.step("create for another as non-admin", POST, &format!("/users/{bo}/personal_access_tokens"), Some(&al_t), json!({"name": "x", "scopes": ["api"]}), "token").await;
    // Use a token so it has a last use.
    s.step("use alpha", GET, "/user", Some(&far_t), json!(null), "user").await;

    // Listing with filters, as the owner.
    let list = "/personal_access_tokens";
    let filters = [
        ("all", json!({})),
        ("active", json!({"state": "active"})),
        ("inactive", json!({"state": "inactive"})),
        ("bad state", json!({"state": "gone"})),
        ("revoked", json!({"revoked": true})),
        ("not revoked", json!({"revoked": false})),
        ("search", json!({"search": "ALPHA"})),
        ("search with a space", json!({"search": "ci h"})),
        ("search two words", json!({"search": "dep bot"})),
        ("search short", json!({"search": "x"})),
        ("search short exact", json!({"search": "ze"})),
        ("search quoted", json!({"search": "\"CI helper\""})),
        ("created after yesterday", json!({"created_after": yesterday})),
        ("created before yesterday", json!({"created_before": yesterday})),
        ("created before tomorrow", json!({"created_before": tomorrow})),
        ("bad created_after", json!({"created_after": "nope"})),
        ("last used after yesterday", json!({"last_used_after": yesterday})),
        ("last used before tomorrow", json!({"last_used_before": tomorrow})),
        ("expires before later", json!({"expires_before": later})),
        ("expires after later", json!({"expires_after": later})),
        ("bad expires_before", json!({"expires_before": "nope"})),
        ("sort created_at_asc", json!({"sort": "created_at_asc"})),
        ("sort created_at_desc", json!({"sort": "created_at_desc"})),
        ("sort created_asc", json!({"sort": "created_asc"})),
        ("sort created_desc", json!({"sort": "created_desc"})),
        ("sort created_date", json!({"sort": "created_date"})),
        ("sort id_desc", json!({"sort": "id_desc"})),
        ("sort updated_desc", json!({"sort": "updated_desc"})),
        ("sort expires_asc", json!({"sort": "expires_asc"})),
        ("sort expires_desc", json!({"sort": "expires_desc"})),
        ("sort last_used_asc", json!({"sort": "last_used_asc"})),
        ("sort last_used_desc", json!({"sort": "last_used_desc"})),
        ("sort expires_at_asc (not a key)", json!({"sort": "expires_at_asc"})),
        ("sort name_asc", json!({"sort": "name_asc"})),
        ("sort name_desc", json!({"sort": "name_desc"})),
        ("sort unknown", json!({"sort": "colour"})),
        ("page 2", json!({"per_page": 2, "page": 2})),
        ("own user_id", json!({"user_id": al})),
        ("other user_id", json!({"user_id": bo})),
        ("combined", json!({"state": "active", "sort": "name_desc", "expires_after": soon})),
    ];
    for (label, q) in filters {
        s.step(&format!("list: {label}"), GET, list, Some(&al_t), q, "token").await;
    }
    s.step("admin list by user", GET, list, Some(&admin), json!({"user_id": al, "sort": "created_at_asc"}), "token").await;
    s.step("admin list unknown user", GET, list, Some(&admin), json!({"user_id": 0}), "token").await;
    s.step("admin list blank user", GET, &format!("{list}?user_id="), Some(&admin), json!(null), "token").await;

    // Showing, rotating and revoking someone else's token.
    s.step("show own", GET, &format!("/personal_access_tokens/{soon_id}"), Some(&al_t), json!(null), "token").await;
    s.step("show other's", GET, &format!("/personal_access_tokens/{soon_id}"), Some(&bo_t), json!(null), "token").await;
    s.step("show unknown as non-admin", GET, "/personal_access_tokens/0", Some(&bo_t), json!(null), "token").await;
    s.step("show unknown as admin", GET, "/personal_access_tokens/0", Some(&admin), json!(null), "token").await;
    s.step("rotate other's", POST, &format!("/personal_access_tokens/{soon_id}/rotate"), Some(&bo_t), json!(null), "token").await;
    s.step("rotate unknown as admin", POST, "/personal_access_tokens/0/rotate", Some(&admin), json!(null), "token").await;
    s.step("rotate revoked", POST, &format!("/personal_access_tokens/{gone_id}/rotate"), Some(&admin), json!(null), "token").await;
    s.step("rotate with past expiry", POST, &format!("/personal_access_tokens/{later_id}/rotate"), Some(&al_t), json!({"expires_at": yesterday}), "token").await;
    s.step("rotate with bad expiry", POST, &format!("/personal_access_tokens/{later_id}/rotate"), Some(&al_t), json!({"expires_at": "x"}), "token").await;
    let rot = s.step("rotate own", POST, &format!("/personal_access_tokens/{later_id}/rotate"), Some(&al_t), json!({"expires_at": far}), "token").await;
    s.step("old after rotate", GET, &format!("/personal_access_tokens/{later_id}"), Some(&al_t), json!(null), "token").await;
    let _ = rot;
    s.step("revoke other's", DELETE, &format!("/personal_access_tokens/{none_id}"), Some(&bo_t), json!(null), "token").await;
    s.step("revoke unknown", DELETE, "/personal_access_tokens/0", Some(&bo_t), json!(null), "token").await;
    s.step("revoke revoked", DELETE, &format!("/personal_access_tokens/{gone_id}"), Some(&al_t), json!(null), "token").await;
    s.step("revoke bad id", DELETE, "/personal_access_tokens/abc", Some(&al_t), json!(null), "token").await;

    // The token's own endpoints.
    let gpath = s.name("pat");
    let g = s.step("group", POST, "/groups", Some(&admin), json!({"name": gpath, "path": gpath}), "namespace").await;
    let sub = s.step("subgroup", POST, "/groups", Some(&admin), json!({"name": "sub", "path": "sub", "parent_id": g.id()}), "namespace").await;
    let p1 = s.step("project in group", POST, "/projects", Some(&admin), json!({"name": "one", "namespace_id": sub.id()}), "project").await;
    let p2 = s.step("other project", POST, "/projects", Some(&admin), json!({"name": "two", "namespace_id": g.id()}), "project").await;
    s.step("al in group", POST, &format!("/groups/{}/members", g.id()), Some(&admin), json!({"user_id": al, "access_level": 20}), "user").await;
    s.step("al in project", POST, &format!("/projects/{}/members", p1.id()), Some(&admin), json!({"user_id": al, "access_level": 40}), "user").await;
    let _ = p2;
    s.settle().await;
    s.step("self", GET, "/personal_access_tokens/self", Some(&far_t), json!(null), "token").await;
    // (Without `min_access_level` the list holds every public group on the instance.)
    s.step("associations as a guest or more", GET, "/personal_access_tokens/self/associations", Some(&far_t), json!({"min_access_level": 10}), "association").await;
    s.step("associations min level", GET, "/personal_access_tokens/self/associations", Some(&far_t), json!({"min_access_level": 30}), "association").await;
    s.step("associations bad level", GET, "/personal_access_tokens/self/associations", Some(&far_t), json!({"min_access_level": 33}), "association").await;
    s.step("associations paginated", GET, "/personal_access_tokens/self/associations", Some(&far_t), json!({"min_access_level": 10, "per_page": 1}), "association").await;
    s.step("associations page 2", GET, "/personal_access_tokens/self/associations", Some(&far_t), json!({"min_access_level": 10, "per_page": 1, "page": 2}), "association").await;
    let rs = s.step("rotate self", POST, "/personal_access_tokens/self/rotate", Some(&far_t), json!(null), "token").await;
    let far2 = rs.get("token").as_str().unwrap_or_default().to_string();
    s.step("old token after self rotate", GET, "/personal_access_tokens/self", Some(&far_t), json!(null), "token").await;
    s.step("revoke self", DELETE, "/personal_access_tokens/self", Some(&far2), json!(null), "token").await;
    s.step("self after revoke", GET, "/personal_access_tokens/self", Some(&far2), json!(null), "token").await;

    // Impersonation tokens.
    let imps = format!("/users/{al}/impersonation_tokens");
    s.step("impersonation: no scopes", POST, &imps, Some(&admin), json!({"name": "imp"}), "token").await;
    let imp = s.step("impersonation: create", POST, &imps, Some(&admin), json!({"name": "imp", "scopes": ["api", "read_user"], "expires_at": later}), "token").await;
    let imp2 = s.step("impersonation: create another", POST, &imps, Some(&admin), json!({"name": "imp2", "scopes": ["read_api"], "expires_at": soon}), "token").await;
    let imp_t = imp.get("token").as_str().unwrap_or_default().to_string();
    s.step("impersonation: as non-admin", POST, &imps, Some(&bo_t), json!({"name": "imp", "scopes": ["api"]}), "token").await;
    s.step("impersonation: acts as the user", GET, "/user", Some(&imp_t), json!(null), "user").await;
    s.step("impersonation: self", GET, "/personal_access_tokens/self", Some(&imp_t), json!(null), "token").await;
    s.step("impersonation: revoke self", DELETE, "/personal_access_tokens/self", Some(&imp_t), json!(null), "token").await;
    s.step("impersonation: in the pat list", GET, list, Some(&al_t), json!(null), "token").await;
    s.step("impersonation: admin pat list", GET, list, Some(&admin), json!({"user_id": al}), "token").await;
    s.step("impersonation: revoke the second", DELETE, &format!("{imps}/{}", imp2.id()), Some(&admin), json!(null), "token").await;
    for st in ["all", "active", "inactive", "bogus"] {
        s.step(&format!("impersonation: list {st}"), GET, &imps, Some(&admin), json!({"state": st}), "token").await;
    }
    s.step("impersonation: show", GET, &format!("{imps}/{}", imp.id()), Some(&admin), json!(null), "token").await;
    s.step("impersonation: show a personal token", GET, &format!("{imps}/{soon_id}"), Some(&admin), json!(null), "token").await;
    s.step("impersonation: show as non-admin", GET, &format!("{imps}/{}", imp.id()), Some(&al_t), json!(null), "token").await;
    s.step("impersonation: rotate via pat api", POST, &format!("/personal_access_tokens/{}/rotate", imp.id()), Some(&admin), json!(null), "token").await;
    s.step("impersonation: user name", GET, "/users", Some(&admin), json!({"username": al_name}), "user").await;
    let _ = far_id;
    s.finish();
}

//! `GET /projects` and `GET /users/:user_id/projects` with every filter, ordering and
//! pagination mode. Queries as an admin stay inside this run's projects with `id_after`;
//! users created by the run see only its projects anyway.

use labrat_conformance::Scenario;
use reqwest::Method;
use serde_json::{Value, json};

const GET: Method = Method::GET;
const POST: Method = Method::POST;
const PUT: Method = Method::PUT;

async fn user_with_token(s: &mut Scenario, base: &str) -> (i64, String) {
    let admin = s.admin();
    let username = s.name(base);
    let u = s
        .step(&format!("create user {base}"), POST, "/users", Some(&admin),
            json!({"username": username, "name": format!("User {base}"), "email": format!("{username}@example.com"),
                   "password": "Password-123-labrat", "skip_confirmation": true}), "user")
        .await;
    let id = u.id();
    let t = s.step(&format!("token {base}"), POST, &format!("/users/{id}/personal_access_tokens"), Some(&admin), json!({"name": "t", "scopes": ["api"]}), "token").await;
    (id, t.get("token").as_str().unwrap().to_string())
}

fn with(base: &Value, extra: Value) -> Value {
    let mut m = base.as_object().cloned().unwrap_or_default();
    for (k, v) in extra.as_object().cloned().unwrap_or_default() {
        m.insert(k, v);
    }
    Value::Object(m)
}

#[tokio::test]
async fn project_lists() {
    let mut s = Scenario::new("project_lists").await;
    let admin = s.admin();
    let tok = Some(admin.as_str());
    let (dana_id, dana) = user_with_token(&mut s, "dana").await;
    let (eli_id, eli) = user_with_token(&mut s, "eli").await;
    let gpath = s.name("pl");
    let run = gpath.trim_start_matches("pl-").to_string();
    let g = s.step("group", POST, "/groups", Some(&admin), json!({"name": format!("Lists {run}"), "path": gpath, "visibility": "public"}), "namespace").await;
    let gid = g.id();
    s.step("dana in group", POST, &format!("/groups/{gid}/members"), Some(&admin), json!({"user_id": dana_id, "access_level": 20}), "member").await;
    let mk = |name: &str, extra: Value| with(&json!({"name": name, "namespace_id": gid}), extra);
    let mut ids = vec![];
    // Projects with a repository first: GitLab touches them again once the repository is
    // set up, in the background.
    for (label, body) in [
        ("alpha", mk("Alpha", json!({"visibility": "public", "topics": ["rust", "cli"], "description": "Searchable thing", "initialize_with_readme": true}))),
        ("delta", mk("Delta", json!({"visibility": "public", "initialize_with_readme": true}))),
        ("beta", mk("Beta", json!({"visibility": "internal", "topics": ["rust"], "issues_access_level": "disabled"}))),
        ("gamma", mk("Gamma", json!({"visibility": "private", "merge_requests_access_level": "disabled"}))),
        ("eps", mk("Epsilon alpha", json!({"visibility": "private", "path": "eps"}))),
    ] {
        let p = s.step(label, POST, "/projects", tok, body, "project").await;
        ids.push(p.id());
        if label == "delta" {
            s.settle().await;
            tokio::time::sleep(std::time::Duration::from_secs(if s.target.recording { 5 } else { 0 })).await;
        }
    }
    let (alpha, delta, beta, gamma, eps) = (ids[0], ids[1], ids[2], ids[3], ids[4]);
    let dana_own = s.step("dana project", POST, "/projects", Some(&dana), json!({"name": format!("Dana {run}"), "visibility": "private"}), "project").await;
    let dana_own_id = dana_own.id();
    s.step("dana in eps", POST, &format!("/projects/{eps}/members"), Some(&admin), json!({"user_id": dana_id, "access_level": 40}), "member").await;
    s.step("code", POST, &format!("/projects/{delta}/repository/commits"), tok, json!({"branch": "main", "commit_message": "Code", "actions": [{"action": "create", "file_path": "main.go", "content": "package main\n"}]}), "commit").await;
    s.step("archive beta", POST, &format!("/projects/{beta}/archive"), tok, json!(null), "project").await;
    s.step("dana stars alpha", POST, &format!("/projects/{alpha}/star"), Some(&dana), json!(null), "project").await;
    s.step("eli stars alpha", POST, &format!("/projects/{alpha}/star"), Some(&eli), json!(null), "project").await;
    s.step("eli stars delta", POST, &format!("/projects/{delta}/star"), Some(&eli), json!(null), "project").await;
    s.step("rename gamma", PUT, &format!("/projects/{gamma}"), tok, json!({"description": "Touched"}), "project").await;
    s.settle().await;

    let after = json!({"id_after": alpha - 1});
    let a = |extra: Value| with(&after, extra);
    for (label, q) in [
        ("all", a(json!(null))),
        ("simple", a(json!({"simple": true}))),
        ("statistics", a(json!({"statistics": true, "per_page": 2}))),
        ("custom attributes", a(json!({"with_custom_attributes": true, "per_page": 1}))),
        ("archived", a(json!({"archived": true}))),
        ("not archived", a(json!({"archived": false}))),
        ("active", a(json!({"active": true}))),
        ("public", a(json!({"visibility": "public"}))),
        ("private", a(json!({"visibility": "private"}))),
        ("bad visibility", a(json!({"visibility": "secret"}))),
        ("search", a(json!({"search": "alpha"}))),
        ("search namespaces", a(json!({"search": format!("Lists {run}"), "search_namespaces": true}))),
        ("search short", a(json!({"search": "a"}))),
        ("issues enabled", a(json!({"with_issues_enabled": true}))),
        ("mrs enabled", a(json!({"with_merge_requests_enabled": true}))),
        ("language", a(json!({"with_programming_language": "Go"}))),
        ("language unknown", a(json!({"with_programming_language": "Cobol"}))),
        ("topic", a(json!({"topic": "rust"}))),
        ("topics", a(json!({"topic": "rust,cli"}))),
        ("topic none", a(json!({"topic": "nope"}))),
        ("id before", a(json!({"id_before": gamma}))),
        ("id window", a(json!({"id_after": delta, "id_before": eps}))),
        ("order id asc", a(json!({"order_by": "id", "sort": "asc"}))),
        ("order name", a(json!({"order_by": "name", "sort": "asc"}))),
        ("order path desc", a(json!({"order_by": "path"}))),
        ("order updated", a(json!({"order_by": "updated_at"}))),
        ("order activity", a(json!({"order_by": "last_activity_at", "sort": "asc"}))),
        ("order stars", a(json!({"order_by": "star_count"}))),
        ("order similarity", a(json!({"order_by": "similarity", "search": "alpha"}))),
        ("order similarity no search", a(json!({"order_by": "similarity"}))),
        // Projects without repositories: every size is 0.
        ("order storage", a(json!({"order_by": "storage_size", "id_after": delta, "id_before": eps}))),
        ("order repository size", a(json!({"order_by": "repository_size", "statistics": true, "id_after": delta, "id_before": eps}))),
        ("bad order", a(json!({"order_by": "nope"}))),
        ("bad sort", a(json!({"sort": "up"}))),
        ("min access", a(json!({"min_access_level": 40}))),
        ("bad min access", a(json!({"min_access_level": 25}))),
        ("page", a(json!({"per_page": 2, "page": 2}))),
        ("keyset", a(json!({"pagination": "keyset", "order_by": "id", "sort": "asc", "per_page": 2}))),
        ("keyset bad order", a(json!({"pagination": "keyset", "order_by": "name", "per_page": 2}))),
        ("updated after", a(json!({"updated_after": "2020-01-01T00:00:00Z"}))),
        ("updated before", a(json!({"updated_before": "2020-01-01T00:00:00Z"}))),
        ("updated order", a(json!({"updated_after": "2020-01-01T00:00:00Z", "order_by": "updated_at"}))),
        ("activity after", a(json!({"last_activity_after": "2020-01-01T00:00:00Z"}))),
        ("activity before", a(json!({"last_activity_before": "2020-01-01T00:00:00Z"}))),
        ("bad date", a(json!({"updated_after": "soon"}))),
        ("storage", a(json!({"repository_storage": "default"}))),
        ("imported", a(json!({"imported": true}))),
        ("owned", a(json!({"owned": true}))),
        ("membership", a(json!({"membership": true}))),
        ("starred", a(json!({"starred": true}))),
        ("pending delete", a(json!({"include_pending_delete": true}))),
        ("hidden", a(json!({"include_hidden": true}))),
        ("marked for deletion", a(json!({"marked_for_deletion_on": "2026-01-01"}))),
        ("bad boolean", a(json!({"archived": "maybe"}))),
    ] {
        s.step(&format!("admin {label}"), GET, "/projects", tok, q, "project").await;
    }
    for (label, who, q) in [
        ("dana", dana.clone(), json!(null)),
        ("dana membership", dana.clone(), json!({"membership": true})),
        ("dana owned", dana.clone(), json!({"owned": true})),
        ("dana starred", dana.clone(), json!({"starred": true})),
        ("dana min access", dana.clone(), json!({"min_access_level": 30})),
        ("dana simple membership", dana.clone(), json!({"membership": true, "simple": true})),
        ("dana statistics", dana.clone(), json!({"membership": true, "statistics": true})),
        ("dana order stars", dana.clone(), json!({"membership": true, "order_by": "star_count", "sort": "desc"})),
        ("dana order storage", dana.clone(), json!({"membership": true, "order_by": "storage_size", "id_after": delta, "id_before": eps})),
        ("eli starred", eli.clone(), json!({"starred": true, "order_by": "id", "sort": "asc"})),
        ("eli search", eli.clone(), json!({"search": run.clone()})),
        ("eli search namespaces", eli.clone(), json!({"search": format!("Lists {run}"), "search_namespaces": true, "order_by": "id"})),
        ("eli pending delete", eli.clone(), json!({"include_pending_delete": true, "starred": true})),
        ("eli storage", eli.clone(), json!({"repository_storage": "default", "starred": true})),
    ] {
        s.step(&format!("{label}"), GET, "/projects", Some(&who), a(q), "project").await;
    }
    s.step("anonymous search", GET, "/projects", None, a(json!({"search": format!("Lists {run}"), "search_namespaces": true})), "project").await;

    // A user's projects.
    for (label, uid, who, q) in [
        ("dana's projects", dana_id, admin.clone(), json!(null)),
        ("dana's projects by dana", dana_id, dana.clone(), json!({"simple": true})),
        ("dana's projects by eli", dana_id, eli.clone(), json!(null)),
        ("dana's projects starred", dana_id, dana.clone(), json!({"starred": true})),
        ("dana's projects statistics", dana_id, admin.clone(), json!({"statistics": true})),
        ("eli's projects", eli_id, admin.clone(), json!(null)),
        ("missing user", 0, admin.clone(), json!(null)),
    ] {
        s.step(label, GET, &format!("/users/{uid}/projects"), Some(&who), q, "project").await;
    }
    s.step("by username", GET, &format!("/users/{}/projects", s.name("dana")), tok, json!(null), "project").await;
    s.step("anonymous user projects", GET, &format!("/users/{dana_id}/projects"), None, json!(null), "project").await;
    let _ = dana_own_id;
    s.finish();
}

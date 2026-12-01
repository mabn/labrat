//! Merge request resource state and label events (`lib/api/resource_state_events.rb`,
//! `resource_label_events.rb`): every way an MR changes state or labels, pagination, single
//! events, deleted labels, and who may read them.

use labrat_conformance::Scenario;
use reqwest::Method;
use serde_json::json;

const GET: Method = Method::GET;
const POST: Method = Method::POST;
const PUT: Method = Method::PUT;
const DELETE: Method = Method::DELETE;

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

#[tokio::test]
async fn mr_resource_events() {
    let mut s = Scenario::new("mr_resource_events").await;
    let admin = s.admin();
    let tok = Some(admin.as_str());
    let gpath = s.name("re");
    let g = s.step("group", POST, "/groups", Some(&admin), json!({"name": gpath, "path": gpath, "visibility": "public"}), "namespace").await;
    let gid = g.id();
    let p = s.step("project", POST, "/projects", tok, json!({"name": "app", "namespace_id": gid, "visibility": "public", "initialize_with_readme": true}), "project").await;
    let pid = p.id();
    let priv_p = s.step("private project", POST, "/projects", tok, json!({"name": "secret", "namespace_id": gid, "visibility": "private", "initialize_with_readme": true}), "project").await;
    let priv_id = priv_p.id();
    let (guest_id, guest) = user_with_token(&mut s, "guest").await;
    let (_, stranger) = user_with_token(&mut s, "stranger").await;
    s.step("guest in private", POST, &format!("/projects/{priv_id}/members"), tok, json!({"user_id": guest_id, "access_level": 10}), "member").await;
    s.step("label bug", POST, &format!("/projects/{pid}/labels"), tok, json!({"name": "bug", "color": "#ff0000"}), "label").await;
    s.step("label doc", POST, &format!("/projects/{pid}/labels"), tok, json!({"name": "doc", "color": "#00ff00", "description": "Docs"}), "label").await;
    s.step("label temp", POST, &format!("/projects/{pid}/labels"), tok, json!({"name": "temp", "color": "#0000ff"}), "label").await;
    s.step("group label", POST, &format!("/groups/{gid}/labels"), tok, json!({"name": "grouped", "color": "#123456"}), "label").await;

    let mrs = format!("/projects/{pid}/merge_requests");
    let branch = |name: &str| json!({"branch": name, "start_branch": "main", "commit_message": format!("On {name}"), "actions": [{"action": "create", "file_path": format!("{name}.txt"), "content": name}]});
    for b in ["one", "two", "three"] {
        s.step(&format!("branch {b}"), POST, &format!("/projects/{pid}/repository/commits"), tok, branch(b), "commit").await;
    }
    s.step("mr one", POST, &mrs, tok, json!({"source_branch": "one", "target_branch": "main", "title": "One", "labels": "bug,doc"}), "mr").await;
    s.step("mr two", POST, &mrs, tok, json!({"source_branch": "two", "target_branch": "main", "title": "Two"}), "mr").await;
    s.step("mr three", POST, &mrs, tok, json!({"source_branch": "three", "target_branch": "main", "title": "Three"}), "mr").await;
    s.settle().await;
    s.poll_mr(pid, 1).await;

    // Labels: set, add, remove, quick actions, a group label.
    s.step("add label", PUT, &format!("{mrs}/1"), tok, json!({"add_labels": "temp,grouped"}), "mr").await;
    s.step("remove label", PUT, &format!("{mrs}/1"), tok, json!({"remove_labels": "bug"}), "mr").await;
    s.step("set labels", PUT, &format!("{mrs}/1"), tok, json!({"labels": "bug"}), "mr").await;
    s.step("quick label", POST, &format!("{mrs}/1/notes"), tok, json!({"body": "/label ~doc ~temp"}), "note").await;
    s.step("quick unlabel", POST, &format!("{mrs}/1/notes"), tok, json!({"body": "/unlabel ~temp"}), "note").await;
    s.step("quick relabel", POST, &format!("{mrs}/1/notes"), tok, json!({"body": "/relabel ~grouped"}), "note").await;
    s.step("delete temp label", DELETE, &format!("/projects/{pid}/labels/temp"), tok, json!(null), "label").await;
    s.settle().await;

    // States: close, reopen, close by quick action, merge, merge by push.
    s.step("close", PUT, &format!("{mrs}/1"), tok, json!({"state_event": "close"}), "mr").await;
    s.step("reopen", PUT, &format!("{mrs}/1"), tok, json!({"state_event": "reopen"}), "mr").await;
    s.step("quick close", POST, &format!("{mrs}/1/notes"), tok, json!({"body": "/close"}), "note").await;
    s.step("quick reopen", POST, &format!("{mrs}/1/notes"), tok, json!({"body": "/reopen"}), "note").await;
    s.poll_mr(pid, 1).await;
    s.step("merge", PUT, &format!("{mrs}/1/merge"), tok, json!(null), "mr").await;
    s.settle().await;
    // Merging two's commit into main by a push merges MR two.
    s.poll_mr(pid, 2).await;
    let two = s.step("two head", GET, &format!("/projects/{pid}/repository/branches/two"), tok, json!(null), "branch").await;
    let sha = two.get("commit")["id"].as_str().unwrap().to_string();
    s.step("force push refused", POST, &format!("/projects/{pid}/repository/commits"), tok, json!({"branch": "main", "commit_message": "Merge two", "start_sha": sha, "force": true, "actions": [{"action": "create", "file_path": "x.txt", "content": "x"}]}), "commit").await;
    let dir = std::env::temp_dir().join(format!("labrat-{}-{}", s.name("re"), if s.target.recording { "gitlab" } else { "labrat" }));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let url = s.clone_url(&format!("{gpath}/app"), &admin);
    s.git(&dir, &["clone", "-q", &url, "repo"]).await;
    let repo = dir.join("repo");
    s.git(&repo, &["merge", "-q", "--no-ff", "-m", "Merge two by push", "origin/two"]).await;
    s.git(&repo, &["push", "-q", "origin", "main"]).await;
    s.settle().await;
    s.poll_mr(pid, 2).await;
    s.step("mr two state", GET, &format!("{mrs}/2"), tok, json!(null), "mr").await;

    // Reading.
    let st = |iid: i64| format!("{mrs}/{iid}/resource_state_events");
    let lb = |iid: i64| format!("{mrs}/{iid}/resource_label_events");
    let states = s.step("state events", GET, &st(1), tok, json!(null), "state_event").await;
    let first_state = states.body[0]["id"].as_i64().unwrap();
    let labels = s.step("label events", GET, &lb(1), tok, json!(null), "label_event").await;
    let first_label = labels.body[0]["id"].as_i64().unwrap();
    s.step("state events two", GET, &st(2), tok, json!(null), "state_event").await;
    s.step("state events none", GET, &st(3), tok, json!(null), "state_event").await;
    s.step("label events none", GET, &lb(3), tok, json!(null), "label_event").await;
    s.step("state events page", GET, &st(1), tok, json!({"per_page": 2, "page": 2}), "state_event").await;
    s.step("label events page", GET, &lb(1), tok, json!({"per_page": 3, "page": 3}), "label_event").await;
    s.step("state event", GET, &format!("{}/{first_state}", st(1)), tok, json!(null), "state_event").await;
    s.step("label event", GET, &format!("{}/{first_label}", lb(1)), tok, json!(null), "label_event").await;
    s.step("state event of other mr", GET, &format!("{}/{first_state}", st(3)), tok, json!(null), "state_event").await;
    s.step("label event of other mr", GET, &format!("{}/{first_label}", lb(3)), tok, json!(null), "label_event").await;
    s.step("state event missing", GET, &format!("{}/0", st(1)), tok, json!(null), "state_event").await;
    s.step("label event bad id", GET, &format!("{}/abc", lb(1)), tok, json!(null), "label_event").await;
    s.step("missing mr", GET, &st(99), tok, json!(null), "state_event").await;
    s.step("missing mr labels", GET, &lb(99), tok, json!(null), "label_event").await;
    s.step("anonymous", GET, &st(1), None, json!(null), "state_event").await;
    s.step("anonymous labels", GET, &lb(1), None, json!(null), "label_event").await;
    s.step("stranger public", GET, &st(1), Some(&stranger), json!(null), "state_event").await;
    s.step("stranger public labels", GET, &lb(1), Some(&stranger), json!(null), "label_event").await;

    // A private project: guests can't read merge requests.
    s.step("private branch", POST, &format!("/projects/{priv_id}/repository/commits"), tok, branch("p"), "commit").await;
    s.step("private mr", POST, &format!("/projects/{priv_id}/merge_requests"), tok, json!({"source_branch": "p", "target_branch": "main", "title": "P"}), "mr").await;
    s.poll_mr(priv_id, 1).await;
    s.step("private close", PUT, &format!("/projects/{priv_id}/merge_requests/1"), tok, json!({"state_event": "close"}), "mr").await;
    let pst = format!("/projects/{priv_id}/merge_requests/1/resource_state_events");
    s.step("private admin", GET, &pst, tok, json!(null), "state_event").await;
    s.step("private guest", GET, &pst, Some(&guest), json!(null), "state_event").await;
    s.step("private stranger", GET, &pst, Some(&stranger), json!(null), "state_event").await;
    s.step("mrs disabled", PUT, &format!("/projects/{pid}"), tok, json!({"merge_requests_access_level": "disabled"}), "project").await;
    s.step("disabled admin", GET, &st(1), tok, json!(null), "state_event").await;
    s.step("disabled stranger", GET, &lb(1), Some(&stranger), json!(null), "label_event").await;
    s.finish();
}

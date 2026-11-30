//! `PUT /projects/:id/repository/submodules/:submodule` (`lib/api/submodules.rb`): moving a
//! submodule's commit, the commit it makes, and every error.

use labrat_conformance::Scenario;
use reqwest::Method;
use serde_json::json;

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

#[tokio::test]
async fn repository_submodules() {
    let mut s = Scenario::new("repository_submodules").await;
    let admin = s.admin();
    let gpath = s.name("sub");
    let g = s.step("group", POST, "/groups", Some(&admin), json!({"name": gpath, "path": gpath}), "namespace").await;
    let p = s.step("project", POST, "/projects", Some(&admin), json!({"name": "app", "namespace_id": g.id()}), "project").await;
    let pid = p.id();
    let empty = s.step("empty project", POST, "/projects", Some(&admin), json!({"name": "empty", "namespace_id": g.id()}), "project").await;
    let (rep_id, reporter) = user_with_token(&mut s, "rep").await;
    let (dev_id, dev) = user_with_token(&mut s, "dev").await;
    for (id, level, who) in [(rep_id, 20, "reporter"), (dev_id, 30, "developer")] {
        s.step(&format!("add {who}"), POST, &format!("/projects/{pid}/members"), Some(&admin), json!({"user_id": id, "access_level": level}), "member").await;
    }

    let dir = std::env::temp_dir().join(format!("labrat-{}-{}", s.name("sub"), if s.target.recording { "gitlab" } else { "labrat" }));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let repo = dir.join("repo");
    s.git(&dir, &["init", "-q", "-b", "main", "repo"]).await;
    std::fs::write(repo.join("README.md"), "# App\n").unwrap();
    std::fs::create_dir_all(repo.join("docs")).unwrap();
    std::fs::write(repo.join("docs/a.md"), "a\n").unwrap();
    std::fs::write(repo.join(".gitmodules"), "[submodule \"vendor/lib\"]\n\tpath = vendor/lib\n\turl = https://example.com/lib.git\n[submodule \"top\"]\n\tpath = top\n\turl = https://example.com/top.git\n").unwrap();
    s.git(&repo, &["add", "-A"]).await;
    let one = "1111111111111111111111111111111111111111";
    s.git(&repo, &["update-index", "--add", "--cacheinfo", &format!("160000,{one},vendor/lib")]).await;
    s.git(&repo, &["update-index", "--add", "--cacheinfo", &format!("160000,{one},top")]).await;
    s.git(&repo, &["commit", "-q", "-m", "Base"]).await;
    s.git(&repo, &["branch", "other"]).await;
    let url = s.clone_url(&format!("{gpath}/app"), &admin);
    s.git(&repo, &["push", "-q", &url, "main", "other"]).await;
    s.settle().await;

    let sub = |name: &str| format!("/projects/{pid}/repository/submodules/{}", url::form_urlencoded::byte_serialize(name.as_bytes()).collect::<String>());
    let two = "2222222222222222222222222222222222222222";
    let tok = Some(admin.as_str());
    for (label, name, body) in [
        ("update", "vendor/lib", json!({"branch": "main", "commit_sha": two})),
        ("update top message", "top", json!({"branch": "main", "commit_sha": two, "commit_message": "Bump top"})),
        ("same commit", "top", json!({"branch": "main", "commit_sha": two})),
        ("blank message", "vendor/lib", json!({"branch": "main", "commit_sha": "3333333333333333333333333333333333333333", "commit_message": ""})),
        ("not a submodule", "README.md", json!({"branch": "main", "commit_sha": two})),
        ("directory", "docs", json!({"branch": "main", "commit_sha": two})),
        ("missing path", "nope", json!({"branch": "main", "commit_sha": two})),
        ("missing nested", "vendor/nope", json!({"branch": "main", "commit_sha": two})),
        ("short sha", "vendor/lib", json!({"branch": "main", "commit_sha": "4444444"})),
        ("bad sha", "vendor/lib", json!({"branch": "main", "commit_sha": "zzzz"})),
        ("upper sha", "vendor/lib", json!({"branch": "main", "commit_sha": "ABCDEFABCDEFABCDEFABCDEFABCDEFABCDEFABCD"})),
        ("missing branch", "vendor/lib", json!({"branch": "nope", "commit_sha": two})),
        ("other branch", "vendor/lib", json!({"branch": "other", "commit_sha": two})),
        ("no branch", "vendor/lib", json!({"commit_sha": two})),
        ("no sha", "vendor/lib", json!({"branch": "main"})),
        ("blank sha", "vendor/lib", json!({"branch": "main", "commit_sha": ""})),
        ("nothing", "vendor/lib", json!({})),
    ] {
        s.step(label, PUT, &sub(name), tok, body, "commit").await;
    }
    s.step("unencoded slash", PUT, &format!("/projects/{pid}/repository/submodules/vendor/lib"), tok, json!({"branch": "main", "commit_sha": two}), "commit").await;
    s.step("reporter", PUT, &sub("vendor/lib"), Some(&reporter), json!({"branch": "main", "commit_sha": two}), "commit").await;
    s.step("developer protected", PUT, &sub("vendor/lib"), Some(&dev), json!({"branch": "main", "commit_sha": "5555555555555555555555555555555555555555"}), "commit").await;
    s.step("developer branch", PUT, &sub("vendor/lib"), Some(&dev), json!({"branch": "other", "commit_sha": "5555555555555555555555555555555555555555"}), "commit").await;
    s.step("anonymous", PUT, &sub("vendor/lib"), None, json!({"branch": "main", "commit_sha": two}), "commit").await;
    s.step("empty repository", PUT, &format!("/projects/{}/repository/submodules/x", empty.id()), tok, json!({"branch": "main", "commit_sha": two}), "commit").await;
    s.step("missing project", PUT, "/projects/0/repository/submodules/x", tok, json!({"branch": "main", "commit_sha": two}), "commit").await;
    s.step("tree", GET, &format!("/projects/{pid}/repository/tree"), tok, json!({"ref": "main", "recursive": true}), "tree").await;
    s.step("commits", GET, &format!("/projects/{pid}/repository/commits"), tok, json!({"ref_name": "main"}), "commit").await;
    s.finish();
}

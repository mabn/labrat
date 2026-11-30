//! `lib/api/files.rb` in full: get, head, raw (content types and dispositions by content),
//! blame and its head, create, update and delete with every validation error, permission
//! and branch case.

use labrat_conformance::Scenario;
use reqwest::Method;
use serde_json::json;

const GET: Method = Method::GET;
const POST: Method = Method::POST;
const PUT: Method = Method::PUT;
const DELETE: Method = Method::DELETE;
const HEAD: Method = Method::HEAD;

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

fn b64(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}

fn enc(path: &str) -> String {
    url::form_urlencoded::byte_serialize(path.as_bytes()).collect::<String>().replace('+', "%20")
}

#[tokio::test]
async fn repository_files() {
    let mut s = Scenario::new("repository_files").await;
    let admin = s.admin();
    let gpath = s.name("files");
    let g = s.step("group", POST, "/groups", Some(&admin), json!({"name": gpath, "path": gpath}), "namespace").await;
    let p = s.step("project", POST, "/projects", Some(&admin), json!({"name": "app", "namespace_id": g.id(), "initialize_with_readme": true}), "project").await;
    let pid = p.id();
    let (guest_id, guest) = user_with_token(&mut s, "guest").await;
    let (rep_id, reporter) = user_with_token(&mut s, "rep").await;
    let (dev_id, dev) = user_with_token(&mut s, "dev").await;
    for (id, level, who) in [(guest_id, 10, "guest"), (rep_id, 20, "reporter"), (dev_id, 30, "developer")] {
        s.step(&format!("add {who}"), POST, &format!("/projects/{pid}/members"), Some(&admin), json!({"user_id": id, "access_level": level}), "member").await;
    }
    let f = format!("/projects/{pid}/repository/files");
    let tok = Some(admin.as_str());

    // Files of every kind, through the API.
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("docs/plain.txt", b"hello\nworld\n".to_vec()),
        ("docs/page.html", b"<!DOCTYPE html><p>x</p>\n".to_vec()),
        ("docs/page.xhtml", b"<html xmlns=\"http://www.w3.org/1999/xhtml\"><body/></html>\n".to_vec()),
        ("docs/data.json", b"{\"a\": 1}\n".to_vec()),
        ("docs/notes.md", b"# Notes\n".to_vec()),
        ("img/pic.png", b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89".to_vec()),
        ("img/vector.svg", b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>".to_vec()),
        ("bin/blob.bin", b"\x00\x01\x02\xff".to_vec()),
        ("bin/empty", vec![]),
        ("docs/manual.pdf", b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n".to_vec()),
        ("a dir/zażółć ünï.txt", "utf ✓\n".as_bytes().to_vec()),
    ];
    let actions: Vec<serde_json::Value> = files
        .iter()
        .map(|(path, data)| json!({"action": "create", "file_path": path, "content": b64(data), "encoding": "base64"}))
        .collect();
    let c = s.step("commit files", POST, &format!("/projects/{pid}/repository/commits"), tok, json!({"branch": "main", "commit_message": "Files", "actions": actions}), "commit").await;
    let first = c.get("id").as_str().unwrap().to_string();

    // Get and head.
    for (path, _) in &files {
        s.step(&format!("get {path}"), GET, &format!("{f}/{}", enc(path)), tok, json!({"ref": "main"}), "file").await;
    }
    for (label, path, q) in [
        ("get no ref", "docs/plain.txt", json!(null)),
        ("get ref sha", "docs/plain.txt", json!({"ref": first})),
        ("get ref tag-like", "docs/plain.txt", json!({"ref": "HEAD"})),
        ("get missing ref", "docs/plain.txt", json!({"ref": "nope"})),
        ("get missing file", "docs/nope.txt", json!({"ref": "main"})),
        ("get directory", "docs", json!({"ref": "main"})),
        ("get leading slash", "/docs/plain.txt", json!({"ref": "main"})),
        ("get empty ref", "docs/plain.txt", json!({"ref": ""})),
    ] {
        s.step(label, GET, &format!("{f}/{}", enc(path)), tok, q, "file").await;
    }
    s.step("get unencoded slash", GET, &format!("{f}/docs/plain.txt"), tok, json!({"ref": "main"}), "file").await;
    for (label, path, q) in [
        ("head", "docs/plain.txt", json!({"ref": "main"})),
        ("head utf", "a dir/zażółć ünï.txt", json!({"ref": "main"})),
        ("head missing", "docs/nope.txt", json!({"ref": "main"})),
        ("head no ref", "docs/plain.txt", json!(null)),
        ("head missing ref", "docs/plain.txt", json!({"ref": "nope"})),
    ] {
        let r = s.send(HEAD, &format!("{f}/{}?{}", enc(path), q.as_object().map(|m| m.iter().map(|(k, v)| format!("{k}={}", v.as_str().unwrap())).collect::<Vec<_>>().join("&")).unwrap_or_default()), tok, json!(null)).await;
        let mut hs = serde_json::Map::new();
        for h in ["x-gitlab-file-name", "x-gitlab-file-path", "x-gitlab-size", "x-gitlab-encoding", "x-gitlab-content-sha256", "x-gitlab-ref", "x-gitlab-blob-id", "x-gitlab-commit-id", "x-gitlab-last-commit-id", "x-gitlab-execute-filemode", "content-type"] {
            if let Some(v) = r.headers.get(h) {
                hs.insert(h.into(), json!(String::from_utf8_lossy(v.as_bytes())));
            }
        }
        let res = labrat_conformance::Res { status: r.status, headers: r.headers.clone(), body: serde_json::Value::Object(hs) };
        s.record(label, &HEAD, &format!("{f}/{}", enc(path)), &res, "file");
    }
    s.step("get guest", GET, &format!("{f}/{}", enc("docs/plain.txt")), Some(&guest), json!({"ref": "main"}), "file").await;
    s.step("get reporter", GET, &format!("{f}/{}", enc("docs/plain.txt")), Some(&reporter), json!({"ref": "main"}), "file").await;

    // Raw: what Workhorse makes of each kind of content.
    for (path, _) in &files {
        s.step_download_token(&format!("raw {path}"), &format!("/api/v4{f}/{}/raw?ref=main", enc(path)), &admin).await;
    }
    s.step_download_token("raw no ref", &format!("/api/v4{f}/{}/raw", enc("docs/plain.txt")), &admin).await;
    s.step_download_token("raw leading slash", &format!("/api/v4{f}/{}/raw", enc("/docs/plain.txt")), &admin).await;
    s.step_download_token("raw missing", &format!("/api/v4{f}/{}/raw", enc("nope")), &admin).await;
    s.step_download_token("raw missing ref", &format!("/api/v4{f}/{}/raw?ref=nope", enc("docs/plain.txt")), &admin).await;
    s.step_download_token("raw lfs plain", &format!("/api/v4{f}/{}/raw?lfs=true", enc("docs/plain.txt")), &admin).await;
    s.step_download_token("raw bad lfs", &format!("/api/v4{f}/{}/raw?lfs=x", enc("docs/plain.txt")), &admin).await;
    s.step_download_token("raw guest", &format!("/api/v4{f}/{}/raw", enc("docs/plain.txt")), &guest).await;

    // Blame.
    s.step("blame", GET, &format!("{f}/{}/blame", enc("docs/plain.txt")), tok, json!({"ref": "main"}), "blame").await;
    s.step("blame range", GET, &format!("{f}/{}/blame", enc("docs/plain.txt")), tok, json!({"ref": "main", "range[start]": 2, "range[end]": 2}), "blame").await;
    s.step("blame bad range", GET, &format!("{f}/{}/blame", enc("docs/plain.txt")), tok, json!({"ref": "main", "range[start]": 2, "range[end]": 1}), "blame").await;
    s.step("blame zero range", GET, &format!("{f}/{}/blame", enc("docs/plain.txt")), tok, json!({"ref": "main", "range[start]": 0, "range[end]": 1}), "blame").await;
    s.step("blame half range", GET, &format!("{f}/{}/blame", enc("docs/plain.txt")), tok, json!({"ref": "main", "range[start]": 1}), "blame").await;
    s.step("blame no ref", GET, &format!("{f}/{}/blame", enc("docs/plain.txt")), tok, json!(null), "blame").await;
    s.step("blame binary", GET, &format!("{f}/{}/blame", enc("bin/blob.bin")), tok, json!({"ref": "main"}), "blame").await;
    s.step("blame empty", GET, &format!("{f}/{}/blame", enc("bin/empty")), tok, json!({"ref": "main"}), "blame").await;

    // Create.
    let cr = |label: &'static str, path: &'static str, body: serde_json::Value| (label, path, body);
    for (label, path, body) in [
        cr("create", "new/one.txt", json!({"branch": "main", "commit_message": "Add one", "content": "one\n"})),
        cr("create base64", "new/two.bin", json!({"branch": "main", "commit_message": "Add two", "content": b64(b"\x00\xff"), "encoding": "base64"})),
        cr("create exec", "new/run.sh", json!({"branch": "main", "commit_message": "Add run", "content": "#!/bin/sh\n", "execute_filemode": true})),
        cr("create exec string", "new/run2.sh", json!({"branch": "main", "commit_message": "Add run2", "content": "x", "execute_filemode": "false"})),
        cr("create bad exec", "new/run3.sh", json!({"branch": "main", "commit_message": "Add run3", "content": "x", "execute_filemode": "yes"})),
        cr("create author", "new/author.txt", json!({"branch": "main", "commit_message": "Authored", "content": "a", "author_name": "Someone Else", "author_email": "else@example.com"})),
        cr("create new branch", "new/branch.txt", json!({"branch": "topic", "start_branch": "main", "commit_message": "On topic", "content": "t"})),
        cr("create missing start", "new/x.txt", json!({"branch": "topic2", "start_branch": "nope", "commit_message": "x", "content": "t"})),
        cr("create no start", "new/x.txt", json!({"branch": "topic3", "commit_message": "x", "content": "t"})),
        cr("create existing", "docs/plain.txt", json!({"branch": "main", "commit_message": "x", "content": "t"})),
        cr("create under file", "docs/plain.txt/inner", json!({"branch": "main", "commit_message": "x", "content": "t"})),
        cr("create over dir", "docs", json!({"branch": "main", "commit_message": "x", "content": "t"})),
        cr("create no branch", "new/x.txt", json!({"commit_message": "x", "content": "t"})),
        cr("create blank branch", "new/x.txt", json!({"branch": "", "commit_message": "x", "content": "t"})),
        cr("create no message", "new/x.txt", json!({"branch": "main", "content": "t"})),
        cr("create no content", "new/x.txt", json!({"branch": "main", "commit_message": "x"})),
        cr("create null content", "new/null.txt", json!({"branch": "main", "commit_message": "x", "content": null})),
        cr("create empty content", "new/empty.txt", json!({"branch": "main", "commit_message": "Empty", "content": ""})),
        cr("create bad encoding", "new/x.txt", json!({"branch": "main", "commit_message": "x", "content": "t", "encoding": "hex"})),
        cr("create bad base64", "new/x.txt", json!({"branch": "main", "commit_message": "x", "content": "!!!", "encoding": "base64"})),
        cr("create number branch", "new/x.txt", json!({"branch": 5, "commit_message": "x", "content": "t"})),
        cr("create array message", "new/x.txt", json!({"branch": "main", "commit_message": ["x"], "content": "t"})),
        cr("create number content", "new/num.txt", json!({"branch": "main", "commit_message": "Number", "content": 42})),
        cr("create bad branch name", "new/x.txt", json!({"branch": "bad..name", "start_branch": "main", "commit_message": "x", "content": "t"})),
        cr("create last commit id", "new/last.txt", json!({"branch": "main", "commit_message": "Last", "content": "t", "last_commit_id": "0000000000000000000000000000000000000000"})),
    ] {
        s.step(label, POST, &format!("{f}/{}", enc(path)), tok, body, "file").await;
    }
    s.step("create guest", POST, &format!("{f}/{}", enc("new/g.txt")), Some(&guest), json!({"branch": "main", "commit_message": "x", "content": "t"}), "file").await;
    s.step("create reporter", POST, &format!("{f}/{}", enc("new/r.txt")), Some(&reporter), json!({"branch": "main", "commit_message": "x", "content": "t"}), "file").await;
    s.step("create dev protected", POST, &format!("{f}/{}", enc("new/d.txt")), Some(&dev), json!({"branch": "main", "commit_message": "x", "content": "t"}), "file").await;
    s.step("create dev branch", POST, &format!("{f}/{}", enc("new/d.txt")), Some(&dev), json!({"branch": "dev-topic", "start_branch": "main", "commit_message": "Dev", "content": "t"}), "file").await;
    s.step("create anonymous", POST, &format!("{f}/{}", enc("new/a.txt")), None, json!({"branch": "main", "commit_message": "x", "content": "t"}), "file").await;
    s.step("form create", POST, &format!("{f}/{}?branch=main&commit_message=Form&content=form", enc("new/form.txt")), tok, json!(null), "file").await;

    // Update.
    let blob = s.step("current", GET, &format!("{f}/{}", enc("new/one.txt")), tok, json!({"ref": "main"}), "file").await;
    let last = blob.get("last_commit_id").as_str().unwrap().to_string();
    for (label, path, body) in [
        cr("update", "new/one.txt", json!({"branch": "main", "commit_message": "Update one", "content": "one v2\n"})),
        cr("update same", "new/one.txt", json!({"branch": "main", "commit_message": "Same", "content": "one v2\n"})),
        cr("update stale", "new/one.txt", json!({"branch": "main", "commit_message": "Stale", "content": "v3", "last_commit_id": last})),
        cr("update bad last", "new/one.txt", json!({"branch": "main", "commit_message": "x", "content": "v3", "last_commit_id": "nope"})),
        cr("update missing", "new/none.txt", json!({"branch": "main", "commit_message": "x", "content": "t"})),
        cr("update exec only", "new/run.sh", json!({"branch": "main", "commit_message": "Not exec", "content": "#!/bin/sh\n", "execute_filemode": false})),
        cr("update no content", "new/one.txt", json!({"branch": "main", "commit_message": "x"})),
        cr("update dir", "docs", json!({"branch": "main", "commit_message": "x", "content": "t"})),
        cr("update missing branch", "new/one.txt", json!({"branch": "nope", "commit_message": "x", "content": "t"})),
        cr("update to new branch", "new/one.txt", json!({"branch": "topic4", "start_branch": "main", "commit_message": "On topic4", "content": "v4"})),
        cr("update existing branch with start", "new/one.txt", json!({"branch": "topic", "start_branch": "main", "commit_message": "x", "content": "v5"})),
    ] {
        s.step(label, PUT, &format!("{f}/{}", enc(path)), tok, body, "file").await;
    }

    // Delete.
    let blob = s.step("before delete", GET, &format!("{f}/{}", enc("new/two.bin")), tok, json!({"ref": "main"}), "file").await;
    let last = blob.get("last_commit_id").as_str().unwrap().to_string();
    for (label, path, body, who) in [
        ("delete no branch", "new/two.bin", json!({"commit_message": "x"}), admin.clone()),
        ("delete no message", "new/two.bin", json!({"branch": "main"}), admin.clone()),
        ("delete blank branch", "new/two.bin", json!({"branch": "", "commit_message": "x"}), admin.clone()),
        ("delete missing", "new/none.bin", json!({"branch": "main", "commit_message": "x"}), admin.clone()),
        ("delete dir", "docs", json!({"branch": "main", "commit_message": "x"}), admin.clone()),
        ("delete reporter", "new/two.bin", json!({"branch": "main", "commit_message": "x"}), reporter.clone()),
        ("delete dev protected", "new/two.bin", json!({"branch": "main", "commit_message": "x"}), dev.clone()),
        ("delete stale", "new/two.bin", json!({"branch": "main", "commit_message": "x", "last_commit_id": first.clone()}), admin.clone()),
        ("delete bad last", "new/two.bin", json!({"branch": "main", "commit_message": "x", "last_commit_id": "abc"}), admin.clone()),
        ("delete", "new/two.bin", json!({"branch": "main", "commit_message": "Remove two", "last_commit_id": last.clone(), "author_name": "Rem Over", "author_email": "rem@example.com"}), admin.clone()),
        ("delete again", "new/two.bin", json!({"branch": "main", "commit_message": "x"}), admin.clone()),
        ("delete to new branch", "new/run.sh", json!({"branch": "topic5", "start_branch": "main", "commit_message": "Remove run"}), admin.clone()),
        ("delete missing start", "new/run.sh", json!({"branch": "topic6", "start_branch": "nope", "commit_message": "x"}), admin.clone()),
        ("delete dev branch", "new/d.txt", json!({"branch": "dev-topic", "commit_message": "Dev removes"}), dev.clone()),
    ] {
        s.step(label, DELETE, &format!("{f}/{}", enc(path)), Some(&who), body, "file").await;
    }
    s.step("commit after delete", GET, &format!("/projects/{pid}/repository/commits/main"), tok, json!(null), "commit").await;
    s.step("tree after", GET, &format!("/projects/{pid}/repository/tree"), tok, json!({"path": "new"}), "tree").await;

    // A body that isn't JSON.
    let r = s.send_raw(POST, &format!("{f}/{}", enc("new/bad.txt")), tok, "application/json", b"{not json").await;
    s.record("invalid json", &POST, &format!("{f}/{}", enc("new/bad.txt")), &r, "file");
    s.finish();
}

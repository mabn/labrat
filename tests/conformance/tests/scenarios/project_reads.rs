//! The read endpoints of `lib/api/projects.rb` about one project (show with its options,
//! users, groups, share locations, invited groups, forks, starrers, languages, transfer
//! locations, storage, pages access) plus statistics, snapshot and avatar, and the writes
//! their data comes from: starring and sharing with groups.

use labrat_conformance::Scenario;
use reqwest::Method;
use serde_json::json;

const GET: Method = Method::GET;
const POST: Method = Method::POST;
const DELETE: Method = Method::DELETE;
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

const MIT: &str = "MIT License\n\nCopyright (c) 2026 Labrat\n\nPermission is hereby granted, free of charge, to any person obtaining a copy\nof this software and associated documentation files (the \"Software\"), to deal\nin the Software without restriction, including without limitation the rights\nto use, copy, modify, merge, publish, distribute, sublicense, and/or sell\ncopies of the Software, and to permit persons to whom the Software is\nfurnished to do so, subject to the following conditions:\n\nThe above copyright notice and this permission notice shall be included in all\ncopies or substantial portions of the Software.\n\nTHE SOFTWARE IS PROVIDED \"AS IS\", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR\nIMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,\nFITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE\nAUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER\nLIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,\nOUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE\nSOFTWARE.\n";

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\rIDATx\x9cc\x00\x01\x00\x00\x05\x00\x01\r\n-\xb4\x00\x00\x00\x00IEND\xaeB`\x82";

#[tokio::test]
async fn project_reads() {
    let mut s = Scenario::new("project_reads").await;
    let admin = s.admin();
    let tok = Some(admin.as_str());
    let gpath = s.name("pr");
    let g = s.step("group", POST, "/groups", Some(&admin), json!({"name": gpath, "path": gpath, "visibility": "public"}), "namespace").await;
    let gid = g.id();
    let sub = s.step("subgroup", POST, "/groups", Some(&admin), json!({"name": "sub", "path": "sub", "parent_id": gid, "visibility": "public"}), "namespace").await;
    let share_path = s.name("share");
    let sg = s.step("share group", POST, "/groups", Some(&admin), json!({"name": share_path, "path": share_path, "visibility": "private"}), "namespace").await;
    let sgid = sg.id();
    let other_path = s.name("other");
    let og = s.step("other group", POST, "/groups", Some(&admin), json!({"name": other_path, "path": other_path, "visibility": "public"}), "namespace").await;
    let ogid = og.id();
    let fresh_path = s.name("fresh");
    s.step("fresh group", POST, "/groups", Some(&admin), json!({"name": fresh_path, "path": fresh_path, "visibility": "private"}), "namespace").await;
    let (alice_id, alice) = user_with_token(&mut s, "alice").await;
    let (bob_id, bob) = user_with_token(&mut s, "bob").await;
    let (carol_id, carol) = user_with_token(&mut s, "carol").await;
    let p = s.step("project", POST, "/projects", Some(&admin), json!({"name": "Alpha", "path": "alpha", "namespace_id": sub.id(), "visibility": "private", "description": "The alpha", "topics": ["t1", "t2"], "initialize_with_readme": true}), "project").await;
    let pid = p.id();
    let pubp = s.step("public project", POST, "/projects", Some(&admin), json!({"name": "Gamma", "path": "gamma", "namespace_id": gid, "visibility": "public"}), "project").await;
    let pub_id = pubp.id();
    s.step("add alice", POST, &format!("/projects/{pid}/members"), Some(&admin), json!({"user_id": alice_id, "access_level": 30}), "member").await;
    s.step("add bob to group", POST, &format!("/groups/{gid}/members"), Some(&admin), json!({"user_id": bob_id, "access_level": 20}), "member").await;
    s.step("add carol to share group", POST, &format!("/groups/{sgid}/members"), Some(&admin), json!({"user_id": carol_id, "access_level": 40}), "member").await;
    s.step("add alice to other group", POST, &format!("/groups/{ogid}/members"), Some(&admin), json!({"user_id": alice_id, "access_level": 50}), "member").await;
    // Languages come from the files in the default branch.
    let actions = json!([
        {"action": "create", "file_path": "app/main.rb", "content": "puts 1\n".repeat(40)},
        {"action": "create", "file_path": "web/app.js", "content": "console.log(1);\n".repeat(10)},
        {"action": "create", "file_path": "web/style.css", "content": "a{}\n".repeat(5)},
        {"action": "create", "file_path": "docs/guide.md", "content": "# Guide\n".repeat(50)},
        {"action": "create", "file_path": "vendor/lib.js", "content": "x();\n".repeat(200)},
        {"action": "create", "file_path": "build.gen.go", "content": "// Code generated by x. DO NOT EDIT.\npackage x\n"},
        {"action": "create", "file_path": "script", "content": "#!/usr/bin/env python\nprint(1)\n"},
        {"action": "create", "file_path": "LICENSE", "content": MIT},
    ]);
    s.step("code", POST, &format!("/projects/{pid}/repository/commits"), tok, json!({"branch": "main", "commit_message": "Code", "actions": actions}), "commit").await;
    s.settle().await;
    // Two fetches for the statistics.
    let dir = std::env::temp_dir().join(format!("labrat-{}-{}", s.name("pr"), if s.target.recording { "gitlab" } else { "labrat" }));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let url = s.clone_url(&format!("{gpath}/sub/alpha"), &admin);
    s.git(&dir, &["clone", "-q", &url, "repo"]).await;
    s.git(&dir.join("repo"), &["fetch", "-q", "origin"]).await;
    s.settle().await;
    s.step_upload_with(PUT, "avatar upload", &format!("/projects/{pub_id}"), tok, "avatar", "logo.png", "image/png", PNG, "project").await;
    s.step_upload_with(PUT, "avatar not an image", &format!("/projects/{pub_id}"), tok, "avatar", "logo.txt", "text/plain", b"text", "project").await;

    // Stars.
    let star = |id: i64| format!("/projects/{id}/star");
    let unstar = |id: i64| format!("/projects/{id}/unstar");
    s.step("alice stars", POST, &star(pid), Some(&alice), json!(null), "project").await;
    s.step("alice stars again", POST, &star(pid), Some(&alice), json!(null), "project").await;
    s.step("bob stars private", POST, &star(pid), Some(&bob), json!(null), "project").await;
    s.step("carol stars private", POST, &star(pid), Some(&carol), json!(null), "project").await;
    s.step("bob stars public", POST, &star(pub_id), Some(&bob), json!(null), "project").await;
    s.step("carol stars public", POST, &star(pub_id), Some(&carol), json!(null), "project").await;
    s.step("carol unstars public", POST, &unstar(pub_id), Some(&carol), json!(null), "project").await;
    s.step("carol unstars again", POST, &unstar(pub_id), Some(&carol), json!(null), "project").await;
    s.step("anonymous star", POST, &star(pub_id), None, json!(null), "project").await;
    s.step("star missing", POST, "/projects/0/star", Some(&alice), json!(null), "project").await;

    // Sharing.
    let share = format!("/projects/{pid}/share");
    for (label, who, body) in [
        ("share no params", admin.clone(), json!({})),
        ("share bad access", admin.clone(), json!({"group_id": sgid, "group_access": 25})),
        ("share missing group", admin.clone(), json!({"group_id": 0, "group_access": 30})),
        ("share bad date", admin.clone(), json!({"group_id": sgid, "group_access": 30, "expires_at": "soon"})),
        ("share past date", admin.clone(), json!({"group_id": sgid, "group_access": 30, "expires_at": "2020-01-01"})),
        ("share by developer", alice.clone(), json!({"group_id": ogid, "group_access": 30})),
        ("share", admin.clone(), json!({"group_id": sgid, "group_access": 30, "expires_at": "2030-01-02"})),
        ("share again", admin.clone(), json!({"group_id": sgid, "group_access": 40})),
        ("share own group", admin.clone(), json!({"group_id": gid, "group_access": 30})),
        ("share other", admin.clone(), json!({"group_id": ogid, "group_access": 10})),
    ] {
        s.step(label, POST, &share, Some(&who), body, "group_link").await;
    }
    s.step("share public", POST, &format!("/projects/{pub_id}/share"), tok, json!({"group_id": ogid, "group_access": 20}), "group_link").await;

    // One project.
    let run = gpath.trim_start_matches("pr-").to_string();

    let pr = format!("/projects/{pid}");
    for (label, who, q) in [
        ("show", admin.clone(), json!(null)),
        ("show statistics", admin.clone(), json!({"statistics": true})),
        ("show license", admin.clone(), json!({"license": true})),
        ("show custom attributes", admin.clone(), json!({"with_custom_attributes": true})),
        ("show alice statistics", alice.clone(), json!({"statistics": true})),
        ("show carol shared", carol.clone(), json!(null)),
        ("show bob group", bob.clone(), json!(null)),
        ("show bad statistics", admin.clone(), json!({"statistics": "x"})),
    ] {
        s.step(label, GET, &pr, Some(&who), q, "project").await;
    }
    s.step("show by path", GET, &format!("/projects/{}", url::form_urlencoded::byte_serialize(format!("{gpath}/sub/alpha").as_bytes()).collect::<String>()), tok, json!(null), "project").await;
    s.step("show anonymous private", GET, &pr, None, json!(null), "project").await;
    s.step("show anonymous public", GET, &format!("/projects/{pub_id}"), None, json!({"statistics": true}), "project").await;

    for (label, path, who, q, kind) in [
        ("users", "users", admin.clone(), json!(null), "user"),
        ("users search", "users", admin.clone(), json!({"search": "alice"}), "user"),
        ("users skip", "users", admin.clone(), json!({"skip_users[]": alice_id}), "user"),
        ("users carol", "users", carol.clone(), json!(null), "user"),
        ("groups", "groups", admin.clone(), json!(null), "namespace"),
        ("groups search", "groups", admin.clone(), json!({"search": "sub"}), "namespace"),
        ("groups skip", "groups", admin.clone(), json!({"skip_groups[]": gid}), "namespace"),
        ("groups shared", "groups", admin.clone(), json!({"with_shared": true}), "namespace"),
        ("groups shared min", "groups", admin.clone(), json!({"with_shared": true, "shared_min_access_level": 30}), "namespace"),
        ("groups shared visible", "groups", alice.clone(), json!({"with_shared": true, "shared_visible_only": true}), "namespace"),
        ("groups bad min", "groups", admin.clone(), json!({"with_shared": true, "shared_min_access_level": 25}), "namespace"),
        ("share locations", "share_locations", admin.clone(), json!({"search": run}), "namespace"),
        ("share locations search", "share_locations", admin.clone(), json!({"search": fresh_path}), "namespace"),
        ("share locations alice", "share_locations", alice.clone(), json!({"search": run}), "namespace"),
        ("invited groups", "invited_groups", admin.clone(), json!(null), "namespace"),
        ("invited groups direct", "invited_groups", admin.clone(), json!({"relation[]": "direct"}), "namespace"),
        ("invited groups inherited", "invited_groups", admin.clone(), json!({"relation[]": "inherited"}), "namespace"),
        ("invited groups bad relation", "invited_groups", admin.clone(), json!({"relation[]": "x"}), "namespace"),
        ("invited groups search", "invited_groups", admin.clone(), json!({"search": "share"}), "namespace"),
        ("invited groups min access", "invited_groups", alice.clone(), json!({"min_access_level": 50}), "namespace"),
        ("invited groups carol", "invited_groups", carol.clone(), json!(null), "namespace"),
        ("invited groups custom", "invited_groups", admin.clone(), json!({"with_custom_attributes": true}), "namespace"),
        ("forks", "forks", admin.clone(), json!(null), "project"),
        ("forks simple", "forks", admin.clone(), json!({"simple": true, "owned": true}), "project"),
        ("starrers", "starrers", admin.clone(), json!(null), "star"),
        ("starrers search", "starrers", admin.clone(), json!({"search": "bob"}), "star"),
        ("starrers page", "starrers", alice.clone(), json!({"per_page": 1, "page": 2}), "star"),
        ("languages", "languages", admin.clone(), json!(null), "language"),
        ("languages carol", "languages", carol.clone(), json!(null), "language"),
        ("transfer locations", "transfer_locations", admin.clone(), json!({"search": run}), "namespace"),
        ("transfer locations search", "transfer_locations", admin.clone(), json!({"search": other_path}), "namespace"),
        ("transfer locations alice", "transfer_locations", alice.clone(), json!(null), "namespace"),
        ("storage", "storage", admin.clone(), json!(null), "storage"),
        ("storage alice", "storage", alice.clone(), json!(null), "storage"),
        ("pages access", "pages_access", admin.clone(), json!(null), "pages"),
        ("pages access alice", "pages_access", alice.clone(), json!(null), "pages"),
        ("statistics", "statistics", admin.clone(), json!(null), "statistics"),
        ("statistics alice", "statistics", alice.clone(), json!(null), "statistics"),
        ("statistics carol", "statistics", carol.clone(), json!(null), "statistics"),
        ("statistics bob", "statistics", bob.clone(), json!(null), "statistics"),
        ("avatar", "avatar", admin.clone(), json!(null), "avatar"),
    ] {
        s.step(label, GET, &format!("{pr}/{path}"), Some(&who), q, kind).await;
    }
    for (label, path, kind) in [("public starrers", "starrers", "star"), ("public languages", "languages", "language"), ("public users", "users", "user"), ("public groups", "groups", "namespace"), ("public invited groups", "invited_groups", "namespace"), ("public forks", "forks", "project"), ("public pages access", "pages_access", "pages"), ("public statistics", "statistics", "statistics")] {
        s.step(label, GET, &format!("/projects/{pub_id}/{path}"), None, json!(null), kind).await;
    }
    s.step_download_token("public avatar", &format!("/api/v4/projects/{pub_id}/avatar"), &alice).await;
    s.step_download("public avatar anonymous", &format!("/api/v4/projects/{pub_id}/avatar"), None, false).await;
    s.step("public show avatar", GET, &format!("/projects/{pub_id}"), None, json!(null), "project").await;
    s.step_download("avatar web", &format!("/uploads/-/system/project/avatar/{pub_id}/logo.png"), None, false).await;
    s.step_download("avatar web head", &format!("/uploads/-/system/project/avatar/{pub_id}/logo.png"), None, true).await;
    s.step_download("avatar web missing", &format!("/uploads/-/system/project/avatar/{pub_id}/other.png"), None, false).await;
    s.step_download("private avatar web", &format!("/uploads/-/system/project/avatar/{pid}/logo.png"), None, false).await;
    s.step_archive("snapshot", &format!("{pr}/snapshot"), tok, &[], false).await;
    s.step_archive("snapshot wiki", &format!("{pr}/snapshot?wiki=true"), tok, &[], false).await;
    s.step_archive("snapshot alice", &format!("{pr}/snapshot"), Some(&alice), &[], false).await;

    // Users' lists.
    for (label, path, who) in [
        ("alice starred", format!("/users/{alice_id}/starred_projects"), admin.clone()),
        ("bob starred by bob", format!("/users/{bob_id}/starred_projects"), bob.clone()),
        ("bob starred by anonymous", format!("/users/{bob_id}/starred_projects"), String::new()),
        ("carol starred", format!("/users/{carol_id}/starred_projects"), carol.clone()),
        ("alice contributed", format!("/users/{alice_id}/contributed_projects"), admin.clone()),
        ("missing user starred", "/users/0/starred_projects".into(), admin.clone()),
        ("missing user contributed", "/users/0/contributed_projects".into(), admin.clone()),
    ] {
        let t = if who.is_empty() { None } else { Some(who.as_str()) };
        s.step(&label, GET, &path, t, json!(null), "project").await;
    }
    s.step("alice starred simple", GET, &format!("/users/{alice_id}/starred_projects"), tok, json!({"simple": true, "statistics": true}), "project").await;

    // Unsharing.
    s.step("unshare missing", DELETE, &format!("{pr}/share/0"), tok, json!(null), "group_link").await;
    s.step("unshare by developer", DELETE, &format!("{pr}/share/{sgid}"), Some(&alice), json!(null), "group_link").await;
    s.step("unshare", DELETE, &format!("{pr}/share/{ogid}"), tok, json!(null), "group_link").await;
    s.step("unshare again", DELETE, &format!("{pr}/share/{ogid}"), tok, json!(null), "group_link").await;
    s.step("invited groups after", GET, &format!("{pr}/invited_groups"), tok, json!(null), "namespace").await;
    s.step("disable sharing", PUT, &format!("/groups/{gid}"), tok, json!({"share_with_group_lock": true}), "namespace").await;
    s.step("share locked", POST, &share, tok, json!({"group_id": ogid, "group_access": 10}), "group_link").await;
    s.finish();
}

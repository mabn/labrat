//! `GET /projects/:id/repository/archive[.format]`: formats by path suffix (a `format` query
//! parameter is content negotiation, not the archive format), refs, `ref_type`, `path`,
//! `exclude_paths` and the archive cache that ignores them, `HEAD`, hotlinking protection and
//! who may download. Archives are recorded as what they unpack to (`archive::describe`).

use labrat_conformance::Scenario;
use reqwest::Method;
use serde_json::json;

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
async fn repository_archive() {
    let mut s = Scenario::new("repository_archive").await;
    let admin = s.admin();
    let gpath = s.name("arch");
    let g = s.step("group", POST, "/groups", Some(&admin), json!({"name": gpath, "path": gpath, "visibility": "public"}), "namespace").await;
    let p = s.step("project", POST, "/projects", Some(&admin), json!({"name": "app", "namespace_id": g.id()}), "project").await;
    let pid = p.id();
    let pubp = s.step("public project", POST, "/projects", Some(&admin), json!({"name": "pub", "namespace_id": g.id(), "visibility": "public"}), "project").await;
    let pub_id = pubp.id();
    let empty = s.step("empty project", POST, "/projects", Some(&admin), json!({"name": "empty", "namespace_id": g.id()}), "project").await;
    let empty_id = empty.id();
    let (guest_id, guest) = user_with_token(&mut s, "guest").await;
    let (_, stranger) = user_with_token(&mut s, "stranger").await;
    let (rep_id, reporter) = user_with_token(&mut s, "rep").await;
    s.step("add guest", POST, &format!("/projects/{pid}/members"), Some(&admin), json!({"user_id": guest_id, "access_level": 10}), "member").await;
    s.step("add reporter", POST, &format!("/projects/{pid}/members"), Some(&admin), json!({"user_id": rep_id, "access_level": 20}), "member").await;

    let dir = std::env::temp_dir().join(format!("labrat-{}-{}", s.name("arch"), if s.target.recording { "gitlab" } else { "labrat" }));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let repo = dir.join("repo");
    s.git(&dir, &["init", "-q", "-b", "main", "repo"]).await;
    let w = |rel: &str, content: &[u8]| {
        let path = repo.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    };
    w("README.md", b"# App\n");
    w("src/lib/a.txt", b"hello\n");
    w("src/b.txt", b"b\n");
    w("bin/run.sh", b"#!/bin/sh\necho hi\n");
    w("docs/x/y.md", b"y\n");
    w("empty.txt", b"");
    w("data/blob.bin", b"\x00\x01\x02\xff\xfe");
    w("zażółć dir/ünï file.txt", b"utf\n");
    let long = format!("deep/{}/{}/file-with-a-rather-long-name.txt", "a".repeat(60), "b".repeat(60));
    w(&long, b"long\n");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(repo.join("bin/run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    w(".gitattributes", b"secret.txt export-ignore\nversion.txt export-subst\nsubst.txt export-subst\nprivate/key.txt export-ignore\ninternal export-ignore\n");
    w("private/key.txt", b"key\n");
    w("internal/notes.txt", b"notes\n");
    w("sub/.gitattributes", b"*.tmp export-ignore\nkeep.tmp -export-ignore\n");
    w("sub/a.tmp", b"tmp\n");
    w("sub/keep.tmp", b"keep\n");
    w("sub/real.txt", b"real\n");
    w("subst.txt", b"$Format:%h|%T|%t|%P|%p|%an|%ae|%ad|%aD|%ai|%aI|%at|%cn|%ce|%cd|%ci|%ct|%s|%b|%B|%n|%%|%d|%D$ and $Format:%H$ twice $Format:%s$\n");
    w("secret.txt", b"not exported\n");
    w("version.txt", b"commit $Format:%H$ by $Format:%an$\n");
    s.git(&repo, &["add", "-A"]).await;
    std::os::unix::fs::symlink("src/lib/a.txt", repo.join("link")).unwrap();
    s.git(&repo, &["add", "-A"]).await;
    s.git(&repo, &["commit", "-q", "-m", "Base"]).await;
    let base_sha = s.git(&repo, &["rev-parse", "HEAD"]).await.trim().to_string();
    s.git(&repo, &["tag", "-a", "v1.0", "-m", "Release 1.0"]).await;
    s.git(&repo, &["tag", "lw/x"]).await;
    // A second commit with a submodule (a gitlink and `.gitmodules`).
    w(".gitmodules", b"[submodule \"vendor/lib\"]\n\tpath = vendor/lib\n\turl = https://example.com/lib.git\n");
    s.git(&repo, &["update-index", "--add", "--cacheinfo", &format!("160000,{base_sha},vendor/lib")]).await;
    w("src/b.txt", b"b2\n");
    s.git(&repo, &["add", ".gitmodules", "src/b.txt"]).await;
    s.git(&repo, &["commit", "-q", "-m", "Second"]).await;
    s.git(&repo, &["branch", "feat/a-b"]).await;
    for b in ["zażółć/ünï", "q\"t", "x;y%z", "é#1"] {
        s.git(&repo, &["branch", b]).await;
    }
    let url = s.clone_url(&format!("{gpath}/app"), &admin);
    s.git(&repo, &["push", "-q", &url, "main", "feat/a-b", "v1.0", "lw/x", "zażółć/ünï", "q\"t", "x;y%z", "é#1"]).await;
    let pub_url = s.clone_url(&format!("{gpath}/pub"), &admin);
    s.git(&repo, &["push", "-q", &pub_url, "main"]).await;
    s.settle().await;

    let a = format!("/projects/{pid}/repository/archive");
    let tok = Some(admin.as_str());
    let get = |q: &str| format!("{a}{q}");

    // Formats: the suffix picks the format.
    s.step_archive("default", &get(""), tok, &[], false).await;
    for ext in [".tar.gz", ".zip", ".tar", ".tar.bz2", ".tgz", ".gz", ".tbz", ".tbz2", ".tb2", ".bz2", ".rar", ".ZIP", ".json", ".txt"] {
        s.step_archive(&format!("suffix {ext}"), &get(&format!("{ext}?sha=v1.0")), tok, &[], false).await;
    }
    // `format` in the query is Grape's response format, not the archive's.
    s.step_archive("format empty", &get("?format="), tok, &[], false).await;
    s.step_archive("suffix and format", &get(".zip?format=xml"), tok, &[], false).await;
    s.step_archive("suffix and json format", &get(".zip?format=json"), tok, &[], false).await;
    for f in ["zip", "tar.gz", "json", "txt", "xml"] {
        s.step_archive(&format!("format={f}"), &get(&format!("?sha=feat/a-b&format={f}")), tok, &[], false).await;
    }

    // Refs.
    for r in ["main", "feat/a-b", "v1.0", "lw/x", &base_sha, &base_sha[..8], "refs/heads/main", "refs/tags/v1.0", "HEAD", "main~1", "main^", "nope", "", "main^{tree}", "refs/heads/nope"] {
        s.step_archive(&format!("sha {r}"), &get(&format!(".tar?sha={}", urlencode(r))), tok, &[], false).await;
    }
    for (r, t) in [("main", "heads"), ("main", "tags"), ("v1.0", "heads"), ("v1.0", "tags"), ("main", "bogus"), ("main", "")] {
        s.step_archive(&format!("sha {r} ref_type {t}"), &get(&format!(".tar?sha={r}&ref_type={t}")), tok, &[], false).await;
    }

    // Subfolders.
    for path in ["private", "internal", "sub", "sub/a.tmp", "secret.txt/x", "src", "src/lib", "/src/", "src/lib/a.txt", "nope", "vendor", "vendor/lib", "deep", "link", "secret.txt", ""] {
        s.step_archive(&format!("path {path}"), &get(&format!(".tar?sha=main&path={}", urlencode(path))), tok, &[], false).await;
    }
    // Paths are cleaned, must exist, and are literal (no globs); `/../` is refused up front.
    for (i, path) in ["./src", "src//lib", "/", "src/", ".", "src/./lib", "*.md", "docs/*", "../x", "src/../docs", "a%00b"].iter().enumerate() {
        let r = &base_sha[..8 + i];
        let q = if path.contains('%') { path.to_string() } else { urlencode(path) };
        s.step_archive(&format!("path {path}"), &get(&format!(".tar?sha={r}&path={q}")), tok, &[], false).await;
    }
    for (i, ex) in ["nope", "docs/x/y.md", "*.md", "docs/*", "src/", "/src", "./src", "README.md,nope", "src/lib/a.txt/", "src,src", "secret.txt", "vendor/lib", "../x", "src/../docs"].iter().enumerate() {
        let r = &base_sha[..20 + i];
        s.step_archive(&format!("exclude {ex}"), &get(&format!(".tar?sha={r}&exclude_paths={}", urlencode(ex))), tok, &[], false).await;
    }
    s.step_archive("zip path", &get(".zip?sha=main&path=src"), tok, &[], false).await;
    s.step_archive("bz2 path", &get(".tar.bz2?sha=v1.0&path=docs/x"), tok, &[], false).await;

    // Excluded paths: the first archive of a name is cached and served again whatever
    // `exclude_paths` later asks for.
    s.step_archive("exclude first", &get(".tar?sha=feat/a-b&exclude_paths=src,bin/run.sh"), tok, &[], false).await;
    s.step_archive("exclude cached", &get(".tar?sha=feat/a-b"), tok, &[], false).await;
    s.step_archive("exclude cached other", &get(".tar?sha=feat/a-b&exclude_paths=docs"), tok, &[], false).await;
    s.step_archive("exclude zip", &get(".zip?sha=feat/a-b&exclude_paths=docs/x/y.md,nope"), tok, &[], false).await;
    s.step_archive("failed zip again", &get(".zip?sha=feat/a-b"), tok, &[], false).await;
    s.step_archive("path nope again", &get(".tar?sha=main&path=nope"), tok, &[], false).await;
    s.step_archive("exclude in path", &get(".tar?sha=feat/a-b&path=src&exclude_paths=src/lib"), tok, &[], false).await;
    s.step_archive("exclude repeated", &get(".tar.gz?sha=lw/x&exclude_paths[]=src&exclude_paths[]=docs"), tok, &[], false).await;
    s.step_archive("exclude empty", &get(".tbz?sha=lw/x&exclude_paths="), tok, &[], false).await;
    s.step_archive("cached default", &get(""), tok, &[], false).await;
    s.step_archive("lfs false", &get(".tar?sha=main&include_lfs_blobs=false"), tok, &[], false).await;
    s.step_archive("lfs bad", &get(".tar?sha=main&include_lfs_blobs=xx"), tok, &[], false).await;

    // HEAD answers the headers only.
    s.step_archive("head", &get(""), tok, &[], true).await;
    s.step_archive("head zip path", &get(".zip?sha=v1.0&path=src"), tok, &[], true).await;
    s.step_archive("head missing ref", &get("?sha=nope"), tok, &[], true).await;
    for ext in [".tgz", ".gz", ".tbz", ".tb2", ".bz2", ".tar", ".tar.bz2"] {
        s.step_archive(&format!("head {ext}"), &get(&format!("{ext}?sha=lw/x")), tok, &[], true).await;
    }
    s.step_archive("head path nope", &get(".tar?path=nope"), tok, &[], true).await;
    s.step_archive("head exclude", &get(".tar?exclude_paths=nope"), tok, &[], true).await;
    for b in ["zażółć/ünï", "q\"t", "x;y%z", "é#1"] {
        s.step_archive(&format!("get branch {b}"), &get(&format!(".tar?sha={}", urlencode(b))), tok, &[], false).await;
        s.step_archive(&format!("head branch {b}"), &get(&format!(".zip?sha={}", urlencode(b))), tok, &[], true).await;
    }
    s.step_archive("sha dash", &get("?sha=-main"), tok, &[], false).await;
    s.step_archive("sha colon", &get("?sha=main:README.md"), tok, &[], false).await;
    s.step_archive("sha space", &get("?sha=main%20x"), tok, &[], false).await;
    s.step_archive("sha dots", &get("?sha=main..feat"), tok, &[], false).await;
    s.step_archive("sha upper short", &get(&format!(".tar?sha={}", base_sha[..10].to_uppercase())), tok, &[], false).await;
    s.step_archive("sha commit peel", &get(".tar?sha=v1.0%5E%7Bcommit%7D"), tok, &[], false).await;
    s.step_archive("sha tag object", &get(".tar?sha=v1.0%5E%7Btag%7D"), tok, &[], false).await;
    s.step_archive("sha tilde2", &get(".tar?sha=main~2"), tok, &[], false).await;
    s.step_archive("head rar", &get(".rar"), tok, &[], true).await;
    s.step_archive("head bad ref_type", &get("?ref_type=x"), tok, &[], true).await;

    // Hotlinking protection.
    s.step_archive("accept image", &get(".zip"), tok, &[("Accept", "image/png")], false).await;
    s.step_archive("accept video first", &get(".zip"), tok, &[("Accept", "video/mp4, */*")], false).await;
    s.step_archive("accept html", &get(".zip"), tok, &[("Accept", "text/html,*/*")], false).await;
    s.step_archive("accept bad", &get(".zip"), tok, &[("Accept", "nonsense")], false).await;
    for accept in ["image/*", "text/css", "video/webm", "video/mp4", "audio/*", "image/webp,*/*;q=0.8", "text/html;q=0.5, image/png", "image/png;q=0.1, text/html",
        "*/*", "", "foo/bar", "image/png, application/x-ms-application", "text/*", "application/*", "image/svg+xml; charset=utf-8", "image/jpeg;q=0.9", "*/*, image/png;q=0"] {
        s.step_archive(&format!("accept {accept}"), &get(".tar"), tok, &[("Accept", accept)], false).await;
    }
    for mode in ["cors", "websocket", "same-origin", "navigate", ""] {
        s.step_archive(&format!("sec-fetch-mode {mode}"), &get(".tar"), tok, &[("Sec-Fetch-Mode", mode)], false).await;
    }
    s.step_archive("sec-fetch script", &get(".zip"), tok, &[("Sec-Fetch-Mode", "no-cors"), ("Sec-Fetch-Dest", "script")], false).await;
    s.step_archive("sec-fetch image", &get(".zip"), tok, &[("Sec-Fetch-Mode", "no-cors"), ("Sec-Fetch-Dest", "image")], false).await;
    s.step_archive("sec-fetch document", &get(".zip"), tok, &[("Sec-Fetch-Mode", "navigate"), ("Sec-Fetch-Dest", "document")], false).await;

    // Who may download.
    s.step_archive("guest private", &get(".tar"), Some(&guest), &[], false).await;
    s.step_archive("reporter private", &get(".tar?sha=lw/x"), Some(&reporter), &[], false).await;
    s.step_archive("stranger private", &get(".tar"), Some(&stranger), &[], false).await;
    s.step_archive("anonymous private", &get(".tar"), None, &[], false).await;
    s.step_archive("bad token", &get(".tar"), Some("glpat-nope"), &[], false).await;
    let pa = format!("/projects/{pub_id}/repository/archive");
    s.step_archive("anonymous public", &format!("{pa}.zip"), None, &[], false).await;
    s.step_archive("stranger public", &format!("{pa}.tar"), Some(&stranger), &[], false).await;
    s.step("public repo private", PUT, &format!("/projects/{pub_id}"), Some(&admin), json!({"repository_access_level": "private", "merge_requests_access_level": "private", "builds_access_level": "private"}), "project").await;
    s.step_archive("anonymous public private repo", &format!("{pa}.tar"), None, &[], false).await;
    s.step_archive("stranger public private repo", &format!("{pa}.tar"), Some(&stranger), &[], false).await;
    s.step("public repo disabled", PUT, &format!("/projects/{pub_id}"), Some(&admin), json!({"repository_access_level": "disabled", "merge_requests_access_level": "disabled", "builds_access_level": "disabled"}), "project").await;
    s.step_archive("admin disabled repo", &format!("{pa}.tar"), tok, &[], false).await;
    s.step_archive("empty repository", &format!("/projects/{empty_id}/repository/archive"), tok, &[], false).await;
    s.step_archive("empty repository sha", &format!("/projects/{empty_id}/repository/archive.zip?sha=main"), tok, &[], false).await;
    s.step_archive("missing project", "/projects/0/repository/archive", tok, &[], false).await;
    s.step_archive("by path", &format!("/projects/{}/repository/archive.tar?sha=lw/x", urlencode(&format!("{gpath}/app"))), tok, &[], false).await;
    s.step("archive project", POST, &format!("/projects/{pid}/archive"), Some(&admin), json!(null), "project").await;
    s.step_archive("archived project", &get(".tar?sha=v1.0"), tok, &[], false).await;
    s.finish();
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

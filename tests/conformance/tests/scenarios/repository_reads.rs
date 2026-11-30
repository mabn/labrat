//! The read endpoints of `lib/api/repositories.rb` other than archives (see
//! `repository_archive`) and changelogs (`repository_changelog`): tree with every pagination
//! mode, blobs and raw blobs, compare, contributors, merge base and repository health, with
//! their parameter errors and who may call them.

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

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[tokio::test]
async fn repository_reads() {
    let mut s = Scenario::new("repository_reads").await;
    let admin = s.admin();
    let gpath = s.name("reads");
    let g = s.step("group", POST, "/groups", Some(&admin), json!({"name": gpath, "path": gpath}), "namespace").await;
    let p = s.step("project", POST, "/projects", Some(&admin), json!({"name": "app", "namespace_id": g.id()}), "project").await;
    let pid = p.id();
    let other = s.step("other project", POST, "/projects", Some(&admin), json!({"name": "other", "namespace_id": g.id(), "initialize_with_readme": true}), "project").await;
    let other_id = other.id();
    let empty = s.step("empty project", POST, "/projects", Some(&admin), json!({"name": "empty", "namespace_id": g.id()}), "project").await;
    let empty_id = empty.id();
    let (guest_id, guest) = user_with_token(&mut s, "guest").await;
    let (rep_id, reporter) = user_with_token(&mut s, "rep").await;
    let (dev_id, developer) = user_with_token(&mut s, "dev").await;
    for (id, level, who) in [(guest_id, 10, "guest"), (rep_id, 20, "reporter"), (dev_id, 30, "developer")] {
        s.step(&format!("add {who}"), POST, &format!("/projects/{pid}/members"), Some(&admin), json!({"user_id": id, "access_level": level}), "member").await;
    }

    // History: main with two authors, a side branch, an unrelated root, a tag.
    let dir = std::env::temp_dir().join(format!("labrat-{}-{}", s.name("reads"), if s.target.recording { "gitlab" } else { "labrat" }));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let repo = dir.join("repo");
    s.git(&dir, &["init", "-q", "-b", "main", "repo"]).await;
    let w = |rel: &str, content: &[u8]| {
        let path = repo.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    };
    for i in 0..25 {
        w(&format!("files/f{i:02}.txt"), format!("file {i}\n").as_bytes());
    }
    w("README.md", b"# App\n");
    w("src/main.rs", b"fn main() {}\n");
    w("src/lib/mod.rs", b"pub mod x;\n");
    w("bin/data.bin", b"\x00\x01\x02binary\xff");
    w("docs/a b.md", b"spaces\n");
    w("ünï/çödé.txt", b"utf\n");
    s.git(&repo, &["add", "-A"]).await;
    s.git(&repo, &["commit", "-q", "-m", "Base"]).await;
    let base = s.git(&repo, &["rev-parse", "HEAD"]).await.trim().to_string();
    s.git(&repo, &["tag", "-a", "v1.0", "-m", "One"]).await;
    w("src/main.rs", b"fn main() { println!(\"hi\"); }\n");
    s.git(&repo, &["commit", "-q", "-am", "Print"]).await;
    s.git(&repo, &["checkout", "-q", "-b", "side", &base]).await;
    w("side.txt", b"side\n");
    s.git(&repo, &["add", "-A"]).await;
    s.git(&repo, &["-c", "user.name=Other Person", "-c", "user.email=other@example.com", "commit", "-q", "-m", "Side", "--author=Other Person <other@example.com>"]).await;
    s.git(&repo, &["checkout", "-q", "main"]).await;
    s.git(&repo, &["merge", "-q", "--no-ff", "-m", "Merge side", "side"]).await;
    s.git(&repo, &["checkout", "-q", "--orphan", "lonely"]).await;
    s.git(&repo, &["rm", "-rqf", "."]).await;
    w("lonely.txt", b"alone\n");
    s.git(&repo, &["add", "lonely.txt"]).await;
    s.git(&repo, &["commit", "-q", "-m", "Lonely root"]).await;
    s.git(&repo, &["checkout", "-q", "main"]).await;
    let url = s.clone_url(&format!("{gpath}/app"), &admin);
    s.git(&repo, &["push", "-q", &url, "main", "side", "lonely", "v1.0"]).await;
    s.settle().await;
    let blob_readme = s.git(&repo, &["rev-parse", "main:README.md"]).await.trim().to_string();
    let blob_bin = s.git(&repo, &["rev-parse", "main:bin/data.bin"]).await.trim().to_string();
    let blob_utf = s.git(&repo, &["rev-parse", "main:ünï/çödé.txt"]).await.trim().to_string();
    let tree_src = s.git(&repo, &["rev-parse", "main:src"]).await.trim().to_string();
    let head = s.git(&repo, &["rev-parse", "main"]).await.trim().to_string();

    let r = format!("/projects/{pid}/repository");
    let tok = Some(admin.as_str());

    // Tree.
    for (label, q) in [
        ("tree", json!(null)),
        ("tree ref tag", json!({"ref": "v1.0"})),
        ("tree ref sha", json!({"ref": base})),
        ("tree ref side", json!({"ref": "side"})),
        ("tree missing ref", json!({"ref": "nope"})),
        ("tree path", json!({"path": "src"})),
        ("tree path slash", json!({"path": "src/"})),
        ("tree path file", json!({"path": "README.md"})),
        ("tree path missing", json!({"path": "nope"})),
        ("tree path utf", json!({"path": "ünï"})),
        ("tree recursive", json!({"recursive": true})),
        ("tree recursive path", json!({"recursive": true, "path": "src"})),
        ("tree page 2", json!({"per_page": 10, "page": 2, "path": "files"})),
        ("tree page past", json!({"per_page": 10, "page": 9, "path": "files"})),
        ("tree per_page big", json!({"per_page": 500, "path": "files"})),
        ("tree keyset", json!({"pagination": "keyset", "per_page": 10, "path": "files"})),
        ("tree keyset token", json!({"pagination": "keyset", "per_page": 10, "path": "files", "page_token": "files/f09.txt"})),
        ("tree keyset sha token", json!({"pagination": "keyset", "per_page": 3, "page_token": blob_readme})),
        ("tree keyset bad token", json!({"pagination": "keyset", "per_page": 3, "page_token": "zzz"})),
        ("tree keyset recursive", json!({"pagination": "keyset", "per_page": 5, "recursive": true})),
        ("tree none", json!({"pagination": "none"})),
        ("tree none recursive", json!({"pagination": "none", "recursive": true, "path": "src"})),
        ("tree bad pagination", json!({"pagination": "x"})),
        ("tree bad recursive", json!({"recursive": "x"})),
        ("tree bad per_page", json!({"per_page": "x"})),
        ("tree ref and path", json!({"ref": "lonely", "path": "src"})),
    ] {
        s.step(label, GET, &format!("{r}/tree"), tok, q, "tree").await;
    }
    s.step("tree guest", GET, &format!("{r}/tree"), Some(&guest), json!(null), "tree").await;
    s.step("tree reporter", GET, &format!("{r}/tree"), Some(&reporter), json!({"path": "src"}), "tree").await;
    s.step("tree empty repo", GET, &format!("/projects/{empty_id}/repository/tree"), tok, json!(null), "tree").await;
    s.step("tree empty repo ref", GET, &format!("/projects/{empty_id}/repository/tree"), tok, json!({"ref": "main"}), "tree").await;

    // Blobs.
    s.step("blob", GET, &format!("{r}/blobs/{blob_readme}"), tok, json!(null), "blob").await;
    s.step("blob binary", GET, &format!("{r}/blobs/{blob_bin}"), tok, json!(null), "blob").await;
    s.step("blob short", GET, &format!("{r}/blobs/{}", &blob_readme[..8]), tok, json!(null), "blob").await;
    s.step("blob tree sha", GET, &format!("{r}/blobs/{tree_src}"), tok, json!(null), "blob").await;
    s.step("blob commit sha", GET, &format!("{r}/blobs/{head}"), tok, json!(null), "blob").await;
    s.step("blob missing", GET, &format!("{r}/blobs/{}", "0".repeat(40)), tok, json!(null), "blob").await;
    s.step("blob bad", GET, &format!("{r}/blobs/xyz"), tok, json!(null), "blob").await;
    s.step("blob ref path", GET, &format!("{r}/blobs/{}", urlencode("main:README.md")), tok, json!(null), "blob").await;
    s.step("blob guest", GET, &format!("{r}/blobs/{blob_readme}"), Some(&guest), json!(null), "blob").await;
    s.step_download_token("raw blob", &format!("/api/v4{r}/blobs/{blob_readme}/raw"), &admin).await;
    s.step_download_token("raw blob binary", &format!("/api/v4{r}/blobs/{blob_bin}/raw"), &admin).await;
    s.step_download_token("raw blob utf", &format!("/api/v4{r}/blobs/{blob_utf}/raw"), &admin).await;
    s.step_download_token("raw blob missing", &format!("/api/v4{r}/blobs/{}/raw", "0".repeat(40)), &admin).await;
    s.step_download_token("raw blob tree", &format!("/api/v4{r}/blobs/{tree_src}/raw"), &admin).await;
    s.step_download_token("raw blob guest", &format!("/api/v4{r}/blobs/{blob_readme}/raw"), &guest).await;
    s.step_download_token("raw blob reporter", &format!("/api/v4{r}/blobs/{blob_readme}/raw"), &reporter).await;

    // Compare.
    for (label, q) in [
        ("compare", json!({"from": "v1.0", "to": "main"})),
        ("compare straight", json!({"from": "side", "to": "main", "straight": true})),
        ("compare merge base", json!({"from": "side", "to": "main"})),
        ("compare reverse", json!({"from": "main", "to": "v1.0"})),
        ("compare same", json!({"from": "main", "to": "main"})),
        ("compare shas", json!({"from": base, "to": head})),
        ("compare unidiff", json!({"from": "v1.0", "to": "main", "unidiff": true})),
        ("compare unrelated", json!({"from": "lonely", "to": "main"})),
        ("compare unrelated straight", json!({"from": "lonely", "to": "main", "straight": true})),
        ("compare missing from", json!({"from": "nope", "to": "main"})),
        ("compare missing to", json!({"from": "main", "to": "nope"})),
        ("compare no params", json!(null)),
        ("compare no to", json!({"from": "main"})),
        ("compare bad straight", json!({"from": "v1.0", "to": "main", "straight": "x"})),
        ("compare other project", json!({"from": "main", "to": "main", "from_project_id": other_id})),
        ("compare missing project", json!({"from": "main", "to": "main", "from_project_id": 0})),
    ] {
        s.step(label, GET, &format!("{r}/compare"), tok, q, "compare").await;
    }
    s.step("compare reporter", GET, &format!("{r}/compare"), Some(&reporter), json!({"from": "v1.0", "to": "main"}), "compare").await;

    // Contributors.
    for (label, q) in [
        ("contributors", json!(null)),
        ("contributors ref", json!({"ref": "side"})),
        ("contributors tag", json!({"ref": "v1.0"})),
        ("contributors lonely", json!({"ref": "lonely"})),
        ("contributors missing", json!({"ref": "nope"})),
        ("contributors name desc", json!({"order_by": "name", "sort": "desc"})),
        ("contributors email", json!({"order_by": "email"})),
        ("contributors commits desc", json!({"order_by": "commits", "sort": "desc"})),
        ("contributors page", json!({"per_page": 1, "page": 2})),
        ("contributors bad order", json!({"order_by": "x"})),
        ("contributors bad sort", json!({"sort": "x"})),
    ] {
        s.step(label, GET, &format!("{r}/contributors"), tok, q, "contributor").await;
    }
    s.step("contributors empty repo", GET, &format!("/projects/{empty_id}/repository/contributors"), tok, json!(null), "contributor").await;

    // Merge base.
    for (label, q) in [
        ("merge base", format!("refs[]=main&refs[]=side")),
        ("merge base comma", "refs=main,side".to_string()),
        ("merge base three", "refs[]=main&refs[]=side&refs[]=v1.0".to_string()),
        ("merge base one", "refs[]=main".to_string()),
        ("merge base none", String::new()),
        ("merge base unknown", "refs[]=main&refs[]=nope".to_string()),
        ("merge base unknowns", "refs[]=nope&refs[]=zip".to_string()),
        ("merge base unrelated", "refs[]=main&refs[]=lonely".to_string()),
        ("merge base shas", format!("refs[]={head}&refs[]={}", &base[..8])),
        ("merge base same", "refs[]=main&refs[]=main".to_string()),
    ] {
        s.step(label, GET, &format!("{r}/merge_base?{q}"), tok, json!(null), "commit").await;
    }

    // Health: nothing until generated, then the cached report; developers and up.
    s.step("health", GET, &format!("{r}/health"), tok, json!(null), "health").await;
    s.step("health reporter", GET, &format!("{r}/health"), Some(&reporter), json!({"generate": true}), "health").await;
    s.step("health bad generate", GET, &format!("{r}/health"), tok, json!({"generate": "x"}), "health").await;
    s.step("health generate", GET, &format!("{r}/health"), Some(&developer), json!({"generate": true}), "health").await;
    s.step("health cached", GET, &format!("{r}/health"), tok, json!(null), "health").await;
    s.step("push more", POST, &format!("{r}/commits"), tok, json!({"branch": "main", "commit_message": "More", "actions": [{"action": "create", "file_path": "more.txt", "content": "more"}]}), "commit").await;
    s.step("health still cached", GET, &format!("{r}/health"), tok, json!({"generate": true}), "health").await;
    s.step("health empty", GET, &format!("/projects/{empty_id}/repository/health"), tok, json!({"generate": true}), "health").await;

    // A disabled repository.
    s.step("disable repository", PUT, &format!("/projects/{pid}"), tok, json!({"repository_access_level": "disabled", "merge_requests_access_level": "disabled", "builds_access_level": "disabled"}), "project").await;
    s.step("tree disabled", GET, &format!("{r}/tree"), tok, json!(null), "tree").await;
    s.step("compare disabled", GET, &format!("{r}/compare"), tok, json!({"from": "v1.0", "to": "main"}), "compare").await;
    s.step("blob disabled", GET, &format!("{r}/blobs/{blob_readme}"), tok, json!(null), "blob").await;
    s.finish();
}

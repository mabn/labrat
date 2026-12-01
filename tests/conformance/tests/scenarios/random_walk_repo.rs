//! A fixed-seed random walk over the repository files API (creates, updates with and without
//! `last_commit_id`, deletes, branches), compared through the repositories API at checkpoints:
//! trees, archives, blame, compare, contributors, merge base and file metadata.

use labrat_conformance::Scenario;
use reqwest::Method;
use serde_json::json;

const GET: Method = Method::GET;
const POST: Method = Method::POST;
const PUT: Method = Method::PUT;
const DELETE: Method = Method::DELETE;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn pick(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn enc(path: &str) -> String {
    url::form_urlencoded::byte_serialize(path.as_bytes()).collect::<String>().replace('+', "%20")
}

pub async fn walk(name: &str, seed: u64, steps: usize) {
    let mut s = Scenario::new(name).await;
    let admin = s.admin();
    let gpath = s.name("rr");
    let g = s.step("group", POST, "/groups", Some(&admin), json!({"name": gpath, "path": gpath}), "namespace").await;
    let p = s.step("project", POST, "/projects", Some(&admin), json!({"name": "app", "namespace_id": g.id(), "initialize_with_readme": true}), "project").await;
    let pid = p.id();
    let username = s.name("dev");
    let dev = s
        .step("dev", POST, "/users", Some(&admin), json!({"username": username, "name": "Dev", "email": format!("{username}@example.com"), "password": "Password-123-labrat", "skip_confirmation": true}), "user")
        .await
        .id();
    let dev_t = s.step("dev token", POST, &format!("/users/{dev}/personal_access_tokens"), Some(&admin), json!({"name": "t", "scopes": ["api"]}), "token").await.get("token").as_str().unwrap().to_string();
    s.step("dev developer", POST, &format!("/projects/{pid}/members"), Some(&admin), json!({"user_id": dev, "access_level": 30}), "member").await;
    // GitLab grants the access in the background.
    s.settle().await;
    let f = format!("/projects/{pid}/repository/files");
    let r = format!("/projects/{pid}/repository");
    s.step("branch b1", POST, &format!("{r}/branches"), Some(&admin), json!({"branch": "b1", "ref": "main"}), "branch").await;
    let paths = ["a.txt", "src/lib.rs", "src/deep/x.md", "docs/guide.md", "bin/run.sh", "src"];
    let branches = ["main", "b1", "b2"];
    let users = [("admin", admin.clone()), ("dev", dev_t.clone())];
    let mut rng = Rng(seed);
    for step in 0..steps {
        let (who, tok) = users[rng.pick(2)].clone();
        let path = paths[rng.pick(paths.len())];
        let branch = branches[rng.pick(branches.len())];
        let op = rng.pick(10);
        let label = format!("{step:02} {who} {branch} {path} op{op}");
        let content = format!("{step} {who}\nline {}\n", rng.pick(100));
        match op {
            0 | 1 => {
                let mut body = json!({"branch": branch, "commit_message": format!("Create {path} {step}"), "content": content});
                if branch == "b2" {
                    body["start_branch"] = json!("main");
                }
                if rng.pick(3) == 0 {
                    body["execute_filemode"] = json!(true);
                }
                s.step(&label, POST, &format!("{f}/{}", enc(path)), Some(&tok), body, "file").await;
            }
            2 | 3 => {
                let mut body = json!({"branch": branch, "commit_message": format!("Update {path} {step}"), "content": content});
                if rng.pick(2) == 0 {
                    body["encoding"] = json!("base64");
                    body["content"] = json!("bGluZSBvbmUK");
                }
                if rng.pick(3) == 0 {
                    let meta = s.send(GET, &format!("{f}/{}", enc(path)), Some(&admin), json!({"ref": "main"})).await;
                    if let Some(last) = meta.body.get("last_commit_id") {
                        body["last_commit_id"] = last.clone();
                    }
                }
                s.step(&label, PUT, &format!("{f}/{}", enc(path)), Some(&tok), body, "file").await;
            }
            4 => {
                s.step(&label, DELETE, &format!("{f}/{}", enc(path)), Some(&tok), json!({"branch": branch, "commit_message": format!("Delete {path} {step}")}), "file").await;
            }
            5 => {
                s.step(&label, GET, &format!("{f}/{}", enc(path)), Some(&tok), json!({"ref": branch}), "file").await;
            }
            6 => {
                s.step(&label, GET, &format!("{f}/{}/blame", enc(path)), Some(&tok), json!({"ref": branch}), "blame").await;
            }
            7 => {
                s.step(&label, GET, &format!("{r}/compare"), Some(&tok), json!({"from": branch, "to": branches[rng.pick(3)], "straight": rng.pick(2) == 0}), "compare").await;
            }
            8 => {
                let ext = [".zip", ".tar", ".tar.gz"][rng.pick(3)];
                let q = if rng.pick(2) == 0 { format!("?sha={branch}") } else { format!("?sha={branch}&path={}", enc(path)) };
                s.step_archive(&label, &format!("{r}/archive{ext}{q}"), Some(&tok), &[], false).await;
            }
            _ => {
                s.step(&label, GET, &format!("{r}/merge_base?refs[]={branch}&refs[]={}", branches[rng.pick(3)]), Some(&tok), json!(null), "commit").await;
            }
        }
        if step % 8 == 7 {
            s.settle().await;
            let cp = format!("cp{step:02}");
            for b in branches {
                s.step(&format!("{cp} tree {b}"), GET, &format!("{r}/tree"), Some(&admin), json!({"ref": b, "recursive": true, "per_page": 100}), "tree").await;
            }
            s.step(&format!("{cp} contributors"), GET, &format!("{r}/contributors"), Some(&admin), json!(null), "contributor").await;
            // A new `per_page` each time: GitLab caches branch lists (by project and user, which
            // background work touches at times no recording pins down).
            s.step(&format!("{cp} branches"), GET, &format!("{r}/branches"), Some(&admin), json!({"per_page": 20 + step}), "branch").await;
        }
    }
    s.finish();
}

#[tokio::test]
async fn random_walk_repo() {
    walk("random_walk_repo", 0x2c1b3c6dd9a8f5e1, 40).await;
}

#[tokio::test]
async fn random_walk_repo_2() {
    walk("random_walk_repo_2", 0x93b1d7e2a40c6f58, 40).await;
}

#[tokio::test]
async fn random_walk_repo_3() {
    walk("random_walk_repo_3", 0x6ad2f1b84c039e17, 40).await;
}

#[tokio::test]
async fn random_walk_repo_4() {
    walk("random_walk_repo_4", 0xb07e2d9c1458a3f6, 40).await;
}

#[tokio::test]
async fn random_walk_repo_5() {
    walk("random_walk_repo_5", 0x7c35e9a0f61b2d48, 40).await;
}

//! A fixed-seed random walk over projects: stars, sharing with groups, membership and project
//! settings, compared through the projects API's lists and reads at checkpoints.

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

pub async fn walk(name: &str, seed: u64, steps: usize) {
    let mut s = Scenario::new(name).await;
    let admin = s.admin();
    let gpath = s.name("rp");
    let g = s.step("group", POST, "/groups", Some(&admin), json!({"name": gpath, "path": gpath, "visibility": "public"}), "namespace").await;
    let gid = g.id();
    let mut groups = vec![];
    for n in ["ga", "gb"] {
        let path = s.name(n);
        let og = s.step(&format!("group {n}"), POST, "/groups", Some(&admin), json!({"name": path, "path": path, "visibility": "private"}), "namespace").await;
        groups.push(og.id());
    }
    let mut users = vec![];
    for n in ["ann", "ben", "cat"] {
        let username = s.name(n);
        let id = s
            .step(&format!("user {n}"), POST, "/users", Some(&admin), json!({"username": username, "name": format!("User {n}"), "email": format!("{username}@example.com"), "password": "Password-123-labrat", "skip_confirmation": true}), "user")
            .await
            .id();
        let t = s.step(&format!("token {n}"), POST, &format!("/users/{id}/personal_access_tokens"), Some(&admin), json!({"name": "t", "scopes": ["api"]}), "token").await.get("token").as_str().unwrap().to_string();
        users.push((n, id, t));
    }
    s.step("ann in ga", POST, &format!("/groups/{}/members", groups[0]), Some(&admin), json!({"user_id": users[0].1, "access_level": 30}), "member").await;
    s.step("ben in gb", POST, &format!("/groups/{}/members", groups[1]), Some(&admin), json!({"user_id": users[1].1, "access_level": 20}), "member").await;
    let mut projects = vec![];
    for (n, vis) in [("one", "public"), ("two", "private"), ("three", "internal")] {
        let p = s.step(&format!("project {n}"), POST, "/projects", Some(&admin), json!({"name": n, "namespace_id": gid, "visibility": vis, "initialize_with_readme": true}), "project").await;
        projects.push(p.id());
    }
    let first = projects[0] - 1;
    s.settle().await;
    let mut rng = Rng(seed);
    for step in 0..steps {
        let ui = rng.pick(users.len());
        let (who, uid, tok) = users[ui].clone();
        let pi = rng.pick(projects.len());
        let pid = projects[pi];
        let op = rng.pick(9);
        let label = format!("{step:02} {who} p{pi} op{op}");
        match op {
            0 | 1 => {
                let path = if rng.pick(2) == 0 { "star" } else { "unstar" };
                s.step(&label, POST, &format!("/projects/{pid}/{path}"), Some(&tok), json!(null), "project").await;
            }
            2 => {
                let group = groups[rng.pick(2)];
                let access = [10, 20, 30, 40][rng.pick(4)];
                s.step(&label, POST, &format!("/projects/{pid}/share"), Some(&admin), json!({"group_id": group, "group_access": access}), "group_link").await;
            }
            3 => {
                let group = groups[rng.pick(2)];
                s.step(&label, DELETE, &format!("/projects/{pid}/share/{group}"), Some(&admin), json!(null), "group_link").await;
            }
            4 => {
                let level = [10, 20, 30, 40][rng.pick(4)];
                s.step(&label, POST, &format!("/projects/{pid}/members"), Some(&admin), json!({"user_id": uid, "access_level": level}), "member").await;
            }
            5 => {
                s.step(&label, DELETE, &format!("/projects/{pid}/members/{uid}"), Some(&admin), json!(null), "member").await;
            }
            6 => {
                let body = match rng.pick(3) {
                    0 => json!({"description": format!("Step {step}")}),
                    1 => json!({"topics": [(["x", "y", "z"][rng.pick(3)])]}),
                    _ => json!({"visibility": (["public", "internal", "private"][rng.pick(3)])}),
                };
                s.step(&label, PUT, &format!("/projects/{pid}"), Some(&admin), body, "project").await;
            }
            7 => {
                let path = if rng.pick(2) == 0 { "archive" } else { "unarchive" };
                s.step(&label, POST, &format!("/projects/{pid}/{path}"), Some(&admin), json!(null), "project").await;
            }
            _ => {
                s.step(&label, GET, &format!("/projects/{pid}"), Some(&tok), json!(null), "project").await;
            }
        }
        if step % 8 == 7 {
            s.settle().await;
            let cp = format!("cp{step:02}");
            for (n, uid, tok) in users.clone() {
                s.step(&format!("{cp} {n} projects"), GET, "/projects", Some(&tok), json!({"id_after": first, "order_by": "id", "sort": "asc"}), "project").await;
                s.step(&format!("{cp} {n} starred"), GET, &format!("/users/{uid}/starred_projects"), Some(&tok), json!(null), "project").await;
                s.step(&format!("{cp} {n} membership"), GET, "/projects", Some(&tok), json!({"id_after": first, "membership": true, "simple": true}), "project").await;
            }
            s.step(&format!("{cp} by stars"), GET, "/projects", Some(&admin), json!({"id_after": first, "order_by": "star_count"}), "project").await;
            s.step(&format!("{cp} archived"), GET, "/projects", Some(&admin), json!({"id_after": first, "archived": true, "simple": true}), "project").await;
            for (i, pid) in projects.iter().enumerate() {
                s.step(&format!("{cp} p{i} starrers"), GET, &format!("/projects/{pid}/starrers"), Some(&admin), json!(null), "star").await;
                s.step(&format!("{cp} p{i} invited"), GET, &format!("/projects/{pid}/invited_groups"), Some(&admin), json!(null), "namespace").await;
                s.step(&format!("{cp} p{i} users"), GET, &format!("/projects/{pid}/users"), Some(&admin), json!(null), "user").await;
            }
        }
    }
    s.finish();
}

#[tokio::test]
async fn random_walk_projects() {
    walk("random_walk_projects", 0x7f4a2b19c3e85d06, 40).await;
}

#[tokio::test]
async fn random_walk_projects_2() {
    walk("random_walk_projects_2", 0x1d8e64fa0b37c925, 40).await;
}

#[tokio::test]
async fn random_walk_projects_3() {
    walk("random_walk_projects_3", 0xe5c93a07d1f4826b, 40).await;
}

#[tokio::test]
async fn random_walk_projects_4() {
    walk("random_walk_projects_4", 0x48f1c6a3e02b97d5, 40).await;
}

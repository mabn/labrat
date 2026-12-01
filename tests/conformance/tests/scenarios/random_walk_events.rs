//! A fixed-seed random walk over merge request state and label changes (API and quick
//! actions) and merges of commits with changelog trailers, compared through resource events
//! and changelogs at checkpoints.

use labrat_conformance::Scenario;
use reqwest::Method;
use serde_json::json;

const GET: Method = Method::GET;
const POST: Method = Method::POST;
const PUT: Method = Method::PUT;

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
    let gpath = s.name("rv");
    let g = s.step("group", POST, "/groups", Some(&admin), json!({"name": gpath, "path": gpath}), "namespace").await;
    let p = s.step("project", POST, "/projects", Some(&admin), json!({"name": "app", "namespace_id": g.id(), "initialize_with_readme": true}), "project").await;
    let pid = p.id();
    s.step("tag", POST, &format!("/projects/{pid}/repository/tags"), Some(&admin), json!({"tag_name": "v1.0.0", "ref": "main"}), "tag").await;
    for l in ["bug", "feature", "docs"] {
        s.step(&format!("label {l}"), POST, &format!("/projects/{pid}/labels"), Some(&admin), json!({"name": l, "color": "#00ff00"}), "label").await;
    }
    let mrs = format!("/projects/{pid}/merge_requests");
    let categories = ["added", "fixed", "changed", "removed"];
    let n = 5;
    for i in 0..n {
        let b = format!("b{i}");
        let msg = format!("Change {i}\n\nChangelog: {}", categories[i % categories.len()]);
        s.step(&format!("commit {i}"), POST, &format!("/projects/{pid}/repository/commits"), Some(&admin), json!({"branch": b, "start_branch": "main", "commit_message": msg, "actions": [{"action": "create", "file_path": format!("{b}.txt"), "content": "x\n"}]}), "commit").await;
        s.step(&format!("mr {i}"), POST, &mrs, Some(&admin), json!({"source_branch": b, "target_branch": "main", "title": format!("Change {i}")}), "mr").await;
        s.poll_mr(pid, i as i64 + 1).await;
    }
    let mut rng = Rng(seed);
    let mut changelogs = 0;
    for step in 0..steps {
        let iid = rng.pick(n) + 1;
        let mr = format!("{mrs}/{iid}");
        let op = rng.pick(8);
        let label = format!("{step:02} mr{iid} op{op}");
        let l = ["bug", "feature", "docs"][rng.pick(3)];
        match op {
            0 => {
                s.step(&label, PUT, &mr, Some(&admin), json!({"state_event": (["close", "reopen"][rng.pick(2)])}), "mr").await;
            }
            1 => {
                s.step(&label, PUT, &mr, Some(&admin), json!({"add_labels": l}), "mr").await;
            }
            2 => {
                s.step(&label, PUT, &mr, Some(&admin), json!({"remove_labels": l}), "mr").await;
            }
            3 => {
                let cmd = ["/close", "/reopen", &format!("/label ~{l}"), &format!("/unlabel ~{l}"), "/relabel ~docs ~bug"][rng.pick(5)].to_string();
                s.step(&label, POST, &format!("{mr}/notes"), Some(&admin), json!({"body": cmd}), "note").await;
            }
            4 => {
                s.step(&label, PUT, &mr, Some(&admin), json!({"labels": ([l, "docs"][..1 + rng.pick(2)].join(","))}), "mr").await;
            }
            5 => {
                s.poll_mr(pid, iid as i64).await;
                s.step(&label, PUT, &format!("{mr}/merge"), Some(&admin), json!(null), "mr").await;
                s.settle().await;
            }
            6 => {
                s.step(&label, GET, &format!("{mr}/resource_label_events"), Some(&admin), json!(null), "label_event").await;
            }
            _ => {
                s.step(&label, GET, &format!("{mr}/resource_state_events"), Some(&admin), json!(null), "state_event").await;
            }
        }
        // Updates start GitLab's mergeability check in the background: let it finish, so the
        // next response doesn't depend on how fast it was.
        if matches!(op, 0..=4) {
            s.settle().await;
        }
        if step % 10 == 9 {
            s.settle().await;
            let cp = format!("cp{step:02}");
            for i in 1..=n {
                s.step(&format!("{cp} mr{i} states"), GET, &format!("{mrs}/{i}/resource_state_events"), Some(&admin), json!(null), "state_event").await;
                s.step(&format!("{cp} mr{i} labels"), GET, &format!("{mrs}/{i}/resource_label_events"), Some(&admin), json!(null), "label_event").await;
            }
            // GitLab allows five changelogs a minute per user and project.
            if changelogs > 0 && s.target.recording {
                tokio::time::sleep(std::time::Duration::from_secs(61)).await;
            }
            changelogs += 1;
            s.step(&format!("{cp} changelog"), GET, &format!("/projects/{pid}/repository/changelog"), Some(&admin), json!({"version": "2.0.0", "date": "2026-03-01"}), "changelog").await;
        }
    }
    s.finish();
}

#[tokio::test]
async fn random_walk_events() {
    walk("random_walk_events", 0x51e3a9d07b2c48f6, 40).await;
}

#[tokio::test]
async fn random_walk_events_2() {
    walk("random_walk_events_2", 0xc4706a1e58b92d3f, 40).await;
}

#[tokio::test]
async fn random_walk_events_3() {
    walk("random_walk_events_3", 0x3b8f05c2e9a17d64, 40).await;
}

#[tokio::test]
async fn random_walk_events_4() {
    walk("random_walk_events_4", 0xd92a5e1704c8b36f, 40).await;
}

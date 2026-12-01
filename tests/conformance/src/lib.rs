//! Conformance harness: runs a scenario against GitLab (recording) or labrat (checking) and
//! compares normalized responses.
//!
//! * Record: `LABRAT_RECORD=1 GITLAB_URL=... GITLAB_TOKEN=... cargo test -p labrat-conformance -- --test-threads=1`
//!   runs scenarios against the reference GitLab and writes `fixtures/<scenario>.json`.
//! * Check (default): starts labrat in-process and compares each step with the fixture.
//!
//! Scenarios use names derived from a run token (`s.name("alice")`), so recordings don't collide
//! with existing data on the reference instance. Normalization replaces the run token, base URL,
//! timestamps, tokens, SHAs and database ids with stable placeholders.

pub mod archive;
pub mod normalize;
pub mod oauth;
mod pipelines;
pub use pipelines::ci_yaml;

use normalize::Normalizer;
use reqwest::Method;
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::sync::Arc;

pub struct Target {
    /// Where requests are sent.
    pub base: String,
    /// The base URL the server puts into responses.
    pub public_base: String,
    pub admin_token: String,
    pub recording: bool,
    /// The in-process labrat, when replaying.
    pub app: Option<Arc<labrat_core::App>>,
}

pub struct Scenario {
    pub name: String,
    pub target: Target,
    pub run: String,
    pub http: reqwest::Client,
    norm: Normalizer,
    steps: Vec<Value>,
    expected: Option<Vec<Value>>,
    failures: Vec<String>,
    /// When the scenario started; step times are measured from here.
    started: std::time::Instant,
    /// Milliseconds since the start at which each recorded step's request was sent.
    times: Vec<i64>,
    /// When each recorded step's response arrived: GitLab's writes land near the end of a request.
    done_times: Vec<i64>,
    pending_at: Option<i64>,
    /// The recorded step times; replaying moves labrat's clock forward to keep up with them,
    /// so time-based behaviour (GitLab's one-minute touch throttle) replays faithfully.
    expected_times: Option<Vec<i64>>,
    clock_offset: i64,
    /// Wall-clock time (ms) the scenario started at; in replay, the recording's start, which
    /// labrat's clock is set to so that dates in responses match the recording day.
    started_at: i64,
    /// labrat's clock minus the real clock at the start of a replay.
    base_offset: i64,
    /// The SSH port the instance puts into `ssh_url_to_repo`.
    ssh_port: u16,
    /// `GITLAB_EXTRA_HEADERS` while recording; empty otherwise.
    extra_headers: Vec<(String, String)>,
    /// Fake CI while recording: the jobs the runner picked and hasn't finished, by ref, as
    /// `(job id, job token)`.
    ci_running: std::collections::HashMap<String, Vec<(i64, String)>>,
    /// The project whose jobs the runner keeps; other projects' jobs are finished at once.
    ci_project: Option<i64>,
    /// When each recorded step was sent (replaying): fake CI actions happen just before the
    /// next step, so labrat's clock moves there first.
    send_times: Option<Vec<i64>>,
    /// Fake CI action times: recorded ones (recording), the recording's (replaying), and how
    /// many actions replayed so far.
    ci_times: Vec<i64>,
    expected_ci_times: Option<Vec<i64>>,
    ci_done: usize,
    /// Each picked job's ref and pick time (recording), the recording's (replaying), and how
    /// many were replayed.
    ci_picks: Vec<Value>,
    expected_ci_picks: Option<Vec<Value>>,
    ci_picks_done: usize,
    /// When GitLab had created each `ci_pipeline` pipeline (recording), the recording's
    /// (replaying), and how many were replayed: labrat creates its pipeline at that time.
    pub(crate) ci_created: Vec<i64>,
    pub(crate) expected_ci_created: Option<Vec<i64>>,
    pub(crate) ci_created_done: usize,
    /// The pipeline `ci_pipeline` started.
    ci_run: Option<pipelines::CiRun>,
    /// The CSRF token of each web session (by its cookie header), from its last page.
    pub(crate) csrf: std::collections::HashMap<String, String>,
    /// The last HTML page `send_web` got.
    pub(crate) last_html: Option<String>,
    /// Response headers the step being recorded compares besides `COMPARED_HEADERS`.
    pub(crate) extra_compared: Vec<String>,
}

/// One HTTP response with its parsed JSON body.
#[derive(Debug, Clone)]
pub struct Res {
    pub status: u16,
    pub headers: reqwest::header::HeaderMap,
    pub body: Value,
}

impl Res {
    pub fn id(&self) -> i64 {
        self.body["id"]
            .as_i64()
            .unwrap_or_else(|| panic!("no id in {}", self.body))
    }

    pub fn get(&self, key: &str) -> &Value {
        &self.body[key]
    }
}

/// Headers compared between GitLab and labrat.
const COMPARED_HEADERS: &[&str] = &[
    "content-type",
    "x-total",
    "x-total-pages",
    "x-page",
    "x-per-page",
    "x-next-page",
    "x-prev-page",
    "link",
    "www-authenticate",
    "location",
];

/// The edition a scenario runs as. The `conformance_ee` test binary runs the EE recordings
/// (`fixtures-ee/`); every other binary runs the CE ones (`fixtures/`). `LABRAT_EDITION=ce|ee`
/// overrides that.
pub fn edition() -> labrat_core::Edition {
    match std::env::var("LABRAT_EDITION").as_deref() {
        Ok("ee") => return labrat_core::Edition::Ee,
        Ok("ce") => return labrat_core::Edition::Ce,
        _ => {}
    }
    let exe = std::env::current_exe().ok();
    let name = exe.as_ref().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("");
    if name.starts_with("conformance_ee") {
        labrat_core::Edition::Ee
    } else {
        labrat_core::Edition::Ce
    }
}

fn fixture_path(name: &str) -> PathBuf {
    let dir = if edition().is_ee() { "fixtures-ee" } else { "fixtures" };
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(dir)
        .join(format!("{name}.json"))
}

/// Extra request headers for the reference instance, from `GITLAB_EXTRA_HEADERS`
/// (`Name: value` pairs separated by `;`). They are for a proxy in front of the instance, such
/// as an access gateway. They are sent only while recording and are never recorded: every
/// mention of them is removed from the fixture, and the fixture isn't written if one remains.
/// The `.gitlab-ci.yml` fake CI scenarios commit: one job, for merge request pipelines only.
pub const CI_CONFIG: &str = "test:\n  script: echo ok\n  rules:\n    - if: $CI_PIPELINE_SOURCE == \"merge_request_event\"\n";

/// What the fake runner reports about itself: GitLab drops jobs (`runner_unsupported`) for
/// runners that don't announce the features a current runner has.
fn runner_info() -> Value {
    let features = [
        "variables", "image", "services", "artifacts", "cache", "fallback_cache_keys", "shared", "upload_multiple_artifacts",
        "upload_raw_artifacts", "session", "terminal", "refspecs", "masking", "proxy", "raw_variables", "artifacts_exclude",
        "multi_build_steps", "trace_reset", "trace_checksum", "trace_size", "vault_secrets", "cancelable", "return_exit_code",
        "service_variables", "service_multiple_aliases", "image_executor_opts", "service_executor_opts", "cancel_gracefully",
        "native_steps_integration", "two_phase_job_commit", "job_inputs",
    ];
    let f: serde_json::Map<String, Value> = features.iter().map(|k| (k.to_string(), Value::Bool(true))).collect();
    json!({"name": "gitlab-runner", "version": "18.11.0", "revision": "fake", "platform": "linux", "architecture": "amd64", "executor": "shell", "shell": "bash", "features": f})
}

pub fn extra_headers() -> Vec<(String, String)> {
    std::env::var("GITLAB_EXTRA_HEADERS")
        .unwrap_or_default()
        .split(';')
        .filter_map(|p| {
            let (k, v) = p.split_once(':')?;
            let (k, v) = (k.trim(), v.trim());
            (!k.is_empty() && !v.is_empty()).then(|| (k.to_string(), v.to_string()))
        })
        .collect()
}

/// Checks once per process that the instance being recorded is the edition being recorded, so
/// CE responses never land in `fixtures-ee/` or the other way round.
async fn check_recorded_edition(http: &reqwest::Client, base: &str, token: &str) {
    static CHECKED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    CHECKED
        .get_or_init(|| async {
            let v: Value = http
                .get(format!("{base}/api/v4/version"))
                .header("PRIVATE-TOKEN", token)
                .send()
                .await
                .expect("version request failed")
                .json()
                .await
                .expect("version is not JSON (is the access gateway letting requests through?)");
            let ee = v["enterprise"].as_bool().unwrap_or(false);
            assert_eq!(
                ee,
                edition().is_ee(),
                "recording {:?} fixtures, but {base} is {} ({})",
                edition(),
                if ee { "EE" } else { "CE" },
                v["version"]
            );
        })
        .await;
}

/// Starts labrat in-process. `external_url` is the recorded instance's URL, so generated
/// content (READMEs, links inside files) is byte-identical to the recording.
async fn start_labrat(external_url: &str, ssh_port: u16) -> Target {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let root_token = "glpat-labrat-root-token-000".to_string();
    let config = labrat_core::Config {
        external_url: external_url.to_string(),
        ssh_host: "localhost".into(),
        ssh_port,
        root_password: "labrat-root-password".into(),
        root_token: Some(root_token.clone()),
        edition: edition(),
    };
    let app = Arc::new(labrat_core::App {
        db: labrat_core::Db::open(":memory:").unwrap(),
        config,
    });
    labrat_api::bootstrap(&app).unwrap();
    // Sidekiq picks jobs up after a moment: a request sent right after creating an MR still
    // sees it `preparing`, and one right after a read sees `checking`.
    let mut per_kind = std::collections::HashMap::new();
    per_kind.insert("mr_after_create".to_string(), 300);
    per_kind.insert("mr_check_mergeability".to_string(), 300);
    per_kind.insert("mr_check_mergeability_closed".to_string(), 1500);
    // EE's Sidekiq picked approval events up quicker than CE's in the recordings.
    per_kind.insert("approval_events".to_string(), if edition().is_ee() { 0 } else { 200 });
    // EE: approvals re-sync after a push or a draft becoming ready.
    per_kind.insert("approvals_sync".to_string(), 750);
    // EE: the cherry-pick note follows the commit's cross-references.
    per_kind.insert("cherry_pick_note".to_string(), 400);
    per_kind.insert("note_event".to_string(), 300);
    // EE evaluates approval policies on a new MR after its mergeability check.
    per_kind.insert("policies_evaluate".to_string(), 600);
    // EE fake CI: Sidekiq creates MR pipelines and train car pipelines a moment later.
    per_kind.insert("mr_create_pipeline".to_string(), 1000);
    per_kind.insert("merge_train_refresh".to_string(), 380);
    per_kind.insert("fake_ci_enqueue".to_string(), 1000);
    per_kind.insert("merge_train_process".to_string(), 1000);
    // EE updates a pipeline's status from its jobs a moment after they change.
    per_kind.insert("fake_ci_process".to_string(), 700);
    // `PostReceive` -> `ProcessCommitWorker`: two Sidekiq hops before "mentioned in commit".
    per_kind.insert("commit_cross_references".to_string(), 750);
    // `PostReceive` -> `UpdateMergeRequestsWorker`: the MR refresh after a push.
    per_kind.insert("update_merge_requests".to_string(), 750);
    labrat_core::jobs::set_delays(labrat_core::jobs::Delays { default_ms: 0, per_kind_ms: per_kind, jitter_ms: 0 });
    // GitLab's sample award for emoji hook tests has id 1; keep real award ids clear of it,
    // as they are on any instance that has seen awards.
    app.db
        .tx(|c| {
            c.execute("INSERT INTO sqlite_sequence (name, seq) VALUES ('award_emoji', 1000)", [])?;
            Ok::<_, labrat_core::Error>(())
        })
        .unwrap();
    let served = app.clone();
    tokio::spawn(async move {
        axum::serve(listener, labrat_api::router(served)).await.unwrap();
    });
    let base = format!("http://localhost:{port}");
    // Mirror the reference instance: an admin user `claude` whose token drives the scenarios.
    let http = reqwest::Client::new();
    let r: Value = http
        .post(format!("{base}/api/v4/users"))
        .header("PRIVATE-TOKEN", &root_token)
        .json(
            &json!({"username": "claude", "name": "Claude", "email": "claude@gitlab.unhood.org",
                      "password": "claude-password-123", "admin": true, "skip_confirmation": true}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let uid = r["id"].as_i64().expect("claude user");
    // On the reference instance `claude` has existed for long: EE has settled its highest
    // role (a license seat), which takes ten minutes for a new user.
    app.db
        .tx(|c| {
            c.execute("UPDATE users SET created_at = 1577836800000 WHERE id = ?1", [uid])?;
            Ok::<_, labrat_core::Error>(())
        })
        .unwrap();
    let t: Value = http
        .post(format!("{base}/api/v4/users/{uid}/personal_access_tokens"))
        .header("PRIVATE-TOKEN", &root_token)
        .json(&json!({"name": "claude-code", "scopes": ["api", "read_repository", "write_repository", "admin_mode"]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    Target {
        base,
        public_base: external_url.to_string(),
        admin_token: t["token"].as_str().unwrap().to_string(),
        recording: false,
        app: Some(app),
    }
}

impl Scenario {
    pub async fn new(name: &str) -> Scenario {
        let recording = std::env::var("LABRAT_RECORD").is_ok_and(|v| v == "1");
        let fixture: Option<Value> = if recording {
            None
        } else {
            let path = fixture_path(name);
            let data = std::fs::read_to_string(&path).unwrap_or_else(|_| {
                panic!(
                    "missing fixture {}; record it with LABRAT_RECORD=1",
                    path.display()
                )
            });
            Some(serde_json::from_str(&data).unwrap())
        };
        let extra_headers = if recording { extra_headers() } else { vec![] };
        let mut default_headers = reqwest::header::HeaderMap::new();
        for (k, v) in &extra_headers {
            default_headers.insert(
                reqwest::header::HeaderName::from_bytes(k.as_bytes()).expect("header name"),
                reqwest::header::HeaderValue::from_str(v).expect("header value"),
            );
        }
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .default_headers(default_headers)
            .build()
            .unwrap();
        let mut ssh_port = 2424;
        let (target, run) = if recording {
            let base = std::env::var("GITLAB_URL").expect("GITLAB_URL");
            let token = std::env::var("GITLAB_TOKEN").expect("GITLAB_TOKEN");
            // The URL the instance puts into its responses, when it differs from the one it is
            // reached at (for example behind a proxy).
            let public_base = std::env::var("GITLAB_PUBLIC_URL").unwrap_or_else(|_| base.clone());
            if let Ok(p) = std::env::var("GITLAB_SSH_PORT") {
                ssh_port = p.parse().expect("GITLAB_SSH_PORT");
            }
            check_recorded_edition(&http, &base, &token).await;
            let run = format!("r{:06x}", rand::random::<u32>() & 0xffffff);
            let target = Target {
                public_base,
                base,
                admin_token: token,
                recording: true,
                app: None,
            };
            (target, run)
        } else {
            let f = fixture.as_ref().unwrap();
            let public = f["base"]
                .as_str()
                .unwrap_or("http://localhost:8929")
                .to_string();
            let run = f["run"].as_str().unwrap_or("r000000").to_string();
            ssh_port = f["ssh_port"].as_u64().map(|p| p as u16).unwrap_or(2424);
            (start_labrat(&public, ssh_port).await, run)
        };
        // Prefer completion times; older recordings only have send times.
        let expected_times = fixture
            .as_ref()
            .and_then(|v| v["done_times"].as_array().or(v["times"].as_array()))
            .map(|a| a.iter().filter_map(Value::as_i64).collect());
        let wall_now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
        // Recordings made before `started_at` existed were all made on 2026-11-07.
        let started_at = match &fixture {
            Some(v) => v["started_at"].as_i64().unwrap_or(LEGACY_RECORDING_START),
            None => wall_now,
        };
        let base_offset = started_at - wall_now;
        if !recording {
            let url = format!("{}/-/labrat/time?offset_ms={base_offset}", target.base);
            let r = reqwest::Client::new().post(&url).send().await.expect("clock request failed");
            assert!(r.status().is_success(), "setting the labrat clock failed: {}", r.status());
        }
        let send_times = fixture.as_ref().and_then(|v| v["times"].as_array()).map(|a| a.iter().filter_map(Value::as_i64).collect());
        let expected_ci_times = fixture.as_ref().and_then(|v| v["ci_times"].as_array()).map(|a| a.iter().filter_map(Value::as_i64).collect());
        let expected_ci_picks = fixture.as_ref().and_then(|v| v["ci_picks"].as_array()).cloned();
        let expected_ci_created = fixture.as_ref().and_then(|v| v["ci_created"].as_array()).map(|a| a.iter().filter_map(Value::as_i64).collect());
        let expected = fixture.map(|v| v["steps"].as_array().unwrap().clone());
        let mut norm = Normalizer::new(&target.public_base, &run);
        // Behind a proxy, GitLab's web and OAuth responses name the instance by the host requests
        // reach it at (over plain `http` when the proxy terminates TLS): that's the base too.
        if target.recording && target.base != target.public_base {
            let host = target.base.split_once("://").map(|(_, h)| h).unwrap_or(&target.base).trim_end_matches('/').to_string();
            for scheme in ["https", "http"] {
                norm.aliases.push((format!("{scheme}://{host}"), target.public_base.trim_end_matches('/').to_string()));
            }
        }
        norm.set_today(&days_to_date(started_at.div_euclid(86_400_000)));
        Scenario {
            name: name.to_string(),
            target,
            run,
            http,
            norm,
            steps: vec![],
            expected,
            failures: vec![],
            started: std::time::Instant::now(),
            times: vec![],
            done_times: vec![],
            pending_at: None,
            expected_times,
            clock_offset: 0,
            started_at,
            base_offset,
            ssh_port,
            extra_headers,
            ci_running: Default::default(),
            ci_project: None,
            send_times,
            ci_times: vec![],
            expected_ci_times,
            ci_done: 0,
            ci_picks: vec![],
            expected_ci_picks,
            ci_picks_done: 0,
            ci_created: vec![],
            expected_ci_created,
            ci_created_done: 0,
            ci_run: None,
            csrf: Default::default(),
            last_html: None,
            extra_compared: vec![],
        }
    }

    /// Fake CI: gives the project a `.gitlab-ci.yml` with one `test` job for merge request
    /// pipelines (a recorded commit to `main`). When replaying, labrat's fake CI is switched on
    /// for the project too (labrat doesn't read the file), with jobs that wait for `ci_finish`.
    pub async fn ci_enable(&mut self, label: &str, project: i64, token: &str) -> Res {
        let res = self
            .step(
                label,
                Method::POST,
                &format!("/projects/{project}/repository/commits"),
                Some(token),
                json!({"branch": "main", "commit_message": "Add CI", "actions": [{"action": "create", "file_path": ".gitlab-ci.yml", "content": CI_CONFIG}]}),
                "commit",
            )
            .await;
        self.ci_project = Some(project);
        if !self.target.recording {
            let url = format!("{}/-/labrat/projects/{project}/ci", self.target.base);
            let r = self.http.put(&url).json(&json!({"enabled": true, "jobs": ["test"], "runner": {"mode": "manual"}})).send().await.expect("ci request failed");
            assert!(r.status().is_success(), "enabling labrat's fake CI failed: {}", r.status());
        }
        res
    }

    /// EE code owners: commits a `CODEOWNERS` file built from `sections` to `branch` (a recorded
    /// step; `create` picks the file action). When replaying, labrat's code owners test endpoint
    /// gets the same sections too, since labrat doesn't read the file.
    ///
    /// `sections` is a list of `{"name": null | "Section", "approvals": N?, "optional": bool?,
    /// "entries": [{"pattern": "/docs/", "owners": ["@user", "@group/path"]}]}`; the unnamed
    /// section, if any, comes first.
    pub async fn code_owners(&mut self, label: &str, project: i64, token: &str, branch: &str, sections: Value, create: bool) -> Res {
        let mut text = String::new();
        for s in sections.as_array().expect("sections") {
            if let Some(name) = s["name"].as_str() {
                if !text.is_empty() {
                    text.push('\n');
                }
                let caret = if s["optional"].as_bool() == Some(true) { "^" } else { "" };
                let n = s["approvals"].as_i64().map(|n| format!("[{n}]")).unwrap_or_default();
                text.push_str(&format!("{caret}[{name}]{n}\n"));
            }
            for e in s["entries"].as_array().expect("entries") {
                let owners: Vec<&str> = e["owners"].as_array().expect("owners").iter().filter_map(Value::as_str).collect();
                text.push_str(&format!("{} {}\n", e["pattern"].as_str().expect("pattern"), owners.join(" ")));
            }
        }
        let action = if create { "create" } else { "update" };
        let res = self
            .step(
                label,
                Method::POST,
                &format!("/projects/{project}/repository/commits"),
                Some(token),
                json!({"branch": branch, "commit_message": "Update CODEOWNERS", "actions": [{"action": action, "file_path": "CODEOWNERS", "content": text}]}),
                "commit",
            )
            .await;
        if !self.target.recording {
            let url = format!("{}/-/labrat/projects/{project}/code_owners", self.target.base);
            let r = self.http.put(&url).json(&json!({"branch": branch, "sections": sections})).send().await.expect("code owners request failed");
            assert!(r.status().is_success(), "setting labrat's code owners failed: {}", r.status());
        }
        res
    }

    /// EE approval policies: `policies` is the `approval_policy` list of a security policy file
    /// (GitLab's policy schema, as JSON). When recording, the project gets a security policy
    /// project (once) whose policy file is replaced through a merged MR, none of it recorded,
    /// and the call waits until the project lists the policies. When replaying, labrat's
    /// approval policies test endpoint gets the same list.
    pub async fn approval_policies(&mut self, project_path: &str, policies: Value) {
        if !self.target.recording {
            let url = format!("{}/-/labrat/projects/{}/approval_policies", self.target.base, project_path.replace('/', "%2F"));
            let r = self.http.put(&url).json(&json!({"approval_policy": policies})).send().await.expect("approval policies request failed");
            assert!(r.status().is_success(), "setting labrat's approval policies failed: {} {}", r.status(), r.text().await.unwrap_or_default());
            return;
        }
        let token = self.target.admin_token.clone();
        let api = |p: &str| format!("{}/api/v4{p}", self.target.base);
        let gql = format!("{}/api/graphql", self.target.base);
        let q = |query: &str, vars: Value| json!({"query": query, "variables": vars});
        let r: Value = self
            .http
            .post(&gql)
            .header("PRIVATE-TOKEN", &token)
            .json(&q("query($p: ID!) { project(fullPath: $p) { securityPolicyProject { id fullPath } } }", json!({"p": project_path})))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let spp = match r["data"]["project"]["securityPolicyProject"]["fullPath"].as_str() {
            Some(p) => p.to_string(),
            None => {
                let r: Value = self
                    .http
                    .post(&gql)
                    .header("PRIVATE-TOKEN", &token)
                    .json(&q("mutation($p: String!) { securityPolicyProjectCreate(input: {fullPath: $p}) { project { fullPath } errors } }", json!({"p": project_path})))
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                r["data"]["securityPolicyProjectCreate"]["project"]["fullPath"].as_str().unwrap_or_else(|| panic!("no security policy project: {r}")).to_string()
            }
        };
        let enc = spp.replace('/', "%2F");
        // The policy file, as JSON (which YAML reads as it is), through an MR: the policy
        // project's default branch is protected.
        let branch = format!("p{:06x}", rand::random::<u32>() & 0xffffff);
        let file = "/repository/files/.gitlab%2Fsecurity-policies%2Fpolicy.yml?ref=main";
        let exists = self.http.get(api(&format!("/projects/{enc}{file}"))).header("PRIVATE-TOKEN", &token).send().await.unwrap().status().is_success();
        let content = serde_json::to_string_pretty(&json!({"approval_policy": policies})).unwrap();
        let action = if exists { "update" } else { "create" };
        let r = self
            .http
            .post(api(&format!("/projects/{enc}/repository/commits")))
            .header("PRIVATE-TOKEN", &token)
            .json(&json!({"branch": branch, "start_branch": "main", "commit_message": "Update policies", "actions": [{"action": action, "file_path": ".gitlab/security-policies/policy.yml", "content": content}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 201, "policy commit: {}", r.text().await.unwrap_or_default());
        let mr: Value = self
            .http
            .post(api(&format!("/projects/{enc}/merge_requests")))
            .header("PRIVATE-TOKEN", &token)
            .json(&json!({"source_branch": branch, "target_branch": "main", "title": "Update policies", "remove_source_branch": true}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let iid = mr["iid"].as_i64().unwrap_or_else(|| panic!("policy MR: {mr}"));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
        loop {
            let r = self.http.put(api(&format!("/projects/{enc}/merge_requests/{iid}/merge"))).header("PRIVATE-TOKEN", &token).send().await.unwrap();
            if r.status().is_success() {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "merging the policy MR: {}", r.text().await.unwrap_or_default());
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        // Wait for the project to list exactly these policies.
        let want: Vec<String> = policies.as_array().unwrap().iter().filter_map(|p| p["name"].as_str().map(str::to_string)).collect();
        loop {
            let r: Value = self
                .http
                .post(&gql)
                .header("PRIVATE-TOKEN", &token)
                .json(&q("query($p: ID!) { project(fullPath: $p) { approvalPolicies { nodes { name } } } }", json!({"p": project_path})))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let mut have: Vec<String> = r["data"]["project"]["approvalPolicies"]["nodes"].as_array().map(|a| a.iter().filter_map(|n| n["name"].as_str().map(str::to_string)).collect()).unwrap_or_default();
            have.sort();
            let mut w = want.clone();
            w.sort();
            if have == w {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "the policies didn't show up: {r}");
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        // Their rules are synced in the background.
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        self.settle().await;
    }

    /// Fake CI: a runner picks up `count` pending jobs of the project, which start running.
    /// Recording waits until that many were picked (finishing other projects' jobs at once);
    /// replaying picks them at the recorded times and fails the scenario when the count
    /// differs. Both wait for things to settle, so the pipelines read as running.
    pub async fn ci_pick(&mut self, count: usize) {
        let project = self.ci_project.expect("ci_enable first");
        if self.target.recording {
            let mut first_at: Option<i64> = None;
            let token = std::env::var("GITLAB_RUNNER_TOKEN").expect("GITLAB_RUNNER_TOKEN (a runner registered on the reference instance)");
            let url = format!("{}/api/v4/jobs/request", self.target.base);
            let mut got = 0;
            let mut skipped: Vec<(Option<i64>, String)> = vec![];
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
            while got < count {
                let r = self.http.post(&url).json(&json!({"token": token, "info": runner_info()})).send().await.expect("job request failed");
                if r.status().as_u16() != 201 {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "only {got} of {count} jobs were picked (picked so far: {:?}; others finished: {:?})",
                        self.ci_picks, skipped
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    continue;
                }
                let job: Value = r.json().await.unwrap();
                let id = job["id"].as_i64().unwrap();
                let jtoken = job["token"].as_str().unwrap().to_string();
                let pid = job["variables"].as_array().and_then(|v| v.iter().find(|x| x["key"] == "CI_PROJECT_ID")).and_then(|x| x["value"].as_str()).and_then(|v| v.parse::<i64>().ok());
                if pid != Some(project) {
                    skipped.push((pid, job["git_info"]["ref"].as_str().unwrap_or("").to_string()));
                    // A leftover job of another scenario: finish it so it doesn't come back.
                    self.ci_put_job(id, &jtoken, "success").await;
                    continue;
                }
                let r#ref = job["git_info"]["ref"].as_str().unwrap_or("").to_string();
                let at = self.started.elapsed().as_millis() as i64;
                self.ci_picks.push(json!([r#ref, at]));
                self.ci_running.entry(r#ref).or_default().push((id, jtoken));
                first_at.get_or_insert(at);
                got += 1;
            }
            self.ci_times.push(first_at.unwrap_or(self.started.elapsed().as_millis() as i64));
            // The pipelines move to `running` in the background: wait for that.
            self.settle().await;
        } else if let Some(picks) = self.expected_ci_picks.clone() {
            // Each job starts when the recording's runner picked it.
            self.ci_done += 1;
            let url = format!("{}/-/labrat/ci/pick", self.target.base);
            let mut got = 0;
            for p in picks.iter().skip(self.ci_picks_done).take(count) {
                let (r#ref, at) = (p[0].as_str().unwrap_or("").to_string(), p[1].as_i64().unwrap_or(0));
                let _ = self.http.get(format!("{}/-/labrat/idle", self.target.base)).send().await;
                self.advance_clock_to(at).await;
                let r: Value = self.http.post(&url).json(&json!({"project_id": project, "ref": r#ref})).send().await.expect("ci request failed").json().await.unwrap();
                got += r["picked"].as_array().map(|a| a.len()).unwrap_or(0);
            }
            self.ci_picks_done += count;
            if got != count {
                self.failures.push(format!("ci_pick: labrat had {got} of the {count} jobs the recording picked"));
            }
        } else {
            let url = format!("{}/-/labrat/ci/pick", self.target.base);
            let _ = self.http.get(format!("{}/-/labrat/idle", self.target.base)).send().await;
            self.sync_ci_clock(true).await;
            let r: Value = self.http.post(&url).json(&json!({"project_id": project})).send().await.expect("ci request failed").json().await.unwrap();
            let got = r["picked"].as_array().map(|a| a.len()).unwrap_or(0);
            if got != count {
                self.failures.push(format!("ci_pick: labrat had {got} pending jobs, the recording picked {count}"));
            }
        }
        if !self.target.recording {
            self.settle().await;
        }
    }

    /// Replaying: moves labrat's clock forward to `want` (ms since the start), if behind.
    async fn advance_clock_to(&mut self, want: i64) {
        let have = self.started.elapsed().as_millis() as i64 + self.clock_offset;
        if want > have {
            self.clock_offset += want - have;
            let url = format!("{}/-/labrat/time?offset_ms={}", self.target.base, self.base_offset + self.clock_offset);
            let r = self.http.post(&url).send().await.expect("clock request failed");
            assert!(r.status().is_success(), "setting the labrat clock failed: {}", r.status());
        }
    }

    /// Fake CI: the running jobs of the pipeline on `ref` finish with `status` (`success` or
    /// `failed`).
    pub async fn ci_finish(&mut self, r#ref: &str, status: &str) {
        let project = self.ci_project.expect("ci_enable first");
        if self.target.recording {
            let jobs = self.ci_running.remove(r#ref).unwrap_or_default();
            assert!(!jobs.is_empty(), "no running job on {}", r#ref);
            self.sync_ci_clock(false).await;
            for (id, token) in jobs {
                self.ci_put_job(id, &token, status).await;
            }
        } else {
            self.sync_ci_clock(false).await;
            let url = format!("{}/-/labrat/ci/finish", self.target.base);
            let r = self.http.post(&url).json(&json!({"project_id": project, "ref": r#ref, "status": status})).send().await.expect("ci request failed");
            assert!(r.status().is_success(), "finishing labrat jobs failed: {}", r.status());
        }
    }

    /// Fake CI while recording: finishes the running jobs no step finished (pipelines that
    /// GitLab canceled meanwhile answer 403, which is fine).
    pub async fn ci_drain(&mut self) {
        if self.target.recording {
            for (_, jobs) in std::mem::take(&mut self.ci_running) {
                for (id, token) in jobs {
                    self.ci_put_job(id, &token, "success").await;
                }
            }
        }
    }

    async fn ci_put_job(&mut self, id: i64, token: &str, status: &str) {
        let mut body = json!({"token": token, "state": status});
        if status == "failed" {
            body["failure_reason"] = json!("script_failure");
        }
        let url = format!("{}/api/v4/jobs/{id}", self.target.base);
        let r = self.http.put(&url).json(&body).send().await.expect("job update failed");
        assert!(matches!(r.status().as_u16(), 200 | 403), "finishing job {id}: {}", r.status());
    }

    /// A name unique to this run: `alice` becomes `alice-r1a2b3c`.
    pub fn name(&self, base: &str) -> String {
        format!("{base}-{}", self.run)
    }

    /// Runs `git` in `dir` (unrecorded) and returns its stdout; panics when git fails.
    /// It is async so the in-process labrat (on the same runtime) can serve git's requests meanwhile.
    pub async fn git(&self, dir: &std::path::Path, args: &[&str]) -> String {
        let out = self
            .git_command()
            .args(args)
            .current_dir(dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", "Labrat Test")
            .env("GIT_AUTHOR_EMAIL", "labrat-test@example.com")
            .env("GIT_COMMITTER_NAME", "Labrat Test")
            .env("GIT_COMMITTER_EMAIL", "labrat-test@example.com")
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .output()
            .await
            .expect("git runs");
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Runs `git push` (or any git command) and records the `remote:` lines it prints as a step.
    pub async fn git_remote_lines(&mut self, label: &str, dir: &std::path::Path, args: &[&str]) {
        let out = self
            .git_command()
            .args(args)
            .current_dir(dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .await
            .expect("git runs");
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        let lines: Vec<Value> = text
            .lines()
            .filter_map(|l| l.strip_prefix("remote:"))
            .map(|l| Value::String(l.trim_end().to_string()))
            .collect();
        let res = Res { status: if out.status.success() { 200 } else { 500 }, headers: Default::default(), body: Value::Array(lines) };
        self.record(label, &Method::POST, "/<git push>", &res, "push");
    }

    /// A `git` command that sends the extra request headers (`http.extraHeader`) while recording.
    fn git_command(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("git");
        if !self.extra_headers.is_empty() {
            cmd.env("GIT_CONFIG_COUNT", self.extra_headers.len().to_string());
            for (i, (k, v)) in self.extra_headers.iter().enumerate() {
                cmd.env(format!("GIT_CONFIG_KEY_{i}"), "http.extraHeader");
                cmd.env(format!("GIT_CONFIG_VALUE_{i}"), format!("{k}: {v}"));
            }
        }
        cmd
    }

    /// The HTTP clone URL of a project on the current target, with `token` as the password.
    pub fn clone_url(&self, full_path: &str, token: &str) -> String {
        let base = &self.target.base;
        let (scheme, rest) = base.split_once("://").unwrap_or(("http", base));
        format!("{scheme}://oauth2:{token}@{rest}/{full_path}.git")
    }

    /// Replaces `text` with `placeholder` wherever it appears in recorded responses (for values
    /// that depend on the day of the run, such as token expiry dates).
    pub fn alias(&mut self, text: &str, placeholder: &str) {
        self.norm.aliases.push((text.to_string(), placeholder.to_string()));
    }

    /// A date `days` from today, as `YYYY-MM-DD`, aliased to `<TODAY+days>` in recordings.
    pub fn date_in(&mut self, days: i64) -> String {
        let s = days_to_date(self.started_at.div_euclid(86_400_000) + days);
        self.alias(&s, &format!("<TODAY+{days}>"));
        s
    }

    pub fn admin(&self) -> String {
        self.target.admin_token.clone()
    }

    /// The instance's URL as it appears in responses (and in references like MR URLs).
    pub fn public_base(&self) -> String {
        self.target.public_base.clone()
    }

    /// Waits for background work: GitLab's Sidekiq when recording, labrat's job queue otherwise.
    pub async fn settle(&mut self) {
        if self.target.recording {
            // Sidekiq's busy counter only updates on heartbeats, so wait until no job is
            // enqueued and the processed counter has been still for a few seconds.
            let url = format!("{}/api/v4/sidekiq/compound_metrics", self.target.base);
            let mut last = -1i64;
            let mut still_since = std::time::Instant::now();
            for _ in 0..200 {
                let m: Value = match self
                    .http
                    .get(&url)
                    .header("PRIVATE-TOKEN", &self.target.admin_token)
                    .send()
                    .await
                {
                    Ok(r) => r.json().await.unwrap_or(Value::Null),
                    Err(_) => Value::Null,
                };
                let enqueued = m["jobs"]["enqueued"].as_i64().unwrap_or(0);
                let processed = m["jobs"]["processed"].as_i64().unwrap_or(0);
                if processed != last || enqueued > 0 {
                    last = processed;
                    still_since = std::time::Instant::now();
                } else if still_since.elapsed() >= std::time::Duration::from_millis(5500) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        } else {
            let _ = self
                .http
                .get(format!("{}/-/labrat/idle", self.target.base))
                .send()
                .await;
        }
    }

    /// Polls `path` (unrecorded) until `done` holds, so slow GitLab background work finishes.
    /// labrat gets the same single request so side effects of the GET match.
    pub async fn poll(&mut self, path: &str, done: impl Fn(&Value) -> bool) {
        let token = self.target.admin_token.clone();
        for _ in 0..if self.target.recording { 40 } else { 1 } {
            let r = self
                .send(Method::GET, path, Some(&token), Value::Null)
                .await;
            if done(&r.body) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        self.settle().await;
    }

    /// Waits until an MR is prepared and its merge status settled.
    pub async fn poll_mr(&mut self, project: i64, iid: i64) {
        let path = format!("/projects/{project}/merge_requests/{iid}");
        self.poll(&path, |b| {
            !b["prepared_at"].is_null()
                && !matches!(
                    b["merge_status"].as_str(),
                    Some("checking") | Some("unchecked") | Some("preparing")
                )
        })
        .await;
    }

    /// Sends a request; `body` goes as JSON for non-GET requests and as query params for GET.
    pub async fn send(
        &mut self,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Value,
    ) -> Res {
        let url = if path.starts_with("/api/graphql") {
            format!("{}{}", self.target.base, path)
        } else {
            format!("{}/api/v4{}", self.target.base, path)
        };
        let mut rb = self.http.request(method.clone(), &url);
        // `Bearer <token>` goes in an `Authorization` header (OAuth tokens), anything else in
        // `PRIVATE-TOKEN`.
        match token {
            Some(t) if t.starts_with("Bearer ") => rb = rb.header("Authorization", t),
            Some(t) => rb = rb.header("PRIVATE-TOKEN", t),
            None => {}
        }
        if method == Method::GET || method == Method::DELETE {
            if let Value::Object(m) = &body {
                let pairs: Vec<(String, String)> = m
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            match v {
                                Value::String(s) => s.clone(),
                                other => other.to_string(),
                            },
                        )
                    })
                    .collect();
                rb = rb.query(&pairs);
            }
        } else if !body.is_null() {
            rb = rb.json(&body);
        }
        // While recording through a proxy, the proxy's own 502/503/504 pages ("error code: 502")
        // mean the request never reached GitLab: wait and send it again.
        let retry = if self.target.recording && !self.extra_headers.is_empty() { rb.try_clone() } else { None };
        let mut resp = rb.send().await.expect("request failed");
        let mut status = resp.status().as_u16();
        let mut headers = resp.headers().clone();
        let mut bytes = resp.bytes().await.unwrap();
        if let Some(rb) = retry {
            for attempt in 1..=6 {
                if !(502..=504).contains(&status) || !bytes.starts_with(b"error code:") {
                    break;
                }
                eprintln!("proxy {status} on {method} {path}; retry {attempt}");
                tokio::time::sleep(std::time::Duration::from_secs(10 * attempt)).await;
                resp = rb.try_clone().unwrap().send().await.expect("request failed");
                status = resp.status().as_u16();
                headers = resp.headers().clone();
                bytes = resp.bytes().await.unwrap();
            }
        }
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()))
        };
        Res {
            status,
            headers,
            body,
        }
    }

    /// Sends a request with a raw body of the given content type (not recorded).
    pub async fn send_raw(&mut self, method: Method, path: &str, token: Option<&str>, content_type: &str, body: &[u8]) -> Res {
        self.sync_clock().await;
        let mut rb = self.http.request(method, format!("{}/api/v4{}", self.target.base, path)).header("Content-Type", content_type).body(body.to_vec());
        if let Some(t) = token {
            rb = rb.header("PRIVATE-TOKEN", t);
        }
        Self::finish_response(rb.send().await.expect("request failed")).await
    }

    /// Sends a request and records the step for comparison. `kind` names the type of the
    /// top-level object(s), used to map ids ("user", "project", "namespace", ...).
    pub async fn step(
        &mut self,
        label: &str,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Value,
        kind: &str,
    ) -> Res {
        self.sync_clock().await;
        let res = self.send(method.clone(), path, token, body.clone()).await;
        self.record(label, &method, path, &res, kind);
        self.hook_extra_headers(&method, path, &res).await;
        res
    }

    /// While recording through a proxy that needs `GITLAB_EXTRA_HEADERS`, webhook deliveries to
    /// the receiver need them too: after a hook is created or updated, they are added to it as
    /// custom headers (unrecorded). `record` hides them from every recorded response.
    async fn hook_extra_headers(&mut self, method: &Method, path: &str, res: &Res) {
        if self.extra_headers.is_empty() || !(200..300).contains(&res.status) || !(*method == Method::POST || *method == Method::PUT) {
            return;
        }
        let path = path.split('?').next().unwrap_or(path);
        let re = regex::Regex::new(r"^((?:/projects/[^/]+)?/hooks)(?:/(\d+))?$").unwrap();
        let Some(c) = re.captures(path) else { return };
        let id = match c.get(2) {
            Some(m) => m.as_str().to_string(),
            None => match res.body["id"].as_i64() {
                Some(id) => id.to_string(),
                None => return,
            },
        };
        let token = self.target.admin_token.clone();
        for (k, v) in self.extra_headers.clone() {
            let r = self
                .send(Method::PUT, &format!("{}/{id}/custom_headers/{k}", &c[1]), Some(&token), json!({"value": v}))
                .await;
            assert!((200..300).contains(&r.status), "adding {k} to hook {id}: {} {}", r.status, r.body);
        }
    }

    /// Before a recorded step: remember when it was sent (recording), or move labrat's clock so
    /// at least as much time has passed as when GitLab answered it (checking). GitLab writes near
    /// the end of a request, so labrat handles the step at GitLab's completion time.
    /// Replaying: before a fake CI action, moves labrat's clock to just before the next step
    /// was sent in the recording, when the reference instance's runner acted.
    /// `pick`: a pick ends right before the next step; a finish follows the previous step.
    /// Recordings that kept their CI action times (`ci_times`) use those instead.
    async fn sync_ci_clock(&mut self, pick: bool) {
        let elapsed = self.started.elapsed().as_millis() as i64;
        if self.target.recording {
            self.ci_times.push(elapsed);
            return;
        }
        let n = self.ci_done;
        self.ci_done += 1;
        let want = match self.expected_ci_times.as_ref().and_then(|t| t.get(n).copied()) {
            Some(t) => t,
            None if pick => match self.send_times.as_ref().and_then(|t| t.get(self.steps.len()).copied()) {
                Some(t) => t - 1,
                None => return,
            },
            None => match self.steps.len().checked_sub(1).and_then(|i| self.expected_times.as_ref().and_then(|t| t.get(i).copied())) {
                Some(t) => t,
                None => return,
            },
        };
        let have = elapsed + self.clock_offset;
        if want > have {
            self.clock_offset += want - have;
            let url = format!("{}/-/labrat/time?offset_ms={}", self.target.base, self.base_offset + self.clock_offset);
            let r = self.http.post(&url).send().await.expect("clock request failed");
            assert!(r.status().is_success(), "setting the labrat clock failed: {}", r.status());
        }
    }

    /// Replaying: moves labrat's clock forward to `want` (ms since the scenario started), if it
    /// is behind.
    pub(crate) async fn advance_clock(&mut self, want: i64) {
        let have = self.started.elapsed().as_millis() as i64 + self.clock_offset;
        if want > have {
            self.clock_offset += want - have;
            let url = format!("{}/-/labrat/time?offset_ms={}", self.target.base, self.base_offset + self.clock_offset);
            let r = self.http.post(&url).send().await.expect("clock request failed");
            assert!(r.status().is_success(), "setting the labrat clock failed: {}", r.status());
        }
    }

    pub(crate) async fn sync_clock_pub(&mut self) {
        self.sync_clock().await
    }

    async fn sync_clock(&mut self) {
        let elapsed = self.started.elapsed().as_millis() as i64;
        if self.target.recording {
            self.pending_at = Some(elapsed);
            return;
        }
        let Some(want) = self.expected_times.as_ref().and_then(|t| t.get(self.steps.len()).copied()) else { return };
        let have = elapsed + self.clock_offset;
        if want > have {
            self.clock_offset += want - have;
            let url = format!("{}/-/labrat/time?offset_ms={}", self.target.base, self.base_offset + self.clock_offset);
            let r = self.http.post(&url).send().await.expect("clock request failed");
            assert!(r.status().is_success(), "setting the labrat clock failed: {}", r.status());
        }
    }

    /// A multipart upload (`file` plus text fields) to an API path, recorded as a step.
    #[allow(clippy::too_many_arguments)]
    pub async fn step_upload(&mut self, label: &str, path: &str, token: Option<&str>, field: &str, filename: &str, content_type: &str, data: &[u8], kind: &str) -> Res {
        self.step_upload_with(Method::POST, label, path, token, field, filename, content_type, data, kind).await
    }

    /// `step_upload` with another method (`PUT` for an avatar, say).
    #[allow(clippy::too_many_arguments)]
    pub async fn step_upload_with(&mut self, method: Method, label: &str, path: &str, token: Option<&str>, field: &str, filename: &str, content_type: &str, data: &[u8], kind: &str) -> Res {
        self.sync_clock().await;
        let url = format!("{}/api/v4{}", self.target.base, path);
        let part = reqwest::multipart::Part::bytes(data.to_vec()).file_name(filename.to_string()).mime_str(content_type).unwrap();
        let form = reqwest::multipart::Form::new().part(field.to_string(), part);
        let mut rb = self.http.request(method.clone(), &url).multipart(form);
        if let Some(t) = token {
            rb = rb.header("PRIVATE-TOKEN", t);
        }
        let res = Self::finish_response(rb.send().await.expect("request failed")).await;
        self.record(label, &method, path, &res, kind);
        res
    }

    /// A GET outside the API (web paths such as uploaded files), recorded as a step.
    pub async fn step_web(&mut self, label: &str, path: &str, token: Option<&str>) -> Res {
        self.sync_clock().await;
        let url = format!("{}{}", self.target.base, path);
        let mut rb = self.http.get(&url);
        if let Some(t) = token {
            rb = rb.header("PRIVATE-TOKEN", t);
        }
        let res = Self::finish_response(rb.send().await.expect("request failed")).await;
        self.record(label, &Method::GET, path, &res, "upload");
        res
    }

    /// Signs in through the web form, as a browser does, and returns the session's `Cookie`
    /// header. Web routes (such as upload downloads) only accept a session, not a token.
    pub async fn web_sign_in(&self, login: &str, password: &str) -> String {
        let mut jar: Vec<(String, String)> = vec![];
        let keep = |jar: &mut Vec<(String, String)>, h: &reqwest::header::HeaderMap| {
            for v in h.get_all(reqwest::header::SET_COOKIE) {
                let Some((k, v)) = v.to_str().unwrap_or("").split(';').next().and_then(|c| c.split_once('=')) else { continue };
                jar.retain(|(n, _)| n != k);
                jar.push((k.trim().to_string(), v.to_string()));
            }
        };
        let cookie = |jar: &Vec<(String, String)>| jar.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ");
        let url = format!("{}/users/sign_in", self.target.base);
        let r = self.http.get(&url).send().await.expect("sign-in page");
        keep(&mut jar, r.headers());
        let page = r.text().await.unwrap_or_default();
        // GitLab's form carries a CSRF token; labrat's doesn't need one.
        let token = regex::Regex::new(r#"name="authenticity_token" value="([^"]*)""#).unwrap().captures(&page).map(|c| c[1].to_string()).unwrap_or_default();
        let form = [("authenticity_token", token.as_str()), ("user[login]", login), ("user[password]", password)];
        let r = self.http.post(&url).header(reqwest::header::COOKIE, cookie(&jar)).form(&form).send().await.expect("sign-in");
        assert_eq!(r.status().as_u16(), 302, "sign-in as {login} failed");
        keep(&mut jar, r.headers());
        cookie(&jar)
    }

    /// A browser download of a web path (`GET`, or `HEAD` with `head`), with a session cookie
    /// from `web_sign_in` or anonymously. Records the status, the headers that decide how a
    /// browser treats the file, and the body (HTML pages are reduced to `"<html>"`).
    pub async fn step_download(&mut self, label: &str, path: &str, session: Option<&str>, head: bool) -> Res {
        self.download(label, path, session, None, head).await
    }

    /// `step_download` with a `PRIVATE-TOKEN` header instead of a session.
    pub async fn step_download_token(&mut self, label: &str, path: &str, token: &str) -> Res {
        self.download(label, path, None, Some(token), false).await
    }

    async fn download(&mut self, label: &str, path: &str, session: Option<&str>, token: Option<&str>, head: bool) -> Res {
        self.sync_clock().await;
        let url = format!("{}{}", self.target.base, path);
        let method = if head { Method::HEAD } else { Method::GET };
        let mut rb = self.http.request(method.clone(), &url);
        if let Some(c) = session {
            rb = rb.header(reqwest::header::COOKIE, c);
        }
        if let Some(t) = token {
            rb = rb.header("PRIVATE-TOKEN", t);
        }
        let resp = rb.send().await.expect("request failed");
        let status = resp.status().as_u16();
        let mut headers = resp.headers().clone();
        // Redirects are recorded as paths: an instance behind a proxy may name itself by
        // another scheme or host than the one requests go to.
        if let Some(loc) = headers.get("location").and_then(|v| v.to_str().ok()).map(str::to_string) {
            let path = url::Url::parse(&loc).map(|u| u.path().to_string()).unwrap_or(loc);
            headers.insert("location", path.parse().unwrap());
        }
        let bytes = resp.bytes().await.unwrap();
        let text = String::from_utf8_lossy(&bytes);
        let header = |h: &str| headers.get(h).and_then(|v| v.to_str().ok()).map(|v| Value::String(v.to_string())).unwrap_or(Value::Null);
        let mut body = json!({
            "content-disposition": header("content-disposition"),
            "cache-control": header("cache-control"),
            "x-content-type-options": header("x-content-type-options"),
            "location": header("location"),
            "body": if text.to_ascii_lowercase().contains("<html") { "<html>".into() } else { text.into_owned() },
        });
        // A caching proxy in front of the instance rewrites the `Cache-Control` of error pages,
        // so recordings made through one leave it out, and replays follow the recording.
        let cache = headers.get("cache-control").and_then(|v| v.to_str().ok()).unwrap_or("");
        let proxied = self.target.recording && !self.extra_headers.is_empty() && (status != 200 || cache.contains("public"));
        let unrecorded = self.expected.as_ref().and_then(|e| e.get(self.steps.len())).is_some_and(|e| e["body"].get("cache-control").is_none());
        if proxied || unrecorded {
            body.as_object_mut().unwrap().remove("cache-control");
        }
        let res = Res { status, headers, body };
        self.record(label, &method, path, &res, "upload");
        res
    }

    /// A repository archive download (`GET`, or `HEAD` with `head`) of an API path with its
    /// query, with extra request headers. Records the status, `Content-Type`,
    /// `Content-Disposition` and the body: an archive as what it unpacks to
    /// (`archive::describe`), anything else as JSON or text.
    pub async fn step_archive(&mut self, label: &str, path: &str, token: Option<&str>, headers: &[(&str, &str)], head: bool) -> Res {
        self.sync_clock().await;
        let method = if head { Method::HEAD } else { Method::GET };
        let mut rb = self.http.request(method.clone(), format!("{}/api/v4{}", self.target.base, path));
        if let Some(t) = token {
            rb = rb.header("PRIVATE-TOKEN", t);
        }
        for (k, v) in headers {
            rb = rb.header(*k, *v);
        }
        let resp = rb.send().await.expect("request failed");
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let bytes = resp.bytes().await.unwrap();
        let content = if bytes.is_empty() {
            Value::Null
        } else if let Some(a) = archive::describe(&bytes) {
            a
        } else {
            serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()))
        };
        // Workhorse sends non-ASCII names as raw UTF-8.
        let disposition = headers.get("content-disposition").map(|v| Value::String(String::from_utf8_lossy(v.as_bytes()).into_owned())).unwrap_or(Value::Null);
        let mut body = json!({"content-disposition": disposition, "body": content});
        // Cloudflare answers a `HEAD` for a file it would cache (`.zip`, `.gz`, `.bz2`, `.tar`)
        // with the headers of a `GET`, so recordings made through the proxy leave the
        // disposition out, and replays follow the recording.
        let file = path.split('?').next().unwrap_or(path);
        let cacheable = [".zip", ".gz", ".bz2", ".tar"].iter().any(|e| file.ends_with(e));
        let proxied = self.target.recording && !self.extra_headers.is_empty() && head && cacheable;
        let unrecorded = self.expected.as_ref().and_then(|e| e.get(self.steps.len())).is_some_and(|e| e["body"].get("content-disposition").is_none());
        if proxied || unrecorded {
            body.as_object_mut().unwrap().remove("content-disposition");
        }
        let res = Res { status, headers, body };
        self.record(label, &method, path, &res, "archive");
        res
    }

    async fn finish_response(resp: reqwest::Response) -> Res {
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let bytes = resp.bytes().await.unwrap();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()))
        };
        Res { status, headers, body }
    }

    /// A GraphQL request (`POST /api/graphql`), recorded as a step.
    pub async fn graphql(&mut self, label: &str, token: Option<&str>, query: &str, variables: Value) -> Res {
        let mut body = json!({"query": query});
        if !variables.is_null() {
            body["variables"] = variables;
        }
        self.step(label, Method::POST, "/api/graphql", token, body, "graphql").await
    }

    /// A GraphQL request with an `operationName`.
    pub async fn graphql_named(&mut self, label: &str, token: Option<&str>, query: &str, op: &str) -> Res {
        let body = json!({"query": query, "operationName": op});
        self.step(label, Method::POST, "/api/graphql", token, body, "graphql").await
    }

    pub fn record(&mut self, label: &str, method: &Method, path: &str, res: &Res, kind: &str) {
        let mut headers = Map::new();
        let extra: Vec<String> = self.extra_compared.clone();
        for h in COMPARED_HEADERS.iter().copied().chain(extra.iter().map(String::as_str)) {
            if let Some(v) = res.headers.get(h) {
                headers.insert(
                    h.to_string(),
                    Value::String(v.to_str().unwrap_or("").to_string()),
                );
            }
        }
        let path = self.norm.string(path, "");
        let mut body = res.body.clone();
        sort_rule_users(&mut body);
        if kind == "health" {
            forget_disk_sizes(&mut body);
        }
        forget_statistics_sizes(&mut body);
        let mut step = json!({
            "label": label,
            "request": format!("{method} {path}"),
            "status": res.status,
            "headers": Value::Object(headers),
            "body": body,
        });
        self.norm.value(&mut step["headers"], "header");
        self.norm.value_kind(&mut step["body"], kind);
        if !self.extra_headers.is_empty() {
            let names: Vec<String> = self.extra_headers.iter().map(|(k, _)| k.to_ascii_lowercase()).collect();
            strip_headers(&mut step["body"], &names);
        }
        if self.target.recording && std::env::var("HOOK_PUBLIC_URL").is_ok() {
            receiver_response_headers(&mut step["body"]);
        }
        let idx = self.steps.len();
        let at = self.pending_at.take().unwrap_or_else(|| self.started.elapsed().as_millis() as i64);
        self.times.push(at);
        self.done_times.push(self.started.elapsed().as_millis() as i64);
        if let Some(expected) = &self.expected {
            match expected.get(idx) {
                Some(exp) => {
                    let diff = if edition().is_ee() {
                        let (mut e, mut a) = (exp.clone(), step.clone());
                        sort_reviewers(&mut e);
                        sort_reviewers(&mut a);
                        forget_admin_sign_in(&mut e);
                        forget_admin_sign_in(&mut a);
                        forget_code_owner_reset_status(&mut e);
                        forget_code_owner_reset_status(&mut a);
                        sort_policy_violations(&mut e);
                        sort_policy_violations(&mut a);
                        forget_policy_rule_modified(&mut e);
                        forget_policy_rule_modified(&mut a);
                        normalize::diff(&e, &a, "")
                    } else {
                        normalize::diff(exp, &step, "")
                    };
                    if let Some(diff) = diff {
                        self.failures.push(format!("step {idx} `{label}`: {diff}"));
                    }
                }
                None => self
                    .failures
                    .push(format!("step {idx} `{label}` is not in the fixture")),
            }
        }
        self.steps.push(step);
    }

    /// Writes the fixture (recording) or fails the test with all differences (checking).
    pub fn finish(self) {
        if self.target.recording {
            let path = fixture_path(&self.name);
            let data = json!({"scenario": self.name, "base": self.target.public_base, "ssh_port": self.ssh_port, "run": self.run, "steps": self.steps, "times": self.times, "done_times": self.done_times, "ci_times": self.ci_times, "ci_picks": self.ci_picks, "ci_created": self.ci_created, "started_at": self.started_at});
            let text = serde_json::to_string_pretty(&data).unwrap() + "\n";
            let lower = text.to_ascii_lowercase();
            if let Ok(t) = std::env::var("GITLAB_RUNNER_TOKEN") {
                assert!(t.is_empty() || !text.contains(&t), "not writing {}: it contains the runner token", path.display());
            }
            for marker in ["CF_Authorization", "Cf-Ray", "cloudflareaccess", "glcbt-"] {
                assert!(!text.contains(marker), "not writing {}: it mentions {marker}", path.display());
            }
            for (k, v) in &self.extra_headers {
                assert!(
                    !text.contains(v.as_str()) && !lower.contains(&k.to_ascii_lowercase()),
                    "not writing {}: it mentions the extra header {k}",
                    path.display()
                );
            }
            if let Ok(base) = std::env::var("GITLAB_URL") {
                let host = base.split_once("://").map(|(_, h)| h).unwrap_or(&base).to_string();
                assert!(
                    base == self.target.public_base || !text.contains(&format!("://{host}")),
                    "not writing {}: it contains the proxy URL {base}",
                    path.display()
                );
            }
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            eprintln!("recorded {}", path.display());
            return;
        }
        let expected = self.expected.unwrap();
        let mut failures = self.failures;
        // A failing background job is a labrat bug even when the responses happen to match.
        if let Some(app) = &self.target.app {
            let errors: Vec<String> = app
                .db
                .read(|c| {
                    let mut st = c.prepare("SELECT kind || ': ' || error FROM job_failures ORDER BY id")?;
                    let v = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
                    Ok::<_, labrat_core::Error>(v)
                })
                .unwrap_or_default();
            for e in errors {
                failures.push(format!("background job failed: {e}"));
            }
        }
        if expected.len() > self.steps.len() {
            failures.push(format!(
                "fixture has {} steps, run produced {}",
                expected.len(),
                self.steps.len()
            ));
        }
        if !failures.is_empty() {
            let actual = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target-actual")
                .join(format!("{}.json", self.name));
            let _ = std::fs::create_dir_all(actual.parent().unwrap());
            let _ = std::fs::write(
                &actual,
                serde_json::to_string_pretty(&json!({"steps": self.steps})).unwrap(),
            );
            panic!(
                "{} differences in scenario `{}` (actual output: {}):\n  {}",
                failures.len(),
                self.name,
                actual.display(),
                failures.join("\n  ")
            );
        }
    }
}

/// A webhook receiver reachable from the reference GitLab (in Docker, via the bridge
/// gateway) and from in-process labrat. Records every request it gets.
pub struct Receiver {
    pub url: String,
    requests: Arc<std::sync::Mutex<Vec<Value>>>,
    seen: usize,
}

/// Request headers of webhook deliveries that are compared.
const HOOK_HEADERS: &[&str] = &[
    "content-type",
    "user-agent",
    "idempotency-key",
    "x-gitlab-event",
    "x-gitlab-webhook-uuid",
    "x-gitlab-instance",
    "x-gitlab-token",
    "x-gitlab-event-uuid",
    "authorization",
    "x-custom",
];

impl Scenario {
    /// Starts a webhook receiver. Its URL is normalized to `<HOOK>`.
    ///
    /// While recording, the reference instance has to reach it. By default it listens on all
    /// interfaces and GitLab (in Docker) reaches it through the bridge gateway. When the instance
    /// is elsewhere, set `HOOK_PUBLIC_URL` to a URL that forwards to `HOOK_LISTEN_PORT` on this
    /// machine (a tunnel, for example): every receiver then shares one listener on that port
    /// and gets its own path prefix, which is removed again before deliveries are recorded.
    pub async fn receiver(&mut self) -> Receiver {
        let requests: Arc<std::sync::Mutex<Vec<Value>>> = Default::default();
        let tunnel = std::env::var("HOOK_PUBLIC_URL").ok().filter(|_| self.target.recording);
        let url = if let Some(public) = tunnel {
            let port: u16 = std::env::var("HOOK_LISTEN_PORT").expect("HOOK_LISTEN_PORT").parse().expect("HOOK_LISTEN_PORT");
            let routes = shared_receiver(port).await;
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
            let prefix = format!("/rx{}-{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed), self.run);
            routes.lock().unwrap().insert(prefix.clone(), requests.clone());
            format!("{}{prefix}", public.trim_end_matches('/'))
        } else {
            let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let host = if self.target.recording { "172.17.0.1" } else { "127.0.0.1" };
            let store = requests.clone();
            let app = axum::Router::new().fallback(move |method: axum::http::Method, uri: axum::http::Uri, headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                let store = store.clone();
                async move { receive(&store, method, uri.to_string(), headers, body) }
            });
            tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            format!("http://{host}:{port}")
        };
        self.norm.aliases.push((url.clone(), "<HOOK>".into()));
        Receiver { url, requests, seen: 0 }
    }

    /// Waits for `count` new webhook deliveries and records them as one step, sorted by
    /// a stable key (GitLab delivers concurrently, so arrival order is not meaningful).
    pub async fn deliveries(&mut self, label: &str, rx: &mut Receiver, count: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(if self.target.recording { 90 } else { 10 });
        loop {
            let have = rx.requests.lock().unwrap().len() - rx.seen;
            if have >= count || std::time::Instant::now() > deadline {
                break;
            }
            if !self.target.recording {
                self.settle().await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        // Anything beyond `count` that arrives shortly after is a difference too.
        tokio::time::sleep(std::time::Duration::from_millis(if self.target.recording { 3000 } else { 200 })).await;
        let mut got: Vec<Value> = rx.requests.lock().unwrap()[rx.seen..].to_vec();
        rx.seen += got.len();
        // Pipeline hooks list their jobs in no particular order.
        for d in got.iter_mut() {
            if let Some(b) = d.get_mut("body").and_then(|b| b.get_mut("builds")).and_then(Value::as_array_mut) {
                b.sort_by_key(|j| j["id"].as_i64().unwrap_or(0));
            }
        }
        got.sort_by_key(|d| {
            let b = &d["body"];
            let oa = &b["object_attributes"];
            format!(
                "{}|{}|{}|{}|{}|{}|{}|{}|{}",
                d["headers"]["x-gitlab-event"], b["object_kind"], oa["action"], b["event_type"], b["ref"], oa["note"], oa["status"], b["build_name"], b["build_status"]
            )
        });
        let res = Res {
            status: 200,
            headers: Default::default(),
            body: Value::Array(got),
        };
        self.record(label, &Method::POST, "/<webhook deliveries>", &res, "hook");
    }
}

type Store = Arc<std::sync::Mutex<Vec<Value>>>;

/// Records one delivery and answers it: `500` for paths ending in `/fail`, `200` otherwise.
fn receive(
    store: &Store,
    method: axum::http::Method,
    uri: String,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> (axum::http::StatusCode, [(&'static str, &'static str); 2], &'static str) {
    let mut h = Map::new();
    for name in HOOK_HEADERS {
        if let Some(v) = headers.get(*name) {
            h.insert(name.to_string(), json!(v.to_str().unwrap_or("")));
        }
    }
    let body: Value = serde_json::from_slice(&body).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into()));
    let path = uri.split('?').next().unwrap_or("");
    let status = if path.ends_with("/fail") {
        axum::http::StatusCode::INTERNAL_SERVER_ERROR
    } else {
        axum::http::StatusCode::OK
    };
    store.lock().unwrap().push(json!({
        "request": format!("{method} {uri}"),
        "headers": Value::Object(h),
        "body": body,
    }));
    (status, [("content-type", "text/plain"), ("x-receiver", "conformance")], "received")
}

/// The listener shared by all receivers when recording through `HOOK_PUBLIC_URL`, routing by
/// the first path segment.
async fn shared_receiver(port: u16) -> Arc<std::sync::Mutex<std::collections::HashMap<String, Store>>> {
    type Routes = Arc<std::sync::Mutex<std::collections::HashMap<String, Store>>>;
    static ROUTES: tokio::sync::OnceCell<Routes> = tokio::sync::OnceCell::const_new();
    ROUTES
        .get_or_init(|| async move {
            let routes: Routes = Default::default();
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.expect("HOOK_LISTEN_PORT is in use");
            let r = routes.clone();
            let app = axum::Router::new().fallback(move |method: axum::http::Method, uri: axum::http::Uri, headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                let r = r.clone();
                async move {
                    let full = uri.to_string();
                    let rest = full.trim_start_matches('/');
                    let (first, tail) = rest.split_once(['/', '?']).map(|(a, _)| (a, &rest[a.len()..])).unwrap_or((rest, ""));
                    let store = r.lock().unwrap().get(&format!("/{first}")).cloned();
                    match store {
                        Some(store) => {
                            let tail = if tail.is_empty() || tail.starts_with('?') { format!("/{tail}") } else { tail.to_string() };
                            receive(&store, method, tail, headers, body)
                        }
                        None => (axum::http::StatusCode::NOT_FOUND, [("content-type", "text/plain"), ("x-receiver", "conformance")], "unknown receiver"),
                    }
                }
            });
            // The runtime of the first scenario that needs it may end with that scenario, so the
            // listener gets a thread and runtime of its own.
            let std_listener = listener.into_std().unwrap();
            std::thread::spawn(move || {
                tokio::runtime::Runtime::new().unwrap().block_on(async move {
                    let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
                    axum::serve(listener, app).await.unwrap();
                });
            });
            routes
        })
        .await
        .clone()
}

/// A hook delivery log (`response_headers`) recorded through the tunnel shows the tunnel's
/// response headers (cookies, ray ids and so on), not the receiver's. Puts back exactly what the
/// receiver sends, in the order GitLab logs it when it reaches the receiver directly.
fn receiver_response_headers(v: &mut Value) {
    match v {
        Value::Object(m) => {
            if let Some(Value::Object(h)) = m.get_mut("response_headers") {
                let get = |name: &str| h.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone());
                if get("X-Receiver").is_some() {
                    let mut out = Map::new();
                    out.insert("Content-Type".into(), get("Content-Type").unwrap_or(json!("text/plain")));
                    out.insert("X-Receiver".into(), json!("conformance"));
                    out.insert("Content-Length".into(), get("Content-Length").unwrap_or(json!("8")));
                    out.insert("Connection".into(), json!("close"));
                    if let Some(d) = get("Date") {
                        out.insert("Date".into(), d);
                    }
                    *h = out;
                }
            }
            for x in m.values_mut() {
                receiver_response_headers(x);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(receiver_response_headers),
        _ => {}
    }
}

/// The EE reference's admin (`claude`) gets signed in by something outside the scenarios
/// (no sign-in shows in its audit events), so its own sign-in times depend on the instance's
/// history rather than on the scenario. Replays leave them out of the comparison.
fn forget_admin_sign_in(v: &mut Value) {
    match v {
        Value::Object(m) => {
            if m.get("username").and_then(Value::as_str) == Some("claude") {
                for k in ["last_sign_in_at", "current_sign_in_at"] {
                    if let Some(x) = m.get_mut(k) {
                        *x = Value::Null;
                    }
                }
            }
            m.values_mut().for_each(forget_admin_sign_in);
        }
        Value::Array(a) => a.iter_mut().for_each(forget_admin_sign_in),
        _ => {}
    }
}

/// EE flips a policy approval rule's `modified_from_project_rule` while it evaluates the
/// policies again (one push's two hooks disagree). Replays leave it out of the comparison for
/// policy rules.
fn forget_policy_rule_modified(v: &mut Value) {
    match v {
        Value::Object(m) => {
            if m.get("rule_type").and_then(Value::as_str) == Some("report_approver")
                && let Some(x) = m.get_mut("modified_from_project_rule")
            {
                *x = Value::Null;
            }
            m.values_mut().for_each(forget_policy_rule_modified);
        }
        Value::Array(a) => a.iter_mut().for_each(forget_policy_rule_modified),
        _ => {}
    }
}

/// EE lists an MR's policy violations (`policyViolations.policies`) in an order that changes
/// from one query to the next. Replays compare them sorted by name, and name each policy's id
/// placeholder (`securityPolicyId`, `gid://gitlab/Security::Policy/...`) after the policy, since
/// the placeholders' numbering follows that order.
fn sort_policy_violations(v: &mut Value) {
    let mut names: Vec<(String, String)> = vec![];
    collect_policy_names(v, &mut names);
    sort_policies(v);
    if !names.is_empty() {
        rename_policy_ids(v, &names);
    }
}

fn collect_policy_names(v: &Value, out: &mut Vec<(String, String)>) {
    match v {
        Value::Object(m) => {
            if let (Some(id), Some(name)) = (m.get("securityPolicyId").and_then(Value::as_str), m.get("name").and_then(Value::as_str)) {
                out.push((id.to_string(), format!("<policy:{name}>")));
            }
            m.values().for_each(|x| collect_policy_names(x, out));
        }
        Value::Array(a) => a.iter().for_each(|x| collect_policy_names(x, out)),
        _ => {}
    }
}

fn rename_policy_ids(v: &mut Value, names: &[(String, String)]) {
    match v {
        Value::String(s) => {
            for (id, name) in names {
                if s == id {
                    *s = name.clone();
                } else if let Some(rest) = s.strip_prefix("gid://gitlab/Security::Policy/")
                    && rest == id
                {
                    *s = format!("gid://gitlab/Security::Policy/{name}");
                }
            }
        }
        Value::Object(m) => m.values_mut().for_each(|x| rename_policy_ids(x, names)),
        Value::Array(a) => a.iter_mut().for_each(|x| rename_policy_ids(x, names)),
        _ => {}
    }
}

fn sort_policies(v: &mut Value) {
    match v {
        Value::Object(m) => {
            if let Some(Value::Array(a)) = m.get_mut("policies")
                && a.iter().all(|x| x.get("securityPolicyId").is_some() || x.get("enforcementType").is_some())
            {
                a.sort_by(|p, q| p["name"].as_str().cmp(&q["name"].as_str()));
            }
            m.values_mut().for_each(sort_policies);
        }
        Value::Array(a) => a.iter_mut().for_each(sort_policies),
        _ => {}
    }
}

/// EE takes back code owner approvals after a push while the push's mergeability check runs:
/// the hook it sends (`system_action: code_owner_approvals_reset_on_push`) carries a
/// `merge_status` of `unchecked` or `can_be_merged` (and a matching `detailed_merge_status`)
/// depending on which finished first (both show in one recording). Replays leave those fields
/// out of the comparison.
fn forget_code_owner_reset_status(v: &mut Value) {
    match v {
        Value::Object(m) => {
            if let Some(Value::Object(oa)) = m.get_mut("object_attributes")
                && oa.get("system_action").and_then(Value::as_str) == Some("code_owner_approvals_reset_on_push")
            {
                for k in ["merge_status", "detailed_merge_status"] {
                    if let Some(x) = oa.get_mut(k) {
                        *x = Value::Null;
                    }
                }
            }
            m.values_mut().for_each(forget_code_owner_reset_status);
        }
        Value::Array(a) => a.iter_mut().for_each(forget_code_owner_reset_status),
        _ => {}
    }
}

/// GitLab EE lists an MR's reviewers (REST, GraphQL, hooks and quick action changes) in an
/// order that follows its database rows' history rather than any `ORDER BY`: the recordings
/// show the same reviewers and request coming back in different orders. Replays compare them
/// as sets, sorted by username (or by value for id lists).
fn sort_reviewers(v: &mut Value) {
    fn key(x: &Value) -> String {
        let u = x.get("user").unwrap_or(x);
        match u.get("username") {
            Some(n) => n.as_str().unwrap_or_default().to_string(),
            None => u.to_string(),
        }
    }
    fn sort_list(x: &mut Value) {
        match x {
            Value::Array(a) => a.sort_by_key(key),
            Value::Object(o) => {
                for k in ["nodes", "previous", "current"] {
                    if let Some(Value::Array(a)) = o.get_mut(k) {
                        a.sort_by_key(key);
                    }
                }
            }
            _ => {}
        }
    }
    match v {
        Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                if matches!(k.as_str(), "reviewers" | "reviewer_ids") {
                    sort_list(x);
                }
                sort_reviewers(x);
            }
        }
        Value::Array(a) => {
            // `GET /merge_requests/:iid/reviewers`: `{user, state, created_at}` entries.
            if !a.is_empty() && a.iter().all(|r| r.get("user").is_some() && r.get("state").is_some() && r.get("created_at").is_some()) {
                a.sort_by_key(key);
            }
            a.iter_mut().for_each(sort_reviewers)
        }
        _ => {}
    }
}

/// GitLab EE lists an approval rule's users and eligible approvers without an `ORDER BY`, so
/// their order varies from call to call. Sorts them by username (before ids are normalized).
fn sort_rule_users(v: &mut Value) {
    match v {
        Value::Object(m) => {
            let rule = m.contains_key("approvals_required") || m.contains_key("approvalsRequired");
            for (k, x) in m.iter_mut() {
                if rule && matches!(k.as_str(), "users" | "eligible_approvers" | "eligibleApprovers" | "approvers" | "approved_by" | "approvedBy") {
                    let list = match x {
                        Value::Array(a) => Some(a),
                        Value::Object(o) => match o.get_mut("nodes") {
                            Some(Value::Array(a)) => Some(a),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some(a) = list
                        && a.iter().all(|u| u["username"].is_string()) {
                            a.sort_by(|p, q| p["username"].as_str().cmp(&q["username"].as_str()));
                        }
                }
                sort_rule_users(x);
            }
        }
        Value::Array(a) => {
            // Lists of approval rules: EE copies project rules onto an MR in no fixed order,
            // so the MR's rules (and their ids) come in varying order.
            let key = |r: &Value| -> Option<(String, String)> {
                let t = r.get("rule_type").or_else(|| r.get("type"))?.as_str()?.to_lowercase();
                let n = r.get("name")?.as_str()?.to_string();
                (r.get("approvals_required").is_some() || r.get("approvalsRequired").is_some() || r.get("rule_type").is_some()).then_some((t, n))
            };
            if !a.is_empty() && a.iter().all(|r| key(r).is_some()) {
                a.sort_by_key(|r| key(r).unwrap());
            }
            a.iter_mut().for_each(sort_rule_users)
        }
        _ => {}
    }
}

/// Removes every mention of the headers `names` (lowercase) from a recorded body: object keys,
/// and `{"key": name}` entries such as a hook's `custom_headers`.
fn strip_headers(v: &mut Value, names: &[String]) {
    match v {
        Value::Object(m) => {
            m.retain(|k, _| !names.contains(&k.to_ascii_lowercase()));
            for x in m.values_mut() {
                strip_headers(x, names);
            }
        }
        Value::Array(a) => {
            a.retain(|x| !x["key"].as_str().is_some_and(|k| names.contains(&k.to_ascii_lowercase())));
            for x in a.iter_mut() {
                strip_headers(x, names);
            }
        }
        _ => {}
    }
}

/// 2026-11-07 12:00 UTC: the start assumed for recordings without `started_at`.
const LEGACY_RECORDING_START: i64 = 1_794_052_800_000;

/// `YYYY-MM-DD` for a day number (days since 1970-01-01), using the civil-from-days algorithm.
fn days_to_date(z: i64) -> String {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{:04}-{:02}-{:02}", if m <= 2 { y + 1 } else { y }, m, d)
}

/// Repository health reports Gitaly's on-disk sizes (zlib-compressed objects, ref files),
/// which labrat, storing objects in SQLite, only approximates: byte counts and the repack time
/// are recorded as placeholders; counts and the report's shape are compared.
fn forget_disk_sizes(v: &mut Value) {
    match v {
        Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                if (k == "size" || k.ends_with("_size") || k == "seconds") && x.is_number() {
                    *x = json!("<BYTES>");
                } else {
                    forget_disk_sizes(x);
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(forget_disk_sizes),
        _ => {}
    }
}

/// Project `statistics` report disk sizes too (the repository's, and their sum): recorded as
/// placeholders, as for repository health.
fn forget_statistics_sizes(v: &mut Value) {
    match v {
        Value::Object(m) => {
            if let Some(st) = m.get_mut("statistics")
                && let Value::Object(sm) = st
            {
                for k in ["storage_size", "repository_size"] {
                    if sm.get(k).is_some_and(|x| x.as_i64().is_some_and(|n| n > 0)) {
                        sm.insert(k.into(), json!("<BYTES>"));
                    }
                }
            }
            m.values_mut().for_each(forget_statistics_sizes);
        }
        Value::Array(a) => a.iter_mut().for_each(forget_statistics_sizes),
        _ => {}
    }
}

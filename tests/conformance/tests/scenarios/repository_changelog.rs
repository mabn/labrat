//! `GET` and `POST /projects/:id/repository/changelog`: the previous tag, commit ranges,
//! trailers, reverts, authors and merge requests, the configuration file (categories,
//! templates, date format, tag regex, credited groups) and its errors, and committing the
//! release notes into a changelog file.

use labrat_conformance::Scenario;
use reqwest::Method;
use serde_json::json;

const GET: Method = Method::GET;
const POST: Method = Method::POST;
const PUT: Method = Method::PUT;
const DELETE: Method = Method::DELETE;

async fn user_with_token(s: &mut Scenario, base: &str) -> (i64, String, String) {
    let admin = s.admin();
    let username = s.name(base);
    let email = format!("{username}@example.com");
    let u = s
        .step(&format!("create user {base}"), POST, "/users", Some(&admin),
            json!({"username": username, "name": format!("User {base}"), "email": email,
                   "password": "Password-123-labrat", "skip_confirmation": true}), "user")
        .await;
    let id = u.id();
    let t = s.step(&format!("token {base}"), POST, &format!("/users/{id}/personal_access_tokens"), Some(&admin), json!({"name": "t", "scopes": ["api"]}), "token").await;
    (id, t.get("token").as_str().unwrap().to_string(), email)
}

/// GitLab allows five changelog requests a minute per user and project
/// (`project_repositories_changelog`); labrat doesn't rate-limit, so recordings wait instead.
async fn throttle(s: &Scenario, calls: &mut usize) {
    if *calls > 0 && *calls % 5 == 0 && s.target.recording {
        tokio::time::sleep(std::time::Duration::from_secs(61)).await;
    }
    *calls += 1;
}

#[tokio::test]
async fn repository_changelog() {
    let mut s = Scenario::new("repository_changelog").await;
    let admin = s.admin();
    let gpath = s.name("cl");
    let g = s.step("group", POST, "/groups", Some(&admin), json!({"name": gpath, "path": gpath}), "namespace").await;
    let credited = s.name("credited");
    let cg = s.step("credited group", POST, "/groups", Some(&admin), json!({"name": credited, "path": credited}), "namespace").await;
    let p = s.step("project", POST, "/projects", Some(&admin), json!({"name": "app", "namespace_id": g.id()}), "project").await;
    let pid = p.id();
    let (dev_id, dev, dev_email) = user_with_token(&mut s, "dev").await;
    let (_, _, member_email) = user_with_token(&mut s, "member").await;
    let (out_id, out, out_email) = user_with_token(&mut s, "outsider").await;
    let (cred_id, _, cred_email) = user_with_token(&mut s, "cred").await;
    let (rep_id, reporter, _) = user_with_token(&mut s, "rep").await;
    let (guest_id, guest, _) = user_with_token(&mut s, "guest").await;
    for (id, level, who) in [(dev_id, 30, "dev"), (rep_id, 20, "reporter"), (guest_id, 10, "guest"), (out_id, 30, "outsider")] {
        s.step(&format!("add {who}"), POST, &format!("/projects/{pid}/members"), Some(&admin), json!({"user_id": id, "access_level": level}), "member").await;
    }
    s.step("add cred to group", POST, &format!("/groups/{}/members", cg.id()), Some(&admin), json!({"user_id": cred_id, "access_level": 30}), "member").await;

    let dir = std::env::temp_dir().join(format!("labrat-{}-{}", s.name("cl"), if s.target.recording { "gitlab" } else { "labrat" }));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let repo = dir.join("repo");
    s.git(&dir, &["init", "-q", "-b", "main", "repo"]).await;
    let w = |rel: &str, content: &str| {
        let path = repo.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    };
    let mut n = 0;
    let mut commit = async |s: &mut Scenario, msg: &str, email: &str| {
        n += 1;
        w(&format!("f{n}.txt"), &format!("{n}\n"));
        s.git(&repo, &["add", "-A"]).await;
        let author = format!("Someone <{email}>");
        s.git(&repo, &["commit", "-q", "--author", &author, "-m", msg]).await;
        s.git(&repo, &["rev-parse", "HEAD"]).await.trim().to_string()
    };
    commit(&mut s, "Base", "nobody@example.com").await;
    s.git(&repo, &["tag", "v1.0.0"]).await;
    s.git(&repo, &["tag", "v0.9.0"]).await;
    commit(&mut s, "Add search\n\nChangelog: added", &dev_email).await;
    let fix = commit(&mut s, "Fix crash\n\nLonger body.\n\nChangelog: fixed\nType: bug", &member_email).await;
    commit(&mut s, "No trailer here", &dev_email).await;
    commit(&mut s, "Outside help\n\nChangelog: added", &out_email).await;
    commit(&mut s, "Credited work\n\nChangelog: performance", &cred_email).await;
    commit(&mut s, "Unknown author\n\nChangelog: other", "ghost@example.com").await;
    let reverted = commit(&mut s, "Bad idea\n\nChangelog: added", &dev_email).await;
    commit(&mut s, &format!("Revert \"Bad idea\"\n\nThis reverts commit {reverted}.\n\nChangelog: removed"), &dev_email).await;
    commit(&mut s, "Twice\n\nChangelog: added\nChangelog: changed", &dev_email).await;
    s.git(&repo, &["tag", "v1.1.0-rc1"]).await;
    commit(&mut s, "Odd [title] with _markdown_ and \\\\ backslash\n\nChangelog: security", &dev_email).await;
    s.git(&repo, &["tag", "v1.1.0"]).await;
    commit(&mut s, "After 1.1\n\nChangelog: added", &dev_email).await;
    s.git(&repo, &["tag", "2.0.0"]).await;
    s.git(&repo, &["tag", "release-3"]).await;
    commit(&mut s, "Latest\n\nChangelog: fixed\nType: feature", &dev_email).await;
    // Configurations live on their own branch.
    s.git(&repo, &["checkout", "-q", "-b", "config"]).await;
    w(".gitlab/changelog_config.yml", "categories:\n  added: New features\n  fixed: Bug fixes\ndate_format: \"%d %B %Y (%a) %j %-m/%e %H:%M %Z %%\"\n");
    w(".gitlab/template.yml", "template: |\n  {% each categories %}\n  * {{ title }}={{ count }} {{ single_change }}\n  {% each entries %}\n    - {{ title }} | {{ commit.reference }} | {{ commit.trailers }} | {{ author.reference }} | {{ author.contributor }} | {{ author.credit }} | {{ merge_request.reference }} | {{ entries.0.title }} | {{ it.title }} | {{ missing.x }}\n  {% end %}\n  {% end %}\\\n  end\\x {\n  {% if categories.0.entries %}has{% else %}none{% end %}\n");
    w(".gitlab/empty_template.yml", "template: \"{% if categories %}some{% else %}No changes.{% end %}\"\n");
    w(".gitlab/bad_yaml.yml", "categories: [\n");
    w(".gitlab/bad_template.yml", "template: \"{% if x %}never closed\"\n");
    w(".gitlab/bad_categories.yml", "categories:\n  - a\n");
    w(".gitlab/regex.yml", "tag_regex: '^release-(?P<major>\\d+)$'\n");
    w(".gitlab/regex_full.yml", "tag_regex: '^(?P<major>\\d+)\\.(?P<minor>\\d+)\\.(?P<patch>\\d+)$'\n");
    w(".gitlab/bad_regex.yml", "tag_regex: '(unclosed'\n");
    w(".gitlab/loops.yml", "template: \"{% each categories %}{% each entries %}{% each commit.trailers %}{% each it %}{% each it %}x{% end %}{% end %}{% end %}{% end %}{% end %}\"\n");
    w(".gitlab/groups.yml", &format!("include_groups:\n  - {credited}\n  - no-such-group\n"));
    w(".gitlab/empty.yml", "");
    w(".gitlab/list.yml", "- a\n");
    s.git(&repo, &["add", "-A"]).await;
    s.git(&repo, &["commit", "-q", "-m", "Configs"]).await;
    s.git(&repo, &["checkout", "-q", "main"]).await;
    let url = s.clone_url(&format!("{gpath}/app"), &admin);
    s.git(&repo, &["push", "-q", "--tags", &url, "main", "config"]).await;
    s.settle().await;

    // A merged merge request by a user who then leaves the project: a contributor.
    s.step("feature branch", POST, &format!("/projects/{pid}/repository/branches"), Some(&admin), json!({"branch": "feature", "ref": "main"}), "branch").await;
    s.step("feature commit", POST, &format!("/projects/{pid}/repository/commits"), Some(&out), json!({"branch": "feature", "commit_message": "From an MR\n\nChangelog: added", "author_email": out_email, "author_name": "Out", "actions": [{"action": "create", "file_path": "mr.txt", "content": "mr"}]}), "commit").await;
    let mr = s.step("mr", POST, &format!("/projects/{pid}/merge_requests"), Some(&out), json!({"source_branch": "feature", "target_branch": "main", "title": "Feature"}), "mr").await;
    let iid = mr.get("iid").as_i64().unwrap();
    s.poll_mr(pid, iid).await;
    // A participant already, so the merge's "mentioned in commit" note (which GitLab adds
    // concurrently) doesn't decide `subscribed`.
    s.step("comment before merge", POST, &format!("/projects/{pid}/merge_requests/{iid}/notes"), Some(&admin), json!({"body": "Merging"}), "note").await;
    s.step("merge", PUT, &format!("/projects/{pid}/merge_requests/{iid}/merge"), Some(&admin), json!(null), "mr").await;
    s.settle().await;
    s.step("remove outsider", DELETE, &format!("/projects/{pid}/members/{out_id}"), Some(&admin), json!(null), "member").await;

    // Commits with trailers, as the commits API shows them.
    s.step("commit with trailers", GET, &format!("/projects/{pid}/repository/commits/{fix}"), Some(&admin), json!(null), "commit").await;
    s.step("commits with trailers", GET, &format!("/projects/{pid}/repository/commits"), Some(&admin), json!({"ref_name": "v1.1.0", "trailers": true, "per_page": 4}), "commit").await;
    s.step("commits without trailers", GET, &format!("/projects/{pid}/repository/commits"), Some(&admin), json!({"ref_name": "v1.1.0", "per_page": 2}), "commit").await;

    let cl = format!("/projects/{pid}/repository/changelog");
    let tok = Some(admin.as_str());
    let mut calls = 0;
    for (label, q) in [
        ("no version", json!(null)),
        ("bad version", json!({"version": "abc"})),
        ("blank version", json!({"version": ""})),
        ("first version", json!({"version": "1.0.0"})),
        ("older version", json!({"version": "0.1.0"})),
        ("between", json!({"version": "1.0.5"})),
        ("after 1.1", json!({"version": "1.2.0"})),
        ("v prefix", json!({"version": "v1.2.0"})),
        ("prerelease", json!({"version": "1.2.0-rc.1"})),
        ("build meta", json!({"version": "1.2.0+build.5"})),
        ("latest", json!({"version": "3.0.0"})),
        ("existing tag", json!({"version": "1.1.0"})),
        ("from tag", json!({"version": "9.0.0", "from": "v1.0.0"})),
        ("from to", json!({"version": "9.0.0", "from": "v1.0.0", "to": "v1.1.0"})),
        ("from sha", json!({"version": "9.0.0", "from": fix})),
        ("from missing", json!({"version": "9.0.0", "from": "nope"})),
        ("to missing", json!({"version": "9.0.0", "from": "v1.0.0", "to": "nope"})),
        ("from later than to", json!({"version": "9.0.0", "from": "main", "to": "v1.0.0"})),
        ("date", json!({"version": "9.0.0", "from": "v1.1.0", "date": "2026-02-03T04:05:06Z"})),
        ("date offset", json!({"version": "9.0.0", "from": "v1.1.0", "date": "2026-02-03T23:30:00-05:00"})),
        ("date only", json!({"version": "9.0.0", "from": "v1.1.0", "date": "2026-02-03"})),
        ("bad date", json!({"version": "9.0.0", "from": "v1.1.0", "date": "soon"})),
        ("trailer", json!({"version": "9.0.0", "from": "v1.0.0", "trailer": "Type"})),
        ("unused trailer", json!({"version": "9.0.0", "from": "v1.0.0", "trailer": "Nope"})),
        ("config branch", json!({"version": "9.0.0", "from": "v1.0.0", "config_file_ref": "config"})),
        ("template", json!({"version": "9.0.0", "from": "v1.0.0", "config_file_ref": "config", "config_file": ".gitlab/template.yml"})),
        ("empty template", json!({"version": "9.0.0", "from": "main", "config_file_ref": "config", "config_file": ".gitlab/empty_template.yml"})),
        ("empty range", json!({"version": "9.0.0", "from": "main"})),
        ("bad yaml", json!({"version": "9.0.0", "from": "v1.0.0", "config_file_ref": "config", "config_file": ".gitlab/bad_yaml.yml"})),
        ("bad template", json!({"version": "9.0.0", "from": "v1.0.0", "config_file_ref": "config", "config_file": ".gitlab/bad_template.yml"})),
        ("bad categories", json!({"version": "9.0.0", "from": "v1.0.0", "config_file_ref": "config", "config_file": ".gitlab/bad_categories.yml"})),
        ("custom regex", json!({"version": "4.0.0", "config_file_ref": "config", "config_file": ".gitlab/regex.yml"})),
        ("full regex", json!({"version": "2.1.0", "config_file_ref": "config", "config_file": ".gitlab/regex_full.yml"})),
        ("bad regex", json!({"version": "2.1.0", "config_file_ref": "config", "config_file": ".gitlab/bad_regex.yml"})),
        ("loops", json!({"version": "9.0.0", "from": "v1.0.0", "config_file_ref": "config", "config_file": ".gitlab/loops.yml"})),
        ("groups", json!({"version": "9.0.0", "from": "v1.0.0", "config_file_ref": "config", "config_file": ".gitlab/groups.yml"})),
        ("empty config", json!({"version": "9.0.0", "from": "v1.1.0", "config_file_ref": "config", "config_file": ".gitlab/empty.yml"})),
        ("list config", json!({"version": "9.0.0", "from": "v1.1.0", "config_file_ref": "config", "config_file": ".gitlab/list.yml"})),
        ("missing config", json!({"version": "9.0.0", "from": "v1.1.0", "config_file": "nope.yml"})),
        ("missing config ref", json!({"version": "9.0.0", "from": "v1.1.0", "config_file_ref": "nope"})),
    ] {
        throttle(&s, &mut calls).await;
        s.step(&format!("get {label}"), GET, &cl, tok, q, "changelog").await;
    }
    s.step("get reporter", GET, &cl, Some(&reporter), json!({"version": "9.0.0", "from": "v1.1.0"}), "changelog").await;
    s.step("get guest", GET, &cl, Some(&guest), json!({"version": "9.0.0", "from": "v1.1.0"}), "changelog").await;
    s.step("get anonymous", GET, &cl, None, json!({"version": "9.0.0", "from": "v1.1.0"}), "changelog").await;

    // Committing: a new file, then versions inserted in order, an existing one left alone.
    s.step("post reporter", POST, &cl, Some(&reporter), json!({"version": "1.1.0", "from": "v1.0.0"}), "changelog").await;
    throttle(&s, &mut calls).await;
    s.step("post no version", POST, &cl, tok, json!({}), "changelog").await;
    s.step("post dev main", POST, &cl, Some(&dev), json!({"version": "1.1.0", "from": "v1.0.0", "to": "v1.1.0", "date": "2026-01-10T00:00:00Z"}), "changelog").await;
    throttle(&s, &mut calls).await;
    s.step("post", POST, &cl, tok, json!({"version": "1.1.0", "from": "v1.0.0", "to": "v1.1.0", "date": "2026-01-10T00:00:00Z"}), "changelog").await;
    throttle(&s, &mut calls).await;
    s.step("post newer", POST, &cl, tok, json!({"version": "2.0.0", "from": "v1.1.0", "to": "2.0.0", "date": "2026-01-20T00:00:00Z", "message": "Release notes for 2.0"}), "changelog").await;
    throttle(&s, &mut calls).await;
    s.step("post older", POST, &cl, tok, json!({"version": "1.0.0", "from": "v0.9.0", "to": "v1.0.0", "date": "2026-01-01T00:00:00Z"}), "changelog").await;
    throttle(&s, &mut calls).await;
    s.step("post existing", POST, &cl, tok, json!({"version": "1.1.0", "from": "v1.0.0", "to": "v1.1.0"}), "changelog").await;
    s.step_download_token("changelog file", &format!("/api/v4/projects/{pid}/repository/files/CHANGELOG.md/raw?ref=main"), &admin).await;
    s.step("changelog commits", GET, &format!("/projects/{pid}/repository/commits"), tok, json!({"path": "CHANGELOG.md"}), "commit").await;
    throttle(&s, &mut calls).await;
    s.step("post other file", POST, &cl, tok, json!({"version": "1.1.0", "from": "v1.0.0", "to": "v1.1.0", "file": "docs/NEWS.md", "branch": "config", "date": "2026-01-10T00:00:00Z"}), "changelog").await;
    s.step_download_token("other file", &format!("/api/v4/projects/{pid}/repository/files/docs%2FNEWS.md/raw?ref=config"), &admin).await;
    throttle(&s, &mut calls).await;
    s.step("post missing branch", POST, &cl, tok, json!({"version": "1.1.0", "from": "v1.0.0", "branch": "nope"}), "changelog").await;
    throttle(&s, &mut calls).await;
    s.step("post bad range", POST, &cl, tok, json!({"version": "1.1.0", "from": "nope"}), "changelog").await;
    s.step("protect config", POST, &format!("/projects/{pid}/protected_branches"), tok, json!({"name": "config", "push_access_level": 40}), "protected_branch").await;
    s.step("post dev protected", POST, &cl, Some(&dev), json!({"version": "5.0.0", "from": "v1.0.0", "branch": "config"}), "changelog").await;
    s.finish();
}

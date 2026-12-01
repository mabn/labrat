//! `Repositories::ChangelogService`: release notes from the commits between the previous
//! release and a ref, grouped by a trailer's value, rendered with a template and optionally
//! committed into a changelog file (`Gitlab::Changelog::*`, `Repositories::Changelog*Finder`).

pub mod template;

use crate::model::{Namespace, Project, User};
use crate::perms::{GroupPerms, project_access};
use crate::{Config, Error, Result, repo};
use chrono::{DateTime, Datelike, FixedOffset, Timelike};
use labrat_git::{Oid, Repo, archive, walk};
use regex::Regex;
use rusqlite::{Connection, params};
use std::collections::{HashMap, HashSet};
use template::{Template, Val};

pub const DEFAULT_TRAILER: &str = "Changelog";
pub const DEFAULT_FILE: &str = "CHANGELOG.md";
pub const DEFAULT_CONFIG_FILE: &str = ".gitlab/changelog_config.yml";

/// `Gitlab::Changelog::Config::DEFAULT_TEMPLATE`.
const DEFAULT_TEMPLATE: &str = "{% if categories %}\n{% each categories %}\n### {{ title }} ({% if single_change %}1 change{% else %}{{ count }} changes{% end %})\n\n{% each entries %}\n- [{{ title }}]({{ commit.web_url }})\\\n{% if author.credit %} by {{ author.reference }}{% end %}\\\n{% if merge_request %} ([merge request]({{ merge_request.web_url }})){% end %}\n\n{% end %}\n\n{% end %}\n{% else %}\nNo changes.\n{% end %}\n";

/// `Gitlab::Changelog::Config::DEFAULT_TAG_REGEX`.
const DEFAULT_TAG_REGEX: &str = r"^v?(?P<major>0|[1-9]\d*)\.(?P<minor>0|[1-9]\d*)\.(?P<patch>0|[1-9]\d*)(?:-(?P<pre>(?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*)(?:\.(?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*))*))?(?:\+(?P<meta>[0-9a-zA-Z-]+(?:\.[0-9a-zA-Z-]+)*))?$";

/// `Gitlab::Regex.unbounded_semver_regex`, which the API's `version` must match somewhere.
pub fn semver_unbounded() -> &'static Regex {
    static RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?P<major>0|[1-9]\d*)\.(?P<minor>0|[1-9]\d*)\.(?P<patch>0|[1-9]\d*)(?:-(?P<prerelease>(?:\d*[a-zA-Z-][0-9a-zA-Z-]*|[1-9]\d*|0)(?:\.(?:\d*[a-zA-Z-][0-9a-zA-Z-]*|[1-9]\d*|0))*))?(?:\+(?P<build>[0-9a-zA-Z-]+(?:\.[0-9a-zA-Z-]+)*))?").unwrap()
    });
    &RE
}

/// A `Gitlab::Changelog::Error`: the API answers 422 "Failed to generate the changelog: ...".
#[derive(Debug)]
pub enum Failure {
    Changelog(String),
    Other(Error),
}

impl From<Error> for Failure {
    fn from(e: Error) -> Failure {
        Failure::Other(e)
    }
}

impl From<labrat_git::Error> for Failure {
    fn from(e: labrat_git::Error) -> Failure {
        Failure::Other(e.into())
    }
}

impl From<rusqlite::Error> for Failure {
    fn from(e: rusqlite::Error) -> Failure {
        Failure::Other(e.into())
    }
}

fn fail<T>(msg: impl Into<String>) -> std::result::Result<T, Failure> {
    Err(Failure::Changelog(msg.into()))
}

/// The API's parameters, with the service's defaults applied by the caller.
pub struct Request<'a> {
    pub version: &'a str,
    pub from: Option<&'a str>,
    pub to: &'a str,
    pub date: DateTime<FixedOffset>,
    pub trailer: &'a str,
    pub config_file: &'a str,
    pub config_file_ref: &'a str,
}

struct ChangelogConfig {
    date_format: String,
    categories: Vec<(String, String)>,
    template: Template,
    tag_regex: String,
    always_credit: HashSet<i64>,
}

fn yaml_to_val(y: &yaml_rust::Yaml) -> Val {
    use yaml_rust::Yaml;
    match y {
        Yaml::String(s) | Yaml::Real(s) => Val::Str(s.clone()),
        Yaml::Integer(i) => Val::Int(*i),
        Yaml::Boolean(b) => Val::Bool(*b),
        Yaml::Array(a) => Val::List(a.iter().map(yaml_to_val).collect()),
        Yaml::Hash(h) => Val::Map(h.iter().map(|(k, v)| (yaml_to_val(k).to_s(), yaml_to_val(v))).collect()),
        _ => Val::Nil,
    }
}

/// `Gitlab::Changelog::Config.from_git`.
fn load_config(c: &Connection, p: &Project, user: Option<&User>, r: &Repo, path: &str, rf: &str) -> std::result::Result<ChangelogConfig, Failure> {
    let path = if path.is_empty() { DEFAULT_CONFIG_FILE } else { path };
    let rf = if rf.is_empty() { "HEAD" } else { rf };
    let mut cfg = ChangelogConfig {
        date_format: "%Y-%m-%d".into(),
        categories: vec![],
        template: Template::parse(DEFAULT_TEMPLATE).expect("the default template parses"),
        tag_regex: DEFAULT_TAG_REGEX.into(),
        always_credit: HashSet::new(),
    };
    let text = match archive::rev_parse_commit(r, rf, p.default_branch.as_deref())? {
        Some(commit) => match r.entry_at(&r.commit(&commit)?.tree, path)? {
            Some(e) if !e.is_tree() => Some(String::from_utf8_lossy(&r.blob(&e.oid)?).into_owned()),
            _ => None,
        },
        None => None,
    };
    let Some(text) = text.filter(|t| !t.trim().is_empty()) else { return Ok(cfg) };
    let docs = match yaml_rust::YamlLoader::load_from_str(&text) {
        Ok(d) => d,
        Err(_) => return fail(format!("{path} does not contain valid YAML")),
    };
    let hash = match docs.first().map(yaml_to_val) {
        None | Some(Val::Nil) | Some(Val::Str(_)) => return Ok(cfg),
        Some(Val::Map(m)) => m,
        // `from_hash` indexes the array with a string: a `TypeError`.
        Some(_) => return Err(Failure::Other(Error::Api(500, serde_json::json!("500 Internal Server Error")))),
    };
    let get = |k: &str| hash.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone()).filter(|v| !matches!(v, Val::Nil | Val::Bool(false)));
    if let Some(d) = get("date_format") {
        cfg.date_format = d.to_s();
    }
    if let Some(t) = get("template") {
        cfg.template = Template::parse(&t.to_s()).or_else(|e| fail(format!("Failed to parse the template: {e}")))?;
    }
    if let Some(cats) = get("categories") {
        match cats {
            Val::Map(m) => cfg.categories = m.into_iter().map(|(k, v)| (k, v.to_s())).collect(),
            _ => return fail("The \"categories\" configuration key must be a Hash"),
        }
    }
    if let Some(re) = get("tag_regex") {
        cfg.tag_regex = re.to_s();
    }
    let groups: Vec<String> = match get("include_groups") {
        Some(Val::List(l)) => l.iter().map(Val::to_s).collect(),
        Some(v) => vec![v.to_s()],
        None => vec![],
    };
    for g in groups {
        let Some(ns) = Namespace::find_by_full_path(c, &g)?.filter(Namespace::is_group) else { continue };
        if !GroupPerms::load(c, user, &ns)?.read_group() {
            continue;
        }
        let mut st = c.prepare("SELECT user_id FROM members WHERE source_type = 'Namespace' AND source_id = ?1")?;
        let ids: Vec<i64> = st.query_map([ns.id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        cfg.always_credit.extend(ids);
    }
    Ok(cfg)
}

/// RE2 as `Gitlab::UntrustedRegexp` compiles it, with RE2's wording for the common errors.
fn untrusted_regex(re: &str) -> std::result::Result<Regex, String> {
    Regex::new(re).map_err(|e| {
        let open = re.matches('(').count() - re.matches("\\(").count();
        let close = re.matches(')').count() - re.matches("\\)").count();
        if open > close {
            format!("missing ): {re}")
        } else if close > open {
            format!("unexpected ): {re}")
        } else if re.matches('[').count() > re.matches(']').count() {
            format!("missing ]: {}", &re[re.rfind('[').unwrap_or(0)..])
        } else {
            e.to_string().lines().last().unwrap_or("invalid regexp").trim().to_string()
        }
    })
}

/// `ChangelogTagFinder#assemble_version`.
fn assemble(caps: &regex::Captures) -> Option<String> {
    let g = |n: &str| caps.name(n).map(|m| m.as_str());
    let (major, minor, patch) = (g("major")?, g("minor")?, g("patch")?);
    let mut v = format!("{major}.{minor}.{patch}");
    if let Some(b) = g("meta") {
        v.push('+');
        v.push_str(b);
    }
    Some(v)
}

/// The commit of the tag for the release before `version`.
fn previous_tag(r: &Repo, version: &str, regex: &str) -> std::result::Result<Option<Oid>, Failure> {
    let custom = untrusted_regex(regex).or_else(|e| fail(format!("The regular expression to use for finding the previous tag for a version is invalid: {e}")))?;
    let default = Regex::new(DEFAULT_TAG_REGEX).unwrap();
    let requested = default.captures(version).as_ref().and_then(assemble);
    let Some(requested) = requested else {
        return fail("The requested `version` attribute format is not correct. Use formats such as `1.0.0` or `v1.0.0`.");
    };
    let mut tags: HashMap<String, Oid> = HashMap::new();
    let mut versions = vec![requested.clone()];
    for (name, oid) in r.tags()? {
        let Some(caps) = custom.captures(&name) else { continue };
        if caps.name("pre").is_some() {
            continue;
        }
        let Some(v) = assemble(&caps) else { continue };
        tags.insert(v.clone(), oid);
        versions.push(v);
    }
    sort_versions(&mut versions);
    let idx = versions.iter().position(|v| v == &requested);
    Ok(match idx {
        Some(i) if i > 0 => tags.get(&versions[i - 1]).map(|o| r.peel(o)).transpose()?,
        _ => None,
    })
}

/// `VersionSorter.sort!`: numbers compare as numbers, words as words, and a version that goes
/// on with a word (a pre-release) sorts before one that stops.
pub fn sort_versions(v: &mut [String]) {
    v.sort_by(|a, b| version_cmp(a, b));
}

fn version_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    #[derive(PartialEq)]
    enum T {
        N(u128),
        S(String),
    }
    let tok = |s: &str| -> Vec<T> {
        let mut out = vec![];
        let mut cur = String::new();
        let mut digits = None;
        for ch in s.chars() {
            let d = ch.is_ascii_digit();
            if !ch.is_ascii_alphanumeric() {
                if !cur.is_empty() {
                    out.push(if digits == Some(true) { T::N(cur.parse().unwrap_or(u128::MAX)) } else { T::S(cur.clone()) });
                    cur.clear();
                }
                digits = None;
                continue;
            }
            if digits.is_some() && digits != Some(d) && !cur.is_empty() {
                out.push(if digits == Some(true) { T::N(cur.parse().unwrap_or(u128::MAX)) } else { T::S(cur.clone()) });
                cur.clear();
            }
            digits = Some(d);
            cur.push(ch);
        }
        if !cur.is_empty() {
            out.push(if digits == Some(true) { T::N(cur.parse().unwrap_or(u128::MAX)) } else { T::S(cur) });
        }
        out
    };
    let (x, y) = (tok(a), tok(b));
    for i in 0..x.len().max(y.len()) {
        match (x.get(i), y.get(i)) {
            (Some(T::N(p)), Some(T::N(q))) if p != q => return p.cmp(q),
            (Some(T::S(p)), Some(T::S(q))) if p != q => return p.cmp(q),
            (Some(T::N(_)), Some(T::S(_))) => return Ordering::Greater,
            (Some(T::S(_)), Some(T::N(_))) => return Ordering::Less,
            (Some(T::S(_)), None) => return Ordering::Less,
            (None, Some(T::S(_))) => return Ordering::Greater,
            (Some(T::N(_)), None) => return Ordering::Greater,
            (None, Some(T::N(_))) => return Ordering::Less,
            _ => {}
        }
    }
    Ordering::Equal
}

/// git's trailers of a message (`git interpret-trailers --parse`): the last paragraph after
/// the title, when its lines are `Key: value` trailers (continuation lines fold into the
/// previous one). Later keys win, as `to_h` makes them.
pub fn trailers(message: &str) -> Vec<(String, String)> {
    static TRAILER: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| Regex::new(r"^([A-Za-z0-9-]+)\s*:\s*(.*)$").unwrap());
    let msg = message.trim_end();
    let mut paragraphs: Vec<&str> = msg.split("\n\n").filter(|p| !p.trim().is_empty()).collect();
    if paragraphs.len() < 2 {
        return vec![];
    }
    let last = paragraphs.pop().unwrap();
    let mut out: Vec<(String, String)> = vec![];
    let mut others = 0;
    for line in last.lines() {
        if line.starts_with([' ', '\t']) {
            if let Some(l) = out.last_mut() {
                l.1.push(' ');
                l.1.push_str(line.trim());
            }
            continue;
        }
        match TRAILER.captures(line) {
            Some(c) => out.push((c[1].to_string(), c[2].trim().to_string())),
            None => others += 1,
        }
    }
    if out.is_empty() || others > 0 { vec![] } else { out }
}

fn trailer_map(message: &str) -> Vec<(String, String)> {
    let mut m: Vec<(String, String)> = vec![];
    for (k, v) in trailers(message) {
        match m.iter_mut().find(|(key, _)| *key == k) {
            Some(e) => e.1 = v,
            None => m.push((k, v)),
        }
    }
    m
}

/// `User.by_any_email(email, confirmed: true)`.
fn user_by_email(c: &Connection, email: &str) -> Result<Option<User>> {
    let id: Option<i64> = rusqlite::OptionalExtension::optional(c.query_row(
        "SELECT id FROM users WHERE lower(email) = lower(?1) AND confirmed_at IS NOT NULL ORDER BY id LIMIT 1",
        [email],
        |r| r.get(0),
    ))?;
    match id {
        Some(id) => User::find(c, id),
        None => Ok(None),
    }
}

/// `MergeRequests::OldestPerCommitFinder`: the merge request whose merge, squash or merged
/// commit a commit is, else the oldest merged one whose latest diff holds it.
fn merge_requests_for(c: &Connection, r: &Repo, p: &Project, shas: &[Oid]) -> Result<HashMap<Oid, (i64, i64)>> {
    let mut out = HashMap::new();
    let mut st = c.prepare("SELECT id, iid, merge_commit_sha, squash_commit_sha, merged_commit_sha FROM merge_requests WHERE target_project_id = ?1 ORDER BY id")?;
    let rows: Vec<(i64, i64, Option<String>, Option<String>, Option<String>)> =
        st.query_map([p.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<rusqlite::Result<_>>()?;
    let wanted: HashSet<String> = shas.iter().map(Oid::hex).collect();
    for (id, iid, a, b, m) in &rows {
        for s in [b, a, m].into_iter().flatten() {
            if wanted.contains(s)
                && let Ok(o) = Oid::from_hex(s)
            {
                out.insert(o, (*id, *iid));
            }
        }
    }
    let mut st = c.prepare(
        "SELECT mr.id, mr.iid, d.base_commit_sha, d.head_commit_sha FROM merge_requests mr JOIN merge_request_diffs d ON d.id = mr.latest_diff_id
         WHERE mr.target_project_id = ?1 AND mr.state = 'merged' ORDER BY mr.id",
    )?;
    let diffs: Vec<(i64, i64, Option<String>, Option<String>)> =
        st.query_map([p.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<_>>()?;
    for (id, iid, base, head) in diffs {
        let Some(head) = head.and_then(|h| Oid::from_hex(&h).ok()) else { continue };
        let base: Vec<Oid> = base.and_then(|b| Oid::from_hex(&b).ok()).into_iter().collect();
        let commits: HashSet<Oid> = walk::rev_list(r, &[head], &base)?.into_iter().collect();
        for s in shas {
            if commits.contains(s) && !out.contains_key(s) {
                out.insert(*s, (id, iid));
            }
        }
    }
    Ok(out)
}

/// `ProjectTeam#contributor?`: not a member, and the author of a merged merge request here.
fn contributor(c: &Connection, p: &Project, u: &User) -> Result<bool> {
    if project_access(c, u, p)? >= crate::model::access::GUEST {
        return Ok(false);
    }
    let n: i64 = c.query_row(
        "SELECT count(*) FROM merge_requests WHERE target_project_id = ?1 AND author_id = ?2 AND state = 'merged'",
        params![p.id, u.id],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// The release section of the notes, as `Release#to_markdown` renders it.
pub struct Release {
    pub version: String,
    pub markdown: String,
}

/// Builds the release section (`ChangelogService#execute` up to the commit).
pub fn release(cfg: &Config, c: &Connection, p: &Project, user: Option<&User>, req: &Request) -> std::result::Result<Release, Failure> {
    let r = repo::repo(c, p);
    let head = p.default_branch.as_deref();
    let config = load_config(c, p, user, &r, req.config_file, req.config_file_ref)?;
    let from = match req.from {
        Some(f) => f.to_string(),
        None => match previous_tag(&r, req.version, &config.tag_regex)? {
            Some(o) => o.hex(),
            None => return fail("The commit start range is unspecified, and no previous tag could be found to use instead"),
        },
    };
    let resolve = |rev: &str| -> std::result::Result<Option<Oid>, Failure> { Ok(archive::rev_parse_commit(&r, rev, head)?) };
    let (Some(from_oid), Some(to_oid)) = (resolve(&from)?, resolve(req.to)?) else {
        return fail("Invalid or not found commit value in the given range");
    };
    // `git log from..to`, newest first; a commit a later one reverts is left out.
    static REVERT: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| Regex::new(r"(?im)^This reverts commit ([0-9a-f]{40})").unwrap());
    let mut reverted: HashSet<String> = HashSet::new();
    let mut picked: Vec<(Oid, labrat_git::Commit, String)> = vec![];
    for oid in walk::rev_list(&r, &[to_oid], &[from_oid])? {
        if reverted.contains(&oid.hex()) {
            continue;
        }
        let commit = r.commit(&oid)?;
        let description = commit.message.split_once('\n').map(|(_, d)| d).unwrap_or("");
        if let Some(c) = REVERT.captures(description) {
            reverted.insert(c[1].to_ascii_lowercase());
        }
        let tr = trailer_map(&commit.message);
        if let Some((_, v)) = tr.iter().find(|(k, _)| k == req.trailer) {
            let v = v.clone();
            picked.push((oid, commit, v));
        }
    }
    let shas: Vec<Oid> = picked.iter().map(|(o, _, _)| *o).collect();
    let mrs = merge_requests_for(c, &r, p, &shas)?;
    let mut entries: Vec<(String, Vec<Val>)> = config.categories.iter().map(|(_, v)| (v.clone(), vec![])).collect();
    for (oid, commit, category) in picked {
        let title = commit.message.lines().next().unwrap_or("").to_string();
        let trailers = Val::Map(trailer_map(&commit.message).into_iter().map(|(k, v)| (k, Val::Str(v))).collect());
        let mut entry = vec![
            ("title".to_string(), Val::Str(title)),
            (
                "commit".to_string(),
                Val::Map(vec![
                    ("reference".into(), Val::Str(format!("{}@{}", p.full_path, oid.hex()))),
                    ("web_url".into(), Val::Str(cfg.url(&format!("/{}/-/commit/{}", p.full_path, oid.hex())))),
                    ("trailers".into(), trailers),
                ]),
            ),
        ];
        if let Some(u) = user_by_email(c, &commit.author.email)? {
            let contrib = contributor(c, p, &u)?;
            let credit = contrib || config.always_credit.contains(&u.id);
            entry.push((
                "author".into(),
                Val::Map(vec![
                    ("reference".into(), Val::Str(format!("@{}", u.username))),
                    ("contributor".into(), Val::Bool(contrib)),
                    ("credit".into(), Val::Bool(credit)),
                ]),
            ));
        }
        if let Some((_, iid)) = mrs.get(&oid) {
            entry.push((
                "merge_request".into(),
                Val::Map(vec![
                    ("reference".into(), Val::Str(format!("{}!{iid}", p.full_path))),
                    ("web_url".into(), Val::Str(cfg.url(&format!("/{}/-/merge_requests/{iid}", p.full_path)))),
                ]),
            ));
        }
        let cat = config.categories.iter().find(|(k, _)| *k == category).map(|(_, v)| v.clone()).unwrap_or(category);
        match entries.iter_mut().find(|(k, _)| *k == cat) {
            Some(e) => e.1.push(Val::Map(entry)),
            None => entries.push((cat, vec![Val::Map(entry)])),
        }
    }
    let rows: Vec<Val> = entries
        .into_iter()
        .filter(|(_, e)| !e.is_empty())
        .map(|(title, e)| {
            Val::Map(vec![
                ("title".into(), Val::Str(title)),
                ("count".into(), Val::Int(e.len() as i64)),
                ("single_change".into(), Val::Bool(e.len() == 1)),
                ("entries".into(), Val::List(e)),
            ])
        })
        .collect();
    let data = Val::Map(vec![("categories".into(), Val::List(rows))]);
    let body = config.template.evaluate(&data).or_else(fail)?;
    let version = req.version.strip_prefix('v').unwrap_or(req.version).to_string();
    let date = strftime(&req.date, &config.date_format);
    Ok(Release { markdown: format!("## {version} ({date})\n\n{}\n\n", body.trim()), version })
}

/// `Gitlab::Changelog::Generator#add`: the release inserted before the next older version, or
/// at the end.
pub fn insert(existing: &str, rel: &Release) -> String {
    let release_re = Regex::new(&format!(r"^##\s+({})", semver_unbounded().as_str())).unwrap();
    let mut lines: Vec<String> = existing.split_inclusive('\n').map(str::to_string).collect();
    let mut locations: Vec<(String, usize)> = vec![];
    for (i, l) in lines.iter().enumerate() {
        if let Some(c) = release_re.captures(l) {
            let v = c[1].to_string();
            match locations.iter_mut().find(|(k, _)| *k == v) {
                Some(e) => e.1 = i,
                None => locations.push((v, i)),
            }
        }
    }
    let mut versions: Vec<String> = std::iter::once(rel.version.clone()).chain(locations.iter().map(|(v, _)| v.clone())).collect();
    sort_versions(&mut versions);
    versions.reverse();
    let idx = versions.iter().position(|v| *v == rel.version).unwrap_or(0);
    match versions.get(idx + 1).and_then(|v| locations.iter().find(|(k, _)| k == v)) {
        Some((_, line)) => lines.insert(*line, rel.markdown.clone()),
        None => {
            if versions.len() > 1 {
                lines.push("\n".into());
            }
            lines.push(rel.markdown.trim_end().to_string());
            lines.push("\n".into());
        }
    }
    lines.concat()
}

/// Whether a changelog already has the release (`Release#header_start_pattern`).
pub fn has_release(content: &str, version: &str) -> bool {
    Regex::new(&format!(r"(?m)^##\s*{}\s", regex::escape(version))).unwrap().is_match(content)
}

const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
const DAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];

/// Ruby's `DateTime#strftime`.
pub fn strftime(d: &DateTime<FixedOffset>, fmt: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = fmt.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '%' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        let mut flags = String::new();
        while i < chars.len() && "-_0^#".contains(chars[i]) {
            flags.push(chars[i]);
            i += 1;
        }
        let mut width = String::new();
        while i < chars.len() && chars[i].is_ascii_digit() {
            width.push(chars[i]);
            i += 1;
        }
        let mut colons = 0;
        while i < chars.len() && chars[i] == ':' {
            colons += 1;
            i += 1;
        }
        let Some(&conv) = chars.get(i) else {
            out.extend(&chars[start..]);
            break;
        };
        i += 1;
        let off = d.offset().local_minus_utc();
        let tz = |colon: bool| {
            let sign = if off < 0 { '-' } else { '+' };
            let a = off.abs();
            if colon { format!("{sign}{:02}:{:02}", a / 3600, a % 3600 / 60) } else { format!("{sign}{:02}{:02}", a / 3600, a % 3600 / 60) }
        };
        // (text, numeric default width, default pad)
        let num = |v: i64, w: usize, pad: char| (v.to_string(), w, pad, true);
        let txt = |s: String| (s, 0usize, ' ', false);
        let (text, w, pad, numeric) = match conv {
            'Y' => num(i64::from(d.year()), 0, '0'),
            'C' => num(i64::from(d.year()) / 100, 2, '0'),
            'y' => num(i64::from(d.year()) % 100, 2, '0'),
            'm' => num(i64::from(d.month()), 2, '0'),
            'B' => txt(MONTHS[d.month0() as usize].into()),
            'b' | 'h' => txt(MONTHS[d.month0() as usize][..3].into()),
            'd' => num(i64::from(d.day()), 2, '0'),
            'e' => num(i64::from(d.day()), 2, ' '),
            'j' => num(i64::from(d.ordinal()), 3, '0'),
            'H' => num(i64::from(d.hour()), 2, '0'),
            'k' => num(i64::from(d.hour()), 2, ' '),
            'I' => num(i64::from((d.hour() + 11) % 12 + 1), 2, '0'),
            'l' => num(i64::from((d.hour() + 11) % 12 + 1), 2, ' '),
            'M' => num(i64::from(d.minute()), 2, '0'),
            'S' => num(i64::from(d.second()), 2, '0'),
            'L' => num(i64::from(d.nanosecond() / 1_000_000), 3, '0'),
            'N' => num(i64::from(d.nanosecond()), 9, '0'),
            'z' => txt(tz(colons > 0)),
            'Z' => txt(tz(true)),
            'A' => txt(DAYS[d.weekday().num_days_from_monday() as usize].into()),
            'a' => txt(DAYS[d.weekday().num_days_from_monday() as usize][..3].into()),
            'u' => num(i64::from(d.weekday().number_from_monday()), 1, '0'),
            'w' => num(i64::from(d.weekday().num_days_from_sunday()), 1, '0'),
            'p' => txt(if d.hour() < 12 { "AM" } else { "PM" }.into()),
            'P' => txt(if d.hour() < 12 { "am" } else { "pm" }.into()),
            's' => num(d.timestamp(), 0, '0'),
            'F' => txt(format!("{:04}-{:02}-{:02}", d.year(), d.month(), d.day())),
            'D' | 'x' => txt(format!("{:02}/{:02}/{:02}", d.month(), d.day(), d.year() % 100)),
            'T' | 'X' => txt(format!("{:02}:{:02}:{:02}", d.hour(), d.minute(), d.second())),
            'R' => txt(format!("{:02}:{:02}", d.hour(), d.minute())),
            'r' => txt(format!("{:02}:{:02}:{:02} {}", (d.hour() + 11) % 12 + 1, d.minute(), d.second(), if d.hour() < 12 { "AM" } else { "PM" })),
            'c' => txt(format!("{} {} {:>2} {:02}:{:02}:{:02} {}", &DAYS[d.weekday().num_days_from_monday() as usize][..3], &MONTHS[d.month0() as usize][..3], d.day(), d.hour(), d.minute(), d.second(), d.year())),
            'U' => num(i64::from((d.ordinal0() + 7 - d.weekday().num_days_from_sunday()) / 7), 2, '0'),
            'W' => num(i64::from((d.ordinal0() + 7 - d.weekday().num_days_from_monday()) / 7), 2, '0'),
            'G' => num(i64::from(d.iso_week().year()), 0, '0'),
            'V' => num(i64::from(d.iso_week().week()), 2, '0'),
            'n' => txt("\n".into()),
            't' => txt("\t".into()),
            '%' => txt("%".into()),
            _ => {
                out.extend(&chars[start..i]);
                continue;
            }
        };
        let mut text = text;
        if flags.contains('^') {
            text = text.to_uppercase();
        }
        if flags.contains('#') {
            text = if text.chars().any(|c| c.is_lowercase()) { text.to_uppercase() } else { text.to_lowercase() };
        }
        let width: usize = width.parse().unwrap_or(w);
        let pad = if flags.contains('-') {
            None
        } else if flags.contains('_') {
            Some(' ')
        } else if flags.contains('0') {
            Some('0')
        } else if numeric {
            Some(pad)
        } else {
            Some(' ')
        };
        match pad {
            Some(c) if text.chars().count() < width => {
                let fill: String = std::iter::repeat_n(c, width - text.chars().count()).collect();
                if c == '0' && text.starts_with('-') {
                    out.push('-');
                    out.push_str(&fill);
                    out.push_str(&text[1..]);
                } else {
                    out.push_str(&fill);
                    out.push_str(&text);
                }
            }
            _ => out.push_str(&text),
        }
    }
    out
}

/// Grape's `DateTime` coercion (`DateTime.parse`) for the formats clients send.
pub fn parse_datetime(s: &str) -> Option<DateTime<FixedOffset>> {
    let s = s.trim();
    if let Ok(d) = DateTime::parse_from_rfc3339(s) {
        return Some(d);
    }
    for f in ["%Y-%m-%dT%H:%M:%S%.f%z", "%Y-%m-%d %H:%M:%S%.f %z", "%Y-%m-%d %H:%M:%S %z"] {
        if let Ok(d) = DateTime::parse_from_str(s, f) {
            return Some(d);
        }
    }
    let utc = FixedOffset::east_opt(0)?;
    for f in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M"] {
        if let Ok(n) = chrono::NaiveDateTime::parse_from_str(s, f) {
            return n.and_local_timezone(utc).single();
        }
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return d.and_hms_opt(0, 0, 0)?.and_local_timezone(utc).single();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_sort() {
        let mut v: Vec<String> = ["1.10.0", "1.2.0", "1.2.0-rc1", "0.9.0", "2.0.0+build"].iter().map(|s| s.to_string()).collect();
        sort_versions(&mut v);
        assert_eq!(v, ["0.9.0", "1.2.0-rc1", "1.2.0", "1.10.0", "2.0.0+build"]);
    }

    #[test]
    fn trailers_from_the_last_paragraph() {
        assert_eq!(trailers("Fix\n\nBody.\n\nChangelog: fixed\nType: bug"), vec![("Changelog".into(), "fixed".into()), ("Type".into(), "bug".into())]);
        assert!(trailers("Changelog: added").is_empty());
        assert!(trailers("Title\n\nnot a trailer").is_empty());
    }

    #[test]
    fn ruby_strftime() {
        let d = DateTime::parse_from_rfc3339("2026-11-30T07:32:00Z").unwrap();
        assert_eq!(strftime(&d, "%d %B %Y (%a) %j %-m/%e %H:%M %Z %%"), "30 November 2026 (Mon) 334 11/30 07:32 +00:00 %");
    }
}

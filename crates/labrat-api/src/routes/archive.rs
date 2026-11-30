//! `GET`/`HEAD /projects/:id/repository/archive[.format]` (`lib/api/repositories.rb`): Rails
//! picks the commit and the archive's name, Workhorse serves it from its cache or has Gitaly
//! make it with `git archive`.

use crate::ctx::{ApiError, Req};
use crate::find;
use axum::Router;
use axum::http::Method;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use labrat_core::model::Project;
use labrat_core::{App, Error, repo};
use labrat_git::archive::{self, Format};
use labrat_git::{Kind, Oid, Repo};
use rusqlite::{OptionalExtension, params};
use std::sync::Arc;

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/projects/{id}/repository/archive", get(archive_default))
        // `archive.:format`; other names under `repository/` are unknown routes.
        .route("/projects/{id}/repository/{name}", get(archive_suffix))
}

async fn archive_default(req: Req) -> Response {
    serve(req, None).await
}

async fn archive_suffix(req: Req) -> Response {
    let name = req.path_param("name").to_string();
    match name.strip_prefix("archive.").filter(|s| Format::from_suffix(s).is_some()) {
        Some(s) => serve(req, Some(s.to_string())).await,
        None => crate::ctx::json_response(axum::http::StatusCode::NOT_FOUND, &serde_json::json!({"error": "404 Not Found"})),
    }
}

/// `Gitlab::Git::Commit.valid?`: what Rails passes on to Gitaly at all.
fn valid_rev(rev: &str) -> bool {
    !(rev.starts_with('-') || rev.contains(':') || rev.contains('\0') || rev.chars().any(char::is_whitespace))
}

/// `extract_commit_id_from_ref` then `Commit.find`: a tag, then a branch of that name (only
/// the one `ref_type` names, given one), else the revision itself.
fn commit_for(r: &Repo, rev: &str, ref_type: Option<&str>, head: Option<&str>) -> Result<Option<Oid>, Error> {
    let is_id = rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let mut target = None;
    if !is_id {
        let tag = |name: &str| r.ref_oid(&format!("refs/tags/{name}"));
        let branch = |name: &str| r.ref_oid(&format!("refs/heads/{name}"));
        target = match ref_type {
            Some("tags") => tag(rev.strip_prefix("refs/tags/").unwrap_or(rev))?,
            Some("heads") => branch(rev.strip_prefix("refs/heads/").unwrap_or(rev))?,
            _ => match tag(rev)? {
                Some(t) => Some(t),
                None => branch(rev)?,
            },
        };
    }
    let found = match target {
        Some(o) => {
            let o = r.peel(&o)?;
            (r.kind(&o)? == Some(Kind::Commit)).then_some(o)
        }
        None if valid_rev(rev) => archive::rev_parse_commit(r, rev, head)?,
        None => None,
    };
    Ok(found)
}

/// `Repository#commit(ref)` (`Gitlab::Git::Commit.find`): any revision git resolves to a
/// commit, or `None`.
pub(crate) fn find_commit(r: &Repo, rev: &str, head: Option<&str>) -> Result<Option<Oid>, Error> {
    if !valid_rev(rev) {
        return Ok(None);
    }
    Ok(archive::rev_parse_commit(r, rev, head)?)
}

/// `archive_prefix`: the file's name without the extension, and the archive's top directory.
fn prefix(project: &Project, rev: &str, sha: &str, path: Option<&str>) -> String {
    let rev = rev.strip_prefix("refs/heads/").or_else(|| rev.strip_prefix("refs/tags/")).unwrap_or(rev);
    let mut s = format!("{}-{}-{sha}", project.path, rev.replace('/', "-"));
    if let Some(p) = path {
        s.push('-');
        s.push_str(&p.replace('/', "-"));
    }
    s
}

/// `RepositoryArchiveCleanUpService`, run hourly on the hour, deletes archives older than
/// 120 minutes.
fn expired(created_ms: i64, now_ms: i64) -> bool {
    let hour = 3_600_000;
    let first_run = (created_ms + 120 * 60_000) / hour * hour + hour;
    now_ms >= first_run
}

fn hotlinking(req: &Req) -> bool {
    let h = |n: &str| req.headers.get(n).map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
    if h("Sec-Fetch-Mode").is_some_and(|m| matches!(m.as_str(), "cors" | "no-cors" | "websocket")) {
        return true;
    }
    let Some(accept) = h("Accept").filter(|a| !a.trim().is_empty()) else { return false };
    let Some(list) = accept_list(&accept) else { return true };
    let Some(first) = list.first() else { return false };
    const IMAGE: &[&str] = &["image/jpeg", "image/apng", "image/png", "image/webp", "image/svg+xml", "image/*"];
    const INVALID: &[&str] = &[
        "image/jpeg", "image/apng", "image/png", "image/webp", "image/svg+xml", "image/*",
        "video/webm", "video/ogg", "video/*", "application/ogg", "audio/webm", "audio/ogg", "audio/wav", "audio/*", "text/css",
    ];
    if IMAGE.contains(&first.as_str()) && list.iter().any(|t| t == "application/x-ms-application") {
        return false;
    }
    INVALID.contains(&first.as_str())
}

/// Rails' registered types (`Mime::SET`) by their name and synonyms, in registration order.
const MIME_SET: &[(&str, &[&str])] = &[
    ("text/html", &["application/xhtml+xml"]),
    ("text/plain", &[]),
    ("text/javascript", &["application/javascript", "application/x-javascript"]),
    ("text/css", &[]),
    ("text/calendar", &[]),
    ("text/csv", &[]),
    ("text/vcard", &[]),
    ("text/vtt", &["vtt"]),
    ("image/png", &[]),
    ("image/jpeg", &[]),
    ("image/gif", &[]),
    ("image/bmp", &[]),
    ("image/tiff", &[]),
    ("image/svg+xml", &[]),
    ("image/webp", &[]),
    ("video/mpeg", &[]),
    ("audio/mpeg", &[]),
    ("audio/ogg", &[]),
    ("audio/aac", &["audio/mp4"]),
    ("video/webm", &[]),
    ("video/mp4", &[]),
    ("font/otf", &[]),
    ("font/ttf", &[]),
    ("font/woff", &[]),
    ("font/woff2", &[]),
    ("application/xml", &["text/xml", "application/x-xml"]),
    ("application/rss+xml", &[]),
    ("application/atom+xml", &[]),
    ("application/x-yaml", &["text/yaml"]),
    ("multipart/form-data", &[]),
    ("application/x-www-form-urlencoded", &[]),
    ("application/pdf", &[]),
    ("application/zip", &[]),
    ("application/gzip", &["application/x-gzip"]),
    ("video/ogg", &[]),
    ("application/json", &["application/vnd.git-lfs+json", "application/vnd.docker.distribution.events.v1+json"]),
    ("image/x-icon", &[]),
];

/// `Mime::Type.lookup`: a registered type by name or synonym, else the string itself when it
/// is a valid media type (`None` when it isn't: `InvalidMimeType`).
fn lookup(s: &str) -> Option<String> {
    for (name, syn) in MIME_SET {
        if *name == s || syn.contains(&s) {
            return Some(name.to_string());
        }
    }
    let bare = s.split(';').next().unwrap_or("").trim_end();
    for (name, syn) in MIME_SET {
        if *name == bare || syn.contains(&bare) {
            return Some(name.to_string());
        }
    }
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        let name = r#"[a-zA-Z0-9][a-zA-Z0-9!#$&\-^_.+]{0,126}"#;
        let value = format!(r#"(?:{name}|"[^"\r\\]*")"#);
        let param = format!(r#"\s*;\s*{name}(?:={value})?"#);
        regex::Regex::new(&format!(r#"\A(?:\*/\*|{name}/(?:\*|{name})(?:{param})*\s*)\z"#)).unwrap()
    });
    RE.is_match(s).then(|| s.to_string())
}

/// `Mime::Type.parse`: the accepted types, best first; `None` for an invalid one.
fn accept_list(header: &str) -> Option<Vec<String>> {
    let star = |t: &str| -> Option<Vec<String>> {
        let group = ["text/", "application/"].into_iter().find(|g| t.starts_with(&format!("{g}*")))?;
        Some(MIME_SET.iter().filter(|(n, syn)| n.contains(group) || syn.iter().any(|s| s.contains(group))).map(|(n, _)| n.to_string()).collect())
    };
    static SEP: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r#";\s*q="?"#).unwrap());
    if !header.contains(',') {
        let t = match SEP.find(header) {
            Some(m) => header[..m.start()].trim(),
            None => header,
        };
        if t.trim().is_empty() {
            return Some(vec![]);
        }
        return match star(t) {
            Some(v) => Some(v),
            None => lookup(t).map(|t| vec![t]),
        };
    }
    static ITEM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r#"[^,\s"](?:[^,"]|"[^"]*")*"#).unwrap());
    let mut items: Vec<(usize, String, i64)> = vec![];
    for m in ITEM.find_iter(header) {
        let item = m.as_str();
        let (params, q) = match SEP.find(item) {
            Some(s) => (item[..s.start()].trim(), Some(&item[s.end()..])),
            None => (item.trim(), None),
        };
        if params.is_empty() {
            continue;
        }
        let names = star(params).unwrap_or_else(|| vec![params.to_string()]);
        for n in names {
            let q = match q {
                Some(q) => (ruby_to_f(q) * 100.0) as i64,
                None if n == "*/*" => 0,
                None => 100,
            };
            items.push((items.len(), n, q));
        }
    }
    items.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
    let mut out: Vec<String> = vec![];
    for (_, n, _) in items {
        let t = lookup(&n)?;
        if !out.contains(&t) {
            out.push(t);
        }
    }
    Some(out)
}

/// Ruby's `String#to_f`: the leading number, else 0.
fn ruby_to_f(s: &str) -> f64 {
    let end = s.char_indices().find(|&(i, c)| !(c.is_ascii_digit() || c == '.' || (i == 0 && (c == '-' || c == '+')))).map(|(i, _)| i).unwrap_or(s.len());
    s[..end].parse().unwrap_or(0.0)
}

fn response(status: u16, ctype: &str, disposition: Option<String>, body: Vec<u8>) -> Response {
    let mut b = Response::builder().status(status).header("Content-Type", ctype);
    if let Some(d) = disposition {
        // Workhorse sends the name's UTF-8 bytes as they are.
        b = b.header("Content-Disposition", axum::http::HeaderValue::from_bytes(d.as_bytes()).unwrap_or(axum::http::HeaderValue::from_static("attachment")));
    }
    b.body(axum::body::Body::from(body)).unwrap()
}

async fn serve(req: Req, suffix: Option<String>) -> Response {
    match run(&req, suffix) {
        Ok(r) => r,
        Err(e) => e.into_response(),
    }
}

fn run(req: &Req, suffix: Option<String>) -> Result<Response, ApiError> {
    let app = req.app.clone();
    let head = req.method == Method::HEAD;
    // The format the request names: the path suffix, else Grape's `format` (only `json` or
    // `txt` get this far), else tar.gz.
    let format_name = suffix.or_else(|| req.params.str("format")).unwrap_or_else(|| "tar.gz".into()).to_lowercase();
    let format = Format::from_suffix(&format_name).unwrap_or(Format::TarGz);
    let ctype = if format == Format::Zip { "application/zip" } else { "application/octet-stream" };
    app.db.tx(|c| {
        let (p, perms) = find::project(c, req, req.path_param("id"))?;
        if !perms.read_code(&p) {
            return Err(Error::forbidden().into());
        }
        let ref_type = req.params.one_of("ref_type", &["heads", "tags"])?;
        req.params.bool_or("include_lfs_blobs", true)?;
        let exclude = req.params.list("exclude_paths").unwrap_or_default();
        if hotlinking(req) {
            return Err(ApiError { status: 406, body: serde_json::json!({"message": "406 Not Acceptable"}), headers: vec![] });
        }
        let not_found = |ct: &str| -> Result<Response, ApiError> {
            let mut r = crate::ctx::json_response(axum::http::StatusCode::NOT_FOUND, &serde_json::json!({"message": "404 File Not Found"}));
            if head {
                r.headers_mut().insert("Content-Type", ct.parse().unwrap());
            }
            Ok(r)
        };
        let rev = match req.params.str("sha").or_else(|| p.default_branch.clone()) {
            Some(r) => r,
            None => return not_found(ctype),
        };
        let r = repo::repo(c, &p);
        let head_branch = p.default_branch.clone();
        let Some(commit) = commit_for(&r, &rev, ref_type.as_deref(), head_branch.as_deref())? else { return not_found(ctype) };
        let path = req.params.str("path");
        let name = prefix(&p, &rev, &commit.hex(), path.as_deref());
        if head {
            let disposition = crate::files::content_disposition("attachment", &format!("{name}.{format_name}"));
            return Ok(response(200, ctype, Some(disposition), vec![]));
        }
        let file = format!("{name}.{}", format.extension());
        let disposition = Some(format!("attachment; filename=\"{file}\""));
        let key = format!("{}/{file}", commit.hex());
        let now = req.app.db.now();
        let cached: Option<(String, i64)> = c
            .query_row("SELECT exclude, created_at FROM archive_cache WHERE project_id = ?1 AND name = ?2", params![p.id, key], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()
            .map_err(Error::from)?;
        let (exclude, fresh) = match cached {
            Some((ex, at)) if !expired(at, now) => (serde_json::from_str::<Vec<String>>(&ex).unwrap_or_default(), false),
            _ => (exclude, true),
        };
        let built = archive::build(
            &r,
            &archive::Request { commit, prefix: &name, path: path.as_deref(), exclude: &exclude, head: head_branch.as_deref() },
            format,
        )?;
        let Some(bytes) = built else {
            // Gitaly fails after Workhorse has sent the headers; nothing is cached.
            return Ok(response(200, ctype, disposition, vec![]));
        };
        if fresh {
            c.execute(
                "INSERT INTO archive_cache (project_id, name, exclude, created_at) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (project_id, name) DO UPDATE SET exclude = excluded.exclude, created_at = excluded.created_at",
                params![p.id, key, serde_json::to_string(&exclude).unwrap_or_default(), now],
            )
            .map_err(Error::from)?;
        }
        Ok(response(200, ctype, disposition, bytes))
    })
}

//! `GET` and `POST /projects/:id/repository/changelog` (`lib/api/repositories.rb`).

use crate::ctx::{ApiError, ApiResult, Req, Resp};
use axum::Router;
use axum::routing::get;
use chrono::{DateTime, FixedOffset};
use labrat_core::changelog::{self, Failure, Release};
use labrat_core::repo::{self, FileAction, NewCommit};
use labrat_core::{App, Error};
use serde_json::json;
use std::sync::Arc;

pub fn routes() -> Router<Arc<App>> {
    Router::new().route("/projects/{id}/repository/changelog", get(show).post(commit))
}

/// `release_params`: Grape's checks of `version` (present, not blank, a semantic version
/// somewhere in it) and `date`.
fn validate(req: &Req) -> Result<(String, DateTime<FixedOffset>), ApiError> {
    let version = req.params.str("version");
    let mut errors = vec![];
    match &version {
        None => errors.push("version is missing"),
        Some(v) if !changelog::semver_unbounded().is_match(v) => errors.push("version is invalid"),
        _ => {}
    }
    if version.as_deref().is_none_or(|v| v.trim().is_empty()) {
        errors.push("version is empty");
    }
    let date = match req.params.str("date") {
        Some(d) => match changelog::parse_datetime(&d) {
            Some(d) => Some(d),
            None => {
                errors.push("date is invalid");
                None
            }
        },
        None => None,
    };
    if !errors.is_empty() {
        return Err(Error::Param(errors.join(", ")).into());
    }
    let now = DateTime::from_timestamp_millis(req.app.db.now()).unwrap_or_default().fixed_offset();
    Ok((version.unwrap(), date.unwrap_or(now)))
}

fn failure(f: Failure) -> ApiError {
    match f {
        Failure::Changelog(m) => Error::message(422, format!("Failed to generate the changelog: {m}")).into(),
        Failure::Other(e) => e.into(),
    }
}

fn build(req: &Req, c: &rusqlite::Connection, p: &labrat_core::model::Project, version: &str, date: DateTime<FixedOffset>, to: &str) -> Result<Release, ApiError> {
    let from = req.params.str("from");
    let trailer = req.params.str("trailer").unwrap_or_else(|| changelog::DEFAULT_TRAILER.into());
    let config_file = req.params.str("config_file").unwrap_or_default();
    let config_file_ref = req.params.str("config_file_ref").unwrap_or_default();
    changelog::release(
        &req.app.config,
        c,
        p,
        req.user.as_ref(),
        &changelog::Request { version, from: from.as_deref(), to, date, trailer: &trailer, config_file: &config_file, config_file_ref: &config_file_ref },
    )
    .map_err(failure)
}

async fn show(req: Req) -> ApiResult {
    let app = req.app.clone();
    app.db.read(|c| {
        let (p, _) = crate::routes::repository::read_code_project(c, &req)?;
        let (version, date) = validate(&req)?;
        let to = req.params.str("to").unwrap_or_else(|| repo::default_branch(&p));
        let rel = build(&req, c, &p, &version, date, &to)?;
        // `Generator#add` on an empty changelog.
        Ok(Resp::ok(json!({"notes": changelog::insert("", &rel)})))
    })
}

async fn commit(req: Req) -> ApiResult {
    let app = req.app.clone();
    app.db.tx(|c| {
        let user = req.user()?.clone();
        let (p, _) = crate::routes::repository::read_code_project(c, &req)?;
        let (version, date) = validate(&req)?;
        let branch = req.params.str("branch").unwrap_or_else(|| repo::default_branch(&p));
        if !repo::can_push_to_branch(c, &user, &p, &branch)? {
            return Err(Error::Forbidden(Some("You are not allowed to commit a changelog on this branch".into())).into());
        }
        let to = req.params.str("to").unwrap_or_else(|| branch.clone());
        let rel = build(&req, c, &p, &version, date, &to)?;
        let file = req.params.str("file").unwrap_or_else(|| changelog::DEFAULT_FILE.into());
        let message = req.params.str("message").unwrap_or_else(|| format!("Add changelog for version {version}"));
        // `Gitlab::Changelog::Committer`: the file as of the last commit that touched it.
        let r = repo::repo(c, &p);
        let head = r.branch(&branch)?;
        let last = match head {
            Some(h) => repo::last_commit_for_path(&r, &h, &file)?,
            None => None,
        };
        let content = match last {
            Some(cm) => match r.entry_at(&r.commit(&cm)?.tree, &file)? {
                Some(e) if !e.is_tree() => Some(String::from_utf8_lossy(&r.blob(&e.oid)?).into_owned()),
                _ => None,
            },
            None => None,
        };
        if content.as_deref().is_some_and(|t| changelog::has_release(t, &rel.version)) {
            return Ok(Resp::ok(json!(200)));
        }
        let new = changelog::insert(content.as_deref().unwrap_or(""), &rel).into_bytes();
        let action = if content.is_some() {
            FileAction::Update { path: file.clone(), content: new, exec: None }
        } else {
            FileAction::Create { path: file.clone(), content: new, exec: None }
        };
        let old = head.unwrap_or(labrat_git::Oid::ZERO);
        let oid = repo::create_commit(
            c,
            &p,
            &user,
            NewCommit { branch: &branch, start_branch: Some(&branch), start_sha: None, message: &message, actions: &[action], author_name: None, author_email: None, force: false },
        )
        .map_err(|e| match e {
            Error::Api(_, serde_json::Value::String(m)) => failure(Failure::Changelog(m)),
            other => other.into(),
        })?;
        let update = labrat_git::protocol::RefUpdate { old, new: oid, name: format!("refs/heads/{branch}") };
        labrat_core::services::push::post_receive(c, &req.app.config, &p, &user, &[update])?;
        Ok(Resp::ok(json!(200)))
    })
}

//! The project endpoints of `lib/api/projects.rb` beyond create, show, update and list:
//! stars and starrers, sharing with groups, groups, share and transfer locations, forks,
//! languages, storage, pages access, statistics (`project_statistics.rb`), the avatar
//! (`project_avatar.rb`) and the repository snapshot (`project_snapshots.rb`).

use crate::ctx::{ApiError, ApiResult, Req, Resp};
use crate::find;
use crate::pagination::paginate;
use crate::routes::projects::{View, project_value};
use axum::Router;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use labrat_core::model::{Namespace, Project, User, access};
use labrat_core::perms::{GroupPerms, ProjectPerms};
use labrat_core::services::project_social as social;
use labrat_core::{App, Error, repo, time};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::sync::Arc;

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/projects/{id}/star", post(star))
        .route("/projects/{id}/unstar", post(unstar))
        .route("/projects/{id}/starrers", get(starrers))
        .route("/projects/{id}/share", post(share))
        .route("/projects/{id}/share/{group_id}", delete(unshare))
        .route("/projects/{id}/groups", get(groups))
        .route("/projects/{id}/share_locations", get(share_locations))
        .route("/projects/{id}/invited_groups", get(invited_groups))
        .route("/projects/{id}/transfer_locations", get(transfer_locations))
        .route("/projects/{id}/forks", get(forks))
        .route("/projects/{id}/languages", get(languages))
        .route("/projects/{id}/storage", get(storage))
        .route("/projects/{id}/pages_access", get(pages_access))
        .route("/projects/{id}/statistics", get(statistics))
        .route("/projects/{id}/avatar", get(avatar))
        .route("/projects/{id}/snapshot", get(snapshot))
        .route("/users/{user_id}/starred_projects", get(starred_projects))
        .route("/users/{user_id}/contributed_projects", get(contributed_projects))
}

fn project(c: &Connection, req: &Req) -> Result<(Project, ProjectPerms), ApiError> {
    find::project(c, req, req.path_param("id"))
}

/// `Entities::BasicGroupDetails`.
fn group_basic(g: &Namespace, config: &labrat_core::Config) -> Value {
    json!({
        "id": g.id,
        "web_url": config.url(&format!("/groups/{}", g.full_path)),
        "name": g.name,
        "avatar_url": null,
        "full_name": g.full_name,
        "full_path": g.full_path,
    })
}

fn matches_search(g: &Namespace, search: &Option<String>) -> bool {
    match search {
        Some(s) if !s.is_empty() => {
            let s = s.to_lowercase();
            g.name.to_lowercase().contains(&s) || g.path.to_lowercase().contains(&s) || g.full_path.to_lowercase().contains(&s)
        }
        _ => true,
    }
}

fn all_groups(c: &Connection) -> Result<Vec<Namespace>, Error> {
    let mut st = c.prepare("SELECT id FROM namespaces WHERE type = 'Group' ORDER BY id")?;
    let ids: Vec<i64> = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    Ok(ids.into_iter().filter_map(|id| Namespace::find(c, id).ok().flatten()).collect())
}

// Stars

async fn set_star(req: Req, star: bool) -> ApiResult {
    let app = req.app.clone();
    app.db.tx(|c| {
        let user = req.user()?.clone();
        let (p, perms) = project(c, &req)?;
        if !social::set_star(c, &user, &p, star)? {
            return Ok(Resp { status: axum::http::StatusCode::NOT_MODIFIED, body: None, headers: vec![] });
        }
        // `Entities::Project` without `user_can_admin_project`.
        Ok(Resp::created(project_value(c, &req, &p, &perms, View::List)?))
    })
}

async fn star(req: Req) -> ApiResult {
    set_star(req, true).await
}

async fn unstar(req: Req) -> ApiResult {
    set_star(req, false).await
}

/// `GET /projects/:id/starrers` (`Entities::UserStarsProject`).
async fn starrers(req: Req) -> ApiResult {
    let app = req.app.clone();
    app.db.read(|c| {
        let (p, _) = project(c, &req)?;
        let search = req.params.str("search").map(|s| s.to_lowercase());
        let mut st = c.prepare("SELECT s.user_id, s.created_at FROM users_star_projects s JOIN users u ON u.id = s.user_id WHERE s.project_id = ?1 AND u.state = 'active' ORDER BY s.created_at, s.user_id")?;
        let rows: Vec<(i64, i64)> = st.query_map([p.id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>().map_err(Error::from)?;
        let mut items = vec![];
        for (uid, at) in rows {
            let Some(u) = User::find(c, uid)? else { continue };
            if let Some(s) = &search
                && !(u.username.to_lowercase().contains(s) || u.name.to_lowercase().contains(s))
            {
                continue;
            }
            items.push((u, at));
        }
        let ctx = crate::entities::user::Ctx { base_url: &req.app.config.external_url, ee: req.app.config.is_ee(), current_user: req.user.as_ref() };
        paginate(&req, items, &[], |(u, at)| Ok(json!({"starred_since": time::iso(*at), "user": crate::entities::user::basic_value(u, &ctx)})))
    })
}

// Sharing

const ACCESS_VALUES: &[i64] = &[10, 15, 20, 30, 40, 50];

async fn share(req: Req) -> ApiResult {
    let mut errors = vec![];
    let group_id = req.params.int("group_id");
    let access_ = req.params.int("group_access");
    if req.params.str("group_id").is_none() {
        errors.push("group_id is missing".to_string());
    } else if group_id.is_err() {
        errors.push("group_id is invalid".to_string());
    }
    match (req.params.str("group_access"), &access_) {
        (None, _) => {
            errors.push("group_access is missing".into());
            errors.push("group_access does not have a valid value".into());
        }
        (Some(_), Ok(Some(a))) if ACCESS_VALUES.contains(a) => {}
        (Some(_), Err(_)) => errors.push("group_access is invalid".into()),
        _ => errors.push("group_access does not have a valid value".into()),
    }
    let expires_at = req.params.str("expires_at");
    if let Some(d) = &expires_at
        && time::parse_date(d).is_none()
    {
        errors.push("expires_at is invalid".into());
    }
    if !errors.is_empty() {
        return Err(Error::Param(errors.join(", ")).into());
    }
    let app = req.app.clone();
    app.db.tx(|c| {
        let user = req.user()?.clone();
        let (p, perms) = project(c, &req)?;
        if !perms.admin_project() {
            return Err(Error::forbidden().into());
        }
        let ns = Namespace::find(c, p.namespace_id)?.ok_or(Error::not_found("Namespace"))?;
        let locked = Namespace::self_and_ancestor_ids(c, ns.id)?.iter().filter_map(|id| Namespace::find(c, *id).ok().flatten()).any(|n| n.is_group() && n.setting_bool("share_with_group_lock", false));
        if locked {
            return Err(Error::message(400, "The project sharing with group is disabled").into());
        }
        let group = Namespace::find(c, group_id.unwrap().unwrap_or(0))?.filter(Namespace::is_group);
        let Some(group) = group.filter(|g| GroupPerms::load(c, Some(&user), g).map(|gp| gp.read_group()).unwrap_or(false)) else {
            return Err(Error::message(404, "Not Found").into());
        };
        let expires = expires_at.as_deref().and_then(time::parse_date).map(|d| d.to_string());
        let link = social::share(c, &p, &group, access_.unwrap().unwrap(), expires.as_deref())?;
        let mut v = json!({"id": link.id, "project_id": link.project_id, "group_id": link.group_id, "group_access": link.group_access, "expires_at": link.expires_at});
        if req.app.config.is_ee() {
            v["member_role_id"] = Value::Null;
        }
        Ok(Resp::created(v))
    })
}

async fn unshare(req: Req) -> ApiResult {
    let gid: i64 = req.path_param("group_id").parse().map_err(|_| Error::Param("group_id is invalid".into()))?;
    let app = req.app.clone();
    app.db.tx(|c| {
        req.user()?;
        let (p, perms) = project(c, &req)?;
        if !perms.admin_project() {
            return Err(Error::forbidden().into());
        }
        if !social::unshare(c, &p, gid)? {
            return Err(Error::not_found("Group Link").into());
        }
        Ok(Resp { status: axum::http::StatusCode::NO_CONTENT, body: None, headers: vec![] })
    })
}

/// `GET /projects/:id/groups` (`Projects::GroupsFinder`): the project's ancestor groups and,
/// with `with_shared`, the groups it is shared with; newest first.
async fn groups(req: Req) -> ApiResult {
    let app = req.app.clone();
    app.db.read(|c| {
        let (p, _) = project(c, &req)?;
        let with_shared = req.params.bool_or("with_shared", false)?;
        let visible_only = req.params.bool_or("shared_visible_only", false)?;
        let min = match req.params.int("shared_min_access_level")? {
            Some(v) if !ACCESS_VALUES.contains(&v) => return Err(Error::Param("shared_min_access_level does not have a valid value".into()).into()),
            v => v,
        };
        let search = req.params.str("search");
        let skip: Vec<i64> = req.params.list("skip_groups").unwrap_or_default().iter().filter_map(|s| s.parse().ok()).collect();
        let mut ids: Vec<i64> = Namespace::self_and_ancestor_ids(c, p.namespace_id)?.into_iter().filter(|id| Namespace::find(c, *id).ok().flatten().is_some_and(|n| n.is_group())).collect();
        if with_shared {
            for l in social::group_links(c, p.id)? {
                if min.is_some_and(|m| l.group_access < m) {
                    continue;
                }
                ids.push(l.group_id);
            }
        }
        ids.sort_unstable_by(|a, b| b.cmp(a));
        ids.dedup();
        let mut out = vec![];
        for id in ids {
            let Some(g) = Namespace::find(c, id)? else { continue };
            if skip.contains(&id) || !matches_search(&g, &search) {
                continue;
            }
            let readable = GroupPerms::load(c, req.user.as_ref(), &g)?.read_group();
            if !readable && (visible_only || !with_shared || Namespace::self_and_ancestor_ids(c, p.namespace_id)?.contains(&id)) {
                continue;
            }
            out.push(g);
        }
        paginate(&req, out, &[("shared_visible_only", "false"), ("with_shared", "false")], |g| Ok(group_basic(g, &req.app.config)))
    })
}

/// `GET /projects/:id/share_locations` (`Groups::AcceptingProjectSharesFinder`).
async fn share_locations(req: Req) -> ApiResult {
    let app = req.app.clone();
    app.db.read(|c| {
        let (p, perms) = project(c, &req)?;
        let search = req.params.str("search");
        let mut out = vec![];
        if perms.admin_project() {
            let ns = Namespace::find(c, p.namespace_id)?.ok_or(Error::not_found("Namespace"))?;
            let mut related = Namespace::self_and_ancestor_ids(c, ns.id)?;
            related.extend(social::group_links(c, p.id)?.iter().map(|l| l.group_id));
            for g in all_groups(c)? {
                let ok = perms.admin || match &req.user {
                    Some(u) => labrat_core::perms::group_access(c, u.id, g.id)? >= access::GUEST,
                    None => false,
                };
                if ok && !related.contains(&g.id) && matches_search(&g, &search) {
                    out.push(g);
                }
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        paginate(&req, out, &[], |g| Ok(group_basic(g, &req.app.config)))
    })
}

/// `GET /projects/:id/invited_groups`: the groups the project is shared with.
async fn invited_groups(req: Req) -> ApiResult {
    let app = req.app.clone();
    app.db.read(|c| {
        let (p, _) = project(c, &req)?;
        let relations = req.params.list("relation").unwrap_or_default();
        if relations.iter().any(|r| r != "direct" && r != "inherited") {
            return Err(Error::Param("relation does not have a valid value".into()).into());
        }
        let search = req.params.str("search");
        let min = req.params.int("min_access_level")?;
        let custom = req.params.bool_or("with_custom_attributes", false)?;
        let mut out = vec![];
        let direct = relations.is_empty() || relations.iter().any(|r| r == "direct");
        if direct {
            let mut links = social::group_links(c, p.id)?;
            links.sort_by(|a, b| b.group_id.cmp(&a.group_id));
            for l in links {
                let Some(g) = Namespace::find(c, l.group_id)? else { continue };
                if !matches_search(&g, &search) || !GroupPerms::load(c, req.user.as_ref(), &g)?.read_group() {
                    continue;
                }
                if let Some(m) = min {
                    let level = match &req.user {
                        Some(u) => labrat_core::perms::group_access(c, u.id, g.id)?,
                        None => 0,
                    };
                    if level < m {
                        continue;
                    }
                }
                out.push(g);
            }
        }
        let admin = req.user.as_ref().is_some_and(|u| u.admin);
        paginate(&req, out, &[("with_custom_attributes", "false")], |g| {
            let _ = (custom, admin);
            Ok(group_basic(g, &req.app.config))
        })
    })
}

/// `GET /projects/:id/transfer_locations` (`Groups::UserGroupsFinder` for `transfer_projects`).
async fn transfer_locations(req: Req) -> ApiResult {
    let app = req.app.clone();
    app.db.read(|c| {
        let (p, perms) = project(c, &req)?;
        if !perms.owner() && !perms.admin {
            return Err(Error::forbidden().into());
        }
        let user = req.user()?.clone();
        let search = req.params.str("search");
        let mut out = vec![];
        for g in all_groups(c)? {
            if g.id == p.namespace_id || !matches_search(&g, &search) {
                continue;
            }
            if labrat_core::perms::group_access(c, user.id, g.id)? >= access::DEVELOPER {
                out.push(g);
            }
        }
        // Exact matches first.
        if let Some(s) = &search {
            out.sort_by_key(|g| !(g.name.eq_ignore_ascii_case(s) || g.path.eq_ignore_ascii_case(s)));
        }
        paginate(&req, out, &[], |g| Ok(group_basic(g, &req.app.config)))
    })
}

/// `GET /projects/:id/forks`: labrat has no forks.
async fn forks(req: Req) -> ApiResult {
    let app = req.app.clone();
    app.db.read(|c| {
        project(c, &req)?;
        req.params.bool_or("simple", false)?;
        let d: Vec<(&str, &str)> = crate::routes::projects::list_defaults(req.app.config.is_ee()).into_iter().filter(|(k, _)| *k != "statistics").collect();
        paginate::<Value>(&req, vec![], &d, |v| Ok(v.clone()))
    })
}

async fn languages(req: Req) -> ApiResult {
    let app = req.app.clone();
    app.db.read(|c| {
        let (p, perms) = project(c, &req)?;
        if !perms.read_code(&p) {
            return Err(Error::forbidden().into());
        }
        let r = repo::repo(c, &p);
        let mut m = serde_json::Map::new();
        if let Some(head) = p.default_branch.as_deref().and_then(|b| r.branch(b).ok().flatten()) {
            for (name, share) in labrat_core::languages::detect(&r, &head)? {
                m.insert(name, json!(share));
            }
        }
        Ok(Resp::ok(Value::Object(m)))
    })
}

async fn storage(req: Req) -> ApiResult {
    let app = req.app.clone();
    app.db.read(|c| {
        let (p, perms) = project(c, &req)?;
        if !perms.admin {
            return Err(Error::forbidden().into());
        }
        Ok(Resp::ok(json!({"disk_path": disk_path(p.id), "project_id": p.id, "repository_storage": "default", "created_at": time::iso(p.created_at)})))
    })
}

/// Hashed storage: `@hashed/ab/cd/abcd...` from the SHA-256 of the project id.
fn disk_path(id: i64) -> String {
    use sha2::Digest;
    let h = hex::encode(sha2::Sha256::digest(id.to_string().as_bytes()));
    format!("@hashed/{}/{}/{h}", &h[..2], &h[2..4])
}

async fn pages_access(req: Req) -> ApiResult {
    let app = req.app.clone();
    app.db.read(|c| {
        project(c, &req)?;
        Ok(Resp::ok(json!(200)))
    })
}

async fn statistics(req: Req) -> ApiResult {
    let app = req.app.clone();
    app.db.read(|c| {
        req.user()?;
        let (p, perms) = project(c, &req)?;
        if !perms.reporter() && !perms.admin {
            return Err(Error::forbidden().into());
        }
        let days = social::daily_fetches(c, p.id)?;
        let total: i64 = days.iter().map(|(_, n)| n).sum();
        let days: Vec<Value> = days.into_iter().map(|(d, n)| json!({"count": n, "date": d})).collect();
        Ok(Resp::ok(json!({"fetches": {"total": total, "days": days}})))
    })
}

/// `GET /projects/:id/avatar`.
async fn avatar(req: Req) -> Response {
    let app = req.app.clone();
    let found = app.db.read(|c| {
        let (p, _) = project(c, &req)?;
        social::avatar(c, p.id)?.ok_or_else(|| ApiError::from(Error::not_found("Avatar")))
    });
    match found {
        Ok((name, data)) => Response::builder()
            .status(200)
            .header("Content-Type", "application/octet-stream")
            .header("Content-Disposition", crate::files::content_disposition("attachment", &name))
            .header("Cache-Control", "max-age=0, private, must-revalidate")
            .header("X-Content-Type-Options", "nosniff")
            .body(axum::body::Body::from(data))
            .unwrap(),
        Err(e) => e.into_response(),
    }
}

/// `GET /projects/:id/snapshot` (`Gitlab::Workhorse.send_git_snapshot`): Gitaly's tarball of
/// the bare repository as small pushes leave it (`HEAD`, loose refs, loose objects).
async fn snapshot(req: Req) -> Response {
    let app = req.app.clone();
    let built = app.db.read(|c| {
        req.user()?;
        let (p, perms) = project(c, &req)?;
        if !perms.admin {
            return Err(ApiError::from(Error::forbidden()));
        }
        let r = repo::repo(c, &p);
        // labrat has no wikis: the wiki's repository is empty.
        if req.params.bool_or("wiki", false)? {
            return Ok(labrat_git::archive::empty_snapshot(req.app.db.now() / 1000, if req.app.config.is_ee() { 0o777 } else { 0o2777 }));
        }
        // The reference instances' repository directories: setgid on CE, not on EE.
        let dir_mode = if req.app.config.is_ee() { 0o777 } else { 0o2777 };
        Ok(labrat_git::archive::snapshot(&r, p.default_branch.as_deref(), req.app.db.now() / 1000, dir_mode)?)
    });
    match built {
        Ok(tar) => Response::builder()
            .status(200)
            .header("Content-Type", "application/x-tar")
            .header("Content-Disposition", "attachment; filename=\"snapshot.tar\"")
            .body(axum::body::Body::from(tar))
            .unwrap(),
        Err(e) => e.into_response(),
    }
}

// Users' project lists

async fn starred_projects(req: Req) -> ApiResult {
    let uid = req.path_param("user_id").to_string();
    let app = req.app.clone();
    let ids = app.db.read(|c| {
        let u = find::user_by_ref(c, &uid)?.ok_or(Error::not_found("User"))?;
        let mut st = c.prepare("SELECT project_id FROM users_star_projects WHERE user_id = ?1")?;
        let ids: Vec<i64> = st.query_map(params![u.id], |r| r.get(0))?.collect::<rusqlite::Result<_>>().map_err(Error::from)?;
        Ok::<_, ApiError>(ids)
    })?;
    let d: Vec<(&str, &str)> = crate::routes::projects::list_defaults(req.app.config.is_ee()).into_iter().filter(|(k, _)| *k != "with_custom_attributes").collect();
    crate::routes::projects::list_projects_only(req, ids, &d).await
}

async fn contributed_projects(req: Req) -> ApiResult {
    let uid = req.path_param("user_id").to_string();
    let app = req.app.clone();
    let ids = app.db.read(|c| {
        let u = find::user_by_ref(c, &uid)?.ok_or(Error::not_found("User"))?;
        // Projects the user pushed to, or opened or merged merge requests in (events).
        let mut st = c.prepare("SELECT DISTINCT project_id FROM events WHERE author_id = ?1 AND project_id IS NOT NULL AND action IN ('pushed', 'created', 'merged') ")?;
        let ids: Vec<i64> = st.query_map(params![u.id], |r| r.get(0))?.collect::<rusqlite::Result<_>>().map_err(Error::from)?;
        Ok::<_, ApiError>(ids)
    })?;
    crate::routes::projects::list_projects_only(req, ids, &[("order_by", "created_at"), ("simple", "false"), ("sort", "desc")]).await
}

/// Inserts `k` right after `after` (or at the end).
fn insert_after(m: &mut serde_json::Map<String, Value>, after: &str, k: &str, v: Value) {
    match m.keys().position(|key| key == after) {
        Some(i) => {
            m.shift_insert(i + 1, k.to_string(), v);
        }
        None => {
            m.insert(k.to_string(), v);
        }
    }
}

/// `Entities::Project` for a show with options: statistics, license, custom attributes.
pub fn show_extras(c: &Connection, req: &Req, p: &Project, perms: &ProjectPerms, v: &mut Value) -> Result<(), ApiError> {
    let Some(m) = v.as_object_mut() else { return Ok(()) };
    if req.params.bool_or("license", false)? && perms.read_code(p) {
        let (url, lic) = labrat_core::languages::license(&repo::repo(c, p), p, &req.app.config)?;
        insert_after(m, "forks_count", "license_url", url);
        insert_after(m, "license_url", "license", lic);
    }
    if req.params.bool_or("with_custom_attributes", false)? && perms.admin {
        insert_after(m, "namespace", "custom_attributes", json!([]));
        if let Some(Value::Object(owner)) = m.get_mut("owner") {
            let i = owner.keys().position(|k| k == "web_url").unwrap_or(owner.len());
            owner.shift_insert(i, "custom_attributes".into(), json!([]));
        }
    }
    if req.params.bool_or("statistics", false)? && (perms.reporter() || perms.admin) {
        insert_after(m, "issue_branch_template", "statistics", labrat_core::languages::statistics(c, p)?);
    }
    Ok(())
}

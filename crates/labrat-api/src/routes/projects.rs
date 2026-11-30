//! `lib/api/projects.rb`.

use crate::ctx::{ApiError, ApiResult, Req, Resp};
use crate::entities::project::{self as project_entity, ProjectCtx};
use crate::find;
use crate::pagination::paginate;
use axum::Router;
use axum::routing::{get, post};
use labrat_core::model::{Namespace, Project, User, access, feature, visibility};
use labrat_core::perms::ProjectPerms;
use labrat_core::services::projects::{self, FEATURES, ProjectAttrs};
use labrat_core::{App, Error, time};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::sync::Arc;

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/projects", get(list).post(create))
        .route("/projects/user/{user_id}", post(create_for_user))
        .route("/projects/{id}", get(show).put(update).delete(destroy))
        .route("/projects/{id}/archive", post(archive))
        .route("/projects/{id}/unarchive", post(unarchive))
        .route("/users/{user_id}/projects", get(user_projects))
}

/// How a project is being presented.
#[derive(Clone, Copy, PartialEq)]
pub enum View {
    /// In a list (`Entities::Project`).
    List,
    /// `GET /projects/:id` (`ProjectWithAccess`, with `user_can_admin_project`).
    Show,
    /// Create/update responses (`Entities::Project`, with `user_can_admin_project`).
    Single,
    /// Lists for a signed-in user (`present_projects`: `ProjectWithAccess`).
    ListWithAccess,
}

/// Renders a project the way list and detail endpoints do.
pub fn project_value(
    c: &Connection,
    req: &Req,
    p: &Project,
    perms: &ProjectPerms,
    view: View,
) -> Result<Value, ApiError> {
    let with_access = view == View::Show || view == View::ListWithAccess;
    let ns = Namespace::find(c, p.namespace_id)?.ok_or(Error::not_found("Namespace"))?;
    let owner = match ns.owner_id {
        Some(id) => User::find(c, id)?,
        None => None,
    };
    let ctx = ProjectCtx {
        config: &req.app.config,
        user: req.user.as_ref(),
        single: view != View::List && view != View::ListWithAccess,
    };
    if with_access && req.user.is_some() {
        Ok(project_entity::with_access(
            c,
            p,
            &ns,
            owner.as_ref(),
            perms,
            &ctx,
        )?)
    } else {
        Ok(Value::Object(project_entity::project(
            c,
            p,
            &ns,
            owner.as_ref(),
            perms,
            &ctx,
        )?))
    }
}

/// `BasicProjectSimple`-like shape used with `simple=true`.
fn simple_value(
    c: &Connection,
    req: &Req,
    p: &Project,
    perms: &ProjectPerms,
) -> Result<Value, ApiError> {
    let ns = Namespace::find(c, p.namespace_id)?.ok_or(Error::not_found("Namespace"))?;
    let ctx = ProjectCtx {
        config: &req.app.config,
        user: req.user.as_ref(),
        single: false,
    };
    Ok(Value::Object(project_entity::basic_details(
        c, p, &ns, perms, &ctx,
    )?))
}

pub const LIST_DEFAULTS: &[(&str, &str)] = &[
    ("imported", "false"),
    ("membership", "false"),
    ("order_by", "created_at"),
    ("owned", "false"),
    ("simple", "false"),
    ("sort", "desc"),
    ("starred", "false"),
    ("statistics", "false"),
    ("with_custom_attributes", "false"),
    ("with_issues_enabled", "false"),
    ("with_merge_requests_enabled", "false"),
];

/// The declared defaults of a project list; EE adds its own filters.
pub fn list_defaults(ee: bool) -> Vec<(&'static str, &'static str)> {
    let mut d = LIST_DEFAULTS.to_vec();
    if ee {
        d.extend([("include_hidden", "false"), ("repository_checksum_failed", "false"), ("wiki_checksum_failed", "false")]);
        d.sort();
    }
    d
}

/// The project list restricted to some projects (a user's starred or contributed ones), with
/// that endpoint's declared defaults.
pub async fn list_projects_only(req: Req, ids: Vec<i64>, defaults: &[(&str, &str)]) -> ApiResult {
    list_projects_in(req, None, Some(ids), defaults, true).await
}

/// A group's projects (`API::Groups#present_projects`: `Entities::Project`, for everyone).
pub async fn list_group_projects(req: Req, namespaces: Vec<i64>, extra_defaults: &[(&str, &str)]) -> ApiResult {
    list_projects_in(req, Some(namespaces), None, extra_defaults, false).await
}

/// Shared project listing with GitLab's filters. `namespaces` restricts to those namespaces.

pub async fn list_projects(
    req: Req,
    namespaces: Option<Vec<i64>>,
    extra_defaults: &[(&str, &str)],
) -> ApiResult {
    list_projects_in(req, namespaces, None, extra_defaults, true).await
}

async fn list_projects_in(
    req: Req,
    namespaces: Option<Vec<i64>>,
    only: Option<Vec<i64>>,
    extra_defaults: &[(&str, &str)],
    with_access: bool,
) -> ApiResult {
    let p = &req.params;
    let user = req.maybe_user()?.cloned();
    let admin = user.as_ref().is_some_and(|u| u.admin);
    // Grape's checks, in the order the params are declared.
    let mut order_by = p
        .one_of(
            "order_by",
            &["id", "name", "path", "created_at", "updated_at", "last_activity_at", "similarity", "star_count", "storage_size", "repository_size", "wiki_size", "packages_size"],
        )?
        .unwrap_or("created_at".into());
    let desc = p.one_of("sort", &["asc", "desc"])?.as_deref() != Some("asc");
    let archived = p.bool("archived")?;
    let vis_filter = match p.one_of("visibility", &["private", "internal", "public"])? {
        Some(v) => visibility::parse(&v),
        None => None,
    };
    let search = p.str("search").filter(|s| !s.is_empty());
    let search_namespaces = p.bool_or("search_namespaces", false)?;
    let owned = p.bool_or("owned", false)?;
    let starred = p.bool_or("starred", false)?;
    let imported = p.bool_or("imported", false)?;
    let membership = p.bool_or("membership", false)?;
    let with_issues = p.bool_or("with_issues_enabled", false)?;
    let with_mrs = p.bool_or("with_merge_requests_enabled", false)?;
    let language = p.str("with_programming_language");
    let min_access = match p.int("min_access_level")? {
        Some(v) if ![5, 10, 15, 20, 30, 40, 50].contains(&v) => return Err(Error::Param("min_access_level does not have a valid value".into()).into()),
        v => v,
    };
    let id_after = p.int("id_after")?;
    let id_before = p.int("id_before")?;
    let mut dates = std::collections::HashMap::new();
    for k in ["last_activity_after", "last_activity_before"] {
        if let Some(v) = p.str(k) {
            dates.insert(k, labrat_core::changelog::parse_datetime(&v).ok_or_else(|| Error::Param(format!("{k} is invalid")))?);
        }
    }
    let topic = p.list("topic").map(|t| t.iter().map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect::<Vec<_>>());
    for k in ["updated_before", "updated_after"] {
        if let Some(v) = p.str(k) {
            dates.insert(k, labrat_core::changelog::parse_datetime(&v).ok_or_else(|| Error::Param(format!("{k} is invalid")))?);
        }
    }
    let include_pending_delete = p.bool_or("include_pending_delete", false)?;
    let marked_on = p.str("marked_for_deletion_on");
    if let Some(d) = &marked_on
        && labrat_core::time::parse_date(d).is_none()
    {
        return Err(Error::Param("marked_for_deletion_on is invalid".into()).into());
    }
    let active = p.bool("active")?;
    let simple = p.bool_or("simple", false)?;
    let statistics = p.bool_or("statistics", false)?;
    let custom_attributes = p.bool_or("with_custom_attributes", false)?;
    let keyset = p.one_of("pagination", &["keyset", "offset"])?.as_deref() == Some("keyset");
    // `validate_updated_at_order_and_filter!`
    if (dates.contains_key("updated_before") || dates.contains_key("updated_after")) && order_by != "updated_at" {
        return Err(Error::BadRequest(Some("`updated_at` filter and `updated_at` sorting must be paired".into())).into());
    }
    if keyset && order_by != "id" {
        return Err(ApiError { status: 405, body: serde_json::json!({"error": "Keyset pagination is not yet available for this type of request"}), headers: vec![] });
    }
    // `verify_statistics_order_by_projects!`: admins sort by statistics, others by default.
    let stats_order = ["storage_size", "repository_size", "wiki_size", "packages_size"].contains(&order_by.as_str());
    if stats_order && !admin {
        order_by = "created_at".into();
    }
    // Ordering by similarity needs a search; without one it is the default order.
    let similarity = order_by == "similarity" && search.is_some();
    if order_by == "similarity" && search.is_none() {
        order_by = "created_at".into();
    }
    let repository_storage = p.str("repository_storage").filter(|_| admin);
    let app = req.app.clone();
    let link_req = link_request(&req, &order_by, stats_order && admin, &dates, topic.as_ref());
    app.db.read(|c| {
        let all = match &namespaces {
            Some(ids) => {
                let list = ids
                    .iter()
                    .map(|i| i.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                Project::list_where(c, &format!("p.namespace_id IN ({list})"), [])?
            }
            None => match &only {
                Some(ids) => {
                    let list = ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",");
                    Project::list_where(c, &format!("p.id IN ({})", if list.is_empty() { "-1".into() } else { list }), [])?
                }
                None => Project::list_where(c, "1 = 1", [])?,
            },
        };
        let stars: Vec<i64> = match (&user, starred) {
            (Some(u), true) => {
                let mut st = c.prepare("SELECT project_id FROM users_star_projects WHERE user_id = ?1")?;
                st.query_map([u.id], |r| r.get(0))?.collect::<rusqlite::Result<_>>().map_err(Error::from)?
            }
            _ => vec![],
        };
        let mut rows: Vec<(Project, ProjectPerms)> = vec![];
        for proj in all {
            let marked = proj.setting("marked_for_deletion_at").filter(|v| !v.is_null());
            if marked.is_some() && proj.setting("pending_delete").is_some_and(|v| v == true) && !(admin && include_pending_delete) {
                continue;
            }
            let perms = ProjectPerms::load(c, user.as_ref(), &proj)?;
            if !perms.read_project() {
                continue;
            }
            if (membership || owned || min_access.is_some()) && perms.level == 0 {
                continue;
            }
            if owned && perms.level < access::OWNER {
                continue;
            }
            if let Some(m) = min_access
                && perms.level < m
            {
                continue;
            }
            if starred && user.is_some() && !stars.contains(&proj.id) {
                continue;
            }
            if imported {
                continue;
            }
            if let Some(s) = &search
                && !search_matches(c, &proj, s, search_namespaces)?
            {
                continue;
            }
            if let Some(v) = vis_filter
                && proj.visibility_level != v
            {
                continue;
            }
            if let Some(a) = archived
                && proj.archived != a
            {
                continue;
            }
            if let Some(a) = active
                && (proj.archived || marked.is_some()) == a
            {
                continue;
            }
            if with_issues && !perms.feature(&proj, "issues", access::GUEST) {
                continue;
            }
            if with_mrs && !perms.read_merge_request(&proj) {
                continue;
            }
            if let Some(t) = &topic {
                let topics = proj.topics(c)?;
                if !t.iter().all(|x| topics.iter().any(|y| y.eq_ignore_ascii_case(x))) {
                    continue;
                }
            }
            if id_after.is_some_and(|a| proj.id <= a) || id_before.is_some_and(|b| proj.id >= b) {
                continue;
            }
            let ms = |k: &str| dates.get(k).map(|d| d.timestamp_millis());
            if ms("last_activity_after").is_some_and(|t| proj.last_activity_at <= t) || ms("last_activity_before").is_some_and(|t| proj.last_activity_at >= t) {
                continue;
            }
            if ms("updated_after").is_some_and(|t| proj.updated_at <= t) || ms("updated_before").is_some_and(|t| proj.updated_at >= t) {
                continue;
            }
            if let Some(d) = &marked_on
                && marked.as_ref().and_then(|v| v.as_str()).map(|v| &v[..v.len().min(10)]) != Some(d.as_str())
            {
                continue;
            }
            if repository_storage.as_deref().is_some_and(|s| s != "default") {
                continue;
            }
            if let Some(l) = &language {
                let r = labrat_core::repo::repo(c, &proj);
                let head = proj.default_branch.as_deref().and_then(|b| r.branch(b).ok().flatten());
                let langs = match head {
                    Some(h) => labrat_core::languages::detect(&r, &h)?,
                    None => vec![],
                };
                if !langs.iter().any(|(n, _)| n.eq_ignore_ascii_case(l)) {
                    continue;
                }
            }
            rows.push((proj, perms));
        }
        let star_count = |id: i64| labrat_core::services::project_social::star_count(c, id).unwrap_or(0);
        let score = |proj: &Project| similarity_score(proj, search.as_deref().unwrap_or(""));
        rows.sort_by(|(a, _), (b, _)| {
            if similarity {
                return score(b).partial_cmp(&score(a)).unwrap_or(std::cmp::Ordering::Equal).then(b.id.cmp(&a.id));
            }
            let o = match order_by.as_str() {
                "name" => a.name.cmp(&b.name),
                "path" => a.path.cmp(&b.path),
                "updated_at" => a.updated_at.cmp(&b.updated_at),
                "last_activity_at" => a.last_activity_at.cmp(&b.last_activity_at),
                "star_count" => star_count(a.id).cmp(&star_count(b.id)),
                "created_at" => a.created_at.cmp(&b.created_at),
                // Statistics: labrat's sizes are estimates; ties fall back to the id.
                "storage_size" | "repository_size" | "wiki_size" | "packages_size" => std::cmp::Ordering::Equal,
                _ => a.id.cmp(&b.id),
            };
            let o = if desc { o.reverse() } else { o };
            o.then(b.id.cmp(&a.id))
        });
        let render = |proj: &Project, perms: &ProjectPerms| -> Result<Value, ApiError> {
            // `present_projects`: `ProjectWithAccess` for a signed-in user, else (and with
            // `simple`) `BasicProjectDetails`.
            let mut v = if simple || (with_access && req.user.is_none()) {
                simple_value(c, &req, proj, perms)?
            } else {
                project_value(c, &req, proj, perms, if with_access { View::ListWithAccess } else { View::List })?
            };
            if !simple && let Some(m) = v.as_object_mut() {
                if custom_attributes && admin {
                    let i = m.keys().position(|k| k == "namespace").map(|i| i + 1).unwrap_or(m.len());
                    m.shift_insert(i, "custom_attributes".into(), serde_json::json!([]));
                    if let Some(Value::Object(owner)) = m.get_mut("owner") {
                        // `UserBasic` puts them before `web_url`.
                        let i = owner.keys().position(|k| k == "web_url").unwrap_or(owner.len());
                        owner.shift_insert(i, "custom_attributes".into(), serde_json::json!([]));
                    }
                }
                if statistics && (perms.reporter() || perms.admin) {
                    let i = m.keys().position(|k| k == "issue_branch_template").map(|i| i + 1).unwrap_or(m.len());
                    m.shift_insert(i, "statistics".into(), labrat_core::languages::statistics(c, proj)?);
                }
            }
            Ok(v)
        };
        if keyset {
            // Keyset pagination by id: the next page starts after the last id shown.
            let per_page = crate::pagination::Page::from_req(&req)?.per_page as usize;
            let page: Vec<&(Project, ProjectPerms)> = rows.iter().take(per_page).collect();
            let mut resp = Resp::ok(Value::Array(page.iter().map(|(pr, pe)| render(pr, pe)).collect::<Result<_, _>>()?));
            if rows.len() > per_page
                && let Some((last, _)) = page.last()
            {
                let key = if desc { "id_before" } else { "id_after" };
                let defaults: Vec<(&str, &str)> = if extra_defaults.is_empty() { list_defaults(req.app.config.is_ee()) } else { extra_defaults.to_vec() };
                let link = crate::pagination::keyset_next_link_with(&link_req, per_page as i64, &defaults, key, &last.id.to_string());
                resp = resp.header("Link", link);
            }
            return Ok(resp);
        }
        let defaults: Vec<(&str, &str)> = if extra_defaults.is_empty() {
            list_defaults(req.app.config.is_ee())
        } else {
            extra_defaults.to_vec()
        };
        paginate(&link_req, rows, &defaults, |(proj, perms)| {
            render(proj, perms)
        })
    })
}

async fn list(req: Req) -> ApiResult {
    list_projects(req, None, &[]).await
}

async fn user_projects(req: Req) -> ApiResult {
    let uid = req.path_param("user_id").to_string();
    let app = req.app.clone();
    let ns = app.db.read(|c| {
        let u = find::user_by_ref(c, &uid)?.ok_or(Error::not_found("User"))?;
        Ok::<_, ApiError>(u.namespace_id.unwrap_or(-1))
    })?;
    list_projects(req, Some(vec![ns]), &[]).await
}

async fn show(req: Req) -> ApiResult {
    let id = req.path_param("id").to_string();
    let app = req.app.clone();
    let body = app.db.read(|c| {
        let (p, perms) = find::project(c, &req, &id)?;
        for k in ["statistics", "license", "with_custom_attributes"] {
            req.params.bool_or(k, false)?;
        }
        // Anonymous readers get `BasicProjectDetails`.
        if req.user.is_none() {
            return simple_value(c, &req, &p, &perms);
        }
        let mut v = project_value(c, &req, &p, &perms, View::Show)?;
        crate::routes::project_extras::show_extras(c, &req, &p, &perms, &mut v)?;
        Ok::<_, ApiError>(v)
    })?;
    Ok(Resp::ok(body))
}

/// Reads the project attributes shared by create and update.
fn attrs_from_params(req: &Req) -> Result<ProjectAttrs, ApiError> {
    let p = &req.params;
    let mut a = ProjectAttrs {
        name: p.str("name"),
        path: p.str("path"),
        description: p.str("description"),
        default_branch: p.str("default_branch"),
        merge_method: p.one_of("merge_method", &["ff", "rebase_merge", "merge"])?,
        squash_option: p.one_of(
            "squash_option",
            &["never", "always", "default_on", "default_off"],
        )?,
        only_allow_merge_if_pipeline_succeeds: p.bool("only_allow_merge_if_pipeline_succeeds")?,
        allow_merge_on_skipped_pipeline: p.bool("allow_merge_on_skipped_pipeline")?,
        only_allow_merge_if_all_discussions_are_resolved: p
            .bool("only_allow_merge_if_all_discussions_are_resolved")?,
        remove_source_branch_after_merge: p.bool("remove_source_branch_after_merge")?,
        printing_merge_request_link_enabled: p.bool("printing_merge_request_link_enabled")?,
        resolve_outdated_diff_discussions: p.bool("resolve_outdated_diff_discussions")?,
        merge_commit_template: p.nullable_str("merge_commit_template"),
        squash_commit_template: p.nullable_str("squash_commit_template"),
        suggestion_commit_message: p.nullable_str("suggestion_commit_message"),
        issue_branch_template: p.nullable_str("issue_branch_template"),
        request_access_enabled: p.bool("request_access_enabled")?,
        topics: p.list("topics").or_else(|| p.list("tag_list")),
        ..Default::default()
    };
    if let Some(v) = p.one_of("visibility", &["private", "internal", "public"])? {
        a.visibility = visibility::parse(&v);
    }
    for f in FEATURES {
        let key = format!("{f}_access_level");
        if let Some(v) = p.one_of(&key, &["disabled", "private", "enabled", "public"])? {
            a.features
                .push((f.to_string(), feature::parse(&v).unwrap()));
        }
    }
    // Legacy boolean toggles.
    for (param, f) in [
        ("issues_enabled", "issues"),
        ("merge_requests_enabled", "merge_requests"),
        ("wiki_enabled", "wiki"),
        ("jobs_enabled", "builds"),
        ("snippets_enabled", "snippets"),
        ("container_registry_enabled", "container_registry"),
    ] {
        if let Some(b) = p.bool(param)?
            && !a.features.iter().any(|(k, _)| k == f) {
                a.features.push((
                    f.to_string(),
                    if b {
                        feature::ENABLED
                    } else {
                        feature::DISABLED
                    },
                ));
            }
    }
    for key in [
        "packages_enabled",
        "lfs_enabled",
        "shared_runners_enabled",
        "group_runners_enabled",
        "public_jobs",
        "public_builds",
        "warn_about_potentially_unwanted_characters",
        "enforce_auth_checks_on_uploads",
        "autoclose_referenced_issues",
        "keep_latest_artifact",
        "ci_forward_deployment_enabled",
        "ci_forward_deployment_rollback_allowed",
        "ci_separated_caches",
        "restrict_user_defined_variables",
        "auto_devops_enabled",
        "protect_merge_request_pipelines",
        "ci_display_pipeline_variables",
        "ci_push_repository_for_job_token_allowed",
        "ci_allow_fork_pipelines_to_run_in_parent_project",
    ] {
        if let Some(b) = p.bool(key)? {
            let k = if key == "public_builds" {
                "public_jobs"
            } else {
                key
            };
            a.settings.push((k.to_string(), Value::Bool(b)));
        }
    }
    for key in [
        "ci_default_git_depth",
        "build_timeout",
        "ci_delete_pipelines_in_seconds",
        "max_artifacts_size",
    ] {
        if let Some(n) = p.int(key)? {
            a.settings.push((key.to_string(), json!(n)));
        }
    }
    for key in [
        "ci_config_path",
        "build_git_strategy",
        "auto_cancel_pending_pipelines",
        "auto_devops_deploy_strategy",
        "resource_group_default_process_mode",
        "ci_pipeline_variables_minimum_override_role",
    ] {
        if let Some(s) = p.str(key) {
            a.settings.push((key.to_string(), json!(s)));
        }
    }
    if req.app.config.is_ee() {
        // EE's project params: merge settings, templates and the approval settings that the
        // approvals endpoints also change.
        for key in [
            "merge_pipelines_enabled",
            "merge_trains_enabled",
            "merge_trains_skip_train_allowed",
            "only_allow_merge_if_all_status_checks_passed",
            "reset_approvals_on_push",
            "merge_requests_author_approval",
            "merge_requests_disable_committers_approval",
            "disable_overriding_approvers_per_merge_request",
        ] {
            if let Some(b) = p.bool(key)? {
                a.settings.push((key.to_string(), Value::Bool(b)));
            }
        }
        if let Some(n) = p.int("approvals_before_merge")? {
            a.settings.push(("approvals_before_merge".to_string(), json!(n)));
        }
        for key in ["merge_requests_template", "issues_template", "merge_request_title_regex", "merge_request_title_regex_description"] {
            if let Some(v) = p.nullable_str(key) {
                a.settings.push((key.to_string(), json!(v)));
            }
        }
    }
    Ok(a)
}

fn create_in(
    c: &Connection,
    req: &Req,
    actor: &User,
    ns: &Namespace,
    mut attrs: ProjectAttrs,
) -> Result<Value, ApiError> {
    if attrs.name.is_none() {
        attrs.name = attrs.path.clone();
    }
    if attrs.path.is_none() {
        attrs.path = attrs
            .name
            .as_deref()
            .map(labrat_core::services::paths::project_path_from_name);
    }
    let initialize_with_readme = req.params.bool_or("initialize_with_readme", false)?;
    let default_branch = attrs.default_branch.take();
    let p = projects::create(c, actor, ns, attrs)?;
    if initialize_with_readme {
        crate::routes::repo_init::initialize_with_readme(
            c,
            &req.app.config,
            &p,
            actor,
            default_branch.as_deref().unwrap_or("main"),
        )?;
    }
    let p = Project::find(c, p.id)?.expect("created");
    let perms = ProjectPerms::load(c, Some(actor), &p)?;
    project_value(c, req, &p, &perms, View::Single)
}

async fn create(req: Req) -> ApiResult {
    let me = req.user()?.clone();
    req.params.require_any(&["name", "path"])?;
    let attrs = attrs_from_params(&req)?;
    let ns_id = req.params.int("namespace_id")?;
    let app = req.app.clone();
    let body = app.db.tx(|c| {
        let ns = match ns_id {
            Some(id) => Namespace::find(c, id)?.filter(|n| n.kind != "Project").ok_or(Error::not_found("Namespace"))?,
            None => Namespace::find(c, me.namespace_id.unwrap_or(-1))?.ok_or(Error::not_found("Namespace"))?,
        };
        if ns.is_user() && ns.owner_id == Some(me.id) && me.projects_limit == 0 && !me.admin {
            return Err(ApiError {
                status: 403,
                body: json!({"error": ["You've reached your limit of 0 projects created. Contact your GitLab administrator."]}),
                headers: vec![],
            });
        }
        create_in(c, &req, &me, &ns, attrs)
    })?;
    Ok(Resp::created(body))
}

async fn create_for_user(req: Req) -> ApiResult {
    req.admin()?;
    req.params.require(&["name"])?;
    let uid = req.path_param("user_id").to_string();
    let attrs = attrs_from_params(&req)?;
    let ns_id = req.params.int("namespace_id")?;
    let app = req.app.clone();
    let body = app.db.tx(|c| {
        let user = find::user_by_id(c, &uid)?;
        let ns = match ns_id {
            Some(id) => Namespace::find(c, id)?.ok_or(Error::not_found("Namespace"))?,
            None => Namespace::find(c, user.namespace_id.unwrap_or(-1))?
                .ok_or(Error::not_found("Namespace"))?,
        };
        create_in(c, &req, &user, &ns, attrs)
    })?;
    Ok(Resp::created(body))
}

async fn update(req: Req) -> ApiResult {
    req.user()?;
    let id = req.path_param("id").to_string();
    let attrs = attrs_from_params(&req)?;
    let app = req.app.clone();
    let body = app.db.tx(|c| {
        let (p, perms) = find::project(c, &req, &id)?;
        if !perms.admin_project() {
            return Err(Error::forbidden().into());
        }
        if let Some(f) = req.files.iter().find(|f| f.field == "avatar") {
            if !labrat_core::services::project_social::avatar_allowed(&f.filename) {
                return Err(Error::Validation(vec![("avatar".into(), labrat_core::services::project_social::AVATAR_FORMATS.into())]).into());
            }
            labrat_core::services::project_social::set_avatar(c, &p, &crate::files::sanitize_filename(&f.filename), &f.data)?;
        }
        if attrs.visibility.is_some()
            && attrs.visibility != Some(p.visibility_level)
            && !perms.owner()
        {
            return Err(Error::forbidden().into());
        }
        if let Some(b) = &attrs.default_branch {
            let exists = crate::routes::repo_init::branch_exists(c, &p, b)?;
            if !exists {
                return Err(Error::message(400, "Could not set the default branch").into());
            }
            // EE: a policy's `block_branch_modification` keeps the default branch; the update
            // is dropped and answered with `null`.
            if req.app.config.is_ee()
                && p.default_branch.as_deref() != Some(b.as_str())
                && let Some(cur) = &p.default_branch
                && labrat_core::services::policies::modification_blocked(c, &p, cur)?
            {
                return Ok(Value::Null);
            }
        }
        let p = projects::update(c, &p, attrs)?;
        let perms = ProjectPerms::load(c, req.user.as_ref(), &p)?;
        project_value(c, &req, &p, &perms, View::Single)
    })?;
    Ok(Resp::ok(body))
}

async fn destroy(req: Req) -> ApiResult {
    req.user()?;
    let id = req.path_param("id").to_string();
    let permanently = req.params.bool_or("permanently_remove", false)?;
    let app = req.app.clone();
    app.db.tx(|c| {
        let (p, perms) = find::project(c, &req, &id)?;
        if !perms.owner() {
            return Err(Error::forbidden().into());
        }
        let marked = p
            .setting("marked_for_deletion_at")
            .is_some_and(|v| !v.is_null());
        if permanently {
            if !marked {
                return Err(
                    Error::message(400, "Project must be marked for deletion first.").into(),
                );
            }
            if req.params.str("full_path").as_deref() != Some(p.full_path.as_str()) {
                return Err(Error::message(
                    400,
                    "`full_path` is incorrect. You must enter the complete path for the project.",
                )
                .into());
            }
            projects::delete_by_id(c, p.id)?;
            return Ok(());
        }
        if marked {
            return Err(Error::message(400, "Project has already been marked for deletion").into());
        }
        let suffix = format!("-deletion_scheduled-{}", p.id);
        projects::update(
            c,
            &p,
            ProjectAttrs {
                name: Some(format!("{}{suffix}", p.name)),
                path: Some(format!("{}{suffix}", p.path)),
                settings: vec![("marked_for_deletion_at".into(), json!(time::today()))],
                ..Default::default()
            },
        )?;
        Ok::<_, ApiError>(())
    })?;
    Ok(Resp::status(202, json!({"message": "202 Accepted"})))
}

async fn set_archived(req: Req, archived: bool) -> ApiResult {
    req.user()?;
    let id = req.path_param("id").to_string();
    let app = req.app.clone();
    let body = app.db.tx(|c| {
        let (p, perms) = find::project(c, &req, &id)?;
        if !perms.admin_project() {
            return Err(Error::forbidden().into());
        }
        let p = projects::update(
            c,
            &p,
            ProjectAttrs {
                archived: Some(archived),
                ..Default::default()
            },
        )?;
        project_value(c, &req, &p, &perms, View::List)
    })?;
    Ok(Resp::created(body))
}

async fn archive(req: Req) -> ApiResult {
    set_archived(req, true).await
}

async fn unarchive(req: Req) -> ApiResult {
    set_archived(req, false).await
}

/// The request as the `Link` header shows it: Grape's coerced values (dates in full, topics as
/// an array, statistics orders as the column they sort by).
fn link_request(req: &Req, order_by: &str, stats_order: bool, dates: &std::collections::HashMap<&str, chrono::DateTime<chrono::FixedOffset>>, topic: Option<&Vec<String>>) -> Req {
    let mut pairs: Vec<(String, String)> = vec![];
    for (k, v) in url::form_urlencoded::parse(req.query.as_bytes()) {
        let (k, v) = (k.into_owned(), v.into_owned());
        if k == "topic" || k == "topic[]" {
            continue;
        }
        if k == "order_by" {
            let o = if stats_order { format!("project_statistics.{order_by}") } else { order_by.to_string() };
            pairs.push((k, o));
            continue;
        }
        if let Some(d) = dates.get(k.as_str()) {
            pairs.push((k, d.format("%Y-%m-%dT%H:%M:%S%:z").to_string()));
            continue;
        }
        pairs.push((k, v));
    }
    if req.params.str("order_by").as_deref() != Some(order_by) && !stats_order && !pairs.iter().any(|(k, _)| k == "order_by") && order_by != "created_at" {
        pairs.push(("order_by".into(), order_by.to_string()));
    }
    for t in topic.into_iter().flatten() {
        pairs.push(("topic[]".into(), t.clone()));
    }
    let mut r = req.with_params(req.params.clone());
    r.path_params = req.path_params.clone();
    r.query = url::form_urlencoded::Serializer::new(String::new()).extend_pairs(pairs).finish();
    r
}

/// `Project.search` (`fuzzy_search`): every word of three or more characters is in the name,
/// path or description (with `search_namespaces`, the full path or full name); a shorter
/// query has to match one of them exactly.
fn search_matches(c: &Connection, p: &Project, query: &str, namespaces: bool) -> Result<bool, ApiError> {
    let cols: Vec<String> = if namespaces {
        let ns = Namespace::find(c, p.namespace_id)?;
        let full_name = match &ns {
            Some(n) => format!("{} / {}", n.full_name, p.name),
            None => p.name.clone(),
        };
        vec![p.full_path.clone(), full_name, p.description.clone().unwrap_or_default()]
    } else {
        vec![p.path.clone(), p.name.clone(), p.description.clone().unwrap_or_default()]
    };
    let cols: Vec<String> = cols.into_iter().map(|c| c.to_lowercase()).collect();
    let q = query.to_lowercase();
    let words: Vec<&str> = q.split_whitespace().filter(|w| w.chars().count() >= 3).collect();
    if words.is_empty() {
        return Ok(cols.iter().any(|c| *c == q));
    }
    Ok(words.iter().all(|w| cols.iter().any(|c| c.contains(w))))
}

/// `sorted_by_similarity_desc`: exact path or name matches first, then prefixes, then the rest.
fn similarity_score(p: &Project, query: &str) -> f64 {
    let q = query.to_lowercase();
    let score = |s: &str, w: f64| {
        let s = s.to_lowercase();
        if s == q {
            w
        } else if s.starts_with(&q) {
            w * 0.5
        } else if s.contains(&q) {
            w * 0.25
        } else {
            0.0
        }
    };
    score(&p.path, 1.0) + score(&p.name, 0.7) + score(p.description.as_deref().unwrap_or(""), 0.2)
}

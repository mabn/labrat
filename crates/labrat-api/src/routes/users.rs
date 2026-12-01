//! `lib/api/users.rb`, `lib/api/personal_access_tokens.rb`.

use crate::ctx::{ApiResult, Req, Resp};
use crate::entities::{token as token_entity, user as user_entity};
use crate::find;
use crate::pagination::paginate;
use axum::Router;
use axum::routing::{get, post};
use labrat_core::model::{Token, User};
use labrat_core::services::{tokens, users};
use labrat_core::{App, Error, time};
use serde_json::{Value, json};
use std::sync::Arc;

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/user", get(current_user))
        .route("/users", get(list).post(create))
        .route("/users/{id}", get(show).put(update).delete(destroy))
        .route("/users/{id}/block", post(block))
        .route("/users/{id}/unblock", post(unblock))
        .route("/users/{id}/deactivate", post(deactivate))
        .route("/users/{id}/activate", post(activate))
        .route("/users/{id}/personal_access_tokens", post(create_pat))
        .route(
            "/users/{user_id}/impersonation_tokens",
            get(list_impersonation).post(create_impersonation),
        )
        .route(
            "/users/{user_id}/impersonation_tokens/{token_id}",
            get(show_impersonation).delete(revoke_impersonation),
        )
        .route("/user/personal_access_tokens", post(create_own_pat))
        .route("/personal_access_tokens", get(list_pats))
        .route(
            "/personal_access_tokens/self",
            get(pat_self).delete(revoke_self),
        )
        .route(
            "/personal_access_tokens/{id}",
            get(show_pat).delete(revoke_pat),
        )
        .route("/personal_access_tokens/{id}/rotate", post(rotate_pat))
        .route("/personal_access_tokens/self/rotate", post(rotate_self))
        .route("/personal_access_tokens/self/associations", get(associations))
        .route("/user_counts", get(user_counts))
        .route("/user/status", get(own_status).put(set_status_put).patch(set_status_patch))
        .route("/users/{id}/status", get(user_status))
}

/// `PersonalAccessTokens::RotateService`: revokes the token and issues a copy expiring in a
/// week unless `expires_at` is given.
fn rotate(c: &rusqlite::Connection, req: &Req, t: &Token) -> Result<Value, crate::ctx::ApiError> {
    if t.revoked || !t.active() {
        return Err(Error::BadRequest(Some("Token already revoked".into())).into());
    }
    let expires = match req.params.date("expires_at")? {
        Some(e) => e,
        None => time::date(req.app.db.now() + 7 * 86_400_000),
    };
    let owner = User::get(c, t.user_id)?;
    tokens::revoke(c, t)?;
    let (new, value) = tokens::create(
        c,
        &owner,
        tokens::NewToken { name: &t.name, description: t.description.as_deref(), scopes: &t.scopes, expires_at: Some(&expires), impersonation: t.impersonation, value: None },
    )?;
    Ok(token_entity::with_token(&new, &value))
}

async fn rotate_pat(req: Req) -> ApiResult {
    let me = req.user()?.clone();
    let id = req.path_param("id").to_string();
    let expires = req.params.date("expires_at")?;
    let _ = expires;
    let body = req.app.db.tx(|c| {
        let t = visible_token(c, &me, &id)?;
        rotate(c, &req, &t)
    })?;
    Ok(Resp::ok(body))
}
async fn rotate_self(req: Req) -> ApiResult {
    req.user()?;
    let t = own_pat(&req)?;
    let body = req.app.db.tx(|c| {
        let t = Token::find(c, t.id)?.unwrap_or(t);
        rotate(c, &req, &t)
    })?;
    Ok(Resp::ok(body))
}

/// `Entities::UserCounts`, with the counts cached as GitLab caches them.
async fn user_counts(req: Req) -> ApiResult {
    let me = req.user()?.clone();
    let body = req.app.db.read(|c| {
        let assigned = labrat_core::services::user_counts::assigned_open(c, me.id)?;
        let review = labrat_core::services::user_counts::review_requested_open(c, me.id)?;
        let todos = labrat_core::services::user_counts::todos_pending(c, me.id)?;
        Ok::<_, Error>(serde_json::json!({
            "merge_requests": assigned,
            "assigned_issues": 0,
            "assigned_merge_requests": assigned,
            "review_requested_merge_requests": review,
            "todos": todos,
        }))
    })?;
    Ok(Resp::ok(body))
}

fn status_entity(c: &rusqlite::Connection, user_id: i64) -> labrat_core::Result<Value> {
    let row: Option<(String, Option<String>, String, Option<i64>)> = c
        .query_row(
            "SELECT emoji, message, availability, clear_status_at FROM user_statuses WHERE user_id = ?1 AND (clear_status_at IS NULL OR clear_status_at > ?2)",
            rusqlite::params![user_id, time::now()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok();
    Ok(match row {
        Some((emoji, message, availability, clear)) => serde_json::json!({
            "emoji": emoji,
            "message_html": message.as_deref().map(crate::markdown::render_inline).unwrap_or_default(),
            "message": message,
            "availability": availability,
            "clear_status_at": clear.map(time::iso),
        }),
        None => serde_json::json!({"emoji": null, "message": null, "availability": null, "message_html": "", "clear_status_at": null}),
    })
}

/// Field order of `Entities::UserStatus`.
fn ordered_status(v: Value) -> Value {
    serde_json::json!({"emoji": v["emoji"], "message": v["message"], "availability": v["availability"], "message_html": v["message_html"], "clear_status_at": v["clear_status_at"]})
}

async fn own_status(req: Req) -> ApiResult {
    let me = req.user()?.clone();
    let v = req.app.db.read(|c| status_entity(c, me.id))?;
    Ok(Resp::ok(ordered_status(v)))
}

async fn user_status(req: Req) -> ApiResult {
    req.user()?;
    let id = req.path_param("id").to_string();
    let v = req.app.db.read(|c| {
        let u = match id.parse::<i64>() {
            Ok(n) => User::find(c, n)?,
            Err(_) => User::find_by_username(c, &id)?,
        };
        let u = u.ok_or(Error::not_found("User"))?;
        status_entity(c, u.id)
    })?;
    Ok(Resp::ok(ordered_status(v)))
}

/// `Users::SetStatusService`. PUT nullifies missing fields, PATCH keeps them.
async fn set_status(req: Req, include_missing: bool) -> ApiResult {
    let me = req.user()?.clone();
    let p = &req.params;
    let clear_after = p.one_of("clear_status_after", &["30_minutes", "3_hours", "8_hours", "1_day", "3_days", "7_days", "30_days"])?;
    let v = req.app.db.tx(|c| {
        let current: Option<(String, Option<String>, String, Option<i64>)> = c
            .query_row("SELECT emoji, message, availability, clear_status_at FROM user_statuses WHERE user_id = ?1", [me.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .ok();
        let keep = |new: Option<String>, old: Option<String>| if include_missing || new.is_some() { new } else { old };
        let emoji = keep(p.str("emoji"), current.as_ref().map(|c| c.0.clone()));
        let message = keep(p.str("message"), current.as_ref().and_then(|c| c.1.clone()));
        let availability = keep(p.str("availability"), current.as_ref().map(|c| c.2.clone())).filter(|a| a == "busy" || a == "not_set");
        let clear_at = match &clear_after {
            Some(k) => {
                let mins = match k.as_str() {
                    "30_minutes" => 30,
                    "3_hours" => 180,
                    "8_hours" => 480,
                    "1_day" => 1440,
                    "3_days" => 3 * 1440,
                    "7_days" => 7 * 1440,
                    _ => 30 * 1440,
                };
                Some(req.app.db.now() + mins * 60_000)
            }
            None if include_missing => None,
            None => current.as_ref().and_then(|c| c.3),
        };
        let blank = |s: &Option<String>| s.as_deref().is_none_or(|x| x.trim().is_empty());
        if blank(&emoji) && blank(&message) && availability.as_deref().is_none_or(|a| a == "not_set") {
            c.execute("DELETE FROM user_statuses WHERE user_id = ?1", [me.id])?;
        } else {
            let emoji = if blank(&emoji) { "speech_balloon".to_string() } else { emoji.unwrap() };
            c.execute(
                "INSERT OR REPLACE INTO user_statuses (user_id, emoji, message, availability, clear_status_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![me.id, emoji, message, availability.unwrap_or_else(|| "not_set".into()), clear_at],
            )?;
        }
        status_entity(c, me.id)
    })?;
    Ok(Resp::ok(ordered_status(v)))
}

async fn set_status_put(req: Req) -> ApiResult {
    set_status(req, true).await
}

async fn set_status_patch(req: Req) -> ApiResult {
    set_status(req, false).await
}

fn ectx<'a>(req: &'a Req) -> user_entity::Ctx<'a> {
    user_entity::Ctx {
        base_url: &req.app.config.external_url, ee: req.app.config.is_ee(),
        current_user: req.user.as_ref(),
    }
}

/// The admin view of a user, with `created_by` resolved.
pub fn admin_view(c: &rusqlite::Connection, req: &Req, u: &User) -> labrat_core::Result<Value> {
    let created_by = match u.created_by_id {
        Some(id) => User::find(c, id)?,
        None => None,
    };
    let mut m = user_entity::with_admin(u, &ectx(req), created_by.as_ref());
    if req.app.config.is_ee() {
        // A license seat: an active human who is an admin or has a role above Guest somewhere.
        // The highest role is recalculated ten minutes after a membership changes
        // (`UpdateHighestRole::HIGHEST_ROLE_JOB_DELAY`).
        let settled = req.app.db.now() - 600_000;
        let member: i64 = c.query_row("SELECT count(*) FROM members WHERE user_id = ?1 AND access_level > 10 AND updated_at <= ?2", rusqlite::params![u.id, settled], |r| r.get(0))?;
        m.insert("using_license_seat".into(), Value::from(u.user_type == 0 && u.active() && ((u.admin && u.created_at <= settled) || member > 0)));
    }
    Ok(Value::Object(m))
}

async fn current_user(req: Req) -> ApiResult {
    let me = req.user()?;
    let body = req.app.db.read(|c| {
        if me.admin {
            admin_view(c, &req, me)
        } else {
            Ok(Value::Object(user_entity::public(me, &ectx(&req))))
        }
    })?;
    Ok(Resp::ok(body))
}

async fn list(req: Req) -> ApiResult {
    let me = req.maybe_user()?;
    let p = &req.params;
    if me.is_none() && p.str("username").is_none() {
        return Err(Error::Forbidden(Some("Not authorized to access /api/v4/users".into())).into());
    }
    let order_by = p.one_of(
        "order_by",
        &["id", "name", "username", "created_at", "updated_at"],
    )?;
    let sort = p.one_of("sort", &["asc", "desc"])?;
    let admin = req.is_admin();
    let mut users: Vec<User> = req.app.db.read(|c| {
        let mut st = c.prepare(&format!("SELECT {} FROM users", User::COLUMNS))?;
        Ok::<_, Error>(
            st.query_map([], User::from_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        )
    })?;
    if let Some(u) = p.str("username") {
        users.retain(|x| x.username.eq_ignore_ascii_case(&u));
    }
    if let Some(s) = p.str("search") {
        let s = s.to_lowercase();
        users.retain(|x| {
            x.username.to_lowercase().contains(&s)
                || x.name.to_lowercase().contains(&s)
                || (admin && x.email.to_lowercase() == s)
                || x.public_email
                    .as_deref()
                    .is_some_and(|e| e.to_lowercase() == s)
        });
    }
    if p.bool_or("active", false)? {
        users.retain(|x| x.active());
    }
    if p.bool_or("blocked", false)? {
        users.retain(|x| x.blocked());
    }
    if p.bool_or("external", false)? {
        users.retain(|x| x.external);
    }
    if p.bool_or("exclude_external", false)? {
        users.retain(|x| !x.external);
    }
    if p.bool_or("humans", false)? {
        users.retain(|x| !x.bot());
    }
    if p.bool_or("exclude_humans", false)? {
        users.retain(|x| x.bot());
    }
    if admin && p.bool_or("admins", false)? {
        users.retain(|x| x.admin);
    }
    if admin {
        if let Some(t) = p.time("created_after")? {
            users.retain(|x| x.created_at > t);
        }
        if let Some(t) = p.time("created_before")? {
            users.retain(|x| x.created_at < t);
        }
    }
    let order_by = if admin {
        order_by.unwrap_or("id".into())
    } else {
        "id".into()
    };
    let desc = if admin {
        sort.as_deref() != Some("asc")
    } else {
        true
    };
    users.sort_by(|a, b| {
        let o = match order_by.as_str() {
            "name" => a.name.cmp(&b.name),
            "username" => a.username.cmp(&b.username),
            "created_at" => a.created_at.cmp(&b.created_at),
            "updated_at" => a.updated_at.cmp(&b.updated_at),
            _ => a.id.cmp(&b.id),
        }
        .then(a.id.cmp(&b.id));
        if desc { o.reverse() } else { o }
    });
    let defaults: &[(&str, &str)] = &[
        ("active", "false"),
        ("admins", "false"),
        ("blocked", "false"),
        ("exclude_active", "false"),
        ("exclude_external", "false"),
        ("exclude_humans", "false"),
        ("exclude_internal", "false"),
        ("external", "false"),
        ("humans", "false"),
        ("order_by", "id"),
        ("sort", "desc"),
        ("with_custom_attributes", "false"),
        ("without_project_bots", "false"),
        ("without_projects", "false"),
    ];
    // EE declares two more filters, which its links carry.
    let mut defaults = defaults.to_vec();
    if req.app.config.is_ee() {
        defaults.extend([("auditors", "false"), ("skip_ldap", "false")]);
        defaults.sort();
    }
    let defaults = &defaults[..];
    let app = req.app.clone();
    app.db.read(|c| {
        paginate(&req, users, defaults, |u| {
            if admin {
                Ok(admin_view(c, &req, u)?)
            } else {
                Ok(user_entity::basic_value(u, &ectx(&req)))
            }
        })
    })
}

async fn show(req: Req) -> ApiResult {
    req.maybe_user()?;
    let id = req.path_param("id").to_string();
    let body = req.app.db.read(|c| {
        let u = find::user_by_id(c, &id)?;
        let me = req.user.as_ref();
        if me.is_some_and(|m| m.admin) {
            let mut v = admin_view(c, &req, &u)?;
            let m = v.as_object_mut().unwrap();
            // `UserHighestRole` isn't maintained for bots.
            let highest: i64 = if u.user_type != 0 {
                0
            } else {
                c.query_row("SELECT coalesce(max(access_level), 0) FROM members WHERE user_id = ?1", [u.id], |r| r.get(0))?
            };
            m.insert("highest_role".into(), Value::from(highest));
            m.insert("current_sign_in_ip".into(), Value::Null);
            m.insert("last_sign_in_ip".into(), Value::Null);
            m.insert("sign_in_count".into(), Value::from(u.sign_in_count));
            if req.app.config.is_ee() {
                m.insert("plan".into(), Value::Null);
                m.insert("trial".into(), Value::from(false));
            }
            return Ok(v);
        }
        if !u.active() && me.is_none() {
            return Err(Error::not_found("User").into());
        }
        Ok::<_, crate::ctx::ApiError>(Value::Object(user_entity::user(&u, &ectx(&req))))
    })?;
    Ok(Resp::ok(body))
}

fn profile_params(req: &Req) -> Vec<(String, Option<String>)> {
    users::PROFILE_FIELDS
        .iter()
        .filter(|f| **f != "job_title" && req.params.has(f))
        .map(|f| (f.to_string(), req.params.str(f)))
        .collect()
}

async fn create(req: Req) -> ApiResult {
    let admin = req.admin()?.clone();
    let p = &req.params;
    let mut errs = vec![];
    if !p.has("password") && !p.has("reset_password") && !p.has("force_random_password") {
        errs.push("password, reset_password, force_random_password are missing, at least one parameter must be provided".to_string());
    }
    if let Err(Error::Param(m)) = p.require(&["email", "name", "username"]) {
        errs.push(m);
    }
    if !errs.is_empty() {
        return Err(Error::Param(errs.join(", ")).into());
    }
    let new = users::NewUser {
        username: p.str("username").unwrap_or_default(),
        name: p.str("name").unwrap_or_default(),
        email: p.str("email").unwrap_or_default(),
        password: p.str("password"),
        admin: p.bool_or("admin", false)?,
        external: p.bool_or("external", false)?,
        private_profile: p.bool_or("private_profile", false)?,
        can_create_group: p.bool("can_create_group")?,
        projects_limit: p.int("projects_limit")?,
        public_email: p.str("public_email"),
        skip_confirmation: p.bool_or("skip_confirmation", false)?,
        profile: profile_params(&req),
        ..Default::default()
    };
    let body = req.app.db.tx(|c| {
        if users::email_taken(c, &new.email, None)? {
            return Err(Error::message(409, "Email has already been taken"));
        }
        if users::username_taken(c, &new.username, None)? {
            return Err(Error::message(409, "Username has already been taken"));
        }
        let u = users::create(c, Some(&admin), new)?;
        admin_view(c, &req, &u)
    })?;
    Ok(Resp::created(body))
}

async fn update(req: Req) -> ApiResult {
    req.admin()?;
    let id = req.path_param("id").to_string();
    let p = &req.params;
    let upd = users::UserUpdate {
        username: p.str("username"),
        name: p.str("name"),
        email: p.str("email"),
        password: p.str("password"),
        admin: p.bool("admin")?,
        external: p.bool("external")?,
        private_profile: p.bool("private_profile")?,
        can_create_group: p.bool("can_create_group")?,
        projects_limit: p.int("projects_limit")?,
        theme_id: p.int("theme_id")?,
        color_scheme_id: p.int("color_scheme_id")?,
        profile: profile_params(&req),
    };
    let body = req.app.db.tx(|c| {
        let u = find::user_by_id(c, &id)?;
        if let Some(e) = &upd.email
            && users::email_taken(c, e, Some(u.id))? {
                return Err(Error::message(409, "Email has already been taken"));
            }
        if let Some(n) = &upd.username
            && users::username_taken(c, n, Some(u.id))? {
                return Err(Error::message(409, "Username has already been taken"));
            }
        let u = users::update(c, &u, upd)?;
        admin_view(c, &req, &u)
    })?;
    Ok(Resp::ok(body))
}

async fn destroy(req: Req) -> ApiResult {
    req.admin()?;
    let id = req.path_param("id").to_string();
    req.app.db.tx(|c| {
        let u = find::user_by_id(c, &id)?;
        users::delete(c, &u)
    })?;
    Ok(Resp::no_content())
}

async fn set_state(req: Req, state: &'static str) -> ApiResult {
    req.admin()?;
    let id = req.path_param("id").to_string();
    req.app.db.tx(|c| {
        let u = find::user_by_id(c, &id)?;
        users::set_state(c, &u, state)?;
        Ok::<_, Error>(())
    })?;
    Ok(Resp::created(Value::Bool(true)))
}

async fn block(req: Req) -> ApiResult {
    set_state(req, "blocked").await
}

async fn unblock(req: Req) -> ApiResult {
    set_state(req, "active").await
}

async fn deactivate(req: Req) -> ApiResult {
    set_state(req, "deactivated").await
}

async fn activate(req: Req) -> ApiResult {
    set_state(req, "active").await
}

/// `PersonalAccessTokens::CreateService` parameters: Grape's checks, then the model's
/// (`Scopes can't be blank`, the instance's maximum lifetime) as a 422. Past dates are
/// allowed: the token is simply inactive.
fn token_params(
    req: &Req,
) -> Result<(String, Option<String>, Vec<String>, Option<String>), crate::ctx::ApiError> {
    let p = &req.params;
    p.require(&["name", "scopes"])?;
    let scopes = p.list("scopes").unwrap_or_default();
    let expires_at = p.date("expires_at")?;
    if scopes.is_empty() {
        return Err(Error::message(422, "Scopes can't be blank").into());
    }
    if let Some(e) = &expires_at
        && e.as_str() > max_expiry(req.app.db.now()).as_str()
    {
        return Err(Error::message(422, format!("Expiration date must be before {}", max_expiry(req.app.db.now()))).into());
    }
    Ok((
        p.str("name").unwrap(),
        p.str("description"),
        scopes,
        expires_at,
    ))
}

/// `PersonalAccessToken::MAX_PERSONAL_ACCESS_TOKEN_LIFETIME_IN_DAYS` from today.
fn max_expiry(now: i64) -> String {
    time::date(now + 365 * 86_400_000)
}

async fn create_token_for(req: Req, impersonation: bool) -> ApiResult {
    req.admin()?;
    let id = req.path_param(if impersonation { "user_id" } else { "id" }).to_string();
    let (name, description, scopes, expires_at) = if impersonation {
        impersonation_params(&req)?
    } else {
        token_params(&req)?
    };
    let body = req.app.db.tx(|c| {
        let u = find::user_by_id(c, &id)?;
        let expires = expires_at.clone().or_else(|| Some(default_expiry(req.app.db.now())));
        let (t, value) = tokens::create(
            c,
            &u,
            tokens::NewToken {
                name: &name,
                description: description.as_deref(),
                scopes: &scopes,
                expires_at: expires.as_deref(),
                impersonation,
                value: None,
            },
        )?;
        Ok::<_, Error>(if impersonation { token_entity::impersonation_with_token(&t, &value) } else { token_entity::with_token(&t, &value) })
    })?;
    Ok(Resp::created(body))
}

/// Impersonation tokens are built and saved directly (`lib/api/users.rb`): the model's
/// errors come back as a validation error.
fn impersonation_params(
    req: &Req,
) -> Result<(String, Option<String>, Vec<String>, Option<String>), crate::ctx::ApiError> {
    let p = &req.params;
    p.require(&["name"])?;
    let scopes = p.list("scopes").unwrap_or_default();
    for sc in &scopes {
        if !tokens::SCOPES.contains(&sc.as_str()) {
            return Err(Error::Param("scopes does not have a valid value".into()).into());
        }
    }
    let expires_at = p.date("expires_at")?;
    let mut errs = vec![];
    if scopes.is_empty() {
        errs.push(("scopes".to_string(), "can't be blank".to_string()));
    }
    match &expires_at {
        None => errs.push(("expires_at".to_string(), "can't be blank".to_string())),
        Some(e) if e.as_str() > max_expiry(req.app.db.now()).as_str() => errs.push(("expires_at".to_string(), format!("must be before {}", max_expiry(req.app.db.now())))),
        _ => {}
    }
    if !errs.is_empty() {
        return Err(Error::Validation(errs).into());
    }
    Ok((p.str("name").unwrap(), p.str("description"), scopes, expires_at))
}
/// GitLab's default token lifetime when `expires_at` is omitted: 365 days.
fn default_expiry(now: i64) -> String {
    time::date(now + 365 * 86_400_000)
}

async fn create_pat(req: Req) -> ApiResult {
    create_token_for(req, false).await
}

async fn create_impersonation(req: Req) -> ApiResult {
    create_token_for(req, true).await
}

async fn create_own_pat(req: Req) -> ApiResult {
    let me = req.user()?.clone();
    let (name, description, scopes, expires_at) = token_params(&req)?;
    if scopes
        .iter()
        .any(|s| s != "k8s_proxy" && s != "self_rotate")
    {
        return Err(Error::Param("scopes does not have a valid value".into()).into());
    }
    let body = req.app.db.tx(|c| {
        let expires = expires_at.clone().or_else(|| Some(default_expiry(req.app.db.now())));
        let (t, value) = tokens::create(
            c,
            &me,
            tokens::NewToken {
                name: &name,
                description: description.as_deref(),
                scopes: &scopes,
                expires_at: expires.as_deref(),
                impersonation: false,
                value: None,
            },
        )?;
        Ok::<_, Error>(token_entity::with_token(&t, &value))
    })?;
    Ok(Resp::created(body))
}

async fn list_impersonation(req: Req) -> ApiResult {
    req.admin()?;
    let id = req.path_param("user_id").to_string();
    let state = req.params.one_of("state", &["all", "active", "inactive"])?;
    let list = req.app.db.read(|c| {
        let u = find::user_by_id(c, &id)?;
        tokens::list_for_user(c, u.id, Some(true))
    })?;
    let list: Vec<Token> = list
        .into_iter()
        .filter(|t| match state.as_deref() {
            Some("active") => t.active(),
            Some("inactive") => !t.active(),
            _ => true,
        })
        .collect();
    paginate(&req, list, &[("state", "all")], |t| {
        Ok(token_entity::impersonation(t))
    })
}

async fn show_impersonation(req: Req) -> ApiResult {
    req.admin()?;
    let id = req.path_param("user_id").to_string();
    let tid: i64 = req
        .path_param("token_id")
        .parse()
        .map_err(|_| Error::Param("impersonation_token_id is invalid".into()))?;
    let t = req.app.db.read(|c| {
        let u = find::user_by_id(c, &id)?;
        Token::find(c, tid)?
            .filter(|t| t.user_id == u.id && t.impersonation)
            .ok_or(Error::not_found("Impersonation Token"))
    })?;
    Ok(Resp::ok(token_entity::impersonation(&t)))
}

async fn revoke_impersonation(req: Req) -> ApiResult {
    req.admin()?;
    let id = req.path_param("user_id").to_string();
    let tid: i64 = req
        .path_param("token_id")
        .parse()
        .map_err(|_| Error::Param("impersonation_token_id is invalid".into()))?;
    req.app.db.tx(|c| {
        let u = find::user_by_id(c, &id)?;
        let t = Token::find(c, tid)?
            .filter(|t| t.user_id == u.id && t.impersonation)
            .ok_or(Error::not_found("Impersonation Token"))?;
        tokens::revoke(c, &t)
    })?;
    Ok(Resp::no_content())
}

/// `PersonalAccessTokensFinder` with the API's filters (`access_token_params`).
async fn list_pats(req: Req) -> ApiResult {
    let me = req.user()?.clone();
    let p = &req.params;
    let user_param = p.map.get("user_id").cloned();
    let user_id = match p.str("user_id") {
        Some(v) if v.trim().is_empty() => None,
        _ => p.int("user_id")?,
    };
    if user_id.is_some_and(|u| u != me.id) && !me.admin {
        return Err(Error::Unauthorized(None).into());
    }
    let state = p.one_of("state", &["active", "inactive"])?;
    let revoked = p.bool("revoked")?;
    let created_before = p.time("created_before")?;
    let created_after = p.time("created_after")?;
    let last_used_before = p.time("last_used_before")?;
    let last_used_after = p.time("last_used_after")?;
    let expires_before = p.date("expires_before")?;
    let expires_after = p.date("expires_after")?;
    let mut list: Vec<Token> = req.app.db.read(|c| {
        if me.admin {
            match (user_id, &user_param) {
                (Some(uid), _) => {
                    User::find(c, uid)?.ok_or(Error::NotFound(None))?;
                    tokens::list_for_user(c, uid, None)
                }
                (None, Some(_)) => Err(Error::NotFound(None)),
                (None, None) => {
                    let mut st = c.prepare(&format!("SELECT {} FROM personal_access_tokens ORDER BY id", Token::COLUMNS))?;
                    Ok(st.query_map([], Token::from_row)?.collect::<rusqlite::Result<Vec<_>>>()?)
                }
            }
        } else {
            tokens::list_for_user(c, me.id, Some(false))
        }
    })?;
    if let Some(s) = state {
        list.retain(|t| (s == "active") == t.active());
    }
    if let Some(r) = revoked {
        list.retain(|t| t.revoked == r);
    }
    if let Some(t0) = created_before {
        list.retain(|t| t.created_at <= t0);
    }
    if let Some(t0) = created_after {
        list.retain(|t| t.created_at >= t0);
    }
    if let Some(t0) = last_used_before {
        list.retain(|t| t.last_used_at.is_some_and(|u| u <= t0));
    }
    if let Some(t0) = last_used_after {
        list.retain(|t| t.last_used_at.is_some_and(|u| u >= t0));
    }
    if let Some(d) = &expires_before {
        list.retain(|t| t.expires_at.as_deref().is_some_and(|e| e < d.as_str()));
    }
    if let Some(d) = &expires_after {
        list.retain(|t| t.expires_at.as_deref().is_some_and(|e| e >= d.as_str()));
    }
    if let Some(q) = p.str("search") {
        list.retain(|t| fuzzy_match(&t.name, &q));
    }
    sort_tokens(&mut list, p.str("sort").as_deref());
    // Grape coerces `DateTime` params, and the `Link` header shows them that way.
    let datetime = ["created_before", "created_after", "last_used_before", "last_used_after"];
    let req = req.with_query(|k, v| {
        if datetime.contains(&k)
            && let Some(ms) = time::parse_time(v)
        {
            return chrono::DateTime::from_timestamp_millis(ms).map(|t| t.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()).unwrap_or(v.to_string());
        }
        v.to_string()
    });
    paginate(&req, list, &[], |t| Ok(token_entity::with_last_used_ips(t)))
}

/// `Gitlab::SQL::Pattern.fuzzy_search` on one column: every word (or quoted phrase) of three
/// or more characters must appear; a query without such words must match whole (both
/// case-insensitively).
pub fn fuzzy_match(value: &str, query: &str) -> bool {
    let query = query.split_whitespace().collect::<Vec<_>>().join(" ");
    if query.is_empty() {
        return true;
    }
    let quoted = regex::Regex::new(r#"(?:^| )"([^"]+)"(?: |$)"#).unwrap();
    let mut terms: Vec<String> = quoted.captures_iter(&query).map(|c| c[1].to_string()).collect();
    let rest = quoted.replace_all(&query, " ");
    terms.splice(0..0, rest.split_whitespace().map(str::to_string));
    let words: Vec<String> = terms.into_iter().filter(|t| t.chars().count() >= 3).collect();
    let v = value.to_lowercase();
    if words.is_empty() {
        return v == query.to_lowercase();
    }
    words.iter().all(|w| v.contains(&w.to_lowercase()))
}

/// `PersonalAccessToken.simple_sorts`; anything else keeps the id order.
fn sort_tokens(list: &mut [Token], sort: Option<&str>) {
    use std::cmp::Ordering;
    // PostgreSQL puts NULLs last ascending and first descending.
    fn nulls<T: Ord>(a: &Option<T>, b: &Option<T>) -> Ordering {
        match (a, b) {
            (Some(x), Some(y)) => x.cmp(y),
            (None, None) => Ordering::Equal,
            (None, _) => Ordering::Greater,
            (_, None) => Ordering::Less,
        }
    }
    match sort {
        Some("created_asc" | "created_at_asc") => list.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id))),
        Some("created_desc" | "created_at_desc" | "created_date") => list.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id))),
        Some("id_asc") => list.sort_by_key(|t| t.id),
        Some("id_desc") => list.sort_by(|a, b| b.id.cmp(&a.id)),
        Some("updated_asc" | "updated_at_asc") => list.sort_by(|a, b| a.updated_at.cmp(&b.updated_at).then(a.id.cmp(&b.id))),
        Some("updated_desc" | "updated_at_desc") => list.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(b.id.cmp(&a.id))),
        Some("name_asc") => list.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()).then(a.id.cmp(&b.id))),
        Some("name_desc") => list.sort_by(|a, b| b.name.as_bytes().cmp(a.name.as_bytes()).then(b.id.cmp(&a.id))),
        Some("expires_asc") => list.sort_by(|a, b| nulls(&a.expires_at, &b.expires_at).then(a.id.cmp(&b.id))),
        Some("expires_desc") => list.sort_by(|a, b| nulls(&b.expires_at, &a.expires_at).then(b.id.cmp(&a.id))),
        Some("last_used_asc") => list.sort_by(|a, b| nulls(&a.last_used_at, &b.last_used_at).then(a.id.cmp(&b.id))),
        Some("last_used_desc") => list.sort_by(|a, b| nulls(&b.last_used_at, &a.last_used_at).then(b.id.cmp(&a.id))),
        _ => {}
    }
}
/// The personal access token the request authenticated with; other tokens get
/// `400 This endpoint requires token type to be a personal access token`.
fn own_pat(req: &Req) -> Result<Token, crate::ctx::ApiError> {
    if req.oauth.is_some() {
        return Err(Error::BadRequest(Some("This endpoint requires token type to be a personal access token".into())).into());
    }
    Ok(req.token.clone().ok_or(Error::Unauthorized(None))?)
}

async fn pat_self(req: Req) -> ApiResult {
    req.user()?;
    let t = own_pat(&req)?;
    let t = req
        .app
        .db
        .read(|c| Ok::<_, Error>(Token::find(c, t.id)?.unwrap_or(t)))?;
    Ok(Resp::ok(token_entity::with_last_used_ips(&t)))
}

async fn revoke_self(req: Req) -> ApiResult {
    let me = req.user()?.clone();
    let t = own_pat(&req)?;
    req.app.db.tx(|c| revoke_checked(c, &me, &t))?;
    Ok(Resp::no_content())
}

/// A token the request may act on (`read_personal_access_token` on its owner); otherwise
/// admins hear `404 Not Found` and others `401 Unauthorized`, whether or not it exists.
fn visible_token(c: &rusqlite::Connection, me: &User, id: &str) -> Result<Token, Error> {
    let t = id.parse::<i64>().ok().map(|id| Token::find(c, id)).transpose()?.flatten();
    match t {
        Some(t) if me.admin || t.user_id == me.id => Ok(t),
        _ if me.admin => Err(Error::NotFound(None)),
        _ => Err(Error::Unauthorized(None)),
    }
}

async fn show_pat(req: Req) -> ApiResult {
    let me = req.user()?.clone();
    let id = req.path_param("id").to_string();
    let t = req.app.db.read(|c| visible_token(c, &me, &id))?;
    Ok(Resp::ok(token_entity::with_last_used_ips(&t)))
}

/// `PersonalAccessTokens::RevokeService`: owners revoke their own personal tokens, admins any
/// token; revoking a revoked token succeeds.
fn revoke_checked(c: &rusqlite::Connection, me: &User, t: &Token) -> Result<(), Error> {
    if !(me.admin || (t.user_id == me.id && !t.impersonation)) {
        return Err(Error::BadRequest(Some("Not permitted to revoke".into())));
    }
    tokens::revoke(c, t)
}

async fn revoke_pat(req: Req) -> ApiResult {
    let me = req.user()?.clone();
    let id = req.path_param("id").to_string();
    req.app.db.tx(|c| {
        // `PersonalAccessToken.find(id) || not_found!`.
        let t = id.parse::<i64>().ok().map(|id| Token::find(c, id)).transpose()?.flatten().ok_or_else(|| Error::Api(404, json!("404 Not found")))?;
        revoke_checked(c, &me, &t)
    })?;
    Ok(Resp::no_content())
}

/// `GET /personal_access_tokens/self/associations`: the groups and projects the token's user
/// can reach, with their access levels (`Entities::PersonalAccessTokenAssociations`).
async fn associations(req: Req) -> ApiResult {
    let me = req.user()?.clone();
    let _ = own_pat(&req)?;
    let min = match req.params.int("min_access_level")? {
        Some(l) if [0, 5, 10, 15, 20, 30, 40, 50].contains(&l) => Some(l),
        Some(_) => return Err(Error::Param("min_access_level does not have a valid value".into()).into()),
        None => None,
    };
    let (groups, projects) = req.app.db.read(|c| labrat_core::services::users::token_associations(c, &me, min))?;
    let page = crate::pagination::Page::from_req(&req)?;
    let range = |n: usize| page.offset().min(n)..(page.offset() + page.per_page as usize).min(n);
    let base = req.url("");
    let gs: Vec<Value> = groups[range(groups.len())]
        .iter()
        .map(|(g, level)| json!({"id": g.id, "web_url": format!("{base}/groups/{}", g.full_path), "name": g.name, "parent_id": g.parent_id, "organization_id": 1, "access_levels": level, "visibility": labrat_core::model::visibility::name(g.visibility_level)}))
        .collect();
    let config = req.app.config.clone();
    let ps: Vec<Value> = req.app.db.read(|c| {
        projects[range(projects.len())]
            .iter()
            .map(|(p, pl, gl)| {
                let ns = labrat_core::model::Namespace::find(c, p.namespace_id)?.ok_or(Error::NotFound(None))?;
                let full = format!("{}/{}", ns.full_path, p.path);
                Ok(json!({
                    "id": p.id, "description": p.description, "name": p.name,
                    "name_with_namespace": format!("{} / {}", ns.full_name, p.name), "path": p.path, "path_with_namespace": full,
                    "created_at": time::iso(p.created_at), "access_levels": {"project_access_level": pl, "group_access_level": gl},
                    "visibility": labrat_core::model::visibility::name(p.visibility_level), "web_url": format!("{base}/{full}"),
                    "namespace": crate::entities::project::namespace_basic(&ns, &config),
                }))
            })
            .collect::<Result<Vec<_>, Error>>()
    })?;
    // Grape keeps the headers of the last `paginate`: the projects'.
    Ok(Resp::ok(json!({"groups": gs, "projects": ps})).paginated(&req, &page, projects.len(), &[]))
}

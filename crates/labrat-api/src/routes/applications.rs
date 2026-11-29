//! `lib/api/applications.rb`: the instance's OAuth applications, for administrators.

use crate::ctx::{ApiResult, Req, Resp};
use axum::Router;
use axum::routing::{delete, get, post};
use labrat_core::services::oauth::{self, Application};
use labrat_core::{App, Error};
use serde_json::{Map, Value, json};
use std::sync::Arc;

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/applications", get(list).post(create))
        .route("/applications/{id}", delete(destroy))
        .route("/applications/{id}/renew-secret", post(renew))
}

/// `Entities::Application`, and `ApplicationWithSecret` when `secret` is given.
pub fn entity(a: &Application, secret: Option<&str>) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), json!(a.id));
    m.insert("application_id".into(), json!(a.uid));
    m.insert("application_name".into(), json!(a.name));
    m.insert("callback_url".into(), json!(a.redirect_uri));
    m.insert("confidential".into(), json!(a.confidential));
    m.insert("scopes".into(), json!(a.scopes));
    if let Some(s) = secret {
        m.insert("secret".into(), json!(s));
    }
    Value::Object(m)
}

async fn create(req: Req) -> ApiResult {
    req.admin()?;
    let p = &req.params;
    let mut errs: Vec<String> = vec![];
    let string = |k: &str| match p.map.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(Value::Number(n)) => Ok(Some(n.to_string())),
        Some(Value::Bool(b)) => Ok(Some(b.to_string())),
        Some(_) => Err(()),
    };
    let get = |k: &str, blank_ok: bool, errs: &mut Vec<String>| match string(k) {
        Ok(None) => {
            errs.push(format!("{k} is missing"));
            if !blank_ok {
                errs.push(format!("{k} is empty"));
            }
            None
        }
        Ok(Some(v)) if !blank_ok && v.trim().is_empty() => {
            errs.push(format!("{k} is empty"));
            None
        }
        Ok(v) => v,
        Err(()) => {
            errs.push(format!("{k} is invalid"));
            None
        }
    };
    let name = get("name", true, &mut errs);
    let redirect_uri = get("redirect_uri", true, &mut errs);
    let scopes = get("scopes", false, &mut errs);
    let confidential = match p.bool("confidential") {
        Ok(v) => v.unwrap_or(true),
        Err(_) => {
            errs.push("confidential is invalid".into());
            true
        }
    };
    if !errs.is_empty() {
        return Err(Error::Param(errs.join(", ")).into());
    }
    let (name, redirect_uri, scopes) = (name.unwrap_or_default(), redirect_uri.unwrap_or_default(), scopes.unwrap_or_default());
    let (app, secret) = req.app.db.tx(|c| {
        oauth::create(
            c,
            oauth::NewApplication { name: &name, redirect_uri: &redirect_uri, scopes: &scopes, confidential, trusted: false, device_code_enabled: false, dynamic: false, owner: None },
        )
    })?;
    Ok(Resp::created(entity(&app, Some(&secret))))
}

async fn list(req: Req) -> ApiResult {
    req.admin()?;
    let apps = req.app.db.read(|c| Application::list(c, None, None))?;
    Ok(Resp::ok(Value::Array(apps.iter().map(|a| entity(a, None)).collect())))
}

fn find(req: &Req) -> Result<Application, crate::ctx::ApiError> {
    let id = req.params.int("id")?.unwrap_or(0);
    let app = req.app.db.read(|c| Application::find(c, id))?;
    Ok(app.filter(|a| a.owner_type.is_none()).ok_or(Error::not_found("Application"))?)
}

async fn destroy(req: Req) -> ApiResult {
    req.admin()?;
    let a = find(&req)?;
    req.app.db.tx(|c| oauth::destroy(c, &a))?;
    Ok(Resp::no_content())
}

async fn renew(req: Req) -> ApiResult {
    req.admin()?;
    let a = find(&req)?;
    let secret = req.app.db.tx(|c| oauth::renew_secret(c, &a))?;
    Ok(Resp::created(entity(&a, Some(&secret))))
}

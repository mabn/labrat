//! `GET /projects/:id/repository/health` (`lib/api/repositories.rb`): Gitaly's
//! `RepositoryInfo`, generated on request and cached (`Repository#health`, the repository cache:
//! eight hours, keyed by the project's full path and id).
//!
//! labrat keeps objects in SQLite, so the report describes the repository as Gitaly would
//! store it after small pushes: every object reachable from the project's refs loose
//! (zlib-compressed, `core.loosecompression` 1) and every ref a loose file. Byte sizes are
//! close, not equal, to GitLab's.

use crate::ctx::{ApiError, ApiResult, Req, Resp};
use axum::Router;
use axum::routing::get;
use labrat_core::{App, Error, repo, time};
use labrat_git::walk;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::io::Write;
use std::sync::Arc;

/// `Gitlab::Redis::Cache.default_ttl_seconds`.
const TTL_MS: i64 = 8 * 3600 * 1000;

pub fn routes() -> Router<Arc<App>> {
    Router::new().route("/projects/{id}/repository/health", get(health))
}

async fn health(req: Req) -> ApiResult {
    let app = req.app.clone();
    app.db.tx(|c| {
        let (p, perms) = crate::routes::repository::read_code_project(c, &req)?;
        let generate = req.params.bool_or("generate", false)?;
        if !perms.developer() {
            return Err(Error::forbidden().into());
        }
        let now = req.app.db.now();
        let key = format!("{}:{}", p.full_path, p.id);
        let cached: Option<(String, i64)> = c
            .query_row("SELECT report, created_at FROM repository_health WHERE key = ?1", [&key], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
            .map_err(Error::from)?;
        if let Some((report, at)) = cached
            && now < at + TTL_MS
        {
            return Ok(Resp::ok(serde_json::from_str::<Value>(&report).unwrap_or(Value::Null)));
        }
        if !generate {
            return Err(Error::NotFound(None).into());
        }
        let report = info(&repo::repo(c, &p), p.created_at, now)?;
        c.execute(
            "INSERT INTO repository_health (key, report, created_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (key) DO UPDATE SET report = excluded.report, created_at = excluded.created_at",
            params![key, report.to_string(), now],
        )
        .map_err(Error::from)?;
        Ok::<_, ApiError>(Resp::ok(report))
    })
}

/// Protobuf leaves zero values out, so they read back as `null`.
fn n(v: u64) -> Value {
    if v == 0 { Value::Null } else { json!(v) }
}

fn info(r: &labrat_git::Repo, created_ms: i64, now: i64) -> Result<Value, Error> {
    let refs = r.refs()?;
    let tips: Vec<_> = refs.iter().map(|(_, o)| *o).collect();
    let objects = if tips.is_empty() { vec![] } else { walk::objects_for_pack(r, &tips, &[])? };
    let mut bytes = 0u64;
    for o in &objects {
        let (kind, data) = r.read(o)?;
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(1));
        let _ = enc.write_all(format!("{} {}\0", kind.name(), data.len()).as_bytes());
        let _ = enc.write_all(&data);
        bytes += enc.finish().map(|v| v.len() as u64).unwrap_or(0);
    }
    // Loose refs are 41-byte files; `HEAD`, `config` and the like add about 215 bytes.
    let size = bytes + 41 * refs.len() as u64 + 215;
    Ok(json!({
        "size": size,
        "references": {"loose_count": n(refs.len() as u64), "packed_size": null, "reference_backend": "REFERENCE_BACKEND_FILES"},
        "objects": {
            "size": n(bytes),
            "recent_size": n(bytes),
            "stale_size": null,
            "keep_size": null,
            "packfile_count": null,
            "reverse_index_count": null,
            "cruft_count": null,
            "keep_count": null,
            "loose_objects_count": n(objects.len() as u64),
            "stale_loose_objects_count": null,
            "loose_objects_garbage_count": null,
        },
        "commit_graph": null,
        "bitmap": null,
        "multi_pack_index": null,
        "multi_pack_index_bitmap": null,
        "alternates": null,
        "is_object_pool": null,
        "last_full_repack": {"seconds": created_ms / 1000, "nanos": null},
        "updated_at": time::iso(now),
    }))
}

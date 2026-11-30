//! Starring, sharing with groups, avatars and fetch statistics of projects
//! (`Projects::GroupLinks::*Service`, `ToggleStarService`, `FetchStatisticsIncrementService`).

use crate::model::{Namespace, Project, User};
use crate::{Error, Result, time};
use rusqlite::{Connection, OptionalExtension, params};

pub fn starred(c: &Connection, user_id: i64, project_id: i64) -> Result<bool> {
    Ok(c.query_row("SELECT 1 FROM users_star_projects WHERE user_id = ?1 AND project_id = ?2", params![user_id, project_id], |_| Ok(())).optional()?.is_some())
}

/// `User#toggle_star`; `false` when the project already was in the wanted state.
pub fn set_star(c: &Connection, user: &User, p: &Project, star: bool) -> Result<bool> {
    if starred(c, user.id, p.id)? == star {
        return Ok(false);
    }
    if star {
        c.execute("INSERT INTO users_star_projects (user_id, project_id, created_at) VALUES (?1, ?2, ?3)", params![user.id, p.id, time::now()])?;
    } else {
        c.execute("DELETE FROM users_star_projects WHERE user_id = ?1 AND project_id = ?2", params![user.id, p.id])?;
    }
    Ok(true)
}

pub fn star_count(c: &Connection, project_id: i64) -> Result<i64> {
    Ok(c.query_row("SELECT count(*) FROM users_star_projects WHERE project_id = ?1", [project_id], |r| r.get(0))?)
}

/// A project's link to a group it is shared with.
#[derive(Debug, Clone)]
pub struct GroupLink {
    pub id: i64,
    pub project_id: i64,
    pub group_id: i64,
    pub group_access: i64,
    pub expires_at: Option<String>,
}

pub fn group_links(c: &Connection, project_id: i64) -> Result<Vec<GroupLink>> {
    let mut st = c.prepare("SELECT id, project_id, group_id, group_access, expires_at FROM project_group_links WHERE project_id = ?1 ORDER BY id")?;
    let rows = st.query_map([project_id], |r| Ok(GroupLink { id: r.get(0)?, project_id: r.get(1)?, group_id: r.get(2)?, group_access: r.get(3)?, expires_at: r.get(4)? }))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// `Projects::GroupLinks::CreateService`.
pub fn share(c: &Connection, p: &Project, group: &Namespace, access: i64, expires_at: Option<&str>) -> Result<GroupLink> {
    if group_links(c, p.id)?.iter().any(|l| l.group_id == group.id) {
        return Err(Error::message(409, "Project already shared with this group"));
    }
    if Namespace::self_and_ancestor_ids(c, p.namespace_id)?.contains(&group.id) {
        return Err(Error::message(409, "Project cannot be shared with the group it is in or one of its ancestors."));
    }
    c.execute(
        "INSERT INTO project_group_links (project_id, group_id, group_access, expires_at, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![p.id, group.id, access, expires_at, time::now()],
    )?;
    let id = c.last_insert_rowid();
    Ok(GroupLink { id, project_id: p.id, group_id: group.id, group_access: access, expires_at: expires_at.map(str::to_string) })
}

/// `Projects::GroupLinks::DestroyService`; `false` when there was no link.
pub fn unshare(c: &Connection, p: &Project, group_id: i64) -> Result<bool> {
    Ok(c.execute("DELETE FROM project_group_links WHERE project_id = ?1 AND group_id = ?2", params![p.id, group_id])? > 0)
}

/// The file names `AvatarUploader` accepts.
pub fn avatar_allowed(name: &str) -> bool {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "bmp" | "tiff" | "ico")
}

pub const AVATAR_FORMATS: &str = "file format is not supported. Please try one of the following supported formats: image/png, image/jpeg, image/gif, image/bmp, image/tiff, image/vnd.microsoft.icon";

pub fn set_avatar(c: &Connection, p: &Project, filename: &str, data: &[u8]) -> Result<()> {
    c.execute(
        "INSERT INTO project_avatars (project_id, filename, data) VALUES (?1, ?2, ?3)
         ON CONFLICT (project_id) DO UPDATE SET filename = excluded.filename, data = excluded.data",
        params![p.id, filename, data],
    )?;
    Ok(())
}

pub fn avatar(c: &Connection, project_id: i64) -> Result<Option<(String, Vec<u8>)>> {
    Ok(c.query_row("SELECT filename, data FROM project_avatars WHERE project_id = ?1", [project_id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?)
}

/// `FetchStatisticsIncrementService`, on every `git-upload-pack`.
pub fn record_fetch(c: &Connection, project_id: i64) -> Result<()> {
    c.execute("INSERT INTO project_fetches (project_id, at) VALUES (?1, ?2)", params![project_id, time::now()])?;
    Ok(())
}

/// The daily fetch counts as `ProjectDailyStatistic` holds them: a day's row exists from its
/// first fetch, and its count grows when the buffered increments are flushed, ten minutes
/// after the first increment of each batch (`Gitlab::Counters::BufferedCounter`).
pub fn daily_fetches(c: &Connection, project_id: i64) -> Result<Vec<(String, i64)>> {
    let now = time::now();
    let mut st = c.prepare("SELECT at FROM project_fetches WHERE project_id = ?1 ORDER BY at")?;
    let times: Vec<i64> = st.query_map([project_id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    const DELAY: i64 = 10 * 60 * 1000;
    let mut days: Vec<(String, i64)> = vec![];
    let mut flush_at: Option<i64> = None;
    for t in times {
        let day = time::date(t);
        if !days.iter().any(|(d, _)| *d == day) {
            days.push((day.clone(), 0));
        }
        let batch = match flush_at {
            Some(f) if t < f => f,
            _ => {
                flush_at = Some(t + DELAY);
                t + DELAY
            }
        };
        if batch <= now
            && let Some(d) = days.iter_mut().find(|(d, _)| *d == day)
        {
            d.1 += 1;
        }
    }
    // The last 30 days, newest first.
    let cutoff = time::date(now - 29 * 86_400_000);
    days.retain(|(d, _)| *d >= cutoff);
    days.reverse();
    Ok(days)
}

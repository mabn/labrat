//! Repository archives as Gitaly makes them with `git archive`: the entries, `export-ignore`
//! and `export-subst` from the tree's `.gitattributes`, pathspecs, and git's tar and zip
//! layouts (`archive-tar.c`, `archive-zip.c`). Compression (gzip, bzip2, zip's deflate)
//! produces the same files, not the same compressed bytes.

use crate::attributes::{Setting, pattern_matches};
use crate::object::{MODE_COMMIT, MODE_EXEC, MODE_LINK};
use crate::{Commit, Kind, Oid, Repo, Result, Signature, Tag};
use std::io::Write;

/// The container formats Gitaly writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Tar,
    TarGz,
    TarBz2,
    Zip,
}

impl Format {
    /// The format of a path suffix (`Gitlab::PathRegex.archive_formats_regex`), as Workhorse
    /// names the file: everything that isn't zip, tar or bzip2 is tar.gz.
    pub fn from_suffix(s: &str) -> Option<Format> {
        Some(match s {
            "zip" => Format::Zip,
            "tar" => Format::Tar,
            "tar.gz" | "tgz" | "gz" => Format::TarGz,
            "tar.bz2" | "tbz" | "tbz2" | "tb2" | "bz2" => Format::TarBz2,
            _ => return None,
        })
    }

    pub fn extension(self) -> &'static str {
        match self {
            Format::Tar => "tar",
            Format::TarGz => "tar.gz",
            Format::TarBz2 => "tar.bz2",
            Format::Zip => "zip",
        }
    }
}

/// What to archive.
pub struct Request<'a> {
    pub commit: Oid,
    /// The top-level directory, without a trailing slash.
    pub prefix: &'a str,
    /// A subdirectory or file (the pathspec), as given.
    pub path: Option<&'a str>,
    /// Paths left out, as given.
    pub exclude: &'a [String],
    /// The branch `HEAD` points to, for `%d` decorations.
    pub head: Option<&'a str>,
}

/// One archive member, relative to the prefix.
enum Member {
    Dir(String),
    File { path: String, data: Vec<u8>, exec: bool, oid: Oid },
    Link { path: String, target: Vec<u8>, oid: Oid },
}

/// The archive, or `None` when `git archive` fails on the request (a path or excluded path that
/// isn't in the tree, or that leaves the repository); GitLab then answers an empty body.
pub fn build(repo: &Repo, req: &Request, format: Format) -> Result<Option<Vec<u8>>> {
    let commit = repo.commit(&req.commit)?;
    let Some(members) = members(repo, req, &commit)? else { return Ok(None) };
    let time = commit.committer.time;
    let comment = req.commit.hex();
    Ok(Some(match format {
        Format::Tar => tar(req.prefix, &members, time, &comment),
        Format::TarGz => {
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(&tar(req.prefix, &members, time, &comment)).expect("in memory");
            enc.finish().expect("in memory")
        }
        Format::TarBz2 => {
            let mut enc = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::best());
            enc.write_all(&tar(req.prefix, &members, time, &comment)).expect("in memory");
            enc.finish().expect("in memory")
        }
        Format::Zip => zip(repo, req.prefix, &members, time, &comment, &commit)?,
    }))
}

/// Gitaly cleans a path like Go's `filepath.Clean` and refuses one that leaves the
/// repository. The repository root is `""`.
fn clean(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = vec![];
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => return None,
            s => parts.push(s),
        }
    }
    Some(parts.join("/"))
}

/// `.gitattributes` files of the archived tree, by directory (`""` for the root).
struct AttrFiles(Vec<(String, Vec<(String, Vec<(String, Setting)>)>)>);

impl AttrFiles {
    fn load(repo: &Repo, tree: &Oid) -> Result<AttrFiles> {
        let mut out = vec![];
        let mut stack = vec![(String::new(), *tree)];
        while let Some((dir, oid)) = stack.pop() {
            for e in repo.tree(&oid)? {
                let path = if dir.is_empty() { e.name.clone() } else { format!("{dir}/{}", e.name) };
                if e.is_tree() {
                    stack.push((path, e.oid));
                } else if e.name == ".gitattributes" && e.mode != MODE_LINK && e.mode != MODE_COMMIT {
                    out.push((dir.clone(), parse_attrs(&String::from_utf8_lossy(&repo.blob(&e.oid)?))));
                }
            }
        }
        // Deeper files take precedence: check them last.
        out.sort_by_key(|(d, _)| if d.is_empty() { 0 } else { d.matches('/').count() + 1 });
        Ok(AttrFiles(out))
    }

    /// The setting of `attr` for `path` (a directory or file), if any file sets it.
    fn get(&self, path: &str, attr: &str) -> Option<&Setting> {
        let mut found = None;
        for (dir, lines) in &self.0 {
            let rel = if dir.is_empty() {
                path
            } else if let Some(r) = path.strip_prefix(dir.as_str()).and_then(|r| r.strip_prefix('/')) {
                r
            } else {
                continue;
            };
            for (pattern, attrs) in lines {
                if pattern_matches(pattern, rel)
                    && let Some((_, s)) = attrs.iter().rev().find(|(n, _)| n == attr)
                {
                    found = Some(s);
                }
            }
        }
        found
    }

    fn set(&self, path: &str, attr: &str) -> bool {
        matches!(self.get(path, attr), Some(Setting::Set) | Some(Setting::Value(_)))
    }
}

fn parse_attrs(text: &str) -> Vec<(String, Vec<(String, Setting)>)> {
    let mut lines = vec![];
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(pattern) = parts.next() else { continue };
        let attrs = parts
            .map(|a| {
                if let Some(n) = a.strip_prefix('-') {
                    (n.to_string(), Setting::Unset)
                } else if let Some(n) = a.strip_prefix('!') {
                    (n.to_string(), Setting::Unset)
                } else if let Some((n, v)) = a.split_once('=') {
                    (n.to_string(), Setting::Value(v.to_string()))
                } else {
                    (a.to_string(), Setting::Set)
                }
            })
            .collect();
        lines.push((pattern.to_string(), attrs));
    }
    lines
}

/// The members in `git archive`'s order (tree order, depth first). Without excluded paths a
/// directory is written when it is reached; with them (a pathspec with magic) only when
/// something inside it is.
fn members(repo: &Repo, req: &Request, commit: &Commit) -> Result<Option<Vec<Member>>> {
    let path = match req.path {
        Some(p) => match clean(p) {
            Some(p) => p,
            None => return Ok(None),
        },
        None => String::new(),
    };
    if !path.is_empty() && repo.entry_at(&commit.tree, &path)?.is_none() {
        return Ok(None);
    }
    let mut exclude = vec![];
    for e in req.exclude.iter().filter(|e| !e.is_empty()) {
        let Some(c) = clean(e) else { return Ok(None) };
        if c.is_empty() || repo.entry_at(&commit.tree, &c)?.is_none() {
            return Ok(None);
        }
        exclude.push(c);
    }
    let attrs = AttrFiles::load(repo, &commit.tree)?;
    let lazy = !exclude.is_empty();
    let mut ctx = Walk { repo, req, commit, attrs: &attrs, path: &path, exclude: &exclude, lazy, pending: vec![], out: vec![], subst: None };
    ctx.walk(&commit.tree, "")?;
    Ok(Some(ctx.out))
}

struct Walk<'a> {
    repo: &'a Repo<'a>,
    req: &'a Request<'a>,
    commit: &'a Commit,
    attrs: &'a AttrFiles,
    path: &'a str,
    exclude: &'a [String],
    lazy: bool,
    pending: Vec<String>,
    out: Vec<Member>,
    subst: Option<Subst>,
}

fn under(p: &str, dir: &str) -> bool {
    p == dir || p.strip_prefix(dir).is_some_and(|r| r.starts_with('/'))
}

impl Walk<'_> {
    fn walk(&mut self, tree: &Oid, dir: &str) -> Result<()> {
        for e in self.repo.tree(tree)? {
            let p = if dir.is_empty() { e.name.clone() } else { format!("{dir}/{}", e.name) };
            // The pathspec: entries under the path, and the directories leading to it.
            let in_path = self.path.is_empty() || under(&p, self.path);
            let leads = !in_path && e.is_tree() && under(self.path, &p);
            if (!in_path && !leads) || self.exclude.iter().any(|x| under(&p, x)) {
                continue;
            }
            // In queued mode (a pathspec with magic) the directories above an entry are
            // written as soon as it is reached, before its own `export-ignore` is checked.
            if !e.is_tree() {
                self.flush();
            }
            if self.attrs.set(&p, "export-ignore") {
                continue;
            }
            if e.is_tree() {
                let name = format!("{p}/");
                if self.lazy {
                    self.pending.push(name);
                } else {
                    self.out.push(Member::Dir(name));
                }
                self.walk(&e.oid, &p)?;
                if self.lazy && self.pending.last().is_some_and(|d| d == &format!("{p}/")) {
                    self.pending.pop();
                }
                continue;
            }
            match e.mode {
                MODE_COMMIT => self.out.push(Member::Dir(format!("{p}/"))),
                MODE_LINK => {
                    let target = self.repo.blob(&e.oid)?;
                    self.out.push(Member::Link { path: p, target, oid: e.oid });
                }
                _ => {
                    let mut data = self.repo.blob(&e.oid)?;
                    if self.attrs.set(&p, "export-subst") {
                        data = self.substitute(&data)?;
                    }
                    self.out.push(Member::File { path: p, data, exec: e.mode == MODE_EXEC, oid: e.oid });
                }
            }
        }
        Ok(())
    }

    fn flush(&mut self) {
        for d in self.pending.drain(..) {
            self.out.push(Member::Dir(d));
        }
    }

    /// `format_subst`: each `$Format:...$` becomes the commit formatted with it.
    fn substitute(&mut self, data: &[u8]) -> Result<Vec<u8>> {
        if self.subst.is_none() {
            self.subst = Some(Subst::new(self.repo, self.req, self.commit)?);
        }
        let subst = self.subst.as_ref().unwrap();
        let mut out = Vec::with_capacity(data.len());
        let mut rest = data;
        while let Some(i) = find(rest, b"$Format:") {
            let after = &rest[i + 8..];
            let Some(j) = after.iter().position(|&b| b == b'$') else { break };
            out.extend_from_slice(&rest[..i]);
            out.extend_from_slice(subst.format(&String::from_utf8_lossy(&after[..j])).as_bytes());
            rest = &after[j + 1..];
        }
        out.extend_from_slice(rest);
        Ok(out)
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// What `export-subst` placeholders need: the commit, its id and the refs that decorate it.
struct Subst {
    id: Oid,
    commit: Commit,
    abbrev: String,
    tree_abbrev: String,
    parent_abbrevs: Vec<String>,
    decorations: Vec<String>,
}

impl Subst {
    fn new(repo: &Repo, req: &Request, commit: &Commit) -> Result<Subst> {
        let ab = |o: &Oid| repo.abbrev(o, 7);
        // `load_ref_decorations` without a filter: every ref, the newest added first (refs
        // come sorted, HEAD last); annotated tags decorate the commit they point to.
        let mut found: Vec<(String, bool)> = vec![];
        for (name, oid) in repo.refs()? {
            let mut cur = oid;
            let mut hit = cur == req.commit;
            while !hit && repo.kind(&cur)? == Some(Kind::Tag) {
                cur = Tag::parse(&repo.read(&cur)?.1)?.object;
                hit = cur == req.commit;
            }
            if hit {
                found.push((name, false));
            }
        }
        let head_here = req.head.is_some_and(|h| found.iter().any(|(n, _)| n == &format!("refs/heads/{h}")));
        if head_here {
            found.push(("HEAD".into(), true));
        }
        let mut decorations = vec![];
        for (name, is_head) in found.into_iter().rev() {
            if is_head {
                decorations.push(format!("HEAD -> {}", req.head.unwrap()));
            } else if req.head.is_some_and(|h| head_here && name == format!("refs/heads/{h}")) {
                continue;
            } else if let Some(t) = name.strip_prefix("refs/tags/") {
                decorations.push(format!("tag: {t}"));
            } else if let Some(b) = name.strip_prefix("refs/heads/").or_else(|| name.strip_prefix("refs/remotes/")) {
                decorations.push(b.to_string());
            } else {
                decorations.push(name);
            }
        }
        Ok(Subst {
            id: req.commit,
            abbrev: ab(&req.commit)?,
            tree_abbrev: ab(&commit.tree)?,
            parent_abbrevs: commit.parents.iter().map(ab).collect::<Result<_>>()?,
            commit: commit.clone(),
            decorations,
        })
    }

    /// git's pretty format placeholders (`format_commit_one`); unknown ones stay as written.
    fn format(&self, fmt: &str) -> String {
        let c = &self.commit;
        let msg = &c.message;
        let (subject, body) = split_message(msg);
        let mut out = String::new();
        let chars: Vec<char> = fmt.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            if chars[i] != '%' || i + 1 >= chars.len() {
                out.push(chars[i]);
                i += 1;
                continue;
            }
            let rest: String = chars[i + 1..].iter().collect();
            let two: String = chars[i + 1..(i + 3).min(chars.len())].iter().collect();
            let (text, used) = match chars[i + 1] {
                'H' => (Some(self.id.hex()), 1),
                'h' => (Some(self.abbrev.clone()), 1),
                'T' => (Some(c.tree.hex()), 1),
                't' => (Some(self.tree_abbrev.clone()), 1),
                'P' => (Some(c.parents.iter().map(|p| p.hex()).collect::<Vec<_>>().join(" ")), 1),
                'p' => (Some(self.parent_abbrevs.join(" ")), 1),
                's' => (Some(subject.clone()), 1),
                'f' => (Some(sanitized_subject(&subject)), 1),
                'b' => (Some(body.clone()), 1),
                'B' => (Some(msg.clone()), 1),
                'n' => (Some("\n".into()), 1),
                '%' => (Some("%".into()), 1),
                'd' => (Some(if self.decorations.is_empty() { String::new() } else { format!(" ({})", self.decorations.join(", ")) }), 1),
                'D' => (Some(self.decorations.join(", ")), 1),
                'a' | 'c' if two.len() == 2 => {
                    let sig = if chars[i + 1] == 'a' { &c.author } else { &c.committer };
                    (person(sig, two.chars().nth(1).unwrap()), 2)
                }
                'x' if rest.len() >= 3 => match u8::from_str_radix(&rest[1..3], 16) {
                    Ok(b) => (Some((b as char).to_string()), 3),
                    Err(_) => (None, 0),
                },
                _ => (None, 0),
            };
            match text {
                Some(t) => {
                    out.push_str(&t);
                    i += 1 + used;
                }
                None => {
                    out.push('%');
                    i += 1;
                }
            }
        }
        out
    }
}

/// The subject (the first paragraph, its lines joined by spaces) and the body after it.
fn split_message(msg: &str) -> (String, String) {
    let lines: Vec<&str> = msg.split('\n').collect();
    let mut i = 0;
    while i < lines.len() && lines[i].trim().is_empty() {
        i += 1;
    }
    let mut subject = vec![];
    while i < lines.len() && !lines[i].trim().is_empty() {
        subject.push(lines[i].trim_end());
        i += 1;
    }
    while i < lines.len() && lines[i].trim().is_empty() {
        i += 1;
    }
    let body = if i < lines.len() { lines[i..].join("\n") } else { String::new() };
    (subject.join(" "), body)
}

fn sanitized_subject(s: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' {
            out.push(ch);
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    while out.ends_with(['-', '.']) {
        out.pop();
    }
    out
}

const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

fn person(sig: &Signature, what: char) -> Option<String> {
    let local = sig.time + i64::from(sig.offset) * 60;
    let days = local.div_euclid(86_400);
    let secs = local.rem_euclid(86_400);
    let (y, m, d) = civil(days);
    let (hh, mm, ss) = (secs / 3600, secs % 3600 / 60, secs % 60);
    let sign = if sig.offset < 0 { '-' } else { '+' };
    let off = sig.offset.abs();
    let tz = format!("{sign}{:02}{:02}", off / 60, off % 60);
    let wday = DAYS[days.rem_euclid(7) as usize];
    let mon = MONTHS[(m - 1) as usize];
    Some(match what {
        'n' | 'N' => sig.name.clone(),
        'e' | 'E' => sig.email.clone(),
        'l' | 'L' => sig.email.split('@').next().unwrap_or("").to_string(),
        'd' => format!("{wday} {mon} {d} {hh:02}:{mm:02}:{ss:02} {y} {tz}"),
        'D' => format!("{wday}, {d} {mon} {y} {hh:02}:{mm:02}:{ss:02} {tz}"),
        'i' => format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02} {tz}"),
        // Strict ISO 8601 writes UTC as `Z`.
        'I' if sig.offset == 0 => format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z"),
        'I' => format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}{sign}{:02}:{:02}", off / 60, off % 60),
        't' => sig.time.to_string(),
        's' => format!("{y:04}-{m:02}-{d:02}"),
        _ => return None,
    })
}

fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

// tar (archive-tar.c)

const RECORD: usize = 512;
const BLOCK: usize = RECORD * 20;
/// `tar.umask`'s default.
const UMASK: u32 = 0o002;

fn tar(prefix: &str, members: &[Member], time: i64, comment: &str) -> Vec<u8> {
    let mut out = Vec::new();
    // The global header carries the commit id.
    let rec = pax_record("comment", comment.as_bytes());
    out.extend(header(b"pax_global_header", b"", b'g', 0o100666, rec.len(), time, b""));
    pad(&mut out, &rec);
    let dir = format!("{prefix}/");
    out.extend(header(dir.as_bytes(), b"", b'5', 0o777 & !UMASK, 0, time, b""));
    for m in members {
        match m {
            Member::Dir(p) => entry(&mut out, &format!("{dir}{p}"), b'5', 0o777 & !UMASK, b"", b"", time, None),
            Member::File { path, data, exec, oid } => {
                let mode = if *exec { 0o777 } else { 0o666 } & !UMASK;
                entry(&mut out, &format!("{dir}{path}"), b'0', mode, data, b"", time, Some(oid));
            }
            Member::Link { path, target, oid } => entry(&mut out, &format!("{dir}{path}"), b'2', 0o777, b"", target, time, Some(oid)),
        }
    }
    // `write_trailer`: zeros up to the end of the block, and a whole extra block when fewer
    // than two zero records would be left.
    let tail = BLOCK - out.len() % BLOCK;
    out.resize(out.len() + tail, 0);
    if tail < 2 * RECORD {
        out.resize(out.len() + BLOCK, 0);
    }
    out
}

fn pax_record(key: &str, value: &[u8]) -> Vec<u8> {
    // "<len> key=value\n", where len counts itself.
    let base = key.len() + value.len() + 3;
    let mut len = base + 1;
    while len != base + len.to_string().len() {
        len = base + len.to_string().len();
    }
    let mut r = format!("{len} {key}=").into_bytes();
    r.extend_from_slice(value);
    r.push(b'\n');
    r
}

fn pad(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(data);
    let rem = data.len() % RECORD;
    if rem != 0 {
        out.resize(out.len() + RECORD - rem, 0);
    }
}

/// `get_path_prefix`: where a long path is split into the ustar prefix and name.
fn path_prefix(path: &[u8], max: usize) -> usize {
    let mut i = path.len();
    if i > 1 && path[i - 1] == b'/' {
        i -= 1;
    }
    if i > max {
        i = max;
    }
    loop {
        if i == 0 {
            return 0;
        }
        i -= 1;
        if i == 0 || path[i] == b'/' {
            return i;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn entry(out: &mut Vec<u8>, path: &str, typeflag: u8, mode: u32, data: &[u8], link: &[u8], time: i64, oid: Option<&Oid>) {
    let p = path.as_bytes();
    let mut ext = Vec::new();
    let (mut name, mut prefix): (Vec<u8>, Vec<u8>) = (p.to_vec(), vec![]);
    if p.len() > 100 {
        let plen = path_prefix(p, 155);
        let rest = p.len() - plen - 1;
        if plen > 0 && rest <= 100 {
            prefix = p[..plen].to_vec();
            name = p[plen + 1..].to_vec();
        } else {
            name = format!("{}.data", oid.map(Oid::hex).unwrap_or_default()).into_bytes();
            ext.extend(pax_record("path", p));
        }
    }
    let mut linkname = link.to_vec();
    if link.len() > 100 {
        linkname = format!("see {}.paxheader", oid.map(Oid::hex).unwrap_or_default()).into_bytes();
        ext.extend(pax_record("linkpath", link));
    }
    if !ext.is_empty() {
        let n = format!("{}.paxheader", oid.map(Oid::hex).unwrap_or_default());
        out.extend(header(n.as_bytes(), b"", b'x', 0o100666, ext.len(), time, b""));
        pad(out, &ext);
    }
    out.extend(header(&name, &prefix, typeflag, mode, data.len(), time, &linkname));
    if typeflag == b'0' {
        pad(out, data);
    }
}

fn header(name: &[u8], prefix: &[u8], typeflag: u8, mode: u32, size: usize, time: i64, link: &[u8]) -> [u8; 512] {
    let mut h = [0u8; 512];
    let put = |h: &mut [u8; 512], at: usize, v: &[u8]| h[at..at + v.len()].copy_from_slice(v);
    put(&mut h, 0, &name[..name.len().min(100)]);
    put(&mut h, 100, format!("{:07o}", mode & 0o7777).as_bytes());
    put(&mut h, 108, b"0000000");
    put(&mut h, 116, b"0000000");
    let size = if matches!(typeflag, b'0' | b'g' | b'x') { size } else { 0 };
    put(&mut h, 124, format!("{size:011o}").as_bytes());
    put(&mut h, 136, format!("{:011o}", time.max(0)).as_bytes());
    h[156] = typeflag;
    put(&mut h, 157, &link[..link.len().min(100)]);
    put(&mut h, 257, b"ustar\0");
    put(&mut h, 263, b"00");
    put(&mut h, 265, b"root");
    put(&mut h, 297, b"root");
    put(&mut h, 329, b"0000000");
    put(&mut h, 337, b"0000000");
    put(&mut h, 345, &prefix[..prefix.len().min(155)]);
    let sum: u32 = h.iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { 32 } else { u32::from(b) }).sum();
    put(&mut h, 148, format!("{sum:07o}").as_bytes());
    h
}

// zip (archive-zip.c)

fn dos_time(time: i64) -> (u16, u16) {
    let days = time.div_euclid(86_400);
    let secs = time.rem_euclid(86_400);
    let (y, m, d) = civil(days);
    let date = (((y - 1980).clamp(0, 127) as u16) << 9) | ((m as u16) << 5) | d as u16;
    let t = ((secs / 3600) as u16) << 11 | (((secs % 3600) / 60) as u16) << 5 | ((secs % 60) / 2) as u16;
    (t, date)
}

fn zip(repo: &Repo, prefix: &str, members: &[Member], time: i64, comment: &str, commit: &Commit) -> Result<Vec<u8>> {
    let _ = (repo, commit);
    let (t, d) = dos_time(time);
    let mut extra = vec![0x55, 0x54, 5, 0, 1];
    extra.extend_from_slice(&(time as u32).to_le_bytes());
    let mut out = Vec::new();
    let mut central = Vec::new();
    let mut count = 0u16;
    let dir = format!("{prefix}/");
    let mut add = |name: &str, data: &[u8], stored: bool, creator: u16, internal: u16, external: u32| {
        let name = name.as_bytes();
        let flags: u16 = if name.is_ascii() { 0 } else { 0x0800 };
        let crc = crc32fast::hash(data);
        let (method, body) = if stored || data.is_empty() {
            (0u16, data.to_vec())
        } else {
            let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(data).expect("in memory");
            (8u16, enc.finish().expect("in memory"))
        };
        let offset = out.len() as u32;
        out.extend_from_slice(&0x04034b50u32.to_le_bytes());
        out.extend_from_slice(&10u16.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&t.to_le_bytes());
        out.extend_from_slice(&d.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(&extra);
        out.extend_from_slice(&body);

        central.extend_from_slice(&0x02014b50u32.to_le_bytes());
        central.extend_from_slice(&creator.to_le_bytes());
        central.extend_from_slice(&10u16.to_le_bytes());
        central.extend_from_slice(&flags.to_le_bytes());
        central.extend_from_slice(&method.to_le_bytes());
        central.extend_from_slice(&t.to_le_bytes());
        central.extend_from_slice(&d.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(body.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&internal.to_le_bytes());
        central.extend_from_slice(&external.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name);
        central.extend_from_slice(&extra);
        count += 1;
    };
    add(&dir, b"", true, 0, 0, 16);
    for m in members {
        match m {
            Member::Dir(p) => add(&format!("{dir}{p}"), b"", true, 0, 0, 16),
            Member::File { path, data, exec, .. } => {
                let text = u16::from(!data[..data.len().min(8000)].contains(&0));
                let (creator, external) = if *exec { (0x0317, 0o100755u32 << 16) } else { (0, 0) };
                add(&format!("{dir}{path}"), data, false, creator, text, external);
            }
            Member::Link { path, target, .. } => {
                let text = u16::from(!target[..target.len().min(8000)].contains(&0));
                add(&format!("{dir}{path}"), target, true, 0x0317, text, (MODE_LINK | 0o777) << 16);
            }
        }
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x06054b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&(comment.len() as u16).to_le_bytes());
    out.extend_from_slice(comment.as_bytes());
    Ok(out)
}

// Revisions

/// Resolves a revision as `git rev-parse <rev>^{commit}` does for the forms GitLab passes on:
/// a ref or name (git's dwim order), a full or abbreviated object id, `HEAD`, followed by
/// `~N`, `^N` and `^{...}` suffixes.
pub fn rev_parse_commit(repo: &Repo, rev: &str, head: Option<&str>) -> Result<Option<Oid>> {
    let split = rev.find(['~', '^']).unwrap_or(rev.len());
    let (base, mut ops) = rev.split_at(split);
    let Some(mut cur) = resolve_base(repo, base, head)? else { return Ok(None) };
    while !ops.is_empty() {
        let op = ops.as_bytes()[0];
        ops = &ops[1..];
        if op == b'^' && ops.starts_with('{') {
            let Some(end) = ops.find('}') else { return Ok(None) };
            let want = &ops[1..end];
            ops = &ops[end + 1..];
            cur = match want {
                "" => repo.peel(&cur)?,
                "commit" => match peel_to_commit(repo, &cur)? {
                    Some(c) => c,
                    None => return Ok(None),
                },
                "tag" => {
                    if repo.kind(&cur)? != Some(Kind::Tag) {
                        return Ok(None);
                    }
                    cur
                }
                "tree" => {
                    let Some(c) = peel_to_commit(repo, &cur)? else { return Ok(None) };
                    repo.commit(&c)?.tree
                }
                "object" => cur,
                _ => return Ok(None),
            };
            continue;
        }
        let digits = ops.bytes().take_while(u8::is_ascii_digit).count();
        let n: usize = if digits == 0 { 1 } else { ops[..digits].parse().unwrap_or(usize::MAX) };
        ops = &ops[digits..];
        let Some(c) = peel_to_commit(repo, &cur)? else { return Ok(None) };
        cur = c;
        if op == b'^' {
            if n == 0 {
                continue;
            }
            match repo.commit(&cur)?.parents.get(n - 1) {
                Some(p) => cur = *p,
                None => return Ok(None),
            }
        } else {
            for _ in 0..n {
                match repo.commit(&cur)?.parents.first() {
                    Some(p) => cur = *p,
                    None => return Ok(None),
                }
            }
        }
    }
    peel_to_commit(repo, &cur)
}

fn peel_to_commit(repo: &Repo, oid: &Oid) -> Result<Option<Oid>> {
    let o = repo.peel(oid)?;
    Ok((repo.kind(&o)? == Some(Kind::Commit)).then_some(o))
}

fn resolve_base(repo: &Repo, name: &str, head: Option<&str>) -> Result<Option<Oid>> {
    if name.is_empty() {
        return Ok(None);
    }
    if name.len() == 40
        && let Ok(o) = Oid::from_hex(&name.to_ascii_lowercase())
    {
        return Ok(repo.exists(&o)?.then_some(o));
    }
    if name == "HEAD" {
        return match head {
            Some(h) => repo.ref_oid(&format!("refs/heads/{h}")),
            None => Ok(None),
        };
    }
    for r in [name.to_string(), format!("refs/{name}"), format!("refs/tags/{name}"), format!("refs/heads/{name}"), format!("refs/remotes/{name}")] {
        if let Some(o) = repo.ref_oid(&r)? {
            return Ok(Some(o));
        }
    }
    if name.len() >= 4 && name.len() < 40 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
        return repo.find_abbrev(&name.to_ascii_lowercase());
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pax_record_counts_its_own_length() {
        assert_eq!(pax_record("comment", &[b'a'; 40]), format!("52 comment={}\n", "a".repeat(40)).into_bytes());
        assert_eq!(pax_record("path", b"x").len(), 9);
    }

    #[test]
    fn long_paths_split_at_a_slash() {
        let p = format!("{}/{}", "a".repeat(120), "b".repeat(60));
        assert_eq!(path_prefix(p.as_bytes(), 155), 120);
    }

    #[test]
    fn dates_and_subjects() {
        let sig = Signature { name: "A".into(), email: "a@x".into(), time: 1_767_225_600, offset: 0 };
        assert_eq!(person(&sig, 'd').unwrap(), "Thu Jan 1 00:00:00 2026 +0000");
        assert_eq!(person(&sig, 'D').unwrap(), "Thu, 1 Jan 2026 00:00:00 +0000");
        assert_eq!(person(&sig, 'I').unwrap(), "2026-01-01T00:00:00Z");
        assert_eq!(split_message("Title\nmore\n\nBody\n"), ("Title more".to_string(), "Body\n".to_string()));
        assert_eq!(clean("./src//lib/"), Some("src/lib".into()));
        assert_eq!(clean("src/../x"), None);
    }
}

// Snapshots (Gitaly `GetSnapshot`)

fn go_header(name: &str, typeflag: u8, mode: u32, size: usize, time: i64) -> [u8; 512] {
    let mut h = [0u8; 512];
    let put = |h: &mut [u8; 512], at: usize, v: &[u8]| h[at..at + v.len()].copy_from_slice(v);
    put(&mut h, 0, &name.as_bytes()[..name.len().min(100)]);
    put(&mut h, 100, format!("{mode:07o}").as_bytes());
    put(&mut h, 108, b"0001746");
    put(&mut h, 116, b"0001746");
    put(&mut h, 124, format!("{size:011o}").as_bytes());
    put(&mut h, 136, format!("{:011o}", time.max(0)).as_bytes());
    h[156] = typeflag;
    put(&mut h, 257, b"ustar\0");
    put(&mut h, 263, b"00");
    put(&mut h, 265, b"git");
    put(&mut h, 297, b"git");
    let sum: u32 = h.iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { 32 } else { u32::from(b) }).sum();
    put(&mut h, 148, format!("{sum:06o}\0 ").as_bytes());
    h
}

/// The snapshot of a repository without refs or objects.
pub fn empty_snapshot(time: i64, dir_mode: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let head = b"ref: refs/heads/main\n";
    out.extend(go_header("HEAD", b'0', 0o666, head.len(), time));
    pad(&mut out, head);
    for d in ["refs/", "refs/heads/", "refs/tags/"] {
        out.extend(go_header(d, b'5', dir_mode, 0, time));
    }
    out.resize(out.len() + 2 * RECORD, 0);
    out
}

/// The repository's files as Gitaly tars them: `HEAD`, the refs (loose, in a directory walk)
/// and the loose objects. Every object reachable from a ref is a loose object here.
pub fn snapshot(repo: &Repo, head: Option<&str>, time: i64, dir_mode: u32) -> Result<Vec<u8>> {
    use std::collections::BTreeMap;
    let mut out = Vec::new();
    let file = |out: &mut Vec<u8>, name: &str, data: &[u8]| {
        out.extend(go_header(name, b'0', 0o666, data.len(), time));
        pad(out, data);
    };
    let head = head.unwrap_or("main");
    file(&mut out, "HEAD", format!("ref: refs/heads/{head}\n").as_bytes());
    // The refs directory tree, walked in lexical order; `refs/heads` and `refs/tags` always
    // exist.
    let refs = repo.refs()?;
    let mut tree: BTreeMap<String, Option<Oid>> = BTreeMap::new();
    tree.insert("refs".into(), None);
    tree.insert("refs/heads".into(), None);
    tree.insert("refs/tags".into(), None);
    for (name, oid) in &refs {
        let mut dir = String::new();
        let parts: Vec<&str> = name.split('/').collect();
        for p in &parts[..parts.len() - 1] {
            if !dir.is_empty() {
                dir.push('/');
            }
            dir.push_str(p);
            tree.entry(dir.clone()).or_insert(None);
        }
        tree.insert(name.clone(), Some(*oid));
    }
    // Directory before its contents, entries sorted the way a walk reads them.
    let mut names: Vec<&String> = tree.keys().collect();
    names.sort_by(|a, b| a.split('/').collect::<Vec<_>>().cmp(&b.split('/').collect::<Vec<_>>()));
    for name in names {
        match tree[name] {
            Some(oid) => file(&mut out, name, format!("{}\n", oid.hex()).as_bytes()),
            None => out.extend(go_header(&format!("{name}/"), b'5', dir_mode, 0, time)),
        }
    }
    let tips: Vec<Oid> = refs.iter().map(|(_, o)| *o).collect();
    let mut objects = if tips.is_empty() { vec![] } else { crate::walk::objects_for_pack(repo, &tips, &[])? };
    objects.sort_by_key(|o| o.hex());
    for o in objects {
        let (kind, data) = repo.read(&o)?;
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(1));
        enc.write_all(format!("{} {}\0", kind.name(), data.len()).as_bytes()).expect("in memory");
        enc.write_all(&data).expect("in memory");
        let z = enc.finish().expect("in memory");
        let hex = o.hex();
        file(&mut out, &format!("objects/{}/{}", &hex[..2], &hex[2..]), &z);
    }
    out.resize(out.len() + 2 * RECORD, 0);
    Ok(out)
}

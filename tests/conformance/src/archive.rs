//! Repository archives (`/repository/archive`) recorded as what they unpack to. GitLab's
//! tar.gz and zip downloads are compressed by Gitaly's git with zlib, labrat's by flate2: the
//! compressed bytes differ, the files inside must not. A recording lists the container and
//! every entry with its header fields (name, type, mode, owner, time, link target) and content,
//! plus the archive-level comments (`git archive` stores the commit id in a pax global header
//! for tar and as the zip comment).

use serde_json::{Map, Value, json};
use std::io::Read;

/// The unpacked view of `bytes`, or `None` when they aren't an archive labrat knows.
pub fn describe(bytes: &[u8]) -> Option<Value> {
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        flate2::read::MultiGzDecoder::new(bytes).read_to_end(&mut out).ok()?;
        return Some(json!({"compression": "gzip", "tar": tar(&out)?}));
    }
    if bytes.starts_with(b"BZh") {
        let mut out = Vec::new();
        bzip2::read::MultiBzDecoder::new(bytes).read_to_end(&mut out).ok()?;
        return Some(json!({"compression": "bzip2", "tar": tar(&out)?}));
    }
    if bytes.starts_with(b"PK") {
        return zip(bytes);
    }
    if bytes.len() >= 512 && bytes.len() % 512 == 0 {
        return Some(json!({"compression": "none", "tar": tar(bytes)?}));
    }
    None
}

fn text(data: &[u8]) -> Value {
    match std::str::from_utf8(data) {
        Ok(s) => Value::String(s.to_string()),
        Err(_) => {
            use base64::Engine;
            json!({"base64": base64::engine::general_purpose::STANDARD.encode(data)})
        }
    }
}

fn cstr(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

fn octal(field: &[u8]) -> Option<u64> {
    let s = cstr(field);
    let s = s.trim_matches(|c: char| c == ' ' || c == '\0');
    if s.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(s, 8).ok()
}

/// Seconds since the epoch as an ISO time, so recordings normalize it like other times.
fn iso(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil(days);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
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

/// A tar stream: its pax headers and entries, and the size of the zero padding at the end.
fn tar(data: &[u8]) -> Option<Value> {
    let mut entries = Vec::new();
    let mut pos = 0;
    while pos + 512 <= data.len() {
        let h = &data[pos..pos + 512];
        if h.iter().all(|&b| b == 0) {
            break;
        }
        let size = octal(&h[124..136])? as usize;
        let body = data.get(pos + 512..pos + 512 + size)?;
        let typeflag = h[156];
        let mut e = Map::new();
        let name = {
            let prefix = cstr(&h[345..500]);
            let n = cstr(&h[0..100]);
            if prefix.is_empty() { n } else { format!("{prefix}/{n}") }
        };
        e.insert("name".into(), name.clone().into());
        e.insert(
            "type".into(),
            match typeflag {
                b'0' | 0 => "file",
                b'2' => "symlink",
                b'5' => "dir",
                b'g' => "pax_global",
                b'x' => "pax",
                b'1' => "hardlink",
                _ => "other",
            }
            .into(),
        );
        e.insert("mode".into(), format!("{:o}", octal(&h[100..108])?).into());
        e.insert("uid".into(), octal(&h[108..116])?.into());
        e.insert("gid".into(), octal(&h[116..124])?.into());
        e.insert("uname".into(), cstr(&h[265..297]).into());
        e.insert("gname".into(), cstr(&h[297..329]).into());
        e.insert("mtime".into(), iso(octal(&h[136..148])? as i64).into());
        e.insert("size".into(), size.into());
        e.insert("magic".into(), format!("{:?}", String::from_utf8_lossy(&h[257..265])).into());
        let link = cstr(&h[157..257]);
        if !link.is_empty() {
            e.insert("linkname".into(), link.into());
        }
        // A repository snapshot's loose objects: compared decompressed (zlib output differs).
        let loose = name.split('/').rev().nth(1).is_some_and(|d| d.len() == 2) && name.contains("objects/");
        let mut inflated = Vec::new();
        if loose && flate2::read::ZlibDecoder::new(body).read_to_end(&mut inflated).is_ok() {
            // The object's id whole (so it normalizes like any SHA).
            e.insert("name".into(), json!(format!("objects/{}", name.rsplit('/').take(2).collect::<Vec<_>>().into_iter().rev().collect::<String>())));
            e.insert("size".into(), json!("<zlib>"));
            // Commit and tag times are seconds since the epoch: a time like any other.
            static WHEN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?m)^((?:author|committer|tagger) .*> )\d+ ([+-]\d{4})$").unwrap());
            let inflated = match String::from_utf8(inflated.clone()) {
                Ok(t) => WHEN.replace_all(&t, "${1}<EPOCH> $2").into_owned().into_bytes(),
                Err(_) => inflated,
            };
            e.insert("inflated".into(), text(&inflated));
        } else if size > 0 {
            e.insert("content".into(), text(body));
        }
        entries.push(Value::Object(e));
        pos += 512 + size.div_ceil(512) * 512;
    }
    // Loose objects are stored by id, which differs where commit times do: list them by
    // content instead.
    let (mut objects, rest): (Vec<Value>, Vec<Value>) = entries.into_iter().partition(|e| e.get("inflated").is_some());
    objects.sort_by_key(|e| e["inflated"].to_string());
    let entries: Vec<Value> = rest.into_iter().chain(objects).collect();
    Some(json!({"entries": entries, "trailer_bytes": data.len() - pos}))
}

fn u16le(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32le(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// A zip archive from its central directory: entry attributes, times, extra fields and
/// contents, and the archive comment. The compression method is left out.
fn zip(b: &[u8]) -> Option<Value> {
    let eocd = (0..=b.len().checked_sub(22)?).rev().find(|&i| b[i..].starts_with(b"PK\x05\x06"))?;
    let count = u16le(b, eocd + 10)? as usize;
    let mut at = u32le(b, eocd + 16)? as usize;
    let comment_len = u16le(b, eocd + 20)? as usize;
    let comment = b.get(eocd + 22..eocd + 22 + comment_len)?;
    let mut entries = Vec::new();
    for _ in 0..count {
        if !b[at..].starts_with(b"PK\x01\x02") {
            return None;
        }
        let made_by = u16le(b, at + 4)?;
        let flags = u16le(b, at + 8)?;
        let method = u16le(b, at + 10)?;
        let time = u16le(b, at + 12)?;
        let date = u16le(b, at + 14)?;
        let csize = u32le(b, at + 20)? as usize;
        let usize_ = u32le(b, at + 24)? as usize;
        let nlen = u16le(b, at + 28)? as usize;
        let xlen = u16le(b, at + 30)? as usize;
        let clen = u16le(b, at + 32)? as usize;
        let internal = u16le(b, at + 36)?;
        let external = u32le(b, at + 38)?;
        let local = u32le(b, at + 42)? as usize;
        let name = b.get(at + 46..at + 46 + nlen)?;
        let extra = b.get(at + 46 + nlen..at + 46 + nlen + xlen)?;
        let ecomment = b.get(at + 46 + nlen + xlen..at + 46 + nlen + xlen + clen)?;
        at += 46 + nlen + xlen + clen;

        let lnlen = u16le(b, local + 26)? as usize;
        let lxlen = u16le(b, local + 28)? as usize;
        let lextra = b.get(local + 30 + lnlen..local + 30 + lnlen + lxlen)?;
        let start = local + 30 + lnlen + lxlen;
        let raw = b.get(start..start + csize)?;
        let data = match method {
            0 => raw.to_vec(),
            8 => {
                let mut out = Vec::new();
                flate2::read::DeflateDecoder::new(raw).read_to_end(&mut out).ok()?;
                out
            }
            _ => return None,
        };
        let mut e = Map::new();
        e.insert("name".into(), String::from_utf8_lossy(name).into_owned().into());
        e.insert("made_by".into(), format!("{:#06x}", made_by).into());
        e.insert("utf8_flag".into(), (flags & 0x0800 != 0).into());
        e.insert(
            "dos_time".into(),
            // Zip times have no zone (git writes UTC): shown as UTC, so they normalize like
            // other times.
            format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                1980 + (date >> 9),
                (date >> 5) & 0xf,
                date & 0x1f,
                time >> 11,
                (time >> 5) & 0x3f,
                (time & 0x1f) * 2
            )
            .into(),
        );
        e.insert("internal_attr".into(), internal.into());
        e.insert("external_attr".into(), format!("{:o}", external >> 16).into());
        e.insert("dos_attr".into(), (external & 0xffff).into());
        e.insert("extra".into(), extras(extra));
        e.insert("local_extra".into(), extras(lextra));
        if !ecomment.is_empty() {
            e.insert("comment".into(), text(ecomment));
        }
        e.insert("size".into(), usize_.into());
        if !data.is_empty() {
            e.insert("content".into(), text(&data));
        }
        entries.push(Value::Object(e));
    }
    Some(json!({"compression": "zip", "zip": {"comment": text(comment), "entries": entries}}))
}

/// Zip extra fields by id; the extended timestamp (`UT`) is decoded, others are kept as hex.
fn extras(x: &[u8]) -> Value {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 4 <= x.len() {
        let id = u16::from_le_bytes([x[i], x[i + 1]]);
        let len = u16::from_le_bytes([x[i + 2], x[i + 3]]) as usize;
        let Some(d) = x.get(i + 4..i + 4 + len) else { break };
        if id == 0x5455 && !d.is_empty() {
            let times: Vec<Value> = d[1..]
                .chunks(4)
                .filter(|c| c.len() == 4)
                .map(|c| iso(i32::from_le_bytes(c.try_into().unwrap()) as i64).into())
                .collect();
            out.push(json!({"id": "UT", "flags": d[0], "times": times}));
        } else {
            let hex: String = d.iter().map(|b| format!("{b:02x}")).collect();
            out.push(json!({"id": format!("{id:#06x}"), "data": hex}));
        }
        i += 4 + len;
    }
    Value::Array(out)
}

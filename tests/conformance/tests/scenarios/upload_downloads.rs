//! Downloading Markdown uploads the way a browser does (`/-/project/:id/uploads/:secret/:name`):
//! who may (a session counts, a token doesn't), the content type and disposition GitLab picks
//! from the name and the first bytes, and the paths that don't serve uploads.

use labrat_conformance::{Res, Scenario};
use reqwest::Method;
use serde_json::json;

const POST: Method = Method::POST;
const DELETE: Method = Method::DELETE;

const PASSWORD: &str = "Password-123-labrat";

/// A 1x1 PNG.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\rIDATx\x9cc\x00\x01\x00\x00\x05\x00\x01\r\n-\xb4\x00\x00\x00\x00IEND\xaeB`\x82";
const PDF: &[u8] = b"%PDF-1.4\n";
const SVG: &[u8] = b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>";
const MP4: &[u8] = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom";
const MP3: &[u8] = b"ID3\x03\x00\x00\x00\x00\x00\x00";
const BIN: &[u8] = b"\x00\x01\x02\x03\x04\x05";

async fn user(s: &mut Scenario, admin: &str, base: &str) -> (i64, String, String) {
    let username = s.name(base);
    let id = s
        .step(base, POST, "/users", Some(admin), json!({"username": username, "name": base, "email": format!("{username}@example.com"), "password": PASSWORD, "skip_confirmation": true}), "user")
        .await
        .id();
    let token = s.step(&format!("{base} token"), POST, &format!("/users/{id}/personal_access_tokens"), Some(admin), json!({"name": "t", "scopes": ["api"]}), "token").await;
    (id, username, token.get("token").as_str().unwrap().to_string())
}

async fn upload(s: &mut Scenario, label: &str, pid: i64, token: &str, filename: &str, data: &[u8]) -> Res {
    s.step_upload(label, &format!("/projects/{pid}/uploads"), Some(token), "file", filename, "application/octet-stream", data, "upload").await
}

fn full_path(r: &Res) -> String {
    r.get("full_path").as_str().unwrap_or_default().to_string()
}

#[tokio::test]
async fn upload_downloads() {
    let mut s = Scenario::new("upload_downloads").await;
    let admin = s.admin();
    let gpath = s.name("dl");
    let g = s.step("group", POST, "/groups", Some(&admin), json!({"name": gpath, "path": gpath, "visibility": "public"}), "namespace").await;
    let (mia, mia_login, mia_t) = user(&mut s, &admin, "mia").await;
    let (_, eve_login, _) = user(&mut s, &admin, "eve").await;
    let mut projects = vec![];
    for vis in ["private", "internal", "public"] {
        let p = s.step(&format!("{vis} project"), POST, "/projects", Some(&admin), json!({"name": vis, "namespace_id": g.id(), "visibility": vis}), "project").await;
        s.step(&format!("mia joins {vis}"), POST, &format!("/projects/{}/members", p.id()), Some(&admin), json!({"user_id": mia, "access_level": 40}), "user").await;
        projects.push((vis, p.id(), p.get("path_with_namespace").as_str().unwrap_or_default().to_string()));
    }
    s.settle().await;
    let mia_s = s.web_sign_in(&mia_login, PASSWORD).await;
    let eve_s = s.web_sign_in(&eve_login, PASSWORD).await;

    // Who can download: a member's and a non-member's session, nobody, and a token (ignored).
    for (vis, pid, ppath) in projects.clone() {
        for (kind, name, data) in [("image", "shot.png", PNG), ("text", "notes.txt", b"hello\n".as_slice())] {
            let up = upload(&mut s, &format!("{vis} {kind}"), pid, &mia_t, name, data).await;
            let fp = full_path(&up);
            s.step_download(&format!("{vis} {kind} as member"), &fp, Some(&mia_s), false).await;
            s.step_download(&format!("{vis} {kind} as non-member"), &fp, Some(&eve_s), false).await;
            s.step_download(&format!("{vis} {kind} anonymously"), &fp, None, false).await;
            s.step_download_token(&format!("{vis} {kind} with a token"), &fp, &mia_t).await;
            // The project-path and bare links (older uploads only).
            let url = up.get("url").as_str().unwrap_or_default().to_string();
            for (who, session) in [("member", Some(mia_s.as_str())), ("anonymously", None)] {
                s.step_download(&format!("{vis} {kind} by project path {who}"), &format!("/{ppath}{url}"), session, false).await;
                s.step_download(&format!("{vis} {kind} by bare path {who}"), &url, session, false).await;
            }
        }
    }

    // How a file is served: by name (Rails) and by its first bytes (Workhorse).
    let (_, pid, _) = projects[0].clone();
    let cases: &[(&str, &[u8])] = &[
        ("real.png", PNG),
        ("upper.PNG", PNG),
        ("image-named.txt", PNG),
        ("image-named.dat", PNG),
        ("noext", PNG),
        ("text-named.png", b"not an image"),
        ("empty.png", b""),
        ("binary.png", BIN),
        ("doc.pdf", PDF),
        ("pdf-named.png", PDF),
        ("vector.svg", SVG),
        ("vector-named.png", SVG),
        ("clip.mp4", MP4),
        ("clip-named.mp3", MP4),
        ("song.mp3", MP3),
        ("page.html", b"<!DOCTYPE html><p>x</p>"),
        ("page-named.png", b"<html><body>x</body></html>"),
        ("xml-named.png", b"<?xml version=\"1.0\"?><a/>"),
        ("unclosed-tag.png", b"<html"),
        ("script.js", b"alert(1)"),
        ("data.json", b"{\"a\":1}"),
        ("zażółć.png", PNG),
        ("日本語 notes.txt", b"hi"),
        ("a b!#$&'()+,;=@[]^`{}~é.txt", b"hi"),
    ];
    let mut paths = vec![];
    for (name, data) in cases {
        let up = upload(&mut s, &format!("upload {name}"), pid, &mia_t, name, data).await;
        let fp = full_path(&up);
        s.step_download(&format!("download {name}"), &fp, Some(&mia_s), false).await;
        paths.push(fp);
    }
    for name in ["real.png", "image-named.txt", "vector.svg", "doc.pdf", "noext", "script.js"] {
        let at = cases.iter().position(|(n, _)| *n == name).unwrap();
        s.step_download(&format!("head {name}"), &paths[at].clone(), Some(&mia_s), true).await;
    }

    // Paths that serve nothing.
    let fp = paths[0].clone();
    let (dir, file) = fp.rsplit_once('/').unwrap();
    let secret = dir.rsplit('/').next().unwrap().to_string();
    let errors = [
        ("other name", format!("{dir}/other.png")),
        ("name in another case", format!("{dir}/REAL.PNG")),
        ("unknown secret", format!("/-/project/{pid}/uploads/00000000000000000000000000000000/{file}")),
        ("short secret", format!("/-/project/{pid}/uploads/abc/{file}")),
        ("unknown project", format!("/-/project/0/uploads/{secret}/{file}")),
        ("project path instead of id", format!("/-/project/{}/uploads/{secret}/{file}", projects[0].2)),
        ("no file name", format!("{dir}/")),
        ("trailing slash", format!("{fp}/")),
        ("encoded dot", format!("{dir}/real%2Epng")),
        ("traversal", format!("{dir}/..%2F{file}")),
        ("backslash traversal", format!("{dir}/..%5C{file}")),
        ("group route", format!("/-/group/0/uploads/{secret}/{file}")),
        ("missing json", format!("{dir}/other.json")),
        ("missing html", format!("{dir}/other.html")),
        ("missing without extension", format!("{dir}/other")),
        ("missing markdown", format!("{dir}/other.md")),
    ];
    for (label, path) in errors {
        s.step_download(label, &path, Some(&mia_s), false).await;
    }
    s.step_download("head of a missing file", &format!("{dir}/other.png"), Some(&mia_s), true).await;

    let up = upload(&mut s, "upload to delete", pid, &mia_t, "gone.txt", b"bye").await;
    let fp = full_path(&up);
    s.step("delete", DELETE, &format!("/projects/{pid}/uploads/{}", up.id()), Some(&mia_t), json!(null), "upload").await;
    s.step_download("deleted", &fp, Some(&mia_s), false).await;
    s.finish();
}

//! Repository files as a browser loads them (`/<project>/-/raw/<ref>/<path>`), which is how
//! images and videos in Markdown that point at repository files show: who may (a session
//! counts, tokens don't), the content type and disposition GitLab picks, refs and paths.

use labrat_conformance::Scenario;
use labrat_conformance::oauth::PASSWORD;
use reqwest::Method;
use serde_json::json;

const POST: Method = Method::POST;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\rIDATx\x9cc\x00\x01\x00\x00\x05\x00\x01\r\n-\xb4\x00\x00\x00\x00IEND\xaeB`\x82";
const GIF: &[u8] = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff!\xf9\x04\x01\x00\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02D\x01\x00;";
const JPG: &[u8] = b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xff\xd9";
const MP4: &[u8] = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom\x00\x00\x00\x08free";
const WEBM: &[u8] = b"\x1a\x45\xdf\xa3\x9f\x42\x86\x81\x01\x42\xf7\x81\x01\x42\xf2\x81\x04\x42\xf3\x81\x08\x42\x82\x84webm";
const MP3: &[u8] = b"ID3\x03\x00\x00\x00\x00\x00\x00";
const PDF: &[u8] = b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n";
const SVG: &[u8] = b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"1\" height=\"1\"/>";
const BIN: &[u8] = b"\x00\x01\x02\x03\x04\x05\xff\xfe";

fn b64(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}

#[tokio::test]
async fn raw_downloads() {
    let mut s = Scenario::new("raw_downloads").await;
    let admin = s.admin();
    let (mia, mia_login, mia_t) = s.oauth_user("mia", false).await;
    let (_, eve_login, _) = s.oauth_user("eve", false).await;
    let gpath = s.name("raw");
    let g = s.step("group", POST, "/groups", Some(&admin), json!({"name": gpath, "path": gpath, "visibility": "public"}), "namespace").await;
    let files: Vec<(&str, &[u8])> = vec![
        ("img/shot.png", PNG),
        ("img/anim.gif", GIF),
        ("img/photo.jpg", JPG),
        ("img/upper.PNG", PNG),
        ("img/vector.svg", SVG),
        ("img/png-named.txt", PNG),
        ("img/text-named.png", b"not an image\n"),
        ("media/clip.mp4", MP4),
        ("media/clip.webm", WEBM),
        ("media/song.mp3", MP3),
        ("media/mp4-named.mov", MP4),
        ("docs/manual.pdf", PDF),
        ("docs/page.html", b"<!DOCTYPE html><p>x</p>\n"),
        ("docs/data.json", b"{\"a\": 1}\n"),
        ("docs/script.js", b"alert(1)\n"),
        ("docs/notes.md", b"# Notes\n\n![shot](../img/shot.png)\n"),
        ("docs/plain.txt", b"hello\n"),
        ("docs/blob.bin", BIN),
        ("docs/noext", b"plain words\n"),
        ("docs/empty.png", b""),
        ("a dir/zażółć ünï.png", PNG),
    ];
    let mut projects = vec![];
    for vis in ["private", "internal", "public"] {
        let p = s.step(&format!("{vis} project"), POST, "/projects", Some(&admin), json!({"name": vis, "namespace_id": g.id(), "visibility": vis, "initialize_with_readme": true}), "project").await;
        let pid = p.id();
        s.step(&format!("mia joins {vis}"), POST, &format!("/projects/{pid}/members"), Some(&admin), json!({"user_id": mia, "access_level": 30}), "user").await;
        projects.push((vis, pid, p.get("path_with_namespace").as_str().unwrap_or_default().to_string()));
    }
    s.settle().await;
    let (_, pid, ppath) = projects[0].clone();
    let actions: Vec<serde_json::Value> = files.iter().map(|(path, data)| json!({"action": "create", "file_path": path, "content": b64(data), "encoding": "base64"})).collect();
    let c = s.step("commit media", POST, &format!("/projects/{pid}/repository/commits"), Some(&admin), json!({"branch": "main", "commit_message": "Add media", "actions": actions}), "commit").await;
    let sha = c.get("id").as_str().unwrap_or_default().to_string();
    s.step("branch with a slash", POST, &format!("/projects/{pid}/repository/branches"), Some(&admin), json!({"branch": "feature/media", "ref": "main"}), "branch").await;
    s.step("tag", POST, &format!("/projects/{pid}/repository/tags"), Some(&admin), json!({"tag_name": "v1.0", "ref": "main"}), "tag").await;
    s.step("branch named like a dir", POST, &format!("/projects/{pid}/repository/branches"), Some(&admin), json!({"branch": "img", "ref": "main"}), "branch").await;
    for (vis, opid, _) in projects.iter().skip(1) {
        s.step(&format!("{vis} image"), POST, &format!("/projects/{opid}/repository/commits"), Some(&admin), json!({"branch": "main", "commit_message": "Add image", "actions": [{"action": "create", "file_path": "img/shot.png", "content": b64(PNG), "encoding": "base64"}]}), "commit").await;
    }
    s.settle().await;
    let mia_s = s.web_sign_in(&mia_login, PASSWORD).await;
    let eve_s = s.web_sign_in(&eve_login, PASSWORD).await;

    // Who may load a file.
    for (vis, _, path) in projects.clone() {
        let url = format!("/{path}/-/raw/main/img/shot.png");
        s.step_download(&format!("{vis}: member"), &url, Some(&mia_s), false).await;
        s.step_download(&format!("{vis}: non-member"), &url, Some(&eve_s), false).await;
        s.step_download(&format!("{vis}: anonymous"), &url, None, false).await;
        s.step_download_token(&format!("{vis}: token header"), &url, &mia_t).await;
        s.step_download(&format!("{vis}: token param"), &format!("{url}?private_token={mia_t}"), None, false).await;
    }

    // How each file is served.
    for (path, _) in &files {
        let enc = path.replace(' ', "%20");
        s.step_download(&format!("raw {path}"), &format!("/{ppath}/-/raw/main/{enc}"), Some(&mia_s), false).await;
    }
    for path in ["img/shot.png", "media/clip.mp4", "docs/plain.txt", "docs/page.html", "img/vector.svg"] {
        s.step_download(&format!("download {path}"), &format!("/{ppath}/-/raw/main/{path}?inline=false"), Some(&mia_s), false).await;
        s.step_download(&format!("head {path}"), &format!("/{ppath}/-/raw/main/{path}"), Some(&mia_s), true).await;
    }

    // Refs and paths.
    let short = sha[..8].to_string();
    for (label, url) in [
        ("branch with a slash", format!("/{ppath}/-/raw/feature/media/img/shot.png")),
        ("tag", format!("/{ppath}/-/raw/v1.0/img/shot.png")),
        ("full sha", format!("/{ppath}/-/raw/{sha}/img/shot.png")),
        ("short sha", format!("/{ppath}/-/raw/{short}/img/shot.png")),
        ("branch named like a dir", format!("/{ppath}/-/raw/img/shot.png")),
        ("unknown ref", format!("/{ppath}/-/raw/nope/img/shot.png")),
        ("missing file", format!("/{ppath}/-/raw/main/img/nope.png")),
        ("directory", format!("/{ppath}/-/raw/main/img")),
        ("ref only", format!("/{ppath}/-/raw/main")),
        ("README", format!("/{ppath}/-/raw/main/README.md")),
        ("dot segments", format!("/{ppath}/-/raw/main/docs/../img/shot.png")),
        ("encoded slash", format!("/{ppath}/-/raw/main/img%2Fshot.png")),
        ("unknown project", format!("/{gpath}/nope/-/raw/main/img/shot.png")),
        ("project by id", format!("/projects/{pid}/-/raw/main/img/shot.png")),
    ] {
        s.step_download(label, &url, Some(&mia_s), false).await;
    }
    s.finish();
}

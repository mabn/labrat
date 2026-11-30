//! How GitLab serves an uploaded file to a browser: Rails picks the disposition from the file
//! name (`UploadsActions#show`, `SendFileUpload`) and Workhorse then sniffs the first bytes and
//! settles the content type and disposition.
//!
//! The rules below were probed on the reference instance (see the `upload_downloads`
//! conformance scenario).

use regex::Regex;
use std::sync::LazyLock;

/// `CarrierWave::SanitizedFile`: everything but `[[:word:]]`, `.`, `-` and `+` becomes `_`.
pub fn sanitize_filename(name: &str) -> String {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\p{L}\p{M}\p{Nd}\p{Pc}.\-+]").unwrap());
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let mut out = RE.replace_all(base, "_").into_owned();
    if !out.is_empty() && out.chars().all(|c| c == '.') {
        out.insert(0, '_');
    }
    if out.is_empty() {
        out = "unnamed".into();
    }
    out
}

fn extension(name: &str) -> String {
    name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default()
}

/// `Gitlab::FileTypeDetection#embeddable?` or `#pdf?`: Rails serves these `inline`.
fn rails_inline(name: &str) -> bool {
    matches!(
        extension(name).as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "tiff" | "ico" | "webp" | "mp4" | "m4v" | "mov" | "webm" | "ogv" | "mp3" | "oga" | "ogg" | "spx" | "wav" | "pdf"
    )
}

/// The content type Rails gives by extension. Workhorse doesn't sniff a `HEAD` response, so
/// this is what `HEAD` answers.
pub fn rails_content_type(name: &str) -> &'static str {
    match extension(name).as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "tiff" | "tif" => "image/tiff",
        "ico" => "image/x-icon",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "mp4" | "m4v" | "mov" => "video/mp4",
        "ogv" => "video/ogg",
        "webm" => "video/webm",
        "mpeg" => "video/mpeg",
        "mp3" => "audio/mpeg",
        "oga" | "ogg" | "spx" => "audio/ogg",
        "aac" => "audio/aac",
        "pdf" => "application/pdf",
        "txt" | "js" | "diff" | "patch" => "text/plain",
        "html" | "xhtml" | "md" => "text/html",
        "css" => "text/css",
        "csv" => "text/csv",
        "ics" => "text/calendar",
        "vcf" => "text/vcard",
        "vtt" => "text/vtt",
        "json" => "application/json",
        "xml" => "application/xml",
        "yml" | "yaml" => "application/x-yaml",
        "atom" => "application/atom+xml",
        "rss" => "application/rss+xml",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        _ => "application/octet-stream",
    }
}

/// Workhorse's check for SVG content (it is never served inline).
fn is_svg(data: &[u8]) -> bool {
    static COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").unwrap());
    static SVG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)\A\s*(?:<\?xml[^>]*>\s*)?(?:<!doctype svg[^>]*>\s*)?<svg[^>]*>").unwrap());
    let text = String::from_utf8_lossy(&data[..data.len().min(512)]);
    let text = COMMENT.replace_all(&text, "");
    SVG.is_match(&text)
}

/// Go's `http.DetectContentType` (which Workhorse uses), reduced to the types that matter here:
/// everything it doesn't serve inline ends up as `application/octet-stream` anyway.
fn detect(data: &[u8]) -> &'static str {
    let data = &data[..data.len().min(512)];
    let ws = |b: &u8| matches!(b, b'\t' | b'\n' | 0x0c | b'\r' | b' ');
    let trimmed = &data[data.iter().position(|b| !ws(b)).unwrap_or(data.len())..];
    const HTML: &[&[u8]] = &[
        b"<!DOCTYPE HTML", b"<HTML", b"<HEAD", b"<SCRIPT", b"<IFRAME", b"<H1", b"<DIV", b"<FONT", b"<TABLE", b"<A", b"<STYLE", b"<TITLE", b"<B", b"<BODY",
        b"<BR", b"<P", b"<!--",
    ];
    for sig in HTML {
        if trimmed.len() > sig.len() && trimmed[..sig.len()].eq_ignore_ascii_case(sig) && matches!(trimmed[sig.len()], b' ' | b'>') {
            return "text/html";
        }
    }
    if trimmed.starts_with(b"<?xml") {
        return "text/xml";
    }
    let at = |off: usize, sig: &[u8]| data.len() >= off + sig.len() && &data[off..off + sig.len()] == sig;
    let riff = |kind: &[u8]| at(0, b"RIFF") && at(8, kind);
    if at(0, b"%PDF-") {
        return "application/pdf";
    }
    if at(0, b"\xEF\xBB\xBF") || at(0, b"\xFE\xFF") || at(0, b"\xFF\xFE") {
        return "text/plain";
    }
    if at(0, b"\x00\x00\x01\x00") || at(0, b"\x00\x00\x02\x00") {
        return "image/x-icon";
    }
    if at(0, b"BM") {
        return "image/bmp";
    }
    if at(0, b"GIF87a") || at(0, b"GIF89a") {
        return "image/gif";
    }
    if riff(b"WEBPVP") {
        return "image/webp";
    }
    if at(0, b"\x89PNG\r\n\x1a\n") {
        return "image/png";
    }
    if at(0, b"\xFF\xD8\xFF") {
        return "image/jpeg";
    }
    if riff(b"AVI ") {
        return "video/avi";
    }
    if is_mp4(data) {
        return "video/mp4";
    }
    if at(0, b"\x1A\x45\xDF\xA3") {
        return "video/webm";
    }
    let binary = |b: &u8| matches!(b, 0x00..=0x08 | 0x0B | 0x0E..=0x1A | 0x1C..=0x1F);
    if data.iter().any(binary) { "application/octet-stream" } else { "text/plain" }
}

fn is_mp4(data: &[u8]) -> bool {
    if data.len() < 12 {
        return false;
    }
    let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if data.len() < size || !size.is_multiple_of(4) || &data[4..8] != b"ftyp" {
        return false;
    }
    (8..size).step_by(4).any(|st| st != 12 && data.get(st..st + 3) == Some(b"mp4"))
}

/// The `Content-Type` and `Content-Disposition` of a `GET`. Content sniffed as HTML or XML is
/// shown as plain text named `blob`, so a browser won't save it under the upload's name.
pub fn served_as(name: &str, data: &[u8]) -> (&'static str, String) {
    if is_svg(data) {
        return ("image/svg+xml", content_disposition("attachment", name));
    }
    let detected = detect(data);
    if rails_inline(name) {
        if detected == "text/html" || detected == "text/xml" {
            return ("text/plain; charset=utf-8", "inline; filename=blob".into());
        }
        if detected.starts_with("text/") {
            return ("text/plain; charset=utf-8", content_disposition("inline", name));
        }
        if detected.starts_with("image/") || detected.starts_with("video/") || detected == "application/pdf" {
            return (detected, content_disposition("inline", name));
        }
    }
    ("application/octet-stream", content_disposition("attachment", name))
}

/// How a repository file is served at `/-/raw/` (`WorkhorseHelper#send_git_blob`): Rails
/// says `inline` (or, for `?inline=false`, an attachment with the file name) and Workhorse
/// picks the type from the first bytes, as for uploads.
pub fn raw_served_as(name: &str, data: &[u8], inline: bool) -> (&'static str, String) {
    if !inline {
        let disp = content_disposition("attachment", name);
        return (if is_svg(data) { "image/svg+xml" } else { "application/octet-stream" }, disp);
    }
    if is_svg(data) {
        return ("image/svg+xml", "attachment".into());
    }
    let detected = detect(data);
    if detected == "text/html" || detected == "text/xml" {
        return ("text/plain; charset=utf-8", "inline; filename=blob".into());
    }
    if detected.starts_with("text/") {
        return ("text/plain; charset=utf-8", "inline".into());
    }
    if detected.starts_with("image/") || detected.starts_with("video/") || detected == "application/pdf" {
        return (detected, "inline".into());
    }
    ("application/octet-stream", "attachment".into())
}

/// A repository file through the API (`GET .../files/:path/raw`): Rails says `inline` with the
/// file's name and Workhorse settles type and disposition from the content.
pub fn api_raw_served_as(name: &str, data: &[u8]) -> (&'static str, String) {
    if data.is_empty() {
        return ("text/plain", content_disposition("inline", name));
    }
    if is_svg(data) {
        return ("image/svg+xml", content_disposition("attachment", name));
    }
    let detected = detect(data);
    if detected == "text/html" || detected == "text/xml" {
        return ("text/plain; charset=utf-8", "inline; filename=blob".into());
    }
    if detected.starts_with("text/") {
        return ("text/plain; charset=utf-8", content_disposition("inline", name));
    }
    if detected.starts_with("image/") || detected.starts_with("video/") || detected == "application/pdf" {
        return (detected, content_disposition("inline", name));
    }
    ("application/octet-stream", content_disposition("attachment", name))
}

/// The `Cache-Control` of GitLab's 404 for a missing upload: Rails formats (lowercase
/// extensions it knows, html aside) get `no-store` too.
pub fn not_found_cache_control(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or_default();
    let known = !ext.is_empty() && ext == ext.to_ascii_lowercase() && rails_content_type(name) != "application/octet-stream";
    if known && !matches!(ext, "html" | "xhtml" | "json") { "no-cache, no-store, max-age=0, must-revalidate" } else { "no-cache" }
}

/// The disposition Rails sends for a `HEAD` (no sniffing).
pub fn rails_disposition(name: &str) -> &'static str {
    if rails_inline(name) { "inline" } else { "attachment" }
}

/// `ActionDispatch::Http::ContentDisposition.format`.
pub fn content_disposition(disposition: &str, filename: &str) -> String {
    let ascii: String = filename.chars().map(transliterate).collect();
    let traditional = |c: char| c.is_ascii_alphanumeric() || " !#$+.^_`|~-".contains(c);
    let rfc5987 = |c: char| c.is_ascii_alphanumeric() || "!#$&+.^_`|~-".contains(c);
    format!("{disposition}; filename=\"{}\"; filename*=UTF-8''{}", escape(&ascii, traditional), escape(filename, rfc5987))
}

fn escape(s: &str, keep: impl Fn(char) -> bool) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if keep(c) {
            out.push(c);
        } else {
            let mut buf = [0; 4];
            for b in c.encode_utf8(&mut buf).bytes() {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

/// `I18n.transliterate` with its default approximations; anything else becomes `?`.
fn transliterate(c: char) -> String {
    if c.is_ascii() {
        return c.to_string();
    }
    let s = match c {
        'À'..='Å' | 'Ā' | 'Ă' | 'Ą' => "A",
        'à'..='å' | 'ā' | 'ă' | 'ą' => "a",
        'Æ' => "AE",
        'æ' => "ae",
        'Ç' | 'Ć' | 'Ĉ' | 'Ċ' | 'Č' => "C",
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'È'..='Ë' | 'Ē' | 'Ĕ' | 'Ė' | 'Ę' | 'Ě' => "E",
        'è'..='ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => "e",
        'Ì'..='Ï' | 'Ĩ' | 'Ī' | 'Ĭ' | 'Į' | 'İ' => "I",
        'ì'..='ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => "i",
        'Ð' | 'Ď' | 'Đ' => "D",
        'ð' | 'ď' | 'đ' => "d",
        'Ñ' | 'Ń' | 'Ņ' | 'Ň' => "N",
        'ñ' | 'ń' | 'ņ' | 'ň' => "n",
        'Ò'..='Ö' | 'Ø' | 'Ō' | 'Ŏ' | 'Ő' => "O",
        'ò'..='ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => "o",
        '×' => "x",
        'Ù'..='Ü' | 'Ũ' | 'Ū' | 'Ŭ' | 'Ů' | 'Ű' | 'Ų' => "U",
        'ù'..='ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => "u",
        'Ý' | 'Ŷ' | 'Ÿ' => "Y",
        'ý' | 'ÿ' | 'ŷ' => "y",
        'Þ' => "Th",
        'þ' => "th",
        'ß' => "ss",
        'ẞ' => "SS",
        'Ĝ' | 'Ğ' | 'Ġ' | 'Ģ' => "G",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => "g",
        'Ĥ' | 'Ħ' => "H",
        'ĥ' | 'ħ' => "h",
        'Ĳ' => "IJ",
        'ĳ' => "ij",
        'Ĵ' => "J",
        'ĵ' => "j",
        'Ķ' => "K",
        'ķ' | 'ĸ' => "k",
        'Ĺ' | 'Ļ' | 'Ľ' | 'Ŀ' | 'Ł' => "L",
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
        'ŉ' => "'n",
        'Ŋ' => "NG",
        'ŋ' => "ng",
        'Œ' => "OE",
        'œ' => "oe",
        'Ŕ' | 'Ŗ' | 'Ř' => "R",
        'ŕ' | 'ŗ' | 'ř' => "r",
        'Ś' | 'Ŝ' | 'Ş' | 'Š' => "S",
        'ś' | 'ŝ' | 'ş' | 'š' => "s",
        'Ţ' | 'Ť' | 'Ŧ' => "T",
        'ţ' | 'ť' | 'ŧ' => "t",
        'Ŵ' => "W",
        'ŵ' => "w",
        'Ź' | 'Ż' | 'Ž' => "Z",
        'ź' | 'ż' | 'ž' => "z",
        _ => "?",
    };
    s.to_string()
}

/// `Gitlab::PathTraversal.path_traversal?` on a decoded file name.
pub fn path_traversal(name: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A\.{1,2}\z|\A\.\.[/\\]|[/\\]\.\.\z|[/\\]\.\.[/\\]|\n").unwrap());
    RE.is_match(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_like_carrierwave() {
        assert_eq!(sanitize_filename("my image (1).png"), "my_image__1_.png");
        assert_eq!(sanitize_filename("zażółć.txt"), "zażółć.txt");
        assert_eq!(sanitize_filename("a b!#$&'()+,;=@[]^`{}~é.txt"), "a_b_______+___________é.txt");
        assert_eq!(sanitize_filename("ẞǅα€.txt"), "ẞǅα_.txt");
        assert_eq!(sanitize_filename("٣٤x\u{300}.txt"), "٣٤x\u{300}.txt");
    }

    #[test]
    fn dispositions_match_rails() {
        assert_eq!(content_disposition("inline", "f.png"), "inline; filename=\"f.png\"; filename*=UTF-8''f.png");
        assert_eq!(
            content_disposition("attachment", "zażółć.txt"),
            "attachment; filename=\"zazolc.txt\"; filename*=UTF-8''za%C5%BC%C3%B3%C5%82%C4%87.txt"
        );
        assert_eq!(content_disposition("attachment", "日本語.txt"), "attachment; filename=\"%3F%3F%3F.txt\"; filename*=UTF-8''%E6%97%A5%E6%9C%AC%E8%AA%9E.txt");
        let a: String = "ŃńŅņŇňŉŊŋŌōŎŏŐőŒœŔŕŖŗŘřŚśŜŝŞşŠšŢţŤťŦŧŨũŪūŬŭŮůŰűŲųŴŵŶŷŸŹźŻżŽžſ".chars().map(transliterate).collect();
        assert_eq!(a, "NnNnNn'nNGngOoOoOoOEoeRrRrRrSsSsSsSsTtTtTtUuUuUuUuUuUuWwYyYZzZzZz?");
        let b: String = "ĀāĂăĄąĆćĈĉĊċČčĎďĐđĒēĔĕĖėĘęĚěĜĝĞğĠġĢģĤĥĦħĨĩĪīĬĭĮįİıĲĳĴĵĶķĸĹĺĻļĽľĿŀŁł".chars().map(transliterate).collect();
        assert_eq!(b, "AaAaAaCcCcCcCcDdDdEeEeEeEeEeGgGgGgGgHhHhIiIiIiIiIiIJijJjKkkLlLlLlLlLl");
        let c: String = "ÀÁÂÃÄÅÆÇÈÉÊËÌÍÎÏÐÑÒÓÔÕÖØÙÚÛÜÝÞßàáâãäåæçèéêëìíîïðñòóôõöøùúûüýþÿ".chars().map(transliterate).collect();
        assert_eq!(c, "AAAAAAAECEEEEIIIIDNOOOOOOUUUUYThssaaaaaaaeceeeeiiiidnoooooouuuuythy");
    }

    #[test]
    fn sniffs_like_workhorse() {
        let short = |(t, d): (&'static str, String)| (t, d.split(';').next().unwrap().to_string());
        let served_as = |n: &str, d: &[u8]| -> (&'static str, String) { short(served_as(n, d)) };
        let s = |t: &'static str, d: &str| (t, d.to_string());
        assert_eq!(served_as("f.png", b"\x89PNG\r\n\x1a\n\0\0"), s("image/png", "inline"));
        assert_eq!(served_as("f.txt", b"\x89PNG\r\n\x1a\n\0\0"), s("application/octet-stream", "attachment"));
        assert_eq!(served_as("f.png", b"PNGDATA"), s("text/plain; charset=utf-8", "inline"));
        assert_eq!(served_as("f.png", b""), s("text/plain; charset=utf-8", "inline"));
        assert_eq!(served_as("f.txt", b"hello\n"), s("application/octet-stream", "attachment"));
        assert_eq!(served_as("f.png", b"<svg xmlns=\"x\"/>"), s("image/svg+xml", "attachment"));
        assert_eq!(served_as("f.mp3", b"ID3\x03\0\0\0"), s("application/octet-stream", "attachment"));
        assert_eq!(served_as("f.mp3", b"\0\0\0\x18ftypmp42\0\0\0\0\0\0\0\0\0\0\0\0"), s("video/mp4", "inline"));
        assert_eq!(served_as("f.pdf", b"%PDF-1.4\n"), s("application/pdf", "inline"));
        assert_eq!(served_as("f.png", &[0u8, 1, 2, 3]), s("application/octet-stream", "attachment"));
    }

    #[test]
    fn html_is_shown_as_a_blob() {
        assert_eq!(super::served_as("f.png", b"<p>hi").1, "inline; filename=blob");
        assert_eq!(super::served_as("f.png", b"<?xml version=\"1.0\"?><a/>").1, "inline; filename=blob");
        assert_eq!(super::served_as("f.png", b"<html").1, "inline; filename=\"f.png\"; filename*=UTF-8''f.png");
        assert_eq!(super::served_as("f.txt", b"<p>hi").1, "attachment; filename=\"f.txt\"; filename*=UTF-8''f.txt");
    }

    #[test]
    fn traversal() {
        assert!(path_traversal("../f.txt"));
        assert!(path_traversal("..\\f.txt"));
        assert!(path_traversal(".."));
        assert!(!path_traversal("a..b.txt"));
    }
}

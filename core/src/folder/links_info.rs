//! Attachment-link conversion and info-page rendering helpers.

use super::*;

/// `attach:<name>` of a note's Markdown -> a link relative to the note
/// (`../.smart-library/attachments/5c/99/<name>`); `rel`: the note's path in the library.
pub fn attach_to_links(content: &str, rel: &str) -> String {
    let up = "../".repeat(rel.matches('/').count());
    let mut out = content.to_string();
    for name in crate::attach::refs(content) {
        let shard = crate::attach::shard_of(&name).unwrap_or_default();
        out = out.replace(&format!("attach:{}", name), &format!("{}{}/attachments/{}{}", up, SIDECAR_DIR, shard, name));
    }
    out
}

/// `](<anything>.assets/<name>)` -> `](attach:<name>)` (a link to a picture of
/// a note, as `attach_to_links` writes it).
pub(super) fn links_to_attach(content: &str) -> String {
    const KEY: &str = ".assets/";
    let mut out = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(at) = rest.find(KEY) {
        let after = &rest[at + KEY.len()..];
        let end = after.find(|c: char| !(c.is_ascii_alphanumeric() || c == '.')).unwrap_or(after.len());
        let name = &after[..end];
        let start = rest[..at].rfind("](");
        let linked = start.filter(|&s| !rest[s + 2..at].contains([')', '\n', ' ', '<']));
        match linked {
            Some(s) if crate::attach::is_name(name) => {
                out.push_str(&rest[..s + 2]);
                out.push_str("attach:");
                out.push_str(name);
                rest = &after[end..];
            }
            _ => {
                out.push_str(&rest[..at + KEY.len()]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The Markdown of a note as the editor gets it: the links to its pictures
/// are `![](attach:<name>)`.
pub fn to_editor(content: &str) -> String {
    links_to_attach(&legacy_links_to_attach(content))
}

/// The links the first version wrote (`](../.smart-library/attachments/<name>)`).
pub(super) fn legacy_links_to_attach(content: &str) -> String {
    const KEY: &str = ".smart-library/attachments/";
    let mut out = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(at) = rest.find(KEY) {
        let before = &rest[..at];
        let mut after = &rest[at + KEY.len()..];
        // `5c/99/` (two folders of hex digits) may come first
        let hex2 = |s: &str| s.len() >= 3 && s.as_bytes()[2] == b'/' && s.as_bytes()[..2].iter().all(|b| b.is_ascii_hexdigit());
        let mut shard = "";
        if hex2(after) && hex2(&after[3..]) {
            shard = &after[..6];
            after = &after[6..];
        }
        let end = after.find(|c: char| !(c.is_ascii_alphanumeric() || c == '.')).unwrap_or(after.len());
        let name = &after[..end];
        let stem = before.trim_end_matches("../");
        if crate::attach::is_name(name) && stem.ends_with("](") {
            out.push_str(stem);
            out.push_str("attach:");
        } else {
            out.push_str(before);
            out.push_str(KEY);
            out.push_str(shard);
        }
        out.push_str(name);
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// The folders above a file and the file, as nodes that can carry properties.
pub(super) fn path_keys(rel: &str) -> Vec<(String, String)> {
    let mut keys = Vec::new();
    let mut cur = String::new();
    for part in rel.split('/') {
        if !cur.is_empty() {
            cur.push('/');
        }
        cur.push_str(part);
        keys.push((String::new(), cur.clone()));
    }
    keys
}

pub(super) fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// One `<p>` per non-empty line.
pub(super) fn plain_html(text: &str) -> String {
    let mut out = String::from("<html><body>");
    for line in text.lines() {
        let l = line.trim();
        if !l.is_empty() {
            out.push_str("<p>");
            out.push_str(&esc(l));
            out.push_str("</p>");
        }
    }
    out.push_str("</body></html>");
    out
}

/// Name, folders, type, size and date of a file, as a tiny article.
pub(super) fn info_html(path: &Path, rel: &str, name: &str, ext: &str) -> String {
    plain_html(&info_lines(path, rel, name, ext).join("\n"))
}

pub(super) fn info_lines(path: &Path, rel: &str, name: &str, ext: &str) -> Vec<String> {
    let meta = std::fs::metadata(path).ok();
    let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let date = meta
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| civil_date(d.as_secs() / 86400))
        .unwrap_or_default();
    let mut lines = vec![stem_of(name).to_string()];
    if let Some((dir, _)) = rel.rsplit_once('/') {
        lines.push(dir.replace('/', " / "));
    }
    lines.push(format!("类型 {}", ext));
    lines.push(format!("大小 {}", human_size(size)));
    if !date.is_empty() {
        lines.push(format!("修改日期 {}", date));
    }
    lines
}

pub(super) fn human_size(n: u64) -> String {
    const U: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < 3 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{} B", n) } else { format!("{:.1} {}", v, U[i]) }
}

/// Days since 1970-01-01 -> `YYYY-MM-DD` (proleptic Gregorian).
pub(super) fn civil_date(days: u64) -> String {
    let z = days as i64 + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{:04}-{:02}-{:02}", y, m, d)
}

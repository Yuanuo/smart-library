//! Export and import of knowledge libraries (backup, restore, sharing).
//!
//! An export package is a ZIP file:
//!
//! ```text
//! manifest.json        format, library, and the tree of nodes (titles, files)
//! docs/000001.md       one Markdown file per document (names are numbers,
//!                      so special characters in titles cannot hurt)
//! files/<path>         original files of a folder library (optional)
//! docs/000002.mm.json  the data of a mind map (its .md file is the outline)
//! docs/000003.wb.json  the scene of a whiteboard (its .md file lists the texts)
//! ```
//!
//! The documents of read-only libraries (CBETA, HTML articles, folders) are
//! converted from their rendered HTML to Markdown: notes, variant readings and
//! Sanskrit pairs become footnotes (`[^1]` … `[^1]: text`), which the notes
//! reader shows as hover notes again. Importing always makes an internal
//! (notes) library.

use crate::markup::{self, Element, Node};
use crate::notes::NotesStore;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::Path;
use crate::props::Dims;

/// A package is untrusted input: bound the manifest, each entry read into
/// memory, and the total extracted size so a zip bomb fails instead of
/// exhausting memory or disk.
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ENTRY_BYTES: u64 = 512 * 1024 * 1024;
const MAX_PACKAGE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

fn read_limited(mut reader: impl Read, limit: u64, what: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    reader
        .by_ref()
        .take(limit.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|e| format!("读取 {what} 失败：{e}"))?;
    if out.len() as u64 > limit {
        return Err(format!(
            "{what} 超过大小上限（{} MB）",
            limit / (1024 * 1024)
        ));
    }
    Ok(out)
}

pub const FORMAT: &str = "smart-library-export";
pub const DIR_FORMAT: &str = "smart-library-dir";

// ------------------------------------------------------------ HTML -> Markdown

#[derive(Default)]
struct Conv {
    out: String,
    notes: Vec<String>,
    /// old-format articles: pictures embedded as base64 and `note` marks are kept
    legacy: bool,
    pictures: Vec<(String, Vec<u8>)>,
}

fn has_class(e: &Element, c: &str) -> bool {
    e.attr("class").is_some_and(|v| v.split_whitespace().any(|t| t == c))
}

fn clean(s: &str) -> String {
    s.chars().filter(|c| !matches!(c, '\r' | '\n' | '\t')).collect()
}

impl Conv {
    fn push_block(&mut self, s: &str) {
        let s = s.trim();
        if !s.is_empty() {
            self.out.push_str(s);
            self.out.push_str("\n\n");
        }
    }

    fn note(&mut self, text: &str) -> String {
        let t = clean(text).trim().to_string();
        if t.is_empty() {
            return String::new();
        }
        self.notes.push(t);
        format!("[^{}]", self.notes.len())
    }

    /// A picture of a legacy article (`src="data:image/png;base64,…"`) kept as an attachment.
    fn picture(&mut self, e: &Element) -> Option<String> {
        if !self.legacy {
            return None;
        }
        let (mime, bytes) = data_uri(e.attr("src")?)?;
        let name = crate::attach::name_for(&bytes, &mime).ok()?;
        if !self.pictures.iter().any(|(n, _)| *n == name) {
            self.pictures.push((name.clone(), bytes));
        }
        Some(name)
    }

    fn inline(&mut self, e: &Element, out: &mut String) {
        for n in &e.children {
            match n {
                Node::Text(t) => out.push_str(&clean(t)),
                Node::Element(c) => self.inline_el(c, out),
            }
        }
    }

    fn inline_el(&mut self, e: &Element, out: &mut String) {
        match e.name.as_str() {
            "br" => out.push_str("  \n"),
            "img" => match self.picture(e) {
                Some(name) => out.push_str(&format!("\n![](attach:{})\n", name)),
                None => out.push_str("[图]"),
            },
            "a" if self.legacy && (e.attr("data-note").is_some() || e.attr("note").is_some()) => {
                let key = e.attr("data-note").or(e.attr("note")).unwrap_or("");
                self.inline(e, out);
                // "@1": the old program kept only the number of the note in the file
                let text = if key.starts_with('@') { format!("标注 {}", key) } else { key.to_string() };
                out.push_str(&self.note(&text));
            }
            "a" if self.legacy && e.attr("href").is_some_and(|h| h.starts_with("http://") || h.starts_with("https://")) => {
                let mut t = String::new();
                self.inline(e, &mut t);
                let t = t.replace(['[', ']'], "");
                let href = e.attr("href").unwrap_or("").replace(' ', "%20").replace(')', "%29");
                if t.trim().is_empty() {
                    out.push_str(&href);
                } else {
                    out.push_str(&format!("[{}]({})", t, href));
                }
            }
            "b" | "strong" => {
                out.push_str("**");
                self.inline(e, out);
                out.push_str("**");
            }
            "em" | "i" => {
                out.push('*');
                self.inline(e, out);
                out.push('*');
            }
            "a" if e.attr("data-src").is_some_and(|s| s.starts_with("smartlib://")) => {
                let mut t = String::new();
                self.inline(e, &mut t);
                let t = t.replace(['[', ']'], "");
                out.push_str(&format!("[{}]({})", t, e.attr("data-src").unwrap_or("").replace('*', "%2A")));
            }
            "span" => {
                if has_class(e, "lb") {
                    return;
                }
                if has_class(e, "note") {
                    // CBETA note: the CBETA text, the original note
                    let cb = e.elements().find(|c| has_class(c, "nb-cb")).map(|c| c.text());
                    let orig = e.elements().find(|c| has_class(c, "nb-orig")).map(|c| c.text());
                    let text = match (cb.filter(|t| !t.is_empty()), orig.filter(|t| !t.is_empty())) {
                        (Some(c), Some(o)) => format!("CBETA：{}　原编注：{}", c, o),
                        (Some(c), None) => format!("CBETA：{}", c),
                        (None, Some(o)) => format!("原编注：{}", o),
                        (None, None) => String::new(),
                    };
                    out.push_str(&self.note(&text));
                } else if has_class(e, "fn") {
                    out.push_str(&self.note(e.attr("data-fn").unwrap_or("")));
                } else if has_class(e, "app") && has_class(e, "v") {
                    self.inline(e, out);
                    out.push_str(&self.note(&format!("异读：{}", e.attr("title").unwrap_or(""))));
                } else if has_class(e, "tt") {
                    self.inline(e, out);
                    out.push_str(&self.note(&format!("对照：{}", e.attr("title").unwrap_or(""))));
                } else if has_class(e, "hi") && has_class(e, "r-bold") {
                    out.push_str("**");
                    self.inline(e, out);
                    out.push_str("**");
                } else {
                    self.inline(e, out);
                }
            }
            _ => self.inline(e, out),
        }
    }

    /// The blocks of an element: text and inline elements between blocks form a paragraph.
    fn blocks(&mut self, e: &Element) {
        let mut pending = String::new();
        for n in &e.children {
            match n {
                Node::Text(t) => pending.push_str(&clean(t)),
                Node::Element(c) => {
                    if self.block_el(c, &mut pending) {
                        continue;
                    }
                    self.inline_el(c, &mut pending);
                }
            }
        }
        let rest = std::mem::take(&mut pending);
        self.push_block(&rest);
    }

    /// A block element is written out (after the paragraph before it); false for inline ones.
    fn block_el(&mut self, e: &Element, pending: &mut String) -> bool {
        let name = e.name.as_str();
        let is_block = matches!(name, "p" | "div" | "ul" | "ol" | "li" | "table" | "tr" | "blockquote" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6");
        if !is_block {
            return false;
        }
        let before = std::mem::take(pending);
        self.push_block(&before);
        match name {
            "div" if has_class(e, "head") => {
                let level = e
                    .attr("class")
                    .and_then(|c| c.split_whitespace().find_map(|t| t.strip_prefix('h').and_then(|n| n.parse::<usize>().ok())))
                    .unwrap_or(2)
                    .clamp(1, 6);
                let mut t = String::new();
                self.inline(e, &mut t);
                if !t.trim().is_empty() {
                    self.push_block(&format!("{} {}", "#".repeat(level), t.trim()));
                }
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                let level: usize = name[1..].parse().unwrap_or(2);
                let mut t = String::new();
                self.inline(e, &mut t);
                self.push_block(&format!("{} {}", "#".repeat(level), t.trim()));
            }
            "p" | "blockquote" => {
                let mut t = String::new();
                self.inline(e, &mut t);
                let quote = name == "blockquote" || has_class(e, "quote");
                let text = t.trim_matches(|c: char| c == ' ' || c == '\n');
                if quote {
                    let q: Vec<String> = text.lines().map(|l| format!("> {}", l.trim())).collect();
                    self.push_block(&q.join("\n"));
                } else {
                    self.push_block(text);
                }
            }
            "li" => {
                let mut t = String::new();
                self.inline(e, &mut t);
                self.push_block(&format!("- {}", t.trim()));
            }
            "tr" => {
                let cells: Vec<String> = e
                    .elements()
                    .filter(|c| c.name == "td" || c.name == "th")
                    .map(|c| {
                        let mut t = String::new();
                        self.inline(c, &mut t);
                        t.trim().to_string()
                    })
                    .collect();
                self.push_block(&cells.join(" | "));
            }
            // containers: ul, ol, table, div ...
            _ => self.blocks(e),
        }
        true
    }
}

/// Rendered article / volume HTML to Markdown (see the module comment).
pub fn html_to_md(html: &str) -> String {
    convert(html, false).0
}

type Pictures = Vec<(String, Vec<u8>)>;

/// Markdown, the pictures (name, bytes), and the `<meta name=value>` pairs of the head.
fn convert(html: &str, legacy: bool) -> (String, Pictures, Vec<(String, String)>) {
    let root = markup::parse(html);
    let body = root.find_descendant("body").unwrap_or(&root);
    let mut c = Conv { legacy, ..Conv::default() };
    c.blocks(body);
    let mut s = c.out.trim().to_string();
    if !c.notes.is_empty() {
        s.push_str("\n\n");
        for (i, n) in c.notes.iter().enumerate() {
            s.push_str(&format!("[^{}]: {}\n", i + 1, n));
        }
    }
    let metas = root
        .find_descendant("head")
        .map(|h| h.all("meta").filter_map(|m| m.attrs.iter().find(|(k, _)| k != "charset").map(|(k, v)| (k.clone(), v.clone()))).collect())
        .unwrap_or_default();
    (s, c.pictures, metas)
}

/// The properties an old file's meta data gives: `library` = 藏经, `catalog` (+ `album`
/// below it) = 部类, `period` = 时域, `author` = 人物. Other keys (id, searchable …) are dropped.
fn legacy_dims(metas: &[(String, String)]) -> Vec<(String, String)> {
    let first = |k: &str| metas.iter().find(|(n, v)| n == k && !v.trim().is_empty()).map(|(_, v)| v.trim().to_string());
    let mut out = Vec::new();
    for (k, v) in metas {
        let dim = match k.as_str() {
            "library" => "canon",
            "period" => "period",
            "author" => "person",
            _ => continue,
        };
        out.push((dim.to_string(), v.clone()));
    }
    if let Some(c) = first("catalog") {
        out.push(("bulei".into(), match first("album") { Some(a) => format!("{}/{}", c, a), None => c }));
    }
    out
}

/// `data:image/png;base64,AAAA` -> (mime, bytes)
fn data_uri(src: &str) -> Option<(String, Vec<u8>)> {
    let rest = src.trim().strip_prefix("data:")?;
    let (head, data) = rest.split_once(',')?;
    if !head.contains(";base64") {
        return None;
    }
    let mime = head.split(';').next().unwrap_or("").to_string();
    Some((mime, base64_decode(data)?))
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0u32);
    for b in s.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b' ' | b'\r' | b'\n' | b'\t' => continue,
            _ => return None,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

pub type KmindConverted = (String, Pictures, Vec<(String, String)>);
pub type AttachFn<'a> = dyn FnMut(&str, Vec<u8>) -> Result<(), String> + 'a;

/// A KeepMinding / KityMinder file (`.kmind` of the old program) as the data of a Mind-Elixir
/// map, and the pictures (embedded as base64) it had.
pub fn kmind_to_mindmap(text: &str) -> Result<KmindConverted, String> {
    struct Ctx {
        next: u64,
        pictures: Pictures,
    }
    fn node(n: &Value, ctx: &mut Ctx) -> Value {
        let d = &n["data"];
        ctx.next += 1;
        let mut out = json!({ "id": format!("k{:x}", ctx.next), "topic": d["text"].as_str().unwrap_or("") });
        let mut tags: Vec<String> = d["resource"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        if let Some(p) = d["priority"].as_u64() {
            tags.push(format!("优先级{}", p));
        }
        if let Some(p) = d["progress"].as_u64() {
            tags.push(format!("进度{}", p));
        }
        if !tags.is_empty() {
            out["tags"] = json!(tags);
        }
        if let Some(l) = d["hyperlink"].as_str().filter(|l| !l.is_empty()) {
            out["hyperLink"] = json!(l);
        }
        if let Some(src) = d["image"].as_str() {
            if let Some((mime, bytes)) = data_uri(src) {
                if let Ok(name) = crate::attach::name_for(&bytes, &mime) {
                    let size = &d["imageSize"];
                    out["image"] = json!({
                        "url": format!("attach:{}", name),
                        "width": size["width"].as_u64().unwrap_or(120),
                        "height": size["height"].as_u64().unwrap_or(90),
                    });
                    if !ctx.pictures.iter().any(|(n, _)| *n == name) {
                        ctx.pictures.push((name, bytes));
                    }
                }
            } else if src.starts_with("http") {
                out["image"] = json!({ "url": src, "width": 120, "height": 90 });
            }
        }
        let mut kids: Vec<Value> = n["children"].as_array().map(|a| a.iter().map(|c| node(c, ctx)).collect()).unwrap_or_default();
        // the note of a node becomes a first child that says so
        if let Some(note) = d["note"].as_str().filter(|t| !t.trim().is_empty()) {
            ctx.next += 1;
            kids.insert(0, json!({ "id": format!("k{:x}", ctx.next), "topic": format!("注：{}", note.trim()) }));
        }
        if !kids.is_empty() {
            out["children"] = json!(kids);
        }
        out
    }
    let v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| format!("脑图文件不对：{}", e))?;
    if !v["root"].is_object() {
        return Err("脑图文件不对：没有 root".into());
    }
    let mut ctx = Ctx { next: 0, pictures: Vec::new() };
    let mut root = node(&v["root"], &mut ctx);
    root["id"] = json!("root");
    root["root"] = json!(true);
    // template "right": all branches on the right side
    if v["template"].as_str() == Some("right") {
        if let Some(kids) = root["children"].as_array_mut() {
            for k in kids {
                k["direction"] = json!(1);
            }
        }
    }
    // the file's `metadata`: {"library": ["…"], "catalog": ["…"], …}
    let mut metas = Vec::new();
    if let Some(m) = v["metadata"].as_object() {
        for (k, val) in m {
            let list: Vec<&str> = match val {
                Value::Array(a) => a.iter().filter_map(|x| x.as_str()).collect(),
                Value::String(t) => vec![t.as_str()],
                _ => vec![],
            };
            metas.extend(list.into_iter().map(|t| (k.clone(), t.to_string())));
        }
    }
    Ok((json!({ "nodeData": root }).to_string(), ctx.pictures, metas))
}

// ------------------------------------------------------------ the package

pub struct PackageWriter {
    zip: Option<zip::ZipWriter<std::fs::File>>,
    dest: std::path::PathBuf,
    tmp: std::path::PathBuf,
    docs: usize,
    total_bytes: u64,
    max_entry_bytes: u64,
    max_package_bytes: u64,
    hashes: std::collections::BTreeMap<String, String>,
}

impl Drop for PackageWriter {
    fn drop(&mut self) {
        if self.zip.take().is_some() {
            let _ = std::fs::remove_file(&self.tmp);
        }
    }
}

fn zerr(e: impl std::fmt::Display) -> String {
    format!("数据包出错：{}", e)
}

static EXPORT_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn unique_sibling_path(path: &Path, tag: &str) -> std::path::PathBuf {
    let seq = EXPORT_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{tag}.{pid}.{seq}.tmp"));
    std::path::PathBuf::from(name)
}

impl PackageWriter {
    pub fn create(path: &Path) -> Result<PackageWriter, String> {
        if path.is_dir() {
            return Err(format!("目标路径是已有文件夹，无法覆盖为导出包：{}", path.display()));
        }
        let mut last_err = None;
        for _ in 0..32 {
            let tmp = unique_sibling_path(path, "export");
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp) {
                Ok(f) => {
                    return Ok(PackageWriter {
                        zip: Some(zip::ZipWriter::new(f)),
                        dest: path.to_path_buf(),
                        tmp,
                        docs: 0,
                        total_bytes: 0,
                        max_entry_bytes: MAX_ENTRY_BYTES,
                        max_package_bytes: MAX_PACKAGE_BYTES,
                        hashes: std::collections::BTreeMap::new(),
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    last_err = Some(e);
                    continue;
                }
                Err(e) => return Err(format!("{}: {}", tmp.display(), e)),
            }
        }
        Err(format!(
            "{}: {}",
            path.display(),
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "无法创建独占临时导出文件".into())
        ))
    }

    pub fn tmp_path(&self) -> &Path {
        &self.tmp
    }

    fn peek_write_limits(&self, name: &str, len: u64) -> Result<(), String> {
        if len > self.max_entry_bytes {
            return Err(format!(
                "条目 {} 超过单文件大小上限（{} MB），无法生成可导入的数据包",
                name,
                self.max_entry_bytes / (1024 * 1024)
            ));
        }
        let next = self.total_bytes.saturating_add(len);
        if next > self.max_package_bytes {
            return Err(format!(
                "数据包总大小超过上限（{} GB），无法生成可导入的数据包",
                self.max_package_bytes / (1024 * 1024 * 1024)
            ));
        }
        Ok(())
    }

    fn check_write_limits(&mut self, name: &str, len: u64) -> Result<(), String> {
        self.peek_write_limits(name, len)?;
        self.total_bytes = self.total_bytes.saturating_add(len);
        Ok(())
    }

    fn zip_mut(&mut self) -> &mut zip::ZipWriter<std::fs::File> {
        self.zip.as_mut().expect("PackageWriter already finished")
    }

    fn options() -> zip::write::SimpleFileOptions {
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated)
    }

    /// Already-compressed formats (images, PDF, EPUB, Office docs, archives, media)
    /// are stored directly so packaging large libraries does not stall CPU on futile deflation.
    fn options_for(name: &str) -> zip::write::SimpleFileOptions {
        let ext = name.rsplit('.').next().map(|s| s.to_ascii_lowercase());
        let stored = matches!(
            ext.as_deref(),
            Some(
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "pdf" | "epub" | "zip" | "docx"
                    | "xlsx" | "pptx" | "7z" | "gz" | "bz2" | "xz" | "mp3" | "mp4" | "m4a"
                    | "mov" | "avi" | "mkv" | "woff" | "woff2"
            )
        );
        zip::write::SimpleFileOptions::default().compression_method(if stored {
            zip::CompressionMethod::Stored
        } else {
            zip::CompressionMethod::Deflated
        })
    }

    /// Add a document; returns its name in the package.
    pub fn add_doc(&mut self, markdown: &str) -> Result<String, String> {
        self.docs += 1;
        let name = format!("docs/{:06}.md", self.docs);
        self.check_write_limits(&name, markdown.len() as u64)?;
        self.zip_mut().start_file(&name, Self::options()).map_err(zerr)?;
        self.zip_mut().write_all(markdown.as_bytes()).map_err(zerr)?;
        self.hashes
            .insert(name.clone(), crate::sha256::hex_of_bytes(markdown.as_bytes()));
        Ok(name)
    }

    /// Add a file as it is (`name` is the path in the package).
    pub fn add_file(&mut self, name: &str, bytes: &[u8]) -> Result<(), String> {
        self.check_write_limits(name, bytes.len() as u64)?;
        self.zip_mut().start_file(name, Self::options_for(name)).map_err(zerr)?;
        self.zip_mut().write_all(bytes).map_err(zerr)?;
        self.hashes
            .insert(name.to_string(), crate::sha256::hex_of_bytes(bytes));
        Ok(())
    }

    /// Add an empty directory entry (`name` should end with `/`).
    pub fn add_dir(&mut self, name: &str) -> Result<(), String> {
        let dir_name = if name.ends_with('/') { name.to_string() } else { format!("{}/", name) };
        self.zip_mut().add_directory(dir_name, Self::options()).map_err(zerr)
    }

    /// Add data that is not Markdown (`ext` like `mm.json`); returns its name.
    pub fn add_data(&mut self, content: &str, ext: &str) -> Result<String, String> {
        self.docs += 1;
        let name = format!("docs/{:06}.{}", self.docs, ext);
        self.check_write_limits(&name, content.len() as u64)?;
        self.zip_mut().start_file(&name, Self::options()).map_err(zerr)?;
        self.zip_mut().write_all(content.as_bytes()).map_err(zerr)?;
        self.hashes
            .insert(name.clone(), crate::sha256::hex_of_bytes(content.as_bytes()));
        Ok(name)
    }

    pub fn finish(mut self, manifest: &Value) -> Result<(), String> {
        let mut final_manifest = manifest.clone();
        if !self.hashes.is_empty() {
            if let Some(obj) = final_manifest.as_object_mut() {
                obj.insert("hashes".into(), json!(self.hashes));
            }
        }
        let text = serde_json::to_string_pretty(&final_manifest).map_err(zerr)?;
        if text.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(format!(
                "manifest.json 超过大小上限（{} MB）",
                MAX_MANIFEST_BYTES / (1024 * 1024)
            ));
        }
        let mut zip = self.zip.take().expect("PackageWriter already finished");
        zip.start_file("manifest.json", Self::options()).map_err(zerr)?;
        zip.write_all(text.as_bytes()).map_err(zerr)?;
        let file = zip.finish().map_err(zerr)?;
        drop(file);
        if self.dest.is_dir() {
            let _ = std::fs::remove_file(&self.tmp);
            return Err(format!(
                "目标路径是已有文件夹，无法覆盖为导出包：{}",
                self.dest.display()
            ));
        }
        if std::fs::rename(&self.tmp, &self.dest).is_err() {
            // Never move/delete a directory at `self.dest`, and never delete a regular file
            // before replacement succeeds: move an existing file aside to an exclusive backup
            // path so a failed rename restores it.
            let mut backup: Option<std::path::PathBuf> = None;
            if self.dest.is_file() {
                let bak = unique_sibling_path(&self.dest, "export-bak");
                if std::fs::rename(&self.dest, &bak).is_ok() {
                    backup = Some(bak);
                }
            }
            if let Err(e) = std::fs::rename(&self.tmp, &self.dest) {
                if let Some(bak) = backup {
                    let _ = std::fs::rename(&bak, &self.dest);
                }
                let _ = std::fs::remove_file(&self.tmp);
                return Err(format!("{}: {}", self.dest.display(), e));
            }
            if let Some(bak) = backup {
                let _ = std::fs::remove_file(&bak);
            }
        }
        Ok(())
    }
}

/// The manifest: `library` = {title, kind, source}, `scope`, and the `nodes`
/// = [{title, file?, original?, children: […]}].
pub fn manifest(library_title: &str, kind: &str, source: &str, scope: &str, nodes: Vec<Value>) -> Value {
    let created = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    json!({
        "format": FORMAT,
        "version": 1,
        "app_version": env!("CARGO_PKG_VERSION"),
        "created": created,
        "library": { "title": library_title, "kind": kind, "source": source },
        "scope": scope,
        "nodes": nodes,
    })
}

/// `数据包-慧灯文集-20220517_160633.smartlib` -> `慧灯文集`
fn package_title(path: &Path) -> String {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let s = stem.strip_prefix("数据包-").unwrap_or(stem);
    // a time stamp `-YYYYMMDD_HHMMSS` at the end
    let b = s.as_bytes();
    let cut = if b.len() > 16 {
        let t = &b[b.len() - 16..];
        let ok = t[0] == b'-' && t[9] == b'_' && t.iter().enumerate().all(|(i, c)| i == 0 || i == 9 || c.is_ascii_digit());
        if ok { b.len() - 16 } else { b.len() }
    } else {
        b.len()
    };
    let s = s[..cut].trim();
    if s.is_empty() { "导入的知识库".to_string() } else { s.to_string() }
}

/// A manifest made from the folders and files of an old package: `.html` documents
/// (`legacy_html`), `.kmind` mind maps (`legacy_kmind`) and `.md` / `.txt` notes. A
/// single folder at the top is the library itself. `None` when there is nothing to import.
fn legacy_manifest(names: &[String], title: &str) -> Option<Value> {
    #[derive(Default)]
    struct Dir {
        order: Vec<String>, // first appearance of each entry
        dirs: std::collections::HashMap<String, Dir>,
        files: std::collections::HashMap<String, (String, String)>, // title -> (kind, path)
    }
    fn to_json(d: &Dir) -> Vec<Value> {
        d.order
            .iter()
            .map(|k| match d.dirs.get(k) {
                Some(sub) => json!({ "title": k, "children": to_json(sub) }),
                None => {
                    let (kind, path) = &d.files[k];
                    match kind.as_str() {
                        "md" => json!({ "title": k, "file": path }),
                        _ => json!({ "title": k, "legacy": kind, "file": path }),
                    }
                }
            })
            .collect()
    }
    let mut root = Dir::default();
    let mut found = 0;
    for name in names {
        let parts: Vec<&str> = name.split('/').filter(|p| !p.is_empty() && *p != "__MACOSX").collect();
        // A zip can name an entry with thousands of `x/` segments; building
        // (and later serialising) that tree recursively would overflow.
        if parts.len() > crate::folder::MAX_DIR_DEPTH {
            continue;
        }
        let Some((last, dirs)) = parts.split_last() else { continue };
        let is_dir = name.ends_with('/');
        let mut cur = &mut root;
        for d in dirs.iter().copied().chain(is_dir.then_some(*last)) {
            if !cur.dirs.contains_key(d) {
                cur.order.push(d.to_string());
                cur.dirs.insert(d.to_string(), Dir::default());
            }
            cur = cur.dirs.get_mut(d).unwrap();
        }
        if is_dir {
            continue;
        }
        let (stem, ext) = match last.rsplit_once('.') {
            Some((s, e)) if !s.is_empty() => (s, e.to_ascii_lowercase()),
            _ => continue,
        };
        let kind = match ext.as_str() {
            "html" | "htm" => "html",
            "kmind" => "kmind",
            "md" | "txt" => "md",
            _ => continue,
        };
        found += 1;
        // `a.html` next to `a.kmind`: the second one is told apart by its extension
        let mut t = stem.to_string();
        if cur.files.contains_key(&t) || cur.dirs.contains_key(&t) {
            t = format!("{}.{}", stem, ext);
        }
        cur.order.push(t.clone());
        cur.files.insert(t, (kind.to_string(), name.clone()));
    }
    if found == 0 {
        return None;
    }
    let mut title = title.to_string();
    let top = if root.dirs.len() == 1 && root.files.is_empty() {
        let (name, only) = root.dirs.iter().next().unwrap();
        title = name.clone();
        to_json(only)
    } else {
        to_json(&root)
    };
    Some(json!({
        "format": FORMAT, "version": 1, "legacy": true, "scope": "library",
        "library": { "title": title, "kind": "legacy", "source": "" },
        "nodes": top,
    }))
}

pub struct Package {
    archive: zip::ZipArchive<std::fs::File>,
    pub manifest: Value,
}

impl Package {
    pub fn open(path: &Path) -> Result<Package, String> {
        let f = std::fs::File::open(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        let mut archive = zip::ZipArchive::new(f).map_err(|_| "这不是知识库数据包（不是 ZIP 文件）".to_string())?;
        let text = match archive.by_name("manifest.json") {
            Ok(m) => {
                let bytes = read_limited(m, MAX_MANIFEST_BYTES, "manifest.json")?;
                Some(String::from_utf8(bytes).map_err(|e| format!("manifest.json 不是 UTF-8：{e}"))?)
            }
            Err(_) => None,
        };
        let manifest: Value = match text {
            Some(s) => serde_json::from_str(&s).map_err(|e| format!("manifest.json 不对：{}", e))?,
            // the old (Java) program: no manifest, only folders and files
            None => {
                let names: Vec<String> = archive.file_names().map(|s| s.to_string()).collect();
                legacy_manifest(&names, &package_title(path)).ok_or("这不是知识库数据包（没有 manifest.json，也没有旧版的 html / kmind 文件）")?
            }
        };
        let fmt = manifest["format"].as_str().unwrap_or("");
        if fmt != FORMAT && fmt != DIR_FORMAT {
            return Err("这不是知识库数据包".into());
        }
        if manifest["version"].as_u64().unwrap_or(0) > 1 {
            return Err("数据包的版本比这个程序新，请升级程序".into());
        }
        Ok(Package { archive, manifest })
    }

    pub fn is_dir_package(&self) -> bool {
        self.manifest["format"] == DIR_FORMAT
    }

    pub fn dir_filter(&self) -> crate::folder::FolderFilter {
        let mut f = crate::folder::FolderFilter::default();
        if let Some(arr) = self.manifest["library"]["exts"].as_array() {
            let exts: Vec<String> = arr.iter().filter_map(|v| v.as_str().map(|s| s.to_ascii_lowercase())).filter(|s| !s.is_empty()).collect();
            if !exts.is_empty() {
                f.exts = exts;
            }
        }
        if let Some(mb) = self.manifest["library"]["max_mb"].as_u64() {
            f.max_mb = mb;
        }
        f
    }

    pub fn data_file_count(&self) -> usize {
        self.archive
            .file_names()
            .filter(|n| {
                n.starts_with("data/")
                    && !n.ends_with('/')
                    && !n.starts_with("data/.smart-library/")
                    && !n.ends_with("/.meta.json")
                    && *n != "data/.meta.json"
            })
            .count()
    }

    pub fn title(&self) -> String {
        self.manifest["library"]["title"].as_str().unwrap_or("导入的知识库").to_string()
    }

    /// The names of all files of the package.
    pub fn names(&self) -> Vec<String> {
        self.archive.file_names().map(|s| s.to_string()).collect()
    }

    pub fn read_bytes(&mut self, name: &str) -> Result<Vec<u8>, String> {
        let f = self.archive.by_name(name).map_err(|_| format!("数据包里缺少 {}", name))?;
        read_limited(f, MAX_ENTRY_BYTES, name)
    }

    pub fn read_text(&mut self, name: &str) -> Result<String, String> {
        let bytes = self.read_bytes(name)?;
        String::from_utf8(bytes).map_err(|e| format!("{name} 不是 UTF-8：{e}"))
    }
}

/// Make the notes of a package below `parent` (`None`: the top); `wrap`: below
/// one more note named like the package's library. The number of notes made.
/// `attach` is given each picture of `attachments/` (name, bytes) to keep.
pub fn import_into(
    store: &NotesStore,
    pkg: &mut Package,
    parent: Option<i64>,
    wrap: bool,
    attach: &mut AttachFn<'_>,
    props: &mut dyn FnMut(i64, &Dims),
) -> Result<usize, String> {
    import_into_with_meta(store, pkg, parent, wrap, None, attach, props, &mut |_, _| {})
}

/// Rewrite internal `smartlib://open?...` links in `content` whose `lib` matches
/// `src_lib` (or `.`) and whose `node` or `path` is a numeric note ID in `id_map`.
fn rewrite_imported_note_links(
    content: &str,
    src_lib: Option<&str>,
    target_lib: Option<&str>,
    id_map: &std::collections::HashMap<i64, i64>,
) -> String {
    if id_map.is_empty() || !content.contains("smartlib://open?") {
        return content.to_string();
    }
    let mut out = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(pos) = rest.find("smartlib://open?") {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '"' | '\'' | '<' | '>'))
            .unwrap_or(tail.len());
        let url_str = &tail[..end];
        if let Ok(parsed) = url::Url::parse(url_str) {
            let pairs: Vec<(String, String)> = parsed
                .query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            let link_lib = pairs.iter().find(|(k, _)| k == "lib").map(|(_, v)| v.as_str());
            let same_lib = match (link_lib, src_lib) {
                (Some("."), _) => true,
                (Some(ll), Some(sl)) if !sl.is_empty() && ll == sl => true,
                _ => false,
            };
            let mut changed = false;
            let mut new_pairs: Vec<(String, String)> = Vec::with_capacity(pairs.len());
            if same_lib {
                let target_in_map = pairs.iter().any(|(k, v)| {
                    (k == "node" || k == "path")
                        && v.trim().parse::<i64>().ok().and_then(|old| id_map.get(&old)).is_some()
                });
                if target_in_map {
                    for (k, v) in pairs {
                        if (k == "node" || k == "path")
                            && v.trim().parse::<i64>().ok().and_then(|old| id_map.get(&old)).is_some()
                        {
                            let old = v.trim().parse::<i64>().unwrap();
                            let new_id = id_map[&old];
                            if new_id != old {
                                changed = true;
                            }
                            new_pairs.push((k, new_id.to_string()));
                        } else if k == "lib" && v != "." {
                            if let Some(tl) = target_lib.filter(|s| !s.is_empty()) {
                                if tl != v {
                                    changed = true;
                                }
                                new_pairs.push((k, tl.to_string()));
                            } else {
                                new_pairs.push((k, v));
                            }
                        } else {
                            new_pairs.push((k, v));
                        }
                    }
                }
            }
            if changed {
                let mut rebuilt = url::Url::parse("smartlib://open").unwrap();
                {
                    let mut qp = rebuilt.query_pairs_mut();
                    for (k, v) in &new_pairs {
                        qp.append_pair(k, v);
                    }
                }
                out.push_str(rebuilt.as_str());
            } else {
                out.push_str(url_str);
            }
        } else {
            out.push_str(url_str);
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// Choose a non-conflicting sibling note title under the same parent,
/// appending ` (2)`, ` (3)`, ... when `base` is already taken.
fn unique_note_title(existing: &std::collections::HashSet<String>, base: &str) -> String {
    if !existing.contains(base) {
        return base.to_string();
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{} ({})", base, n);
        if !existing.contains(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

/// Apply `policy` when creating or updating a note with `(title, content, content_type)`
/// under `parent`. Returns `Ok(None)` when `ConflictPolicy::KeepExisting` skips the node.
fn resolve_note_conflict(
    store: &NotesStore,
    parent: Option<i64>,
    title: &str,
    content: &str,
    content_type: &str,
    policy: ConflictPolicy,
) -> Result<Option<i64>, String> {
    let siblings = store.children(parent)?;
    if let Some(existing) = siblings.iter().find(|c| c.title == title) {
        match policy {
            ConflictPolicy::KeepExisting => return Ok(None),
            ConflictPolicy::Overwrite => {
                store.update_typed(existing.id, content, content_type)?;
                return Ok(Some(existing.id));
            }
            ConflictPolicy::KeepBoth => {
                let taken: std::collections::HashSet<String> =
                    siblings.into_iter().map(|c| c.title).collect();
                let unique = unique_note_title(&taken, title);
                let id = store.create_typed(parent, &unique, content, content_type)?;
                return Ok(Some(id));
            }
        }
    }
    let id = store.create_typed(parent, title, content, content_type)?;
    Ok(Some(id))
}

/// Return the top-level note titles a package will place directly under the
/// target parent when imported into an existing internal notes library.
pub fn package_top_level_titles(pkg: &mut Package, wrap: bool) -> Vec<String> {
    if wrap {
        let t = pkg.title();
        return if t.trim().is_empty() { vec![] } else { vec![t] };
    }
    if pkg.is_dir_package() {
        let meta: Value = pkg
            .read_text(&format!("data/{}", crate::folder::DIR_META_FILE))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(Value::Null);
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for name in pkg.names() {
            let Some(rel) = name.strip_prefix("data/") else {
                continue;
            };
            let clean = rel.trim_end_matches('/');
            if clean.is_empty() {
                continue;
            }
            let Some(first) = clean.split('/').next() else {
                continue;
            };
            if first.is_empty()
                || first == crate::folder::DIR_META_FILE
                || first == crate::folder::SIDECAR_DIR
                || !seen.insert(first.to_string())
            {
                continue;
            }
            let custom_title = meta
                .get("list")
                .and_then(|v| v.as_array())
                .and_then(|list| {
                    list.iter().find_map(|item| {
                        let obj = item.as_object()?;
                        if obj.get("name").and_then(|v| v.as_str()) == Some(first) {
                            obj.get("title")
                                .and_then(|v| v.as_str())
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        } else {
                            None
                        }
                    })
                })
                .or_else(|| {
                    meta.get(first)
                        .and_then(|v| v.get("title"))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                });
            let is_dir = rel.ends_with('/') || clean.contains('/');
            let title = custom_title.unwrap_or_else(|| {
                if is_dir {
                    first.to_string()
                } else {
                    match crate::folder::EditKind::of(first) {
                        Some(crate::folder::EditKind::MindMap) => {
                            first.strip_suffix(".map.json").unwrap_or(first).to_string()
                        }
                        Some(crate::folder::EditKind::Whiteboard) => {
                            first.strip_suffix(".wbd.json").unwrap_or(first).to_string()
                        }
                        _ => first
                            .rsplit_once('.')
                            .map(|(s, _)| s)
                            .filter(|s| !s.is_empty())
                            .unwrap_or(first)
                            .to_string(),
                    }
                }
            });
            out.push(title);
        }
        return out;
    }
    let nodes = pkg.manifest["nodes"].as_array().cloned().unwrap_or_default();
    nodes
        .iter()
        .map(|node| {
            node["title"]
                .as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or("（无标题）")
                .to_string()
        })
        .collect()
}

/// Import a `.smartlib` package into `store`, also restoring node aliases and
/// remapping internal `smartlib://open?...` links when notes receive new IDs.
#[allow(clippy::too_many_arguments)]
pub fn import_into_with_meta(
    store: &NotesStore,
    pkg: &mut Package,
    parent: Option<i64>,
    wrap: bool,
    target_lib: Option<&str>,
    attach: &mut AttachFn<'_>,
    props: &mut dyn FnMut(i64, &Dims),
    aliases: &mut dyn FnMut(i64, &[String]),
) -> Result<usize, String> {
    import_into_with_meta_policy(
        store,
        pkg,
        parent,
        wrap,
        target_lib,
        ConflictPolicy::KeepBoth,
        attach,
        props,
        aliases,
    )
}

/// Import a `.smartlib` package into `store` using an explicit [`ConflictPolicy`]
/// for same-title sibling conflicts under `parent`.
#[allow(clippy::too_many_arguments)]
pub fn import_into_with_meta_policy(
    store: &NotesStore,
    pkg: &mut Package,
    parent: Option<i64>,
    wrap: bool,
    target_lib: Option<&str>,
    policy: ConflictPolicy,
    attach: &mut AttachFn<'_>,
    props: &mut dyn FnMut(i64, &Dims),
    aliases: &mut dyn FnMut(i64, &[String]),
) -> Result<usize, String> {
    let mut total_bytes: u64 = 0;
    for name in pkg.names() {
        if let Some(file) = name.strip_prefix("attachments/").filter(|f| crate::attach::is_name(f)) {
            let bytes = pkg.read_bytes(&name)?;
            track_import_bytes(&mut total_bytes, bytes.len())?;
            attach(file, bytes)?;
        }
    }
    let nodes = pkg.manifest["nodes"].as_array().cloned().unwrap_or_default();
    let src_lib = pkg.manifest["library"]["id"].as_str().map(str::to_string);
    let mut n = 0;
    let mut id_map: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
    let mut created_ids: Vec<i64> = Vec::new();
    // thousands of notes (old packages): one transaction instead of one disk write each
    store.begin()?;
    let done = (|| {
        let mut parent = parent;
        if wrap {
            match resolve_note_conflict(store, parent, &pkg.title(), "", "md", policy)? {
                Some(id) => {
                    parent = Some(id);
                    n += 1;
                }
                None => return Ok(()),
            }
        }
        import_nodes(
            store,
            pkg,
            parent,
            &nodes,
            policy,
            &mut n,
            &mut total_bytes,
            attach,
            props,
            aliases,
            &mut id_map,
            &mut created_ids,
        )?;
        if !id_map.is_empty() {
            for nid in &created_ids {
                if let Some(note) = store.get(*nid)? {
                    let rewritten = rewrite_imported_note_links(
                        &note.content,
                        src_lib.as_deref(),
                        target_lib,
                        &id_map,
                    );
                    if rewritten != note.content {
                        store.update(*nid, None, Some(&rewritten))?;
                    }
                }
            }
        }
        Ok(())
    })();
    match done {
        Ok(()) => store.commit()?,
        Err(e) => {
            store.rollback();
            return Err(e);
        }
    }
    Ok(n)
}

/// The user properties a manifest node carries: `"props": {"period": ["唐"], ...}`.
pub fn props_of(node: &Value) -> Dims {
    let mut out = Dims::new();
    if let Some(o) = node["props"].as_object() {
        for (dim, v) in o {
            let list = v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            out.insert(dim.clone(), list);
        }
    }
    crate::props::clean(&out)
}

fn track_import_bytes(total: &mut u64, added: usize) -> Result<(), String> {
    *total = total.saturating_add(added as u64);
    if *total > MAX_PACKAGE_BYTES {
        return Err(format!(
            "数据包解压后超过大小上限（{} GB）",
            MAX_PACKAGE_BYTES / (1024 * 1024 * 1024)
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn import_nodes(
    store: &NotesStore,
    pkg: &mut Package,
    parent: Option<i64>,
    nodes: &[Value],
    policy: ConflictPolicy,
    n: &mut usize,
    total_bytes: &mut u64,
    attach: &mut AttachFn<'_>,
    props: &mut dyn FnMut(i64, &Dims),
    aliases: &mut dyn FnMut(i64, &[String]),
    id_map: &mut std::collections::HashMap<i64, i64>,
    created_ids: &mut Vec<i64>,
) -> Result<(), String> {
    for node in nodes {
        let title = node["title"].as_str().map(str::trim).filter(|t| !t.is_empty()).unwrap_or("（无标题）");
        let mut own = props_of(node);
        let mut legacy_map: Option<String> = None;
        let has_structured = node["mindmap"].is_string() || node["whiteboard"].is_string();
        let mut content = if has_structured {
            String::new()
        } else {
            match (node["legacy"].as_str(), node["file"].as_str()) {
                (Some("html"), Some(f)) => {
                    let raw = pkg.read_bytes(f)?;
                    track_import_bytes(total_bytes, raw.len())?;
                    let html = String::from_utf8_lossy(&raw).into_owned();
                    let (md, pictures, metas) = convert(&html, true);
                    for (name, bytes) in pictures {
                        attach(&name, bytes)?;
                    }
                    for (dim, value) in legacy_dims(&metas) {
                        own.entry(dim).or_default().push(value);
                    }
                    md
                }
                (Some("kmind"), Some(f)) => {
                    let raw = pkg.read_bytes(f)?;
                    track_import_bytes(total_bytes, raw.len())?;
                    let text = String::from_utf8_lossy(&raw).into_owned();
                    match kmind_to_mindmap(&text) {
                        Ok((data, pictures, metas)) => {
                            for (name, bytes) in pictures {
                                attach(&name, bytes)?;
                            }
                            for (dim, value) in legacy_dims(&metas) {
                                own.entry(dim).or_default().push(value);
                            }
                            legacy_map = Some(data);
                            String::new()
                        }
                        Err(e) => format!("（这个脑图文件读不了：{}）", e),
                    }
                }
                (_, Some(f)) => {
                    let text = pkg.read_text(f)?;
                    track_import_bytes(total_bytes, text.len())?;
                    text
                }
                _ => String::new(),
            }
        };
        // the heading with the title that the export put first is the note's title
        let first = format!("# {}", title);
        if let Some(rest) = content.strip_prefix(&first) {
            if rest.is_empty() || rest.starts_with('\n') || rest.starts_with("\r\n") {
                content = rest.trim_start_matches(['\r', '\n']).to_string();
            }
        }
        // a mind map comes with its data (the Markdown file is only its outline)
        let (final_content, content_type): (String, &str) = match (node["mindmap"].as_str(), node["whiteboard"].as_str()) {
            _ if legacy_map.is_some() => (legacy_map.unwrap_or_default(), crate::mindmap::TYPE),
            (Some(f), _) => {
                let text = pkg.read_text(f)?;
                track_import_bytes(total_bytes, text.len())?;
                (text, crate::mindmap::TYPE)
            }
            (_, Some(f)) => {
                let text = pkg.read_text(f)?;
                track_import_bytes(total_bytes, text.len())?;
                (text, crate::whiteboard::TYPE)
            }
            _ => (content, "md"),
        };
        let Some(id) = resolve_note_conflict(store, parent, title, &final_content, content_type, policy)? else {
            continue;
        };
        *n += 1;
        created_ids.push(id);
        if let Some(old_id) = node["source_id"].as_i64() {
            id_map.insert(old_id, id);
        }
        let own = crate::props::clean(&own);
        if !own.is_empty() {
            props(id, &own);
        }
        if let Some(arr) = node["aliases"].as_array() {
            let list: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect();
            if !list.is_empty() {
                aliases(id, &list);
            }
        }
        let children = node["children"].as_array().cloned().unwrap_or_default();
        import_nodes(
            store,
            pkg,
            Some(id),
            &children,
            policy,
            n,
            total_bytes,
            attach,
            props,
            aliases,
            id_map,
            created_ids,
        )?;
    }
    Ok(())
}

/// `# title`, the text, and the line with the source, as written to a document.
pub fn document(title: &str, body: &str, source: &str) -> String {
    let mut s = format!("# {}\n\n{}", title, body.trim_matches(['\r', '\n']));
    if !source.is_empty() {
        s.push_str(&format!("\n\n来源：{}", source));
    }
    s.push('\n');
    s
}

// ------------------------------------------------------------ .smartdir (folder package)

pub struct DirExportReport {
    pub docs: usize,
    pub files: usize,
    pub missing_attachments: Vec<String>,
}

fn is_ignored_dir_export_name(name: &str) -> bool {
    matches!(name, crate::folder::SIDECAR_DIR | ".git" | ".DS_Store" | "Thumbs.db" | "desktop.ini" | "__MACOSX")
}

fn drop_nested_rels(rels: &[String]) -> Vec<String> {
    let clean: Vec<String> = rels
        .iter()
        .map(|r| r.trim_matches('/').to_string())
        .filter(|r| !r.is_empty())
        .collect();
    clean
        .iter()
        .filter(|k| !clean.iter().any(|o| o != *k && k.starts_with(&format!("{}/", o))))
        .cloned()
        .collect()
}

fn common_parent_dir(rels: &[String]) -> String {
    let parents: Vec<Vec<&str>> = rels
        .iter()
        .map(|r| match r.rsplit_once('/') {
            Some((p, _)) => p.split('/').filter(|s| !s.is_empty()).collect(),
            None => Vec::new(),
        })
        .collect();
    let Some(first) = parents.first() else { return String::new() };
    let mut common = Vec::new();
    for (i, seg) in first.iter().enumerate() {
        if parents.iter().all(|p| p.get(i) == Some(seg)) {
            common.push(*seg);
        } else {
            break;
        }
    }
    common.join("/")
}

fn strip_rel_prefix(rel: &str, prefix: &str) -> String {
    if prefix.is_empty() {
        return rel.to_string();
    }
    rel.strip_prefix(&format!("{}/", prefix)).unwrap_or(rel).to_string()
}

/// Filter a `.meta.json` so it keeps `"."` (or legacy `"*"`) and only `"list"` entries whose name
/// is in `keep_names`. Returns `None` if nothing remains.
fn filter_dir_meta(raw: &str, keep_names: &std::collections::HashSet<String>) -> Option<String> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    let mut out = serde_json::Map::new();
    if let Some(dot) = obj.get(".") {
        out.insert(".".into(), dot.clone());
    } else if let Some(star) = obj.get("*") {
        out.insert("*".into(), star.clone());
    }
    if let Some(arr) = obj.get("list").and_then(|v| v.as_array()) {
        let kept: Vec<Value> = arr
            .iter()
            .filter(|item| {
                let name = item
                    .get("name")
                    .and_then(|v| v.as_str())
                    .or_else(|| item.as_str());
                name.is_some_and(|n| {
                    keep_names.contains(n)
                        || keep_names.iter().any(|k| k.rsplit_once('.').is_some_and(|(s, _)| s == n))
                })
            })
            .cloned()
            .collect();
        if !kept.is_empty() {
            out.insert("list".into(), Value::Array(kept));
        }
    }
    if out.is_empty() {
        return None;
    }
    serde_json::to_string_pretty(&Value::Object(out)).ok().map(|s| s + "\n")
}

/// Export a local folder library (whole or picked nodes) as a `.smartdir` ZIP package.
/// Preserves folder structure, `.meta.json`, original files, and only referenced attachments
/// (excluding `.smart-library/trash` and VCS/OS junk). Rewrites Markdown attachment links when
/// a partial export changes directory depth.
pub fn export_folder_dir(
    folder: &crate::folder::FolderLibrary,
    title: &str,
    rels: &[String],
    whole: bool,
    out: &Path,
    on_progress: &mut dyn FnMut(usize, usize, &str),
) -> Result<DirExportReport, String> {
    use std::collections::{BTreeMap, HashSet};

    // Create the exclusive PackageWriter first so we know its exact temp file path
    // and only exclude the final output path and this writer's own temp file.
    let mut w = PackageWriter::create(out)?;
    let out_key = crate::instance_lock::canonical_path_key(out);
    let out_tmp_key = crate::instance_lock::canonical_path_key(w.tmp_path());
    let is_export_output = |p: &Path| -> bool {
        let k = crate::instance_lock::canonical_path_key(p);
        k == out_key || k == out_tmp_key
    };

    // (abs_path, src_rel, dst_rel)
    let mut entries: Vec<(std::path::PathBuf, String, String)> = Vec::new();
    let mut seen_dst: HashSet<String> = HashSet::new();

    #[allow(clippy::too_many_arguments)]
    fn walk_dir(
        dir: &Path,
        src_prefix: &str,
        strip: &str,
        is_output: &dyn Fn(&Path) -> bool,
        entries: &mut Vec<(std::path::PathBuf, String, String)>,
        seen_dst: &mut HashSet<String>,
        empty_dirs: &mut Vec<String>,
        depth: usize,
    ) -> Result<(), String> {
        if depth > crate::folder::MAX_DIR_DEPTH {
            return Err(format!(
                "目录层级超过 {} 层，无法导出：{}",
                crate::folder::MAX_DIR_DEPTH,
                dir.display()
            ));
        }
        let mut items: Vec<_> = std::fs::read_dir(dir)
            .map_err(|e| format!("{}: {}", dir.display(), e))?
            .flatten()
            .collect();
        items.sort_by_key(|e| e.file_name());
        let mut has_any = false;
        for e in items {
            let name = e.file_name().to_string_lossy().into_owned();
            if is_ignored_dir_export_name(&name) {
                continue;
            }
            let Ok(ft) = e.file_type() else { continue };
            let p = e.path();
            if ft.is_file() && is_output(&p) {
                continue;
            }
            has_any = true;
            let src_rel = if src_prefix.is_empty() { name.clone() } else { format!("{}/{}", src_prefix, name) };
            if ft.is_dir() {
                walk_dir(&p, &src_rel, strip, is_output, entries, seen_dst, empty_dirs, depth + 1)?;
            } else if ft.is_file() {
                let dst_rel = strip_rel_prefix(&src_rel, strip);
                if seen_dst.insert(dst_rel.clone()) {
                    entries.push((p, src_rel, dst_rel));
                }
            }
        }
        if !has_any && !src_prefix.is_empty() {
            let dst_rel = strip_rel_prefix(src_prefix, strip);
            if !dst_rel.is_empty() {
                empty_dirs.push(dst_rel);
            }
        }
        Ok(())
    }

    let is_whole = whole || rels.is_empty();
    let mut partial_meta: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut empty_dirs: Vec<String> = Vec::new();

    if is_whole {
        walk_dir(&folder.root, "", "", &is_export_output, &mut entries, &mut seen_dst, &mut empty_dirs, 0)?;
    } else {
        let picked = drop_nested_rels(rels);
        if picked.is_empty() {
            return Err("没有选中要导出的文件或目录".into());
        }
        let single_dir = picked.len() == 1 && folder.abs(&picked[0]).map(|p| p.is_dir()).unwrap_or(false);
        let strip = if single_dir {
            picked[0].clone()
        } else {
            common_parent_dir(&picked)
        };
        for rel in &picked {
            let abs = folder.abs(rel)?;
            if abs.is_dir() {
                walk_dir(&abs, rel, &strip, &is_export_output, &mut entries, &mut seen_dst, &mut empty_dirs, 0)?;
            } else if abs.is_file() && !is_export_output(&abs) {
                let dst_rel = strip_rel_prefix(rel, &strip);
                if seen_dst.insert(dst_rel.clone()) {
                    entries.push((abs, rel.clone(), dst_rel));
                }
            }
        }
        // Preserve filtered `.meta.json` on ancestor directories that were partially included
        if !single_dir {
            let mut dir_children: BTreeMap<String, HashSet<String>> = BTreeMap::new();
            for (_, src_rel, _) in &entries {
                let mut cur = src_rel.as_str();
                while let Some((parent, child)) = cur.rsplit_once('/') {
                    if !strip.is_empty() && parent.len() < strip.len() {
                        break;
                    }
                    dir_children.entry(parent.to_string()).or_default().insert(child.to_string());
                    if parent == strip {
                        break;
                    }
                    cur = parent;
                }
                if strip.is_empty() && !cur.contains('/') {
                    dir_children.entry(String::new()).or_default().insert(cur.to_string());
                }
            }
            for (src_dir, kept) in dir_children {
                let dst_dir = if src_dir == strip {
                    String::new()
                } else {
                    strip_rel_prefix(&src_dir, &strip)
                };
                let dst_meta_rel = if dst_dir.is_empty() {
                    crate::folder::DIR_META_FILE.to_string()
                } else {
                    format!("{}/{}", dst_dir, crate::folder::DIR_META_FILE)
                };
                if seen_dst.contains(&dst_meta_rel) {
                    continue;
                }
                let src_meta = if src_dir.is_empty() {
                    folder.root.join(crate::folder::DIR_META_FILE)
                } else {
                    folder.root.join(&src_dir).join(crate::folder::DIR_META_FILE)
                };
                if let Ok(raw) = std::fs::read_to_string(&src_meta) {
                    if let Some(filtered) = filter_dir_meta(&raw, &kept) {
                        partial_meta.insert(dst_meta_rel, filtered.into_bytes());
                    }
                }
            }
        }
    }

    let total = entries.len();
    let mut used_attachments: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut docs = 0usize;

    for (idx, (abs, src_rel, dst_rel)) in entries.iter().enumerate() {
        let name = dst_rel.rsplit('/').next().unwrap_or(dst_rel);
        let zip_path = format!("data/{}", dst_rel);
        let disk_len = std::fs::metadata(abs)
            .map_err(|e| format!("{}: {}", src_rel, e))?
            .len();
        w.peek_write_limits(&zip_path, disk_len)?;
        match crate::folder::EditKind::of(name) {
            Some(crate::folder::EditKind::Markdown) => {
                let raw = std::fs::read(abs).map_err(|e| format!("{}: {}", src_rel, e))?;
                let text = folder.read_raw(src_rel)?;
                let editor = crate::folder::to_editor(&text);
                for att in crate::attach::refs(&editor) {
                    let refs = used_attachments.entry(att).or_default();
                    if !refs.iter().any(|r| r == src_rel) {
                        refs.push(src_rel.clone());
                    }
                }
                let depth_changed = src_rel.matches('/').count() != dst_rel.matches('/').count();
                let has_legacy_assets = text.contains(".assets/");
                if (depth_changed || has_legacy_assets) && !crate::attach::refs(&editor).is_empty() {
                    let rewritten = crate::folder::attach_to_links(&editor, dst_rel);
                    w.add_file(&zip_path, rewritten.as_bytes())?;
                } else {
                    w.add_file(&zip_path, &raw)?;
                }
                docs += 1;
            }
            Some(crate::folder::EditKind::MindMap | crate::folder::EditKind::Whiteboard) => {
                let raw = std::fs::read(abs).map_err(|e| format!("{}: {}", src_rel, e))?;
                let text = String::from_utf8_lossy(&raw);
                for att in crate::attach::refs(&text) {
                    let refs = used_attachments.entry(att).or_default();
                    if !refs.iter().any(|r| r == src_rel) {
                        refs.push(src_rel.clone());
                    }
                }
                w.add_file(&zip_path, &raw)?;
                docs += 1;
            }
            None => {
                let raw = std::fs::read(abs).map_err(|e| format!("{}: {}", src_rel, e))?;
                w.add_file(&zip_path, &raw)?;
                if name != crate::folder::DIR_META_FILE {
                    docs += 1;
                }
            }
        }
        on_progress(idx + 1, total, "");
    }

    for (dst_meta_rel, bytes) in partial_meta {
        w.add_file(&format!("data/{}", dst_meta_rel), &bytes)?;
    }
    for empty_dir in empty_dirs {
        w.add_dir(&format!("data/{}/", empty_dir))?;
    }

    let attach_root = folder.root.join(crate::folder::SIDECAR_DIR).join("attachments");
    let mut files = 0usize;
    let mut missing_attachments: Vec<String> = Vec::new();
    let total_att = used_attachments.len();
    for (att_idx, (att, ref_docs)) in used_attachments.iter().enumerate() {
        if att_idx == 0 || (att_idx + 1) % 20 == 0 || att_idx + 1 == total_att {
            on_progress(att_idx + 1, total_att, "正在打包附件…");
        }
        let disk = crate::attach::sharded(&attach_root, att)
            .filter(|p| p.is_file())
            .or_else(|| crate::attach::path_of(&attach_root, att).filter(|p| p.is_file()))
            .or_else(|| folder.find_picture(att));
        let docs_label = ref_docs.join("、");
        if let Some(p) = disk {
            match std::fs::metadata(&p) {
                Ok(meta) => {
                    let shard = crate::attach::shard_of(att).unwrap_or_default();
                    let zip_path = format!("data/{}/attachments/{}{}", crate::folder::SIDECAR_DIR, shard, att);
                    w.peek_write_limits(&zip_path, meta.len())?;
                    match std::fs::read(&p) {
                        Ok(bytes) => {
                            w.add_file(&zip_path, &bytes)?;
                            files += 1;
                        }
                        Err(e) => {
                            missing_attachments.push(format!("{att}（引用文档：{docs_label}）：读取失败（{e}）"));
                        }
                    }
                }
                Err(e) => {
                    missing_attachments.push(format!("{att}（引用文档：{docs_label}）：无法读取元数据（{e}）"));
                }
            }
        } else {
            missing_attachments.push(format!("{att}（引用文档：{docs_label}）：附件文件不存在"));
        }
    }

    on_progress(total, total, "正在写入压缩包，请稍候…");

    let created = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let manifest = json!({
        "format": DIR_FORMAT,
        "version": 1,
        "app_version": env!("CARGO_PKG_VERSION"),
        "created": created,
        "library": {
            "title": title,
            "kind": "folder",
            "source": "",
            "exts": folder.filter.exts,
            "max_mb": folder.filter.max_mb,
        },
        "scope": if is_whole { "library" } else { "nodes" },
    });
    w.finish(&manifest)?;
    Ok(DirExportReport { docs, files, missing_attachments })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictPolicy {
    /// Keep both files by renaming the newly imported file (e.g. `note (2).md`).
    KeepBoth,
    /// Keep existing file and skip the conflicting imported file.
    KeepExisting,
    /// Overwrite existing file with the newly imported file.
    Overwrite,
}

impl ConflictPolicy {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "keep_both" => Some(Self::KeepBoth),
            "keep_existing" => Some(Self::KeepExisting),
            "overwrite" => Some(Self::Overwrite),
            _ => None,
        }
    }
}

impl Package {
    /// Verify SHA-256 checksums recorded in `manifest["hashes"]`, if present.
    /// Legacy packages without a `hashes` map remain accepted for backwards compatibility.
    pub fn verify_hashes(&mut self) -> Result<(), String> {
        let Some(map) = self.manifest.get("hashes").and_then(|v| v.as_object()).cloned() else {
            return Ok(());
        };
        for (name, expected_val) in map {
            let Some(expected) = expected_val.as_str() else {
                return Err(format!("数据包校验清单格式无效（{}）", name));
            };
            let entry = self
                .archive
                .by_name(&name)
                .map_err(|_| format!("数据包不完整，缺少校验条目：{}", name))?;
            let (actual, _) = crate::sha256::hex_of_reader(entry)
                .map_err(|e| format!("读取数据包条目失败（{}）：{}", name, e))?;
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(format!(
                    "数据包文件校验失败（{}）：内容已损坏或被篡改",
                    name
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct PackageImportSimulation {
    pub can_import: bool,
    pub docs: usize,
    pub attachments: usize,
    pub total_bytes: u64,
    pub package_id: Option<String>,
    pub dest_non_empty: bool,
    pub blocking_errors: Vec<String>,
    pub warnings: Vec<String>,
    pub conflict_files: Vec<String>,
}

/// Perform a read-only dry-run simulation of importing `pkg` (either `.smartdir`
/// or `.smartlib`) without creating directories or writing any files on disk.
pub fn simulate_package_import(
    pkg: &mut Package,
    dest_dir: Option<&Path>,
) -> Result<PackageImportSimulation, String> {
    let mut sim = PackageImportSimulation {
        can_import: true,
        ..Default::default()
    };
    if let Err(e) = pkg.verify_hashes() {
        sim.blocking_errors.push(e);
    }

    if pkg.is_dir_package() {
        let names = pkg.names();
        let mut total_bytes: u64 = 0;
        for name in &names {
            let Some(rel) = name.strip_prefix("data/") else {
                continue;
            };
            let clean_rel = rel.trim_end_matches('/');
            if clean_rel.is_empty() {
                continue;
            }
            if clean_rel.starts_with('/')
                || clean_rel.contains('\\')
                || clean_rel
                    .split('/')
                    .any(|s| s == ".." || s.contains(':') || is_forbidden_dir_segment(s))
            {
                sim.blocking_errors
                    .push(format!("数据包里有不安全的路径：{}", rel));
                continue;
            }
            if rel.ends_with('/') {
                continue;
            }
            if let Ok(entry) = pkg.archive.by_name(name) {
                let sz = entry.size();
                if sz > MAX_ENTRY_BYTES {
                    sim.blocking_errors.push(format!(
                        "条目 {} 超过单文件大小上限（{} MB）",
                        rel,
                        MAX_ENTRY_BYTES / (1024 * 1024)
                    ));
                }
                total_bytes = total_bytes.saturating_add(sz);
            }
            let is_meta_file = clean_rel == crate::folder::DIR_META_FILE
                || clean_rel.ends_with(&format!("/{}", crate::folder::DIR_META_FILE));
            if clean_rel.starts_with(&format!("{}/attachments/", crate::folder::SIDECAR_DIR)) {
                sim.attachments += 1;
            } else if !is_meta_file {
                sim.docs += 1;
            }
            // `.meta.json` is metadata that is always merged, never a user-data file conflict.
            if !is_meta_file {
                if let Some(dest) = dest_dir {
                    let target = clean_rel
                        .split('/')
                        .filter(|s| !s.is_empty())
                        .fold(dest.to_path_buf(), |p, s| p.join(s));
                    if target.exists() && sim.conflict_files.len() < 20 {
                        sim.conflict_files.push(clean_rel.to_string());
                    }
                }
            }
        }
        if total_bytes > MAX_PACKAGE_BYTES {
            sim.blocking_errors.push(format!(
                "数据包解压后超过大小上限（{} GB）",
                MAX_PACKAGE_BYTES / (1024 * 1024 * 1024)
            ));
        }
        sim.total_bytes = total_bytes;
        if let Ok(raw) = pkg.read_text(&format!("data/{}", crate::folder::DIR_META_FILE)) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if let Some(id) = val
                    .get(".")
                    .and_then(|v| v.get("id"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    sim.package_id = Some(id.to_string());
                }
            }
        }
        if let Some(dest) = dest_dir {
            if dest.exists() {
                if !dest.is_dir() {
                    sim.blocking_errors
                        .push(format!("目标路径不是文件夹：{}", dest.display()));
                } else if let Ok(mut rd) = std::fs::read_dir(dest) {
                    if rd.next().is_some() {
                        sim.dest_non_empty = true;
                    }
                }
            }
        }
    } else {
        let names: std::collections::HashSet<String> = pkg.names().into_iter().collect();
        let mut total_bytes: u64 = 0;
        for name in &names {
            if let Some(file) = name.strip_prefix("attachments/") {
                if crate::attach::is_name(file) {
                    sim.attachments += 1;
                    if let Ok(entry) = pkg.archive.by_name(name) {
                        total_bytes = total_bytes.saturating_add(entry.size());
                    }
                }
            }
        }
        fn walk_nodes(
            nodes: &[Value],
            names: &std::collections::HashSet<String>,
            pkg: &mut Package,
            sim: &mut PackageImportSimulation,
            total_bytes: &mut u64,
        ) {
            for node in nodes {
                sim.docs += 1;
                let has_structured = node["mindmap"].is_string() || node["whiteboard"].is_string();
                let is_legacy = matches!(node["legacy"].as_str(), Some("html") | Some("kmind"));
                for field in ["mindmap", "whiteboard", "file"] {
                    if field == "file" && has_structured {
                        continue;
                    }
                    if let Some(path) = node.get(field).and_then(|v| v.as_str()) {
                        if !names.contains(path) {
                            let title = node["title"].as_str().unwrap_or("（无标题）");
                            sim.blocking_errors
                                .push(format!("节点「{}」引用的文件不存在：{}", title, path));
                        } else if field == "file" && is_legacy {
                            if let Ok(entry) = pkg.archive.by_name(path) {
                                let sz = entry.size();
                                if sz > MAX_ENTRY_BYTES {
                                    sim.blocking_errors.push(format!(
                                        "条目 {} 超过单文件大小上限（{} MB）",
                                        path,
                                        MAX_ENTRY_BYTES / (1024 * 1024)
                                    ));
                                }
                                *total_bytes = total_bytes.saturating_add(sz);
                            }
                        } else {
                            // Verify UTF-8 readability & decompression size just like real import.
                            match pkg.read_text(path) {
                                Ok(text) => {
                                    *total_bytes = total_bytes.saturating_add(text.len() as u64);
                                }
                                Err(e) => {
                                    let title = node["title"].as_str().unwrap_or("（无标题）");
                                    sim.blocking_errors
                                        .push(format!("节点「{}」的正文无法读取（{}）：{}", title, path, e));
                                }
                            }
                        }
                    }
                }
                if let Some(children) = node.get("children").and_then(|v| v.as_array()) {
                    walk_nodes(children, names, pkg, sim, total_bytes);
                }
            }
        }
        let nodes = pkg.manifest["nodes"].as_array().cloned().unwrap_or_default();
        walk_nodes(&nodes, &names, pkg, &mut sim, &mut total_bytes);
        if total_bytes > MAX_PACKAGE_BYTES {
            sim.blocking_errors.push(format!(
                "数据包解压后超过大小上限（{} GB）",
                MAX_PACKAGE_BYTES / (1024 * 1024 * 1024)
            ));
        }
        sim.total_bytes = total_bytes;
        if let Some(id) = pkg.manifest["library"]["id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            sim.package_id = Some(id.to_string());
        }
    }

    sim.can_import = sim.blocking_errors.is_empty();
    Ok(sim)
}

/// Allocate a non-conflicting sibling path when `ConflictPolicy::KeepBoth` is chosen,
/// preserving compound suffixes such as `.map.json` and `.board.json`.
fn unique_keep_both_path(target: &Path) -> std::path::PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new(""));
    let file_name = target
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let lower = file_name.to_ascii_lowercase();
    let (stem, ext) = if lower.ends_with(".map.json") {
        (&file_name[..file_name.len() - 9], &file_name[file_name.len() - 9..])
    } else if lower.ends_with(".board.json") {
        (&file_name[..file_name.len() - 11], &file_name[file_name.len() - 11..])
    } else if let Some(dot) = file_name.rfind('.') {
        if dot > 0 {
            (&file_name[..dot], &file_name[dot..])
        } else {
            (file_name.as_str(), "")
        }
    } else {
        (file_name.as_str(), "")
    };
    for n in 2usize.. {
        let cand = parent.join(format!("{stem} ({n}){ext}"));
        if !cand.exists() {
            return cand;
        }
    }
    unreachable!()
}

/// Extract a `.smartdir` package into `dest`. `dest` must exist and be completely empty.
pub fn extract_dir_package(pkg: &mut Package, dest: &Path) -> Result<usize, String> {
    if !pkg.is_dir_package() {
        return Err("这不是文件夹数据包（.smartdir）".into());
    }
    if !dest.is_dir() {
        return Err(format!("目标文件夹不存在：{}", dest.display()));
    }
    let mut iter = std::fs::read_dir(dest).map_err(|e| format!("{}: {}", dest.display(), e))?;
    if iter.next().is_some() {
        return Err("目标文件夹不为空，请选择一个空目录".into());
    }
    let res = extract_dir_package_with_policy(pkg, dest, ConflictPolicy::Overwrite);
    if res.is_err() {
        // `dest` was verified empty before extraction; clean up partial output so retry can reuse it.
        if let Ok(rd) = std::fs::read_dir(dest) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    let _ = crate::git_package::remove_dir_all_force(&p);
                } else {
                    let _ = std::fs::remove_file(&p);
                }
            }
        }
    }
    res
}

/// Merge an incoming `.meta.json` object into an existing `.meta.json` object,
/// remapping renamed entries (under `ConflictPolicy::KeepBoth`) to their final
/// filenames and skipping entries excluded by `ConflictPolicy::KeepExisting`.
fn merge_dir_meta_json(
    existing_raw: Option<&str>,
    incoming_raw: &str,
    renamed: &std::collections::HashMap<String, String>,
    skipped: &std::collections::HashSet<String>,
    policy: ConflictPolicy,
) -> Result<Vec<u8>, String> {
    let mut base: serde_json::Map<String, Value> = existing_raw
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let incoming: serde_json::Map<String, Value> = serde_json::from_str::<Value>(incoming_raw)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .ok_or_else(|| "数据包中的 .meta.json 格式无效".to_string())?;

    for (k, v) in incoming {
        if k == "." {
            if let Some(inc_dot) = v.as_object() {
                let mut merged_dot = base
                    .get(".")
                    .and_then(|x| x.as_object())
                    .cloned()
                    .unwrap_or_default();
                for (dk, dv) in inc_dot {
                    if dk == "order" {
                        if let Some(inc_order) = dv.as_array() {
                            let mut order_list: Vec<String> = merged_dot
                                .get("order")
                                .and_then(|o| o.as_array())
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|x| x.as_str().map(String::from))
                                        .collect()
                                })
                                .unwrap_or_default();
                            for item in inc_order.iter().filter_map(|x| x.as_str()) {
                                if skipped.contains(item) {
                                    continue;
                                }
                                let mapped = renamed
                                    .get(item)
                                    .map(String::as_str)
                                    .unwrap_or(item);
                                if !order_list.iter().any(|x| x == mapped) {
                                    order_list.push(mapped.to_string());
                                }
                            }
                            merged_dot.insert("order".into(), json!(order_list));
                        }
                    } else if policy == ConflictPolicy::Overwrite || !merged_dot.contains_key(dk) {
                        merged_dot.insert(dk.clone(), dv.clone());
                    }
                }
                base.insert(".".into(), Value::Object(merged_dot));
            }
            continue;
        }
        if k == "list" {
            if let Some(inc_list) = v.as_array() {
                let mut base_list = base
                    .get("list")
                    .and_then(|x| x.as_array())
                    .cloned()
                    .unwrap_or_default();
                let item_name = |item: &Value| -> Option<String> {
                    item.as_object()
                        .and_then(|o| o.get("name"))
                        .and_then(|v| v.as_str())
                        .or_else(|| item.as_str())
                        .map(String::from)
                };
                for item in inc_list {
                    let Some(orig_name) = item_name(item) else {
                        continue;
                    };
                    if skipped.contains(&orig_name) {
                        continue;
                    }
                    let (target_name, entry) = if let Some(new_name) = renamed.get(&orig_name) {
                        let mut cloned = item.clone();
                        if let Some(obj) = cloned.as_object_mut() {
                            obj.insert("name".into(), Value::String(new_name.clone()));
                            // A renamed copy must not inherit the original document's ID
                            // so both documents remain distinct nodes.
                            obj.remove("id");
                            obj.remove("node_id");
                        } else if cloned.is_string() {
                            cloned = Value::String(new_name.clone());
                        }
                        (new_name.clone(), cloned)
                    } else {
                        (orig_name, item.clone())
                    };
                    if let Some(idx) = base_list
                        .iter()
                        .position(|existing| item_name(existing).as_deref() == Some(target_name.as_str()))
                    {
                        if policy == ConflictPolicy::Overwrite
                            || (base_list[idx].is_string() && entry.is_object())
                        {
                            base_list[idx] = entry;
                        }
                    } else {
                        base_list.push(entry);
                    }
                }
                base.insert("list".into(), Value::Array(base_list));
            }
            continue;
        }
        if skipped.contains(&k) {
            continue;
        }
        if let Some(new_name) = renamed.get(&k) {
            let mut cloned = v;
            // A renamed copy must not inherit the original document's ID
            // so both documents remain distinct nodes.
            if let Some(obj) = cloned.as_object_mut() {
                obj.remove("id");
                obj.remove("node_id");
            }
            base.insert(new_name.clone(), cloned);
        } else if policy == ConflictPolicy::Overwrite || !base.contains_key(&k) {
            base.insert(k, v);
        }
    }
    serde_json::to_vec_pretty(&Value::Object(base)).map_err(zerr)
}

enum ExtractUndo {
    CreatedDir(std::path::PathBuf),
    CreatedFile(std::path::PathBuf),
    OverwrittenFile {
        path: std::path::PathBuf,
        orig_bytes: Vec<u8>,
    },
}

fn rollback_extract(undo: Vec<ExtractUndo>) {
    for step in undo.into_iter().rev() {
        match step {
            ExtractUndo::OverwrittenFile { path, orig_bytes } => {
                let _ = std::fs::write(&path, &orig_bytes);
            }
            ExtractUndo::CreatedFile(path) => {
                let _ = std::fs::remove_file(&path);
            }
            ExtractUndo::CreatedDir(dir) => {
                let _ = std::fs::remove_dir(&dir);
            }
        }
    }
}

fn create_dirs_tracked(dir: &Path, undo: &mut Vec<ExtractUndo>) -> Result<(), String> {
    if dir.exists() {
        return Ok(());
    }
    let mut to_create = Vec::new();
    let mut cur = dir;
    while !cur.exists() {
        to_create.push(cur.to_path_buf());
        match cur.parent() {
            Some(p) if !p.as_os_str().is_empty() => cur = p,
            _ => break,
        }
    }
    for d in to_create.into_iter().rev() {
        std::fs::create_dir(&d).map_err(|e| format!("{}: {}", d.display(), e))?;
        undo.push(ExtractUndo::CreatedDir(d));
    }
    Ok(())
}

fn write_file_tracked(
    target: &Path,
    bytes: &[u8],
    undo: &mut Vec<ExtractUndo>,
) -> Result<(), String> {
    if target.exists() {
        let orig_bytes = std::fs::read(target)
            .map_err(|e| format!("{}: {}", target.display(), e))?;
        std::fs::write(target, bytes).map_err(|e| format!("{}: {}", target.display(), e))?;
        undo.push(ExtractUndo::OverwrittenFile {
            path: target.to_path_buf(),
            orig_bytes,
        });
    } else {
        std::fs::write(target, bytes).map_err(|e| format!("{}: {}", target.display(), e))?;
        undo.push(ExtractUndo::CreatedFile(target.to_path_buf()));
    }
    Ok(())
}

/// Extract a `.smartdir` package into `dest` (which may already contain files),
/// resolving any filename conflicts according to the user-chosen [`ConflictPolicy`].
/// `.meta.json` files are always merged (never renamed to `.meta (2).json`), with
/// renamed files' metadata re-keyed to their final filenames. On any write failure,
/// all earlier writes and overwrites in this batch are rolled back so `dest` stays intact.
pub fn extract_dir_package_with_policy(
    pkg: &mut Package,
    dest: &Path,
    policy: ConflictPolicy,
) -> Result<usize, String> {
    if !pkg.is_dir_package() {
        return Err("这不是文件夹数据包（.smartdir）".into());
    }
    if !dest.is_dir() {
        return Err(format!("目标文件夹不存在：{}", dest.display()));
    }
    pkg.verify_hashes()?;
    let names = pkg.names();
    let mut undo: Vec<ExtractUndo> = Vec::new();
    let res = (|| -> Result<usize, String> {
        let mut count = 0usize;
        let mut total: u64 = 0;
        let mut pending_metas: Vec<(String, String, std::path::PathBuf)> = Vec::new();
        let mut renamed_in_dir: std::collections::HashMap<String, std::collections::HashMap<String, String>> =
            std::collections::HashMap::new();
        let mut skipped_in_dir: std::collections::HashMap<String, std::collections::HashSet<String>> =
            std::collections::HashMap::new();

        for name in names {
            let Some(rel) = name.strip_prefix("data/") else { continue };
            if rel.is_empty() {
                continue;
            }
            let is_dir_entry = rel.ends_with('/');
            let clean_rel = rel.trim_end_matches('/');
            if clean_rel.is_empty() {
                continue;
            }
            if clean_rel.starts_with('/')
                || clean_rel.contains('\\')
                || clean_rel
                    .split('/')
                    .any(|s| s == ".." || s.contains(':') || is_forbidden_dir_segment(s))
            {
                return Err(format!("数据包里有不安全的路径：{}", rel));
            }
            let target = clean_rel
                .split('/')
                .filter(|s| !s.is_empty())
                .fold(dest.to_path_buf(), |p, s| p.join(s));
            if is_dir_entry {
                create_dirs_tracked(&target, &mut undo)?;
                continue;
            }
            let (dir_rel, file_name) = match clean_rel.rsplit_once('/') {
                Some((d, f)) => (d.to_string(), f.to_string()),
                None => (String::new(), clean_rel.to_string()),
            };
            // Defer `.meta.json` to Phase 2 so it is always merged using the final
            // renamed/skipped filenames instead of ever creating `.meta (2).json`.
            if file_name == crate::folder::DIR_META_FILE {
                pending_metas.push((dir_rel, name, target));
                continue;
            }
            if let Some(parent) = target.parent() {
                create_dirs_tracked(parent, &mut undo)?;
            }
            let final_target = if target.exists() {
                match policy {
                    ConflictPolicy::KeepExisting => {
                        skipped_in_dir.entry(dir_rel).or_default().insert(file_name);
                        continue;
                    }
                    ConflictPolicy::KeepBoth => {
                        let renamed_path = unique_keep_both_path(&target);
                        if let Some(new_name) = renamed_path
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                        {
                            renamed_in_dir
                                .entry(dir_rel)
                                .or_default()
                                .insert(file_name, new_name);
                        }
                        renamed_path
                    }
                    ConflictPolicy::Overwrite => target,
                }
            } else {
                target
            };
            let bytes = pkg.read_bytes(&name)?;
            total = total.saturating_add(bytes.len() as u64);
            if total > MAX_PACKAGE_BYTES {
                return Err(format!(
                    "数据包解压后超过大小上限（{} GB）",
                    MAX_PACKAGE_BYTES / (1024 * 1024 * 1024)
                ));
            }
            write_file_tracked(&final_target, &bytes, &mut undo)?;
            if !clean_rel.starts_with(&format!("{}/", crate::folder::SIDECAR_DIR)) {
                count += 1;
            }
        }

        // Phase 2: Merge `.meta.json` metadata into each target directory.
        let empty_renamed = std::collections::HashMap::new();
        let empty_skipped = std::collections::HashSet::new();
        for (dir_rel, zip_entry, target) in pending_metas {
            if let Some(parent) = target.parent() {
                create_dirs_tracked(parent, &mut undo)?;
            }
            let raw_bytes = pkg.read_bytes(&zip_entry)?;
            total = total.saturating_add(raw_bytes.len() as u64);
            if total > MAX_PACKAGE_BYTES {
                return Err(format!(
                    "数据包解压后超过大小上限（{} GB）",
                    MAX_PACKAGE_BYTES / (1024 * 1024 * 1024)
                ));
            }
            let incoming_str = String::from_utf8_lossy(&raw_bytes);
            let existing_str = if target.is_file() {
                Some(
                    std::fs::read_to_string(&target)
                        .map_err(|e| format!("{}: {}", target.display(), e))?,
                )
            } else {
                None
            };
            let renamed = renamed_in_dir.get(&dir_rel).unwrap_or(&empty_renamed);
            let skipped = skipped_in_dir.get(&dir_rel).unwrap_or(&empty_skipped);
            let merged = merge_dir_meta_json(
                existing_str.as_deref(),
                &incoming_str,
                renamed,
                skipped,
                policy,
            )?;
            write_file_tracked(&target, &merged, &mut undo)?;
        }
        Ok(count)
    })();
    if res.is_err() {
        rollback_extract(undo);
    }
    res
}

fn is_forbidden_dir_segment(seg: &str) -> bool {
    let trimmed = seg.trim_end_matches(['.', ' ']).to_ascii_lowercase();
    if trimmed == ".git" {
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix("git~") {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    false
}

/// Import a `.smartdir` package into an internal notes library (SQLite).
/// Extracts to a temporary folder, reads via `FolderLibrary` (preserving `.meta.json` order
/// and properties, mind maps, whiteboards, attachments, and converting other documents to Markdown).
pub fn import_dir_into_notes(
    store: &NotesStore,
    pkg: &mut Package,
    parent: Option<i64>,
    wrap: bool,
    attach: &mut AttachFn<'_>,
    props: &mut dyn FnMut(i64, &Dims),
) -> Result<usize, String> {
    import_dir_into_notes_with_meta(store, pkg, parent, wrap, attach, props, &mut |_, _| {})
}

pub fn import_dir_into_notes_with_meta(
    store: &NotesStore,
    pkg: &mut Package,
    parent: Option<i64>,
    wrap: bool,
    attach: &mut AttachFn<'_>,
    props: &mut dyn FnMut(i64, &Dims),
    aliases: &mut dyn FnMut(i64, &[String]),
) -> Result<usize, String> {
    import_dir_into_notes_with_meta_policy(
        store,
        pkg,
        parent,
        wrap,
        ConflictPolicy::KeepBoth,
        attach,
        props,
        aliases,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn import_dir_into_notes_with_meta_policy(
    store: &NotesStore,
    pkg: &mut Package,
    parent: Option<i64>,
    wrap: bool,
    policy: ConflictPolicy,
    attach: &mut AttachFn<'_>,
    props: &mut dyn FnMut(i64, &Dims),
    aliases: &mut dyn FnMut(i64, &[String]),
) -> Result<usize, String> {
    if !pkg.is_dir_package() {
        return Err("这不是文件夹数据包（.smartdir）".into());
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!("smart-library-dir-import-{}-{}", std::process::id(), stamp));
    std::fs::create_dir_all(&tmp).map_err(|e| format!("无法创建临时目录：{}", e))?;
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(tmp.clone());

    extract_dir_package(pkg, &tmp)?;
    let filter = pkg.dir_filter();
    let folder = crate::folder::FolderLibrary::open(&tmp, filter)?;

    // Copy all attachments into the target internal library's attachment store
    fn walk_attachments(dir: &Path, attach: &mut AttachFn<'_>, depth: usize) -> Result<(), String> {
        if depth > crate::folder::MAX_DIR_DEPTH {
            return Err(format!(
                "附件目录层级超过 {} 层：{}",
                crate::folder::MAX_DIR_DEPTH,
                dir.display()
            ));
        }
        let Ok(rd) = std::fs::read_dir(dir) else { return Ok(()) };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                walk_attachments(&e.path(), attach, depth + 1)?;
            } else if ft.is_file() {
                let name = e.file_name().to_string_lossy().into_owned();
                if crate::attach::is_name(&name) {
                    let bytes = std::fs::read(e.path()).map_err(|err| err.to_string())?;
                    attach(&name, bytes)?;
                }
            }
        }
        Ok(())
    }
    walk_attachments(&tmp.join(crate::folder::SIDECAR_DIR).join("attachments"), attach, 0)?;

    #[allow(clippy::too_many_arguments)]
    fn import_folder_children(
        folder: &crate::folder::FolderLibrary,
        rel: &str,
        store: &NotesStore,
        parent: Option<i64>,
        policy: ConflictPolicy,
        n: &mut usize,
        props: &mut dyn FnMut(i64, &Dims),
        aliases: &mut dyn FnMut(i64, &[String]),
        depth: usize,
    ) -> Result<(), String> {
        if depth > crate::folder::MAX_DIR_DEPTH {
            return Err(format!(
                "目录层级超过 {} 层，无法导入：{}",
                crate::folder::MAX_DIR_DEPTH,
                rel
            ));
        }
        for e in folder.children(rel)? {
            let resolved = if e.is_dir {
                let dir_title = if e.title.trim().is_empty() { e.name.as_str() } else { e.title.as_str() };
                resolve_note_conflict(store, parent, dir_title, "", "md", policy)?
            } else {
                let fallback_title = match crate::folder::EditKind::of(&e.name) {
                    Some(crate::folder::EditKind::MindMap) => e.name.strip_suffix(".map.json").unwrap_or(&e.name),
                    Some(crate::folder::EditKind::Whiteboard) => e.name.strip_suffix(".wbd.json").unwrap_or(&e.name),
                    _ => e.name.rsplit_once('.').map(|(s, _)| s).filter(|s| !s.is_empty()).unwrap_or(&e.name),
                };
                let title = if e.title.trim().is_empty() { fallback_title } else { e.title.as_str() };
                let (body, ctype) = match crate::folder::EditKind::of(&e.name) {
                    Some(crate::folder::EditKind::MindMap) => {
                        let text = std::fs::read_to_string(folder.abs(&e.rel)?).map_err(|err| err.to_string())?;
                        (text, crate::mindmap::TYPE)
                    }
                    Some(crate::folder::EditKind::Whiteboard) => {
                        let text = std::fs::read_to_string(folder.abs(&e.rel)?).map_err(|err| err.to_string())?;
                        (text, crate::whiteboard::TYPE)
                    }
                    Some(crate::folder::EditKind::Markdown) => {
                        let text = folder.read_raw(&e.rel)?;
                        (crate::folder::to_editor(&text), "md")
                    }
                    None => {
                        let md = match folder.article(&e.rel, Some(&crate::render::RenderOptions::default())) {
                            Ok(a) => html_to_md(&a.html.unwrap_or_default()),
                            Err(_) => continue,
                        };
                        (md, "md")
                    }
                };
                resolve_note_conflict(store, parent, title, &body, ctype, policy)?
            };
            let Some(id) = resolved else {
                continue;
            };
            *n += 1;
            if let Some(dims) = folder.dir_meta_dims(&e.rel) {
                let cleaned = crate::props::clean(&dims);
                if !cleaned.is_empty() {
                    props(id, &cleaned);
                }
            }
            let names = folder.dir_meta_own_aliases(&e.rel);
            if !names.is_empty() {
                aliases(id, &names);
            }
            if e.is_dir {
                import_folder_children(folder, &e.rel, store, Some(id), policy, n, props, aliases, depth + 1)?;
            }
        }
        Ok(())
    }

    let mut n = 0;
    store.begin()?;
    let done = (|| {
        let mut parent = parent;
        if wrap {
            match resolve_note_conflict(store, parent, &pkg.title(), "", "md", policy)? {
                Some(root) => {
                    let names = folder.dir_meta_own_aliases("");
                    if !names.is_empty() {
                        aliases(root, &names);
                    }
                    parent = Some(root);
                    n += 1;
                }
                None => return Ok(()),
            }
        }
        import_folder_children(&folder, "", store, parent, policy, &mut n, props, aliases, 0)
    })();
    match done {
        Ok(()) => store.commit()?,
        Err(e) => {
            store.rollback();
            return Err(e);
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown;

    const CBETA: &str = concat!(
        "<html><body><div class=\"head h2\">序品</div><p class=\"p\" id=\"x\"><span class=\"lb\" data-lb=\"0001a03\"></span>",
        "如是我聞<span class=\"note\" tabindex=\"0\" data-note=\"1\" data-n=\"1\"><sup>1</sup>",
        "<span class=\"nb-orig\">〔死〕－【三】</span><span class=\"nb-cb\">〔－〕【CB】，死【大】</span></span>。",
        "<span class=\"app v\" data-n=\"1\" title=\"【CB】無；【大】死\">死</span>後<span class=\"hi r-bold\">粗</span>",
        "<br><span class=\"lb\" data-lb=\"0001a04\"></span>下行</p>",
        "<ul class=\"list\"><li class=\"item\">甲</li></ul><p class=\"p quote\">引</p></body></html>"
    );

    #[test]
    fn converts_notes_to_footnotes() {
        let md = html_to_md(CBETA);
        assert!(md.starts_with("## 序品\n\n如是我聞[^1]。死[^2]後**粗**  \n下行"), "{md}");
        assert!(md.contains("- 甲") && md.contains("> 引"), "{md}");
        assert!(md.contains("[^1]: CBETA：〔－〕【CB】，死【大】　原编注：〔死〕－【三】"), "{md}");
        assert!(md.contains("[^2]: 异读：【CB】無；【大】死"), "{md}");
        // and the notes reader shows them again as hover notes
        let h = markdown::to_html(&md);
        assert!(h.contains("data-note=") && !h.contains("[^1]"), "{h}");
    }

    #[test]
    fn imports_an_old_package_without_manifest() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("sl-legacy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("数据包-旧库-20220517_160633.smartlib");
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
        let html = format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><meta period=\"现代\"><meta author=\"甲\"><meta author=\"乙\"><meta library=\"旧库\"><meta catalog=\"目\"><meta album=\"辑一\"></head><body>             <h1 id=\"a1\">文章</h1><p id=\"a2\">人<a data-note=\"@1\" id=\"x\"></a>有三种<a id=\"a-3\"></a>，<a note=\"自写的标注\">见</a>。</p>             <p><img style=\"width:10px\" src=\"data:image/png;base64,{png}\"></p></body></html>"
        );
        let kmind = r#"{"root":{"data":{"text":"根"},"children":[{"data":{"id":"a","text":"枝","resource":["alias"],"hyperlink":"http://x.y","note":"说明"},"children":[{"data":{"text":"叶"}}]}]},"template":"right","metadata":{"id":"x","searchable":["lookup"],"library":["经目对照"],"catalog":["登噶目錄"]}}"#;
        let mut zw = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        let o = zip::write::SimpleFileOptions::default();
        for (n, c) in [("库/", ""), ("库/文/", ""), ("库/文/文章.html", html.as_str()), ("库/图.kmind", kmind), ("库/说明.md", "# 说明

正文"), ("库/x.bin", "?")] {
            if n.ends_with('/') {
                zw.add_directory(n, o).unwrap();
            } else {
                zw.start_file(n, o).unwrap();
                zw.write_all(c.as_bytes()).unwrap();
            }
        }
        zw.finish().unwrap();

        let mut p = Package::open(&path).unwrap();
        assert_eq!(p.title(), "库");
        let store = NotesStore::memory().unwrap();
        let mut pics: Vec<String> = Vec::new();
        let mut with_props: Vec<(i64, Dims)> = Vec::new();
        let n = import_into(&store, &mut p, None, false, &mut |n, _| (pics.push(n.to_string()), Ok(())).1, &mut |id, d| with_props.push((id, d.clone()))).unwrap();
        assert_eq!(n, 4); // 文 / 文章 / 图 / 说明
        let top = store.children(None).unwrap();
        assert_eq!(top.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(), ["文", "图", "说明"]);
        let article = store.children(Some(top[0].id)).unwrap();
        let note = store.get(article[0].id).unwrap().unwrap();
        // the title heading went into the title; marks became footnotes; the picture an attachment
        assert!(note.content.starts_with("人[^1]有三种，[见](") || note.content.starts_with("人[^1]有三种，见[^2]。"), "{}", note.content);
        assert!(note.content.contains("[^1]: 标注 @1") && note.content.contains("[^2]: 自写的标注"), "{}", note.content);
        assert_eq!(pics.len(), 1);
        assert!(note.content.contains(&format!("![](attach:{})", pics[0])), "{}", note.content);
        let dims = &with_props.iter().find(|(id, _)| *id == note.id).unwrap().1;
        assert_eq!(dims.get("period"), Some(&vec!["现代".to_string()]));
        assert_eq!(dims.get("person"), Some(&vec!["甲".to_string(), "乙".to_string()]));
        assert_eq!(dims.get("canon"), Some(&vec!["旧库".to_string()]));
        assert_eq!(dims.get("bulei"), Some(&vec!["目/辑一".to_string()]));
        // the mind map
        let map = store.get(top[1].id).unwrap().unwrap();
        assert_eq!(map.content_type, crate::mindmap::TYPE);
        let v: Value = serde_json::from_str(&map.content).unwrap();
        assert_eq!(v["nodeData"]["topic"], "根");
        let branch = &v["nodeData"]["children"][0];
        assert_eq!((branch["topic"].as_str(), branch["direction"].as_u64(), branch["hyperLink"].as_str()), (Some("枝"), Some(1), Some("http://x.y")));
        assert_eq!(branch["tags"][0], "alias");
        assert_eq!(branch["children"][0]["topic"], "注：说明");
        assert_eq!(branch["children"][1]["topic"], "叶");
        let md = &with_props.iter().find(|(id, _)| *id == map.id).unwrap().1;
        assert_eq!((md.get("canon"), md.get("bulei")), (Some(&vec!["经目对照".to_string()]), Some(&vec!["登噶目錄".to_string()])));
        assert!(!md.contains_key("searchable"));
        assert_eq!(store.get(top[2].id).unwrap().unwrap().content, "正文");
        assert!(Package::open(&dir.join("none.smartlib")).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn writes_and_reads_a_package() {
        let dir = std::env::temp_dir().join(format!("sl-exchange-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.zip");
        let mut w = PackageWriter::create(&path).unwrap();
        let f1 = w.add_doc(&document("甲/乙:丙", "正文 **粗**", "测试库 · 1")).unwrap();
        let f2 = w.add_doc("无标题行的内容").unwrap();
        w.add_file("files/图/a.bin", &[1, 2, 3]).unwrap();
        w.add_file("attachments/0123456789abcdef0123456789abcdef.png", &[9]).unwrap();
        w.add_file("attachments/evil.png", &[9]).unwrap();
        let nodes = vec![json!({
            "title": "甲/乙:丙", "file": f1, "props": { "period": ["唐"], "kind": [], "bogus": ["x"] },
            "children": [ { "title": "子", "file": f2 }, { "title": "夹", "children": [] } ]
        })];
        w.finish(&manifest("测试库", "folder", "C:\\x", "nodes", nodes)).unwrap();

        let mut p = Package::open(&path).unwrap();
        assert_eq!(p.title(), "测试库");
        let store = NotesStore::memory().unwrap();
        let mut got: Vec<(String, Vec<u8>)> = Vec::new();
        let mut with_props: Vec<(i64, Dims)> = Vec::new();
        assert_eq!(
            import_into(&store, &mut p, None, false, &mut |n, b| (got.push((n.to_string(), b)), Ok(())).1, &mut |id, d| with_props.push((id, d.clone())))
                .unwrap(),
            3
        );
        // the node's properties come along (unknown dimensions are dropped; "set to nothing" is kept)
        assert_eq!(with_props.len(), 1);
        assert_eq!(with_props[0].1.get("period"), Some(&vec!["唐".to_string()]));
        assert_eq!(with_props[0].1.get("kind"), Some(&Vec::new()));
        assert!(!with_props[0].1.contains_key("bogus"));
        // only well-formed picture names are handed over
        assert_eq!(got, vec![("0123456789abcdef0123456789abcdef.png".to_string(), vec![9u8])]);
        let top = store.children(None).unwrap();
        assert_eq!(top[0].title, "甲/乙:丙");
        let note = store.get(top[0].id).unwrap().unwrap();
        // the title heading went into the title
        assert!(note.content.starts_with("正文 **粗**") && note.content.contains("来源：测试库"), "{}", note.content);
        assert_eq!(store.children(Some(top[0].id)).unwrap().len(), 2);
        // below a note, with a note for the library around it
        let mut p2 = Package::open(&path).unwrap();
        assert_eq!(import_into(&store, &mut p2, Some(top[0].id), true, &mut |_, _| Ok(()), &mut |_, _| {}).unwrap(), 4);
        let under = store.children(Some(top[0].id)).unwrap();
        assert_eq!(under.last().unwrap().title, "测试库");
        assert_eq!(store.children(Some(under.last().unwrap().id)).unwrap()[0].title, "甲/乙:丙");
        assert!(Package::open(&dir.join("missing.zip")).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod real {
    use super::*;

    /// Needs the old packages: `cargo test -p smart-library-core real_old -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_old_packages() {
        for f in ["数据包-慧灯文集-20220517_160633.smartlib", "数据包-经目信息-20221002_113537.smartlib"] {
            let t = std::time::Instant::now();
            let mut p = Package::open(&std::path::Path::new("C:/Devx/smartLib.d").join(f)).unwrap();
            let store = NotesStore::memory().unwrap();
            let mut pics = 0;
            let n = import_into(&store, &mut p, None, false, &mut |_, _| (pics += 1, Ok(())).1, &mut |_, _| {}).unwrap();
            println!("{} -> {} notes, {} pictures, {:?}, top {:?}", p.title(), n, pics, t.elapsed(), store.children(None).unwrap().iter().take(6).map(|r| r.title.clone()).collect::<Vec<_>>());
            let rows = store.rows().unwrap();
            let md = rows.len();
            println!("rows {}", md);
            for r in store.rows().unwrap() {
                let note = store.get(r.id).unwrap().unwrap();
                if note.title.starts_with("二谛") || note.title.starts_with("2011.04") {
                    let c = &note.content;
                    let at = c.find("![](").or(c.find("[^1]")).unwrap_or(0);
                    let from = (0..=at.saturating_sub(40)).rev().find(|i| c.is_char_boundary(*i)).unwrap_or(0);
                    println!("== {} ({} chars)
{}
...
{}", note.title, c.len(), c.chars().take(80).collect::<String>(), c[from..].chars().take(200).collect::<String>());
                    println!("tail: {}", c.chars().rev().take(60).collect::<Vec<_>>().into_iter().rev().collect::<String>());
                }
            }
        }
    }

    /// Needs the test data: `cargo test -p smart-library-core real_volume -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_volume_to_markdown() {
        let p = std::path::Path::new("C:/Devx/smartLib.d/bookcase.zip");
        let bc = crate::bookcase::Bookcase::open(Box::new(crate::source::ZipSource::open(p).unwrap())).unwrap();
        let vols = bc.volumes("T0262");
        let v = vols.iter().find(|v| v.exists).unwrap();
        let html = bc.volume_html(&v.path, &crate::render::RenderOptions::default()).unwrap().html;
        let md = html_to_md(&html);
        println!("{} chars, {} footnotes\n{}", md.len(), md.matches("]: ").count(), md.chars().take(1500).collect::<String>());
        assert!(md.contains("[^1]"));
        let back = crate::markdown::to_html(&md);
        assert!(back.contains("data-note="));
    }

    #[test]
    fn smartdir_export_extract_and_import_notes() {
        let base = std::env::temp_dir().join(format!("sl-smartdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        std::fs::create_dir_all(src.join("专题/子节")).unwrap();
        std::fs::create_dir_all(src.join(".smart-library/attachments/5c/99")).unwrap();
        std::fs::create_dir_all(src.join(".smart-library/trash")).unwrap();
        std::fs::write(src.join(".smart-library/trash/deleted.md"), "deleted").unwrap();

        let used_pic = "5c9907840123456789abcdef01234567.png";
        let unused_pic = "5c9900000123456789abcdef01234567.png";
        std::fs::write(src.join(".smart-library/attachments/5c/99").join(used_pic), [1, 2, 3]).unwrap();
        std::fs::write(src.join(".smart-library/attachments/5c/99").join(unused_pic), [9, 9]).unwrap();

        std::fs::write(
            src.join("专题/.meta.json"),
            r#"{"*": {"canon": "测试藏"}, "list": [{"name": "子节"}, {"name": "说明.md", "period": "现代", "aliases": ["使用指南"]}]}"#,
        ).unwrap();
        std::fs::write(src.join("专题/子节/.meta.json"), r#"{".":{"aliases":["子目录别名"]}}"#).unwrap();
        std::fs::write(
            src.join("专题/说明.md"),
            format!("正文 ![]( ../.smart-library/attachments/5c/99/{})\n![](../.smart-library/attachments/5c/99/{})", used_pic, used_pic),
        ).unwrap();
        std::fs::write(
            src.join("专题/子节/图.map.json"),
            crate::mindmap::new_data("图"),
        ).unwrap();
        std::fs::write(src.join("其他.txt"), "其他文本").unwrap();

        let folder = crate::folder::FolderLibrary::open(&src, crate::folder::FolderFilter::default()).unwrap();

        // 1. Partial export of single directory "专题"
        let pkg_path = base.join("topic.smartdir");
        let rep = export_folder_dir(&folder, "专题", &["专题".to_string()], false, &pkg_path, &mut |_, _, _| {}).unwrap();
        assert_eq!(rep.files, 1); // only used_pic, not unused_pic or trash
        assert!(rep.docs >= 2);

        let mut pkg = Package::open(&pkg_path).unwrap();
        assert!(pkg.is_dir_package());
        assert_eq!(pkg.title(), "专题");

        // 2. Extract to non-empty dir fails
        let nonempty = base.join("nonempty");
        std::fs::create_dir_all(&nonempty).unwrap();
        std::fs::write(nonempty.join("x.txt"), "x").unwrap();
        assert!(extract_dir_package(&mut pkg, &nonempty).is_err());

        // 3. Extract to empty dir succeeds and rewrites markdown attachment link depth
        let dest = base.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        extract_dir_package(&mut pkg, &dest).unwrap();
        assert!(!dest.join(".smart-library/trash").exists());
        assert!(dest.join(".smart-library/attachments/5c/99").join(used_pic).is_file());
        assert!(!dest.join(".smart-library/attachments/5c/99").join(unused_pic).exists());
        assert!(dest.join(".meta.json").is_file());
        let extracted_md = std::fs::read_to_string(dest.join("说明.md")).unwrap();
        assert!(extracted_md.contains(&format!("](.smart-library/attachments/5c/99/{})", used_pic)), "{}", extracted_md);
        assert!(!extracted_md.contains("](../.smart-library/"));

        // 4. Import .smartdir into internal notes library
        let store = NotesStore::memory().unwrap();
        let mut pics = Vec::new();
        let mut props_got: Vec<(i64, Dims)> = Vec::new();
        let mut pkg2 = Package::open(&pkg_path).unwrap();
        let mut aliases = std::collections::HashMap::new();
        let count = import_dir_into_notes_with_meta(
            &store,
            &mut pkg2,
            None,
            false,
            &mut |n, b| { pics.push((n.to_string(), b)); Ok(()) },
            &mut |id, d| props_got.push((id, d.clone())),
            &mut |id, names| { aliases.insert(id, names.to_vec()); },
        ).unwrap();
        assert_eq!(count, 3); // 子节 + 图 + 说明
        assert_eq!(pics.len(), 1);
        assert_eq!(pics[0].0, used_pic);
        let top = store.children(None).unwrap();
        assert_eq!(top[0].title, "子节");
        assert_eq!(top[1].title, "说明");
        assert_eq!(aliases[&top[0].id], ["子目录别名"]);
        assert_eq!(aliases[&top[1].id], ["使用指南"]);
        let note = store.get(top[1].id).unwrap().unwrap();
        assert!(note.content.contains(&format!("![](attach:{})", used_pic)), "{}", note.content);
        let note_dims = &props_got.iter().find(|(id, _)| *id == note.id).unwrap().1;
        assert_eq!(note_dims.get("canon"), Some(&vec!["测试藏".to_string()]));
        assert_eq!(note_dims.get("period"), Some(&vec!["现代".to_string()]));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn import_dir_into_notes_preserves_gbk_markdown_and_writer_enforces_limits() {
        let base = std::env::temp_dir().join(format!("smart-library-gbk-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        std::fs::create_dir_all(&src).unwrap();

        // Write a GBK-encoded markdown file ("# 中文标题\n\n这是中文正文。")
        let (gbk_bytes, _, had_errors) = encoding_rs::GBK.encode("# 中文标题\n\n这是中文正文。");
        assert!(!had_errors);
        std::fs::write(src.join("gbk.md"), gbk_bytes.as_ref()).unwrap();

        let folder = crate::folder::FolderLibrary::open(&src, crate::folder::FolderFilter::default()).unwrap();
        let pkg_path = base.join("gbk.smartdir");
        export_folder_dir(&folder, "GBK 测试", &[], true, &pkg_path, &mut |_, _, _| {}).unwrap();

        let store = NotesStore::memory().unwrap();
        let mut pkg = Package::open(&pkg_path).unwrap();
        let count = import_dir_into_notes(
            &store,
            &mut pkg,
            None,
            false,
            &mut |_, _| Ok(()),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(count, 1);
        let top = store.children(None).unwrap();
        let note = store.get(top[0].id).unwrap().unwrap();
        assert!(note.content.contains("中文标题"), "got: {}", note.content);
        assert!(note.content.contains("这是中文正文"), "got: {}", note.content);
        assert!(!note.content.contains('\u{FFFD}'), "must not contain replacement char: {}", note.content);

        // Partial export of a single GBK Markdown file with an image in a subdirectory (depth changes)
        let sub_dir = src.join("sub");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let pic = "5c990784000000000000000000000001.png";
        let pic_dir = src.join(".smart-library/attachments/5c/99");
        std::fs::create_dir_all(&pic_dir).unwrap();
        std::fs::write(pic_dir.join(pic), b"pngdata").unwrap();
        let sub_md = format!(
            "# 子目录中文\n\n![](../.smart-library/attachments/5c/99/{})\n",
            pic
        );
        let (sub_gbk, _, _) = encoding_rs::GBK.encode(&sub_md);
        std::fs::write(sub_dir.join("pic.md"), sub_gbk.as_ref()).unwrap();
        let folder2 = crate::folder::FolderLibrary::open(&src, crate::folder::FolderFilter::default()).unwrap();
        let single_pkg = base.join("single-gbk.smartdir");
        export_folder_dir(&folder2, "单篇GBK", &["sub/pic.md".to_string()], false, &single_pkg, &mut |_, _, _| {}).unwrap();
        let extract_dir = base.join("single-out");
        std::fs::create_dir_all(&extract_dir).unwrap();
        let mut spkg = Package::open(&single_pkg).unwrap();
        extract_dir_package(&mut spkg, &extract_dir).unwrap();
        let exported_md = std::fs::read_to_string(extract_dir.join("pic.md")).unwrap();
        assert!(exported_md.contains("子目录中文"), "got: {}", exported_md);
        assert!(!exported_md.contains('\u{FFFD}'), "must not contain replacement char: {}", exported_md);

        // Writer enforces single-entry and total-package limits
        let lim_path = base.join("lim.smartdir");
        let mut lim_w = PackageWriter::create(&lim_path).unwrap();
        lim_w.max_entry_bytes = 16;
        lim_w.max_package_bytes = 24;
        assert!(lim_w.add_file("files/too-big.bin", &[0u8; 17]).is_err());
        lim_w.add_file("files/a.bin", &[0u8; 16]).unwrap();
        assert!(lim_w.add_file("files/b.bin", &[0u8; 9]).is_err());
        drop(lim_w);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rewrite_imported_note_links_preserves_unexported_external_targets() {
        let mut id_map = std::collections::HashMap::new();
        id_map.insert(10, 50);
        let md = "[exported](smartlib://open?lib=src&node=10) and [outside](smartlib://open?lib=src&node=999)";
        let rewritten = rewrite_imported_note_links(md, Some("src"), Some("dst"), &id_map);
        assert!(
            rewritten.contains("smartlib://open?lib=dst&node=50"),
            "mapped note link must be rewritten: {rewritten}"
        );
        assert!(
            rewritten.contains("smartlib://open?lib=src&node=999"),
            "unexported note link outside id_map must keep original lib=src: {rewritten}"
        );
    }

    #[test]
    fn extract_dir_package_rejects_git_directory_injection() {
        let base = std::env::temp_dir().join(format!(
            "smart-library-smartdir-git-{}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        for bad_entry in ["data/.git/config", "data/.git./config", "data/sub/GIT~1/config"] {
            let pkg_path = base.join("evil.smartdir");
            let dest = base.join("out");
            let _ = std::fs::remove_dir_all(&dest);
            std::fs::create_dir_all(&dest).unwrap();
            let mut w = PackageWriter::create(&pkg_path).unwrap();
            w.add_file(bad_entry, b"[core]\n\tfsmonitor = calc\n").unwrap();
            w.finish(&serde_json::json!({
                "format": "smart-library-dir",
                "version": 1,
                "title": "Evil",
            }))
            .unwrap();
            let mut pkg = Package::open(&pkg_path).unwrap();
            let err = extract_dir_package(&mut pkg, &dest).unwrap_err();
            assert!(err.contains("不安全的路径"), "expected rejection for {bad_entry}, got {err}");
            assert!(!dest.join(".git").exists());
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn export_folder_dir_excludes_output_and_reports_missing_attachments() {
        let base = std::env::temp_dir().join(format!(
            "sl-export-self-and-missing-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let src = base.join("src");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&src).unwrap();

        let mut lib = crate::folder::FolderLibrary::open(&src, crate::folder::FolderFilter::default()).unwrap();
        lib.writable = true;
        let doc = lib.create("", Some("带图"), crate::folder::EditKind::Markdown).unwrap();
        let pic = lib.store_picture(&doc, b"\x89PNG\r\n\x1a\n123", "image/png").unwrap();
        let st = lib.stamp(&doc).unwrap();
        lib.write_edit(&doc, &format!("# 带图\n\n![x](attach:{pic})\n"), Some(&st)).unwrap();
        // Remove the attachment from disk to simulate a missing image.
        let pic_disk = lib.find_picture(&pic).unwrap();
        std::fs::remove_file(&pic_disk).unwrap();

        // Export twice into the source folder itself (`src/daily.smartdir`).
        let out_inside = src.join("daily.smartdir");
        let rep1 = export_folder_dir(&lib, "每日", &[], true, &out_inside, &mut |_, _, _| {}).unwrap();
        assert_eq!(rep1.missing_attachments.len(), 1);
        assert!(rep1.missing_attachments[0].contains(&pic));
        assert!(rep1.missing_attachments[0].contains(&doc));

        let rep2 = export_folder_dir(&lib, "每日", &[], true, &out_inside, &mut |_, _, _| {}).unwrap();
        assert_eq!(rep2.missing_attachments.len(), 1);
        let pkg = Package::open(&out_inside).unwrap();
        assert!(
            !pkg.names().iter().any(|n| n.ends_with("daily.smartdir")),
            "re-exporting into source dir must not pack previous daily.smartdir: {:?}",
            pkg.names()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn concurrent_package_writers_preserve_target_and_export_keeps_user_tmp_file() {
        let base = std::env::temp_dir().join(format!(
            "sl-export-exclusive-tmp-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let src = base.join("src");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&src).unwrap();

        // 1. Two interleaved PackageWriters targeting the same output file use distinct temp files
        //    and both finish cleanly without deleting the target.
        let dest = base.join("shared.smartlib");
        let mut w1 = PackageWriter::create(&dest).unwrap();
        let mut w2 = PackageWriter::create(&dest).unwrap();
        assert_ne!(w1.tmp_path(), w2.tmp_path());
        w1.add_doc("# first").unwrap();
        w2.add_doc("# second").unwrap();
        w1.finish(&manifest("First", "notes", "", "library", vec![])).unwrap();
        w2.finish(&manifest("Second", "notes", "", "library", vec![])).unwrap();
        assert!(dest.is_file(), "target export file must remain intact after concurrent writes");

        // 2. A user file named `daily.smartdir.tmp` inside the source dir must NOT be excluded.
        std::fs::write(src.join("daily.smartdir.tmp"), b"user file").unwrap();
        let lib = crate::folder::FolderLibrary::open(&src, crate::folder::FolderFilter::default()).unwrap();
        let out_inside = src.join("daily.smartdir");
        export_folder_dir(&lib, "每日", &[], true, &out_inside, &mut |_, _, _| {}).unwrap();
        let pkg = Package::open(&out_inside).unwrap();
        assert!(
            pkg.names().iter().any(|n| n == "data/daily.smartdir.tmp"),
            "user file daily.smartdir.tmp must be preserved in archive: {:?}",
            pkg.names()
        );

        // 3. Dry-run simulate_package_import detects non-empty destination & conflicting file without writing,
        //    and ConflictPolicy resolves conflicts as chosen by the user.
        let non_empty_dest = base.join("dest-non-empty");
        std::fs::create_dir_all(&non_empty_dest).unwrap();
        std::fs::write(non_empty_dest.join("daily.smartdir.tmp"), b"existing").unwrap();
        let mut pkg_sim = Package::open(&out_inside).unwrap();
        assert!(pkg_sim.manifest["hashes"].is_object(), "exported package must include SHA-256 hashes");
        pkg_sim.verify_hashes().unwrap();
        let sim = simulate_package_import(&mut pkg_sim, Some(&non_empty_dest)).unwrap();
        assert!(sim.can_import);
        assert!(sim.dest_non_empty);
        assert!(sim.conflict_files.iter().any(|f| f == "daily.smartdir.tmp"));

        // 3a. KeepBoth preserves existing file and writes a renamed copy.
        extract_dir_package_with_policy(&mut pkg_sim, &non_empty_dest, ConflictPolicy::KeepBoth).unwrap();
        assert_eq!(std::fs::read(non_empty_dest.join("daily.smartdir.tmp")).unwrap(), b"existing");
        assert_eq!(std::fs::read(non_empty_dest.join("daily.smartdir (2).tmp")).unwrap(), b"user file");

        // 3b. KeepExisting skips conflicting file.
        let dest_keep_old = base.join("dest-keep-old");
        std::fs::create_dir_all(&dest_keep_old).unwrap();
        std::fs::write(dest_keep_old.join("daily.smartdir.tmp"), b"keep-old").unwrap();
        extract_dir_package_with_policy(&mut pkg_sim, &dest_keep_old, ConflictPolicy::KeepExisting).unwrap();
        assert_eq!(std::fs::read(dest_keep_old.join("daily.smartdir.tmp")).unwrap(), b"keep-old");
        assert!(!dest_keep_old.join("daily.smartdir (2).tmp").exists());

        // 3c. Overwrite replaces conflicting file with imported content.
        extract_dir_package_with_policy(&mut pkg_sim, &dest_keep_old, ConflictPolicy::Overwrite).unwrap();
        assert_eq!(std::fs::read(dest_keep_old.join("daily.smartdir.tmp")).unwrap(), b"user file");

        // 4. Dry-run on an empty destination passes and does not create files.
        let empty_dest = base.join("dest-empty");
        let sim_ok = simulate_package_import(&mut pkg_sim, Some(&empty_dest)).unwrap();
        assert!(sim_ok.can_import);
        assert!(!empty_dest.exists(), "dry-run must not create destination directory");

        // 5. PackageWriter must refuse to overwrite an existing directory (preserving its files).
        let dir_target = base.join("export.smartlib");
        std::fs::create_dir_all(&dir_target).unwrap();
        std::fs::write(dir_target.join("my.md"), "# Keep\n").unwrap();
        assert!(PackageWriter::create(&dir_target).is_err());
        assert!(dir_target.join("my.md").is_file());

        // 6. simulate_package_import must reject a .smartlib with non-UTF-8 Markdown body.
        let bad_utf8_pkg = base.join("bad-utf8.smartlib");
        {
            let mut w = PackageWriter::create(&bad_utf8_pkg).unwrap();
            w.add_file("docs/000001.md", &[0xff, 0xfe, 0x00]).unwrap();
            w.finish(&manifest(
                "BadUTF8",
                "notes",
                "",
                "library",
                vec![json!({ "title": "坏正文", "file": "docs/000001.md" })],
            ))
            .unwrap();
        }
        let mut p_bad = Package::open(&bad_utf8_pkg).unwrap();
        let sim_bad = simulate_package_import(&mut p_bad, None).unwrap();
        assert!(!sim_bad.can_import, "non-UTF-8 smartlib body must fail dry-run preflight");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dir_overwrite_rollback_on_midway_failure() {
        let base = std::env::temp_dir().join(format!(
            "smart-library-dir-overwrite-rollback-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let src = base.join("src");
        let dest = base.join("dest");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dest).unwrap();

        std::fs::write(src.join("a.md"), b"new-a").unwrap();
        std::fs::write(src.join("b.md"), b"new-b").unwrap();
        std::fs::write(src.join("c.md"), b"new-c").unwrap();

        let pkg_path = base.join("batch.smartdir");
        let lib = crate::folder::FolderLibrary::open(&src, crate::folder::FolderFilter::default()).unwrap();
        export_folder_dir(&lib, "Batch", &[], true, &pkg_path, &mut |_, _, _| {}).unwrap();

        std::fs::write(dest.join("a.md"), b"old-a").unwrap();
        std::fs::write(dest.join("b.md"), b"old-b").unwrap();

        // Block writing `dest/b.md` while allowing `a.md` to be overwritten first.
        #[cfg(windows)]
        let _lock = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1) // FILE_SHARE_READ only: prevents write/overwrite by another handle
                .open(dest.join("b.md"))
                .unwrap()
        };
        #[cfg(not(windows))]
        {
            // On Unix, replace b.md with a directory so writing to it fails.
            std::fs::remove_file(dest.join("b.md")).unwrap();
            std::fs::create_dir_all(dest.join("b.md")).unwrap();
        }

        let mut pkg = Package::open(&pkg_path).unwrap();
        let err = extract_dir_package_with_policy(&mut pkg, &dest, ConflictPolicy::Overwrite)
            .expect_err("locked/unwritable target file must fail Overwrite extraction");
        assert!(!err.is_empty());

        #[cfg(windows)]
        drop(_lock);

        // Transactional rollback must restore `a.md` to its exact original bytes and remove `c.md`.
        assert_eq!(std::fs::read(dest.join("a.md")).unwrap(), b"old-a");
        #[cfg(windows)]
        assert_eq!(std::fs::read(dest.join("b.md")).unwrap(), b"old-b");
        assert!(!dest.join("c.md").exists(), "newly created file must be rolled back on failure");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dir_keep_both_merges_meta_json_and_remaps_aliases() {
        let base = std::env::temp_dir().join(format!(
            "smart-library-dir-meta-merge-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let src = base.join("src");
        let dest = base.join("dest");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dest).unwrap();

        // Populate source folder using the real FolderLibrary APIs (writes `.meta.json` `list` format).
        std::fs::write(src.join("a.md"), "# Incoming\n").unwrap();
        let src_lib = crate::folder::FolderLibrary::open(&src, crate::folder::FolderFilter::default())
            .unwrap()
            .with_writable(true);
        src_lib.set_dir_meta_title("a.md", Some("新标题")).unwrap();
        src_lib.set_dir_meta_aliases("a.md", &["新别名".to_string()]).unwrap();
        let mut src_dims = Dims::new();
        src_dims.insert("period".into(), vec!["宋".into()]);
        src_lib.set_dir_meta_dims("a.md", &src_dims).unwrap();

        let pkg_path = base.join("meta.smartdir");
        export_folder_dir(&src_lib, "Meta", &[], true, &pkg_path, &mut |_, _, _| {}).unwrap();

        // Populate destination folder using the real FolderLibrary APIs with distinct metadata.
        std::fs::write(dest.join("a.md"), "# Existing\n").unwrap();
        let dest_lib = crate::folder::FolderLibrary::open(&dest, crate::folder::FolderFilter::default())
            .unwrap()
            .with_writable(true);
        dest_lib.set_dir_meta_title("a.md", Some("旧标题")).unwrap();
        dest_lib.set_dir_meta_aliases("a.md", &["旧别名".to_string()]).unwrap();
        let mut dest_dims = Dims::new();
        dest_dims.insert("period".into(), vec!["唐".into()]);
        dest_lib.set_dir_meta_dims("a.md", &dest_dims).unwrap();

        let mut pkg = Package::open(&pkg_path).unwrap();
        let sim = simulate_package_import(&mut pkg, Some(&dest)).unwrap();
        assert!(sim.conflict_files.iter().any(|f| f == "a.md"));
        assert!(
            !sim.conflict_files.iter().any(|f| f == crate::folder::DIR_META_FILE),
            ".meta.json must not be reported as a conflicting user file"
        );

        extract_dir_package_with_policy(&mut pkg, &dest, ConflictPolicy::KeepBoth).unwrap();

        assert_eq!(std::fs::read_to_string(dest.join("a.md")).unwrap(), "# Existing\n");
        assert_eq!(std::fs::read_to_string(dest.join("a (2).md")).unwrap(), "# Incoming\n");
        assert!(
            !dest.join(".meta (2).json").exists(),
            ".meta.json must be merged, never renamed to .meta (2).json"
        );

        // Re-open with FolderLibrary and verify BOTH documents keep their own aliases & props.
        let reloaded = crate::folder::FolderLibrary::open(&dest, crate::folder::FolderFilter::default()).unwrap();
        assert_eq!(reloaded.dir_meta_own_aliases("a.md"), vec!["旧别名".to_string()]);
        assert_eq!(reloaded.dir_meta_dims("a.md").unwrap().get("period"), Some(&vec!["唐".to_string()]));
        assert_eq!(reloaded.dir_meta_own_aliases("a (2).md"), vec!["新别名".to_string()]);
        assert_eq!(reloaded.dir_meta_dims("a (2).md").unwrap().get("period"), Some(&vec!["宋".to_string()]));

        // Also verify KeepExisting preserves old metadata and Overwrite replaces it.
        let dest_keep = base.join("dest-keep");
        std::fs::create_dir_all(&dest_keep).unwrap();
        std::fs::write(dest_keep.join("a.md"), "# Existing\n").unwrap();
        let keep_lib = crate::folder::FolderLibrary::open(&dest_keep, crate::folder::FolderFilter::default())
            .unwrap()
            .with_writable(true);
        keep_lib.set_dir_meta_aliases("a.md", &["旧别名".to_string()]).unwrap();
        keep_lib.set_dir_meta_dims("a.md", &dest_dims).unwrap();
        let mut pkg2 = Package::open(&pkg_path).unwrap();
        extract_dir_package_with_policy(&mut pkg2, &dest_keep, ConflictPolicy::KeepExisting).unwrap();
        let keep_reloaded = crate::folder::FolderLibrary::open(&dest_keep, crate::folder::FolderFilter::default()).unwrap();
        assert_eq!(keep_reloaded.dir_meta_own_aliases("a.md"), vec!["旧别名".to_string()]);
        assert_eq!(keep_reloaded.dir_meta_dims("a.md").unwrap().get("period"), Some(&vec!["唐".to_string()]));

        let mut pkg3 = Package::open(&pkg_path).unwrap();
        extract_dir_package_with_policy(&mut pkg3, &dest_keep, ConflictPolicy::Overwrite).unwrap();
        let ov_reloaded = crate::folder::FolderLibrary::open(&dest_keep, crate::folder::FolderFilter::default()).unwrap();
        assert_eq!(ov_reloaded.dir_meta_own_aliases("a.md"), vec!["新别名".to_string()]);
        assert_eq!(ov_reloaded.dir_meta_dims("a.md").unwrap().get("period"), Some(&vec!["宋".to_string()]));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn notes_import_respects_conflict_policies() {
        let base = std::env::temp_dir().join(format!(
            "smart-library-notes-conflict-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let pkg_path = base.join("meeting.smartlib");
        {
            let mut w = PackageWriter::create(&pkg_path).unwrap();
            let f = w.add_doc("# Meeting\n\nnew body").unwrap();
            w.finish(&manifest(
                "Notes",
                "notes",
                "",
                "selection",
                vec![json!({ "title": "Meeting", "file": f })],
            ))
            .unwrap();
        }

        // 1. KeepExisting skips conflicting note.
        let store1 = NotesStore::open(&base.join("s1.db")).unwrap();
        let orig_id = store1.create(None, "Meeting", "old body").unwrap();
        let mut p1 = Package::open(&pkg_path).unwrap();
        assert_eq!(package_top_level_titles(&mut p1, false), vec!["Meeting"]);
        let n1 = import_into_with_meta_policy(
            &store1,
            &mut p1,
            None,
            false,
            None,
            ConflictPolicy::KeepExisting,
            &mut |_, _| Ok(()),
            &mut |_, _| {},
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(n1, 0);
        let kids1 = store1.children(None).unwrap();
        assert_eq!(kids1.len(), 1);
        assert_eq!(store1.get(orig_id).unwrap().unwrap().content, "old body");

        // 2. Overwrite replaces conflicting note in place.
        let mut p2 = Package::open(&pkg_path).unwrap();
        let n2 = import_into_with_meta_policy(
            &store1,
            &mut p2,
            None,
            false,
            None,
            ConflictPolicy::Overwrite,
            &mut |_, _| Ok(()),
            &mut |_, _| {},
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(n2, 1);
        let kids2 = store1.children(None).unwrap();
        assert_eq!(kids2.len(), 1);
        assert_eq!(store1.get(orig_id).unwrap().unwrap().content, "new body");

        // 3. KeepBoth keeps existing note and creates a renamed copy `Meeting (2)`.
        store1.update(orig_id, None, Some("old body again")).unwrap();
        let mut p3 = Package::open(&pkg_path).unwrap();
        let n3 = import_into_with_meta_policy(
            &store1,
            &mut p3,
            None,
            false,
            None,
            ConflictPolicy::KeepBoth,
            &mut |_, _| Ok(()),
            &mut |_, _| {},
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(n3, 1);
        let kids3 = store1.children(None).unwrap();
        assert_eq!(kids3.len(), 2);
        let titles: Vec<&str> = kids3.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, vec!["Meeting", "Meeting (2)"]);
        assert_eq!(store1.get(kids3[0].id).unwrap().unwrap().content, "old body again");
        assert_eq!(store1.get(kids3[1].id).unwrap().unwrap().content, "new body");

        let _ = std::fs::remove_dir_all(&base);
    }
}

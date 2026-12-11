//! External folder libraries (design-spec 9a): a real folder on disk, linked
//! read-only. Its sub-folders are the tree (listed lazily), and every file
//! that passes the filter (suffix, size) is a document:
//!
//! * text-like files (`txt`, `md`, `html` …) are read as articles, one
//!   paragraph per line, so search, snippets and the reader work as for the
//!   HTML libraries;
//! * any other listed suffix (media, PDF …) is indexed by its "media
//!   information": name, folders, type, size, date. Real tags (ID3, EXIF,
//!   duration) and PDF text need extra crates and come later.
//!
//! A folder library is read-only unless it was linked in read-write mode
//! (design-spec 6.5). Then the files this program saves itself can be edited:
//! `*.md` (Markdown), `*.map.json` (mind map) and `*.wbd.json` (whiteboard).
//! The write operations below (`write_edit`, `create`, `rename`, `delete`) are
//! the only code that changes the folder, and refuse when it is read-only.

use crate::article::{read_article, Article};
use crate::library::IndexDoc;
use crate::render::RenderOptions;
use crate::text::decode_auto;
use std::path::{Path, PathBuf};

mod meta;
mod links_info;
mod edit;
mod node_ids;
mod delete;
mod pictures;
mod restore;
mod docs;
mod dir_meta;
#[cfg(test)]
mod tests;

pub use links_info::{attach_to_links, to_editor};
use links_info::*;
use meta::*;

/// Suffixes read as text.
const TEXT_EXTS: &[&str] = &[
    "txt", "md", "markdown", "html", "htm", "xhtml", "xml", "csv", "tsv", "json", "log", "srt", "vtt", "ini", "yaml", "yml",
];
const HTML_EXTS: &[&str] = &["html", "htm", "xhtml"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderFilter {
    /// lower-case suffixes without the dot
    pub exts: Vec<String>,
    /// files larger than this are left out; 0 = no limit
    pub max_mb: u64,
}

impl Default for FolderFilter {
    fn default() -> Self {
        FolderFilter {
            exts: ["txt", "md", "html", "htm"].map(String::from).to_vec(),
            max_mb: 50,
        }
    }
}

impl FolderFilter {
    /// `"txt, .MD ;html"` -> `["txt", "md", "html"]`
    pub fn parse_exts(s: &str) -> Vec<String> {
        let mut v: Vec<String> = s
            .split(|c: char| c == ',' || c == ';' || c == '，' || c == '；' || c.is_whitespace())
            .map(|e| e.trim().trim_start_matches(['.', '*']).to_lowercase())
            .filter(|e| !e.is_empty())
            .collect();
        v.sort();
        v.dedup();
        v
    }

    fn exclusion(&self, name: &str, size: u64) -> Option<String> {
        if !self.exts.contains(&ext_of(name)) {
            return Some("文件类型未列入收录规则".into());
        }
        if self.too_large(size) {
            return Some(format!("超过单个文件 {} MB 的限制", self.max_mb));
        }
        None
    }

    fn too_large(&self, size: u64) -> bool {
        self.max_mb != 0 && size > self.max_mb.saturating_mul(1024 * 1024)
    }
}

/// The file is read as text (else its media information stands for it).
pub fn is_text(name: &str) -> bool {
    TEXT_EXTS.contains(&ext_of(name).as_str())
}

fn ext_of(name: &str) -> String {
    name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default()
}

fn external_edit_error() -> String {
    "原文件已在本程序之外被修改。本次写入已停止。".into()
}

/// Whether a file name is text this program can show as it is.
pub fn is_text_file(name: &str) -> bool {
    let ext = ext_of(name);
    EditKind::of(name).is_some() || TEXT_EXTS.contains(&ext.as_str())
}

fn stem_of(name: &str) -> &str {
    if let Some(k) = EditKind::of(name) {
        return &name[..name.len() - k.suffix().len()];
    }
    name.rsplit_once('.').map(|(s, _)| s).filter(|s| !s.is_empty()).unwrap_or(name)
}

/// The levels of a path typed in a box (`/` or `\` between them); each one must be a good file name.
pub fn split_path(path: &str) -> Result<Vec<String>, String> {
    let parts: Vec<String> = path.split(['/', '\\']).map(|p| p.trim().to_string()).collect();
    for p in &parts {
        check_name(p)?; // an empty level (`a//b`) is refused too
    }
    Ok(parts)
}

/// The name of a file as the tree shows it: without the suffix (`a.map.json` -> `a`).
pub fn title_of(name: &str) -> &str {
    stem_of(name)
}

/// The folder next to a note that holds its pictures: `<file name>.assets`
/// (`笔记 1.md.assets`).
pub const ASSETS_SUFFIX: &str = ".assets";

fn is_assets_dir(name: &str) -> bool {
    name.strip_suffix(ASSETS_SUFFIX).is_some_and(|n| EditKind::of(n).is_some())
}

/// What an editable file is, told by its suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditKind {
    Markdown,
    MindMap,
    Whiteboard,
}

impl EditKind {
    /// The kind of a file name, if this program can edit it.
    pub fn of(name: &str) -> Option<EditKind> {
        let n = name.to_lowercase();
        [EditKind::MindMap, EditKind::Whiteboard, EditKind::Markdown]
            .into_iter()
            .find(|k| n.ends_with(k.suffix()) && n.len() > k.suffix().len())
    }

    /// `md`, `mindmap`, `whiteboard` (the `kind` the menus and commands use).
    pub fn parse(kind: &str) -> EditKind {
        match kind {
            "mindmap" => EditKind::MindMap,
            "whiteboard" => EditKind::Whiteboard,
            _ => EditKind::Markdown,
        }
    }

    pub fn suffix(self) -> &'static str {
        match self {
            EditKind::Markdown => ".md",
            EditKind::MindMap => ".map.json",
            EditKind::Whiteboard => ".wbd.json",
        }
    }

    /// `content_type` of the reader: empty for Markdown.
    pub fn content_type(self) -> &'static str {
        match self {
            EditKind::Markdown => "",
            EditKind::MindMap => crate::mindmap::TYPE,
            EditKind::Whiteboard => crate::whiteboard::TYPE,
        }
    }

    /// Base of an automatic name: `笔记 1`, `脑图 1`, `白板 1`.
    pub fn base_name(self) -> &'static str {
        match self {
            EditKind::Markdown => "笔记",
            EditKind::MindMap => "脑图",
            EditKind::Whiteboard => "白板",
        }
    }

    fn initial(self, title: &str) -> String {
        match self {
            EditKind::Markdown => String::new(),
            EditKind::MindMap => crate::mindmap::new_data(title),
            EditKind::Whiteboard => crate::whiteboard::new_data(),
        }
    }
}

/// Shown next to every box that names a local file.
pub const NAME_RULES: &str = "支持任意名称；若包含 \\ / : * ? \" < > | 等系统受限字符或过长，程序会自动生成安全的本地文件名，并在 .meta.json 中保留原显示名称。";

fn is_reserved_disk_name(name: &str) -> bool {
    let head = name.split('.').next().unwrap_or("").trim_end().to_uppercase();
    let serial = (head.starts_with("COM") || head.starts_with("LPT"))
        && head.len() == 4
        && matches!(head.as_bytes()[3], b'1'..=b'9');
    ["CON", "PRN", "AUX", "NUL"].contains(&head.as_str()) || serial
}

/// Turn an arbitrary user title into a cross-platform safe disk name stem.
pub fn sanitize_disk_name(title: &str, fallback: &str) -> String {
    let mut cleaned = String::with_capacity(title.len());
    let mut prev_under = false;
    for c in title.trim().chars() {
        if "\\/:*?\"<>|".contains(c) || c.is_control() {
            if !prev_under {
                cleaned.push('_');
                prev_under = true;
            }
        } else {
            cleaned.push(c);
            prev_under = false;
        }
    }
    let trimmed = cleaned.trim_matches(|c: char| c == ' ' || c == '.' || c == '_');
    let mut out: String = trimmed.chars().take(80).collect();
    out = out.trim_end_matches([' ', '.']).to_string();
    if out.is_empty() {
        out = fallback.to_string();
    }
    if is_reserved_disk_name(&out) {
        out.push_str("_1");
    }
    out
}

/// Whether `name` (a file name without its suffix) can be used on every
/// system. The same strict rule applies everywhere, so a library kept in git
/// works on Windows, macOS and Linux alike.
pub fn check_name(name: &str) -> Result<(), String> {
    let fail = |why: &str| Err(format!("本地文件名限制：{}", why));
    if name.trim().is_empty() {
        return fail("名称不能为空");
    }
    if name.chars().count() > 100 {
        return fail("名称最长 100 个字符");
    }
    if let Some(c) = name.chars().find(|c| "\\/:*?\"<>|".contains(*c) || c.is_control()) {
        return fail(&if c.is_control() { "不能包含控制字符".to_string() } else { format!("不能包含「{}」", c) });
    }
    if name.starts_with(' ') || name.ends_with(' ') {
        return fail("不能以空格开头或结尾");
    }
    if name.starts_with('.') || name.ends_with('.') {
        return fail("不能以点开头或结尾");
    }
    let head = name.split('.').next().unwrap_or("").trim_end().to_uppercase();
    let serial = (head.starts_with("COM") || head.starts_with("LPT")) && head.len() == 4 && matches!(head.as_bytes()[3], b'1'..=b'9');
    if ["CON", "PRN", "AUX", "NUL"].contains(&head.as_str()) || serial {
        return fail(&format!("「{}」是系统保留名", head));
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct FolderEntry {
    pub name: String,
    /// display title (`.meta.json` `title` if set, otherwise folder name or file stem)
    pub title: String,
    /// path below the root, `/` separated
    pub rel: String,
    pub is_dir: bool,
}

#[derive(Debug, Clone)]
pub struct FolderFile {
    pub rel: String,
    pub name: String,
    /// display title (`.meta.json` `title` if set, otherwise file stem)
    pub title: String,
    pub size: u64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FolderIndexIssue {
    pub path: String,
    pub reason: String,
    /// The index contains the file's information, but not its document text.
    pub metadata_only: bool,
}

pub struct FolderLibrary {
    pub root: PathBuf,
    pub filter: FolderFilter,
    /// linked in read-write mode (the user accepted the rules, design-spec 6.5)
    pub writable: bool,
}

/// What the program keeps inside a library folder itself (hidden from the tree and the index).
pub const SIDECAR_DIR: &str = ".smart-library";

/// Serializes read-modify-write of `.meta.json` inside this process: commands
/// run on several threads and each one rewrites the whole file.
static META_IO_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn meta_io_lock() -> std::sync::MutexGuard<'static, ()> {
    // A panic while editing metadata must not poison every later write.
    META_IO_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Write a metadata file through a temporary file so a crash or a full disk
/// cannot leave a truncated `.meta.json` behind.
fn write_meta_text(meta_path: &Path, text: &str) -> Result<(), String> {
    let file_name = meta_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| DIR_META_FILE.to_string());
    let tmp = meta_path.with_file_name(format!(".{}.{}.tmp", file_name, std::process::id()));
    std::fs::write(&tmp, text.as_bytes()).map_err(|e| format!("{}: {}", tmp.display(), e))?;
    std::fs::rename(&tmp, meta_path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {}", meta_path.display(), e)
    })
}

/// Deepest folder nesting the walkers follow. Guards recursive walks against
/// hostile or damaged trees (and long junction chains) overflowing the stack.
pub const MAX_DIR_DEPTH: usize = 128;

/// The file next to `trash/` that remembers where each trashed entry came from,
/// so it can be put back. It is only an index: a missing or damaged file loses
/// the original folders, not the trashed data, which is still on disk.
const TRASH_FILE: &str = "trash.json";

/// One entry of a folder library's trash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashItem {
    /// the file or folder name inside `.smart-library/trash`
    pub entry: String,
    /// where it was before it was deleted (relative to the library root)
    pub rel: String,
    /// `file`, `dir` or `picture` (pictures are restored with the notes that use them)
    pub kind: String,
    /// when it was deleted (UNIX seconds; 0: an entry of an earlier version)
    pub time: i64,
    /// saved parent `.meta.json` `list` entry (title, aliases, custom props, etc.)
    pub meta: Option<serde_json::Value>,
    /// original index in parent `.meta.json` `list` (for restoring sibling order)
    pub meta_pos: Option<usize>,
}

/// What [`FolderLibrary::restore`] put back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreReport {
    /// the path it was restored to (the original one, or a free name next to it)
    pub rel: String,
    /// pictures that came back with it
    pub pictures: usize,
}

/// What [`FolderLibrary::assign_node_ids`] did (or would do, for a dry run).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeIdReport {
    /// folders the walk looked at (the root included)
    pub dirs: usize,
    /// nodes in the tree (files and folders; the root is not one of them)
    pub nodes: usize,
    /// nodes that already had an ID
    pub present: usize,
    /// nodes that got an ID now (including the duplicated ones replaced)
    pub assigned: usize,
    /// of `assigned`, the ones whose derived ID was taken, so they got a random one
    pub random: usize,
    /// stored IDs shared by two nodes (a subtree copied inside the library);
    /// the first one met kept it, the others got a new one
    pub replaced: usize,
    /// `.meta.json` files written (0 for a dry run)
    pub written: usize,
    /// folders whose `.meta.json` was written, or would be (for the index's
    /// metadata-only sync)
    pub dirs_to_write: Vec<String>,
    /// folders whose `.meta.json` could not be read or written (left alone)
    pub failed: Vec<String>,
}

/// One scanned node (file or folder) of a [`FolderLibrary`], used by
/// [`crate::node_id::VirtualTree`] and [`FolderNodeIndex`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderNodeEntry {
    pub rel: String,
    pub is_dir: bool,
    pub meta_id: Option<String>,
    pub size: u64,
    pub mtime: u64,
}

/// In-memory bidirectional `node_id <-> rel` map for a writable folder library.
#[derive(Debug, Clone, Default)]
pub struct FolderNodeIndex {
    id_to_rel: std::collections::HashMap<String, String>,
    rel_to_id: std::collections::HashMap<String, String>,
}

impl FolderNodeIndex {
    pub fn id_for_rel(&self, rel: &str) -> Option<&str> {
        let norm = rel.replace('\\', "/");
        let trimmed = norm.trim_matches('/');
        self.rel_to_id.get(trimmed).map(String::as_str)
    }

    pub fn rel_for_id(&self, id: &str) -> Option<&str> {
        self.id_to_rel.get(id).map(String::as_str)
    }

    pub fn upsert(&mut self, id: String, rel: String) {
        let rel = rel.replace('\\', "/").trim_matches('/').to_string();
        if let Some(old_rel) = self.id_to_rel.insert(id.clone(), rel.clone()) {
            if old_rel != rel {
                self.rel_to_id.remove(&old_rel);
            }
        }
        if let Some(old_id) = self.rel_to_id.insert(rel, id.clone()) {
            if old_id != id {
                self.id_to_rel.remove(&old_id);
            }
        }
    }

    /// Update all entries at `from` or under `from/` to `to` / `to/`.
    pub fn rekey_rel(&mut self, from: &str, to: &str) {
        let from = from.replace('\\', "/").trim_matches('/').to_string();
        let to = to.replace('\\', "/").trim_matches('/').to_string();
        if from.is_empty() || from == to {
            return;
        }
        let prefix = format!("{from}/");
        let affected: Vec<(String, String)> = self
            .id_to_rel
            .iter()
            .filter(|(_, r)| *r == &from || r.starts_with(&prefix))
            .map(|(id, r)| {
                let new_rel = if r == &from {
                    to.clone()
                } else {
                    format!("{to}{}", &r[from.len()..])
                };
                (id.clone(), new_rel)
            })
            .collect();
        for (id, new_rel) in affected {
            self.upsert(id, new_rel);
        }
    }

    /// Remove `rel` and everything beneath `rel/`.
    pub fn remove_rel(&mut self, rel: &str) {
        let rel = rel.replace('\\', "/").trim_matches('/').to_string();
        if rel.is_empty() {
            return;
        }
        let prefix = format!("{rel}/");
        let ids: Vec<String> = self
            .id_to_rel
            .iter()
            .filter(|(_, r)| *r == &rel || r.starts_with(&prefix))
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Some(old_rel) = self.id_to_rel.remove(&id) {
                self.rel_to_id.remove(&old_rel);
            }
        }
    }

    pub fn len(&self) -> usize {
        self.id_to_rel.len()
    }

    pub fn is_empty(&self) -> bool {
        self.id_to_rel.is_empty()
    }
}

impl FolderLibrary {
    pub fn open(root: &Path, filter: FolderFilter) -> Result<FolderLibrary, String> {
        if !root.is_dir() {
            return Err(format!("文件夹不存在：{}", root.display()));
        }
        Ok(FolderLibrary { root: root.to_path_buf(), filter, writable: false })
    }

    pub fn with_writable(mut self, writable: bool) -> FolderLibrary {
        self.writable = writable;
        self
    }

    pub fn has_hidden_segment(rel: &str) -> bool {
        rel.split('/').any(|p| p.starts_with('.'))
    }

    pub fn abs(&self, rel: &str) -> Result<PathBuf, String> {
        if rel.split('/').any(|p| p == ".." || p.contains(':') || p.contains('\\') || p.contains('\0')) {
            return Err(format!("路径不合法：{}", rel));
        }
        let mut cur = self.root.clone();
        for seg in rel.split('/').filter(|p| !p.is_empty()) {
            cur.push(seg);
            if let Ok(meta) = std::fs::symlink_metadata(&cur) {
                if meta.file_type().is_symlink() {
                    return Err(format!("路径不能经过符号链接：{}", rel));
                }
            }
        }
        Ok(cur)
    }

    /// One level of the tree: folders first, then the files that pass the
    /// filter; hidden entries (`.git` …) are left out.
    pub fn children(&self, rel: &str) -> Result<Vec<FolderEntry>, String> {
        self.scan_children(rel, None)
    }

    pub fn children_with_exclusions(&self, rel: &str) -> Result<(Vec<FolderEntry>, Vec<FolderIndexIssue>), String> {
        let mut excluded = Vec::new();
        let entries = self.scan_children(rel, Some(&mut excluded))?;
        excluded.sort_by(|a, b| natural_cmp(&a.path, &b.path));
        Ok((entries, excluded))
    }

    fn scan_children(&self, rel: &str, mut excluded: Option<&mut Vec<FolderIndexIssue>>) -> Result<Vec<FolderEntry>, String> {
        let dir = self.abs(rel)?;
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        let meta_path = dir.join(DIR_META_FILE);
        let file_titles = read_dir_titles(&meta_path);
        for e in std::fs::read_dir(&dir).map_err(|e| format!("{}: {}", dir.display(), e))?.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Ok(ft) = e.file_type() else { continue };
            let child = if rel.is_empty() { name.clone() } else { format!("{}/{}", rel, name) };
            if ft.is_dir() {
                if is_assets_dir(&name) {
                    continue; // the pictures of a note, kept next to it
                }
                let title = read_dir_own_title(&dir.join(&name)).unwrap_or_else(|| name.clone());
                dirs.push(FolderEntry { name, title, rel: child, is_dir: true });
            } else if ft.is_file() {
                let size = e.metadata().map(|m| m.len()).unwrap_or(0);
                // the files the program edits are always listed, also in read-only mode
                // (where a map or board shows its texts); the suffix filter is for the rest
                let exclusion = if EditKind::of(&name).is_some() { None } else { self.filter.exclusion(&name, size) };
                if let Some(reason) = exclusion {
                    if let Some(list) = excluded.as_deref_mut() {
                        list.push(FolderIndexIssue { path: child, reason, metadata_only: false });
                    }
                } else {
                    let title = file_titles
                        .get(&name)
                        .cloned()
                        .unwrap_or_else(|| title_of(&name).to_string());
                    files.push(FolderEntry { name, title, rel: child, is_dir: false });
                }
            }
        }
        let order = read_dir_order(&meta_path);
        let sort_entries = |list: &mut Vec<FolderEntry>| {
            list.sort_by(|a, b| {
                let oa = order.get(&a.name);
                let ob = order.get(&b.name);
                match (oa, ob) {
                    (Some(ia), Some(ib)) => ia.cmp(ib),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => natural_cmp(&a.title, &b.title),
                }
            });
        };
        sort_entries(&mut dirs);
        sort_entries(&mut files);
        dirs.extend(files);
        Ok(dirs)
    }

    /// Every file that passes the filter, in path order. Links are not followed.
    pub fn files(&self) -> Vec<FolderFile> {
        let mut out = Vec::new();
        fn walk(lib: &FolderLibrary, rel: &str, depth: usize, out: &mut Vec<FolderFile>) {
            if depth > MAX_DIR_DEPTH {
                return;
            }
            let Ok(list) = lib.children(rel) else { return };
            for e in list {
                if e.is_dir {
                    walk(lib, &e.rel, depth + 1, out);
                } else {
                    let size = lib.abs(&e.rel).ok().and_then(|p| std::fs::metadata(p).ok()).map(|m| m.len()).unwrap_or(0);
                    out.push(FolderFile { rel: e.rel, name: e.name, title: e.title, size });
                }
            }
        }
        walk(self, "", 0, &mut out);
        out
    }

    /// Cheap fingerprint of a file list: count, sizes and modification times
    /// (including any `.meta.json` files in ancestor folders).
    pub fn fingerprint(&self, files: &[FolderFile]) -> String {
        let mut h: u64 = 1469598103934665603;
        let mut dirs = std::collections::BTreeSet::new();
        dirs.insert(String::new());
        for f in files {
            let m = self.abs(&f.rel).ok().and_then(|p| std::fs::metadata(p).ok());
            let t = m
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            for b in f.rel.bytes().chain(f.size.to_le_bytes()).chain(t.to_le_bytes()) {
                h = (h ^ b as u64).wrapping_mul(1099511628211);
            }
            let mut cur = f.rel.as_str();
            while let Some((dir, _)) = cur.rsplit_once('/') {
                if !dirs.insert(dir.to_string()) {
                    break;
                }
                cur = dir;
            }
        }
        for dir in dirs {
            let meta_path = if dir.is_empty() {
                self.root.join(DIR_META_FILE)
            } else {
                self.root.join(&dir).join(DIR_META_FILE)
            };
            if let Ok(m) = std::fs::metadata(&meta_path) {
                let sz = m.len();
                let t = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0);
                for b in dir.bytes().chain(DIR_META_FILE.bytes()).chain(sz.to_le_bytes()).chain(t.to_le_bytes()) {
                    h = (h ^ b as u64).wrapping_mul(1099511628211);
                }
            }
        }
        format!("{}:{:x}", files.len(), h)
    }

    /// The files next to `rel` (same folder), in tree order.
    pub fn siblings(&self, rel: &str) -> Vec<FolderEntry> {
        let parent = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        self.children(parent).map(|v| v.into_iter().filter(|e| !e.is_dir).collect()).unwrap_or_default()
    }

    /// Read a file as an article (paragraph view). Binary / media files give
    /// their "media information".
    pub fn article(&self, rel: &str, render: Option<&RenderOptions>) -> Result<Article, String> {
        self.article_with_issue(rel, render, |_| {})
    }

    fn article_with_issue(&self, rel: &str, render: Option<&RenderOptions>, on_issue: impl FnOnce(String)) -> Result<Article, String> {
        let path = self.abs(rel)?;
        let name = rel.rsplit('/').next().unwrap_or(rel);
        let ext = ext_of(name);
        if crate::doctext::is_document(&ext) {
            // a PDF or office document: its text (when it has none, or cannot be read: what is known of the file)
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if self.filter.too_large(size) {
                return Err(format!("{}: 文件太大", rel));
            }
            return match crate::doctext::extract(&path, &ext) {
                Ok(text) if !text.trim().is_empty() => Ok(read_article(&plain_html(&text), "", render)),
                Ok(_) => {
                    let reason = "没有可提取的正文";
                    on_issue(reason.into());
                    let mut lines = info_lines(&path, rel, name, &ext);
                    lines.push(format!("（{}，仅收录文件信息）", reason));
                    Ok(read_article(&plain_html(&lines.join("\n")), "", render))
                }
                Err(e) => {
                    on_issue(format!("无法提取正文：{}", e));
                    let mut lines = info_lines(&path, rel, name, &ext);
                    lines.push(format!("（文字读不出来：{}）", e));
                    Ok(read_article(&plain_html(&lines.join("\n")), "", render))
                }
            };
        }
        if !TEXT_EXTS.contains(&ext.as_str()) {
            return Ok(read_article(&info_html(&path, rel, name, &ext), "", render));
        }
        if matches!(EditKind::of(name), Some(EditKind::MindMap) | Some(EditKind::Whiteboard)) {
            // a map or board: the texts in it, one per paragraph
            let bytes = std::fs::read(&path).map_err(|e| format!("{}: {}", rel, e))?;
            let data = decode_auto(&bytes);
            let text = if EditKind::of(name) == Some(EditKind::MindMap) { crate::mindmap::text(&data) } else { crate::whiteboard::text(&data) };
            return Ok(read_article(&plain_html(&text), "", render));
        }
        let size = std::fs::metadata(&path).map_err(|e| format!("{}: {}", rel, e))?.len();
        if self.filter.too_large(size) {
            return Err(format!("{}: 文件太大", rel));
        }
        let bytes = std::fs::read(&path).map_err(|e| format!("{}: {}", rel, e))?;
        let text = decode_auto(&bytes);
        let html = if HTML_EXTS.contains(&ext.as_str()) {
            text
        } else if ext == "md" || ext == "markdown" {
            // the pictures of the note (links to its .assets folder) show as the notes' own pictures
            crate::markdown::to_html(&to_editor(&text))
        } else {
            plain_html(&text)
        };
        // `rel` as the article path would resolve relative images inside the
        // folder; they are not served, so no path is given
        Ok(read_article(&html, "", render))
    }

}

pub const DIR_META_FILE: &str = ".meta.json";
type DirMeta = std::collections::BTreeMap<String, crate::props::Dims>;

/// Optional library-level identity stored under `"."` (or legacy `"*"`) in the
/// root `<library>/.meta.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibraryMeta {
    pub id: Option<String>,
    pub title: Option<String>,
}

/// Read optional library-level `id` and `title` from `<root>/.meta.json`.
pub fn read_library_meta(root: &Path) -> LibraryMeta {
    let Ok(text) = std::fs::read_to_string(root.join(DIR_META_FILE)) else {
        return LibraryMeta::default();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
        return LibraryMeta::default();
    };
    let Some(dir_obj) = val
        .as_object()
        .and_then(|o| o.get(".").or_else(|| o.get("*")))
        .and_then(|v| v.as_object())
    else {
        return LibraryMeta::default();
    };
    let str_field = |k: &str| {
        dir_obj
            .get(k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    LibraryMeta {
        id: str_field("id"),
        title: str_field("title"),
    }
}

/// Strip the Windows extended-length path prefix (`\\?\` or `\\?\UNC\`)
/// returned by `std::fs::canonicalize`.
pub fn strip_win_prefix(p: &str) -> String {
    #[cfg(windows)]
    {
        if let Some(rest) = p.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{}", rest);
        }
        if let Some(rest) = p.strip_prefix(r"\\?\") {
            return rest.to_string();
        }
    }
    p.to_string()
}

/// The canonical form of a folder path, for comparing.
pub fn canonical(path: &str) -> Result<String, String> {
    let p = std::fs::canonicalize(path.trim().trim_matches('"')).map_err(|e| format!("{}: {}", path, e))?;
    if !p.is_dir() {
        return Err(format!("不是文件夹：{}", path));
    }
    Ok(strip_win_prefix(&p.to_string_lossy()))
}

fn parts(p: &str) -> Vec<String> {
    strip_win_prefix(p).replace('\\', "/").to_lowercase().split('/').filter(|s| !s.is_empty()).map(String::from).collect()
}

/// Why `new` cannot be linked next to the `existing` folders (canonical
/// paths): same folder, a folder above it, or a folder inside it is already
/// linked (the files would be indexed twice).
pub fn conflict(existing: &[&str], new: &str) -> Option<String> {
    let n = parts(new);
    for e in existing {
        let p = parts(e);
        if p == n {
            return Some(format!("这个文件夹已经导入过：{}", e));
        }
        if p.len() < n.len() && n[..p.len()] == p[..] {
            return Some(format!("它的上级文件夹已经导入过：{}", e));
        }
        if n.len() < p.len() && p[..n.len()] == n[..] {
            return Some(format!("它里面的文件夹已经导入过：{}（请先解除绑定）", e));
        }
    }
    None
}

/// The name a trashed entry had: the old scheme put `<time>-` (and maybe a
/// counter `-<n>`) in front of it.
fn original_name(entry: &str) -> &str {
    fn once(s: &str) -> &str {
        match s.split_once('-') {
            Some((a, b)) if !a.is_empty() && a.bytes().all(|c| c.is_ascii_digit()) => b,
            _ => s,
        }
    }
    once(once(entry))
}

/// The time an entry of the old scheme was trashed (0 when unknown).
fn entry_time(entry: &str) -> i64 {
    entry.split('-').next().and_then(|s| s.parse().ok()).unwrap_or(0)
}

fn rel_name(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

/// Whether an indexed path can be put back under the root: no hidden part (the
/// program's own folder above all), no `..`, no characters Windows refuses.
fn safe_trash_rel(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.starts_with('/')
        && !rel
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == ".." || p.starts_with('.') || p.contains(':') || p.contains('\\'))
}

/// A picture an earlier version trashed under `<time>-<name>` (no index).
fn legacy_picture(trash: &Path, name: &str) -> Option<PathBuf> {
    let tail = format!("-{}", name);
    std::fs::read_dir(trash)
        .ok()?
        .flatten()
        .find(|e| e.file_name().to_string_lossy().ends_with(&tail) && e.path().is_file())
        .map(|e| e.path())
}

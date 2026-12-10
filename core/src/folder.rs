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

    // ------------------------------------------------------------ editing (read-write mode)

    fn need_writable(&self) -> Result<(), String> {
        if self.writable { Ok(()) } else { Err("这个文件夹库是只读的".into()) }
    }

    /// An editable file: its path on disk and its kind.
    fn editable(&self, rel: &str) -> Result<(PathBuf, EditKind), String> {
        self.need_writable()?;
        if Self::has_hidden_segment(rel) {
            return Err("不能编辑系统隐藏目录中的文件".into());
        }
        let name = rel.rsplit('/').next().unwrap_or(rel);
        let kind = EditKind::of(name).ok_or_else(|| format!("不能编辑这种文件：{}", name))?;
        Ok((self.abs(rel)?, kind))
    }

    /// Changes whenever the file does (modification time and size); to notice edits made outside.
    pub fn stamp(&self, rel: &str) -> Result<String, String> {
        let m = std::fs::metadata(self.abs(rel)?).map_err(|e| format!("{}: {}", rel, e))?;
        let t = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Ok(format!("{}:{}", t, m.len()))
    }

    /// The decoded text of a file (also in read-only mode, e.g. to render a mind map or whiteboard).
    pub fn read_raw(&self, rel: &str) -> Result<String, String> {
        let path = self.abs(rel)?;
        let bytes = std::fs::read(&path).map_err(|e| format!("{}: {}", rel, e))?;
        Ok(decode_auto(&bytes))
    }

    /// The text of an editable file and its stamp.
    pub fn read_edit(&self, rel: &str) -> Result<(String, String), String> {
        let (path, _) = self.editable(rel)?;
        let stamp = self.stamp(rel)?;
        let bytes = std::fs::read(&path).map_err(|e| format!("{}: {}", rel, e))?;
        Ok((decode_auto(&bytes), stamp))
    }

    /// Replace the text of an editable file (through a temporary file, so a
    /// failure leaves the old one). `expect`: the stamp the caller last saw;
    /// when the file is different now it was changed outside and nothing is
    /// written. Returns the new stamp.
    pub fn write_edit(&self, rel: &str, content: &str, expect: Option<&str>) -> Result<String, String> {
        let (path, _) = self.editable(rel)?;
        if !path.is_file() {
            return Err(format!("文件已不存在：{}", rel));
        }
        if let Some(e) = expect {
            if self.stamp(rel)? != e {
                return Err(external_edit_error());
            }
        }
        let name = rel.rsplit('/').next().unwrap_or(rel);
        let tmp = path.with_file_name(format!(".{}.sl-tmp", name));
        std::fs::write(&tmp, content.as_bytes()).map_err(|e| format!("{}: {}", rel, e))?;
        if let Err(e) = std::fs::rename(&tmp, &path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("{}: {}", rel, e));
        }
        self.stamp(rel)
    }

    /// Whether `dir` has an entry called `name` (ignoring case).
    fn taken(dir: &Path, name: &str) -> bool {
        let low = name.to_lowercase();
        std::fs::read_dir(dir)
            .map(|rd| rd.flatten().any(|e| e.file_name().to_string_lossy().to_lowercase() == low))
            .unwrap_or(false)
    }

    /// The first `笔记 1`, `笔记 2` … that no file in the folder uses.
    pub fn free_name(&self, parent: &str, kind: EditKind) -> Result<String, String> {
        let dir = self.abs(parent)?;
        (1..)
            .map(|n| format!("{} {}", kind.base_name(), n))
            .find(|m| !Self::taken(&dir, &format!("{}{}", m, kind.suffix())))
            .ok_or_else(|| "没有可用的名称".to_string())
    }

    /// A new file in the folder `parent`; returns its path below the root.
    /// `main`: the name without the suffix (automatic when `None`).
    fn free_disk_stem(dir: &Path, stem: &str, suffix: &str) -> Result<String, String> {
        let first = format!("{}{}", stem, suffix);
        if !Self::taken(dir, &first) {
            return Ok(stem.to_string());
        }
        for n in 2..10000 {
            let cand = format!("{}-{}", stem, n);
            if !Self::taken(dir, &format!("{}{}", cand, suffix)) {
                return Ok(cand);
            }
        }
        Err("没有可用的文件名".into())
    }

    pub fn create(&self, parent: &str, main: Option<&str>, kind: EditKind) -> Result<String, String> {
        self.need_writable()?;
        if Self::has_hidden_segment(parent) {
            return Err("不能在系统隐藏目录中新建文件".into());
        }
        let dir = self.abs(parent)?;
        if !dir.is_dir() {
            return Err(format!("文件夹不存在：{}", parent));
        }
        let raw_title = match main.map(str::trim).filter(|m| !m.is_empty()) {
            Some(m) => m.to_string(),
            None => self.free_name(parent, kind)?,
        };
        let (disk_stem, custom_title) = if check_name(&raw_title).is_ok() {
            let file = format!("{}{}", raw_title, kind.suffix());
            if Self::taken(&dir, &file) {
                return Err(format!("这里已经有叫「{}」的文件", file));
            }
            (raw_title.clone(), None)
        } else {
            let safe = sanitize_disk_name(&raw_title, kind.base_name());
            let stem = Self::free_disk_stem(&dir, &safe, kind.suffix())?;
            (stem, Some(raw_title.clone()))
        };
        let file = format!("{}{}", disk_stem, kind.suffix());
        if custom_title.is_some() {
            read_meta_object_strict(&dir.join(DIR_META_FILE))?;
        }
        let target_path = dir.join(&file);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target_path)
            .map_err(|e| format!("{}: {}", file, e))?;
        if let Err(e) = std::io::Write::write_all(&mut f, kind.initial(&raw_title).as_bytes()) {
            drop(f);
            let _ = std::fs::remove_file(&target_path);
            return Err(format!("{}: {}", file, e));
        }
        drop(f);
        let rel = if parent.is_empty() { file } else { format!("{}/{}", parent, file) };
        if let Some(t) = custom_title {
            if let Err(e) = self.set_dir_meta_title(&rel, Some(&t)) {
                let _ = std::fs::remove_file(&target_path);
                return Err(e);
            }
        }
        let _ = self.assign_id_for_new_file(parent, &rel);
        Ok(rel)
    }

    /// New folders in the folder `parent`; `path` may name several levels
    /// (`甲/乙/丙` or `甲\乙`), the missing ones are made. Returns the path of the
    /// last one, below the root.
    pub fn create_dir(&self, parent: &str, path: &str) -> Result<String, String> {
        self.need_writable()?;
        if Self::has_hidden_segment(parent) {
            return Err("不能在系统隐藏目录中新建文件夹".into());
        }
        let parts: Vec<String> = path.split(['/', '\\']).map(|p| p.trim().to_string()).collect();
        if parts.is_empty() || parts.iter().any(|p| p.is_empty()) {
            return Err("名称不能为空".into());
        }
        let mut rel = parent.to_string();
        let mut made = false;
        let mut created_dirs: Vec<String> = Vec::new();
        for part in parts {
            let dir = self.abs(&rel)?;
            if !dir.is_dir() {
                return Err(format!("文件夹不存在：{}", rel));
            }
            if check_name(&part).is_ok() {
                let next = if rel.is_empty() { part.clone() } else { format!("{}/{}", rel, part) };
                if Self::taken(&dir, &part) {
                    if !self.abs(&next)?.is_dir() {
                        return Err(format!("这里已经有叫「{}」的文件", part));
                    }
                } else {
                    std::fs::create_dir(dir.join(&part)).map_err(|e| format!("{}: {}", part, e))?;
                    made = true;
                    created_dirs.push(next.clone());
                }
                rel = next;
            } else {
                // Reuse an existing child folder whose display title already matches `part`
                if let Ok(existing) = self.children(&rel) {
                    if let Some(found) = existing.into_iter().find(|e| e.is_dir && e.title == part) {
                        rel = found.rel;
                        continue;
                    }
                }
                let safe = sanitize_disk_name(&part, "文件夹");
                let disk_name = Self::free_disk_stem(&dir, &safe, "")?;
                let next = if rel.is_empty() { disk_name.clone() } else { format!("{}/{}", rel, disk_name) };
                std::fs::create_dir(dir.join(&disk_name)).map_err(|e| format!("{}: {}", disk_name, e))?;
                self.set_dir_meta_title(&next, Some(&part))?;
                made = true;
                created_dirs.push(next.clone());
                rel = next;
            }
        }
        if !made {
            return Err(format!("这里已经有叫「{}」的文件夹", path.trim()));
        }
        if !created_dirs.is_empty() {
            let _ = self.assign_node_ids_in(&created_dirs, false);
        }
        Ok(rel)
    }

    /// Give a folder another name; returns its new path.
    /// Valid cross-platform names rename the directory on disk; names with
    /// restricted characters keep the disk path and persist `title` in `.meta.json`.
    fn rename_dir(&self, rel: &str, name: &str) -> Result<String, String> {
        if rel.is_empty() || Self::has_hidden_segment(rel) {
            return Err(format!("不能重命名系统或隐藏目录：{}", rel));
        }
        let name = name.trim();
        if name.is_empty() {
            return Err("名称不能为空".into());
        }
        if name.starts_with('.') {
            return Err("名称不能以「.」开头".into());
        }
        if name.contains('/') {
            return Err("名称不能包含「/」".into());
        }
        let path = self.abs(rel)?;
        let parent = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        let old_name = rel.rsplit('/').next().unwrap_or(rel);
        if check_name(name).is_err() {
            self.set_dir_meta_title(rel, Some(name))?;
            return Ok(rel.to_string());
        }
        if old_name == name {
            self.set_dir_meta_title(rel, None)?;
            return Ok(rel.to_string());
        }
        let parent_dir = path.parent().unwrap_or(&self.root);
        if old_name.to_lowercase() != name.to_lowercase() && Self::taken(parent_dir, name) {
            return Err(format!("这里已经有叫「{}」的文件或文件夹", name));
        }
        let new_rel = if parent.is_empty() { name.to_string() } else { format!("{}/{}", parent, name) };
        let new_path = self.abs(&new_rel)?;
        std::fs::rename(&path, &new_path).map_err(|e| format!("{}: {}", rel, e))?;
        if let Err(e) = rename_list_meta_entry(&parent_dir.join(DIR_META_FILE), old_name, name, false) {
            let _ = std::fs::rename(&new_path, &path);
            return Err(e);
        }
        let _ = self.set_dir_meta_title(&new_rel, None);
        Ok(new_rel)
    }

    /// Move an editable file or a folder into the folder `parent` ("" for the
    /// top); returns its new path. A folder cannot go into itself.
    pub fn move_to(&self, rel: &str, parent: &str) -> Result<String, String> {
        self.need_writable()?;
        if rel.is_empty() {
            return Err("不能移动整个知识库".into());
        }
        if Self::has_hidden_segment(rel) {
            return Err(format!("不能移动系统或隐藏项：{}", rel));
        }
        let path = self.abs(rel)?;
        let is_dir = path.is_dir();
        if is_dir {
            if parent == rel || parent.starts_with(&format!("{}/", rel)) {
                return Err("不能把文件夹移到它自己里面".into());
            }
        } else {
            self.editable(rel)?;
        }
        if parent.split('/').any(|p| p.starts_with('.')) {
            return Err(format!("不能移到这里：{}", parent));
        }
        let dest = self.abs(parent)?;
        if !dest.is_dir() {
            return Err(format!("文件夹不存在：{}", parent));
        }
        let name = rel.rsplit('/').next().unwrap_or(rel);
        let here = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        if here == parent {
            return Ok(rel.to_string());
        }
        if Self::taken(&dest, name) {
            return Err(format!("目标文件夹里已经有叫「{}」的文件或文件夹", name));
        }
        let src_dir = path.parent().unwrap_or(&self.root).to_path_buf();
        let src_meta = src_dir.join(DIR_META_FILE);
        let dest_meta = dest.join(DIR_META_FILE);
        let src_entry = peek_list_meta_entry_with_pos(&src_meta, name).map(|(v, _)| v);
        let carry_entry = src_entry.as_ref().and_then(|v| v.as_object()).filter(|o| o.keys().any(|k| k != "name")).cloned();
        if carry_entry.is_some() {
            // Validate destination `.meta.json` before touching disk so corrupt JSON is never overwritten.
            read_meta_object_strict(&dest_meta)?;
        }
        let dest_path = dest.join(name);
        std::fs::rename(&path, &dest_path).map_err(|e| format!("{}: {}", rel, e))?;
        // Carry any `.meta.json` list entry from the old parent dir to the destination dir.
        // Write destination first; if that fails, roll back the rename so source metadata is never lost.
        if let Some(entry) = carry_entry {
            if let Err(e) = upsert_list_meta_entry(&dest_meta, name, entry) {
                let _ = std::fs::rename(&dest_path, &path);
                return Err(e);
            }
            let _ = remove_list_meta_entry(&src_meta, name);
        } else if src_entry.is_some() {
            let _ = remove_list_meta_entry(&src_meta, name);
        }
        // the links of a note to its pictures are relative: they are written again for the new place
        let new_rel = if parent.is_empty() { name.to_string() } else { format!("{}/{}", parent, name) };
        if is_dir {
            let prefix = format!("{}/", new_rel);
            for f in self.files().into_iter().filter(|f| f.rel.starts_with(&prefix)) {
                self.relink(&f.rel);
            }
        } else {
            self.relink(&new_rel);
        }
        Ok(new_rel)
    }

    /// Every folder below the root, as paths, in order (to pick a place to move to).
    pub fn dirs(&self) -> Vec<String> {
        let mut out = Vec::new();
        fn walk(lib: &FolderLibrary, rel: &str, depth: usize, out: &mut Vec<String>) {
            if depth > MAX_DIR_DEPTH {
                return;
            }
            let Ok(list) = lib.children(rel) else { return };
            for e in list.into_iter().filter(|e| e.is_dir) {
                out.push(e.rel.clone());
                if out.len() < 5000 {
                    walk(lib, &e.rel, depth + 1, out);
                }
            }
        }
        walk(self, "", 0, &mut out);
        out
    }

    // ---------------------------------------------------------- node ids
    //
    // Every node of a folder library can carry an ID of its own, kept in
    // `.meta.json`: a file's in its parent's `list` entry, a folder's in its
    // own `"."`. The entry already travels with a rename, a move and the
    // trash, and `.meta.json` is tracked by git, so the ID goes along when the
    // folder is shared.
    //
    // A node without a stored ID gets one derived from its path. Deriving
    // (instead of using a random value) makes every copy of a library agree
    // without writing anything: a read-only clone, another computer's
    // checkout, or the same folder after `.meta.json` was restored. The
    // stored value always wins, so a node that moves keeps the ID it had; a
    // new node at the old path derives the old value, which is taken and so
    // gets a random ID instead (the same for a whole subtree copied inside
    // one library, and for IDs still held by the trash).

    /// The ID a node gets when it has none: `n` + FNV-1a 64 of its path
    /// (NFC-normalised, `/` separators) — the same on every computer, for the
    /// same path.
    pub fn derived_node_id(rel: &str) -> String {
        use unicode_normalization::UnicodeNormalization;
        let mut h: u64 = 0xcbf29ce484222325;
        for b in rel.replace('\\', "/").nfc().collect::<String>().bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        format!("n{h:016x}")
    }

    /// The ID stored in `.meta.json` for a file or folder (`None` when it has
    /// none). The root has no ID of its own: the library ID stands for it.
    pub fn stored_node_id(&self, rel: &str) -> Option<String> {
        let rel = rel.trim_matches('/');
        if rel.is_empty() {
            return None;
        }
        let path = self.abs(rel).ok()?;
        if path.is_dir() {
            return read_meta_object_strict(&path.join(DIR_META_FILE))
                .ok()
                .and_then(|m| dir_obj_id(&m));
        }
        let name = rel.rsplit('/').next().unwrap_or(rel);
        let parent = self.abs(rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("")).ok()?;
        let meta = read_meta_object_strict(&parent.join(DIR_META_FILE)).ok()?;
        let list = meta.get("list")?.as_array()?;
        let idx = find_list_item_idx(list, name)?;
        list[idx].as_object().and_then(json_id)
    }

    /// Scan every visible folder and file in the library along with any ID
    /// stored in `.meta.json` and file `(size, mtime_nanos)`.
    pub fn scan_all_nodes(&self) -> Result<Vec<FolderNodeEntry>, String> {
        let mut dirs = vec![String::new()];
        let mut failed = Vec::new();
        walk_dir_names(&self.root, "", 0, &mut dirs, &mut failed);
        if !failed.is_empty() {
            return Err(format!("部分目录无法读取，已中止节点扫描：{}", failed.join("；")));
        }

        let mut out = Vec::new();
        for dir in &dirs {
            let dir_path = self.abs(dir)?;
            let meta = read_meta_object_strict(&dir_path.join(DIR_META_FILE)).ok();
            if !dir.is_empty() {
                let meta_id = meta.as_ref().and_then(dir_obj_id);
                out.push(FolderNodeEntry {
                    rel: dir.clone(),
                    is_dir: true,
                    meta_id,
                    size: 0,
                    mtime: 0,
                });
            }
            let list = meta
                .as_ref()
                .and_then(|m| m.get("list"))
                .and_then(|v| v.as_array())
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let children = self.children(dir)?;
            for child in children.into_iter().filter(|e| !e.is_dir) {
                let meta_id = find_list_item_idx(list, &child.name)
                    .and_then(|i| list[i].as_object())
                    .and_then(json_id);
                let (size, mtime) = self
                    .abs(&child.rel)
                    .ok()
                    .and_then(|p| std::fs::metadata(&p).ok())
                    .map(|m| {
                        let t = m
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_nanos() as u64)
                            .unwrap_or(0);
                        (m.len(), t)
                    })
                    .unwrap_or((0, 0));
                out.push(FolderNodeEntry {
                    rel: child.rel,
                    is_dir: false,
                    meta_id,
                    size,
                    mtime,
                });
            }
        }
        Ok(out)
    }

    /// Build a bidirectional `node_id <-> rel` index for all nodes that have an
    /// ID in `.meta.json` (falling back to `derived_node_id` if missing).
    pub fn build_node_index(&self) -> Result<FolderNodeIndex, String> {
        let mut idx = FolderNodeIndex::default();
        for entry in self.scan_all_nodes()? {
            let id = entry
                .meta_id
                .unwrap_or_else(|| Self::derived_node_id(&entry.rel));
            idx.upsert(id, entry.rel);
        }
        Ok(idx)
    }

    /// Assign an immediate node ID for a newly created file in `parent`,
    /// preserving natural order if the existing `list` is still in natural order.
    fn assign_id_for_new_file(&self, parent: &str, rel: &str) -> Result<String, String> {
        let dir_path = self.abs(parent)?;
        let meta_path = dir_path.join(DIR_META_FILE);
        let had_list = read_meta_object_strict(&meta_path)
            .ok()
            .and_then(|m| m.get("list").cloned())
            .is_some();
        if !had_list {
            let _ = self.assign_node_ids_in(&[parent.to_string()], false)?;
            return self
                .stored_node_id(rel)
                .ok_or_else(|| "分配节点 ID 失败".to_string());
        }
        let name = rel.rsplit('/').next().unwrap_or(rel);
        let _guard = meta_io_lock();
        let mut meta = read_meta_object_strict(&meta_path)?;
        let mut list = meta
            .get("list")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut used: std::collections::HashSet<String> = self.trashed_node_ids().into_iter().collect();
        if let Some(id) = dir_obj_id(&meta) {
            used.insert(id);
        }
        for item in &list {
            if let Some(id) = item.as_object().and_then(json_id) {
                used.insert(id);
            }
        }
        let idx = find_list_item_idx(&list, name);
        if let Some(existing) = idx.and_then(|i| list[i].as_object()).and_then(json_id) {
            return Ok(existing);
        }
        let (id, _) = fresh_node_id(rel, &mut used);
        let mut obj = idx
            .and_then(|i| list[i].as_object().cloned())
            .unwrap_or_default();
        obj.insert("name".into(), serde_json::Value::String(name.to_string()));
        obj.insert("id".into(), serde_json::Value::String(id.clone()));
        match idx {
            Some(i) => list[i] = serde_json::Value::Object(obj),
            None => {
                let is_natural = list.windows(2).all(|w| {
                    let a = w[0].as_object().and_then(|o| o.get("name")).and_then(|v| v.as_str()).or_else(|| w[0].as_str()).unwrap_or("");
                    let b = w[1].as_object().and_then(|o| o.get("name")).and_then(|v| v.as_str()).or_else(|| w[1].as_str()).unwrap_or("");
                    natural_cmp(a, b) != std::cmp::Ordering::Greater
                });
                if is_natural {
                    let pos = list
                        .iter()
                        .position(|item| {
                            let n = item.as_object().and_then(|o| o.get("name")).and_then(|v| v.as_str()).or_else(|| item.as_str()).unwrap_or("");
                            natural_cmp(name, n) == std::cmp::Ordering::Less
                        })
                        .unwrap_or(list.len());
                    list.insert(pos, serde_json::Value::Object(obj));
                } else {
                    list.push(serde_json::Value::Object(obj));
                }
            }
        }
        meta.insert("list".into(), serde_json::Value::Array(list));
        write_or_remove_meta_json(&meta_path, meta)?;
        Ok(id)
    }

    /// Give every node without an ID one, writing `.meta.json` as needed.
    /// `dry_run` only reports what would be written (a read-only library may
    /// be previewed). Directories whose `.meta.json` cannot be read are left
    /// alone and listed in `failed`.
    pub fn assign_node_ids(&self, dry_run: bool) -> Result<NodeIdReport, String> {
        self.assign_node_ids_with_preferred(&std::collections::HashMap::new(), dry_run)
    }

    /// Same as [`Self::assign_node_ids`], but prefers IDs from `preferred`
    /// (`rel -> node_id`, e.g. carried over from a read-only `VirtualTree`)
    /// whenever a node has no ID in `.meta.json` yet and the preferred ID is
    /// not already in use.
    pub fn assign_node_ids_with_preferred(
        &self,
        preferred: &std::collections::HashMap<String, String>,
        dry_run: bool,
    ) -> Result<NodeIdReport, String> {
        if !dry_run {
            self.need_writable()?;
        }
        let mut dirs = vec![String::new()];
        let mut failed = Vec::new();
        walk_dir_names(&self.root, "", 0, &mut dirs, &mut failed);
        self.assign_node_ids_in_dirs(dirs, failed, Some(preferred), dry_run)
    }

    /// The same, but only for the given folders (relative paths, `""` for the
    /// root). The focus check knows which folders can hold a new or a lost ID
    /// from the changed file lists and the recorded `.meta.json` stamps, so it
    /// need not walk the whole library. Uniqueness is checked against these
    /// folders and the trash only; a clash with a folder that was not looked at
    /// is repaired by the next whole-library pass (startup or rebuild).
    pub fn assign_node_ids_in(&self, rel_dirs: &[String], dry_run: bool) -> Result<NodeIdReport, String> {
        if !dry_run {
            self.need_writable()?;
        }
        let mut dirs: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for dir in rel_dirs {
            let dir = dir.trim_matches('/').to_string();
            if self.abs(&dir).is_err() {
                continue;
            }
            if seen.insert(dir.clone()) {
                dirs.push(dir);
            }
        }
        dirs.sort();
        self.assign_node_ids_in_dirs(dirs, Vec::new(), None, dry_run)
    }

    fn assign_node_ids_in_dirs(
        &self,
        dirs: Vec<String>,
        failed: Vec<String>,
        preferred: Option<&std::collections::HashMap<String, String>>,
        dry_run: bool,
    ) -> Result<NodeIdReport, String> {
        let mut report = NodeIdReport {
            dirs: dirs.len(),
            failed,
            ..Default::default()
        };

        // 1. every ID already in use: stored in the live tree, the trash, or
        //    inside folders that are in the trash
        let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut regen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for dir in &dirs {
            let Ok(meta_path) = self.abs(dir) else { continue };
            let meta = match read_meta_object_strict(&meta_path.join(DIR_META_FILE)) {
                Ok(m) => m,
                Err(e) => {
                    report.failed.push(e);
                    continue;
                }
            };
            if !dir.is_empty() {
                if let Some(id) = dir_obj_id(&meta) {
                    if !used.insert(id) {
                        regen.insert(dir.clone());
                    }
                }
            }
            for item in meta.get("list").and_then(|v| v.as_array()).map(Vec::as_slice).unwrap_or(&[]) {
                let Some(obj) = item.as_object() else { continue };
                let Some(name) = obj.get("name").and_then(|v| v.as_str()).filter(|n| !n.is_empty()) else { continue };
                let Some(id) = json_id(obj) else { continue };
                let rel = if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") };
                if !used.insert(id) {
                    regen.insert(rel);
                }
            }
        }
        for id in self.trashed_node_ids() {
            used.insert(id);
        }

        // 2. assign what is missing (a folder's own ID in its `"."`, a file's
        //    in its parent's `list`, appended in tree order so the order the
        //    directory is shown in does not change)
        for dir in &dirs {
            let Ok(dir_path) = self.abs(dir) else { continue };
            let children = match self.children(dir) {
                Ok(c) => c,
                Err(e) => {
                    report.failed.push(e);
                    continue;
                }
            };
            let _guard = meta_io_lock();
            let meta_path = dir_path.join(DIR_META_FILE);
            let mut meta = match read_meta_object_strict(&meta_path) {
                Ok(m) => m,
                Err(e) => {
                    report.failed.push(e);
                    continue;
                }
            };
            let had_list = meta.get("list").is_some();
            let mut list = meta.get("list").and_then(|v| v.as_array()).cloned().unwrap_or_default();
            let mut changed = false;

            if !dir.is_empty() {
                report.nodes += 1;
                match dir_obj_id(&meta) {
                    Some(_) if !regen.contains(dir) => report.present += 1,
                    old => {
                        let (id, random) = preferred
                            .and_then(|m| m.get(dir))
                            .filter(|cand| !cand.is_empty() && used.insert((*cand).clone()))
                            .map(|cand| (cand.clone(), false))
                            .unwrap_or_else(|| fresh_node_id(dir, &mut used));
                        set_dir_obj_id(&mut meta, id);
                        report.assigned += 1;
                        report.random += usize::from(random);
                        report.replaced += usize::from(old.is_some());
                        changed = true;
                    }
                }
            }

            for child in children.into_iter().filter(|e| !e.is_dir) {
                report.nodes += 1;
                let idx = find_list_item_idx(&list, &child.name);
                let stored = idx.and_then(|i| list[i].as_object()).and_then(json_id);
                match stored {
                    Some(_) if !regen.contains(&child.rel) => report.present += 1,
                    old => {
                        let (id, random) = preferred
                            .and_then(|m| m.get(&child.rel))
                            .filter(|cand| !cand.is_empty() && used.insert((*cand).clone()))
                            .map(|cand| (cand.clone(), false))
                            .unwrap_or_else(|| fresh_node_id(&child.rel, &mut used));
                        let mut obj = idx
                            .and_then(|i| list[i].as_object().cloned())
                            .unwrap_or_default();
                        obj.insert("name".into(), serde_json::Value::String(child.name.clone()));
                        obj.insert("id".into(), serde_json::Value::String(id));
                        match idx {
                            Some(i) => list[i] = serde_json::Value::Object(obj),
                            None => list.push(serde_json::Value::Object(obj)),
                        }
                        report.assigned += 1;
                        report.random += usize::from(random);
                        report.replaced += usize::from(old.is_some());
                        changed = true;
                    }
                }
            }

            if changed {
                if had_list || !list.is_empty() {
                    meta.insert("list".into(), serde_json::Value::Array(list));
                }
                report.dirs_to_write.push(dir.clone());
                if !dry_run {
                    match write_or_remove_meta_json(&meta_path, meta) {
                        Ok(()) => report.written += 1,
                        Err(e) => report.failed.push(e),
                    }
                }
            }
        }
        Ok(report)
    }

    /// IDs held by the trash: the entries `trash.json` remembers, and the ones
    /// inside trashed folders (their `.meta.json`). They stay taken until the
    /// trash is emptied, so a restore does not collide with a new file.
    fn trashed_node_ids(&self) -> Vec<String> {
        let mut out = Vec::new();
        for item in self.read_trash() {
            if let Some(id) = item.meta.as_ref().and_then(|m| m.as_object()).and_then(json_id) {
                out.push(id);
            }
        }
        fn scan(dir: &Path, depth: usize, out: &mut Vec<String>) {
            if depth > MAX_DIR_DEPTH {
                return;
            }
            let Ok(rd) = std::fs::read_dir(dir) else { return };
            for e in rd.flatten() {
                let Ok(ft) = e.file_type() else { continue };
                let path = e.path();
                if ft.is_dir() {
                    scan(&path, depth + 1, out);
                } else if ft.is_file() && e.file_name().to_string_lossy() == DIR_META_FILE {
                    let Ok(meta) = read_meta_object_strict(&path) else { continue };
                    if let Some(id) = dir_obj_id(&meta) {
                        out.push(id);
                    }
                    for item in meta.get("list").and_then(|v| v.as_array()).map(Vec::as_slice).unwrap_or(&[]) {
                        if let Some(id) = item.as_object().and_then(json_id) {
                            out.push(id);
                        }
                    }
                }
            }
        }
        scan(&self.trash_dir(), 0, &mut out);
        out
    }

    /// Where the pictures of the notes are kept (read-write libraries).
    pub fn attach_dir(&self) -> PathBuf {
        self.root.join(SIDECAR_DIR).join("attachments")
    }

    /// Give an editable file or a folder another name (a file keeps its
    /// suffix); returns its new path. Valid cross-platform names rename on disk;
    /// names with restricted characters keep the disk path and persist `title` in `.meta.json`.
    pub fn rename(&self, rel: &str, main: &str) -> Result<String, String> {
        self.need_writable()?;
        if !rel.is_empty() && self.abs(rel)?.is_dir() {
            return self.rename_dir(rel, main);
        }
        let (path, kind) = self.editable(rel)?;
        let main = main.trim();
        if main.is_empty() {
            return Err("名称不能为空".into());
        }
        if main.contains('/') {
            return Err("名称不能包含「/」".into());
        }
        if check_name(main).is_err() {
            self.set_dir_meta_title(rel, Some(main))?;
            return Ok(rel.to_string());
        }
        let parent = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        let file = format!("{}{}", main, kind.suffix());
        let new_rel = if parent.is_empty() { file.clone() } else { format!("{}/{}", parent, file) };
        let old_name = rel.rsplit('/').next().unwrap_or(rel);
        let parent_dir = path.parent().unwrap_or(&self.root);
        if old_name == file {
            self.set_dir_meta_title(rel, None)?;
            return Ok(rel.to_string());
        }
        // a change of case only is the same file
        if old_name.to_lowercase() != file.to_lowercase() && Self::taken(parent_dir, &file) {
            return Err(format!("这里已经有叫「{}」的文件", file));
        }
        let new_path = self.abs(&new_rel)?;
        std::fs::rename(&path, &new_path).map_err(|e| format!("{}: {}", rel, e))?;
        if let Err(e) = rename_list_meta_entry(&parent_dir.join(DIR_META_FILE), old_name, &file, true) {
            let _ = std::fs::rename(&new_path, &path);
            return Err(e);
        }
        Ok(new_rel)
    }

    /// Take an editable file out of the folder: it is moved into
    /// `.smart-library/trash/` (not deleted for good). The pictures only it used go too.
    pub fn delete(&self, rel: &str) -> Result<(), String> {
        let empty = std::collections::HashSet::new();
        self.delete_preserving(rel, &empty, true)
    }

    /// Same as [`FolderLibrary::delete`], but spares pictures in `protected_pics`
    /// (e.g. pictures still referenced by recoverable snapshots) from being moved to trash.
    pub fn delete_preserving(
        &self,
        rel: &str,
        protected_pics: &std::collections::HashSet<String>,
        allow_forget: bool,
    ) -> Result<(), String> {
        let (path, _) = self.editable(rel)?;
        let names = self.referenced_pictures(rel)?;
        let parent_dir = path.parent().unwrap_or(&self.root).to_path_buf();
        let file_name = rel.rsplit('/').next().unwrap_or(rel).to_string();
        let saved_meta = peek_list_meta_entry_with_pos(&parent_dir.join(DIR_META_FILE), &file_name);
        self.to_trash(&path, rel, "file", saved_meta)?;
        let _ = remove_list_meta_entry(&parent_dir.join(DIR_META_FILE), &file_name);
        if allow_forget {
            let unused = names
                .into_iter()
                .filter(|name| !protected_pics.contains(name))
                .collect();
            self.forget_pictures(&unused);
        }
        Ok(())
    }

    /// Take a folder with everything in it out of the library (into the trash).
    pub fn delete_dir(&self, rel: &str) -> Result<(), String> {
        let empty = std::collections::HashSet::new();
        self.delete_dir_preserving(rel, &empty, true)
    }

    /// Same as [`FolderLibrary::delete_dir`], but spares pictures in `protected_pics`.
    pub fn delete_dir_preserving(
        &self,
        rel: &str,
        protected_pics: &std::collections::HashSet<String>,
        allow_forget: bool,
    ) -> Result<(), String> {
        self.need_writable()?;
        if rel.is_empty() || rel.split('/').any(|p| p.starts_with('.')) {
            return Err("不能删除这个文件夹".into());
        }
        let path = self.abs(rel)?;
        if !path.is_dir() {
            return Err(format!("文件夹不存在：{}", rel));
        }
        let names = self.referenced_pictures(rel)?;
        let parent_dir = path.parent().unwrap_or(&self.root).to_path_buf();
        let dir_name = rel.rsplit('/').next().unwrap_or(rel).to_string();
        let saved_meta = peek_list_meta_entry_with_pos(&parent_dir.join(DIR_META_FILE), &dir_name);
        self.to_trash(&path, rel, "dir", saved_meta)?;
        let _ = remove_list_meta_entry(&parent_dir.join(DIR_META_FILE), &dir_name);
        if allow_forget {
            let unused = names
                .into_iter()
                .filter(|name| !protected_pics.contains(name))
                .collect();
            self.forget_pictures(&unused);
        }
        Ok(())
    }

    fn trash_dir(&self) -> PathBuf {
        self.root.join(SIDECAR_DIR).join("trash")
    }

    fn trash_file(&self) -> PathBuf {
        self.root.join(SIDECAR_DIR).join(TRASH_FILE)
    }

    /// The entries of the trash index (empty when there is none or it cannot be read;
    fn safe_trash_entry(entry: &str) -> bool {
        !entry.is_empty()
            && entry != "."
            && entry != ".."
            && !entry.contains('/')
            && !entry.contains('\\')
            && !entry.contains(':')
            && !entry.contains('\0')
    }

    /// the files themselves are still listed from the folder).
    fn read_trash(&self) -> Vec<TrashItem> {
        let Ok(text) = std::fs::read_to_string(self.trash_file()) else { return Vec::new() };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return Vec::new() };
        v["items"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|i| {
                        let entry = i["entry"].as_str()?.to_string();
                        if !Self::safe_trash_entry(&entry) {
                            return None;
                        }
                        let meta = i.get("meta").filter(|m| !m.is_null()).cloned();
                        let meta_pos = i.get("meta_pos").and_then(|p| p.as_u64()).map(|p| p as usize);
                        Some(TrashItem {
                            entry,
                            rel: i["rel"].as_str().unwrap_or("").to_string(),
                            kind: i["kind"].as_str().unwrap_or("file").to_string(),
                            time: i["time"].as_i64().unwrap_or(0),
                            meta,
                            meta_pos,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn write_trash(&self, items: &[TrashItem]) -> Result<(), String> {
        let dir = self.root.join(SIDECAR_DIR);
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
        let out = serde_json::json!({
            "format": "smart-library-trash",
            "version": 1,
            "items": items.iter().map(|t| {
                let mut obj = serde_json::Map::new();
                obj.insert("entry".into(), serde_json::Value::String(t.entry.clone()));
                obj.insert("rel".into(), serde_json::Value::String(t.rel.clone()));
                obj.insert("kind".into(), serde_json::Value::String(t.kind.clone()));
                obj.insert("time".into(), serde_json::Value::Number(t.time.into()));
                if let Some(meta) = &t.meta {
                    obj.insert("meta".into(), meta.clone());
                }
                if let Some(pos) = t.meta_pos {
                    obj.insert("meta_pos".into(), serde_json::Value::Number((pos as u64).into()));
                }
                serde_json::Value::Object(obj)
            }).collect::<Vec<_>>(),
        });
        let text = serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?;
        let path = self.trash_file();
        let tmp = dir.join(format!(".{}.tmp", TRASH_FILE));
        std::fs::write(&tmp, text.as_bytes()).map_err(|e| format!("{}: {}", tmp.display(), e))?;
        std::fs::rename(&tmp, &path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("{}: {}", path.display(), e)
        })
    }

    /// Move something into the trash and remember where it came from.
    fn to_trash(
        &self,
        path: &Path,
        rel: &str,
        kind: &str,
        saved_meta: Option<(serde_json::Value, usize)>,
    ) -> Result<(), String> {
        let trash = self.trash_dir();
        std::fs::create_dir_all(&trash).map_err(|e| format!("{}: {}", trash.display(), e))?;
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut target = trash.join(format!("{}-{}", secs, name));
        let mut n = 1;
        while target.exists() {
            n += 1;
            target = trash.join(format!("{}-{}-{}", secs, n, name));
        }
        std::fs::rename(path, &target).map_err(|e| format!("{}: {}", path.display(), e))?;
        // the index is only a help for restoring: a failure must not undo the move
        let entry = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let (meta, meta_pos) = match saved_meta {
            Some((m, p)) => (Some(m), Some(p)),
            None => (None, None),
        };
        let mut items = self.read_trash();
        items.push(TrashItem {
            entry,
            rel: rel.to_string(),
            kind: kind.to_string(),
            time: secs as i64,
            meta,
            meta_pos,
        });
        if let Err(e) = self.write_trash(&items) {
            let _ = std::fs::rename(&target, path);
            return Err(e);
        }
        Ok(())
    }

    /// A picture (by its canonical name) into the trash, remembering its path.
    fn trash_picture(&self, path: &Path, name: &str) -> Result<(), String> {
        let rel = path
            .strip_prefix(&self.root)
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| format!("{}/attachments/{}", SIDECAR_DIR, name));
        self.to_trash(path, &rel, "picture", None)
    }

    // ------------------------------------------------------------ pictures

    /// Where a picture is kept: `.smart-library/attachments/<2 hex>/<2 hex>/<name>`
    /// (the first characters of the fingerprint name spread the files over folders).
    fn picture_path(&self, name: &str) -> Option<PathBuf> {
        crate::attach::sharded(&self.attach_dir(), name)
    }

    /// A picture pasted into a note: a file of its own under a name made of the fingerprint of
    /// its content and some more digits. Returns its name.
    pub fn store_picture(&self, note_rel: &str, bytes: &[u8], mime: &str) -> Result<String, String> {
        self.editable(note_rel)?;
        // every paste is a file of its own, so a picture goes with the note (or the reference) that has it
        let name = crate::attach::unique_name(bytes, mime)?;
        let path = self.picture_path(&name).ok_or("图片名不对")?;
        let dir = path.parent().unwrap_or(&self.root);
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
        // the same content may be kept already (same fingerprint, another end): the new file is a hard
        // link to it, so a picture used by many notes takes the space once and still goes with each note
        let (fp, ext) = (&name[..32], name.rsplit('.').next().unwrap_or("png"));
        let same = std::fs::read_dir(dir).ok().and_then(|rd| {
            rd.flatten().map(|e| e.path()).find(|p| {
                p.is_file() && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(fp) && n.ends_with(&format!(".{}", ext)))
            })
        });
        match same {
            Some(src) => {
                if std::fs::hard_link(&src, &path).is_err() {
                    std::fs::copy(&src, &path).map_err(|e| format!("{}: {}", path.display(), e))?;
                }
            }
            None => std::fs::write(&path, bytes).map_err(|e| format!("{}: {}", path.display(), e))?,
        }
        Ok(name)
    }

    /// The file of a picture. Earlier versions kept them flat in the attachments
    /// folder, or beside the note in `<file>.assets`; those are found too.
    pub fn find_picture(&self, name: &str) -> Option<PathBuf> {
        let p = self.picture_path(name)?;
        if p.is_file() {
            return Some(p);
        }
        let flat = self.attach_dir().join(name);
        if flat.is_file() {
            return Some(flat);
        }
        if let Some(f) = self.find_in_assets(&self.root, name) {
            return Some(f);
        }
        // a picture the trash still has (an undo in the editor brings back a link whose file was taken away)
        let tail = format!("-{}", name);
        let trash = self.root.join(SIDECAR_DIR).join("trash");
        std::fs::read_dir(trash)
            .ok()?
            .flatten()
            .find(|e| e.file_name().to_string_lossy().ends_with(&tail) && e.path().is_file())
            .map(|e| e.path())
    }

    fn find_in_assets(&self, dir: &Path, name: &str) -> Option<PathBuf> {
        for e in std::fs::read_dir(dir).ok()?.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with('.') || !e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let p = e.path();
            if is_assets_dir(&n) {
                if p.join(name).is_file() {
                    return Some(p.join(name));
                }
            } else if let Some(f) = self.find_in_assets(&p, name) {
                return Some(f);
            }
        }
        None
    }

    /// The text of an editable file as it is written to disk. A Markdown note gets
    /// relative links to its pictures (`![](../.smart-library/attachments/5c/99/<名>.png)`,
    /// so other programs show them), the data of a map or board keeps `attach:<名>`.
    /// Restore referenced pictures from the trash or earlier storage layouts.
    fn prepare_save(&self, rel: &str, content: &str, names: &[String]) -> Result<String, String> {
        let (_, kind) = self.editable(rel)?;
        for n in names {
            let Some(dst) = self.picture_path(n) else { continue };
            if !dst.exists() {
                if let Some(src) = self.find_picture(n) {
                    let dir = dst.parent().unwrap_or(&self.root);
                    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
                    std::fs::copy(&src, &dst).map_err(|e| format!("{}: {}", dst.display(), e))?;
                }
            }
        }
        Ok(if kind == EditKind::Markdown { attach_to_links(content, rel) } else { content.to_string() })
    }

    /// Commit the note before removing pictures referenced by the old text.
    pub fn save_edit(&self, rel: &str, content: &str, expected: Option<&str>) -> Result<String, String> {
        let empty = std::collections::HashSet::new();
        self.save_edit_preserving(rel, content, expected, &empty, true)
    }

    /// Commit the note and move newly unreferenced pictures to trash, except
    /// any picture listed in `protected_pics` (for example, pictures still
    /// referenced by recoverable document snapshots). When `allow_forget` is
    /// false (e.g. `snapshots.db` is degraded), no pictures are moved to trash.
    pub fn save_edit_preserving(
        &self,
        rel: &str,
        content: &str,
        expected: Option<&str>,
        protected_pics: &std::collections::HashSet<String>,
        allow_forget: bool,
    ) -> Result<String, String> {
        let (previous, stamp) = self.read_edit(rel)?;
        if expected.is_some_and(|value| value != stamp) {
            return Err(external_edit_error());
        }
        let names = crate::attach::refs(content);
        let prepared = self.prepare_save(rel, content, &names)?;
        let saved = self.write_edit(rel, &prepared, Some(&stamp))?;
        if allow_forget {
            let unused = crate::attach::refs(&to_editor(&previous))
                .into_iter()
                .filter(|name| !names.contains(name) && !protected_pics.contains(name))
                .collect();
            self.forget_pictures(&unused);
        }
        Ok(saved)
    }

    /// A Markdown note is somewhere else now: its links to pictures are relative to it, so they are written again.
    fn relink(&self, rel: &str) {
        let Ok(path) = self.abs(rel) else { return };
        if EditKind::of(rel.rsplit('/').next().unwrap_or(rel)) != Some(EditKind::Markdown) {
            return;
        }
        let Ok(bytes) = std::fs::read(&path) else { return };
        let text = decode_auto(&bytes);
        if !text.contains(".smart-library/attachments/") && !text.contains(".assets/") {
            return;
        }
        // Rewrite the links *and* move old `.assets/` or flat pictures into the
        // sharded attachment store, so the file on disk stays valid in git and
        // other editors (not only through `find_picture`'s fallback).
        let editor = to_editor(&text);
        let names = crate::attach::refs(&editor);
        let new = match self.prepare_save(rel, &editor, &names) {
            Ok(next) => next,
            Err(_) => attach_to_links(&editor, rel),
        };
        if new != text {
            let _ = std::fs::write(&path, new.as_bytes());
        }
    }

    /// The pictures the editable files below `rel` ("" for all) refer to.
    /// Any unreadable file or folder is an error: treating it as "no pictures"
    /// would let the cleanup delete pictures that are still referenced.
    fn referenced_pictures(&self, rel: &str) -> Result<std::collections::HashSet<String>, String> {
        fn walk(
            lib: &FolderLibrary,
            rel: &str,
            depth: usize,
            out: &mut std::collections::HashSet<String>,
        ) -> Result<(), String> {
            if depth > MAX_DIR_DEPTH {
                return Err(format!("目录层级超过 {} 层：{}", MAX_DIR_DEPTH, rel));
            }
            let path = lib.abs(rel)?;
            if !rel.is_empty() && path.is_file() {
                if EditKind::of(rel.rsplit('/').next().unwrap_or(rel)).is_some() {
                    let bytes = std::fs::read(&path)
                        .map_err(|e| format!("{}: {}", path.display(), e))?;
                    out.extend(crate::attach::refs(&to_editor(&decode_auto(&bytes))));
                }
                return Ok(());
            }
            for e in lib.children(rel)? {
                if e.is_dir {
                    walk(lib, &e.rel, depth + 1, out)?;
                } else if EditKind::of(&e.name).is_some() {
                    let path = lib.abs(&e.rel)?;
                    let bytes = std::fs::read(&path)
                        .map_err(|err| format!("{}: {}", path.display(), err))?;
                    out.extend(crate::attach::refs(&to_editor(&decode_auto(&bytes))));
                }
            }
            Ok(())
        }
        let mut out = std::collections::HashSet::new();
        walk(self, rel, 0, &mut out)?;
        Ok(out)
    }

    /// After a note or folder has been taken out: the pictures it used that no other note uses go to the trash too.
    fn forget_pictures(&self, names: &std::collections::HashSet<String>) {
        if names.is_empty() {
            return;
        }
        // A failed scan must not delete anything: keep every picture.
        let Ok(still) = self.referenced_pictures("") else { return };
        for n in names.iter().filter(|n| !still.contains(*n)) {
            if let Some(p) = self.picture_path(n).filter(|p| p.is_file()) {
                let _ = self.trash_picture(&p, n);
            }
        }
    }

    /// Delete pictures that no note refers to (recently saved pictures are spared).
    pub fn clean_pictures(&self) -> Result<(usize, u64), String> {
        let empty = std::collections::HashSet::new();
        self.clean_pictures_excluding(&empty)
    }

    /// The pictures referenced by editable documents currently sitting in this
    /// folder library's trash (`.smart-library/trash`), so cleaning unused
    /// pictures never breaks images that a trashed note still needs on restore.
    fn trashed_referenced_pictures(&self) -> Result<std::collections::HashSet<String>, String> {
        fn walk_trash(
            dir: &Path,
            depth: usize,
            out: &mut std::collections::HashSet<String>,
        ) -> Result<(), String> {
            if depth > MAX_DIR_DEPTH {
                return Err(format!("回收站目录层级超过 {} 层：{}", MAX_DIR_DEPTH, dir.display()));
            }
            let rd = match std::fs::read_dir(dir) {
                Ok(rd) => rd,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(format!("{}: {}", dir.display(), e)),
            };
            for e in rd {
                let e = e.map_err(|err| format!("{}: {}", dir.display(), err))?;
                let p = e.path();
                let ft = e.file_type().map_err(|err| format!("{}: {}", p.display(), err))?;
                if ft.is_symlink() {
                    continue;
                }
                if ft.is_dir() {
                    walk_trash(&p, depth + 1, out)?;
                } else if ft.is_file() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if EditKind::of(&name).is_some() {
                        let bytes = std::fs::read(&p)
                            .map_err(|err| format!("{}: {}", p.display(), err))?;
                        out.extend(crate::attach::refs(&to_editor(&decode_auto(&bytes))));
                    }
                }
            }
            Ok(())
        }
        let mut out = std::collections::HashSet::new();
        walk_trash(&self.trash_dir(), 0, &mut out)?;
        Ok(out)
    }

    /// Same as [`FolderLibrary::clean_pictures`], but spares any picture in
    /// `protected_pics` (such as pictures still referenced by document snapshots)
    /// as well as pictures referenced by notes currently in the folder trash.
    pub fn clean_pictures_excluding(
        &self,
        protected_pics: &std::collections::HashSet<String>,
    ) -> Result<(usize, u64), String> {
        self.need_writable()?;
        let mut removed = (0, 0);
        let mut still = self.referenced_pictures("")?;
        still.extend(self.trashed_referenced_pictures()?);
        still.extend(protected_pics.iter().cloned());
        let recent = std::time::Duration::from_secs(60);
        fn walk(dir: &Path, still: &std::collections::HashSet<String>, recent: std::time::Duration, removed: &mut (usize, u64)) -> Result<(), String> {
            let rd = match std::fs::read_dir(dir) {
                Ok(rd) => rd,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(format!("{}: {}", dir.display(), e)),
            };
            for e in rd.flatten() {
                let p = e.path();
                let n = e.file_name().to_string_lossy().into_owned();
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    walk(&p, still, recent, removed)?;
                    let _ = std::fs::remove_dir(&p); // only when it is empty now
                } else if crate::attach::is_name(&n) && !still.contains(&n) {
                    let fresh = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|a| a < recent);
                    if !fresh {
                        let bytes = e.metadata().map(|m| m.len()).unwrap_or(0);
                        std::fs::remove_file(&p).map_err(|e| format!("{}: {}", p.display(), e))?;
                        removed.0 += 1;
                        removed.1 += bytes;
                    }
                }
            }
            Ok(())
        }
        walk(&self.attach_dir(), &still, recent, &mut removed)?;
        Ok(removed)
    }

    /// Count all files currently sitting in `.smart-library/trash` (including
    /// hidden trashed pictures) so the UI knows whether emptying trash will free space.
    pub fn trash_file_count(&self) -> usize {
        let trash = self.root.join(SIDECAR_DIR).join("trash");
        fn count(dir: &Path, total: &mut usize) {
            let Ok(rd) = std::fs::read_dir(dir) else { return };
            for e in rd.flatten() {
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    count(&e.path(), total);
                } else {
                    *total += 1;
                }
            }
        }
        let mut total = 0usize;
        count(&trash, &mut total);
        total
    }

    pub fn empty_trash(&self) -> Result<(usize, u64), String> {
        self.need_writable()?;
        let mut removed = (0, 0);
        let trash = self.root.join(SIDECAR_DIR).join("trash");
        fn count(dir: &Path, removed: &mut (usize, u64)) {
            let Ok(rd) = std::fs::read_dir(dir) else { return };
            for e in rd.flatten() {
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    count(&e.path(), removed);
                } else {
                    removed.0 += 1;
                    removed.1 += e.metadata().map(|m| m.len()).unwrap_or(0);
                }
            }
        }
        count(&trash, &mut removed);
        if trash.exists() {
            std::fs::remove_dir_all(&trash).map_err(|e| format!("{}: {}", trash.display(), e))?;
        }
        // the index goes with the trash it describes (a failure leaves an empty one at worst)
        let _ = std::fs::remove_file(self.trash_file());
        Ok(removed)
    }

    /// The deleted documents and folders, newest first. Pictures are left out:
    /// they come back with the notes that use them. Entries of an earlier version
    /// (a flat `<time>-<name>`, no index) are listed too, with the top as their place.
    pub fn trash(&self) -> Result<Vec<TrashItem>, String> {
        let dir = self.trash_dir();
        let Ok(rd) = std::fs::read_dir(&dir) else { return Ok(Vec::new()) };
        let mut index = self.read_trash();
        let mut out = Vec::new();
        let mut present = std::collections::HashSet::new();
        for e in rd.flatten() {
            let entry = e.file_name().to_string_lossy().into_owned();
            present.insert(entry.clone());
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let rec = index.iter().find(|t| t.entry == entry);
            let (rel, kind, time, meta, meta_pos) = match rec {
                Some(t) => (t.rel.clone(), t.kind.clone(), t.time, t.meta.clone(), t.meta_pos),
                None => {
                    let name = original_name(&entry).to_string();
                    if is_dir {
                        (name, "dir".to_string(), entry_time(&entry), None, None)
                    } else if crate::attach::is_name(&name) {
                        (String::new(), "picture".to_string(), entry_time(&entry), None, None)
                    } else {
                        (name, "file".to_string(), entry_time(&entry), None, None)
                    }
                }
            };
            if kind == "picture" {
                continue;
            }
            out.push(TrashItem { entry, rel, kind, time, meta, meta_pos });
        }
        let before = index.len();
        index.retain(|t| present.contains(&t.entry));
        if index.len() != before {
            let _ = self.write_trash(&index);
        }
        out.sort_by(|a, b| b.time.cmp(&a.time).then_with(|| a.rel.cmp(&b.rel)));
        Ok(out)
    }

    /// Put a trashed file or folder back where it came from (a free name next to
    /// the original when that place is taken). Pictures the restored notes use
    /// come back too. Returns where it went and how many pictures returned.
    pub fn restore(&self, entry: &str) -> Result<RestoreReport, String> {
        self.need_writable()?;
        if !Self::safe_trash_entry(entry) {
            return Err("回收站条目不对".into());
        }
        let src = self.trash_dir().join(entry);
        if !src.exists() {
            return Err("回收站里没有这一项".into());
        }
        let mut index = self.read_trash();
        let rec = index.iter().find(|t| t.entry == entry).cloned();
        let kind = rec
            .as_ref()
            .map(|r| r.kind.clone())
            .unwrap_or_else(|| if src.is_dir() { "dir".into() } else { "file".into() });
        if kind == "picture" {
            return Err("图片不单独恢复，它会随使用它的笔记一起回来".into());
        }
        // the indexed place, else the name the old scheme kept; never something
        // that would land outside the library (an empty rel above all)
        let rel = match rec.as_ref().map(|r| r.rel.clone()).filter(|r| safe_trash_rel(r)) {
            Some(r) => r,
            None => original_name(entry).to_string(),
        };
        if !safe_trash_rel(&rel) {
            return Err("这一项没有可以恢复的名称".into());
        }
        let want = self.abs(&rel)?;
        let saved_meta = rec.as_ref().and_then(|r| r.meta.clone());
        if saved_meta.is_some() {
            let want_parent = want.parent().unwrap_or(&self.root);
            read_meta_object_strict(&want_parent.join(DIR_META_FILE))?;
        }
        let merged_into_existing = src.is_dir() && want.is_dir();
        let dst = if merged_into_existing {
            // the folder is there again (restoring the note inside it recreated it,
            // or a new one was made): put its contents back into it instead of
            // making `b 2`; only names that already exist get a number
            self.merge_dir(&src, &want)?;
            let _ = std::fs::remove_dir(&src);
            want
        } else {
            let dst = self.free_path(want, src.is_dir())?;
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("{}: {}", parent.display(), e))?;
            }
            std::fs::rename(&src, &dst).map_err(|e| format!("{}: {}", src.display(), e))?;
            dst
        };
        let rel = dst.strip_prefix(&self.root).unwrap_or(&dst).to_string_lossy().replace('\\', "/");
        if let Some(meta_entry) = saved_meta {
            let parent_dir = dst.parent().unwrap_or(&self.root);
            if let Some(restored_name) = dst.file_name().and_then(|n| n.to_str()) {
                let meta_pos = rec.as_ref().and_then(|r| r.meta_pos);
                if let Err(e) = insert_list_meta_entry_at(
                    &parent_dir.join(DIR_META_FILE),
                    restored_name,
                    meta_entry,
                    meta_pos,
                ) {
                    if !merged_into_existing {
                        let _ = std::fs::rename(&dst, &src);
                    }
                    return Err(e);
                }
            }
        }
        index.retain(|t| t.entry != entry);
        let mut pictures = 0;
        for name in self.refs_at(&dst) {
            let Some(target) = self.picture_path(&name) else { continue };
            if target.is_file() {
                continue; // still there, or shared with a note that was not deleted
            }
            let (pos, from) = match index
                .iter()
                .position(|t| t.kind == "picture" && Self::safe_trash_entry(&t.entry) && rel_name(&t.rel) == name)
            {
                Some(i) => (Some(i), self.trash_dir().join(&index[i].entry)),
                None => match legacy_picture(&self.trash_dir(), &name) {
                    Some(p) => (None, p),
                    None => continue,
                },
            };
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("{}: {}", parent.display(), e))?;
            }
            if std::fs::rename(&from, &target).is_ok() {
                pictures += 1;
                if let Some(i) = pos {
                    index.remove(i);
                }
            }
        }
        // the files are back; a failed index write only loses the help for the
        // next restore (the trash folder is still scanned, the entry is gone)
        let _ = self.write_trash(&index);
        Ok(RestoreReport { rel, pictures })
    }

    /// `dst` itself, or the first free `name 2`, `name 3` … next to it when its
    /// name is taken (a folder is not numbered unless a *file* has its name).
    fn free_path(&self, dst: PathBuf, is_dir: bool) -> Result<PathBuf, String> {
        let parent = dst.parent().map(Path::to_path_buf).unwrap_or_else(|| self.root.clone());
        let name = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if !Self::taken(&parent, &name) {
            return Ok(dst);
        }
        let (stem, ext) = if is_dir {
            (name.as_str(), "")
        } else if let Some(k) = EditKind::of(&name) {
            let split = name.len().saturating_sub(k.suffix().len());
            (&name[..split], &name[split..])
        } else {
            match name.rfind('.') {
                Some(i) if i > 0 => (&name[..i], &name[i..]),
                _ => (name.as_str(), ""),
            }
        };
        for n in 2..10000 {
            let cand = format!("{} {}{}", stem, n, ext);
            if !Self::taken(&parent, &cand) {
                return Ok(parent.join(cand));
            }
        }
        Err("没有可用的名称".into())
    }

    /// Move the contents of `src` into the folder `dst` that is there already,
    /// folder by folder; a name taken in `dst` gets a number (no file is replaced).
    /// Entries from `src/.meta.json` are merged into `dst/.meta.json` under their
    /// final restored filenames instead of creating `.meta 2.json`.
    fn merge_dir(&self, src: &Path, dst: &Path) -> Result<(), String> {
        let _guard = meta_io_lock();
        self.merge_dir_inner(src, dst)
    }

    fn merge_dir_inner(&self, src: &Path, dst: &Path) -> Result<(), String> {
        let src_meta = src.join(DIR_META_FILE);
        let dst_meta = dst.join(DIR_META_FILE);
        let has_src_meta = src_meta.is_file();
        if has_src_meta && dst_meta.exists() {
            // Validate destination `.meta.json` before moving any files so corrupt JSON
            // aborts cleanly without losing source metadata.
            read_meta_object_strict(&dst_meta)?;
        }
        let rd = std::fs::read_dir(src).map_err(|e| format!("{}: {}", src.display(), e))?;
        let mut renamed: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for e in rd {
            let e = e.map_err(|err| format!("{}: {}", src.display(), err))?;
            let from = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if name == DIR_META_FILE {
                continue;
            }
            let to = dst.join(&name);
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir && to.is_dir() {
                self.merge_dir_inner(&from, &to)?;
                let _ = std::fs::remove_dir(&from); // empty now
                renamed.insert(name.clone(), name);
            } else {
                let target = self.free_path(to, is_dir)?;
                let final_name = target
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| name.clone());
                std::fs::rename(&from, &target).map_err(|e| format!("{}: {}", from.display(), e))?;
                renamed.insert(name, final_name);
            }
        }
        if has_src_meta {
            if !dst_meta.exists() {
                // Fast path: destination had no `.meta.json`, rename directly if no file names changed.
                let any_renamed = renamed.iter().any(|(a, b)| a != b);
                if !any_renamed {
                    std::fs::rename(&src_meta, &dst_meta)
                        .map_err(|e| format!("{}: {}", src_meta.display(), e))?;
                    return Ok(());
                }
            }
            let src_root = read_meta_object_strict(&src_meta)?;
            // Merge directory-level `.` (or legacy `*`) properties for keys missing in destination.
            if let Some(src_dot) = src_root
                .get(".")
                .or_else(|| src_root.get("*"))
                .and_then(|v| v.as_object())
            {
                let mut dst_root = read_meta_object_strict(&dst_meta)?;
                let mut dst_dot = dst_root
                    .get(".")
                    .or_else(|| dst_root.get("*"))
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
                let mut changed = false;
                for (k, v) in src_dot {
                    if !dst_dot.contains_key(k) {
                        dst_dot.insert(k.clone(), v.clone());
                        changed = true;
                    }
                }
                if changed {
                    dst_root.remove("*");
                    dst_root.insert(".".into(), serde_json::Value::Object(dst_dot));
                    write_or_remove_meta_json(&dst_meta, dst_root)?;
                }
            }
            if let Some(src_list) = src_root.get("list").and_then(|v| v.as_array()) {
                for item in src_list {
                    let old_name = match item {
                        serde_json::Value::Object(o) => o.get("name").and_then(|v| v.as_str()),
                        serde_json::Value::String(s) => Some(s.as_str()),
                        _ => None,
                    };
                    let Some(old_name) = old_name else { continue };
                    let final_name = renamed.get(old_name).map(String::as_str).unwrap_or(old_name);
                    insert_list_meta_entry_at_unlocked(&dst_meta, final_name, item.clone(), None)?;
                }
            }
            std::fs::remove_file(&src_meta)
                .map_err(|e| format!("{}: {}", src_meta.display(), e))?;
        }
        Ok(())
    }

    /// The pictures the notes at `path` (a file or a folder) refer to.
    fn refs_at(&self, path: &Path) -> Vec<String> {
        fn walk(p: &Path, out: &mut Vec<String>) {
            let Ok(meta) = std::fs::metadata(p) else { return };
            if meta.is_dir() {
                if let Ok(rd) = std::fs::read_dir(p) {
                    for e in rd.flatten() {
                        walk(&e.path(), out);
                    }
                }
            } else if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                if EditKind::of(name).is_none() {
                    return;
                }
                if let Ok(bytes) = std::fs::read(p) {
                    for n in crate::attach::refs(&to_editor(&decode_auto(&bytes))) {
                        if !out.contains(&n) {
                            out.push(n);
                        }
                    }
                }
            }
        }
        let mut out = Vec::new();
        walk(path, &mut out);
        out
    }

    /// Index documents for every file.
    pub fn docs<'a>(
        &'a self,
        files: &'a [FolderFile],
    ) -> impl Iterator<Item = Result<IndexDoc, String>> + 'a {
        self.docs_with_issues(files, |_| {})
    }

    pub fn docs_with_issues<'a>(
        &'a self,
        files: &'a [FolderFile],
        on_issue: impl FnMut(FolderIndexIssue) + 'a,
    ) -> impl Iterator<Item = Result<IndexDoc, String>> + 'a {
        self.docs_with_properties(files, None, on_issue)
    }

    pub fn docs_with_properties<'a>(
        &'a self,
        files: &'a [FolderFile],
        overlay: Option<&'a crate::props::Overlay>,
        mut on_issue: impl FnMut(FolderIndexIssue) + 'a,
    ) -> impl Iterator<Item = Result<IndexDoc, String>> + 'a {
        let mut meta_cache: std::collections::HashMap<String, Option<DirMeta>> = std::collections::HashMap::new();
        let mut alias_cache: std::collections::HashMap<String, Option<std::collections::BTreeMap<String, Vec<String>>>> =
            std::collections::HashMap::new();
        let mut dir_title_cache: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        files.iter().map(move |f| {
            let article = self.article_with_issue(&f.rel, None, |reason| {
                on_issue(FolderIndexIssue { path: f.rel.clone(), reason, metadata_only: true });
            });
            let a = article.inspect_err(|reason| {
                on_issue(FolderIndexIssue { path: f.rel.clone(), reason: reason.clone(), metadata_only: false });
            })?;
            let folders: Vec<&str> = {
                let mut v: Vec<&str> = f.rel.split('/').collect();
                v.pop();
                v
            };
            let mut folder_titles: Vec<String> = Vec::with_capacity(folders.len());
            let mut cur_dir = String::new();
            for part in &folders {
                if !cur_dir.is_empty() {
                    cur_dir.push('/');
                }
                cur_dir.push_str(part);
                let title = dir_title_cache
                    .entry(cur_dir.clone())
                    .or_insert_with(|| {
                        read_dir_own_title(&self.root.join(&cur_dir)).unwrap_or_else(|| (*part).to_string())
                    })
                    .clone();
                folder_titles.push(title);
            }
            let mut facets = Vec::new();
            let mut bulei = vec!["bulei".to_string()];
            bulei.extend(folder_titles.iter().take(2).cloned());
            if bulei.len() > 1 {
                facets.push(bulei);
            }
            let book = folder_titles.last().cloned().unwrap_or_else(|| {
                read_library_meta(&self.root)
                    .title
                    .or_else(|| self.root.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .unwrap_or_default()
            });
            facets.push(vec!["book".to_string(), book.clone()]);
            let ext = ext_of(&f.name);
            if !ext.is_empty() {
                facets.push(vec!["kind".to_string(), ext]);
            }
            let mut text = a.text.text;
            let (meta, local) = self.resolve_dir_meta(&folders, Some(&f.name), &mut meta_cache, |path| {
                overlay.and_then(|o| o.folder_at(path))
            });
            if let Some(dims) = meta {
                if !local.contains_key("index_content") && dims.get("index_content").and_then(|v| v.first()).is_some_and(|v| v == "off") {
                    text.clear();
                }
                apply_dir_meta_facets(&mut facets, &dims);
            }
            let mut aliases = Vec::new();
            if let Some(parent_title) = folder_titles.last() {
                let p = parent_title.trim();
                if !p.is_empty() {
                    aliases.push(p.to_string());
                }
            }
            let mut rel_dir = String::new();
            for depth in 0..=folders.len() {
                if depth > 0 {
                    if !rel_dir.is_empty() {
                        rel_dir.push('/');
                    }
                    rel_dir.push_str(folders[depth - 1]);
                }
                let entry = alias_cache.entry(rel_dir.clone()).or_insert_with(|| {
                    let p = if rel_dir.is_empty() {
                        self.root.join(DIR_META_FILE)
                    } else {
                        self.root.join(&rel_dir).join(DIR_META_FILE)
                    };
                    read_dir_meta_list_field(&p, "aliases")
                });
                if let Some(map) = entry {
                    if let Some(dir_aliases) = map.get(".") {
                        for a in dir_aliases {
                            if !aliases.iter().any(|x| x == a) {
                                aliases.push(a.clone());
                            }
                        }
                    }
                    if depth == folders.len() {
                        if let Some(file_aliases) = map.get(&f.name) {
                            for a in file_aliases {
                                if !aliases.iter().any(|x| x == a) {
                                    aliases.push(a.clone());
                                }
                            }
                        }
                    }
                }
            }
            let mut doc = IndexDoc {
                path: f.rel.clone(),
                book,
                juan: 0,
                title: f.title.clone(),
                text,
                facets,
                keys: path_keys(&f.rel),
                aliases,
            };
            crate::props::apply_index_dims(&mut doc, local);
            if let Some(o) = overlay {
                o.apply_aliases(&mut doc);
            }
            Ok(doc)
        })
    }

    /// Persist custom item order into `<dir>/.meta.json` under `"list"`, preserving
    /// `"*"` and every item's existing metadata fields.
    pub fn set_dir_order(&self, rel_dir: &str, order: &[String]) -> Result<(), String> {
        self.need_writable()?;
        let _guard = meta_io_lock();
        let dir = self.abs(rel_dir)?;
        let meta_path = dir.join(DIR_META_FILE);
        let mut root = read_meta_object_strict(&meta_path)?;

        // Index existing item objects from `"list"` by their `"name"`
        let mut existing: std::collections::HashMap<String, serde_json::Map<String, serde_json::Value>> =
            std::collections::HashMap::new();
        if let Some(arr) = root.get("list").and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(obj) = item.as_object() {
                    if let Some(name) = obj.get("name").and_then(|v| v.as_str()) {
                        existing.insert(name.to_string(), obj.clone());
                    }
                }
            }
        }

        let mut new_list: Vec<serde_json::Value> = Vec::with_capacity(order.len());
        let mut seen = std::collections::HashSet::new();
        for name in order {
            if !seen.insert(name.clone()) {
                continue;
            }
            let obj = existing.remove(name).unwrap_or_else(|| {
                let mut m = serde_json::Map::new();
                m.insert("name".into(), serde_json::Value::String(name.clone()));
                m
            });
            new_list.push(serde_json::Value::Object(obj));
        }
        // Keep any remaining items that had custom metadata even if not in `order`
        if let Some(arr) = root.get("list").and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                    if seen.insert(name.to_string()) {
                        new_list.push(item.clone());
                    }
                }
            }
        }

        root.insert("list".into(), serde_json::Value::Array(new_list));
        root.remove("_order");
        let text = serde_json::to_string_pretty(&serde_json::Value::Object(root))
            .map_err(|e| e.to_string())?
            + "\n";
        write_meta_text(&meta_path, &text)
    }

    /// Resolved `.meta.json` dimensions (including `index_content`) for a file or folder path.
    pub fn dir_meta_dims(&self, rel: &str) -> Option<crate::props::Dims> {
        self.folder_dims(rel, |_| None).0
    }

    /// Only the `.meta.json` dimensions defined directly on `rel` (a folder's `"."`
    /// / legacy `"*"` or a file's own `"list"` entry), without inherited ancestor values.
    pub fn dir_meta_own_dims(&self, rel: &str) -> crate::props::Dims {
        let Ok(target) = self.abs(rel) else { return crate::props::Dims::new() };
        if target.is_dir() {
            read_dir_meta(&target.join(DIR_META_FILE))
                .and_then(|dm| dm.get(".").cloned())
                .unwrap_or_default()
        } else {
            let Some(parent) = target.parent() else { return crate::props::Dims::new() };
            let name = rel.rsplit('/').next().unwrap_or(rel);
            read_dir_meta(&parent.join(DIR_META_FILE))
                .and_then(|dm| dm.get(name).cloned())
                .unwrap_or_default()
        }
    }

    /// Resolved `.meta.json` dimensions inherited from ancestors of `rel`,
    /// excluding the entry defined directly on `rel` itself.
    pub fn dir_meta_inherited_dims(&self, rel: &str) -> Option<crate::props::Dims> {
        let is_dir = self.abs(rel).ok().is_some_and(|p| p.is_dir());
        let mut folders: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
        if is_dir {
            if folders.is_empty() {
                return None;
            }
            folders.pop();
        } else {
            folders.pop();
        }
        let mut cache = std::collections::HashMap::new();
        self.resolve_dir_meta(&folders, None, &mut cache, |_| None).0
    }

    /// Persist a file or folder's own dimensions into its `.meta.json`, preserving
    /// `"."`, `"list"` order, and any unrelated fields.
    pub fn set_dir_meta_dims(&self, rel: &str, dims: &crate::props::Dims) -> Result<(), String> {
        let cleaned = crate::props::clean(dims);
        self.update_dir_meta_entry(rel, !cleaned.is_empty(), |obj| {
            apply_dims_to_json_obj(obj, &cleaned);
        })
    }

    /// Only the `.meta.json` aliases defined directly on `rel` (a folder's `"."`
    /// / legacy `"*"` or a file's own `"list"` entry).
    pub fn dir_meta_own_aliases(&self, rel: &str) -> Vec<String> {
        self.dir_meta_own_list_field(rel, "aliases")
    }

    /// Persist a file or folder's aliases into its `.meta.json`, preserving all
    /// other fields and `"list"` order.
    pub fn set_dir_meta_aliases(&self, rel: &str, aliases: &[String]) -> Result<(), String> {
        self.set_dir_meta_list_field(rel, "aliases", aliases)
    }

    /// Every folder, the root included (as `""`), in tree order — the folders
    /// the node ID pass and the index's `.meta.json` stamps look at.
    pub fn all_dirs(&self) -> Vec<String> {
        let mut out = vec![String::new()];
        let mut failed = Vec::new();
        walk_dir_names(&self.root, "", 0, &mut out, &mut failed);
        out
    }

    /// All non-empty `.meta.json` aliases across all directories and files in the library.
    pub fn all_dir_meta_aliases(&self) -> std::collections::BTreeMap<String, Vec<String>> {
        self.all_dir_meta_list_field("aliases")
    }

    /// Every non-empty dimension set defined in any `.meta.json` of the library
    /// (for the property dialog's suggestions).
    pub fn all_dir_meta_dims(&self) -> Vec<crate::props::Dims> {
        let mut out = Vec::new();
        for rel_dir in std::iter::once(String::new()).chain(self.dirs()) {
            let meta_path = if rel_dir.is_empty() {
                self.root.join(DIR_META_FILE)
            } else {
                self.root.join(&rel_dir).join(DIR_META_FILE)
            };
            if let Some(meta) = read_dir_meta(&meta_path) {
                for (_, dims) in meta {
                    if !dims.is_empty() {
                        out.push(dims);
                    }
                }
            }
        }
        out
    }

    /// Display title of a file or folder (prefers `.meta.json` `title` over disk name).
    pub fn display_title(&self, rel: &str) -> String {
        if rel.is_empty() {
            return read_library_meta(&self.root)
                .title
                .or_else(|| self.root.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_default();
        }
        let name = rel.rsplit('/').next().unwrap_or(rel);
        if let Ok(target) = self.abs(rel) {
            if target.is_dir() {
                return read_dir_own_title(&target).unwrap_or_else(|| name.to_string());
            }
            if let Some(parent) = target.parent() {
                let titles = read_dir_titles(&parent.join(DIR_META_FILE));
                if let Some(t) = titles.get(name) {
                    return t.clone();
                }
            }
        }
        title_of(name).to_string()
    }

    /// Map of `rel_dir -> display_title` for all directories that define a custom `title` in `.meta.json`.
    pub fn dir_titles(&self) -> std::collections::HashMap<String, String> {
        let mut out = std::collections::HashMap::new();
        for d in self.dirs() {
            if let Some(t) = read_dir_own_title(&self.root.join(&d)) {
                out.insert(d, t);
            }
        }
        out
    }

    /// Persist or clear a file or folder's display `title` in `.meta.json`.
    pub fn set_dir_meta_title(&self, rel: &str, title: Option<&str>) -> Result<(), String> {
        let cleaned = title.map(str::trim).filter(|s| !s.is_empty()).map(String::from);
        self.update_dir_meta_entry(rel, cleaned.is_some(), |obj| {
            if let Some(ref t) = cleaned {
                obj.insert("title".into(), serde_json::Value::String(t.clone()));
            } else {
                obj.remove("title");
            }
        })
    }

    fn dir_meta_own_list_field(&self, rel: &str, key: &str) -> Vec<String> {
        let Ok(target) = self.abs(rel) else { return Vec::new() };
        if target.is_dir() {
            read_dir_meta_list_field(&target.join(DIR_META_FILE), key)
                .and_then(|mut m| m.remove("."))
                .unwrap_or_default()
        } else {
            let Some(parent) = target.parent() else { return Vec::new() };
            let name = rel.rsplit('/').next().unwrap_or(rel);
            read_dir_meta_list_field(&parent.join(DIR_META_FILE), key)
                .and_then(|mut m| m.remove(name))
                .unwrap_or_default()
        }
    }

    fn set_dir_meta_list_field(&self, rel: &str, key: &str, values: &[String]) -> Result<(), String> {
        let cleaned = clean_string_list(values);
        self.update_dir_meta_entry(rel, !cleaned.is_empty(), |obj| {
            apply_string_list_to_json_obj(obj, key, &cleaned);
        })
    }

    fn all_dir_meta_list_field(&self, key: &str) -> std::collections::BTreeMap<String, Vec<String>> {
        let mut out = std::collections::BTreeMap::new();
        let mut dir_cache: std::collections::HashMap<String, std::collections::BTreeMap<String, Vec<String>>> =
            std::collections::HashMap::new();

        let dirs = self.dirs();
        for rel_dir in std::iter::once(String::new()).chain(dirs) {
            let meta_path = if rel_dir.is_empty() {
                self.root.join(DIR_META_FILE)
            } else {
                self.root.join(&rel_dir).join(DIR_META_FILE)
            };
            if let Some(mut map) = read_dir_meta_list_field(&meta_path, key) {
                if let Some(own) = map.remove(".") {
                    if !own.is_empty() {
                        out.insert(rel_dir.clone(), own);
                    }
                }
                if !map.is_empty() {
                    dir_cache.insert(rel_dir, map);
                }
            }
        }

        for f in self.files() {
            let parent = f.rel.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
            if let Some(map) = dir_cache.get(parent) {
                if let Some(vals) = map.get(&f.name) {
                    if !vals.is_empty() {
                        out.insert(f.rel, vals.clone());
                    }
                }
            }
        }
        out
    }

    fn update_dir_meta_entry(
        &self,
        rel: &str,
        create_if_missing: bool,
        mut edit: impl FnMut(&mut serde_json::Map<String, serde_json::Value>),
    ) -> Result<(), String> {
        self.need_writable()?;
        let _guard = meta_io_lock();
        let target = self.abs(rel)?;
        let is_dir = target.is_dir();
        let meta_path = if is_dir {
            target.join(DIR_META_FILE)
        } else {
            target
                .parent()
                .ok_or_else(|| format!("无效路径：{}", rel))?
                .join(DIR_META_FILE)
        };
        if !meta_path.exists() && !create_if_missing {
            return Ok(());
        }
        let mut root = if meta_path.exists() {
            let text = std::fs::read_to_string(&meta_path)
                .map_err(|e| format!("{}: {}", meta_path.display(), e))?;
            let val: serde_json::Value = serde_json::from_str(&text)
                .map_err(|e| format!("解析 {} 失败：{}", meta_path.display(), e))?;
            val.as_object()
                .cloned()
                .ok_or_else(|| format!("{} 顶层必须是 JSON 对象", meta_path.display()))?
        } else {
            serde_json::Map::new()
        };

        if is_dir {
            let mut dir_obj = root
                .get(".")
                .or_else(|| root.get("*"))
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            edit(&mut dir_obj);
            root.remove("*");
            if dir_obj.is_empty() {
                root.remove(".");
            } else {
                root.insert(".".into(), serde_json::Value::Object(dir_obj));
            }
        } else {
            let file_name = rel.rsplit('/').next().unwrap_or(rel);
            let mut list = root
                .get("list")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let found_idx = find_list_item_idx(&list, file_name);
            if let Some(idx) = found_idx {
                let mut obj = if let Some(o) = list[idx].as_object() {
                    o.clone()
                } else {
                    let mut o = serde_json::Map::new();
                    o.insert(
                        "name".into(),
                        serde_json::Value::String(
                            list[idx].as_str().unwrap_or(file_name).to_string(),
                        ),
                    );
                    o
                };
                edit(&mut obj);
                list[idx] = serde_json::Value::Object(obj);
            } else if create_if_missing {
                let mut obj = serde_json::Map::new();
                obj.insert("name".into(), serde_json::Value::String(file_name.to_string()));
                edit(&mut obj);
                list.push(serde_json::Value::Object(obj));
            }
            if !list.is_empty() {
                root.insert("list".into(), serde_json::Value::Array(list));
            }
        }

        // Clearing the last field must remove the file, not leave `{}` behind:
        // an empty object still counts as "this library uses .meta.json" and
        // makes every document fall back to the “其他” facet.
        write_or_remove_meta_json(&meta_path, root)
    }

    /// Persist the library `id` and/or display `title` under `"."` in the root
    /// `.meta.json`, preserving all other fields and migrating legacy `"*"` to
    /// `"."`. Returns `Ok(true)` when the file was written, or `Ok(false)` when
    /// it already matched.
    pub fn set_library_identity(&self, id: Option<&str>, title: Option<&str>) -> Result<bool, String> {
        self.need_writable()?;
        let id = id.map(str::trim).filter(|s| !s.is_empty());
        let title = title.map(str::trim).filter(|s| !s.is_empty());
        if id.is_none() && title.is_none() {
            return Ok(false);
        }
        let _guard = meta_io_lock();
        let meta_path = self.root.join(DIR_META_FILE);
        let mut root = read_meta_object_strict(&meta_path)?;
        let had_legacy = root.contains_key("*");
        let mut dir_obj = root
            .get(".")
            .or_else(|| root.get("*"))
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let mut changed = false;
        if let Some(id) = id {
            if dir_obj.get("id").and_then(|v| v.as_str()) != Some(id) {
                dir_obj.insert("id".into(), serde_json::Value::String(id.to_string()));
                changed = true;
            }
        }
        if let Some(title) = title {
            if dir_obj.get("title").and_then(|v| v.as_str()) != Some(title) {
                dir_obj.insert("title".into(), serde_json::Value::String(title.to_string()));
                changed = true;
            }
        }
        if !changed && !had_legacy {
            return Ok(false);
        }
        root.remove("*");
        root.insert(".".into(), serde_json::Value::Object(dir_obj));
        let text = serde_json::to_string_pretty(&serde_json::Value::Object(root))
            .map_err(|e| e.to_string())?
            + "\n";
        write_meta_text(&meta_path, &text)?;
        Ok(true)
    }

    /// Persist the library display title under `"."` in the root `.meta.json`,
    /// preserving all other fields and migrating legacy `"*"` to `"."`.
    pub fn set_library_title(&self, title: &str) -> Result<(), String> {
        self.set_library_identity(None, Some(title)).map(|_| ())
    }

    /// The local properties that still apply after reading the source metadata,
    /// excluding the selected node's editable values.
    pub fn inherited_properties(&self, rel: &str, overlay: &crate::props::Overlay) -> crate::props::Dims {
        self.folder_dims(rel, |path| if path == rel { None } else { overlay.folder_at(path) }).1
    }

    fn folder_dims<'a>(
        &self,
        rel: &str,
        local_at: impl FnMut(&str) -> Option<&'a crate::props::Dims>,
    ) -> (Option<crate::props::Dims>, crate::props::Dims) {
        let mut cache = std::collections::HashMap::new();
        let is_dir = self.abs(rel).ok().is_some_and(|p| p.is_dir());
        let mut folders: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
        let file_name = if is_dir { None } else { folders.pop() };
        self.resolve_dir_meta(&folders, file_name, &mut cache, local_at)
    }

    fn resolve_dir_meta<'a>(
        &self,
        folders: &[&str],
        file_name: Option<&str>,
        cache: &mut std::collections::HashMap<String, Option<DirMeta>>,
        mut local_at: impl FnMut(&str) -> Option<&'a crate::props::Dims>,
    ) -> (Option<crate::props::Dims>, crate::props::Dims) {
        let mut found_any = false;
        let mut meta = crate::props::Dims::new();
        let mut local = crate::props::Dims::new();
        // At each node, source metadata can replace inherited values, and local edits win at that node.
        let mut merge_meta = |dims: &crate::props::Dims, local: &mut crate::props::Dims| {
            for (dim, vals) in dims {
                local.remove(dim);
                meta.insert(dim.clone(), vals.clone());
            }
        };
        let mut rel_dir = String::new();
        for depth in 0..=folders.len() {
            if depth > 0 {
                if !rel_dir.is_empty() {
                    rel_dir.push('/');
                }
                rel_dir.push_str(folders[depth - 1]);
            }
            let entry = cache.entry(rel_dir.clone()).or_insert_with(|| {
                let p = if rel_dir.is_empty() {
                    self.root.join(DIR_META_FILE)
                } else {
                    self.root.join(&rel_dir).join(DIR_META_FILE)
                };
                read_dir_meta(&p)
            });
            if let Some(dm) = entry {
                found_any = true;
                if let Some(dir_dims) = dm.get(".") { merge_meta(dir_dims, &mut local); }
            }
            if let Some(dims) = local_at(&rel_dir) {
                local.extend(dims.clone());
            }
            if let Some(name) = file_name.filter(|_| depth == folders.len()) {
                if let Some(own) = entry.as_ref().and_then(|dm| dm.get(name)) {
                    merge_meta(own, &mut local);
                }
                if !rel_dir.is_empty() { rel_dir.push('/'); }
                rel_dir.push_str(name);
                if let Some(dims) = local_at(&rel_dir) {
                    local.extend(dims.clone());
                }
            }
        }
        (found_any.then_some(meta), local)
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

/// Natural string comparison: digit runs compare numerically so `第2课` < `第10课`.
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ai = a.chars().peekable();
    let mut bi = b.chars().peekable();
    loop {
        match (ai.peek(), bi.peek()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(&ac), Some(&bc)) if ac.is_ascii_digit() && bc.is_ascii_digit() => {
                let mut an = String::new();
                while let Some(&c) = ai.peek() {
                    if c.is_ascii_digit() { an.push(c); ai.next(); } else { break; }
                }
                let mut bn = String::new();
                while let Some(&c) = bi.peek() {
                    if c.is_ascii_digit() { bn.push(c); bi.next(); } else { break; }
                }
                let av = an.trim_start_matches('0');
                let bv = bn.trim_start_matches('0');
                let ord = av.len().cmp(&bv.len()).then_with(|| av.cmp(bv)).then_with(|| an.len().cmp(&bn.len()));
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (Some(_), Some(_)) => {
                let ac = ai.next().unwrap().to_lowercase().next().unwrap_or('\0');
                let bc = bi.next().unwrap().to_lowercase().next().unwrap_or('\0');
                let ord = ac.cmp(&bc);
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

fn read_dir_own_title(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(DIR_META_FILE)).ok()?;
    let val: serde_json::Value = serde_json::from_str(&text).ok()?;
    val.as_object()?
        .get(".")
        .or_else(|| val.as_object()?.get("*"))?
        .as_object()?
        .get("title")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn read_dir_titles(path: &Path) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let Ok(text) = std::fs::read_to_string(path) else { return map };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else { return map };
    if let Some(arr) = val.get("list").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(obj) = item.as_object() {
                if let (Some(name), Some(title)) = (
                    obj.get("name").and_then(|v| v.as_str()),
                    obj.get("title").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()),
                ) {
                    map.insert(name.to_string(), title.to_string());
                }
            }
        }
    }
    map
}

/// The `id` of a `.meta.json` object (a `list` entry or a folder's `"."`).
fn json_id(obj: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    obj.get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// The ID a folder keeps in its own `.meta.json` (`"."`, or the old `"*"`).
fn dir_obj_id(meta: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    meta.get(".")
        .or_else(|| meta.get("*"))
        .and_then(|v| v.as_object())
        .and_then(json_id)
}

fn set_dir_obj_id(meta: &mut serde_json::Map<String, serde_json::Value>, id: String) {
    let mut obj = meta
        .get(".")
        .or_else(|| meta.get("*"))
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    obj.insert("id".into(), serde_json::Value::String(id));
    meta.remove("*");
    meta.insert(".".into(), serde_json::Value::Object(obj));
}

/// The ID to give `rel`: the derived one, or a random one when it is taken.
fn fresh_node_id(rel: &str, used: &mut std::collections::HashSet<String>) -> (String, bool) {
    let derived = FolderLibrary::derived_node_id(rel);
    if !used.contains(&derived) {
        used.insert(derived.clone());
        return (derived, false);
    }
    let id = random_node_id(used);
    used.insert(id.clone());
    (id, true)
}

fn random_node_id(used: &std::collections::HashSet<String>) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SALT: AtomicU64 = AtomicU64::new(0);
    loop {
        let salt = SALT.fetch_add(1, Ordering::Relaxed);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let mut h: u64 = 0xcbf29ce484222325;
        for b in now.to_le_bytes().iter().chain(salt.to_le_bytes().iter()) {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        let id = format!("n{h:016x}");
        if !used.contains(&id) {
            return id;
        }
    }
}

/// Every folder below the root (without the 5000 that the "move to" picker
/// stops at): a parent before its children, names in natural order.
fn walk_dir_names(dir: &Path, rel: &str, depth: usize, out: &mut Vec<String>, failed: &mut Vec<String>) {
    if depth > MAX_DIR_DEPTH {
        return;
    }
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => {
            failed.push(format!("{}: {e}", dir.display()));
            return;
        }
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.') && !is_assets_dir(n))
        .collect();
    names.sort_by(|a, b| natural_cmp(a, b));
    for name in names {
        let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
        out.push(child.clone());
        walk_dir_names(&dir.join(&name), &child, depth + 1, out, failed);
    }
}

fn find_list_item_idx(list: &[serde_json::Value], name: &str) -> Option<usize> {
    list.iter().position(|item| {
        item.as_object()
            .and_then(|o| o.get("name"))
            .and_then(|v| v.as_str())
            .or_else(|| item.as_str())
            == Some(name)
    })
}

fn write_or_remove_meta_json(meta_path: &Path, root: serde_json::Map<String, serde_json::Value>) -> Result<(), String> {
    if root.is_empty() {
        if meta_path.exists() {
            let _ = std::fs::remove_file(meta_path);
        }
        return Ok(());
    }
    let text = serde_json::to_string_pretty(&serde_json::Value::Object(root))
        .map_err(|e| e.to_string())?
        + "\n";
    write_meta_text(meta_path, &text)
}

fn peek_list_meta_entry_with_pos(
    meta_path: &Path,
    name: &str,
) -> Option<(serde_json::Value, usize)> {
    let text = std::fs::read_to_string(meta_path).ok()?;
    let root = serde_json::from_str::<serde_json::Value>(&text).ok()?.as_object()?.clone();
    let list = root.get("list")?.as_array()?;
    let idx = find_list_item_idx(list, name)?;
    Some((list[idx].clone(), idx))
}

fn read_meta_object_strict(
    meta_path: &Path,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    if !meta_path.exists() {
        return Ok(serde_json::Map::new());
    }
    let text = std::fs::read_to_string(meta_path)
        .map_err(|e| format!("{}: {}", meta_path.display(), e))?;
    let val = serde_json::from_str::<serde_json::Value>(&text)
        .map_err(|e| format!("{} 格式无效，已取消写入以避免覆盖原有配置：{}", meta_path.display(), e))?;
    val.as_object()
        .cloned()
        .ok_or_else(|| format!("{} 格式无效（根节点必须是 JSON 对象），已取消写入", meta_path.display()))
}

fn insert_list_meta_entry_at(
    meta_path: &Path,
    name: &str,
    entry: serde_json::Value,
    pos: Option<usize>,
) -> Result<(), String> {
    let _guard = meta_io_lock();
    insert_list_meta_entry_at_unlocked(meta_path, name, entry, pos)
}

/// Like [`insert_list_meta_entry_at`] for callers that already hold the lock
/// (trash restore merges many entries under one guard).
fn insert_list_meta_entry_at_unlocked(
    meta_path: &Path,
    name: &str,
    entry: serde_json::Value,
    pos: Option<usize>,
) -> Result<(), String> {
    let mut root = read_meta_object_strict(meta_path)?;
    let mut list = root
        .get("list")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let normalized = match entry {
        serde_json::Value::Object(mut obj) => {
            obj.insert("name".into(), serde_json::Value::String(name.to_string()));
            serde_json::Value::Object(obj)
        }
        serde_json::Value::String(_) => serde_json::Value::String(name.to_string()),
        other => other,
    };
    if let Some(idx) = find_list_item_idx(&list, name) {
        list[idx] = normalized;
    } else if let Some(p) = pos {
        let idx = p.min(list.len());
        list.insert(idx, normalized);
    } else {
        list.push(normalized);
    }
    root.insert("list".into(), serde_json::Value::Array(list));
    write_or_remove_meta_json(meta_path, root)
}

fn remove_list_meta_entry(
    meta_path: &Path,
    name: &str,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    let _guard = meta_io_lock();
    let text = std::fs::read_to_string(meta_path).ok()?;
    let mut root = serde_json::from_str::<serde_json::Value>(&text).ok()?.as_object()?.clone();
    let mut list = root.get("list")?.as_array()?.clone();
    let idx = find_list_item_idx(&list, name)?;
    let removed = list.remove(idx);
    if list.is_empty() {
        root.remove("list");
    } else {
        root.insert("list".into(), serde_json::Value::Array(list));
    }
    let _ = write_or_remove_meta_json(meta_path, root);
    removed.as_object().cloned()
}

fn rename_list_meta_entry(
    meta_path: &Path,
    old_name: &str,
    new_name: &str,
    clear_title: bool,
) -> Result<(), String> {
    if !meta_path.exists() {
        return Ok(());
    }
    let _guard = meta_io_lock();
    let mut root = read_meta_object_strict(meta_path)?;
    let Some(mut list) = root.get("list").and_then(|v| v.as_array()).cloned() else { return Ok(()) };
    let Some(idx) = find_list_item_idx(&list, old_name) else { return Ok(()) };
    match &list[idx] {
        serde_json::Value::Object(o) => {
            let mut obj = o.clone();
            obj.insert("name".into(), serde_json::Value::String(new_name.to_string()));
            if clear_title {
                obj.remove("title");
            }
            list[idx] = serde_json::Value::Object(obj);
        }
        serde_json::Value::String(_) => {
            list[idx] = serde_json::Value::String(new_name.to_string());
        }
        _ => return Ok(()),
    }
    root.insert("list".into(), serde_json::Value::Array(list));
    write_or_remove_meta_json(meta_path, root)
}

fn upsert_list_meta_entry(
    meta_path: &Path,
    name: &str,
    mut entry: serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    let _guard = meta_io_lock();
    let mut root = read_meta_object_strict(meta_path)?;
    let mut list = root
        .get("list")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    entry.insert("name".into(), serde_json::Value::String(name.to_string()));
    if let Some(idx) = find_list_item_idx(&list, name) {
        list[idx] = serde_json::Value::Object(entry);
    } else {
        list.push(serde_json::Value::Object(entry));
    }
    root.insert("list".into(), serde_json::Value::Array(list));
    write_or_remove_meta_json(meta_path, root)
}

fn read_dir_order(path: &Path) -> std::collections::HashMap<String, usize> {
    let mut map = std::collections::HashMap::new();
    let Ok(text) = std::fs::read_to_string(path) else { return map };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else { return map };
    if let Some(arr) = val.get("list").and_then(|v| v.as_array()) {
        for (i, item) in arr.iter().enumerate() {
            if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                map.entry(name.to_string()).or_insert(i);
            } else if let Some(name) = item.as_str() {
                map.entry(name.to_string()).or_insert(i);
            }
        }
    }
    map
}

fn apply_dims_to_json_obj(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    dims: &crate::props::Dims,
) {
    for (dim, _) in crate::props::DIMS {
        obj.remove(dim);
    }
    obj.remove("index_content");
    obj.remove("is_chapter");
    obj.remove("isChapter");
    for (dim, vals) in dims {
        if dim == "is_chapter" {
            if let Some(v) = vals.first() {
                if v == "on" || v == "off" {
                    obj.insert(dim.clone(), serde_json::Value::Bool(v == "on"));
                }
            }
            continue;
        }
        let value = match vals.as_slice() {
            [] => serde_json::Value::Array(Vec::new()),
            [one] => serde_json::Value::String(one.clone()),
            many => serde_json::Value::Array(
                many.iter()
                    .map(|s| serde_json::Value::String(s.clone()))
                    .collect(),
            ),
        };
        obj.insert(dim.clone(), value);
    }
}

fn parse_dims_obj(fields: &serde_json::Map<String, serde_json::Value>) -> crate::props::Dims {
    let mut raw = crate::props::Dims::new();
    for (dim, v) in fields {
        if dim == "is_chapter" || dim == "isChapter" {
            let normalized = match v {
                serde_json::Value::Bool(true) => Some("on"),
                serde_json::Value::Bool(false) => Some("off"),
                serde_json::Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                    "on" | "true" => Some("on"),
                    "off" | "false" => Some("off"),
                    _ => None,
                },
                serde_json::Value::Array(arr) => arr.first().and_then(|x| match x {
                    serde_json::Value::Bool(true) => Some("on"),
                    serde_json::Value::Bool(false) => Some("off"),
                    serde_json::Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                        "on" | "true" => Some("on"),
                        "off" | "false" => Some("off"),
                        _ => None,
                    },
                    _ => None,
                }),
                _ => None,
            };
            if let Some(val) = normalized {
                raw.insert("is_chapter".into(), vec![val.to_string()]);
            }
            continue;
        }
        if !crate::props::is_dim(dim) && dim != "index_content" {
            continue;
        }
        let list: Vec<String> = match v {
            serde_json::Value::String(s) => vec![s.clone()],
            serde_json::Value::Array(arr) => {
                arr.iter().filter_map(|x| x.as_str().map(String::from)).collect()
            }
            _ => continue,
        };
        raw.insert(dim.clone(), list);
    }
    crate::props::clean(&raw)
}

fn clean_string_list(values: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for v in values {
        let trimmed = v.trim();
        if !trimmed.is_empty() && !out.iter().any(|x| x == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn apply_string_list_to_json_obj(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    values: &[String],
) {
    if values.is_empty() {
        obj.remove(key);
    } else {
        obj.insert(
            key.into(),
            serde_json::Value::Array(
                values
                    .iter()
                    .map(|s| serde_json::Value::String(s.clone()))
                    .collect(),
            ),
        );
    }
}

fn parse_string_list_field(
    fields: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Vec<String> {
    let Some(v) = fields.get(key) else {
        return Vec::new();
    };
    let raw: Vec<String> = match v {
        serde_json::Value::String(s) => vec![s.clone()],
        serde_json::Value::Array(arr) => {
            arr.iter().filter_map(|x| x.as_str().map(String::from)).collect()
        }
        _ => return Vec::new(),
    };
    clean_string_list(&raw)
}

fn read_dir_meta_list_field(
    path: &Path,
    key: &str,
) -> Option<std::collections::BTreeMap<String, Vec<String>>> {
    let text = std::fs::read_to_string(path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&text).ok()?;
    let obj = val.as_object()?;
    let mut out = std::collections::BTreeMap::new();
    if let Some(dir_obj) = obj.get(".").or_else(|| obj.get("*")).and_then(|v| v.as_object()) {
        let vals = parse_string_list_field(dir_obj, key);
        if !vals.is_empty() {
            out.insert(".".to_string(), vals);
        }
    }
    if let Some(list) = obj.get("list").and_then(|v| v.as_array()) {
        for item in list {
            if let Some(fields) = item.as_object() {
                if let Some(name) = fields.get("name").and_then(|v| v.as_str()) {
                    let vals = parse_string_list_field(fields, key);
                    if !vals.is_empty() {
                        out.insert(name.to_string(), vals);
                    }
                }
            }
        }
    }
    Some(out)
}

fn read_dir_meta(path: &Path) -> Option<DirMeta> {
    let text = std::fs::read_to_string(path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&text).ok()?;
    let obj = val.as_object()?;
    let mut out = DirMeta::new();
    if let Some(dir_obj) = obj.get(".").or_else(|| obj.get("*")).and_then(|v| v.as_object()) {
        out.insert(".".to_string(), parse_dims_obj(dir_obj));
    }
    if let Some(list) = obj.get("list").and_then(|v| v.as_array()) {
        for item in list {
            if let Some(fields) = item.as_object() {
                if let Some(name) = fields.get("name").and_then(|v| v.as_str()) {
                    let dims = parse_dims_obj(fields);
                    if !dims.is_empty() {
                        out.insert(name.to_string(), dims);
                    }
                }
            }
        }
    }
    Some(out)
}

fn apply_dir_meta_facets(facets: &mut Vec<Vec<String>>, dims: &crate::props::Dims) {
    for (dim, _) in crate::props::DIMS {
        if let Some(vals) = dims.get(dim) {
            if !vals.is_empty() {
                facets.retain(|f| f.first().map(String::as_str) != Some(dim));
                for v in vals {
                    if let Some(fp) = crate::props::facet_path(dim, v) {
                        facets.push(fp);
                    }
                }
                continue;
            }
        }
        // Fallback to "其他" when a library uses `.meta.json` and a dimension has no value
        // (`tags` is optional and never falls back to "其他")
        if dim != "tags" && !facets.iter().any(|f| f.first().map(String::as_str) == Some(dim)) {
            facets.push(vec![dim.to_string(), "其他".to_string()]);
        }
    }
}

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
fn links_to_attach(content: &str) -> String {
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
fn legacy_links_to_attach(content: &str) -> String {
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
fn path_keys(rel: &str) -> Vec<(String, String)> {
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

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// One `<p>` per non-empty line.
fn plain_html(text: &str) -> String {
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
fn info_html(path: &Path, rel: &str, name: &str, ext: &str) -> String {
    plain_html(&info_lines(path, rel, name, ext).join("\n"))
}

fn info_lines(path: &Path, rel: &str, name: &str, ext: &str) -> Vec<String> {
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

fn human_size(n: u64) -> String {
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
fn civil_date(days: u64) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sl-folder-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn tells_text_files_apart_from_binary_ones() {
        assert!(is_text_file("a.md"));
        assert!(is_text_file("a.map.json"));
        assert!(is_text_file("a.txt"));
        assert!(!is_text_file("a.pdf"));
        assert!(!is_text_file("a.jpg"));
        assert!(!is_text_file("a.docx"));
    }

    #[test]
    fn conflicts() {
        let e = ["C:\\Data\\Notes"];
        assert!(conflict(&e, "c:/data/notes").unwrap().contains("已经导入"));
        assert!(conflict(&e, "C:\\Data\\Notes\\sub").unwrap().contains("上级"));
        assert!(conflict(&e, "C:\\Data").unwrap().contains("里面"));
        assert!(conflict(&e, "C:\\Data\\Notes2").is_none());
    }

    #[test]
    fn parses_suffixes() {
        assert_eq!(FolderFilter::parse_exts("TXT, .md；*.html md"), vec!["html", "md", "txt"]);
    }

    #[test]
    fn lists_filters_and_reads() {
        let d = tmp("read");
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        std::fs::create_dir_all(d.join(".git")).unwrap();
        std::fs::write(d.join("a/b/one.txt"), "如是我聞\n一時佛在").unwrap();
        std::fs::write(d.join("a/two.md"), "# 标题\n正文").unwrap();
        std::fs::write(d.join("a/skip.bin"), "x").unwrap();
        std::fs::write(d.join("a/song.mp3"), vec![0u8; 2048]).unwrap();
        let lib = FolderLibrary::open(&d, FolderFilter { exts: vec!["txt".into(), "md".into(), "mp3".into()], max_mb: 1 }).unwrap();
        let top: Vec<_> = lib.children("").unwrap().into_iter().map(|e| e.rel).collect();
        assert_eq!(top, vec!["a"]);
        let a: Vec<_> = lib.children("a").unwrap().into_iter().map(|e| (e.rel, e.is_dir)).collect();
        assert_eq!(a[0], ("a/b".to_string(), true));
        assert!(!a.iter().any(|(r, _)| r.ends_with("skip.bin")));
        let (entries, excluded) = lib.children_with_exclusions("a").unwrap();
        assert_eq!(entries.len(), a.len());
        assert_eq!(excluded.len(), 1);
        assert_eq!(excluded[0].path, "a/skip.bin");
        assert_eq!(excluded[0].reason, "文件类型未列入收录规则");
        let files = lib.files();
        assert_eq!(files.len(), 3);
        let docs: Vec<IndexDoc> = lib.docs(&files).map(|d| d.unwrap()).collect();
        let one = docs.iter().find(|d| d.path == "a/b/one.txt").unwrap();
        assert_eq!(one.title, "one");
        assert_eq!(one.book, "b");
        assert!(one.text.contains("一時佛在"));
        let song = docs.iter().find(|d| d.path == "a/song.mp3").unwrap();
        assert!(song.text.contains("song") && song.text.contains("2.0 KB"));
        // a Markdown file is shown rendered, not as its source
        let two = lib.article("a/two.md", Some(&RenderOptions { highlights: vec![], asset_prefix: String::new() })).unwrap();
        let html = two.html.unwrap_or_default();
        assert!(html.contains("head h1") && !html.contains("# 标题"), "{html}");
        assert!(lib.article("../x", None).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    fn writable(d: &Path) -> FolderLibrary {
        FolderLibrary::open(d, FolderFilter { exts: vec!["md".into()], max_mb: 0 })
            .unwrap()
            .with_writable(true)
    }

    #[test]
    fn derived_node_ids_are_stable_and_normalised() {
        let a = FolderLibrary::derived_node_id("甲/乙.md");
        assert_eq!(a, FolderLibrary::derived_node_id("甲/乙.md"));
        assert_ne!(a, FolderLibrary::derived_node_id("甲/丙.md"));
        assert_eq!(a.len(), 17);
        assert!(a.starts_with('n') && a[1..].bytes().all(|b| b.is_ascii_hexdigit()));
        // NFC and NFD spellings of the same name give the same ID (macOS writes NFD)
        let nfc = FolderLibrary::derived_node_id("caf\u{e9}.md");
        let nfd = FolderLibrary::derived_node_id("cafe\u{301}.md");
        assert_eq!(nfc, nfd);
        // backslashes are the same as slashes
        assert_eq!(FolderLibrary::derived_node_id("a\\b.md"), FolderLibrary::derived_node_id("a/b.md"));
    }

    #[test]
    fn assigns_ids_to_every_node_and_keeps_the_order() {
        let d = tmp("node-ids");
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        std::fs::write(d.join("r.md"), "根").unwrap();
        std::fs::write(d.join("a/x.md"), "一").unwrap();
        std::fs::write(d.join("a/y.md"), "二").unwrap();
        std::fs::write(d.join("a/b/z.md"), "三").unwrap();
        // y was put first by hand; assigning must not push x above it
        std::fs::write(d.join("a/.meta.json"), "{\"list\":[{\"name\":\"y.md\",\"title\":\"二之别名\"}]}").unwrap();
        let lib = writable(&d);
        let before: Vec<String> = lib.children("a").unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(before, vec!["b", "y.md", "x.md"]);

        let r = lib.assign_node_ids(false).unwrap();
        assert_eq!((r.nodes, r.present, r.assigned, r.random, r.replaced), (6, 0, 6, 0, 0));
        assert_eq!(r.dirs, 3);
        assert!(r.failed.is_empty());
        assert_eq!(r.written, 3);

        let after: Vec<String> = lib.children("a").unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(after, before, "the tree order must not change");
        // the hand-made title is still there
        let meta: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(d.join("a/.meta.json")).unwrap()).unwrap();
        assert_eq!(meta["list"][0]["title"], "二之别名");
        assert!(meta["list"][0]["id"].as_str().unwrap().starts_with('n'));

        // every node but the root has one, and they are all different
        let mut ids = Vec::new();
        for rel in ["a", "a/b", "r.md", "a/x.md", "a/y.md", "a/b/z.md"] {
            ids.push(lib.stored_node_id(rel).unwrap_or_else(|| panic!("no id for {rel}")));
        }
        assert!(lib.stored_node_id("").is_none(), "the root uses the library id");
        let unique: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len());
        assert_eq!(ids[2], FolderLibrary::derived_node_id("r.md"));

        // a second run finds everything and writes nothing
        let again = lib.assign_node_ids(false).unwrap();
        assert_eq!((again.nodes, again.present, again.assigned, again.written), (6, 6, 0, 0));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_new_file_at_the_old_path_of_a_moved_one_gets_a_random_id() {
        let d = tmp("node-id-move");
        std::fs::create_dir_all(d.join("docs")).unwrap();
        std::fs::write(d.join("docs/one.md"), "一").unwrap();
        let lib = writable(&d);
        lib.assign_node_ids(false).unwrap();
        let old = lib.stored_node_id("docs/one.md").unwrap();
        assert_eq!(old, FolderLibrary::derived_node_id("docs/one.md"));

        assert_eq!(lib.rename("docs/one.md", "two").unwrap(), "docs/two.md");
        assert_eq!(lib.stored_node_id("docs/two.md").as_deref(), Some(old.as_str()));

        std::fs::write(d.join("docs/one.md"), "另一个人又拿来一篇同名的").unwrap();
        let r = lib.assign_node_ids(false).unwrap();
        assert_eq!((r.assigned, r.random), (1, 1));
        let new = lib.stored_node_id("docs/one.md").unwrap();
        assert_ne!(new, old);
        assert_eq!(lib.stored_node_id("docs/two.md").as_deref(), Some(old.as_str()));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn ids_held_by_the_trash_stay_taken() {
        let d = tmp("node-id-trash");
        std::fs::write(d.join("a.md"), "一").unwrap();
        let lib = writable(&d);
        lib.assign_node_ids(false).unwrap();
        let old = lib.stored_node_id("a.md").unwrap();
        lib.delete("a.md").unwrap();
        assert_eq!(lib.stored_node_id("a.md"), None);
        std::fs::write(d.join("a.md"), "另一个").unwrap();
        let r = lib.assign_node_ids(false).unwrap();
        assert_eq!((r.assigned, r.random), (1, 1));
        assert_ne!(lib.stored_node_id("a.md").unwrap(), old);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn duplicate_stored_ids_are_replaced_in_tree_order() {
        let d = tmp("node-id-dup");
        std::fs::write(d.join("a.md"), "一").unwrap();
        std::fs::write(d.join("b.md"), "二").unwrap();
        std::fs::write(
            d.join(".meta.json"),
            "{\"list\":[{\"name\":\"a.md\",\"id\":\"n0000000000000001\"},{\"name\":\"b.md\",\"id\":\"n0000000000000001\"}]}",
        ).unwrap();
        let lib = writable(&d);
        let r = lib.assign_node_ids(false).unwrap();
        assert_eq!((r.present, r.assigned, r.replaced), (1, 1, 1));
        assert_eq!(lib.stored_node_id("a.md").as_deref(), Some("n0000000000000001"));
        assert_eq!(lib.stored_node_id("b.md").unwrap(), FolderLibrary::derived_node_id("b.md"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn only_the_folders_named_get_ids_in_a_targeted_pass() {
        let d = tmp("node-id-target");
        std::fs::create_dir_all(d.join("甲")).unwrap();
        std::fs::create_dir_all(d.join("乙")).unwrap();
        std::fs::write(d.join("甲/a.md"), "一").unwrap();
        std::fs::write(d.join("乙/b.md"), "二").unwrap();
        let lib = writable(&d);

        let r = lib.assign_node_ids_in(&["甲".into(), "甲/".into()], false).unwrap();
        assert_eq!((r.dirs, r.assigned, r.written), (1, 2, 1));
        assert_eq!(lib.stored_node_id("甲/a.md").unwrap(), FolderLibrary::derived_node_id("甲/a.md"));
        assert!(lib.stored_node_id("甲").is_some());
        // the other folder was not looked at
        assert!(lib.stored_node_id("乙/b.md").is_none());
        assert!(lib.stored_node_id("乙").is_none());
        assert!(!d.join("乙/.meta.json").exists());

        let r = lib.assign_node_ids_in(&["乙".into()], false).unwrap();
        assert_eq!((r.assigned, r.written), (2, 1));
        assert!(lib.stored_node_id("乙/b.md").is_some());
        // nothing left in either
        assert_eq!(lib.assign_node_ids_in(&["甲".into(), "乙".into()], false).unwrap().assigned, 0);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_dry_run_and_a_read_only_library_write_nothing() {
        let d = tmp("node-id-dry");
        std::fs::write(d.join("a.md"), "一").unwrap();
        let lib = writable(&d);
        let r = lib.assign_node_ids(true).unwrap();
        assert_eq!((r.assigned, r.written), (1, 0));
        assert!(!d.join(".meta.json").exists());
        let read_only = FolderLibrary::open(&d, FolderFilter { exts: vec!["md".into()], max_mb: 0 }).unwrap();
        assert!(read_only.assign_node_ids(false).is_err());
        assert_eq!(read_only.assign_node_ids(true).unwrap().assigned, 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn file_names_are_strict() {
        for ok in ["笔记 1", "a.b", "读书笔记（二）", "x-y_z"] {
            assert!(check_name(ok).is_ok(), "{}", ok);
        }
        for bad in ["", "  ", "a/b", "a\\b", "a:b", "a*b", "a?b", "a\"b", "a<b", "a>b", "a|b", " a", "a ", ".a", "a.", "con", "NUL.txt", "Com1", "lpt9", "tab\there"] {
            assert!(check_name(bad).is_err(), "{:?}", bad);
        }
        assert!(check_name("com0").is_ok() && check_name("comma").is_ok());
        assert!(check_name(&"长".repeat(101)).is_err());
        assert!(check_name(&"长".repeat(100)).is_ok());
        assert!(check_name("a|b").unwrap_err().contains("本地文件名限制"));
    }

    #[test]
    fn kinds_follow_the_suffix() {
        assert_eq!(EditKind::of("a.md"), Some(EditKind::Markdown));
        assert_eq!(EditKind::of("A.MAP.JSON"), Some(EditKind::MindMap));
        assert_eq!(EditKind::of("a.wbd.json"), Some(EditKind::Whiteboard));
        assert_eq!(EditKind::of("a.json"), None);
        assert_eq!(EditKind::of(".md"), None);
        assert_eq!(title_of("图.map.json"), "图");
        assert_eq!(title_of("x.y.txt"), "x.y");
    }

    #[test]
    fn read_only_by_default() {
        let d = tmp("ro");
        std::fs::write(d.join("a.md"), "x").unwrap();
        let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap();
        assert!(lib.write_edit("a.md", "y", None).is_err());
        assert!(lib.create("", None, EditKind::Markdown).is_err());
        assert!(lib.rename("a.md", "b").is_err());
        assert!(lib.delete("a.md").is_err());
        assert!(lib.create_dir("", "新").is_err());
        assert_eq!(std::fs::read_to_string(d.join("a.md")).unwrap(), "x");
        // going back to read-only keeps the notes in the tree (a map shows its texts)
        let rw = FolderLibrary::open(&d, FolderFilter { exts: vec!["txt".into()], max_mb: 50 }).unwrap().with_writable(true);
        rw.create("", Some("图"), EditKind::MindMap).unwrap();
        rw.create("", Some("记"), EditKind::Markdown).unwrap();
        let ro = FolderLibrary::open(&d, FolderFilter { exts: vec!["txt".into()], max_mb: 50 }).unwrap();
        let names: Vec<_> = ro.children("").unwrap().into_iter().map(|e| e.rel).collect();
        assert_eq!(names, vec!["a.md", "图.map.json", "记.md"]);
        assert!(ro.article("图.map.json", None).unwrap().text.text.contains("图"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn edits_creates_renames_and_deletes() {
        let d = tmp("rw");
        std::fs::create_dir_all(d.join("sub")).unwrap();
        // only the md / map / board files are listed besides the filter's suffixes
        let lib = FolderLibrary::open(&d, FolderFilter { exts: vec!["txt".into()], max_mb: 50 }).unwrap().with_writable(true);

        let a = lib.create("sub", None, EditKind::Markdown).unwrap();
        assert_eq!(a, "sub/笔记 1.md");
        assert_eq!(lib.create("sub", None, EditKind::Markdown).unwrap(), "sub/笔记 2.md");
        let m = lib.create("", None, EditKind::MindMap).unwrap();
        let w = lib.create("", Some("白板甲"), EditKind::Whiteboard).unwrap();
        assert_eq!((m.as_str(), w.as_str()), ("脑图 1.map.json", "白板甲.wbd.json"));
        assert!(lib.create("", Some("白板甲"), EditKind::Whiteboard).is_err());
        assert!(lib.create("nope", None, EditKind::Markdown).is_err());
        let top: Vec<_> = lib.children("").unwrap().into_iter().map(|e| e.rel).collect();
        assert_eq!(top, vec!["sub", "白板甲.wbd.json", "脑图 1.map.json"]);
        // folders to organize the files
        assert_eq!(lib.create_dir("", "资料").unwrap(), "资料");
        assert_eq!(lib.create_dir("资料", "二级").unwrap(), "资料/二级");
        assert!(lib.create_dir("", "资料").is_err());
        assert!(lib.create_dir("", " ").is_err());
        // several levels at once, the existing ones are reused
        assert_eq!(lib.create_dir("资料", "三/四\\五").unwrap(), "资料/三/四/五");
        assert_eq!(lib.create_dir("", "资料/三/六").unwrap(), "资料/三/六");
        assert!(lib.create_dir("", "资料/三").is_err()); // nothing new
        assert!(lib.create_dir("", "资料//七").is_err());
        assert!(lib.create_dir("", "资料//b").is_err());
        assert!(lib.create_dir("无", "x").is_err());
        assert_eq!(lib.create("资料/二级", None, EditKind::Markdown).unwrap(), "资料/二级/笔记 1.md");
        let t: Vec<_> = lib.children("").unwrap().into_iter().map(|e| e.rel).collect();
        assert_eq!(t[0], "sub");
        assert_eq!(t[1], "资料");
        // the map starts with its root, and its text is found by the index
        let (text, _) = lib.read_edit(&m).unwrap();
        assert!(text.contains("\"nodeData\""));
        assert!(lib.article(&m, None).unwrap().text.text.contains("脑图 1"));

        // save; a change made outside is noticed
        let (_, stamp) = lib.read_edit(&a).unwrap();
        let stamp = lib.write_edit(&a, "# 题\n正文", Some(&stamp)).unwrap();
        assert_eq!(std::fs::read_to_string(d.join("sub/笔记 1.md")).unwrap(), "# 题\n正文");
        assert!(!d.join("sub/.笔记 1.md.sl-tmp").exists());
        std::fs::write(d.join("sub/笔记 1.md"), "别处改的 内容更长").unwrap();
        let e = lib.write_edit(&a, "我的", Some(&stamp)).unwrap_err();
        assert!(e.contains("被修改"));
        assert_eq!(std::fs::read_to_string(d.join("sub/笔记 1.md")).unwrap(), "别处改的 内容更长");
        assert!(lib.write_edit(&a, "强制", None).is_ok());

        // other kinds of file and paths outside the root are refused
        std::fs::write(d.join("x.txt"), "t").unwrap();
        assert!(lib.write_edit("x.txt", "y", None).is_err());
        assert!(lib.write_edit("../x.md", "y", None).is_err());
        assert!(lib.delete("../x.md").is_err());

        // rename keeps the suffix and refuses a taken name
        assert_eq!(lib.rename(&a, "读书笔记").unwrap(), "sub/读书笔记.md");
        assert!(lib.rename("sub/读书笔记.md", "笔记 2").is_err());
        assert!(lib.rename("sub/读书笔记.md", "   ").is_err());
        assert_eq!(lib.rename("sub/读书笔记.md", "读书笔记").unwrap(), "sub/读书笔记.md");
        assert!(lib.rename("sub/读书笔记.md", "读书笔记".to_uppercase().as_str()).is_ok());

        // delete moves to the trash inside .smart-library, which the tree does not show
        lib.delete(&m).unwrap();
        assert!(!d.join(&m).exists());
        let trashed: Vec<_> = std::fs::read_dir(d.join(SIDECAR_DIR).join("trash")).unwrap().flatten().collect();
        assert_eq!(trashed.len(), 1);
        assert!(lib.children("").unwrap().iter().all(|e| !e.rel.starts_with('.')));
        assert!(lib.files().iter().all(|f| !f.rel.contains(SIDECAR_DIR)));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn renames_and_moves_folders_and_files() {
        let d = tmp("mv");
        let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap().with_writable(true);
        lib.create_dir("", "甲").unwrap();
        lib.create_dir("", "乙").unwrap();
        lib.create_dir("甲", "内").unwrap();
        lib.create("甲/内", Some("文"), EditKind::Markdown).unwrap();
        // rename a folder: what is inside follows
        assert_eq!(lib.rename("甲", "丙").unwrap(), "丙");
        assert!(lib.rename("丙", "乙").is_err());
        assert!(lib.rename("丙", "   ").is_err());
        assert!(d.join("丙/内/文.md").is_file());
        assert_eq!(lib.rename("丙", "丙").unwrap(), "丙");
        // move a file and a folder
        assert_eq!(lib.move_to("丙/内/文.md", "乙").unwrap(), "乙/文.md");
        assert_eq!(lib.move_to("丙/内", "乙").unwrap(), "乙/内");
        assert!(lib.move_to("乙", "乙/内").is_err()); // into itself
        assert!(lib.move_to("乙", "乙").is_err());
        assert!(lib.move_to("乙/文.md", "不存在").is_err());
        assert!(lib.move_to("乙/文.md", ".smart-library").is_err());
        assert_eq!(lib.move_to("乙/文.md", "乙").unwrap(), "乙/文.md"); // already there
        lib.create("丙", Some("文"), EditKind::Markdown).unwrap();
        assert!(lib.move_to("丙/文.md", "乙").is_err()); // name taken
        std::fs::write(d.join("x.txt"), "t").unwrap();
        assert!(lib.move_to("x.txt", "乙").is_err()); // not a file of the program
        assert_eq!(lib.dirs(), vec!["丙", "乙", "乙/内"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    const PIC: &str = "5c990784e96425a5f842aef07429950c.png";

    #[test]
    fn pictures_are_relative_links_into_the_store() {
        let editor = format!("前 ![](attach:{}) 后 ![x](http://a/b.png)", PIC);
        let file = attach_to_links(&editor, "笔记 1.md");
        assert_eq!(file, format!("前 ![](.smart-library/attachments/5c/99/{}) 后 ![x](http://a/b.png)", PIC));
        assert_eq!(to_editor(&file), editor);
        let deep = attach_to_links(&editor, "a/b/笔记.md");
        assert!(deep.contains(&format!("](../../.smart-library/attachments/5c/99/{})", PIC)));
        assert_eq!(to_editor(&deep), editor);
        // a title after the address stays
        assert_eq!(to_editor(&format!("![1.00](.smart-library/attachments/5c/99/{} \"aa\")", PIC)), format!("![1.00](attach:{} \"aa\")", PIC));
        // what earlier versions wrote is read too
        assert_eq!(to_editor(&format!("![](../.smart-library/attachments/{})", PIC)), format!("![](attach:{})", PIC));
        assert_eq!(to_editor(&format!("![](笔记%201.md.assets/{})", PIC)), format!("![](attach:{})", PIC));
        // not ours: left alone
        let other = "![](pics/x.assets/zz.png) [a](b.assets/c) ![](.smart-library/attachments/5c/99/not-a-name.png)";
        assert_eq!(to_editor(other), other);
    }

    #[test]
    fn pictures_are_kept_once_and_cleaned_up_with_care() {
        let d = tmp("pic");
        let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap().with_writable(true);
        let a = lib.create("", Some("甲 乙"), EditKind::Markdown).unwrap();
        let b = lib.create("", Some("丙"), EditKind::Markdown).unwrap();
        let png = [137u8, 80, 78, 71, 1, 2, 3];
        let n = lib.store_picture(&a, &png, "image/png").unwrap();
        // the same picture in another note is a file of its own (the fingerprint is the same, the end differs)
        let n_b = lib.store_picture(&b, &png, "image/png").unwrap();
        assert!(n_b != n && n_b[..32] == n[..32] && n.len() == 44);
        // ... but one file on disk: a change through one name shows through the other (a hard link)
        std::fs::write(lib.find_picture(&n).unwrap(), b"shared").unwrap();
        assert_eq!(std::fs::read(lib.find_picture(&n_b).unwrap()).unwrap(), b"shared");
        std::fs::write(lib.find_picture(&n).unwrap(), png).unwrap();
        let file = d.join(format!(".smart-library/attachments/{}/{}/{}", &n[..2], &n[2..4], n));
        assert!(file.is_file());
        assert_eq!(lib.find_picture(&n).unwrap(), file);
        assert!(lib.find_picture("../x.png").is_none());
        assert_eq!(lib.children("").unwrap().len(), 2); // no folders of pictures in the tree

        // saving writes the relative link; leaving the picture out sends it to the trash, and an undo brings it back
        let with_picture = format!("![](attach:{})", n);
        let stamp = lib.save_edit(&a, &with_picture, None).unwrap();
        let text = lib.read_edit(&a).unwrap().0;
        assert_eq!(text, format!("![](.smart-library/attachments/{}/{}/{})", &n[..2], &n[2..4], n));
        std::fs::write(d.join(&a), format!("{text}\n外部修改")).unwrap();
        assert!(lib.save_edit(&a, "无图", Some(&stamp)).is_err());
        assert!(file.is_file(), "a rejected save cannot remove the on-disk note's attachment");
        lib.save_edit(&a, "无图", None).unwrap();
        assert!(!file.exists());
        assert!(lib.find_picture(&n).unwrap().to_string_lossy().contains("trash")); // still shown from the trash
        lib.save_edit(&a, &with_picture, None).unwrap(); // the undo: put back
        assert_eq!(lib.read_edit(&a).unwrap().0, text);
        assert!(file.is_file());

        // moving the note changes its depth: the links are written again
        lib.create_dir("", "目录").unwrap();
        let a2 = lib.move_to(&a, "目录").unwrap();
        let (t, _) = lib.read_edit(&a2).unwrap();
        assert!(t.contains(&format!("](../.smart-library/attachments/{}/{}/{})", &n[..2], &n[2..4], n)), "{t}");
        // so does moving a folder with notes in it
        lib.create_dir("", "外").unwrap();
        let moved = lib.move_to("目录", "外").unwrap();
        let (t, _) = lib.read_edit(&format!("{}/{}", moved, "甲 乙.md")).unwrap();
        assert!(t.contains(&format!("](../../.smart-library/attachments/{}/{}/{})", &n[..2], &n[2..4], n)), "{t}");
        // a rename keeps them
        let a3 = lib.rename(&format!("{}/甲 乙.md", moved), "新").unwrap();
        assert!(lib.read_edit(&a3).unwrap().0.contains("../../.smart-library/attachments/"));

        // deleting a note takes the pictures of it; those of another note stay
        let file_b = lib.find_picture(&n_b).unwrap();
        lib.delete(&b).unwrap();
        assert!(file.is_file());
        let _ = file_b;
        lib.delete(&a3).unwrap();
        assert!(!file.exists());
        // deleting a folder takes the pictures only it used
        let c = lib.create("外", Some("文"), EditKind::Markdown).unwrap();
        let n2 = lib.store_picture(&c, &[9, 9, 9], "image/png").unwrap();
        lib.save_edit(&c, &format!("![](attach:{})", n2), None).unwrap();
        lib.delete_dir("外").unwrap();
        assert!(!lib.picture_path(&n2).unwrap().exists()); // it is in the trash now
        assert!(lib.delete_dir("").is_err());
        assert!(lib.delete_dir(".smart-library").is_err());

        // a picture that was taken to the trash is still found (and saved into the store again with the note)
        let g = lib.create("", Some("回"), EditKind::Markdown).unwrap();
        let n3 = lib.store_picture(&g, &[7, 7, 7], "image/png").unwrap();
        lib.save_edit(&g, &format!("![](attach:{})", n3), None).unwrap();
        lib.delete(&g).unwrap();
        assert!(!lib.picture_path(&n3).unwrap().exists());
        let from_trash = lib.find_picture(&n3).unwrap();
        assert!(from_trash.to_string_lossy().contains("trash"));
        let g2 = lib.create("", Some("回2"), EditKind::Markdown).unwrap();
        lib.save_edit(&g2, &format!("![](attach:{})", n3), None).unwrap();
        assert!(lib.picture_path(&n3).unwrap().is_file());

        // earlier layouts: a picture beside its note, or flat in the attachments folder, is moved into the store on save
        let e = lib.create("", Some("旧"), EditKind::Markdown).unwrap();
        std::fs::create_dir_all(d.join("旧.md.assets")).unwrap();
        std::fs::write(d.join(format!("旧.md.assets/{}", PIC)), [1, 2]).unwrap();
        assert!(lib.find_picture(PIC).is_some());
        lib.save_edit(&e, &format!("![](attach:{})", PIC), None).unwrap();
        let t = lib.read_edit(&e).unwrap().0;
        assert!(t.contains("attachments/5c/99/"));
        assert!(d.join(format!(".smart-library/attachments/5c/99/{}", PIC)).is_file());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn trash_remembers_the_place_and_restores_with_pictures() {
        let d = tmp("restore");
        let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap().with_writable(true);
        lib.create_dir("", "资料/子").unwrap();
        let a = lib.create("资料/子", Some("笔记"), EditKind::Markdown).unwrap();
        let pic = lib.store_picture(&a, &[7, 8, 9], "image/png").unwrap();
        lib.save_edit(&a, &format!("# 题\n\n![](attach:{})", pic), None).unwrap();
        let saved = lib.read_edit(&a).unwrap().0;

        // a deleted note remembers its folder, and its picture goes along
        lib.delete(&a).unwrap();
        assert!(!d.join(&a).exists());
        assert!(!lib.picture_path(&pic).unwrap().exists());
        let list = lib.trash().unwrap();
        assert_eq!(list.len(), 1, "pictures are not listed on their own");
        assert_eq!((list[0].rel.as_str(), list[0].kind.as_str()), ("资料/子/笔记.md", "file"));
        assert!(list[0].time > 0);

        let r = lib.restore(&list[0].entry).unwrap();
        assert_eq!((r.rel.as_str(), r.pictures), ("资料/子/笔记.md", 1));
        assert_eq!(std::fs::read_to_string(d.join(&a)).unwrap(), saved);
        assert!(lib.picture_path(&pic).unwrap().is_file());
        assert!(lib.trash().unwrap().is_empty());

        // a folder comes back with everything in it, and brings its note's picture;
        // a folder that is there again is reused (no `资料 2`), only a file name
        // that already exists gets a number
        let mind = lib.create("资料/子", Some("脑图"), EditKind::MindMap).unwrap();
        lib.delete_dir("资料").unwrap();
        std::fs::create_dir_all(d.join("资料/子")).unwrap();
        std::fs::write(d.join("资料/子/笔记.md"), "后来写的").unwrap();
        let list = lib.trash().unwrap();
        assert_eq!((list.len(), list[0].kind.as_str()), (1, "dir"));
        let r = lib.restore(&list[0].entry).unwrap();
        assert_eq!((r.rel.as_str(), r.pictures), ("资料", 1));
        assert_eq!(std::fs::read_to_string(d.join("资料/子/笔记.md")).unwrap(), "后来写的");
        assert_eq!(std::fs::read_to_string(d.join("资料/子/笔记 2.md")).unwrap(), saved);
        assert!(d.join(&mind).is_file());
        assert!(lib.picture_path(&pic).unwrap().is_file());

        // the same name made again: the restored one gets a free name
        let c = lib.create("", Some("冲突"), EditKind::Markdown).unwrap();
        lib.write_edit(&c, "第一次", None).unwrap();
        lib.delete(&c).unwrap();
        assert_eq!(lib.create("", Some("冲突"), EditKind::Markdown).unwrap(), c);
        let item = lib.trash().unwrap().into_iter().find(|t| t.rel == c).unwrap();
        let r = lib.restore(&item.entry).unwrap();
        assert_ne!(r.rel, c);
        assert_eq!(std::fs::read_to_string(d.join(&c)).unwrap(), "");
        assert_eq!(std::fs::read_to_string(d.join(&r.rel)).unwrap(), "第一次");

        // an entry of an earlier version (no index) comes back at the top
        let trash = d.join(SIDECAR_DIR).join("trash");
        std::fs::write(trash.join("1700000000-旧.md"), "旧的").unwrap();
        let item = lib.trash().unwrap().into_iter().find(|t| t.rel == "旧.md").unwrap();
        assert_eq!(item.time, 1700000000);
        let r = lib.restore(&item.entry).unwrap();
        assert_eq!(r.rel, "旧.md");
        assert_eq!(std::fs::read_to_string(d.join("旧.md")).unwrap(), "旧的");

        // a read-only link cannot restore (and empty the trash index with a clean)
        let ro = FolderLibrary::open(&d, FolderFilter::default()).unwrap();
        assert!(ro.restore("x").is_err());
        lib.delete(&c).unwrap();
        lib.empty_trash().unwrap();
        assert!(!d.join(SIDECAR_DIR).join("trash").exists());
        assert!(!d.join(SIDECAR_DIR).join(TRASH_FILE).exists());
        assert!(lib.trash().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn trash_and_picture_cleanup_are_independent() {
        let d = tmp("clean");
        let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap().with_writable(true);
        let a = lib.create("", Some("文"), EditKind::Markdown).unwrap();
        let used = lib.store_picture(&a, &[1, 1, 1], "image/png").unwrap();
        lib.save_edit(&a, &format!("![](attach:{})", used), None).unwrap();
        let unused = lib.store_picture(&a, &[2, 2, 2], "image/png").unwrap();
        let b = lib.create("", Some("废"), EditKind::Markdown).unwrap();
        lib.delete(&b).unwrap();
        // a picture saved a moment ago is spared
        assert_eq!(lib.clean_pictures().unwrap(), (0, 0));
        assert_eq!(lib.trash().unwrap().len(), 1);
        // an old one that nothing refers to goes; the one in use stays
        let path = lib.find_picture(&unused).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(old).unwrap();
        assert_eq!(lib.empty_trash().unwrap().0, 1);
        assert!(!d.join(".smart-library/trash").exists());
        assert!(lib.find_picture(&unused).is_some());
        assert_eq!(lib.clean_pictures().unwrap(), (1, 3));
        assert!(lib.find_picture(&unused).is_none() && lib.find_picture(&used).is_some());
        // read-only: refused
        let ro = FolderLibrary::open(&d, FolderFilter::default()).unwrap();
        assert!(ro.clean_pictures().is_err());
        assert!(ro.empty_trash().is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn size_limit() {
        let d = tmp("size");
        std::fs::write(d.join("big.txt"), vec![b'a'; 2 * 1024 * 1024]).unwrap();
        let lib = FolderLibrary::open(&d, FolderFilter { exts: vec!["txt".into()], max_mb: 1 }).unwrap();
        assert!(lib.files().is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn dir_meta_json_inheritance_and_fallback() {
        let d = tmp("dirmeta");
        std::fs::create_dir_all(d.join("译作/教言合集")).unwrap();
        std::fs::write(d.join("译作/.meta.json"), r#"{"*": {"canon": "智悲文集", "period": "现代"}}"#).unwrap();
        std::fs::write(
            d.join("译作/教言合集/.meta.json"),
            r#"{
              "*": {"person": ["索达吉堪布"]},
              "list": [
                {"name": "01 第一篇.md", "person": ["华智仁波切", "索达吉堪布"], "date": "1999-02-20"},
                {"name": "02 第二篇.md"}
              ]
            }"#,
        )
        .unwrap();
        std::fs::write(d.join("译作/教言合集/01 第一篇.md"), "# 第一篇\n\n正文").unwrap();
        std::fs::write(d.join("译作/教言合集/02 第二篇.md"), "# 第二篇\n\n正文").unwrap();

        let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap();
        let files = lib.files();
        // `.meta.json` must not appear as a document in the tree
        assert_eq!(files.len(), 2);
        let fp1 = lib.fingerprint(&files);
        let docs: Vec<IndexDoc> = lib.docs(&files).map(|r| r.unwrap()).collect();

        let d1 = docs.iter().find(|x| x.path.ends_with("01 第一篇.md")).unwrap();
        assert!(d1.facets.contains(&vec!["canon".into(), "智悲文集".into()]));
        assert!(d1.facets.contains(&vec!["period".into(), "现代".into()]));
        assert!(d1.facets.contains(&vec!["person".into(), "华智仁波切".into()]));
        assert!(d1.facets.contains(&vec!["person".into(), "索达吉堪布".into()]));

        let d2 = docs.iter().find(|x| x.path.ends_with("02 第二篇.md")).unwrap();
        assert!(d2.facets.contains(&vec!["person".into(), "索达吉堪布".into()]));
        assert!(!d2.facets.contains(&vec!["person".into(), "华智仁波切".into()]));

        // Editing `.meta.json` changes the fingerprint
        std::fs::write(
            d.join("译作/.meta.json"),
            r#"{"*": {"canon": "智悲文集", "period": "现代", "bulei": "译作/教言"}}"#,
        )
        .unwrap();
        let fp2 = lib.fingerprint(&files);
        assert_ne!(fp1, fp2);

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn moving_a_note_copies_old_pictures_into_the_sharded_store() {
        let d = tmp("relink-pictures");
        let name = "5c9907840123456789abcdef01234567.png";
        std::fs::create_dir_all(d.join("旧.md.assets")).unwrap();
        std::fs::write(d.join(format!("旧.md.assets/{}", name)), [1, 2, 3]).unwrap();
        std::fs::write(d.join("旧.md"), format!("![](旧.md.assets/{})", name)).unwrap();
        let lib = FolderLibrary::open(&d, FolderFilter::default())
            .unwrap()
            .with_writable(true);

        lib.create_dir("", "目录").unwrap();
        let rel = lib.move_to("旧.md", "目录").unwrap();
        let (text, _) = lib.read_edit(&rel).unwrap();
        let sharded = format!(".smart-library/attachments/{}/{}/{}", &name[..2], &name[2..4], name);
        assert!(text.contains(&sharded), "{text}");
        assert!(d.join(&sharded).is_file(), "the picture is copied into the sharded store");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn clearing_a_folder_entry_removes_an_empty_meta_file() {
        let d = tmp("empty-meta");
        std::fs::create_dir_all(d.join("专题")).unwrap();
        std::fs::write(d.join("专题/a.md"), "正文").unwrap();
        let lib = FolderLibrary::open(&d, FolderFilter::default())
            .unwrap()
            .with_writable(true);

        let dims: crate::props::Dims =
            [("person".to_string(), vec!["甲".to_string()])].into_iter().collect();
        lib.set_dir_meta_dims("专题", &dims).unwrap();
        assert!(d.join("专题/.meta.json").is_file());
        lib.set_dir_meta_dims("专题", &crate::props::Dims::new()).unwrap();
        assert!(
            !d.join("专题/.meta.json").exists(),
            "an empty .meta.json must be removed, not left as {{}}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn dir_meta_order_and_natural_sort() {
        let d = tmp("order");
        std::fs::write(d.join("第10课.md"), "10").unwrap();
        std::fs::write(d.join("第2课.md"), "2").unwrap();
        std::fs::write(d.join("第1课.md"), "1").unwrap();
        std::fs::write(d.join("序.md"), "0").unwrap();

        let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap().with_writable(true);
        // Without `_order`: natural order puts 第1课 < 第2课 < 第10课
        let names: Vec<String> = lib.children("").unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, vec!["序.md", "第1课.md", "第2课.md", "第10课.md"]);

        // With `_order` specifying partial order: listed items come first in exact order, rest in natural order
        lib.set_dir_order("", &["第2课.md".into(), "序.md".into()]).unwrap();
        let names2: Vec<String> = lib.children("").unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names2, vec!["第2课.md", "序.md", "第1课.md", "第10课.md"]);

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn dir_meta_set_dims_updates_existing_meta_json() {
        let d = tmp("set-dims");
        std::fs::create_dir_all(d.join("专题")).unwrap();
        std::fs::write(d.join("专题/a.md"), "正文 A").unwrap();
        std::fs::write(d.join("专题/b.md"), "正文 B").unwrap();
        std::fs::write(
            d.join("专题/.meta.json"),
            r#"{
  "*": { "canon": "公共文集", "period": "现代" },
  "list": [
    { "name": "b.md", "person": "旧作者", "custom": "keep-me" },
    { "name": "a.md" }
  ]
}
"#,
        )
        .unwrap();

        let lib = FolderLibrary::open(&d, FolderFilter::default())
            .unwrap()
            .with_writable(true);

        // Own vs inherited separation for file and directory
        let own_b = lib.dir_meta_own_dims("专题/b.md");
        assert_eq!(own_b.get("person"), Some(&vec!["旧作者".to_string()]));
        assert!(!own_b.contains_key("canon"));
        let inh_b = lib.dir_meta_inherited_dims("专题/b.md").unwrap();
        assert_eq!(inh_b.get("canon"), Some(&vec!["公共文集".to_string()]));
        assert!(!inh_b.contains_key("person"));

        // Update b.md's dims: preserves "*", list order, and custom fields
        let mut next_b = crate::props::Dims::new();
        next_b.insert("person".into(), vec!["新作者1".into(), "新作者2".into()]);
        next_b.insert("kind".into(), vec!["论/经释".into()]);
        lib.set_dir_meta_dims("专题/b.md", &next_b).unwrap();

        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(d.join("专题/.meta.json")).unwrap())
                .unwrap();
        assert_eq!(raw["*"]["canon"], "公共文集");
        assert_eq!(raw["list"][0]["name"], "b.md");
        assert_eq!(raw["list"][0]["custom"], "keep-me");
        assert_eq!(raw["list"][0]["person"], serde_json::json!(["新作者1", "新作者2"]));
        assert_eq!(raw["list"][0]["kind"], "论/经释");
        assert_eq!(raw["list"][1]["name"], "a.md");

        // Update directory's "." dims (also migrates legacy "*" -> ".")
        let mut next_dir = crate::props::Dims::new();
        next_dir.insert("canon".into(), vec!["新文集".into()]);
        lib.set_dir_meta_dims("专题", &next_dir).unwrap();
        let raw2: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(d.join("专题/.meta.json")).unwrap())
                .unwrap();
        assert_eq!(raw2["."]["canon"], "新文集");
        assert!(raw2["."].get("period").is_none());
        assert!(raw2.get("*").is_none());

        // Clear b.md's dims: removes dim keys while keeping list entry & custom field
        lib.set_dir_meta_dims("专题/b.md", &crate::props::Dims::new()).unwrap();
        let raw3: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(d.join("专题/.meta.json")).unwrap())
                .unwrap();
        assert_eq!(raw3["list"][0]["name"], "b.md");
        assert_eq!(raw3["list"][0]["custom"], "keep-me");
        assert!(raw3["list"][0].get("person").is_none());

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn dir_meta_aliases_and_tags_round_trip() {
        let d = tmp("aliases-tags");
        std::fs::create_dir_all(d.join("专题")).unwrap();
        std::fs::create_dir_all(d.join("无标签")).unwrap();
        std::fs::write(d.join("专题/a.md"), "正文 A").unwrap();
        std::fs::write(d.join("专题/b.md"), "正文 B").unwrap();
        std::fs::write(d.join("无标签/c.md"), "正文 C").unwrap();
        std::fs::write(
            d.join("专题/.meta.json"),
            r#"{
  ".": { "canon": "文集", "aliases": "专题简称", "tags": ["公共", "专题"] },
  "list": [
    { "name": "a.md", "aliases": ["甲别名"], "tags": "单标签" },
    { "name": "b.md", "person": "作者" }
  ]
}
"#,
        )
        .unwrap();
        std::fs::write(d.join("无标签/.meta.json"), r#"{"." : {"period": "现代"}}"#).unwrap();

        let lib = FolderLibrary::open(&d, FolderFilter::default())
            .unwrap()
            .with_writable(true);

        // Aliases are per-node (not inherited)
        assert_eq!(lib.dir_meta_own_aliases("专题"), vec!["专题简称"]);
        assert_eq!(lib.dir_meta_own_aliases("专题/a.md"), vec!["甲别名"]);
        assert!(lib.dir_meta_own_aliases("专题/b.md").is_empty());

        // Tags are inherited dims; a.md overrides, b.md inherits from 专题
        assert_eq!(
            lib.dir_meta_own_dims("专题").get("tags"),
            Some(&vec!["公共".to_string(), "专题".to_string()])
        );
        assert_eq!(
            lib.dir_meta_own_dims("专题/a.md").get("tags"),
            Some(&vec!["单标签".to_string()])
        );
        assert!(!lib.dir_meta_own_dims("专题/b.md").contains_key("tags"));
        assert_eq!(
            lib.dir_meta_inherited_dims("专题/b.md").unwrap().get("tags"),
            Some(&vec!["公共".to_string(), "专题".to_string()])
        );

        // Facets include `/tags/...` with inheritance, and never fall back to "其他"
        let files = lib.files();
        let docs: std::collections::HashMap<String, Vec<Vec<String>>> = lib
            .docs(&files)
            .filter_map(|r| r.ok())
            .map(|doc| (doc.path, doc.facets))
            .collect();
        assert!(docs["专题/a.md"].contains(&vec!["tags".into(), "单标签".into()]));
        assert!(!docs["专题/a.md"].contains(&vec!["tags".into(), "公共".into()]));
        assert!(docs["专题/b.md"].contains(&vec!["tags".into(), "公共".into()]));
        assert!(docs["专题/b.md"].contains(&vec!["tags".into(), "专题".into()]));
        assert!(!docs["无标签/c.md"].iter().any(|f| f.first().map(String::as_str) == Some("tags")));

        // Write aliases on b.md, preserving existing person dim
        lib.set_dir_meta_aliases("专题/b.md", &[" 乙别名 ".into(), "乙别名".into(), "又名".into()]).unwrap();
        assert_eq!(lib.dir_meta_own_aliases("专题/b.md"), vec!["乙别名", "又名"]);
        assert_eq!(lib.dir_meta_own_dims("专题/b.md").get("person"), Some(&vec!["作者".to_string()]));

        // Walk all aliases
        let all_aliases = lib.all_dir_meta_aliases();
        assert_eq!(all_aliases.get("专题"), Some(&vec!["专题简称".to_string()]));
        assert_eq!(all_aliases.get("专题/a.md"), Some(&vec!["甲别名".to_string()]));
        assert_eq!(all_aliases.get("专题/b.md"), Some(&vec!["乙别名".to_string(), "又名".to_string()]));

        // Clear aliases on b.md removes only aliases key, preserving person
        lib.set_dir_meta_aliases("专题/b.md", &[]).unwrap();
        assert!(lib.dir_meta_own_aliases("专题/b.md").is_empty());
        assert_eq!(lib.dir_meta_own_dims("专题/b.md").get("person"), Some(&vec!["作者".to_string()]));

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn arbitrary_titles_and_meta_json_follow_move_rename_delete() {
        let d = tmp("arb-title-move");
        let lib = FolderLibrary::open(&d, FolderFilter::default())
            .unwrap()
            .with_writable(true);

        // 1. Create folder with restricted chars (`?`, `:`) and nested child
        let sub = lib.create_dir("", "问答:什么是空性?/子专题").unwrap();
        let parent_dir = sub.split('/').next().unwrap().to_string();
        assert!(check_name(&parent_dir).is_ok());
        assert_eq!(lib.display_title(&parent_dir), "问答:什么是空性?");
        // Creating another child under the same display title reuses the existing parent dir
        let sub2 = lib.create_dir("", "问答:什么是空性?/目标夹").unwrap();
        assert!(sub2.starts_with(&format!("{}/", parent_dir)));

        // 2. Create file with restricted chars (`?`, `"`, `:`)
        let file_rel = lib.create(&sub, Some("Q1: 为什么会有\"?\""), EditKind::Markdown).unwrap();
        let file_name = file_rel.rsplit('/').next().unwrap().to_string();
        assert!(check_name(stem_of(&file_name)).is_ok());
        assert_eq!(lib.display_title(&file_rel), "Q1: 为什么会有\"?\"");
        let entries = lib.children(&sub).unwrap();
        assert_eq!(entries[0].title, "Q1: 为什么会有\"?\"");

        // Attach dims & aliases to the file
        let mut dims = crate::props::Dims::new();
        dims.insert("tags".into(), vec!["问答".into()]);
        lib.set_dir_meta_dims(&file_rel, &dims).unwrap();
        lib.set_dir_meta_aliases(&file_rel, &["空性问答".into()]).unwrap();

        // 3. Move file from `sub` to `sub2`: `.meta.json` entry moves from `sub` to `sub2`
        // (`sub/.meta.json` keeps `sub`'s own folder node ID, while its `list` entry is removed).
        let moved_rel = lib.move_to(&file_rel, &sub2).unwrap();
        assert!(lib.stored_node_id(&sub).is_some());
        assert!(lib.stored_node_id(&moved_rel).is_some());
        assert_eq!(lib.display_title(&moved_rel), "Q1: 为什么会有\"?\"");
        assert_eq!(lib.dir_meta_own_dims(&moved_rel).get("tags"), Some(&vec!["问答".to_string()]));
        assert_eq!(lib.dir_meta_own_aliases(&moved_rel), vec!["空性问答"]);

        // 4. Rename file: `/` is rejected; other restricted characters (e.g. `*`, `:`, `?`) keep path and update `title`
        assert!(lib.rename(&moved_rel, "A/B: 最终版?").is_err());
        let same_rel = lib.rename(&moved_rel, "A*B: 最终版?").unwrap();
        assert_eq!(same_rel, moved_rel);
        assert_eq!(lib.display_title(&same_rel), "A*B: 最终版?");

        // 5. Rename file to a valid disk name: renames on disk, preserves tags/aliases, clears `title`
        let clean_rel = lib.rename(&same_rel, "干净名称").unwrap();
        assert!(clean_rel.ends_with("/干净名称.md"));
        assert_eq!(lib.display_title(&clean_rel), "干净名称");
        assert_eq!(lib.dir_meta_own_dims(&clean_rel).get("tags"), Some(&vec!["问答".to_string()]));
        assert_eq!(lib.dir_meta_own_aliases(&clean_rel), vec!["空性问答"]);
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(d.join(&sub2).join(DIR_META_FILE)).unwrap()).unwrap();
        assert!(raw["list"][0].get("title").is_none());

        // 6. Delete file: removes its entry from `sub2/.meta.json` (`list` is cleared, `sub2`'s own ID stays)
        lib.delete(&clean_rel).unwrap();
        let after_del: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(d.join(&sub2).join(DIR_META_FILE)).unwrap()).unwrap();
        assert!(after_del.get("list").is_none());
        assert!(lib.stored_node_id(&sub2).is_some());

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn trash_restore_preserves_meta_title_aliases_dims_and_order() {
        let d = tmp("trash-meta-restore");
        std::fs::write(d.join("a.md"), "hello a\n").unwrap();
        std::fs::write(d.join("b.md"), "hello b\n").unwrap();
        std::fs::write(d.join("c.md"), "hello c\n").unwrap();
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("sub").join("inner.md"), "inside\n").unwrap();

        let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap().with_writable(true);
        // Set explicit order: b.md, a.md, sub, c.md
        std::fs::write(
            d.join(DIR_META_FILE),
            serde_json::to_string_pretty(&serde_json::json!({
                "list": [
                    { "name": "b.md" },
                    { "name": "a.md" },
                    { "name": "sub" },
                    { "name": "c.md" }
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        lib.set_dir_meta_title("a.md", Some("Display title")).unwrap();
        lib.set_dir_meta_aliases("a.md", &["别名一".into(), "Alias A".into()]).unwrap();
        let mut dims = crate::props::Dims::new();
        dims.insert("tags".into(), vec!["精选".into()]);
        lib.set_dir_meta_dims("a.md", &dims).unwrap();
        lib.set_dir_meta_title("sub", Some("子目录标题")).unwrap();

        // Delete a.md and sub
        lib.delete("a.md").unwrap();
        lib.delete_dir("sub").unwrap();
        assert_eq!(lib.display_title("a.md"), "a");

        // Restore a.md and sub
        let items = lib.trash().unwrap();
        let a_entry = items.iter().find(|t| t.rel == "a.md").unwrap().entry.clone();
        let sub_entry = items.iter().find(|t| t.rel == "sub").unwrap().entry.clone();

        let r_a = lib.restore(&a_entry).unwrap();
        assert_eq!(r_a.rel, "a.md");
        assert_eq!(std::fs::read_to_string(d.join("a.md")).unwrap(), "hello a\n");
        assert_eq!(lib.display_title("a.md"), "Display title");
        assert_eq!(lib.dir_meta_own_aliases("a.md"), vec!["别名一", "Alias A"]);
        assert_eq!(lib.dir_meta_own_dims("a.md").get("tags"), Some(&vec!["精选".to_string()]));

        let r_sub = lib.restore(&sub_entry).unwrap();
        assert_eq!(r_sub.rel, "sub");
        assert_eq!(lib.display_title("sub"), "子目录标题");

        // Check sibling order restored (folders first, then b.md -> a.md -> c.md)
        let children: Vec<String> = lib.children("").unwrap().into_iter().map(|c| c.rel).collect();
        assert_eq!(children, vec!["sub", "b.md", "a.md", "c.md"]);

        // Also test conflict restore (re-delete a.md, create new a.md, restore old a.md -> `a 2.md`)
        lib.delete("a.md").unwrap();
        std::fs::write(d.join("a.md"), "new a\n").unwrap();
        let a_entry2 = lib.trash().unwrap().into_iter().find(|t| t.rel == "a.md").unwrap().entry;
        let r_a2 = lib.restore(&a_entry2).unwrap();
        assert_eq!(r_a2.rel, "a 2.md");
        assert_eq!(lib.display_title("a 2.md"), "Display title");
        assert_eq!(lib.dir_meta_own_aliases("a 2.md"), vec!["别名一", "Alias A"]);

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn move_to_rejects_corrupt_dest_meta_without_overwriting_or_losing_source_meta() {
        let d = tmp("move-corrupt-meta");
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::create_dir_all(d.join("dst")).unwrap();
        std::fs::write(d.join("src/a.md"), "hello\n").unwrap();
        let corrupt = "{\n  \"list\": [{ \"name\": \"keep.md\", \"title\": \"保留\", }],\n}\n";
        std::fs::write(d.join("dst").join(DIR_META_FILE), corrupt).unwrap();

        let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap().with_writable(true);
        lib.set_dir_meta_aliases("src/a.md", &["重要别名".into()]).unwrap();

        let err = lib.move_to("src/a.md", "dst").expect_err("corrupt dest .meta.json must abort move");
        assert!(err.contains("格式无效"), "unexpected err: {}", err);
        // Source file and its metadata remain intact, and destination .meta.json was not overwritten.
        assert!(d.join("src/a.md").is_file());
        assert!(!d.join("dst/a.md").exists());
        assert_eq!(lib.dir_meta_own_aliases("src/a.md"), vec!["重要别名"]);
        assert_eq!(std::fs::read_to_string(d.join("dst").join(DIR_META_FILE)).unwrap(), corrupt);

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn trash_restore_rejects_corrupt_parent_meta_and_keeps_trash_entry() {
        let d = tmp("trash-corrupt-meta");
        std::fs::write(d.join("a.md"), "hello\n").unwrap();
        let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap().with_writable(true);
        lib.set_dir_meta_aliases("a.md", &["原别名".into()]).unwrap();
        lib.delete("a.md").unwrap();

        let corrupt = "{ \"list\": [";
        std::fs::write(d.join(DIR_META_FILE), corrupt).unwrap();
        let entry = lib.trash().unwrap().into_iter().find(|t| t.rel == "a.md").unwrap().entry;

        let err = lib.restore(&entry).expect_err("corrupt parent .meta.json must abort restore");
        assert!(err.contains("格式无效"), "unexpected err: {}", err);
        assert!(!d.join("a.md").exists());
        assert_eq!(lib.trash().unwrap().len(), 1);
        assert_eq!(std::fs::read_to_string(d.join(DIR_META_FILE)).unwrap(), corrupt);

        // Once the parent .meta.json is repaired, retrying restore succeeds with the alias intact.
        std::fs::remove_file(d.join(DIR_META_FILE)).unwrap();
        lib.restore(&entry).unwrap();
        assert_eq!(lib.dir_meta_own_aliases("a.md"), vec!["原别名"]);

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn set_library_identity_writes_id_and_title_and_is_idempotent() {
        let d = tmp("set-lib-identity");
        let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap().with_writable(true);

        assert!(!d.join(DIR_META_FILE).exists());
        assert!(lib.set_library_identity(Some("my-git-lib"), Some("我的知识库")).unwrap());
        assert!(d.join(DIR_META_FILE).is_file());
        let meta = read_library_meta(&d);
        assert_eq!(meta.id.as_deref(), Some("my-git-lib"));
        assert_eq!(meta.title.as_deref(), Some("我的知识库"));

        // Repeating with identical values is a no-op.
        assert!(!lib.set_library_identity(Some("my-git-lib"), Some("我的知识库")).unwrap());

        // Updating only title preserves id.
        assert!(lib.set_library_identity(Some("my-git-lib"), Some("重命名后的库")).unwrap());
        let meta2 = read_library_meta(&d);
        assert_eq!(meta2.id.as_deref(), Some("my-git-lib"));
        assert_eq!(meta2.title.as_deref(), Some("重命名后的库"));

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn is_chapter_round_trips_and_inherits_in_dir_meta() {
        let d = tmp("is-chapter-meta");
        std::fs::create_dir_all(d.join("大圆满心性休息")).unwrap();
        std::fs::write(d.join("大圆满心性休息/00 序.md"), "序言\n").unwrap();
        std::fs::write(d.join("大圆满心性休息/01 附录.md"), "附录\n").unwrap();

        let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap().with_writable(true);
        let mut book_dims = crate::props::Dims::new();
        book_dims.insert("is_chapter".into(), vec!["on".into()]);
        lib.set_dir_meta_dims("大圆满心性休息", &book_dims).unwrap();

        // Stored as clean boolean in `.meta.json` and read back as `"on"`.
        let raw = std::fs::read_to_string(d.join("大圆满心性休息").join(DIR_META_FILE)).unwrap();
        assert!(raw.contains(r#""is_chapter": true"#), "unexpected meta json: {raw}");
        assert_eq!(
            lib.dir_meta_own_dims("大圆满心性休息").get("is_chapter"),
            Some(&vec!["on".to_string()])
        );

        // Child inherits `is_chapter` from parent folder's `.meta.json`.
        assert_eq!(
            lib.dir_meta_inherited_dims("大圆满心性休息/00 序.md")
                .and_then(|m| m.get("is_chapter").cloned()),
            Some(vec!["on".to_string()])
        );
        assert_eq!(
            lib.dir_meta_dims("大圆满心性休息/00 序.md")
                .and_then(|m| m.get("is_chapter").cloned()),
            Some(vec!["on".to_string()])
        );

        // Hand-edited camelCase `isChapter: false` overrides inherited value.
        std::fs::write(
            d.join("大圆满心性休息").join(DIR_META_FILE),
            r#"{"." : {"isChapter": true}, "list": [{"name": "01 附录.md", "isChapter": false}]}"#,
        )
        .unwrap();
        assert_eq!(
            lib.dir_meta_own_dims("大圆满心性休息").get("is_chapter"),
            Some(&vec!["on".to_string()])
        );
        assert_eq!(
            lib.dir_meta_own_dims("大圆满心性休息/01 附录.md").get("is_chapter"),
            Some(&vec!["off".to_string()])
        );

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn restore_ignores_traversal_picture_entry_in_trash_json() {
        let base = tmp("trash-pic-traversal");
        let root = base.join("lib");
        std::fs::create_dir_all(&root).unwrap();
        let outside = base.join("secret.png");
        std::fs::write(&outside, b"secret-bytes").unwrap();

        let lib = FolderLibrary::open(&root, FolderFilter::default()).unwrap().with_writable(true);
        let pic_name = "0123456789abcdef0123456789abcdef.png";
        let note_path = root.join("note.md");
        std::fs::write(&note_path, format!("![pic](attach:{pic_name})\n")).unwrap();

        // Trash the note normally, then inject a malicious picture entry into trash.json.
        lib.delete("note.md").unwrap();
        let trashed = lib.trash().unwrap();
        assert_eq!(trashed.len(), 1);
        let note_entry = trashed[0].entry.clone();

        let trash_json = root.join(SIDECAR_DIR).join("trash.json");
        let mut v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&trash_json).unwrap()).unwrap();
        v["items"].as_array_mut().unwrap().push(serde_json::json!({
            "entry": "../../../secret.png",
            "rel": format!("attachments/{pic_name}"),
            "kind": "picture",
            "time": 1
        }));
        std::fs::write(&trash_json, serde_json::to_string_pretty(&v).unwrap()).unwrap();

        let report = lib.restore(&note_entry).unwrap();
        assert_eq!(report.pictures, 0);
        assert!(outside.is_file(), "outside file must not be moved by crafted trash.json");
        assert!(lib.picture_path(pic_name).map(|p| !p.exists()).unwrap_or(true));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn move_and_rename_block_hidden_system_dirs() {
        let base = tmp("hidden-dir-guard");
        let root = base.join("lib");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join(".smart-library")).unwrap();
        std::fs::create_dir_all(root.join("notes")).unwrap();

        let lib = FolderLibrary::open(&root, FolderFilter::default()).unwrap().with_writable(true);
        assert!(lib.move_to(".git", "notes").is_err());
        assert!(lib.move_to(".smart-library", "notes").is_err());
        assert!(lib.rename(".git", "moved_git").is_err());
        assert!(lib.rename("notes", ".hidden").is_err());
        assert!(lib.create(".git", Some("pwn"), EditKind::Markdown).is_err());
        assert!(lib.create(".smart-library", Some("pwn"), EditKind::Markdown).is_err());
        assert!(lib.create_dir(".git", "sub").is_err());
        std::fs::write(root.join(".git").join("x.md"), "hi").unwrap();
        assert!(lib.write_edit(".git/x.md", "edited", None).is_err());
        assert!(root.join(".git").is_dir());
        assert!(root.join(".smart-library").is_dir());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn restore_collision_preserves_mindmap_and_whiteboard_compound_suffix() {
        let base = tmp("restore-compound-ext");
        let root = base.join("lib");
        std::fs::create_dir_all(&root).unwrap();
        let lib = FolderLibrary::open(&root, FolderFilter::default()).unwrap().with_writable(true);

        let mm = lib.create("", Some("脑图 1"), EditKind::MindMap).unwrap();
        assert_eq!(mm, "脑图 1.map.json");
        lib.delete(&mm).unwrap();
        let entry = lib.trash().unwrap()[0].entry.clone();

        // Create a conflicting mindmap with the same name before restoring.
        let mm2 = lib.create("", Some("脑图 1"), EditKind::MindMap).unwrap();
        assert_eq!(mm2, "脑图 1.map.json");

        lib.restore(&entry).unwrap();
        assert!(root.join("脑图 1 2.map.json").is_file(), "restored mindmap must keep .map.json suffix");
        assert!(!root.join("脑图 1.map 2.json").exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn clean_pictures_spares_images_referenced_by_trashed_notes() {
        let base = std::env::temp_dir().join(format!(
            "sl-folder-trash-pic-protect-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let root = base.join("docs");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&root).unwrap();

        let mut lib = FolderLibrary::open(&root, FolderFilter::default()).unwrap();
        lib.writable = true;
        let a = lib.create("", Some("A"), EditKind::Markdown).unwrap();
        let b = lib.create("", Some("B"), EditKind::Markdown).unwrap();
        let pic = lib.store_picture(&a, b"\x89PNG\r\n\x1a\nshared", "image/png").unwrap();
        let body = format!("# Note\n\n![img](attach:{pic})\n");
        let st_a = lib.stamp(&a).unwrap();
        lib.write_edit(&a, &body, Some(&st_a)).unwrap();
        let st_b = lib.stamp(&b).unwrap();
        lib.write_edit(&b, &body, Some(&st_b)).unwrap();

        // Move A to trash (shared image stays in attachments because B still references it).
        lib.delete(&a).unwrap();
        // Now remove the image reference from B outside the trash flow.
        let st_b2 = lib.stamp(&b).unwrap();
        lib.write_edit(&b, "# B without image\n", Some(&st_b2)).unwrap();

        // `trashed_referenced_pictures` must still find `pic` in the trashed A.md.
        let trashed_refs = lib.trashed_referenced_pictures().unwrap();
        assert!(trashed_refs.contains(&pic), "trashed note's picture must be detected and spared");

        // Restore A: image must still exist in attachments.
        let entry = lib.trash().unwrap()[0].entry.clone();
        lib.restore(&entry).unwrap();
        assert!(lib.find_picture(&pic).is_some(), "shared picture must survive cleanup while A is in trash");

        let _ = std::fs::remove_dir_all(&base);
    }
}

//! Unified `nodeId` derivation, navigation tree ID maps, and read-only folder
//! `VirtualTree` persistence.
//!
//! Every library kind produces library-scoped unique `nodeId`s so that
//! `(lib_id, node_id)` globally identifies any node (document, volume, book,
//! folder, or navigation category):
//!
//! - `folder` (writable): `n<16hex>` stored in `.meta.json` (`FolderLibrary`)
//! - `folder` (readonly / git): `.meta.json` `id` when present, otherwise
//!   maintained in `<data_dir>/repos/<lib_id>/virtual-tree.json` (`VirtualTree`)
//! - `cbeta`: book = native catalog ID (`T0001`), standard volume = native
//!   volume stem (`T09n0262_001`), help/extra static doc = `n<16hex>` derived
//!   from path, nav folder = `nav_<16hex>` derived from tree + title path
//! - `html`: article = `n<16hex>` derived from bookcase-relative path, nav
//!   folder = `nav_<16hex>` derived from tree + title path
//! - `notes` (including `diaries`): native SQLite `id.to_string()`
//! - `zim`: `n<16hex>` derived from canonical (redirect-resolved) content path
//!   with leading `A/` or `C/` namespace stripped

use crate::folder::{FolderLibrary, FolderNodeEntry};
use crate::nav::NavNode;
use crate::toc::parse_volume_path;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use unicode_normalization::UnicodeNormalization;

pub const VIRTUAL_TREE_FILE: &str = "virtual-tree.json";
pub const VIRTUAL_TREE_VERSION: u32 = 1;

/// True when `s` has the canonical hashed node ID shape:
/// `n<16 lowercase hex>` or `nav_<16 lowercase hex>`.
pub fn is_hashed_node_id(s: &str) -> bool {
    let hex = if let Some(rest) = s.strip_prefix("nav_") {
        rest
    } else if let Some(rest) = s.strip_prefix('n') {
        rest
    } else {
        return false;
    };
    hex.len() == 16 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// FNV-1a 64-bit hash of NFC-normalised string with `\` normalized to `/`.
/// Matches `FolderLibrary::derived_node_id` bit-for-bit.
pub fn fnv1a64_nfc(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.replace('\\', "/").nfc().collect::<String>().bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Deterministic `n<16hex>` node ID for a folder-relative path.
pub fn derived_folder_id(rel: &str) -> String {
    let norm = rel.replace('\\', "/");
    let trimmed = norm.trim_matches('/');
    format!("n{:016x}", fnv1a64_nfc(trimmed))
}

/// Deterministic `nav_<16hex>` node ID for a CBETA / HTML navigation folder,
/// derived from the tree ID and the disambiguated title chain from root.
pub fn derived_nav_id(tree_id: &str, title_chain: &[String]) -> String {
    let mut key = String::with_capacity(tree_id.len() + title_chain.len() * 16 + 4);
    key.push_str(tree_id);
    for seg in title_chain {
        key.push('\x1f');
        key.push_str(seg.trim());
    }
    format!("nav_{:016x}", fnv1a64_nfc(&key))
}

/// Deterministic `n<16hex>` node ID for an HTML library article (`a/<code>/...`).
pub fn derived_html_article_id(path: &str) -> String {
    let norm = path.replace('\\', "/");
    let trimmed = norm.trim_start_matches('/');
    format!("n{:016x}", fnv1a64_nfc(trimmed))
}

/// Deterministic `n<16hex>` node ID for non-volume CBETA documents (e.g. `help/...`).
pub fn derived_cbeta_help_id(path: &str) -> String {
    let norm = path.replace('\\', "/");
    let trimmed = norm.trim_start_matches('/');
    format!("n{:016x}", fnv1a64_nfc(trimmed))
}

/// Deterministic `n<16hex>` node ID for a ZIM content entry.
/// Strips leading `A/` or `C/` namespace prefix so ZIM 5 (`A/`) and ZIM 6 (`C/`)
/// dumps of the same archive yield identical IDs.
pub fn derived_zim_id(path_or_ns_path: &str) -> String {
    let norm = path_or_ns_path.replace('\\', "/");
    let trimmed = norm.trim_start_matches('/');
    let content_path = trimmed
        .strip_prefix("A/")
        .or_else(|| trimmed.strip_prefix("C/"))
        .unwrap_or(trimmed);
    format!("n{:016x}", fnv1a64_nfc(content_path))
}

/// Extract the canonical volume node ID from a CBETA volume path:
/// `XML/T/T09/T09n0262_001.xml` -> `Some("T09n0262_001")`.
pub fn cbeta_volume_id(path: &str) -> Option<String> {
    parse_volume_path(path)?;
    let file = path.rsplit('/').next()?;
    let stem = file.strip_suffix(".xml")?;
    Some(stem.to_string())
}

/// Reconstruct the bookcase XML path from a canonical CBETA volume node ID:
/// `T09n0262_001` -> `Some("XML/T/T09/T09n0262_001.xml")`.
pub fn cbeta_volume_path(vol_id: &str) -> Option<String> {
    if vol_id.contains('/') || vol_id.contains('\\') || vol_id.ends_with(".xml") {
        return None;
    }
    let fake_path = format!("{vol_id}.xml");
    let v = parse_volume_path(&fake_path)?;
    Some(format!("XML/{}/{}{}/{}.xml", v.canon, v.canon, v.serial, vol_id))
}

/// Derive a CBETA node ID from `(book_id, path)` when it is not a `@nav/...` key.
/// - Book-level (`path == ""` with `book_id`): returns `book_id` (e.g. `T0001`)
/// - Standard volume XML: returns volume stem (e.g. `T09n0262_001`)
/// - Other static document (e.g. `help/...`): returns `n<16hex>` derived from path
pub fn cbeta_node_id(book_id: Option<&str>, path: &str) -> Option<String> {
    let p = path.trim();
    if p.starts_with("@nav/") || p == "@nav" {
        return None;
    }
    if p.is_empty() {
        return book_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
    }
    if let Some(vid) = cbeta_volume_id(p) {
        return Some(vid);
    }
    Some(derived_cbeta_help_id(p))
}

// --------------------------------------------------------------- NavIdMap

/// Bidirectional map between positional tree keys (`"/0/2/1"` / `"@nav/0/2/1"`)
/// and deterministic `nav_<16hex>` IDs for a CBETA or HTML navigation tree.
#[derive(Debug, Clone, Default)]
pub struct NavIdMap {
    key_to_id: HashMap<String, String>,
    id_to_key: HashMap<String, String>,
}

impl NavIdMap {
    pub fn build(tree_id: &str, items: &[NavNode]) -> Self {
        let mut map = Self::default();
        let mut chain = Vec::new();
        map.walk(tree_id, items, "", &mut chain);
        map
    }

    fn walk(
        &mut self,
        tree_id: &str,
        nodes: &[NavNode],
        prefix: &str,
        chain: &mut Vec<String>,
    ) {
        let mut sibling_counts: HashMap<String, usize> = HashMap::new();
        for (idx, node) in nodes.iter().enumerate() {
            let key = format!("{prefix}/{idx}");
            match node {
                NavNode::Folder { title, children } => {
                    let t = title.trim().to_string();
                    let count = sibling_counts.entry(t.clone()).or_insert(0);
                    *count += 1;
                    let seg = if *count == 1 {
                        t
                    } else {
                        format!("{t}#{count}")
                    };
                    chain.push(seg);
                    let id = derived_nav_id(tree_id, chain);
                    self.key_to_id.insert(key.clone(), id.clone());
                    self.id_to_key.insert(id, key.clone());
                    self.walk(tree_id, children, &key, chain);
                    chain.pop();
                }
                NavNode::Leaf { text, children, .. } => {
                    if !children.is_empty() {
                        let t = text.trim().to_string();
                        let count = sibling_counts.entry(t.clone()).or_insert(0);
                        *count += 1;
                        let seg = if *count == 1 {
                            t
                        } else {
                            format!("{t}#{count}")
                        };
                        chain.push(seg);
                        let id = derived_nav_id(tree_id, chain);
                        self.key_to_id.insert(key.clone(), id.clone());
                        self.id_to_key.insert(id, key.clone());
                        self.walk(tree_id, children, &key, chain);
                        chain.pop();
                    }
                }
            }
        }
    }

    /// Look up `nav_<16hex>` from either `"/0/2/1"` or `"@nav/0/2/1"`.
    pub fn id_for_key(&self, key: &str) -> Option<&str> {
        let norm = key.strip_prefix("@nav").unwrap_or(key);
        self.key_to_id.get(norm).map(String::as_str)
    }

    /// Look up positional key `"/0/2/1"` from `nav_<16hex>`.
    pub fn key_for_id(&self, id: &str) -> Option<&str> {
        self.id_to_key.get(id).map(String::as_str)
    }

    /// Look up legacy `"@nav/0/2/1"` from `nav_<16hex>`.
    pub fn at_nav_for_id(&self, id: &str) -> Option<String> {
        self.key_for_id(id).map(|k| format!("@nav{k}"))
    }

    pub fn len(&self) -> usize {
        self.key_to_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.key_to_id.is_empty()
    }
}

// ------------------------------------------------------------ VirtualTree

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VirtualNode {
    pub rel: String,
    pub is_dir: bool,
    #[serde(default)]
    pub from_meta: bool,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub mtime: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VirtualTreeDisk {
    version: u32,
    nodes: BTreeMap<String, VirtualNode>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    aliases: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_rekeys: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    retired_ids: BTreeSet<String>,
}

/// Result of syncing a read-only folder's `VirtualTree` with disk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VirtualTreeSyncReport {
    pub changed: bool,
    pub added: usize,
    pub removed: usize,
    pub migrated: usize,
    /// `(old_id, new_meta_id)` pairs when a path that previously had a
    /// VirtualTree-generated ID later gained an authoritative `.meta.json` ID.
    /// Callers should migrate personal DB records from `old_id` to `new_meta_id`.
    pub rekey_pairs: Vec<(String, String)>,
}

/// Persistent bidirectional `node_id <-> rel` tree for read-only folder
/// libraries (local read-only folders and remote Git clones).
///
/// Stored at `<data_dir>/repos/<lib_id>/virtual-tree.json` so the source folder
/// is never modified and search-index rebuilds never lose IDs.
#[derive(Debug, Clone, Default)]
pub struct VirtualTree {
    nodes: BTreeMap<String, VirtualNode>,
    rel_to_id: HashMap<String, String>,
    /// Historical `old_id -> canonical_meta_id` forwarding map so previously
    /// generated `smartlib://open?lib=...&node=<old_id>` links keep resolving
    /// after `.meta.json` introduces authoritative IDs.
    aliases: BTreeMap<String, String>,
    /// Unfinished `(old_id, new_id)` DB rekey pairs that failed on a previous
    /// sync and must be retried on subsequent syncs until all personal DBs succeed.
    pending_rekeys: Vec<(String, String)>,
    /// IDs of previously deleted nodes, kept retired so recreating a file at the
    /// same path never reuses a deleted node's ID.
    retired_ids: BTreeSet<String>,
}

static VT_SALT: AtomicU64 = AtomicU64::new(1);

fn fresh_virtual_id(rel: &str, used: &mut HashSet<String>) -> String {
    let derived = derived_folder_id(rel);
    if used.insert(derived.clone()) {
        return derived;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    loop {
        let salt = VT_SALT.fetch_add(1, Ordering::Relaxed);
        let mut h: u64 = 0xcbf29ce484222325;
        for b in nanos.to_le_bytes().into_iter().chain(salt.to_le_bytes()) {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        let id = format!("n{h:016x}");
        if used.insert(id.clone()) {
            return id;
        }
    }
}

impl VirtualTree {
    pub fn load(path: &Path) -> Self {
        let Ok(bytes) = std::fs::read(path) else {
            return Self::default();
        };
        let Ok(disk) = serde_json::from_slice::<VirtualTreeDisk>(&bytes) else {
            return Self::default();
        };
        if disk.version != VIRTUAL_TREE_VERSION {
            return Self::default();
        }
        let mut rel_to_id = HashMap::with_capacity(disk.nodes.len());
        for (id, node) in &disk.nodes {
            rel_to_id.insert(node.rel.clone(), id.clone());
        }
        Self {
            nodes: disk.nodes,
            rel_to_id,
            aliases: disk.aliases,
            pending_rekeys: disk.pending_rekeys,
            retired_ids: disk.retired_ids,
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("无法创建 virtual-tree 目录：{}", e))?;
        }
        let disk = VirtualTreeDisk {
            version: VIRTUAL_TREE_VERSION,
            nodes: self.nodes.clone(),
            aliases: self.aliases.clone(),
            pending_rekeys: self.pending_rekeys.clone(),
            retired_ids: self.retired_ids.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&disk)
            .map_err(|e| format!("序列化 virtual-tree 失败：{}", e))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &bytes)
            .map_err(|e| format!("写入 virtual-tree 临时文件失败：{}", e))?;
        if let Err(e) = std::fs::rename(&tmp, path) {
            // Windows rename can fail if target exists and is momentarily locked; fallback to overwrite.
            let _ = std::fs::remove_file(path);
            std::fs::rename(&tmp, path)
                .map_err(|e2| format!("保存 virtual-tree 失败：{} / {}", e, e2))?;
        }
        Ok(())
    }

    pub fn id_for_rel(&self, rel: &str) -> Option<&str> {
        let norm = rel.replace('\\', "/");
        let trimmed = norm.trim_matches('/');
        self.rel_to_id.get(trimmed).map(String::as_str)
    }

    pub fn canonical_id<'a>(&'a self, id: &'a str) -> Option<&'a str> {
        if self.nodes.contains_key(id) {
            return Some(id);
        }
        let target = self.aliases.get(id)?.as_str();
        if self.nodes.contains_key(target) {
            Some(target)
        } else {
            None
        }
    }

    /// Return the forwarded target ID for a historical alias, even when the
    /// library has since switched to writable mode and `nodes` is no longer
    /// synced.
    pub fn alias_target(&self, id: &str) -> Option<&str> {
        self.aliases.get(id).map(String::as_str)
    }

    pub fn pending_rekeys(&self) -> &[(String, String)] {
        &self.pending_rekeys
    }

    /// Remove a completed `(old_id, new_id)` rekey pair from the retry queue.
    pub fn mark_rekey_done(&mut self, old_id: &str, new_id: &str) -> bool {
        let before = self.pending_rekeys.len();
        self.pending_rekeys
            .retain(|(o, n)| !(o == old_id && n == new_id));
        self.pending_rekeys.len() != before
    }

    pub fn rel_for_id(&self, id: &str) -> Option<&str> {
        let cid = self.canonical_id(id)?;
        self.nodes.get(cid).map(|n| n.rel.as_str())
    }

    pub fn node(&self, id: &str) -> Option<&VirtualNode> {
        let cid = self.canonical_id(id)?;
        self.nodes.get(cid)
    }

    pub fn rel_to_id_map(&self) -> HashMap<String, String> {
        self.rel_to_id.clone()
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn nodes(&self) -> &BTreeMap<String, VirtualNode> {
        &self.nodes
    }

    /// Synchronize this `VirtualTree` with the current disk state of a folder
    /// library (typically read-only).
    ///
    /// Rules:
    /// 1. If a node has an explicit `"id"` in `.meta.json`, that ID is
    ///    authoritative. If the same `rel` previously had a different
    ///    VirtualTree-generated ID, `(old_id, meta_id)` is recorded in
    ///    `report.rekey_pairs` so personal DBs can migrate cleanly.
    /// 2. If a node has no `.meta.json` ID and its `rel` already existed with
    ///    the same `is_dir`, its old ID is kept (unless claimed by a `.meta.json`
    ///    ID elsewhere).
    /// 3. For remaining unmatched removed/added files (Scheme A): if a
    ///    `(size, mtime)` signature (`size > 0 && mtime > 0`) appears exactly
    ///    once in unmatched removed files and exactly once in unmatched added
    ///    files, the old ID is migrated to the new path.
    /// 4. All other unmatched added nodes receive a fresh ID (`derived_folder_id`
    ///    or random on collision); remaining removed nodes are dropped.
    pub fn sync_with_folder(
        &mut self,
        folder: &FolderLibrary,
    ) -> Result<VirtualTreeSyncReport, String> {
        let scanned = folder.scan_all_nodes()?;
        Ok(self.sync_with_entries(scanned))
    }

    pub fn sync_with_entries(
        &mut self,
        scanned: Vec<FolderNodeEntry>,
    ) -> VirtualTreeSyncReport {
        let mut report = VirtualTreeSyncReport::default();
        let mut new_nodes: BTreeMap<String, VirtualNode> = BTreeMap::new();
        let mut used: HashSet<String> = HashSet::new();
        let mut consumed_old_ids: HashSet<String> = HashSet::new();

        // Pass 1: authoritative `.meta.json` IDs win first.
        // Do NOT mark `old_id` in `consumed_old_ids` when `old_id != meta_id`, so if the
        // original file moved to another path (without `.meta.json`), Pass 3 can still
        // match `old_id` to the moved file and avoid emitting a false `old_id -> meta_id` rekey.
        let mut without_meta: Vec<FolderNodeEntry> = Vec::new();
        let mut candidate_rekeys: Vec<(String, String)> = Vec::new();
        for entry in scanned {
            if let Some(meta_id) = entry.meta_id.as_ref().filter(|s| !s.is_empty()) {
                if used.insert(meta_id.clone()) {
                    if let Some(old_id) = self.rel_to_id.get(&entry.rel) {
                        if old_id != meta_id {
                            candidate_rekeys.push((old_id.clone(), meta_id.clone()));
                        } else {
                            consumed_old_ids.insert(old_id.clone());
                        }
                    }
                    consumed_old_ids.insert(meta_id.clone());
                    new_nodes.insert(
                        meta_id.clone(),
                        VirtualNode {
                            rel: entry.rel,
                            is_dir: entry.is_dir,
                            from_meta: true,
                            size: entry.size,
                            mtime: entry.mtime,
                        },
                    );
                    continue;
                }
            }
            without_meta.push(entry);
        }

        // Pre-index `(size, mtime)` of `without_meta` files so Pass 2 can detect when
        // an existing file at `entry.rel` actually moved to another path while a different
        // file took over `entry.rel`.
        let mut without_meta_sigs: HashMap<(u64, u64), usize> = HashMap::new();
        for e in &without_meta {
            if !e.is_dir && e.size > 0 && e.mtime > 0 {
                *without_meta_sigs.entry((e.size, e.mtime)).or_insert(0) += 1;
            }
        }

        // Pass 2: unchanged paths without `.meta.json` keep their existing ID, unless
        // the file's `(size, mtime)` changed AND another file now carries the old `(size, mtime)`.
        let mut unmatched_added: Vec<FolderNodeEntry> = Vec::new();
        for entry in without_meta {
            if let Some(old_id) = self.rel_to_id.get(&entry.rel).cloned() {
                if let Some(old_node) = self.nodes.get(&old_id) {
                    let moved_elsewhere = !old_node.is_dir
                        && !entry.is_dir
                        && old_node.size > 0
                        && old_node.mtime > 0
                        && (entry.size != old_node.size || entry.mtime != old_node.mtime)
                        && without_meta_sigs
                            .get(&(old_node.size, old_node.mtime))
                            .copied()
                            .unwrap_or(0)
                            > 0;
                    if !moved_elsewhere && old_node.is_dir == entry.is_dir && used.insert(old_id.clone()) {
                        consumed_old_ids.insert(old_id.clone());
                        new_nodes.insert(
                            old_id,
                            VirtualNode {
                                rel: entry.rel,
                                is_dir: entry.is_dir,
                                from_meta: false,
                                size: entry.size,
                                mtime: entry.mtime,
                            },
                        );
                        continue;
                    }
                }
            }
            unmatched_added.push(entry);
        }

        // Collect unmatched old nodes.
        let unmatched_removed: Vec<(String, VirtualNode)> = self
            .nodes
            .iter()
            .filter(|(id, _)| !consumed_old_ids.contains(*id) && !used.contains(*id))
            .map(|(id, n)| (id.clone(), n.clone()))
            .collect();

        // Pass 3 (Scheme A): 1-to-1 `(size, mtime)` match for moved/renamed files.
        let mut removed_by_sig: HashMap<(u64, u64), Vec<usize>> = HashMap::new();
        for (idx, (_, n)) in unmatched_removed.iter().enumerate() {
            if !n.is_dir && n.size > 0 && n.mtime > 0 {
                removed_by_sig.entry((n.size, n.mtime)).or_default().push(idx);
            }
        }
        let mut added_by_sig: HashMap<(u64, u64), Vec<usize>> = HashMap::new();
        for (idx, e) in unmatched_added.iter().enumerate() {
            if !e.is_dir && e.size > 0 && e.mtime > 0 {
                added_by_sig.entry((e.size, e.mtime)).or_default().push(idx);
            }
        }

        let mut matched_added: HashSet<usize> = HashSet::new();
        let mut matched_removed: HashSet<usize> = HashSet::new();
        for (sig, r_idxs) in &removed_by_sig {
            if r_idxs.len() != 1 {
                continue;
            }
            let Some(a_idxs) = added_by_sig.get(sig) else {
                continue;
            };
            if a_idxs.len() != 1 {
                continue;
            }
            let r_i = r_idxs[0];
            let a_i = a_idxs[0];
            let (old_id, _) = &unmatched_removed[r_i];
            let entry = &unmatched_added[a_i];
            if used.insert(old_id.clone()) {
                matched_removed.insert(r_i);
                matched_added.insert(a_i);
                new_nodes.insert(
                    old_id.clone(),
                    VirtualNode {
                        rel: entry.rel.clone(),
                        is_dir: false,
                        from_meta: false,
                        size: entry.size,
                        mtime: entry.mtime,
                    },
                );
                report.migrated += 1;
            }
        }

        // Pass 4: remaining added nodes get fresh IDs (never reusing retired/aliased IDs);
        // remaining removed nodes are retired.
        for id in &self.retired_ids {
            used.insert(id.clone());
        }
        for id in self.aliases.keys() {
            used.insert(id.clone());
        }
        for (idx, entry) in unmatched_added.into_iter().enumerate() {
            if matched_added.contains(&idx) {
                continue;
            }
            let id = fresh_virtual_id(&entry.rel, &mut used);
            new_nodes.insert(
                id,
                VirtualNode {
                    rel: entry.rel,
                    is_dir: entry.is_dir,
                    from_meta: false,
                    size: entry.size,
                    mtime: entry.mtime,
                },
            );
            report.added += 1;
        }
        // Only emit a rekey pair if `old_id` is no longer a live node anywhere in `new_nodes`
        // (e.g. if the original file moved to another path and kept `old_id`, do NOT steal its data).
        let mut rekeyed_old_ids: HashSet<String> = HashSet::new();
        for (old_id, new_id) in candidate_rekeys {
            if !new_nodes.contains_key(&old_id) {
                rekeyed_old_ids.insert(old_id.clone());
                report.rekey_pairs.push((old_id, new_id));
            }
        }

        let mut next_retired = self.retired_ids.clone();
        let mut removed_count = 0usize;
        for (idx, (old_id, _)) in unmatched_removed.into_iter().enumerate() {
            if matched_removed.contains(&idx) {
                continue;
            }
            if !rekeyed_old_ids.contains(&old_id) {
                removed_count += 1;
            }
            if !new_nodes.contains_key(&old_id) {
                next_retired.insert(old_id);
            }
        }
        next_retired.retain(|id| !new_nodes.contains_key(id));
        report.removed = removed_count;

        // Maintain `old_id -> canonical_meta_id` alias chain for deep-link continuity,
        // and queue new rekey pairs durably until all personal DBs finish rekeying.
        let mut next_aliases = self.aliases.clone();
        let mut next_pending = self.pending_rekeys.clone();
        for (old_id, new_id) in &report.rekey_pairs {
            if old_id == new_id {
                continue;
            }
            for target in next_aliases.values_mut() {
                if target == old_id {
                    *target = new_id.clone();
                }
            }
            next_aliases.insert(old_id.clone(), new_id.clone());
            // Update any chained pending rekey target old_x -> old_id to old_x -> new_id
            for (_, dst) in &mut next_pending {
                if dst == old_id {
                    *dst = new_id.clone();
                }
            }
            if !next_pending.iter().any(|(o, n)| o == old_id && n == new_id) {
                next_pending.push((old_id.clone(), new_id.clone()));
            }
        }
        // Keep historical aliases even if the target file temporarily disappears,
        // only dropping self-loops or aliases whose old ID became a live node again.
        next_aliases.retain(|k, v| k != v && !new_nodes.contains_key(k));

        report.changed = new_nodes != self.nodes
            || next_aliases != self.aliases
            || next_pending != self.pending_rekeys
            || next_retired != self.retired_ids;
        let mut rel_to_id = HashMap::with_capacity(new_nodes.len());
        for (id, n) in &new_nodes {
            rel_to_id.insert(n.rel.clone(), id.clone());
        }
        self.nodes = new_nodes;
        self.rel_to_id = rel_to_id;
        self.aliases = next_aliases;
        self.pending_rekeys = next_pending;
        self.retired_ids = next_retired;
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cbeta_volume_id_roundtrips() {
        let p = "XML/T/T09/T09n0262_001.xml";
        let id = cbeta_volume_id(p).unwrap();
        assert_eq!(id, "T09n0262_001");
        assert_eq!(cbeta_volume_path(&id).as_deref(), Some(p));

        let split = "XML/X/X39/X39n0714_003.xml";
        let sid = cbeta_volume_id(split).unwrap();
        assert_eq!(sid, "X39n0714_003");
        assert_eq!(cbeta_volume_path(&sid).as_deref(), Some(split));

        // Help document falls back to deterministic hash
        let help = cbeta_node_id(None, "help/intro.htm").unwrap();
        assert!(help.starts_with('n') && help.len() == 17);
        assert_eq!(help, derived_cbeta_help_id("help/intro.htm"));

        // Book-level returns native book_id
        assert_eq!(cbeta_node_id(Some("T0001"), "").as_deref(), Some("T0001"));
    }

    #[test]
    fn zim_id_normalizes_namespace() {
        assert_eq!(derived_zim_id("A/御我"), derived_zim_id("C/御我"));
        assert_eq!(derived_zim_id("A/御我"), derived_zim_id("御我"));
        assert_ne!(derived_zim_id("A/御我"), derived_zim_id("A/其他"));
    }

    #[test]
    fn nav_id_map_disambiguates_duplicate_siblings_and_survives_reordering() {
        let tree_a = vec![
            NavNode::Folder {
                title: "阿含部".into(),
                children: vec![
                    NavNode::Folder { title: "雜".into(), children: vec![] },
                    NavNode::Folder { title: "雜".into(), children: vec![] },
                ],
            },
            NavNode::Folder {
                title: "般若部".into(),
                children: vec![],
            },
        ];
        let map_a = NavIdMap::build("simple", &tree_a);
        let id_0 = map_a.id_for_key("/0").unwrap().to_string();
        let id_0_0 = map_a.id_for_key("@nav/0/0").unwrap().to_string();
        let id_0_1 = map_a.id_for_key("/0/1").unwrap().to_string();
        let id_1 = map_a.id_for_key("/1").unwrap().to_string();
        assert_ne!(id_0_0, id_0_1);
        assert_eq!(map_a.key_for_id(&id_0), Some("/0"));
        assert_eq!(map_a.at_nav_for_id(&id_1).as_deref(), Some("@nav/1"));

        // Reorder top-level folders: 般若部 moves from /1 to /0, its nav_id stays identical!
        let tree_b = vec![
            NavNode::Folder { title: "般若部".into(), children: vec![] },
            NavNode::Folder { title: "阿含部".into(), children: vec![] },
        ];
        let map_b = NavIdMap::build("simple", &tree_b);
        assert_eq!(map_b.id_for_key("/0"), Some(id_1.as_str()));
        assert_eq!(map_b.id_for_key("/1"), Some(id_0.as_str()));
    }

    #[test]
    fn virtual_tree_handles_meta_override_and_scheme_a_migration() {
        let mut vt = VirtualTree::default();
        // Initial scan without .meta.json
        let r1 = vt.sync_with_entries(vec![
            FolderNodeEntry { rel: "dirA".into(), is_dir: true, meta_id: None, size: 0, mtime: 0 },
            FolderNodeEntry { rel: "dirA/a.md".into(), is_dir: false, meta_id: None, size: 100, mtime: 5000 },
            FolderNodeEntry { rel: "dirA/b.md".into(), is_dir: false, meta_id: None, size: 200, mtime: 6000 },
        ]);
        assert!(r1.changed);
        assert_eq!(r1.added, 3);
        let orig_a = vt.id_for_rel("dirA/a.md").unwrap().to_string();
        let orig_b = vt.id_for_rel("dirA/b.md").unwrap().to_string();

        // Next scan:
        // - dirA/a.md gets an authoritative .meta.json ID ("n1111111111111111") -> rekey_pairs!
        // - dirA/b.md is externally renamed to dirA/b_renamed.md with same (size, mtime) -> Scheme A migrates orig_b!
        let r2 = vt.sync_with_entries(vec![
            FolderNodeEntry { rel: "dirA".into(), is_dir: true, meta_id: None, size: 0, mtime: 0 },
            FolderNodeEntry {
                rel: "dirA/a.md".into(),
                is_dir: false,
                meta_id: Some("n1111111111111111".into()),
                size: 100,
                mtime: 5000,
            },
            FolderNodeEntry {
                rel: "dirA/b_renamed.md".into(),
                is_dir: false,
                meta_id: None,
                size: 200,
                mtime: 6000,
            },
        ]);
        assert!(r2.changed);
        assert_eq!(r2.rekey_pairs, vec![(orig_a, "n1111111111111111".to_string())]);
        assert_eq!(r2.migrated, 1);
        assert_eq!(r2.added, 0);
        assert_eq!(r2.removed, 0);
        assert_eq!(vt.id_for_rel("dirA/a.md"), Some("n1111111111111111"));
        assert_eq!(vt.id_for_rel("dirA/b_renamed.md"), Some(orig_b.as_str()));
        assert_eq!(vt.rel_for_id(&orig_b), Some("dirA/b_renamed.md"));
    }

    #[test]
    fn five_dbs_migrate_and_rekey_node_id_cleanly() {
        let marks = crate::marks::Marks::memory().unwrap();
        let props = crate::props::Props::memory().unwrap();
        let hist = crate::history::History::memory().unwrap();
        let snaps = crate::snapshots::SnapshotStore::memory().unwrap();
        let ai = crate::ai_chat::AiChatStore::memory().unwrap();

        // Populate legacy path-keyed records (simulating pre-nodeId DBs).
        marks.add(&crate::marks::MarkNew {
            kind: "bookmark".into(),
            lib: "ro".into(),
            path: "a/doc.md".into(),
            doc_title: "doc".into(),
            ..Default::default()
        }, &["t1".into()]).unwrap();
        marks.set_node_tags("ro", None, "a/doc.md", "doc", "RO", &["tagA".into()]).unwrap();

        let mut d = crate::props::Dims::new();
        d.insert("tags".into(), vec!["经论".into()]);
        props.set("ro", None, "a/doc.md", &d).unwrap();
        props.set_aliases("ro", None, "a/doc.md", &["别名1".into()]).unwrap();

        hist.touch("ro", "a/doc.md", None, "doc").unwrap();
        snaps.create("ro", "a/doc.md", "manual", "v1", "md", "body").unwrap();
        ai.save_session(
            None,
            "doc",
            "ro",
            "a/doc.md",
            None,
            "提问",
            "doc",
            "[]",
            r#"[{"lib":"ro","path":"a/doc.md","title":"doc"}]"#,
        ).unwrap();

        // Step 1: migrate legacy records using derived folder ID.
        let derived = derived_folder_id("a/doc.md");
        let resolver = |_lib: &str, _b: Option<&str>, path: &str| Some(derived_folder_id(path));
        assert!(marks.migrate_to_node_ids(None, resolver).unwrap() >= 2);
        assert!(props.migrate_to_node_ids(None, resolver).unwrap() >= 2);
        assert_eq!(hist.migrate_to_node_ids(None, resolver).unwrap(), 1);
        assert_eq!(snaps.migrate_to_node_ids(None, resolver).unwrap(), 1);
        assert!(ai.migrate_to_node_ids(None, resolver).unwrap() >= 1);

        assert_eq!(marks.user_version().unwrap(), crate::marks::SCHEMA_VERSION);
        assert_eq!(props.user_version().unwrap(), crate::props::SCHEMA_VERSION);
        assert_eq!(hist.user_version().unwrap(), crate::history::SCHEMA_VERSION);
        assert_eq!(snaps.user_version().unwrap(), crate::snapshots::SCHEMA_VERSION);
        assert_eq!(ai.user_version().unwrap(), crate::ai_chat::SCHEMA_VERSION);

        assert_eq!(marks.node_tags_by_id("ro", &derived).unwrap(), vec!["tagA"]);
        assert_eq!(props.get_by_id("ro", &derived).unwrap().get("tags"), Some(&vec!["经论".to_string()]));
        assert_eq!(props.aliases_by_id("ro", &derived).unwrap(), vec!["别名1"]);
        assert_eq!(snaps.list("ro", &derived).unwrap().len(), 1);
        assert!(ai.latest_for_node("ro", &derived).unwrap().is_some());

        // Step 2: later, `.meta.json` appears with an authoritative ID -> rekey_node_id across all 5 DBs.
        let meta_id = "n9999999999999999";
        // Simulate target already having one tag to verify tag merge without conflict.
        marks.set_node_tags_by_id("ro", meta_id, None, "a/doc.md", "doc", "RO", &["tagB".into()]).unwrap();
        marks.rekey_node_id("ro", &derived, meta_id).unwrap();
        props.rekey_node_id("ro", &derived, meta_id).unwrap();
        hist.rekey_node_id("ro", &derived, meta_id).unwrap();
        snaps.rekey_node_id("ro", &derived, meta_id).unwrap();
        ai.rekey_node_id("ro", &derived, meta_id).unwrap();

        assert_eq!(marks.node_tags_by_id("ro", meta_id).unwrap(), vec!["tagA", "tagB"]);
        assert_eq!(props.get_by_id("ro", meta_id).unwrap().get("tags"), Some(&vec!["经论".to_string()]));
        assert_eq!(props.aliases_by_id("ro", meta_id).unwrap(), vec!["别名1"]);
        assert_eq!(snaps.list("ro", meta_id).unwrap().len(), 1);
        let sess = ai.latest_for_node("ro", meta_id).unwrap().unwrap();
        assert!(sess.refs_json.contains(meta_id));
    }

    #[test]
    fn virtual_tree_does_not_rekey_when_old_id_moved_to_another_live_path() {
        let mut vt = VirtualTree::default();
        let id_a = "naaaaaaaaaaaaaaaa";
        let id_b = "nbbbbbbbbbbbbbbbb";
        vt.sync_with_entries(vec![FolderNodeEntry {
            rel: "a.md".into(),
            is_dir: false,
            meta_id: Some(id_a.into()),
            size: 10,
            mtime: 100,
        }]);

        // Original `a.md` (ID A) moves to `b.md` keeping ID A, while a new `a.md` uses ID B.
        let r = vt.sync_with_entries(vec![
            FolderNodeEntry {
                rel: "a.md".into(),
                is_dir: false,
                meta_id: Some(id_b.into()),
                size: 20,
                mtime: 200,
            },
            FolderNodeEntry {
                rel: "b.md".into(),
                is_dir: false,
                meta_id: Some(id_a.into()),
                size: 10,
                mtime: 100,
            },
        ]);
        assert!(
            r.rekey_pairs.is_empty(),
            "must NOT emit A -> B rekey when A is still alive at b.md"
        );
        assert!(vt.pending_rekeys().is_empty());
        assert_eq!(vt.id_for_rel("a.md"), Some(id_b));
        assert_eq!(vt.id_for_rel("b.md"), Some(id_a));
    }

    #[test]
    fn virtual_tree_retires_deleted_ids_and_never_reuses_on_recreate() {
        let mut vt = VirtualTree::default();
        vt.sync_with_entries(vec![FolderNodeEntry {
            rel: "a.md".into(),
            is_dir: false,
            meta_id: None,
            size: 10,
            mtime: 100,
        }]);
        let id_1 = vt.id_for_rel("a.md").unwrap().to_string();

        // File is deleted.
        vt.sync_with_entries(vec![]);
        assert!(vt.id_for_rel("a.md").is_none());

        // A brand new file is created at the same path `a.md`.
        vt.sync_with_entries(vec![FolderNodeEntry {
            rel: "a.md".into(),
            is_dir: false,
            meta_id: None,
            size: 15,
            mtime: 200,
        }]);
        let id_2 = vt.id_for_rel("a.md").unwrap().to_string();
        assert_ne!(id_1, id_2, "recreated file at same path must NOT reuse deleted node's ID");
    }

    #[test]
    fn virtual_tree_move_and_replace_at_old_path_preserves_moved_identity_without_meta() {
        // Case 1: `a.md` (no meta) moves to `b.md` (no meta); new `a.md` (no meta) takes `a.md`.
        let mut vt1 = VirtualTree::default();
        vt1.sync_with_entries(vec![FolderNodeEntry {
            rel: "a.md".into(),
            is_dir: false,
            meta_id: None,
            size: 100,
            mtime: 1000,
        }]);
        let orig_id = vt1.id_for_rel("a.md").unwrap().to_string();

        let r1 = vt1.sync_with_entries(vec![
            FolderNodeEntry {
                rel: "a.md".into(),
                is_dir: false,
                meta_id: None,
                size: 250,
                mtime: 2000,
            },
            FolderNodeEntry {
                rel: "b.md".into(),
                is_dir: false,
                meta_id: None,
                size: 100,
                mtime: 1000,
            },
        ]);
        assert_eq!(vt1.id_for_rel("b.md"), Some(orig_id.as_str()));
        let new_a_id = vt1.id_for_rel("a.md").unwrap();
        assert_ne!(new_a_id, orig_id);
        assert!(r1.rekey_pairs.is_empty());

        // Case 2: `a.md` (no meta) moves to `b.md` (no meta); new `a.md` has `.meta.json` ID `B`.
        let mut vt2 = VirtualTree::default();
        vt2.sync_with_entries(vec![FolderNodeEntry {
            rel: "a.md".into(),
            is_dir: false,
            meta_id: None,
            size: 100,
            mtime: 1000,
        }]);
        let orig_id2 = vt2.id_for_rel("a.md").unwrap().to_string();
        let meta_b = "nbbbbbbbbbbbbbbbb";

        let r2 = vt2.sync_with_entries(vec![
            FolderNodeEntry {
                rel: "a.md".into(),
                is_dir: false,
                meta_id: Some(meta_b.into()),
                size: 250,
                mtime: 2000,
            },
            FolderNodeEntry {
                rel: "b.md".into(),
                is_dir: false,
                meta_id: None,
                size: 100,
                mtime: 1000,
            },
        ]);
        assert_eq!(vt2.id_for_rel("b.md"), Some(orig_id2.as_str()));
        assert_eq!(vt2.id_for_rel("a.md"), Some(meta_b));
        assert!(r2.rekey_pairs.is_empty(), "must NOT emit rekey from moved node to new file");
    }
}

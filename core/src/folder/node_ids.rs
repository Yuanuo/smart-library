//! Stable node ids stored in `.meta.json`.

use super::*;

impl FolderLibrary {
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
    pub(super) fn assign_id_for_new_file(&self, parent: &str, rel: &str) -> Result<String, String> {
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

    pub(super) fn assign_node_ids_in_dirs(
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
    pub(super) fn trashed_node_ids(&self) -> Vec<String> {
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
}

//! Directory metadata: order, dims, aliases, titles, library identity.

use super::*;

impl FolderLibrary {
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

    pub(super) fn dir_meta_own_list_field(&self, rel: &str, key: &str) -> Vec<String> {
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

    pub(super) fn set_dir_meta_list_field(&self, rel: &str, key: &str, values: &[String]) -> Result<(), String> {
        let cleaned = clean_string_list(values);
        self.update_dir_meta_entry(rel, !cleaned.is_empty(), |obj| {
            apply_string_list_to_json_obj(obj, key, &cleaned);
        })
    }

    pub(super) fn all_dir_meta_list_field(&self, key: &str) -> std::collections::BTreeMap<String, Vec<String>> {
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

    pub(super) fn update_dir_meta_entry(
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

    pub(super) fn folder_dims<'a>(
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

    pub(super) fn resolve_dir_meta<'a>(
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

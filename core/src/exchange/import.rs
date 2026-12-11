//! Package reading and import into notes.

use super::*;

pub struct Package {
    pub(super) archive: zip::ZipArchive<std::fs::File>,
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
pub(super) fn rewrite_imported_note_links(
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
pub(super) fn unique_note_title(existing: &std::collections::HashSet<String>, base: &str) -> String {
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
pub(super) fn resolve_note_conflict(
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

pub(super) fn track_import_bytes(total: &mut u64, added: usize) -> Result<(), String> {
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
pub(super) fn import_nodes(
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

//! Reader commands: volumes, chapters, markdown preview, article rendering.

use super::*;

#[derive(Serialize)]
pub struct PartDto {
    pub(crate) t: String,
    /// highlighted (a hit of the current query)
    pub(crate) hl: bool,
}

#[derive(Serialize)]
pub struct LineDto {
    pub(crate) lb: String,
    pub(crate) parts: Vec<PartDto>,
}

#[derive(Serialize)]
pub struct VolumeItemDto {
    pub(crate) idx: u16,
    pub(crate) label: String,
    pub(crate) path: String,
    pub(crate) exists: bool,
}

#[derive(Serialize)]
pub struct ChapterDto {
    pub(crate) title: String,
    pub(crate) path: String,
    /// line (CBETA `0001c18`) or paragraph (`¶3`) to jump to
    pub(crate) lb: Option<String>,
    pub(crate) depth: usize,
}

/// Resolved display title of a document/node outside the directory tree.
/// `title` is the node's own display title; `parent` is `Some(...)` when the
/// node (directly or via inheritance) has `is_chapter = on` and has a parent
/// node whose display title should accompany it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct DisplayTitle {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

impl DisplayTitle {
    pub(crate) fn pretty(&self) -> String {
        match self.parent.as_deref().filter(|p| !p.is_empty()) {
            Some(p) if !self.title.is_empty() => format!("{} - {}", p, self.title),
            Some(p) => p.to_string(),
            None => self.title.clone(),
        }
    }
}

impl AppState {
    /// Whether `is_chapter` is effectively enabled for `(l, book_id, path)`
    /// (checking the node's own `.meta.json` / `props.db` first, then inherited
    /// values from ancestor folders/notes/navigation groups).
    pub(crate) fn node_is_chapter(&self, l: &Library, book_id: Option<&str>, path: &str) -> bool {
        if l.kind == "zim" {
            return false;
        }
        let mut own_val: Option<String> = if l.kind == "folder" && l.writable {
            self.folder(l)
                .ok()
                .and_then(|f| f.dir_meta_own_dims(path).get("is_chapter").and_then(|v| v.first()).cloned())
        } else {
            None
        };
        if let Some(nid) = self.resolve_to_node_id(&l.id, book_id, path) {
            if let Ok(by_id) = self.props.get_by_id(&l.id, &nid) {
                if let Some(v) = by_id.get("is_chapter").and_then(|v| v.first()) {
                    own_val = Some(v.clone());
                }
            }
        }
        if own_val.is_none() {
            if let Ok(local_own) = self.props.get(&l.id, book_id, path) {
                if let Some(v) = local_own.get("is_chapter").and_then(|v| v.first()) {
                    own_val = Some(v.clone());
                }
            }
        }
        if let Some(v) = own_val {
            return v == "on";
        }
        let mut derived_val: Option<String> = if l.kind == "folder" {
            self.folder(l).ok().and_then(|f| {
                let m = if l.writable { f.dir_meta_inherited_dims(path) } else { f.dir_meta_dims(path) };
                m.and_then(|d| d.get("is_chapter").and_then(|v| v.first()).cloned())
            })
        } else {
            None
        };
        if book_id.is_some() || !path.is_empty() {
            if let Ok(overlay) = index_cmds::index_overlay(self, l) {
                let inherited = if l.kind == "folder" {
                    self.folder(l).ok().map(|f| f.inherited_properties(path, &overlay)).unwrap_or_default()
                } else {
                    let parents: Vec<(String, String)> = match l.kind.as_str() {
                        "cbeta" | "html" if path.starts_with("@nav/") => {
                            let mut current = "@nav".to_string();
                            let mut parts: Vec<_> = path.trim_start_matches("@nav/").split('/').collect();
                            parts.pop();
                            parts
                                .into_iter()
                                .map(|part| {
                                    current.push('/');
                                    current.push_str(part);
                                    (String::new(), current.clone())
                                })
                                .collect()
                        }
                        "cbeta" | "html" => overlay.nav_ancestors(book_id.unwrap_or(path)),
                        "notes" => self
                            .notes(l)
                            .ok()
                            .and_then(|s| s.rows().ok())
                            .and_then(|rows| rows.into_iter().find(|r| r.id.to_string() == path))
                            .map(|r| r.ancestors.into_iter().map(|id| (String::new(), id.to_string())).collect())
                            .unwrap_or_default(),
                        _ => Vec::new(),
                    };
                    overlay.merged(&parents)
                };
                if let Some(v) = inherited.get("is_chapter").and_then(|v| v.first()) {
                    derived_val = Some(v.clone());
                }
            }
        }
        derived_val.as_deref() == Some("on")
    }

    /// Resolve a leaf node's immediate parent display title when `is_chapter` is
    /// effectively enabled, or `None` otherwise. Never walks above the immediate
    /// parent; deduplicates to `None` when the immediate parent shares the leaf's title.
    pub(crate) fn chapter_parent_title(&self, l: &Library, book_id: Option<&str>, path: &str) -> Option<String> {
        if !self.node_is_chapter(l, book_id, path) {
            return None;
        }
        match l.kind.as_str() {
            "folder" => {
                if path.is_empty() {
                    return None;
                }
                let f = self.folder(l).ok()?;
                if f.abs(path).ok().is_some_and(|p| p.is_dir()) {
                    return None;
                }
                let self_title = f.display_title(path);
                let parent_rel = path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                let name = if parent_rel.is_empty() {
                    l.title.clone()
                } else {
                    f.display_title(parent_rel)
                };
                Some(name).filter(|s| !s.is_empty() && s.trim() != self_title.trim())
            }
            "notes" => {
                let store = self.notes(l).ok()?;
                let id: i64 = path.parse().ok()?;
                let self_title = store
                    .get(id)
                    .ok()
                    .flatten()
                    .map(|n| n.title)
                    .unwrap_or_default();
                let folders = store.folders_of(id).ok()?;
                folders
                    .last()
                    .cloned()
                    .or_else(|| Some(l.title.clone()))
                    .filter(|s| !s.is_empty() && s.trim() != self_title.trim())
            }
            "html" => {
                let ht = self.html_tree(l).ok()?;
                let leaf = ht.leaf(path)?;
                leaf.folders
                    .last()
                    .cloned()
                    .or_else(|| Some(l.title.clone()))
                    .filter(|s| !s.is_empty() && s.trim() != leaf.title.trim())
            }
            "cbeta" => {
                let target = book_id.unwrap_or(path);
                let self_title = self
                    .bookcase_of(l)
                    .ok()
                    .and_then(|bc| bc.book(target).map(|b| b.title.clone()))
                    .unwrap_or_default();
                let parent = navigation_nodes(self, l)
                    .ok()
                    .and_then(|nodes| find_nav_parent_title(&nodes, target, None));
                parent
                    .or_else(|| Some(l.title.clone()))
                    .filter(|s| !s.is_empty() && s.trim() != self_title.trim())
            }
            _ => None,
        }
    }

    /// Resolve a node's live display title and optional chapter parent title,
    /// falling back to `fallback_title` if the node cannot be read from source.
    pub(crate) fn resolve_display_title(
        &self,
        l: &Library,
        book_id: Option<&str>,
        path: &str,
        fallback_title: &str,
    ) -> DisplayTitle {
        let live_title = match l.kind.as_str() {
            "folder" if !path.is_empty() => self
                .folder(l)
                .ok()
                .filter(|f| f.abs(path).is_ok_and(|p| p.exists()))
                .map(|f| f.display_title(path))
                .filter(|t| !t.is_empty()),
            "notes" if !path.is_empty() => path
                .parse::<i64>()
                .ok()
                .and_then(|id| self.notes(l).ok().and_then(|s| s.get(id).ok().flatten()))
                .map(|n| n.title)
                .filter(|t| !t.is_empty()),
            _ => None,
        };
        let title = live_title.unwrap_or_else(|| fallback_title.to_string());
        let parent = self
            .chapter_parent_title(l, book_id, path)
            .filter(|p| p.trim() != title.trim());
        DisplayTitle { title, parent }
    }

    /// Resolve a document's ancestor display titles from its immediate parent up
    /// to the library root (reverse tree order, suitable for `parent ‹ ... ‹ lib`).
    /// Pass `cbeta_nav` when calling in a batch (e.g. `recent_list`) to avoid
    /// re-parsing the CBETA navigation tree on every entry.
    pub(crate) fn ancestor_titles(
        &self,
        l: &Library,
        book_id: Option<&str>,
        path: &str,
        cbeta_nav: Option<&[NodeDto]>,
    ) -> Vec<String> {
        let mut out: Vec<String> = match l.kind.as_str() {
            "folder" => {
                let mut parents = Vec::new();
                if let Ok(f) = self.folder(l) {
                    let mut cur = path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                    while !cur.is_empty() {
                        let t = f.display_title(cur);
                        if !t.is_empty() {
                            parents.push(t);
                        }
                        cur = cur.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                    }
                }
                parents
            }
            "notes" => path
                .parse::<i64>()
                .ok()
                .and_then(|id| self.notes(l).ok().and_then(|s| s.folders_of(id).ok()))
                .map(|folders| folders.into_iter().rev().filter(|s| !s.is_empty()).collect())
                .unwrap_or_default(),
            "html" => self
                .html_tree(l)
                .ok()
                .and_then(|ht| {
                    ht.leaf(path).map(|leaf| {
                        leaf.folders
                            .iter()
                            .rev()
                            .filter(|s| !s.is_empty())
                            .cloned()
                            .collect()
                    })
                })
                .unwrap_or_default(),
            "cbeta" => {
                let target = book_id.unwrap_or(path);
                let mut trail = Vec::new();
                let owned;
                let nodes = match cbeta_nav {
                    Some(cached) => Some(cached),
                    None => {
                        owned = navigation_nodes(self, l).ok();
                        owned.as_deref()
                    }
                };
                if let Some(nodes) = nodes {
                    if find_nav_ancestors(nodes, target, &mut trail) {
                        trail.reverse();
                    } else {
                        trail.clear();
                    }
                }
                trail
            }
            _ => Vec::new(),
        };
        if !l.title.is_empty() {
            out.push(l.title.clone());
        }
        out
    }
}

#[derive(Serialize)]
pub struct ReaderDto {
    pub(crate) lib: String,
    pub(crate) kind: String,
    pub(crate) node_id: String,
    pub(crate) book_id: Option<String>,
    pub(crate) title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) parent_title: Option<String>,
    pub(crate) author: String,
    pub(crate) path: String,
    pub(crate) juan: u16,
    pub(crate) label: String,
    /// CBETA: the volumes of the book; HTML: the articles of the same folder
    pub(crate) volumes: Vec<VolumeItemDto>,
    pub(crate) chapters: Vec<ChapterDto>,
    pub(crate) lines: Vec<LineDto>,
    /// structured view, hits wrapped in <mark>
    pub(crate) html: String,
    /// number of hits of the query in this document
    pub(crate) hits: usize,
    /// line of the first hit
    pub(crate) first_hit_lb: Option<String>,
    /// raw source (for editing, or read-only mindmap/whiteboard rendering)
    pub(crate) raw: Option<String>,
    /// whether this document can be edited in place
    pub(crate) writable: bool,
    /// folder libraries: file modification stamp (`<mtime_nanos>:<size>`) to detect external edits
    pub(crate) stamp: Option<String>,
    /// extensible per-document view metadata from reading history (e.g. mindmap direction)
    pub(crate) view_extra: Option<serde_json::Value>,
    /// `mindmap` / `whiteboard`, else empty
    pub(crate) content_type: String,
    pub(crate) attribution: Option<String>,
}

pub(crate) fn flatten_chapters(items: &[TocItem], depth: usize, out: &mut Vec<ChapterDto>) {
    for it in items {
        out.push(ChapterDto {
            title: it.link.text.clone(),
            path: it.link.file.clone(),
            lb: it.link.anchor.as_ref().map(|a| a.trim_start_matches('p').to_string()),
            depth,
        });
        flatten_chapters(&it.children, depth + 1, out);
    }
}

/// Hits of the query in a text: plain ranges, count, first line.
pub(crate) fn hits_of(vt: &VolumeText, query: Option<&str>, phrase: Option<bool>) -> (Vec<(usize, usize)>, usize, Option<String>) {
    match query.filter(|q| !q.trim().is_empty()) {
        Some(q) => {
            let mode = if phrase.unwrap_or(false) { MatchMode::Phrase } else { MatchMode::Loose };
            let occ = locate(vt, q, mode);
            let first = occ.first().map(|o| o.lb.clone());
            (occ.iter().map(|o| (o.from, o.to)).collect(), smart_library_core::search::match_region_count(&occ), first)
        }
        None => (Vec::new(), 0, None),
    }
}

/// The line view: the punctuated text cut into lines, hits marked.
pub(crate) fn line_view(vt: &VolumeText, ranges: &[(usize, usize)]) -> Vec<LineDto> {
    let text: Vec<char> = vt.text.chars().collect();
    let mut marks = vec![false; text.len()];
    for &(from, to) in ranges {
        let a = vt.plain_to_text[from] as usize;
        let b = vt.plain_to_text[to - 1] as usize;
        for m in &mut marks[a..=b] {
            *m = true;
        }
    }
    vt.line_spans()
        .into_iter()
        .map(|(lb, a, b)| {
            let mut parts: Vec<PartDto> = Vec::new();
            for i in a..b {
                match parts.last_mut() {
                    Some(p) if p.hl == marks[i] => p.t.push(text[i]),
                    _ => parts.push(PartDto {
                        t: text[i].to_string(),
                        hl: marks[i],
                    }),
                }
            }
            LineDto {
                lb: lb.unwrap_or("").to_string(),
                parts,
            }
        })
        .collect()
}

#[derive(Serialize)]
pub struct MarkdownPreviewDto {
    pub(crate) html: String,
    pub(crate) lines: Vec<LineDto>,
    pub(crate) hits: usize,
}

/// Render live Markdown draft text using the exact same read-only article pipeline
/// as `open_node` (paragraphs, kepan/verse structure, `attach:` images, footnotes).
#[tauri::command]
pub async fn render_markdown_preview(
    lib: String,
    markdown: String,
    query: Option<String>,
    phrase: Option<bool>,
    state: State<'_, AppState>,
) -> Result<MarkdownPreviewDto, String> {
    let l = state.library(&lib)?;
    let asset_prefix = format!("{}{}/", ASSET_PREFIX, l.id);
    let plain = notes::article(&markdown, None);
    let (ranges, hits, _) = hits_of(&plain.text, query.as_deref(), phrase);
    let a = notes::article(
        &markdown,
        Some(&RenderOptions {
            highlights: ranges.clone(),
            asset_prefix,
        }),
    );
    Ok(MarkdownPreviewDto {
        html: a.html.unwrap_or_default(),
        lines: line_view(&a.text, &ranges),
        hits,
    })
}

#[tauri::command]
pub async fn open_node(
    lib: String,
    book_id: Option<String>,
    path: Option<String>,
    node_id: Option<String>,
    query: Option<String>,
    phrase: Option<bool>,
    state: State<'_, AppState>,
) -> Result<ReaderDto, String> {
    let l = state.library(&lib)?;
    let (book_id, path) = if let Some(nid) = node_id.as_deref().filter(|s| !s.is_empty()) {
        if let Some(t) = state.resolve_from_node_id(&l.id, nid) {
            (
                t.book_id.or(book_id),
                if !t.path.is_empty() { Some(t.path) } else { path },
            )
        } else {
            // Never silently open a different file that now occupies the old path.
            let path_matches_nid = path
                .as_deref()
                .filter(|p| !p.is_empty())
                .and_then(|p| state.resolve_to_node_id(&l.id, book_id.as_deref(), p))
                .is_some_and(|cur| cur == nid);
            if !path_matches_nid {
                return Err(format!("找不到节点（{}）：文档可能已被删除或移动", nid));
            }
            (book_id, path)
        }
    } else {
        (book_id, path)
    };
    let mut dto = open_node_inner(&l, book_id, path, query, phrase, &state)?;
    // Always compute the canonical node_id from the resolved document (e.g., CBETA book -> first volume ID).
    let nid = state
        .resolve_to_node_id(&dto.lib, dto.book_id.as_deref(), &dto.path)
        .or_else(|| node_id.filter(|s| !s.is_empty()))
        .unwrap_or_default();
    if dto.view_extra.is_none() && !nid.is_empty() {
        dto.view_extra = state.history.get_extra_node(&dto.lib, &nid).ok().flatten();
    }
    dto.node_id = nid;
    Ok(dto)
}

pub(crate) fn open_node_inner(
    l: &Library,
    book_id: Option<String>,
    path: Option<String>,
    query: Option<String>,
    phrase: Option<bool>,
    state: &AppState,
) -> Result<ReaderDto, String> {
    let asset_prefix = format!("{}{}/", ASSET_PREFIX, l.id);
    let view_extra_book = book_id.clone();
    let view_extra = |p: &str| {
        state
            .resolve_to_node_id(&l.id, view_extra_book.as_deref(), p)
            .and_then(|nid| state.history.get_extra_node(&l.id, &nid).ok().flatten())
            .or_else(|| state.history.get_extra(&l.id, p).ok().flatten())
    };

    if l.kind == "zim" {
        let path = path.ok_or("没有指定文章")?;
        let z = state.zim(l)?;
        let (title, a, ranges, hits, first_hit_lb) = {
            let mut z = z.lock().unwrap();
            let i = z.entry_index(&path).ok_or("ZIM 文章不存在")?;
            let title = z.entry_title(i).ok_or("ZIM 文章不存在")?;
            let plain = z.article(i, None)?;
            let (ranges, hits, first_hit_lb) = hits_of(&plain.search_view(), query.as_deref(), phrase);
            let a = z.article(i, Some(&RenderOptions { highlights: ranges.clone(), asset_prefix }))?;
            (title, a, ranges, hits, first_hit_lb)
        };
        // Release the ZIM mutex BEFORE calling `view_extra(&path)` because
        // `view_extra -> resolve_to_node_id` locks the same ZIM mutex.
        return Ok(ReaderDto { lib: l.id.clone(), kind: l.kind.clone(), node_id: String::new(), book_id: None, title, parent_title: None, author: String::new(), path: path.clone(), juan: 0, label: String::new(), volumes: vec![],
            chapters: a.headings.iter().map(|h| ChapterDto { title: h.text.clone(), path: path.clone(), lb: Some(h.lb.clone()), depth: h.level.saturating_sub(1) as usize }).collect(),
            lines: line_view(&a.text, &ranges), html: a.html.unwrap_or_default(), hits, first_hit_lb, raw: None, writable: false, stamp: None, view_extra: view_extra(&path), content_type: String::new(), attribution: a.attribution });
    }

    if l.kind == "notes" {
        let store = state.notes(l)?;
        let path = path.ok_or("没有指定笔记")?;
        let id: i64 = path.parse().map_err(|_| format!("不是笔记：{}", path))?;
        let note = store.get(id)?.ok_or("笔记不存在")?;
        let note_stamp = notes::note_stamp(note.updated, &note.content);
        let parent_title = state.chapter_parent_title(l, None, &path);
        if note.content_type == smart_library_core::mindmap::TYPE || note.content_type == smart_library_core::whiteboard::TYPE {
            // a mind map or a whiteboard: the reader shows it with its own component
            return Ok(ReaderDto {
                lib: l.id.clone(),
                kind: l.kind.clone(),
                node_id: String::new(),
                book_id: None,
                title: note.title.clone(),
                parent_title,
                author: store.folders_of(id)?.join(" / "),
                path: path.clone(),
                juan: 0,
                label: String::new(),
                volumes: Vec::new(),
                chapters: Vec::new(),
                lines: Vec::new(),
                html: String::new(),
                hits: 0,
                first_hit_lb: None,
                raw: Some(note.content),
                writable: true,
                stamp: Some(note_stamp),
                view_extra: view_extra(&path),
                content_type: if note.content_type == smart_library_core::mindmap::TYPE { "mindmap" } else { "whiteboard" }.into(),
                attribution: None,
            });
        }
        let plain = notes::article(&note.content, None);
        let (ranges, hits, first_hit_lb) = hits_of(&plain.text, query.as_deref(), phrase);
        let a = notes::article(&note.content, Some(&RenderOptions { highlights: ranges.clone(), asset_prefix }));
        let siblings = store.children(note.parent)?;
        return Ok(ReaderDto {
            lib: l.id.clone(),
            kind: l.kind.clone(),
            node_id: String::new(),
            book_id: None,
            title: note.title.clone(),
            parent_title,
            author: store.folders_of(id)?.join(" / "),
            path: path.clone(),
            juan: 0,
            label: String::new(),
            volumes: siblings
                .iter()
                .enumerate()
                .map(|(i, s)| VolumeItemDto { idx: i as u16 + 1, label: s.title.clone(), path: s.id.to_string(), exists: true })
                .collect(),
            chapters: a
                .headings
                .iter()
                .map(|h| ChapterDto {
                    title: h.text.clone(),
                    path: path.clone(),
                    lb: Some(h.lb.clone()),
                    depth: h.level.saturating_sub(1) as usize,
                })
                .collect(),
            lines: line_view(&a.text, &ranges),
            html: a.html.unwrap_or_default(),
            hits,
            first_hit_lb,
            raw: Some(note.content),
            writable: true,
            stamp: Some(note_stamp),
            view_extra: view_extra(&path),
            content_type: String::new(),
            attribution: None,
        });
    }
    if l.kind == "folder" {
        let f = state.folder(l)?;
        let path = path.ok_or("没有指定文件")?;
        let name = path.rsplit('/').next().unwrap_or(&path);
        let file_kind = folder::EditKind::of(name);
        let edit_kind = if f.writable { file_kind } else { None };
        // an editable file: its text goes to the editor (`raw`), the stamp is kept to notice outside changes
        let (raw, stamp) = match edit_kind {
            Some(_) => {
                let (text, stamp) = f.read_edit(&path)?;
                state.stamps.lock().unwrap().insert(format!("{}|{}", l.id, path), stamp.clone());
                let raw = if edit_kind == Some(folder::EditKind::Markdown) { folder::to_editor(&text) } else { text };
                (Some(raw), Some(stamp))
            }
            None => (None, f.stamp(&path).ok()),
        };
        if matches!(file_kind, Some(folder::EditKind::MindMap) | Some(folder::EditKind::Whiteboard)) {
            let raw = match raw {
                Some(t) => Some(t),
                None => Some(f.read_raw(&path)?),
            };
            let parent_title = state.chapter_parent_title(l, None, &path);
            return Ok(ReaderDto {
                lib: l.id.clone(),
                kind: l.kind.clone(),
                node_id: String::new(),
                book_id: None,
                title: f.display_title(&path),
                parent_title,
                author: path.rsplit_once('/').map(|(d, _)| d.replace('/', " / ")).unwrap_or_default(),
                path: path.clone(),
                juan: 0,
                label: String::new(),
                volumes: Vec::new(),
                chapters: Vec::new(),
                lines: Vec::new(),
                html: String::new(),
                hits: 0,
                first_hit_lb: None,
                raw,
                writable: f.writable,
                stamp,
                view_extra: view_extra(&path),
                content_type: file_kind.unwrap().content_type().into(),
                attribution: None,
            });
        }
        let plain = f.article(&path, None)?;
        let (ranges, hits, first_hit_lb) = hits_of(&plain.text, query.as_deref(), phrase);
        let a = f.article(&path, Some(&RenderOptions { highlights: ranges.clone(), asset_prefix }))?;
        let title = f.display_title(&path);
        let parent_title = state.chapter_parent_title(l, None, &path);
        let dir = path.rsplit_once('/').map(|(d, _)| d.replace('/', " / ")).unwrap_or_default();
        return Ok(ReaderDto {
            lib: l.id.clone(),
            kind: l.kind.clone(),
            node_id: String::new(),
            book_id: None,
            title,
            parent_title,
            author: dir,
            path: path.clone(),
            juan: 0,
            label: String::new(),
            volumes: f
                .siblings(&path)
                .iter()
                .enumerate()
                .map(|(i, s)| VolumeItemDto {
                    idx: i as u16 + 1,
                    label: s.title.clone(),
                    path: s.rel.clone(),
                    exists: true,
                })
                .collect(),
            chapters: a
                .headings
                .iter()
                .map(|h| ChapterDto {
                    title: h.text.clone(),
                    path: path.clone(),
                    lb: Some(h.lb.clone()),
                    depth: h.level.saturating_sub(2) as usize,
                })
                .collect(),
            lines: line_view(&a.text, &ranges),
            html: a.html.unwrap_or_default(),
            hits,
            first_hit_lb,
            raw,
            writable: edit_kind.is_some(),
            stamp,
            view_extra: view_extra(&path),
            content_type: String::new(),
            attribution: None,
        });
    }
    let bc = state.bookcase_of(l)?;

    if l.kind == "html" {
        let t = state.html_tree(l)?;
        let path = path.ok_or("没有指定文章")?;
        let leaf = t.leaf(&path).ok_or_else(|| format!("目录里没有这篇文章：{}", path))?;
        let plain = bc.article(&path, None)?;
        let (ranges, hits, first_hit_lb) = hits_of(&plain.text, query.as_deref(), phrase);
        let a = bc.article(&path, Some(&RenderOptions { highlights: ranges.clone(), asset_prefix }))?;
        let siblings = t.siblings(&path);
        let parent_title = state.chapter_parent_title(l, None, &path);
        return Ok(ReaderDto {
            lib: l.id.clone(),
            kind: l.kind.clone(),
            node_id: String::new(),
            book_id: None,
            title: leaf.title.clone(),
            parent_title,
            author: if a.meta.authors.is_empty() {
                leaf.folders.join(" / ")
            } else {
                a.meta.authors.join("、")
            },
            path: path.clone(),
            juan: 0,
            label: String::new(),
            volumes: siblings
                .iter()
                .enumerate()
                .map(|(i, s)| VolumeItemDto {
                    idx: i as u16 + 1,
                    label: s.title.clone(),
                    path: s.path.clone(),
                    exists: true,
                })
                .collect(),
            chapters: a
                .headings
                .iter()
                .map(|h| ChapterDto {
                    title: h.text.clone(),
                    path: path.clone(),
                    lb: Some(h.lb.clone()),
                    depth: h.level.saturating_sub(2) as usize,
                })
                .collect(),
            lines: line_view(&a.text, &ranges),
            html: a.html.unwrap_or_default(),
            hits,
            first_hit_lb,
            raw: None,
            writable: false,
            stamp: None,
            view_extra: view_extra(&path),
            content_type: String::new(),
            attribution: None,
        });
    }

    let book_id = book_id.ok_or("没有指定经号")?;
    let book = bc.book(&book_id).ok_or_else(|| format!("没有这部经：{}", book_id))?;
    let vols = bc.volumes(&book_id);
    let vol = match &path {
        Some(p) => vols.iter().find(|v| &v.path == p),
        None => vols.iter().find(|v| v.exists),
    }
    .ok_or_else(|| format!("{} 没有可读的卷", book_id))?;
    let vt = bc.volume_text(&vol.path)?;
    let (ranges, hits, first_hit_lb) = hits_of(&vt, query.as_deref(), phrase);
    let lines = line_view(&vt, &ranges);
    let html = bc
        .volume_html(&vol.path, &RenderOptions { highlights: ranges, asset_prefix })?
        .html;
    let mut chapters = Vec::new();
    if let Some(toc) = bc.outline(&book_id) {
        flatten_chapters(&toc.chapters, 0, &mut chapters);
    }
    let parent_title = state.chapter_parent_title(l, Some(&book_id), &vol.path);
    Ok(ReaderDto {
        lib: l.id.clone(),
        kind: l.kind.clone(),
        node_id: String::new(),
        book_id: Some(book_id.clone()),
        title: book.title.clone(),
        parent_title,
        author: book.author_info.clone(),
        path: vol.path.clone(),
        juan: vol.idx,
        label: vol.label.clone(),
        volumes: vols
            .iter()
            .map(|v| VolumeItemDto {
                idx: v.idx,
                label: v.label.clone(),
                path: v.path.clone(),
                exists: v.exists,
            })
            .collect(),
        chapters,
        lines,
        html,
        hits,
        first_hit_lb,
        raw: None,
        writable: false,
        stamp: None,
        view_extra: view_extra(&vol.path),
        content_type: String::new(),
        attribution: None,
    })
}

#[derive(Serialize)]
pub struct RawDto {
    /// file, `<package>!/<path>`, or `library / note` for an internal note
    pub(crate) file: String,
    /// xml | html | markdown | json | text
    pub(crate) lang: String,
    pub(crate) text: String,
}

pub(crate) fn raw_lang(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "xml" => "xml",
        "html" | "htm" | "xhtml" => "html",
        "md" | "markdown" => "markdown",
        "json" => "json",
        _ => "text",
    }
}

/// The original text of a document, for the raw data window. Read-only: the
/// file as it is, without the reader's rendering.
#[tauri::command]
pub async fn raw_source(
    lib: String,
    path: Option<String>,
    book_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<RawDto, String> {
    let l = state.library(&lib)?;
    match l.kind.as_str() {
        "notes" => {
            let id: i64 = path.ok_or("没有指定笔记")?.parse().map_err(|_| "笔记编号不对")?;
            let note = state.notes(&l)?.get(id)?.ok_or("笔记不存在")?;
            let lang = match note.content_type.as_str() {
                "mindmap" | "whiteboard" => "json",
                _ => "markdown",
            };
            Ok(RawDto { file: format!("{} / {}", l.title, note.title), lang: lang.to_string(), text: note.content })
        }
        "folder" => {
            let path = path.ok_or("没有指定文件")?;
            if folder::FolderLibrary::has_hidden_segment(&path) {
                return Err("不能访问隐藏或系统文件".into());
            }
            let p = state.folder(&l)?.abs(&path)?;
            let name = path.rsplit('/').next().unwrap_or(&path);
            let ext = name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
            if smart_library_core::doctext::is_document(&ext) || !folder::is_text_file(name) {
                return Err(format!("{}：这是二进制文档，没有可显示的原始文本", name));
            }
            let bytes = std::fs::read(&p).map_err(|e| format!("{}: {}", p.display(), e))?;
            Ok(RawDto {
                file: p.display().to_string(),
                lang: raw_lang(name).to_string(),
                text: smart_library_core::text::decode_auto(&bytes),
            })
        }
        "cbeta" | "html" => {
            let bc = state.bookcase_of(&l)?;
            let path = match path {
                Some(p) => p,
                None if l.kind == "cbeta" => {
                    let book = book_id.ok_or("没有指定文档")?;
                    bc.first_existing_volume(&book).ok_or_else(|| format!("{} 没有可读的卷", book))?
                }
                None => return Err("没有指定文档".into()),
            };
            let bytes = bc.source.read(&path).ok_or_else(|| format!("{}：数据包里没有这个文件", path))?;
            Ok(RawDto {
                file: format!("{}!/{}", l.source, path),
                lang: raw_lang(&path).to_string(),
                text: smart_library_core::text::decode_auto(&bytes),
            })
        }
        "zim" => {
            let path = path.ok_or("没有指定条目")?;
            let z = state.zim(&l)?;
            let mut z = z.lock().unwrap();
            let index = z.entry_index(&path).ok_or_else(|| format!("没有这个条目：{}", path))?;
            let bytes = z.read(index)?;
            Ok(RawDto {
                file: format!("{}!/{}", l.source, path),
                lang: "html".to_string(),
                text: smart_library_core::text::decode_auto(&bytes),
            })
        }
        kind => Err(format!("这种知识库没有原始文本：{}", kind)),
    }
}

#[derive(Serialize)]
pub struct NodeIdDto {
    /// tab id: `<lib>|<node_id>` (falls back to `<lib>|<path>` if node_id unavailable)
    pub(crate) tab: String,
    pub(crate) lib: String,
    pub(crate) node_id: String,
    pub(crate) book_id: Option<String>,
    pub(crate) path: String,
    /// tab title, e.g. `妙法蓮華經 卷一`
    pub(crate) title: String,
}

#[derive(Serialize)]
pub struct ZimLinkDto {
    pub(crate) lib: Option<String>,
    pub(crate) path: Option<String>,
    pub(crate) lb: Option<String>,
    pub(crate) external_url: Option<String>,
}

#[tauri::command]
pub async fn resolve_zim_link(lib: String, path: String, href: String, state: State<'_, AppState>) -> Result<ZimLinkDto, String> {
    let l = state.library(&lib)?;
    if l.kind != "zim" { return Err("不是 ZIM 知识库".into()); }
    let (target_lib, source_path, target_href) = if let Some(url) = smart_library_core::zim::external_url(&href) {
        if let Some((wiki_id, _)) = smart_library_core::zim::wiki_url(&href) {
            let libraries = state.libraries.read().unwrap();
            let candidate = libraries.iter().find(|x| x.kind == "zim" && x.id == wiki_id)
                .or_else(|| libraries.iter().find(|x| x.kind == "zim" && x.tree == wiki_id)).cloned();
            drop(libraries);
            if let Some(target) = candidate {
                if let Ok(z) = state.zim(&target) {
                    let mut z = z.lock().unwrap();
                    let found = z.resolve_wiki_url(&href);
                    if let Ok((target_path, fragment)) = found {
                        let lb = if let Some(f) = &fragment {
                            z.entry_index(&target_path).and_then(|i| z.article(i, None).ok()).and_then(|a| a.anchors.get(f).cloned())
                        } else { None };
                        if fragment.is_none() || lb.is_some() {
                            return Ok(ZimLinkDto { lib: Some(target.id), path: Some(target_path), lb, external_url: None });
                        }
                    }
                }
            }
        }
        return Ok(ZimLinkDto { lib: None, path: None, lb: None, external_url: Some(url.to_string()) });
    } else { (l, path, href) };
    let z = state.zim(&target_lib)?;
    let mut z = z.lock().unwrap();
    let (path, fragment) = z.resolve_link(&source_path, &target_href)?;
    let lb = if let Some(fragment) = fragment {
        let i = z.entry_index(&path).ok_or("ZIM 文章不存在")?;
        let article = z.article(i, None)?;
        Some(article.anchors.get(&fragment).cloned().ok_or_else(|| format!("文章中没有找到章节：{fragment}"))?)
    } else { None };
    Ok(ZimLinkDto { lib: Some(target_lib.id), path: Some(path), lb, external_url: None })
}

pub(crate) fn open_external_url_sync(url: &str) -> Result<(), String> {
    let url = smart_library_core::zim::external_url(url).ok_or("不支持的外部链接")?;
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        let operation: Vec<u16> = std::ffi::OsStr::new("open").encode_wide().chain(Some(0)).collect();
        let target: Vec<u16> = std::ffi::OsStr::new(url.as_str()).encode_wide().chain(Some(0)).collect();
        let result = unsafe { ShellExecuteW(std::ptr::null_mut(), operation.as_ptr(), target.as_ptr(), std::ptr::null(), std::ptr::null(), 1) };
        if result as isize <= 32 { return Err("无法打开系统浏览器".into()); }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url.as_str())
            .spawn()
            .map_err(|_| "无法打开系统浏览器".to_string())?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(url.as_str())
            .spawn()
            .map_err(|_| "无法打开系统浏览器".to_string())?;
        Ok(())
    }
    #[cfg(not(any(windows, unix)))]
    { let _ = url; Err("当前系统暂不支持打开外部链接".into()) }
}

#[tauri::command]
pub async fn open_external_url(url: String) -> Result<(), String> {
    open_external_url_sync(&url)
}

#[tauri::command]
pub async fn open_in_file_manager(lib: String, rel: Option<String>, state: State<'_, AppState>) -> Result<(), String> {
    let l = state.library(&lib)?;
    if l.kind != "folder" {
        return Err("只有本地文件夹类型的知识库可以打开本地位置".into());
    }
    let f = state.folder(&l)?;
    let target = match rel.filter(|r| !r.is_empty()) {
        Some(r) => f.abs(&r)?,
        None => f.root.clone(),
    };
    if !target.exists() {
        return Err(format!("路径不存在：{}", target.display()));
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if target.is_file() {
            let escaped = target.display().to_string().replace('"', "");
            std::process::Command::new("explorer")
                .raw_arg(format!("/select,\"{}\"", escaped))
                .spawn()
                .map_err(|e| format!("无法打开资源管理器：{}", e))?;
        } else {
            std::process::Command::new("explorer")
                .arg(&target)
                .spawn()
                .map_err(|e| format!("无法打开资源管理器：{}", e))?;
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("open");
        if target.is_file() {
            cmd.arg("-R");
        }
        cmd.arg(&target)
            .spawn()
            .map_err(|e| format!("无法打开 Finder：{}", e))?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let dir = if target.is_file() { target.parent().unwrap_or(&target) } else { target.as_path() };
        std::process::Command::new("xdg-open")
            .arg(dir)
            .spawn()
            .map_err(|e| format!("无法打开文件管理器：{}", e))?;
        Ok(())
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = target;
        Err("当前系统暂不支持打开本地位置".into())
    }
}

pub(crate) fn external_context_menu_script(ai_on: bool, token: &str) -> String {
    let ai_flag = if ai_on { "true" } else { "false" };
    format!(
        r#"(function() {{
  if (window.__slExtMenuInstalled) return;
  window.__slExtMenuInstalled = true;
  const AI_ON = {ai_flag};
  const TOKEN = "{token}";
  const _enc = encodeURIComponent;
  const _stringify = JSON.stringify;
  const _createElement = document.createElement.bind(document);
  const clip = (s, n = 18) => s.length > n ? s.slice(0, n) + "…" : s;
  const pageVol = () => ({{ title: document.title || location.href, url: location.href }});
  const sendAction = (payload) => {{
    try {{
      location.href = "http://smartlib-action.localhost/?token=" + _enc(TOKEN) + "&data=" + _enc(_stringify(payload));
    }} catch (_) {{}}
  }};
  const copyStr = async (s) => {{
    try {{
      await navigator.clipboard.writeText(s);
    }} catch (_) {{
      try {{ document.execCommand("copy"); }} catch (_) {{}}
    }}
  }};

  let host = null;
  let shadow = null;
  let box = null;

  function ensureHost() {{
    if (host && document.documentElement.contains(host)) return;
    host = _createElement("div");
    host.id = "__sl_ext_ctx_host";
    host.style.cssText = "position:fixed;inset:0;z-index:2147483647;pointer-events:none;";
    shadow = host.attachShadow({{ mode: "closed" }});
    const style = _createElement("style");
    style.textContent = `
      .menu {{
        position: fixed;
        min-width: 210px;
        max-width: 320px;
        padding: 5px;
        border-radius: 8px;
        font: 13px/1.4 "Microsoft YaHei", "PingFang SC", system-ui, sans-serif;
        box-shadow: 0 8px 28px rgba(0,0,0,0.22);
        pointer-events: auto;
        user-select: none;
        background: #ffffff;
        color: #1f2328;
        border: 1px solid rgba(0,0,0,0.12);
      }}
      @media (prefers-color-scheme: dark) {{
        .menu {{
          background: #25262b;
          color: #e4e6eb;
          border-color: rgba(255,255,255,0.14);
        }}
      }}
      .item {{
        display: block;
        width: 100%;
        text-align: left;
        border: 0;
        background: transparent;
        color: inherit;
        font: inherit;
        padding: 6px 10px;
        border-radius: 5px;
        cursor: pointer;
        white-space: nowrap;
        overflow: hidden;
        text-overflow: ellipsis;
      }}
      .item:hover:not(:disabled) {{
        background: rgba(47, 117, 195, 0.14);
        color: #2f75c3;
      }}
      @media (prefers-color-scheme: dark) {{
        .item:hover:not(:disabled) {{
          background: rgba(96, 165, 250, 0.18);
          color: #60a5fa;
        }}
      }}
      .item:disabled {{
        opacity: 0.45;
        cursor: default;
      }}
      .sep {{
        height: 1px;
        margin: 4px 6px;
        background: rgba(128,128,128,0.22);
      }}
    `;
    box = _createElement("div");
    box.className = "menu";
    box.style.display = "none";
    shadow.appendChild(style);
    shadow.appendChild(box);
    (document.documentElement || document.body).appendChild(host);
  }}

  function closeMenu() {{
    if (box) box.style.display = "none";
    if (host) host.style.pointerEvents = "none";
  }}

  window.addEventListener("mousedown", (e) => {{
    if (e.target !== host) closeMenu();
  }}, true);
  window.addEventListener("keydown", (e) => {{
    if (e.key === "Escape") closeMenu();
  }}, true);
  window.addEventListener("scroll", closeMenu, true);
  window.addEventListener("blur", closeMenu);

  window.addEventListener("contextmenu", (e) => {{
    if (!e.isTrusted) return;
    e.preventDefault();
    e.stopPropagation();
    ensureHost();
    const text = (window.getSelection()?.toString() || "").trim();
    const items = [];
    if (text) {{
      const q = clip(text);
      items.push({{ label: "复制文字", action: () => copyStr(text) }});
      items.push("sep");
      items.push({{ label: "全文检索：" + q, action: () => sendAction({{ type: "search", text }}) }});
      items.push({{ label: "全文检索（精确检索）：" + q, action: () => sendAction({{ type: "phrase", text }}) }});
      items.push({{ label: "快捷检索（经名、作译者等）：" + q, action: () => sendAction({{ type: "quick", text }}) }});
      items.push({{ label: "页内查找：" + q, action: () => window.find && window.find(text, false, false, true) }});
      items.push("sep");
      items.push({{ label: "加入笔记…", action: () => sendAction({{ type: "note", text, vol: pageVol() }}) }});
      const d = new Date();
      const pad = (n) => String(n).padStart(2, "0");
      const today = `${{d.getFullYear()}}-${{pad(d.getMonth() + 1)}}-${{pad(d.getDate())}}`;
      items.push({{ label: `追加到今日记：${{today}}`, action: () => sendAction({{ type: "diary", text, vol: pageVol() }}) }});
      items.push({{ label: "追加到最近的笔记", action: () => sendAction({{ type: "note-last", text, vol: pageVol() }}) }});
      if (AI_ON) {{
        items.push("sep");
        items.push({{ label: "发给 AI 助手", action: () => sendAction({{ type: "ai-external", text, vol: pageVol(), autoSend: false }}) }});
        items.push({{ label: "AI 解释选中文字", action: () => sendAction({{ type: "ai-external", text, vol: pageVol(), prompt: "请用通俗准确的现代汉语解释以上引文，并说明其核心背景与要点。", autoSend: true }}) }});
      }}
    }} else {{
      items.push({{ label: "后退", action: () => history.back() }});
      items.push({{ label: "前进", action: () => history.forward() }});
      items.push({{ label: "刷新", action: () => location.reload() }});
      items.push("sep");
      items.push({{ label: "复制页面链接", action: () => copyStr(location.href) }});
      items.push({{ label: "在系统浏览器中打开", action: () => sendAction({{ type: "open-system-browser", url: location.href }}) }});
    }}

    box.innerHTML = "";
    for (const it of items) {{
      if (it === "sep") {{
        const s = _createElement("div");
        s.className = "sep";
        box.appendChild(s);
      }} else {{
        const b = _createElement("button");
        b.type = "button";
        b.className = "item";
        b.textContent = it.label;
        b.onclick = (ev) => {{
          if (!ev.isTrusted) return;
          ev.stopPropagation();
          closeMenu();
          it.action();
        }};
        box.appendChild(b);
      }}
    }}
    host.style.pointerEvents = "auto";
    box.style.display = "block";
    box.style.left = "0px";
    box.style.top = "0px";
    const r = box.getBoundingClientRect();
    const x = Math.max(6, Math.min(e.clientX, window.innerWidth - r.width - 8));
    const y = Math.max(6, Math.min(e.clientY, window.innerHeight - r.height - 8));
    box.style.left = x + "px";
    box.style.top = y + "px";
  }}, true);
}})();"#
    )
}

pub(crate) static EXT_WIN_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) fn next_external_token(seq: u64) -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut h1 = RandomState::new().build_hasher();
    h1.write_u64(seq);
    h1.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    let mut h2 = RandomState::new().build_hasher();
    h2.write_u64(h1.finish() ^ (std::process::id() as u64));
    format!("{:016x}{:016x}", h1.finish(), h2.finish())
}

pub(crate) fn parse_external_action_url(nav_url: &tauri::Url, expected_token: &str) -> Option<serde_json::Value> {
    if nav_url.scheme() != "http" || nav_url.host_str() != Some("smartlib-action.localhost") {
        return None;
    }
    let mut token_ok = false;
    let mut raw_data = None;
    for (k, v) in nav_url.query_pairs() {
        if k == "token" && v == expected_token && !expected_token.is_empty() {
            token_ok = true;
        } else if k == "data" {
            raw_data = Some(v.into_owned());
        }
    }
    if !token_ok {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(&raw_data?).ok()
}

pub(crate) fn external_window_nav_allowed(nav_url: &tauri::Url) -> bool {
    if smart_library_core::zim::external_url(nav_url.as_str()).is_none() {
        return false;
    }
    let Some(host) = nav_url.host_str() else {
        return false;
    };
    let h = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".localhost") {
        return false;
    }
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        match ip {
            std::net::IpAddr::V4(v4) => {
                if v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() {
                    return false;
                }
            }
            std::net::IpAddr::V6(v6) => {
                if v6.is_loopback()
                    || v6.is_unspecified()
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
                    || v6.to_ipv4_mapped().is_some_and(|v4| {
                        v4.is_loopback() || v4.is_link_local() || v4.is_unspecified()
                    })
                {
                    return false;
                }
            }
        }
    }
    true
}

pub(crate) fn is_allowed_external_action_type(kind: &str) -> bool {
    matches!(
        kind,
        "search" | "phrase" | "quick" | "note" | "diary" | "note-last" | "ai-external" | "open-system-browser"
    )
}

pub(crate) fn create_external_window(app: &AppHandle, parsed: tauri::Url, ai_on: bool) -> Result<(), String> {
    if !external_window_nav_allowed(&parsed) {
        return Err("不支持在内置窗口中打开本机或受限地址".into());
    }
    let seq = EXT_WIN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let label = format!("ext-{seq}");
    let token = next_external_token(seq);
    let expected_token = token.clone();
    let title = parsed.host_str().unwrap_or("外部链接").to_string();
    let app_for_nav = app.clone();
    let app_for_new = app.clone();
    tauri::WebviewWindowBuilder::new(app, &label, tauri::WebviewUrl::External(parsed))
        .title(&title)
        .inner_size(1100.0, 780.0)
        .min_inner_size(640.0, 480.0)
        .initialization_script(external_context_menu_script(ai_on, &token))
        .on_navigation(move |nav_url| {
            if nav_url.scheme() == "http" && nav_url.host_str() == Some("smartlib-action.localhost") {
                if let Some(payload) = parse_external_action_url(nav_url, &expected_token) {
                    let kind = payload.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if is_allowed_external_action_type(kind) {
                        if kind == "open-system-browser" {
                            if let Some(u) = payload.get("url").and_then(|v| v.as_str()) {
                                let _ = open_external_url_sync(u);
                            }
                        } else {
                            let _ = app_for_nav.emit_to("main", "popout-action", payload);
                        }
                    }
                }
                return false;
            }
            external_window_nav_allowed(nav_url)
        })
        .on_new_window(move |new_url, _features| {
            if external_window_nav_allowed(&new_url) {
                let app_handle = app_for_new.clone();
                std::thread::spawn(move || {
                    let _ = create_external_window(&app_handle, new_url, ai_on);
                });
            }
            tauri::webview::NewWindowResponse::Deny
        })
        .build()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn open_external_window(url: String, ai_on: Option<bool>, app: AppHandle) -> Result<(), String> {
    let valid = smart_library_core::zim::external_url(&url).ok_or("不支持的外部链接")?;
    let parsed = tauri::Url::parse(valid.as_str()).map_err(|e| e.to_string())?;
    create_external_window(&app, parsed, ai_on.unwrap_or(false))
}

/// Which document a request means (the first readable volume of a book when
/// `path` is absent), without reading it: the tab id is `<lib>|<node_id>`.
#[tauri::command]
pub async fn resolve_node(
    lib: String,
    book_id: Option<String>,
    path: Option<String>,
    node_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<NodeIdDto, String> {
    let l = state.library(&lib)?;
    let (book_id, path) = if let Some(nid) = node_id.as_deref().filter(|s| !s.is_empty()) {
        if let Some(t) = state.resolve_from_node_id(&l.id, nid) {
            (
                t.book_id.or(book_id),
                if !t.path.is_empty() { Some(t.path) } else { path },
            )
        } else {
            // Never silently open a different file that now occupies the old path.
            let path_matches_nid = path
                .as_deref()
                .filter(|p| !p.is_empty())
                .and_then(|p| state.resolve_to_node_id(&l.id, book_id.as_deref(), p))
                .is_some_and(|cur| cur == nid);
            if !path_matches_nid {
                return Err(format!("找不到节点（{}）：文档可能已被删除或移动", nid));
            }
            (book_id, path)
        }
    } else {
        (book_id, path)
    };
    let make_dto = |book_id: Option<String>, path: String, title: String| -> NodeIdDto {
        // Always derive canonical node_id from the resolved document (e.g. CBETA book -> first volume ID).
        let nid = state
            .resolve_to_node_id(&l.id, book_id.as_deref(), &path)
            .or_else(|| node_id.clone().filter(|s| !s.is_empty()))
            .unwrap_or_default();
        let key = if !nid.is_empty() { nid.as_str() } else { path.as_str() };
        NodeIdDto {
            tab: format!("{}|{}", l.id, key),
            lib: l.id.clone(),
            node_id: nid,
            book_id,
            path,
            title,
        }
    };
    if l.kind == "zim" {
        let path = path.ok_or("没有指定文章")?;
        let z = state.zim(&l)?;
        let mut z = z.lock().unwrap();
        let i = z.entry_index(&path).ok_or("ZIM 文章不存在")?;
        let title = z.entry_title(i).ok_or("ZIM 文章不存在")?;
        drop(z);
        return Ok(make_dto(None, path, title));
    }
    if l.kind == "notes" {
        let path = path.ok_or("没有指定笔记")?;
        let id: i64 = path.parse().map_err(|_| format!("不是笔记：{}", path))?;
        let note = state.notes(&l)?.get(id)?.ok_or("笔记不存在")?;
        return Ok(make_dto(None, path, note.title));
    }
    if l.kind == "folder" {
        let path = path.ok_or("没有指定文件")?;
        let title = state.folder(&l).map(|f| f.display_title(&path)).unwrap_or_else(|_| {
            folder::title_of(path.rsplit('/').next().unwrap_or(&path)).to_string()
        });
        return Ok(make_dto(None, path, title));
    }
    if l.kind == "html" {
        let t = state.html_tree(&l)?;
        let path = path.ok_or("没有指定文章")?;
        let leaf = t.leaf(&path).ok_or_else(|| format!("目录里没有这篇文章：{}", path))?;
        return Ok(make_dto(None, path, leaf.title.clone()));
    }
    let bc = state.bookcase_of(&l)?;
    let book_id = book_id.ok_or("没有指定经号")?;
    let book = bc.book(&book_id).ok_or_else(|| format!("没有这部经：{}", book_id))?;
    let vols = bc.volumes(&book_id);
    let vol = match &path {
        Some(p) => vols.iter().find(|v| &v.path == p),
        None => vols.iter().find(|v| v.exists),
    }
    .ok_or_else(|| format!("{} 没有可读的卷", book_id))?;
    Ok(make_dto(Some(book_id.clone()), vol.path.clone(), format!("{} {}", book.title, vol.label)))
}

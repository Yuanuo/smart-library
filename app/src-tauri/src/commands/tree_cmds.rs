//! Library tree commands.

use super::*;

#[derive(Serialize)]
pub struct NodeDto {
    pub(crate) title: String,
    /// unified library-scoped node ID
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) node_id: Option<String>,
    /// CBETA: the book the leaf points to
    pub(crate) book_id: Option<String>,
    /// CBETA: first volume of a part of a big book (`T0220a`)
    pub(crate) start: Option<String>,
    /// CBETA: the book's table of contents file inside the data package
    pub(crate) toc: Option<String>,
    /// CBETA/HTML: the navigation file this level of the tree comes from
    pub(crate) nav: Option<String>,
    /// HTML libraries: the article (only when it can be read)
    pub(crate) path: Option<String>,
    /// original link
    pub(crate) href: Option<String>,
    /// folder libraries: path below the root
    pub(crate) rel: Option<String>,
    /// folder libraries: a folder whose children are not loaded yet
    pub(crate) lazy: bool,
    /// an internal library's mind map
    pub(crate) mind: bool,
    /// an internal library's whiteboard
    pub(crate) board: bool,
    pub(crate) children: Vec<NodeDto>,
}

pub(crate) fn node_dto(
    bc: &Bookcase,
    html: Option<&HtmlTree>,
    nav_ids: Option<&smart_library_core::node_id::NavIdMap>,
    nav_file: Option<&str>,
    key_prefix: &str,
    idx: usize,
    n: &NavNode,
) -> NodeDto {
    let key = format!("{key_prefix}/{idx}");
    match n {
        NavNode::Folder { title, children } => NodeDto {
            title: title.clone(),
            node_id: nav_ids.and_then(|m| m.id_for_key(&key).map(str::to_string)),
            book_id: None,
            start: None,
            toc: None,
            nav: nav_file.map(str::to_string),
            path: None,
            href: None,
            rel: None,
            lazy: false,
            mind: false,
            board: false,
            children: children
                .iter()
                .enumerate()
                .map(|(i, c)| node_dto(bc, html, nav_ids, nav_file, &key, i, c))
                .collect(),
        },
        NavNode::Leaf { href, text, children, .. } => {
            let children = children
                .iter()
                .enumerate()
                .map(|(i, c)| node_dto(bc, html, nav_ids, nav_file, &key, i, c))
                .collect();
            if let Some(t) = html {
                let p = href.split('#').next().unwrap_or("");
                let leaf_path = t.leaf(p).map(|l| l.path.clone());
                let nid = leaf_path
                    .as_deref()
                    .map(smart_library_core::node_id::derived_html_article_id)
                    .or_else(|| nav_ids.and_then(|m| m.id_for_key(&key).map(str::to_string)));
                return NodeDto {
                    title: text.clone(),
                    node_id: nid,
                    book_id: None,
                    start: None,
                    toc: None,
                    nav: None,
                    path: leaf_path,
                    href: Some(href.clone()),
                    rel: None,
                    lazy: false,
                    mind: false,
                    board: false,
                    children,
                };
            }
            let entry = bc.resolve_leaf(href, text);
            let toc = entry
                .as_ref()
                .filter(|e| e.start.is_none())
                .and_then(|e| bc.book_source_path(&e.book_id));
            let nid = entry
                .as_ref()
                .map(|e| {
                    if let Some(st) = &e.start {
                        smart_library_core::node_id::cbeta_node_id(Some(&e.book_id), st)
                            .unwrap_or_else(|| e.book_id.clone())
                    } else {
                        e.book_id.clone()
                    }
                })
                .or_else(|| {
                    let p = href.split('#').next().unwrap_or("");
                    if !p.is_empty() && !p.starts_with("XML/") {
                        Some(smart_library_core::node_id::derived_cbeta_help_id(p))
                    } else {
                        nav_ids.and_then(|m| m.id_for_key(&key).map(str::to_string))
                    }
                });
            NodeDto {
                title: match &entry {
                    Some(e) if !e.cloned => format!("{} {}", e.book_id, e.title),
                    Some(e) => e.title.clone(),
                    None => text.clone(),
                },
                node_id: nid,
                book_id: entry.as_ref().map(|e| e.book_id.clone()),
                start: entry.as_ref().and_then(|e| e.start.clone()),
                toc,
                nav: None,
                path: None,
                href: Some(href.clone()),
                rel: None,
                lazy: false,
                mind: false,
                board: false,
                children,
            }
        }
    }
}

pub(crate) fn navigation_nodes(state: &AppState, l: &Library) -> Result<Vec<NodeDto>, String> {
    let bc = state.bookcase_of(l)?;
    let html = if l.kind == "html" { Some(state.html_tree(l)?) } else { None };
    let doc = bc.nav(&l.tree)?;
    let nav_file = bc.trees.iter().find(|t| t.id == l.tree).map(|t| t.file.clone());
    let cbeta_nav = if l.kind == "cbeta" { state.cbeta_nav_ids(l) } else { None };
    let nav_ids = html
        .as_deref()
        .map(|h| &h.nav_ids)
        .or(cbeta_nav.as_deref());
    Ok(doc
        .items
        .iter()
        .enumerate()
        .map(|(i, n)| node_dto(&bc, html.as_deref(), nav_ids, nav_file.as_deref(), "", i, n))
        .collect())
}

pub(crate) fn navigation_ancestors(nodes: &[NodeDto]) -> HashMap<String, Vec<(String, String)>> {
    let mut map = HashMap::new();
    fn walk(nodes: &[NodeDto], prefix: &str, ancestors: &mut Vec<(String, String)>, map: &mut HashMap<String, Vec<(String, String)>>) {
        for (i, n) in nodes.iter().enumerate() {
            let key = format!("{prefix}/{i}");
            if let Some(doc) = n.book_id.as_ref().or(n.path.as_ref()) {
                let keys: &mut Vec<_> = map.entry(doc.clone()).or_default();
                for ancestor in ancestors.iter() { if !keys.contains(ancestor) { keys.push(ancestor.clone()); } }
            }
            let pushed_legacy = if let Some(path) = &n.path { (String::new(), path.clone()) }
                else if let Some(book) = &n.book_id { (book.clone(), String::new()) }
                else { (String::new(), format!("@nav{key}")) };
            ancestors.push(pushed_legacy.clone());
            let mut pushed_nid = false;
            if let Some(nid) = &n.node_id {
                let nid_key = (String::new(), nid.clone());
                if nid_key != pushed_legacy {
                    ancestors.push(nid_key);
                    pushed_nid = true;
                }
            }
            walk(&n.children, &key, ancestors, map);
            if pushed_nid {
                ancestors.pop();
            }
            ancestors.pop();
        }
    }
    walk(nodes, "", &mut Vec::new(), &mut map);
    map
}

pub(crate) fn find_nav_parent_title(nodes: &[NodeDto], target: &str, parent_title: Option<&str>) -> Option<String> {
    for n in nodes {
        let matches = n.book_id.as_deref() == Some(target)
            || n.path.as_deref() == Some(target)
            || n.node_id.as_deref() == Some(target);
        if matches {
            return parent_title.map(str::to_string);
        }
        if !n.children.is_empty() {
            if let Some(found) = find_nav_parent_title(&n.children, target, Some(&n.title)) {
                return Some(found);
            }
        }
    }
    None
}

pub(crate) fn find_nav_ancestors(nodes: &[NodeDto], target: &str, trail: &mut Vec<String>) -> bool {
    for n in nodes {
        let matches = n.book_id.as_deref() == Some(target)
            || n.path.as_deref() == Some(target)
            || n.node_id.as_deref() == Some(target);
        if matches {
            return true;
        }
        if !n.children.is_empty() {
            trail.push(n.title.clone());
            if find_nav_ancestors(&n.children, target, trail) {
                return true;
            }
            trail.pop();
        }
    }
    false
}

pub(crate) fn nav_targets(state: &AppState, l: &Library, path: &str) -> Result<HashSet<String>, String> {
    let resolved_at_nav = if path.starts_with("nav_") {
        state
            .resolve_from_node_id(&l.id, path)
            .map(|t| t.path)
            .unwrap_or_else(|| path.to_string())
    } else {
        path.to_string()
    };
    let nodes = navigation_nodes(state, l)?;
    let mut list = nodes.as_slice();
    let mut selected = None;
    for part in resolved_at_nav.strip_prefix("@nav/").ok_or("目录节点 ID 无效")?.split('/') {
        let index: usize = part.parse().map_err(|_| "目录节点 ID 无效")?;
        let node = list.get(index).ok_or("目录节点不存在")?;
        selected = Some(node);
        list = &node.children;
    }
    fn gather(node: &NodeDto, kind: &str, out: &mut HashSet<String>) {
        if let Some(value) = if kind == "cbeta" { &node.book_id } else { &node.path } { out.insert(value.clone()); }
        for child in &node.children { gather(child, kind, out); }
    }
    let mut result = HashSet::new();
    gather(selected.ok_or("目录节点不存在")?, &l.kind, &mut result);
    Ok(result)
}

pub(crate) fn nav_document_targets(state: &AppState, l: &Library, document: &str) -> Result<HashSet<String>, String> {
    let nodes = navigation_nodes(state, l)?;
    fn walk(nodes: &[NodeDto], kind: &str, document: &str, inside: bool, out: &mut HashSet<String>) {
        for node in nodes {
            let id = if kind == "cbeta" { node.book_id.as_deref() } else { node.path.as_deref() };
            let included = inside || id == Some(document);
            if included { if let Some(id) = id { out.insert(id.to_string()); } }
            walk(&node.children, kind, document, included, out);
        }
    }
    let mut result = HashSet::new();
    walk(&nodes, &l.kind, document, false, &mut result);
    result.insert(document.to_string());
    Ok(result)
}

pub(crate) fn note_nodes(n: &NotesStore, parent: Option<i64>) -> Result<Vec<NodeDto>, String> {
    Ok(n.children(parent)?
        .into_iter()
        .map(|r| NodeDto {
            title: r.title,
            node_id: Some(r.id.to_string()),
            book_id: None,
            start: None,
            toc: None,
            nav: None,
            path: Some(r.id.to_string()),
            href: None,
            rel: Some(r.id.to_string()),
            lazy: r.has_children,
            mind: r.mind,
            board: r.board,
            children: Vec::new(),
        })
        .collect())
}

pub(crate) fn folder_nodes(state: &AppState, l: &Library, f: &FolderLibrary, rel: &str) -> Result<Vec<NodeDto>, String> {
    Ok(folder_entry_nodes(state, &l.id, f.children(rel)?))
}

pub(crate) fn folder_entry_nodes(state: &AppState, lib_id: &str, entries: Vec<folder::FolderEntry>) -> Vec<NodeDto> {
    entries
        .into_iter()
        .map(|e| {
            // in read-write mode a map or board shows with its own icon
            let kind = if !e.is_dir { folder::EditKind::of(&e.name) } else { None };
            let nid = state.resolve_to_node_id(lib_id, None, &e.rel);
            NodeDto {
                title: e.title,
                node_id: nid,
                book_id: None,
                start: None,
                toc: None,
                nav: None,
                path: if e.is_dir { None } else { Some(e.rel.clone()) },
                href: None,
                rel: Some(e.rel),
                lazy: e.is_dir,
                mind: kind == Some(folder::EditKind::MindMap),
                board: kind == Some(folder::EditKind::Whiteboard),
                children: Vec::new(),
            }
        })
        .collect()
}

#[derive(Serialize)]
pub struct FolderDirectoryDto {
    pub(crate) nodes: Vec<NodeDto>,
    pub(crate) excluded: Vec<folder::FolderIndexIssue>,
}

#[tauri::command]
pub async fn folder_directory(lib: String, rel: String, state: State<'_, AppState>) -> Result<FolderDirectoryDto, String> {
    let l = state.library(&lib)?;
    if l.kind != "folder" {
        return Err("只有文件夹知识库提供磁盘目录信息".into());
    }
    let (entries, excluded) = state.folder(&l)?.children_with_exclusions(&rel)?;
    Ok(FolderDirectoryDto { nodes: folder_entry_nodes(&state, &l.id, entries), excluded })
}

/// One level of a folder library, loaded when its folder is opened.
#[tauri::command]
pub async fn folder_children(lib: String, rel: String, state: State<'_, AppState>) -> Result<Vec<NodeDto>, String> {
    let l = state.library(&lib)?;
    if l.kind == "notes" {
        let parent = if rel.is_empty() { None } else { Some(rel.parse().map_err(|_| "笔记编号不对")?) };
        let n = state.notes(&l)?;
        return note_nodes(&n, parent);
    }
    let f = state.folder(&l)?;
    folder_nodes(&state, &l, &f, &rel)
}

#[tauri::command]
pub async fn tree(lib: String, state: State<'_, AppState>) -> Result<Vec<NodeDto>, String> {
    let l = state.library(&lib)?;
    if l.kind == "zim" { return Ok(Vec::new()); }
    if l.kind == "notes" {
        let n = state.notes(&l)?;
        return note_nodes(&n, None);
    }
    if l.kind == "folder" {
        let f = state.folder(&l)?;
        return folder_nodes(&state, &l, &f, "");
    }
    let bc = state.bookcase_of(&l)?;
    let nav_file = bc.trees.iter().find(|t| t.id == l.tree).map(|t| t.file.clone());
    if l.kind == "html" {
        let t = state.html_tree(&l)?;
        Ok(t.nav
            .items
            .iter()
            .enumerate()
            .map(|(i, n)| node_dto(&bc, Some(&t), Some(&t.nav_ids), nav_file.as_deref(), "", i, n))
            .collect())
    } else {
        let doc = bc.nav(&l.tree)?;
        let cbeta_nav = state.cbeta_nav_ids(&l);
        Ok(doc
            .items
            .iter()
            .enumerate()
            .map(|(i, n)| node_dto(&bc, None, cbeta_nav.as_deref(), nav_file.as_deref(), "", i, n))
            .collect())
    }
}

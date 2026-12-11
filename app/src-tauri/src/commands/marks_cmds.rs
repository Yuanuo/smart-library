//! Citation, marks and properties commands.

use super::*;

/// The place of a passage as a citation, to copy with the text: CBETA's own
/// format `(CBETA 2025.Q1, T15, no. 614, p. 269c29)`, else
/// `—— 《title》 · library · ¶3`.
#[tauri::command]
pub async fn cite_text(
    lib: String,
    path: String,
    book_id: Option<String>,
    lb: Option<String>,
    title: String,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let l = state.library(&lib)?;
    if l.kind == "cbeta" {
        let bc = state.bookcase_of(&l)?;
        let vol = path.split('/').nth(2).unwrap_or("");
        let id = book_id.unwrap_or_default();
        let split = id.find(|c: char| c.is_ascii_digit()).unwrap_or(id.len());
        let number = id[split..].trim_start_matches('0');
        let mut s = format!("(CBETA {}, {}, no. {}", bc.data_version(), vol, if number.is_empty() { "0" } else { number });
        if let Some(lb) = lb.filter(|l| l.len() > 4 && l.is_char_boundary(4)) {
            let (page, rest) = lb.split_at(4);
            s.push_str(&format!(", p. {}{}", page.trim_start_matches('0'), rest));
        }
        s.push(')');
        return Ok(s);
    }
    let dt = state.resolve_display_title(&l, book_id.as_deref(), &path, &title);
    Ok(format!("—— 《{}》 · {}{}", dt.pretty(), l.title, lb.map(|b| format!(" · {}", b)).unwrap_or_default()))
}

// ------------------------------------------------------------ marks

#[derive(Serialize)]
pub struct MarkDto {
    id: i64,
    kind: String,
    lib: String,
    /// the library's title now, else the one saved with the mark
    lib_title: String,
    /// the library is still bound (the mark can be opened)
    available: bool,
    node_id: String,
    path: String,
    book_id: Option<String>,
    lb: Option<String>,
    quote: String,
    note: String,
    doc_title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_title: Option<String>,
    author: String,
    created: i64,
    tags: Vec<String>,
}

#[derive(Serialize)]
pub struct TagCountDto {
    tag: String,
    count: i64,
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn mark_add(
    kind: String,
    lib: String,
    path: String,
    node_id: Option<String>,
    book_id: Option<String>,
    lb: Option<String>,
    quote: String,
    note: String,
    doc_title: String,
    author: String,
    tags: String,
    state: State<'_, AppState>,
) -> Result<i64, String> {
    if state.marks_degraded {
        return Err("收藏数据库未能打开，当前处于临时内存模式，已禁止写入以防重启后丢失。请重启或检查 marks.db 后再试。".into());
    }
    let lib_info = state.library(&lib)?;
    let lib_id = lib_info.id.clone();
    let resolved_nid = node_id
        .filter(|s| !s.is_empty())
        .or_else(|| state.resolve_to_node_id(&lib_id, book_id.as_deref(), &path))
        .unwrap_or_default();
    let resolved_path = if !path.is_empty() {
        path
    } else if !resolved_nid.is_empty() {
        state
            .resolve_from_node_id(&lib_id, &resolved_nid)
            .map(|t| t.path)
            .unwrap_or_default()
    } else {
        String::new()
    };
    let id = state.marks.add(
        &MarkNew {
            kind,
            lib: lib_id.clone(),
            node_id: resolved_nid,
            path: resolved_path,
            book_id,
            lb,
            quote,
            note,
            doc_title,
            lib_title: lib_info.title,
            author,
        },
        &parse_tags(&tags),
    )?;
    state.sidecar_sync(&lib_id);
    Ok(id)
}

#[tauri::command]
pub async fn mark_update(id: i64, note: Option<String>, tags: Option<String>, state: State<'_, AppState>) -> Result<(), String> {
    if state.marks_degraded {
        return Err("收藏数据库处于临时内存模式，无法保存修改。请重启或检查 marks.db 后再试。".into());
    }
    let lib = state.marks.library_of(id)?;
    state.marks.update(id, note.as_deref(), tags.map(|t| parse_tags(&t)).as_deref())?;
    if let Some(lib) = lib { state.sidecar_sync(&lib); }
    Ok(())
}

#[tauri::command]
pub async fn mark_delete(id: i64, state: State<'_, AppState>) -> Result<(), String> {
    if state.marks_degraded {
        return Err("收藏数据库处于临时内存模式，无法删除收藏。请重启或检查 marks.db 后再试。".into());
    }
    let lib = state.marks.library_of(id)?;
    state.marks.delete(id)?;
    if let Some(lib) = lib { state.sidecar_sync(&lib); }
    Ok(())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn mark_list(
    tag: Option<String>,
    text: Option<String>,
    lib: Option<String>,
    node_id: Option<String>,
    path: Option<String>,
    book_id: Option<String>,
    kinds: Option<Vec<String>>,
    limit: Option<usize>,
    state: State<'_, AppState>,
) -> Result<Vec<MarkDto>, String> {
    let libs = state.libraries.read().unwrap().clone();
    let lib_clean = lib.filter(|l| !l.is_empty()).map(|l| state.library(&l).map(|x| x.id).unwrap_or(l));
    let resolved_nid = node_id.filter(|s| !s.is_empty()).or_else(|| {
        let l = lib_clean.as_deref()?;
        let p = path.as_deref()?;
        state.resolve_to_node_id(l, book_id.as_deref(), p)
    });
    let rows = state.marks.list(
        &MarkFilter {
            tag: tag.filter(|t| !t.is_empty()),
            text: text.unwrap_or_default(),
            lib: lib_clean,
            node_id: resolved_nid,
            path,
            book_id,
            kinds: kinds.unwrap_or_default(),
        },
        limit.unwrap_or(500).clamp(1, 5000),
    )?;
    Ok(rows
        .into_iter()
        .map(|m| {
            let l = find_library(&libs, &m.lib);
            let lib_id = l.map(|l| l.id.clone()).unwrap_or_else(|| m.lib.clone());
            let nid = if !m.node_id.is_empty() {
                m.node_id.clone()
            } else {
                state
                    .resolve_to_node_id(&lib_id, m.book_id.as_deref(), &m.path)
                    .unwrap_or_default()
            };
            let live_path = if !nid.is_empty() {
                state
                    .resolve_from_node_id(&lib_id, &nid)
                    .map(|t| t.path)
                    .unwrap_or_else(|| m.path.clone())
            } else {
                m.path.clone()
            };
            let dt = l
                .map(|lib| state.resolve_display_title(lib, m.book_id.as_deref(), &live_path, &m.doc_title))
                .unwrap_or_else(|| DisplayTitle { title: m.doc_title.clone(), parent: None });
            MarkDto {
                available: l.is_some(),
                lib_title: l.map(|l| l.title.clone()).unwrap_or(m.lib_title),
                id: m.id,
                kind: m.kind,
                lib: lib_id,
                node_id: nid,
                path: live_path,
                book_id: m.book_id,
                lb: m.lb,
                quote: m.quote,
                note: m.note,
                doc_title: dt.title,
                parent_title: dt.parent,
                author: m.author,
                created: m.created,
                tags: m.tags,
            }
        })
        .collect())
}

#[tauri::command]
pub async fn mark_tags(state: State<'_, AppState>) -> Result<Vec<TagCountDto>, String> {
    Ok(state.marks.tags()?.into_iter().map(|(tag, count)| TagCountDto { tag, count }).collect())
}

// ------------------------------------------------------------ properties

#[derive(Serialize)]
pub struct PropsDto {
    /// what the user set on this node (a dimension with an empty list: set to nothing)
    pub(crate) own: Dims,
    /// what the data itself gives (before the user's properties)
    pub(crate) derived: Dims,
    pub(crate) tags: Vec<String>,
    /// other names (found by the title quick search)
    aliases: Vec<String>,
    /// a folder library node's own ID from `.meta.json` (None for other
    /// libraries, the root, and nodes that have not been given one yet)
    node_id: Option<String>,
}

/// The values the data gives a node, as facets say.
fn derived_dims(state: &AppState, l: &Library, book_id: Option<&str>, path: &str) -> Result<Dims, String> {
    use smart_library_core::library::cbeta_facets;
    let facets = match l.kind.as_str() {
        "cbeta" => match book_id {
            Some(b) => cbeta_facets(state.bookcase_of(l)?.as_ref(), b).unwrap_or_default(),
            None => Vec::new(),
        },
        "html" => {
            let t = state.html_tree(l)?;
            let bc = state.bookcase_of(l)?;
            let only: HashSet<String> = [path.to_string()].into_iter().collect();
            let (_, mut docs) = t.docs(&bc, Some(&only));
            docs.next().and_then(|d| d.ok()).map(|d| d.facets).unwrap_or_default()
        }
        "folder" => {
            let f = state.folder(l)?;
            let mut dims = Dims::new();
            let is_dir = f.abs(path).ok().is_some_and(|p| p.is_dir());
            if !is_dir && !path.is_empty() {
                let mut folders: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
                let name = folders.pop().unwrap_or("");
                let bulei: Vec<&str> = folders.into_iter().take(2).collect();
                if !bulei.is_empty() {
                    dims.insert("bulei".into(), vec![bulei.join("/")]);
                }
                let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
                if !ext.is_empty() {
                    dims.insert("kind".into(), vec![ext]);
                }
            }
            let meta_dims = if l.writable {
                f.dir_meta_inherited_dims(path)
            } else {
                f.dir_meta_dims(path)
            };
            if let Some(meta_dims) = meta_dims {
                for (k, v) in meta_dims {
                    if !v.is_empty() {
                        dims.insert(k, v);
                    }
                }
            }
            return Ok(dims);
        }
        "notes" => match path.parse::<i64>() {
            Ok(id) => {
                let mut bulei = vec!["bulei".to_string()];
                bulei.extend(state.notes(l)?.folders_of(id)?.into_iter().take(2));
                if bulei.len() > 1 { vec![bulei] } else { Vec::new() }
            }
            Err(_) => Vec::new(),
        },
        _ => Vec::new(),
    };
    Ok(props::dims_of(&facets))
}

/// The properties of a node, for the properties dialog.
#[tauri::command]
pub async fn props_get(lib: String, book_id: Option<String>, path: String, state: State<'_, AppState>) -> Result<PropsDto, String> {
    let l = state.library(&lib)?;
    let mut derived = derived_dims(&state, &l, book_id.as_deref(), &path).unwrap_or_default();
    if book_id.is_some() || !path.is_empty() {
        let overlay = index_overlay(&state, &l)?;
        let inherited = if l.kind == "folder" {
            state.folder(&l)?.inherited_properties(&path, &overlay)
        } else {
            let parents: Vec<(String, String)> = match l.kind.as_str() {
                "cbeta" | "html" if path.starts_with("@nav/") => {
                    let mut current = "@nav".to_string();
                    let mut parts: Vec<_> = path.trim_start_matches("@nav/").split('/').collect();
                    parts.pop();
                    parts.into_iter().map(|part| { current.push('/'); current.push_str(part); (String::new(), current.clone()) }).collect()
                }
                "cbeta" | "html" => overlay.nav_ancestors(book_id.as_deref().unwrap_or(&path)),
                "notes" => state.notes(&l)?.rows()?.into_iter().find(|r| r.id.to_string() == path)
                    .map(|r| r.ancestors.into_iter().map(|id| (String::new(), id.to_string())).collect()).unwrap_or_default(),
                _ => Vec::new(),
            };
            overlay.merged(&parents)
        };
        for (dim, values) in inherited {
            if props::is_dim(&dim) || dim == "index_content" || dim == "is_chapter" { derived.insert(dim, values); }
        }
    }
    let node_id = state.resolve_to_node_id(&l.id, book_id.as_deref(), &path);
    let mut own = if l.kind == "folder" && l.writable {
        state.folder(&l)?.dir_meta_own_dims(&path)
    } else {
        Dims::new()
    };
    if let Some(nid) = node_id.as_deref() {
        for (k, v) in state.props.get_by_id(&l.id, nid)? {
            own.insert(k, v);
        }
    }
    for (k, v) in state.props.get(&l.id, book_id.as_deref(), &path)? {
        own.entry(k).or_insert(v);
    }
    let tags = own
        .get("tags")
        .or_else(|| derived.get("tags"))
        .cloned()
        .unwrap_or_default();
    let mut aliases = state.folder_node_aliases(&l, book_id.as_deref(), &path);
    if aliases.is_empty() {
        if let Some(nid) = node_id.as_deref() {
            if let Ok(a) = state.props.aliases_by_id(&l.id, nid) {
                aliases = a;
            }
        }
    }
    Ok(PropsDto {
        own,
        derived,
        tags,
        aliases,
        node_id,
    })
}

/// Values a library already uses, per dimension, for the property dialog's
/// suggestions. Read from `props.db` and folder `.meta.json` only — the old
/// implementation searched the whole index for facets, which spun the CPU for
/// seconds on every dialog.
#[tauri::command]
pub async fn props_values(lib: String, state: State<'_, AppState>) -> Result<HashMap<String, Vec<String>>, String> {
    let l = state.library(&lib)?;
    let mut sets: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut add = |dims: Dims| {
        for (dim, values) in dims {
            if props::is_dim(&dim) {
                sets.entry(dim).or_default().extend(values);
            }
        }
    };
    for (_, _, dims) in state.props.all(&lib)? {
        add(dims);
    }
    if l.kind == "folder" {
        if let Ok(f) = state.folder(&l) {
            for dims in f.all_dir_meta_dims() {
                add(dims);
            }
        }
    }
    Ok(sets.into_iter().map(|(dim, values)| (dim, values.into_iter().collect())).collect())
}

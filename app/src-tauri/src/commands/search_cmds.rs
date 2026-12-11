//! Search and quick-search commands.

use super::*;

/// A node of the tree as a search range: its library and what is below it.
/// CBETA and HTML libraries list the books / articles (the front end has the
/// whole tree); folder and note libraries are loaded lazily, so only `rel`
/// (folder path / note id) comes and the files or notes are found here.
#[derive(Deserialize, Clone)]
pub struct WithinDto {
    pub(crate) lib: String,
    #[serde(default)]
    pub(crate) books: Vec<String>,
    #[serde(default)]
    pub(crate) paths: Vec<String>,
    /// the subtrees of folder / notes libraries (a folder path or a note id)
    #[serde(default)]
    pub(crate) rels: Vec<String>,
    pub(crate) rel: Option<String>,
    /// the whole library (a library root in the search range list)
    #[serde(default)]
    pub(crate) whole: bool,
}

pub(crate) fn resolve_within(state: &AppState, w: &WithinDto) -> Result<Within, String> {
    let l = state.library(&w.lib)?;
    let mut within = Within { books: w.books.clone(), paths: w.paths.clone() };
    let mut rels: Vec<&str> = w.rels.iter().map(|r| r.as_str()).collect();
    rels.extend(w.rel.as_deref());
    rels.retain(|r| !r.is_empty());
    if !rels.is_empty() {
        if l.kind == "folder" {
            let prefixes: Vec<String> = rels.iter().map(|r| format!("{}/", r)).collect();
            within.paths = state
                .folder(&l)?
                .files()
                .into_iter()
                .filter(|f| rels.contains(&f.rel.as_str()) || prefixes.iter().any(|p| f.rel.starts_with(p)))
                .map(|f| f.rel)
                .collect();
        } else if l.kind == "notes" {
            let store = state.notes(&l)?;
            let mut ids = std::collections::BTreeSet::new();
            for rel in &rels {
                let id: i64 = rel.parse().map_err(|_| "笔记编号不对")?;
                ids.extend(store.descendants(id)?);
            }
            within.paths = ids.iter().map(|i| i.to_string()).collect();
        }
    }
    Ok(within)
}

#[derive(Serialize)]
pub struct SnippetDto {
    pub(crate) lb: String,
    pub(crate) pos: usize,
    pub(crate) parts: Vec<PartDto>,
}

#[derive(Serialize)]
pub struct HitDto {
    pub(crate) lib: String,
    pub(crate) library_title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) node_id: Option<String>,
    pub(crate) book_id: Option<String>,
    pub(crate) title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) parent_title: Option<String>,
    /// `卷三` for CBETA, the folder for articles
    pub(crate) subtitle: String,
    pub(crate) path: String,
    pub(crate) score: f32,
    pub(crate) occurrences: usize,
    pub(crate) snippets: Vec<SnippetDto>,
}

#[derive(Serialize)]
pub struct FacetValueDto {
    pub(crate) name: String,
    pub(crate) count: u64,
}

#[derive(Serialize)]
pub struct FacetDto {
    /// e.g. `/bulei`
    pub(crate) root: String,
    pub(crate) label: String,
    pub(crate) values: Vec<FacetValueDto>,
}

#[derive(Serialize)]
pub struct LibCountDto {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) count: usize,
}

#[derive(Serialize, Clone)]
pub struct UpdatingLibDto {
    pub(crate) id: String,
    pub(crate) title: String,
}

#[derive(Serialize)]
pub struct SearchDto {
    /// Hit counts of indexed libraries, plus the selected library if its index is unavailable.
    pub(crate) libraries: Vec<LibCountDto>,
    pub(crate) unavailable_libraries: Vec<String>,
    /// Libraries currently rebuilding/updating their index in the background;
    /// the frontend shows a non-blocking banner and auto-refreshes when done.
    pub(crate) updating_libraries: Vec<UpdatingLibDto>,
    /// The library whose results follow, or None for a merged page.
    pub(crate) lib: Option<String>,
    pub(crate) index_unavailable: bool,
    pub(crate) kind: String,
    pub(crate) total_volumes: usize,
    pub(crate) total_books: usize,
    pub(crate) page: usize,
    pub(crate) pages: usize,
    pub(crate) millis: f64,
    pub(crate) facets: Vec<FacetDto>,
    pub(crate) hits: Vec<HitDto>,
}

/// The search range list as one range per library (`None`: the whole library).
pub(crate) fn ranges_of(state: &AppState, withins: Vec<WithinDto>) -> Result<HashMap<String, Option<Within>>, String> {
    let mut ranges: HashMap<String, Option<Within>> = HashMap::new();
    for w in withins {
        let item = if w.whole { None } else { Some(resolve_within(state, &w)?) };
        match (ranges.get_mut(&w.lib), item) {
            (Some(None), _) => {}
            (Some(slot), None) => *slot = None,
            (Some(Some(have)), Some(more)) => {
                have.books.extend(more.books);
                have.paths.extend(more.paths);
            }
            (None, item) => {
                ranges.insert(w.lib.clone(), item);
            }
        }
    }
    Ok(ranges)
}

#[derive(Serialize)]
pub struct RandomDto {
    pub(crate) lib: String,
    pub(crate) book_id: Option<String>,
    pub(crate) title: String,
    pub(crate) subtitle: String,
    pub(crate) path: String,
    pub(crate) lb: String,
    pub(crate) sentence: String,
}

pub(crate) fn random_below(n: usize) -> usize {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
    let mut x = (t ^ SEQ.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed).wrapping_mul(0x2545_F491_4F6C_DD1D)) | 1;
    for _ in 0..3 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
    }
    (x % n.max(1) as u64) as usize
}

/// A random sentence ("I'm feeling lucky"): a random document of the search
/// range (and filters of the current library), a random sentence of it.
#[tauri::command]
pub async fn random_sentence(
    lib: Option<String>,
    filters: Option<Vec<FilterDto>>,
    withins: Option<Vec<WithinDto>>,
    state: State<'_, AppState>,
) -> Result<RandomDto, String> {
    let ranges = ranges_of(&state, withins.unwrap_or_default())?;
    let mut libs = state.libraries.read().unwrap().clone();
    if !ranges.is_empty() {
        libs.retain(|l| ranges.contains_key(&l.id));
    }
    if let Some(id) = lib.as_ref().filter(|id| libs.iter().any(|l| &l.id == *id)) {
        libs.retain(|l| &l.id == id);
    }
    let filters: Vec<Filter> = filters
        .unwrap_or_default()
        .into_iter()
        .filter(|f| !f.values.is_empty() && lib.is_some())
        .map(|f| Filter { root: f.root, values: f.values })
        .collect();
    // several tries: some documents have no sentence of a good length
    for _ in 0..8 {
        let mut counts = Vec::new();
        for l in &libs {
            if let Some(idx) = state.index(&l.id) {
                let mut r = SearchRequest::new("");
                r.within = ranges.get(&l.id).cloned().flatten();
                r.filters = filters.clone();
                counts.push((l.clone(), idx.count(&r)?));
            }
        }
        let total: usize = counts.iter().map(|c| c.1).sum();
        if total == 0 {
            return Err("范围内没有可搜索的文档（需要先建立索引）".into());
        }
        let mut k = random_below(total);
        let mut chosen = None;
        for (l, n) in &counts {
            if k < *n {
                chosen = Some(l.clone());
                break;
            }
            k -= n;
        }
        let l = chosen.ok_or("没有可用的知识库")?;
        let idx = state.index(&l.id).ok_or("索引不可用")?;
        let mut req = SearchRequest::new("");
        req.within = ranges.get(&l.id).cloned().flatten();
        req.filters = filters.clone();
        req.limit = 1;
        req.offset = k;
        let r = idx.search(&req)?;
        let Some(h) = r.hits.first() else { continue };
        let vt = if is_article(&l) {
            article_of(&state, &l, &h.path, None).map(|a| a.text)
        } else {
            state.bookcase_of(&l)?.volume_text(&h.path)
        };
        let Ok(vt) = vt else { continue };
        // sentences: cut after 。？！； of the punctuated text, 8-60 chars, mostly Chinese
        let mut sentences: Vec<String> = Vec::new();
        let mut cur = String::new();
        for c in vt.text.chars() {
            if c == '\n' {
                cur.clear();
                continue;
            }
            cur.push(c);
            if "。？！；".contains(c) {
                let t = cur.trim().to_string();
                let len = t.chars().count();
                let han = t.chars().filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c)).count();
                if (8..=60).contains(&len) && han * 10 >= len * 7 {
                    sentences.push(t);
                }
                cur.clear();
            }
        }
        if sentences.is_empty() {
            continue;
        }
        let sentence = sentences[random_below(sentences.len())].clone();
        let lb = locate(&vt, &sentence, MatchMode::Phrase).first().map(|o| o.lb.clone()).unwrap_or_default();
        let subtitle = if is_article(&l) { String::new() } else { format!("卷{}", smart_library_core::bookcase::chinese_number(h.juan as u32)) };
        return Ok(RandomDto {
            lib: l.id.clone(),
            book_id: if is_article(&l) { None } else { Some(h.book.clone()) },
            title: h.title.clone(),
            subtitle,
            path: h.path.clone(),
            lb,
            sentence,
        });
    }
    Err("没有找到合适的句子，请再试一次".into())
}

/// One facet filter of the search page: one of the `values` of a dimension.
#[derive(Deserialize, Clone)]
pub struct FilterDto {
    pub(crate) root: String,
    pub(crate) values: Vec<String>,
}

/// Full-text search. `query` may be empty (everything, to browse); `filters`
/// are the ticked facet values (one of the values of every dimension);
/// `withins` the search range list: the union of its items, per library.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn search(
    query: String,
    phrase: bool,
    lib: Option<String>,
    filters: Option<Vec<FilterDto>>,
    withins: Option<Vec<WithinDto>>,
    page: Option<usize>,
    limit: Option<usize>,
    merge: Option<bool>,
    skip_dirty_sync: Option<bool>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<SearchDto, String> {
    let start = std::time::Instant::now();
    let mut req = SearchRequest::new(&query);
    req.mode = if phrase { MatchMode::Phrase } else { MatchMode::Loose };
    req.limit = limit.unwrap_or(20).clamp(1, 100);
    req.filters = filters
        .unwrap_or_default()
        .into_iter()
        .filter(|f| !f.values.is_empty())
        .map(|f| Filter { root: f.root, values: f.values })
        .collect();

    let libs = state.libraries.read().unwrap().clone();
    // Reconcile any dirty libraries before searching (unless caller explicitly opts out,
    // e.g. PropsDialog fetching autocomplete facet suggestions during continuous editing).
    let reconcile = if skip_dirty_sync.unwrap_or(false) {
        index_cmds::ReconcileOutcome::default()
    } else {
        state.reconcile_dirty_libraries(Some(&app), &libs, index_cmds::DirtySyncMode::BeforeSearch)
    };
    if reconcile.notes_synced {
        let _ = app.emit("note-index-synced", ());
    }
    let updating_libraries: Vec<UpdatingLibDto> = reconcile
        .rebuilding_libs
        .iter()
        .filter_map(|id| {
            libs.iter()
                .find(|l| &l.id == id)
                .map(|l| UpdatingLibDto {
                    id: l.id.clone(),
                    title: l.title.clone(),
                })
        })
        .collect();
    let mut indexed = Vec::new();
    let mut unavailable_libraries = Vec::new();
    for l in &libs {
        if let Some(idx) = state.index(&l.id) {
            indexed.push((l, idx));
        } else {
            unavailable_libraries.push(l.title.clone());
        }
    }
    if indexed.is_empty() {
        return Err("还没有可搜索的知识库：请先为知识库建立索引".into());
    }
    // Each indexed library has its own range. Libraries without a range are searched in full.
    let mut withins = withins.unwrap_or_default();
    withins.retain(|w| indexed.iter().any(|(lib, _)| lib.id == w.lib));
    let mut ranges = ranges_of(&state, withins)?;
    // Counts per library ignore attribute filters (those belong to the displayed library).
    let mut counts = Vec::new();
    for (l, idx) in &indexed {
        let mut r = SearchRequest::new(&query);
        r.mode = req.mode;
        r.within = ranges.get(&l.id).cloned().flatten();
        counts.push(LibCountDto {
            id: l.id.clone(),
            title: l.title.clone(),
            count: idx.count(&r)?,
        });
    }
    let page = page.unwrap_or(1).max(1);
    if let Some(requested) = lib.as_ref().filter(|id| merge == Some(false) && !counts.iter().any(|count| &count.id == *id)) {
        if let Some(library) = libs.iter().find(|item| &item.id == requested) {
            counts.push(LibCountDto { id: library.id.clone(), title: library.title.clone(), count: 0 });
            return Ok(SearchDto {
                libraries: counts,
                unavailable_libraries,
                updating_libraries,
                lib: Some(library.id.clone()),
                index_unavailable: true,
                kind: library.kind.clone(),
                total_volumes: 0,
                total_books: 0,
                page: 1,
                pages: 0,
                millis: start.elapsed().as_secs_f64() * 1000.0,
                facets: Vec::new(),
                hits: Vec::new(),
            });
        }
    }
    let merge_results = match (merge, lib.as_ref()) {
        (Some(true), None) => req.filters.is_empty(),
        (Some(false), Some(id)) => !libs.iter().any(|library| &library.id == id),
        _ => false,
    };
    if merge_results && counts.len() > 1 {
        let sizes: Vec<_> = counts.iter().map(|library| library.count).collect();
        let total_volumes = sizes.iter().sum::<usize>();
        let pages = total_volumes.div_ceil(req.limit);
        let page = page.min(pages.max(1));
        let slots = merged_search_slots(&sizes, (page - 1) * req.limit, req.limit);
        let mut slices = vec![None; indexed.len()];
        for &(source, rank) in &slots {
            slices[source].get_or_insert(rank..rank).end = rank + 1;
        }
        let mut by_library = Vec::with_capacity(indexed.len());
        for ((library, index), slice) in indexed.iter().zip(slices) {
            let mut hits = Vec::new();
            if let Some(slice) = slice {
                let mut request = SearchRequest::new(&query);
                request.mode = req.mode;
                request.within = ranges.remove(&library.id).flatten();
                request.offset = slice.start;
                request.limit = slice.len();
                hits = search_hit_dtos(&state, library, &request, &index.top_hits(&request)?)?;
            }
            by_library.push(hits.into_iter());
        }
        let hits = slots.into_iter().filter_map(|(source, _)| by_library[source].next()).collect();
        return Ok(SearchDto {
            libraries: counts,
            unavailable_libraries,
            updating_libraries,
            lib: None,
            index_unavailable: false,
            kind: String::new(),
            total_volumes,
            total_books: 0,
            page,
            pages,
            millis: start.elapsed().as_secs_f64() * 1000.0,
            facets: Vec::new(),
            hits,
        });
    }
    // the asked library, else the first one with hits
    let selected = lib.as_ref()
        .filter(|id| counts.iter().any(|c| &c.id == *id))
        .cloned()
        .or_else(|| counts.iter().find(|c| c.count > 0).map(|c| c.id.clone()))
        .unwrap_or_else(|| counts[0].id.clone());
    if lib.is_some_and(|id| id != selected) {
        req.filters.clear();
    }
    req.within = ranges.remove(&selected).flatten();
    let (l, idx) = indexed.iter().find(|(l, _)| l.id == selected).ok_or("索引不可用")?;
    req.offset = (page - 1) * req.limit;
    let r = idx.search(&req)?;
    let hits = search_hit_dtos(&state, l, &req, &r.hits)?;
    let facets = r
        .facets
        .iter()
        .map(|f| FacetDto {
            root: f.root.clone(),
            label: facet_label(&f.root).to_string(),
            values: f
                .values
                .iter()
                .map(|(n, c)| FacetValueDto {
                    name: n.clone(),
                    count: *c,
                })
                .collect(),
        })
        .collect();
    Ok(SearchDto {
        libraries: counts,
        unavailable_libraries,
        updating_libraries,
        lib: Some(selected),
        index_unavailable: false,
        kind: l.kind.clone(),
        total_volumes: r.total_volumes,
        total_books: r.total_books,
        page,
        pages: r.total_volumes.div_ceil(req.limit),
        millis: start.elapsed().as_secs_f64() * 1000.0,
        facets,
        hits,
    })
}

/// Interleave equal ranks in library order. Skip complete rounds before the page
/// using hit counts, so no earlier pages have to be fetched from any index.
pub(crate) fn merged_search_slots(sizes: &[usize], offset: usize, limit: usize) -> Vec<(usize, usize)> {
    let before = |rank| sizes.iter().map(|&size| size.min(rank)).sum::<usize>();
    let max_rank = sizes.iter().copied().max().unwrap_or(0);
    let (mut lo, mut hi) = (0, max_rank);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if before(mid) <= offset {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut skip = offset - before(lo);
    let mut slots = Vec::new();
    for rank in lo..max_rank {
        for (source, _) in sizes.iter().enumerate().filter(|(_, size)| **size > rank) {
            if skip > 0 {
                skip -= 1;
            } else {
                slots.push((source, rank));
                if slots.len() == limit {
                    return slots;
                }
            }
        }
    }
    slots
}

#[cfg(test)]
mod merged_search_tests {
    use super::merged_search_slots;

    #[test]
    fn pages_interleave_ranked_hits_across_uneven_libraries() {
        let sizes = [4, 0, 2, 1];
        assert_eq!(merged_search_slots(&sizes, 0, 2), [(0, 0), (2, 0)]);
        assert_eq!(merged_search_slots(&sizes, 2, 2), [(3, 0), (0, 1)]);
        assert_eq!(merged_search_slots(&sizes, 4, 2), [(2, 1), (0, 2)]);
        assert_eq!(merged_search_slots(&sizes, 6, 2), [(0, 3)]);
        assert!(merged_search_slots(&sizes, 7, 2).is_empty());
    }
}

pub(crate) fn search_hit_dtos(state: &AppState, l: &Library, req: &SearchRequest, ranked: &[Hit]) -> Result<Vec<HitDto>, String> {
    let html = if l.kind == "html" && !ranked.is_empty() { Some(state.html_tree(l)?) } else { None };
    let browsing = req.query.trim().is_empty();
    let mut hits = Vec::with_capacity(ranked.len());
    for h in ranked {
        let text = if browsing {
            Err(String::new())
        } else if is_article(l) {
            article_of(state, l, &h.path, None).map(|a| a.search_view())
        } else {
            state.bookcase_of(l)?.volume_text(&h.path)
        };
        let (occurrences, sn) = match text {
            _ if browsing => (0, Vec::new()), // no words to show
            Ok(vt) => {
                let occ = locate(&vt, &req.query, req.mode);
                let sn = snippets(&vt, &occ, 24, 3)
                    .into_iter()
                    .map(|s| SnippetDto {
                        lb: s.lb,
                        pos: s.pos,
                        parts: s.parts.into_iter().map(|(t, hl)| PartDto { t, hl }).collect(),
                    })
                    .collect();
                (smart_library_core::search::match_region_count(&occ), sn)
            }
            Err(_) => (0, Vec::new()), // listed but unreadable: shown without snippets
        };
        let subtitle = match &html {
            Some(t) => t.leaf(&h.path).map(|x| x.folders.join(" / ")).unwrap_or_default(),
            None if l.kind == "notes" => h
                .path
                .parse::<i64>()
                .ok()
                .and_then(|id| state.notes(l).ok()?.folders_of(id).ok())
                .map(|f| f.join(" / "))
                .unwrap_or_default(),
            None if l.kind == "zim" => String::new(),
            None if l.kind == "folder" => h.path.rsplit_once('/').map(|(d, _)| d.replace('/', " / ")).unwrap_or_default(),
            None => format!("卷{}", smart_library_core::bookcase::chinese_number(h.juan as u32)),
        };
        let book_id = if is_article(l) { None } else { Some(h.book.clone()) };
        let dt = state.resolve_display_title(l, book_id.as_deref(), &h.path, &h.title);
        let node_id = state.resolve_to_node_id(&l.id, book_id.as_deref(), &h.path);
        hits.push(HitDto {
            lib: l.id.clone(),
            library_title: l.title.clone(),
            node_id,
            book_id,
            title: dt.title,
            parent_title: dt.parent,
            subtitle,
            path: h.path.clone(),
            score: h.score,
            occurrences,
            snippets: sn,
        });
    }
    Ok(hits)
}

// ------------------------------------------------------------ quick search

#[derive(Serialize)]
pub struct QuickItemDto {
    pub(crate) lib: String,
    /// `book`, `chapter`, `juan`, `article`; `cite` for a CBETA citation
    /// found in the query, `cite_missing` when it leads nowhere
    pub(crate) kind: &'static str,
    pub(crate) title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) parent_title: Option<String>,
    /// the book of a chapter or juan, the folders of an article
    pub(crate) context: String,
    pub(crate) author: String,
    pub(crate) book_id: Option<String>,
    pub(crate) path: Option<String>,
    pub(crate) lb: Option<String>,
    /// citations: the quoted passage, highlighted when the volume opens
    pub(crate) quote: Option<String>,
}

#[derive(Serialize)]
pub struct QuickDto {
    /// matches in every library (also those not shown)
    pub(crate) libraries: Vec<LibCountDto>,
    pub(crate) total: usize,
    pub(crate) max_limit: usize,
    pub(crate) millis: f64,
    pub(crate) items: Vec<QuickItemDto>,
    /// large ZIM libraries whose disk title index is not ready yet
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) building: Vec<String>,
}

/// Title quick search (design-spec 8.7) in one library or, without `lib`, in
/// all of them (merged by match quality, then library order).
#[tauri::command]
pub async fn quick_search(
    query: String,
    lib: Option<String>,
    limit: Option<usize>,
    quote: Option<String>,
    within: Option<WithinDto>,
    pinyin: Option<bool>,
    state: State<'_, AppState>,
) -> Result<QuickDto, String> {
    let start = std::time::Instant::now();
    let limit = limit.unwrap_or(200).clamp(1, 5000);
    let use_pinyin = pinyin.unwrap_or(false);
    // `#...`: a command to go to a CBETA book, juan or line, nothing else
    let command = query.trim_start().starts_with('#');
    let words = query_words(&query);
    let libs = state.libraries.read().unwrap().clone();
    let within = match &within {
        Some(w) => Some((w.lib.clone(), resolve_within(&state, w)?)),
        None => None,
    };
    // When scoped to a single library via `within`, only load that library's
    // titles instead of preparing every library first.
    let target_libs: Vec<Library> = match &within {
        Some((wl, _)) => libs.iter().filter(|l| &l.id == wl).cloned().collect(),
        None => libs.clone(),
    };
    let (indexes, building) = titles_of(&state, &target_libs);
    let mut counts = Vec::new();
    enum QuickHit {
        Mem(usize),
        DiskZim { path: String, title: String },
    }
    let mut all: Vec<(smart_library_core::titles::Rank, usize, usize, QuickHit)> = Vec::new();
    let mut extra_total: usize = 0;
    for (n, (l, src)) in indexes.iter().enumerate() {
        match src {
            TitleSource::Mem(t) => {
                let mut m = if command { Vec::new() } else { t.search_with_pinyin(&words, use_pinyin) };
                if let Some((wl, w)) = &within {
                    if &l.id != wl {
                        m.clear();
                    } else {
                        let books: HashSet<&str> = w.books.iter().map(|s| s.as_str()).collect();
                        let paths: HashSet<&str> = w.paths.iter().map(|s| s.as_str()).collect();
                        m.retain(|(_, i)| {
                            let e = &t.entries[*i];
                            t.book_id(e).is_some_and(|b| books.contains(b)) || e.path.as_deref().is_some_and(|p| paths.contains(p))
                        });
                    }
                }
                counts.push(LibCountDto {
                    id: l.id.clone(),
                    title: l.title.clone(),
                    count: m.len(),
                });
                if lib.as_deref().is_none_or(|id| id == l.id) {
                    all.extend(m.into_iter().map(|(r, i)| (r, n, i, QuickHit::Mem(i))));
                }
            }
            TitleSource::DiskZim(store) => {
                let excluded = within.as_ref().is_some_and(|(wl, _)| &l.id != wl);
                let (cnt, mut m) = if command || excluded {
                    (0, Vec::new())
                } else {
                    let aliases = state.library_aliases(l);
                    store.search_with_pinyin(&words, &aliases, limit, use_pinyin)
                };
                if let Some((wl, w)) = &within {
                    if &l.id == wl {
                        let paths: HashSet<&str> = w.paths.iter().map(|s| s.as_str()).collect();
                        m.retain(|(_, p, _)| paths.contains(p.as_str()));
                    }
                }
                counts.push(LibCountDto {
                    id: l.id.clone(),
                    title: l.title.clone(),
                    count: if within.is_some() { m.len() } else { cnt },
                });
                if lib.as_deref().is_none_or(|id| id == l.id) {
                    if within.is_none() {
                        extra_total += cnt.saturating_sub(m.len());
                    }
                    all.extend(
                        m.into_iter()
                            .enumerate()
                            .map(|(ord, (r, path, title))| (r, n, ord, QuickHit::DiskZim { path, title })),
                    );
                }
            }
        }
    }
    // a `#` command, or a pasted CBETA citation `(CBETA 2025.Q1, T15, no.
    // 614, p. 269c29)`: its passage first, whatever library tab is chosen
    let mut cites = Vec::new();
    let citations = if command {
        let mut c: Vec<_> = parse_command(&query).into_iter().collect();
        if let Some(c) = c.first_mut() {
            c.quote = quote.filter(|q| !q.trim().is_empty());
        }
        c
    } else {
        parse_citations(&query)
    };
    if !citations.is_empty() {
        let cbeta = libs.iter().find(|l| l.kind == "cbeta");
        for c in citations {
            let target = cbeta.and_then(|l| state.bookcase_of(l).ok()).and_then(|bc| bc.resolve_citation(&c));
            cites.push(match (cbeta, target) {
                (Some(l), Some(t)) => QuickItemDto {
                    lib: l.id.clone(),
                    kind: "cite",
                    title: format!("{} {} {}", t.book_id, t.title, t.label).trim_end().to_string(),
                    parent_title: None,
                    context: c.text.clone(),
                    author: String::new(),
                    book_id: Some(t.book_id),
                    path: t.path,
                    lb: t.lb,
                    quote: c.quote.clone(),
                },
                _ => QuickItemDto {
                    lib: cbeta.map(|l| l.id.clone()).unwrap_or_default(),
                    kind: "cite_missing",
                    title: if cbeta.is_some() { "没有找到这部经、卷或行".into() } else { "没有绑定 CBETA，无法定位".into() },
                    parent_title: None,
                    context: c.text.clone(),
                    author: String::new(),
                    book_id: None,
                    path: None,
                    lb: None,
                    quote: None,
                },
            });
        }
    }
    let matched = all.len();
    let total = matched + extra_total;
    let items = if limit < matched {
        all.select_nth_unstable_by(limit, |a, b| (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)));
        &mut all[..limit]
    } else {
        &mut all[..]
    };
    items.sort_unstable_by_key(|a| (a.0, a.1, a.2));
    let items = items
        .iter()
        .map(|(_, n, _, hit)| {
            let (l, src) = &indexes[*n];
            match (src, hit) {
                (TitleSource::Mem(t), QuickHit::Mem(i)) => {
                    let e = &t.entries[*i];
                    let kind = e.kind.as_str();
                    let parent_title = if kind != "folder" {
                        e.path
                            .as_deref()
                            .and_then(|p| state.chapter_parent_title(l, t.book_id(e), p))
                    } else {
                        None
                    };
                    QuickItemDto {
                        lib: l.id.clone(),
                        kind,
                        title: e.title.clone(),
                        parent_title,
                        context: t.context(e).to_string(),
                        author: t.author(e).to_string(),
                        book_id: t.book_id(e).map(|s| s.to_string()),
                        path: e.path.clone(),
                        lb: e.lb.clone(),
                        quote: None,
                    }
                }
                (_, QuickHit::DiskZim { path, title }) => QuickItemDto {
                    lib: l.id.clone(),
                    kind: "article",
                    title: title.clone(),
                    parent_title: None,
                    context: l.title.clone(),
                    author: String::new(),
                    book_id: None,
                    path: Some(path.clone()),
                    lb: None,
                    quote: None,
                },
                _ => unreachable!(),
            }
        })
        .collect::<Vec<_>>();
    let total = total + cites.len();
    let items = cites.into_iter().chain(items).collect();
    Ok(QuickDto {
        libraries: counts,
        total,
        max_limit: 5000,
        millis: start.elapsed().as_secs_f64() * 1000.0,
        items,
        building,
    })
}

#[derive(Serialize)]
pub struct PastedCiteDto {
    /// `#T15, no. 614, p. 269c29`
    pub(crate) command: String,
    pub(crate) quote: Option<String>,
}

/// Pasted text with a CBETA citation: the `#` command it means and its quote.
#[tauri::command]
pub async fn citation_command(text: String) -> Result<Option<PastedCiteDto>, String> {
    Ok(parse_citations(&text).into_iter().next().map(|c| PastedCiteDto {
        command: c.command(),
        quote: c.quote,
    }))
}

pub(crate) enum TitleSource {
    Mem(Arc<TitleIndex>),
    DiskZim(Arc<smart_library_core::zim_titles::ZimTitleStore>),
}

/// The title lists of the libraries that can be read, built in parallel
/// the first time (a library that cannot be opened is left out).
/// Large ZIM libraries are never built synchronously here so quick search stays
/// responsive and never races with `prepare_titles`; unready large ZIM IDs are
/// returned in the second tuple element.
pub(crate) fn titles_of(state: &AppState, libs: &[Library]) -> (Vec<(Library, TitleSource)>, Vec<String>) {
    enum LoadResult {
        Ready(TitleSource),
        Building,
        Unavailable,
    }
    std::thread::scope(|s| {
        let jobs: Vec<_> = libs
            .iter()
            .map(|l| {
                s.spawn(move || {
                    if state.is_large_zim_lib(l) {
                        match state.zim_title_store_if_ready(l) {
                            Some(store) => LoadResult::Ready(TitleSource::DiskZim(store)),
                            None => LoadResult::Building,
                        }
                    } else {
                        match state.titles(l) {
                            Ok(t) => LoadResult::Ready(TitleSource::Mem(t)),
                            Err(_) => LoadResult::Unavailable,
                        }
                    }
                })
            })
            .collect();
        let mut ready = Vec::new();
        let mut building = Vec::new();
        for (l, j) in libs.iter().zip(jobs) {
            match j.join().unwrap_or(LoadResult::Unavailable) {
                LoadResult::Ready(t) => ready.push((l.clone(), t)),
                LoadResult::Building => building.push(l.id.clone()),
                LoadResult::Unavailable => {}
            }
        }
        (ready, building)
    })
}

#[tauri::command]
pub fn to_pinyin(text: String) -> String {
    smart_library_core::pinyin::to_pinyin(&text)
}

#[tauri::command]
pub fn pinyin_convert(text: String) -> smart_library_core::pinyin::PinyinResult {
    smart_library_core::pinyin::convert(&text)
}

#[tauri::command]
pub async fn pinyin_text(state: State<'_, AppState>) -> Result<String, String> {
    Ok(std::fs::read_to_string(state.config_dir.join("pinyin.txt")).unwrap_or_default())
}

#[tauri::command]
pub async fn set_pinyin_text(text: String, state: State<'_, AppState>) -> Result<usize, String> {
    std::fs::create_dir_all(&state.config_dir).map_err(|e| e.to_string())?;
    let path = state.config_dir.join("pinyin.txt");
    if text.trim().is_empty() {
        let _ = std::fs::remove_file(&path);
    } else {
        std::fs::write(&path, &text).map_err(|e| e.to_string())?;
    }
    let n = smart_library_core::pinyin::set_user(&text);
    for t in state.titles.read().unwrap().values() {
        t.invalidate_pinyin();
    }
    Ok(n)
}

#[derive(Serialize, Clone)]
pub(crate) struct TitlesProgressDto {
    pub(crate) lib: String,
    pub(crate) done: usize,
    pub(crate) total: usize,
}

#[derive(Serialize, Clone)]
pub(crate) struct TitlesDoneDto {
    pub(crate) lib: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

pub(crate) struct TitlesBuildingGuard<'a> {
    pub(crate) set: &'a Mutex<HashSet<String>>,
    pub(crate) id: String,
}

impl Drop for TitlesBuildingGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.set.lock() {
            guard.remove(&self.id);
        }
    }
}

/// Build the title lists in the background, so that the first quick search
/// does not wait. A big ZIM takes a while to open; the library's node in the
/// tree shows `titles-progress` until `titles-done` arrives.
#[tauri::command]
pub async fn prepare_titles(app: AppHandle) -> Result<(), String> {
    std::thread::spawn(move || {
        let state = app.state::<AppState>();
        let libs = state.libraries.read().unwrap().clone();
        let st: &AppState = &state;
        std::thread::scope(|s| {
            for l in &libs {
                let app = app.clone();
                s.spawn(move || {
                    if st.is_large_zim_lib(l) {
                        if st.zim_title_store_if_ready(l).is_some() {
                            return;
                        }
                        if !st.titles_building.lock().unwrap().insert(l.id.clone()) {
                            return;
                        }
                        let _guard = TitlesBuildingGuard {
                            set: &st.titles_building,
                            id: l.id.clone(),
                        };
                        let emit = |done: usize, total: usize| {
                            let _ = app.emit("titles-progress", TitlesProgressDto { lib: l.id.clone(), done, total });
                        };
                        emit(0, 0);
                        let err = st.zim_title_store_with(l, Some(&emit)).err();
                        if let Some(ref e) = err {
                            eprintln!("prepare_titles failed for large ZIM {}: {}", l.id, e);
                        }
                        drop(_guard);
                        let _ = app.emit("titles-done", TitlesDoneDto { lib: l.id.clone(), error: err });
                        return;
                    }
                    if st.titles.read().unwrap().contains_key(&l.id) {
                        return;
                    }
                    if !st.titles_building.lock().unwrap().insert(l.id.clone()) {
                        return; // another prepare_titles is building this one
                    }
                    let _guard = TitlesBuildingGuard {
                        set: &st.titles_building,
                        id: l.id.clone(),
                    };
                    let emit = |done: usize, total: usize| {
                        let _ = app.emit("titles-progress", TitlesProgressDto { lib: l.id.clone(), done, total });
                    };
                    emit(0, 0);
                    let err = st.titles_with(l, Some(&emit)).err();
                    if let Some(ref e) = err {
                        eprintln!("prepare_titles failed for {}: {}", l.id, e);
                    }
                    drop(_guard);
                    let _ = app.emit("titles-done", TitlesDoneDto { lib: l.id.clone(), error: err });
                });
            }
        });
    });
    Ok(())
}

#[derive(Serialize)]
pub struct BookRefTargetDto {
    pub lib: String,
    pub lib_title: String,
    pub is_current_lib: bool,
    pub kind: &'static str,
    pub title: String,
    pub context: String,
    pub author: String,
    pub book_id: Option<String>,
    pub path: Option<String>,
    pub folder_path: Option<String>,
    pub lb: Option<String>,
    pub is_alias: bool,
}

#[derive(Serialize)]
pub struct ResolveBookRefsDto {
    pub version: u64,
    pub pending: bool,
    pub matches: HashMap<String, Vec<BookRefTargetDto>>,
}

/// Resolve book titles mentioned inside an opened read-only document against
/// already-loaded title indexes (current library first, then other libraries,
/// script-folded via `TitleIndex::exact_matches`). Never blocks on large
/// libraries still building in `prepare_titles`; sets `pending = true` so the
/// reader can refresh once `titles-done` arrives.
#[tauri::command]
pub async fn resolve_book_refs(
    lib: String,
    path: Option<String>,
    book_id: Option<String>,
    titles: Vec<String>,
    state: State<'_, AppState>,
) -> Result<ResolveBookRefsDto, String> {
    let libs = state.libraries.read().unwrap().clone();
    let mut ready: Vec<(Library, TitleSource)> = Vec::with_capacity(libs.len());
    let mut pending = false;

    for l in &libs {
        if state.is_large_zim_lib(l) {
            if let Some(store) = state.zim_title_store_if_ready(l) {
                ready.push((l.clone(), TitleSource::DiskZim(store)));
                continue;
            }
            pending = true;
            continue;
        }
        if let Some(t) = state.titles.read().unwrap().get(&l.id).cloned() {
            ready.push((l.clone(), TitleSource::Mem(t)));
            continue;
        }
        let is_building = state.titles_building.lock().unwrap().contains(&l.id);
        let is_fast = matches!(l.kind.as_str(), "notes" | "folder") || l.id == lib;
        if !is_building && is_fast {
            if let Ok(t) = state.titles(l) {
                ready.push((l.clone(), TitleSource::Mem(t)));
                continue;
            }
        }
        pending = true;
    }

    let version = state.titles_version.load(Ordering::Relaxed);
    let mut matches: HashMap<String, Vec<BookRefTargetDto>> = HashMap::new();
    let mut seen_queries: HashSet<String> = HashSet::new();

    for raw in titles {
        let trimmed = raw.trim();
        if trimmed.is_empty() || !seen_queries.insert(trimmed.to_string()) {
            continue;
        }
        // (is_other_lib, is_folder, is_alias, lib_order, entry_order, dto)
        let mut hits: Vec<(u8, u8, u8, usize, usize, BookRefTargetDto)> = Vec::new();
        let mut seen_targets: HashSet<(String, Option<String>, Option<String>)> = HashSet::new();

        for (lib_order, (l, src)) in ready.iter().enumerate() {
            let is_current_lib = l.id == lib;
            let idx = match src {
                TitleSource::Mem(t) => t,
                TitleSource::DiskZim(store) => {
                    for (entry_order, (target_path, target_title)) in store.exact_matches(trimmed).into_iter().enumerate() {
                        if is_current_lib && path.as_deref() == Some(target_path.as_str()) {
                            continue;
                        }
                        let dedup_key = (l.id.clone(), None, Some(target_path.clone()));
                        if !seen_targets.insert(dedup_key) {
                            continue;
                        }
                        hits.push((
                            if is_current_lib { 0 } else { 1 },
                            0,
                            0,
                            lib_order,
                            entry_order,
                            BookRefTargetDto {
                                lib: l.id.clone(),
                                lib_title: l.title.clone(),
                                is_current_lib,
                                kind: "article",
                                title: target_title,
                                context: l.title.clone(),
                                author: String::new(),
                                book_id: None,
                                path: Some(target_path),
                                folder_path: None,
                                lb: None,
                                is_alias: false,
                            },
                        ));
                    }
                    continue;
                }
            };
            let raw_hits = idx.exact_matches(trimmed);

            // Collect matched article paths in this library first so a book folder that
            // already has a matched document directly inside it is not shown twice.
            let matched_article_paths: Vec<&str> = raw_hits
                .iter()
                .filter_map(|&(entry_idx, _)| {
                    let e = &idx.entries[entry_idx];
                    (e.kind == smart_library_core::titles::TitleKind::Article)
                        .then_some(e.path.as_deref())
                        .flatten()
                })
                .collect();

            for (entry_order, (entry_idx, is_alias)) in raw_hits.into_iter().enumerate() {
                let e = &idx.entries[entry_idx];
                let is_folder = e.kind == smart_library_core::titles::TitleKind::Folder;
                let target_book_id = idx.book_id(e).map(|s| s.to_string());
                let mut target_path = e.path.clone();
                let mut folder_path: Option<String> = None;
                let context = idx.context(e).to_string();

                if is_folder {
                    let Some(fp) = e.path.as_deref() else { continue };
                    let prefix = format!("{}/", fp.trim_end_matches('/'));
                    // Skip self-reference when the currently opened document is inside this book folder.
                    if is_current_lib && path.as_deref().is_some_and(|p| p == fp || p.starts_with(&prefix)) {
                        continue;
                    }
                    // Suppress redundant parent folder when a concrete document inside it already matched.
                    if matched_article_paths.iter().any(|p| p.starts_with(&prefix)) {
                        continue;
                    }
                    // Folders locate in the library tree rather than opening an arbitrary first file.
                    folder_path = Some(fp.to_string());
                    target_path = None;
                } else if is_current_lib {
                    // Skip self-reference to the currently opened document.
                    let same_book = target_book_id.is_some()
                        && target_book_id == book_id
                        && (target_path.is_none() || target_path == path);
                    let same_path = target_path.is_some() && target_path == path;
                    if same_book || same_path {
                        continue;
                    }
                }

                let dedup_key = (
                    l.id.clone(),
                    target_book_id.clone(),
                    target_path.clone().or_else(|| folder_path.clone()),
                );
                if !seen_targets.insert(dedup_key) {
                    continue;
                }

                hits.push((
                    if is_current_lib { 0 } else { 1 },
                    if is_folder { 1 } else { 0 },
                    if is_alias { 1 } else { 0 },
                    lib_order,
                    entry_order,
                    BookRefTargetDto {
                        lib: l.id.clone(),
                        lib_title: l.title.clone(),
                        is_current_lib,
                        kind: e.kind.as_str(),
                        title: e.title.clone(),
                        context,
                        author: idx.author(e).to_string(),
                        book_id: target_book_id,
                        path: target_path,
                        folder_path,
                        lb: e.lb.clone(),
                        is_alias,
                    },
                ));
            }
        }

        if !hits.is_empty() {
            hits.sort_by_key(|h| (h.0, h.1, h.2, h.3, h.4));
            matches.insert(trimmed.to_string(), hits.into_iter().map(|h| h.5).collect());
        }
    }

    Ok(ResolveBookRefsDto { version, pending, matches })
}

#[derive(Serialize)]
pub struct SiblingKepansDto {
    pub path: String,
    pub title: String,
    pub kepans: Vec<smart_library_core::article::KepanEntry>,
}

/// Extract ordered 科判 outlines across sibling documents in the same series
/// (`第n课`/`第n修法`…) or folder, ignoring `.json` files and `科判` docs.
#[tauri::command]
pub async fn sibling_kepans(
    lib: String,
    path: String,
    state: State<'_, AppState>,
) -> Result<Vec<SiblingKepansDto>, String> {
    let l = state.library(&lib)?;
    match l.kind.as_str() {
        "notes" => {
            let store = state.notes(&l)?;
            tauri::async_runtime::spawn_blocking(move || {
                let id: i64 = path.parse().map_err(|_| format!("不是笔记：{}", path))?;
                let note = store.get(id)?.ok_or("笔记不存在")?;
                let children = store.children(note.parent)?;
                let sibs: Vec<(String, String)> = children
                    .iter()
                    .filter(|s| !s.mind && !s.board)
                    .map(|s| (s.id.to_string(), s.title.clone()))
                    .collect();
                let selected = smart_library_core::article::select_kepan_siblings(&sibs, &path, &note.title);
                let opts = RenderOptions::default();
                let mut out = Vec::with_capacity(selected.len());
                for (sp, st) in selected {
                    if let Ok(sid) = sp.parse::<i64>() {
                        if let Ok(Some(sn)) = store.get(sid) {
                            let a = notes::article(&sn.content, Some(&opts));
                            out.push(SiblingKepansDto { path: sp, title: st, kepans: a.kepans });
                        }
                    }
                }
                Ok(out)
            })
            .await
            .map_err(|e| format!("读取兄弟笔记科判失败：{}", e))?
        }
        "folder" => {
            let f = state.folder(&l)?;
            tauri::async_runtime::spawn_blocking(move || {
                let cur_title = f.display_title(&path);
                let sibs: Vec<(String, String)> = f
                    .siblings(&path)
                    .into_iter()
                    .filter(|s| {
                        !matches!(
                            folder::EditKind::of(&s.name),
                            Some(folder::EditKind::MindMap) | Some(folder::EditKind::Whiteboard)
                        )
                    })
                    .map(|s| (s.rel, s.title))
                    .collect();
                let selected = smart_library_core::article::select_kepan_siblings(&sibs, &path, &cur_title);
                let opts = RenderOptions::default();
                let mut out = Vec::with_capacity(selected.len());
                for (sp, st) in selected {
                    if let Ok(a) = f.article(&sp, Some(&opts)) {
                        out.push(SiblingKepansDto { path: sp, title: st, kepans: a.kepans });
                    }
                }
                Ok(out)
            })
            .await
            .map_err(|e| format!("读取兄弟文档科判失败：{}", e))?
        }
        "html" => {
            let bc = state.bookcase_of(&l)?;
            let t = state.html_tree(&l)?;
            tauri::async_runtime::spawn_blocking(move || {
                let leaf = t.leaf(&path).ok_or_else(|| format!("目录里没有这篇文章：{}", path))?;
                let sibs: Vec<(String, String)> = t
                    .siblings(&path)
                    .iter()
                    .map(|s| (s.path.clone(), s.title.clone()))
                    .collect();
                let selected = smart_library_core::article::select_kepan_siblings(&sibs, &path, &leaf.title);
                let opts = RenderOptions::default();
                let mut out = Vec::with_capacity(selected.len());
                for (sp, st) in selected {
                    if let Ok(a) = bc.article(&sp, Some(&opts)) {
                        out.push(SiblingKepansDto { path: sp, title: st, kepans: a.kepans });
                    }
                }
                Ok(out)
            })
            .await
            .map_err(|e| format!("读取兄弟文章科判失败：{}", e))?
        }
        _ => Ok(Vec::new()),
    }
}

pub(crate) fn parse_para_lb_num(lb: &str) -> Option<usize> {
    lb.strip_prefix('¶')?.parse::<usize>().ok()
}

/// Extract detected 科判 (with in-doc + optional cross-sibling parent/child links)
/// and grouped 颂词/偈颂 from a document for AI / MCP tools.
pub async fn ai_doc_structure(
    lib: String,
    path: String,
    include_kepan: bool,
    include_verses: bool,
    include_siblings: bool,
    state: State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    let l = state.library(&lib)?;
    let (title, kepans_raw, verses_raw) = match l.kind.as_str() {
        "notes" => {
            let store = state.notes(&l)?;
            let p = path.clone();
            tauri::async_runtime::spawn_blocking(move || {
                let id: i64 = p.parse().map_err(|_| format!("不是笔记：{}", p))?;
                let note = store.get(id)?.ok_or("笔记不存在")?;
                let a = notes::article(&note.content, Some(&RenderOptions::default()));
                Ok::<_, String>((note.title, a.kepans, a.verses))
            })
            .await
            .map_err(|e| format!("读取笔记结构失败：{}", e))??
        }
        "folder" => {
            let f = state.folder(&l)?;
            let p = path.clone();
            tauri::async_runtime::spawn_blocking(move || {
                let title = f.display_title(&p);
                let a = f.article(&p, Some(&RenderOptions::default()))?;
                Ok::<_, String>((title, a.kepans, a.verses))
            })
            .await
            .map_err(|e| format!("读取文档结构失败：{}", e))??
        }
        "html" => {
            let bc = state.bookcase_of(&l)?;
            let t = state.html_tree(&l)?;
            let p = path.clone();
            tauri::async_runtime::spawn_blocking(move || {
                let leaf = t.leaf(&p).ok_or_else(|| format!("目录里没有这篇文章：{}", p))?;
                let a = bc.article(&p, Some(&RenderOptions::default()))?;
                Ok::<_, String>((leaf.title.clone(), a.kepans, a.verses))
            })
            .await
            .map_err(|e| format!("读取文章结构失败：{}", e))??
        }
        other => {
            return Err(format!(
                "当前知识库类型（{}）暂不支持文档科判/偈颂结构识别（支持 folder / html / notes）",
                other
            ));
        }
    };

    let linked_kepans = if include_kepan {
        if include_siblings && !kepans_raw.is_empty() {
            let sibs = sibling_kepans(lib.clone(), path.clone(), state).await.unwrap_or_default();
            if sibs.iter().any(|s| s.path == path) {
                let doc_refs: Vec<(&str, &str, &[smart_library_core::article::KepanEntry])> = sibs
                    .iter()
                    .map(|s| (s.path.as_str(), s.title.as_str(), s.kepans.as_slice()))
                    .collect();
                smart_library_core::article::build_kepan_links(&doc_refs, &path)
            } else {
                smart_library_core::article::build_kepan_links(&[(&path, &title, &kepans_raw)], &path)
            }
        } else {
            smart_library_core::article::build_kepan_links(&[(&path, &title, &kepans_raw)], &path)
        }
    } else {
        Vec::new()
    };

    // Group contiguous verse paragraphs (consecutive ¶N) and attach nearest preceding kepan.
    let mut grouped_verses: Vec<serde_json::Value> = Vec::new();
    if include_verses && !verses_raw.is_empty() {
        let kepan_positions: Vec<(usize, &str, &str)> = linked_kepans
            .iter()
            .filter_map(|k| parse_para_lb_num(&k.lb).map(|n| (n, k.lb.as_str(), k.label.as_str())))
            .collect();
        let mut cur_lb = String::new();
        let mut cur_last_num: Option<usize> = None;
        let mut cur_lines: Vec<String> = Vec::new();

        let flush = |out: &mut Vec<serde_json::Value>,
                     lb: &mut String,
                     lines: &mut Vec<String>,
                     kpos: &[(usize, &str, &str)]| {
            if lines.is_empty() {
                return;
            }
            let start_num = parse_para_lb_num(lb);
            let nearest_kepan = start_num.and_then(|sn| kpos.iter().rev().find(|(kn, _, _)| *kn < sn));
            let mut obj = serde_json::Map::new();
            obj.insert("lb".into(), serde_json::json!(lb.clone()));
            obj.insert("text".into(), serde_json::json!(lines.join("\n")));
            if let Some((_, klb, klabel)) = nearest_kepan {
                obj.insert("kepan_lb".into(), serde_json::json!(klb));
                if !klabel.is_empty() {
                    obj.insert("kepan_label".into(), serde_json::json!(klabel));
                }
            }
            out.push(serde_json::Value::Object(obj));
            lb.clear();
            lines.clear();
        };

        for v in &verses_raw {
            let num = parse_para_lb_num(&v.lb);
            let contiguous = match (cur_last_num, num) {
                (Some(prev), Some(now)) => now == prev + 1,
                _ => false,
            };
            if !cur_lines.is_empty() && !contiguous {
                flush(&mut grouped_verses, &mut cur_lb, &mut cur_lines, &kepan_positions);
            }
            if cur_lines.is_empty() {
                cur_lb = v.lb.clone();
            }
            cur_lines.push(v.text.clone());
            cur_last_num = num;
        }
        flush(&mut grouped_verses, &mut cur_lb, &mut cur_lines, &kepan_positions);
    }

    let mut out = serde_json::Map::new();
    out.insert("lib".into(), serde_json::json!(lib));
    out.insert("path".into(), serde_json::json!(path));
    out.insert("title".into(), serde_json::json!(title));
    if include_kepan {
        out.insert("kepan_count".into(), serde_json::json!(linked_kepans.len()));
        out.insert("kepans".into(), serde_json::to_value(&linked_kepans).unwrap_or_default());
    }
    if include_verses {
        out.insert("verse_count".into(), serde_json::json!(grouped_verses.len()));
        out.insert("verses".into(), serde_json::Value::Array(grouped_verses));
    }
    Ok(serde_json::Value::Object(out))
}

/// Extract unique `《…》` book references from any document and optionally resolve
/// each title against loaded library title indexes (respecting `denied_libs`).
pub async fn ai_doc_book_refs(
    lib: String,
    book_id: Option<String>,
    path: Option<String>,
    resolve: bool,
    denied_libs: &std::collections::HashSet<String>,
    state: State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    let dto = open_node(lib.clone(), book_id.clone(), path.clone(), None, None, None, state.clone()).await?;
    let owned_lines: Vec<(String, String)> = dto
        .lines
        .iter()
        .map(|l| (l.lb.clone(), l.parts.iter().map(|p| p.t.as_str()).collect::<String>()))
        .collect();
    let occs = smart_library_core::article::extract_book_refs(
        owned_lines.iter().map(|(lb, text)| (lb.as_str(), text.as_str())),
    );

    let (resolved_map, pending) = if resolve && !occs.is_empty() {
        let titles: Vec<String> = occs.iter().map(|o| o.title.clone()).collect();
        match resolve_book_refs(lib.clone(), Some(dto.path.clone()), dto.book_id.clone(), titles, state).await {
            Ok(res) => (res.matches, res.pending),
            Err(_) => (HashMap::new(), false),
        }
    } else {
        (HashMap::new(), false)
    };

    let refs: Vec<serde_json::Value> = occs
        .into_iter()
        .map(|o| {
            let mut obj = serde_json::Map::new();
            obj.insert("title".into(), serde_json::json!(o.title));
            obj.insert("count".into(), serde_json::json!(o.count));
            obj.insert("lbs".into(), serde_json::json!(o.lbs));
            if resolve {
                let targets: Vec<serde_json::Value> = resolved_map
                    .get(&o.title)
                    .map(|list| {
                        list.iter()
                            .filter(|t| !denied_libs.contains(&t.lib))
                            .map(|t| {
                                let mut tobj = serde_json::Map::new();
                                tobj.insert("lib".into(), serde_json::json!(t.lib));
                                tobj.insert("lib_title".into(), serde_json::json!(t.lib_title));
                                tobj.insert("kind".into(), serde_json::json!(t.kind));
                                tobj.insert("title".into(), serde_json::json!(t.title));
                                if let Some(ref b) = t.book_id {
                                    tobj.insert("book_id".into(), serde_json::json!(b));
                                }
                                if let Some(ref p) = t.path {
                                    tobj.insert("path".into(), serde_json::json!(p));
                                }
                                if let Some(ref fp) = t.folder_path {
                                    tobj.insert("folder_path".into(), serde_json::json!(fp));
                                }
                                if let Some(ref lb) = t.lb {
                                    tobj.insert("lb".into(), serde_json::json!(lb));
                                }
                                if !t.author.is_empty() {
                                    tobj.insert("author".into(), serde_json::json!(t.author));
                                }
                                serde_json::Value::Object(tobj)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                obj.insert("targets".into(), serde_json::Value::Array(targets));
            }
            serde_json::Value::Object(obj)
        })
        .collect();

    Ok(serde_json::json!({
        "lib": dto.lib,
        "path": dto.path,
        "title": dto.title,
        "ref_count": refs.len(),
        "pending": pending,
        "refs": refs,
    }))
}

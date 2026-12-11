use super::*;
use std::time::Duration;

#[test]
fn dirty_entry_idle_and_max_wait_thresholds() {
    let t0 = Instant::now();
    let mut entry = DirtyEntry::new(t0);
    // Right after marking dirty: not due
    assert!(!entry.is_due(t0));
    assert!(!entry.is_due(t0 + Duration::from_secs(DIRTY_IDLE_SECS - 1)));

    // Continuous edit at t0 + 2 min pushes back last_dirty_at
    entry.last_dirty_at = t0 + Duration::from_secs(120);
    assert!(!entry.is_due(t0 + Duration::from_secs(DIRTY_IDLE_SECS)));

    // Once idle >= DIRTY_IDLE_SECS after last edit: due
    assert!(entry.is_due(entry.last_dirty_at + Duration::from_secs(DIRTY_IDLE_SECS)));

    // Even with continuous edits right up to max wait, hitting DIRTY_MAX_WAIT_SECS triggers due
    entry.last_dirty_at = t0 + Duration::from_secs(DIRTY_MAX_WAIT_SECS - 5);
    assert!(!entry.is_due(t0 + Duration::from_secs(DIRTY_MAX_WAIT_SECS - 1)));
    assert!(entry.is_due(t0 + Duration::from_secs(DIRTY_MAX_WAIT_SECS)));
}

#[test]
fn folder_props_dirty_defers_while_building_and_syncs_before_search() {
    let tmp = std::env::temp_dir().join(format!("sl_deferred_props_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root = tmp.join("folder");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.md"), "妙法莲华经正文").unwrap();

    let lib = Library {
        id: "folder-deferred-props".into(),
        kind: "folder".into(),
        title: "延迟属性索引".into(),
        source: root.to_string_lossy().into_owned(),
        exts: vec!["md".into()],
        max_mb: 0,
        writable: true,
        ..Default::default()
    };
    let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
    state.libraries.write().unwrap().push(lib.clone());
    let f = state.folder(&lib).unwrap();
    let files = f.files();
    let dir = state.index_dir(&lib.id);
    let overlay = index_overlay(&state, &lib).unwrap();
    smart_library_core::search::build_index(
        &dir,
        serde_json::json!({"data_version": f.fingerprint(&files)}),
        files.len(),
        f.docs_with_properties(&files, Some(&overlay), |_| {}),
        &props::Overlay::default(),
        |_, _| {},
    )
    .unwrap();
    save_folder_snapshot(&dir, &folder_snapshot_map(&f, &files, &overlay));

    // Simulate an active index build while user saves new properties
    state.building.lock().unwrap().insert(lib.id.clone());
    let mut dims = Dims::new();
    dims.insert("tags".into(), vec!["延迟同步标签".into()]);
    f.set_dir_meta_dims("a.md", &dims).unwrap();
    state.mark_props_dirty(&lib, None, "a.md".into());

    // Reconcile while building: must keep dirty_meta intact and report lib as rebuilding
    let out_busy = state.reconcile_dirty_libraries(
        None,
        std::slice::from_ref(&lib),
        DirtySyncMode::BeforeSearch,
    );
    assert_eq!(out_busy.rebuilding_libs, vec![lib.id.clone()]);
    assert!(state.dirty_meta.lock().unwrap().contains_key(&lib.id));

    // Finish build -> next search reconcile incrementally syncs the tag into the index
    state.building.lock().unwrap().remove(&lib.id);
    let out_ready = state.reconcile_dirty_libraries(
        None,
        std::slice::from_ref(&lib),
        DirtySyncMode::BeforeSearch,
    );
    assert!(out_ready.rebuilding_libs.is_empty());
    assert!(!state.dirty_meta.lock().unwrap().contains_key(&lib.id));

    let idx = SearchIndex::open(&dir).unwrap();
    let res = idx
        .search(&SearchRequest {
            query: "莲华".into(),
            mode: MatchMode::Loose,
            offset: 0,
            limit: 10,
            filters: vec![Filter {
                root: "/tags".into(),
                values: vec!["延迟同步标签".into()],
            }],
            within: None,
        })
        .unwrap();
    assert_eq!(res.total_volumes, 1);

    drop(state);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn props_dirty_file_persists_for_non_folder_libraries() {
    let tmp = std::env::temp_dir().join(format!("sl_props_dirty_disk_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
    let lib = Library {
        id: "cbeta-test".into(),
        kind: "cbeta".into(),
        title: "CBETA".into(),
        ..Default::default()
    };
    let dir = state.index_dir(&lib.id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("smart-library-index.json"), "{}").unwrap();

    state.mark_props_dirty(&lib, Some("T0001".into()), "T0001".into());
    state.mark_props_dirty(&lib, Some("T0001".into()), "T0001".into()); // deduped
    let disk = load_props_dirty(&dir);
    assert_eq!(disk, vec![(Some("T0001".into()), "T0001".into())]);

    clear_props_dirty(&dir);
    assert!(load_props_dirty(&dir).is_empty());

    drop(state);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn consecutive_external_folder_additions_invalidate_titles_without_resetting_idle_timer() {
    let tmp = std::env::temp_dir().join(format!("sl_focus_titles_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root = tmp.join("folder");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("orig.md"), "原文").unwrap();

    let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
    let lib = Library {
        id: "folder-focus-titles".into(),
        kind: "folder".into(),
        title: "连续新增".into(),
        source: root.to_string_lossy().into_owned(),
        exts: vec!["md".into()],
        max_mb: 0,
        writable: false,
        ..Default::default()
    };
    state.libraries.write().unwrap().push(lib.clone());
    let f = state.folder(&lib).unwrap();

    // Batch 1: add first.md -> focus check marks dirty & requests title invalidation
    std::fs::write(root.join("first.md"), "第一批").unwrap();
    let ver1 = f.fingerprint(&f.files());
    assert!(state.note_focus_folder_change(&lib.id, &ver1));
    let first_ts = state.dirty_meta.lock().unwrap().get(&lib.id).unwrap().last_dirty_at;

    // Alt-Tab back with no new changes -> must NOT invalidate titles again
    assert!(!state.note_focus_folder_change(&lib.id, &ver1));

    // Batch 2: add second.md -> focus check MUST invalidate titles again, while preserving last_dirty_at
    std::fs::write(root.join("second.md"), "第二批").unwrap();
    let ver2 = f.fingerprint(&f.files());
    assert_ne!(ver1, ver2);
    assert!(state.note_focus_folder_change(&lib.id, &ver2));
    let second_ts = state.dirty_meta.lock().unwrap().get(&lib.id).unwrap().last_dirty_at;
    assert_eq!(first_ts, second_ts, "consecutive focus check must not reset idle timer");

    drop(state);
    let _ = std::fs::remove_dir_all(&tmp);
}

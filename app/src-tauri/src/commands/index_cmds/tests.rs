use super::*;

#[test]
fn a_new_files_id_is_not_counted_as_a_metadata_change() {
    let tmp = std::env::temp_dir().join(format!("sl_index_added_id_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root = tmp.join("folder");
    std::fs::create_dir_all(root.join("专题")).unwrap();
    std::fs::write(root.join("专题/甲.md"), "一").unwrap();
    std::fs::write(root.join("专题/乙.md"), "二").unwrap();
    let lib = Library {
        id: "folder-added".into(),
        kind: "folder".into(),
        title: "新增文件".into(),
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
    let overlay = props::Overlay::default();
    smart_library_core::search::build_index(
        &dir, serde_json::json!({"data_version": f.fingerprint(&files)}), files.len(),
        f.docs(&files), &overlay, |_, _| {},
    ).unwrap();
    save_folder_snapshot(&dir, &folder_snapshot_map(&f, &files, &overlay));

    // a file added outside the program
    std::fs::write(root.join("专题/丙.md"), "三").unwrap();
    let files = f.files();
    let old = load_folder_snapshot(&dir).unwrap();
    assert!(files.iter().any(|file| !old.files.contains_key(&file.rel)));
    assert!(super::super::assign_folder_node_ids(&state, &lib));

    // the check reads the snapshot again: the ID write is not a metadata change
    let old = load_folder_snapshot(&dir).unwrap();
    let cur = folder_snapshot_map(&f, &files, &overlay);
    let delta = FolderDelta::between(&old, &cur);
    assert_eq!(delta.added.len(), 1);
    assert!(delta.added.contains("专题/丙.md"));
    assert!(delta.metadata.is_empty(), "{:?}", delta.metadata);
    assert!(delta.modified.is_empty());
    assert!(delta.removed.is_empty());
    drop(state);
    let _ = std::fs::remove_dir_all(&tmp);
}

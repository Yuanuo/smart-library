use super::*;

#[test]
fn ids_lost_to_an_external_meta_edit_are_detected_and_given_back() {
    let tmp = std::env::temp_dir().join(format!("sl_index_lost_id_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root = tmp.join("folder");
    std::fs::create_dir_all(root.join("专题")).unwrap();
    std::fs::write(root.join("专题/甲.md"), "一").unwrap();
    std::fs::write(root.join("专题/乙.md"), "二").unwrap();
    let lib = Library {
        id: "folder-lost-id".into(),
        kind: "folder".into(),
        title: "ID 丢失".into(),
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
    assert!(super::super::assign_folder_node_ids(&state, &lib));
    let changed = |snap: &FolderSnapshot| {
        snap.metas.iter().any(|(meta_dir, &stamp)| meta_file_stamp(&f.root, meta_dir) != Some(stamp))
    };
    let snap = load_folder_snapshot(&dir).unwrap();
    assert!(!changed(&snap), "our own write is recorded in the snapshot");

    // a git merge or another tool rewrites the file without the IDs
    std::fs::write(
        root.join("专题/.meta.json"),
        "{\"list\":[{\"name\":\"甲.md\"},{\"name\":\"乙.md\"}]}",
    ).unwrap();
    let snap = load_folder_snapshot(&dir).unwrap();
    assert!(changed(&snap));

    assert!(super::super::assign_folder_node_ids(&state, &lib));
    assert_eq!(f.stored_node_id("专题/甲.md").unwrap(), FolderLibrary::derived_node_id("专题/甲.md"));
    assert!(f.stored_node_id("专题").is_some(), "the folder's own ID comes back too");
    // the next pass has nothing left to write
    assert!(!super::super::assign_folder_node_ids(&state, &lib));
    drop(state);
    let _ = std::fs::remove_dir_all(&tmp);
}

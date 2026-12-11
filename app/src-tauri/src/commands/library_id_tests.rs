use super::*;

#[test]
fn validates_unique_immutable_ids_and_safe_defaults() {
    let libs = vec![Library { id: "wikiquote".into(), kind: "zim".into(), title: "test".into(), source: String::new(), tree: String::new(), exts: vec![], max_mb: 0, writable: false, remote: String::new(), ..Default::default() }];
    assert_eq!(library_id(Some("wikipedia"), "zim", &libs).unwrap(), "wikipedia");
    assert!(library_id(Some("wikiquote"), "zim", &libs).is_err());
    assert!(library_id(Some("../private"), "zim", &libs).is_err());
    assert!(library_id(Some(".hidden"), "zim", &libs).is_err());
    assert!(library_id(Some("ABC"), "zim", &libs).is_err());
    assert_eq!(library_id(None, "wikiquote", &libs).unwrap(), "wikiquote-2");
    assert_eq!(library_id(None, "../坏", &libs).unwrap(), "lib");
}

#[test]
fn unsafe_library_ids_never_reach_the_repo_directory() {
    let tmp = std::env::temp_dir().join(format!("sl_registry_ids_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let good = Library { id: "good-lib".into(), ..Default::default() };
    let absolute = Library { id: r"C:\Users\victim\Documents".into(), ..Default::default() };
    let dotdot = Library { id: "..".into(), ..Default::default() };
    std::fs::write(
        tmp.join("libraries.json"),
        serde_json::to_vec(&serde_json::json!({ "libraries": [&good, &absolute, &dotdot] })).unwrap(),
    )
    .unwrap();

    let libs = load_registry(&tmp);
    assert_eq!(libs.len(), 1);
    assert_eq!(libs[0].id, "good-lib");
    assert!(tmp.join("libraries.json.invalid").is_file(), "the original registry is kept for the user");

    assert!(repo_dir(&tmp, "good-lib").unwrap().ends_with(Path::new("repos").join("good-lib")));
    assert!(repo_dir(&tmp, "..").is_err());
    assert!(repo_dir(&tmp, r"C:\Windows").is_err());
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn one_damaged_registry_entry_keeps_the_other_bindings() {
    let tmp = std::env::temp_dir().join(format!("sl_registry_damaged_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(
        tmp.join("libraries.json"),
        r#"{"libraries":[
            {"id":"good-lib","kind":"notes","title":"好的","source":"","tree":""},
            {"id":"broken-lib"}
        ]}"#,
    )
    .unwrap();

    let libs = load_registry(&tmp);
    assert_eq!(libs.len(), 1);
    assert_eq!(libs[0].id, "good-lib");
    assert!(tmp.join("libraries.json.invalid").is_file());
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn raw_lang_follows_the_file_suffix() {
    assert_eq!(raw_lang("XML/T/T01/T01n0004_001.xml"), "xml");
    assert_eq!(raw_lang("a/x.html"), "html");
    assert_eq!(raw_lang("notes/readme.md"), "markdown");
    assert_eq!(raw_lang("a.map.json"), "json");
    assert_eq!(raw_lang("plain.txt"), "text");
    assert_eq!(raw_lang("noext"), "text");
}

#[test]
fn navigation_groups_inherit_properties_and_descendants_override() {
    fn node(path: Option<&str>, children: Vec<NodeDto>) -> NodeDto {
        NodeDto { title: "".into(), node_id: None, book_id: None, start: None, toc: None, nav: None, path: path.map(str::to_string), href: None, rel: None, lazy: false, mind: false, board: false, children }
    }
    let nodes = vec![node(None, vec![node(Some("article"), vec![node(Some("child"), vec![])])])];
    let props = Props::memory().unwrap();
    props.set("lib", None, "@nav/0", &[("index_content".into(), vec!["off".into()])].into_iter().collect()).unwrap();
    props.set("lib", None, "article", &[("index_content".into(), vec!["on".into()])].into_iter().collect()).unwrap();
    let mut overlay = props.overlay("lib").unwrap();
    overlay.set_nav_ancestors(navigation_ancestors(&nodes));
    let mut doc = smart_library_core::library::IndexDoc { path: "child".into(), book: "".into(), juan: 0, title: "标题".into(), text: "正文".into(), facets: vec![], keys: vec![(String::new(), "child".into())], aliases: vec![] };
    overlay.apply(&mut doc);
    assert_eq!(doc.text, "正文");
    let mut sibling = doc.clone(); sibling.path = "article".into(); sibling.keys = vec![(String::new(), "article".into())];
    props.set("lib", None, "article", &Default::default()).unwrap();
    let mut overlay = props.overlay("lib").unwrap(); overlay.set_nav_ancestors(navigation_ancestors(&nodes));
    overlay.apply(&mut sibling);
    assert!(sibling.text.is_empty());
}

#[test]
fn folder_index_follows_rename_after_restart_before_focus_scan() {
    let tmp = std::env::temp_dir().join(format!("sl_folder_restart_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root = tmp.join("folder");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("Before.md"), "雪岭梅香").unwrap();
    let lib = Library {
        id: "folder-1".into(),
        kind: "folder".into(),
        title: "测试文件夹".into(),
        source: root.to_string_lossy().into_owned(),
        tree: String::new(),
        exts: vec!["md".into()],
        max_mb: 0,
        writable: true,
        remote: String::new(),
        ..Default::default()
    };
    let open = || AppState::new(tmp.join("cfg"), tmp.join("data"));
    {
        let state = open();
        let f = state.folder(&lib).unwrap();
        let files = f.files();
        let overlay = props::Overlay::default();
        let dir = state.index_dir(&lib.id);
        smart_library_core::search::build_index(
            &dir, serde_json::json!({"data_version": f.fingerprint(&files)}),
            files.len(), f.docs(&files), &overlay, |_, _| {},
        ).unwrap();
        save_folder_snapshot(&dir, &folder_snapshot_map(&f, &files, &overlay));
        let new = f.rename("Before.md", "After").unwrap();
        state.after_move(&lib.id, "Before.md", &new, &["Before.md".into()], Some("After"));
    }
    {
        let state = open();
        state.flush_dirty(std::slice::from_ref(&lib));
        let index = SearchIndex::open(&state.index_dir(&lib.id)).unwrap();
        let result = index.search(&SearchRequest::new("雪岭梅香")).unwrap();
        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.hits[0].path, "After.md");
    }
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn folder_index_flush_includes_external_changes() {
    let tmp = std::env::temp_dir().join(format!("sl_folder_index_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root = tmp.join("folder");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("local.md"), "原来甲文").unwrap();
    std::fs::write(root.join("external.md"), "原来乙文").unwrap();
    let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
    let lib = Library {
        id: "folder-1".into(),
        kind: "folder".into(),
        title: "测试文件夹".into(),
        source: root.to_string_lossy().into_owned(),
        tree: String::new(),
        exts: vec!["md".into()],
        max_mb: 0,
        writable: true,
        remote: String::new(),
        ..Default::default()
    };
    let folder = state.folder(&lib).unwrap();
    let files = folder.files();
    let dir = state.index_dir(&lib.id);
    smart_library_core::search::build_index(
        &dir, serde_json::json!({"data_version": folder.fingerprint(&files)}),
        files.len(), folder.docs(&files), &Default::default(), |_, _| {},
    ).unwrap();
    save_folder_snapshot(&dir, &folder_snapshot_map(&folder, &files, &Default::default()));

    std::fs::write(root.join("local.md"), "内部正文改写").unwrap();
    std::fs::write(root.join("external.md"), "外部正文改写").unwrap();
    state.mark_dirty(&lib.id, ["local.md".into()]);
    state.flush_dirty(std::slice::from_ref(&lib));

    {
        let index = SearchIndex::open(&dir).unwrap();
        for text in ["内部正文改写", "外部正文改写"] {
            assert_eq!(index.count(&SearchRequest::new(text)).unwrap(), 1);
        }
        assert_eq!(index.count(&SearchRequest::new("原来乙文")).unwrap(), 0);
    }
    assert_eq!(SearchIndex::data_version(&dir), Some(folder.fingerprint(&folder.files())));
    drop(state);
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn imported_folder_properties_refresh_index_without_file_edits() {
    let tmp = std::env::temp_dir().join(format!("sl_sidecar_index_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root = tmp.join("folder");
    std::fs::create_dir_all(root.join("专题")).unwrap();
    std::fs::write(root.join("专题/文章.md"), "受影响的文章").unwrap();
    std::fs::write(root.join("其他.md"), "其他文章").unwrap();
    let lib = Library {
        id: "folder-1".into(),
        kind: "folder".into(),
        title: "测试文件夹".into(),
        source: root.to_string_lossy().into_owned(),
        tree: String::new(),
        exts: vec!["md".into()],
        max_mb: 0,
        writable: true,
        remote: String::new(),
        ..Default::default()
    };
    let open = || AppState::new(tmp.join("cfg"), tmp.join("data"));
    let version;
    {
        let state = open();
        let folder = state.folder(&lib).unwrap();
        let files = folder.files();
        let overlay = props::Overlay::default();
        let dir = state.index_dir(&lib.id);
        version = folder.fingerprint(&files);
        smart_library_core::search::build_index(
            &dir, serde_json::json!({"data_version": version}), files.len(),
            folder.docs(&files), &overlay, |_, _| {},
        ).unwrap();
        save_folder_snapshot(&dir, &folder_snapshot_map(&folder, &files, &overlay));
    }
    let props = vec![("专题".into(), Dims::from([("period".into(), vec!["唐".into()])]))];
    smart_library_core::sidecar::write(
        &root, &smart_library_core::sidecar::Sidecar { props, marks: vec![] },
    ).unwrap();
    {
        let state = open();
        state.flush_dirty(std::slice::from_ref(&lib));
        let dir = state.index_dir(&lib.id);
        assert_eq!(SearchIndex::data_version(&dir), Some(version));
        let mut req = SearchRequest::new("");
        req.filters = vec![Filter { root: "period".into(), values: vec!["唐".into()] }];
        let result = SearchIndex::open(&dir).unwrap().search(&req).unwrap();
        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.hits[0].path, "专题/文章.md");
    }
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn old_folder_index_recovers_people_from_more_specific_source_metadata() {
    let tmp = std::env::temp_dir().join(format!("sl_layered_props_test_{}", std::process::id()));
    let root = tmp.join("folder");
    std::fs::create_dir_all(root.join("专题")).unwrap();
    for path in ["默认.md", "专题/目录.md", "专题/条目.md", "专题/编辑.md"] {
        std::fs::write(root.join(path), "正文").unwrap();
    }
    std::fs::write(
        root.join("专题/.meta.json"),
        r#"{"*":{"person":"目录人物"},"list":[{"name":"条目.md","person":"条目人物"},{"name":"编辑.md","person":"资料原值"}]}"#,
    ).unwrap();
    let lib = Library {
        id: "folder".into(),
        kind: "folder".into(),
        title: "测试文件夹".into(),
        source: root.to_string_lossy().into_owned(),
        tree: String::new(),
        exts: vec!["md".into()],
        max_mb: 0,
        writable: false,
        remote: String::new(),
        ..Default::default()
    };
    let open = || AppState::new(tmp.join("cfg"), tmp.join("data"));
    {
        let state = open();
        for (path, name) in [("", "默认人物"), ("专题/编辑.md", "本地编辑")] {
            state.props.set(&lib.id, None, path, &Dims::from([("person".into(), vec![name.into()])])).unwrap();
        }
        let folder = state.folder(&lib).unwrap();
        let files = folder.files();
        let overlay = state.props.overlay(&lib.id).unwrap();
        let dir = state.index_dir(&lib.id);
        smart_library_core::search::build_index(
            &dir, serde_json::json!({"data_version": folder.fingerprint(&files)}),
            files.len(), folder.docs(&files), &overlay, |_, _| {},
        ).unwrap();
        let mut old = serde_json::to_value(folder_snapshot_map(&folder, &files, &overlay)).unwrap();
        old.as_object_mut().unwrap().remove("layered_properties");
        std::fs::write(dir.join("folder-snapshot.json"), serde_json::to_vec(&old).unwrap()).unwrap();
    }
    {
        let state = open();
        state.flush_dirty(std::slice::from_ref(&lib));
        let dir = state.index_dir(&lib.id);
        let index = SearchIndex::open(&dir).unwrap();
        for (name, path) in [
            ("默认人物", "默认.md"),
            ("目录人物", "专题/目录.md"),
            ("条目人物", "专题/条目.md"),
            ("本地编辑", "专题/编辑.md"),
        ] {
            let mut req = SearchRequest::new("");
            req.filters = vec![Filter { root: "person".into(), values: vec![name.into()] }];
            let result = index.search(&req).unwrap();
            assert_eq!(result.hits.len(), 1, "{name}");
            assert_eq!(result.hits[0].path, path);
        }
    }
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn legacy_folder_snapshot_without_properties_does_not_dirty_untagged_folder() {
    let tmp = std::env::temp_dir().join(format!("sl_legacy_snap_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root = tmp.join("folder");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.md"), "正文内容").unwrap();
    let lib = Library {
        id: "folder-legacy".into(),
        kind: "folder".into(),
        title: "旧快照文件夹".into(),
        source: root.to_string_lossy().into_owned(),
        tree: String::new(),
        exts: vec!["md".into()],
        max_mb: 0,
        writable: false,
        remote: String::new(),
        ..Default::default()
    };
    let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
    let folder = state.folder(&lib).unwrap();
    let files = folder.files();
    let dir = state.index_dir(&lib.id);
    smart_library_core::search::build_index(
        &dir, serde_json::json!({"data_version": folder.fingerprint(&files)}), files.len(),
        folder.docs(&files), &props::Overlay::default(), |_, _| {},
    ).unwrap();
    // A snapshot of the current format without the `properties` field
    // (older writers): still read, treated as "no properties yet".
    std::fs::write(
        dir.join("folder-snapshot.json"),
        serde_json::to_vec(&serde_json::json!({ "version": 1, "files": { "a.md": [12, 0] }, "metas": {} })).unwrap(),
    ).unwrap();

    state.queue_folder_property_changes(&lib, &folder).unwrap();
    assert!(state.dirty.lock().unwrap().get(&lib.id).is_none_or(|s| s.is_empty()));
    // Snapshot should now record the empty properties map.
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("folder-snapshot.json")).unwrap()).unwrap();
    assert_eq!(saved["properties"], serde_json::json!({}));
    drop(state);
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn sidecar_enable_queues_imported_properties_for_cached_folder() {
    let tmp = std::env::temp_dir().join(format!("sl_sidecar_enable_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root = tmp.join("folder");
    std::fs::create_dir_all(root.join("专题")).unwrap();
    std::fs::write(root.join("专题/文章.md"), "受影响的文章").unwrap();
    let mut lib = Library {
        id: "folder-enable".into(),
        kind: "folder".into(),
        title: "切换读写文件夹".into(),
        source: root.to_string_lossy().into_owned(),
        tree: String::new(),
        exts: vec!["md".into()],
        max_mb: 0,
        writable: false,
        remote: String::new(),
        ..Default::default()
    };
    let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
    let folder = state.folder(&lib).unwrap(); // cached while read-only
    let files = folder.files();
    let dir = state.index_dir(&lib.id);
    let overlay = props::Overlay::default();
    smart_library_core::search::build_index(
        &dir, serde_json::json!({"data_version": folder.fingerprint(&files)}), files.len(),
        folder.docs(&files), &overlay, |_, _| {},
    ).unwrap();
    save_folder_snapshot(&dir, &folder_snapshot_map(&folder, &files, &overlay));

    let props = vec![("专题".into(), Dims::from([("period".into(), vec!["宋".into()])]))];
    smart_library_core::sidecar::write(
        &root, &smart_library_core::sidecar::Sidecar { props, marks: vec![] },
    ).unwrap();

    lib.writable = true;
    state.sidecar_enable(&lib).unwrap();
    // Migrated into `.meta.json` and cleared from `props.db`
    let meta: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("专题/.meta.json")).unwrap(),
    ).unwrap();
    assert_eq!(meta["."]["period"], "宋");
    assert!(state.props.all(&lib.id).unwrap().is_empty());

    state.flush_dirty(std::slice::from_ref(&lib));
    let mut req = SearchRequest::new("");
    req.filters = vec![Filter { root: "period".into(), values: vec!["宋".into()] }];
    let result = SearchIndex::open(&dir).unwrap().search(&req).unwrap();
    assert_eq!(result.hits.len(), 1);
    assert_eq!(result.hits[0].path, "专题/文章.md");
    drop(state);
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn going_read_write_gives_every_node_an_id_without_making_the_index_stale() {
    let tmp = std::env::temp_dir().join(format!("sl_node_ids_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root = tmp.join("folder");
    std::fs::create_dir_all(root.join("专题")).unwrap();
    std::fs::write(root.join("专题/文章.md"), "正文").unwrap();
    std::fs::write(root.join("另一篇.md"), "正文").unwrap();
    let lib = Library {
        id: "folder-ids".into(),
        kind: "folder".into(),
        title: "节点 ID".into(),
        source: root.to_string_lossy().into_owned(),
        exts: vec!["md".into()],
        max_mb: 0,
        writable: true,
        ..Default::default()
    };
    let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
    state.libraries.write().unwrap().push(lib.clone());
    // the index as it is before any node ID exists
    let folder = state.folder(&lib).unwrap();
    let files = folder.files();
    let dir = state.index_dir(&lib.id);
    let overlay = props::Overlay::default();
    let before = folder.fingerprint(&files);
    smart_library_core::search::build_index(
        &dir, serde_json::json!({"data_version": before}), files.len(),
        folder.docs(&files), &overlay, |_, _| {},
    ).unwrap();
    save_folder_snapshot(&dir, &folder_snapshot_map(&folder, &files, &overlay));

    super::prepare_writable_folder(&state, &lib);

    assert!(folder.stored_node_id("专题").is_some());
    assert!(folder.stored_node_id("专题/文章.md").is_some());
    assert_eq!(folder.stored_node_id("另一篇.md").unwrap(), FolderLibrary::derived_node_id("另一篇.md"));
    // only `.meta.json` changed: the index is current, not stale
    let files = folder.files();
    assert_eq!(SearchIndex::data_version(&dir).as_deref(), Some(folder.fingerprint(&files).as_str()));
    drop(state);
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn startup_walks_the_library_only_without_a_usable_snapshot() {
    let tmp = std::env::temp_dir().join(format!("sl_node_ids_startup_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root = tmp.join("folder");
    std::fs::create_dir_all(root.join("专题")).unwrap();
    std::fs::create_dir_all(root.join("空")).unwrap(); // no file anywhere below it
    std::fs::write(root.join("专题/文章.md"), "正文").unwrap();
    let lib = Library {
        id: "folder-startup-ids".into(),
        kind: "folder".into(),
        title: "启动补齐".into(),
        source: root.to_string_lossy().into_owned(),
        exts: vec!["md".into()],
        max_mb: 0,
        writable: true,
        ..Default::default()
    };
    let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
    state.libraries.write().unwrap().push(lib.clone());
    let folder = state.folder(&lib).unwrap();
    let dir = state.index_dir(&lib.id);
    let overlay = props::Overlay::default();

    // no snapshot at all: one whole-library pass
    assert!(!super::index_cmds::snapshot_is_current(&state, &lib));
    super::startup_writable_folder(&state, &lib);
    assert!(folder.stored_node_id("专题/文章.md").is_some());
    assert!(folder.stored_node_id("空").is_some());

    // a snapshot of the current format the rebuild would write; it now
    // records every folder, also the empty subtree
    std::fs::create_dir_all(&dir).unwrap();
    save_folder_snapshot(&dir, &folder_snapshot_map(&folder, &folder.files(), &overlay));
    assert!(super::index_cmds::snapshot_is_current(&state, &lib));
    let text = std::fs::read_to_string(dir.join("folder-snapshot.json")).unwrap();
    assert!(text.contains("\"空\""), "every folder is recorded: {text}");

    // with a usable snapshot startup does not walk the library: an ID the
    // external edit dropped is left to the focus check, which targets the
    // folder whose `.meta.json` stamp no longer matches
    std::fs::remove_file(root.join("空/.meta.json")).unwrap();
    assert!(folder.stored_node_id("空").is_none());
    super::startup_writable_folder(&state, &lib);
    assert!(folder.stored_node_id("空").is_none());
    assert!(super::assign_folder_node_ids_in(&state, &lib, &["空".to_string()]));
    assert!(folder.stored_node_id("空").is_some());

    // a snapshot of an older format is no reference point either
    std::fs::write(dir.join("folder-snapshot.json"), "{\"files\":{},\"metas\":{}}").unwrap();
    assert!(!super::index_cmds::snapshot_is_current(&state, &lib));
    drop(state);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn startup_migrates_existing_writable_folder_props_to_meta_json() {
    let tmp = std::env::temp_dir().join(format!("sl_upgrade_meta_mig_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root = tmp.join("folder");
    std::fs::create_dir_all(root.join("专题")).unwrap();
    std::fs::write(root.join("专题/文章.md"), "内容").unwrap();
    std::fs::write(
        root.join("专题/.meta.json"),
        r#"{"*": {"canon": "原文集"}, "list": [{"name": "文章.md", "kind": "论"}]}"#,
    ).unwrap();
    let cfg = tmp.join("cfg");
    let data = tmp.join("data");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let lib = Library {
        id: "folder-upgrade".into(),
        kind: "folder".into(),
        title: "升级测试库".into(),
        source: root.to_string_lossy().into_owned(),
        tree: String::new(),
        exts: vec!["md".into()],
        max_mb: 0,
        writable: true,
        remote: String::new(),
        ..Default::default()
    };
    std::fs::write(
        cfg.join("libraries.json"),
        serde_json::to_vec(&serde_json::json!({ "libraries": [&lib] })).unwrap(),
    ).unwrap();
    {
        let props = Props::open(&data.join("props.db")).unwrap();
        props.set(
            &lib.id,
            None,
            "专题/文章.md",
            &Dims::from([("person".into(), vec!["旧版维护作者".into()])]),
        ).unwrap();
    }
    // Opening AppState simulates upgrading to the new version
    let state = AppState::new(cfg, data);
    let meta: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("专题/.meta.json")).unwrap(),
    ).unwrap();
    assert_eq!(meta["*"]["canon"], "原文集");
    assert_eq!(meta["list"][0]["name"], "文章.md");
    assert_eq!(meta["list"][0]["kind"], "论");
    assert_eq!(meta["list"][0]["person"], "旧版维护作者");
    assert!(state.props.all(&lib.id).unwrap().is_empty());
    drop(state);
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn sync_folder_library_identity_updates_id_with_fallbacks_and_preserves_custom_title() {
    let tmp = std::env::temp_dir().join(format!("sl_id_fallback_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root1 = tmp.join("repo-one");
    let root2 = tmp.join("repo-two");
    std::fs::create_dir_all(&root1).unwrap();
    std::fs::create_dir_all(&root2).unwrap();
    std::fs::write(
        root1.join(".meta.json"),
        r#"{"." : {"id": "std-lib", "title": "标准公共库"}}"#,
    ).unwrap();
    std::fs::write(
        root2.join(".meta.json"),
        r#"{"." : {"id": "std-lib-2", "title": "标准库二"}}"#,
    ).unwrap();

    let cfg = tmp.join("cfg");
    let data = tmp.join("data");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(data.join("repos/remote/index")).unwrap();
    std::fs::write(data.join("repos/remote/index/smart-library-index.json"), b"{}").unwrap();

    let lib1 = Library {
        id: "remote".into(),
        kind: "folder".into(),
        title: "repo-one".into(),
        source: root1.to_string_lossy().into_owned(),
        remote: "https://example.com/org/repo-one.git".into(),
        ..Default::default()
    };
    let lib2 = Library {
        id: "remote-2".into(),
        kind: "folder".into(),
        title: "我的自定义名".into(),
        source: root2.to_string_lossy().into_owned(),
        remote: "https://example.com/org/repo-two.git".into(),
        custom_title: true,
        ..Default::default()
    };
    std::fs::write(
        cfg.join("libraries.json"),
        serde_json::to_vec(&serde_json::json!({ "libraries": [&lib1, &lib2] })).unwrap(),
    ).unwrap();

    let state = AppState::new(cfg, data.clone());
    // lib1 adopted standard ID + title, recorded old ID in id_fallbacks, renamed repos/remote -> repos/std-lib
    let got1 = state.library("std-lib").unwrap();
    assert_eq!(got1.id, "std-lib");
    assert_eq!(got1.title, "标准公共库");
    assert_eq!(got1.id_fallbacks, vec!["remote".to_string()]);
    // Subsequent upstream `.meta.json` title updates keep syncing when custom_title is false.
    std::fs::write(
        root1.join(".meta.json"),
        r#"{"." : {"id": "std-lib", "title": "标准公共库 V2"}}"#,
    ).unwrap();
    let sync2 = state.sync_folder_library_identity("std-lib").unwrap();
    assert!(sync2.title_changed);
    assert_eq!(state.library("std-lib").unwrap().title, "标准公共库 V2");
    // Old ID still resolves via id_fallbacks!
    assert_eq!(state.library("remote").unwrap().id, "std-lib");
    assert!(!data.join("repos/remote").exists());
    assert!(data.join("repos/std-lib/index/rebuild-required").exists());

    // lib2 adopted standard ID, but kept user's custom title
    let got2 = state.library("std-lib-2").unwrap();
    assert_eq!(got2.title, "我的自定义名");
    assert_eq!(state.library("remote-2").unwrap().id, "std-lib-2");

    drop(state);
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn sync_folder_library_identity_migrates_personal_data_and_renames_open_index() {
    let tmp = std::env::temp_dir().join(format!("sl_id_migrate_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root = tmp.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.md"), "hello world\n").unwrap();

    let cfg = tmp.join("cfg");
    let data = tmp.join("data");
    std::fs::create_dir_all(&cfg).unwrap();
    let lib = Library {
        id: "remote".into(),
        kind: "folder".into(),
        title: "repo".into(),
        source: root.to_string_lossy().into_owned(),
        exts: vec!["md".into()],
        remote: "https://example.com/org/repo.git".into(),
        ..Default::default()
    };
    std::fs::write(
        cfg.join("libraries.json"),
        serde_json::to_vec(&serde_json::json!({ "libraries": [&lib] })).unwrap(),
    )
    .unwrap();

    let state = AppState::new(cfg, data.clone());
    // Build a real Tantivy index and hold it open in `state.indexes`.
    let dir = state.index_dir("remote");
    let f = state.folder(&lib).unwrap();
    let files = f.files();
    let meta = serde_json::json!({ "kind": "folder", "data_version": f.fingerprint(&files) });
    let docs = f.docs_with_properties(&files, None, |_| {});
    smart_library_core::search::build_index_with_stage(
        &dir,
        meta,
        files.len(),
        docs,
        &props::Overlay::default(),
        |_, _| {},
        &mut |_: &str| {},
    )
    .unwrap();
    assert!(state.index("remote").is_some());

    // Add personal data under the old ID.
    let mut dims = props::Dims::new();
    dims.insert("tags".into(), vec!["重要".into()]);
    state.props.set("remote", None, "a.md", &dims).unwrap();
    state.props.set_aliases("remote", None, "a.md", &["旧别名".into()]).unwrap();
    state.marks.set_node_tags("remote", None, "a.md", "a", "repo", &["书签标签".into()]).unwrap();
    state.history.touch("remote", "a.md", None, "a").unwrap();
    state.snapshots.create("remote", "a.md", "manual", "v1", "md", "hello").unwrap();

    // Upstream adds a standard ID in root `.meta.json`.
    std::fs::write(root.join(".meta.json"), r#"{"." : {"id": "std-migrated"}}"#).unwrap();
    let sync = state.sync_folder_library_identity("remote").unwrap();
    assert!(sync.id_changed);
    assert_eq!(sync.new_id, "std-migrated");

    // Index directory must have been renamed cleanly even on Windows.
    assert!(!data.join("repos/remote").exists());
    assert!(data.join("repos/std-migrated/index/rebuild-required").exists());

    // Personal data must be accessible under the new ID.
    assert_eq!(state.props.get("std-migrated", None, "a.md").unwrap().get("tags"), Some(&vec!["重要".to_string()]));
    assert_eq!(state.props.aliases("std-migrated", None, "a.md").unwrap(), vec!["旧别名"]);
    assert_eq!(state.marks.node_tags("std-migrated", None, "a.md").unwrap(), vec!["书签标签"]);
    assert!(state.history.list("", 10).unwrap().iter().any(|h| h.lib == "std-migrated" && h.path == "a.md"));
    assert_eq!(state.snapshots.list("std-migrated", "a.md").unwrap().len(), 1);

    drop(state);
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn sync_folder_library_identity_skips_migration_when_target_has_personal_data() {
    let tmp = std::env::temp_dir().join(format!("sl_id_conflict_skip_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root = tmp.join("repo-copy");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.md"), "hello\n").unwrap();
    std::fs::write(root.join(".meta.json"), r#"{".": {"id": "abc"}}"#).unwrap();

    let cfg = tmp.join("cfg");
    let data = tmp.join("data");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let lib = Library {
        id: "abc-2".into(),
        kind: "folder".into(),
        title: "repo-copy".into(),
        source: root.to_string_lossy().into_owned(),
        exts: vec!["md".into()],
        ..Default::default()
    };
    std::fs::write(
        cfg.join("libraries.json"),
        serde_json::to_vec(&serde_json::json!({ "libraries": [&lib] })).unwrap(),
    )
    .unwrap();

    // Pre-populate personal data for both `abc` (left behind after unbinding) and `abc-2`.
    let props_db = props::Props::open(&data.join("props.db")).unwrap();
    let mut dims_abc = props::Dims::new();
    dims_abc.insert("tags".into(), vec!["旧库标签".into()]);
    props_db.set("abc", None, "a.md", &dims_abc).unwrap();
    let mut dims_abc2 = props::Dims::new();
    dims_abc2.insert("tags".into(), vec!["副本标签".into()]);
    props_db.set("abc-2", None, "a.md", &dims_abc2).unwrap();
    drop(props_db);

    let marks_db = Marks::open(&data.join("marks.db")).unwrap();
    marks_db.set_node_tags("abc", None, "a.md", "a", "abc", &["旧收藏".into()]).unwrap();
    marks_db.set_node_tags("abc-2", None, "a.md", "a", "abc-2", &["副本收藏".into()]).unwrap();
    drop(marks_db);

    // AppState::new runs startup identity sync; it must NOT overwrite `abc`'s data.
    let state = AppState::new(cfg, data);
    assert_eq!(state.libraries.read().unwrap()[0].id, "abc-2");
    assert_eq!(
        state.props.get("abc", None, "a.md").unwrap().get("tags"),
        Some(&vec!["旧库标签".to_string()])
    );
    // `abc-2`'s personal data stays under `abc-2` (may be keyed by migrated node_id).
    let abc2_props = state.props.all("abc-2").unwrap();
    assert!(
        abc2_props
            .iter()
            .any(|(_, _, d)| d.get("tags").is_some_and(|t| t.iter().any(|v| v == "副本标签"))),
        "abc-2 tags missing: {:?}",
        abc2_props
    );
    assert_eq!(state.marks.node_tags("abc", None, "a.md").unwrap(), vec!["旧收藏"]);

    // Direct `props.rekey_lib` must fail instead of silently overwriting a conflicting key.
    state.props.set("abc-2", None, "a.md", &dims_abc2).unwrap();
    assert!(state.props.rekey_lib("abc-2", "abc").is_err());
    assert_eq!(
        state.props.get("abc", None, "a.md").unwrap().get("tags"),
        Some(&vec!["旧库标签".to_string()])
    );

    drop(state);
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn sync_folder_library_identity_rolls_back_dbs_and_repo_when_save_registry_fails() {
    let tmp = std::env::temp_dir().join(format!("sl_id_save_fail_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root = tmp.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.md"), "hello\n").unwrap();

    let cfg = tmp.join("cfg");
    let data = tmp.join("data");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let lib = Library {
        id: "remote".into(),
        kind: "folder".into(),
        title: "repo".into(),
        source: root.to_string_lossy().into_owned(),
        exts: vec!["md".into()],
        ..Default::default()
    };
    std::fs::write(
        cfg.join("libraries.json"),
        serde_json::to_vec(&serde_json::json!({ "libraries": [&lib] })).unwrap(),
    )
    .unwrap();

    let state = AppState::new(cfg.clone(), data.clone());
    let repo_dir = data.join("repos").join("remote").join("index");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(repo_dir.join("smart-library-index.json"), b"{}").unwrap();

    let mut dims = props::Dims::new();
    dims.insert("tags".into(), vec!["个人标签".into()]);
    state.props.set("remote", None, "a.md", &dims).unwrap();
    state.marks.set_node_tags("remote", None, "a.md", "a", "repo", &["书签".into()]).unwrap();
    state.history.touch("remote", "a.md", None, "a").unwrap();
    state.snapshots.create("remote", "a.md", "manual", "v1", "md", "hello").unwrap();

    // Pre-populate MCP `denied_libs` with `std-rollback` only (not `remote`).
    // Rolling back a failed migration must NOT move `std-rollback` onto `remote`.
    let mcp_cfg = crate::mcp_server::McpConfig {
        denied_libs: vec!["std-rollback".into()],
        ..Default::default()
    };
    mcp_cfg.save(&cfg).unwrap();

    // Inject a real `save_registry()` write failure by turning `libraries.json.tmp` into a directory.
    let blocker = cfg.join("libraries.json.tmp");
    std::fs::create_dir_all(&blocker).unwrap();

    std::fs::write(root.join(".meta.json"), r#"{".": {"id": "std-rollback", "title": "新标题"}}"#).unwrap();
    assert!(state.sync_folder_library_identity("remote").is_err());

    // Everything must be rolled back to `remote` so personal data is never orphaned,
    // and MCP `denied_libs` must remain untouched.
    assert_eq!(
        crate::mcp_server::McpConfig::load(&cfg).denied_libs,
        vec!["std-rollback".to_string()]
    );
    assert_eq!(state.libraries.read().unwrap()[0].id, "remote");
    assert_eq!(state.libraries.read().unwrap()[0].title, "repo");
    assert!(!state.props.has_lib("std-rollback").unwrap());
    assert!(!state.marks.has_lib("std-rollback").unwrap());
    assert!(!state.history.has_lib("std-rollback").unwrap());
    assert!(!state.snapshots.has_lib("std-rollback").unwrap());
    assert_eq!(
        state.props.get("remote", None, "a.md").unwrap().get("tags"),
        Some(&vec!["个人标签".to_string()])
    );
    assert_eq!(state.marks.node_tags("remote", None, "a.md").unwrap(), vec!["书签"]);
    assert!(data.join("repos/remote/index/smart-library-index.json").is_file());
    assert!(!data.join("repos/remote/index/rebuild-required").exists());
    assert!(!data.join("repos/std-rollback").exists());

    // Once the disk issue clears, retrying migration succeeds cleanly.
    std::fs::remove_dir_all(&blocker).unwrap();
    let sync = state.sync_folder_library_identity("remote").unwrap();
    assert!(sync.id_changed);
    assert_eq!(sync.new_id, "std-rollback");
    assert_eq!(
        state.props.get("std-rollback", None, "a.md").unwrap().get("tags"),
        Some(&vec!["个人标签".to_string()])
    );

    drop(state);
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn sync_folder_meta_only_advances_data_version_for_library_rename() {
    let tmp = std::env::temp_dir().join(format!("sl_meta_only_sync_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root = tmp.join("notes");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.md"), "hello\n").unwrap();

    let cfg = tmp.join("cfg");
    let data = tmp.join("data");
    std::fs::create_dir_all(&cfg).unwrap();
    let lib = Library {
        id: "rwlib".into(),
        kind: "folder".into(),
        title: "notes".into(),
        source: root.to_string_lossy().into_owned(),
        exts: vec!["md".into()],
        writable: true,
        ..Default::default()
    };
    std::fs::write(
        cfg.join("libraries.json"),
        serde_json::to_vec(&serde_json::json!({ "libraries": [&lib] })).unwrap(),
    )
    .unwrap();

    let state = AppState::new(cfg, data);
    let dir = state.index_dir("rwlib");
    let f = state.folder(&lib).unwrap();
    let files = f.files();
    let overlay = state.props.overlay("rwlib").unwrap();
    let meta = serde_json::json!({ "kind": "folder", "data_version": f.fingerprint(&files) });
    let docs = f.docs_with_properties(&files, Some(&overlay), |_| {});
    smart_library_core::search::build_index_with_stage(
        &dir,
        meta,
        files.len(),
        docs,
        &props::Overlay::default(),
        |_, _| {},
        &mut |_: &str| {},
    )
    .unwrap();
    let snap = index_cmds::folder_snapshot_map(&f, &files, &overlay);
    index_cmds::save_folder_snapshot(&dir, &snap);

    // Simulate renaming the writable library (writes root `.meta.json` with both id and title).
    let mut renamed = lib.clone();
    renamed.title = "重命名后的库".into();
    super::persist_folder_library_identity(&state, &renamed);
    let new_ver = f.fingerprint(&f.files());
    assert_eq!(SearchIndex::data_version(&dir).as_deref(), Some(new_ver.as_str()));
    let meta = folder::read_library_meta(&root);
    assert_eq!(meta.id.as_deref(), Some("rwlib"));
    assert_eq!(meta.title.as_deref(), Some("重命名后的库"));

    drop(state);
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn prepare_writable_folder_persists_library_id_and_title_in_empty_root() {
    let tmp = std::env::temp_dir().join(format!("sl_writable_root_meta_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root = tmp.join("local-git-repo");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    let lib = Library {
        id: "public-notes".into(),
        kind: "folder".into(),
        title: "公共笔记库".into(),
        source: root.to_string_lossy().into_owned(),
        exts: vec!["md".into()],
        writable: true,
        ..Default::default()
    };
    let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
    state.libraries.write().unwrap().push(lib.clone());

    super::prepare_writable_folder(&state, &lib);

    assert!(root.join(".meta.json").is_file());
    let meta = folder::read_library_meta(&root);
    assert_eq!(meta.id.as_deref(), Some("public-notes"));
    assert_eq!(meta.title.as_deref(), Some("公共笔记库"));

    drop(state);
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn resolve_display_title_uses_chapter_parent_and_respects_override() {
    let tmp = std::env::temp_dir().join(format!("sl_display_title_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root = tmp.join("books");
    std::fs::create_dir_all(root.join("book1")).unwrap();
    std::fs::write(root.join("book1/00.md"), "序言\n").unwrap();
    std::fs::write(root.join("book1/appendix.md"), "附录\n").unwrap();
    std::fs::write(
        root.join("book1/.meta.json"),
        r#"{"." : {"title": "大圆满心性休息", "is_chapter": true}, "list": [{"name": "00.md", "title": "序"}, {"name": "appendix.md", "title": "独立附录", "is_chapter": false}]}"#,
    )
    .unwrap();

    let lib = Library {
        id: "books-lib".into(),
        kind: "folder".into(),
        title: "典籍".into(),
        source: root.to_string_lossy().into_owned(),
        exts: vec!["md".into()],
        writable: true,
        ..Default::default()
    };
    let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
    state.libraries.write().unwrap().push(lib.clone());

    let ch = state.resolve_display_title(&lib, None, "book1/00.md", "fallback");
    assert_eq!(ch.title, "序");
    assert_eq!(ch.parent.as_deref(), Some("大圆满心性休息"));
    assert_eq!(ch.pretty(), "大圆满心性休息 - 序");

    let ov = state.resolve_display_title(&lib, None, "book1/appendix.md", "fallback");
    assert_eq!(ov.title, "独立附录");
    assert_eq!(ov.parent, None);
    assert_eq!(ov.pretty(), "独立附录");

    drop(state);
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn note_index_recovers_saved_changes_after_restart() {
    let tmp = std::env::temp_dir().join(format!("sl_notes_index_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let lib = Library {
        id: "notes-1".into(),
        kind: "notes".into(),
        title: "测试笔记".into(),
        source: String::new(),
        tree: String::new(),
        exts: vec![],
        max_mb: 0,
        writable: true,
        remote: String::new(),
        ..Default::default()
    };
    let open = || AppState::new(tmp.join("cfg"), tmp.join("data"));
    {
        let state = open();
        let store = state.notes(&lib).unwrap();
        let parent = store.create(None, "原分类", "").unwrap();
        let child = store.create(Some(parent), "子文档", "原始正文").unwrap();
        let gone = store.create(Some(parent), "已删文档", "删除样本").unwrap();
        store.create(Some(parent), "未改动子文档", "其他正文").unwrap();
        let batch = store.index_changes(None).unwrap().unwrap();
        let docs = notes::docs(&batch.rows, &lib.title);
        smart_library_core::search::build_index(
            &state.index_dir(&lib.id),
            serde_json::json!({"data_version": "4:123:12"}),
            docs.len(), docs.into_iter().map(Ok), &Default::default(), |_, _| {},
        ).unwrap();
        state.sync_notes_index(&lib, &state.index_dir(&lib.id)).unwrap();
        store.update(parent, Some("新分类"), None).unwrap();
        store.update(child, None, Some("保存正文")).unwrap();
        store.delete(gone).unwrap();
    }
    {
        let state = open();
        let dir = state.index_dir(&lib.id);
        assert!(state.flush_dirty(std::slice::from_ref(&lib)));
        assert!(!state.flush_dirty(std::slice::from_ref(&lib)));
        let index = SearchIndex::open(&dir).unwrap();
        for text in ["保存正文", "其他正文"] {
            let result = index.search(&SearchRequest::new(text)).unwrap();
            assert_eq!(result.hits.len(), 1);
            assert_eq!(result.hits[0].book, "新分类");
        }
        for text in ["原始正文", "删除样本"] {
            assert_eq!(index.count(&SearchRequest::new(text)).unwrap(), 0);
        }
    }
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn flush_dirty_preserves_paths_while_building() {
    let tmp = std::env::temp_dir().join(format!("sl_flush_dirty_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
    let lib = Library {
        id: "folder-1".into(),
        kind: "folder".into(),
        title: "测试文件夹".into(),
        source: String::new(),
        tree: String::new(),
        exts: vec![],
        max_mb: 0,
        writable: true,
        remote: String::new(),
        ..Default::default()
    };
    // Simulate an existing index directory and an in-flight build
    let idx_dir = state.index_dir(&lib.id);
    std::fs::create_dir_all(&idx_dir).unwrap();
    std::fs::write(idx_dir.join("smart-library-index.json"), "{}").unwrap();
    state.building.lock().unwrap().insert(lib.id.clone());
    state.mark_dirty(&lib.id, ["42".to_string()]);

    // Calling flush_dirty while building must NOT discard the dirty path
    state.flush_dirty(std::slice::from_ref(&lib));
    assert!(state.dirty.lock().unwrap().get(&lib.id).is_some_and(|s| s.contains("42")));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn degraded_db_never_overwrites_sidecar_meta() {
    let tmp = std::env::temp_dir().join(format!("sl_degraded_db_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let folder_root = tmp.join("folder");
    std::fs::create_dir_all(&folder_root).unwrap();
    let mut dims = Dims::new();
    dims.insert("period".into(), vec!["唐".into()]);
    smart_library_core::sidecar::write(
        &folder_root,
        &smart_library_core::sidecar::Sidecar {
            props: vec![("doc.md".into(), dims)],
            marks: vec![],
        },
    )
    .unwrap();

    let mut state = AppState::new(tmp.join("cfg"), tmp.join("data"));
    state.db_degraded = true;
    state.marks_degraded = true;
    state.props_degraded = true;
    let lib = Library {
        id: "folder-1".into(),
        kind: "folder".into(),
        title: "文件夹".into(),
        source: folder_root.to_string_lossy().into_owned(),
        tree: String::new(),
        exts: vec!["md".into()],
        max_mb: 0,
        writable: true,
        remote: String::new(),
        ..Default::default()
    };
    state.libraries.write().unwrap().push(lib.clone());
    state.sidecar_sync(&lib.id);
    assert!(state.sidecar_write(&lib).is_err());

    // Existing meta.json on disk must still contain the original property
    let sc = smart_library_core::sidecar::read(&folder_root, &lib.id).unwrap().unwrap();
    assert_eq!(sc.props.len(), 1);
    assert_eq!(sc.props[0].0, "doc.md");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn external_action_url_requires_matching_token() {
    let token = next_external_token(1);
    let forged = tauri::Url::parse("http://smartlib-action.localhost/?data=%7B%22type%22%3A%22diary%22%7D").unwrap();
    assert!(parse_external_action_url(&forged, &token).is_none());

    let wrong = tauri::Url::parse("http://smartlib-action.localhost/?token=wrong&data=%7B%22type%22%3A%22diary%22%7D").unwrap();
    assert!(parse_external_action_url(&wrong, &token).is_none());

    let valid = tauri::Url::parse(&format!(
        "http://smartlib-action.localhost/?token={token}&data=%7B%22type%22%3A%22search%22%2C%22text%22%3A%22%E5%9B%9B%E8%B0%9B%22%7D"
    ))
    .unwrap();
    let parsed = parse_external_action_url(&valid, &token).unwrap();
    assert_eq!(parsed.get("type").and_then(|v| v.as_str()), Some("search"));
    assert_eq!(parsed.get("text").and_then(|v| v.as_str()), Some("四谛"));
}

#[test]
fn sidecar_enable_migrates_aliases_and_tags_dim_while_keeping_user_marks() {
    let tmp = std::env::temp_dir().join(format!("sl_alias_tag_mig_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root = tmp.join("folder");
    std::fs::create_dir_all(root.join("专题")).unwrap();
    std::fs::write(root.join("专题/文章.md"), "内容").unwrap();
    std::fs::write(
        root.join("专题/.meta.json"),
        r#"{"list": [{"name": "文章.md", "aliases": ["旧别名"]}]}"#,
    )
    .unwrap();

    let mut lib = Library {
        id: "folder-meta-at".into(),
        kind: "folder".into(),
        title: "别名标签迁移库".into(),
        source: root.to_string_lossy().into_owned(),
        tree: String::new(),
        exts: vec!["md".into()],
        max_mb: 0,
        writable: false,
        remote: String::new(),
        ..Default::default()
    };
    let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
    // Document-level props (`tags` dim) and `aliases` set while read-only
    state.props.set(&lib.id, None, "专题", &Dims::from([("tags".into(), vec!["禅宗".into()])])).unwrap();
    state.props.set_aliases(&lib.id, None, "专题/文章.md", &["本地别名".into()]).unwrap();
    // User-level marks (personal node mark + bookmark)
    state.marks.set_node_tags(&lib.id, None, "专题/文章.md", "文章", &lib.title, &["待读".into()]).unwrap();
    state.marks.add(
        &smart_library_core::marks::MarkNew {
            kind: "bookmark".into(),
            lib: lib.id.clone(),
            node_id: String::new(),
            path: "专题/文章.md".into(),
            book_id: None,
            lb: Some("1".into()),
            quote: String::new(),
            note: "我的书签".into(),
            doc_title: "文章".into(),
            lib_title: lib.title.clone(),
            author: String::new(),
        },
        &["个人书签标签".into()],
    ).unwrap();

    // Read-only merges `.meta.json` + local DB for aliases
    assert_eq!(
        state.folder_node_aliases(&lib, None, "专题/文章.md"),
        vec!["旧别名".to_string(), "本地别名".to_string()]
    );
    assert_eq!(
        state.library_aliases(&lib).get(&(String::new(), "专题/文章.md".to_string())),
        Some(&vec!["旧别名".to_string(), "本地别名".to_string()])
    );

    // Switch read-only -> writable: `tags` dim & `aliases` migrate into `.meta.json`,
    // while user-level marks (both `node` and `bookmark`) stay in `marks.db` and `.smart-library/meta.json`
    lib.writable = true;
    state.sidecar_enable(&lib).unwrap();

    let meta: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("专题/.meta.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(meta["."]["tags"], "禅宗");
    assert_eq!(meta["list"][0]["aliases"], serde_json::json!(["旧别名", "本地别名"]));
    assert!(state.props.all(&lib.id).unwrap().is_empty());
    assert!(state.props.all_aliases(&lib.id).unwrap().is_empty());
    assert_eq!(state.marks.node_tags(&lib.id, None, "专题/文章.md").unwrap(), vec!["待读"]);

    let sc = smart_library_core::sidecar::read(&root, &lib.id).unwrap().unwrap();
    assert!(sc.props.is_empty());
    assert_eq!(sc.marks.len(), 2);

    // Fresh read-only clone sees the synced `aliases` and inherited `tags` dim from `.meta.json`
    let clone_state = AppState::new(tmp.join("cfg2"), tmp.join("data2"));
    let clone_lib = Library {
        id: "clone-lib".into(),
        writable: false,
        remote: "https://example.com/org/repo.git".into(),
        ..lib.clone()
    };
    assert_eq!(
        clone_state.folder_node_aliases(&clone_lib, None, "专题/文章.md"),
        vec!["旧别名".to_string(), "本地别名".to_string()]
    );
    let clone_folder = clone_state.folder(&clone_lib).unwrap();
    assert_eq!(
        clone_folder.dir_meta_dims("专题/文章.md").unwrap().get("tags"),
        Some(&vec!["禅宗".to_string()])
    );

    drop(clone_state);
    drop(state);
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn snapshots_degraded_blocks_destructive_picture_sweep() {
    let tmp = std::env::temp_dir().join(format!("sl-snap-degraded-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let cfg = tmp.join("config");
    let data = tmp.join("data");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    // Make snapshots.db a directory so SnapshotStore::open fails and degrades to in-memory
    std::fs::create_dir_all(data.join("snapshots.db")).unwrap();

    let state = AppState::new(cfg, data);
    assert!(state.snapshots_degraded, "snapshots_degraded must be true when snapshots.db fails to open");
    let lib = Library {
        id: "notes-1".into(),
        title: "笔记".into(),
        kind: "notes".into(),
        writable: true,
        ..Default::default()
    };
    assert!(state.sweep_pictures(&lib, 0).is_err());

    drop(state);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn writable_folder_lock_prevents_concurrent_mount_across_instances() {
    let tmp = std::env::temp_dir().join(format!("sl-folder-lock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let folder_dir = tmp.join("shared-folder");
    std::fs::create_dir_all(&folder_dir).unwrap();
    std::fs::write(folder_dir.join("note.md"), "# 共享目录").unwrap();

    let s1 = AppState::new(tmp.join("cfg1"), tmp.join("data1"));
    let s2 = AppState::new(tmp.join("cfg2"), tmp.join("data2"));
    let lib = Library {
        id: "f1".into(),
        kind: "folder".into(),
        title: "共享".into(),
        source: folder_dir.to_string_lossy().into_owned(),
        writable: true,
        ..Default::default()
    };

    assert!(s1.folder(&lib).is_ok(), "first instance mounts writable folder");
    let err = s2.folder(&lib).err().expect("second instance must be blocked while first holds lock");
    assert!(err.contains("已有另一个 Smart Library 实例"), "unexpected err: {err}");

    // Releasing the lock (as on unbind or switching to read-only) unblocks instance 2
    s1.release_folder_lock(&lib.id);
    assert!(s2.folder(&lib).is_ok(), "second instance succeeds after lock release");

    drop(s2);
    drop(s1);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn relink_supports_in_place_reload_and_sibling_bookcase_upgrade() {
    let tmp = std::env::temp_dir().join(format!("sl-relink-upgrade-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let write_bookcase = |dir: &Path, version: &str| {
        std::fs::create_dir_all(dir.join("a/LZ")).unwrap();
        std::fs::write(
            dir.join("index.xml"),
            format!("<root><metadata><version>{version}</version><date>2026-01-01</date></metadata></root>"),
        )
        .unwrap();
        std::fs::write(dir.join("bookdata.txt"), "T\t大正藏\n").unwrap();
        std::fs::write(dir.join("catalog.txt"), "T01,T0001,1,長阿含經,1\n").unwrap();
        std::fs::write(dir.join("spine.txt"), "T01n0001_001.xml\n").unwrap();
        let bulei_nav = r#"<nav><span>部類</span><ol><li><a href="XML/T/T01/T01n0001_001.xml">長阿含經</a></li></ol></nav>"#;
        let lz_nav = r#"<nav><span>LZ</span><ol><li><a href="a/LZ/doc1.html">文章一</a></li></ol></nav>"#;
        let menu_nav = r#"<nav><span>目錄</span><ol><li><a href="bulei_nav.xhtml">部類目錄</a></li><li><a href="lz_nav.xhtml">LZ 典籍</a></li></ol></nav>"#;
        std::fs::write(dir.join("bulei_nav.xhtml"), bulei_nav).unwrap();
        std::fs::write(dir.join("simple_nav.xhtml"), bulei_nav).unwrap();
        std::fs::write(dir.join("advance_nav.xhtml"), bulei_nav).unwrap();
        std::fs::write(dir.join("lz_nav.xhtml"), lz_nav).unwrap();
        std::fs::write(dir.join("menu_nav.xhtml"), menu_nav).unwrap();
        std::fs::write(dir.join("a/LZ/doc1.html"), "<html><body>内容</body></html>").unwrap();
    };
    let bc_v1 = tmp.join("bookcase-v1");
    let bc_v2 = tmp.join("bookcase-v2");
    write_bookcase(&bc_v1, "2024.R1");
    write_bookcase(&bc_v2, "2026.R1");
    let v1_str = folder::strip_win_prefix(&std::fs::canonicalize(&bc_v1).unwrap().to_string_lossy());
    let v2_str = folder::strip_win_prefix(&std::fs::canonicalize(&bc_v2).unwrap().to_string_lossy());

    let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
    {
        let mut libs = state.libraries.write().unwrap();
        libs.push(Library {
            id: "cbeta".into(),
            kind: "cbeta".into(),
            title: "部類目錄".into(),
            source: v1_str.clone(),
            tree: "bulei".into(),
            ..Default::default()
        });
        libs.push(Library {
            id: "lz".into(),
            kind: "html".into(),
            title: "LZ 典籍".into(),
            source: v1_str.clone(),
            tree: "lz".into(),
            ..Default::default()
        });
    }
    state.save_registry().unwrap();
    state.history.touch("cbeta", "T01n0001_001", Some("T0001"), "長阿含經").unwrap();

    // Seed existing index + titles cache
    for id in ["cbeta", "lz"] {
        let repo = tmp.join("data/repos").join(id);
        std::fs::create_dir_all(repo.join("index")).unwrap();
        std::fs::write(repo.join("index/smart-library-index.json"), b"{}").unwrap();
        std::fs::write(repo.join("titles.bin"), b"old-titles").unwrap();
    }

    // 1. In-place upgrade at the same path reloads the bookcase and invalidates caches
    write_bookcase(&bc_v1, "2025.R1");
    let updated = relink_library_inner(&state, "cbeta", &v1_str, true).unwrap();
    assert_eq!(updated, vec!["cbeta".to_string(), "lz".to_string()]);
    assert!(!tmp.join("data/repos/cbeta/titles.bin").exists());
    assert!(!tmp.join("data/repos/lz/titles.bin").exists());
    assert!(tmp.join("data/repos/cbeta/index/rebuild-required").is_file());
    assert!(tmp.join("data/repos/lz/index/rebuild-required").is_file());
    assert_eq!(state.source(&v1_str).unwrap().version, "2025.R1");

    // 2. Relink to a new path upgrades both primary CBETA and sibling HTML library together
    let updated2 = relink_library_inner(&state, "cbeta", &v2_str, true).unwrap();
    assert_eq!(updated2, vec!["cbeta".to_string(), "lz".to_string()]);
    assert_eq!(state.library("cbeta").unwrap().source, v2_str);
    assert_eq!(state.library("lz").unwrap().source, v2_str);
    assert!(state.history.list("", 10).unwrap().iter().any(|h| h.lib == "cbeta"));

    drop(state);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn relink_folder_syncs_root_meta_id_and_migrates_references_immediately() {
    let tmp = std::env::temp_dir().join(format!("sl_relink_folder_meta_id_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let old_dir = tmp.join("old-folder");
    let new_dir = tmp.join("new-folder");
    std::fs::create_dir_all(&old_dir).unwrap();
    std::fs::create_dir_all(&new_dir).unwrap();
    std::fs::write(old_dir.join("note.md"), "# 旧内容\n").unwrap();
    std::fs::write(new_dir.join("note.md"), "# 新内容\n").unwrap();
    std::fs::write(
        new_dir.join(".meta.json"),
        r#"{".":{"id":"longzlib","title":"乾隆大藏经h5"}}"#,
    )
    .unwrap();

    let old_src = folder::canonical(&old_dir.to_string_lossy()).unwrap();
    let new_src = folder::canonical(&new_dir.to_string_lossy()).unwrap();

    let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
    {
        let mut libs = state.libraries.write().unwrap();
        libs.push(Library {
            id: "remote".into(),
            kind: "folder".into(),
            title: "old-folder".into(),
            source: old_src.clone(),
            writable: true,
            ..Default::default()
        });
    }
    state.save_registry().unwrap();
    // Seed personal records and repo dir under old ID `remote`.
    state.history.touch("remote", "note.md", None, "旧内容").unwrap();
    state
        .marks
        .set_node_tags("remote", None, "note.md", "旧内容", "old-folder", &["重要".into()])
        .unwrap();
    state
        .snapshots
        .create("remote", "note.md", "manual", "v1", "md", "# 旧内容\n")
        .unwrap();
    let old_repo = tmp.join("data/repos/remote/index");
    std::fs::create_dir_all(&old_repo).unwrap();
    std::fs::write(old_repo.join("smart-library-index.json"), b"{}").unwrap();

    // Relink to new directory containing `.meta.json` with `"id": "longzlib"`.
    let updated = relink_library_inner(&state, "remote", &new_src, false).unwrap();
    assert_eq!(updated, vec!["longzlib".to_string()]);

    // Immediately (without restart) the registry, fallback, personal DBs, repo dir,
    // and writable folder instance lock are all migrated to `longzlib`.
    let lib = state.library("longzlib").unwrap();
    assert_eq!(lib.id, "longzlib");
    assert_eq!(lib.source, new_src);
    assert_eq!(lib.id_fallbacks, vec!["remote".to_string()]);
    assert_eq!(state.library("remote").unwrap().id, "longzlib");
    assert!(state.history.list("", 10).unwrap().iter().all(|h| h.lib == "longzlib"));
    assert!(state
        .marks
        .list(&smart_library_core::marks::MarkFilter::default(), 10)
        .unwrap()
        .iter()
        .all(|m| m.lib == "longzlib"));
    let note_nid = state.resolve_to_node_id("longzlib", None, "note.md").unwrap();
    assert!(
        !state.snapshots.list("longzlib", &note_nid).unwrap().is_empty()
            || !state.snapshots.list("longzlib", "note.md").unwrap().is_empty()
    );
    assert!(!tmp.join("data/repos/remote").exists());
    assert!(tmp.join("data/repos/longzlib/index/rebuild-required").is_file());
    {
        let locks = state.folder_locks.lock().unwrap();
        assert!(!locks.contains_key("remote"));
        assert!(locks.contains_key("longzlib"));
    }

    drop(state);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn reject_internal_app_path_blocks_nonexistent_nested_dirs_and_traversal() {
    let tmp = std::env::temp_dir().join(format!(
        "smart-library-internal-path-guard-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let cfg = tmp.join("cfg");
    let data = tmp.join("data");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let mut state = AppState::new(cfg.clone(), data.clone());

    assert!(reject_internal_app_path(&data.join("newsub").join("deep").join("out.smartbak"), &state, "备份").is_err());
    assert!(reject_internal_app_path(&cfg.join("nested").join("mcp.json"), &state, "导出").is_err());
    assert!(reject_internal_app_path(&tmp.join("outside").join("..").join("data").join("nested").join("x.smartlib"), &state, "导出").is_err());
    assert!(reject_internal_app_path(&tmp.join("exports").join("ok.smartlib"), &state, "导出").is_ok());

    // Relative paths must anchor against current_dir rather than bypassing the check.
    let prev_cfg = std::mem::replace(&mut state.config_dir, std::env::current_dir().unwrap());
    assert!(reject_internal_app_path(Path::new("nonexistent-sub/out.smartbak"), &state, "备份").is_err());
    state.config_dir = prev_cfg;

    // Symlink pointing inside data_dir followed by `..` must still resolve inside data_dir.
    let inner_sub = data.join("sub");
    std::fs::create_dir_all(&inner_sub).unwrap();
    let link_path = tmp.join("link_to_data_sub");
    #[cfg(unix)]
    let link_res = std::os::unix::fs::symlink(&inner_sub, &link_path);
    #[cfg(windows)]
    let link_res = std::os::windows::fs::symlink_dir(&inner_sub, &link_path);
    if link_res.is_ok() {
        assert!(
            reject_internal_app_path(&link_path.join("..").join("settings.json"), &state, "读取文本").is_err(),
            "symlink into internal dir followed by `..` must be blocked"
        );
    }

    drop(state);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn external_window_nav_allowed_blocks_ipv4_mapped_and_link_local_ipv6() {
    for blocked in [
        "http://localhost:3000/",
        "http://127.0.0.1:8080/",
        "http://169.254.169.254/latest/meta-data/",
        "http://[::1]:8080/",
        "http://[::ffff:127.0.0.1]:8080/",
        "http://[::ffff:169.254.169.254]/",
        "http://[fe80::1]/",
    ] {
        let url = tauri::Url::parse(blocked).unwrap();
        assert!(!external_window_nav_allowed(&url), "must block {blocked}");
    }
    for allowed in [
        "https://example.com/path",
        "https://[2606:2800:220:1:248:1893:25c8:1946]/",
    ] {
        let url = tauri::Url::parse(allowed).unwrap();
        assert!(external_window_nav_allowed(&url), "must allow {allowed}");
    }
}

#[test]
fn zim_title_store_with_rejects_unbound_library_without_caching() {
    let tmp = std::env::temp_dir().join(format!(
        "smart-library-zim-unbound-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let cfg = tmp.join("cfg");
    let data = tmp.join("data");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let state = AppState::new(cfg, data.clone());
    let lib = Library {
        id: "gone-zim".into(),
        kind: "zim".into(),
        title: "Gone ZIM".into(),
        source: tmp.join("missing.zim").to_string_lossy().into_owned(),
        tree: String::new(),
        exts: Vec::new(),
        max_mb: 0,
        writable: false,
        remote: String::new(),
        cloned_by_app: false,
        id_fallbacks: Vec::new(),
        custom_title: false,
    };
    assert!(state.zim_title_store_with(&lib, None).is_err());
    assert!(!state.zim_title_stores.read().unwrap().contains_key("gone-zim"));
    assert!(!data.join("repos").join("gone-zim").exists());

    drop(state);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn unbind_library_preserves_personal_data_when_registry_save_fails() {
    let tmp = std::env::temp_dir().join(format!(
        "smart-library-unbind-rollback-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let cfg = tmp.join("cfg");
    let data = tmp.join("data");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let state = AppState::new(cfg.clone(), data.clone());
    let lib = Library {
        id: "notes-keep".into(),
        kind: "notes".into(),
        title: "My Notes".into(),
        source: String::new(),
        tree: String::new(),
        exts: Vec::new(),
        max_mb: 0,
        writable: true,
        remote: String::new(),
        cloned_by_app: false,
        id_fallbacks: Vec::new(),
        custom_title: false,
    };
    state.libraries.write().unwrap().push(lib);
    state.save_registry().unwrap();

    let mut dims = props::Dims::new();
    dims.insert("tags".into(), vec!["个人标签".into()]);
    state.props.set("notes-keep", None, "1", &dims).unwrap();
    state.history.touch("notes-keep", "1", None, "笔记一").unwrap();
    state.snapshots.create("notes-keep", "1", "manual", "v1", "md", "body").unwrap();

    // Force `save_registry()` to fail.
    let blocker = cfg.join("libraries.json.tmp");
    std::fs::create_dir_all(&blocker).unwrap();

    assert!(unbind_library_inner(&state, "notes-keep", false).is_err());
    assert!(state.library("notes-keep").is_ok(), "library must stay in memory on save failure");
    assert!(!state.history.list("", 10).unwrap().is_empty(), "history must not be deleted");
    assert!(!state.snapshots.list("notes-keep", "1").unwrap().is_empty(), "snapshots must not be deleted");
    assert!(!state.props.get("notes-keep", None, "1").unwrap().is_empty(), "props must not be deleted");

    let _ = std::fs::remove_dir_all(&blocker);
    drop(state);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn sync_folder_library_identity_preserves_source_overlapping_repos_dir() {
    let tmp = std::env::temp_dir().join(format!(
        "smart-library-id-overlap-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let cfg = tmp.join("cfg");
    let data = tmp.join("data");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let state = AppState::new(cfg.clone(), data.clone());

    let old_repo = data.join("repos").join("old-overlap");
    let src_dir = old_repo.join("user-docs");
    let old_idx = old_repo.join("index");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::create_dir_all(&old_idx).unwrap();
    std::fs::write(src_dir.join("a.md"), "# 原文档\n").unwrap();
    std::fs::write(src_dir.join(".meta.json"), r#"{".": {"id": "new-overlap"}}"#).unwrap();
    std::fs::write(old_idx.join("smart-library-index.json"), b"{}").unwrap();

    state.libraries.write().unwrap().push(Library {
        id: "old-overlap".into(),
        kind: "folder".into(),
        title: "Overlap".into(),
        source: src_dir.to_string_lossy().into_owned(),
        tree: String::new(),
        exts: Vec::new(),
        max_mb: 0,
        writable: false,
        remote: String::new(),
        cloned_by_app: false,
        id_fallbacks: Vec::new(),
        custom_title: false,
    });
    state.save_registry().unwrap();

    let sync = state.sync_folder_library_identity("old-overlap").unwrap();
    assert!(sync.id_changed);
    assert_eq!(sync.new_id, "new-overlap");
    // User source directory inside `repos/old-overlap` MUST stay untouched at its original path.
    assert!(src_dir.join("a.md").is_file(), "user source inside repos/<old_id> must not be moved");
    // App-owned index cache was migrated to `repos/new-overlap/index`.
    assert!(data.join("repos").join("new-overlap").join("index").join("smart-library-index.json").is_file());

    drop(state);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn register_remote_library_rolls_back_memory_when_registry_save_fails() {
    let tmp = std::env::temp_dir().join(format!(
        "smart-library-git-reg-rollback-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let cfg = tmp.join("cfg");
    let data = tmp.join("data");
    let repo_dir = tmp.join("cloned-repo");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(repo_dir.join("doc.md"), "# Doc\n").unwrap();

    let state = AppState::new(cfg.clone(), data.clone());
    let blocker = cfg.join("libraries.json.tmp");
    std::fs::create_dir_all(&blocker).unwrap();

    let res = git_cmds::register_remote_library(
        &state,
        repo_dir.to_string_lossy().into_owned(),
        Some("Remote Repo"),
        Vec::new(),
        0,
        Some("remote-fail"),
        "https://example.com/repo.git".into(),
        true,
    );
    assert!(res.is_err());
    assert!(
        state.libraries.read().unwrap().is_empty(),
        "failed register_remote_library must not leave stale binding in memory"
    );

    let _ = std::fs::remove_dir_all(&blocker);
    drop(state);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn sync_and_unbind_preserve_source_named_index_inside_repos_dir() {
    let tmp = std::env::temp_dir().join(format!(
        "smart-library-index-source-overlap-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let cfg = tmp.join("cfg");
    let data = tmp.join("data");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let state = AppState::new(cfg.clone(), data.clone());

    // Bind a folder library whose source directory is literally `data/repos/old-idx/index`.
    let src_dir = data.join("repos").join("old-idx").join("index");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(src_dir.join("a.md"), "# 用户原文档\n").unwrap();
    std::fs::write(src_dir.join(".meta.json"), r#"{".": {"id": "new-idx"}}"#).unwrap();

    state.libraries.write().unwrap().push(Library {
        id: "old-idx".into(),
        kind: "folder".into(),
        title: "Index Source".into(),
        source: src_dir.to_string_lossy().into_owned(),
        tree: String::new(),
        exts: Vec::new(),
        max_mb: 0,
        writable: false,
        remote: String::new(),
        cloned_by_app: false,
        id_fallbacks: Vec::new(),
        custom_title: false,
    });
    state.save_registry().unwrap();

    // 1. ID migration must NOT move `repos/old-idx/index` as a cache directory.
    let sync = state.sync_folder_library_identity("old-idx").unwrap();
    assert!(sync.id_changed);
    assert_eq!(sync.new_id, "new-idx");
    assert!(src_dir.join("a.md").is_file(), "source named `index` must remain at original path");
    assert!(!data.join("repos").join("new-idx").join("index").exists());

    // 2. Normal unbind (`delete_local = false`) must also never delete `repos/old-idx/index`.
    unbind_library_inner(&state, "new-idx", false).unwrap();
    assert!(src_dir.join("a.md").is_file(), "normal unbind must never delete user source named `index`");

    drop(state);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn check_index_dirs_blocks_source_overlapping_index_dir() {
    let tmp = std::env::temp_dir().join(format!(
        "smart-library-index-guard-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let cfg = tmp.join("cfg");
    let data = tmp.join("data");
    let src_dir = data.join("repos").join("lib-a").join("index");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&src_dir).unwrap();
    let state = AppState::new(cfg, data.clone());
    state.libraries.write().unwrap().push(Library {
        id: "lib-a".into(),
        kind: "folder".into(),
        title: "Lib A".into(),
        source: src_dir.to_string_lossy().into_owned(),
        tree: String::new(),
        exts: Vec::new(),
        max_mb: 0,
        writable: false,
        remote: String::new(),
        cloned_by_app: false,
        id_fallbacks: Vec::new(),
        custom_title: false,
    });
    assert!(
        index_cmds::check_index_dirs_not_overlapping_sources(&state, &src_dir).is_err(),
        "index build must refuse when index dir overlaps a bound source"
    );
    drop(state);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn add_notes_library_rolls_back_on_registry_save_failure_and_retry_succeeds() {
    let tmp = std::env::temp_dir().join(format!(
        "smart-library-add-notes-rollback-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let cfg = tmp.join("cfg");
    let data = tmp.join("data");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let state = AppState::new(cfg.clone(), data.clone());

    let blocker = cfg.join("libraries.json.tmp");
    std::fs::create_dir_all(&blocker).unwrap();
    assert!(add_notes_library(&state, "我的笔记", Some("my-notes")).is_err());
    assert!(state.libraries.read().unwrap().is_empty());
    assert!(!data.join("repos").join("my-notes").exists());

    // Clear the write failure and retry with the exact same title & ID.
    std::fs::remove_dir_all(&blocker).unwrap();
    let created = add_notes_library(&state, "我的笔记", Some("my-notes")).unwrap();
    assert_eq!(created.id, "my-notes");
    assert!(data.join("repos").join("my-notes").join("notes.db").is_file());

    drop(state);
    let _ = std::fs::remove_dir_all(&tmp);
}

use super::*;
use std::fs;

fn make_tmp(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("sl_node_cmds_{}_{}_{}", tag, std::process::id(), nanos));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn readonly_folder_meta_override_and_scheme_a_rename_end_to_end() {
    let root = make_tmp("ro_vt");
    let cfg = root.join("config");
    let data = root.join("data");
    let src = root.join("ro_src");
    fs::create_dir_all(src.join("专题")).unwrap();
    fs::write(src.join("专题/甲.md"), "# 甲\n正文内容A\n").unwrap();
    fs::write(src.join("专题/乙.md"), "# 乙\n正文内容BBBBB\n").unwrap();

    let state = AppState::new(cfg, data);
    let lib = Library {
        id: "ro-lib".into(),
        kind: "folder".into(),
        title: "只读库".into(),
        source: src.to_string_lossy().into_owned(),
        writable: false,
        exts: vec!["md".into()],
        ..Default::default()
    };
    state.libraries.write().unwrap().push(lib.clone());

    // 1. Initial sync without `.meta.json` -> generates virtual-tree.json
    let r1 = state.sync_readonly_virtual_tree(&lib).unwrap();
    assert!(r1.changed);
    assert!(state.virtual_tree_path(&lib.id).is_file());
    let old_a = state.resolve_to_node_id(&lib.id, None, "专题/甲.md").unwrap();
    let old_b = state.resolve_to_node_id(&lib.id, None, "专题/乙.md").unwrap();

    // Attach personal data to `old_a`
    state
        .marks
        .set_node_tags_by_id(&lib.id, &old_a, None, "专题/甲.md", "甲", "只读库", &["重要".into()])
        .unwrap();
    let mut dims = smart_library_core::props::Dims::new();
    dims.insert("tags".into(), vec!["专题".into()]);
    state.props.set_by_id(&lib.id, &old_a, &dims).unwrap();
    state.history.touch_node(&lib.id, &old_a, "专题/甲.md", None, "甲").unwrap();
    state
        .ai_chat
        .save_session_with_node(None, "doc", &lib.id, &old_a, "专题/甲.md", None, "讨论甲", "甲", "[]", "[]")
        .unwrap();

    // 2. External update: `.meta.json` appears in `专题/` giving `甲.md` an authoritative ID,
    //    and `乙.md` is renamed to `乙_重命名.md` (preserving size & mtime).
    let meta_id_a = "naaaabbbbccccdddd";
    fs::write(
        src.join("专题/.meta.json"),
        format!(r#"{{"list":[{{"name":"甲.md","id":"{}"}}]}}"#, meta_id_a),
    )
    .unwrap();
    fs::rename(src.join("专题/乙.md"), src.join("专题/乙_重命名.md")).unwrap();

    let r2 = state.sync_readonly_virtual_tree(&lib).unwrap();
    assert_eq!(r2.rekey_pairs, vec![(old_a.clone(), meta_id_a.to_string())]);
    assert_eq!(r2.migrated, 1);

    // Verify all personal DBs migrated cleanly to `meta_id_a`
    assert_eq!(state.marks.node_tags_by_id(&lib.id, meta_id_a).unwrap(), vec!["重要"]);
    assert_eq!(
        state.props.get_by_id(&lib.id, meta_id_a).unwrap().get("tags"),
        Some(&vec!["专题".to_string()])
    );
    assert!(state.ai_chat.latest_for_node(&lib.id, meta_id_a).unwrap().is_some());
    // Verify old_a deep-link still resolves via persistent VirtualTree alias chain to meta_id_a
    let via_old = state.resolve_from_node_id(&lib.id, &old_a).unwrap();
    assert_eq!(via_old.path, "专题/甲.md");
    assert_eq!(via_old.node_id, meta_id_a);
    // Reload VirtualTree from disk to ensure aliases persisted
    state.virtual_trees.write().unwrap().remove(&lib.id);
    let via_old_reloaded = state.resolve_from_node_id(&lib.id, &old_a).unwrap();
    assert_eq!(via_old_reloaded.path, "专题/甲.md");
    assert_eq!(via_old_reloaded.node_id, meta_id_a);

    // Verify Scheme A preserved `old_b` across rename
    assert_eq!(
        state.resolve_from_node_id(&lib.id, &old_b).unwrap().path,
        "专题/乙_重命名.md"
    );

    // 3. Switch read-only folder to read-write: `.meta.json` MUST inherit `old_b` from VirtualTree
    let mut rw_lib = lib.clone();
    rw_lib.writable = true;
    {
        let mut libs = state.libraries.write().unwrap();
        libs[0].writable = true;
    }
    state.folders.write().unwrap().remove(&rw_lib.id);
    super::super::prepare_writable_folder(&state, &rw_lib);
    let f_rw = state.folder(&rw_lib).unwrap();
    assert_eq!(
        f_rw.stored_node_id("专题/乙_重命名.md").as_deref(),
        Some(old_b.as_str()),
        "switching read-only folder to writable must preserve VirtualTree IDs of moved files"
    );
    // Historical alias forwarding (`old_a -> meta_id_a`) must STILL resolve after switching to writable!
    let via_old_rw = state.resolve_from_node_id(&rw_lib.id, &old_a).unwrap();
    assert_eq!(via_old_rw.path, "专题/甲.md");
    assert_eq!(via_old_rw.node_id, meta_id_a);

    // Offline folder library must NOT fabricate a derived path hash
    let offline = Library {
        id: "offline-rw".into(),
        kind: "folder".into(),
        title: "离线库".into(),
        source: root.join("does_not_exist").to_string_lossy().into_owned(),
        writable: true,
        exts: vec!["md".into()],
        ..Default::default()
    };
    state.libraries.write().unwrap().push(offline);
    assert_eq!(state.resolve_to_node_id("offline-rw", None, "a.md"), None);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn upgrade_smartlib_links_on_save_rewrites_resolvable_legacy_links() {
    let root = make_tmp("links");
    let cfg = root.join("config");
    let data = root.join("data");
    let src = root.join("rw_src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("目标.md"), "# 目标\n").unwrap();

    let state = AppState::new(cfg, data);
    let rw_lib = Library {
        id: "my-notes".into(),
        kind: "folder".into(),
        title: "笔记".into(),
        source: src.to_string_lossy().into_owned(),
        writable: true,
        exts: vec!["md".into()],
        ..Default::default()
    };
    let cbeta_lib = Library {
        id: "cbeta".into(),
        kind: "cbeta".into(),
        title: "CBETA".into(),
        source: String::new(),
        tree: "simple".into(),
        ..Default::default()
    };
    state.libraries.write().unwrap().push(rw_lib.clone());
    state.libraries.write().unwrap().push(cbeta_lib);

    let expected_nid = state.resolve_to_node_id("my-notes", None, "目标.md").unwrap();
    let md = concat!(
        "旧笔记：[目标](smartlib://open?lib=my-notes&path=%E7%9B%AE%E6%A0%87.md&lb=3)\n",
        "旧佛经：[法华](smartlib://open?lib=cbeta&book=T0262&path=XML%2FT%2FT09%2FT09n0262_001.xml&lb=0001a01)\n",
        "已升级：[已新](smartlib://open?lib=my-notes&node=n1234567890abcdef)\n",
        "未知库：[未知](smartlib://open?lib=missing-lib&path=a.md)\n",
    );
    let upgraded = state.upgrade_smartlib_links_on_save("my-notes", md);
    assert!(upgraded.contains(&format!("smartlib://open?lib=my-notes&node={expected_nid}&lb=3")));
    assert!(upgraded.contains("smartlib://open?lib=cbeta&node=T09n0262_001&lb=0001a01"));
    assert!(upgraded.contains("smartlib://open?lib=my-notes&node=n1234567890abcdef"));
    assert!(upgraded.contains("smartlib://open?lib=missing-lib&path=a.md"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn props_migration_is_idempotent_and_overlay_applies_node_id_props_and_aliases() {
    let root = make_tmp("props_idempotent_overlay");
    let cfg = root.join("config");
    let data = root.join("data");
    let src = root.join("ro_src");
    fs::create_dir_all(src.join("专题")).unwrap();
    fs::write(src.join("专题/文章.md"), "# 文章\n内容\n").unwrap();

    let state = AppState::new(cfg, data);
    let lib = Library {
        id: "ro-props".into(),
        kind: "folder".into(),
        title: "只读属性库".into(),
        source: src.to_string_lossy().into_owned(),
        writable: false,
        exts: vec!["md".into()],
        ..Default::default()
    };
    state.libraries.write().unwrap().push(lib.clone());
    state.sync_readonly_virtual_tree(&lib).unwrap();

    let dir_nid = state.resolve_to_node_id(&lib.id, None, "专题").unwrap();
    let file_nid = state.resolve_to_node_id(&lib.id, None, "专题/文章.md").unwrap();

    // Store props on folder node_id and alias on file node_id
    let mut dims = smart_library_core::props::Dims::new();
    dims.insert("tags".into(), vec!["经论".into()]);
    dims.insert("index_content".into(), vec!["off".into()]);
    state.props.set_by_id(&lib.id, &dir_nid, &dims).unwrap();
    state.props.set_aliases_by_id(&lib.id, &file_nid, &["旧名".into()]).unwrap();

    // Repeatedly running migration (e.g. after relink) must NEVER double-hash or lose node_id keys
    state.migrate_library_node_ids(&lib.id);
    state.migrate_library_node_ids(&lib.id);
    assert_eq!(
        state.props.get_by_id(&lib.id, &dir_nid).unwrap().get("tags"),
        Some(&vec!["经论".to_string()])
    );
    assert_eq!(state.props.aliases_by_id(&lib.id, &file_nid).unwrap(), vec!["旧名"]);

    // Overlay must expand node_id keys so folder inheritance, index facets, index_content, and aliases work
    let overlay = super::super::index_cmds::index_overlay(&state, &lib).unwrap();
    let f = state.folder(&lib).unwrap();
    let inherited = f.inherited_properties("专题/文章.md", &overlay);
    assert_eq!(inherited.get("tags"), Some(&vec!["经论".to_string()]));
    assert_eq!(inherited.get("index_content"), Some(&vec!["off".to_string()]));

    let mut doc = smart_library_core::library::IndexDoc {
        path: "专题/文章.md".into(),
        book: "专题".into(),
        juan: 0,
        title: "文章".into(),
        text: "正文".into(),
        facets: Vec::new(),
        keys: vec![(String::new(), "专题".into()), (String::new(), "专题/文章.md".into())],
        aliases: Vec::new(),
    };
    overlay.apply(&mut doc);
    assert!(doc.text.is_empty(), "inherited index_content=off must clear body text");
    assert!(doc.facets.contains(&vec!["tags".to_string(), "经论".to_string()]));
    assert!(doc.aliases.contains(&"旧名".to_string()));

    // Title-search alias map must also resolve node_id -> rel path
    let aliases = state.library_aliases(&lib);
    assert_eq!(
        aliases.get(&(String::new(), "专题/文章.md".to_string())),
        Some(&vec!["旧名".to_string()])
    );

    // Own `is_chapter` stored under node_id must be read by `node_is_chapter`
    let mut chapter_dims = smart_library_core::props::Dims::new();
    chapter_dims.insert("is_chapter".into(), vec!["on".into()]);
    state.props.set_by_id(&lib.id, &file_nid, &chapter_dims).unwrap();
    assert!(state.node_is_chapter(&lib, None, "专题/文章.md"));
    chapter_dims.insert("is_chapter".into(), vec!["off".into()]);
    state.props.set_by_id(&lib.id, &file_nid, &chapter_dims).unwrap();
    assert!(!state.node_is_chapter(&lib, None, "专题/文章.md"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn folder_first_load_with_indexed_nodeid_props_does_not_recurse() {
    let root = make_tmp("folder_no_recurse");
    let cfg = root.join("config");
    let data = root.join("data");
    let src = root.join("rw_src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.md"), "# A\nhello\n").unwrap();

    let state = AppState::new(cfg.clone(), data.clone());
    let lib = Library {
        id: "rw-rec".into(),
        kind: "folder".into(),
        title: "递归测试".into(),
        source: src.to_string_lossy().into_owned(),
        writable: true,
        exts: vec!["md".into()],
        ..Default::default()
    };
    state.libraries.write().unwrap().push(lib.clone());

    // Populate a dummy index directory and a node_id prop so `queue_folder_property_changes`
    // enters `index_overlay -> resolve_from_node_id` on cold start.
    let idx_dir = data.join("repos").join(&lib.id).join("index");
    fs::create_dir_all(&idx_dir).unwrap();
    let mut dims = smart_library_core::props::Dims::new();
    dims.insert("tags".into(), vec!["测试".into()]);
    state.props.set_by_id(&lib.id, "n1111111111111111", &dims).unwrap();

    // Cold-loading `state.folder(&lib)` must complete without stack overflow.
    let f = state.folder(&lib).unwrap();
    assert_eq!(f.root.as_path(), src.as_path());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn stale_folder_node_index_refreshes_after_external_move_and_replace() {
    let root = make_tmp("stale_index_refresh");
    let cfg = root.join("config");
    let data = root.join("data");
    let src = root.join("rw_src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.md"), "# Old A\n").unwrap();

    let state = AppState::new(cfg, data);
    let lib = Library {
        id: "rw-move".into(),
        kind: "folder".into(),
        title: "外部移动测试".into(),
        source: src.to_string_lossy().into_owned(),
        writable: true,
        exts: vec!["md".into()],
        ..Default::default()
    };
    state.libraries.write().unwrap().push(lib.clone());

    // Assign ID to `a.md` and warm up `folder_node_indexes`.
    let folder = state.folder(&lib).unwrap();
    folder.assign_node_ids(false).unwrap();
    let old_id = folder.stored_node_id("a.md").unwrap();
    state.ensure_folder_node_index(&lib).unwrap();
    assert_eq!(
        state.resolve_from_node_id(&lib.id, &old_id).map(|t| t.path),
        Some("a.md".into())
    );

    // Simulate external move of `a.md` -> `b.md` (carrying its ID in `.meta.json`)
    // and a brand new file placed at `a.md` with a different ID.
    fs::rename(src.join("a.md"), src.join("b.md")).unwrap();
    fs::write(src.join("a.md"), "# Brand New A\n").unwrap();
    let meta_path = src.join(".meta.json");
    let new_id = "n9999999999999999";
    let meta_json = serde_json::json!({
        "list": [
            { "name": "a.md", "id": new_id },
            { "name": "b.md", "id": old_id }
        ]
    });
    fs::write(&meta_path, serde_json::to_vec_pretty(&meta_json).unwrap()).unwrap();

    // Without manually refreshing `folder_node_indexes`, resolving `old_id` must detect
    // the mismatch at `a.md`, refresh the index, and resolve to `b.md`.
    let resolved = state.resolve_from_node_id(&lib.id, &old_id).unwrap();
    assert_eq!(resolved.path, "b.md");
    assert_eq!(resolved.node_id, old_id);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ai_session_fallback_does_not_hijack_other_node_at_same_path() {
    let store = smart_library_core::ai_chat::AiChatStore::memory().unwrap();
    // Old node at `a.md` has a session with its own `node_id`.
    store
        .save_session_with_node(
            None,
            "doc",
            "lib1",
            "n1111111111111111",
            "a.md",
            None,
            "旧文档会话",
            "旧文档",
            "[]",
            "[]",
        )
        .unwrap();
    // A new node at recycled path `a.md` has no sessions of its own:
    assert!(store.latest_for_node("lib1", "n2222222222222222").unwrap().is_none());
    // Legacy fallback must only match `node_id = ''`, NEVER `n1111111111111111`.
    assert!(store.latest_for_legacy_doc("lib1", "a.md").unwrap().is_none());
    assert!(store.list_for_legacy_doc("lib1", "a.md", 10).unwrap().is_empty());

    // An unmigrated legacy session (`node_id = ''`) IS still returned by legacy fallback.
    store
        .save_session_with_node(
            None,
            "doc",
            "lib1",
            "",
            "a.md",
            None,
            "遗留会话",
            "旧文档",
            "[]",
            "[]",
        )
        .unwrap();
    assert_eq!(
        store.latest_for_legacy_doc("lib1", "a.md").unwrap().unwrap().title,
        "遗留会话"
    );
    assert_eq!(store.unmigrated_libs(), vec!["lib1".to_string()]);
}

#[test]
fn virtual_tree_pending_rekeys_persist_and_clear_on_retry() {
    let root = make_tmp("vt_pending_rekeys");
    let vt_path = root.join("virtual-tree.json");

    let mut vt = VirtualTree::default();
    let r1 = vt.sync_with_entries(vec![smart_library_core::folder::FolderNodeEntry {
        rel: "a.md".into(),
        is_dir: false,
        meta_id: None,
        size: 10,
        mtime: 100,
    }]);
    assert!(r1.rekey_pairs.is_empty());
    let old_id = vt.id_for_rel("a.md").unwrap().to_string();

    // `.meta.json` later assigns an authoritative ID.
    let r2 = vt.sync_with_entries(vec![smart_library_core::folder::FolderNodeEntry {
        rel: "a.md".into(),
        is_dir: false,
        meta_id: Some("n2222222222222222".into()),
        size: 10,
        mtime: 100,
    }]);
    assert_eq!(r2.rekey_pairs, vec![(old_id.clone(), "n2222222222222222".into())]);
    assert_eq!(vt.pending_rekeys(), &[(old_id.clone(), "n2222222222222222".into())]);

    // Persist before DB rekey completes (simulating partial failure / crash) and reload.
    vt.save(&vt_path).unwrap();
    let mut reloaded = VirtualTree::load(&vt_path);
    assert_eq!(
        reloaded.pending_rekeys(),
        &[(old_id.clone(), "n2222222222222222".into())]
    );

    // Next sync with no disk changes must still retain pending_rekeys until marked done.
    let r3 = reloaded.sync_with_entries(vec![smart_library_core::folder::FolderNodeEntry {
        rel: "a.md".into(),
        is_dir: false,
        meta_id: Some("n2222222222222222".into()),
        size: 10,
        mtime: 100,
    }]);
    assert!(r3.rekey_pairs.is_empty());
    assert_eq!(
        reloaded.pending_rekeys(),
        &[(old_id.clone(), "n2222222222222222".into())]
    );

    assert!(reloaded.mark_rekey_done(&old_id, "n2222222222222222"));
    assert!(reloaded.pending_rekeys().is_empty());
    reloaded.save(&vt_path).unwrap();
    assert!(VirtualTree::load(&vt_path).pending_rekeys().is_empty());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn startup_migration_auto_retries_restored_offline_library() {
    let root = make_tmp("auto_retry_offline");
    let cfg = root.join("config");
    let data = root.join("data");
    let src = root.join("offline_src");

    let state = AppState::new(cfg, data);
    let lib = Library {
        id: "offline-lib".into(),
        kind: "folder".into(),
        title: "离线恢复测试".into(),
        source: src.to_string_lossy().into_owned(),
        writable: true,
        exts: vec!["md".into()],
        ..Default::default()
    };
    state.libraries.write().unwrap().push(lib.clone());

    // Seed legacy unmigrated history & mark while the folder is offline.
    state.history.touch(&lib.id, "note.md", None, "笔记").unwrap();
    state
        .marks
        .add(
            &smart_library_core::marks::MarkNew {
                kind: "bookmark".into(),
                lib: lib.id.clone(),
                node_id: String::new(),
                book_id: None,
                path: "note.md".into(),
                doc_title: "笔记".into(),
                lib_title: lib.title.clone(),
                lb: None,
                quote: String::new(),
                note: String::new(),
                author: String::new(),
            },
            &[],
        )
        .unwrap();

    // First startup migration runs while offline: DBs reach user_version=1,
    // but offline rows remain unmigrated (`node_id = ''`).
    state.run_startup_node_id_migration();
    assert_eq!(state.history.unmigrated_libs(), vec![lib.id.clone()]);
    assert_eq!(state.marks.unmigrated_libs(), vec![lib.id.clone()]);

    // Source folder comes back online at its original path with an authoritative `.meta.json` ID.
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("note.md"), "# Note\n").unwrap();
    fs::write(
        src.join(".meta.json"),
        r#"{"list":[{"name":"note.md","id":"n7777777777777777"}]}"#,
    )
    .unwrap();

    // Next startup automatically detects unmigrated rows for the now-online library and migrates them.
    state.run_startup_node_id_migration();
    assert!(state.history.unmigrated_libs().is_empty());
    assert!(state.marks.unmigrated_libs().is_empty());
    let hist = state.history.list("", 10).unwrap();
    assert_eq!(hist[0].node_id, "n7777777777777777");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn props_unmigrated_libs_includes_numeric_folder_paths() {
    let props = smart_library_core::props::Props::memory().unwrap();
    let mut dims = smart_library_core::props::Dims::new();
    dims.insert("tags".into(), vec!["年份".into()]);
    props.set("folder-lib", None, "2024", &dims).unwrap();
    props.set("notes-lib", None, "42", &dims).unwrap();

    let kind_of = |lib: &str| match lib {
        "folder-lib" => Some("folder".to_string()),
        "notes-lib" => Some("notes".to_string()),
        _ => None,
    };
    let pending = props.unmigrated_libs_with_kind(kind_of);
    assert_eq!(pending, vec!["folder-lib".to_string()]);
}

#[test]
fn ai_unmigrated_libs_includes_cross_library_refs_json() {
    let store = smart_library_core::ai_chat::AiChatStore::memory().unwrap();
    let refs = serde_json::json!([
        { "lib": "offline-lib", "path": "a.md", "title": "A" },
        { "lib": "already-ok", "node_id": "n1111111111111111", "path": "b.md", "title": "B" }
    ]);
    store
        .save_session_with_node(
            None,
            "free",
            "",
            "",
            "",
            None,
            "独立聊天",
            "",
            "[]",
            &refs.to_string(),
        )
        .unwrap();
    assert_eq!(store.unmigrated_libs(), vec!["offline-lib".to_string()]);
}

#[test]
fn resolve_to_node_id_refreshes_stale_path_cache_after_external_move_and_replace() {
    let root = make_tmp("stale_path_to_id");
    let cfg = root.join("config");
    let data = root.join("data");
    let src = root.join("rw_src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.md"), "# Old A\n").unwrap();

    let state = AppState::new(cfg, data);
    let lib = Library {
        id: "rw-p2id".into(),
        kind: "folder".into(),
        title: "路径缓存测试".into(),
        source: src.to_string_lossy().into_owned(),
        writable: true,
        exts: vec!["md".into()],
        ..Default::default()
    };
    state.libraries.write().unwrap().push(lib.clone());

    let folder = state.folder(&lib).unwrap();
    folder.assign_node_ids(false).unwrap();
    let old_id = folder.stored_node_id("a.md").unwrap();
    state.ensure_folder_node_index(&lib).unwrap();
    assert_eq!(state.resolve_to_node_id(&lib.id, None, "a.md").as_deref(), Some(old_id.as_str()));

    // External move of `a.md` -> `b.md` and new `a.md` with `new_id`
    fs::rename(src.join("a.md"), src.join("b.md")).unwrap();
    fs::write(src.join("a.md"), "# Brand New A\n").unwrap();
    let new_id = "n8888888888888888";
    let meta_json = serde_json::json!({
        "list": [
            { "name": "a.md", "id": new_id },
            { "name": "b.md", "id": old_id }
        ]
    });
    fs::write(src.join(".meta.json"), serde_json::to_vec_pretty(&meta_json).unwrap()).unwrap();

    // Resolving `a.md` -> node_id must detect the mismatch and return `new_id`, not `old_id`.
    assert_eq!(state.resolve_to_node_id(&lib.id, None, "a.md").as_deref(), Some(new_id));
    assert_eq!(state.resolve_to_node_id(&lib.id, None, "b.md").as_deref(), Some(old_id.as_str()));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn runtime_offline_library_recovery_auto_migrates_without_restart() {
    let root = make_tmp("runtime_offline_recovery");
    let cfg = root.join("config");
    let data = root.join("data");
    let src = root.join("offline_src");

    let state = AppState::new(cfg, data);
    let lib = Library {
        id: "rt-offline".into(),
        kind: "folder".into(),
        title: "运行中恢复测试".into(),
        source: src.to_string_lossy().into_owned(),
        writable: true,
        exts: vec!["md".into()],
        ..Default::default()
    };
    state.libraries.write().unwrap().push(lib.clone());
    state.history.touch(&lib.id, "2024.md", None, "2024").unwrap();

    // Startup runs while offline -> `rt-offline` is queued in `pending_offline_migrations`.
    state.run_startup_node_id_migration();
    assert_eq!(state.history.unmigrated_libs(), vec![lib.id.clone()]);

    // Source comes back online during runtime (NO restart, NO second run_startup_node_id_migration).
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("2024.md"), "# 2024\n").unwrap();
    fs::write(
        src.join(".meta.json"),
        r#"{"list":[{"name":"2024.md","id":"n6666666666666666"}]}"#,
    )
    .unwrap();

    // Any normal runtime access (`state.library(&lib.id)`) triggers auto-migration immediately.
    let _ = state.library(&lib.id).unwrap();
    assert!(state.history.unmigrated_libs().is_empty());
    let hist = state.history.list("", 10).unwrap();
    assert_eq!(hist[0].node_id, "n6666666666666666");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn startup_retries_pending_virtual_tree_rekeys_even_when_dbs_are_v1() {
    let root = make_tmp("startup_retry_vt_rekeys");
    let cfg = root.join("config");
    let data = root.join("data");
    let src = root.join("ro_src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.md"), "# A\n").unwrap();

    let state = AppState::new(cfg, data);
    let lib = Library {
        id: "ro-retry".into(),
        kind: "folder".into(),
        title: "只读待重试".into(),
        source: src.to_string_lossy().into_owned(),
        writable: false,
        exts: vec!["md".into()],
        ..Default::default()
    };
    state.libraries.write().unwrap().push(lib.clone());

    // Mark all 5 DBs at v1 so startup skips initial full migration.
    state.run_startup_node_id_migration();

    // Simulate a VirtualTree with a pending rekey (old_id -> meta_id) whose DB rekey didn't finish.
    let mut vt = VirtualTree::default();
    vt.sync_with_entries(vec![smart_library_core::folder::FolderNodeEntry {
        rel: "a.md".into(),
        is_dir: false,
        meta_id: None,
        size: 4,
        mtime: 1,
    }]);
    let old_id = vt.id_for_rel("a.md").unwrap().to_string();
    let meta_id = "n5555555555555555";
    vt.sync_with_entries(vec![smart_library_core::folder::FolderNodeEntry {
        rel: "a.md".into(),
        is_dir: false,
        meta_id: Some(meta_id.into()),
        size: 4,
        mtime: 1,
    }]);
    vt.save(&state.virtual_tree_path(&lib.id)).unwrap();
    fs::write(
        src.join(".meta.json"),
        format!(r#"{{"list":[{{"name":"a.md","id":"{meta_id}"}}]}}"#),
    )
    .unwrap();
    state.history.touch_node(&lib.id, &old_id, "a.md", None, "A").unwrap();

    // Next startup detects `pending_rekeys` in virtual-tree.json and finishes rekeying `history.db`.
    state.run_startup_node_id_migration();
    let hist = state.history.list("", 10).unwrap();
    assert_eq!(hist[0].node_id, meta_id);
    let reloaded_vt = VirtualTree::load(&state.virtual_tree_path(&lib.id));
    assert!(reloaded_vt.pending_rekeys().is_empty());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn initial_startup_migration_with_offline_library_does_not_deadlock() {
    let root = make_tmp("initial_offline_no_deadlock");
    let cfg = root.join("config");
    let data = root.join("data");
    let src = root.join("offline_src");

    let state = AppState::new(cfg, data);
    let lib = Library {
        id: "offline-init".into(),
        kind: "folder".into(),
        title: "首次迁移离线".into(),
        source: src.to_string_lossy().into_owned(),
        writable: true,
        exts: vec!["md".into()],
        ..Default::default()
    };
    state.libraries.write().unwrap().push(lib.clone());
    state.history.touch(&lib.id, "doc.md", None, "文档").unwrap();
    // Force initial migration branch (`user_version = 0`).
    state.history.set_user_version(0).unwrap();

    // Must complete without deadlocking on `pending_offline_migrations` + `self.library()`.
    state.run_startup_node_id_migration();
    assert_eq!(state.history.unmigrated_libs(), vec![lib.id.clone()]);

    // Once the library comes online during runtime, normal access auto-migrates it.
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("doc.md"), "# Doc\n").unwrap();
    fs::write(
        src.join(".meta.json"),
        r#"{"list":[{"name":"doc.md","id":"n4444444444444444"}]}"#,
    )
    .unwrap();
    let _ = state.library(&lib.id).unwrap();
    assert!(state.history.unmigrated_libs().is_empty());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn migrate_node_marks_merges_into_props_and_preserves_clips() {
    let root = make_tmp("migrate_node_marks_to_props");
    let cfg = root.join("config");
    let data = root.join("data");
    let src = root.join("rw_folder");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.md"), "# A\n").unwrap();
    fs::write(
        src.join(".meta.json"),
        r#"{"list":[{"name":"a.md","id":"n5555555555555555","period":"唐","tags":["已有","重复"]}]}"#,
    )
    .unwrap();

    let state = AppState::new(cfg, data);
    let lib = Library {
        id: "rw-tags".into(),
        kind: "folder".into(),
        title: "可写库".into(),
        source: src.to_string_lossy().into_owned(),
        writable: true,
        exts: vec!["md".into()],
        ..Default::default()
    };
    state.libraries.write().unwrap().push(lib.clone());

    // Also place unmigrated dims in `props.db` to verify they are merged
    // into `.meta.json` rather than dropped when `props.db` is cleared.
    let mut db_dims = Dims::new();
    db_dims.insert("person".into(), vec!["玄奘".into()]);
    db_dims.insert("tags".into(), vec!["库中未迁标签".into(), "重复".into()]);
    state
        .props
        .set_by_id(&lib.id, "n5555555555555555", &db_dims)
        .unwrap();

    // Legacy document-level mark (`kind = 'node'`) + text-level clip (`kind = 'clip'`).
    state
        .marks
        .set_node_tags_by_id(
            &lib.id,
            "n5555555555555555",
            None,
            "a.md",
            "A",
            &lib.title,
            &["重复".into(), "旧文档标签".into()],
        )
        .unwrap();
    state
        .marks
        .add(
            &smart_library_core::marks::MarkNew {
                kind: "clip".into(),
                lib: lib.id.clone(),
                node_id: "n5555555555555555".into(),
                path: "a.md".into(),
                book_id: None,
                lb: None,
                quote: "摘录原文".into(),
                note: "批注".into(),
                doc_title: "A".into(),
                lib_title: lib.title.clone(),
                author: String::new(),
            },
            &["摘录标签".into()],
        )
        .unwrap();

    state.migrate_node_marks_to_props(None);

    // Node mark + unmigrated `props.db` dims merged and deduplicated into `.meta.json`.
    let f = state.folder(&lib).unwrap();
    let dims = f.dir_meta_own_dims("a.md");
    assert_eq!(dims.get("period").cloned().unwrap_or_default(), vec!["唐"]);
    assert_eq!(dims.get("person").cloned().unwrap_or_default(), vec!["玄奘"]);
    assert_eq!(
        dims.get("tags").cloned().unwrap_or_default(),
        vec!["已有", "重复", "库中未迁标签", "旧文档标签"]
    );
    assert!(state
        .props
        .get_by_id(&lib.id, "n5555555555555555")
        .unwrap()
        .is_empty());

    // Legacy `kind = 'node'` row removed, while `clip` and its tag stay untouched.
    assert!(state.marks.list_node_marks(None).unwrap().is_empty());
    let clips = state
        .marks
        .list(&smart_library_core::marks::MarkFilter::default(), 20)
        .unwrap();
    assert_eq!(clips.len(), 1);
    assert_eq!(clips[0].kind, "clip");
    assert_eq!(clips[0].tags, vec!["摘录标签"]);

    // Idempotent second run.
    state.migrate_node_marks_to_props(None);
    assert_eq!(
        state
            .folder(&lib)
            .unwrap()
            .dir_meta_own_dims("a.md")
            .get("tags")
            .cloned()
            .unwrap_or_default(),
        vec!["已有", "重复", "库中未迁标签", "旧文档标签"]
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn migrate_node_marks_syncs_existing_index_and_snapshot() {
    let root = make_tmp("migrate_node_marks_sync_index");
    let cfg = root.join("config");
    let data = root.join("data");
    let src = root.join("rw_indexed");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.md"), "般若波罗蜜多心经正文").unwrap();
    fs::write(
        src.join(".meta.json"),
        r#"{"list":[{"name":"a.md","id":"n6666666666666666"}]}"#,
    )
    .unwrap();

    let state = AppState::new(cfg, data);
    let lib = Library {
        id: "rw-idx".into(),
        kind: "folder".into(),
        title: "已建索引库".into(),
        source: src.to_string_lossy().into_owned(),
        writable: true,
        exts: vec!["md".into()],
        ..Default::default()
    };
    state.libraries.write().unwrap().push(lib.clone());

    // Build initial index + FolderSnapshot before migration.
    let f = state.folder(&lib).unwrap();
    let files = f.files();
    let overlay = super::super::index_cmds::index_overlay(&state, &lib).unwrap();
    let idx_dir = state.index_dir(&lib.id);
    let docs = f.docs_with_properties(&files, Some(&overlay), |_| {});
    let ver = f.fingerprint(&files);
    smart_library_core::search::build_index(
        &idx_dir,
        serde_json::json!({"data_version": ver}),
        files.len(),
        docs,
        &smart_library_core::props::Overlay::default(),
        |_, _| {},
    )
    .unwrap();
    let snap = super::super::index_cmds::folder_snapshot_map(&f, &files, &overlay);
    super::super::index_cmds::save_folder_snapshot(&idx_dir, &snap);

    // Insert a legacy `kind = 'node'` tag and run migration.
    state
        .marks
        .set_node_tags_by_id(
            &lib.id,
            "n6666666666666666",
            None,
            "a.md",
            "a",
            &lib.title,
            &["迁入索引标签".into()],
        )
        .unwrap();
    state.migrate_node_marks_to_props(None);

    // Newly migrated tag must be searchable immediately in the existing index.
    let idx = smart_library_core::search::SearchIndex::open(&idx_dir).unwrap();
    let res = idx
        .search(&smart_library_core::search::SearchRequest {
            query: "心经".into(),
            mode: smart_library_core::search::MatchMode::Loose,
            offset: 0,
            limit: 10,
            filters: vec![smart_library_core::search::Filter {
                root: "/tags".into(),
                values: vec!["迁入索引标签".into()],
            }],
            within: None,
        })
        .unwrap();
    assert_eq!(res.total_volumes, 1);

    // FolderSnapshot `.meta.json` stamp must be advanced (not reported as external edit).
    let f2 = state.folder(&lib).unwrap();
    let files2 = f2.files();
    let overlay2 = super::super::index_cmds::index_overlay(&state, &lib).unwrap();
    let cur_snap = super::super::index_cmds::folder_snapshot_map(&f2, &files2, &overlay2);
    let saved_snap: super::super::index_cmds::FolderSnapshot =
        serde_json::from_str(&fs::read_to_string(idx_dir.join("folder-snapshot.json")).unwrap())
            .unwrap();
    assert_eq!(saved_snap.metas, cur_snap.metas);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn offline_node_marks_with_node_id_auto_migrate_on_recovery() {
    let root = make_tmp("offline_node_marks_recovery");
    let cfg = root.join("config");
    let data = root.join("data");
    let src = root.join("offline_rw");

    let state = AppState::new(cfg, data);
    let lib = Library {
        id: "offline-tags".into(),
        kind: "folder".into(),
        title: "离线标签库".into(),
        source: src.to_string_lossy().into_owned(),
        writable: true,
        exts: vec!["md".into()],
        ..Default::default()
    };
    state.libraries.write().unwrap().push(lib.clone());

    // Legacy `kind = 'node'` row that ALREADY has a `node_id`.
    state
        .marks
        .set_node_tags_by_id(
            &lib.id,
            "n7777777777777777",
            None,
            "a.md",
            "A",
            &lib.title,
            &["离线旧标签".into()],
        )
        .unwrap();

    // Startup migration runs while the library is offline -> queued for retry.
    state.run_startup_node_id_migration();
    state.migrate_node_marks_to_props(None);
    assert_eq!(state.marks.list_node_marks(Some(&lib.id)).unwrap().len(), 1);
    assert!(state
        .pending_offline_migrations
        .read()
        .unwrap()
        .contains(&lib.id));

    // Library comes back online at runtime -> normal `state.library()` triggers migration.
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.md"), "# A\n").unwrap();
    fs::write(
        src.join(".meta.json"),
        r#"{"list":[{"name":"a.md","id":"n7777777777777777"}]}"#,
    )
    .unwrap();

    let _ = state.library(&lib.id).unwrap();
    assert!(state.marks.list_node_marks(Some(&lib.id)).unwrap().is_empty());
    let dims = state.folder(&lib).unwrap().dir_meta_own_dims("a.md");
    assert_eq!(
        dims.get("tags").cloned().unwrap_or_default(),
        vec!["离线旧标签"]
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn sidecar_load_migrates_legacy_node_marks_and_updates_index() {
    let root = make_tmp("sidecar_load_migrates_node_marks");
    let cfg = root.join("config");
    let data = root.join("data");
    let src = root.join("rw_sidecar");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.md"), "金刚般若波罗蜜经正文").unwrap();
    fs::write(
        src.join(".meta.json"),
        r#"{"list":[{"name":"a.md","id":"n8888888888888888"}]}"#,
    )
    .unwrap();

    let state = AppState::new(cfg, data);
    let lib = Library {
        id: "rw-sc".into(),
        kind: "folder".into(),
        title: "Sidecar库".into(),
        source: src.to_string_lossy().into_owned(),
        writable: true,
        exts: vec!["md".into()],
        ..Default::default()
    };
    state.libraries.write().unwrap().push(lib.clone());

    // Build initial index before external sidecar import.
    let f = state.folder(&lib).unwrap();
    let files = f.files();
    let overlay = super::super::index_cmds::index_overlay(&state, &lib).unwrap();
    let idx_dir = state.index_dir(&lib.id);
    let docs = f.docs_with_properties(&files, Some(&overlay), |_| {});
    let ver = f.fingerprint(&files);
    smart_library_core::search::build_index(
        &idx_dir,
        serde_json::json!({"data_version": ver}),
        files.len(),
        docs,
        &smart_library_core::props::Overlay::default(),
        |_, _| {},
    )
    .unwrap();
    super::super::index_cmds::save_folder_snapshot(
        &idx_dir,
        &super::super::index_cmds::folder_snapshot_map(&f, &files, &overlay),
    );

    // Simulate an external Git pull / sync bringing in a legacy sidecar with a `kind = 'node'` mark.
    let legacy_marks = vec![smart_library_core::marks::Mark {
        id: 1,
        kind: "node".into(),
        lib: lib.id.clone(),
        node_id: "n8888888888888888".into(),
        path: "a.md".into(),
        book_id: None,
        lb: None,
        quote: String::new(),
        note: String::new(),
        doc_title: "a".into(),
        lib_title: lib.title.clone(),
        author: String::new(),
        created: 100,
        tags: vec!["旧Sidecar标签".into()],
    }];
    smart_library_core::sidecar::write(
        &src,
        &smart_library_core::sidecar::Sidecar {
            props: Vec::new(),
            marks: legacy_marks,
        },
    )
    .unwrap();

    state.sidecar_load(&lib).unwrap();

    // Immediately migrated into `.meta.json`, cleared from `marks.db`, and searchable in index.
    let dims = state.folder(&lib).unwrap().dir_meta_own_dims("a.md");
    assert_eq!(
        dims.get("tags").cloned().unwrap_or_default(),
        vec!["旧Sidecar标签"]
    );
    assert!(state.marks.list_node_marks(Some(&lib.id)).unwrap().is_empty());

    let idx = smart_library_core::search::SearchIndex::open(&idx_dir).unwrap();
    let res = idx
        .search(&smart_library_core::search::SearchRequest {
            query: "金刚".into(),
            mode: smart_library_core::search::MatchMode::Loose,
            offset: 0,
            limit: 10,
            filters: vec![smart_library_core::search::Filter {
                root: "/tags".into(),
                values: vec!["旧Sidecar标签".into()],
            }],
            within: None,
        })
        .unwrap();
    assert_eq!(res.total_volumes, 1);

    // Deferred sync must also advance FolderSnapshot `.meta.json` stamp.
    let f2 = state.folder(&lib).unwrap();
    let files2 = f2.files();
    let overlay2 = super::super::index_cmds::index_overlay(&state, &lib).unwrap();
    let cur_snap = super::super::index_cmds::folder_snapshot_map(&f2, &files2, &overlay2);
    let saved_snap: super::super::index_cmds::FolderSnapshot =
        serde_json::from_str(&fs::read_to_string(idx_dir.join("folder-snapshot.json")).unwrap())
            .unwrap();
    assert_eq!(saved_snap.metas, cur_snap.metas);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn migrate_node_marks_defers_index_sync_while_building_and_retries_on_flush() {
    let root = make_tmp("migrate_node_marks_defer_building");
    let cfg = root.join("config");
    let data = root.join("data");
    let src = root.join("rw_defer");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.md"), "妙法莲华经正文").unwrap();
    fs::write(
        src.join(".meta.json"),
        r#"{"list":[{"name":"a.md","id":"n9999999999999999"}]}"#,
    )
    .unwrap();

    let state = AppState::new(cfg, data);
    let lib = Library {
        id: "rw-defer".into(),
        kind: "folder".into(),
        title: "延迟同步库".into(),
        source: src.to_string_lossy().into_owned(),
        writable: true,
        exts: vec!["md".into()],
        ..Default::default()
    };
    state.libraries.write().unwrap().push(lib.clone());

    let f = state.folder(&lib).unwrap();
    let files = f.files();
    let overlay = super::super::index_cmds::index_overlay(&state, &lib).unwrap();
    let idx_dir = state.index_dir(&lib.id);
    let docs = f.docs_with_properties(&files, Some(&overlay), |_| {});
    let ver = f.fingerprint(&files);
    smart_library_core::search::build_index(
        &idx_dir,
        serde_json::json!({"data_version": ver}),
        files.len(),
        docs,
        &smart_library_core::props::Overlay::default(),
        |_, _| {},
    )
    .unwrap();
    super::super::index_cmds::save_folder_snapshot(
        &idx_dir,
        &super::super::index_cmds::folder_snapshot_map(&f, &files, &overlay),
    );

    state
        .marks
        .set_node_tags_by_id(
            &lib.id,
            "n9999999999999999",
            None,
            "a.md",
            "a",
            &lib.title,
            &["构建后补刷标签".into()],
        )
        .unwrap();

    // Simulate an in-flight index build while migration runs.
    state.building.lock().unwrap().insert(lib.id.clone());
    state.migrate_node_marks_to_props(None);

    // Migration wrote `.meta.json` and queued the target for deferred index sync.
    assert!(state.marks.list_node_marks(Some(&lib.id)).unwrap().is_empty());
    assert_eq!(
        state
            .pending_prop_index_sync
            .lock()
            .unwrap()
            .get(&lib.id)
            .map(|v| v.targets.len())
            .unwrap_or(0),
        1
    );

    // Once the build finishes and flushes pending syncs, the tag becomes searchable.
    state.building.lock().unwrap().remove(&lib.id);
    super::super::index_cmds::flush_pending_prop_index_sync(&state, &lib.id);
    assert!(state
        .pending_prop_index_sync
        .lock()
        .unwrap()
        .get(&lib.id)
        .is_none());

    let idx = smart_library_core::search::SearchIndex::open(&idx_dir).unwrap();
    let res = idx
        .search(&smart_library_core::search::SearchRequest {
            query: "莲华".into(),
            mode: smart_library_core::search::MatchMode::Loose,
            offset: 0,
            limit: 10,
            filters: vec![smart_library_core::search::Filter {
                root: "/tags".into(),
                values: vec!["构建后补刷标签".into()],
            }],
            within: None,
        })
        .unwrap();
    assert_eq!(res.total_volumes, 1);

    // Deferred sync must also advance FolderSnapshot `.meta.json` stamp.
    let f2 = state.folder(&lib).unwrap();
    let files2 = f2.files();
    let overlay2 = super::super::index_cmds::index_overlay(&state, &lib).unwrap();
    let cur_snap = super::super::index_cmds::folder_snapshot_map(&f2, &files2, &overlay2);
    let saved_snap: super::super::index_cmds::FolderSnapshot =
        serde_json::from_str(&fs::read_to_string(idx_dir.join("folder-snapshot.json")).unwrap())
            .unwrap();
    assert_eq!(saved_snap.metas, cur_snap.metas);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn migrate_node_marks_does_not_attach_old_tags_to_new_file_at_same_path() {
    let root = std::env::temp_dir().join(format!("sl-nodeid-reuse-path-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let cfg = root.join("config");
    let data = root.join("data");
    let folder_dir = root.join("folder");
    fs::create_dir_all(&cfg).unwrap();
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&folder_dir).unwrap();
    fs::write(folder_dir.join("doc.md"), "# 旧文档").unwrap();

    let lib = Library {
        id: "f-reuse".into(),
        title: "文件夹".into(),
        kind: "folder".into(),
        source: folder_dir.to_string_lossy().into_owned(),
        writable: true,
        exts: vec!["md".into()],
        ..Default::default()
    };

    let state = AppState::new(cfg.clone(), data.clone());
    state.libraries.write().unwrap().push(lib.clone());
    let f = state.folder(&lib).unwrap();
    f.assign_node_ids(false).unwrap();
    let old_nid = f.stored_node_id("doc.md").unwrap();
    assert!(!old_nid.is_empty());

    // Add legacy node mark tied to old_nid at "doc.md"
    state
        .marks
        .set_node_tags_by_id(
            &lib.id,
            &old_nid,
            None,
            "doc.md",
            &lib.title,
            "旧文档",
            &["旧标签".into()],
        )
        .unwrap();

    // Replace doc.md with a brand-new file that has a DIFFERENT node_id
    fs::remove_file(folder_dir.join("doc.md")).unwrap();
    fs::write(folder_dir.join("doc.md"), "# 全新文档").unwrap();
    fs::write(
        folder_dir.join(".meta.json"),
        r#"{"list":[{"name":"doc.md","id":"n1111111111111111"}]}"#,
    )
    .unwrap();
    // Force fresh folder + node id cache
    state.folders.write().unwrap().remove(&lib.id);
    state.folder_node_indexes.write().unwrap().remove(&lib.id);
    let f2 = state.folder(&lib).unwrap();
    let new_nid = f2.stored_node_id("doc.md").unwrap();
    assert_ne!(new_nid, old_nid);

    // Run migration: must NOT copy "旧标签" onto the new file and must NOT delete the old mark
    state.migrate_node_marks_to_props(Some(&lib.id));
    let new_dims = f2.dir_meta_own_dims("doc.md");
    assert!(
        new_dims.get("tags").is_none_or(|t| !t.contains(&"旧标签".to_string())),
        "new file at reused path must not inherit old tags: {:?}",
        new_dims
    );
    let remaining = state
        .marks
        .list(
            &smart_library_core::marks::MarkFilter {
                kinds: vec!["node".into()],
                lib: Some(lib.id.clone()),
                ..Default::default()
            },
            50,
        )
        .unwrap();
    assert_eq!(remaining.len(), 1, "old mark should not be deleted");
    assert_eq!(remaining[0].node_id, old_nid);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn restored_backup_marks_win_over_stale_writable_folder_sidecar() {
    let root = std::env::temp_dir().join(format!("sl-restore-marks-win-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let cfg = root.join("config");
    let data = root.join("data");
    let folder_dir = root.join("folder");
    fs::create_dir_all(&cfg).unwrap();
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&folder_dir).unwrap();
    fs::write(folder_dir.join("a.md"), "# 文档 A").unwrap();

    let lib = Library {
        id: "f-restore".into(),
        title: "可写文件夹".into(),
        kind: "folder".into(),
        source: folder_dir.to_string_lossy().into_owned(),
        writable: true,
        exts: vec!["md".into()],
        ..Default::default()
    };
    fs::write(
        cfg.join("libraries.json"),
        serde_json::to_vec_pretty(&serde_json::json!({ "libraries": [&lib] })).unwrap(),
    )
    .unwrap();

    // 1. Add bookmark and take backup
    let archive = root.join("bak.smartbak");
    let filter_all = smart_library_core::marks::MarkFilter {
        lib: Some(lib.id.clone()),
        ..Default::default()
    };
    {
        let state = AppState::new(cfg.clone(), data.clone());
        let _ = state.folder(&lib).unwrap();
        let nid = state.resolve_to_node_id(&lib.id, None, "a.md").unwrap_or_default();
        state
            .marks
            .add(
                &smart_library_core::marks::MarkNew {
                    kind: "clip".into(),
                    lib: lib.id.clone(),
                    lib_title: lib.title.clone(),
                    book_id: None,
                    path: "a.md".into(),
                    node_id: nid,
                    doc_title: "文档 A".into(),
                    author: String::new(),
                    quote: "重要书签".into(),
                    note: String::new(),
                    lb: None,
                },
                &[],
            )
            .unwrap();
        state.sidecar_sync(&lib.id);
        smart_library_core::backup::create_backup(
            &cfg,
            &data,
            &archive,
            "26.12.01",
            &smart_library_core::backup::BackupOptions { include_secrets: true, include_dicts: false },
        )
        .unwrap();

        // 2. Delete bookmark (updates both marks.db and external folder's .smart-library/meta.json)
        for m in state.marks.list(&filter_all, 50).unwrap() {
            state.marks.delete(m.id).unwrap();
        }
        state.sidecar_sync(&lib.id);
        assert!(state.marks.list(&filter_all, 50).unwrap().is_empty());
    }

    // 3. Stage & apply backup restore
    smart_library_core::backup::stage_restore(&archive, &data).unwrap();
    smart_library_core::backup::apply_pending_restore(&cfg, &data).unwrap();

    // 4. Restart AppState and open the writable folder: restored bookmark must survive!
    let restored_state = AppState::new(cfg.clone(), data.clone());
    let _ = restored_state.folder(&lib).unwrap();
    let marks = restored_state.marks.list(&filter_all, 50).unwrap();
    assert_eq!(marks.len(), 1, "restored bookmark must not be wiped by stale sidecar");
    assert_eq!(marks[0].quote, "重要书签");

    // Sidecar on disk must also be synced back to include the restored bookmark
    let sc = smart_library_core::sidecar::read(&folder_dir, &lib.id).unwrap().unwrap();
    assert_eq!(sc.marks.len(), 1);
    assert_eq!(sc.marks[0].quote, "重要书签");

    drop(restored_state);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn readonly_unindexed_folder_follows_external_rename_and_replacement() {
    let root = std::env::temp_dir().join(format!("sl-ro-unindexed-move-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let cfg = root.join("config");
    let data = root.join("data");
    let folder_dir = root.join("folder");
    fs::create_dir_all(&cfg).unwrap();
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&folder_dir).unwrap();
    fs::write(folder_dir.join("a.md"), "这是原文 A，内容比较长一些用来区分文件大小").unwrap();

    let lib = Library {
        id: "ro-unindexed".into(),
        title: "只读文件夹".into(),
        kind: "folder".into(),
        source: folder_dir.to_string_lossy().into_owned(),
        writable: false,
        exts: vec!["md".into()],
        ..Default::default()
    };
    let state = AppState::new(cfg, data);
    state.libraries.write().unwrap().push(lib.clone());

    // Record a.md's node_id in VirtualTree (no search index exists)
    let id_a = state.resolve_to_node_id(&lib.id, None, "a.md").unwrap();
    assert_eq!(state.resolve_from_node_id(&lib.id, &id_a).unwrap().path, "a.md");

    // Externally rename a.md -> b.md and place a DIFFERENT file at a.md
    fs::rename(folder_dir.join("a.md"), folder_dir.join("b.md")).unwrap();
    fs::write(folder_dir.join("a.md"), "替代文件").unwrap();

    // Resolving id_a must detect disk mismatch, sync VirtualTree, and open b.md (not the replacement a.md)
    let resolved = state.resolve_from_node_id(&lib.id, &id_a).unwrap();
    assert_eq!(resolved.path, "b.md", "old node_id must follow renamed file b.md, not replacement a.md");
    // Resolving the NEW a.md by path must return a DIFFERENT node_id than id_a
    let new_id_a = state.resolve_to_node_id(&lib.id, None, "a.md").unwrap();
    assert_ne!(new_id_a, id_a, "replacement a.md must not inherit moved file's old node_id");

    drop(state);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn migrate_folder_props_preserves_db_metadata_when_subdir_temporarily_missing() {
    let root = std::env::temp_dir().join(format!("sl-mig-missing-sub-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let cfg = root.join("config");
    let data = root.join("data");
    let folder_dir = root.join("folder");
    fs::create_dir_all(&cfg).unwrap();
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&folder_dir).unwrap();

    let lib = Library {
        id: "rw-missing".into(),
        title: "同步文件夹".into(),
        kind: "folder".into(),
        source: folder_dir.to_string_lossy().into_owned(),
        writable: true,
        exts: vec!["md".into()],
        ..Default::default()
    };
    let state = AppState::new(cfg, data);
    state.libraries.write().unwrap().push(lib.clone());

    // Seed legacy props + alias for a file in a temporarily absent subdir
    let mut dims = Dims::new();
    dims.insert("tags".into(), vec!["珍贵标签".into()]);
    state.props.set(&lib.id, None, "sub/doc.md", &dims).unwrap();
    state.props.set_aliases(&lib.id, None, "sub/doc.md", &["旧别名".into()]).unwrap();

    // Run migration while `sub/` is missing: must NOT delete props/aliases from props.db
    state.migrate_folder_props_to_meta_json(&lib).unwrap();
    assert_eq!(
        state.props.get(&lib.id, None, "sub/doc.md").unwrap().get("tags"),
        Some(&vec!["珍贵标签".to_string()])
    );
    assert_eq!(
        state.props.aliases(&lib.id, None, "sub/doc.md").unwrap(),
        vec!["旧别名".to_string()]
    );

    // Once `sub/doc.md` returns (already having its own Tag in `.meta.json`),
    // migration must UNION both tags instead of overwriting.
    fs::create_dir_all(folder_dir.join("sub")).unwrap();
    fs::write(folder_dir.join("sub/doc.md"), "# 恢复的文件").unwrap();
    {
        let mut existing = Dims::new();
        existing.insert("tags".into(), vec!["已有标签".into()]);
        state.folder(&lib).unwrap().set_dir_meta_dims("sub/doc.md", &existing).unwrap();
    }
    state.migrate_folder_props_to_meta_json(&lib).unwrap();
    let f = state.folder(&lib).unwrap();
    let tags = f.dir_meta_own_dims("sub/doc.md").get("tags").cloned().unwrap_or_default();
    assert!(tags.contains(&"已有标签".to_string()), "existing tag lost: {:?}", tags);
    assert!(tags.contains(&"珍贵标签".to_string()), "migrated tag lost: {:?}", tags);
    assert_eq!(f.dir_meta_own_aliases("sub/doc.md"), vec!["旧别名".to_string()]);

    drop(state);
    let _ = fs::remove_dir_all(&root);
}

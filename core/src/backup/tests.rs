use super::*;
use crate::history::History;
use crate::notes::NotesStore;

#[test]
fn backup_inspect_stage_and_apply_roundtrip() {
    let src_root = make_temp_dir("sl-bak-test-src").unwrap();
    let src_cfg = src_root.0.join("config");
    let src_data = src_root.0.join("data");
    fs::create_dir_all(&src_cfg).unwrap();
    fs::create_dir_all(src_data.join("repos/notes-1/attachments")).unwrap();
    fs::create_dir_all(src_data.join("repos/notes-1/index")).unwrap();

    fs::write(
        src_cfg.join("settings.json"),
        r#"{"theme":"dark","aiPresets":[{"id":"p1","apiKey":"secret-key-123"}]}"#,
    )
    .unwrap();
    fs::write(
        src_cfg.join("libraries.json"),
        r#"{"libraries":[{"id":"notes-1","title":"我的笔记","kind":"notes","source":"","tree":""}]}"#,
    )
    .unwrap();
    fs::write(src_cfg.join("mcp.json"), r#"{"enabled":true,"token":"tok-999"}"#).unwrap();
    fs::write(src_cfg.join("git.json"), r#"{"git_path":"/usr/bin/git"}"#).unwrap();
    fs::write(src_data.join("workspace.json"), r#"{"version":2}"#).unwrap();
    fs::write(src_data.join("repos/notes-1/attachments/pic.png"), b"PNGDATA").unwrap();
    fs::write(src_data.join("repos/notes-1/index/meta.json"), b"STALE").unwrap();

    // Keep SQLite connections open while backing up to prove hot snapshot works.
    let history = History::open(&src_data.join("history.db")).unwrap();
    history.touch("notes-1", "1", None, "测试文档").unwrap();
    history.set_progress("notes-1", "1", "p10", Some("orig")).unwrap();

    let notes = NotesStore::open(&src_data.join("repos/notes-1/notes.db")).unwrap();
    let note_id = notes.create(None, "第一篇笔记", "正文内容").unwrap();

    let archive = src_root.0.join("out.smartbak");
    let res = create_backup(
        &src_cfg,
        &src_data,
        &archive,
        "26.11.25",
        &BackupOptions {
            include_secrets: false,
            include_dicts: false,
        },
    )
    .unwrap();
    assert!(res.archive_bytes > 0);
    assert!(res.manifest.files.iter().all(|f| !f.path.contains("/index/")));
    assert!(res.manifest.files.iter().all(|f| f.path != "config/git.json"));

    let insp = inspect_backup(&archive).unwrap();
    assert!(insp.has_settings);
    assert!(insp.has_history);
    assert_eq!(insp.internal_notes_count, 1);

    // Stage and apply into a fresh target directory.
    let dst_root = make_temp_dir("sl-bak-test-dst").unwrap();
    let dst_cfg = dst_root.0.join("config");
    let dst_data = dst_root.0.join("data");
    fs::create_dir_all(&dst_cfg).unwrap();
    fs::create_dir_all(&dst_data).unwrap();
    fs::write(dst_cfg.join("settings.json"), r#"{"theme":"light"}"#).unwrap();

    stage_restore(&archive, &dst_data).unwrap();
    let applied = apply_pending_restore(&dst_cfg, &dst_data).unwrap();
    assert!(applied.is_some());
    assert!(!dst_data.join(PENDING_DIR).exists());

    // Secrets were stripped because include_secrets = false.
    let restored_settings: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dst_cfg.join("settings.json")).unwrap()).unwrap();
    assert_eq!(restored_settings["theme"], "dark");
    assert_eq!(restored_settings["aiPresets"][0]["apiKey"], "");

    let restored_mcp: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dst_cfg.join("mcp.json")).unwrap()).unwrap();
    assert_eq!(restored_mcp["token"], "");

    // History & reading progress survived intact.
    let h2 = History::open(&dst_data.join("history.db")).unwrap();
    let list = h2.list("", 10).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].lb.as_deref(), Some("p10"));

    // Internal notes & attachments survived intact.
    let n2 = NotesStore::open(&dst_data.join("repos/notes-1/notes.db")).unwrap();
    let doc = n2.get(note_id).unwrap().unwrap();
    assert_eq!(doc.content, "正文内容");
    assert_eq!(
        fs::read(dst_data.join("repos/notes-1/attachments/pic.png")).unwrap(),
        b"PNGDATA"
    );

    // Old settings were backed up to .restore_bak.
    assert!(dst_data.join(BACKUP_OLD_DIR).join("config/settings.json").is_file());
}

#[test]
fn restoring_never_keeps_delete_ownership_or_enables_mcp() {
    let libs = br#"[{"id":"x","title":"x","cloned_by_app":true,"remote":"https://e/x"},{"id":"y","title":"y"}]"#;
    let out = sanitize_libraries_for_restore(libs).unwrap();
    let val: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert!(val[0].get("cloned_by_app").is_none());
    assert_eq!(val[1]["id"], "y");
    // Malformed files are rejected so the current registry is kept, not wiped.
    assert!(sanitize_libraries_for_restore(b"not json").is_none());
    assert!(sanitize_libraries_for_restore(br#"{"x":1}"#).is_none());

    let mcp = strip_mcp_secrets(
        br#"{"enabled":true,"allow_write":true,"token":"known","port":27123}"#,
    )
    .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&mcp).unwrap();
    assert_eq!(v["enabled"], false);
    assert_eq!(v["token"], "");
    assert_eq!(v["allow_write"], true);
}

#[test]
fn refuses_directories_deeper_than_the_limit() {
    let root = make_temp_dir("sl-bak-depth").unwrap();
    let mut p = root.0.clone();
    for _ in 0..(crate::folder::MAX_DIR_DEPTH + 2) {
        p = p.join("d");
    }
    fs::create_dir_all(&p).unwrap();
    let mut out = Vec::new();
    let err = collect_dir_files(&root.0, &root.0, &mut out, 0).unwrap_err();
    assert!(err.contains("层级"), "{err}");
}

#[test]
fn backup_rejects_corrupt_secret_config_and_counts_object_registry_and_relocates_dicts() {
    let src_root = make_temp_dir("sl-bak-edge-src").unwrap();
    let src_cfg = src_root.0.join("config");
    let src_data = src_root.0.join("data");
    fs::create_dir_all(&src_cfg).unwrap();
    fs::create_dir_all(src_data.join("dicts")).unwrap();
    fs::write(src_data.join("dicts/test.dict"), b"DICT").unwrap();
    fs::write(
        src_cfg.join("libraries.json"),
        r#"{"libraries":[{"id":"ext-1","title":"外部库","kind":"folder","source":"/tmp/ext-1","tree":""},{"id":"notes-1","title":"笔记","kind":"notes","source":"","tree":""}]}"#,
    )
    .unwrap();
    fs::write(
        src_cfg.join("dicts.json"),
        serde_json::json!({
            "paths": [
                src_data.join("dicts").to_string_lossy().to_string(),
                "C:/custom-external-dicts"
            ]
        })
        .to_string(),
    )
    .unwrap();
    fs::create_dir_all(src_data.join("repos/notes-1")).unwrap();
    let _notes_1 = crate::notes::NotesStore::open(&src_data.join("repos/notes-1/notes.db")).unwrap();

    // 1. Corrupt settings.json must fail export when include_secrets is false.
    fs::write(src_cfg.join("settings.json"), r#"{"apiKey":"LEAK-ME""#).unwrap();
    let archive = src_root.0.join("out.smartbak");
    let err = create_backup(
        &src_cfg,
        &src_data,
        &archive,
        "26.11.28",
        &BackupOptions { include_secrets: false, include_dicts: true },
    )
    .expect_err("corrupt settings.json must abort sanitized backup");
    assert!(err.contains("settings.json"), "unexpected err: {}", err);

    // 2. Fix settings.json -> export succeeds, object-format libraries.json counts external library.
    fs::write(src_cfg.join("settings.json"), r#"{"theme":"dark"}"#).unwrap();
    create_backup(
        &src_cfg,
        &src_data,
        &archive,
        "26.11.28",
        &BackupOptions { include_secrets: false, include_dicts: true },
    )
    .unwrap();
    let info = inspect_backup(&archive).unwrap();
    assert_eq!(info.manifest.libraries.len(), 2);
    assert_eq!(info.manifest.libraries.iter().filter(|l| !l.internal).count(), 1);

    // 3. Stage restore to a new directory and simulate a failed first attempt followed by retry.
    let dst_root = make_temp_dir("sl-bak-edge-dst").unwrap();
    let dst_cfg = dst_root.0.join("config");
    let dst_data = dst_root.0.join("data");
    fs::create_dir_all(&dst_cfg).unwrap();
    fs::create_dir_all(&dst_data).unwrap();
    fs::write(dst_cfg.join("settings.json"), r#"{"theme":"light"}"#).unwrap();
    stage_restore(&archive, &dst_data).unwrap();

    // Make destination workspace.json a directory so first restore fails after restoring settings.json.
    fs::write(dst_data.join(PENDING_DIR).join("data/workspace.json"), b"{}").unwrap();
    fs::create_dir_all(dst_data.join("workspace.json")).unwrap();
    assert!(apply_pending_restore(&dst_cfg, &dst_data).is_err());
    // Failed restore must automatically roll back settings.json so no mixed-version state remains.
    let rolled_back = fs::read_to_string(dst_cfg.join("settings.json")).unwrap();
    assert!(rolled_back.contains("light"), "expected rollback to light, got: {}", rolled_back);
    let first_bak = fs::read_to_string(dst_data.join(BACKUP_OLD_DIR).join("config/settings.json")).unwrap();
    assert!(first_bak.contains("light"));

    // Second attempt fails again: original .restore_bak must STILL hold "light", not "dark",
    // and settings.json remains rolled back to "light".
    assert!(apply_pending_restore(&dst_cfg, &dst_data).is_err());
    let rolled_back2 = fs::read_to_string(dst_cfg.join("settings.json")).unwrap();
    assert!(rolled_back2.contains("light"), "expected rollback to light on retry, got: {}", rolled_back2);
    let second_bak = fs::read_to_string(dst_data.join(BACKUP_OLD_DIR).join("config/settings.json")).unwrap();
    assert!(second_bak.contains("light"));

    // Remove the blocker and remove source dicts dir so relocation triggers cleanly.
    fs::remove_dir_all(dst_data.join("workspace.json")).unwrap();
    fs::remove_dir_all(src_data.join("dicts")).unwrap();
    apply_pending_restore(&dst_cfg, &dst_data).unwrap();

    let dicts_cfg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dst_cfg.join("dicts.json")).unwrap()).unwrap();
    let paths: Vec<&str> = dicts_cfg["paths"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(paths.contains(&dst_data.join("dicts").to_string_lossy().as_ref()));
    assert!(paths.contains(&"C:/custom-external-dicts"));
}

#[test]
fn backup_snapshots_notes_before_snapshots_db_and_enforces_size_limits() {
    let root = make_temp_dir("sl-bak-order").unwrap();
    let cfg = root.0.join("config");
    let data = root.0.join("data");
    fs::create_dir_all(&cfg).unwrap();
    fs::create_dir_all(data.join("repos/lib-1")).unwrap();
    fs::write(
        cfg.join("libraries.json"),
        b"{\"libraries\":[{\"id\":\"lib-1\",\"kind\":\"notes\",\"title\":\"Lib 1\",\"source\":\"\",\"tree\":\"\"}]}",
    )
    .unwrap();
    // Create valid SQLite databases for notes.db and snapshots.db
    let _notes = crate::notes::NotesStore::open(&data.join("repos/lib-1/notes.db")).unwrap();
    let _snaps = crate::snapshots::SnapshotStore::open(&data.join("snapshots.db")).unwrap();

    let archive = root.0.join("order.smartbak");
    create_backup(
        &cfg,
        &data,
        &archive,
        "26.12.01",
        &BackupOptions { include_secrets: true, include_dicts: false },
    )
    .unwrap();

    let info = inspect_backup(&archive).unwrap();
    let notes_pos = info
        .manifest
        .files
        .iter()
        .position(|f| f.path == "data/repos/lib-1/notes.db")
        .expect("notes.db must be in manifest");
    let snaps_pos = info
        .manifest
        .files
        .iter()
        .position(|f| f.path == "data/snapshots.db")
        .expect("snapshots.db must be in manifest");
    assert!(
        notes_pos < snaps_pos,
        "notes.db (idx {}) must be snapshotted before snapshots.db (idx {})",
        notes_pos,
        snaps_pos
    );

    // Verify write-side size limits mirror restore-side limits
    assert!(check_backup_write_limits("big.bin", MAX_ENTRY_BYTES + 1, 0, MAX_ENTRY_BYTES, MAX_RESTORE_BYTES).is_err());
    assert!(check_backup_write_limits("part.bin", 1024, MAX_RESTORE_BYTES - 512, MAX_ENTRY_BYTES, MAX_RESTORE_BYTES).is_err());
    assert!(check_backup_write_limits("ok.bin", 1024, 0, MAX_ENTRY_BYTES, MAX_RESTORE_BYTES).is_ok());

    // Verify rollback_failed.txt persistently blocks subsequent startups
    let pending = data.join(PENDING_DIR);
    fs::create_dir_all(&pending).unwrap();
    fs::write(pending.join(ROLLBACK_FAILED_FILE), b"disk full during rollback").unwrap();
    let err = apply_pending_restore(&cfg, &data).unwrap_err();
    assert!(is_rollback_failed_error(&err), "expected rollback_failed error, got: {}", err);
}

#[test]
fn restore_removes_post_backup_extra_repos_and_fails_when_marks_marker_unwritable() {
    let root = make_temp_dir("sl-bak-extra-repo").unwrap();
    let src_cfg = root.0.join("src_cfg");
    let src_data = root.0.join("src_data");
    fs::create_dir_all(&src_cfg).unwrap();
    fs::create_dir_all(src_data.join("repos/lib-1")).unwrap();
    fs::write(
        src_cfg.join("libraries.json"),
        b"{\"libraries\":[{\"id\":\"lib-1\",\"kind\":\"notes\",\"title\":\"Lib 1\",\"source\":\"\",\"tree\":\"\"}]}",
    )
    .unwrap();
    let _notes = crate::notes::NotesStore::open(&src_data.join("repos/lib-1/notes.db")).unwrap();

    let archive = root.0.join("snap.smartbak");
    create_backup(
        &src_cfg,
        &src_data,
        &archive,
        "26.12.02",
        &BackupOptions { include_secrets: true, include_dicts: false },
    )
    .unwrap();

    // Destination has a post-backup private repo `lib-2`
    let dst_cfg = root.0.join("dst_cfg");
    let dst_data = root.0.join("dst_data");
    fs::create_dir_all(&dst_cfg).unwrap();
    fs::create_dir_all(dst_data.join("repos/lib-2")).unwrap();
    let priv_notes = crate::notes::NotesStore::open(&dst_data.join("repos/lib-2/notes.db")).unwrap();
    priv_notes.create(None, "私人笔记", "机密").unwrap();
    drop(priv_notes);

    // 1. Making RESTORE_MARKS_MARKER a directory must fail restore & roll back cleanly
    stage_restore(&archive, &dst_data).unwrap();
    fs::create_dir_all(dst_data.join(RESTORE_MARKS_MARKER)).unwrap();
    assert!(apply_pending_restore(&dst_cfg, &dst_data).is_err());
    assert!(dst_data.join("repos/lib-2/notes.db").is_file(), "rollback must preserve lib-2");

    // 2. Remove blocker -> restore succeeds and removes orphaned post-backup `repos/lib-2`
    fs::remove_dir_all(dst_data.join(RESTORE_MARKS_MARKER)).unwrap();
    apply_pending_restore(&dst_cfg, &dst_data).unwrap();
    assert!(dst_data.join("repos/lib-1/notes.db").is_file());
    assert!(!dst_data.join("repos/lib-2").exists(), "orphaned post-backup repo must be removed");
    assert!(dst_data.join(BACKUP_OLD_DIR).join("data/repos/lib-2/notes.db").is_file());
}

#[test]
fn restore_done_marker_outside_pending_prevents_replay_and_preserves_post_backup_bound_folder() {
    let root = make_temp_dir("sl-bak-p1-01-03").unwrap();
    let src_cfg = root.0.join("src_cfg");
    let src_data = root.0.join("src_data");
    fs::create_dir_all(&src_cfg).unwrap();
    fs::create_dir_all(src_data.join("repos/lib-1")).unwrap();
    fs::write(
        src_cfg.join("libraries.json"),
        b"{\"libraries\":[{\"id\":\"lib-1\",\"kind\":\"notes\",\"title\":\"Lib 1\",\"source\":\"\",\"tree\":\"\"}]}",
    )
    .unwrap();
    let n = crate::notes::NotesStore::open(&src_data.join("repos/lib-1/notes.db")).unwrap();
    n.create(None, "备份笔记", "原始内容").unwrap();
    drop(n);

    let archive = root.0.join("snap.smartbak");
    create_backup(
        &src_cfg,
        &src_data,
        &archive,
        "26.12.02",
        &BackupOptions { include_secrets: true, include_dicts: false },
    )
    .unwrap();

    let dst_cfg = root.0.join("dst_cfg");
    let dst_data = root.0.join("dst_data");
    fs::create_dir_all(&dst_cfg).unwrap();
    // P1-03: external folder bound AFTER backup inside `data/repos/post-bound`
    let post_bound = dst_data.join("repos/post-bound");
    fs::create_dir_all(&post_bound).unwrap();
    fs::write(post_bound.join("article.md"), "# 原文").unwrap();
    let _decoy = crate::notes::NotesStore::open(&post_bound.join("notes.db")).unwrap();
    drop(_decoy);
    let pre_libs = serde_json::json!({
        "libraries": [{
            "id": "post-bound",
            "kind": "folder",
            "title": "后绑定原文",
            "source": post_bound.to_string_lossy().to_string()
        }]
    });
    fs::write(dst_cfg.join("libraries.json"), serde_json::to_vec(&pre_libs).unwrap()).unwrap();

    stage_restore(&archive, &dst_data).unwrap();
    apply_pending_restore(&dst_cfg, &dst_data).unwrap();
    assert!(
        post_bound.join("article.md").is_file(),
        "post-backup bound folder source under repos/ must not be deleted by restore"
    );

    // P1-01: Simulate leftover `.pending_restore/ready.json` with `.restore_done`
    // outside `.pending_restore/` (as when `ready.json` was locked on Windows).
    let pending = dst_data.join(PENDING_DIR);
    fs::create_dir_all(&pending).unwrap();
    fs::write(pending.join(READY_FILE), b"{\"version\":1}").unwrap();
    fs::write(dst_data.join(RESTORE_DONE_MARKER), b"1").unwrap();
    // Write a new note after restore and verify a second startup never replays!
    let restored_notes = crate::notes::NotesStore::open(&dst_data.join("repos/lib-1/notes.db")).unwrap();
    let new_id = restored_notes.create(None, "还原后新增", "必须保留").unwrap();
    drop(restored_notes);

    let replay = apply_pending_restore(&dst_cfg, &dst_data).unwrap();
    assert!(replay.is_none(), "completed restore must not replay on next startup");
    assert!(dst_data.join("repos/lib-1/notes.db").is_file());
    let check = crate::notes::NotesStore::open(&dst_data.join("repos/lib-1/notes.db")).unwrap();
    assert!(check.get(new_id).unwrap().is_some(), "post-restore note must remain intact");
}

#[test]
fn create_backup_rejects_corrupt_libraries_json_and_restore_preserves_bound_index_source() {
    let dir = make_temp_dir("sl-backup-p1").unwrap();
    let src_cfg = dir.0.join("src-cfg");
    let src_data = dir.0.join("src-data");
    fs::create_dir_all(&src_cfg).unwrap();
    fs::create_dir_all(src_data.join("repos/demo")).unwrap();
    let notes = crate::notes::NotesStore::open(&src_data.join("repos/demo/notes.db")).unwrap();
    notes.create(None, "备份笔记", "正文").unwrap();
    drop(notes);

    // 1. Corrupt libraries.json must be rejected during backup creation.
    fs::write(src_cfg.join("libraries.json"), b"{ not valid json").unwrap();
    let bad_bak = dir.0.join("bad.smartbak");
    assert!(
        create_backup(&src_cfg, &src_data, &bad_bak, "26.12.6", &BackupOptions::default()).is_err(),
        "create_backup must reject corrupt libraries.json"
    );

    // 2. Valid backup containing internal notes repo `demo`.
    fs::write(
        src_cfg.join("libraries.json"),
        r#"{"libraries":[{"id":"demo","kind":"notes","title":"Demo","source":"","tree":""}]}"#,
    )
    .unwrap();
    let good_bak = dir.0.join("good.smartbak");
    create_backup(&src_cfg, &src_data, &good_bak, "26.12.6", &BackupOptions::default()).unwrap();

    // 3. Target machine has an external folder library whose source is `repos/demo/index`.
    let dst_cfg = dir.0.join("dst-cfg");
    let dst_data = dir.0.join("dst-data");
    let bound_index = dst_data.join("repos/demo/index");
    fs::create_dir_all(&dst_cfg).unwrap();
    fs::create_dir_all(&bound_index).unwrap();
    fs::write(bound_index.join("manuscript.md"), "# 珍贵手稿\n").unwrap();
    fs::write(
        dst_cfg.join("libraries.json"),
        serde_json::json!({
            "libraries": [{
                "id": "ext-manuscript",
                "kind": "folder",
                "title": "手稿",
                "source": bound_index.to_string_lossy(),
                "tree": ""
            }]
        })
        .to_string(),
    )
    .unwrap();

    stage_restore(&good_bak, &dst_data).unwrap();
    apply_pending_restore(&dst_cfg, &dst_data).unwrap();
    assert!(
        bound_index.join("manuscript.md").is_file(),
        "restore must never delete external user docs located at repos/<id>/index"
    );
}

#[test]
fn backup_and_restore_enforce_bidirectional_consistency_attachments_overlap_and_preserve_bak() {
    let dir = make_temp_dir("sl-backup-invariants").unwrap();
    let src_cfg = dir.0.join("src-cfg");
    let src_data = dir.0.join("src-data");
    fs::create_dir_all(&src_cfg).unwrap();
    fs::create_dir_all(src_data.join("repos/demo")).unwrap();
    let out_bak = dir.0.join("out.smartbak");

    // 1. Orphan notes.db with empty registry must be rejected by create_backup.
    fs::write(src_cfg.join("libraries.json"), b"{\"libraries\":[]}").unwrap();
    let n = crate::notes::NotesStore::open(&src_data.join("repos/demo/notes.db")).unwrap();
    n.create(None, "笔记", "正文").unwrap();
    drop(n);
    assert!(create_backup(&src_cfg, &src_data, &out_bak, "26.12.6", &BackupOptions::default()).is_err());

    // 2. Registry entry with only `id` (missing kind/title) must be rejected by create_backup.
    fs::write(src_cfg.join("libraries.json"), b"{\"libraries\":[{\"id\":\"demo\"}]}").unwrap();
    assert!(create_backup(&src_cfg, &src_data, &out_bak, "26.12.6", &BackupOptions::default()).is_err());

    // 3. Registry declaring a notes library whose notes.db is missing must be rejected by create_backup.
    fs::write(
        src_cfg.join("libraries.json"),
        r#"{"libraries":[
            {"id":"demo","kind":"notes","title":"Demo","source":"","tree":""},
            {"id":"missing-db","kind":"notes","title":"Missing","source":"","tree":""}
        ]}"#,
    )
    .unwrap();
    let missing_err = create_backup(&src_cfg, &src_data, &out_bak, "26.12.6", &BackupOptions::default())
        .expect_err("missing notes.db must fail backup");
    assert!(missing_err.contains("missing-db"), "got: {missing_err}");

    // 4. Valid backup with `demo` + an attachment file.
    fs::write(
        src_cfg.join("libraries.json"),
        r#"{"libraries":[{"id":"demo","kind":"notes","title":"Demo","source":"","tree":""}]}"#,
    )
    .unwrap();
    fs::create_dir_all(src_data.join("repos/demo/attachments")).unwrap();
    fs::write(src_data.join("repos/demo/attachments/pic.png"), b"png").unwrap();
    create_backup(&src_cfg, &src_data, &out_bak, "26.12.6", &BackupOptions::default()).unwrap();

    // 5. Target has `repos/demo/attachments` bound as an external folder library AND a previous `.restore_bak`.
    let dst_cfg = dir.0.join("dst-cfg");
    let dst_data = dir.0.join("dst-data");
    let bound_att = dst_data.join("repos/demo/attachments");
    let prev_bak_sentinel = dst_data.join(BACKUP_OLD_DIR).join("keep-me.txt");
    fs::create_dir_all(&dst_cfg).unwrap();
    fs::create_dir_all(&bound_att).unwrap();
    fs::create_dir_all(prev_bak_sentinel.parent().unwrap()).unwrap();
    fs::write(&prev_bak_sentinel, b"previous recovery copy").unwrap();
    fs::write(bound_att.join("manuscript.md"), "# 外部手稿\n").unwrap();
    fs::write(
        dst_cfg.join("libraries.json"),
        serde_json::json!({
            "libraries": [{
                "id": "ext-att",
                "kind": "folder",
                "title": "外部手稿",
                "source": bound_att.to_string_lossy(),
                "tree": ""
            }]
        })
        .to_string(),
    )
    .unwrap();

    stage_restore(&out_bak, &dst_data).unwrap();
    let err = apply_pending_restore(&dst_cfg, &dst_data)
        .expect_err("restore overlapping bound attachments dir must be rejected");
    assert!(err.contains("外部资料源"), "got: {err}");
    assert!(bound_att.join("manuscript.md").is_file(), "external manuscript.md must stay intact");
    assert!(prev_bak_sentinel.is_file(), "rejected preflight must preserve previous .restore_bak");

    // 6. Dry-run `simulate_restore` catches the exact same overlap without touching disk.
    let sim_blocked = simulate_restore(&out_bak, &dst_cfg, &dst_data).unwrap();
    assert!(!sim_blocked.can_restore);
    assert!(sim_blocked.blocking_errors.iter().any(|e| e.contains("外部资料源")));
    assert!(prev_bak_sentinel.is_file());

    // 7. Dry-run against a clean target with an extra local note lib reports will_remove_notes.
    let dst2_cfg = dir.0.join("dst2-cfg");
    let dst2_data = dir.0.join("dst2-data");
    fs::create_dir_all(&dst2_cfg).unwrap();
    fs::create_dir_all(dst2_data.join("repos/local-only")).unwrap();
    let _local = crate::notes::NotesStore::open(&dst2_data.join("repos/local-only/notes.db")).unwrap();
    let sim_ok = simulate_restore(&out_bak, &dst2_cfg, &dst2_data).unwrap();
    assert!(sim_ok.can_restore);
    assert_eq!(sim_ok.will_remove_notes, vec!["local-only".to_string()]);
    assert!(!dst2_data.join(PENDING_DIR).exists(), "dry-run must not create .pending_restore");
}

#[test]
fn backup_restore_guards_corrupt_sqlite_dicts_overlap_settings_only_and_user_tmp() {
    let dir = make_temp_dir("sl-backup-strict-p1").unwrap();

    // 1. Top-level array registry or entry missing `tree` must be rejected.
    let bad_cfg = dir.0.join("bad-cfg");
    let bad_data = dir.0.join("bad-data");
    fs::create_dir_all(&bad_cfg).unwrap();
    fs::create_dir_all(&bad_data).unwrap();
    let bad_out = dir.0.join("bad.smartbak");
    fs::write(bad_cfg.join("libraries.json"), b"[{\"id\":\"a\",\"kind\":\"folder\",\"title\":\"A\",\"source\":\"/x\",\"tree\":\"\"}]").unwrap();
    assert!(create_backup(&bad_cfg, &bad_data, &bad_out, "26.12.6", &BackupOptions::default()).is_err());
    fs::write(bad_cfg.join("libraries.json"), b"{\"libraries\":[{\"id\":\"a\",\"kind\":\"folder\",\"title\":\"A\",\"source\":\"/x\"}]}").unwrap();
    assert!(create_backup(&bad_cfg, &bad_data, &bad_out, "26.12.6", &BackupOptions::default()).is_err());

    // 2. Settings-only backup (no libraries.json) preserves target's local notes.db,
    //    AND creating backup preserves a pre-existing user `daily.smartbak.tmp`.
    let s_cfg = dir.0.join("s-cfg");
    let s_data = dir.0.join("s-data");
    fs::create_dir_all(&s_cfg).unwrap();
    fs::create_dir_all(&s_data).unwrap();
    fs::write(s_cfg.join("settings.json"), b"{\"theme\":\"dark\"}").unwrap();
    let daily = dir.0.join("daily.smartbak");
    let user_tmp = dir.0.join("daily.smartbak.tmp");
    fs::write(&user_tmp, b"user data").unwrap();
    create_backup(&s_cfg, &s_data, &daily, "26.12.6", &BackupOptions::default()).unwrap();
    assert!(user_tmp.is_file(), "create_backup must not delete user daily.smartbak.tmp");

    let t_cfg = dir.0.join("t-cfg");
    let t_data = dir.0.join("t-data");
    fs::create_dir_all(&t_cfg).unwrap();
    fs::create_dir_all(t_data.join("repos/demo")).unwrap();
    fs::write(
        t_cfg.join("libraries.json"),
        b"{\"libraries\":[{\"id\":\"demo\",\"kind\":\"notes\",\"title\":\"Demo\",\"source\":\"\",\"tree\":\"\"}]}",
    )
    .unwrap();
    let n = crate::notes::NotesStore::open(&t_data.join("repos/demo/notes.db")).unwrap();
    n.create(None, "保留", "内容").unwrap();
    drop(n);
    let sim_s = simulate_restore(&daily, &t_cfg, &t_data).unwrap();
    assert!(sim_s.can_restore);
    assert!(sim_s.will_remove_notes.is_empty(), "settings-only backup must not remove local notes");
    stage_restore(&daily, &t_data).unwrap();
    apply_pending_restore(&t_cfg, &t_data).unwrap();
    assert!(t_data.join("repos/demo/notes.db").is_file(), "local notes.db must remain intact");

    // 3. Corrupt notes.db inside archive must be rejected by both simulate_restore & apply_pending_restore.
    let c_bak = dir.0.join("corrupt-db.smartbak");
    {
        let f = File::create(&c_bak).unwrap();
        let mut z = ZipWriter::new(f);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let libs_bytes = b"{\"libraries\":[{\"id\":\"demo\",\"kind\":\"notes\",\"title\":\"Demo\",\"source\":\"\",\"tree\":\"\"}]}";
        let garbage = b"not a sqlite database at all!";
        z.start_file("config/libraries.json", opts).unwrap();
        z.write_all(libs_bytes).unwrap();
        z.start_file("data/repos/demo/notes.db", opts).unwrap();
        z.write_all(garbage).unwrap();
        let manifest = BackupManifest {
            format: BACKUP_FORMAT.into(),
            version: BACKUP_VERSION,
            app_version: "26.12.6".into(),
            created_at: 1,
            source_os: std::env::consts::OS.into(),
            include_secrets: false,
            include_dicts: false,
            source_dicts_dir: None,
            libraries: vec![],
            files: vec![
                BackupFileEntry { path: "config/libraries.json".into(), bytes: libs_bytes.len() as u64, sha256: None },
                BackupFileEntry { path: "data/repos/demo/notes.db".into(), bytes: garbage.len() as u64, sha256: None },
            ],
        };
        z.start_file("manifest.json", opts).unwrap();
        z.write_all(&serde_json::to_vec(&manifest).unwrap()).unwrap();
        z.finish().unwrap();
    }
    let sim_corrupt = simulate_restore(&c_bak, &t_cfg, &t_data).unwrap();
    assert!(!sim_corrupt.can_restore, "corrupt notes.db must fail simulate_restore");
    stage_restore(&c_bak, &t_data).unwrap();
    assert!(apply_pending_restore(&t_cfg, &t_data).is_err(), "corrupt notes.db must fail apply_pending_restore");
    assert!(crate::notes::NotesStore::open(&t_data.join("repos/demo/notes.db")).is_ok());

    // 4. Backup with dicts overlapping a bound folder under `data/dicts/reader` must be rejected.
    let d_cfg = dir.0.join("d-cfg");
    let d_data = dir.0.join("d-data");
    fs::create_dir_all(&d_cfg).unwrap();
    fs::create_dir_all(d_data.join("dicts")).unwrap();
    fs::write(d_data.join("dicts/a.words"), b"dict").unwrap();
    let d_bak = dir.0.join("with-dicts.smartbak");
    create_backup(&d_cfg, &d_data, &d_bak, "26.12.6", &BackupOptions { include_secrets: false, include_dicts: true }).unwrap();

    let td_cfg = dir.0.join("td-cfg");
    let td_data = dir.0.join("td-data");
    let bound_reader = td_data.join("dicts/reader");
    fs::create_dir_all(&td_cfg).unwrap();
    fs::create_dir_all(&bound_reader).unwrap();
    fs::write(bound_reader.join("my.md"), "# Keep me\n").unwrap();
    fs::write(
        td_cfg.join("libraries.json"),
        serde_json::json!({
            "libraries": [{
                "id": "reader",
                "kind": "folder",
                "title": "Reader",
                "source": bound_reader.to_string_lossy(),
                "tree": ""
            }]
        })
        .to_string(),
    )
    .unwrap();
    let sim_dicts = simulate_restore(&d_bak, &td_cfg, &td_data).unwrap();
    assert!(!sim_dicts.can_restore, "dicts overlap must fail simulate_restore");
    stage_restore(&d_bak, &td_data).unwrap();
    assert!(apply_pending_restore(&td_cfg, &td_data).is_err());
    assert!(bound_reader.join("my.md").is_file(), "bound folder under data/dicts/reader must stay intact");
}

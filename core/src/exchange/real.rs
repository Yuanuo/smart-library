use super::*;

/// Needs the old packages: `cargo test -p smart-library-core real_old -- --ignored --nocapture`
#[test]
#[ignore]
fn real_old_packages() {
    for f in ["数据包-慧灯文集-20220517_160633.smartlib", "数据包-经目信息-20221002_113537.smartlib"] {
        let t = std::time::Instant::now();
        let mut p = Package::open(&std::path::Path::new("C:/Devx/smartLib.d").join(f)).unwrap();
        let store = NotesStore::memory().unwrap();
        let mut pics = 0;
        let n = import_into(&store, &mut p, None, false, &mut |_, _| (pics += 1, Ok(())).1, &mut |_, _| {}).unwrap();
        println!("{} -> {} notes, {} pictures, {:?}, top {:?}", p.title(), n, pics, t.elapsed(), store.children(None).unwrap().iter().take(6).map(|r| r.title.clone()).collect::<Vec<_>>());
        let rows = store.rows().unwrap();
        let md = rows.len();
        println!("rows {}", md);
        for r in store.rows().unwrap() {
            let note = store.get(r.id).unwrap().unwrap();
            if note.title.starts_with("二谛") || note.title.starts_with("2011.04") {
                let c = &note.content;
                let at = c.find("![](").or(c.find("[^1]")).unwrap_or(0);
                let from = (0..=at.saturating_sub(40)).rev().find(|i| c.is_char_boundary(*i)).unwrap_or(0);
                println!("== {} ({} chars)
{}
...
{}", note.title, c.len(), c.chars().take(80).collect::<String>(), c[from..].chars().take(200).collect::<String>());
                println!("tail: {}", c.chars().rev().take(60).collect::<Vec<_>>().into_iter().rev().collect::<String>());
            }
        }
    }
}

/// Needs the test data: `cargo test -p smart-library-core real_volume -- --ignored --nocapture`
#[test]
#[ignore]
fn real_volume_to_markdown() {
    let p = std::path::Path::new("C:/Devx/smartLib.d/bookcase.zip");
    let bc = crate::bookcase::Bookcase::open(Box::new(crate::source::ZipSource::open(p).unwrap())).unwrap();
    let vols = bc.volumes("T0262");
    let v = vols.iter().find(|v| v.exists).unwrap();
    let html = bc.volume_html(&v.path, &crate::render::RenderOptions::default()).unwrap().html;
    let md = html_to_md(&html);
    println!("{} chars, {} footnotes\n{}", md.len(), md.matches("]: ").count(), md.chars().take(1500).collect::<String>());
    assert!(md.contains("[^1]"));
    let back = crate::markdown::to_html(&md);
    assert!(back.contains("data-note="));
}

#[test]
fn smartdir_export_extract_and_import_notes() {
    let base = std::env::temp_dir().join(format!("sl-smartdir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let src = base.join("src");
    std::fs::create_dir_all(src.join("专题/子节")).unwrap();
    std::fs::create_dir_all(src.join(".smart-library/attachments/5c/99")).unwrap();
    std::fs::create_dir_all(src.join(".smart-library/trash")).unwrap();
    std::fs::write(src.join(".smart-library/trash/deleted.md"), "deleted").unwrap();

    let used_pic = "5c9907840123456789abcdef01234567.png";
    let unused_pic = "5c9900000123456789abcdef01234567.png";
    std::fs::write(src.join(".smart-library/attachments/5c/99").join(used_pic), [1, 2, 3]).unwrap();
    std::fs::write(src.join(".smart-library/attachments/5c/99").join(unused_pic), [9, 9]).unwrap();

    std::fs::write(
        src.join("专题/.meta.json"),
        r#"{"*": {"canon": "测试藏"}, "list": [{"name": "子节"}, {"name": "说明.md", "period": "现代", "aliases": ["使用指南"]}]}"#,
    ).unwrap();
    std::fs::write(src.join("专题/子节/.meta.json"), r#"{".":{"aliases":["子目录别名"]}}"#).unwrap();
    std::fs::write(
        src.join("专题/说明.md"),
        format!("正文 ![]( ../.smart-library/attachments/5c/99/{})\n![](../.smart-library/attachments/5c/99/{})", used_pic, used_pic),
    ).unwrap();
    std::fs::write(
        src.join("专题/子节/图.map.json"),
        crate::mindmap::new_data("图"),
    ).unwrap();
    std::fs::write(src.join("其他.txt"), "其他文本").unwrap();

    let folder = crate::folder::FolderLibrary::open(&src, crate::folder::FolderFilter::default()).unwrap();

    // 1. Partial export of single directory "专题"
    let pkg_path = base.join("topic.smartdir");
    let rep = export_folder_dir(&folder, "专题", &["专题".to_string()], false, &pkg_path, &mut |_, _, _| {}).unwrap();
    assert_eq!(rep.files, 1); // only used_pic, not unused_pic or trash
    assert!(rep.docs >= 2);

    let mut pkg = Package::open(&pkg_path).unwrap();
    assert!(pkg.is_dir_package());
    assert_eq!(pkg.title(), "专题");

    // 2. Extract to non-empty dir fails
    let nonempty = base.join("nonempty");
    std::fs::create_dir_all(&nonempty).unwrap();
    std::fs::write(nonempty.join("x.txt"), "x").unwrap();
    assert!(extract_dir_package(&mut pkg, &nonempty).is_err());

    // 3. Extract to empty dir succeeds and rewrites markdown attachment link depth
    let dest = base.join("dest");
    std::fs::create_dir_all(&dest).unwrap();
    extract_dir_package(&mut pkg, &dest).unwrap();
    assert!(!dest.join(".smart-library/trash").exists());
    assert!(dest.join(".smart-library/attachments/5c/99").join(used_pic).is_file());
    assert!(!dest.join(".smart-library/attachments/5c/99").join(unused_pic).exists());
    assert!(dest.join(".meta.json").is_file());
    let extracted_md = std::fs::read_to_string(dest.join("说明.md")).unwrap();
    assert!(extracted_md.contains(&format!("](.smart-library/attachments/5c/99/{})", used_pic)), "{}", extracted_md);
    assert!(!extracted_md.contains("](../.smart-library/"));

    // 4. Import .smartdir into internal notes library
    let store = NotesStore::memory().unwrap();
    let mut pics = Vec::new();
    let mut props_got: Vec<(i64, Dims)> = Vec::new();
    let mut pkg2 = Package::open(&pkg_path).unwrap();
    let mut aliases = std::collections::HashMap::new();
    let count = import_dir_into_notes_with_meta(
        &store,
        &mut pkg2,
        None,
        false,
        &mut |n, b| { pics.push((n.to_string(), b)); Ok(()) },
        &mut |id, d| props_got.push((id, d.clone())),
        &mut |id, names| { aliases.insert(id, names.to_vec()); },
    ).unwrap();
    assert_eq!(count, 3); // 子节 + 图 + 说明
    assert_eq!(pics.len(), 1);
    assert_eq!(pics[0].0, used_pic);
    let top = store.children(None).unwrap();
    assert_eq!(top[0].title, "子节");
    assert_eq!(top[1].title, "说明");
    assert_eq!(aliases[&top[0].id], ["子目录别名"]);
    assert_eq!(aliases[&top[1].id], ["使用指南"]);
    let note = store.get(top[1].id).unwrap().unwrap();
    assert!(note.content.contains(&format!("![](attach:{})", used_pic)), "{}", note.content);
    let note_dims = &props_got.iter().find(|(id, _)| *id == note.id).unwrap().1;
    assert_eq!(note_dims.get("canon"), Some(&vec!["测试藏".to_string()]));
    assert_eq!(note_dims.get("period"), Some(&vec!["现代".to_string()]));

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn import_dir_into_notes_preserves_gbk_markdown_and_writer_enforces_limits() {
    let base = std::env::temp_dir().join(format!("smart-library-gbk-dir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let src = base.join("src");
    std::fs::create_dir_all(&src).unwrap();

    // Write a GBK-encoded markdown file ("# 中文标题\n\n这是中文正文。")
    let (gbk_bytes, _, had_errors) = encoding_rs::GBK.encode("# 中文标题\n\n这是中文正文。");
    assert!(!had_errors);
    std::fs::write(src.join("gbk.md"), gbk_bytes.as_ref()).unwrap();

    let folder = crate::folder::FolderLibrary::open(&src, crate::folder::FolderFilter::default()).unwrap();
    let pkg_path = base.join("gbk.smartdir");
    export_folder_dir(&folder, "GBK 测试", &[], true, &pkg_path, &mut |_, _, _| {}).unwrap();

    let store = NotesStore::memory().unwrap();
    let mut pkg = Package::open(&pkg_path).unwrap();
    let count = import_dir_into_notes(
        &store,
        &mut pkg,
        None,
        false,
        &mut |_, _| Ok(()),
        &mut |_, _| {},
    )
    .unwrap();
    assert_eq!(count, 1);
    let top = store.children(None).unwrap();
    let note = store.get(top[0].id).unwrap().unwrap();
    assert!(note.content.contains("中文标题"), "got: {}", note.content);
    assert!(note.content.contains("这是中文正文"), "got: {}", note.content);
    assert!(!note.content.contains('\u{FFFD}'), "must not contain replacement char: {}", note.content);

    // Partial export of a single GBK Markdown file with an image in a subdirectory (depth changes)
    let sub_dir = src.join("sub");
    std::fs::create_dir_all(&sub_dir).unwrap();
    let pic = "5c990784000000000000000000000001.png";
    let pic_dir = src.join(".smart-library/attachments/5c/99");
    std::fs::create_dir_all(&pic_dir).unwrap();
    std::fs::write(pic_dir.join(pic), b"pngdata").unwrap();
    let sub_md = format!(
        "# 子目录中文\n\n![](../.smart-library/attachments/5c/99/{})\n",
        pic
    );
    let (sub_gbk, _, _) = encoding_rs::GBK.encode(&sub_md);
    std::fs::write(sub_dir.join("pic.md"), sub_gbk.as_ref()).unwrap();
    let folder2 = crate::folder::FolderLibrary::open(&src, crate::folder::FolderFilter::default()).unwrap();
    let single_pkg = base.join("single-gbk.smartdir");
    export_folder_dir(&folder2, "单篇GBK", &["sub/pic.md".to_string()], false, &single_pkg, &mut |_, _, _| {}).unwrap();
    let extract_dir = base.join("single-out");
    std::fs::create_dir_all(&extract_dir).unwrap();
    let mut spkg = Package::open(&single_pkg).unwrap();
    extract_dir_package(&mut spkg, &extract_dir).unwrap();
    let exported_md = std::fs::read_to_string(extract_dir.join("pic.md")).unwrap();
    assert!(exported_md.contains("子目录中文"), "got: {}", exported_md);
    assert!(!exported_md.contains('\u{FFFD}'), "must not contain replacement char: {}", exported_md);

    // Writer enforces single-entry and total-package limits
    let lim_path = base.join("lim.smartdir");
    let mut lim_w = PackageWriter::create(&lim_path).unwrap();
    lim_w.max_entry_bytes = 16;
    lim_w.max_package_bytes = 24;
    assert!(lim_w.add_file("files/too-big.bin", &[0u8; 17]).is_err());
    lim_w.add_file("files/a.bin", &[0u8; 16]).unwrap();
    assert!(lim_w.add_file("files/b.bin", &[0u8; 9]).is_err());
    drop(lim_w);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn rewrite_imported_note_links_preserves_unexported_external_targets() {
    let mut id_map = std::collections::HashMap::new();
    id_map.insert(10, 50);
    let md = "[exported](smartlib://open?lib=src&node=10) and [outside](smartlib://open?lib=src&node=999)";
    let rewritten = rewrite_imported_note_links(md, Some("src"), Some("dst"), &id_map);
    assert!(
        rewritten.contains("smartlib://open?lib=dst&node=50"),
        "mapped note link must be rewritten: {rewritten}"
    );
    assert!(
        rewritten.contains("smartlib://open?lib=src&node=999"),
        "unexported note link outside id_map must keep original lib=src: {rewritten}"
    );
}

#[test]
fn extract_dir_package_rejects_git_directory_injection() {
    let base = std::env::temp_dir().join(format!(
        "smart-library-smartdir-git-{}",
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();
    for bad_entry in ["data/.git/config", "data/.git./config", "data/sub/GIT~1/config"] {
        let pkg_path = base.join("evil.smartdir");
        let dest = base.join("out");
        let _ = std::fs::remove_dir_all(&dest);
        std::fs::create_dir_all(&dest).unwrap();
        let mut w = PackageWriter::create(&pkg_path).unwrap();
        w.add_file(bad_entry, b"[core]\n\tfsmonitor = calc\n").unwrap();
        w.finish(&serde_json::json!({
            "format": "smart-library-dir",
            "version": 1,
            "title": "Evil",
        }))
        .unwrap();
        let mut pkg = Package::open(&pkg_path).unwrap();
        let err = extract_dir_package(&mut pkg, &dest).unwrap_err();
        assert!(err.contains("不安全的路径"), "expected rejection for {bad_entry}, got {err}");
        assert!(!dest.join(".git").exists());
    }
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn export_folder_dir_excludes_output_and_reports_missing_attachments() {
    let base = std::env::temp_dir().join(format!(
        "sl-export-self-and-missing-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let src = base.join("src");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&src).unwrap();

    let mut lib = crate::folder::FolderLibrary::open(&src, crate::folder::FolderFilter::default()).unwrap();
    lib.writable = true;
    let doc = lib.create("", Some("带图"), crate::folder::EditKind::Markdown).unwrap();
    let pic = lib.store_picture(&doc, b"\x89PNG\r\n\x1a\n123", "image/png").unwrap();
    let st = lib.stamp(&doc).unwrap();
    lib.write_edit(&doc, &format!("# 带图\n\n![x](attach:{pic})\n"), Some(&st)).unwrap();
    // Remove the attachment from disk to simulate a missing image.
    let pic_disk = lib.find_picture(&pic).unwrap();
    std::fs::remove_file(&pic_disk).unwrap();

    // Export twice into the source folder itself (`src/daily.smartdir`).
    let out_inside = src.join("daily.smartdir");
    let rep1 = export_folder_dir(&lib, "每日", &[], true, &out_inside, &mut |_, _, _| {}).unwrap();
    assert_eq!(rep1.missing_attachments.len(), 1);
    assert!(rep1.missing_attachments[0].contains(&pic));
    assert!(rep1.missing_attachments[0].contains(&doc));

    let rep2 = export_folder_dir(&lib, "每日", &[], true, &out_inside, &mut |_, _, _| {}).unwrap();
    assert_eq!(rep2.missing_attachments.len(), 1);
    let pkg = Package::open(&out_inside).unwrap();
    assert!(
        !pkg.names().iter().any(|n| n.ends_with("daily.smartdir")),
        "re-exporting into source dir must not pack previous daily.smartdir: {:?}",
        pkg.names()
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn concurrent_package_writers_preserve_target_and_export_keeps_user_tmp_file() {
    let base = std::env::temp_dir().join(format!(
        "sl-export-exclusive-tmp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let src = base.join("src");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&src).unwrap();

    // 1. Two interleaved PackageWriters targeting the same output file use distinct temp files
    //    and both finish cleanly without deleting the target.
    let dest = base.join("shared.smartlib");
    let mut w1 = PackageWriter::create(&dest).unwrap();
    let mut w2 = PackageWriter::create(&dest).unwrap();
    assert_ne!(w1.tmp_path(), w2.tmp_path());
    w1.add_doc("# first").unwrap();
    w2.add_doc("# second").unwrap();
    w1.finish(&manifest("First", "notes", "", "library", vec![])).unwrap();
    w2.finish(&manifest("Second", "notes", "", "library", vec![])).unwrap();
    assert!(dest.is_file(), "target export file must remain intact after concurrent writes");

    // 2. A user file named `daily.smartdir.tmp` inside the source dir must NOT be excluded.
    std::fs::write(src.join("daily.smartdir.tmp"), b"user file").unwrap();
    let lib = crate::folder::FolderLibrary::open(&src, crate::folder::FolderFilter::default()).unwrap();
    let out_inside = src.join("daily.smartdir");
    export_folder_dir(&lib, "每日", &[], true, &out_inside, &mut |_, _, _| {}).unwrap();
    let pkg = Package::open(&out_inside).unwrap();
    assert!(
        pkg.names().iter().any(|n| n == "data/daily.smartdir.tmp"),
        "user file daily.smartdir.tmp must be preserved in archive: {:?}",
        pkg.names()
    );

    // 3. Dry-run simulate_package_import detects non-empty destination & conflicting file without writing,
    //    and ConflictPolicy resolves conflicts as chosen by the user.
    let non_empty_dest = base.join("dest-non-empty");
    std::fs::create_dir_all(&non_empty_dest).unwrap();
    std::fs::write(non_empty_dest.join("daily.smartdir.tmp"), b"existing").unwrap();
    let mut pkg_sim = Package::open(&out_inside).unwrap();
    assert!(pkg_sim.manifest["hashes"].is_object(), "exported package must include SHA-256 hashes");
    pkg_sim.verify_hashes().unwrap();
    let sim = simulate_package_import(&mut pkg_sim, Some(&non_empty_dest)).unwrap();
    assert!(sim.can_import);
    assert!(sim.dest_non_empty);
    assert!(sim.conflict_files.iter().any(|f| f == "daily.smartdir.tmp"));

    // 3a. KeepBoth preserves existing file and writes a renamed copy.
    extract_dir_package_with_policy(&mut pkg_sim, &non_empty_dest, ConflictPolicy::KeepBoth).unwrap();
    assert_eq!(std::fs::read(non_empty_dest.join("daily.smartdir.tmp")).unwrap(), b"existing");
    assert_eq!(std::fs::read(non_empty_dest.join("daily.smartdir (2).tmp")).unwrap(), b"user file");

    // 3b. KeepExisting skips conflicting file.
    let dest_keep_old = base.join("dest-keep-old");
    std::fs::create_dir_all(&dest_keep_old).unwrap();
    std::fs::write(dest_keep_old.join("daily.smartdir.tmp"), b"keep-old").unwrap();
    extract_dir_package_with_policy(&mut pkg_sim, &dest_keep_old, ConflictPolicy::KeepExisting).unwrap();
    assert_eq!(std::fs::read(dest_keep_old.join("daily.smartdir.tmp")).unwrap(), b"keep-old");
    assert!(!dest_keep_old.join("daily.smartdir (2).tmp").exists());

    // 3c. Overwrite replaces conflicting file with imported content.
    extract_dir_package_with_policy(&mut pkg_sim, &dest_keep_old, ConflictPolicy::Overwrite).unwrap();
    assert_eq!(std::fs::read(dest_keep_old.join("daily.smartdir.tmp")).unwrap(), b"user file");

    // 4. Dry-run on an empty destination passes and does not create files.
    let empty_dest = base.join("dest-empty");
    let sim_ok = simulate_package_import(&mut pkg_sim, Some(&empty_dest)).unwrap();
    assert!(sim_ok.can_import);
    assert!(!empty_dest.exists(), "dry-run must not create destination directory");

    // 5. PackageWriter must refuse to overwrite an existing directory (preserving its files).
    let dir_target = base.join("export.smartlib");
    std::fs::create_dir_all(&dir_target).unwrap();
    std::fs::write(dir_target.join("my.md"), "# Keep\n").unwrap();
    assert!(PackageWriter::create(&dir_target).is_err());
    assert!(dir_target.join("my.md").is_file());

    // 6. simulate_package_import must reject a .smartlib with non-UTF-8 Markdown body.
    let bad_utf8_pkg = base.join("bad-utf8.smartlib");
    {
        let mut w = PackageWriter::create(&bad_utf8_pkg).unwrap();
        w.add_file("docs/000001.md", &[0xff, 0xfe, 0x00]).unwrap();
        w.finish(&manifest(
            "BadUTF8",
            "notes",
            "",
            "library",
            vec![json!({ "title": "坏正文", "file": "docs/000001.md" })],
        ))
        .unwrap();
    }
    let mut p_bad = Package::open(&bad_utf8_pkg).unwrap();
    let sim_bad = simulate_package_import(&mut p_bad, None).unwrap();
    assert!(!sim_bad.can_import, "non-UTF-8 smartlib body must fail dry-run preflight");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn dir_overwrite_rollback_on_midway_failure() {
    let base = std::env::temp_dir().join(format!(
        "smart-library-dir-overwrite-rollback-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let src = base.join("src");
    let dest = base.join("dest");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&dest).unwrap();

    std::fs::write(src.join("a.md"), b"new-a").unwrap();
    std::fs::write(src.join("b.md"), b"new-b").unwrap();
    std::fs::write(src.join("c.md"), b"new-c").unwrap();

    let pkg_path = base.join("batch.smartdir");
    let lib = crate::folder::FolderLibrary::open(&src, crate::folder::FolderFilter::default()).unwrap();
    export_folder_dir(&lib, "Batch", &[], true, &pkg_path, &mut |_, _, _| {}).unwrap();

    std::fs::write(dest.join("a.md"), b"old-a").unwrap();
    std::fs::write(dest.join("b.md"), b"old-b").unwrap();

    // Block writing `dest/b.md` while allowing `a.md` to be overwritten first.
    #[cfg(windows)]
    let _lock = {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1) // FILE_SHARE_READ only: prevents write/overwrite by another handle
            .open(dest.join("b.md"))
            .unwrap()
    };
    #[cfg(not(windows))]
    {
        // On Unix, replace b.md with a directory so writing to it fails.
        std::fs::remove_file(dest.join("b.md")).unwrap();
        std::fs::create_dir_all(dest.join("b.md")).unwrap();
    }

    let mut pkg = Package::open(&pkg_path).unwrap();
    let err = extract_dir_package_with_policy(&mut pkg, &dest, ConflictPolicy::Overwrite)
        .expect_err("locked/unwritable target file must fail Overwrite extraction");
    assert!(!err.is_empty());

    #[cfg(windows)]
    drop(_lock);

    // Transactional rollback must restore `a.md` to its exact original bytes and remove `c.md`.
    assert_eq!(std::fs::read(dest.join("a.md")).unwrap(), b"old-a");
    #[cfg(windows)]
    assert_eq!(std::fs::read(dest.join("b.md")).unwrap(), b"old-b");
    assert!(!dest.join("c.md").exists(), "newly created file must be rolled back on failure");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn dir_keep_both_merges_meta_json_and_remaps_aliases() {
    let base = std::env::temp_dir().join(format!(
        "smart-library-dir-meta-merge-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let src = base.join("src");
    let dest = base.join("dest");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&dest).unwrap();

    // Populate source folder using the real FolderLibrary APIs (writes `.meta.json` `list` format).
    std::fs::write(src.join("a.md"), "# Incoming\n").unwrap();
    let src_lib = crate::folder::FolderLibrary::open(&src, crate::folder::FolderFilter::default())
        .unwrap()
        .with_writable(true);
    src_lib.set_dir_meta_title("a.md", Some("新标题")).unwrap();
    src_lib.set_dir_meta_aliases("a.md", &["新别名".to_string()]).unwrap();
    let mut src_dims = Dims::new();
    src_dims.insert("period".into(), vec!["宋".into()]);
    src_lib.set_dir_meta_dims("a.md", &src_dims).unwrap();

    let pkg_path = base.join("meta.smartdir");
    export_folder_dir(&src_lib, "Meta", &[], true, &pkg_path, &mut |_, _, _| {}).unwrap();

    // Populate destination folder using the real FolderLibrary APIs with distinct metadata.
    std::fs::write(dest.join("a.md"), "# Existing\n").unwrap();
    let dest_lib = crate::folder::FolderLibrary::open(&dest, crate::folder::FolderFilter::default())
        .unwrap()
        .with_writable(true);
    dest_lib.set_dir_meta_title("a.md", Some("旧标题")).unwrap();
    dest_lib.set_dir_meta_aliases("a.md", &["旧别名".to_string()]).unwrap();
    let mut dest_dims = Dims::new();
    dest_dims.insert("period".into(), vec!["唐".into()]);
    dest_lib.set_dir_meta_dims("a.md", &dest_dims).unwrap();

    let mut pkg = Package::open(&pkg_path).unwrap();
    let sim = simulate_package_import(&mut pkg, Some(&dest)).unwrap();
    assert!(sim.conflict_files.iter().any(|f| f == "a.md"));
    assert!(
        !sim.conflict_files.iter().any(|f| f == crate::folder::DIR_META_FILE),
        ".meta.json must not be reported as a conflicting user file"
    );

    extract_dir_package_with_policy(&mut pkg, &dest, ConflictPolicy::KeepBoth).unwrap();

    assert_eq!(std::fs::read_to_string(dest.join("a.md")).unwrap(), "# Existing\n");
    assert_eq!(std::fs::read_to_string(dest.join("a (2).md")).unwrap(), "# Incoming\n");
    assert!(
        !dest.join(".meta (2).json").exists(),
        ".meta.json must be merged, never renamed to .meta (2).json"
    );

    // Re-open with FolderLibrary and verify BOTH documents keep their own aliases & props.
    let reloaded = crate::folder::FolderLibrary::open(&dest, crate::folder::FolderFilter::default()).unwrap();
    assert_eq!(reloaded.dir_meta_own_aliases("a.md"), vec!["旧别名".to_string()]);
    assert_eq!(reloaded.dir_meta_dims("a.md").unwrap().get("period"), Some(&vec!["唐".to_string()]));
    assert_eq!(reloaded.dir_meta_own_aliases("a (2).md"), vec!["新别名".to_string()]);
    assert_eq!(reloaded.dir_meta_dims("a (2).md").unwrap().get("period"), Some(&vec!["宋".to_string()]));

    // Also verify KeepExisting preserves old metadata and Overwrite replaces it.
    let dest_keep = base.join("dest-keep");
    std::fs::create_dir_all(&dest_keep).unwrap();
    std::fs::write(dest_keep.join("a.md"), "# Existing\n").unwrap();
    let keep_lib = crate::folder::FolderLibrary::open(&dest_keep, crate::folder::FolderFilter::default())
        .unwrap()
        .with_writable(true);
    keep_lib.set_dir_meta_aliases("a.md", &["旧别名".to_string()]).unwrap();
    keep_lib.set_dir_meta_dims("a.md", &dest_dims).unwrap();
    let mut pkg2 = Package::open(&pkg_path).unwrap();
    extract_dir_package_with_policy(&mut pkg2, &dest_keep, ConflictPolicy::KeepExisting).unwrap();
    let keep_reloaded = crate::folder::FolderLibrary::open(&dest_keep, crate::folder::FolderFilter::default()).unwrap();
    assert_eq!(keep_reloaded.dir_meta_own_aliases("a.md"), vec!["旧别名".to_string()]);
    assert_eq!(keep_reloaded.dir_meta_dims("a.md").unwrap().get("period"), Some(&vec!["唐".to_string()]));

    let mut pkg3 = Package::open(&pkg_path).unwrap();
    extract_dir_package_with_policy(&mut pkg3, &dest_keep, ConflictPolicy::Overwrite).unwrap();
    let ov_reloaded = crate::folder::FolderLibrary::open(&dest_keep, crate::folder::FolderFilter::default()).unwrap();
    assert_eq!(ov_reloaded.dir_meta_own_aliases("a.md"), vec!["新别名".to_string()]);
    assert_eq!(ov_reloaded.dir_meta_dims("a.md").unwrap().get("period"), Some(&vec!["宋".to_string()]));

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn notes_import_respects_conflict_policies() {
    let base = std::env::temp_dir().join(format!(
        "smart-library-notes-conflict-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();
    let pkg_path = base.join("meeting.smartlib");
    {
        let mut w = PackageWriter::create(&pkg_path).unwrap();
        let f = w.add_doc("# Meeting\n\nnew body").unwrap();
        w.finish(&manifest(
            "Notes",
            "notes",
            "",
            "selection",
            vec![json!({ "title": "Meeting", "file": f })],
        ))
        .unwrap();
    }

    // 1. KeepExisting skips conflicting note.
    let store1 = NotesStore::open(&base.join("s1.db")).unwrap();
    let orig_id = store1.create(None, "Meeting", "old body").unwrap();
    let mut p1 = Package::open(&pkg_path).unwrap();
    assert_eq!(package_top_level_titles(&mut p1, false), vec!["Meeting"]);
    let n1 = import_into_with_meta_policy(
        &store1,
        &mut p1,
        None,
        false,
        None,
        ConflictPolicy::KeepExisting,
        &mut |_, _| Ok(()),
        &mut |_, _| {},
        &mut |_, _| {},
    )
    .unwrap();
    assert_eq!(n1, 0);
    let kids1 = store1.children(None).unwrap();
    assert_eq!(kids1.len(), 1);
    assert_eq!(store1.get(orig_id).unwrap().unwrap().content, "old body");

    // 2. Overwrite replaces conflicting note in place.
    let mut p2 = Package::open(&pkg_path).unwrap();
    let n2 = import_into_with_meta_policy(
        &store1,
        &mut p2,
        None,
        false,
        None,
        ConflictPolicy::Overwrite,
        &mut |_, _| Ok(()),
        &mut |_, _| {},
        &mut |_, _| {},
    )
    .unwrap();
    assert_eq!(n2, 1);
    let kids2 = store1.children(None).unwrap();
    assert_eq!(kids2.len(), 1);
    assert_eq!(store1.get(orig_id).unwrap().unwrap().content, "new body");

    // 3. KeepBoth keeps existing note and creates a renamed copy `Meeting (2)`.
    store1.update(orig_id, None, Some("old body again")).unwrap();
    let mut p3 = Package::open(&pkg_path).unwrap();
    let n3 = import_into_with_meta_policy(
        &store1,
        &mut p3,
        None,
        false,
        None,
        ConflictPolicy::KeepBoth,
        &mut |_, _| Ok(()),
        &mut |_, _| {},
        &mut |_, _| {},
    )
    .unwrap();
    assert_eq!(n3, 1);
    let kids3 = store1.children(None).unwrap();
    assert_eq!(kids3.len(), 2);
    let titles: Vec<&str> = kids3.iter().map(|c| c.title.as_str()).collect();
    assert_eq!(titles, vec!["Meeting", "Meeting (2)"]);
    assert_eq!(store1.get(kids3[0].id).unwrap().unwrap().content, "old body again");
    assert_eq!(store1.get(kids3[1].id).unwrap().unwrap().content, "new body");

    let _ = std::fs::remove_dir_all(&base);
}

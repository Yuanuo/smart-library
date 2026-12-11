use super::*;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("sl-folder-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn tells_text_files_apart_from_binary_ones() {
    assert!(is_text_file("a.md"));
    assert!(is_text_file("a.map.json"));
    assert!(is_text_file("a.txt"));
    assert!(!is_text_file("a.pdf"));
    assert!(!is_text_file("a.jpg"));
    assert!(!is_text_file("a.docx"));
}

#[test]
fn conflicts() {
    let e = ["C:\\Data\\Notes"];
    assert!(conflict(&e, "c:/data/notes").unwrap().contains("已经导入"));
    assert!(conflict(&e, "C:\\Data\\Notes\\sub").unwrap().contains("上级"));
    assert!(conflict(&e, "C:\\Data").unwrap().contains("里面"));
    assert!(conflict(&e, "C:\\Data\\Notes2").is_none());
}

#[test]
fn parses_suffixes() {
    assert_eq!(FolderFilter::parse_exts("TXT, .md；*.html md"), vec!["html", "md", "txt"]);
}

#[test]
fn lists_filters_and_reads() {
    let d = tmp("read");
    std::fs::create_dir_all(d.join("a/b")).unwrap();
    std::fs::create_dir_all(d.join(".git")).unwrap();
    std::fs::write(d.join("a/b/one.txt"), "如是我聞\n一時佛在").unwrap();
    std::fs::write(d.join("a/two.md"), "# 标题\n正文").unwrap();
    std::fs::write(d.join("a/skip.bin"), "x").unwrap();
    std::fs::write(d.join("a/song.mp3"), vec![0u8; 2048]).unwrap();
    let lib = FolderLibrary::open(&d, FolderFilter { exts: vec!["txt".into(), "md".into(), "mp3".into()], max_mb: 1 }).unwrap();
    let top: Vec<_> = lib.children("").unwrap().into_iter().map(|e| e.rel).collect();
    assert_eq!(top, vec!["a"]);
    let a: Vec<_> = lib.children("a").unwrap().into_iter().map(|e| (e.rel, e.is_dir)).collect();
    assert_eq!(a[0], ("a/b".to_string(), true));
    assert!(!a.iter().any(|(r, _)| r.ends_with("skip.bin")));
    let (entries, excluded) = lib.children_with_exclusions("a").unwrap();
    assert_eq!(entries.len(), a.len());
    assert_eq!(excluded.len(), 1);
    assert_eq!(excluded[0].path, "a/skip.bin");
    assert_eq!(excluded[0].reason, "文件类型未列入收录规则");
    let files = lib.files();
    assert_eq!(files.len(), 3);
    let docs: Vec<IndexDoc> = lib.docs(&files).map(|d| d.unwrap()).collect();
    let one = docs.iter().find(|d| d.path == "a/b/one.txt").unwrap();
    assert_eq!(one.title, "one");
    assert_eq!(one.book, "b");
    assert!(one.text.contains("一時佛在"));
    let song = docs.iter().find(|d| d.path == "a/song.mp3").unwrap();
    assert!(song.text.contains("song") && song.text.contains("2.0 KB"));
    // a Markdown file is shown rendered, not as its source
    let two = lib.article("a/two.md", Some(&RenderOptions { highlights: vec![], asset_prefix: String::new() })).unwrap();
    let html = two.html.unwrap_or_default();
    assert!(html.contains("head h1") && !html.contains("# 标题"), "{html}");
    assert!(lib.article("../x", None).is_err());
    let _ = std::fs::remove_dir_all(&d);
}

fn writable(d: &Path) -> FolderLibrary {
    FolderLibrary::open(d, FolderFilter { exts: vec!["md".into()], max_mb: 0 })
        .unwrap()
        .with_writable(true)
}

#[test]
fn derived_node_ids_are_stable_and_normalised() {
    let a = FolderLibrary::derived_node_id("甲/乙.md");
    assert_eq!(a, FolderLibrary::derived_node_id("甲/乙.md"));
    assert_ne!(a, FolderLibrary::derived_node_id("甲/丙.md"));
    assert_eq!(a.len(), 17);
    assert!(a.starts_with('n') && a[1..].bytes().all(|b| b.is_ascii_hexdigit()));
    // NFC and NFD spellings of the same name give the same ID (macOS writes NFD)
    let nfc = FolderLibrary::derived_node_id("caf\u{e9}.md");
    let nfd = FolderLibrary::derived_node_id("cafe\u{301}.md");
    assert_eq!(nfc, nfd);
    // backslashes are the same as slashes
    assert_eq!(FolderLibrary::derived_node_id("a\\b.md"), FolderLibrary::derived_node_id("a/b.md"));
}

#[test]
fn assigns_ids_to_every_node_and_keeps_the_order() {
    let d = tmp("node-ids");
    std::fs::create_dir_all(d.join("a/b")).unwrap();
    std::fs::write(d.join("r.md"), "根").unwrap();
    std::fs::write(d.join("a/x.md"), "一").unwrap();
    std::fs::write(d.join("a/y.md"), "二").unwrap();
    std::fs::write(d.join("a/b/z.md"), "三").unwrap();
    // y was put first by hand; assigning must not push x above it
    std::fs::write(d.join("a/.meta.json"), "{\"list\":[{\"name\":\"y.md\",\"title\":\"二之别名\"}]}").unwrap();
    let lib = writable(&d);
    let before: Vec<String> = lib.children("a").unwrap().into_iter().map(|e| e.name).collect();
    assert_eq!(before, vec!["b", "y.md", "x.md"]);

    let r = lib.assign_node_ids(false).unwrap();
    assert_eq!((r.nodes, r.present, r.assigned, r.random, r.replaced), (6, 0, 6, 0, 0));
    assert_eq!(r.dirs, 3);
    assert!(r.failed.is_empty());
    assert_eq!(r.written, 3);

    let after: Vec<String> = lib.children("a").unwrap().into_iter().map(|e| e.name).collect();
    assert_eq!(after, before, "the tree order must not change");
    // the hand-made title is still there
    let meta: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(d.join("a/.meta.json")).unwrap()).unwrap();
    assert_eq!(meta["list"][0]["title"], "二之别名");
    assert!(meta["list"][0]["id"].as_str().unwrap().starts_with('n'));

    // every node but the root has one, and they are all different
    let mut ids = Vec::new();
    for rel in ["a", "a/b", "r.md", "a/x.md", "a/y.md", "a/b/z.md"] {
        ids.push(lib.stored_node_id(rel).unwrap_or_else(|| panic!("no id for {rel}")));
    }
    assert!(lib.stored_node_id("").is_none(), "the root uses the library id");
    let unique: std::collections::HashSet<_> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len());
    assert_eq!(ids[2], FolderLibrary::derived_node_id("r.md"));

    // a second run finds everything and writes nothing
    let again = lib.assign_node_ids(false).unwrap();
    assert_eq!((again.nodes, again.present, again.assigned, again.written), (6, 6, 0, 0));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_new_file_at_the_old_path_of_a_moved_one_gets_a_random_id() {
    let d = tmp("node-id-move");
    std::fs::create_dir_all(d.join("docs")).unwrap();
    std::fs::write(d.join("docs/one.md"), "一").unwrap();
    let lib = writable(&d);
    lib.assign_node_ids(false).unwrap();
    let old = lib.stored_node_id("docs/one.md").unwrap();
    assert_eq!(old, FolderLibrary::derived_node_id("docs/one.md"));

    assert_eq!(lib.rename("docs/one.md", "two").unwrap(), "docs/two.md");
    assert_eq!(lib.stored_node_id("docs/two.md").as_deref(), Some(old.as_str()));

    std::fs::write(d.join("docs/one.md"), "另一个人又拿来一篇同名的").unwrap();
    let r = lib.assign_node_ids(false).unwrap();
    assert_eq!((r.assigned, r.random), (1, 1));
    let new = lib.stored_node_id("docs/one.md").unwrap();
    assert_ne!(new, old);
    assert_eq!(lib.stored_node_id("docs/two.md").as_deref(), Some(old.as_str()));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn ids_held_by_the_trash_stay_taken() {
    let d = tmp("node-id-trash");
    std::fs::write(d.join("a.md"), "一").unwrap();
    let lib = writable(&d);
    lib.assign_node_ids(false).unwrap();
    let old = lib.stored_node_id("a.md").unwrap();
    lib.delete("a.md").unwrap();
    assert_eq!(lib.stored_node_id("a.md"), None);
    std::fs::write(d.join("a.md"), "另一个").unwrap();
    let r = lib.assign_node_ids(false).unwrap();
    assert_eq!((r.assigned, r.random), (1, 1));
    assert_ne!(lib.stored_node_id("a.md").unwrap(), old);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn duplicate_stored_ids_are_replaced_in_tree_order() {
    let d = tmp("node-id-dup");
    std::fs::write(d.join("a.md"), "一").unwrap();
    std::fs::write(d.join("b.md"), "二").unwrap();
    std::fs::write(
        d.join(".meta.json"),
        "{\"list\":[{\"name\":\"a.md\",\"id\":\"n0000000000000001\"},{\"name\":\"b.md\",\"id\":\"n0000000000000001\"}]}",
    ).unwrap();
    let lib = writable(&d);
    let r = lib.assign_node_ids(false).unwrap();
    assert_eq!((r.present, r.assigned, r.replaced), (1, 1, 1));
    assert_eq!(lib.stored_node_id("a.md").as_deref(), Some("n0000000000000001"));
    assert_eq!(lib.stored_node_id("b.md").unwrap(), FolderLibrary::derived_node_id("b.md"));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn only_the_folders_named_get_ids_in_a_targeted_pass() {
    let d = tmp("node-id-target");
    std::fs::create_dir_all(d.join("甲")).unwrap();
    std::fs::create_dir_all(d.join("乙")).unwrap();
    std::fs::write(d.join("甲/a.md"), "一").unwrap();
    std::fs::write(d.join("乙/b.md"), "二").unwrap();
    let lib = writable(&d);

    let r = lib.assign_node_ids_in(&["甲".into(), "甲/".into()], false).unwrap();
    assert_eq!((r.dirs, r.assigned, r.written), (1, 2, 1));
    assert_eq!(lib.stored_node_id("甲/a.md").unwrap(), FolderLibrary::derived_node_id("甲/a.md"));
    assert!(lib.stored_node_id("甲").is_some());
    // the other folder was not looked at
    assert!(lib.stored_node_id("乙/b.md").is_none());
    assert!(lib.stored_node_id("乙").is_none());
    assert!(!d.join("乙/.meta.json").exists());

    let r = lib.assign_node_ids_in(&["乙".into()], false).unwrap();
    assert_eq!((r.assigned, r.written), (2, 1));
    assert!(lib.stored_node_id("乙/b.md").is_some());
    // nothing left in either
    assert_eq!(lib.assign_node_ids_in(&["甲".into(), "乙".into()], false).unwrap().assigned, 0);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_dry_run_and_a_read_only_library_write_nothing() {
    let d = tmp("node-id-dry");
    std::fs::write(d.join("a.md"), "一").unwrap();
    let lib = writable(&d);
    let r = lib.assign_node_ids(true).unwrap();
    assert_eq!((r.assigned, r.written), (1, 0));
    assert!(!d.join(".meta.json").exists());
    let read_only = FolderLibrary::open(&d, FolderFilter { exts: vec!["md".into()], max_mb: 0 }).unwrap();
    assert!(read_only.assign_node_ids(false).is_err());
    assert_eq!(read_only.assign_node_ids(true).unwrap().assigned, 1);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn file_names_are_strict() {
    for ok in ["笔记 1", "a.b", "读书笔记（二）", "x-y_z"] {
        assert!(check_name(ok).is_ok(), "{}", ok);
    }
    for bad in ["", "  ", "a/b", "a\\b", "a:b", "a*b", "a?b", "a\"b", "a<b", "a>b", "a|b", " a", "a ", ".a", "a.", "con", "NUL.txt", "Com1", "lpt9", "tab\there"] {
        assert!(check_name(bad).is_err(), "{:?}", bad);
    }
    assert!(check_name("com0").is_ok() && check_name("comma").is_ok());
    assert!(check_name(&"长".repeat(101)).is_err());
    assert!(check_name(&"长".repeat(100)).is_ok());
    assert!(check_name("a|b").unwrap_err().contains("本地文件名限制"));
}

#[test]
fn kinds_follow_the_suffix() {
    assert_eq!(EditKind::of("a.md"), Some(EditKind::Markdown));
    assert_eq!(EditKind::of("A.MAP.JSON"), Some(EditKind::MindMap));
    assert_eq!(EditKind::of("a.wbd.json"), Some(EditKind::Whiteboard));
    assert_eq!(EditKind::of("a.json"), None);
    assert_eq!(EditKind::of(".md"), None);
    assert_eq!(title_of("图.map.json"), "图");
    assert_eq!(title_of("x.y.txt"), "x.y");
}

#[test]
fn read_only_by_default() {
    let d = tmp("ro");
    std::fs::write(d.join("a.md"), "x").unwrap();
    let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap();
    assert!(lib.write_edit("a.md", "y", None).is_err());
    assert!(lib.create("", None, EditKind::Markdown).is_err());
    assert!(lib.rename("a.md", "b").is_err());
    assert!(lib.delete("a.md").is_err());
    assert!(lib.create_dir("", "新").is_err());
    assert_eq!(std::fs::read_to_string(d.join("a.md")).unwrap(), "x");
    // going back to read-only keeps the notes in the tree (a map shows its texts)
    let rw = FolderLibrary::open(&d, FolderFilter { exts: vec!["txt".into()], max_mb: 50 }).unwrap().with_writable(true);
    rw.create("", Some("图"), EditKind::MindMap).unwrap();
    rw.create("", Some("记"), EditKind::Markdown).unwrap();
    let ro = FolderLibrary::open(&d, FolderFilter { exts: vec!["txt".into()], max_mb: 50 }).unwrap();
    let names: Vec<_> = ro.children("").unwrap().into_iter().map(|e| e.rel).collect();
    assert_eq!(names, vec!["a.md", "图.map.json", "记.md"]);
    assert!(ro.article("图.map.json", None).unwrap().text.text.contains("图"));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn edits_creates_renames_and_deletes() {
    let d = tmp("rw");
    std::fs::create_dir_all(d.join("sub")).unwrap();
    // only the md / map / board files are listed besides the filter's suffixes
    let lib = FolderLibrary::open(&d, FolderFilter { exts: vec!["txt".into()], max_mb: 50 }).unwrap().with_writable(true);

    let a = lib.create("sub", None, EditKind::Markdown).unwrap();
    assert_eq!(a, "sub/笔记 1.md");
    assert_eq!(lib.create("sub", None, EditKind::Markdown).unwrap(), "sub/笔记 2.md");
    let m = lib.create("", None, EditKind::MindMap).unwrap();
    let w = lib.create("", Some("白板甲"), EditKind::Whiteboard).unwrap();
    assert_eq!((m.as_str(), w.as_str()), ("脑图 1.map.json", "白板甲.wbd.json"));
    assert!(lib.create("", Some("白板甲"), EditKind::Whiteboard).is_err());
    assert!(lib.create("nope", None, EditKind::Markdown).is_err());
    let top: Vec<_> = lib.children("").unwrap().into_iter().map(|e| e.rel).collect();
    assert_eq!(top, vec!["sub", "白板甲.wbd.json", "脑图 1.map.json"]);
    // folders to organize the files
    assert_eq!(lib.create_dir("", "资料").unwrap(), "资料");
    assert_eq!(lib.create_dir("资料", "二级").unwrap(), "资料/二级");
    assert!(lib.create_dir("", "资料").is_err());
    assert!(lib.create_dir("", " ").is_err());
    // several levels at once, the existing ones are reused
    assert_eq!(lib.create_dir("资料", "三/四\\五").unwrap(), "资料/三/四/五");
    assert_eq!(lib.create_dir("", "资料/三/六").unwrap(), "资料/三/六");
    assert!(lib.create_dir("", "资料/三").is_err()); // nothing new
    assert!(lib.create_dir("", "资料//七").is_err());
    assert!(lib.create_dir("", "资料//b").is_err());
    assert!(lib.create_dir("无", "x").is_err());
    assert_eq!(lib.create("资料/二级", None, EditKind::Markdown).unwrap(), "资料/二级/笔记 1.md");
    let t: Vec<_> = lib.children("").unwrap().into_iter().map(|e| e.rel).collect();
    assert_eq!(t[0], "sub");
    assert_eq!(t[1], "资料");
    // the map starts with its root, and its text is found by the index
    let (text, _) = lib.read_edit(&m).unwrap();
    assert!(text.contains("\"nodeData\""));
    assert!(lib.article(&m, None).unwrap().text.text.contains("脑图 1"));

    // save; a change made outside is noticed
    let (_, stamp) = lib.read_edit(&a).unwrap();
    let stamp = lib.write_edit(&a, "# 题\n正文", Some(&stamp)).unwrap();
    assert_eq!(std::fs::read_to_string(d.join("sub/笔记 1.md")).unwrap(), "# 题\n正文");
    assert!(!d.join("sub/.笔记 1.md.sl-tmp").exists());
    std::fs::write(d.join("sub/笔记 1.md"), "别处改的 内容更长").unwrap();
    let e = lib.write_edit(&a, "我的", Some(&stamp)).unwrap_err();
    assert!(e.contains("被修改"));
    assert_eq!(std::fs::read_to_string(d.join("sub/笔记 1.md")).unwrap(), "别处改的 内容更长");
    assert!(lib.write_edit(&a, "强制", None).is_ok());

    // other kinds of file and paths outside the root are refused
    std::fs::write(d.join("x.txt"), "t").unwrap();
    assert!(lib.write_edit("x.txt", "y", None).is_err());
    assert!(lib.write_edit("../x.md", "y", None).is_err());
    assert!(lib.delete("../x.md").is_err());

    // rename keeps the suffix and refuses a taken name
    assert_eq!(lib.rename(&a, "读书笔记").unwrap(), "sub/读书笔记.md");
    assert!(lib.rename("sub/读书笔记.md", "笔记 2").is_err());
    assert!(lib.rename("sub/读书笔记.md", "   ").is_err());
    assert_eq!(lib.rename("sub/读书笔记.md", "读书笔记").unwrap(), "sub/读书笔记.md");
    assert!(lib.rename("sub/读书笔记.md", "读书笔记".to_uppercase().as_str()).is_ok());

    // delete moves to the trash inside .smart-library, which the tree does not show
    lib.delete(&m).unwrap();
    assert!(!d.join(&m).exists());
    let trashed: Vec<_> = std::fs::read_dir(d.join(SIDECAR_DIR).join("trash")).unwrap().flatten().collect();
    assert_eq!(trashed.len(), 1);
    assert!(lib.children("").unwrap().iter().all(|e| !e.rel.starts_with('.')));
    assert!(lib.files().iter().all(|f| !f.rel.contains(SIDECAR_DIR)));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn renames_and_moves_folders_and_files() {
    let d = tmp("mv");
    let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap().with_writable(true);
    lib.create_dir("", "甲").unwrap();
    lib.create_dir("", "乙").unwrap();
    lib.create_dir("甲", "内").unwrap();
    lib.create("甲/内", Some("文"), EditKind::Markdown).unwrap();
    // rename a folder: what is inside follows
    assert_eq!(lib.rename("甲", "丙").unwrap(), "丙");
    assert!(lib.rename("丙", "乙").is_err());
    assert!(lib.rename("丙", "   ").is_err());
    assert!(d.join("丙/内/文.md").is_file());
    assert_eq!(lib.rename("丙", "丙").unwrap(), "丙");
    // move a file and a folder
    assert_eq!(lib.move_to("丙/内/文.md", "乙").unwrap(), "乙/文.md");
    assert_eq!(lib.move_to("丙/内", "乙").unwrap(), "乙/内");
    assert!(lib.move_to("乙", "乙/内").is_err()); // into itself
    assert!(lib.move_to("乙", "乙").is_err());
    assert!(lib.move_to("乙/文.md", "不存在").is_err());
    assert!(lib.move_to("乙/文.md", ".smart-library").is_err());
    assert_eq!(lib.move_to("乙/文.md", "乙").unwrap(), "乙/文.md"); // already there
    lib.create("丙", Some("文"), EditKind::Markdown).unwrap();
    assert!(lib.move_to("丙/文.md", "乙").is_err()); // name taken
    std::fs::write(d.join("x.txt"), "t").unwrap();
    assert!(lib.move_to("x.txt", "乙").is_err()); // not a file of the program
    assert_eq!(lib.dirs(), vec!["丙", "乙", "乙/内"]);
    let _ = std::fs::remove_dir_all(&d);
}

const PIC: &str = "5c990784e96425a5f842aef07429950c.png";

#[test]
fn pictures_are_relative_links_into_the_store() {
    let editor = format!("前 ![](attach:{}) 后 ![x](http://a/b.png)", PIC);
    let file = attach_to_links(&editor, "笔记 1.md");
    assert_eq!(file, format!("前 ![](.smart-library/attachments/5c/99/{}) 后 ![x](http://a/b.png)", PIC));
    assert_eq!(to_editor(&file), editor);
    let deep = attach_to_links(&editor, "a/b/笔记.md");
    assert!(deep.contains(&format!("](../../.smart-library/attachments/5c/99/{})", PIC)));
    assert_eq!(to_editor(&deep), editor);
    // a title after the address stays
    assert_eq!(to_editor(&format!("![1.00](.smart-library/attachments/5c/99/{} \"aa\")", PIC)), format!("![1.00](attach:{} \"aa\")", PIC));
    // what earlier versions wrote is read too
    assert_eq!(to_editor(&format!("![](../.smart-library/attachments/{})", PIC)), format!("![](attach:{})", PIC));
    assert_eq!(to_editor(&format!("![](笔记%201.md.assets/{})", PIC)), format!("![](attach:{})", PIC));
    // not ours: left alone
    let other = "![](pics/x.assets/zz.png) [a](b.assets/c) ![](.smart-library/attachments/5c/99/not-a-name.png)";
    assert_eq!(to_editor(other), other);
}

#[test]
fn pictures_are_kept_once_and_cleaned_up_with_care() {
    let d = tmp("pic");
    let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap().with_writable(true);
    let a = lib.create("", Some("甲 乙"), EditKind::Markdown).unwrap();
    let b = lib.create("", Some("丙"), EditKind::Markdown).unwrap();
    let png = [137u8, 80, 78, 71, 1, 2, 3];
    let n = lib.store_picture(&a, &png, "image/png").unwrap();
    // the same picture in another note is a file of its own (the fingerprint is the same, the end differs)
    let n_b = lib.store_picture(&b, &png, "image/png").unwrap();
    assert!(n_b != n && n_b[..32] == n[..32] && n.len() == 44);
    // ... but one file on disk: a change through one name shows through the other (a hard link)
    std::fs::write(lib.find_picture(&n).unwrap(), b"shared").unwrap();
    assert_eq!(std::fs::read(lib.find_picture(&n_b).unwrap()).unwrap(), b"shared");
    std::fs::write(lib.find_picture(&n).unwrap(), png).unwrap();
    let file = d.join(format!(".smart-library/attachments/{}/{}/{}", &n[..2], &n[2..4], n));
    assert!(file.is_file());
    assert_eq!(lib.find_picture(&n).unwrap(), file);
    assert!(lib.find_picture("../x.png").is_none());
    assert_eq!(lib.children("").unwrap().len(), 2); // no folders of pictures in the tree

    // saving writes the relative link; leaving the picture out sends it to the trash, and an undo brings it back
    let with_picture = format!("![](attach:{})", n);
    let stamp = lib.save_edit(&a, &with_picture, None).unwrap();
    let text = lib.read_edit(&a).unwrap().0;
    assert_eq!(text, format!("![](.smart-library/attachments/{}/{}/{})", &n[..2], &n[2..4], n));
    std::fs::write(d.join(&a), format!("{text}\n外部修改")).unwrap();
    assert!(lib.save_edit(&a, "无图", Some(&stamp)).is_err());
    assert!(file.is_file(), "a rejected save cannot remove the on-disk note's attachment");
    lib.save_edit(&a, "无图", None).unwrap();
    assert!(!file.exists());
    assert!(lib.find_picture(&n).unwrap().to_string_lossy().contains("trash")); // still shown from the trash
    lib.save_edit(&a, &with_picture, None).unwrap(); // the undo: put back
    assert_eq!(lib.read_edit(&a).unwrap().0, text);
    assert!(file.is_file());

    // moving the note changes its depth: the links are written again
    lib.create_dir("", "目录").unwrap();
    let a2 = lib.move_to(&a, "目录").unwrap();
    let (t, _) = lib.read_edit(&a2).unwrap();
    assert!(t.contains(&format!("](../.smart-library/attachments/{}/{}/{})", &n[..2], &n[2..4], n)), "{t}");
    // so does moving a folder with notes in it
    lib.create_dir("", "外").unwrap();
    let moved = lib.move_to("目录", "外").unwrap();
    let (t, _) = lib.read_edit(&format!("{}/{}", moved, "甲 乙.md")).unwrap();
    assert!(t.contains(&format!("](../../.smart-library/attachments/{}/{}/{})", &n[..2], &n[2..4], n)), "{t}");
    // a rename keeps them
    let a3 = lib.rename(&format!("{}/甲 乙.md", moved), "新").unwrap();
    assert!(lib.read_edit(&a3).unwrap().0.contains("../../.smart-library/attachments/"));

    // deleting a note takes the pictures of it; those of another note stay
    let file_b = lib.find_picture(&n_b).unwrap();
    lib.delete(&b).unwrap();
    assert!(file.is_file());
    let _ = file_b;
    lib.delete(&a3).unwrap();
    assert!(!file.exists());
    // deleting a folder takes the pictures only it used
    let c = lib.create("外", Some("文"), EditKind::Markdown).unwrap();
    let n2 = lib.store_picture(&c, &[9, 9, 9], "image/png").unwrap();
    lib.save_edit(&c, &format!("![](attach:{})", n2), None).unwrap();
    lib.delete_dir("外").unwrap();
    assert!(!lib.picture_path(&n2).unwrap().exists()); // it is in the trash now
    assert!(lib.delete_dir("").is_err());
    assert!(lib.delete_dir(".smart-library").is_err());

    // a picture that was taken to the trash is still found (and saved into the store again with the note)
    let g = lib.create("", Some("回"), EditKind::Markdown).unwrap();
    let n3 = lib.store_picture(&g, &[7, 7, 7], "image/png").unwrap();
    lib.save_edit(&g, &format!("![](attach:{})", n3), None).unwrap();
    lib.delete(&g).unwrap();
    assert!(!lib.picture_path(&n3).unwrap().exists());
    let from_trash = lib.find_picture(&n3).unwrap();
    assert!(from_trash.to_string_lossy().contains("trash"));
    let g2 = lib.create("", Some("回2"), EditKind::Markdown).unwrap();
    lib.save_edit(&g2, &format!("![](attach:{})", n3), None).unwrap();
    assert!(lib.picture_path(&n3).unwrap().is_file());

    // earlier layouts: a picture beside its note, or flat in the attachments folder, is moved into the store on save
    let e = lib.create("", Some("旧"), EditKind::Markdown).unwrap();
    std::fs::create_dir_all(d.join("旧.md.assets")).unwrap();
    std::fs::write(d.join(format!("旧.md.assets/{}", PIC)), [1, 2]).unwrap();
    assert!(lib.find_picture(PIC).is_some());
    lib.save_edit(&e, &format!("![](attach:{})", PIC), None).unwrap();
    let t = lib.read_edit(&e).unwrap().0;
    assert!(t.contains("attachments/5c/99/"));
    assert!(d.join(format!(".smart-library/attachments/5c/99/{}", PIC)).is_file());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn trash_remembers_the_place_and_restores_with_pictures() {
    let d = tmp("restore");
    let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap().with_writable(true);
    lib.create_dir("", "资料/子").unwrap();
    let a = lib.create("资料/子", Some("笔记"), EditKind::Markdown).unwrap();
    let pic = lib.store_picture(&a, &[7, 8, 9], "image/png").unwrap();
    lib.save_edit(&a, &format!("# 题\n\n![](attach:{})", pic), None).unwrap();
    let saved = lib.read_edit(&a).unwrap().0;

    // a deleted note remembers its folder, and its picture goes along
    lib.delete(&a).unwrap();
    assert!(!d.join(&a).exists());
    assert!(!lib.picture_path(&pic).unwrap().exists());
    let list = lib.trash().unwrap();
    assert_eq!(list.len(), 1, "pictures are not listed on their own");
    assert_eq!((list[0].rel.as_str(), list[0].kind.as_str()), ("资料/子/笔记.md", "file"));
    assert!(list[0].time > 0);

    let r = lib.restore(&list[0].entry).unwrap();
    assert_eq!((r.rel.as_str(), r.pictures), ("资料/子/笔记.md", 1));
    assert_eq!(std::fs::read_to_string(d.join(&a)).unwrap(), saved);
    assert!(lib.picture_path(&pic).unwrap().is_file());
    assert!(lib.trash().unwrap().is_empty());

    // a folder comes back with everything in it, and brings its note's picture;
    // a folder that is there again is reused (no `资料 2`), only a file name
    // that already exists gets a number
    let mind = lib.create("资料/子", Some("脑图"), EditKind::MindMap).unwrap();
    lib.delete_dir("资料").unwrap();
    std::fs::create_dir_all(d.join("资料/子")).unwrap();
    std::fs::write(d.join("资料/子/笔记.md"), "后来写的").unwrap();
    let list = lib.trash().unwrap();
    assert_eq!((list.len(), list[0].kind.as_str()), (1, "dir"));
    let r = lib.restore(&list[0].entry).unwrap();
    assert_eq!((r.rel.as_str(), r.pictures), ("资料", 1));
    assert_eq!(std::fs::read_to_string(d.join("资料/子/笔记.md")).unwrap(), "后来写的");
    assert_eq!(std::fs::read_to_string(d.join("资料/子/笔记 2.md")).unwrap(), saved);
    assert!(d.join(&mind).is_file());
    assert!(lib.picture_path(&pic).unwrap().is_file());

    // the same name made again: the restored one gets a free name
    let c = lib.create("", Some("冲突"), EditKind::Markdown).unwrap();
    lib.write_edit(&c, "第一次", None).unwrap();
    lib.delete(&c).unwrap();
    assert_eq!(lib.create("", Some("冲突"), EditKind::Markdown).unwrap(), c);
    let item = lib.trash().unwrap().into_iter().find(|t| t.rel == c).unwrap();
    let r = lib.restore(&item.entry).unwrap();
    assert_ne!(r.rel, c);
    assert_eq!(std::fs::read_to_string(d.join(&c)).unwrap(), "");
    assert_eq!(std::fs::read_to_string(d.join(&r.rel)).unwrap(), "第一次");

    // an entry of an earlier version (no index) comes back at the top
    let trash = d.join(SIDECAR_DIR).join("trash");
    std::fs::write(trash.join("1700000000-旧.md"), "旧的").unwrap();
    let item = lib.trash().unwrap().into_iter().find(|t| t.rel == "旧.md").unwrap();
    assert_eq!(item.time, 1700000000);
    let r = lib.restore(&item.entry).unwrap();
    assert_eq!(r.rel, "旧.md");
    assert_eq!(std::fs::read_to_string(d.join("旧.md")).unwrap(), "旧的");

    // a read-only link cannot restore (and empty the trash index with a clean)
    let ro = FolderLibrary::open(&d, FolderFilter::default()).unwrap();
    assert!(ro.restore("x").is_err());
    lib.delete(&c).unwrap();
    lib.empty_trash().unwrap();
    assert!(!d.join(SIDECAR_DIR).join("trash").exists());
    assert!(!d.join(SIDECAR_DIR).join(TRASH_FILE).exists());
    assert!(lib.trash().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn trash_and_picture_cleanup_are_independent() {
    let d = tmp("clean");
    let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap().with_writable(true);
    let a = lib.create("", Some("文"), EditKind::Markdown).unwrap();
    let used = lib.store_picture(&a, &[1, 1, 1], "image/png").unwrap();
    lib.save_edit(&a, &format!("![](attach:{})", used), None).unwrap();
    let unused = lib.store_picture(&a, &[2, 2, 2], "image/png").unwrap();
    let b = lib.create("", Some("废"), EditKind::Markdown).unwrap();
    lib.delete(&b).unwrap();
    // a picture saved a moment ago is spared
    assert_eq!(lib.clean_pictures().unwrap(), (0, 0));
    assert_eq!(lib.trash().unwrap().len(), 1);
    // an old one that nothing refers to goes; the one in use stays
    let path = lib.find_picture(&unused).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    std::fs::File::options().write(true).open(&path).unwrap().set_modified(old).unwrap();
    assert_eq!(lib.empty_trash().unwrap().0, 1);
    assert!(!d.join(".smart-library/trash").exists());
    assert!(lib.find_picture(&unused).is_some());
    assert_eq!(lib.clean_pictures().unwrap(), (1, 3));
    assert!(lib.find_picture(&unused).is_none() && lib.find_picture(&used).is_some());
    // read-only: refused
    let ro = FolderLibrary::open(&d, FolderFilter::default()).unwrap();
    assert!(ro.clean_pictures().is_err());
    assert!(ro.empty_trash().is_err());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn size_limit() {
    let d = tmp("size");
    std::fs::write(d.join("big.txt"), vec![b'a'; 2 * 1024 * 1024]).unwrap();
    let lib = FolderLibrary::open(&d, FolderFilter { exts: vec!["txt".into()], max_mb: 1 }).unwrap();
    assert!(lib.files().is_empty());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn dir_meta_json_inheritance_and_fallback() {
    let d = tmp("dirmeta");
    std::fs::create_dir_all(d.join("译作/教言合集")).unwrap();
    std::fs::write(d.join("译作/.meta.json"), r#"{"*": {"canon": "智悲文集", "period": "现代"}}"#).unwrap();
    std::fs::write(
        d.join("译作/教言合集/.meta.json"),
        r#"{
          "*": {"person": ["索达吉堪布"]},
          "list": [
            {"name": "01 第一篇.md", "person": ["华智仁波切", "索达吉堪布"], "date": "1999-02-20"},
            {"name": "02 第二篇.md"}
          ]
        }"#,
    )
    .unwrap();
    std::fs::write(d.join("译作/教言合集/01 第一篇.md"), "# 第一篇\n\n正文").unwrap();
    std::fs::write(d.join("译作/教言合集/02 第二篇.md"), "# 第二篇\n\n正文").unwrap();

    let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap();
    let files = lib.files();
    // `.meta.json` must not appear as a document in the tree
    assert_eq!(files.len(), 2);
    let fp1 = lib.fingerprint(&files);
    let docs: Vec<IndexDoc> = lib.docs(&files).map(|r| r.unwrap()).collect();

    let d1 = docs.iter().find(|x| x.path.ends_with("01 第一篇.md")).unwrap();
    assert!(d1.facets.contains(&vec!["canon".into(), "智悲文集".into()]));
    assert!(d1.facets.contains(&vec!["period".into(), "现代".into()]));
    assert!(d1.facets.contains(&vec!["person".into(), "华智仁波切".into()]));
    assert!(d1.facets.contains(&vec!["person".into(), "索达吉堪布".into()]));

    let d2 = docs.iter().find(|x| x.path.ends_with("02 第二篇.md")).unwrap();
    assert!(d2.facets.contains(&vec!["person".into(), "索达吉堪布".into()]));
    assert!(!d2.facets.contains(&vec!["person".into(), "华智仁波切".into()]));

    // Editing `.meta.json` changes the fingerprint
    std::fs::write(
        d.join("译作/.meta.json"),
        r#"{"*": {"canon": "智悲文集", "period": "现代", "bulei": "译作/教言"}}"#,
    )
    .unwrap();
    let fp2 = lib.fingerprint(&files);
    assert_ne!(fp1, fp2);

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn moving_a_note_copies_old_pictures_into_the_sharded_store() {
    let d = tmp("relink-pictures");
    let name = "5c9907840123456789abcdef01234567.png";
    std::fs::create_dir_all(d.join("旧.md.assets")).unwrap();
    std::fs::write(d.join(format!("旧.md.assets/{}", name)), [1, 2, 3]).unwrap();
    std::fs::write(d.join("旧.md"), format!("![](旧.md.assets/{})", name)).unwrap();
    let lib = FolderLibrary::open(&d, FolderFilter::default())
        .unwrap()
        .with_writable(true);

    lib.create_dir("", "目录").unwrap();
    let rel = lib.move_to("旧.md", "目录").unwrap();
    let (text, _) = lib.read_edit(&rel).unwrap();
    let sharded = format!(".smart-library/attachments/{}/{}/{}", &name[..2], &name[2..4], name);
    assert!(text.contains(&sharded), "{text}");
    assert!(d.join(&sharded).is_file(), "the picture is copied into the sharded store");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn clearing_a_folder_entry_removes_an_empty_meta_file() {
    let d = tmp("empty-meta");
    std::fs::create_dir_all(d.join("专题")).unwrap();
    std::fs::write(d.join("专题/a.md"), "正文").unwrap();
    let lib = FolderLibrary::open(&d, FolderFilter::default())
        .unwrap()
        .with_writable(true);

    let dims: crate::props::Dims =
        [("person".to_string(), vec!["甲".to_string()])].into_iter().collect();
    lib.set_dir_meta_dims("专题", &dims).unwrap();
    assert!(d.join("专题/.meta.json").is_file());
    lib.set_dir_meta_dims("专题", &crate::props::Dims::new()).unwrap();
    assert!(
        !d.join("专题/.meta.json").exists(),
        "an empty .meta.json must be removed, not left as {{}}"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn dir_meta_order_and_natural_sort() {
    let d = tmp("order");
    std::fs::write(d.join("第10课.md"), "10").unwrap();
    std::fs::write(d.join("第2课.md"), "2").unwrap();
    std::fs::write(d.join("第1课.md"), "1").unwrap();
    std::fs::write(d.join("序.md"), "0").unwrap();

    let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap().with_writable(true);
    // Without `_order`: natural order puts 第1课 < 第2课 < 第10课
    let names: Vec<String> = lib.children("").unwrap().into_iter().map(|e| e.name).collect();
    assert_eq!(names, vec!["序.md", "第1课.md", "第2课.md", "第10课.md"]);

    // With `_order` specifying partial order: listed items come first in exact order, rest in natural order
    lib.set_dir_order("", &["第2课.md".into(), "序.md".into()]).unwrap();
    let names2: Vec<String> = lib.children("").unwrap().into_iter().map(|e| e.name).collect();
    assert_eq!(names2, vec!["第2课.md", "序.md", "第1课.md", "第10课.md"]);

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn dir_meta_set_dims_updates_existing_meta_json() {
    let d = tmp("set-dims");
    std::fs::create_dir_all(d.join("专题")).unwrap();
    std::fs::write(d.join("专题/a.md"), "正文 A").unwrap();
    std::fs::write(d.join("专题/b.md"), "正文 B").unwrap();
    std::fs::write(
        d.join("专题/.meta.json"),
        r#"{
  "*": { "canon": "公共文集", "period": "现代" },
  "list": [
{ "name": "b.md", "person": "旧作者", "custom": "keep-me" },
{ "name": "a.md" }
  ]
}
"#,
    )
    .unwrap();

    let lib = FolderLibrary::open(&d, FolderFilter::default())
        .unwrap()
        .with_writable(true);

    // Own vs inherited separation for file and directory
    let own_b = lib.dir_meta_own_dims("专题/b.md");
    assert_eq!(own_b.get("person"), Some(&vec!["旧作者".to_string()]));
    assert!(!own_b.contains_key("canon"));
    let inh_b = lib.dir_meta_inherited_dims("专题/b.md").unwrap();
    assert_eq!(inh_b.get("canon"), Some(&vec!["公共文集".to_string()]));
    assert!(!inh_b.contains_key("person"));

    // Update b.md's dims: preserves "*", list order, and custom fields
    let mut next_b = crate::props::Dims::new();
    next_b.insert("person".into(), vec!["新作者1".into(), "新作者2".into()]);
    next_b.insert("kind".into(), vec!["论/经释".into()]);
    lib.set_dir_meta_dims("专题/b.md", &next_b).unwrap();

    let raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(d.join("专题/.meta.json")).unwrap())
            .unwrap();
    assert_eq!(raw["*"]["canon"], "公共文集");
    assert_eq!(raw["list"][0]["name"], "b.md");
    assert_eq!(raw["list"][0]["custom"], "keep-me");
    assert_eq!(raw["list"][0]["person"], serde_json::json!(["新作者1", "新作者2"]));
    assert_eq!(raw["list"][0]["kind"], "论/经释");
    assert_eq!(raw["list"][1]["name"], "a.md");

    // Update directory's "." dims (also migrates legacy "*" -> ".")
    let mut next_dir = crate::props::Dims::new();
    next_dir.insert("canon".into(), vec!["新文集".into()]);
    lib.set_dir_meta_dims("专题", &next_dir).unwrap();
    let raw2: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(d.join("专题/.meta.json")).unwrap())
            .unwrap();
    assert_eq!(raw2["."]["canon"], "新文集");
    assert!(raw2["."].get("period").is_none());
    assert!(raw2.get("*").is_none());

    // Clear b.md's dims: removes dim keys while keeping list entry & custom field
    lib.set_dir_meta_dims("专题/b.md", &crate::props::Dims::new()).unwrap();
    let raw3: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(d.join("专题/.meta.json")).unwrap())
            .unwrap();
    assert_eq!(raw3["list"][0]["name"], "b.md");
    assert_eq!(raw3["list"][0]["custom"], "keep-me");
    assert!(raw3["list"][0].get("person").is_none());

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn dir_meta_aliases_and_tags_round_trip() {
    let d = tmp("aliases-tags");
    std::fs::create_dir_all(d.join("专题")).unwrap();
    std::fs::create_dir_all(d.join("无标签")).unwrap();
    std::fs::write(d.join("专题/a.md"), "正文 A").unwrap();
    std::fs::write(d.join("专题/b.md"), "正文 B").unwrap();
    std::fs::write(d.join("无标签/c.md"), "正文 C").unwrap();
    std::fs::write(
        d.join("专题/.meta.json"),
        r#"{
  ".": { "canon": "文集", "aliases": "专题简称", "tags": ["公共", "专题"] },
  "list": [
{ "name": "a.md", "aliases": ["甲别名"], "tags": "单标签" },
{ "name": "b.md", "person": "作者" }
  ]
}
"#,
    )
    .unwrap();
    std::fs::write(d.join("无标签/.meta.json"), r#"{"." : {"period": "现代"}}"#).unwrap();

    let lib = FolderLibrary::open(&d, FolderFilter::default())
        .unwrap()
        .with_writable(true);

    // Aliases are per-node (not inherited)
    assert_eq!(lib.dir_meta_own_aliases("专题"), vec!["专题简称"]);
    assert_eq!(lib.dir_meta_own_aliases("专题/a.md"), vec!["甲别名"]);
    assert!(lib.dir_meta_own_aliases("专题/b.md").is_empty());

    // Tags are inherited dims; a.md overrides, b.md inherits from 专题
    assert_eq!(
        lib.dir_meta_own_dims("专题").get("tags"),
        Some(&vec!["公共".to_string(), "专题".to_string()])
    );
    assert_eq!(
        lib.dir_meta_own_dims("专题/a.md").get("tags"),
        Some(&vec!["单标签".to_string()])
    );
    assert!(!lib.dir_meta_own_dims("专题/b.md").contains_key("tags"));
    assert_eq!(
        lib.dir_meta_inherited_dims("专题/b.md").unwrap().get("tags"),
        Some(&vec!["公共".to_string(), "专题".to_string()])
    );

    // Facets include `/tags/...` with inheritance, and never fall back to "其他"
    let files = lib.files();
    let docs: std::collections::HashMap<String, Vec<Vec<String>>> = lib
        .docs(&files)
        .filter_map(|r| r.ok())
        .map(|doc| (doc.path, doc.facets))
        .collect();
    assert!(docs["专题/a.md"].contains(&vec!["tags".into(), "单标签".into()]));
    assert!(!docs["专题/a.md"].contains(&vec!["tags".into(), "公共".into()]));
    assert!(docs["专题/b.md"].contains(&vec!["tags".into(), "公共".into()]));
    assert!(docs["专题/b.md"].contains(&vec!["tags".into(), "专题".into()]));
    assert!(!docs["无标签/c.md"].iter().any(|f| f.first().map(String::as_str) == Some("tags")));

    // Write aliases on b.md, preserving existing person dim
    lib.set_dir_meta_aliases("专题/b.md", &[" 乙别名 ".into(), "乙别名".into(), "又名".into()]).unwrap();
    assert_eq!(lib.dir_meta_own_aliases("专题/b.md"), vec!["乙别名", "又名"]);
    assert_eq!(lib.dir_meta_own_dims("专题/b.md").get("person"), Some(&vec!["作者".to_string()]));

    // Walk all aliases
    let all_aliases = lib.all_dir_meta_aliases();
    assert_eq!(all_aliases.get("专题"), Some(&vec!["专题简称".to_string()]));
    assert_eq!(all_aliases.get("专题/a.md"), Some(&vec!["甲别名".to_string()]));
    assert_eq!(all_aliases.get("专题/b.md"), Some(&vec!["乙别名".to_string(), "又名".to_string()]));

    // Clear aliases on b.md removes only aliases key, preserving person
    lib.set_dir_meta_aliases("专题/b.md", &[]).unwrap();
    assert!(lib.dir_meta_own_aliases("专题/b.md").is_empty());
    assert_eq!(lib.dir_meta_own_dims("专题/b.md").get("person"), Some(&vec!["作者".to_string()]));

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn arbitrary_titles_and_meta_json_follow_move_rename_delete() {
    let d = tmp("arb-title-move");
    let lib = FolderLibrary::open(&d, FolderFilter::default())
        .unwrap()
        .with_writable(true);

    // 1. Create folder with restricted chars (`?`, `:`) and nested child
    let sub = lib.create_dir("", "问答:什么是空性?/子专题").unwrap();
    let parent_dir = sub.split('/').next().unwrap().to_string();
    assert!(check_name(&parent_dir).is_ok());
    assert_eq!(lib.display_title(&parent_dir), "问答:什么是空性?");
    // Creating another child under the same display title reuses the existing parent dir
    let sub2 = lib.create_dir("", "问答:什么是空性?/目标夹").unwrap();
    assert!(sub2.starts_with(&format!("{}/", parent_dir)));

    // 2. Create file with restricted chars (`?`, `"`, `:`)
    let file_rel = lib.create(&sub, Some("Q1: 为什么会有\"?\""), EditKind::Markdown).unwrap();
    let file_name = file_rel.rsplit('/').next().unwrap().to_string();
    assert!(check_name(stem_of(&file_name)).is_ok());
    assert_eq!(lib.display_title(&file_rel), "Q1: 为什么会有\"?\"");
    let entries = lib.children(&sub).unwrap();
    assert_eq!(entries[0].title, "Q1: 为什么会有\"?\"");

    // Attach dims & aliases to the file
    let mut dims = crate::props::Dims::new();
    dims.insert("tags".into(), vec!["问答".into()]);
    lib.set_dir_meta_dims(&file_rel, &dims).unwrap();
    lib.set_dir_meta_aliases(&file_rel, &["空性问答".into()]).unwrap();

    // 3. Move file from `sub` to `sub2`: `.meta.json` entry moves from `sub` to `sub2`
    // (`sub/.meta.json` keeps `sub`'s own folder node ID, while its `list` entry is removed).
    let moved_rel = lib.move_to(&file_rel, &sub2).unwrap();
    assert!(lib.stored_node_id(&sub).is_some());
    assert!(lib.stored_node_id(&moved_rel).is_some());
    assert_eq!(lib.display_title(&moved_rel), "Q1: 为什么会有\"?\"");
    assert_eq!(lib.dir_meta_own_dims(&moved_rel).get("tags"), Some(&vec!["问答".to_string()]));
    assert_eq!(lib.dir_meta_own_aliases(&moved_rel), vec!["空性问答"]);

    // 4. Rename file: `/` is rejected; other restricted characters (e.g. `*`, `:`, `?`) keep path and update `title`
    assert!(lib.rename(&moved_rel, "A/B: 最终版?").is_err());
    let same_rel = lib.rename(&moved_rel, "A*B: 最终版?").unwrap();
    assert_eq!(same_rel, moved_rel);
    assert_eq!(lib.display_title(&same_rel), "A*B: 最终版?");

    // 5. Rename file to a valid disk name: renames on disk, preserves tags/aliases, clears `title`
    let clean_rel = lib.rename(&same_rel, "干净名称").unwrap();
    assert!(clean_rel.ends_with("/干净名称.md"));
    assert_eq!(lib.display_title(&clean_rel), "干净名称");
    assert_eq!(lib.dir_meta_own_dims(&clean_rel).get("tags"), Some(&vec!["问答".to_string()]));
    assert_eq!(lib.dir_meta_own_aliases(&clean_rel), vec!["空性问答"]);
    let raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(d.join(&sub2).join(DIR_META_FILE)).unwrap()).unwrap();
    assert!(raw["list"][0].get("title").is_none());

    // 6. Delete file: removes its entry from `sub2/.meta.json` (`list` is cleared, `sub2`'s own ID stays)
    lib.delete(&clean_rel).unwrap();
    let after_del: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(d.join(&sub2).join(DIR_META_FILE)).unwrap()).unwrap();
    assert!(after_del.get("list").is_none());
    assert!(lib.stored_node_id(&sub2).is_some());

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn trash_restore_preserves_meta_title_aliases_dims_and_order() {
    let d = tmp("trash-meta-restore");
    std::fs::write(d.join("a.md"), "hello a\n").unwrap();
    std::fs::write(d.join("b.md"), "hello b\n").unwrap();
    std::fs::write(d.join("c.md"), "hello c\n").unwrap();
    std::fs::create_dir_all(d.join("sub")).unwrap();
    std::fs::write(d.join("sub").join("inner.md"), "inside\n").unwrap();

    let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap().with_writable(true);
    // Set explicit order: b.md, a.md, sub, c.md
    std::fs::write(
        d.join(DIR_META_FILE),
        serde_json::to_string_pretty(&serde_json::json!({
            "list": [
                { "name": "b.md" },
                { "name": "a.md" },
                { "name": "sub" },
                { "name": "c.md" }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    lib.set_dir_meta_title("a.md", Some("Display title")).unwrap();
    lib.set_dir_meta_aliases("a.md", &["别名一".into(), "Alias A".into()]).unwrap();
    let mut dims = crate::props::Dims::new();
    dims.insert("tags".into(), vec!["精选".into()]);
    lib.set_dir_meta_dims("a.md", &dims).unwrap();
    lib.set_dir_meta_title("sub", Some("子目录标题")).unwrap();

    // Delete a.md and sub
    lib.delete("a.md").unwrap();
    lib.delete_dir("sub").unwrap();
    assert_eq!(lib.display_title("a.md"), "a");

    // Restore a.md and sub
    let items = lib.trash().unwrap();
    let a_entry = items.iter().find(|t| t.rel == "a.md").unwrap().entry.clone();
    let sub_entry = items.iter().find(|t| t.rel == "sub").unwrap().entry.clone();

    let r_a = lib.restore(&a_entry).unwrap();
    assert_eq!(r_a.rel, "a.md");
    assert_eq!(std::fs::read_to_string(d.join("a.md")).unwrap(), "hello a\n");
    assert_eq!(lib.display_title("a.md"), "Display title");
    assert_eq!(lib.dir_meta_own_aliases("a.md"), vec!["别名一", "Alias A"]);
    assert_eq!(lib.dir_meta_own_dims("a.md").get("tags"), Some(&vec!["精选".to_string()]));

    let r_sub = lib.restore(&sub_entry).unwrap();
    assert_eq!(r_sub.rel, "sub");
    assert_eq!(lib.display_title("sub"), "子目录标题");

    // Check sibling order restored (folders first, then b.md -> a.md -> c.md)
    let children: Vec<String> = lib.children("").unwrap().into_iter().map(|c| c.rel).collect();
    assert_eq!(children, vec!["sub", "b.md", "a.md", "c.md"]);

    // Also test conflict restore (re-delete a.md, create new a.md, restore old a.md -> `a 2.md`)
    lib.delete("a.md").unwrap();
    std::fs::write(d.join("a.md"), "new a\n").unwrap();
    let a_entry2 = lib.trash().unwrap().into_iter().find(|t| t.rel == "a.md").unwrap().entry;
    let r_a2 = lib.restore(&a_entry2).unwrap();
    assert_eq!(r_a2.rel, "a 2.md");
    assert_eq!(lib.display_title("a 2.md"), "Display title");
    assert_eq!(lib.dir_meta_own_aliases("a 2.md"), vec!["别名一", "Alias A"]);

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn move_to_rejects_corrupt_dest_meta_without_overwriting_or_losing_source_meta() {
    let d = tmp("move-corrupt-meta");
    std::fs::create_dir_all(d.join("src")).unwrap();
    std::fs::create_dir_all(d.join("dst")).unwrap();
    std::fs::write(d.join("src/a.md"), "hello\n").unwrap();
    let corrupt = "{\n  \"list\": [{ \"name\": \"keep.md\", \"title\": \"保留\", }],\n}\n";
    std::fs::write(d.join("dst").join(DIR_META_FILE), corrupt).unwrap();

    let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap().with_writable(true);
    lib.set_dir_meta_aliases("src/a.md", &["重要别名".into()]).unwrap();

    let err = lib.move_to("src/a.md", "dst").expect_err("corrupt dest .meta.json must abort move");
    assert!(err.contains("格式无效"), "unexpected err: {}", err);
    // Source file and its metadata remain intact, and destination .meta.json was not overwritten.
    assert!(d.join("src/a.md").is_file());
    assert!(!d.join("dst/a.md").exists());
    assert_eq!(lib.dir_meta_own_aliases("src/a.md"), vec!["重要别名"]);
    assert_eq!(std::fs::read_to_string(d.join("dst").join(DIR_META_FILE)).unwrap(), corrupt);

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn trash_restore_rejects_corrupt_parent_meta_and_keeps_trash_entry() {
    let d = tmp("trash-corrupt-meta");
    std::fs::write(d.join("a.md"), "hello\n").unwrap();
    let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap().with_writable(true);
    lib.set_dir_meta_aliases("a.md", &["原别名".into()]).unwrap();
    lib.delete("a.md").unwrap();

    let corrupt = "{ \"list\": [";
    std::fs::write(d.join(DIR_META_FILE), corrupt).unwrap();
    let entry = lib.trash().unwrap().into_iter().find(|t| t.rel == "a.md").unwrap().entry;

    let err = lib.restore(&entry).expect_err("corrupt parent .meta.json must abort restore");
    assert!(err.contains("格式无效"), "unexpected err: {}", err);
    assert!(!d.join("a.md").exists());
    assert_eq!(lib.trash().unwrap().len(), 1);
    assert_eq!(std::fs::read_to_string(d.join(DIR_META_FILE)).unwrap(), corrupt);

    // Once the parent .meta.json is repaired, retrying restore succeeds with the alias intact.
    std::fs::remove_file(d.join(DIR_META_FILE)).unwrap();
    lib.restore(&entry).unwrap();
    assert_eq!(lib.dir_meta_own_aliases("a.md"), vec!["原别名"]);

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn set_library_identity_writes_id_and_title_and_is_idempotent() {
    let d = tmp("set-lib-identity");
    let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap().with_writable(true);

    assert!(!d.join(DIR_META_FILE).exists());
    assert!(lib.set_library_identity(Some("my-git-lib"), Some("我的知识库")).unwrap());
    assert!(d.join(DIR_META_FILE).is_file());
    let meta = read_library_meta(&d);
    assert_eq!(meta.id.as_deref(), Some("my-git-lib"));
    assert_eq!(meta.title.as_deref(), Some("我的知识库"));

    // Repeating with identical values is a no-op.
    assert!(!lib.set_library_identity(Some("my-git-lib"), Some("我的知识库")).unwrap());

    // Updating only title preserves id.
    assert!(lib.set_library_identity(Some("my-git-lib"), Some("重命名后的库")).unwrap());
    let meta2 = read_library_meta(&d);
    assert_eq!(meta2.id.as_deref(), Some("my-git-lib"));
    assert_eq!(meta2.title.as_deref(), Some("重命名后的库"));

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn is_chapter_round_trips_and_inherits_in_dir_meta() {
    let d = tmp("is-chapter-meta");
    std::fs::create_dir_all(d.join("大圆满心性休息")).unwrap();
    std::fs::write(d.join("大圆满心性休息/00 序.md"), "序言\n").unwrap();
    std::fs::write(d.join("大圆满心性休息/01 附录.md"), "附录\n").unwrap();

    let lib = FolderLibrary::open(&d, FolderFilter::default()).unwrap().with_writable(true);
    let mut book_dims = crate::props::Dims::new();
    book_dims.insert("is_chapter".into(), vec!["on".into()]);
    lib.set_dir_meta_dims("大圆满心性休息", &book_dims).unwrap();

    // Stored as clean boolean in `.meta.json` and read back as `"on"`.
    let raw = std::fs::read_to_string(d.join("大圆满心性休息").join(DIR_META_FILE)).unwrap();
    assert!(raw.contains(r#""is_chapter": true"#), "unexpected meta json: {raw}");
    assert_eq!(
        lib.dir_meta_own_dims("大圆满心性休息").get("is_chapter"),
        Some(&vec!["on".to_string()])
    );

    // Child inherits `is_chapter` from parent folder's `.meta.json`.
    assert_eq!(
        lib.dir_meta_inherited_dims("大圆满心性休息/00 序.md")
            .and_then(|m| m.get("is_chapter").cloned()),
        Some(vec!["on".to_string()])
    );
    assert_eq!(
        lib.dir_meta_dims("大圆满心性休息/00 序.md")
            .and_then(|m| m.get("is_chapter").cloned()),
        Some(vec!["on".to_string()])
    );

    // Hand-edited camelCase `isChapter: false` overrides inherited value.
    std::fs::write(
        d.join("大圆满心性休息").join(DIR_META_FILE),
        r#"{"." : {"isChapter": true}, "list": [{"name": "01 附录.md", "isChapter": false}]}"#,
    )
    .unwrap();
    assert_eq!(
        lib.dir_meta_own_dims("大圆满心性休息").get("is_chapter"),
        Some(&vec!["on".to_string()])
    );
    assert_eq!(
        lib.dir_meta_own_dims("大圆满心性休息/01 附录.md").get("is_chapter"),
        Some(&vec!["off".to_string()])
    );

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn restore_ignores_traversal_picture_entry_in_trash_json() {
    let base = tmp("trash-pic-traversal");
    let root = base.join("lib");
    std::fs::create_dir_all(&root).unwrap();
    let outside = base.join("secret.png");
    std::fs::write(&outside, b"secret-bytes").unwrap();

    let lib = FolderLibrary::open(&root, FolderFilter::default()).unwrap().with_writable(true);
    let pic_name = "0123456789abcdef0123456789abcdef.png";
    let note_path = root.join("note.md");
    std::fs::write(&note_path, format!("![pic](attach:{pic_name})\n")).unwrap();

    // Trash the note normally, then inject a malicious picture entry into trash.json.
    lib.delete("note.md").unwrap();
    let trashed = lib.trash().unwrap();
    assert_eq!(trashed.len(), 1);
    let note_entry = trashed[0].entry.clone();

    let trash_json = root.join(SIDECAR_DIR).join("trash.json");
    let mut v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&trash_json).unwrap()).unwrap();
    v["items"].as_array_mut().unwrap().push(serde_json::json!({
        "entry": "../../../secret.png",
        "rel": format!("attachments/{pic_name}"),
        "kind": "picture",
        "time": 1
    }));
    std::fs::write(&trash_json, serde_json::to_string_pretty(&v).unwrap()).unwrap();

    let report = lib.restore(&note_entry).unwrap();
    assert_eq!(report.pictures, 0);
    assert!(outside.is_file(), "outside file must not be moved by crafted trash.json");
    assert!(lib.picture_path(pic_name).map(|p| !p.exists()).unwrap_or(true));

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn move_and_rename_block_hidden_system_dirs() {
    let base = tmp("hidden-dir-guard");
    let root = base.join("lib");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::create_dir_all(root.join(".smart-library")).unwrap();
    std::fs::create_dir_all(root.join("notes")).unwrap();

    let lib = FolderLibrary::open(&root, FolderFilter::default()).unwrap().with_writable(true);
    assert!(lib.move_to(".git", "notes").is_err());
    assert!(lib.move_to(".smart-library", "notes").is_err());
    assert!(lib.rename(".git", "moved_git").is_err());
    assert!(lib.rename("notes", ".hidden").is_err());
    assert!(lib.create(".git", Some("pwn"), EditKind::Markdown).is_err());
    assert!(lib.create(".smart-library", Some("pwn"), EditKind::Markdown).is_err());
    assert!(lib.create_dir(".git", "sub").is_err());
    std::fs::write(root.join(".git").join("x.md"), "hi").unwrap();
    assert!(lib.write_edit(".git/x.md", "edited", None).is_err());
    assert!(root.join(".git").is_dir());
    assert!(root.join(".smart-library").is_dir());

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn restore_collision_preserves_mindmap_and_whiteboard_compound_suffix() {
    let base = tmp("restore-compound-ext");
    let root = base.join("lib");
    std::fs::create_dir_all(&root).unwrap();
    let lib = FolderLibrary::open(&root, FolderFilter::default()).unwrap().with_writable(true);

    let mm = lib.create("", Some("脑图 1"), EditKind::MindMap).unwrap();
    assert_eq!(mm, "脑图 1.map.json");
    lib.delete(&mm).unwrap();
    let entry = lib.trash().unwrap()[0].entry.clone();

    // Create a conflicting mindmap with the same name before restoring.
    let mm2 = lib.create("", Some("脑图 1"), EditKind::MindMap).unwrap();
    assert_eq!(mm2, "脑图 1.map.json");

    lib.restore(&entry).unwrap();
    assert!(root.join("脑图 1 2.map.json").is_file(), "restored mindmap must keep .map.json suffix");
    assert!(!root.join("脑图 1.map 2.json").exists());

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn clean_pictures_spares_images_referenced_by_trashed_notes() {
    let base = std::env::temp_dir().join(format!(
        "sl-folder-trash-pic-protect-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let root = base.join("docs");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&root).unwrap();

    let mut lib = FolderLibrary::open(&root, FolderFilter::default()).unwrap();
    lib.writable = true;
    let a = lib.create("", Some("A"), EditKind::Markdown).unwrap();
    let b = lib.create("", Some("B"), EditKind::Markdown).unwrap();
    let pic = lib.store_picture(&a, b"\x89PNG\r\n\x1a\nshared", "image/png").unwrap();
    let body = format!("# Note\n\n![img](attach:{pic})\n");
    let st_a = lib.stamp(&a).unwrap();
    lib.write_edit(&a, &body, Some(&st_a)).unwrap();
    let st_b = lib.stamp(&b).unwrap();
    lib.write_edit(&b, &body, Some(&st_b)).unwrap();

    // Move A to trash (shared image stays in attachments because B still references it).
    lib.delete(&a).unwrap();
    // Now remove the image reference from B outside the trash flow.
    let st_b2 = lib.stamp(&b).unwrap();
    lib.write_edit(&b, "# B without image\n", Some(&st_b2)).unwrap();

    // `trashed_referenced_pictures` must still find `pic` in the trashed A.md.
    let trashed_refs = lib.trashed_referenced_pictures().unwrap();
    assert!(trashed_refs.contains(&pic), "trashed note's picture must be detected and spared");

    // Restore A: image must still exist in attachments.
    let entry = lib.trash().unwrap()[0].entry.clone();
    lib.restore(&entry).unwrap();
    assert!(lib.find_picture(&pic).is_some(), "shared picture must survive cleanup while A is in trash");

    let _ = std::fs::remove_dir_all(&base);
}

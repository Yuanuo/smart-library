use super::*;

#[test]
fn counts_picture_references() {
    let a = "00112233445566778899aabbccddeeff.png";
    let b = "ffeeddccbbaa99887766554433221100.png";
    let s = NotesStore::memory().unwrap();
    let n1 = s.create(None, "一", &format!("![](attach:{})", a)).unwrap();
    let n2 = s.create(None, "二", &format!("![](attach:{}) ![](attach:{})", a, b)).unwrap();
    assert_eq!(s.picture_refs().unwrap(), vec![(a.into(), 2), (b.into(), 1)]);
    s.update(n2, None, Some("没有图了")).unwrap();
    assert_eq!(s.picture_refs().unwrap(), vec![(a.into(), 1), (b.into(), 0)]);
    // below one but younger than the time: kept; the one never seen on disk is added
    assert!(s.sweep_pictures(86400, &[]).unwrap().is_empty());
    s.delete(n1).unwrap();
    assert_eq!(s.picture_refs().unwrap(), vec![(a.into(), 0), (b.into(), 0)]);
    let mut gone = s.sweep_pictures(0, &[]).unwrap();
    gone.sort();
    assert_eq!(gone, vec![a.to_string(), b.to_string()]);
    assert!(s.picture_refs().unwrap().is_empty());
    // a picture that is only pasted
    s.register_picture(a).unwrap();
    assert_eq!(s.picture_refs().unwrap(), vec![(a.into(), 0)]);
    s.create(None, "三", &format!("![](attach:{})", a)).unwrap();
    s.recount().unwrap();
    assert_eq!(s.picture_refs().unwrap(), vec![(a.into(), 1)]);
}

#[test]
fn transactions_are_not_reentrant_and_waiters_survive_rollback() {
    let store = NotesStore::memory().unwrap();
    store.begin().unwrap();
    assert!(store.begin().is_err(), "nested transactions are rejected");
    let inside = store.create(None, "事务内", "").unwrap();
    store.rollback();
    assert!(store.get(inside).unwrap().is_none());

    store.begin().unwrap();
    let committed = store.create(None, "已提交", "").unwrap();
    store.commit().unwrap();
    assert!(store.get(committed).unwrap().is_some());

    // A writer on another thread waits for the open transaction; its write
    // must not be swallowed by the transaction's rollback.
    use std::sync::Arc;
    let shared = Arc::new(NotesStore::memory().unwrap());
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let writer = shared.clone();
    let handle = std::thread::spawn(move || {
        writer.begin().unwrap();
        ready_tx.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        writer.rollback();
    });
    ready_rx.recv().unwrap();
    let after = shared.create(None, "等待后写入", "").unwrap();
    handle.join().unwrap();
    assert!(shared.get(after).unwrap().is_some());
}

#[test]
fn tree_crud_and_move() {
    let s = NotesStore::memory().unwrap();
    let a = s.create(None, "甲", "# 甲\n正文").unwrap();
    let b = s.create(None, "乙", "").unwrap();
    let a1 = s.create(Some(a), "甲一", "如是我闻").unwrap();
    let a2 = s.create(Some(a), "甲二", "").unwrap();
    assert!(s.create(None, "  ", "").is_err());
    let top = s.children(None).unwrap();
    assert_eq!(top.iter().map(|n| n.title.as_str()).collect::<Vec<_>>(), ["甲", "乙"]);
    assert!(top[0].has_children && !top[1].has_children);

    s.append(a2, "> 引文").unwrap();
    s.append(a2, "> 又一段
").unwrap();
    assert_eq!(s.get(a2).unwrap().unwrap().content, "> 引文

> 又一段
");
    assert!(s.append(9999, "x").is_err());
    s.update(a1, Some("甲·一"), Some("如是我闻，一时")).unwrap();
    assert_eq!(s.get(a1).unwrap().unwrap().title, "甲·一");
    assert_eq!(s.folders_of(a1).unwrap(), vec!["甲"]);

    // order: a2 goes first among a's children, then b moves under a2
    s.move_to(a2, Some(a), 0).unwrap();
    assert_eq!(s.children(Some(a)).unwrap()[0].id, a2);
    s.move_to(b, Some(a2), 0).unwrap();
    assert!(s.children(Some(a2)).unwrap().len() == 1);
    // not into its own subtree
    assert!(s.move_to(a, Some(b), 0).is_err());
    assert!(s.move_to(a, Some(a), 0).is_err());

    let rows = s.rows().unwrap();
    assert_eq!(rows.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(), ["甲", "甲二", "乙", "甲·一"]);
    assert_eq!(rows[2].folders, vec!["甲", "甲二"]);

    let before = s.fingerprint();
    assert_eq!(s.delete(a).unwrap(), 4);
    assert!(s.children(None).unwrap().is_empty());
    assert_ne!(before, s.fingerprint());
}

#[test]
fn makes_missing_path_nodes() {
    let s = NotesStore::memory().unwrap();
    let a = s.create(None, "a", "").unwrap();
    let path: Vec<String> = ["a", "b", "c"].map(String::from).to_vec();
    let c = s.ensure_path(&path).unwrap().unwrap();
    // `a` was reused, `b` and `c` made; a second call changes nothing
    assert_eq!(s.chain(c).unwrap().len(), 3);
    assert_eq!(s.chain(c).unwrap()[0], a);
    assert_eq!(s.ensure_path(&path).unwrap(), Some(c));
    assert_eq!(s.rows().unwrap().len(), 3);
    assert_eq!(s.ensure_path(&[]).unwrap(), None);
}

#[test]
fn index_docs_read_markdown() {
    let s = NotesStore::memory().unwrap();
    let a = s.create(None, "章", "").unwrap();
    s.create(Some(a), "节", "# 节\n如是**我**闻").unwrap();
    let docs = docs(&s.rows().unwrap(), "笔记");
    assert_eq!(docs.len(), 2);
    assert_eq!(docs[1].book, "章");
    assert!(docs[1].text.contains("如是我闻"));
}

#[test]
fn free_titles_and_boards() {
    let s = NotesStore::memory().unwrap();
    assert_eq!(s.free_title(None, "笔记").unwrap(), "笔记 1");
    s.create(None, "笔记 1", "").unwrap();
    s.create(None, "笔记 3", "").unwrap();
    assert_eq!(s.free_title(None, "笔记").unwrap(), "笔记 2");
    let b = s.create_typed(None, "白板 1", &crate::whiteboard::new_data(), crate::whiteboard::TYPE).unwrap();
    assert!(s.children(None).unwrap().iter().any(|n| n.board && n.id == b));
    assert!(s.append(b, "x").is_err());
}

#[test]
fn nested_savepoint_and_rollback_atomic() {
    let pic = "00112233445566778899aabbccddeeff.png";
    let s = NotesStore::memory().unwrap();
    s.begin().unwrap();
    let id = s.create(None, "事务内笔记", &format!("![](attach:{pic})")).unwrap();
    assert!(s.get(id).unwrap().is_some());
    assert_eq!(s.picture_refs().unwrap(), vec![(pic.into(), 1)]);
    s.rollback();
    assert!(s.get(id).unwrap().is_none());
    assert!(s.picture_refs().unwrap().is_empty());
}

fn deleted_tree(s: &NotesStore, id: i64, path: Vec<&str>) -> DeletedTree {
    DeletedTree {
        format: DELETED_FORMAT.into(),
        path: path.into_iter().map(String::from).collect(),
        parent: None,
        ancestors: Vec::new(),
        meta: Vec::new(),
        root: s.subtree(id).unwrap(),
    }
}

#[test]
fn deleted_subtrees_come_back_with_their_ids_and_place() {
    let s = NotesStore::memory().unwrap();
    let before = s.create(None, "前", "").unwrap();
    let p = s.create(None, "书", "题").unwrap();
    let a = s.create(Some(p), "笔记 1", "甲").unwrap();
    let b = s.create(Some(p), "笔记 2", "乙").unwrap();
    let after = s.create(None, "后", "").unwrap();
    let text = deleted_tree(&s, p, vec![]).encode().unwrap();
    let tree = DeletedTree::decode(&text).unwrap();
    assert_eq!(tree.len(), 3);
    s.delete(p).unwrap();
    assert!(s.get(a).unwrap().is_none());

    // nothing took the ids: the same notes come back at the same place
    let (root, made, created) = s.restore_deleted(&tree).unwrap();
    assert_eq!(root, p);
    assert_eq!(made, vec![(p, p), (a, a), (b, b)]);
    assert!(created.is_empty());
    assert_eq!(s.children(None).unwrap().iter().map(|n| n.id).collect::<Vec<_>>(), vec![before, p, after]);
    assert_eq!(s.get(root).unwrap().unwrap().title, "书");
    assert_eq!(s.get(a).unwrap().unwrap().content, "甲");
    assert_eq!(s.get(a).unwrap().unwrap().parent, Some(p));
}

#[test]
fn a_taken_id_and_title_are_not_reused() {
    let s = NotesStore::memory().unwrap();
    let p = s.create(None, "书", "题").unwrap();
    let _a = s.create(Some(p), "笔记 1", "甲").unwrap();
    let tree = deleted_tree(&s, p, vec![]);
    s.delete(p).unwrap();
    // Simulate another note occupying the old root id (e.g. via explicit fixed id)
    let other = s.create_with_id(p, None, "书", "新的", "md").unwrap();
    assert_eq!(other, p);
    let (root, made, _) = s.restore_deleted(&tree).unwrap();
    assert_ne!(root, p);
    assert_eq!(made.len(), 2);
    assert_eq!(s.get(root).unwrap().unwrap().title, "书 2");
    assert_eq!(s.get(root).unwrap().unwrap().parent, None);
    assert_eq!(s.get(other).unwrap().unwrap().content, "新的");
    for (_, m) in &made {
        assert!(s.get(*m).unwrap().is_some());
    }
}

#[test]
fn a_deleted_note_rebuilds_its_path_without_touching_the_parents_trash() {
    let s = NotesStore::memory().unwrap();
    let book = s.create(None, "Book", "书的内容").unwrap();
    let note1 = s.create(Some(book), "Note1", "一").unwrap();
    let chapter = s.create(Some(book), "Chapter1", "章").unwrap();
    let chapter_tree = deleted_tree(&s, chapter, vec!["Book"]);
    let book_tree = deleted_tree(&s, book, vec![]);
    s.delete(chapter).unwrap();
    s.delete(book).unwrap(); // Note1 goes with it
    assert!(s.get(note1).unwrap().is_none());

    // Chapter1 alone: Book is made again as an empty parent, Note1 stays deleted
    let (root, made, created) = s.restore_deleted(&chapter_tree).unwrap();
    assert_eq!(made, vec![(chapter, root)]);
    assert_eq!(created, vec!["Book"]);
    let parent = s.get(root).unwrap().unwrap().parent.unwrap();
    let rebuilt = s.get(parent).unwrap().unwrap();
    assert_eq!((rebuilt.title.as_str(), rebuilt.content.as_str()), ("Book", ""));
    assert_eq!(s.get(root).unwrap().unwrap().title, "Chapter1");
    assert!(s.get(note1).unwrap().is_none());

    // Book's own entry, restored later: the title is taken, so `Book 2`, with Note1
    let (book2, _, created2) = s.restore_deleted(&book_tree).unwrap();
    assert!(created2.is_empty());
    assert_eq!(s.get(book2).unwrap().unwrap().title, "Book 2");
    assert_eq!(s.get(book2).unwrap().unwrap().parent, None);
    assert_eq!(s.get(note1).unwrap().unwrap().parent, Some(book2));
    // the rebuilt parent keeps Chapter1 and is not overwritten
    assert_eq!(s.get(parent).unwrap().unwrap().content, "");
}

#[test]
fn a_missing_multi_level_path_is_made_top_down() {
    let s = NotesStore::memory().unwrap();
    let lib = s.create(None, "库", "").unwrap();
    let book = s.create(Some(lib), "书", "").unwrap();
    let ch = s.create(Some(book), "章", "文").unwrap();
    let tree = deleted_tree(&s, ch, vec!["库", "书"]);
    s.delete(ch).unwrap();
    s.delete(book).unwrap();
    s.delete(lib).unwrap();
    let (root, _, created) = s.restore_deleted(&tree).unwrap();
    assert_eq!(created, vec!["库", "书"]);
    let book_note = s.get(s.get(root).unwrap().unwrap().parent.unwrap()).unwrap().unwrap();
    let lib_note = s.get(book_note.parent.unwrap()).unwrap().unwrap();
    assert_eq!(lib_note.title, "库");
    assert_eq!(lib_note.parent, None);
    assert_eq!(book_note.title, "书");
}

#[test]
fn a_legacy_deleted_tree_falls_back_to_the_nearest_parent() {
    let s = NotesStore::memory().unwrap();
    let q = s.create(None, "库", "").unwrap();
    let p = s.create(Some(q), "章", "").unwrap();
    let c = s.create(Some(p), "节", "文").unwrap();
    // an entry of the first version: ids only, no title path
    let mut tree = deleted_tree(&s, p, vec![]);
    tree.parent = Some(q);
    tree.ancestors = s.chain(q).unwrap();
    s.delete(p).unwrap();
    s.delete(q).unwrap();
    let (root, _, created) = s.restore_deleted(&tree).unwrap();
    assert!(created.is_empty());
    assert_eq!(s.get(root).unwrap().unwrap().parent, None);
    assert_eq!(s.get(root).unwrap().unwrap().title, "章");
    assert!(s.get(c).unwrap().is_some());
}

#[test]
fn held_pictures_outlive_the_deleted_note() {
    let pic = "00112233445566778899aabbccddeeff.png";
    let s = NotesStore::memory().unwrap();
    let id = s.create(None, "图", &format!("![](attach:{pic})")).unwrap();
    let tree = deleted_tree(&s, id, vec![]);
    s.delete(id).unwrap();
    assert_eq!(s.picture_refs().unwrap(), vec![(pic.into(), 0)]);
    // without a hold the sweep would take it (the age is ignored here)
    s.hold_deleted_pictures(7, &tree).unwrap();
    assert!(s.sweep_pictures(-1, &[]).unwrap().is_empty());
    s.release_deleted_pictures(7).unwrap();
    assert_eq!(s.sweep_pictures(-1, &[]).unwrap(), vec![pic.to_string()]);
}

#[test]
fn deleted_tree_decoding_checks_the_marker_and_the_path() {
    assert!(DeletedTree::decode("not json").is_err());
    assert!(DeletedTree::decode(r#"{"format":"other","root":{"id":1,"title":"x"}}"#).is_err());
    let tree = DeletedTree::decode(
        r#"{"format":"smart-library-deleted-notes","parent":null,"root":{"id":1,"title":"x","children":[]}}"#,
    )
    .unwrap();
    assert_eq!(tree.len(), 1);
    assert_eq!(tree.root.title, "x");
    assert!(tree.path.is_empty());
    let tree = DeletedTree::decode(
        r#"{"format":"smart-library-deleted-notes","path":["库","书"],"root":{"id":1,"title":"x","children":[]}}"#,
    )
    .unwrap();
    assert_eq!(tree.path, vec!["库", "书"]);
    // properties, tags and other names travel with the tree
    let tree = DeletedTree::decode(
        r#"{"format":"smart-library-deleted-notes","path":["库"],"meta":[{"id":5,"props":{"period":["唐"]},"tags":["精读"],"aliases":["别称"]}],"root":{"id":1,"title":"x","children":[]}}"#,
    )
    .unwrap();
    assert_eq!(tree.meta.len(), 1);
    assert_eq!(tree.meta[0].id, 5);
    assert_eq!(tree.meta[0].props["period"], vec!["唐"]);
    assert_eq!(tree.meta[0].tags, vec!["精读"]);
    assert_eq!(tree.meta[0].aliases, vec!["别称"]);
    let round = DeletedTree::decode(&tree.encode().unwrap()).unwrap();
    assert_eq!(round, tree);
}

#[test]
fn deleted_max_note_id_is_never_reused_by_new_notes() {
    let store = NotesStore::memory().unwrap();
    let a = store.create(None, "笔记 A", "old content").unwrap();
    store.delete(a).unwrap();
    let b = store.create(None, "笔记 B", "new content").unwrap();
    assert!(b > a, "new note id ({}) must be strictly greater than deleted max id ({})", b, a);
}

#[test]
fn sweep_pictures_excluding_preserves_snapshot_referenced_attachments() {
    let store = NotesStore::memory().unwrap();
    let pic = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.png";
    let id = store.create(None, "图文", &format!("![](attach:{})", pic)).unwrap();
    // Remove picture from current note so refs drops to 0
    store.update(id, None, Some("已移除图片")).unwrap();
    let mut protected = std::collections::HashSet::new();
    protected.insert(pic.to_string());
    // Even with older_than = 0, protected picture must not be swept
    let gone = store.sweep_pictures_excluding(0, &[pic.to_string()], &protected).unwrap();
    assert!(gone.is_empty(), "protected attachment should not be swept: {:?}", gone);
    // Once no snapshot references it, sweep reclaims it
    let empty = std::collections::HashSet::new();
    let gone2 = store.sweep_pictures_excluding(0, &[pic.to_string()], &empty).unwrap();
    assert_eq!(gone2, vec![pic.to_string()]);
}

#[test]
fn update_checked_rejects_stale_stamp_after_concurrent_modification() {
    let store = NotesStore::memory().unwrap();
    let id = store.create(None, "协作笔记", "初始正文").unwrap();
    let n0 = store.get(id).unwrap().unwrap();
    let stamp0 = note_stamp(n0.updated, &n0.content);

    // Agent appends content without expected_stamp (succeeds)
    let stamp1 = store.update_checked(id, None, Some("初始正文\n\nAgent 追加"), None).unwrap();
    assert_ne!(stamp0, stamp1);

    // Editor's stale auto-save with stamp0 must be rejected so Agent's edit is not overwritten
    let err = store.update_checked(id, None, Some("初始正文 + 本地草稿"), Some(&stamp0));
    assert!(err.is_err(), "stale stamp save should be rejected");
    assert_eq!(store.get(id).unwrap().unwrap().content, "初始正文\n\nAgent 追加");

    // Saving with the fresh stamp1 succeeds
    let stamp2 = store.update_checked(id, None, Some("合并后的正文"), Some(&stamp1)).unwrap();
    assert_ne!(stamp1, stamp2);
    assert_eq!(store.get(id).unwrap().unwrap().content, "合并后的正文");
}

#[test]
fn renamed_diary_reopens_the_same_text() {
    let store = NotesStore::memory().unwrap();
    let month = store.create_with_id(20261200, None, "12月", "", "md").unwrap();
    // A previous version created yesterday's entry without a day mapping.
    store.create_with_id(20261201, Some(month), "2026-12-01 日记", "昨天的正文", "md").unwrap();
    store.prepare_diary_days().unwrap();
    store.update(20261201, Some("昨天的活动"), None).unwrap();
    assert_eq!(store.diary_day(20261201, month, "2026-12-01", "2026-12-01 日记").unwrap(), 20261201);
    let today = || store.diary_day(20261202, month, "2026-12-02", "2026-12-02 日记").unwrap();
    let id = today();
    store.update(id, Some("和家人去公园"), Some("午后散步")).unwrap();
    assert_eq!(today(), id);
    assert_eq!(store.get(today()).unwrap().unwrap().content, "午后散步");
    assert_eq!(store.children(Some(month)).unwrap().len(), 2);
}

#[test]
fn regular_note_in_diary_library_never_takes_diary_date_id() {
    let store = NotesStore::memory().unwrap();
    let [y, ym, ymd] = crate::diary::ids_of("2026-12-02").unwrap();
    store.create_with_id(y, None, "2026年", "", "md").unwrap();
    store.create_with_id(ym, Some(y), "12月", "", "md").unwrap();
    store.create_with_id(ymd, Some(ym), "2026-12-02 日记", "今日记", "md").unwrap();

    let regular = store.create(None, "普通笔记", "正文").unwrap();
    assert!(!crate::diary::is_reserved_id(regular), "regular note got diary-reserved id: {}", regular);
    assert_ne!(regular, 20261203, "regular note must not collide with tomorrow's diary id");
}

#[test]
fn concurrent_appends_preserve_every_segment() {
    let store = std::sync::Arc::new(NotesStore::memory().unwrap());
    let id = store.create(None, "并发追加", "").unwrap();
    let mut handles = Vec::new();
    for t in 0..8 {
        let s = store.clone();
        handles.push(std::thread::spawn(move || {
            for i in 0..30 {
                s.append(id, &format!("SEG-{:02}-{:02}", t, i)).unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let body = store.get(id).unwrap().unwrap().content;
    for t in 0..8 {
        for i in 0..30 {
            let tag = format!("SEG-{:02}-{:02}", t, i);
            assert!(body.contains(&tag), "missing segment {}", tag);
        }
    }
}

#[test]
fn raise_id_floor_prevents_reusing_pre_upgrade_deleted_id() {
    let store = NotesStore::memory().unwrap();
    let a = store.create(None, "A", "a").unwrap();
    let b = store.create(None, "B", "b").unwrap();
    assert_eq!((a, b), (1, 2));
    // Simulate legacy DB before note_id_seq existed: delete B and reset note_id_seq to live max (1)
    store.delete(b).unwrap();
    {
        let c = store.conn.lock().unwrap();
        c.execute("UPDATE note_id_seq SET last_id = 1 WHERE id = 1", []).unwrap();
    }
    // Snapshot floor reports doc_id 2 still has a snapshot -> raise floor to 2
    store.raise_id_floor(2).unwrap();
    let c_id = store.create(None, "C", "c").unwrap();
    assert_eq!(c_id, 3, "new note must not reuse pre-upgrade deleted id 2");
}

#[test]
fn delete_matching_subtree_aborts_on_concurrent_child_add_or_edit() {
    let store = NotesStore::memory().unwrap();
    let parent = store.create(None, "父笔记", "父").unwrap();
    let snap0 = subtree_fingerprints(&store.subtree(parent).unwrap());
    // 1. A child is concurrently added after the trash snapshot was taken
    let child = store.create(Some(parent), "并发子笔记", "v1").unwrap();
    assert!(store.delete_matching_subtree(parent, &snap0).is_err());

    // 2. Existing child is concurrently edited from v1 to v2 after snapshot
    let snap1 = subtree_fingerprints(&store.subtree(parent).unwrap());
    store.update(child, None, Some("v2")).unwrap();
    assert!(store.delete_matching_subtree(parent, &snap1).is_err());
    assert_eq!(store.get(child).unwrap().unwrap().content, "v2");

    // 3. Retrying with fresh snapshot succeeds
    let snap2 = subtree_fingerprints(&store.subtree(parent).unwrap());
    let removed = store.delete_matching_subtree(parent, &snap2).unwrap();
    assert_eq!(removed, 2);
}

#[test]
fn deleted_tree_roundtrips_deep_chain_beyond_serde_default_recursion_limit() {
    let store = NotesStore::memory().unwrap();
    let mut parent = None;
    let mut root_id = 0;
    for depth in 0..75 {
        let id = store.create(parent, &format!("层级 {}", depth), "内容").unwrap();
        if depth == 0 {
            root_id = id;
        }
        parent = Some(id);
    }
    let tree = DeletedTree {
        format: DELETED_FORMAT.to_string(),
        path: vec![],
        parent: None,
        ancestors: vec![],
        meta: vec![],
        root: store.subtree(root_id).unwrap(),
    };
    let encoded = tree.encode().unwrap();
    let decoded = DeletedTree::decode(&encoded).unwrap();
    assert_eq!(decoded.len(), 75);
}

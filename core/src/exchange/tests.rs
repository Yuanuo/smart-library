use super::*;
use crate::markdown;

const CBETA: &str = concat!(
    "<html><body><div class=\"head h2\">序品</div><p class=\"p\" id=\"x\"><span class=\"lb\" data-lb=\"0001a03\"></span>",
    "如是我聞<span class=\"note\" tabindex=\"0\" data-note=\"1\" data-n=\"1\"><sup>1</sup>",
    "<span class=\"nb-orig\">〔死〕－【三】</span><span class=\"nb-cb\">〔－〕【CB】，死【大】</span></span>。",
    "<span class=\"app v\" data-n=\"1\" title=\"【CB】無；【大】死\">死</span>後<span class=\"hi r-bold\">粗</span>",
    "<br><span class=\"lb\" data-lb=\"0001a04\"></span>下行</p>",
    "<ul class=\"list\"><li class=\"item\">甲</li></ul><p class=\"p quote\">引</p></body></html>"
);

#[test]
fn converts_notes_to_footnotes() {
    let md = html_to_md(CBETA);
    assert!(md.starts_with("## 序品\n\n如是我聞[^1]。死[^2]後**粗**  \n下行"), "{md}");
    assert!(md.contains("- 甲") && md.contains("> 引"), "{md}");
    assert!(md.contains("[^1]: CBETA：〔－〕【CB】，死【大】　原编注：〔死〕－【三】"), "{md}");
    assert!(md.contains("[^2]: 异读：【CB】無；【大】死"), "{md}");
    // and the notes reader shows them again as hover notes
    let h = markdown::to_html(&md);
    assert!(h.contains("data-note=") && !h.contains("[^1]"), "{h}");
}

#[test]
fn imports_an_old_package_without_manifest() {
    use std::io::Write;
    let dir = std::env::temp_dir().join(format!("sl-legacy-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("数据包-旧库-20220517_160633.smartlib");
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><meta period=\"现代\"><meta author=\"甲\"><meta author=\"乙\"><meta library=\"旧库\"><meta catalog=\"目\"><meta album=\"辑一\"></head><body>             <h1 id=\"a1\">文章</h1><p id=\"a2\">人<a data-note=\"@1\" id=\"x\"></a>有三种<a id=\"a-3\"></a>，<a note=\"自写的标注\">见</a>。</p>             <p><img style=\"width:10px\" src=\"data:image/png;base64,{png}\"></p></body></html>"
    );
    let kmind = r#"{"root":{"data":{"text":"根"},"children":[{"data":{"id":"a","text":"枝","resource":["alias"],"hyperlink":"http://x.y","note":"说明"},"children":[{"data":{"text":"叶"}}]}]},"template":"right","metadata":{"id":"x","searchable":["lookup"],"library":["经目对照"],"catalog":["登噶目錄"]}}"#;
    let mut zw = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    let o = zip::write::SimpleFileOptions::default();
    for (n, c) in [("库/", ""), ("库/文/", ""), ("库/文/文章.html", html.as_str()), ("库/图.kmind", kmind), ("库/说明.md", "# 说明

正文"), ("库/x.bin", "?")] {
        if n.ends_with('/') {
            zw.add_directory(n, o).unwrap();
        } else {
            zw.start_file(n, o).unwrap();
            zw.write_all(c.as_bytes()).unwrap();
        }
    }
    zw.finish().unwrap();

    let mut p = Package::open(&path).unwrap();
    assert_eq!(p.title(), "库");
    let store = NotesStore::memory().unwrap();
    let mut pics: Vec<String> = Vec::new();
    let mut with_props: Vec<(i64, Dims)> = Vec::new();
    let n = import_into(&store, &mut p, None, false, &mut |n, _| (pics.push(n.to_string()), Ok(())).1, &mut |id, d| with_props.push((id, d.clone()))).unwrap();
    assert_eq!(n, 4); // 文 / 文章 / 图 / 说明
    let top = store.children(None).unwrap();
    assert_eq!(top.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(), ["文", "图", "说明"]);
    let article = store.children(Some(top[0].id)).unwrap();
    let note = store.get(article[0].id).unwrap().unwrap();
    // the title heading went into the title; marks became footnotes; the picture an attachment
    assert!(note.content.starts_with("人[^1]有三种，[见](") || note.content.starts_with("人[^1]有三种，见[^2]。"), "{}", note.content);
    assert!(note.content.contains("[^1]: 标注 @1") && note.content.contains("[^2]: 自写的标注"), "{}", note.content);
    assert_eq!(pics.len(), 1);
    assert!(note.content.contains(&format!("![](attach:{})", pics[0])), "{}", note.content);
    let dims = &with_props.iter().find(|(id, _)| *id == note.id).unwrap().1;
    assert_eq!(dims.get("period"), Some(&vec!["现代".to_string()]));
    assert_eq!(dims.get("person"), Some(&vec!["甲".to_string(), "乙".to_string()]));
    assert_eq!(dims.get("canon"), Some(&vec!["旧库".to_string()]));
    assert_eq!(dims.get("bulei"), Some(&vec!["目/辑一".to_string()]));
    // the mind map
    let map = store.get(top[1].id).unwrap().unwrap();
    assert_eq!(map.content_type, crate::mindmap::TYPE);
    let v: Value = serde_json::from_str(&map.content).unwrap();
    assert_eq!(v["nodeData"]["topic"], "根");
    let branch = &v["nodeData"]["children"][0];
    assert_eq!((branch["topic"].as_str(), branch["direction"].as_u64(), branch["hyperLink"].as_str()), (Some("枝"), Some(1), Some("http://x.y")));
    assert_eq!(branch["tags"][0], "alias");
    assert_eq!(branch["children"][0]["topic"], "注：说明");
    assert_eq!(branch["children"][1]["topic"], "叶");
    let md = &with_props.iter().find(|(id, _)| *id == map.id).unwrap().1;
    assert_eq!((md.get("canon"), md.get("bulei")), (Some(&vec!["经目对照".to_string()]), Some(&vec!["登噶目錄".to_string()])));
    assert!(!md.contains_key("searchable"));
    assert_eq!(store.get(top[2].id).unwrap().unwrap().content, "正文");
    assert!(Package::open(&dir.join("none.smartlib")).is_err());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn writes_and_reads_a_package() {
    let dir = std::env::temp_dir().join(format!("sl-exchange-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("a.zip");
    let mut w = PackageWriter::create(&path).unwrap();
    let f1 = w.add_doc(&document("甲/乙:丙", "正文 **粗**", "测试库 · 1")).unwrap();
    let f2 = w.add_doc("无标题行的内容").unwrap();
    w.add_file("files/图/a.bin", &[1, 2, 3]).unwrap();
    w.add_file("attachments/0123456789abcdef0123456789abcdef.png", &[9]).unwrap();
    w.add_file("attachments/evil.png", &[9]).unwrap();
    let nodes = vec![json!({
        "title": "甲/乙:丙", "file": f1, "props": { "period": ["唐"], "kind": [], "bogus": ["x"] },
        "children": [ { "title": "子", "file": f2 }, { "title": "夹", "children": [] } ]
    })];
    w.finish(&manifest("测试库", "folder", "C:\\x", "nodes", nodes)).unwrap();

    let mut p = Package::open(&path).unwrap();
    assert_eq!(p.title(), "测试库");
    let store = NotesStore::memory().unwrap();
    let mut got: Vec<(String, Vec<u8>)> = Vec::new();
    let mut with_props: Vec<(i64, Dims)> = Vec::new();
    assert_eq!(
        import_into(&store, &mut p, None, false, &mut |n, b| (got.push((n.to_string(), b)), Ok(())).1, &mut |id, d| with_props.push((id, d.clone())))
            .unwrap(),
        3
    );
    // the node's properties come along (unknown dimensions are dropped; "set to nothing" is kept)
    assert_eq!(with_props.len(), 1);
    assert_eq!(with_props[0].1.get("period"), Some(&vec!["唐".to_string()]));
    assert_eq!(with_props[0].1.get("kind"), Some(&Vec::new()));
    assert!(!with_props[0].1.contains_key("bogus"));
    // only well-formed picture names are handed over
    assert_eq!(got, vec![("0123456789abcdef0123456789abcdef.png".to_string(), vec![9u8])]);
    let top = store.children(None).unwrap();
    assert_eq!(top[0].title, "甲/乙:丙");
    let note = store.get(top[0].id).unwrap().unwrap();
    // the title heading went into the title
    assert!(note.content.starts_with("正文 **粗**") && note.content.contains("来源：测试库"), "{}", note.content);
    assert_eq!(store.children(Some(top[0].id)).unwrap().len(), 2);
    // below a note, with a note for the library around it
    let mut p2 = Package::open(&path).unwrap();
    assert_eq!(import_into(&store, &mut p2, Some(top[0].id), true, &mut |_, _| Ok(()), &mut |_, _| {}).unwrap(), 4);
    let under = store.children(Some(top[0].id)).unwrap();
    assert_eq!(under.last().unwrap().title, "测试库");
    assert_eq!(store.children(Some(under.last().unwrap().id)).unwrap()[0].title, "甲/乙:丙");
    assert!(Package::open(&dir.join("missing.zip")).is_err());
    std::fs::remove_dir_all(&dir).ok();
}

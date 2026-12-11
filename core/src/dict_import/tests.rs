use super::*;

#[test]
fn ripemd128_known_vectors() {
    assert_eq!(hex(&ripemd128(b"")), "cdf26213a150dc3ecb610f18f6b38b46");
    assert_eq!(hex(&ripemd128(b"a")), "86be7afa339d0fc7cfc785e72f578d33");
    assert_eq!(hex(&ripemd128(b"abc")), "c14a12199c66e4ba84636b0f69144c77");
    assert_eq!(
        hex(&ripemd128(b"message digest")),
        "9e327b3d6e523062afc1132d7df9d1b8"
    );
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn key_block_count_from_file_cannot_trigger_a_huge_allocation() {
    assert!(parse_key_blocks(&[0u8; 8], 2.0, 2, u64::MAX).is_err());
}

#[test]
fn mdx_key_derivation_matches_the_sample() {
    assert_eq!(
        hex(&ripemd128(&[
            0xd9, 0x6a, 0x09, 0x04, 0x95, 0x36, 0x00, 0x00
        ])),
        "55aca8912f91e61269148263468ac403"
    );
}

#[test]
fn parses_mdx_header_attributes() {
    let attrs = parse_header_attrs(
        r#"<Dictionary GeneratedByEngineVersion="2.0" Encrypted="2" Encoding="GBK" Title="词典"/>"#,
    );
    assert_eq!(attrs.get("GeneratedByEngineVersion").unwrap(), "2.0");
    assert_eq!(attrs.get("Encoding").unwrap(), "GBK");
    assert_eq!(attrs.get("Title").unwrap(), "词典");
}

#[test]
fn rewrites_image_tags_to_pic_markers() {
    let resources = ResourceIndex {
        reader: None,
        items: vec![
            ResourceItem {
                zip_name: "images/lotus.png".to_string(),
                offset: 0,
                next: 0,
            },
            ResourceItem {
                zip_name: "style.css".to_string(),
                offset: 0,
                next: 0,
            },
        ],
        by_name: HashMap::from([
            ("images/lotus.png".to_string(), 0),
            ("style.css".to_string(), 1),
        ]),
        by_base: HashMap::from([("lotus.png".to_string(), 0), ("style.css".to_string(), 1)]),
    };
    let mut referenced = HashSet::new();
    let text = r#"<p>图</p><img width="10" src="images/lotus.png"><img src="missing.png"><img src="style.css">"#;
    let out = rewrite_images(text, &resources, &mut referenced);
    assert!(out.contains("<PIC>images/lotus.png</PIC>"));
    assert!(out.contains("missing.png"));
    assert!(out.contains(r#"<img src="style.css">"#));
    assert_eq!(referenced.len(), 1);
}

#[test]
fn txt_rule_reads_bracket_entries() {
    let dir = std::env::temp_dir().join(format!("sl_dict_txt_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("小词典.txt");
    fs::write(
        &path,
        "【般若】智慧。\\\\n梵语。\n【菩提】觉。\n没有方括号的行\n",
    )
    .unwrap();
    let (name, entries, skipped) = read_txt(&path).unwrap();
    assert_eq!(name, "小词典");
    assert_eq!(skipped, 1);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].0, "般若");
    assert_eq!(entries[0].1, "智慧。\n梵语。");
    let _ = fs::remove_dir_all(&dir);
}

fn sample(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../samples/dict")
        .join(rel)
}

fn temp_out(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sl_dict_import_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn imports_txt_sample() {
    use crate::dict::{Dictionary, MatchType};
    let out_dir = temp_out("txt");
    let outcomes = import_path(&sample("txt/佛学小词典.txt"), &out_dir).unwrap();
    assert_eq!(outcomes.len(), 1);
    let dict = Dictionary::open(Path::new(&outcomes[0].output)).unwrap();
    let hits = dict.search("般若", MatchType::TitleEquals, 10);
    assert_eq!(hits.len(), 1);
    let detail = dict.read_entry_detail(hits[0].entry_id).unwrap();
    assert!(detail.text.contains("智慧"));
    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn star_dict_base_strips_each_suffix() {
    let base = PathBuf::from("C:/dicts/藏汉大辞典1");
    for suffix in [".ifo", ".idx", ".dict", ".idx.gz", ".dict.dz"] {
        let path = PathBuf::from(format!("{}{}", base.display(), suffix));
        assert_eq!(
            star_dict_base(&path).unwrap(),
            base,
            "suffix {suffix} was stripped wrongly"
        );
    }
}

#[test]
fn imports_stardict_from_any_of_its_files() {
    use crate::dict::{Dictionary, MatchType};
    for file in ["stardict/测试星译.idx", "stardict/测试星译.dict"] {
        let out_dir = temp_out("stardict-any");
        let outcomes = import_path(&sample(file), &out_dir).unwrap();
        assert_eq!(outcomes.len(), 1, "{file}");
        let dict = Dictionary::open(Path::new(&outcomes[0].output)).unwrap();
        assert_eq!(dict.search("般若", MatchType::TitleEquals, 10).len(), 1);
        let _ = fs::remove_dir_all(&out_dir);
    }
}

#[test]
fn imports_a_directory_with_gzipped_idx() {
    use crate::dict::{Dictionary, MatchType};
    use flate2::write::GzEncoder;
    let src_dir = temp_out("stardict-gz-src");
    fs::copy(
        sample("stardict/测试星译.dict"),
        src_dir.join("gz词典.dict"),
    )
    .unwrap();
    let idx = fs::read(sample("stardict/测试星译.idx")).unwrap();
    let file = File::create(src_dir.join("gz词典.idx.gz")).unwrap();
    let mut encoder = GzEncoder::new(file, flate2::Compression::default());
    encoder.write_all(&idx).unwrap();
    encoder.finish().unwrap();

    let out_dir = temp_out("stardict-gz");
    let outcomes = import_path(&src_dir, &out_dir).unwrap();
    assert_eq!(outcomes.len(), 1, "only .idx.gz should be the source");
    let dict = Dictionary::open(Path::new(&outcomes[0].output)).unwrap();
    assert_eq!(dict.search("般若", MatchType::TitleEquals, 10).len(), 1);
    let _ = fs::remove_dir_all(&src_dir);
    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn imports_stardict_sample() {
    use crate::dict::{Dictionary, MatchType};
    let out_dir = temp_out("stardict");
    let outcomes = import_path(&sample("stardict/测试星译.ifo"), &out_dir).unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].name, "测试星译词典");
    let dict = Dictionary::open(Path::new(&outcomes[0].output)).unwrap();
    let hits = dict.search("般若", MatchType::TitleEquals, 10);
    assert_eq!(hits.len(), 1);
    assert!(dict
        .read_entry_detail(hits[0].entry_id)
        .unwrap()
        .text
        .contains("智慧"));
    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn reads_mdx_sample_keys() {
    let path = sample("mdx/测试词典.mdx");
    let data = fs::read(&path).unwrap();
    let hs = be_u32(&data, 0).unwrap() as usize;
    let header = String::from_utf16_lossy(
        &data[4..4 + hs]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect::<Vec<_>>(),
    );
    let attrs = parse_header_attrs(&header);
    assert_eq!(attrs.get("Encrypted").map(String::as_str), Some("2"));
    let mut file = MdxFile::open(&path).unwrap();
    let entries = file.entries().unwrap();
    assert_eq!(entries.len(), 4);
    assert_eq!(entries[0].key, "般若");
}

#[test]
fn decrypts_sample_key_info() {
    let data = fs::read(sample("mdx/测试词典.mdx")).unwrap();
    let hs = be_u32(&data, 0).unwrap() as usize;
    let pos = 4 + hs + 4;
    let info_size = be_u64(&data, pos + 24).unwrap() as usize;
    let info = &data[pos + 44..pos + 44 + info_size];
    let dec = mdx_decrypt(info).unwrap();
    assert_eq!(&dec[8..10], &[0x78, 0x9c]);
    assert!(decompress_block(&dec).is_ok());
}

#[test]
fn imports_encrypted_mdx_with_resources_and_redirect() {
    use crate::dict::{Dictionary, MatchType};
    let out_dir = temp_out("mdx");
    let outcomes = import_path(&sample("mdx/测试词典.mdx"), &out_dir).unwrap();
    assert_eq!(outcomes.len(), 1);
    assert!(
        outcomes[0].has_extra,
        "the MDD image should be in .words_extra"
    );
    let dict = Dictionary::open(Path::new(&outcomes[0].output)).unwrap();
    let hits = dict.search("般若", MatchType::TitleEquals, 10);
    assert_eq!(hits.len(), 1);
    let detail = dict.read_entry_detail(hits[0].entry_id).unwrap();
    assert!(detail.html.contains("data:image/png;base64,"));
    // Verify the extracted image bytes in .words_extra actually come from the .mdd
    // (valid PNG header) rather than from the .mdx text database.
    let extra_path = Path::new(&outcomes[0].output).with_extension("words_extra");
    let mut archive = zip::ZipArchive::new(File::open(&extra_path).unwrap()).unwrap();
    assert_eq!(archive.len(), 1);
    let mut img_bytes = Vec::new();
    archive.by_index(0).unwrap().read_to_end(&mut img_bytes).unwrap();
    assert!(
        img_bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "extracted MDD resource should be a valid PNG, got {:?}",
        &img_bytes[..img_bytes.len().min(16)]
    );
    // 智慧 is an @@@LINK= redirect, so its body is 般若's
    let redirect = dict.search("智慧", MatchType::TitleEquals, 10);
    assert_eq!(redirect.len(), 1);
    let detail = dict.read_entry_detail(redirect[0].entry_id).unwrap();
    assert!(detail.text.contains("prajñā"));
    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn imports_a_directory_and_skips_companion_files() {
    let out_dir = temp_out("dir");
    let outcomes = import_path(&sample(""), &out_dir).unwrap();
    // TXT, one StarDict (not the .idx/.dict twice), one MDX (not the MDD)
    assert_eq!(outcomes.len(), 3);
    let names: Vec<&str> = outcomes.iter().map(|o| o.name.as_str()).collect();
    assert!(names.contains(&"测试词典"));
    assert!(names.contains(&"测试星译词典"));
    assert!(names.contains(&"佛学小词典"));
    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn failed_extra_commit_restores_previous_words_intact() {
    let out_dir = temp_out("atomic-words");
    let first = import_path(&sample("mdx/测试词典.mdx"), &out_dir).unwrap();
    let words_path = PathBuf::from(&first[0].output);
    let extra_path = words_path.with_extension("words_extra");
    assert!(words_path.is_file());
    assert!(extra_path.is_file());
    let orig_bytes = fs::read(&words_path).unwrap();

    // Replace `.words_extra` with a directory so `fs::remove_file(&extra_path)` fails
    // deterministically on Windows, Linux, and macOS during the second import.
    fs::remove_file(&extra_path).unwrap();
    fs::create_dir_all(extra_path.join("blocker")).unwrap();

    let txt = out_dir.join(format!("{}.txt", first[0].name));
    // Use valid `【词条】释义` TXT format so parsing & build_words succeed and
    // the failure occurs specifically during `commit_extra`.
    fs::write(&txt, "【新词】新释义\n").unwrap();
    let err = import_path(&txt, &out_dir)
        .expect_err("import must fail when .words_extra cannot be committed");
    assert!(
        err.contains("清理旧图片资源失败") || err.contains("保存图片资源失败"),
        "expected extra commit error, got: {err}"
    );
    assert_eq!(
        fs::read(&words_path).unwrap(),
        orig_bytes,
        "previous .words must be restored intact when .words_extra commit fails"
    );
    let _ = fs::remove_dir_all(&out_dir);
}

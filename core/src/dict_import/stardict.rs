//! StarDict reading.

use super::*;

pub(super) fn read_stardict(path: &Path, warnings: &mut Vec<String>) -> Result<StarDictDict, String> {
    let base = star_dict_base(path)?;
    let (ifo, idx, dict) = locate_stardict(&base).ok_or_else(|| {
        format!(
            "StarDict 文件不完整，需要 .idx 和 .dict：{}",
            path.display()
        )
    })?;
    let mut name = file_stem(path).unwrap_or_else(|| "未命名词典".to_string());
    let mut sametypesequence: Option<Vec<u8>> = None;
    let mut offset_bits = 32u32;
    if let Some(ifo) = &ifo {
        let text = read_text_file(ifo)?;
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key.trim() {
                "bookname" => {
                    let v = value.trim();
                    if !v.is_empty() {
                        name = v.to_string();
                    }
                }
                "sametypesequence" => {
                    let bytes = value.trim().as_bytes();
                    if !bytes.is_empty() {
                        sametypesequence = Some(bytes.to_vec());
                    }
                }
                "idxoffsetbits" => {
                    if let Ok(v) = value.trim().parse::<u32>() {
                        offset_bits = v;
                    }
                }
                _ => {}
            }
        }
    }
    let idx_bytes = read_maybe_gz(&idx)?;
    let dict_bytes = read_maybe_gz(&dict)?;
    let offset_len = if offset_bits == 64 { 8 } else { 4 };
    let mut entries = Vec::new();
    let mut resources = Vec::new();
    let mut skipped = 0usize;
    let mut pos = 0usize;
    let mut entry_no = 0usize;
    while pos < idx_bytes.len() {
        let Some(z) = idx_bytes[pos..].iter().position(|&b| b == 0) else {
            break;
        };
        let word = &idx_bytes[pos..pos + z];
        pos += z + 1;
        if pos + offset_len + 4 > idx_bytes.len() {
            warnings.push("StarDict 索引在末尾被截断".to_string());
            break;
        }
        let offset = if offset_len == 8 {
            u64::from_be_bytes(idx_bytes[pos..pos + 8].try_into().unwrap())
        } else {
            u32::from_be_bytes(idx_bytes[pos..pos + 4].try_into().unwrap()) as u64
        };
        pos += offset_len;
        let size = u32::from_be_bytes(idx_bytes[pos..pos + 4].try_into().unwrap()) as u64;
        pos += 4;
        let start = offset as usize;
        let end = start.saturating_add(size as usize);
        if end > dict_bytes.len() {
            warnings.push(format!(
                "StarDict 词条数据越界，已跳过：{}",
                String::from_utf8_lossy(word)
            ));
            skipped += 1;
            continue;
        }
        let title = clean_title(&String::from_utf8_lossy(word));
        if title.is_empty() {
            skipped += 1;
            continue;
        }
        let data = &dict_bytes[start..end];
        let (content, mut res) = decode_stardict_data(data, sametypesequence.as_deref(), entry_no)?;
        resources.append(&mut res);
        entry_no += 1;
        if content.trim().is_empty() {
            skipped += 1;
            continue;
        }
        entries.push((title, content));
    }
    Ok((name, entries, resources, skipped))
}

pub(super) fn star_dict_base(path: &Path) -> Result<PathBuf, String> {
    let original = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lower = original.to_ascii_lowercase();
    // longest suffixes first; each branch must strip the whole suffix
    // (.idx is four characters, .dict is five)
    for suffix in [".dict.dz", ".idx.gz", ".dict", ".idx", ".ifo"] {
        if lower.ends_with(suffix) {
            let stem = original[..original.len() - suffix.len()].to_string();
            return Ok(path.with_file_name(stem));
        }
    }
    let stem =
        file_stem(path).ok_or_else(|| format!("无法识别 StarDict 文件名：{}", path.display()))?;
    Ok(path.with_file_name(stem))
}

pub(super) fn locate_stardict(base: &Path) -> Option<(Option<PathBuf>, PathBuf, PathBuf)> {
    let parent = base.parent()?;
    let stem = base.file_name()?.to_string_lossy().into_owned();
    let wanted = |ext: &str| parent.join(format!("{stem}{ext}"));
    let exists_ci = |p: &Path| {
        if p.is_file() {
            return Some(p.to_path_buf());
        }
        let target = p.file_name()?.to_string_lossy().to_ascii_lowercase();
        for entry in fs::read_dir(parent).ok()?.flatten() {
            if entry.file_name().to_string_lossy().to_ascii_lowercase() == target {
                return Some(entry.path());
            }
        }
        None
    };
    let ifo = exists_ci(&wanted(".ifo"));
    let idx = exists_ci(&wanted(".idx")).or_else(|| exists_ci(&wanted(".idx.gz")))?;
    let dict = exists_ci(&wanted(".dict")).or_else(|| exists_ci(&wanted(".dict.dz")))?;
    Some((ifo, idx, dict))
}

pub(super) fn read_maybe_gz(path: &Path) -> Result<Vec<u8>, String> {
    const MAX_DICT_FILE_BYTES: u64 = 512 * 1024 * 1024;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if name.ends_with(".gz") || name.ends_with(".dz") {
        let file =
            File::open(path).map_err(|e| format!("打开压缩词典失败 {}: {e}", path.display()))?;
        let mut decoder = GzDecoder::new(file);
        let mut out = Vec::new();
        std::io::Read::by_ref(&mut decoder)
            .take(MAX_DICT_FILE_BYTES + 1)
            .read_to_end(&mut out)
            .map_err(|e| format!("解压词典失败 {}: {e}", path.display()))?;
        if out.len() as u64 > MAX_DICT_FILE_BYTES {
            return Err(format!("解压后的词典超过大小上限：{}", path.display()));
        }
        Ok(out)
    } else {
        let len = fs::metadata(path)
            .map_err(|e| format!("读取词典失败 {}: {e}", path.display()))?
            .len();
        if len > MAX_DICT_FILE_BYTES {
            return Err(format!("词典文件超过大小上限：{}", path.display()));
        }
        fs::read(path).map_err(|e| format!("读取词典失败 {}: {e}", path.display()))
    }
}

pub(super) fn decode_stardict_data(data: &[u8], sametype: Option<&[u8]>, entry_no: usize) -> Result<DecodedEntry, String> {
    let mut text = String::new();
    let mut resources = Vec::new();
    if let Some(types) = sametype {
        let mut pos = 0usize;
        for (i, &ty) in types.iter().enumerate() {
            let last = i + 1 == types.len();
            let part = if last {
                let p = &data[pos.min(data.len())..];
                pos = data.len();
                p
            } else {
                if pos + 4 > data.len() {
                    break;
                }
                let len = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
                pos += 4;
                let end = (pos + len).min(data.len());
                let p = &data[pos..end];
                pos = end;
                p
            };
            append_stardict_part(ty, part, entry_no, i, &mut text, &mut resources)?;
        }
    } else {
        // each section starts with a type byte; text sections are NUL
        // terminated, binary sections carry a 4-byte length
        let mut pos = 0usize;
        let mut seq = 0usize;
        while pos < data.len() {
            let ty = data[pos];
            pos += 1;
            let part;
            if is_stardict_text_type(ty) {
                let Some(z) = data[pos..].iter().position(|&b| b == 0) else {
                    part = &data[pos..];
                    append_stardict_part(ty, part, entry_no, seq, &mut text, &mut resources)?;
                    break;
                };
                part = &data[pos..pos + z];
                pos += z + 1;
            } else {
                if pos + 4 > data.len() {
                    break;
                }
                let len = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
                pos += 4;
                let end = (pos + len).min(data.len());
                part = &data[pos..end];
                pos = end;
            }
            append_stardict_part(ty, part, entry_no, seq, &mut text, &mut resources)?;
            seq += 1;
        }
        if text.is_empty() && !data.is_empty() {
            // unknown layout: keep the raw text rather than losing the entry
            text = String::from_utf8_lossy(data).into_owned();
        }
    }
    Ok((text.trim().to_string(), resources))
}

pub(super) fn is_stardict_text_type(ty: u8) -> bool {
    matches!(
        ty,
        b'm' | b'l' | b'h' | b'x' | b't' | b'y' | b'k' | b'w' | b'n' | b'r'
    )
}

pub(super) fn append_stardict_part(
    ty: u8,
    part: &[u8],
    entry_no: usize,
    seq: usize,
    text: &mut String,
    resources: &mut Vec<(String, Vec<u8>)>,
) -> Result<(), String> {
    match ty {
        b'm' | b'l' | b't' | b'y' | b'n' | b'r' => {
            let s = String::from_utf8_lossy(part);
            if !text.is_empty() && !s.trim().is_empty() {
                text.push('\n');
            }
            text.push_str(&s);
        }
        b'h' | b'k' | b'w' => {
            let s = String::from_utf8_lossy(part);
            if !text.is_empty() && !s.trim().is_empty() {
                text.push('\n');
            }
            text.push_str(&clean_markup(&s));
        }
        b'x' => {
            let s = String::from_utf8_lossy(part);
            if !text.is_empty() && !s.trim().is_empty() {
                text.push('\n');
            }
            text.push_str(&markup_to_text(&s));
        }
        b'g' | b'P' => {
            if let Some((name, data)) = image_resource(part, entry_no, seq) {
                text.push_str(&format!("<PIC>{name}</PIC>"));
                resources.push((name, data));
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn image_resource(data: &[u8], entry_no: usize, seq: usize) -> Option<(String, Vec<u8>)> {
    if data.is_empty() {
        return None;
    }
    let ext = if data.starts_with(&[0x89, b'P', b'N', b'G']) {
        "png"
    } else if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "jpg"
    } else if data.starts_with(b"GIF8") {
        "gif"
    } else if data.starts_with(b"BM") {
        "bmp"
    } else {
        return None;
    };
    let name = format!("stardict/{entry_no:06}_{seq}.{ext}");
    Some((name, data.to_vec()))
}

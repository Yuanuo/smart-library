//! MDict (.mdx/.mdd) reading and markup cleanup.

use super::*;

pub(super) struct MdxFile {
    pub(super) data: Mmap,
    pub(super) number_width: usize,
    pub(super) encoding: &'static Encoding,
    pub(super) delimiter_width: usize,
    pub(super) key_sensitive: bool,
    pub(super) key_blocks: Vec<KeyBlockInfo>,
    pub(super) key_block_start: usize,
    pub(super) record_blocks: Vec<RecordBlockInfo>,
    pub(super) record_data_start: usize,
    pub(super) total_record_len: u64,
    pub(super) cache_index: Option<usize>,
    pub(super) cache: Vec<u8>,
}

pub(super) struct KeyBlockInfo {
    pub(super) num_entries: u64,
    pub(super) comp_size: u64,
    pub(super) decomp_size: u64,
    pub(super) comp_acc: u64,
}

pub(super) struct RecordBlockInfo {
    pub(super) comp_size: u64,
    pub(super) decomp_size: u64,
    pub(super) comp_acc: u64,
    pub(super) decomp_acc: u64,
}

pub(super) struct MdxEntry {
    pub(super) key: String,
    pub(super) offset: u64,
    pub(super) next: u64,
}

pub(super) fn parse_key_blocks(
    data: &[u8],
    version: f32,
    delimiter_width: usize,
    count: u64,
) -> Result<(Vec<KeyBlockInfo>, usize), String> {
    // `count` comes from the file; reserve only a small initial batch so a
    // bogus value cannot ask for gigabytes before the first bounds check.
    let mut blocks = Vec::with_capacity(count.min(1024) as usize);
    let mut p = 0usize;
    let mut comp_acc = 0u64;
    for _ in 0..count {
        let (num_entries, comp_size, decomp_size) = if version >= 2.0 {
            let n = be_u64(data, p)?;
            p += 8;
            let hlen = be_u16(data, p)? as usize;
            p += 2;
            p += hlen * delimiter_width + delimiter_width;
            let tlen = be_u16(data, p)? as usize;
            p += 2;
            p += tlen * delimiter_width + delimiter_width;
            let c = be_u64(data, p)?;
            p += 8;
            let d = be_u64(data, p)?;
            p += 8;
            (n, c, d)
        } else {
            let n = be_u32(data, p)? as u64;
            p += 4;
            let hlen = data.get(p).copied().unwrap_or(0) as usize;
            p += 1 + hlen;
            let tlen = data.get(p).copied().unwrap_or(0) as usize;
            p += 1 + tlen;
            let c = be_u32(data, p)? as u64;
            p += 4;
            let d = be_u32(data, p)? as u64;
            p += 4;
            (n, c, d)
        };
        if p > data.len() {
            return Err("MDX 键块信息越界".to_string());
        }
        blocks.push(KeyBlockInfo {
            num_entries,
            comp_size,
            decomp_size,
            comp_acc,
        });
        comp_acc = comp_acc
            .checked_add(comp_size)
            .ok_or_else(|| "MDX 键块信息越界".to_string())?;
    }
    Ok((blocks, p))
}

/// A key block info parse is accepted when nothing but zero padding follows.
pub(super) fn consumes_all(data: &[u8], consumed: usize) -> bool {
    consumed <= data.len() && data[consumed..].iter().all(|&b| b == 0)
}

impl MdxFile {
    pub(super) fn open(path: &Path) -> Result<Self, String> {
        let file =
            File::open(path).map_err(|e| format!("打开 MDX 失败 {}: {e}", path.display()))?;
        // Safety: dictionary files are read-only immutable binary databases.
        let mmap = unsafe {
            Mmap::map(&file).map_err(|e| format!("映射 MDX 失败 {}: {e}", path.display()))?
        };
        if mmap.len() < 8 {
            return Err("MDX 文件过短".to_string());
        }
        let header_size = be_u32(&mmap, 0)? as usize;
        if header_size == 0 || 4 + header_size + 4 > mmap.len() {
            return Err("MDX 文件头长度无效".to_string());
        }
        let header_bytes = &mmap[4..4 + header_size];
        let header = String::from_utf16_lossy(
            &header_bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect::<Vec<_>>(),
        );
        let attrs = parse_header_attrs(&header);
        let version: f32 = attrs
            .get("GeneratedByEngineVersion")
            .and_then(|v| v.parse().ok())
            .unwrap_or(2.0);
        let encrypted: u8 = match attrs.get("Encrypted").map(|s| s.trim()) {
            Some("Yes") => 1,
            Some(v) => v.parse().unwrap_or(0),
            None => 0,
        };
        if encrypted & 1 != 0 {
            return Err("这个 MDX 的词条块已加密（Encrypted=1），暂不支持".to_string());
        }
        let mut encoding = match attrs
            .get("Encoding")
            .map(|s| s.trim().to_ascii_uppercase())
            .unwrap_or_else(|| "UTF-8".to_string())
            .as_str()
        {
            "GBK" | "GB2312" | "GB18030" => GB18030,
            "UTF-16" | "UTF-16LE" => UTF_16LE,
            "UTF-16BE" => UTF_16BE,
            other => Encoding::for_label(other.as_bytes()).unwrap_or(UTF_8),
        };
        let mut delimiter_width = if encoding == UTF_16LE || encoding == UTF_16BE {
            2
        } else {
            1
        };
        let key_sensitive = attrs
            .get("KeyCaseSensitive")
            .map(|v| v.eq_ignore_ascii_case("yes"))
            .unwrap_or(false);
        let number_width = if version < 2.0 { 4 } else { 8 };
        let mut pos = 4 + header_size + 4;
        let read_number = |data: &[u8], pos: &mut usize| -> Result<u64, String> {
            let v = if number_width == 4 {
                be_u32(data, *pos)? as u64
            } else {
                be_u64(data, *pos)?
            };
            *pos += number_width;
            Ok(v)
        };
        let num_key_blocks = read_number(&mmap, &mut pos)?;
        let _num_entries = read_number(&mmap, &mut pos)?;
        let key_info_decomp = if version >= 2.0 {
            read_number(&mmap, &mut pos)?
        } else {
            0
        };
        let key_info_size = usize::try_from(read_number(&mmap, &mut pos)?)
            .map_err(|_| "MDX 分区偏移越界".to_string())?;
        let key_block_size = usize::try_from(read_number(&mmap, &mut pos)?)
            .map_err(|_| "MDX 分区偏移越界".to_string())?;
        if version >= 2.0 {
            pos += 4; // adler32 of the five numbers
        }
        let key_info_start = pos;
        let key_block_start = key_info_start
            .checked_add(key_info_size)
            .ok_or_else(|| "MDX 分区偏移越界".to_string())?;
        let record_block_start = key_block_start
            .checked_add(key_block_size)
            .ok_or_else(|| "MDX 分区偏移越界".to_string())?;
        if record_block_start > mmap.len() {
            return Err("MDX 分区偏移越界".to_string());
        }
        let key_info_raw = &mmap[key_info_start..key_block_start];
        let key_info = if encrypted & 2 != 0 {
            mdx_decrypt(key_info_raw)?
        } else {
            key_info_raw.to_vec()
        };
        let key_info_data = if version >= 2.0 {
            let decomp = decompress_block(&key_info)?;
            let _ = key_info_decomp; // writers disagree about this count; parsing decides
            decomp
        } else {
            key_info
        };
        // MDD files often leave Encoding empty but still store their key block
        // info and keys as UTF-16LE. Try the header's width first, then the
        // other one, and accept the parse that consumes the whole block.
        let (key_blocks, _) =
            match parse_key_blocks(&key_info_data, version, delimiter_width, num_key_blocks) {
                Ok((blocks, consumed)) if consumes_all(&key_info_data, consumed) => {
                    (blocks, delimiter_width)
                }
                first => {
                    let other = if delimiter_width == 1 { 2 } else { 1 };
                    match parse_key_blocks(&key_info_data, version, other, num_key_blocks) {
                        Ok((blocks, consumed)) if consumes_all(&key_info_data, consumed) => {
                            delimiter_width = other;
                            encoding = if other == 2 { UTF_16LE } else { UTF_8 };
                            (blocks, other)
                        }
                        _ => {
                            return Err(first
                                .err()
                                .unwrap_or_else(|| "MDX 键块信息无法解析".to_string()))
                        }
                    }
                }
            };
        let mut record_blocks = Vec::new();
        let mut record_pos = record_block_start;
        let num_record_blocks = read_number(&mmap, &mut record_pos)?;
        let _record_entries = read_number(&mmap, &mut record_pos)?;
        let record_info_size = usize::try_from(read_number(&mmap, &mut record_pos)?)
            .map_err(|_| "MDX 词条数据偏移越界".to_string())?;
        let _record_block_size = read_number(&mmap, &mut record_pos)?;
        let record_info_start = record_pos;
        let record_data_start = record_info_start
            .checked_add(record_info_size)
            .ok_or_else(|| "MDX 词条数据偏移越界".to_string())?;
        let mut comp_acc = 0u64;
        let mut decomp_acc = 0u64;
        let mut rp = record_info_start;
        for _ in 0..num_record_blocks {
            let c = read_number(&mmap, &mut rp)?;
            let d = read_number(&mmap, &mut rp)?;
            record_blocks.push(RecordBlockInfo {
                comp_size: c,
                decomp_size: d,
                comp_acc,
                decomp_acc,
            });
            comp_acc = comp_acc
                .checked_add(c)
                .ok_or_else(|| "MDX 词条数据偏移越界".to_string())?;
            decomp_acc = decomp_acc
                .checked_add(d)
                .ok_or_else(|| "MDX 词条数据偏移越界".to_string())?;
        }
        if record_data_start > mmap.len() {
            return Err("MDX 词条数据偏移越界".to_string());
        }
        Ok(Self {
            data: mmap,
            number_width,
            encoding,
            delimiter_width,
            key_sensitive,
            key_blocks,
            key_block_start,
            record_blocks,
            record_data_start,
            total_record_len: decomp_acc,
            cache_index: None,
            cache: Vec::new(),
        })
    }

    pub(super) fn entries(&mut self) -> Result<Vec<MdxEntry>, String> {
        let mut all = Vec::new();
        for i in 0..self.key_blocks.len() {
            let (keys, offsets) = self.read_key_block(i)?;
            for (key, offset) in keys.into_iter().zip(offsets) {
                all.push(MdxEntry {
                    key,
                    offset,
                    next: 0,
                });
            }
        }
        for i in 0..all.len() {
            all[i].next = if i + 1 < all.len() {
                all[i + 1].offset
            } else {
                self.total_record_len
            };
        }
        Ok(all)
    }

    pub(super) fn read_key_block(&self, block: usize) -> Result<(Vec<String>, Vec<u64>), String> {
        let info = self
            .key_blocks
            .get(block)
            .ok_or_else(|| "MDX 键块索引越界".to_string())?;
        let start = self
            .key_block_start
            .checked_add(usize::try_from(info.comp_acc).map_err(|_| "MDX 键块越界".to_string())?)
            .ok_or_else(|| "MDX 键块越界".to_string())?;
        let end = start
            .checked_add(usize::try_from(info.comp_size).map_err(|_| "MDX 键块越界".to_string())?)
            .ok_or_else(|| "MDX 键块越界".to_string())?;
        if end > self.data.len() {
            return Err("MDX 键块越界".to_string());
        }
        let raw = decompress_block(&self.data[start..end])?;
        if info.decomp_size != 0 && raw.len() as u64 != info.decomp_size {
            // tolerate it; the record count below stops the loop
        }
        let reserved = info.num_entries.min(4096) as usize;
        let mut keys = Vec::with_capacity(reserved);
        let mut offsets = Vec::with_capacity(reserved);
        let mut p = 0usize;
        for _ in 0..info.num_entries {
            let offset = if self.number_width == 4 {
                be_u32(&raw, p)? as u64
            } else {
                be_u64(&raw, p)?
            };
            p += self.number_width;
            if p > raw.len() {
                break;
            }
            let key_end = if self.delimiter_width == 2 {
                let mut q = p;
                while q + 2 <= raw.len() {
                    if raw[q] == 0 && raw[q + 1] == 0 {
                        break;
                    }
                    q += 2;
                }
                q
            } else {
                raw[p..]
                    .iter()
                    .position(|&b| b == 0)
                    .map(|q| p + q)
                    .unwrap_or(raw.len())
            };
            let key = self.encoding.decode(&raw[p..key_end]).0.into_owned();
            p = (key_end + self.delimiter_width).min(raw.len());
            offsets.push(offset);
            keys.push(key);
        }
        Ok((keys, offsets))
    }

    pub(super) fn ensure_record_block(&mut self, block: usize) -> Result<&[u8], String> {
        if self.cache_index != Some(block) {
            let info = self
                .record_blocks
                .get(block)
                .ok_or_else(|| "MDX 词条块索引越界".to_string())?;
            let start = self
                .record_data_start
                .checked_add(usize::try_from(info.comp_acc).map_err(|_| "MDX 词条块越界".to_string())?)
                .ok_or_else(|| "MDX 词条块越界".to_string())?;
            let end = start
                .checked_add(usize::try_from(info.comp_size).map_err(|_| "MDX 词条块越界".to_string())?)
                .ok_or_else(|| "MDX 词条块越界".to_string())?;
            if end > self.data.len() {
                return Err("MDX 词条块越界".to_string());
            }
            self.cache = decompress_block(&self.data[start..end])?;
            self.cache_index = Some(block);
        }
        Ok(&self.cache)
    }

    pub(super) fn read_range(&mut self, start: u64, end: u64) -> Result<Vec<u8>, String> {
        let mut out = Vec::with_capacity((end.saturating_sub(start)).min(1 << 20) as usize);
        let mut pos = start;
        while pos < end {
            let block = self
                .record_blocks
                .partition_point(|b| b.decomp_acc + b.decomp_size <= pos);
            if block >= self.record_blocks.len() {
                break;
            }
            let info = &self.record_blocks[block];
            let block_start = info.decomp_acc;
            let block_end = info.decomp_acc + info.decomp_size;
            let take_end = end.min(block_end);
            {
                let bytes = self.ensure_record_block(block)?;
                let from = (pos - block_start) as usize;
                let to = (take_end - block_start) as usize;
                if from < bytes.len() {
                    out.extend_from_slice(&bytes[from..to.min(bytes.len())]);
                }
            }
            if take_end <= pos {
                break;
            }
            pos = take_end;
        }
        Ok(out)
    }

    pub(super) fn content(
        &mut self,
        entries: &[MdxEntry],
        index_map: &HashMap<String, usize>,
        index: usize,
    ) -> Result<String, String> {
        let mut current = index;
        for _ in 0..8 {
            let e = entries
                .get(current)
                .ok_or_else(|| "MDX 词条索引越界".to_string())?;
            let raw = self.read_range(e.offset, e.next)?;
            let text = self.encoding.decode(trim_nuls(&raw)).0.into_owned();
            let trimmed = text.trim_start();
            if let Some(target) = trimmed.strip_prefix("@@@LINK=") {
                let target = target.trim().trim_end_matches('\0');
                let next = index_map
                    .get(target)
                    .or_else(|| {
                        if self.key_sensitive {
                            None
                        } else {
                            index_map.get(&target.to_lowercase())
                        }
                    })
                    .copied();
                let Some(next) = next else {
                    return Ok(String::new());
                };
                if next == current {
                    return Ok(String::new());
                }
                current = next;
                continue;
            }
            return Ok(text);
        }
        Ok(String::new())
    }
}

pub(super) fn read_mdx(path: &Path) -> Result<MdxDict, String> {
    let mut reader = MdxFile::open(path)?;
    let entries = reader.entries()?;
    let mut index_map: HashMap<String, usize> = HashMap::with_capacity(entries.len() * 2);
    for (i, e) in entries.iter().enumerate() {
        index_map.entry(e.key.clone()).or_insert(i);
        if !reader.key_sensitive {
            index_map.entry(e.key.to_lowercase()).or_insert(i);
        }
    }
    let mut warnings = Vec::new();
    let name = file_stem(path).unwrap_or_else(|| "未命名词典".to_string());
    let mdd = companion_path(path, "mdd");
    let mut resources = if let Some(mdd_path) = &mdd {
        match ResourceIndex::open(mdd_path) {
            Ok(r) => Some(r),
            Err(e) => {
                warnings.push(format!("没有读取 MDD 图片：{e}"));
                None
            }
        }
    } else {
        None
    };
    let mut referenced: HashSet<usize> = HashSet::new();
    let mut out_entries = Vec::new();
    let mut skipped = 0usize;
    for i in 0..entries.len() {
        let title = clean_mdx_title(&entries[i].key);
        if title.is_empty() {
            skipped += 1;
            continue;
        }
        let raw = reader.content(&entries, &index_map, i)?;
        let mut content = clean_mdx_content(&raw);
        if let Some(res) = &resources {
            content = rewrite_images(&content, res, &mut referenced);
        }
        content = clean_mdx_content(&content);
        if content.trim().is_empty() {
            skipped += 1;
            continue;
        }
        out_entries.push((title, content));
    }
    let mut files = Vec::new();
    if let Some(res) = &mut resources {
        if let Some(mdd_reader) = res.reader.as_mut() {
            let mut picked: Vec<usize> = referenced.into_iter().collect();
            picked.sort_unstable();
            for idx in picked {
                let item = &res.items[idx];
                match mdd_reader.read_range(item.offset, item.next) {
                    Ok(bytes) if !bytes.is_empty() => files.push((item.zip_name.clone(), bytes)),
                    Ok(_) => {}
                    Err(e) => warnings.push(format!("读取图片失败 {}: {e}", item.zip_name)),
                }
            }
        }
    }
    Ok((name, out_entries, files, warnings, skipped))
}

pub(super) fn clean_mdx_title(raw: &str) -> String {
    let mut title = raw.trim().to_string();
    title = title.replace(['\u{FEFF}', '\u{0090}'], "");
    for ch in ['[', ']', '【', '】', '“', '”', '"', '\'', '‘', '’'] {
        title = title.replace(ch, "");
    }
    title = clean_title(&title);
    if title.starts_with(':') {
        return String::new();
    }
    title
}

pub(super) fn clean_mdx_content(raw: &str) -> String {
    let text = trim_nuls(raw.as_bytes());
    let text = String::from_utf8_lossy(text);
    remove_markup_blocks(&text, "script")
        .pipe(|s| remove_markup_blocks(&s, "style"))
        .pipe(|s| remove_void_tags(&s, "link"))
        .trim()
        .to_string()
}

pub(super) trait Pipe: Sized {
    fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
        f(self)
    }
}
impl<T> Pipe for T {}

pub(super) fn trim_nuls(mut bytes: &[u8]) -> &[u8] {
    while bytes.last() == Some(&0) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

pub(super) struct ResourceIndex {
    pub(super) reader: Option<MdxFile>,
    pub(super) items: Vec<ResourceItem>,
    pub(super) by_name: HashMap<String, usize>,
    pub(super) by_base: HashMap<String, usize>,
}

pub(super) struct ResourceItem {
    pub(super) zip_name: String,
    pub(super) offset: u64,
    pub(super) next: u64,
}

impl ResourceIndex {
    pub(super) fn open(path: &Path) -> Result<Self, String> {
        let mut reader = MdxFile::open(path)?;
        let entries = reader.entries()?;
        let mut items = Vec::new();
        let mut by_name = HashMap::new();
        let mut by_base: HashMap<String, Option<usize>> = HashMap::new();
        for e in entries {
            let Some(zip_name) = normalize_resource_name(&e.key) else {
                continue;
            };
            let key = zip_name.to_lowercase();
            if by_name.contains_key(&key) {
                continue;
            }
            let idx = items.len();
            let base = key.rsplit('/').next().unwrap_or(&key).to_string();
            by_name.insert(key, idx);
            by_base
                .entry(base)
                .and_modify(|v| *v = None)
                .or_insert(Some(idx));
            items.push(ResourceItem {
                zip_name,
                offset: e.offset,
                next: e.next,
            });
        }
        Ok(Self {
            reader: Some(reader),
            items,
            by_name,
            by_base: by_base
                .into_iter()
                .filter_map(|(k, v)| v.map(|i| (k, i)))
                .collect(),
        })
    }

    pub(super) fn lookup(&self, src: &str) -> Option<usize> {
        let src = src.trim();
        if src.is_empty() || src.to_ascii_lowercase().starts_with("data:") {
            return None;
        }
        let src = src.strip_prefix("file://").unwrap_or(src);
        let file = src.split(['?', '#']).next().unwrap_or(src);
        let normalized = normalize_resource_name(file)?;
        let key = normalized.to_lowercase();
        if let Some(i) = self.by_name.get(&key) {
            return Some(*i);
        }
        let base = key.rsplit('/').next().unwrap_or(&key);
        self.by_base.get(base).copied()
    }
}

pub(super) fn normalize_resource_name(raw: &str) -> Option<String> {
    let mut s = percent_decode(raw.trim());
    s = s.replace('\\', "/");
    s = s.strip_prefix("file://").unwrap_or(&s).to_string();
    // the name ends up inside <PIC>…</PIC>, so it must not contain markup
    s = s
        .chars()
        .map(|c| {
            if c == '<' || c == '>' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    while let Some(rest) = s.strip_prefix('/') {
        s = rest.to_string();
    }
    let parts: Vec<&str> = s
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

pub(super) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(a), Some(b)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(a * 16 + b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(super) fn rewrite_images(
    content: &str,
    resources: &ResourceIndex,
    referenced: &mut HashSet<usize>,
) -> String {
    let lower = content.to_ascii_lowercase();
    let mut out = String::with_capacity(content.len());
    let mut i = 0usize;
    while let Some(rel) = lower[i..].find("<img") {
        let start = i + rel;
        let after = start + 4;
        if after >= content.len()
            || !matches!(
                content.as_bytes()[after],
                b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/'
            )
        {
            out.push_str(&content[i..after]);
            i = after;
            continue;
        }
        let Some(tag_len) = find_tag_end(&content[start..]) else {
            out.push_str(&content[i..]);
            i = content.len();
            break;
        };
        let tag_end = start + tag_len + 1;
        let tag = &content[start..tag_end];
        if let Some(src) = extract_attr(tag, "src") {
            if let Some(idx) = resources.lookup(&src) {
                if is_embeddable_image(&resources.items[idx].zip_name) {
                    referenced.insert(idx);
                    out.push_str(&content[i..start]);
                    out.push_str("<PIC>");
                    out.push_str(&resources.items[idx].zip_name);
                    out.push_str("</PIC>");
                    i = tag_end;
                    continue;
                }
            }
        }
        out.push_str(&content[i..tag_end]);
        i = tag_end;
    }
    out.push_str(&content[i..]);
    out
}

/// The `.words` reader's `<PIC>` embedding understands these formats only.
pub(super) fn is_embeddable_image(name: &str) -> bool {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "bmp" | "gif")
}

pub(super) fn find_tag_end(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    let mut quote = 0u8;
    for (idx, &b) in bytes.iter().enumerate().skip(1) {
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
        } else if b == b'"' || b == b'\'' {
            quote = b;
        } else if b == b'>' {
            return Some(idx);
        } else if b == b'<' {
            return None;
        }
    }
    None
}

pub(super) fn extract_attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut at = 0usize;
    while let Some(rel) = lower[at..].find(name) {
        let p = at + rel;
        let before_ok = p == 0
            || lower.as_bytes()[p - 1].is_ascii_whitespace()
            || lower.as_bytes()[p - 1] == b'<';
        let after = p + name.len();
        let after_ok = after < lower.len() && lower.as_bytes()[after] == b'=';
        if before_ok && after_ok {
            let mut q = after + 1;
            let bytes = tag.as_bytes();
            while q < bytes.len() && bytes[q].is_ascii_whitespace() {
                q += 1;
            }
            if q >= bytes.len() {
                return None;
            }
            let quote = bytes[q];
            if quote == b'"' || quote == b'\'' {
                let start = q + 1;
                let end = tag[start..].find(quote as char).map(|e| start + e)?;
                return Some(tag[start..end].to_string());
            }
            let start = q;
            let end = tag[start..]
                .find(|c: char| c.is_ascii_whitespace() || c == '>')
                .map(|e| start + e)
                .unwrap_or(tag.len());
            return Some(tag[start..end].to_string());
        }
        at = after;
    }
    None
}

pub(super) fn remove_markup_blocks(input: &str, tag: &str) -> String {
    let open = format!("<{tag}");
    let close = format!("</{tag}");
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(start) = lower.find(&open) else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let Some(close_rel) = after.to_ascii_lowercase().find(&close) else {
            break;
        };
        let Some(end_rel) = after[close_rel..].find('>') else {
            break;
        };
        rest = &after[close_rel + end_rel + 1..];
    }
    out
}

pub(super) fn remove_void_tags(input: &str, tag: &str) -> String {
    let open = format!("<{tag}");
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(start) = lower.find(&open) else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let Some(end) = after.find('>') else {
            out.push_str(after);
            break;
        };
        rest = &after[end + 1..];
    }
    out
}

pub(super) fn clean_markup(input: &str) -> String {
    let s = remove_markup_blocks(input, "script");
    let s = remove_markup_blocks(&s, "style");
    remove_void_tags(&s, "link")
}

pub(super) fn markup_to_text(input: &str) -> String {
    let s = clean_markup(input);
    let mut out = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while let Some(lt) = rest.find('<') {
        out.push_str(&decode_entities(&rest[..lt]));
        let after = &rest[lt..];
        let Some(gt) = after.find('>') else {
            out.push_str(after);
            return out;
        };
        let tag = &after[1..gt].trim().to_ascii_lowercase();
        let closing = tag.starts_with('/');
        let name = tag.trim_start_matches('/').split_whitespace().next().unwrap_or("");
        let line_break = if closing {
            matches!(name, "br" | "p" | "div" | "tr" | "li" | "def" | "ex" | "k")
        } else {
            name == "br"
        };
        if line_break {
            out.push('\n');
        }
        rest = &after[gt + 1..];
    }
    out.push_str(&decode_entities(rest));
    let mut lines = out.lines().map(str::trim).collect::<Vec<_>>();
    lines.retain(|l| !l.is_empty());
    lines.join("\n")
}

pub(super) fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        let Some(semi) = after.find(';').filter(|&s| s <= 16) else {
            out.push('&');
            rest = &after[1..];
            continue;
        };
        let entity = &after[1..semi];
        let decoded = match entity {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            _ => entity
                .strip_prefix('#')
                .and_then(|n| {
                    if let Some(hex) = n.strip_prefix('x').or_else(|| n.strip_prefix('X')) {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        n.parse::<u32>().ok()
                    }
                })
                .and_then(char::from_u32),
        };
        if let Some(c) = decoded {
            out.push(c);
            rest = &after[semi + 1..];
        } else {
            out.push('&');
            rest = &after[1..];
        }
    }
    out.push_str(rest);
    out
}

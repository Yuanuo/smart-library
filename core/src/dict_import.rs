//! Import dictionaries in common formats and store them as `.words`.
//!
//! Supported sources:
//! * **TXT** — one `【词条】词义` per line, the rule of the old Java
//!   `DictFileTxt` (`\\n` stands for a line break);
//! * **StarDict** — `.ifo` + `.idx` (or `.idx.gz`) + `.dict` (or `.dict.dz`),
//!   with or without `sametypesequence`;
//! * **MDict** — `.mdx`, optionally with an `.mdd` resource file. Engine
//!   version 1 and 2 are read; zlib compression and the `Encrypted="2"`
//!   (key block info encrypted) flavour are supported. LZO compression and
//!   record-block encryption (`Encrypted="1"`) are not.
//!
//! The old Java sources are `appxi-dictionary-api` (`DictFileTxt`,
//! `DictFileMdx`, `DictionaryBuilder`); this module follows their binary
//! layout, including MDict's `_fast_decrypt` key-info cipher and the
//! `@@@LINK=` redirect records.

use crate::dict_build::{build_words, BuildStats};
use crate::text::decode_auto;
use encoding_rs::{Encoding, GB18030, UTF_16BE, UTF_16LE, UTF_8};
use flate2::read::GzDecoder;
use memmap2::Mmap;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

mod stardict;
mod mdict;
mod mdict_crypto;
#[cfg(test)]
mod tests;

#[allow(unused_imports)]
use stardict::*;
#[allow(unused_imports)]
use mdict::*;
#[allow(unused_imports)]
use mdict_crypto::*;

// What the format readers hand back. Spelled out as aliases: the tuples are
// long enough that clippy's `type_complexity` (denied in CI) flags them.

/// `(dictionary name, entries as `(词条, 词义)`, skipped lines)` of a TXT file.
type TxtDict = (String, Vec<(String, String)>, usize);

/// `(name, entries, resource files, skipped entries)` of a StarDict dictionary.
type StarDictDict = (String, Vec<(String, String)>, Vec<(String, Vec<u8>)>, usize);

/// `(name, entries, resource files, warnings, skipped entries)` of an MDict dictionary.
type MdxDict = (String, Vec<(String, String)>, Vec<(String, Vec<u8>)>, Vec<String>, usize);

/// One decoded dictionary entry: its text and the files (pictures) it refers to.
type DecodedEntry = (String, Vec<(String, Vec<u8>)>);

/// Result of importing one dictionary.
#[derive(Debug, Clone)]
pub struct ImportOutcome {
    pub source: String,
    pub name: String,
    pub output: String,
    pub format: &'static str,
    pub entries: usize,
    pub variants: usize,
    pub skipped: usize,
    pub has_extra: bool,
    pub warnings: Vec<String>,
}

/// Import one file (or a directory, recursively) into `out_dir`.
///
/// A directory yields one outcome per dictionary; MDD files are handled by
/// their companion MDX and are not imported on their own.
pub fn import_path(path: &Path, out_dir: &Path) -> Result<Vec<ImportOutcome>, String> {
    if !path.exists() {
        return Err(format!("找不到词典文件：{}", path.display()));
    }
    fs::create_dir_all(out_dir)
        .map_err(|e| format!("创建词典目录失败 {}: {e}", out_dir.display()))?;
    if path.is_dir() {
        import_directory(path, out_dir)
    } else {
        Ok(vec![import_file(path, out_dir)?])
    }
}

fn import_directory(dir: &Path, out_dir: &Path) -> Result<Vec<ImportOutcome>, String> {
    let mut files = Vec::new();
    collect_sources(dir, &mut files)?;
    files.sort();
    let mut out = Vec::new();
    let mut errors = Vec::new();
    let mut used_names: HashSet<String> = HashSet::new();
    for file in files {
        let Some(stem) = file_stem(&file) else {
            continue;
        };
        match import_file_with_name(&file, out_dir, &stem, &mut used_names) {
            Ok(o) => out.push(o),
            Err(e) => errors.push(e),
        }
    }
    if out.is_empty() {
        if let Some(e) = errors.first() {
            return Err(format!("没有导入任何词典：{e}"));
        }
        return Err("目录中没有可导入的词典".to_string());
    }
    if !errors.is_empty() {
        if let Some(last) = out.last_mut() {
            last.warnings.extend(errors);
        }
    }
    Ok(out)
}

fn collect_sources(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("读取目录失败 {}: {e}", dir.display()))?;
    let mut names: HashSet<String> = HashSet::new();
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_sources(&path, out)?;
        } else {
            if let Some(name) = path
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
            {
                names.insert(name);
            }
            files.push(path);
        }
    }
    for path in files {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let stem_lower = stem_lower(&path);
        let kind = source_kind(&path);
        match kind {
            Some(SourceKind::Mdd) => {
                // the MDX beside it reads the resources
                if !(names.contains(&format!("{stem_lower}.mdx"))) {
                    // report by trying it; import_file explains the pairing
                    out.push(path);
                }
            }
            Some(SourceKind::StarDict) => {
                // one source per dictionary: .ifo, else .idx, else .idx.gz,
                // else .dict, else .dict.dz (the others are companions)
                let base = star_dict_base(&path)
                    .ok()
                    .and_then(|b| {
                        b.file_name()
                            .map(|n| n.to_string_lossy().to_ascii_lowercase())
                    })
                    .unwrap_or_default();
                let has_ifo = names.contains(&format!("{base}.ifo"));
                let has_idx = names.contains(&format!("{base}.idx"));
                let has_idx_gz = names.contains(&format!("{base}.idx.gz"));
                let has_dict = names.contains(&format!("{base}.dict"));
                let keep = if name.ends_with(".ifo") {
                    has_ifo
                } else if name.ends_with(".idx") {
                    !has_ifo && has_idx
                } else if name.ends_with(".idx.gz") {
                    !has_ifo && !has_idx && has_idx_gz
                } else if name.ends_with(".dict") {
                    !has_ifo && !has_idx && !has_idx_gz
                } else if name.ends_with(".dict.dz") {
                    !has_ifo && !has_idx && !has_idx_gz && !has_dict
                } else {
                    false
                };
                if keep {
                    out.push(path);
                }
            }
            Some(SourceKind::Mdx) | Some(SourceKind::Txt) => out.push(path),
            None => {}
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    Txt,
    StarDict,
    Mdx,
    Mdd,
}

fn source_kind(path: &Path) -> Option<SourceKind> {
    let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    if name.ends_with(".txt") {
        Some(SourceKind::Txt)
    } else if name.ends_with(".ifo")
        || name.ends_with(".idx")
        || name.ends_with(".idx.gz")
        || name.ends_with(".dict")
        || name.ends_with(".dict.dz")
    {
        Some(SourceKind::StarDict)
    } else if name.ends_with(".mdx") {
        Some(SourceKind::Mdx)
    } else if name.ends_with(".mdd") {
        Some(SourceKind::Mdd)
    } else {
        None
    }
}

fn import_file(path: &Path, out_dir: &Path) -> Result<ImportOutcome, String> {
    let stem = file_stem(path).ok_or_else(|| format!("无法识别文件名：{}", path.display()))?;
    import_file_with_name(path, out_dir, &stem, &mut HashSet::new())
}

fn import_file_with_name(
    path: &Path,
    out_dir: &Path,
    stem: &str,
    used_names: &mut HashSet<String>,
) -> Result<ImportOutcome, String> {
    let kind = source_kind(path).ok_or_else(|| {
        format!(
            "不支持的词典格式：{}（支持 TXT、StarDict、MDX/MDD）",
            path.display()
        )
    })?;
    // an MDD is only a resource companion; import its MDX instead
    let actual = if kind == SourceKind::Mdd {
        let mdx = companion_path(path, "mdx")
            .ok_or_else(|| format!("{} 是 MDD 资源文件，需要同名的 MDX 词典", path.display()))?;
        mdx
    } else {
        path.to_path_buf()
    };
    let kind = source_kind(&actual).unwrap_or(kind);

    let mut warnings = Vec::new();
    let mut resources: Vec<(String, Vec<u8>)> = Vec::new();
    let (name, entries, parse_skipped) = match kind {
        SourceKind::Txt => read_txt(&actual)?,
        SourceKind::StarDict => {
            let (name, entries, res, skipped) = read_stardict(&actual, &mut warnings)?;
            resources = res;
            (name, entries, skipped)
        }
        SourceKind::Mdx => {
            let (name, entries, res, mut warns, skipped) = read_mdx(&actual)?;
            resources = res;
            warnings.append(&mut warns);
            (name, entries, skipped)
        }
        SourceKind::Mdd => unreachable!(),
    };
    if entries.is_empty() {
        return Err(format!("没有从 {} 解析到词条", actual.display()));
    }
    let name = if name.trim().is_empty() {
        stem.to_string()
    } else {
        name
    };
    let base = unique_name(&sanitize_file_name(&name), used_names);
    let words_path = out_dir.join(format!("{base}.words"));
    let extra_path = out_dir.join(format!("{base}.words_extra"));

    let metadata = serde_json::json!({
        "name": name,
        "format": match kind {
            SourceKind::Txt => "txt",
            SourceKind::StarDict => "stardict",
            SourceKind::Mdx => "mdx",
            SourceKind::Mdd => "mdd",
        },
        "source": actual.to_string_lossy(),
        "imported": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    })
    .to_string();

    // Stage both `.words_extra` and `.words` to temp files before touching the
    // existing pair, and back up any existing `.words` so that if committing
    // `.words_extra` fails (e.g. locked on Windows), the previous `.words` is
    // restored intact.
    let staged_extra = stage_extra(&extra_path, resources)?;
    let staged_words = words_path.with_file_name(format!(".{base}.words.tmp"));
    let backup_words = words_path.with_file_name(format!(".{base}.words.bak"));
    let _ = fs::remove_file(&staged_words);
    let stats: BuildStats = match build_words(&staged_words, &metadata, entries) {
        Ok(s) => s,
        Err(e) => {
            let _ = fs::remove_file(&staged_words);
            if let Some(tmp) = staged_extra {
                let _ = fs::remove_file(tmp);
            }
            return Err(e);
        }
    };
    let had_prev_words = words_path.exists();
    if had_prev_words {
        let _ = fs::remove_file(&backup_words);
        if let Err(e) = fs::rename(&words_path, &backup_words) {
            let _ = fs::remove_file(&staged_words);
            if let Some(tmp) = staged_extra {
                let _ = fs::remove_file(tmp);
            }
            return Err(format!("无法替换旧词典文件 {}: {e}", words_path.display()));
        }
    }
    if let Err(e) = fs::rename(&staged_words, &words_path) {
        let _ = fs::remove_file(&staged_words);
        if had_prev_words {
            let _ = fs::rename(&backup_words, &words_path);
        }
        if let Some(tmp) = staged_extra {
            let _ = fs::remove_file(tmp);
        }
        return Err(format!("保存词典文件失败 {}: {e}", words_path.display()));
    }
    if let Err(e) = commit_extra(&extra_path, staged_extra) {
        let _ = fs::remove_file(&words_path);
        if had_prev_words {
            let _ = fs::rename(&backup_words, &words_path);
        }
        return Err(e);
    }
    if had_prev_words {
        let _ = fs::remove_file(&backup_words);
    }
    Ok(ImportOutcome {
        source: actual.to_string_lossy().into_owned(),
        name,
        output: words_path.to_string_lossy().into_owned(),
        format: match kind {
            SourceKind::Txt => "txt",
            SourceKind::StarDict => "stardict",
            SourceKind::Mdx => "mdx",
            SourceKind::Mdd => "mdd",
        },
        entries: stats.entries,
        variants: stats.variants,
        skipped: stats.skipped + parse_skipped,
        has_extra: extra_path.is_file(),
        warnings,
    })
}

fn unique_name(base: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_string()) {
        return base.to_string();
    }
    for n in 2.. {
        let candidate = format!("{base}-{n}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!()
}

fn file_stem(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_string_lossy().into_owned();
    let lower = name.to_ascii_lowercase();
    for suffix in [
        ".txt", ".ifo", ".idx.gz", ".idx", ".dict.dz", ".dict", ".mdx", ".mdd",
    ] {
        if lower.ends_with(suffix) {
            return Some(name[..name.len() - suffix.len()].to_string());
        }
    }
    path.file_stem().map(|s| s.to_string_lossy().into_owned())
}

fn stem_lower(path: &Path) -> String {
    file_stem(path).unwrap_or_default().to_ascii_lowercase()
}

fn companion_path(path: &Path, ext: &str) -> Option<PathBuf> {
    let stem = file_stem(path)?;
    let dir = path.parent()?;
    let wanted = format!("{stem}.{ext}").to_ascii_lowercase();
    for entry in fs::read_dir(dir).ok()?.flatten() {
        if entry.file_name().to_string_lossy().to_ascii_lowercase() == wanted {
            return Some(entry.path());
        }
    }
    let p = dir.join(format!("{stem}.{ext}"));
    p.is_file().then_some(p)
}

fn sanitize_file_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut last_space = false;
    for c in name.chars() {
        let c = if c.is_control()
            || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        {
            '_'
        } else {
            c
        };
        if c == ' ' || c == '\u{3000}' {
            if last_space {
                continue;
            }
            last_space = true;
            out.push(' ');
        } else {
            last_space = false;
            out.push(c);
        }
    }
    let out = out.trim().trim_matches('.').trim().to_string();
    let out = if out.is_empty() {
        "dictionary".to_string()
    } else {
        out
    };
    out.chars().take(100).collect()
}

fn stage_extra(path: &Path, resources: Vec<(String, Vec<u8>)>) -> Result<Option<PathBuf>, String> {
    if resources.is_empty() {
        return Ok(None);
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "extra".to_string());
    let tmp = path.with_file_name(format!(".{file_name}.tmp"));
    let write_res = (|| -> Result<(), String> {
        let file =
            File::create(&tmp).map_err(|e| format!("创建图片资源失败 {}: {e}", tmp.display()))?;
        let mut zip = ZipWriter::new(file);
        let mut seen = HashSet::new();
        for (name, data) in resources {
            if name.is_empty() || !seen.insert(name.clone()) {
                continue;
            }
            let method = if already_compressed(&name) {
                CompressionMethod::Stored
            } else {
                CompressionMethod::Deflated
            };
            let opts = SimpleFileOptions::default().compression_method(method);
            zip.start_file(name, opts)
                .map_err(|e| format!("写入图片资源失败: {e}"))?;
            zip.write_all(&data)
                .map_err(|e| format!("写入图片资源失败: {e}"))?;
        }
        zip.finish().map_err(|e| format!("写入图片资源失败: {e}"))?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(Some(tmp))
}

fn commit_extra(path: &Path, staged: Option<PathBuf>) -> Result<(), String> {
    match staged {
        None => {
            if path.exists() {
                fs::remove_file(path)
                    .map_err(|e| format!("清理旧图片资源失败 {}: {e}", path.display()))?;
            }
            Ok(())
        }
        Some(tmp) => fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("保存图片资源失败 {}: {e}", path.display())
        }),
    }
}

fn already_compressed(name: &str) -> bool {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "jpg"
            | "jpeg"
            | "png"
            | "gif"
            | "webp"
            | "avif"
            | "mp3"
            | "ogg"
            | "wav"
            | "spx"
            | "mp4"
            | "avi"
            | "zip"
            | "gz"
    )
}

fn read_text_file(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|e| format!("读取文件失败 {}: {e}", path.display()))?;
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF])
        || bytes.starts_with(&[0xFF, 0xFE])
        || bytes.starts_with(&[0xFE, 0xFF])
    {
        return Ok(decode_auto(&bytes));
    }
    match std::str::from_utf8(&bytes) {
        Ok(s) => Ok(s.to_string()),
        Err(_) => Ok(GB18030.decode(&bytes).0.into_owned()),
    }
}

fn read_txt(path: &Path) -> Result<TxtDict, String> {
    let text = read_text_file(path)?;
    let name = file_stem(path).unwrap_or_else(|| "未命名词典".to_string());
    let mut entries = Vec::new();
    let mut skipped = 0usize;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Some((head, body)) = line.split_once('】') else {
            skipped += 1;
            continue;
        };
        let title = clean_title(&head.replace('【', ""));
        if title.is_empty() {
            skipped += 1;
            continue;
        }
        let content = body.replace("\\\\n", "\n").trim().to_string();
        entries.push((title, content));
    }
    Ok((name, entries, skipped))
}

fn clean_title(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut space = false;
    for c in raw.chars() {
        let c = match c {
            '\u{FEFF}' | '\u{0090}' | '\u{00A0}' | '\r' | '\n' | '\t' => ' ',
            c => c,
        };
        if c == ' ' || c == '\u{3000}' {
            if !space {
                out.push(' ');
                space = true;
            }
        } else {
            out.push(c);
            space = false;
        }
    }
    out.trim().to_string()
}

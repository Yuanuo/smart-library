//! Where the bookcase files come from: a zip, a directory, or memory (tests).
//! Paths are always relative to the bookcase root (the folder holding `index.xml`),
//! e.g. `catalog.txt` or `XML/T/T01/T01n0004_001.xml`.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use zip::ZipArchive;

pub trait Source: Send + Sync {
    fn read(&self, path: &str) -> Option<Vec<u8>>;
    fn exists(&self, path: &str) -> bool;
    /// All file paths (relative), unsorted.
    fn list(&self) -> Vec<String>;
}

/// A `bookcase.zip`. Files are read on demand (no extraction).
///
/// Entry names are taken from the raw bytes: UTF-8 when the bytes are valid
/// UTF-8, otherwise GBK. (CBETA's own entries are ASCII; the `a/` menus in
/// some bookcases are GBK and carry no UTF-8 flag, so `ZipFile::name()`
/// would decode them as CP437.)
pub struct ZipSource {
    archive: Mutex<ZipArchive<File>>,
    /// relative path -> entry index in the archive
    names: HashMap<String, usize>,
}

/// Decode a zip entry name: UTF-8 first, GBK as fallback.
pub fn decode_entry_name(raw: &[u8]) -> String {
    match std::str::from_utf8(raw) {
        Ok(s) => s.to_string(),
        Err(_) => encoding_rs::GBK.decode(raw).0.into_owned(),
    }
}

/// Read raw entry names sequentially from the ZIP Central Directory without
/// seeking to every entry's Local File Header.
///
/// `zip::ZipArchive::by_index_raw` seeks to each Local File Header on disk,
/// which turns opening an 85k-entry `bookcase.zip` into 85k random seeks.
/// Returns `None` if the Central Directory layout is unexpected or contains
/// duplicate names (caller then falls back to `by_index_raw`).
fn read_central_directory_names(
    path: &Path,
    cd_start: u64,
    expected_len: usize,
) -> Option<Vec<(String, usize)>> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let cd_bytes_len = file_len.checked_sub(cd_start)? as usize;
    // Sanity bound: Central Directory + EOCD for an archive of ~100k files is < 32 MB.
    if cd_bytes_len == 0 || cd_bytes_len > 256 * 1024 * 1024 {
        return None;
    }
    file.seek(SeekFrom::Start(cd_start)).ok()?;
    let mut buf = vec![0u8; cd_bytes_len];
    file.read_exact(&mut buf).ok()?;

    let mut all = Vec::with_capacity(expected_len);
    let mut pos = 0usize;
    for i in 0..expected_len {
        let header = buf.get(pos..pos + 46)?;
        if &header[0..4] != b"PK\x01\x02" {
            return None;
        }
        let name_len = u16::from_le_bytes([header[28], header[29]]) as usize;
        let extra_len = u16::from_le_bytes([header[30], header[31]]) as usize;
        let comment_len = u16::from_le_bytes([header[32], header[33]]) as usize;
        let name_start = pos + 46;
        let name_end = name_start + name_len;
        let raw_name = buf.get(name_start..name_end)?;
        all.push((decode_entry_name(raw_name), i));
        pos = name_end.checked_add(extra_len)?.checked_add(comment_len)?;
    }
    // Verify we reached the end of the Central Directory (not truncated by
    // duplicate entry names collapsed inside ZipArchive's IndexMap).
    if buf.get(pos..pos + 4) == Some(b"PK\x01\x02".as_slice()) {
        return None;
    }
    Some(all)
}

impl ZipSource {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref();
        let file = File::open(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        let mut archive = ZipArchive::new(file).map_err(|e| format!("not a zip file: {}", e))?;

        let all = match read_central_directory_names(
            path,
            archive.central_directory_start(),
            archive.len(),
        ) {
            Some(entries) => entries,
            None => {
                let mut entries: Vec<(String, usize)> = Vec::with_capacity(archive.len());
                for i in 0..archive.len() {
                    let entry = archive
                        .by_index_raw(i)
                        .map_err(|e| format!("zip entry {}: {}", i, e))?;
                    entries.push((decode_entry_name(entry.name_raw()), i));
                }
                entries
            }
        };

        let candidates = ["Bookcase/CBETA/", "CBETA/", "", "cbeta/Bookcase/CBETA/"];
        let prefix = candidates
            .iter()
            .find(|p| all.iter().any(|(n, _)| *n == format!("{}index.xml", p)))
            .map(|p| p.to_string())
            .ok_or_else(|| "index.xml not found in the zip (expected Bookcase/CBETA/index.xml)".to_string())?;

        let mut names = HashMap::with_capacity(all.len());
        for (n, i) in all {
            if let Some(rel) = n.strip_prefix(prefix.as_str()) {
                if !rel.is_empty() && !rel.ends_with('/') {
                    names.insert(rel.to_string(), i);
                }
            }
        }
        Ok(ZipSource {
            archive: Mutex::new(archive),
            names,
        })
    }
}

const MAX_ZIP_ENTRY_BYTES: u64 = 128 * 1024 * 1024;

impl Source for ZipSource {
    fn read(&self, path: &str) -> Option<Vec<u8>> {
        let index = *self.names.get(path)?;
        let mut archive = self.archive.lock().ok()?;
        let entry = archive.by_index(index).ok()?;
        let cap = entry.size().min(1024 * 1024) as usize;
        let mut buf = Vec::with_capacity(cap);
        entry.take(MAX_ZIP_ENTRY_BYTES + 1).read_to_end(&mut buf).ok()?;
        if (buf.len() as u64) > MAX_ZIP_ENTRY_BYTES {
            return None;
        }
        Some(buf)
    }

    fn exists(&self, path: &str) -> bool {
        self.names.contains_key(path)
    }

    fn list(&self) -> Vec<String> {
        self.names.keys().cloned().collect()
    }
}

/// An unzipped bookcase directory.
pub struct DirSource {
    root: PathBuf,
}

impl DirSource {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, String> {
        for sub in ["", "CBETA", "Bookcase/CBETA", "cbeta/Bookcase/CBETA"] {
            let root = dir.as_ref().join(sub);
            if root.join("index.xml").is_file() {
                return Ok(DirSource { root });
            }
        }
        Err("index.xml not found in the directory".to_string())
    }
}

/// Resolve a bookcase-relative path, refusing anything that could leave the root:
/// absolute paths (`/x`, `C:\x`, `\\server\x`) and `.` / `..` components.
fn relative(path: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in Path::new(path).components() {
        match part {
            Component::Normal(name) => out.push(name),
            _ => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

impl DirSource {
    fn safe_path(&self, path: &str) -> Option<PathBuf> {
        let rel = relative(path)?;
        let mut cur = self.root.clone();
        for comp in rel.components() {
            cur.push(comp);
            if let Ok(meta) = fs::symlink_metadata(&cur) {
                if meta.file_type().is_symlink() {
                    return None;
                }
            }
        }
        Some(cur)
    }
}

impl Source for DirSource {
    fn read(&self, path: &str) -> Option<Vec<u8>> {
        fs::read(self.safe_path(path)?).ok()
    }

    fn exists(&self, path: &str) -> bool {
        self.safe_path(path).is_some_and(|p| p.is_file())
    }

    fn list(&self) -> Vec<String> {
        fn walk(dir: &Path, base: &Path, depth: usize, out: &mut Vec<String>) {
            if depth > crate::folder::MAX_DIR_DEPTH {
                return;
            }
            if let Ok(rd) = fs::read_dir(dir) {
                for entry in rd.flatten() {
                    let Ok(ft) = entry.file_type() else { continue };
                    if ft.is_symlink() {
                        continue;
                    }
                    let p = entry.path();
                    if ft.is_dir() {
                        walk(&p, base, depth + 1, out);
                    } else if let Ok(rel) = p.strip_prefix(base) {
                        out.push(rel.to_string_lossy().replace('\\', "/"));
                    }
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.root, &self.root, 0, &mut out);
        out
    }
}

/// In-memory source, mainly for tests.
#[derive(Default)]
pub struct MemSource {
    files: HashMap<String, Vec<u8>>,
}

impl MemSource {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, path: &str, data: impl Into<Vec<u8>>) -> &mut Self {
        self.files.insert(path.to_string(), data.into());
        self
    }
}

impl Source for MemSource {
    fn read(&self, path: &str) -> Option<Vec<u8>> {
        self.files.get(path).cloned()
    }

    fn exists(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }

    fn list(&self) -> Vec<String> {
        self.files.keys().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_utf8_and_gbk_entry_names() {
        assert_eq!(decode_entry_name(b"XML/T/T01/T01n0004_001.xml"), "XML/T/T01/T01n0004_001.xml");
        assert_eq!(decode_entry_name("a/LZ/經.html".as_bytes()), "a/LZ/經.html");
        // "大乘" in GBK
        assert_eq!(decode_entry_name(&[b'a', b'/', 0xB4, 0xF3, 0xB3, 0xCB]), "a/大乘");
    }

    #[test]
    fn dir_source_refuses_paths_outside_the_root() {
        let d = std::env::temp_dir().join(format!("sl-source-escape-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("index.xml"), b"<x/>").unwrap();
        fs::write(d.join("ok.txt"), b"ok").unwrap();
        let outside = d.with_extension("secret");
        fs::write(&outside, b"secret").unwrap();
        let secret_name = outside.file_name().unwrap().to_string_lossy().into_owned();

        let src = DirSource::open(&d).unwrap();
        assert_eq!(src.read("ok.txt").as_deref(), Some(&b"ok"[..]));
        assert!(src.exists("ok.txt"));
        let bad = [
            String::new(),
            ".".into(),
            "..".into(),
            format!("../{secret_name}"),
            format!("a/../../{secret_name}"),
            format!("a/../{secret_name}"),
            outside.to_string_lossy().into_owned(),
            "/etc/passwd".into(),
            r"C:\Windows\win.ini".into(),
            r"\\server\share\x".into(),
        ];
        for bad in &bad {
            assert!(src.read(bad).is_none(), "read({bad:?}) must be refused");
            assert!(!src.exists(bad), "exists({bad:?}) must be refused");
        }

        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_file(&outside);
    }

    #[test]
    fn zip_source_reads_central_directory_without_local_header_seeks() {
        use std::io::Write;
        let path = std::env::temp_dir().join(format!("sl-zip-cd-{}.zip", std::process::id()));
        let _ = fs::remove_file(&path);
        {
            let f = File::create(&path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            zw.start_file("Bookcase/CBETA/index.xml", opts).unwrap();
            zw.write_all(b"<index/>").unwrap();
            zw.start_file("Bookcase/CBETA/XML/T/T01n0001.xml", opts).unwrap();
            zw.write_all(b"<body/>").unwrap();
            zw.finish().unwrap();
        }

        let src = ZipSource::open(&path).unwrap();
        assert!(src.exists("index.xml"));
        assert_eq!(src.read("index.xml").as_deref(), Some(&b"<index/>"[..]));
        assert_eq!(src.read("XML/T/T01n0001.xml").as_deref(), Some(&b"<body/>"[..]));

        let _ = fs::remove_file(&path);
    }
}

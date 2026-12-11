//! Package writer and manifest helpers.

use super::*;

pub struct PackageWriter {
    pub(super) zip: Option<zip::ZipWriter<std::fs::File>>,
    pub(super) dest: std::path::PathBuf,
    pub(super) tmp: std::path::PathBuf,
    pub(super) docs: usize,
    pub(super) total_bytes: u64,
    pub(super) max_entry_bytes: u64,
    pub(super) max_package_bytes: u64,
    pub(super) hashes: std::collections::BTreeMap<String, String>,
}

impl Drop for PackageWriter {
    fn drop(&mut self) {
        if self.zip.take().is_some() {
            let _ = std::fs::remove_file(&self.tmp);
        }
    }
}

pub(super) fn zerr(e: impl std::fmt::Display) -> String {
    format!("数据包出错：{}", e)
}

pub(super) static EXPORT_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(super) fn unique_sibling_path(path: &Path, tag: &str) -> std::path::PathBuf {
    let seq = EXPORT_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{tag}.{pid}.{seq}.tmp"));
    std::path::PathBuf::from(name)
}

impl PackageWriter {
    pub fn create(path: &Path) -> Result<PackageWriter, String> {
        if path.is_dir() {
            return Err(format!("目标路径是已有文件夹，无法覆盖为导出包：{}", path.display()));
        }
        let mut last_err = None;
        for _ in 0..32 {
            let tmp = unique_sibling_path(path, "export");
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp) {
                Ok(f) => {
                    return Ok(PackageWriter {
                        zip: Some(zip::ZipWriter::new(f)),
                        dest: path.to_path_buf(),
                        tmp,
                        docs: 0,
                        total_bytes: 0,
                        max_entry_bytes: MAX_ENTRY_BYTES,
                        max_package_bytes: MAX_PACKAGE_BYTES,
                        hashes: std::collections::BTreeMap::new(),
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    last_err = Some(e);
                    continue;
                }
                Err(e) => return Err(format!("{}: {}", tmp.display(), e)),
            }
        }
        Err(format!(
            "{}: {}",
            path.display(),
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "无法创建独占临时导出文件".into())
        ))
    }

    pub fn tmp_path(&self) -> &Path {
        &self.tmp
    }

    pub(super) fn peek_write_limits(&self, name: &str, len: u64) -> Result<(), String> {
        if len > self.max_entry_bytes {
            return Err(format!(
                "条目 {} 超过单文件大小上限（{} MB），无法生成可导入的数据包",
                name,
                self.max_entry_bytes / (1024 * 1024)
            ));
        }
        let next = self.total_bytes.saturating_add(len);
        if next > self.max_package_bytes {
            return Err(format!(
                "数据包总大小超过上限（{} GB），无法生成可导入的数据包",
                self.max_package_bytes / (1024 * 1024 * 1024)
            ));
        }
        Ok(())
    }

    pub(super) fn check_write_limits(&mut self, name: &str, len: u64) -> Result<(), String> {
        self.peek_write_limits(name, len)?;
        self.total_bytes = self.total_bytes.saturating_add(len);
        Ok(())
    }

    pub(super) fn zip_mut(&mut self) -> &mut zip::ZipWriter<std::fs::File> {
        self.zip.as_mut().expect("PackageWriter already finished")
    }

    pub(super) fn options() -> zip::write::SimpleFileOptions {
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated)
    }

    /// Already-compressed formats (images, PDF, EPUB, Office docs, archives, media)
    /// are stored directly so packaging large libraries does not stall CPU on futile deflation.
    pub(super) fn options_for(name: &str) -> zip::write::SimpleFileOptions {
        let ext = name.rsplit('.').next().map(|s| s.to_ascii_lowercase());
        let stored = matches!(
            ext.as_deref(),
            Some(
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "pdf" | "epub" | "zip" | "docx"
                    | "xlsx" | "pptx" | "7z" | "gz" | "bz2" | "xz" | "mp3" | "mp4" | "m4a"
                    | "mov" | "avi" | "mkv" | "woff" | "woff2"
            )
        );
        zip::write::SimpleFileOptions::default().compression_method(if stored {
            zip::CompressionMethod::Stored
        } else {
            zip::CompressionMethod::Deflated
        })
    }

    /// Add a document; returns its name in the package.
    pub fn add_doc(&mut self, markdown: &str) -> Result<String, String> {
        self.docs += 1;
        let name = format!("docs/{:06}.md", self.docs);
        self.check_write_limits(&name, markdown.len() as u64)?;
        self.zip_mut().start_file(&name, Self::options()).map_err(zerr)?;
        self.zip_mut().write_all(markdown.as_bytes()).map_err(zerr)?;
        self.hashes
            .insert(name.clone(), crate::sha256::hex_of_bytes(markdown.as_bytes()));
        Ok(name)
    }

    /// Add a file as it is (`name` is the path in the package).
    pub fn add_file(&mut self, name: &str, bytes: &[u8]) -> Result<(), String> {
        self.check_write_limits(name, bytes.len() as u64)?;
        self.zip_mut().start_file(name, Self::options_for(name)).map_err(zerr)?;
        self.zip_mut().write_all(bytes).map_err(zerr)?;
        self.hashes
            .insert(name.to_string(), crate::sha256::hex_of_bytes(bytes));
        Ok(())
    }

    /// Add an empty directory entry (`name` should end with `/`).
    pub fn add_dir(&mut self, name: &str) -> Result<(), String> {
        let dir_name = if name.ends_with('/') { name.to_string() } else { format!("{}/", name) };
        self.zip_mut().add_directory(dir_name, Self::options()).map_err(zerr)
    }

    /// Add data that is not Markdown (`ext` like `mm.json`); returns its name.
    pub fn add_data(&mut self, content: &str, ext: &str) -> Result<String, String> {
        self.docs += 1;
        let name = format!("docs/{:06}.{}", self.docs, ext);
        self.check_write_limits(&name, content.len() as u64)?;
        self.zip_mut().start_file(&name, Self::options()).map_err(zerr)?;
        self.zip_mut().write_all(content.as_bytes()).map_err(zerr)?;
        self.hashes
            .insert(name.clone(), crate::sha256::hex_of_bytes(content.as_bytes()));
        Ok(name)
    }

    pub fn finish(mut self, manifest: &Value) -> Result<(), String> {
        let mut final_manifest = manifest.clone();
        if !self.hashes.is_empty() {
            if let Some(obj) = final_manifest.as_object_mut() {
                obj.insert("hashes".into(), json!(self.hashes));
            }
        }
        let text = serde_json::to_string_pretty(&final_manifest).map_err(zerr)?;
        if text.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(format!(
                "manifest.json 超过大小上限（{} MB）",
                MAX_MANIFEST_BYTES / (1024 * 1024)
            ));
        }
        let mut zip = self.zip.take().expect("PackageWriter already finished");
        zip.start_file("manifest.json", Self::options()).map_err(zerr)?;
        zip.write_all(text.as_bytes()).map_err(zerr)?;
        let file = zip.finish().map_err(zerr)?;
        drop(file);
        if self.dest.is_dir() {
            let _ = std::fs::remove_file(&self.tmp);
            return Err(format!(
                "目标路径是已有文件夹，无法覆盖为导出包：{}",
                self.dest.display()
            ));
        }
        if std::fs::rename(&self.tmp, &self.dest).is_err() {
            // Never move/delete a directory at `self.dest`, and never delete a regular file
            // before replacement succeeds: move an existing file aside to an exclusive backup
            // path so a failed rename restores it.
            let mut backup: Option<std::path::PathBuf> = None;
            if self.dest.is_file() {
                let bak = unique_sibling_path(&self.dest, "export-bak");
                if std::fs::rename(&self.dest, &bak).is_ok() {
                    backup = Some(bak);
                }
            }
            if let Err(e) = std::fs::rename(&self.tmp, &self.dest) {
                if let Some(bak) = backup {
                    let _ = std::fs::rename(&bak, &self.dest);
                }
                let _ = std::fs::remove_file(&self.tmp);
                return Err(format!("{}: {}", self.dest.display(), e));
            }
            if let Some(bak) = backup {
                let _ = std::fs::remove_file(&bak);
            }
        }
        Ok(())
    }
}

/// The manifest: `library` = {title, kind, source}, `scope`, and the `nodes`
/// = [{title, file?, original?, children: […]}].
pub fn manifest(library_title: &str, kind: &str, source: &str, scope: &str, nodes: Vec<Value>) -> Value {
    let created = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    json!({
        "format": FORMAT,
        "version": 1,
        "app_version": env!("CARGO_PKG_VERSION"),
        "created": created,
        "library": { "title": library_title, "kind": kind, "source": source },
        "scope": scope,
        "nodes": nodes,
    })
}

/// `数据包-慧灯文集-20220517_160633.smartlib` -> `慧灯文集`
pub(super) fn package_title(path: &Path) -> String {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let s = stem.strip_prefix("数据包-").unwrap_or(stem);
    // a time stamp `-YYYYMMDD_HHMMSS` at the end
    let b = s.as_bytes();
    let cut = if b.len() > 16 {
        let t = &b[b.len() - 16..];
        let ok = t[0] == b'-' && t[9] == b'_' && t.iter().enumerate().all(|(i, c)| i == 0 || i == 9 || c.is_ascii_digit());
        if ok { b.len() - 16 } else { b.len() }
    } else {
        b.len()
    };
    let s = s[..cut].trim();
    if s.is_empty() { "导入的知识库".to_string() } else { s.to_string() }
}

/// A manifest made from the folders and files of an old package: `.html` documents
/// (`legacy_html`), `.kmind` mind maps (`legacy_kmind`) and `.md` / `.txt` notes. A
/// single folder at the top is the library itself. `None` when there is nothing to import.
pub(super) fn legacy_manifest(names: &[String], title: &str) -> Option<Value> {
    #[derive(Default)]
    struct Dir {
        order: Vec<String>, // first appearance of each entry
        dirs: std::collections::HashMap<String, Dir>,
        files: std::collections::HashMap<String, (String, String)>, // title -> (kind, path)
    }
    fn to_json(d: &Dir) -> Vec<Value> {
        d.order
            .iter()
            .map(|k| match d.dirs.get(k) {
                Some(sub) => json!({ "title": k, "children": to_json(sub) }),
                None => {
                    let (kind, path) = &d.files[k];
                    match kind.as_str() {
                        "md" => json!({ "title": k, "file": path }),
                        _ => json!({ "title": k, "legacy": kind, "file": path }),
                    }
                }
            })
            .collect()
    }
    let mut root = Dir::default();
    let mut found = 0;
    for name in names {
        let parts: Vec<&str> = name.split('/').filter(|p| !p.is_empty() && *p != "__MACOSX").collect();
        // A zip can name an entry with thousands of `x/` segments; building
        // (and later serialising) that tree recursively would overflow.
        if parts.len() > crate::folder::MAX_DIR_DEPTH {
            continue;
        }
        let Some((last, dirs)) = parts.split_last() else { continue };
        let is_dir = name.ends_with('/');
        let mut cur = &mut root;
        for d in dirs.iter().copied().chain(is_dir.then_some(*last)) {
            if !cur.dirs.contains_key(d) {
                cur.order.push(d.to_string());
                cur.dirs.insert(d.to_string(), Dir::default());
            }
            cur = cur.dirs.get_mut(d).unwrap();
        }
        if is_dir {
            continue;
        }
        let (stem, ext) = match last.rsplit_once('.') {
            Some((s, e)) if !s.is_empty() => (s, e.to_ascii_lowercase()),
            _ => continue,
        };
        let kind = match ext.as_str() {
            "html" | "htm" => "html",
            "kmind" => "kmind",
            "md" | "txt" => "md",
            _ => continue,
        };
        found += 1;
        // `a.html` next to `a.kmind`: the second one is told apart by its extension
        let mut t = stem.to_string();
        if cur.files.contains_key(&t) || cur.dirs.contains_key(&t) {
            t = format!("{}.{}", stem, ext);
        }
        cur.order.push(t.clone());
        cur.files.insert(t, (kind.to_string(), name.clone()));
    }
    if found == 0 {
        return None;
    }
    let mut title = title.to_string();
    let top = if root.dirs.len() == 1 && root.files.is_empty() {
        let (name, only) = root.dirs.iter().next().unwrap();
        title = name.clone();
        to_json(only)
    } else {
        to_json(&root)
    };
    Some(json!({
        "format": FORMAT, "version": 1, "legacy": true, "scope": "library",
        "library": { "title": title, "kind": "legacy", "source": "" },
        "nodes": top,
    }))
}

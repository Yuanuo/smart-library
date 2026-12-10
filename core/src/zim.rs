//! Read-only access to ZIM 5 archives. No source files are modified.
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const MAX_CLUSTER: u64 = 256 * 1024 * 1024;
const MAX_STRING: usize = 1024 * 1024;

/// Archives at or above this entry count use on-demand disk binary search
/// (`Zim::open_lazy`) and a disk-backed SQLite title index (`ZimTitleStore`)
/// instead of keeping every entry and title in RAM.
pub const LARGE_ZIM_ENTRIES: usize = 100_000;

/// Small LRU-like cap for on-demand entry reads in lazy mode.
const LAZY_ENTRY_CACHE_CAP: usize = 4096;

#[derive(Debug, Clone)]
pub struct Entry {
    pub namespace: u8,
    pub path: String,
    pub title: String,
    pub mime: Option<String>,
    pub redirect: Option<u32>,
    cluster: u32,
    blob: u32,
}

impl Entry {
    pub fn is_html_article(&self) -> bool {
        is_content(self.namespace)
            && self.redirect.is_none()
            && self
                .mime
                .as_deref()
                .is_some_and(|m| m.starts_with("text/html"))
    }
}

struct LazyMeta {
    count: usize,
    paths_pos: u64,
    mimes: Vec<String>,
    entry_cache: HashMap<usize, Entry>,
}

pub struct Zim {
    file: File,
    pub entries: Vec<Entry>,
    clusters: Vec<u64>,
    file_len: u64,
    cached: Option<(u32, Vec<u8>, bool)>,
    paths: HashMap<String, usize>,
    node_ids: HashMap<String, usize>,
    lazy: Option<LazyMeta>,
}

/// Content entries sit in namespace `A` in old dumps and in `C` since libzim
/// writes ZIM 6 (the `A` namespace is deprecated). Everything the reader shows
/// as an article comes from one of the two.
fn is_content(namespace: u8) -> bool {
    namespace == b'A' || namespace == b'C'
}

fn u16le(b: &[u8]) -> u16 {
    u16::from_le_bytes(b.try_into().unwrap())
}
fn u32le(b: &[u8]) -> u32 {
    u32::from_le_bytes(b.try_into().unwrap())
}
fn u64le(b: &[u8]) -> u64 {
    u64::from_le_bytes(b.try_into().unwrap())
}
fn read_at(file: &mut File, pos: u64, buf: &mut [u8]) -> Result<(), String> {
    file.seek(SeekFrom::Start(pos))
        .and_then(|_| file.read_exact(buf))
        .map_err(|e| e.to_string())
}
/// Bytes asked for per read when scanning for a NUL. Reading a byte at a time
/// costs one syscall per character, which is what made a large ZIM (millions
/// of entries, each with a path and a title) take minutes to open.
const STRING_CHUNK: usize = 512;

fn cstring(file: &mut File) -> Result<String, String> {
    let mut out: Vec<u8> = Vec::new();
    let mut buf = [0u8; STRING_CHUNK];
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("ZIM string is not terminated".into());
        }
        let used = buf[..n].iter().position(|&c| c == 0);
        match used {
            Some(k) => {
                out.extend_from_slice(&buf[..k]);
                // leave the file exactly after the NUL
                let back = (n - k - 1) as i64;
                if back > 0 {
                    file.seek(SeekFrom::Current(-back)).map_err(|e| e.to_string())?;
                }
                if out.len() > MAX_STRING {
                    return Err("ZIM string too long".into());
                }
                return String::from_utf8(out).map_err(|e| e.to_string());
            }
            None => {
                out.extend_from_slice(&buf[..n]);
                if out.len() > MAX_STRING {
                    return Err("ZIM string too long".into());
                }
            }
        }
    }
}
// ------------------------------------------------------- entry table cache

/// Image of the parsed entry table (see [`Zim::store_entries`]).
const ENTRY_CACHE_MAGIC: &[u8; 4] = b"SLZ1";

/// A count beyond this means the cache file is damaged, not a real archive.
const MAX_CACHED_ENTRIES: usize = 50_000_000;

fn cache_put_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

struct CacheReader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> CacheReader<'a> {
    fn u8(&mut self) -> Option<u8> {
        let v = *self.b.get(self.at)?;
        self.at += 1;
        Some(v)
    }
    fn u32(&mut self) -> Option<u32> {
        let s = self.b.get(self.at..self.at + 4)?;
        self.at += 4;
        Some(u32::from_le_bytes(s.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        let s = self.b.get(self.at..self.at + 8)?;
        self.at += 8;
        Some(u64::from_le_bytes(s.try_into().ok()?))
    }
    fn string(&mut self) -> Option<String> {
        let n = self.u32()? as usize;
        let s = self.b.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        String::from_utf8(s.to_vec()).ok()
    }
}

/// The fixed 80-byte ZIM header, as far as this reader needs it.
struct Header {
    major: u16,
    minor: u16,
    count: usize,
    cluster_count: usize,
    paths_pos: u64,
    clusters_pos: u64,
    mime_pos: u64,
}

/// What a quick check of a file found. `bytes` is the file size.
pub struct ZimInfo {
    pub major: u16,
    pub minor: u16,
    pub entries: usize,
    pub clusters: usize,
    pub bytes: u64,
}

fn read_header(file: &mut File, file_len: u64) -> Result<Header, String> {
    let mut h = [0u8; 80];
    read_at(file, 0, &mut h)?;
    if u32le(&h[0..4]) != 0x044d495a {
        return Err("不是 ZIM 文件（文件头不对）".into());
    }
    // Major 6 adds extended clusters (8-byte blob offsets, flagged in the
    // cluster info byte), which `read` already handles. A minor version only
    // adds backwards-compatible things, so any 5.x or 6.x can be read: the
    // header this reader relies on is the same 80 bytes in all of them.
    let (major, minor) = (u16le(&h[4..6]), u16le(&h[6..8]));
    if !(5..=6).contains(&major) {
        return Err(format!("不支持的 ZIM 版本 {major}.{minor}（只读 5.x 与 6.x）"));
    }
    let count = u32le(&h[24..28]) as usize;
    let cluster_count = u32le(&h[28..32]) as usize;
    let paths_pos = u64le(&h[32..40]);
    let clusters_pos = u64le(&h[48..56]);
    let mime_pos = u64le(&h[56..64]);
    for (pos, n) in [(paths_pos, count), (clusters_pos, cluster_count)] {
        if pos
            .checked_add((n as u64).saturating_mul(8))
            .filter(|&v| v <= file_len)
            .is_none()
        {
            return Err("Invalid ZIM pointer table".into());
        }
    }
    if mime_pos >= file_len {
        return Err("Invalid ZIM MIME table".into());
    }
    Ok(Header { major, minor, count, cluster_count, paths_pos, clusters_pos, mime_pos })
}

fn read_mimes(file: &mut File, mime_pos: u64) -> Result<Vec<String>, String> {
    file.seek(SeekFrom::Start(mime_pos)).map_err(|e| e.to_string())?;
    let mut mimes = Vec::new();
    loop {
        let s = cstring(file)?;
        if s.is_empty() {
            break;
        }
        mimes.push(s);
        if mimes.len() > 65535 {
            return Err("Invalid ZIM MIME table".into());
        }
    }
    Ok(mimes)
}

fn read_entry_at(
    file: &mut File,
    file_len: u64,
    pos: u64,
    mimes: &[String],
) -> Result<Entry, String> {
    if pos.checked_add(12).filter(|&v| v <= file_len).is_none() {
        return Err("Invalid ZIM entry offset".into());
    }
    let mut fixed = [0u8; 16];
    read_at(file, pos, &mut fixed[..12])?;
    let mime_id = u16le(&fixed[..2]);
    let namespace = fixed[3];
    let redirect = if mime_id == 0xffff {
        Some(u32le(&fixed[8..12]))
    } else {
        None
    };
    let (cluster, blob) = if redirect.is_none() {
        file.read_exact(&mut fixed[12..16])
            .map_err(|e| e.to_string())?;
        (u32le(&fixed[8..12]), u32le(&fixed[12..16]))
    } else {
        (0, 0)
    };
    let path = cstring(file)?;
    let title = cstring(file)?;
    let mime = if redirect.is_some() {
        None
    } else {
        Some(
            mimes
                .get(mime_id as usize)
                .ok_or("Invalid MIME index")?
                .clone(),
        )
    };
    Ok(Entry {
        namespace,
        title: if title.is_empty() {
            path.clone()
        } else {
            title
        },
        path,
        mime,
        redirect,
        cluster,
        blob,
    })
}

fn read_entry_key_at(file: &mut File, file_len: u64, pos: u64) -> Result<(u8, String), String> {
    if pos.checked_add(12).filter(|&v| v <= file_len).is_none() {
        return Err("Invalid ZIM entry offset".into());
    }
    let mut fixed = [0u8; 12];
    read_at(file, pos, &mut fixed)?;
    let mime_id = u16le(&fixed[..2]);
    let namespace = fixed[3];
    if mime_id != 0xffff {
        let mut skip = [0u8; 4];
        file.read_exact(&mut skip).map_err(|e| e.to_string())?;
    }
    let path = cstring(file)?;
    Ok((namespace, path))
}

impl Zim {
    pub fn open(path: &Path) -> Result<Self, String> {
        Self::open_with(path, |_, _| true)
    }

    /// Open a ZIM archive in on-demand mode: reads only the 80-byte header, MIME
    /// table and cluster offset table. Individual entries are located via binary
    /// search on the sorted `urlPtrPos` table on disk, keeping RAM near zero even
    /// for 50-100 GB Wikipedia archives with millions of entries.
    pub fn open_lazy(path: &Path) -> Result<Self, String> {
        let mut file = File::open(path).map_err(|e| e.to_string())?;
        let file_len = file.metadata().map_err(|e| e.to_string())?.len();
        let head = read_header(&mut file, file_len)?;
        let mimes = read_mimes(&mut file, head.mime_pos)?;
        let mut ptr = vec![0; head.cluster_count.checked_mul(8).ok_or("Too many clusters")?];
        read_at(&mut file, head.clusters_pos, &mut ptr)?;
        let clusters: Vec<u64> = ptr
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| u64::from_le_bytes(*c))
            .collect();
        if clusters.iter().any(|&p| p >= file_len) {
            return Err("Invalid ZIM cluster offset".into());
        }
        Ok(Self {
            file,
            entries: Vec::new(),
            clusters,
            file_len,
            cached: None,
            paths: HashMap::new(),
            node_ids: HashMap::new(),
            lazy: Some(LazyMeta {
                count: head.count,
                paths_pos: head.paths_pos,
                mimes,
                entry_cache: HashMap::new(),
            }),
        })
    }

    /// Stream every entry of a ZIM file without keeping all entries in memory.
    /// Useful for one-time disk indexing (SQLite title DB, full-text index) on
    /// huge archives. Returns the number of entries scanned.
    pub fn scan_entries_with(
        path: &Path,
        mut progress: impl FnMut(usize, usize) -> bool,
        mut on_entry: impl FnMut(usize, &Entry) -> Result<(), String>,
    ) -> Result<usize, String> {
        let mut file = File::open(path).map_err(|e| e.to_string())?;
        let file_len = file.metadata().map_err(|e| e.to_string())?.len();
        let head = read_header(&mut file, file_len)?;
        let mimes = read_mimes(&mut file, head.mime_pos)?;
        const CHUNK_ENTRIES: usize = 16_384;
        let mut ptr_buf = vec![0u8; CHUNK_ENTRIES * 8];
        let mut i = 0usize;
        while i < head.count {
            let batch = (head.count - i).min(CHUNK_ENTRIES);
            let byte_len = batch * 8;
            read_at(&mut file, head.paths_pos + (i as u64) * 8, &mut ptr_buf[..byte_len])?;
            for (k, chunk) in ptr_buf[..byte_len].as_chunks::<8>().0.iter().enumerate() {
                let idx = i + k;
                if idx.is_multiple_of(4096) && !progress(idx, head.count) {
                    return Err("已取消".into());
                }
                let pos = u64::from_le_bytes(*chunk);
                let entry = read_entry_at(&mut file, file_len, pos, &mimes)?;
                on_entry(idx, &entry)?;
            }
            i += batch;
        }
        progress(head.count, head.count);
        Ok(head.count)
    }

    pub fn is_lazy(&self) -> bool {
        self.lazy.is_some()
    }

    pub fn entry_count(&self) -> usize {
        self.lazy.as_ref().map_or(self.entries.len(), |l| l.count)
    }

    /// Check that a file is a ZIM archive this build can read, without parsing
    /// its entries: header, pointer tables and MIME list only. The bind dialog
    /// calls this first, so 「绑定」is only enabled for a readable archive.
    pub fn probe(path: &Path) -> Result<ZimInfo, String> {
        let mut file = File::open(path).map_err(|e| e.to_string())?;
        let file_len = file.metadata().map_err(|e| e.to_string())?.len();
        let head = read_header(&mut file, file_len)?;
        let mimes = read_mimes(&mut file, head.mime_pos)?;
        if mimes.is_empty() {
            return Err("Invalid ZIM MIME table".into());
        }
        Ok(ZimInfo {
            major: head.major,
            minor: head.minor,
            entries: head.count,
            clusters: head.cluster_count,
            bytes: file_len,
        })
    }

    /// Open, using a previously stored entry table when it was made for the
    /// same `source`: a large archive takes a second or more to parse and is
    /// then read from disk as a compact table (`store_entries`) instead.
    pub fn open_with_cache(
        path: &Path,
        cache: Option<&[u8]>,
        source: &str,
        progress: impl FnMut(usize, usize) -> bool,
    ) -> Result<Self, String> {
        if let Some(data) = cache {
            if let Some(z) = Self::restore_cached(path, data, source) {
                return Ok(z);
            }
        }
        Self::open_with(path, progress)
    }

    /// The parsed entry table (plus the cluster offsets), for `store_entries`
    /// to keep on disk. `source` identifies the file (size and modification
    /// time); a cached table built for another source is ignored.
    pub fn store_entries(&self, source: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.entries.len() * 48 + 4096);
        out.extend_from_slice(ENTRY_CACHE_MAGIC);
        cache_put_str(&mut out, source);
        out.extend_from_slice(&self.file_len.to_le_bytes());
        out.extend_from_slice(&(self.clusters.len() as u32).to_le_bytes());
        for c in &self.clusters {
            out.extend_from_slice(&c.to_le_bytes());
        }
        out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for e in &self.entries {
            out.push(e.namespace);
            match &e.mime {
                Some(m) => {
                    out.push(1);
                    cache_put_str(&mut out, m);
                }
                None => out.push(0),
            }
            out.extend_from_slice(&e.cluster.to_le_bytes());
            out.extend_from_slice(&e.blob.to_le_bytes());
            match e.redirect {
                Some(r) => {
                    out.push(1);
                    out.extend_from_slice(&r.to_le_bytes());
                }
                None => out.push(0),
            }
            cache_put_str(&mut out, &e.path);
            cache_put_str(&mut out, &e.title);
        }
        out
    }

    /// Rebuild a `Zim` from `store_entries` bytes, keeping only the file open
    /// for reading clusters. `None` when the bytes are damaged, belong to
    /// another `source`, or the file changed size meanwhile.
    pub fn restore_cached(path: &Path, data: &[u8], source: &str) -> Option<Zim> {
        if data.get(..4)? != ENTRY_CACHE_MAGIC {
            return None;
        }
        let mut r = CacheReader { b: data, at: 4 };
        if r.string()? != source {
            return None;
        }
        let file_len = r.u64()?;
        let file = File::open(path).ok()?;
        if file.metadata().ok()?.len() != file_len {
            return None;
        }
        let cluster_count = r.u32()? as usize;
        if cluster_count > MAX_CACHED_ENTRIES {
            return None;
        }
        let mut clusters = Vec::with_capacity(cluster_count.min(1 << 20));
        for _ in 0..cluster_count {
            clusters.push(r.u64()?);
        }
        if clusters.iter().any(|&p| p >= file_len) {
            return None;
        }
        let count = r.u32()? as usize;
        if count > MAX_CACHED_ENTRIES {
            return None;
        }
        let mut entries = Vec::with_capacity(count.min(1 << 20));
        let mut paths = HashMap::with_capacity(count.min(1 << 20));
        let mut node_ids = HashMap::new();
        for i in 0..count {
            let namespace = r.u8()?;
            let mime = match r.u8()? {
                0 => None,
                1 => Some(r.string()?),
                _ => return None,
            };
            let cluster = r.u32()?;
            let blob = r.u32()?;
            let redirect = match r.u8()? {
                0 => None,
                1 => Some(r.u32()?),
                _ => return None,
            };
            let path = r.string()?;
            let title = r.string()?;
            if is_content(namespace) && redirect.is_none() {
                node_ids.insert(crate::node_id::derived_zim_id(&path), i);
            }
            paths.insert(format!("{}/{}", namespace as char, path), i);
            entries.push(Entry { namespace, path, title, mime, redirect, cluster, blob });
        }
        Some(Zim { file, entries, clusters, file_len, cached: None, paths, node_ids, lazy: None })
    }

    /// Open like [`Zim::open`], calling `progress(done, total)` every few
    /// thousand entries while the pointer table is parsed; returning `false`
    /// from it aborts with `已取消`. A huge archive takes a while here, so the
    /// window can show where it is and let the user give up.
    pub fn open_with(path: &Path, mut progress: impl FnMut(usize, usize) -> bool) -> Result<Self, String> {
        let mut file = File::open(path).map_err(|e| e.to_string())?;
        let file_len = file.metadata().map_err(|e| e.to_string())?.len();
        let head = read_header(&mut file, file_len)?;
        let Header { count, cluster_count, paths_pos, clusters_pos, .. } = head;
        let mimes = read_mimes(&mut file, head.mime_pos)?;
        let mut ptr = vec![0; count.checked_mul(8).ok_or("Too many entries")?];
        read_at(&mut file, paths_pos, &mut ptr)?;
        let mut entries = Vec::with_capacity(count);
        for (i, chunk) in ptr.as_chunks::<8>().0.iter().enumerate() {
            if i % 4096 == 0 && !progress(i, count) {
                return Err("已取消".into());
            }
            let pos = u64::from_le_bytes(*chunk);
            if pos.checked_add(12).filter(|&v| v <= file_len).is_none() {
                return Err("Invalid ZIM entry offset".into());
            }
            let mut fixed = [0u8; 16];
            read_at(&mut file, pos, &mut fixed[..12])?;
            let mime_id = u16le(&fixed[..2]);
            let namespace = fixed[3];
            let redirect = if mime_id == 0xffff {
                Some(u32le(&fixed[8..12]))
            } else {
                None
            };
            let (cluster, blob) = if redirect.is_none() {
                file.read_exact(&mut fixed[12..16])
                    .map_err(|e| e.to_string())?;
                (u32le(&fixed[8..12]), u32le(&fixed[12..16]))
            } else {
                (0, 0)
            };
            let path = cstring(&mut file)?;
            let title = cstring(&mut file)?;
            let mime = if redirect.is_some() {
                None
            } else {
                Some(
                    mimes
                        .get(mime_id as usize)
                        .ok_or("Invalid MIME index")?
                        .clone(),
                )
            };
            entries.push(Entry {
                namespace,
                title: if title.is_empty() {
                    path.clone()
                } else {
                    title
                },
                path,
                mime,
                redirect,
                cluster,
                blob,
            });
        }
        let mut ptr = vec![0; cluster_count.checked_mul(8).ok_or("Too many clusters")?];
        read_at(&mut file, clusters_pos, &mut ptr)?;
        let clusters: Vec<u64> = ptr.as_chunks::<8>().0.iter().map(|c| u64::from_le_bytes(*c)).collect();
        if clusters.iter().any(|&p| p >= file_len) {
            return Err("Invalid ZIM cluster offset".into());
        }
        let paths = entries
            .iter()
            .enumerate()
            .map(|(i, e)| (format!("{}/{}", e.namespace as char, e.path), i))
            .collect();
        let node_ids = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| is_content(e.namespace) && e.redirect.is_none())
            .map(|(i, e)| (crate::node_id::derived_zim_id(&e.path), i))
            .collect();
        progress(count, count);
        Ok(Self {
            file,
            entries,
            clusters,
            file_len,
            cached: None,
            paths,
            node_ids,
            lazy: None,
        })
    }
    pub fn article_indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                is_content(e.namespace)
                    && e.mime
                        .as_deref()
                        .is_some_and(|m| m.starts_with("text/html"))
            })
            .map(|(i, _)| i)
    }
    /// Retrieve a single entry by index (in-memory lookup or cached on-demand disk read).
    pub fn get_entry(&mut self, index: usize) -> Option<Entry> {
        if let Some(lazy) = self.lazy.as_mut() {
            if index >= lazy.count {
                return None;
            }
            if let Some(cached) = lazy.entry_cache.get(&index) {
                return Some(cached.clone());
            }
            let mut ptr = [0u8; 8];
            read_at(&mut self.file, lazy.paths_pos + (index as u64) * 8, &mut ptr).ok()?;
            let pos = u64::from_le_bytes(ptr);
            let entry = read_entry_at(&mut self.file, self.file_len, pos, &lazy.mimes).ok()?;
            if lazy.entry_cache.len() >= LAZY_ENTRY_CACHE_CAP {
                lazy.entry_cache.clear();
            }
            lazy.entry_cache.insert(index, entry.clone());
            Some(entry)
        } else {
            self.entries.get(index).cloned()
        }
    }

    pub fn entry_title(&mut self, index: usize) -> Option<String> {
        self.get_entry(index).map(|e| e.title)
    }

    pub fn entry_mime(&mut self, index: usize) -> Option<String> {
        self.get_entry(index).and_then(|e| e.mime)
    }

    /// Process entries in cluster order to avoid decompressing the same cluster repeatedly.
    /// In lazy mode, streams the pointer table in chunks to collect only `(cluster, blob, index)`
    /// for HTML articles without holding all entries in memory.
    pub fn article_jobs(&mut self) -> Vec<usize> {
        if let Some(lazy) = self.lazy.as_ref() {
            let count = lazy.count;
            let paths_pos = lazy.paths_pos;
            let mimes = &lazy.mimes;
            const CHUNK: usize = 16_384;
            let mut ptr_buf = vec![0u8; CHUNK * 8];
            let mut jobs: Vec<(u32, u32, usize)> = Vec::new();
            let mut i = 0usize;
            while i < count {
                let batch = (count - i).min(CHUNK);
                let byte_len = batch * 8;
                if read_at(&mut self.file, paths_pos + (i as u64) * 8, &mut ptr_buf[..byte_len]).is_err() {
                    break;
                }
                for (k, chunk) in ptr_buf[..byte_len].as_chunks::<8>().0.iter().enumerate() {
                    let pos = u64::from_le_bytes(*chunk);
                    if let Ok(e) = read_entry_at(&mut self.file, self.file_len, pos, mimes) {
                        if e.is_html_article() {
                            jobs.push((e.cluster, e.blob, i + k));
                        }
                    }
                }
                i += batch;
            }
            jobs.sort_unstable();
            return jobs.into_iter().map(|(_, _, idx)| idx).collect();
        }
        let mut jobs: Vec<_> = self.article_indices().collect();
        jobs.sort_unstable_by_key(|&i| (self.entries[i].cluster, self.entries[i].blob));
        jobs
    }

    pub fn entry_index(&mut self, path: &str) -> Option<usize> {
        if let Some(lazy) = self.lazy.as_ref() {
            let bytes = path.as_bytes();
            if bytes.len() < 2 || bytes[1] != b'/' {
                return None;
            }
            let target_ns = bytes[0];
            let target_rel = &bytes[2..];
            let paths_pos = lazy.paths_pos;
            let mut lo = 0usize;
            let mut hi = lazy.count;
            let mut ptr = [0u8; 8];
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                read_at(&mut self.file, paths_pos + (mid as u64) * 8, &mut ptr).ok()?;
                let pos = u64::from_le_bytes(ptr);
                let (ns, rel) = read_entry_key_at(&mut self.file, self.file_len, pos).ok()?;
                match (ns, rel.as_bytes()).cmp(&(target_ns, target_rel)) {
                    std::cmp::Ordering::Equal => return Some(mid),
                    std::cmp::Ordering::Less => lo = mid + 1,
                    std::cmp::Ordering::Greater => hi = mid,
                }
            }
            return None;
        }
        self.paths.get(path).copied()
    }

    /// Follow redirects (up to 32 hops) to the canonical target entry index.
    pub fn canonical_index(&mut self, index: usize) -> Option<usize> {
        let mut i = index;
        for _ in 0..32 {
            let e = self.get_entry(i)?;
            match e.redirect {
                Some(next) => i = next as usize,
                None => return Some(i),
            }
        }
        None
    }

    /// Resolve a ZIM path (`A/...` or `C/...`) through any redirects to its
    /// deterministic `node_id`.
    pub fn node_id_for_path(&mut self, path: &str) -> Option<String> {
        if let Some(idx) = self.entry_index(path) {
            if let Some(target) = self.canonical_index(idx) {
                if let Some(e) = self.get_entry(target) {
                    return Some(crate::node_id::derived_zim_id(&e.path));
                }
            }
        }
        if path.trim().is_empty() {
            return None;
        }
        Some(crate::node_id::derived_zim_id(path))
    }

    /// Look up the ZIM `"{ns}/{path}"` for a given `node_id`.
    /// Note: in lazy mode, `node_ids` is not kept in RAM; callers should query
    /// `ZimTitleStore::path_for_node_id` instead.
    pub fn path_for_node_id(&self, node_id: &str) -> Option<String> {
        let &idx = self.node_ids.get(node_id)?;
        let e = self.entries.get(idx)?;
        Some(format!("{}/{}", e.namespace as char, e.path))
    }
    /// Find the article referenced by a Wikimedia URL in this archive.
    /// `wiki_url` spells the path `/A/…`; newer archives keep content under
    /// `C/`, and spaces in the title may be written either way.
    pub fn resolve_wiki_url(&mut self, href: &str) -> Result<(String, Option<String>), String> {
        let (_, path) = wiki_url(href).ok_or("不是可匹配的维基文章链接")?;
        let escaped = path.replace('_', "%20");
        let candidates = [
            path.clone(),
            path.replacen("/A/", "/C/", 1),
            escaped.clone(),
            escaped.replacen("/A/", "/C/", 1),
        ];
        let mut last = Err("数据包中没有这篇文章".to_string());
        for p in candidates {
            match self.resolve_link("A/", &p) {
                Ok(v) => return Ok(v),
                Err(e) => last = Err(e),
            }
        }
        last
    }
    /// Resolve a relative HTML link to a readable article and its fragment.
    pub fn resolve_link(&mut self, source: &str, href: &str) -> Result<(String, Option<String>), String> {
        if !is_internal_href(href) { return Err("不是包内链接".into()); }
        let (raw_path, fragment) = href.split_once('#').map_or((href, None), |(p, f)| (p, Some(f)));
        let raw_path = raw_path.split('?').next().unwrap_or("");
        let decoded = decode_url(raw_path)?;
        if !is_internal_href(&decoded) && !decoded.is_empty() { return Err("不是包内链接".into()); }
        let path = if decoded.is_empty() {
            source.to_string()
        } else {
            let mut parts: Vec<&str> = if decoded.starts_with('/') { Vec::new() } else { source.rsplit_once('/').map(|(d, _)| d.split('/').collect()).unwrap_or_default() };
            for part in decoded.split('/') {
                match part {
                    "" | "." => {},
                    ".." => { if parts.pop().is_none() { return Err("链接超出数据包".into()); } },
                    _ => parts.push(part),
                }
            }
            parts.join("/")
        };
        let mut i = self.entry_index(&path).ok_or_else(|| format!("数据包中没有词条：{path}"))?;
        for _ in 0..32 {
            let entry = self.get_entry(i).ok_or("无效的 ZIM 重定向")?;
            if let Some(next) = entry.redirect { i = next as usize; continue; }
            if !is_content(entry.namespace) || !entry.mime.as_deref().is_some_and(|m| m.starts_with("text/html")) {
                return Err("链接目标不是可阅读的文章".into());
            }
            let target = format!("{}/{}", entry.namespace as char, entry.path);
            let fragment = fragment.filter(|f| !f.is_empty()).map(decode_url).transpose()?;
            return Ok((target, fragment));
        }
        Err("ZIM 重定向循环或层数过多".into())
    }
    pub fn article(
        &mut self,
        index: usize,
        render: Option<&crate::render::RenderOptions>,
    ) -> Result<crate::article::Article, String> {
        let entry = self.get_entry(index).ok_or("Invalid ZIM entry index")?;
        if !is_content(entry.namespace)
            || !entry
                .mime
                .as_deref()
                .is_some_and(|m| m.starts_with("text/html"))
        {
            return Err("Not a ZIM HTML article".into());
        }
        let path = format!("{}/{}", entry.namespace as char, entry.path);
        let bytes = self.read(index)?;
        let html = std::str::from_utf8(&bytes).map_err(|e| format!("Invalid HTML UTF-8: {e}"))?;
        Ok(read_zim_article(html, &path, render))
    }
    pub fn index_doc(&mut self, index: usize) -> Result<crate::library::IndexDoc, String> {
        let entry = self.get_entry(index).ok_or("Invalid ZIM entry index")?;
        let title = entry.title.clone();
        let path = format!("{}/{}", entry.namespace as char, entry.path);
        let text = self.article(index, None)?.search_view().plain;
        Ok(crate::library::IndexDoc {
            path: path.clone(),
            book: title.clone(),
            juan: 0,
            title,
            text,
            facets: vec![],
            keys: vec![(String::new(), path)],
            aliases: Vec::new(),
        })
    }
    pub fn read(&mut self, index: usize) -> Result<Vec<u8>, String> {
        let mut i = index;
        for _ in 0..32 {
            let e = self.get_entry(i).ok_or("Invalid ZIM entry index")?;
            if let Some(next) = e.redirect {
                i = next as usize;
                continue;
            }
            let (cluster, blob) = (e.cluster, e.blob as usize);
            if self.cached.as_ref().map(|c| c.0) != Some(cluster) {
                self.load_cluster(cluster)?;
            }
            let (_, data, extended) = self.cached.as_ref().unwrap();
            let width = if *extended { 8 } else { 4 };
            let read_offset = |n: usize| -> Option<usize> {
                let start = n.checked_mul(width)?;
                let b = data.get(start..start.checked_add(width)?)?;
                usize::try_from(if width == 8 {
                    u64le(b)
                } else {
                    u32le(b) as u64
                })
                .ok()
            };
            let header = read_offset(0).ok_or("Invalid ZIM blob table")?;
            if header < width * 2
                || header % width != 0
                || header > data.len()
                || blob >= header / width - 1
            {
                return Err("Invalid ZIM blob index".into());
            }
            let start = read_offset(blob).ok_or("Invalid ZIM blob offset")?;
            let end = read_offset(blob + 1).ok_or("Invalid ZIM blob offset")?;
            if start < header || start > end || end > data.len() {
                return Err("Invalid ZIM blob range".into());
            }
            return Ok(data[start..end].to_vec());
        }
        Err("ZIM redirect loop or chain too long".into())
    }
    fn load_cluster(&mut self, cluster: u32) -> Result<(), String> {
        let pos = *self
            .clusters
            .get(cluster as usize)
            .ok_or("Invalid cluster index")?;
        let end = self
            .clusters
            .iter()
            .copied()
            .filter(|&p| p > pos)
            .min()
            .unwrap_or(self.file_len);
        self.file
            .seek(SeekFrom::Start(pos))
            .map_err(|e| e.to_string())?;
        let mut info = [0];
        self.file.read_exact(&mut info).map_err(|e| e.to_string())?;
        let input = (&mut self.file).take(end - pos - 1);
        let mut reader: Box<dyn Read + '_> = match info[0] & 0x0f {
            1 => Box::new(input),
            5 => {
                Box::new(ruzstd::decoding::StreamingDecoder::new(input).map_err(|e| e.to_string())?)
            }
            n => return Err(format!("Unsupported ZIM compression method {n}")),
        };
        let mut data = Vec::new();
        reader
            .by_ref()
            .take(MAX_CLUSTER + 1)
            .read_to_end(&mut data)
            .map_err(|e| e.to_string())?;
        if data.len() as u64 > MAX_CLUSTER {
            return Err("ZIM cluster exceeds 256 MiB limit".into());
        }
        self.cached = Some((cluster, data, info[0] & 0x10 != 0));
        Ok(())
    }
}

pub use crate::zim_links::{external_url, is_internal_href};

/// Map Wikimedia article URLs to a project ID and an encoded ZIM path.
pub fn wiki_url(href: &str) -> Option<(String, String)> {
    let url = external_url(href)?;
    if url.query().is_some() { return None; }
    let host = url.host_str()?;
    let project = ["wikipedia", "wikiquote", "wikibooks", "wikisource", "wiktionary", "wikivoyage", "wikinews", "wikiversity"]
        .into_iter().find(|project| host == format!("{project}.org") || host.ends_with(&format!(".{project}.org")))?;
    let title = url.path().strip_prefix("/wiki/")?;
    let title = title.strip_prefix("Special:Search/").or_else(|| title.strip_prefix("Special%3ASearch/")).unwrap_or(title);
    if title.is_empty() || title.starts_with("Special:") || title.starts_with("Special%3A") { return None; }
    let mut path = format!("/A/{title}");
    if let Some(fragment) = url.fragment().filter(|f| !f.is_empty()) { path.push('#'); path.push_str(fragment); }
    Some((project.to_string(), path))
}

fn decode_url(s: &str) -> Result<String, String> {
    let mut out = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() { return Err("链接编码不正确".into()); }
            let hex = |b: u8| (b as char).to_digit(16).ok_or("链接编码不正确");
            out.push((hex(bytes[i + 1])? * 16 + hex(bytes[i + 2])?) as u8);
            i += 3;
        } else { out.push(bytes[i]); i += 1; }
    }
    String::from_utf8(out).map_err(|_| "链接不是有效的 UTF-8".into())
}

/// Separate the archive generator's marked attribution, retaining the actual
/// per-page wording. Unknown or unmarked content remains part of the article.
fn read_zim_article(html: &str, path: &str, render: Option<&crate::render::RenderOptions>) -> crate::article::Article {
    const START: &str = "<!--htdig_noindex-->";
    const END: &str = "<!--/htdig_noindex-->";
    let mut search_from = 0;
    while let Some(relative) = html[search_from..].find(START) {
        let start = search_from + relative;
        let content = start + START.len();
        let Some(end_relative) = html[content..].find(END) else { break };
        let end = content + end_relative;
        let text = crate::markup::parse(&html[content..end]).text();
        if text.starts_with("This article is issued from ") && text.contains("The text is licensed under ") {
            let mut body = String::with_capacity(html.len() - (end + END.len() - start));
            body.push_str(&html[..start]);
            body.push_str(&html[end + END.len()..]);
            let mut article = crate::article::read_zim_html(&body, path, render);
            article.attribution = Some(text);
            return article;
        }
        search_from = end + END.len();
    }
    crate::article::read_zim_html(html, path, render)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn separates_only_the_marked_attribution_from_the_article() {
        let source = r#"<body><p>正文 This article is issued from 正文引用</p><!--htdig_noindex--><div><div>
            This article is issued from <a href="https://example.org/oldid">Wikiquote</a>.
            The text is licensed under <a href="https://example.org/license">Creative Commons - Attribution - Sharealike</a>.
            Additional terms may apply for the media files.
        </div></div><!--/htdig_noindex--></body>"#;
        let a = read_zim_article(source, "A/example", Some(&crate::render::RenderOptions::default()));
        assert!(a.text.text.contains("正文引用"));
        assert!(!a.text.text.contains("Additional terms may apply"));
        assert!(!a.html.unwrap().contains("Additional terms may apply"));
        let footer = a.attribution.unwrap();
        assert!(footer.contains("Wikiquote"));
        assert!(footer.contains("Additional terms may apply"));

        let other = "<body><p>正文</p><!--htdig_noindex--><div>保留的其他说明</div><!--/htdig_noindex--></body>";
        let a = read_zim_article(other, "A/example", None);
        assert!(a.text.text.contains("保留的其他说明"));
        assert!(a.attribution.is_none());
        let unmarked = "<body><p>This article is issued from a book. The text is licensed under a license.</p></body>";
        let a = read_zim_article(unmarked, "A/example", None);
        assert!(a.text.text.contains("This article is issued from"));
        assert!(a.attribution.is_none());
    }

    fn fixture() -> Vec<u8> {
        fixture_ns(b'A')
    }
    fn fixture_ns(namespace: u8) -> Vec<u8> {
        let mut b = vec![0u8; 80];
        b[0..4].copy_from_slice(&0x044d495au32.to_le_bytes());
        b[4..6].copy_from_slice(&5u16.to_le_bytes());
        b[24..28].copy_from_slice(&2u32.to_le_bytes());
        b[28..32].copy_from_slice(&1u32.to_le_bytes());
        let mime = b.len() as u64;
        b.extend_from_slice(b"text/html\0\0");
        let first = b.len() as u64;
        b.extend_from_slice(&0u16.to_le_bytes());
        b.extend_from_slice(&[0, namespace]);
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice("正文\0标题\0".as_bytes());
        let redirect = b.len() as u64;
        b.extend_from_slice(&0xffffu16.to_le_bytes());
        b.extend_from_slice(&[0, namespace]);
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(b"redirect\0\0");
        let cluster = b.len() as u64;
        let html = "<html><body><p>中文内容</p></body></html>".as_bytes();
        b.push(1);
        b.extend_from_slice(&8u32.to_le_bytes());
        b.extend_from_slice(&(8u32 + html.len() as u32).to_le_bytes());
        b.extend_from_slice(html);
        let paths = b.len() as u64;
        b.extend_from_slice(&first.to_le_bytes());
        b.extend_from_slice(&redirect.to_le_bytes());
        let clusters = b.len() as u64;
        b.extend_from_slice(&cluster.to_le_bytes());
        b[32..40].copy_from_slice(&paths.to_le_bytes());
        b[48..56].copy_from_slice(&clusters.to_le_bytes());
        b[56..64].copy_from_slice(&mime.to_le_bytes());
        b
    }
    fn with_file(data: &[u8], f: impl FnOnce(&Path)) {
        let name = format!(
            "smart-library-zim-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, data).unwrap();
        f(&path);
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn reads_article_and_redirect() {
        with_file(&fixture(), |p| {
            let mut z = Zim::open(p).unwrap();
            assert_eq!(z.entry_index("A/正文"), Some(0));
            assert_eq!(z.article_jobs(), vec![0]);
            assert!(z.article(0, None).unwrap().text.plain.contains("中文内容"));
            assert_eq!(z.read(0).unwrap(), z.read(1).unwrap());
            assert_eq!(z.index_doc(0).unwrap().path, "A/正文");
            assert_eq!(z.resolve_link("A/正文", "redirect#%E7%AB%A0%E8%8A%82").unwrap(), ("A/正文".to_string(), Some("章节".to_string())));
            assert_eq!(z.resolve_link("A/正文", "#章节").unwrap().0, "A/正文");
            assert!(z.resolve_link("A/正文", "../../escape").is_err());
            assert!(z.resolve_link("A/正文", "%6aavascript:alert(1)").is_err());
            assert!(z.resolve_link("A/正文", "https://example.com/").is_err());
            assert!(z.resolve_link("A/正文", "missing").is_err());
        });
    }

    /// libzim 6 writes content under `C/`; the `A/` namespace only exists in
    /// older dumps (2023 Wikihow, for one, is all `C`).
    #[test]
    fn reads_content_in_the_c_namespace_of_newer_dumps() {
        with_file(&fixture_ns(b'C'), |p| {
            let mut z = Zim::open(p).unwrap();
            assert_eq!(z.entry_index("C/正文"), Some(0));
            assert_eq!(z.article_jobs(), vec![0]);
            assert!(z.article(0, None).unwrap().text.plain.contains("中文内容"));
            assert_eq!(z.index_doc(0).unwrap().path, "C/正文");
            assert_eq!(z.resolve_wiki_url("https://zh.wikipedia.org/wiki/正文").unwrap().0, "C/正文");
            // relative links stay in the article's namespace
            assert_eq!(z.resolve_link("C/正文", "redirect").unwrap().0, "C/正文");
        });
    }

    #[test]
    fn caches_and_restores_the_entry_table() {
        with_file(&fixture(), |p| {
            let z = Zim::open(p).unwrap();
            let data = z.store_entries("v1");
            let mut back = Zim::restore_cached(p, &data, "v1").unwrap();
            assert_eq!(back.entries.len(), z.entries.len());
            assert_eq!(back.entries[0].title, z.entries[0].title);
            assert_eq!(back.entry_index("A/正文"), Some(0));
            assert!(back.article(0, None).unwrap().text.plain.contains("中文内容"));
            // another source or a damaged file: read the archive instead
            assert!(Zim::restore_cached(p, &data, "v2").is_none());
            assert!(Zim::restore_cached(p, &data[..data.len() / 2], "v1").is_none());
            assert_eq!(Zim::open_with_cache(p, Some(&data), "v1", |_, _| true).unwrap().entries.len(), 2);
        });
    }

    #[test]
    fn probe_reads_every_minor_of_major_5_and_6_and_nothing_else() {
        with_file(&fixture(), |p| {
            let i = Zim::probe(p).unwrap();
            assert_eq!((i.major, i.minor, i.entries), (5, 0, 2));
        });
        let mut six = fixture();
        six[4..6].copy_from_slice(&6u16.to_le_bytes());
        six[6..8].copy_from_slice(&2u16.to_le_bytes());
        with_file(&six, |p| {
            let i = Zim::probe(p).unwrap();
            assert_eq!((i.major, i.minor), (6, 2));
        });
        let mut five_one = fixture();
        five_one[6..8].copy_from_slice(&1u16.to_le_bytes());
        with_file(&five_one, |p| assert!(Zim::probe(p).is_ok()));
        let mut four = fixture();
        four[4..6].copy_from_slice(&4u16.to_le_bytes());
        with_file(&four, |p| assert!(Zim::probe(p).is_err()));
    }

    #[test]
    fn open_reports_progress_and_stops_when_asked_to() {
        with_file(&fixture(), |p| {
            let mut seen = Vec::new();
            let z = Zim::open_with(p, |done, total| {
                seen.push((done, total));
                true
            })
            .unwrap();
            assert_eq!(z.entries.len(), 2);
            assert_eq!(seen.first(), Some(&(0, 2)));
            assert_eq!(seen.last(), Some(&(2, 2)));
            let cancelled = Zim::open_with(p, |_, _| false).err();
            assert_eq!(cancelled.as_deref(), Some("已取消"));
        });
    }

    #[test]
    fn preserves_safe_links_and_fragment_positions_without_changing_text() {
        let source = include_str!("../../samples/zim/links.html");
        let plain = read_zim_article(source, "A/1/2王子", None);
        let rendered = read_zim_article(source, "A/1/2王子", Some(&crate::render::RenderOptions::default()));
        assert_eq!(plain.text.plain, rendered.text.plain);
        assert_eq!(plain.text.plain, crate::article::read_article(source, "A/1/2王子", None).text.plain);
        assert_eq!(plain.anchors.get("章节"), plain.headings.iter().find(|h| h.text == "章节").map(|h| &h.lb));
        assert_eq!(plain.anchors.get("备用章节"), plain.anchors.get("章节"));
        let html = rendered.html.unwrap();
        assert!(html.contains("data-zim-href=\"../../A/%E5%BE%A1%E6%88%91\""));
        assert!(html.contains("data-zim-href=\"#章节\""));
        assert!(html.contains("data-zim-href=\"https://zh.wikipedia.org/wiki/亞瑟·叔本華\""));
        assert!(!html.contains("javascript:"));
    }

    #[test]
    fn recognizes_only_real_wikimedia_urls_and_safe_http_links() {
        let (id, path) = wiki_url("https://zh.wikipedia.org/wiki/%E5%BE%A1%E6%88%91#%E7%AB%A0").unwrap();
        assert_eq!(id, "wikipedia");
        assert_eq!(path, "/A/%E5%BE%A1%E6%88%91#%E7%AB%A0");
        assert!(wiki_url("https://zh.wikipedia.org.evil.test/wiki/x").is_none());
        assert_eq!(wiki_url("https://zh.wikipedia.org/wiki/Special:Search/test").unwrap().1, "/A/test");
        assert!(wiki_url("https://zh.wikipedia.org/wiki/x?oldid=1").is_none());
        assert!(external_url("javascript:alert(1)").is_none());
        assert!(external_url("https://user:password@example.com/").is_none());
    }

    #[test]
    #[ignore = "requires the local ZIM test packages"]
    fn reads_the_2023_wikihow_archive_in_the_c_namespace() {
        let mut z = Zim::open(Path::new(r"C:\Devx\smartLib.d\wikihow_zh_maxi_2023-01.zim")).unwrap();
        let jobs = z.article_jobs();
        // 14970 HTML articles among 276662 entries in this dump
        assert!(jobs.len() > 10_000, "只有 {} 个文章", jobs.len());
        let doc = z.index_doc(jobs[0]).unwrap();
        assert!(doc.path.starts_with("C/"));
        assert!(!doc.text.trim().is_empty());
        // the image JSON lives in a display:none span and must not be text
        let i = z.entries.iter().position(|e| e.title.contains("缓解严重头痛")).unwrap();
        let doc = z.index_doc(i).unwrap();
        assert!(!doc.text.contains("smallUrl"), "图片信息漏进了正文");
        assert!(doc.text.contains("止痛药"));
        let html = z.article(i, Some(&crate::render::RenderOptions::default())).unwrap().html.unwrap();
        assert!(!html.contains("#/File:"), "图片链接被当成了章节链接");
    }

    #[test]
    #[ignore = "requires the local ZIM test packages"]
    fn real_archives_link_articles_and_sections() {
        let mut quote = Zim::open(Path::new(r"C:\Devx\smartLib.d\wikiquote_zh_all_maxi_2021-11.zim")).unwrap();
        let (target, _) = quote.resolve_link("A/1/2王子", "../../A/%E5%BE%A1%E6%88%91").unwrap();
        assert_eq!(target, "A/御我");
        assert_eq!(quote.resolve_wiki_url("https://zh.wikiquote.org/wiki/御我").unwrap().0, "A/御我");
        assert_eq!(quote.resolve_wiki_url("https://zh.wikiquote.org/wiki/Special:Search/御我").unwrap().0, "A/御我");
        let i = quote.entry_index("A/1/2王子").unwrap();
        let a = quote.article(i, Some(&crate::render::RenderOptions::default())).unwrap();
        assert!(a.html.unwrap().contains("data-zim-href=\"../../A/%E5%BE%A1%E6%88%91\""));

        let mut books = Zim::open(Path::new(r"C:\Devx\smartLib.d\wikibooks_zh_all_maxi_2023-01.zim")).unwrap();
        assert_eq!(books.resolve_wiki_url("https://zh.wikibooks.org/wiki/.htaccess").unwrap().0, "A/.htaccess");
        assert!(books.resolve_wiki_url("https://zh.wikibooks.org/wiki/不存在的测试词条").is_err());
        let i = books.entry_index("A/.htaccess").unwrap();
        let a = books.article(i, None).unwrap();
        let (path, fragment) = books.resolve_link("A/.htaccess", "#%E6%A6%82%E8%BF%B0").unwrap();
        assert_eq!(path, "A/.htaccess");
        assert_eq!(a.anchors.get(fragment.as_deref().unwrap()), a.headings.iter().find(|h| h.text == "概述").map(|h| &h.lb));
        assert!(a.anchors.contains_key("概述"));
    }
    #[test]
    fn rejects_corrupt_headers_and_blob_ranges() {
        let mut b = fixture();
        b[0] = 0;
        with_file(&b, |p| assert!(Zim::open(p).is_err()));
        let mut b = fixture();
        b[32..40].copy_from_slice(&u64::MAX.to_le_bytes());
        with_file(&b, |p| assert!(Zim::open(p).is_err()));
        let mut b = fixture();
        let cluster_table = u64le(&b[48..56]) as usize;
        let cluster = u64le(&b[cluster_table..cluster_table + 8]) as usize;
        b[cluster + 5..cluster + 9].copy_from_slice(&u32::MAX.to_le_bytes());
        with_file(&b, |p| assert!(Zim::open(p).unwrap().read(0).is_err()));
    }
}

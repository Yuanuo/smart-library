//! Export and import of knowledge libraries (backup, restore, sharing).
//!
//! An export package is a ZIP file:
//!
//! ```text
//! manifest.json        format, library, and the tree of nodes (titles, files)
//! docs/000001.md       one Markdown file per document (names are numbers,
//!                      so special characters in titles cannot hurt)
//! files/<path>         original files of a folder library (optional)
//! docs/000002.mm.json  the data of a mind map (its .md file is the outline)
//! docs/000003.wb.json  the scene of a whiteboard (its .md file lists the texts)
//! ```
//!
//! The documents of read-only libraries (CBETA, HTML articles, folders) are
//! converted from their rendered HTML to Markdown: notes, variant readings and
//! Sanskrit pairs become footnotes (`[^1]` … `[^1]: text`), which the notes
//! reader shows as hover notes again. Importing always makes an internal
//! (notes) library.

use crate::markup::{self, Element, Node};
use crate::notes::NotesStore;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::Path;
use crate::props::Dims;

mod html_md;
mod writer;
mod import;
mod dir_export;
mod dir_extract;
mod dir_import;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod real;

pub use html_md::{html_to_md, KmindConverted, AttachFn, kmind_to_mindmap};
pub use writer::{PackageWriter, manifest};
pub use import::{Package, import_into, package_top_level_titles, import_into_with_meta, import_into_with_meta_policy, props_of, document};
pub use dir_export::{DirExportReport, export_folder_dir};
pub use dir_extract::{ConflictPolicy, PackageImportSimulation, simulate_package_import, extract_dir_package, extract_dir_package_with_policy};
pub use dir_import::{import_dir_into_notes, import_dir_into_notes_with_meta, import_dir_into_notes_with_meta_policy};
#[allow(unused_imports)]
use html_md::*;
#[allow(unused_imports)]
use writer::*;
#[allow(unused_imports)]
use import::*;
#[allow(unused_imports)]
use dir_export::*;
#[allow(unused_imports)]
use dir_extract::*;
#[allow(unused_imports)]
use dir_import::*;

/// A package is untrusted input: bound the manifest, each entry read into
/// memory, and the total extracted size so a zip bomb fails instead of
/// exhausting memory or disk.
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ENTRY_BYTES: u64 = 512 * 1024 * 1024;
const MAX_PACKAGE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

fn read_limited(mut reader: impl Read, limit: u64, what: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    reader
        .by_ref()
        .take(limit.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|e| format!("读取 {what} 失败：{e}"))?;
    if out.len() as u64 > limit {
        return Err(format!(
            "{what} 超过大小上限（{} MB）",
            limit / (1024 * 1024)
        ));
    }
    Ok(out)
}

pub const FORMAT: &str = "smart-library-export";
pub const DIR_FORMAT: &str = "smart-library-dir";

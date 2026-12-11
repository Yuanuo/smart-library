//! smart-library-core: core library of Smart Library, a local knowledge base.
//!
//! * M0a: read a CBETA `bookcase.zip` (or an unzipped directory), assemble the
//!   catalog / navigation trees / per-book table of contents (`bookcase`, ...)
//! * M0b: reading text of a volume XML with line map and anchors (`volume`)
//! * M0c: `aio` analyzer, Tantivy index and search, hit location (`analyzer`, `search`)
//! * M2: title quick search (`titles`), CBETA citations (`cite`)

pub mod ai_chat;
pub mod analyzer;
pub mod article;
pub mod attach;
pub mod backup;
pub mod sha256;
pub mod bookcase;
pub mod bookinfo;
pub mod catalog;
pub mod cite;
pub mod dict;
pub mod dict_build;
pub mod dict_import;
pub mod doctext;
pub mod dynasty;
pub mod exchange;
pub mod folder;
pub mod git_package;
pub mod history;
mod html_out;
pub mod instance_lock;
pub mod library;
pub mod mindmap;
pub mod whiteboard;
pub mod diary;
pub mod marks;
pub mod markdown;
pub mod markup;
pub mod nav;
pub mod node_id;
pub mod notes;
pub mod pinyin;
pub mod props;
pub mod render;
pub mod search;
pub mod sidecar;
pub mod snapshots;
pub mod source;
pub mod text;
pub mod titles;
pub mod toc;
pub mod volume;
pub mod zim;
pub mod zim_titles;
mod zim_links;

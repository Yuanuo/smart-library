//! AppState: node id <-> path resolution.

use super::*;

impl AppState {
    /// Get or lazily build the `NavIdMap` for a CBETA library.
    pub(crate) fn cbeta_nav_ids(&self, lib: &Library) -> Option<Arc<NavIdMap>> {
        if let Some(m) = self.cbeta_nav_ids.read().unwrap().get(&lib.id) {
            return Some(Arc::clone(m));
        }
        let bc = self.bookcase_of(lib).ok()?;
        let tree_id = if lib.tree.is_empty() { "simple" } else { lib.tree.as_str() };
        let nav = bc.nav(tree_id).ok()?;
        let map = Arc::new(NavIdMap::build(tree_id, &nav.items));
        self.cbeta_nav_ids
            .write()
            .unwrap()
            .insert(lib.id.clone(), Arc::clone(&map));
        Some(map)
    }

    pub(super) fn readonly_node_matches_disk(
        &self,
        lib: &Library,
        cid: &str,
        node: &smart_library_core::node_id::VirtualNode,
    ) -> bool {
        let Ok(folder) = self.folder(lib) else {
            return false;
        };
        let Ok(abs) = folder.abs(&node.rel) else {
            return false;
        };
        if node.is_dir {
            return abs.is_dir()
                && (!node.from_meta || folder.stored_node_id(&node.rel).as_deref() == Some(cid));
        }
        if !abs.is_file() {
            return false;
        }
        if node.from_meta {
            return folder.stored_node_id(&node.rel).as_deref() == Some(cid);
        }
        if let Some(meta_id) = folder.stored_node_id(&node.rel) {
            if meta_id != cid {
                return false;
            }
        }
        let Ok(meta) = std::fs::metadata(&abs) else {
            return false;
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        meta.len() == node.size && mtime == node.mtime
    }

    /// Resolve `(lib_id, book_id, path)` to its canonical `node_id`.
    /// Works even when external libraries are offline for deterministic ID schemes.
    pub(crate) fn resolve_to_node_id(
        &self,
        lib_id: &str,
        book_id: Option<&str>,
        path: &str,
    ) -> Option<String> {
        let lib = self.library(lib_id).ok()?;
        let path_trim = path.trim();
        match lib.kind.as_str() {
            "notes" => {
                if path_trim.is_empty() {
                    None
                } else {
                    Some(path_trim.to_string())
                }
            }
            "cbeta" => {
                if path_trim.starts_with("nav_") || node_id::is_hashed_node_id(path_trim) {
                    return Some(path_trim.to_string());
                }
                if path_trim.starts_with("@nav/") || path_trim.starts_with('/') {
                    return self
                        .cbeta_nav_ids(&lib)
                        .and_then(|m| m.id_for_key(path_trim).map(str::to_string));
                }
                if book_id.is_none() && !path_trim.is_empty() {
                    if node_id::cbeta_volume_path(path_trim).is_some() {
                        return Some(path_trim.to_string());
                    }
                    if let Ok(bc) = self.bookcase_of(&lib) {
                        if bc.book(path_trim).is_some() {
                            return Some(path_trim.to_string());
                        }
                    }
                }
                node_id::cbeta_node_id(book_id, path_trim)
            }
            "html" => {
                if path_trim.starts_with("nav_") || node_id::is_hashed_node_id(path_trim) {
                    return Some(path_trim.to_string());
                }
                if path_trim.starts_with("@nav/") || path_trim.starts_with('/') {
                    let ht = self.html_tree(&lib).ok()?;
                    return ht.nav_ids.id_for_key(path_trim).map(str::to_string);
                }
                if path_trim.is_empty() {
                    None
                } else {
                    Some(node_id::derived_html_article_id(path_trim))
                }
            }
            "zim" => {
                if path_trim.is_empty() {
                    return None;
                }
                if node_id::is_hashed_node_id(path_trim) {
                    return Some(path_trim.to_string());
                }
                if let Ok(z) = self.zim(&lib) {
                    if let Ok(mut guard) = z.lock() {
                        if let Some(id) = guard.node_id_for_path(path_trim) {
                            return Some(id);
                        }
                    }
                }
                Some(node_id::derived_zim_id(path_trim))
            }
            "folder" => {
                let rel = path_trim.replace('\\', "/");
                let rel = rel.trim_matches('/');
                if rel.is_empty() {
                    return None;
                }
                if node_id::is_hashed_node_id(rel) {
                    // Already a node_id (unless a real file/dir literally has this exact name).
                    let exists_on_disk = self
                        .folder(&lib)
                        .ok()
                        .and_then(|f| f.abs(rel).ok())
                        .is_some_and(|p| p.exists());
                    if !exists_on_disk {
                        return Some(rel.to_string());
                    }
                }
                if lib.writable && lib.remote.is_empty() {
                    let cached_id = self
                        .folder_node_indexes
                        .read()
                        .unwrap()
                        .get(&lib.id)
                        .and_then(|idx| idx.id_for_rel(rel).map(str::to_string));
                    if let Some(id) = cached_id {
                        if let Ok(folder) = self.folder(&lib) {
                            if folder.stored_node_id(rel).as_deref() == Some(id.as_str()) {
                                return Some(id);
                            }
                            self.refresh_folder_node_index(&lib);
                        } else {
                            return Some(id);
                        }
                    }
                    if !Path::new(&lib.source).is_dir() {
                        // Offline writable folder: do NOT fabricate a path hash because
                        // `.meta.json` may hold a moved/random ID; leave unmigrated until relink.
                        return None;
                    }
                    if let Ok(folder) = self.folder(&lib) {
                        if let Some(id) = folder.stored_node_id(rel) {
                            let mut map = self.folder_node_indexes.write().unwrap();
                            map.entry(lib.id.clone()).or_default().upsert(id.clone(), rel.to_string());
                            return Some(id);
                        }
                        if folder.abs(rel).ok().is_some_and(|p| p.exists()) {
                            return Some(node_id::derived_folder_id(rel));
                        }
                    }
                    None
                } else {
                    let cached = self
                        .virtual_trees
                        .read()
                        .unwrap()
                        .get(&lib.id)
                        .and_then(|vt| {
                            let id = vt.id_for_rel(rel)?.to_string();
                            let node = vt.node(&id)?.clone();
                            Some((id, node))
                        });
                    if let Some((id, node)) = cached {
                        if self.readonly_node_matches_disk(&lib, &id, &node) {
                            return Some(id);
                        }
                    } else {
                        // Lazy load virtual-tree.json if not in memory yet
                        let vt_path = self.virtual_tree_path(&lib.id);
                        if vt_path.is_file() {
                            let vt = VirtualTree::load(&vt_path);
                            let found = vt.id_for_rel(rel).and_then(|id| {
                                let node = vt.node(id)?.clone();
                                Some((id.to_string(), node))
                            });
                            self.virtual_trees.write().unwrap().insert(lib.id.clone(), vt);
                            if let Some((id, node)) = found {
                                if self.readonly_node_matches_disk(&lib, &id, &node) {
                                    return Some(id);
                                }
                            }
                        }
                    }
                    if !Path::new(&lib.source).is_dir() {
                        // Offline read-only folder without a recorded VirtualTree entry:
                        // do NOT fabricate a path hash; wait until relink.
                        return None;
                    }
                    if self.sync_readonly_virtual_tree(&lib).is_ok() {
                        if let Some(id) = self
                            .virtual_trees
                            .read()
                            .unwrap()
                            .get(&lib.id)
                            .and_then(|vt| vt.id_for_rel(rel).map(str::to_string))
                        {
                            return Some(id);
                        }
                    }
                    None
                }
            }
            _ => None,
        }
    }

    /// Resolve `(lib_id, node_id)` back to its physical `(book_id, path)`.
    pub(crate) fn resolve_from_node_id(
        &self,
        lib_id: &str,
        nid: &str,
    ) -> Option<ResolvedTarget> {
        let lib = self.library(lib_id).ok()?;
        let nid = nid.trim();
        if nid.is_empty() {
            return None;
        }
        match lib.kind.as_str() {
            "notes" => Some(ResolvedTarget {
                lib: lib.id,
                node_id: nid.to_string(),
                book_id: None,
                path: nid.to_string(),
            }),
            "cbeta" => {
                if nid.starts_with("nav_") {
                    let at_nav = self.cbeta_nav_ids(&lib)?.at_nav_for_id(nid)?;
                    return Some(ResolvedTarget {
                        lib: lib.id,
                        node_id: nid.to_string(),
                        book_id: None,
                        path: at_nav,
                    });
                }
                if let Some(xml_path) = node_id::cbeta_volume_path(nid) {
                    let book_id = smart_library_core::toc::parse_volume_path(&xml_path)
                        .map(|v| format!("{}{}", v.canon, v.number));
                    return Some(ResolvedTarget {
                        lib: lib.id,
                        node_id: nid.to_string(),
                        book_id,
                        path: xml_path,
                    });
                }
                // Check if it is a book_id (e.g. T0001)
                if let Ok(bc) = self.bookcase_of(&lib) {
                    if bc.book(nid).is_some() {
                        return Some(ResolvedTarget {
                            lib: lib.id,
                            node_id: nid.to_string(),
                            book_id: Some(nid.to_string()),
                            path: String::new(),
                        });
                    }
                    // Check help/extra static documents in nav
                    let tree_id = if lib.tree.is_empty() { "simple" } else { lib.tree.as_str() };
                    if let Ok(nav) = bc.nav(tree_id) {
                        if let Some(help_path) = find_cbeta_help_path(&nav.items, nid) {
                            return Some(ResolvedTarget {
                                lib: lib.id,
                                node_id: nid.to_string(),
                                book_id: None,
                                path: help_path,
                            });
                        }
                    }
                }
                None
            }
            "html" => {
                let ht = self.html_tree(&lib).ok()?;
                if nid.starts_with("nav_") {
                    let at_nav = ht.nav_ids.at_nav_for_id(nid)?;
                    return Some(ResolvedTarget {
                        lib: lib.id,
                        node_id: nid.to_string(),
                        book_id: None,
                        path: at_nav,
                    });
                }
                let leaf = ht.leaf_by_node_id(nid)?;
                Some(ResolvedTarget {
                    lib: lib.id,
                    node_id: nid.to_string(),
                    book_id: None,
                    path: leaf.path.clone(),
                })
            }
            "zim" => {
                let path = if let Some(store) = self.zim_title_store_if_ready(&lib) {
                    store.path_for_node_id(nid)
                } else {
                    let z = self.zim(&lib).ok()?;
                    let guard = z.lock().ok()?;
                    guard.path_for_node_id(nid)
                }?;
                Some(ResolvedTarget {
                    lib: lib.id,
                    node_id: nid.to_string(),
                    book_id: None,
                    path,
                })
            }
            "folder" => {
                if lib.writable && lib.remote.is_empty() {
                    let _ = self.ensure_folder_node_index(&lib);
                    // Also check historical alias forwarding from `virtual-tree.json` in case
                    // this library was previously read-only and had `.meta.json` ID overrides.
                    let lookup_id = {
                        let vt_alias = self
                            .virtual_trees
                            .read()
                            .unwrap()
                            .get(&lib.id)
                            .and_then(|vt| vt.alias_target(nid).map(str::to_string));
                        if let Some(target) = vt_alias {
                            target
                        } else {
                            let vt_path = self.virtual_tree_path(&lib.id);
                            if vt_path.is_file() {
                                let vt = VirtualTree::load(&vt_path);
                                let target = vt.alias_target(nid).map(str::to_string);
                                self.virtual_trees.write().unwrap().insert(lib.id.clone(), vt);
                                target.unwrap_or_else(|| nid.to_string())
                            } else {
                                nid.to_string()
                            }
                        }
                    };
                    if let Some(rel) = self
                        .folder_node_indexes
                        .read()
                        .unwrap()
                        .get(&lib.id)
                        .and_then(|idx| idx.rel_for_id(&lookup_id).map(str::to_string))
                    {
                        // Verify on disk that `rel` still belongs to `lookup_id` so an external
                        // move/replacement at the old path never returns a stale file.
                        let still_valid = self
                            .folder(&lib)
                            .ok()
                            .is_some_and(|f| f.stored_node_id(&rel).as_deref() == Some(lookup_id.as_str()));
                        if still_valid {
                            return Some(ResolvedTarget {
                                lib: lib.id,
                                node_id: lookup_id,
                                book_id: None,
                                path: rel,
                            });
                        }
                    }
                    // Refresh once in case of external edits, moves, or replacements
                    self.refresh_folder_node_index(&lib);
                    let rel = self
                        .folder_node_indexes
                        .read()
                        .unwrap()
                        .get(&lib.id)
                        .and_then(|idx| idx.rel_for_id(&lookup_id).map(str::to_string))?;
                    Some(ResolvedTarget {
                        lib: lib.id,
                        node_id: lookup_id,
                        book_id: None,
                        path: rel,
                    })
                } else {
                    let cached = self
                        .virtual_trees
                        .read()
                        .unwrap()
                        .get(&lib.id)
                        .and_then(|vt| {
                            let cid = vt.canonical_id(nid)?.to_string();
                            let node = vt.node(&cid)?.clone();
                            Some((cid, node))
                        });
                    if let Some((cid, node)) = cached {
                        if self.readonly_node_matches_disk(&lib, &cid, &node) {
                            return Some(ResolvedTarget {
                                lib: lib.id,
                                node_id: cid,
                                book_id: None,
                                path: node.rel,
                            });
                        }
                    } else {
                        let vt_path = self.virtual_tree_path(&lib.id);
                        if vt_path.is_file() {
                            let vt = VirtualTree::load(&vt_path);
                            let found = vt.canonical_id(nid).and_then(|cid| {
                                let node = vt.node(cid)?.clone();
                                Some((cid.to_string(), node))
                            });
                            self.virtual_trees.write().unwrap().insert(lib.id.clone(), vt);
                            if let Some((cid, node)) = found {
                                if self.readonly_node_matches_disk(&lib, &cid, &node) {
                                    return Some(ResolvedTarget {
                                        lib: lib.id,
                                        node_id: cid,
                                        book_id: None,
                                        path: node.rel,
                                    });
                                }
                            }
                        }
                    }
                    if self.sync_readonly_virtual_tree(&lib).is_ok() {
                        let (cid, rel) = self
                            .virtual_trees
                            .read()
                            .unwrap()
                            .get(&lib.id)
                            .and_then(|vt| {
                                let cid = vt.canonical_id(nid)?.to_string();
                                let rel = vt.rel_for_id(&cid)?.to_string();
                                Some((cid, rel))
                            })?;
                        return Some(ResolvedTarget {
                            lib: lib.id,
                            node_id: cid,
                            book_id: None,
                            path: rel,
                        });
                    }
                    None
                }
            }
            _ => None,
        }
    }
}

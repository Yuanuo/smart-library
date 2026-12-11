//! Document iteration for indexing.

use super::*;

impl FolderLibrary {
    /// Index documents for every file.
    pub fn docs<'a>(
        &'a self,
        files: &'a [FolderFile],
    ) -> impl Iterator<Item = Result<IndexDoc, String>> + 'a {
        self.docs_with_issues(files, |_| {})
    }

    pub fn docs_with_issues<'a>(
        &'a self,
        files: &'a [FolderFile],
        on_issue: impl FnMut(FolderIndexIssue) + 'a,
    ) -> impl Iterator<Item = Result<IndexDoc, String>> + 'a {
        self.docs_with_properties(files, None, on_issue)
    }

    pub fn docs_with_properties<'a>(
        &'a self,
        files: &'a [FolderFile],
        overlay: Option<&'a crate::props::Overlay>,
        mut on_issue: impl FnMut(FolderIndexIssue) + 'a,
    ) -> impl Iterator<Item = Result<IndexDoc, String>> + 'a {
        let mut meta_cache: std::collections::HashMap<String, Option<DirMeta>> = std::collections::HashMap::new();
        let mut alias_cache: std::collections::HashMap<String, Option<std::collections::BTreeMap<String, Vec<String>>>> =
            std::collections::HashMap::new();
        let mut dir_title_cache: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        files.iter().map(move |f| {
            let article = self.article_with_issue(&f.rel, None, |reason| {
                on_issue(FolderIndexIssue { path: f.rel.clone(), reason, metadata_only: true });
            });
            let a = article.inspect_err(|reason| {
                on_issue(FolderIndexIssue { path: f.rel.clone(), reason: reason.clone(), metadata_only: false });
            })?;
            let folders: Vec<&str> = {
                let mut v: Vec<&str> = f.rel.split('/').collect();
                v.pop();
                v
            };
            let mut folder_titles: Vec<String> = Vec::with_capacity(folders.len());
            let mut cur_dir = String::new();
            for part in &folders {
                if !cur_dir.is_empty() {
                    cur_dir.push('/');
                }
                cur_dir.push_str(part);
                let title = dir_title_cache
                    .entry(cur_dir.clone())
                    .or_insert_with(|| {
                        read_dir_own_title(&self.root.join(&cur_dir)).unwrap_or_else(|| (*part).to_string())
                    })
                    .clone();
                folder_titles.push(title);
            }
            let mut facets = Vec::new();
            let mut bulei = vec!["bulei".to_string()];
            bulei.extend(folder_titles.iter().take(2).cloned());
            if bulei.len() > 1 {
                facets.push(bulei);
            }
            let book = folder_titles.last().cloned().unwrap_or_else(|| {
                read_library_meta(&self.root)
                    .title
                    .or_else(|| self.root.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .unwrap_or_default()
            });
            facets.push(vec!["book".to_string(), book.clone()]);
            let ext = ext_of(&f.name);
            if !ext.is_empty() {
                facets.push(vec!["kind".to_string(), ext]);
            }
            let mut text = a.text.text;
            let (meta, local) = self.resolve_dir_meta(&folders, Some(&f.name), &mut meta_cache, |path| {
                overlay.and_then(|o| o.folder_at(path))
            });
            if let Some(dims) = meta {
                if !local.contains_key("index_content") && dims.get("index_content").and_then(|v| v.first()).is_some_and(|v| v == "off") {
                    text.clear();
                }
                apply_dir_meta_facets(&mut facets, &dims);
            }
            let mut aliases = Vec::new();
            if let Some(parent_title) = folder_titles.last() {
                let p = parent_title.trim();
                if !p.is_empty() {
                    aliases.push(p.to_string());
                }
            }
            let mut rel_dir = String::new();
            for depth in 0..=folders.len() {
                if depth > 0 {
                    if !rel_dir.is_empty() {
                        rel_dir.push('/');
                    }
                    rel_dir.push_str(folders[depth - 1]);
                }
                let entry = alias_cache.entry(rel_dir.clone()).or_insert_with(|| {
                    let p = if rel_dir.is_empty() {
                        self.root.join(DIR_META_FILE)
                    } else {
                        self.root.join(&rel_dir).join(DIR_META_FILE)
                    };
                    read_dir_meta_list_field(&p, "aliases")
                });
                if let Some(map) = entry {
                    if let Some(dir_aliases) = map.get(".") {
                        for a in dir_aliases {
                            if !aliases.iter().any(|x| x == a) {
                                aliases.push(a.clone());
                            }
                        }
                    }
                    if depth == folders.len() {
                        if let Some(file_aliases) = map.get(&f.name) {
                            for a in file_aliases {
                                if !aliases.iter().any(|x| x == a) {
                                    aliases.push(a.clone());
                                }
                            }
                        }
                    }
                }
            }
            let mut doc = IndexDoc {
                path: f.rel.clone(),
                book,
                juan: 0,
                title: f.title.clone(),
                text,
                facets,
                keys: path_keys(&f.rel),
                aliases,
            };
            crate::props::apply_index_dims(&mut doc, local);
            if let Some(o) = overlay {
                o.apply_aliases(&mut doc);
            }
            Ok(doc)
        })
    }
}

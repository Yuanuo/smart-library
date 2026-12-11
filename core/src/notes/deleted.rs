//! Deleted subtree snapshots (flatten / rebuild).

use super::*;

/// A deleted note and everything below it, as kept for the trash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeletedNode {
    pub id: i64,
    pub title: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub position: i64,
    #[serde(default)]
    pub children: Vec<DeletedNode>,
}

/// The properties, tags and other names of one deleted note (kept apart from
/// the tree: the note store does not know them).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeletedMeta {
    /// the note's id before it was deleted
    pub id: i64,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub props: Dims,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// A deleted subtree together with where it stood: the snapshot's content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeletedTree {
    pub format: String,
    /// the titles from the top of the library down to the parent: restoring a
    /// missing level makes a new (empty) note with that title
    #[serde(default)]
    pub path: Vec<String>,
    /// snapshots of the first version: the parent and ancestor ids, used when
    /// `path` is empty (they are not filled in any more)
    #[serde(default)]
    pub parent: Option<i64>,
    #[serde(default)]
    pub ancestors: Vec<i64>,
    /// properties / tags / other names, by the note's old id
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub meta: Vec<DeletedMeta>,
    pub root: DeletedNode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct FlatDeletedNode {
    pub(super) id: i64,
    pub(super) parent_id: Option<i64>,
    pub(super) title: String,
    #[serde(default)]
    pub(super) content: String,
    #[serde(default)]
    pub(super) content_type: String,
    #[serde(default)]
    pub(super) position: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct FlatDeletedTree {
    pub(super) format: String,
    #[serde(default)]
    pub(super) path: Vec<String>,
    #[serde(default)]
    pub(super) parent: Option<i64>,
    #[serde(default)]
    pub(super) ancestors: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) meta: Vec<DeletedMeta>,
    pub(super) flat_nodes: Vec<FlatDeletedNode>,
}

pub(super) fn deleted_node_depth(node: &DeletedNode) -> usize {
    let mut stack = vec![(node, 1usize)];
    let mut max_d = 1usize;
    while let Some((cur, d)) = stack.pop() {
        if d > max_d {
            max_d = d;
        }
        for c in &cur.children {
            stack.push((c, d + 1));
        }
    }
    max_d
}

pub(super) fn flatten_deleted_tree(root: &DeletedNode) -> Vec<FlatDeletedNode> {
    let mut out = Vec::new();
    let mut stack: Vec<(Option<i64>, &DeletedNode)> = vec![(None, root)];
    while let Some((parent_id, node)) = stack.pop() {
        out.push(FlatDeletedNode {
            id: node.id,
            parent_id,
            title: node.title.clone(),
            content: node.content.clone(),
            content_type: node.content_type.clone(),
            position: node.position,
        });
        for c in node.children.iter().rev() {
            stack.push((Some(node.id), c));
        }
    }
    out
}

pub(super) fn rebuild_flat_tree(nodes: Vec<FlatDeletedNode>) -> Result<DeletedNode, String> {
    if nodes.is_empty() {
        return Err("删除快照里没有节点".into());
    }
    let root_id = nodes[0].id;
    let mut by_parent: HashMap<Option<i64>, Vec<FlatDeletedNode>> = HashMap::new();
    for n in nodes {
        by_parent.entry(n.parent_id).or_default().push(n);
    }
    let root_flat = by_parent
        .get_mut(&None)
        .and_then(|v| {
            v.iter()
                .position(|n| n.id == root_id)
                .map(|idx| v.remove(idx))
        })
        .ok_or("删除快照缺少根节点")?;

    // Collect nodes in BFS/DFS order so reversing gives a strict bottom-up
    // order (every child is built before its parent) without recursion.
    let mut order: Vec<(FlatDeletedNode, Vec<i64>)> = Vec::new();
    let mut stack: Vec<FlatDeletedNode> = vec![root_flat];
    while let Some(cur) = stack.pop() {
        let cid = cur.id;
        let children = by_parent.remove(&Some(cid)).unwrap_or_default();
        let child_ids: Vec<i64> = children.iter().map(|c| c.id).collect();
        order.push((cur, child_ids));
        for c in children.into_iter().rev() {
            stack.push(c);
        }
    }

    let mut built: HashMap<i64, DeletedNode> = HashMap::with_capacity(order.len());
    for (flat, child_ids) in order.into_iter().rev() {
        let mut children = Vec::with_capacity(child_ids.len());
        for cid in child_ids {
            if let Some(child) = built.remove(&cid) {
                children.push(child);
            }
        }
        built.insert(
            flat.id,
            DeletedNode {
                id: flat.id,
                title: flat.title,
                content: flat.content,
                content_type: flat.content_type,
                position: flat.position,
                children,
            },
        );
    }
    built.remove(&root_id).ok_or_else(|| "删除快照重建根节点失败".into())
}

impl DeletedTree {
    pub fn encode(&self) -> Result<String, String> {
        // Use a flat parent-linked representation for deep trees so JSON nesting
        // stays O(1) and never hits `serde_json`'s default 128 recursion limit.
        if deleted_node_depth(&self.root) > 32 {
            let flat = FlatDeletedTree {
                format: self.format.clone(),
                path: self.path.clone(),
                parent: self.parent,
                ancestors: self.ancestors.clone(),
                meta: self.meta.clone(),
                flat_nodes: flatten_deleted_tree(&self.root),
            };
            return serde_json::to_string(&flat).map_err(|e| format!("删除快照写入失败：{}", e));
        }
        serde_json::to_string(self).map_err(|e| format!("删除快照写入失败：{}", e))
    }

    pub fn decode(text: &str) -> Result<Self, String> {
        let v: serde_json::Value = serde_json::from_str(text).map_err(|e| format!("删除快照格式不对：{}", e))?;
        if v.get("flat_nodes").is_some() {
            let flat: FlatDeletedTree = serde_json::from_value(v).map_err(|e| format!("删除快照格式不对：{}", e))?;
            if flat.format != DELETED_FORMAT {
                return Err("这不是已删除笔记的快照".into());
            }
            let root = rebuild_flat_tree(flat.flat_nodes)?;
            return Ok(DeletedTree {
                format: flat.format,
                path: flat.path,
                parent: flat.parent,
                ancestors: flat.ancestors,
                meta: flat.meta,
                root,
            });
        }
        let tree: DeletedTree = serde_json::from_value(v).map_err(|e| format!("删除快照格式不对：{}", e))?;
        if tree.format != DELETED_FORMAT {
            return Err("这不是已删除笔记的快照".into());
        }
        Ok(tree)
    }

    /// How many notes it holds (the root included).
    pub fn len(&self) -> usize {
        fn count(n: &DeletedNode) -> usize {
            1 + n.children.iter().map(count).sum::<usize>()
        }
        count(&self.root)
    }

    /// A deleted tree always holds its root, so this is never true; it exists
    /// because clippy asks for it next to `len`.
    pub fn is_empty(&self) -> bool {
        false
    }
}

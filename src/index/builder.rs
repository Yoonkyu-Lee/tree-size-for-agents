use super::memory::{compare_names, Node};
use super::{flags, Kind, MemoryIndex, Meta, NodeId};
use std::collections::HashMap;

const NONE: NodeId = NodeId::MAX;

/// One observed path. Use the same `file_id` for every path of a hardlinked file.
pub struct Entry {
    pub parent: Option<NodeId>,
    pub name: String,
    pub kind: Kind,
    pub flags: u32,
    pub logical: u64,
    pub allocated: u64,
    pub created: i64,
    pub modified: i64,
    pub file_id: u64,
    /// Confirmed total link count, or zero if unknown.
    pub links: u32,
}

/// Build an immutable snapshot for tests or scanners.
///
/// Call [Self::new], then [Self::push] for each path. IDs start at zero and follow
/// insertion order, so a parent may be referenced before it is pushed.
/// Supply exactly one parentless directory and a consistent size per `file_id`.
/// Call [Self::build] to obtain a [MemoryIndex] implementing [super::Index].
pub struct IndexBuilder {
    meta: Meta,
    nodes: Vec<Node>,
    names: String,
}

impl IndexBuilder {
    pub fn new(meta: Meta) -> Self {
        Self {
            meta,
            nodes: Vec::new(),
            names: String::new(),
        }
    }

    pub(crate) fn reserve(&mut self, nodes: usize, name_bytes: usize) {
        self.nodes.reserve_exact(nodes);
        self.names.reserve_exact(name_bytes);
    }

    /// Append a path and return its ID.
    pub fn push(&mut self, entry: Entry) -> Result<NodeId, String> {
        let id = u32::try_from(self.nodes.len()).map_err(|_| "too many nodes")?;
        if id == NONE {
            return Err("too many nodes".into());
        }
        let name_end = self.names.len().saturating_add(entry.name.len());
        if name_end > u32::MAX as usize {
            return Err("name pool exceeds 4 GiB".into());
        }
        if entry.parent.is_some()
            && (entry.name.is_empty() || entry.name.contains(['/', '\\', '\0']))
        {
            return Err("invalid path component".into());
        }
        let is_file = entry.kind == Kind::File;
        self.nodes.push(Node {
            logical: if is_file { entry.logical } else { 0 },
            allocated: if is_file { entry.allocated } else { 0 },
            created: entry.created,
            modified: entry.modified,
            newest: if is_file { entry.modified } else { 0 },
            file_id: entry.file_id,
            parent: entry.parent.unwrap_or(NONE),
            kind: match entry.kind {
                Kind::File => 0,
                Kind::Dir => 1,
                Kind::Link => 2,
            },
            flags: entry.flags,
            links: if is_file { entry.links } else { 1 },
            name_start: self.names.len() as u32,
            name_len: entry.name.len() as u32,
            ..Node::default()
        });
        self.names.push_str(&entry.name);
        Ok(id)
    }

    /// Validate the tree, aggregate directory statistics, and freeze the snapshot.
    pub fn build(self) -> Result<MemoryIndex, String> {
        self.finish(None)
    }

    /// The MFT scanner emits each path from the corresponding occupied slot.
    pub(crate) fn build_from_mft(self, slots: u32) -> Result<MemoryIndex, String> {
        let mut paths = vec![0u8; slots as usize];
        for node in &self.nodes {
            if node.kind() == Kind::File {
                let count = paths
                    .get_mut(mft_slot(node.file_id))
                    .ok_or("file ID outside MFT")?;
                *count = (*count + 1).min(2);
            }
        }
        self.finish(Some(paths))
    }

    fn finish(mut self, mft_paths: Option<Vec<u8>>) -> Result<MemoryIndex, String> {
        let root = self.link_parents()?;
        let children = self.sorted_children();
        let (order, depth) = traversal(&self.nodes, &children, root)?;
        let mut heavy = vec![NONE; self.nodes.len()];
        let mut subtree_sizes = vec![1u32; self.nodes.len()];
        for &id in order.iter().rev().take(order.len() - 1) {
            let parent = self.nodes[id as usize].parent as usize;
            let largest = heavy[parent];
            if largest == NONE || subtree_sizes[id as usize] > subtree_sizes[largest as usize] {
                heavy[parent] = id;
            }
            subtree_sizes[parent] += subtree_sizes[id as usize];
        }
        drop(subtree_sizes);
        let mut heads = vec![root; self.nodes.len()];
        for &id in order.iter().skip(1) {
            let parent = self.nodes[id as usize].parent as usize;
            heads[id as usize] = if heavy[parent] == id {
                heads[parent]
            } else {
                id
            };
        }
        drop(heavy);

        let groups = self.aggregate(&order, &depth, &heads, mft_paths.as_deref())?;
        self.meta.nodes = self.nodes.len() as u64;
        Ok(MemoryIndex {
            meta: self.meta,
            root,
            nodes: self.nodes,
            names: self.names,
            children,
            groups,
        })
    }

    fn link_parents(&mut self) -> Result<NodeId, String> {
        let mut root = NONE;
        for id in 0..self.nodes.len() {
            let node = self.nodes[id];
            if node.parent == NONE {
                if root != NONE || node.kind() != Kind::Dir {
                    return Err("expected exactly one directory root".into());
                }
                root = id as NodeId;
            } else {
                let parent = self
                    .nodes
                    .get_mut(node.parent as usize)
                    .ok_or("unknown parent ID")?;
                if parent.kind() != Kind::Dir {
                    return Err("parent is not a directory".into());
                }
                parent.child_len += 1;
            }
        }
        if root == NONE {
            return Err("missing root directory".into());
        }
        Ok(root)
    }

    fn sorted_children(&mut self) -> Vec<NodeId> {
        let mut position = 0;
        for node in &mut self.nodes {
            node.child_start = position;
            position += node.child_len;
            node.child_len = 0;
        }
        let mut children = vec![0; position as usize];
        for id in 0..self.nodes.len() {
            let parent = self.nodes[id].parent;
            if parent != NONE {
                let parent = &mut self.nodes[parent as usize];
                children[(parent.child_start + parent.child_len) as usize] = id as NodeId;
                parent.child_len += 1;
            }
        }
        let workers = if self.nodes.len() >= 100_000 {
            std::thread::available_parallelism().map_or(1, |count| count.get().min(4))
        } else {
            1
        };
        if workers == 1 {
            sort_children(&mut children, &self.nodes, &self.nodes, &self.names);
        } else {
            let nodes = &self.nodes;
            let names = &self.names;
            std::thread::scope(|scope| {
                let mut remaining = children.as_mut_slice();
                for group in nodes.chunks(nodes.len().div_ceil(workers)) {
                    let len: usize = group.iter().map(|node| node.child_len as usize).sum();
                    let (part, rest) = remaining.split_at_mut(len);
                    remaining = rest;
                    scope.spawn(move || sort_children(part, group, nodes, names));
                }
            });
        }
        children
    }

    fn aggregate(
        &mut self,
        order: &[NodeId],
        depth: &[u32],
        heads: &[NodeId],
        mft_paths: Option<&[u8]>,
    ) -> Result<Vec<NodeId>, String> {
        let mut files: HashMap<u64, FileGroup> = HashMap::new();
        let mut duplicates = vec![(0u64, 0u64); self.nodes.len()];
        let mut previous = vec![NONE; self.nodes.len()];
        let mut repeated_paths = vec![NONE; self.nodes.len()];
        for &id in order {
            let node = self.nodes[id as usize];
            if node.kind() != Kind::File {
                continue;
            }
            if mft_paths.is_some_and(|paths| paths[mft_slot(node.file_id)] == 1) {
                if node.links == 1 {
                    self.nodes[id as usize].reclaimable = node.allocated;
                }
                continue;
            }
            let file = files.entry(node.file_id).or_insert(FileGroup {
                last: NONE,
                ancestor: id,
                count: 0,
                paths: 0,
                confirmed: node.links,
            });
            let mut distinct = true;
            if file.last != NONE {
                let last = self.nodes[file.last as usize];
                if (node.logical, node.allocated) != (last.logical, last.allocated) {
                    return Err(format!("inconsistent sizes for file ID {}", node.file_id));
                }
                // In DFS order, links within any subtree are consecutive. For k links
                // in that subtree, k - 1 adjacent pairs have their LCA there.
                let shared = lca(&self.nodes, depth, heads, id, file.last) as usize;
                add(&mut duplicates[shared].0, node.logical)?;
                add(&mut duplicates[shared].1, node.allocated)?;
                // Identical sibling names are consecutive in the DFS order.
                // Repeated observations of one path cannot account for a missing link.
                distinct = node.parent != last.parent
                    || self.names[node.names()] != self.names[last.names()];
                if !distinct {
                    let first = repeated_paths[file.last as usize];
                    repeated_paths[id as usize] = if first == NONE { file.last } else { first };
                }
                if distinct && depth[shared] < depth[file.ancestor as usize] {
                    file.ancestor = shared as NodeId;
                }
                previous[id as usize] = file.last;
            }
            if file.confirmed != node.links {
                file.confirmed = 0;
            }
            file.last = id;
            file.count += 1;
            file.paths += u32::from(distinct);
        }

        let mut groups = Vec::new();
        for file in files.into_values() {
            if file.paths == file.confirmed {
                let allocated = self.nodes[file.last as usize].allocated;
                add(
                    &mut self.nodes[file.ancestor as usize].reclaimable,
                    allocated,
                )?;
            }
            if file.count > 1 {
                let start = groups.len() as u32;
                let mut id = file.last;
                while id != NONE {
                    let node = &mut self.nodes[id as usize];
                    node.group_start = start;
                    node.group_len = file.count;
                    if node.links == 1 && file.paths > 1 {
                        // A single confirmed link is incompatible with multiple observed paths.
                        node.links = 0;
                    }
                    groups.push(id);
                    id = previous[id as usize];
                }
            }
        }
        for &id in order.iter().rev() {
            let node = &mut self.nodes[id as usize];
            node.logical -= duplicates[id as usize].0;
            node.allocated -= duplicates[id as usize].1;
            let node = *node;
            if node.parent == NONE {
                continue;
            }
            let parent = &mut self.nodes[node.parent as usize];
            add(&mut parent.logical, node.logical)?;
            add(&mut parent.allocated, node.allocated)?;
            add(&mut parent.reclaimable, node.reclaimable)?;
            parent.files += node.files
                + u64::from(node.kind() == Kind::File && repeated_paths[id as usize] == NONE);
            parent.dirs += node.dirs + u64::from(node.kind() == Kind::Dir);
            if node.newest != 0 && (parent.newest == 0 || node.newest > parent.newest) {
                parent.newest = node.newest;
            }
            parent.flags |= node.flags & flags::INCOMPLETE;
        }
        for (id, original) in repeated_paths.into_iter().enumerate() {
            if original != NONE {
                self.nodes[id].reclaimable = self.nodes[original as usize].reclaimable;
            }
        }
        Ok(groups)
    }
}

fn mft_slot(file_id: u64) -> usize {
    (file_id & 0x0000_ffff_ffff_ffff) as usize
}

fn sort_children(children: &mut [NodeId], group: &[Node], nodes: &[Node], names: &str) {
    let base = group.first().map_or(0, |node| node.child_start as usize);
    for node in group {
        let range = node.children();
        children[range.start - base..range.end - base].sort_unstable_by(|&a, &b| {
            let a = &names[nodes[a as usize].names()];
            let b = &names[nodes[b as usize].names()];
            compare_names(a, b).then_with(|| a.cmp(b))
        });
    }
}

struct FileGroup {
    last: NodeId,
    ancestor: NodeId,
    count: u32,
    paths: u32,
    confirmed: u32,
}

fn traversal(
    nodes: &[Node],
    children: &[NodeId],
    root: NodeId,
) -> Result<(Vec<NodeId>, Vec<u32>), String> {
    let mut order = Vec::with_capacity(nodes.len());
    let mut depth = vec![0u32; nodes.len()];
    let mut pending = vec![root];
    while let Some(id) = pending.pop() {
        order.push(id);
        for &child in children[nodes[id as usize].children()].iter().rev() {
            depth[child as usize] = depth[id as usize] + 1;
            pending.push(child);
        }
    }
    if order.len() != nodes.len() {
        return Err("parent cycle disconnected from root".into());
    }
    Ok((order, depth))
}

fn lca(nodes: &[Node], depth: &[u32], heads: &[NodeId], mut a: NodeId, mut b: NodeId) -> NodeId {
    while heads[a as usize] != heads[b as usize] {
        let a_head = heads[a as usize];
        let b_head = heads[b as usize];
        if depth[a_head as usize] > depth[b_head as usize] {
            a = nodes[a_head as usize].parent;
        } else {
            b = nodes[b_head as usize].parent;
        }
    }
    if depth[a as usize] < depth[b as usize] {
        a
    } else {
        b
    }
}

fn add(total: &mut u64, value: u64) -> Result<(), String> {
    *total = total.checked_add(value).ok_or("size overflows u64")?;
    Ok(())
}

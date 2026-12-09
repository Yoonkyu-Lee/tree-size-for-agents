use super::{Index, Kind, Meta, NodeId, Stat};
use std::cmp::Ordering;
use std::ops::Range;

#[derive(Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
pub(super) struct Node {
    pub logical: u64,
    pub allocated: u64,
    pub reclaimable: u64,
    pub files: u64,
    pub dirs: u64,
    pub created: i64,
    pub modified: i64,
    pub newest: i64,
    pub file_id: u64,
    pub parent: u32,
    pub kind: u32,
    pub flags: u32,
    pub links: u32,
    pub name_start: u32,
    pub name_len: u32,
    pub child_start: u32,
    pub child_len: u32,
    pub group_start: u32,
    pub group_len: u32,
}

impl Node {
    pub(super) fn kind(self) -> Kind {
        match self.kind {
            0 => Kind::File,
            1 => Kind::Dir,
            _ => Kind::Link,
        }
    }

    pub(super) fn names(self) -> Range<usize> {
        range(self.name_start, self.name_len)
    }

    pub(super) fn children(self) -> Range<usize> {
        range(self.child_start, self.child_len)
    }

    pub(super) fn group(self) -> Range<usize> {
        range(self.group_start, self.group_len)
    }
}

fn range(start: u32, len: u32) -> Range<usize> {
    start as usize..(start as usize).saturating_add(len as usize)
}

/// An immutable in-memory index produced by [super::IndexBuilder].
pub struct MemoryIndex {
    pub(super) meta: Meta,
    pub(super) root: NodeId,
    pub(super) nodes: Vec<Node>,
    pub(super) names: String,
    pub(super) children: Vec<NodeId>,
    pub(super) groups: Vec<NodeId>,
}

impl MemoryIndex {
    pub(crate) fn compact_names(&mut self) {
        let mut offsets = std::collections::HashMap::new();
        let mut names = String::new();
        for node in &mut self.nodes {
            let name = &self.names[node.names()];
            node.name_start = *offsets.entry(name).or_insert_with(|| {
                let offset = names.len() as u32;
                names.push_str(name);
                offset
            });
        }
        self.names = names;
    }
}

pub(super) trait Arrays: Send + Sync {
    fn meta_ref(&self) -> &Meta;
    fn root_id(&self) -> NodeId;
    fn nodes(&self) -> &[Node];
    fn names(&self) -> &[u8];
    fn child_ids(&self) -> &[NodeId];
    fn group_ids(&self) -> &[NodeId];
}

impl Arrays for MemoryIndex {
    fn meta_ref(&self) -> &Meta {
        &self.meta
    }
    fn root_id(&self) -> NodeId {
        self.root
    }
    fn nodes(&self) -> &[Node] {
        &self.nodes
    }
    fn names(&self) -> &[u8] {
        self.names.as_bytes()
    }
    fn child_ids(&self) -> &[NodeId] {
        &self.children
    }
    fn group_ids(&self) -> &[NodeId] {
        &self.groups
    }
}

impl<T: Arrays> Index for T {
    fn meta(&self) -> &Meta {
        self.meta_ref()
    }

    fn root(&self) -> NodeId {
        self.root_id()
    }

    fn stat(&self, id: NodeId) -> Stat {
        let node = self.nodes().get(id as usize).copied().unwrap_or(Node {
            parent: NodeId::MAX,
            kind: 2,
            flags: super::flags::INCOMPLETE,
            ..Node::default()
        });
        Stat {
            id,
            parent: (node.parent < self.len() && node.parent != id).then_some(node.parent),
            kind: node.kind(),
            flags: node.flags,
            logical: node.logical,
            allocated: node.allocated,
            reclaimable: node.reclaimable,
            files: node.files,
            dirs: node.dirs,
            created: node.created,
            modified: node.modified,
            newest: node.newest,
            file_id: node.file_id,
            links: node.links,
        }
    }

    fn name(&self, id: NodeId) -> &str {
        self.nodes()
            .get(id as usize)
            .and_then(|node| self.names().get(node.names()))
            .and_then(|name| std::str::from_utf8(name).ok())
            .unwrap_or_default()
    }

    fn path(&self, mut id: NodeId) -> String {
        let mut parts = Vec::new();
        while id != self.root() {
            if id >= self.len() || parts.len() == self.nodes().len() {
                return String::new();
            }
            parts.push(self.name(id));
            id = self.nodes()[id as usize].parent;
        }
        let mut path = self.meta().volume.clone();
        path.push('\\');
        for part in parts.into_iter().rev() {
            if !path.ends_with('\\') {
                path.push('\\');
            }
            path.push_str(part);
        }
        path
    }

    fn children(&self, id: NodeId) -> &[NodeId] {
        self.nodes()
            .get(id as usize)
            .and_then(|node| self.child_ids().get(node.children()))
            .filter(|children| {
                children.iter().all(|&child| {
                    self.nodes()
                        .get(child as usize)
                        .is_some_and(|node| node.parent == id && child != id)
                })
            })
            .unwrap_or_default()
    }

    fn child(&self, id: NodeId, name: &str) -> Option<NodeId> {
        let node = self.nodes().get(id as usize)?;
        let children = self.child_ids().get(node.children())?;
        let first =
            children.partition_point(|&child| compare_names(self.name(child), name).is_lt());
        let mut matches = children[first..]
            .iter()
            .copied()
            .take_while(|&child| compare_names(self.name(child), name).is_eq())
            .filter(|&child| {
                child != id
                    && self
                        .nodes()
                        .get(child as usize)
                        .is_some_and(|node| node.parent == id)
            });
        let first = matches.next()?;
        if self.name(first) == name {
            return Some(first);
        }
        Some(
            matches
                .find(|&child| self.name(child) == name)
                .unwrap_or(first),
        )
    }

    fn resolve(&self, path: &str) -> Option<NodeId> {
        let mut parts = path.split(['/', '\\']).filter(|part| !part.is_empty());
        if !compare_names(parts.next()?, &self.meta().volume).is_eq() {
            return None;
        }
        parts.try_fold(self.root(), |id, part| self.child(id, part))
    }

    fn same_file(&self, id: NodeId) -> Vec<NodeId> {
        let Some(node) = self.nodes().get(id as usize) else {
            return Vec::new();
        };
        if node.links == 1 {
            return vec![id];
        }
        self.group_ids()
            .get(node.group())
            .filter(|group| !group.is_empty() && group.iter().all(|&member| member < self.len()))
            .map_or_else(|| vec![id], <[NodeId]>::to_vec)
    }

    fn len(&self) -> u32 {
        self.nodes().len() as u32
    }
}

pub(super) fn compare_names(left: &str, right: &str) -> Ordering {
    if left.is_ascii() && right.is_ascii() {
        return left
            .bytes()
            .map(|byte| byte.to_ascii_uppercase())
            .cmp(right.bytes().map(|byte| byte.to_ascii_uppercase()));
    }
    left.chars()
        .map(uppercase)
        .cmp(right.chars().map(uppercase))
}

fn uppercase(character: char) -> char {
    let mut upper = character.to_uppercase();
    let first = upper.next().unwrap_or(character);
    if upper.next().is_some() {
        character
    } else {
        first
    }
}

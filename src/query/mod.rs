//! Index 위의 질의: top, tree, find, types, explain. 출력 예산과 커서 포함. (W2)

pub mod presentation;

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::Path;

use globset::GlobMatcher;
use serde_json::{json, Value};

use crate::index::{flags, Index, Kind, NodeId, Stat};
use presentation::{age_days, human, stat_json, utc};

#[derive(Clone, Copy, Debug)]
pub enum Order {
    Allocated,
    Reclaimable,
    Files,
}

impl Order {
    fn value(self, stat: Stat) -> u64 {
        match self {
            Self::Allocated => stat.allocated,
            Self::Reclaimable => stat.reclaimable,
            Self::Files => stat.files,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct NodeRow {
    pub allocated: u64,
    id: NodeId,
    depth: Option<u32>,
    sort_value: u64,
}

impl NodeRow {
    fn new(stat: Stat, depth: Option<u32>, sort_value: u64) -> Self {
        Self {
            allocated: stat.allocated,
            id: stat.id,
            depth,
            sort_value,
        }
    }

    pub fn json(self, index: &dyn Index, reference: i64) -> Value {
        let stat = index.stat(self.id);
        let path = index.path(stat.id);
        let mut row = json!({
            "id": presentation::item_id("path", path.to_ascii_lowercase()),
            "path": path,
            "kind": presentation::kind_name(stat.kind),
            "allocated": stat.allocated,
            "allocated_h": human(stat.allocated),
            "reclaimable": stat.reclaimable,
            "reclaimable_h": human(stat.reclaimable),
            "files": stat.files,
            "newest": utc(stat.newest),
            "age_days": age_days(stat.newest, reference),
        });
        if let Some(depth) = self.depth {
            row["id"] = json!(stat.id);
            row["depth"] = json!(depth);
            row["parent"] = json!(stat.parent);
        }
        if stat.flags & flags::INCOMPLETE != 0 {
            row["incomplete"] = json!(true);
        }
        row
    }
}

pub fn top(index: &dyn Index, scope: NodeId, order: Order, kind: Option<Kind>) -> Vec<NodeRow> {
    let mut rows: Vec<_> = children_stats(index, scope)
        .filter(|stat| kind.is_none_or(|kind| kind == stat.kind))
        .map(|stat| NodeRow::new(stat, None, order.value(stat)))
        .collect();
    rows.sort_unstable_by_key(|row| (Reverse(row.sort_value), row.id));
    rows
}

pub fn tree(index: &dyn Index, scope: NodeId, depth: usize, min_size: u64) -> Vec<NodeRow> {
    let mut rows = Vec::new();
    let mut pending = vec![(index.stat(scope), 0_u32)];
    while let Some((stat, level)) = pending.pop() {
        rows.push(NodeRow::new(stat, Some(level), stat.allocated));
        if (level as usize) < depth && stat.kind == Kind::Dir {
            let mut children: Vec<_> = children_stats(index, stat.id)
                .filter(|child| child.allocated >= min_size)
                .collect();
            children.sort_unstable_by_key(|child| (Reverse(child.allocated), child.id));
            pending.extend(children.into_iter().rev().map(|child| (child, level + 1)));
        }
    }
    rows
}

#[derive(Default)]
pub struct Find<'a> {
    pub min_size: u64,
    pub older_than: Option<i64>,
    pub newer_than: Option<i64>,
    pub extensions: &'a [String],
    pub name: Option<&'a GlobMatcher>,
    pub kind: Option<Kind>,
}

pub fn find(index: &dyn Index, scope: NodeId, options: &Find<'_>) -> Vec<NodeRow> {
    let mut rows = Vec::new();
    for stat in descendants(index, scope) {
        if stat.allocated < options.min_size
            || options.kind.is_some_and(|kind| kind != stat.kind)
            || options
                .older_than
                .is_some_and(|cutoff| stat.newest == 0 || stat.newest >= cutoff)
            || options
                .newer_than
                .is_some_and(|cutoff| stat.newest == 0 || stat.newest <= cutoff)
        {
            continue;
        }
        if !options.extensions.is_empty()
            && (stat.kind != Kind::File
                || !options
                    .extensions
                    .iter()
                    .any(|term| extension(index.name(stat.id)).eq_ignore_ascii_case(term)))
        {
            continue;
        }
        if options
            .name
            .is_some_and(|glob| !glob.is_match(index.name(stat.id)))
        {
            continue;
        }
        rows.push(NodeRow::new(stat, None, stat.allocated));
    }
    rows.sort_unstable_by_key(|row| (Reverse(row.allocated), row.id));
    rows
}

#[derive(Default, Debug)]
pub struct TypeRow {
    pub extension: String,
    pub allocated: u64,
    pub logical: u64,
    pub files: u64,
    pub incomplete: bool,
}

impl TypeRow {
    pub fn json(&self) -> Value {
        let mut row = json!({
            "id": presentation::item_id("type", &self.extension),
            "extension": self.extension,
            "allocated": self.allocated,
            "allocated_h": human(self.allocated),
            "logical": self.logical,
            "logical_h": human(self.logical),
            "files": self.files,
        });
        if self.incomplete {
            row["incomplete"] = json!(true);
        }
        row
    }
}

pub fn types(index: &dyn Index, scope: NodeId) -> Vec<TypeRow> {
    let root_stat = index.stat(scope);
    let incomplete = root_stat.flags & flags::INCOMPLETE != 0;
    let mut groups = HashMap::new();
    let mut links: HashMap<u64, (String, Stat)> = HashMap::new();
    let entries = (root_stat.kind == Kind::File)
        .then_some(root_stat)
        .into_iter()
        .chain(descendants(index, scope));
    for stat in entries.filter(|stat| stat.kind == Kind::File) {
        let ext = extension(index.name(stat.id));
        let folded = ext
            .bytes()
            .any(|byte| byte.is_ascii_uppercase())
            .then(|| ext.to_ascii_lowercase());
        let ext = folded.as_deref().unwrap_or(ext);
        if stat.links == 1 {
            accumulate_type(&mut groups, ext, stat, incomplete);
        } else {
            let entry = links
                .entry(stat.file_id)
                .or_insert_with(|| (ext.to_owned(), stat));
            // An NTFS file can have aliases with different extensions. Assign its bytes once.
            if (ext, stat.id) < (entry.0.as_str(), entry.1.id) {
                *entry = (ext.to_owned(), stat);
            }
        }
    }
    for (ext, stat) in links.into_values() {
        accumulate_type(&mut groups, &ext, stat, incomplete);
    }
    let mut rows: Vec<_> = groups.into_values().collect();
    rows.sort_unstable_by(|a, b| {
        b.allocated
            .cmp(&a.allocated)
            .then(a.extension.cmp(&b.extension))
    });
    rows
}

fn accumulate_type(groups: &mut HashMap<String, TypeRow>, ext: &str, stat: Stat, incomplete: bool) {
    if let Some(group) = groups.get_mut(ext) {
        group.allocated += stat.allocated;
        group.logical += stat.logical;
        group.files += 1;
    } else {
        groups.insert(
            ext.to_owned(),
            TypeRow {
                extension: ext.to_owned(),
                allocated: stat.allocated,
                logical: stat.logical,
                files: 1,
                incomplete,
            },
        );
    }
}

pub fn explain(index: &dyn Index, id: NodeId, reference: i64) -> Value {
    let stat = index.stat(id);
    let volume = index.stat(index.root());
    let mut value = json!({
        "path": index.path(id),
        "stat": stat_json(stat, reference),
        "volume": share(index, stat, volume),
        "parent": stat.parent.map(|parent| share(index, stat, index.stat(parent))),
    });
    if stat.flags & flags::INCOMPLETE != 0 {
        value["incomplete"] = json!(true);
    }
    value
}

fn share(index: &dyn Index, stat: Stat, of: Stat) -> Value {
    json!({
        "path": index.path(of.id),
        "allocated": of.allocated,
        "allocated_h": human(of.allocated),
        "allocated_share": (of.allocated != 0).then(|| stat.allocated as f64 / of.allocated as f64),
        "reclaimable": of.reclaimable,
        "reclaimable_h": human(of.reclaimable),
        "reclaimable_share": (of.reclaimable != 0).then(|| stat.reclaimable as f64 / of.reclaimable as f64),
    })
}

#[derive(Default)]
pub struct LinkEvidence {
    pub links: Vec<Value>,
    pub outside_sample: Vec<Value>,
    pub unverified_file_count: u64,
}

pub fn link_evidence(index: &dyn Index, scope: NodeId, sample_limit: usize) -> LinkEvidence {
    let stat = index.stat(scope);
    let mut result = LinkEvidence::default();
    if stat.kind == Kind::File && stat.links != 1 {
        let mut links = index.same_file(scope);
        links.sort_unstable();
        result
            .links
            .extend(links.into_iter().map(|link| json!(index.path(link))));
    }
    if stat.allocated == stat.reclaimable {
        return result;
    }
    let files = (stat.kind == Kind::File)
        .then_some(stat)
        .into_iter()
        .chain(descendants(index, scope));
    let mut seen = HashSet::new();
    for file in
        files.filter(|file| file.kind == Kind::File && file.allocated != 0 && file.links != 1)
    {
        if !seen.insert(file.file_id) {
            continue;
        }
        let mut observed = index.same_file(file.id);
        if file.links == 0 || file.links as usize != observed.len() {
            result.unverified_file_count += 1;
        }
        if result.outside_sample.len() >= sample_limit {
            continue;
        }
        observed.sort_unstable();
        for outside in observed
            .into_iter()
            .filter(|&id| !is_within(index, id, scope))
        {
            result.outside_sample.push(json!({
                "inside_path": index.path(file.id),
                "outside_path": index.path(outside),
                "file_id": file.file_id,
            }));
            if result.outside_sample.len() == sample_limit {
                break;
            }
        }
    }
    result
}

pub(crate) fn is_within(index: &dyn Index, mut id: NodeId, scope: NodeId) -> bool {
    loop {
        if id == scope {
            return true;
        }
        let Some(parent) = index.stat(id).parent else {
            return false;
        };
        id = parent;
    }
}

pub(crate) fn children_stats(index: &dyn Index, scope: NodeId) -> impl Iterator<Item = Stat> + '_ {
    index.children(scope).iter().map(|&id| index.stat(id))
}

pub(crate) fn descendants(index: &dyn Index, scope: NodeId) -> impl Iterator<Item = Stat> + '_ {
    let mut pending = vec![index.children(scope).iter()];
    std::iter::from_fn(move || loop {
        if let Some(&id) = pending.last_mut()?.next() {
            let stat = index.stat(id);
            if stat.kind == Kind::Dir {
                pending.push(index.children(id).iter());
            }
            return Some(stat);
        }
        pending.pop();
    })
}

pub(crate) fn extension(name: &str) -> &str {
    Path::new(name)
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or("")
}

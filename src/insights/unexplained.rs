use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use crate::index::{flags, Index, Kind, NodeId, Stat};
use crate::query::presentation::human;
use crate::query::{children_stats, descendants};

pub struct Unexplained {
    pub(super) stat: Stat,
    pub allocated: u64,
    classified_reclaimable: u64,
}

#[derive(Default)]
struct Omitted {
    count: u64,
    allocated: u64,
}

impl Omitted {
    fn add(&mut self, bytes: u64) {
        self.count += 1;
        self.allocated += bytes;
    }

    fn json(&self) -> Value {
        json!({"count": self.count, "allocated": self.allocated})
    }
}

#[derive(Default)]
pub(crate) struct UnexplainedRemainder {
    below_min_size: Omitted,
    outside_selected_branches: Omitted,
    beyond_list_limit: Omitted,
}

impl UnexplainedRemainder {
    fn omit_path(&mut self, allocated: u64, min_size: u64) {
        if allocated < min_size {
            self.below_min_size.add(allocated);
        } else {
            self.outside_selected_branches.add(allocated);
        }
    }

    pub(crate) fn json(&self) -> Value {
        let allocated = self.below_min_size.allocated
            + self.outside_selected_branches.allocated
            + self.beyond_list_limit.allocated;
        json!({
            "count": self.below_min_size.count + self.outside_selected_branches.count + self.beyond_list_limit.count,
            "allocated": allocated,
            "allocated_h": human(allocated),
            "below_min_size": self.below_min_size.json(),
            "outside_selected_branches": self.outside_selected_branches.json(),
            "beyond_list_limit": self.beyond_list_limit.json(),
        })
    }
}

impl Unexplained {
    pub fn json(&self, index: &dyn Index) -> Value {
        let path = index.path(self.stat.id);
        let mut value = json!({
            "id": crate::query::presentation::item_id("unexplained", path.to_ascii_lowercase()),
            "path": path,
            "allocated": self.allocated,
            "allocated_h": human(self.allocated),
            "scope_allocated": self.stat.allocated,
            "scope_allocated_h": human(self.stat.allocated),
            "classified_reclaimable": self.classified_reclaimable,
            "classified_reclaimable_h": human(self.classified_reclaimable),
        });
        if self.stat.flags & flags::INCOMPLETE != 0 {
            value["incomplete"] = json!(true);
        }
        value
    }
}

pub(super) fn collect(
    index: &dyn Index,
    scope: Stat,
    classified: &[Stat],
    min_size: u64,
    limit: usize,
) -> (Vec<Unexplained>, u64, UnexplainedRemainder) {
    let mut omitted = UnexplainedRemainder::default();
    if classified.iter().any(|stat| stat.id == scope.id) {
        return (Vec::new(), 0, omitted);
    }
    if scope.kind != Kind::Dir {
        if scope.allocated != 0 {
            omitted.omit_path(scope.allocated, min_size);
        }
        return (Vec::new(), scope.allocated, omitted);
    }

    let mut covered = vec![false; index.len() as usize];
    let mut covered_aliases = HashSet::new();
    let mut reclaimable = HashMap::<NodeId, u64>::new();
    for stat in classified {
        covered[stat.id as usize] = true;
        if stat.allocated != stat.reclaimable {
            let files = (stat.kind == Kind::File)
                .then_some(*stat)
                .into_iter()
                .chain(descendants(index, stat.id));
            covered_aliases.extend(
                files
                    .filter(|file| {
                        file.kind == Kind::File && file.links != 1 && file.allocated != 0
                    })
                    .map(|file| file.file_id),
            );
        }
        if stat.reclaimable != 0 {
            let mut parent = stat.parent;
            while let Some(id) = parent {
                *reclaimable.entry(id).or_default() += stat.reclaimable;
                if id == scope.id {
                    break;
                }
                parent = index.stat(id).parent;
            }
        }
    }

    let remaining = residual_bytes(index, scope, &covered, &covered_aliases);
    let bytes = |id: NodeId| remaining[id as usize];
    let mut pending: Vec<_> = children_stats(index, scope.id).collect();
    let mut rows = Vec::new();
    while let Some(stat) = pending.pop() {
        let allocated = bytes(stat.id);
        if allocated == 0 {
            continue;
        }
        if stat.kind != Kind::Dir || allocated < min_size {
            omitted.omit_path(allocated, min_size);
            continue;
        }
        let is_large = |child: &Stat| {
            let size = bytes(child.id);
            child.kind == Kind::Dir
                && size >= min_size
                && u128::from(size) * 8 >= u128::from(allocated)
        };
        let subtotal: u64 = children_stats(index, stat.id)
            .filter(is_large)
            .map(|child| bytes(child.id))
            .sum();
        // Descend when the large child directories account for at least two thirds of the remainder.
        if u128::from(subtotal) * 3 >= u128::from(allocated) * 2 {
            for child in children_stats(index, stat.id) {
                if is_large(&child) {
                    pending.push(child);
                } else if bytes(child.id) != 0 {
                    omitted.omit_path(bytes(child.id), min_size);
                }
            }
        } else {
            rows.push(Unexplained {
                stat,
                allocated,
                classified_reclaimable: reclaimable.get(&stat.id).copied().unwrap_or(0),
            });
        }
    }
    rows.sort_unstable_by_key(|row| (Reverse(row.allocated), row.stat.id));
    for row in rows.drain(rows.len().min(limit)..) {
        omitted.beyond_list_limit.add(row.allocated);
    }
    (rows, bytes(scope.id), omitted)
}

fn residual_bytes(
    index: &dyn Index,
    scope: Stat,
    covered: &[bool],
    covered_aliases: &HashSet<u64>,
) -> Vec<u64> {
    let mut remaining = vec![0_u64; index.len() as usize];
    let mut directories = Vec::new();
    let mut aliases = HashMap::<u64, (NodeId, NodeId, u64)>::new();
    let mut pending = vec![scope.id];
    while let Some(id) = pending.pop() {
        if covered[id as usize] {
            continue;
        }
        let stat = index.stat(id);
        if stat.kind == Kind::Dir {
            directories.push((id, stat.parent));
            pending.extend_from_slice(index.children(id));
        } else if stat.kind == Kind::File && stat.allocated != 0 {
            let parent = stat
                .parent
                .expect("file in the directory scope has a parent");
            if stat.links == 1 {
                remaining[id as usize] = stat.allocated;
                remaining[parent as usize] += stat.allocated;
            } else if !covered_aliases.contains(&stat.file_id) {
                let entry = aliases
                    .entry(stat.file_id)
                    .or_insert((id, parent, stat.allocated));
                if id < entry.0 {
                    *entry = (id, parent, stat.allocated);
                }
            }
        }
    }
    for (id, parent, allocated) in aliases.into_values() {
        remaining[id as usize] = allocated;
        remaining[parent as usize] += allocated;
    }
    for &(id, parent) in directories.iter().rev() {
        if id != scope.id {
            let parent = parent.expect("subdirectory has a parent");
            remaining[parent as usize] += remaining[id as usize];
        }
    }
    remaining
}

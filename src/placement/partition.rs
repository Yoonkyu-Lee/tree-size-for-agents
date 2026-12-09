use std::collections::HashMap;

use crate::index::{Index, Kind, NodeId, Stat};
use crate::query::descendants;

#[derive(Clone, Copy, Default)]
pub(super) struct Allocation {
    pub allocated: u64,
    pub reclaimable: u64,
    pub copy_bytes: u64,
    pub files: u64,
    pub newest: i64,
}

pub(super) fn group_allocated(index: &dyn Index, roots: &[Stat]) -> u64 {
    let mut total: u64 = roots.iter().map(|root| root.allocated).sum();
    if roots.len() < 2 {
        return total;
    }
    let mut seen = HashMap::new();
    for root in roots
        .iter()
        .filter(|root| root.allocated != root.reclaimable)
    {
        for file in descendants(index, root.id)
            .filter(|file| file.kind == Kind::File && file.links != 1 && file.allocated != 0)
        {
            if seen
                .insert(file.file_id, root.id)
                .is_some_and(|prior| prior != root.id)
            {
                total -= file.allocated;
            }
        }
    }
    total
}

struct Shared {
    owner: u32,
    count: u32,
    links: u32,
    allocated: u64,
    split: bool,
}

pub(super) fn measure(
    index: &dyn Index,
    scope: NodeId,
    cleanup: &[Vec<NodeId>],
    residual: &[NodeId],
) -> (Vec<Allocation>, Vec<Vec<NodeId>>) {
    const NONE: u32 = u32::MAX;
    let mut owners = vec![NONE; index.len() as usize];
    let mut totals = vec![Allocation::default(); cleanup.len() + residual.len()];
    for (i, &root) in residual.iter().enumerate() {
        owners[root as usize] = (cleanup.len() + i) as u32;
    }
    let mut exclusions = vec![Vec::new(); residual.len()];
    for (owner, roots) in cleanup.iter().enumerate() {
        for &root in roots {
            let mut ancestor = index.stat(root).parent;
            while let Some(id) = ancestor {
                let residual_owner = owners[id as usize];
                if residual_owner != NONE {
                    exclusions[residual_owner as usize - cleanup.len()].push(root);
                    break;
                }
                ancestor = index.stat(id).parent;
            }
            owners[root as usize] = owner as u32;
        }
    }

    let mut shared: HashMap<u64, Shared> = HashMap::new();
    let mut pending = vec![(NONE, std::slice::from_ref(&scope).iter())];
    while let Some((owner, children)) = pending.last_mut() {
        let Some(&id) = children.next() else {
            pending.pop();
            continue;
        };
        let own = owners[id as usize];
        let owner = if own == NONE { *owner } else { own };
        let stat = index.stat(id);
        if stat.kind == Kind::Dir {
            pending.push((owner, index.children(id).iter()));
        } else if stat.kind == Kind::File && owner != NONE {
            let sum = &mut totals[owner as usize];
            sum.files += 1;
            sum.newest = sum.newest.max(stat.modified);
            sum.copy_bytes = sum
                .copy_bytes
                .saturating_add(stat.logical.max(stat.allocated));
            if stat.links == 1 {
                sum.allocated += stat.allocated;
                sum.reclaimable += stat.reclaimable;
            } else if stat.allocated != 0 {
                let entry = shared.entry(stat.file_id).or_insert(Shared {
                    owner,
                    count: 0,
                    links: stat.links,
                    allocated: stat.allocated,
                    split: false,
                });
                entry.count += 1;
                if entry.owner != owner {
                    entry.split = true;
                    // Prefer the remaining data when a cleanup cannot release a shared file.
                    if owner as usize >= cleanup.len() && (entry.owner as usize) < cleanup.len() {
                        entry.owner = owner;
                    }
                }
                if stat.links != entry.links {
                    entry.links = 0;
                }
            }
        }
    }
    for entry in shared.into_values() {
        let sum = &mut totals[entry.owner as usize];
        sum.allocated += entry.allocated;
        if !entry.split && entry.links == entry.count {
            sum.reclaimable += entry.allocated;
        }
    }
    (totals, exclusions)
}

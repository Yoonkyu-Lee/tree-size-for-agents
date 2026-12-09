use std::collections::HashMap;

use crate::index::{Index, Kind};
use crate::query::descendants;

use super::Location;

#[derive(Default)]
struct SharedFile {
    last_location: usize,
    paths: u32,
    locations: u32,
    links: u32,
    allocated: u64,
}

pub(super) fn totals(
    index: &dyn Index,
    locations: &[Location],
    summary_shared: &mut HashMap<u64, (u64, usize)>,
) -> (u64, u64, u64) {
    let mut allocated = locations
        .iter()
        .map(|location| location.stat.allocated)
        .sum::<u64>();
    let mut reclaimable = locations
        .iter()
        .map(|location| location.stat.reclaimable)
        .sum::<u64>();
    let mut shared = HashMap::<u64, SharedFile>::new();
    for (number, location) in locations.iter().enumerate() {
        let stat = location.stat;
        if stat.allocated == stat.reclaimable {
            continue;
        }
        let files = (stat.kind == Kind::File)
            .then_some(stat)
            .into_iter()
            .chain(descendants(index, stat.id));
        for file in
            files.filter(|file| file.kind == Kind::File && file.links != 1 && file.allocated != 0)
        {
            let entry = shared.entry(file.file_id).or_insert_with(|| SharedFile {
                last_location: usize::MAX,
                links: file.links,
                allocated: file.allocated,
                ..SharedFile::default()
            });
            if entry.last_location != number {
                entry.locations += 1;
                entry.last_location = number;
            }
            if entry.links != file.links {
                entry.links = 0;
            }
            entry.paths += 1;
        }
    }
    let mut overlaps_earlier_findings = 0;
    for (id, file) in shared {
        allocated -= u64::from(file.locations - 1) * file.allocated;
        if file.locations > 1 && file.links == file.paths {
            reclaimable += file.allocated;
        }
        let entry = summary_shared.entry(id).or_insert((file.allocated, 0));
        if entry.1 != 0 {
            overlaps_earlier_findings += file.allocated;
        }
        entry.1 += 1;
    }
    (
        allocated,
        reclaimable,
        allocated - overlaps_earlier_findings,
    )
}

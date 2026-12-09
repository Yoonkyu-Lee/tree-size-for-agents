use crate::index::raw::{Record, View};
use crate::scan::usn::MAX_OPEN_RECORD_STATE;
use std::collections::HashSet;

const SLOT_MASK: u64 = (1 << 48) - 1;

pub(super) struct Check {
    pub records: Option<Vec<u64>>,
    pub unmatched_count: usize,
    pub unmatched_bytes: u64,
}

fn slot(record: &Record) -> u64 {
    record.reference & SLOT_MASK
}

pub(super) fn compare(
    before: &View<'_>,
    after: &View<'_>,
    files: &HashSet<u64>,
    parents: &HashSet<u64>,
    metadata: &HashSet<u64>,
) -> Check {
    let mut check = Check {
        records: Some(Vec::new()),
        unmatched_count: 0,
        unmatched_bytes: 0,
    };
    // Packed records are ordered by slot. Matching the entire FRN prevents a
    // newly reused slot from being inferred as growth of the previous file.
    let mut old = before.records.iter().peekable();
    for new in after.records {
        while old.peek().is_some_and(|record| slot(record) < slot(new)) {
            old.next();
        }
        let Some(previous) = old.peek() else { break };
        let id = new.reference;
        if previous.reference != id
            || previous.kind != 0
            || new.kind != 0
            || slot(new) < 16
            || (previous.allocated, previous.logical) == (new.allocated, new.logical)
            || metadata.contains(&id)
            || files.contains(&id)
            || parents.contains(&id)
        {
            continue;
        }
        check.unmatched_count += 1;
        check.unmatched_bytes = check
            .unmatched_bytes
            .saturating_add(previous.allocated.abs_diff(new.allocated));
        if let Some(records) = &mut check.records {
            if records.len() == MAX_OPEN_RECORD_STATE {
                check.records = None;
            } else {
                records.push(id);
            }
        }
    }
    check
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::raw::Image;

    fn image(rows: &[(u64, u64, u64)]) -> Image {
        Image {
            full_started_at: 0,
            slots: 40,
            records: rows
                .iter()
                .map(|&(reference, allocated, logical)| Record {
                    reference,
                    allocated,
                    logical,
                    ..bytemuck::Zeroable::zeroed()
                })
                .collect(),
            names: Vec::new(),
            extensions: Vec::new(),
            text: String::new(),
            open_records: None,
        }
    }

    #[test]
    fn learns_only_unmatched_stable_files_and_counts_gross_allocation_changes() {
        let old = image(&[
            (3, 4, 4),
            (16, 3, 3),
            (18, 8, 6),
            ((1 << 48) | 19, 3, 3),
            (20, 2, 2),
            (21, 3, 3),
            (22, 9, 9),
            (23, 5, 5),
            (24, 10, 10),
        ]);
        let new = image(&[
            (3, 8, 8),
            (16, 7, 5),
            (18, 8, 7),
            ((2 << 48) | 19, 9, 9),
            (20, 8, 8),
            (21, 7, 7),
            (22, 4, 4),
            (24, 16, 16),
            (25, 12, 12),
        ]);
        let result = compare(
            &old.view(),
            &new.view(),
            &[20].into(),
            &[21].into(),
            &[24].into(),
        );
        assert_eq!(result.records, Some(vec![16, 18, 22]));
        assert_eq!(result.unmatched_count, 3);
        assert_eq!(result.unmatched_bytes, 9);
    }
}

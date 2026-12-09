use super::ntfs::Reference;
use crate::index::UsnCheckpoint;
use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::mem::size_of;
use std::os::windows::io::AsRawHandle;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::ERROR_JOURNAL_NOT_ACTIVE;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, READ_USN_JOURNAL_DATA_V1, USN_JOURNAL_DATA_V0,
    USN_REASON_CLOSE, USN_REASON_FILE_CREATE, USN_REASON_FILE_DELETE, USN_REASON_RENAME_NEW_NAME,
    USN_REASON_RENAME_OLD_NAME,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

pub(crate) const MAX_OPEN_RECORD_STATE: usize = 65_536;

#[derive(Clone, Copy, Debug)]
pub(super) struct Journal {
    pub id: u64,
    pub first: i64,
    pub next: i64,
}

impl Journal {
    pub fn checkpoint(self) -> UsnCheckpoint {
        UsnCheckpoint {
            journal_id: self.id,
            next_usn: self.next,
        }
    }

    fn validate(self, base: &UsnCheckpoint) -> Result<(), String> {
        if self.id != base.journal_id {
            return Err("journal_id_changed".into());
        }
        if base.next_usn < self.first || base.next_usn > self.next {
            return Err("checkpoint_out_of_range".into());
        }
        Ok(())
    }
}

pub(super) fn query(volume: &File) -> Result<Journal, String> {
    let mut data = USN_JOURNAL_DATA_V0::default();
    let mut returned = 0;
    let ok = unsafe {
        DeviceIoControl(
            volume.as_raw_handle(),
            FSCTL_QUERY_USN_JOURNAL,
            null(),
            0,
            (&mut data as *mut USN_JOURNAL_DATA_V0).cast(),
            size_of::<USN_JOURNAL_DATA_V0>() as u32,
            &mut returned,
            null_mut(),
        )
    };
    if ok == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_JOURNAL_NOT_ACTIVE as i32) {
            return Err("journal_inactive".into());
        }
        return Err(format!("journal_query_failed: {error}"));
    }
    let first = data.FirstUsn.max(data.LowestValidUsn);
    if returned < size_of::<USN_JOURNAL_DATA_V0>() as u32 || first < 0 || first > data.NextUsn {
        return Err("invalid_journal_bounds".into());
    }
    Ok(Journal {
        id: data.UsnJournalID,
        first,
        next: data.NextUsn,
    })
}

#[derive(Default)]
pub(super) struct Changes {
    pub records: HashSet<Reference>,
    pub parents: HashSet<Reference>,
    pub open_records: HashSet<Reference>,
    all_parents: bool,
    seed_only: bool,
}

pub(super) fn changes(
    volume: &File,
    base: &UsnCheckpoint,
    high: Journal,
    limit: usize,
    open_records: &[u64],
) -> Result<Changes, String> {
    read_changes(
        volume,
        base,
        high,
        limit,
        Changes {
            open_records: open_records.iter().copied().map(Reference).collect(),
            ..Changes::default()
        },
    )
}

pub(crate) fn seed_open_records(
    volume: &File,
    end: &UsnCheckpoint,
    previous: Option<(&UsnCheckpoint, &[u64])>,
) -> Result<Vec<u64>, String> {
    const MAX_SEED_BYTES: i64 = 128 * 1024 * 1024;
    let mut range = query(volume)?;
    range.validate(end)?;
    range.next = end.next_usn;
    let previous = previous.filter(|(checkpoint, records)| {
        checkpoint.journal_id == range.id
            && (0..=end.next_usn).contains(&checkpoint.next_usn)
            && records.len() <= MAX_OPEN_RECORD_STATE
    });
    // Carry known open files across full scans, even if their opening records
    // have been trimmed. With no such baseline, use the retained journal.
    let start = UsnCheckpoint {
        journal_id: range.id,
        next_usn: previous.map_or(range.first, |(checkpoint, _)| {
            checkpoint.next_usn.max(range.first)
        }),
    };
    if range.next - start.next_usn > MAX_SEED_BYTES {
        return Err("open_history_too_large".into());
    }
    let open = previous.map_or(&[][..], |(_, records)| records);
    let read = read_changes(
        volume,
        &start,
        range,
        MAX_OPEN_RECORD_STATE,
        Changes {
            open_records: open.iter().copied().map(Reference).collect(),
            seed_only: true,
            ..Changes::default()
        },
    )?;
    query(volume)?.validate(end)?;
    Ok(sorted_open_records(read.open_records))
}

pub(super) fn sorted_open_records(records: HashSet<Reference>) -> Vec<u64> {
    let mut records: Vec<_> = records.into_iter().map(|reference| reference.0).collect();
    records.sort_unstable();
    records
}

fn read_changes(
    volume: &File,
    base: &UsnCheckpoint,
    high: Journal,
    limit: usize,
    mut changes: Changes,
) -> Result<Changes, String> {
    high.validate(base)?;
    let mut request = READ_USN_JOURNAL_DATA_V1 {
        StartUsn: base.next_usn,
        ReasonMask: u32::MAX,
        ReturnOnlyOnClose: 0,
        Timeout: 0,
        BytesToWaitFor: 0,
        UsnJournalID: base.journal_id,
        MinMajorVersion: 2,
        MaxMajorVersion: 4,
    };
    let mut buffer = vec![0u8; 1024 * 1024];
    while request.StartUsn < high.next {
        let mut returned = 0;
        let ok = unsafe {
            DeviceIoControl(
                volume.as_raw_handle(),
                FSCTL_READ_USN_JOURNAL,
                (&request as *const READ_USN_JOURNAL_DATA_V1).cast(),
                size_of::<READ_USN_JOURNAL_DATA_V1>() as u32,
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
                &mut returned,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(format!(
                "journal_read_failed: {}",
                io::Error::last_os_error()
            ));
        }
        let bytes = buffer
            .get(..returned as usize)
            .ok_or("invalid_journal_buffer")?;
        request.StartUsn = read_batch(bytes, request.StartUsn, high.next, &mut changes, limit)?;
    }
    Ok(changes)
}

pub(super) fn read_batch(
    bytes: &[u8],
    cursor: i64,
    high: i64,
    changes: &mut Changes,
    limit: usize,
) -> Result<i64, String> {
    let (next, mut records) = bytes
        .split_first_chunk::<8>()
        .ok_or("short_journal_buffer")?;
    let next = i64::from_le_bytes(*next);
    if next <= cursor {
        return Err("journal_did_not_advance".into());
    }
    let mut lower = cursor;
    while !records.is_empty() {
        let (header, _) = records
            .split_first_chunk::<8>()
            .ok_or("short_journal_record")?;
        let len = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
        let major = u16::from_le_bytes(header[4..6].try_into().unwrap());
        let (record, rest) = records
            .split_at_checked(len)
            .ok_or("invalid_journal_record_length")?;
        if len < 8 || len % 8 != 0 {
            return Err("invalid_journal_record_length".into());
        }
        let (cursor_offset, parent_offset, reason_offset) = match major {
            2 if len >= 60 => (24, 16, 40),
            3 if len >= 76 => (40, 24, 56),
            2 | 3 => return Err("short_journal_record".into()),
            _ => return Err(format!("unsupported_journal_record_version: {major}")),
        };
        let at = i64::from_le_bytes(record[cursor_offset..cursor_offset + 8].try_into().unwrap());
        if at < lower || at >= next {
            return Err("invalid_journal_record_cursor".into());
        }
        if at >= high {
            break;
        }
        if major == 3 && record[16..24] != [0; 8] {
            return Err("unsupported_journal_file_id_width".into());
        }
        let file = Reference(u64::from_le_bytes(record[8..16].try_into().unwrap()));
        let reason =
            u32::from_le_bytes(record[reason_offset..reason_offset + 4].try_into().unwrap());
        if reason & USN_REASON_CLOSE != 0 {
            changes.open_records.remove(&file);
        } else {
            changes.open_records.insert(file);
        }
        lower = at.checked_add(1).ok_or("invalid_journal_record_cursor")?;
        records = rest;
        if changes.seed_only {
            if changes.open_records.len() > limit {
                return Err("too_many_open_records".into());
            }
            continue;
        }
        changes.records.insert(file);
        if changes.records.len() > limit {
            return Err("too_many_changed_records".into());
        }
        if changes.all_parents
            || reason
                & (USN_REASON_FILE_CREATE
                    | USN_REASON_FILE_DELETE
                    | USN_REASON_RENAME_NEW_NAME
                    | USN_REASON_RENAME_OLD_NAME)
                != 0
        {
            if major == 3 && record[32..40] != [0; 8] {
                return Err("unsupported_journal_parent_id_width".into());
            }
            let parent = Reference(u64::from_le_bytes(
                record[parent_offset..parent_offset + 8].try_into().unwrap(),
            ));
            if parent.0 != 0 {
                changes.parents.insert(parent);
                if changes.parents.len() > limit {
                    return Err("too_many_changed_records".into());
                }
            }
        }
    }
    Ok(next.min(high))
}

pub(crate) fn checkpoint(volume: &File) -> Result<UsnCheckpoint, String> {
    query(volume).map(Journal::checkpoint)
}

pub(crate) fn references_between(
    volume: &File,
    start: &UsnCheckpoint,
    end: &UsnCheckpoint,
) -> Result<(HashSet<u64>, HashSet<u64>), String> {
    let mut range = query(volume)?;
    range.validate(end)?;
    range.next = end.next_usn;
    let changes = read_changes(
        volume,
        start,
        range,
        100_000,
        Changes {
            all_parents: true,
            ..Changes::default()
        },
    )?;
    let current = query(volume)?;
    current.validate(start)?;
    current.validate(end)?;
    let ids = |references: HashSet<Reference>| {
        references
            .into_iter()
            .map(|reference| reference.0)
            .collect()
    };
    Ok((ids(changes.records), ids(changes.parents)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v2(id: u64, at: i64) -> [u8; 64] {
        let mut bytes = [0; 64];
        bytes[..4].copy_from_slice(&64u32.to_le_bytes());
        bytes[4..6].copy_from_slice(&2u16.to_le_bytes());
        bytes[8..16].copy_from_slice(&id.to_le_bytes());
        bytes[24..32].copy_from_slice(&at.to_le_bytes());
        bytes
    }

    #[test]
    fn journal_batch_stops_at_exclusive_high_water() {
        let mut batch = 300i64.to_le_bytes().to_vec();
        batch.extend_from_slice(&v2(15, 100));
        batch.extend_from_slice(&v2(15, 101));
        batch.extend_from_slice(&v2(30, 200));
        let mut changes = Changes::default();
        let next = read_batch(&batch, 100, 200, &mut changes, 1).unwrap();
        assert_eq!(next, 200);
        assert_eq!(changes.records, HashSet::from([Reference(15)]));
        assert_eq!(
            read_batch(&batch, 100, 300, &mut changes, 1).unwrap_err(),
            "too_many_changed_records"
        );
        batch[12] = 4;
        assert!(read_batch(&batch, 100, 200, &mut changes, 10)
            .unwrap_err()
            .contains("unsupported"));
    }

    #[test]
    fn v3_ntfs_file_references_fit_the_mft_id_space() {
        let mut bytes = 300i64.to_le_bytes().to_vec();
        let mut record = [0u8; 80];
        record[..4].copy_from_slice(&80u32.to_le_bytes());
        record[4..6].copy_from_slice(&3u16.to_le_bytes());
        record[8..16].copy_from_slice(&Reference::of(37, 46).0.to_le_bytes());
        record[40..48].copy_from_slice(&240i64.to_le_bytes());
        bytes.extend_from_slice(&record);
        let mut changes = Changes::default();
        assert_eq!(read_batch(&bytes, 180, 300, &mut changes, 1).unwrap(), 300);
        assert_eq!(changes.records, HashSet::from([Reference::of(37, 46)]));
        bytes[8 + 16] = 1;
        assert_eq!(
            read_batch(&bytes, 180, 300, &mut changes, 1).unwrap_err(),
            "unsupported_journal_file_id_width"
        );
    }

    #[test]
    fn journal_checkpoint_requires_the_same_current_interval() {
        let journal = Journal {
            id: 7,
            first: 101,
            next: 220,
        };
        let checkpoint = |journal_id, next_usn| UsnCheckpoint {
            journal_id,
            next_usn,
        };
        assert!(journal.validate(&checkpoint(7, 101)).is_ok());
        assert!(journal.validate(&checkpoint(7, 220)).is_ok());
        for invalid in [checkpoint(7, 100), checkpoint(7, 221), checkpoint(8, 101)] {
            assert!(journal.validate(&invalid).is_err());
        }
    }

    #[test]
    fn close_without_another_reason_still_schedules_the_file() {
        let mut bytes = 300i64.to_le_bytes().to_vec();
        let mut record = v2(42, 200);
        record[40..44].copy_from_slice(&0x8000_0000u32.to_le_bytes());
        bytes.extend_from_slice(&record);
        let mut changes = Changes::default();
        read_batch(&bytes, 100, 300, &mut changes, 1).unwrap();
        assert_eq!(changes.records, HashSet::from([Reference(42)]));
        assert!(changes.parents.is_empty());
    }

    #[test]
    fn open_records_are_carried_until_their_close_is_inside_the_window() {
        let open = Reference::of(21, 3);
        let other = Reference::of(42, 4);
        let mut bytes = 400i64.to_le_bytes().to_vec();
        let mut record = v2(other.0, 200);
        record[40..44].copy_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&record);
        let mut close = v2(open.0, 300);
        close[40..44].copy_from_slice(&(USN_REASON_CLOSE | 2).to_le_bytes());
        bytes.extend_from_slice(&close);
        let mut changes = Changes {
            open_records: [open].into(),
            ..Changes::default()
        };
        read_batch(&bytes, 100, 300, &mut changes, 2).unwrap();
        assert_eq!(changes.records, [other].into());
        assert_eq!(changes.open_records, [open, other].into());
        let mut next = 400i64.to_le_bytes().to_vec();
        next.extend_from_slice(&close);
        read_batch(&next, 300, 400, &mut changes, 2).unwrap();
        assert_eq!(changes.records, [open, other].into());
        assert_eq!(changes.open_records, [other].into());
    }

    #[test]
    fn creation_deletion_and_both_rename_records_schedule_their_parent() {
        let mut bytes = 400i64.to_le_bytes().to_vec();
        for (index, reason) in [
            USN_REASON_FILE_CREATE,
            USN_REASON_FILE_DELETE,
            USN_REASON_RENAME_OLD_NAME,
            USN_REASON_RENAME_NEW_NAME,
            1,
        ]
        .into_iter()
        .enumerate()
        {
            let mut record = v2(42, 100 + index as i64);
            record[16..24].copy_from_slice(&(70u64 + index as u64).to_le_bytes());
            record[40..44].copy_from_slice(&reason.to_le_bytes());
            bytes.extend_from_slice(&record);
        }
        let mut v3 = [0u8; 80];
        v3[..4].copy_from_slice(&80u32.to_le_bytes());
        v3[4..6].copy_from_slice(&3u16.to_le_bytes());
        v3[8..16].copy_from_slice(&42u64.to_le_bytes());
        v3[24..32].copy_from_slice(&90u64.to_le_bytes());
        v3[40..48].copy_from_slice(&105i64.to_le_bytes());
        v3[56..60].copy_from_slice(&USN_REASON_FILE_CREATE.to_le_bytes());
        bytes.extend_from_slice(&v3);
        let mut changes = Changes::default();
        read_batch(&bytes, 100, 400, &mut changes, 5).unwrap();
        assert_eq!(changes.records, HashSet::from([Reference(42)]));
        assert_eq!(changes.parents, [70, 71, 72, 73, 90].map(Reference).into());
        let mut audit = Changes {
            all_parents: true,
            ..Changes::default()
        };
        read_batch(&bytes, 100, 400, &mut audit, 6).unwrap();
        assert_eq!(
            audit.parents,
            [70, 71, 72, 73, 74, 90].map(Reference).into()
        );
    }
}

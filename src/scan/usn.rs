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
};
use windows_sys::Win32::System::IO::DeviceIoControl;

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

pub(super) fn changes(
    volume: &File,
    base: &UsnCheckpoint,
    high: Journal,
    limit: usize,
) -> Result<Vec<Reference>, String> {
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
    let mut refs = HashSet::new();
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
        request.StartUsn = read_batch(bytes, request.StartUsn, high.next, &mut refs, limit)?;
    }
    let mut refs: Vec<_> = refs.into_iter().collect();
    refs.sort_unstable_by_key(|reference| (reference.index(), reference.0));
    Ok(refs)
}

pub(super) fn read_batch(
    bytes: &[u8],
    cursor: i64,
    high: i64,
    refs: &mut HashSet<Reference>,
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
        let at = match major {
            2 if len >= 60 => i64::from_le_bytes(record[24..32].try_into().unwrap()),
            3 if len >= 76 => i64::from_le_bytes(record[40..48].try_into().unwrap()),
            2 | 3 => return Err("short_journal_record".into()),
            _ => return Err(format!("unsupported_journal_record_version: {major}")),
        };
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
        refs.insert(file);
        if refs.len() > limit {
            return Err("too_many_changed_records".into());
        }
        lower = at.checked_add(1).ok_or("invalid_journal_record_cursor")?;
        records = rest;
    }
    Ok(next.min(high))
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
        let mut refs = HashSet::new();
        let next = read_batch(&batch, 100, 200, &mut refs, 1).unwrap();
        assert_eq!(next, 200);
        assert_eq!(refs, HashSet::from([Reference(15)]));
        assert_eq!(
            read_batch(&batch, 100, 300, &mut refs, 1).unwrap_err(),
            "too_many_changed_records"
        );
        batch[12] = 4;
        assert!(read_batch(&batch, 100, 200, &mut refs, 10)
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
        let mut refs = HashSet::new();
        assert_eq!(read_batch(&bytes, 180, 300, &mut refs, 1).unwrap(), 300);
        assert_eq!(refs, HashSet::from([Reference::of(37, 46)]));
        bytes[8 + 16] = 1;
        assert_eq!(
            read_batch(&bytes, 180, 300, &mut refs, 1).unwrap_err(),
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
        let mut refs = HashSet::new();
        read_batch(&bytes, 100, 300, &mut refs, 1).unwrap();
        assert_eq!(refs, HashSet::from([Reference(42)]));
    }
}

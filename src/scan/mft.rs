use super::ntfs::{
    self, invalid, Attribute, Details, Name, Reference, Run, SavedAttribute, Segment, Streams,
    DATA, LIST, REPARSE,
};
use super::{usn, windows as win, Observations};
use crate::index::{flags, raw, Accounting, Entry, Gap, Kind, NodeId, UsnCheckpoint};
use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::mem::size_of;
use std::os::windows::io::AsRawHandle;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::System::Ioctl::{
    FSCTL_GET_NTFS_FILE_RECORD, FSCTL_GET_NTFS_VOLUME_DATA, NTFS_FILE_RECORD_OUTPUT_BUFFER,
    NTFS_VOLUME_DATA_BUFFER,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

#[cfg(test)]
#[path = "mft_incremental_tests.rs"]
mod incremental_tests;
#[cfg(test)]
#[path = "mft_overlapped.rs"]
mod overlapped;

const ROOT: usize = 5;
const NONE: usize = usize::MAX;

pub(crate) fn scan(
    volume: &str,
    progress: impl FnMut(u64, Option<f32>),
) -> io::Result<Observations> {
    scan_with(
        volume,
        progress,
        ScanOptions {
            defer_extensions: true,
            ..Default::default()
        },
    )
    .map(|(observations, _)| observations)
}

#[derive(Debug)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct Timing {
    pub bulk_read: Duration,
    pub auxiliary_read: Duration,
    pub decode: Duration,
    pub assemble: Duration,
    pub other: Duration,
    pub bulk_bytes: u64,
    pub auxiliary_bytes: u64,
    pub reads: [IoCount; 6],
    pub cached_records: u64,
    pub reparse_hint: [u64; 3],
    pub nonresident_links: u64,
}

#[derive(Default)]
pub(crate) struct ScanOptions {
    #[cfg(test)]
    pub overlap: Option<(usize, usize)>,
    #[cfg(test)]
    pub independent_handles: bool,
    #[cfg(test)]
    pub flags: u32,
    #[cfg(test)]
    pub sync_bytes: Option<usize>,
    #[cfg(test)]
    pub reuse_block: bool,
    pub defer_extensions: bool,
    pub filename_reparse: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct IoCount {
    pub calls: u64,
    pub bytes: u64,
    pub elapsed: Duration,
}

#[repr(usize)]
#[derive(Clone, Copy)]
enum Purpose {
    Bulk,
    Bootstrap,
    Extension,
    AttributeList,
    Reparse,
    Recheck,
}

pub(crate) fn scan_with(
    volume: &str,
    mut progress: impl FnMut(u64, Option<f32>),
    options: ScanOptions,
) -> io::Result<(Observations, Timing)> {
    let start = Instant::now();
    #[cfg(test)]
    let (flags, reuse_block) = (options.flags, options.reuse_block);
    #[cfg(not(test))]
    let (flags, reuse_block) = (0, false);
    let mut disk = Mft::open(volume, flags)?;
    let mut extensions = options.defer_extensions.then(Extensions::default);
    let use_filename_tag = options.filename_reparse;
    let count = usize::try_from(disk.valid / disk.record_size as u64)
        .map_err(|_| invalid("MFT record count overflow"))?;
    let mut records = Vec::new();
    records.try_reserve_exact(count).map_err(io::Error::other)?;
    let mut issues = Vec::new();
    #[cfg(test)]
    let mut decode_errors = std::collections::BTreeMap::new();
    let mut blocks = Blocks::new(volume, &disk, options)?;
    let mut record_offset = 0;
    let mut bulk_read = Duration::ZERO;
    let mut bulk_disk_elapsed = Duration::ZERO;
    let mut bulk_disk_bytes = 0;
    let mut decode = Duration::ZERO;
    let mut decode_reads = Duration::ZERO;
    let mut scratch = if reuse_block {
        vec![0; disk.record_size]
    } else {
        Vec::new()
    };
    while records.len() < count {
        let read_before = disk.read_elapsed;
        let bytes_before = disk.read_bytes;
        let read_start = Instant::now();
        let bytes = blocks.next(&mut disk, record_offset)?;
        let length = bytes.len();
        bulk_read += read_start.elapsed();
        bulk_disk_elapsed += disk.read_elapsed - read_before;
        bulk_disk_bytes += disk.read_bytes - bytes_before;
        let read_before = disk.read_elapsed;
        let decode_start = Instant::now();
        let first = records.len() as u64;
        for offset in (0..length).step_by(disk.record_size) {
            let index = records.len() as u64;
            let end = offset + disk.record_size;
            let (record_bytes, cache) = if reuse_block {
                scratch.copy_from_slice(&bytes[offset..end]);
                (scratch.as_mut_slice(), Some(RecordCache { first, bytes }))
            } else {
                (&mut bytes[offset..end], None)
            };
            let fingerprint = record_bytes.first_chunk::<32>().copied();
            let record = match disk.parse(
                record_bytes,
                index,
                extensions.as_mut(),
                use_filename_tag,
                |disk, extension, _| disk.record(extension.index(), Purpose::Extension, cache),
            ) {
                Ok(record) => record,
                Err(_error) => {
                    #[cfg(test)]
                    {
                        let (count, _) = decode_errors
                            .entry(_error.to_string())
                            .or_insert((0, index));
                        *count += 1;
                    }
                    let mut issue = Issue {
                        record: index as usize,
                        reason: "corrupt_record",
                        names: Vec::new(),
                    };
                    if let Ok(mut fresh) = disk.record(index, Purpose::Recheck, None) {
                        if fresh.bytes_ref().first_chunk::<32>().copied() != fingerprint {
                            issue.reason = "changed_during_scan";
                        }
                        if let Ok(Some(segment)) = Segment::open(fresh.bytes()) {
                            issue.names = segment.recover_names();
                        }
                    }
                    issues.push(issue);
                    None
                }
            };
            records.push(record);
        }
        decode += decode_start.elapsed();
        decode_reads += disk.read_elapsed - read_before;
        record_offset += length as u64;
        progress(
            records.len() as u64,
            Some(records.len() as f32 / count as f32),
        );
    }
    #[cfg(test)]
    eprintln!("MFT decode errors (count, first record): {decode_errors:?}");
    if let Some(extensions) = extensions {
        let read_before = disk.read_elapsed;
        let merge_start = Instant::now();
        extensions.merge(&mut disk, &mut records, &mut issues, use_filename_tag);
        decode += merge_start.elapsed();
        decode_reads += disk.read_elapsed - read_before;
    }
    let mut reparse_hint = [0; 3];
    let mut nonresident_links = 0;
    if cfg!(test) {
        for record in records
            .iter()
            .flatten()
            .filter(|record| record.details.nonresident_reparse)
        {
            nonresident_links += u64::from(record.kind == Kind::Link);
            match record.details.filename_reparse_tag() {
                Some(tag) if tag == record.details.tag => reparse_hint[0] += 1,
                Some(_) => reparse_hint[1] += 1,
                None => reparse_hint[2] += 1,
            }
        }
    }
    let assembly_start = Instant::now();
    let checkpoint = disk
        .journal
        .as_ref()
        .ok()
        .map(|journal| journal.checkpoint());
    let observations =
        assemble_snapshot(volume, &disk, records, issues, disk.started_at, checkpoint)?;
    let assemble = assembly_start.elapsed();
    let auxiliary_read = disk.read_elapsed - bulk_disk_elapsed;
    let decode = decode.saturating_sub(decode_reads);
    let other = start
        .elapsed()
        .saturating_sub(bulk_read + auxiliary_read + decode + assemble);
    Ok((
        observations,
        Timing {
            bulk_read,
            auxiliary_read,
            decode,
            assemble,
            other,
            bulk_bytes: record_offset,
            auxiliary_bytes: disk.read_bytes - bulk_disk_bytes,
            reads: disk.reads,
            cached_records: disk.cached_records,
            reparse_hint,
            nonresident_links,
        },
    ))
}

enum Blocks {
    Synchronous(Aligned),
    #[cfg(test)]
    Overlapped(overlapped::ReadAhead),
}

impl Blocks {
    fn new(_volume: &str, mft: &Mft, _options: ScanOptions) -> io::Result<Self> {
        #[cfg(test)]
        if let Some((chunk, depth)) = _options.overlap {
            return Ok(Self::Overlapped(overlapped::ReadAhead::new(
                _volume,
                mft,
                chunk,
                depth,
                _options.flags,
                _options.independent_handles,
            )?));
        }
        #[cfg(test)]
        let chunk = _options.sync_bytes.unwrap_or(4 << 20);
        #[cfg(not(test))]
        let chunk = 4 << 20;
        Ok(Self::Synchronous(Aligned::new(
            chunk.max(mft.cluster),
            mft.alignment,
        )))
    }

    fn next(&mut self, mft: &mut Mft, offset: u64) -> io::Result<&mut [u8]> {
        match self {
            Self::Synchronous(block) => {
                let length = (mft.valid - offset).min(block.length as u64) as usize;
                let bytes = &mut block.bytes()[..length];
                mft.read_mft(offset, bytes, Purpose::Bulk)?;
                Ok(bytes)
            }
            #[cfg(test)]
            Self::Overlapped(reader) => reader.next(mft),
        }
    }
}

struct FileRecord {
    reference: Reference,
    details: Details,
    kind: Kind,
    links: u32,
    extensions: Vec<Reference>,
}

#[derive(Default)]
struct Extensions {
    by_reference: HashMap<Reference, Extension>,
    pending: Vec<PendingBase>,
}

struct Extension {
    base: Reference,
    attributes: Vec<SavedAttribute>,
}

struct PendingBase {
    index: usize,
    list: Vec<ntfs::ListEntry>,
    streams: Streams,
    reparse_lcn: Option<u64>,
    directory: bool,
}

impl Extensions {
    fn collect(&mut self, index: u64, segment: &Segment<'_>) -> io::Result<()> {
        let reference = segment.reference(index);
        let attributes = segment
            .attributes()
            .map(|attr| attr?.save(reference))
            .collect::<io::Result<_>>()?;
        self.by_reference.insert(
            reference,
            Extension {
                base: segment.base,
                attributes,
            },
        );
        Ok(())
    }

    fn merge(
        self,
        disk: &mut Mft,
        records: &mut [Option<FileRecord>],
        issues: &mut Vec<Issue>,
        use_filename_tag: bool,
    ) {
        for (&reference, extension) in &self.by_reference {
            if let Some(base) = records
                .get_mut(extension.base.index() as usize)
                .and_then(Option::as_mut)
            {
                if base.reference == extension.base && !base.extensions.contains(&reference) {
                    base.extensions.push(reference);
                }
            }
        }
        for mut pending in self.pending {
            let Some(mut record) = records[pending.index].take() else {
                continue;
            };
            let merged = (|| {
                for group in pending.list.chunk_by(|a, b| a.reference == b.reference) {
                    let extension = self
                        .by_reference
                        .get(&group[0].reference)
                        .filter(|extension| extension.base == record.reference)
                        .ok_or_else(|| invalid("missing or stale attribute extension record"))?;
                    for requested in group {
                        let attribute = extension
                            .attributes
                            .iter()
                            .find(|attribute| attribute.key == *requested)
                            .ok_or_else(|| invalid("missing listed attribute"))?;
                        if let Some(attribute) = attribute.attribute() {
                            disk.read_details(
                                &mut record.details,
                                &mut pending.streams,
                                &mut pending.reparse_lcn,
                                &attribute,
                            )?;
                        }
                    }
                }
                disk.finish_record(
                    &mut record,
                    pending.streams,
                    pending.reparse_lcn,
                    pending.directory,
                    use_filename_tag,
                )
            })();
            if merged.is_ok() {
                records[pending.index] = Some(record);
            } else {
                record.details.names.retain(|name| name.namespace != 2);
                issues.push(Issue {
                    record: pending.index,
                    reason: "corrupt_record",
                    names: record.details.names,
                });
            }
        }
    }
}

struct Mft {
    volume: File,
    journal: Result<usn::Journal, String>,
    started_at: i64,
    cluster: usize,
    total_clusters: u64,
    alignment: usize,
    sector: usize,
    record_size: usize,
    valid: u64,
    runs: Vec<Run>,
    read_elapsed: Duration,
    read_bytes: u64,
    reads: [IoCount; 6],
    cached_records: u64,
}

#[derive(Clone, Copy)]
struct RecordCache<'a> {
    first: u64,
    bytes: &'a [u8],
}

impl<'a> RecordCache<'a> {
    fn get(self, index: u64, record_size: usize) -> Option<&'a [u8]> {
        let relative = usize::try_from(index.checked_sub(self.first)?).ok()?;
        let start = relative.checked_mul(record_size)?;
        self.bytes.get(start..start.checked_add(record_size)?)
    }
}

impl Mft {
    fn open(volume: &str, flags: u32) -> io::Result<Self> {
        let volume = win::volume_handle_with_flags(volume, flags)?;
        let started_at = unix_now();
        let journal = usn::query(&volume);
        let data = volume_data(&volume)?;
        let cluster = data.BytesPerCluster as usize;
        let total_clusters =
            u64::try_from(data.TotalClusters).map_err(|_| invalid("invalid NTFS cluster count"))?;
        let alignment = (data.BytesPerSector as usize).max(4096);
        let record_size = data.BytesPerFileRecordSegment as usize;
        let valid =
            u64::try_from(data.MftValidDataLength).map_err(|_| invalid("invalid MFT length"))?;
        if !cluster.is_power_of_two()
            || cluster < 512
            || cluster > 2 << 20
            || !record_size.is_power_of_two()
            || !(512..=64 * 1024).contains(&record_size)
            || !data.BytesPerSector.is_power_of_two()
            || data.BytesPerSector > 4096
            || valid < record_size as u64 * 6
            || valid % record_size as u64 != 0
        {
            return Err(invalid("unsupported NTFS geometry"));
        }
        let mut disk = Self {
            volume,
            journal,
            started_at,
            cluster,
            total_clusters,
            alignment,
            sector: data.BytesPerSector as usize,
            record_size,
            valid,
            runs: Vec::new(),
            read_elapsed: Duration::ZERO,
            read_bytes: 0,
            reads: [IoCount::default(); 6],
            cached_records: 0,
        };
        let mut first = Aligned::new(record_size.max(data.BytesPerSector as usize), alignment);
        let first_lcn = u64::try_from(data.MftStartLcn).map_err(|_| invalid("invalid MFT LCN"))?;
        disk.read_physical(
            first_lcn
                .checked_mul(cluster as u64)
                .ok_or_else(|| invalid("MFT offset overflow"))?,
            first.bytes(),
            Purpose::Bootstrap,
        )?;
        let base = Segment::open(&mut first.bytes()[..record_size])?
            .ok_or_else(|| invalid("MFT record zero missing"))?;
        let reference = base.reference(0);
        let mut list = Vec::new();
        for attr in base.attributes() {
            let attr = attr?;
            match attr.kind {
                DATA if attr.name.is_empty() => disk
                    .runs
                    .extend(attr.runs()?.collect::<io::Result<Vec<_>>>()?),
                LIST => list = disk.list(&attr)?,
                _ => (),
            }
        }
        // Record zero describes its first extent. Further data extents can only
        // be bootstrapped from extension records already covered by known runs.
        disk.runs.sort_unstable_by_key(|run| run.vcn);
        list.retain(|entry| {
            entry.kind == DATA && entry.name.is_empty() && entry.reference.index() != 0
        });
        list.sort_unstable_by_key(|entry| entry.start);
        for entry in list {
            let mut bytes = disk.record(entry.reference.index(), Purpose::Bootstrap, None)?;
            let segment =
                Segment::open(bytes.bytes())?.ok_or_else(|| invalid("MFT extension not in use"))?;
            if segment.reference(entry.reference.index()) != entry.reference
                || segment.base != reference
            {
                return Err(invalid("wrong MFT extension record"));
            }
            let mut found = false;
            for attr in segment.attributes() {
                let attr = attr?;
                if attr.matches(&entry)? {
                    disk.runs
                        .extend(attr.runs()?.collect::<io::Result<Vec<_>>>()?);
                    found = true;
                    break;
                }
            }
            if !found {
                return Err(invalid("missing MFT data attribute extent"));
            }
            disk.runs.sort_unstable_by_key(|run| run.vcn);
        }
        let mut end = 0;
        for run in &disk.runs {
            if run.vcn != end || run.lcn.is_none() {
                return Err(invalid("missing or overlapping MFT data run"));
            }
            end = end
                .checked_add(run.clusters)
                .ok_or_else(|| invalid("MFT run overflow"))?;
        }
        if end < valid.div_ceil(cluster as u64) {
            return Err(invalid("incomplete MFT data mapping"));
        }
        Ok(disk)
    }

    fn parse(
        &mut self,
        bytes: &mut [u8],
        index: u64,
        extensions: Option<&mut Extensions>,
        use_filename_tag: bool,
        mut read_extension: impl FnMut(&mut Self, Reference, Reference) -> io::Result<Aligned>,
    ) -> io::Result<Option<FileRecord>> {
        let Some(segment) = Segment::open(bytes)? else {
            return Ok(None);
        };
        if segment.base.0 != 0 {
            if let Some(extensions) = extensions {
                extensions.collect(index, &segment)?;
            }
            return Ok(None);
        }
        let reference = segment.reference(index);
        let mut details = Details::default();
        let mut streams = Streams::default();
        let mut reparse_lcn = None;
        let mut list = Vec::new();
        for attr in segment.attributes() {
            let attr = attr?;
            self.read_details(&mut details, &mut streams, &mut reparse_lcn, &attr)?;
            if attr.kind == LIST {
                list = self.list(&attr)?;
            }
        }
        list.retain(|entry| entry.reference != reference);
        list.sort_unstable_by_key(|entry| entry.reference.0);
        let references = list
            .chunk_by(|a, b| a.reference == b.reference)
            .map(|group| group[0].reference)
            .collect();
        let mut record = FileRecord {
            reference,
            details,
            kind: Kind::File,
            links: u32::from(segment.links),
            extensions: references,
        };
        if !list.is_empty() {
            if let Some(extensions) = extensions {
                extensions.pending.push(PendingBase {
                    index: index as usize,
                    list,
                    streams,
                    reparse_lcn,
                    directory: segment.directory,
                });
                return Ok(Some(record));
            }
        }
        for group in list.chunk_by(|a, b| a.reference == b.reference) {
            let ref_id = group[0].reference;
            let mut bytes = read_extension(self, ref_id, reference)?;
            let extension = Segment::open(bytes.bytes())?
                .ok_or_else(|| invalid("extension record not in use"))?;
            if extension.reference(ref_id.index()) != ref_id || extension.base != reference {
                return Err(invalid("wrong attribute extension record"));
            }
            let attributes = extension.attributes().collect::<io::Result<Vec<_>>>()?;
            for entry in group {
                let mut found = false;
                for attr in &attributes {
                    if attr.matches(entry)? {
                        self.read_details(
                            &mut record.details,
                            &mut streams,
                            &mut reparse_lcn,
                            attr,
                        )?;
                        found = true;
                        break;
                    }
                }
                if !found {
                    return Err(invalid("missing listed attribute"));
                }
            }
        }
        self.finish_record(
            &mut record,
            streams,
            reparse_lcn,
            segment.directory,
            use_filename_tag,
        )?;
        Ok(Some(record))
    }

    fn live_record(&mut self, slot: u64, output: &mut [u8]) -> io::Result<Update> {
        for _ in 0..2 {
            match self.live_record_once(slot, output) {
                Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                    std::thread::yield_now()
                }
                result => return result,
            }
        }
        self.live_record_once(slot, output)
    }

    fn live_record_once(&mut self, slot: u64, output: &mut [u8]) -> io::Result<Update> {
        let Some(reply) = self.query_record(slot, output)? else {
            return Ok(Update::Absent);
        };
        if reply.in_use {
            // The mounted filesystem can know about a write or a reuse
            // before the new record reaches the raw MFT.
            let body = self.kernel_body(&reply, output)?;
            return self.decode_live_record(slot, reply.reference, reply.owner, body);
        }
        let mut bytes = self.record(slot, Purpose::Recheck, None)?;
        let record = bytes.bytes();
        if record.get(..4) == Some(b"FILE")
            && u16::from_le_bytes(record[16..18].try_into().unwrap())
                == (reply.reference.0 >> 48) as u16
            && u64::from_le_bytes(record[32..40].try_into().unwrap()) == reply.owner.0
            && u16::from_le_bytes(record[22..24].try_into().unwrap()) & 1 == 0
            && Segment::open(record)?.is_none()
        {
            // The bitmap can select this slot while both FILE records show
            // the file has been removed.
            return Ok(Update::Absent);
        }
        Err(invalid("kernel and raw MFT disagree on file record use"))
    }

    fn query_record(&self, slot: u64, output: &mut [u8]) -> io::Result<Option<RecordReply>> {
        let input = slot as i64;
        let mut returned = 0;
        let ok = unsafe {
            DeviceIoControl(
                self.volume.as_raw_handle(),
                FSCTL_GET_NTFS_FILE_RECORD,
                (&input as *const i64).cast(),
                size_of::<i64>() as u32,
                output.as_mut_ptr().cast(),
                output.len() as u32,
                &mut returned,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let bytes = output
            .get(..returned as usize)
            .ok_or_else(|| invalid("oversized file record reply"))?;
        file_record_reply(slot, bytes)
    }

    fn kernel_body<'a>(
        &mut self,
        reply: &RecordReply,
        output: &'a mut [u8],
    ) -> io::Result<&'a mut [u8]> {
        let start = std::mem::offset_of!(NTFS_FILE_RECORD_OUTPUT_BUFFER, FileRecordBuffer);
        if !reply.in_use || reply.length != self.record_size {
            return Err(invalid("invalid active kernel record length or flags"));
        }
        let body = output
            .get_mut(start..start + self.record_size)
            .ok_or_else(|| invalid("truncated kernel record"))?;
        if ntfs::prepare_kernel_record(body).is_err() {
            let mut raw = self.record(reply.reference.index(), Purpose::Recheck, None)?;
            ntfs::verify_restored_kernel_record(body, raw.bytes())?;
        }
        Ok(body)
    }

    fn kernel_extension(
        &mut self,
        reply: Option<RecordReply>,
        extension: Reference,
        owner: Reference,
        output: &mut [u8],
    ) -> io::Result<Aligned> {
        let reply = reply
            .filter(|reply| reply.reference == extension && reply.owner == owner)
            .ok_or_else(|| invalid("wrong kernel attribute extension record"))?;
        let body = self.kernel_body(&reply, output)?;
        let mut result = Aligned::new(body.len(), self.alignment);
        result.bytes().copy_from_slice(body);
        Ok(result)
    }

    fn decode_live_record(
        &mut self,
        slot: u64,
        reference: Reference,
        owner: Reference,
        record: &mut [u8],
    ) -> io::Result<Update> {
        if record.get(..4) != Some(b"FILE") {
            return Err(invalid("file record signature changed after lookup"));
        }
        let sequence = u16::from_le_bytes(record[16..18].try_into().unwrap());
        let in_use = u16::from_le_bytes(record[22..24].try_into().unwrap()) & 1 != 0;
        let base = u64::from_le_bytes(record[32..40].try_into().unwrap());
        if sequence != (reference.0 >> 48) as u16 || !in_use || base != owner.0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "slot {slot} changed after lookup: expected sequence {}, saw {sequence}; in use={in_use}; owner matched={}",
                    reference.0 >> 48,
                    base == owner.0
                ),
            ));
        }
        if owner.0 != 0 {
            return Ok(Update::Extension(owner));
        }
        let mut extension_buffer = Vec::new();
        let record = self
            .parse(record, slot, None, false, |disk, extension, owner| {
                extension_buffer.resize(
                    disk.record_size + size_of::<NTFS_FILE_RECORD_OUTPUT_BUFFER>(),
                    0,
                );
                let reply = disk.query_record(extension.index(), &mut extension_buffer)?;
                disk.kernel_extension(reply, extension, owner, &mut extension_buffer)
                    .map_err(|error| {
                        io::Error::new(
                            error.kind(),
                            format!("extension {}: {error}", extension.index()),
                        )
                    })
            })?
            .filter(|record| record.reference == reference)
            .ok_or_else(|| invalid("file record changed during decode"))?;
        Ok(Update::Record(record))
    }

    fn finish_record(
        &mut self,
        record: &mut FileRecord,
        streams: Streams,
        reparse_lcn: Option<u64>,
        directory: bool,
        use_filename_tag: bool,
    ) -> io::Result<()> {
        let details = &mut record.details;
        streams.finish(details, self.cluster as u64)?;
        // NTFS counts DOS FILE_NAME attributes in the record header. A DOS
        // alias is a second name for the same directory entry, not a hardlink.
        let dos = details
            .names
            .iter()
            .filter(|name| name.namespace == 2)
            .count() as u32;
        details.names.retain(|name| name.namespace != 2);
        record.links = record.links.saturating_sub(dos);
        if let Some(lcn) = reparse_lcn {
            if let Some(tag) = use_filename_tag
                .then(|| details.filename_reparse_tag())
                .flatten()
            {
                details.tag = tag;
            } else {
                // A long symlink can keep its tag in a nonresident reparse body.
                let mut buffer = Aligned::new(self.sector, self.alignment);
                self.read_physical(self.cluster_offset(lcn)?, buffer.bytes(), Purpose::Reparse)?;
                details.tag = u32::from_le_bytes(buffer.bytes()[..4].try_into().unwrap());
            }
        }
        record.kind = win::kind(details.flags, details.tag, directory);
        Ok(())
    }

    fn read_metadata_allocation(&self, details: &mut Details, attr: &Attribute<'_>) {
        if attr.kind == DATA || !attr.nonresident {
            return;
        }
        let count = attr.runs().and_then(|mut runs| {
            runs.try_fold(0u64, |count, run| {
                let run = run?;
                let Some(lcn) = run.lcn else { return Ok(count) };
                if lcn
                    .checked_add(run.clusters)
                    .is_none_or(|end| end > self.total_clusters)
                {
                    return Err(invalid("metadata run outside NTFS volume"));
                }
                count
                    .checked_add(run.clusters)
                    .ok_or_else(|| invalid("metadata run overflow"))
            })
        });
        if let Ok(count) = count {
            details.metadata_clusters = details.metadata_clusters.saturating_add(count);
        }
    }

    fn read_details(
        &mut self,
        details: &mut Details,
        streams: &mut Streams,
        reparse_lcn: &mut Option<u64>,
        attr: &Attribute<'_>,
    ) -> io::Result<()> {
        if attr.kind == DATA {
            return streams.read(details, attr);
        }
        self.read_metadata_allocation(details, attr);
        if attr.kind != REPARSE || !attr.nonresident {
            return details.read(attr);
        }
        if attr.start()? == 0 {
            details.nonresident_reparse = true;
            let first = attr
                .runs()?
                .next()
                .transpose()?
                .filter(|run| run.vcn == 0)
                .and_then(|run| run.lcn)
                .ok_or_else(|| invalid("missing reparse data run"))?;
            *reparse_lcn = Some(first);
        }
        Ok(())
    }

    fn list(&mut self, attr: &Attribute<'_>) -> io::Result<Vec<ntfs::ListEntry>> {
        if !attr.nonresident {
            return ntfs::attribute_list(attr.resident()?);
        }
        let len =
            usize::try_from(attr.logical()?).map_err(|_| invalid("attribute list too large"))?;
        if attr.start()? != 0 || len > 64 << 20 {
            return Err(invalid("unsupported attribute list length or VCN"));
        }
        let mut output = Aligned::new(len.div_ceil(self.cluster) * self.cluster, self.alignment);
        let mut written = 0;
        for run in attr.runs()? {
            let run = run?;
            let lcn = run.lcn.ok_or_else(|| invalid("sparse attribute list"))?;
            if run.vcn != (written / self.cluster) as u64 {
                return Err(invalid("fragmented attribute list gap"));
            }
            let run_bytes =
                (run.clusters.min((output.length / self.cluster) as u64) as usize) * self.cluster;
            let length = run_bytes.min(output.length - written);
            self.read_physical(
                self.cluster_offset(lcn)?,
                &mut output.bytes()[written..written + length],
                Purpose::AttributeList,
            )?;
            written += length;
            if written >= len {
                break;
            }
        }
        if written < len {
            return Err(invalid("incomplete attribute list"));
        }
        ntfs::attribute_list(&output.bytes()[..len])
    }

    fn record(
        &mut self,
        index: u64,
        purpose: Purpose,
        cache: Option<RecordCache<'_>>,
    ) -> io::Result<Aligned> {
        let offset = index
            .checked_mul(self.record_size as u64)
            .ok_or_else(|| invalid("record offset overflow"))?;
        if offset >= self.valid {
            return Err(invalid("record outside the MFT"));
        }
        let mut bytes = Aligned::new(self.record_size, self.alignment);
        if let Some(record) = cache.and_then(|cache| cache.get(index, self.record_size)) {
            bytes.bytes().copy_from_slice(record);
            self.cached_records += 1;
        } else {
            self.read_mft(offset, bytes.bytes(), purpose)?;
        }
        Ok(bytes)
    }

    fn read_mft(
        &mut self,
        mut offset: u64,
        mut bytes: &mut [u8],
        purpose: Purpose,
    ) -> io::Result<()> {
        while !bytes.is_empty() {
            let (physical, length) = self.physical_region(offset, bytes.len())?;
            self.read_physical(physical, &mut bytes[..length], purpose)?;
            offset += length as u64;
            bytes = &mut bytes[length..];
        }
        Ok(())
    }

    fn physical_region(&self, offset: u64, maximum: usize) -> io::Result<(u64, usize)> {
        let vcn = offset / self.cluster as u64;
        let i = self.runs.partition_point(|run| run.vcn <= vcn);
        let run = i
            .checked_sub(1)
            .and_then(|i| self.runs.get(i))
            .copied()
            .ok_or_else(|| invalid("unmapped MFT VCN"))?;
        let within = offset - self.cluster_offset(run.vcn)?;
        let len = self
            .cluster_offset(run.clusters)?
            .checked_sub(within)
            .filter(|&len| len > 0)
            .ok_or_else(|| invalid("gap in MFT VCN mapping"))?;
        let lcn = run.lcn.ok_or_else(|| invalid("sparse MFT run"))?;
        let physical = self
            .cluster_offset(lcn)?
            .checked_add(within)
            .ok_or_else(|| invalid("MFT offset overflow"))?;
        Ok((physical, len.min(maximum as u64) as usize))
    }

    fn cluster_offset(&self, cluster: u64) -> io::Result<u64> {
        cluster
            .checked_mul(self.cluster as u64)
            .ok_or_else(|| invalid("cluster offset overflow"))
    }

    fn read_physical(&mut self, offset: u64, bytes: &mut [u8], purpose: Purpose) -> io::Result<()> {
        let start = Instant::now();
        let result = self.read_aligned(offset, bytes);
        let elapsed = start.elapsed();
        self.read_elapsed += elapsed;
        let stats = &mut self.reads[purpose as usize];
        stats.calls += 1;
        stats.elapsed += elapsed;
        if result.is_ok() {
            self.read_bytes += bytes.len() as u64;
            stats.bytes += bytes.len() as u64;
        }
        result
    }

    fn read_aligned(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let prefix = (offset % self.sector as u64) as usize;
        if prefix != 0
            || bytes.len() % self.sector != 0
            || bytes.as_ptr().align_offset(self.sector) != 0
        {
            let needed = prefix + bytes.len();
            let length = needed.div_ceil(self.sector) * self.sector;
            let mut aligned = Aligned::new(length, self.alignment);
            self.volume.seek(SeekFrom::Start(offset - prefix as u64))?;
            self.volume.read_exact(aligned.bytes())?;
            bytes.copy_from_slice(&aligned.bytes()[prefix..needed]);
            return Ok(());
        }
        self.volume.seek(SeekFrom::Start(offset))?;
        self.volume.read_exact(bytes)
    }
}

fn volume_data(volume: &File) -> io::Result<NTFS_VOLUME_DATA_BUFFER> {
    let mut data = NTFS_VOLUME_DATA_BUFFER::default();
    let mut returned = 0;
    let ok = unsafe {
        DeviceIoControl(
            volume.as_raw_handle(),
            FSCTL_GET_NTFS_VOLUME_DATA,
            null(),
            0,
            (&mut data as *mut NTFS_VOLUME_DATA_BUFFER).cast(),
            size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
            &mut returned,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if returned < size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32 {
        return Err(invalid("short NTFS volume information"));
    }
    Ok(data)
}

fn read_accounting(volume: &File, metadata_clusters: u64) -> io::Result<Accounting> {
    let data = volume_data(volume)?;
    let unit = u64::from(data.BytesPerCluster);
    let bytes = |clusters| {
        u64::try_from(clusters)
            .ok()
            .and_then(|count| count.checked_mul(unit))
            .ok_or_else(|| invalid("invalid NTFS cluster count"))
    };
    let used = data
        .TotalClusters
        .checked_sub(data.FreeClusters)
        .ok_or_else(|| invalid("invalid NTFS free cluster count"))?;
    Ok(Accounting {
        physical_used_bytes: bytes(used)?,
        reserved_free_bytes: bytes(data.TotalReserved)?,
        non_data_metadata_bytes: metadata_clusters
            .checked_mul(unit)
            .ok_or_else(|| invalid("NTFS metadata allocation overflow"))?,
        observed_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_secs() as i64,
    })
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn assemble_snapshot(
    volume: &str,
    disk: &Mft,
    records: Vec<Option<FileRecord>>,
    issues: Vec<Issue>,
    full_started_at: i64,
    checkpoint: Option<UsnCheckpoint>,
) -> io::Result<Observations> {
    let metadata_clusters = records.iter().flatten().try_fold(0u64, |sum, record| {
        sum.checked_add(record.details.metadata_clusters)
    });
    let image = issues
        .is_empty()
        .then(|| pack(&records, full_started_at))
        .transpose()?;
    let mut observed = assemble(volume, records, issues)?;
    observed.accounting =
        metadata_clusters.and_then(|clusters| read_accounting(&disk.volume, clusters).ok());
    if observed.gaps.is_empty() {
        observed.raw = image;
    }
    observed.usn = checkpoint;
    Ok(observed)
}

fn pack(records: &[Option<FileRecord>], full_started_at: i64) -> io::Result<raw::Image> {
    let mut image = raw::Image {
        full_started_at,
        slots: raw::count(records.len())?,
        records: Vec::with_capacity(records.len()),
        names: Vec::with_capacity(records.len()),
        extensions: Vec::new(),
        text: String::new(),
    };
    for record in records.iter().flatten() {
        append_record(&mut image, record)?;
    }
    Ok(image)
}

fn append_record(image: &mut raw::Image, record: &FileRecord) -> io::Result<()> {
    let first_name = raw::count(image.names.len())?;
    for name in &record.details.names {
        image.names.push(raw::Name {
            parent: name.parent.0,
            offset: raw::count(image.text.len())?,
            bytes: raw::count(name.text.len())?,
        });
        image.text.push_str(&name.text);
    }
    let first_extension = raw::count(image.extensions.len())?;
    image
        .extensions
        .extend(record.extensions.iter().map(|value| value.0));
    image.records.push(raw::Record {
        reference: record.reference.0,
        logical: record.details.logical,
        allocated: record.details.allocated,
        metadata_clusters: record.details.metadata_clusters,
        created: record.details.created,
        modified: record.details.modified,
        first_name,
        names: raw::count(record.details.names.len())?,
        first_extension,
        extensions: raw::count(record.extensions.len())?,
        flags: record.details.flags,
        links: record.links,
        kind: match record.kind {
            Kind::File => 0,
            Kind::Dir => 1,
            Kind::Link => 2,
        },
        reserved: 0,
    });
    Ok(())
}

fn extension_owners(view: &raw::View<'_>) -> io::Result<HashMap<u64, Reference>> {
    let mut extensions = HashMap::new();
    for row in view.records {
        let reference = Reference(row.reference);
        for &id in view.extensions(row)? {
            let extension = Reference(id);
            if extensions.insert(extension.index(), reference).is_some() {
                return Err(invalid("duplicate extension in baseline"));
            }
        }
    }
    Ok(extensions)
}

fn merge_edits(
    view: &raw::View<'_>,
    slots: u32,
    mut changes: Vec<(u64, Option<FileRecord>)>,
) -> io::Result<raw::Image> {
    changes.sort_unstable_by_key(|change| change.0);
    let mut image = view.copy_arenas(slots, changes.len())?;
    let mut edits = changes.into_iter().peekable();
    for old in view.records {
        let slot = Reference(old.reference).index();
        while edits.peek().is_some_and(|edit| edit.0 < slot) {
            if let (_, Some(record)) = edits.next().unwrap() {
                append_record(&mut image, &record)?;
            }
        }
        if edits.peek().is_some_and(|edit| edit.0 == slot) {
            if let (_, Some(record)) = edits.next().unwrap() {
                append_record(&mut image, &record)?;
            }
        } else {
            image.records.push(*old);
        }
    }
    for (_, record) in edits {
        if let Some(record) = record {
            append_record(&mut image, &record)?;
        }
    }
    Ok(image)
}

enum Update {
    Absent,
    Extension(Reference),
    Record(FileRecord),
}

struct RecordReply {
    reference: Reference,
    owner: Reference,
    in_use: bool,
    length: usize,
}

fn file_record_reply(slot: u64, bytes: &[u8]) -> io::Result<Option<RecordReply>> {
    let at = std::mem::offset_of!(NTFS_FILE_RECORD_OUTPUT_BUFFER, FileRecordBuffer);
    let (header, body) = bytes
        .split_at_checked(at)
        .ok_or_else(|| invalid("short file record reply"))?;
    let reply = Reference(u64::from_le_bytes(header[..8].try_into().unwrap()));
    let length = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
    let body = body
        .get(..length)
        .filter(|body| body.len() >= 48 && &body[..4] == b"FILE")
        .ok_or_else(|| invalid("invalid file record reply"))?;
    if reply.index() < slot {
        return Ok(None);
    }
    if reply.index() != slot {
        return Err(invalid("file record reply returned a higher slot"));
    }
    let sequence = u16::from_le_bytes(body[16..18].try_into().unwrap());
    let reference = Reference::of(slot, sequence);
    if reply.0 >> 48 != 0 && reply != reference {
        return Err(invalid("file record reply sequence mismatch"));
    }
    let owner = Reference(u64::from_le_bytes(body[32..40].try_into().unwrap()));
    let in_use = u16::from_le_bytes(body[22..24].try_into().unwrap()) & 1 != 0;
    Ok(Some(RecordReply {
        reference,
        owner,
        in_use,
        length,
    }))
}

fn apply_changes(
    slots: u32,
    extension_owners: &HashMap<u64, Reference>,
    mut pending: BTreeSet<u64>,
    limit: usize,
    mut read: impl FnMut(u64) -> io::Result<Update>,
) -> Result<Vec<(u64, Option<FileRecord>)>, String> {
    let mut done = BTreeSet::new();
    let mut changes = Vec::new();
    while let Some(slot) = pending.pop_first() {
        if !done.insert(slot) {
            continue;
        }
        if done.len() > limit {
            return Err("too_many_changed_records".into());
        }
        if let Some(owner) = extension_owners.get(&slot) {
            pending.insert(owner.index());
        }
        if slot >= u64::from(slots) {
            return Err("changed_file_outside_mft".into());
        }
        let update =
            read(slot).map_err(|error| format!("file_record_read_failed: slot {slot}: {error}"))?;
        let replacement = match update {
            Update::Absent => None,
            Update::Extension(owner) => {
                if owner.index() == slot {
                    return Err("invalid_extension_owner".into());
                }
                pending.insert(owner.index());
                None
            }
            // Replace the prior sequence, names and streams as one record.
            Update::Record(record) => {
                if record.details.corrupt_allocation {
                    return Err("changed_record_allocation_corrupt".into());
                }
                Some(record)
            }
        };
        changes.push((slot, replacement));
    }
    Ok(changes)
}

fn assemble_packed(volume: &str, image: &raw::Image) -> io::Result<Vec<Entry>> {
    struct PackedEdge {
        slot: u32,
        name: u32,
        next: u32,
    }
    let view = image.view();
    let mut records = vec![None; image.slots as usize];
    for row in view.records {
        let slot = Reference(row.reference).index() as usize;
        let index = records
            .get_mut(slot)
            .ok_or_else(|| invalid("packed record outside MFT"))?;
        if index.replace(row).is_some() || row.kind > 2 {
            return Err(invalid("invalid packed MFT record"));
        }
    }
    let root = records[ROOT]
        .filter(|row| row.kind == 1)
        .ok_or_else(|| invalid("missing packed NTFS root"))?;
    let mut heads = vec![NodeId::MAX; records.len()];
    let mut edges = Vec::with_capacity(image.names.len());
    for row in view.records {
        let slot = Reference(row.reference).index() as usize;
        if slot == ROOT || reserved(slot, row.names) {
            continue;
        }
        for (offset, name) in view.names(row)?.iter().enumerate() {
            let parent = Reference(name.parent).index() as usize;
            let valid_parent = records
                .get(parent)
                .and_then(|row| *row)
                .is_some_and(|row| row.reference == name.parent && row.kind != 0);
            if !valid_parent || parent == slot {
                return Err(invalid("orphan in incremental MFT"));
            }
            let id = raw::count(edges.len())?;
            edges.push(PackedEdge {
                slot: slot as u32,
                name: row.first_name + offset as u32,
                next: heads[parent],
            });
            heads[parent] = id;
        }
    }
    let mut entries = Vec::with_capacity(edges.len() + 1);
    entries.push(packed_entry(root, None, volume.to_owned()));
    let mut seen = vec![false; records.len()];
    seen[ROOT] = true;
    let mut pending = vec![(ROOT, 0)];
    while let Some((slot, parent)) = pending.pop() {
        let mut edge_id = heads[slot];
        while edge_id != NodeId::MAX {
            let edge = &edges[edge_id as usize];
            let slot = edge.slot as usize;
            let record = records[slot].ok_or_else(|| invalid("missing packed MFT child"))?;
            if record.kind == 1 && seen[slot] {
                return Err(invalid("directory cycle in incremental MFT"));
            }
            let name = view.text(view.name(edge.name)?)?;
            if name.is_empty() || name.contains(['\\', '/', '\0']) {
                return Err(invalid("invalid name in incremental MFT"));
            }
            let node = raw::count(entries.len())?;
            entries.push(packed_entry(record, Some(parent), name.to_owned()));
            seen[slot] = true;
            if record.kind == 1 {
                pending.push((slot, node));
            }
            edge_id = edge.next;
        }
    }
    if view.records.iter().any(|row| {
        let slot = Reference(row.reference).index() as usize;
        !seen[slot] && !reserved(slot, row.names)
    }) {
        return Err(invalid("unreachable record in incremental MFT"));
    }
    Ok(entries)
}

fn reserved(slot: usize, names: u32) -> bool {
    (12..=15).contains(&slot) && names == 0
}

fn packed_entry(record: &raw::Record, parent: Option<NodeId>, name: String) -> Entry {
    Entry {
        parent,
        name,
        kind: match record.kind {
            0 => Kind::File,
            1 => Kind::Dir,
            _ => Kind::Link,
        },
        flags: win::stat_flags(record.flags),
        logical: record.logical,
        allocated: record.allocated,
        created: win::unix_seconds(record.created),
        modified: win::unix_seconds(record.modified),
        file_id: record.reference,
        links: record.links,
    }
}

#[derive(Debug)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct IncrementalTiming {
    pub unpack: Duration,
    pub journal: Duration,
    pub resolve: Duration,
    pub assemble: Duration,
    pub slots_read: usize,
    pub parent_slots: usize,
    pub parent_lookup_us: u64,
}

fn changed_slots(changes: &usn::Changes, metadata_refs: &[u64]) -> (BTreeSet<u64>, BTreeSet<u64>) {
    let mut pending: BTreeSet<_> = changes
        .records
        .iter()
        .map(|reference| reference.index())
        .collect();
    // NTFS can update these fixed metadata files without a normal file operation.
    pending.extend(0..12);
    pending.extend(metadata_refs.iter().map(|&id| Reference(id).index()));
    let parents = changes
        .parents
        .iter()
        .map(|reference| reference.index())
        .filter(|slot| pending.insert(*slot))
        .collect();
    (pending, parents)
}

pub(crate) fn incremental(
    volume: &str,
    base: &UsnCheckpoint,
    image: &raw::View<'_>,
    metadata_refs: &[u64],
    limit: usize,
) -> Result<(Observations, u64, IncrementalTiming), String> {
    let journal_start = Instant::now();
    let mut disk = Mft::open(volume, 0).map_err(|error| format!("mft_open_failed: {error}"))?;
    let high = *disk.journal.as_ref().map_err(Clone::clone)?;
    let changes = usn::changes(&disk.volume, base, high, limit)?;
    let journal_time = journal_start.elapsed();
    let unpack_start = Instant::now();
    let slots = raw::count((disk.valid / disk.record_size as u64) as usize)
        .map_err(|error| format!("mft_geometry_changed: {error}"))?;
    if slots < image.slots {
        return Err("mft_shrank".into());
    }
    let owners = extension_owners(image)
        .map_err(|error| format!("invalid_incremental_baseline: {error}"))?;
    let unpack = unpack_start.elapsed();
    let resolve_start = Instant::now();
    let (pending, parents) = changed_slots(&changes, metadata_refs);
    let mut response = vec![0; disk.record_size + size_of::<NTFS_FILE_RECORD_OUTPUT_BUFFER>()];
    let budget = limit.saturating_add(12).saturating_add(metadata_refs.len());
    let mut parent_lookup = Duration::ZERO;
    let edits = apply_changes(slots, &owners, pending, budget, |slot| {
        let clock = parents.contains(&slot).then(Instant::now);
        let record = disk.live_record(slot, &mut response);
        if let Some(clock) = clock {
            parent_lookup += clock.elapsed();
        }
        record
    })?;
    let resolve = resolve_start.elapsed();
    let current = usn::query(&disk.volume)?;
    if current.id != high.id || current.first > high.next || current.next < high.next {
        return Err("journal_changed_during_read".into());
    }
    let slots_read = edits.len();
    let merge_start = Instant::now();
    let image = merge_edits(image, slots, edits)
        .map_err(|error| format!("incremental_edit_failed: {error}"))?;
    let unpack = unpack + merge_start.elapsed();
    let assemble_start = Instant::now();
    let entries = assemble_packed(volume, &image)
        .map_err(|error| format!("incremental_assembly_failed: {error}"))?;
    let clusters = image
        .records
        .iter()
        .try_fold(0u64, |sum, row| sum.checked_add(row.metadata_clusters));
    let accounting = clusters.and_then(|clusters| read_accounting(&disk.volume, clusters).ok());
    let observations = Observations {
        entries,
        gaps: Vec::new(),
        accounting,
        stable_file_ids: true,
        raw: Some(image),
        usn: Some(high.checkpoint()),
        incremental: None,
    };
    let timings = IncrementalTiming {
        unpack,
        journal: journal_time,
        resolve,
        assemble: assemble_start.elapsed(),
        slots_read,
        parent_slots: parents.len(),
        parent_lookup_us: parent_lookup.as_micros() as u64,
    };
    Ok((observations, changes.records.len() as u64, timings))
}

#[cfg(test)]
pub(crate) fn profile_live_records(volume: &str, raw: &raw::View<'_>, samples: &[usize]) {
    let slots: Vec<_> = raw
        .records
        .iter()
        .filter(|record| record.kind == 0 && record.allocated != 0)
        .map(|record| Reference(record.reference).index())
        .collect();
    for &sample in samples {
        assert!(slots.len() >= sample);
        let mut disk = Mft::open(volume, 0).unwrap();
        let mut buffer = vec![0; disk.record_size + size_of::<NTFS_FILE_RECORD_OUTPUT_BUFFER>()];
        let start = Instant::now();
        let failed = (0..sample)
            .filter(|index| {
                let slot = slots[index * slots.len() / sample];
                disk.live_record(slot, &mut buffer).is_err()
            })
            .count();
        eprintln!(
            "{volume} record_queries={sample} elapsed={:?} errors={failed}",
            start.elapsed()
        );
    }
}

#[cfg(test)]
pub(crate) fn audit_live_allocation_changes(
    volume: &str,
    before: &raw::View<'_>,
    after: &raw::View<'_>,
    incremental: &UsnCheckpoint,
    full: &UsnCheckpoint,
) -> Result<(), String> {
    let handle = win::volume_handle(volume).map_err(|error| error.to_string())?;
    let later = usn::query(&handle)?;
    if full.journal_id != later.id {
        return Err("the journal changed after the full comparison".into());
    }
    let full_start = usn::Journal {
        next: full.next_usn,
        ..later
    };
    let read =
        |base, high| usn::changes(&handle, base, high, 100_000).map(|changes| changes.records);
    let before_full = read(incremental, full_start)?;
    let after_full_started = read(full, later)?;
    let mut groups = [(0usize, 0u64, 0u64); 3];
    let includes = |changed: &std::collections::HashSet<Reference>,
                    old: Option<&raw::Record>,
                    new: Option<&raw::Record>| {
        [(before, old), (after, new)]
            .into_iter()
            .any(|(image, row)| {
                row.is_some_and(|row| {
                    changed.contains(&Reference(row.reference))
                        || image.extensions(row).is_ok_and(|extensions| {
                            extensions
                                .iter()
                                .any(|&id| changed.contains(&Reference(id)))
                        })
                })
            })
    };
    let allocated = |row: Option<&raw::Record>| {
        row.filter(|row| row.kind == 0 && row.names != 0)
            .map_or(0, |row| row.allocated)
    };
    let mut left = before.records.iter().peekable();
    let mut right = after.records.iter().peekable();
    loop {
        let (old, new) = match (left.peek(), right.peek()) {
            (None, None) => break,
            (Some(_), None) => (left.next(), None),
            (None, Some(_)) => (None, right.next()),
            (Some(a), Some(b)) => match Reference(a.reference)
                .index()
                .cmp(&Reference(b.reference).index())
            {
                std::cmp::Ordering::Less => (left.next(), None),
                std::cmp::Ordering::Equal => (left.next(), right.next()),
                std::cmp::Ordering::Greater => (None, right.next()),
            },
        };
        let (previous, current) = (allocated(old), allocated(new));
        if previous == current {
            continue;
        }
        let group = if includes(&before_full, old, new) {
            0
        } else if includes(&after_full_started, old, new) {
            1
        } else {
            2
        };
        groups[group].0 += 1;
        groups[group].1 += current.saturating_sub(previous);
        groups[group].2 += previous.saturating_sub(current);
    }
    for (label, (records, added, removed)) in
        ["before_full_start", "after_full_start", "no_matching_usn"]
            .into_iter()
            .zip(groups)
    {
        eprintln!(
            "{label} slots={records} added={added} removed={removed} net={}",
            i128::from(added) - i128::from(removed)
        );
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn ntfs_space(volume: &str) -> io::Result<(u64, u64)> {
    let accounting = read_accounting(&win::volume_handle(volume)?, 0)?;
    Ok((
        accounting.physical_used_bytes,
        accounting.reserved_free_bytes,
    ))
}

#[cfg(test)]
pub(crate) fn test_reparse_tag(volume: &str, file_id: u64) -> io::Result<(u32, bool)> {
    let mut disk = Mft::open(volume, 0)?;
    let reference = Reference(file_id);
    let mut bytes = disk.record(reference.index(), Purpose::Recheck, None)?;
    let record = disk
        .parse(
            bytes.bytes(),
            reference.index(),
            None,
            false,
            |disk, extension, _| disk.record(extension.index(), Purpose::Extension, None),
        )?
        .filter(|record| record.reference == reference)
        .ok_or_else(|| invalid("reparse fixture reference changed"))?;
    Ok((record.details.tag, record.details.nonresident_reparse))
}

struct Aligned {
    storage: Vec<u8>,
    start: usize,
    length: usize,
}

impl Aligned {
    fn new(length: usize, alignment: usize) -> Self {
        let storage = vec![0; length + alignment - 1];
        let start = storage.as_ptr().align_offset(alignment);
        Self {
            storage,
            start,
            length,
        }
    }

    fn bytes(&mut self) -> &mut [u8] {
        &mut self.storage[self.start..self.start + self.length]
    }
    fn bytes_ref(&self) -> &[u8] {
        &self.storage[self.start..self.start + self.length]
    }
}

struct Edge {
    record: usize,
    next: usize,
    name: String,
}

struct Issue {
    record: usize,
    reason: &'static str,
    names: Vec<Name>,
}

fn assemble(
    volume: &str,
    mut records: Vec<Option<FileRecord>>,
    mut issues: Vec<Issue>,
) -> io::Result<Observations> {
    let root = records
        .get(ROOT)
        .and_then(Option::as_ref)
        .filter(|root| root.kind == Kind::Dir)
        .ok_or_else(|| invalid("missing NTFS root"))?;
    let mut entries = vec![entry(root, None, volume.into())];
    let root_corrupt = root.details.corrupt_allocation;
    let mut gaps = Vec::new();
    let mut heads = vec![NONE; records.len()];
    let mut edges = Vec::new();
    for index in 0..records.len() {
        if (12..=15).contains(&index)
            && records[index]
                .as_ref()
                .is_some_and(|record| record.details.names.is_empty())
        {
            // NTFS reserves these in-use records even when they have no name.
            records[index] = None;
        }
        let Some(record) = records[index].as_mut() else {
            continue;
        };
        if index == ROOT {
            continue;
        }
        let names = std::mem::take(&mut record.details.names);
        for name in names {
            let parent = name.parent.index() as usize;
            let Some(parent_record) = records.get(parent).and_then(Option::as_ref) else {
                issues.push(Issue {
                    record: index,
                    reason: "orphan",
                    names: vec![name],
                });
                continue;
            };
            if parent_record.reference != name.parent
                || parent_record.kind == Kind::File
                || parent == index
            {
                issues.push(Issue {
                    record: index,
                    reason: "orphan",
                    names: vec![name],
                });
                continue;
            }
            if name.text.is_empty() || name.text.contains(['\\', '/', '\0']) {
                issues.push(Issue {
                    record: index,
                    reason: "corrupt_record",
                    names: vec![name],
                });
                continue;
            }
            edges.push(Edge {
                record: index,
                next: heads[parent],
                name: name.text,
            });
            heads[parent] = edges.len() - 1;
        }
    }
    // Follow only valid directory edges from record 5. Cycles and disconnected
    // subtrees never enter the snapshot.
    let mut visited = vec![false; records.len()];
    let mut directory_nodes = vec![NodeId::MAX; records.len()];
    visited[ROOT] = true;
    directory_nodes[ROOT] = 0;
    let mut pending = vec![(ROOT, 0)];
    while let Some((parent_record, parent)) = pending.pop() {
        let mut id = heads[parent_record];
        while id != NONE {
            let edge = &mut edges[id];
            let record = records[edge.record]
                .as_ref()
                .ok_or_else(|| invalid("missing child record"))?;
            if record.kind == Kind::Dir && visited[edge.record] {
                entries[parent as usize].flags |= flags::INCOMPLETE;
                gaps.push(Gap {
                    path: path_in_entries(&entries, parent),
                    reason: "orphan".into(),
                });
            } else {
                let node =
                    NodeId::try_from(entries.len()).map_err(|_| invalid("too many paths"))?;
                entries.push(entry(record, Some(parent), std::mem::take(&mut edge.name)));
                if record.details.corrupt_allocation {
                    gaps.push(Gap {
                        path: path_in_entries(&entries, node),
                        reason: "corrupt_record".into(),
                    });
                }
                if record.kind == Kind::Dir {
                    directory_nodes[edge.record] = node;
                    pending.push((edge.record, node));
                }
                visited[edge.record] = true;
            }
            id = edge.next;
        }
    }
    for issue in &issues {
        visited[issue.record] = true;
        apply_issue(
            volume,
            &records,
            &directory_nodes,
            &mut entries,
            &mut gaps,
            issue,
        );
    }
    let omitted = (0..records.len()).filter(|&index| records[index].is_some() && !visited[index]);
    for index in omitted {
        mark_unknown(volume, &mut entries, &mut gaps, index, "orphan");
    }
    if root_corrupt {
        gaps.push(Gap {
            path: format!("{volume}\\"),
            reason: "corrupt_record".into(),
        });
    }
    Ok(Observations {
        entries,
        gaps,
        accounting: None,
        stable_file_ids: true,
        raw: None,
        usn: None,
        incremental: None,
    })
}

fn entry(record: &FileRecord, parent: Option<NodeId>, name: String) -> Entry {
    Entry {
        parent,
        name,
        kind: record.kind,
        flags: win::stat_flags(record.details.flags)
            | if record.details.corrupt_allocation {
                flags::INCOMPLETE
            } else {
                0
            },
        logical: record.details.logical,
        allocated: record.details.allocated,
        created: win::unix_seconds(record.details.created),
        modified: win::unix_seconds(record.details.modified),
        file_id: record.reference.0,
        links: record.links,
    }
}

fn apply_issue(
    volume: &str,
    records: &[Option<FileRecord>],
    directories: &[NodeId],
    entries: &mut [Entry],
    gaps: &mut Vec<Gap>,
    issue: &Issue,
) {
    let mut known = false;
    for name in &issue.names {
        let parent = name.parent.index() as usize;
        let Some(record) = records.get(parent).and_then(Option::as_ref) else {
            continue;
        };
        let node = directories[parent];
        if record.reference != name.parent || node == NodeId::MAX {
            continue;
        }
        known = true;
        entries[node as usize].flags |= flags::INCOMPLETE;
        let parent_path = path_in_entries(entries, node);
        let path = if name.text.is_empty() || name.text.contains(['\\', '/', '\0']) {
            parent_path
        } else {
            format!("{}\\{}", parent_path.trim_end_matches('\\'), name.text)
        };
        gaps.push(Gap {
            path,
            reason: issue.reason.into(),
        });
    }
    if !known {
        mark_unknown(volume, entries, gaps, issue.record, issue.reason);
    }
}

fn mark_unknown(
    volume: &str,
    entries: &mut [Entry],
    gaps: &mut Vec<Gap>,
    record: usize,
    reason: &str,
) {
    entries[0].flags |= flags::INCOMPLETE;
    gaps.push(Gap {
        path: format!("{volume}\\$MFT#{record}"),
        reason: format!("{reason}_parent_unknown"),
    });
}

fn path_in_entries(entries: &[Entry], mut node: NodeId) -> String {
    let mut parts = Vec::new();
    loop {
        let entry = &entries[node as usize];
        parts.push(entry.name.as_str());
        let Some(parent) = entry.parent else {
            break;
        };
        node = parent;
    }
    parts.reverse();
    let mut path = parts.join("\\");
    if parts.len() == 1 {
        path.push('\\');
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{Index, IndexBuilder, Meta};

    #[test]
    #[ignore = "measures raw C: MFT reads without parsing records"]
    fn pure_mft_read_c() {
        pure_mft_read("C:");
    }

    #[test]
    #[ignore = "measures raw D: MFT reads without parsing records"]
    fn pure_mft_read_d() {
        pure_mft_read("D:");
    }

    #[test]
    #[ignore = "compares independent read-only C: volume handles without parsing"]
    fn pure_mft_parallel_c() {
        let disk = Mft::open("C:", 0).unwrap();
        for workers in [2, 4, 8] {
            let chunk = 4 << 20;
            let range = disk.valid.div_ceil(workers * chunk) * chunk;
            let clock = Instant::now();
            let bytes = std::thread::scope(|scope| {
                let jobs = (0..workers)
                    .filter_map(|worker| {
                        let start = worker * range;
                        let end = (start + range).min(disk.valid);
                        if start >= end {
                            return None;
                        }
                        Some(scope.spawn(move || {
                            let mut local = Mft::open("C:", 0).unwrap();
                            let mut buffer = Aligned::new(chunk as usize, local.alignment);
                            let mut offset = start;
                            while offset < end {
                                let length = (end - offset).min(chunk) as usize;
                                let bytes = &mut buffer.bytes()[..length];
                                local.read_mft(offset, bytes, Purpose::Bulk).unwrap();
                                offset += std::hint::black_box(bytes).len() as u64;
                            }
                            offset - start
                        }))
                    })
                    .collect::<Vec<_>>();
                jobs.into_iter().map(|job| job.join().unwrap()).sum::<u64>()
            });
            assert_eq!(bytes, disk.valid);
            eprintln!(
                "C: pure_io_parallel chunk={chunk} handles={workers} bytes={bytes} elapsed={:?}",
                clock.elapsed()
            );
        }
    }

    fn pure_mft_read(volume: &str) {
        for (chunk, depth) in [
            (4 << 20, 0),
            (256 << 10, 4),
            (1 << 20, 4),
            (1 << 20, 8),
            (1 << 20, 16),
            (4 << 20, 8),
            (4 << 20, 16),
            (4 << 20, 0),
        ] {
            let mut disk = Mft::open(volume, 0).unwrap();
            let clock = Instant::now();
            let mut reader = Blocks::new(
                volume,
                &disk,
                ScanOptions {
                    overlap: (depth != 0).then_some((chunk, depth)),
                    sync_bytes: Some(chunk),
                    ..Default::default()
                },
            )
            .unwrap();
            let mut offset = 0;
            while offset < disk.valid {
                let bytes = reader.next(&mut disk, offset).unwrap();
                offset += std::hint::black_box(bytes).len() as u64;
            }
            eprintln!(
                "{volume} pure_io chunk={chunk} depth={depth} bytes={offset} elapsed={:?}",
                clock.elapsed()
            );
        }
    }

    fn directory(id: usize, parent: usize, name: &str) -> FileRecord {
        FileRecord {
            reference: Reference::of(id as u64, 1),
            kind: Kind::Dir,
            links: 1,
            extensions: Vec::new(),
            details: Details {
                names: vec![Name {
                    parent: Reference::of(parent as u64, 1),
                    text: name.into(),
                    namespace: 1,
                    reparse_tag: None,
                }],
                ..Details::default()
            },
        }
    }

    fn tree() -> Vec<Option<FileRecord>> {
        let mut records = std::iter::repeat_with(|| None).take(16).collect::<Vec<_>>();
        records[ROOT] = Some(directory(ROOT, ROOT, "C:"));
        records[6] = Some(directory(6, ROOT, "affected"));
        records[7] = Some(directory(7, ROOT, "unrelated"));
        records
    }

    #[test]
    fn corrupt_record_marks_its_known_parent_and_separately_counts_an_unknown_parent() {
        let records = tree();
        let issues = vec![
            Issue {
                record: 9,
                reason: "corrupt_record",
                names: vec![Name {
                    parent: Reference::of(6, 1),
                    text: "missing.bin".into(),
                    namespace: 1,
                    reparse_tag: None,
                }],
            },
            Issue {
                record: 10,
                reason: "corrupt_record",
                names: Vec::new(),
            },
        ];
        let obs = assemble("C:", records, issues).unwrap();
        assert_eq!(obs.gaps.len(), 2);
        assert_eq!(obs.gaps[0].path, r"C:\affected\missing.bin");
        assert_eq!(obs.gaps[0].reason, "corrupt_record");
        assert_eq!(obs.gaps[1].reason, "corrupt_record_parent_unknown");
        let mut builder = IndexBuilder::new(Meta {
            snapshot_id: "fixture".into(),
            volume: "C:".into(),
            volume_guid: String::new(),
            backend: "mft".into(),
            stable_file_ids: true,
            started_at: 0,
            finished_at: 0,
            nodes: 0,
            volume_size: 0,
            volume_free: 0,
            accounting: obs.accounting,
            usn: None,
            incremental: None,
            gaps: obs.gaps,
        });
        for entry in obs.entries {
            builder.push(entry).unwrap();
        }
        let index = builder.build().unwrap();
        assert_ne!(index.stat(index.root()).flags & flags::INCOMPLETE, 0);
        assert_ne!(
            index.stat(index.resolve(r"C:\affected").unwrap()).flags & flags::INCOMPLETE,
            0
        );
        assert_eq!(
            index.stat(index.resolve(r"C:\unrelated").unwrap()).flags & flags::INCOMPLETE,
            0
        );
    }

    #[test]
    fn unnamed_reserved_records_are_not_orphans() {
        let mut records = tree();
        for (id, slot) in records.iter_mut().enumerate().take(16).skip(12) {
            *slot = Some(FileRecord {
                reference: Reference::of(id as u64, 1),
                kind: Kind::File,
                links: 0,
                extensions: Vec::new(),
                details: Details::default(),
            });
        }
        let obs = assemble("C:", records, Vec::new()).unwrap();
        assert!(obs.gaps.is_empty());
    }

    #[test]
    fn fallback_allocation_keeps_the_file_and_its_corruption_gap() {
        let mut records = tree();
        let mut file = directory(9, 6, "partial.bin");
        file.kind = Kind::File;
        file.details.allocated = 8192;
        file.details.corrupt_allocation = true;
        records[9] = Some(file);
        let obs = assemble("C:", records, Vec::new()).unwrap();
        let partial = obs
            .entries
            .iter()
            .find(|entry| entry.name == "partial.bin")
            .unwrap();
        assert_eq!(partial.allocated, 8192);
        assert_ne!(partial.flags & flags::INCOMPLETE, 0);
        assert_eq!(obs.gaps.len(), 1);
        assert_eq!(obs.gaps[0].reason, "corrupt_record");
        assert_eq!(obs.gaps[0].path, r"C:\affected\partial.bin");
    }
}

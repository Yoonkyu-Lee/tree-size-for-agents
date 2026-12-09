use super::ntfs::{
    self, invalid, Attribute, Details, Reference, Run, Segment, DATA, LIST, REPARSE,
};
use super::{windows as win, Observations};
use crate::index::{flags, Entry, Gap, Kind, NodeId};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::mem::size_of;
use std::os::windows::io::AsRawHandle;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Ioctl::{FSCTL_GET_NTFS_VOLUME_DATA, NTFS_VOLUME_DATA_BUFFER};
use windows_sys::Win32::System::IO::DeviceIoControl;

const ROOT: usize = 5;
const NONE: usize = usize::MAX;

pub(crate) fn scan(
    volume: &str,
    progress: impl FnMut(u64, Option<f32>),
) -> io::Result<Observations> {
    scan_profiled(volume, progress).map(|(observations, _)| observations)
}

#[derive(Debug)]
pub(crate) struct Timing {
    pub bulk_read: Duration,
    pub auxiliary_read: Duration,
    pub decode: Duration,
    pub assemble: Duration,
    pub other: Duration,
    pub bulk_bytes: u64,
    pub auxiliary_bytes: u64,
}

pub(crate) fn scan_profiled(
    volume: &str,
    mut progress: impl FnMut(u64, Option<f32>),
) -> io::Result<(Observations, Timing)> {
    let start = Instant::now();
    let mut disk = Mft::open(volume)?;
    let count = usize::try_from(disk.valid / disk.record_size as u64)
        .map_err(|_| invalid("MFT record count overflow"))?;
    let mut records = Vec::new();
    records.try_reserve_exact(count).map_err(io::Error::other)?;
    let mut gaps = Vec::new();
    #[cfg(test)]
    let mut decode_errors = std::collections::BTreeMap::new();
    let block_size = (4 << 20).max(disk.cluster);
    let mut block = Aligned::new(block_size, disk.alignment);
    let mut record_offset = 0;
    let mut bulk_read = Duration::ZERO;
    let mut decode = Duration::ZERO;
    let mut decode_reads = Duration::ZERO;
    while records.len() < count {
        let length = (disk.valid - record_offset).min(block_size as u64) as usize;
        let read_before = disk.read_elapsed;
        disk.read_mft(record_offset, &mut block.bytes()[..length])?;
        bulk_read += disk.read_elapsed - read_before;
        let read_before = disk.read_elapsed;
        let decode_start = Instant::now();
        for bytes in block.bytes()[..length].chunks_exact_mut(disk.record_size) {
            let index = records.len() as u64;
            let fingerprint = bytes.first_chunk::<32>().copied();
            let record = match disk.parse(bytes, index) {
                Ok(record) => record,
                Err(_error) => {
                    #[cfg(test)]
                    {
                        let (count, _) = decode_errors
                            .entry(_error.to_string())
                            .or_insert((0, index));
                        *count += 1;
                    }
                    let changed = disk.record(index).ok().is_some_and(|fresh| {
                        fresh.bytes_ref().first_chunk::<32>().copied() != fingerprint
                    });
                    gap(
                        &mut gaps,
                        volume,
                        index,
                        if changed {
                            "changed_during_scan"
                        } else {
                            "corrupt_record"
                        },
                    );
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
    let assembly_start = Instant::now();
    let observations = assemble(volume, records, gaps, disk.cluster as u64)?;
    let assemble = assembly_start.elapsed();
    let auxiliary_read = disk.read_elapsed - bulk_read;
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
            auxiliary_bytes: disk.read_bytes.saturating_sub(record_offset),
        },
    ))
}

struct FileRecord {
    reference: Reference,
    details: Details,
    kind: Kind,
    links: u32,
}

struct Mft {
    volume: File,
    cluster: usize,
    alignment: usize,
    sector: usize,
    record_size: usize,
    valid: u64,
    runs: Vec<Run>,
    read_elapsed: Duration,
    read_bytes: u64,
}

impl Mft {
    fn open(volume: &str) -> io::Result<Self> {
        let volume = win::volume_handle(volume)?;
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
        let cluster = data.BytesPerCluster as usize;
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
            || returned < size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32
        {
            return Err(invalid("unsupported NTFS geometry"));
        }
        let mut disk = Self {
            volume,
            cluster,
            alignment,
            sector: data.BytesPerSector as usize,
            record_size,
            valid,
            runs: Vec::new(),
            read_elapsed: Duration::ZERO,
            read_bytes: 0,
        };
        let mut first = Aligned::new(record_size.max(data.BytesPerSector as usize), alignment);
        let first_lcn = u64::try_from(data.MftStartLcn).map_err(|_| invalid("invalid MFT LCN"))?;
        disk.read_physical(
            first_lcn
                .checked_mul(cluster as u64)
                .ok_or_else(|| invalid("MFT offset overflow"))?,
            first.bytes(),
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
            let mut bytes = disk.record(entry.reference.index())?;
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

    fn parse(&mut self, bytes: &mut [u8], index: u64) -> io::Result<Option<FileRecord>> {
        let Some(segment) = Segment::open(bytes)? else {
            return Ok(None);
        };
        if segment.base.0 != 0 {
            return Ok(None);
        }
        let reference = segment.reference(index);
        let mut details = Details::default();
        let mut list = Vec::new();
        for attr in segment.attributes() {
            let attr = attr?;
            if attr.kind == LIST {
                list = self.list(&attr)?;
            } else {
                self.read_details(&mut details, &attr)?;
            }
        }
        list.retain(|entry| entry.reference != reference);
        list.sort_unstable_by_key(|entry| entry.reference.0);
        for group in list.chunk_by(|a, b| a.reference == b.reference) {
            let ref_id = group[0].reference;
            let mut bytes = self.record(ref_id.index())?;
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
                        self.read_details(&mut details, attr)?;
                        found = true;
                        break;
                    }
                }
                if !found {
                    return Err(invalid("missing listed attribute"));
                }
            }
        }
        // NTFS counts DOS FILE_NAME attributes in the record header. A DOS
        // alias is a second name for the same directory entry, not a hardlink.
        let dos = details
            .names
            .iter()
            .filter(|name| name.namespace == 2)
            .count() as u32;
        details.names.retain(|name| name.namespace != 2);
        let links = u32::from(segment.links).saturating_sub(dos);
        let kind = win::kind(details.flags, details.tag, segment.directory);
        Ok(Some(FileRecord {
            reference,
            details,
            kind,
            links,
        }))
    }

    fn read_details(&mut self, details: &mut Details, attr: &Attribute<'_>) -> io::Result<()> {
        if attr.kind != REPARSE || !attr.nonresident {
            return details.read(attr);
        }
        if attr.start()? == 0 {
            let first = attr
                .runs()?
                .next()
                .transpose()?
                .filter(|run| run.vcn == 0)
                .and_then(|run| run.lcn)
                .ok_or_else(|| invalid("missing reparse data run"))?;
            let mut buffer = Aligned::new(self.sector, self.alignment);
            self.read_physical(self.cluster_offset(first)?, buffer.bytes())?;
            details.tag = u32::from_le_bytes(buffer.bytes()[..4].try_into().unwrap());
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

    fn record(&mut self, index: u64) -> io::Result<Aligned> {
        let offset = index
            .checked_mul(self.record_size as u64)
            .ok_or_else(|| invalid("record offset overflow"))?;
        if offset >= self.valid {
            return Err(invalid("record outside the MFT"));
        }
        let mut bytes = Aligned::new(self.record_size, self.alignment);
        self.read_mft(offset, bytes.bytes())?;
        Ok(bytes)
    }

    fn read_mft(&mut self, mut offset: u64, mut bytes: &mut [u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let vcn = offset / self.cluster as u64;
            let i = self.runs.partition_point(|run| run.vcn <= vcn);
            let run = i
                .checked_sub(1)
                .and_then(|i| self.runs.get(i))
                .copied()
                .ok_or_else(|| invalid("unmapped MFT VCN"))?;
            let within = offset - self.cluster_offset(run.vcn)?;
            let length = self
                .cluster_offset(run.clusters)?
                .checked_sub(within)
                .filter(|&len| len > 0)
                .ok_or_else(|| invalid("gap in MFT VCN mapping"))?;
            let lcn = run.lcn.ok_or_else(|| invalid("sparse MFT run"))?;
            let physical = self
                .cluster_offset(lcn)?
                .checked_add(within)
                .ok_or_else(|| invalid("MFT offset overflow"))?;
            let length = length.min(bytes.len() as u64) as usize;
            self.read_physical(physical, &mut bytes[..length])?;
            offset += length as u64;
            bytes = &mut bytes[length..];
        }
        Ok(())
    }

    fn cluster_offset(&self, cluster: u64) -> io::Result<u64> {
        cluster
            .checked_mul(self.cluster as u64)
            .ok_or_else(|| invalid("cluster offset overflow"))
    }

    fn read_physical(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        let start = Instant::now();
        let result = self.read_aligned(offset, bytes);
        self.read_elapsed += start.elapsed();
        if result.is_ok() {
            self.read_bytes += bytes.len() as u64;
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

fn assemble(
    volume: &str,
    mut records: Vec<Option<FileRecord>>,
    mut gaps: Vec<Gap>,
    cluster: u64,
) -> io::Result<Observations> {
    let root = records
        .get(ROOT)
        .and_then(Option::as_ref)
        .filter(|root| root.kind == Kind::Dir)
        .ok_or_else(|| invalid("missing NTFS root"))?;
    let mut entries = vec![entry(root, None, volume.into(), cluster)?];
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
                gap(&mut gaps, volume, index as u64, "orphan");
                continue;
            };
            if parent_record.reference != name.parent
                || parent_record.kind == Kind::File
                || parent == index
            {
                gap(&mut gaps, volume, index as u64, "orphan");
                continue;
            }
            if name.text.is_empty() || name.text.contains(['\\', '/', '\0']) {
                gap(&mut gaps, volume, index as u64, "corrupt_record");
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
    visited[ROOT] = true;
    let mut pending = vec![(ROOT, 0)];
    while let Some((parent_record, parent)) = pending.pop() {
        let mut id = heads[parent_record];
        while id != NONE {
            let edge = &mut edges[id];
            let record = records[edge.record]
                .as_ref()
                .ok_or_else(|| invalid("missing child record"))?;
            if record.kind == Kind::Dir && visited[edge.record] {
                gap(&mut gaps, volume, edge.record as u64, "orphan");
            } else {
                let node =
                    NodeId::try_from(entries.len()).map_err(|_| invalid("too many paths"))?;
                entries.push(entry(
                    record,
                    Some(parent),
                    std::mem::take(&mut edge.name),
                    cluster,
                )?);
                if record.kind == Kind::Dir {
                    pending.push((edge.record, node));
                }
                visited[edge.record] = true;
            }
            id = edge.next;
        }
    }
    let omitted = (0..records.len()).filter(|&index| records[index].is_some() && !visited[index]);
    for index in omitted {
        gap(&mut gaps, volume, index as u64, "orphan");
    }
    if !gaps.is_empty() {
        entries[0].flags |= flags::INCOMPLETE;
    }
    Ok(Observations { entries, gaps })
}

fn entry(
    record: &FileRecord,
    parent: Option<NodeId>,
    name: String,
    cluster: u64,
) -> io::Result<Entry> {
    Ok(Entry {
        parent,
        name,
        kind: record.kind,
        flags: win::stat_flags(record.details.flags),
        logical: record.details.logical,
        allocated: record
            .details
            .clusters
            .checked_mul(cluster)
            .ok_or_else(|| invalid("file allocation overflow"))?,
        created: win::unix_seconds(record.details.created),
        modified: win::unix_seconds(record.details.modified),
        file_id: record.reference.0,
        links: record.links,
    })
}

fn gap(gaps: &mut Vec<Gap>, volume: &str, index: u64, reason: &str) {
    gaps.push(Gap {
        path: format!("{volume}\\$MFT#{index}"),
        reason: reason.into(),
    });
}

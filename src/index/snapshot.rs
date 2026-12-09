use super::memory::{Arrays, Node};
use super::{raw, Accounting, Gap, IncrementalInfo, MemoryIndex, Meta, NodeId, UsnCheckpoint};
use bytemuck::{cast_slice, try_cast_slice, Pod, Zeroable};
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::mem::size_of;
use std::ops::Range;
use std::path::Path;
use xxhash_rust::xxh3::{xxh3_128, Xxh3};

const MAGIC: [u8; 8] = *b"TSAINDEX";
const EMBEDDED_RAW_VERSION: u32 = 3;
const VERSION: u32 = 4;
pub(super) const CHECKSUM_BYTES: usize = size_of::<u128>();

// All integers are little-endian. The header and arrays are naturally aligned.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Header {
    magic: [u8; 8],
    version: u32,
    root: u32,
    nodes: u32,
    children: u32,
    groups: u32,
    names: u32,
    meta_len: u64,
}

struct Layout {
    root: NodeId,
    nodes: Range<usize>,
    children: Range<usize>,
    groups: Range<usize>,
    names: Range<usize>,
    meta: Range<usize>,
    raw: Option<Range<usize>>,
    checksum: Option<Range<usize>>,
}

impl Layout {
    fn new(header: Header, len: u64) -> io::Result<Self> {
        if !cfg!(target_endian = "little")
            || header.magic != MAGIC
            || !(1..=VERSION).contains(&header.version)
            || header.root >= header.nodes
            || header.children != header.nodes - 1
            || header.groups > header.nodes
        {
            return Err(invalid("invalid snapshot header"));
        }
        let mut position = size_of::<Header>();
        let mut section = |bytes: u64| {
            let start = position;
            position = start.checked_add(usize::try_from(bytes).ok()?)?;
            Some(start..position)
        };
        let layout = (|| {
            let nodes = section(u64::from(header.nodes) * size_of::<Node>() as u64)?;
            let children = section(u64::from(header.children) * 4)?;
            let groups = section(u64::from(header.groups) * 4)?;
            let names = section(u64::from(header.names))?;
            let meta = section(header.meta_len)?;
            let raw = if header.version == EMBEDDED_RAW_VERSION {
                let padding = section(pad8(meta.end) as u64)?;
                let end = usize::try_from(len).ok()?.checked_sub(CHECKSUM_BYTES)?;
                let range = section(end.checked_sub(padding.end)? as u64)?;
                (!range.is_empty()).then_some(range)
            } else {
                None
            };
            Some(Self {
                root: header.root,
                nodes,
                children,
                groups,
                names,
                meta,
                raw,
                checksum: if header.version >= 2 {
                    Some(section(CHECKSUM_BYTES as u64)?)
                } else {
                    None
                },
            })
        })()
        .filter(|layout| layout.checksum.as_ref().unwrap_or(&layout.meta).end as u64 == len);
        layout.ok_or_else(|| invalid("invalid snapshot length"))
    }
}

fn pad8(offset: usize) -> usize {
    (8 - offset % 8) % 8
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(remote = "Gap")]
struct DiskGap {
    path: String,
    reason: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(remote = "Meta")]
struct DiskMeta {
    snapshot_id: String,
    volume: String,
    #[serde(default)]
    volume_guid: String,
    backend: String,
    #[serde(skip)]
    stable_file_ids: bool,
    started_at: i64,
    finished_at: i64,
    nodes: u64,
    volume_size: u64,
    volume_free: u64,
    #[serde(default)]
    accounting: Option<Accounting>,
    #[serde(default)]
    usn: Option<UsnCheckpoint>,
    #[serde(default)]
    incremental: Option<IncrementalInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    incremental_fallback: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open_tracked: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_full_check_unmatched_bytes: Option<u64>,
    #[serde(with = "gap_vec")]
    gaps: Vec<Gap>,
}

mod gap_vec {
    use super::{DiskGap, Gap};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize)]
    struct Borrowed<'a>(#[serde(with = "DiskGap")] &'a Gap);
    #[derive(Deserialize)]
    struct Owned(#[serde(with = "DiskGap")] Gap);

    pub fn serialize<S: Serializer>(gaps: &[Gap], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(gaps.iter().map(Borrowed))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Gap>, D::Error> {
        Vec::<Owned>::deserialize(deserializer)
            .map(|gaps| gaps.into_iter().map(|gap| gap.0).collect())
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct MetaValue {
    #[serde(flatten, with = "DiskMeta")]
    meta: Meta,
    #[serde(default)]
    stable_file_ids: Option<bool>,
}

pub(crate) fn write(index: &MemoryIndex, path: &Path) -> io::Result<()> {
    if !cfg!(target_endian = "little") {
        return Err(invalid("snapshot format requires little-endian byte order"));
    }
    let meta = serde_json::to_vec(&MetaValue {
        meta: index.meta.clone(),
        stable_file_ids: Some(index.meta.stable_file_ids),
    })?;
    let header = Header {
        magic: MAGIC,
        version: VERSION,
        root: index.root,
        nodes: index.nodes.len() as u32,
        children: index.children.len() as u32,
        groups: index.groups.len() as u32,
        names: index.names.len() as u32,
        meta_len: meta.len() as u64,
    };
    write_sections(
        path,
        [
            bytemuck::bytes_of(&header),
            cast_slice(&index.nodes),
            cast_slice(&index.children),
            cast_slice(&index.groups),
            index.names.as_bytes(),
            &meta,
        ],
    )
}

pub(super) fn write_sections<'a>(
    path: &Path,
    sections: impl IntoIterator<Item = &'a [u8]>,
) -> io::Result<()> {
    let file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let mut writer = BufWriter::new(file);
    let mut hash = Xxh3::new();
    for bytes in sections {
        hash.update(bytes);
        writer.write_all(bytes)?;
    }
    writer.write_all(&hash.digest128().to_le_bytes())?;
    writer.flush()?;
    writer.get_ref().sync_all()
}

pub(super) fn open_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
    }
    options.open(path)
}

pub(crate) fn read_meta(path: &Path) -> io::Result<Meta> {
    let mut file = open_file(path)?;
    let mut header = Header::zeroed();
    file.read_exact(bytemuck::bytes_of_mut(&mut header))?;
    let layout = Layout::new(header, file.metadata()?.len())?;
    file.seek(SeekFrom::Start(layout.meta.start as u64))?;
    let mut metadata = Vec::new();
    file.take(layout.meta.len() as u64)
        .read_to_end(&mut metadata)?;
    decode_meta(&metadata, header.nodes)
}

pub(crate) fn has_embedded_raw(path: &Path) -> io::Result<bool> {
    let mut file = open_file(path)?;
    let mut header = Header::zeroed();
    file.read_exact(bytemuck::bytes_of_mut(&mut header))?;
    Ok(Layout::new(header, file.metadata()?.len())?.raw.is_some())
}

fn decode_meta(metadata: &[u8], nodes: u32) -> io::Result<Meta> {
    let MetaValue {
        mut meta,
        stable_file_ids,
    } = serde_json::from_slice(metadata)?;
    meta.stable_file_ids = stable_file_ids.unwrap_or_else(|| meta.backend == "mft");
    if meta.nodes != nodes as u64 {
        return Err(invalid("snapshot node count differs from metadata"));
    }
    Ok(meta)
}

#[cfg(test)]
#[test]
fn older_snapshot_metadata_has_no_accounting() {
    let data = br#"{"snapshot_id":"before-accounting","volume":"C:","volume_guid":"sample",
        "backend":"dir","started_at":1,"finished_at":2,"nodes":1,"volume_size":9,"volume_free":8,
        "gaps":[]}"#;
    let decoded = decode_meta(data, 1).unwrap();
    assert!(decoded.accounting.is_none());
    assert!(!decoded.stable_file_ids);
    let mut data: serde_json::Value = serde_json::from_slice(data).unwrap();
    data["backend"] = "mft".into();
    assert!(
        decode_meta(&serde_json::to_vec(&data).unwrap(), 1)
            .unwrap()
            .stable_file_ids
    );
    data["stable_file_ids"] = false.into();
    assert!(
        !decode_meta(&serde_json::to_vec(&data).unwrap(), 1)
            .unwrap()
            .stable_file_ids
    );
    data["backend"] = "dir".into();
    data["stable_file_ids"] = true.into();
    assert!(
        decode_meta(&serde_json::to_vec(&data).unwrap(), 1)
            .unwrap()
            .stable_file_ids
    );
}

pub(crate) struct Snapshot {
    data: Data,
    layout: Layout,
    meta: Meta,
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(crate) struct Verification {
    len: u64,
    volume_serial: u64,
    file_id: [u8; 16],
    last_write: i64,
    change_time: i64,
    header: u64,
    checksum: [u8; CHECKSUM_BYTES],
}

enum Data {
    #[cfg(windows)]
    Mapped {
        map: memmap2::Mmap,
        _file: File,
    },
    // u64 backing provides the alignment needed by both disk arrays.
    Read(Vec<u64>),
}

impl Data {
    fn bytes(&self) -> &[u8] {
        match self {
            #[cfg(windows)]
            Self::Mapped { map, .. } => map,
            Self::Read(words) => cast_slice(words),
        }
    }
}

impl Snapshot {
    pub(crate) fn embedded_raw(&self) -> io::Result<Option<raw::View<'_>>> {
        self.layout
            .raw
            .clone()
            .map(|span| raw::View::decode(&self.data.bytes()[span]))
            .transpose()
    }

    pub(crate) fn write_without_embedded_raw(&self, path: &Path) -> io::Result<()> {
        let bytes = self.data.bytes();
        let mut header: Header = bytemuck::pod_read_unaligned(&bytes[..size_of::<Header>()]);
        header.version = VERSION;
        write_sections(
            path,
            [
                bytemuck::bytes_of(&header),
                &bytes[size_of::<Header>()..self.layout.meta.end],
            ],
        )
    }

    pub(crate) fn open(path: &Path, mmap: bool) -> io::Result<Self> {
        Self::open_verified(path, mmap, None)
    }

    pub(crate) fn open_verified(
        path: &Path,
        mmap: bool,
        marker: Option<&Verification>,
    ) -> io::Result<Self> {
        Self::from_file(open_file(path)?, mmap, marker)
    }

    #[cfg(windows)]
    pub(crate) fn open_for_query(path: &Path, marker: Option<&Verification>) -> io::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

        // Delay retention deletion until the request releases its mapping.
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)?;
        Self::from_file(file, true, marker)
    }

    fn from_file(mut file: File, mmap: bool, marker: Option<&Verification>) -> io::Result<Self> {
        let len = file.metadata()?.len();
        let length = usize::try_from(len).map_err(|_| invalid("snapshot too large"))?;
        if length < size_of::<Header>() {
            return Err(invalid("truncated snapshot header"));
        }
        #[cfg(not(windows))]
        let mmap = false;
        let data = if mmap {
            #[cfg(windows)]
            {
                // Published files are immutable, and this handle denies concurrent writes.
                let map = unsafe { memmap2::Mmap::map(&file)? };
                Data::Mapped { map, _file: file }
            }
            #[cfg(not(windows))]
            unreachable!()
        } else {
            let mut words = vec![0; length.div_ceil(size_of::<u64>())];
            file.read_exact(&mut bytemuck::cast_slice_mut(&mut words)[..length])?;
            Data::Read(words)
        };
        let bytes = &data.bytes()[..length];
        let header = bytemuck::pod_read_unaligned(&bytes[..size_of::<Header>()]);
        let layout = Layout::new(header, len)?;
        let checksum = layout
            .checksum
            .as_ref()
            .ok_or_else(|| invalid("snapshot predates checksum and volume GUID"))?;
        let cached = marker.is_some_and(|marker| {
            Self::file_stamp(&data, bytes, checksum.clone()).is_ok_and(|stamp| stamp == *marker)
        });
        if !cached && xxh3_128(&bytes[..checksum.start]).to_le_bytes() != bytes[checksum.clone()] {
            return Err(invalid("snapshot checksum mismatch"));
        }
        let meta = decode_meta(&bytes[layout.meta.clone()], header.nodes)?;
        let snapshot = Self { data, layout, meta };
        snapshot.validate()?;
        Ok(snapshot)
    }

    #[cfg(windows)]
    pub(crate) fn verification(&self) -> io::Result<Verification> {
        let checksum = self
            .layout
            .checksum
            .clone()
            .ok_or_else(|| invalid("missing checksum"))?;
        Self::file_stamp(&self.data, self.data.bytes(), checksum)
    }

    #[cfg(windows)]
    fn file_stamp(data: &Data, bytes: &[u8], checksum: Range<usize>) -> io::Result<Verification> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FileBasicInfo, FileIdInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO, FILE_ID_INFO,
        };
        let Data::Mapped { _file: file, .. } = data else {
            return Err(invalid("snapshot verification requires an open mapping"));
        };
        let mut basic = FILE_BASIC_INFO::default();
        let mut id = FILE_ID_INFO::default();
        let handle = file.as_raw_handle();
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                (&mut basic as *mut FILE_BASIC_INFO).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            ) != 0
                && GetFileInformationByHandleEx(
                    handle,
                    FileIdInfo,
                    (&mut id as *mut FILE_ID_INFO).cast(),
                    size_of::<FILE_ID_INFO>() as u32,
                ) != 0
        };
        if !ok {
            return Err(io::Error::last_os_error());
        }
        Ok(Verification {
            len: bytes.len() as u64,
            volume_serial: id.VolumeSerialNumber,
            file_id: id.FileId.Identifier,
            last_write: basic.LastWriteTime,
            change_time: basic.ChangeTime,
            header: xxhash_rust::xxh3::xxh3_64(&bytes[..size_of::<Header>()]),
            checksum: bytes[checksum].try_into().unwrap(),
        })
    }

    #[cfg(not(windows))]
    fn file_stamp(
        _data: &Data,
        _bytes: &[u8],
        _checksum: Range<usize>,
    ) -> io::Result<Verification> {
        Err(invalid("snapshot verification markers require Windows"))
    }

    fn validate(&self) -> io::Result<()> {
        let nodes = try_cast_slice::<_, Node>(&self.data.bytes()[self.layout.nodes.clone()])
            .map_err(|_| invalid("misaligned snapshot nodes"))?;
        let root = nodes[self.root_id() as usize];
        if root.parent != NodeId::MAX
            || root.kind != 1
            || root.children().end > self.child_ids().len()
            || root.names().end > self.layout.names.len()
        {
            return Err(invalid("invalid snapshot root"));
        }
        Ok(())
    }
}

impl Arrays for Snapshot {
    fn meta_ref(&self) -> &Meta {
        &self.meta
    }
    fn root_id(&self) -> NodeId {
        self.layout.root
    }
    fn nodes(&self) -> &[Node] {
        cast_slice(&self.data.bytes()[self.layout.nodes.clone()])
    }
    fn names(&self) -> &[u8] {
        // Ranges and UTF-8 are checked when a query accesses each node.
        &self.data.bytes()[self.layout.names.clone()]
    }
    fn child_ids(&self) -> &[NodeId] {
        cast_slice(&self.data.bytes()[self.layout.children.clone()])
    }
    fn group_ids(&self) -> &[NodeId] {
        cast_slice(&self.data.bytes()[self.layout.groups.clone()])
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
pub(crate) fn overwrite_first_child_for_test(path: &Path) -> io::Result<()> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let mut header = Header::zeroed();
    file.read_exact(bytemuck::bytes_of_mut(&mut header))?;
    let layout = Layout::new(header, file.metadata()?.len())?;
    if layout.children.is_empty() {
        return Err(invalid("test snapshot has no children"));
    }
    file.seek(SeekFrom::Start(layout.children.start as u64))?;
    file.write_all(&NodeId::MAX.to_le_bytes())
}

#[cfg(test)]
pub(crate) fn write_legacy_for_test(
    current: &Path,
    path: &Path,
    raw: Option<&raw::Image>,
) -> io::Result<()> {
    let body = Snapshot::open(current, true)?;
    let bytes = body.data.bytes();
    let mut header: Header = bytemuck::pod_read_unaligned(&bytes[..size_of::<Header>()]);
    header.version = if raw.is_some() {
        EMBEDDED_RAW_VERSION
    } else {
        2
    };
    let rest = &bytes[size_of::<Header>()..body.layout.meta.end];
    let prefix = [bytemuck::bytes_of(&header), rest];
    if let Some(raw) = raw {
        let header = raw.header()?;
        let padding = [0u8; 8];
        write_sections(
            path,
            prefix
                .into_iter()
                .chain([&padding[..pad8(body.layout.meta.end)]])
                .chain(raw.sections(&header)),
        )
    } else {
        write_sections(path, prefix)
    }
}

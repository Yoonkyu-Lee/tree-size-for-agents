use super::memory::{Arrays, Node};
use super::{Gap, MemoryIndex, Meta, NodeId};
use bytemuck::{cast_slice, try_cast_slice, Pod, Zeroable};
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::mem::size_of;
use std::ops::Range;
use std::path::Path;

const MAGIC: [u8; 8] = *b"TSAINDEX";
const VERSION: u32 = 1;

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
}

impl Layout {
    fn new(header: Header, len: u64) -> io::Result<Self> {
        if !cfg!(target_endian = "little")
            || header.magic != MAGIC
            || header.version != VERSION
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
            Some(Self {
                root: header.root,
                nodes: section(u64::from(header.nodes) * size_of::<Node>() as u64)?,
                children: section(u64::from(header.children) * 4)?,
                groups: section(u64::from(header.groups) * 4)?,
                names: section(u64::from(header.names))?,
                meta: section(header.meta_len)?,
            })
        })()
        .filter(|layout| layout.meta.end as u64 == len);
        layout.ok_or_else(|| invalid("invalid snapshot length"))
    }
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
    backend: String,
    started_at: i64,
    finished_at: i64,
    nodes: u64,
    volume_size: u64,
    volume_free: u64,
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
struct MetaValue(#[serde(with = "DiskMeta")] Meta);

pub(crate) fn write(index: &MemoryIndex, path: &Path) -> io::Result<()> {
    if !cfg!(target_endian = "little") {
        return Err(invalid("snapshot format requires little-endian byte order"));
    }
    let meta = serde_json::to_vec(&MetaValue(index.meta.clone()))?;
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
    let file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let mut writer = BufWriter::new(file);
    writer.write_all(bytemuck::bytes_of(&header))?;
    writer.write_all(cast_slice(&index.nodes))?;
    writer.write_all(cast_slice(&index.children))?;
    writer.write_all(cast_slice(&index.groups))?;
    writer.write_all(index.names.as_bytes())?;
    writer.write_all(&meta)?;
    writer.flush()?;
    writer.get_ref().sync_all()
}

fn open_file(path: &Path) -> io::Result<File> {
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

fn decode_meta(metadata: &[u8], nodes: u32) -> io::Result<Meta> {
    let MetaValue(meta) = serde_json::from_slice(metadata)?;
    if meta.nodes != nodes as u64 {
        return Err(invalid("snapshot node count differs from metadata"));
    }
    Ok(meta)
}

pub(crate) struct Snapshot {
    data: Data,
    layout: Layout,
    meta: Meta,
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
    pub(crate) fn open(path: &Path, mmap: bool) -> io::Result<Self> {
        let mut file = open_file(path)?;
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
        let meta = decode_meta(&bytes[layout.meta.clone()], header.nodes)?;
        let snapshot = Self { data, layout, meta };
        snapshot.validate()?;
        Ok(snapshot)
    }

    fn validate(&self) -> io::Result<()> {
        let bytes = self.data.bytes();
        let nodes = try_cast_slice::<_, Node>(&bytes[self.layout.nodes.clone()])
            .map_err(|_| invalid("misaligned snapshot nodes"))?;
        let children = self.child_ids();
        let groups = self.group_ids();
        let names = std::str::from_utf8(&bytes[self.layout.names.clone()])
            .map_err(|_| invalid("invalid snapshot name encoding"))?;
        let mut seen = vec![false; nodes.len()];
        let mut pending = vec![self.root_id()];
        if nodes[self.root_id() as usize].parent != NodeId::MAX
            || nodes[self.root_id() as usize].kind != 1
        {
            return Err(invalid("invalid snapshot root"));
        }
        let mut count = 0;
        while let Some(id) = pending.pop() {
            if std::mem::replace(&mut seen[id as usize], true) {
                return Err(invalid("duplicate child or cycle"));
            }
            count += 1;
            let node = nodes[id as usize];
            if names.get(node.names()).is_none()
                || node.kind > 2
                || (node.kind != 1 && node.child_len != 0)
                || groups.get(node.group()).is_none()
            {
                return Err(invalid("invalid snapshot node"));
            }
            let ids = children
                .get(node.children())
                .ok_or_else(|| invalid("invalid child range"))?;
            for &child in ids.iter().rev() {
                if nodes.get(child as usize).map(|child| child.parent) != Some(id) {
                    return Err(invalid("invalid child ID"));
                }
                pending.push(child);
            }
        }
        if count != nodes.len() || groups.iter().any(|&id| id as usize >= nodes.len()) {
            return Err(invalid("invalid snapshot node references"));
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
    fn names(&self) -> &str {
        // The pool was validated on open and the mapping cannot be modified in place.
        unsafe { std::str::from_utf8_unchecked(&self.data.bytes()[self.layout.names.clone()]) }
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

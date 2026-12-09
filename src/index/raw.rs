use bytemuck::{bytes_of, cast_slice, pod_read_unaligned, try_cast_slice, Pod, Zeroable};
use std::io;
use std::mem::size_of;
#[cfg(windows)]
use std::path::Path;

#[cfg(windows)]
use super::{snapshot, Meta};

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct Record {
    pub reference: u64,
    pub logical: u64,
    pub allocated: u64,
    pub metadata_clusters: u64,
    pub created: i64,
    pub modified: i64,
    pub first_name: u32,
    pub names: u32,
    pub first_extension: u32,
    pub extensions: u32,
    pub flags: u32,
    pub links: u32,
    pub kind: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct Name {
    pub parent: u64,
    pub offset: u32,
    pub bytes: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct Header {
    full_started_at: i64,
    slots: u32,
    records: u32,
    names: u32,
    extensions: u32,
}

pub(crate) struct Image {
    pub full_started_at: i64,
    pub slots: u32,
    pub records: Vec<Record>,
    pub names: Vec<Name>,
    pub extensions: Vec<u64>,
    pub text: String,
    pub open_records: Option<Vec<u64>>,
}

#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Pod, Zeroable)]
struct Binding {
    magic: [u8; 8],
    snapshot_id: [u8; 32],
    volume: [u8; 16],
    journal_id: u64,
    next_usn: i64,
}

#[cfg(windows)]
impl Binding {
    fn new(meta: &Meta) -> io::Result<Self> {
        let checkpoint = meta
            .usn
            .as_ref()
            .ok_or_else(|| invalid("missing USN checkpoint"))?;
        Ok(Self {
            magic: *b"TSARAW02",
            snapshot_id: meta
                .snapshot_id
                .as_bytes()
                .try_into()
                .map_err(|_| invalid("invalid snapshot identity for raw MFT"))?,
            volume: xxhash_rust::xxh3::xxh3_128(meta.volume_guid.as_bytes()).to_le_bytes(),
            journal_id: checkpoint.journal_id,
            next_usn: checkpoint.next_usn,
        })
    }
}

#[cfg(windows)]
pub(crate) fn write(image: &Image, meta: &Meta, path: &Path) -> io::Result<()> {
    let header = image.header()?;
    let binding = Binding::new(meta)?;
    let open = image.open_records.as_deref();
    let open_count = open
        .map_or(u64::MAX, |refs| refs.len() as u64)
        .to_le_bytes();
    snapshot::write_sections(
        path,
        [
            bytes_of(&binding),
            &open_count[..],
            cast_slice(open.unwrap_or_default()),
        ]
        .into_iter()
        .chain(image.sections(&header)),
    )
}

#[cfg(windows)]
pub(crate) struct ImageFile {
    map: memmap2::Mmap,
    _file: std::fs::File,
}

#[cfg(windows)]
impl ImageFile {
    pub fn open(path: &Path, meta: &Meta) -> io::Result<Self> {
        let file = snapshot::open_file(path)?;
        // Deny concurrent writes for the lifetime of the mapping.
        let map = unsafe { memmap2::Mmap::map(&file)? };
        let (payload, checksum) = map
            .split_at_checked(map.len().saturating_sub(snapshot::CHECKSUM_BYTES))
            .ok_or_else(|| invalid("truncated raw MFT file"))?;
        let (binding, _) = payload
            .split_first_chunk::<{ size_of::<Binding>() }>()
            .ok_or_else(|| invalid("truncated raw MFT binding"))?;
        let actual = pod_read_unaligned::<Binding>(binding);
        let mut expected = Binding::new(meta)?;
        if actual.magic == *b"TSARAW01" {
            expected.magic = actual.magic;
        }
        if actual != expected {
            return Err(invalid("raw MFT file belongs to another snapshot"));
        }
        if xxhash_rust::xxh3::xxh3_128(payload).to_le_bytes() != checksum {
            return Err(invalid("raw MFT checksum mismatch"));
        }
        let image = Self { map, _file: file };
        image.view()?;
        Ok(image)
    }

    pub fn view(&self) -> io::Result<View<'_>> {
        let mut payload =
            &self.map[size_of::<Binding>()..self.map.len() - snapshot::CHECKSUM_BYTES];
        let mut open_records = None;
        if self.map.get(..8) == Some(b"TSARAW02") {
            let (count, rest) = payload
                .split_first_chunk::<8>()
                .ok_or_else(|| invalid("missing open record count"))?;
            payload = rest;
            let count = u64::from_le_bytes(*count);
            if count != u64::MAX {
                let count =
                    u32::try_from(count).map_err(|_| invalid("invalid open record count"))?;
                let (records, rest) = array(payload, count)?;
                open_records = Some(records);
                payload = rest;
            }
        }
        let mut view = View::decode(payload)?;
        view.open_records = open_records;
        Ok(view)
    }
}

impl Image {
    pub fn header(&self) -> io::Result<Header> {
        Ok(Header {
            full_started_at: self.full_started_at,
            slots: self.slots,
            records: count(self.records.len())?,
            names: count(self.names.len())?,
            extensions: count(self.extensions.len())?,
        })
    }

    pub fn sections<'a>(&'a self, header: &'a Header) -> [&'a [u8]; 5] {
        [
            bytes_of(header),
            cast_slice(&self.records),
            cast_slice(&self.names),
            cast_slice(&self.extensions),
            self.text.as_bytes(),
        ]
    }

    pub fn view(&self) -> View<'_> {
        View {
            full_started_at: self.full_started_at,
            slots: self.slots,
            records: &self.records,
            names: &self.names,
            extensions: &self.extensions,
            text: self.text.as_bytes(),
            open_records: self.open_records.as_deref(),
        }
    }
}

pub(crate) struct View<'a> {
    pub full_started_at: i64,
    pub slots: u32,
    pub records: &'a [Record],
    pub open_records: Option<&'a [u64]>,
    names: &'a [Name],
    extensions: &'a [u64],
    text: &'a [u8],
}

impl<'a> View<'a> {
    pub fn decode(bytes: &'a [u8]) -> io::Result<Self> {
        let (header, bytes) = bytes
            .split_at_checked(size_of::<Header>())
            .ok_or_else(|| invalid("truncated raw MFT header"))?;
        let header: Header = pod_read_unaligned(header);
        if header.slots < 6 || header.records > header.slots {
            return Err(invalid("invalid raw MFT record counts"));
        }
        let (records, bytes) = array(bytes, header.records)?;
        let (names, bytes) = array(bytes, header.names)?;
        let (extensions, text) = array(bytes, header.extensions)?;
        Ok(Self {
            full_started_at: header.full_started_at,
            slots: header.slots,
            records,
            names,
            extensions,
            text,
            open_records: None,
        })
    }

    pub fn names(&self, record: &Record) -> io::Result<&'a [Name]> {
        range(self.names, record.first_name, record.names)
    }

    pub fn name(&self, index: u32) -> io::Result<&'a Name> {
        self.names
            .get(index as usize)
            .ok_or_else(|| invalid("invalid raw MFT name index"))
    }

    pub fn text(&self, name: &Name) -> io::Result<&'a str> {
        std::str::from_utf8(range(self.text, name.offset, name.bytes)?)
            .map_err(|_| invalid("invalid raw MFT name"))
    }

    pub fn extensions(&self, record: &Record) -> io::Result<&'a [u64]> {
        range(self.extensions, record.first_extension, record.extensions)
    }

    pub fn copy_arenas(&self, slots: u32, updates: usize) -> io::Result<Image> {
        let mut names = Vec::with_capacity(self.names.len().saturating_add(updates));
        names.extend_from_slice(self.names);
        let mut text = String::with_capacity(self.text.len().saturating_add(updates * 32));
        text.push_str(std::str::from_utf8(self.text).map_err(|_| invalid("invalid raw MFT text"))?);
        let mut extensions = Vec::with_capacity(self.extensions.len());
        extensions.extend_from_slice(self.extensions);
        Ok(Image {
            full_started_at: self.full_started_at,
            slots,
            records: Vec::with_capacity(self.records.len().saturating_add(updates)),
            names,
            extensions,
            text,
            open_records: None,
        })
    }
}

pub(crate) fn count(value: usize) -> io::Result<u32> {
    u32::try_from(value).map_err(|_| invalid("raw MFT section is too large"))
}

fn range<T>(slice: &[T], start: u32, count: u32) -> io::Result<&[T]> {
    let end = start
        .checked_add(count)
        .ok_or_else(|| invalid("raw MFT range overflow"))?;
    slice
        .get(start as usize..end as usize)
        .ok_or_else(|| invalid("invalid raw MFT range"))
}

fn array<T: Pod>(bytes: &[u8], count: u32) -> io::Result<(&[T], &[u8])> {
    let size = (count as usize)
        .checked_mul(size_of::<T>())
        .ok_or_else(|| invalid("raw MFT array overflow"))?;
    let (section, tail) = bytes
        .split_at_checked(size)
        .ok_or_else(|| invalid("truncated raw MFT array"))?;
    Ok((
        try_cast_slice(section).map_err(|_| invalid("misaligned raw MFT array"))?,
        tail,
    ))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

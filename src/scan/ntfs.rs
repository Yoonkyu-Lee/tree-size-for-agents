use std::io;

pub(super) const LIST: u32 = 0x20;
pub(super) const DATA: u32 = 0x80;
const STANDARD: u32 = 0x10;
const NAME: u32 = 0x30;
pub(super) const REPARSE: u32 = 0xc0;
const END: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Reference(pub u64);

impl Reference {
    pub fn index(self) -> u64 {
        self.0 & 0x0000_ffff_ffff_ffff
    }
    pub fn of(index: u64, sequence: u16) -> Self {
        Self(index | (u64::from(sequence) << 48))
    }
}

#[derive(Debug)]
pub(super) struct Name {
    pub parent: Reference,
    pub text: String,
    pub namespace: u8,
    pub reparse_tag: Option<u32>,
}

impl Name {
    fn read(attr: &Attribute<'_>) -> io::Result<Option<Self>> {
        if attr.kind != NAME {
            return Ok(None);
        }
        let value = attr.resident()?;
        let size = value
            .get(64)
            .copied()
            .ok_or_else(|| invalid("short file name"))?;
        let name = field(value, 66, usize::from(size) * 2)?;
        let text = char::decode_utf16(
            name.chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]])),
        )
        .map(|value| value.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect();
        let attributes = u32_at(value, 56)?;
        let tag = u32_at(value, 60)?;
        Ok(Some(Self {
            parent: Reference(u64_at(value, 0)?),
            text,
            namespace: value[65],
            reparse_tag: (attributes & 0x400 != 0 && tag != 0).then_some(tag),
        }))
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Run {
    pub vcn: u64,
    pub lcn: Option<u64>,
    pub clusters: u64,
}

pub(super) struct Segment<'a> {
    sequence: u16,
    pub links: u16,
    pub directory: bool,
    pub base: Reference,
    attributes: &'a [u8],
}

impl<'a> Segment<'a> {
    pub fn open(bytes: &'a mut [u8]) -> io::Result<Option<Self>> {
        if bytes.iter().take(4).all(|&byte| byte == 0) {
            return Ok(None);
        }
        if bytes.get(..4) != Some(b"FILE") {
            return Err(invalid("invalid FILE signature"));
        }
        fixup(bytes)?;
        let flags = u16_at(bytes, 22)?;
        if flags & 1 == 0 {
            return Ok(None);
        }
        let start = u16_at(bytes, 20)? as usize;
        let end = u32_at(bytes, 24)? as usize;
        if start < 42 || start >= end {
            return Err(invalid("invalid attribute bounds"));
        }
        Ok(Some(Self {
            sequence: u16_at(bytes, 16)?,
            links: u16_at(bytes, 18)?,
            directory: flags & 2 != 0,
            base: Reference(u64_at(bytes, 32)?),
            attributes: bytes
                .get(start..end)
                .ok_or_else(|| invalid("invalid used size"))?,
        }))
    }

    pub fn reference(&self, index: u64) -> Reference {
        Reference::of(index, self.sequence)
    }

    pub fn attributes(&self) -> Attributes<'a> {
        Attributes(self.attributes)
    }

    pub fn recover_names(&self) -> Vec<Name> {
        self.attributes()
            .filter_map(|attr| Name::read(&attr.ok()?).ok().flatten())
            .filter(|name| name.namespace != 2)
            .collect()
    }
}

fn fixup(bytes: &mut [u8]) -> io::Result<()> {
    const STRIDE: usize = 512;
    let (offset, count, marker) = update_sequence(bytes)?;
    for index in 1..count {
        let tail = index * STRIDE - 2;
        if u16_at(bytes, tail)? != marker {
            return Err(invalid("update sequence mismatch"));
        }
    }
    for index in 1..count {
        let tail = index * STRIDE - 2;
        let replacement = u16_at(bytes, offset + index * 2)?;
        bytes[tail..tail + 2].copy_from_slice(&replacement.to_le_bytes());
    }
    Ok(())
}

fn update_sequence(bytes: &[u8]) -> io::Result<(usize, usize, u16)> {
    const STRIDE: usize = 512;
    let offset = u16_at(bytes, 4)? as usize;
    let count = u16_at(bytes, 6)? as usize;
    if bytes.len() % STRIDE != 0
        || offset < 8
        || count != bytes.len() / STRIDE + 1
        || offset + count * 2 > STRIDE - 2
    {
        return Err(invalid("invalid update sequence array"));
    }
    Ok((offset, count, u16_at(bytes, offset)?))
}

pub(super) fn prepare_kernel_record(bytes: &mut [u8]) -> io::Result<()> {
    let (offset, count, marker) = update_sequence(bytes)?;
    let mut marked = true;
    let mut restored = true;
    for index in 1..count {
        let tail = u16_at(bytes, index * 512 - 2)?;
        marked &= tail == marker;
        restored &= tail == u16_at(bytes, offset + index * 2)?;
    }
    if marked {
        return Ok(());
    }
    if !restored {
        return Err(invalid("unrecognized kernel update sequence"));
    }
    // Restore the markers for the shared parser if the kernel supplied the
    // sector tails after applying the fixups.
    for index in 1..count {
        let tail = index * 512 - 2;
        bytes[tail..tail + 2].copy_from_slice(&marker.to_le_bytes());
    }
    Ok(())
}

pub(super) fn verify_restored_kernel_record(kernel: &mut [u8], raw: &mut [u8]) -> io::Result<()> {
    let (offset, count, marker) = update_sequence(kernel)?;
    let start = usize::from(u16_at(kernel, 20)?);
    let end = u32_at(kernel, 24)? as usize;
    // A cache record can have intact attributes and stale USA entries. Use
    // the disk record only to confirm the kernel already restored the tails.
    // The identity, LSN and all attribute bytes must agree before doing so.
    if offset < 42
        || offset + count * 2 > start
        || Segment::open(raw)?.is_none()
        || kernel.get(8..40) != raw.get(8..40)
        || kernel.get(start..end).is_none()
        || kernel.get(start..end) != raw.get(start..end)
    {
        return Err(invalid("unverified restored kernel record"));
    }
    for index in 1..count {
        let tail = index * 512 - 2;
        let current = u16_at(kernel, tail)?.to_le_bytes();
        let backup = offset + index * 2;
        kernel[backup..backup + 2].copy_from_slice(&current);
        kernel[tail..tail + 2].copy_from_slice(&marker.to_le_bytes());
    }
    Ok(())
}

pub(super) struct Attributes<'a>(&'a [u8]);

impl<'a> Iterator for Attributes<'a> {
    type Item = io::Result<Attribute<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.0.is_empty() {
            return None;
        }
        let bytes = std::mem::take(&mut self.0);
        let result = (|| {
            let kind = u32_at(bytes, 0)?;
            if kind == END {
                return Ok(None);
            }
            let length = u32_at(bytes, 4)? as usize;
            let nonresident = match bytes.get(8) {
                Some(0) => false,
                Some(1) => true,
                _ => return Err(invalid("invalid attribute residency")),
            };
            let minimum = if nonresident { 64 } else { 24 };
            if length < minimum || length > bytes.len() || length % 8 != 0 {
                return Err(invalid("invalid attribute length"));
            }
            let attribute = &bytes[..length];
            let name_len = attribute[9] as usize * 2;
            let name_offset = u16_at(attribute, 10)? as usize;
            let name = field(attribute, name_offset, name_len)?;
            self.0 = &bytes[length..];
            Ok(Some(Attribute {
                kind,
                id: u16_at(attribute, 14)?,
                name,
                nonresident,
                bytes: attribute,
            }))
        })();
        result.transpose()
    }
}

pub(super) struct Attribute<'a> {
    pub kind: u32,
    id: u16,
    pub name: &'a [u8],
    pub nonresident: bool,
    bytes: &'a [u8],
}

impl<'a> Attribute<'a> {
    pub fn resident(&self) -> io::Result<&'a [u8]> {
        if self.nonresident {
            return Err(invalid("unexpected nonresident attribute"));
        }
        field(
            self.bytes,
            u16_at(self.bytes, 20)? as usize,
            u32_at(self.bytes, 16)? as usize,
        )
    }

    pub fn start(&self) -> io::Result<u64> {
        if self.nonresident {
            u64_at(self.bytes, 16)
        } else {
            Ok(0)
        }
    }

    pub fn logical(&self) -> io::Result<u64> {
        if self.nonresident {
            u64_at(self.bytes, 48)
        } else {
            Ok(self.resident()?.len() as u64)
        }
    }

    pub fn runs(&self) -> io::Result<Runs<'a>> {
        if !self.nonresident {
            return Err(invalid("expected nonresident attribute"));
        }
        let offset = u16_at(self.bytes, 32)? as usize;
        let bytes = self
            .bytes
            .get(offset..)
            .filter(|bytes| offset >= 64 && !bytes.is_empty())
            .ok_or_else(|| invalid("invalid mapping pairs offset"))?;
        let start = self.start()?;
        let last = u64_at(self.bytes, 24)?;
        let end = if last == u64::MAX && start == 0 && self.logical()? == 0 {
            0
        } else {
            last.checked_add(1).ok_or_else(|| invalid("invalid VCN"))?
        };
        Ok(Runs {
            bytes,
            vcn: start,
            end,
            lcn: 0,
        })
    }

    fn header_allocation(&self) -> io::Result<u64> {
        let flags = u16_at(self.bytes, 12)?;
        let pairs = u16_at(self.bytes, 32)?;
        if flags & 0x8001 != 0 && pairs >= 72 {
            // Sparse and compressed streams store physical allocation separately.
            u64_at(self.bytes, 64)
        } else {
            u64_at(self.bytes, 40)
        }
    }

    pub fn matches(&self, reference: &ListEntry) -> io::Result<bool> {
        Ok(self.kind == reference.kind
            && self.id == reference.id
            && self.start()? == reference.start
            && self.name == reference.name)
    }

    pub fn save(&self, reference: Reference) -> io::Result<SavedAttribute> {
        Ok(SavedAttribute {
            key: ListEntry {
                kind: self.kind,
                reference,
                start: self.start()?,
                name: self.name.to_vec(),
                id: self.id,
            },
            bytes: (self.nonresident || matches!(self.kind, STANDARD | NAME | DATA | REPARSE))
                .then(|| self.bytes.into()),
        })
    }
}

pub(super) struct SavedAttribute {
    pub key: ListEntry,
    bytes: Option<Box<[u8]>>,
}

impl SavedAttribute {
    pub fn attribute(&self) -> Option<Attribute<'_>> {
        let bytes = self.bytes.as_deref()?;
        Some(Attribute {
            kind: self.key.kind,
            id: self.key.id,
            name: &self.key.name,
            nonresident: bytes[8] != 0,
            bytes,
        })
    }
}

pub(super) struct Runs<'a> {
    bytes: &'a [u8],
    vcn: u64,
    end: u64,
    lcn: i64,
}

impl Iterator for Runs<'_> {
    type Item = io::Result<Run>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.bytes.is_empty() {
            return None;
        }
        let bytes = std::mem::take(&mut self.bytes);
        let result = (|| {
            let code = bytes[0];
            if code == 0 {
                if self.vcn != self.end && !(self.vcn == 0 && self.end == 0) {
                    return Err(invalid("mapping pairs end before last VCN"));
                }
                return Ok(None);
            }
            let len_size = (code & 15) as usize;
            let off_size = (code >> 4) as usize;
            let clusters = variable_integer(field(bytes, 1, len_size)?, false)? as u64;
            let lcn = if off_size == 0 {
                None
            } else {
                let delta = variable_integer(field(bytes, 1 + len_size, off_size)?, true)?;
                self.lcn = self
                    .lcn
                    .checked_add(delta)
                    .filter(|&lcn| lcn >= 0)
                    .ok_or_else(|| invalid("invalid LCN delta"))?;
                Some(self.lcn as u64)
            };
            let vcn = self.vcn;
            self.vcn = vcn
                .checked_add(clusters)
                .filter(|&vcn| clusters != 0 && vcn <= self.end)
                .ok_or_else(|| invalid("invalid mapping pair length"))?;
            self.bytes = bytes
                .get(1 + len_size + off_size..)
                .filter(|bytes| !bytes.is_empty())
                .ok_or_else(|| invalid("mapping pairs have no terminator"))?;
            Ok(Some(Run { vcn, lcn, clusters }))
        })();
        result.transpose()
    }
}

fn variable_integer(bytes: &[u8], signed: bool) -> io::Result<i64> {
    let last = *bytes
        .last()
        .filter(|_| bytes.len() <= 8)
        .ok_or_else(|| invalid("invalid mapping pair"))?;
    let mut fixed = [if signed && last & 0x80 != 0 { 0xff } else { 0 }; 8];
    fixed[..bytes.len()].copy_from_slice(bytes);
    Ok(i64::from_le_bytes(fixed))
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ListEntry {
    pub kind: u32,
    pub reference: Reference,
    pub start: u64,
    pub name: Vec<u8>,
    id: u16,
}

pub(super) fn attribute_list(mut bytes: &[u8]) -> io::Result<Vec<ListEntry>> {
    let mut entries = Vec::new();
    while !bytes.is_empty() {
        let kind = u32_at(bytes, 0)?;
        if kind == END || kind == 0 && bytes.iter().all(|&byte| byte == 0) {
            break;
        }
        let length = u16_at(bytes, 4)? as usize;
        if length < 26 || length > bytes.len() {
            return Err(invalid("invalid attribute list entry"));
        }
        let entry = &bytes[..length];
        let name = field(entry, entry[7] as usize, entry[6] as usize * 2)?;
        entries.push(ListEntry {
            kind,
            start: u64_at(entry, 8)?,
            reference: Reference(u64_at(entry, 16)?),
            id: u16_at(entry, 24)?,
            name: name.to_vec(),
        });
        bytes = &bytes[length..];
    }
    Ok(entries)
}

#[derive(Default)]
pub(super) struct Details {
    pub created: i64,
    pub modified: i64,
    pub flags: u32,
    pub tag: u32,
    pub names: Vec<Name>,
    pub logical: u64,
    pub allocated: u64,
    pub metadata_clusters: u64,
    pub corrupt_allocation: bool,
    pub nonresident_reparse: bool,
}

impl Details {
    pub fn filename_reparse_tag(&self) -> Option<u32> {
        let tag = self.names.first()?.reparse_tag?;
        self.names
            .iter()
            .all(|name| name.reparse_tag == Some(tag))
            .then_some(tag)
    }

    pub fn read(&mut self, attr: &Attribute<'_>) -> io::Result<()> {
        match attr.kind {
            STANDARD => {
                let value = attr.resident()?;
                self.created = u64_at(value, 0)? as i64;
                self.modified = u64_at(value, 8)? as i64;
                self.flags = u32_at(value, 32)?;
            }
            NAME => {
                if let Some(name) = Name::read(attr)? {
                    self.names.push(name);
                }
            }
            REPARSE => {
                if attr.nonresident {
                    return Err(invalid("nonresident reparse point"));
                }
                self.tag = u32_at(attr.resident()?, 0)?;
            }
            _ => (),
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Streams {
    unnamed: Stream,
    named: Vec<(Vec<u8>, Stream)>,
}

#[derive(Default)]
struct Stream {
    clusters: u64,
    header: Option<u64>,
    corrupt: bool,
}

impl Streams {
    pub fn read(&mut self, details: &mut Details, attr: &Attribute<'_>) -> io::Result<()> {
        let first = attr.start()? == 0;
        if first && attr.name.is_empty() {
            details.logical = attr.logical()?;
        }
        if !attr.nonresident {
            return Ok(());
        }
        let stream = if attr.name.is_empty() {
            &mut self.unnamed
        } else {
            let index = self
                .named
                .iter()
                .position(|(name, _)| name == attr.name)
                .unwrap_or_else(|| {
                    self.named.push((attr.name.to_vec(), Stream::default()));
                    self.named.len() - 1
                });
            &mut self.named[index].1
        };
        if first {
            stream.header = attr.header_allocation().ok();
        }
        let physical = attr.runs().and_then(|mut runs| {
            runs.try_fold(0u64, |total, run| {
                let run = run?;
                total
                    .checked_add(if run.lcn.is_some() { run.clusters } else { 0 })
                    .ok_or_else(|| invalid("allocation overflows"))
            })
        });
        match physical {
            Ok(clusters) => {
                stream.clusters = stream
                    .clusters
                    .checked_add(clusters)
                    .ok_or_else(|| invalid("allocation overflows"))?
            }
            Err(_) => stream.corrupt = true,
        }
        Ok(())
    }

    pub fn finish(self, details: &mut Details, cluster: u64) -> io::Result<()> {
        for stream in
            std::iter::once(self.unnamed).chain(self.named.into_iter().map(|(_, stream)| stream))
        {
            details.corrupt_allocation |= stream.corrupt;
            let bytes = if let (true, Some(bytes)) = (stream.corrupt, stream.header) {
                bytes
            } else {
                stream
                    .clusters
                    .checked_mul(cluster)
                    .ok_or_else(|| invalid("allocation overflows"))?
            };
            details.allocated = details
                .allocated
                .checked_add(bytes)
                .ok_or_else(|| invalid("allocation overflows"))?;
        }
        Ok(())
    }
}

pub(super) fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn field(bytes: &[u8], start: usize, len: usize) -> io::Result<&[u8]> {
    let end = start
        .checked_add(len)
        .ok_or_else(|| invalid("record field overflows"))?;
    bytes
        .get(start..end)
        .ok_or_else(|| invalid("record field is out of bounds"))
}

fn u16_at(bytes: &[u8], offset: usize) -> io::Result<u16> {
    Ok(u16::from_le_bytes(
        field(bytes, offset, 2)?.try_into().unwrap(),
    ))
}

fn u32_at(bytes: &[u8], offset: usize) -> io::Result<u32> {
    Ok(u32::from_le_bytes(
        field(bytes, offset, 4)?.try_into().unwrap(),
    ))
}

fn u64_at(bytes: &[u8], offset: usize) -> io::Result<u64> {
    Ok(u64::from_le_bytes(
        field(bytes, offset, 8)?.try_into().unwrap(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream_header(offset: u16, first: u64, last: u64, allocated: u64) -> [u8; 80] {
        let mut bytes = [0; 80];
        bytes[16..24].copy_from_slice(&first.to_le_bytes());
        bytes[24..32].copy_from_slice(&last.to_le_bytes());
        bytes[32..34].copy_from_slice(&offset.to_le_bytes());
        bytes[40..48].copy_from_slice(&allocated.to_le_bytes());
        bytes[48..56].copy_from_slice(&allocated.to_le_bytes());
        bytes
    }

    fn data(bytes: &[u8]) -> Attribute<'_> {
        Attribute {
            kind: DATA,
            id: 0,
            name: b"",
            nonresident: true,
            bytes,
        }
    }

    #[test]
    fn malformed_mapping_pairs_keep_the_streams_header_allocation() {
        let empty = stream_header(80, 0, 1, 8192);
        let premature_end = stream_header(64, 0, 1, 8192);
        let mut missing_end = stream_header(77, 0, 1, 8192);
        missing_end[77..].copy_from_slice(&[0x11, 2, 32]);
        for bytes in [&empty, &premature_end, &missing_end] {
            assert!(data(bytes)
                .runs()
                .and_then(|runs| runs.collect::<io::Result<Vec<_>>>())
                .is_err());
            let mut details = Details::default();
            let mut streams = Streams::default();
            streams.read(&mut details, &data(bytes)).unwrap();
            streams.finish(&mut details, 4096).unwrap();
            assert_eq!(details.allocated, 8192);
            assert!(details.corrupt_allocation);
        }
    }

    #[test]
    fn corrupt_extension_uses_the_base_stream_allocation_only_once() {
        let mut base = stream_header(64, 0, 0, 16384);
        base[64..68].copy_from_slice(&[0x11, 1, 32, 0]);
        let extending = stream_header(80, 1, 3, 0);
        let mut details = Details::default();
        let mut streams = Streams::default();
        streams.read(&mut details, &data(&base)).unwrap();
        streams.read(&mut details, &data(&extending)).unwrap();
        streams.finish(&mut details, 4096).unwrap();
        assert_eq!(details.allocated, 16384);
        assert!(details.corrupt_allocation);
    }
}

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
}

fn fixup(bytes: &mut [u8]) -> io::Result<()> {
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
    let marker = u16_at(bytes, offset)?;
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

    pub fn matches(&self, reference: &ListEntry) -> io::Result<bool> {
        Ok(self.kind == reference.kind
            && self.id == reference.id
            && self.start()? == reference.start
            && self.name == reference.name)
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

#[derive(Debug)]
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
    pub clusters: u64,
}

impl Details {
    pub fn read(&mut self, attr: &Attribute<'_>) -> io::Result<()> {
        match attr.kind {
            STANDARD => {
                let value = attr.resident()?;
                self.created = u64_at(value, 0)? as i64;
                self.modified = u64_at(value, 8)? as i64;
                self.flags = u32_at(value, 32)?;
            }
            NAME => {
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
                self.names.push(Name {
                    parent: Reference(u64_at(value, 0)?),
                    text,
                    namespace: value[65],
                });
            }
            DATA => {
                if attr.start()? == 0 && attr.name.is_empty() {
                    self.logical = attr.logical()?;
                }
                if attr.nonresident {
                    for run in attr.runs()? {
                        let run = run?;
                        if run.lcn.is_some() {
                            self.clusters = self
                                .clusters
                                .checked_add(run.clusters)
                                .ok_or_else(|| invalid("allocation overflows"))?;
                        }
                    }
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

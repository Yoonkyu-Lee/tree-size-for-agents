use super::{windows as win, Observations};
use crate::index::{flags, Entry, Gap, Kind, NodeId};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::io::AsRawHandle;
use std::sync::{mpsc, Condvar, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    ERROR_HANDLE_EOF, ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA, ERROR_NO_MORE_FILES,
};
use windows_sys::Win32::Storage::FileSystem::*;

struct Directory {
    node: NodeId,
    id: Option<[u8; 16]>,
    path: String,
}

struct Child {
    id: [u8; 16],
    entry: Entry,
    issue: Option<&'static str>,
}

struct Listing {
    directory: Directory,
    children: Vec<Child>,
    issue: Option<&'static str>,
}

#[derive(Default, Debug)]
pub(crate) struct Cost {
    pub inspected: u64,
    pub open: Duration,
    pub links: Duration,
    pub streams: Duration,
}

pub(crate) fn scan(
    volume: &str,
    mut progress: impl FnMut(u64, Option<f32>),
) -> io::Result<(Observations, Cost)> {
    win::enable_backup_privilege()?;
    let root = win::root_handle(volume)?;
    let allocation_unit = win::allocation_unit(volume)?;
    let root_info = win::info::<FILE_BASIC_INFO>(&root, FileBasicInfo)?;
    let mut native_ids = win::info::<FILE_ID_INFO>(&root, FileIdInfo)
        .ok()
        .and_then(|info| native_file_id(info.FileId.Identifier))
        .map(|id| vec![id]);
    let mut entries = vec![Entry {
        parent: None,
        name: volume.into(),
        kind: Kind::Dir,
        flags: win::stat_flags(root_info.FileAttributes),
        logical: 0,
        allocated: 0,
        created: win::unix_seconds(root_info.CreationTime),
        modified: win::unix_seconds(root_info.LastWriteTime),
        file_id: 0,
        links: 1,
    }];
    let mut gaps = Vec::new();
    let mut ids = HashMap::new();
    let first = Directory {
        node: 0,
        id: None,
        path: format!("{volume}\\"),
    };
    let worker_count = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(2, 12));
    let queue = (
        Mutex::new(VecDeque::<Option<Directory>>::new()),
        Condvar::new(),
    );
    let (send, receive) = mpsc::channel::<Listing>();
    let cost = std::thread::scope(|scope| {
        let handles = (0..worker_count)
            .map(|_| {
                let send = send.clone();
                let queue = &queue;
                let root = &root;
                scope.spawn(move || {
                    let mut worker = Enumerator::new(root, allocation_unit);
                    loop {
                        let directory = {
                            let (list, ready) = queue;
                            let mut list = ready
                                .wait_while(list.lock().unwrap(), |list| list.is_empty())
                                .unwrap();
                            list.pop_front().unwrap()
                        };
                        let Some(directory) = directory else {
                            break;
                        };
                        if send.send(worker.list(directory)).is_err() {
                            break;
                        }
                    }
                    worker.cost
                })
            })
            .collect::<Vec<_>>();
        drop(send);
        let mut backlog = VecDeque::from([first]);
        let mut dispatched = 0;
        let mut result = Ok(());
        while !backlog.is_empty() || dispatched > 0 {
            let mut tasks = queue.0.lock().unwrap();
            while dispatched < worker_count * 2 {
                let Some(directory) = backlog.pop_front() else {
                    break;
                };
                tasks.push_back(Some(directory));
                dispatched += 1;
            }
            drop(tasks);
            queue.1.notify_all();
            let Ok(mut listing) = receive.recv() else {
                result = Err(io::Error::other("directory workers stopped"));
                break;
            };
            dispatched -= 1;
            if let Some(issue) = listing.issue {
                entries[listing.directory.node as usize].flags |= flags::INCOMPLETE;
                gaps.push(Gap {
                    path: listing.directory.path.clone(),
                    reason: issue.into(),
                });
            }
            for mut child in listing.children.drain(..) {
                let id = entries.len();
                let mut issue = child.issue;
                if let Some(observed) = native_ids.as_mut() {
                    if let Some(file_id) = native_file_id(child.id) {
                        observed.push(file_id);
                    } else {
                        // An unrepresentable identifier switches the whole
                        // snapshot to scan-local IDs so the two spaces cannot collide.
                        native_ids = None;
                    }
                }
                if child.entry.kind == Kind::File {
                    let existing = if child.id == [0; 16] {
                        id
                    } else {
                        *ids.entry(child.id).or_insert(id)
                    };
                    child.entry.file_id = existing as u64;
                    if existing != id {
                        let original: &mut Entry = &mut entries[existing];
                        if (original.logical, original.allocated, original.links)
                            != (
                                child.entry.logical,
                                child.entry.allocated,
                                child.entry.links,
                            )
                        {
                            issue.get_or_insert("changed_during_scan");
                            original.logical = original.logical.min(child.entry.logical);
                            original.allocated = original.allocated.min(child.entry.allocated);
                            original.links = 0;
                            original.flags |= flags::INCOMPLETE;
                        }
                    }
                } else {
                    child.entry.file_id = id as u64;
                }
                if let Some(issue) = issue {
                    child.entry.flags |= flags::INCOMPLETE;
                    gaps.push(Gap {
                        path: append(&listing.directory.path, &child.entry.name),
                        reason: issue.into(),
                    });
                }
                if child.entry.kind == Kind::Dir && issue.is_none() {
                    backlog.push_back(Directory {
                        node: id as NodeId,
                        id: Some(child.id),
                        path: append(&listing.directory.path, &child.entry.name),
                    });
                }
                entries.push(child.entry);
            }
            progress(entries.len() as u64, None);
        }
        queue
            .0
            .lock()
            .unwrap()
            .extend((0..worker_count).map(|_| None));
        queue.1.notify_all();
        let mut cost = Cost::default();
        for worker in handles {
            let worker = worker
                .join()
                .map_err(|_| io::Error::other("directory worker panicked"))?;
            cost.inspected += worker.inspected;
            cost.open += worker.open;
            cost.links += worker.links;
            cost.streams += worker.streams;
        }
        result.map(|()| cost)
    })?;
    for index in 0..entries.len() {
        let entry = &entries[index];
        if entry.kind == Kind::File && entry.file_id != index as u64 {
            let canonical = &entries[entry.file_id as usize];
            let (logical, allocated, links, flags) = (
                canonical.logical,
                canonical.allocated,
                canonical.links,
                canonical.flags,
            );
            let entry = &mut entries[index];
            entry.logical = logical;
            entry.allocated = allocated;
            entry.links = links;
            entry.flags |= flags & flags::INCOMPLETE;
        }
    }
    let stable_file_ids = native_ids.is_some();
    if let Some(native_ids) = native_ids {
        for (entry, file_id) in entries.iter_mut().zip(native_ids) {
            entry.file_id = file_id;
        }
    }
    Ok((
        Observations {
            entries,
            gaps,
            accounting: None,
            stable_file_ids,
            raw: None,
            usn: None,
            incremental: None,
        },
        cost,
    ))
}

fn native_file_id(bytes: [u8; 16]) -> Option<u64> {
    // NTFS places the MFT record and sequence in the low 64 bits. A zero
    // identifier is unavailable, and a nonzero high word cannot fit.
    let packed = u128::from_le_bytes(bytes);
    u64::try_from(packed).ok().filter(|&id| id != 0)
}

fn append(directory: &str, name: &str) -> String {
    if directory.ends_with('\\') {
        format!("{directory}{name}")
    } else {
        format!("{directory}\\{name}")
    }
}

struct Enumerator<'a> {
    root: &'a File,
    allocation_unit: u64,
    directory: Vec<u8>,
    streams: Vec<u8>,
    cost: Cost,
}

impl<'a> Enumerator<'a> {
    fn new(root: &'a File, allocation_unit: u64) -> Self {
        Self {
            root,
            allocation_unit,
            directory: vec![0; 64 * 1024],
            streams: vec![0; 4096],
            cost: Cost::default(),
        }
    }

    fn list(&mut self, directory: Directory) -> Listing {
        let mut children = Vec::new();
        let issue = self
            .read(&directory, &mut children)
            .err()
            .map(|error| win::reason(&error));
        Listing {
            directory,
            children,
            issue,
        }
    }

    fn read(&mut self, directory: &Directory, children: &mut Vec<Child>) -> io::Result<()> {
        let handle;
        let file = if let Some(id) = directory.id {
            handle = win::open_id(self.root, id, FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)?;
            let current = win::info::<FILE_ATTRIBUTE_TAG_INFO>(&handle, FileAttributeTagInfo)?;
            if current.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(io::Error::from_raw_os_error(5));
            }
            &handle
        } else {
            self.root
        };
        loop {
            if let Err(error) = buffer_info(file, FileIdExtdDirectoryInfo, &mut self.directory) {
                if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                    return Ok(());
                }
                return Err(error);
            }
            let start = children.len();
            for record in Records::new(&self.directory) {
                let bytes = record?;
                const NAME: usize = offset_of!(FILE_ID_EXTD_DIR_INFO, FileName);
                let details = prefix::<FILE_ID_EXTD_DIR_INFO>(bytes, NAME)?;
                let name = decode_name(bytes, NAME, details.FileNameLength)?;
                if name == "." || name == ".." {
                    continue;
                }
                let directory_attr = details.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
                let kind = win::kind(
                    details.FileAttributes,
                    details.ReparsePointTag,
                    directory_attr,
                );
                let issue = (kind == Kind::Dir
                    && details.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0)
                    .then_some("reparse_directory_skipped");
                children.push(Child {
                    id: details.FileId.Identifier,
                    entry: Entry {
                        parent: Some(directory.node),
                        name,
                        kind,
                        flags: win::stat_flags(details.FileAttributes),
                        logical: details.EndOfFile.max(0) as u64,
                        allocated: physical(details.AllocationSize, self.allocation_unit),
                        created: win::unix_seconds(details.CreationTime),
                        modified: win::unix_seconds(details.LastWriteTime),
                        file_id: 0,
                        links: 0,
                    },
                    issue,
                });
            }
            for child in &mut children[start..] {
                if child.entry.kind == Kind::File {
                    self.inspect(child);
                }
            }
        }
    }

    fn inspect(&mut self, child: &mut Child) {
        self.cost.inspected += 1;
        let start = Instant::now();
        let handle = win::open_id(self.root, child.id, FILE_READ_ATTRIBUTES);
        self.cost.open += start.elapsed();
        let handle = match handle {
            Ok(handle) => handle,
            Err(error) => {
                child.issue = Some(win::reason(&error));
                return;
            }
        };
        let start = Instant::now();
        let standard = win::info::<FILE_STANDARD_INFO>(&handle, FileStandardInfo);
        self.cost.links += start.elapsed();
        match standard {
            Ok(value) if value.Directory == 0 && value.DeletePending == 0 => {
                child.entry.links = value.NumberOfLinks;
                child.entry.logical = value.EndOfFile.max(0) as u64;
            }
            Ok(_) => {
                child.issue = Some("changed_during_scan");
                return;
            }
            Err(error) => child.issue = Some(win::reason(&error)),
        }
        let start = Instant::now();
        let compressed = child.entry.flags & (flags::COMPRESSED | flags::SPARSE) != 0;
        match stream_allocation(&handle, &mut self.streams, self.allocation_unit, compressed) {
            Ok(value) => child.entry.allocated = value,
            Err(error) => child.issue = Some(win::reason(&error)),
        }
        self.cost.streams += start.elapsed();
    }
}

fn buffer_info(file: &File, class: FILE_INFO_BY_HANDLE_CLASS, buffer: &mut [u8]) -> io::Result<()> {
    let result = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            class,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
        )
    };
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn stream_allocation(
    file: &File,
    buffer: &mut Vec<u8>,
    unit: u64,
    compressed: bool,
) -> io::Result<u64> {
    loop {
        match buffer_info(file, FileStreamInfo, buffer) {
            Ok(()) => break,
            Err(error) => match error.raw_os_error().map(|value| value as u32) {
                Some(ERROR_HANDLE_EOF) => return Ok(0),
                Some(ERROR_MORE_DATA | ERROR_INSUFFICIENT_BUFFER) if buffer.len() < (16 << 20) => {
                    buffer.resize(buffer.len() * 2, 0);
                }
                _ => return Err(error),
            },
        }
    }
    let mut total = 0u64;
    for record in Records::new(buffer) {
        let bytes = record?;
        const NAME: usize = offset_of!(FILE_STREAM_INFO, StreamName);
        let details = prefix::<FILE_STREAM_INFO>(bytes, NAME)?;
        let name = decode_name(bytes, NAME, details.StreamNameLength)?;
        if name.ends_with(":$DATA") {
            let mut allocated = physical(details.StreamAllocationSize, unit);
            if compressed && name == "::$DATA" && allocated != 0 {
                let compression = win::info::<FILE_COMPRESSION_INFO>(file, FileCompressionInfo)?;
                allocated = allocated.min(physical(compression.CompressedFileSize, unit));
            }
            total = total.checked_add(allocated).ok_or_else(bad_buffer)?;
        }
    }
    Ok(total)
}

fn physical(bytes: i64, unit: u64) -> u64 {
    // NTFS can report rounded resident bytes in FileStreamInfo. A resident
    // stream takes space inside the MFT record and has no allocated clusters.
    let bytes = bytes.max(0) as u64;
    bytes - bytes % unit
}

// Read the fixed portion of a Win32 record without assuming buffer alignment
// or that its trailing variable-length member occupies size_of::<T>() bytes.
fn prefix<T: Default>(bytes: &[u8], count: usize) -> io::Result<T> {
    let bytes = bytes.get(..count).ok_or_else(bad_buffer)?;
    let mut value = T::default();
    assert!(count <= size_of::<T>());
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), (&mut value as *mut T).cast(), count);
    }
    Ok(value)
}

fn decode_name(bytes: &[u8], start: usize, len: u32) -> io::Result<String> {
    let end = start.checked_add(len as usize).ok_or_else(bad_buffer)?;
    let name = bytes
        .get(start..end)
        .filter(|name| name.len() % 2 == 0)
        .ok_or_else(bad_buffer)?;
    Ok(char::decode_utf16(
        name.chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]])),
    )
    .map(|character| character.unwrap_or(char::REPLACEMENT_CHARACTER))
    .collect())
}

struct Records<'a>(&'a [u8]);

impl<'a> Records<'a> {
    fn new(buffer: &'a [u8]) -> Self {
        Self(buffer)
    }
}

impl<'a> Iterator for Records<'a> {
    type Item = io::Result<&'a [u8]>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.0.is_empty() {
            return None;
        }
        let bytes = std::mem::take(&mut self.0);
        let Some(first) = bytes.first_chunk::<4>() else {
            return Some(Err(bad_buffer()));
        };
        let next = u32::from_le_bytes(*first) as usize;
        if next == 0 {
            return Some(Ok(bytes));
        }
        if next < 8 || next >= bytes.len() {
            return Some(Err(bad_buffer()));
        }
        self.0 = &bytes[next..];
        Some(Ok(&bytes[..next]))
    }
}

fn bad_buffer() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid Win32 metadata buffer")
}

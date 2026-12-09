use super::{valid_id, Entry};
use crate::job::storage;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
};

const MAX_ENTRIES: usize = 500;
const MAX_BYTES: u64 = 8 * 1024 * 1024;
const PENDING: &str = "pending.tmp";

pub(super) struct Journal {
    path: PathBuf,
    _directories: Vec<File>,
}

struct Item {
    path: PathBuf,
    sequence: u64,
    id: String,
    bytes: u64,
}

impl Journal {
    pub(super) fn open(create: bool) -> io::Result<Self> {
        let (path, directories) = storage::app_folder("journal", create)?;
        Ok(Self {
            path,
            _directories: directories,
        })
    }

    fn lock(&self) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.path.join("write.lock"))?;
        if !regular(&file.metadata()?) {
            return Err(io::Error::other("invalid journal lock"));
        }
        file.lock()?;
        Ok(file)
    }

    fn items(&self) -> io::Result<Vec<Item>> {
        let mut items = Vec::new();
        for dir_entry in fs::read_dir(&self.path)? {
            let item = dir_entry?;
            let name = item.file_name();
            let Some((sequence, id)) = name.to_str().and_then(item_name) else {
                continue;
            };
            let metadata = item.metadata()?;
            if regular(&metadata) {
                items.push(Item {
                    path: item.path(),
                    sequence,
                    id: id.to_owned(),
                    bytes: metadata.len(),
                });
            }
        }
        items.sort_unstable_by_key(|item| item.sequence);
        Ok(items)
    }

    pub(super) fn record(&self, entry: &Entry) -> io::Result<()> {
        let bytes = serde_json::to_vec(entry)?;
        let size = bytes.len() as u64;
        if size > MAX_BYTES {
            return Ok(());
        }
        let _lock = self.lock()?;
        let items = self.items()?;
        if items.iter().any(|item| item.id == entry.id) {
            return Ok(());
        }
        let sequence = items
            .last()
            .map_or(0, |item| item.sequence)
            .checked_add(1)
            .ok_or_else(|| io::Error::other("journal sequence exhausted"))?;
        let pending = self.path.join(PENDING);
        remove(&pending)?;
        let publish = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&pending)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(
                &pending,
                self.path.join(format!("{sequence:020}-{}.json", entry.id)),
            )
        })();
        if let Err(error) = publish {
            let _ = remove(&pending);
            return Err(error);
        }
        let mut total = items
            .iter()
            .fold(size, |sum, item| sum.saturating_add(item.bytes));
        let mut remaining = items.len() + 1;
        for item in items {
            if remaining <= MAX_ENTRIES && total <= MAX_BYTES {
                break;
            }
            remove(&item.path)?;
            total -= item.bytes;
            remaining -= 1;
        }
        Ok(())
    }

    pub(super) fn list_matching(
        &self,
        after: Option<&str>,
        limit: usize,
        mut include: impl FnMut(&Entry) -> bool,
    ) -> io::Result<Vec<Entry>> {
        let items = self.items()?;
        if let Some(position) = after.and_then(|id| items.iter().position(|item| item.id == id)) {
            return Ok(items[position + 1..]
                .iter()
                .filter_map(Item::read)
                .filter(include)
                .take(limit)
                .collect());
        }
        let mut entries: Vec<_> = items
            .iter()
            .rev()
            .filter_map(Item::read)
            .filter(&mut include)
            .take(limit)
            .collect();
        entries.reverse();
        Ok(entries)
    }

    #[cfg(test)]
    fn list(&self, after: Option<&str>, limit: usize) -> io::Result<Vec<Entry>> {
        self.list_matching(after, limit, |_| true)
    }

    pub(super) fn get(&self, id: &str) -> Option<Entry> {
        self.items()
            .ok()?
            .into_iter()
            .find(|item| item.id == id)?
            .read()
    }

    pub(super) fn clear(&self) -> io::Result<()> {
        let _lock = self.lock()?;
        for item in self.items()? {
            remove(&item.path)?;
        }
        remove(&self.path.join(PENDING))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    fn temporary() -> Journal {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (repo, mut directories) = storage::pin_local_path(repo).unwrap();
        let (target, handle) = storage::directory(&repo, "target", true).unwrap();
        directories.push(handle);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("tsa-journal-test-{}-{stamp}", std::process::id());
        let (path, handle) = storage::directory(&target, &name, true).unwrap();
        directories.push(handle);
        Journal {
            path,
            _directories: directories,
        }
    }

    fn done(journal: Journal) {
        journal.clear().unwrap();
        remove(&journal.path.join("write.lock")).unwrap();
        let path = journal.path.clone();
        drop(journal);
        fs::remove_dir(path).unwrap();
    }

    fn entry(index: usize, bytes: usize) -> Entry {
        Entry {
            id: format!("ev-{index}"),
            at: 12 - index as i64,
            args: vec!["insights".into(), "C:/Example".into()],
            exit_code: 0,
            snapshot_id: "example".into(),
            volume_guid: "sample-volume".into(),
            response: format!("{{\"message\":\"{}\"}}", "a".repeat(bytes)),
        }
    }

    #[test]
    fn a_failed_publication_does_not_evict_evidence_at_the_byte_limit() {
        let journal = temporary();
        let first = entry(1, 3 * 1024 * 1024);
        let second = entry(2, 3 * 1024 * 1024);
        let third = entry(3, 3 * 1024 * 1024);
        journal.record(&first).unwrap();
        journal.record(&second).unwrap();
        let occupied = journal.path.join(format!("{:020}-{}.json", 3, third.id));
        fs::create_dir(&occupied).unwrap();
        assert!(journal.record(&third).is_err());
        assert!(journal.get(&first.id).is_some());
        assert!(journal.get(&second.id).is_some());
        assert!(journal.get(&third.id).is_none());
        fs::remove_dir(occupied).unwrap();
        journal.record(&third).unwrap();
        assert!(journal.get(&first.id).is_none());
        assert!(journal.get(&third.id).is_some());
        done(journal);
    }

    #[test]
    fn journal_concurrent_writers_publish_whole_entries_in_sequence() {
        let journal = temporary();
        std::thread::scope(|scope| {
            for thread in 0..6 {
                let journal = &journal;
                scope.spawn(move || {
                    for ordinal in 0..10 {
                        journal.record(&entry(thread * 10 + ordinal, 80)).unwrap();
                    }
                });
            }
        });
        let entries = journal.list(None, 100).unwrap();
        assert_eq!(entries.len(), 60);
        assert_eq!(
            journal.list(Some(&entries[4].id), 6).unwrap()[0].id,
            entries[5].id
        );
        for entry in entries {
            assert_eq!(journal.get(&entry.id).unwrap().response, entry.response);
        }
        done(journal);
    }

    #[test]
    fn journal_honors_byte_quota_and_ignores_incomplete_file() {
        let journal = temporary();
        fs::write(journal.path.join(PENDING), b"incomplete").unwrap();
        for index in 0..6 {
            journal.record(&entry(index, 2 * 1024 * 1024)).unwrap();
        }
        let items = journal.items().unwrap();
        assert_eq!(items.len(), 3);
        assert!(items.iter().map(|item| item.bytes).sum::<u64>() <= MAX_BYTES);
        assert!(journal.get("ev-0").is_none());
        assert_eq!(
            journal.get("ev-5").unwrap().response,
            entry(5, 2 * 1024 * 1024).response
        );
        assert_eq!(journal.list(Some("ev-0"), 1).unwrap()[0].id, "ev-5");
        done(journal);
    }

    #[test]
    fn journal_limit_counts_visible_entries_before_and_after_cursor() {
        let journal = temporary();
        for index in 0..7 {
            journal.record(&entry(index, 10)).unwrap();
        }
        let visible =
            |entry: &Entry| matches!(entry.id.as_str(), "ev-0" | "ev-2" | "ev-4" | "ev-6");
        let ids = |entries: Vec<Entry>| {
            entries
                .into_iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(journal.list_matching(None, 3, visible).unwrap()),
            ["ev-2", "ev-4", "ev-6"]
        );
        assert_eq!(
            ids(journal.list_matching(Some("ev-0"), 2, visible).unwrap()),
            ["ev-2", "ev-4"]
        );
        done(journal);
    }

    #[test]
    fn journal_keeps_500_by_publication_order_with_backward_clock() {
        let journal = temporary();
        let mut timings = Vec::new();
        for index in 0..550 {
            let entry = entry(index, 220);
            let start = Instant::now();
            journal.record(&entry).unwrap();
            if index >= 500 {
                timings.push(start.elapsed().as_secs_f64() * 1000.0);
            }
        }
        timings.sort_unstable_by(f64::total_cmp);
        eprintln!(
            "full journal append (50 runs, ms) p50={:.3}, p95={:.3}, max={:.3}",
            timings[25], timings[47], timings[49]
        );
        assert_eq!(journal.items().unwrap().len(), 500);
        let latest = journal.list(None, 2).unwrap();
        assert_eq!(latest[0].id, "ev-548");
        assert_eq!(latest[1].id, "ev-549");
        assert!(journal.get("ev-49").is_none());
        done(journal);
    }
}

impl Item {
    fn read(&self) -> Option<Entry> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .open(&self.path)
            .ok()?;
        let metadata = file.metadata().ok()?;
        if !regular(&metadata) || metadata.len() > MAX_BYTES {
            return None;
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(MAX_BYTES).read_to_end(&mut bytes).ok()?;
        let entry: Entry = serde_json::from_slice(&bytes).ok()?;
        (entry.id == self.id).then_some(entry)
    }
}

fn item_name(name: &str) -> Option<(u64, &str)> {
    let (sequence, id) = name.strip_suffix(".json")?.split_once('-')?;
    if sequence.len() != 20 || !sequence.bytes().all(|byte| byte.is_ascii_digit()) || !valid_id(id)
    {
        return None;
    }
    Some((sequence.parse().ok()?, id))
}

fn regular(metadata: &Metadata) -> bool {
    metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

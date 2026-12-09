#![cfg(windows)]

use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::mem::size_of;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tsa::index::{Index, Kind, UsnCheckpoint};
use windows_sys::Win32::Foundation::ERROR_JOURNAL_NOT_ACTIVE;
use windows_sys::Win32::Storage::FileSystem::{
    FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE,
};
use windows_sys::Win32::System::Ioctl::{
    CREATE_USN_JOURNAL_DATA, DELETE_USN_JOURNAL_DATA, FSCTL_CREATE_USN_JOURNAL,
    FSCTL_DELETE_USN_JOURNAL, FSCTL_GET_NTFS_FILE_RECORD, FSCTL_QUERY_USN_JOURNAL,
    USN_DELETE_FLAG_DELETE, USN_DELETE_FLAG_NOTIFY, USN_JOURNAL_DATA_V0,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

const VOLUME: &str = "T:";
const ROOT: &str = "T:\\";
const SLOT_MASK: u64 = (1 << 48) - 1;
const STABLE_JOURNAL_BYTES: u64 = 64 * 1024 * 1024;
const WRAP_JOURNAL_BYTES: u64 = 1024 * 1024;

#[path = "fixtures/vhdx_guard.rs"]
mod guard;
use guard::verify_test_volume;

struct Lab {
    root: PathBuf,
    volume: File,
}

impl Lab {
    fn open() -> Option<Self> {
        if !verify_test_volume() {
            eprintln!("attach target/testvol/tsa.vhdx as T: (TSATEST) to run this test");
            return None;
        }
        let volume = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(r"\\.\T:")
            .unwrap();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = Path::new(ROOT).join(format!("tsa-incremental-{}-{stamp}", std::process::id()));
        fs::create_dir(&root).unwrap();
        Some(Self { root, volume })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn write(&self, name: &str, bytes: usize, fill: u8) {
        File::create(self.path(name))
            .unwrap()
            .write_all(&vec![fill; bytes])
            .unwrap();
    }

    fn run(&self, mode: &str) -> (Box<dyn Index>, Option<String>) {
        let executable = std::env::var_os("TSA_VHDX_TEST_EXE")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_tsa").into());
        let output = Command::new(executable)
            .args(["scan", VOLUME, "--backend", "mft", mode, "--wait"])
            .env("TSA_NO_JOURNAL", "1")
            .output()
            .unwrap();
        let reply: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("non-JSON scan result: {error}: {:?}", output));
        assert!(output.status.success() && reply["ok"] == true, "{reply}");
        let status = tsa::job::status(VOLUME).unwrap();
        assert_eq!(status.phase, tsa::job::Phase::Done, "{reply}");
        assert_eq!(status.scan_id, status.latest_snapshot_id, "{reply}");
        let index = tsa::job::open(VOLUME, status.latest_snapshot_id.as_deref().unwrap()).unwrap();
        assert_eq!(index.meta().backend, "mft");
        (index, status.incremental_fallback)
    }

    fn compare(&self, name: &str, fallback: Option<&str>) -> Box<dyn Index> {
        self.volume.sync_all().unwrap();
        let journal_before = self.journal_window();
        let (incremental, actual) = self.run("--incremental");
        assert_eq!(actual.as_deref(), fallback, "{name}");
        assert_eq!(
            incremental.meta().incremental.is_none(),
            fallback.is_some(),
            "{name}"
        );
        let (full, _) = self.run("--full");
        assert_eq!(
            self.journal_window(),
            journal_before,
            "{name}: journal changed during comparison"
        );
        assert_equal(name, incremental.as_ref(), full.as_ref());
        incremental
    }

    fn journal(&self) -> Option<USN_JOURNAL_DATA_V0> {
        let mut info = USN_JOURNAL_DATA_V0::default();
        match self.ioctl(FSCTL_QUERY_USN_JOURNAL, &[], bytes_mut(&mut info)) {
            Ok(_) => Some(info),
            Err(error) if error.raw_os_error() == Some(ERROR_JOURNAL_NOT_ACTIVE as i32) => None,
            Err(error) => panic!("query T: journal: {error}"),
        }
    }

    fn journal_window(&self) -> Option<(u64, i64, i64, i64)> {
        self.journal().map(|journal| {
            (
                journal.UsnJournalID,
                journal.FirstUsn,
                journal.LowestValidUsn,
                journal.NextUsn,
            )
        })
    }

    fn configure_journal(&self, bytes: u64) {
        assert!(verify_test_volume());
        let mut config = [0; size_of::<CREATE_USN_JOURNAL_DATA>()];
        config[..8].copy_from_slice(&bytes.to_le_bytes());
        config[8..].copy_from_slice(&(256 * 1024u64).to_le_bytes());
        self.ioctl(FSCTL_CREATE_USN_JOURNAL, &config, &mut [])
            .unwrap();
    }

    fn delete_journal(&self) {
        assert!(verify_test_volume());
        let mut config = [0; size_of::<DELETE_USN_JOURNAL_DATA>()];
        config[..8].copy_from_slice(&self.journal().unwrap().UsnJournalID.to_le_bytes());
        config[8..12]
            .copy_from_slice(&(USN_DELETE_FLAG_DELETE | USN_DELETE_FLAG_NOTIFY).to_le_bytes());
        self.ioctl(FSCTL_DELETE_USN_JOURNAL, &config, &mut [])
            .unwrap();
        assert!(self.journal().is_none());
    }

    fn has_attribute_list(&self, id: u64) -> bool {
        let mut reply = [0; 65536 + 16];
        let slot = id & SLOT_MASK;
        let length = self
            .ioctl(FSCTL_GET_NTFS_FILE_RECORD, &slot.to_le_bytes(), &mut reply)
            .unwrap();
        assert_eq!(
            u64::from_le_bytes(reply[..8].try_into().unwrap()) & SLOT_MASK,
            slot
        );
        let body = &reply[12..length];
        assert_eq!(
            u16::from_le_bytes(body[16..18].try_into().unwrap()),
            (id >> 48) as u16
        );
        let mut at = u16::from_le_bytes(body[20..22].try_into().unwrap()) as usize;
        while let Some(header) = body.get(at..at + 8) {
            match u32::from_le_bytes(header[..4].try_into().unwrap()) {
                0x20 => return true,
                u32::MAX => break,
                _ => (),
            }
            let length = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
            assert!(length >= 24);
            at += length;
        }
        false
    }

    fn ioctl(&self, code: u32, input: &[u8], output: &mut [u8]) -> io::Result<usize> {
        let mut returned = 0;
        let ok = unsafe {
            DeviceIoControl(
                self.volume.as_raw_handle(),
                code,
                if input.is_empty() {
                    null()
                } else {
                    input.as_ptr().cast()
                },
                input.len() as u32,
                if output.is_empty() {
                    null_mut()
                } else {
                    output.as_mut_ptr().cast()
                },
                output.len() as u32,
                &mut returned,
                null_mut(),
            )
        };
        if ok != 0 {
            Ok(returned as usize)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn wait_for_wrap(&self, checkpoint: &UsnCheckpoint) {
        let a = self.path(&format!("wrap-a-{}", "a".repeat(132)));
        let b = self.path(&format!("wrap-b-{}", "b".repeat(132)));
        File::create(&a).unwrap();
        for _ in 0..8 {
            for _ in 0..512 {
                fs::rename(&a, &b).unwrap();
                fs::rename(&b, &a).unwrap();
            }
        }
        // NTFS trims at a filesystem checkpoint, which may follow the flush.
        self.volume.sync_all().unwrap();
        let deadline = Instant::now() + Duration::from_secs(70);
        while Instant::now() < deadline {
            let journal = self.journal().unwrap();
            if checkpoint.next_usn < journal.FirstUsn.max(journal.LowestValidUsn) {
                assert_eq!(journal.UsnJournalID, checkpoint.journal_id);
                eprintln!(
                    "USN trim: cursor={} first={}",
                    checkpoint.next_usn, journal.FirstUsn
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        panic!("T: journal did not trim beyond the baseline checkpoint");
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        // Only remove the directory this test created on the verified volume.
        if let Ok(path) = self.root.canonicalize() {
            let expected = Path::new(r"\\?\T:\").join(self.root.file_name().unwrap());
            if path == expected {
                let _ = fs::remove_dir_all(path);
            }
        }
    }
}

fn bytes_mut(value: &mut USN_JOURNAL_DATA_V0) -> &mut [u8] {
    unsafe {
        std::slice::from_raw_parts_mut(
            (value as *mut USN_JOURNAL_DATA_V0).cast(),
            size_of::<USN_JOURNAL_DATA_V0>(),
        )
    }
}

fn file_id(path: &Path) -> u64 {
    let file = File::open(path).unwrap();
    let mut data = FILE_ID_INFO::default();
    assert_ne!(
        unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                (&mut data as *mut FILE_ID_INFO).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        },
        0
    );
    assert_eq!(data.FileId.Identifier[8..], [0; 8]);
    u64::from_le_bytes(data.FileId.Identifier[..8].try_into().unwrap())
}

#[derive(Debug, PartialEq, Eq)]
struct Node {
    kind: Kind,
    flags: u32,
    logical: u64,
    allocated: u64,
    reclaimable: u64,
    files: u64,
    dirs: u64,
    file_id: u64,
    links: u32,
}

fn nodes(index: &dyn Index) -> BTreeMap<String, Node> {
    (0..index.len())
        .map(|id| {
            let stat = index.stat(id);
            (
                index.path(id),
                Node {
                    kind: stat.kind,
                    flags: stat.flags,
                    logical: stat.logical,
                    allocated: stat.allocated,
                    reclaimable: stat.reclaimable,
                    files: stat.files,
                    dirs: stat.dirs,
                    file_id: stat.file_id,
                    links: stat.links,
                },
            )
        })
        .collect()
}

fn assert_equal(case: &str, incremental: &dyn Index, full: &dyn Index) {
    let a = nodes(incremental);
    let b = nodes(full);
    for path in a.keys().chain(b.keys()) {
        assert_eq!(a.get(path), b.get(path), "{case}: {path}");
    }
    assert_eq!(
        a.len() as u32,
        incremental.len(),
        "duplicate incremental paths: {case}"
    );
    assert_eq!(b.len() as u32, full.len(), "duplicate full paths: {case}");
    let a = incremental.meta();
    let b = full.meta();
    assert!(
        a.gaps.is_empty() && b.gaps.is_empty(),
        "{case}: {:?} / {:?}",
        a.gaps,
        b.gaps
    );
    assert_eq!(a.volume_guid, b.volume_guid, "{case}");
    assert_eq!(
        (a.volume_size, a.volume_free),
        (b.volume_size, b.volume_free),
        "{case}"
    );
    let mut accounting = a.accounting.clone().unwrap();
    let full_accounting = b.accounting.as_ref().unwrap();
    assert!(
        accounting.observed_at <= full_accounting.observed_at,
        "{case}"
    );
    accounting.observed_at = full_accounting.observed_at;
    assert_eq!(&accounting, full_accounting, "{case}");
    assert_eq!(a.usn, b.usn, "{case}: writes continued between scans");
    eprintln!(
        "PASS {case}: {} nodes, fallback={}",
        b.nodes,
        a.incremental.is_none()
    );
}

#[test]
#[ignore = "requires the verified 512 MiB TSATEST VHDX attached as T: and an elevated Windows shell"]
fn vhdx_incremental_matches_full_after_quiescent_operations() {
    let Some(lab) = Lab::open() else {
        return;
    };
    // Prevent journal trimming from changing allocation between the two
    // scans. Only the explicit wrap scenario uses a small journal.
    lab.configure_journal(STABLE_JOURNAL_BYTES);
    fs::create_dir_all(lab.path(r"left\branch")).unwrap();
    fs::create_dir(lab.path("right")).unwrap();
    lab.write(r"left\branch\payload", 17000, 1);
    lab.write(r"left\gone", 12000, 2);
    lab.volume.sync_all().unwrap();
    assert!(lab.run("--full").0.meta().usn.is_some());

    lab.write(r"left\created", 22000, 3);
    lab.compare("file create", None);
    fs::remove_file(lab.path(r"left\gone")).unwrap();
    lab.compare("file delete", None);
    fs::rename(lab.path(r"left\created"), lab.path(r"left\renamed")).unwrap();
    lab.compare("file rename", None);
    lab.write(r"left\renamed", 57000, 4);
    lab.compare("overwrite and resize", None);
    fs::rename(lab.path(r"left\branch"), lab.path(r"left\renamed-branch")).unwrap();
    lab.compare("directory rename with descendants", None);
    fs::hard_link(lab.path(r"left\renamed"), lab.path(r"right\alias")).unwrap();
    lab.compare("hardlink add across folders", None);
    fs::remove_file(lab.path(r"right\alias")).unwrap();
    lab.compare("hardlink removal", None);
    fs::hard_link(
        lab.path(r"left\renamed-branch\payload"),
        lab.path(r"left\crossing-link"),
    )
    .unwrap();
    lab.compare("hardlink before moving its sibling path", None);
    fs::rename(
        lab.path(r"left\renamed-branch"),
        lab.path(r"right\moved-branch"),
    )
    .unwrap();
    lab.compare("directory move with a hardlink across the boundary", None);

    lab.write(r"left\renamed:probe", 11000, 5);
    lab.compare("ADS add", None);
    lab.write(r"left\renamed:probe", 31000, 6);
    lab.compare("ADS resize", None);
    fs::remove_file(lab.path(r"left\renamed:probe")).unwrap();
    lab.compare("ADS delete", None);
    lab.write(r"left\extended", 4096, 7);
    for i in 0..42 {
        lab.write(&format!(r"left\extended:stream{i:03}"), 8100, 8);
    }
    assert!(lab.has_attribute_list(file_id(&lab.path(r"left\extended"))));
    lab.compare("attribute-list extension creation", None);
    lab.write(r"left\extended:stream041", 66000, 9);
    lab.compare("attribute-list extension stream resize", None);

    let mut victims = HashSet::new();
    for i in 0..128 {
        let path = format!("victim-{i:03}");
        lab.write(&path, 8192, 10);
        victims.insert(file_id(&lab.path(&path)));
    }
    lab.compare("prepare MFT slot reuse", None);
    for i in 0..128 {
        fs::remove_file(lab.path(&format!("victim-{i:03}"))).unwrap();
    }
    lab.volume.sync_all().unwrap();
    let mut reused = 0;
    for i in 0..256 {
        let path = format!("replacement-{i:03}");
        lab.write(&path, 12288, 11);
        let id = file_id(&lab.path(&path));
        assert!(!victims.contains(&id));
        reused += usize::from(victims.iter().any(|old| old & SLOT_MASK == id & SLOT_MASK));
    }
    assert_ne!(reused, 0, "NTFS did not reuse a deleted MFT slot");
    eprintln!("observed {reused} reused slots with a new sequence");
    lab.compare("reused MFT slots", None);

    fs::create_dir(lab.path("burst")).unwrap();
    for i in 0..2112 {
        File::create(lab.path(&format!(r"burst\item-{i:04}"))).unwrap();
    }
    let fallback = lab.compare("FRN limit fallback", Some("too_many_changed_records"));
    assert!(fallback.meta().usn.is_some());

    let mut chain = None;
    for i in 1..=3 {
        lab.write(&format!("chain-{i}"), i * 8192, 12);
        lab.volume.sync_all().unwrap();
        let (index, fallback) = lab.run("--incremental");
        assert!(fallback.is_none());
        assert_eq!(
            index.meta().incremental.as_ref().unwrap().chain_length as usize,
            i
        );
        chain = Some(index);
    }
    let chain = chain.unwrap();
    assert_equal(
        "three consecutive incrementals",
        chain.as_ref(),
        lab.run("--full").0.as_ref(),
    );
    drop(chain);

    let full = tsa::job::open_latest(VOLUME).unwrap();
    lab.configure_journal(WRAP_JOURNAL_BYTES);
    lab.wait_for_wrap(full.meta().usn.as_ref().unwrap());
    lab.configure_journal(STABLE_JOURNAL_BYTES);
    drop(full);
    let reset = lab.compare(
        "trimmed journal cursor fallback",
        Some("checkpoint_out_of_range"),
    );
    assert!(reset.meta().usn.is_some());
    lab.delete_journal();
    let inactive = lab.compare("inactive journal fallback", Some("journal_inactive"));
    assert!(inactive.meta().usn.is_none());
    lab.configure_journal(STABLE_JOURNAL_BYTES);
    let (old_journal, _) = lab.run("--full");
    lab.delete_journal();
    lab.configure_journal(STABLE_JOURNAL_BYTES);
    let reset = lab.compare("recreated journal ID fallback", Some("journal_id_changed"));
    assert_ne!(
        old_journal.meta().usn.as_ref().unwrap().journal_id,
        reset.meta().usn.as_ref().unwrap().journal_id
    );
}

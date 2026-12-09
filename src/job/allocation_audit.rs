use super::{open, status, storage, Phase};
use crate::index::{Index, Kind, NodeId, UsnCheckpoint};
use crate::scan::{usn, windows};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::path::Path;
use std::process::Command;

const VOLUME: &str = "C:";
const RECORD_NUMBER_MASK: u64 = (1 << 48) - 1;

fn scan(executable: &Path, handle: &File, full: bool) -> (Box<dyn Index>, UsnCheckpoint) {
    let started = std::time::Instant::now();
    let result = Command::new(executable)
        .args(["scan", VOLUME, "--backend", "mft", "--wait"])
        .args(full.then_some("--full"))
        .env("TSA_NO_JOURNAL", "1")
        .output()
        .unwrap();
    // Capture the upper bound as soon as the full publication has finished.
    let completed = usn::checkpoint(handle).unwrap();
    let answer: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert!(result.status.success() && answer["ok"] == true, "{answer}");
    assert_eq!(answer["data"]["already_running"].as_bool(), Some(false));
    let id = answer["data"]["scan_id"].as_str().unwrap();
    let job = status(VOLUME).unwrap();
    assert_eq!(job.phase, Phase::Done);
    assert_eq!(job.latest_snapshot_id.as_deref(), Some(id));
    eprintln!(
        "{} id={id} wall_ms={} fallback={:?}",
        if full { "full" } else { "default" },
        started.elapsed().as_millis(),
        job.incremental_fallback
    );
    (open(VOLUME, id).unwrap(), completed)
}

#[derive(Default, Clone, Copy)]
struct Pair {
    before: Option<NodeId>,
    after: Option<NodeId>,
}

#[derive(Default)]
struct Allocations {
    count: u64,
    added: i128,
    removed: i128,
}

impl Allocations {
    fn add(&mut self, delta: i128) {
        self.count += 1;
        self.added += delta.max(0);
        self.removed += (-delta).max(0);
    }

    fn net(&self) -> i128 {
        self.added - self.removed
    }

    fn print(&self, label: &str) {
        eprintln!(
            "{label}: ids={} added={} removed={} net={}",
            self.count,
            self.added,
            self.removed,
            self.net()
        );
    }
}

fn is_internal(id: u64, path: &str) -> bool {
    (id & RECORD_NUMBER_MASK) < 16 || path.starts_with(r"C:\$Extend\")
}

fn increase(new: u64, old: u64) -> i128 {
    i128::from(new) - i128::from(old)
}

fn latest_open_records() -> Vec<u64> {
    let guid = windows::volume_guid(VOLUME).unwrap();
    let store = storage::Store::open('C', false).unwrap();
    let (_, raw) = store.incremental_base(&guid).unwrap().unwrap();
    raw.unwrap().view().unwrap().open_records.unwrap().to_vec()
}

#[test]
#[ignore = "compares two real incremental/full C: pairs to verify allocation learning"]
fn audit_c_incremental_full_allocations() {
    let own_executable = std::env::current_exe().unwrap();
    let release = own_executable.parent().unwrap().parent().unwrap();
    let executable = release.join("tsa.exe");
    assert!(
        executable.is_file(),
        "build the release CLI before running the audit"
    );
    let handle = windows::volume_handle(VOLUME).unwrap();
    // Seed a recent full baseline, including on stores from before the new
    // lineage fields. An uncertain incremental attempt may safely fall back.
    drop(scan(&executable, &handle, true));
    for round in 1..=2 {
        eprintln!("C: learning round {round}");
        audit_pair(&executable, &handle);
    }
}

fn audit_pair(executable: &Path, handle: &File) {
    let (before, previously_open) = (0..4)
        .find_map(|_| {
            let open = latest_open_records();
            let (snapshot, _) = scan(executable, handle, false);
            snapshot
                .meta()
                .incremental
                .is_some()
                .then_some((snapshot, open))
        })
        .expect("no incremental snapshot in four attempts");
    let start = before.meta().usn.as_ref().unwrap();
    let (after, end) = scan(executable, handle, true);
    let now_open = latest_open_records();
    let state = storage::Store::open('C', false)
        .unwrap()
        .state::<Value>()
        .unwrap()
        .unwrap();
    assert_eq!(
        state["id"].as_str(),
        Some(after.meta().snapshot_id.as_str())
    );
    eprintln!(
        "FULL CHECK profile={} warning={} open_tracked={:?} last_unmatched={:?}",
        state["full_check_profile"],
        state["full_check_warning"],
        after.meta().open_tracked,
        after.meta().last_full_check_unmatched_bytes
    );
    assert_eq!(after.meta().open_tracked, Some(now_open.len() as u64));
    let full_start = after.meta().usn.as_ref().unwrap();
    assert_eq!(start.journal_id, full_start.journal_id);
    assert!((start.next_usn..=end.next_usn).contains(&full_start.next_usn));
    let (files, parents) = usn::references_between(handle, start, &end).unwrap();
    eprintln!(
        "USN journal={:x} start={} full_start={} end={} files={} parents={}",
        start.journal_id,
        start.next_usn,
        full_start.next_usn,
        end.next_usn,
        files.len(),
        parents.len()
    );
    assert!(before.meta().gaps.is_empty() && after.meta().gaps.is_empty());
    assert_eq!(before.meta().volume_guid, after.meta().volume_guid);

    let mut pairs = HashMap::<u64, Pair>::with_capacity(before.len().max(after.len()) as usize);
    for (snapshot, old) in [(before.as_ref(), true), (after.as_ref(), false)] {
        for id in 0..snapshot.len() {
            let stat = snapshot.stat(id);
            if stat.kind == Kind::File {
                let pair = pairs.entry(stat.file_id).or_default();
                let slot = if old {
                    &mut pair.before
                } else {
                    &mut pair.after
                };
                slot.get_or_insert(id);
            }
        }
    }
    let mut explained = Allocations::default();
    let mut unexplained = Allocations::default();
    let mut ntfs = Allocations::default();
    for (id, pair) in pairs {
        let old = pair.before.map_or(0, |node| before.stat(node).allocated);
        let new = pair.after.map_or(0, |node| after.stat(node).allocated);
        let delta = increase(new, old);
        if delta == 0 {
            continue;
        }
        let path = pair.after.map_or_else(
            || before.path(pair.before.unwrap()),
            |node| after.path(node),
        );
        if is_internal(id, &path) {
            ntfs.add(delta);
            eprintln!("NTFS id={id:016x} delta={delta} path={path}");
        } else if files.contains(&id) || parents.contains(&id) {
            explained.add(delta);
        } else {
            unexplained.add(delta);
            eprintln!(
                "NO_USN id={id:016x} delta={delta} rechecked_open={} tracked_after_full={} path={path}",
                previously_open.binary_search(&id).is_ok(), now_open.binary_search(&id).is_ok()
            );
        }
    }
    explained.print("USN file or parent ID match");
    unexplained.print("No matching USN ID");
    ntfs.print("NTFS metadata files ($DATA)");

    let observed = increase(
        after.stat(after.root()).allocated,
        before.stat(before.root()).allocated,
    );
    assert_eq!(
        observed,
        explained.net() + unexplained.net() + ntfs.net(),
        "unique file allocations must reconcile with the root"
    );
    let old = before.meta().accounting.as_ref().unwrap();
    let new = after.meta().accounting.as_ref().unwrap();
    let physical = increase(new.physical_used_bytes, old.physical_used_bytes);
    let reserved = increase(new.reserved_free_bytes, old.reserved_free_bytes);
    let metadata = increase(new.non_data_metadata_bytes, old.non_data_metadata_bytes);
    let free = increase(after.meta().volume_free, before.meta().volume_free);
    eprintln!(
        "ACCOUNTING free={free} physical_used={physical} reserved_free={reserved} \
               observed_data={observed} non_data_metadata={metadata} \
               physical_residual={} free_residual={}",
        physical - observed - metadata,
        -free - observed - reserved - metadata
    );
}

#[test]
#[ignore = "reproduces NTFS write coalescing using one file under the repository target directory"]
fn audit_open_file_growth_without_a_second_usn_record() {
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::mem::size_of;
    use std::os::windows::io::AsRawHandle;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
    };

    struct Probe {
        path: PathBuf,
        file: Option<File>,
    }
    impl Drop for Probe {
        fn drop(&mut self) {
            drop(self.file.take());
            let _ = fs::remove_file(&self.path);
        }
    }
    let executable = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("tsa.exe");
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp");
    assert!(directory.starts_with(r"C:\"));
    let (_checked, _pins) = storage::pin_local_path(&directory).unwrap();
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = directory.join(format!("tsa-open-usn-{at}.bin"));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    let mut probe = Probe {
        path,
        file: Some(file),
    };
    let file = probe.file.as_mut().unwrap();
    let volume = windows::volume_handle(VOLUME).unwrap();
    file.write_all(&vec![b'a'; 4 * 1024 * 1024]).unwrap();
    file.sync_all().unwrap();
    let mut id = FILE_ID_INFO::default();
    assert_ne!(
        unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                (&mut id as *mut FILE_ID_INFO).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        },
        0
    );
    assert_eq!(id.FileId.Identifier[8..], [0; 8]);
    let id = u64::from_le_bytes(id.FileId.Identifier[..8].try_into().unwrap());
    let (baseline, _) = scan(&executable, &volume, true);
    assert!(latest_open_records().contains(&id));
    let path = probe.path.to_str().unwrap();
    let baseline_stat = baseline.stat(baseline.resolve(path).unwrap());
    assert_eq!(baseline_stat.logical, 4 * 1024 * 1024);

    file.write_all(&vec![b'b'; 8 * 1024 * 1024]).unwrap();
    file.sync_all().unwrap();
    let (incremental, _) = scan(&executable, &volume, false);
    assert!(incremental.meta().incremental.is_some());
    let (records, _) = usn::references_between(
        &volume,
        baseline.meta().usn.as_ref().unwrap(),
        incremental.meta().usn.as_ref().unwrap(),
    )
    .unwrap();
    assert!(
        !records.contains(&id),
        "the second write already generated a USN event"
    );
    assert!(latest_open_records().contains(&id));

    let (full, _) = scan(&executable, &volume, true);
    assert!(latest_open_records().contains(&id));
    let inc_stat = incremental.stat(incremental.resolve(path).unwrap());
    let full_stat = full.stat(full.resolve(path).unwrap());
    assert_eq!(full_stat.logical, 12 * 1024 * 1024);
    assert_eq!(
        (inc_stat.logical, inc_stat.allocated),
        (full_stat.logical, full_stat.allocated)
    );
    eprintln!(
        "open file {id:016x}: base={} incremental={} full={} with no new USN",
        baseline_stat.allocated, inc_stat.allocated, full_stat.allocated
    );
    drop(probe.file.take());
    let (closed, _) = scan(&executable, &volume, false);
    assert!(closed.meta().incremental.is_some());
    let (records, _) = usn::references_between(
        &volume,
        full.meta().usn.as_ref().unwrap(),
        closed.meta().usn.as_ref().unwrap(),
    )
    .unwrap();
    assert!(
        records.contains(&id),
        "closing the handle did not produce a USN record"
    );
    assert!(!latest_open_records().contains(&id));
}

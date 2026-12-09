use super::storage::{valid_id, volume_key, Store};
use super::{Backend, JobError, Phase, Status, Ticket};
use crate::index::{snapshot, Index, IndexBuilder, MemoryIndex, Meta};
use crate::scan::{dir, mft, windows as win, Observations};
use serde::{Deserialize, Serialize};
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::{FILETIME, HANDLE, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, WaitForSingleObject, DETACHED_PROCESS,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};

#[derive(Serialize, Deserialize)]
#[serde(remote = "Phase")]
enum DiskPhase {
    Idle,
    Scanning,
    Building,
    Done,
    Failed(String),
}

#[derive(Serialize, Deserialize)]
struct State {
    id: String,
    pid: u32,
    birth: u64,
    #[serde(with = "DiskPhase")]
    phase: Phase,
    backend: Option<String>,
    started_at: i64,
    elapsed_ms: u64,
    entries_seen: u64,
    progress: Option<f32>,
}

impl State {
    fn running(&self) -> bool {
        matches!(self.phase, Phase::Scanning | Phase::Building) && alive(self.pid, self.birth)
    }
}

pub(super) fn start(volume: &str, backend: Backend) -> Result<Ticket, JobError> {
    let key = volume_key(volume)?;
    let volume = format!("{key}:");
    win::volume_usage(&volume).map_err(|error| volume_error(&volume, error))?;
    let store = Store::open(key, true).map_err(job_io)?;
    let _lock = store.lock().map_err(job_io)?;
    if let Some(state) = store
        .state::<State>()
        .map_err(job_io)?
        .filter(State::running)
    {
        return Ok(Ticket {
            scan_id: state.id,
            already_running: true,
        });
    }
    if backend == Backend::Mft {
        win::volume_handle(&volume).map_err(|error| volume_error(&volume, error))?;
    }

    let time = time_since_epoch();
    let id = format!("{:032x}", time.as_nanos());
    let choice = backend_name(backend);
    let mut child = Command::new(std::env::current_exe().map_err(job_io)?)
        .args(["__scan", &volume, choice, &id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED_PROCESS)
        .spawn()
        .map_err(job_io)?;
    let result = (|| {
        let birth = creation_time(child.as_raw_handle())?;
        store.save_state(
            &id,
            &State {
                id: id.clone(),
                pid: child.id(),
                birth,
                phase: Phase::Scanning,
                backend: (backend != Backend::Auto).then(|| choice.into()),
                started_at: time.as_secs() as i64,
                elapsed_ms: 0,
                entries_seen: 0,
                progress: None,
            },
        )
    })();
    if let Err(error) = result {
        let _ = child.kill();
        let _ = child.wait();
        return Err(job_io(error));
    }
    Ok(Ticket {
        scan_id: id,
        already_running: false,
    })
}

pub(super) fn status(volume: &str) -> Result<Status, JobError> {
    let key = volume_key(volume)?;
    let volume = format!("{key}:");
    win::volume_usage(&volume).map_err(|error| volume_error(&volume, error))?;
    let mut result = Status {
        volume,
        scan_id: None,
        phase: Phase::Idle,
        backend: None,
        started_at: 0,
        elapsed_ms: 0,
        entries_seen: 0,
        progress: None,
        latest_snapshot_id: None,
        latest_snapshot_at: None,
    };
    let store = match Store::open(key, false) {
        Ok(store) => store,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(result),
        Err(error) => return Err(job_io(error)),
    };
    let latest = store.latest_meta().map_err(job_io)?;
    if let Some(state) = store.state::<State>().map_err(job_io)? {
        let active = matches!(state.phase, Phase::Scanning | Phase::Building);
        result.phase = if active && !state.running() {
            if latest
                .as_ref()
                .is_some_and(|meta| meta.snapshot_id == state.id)
            {
                Phase::Done
            } else {
                Phase::Failed("scan worker exited before publishing a snapshot".into())
            }
        } else {
            state.phase
        };
        result.scan_id = Some(state.id);
        result.backend = state.backend;
        result.started_at = state.started_at;
        result.elapsed_ms = state.elapsed_ms;
        result.entries_seen = state.entries_seen;
        result.progress = state.progress;
        if matches!(result.phase, Phase::Building | Phase::Scanning) {
            result.elapsed_ms = result
                .elapsed_ms
                .max((now() - result.started_at).max(0) as u64 * 1000);
        }
    }
    if let Some(meta) = latest {
        result.latest_snapshot_id = Some(meta.snapshot_id);
        result.latest_snapshot_at = Some(meta.finished_at);
    }
    Ok(result)
}

pub(super) fn open_latest(volume: &str) -> Result<Box<dyn Index>, JobError> {
    open_snapshot(volume, 0)?.ok_or_else(|| JobError::NoSnapshot(volume.into()))
}

pub(super) fn open_snapshot(
    volume: &str,
    mut skip: usize,
) -> Result<Option<Box<dyn Index>>, JobError> {
    let key = volume_key(volume)?;
    let store = match Store::open(key, false) {
        Ok(store) => store,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(job_io(error)),
    };
    let mut last_error = None;
    for path in store.snapshots().map_err(job_io)? {
        match snapshot::Snapshot::open(&path, true) {
            Ok(index) if skip == 0 => return Ok(Some(Box::new(index))),
            Ok(_) => skip -= 1,
            Err(error) => last_error = Some(error),
        }
    }
    last_error.map_or(Ok(None), |error| Err(job_io(error)))
}

pub(super) fn run_worker(args: &[String]) -> i32 {
    let [volume, backend, id] = args else {
        return 2;
    };
    let Ok(key) = volume_key(volume) else {
        return 2;
    };
    let Some(backend) = parse_backend(backend) else {
        return 2;
    };
    if !valid_id(id) {
        return 2;
    }
    let Ok(store) = Store::open(key, false) else {
        return 1;
    };
    let (mut state, _owner) = {
        let Ok(lock) = store.lock() else {
            return 1;
        };
        let Ok(Some(state)) = store.state::<State>() else {
            return 1;
        };
        if state.id != *id
            || state.pid != std::process::id()
            || creation_time(unsafe { GetCurrentProcess() }).ok() != Some(state.birth)
            || state.phase != Phase::Scanning
        {
            return 1;
        }
        // The PID and creation time remain the ownership record after releasing
        // the short acquisition lock. Other clients can start duplicate checks.
        (state, lock)
    };
    drop(_owner);
    let result = execute(&store, &format!("{key}:"), backend, &mut state);
    state.phase = match &result {
        Ok(()) => Phase::Done,
        Err(error) => Phase::Failed(error.to_string()),
    };
    if result.is_ok() {
        state.progress = Some(1.0);
    }
    let written = store.save_state(id, &state).is_ok();
    i32::from(result.is_err() || !written)
}

fn execute(store: &Store, volume: &str, backend: Backend, state: &mut State) -> io::Result<()> {
    let start = Instant::now();
    let mut last = start;
    let (obs, backend, _) = collect(volume, backend, |backend, entries, progress| {
        state.entries_seen = entries;
        state.progress = progress;
        let name = backend_name(backend);
        if state.backend.as_deref() != Some(name) || last.elapsed() >= Duration::from_millis(500) {
            last = Instant::now();
            state.backend = Some(name.into());
            state.elapsed_ms = start.elapsed().as_millis() as u64;
            let _ = store.save_state(&state.id, state);
        }
    })?;
    state.backend = Some(backend_name(backend).into());
    state.phase = Phase::Building;
    state.entries_seen = obs.entries.len() as u64;
    state.elapsed_ms = start.elapsed().as_millis() as u64;
    store.save_state(&state.id, state)?;
    let index = build(obs, volume, backend, &state.id, state.started_at)?;
    store.publish(&index, &state.id)?;
    state.elapsed_ms = start.elapsed().as_millis() as u64;
    Ok(())
}

fn collect(
    volume: &str,
    backend: Backend,
    mut progress: impl FnMut(Backend, u64, Option<f32>),
) -> io::Result<(Observations, Backend, Option<dir::Cost>)> {
    if backend != Backend::Dir {
        progress(Backend::Mft, 0, None);
        match mft::scan(volume, |entries, percent| {
            progress(Backend::Mft, entries, percent)
        }) {
            Ok(obs) => return Ok((obs, Backend::Mft, None)),
            Err(error) if backend == Backend::Mft => return Err(error),
            Err(_) => (),
        }
    }
    progress(Backend::Dir, 0, None);
    let (obs, cost) = dir::scan(volume, |entries, percent| {
        progress(Backend::Dir, entries, percent)
    })?;
    Ok((obs, Backend::Dir, Some(cost)))
}

fn build(
    obs: Observations,
    volume: &str,
    backend: Backend,
    id: &str,
    started_at: i64,
) -> io::Result<MemoryIndex> {
    let (volume_size, volume_free) = win::volume_usage(volume)?;
    let mut builder = IndexBuilder::new(Meta {
        snapshot_id: id.into(),
        volume: volume.into(),
        backend: backend_name(backend).into(),
        started_at,
        finished_at: now(),
        nodes: 0,
        volume_size,
        volume_free,
        gaps: obs.gaps,
    });
    for entry in obs.entries {
        builder.push(entry).map_err(io::Error::other)?;
    }
    builder.build().map_err(io::Error::other)
}

fn alive(pid: u32, birth: u64) -> bool {
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if handle.is_null() {
        return false;
    }
    let handle = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle) };
    let raw = handle.as_raw_handle();
    creation_time(raw).ok() == Some(birth) && unsafe { WaitForSingleObject(raw, 0) } == WAIT_TIMEOUT
}

fn creation_time(handle: HANDLE) -> io::Result<u64> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
}

fn backend_name(backend: Backend) -> &'static str {
    match backend {
        Backend::Auto => "auto",
        Backend::Mft => "mft",
        Backend::Dir => "dir",
    }
}

fn parse_backend(name: &str) -> Option<Backend> {
    match name {
        "auto" => Some(Backend::Auto),
        "mft" => Some(Backend::Mft),
        "dir" => Some(Backend::Dir),
        _ => None,
    }
}

fn time_since_epoch() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

fn now() -> i64 {
    time_since_epoch().as_secs() as i64
}

fn job_io(error: io::Error) -> JobError {
    JobError::Io(error.to_string())
}

fn volume_error(volume: &str, error: io::Error) -> JobError {
    match error.raw_os_error() {
        Some(5 | 1314) => JobError::NotElevated,
        Some(2 | 3 | 15 | 21) => JobError::VolumeNotFound(volume.into()),
        _ => job_io(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{flags, Kind};
    use std::fs;
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };

    #[test]
    fn validates_storage_keys() {
        for input in ["C", "c:", "C:/", "C:\\"] {
            assert_eq!(volume_key(input).unwrap(), 'C');
        }
        for input in [
            "E:",
            "../C",
            "C:\\Windows",
            "C::file",
            "\\\\?\\C:",
            "C:/../D",
        ] {
            assert!(matches!(
                volume_key(input),
                Err(JobError::VolumeNotFound(_))
            ));
        }
    }

    #[test]
    #[ignore = "performs one read-only scan of C: and publishes a snapshot"]
    fn scan_mft_c() {
        benchmark_volume(Backend::Mft);
    }

    #[test]
    #[ignore = "performs one read-only scan of C: and publishes a snapshot"]
    fn scan_dir_c() {
        benchmark_volume(Backend::Dir);
    }

    #[test]
    #[ignore = "profiles one read-only MFT scan of C:"]
    fn profile_mft_c() {
        profile_mft("C:");
    }

    #[test]
    #[ignore = "profiles one read-only MFT scan of D:"]
    fn profile_mft_d() {
        profile_mft("D:");
    }

    fn profile_mft(volume: &str) {
        let key = volume_key(volume).unwrap();
        let store = Store::open(key, true).unwrap();
        let _lock = store.lock().unwrap();
        assert!(store
            .state::<State>()
            .unwrap()
            .is_none_or(|state| !state.running()));
        let (size, free_before) = win::volume_usage(volume).unwrap();
        let started = time_since_epoch();
        let id = format!("{:032x}", started.as_nanos());
        let clock = Instant::now();
        let (obs, stats) = mft::scan_profiled(volume, |_, _| {}).unwrap();
        let built_at = Instant::now();
        let index = build(obs, volume, Backend::Mft, &id, started.as_secs() as i64).unwrap();
        let built = built_at.elapsed();
        let published_at = Instant::now();
        let snapshot = store.publish(&index, &id).unwrap();
        let published = published_at.elapsed();
        let elapsed = clock.elapsed();
        let read = stats.bulk_read + stats.auxiliary_read;
        let mft_bytes = stats.bulk_bytes;
        let auxiliary_bytes = stats.auxiliary_bytes;
        eprintln!(
            "{volume} total={elapsed:?} read={read:?} read_share={:.1}% bulk_read={:?} aux_read={:?} bytes={mft_bytes}/{auxiliary_bytes} decode={:?} assemble={:?} other={:?} build={built:?} publish={published:?}",
            100.0 * read.as_secs_f64() / elapsed.as_secs_f64(),
            stats.bulk_read, stats.auxiliary_read, stats.decode, stats.assemble, stats.other,
        );
        let used_before = size - free_before;
        let used_after = index.meta().volume_size - index.meta().volume_free;
        let allocated = index.stat(index.root()).allocated;
        eprintln!(
            "{volume} nodes={} allocated={allocated} gaps={} snapshot_bytes={} used_before={used_before} used_after={used_after} unobserved={} peak_ws={}",
            index.len(), index.meta().gaps.len(), fs::metadata(snapshot).unwrap().len(),
            i128::from(used_after) - i128::from(allocated), peak_working_set(),
        );
        for name in [
            "$MFT",
            "$MFTMirr",
            "$LogFile",
            "$Volume",
            "$AttrDef",
            "$Bitmap",
            "$Boot",
            "$BadClus",
            "$Secure",
            "$UpCase",
            "$Extend",
            "System Volume Information",
        ] {
            if let Some(id) = index.child(index.root(), name) {
                eprintln!("{volume} {name} allocated={}", index.stat(id).allocated);
            }
        }
        assert!(index.meta().gaps.iter().all(|gap| {
            !(gap.reason == "orphan"
                && (12..=15).any(|id| gap.path.ends_with(&format!("$MFT#{id}"))))
        }));
    }

    fn benchmark_volume(backend: Backend) {
        let store = Store::open('C', true).unwrap();
        let _lock = store.lock().unwrap();
        assert!(
            store
                .state::<State>()
                .unwrap()
                .is_none_or(|state| !state.running()),
            "C: scan already running"
        );
        let fixture = std::env::current_dir()
            .unwrap()
            .join("target")
            .join("tsa-w1-ads.bin");
        let ads = fixture.with_file_name("tsa-w1-ads.bin:fixture");
        let resident = fixture.with_file_name("tsa-w1-ads.bin:resident");
        let fixture_link = fixture.with_file_name("tsa-w1-ads-link.bin");
        if !fixture.exists() {
            fs::write(&fixture, vec![1u8; 8192]).unwrap();
            fs::write(&ads, vec![2u8; 8192]).unwrap();
            fs::hard_link(&fixture, &fixture_link).unwrap();
        }
        if !resident.exists() {
            fs::write(resident, [3u8; 53]).unwrap();
        }
        let id = format!("{:032x}", time_since_epoch().as_nanos());
        let clock = Instant::now();
        let (obs, _, cost) = collect("C:", backend, |_, _, _| {}).unwrap();
        let scanned = clock.elapsed();
        let index = build(obs, "C:", backend, &id, now() - scanned.as_secs() as i64).unwrap();
        let built = clock.elapsed();
        let path = store.publish(&index, &id).unwrap();
        let published = clock.elapsed();
        let root = index.stat(index.root());
        let size = fs::metadata(&path).unwrap().len();
        let usage = index.meta().volume_size - index.meta().volume_free;
        let ads_stat = index.stat(
            index
                .resolve(&fixture.to_string_lossy())
                .expect("ADS fixture missing"),
        );
        let mut gaps = std::collections::BTreeMap::<&str, usize>::new();
        for gap in &index.meta().gaps {
            *gaps.entry(&gap.reason).or_default() += 1;
        }
        eprintln!(
            "backend={backend:?} scan={scanned:?} build_total={built:?} published={published:?} peak_ws={} nodes={} snapshot_bytes={size} allocated={} volume_used={usage} unobserved={} gaps={gaps:?} ads={ads_stat:?} cost={cost:?}",
            peak_working_set(), index.len(), root.allocated, i128::from(usage) - i128::from(root.allocated)
        );
        assert_eq!(ads_stat.logical, 8192);
        assert_eq!(ads_stat.allocated, 16384);
        assert_eq!(ads_stat.links, 2);
        assert_eq!(index.same_file(ads_stat.id).len(), 2);
        for mode in ["map", "read"] {
            let mut results = Vec::new();
            for _ in 0..5 {
                let start = Instant::now();
                let result = Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--ignored",
                        "--exact",
                        "job::lifecycle::tests::snapshot_top_probe",
                        "--nocapture",
                    ])
                    .env("TSA_W1_SNAPSHOT_PATH", &path)
                    .env("TSA_W1_READ_MODE", mode)
                    .output()
                    .unwrap();
                assert!(
                    result.status.success(),
                    "{}",
                    String::from_utf8_lossy(&result.stderr)
                );
                results.push(start.elapsed().as_millis());
            }
            results.sort_unstable();
            eprintln!("fresh_process_{mode}_top_ms={results:?}");
        }
        for prior in store
            .snapshots()
            .unwrap()
            .into_iter()
            .filter(|prior| prior != &path)
        {
            let other = snapshot::Snapshot::open(&prior, true).unwrap();
            if other.meta().backend != index.meta().backend {
                compare_directories(&index, &other);
            }
        }
    }

    fn compare_directories(first: &dyn Index, second: &dyn Index) {
        let mut sample = Vec::new();
        let mut seen = 0;
        let mut random = 0x9e3779b97f4a7c15u64;
        for id in 0..first.len() {
            let stat = first.stat(id);
            if stat.kind != Kind::Dir || stat.parent.is_none() {
                continue;
            }
            let path = first.path(id);
            let Some(other_id) = second.resolve(&path) else {
                continue;
            };
            let other = second.stat(other_id);
            if other.kind != Kind::Dir {
                continue;
            }
            seen += 1;
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            let row = (
                path,
                stat.allocated,
                other.allocated,
                stat.flags,
                other.flags,
            );
            if sample.len() < 10 {
                sample.push(row);
            } else if random % seen < 10 {
                sample[(random % seen) as usize] = row;
            }
        }
        for (path, left, right, flags_a, flags_b) in sample {
            eprintln!(
                "directory={path:?} {}={left} {}={right} difference={} flags={flags_a}/{flags_b}",
                first.meta().backend,
                second.meta().backend,
                i128::from(left) - i128::from(right)
            );
        }
    }

    #[test]
    #[ignore = "subprocess timing probe for the backend benchmark"]
    fn snapshot_top_probe() {
        let Some(path) = std::env::var_os("TSA_W1_SNAPSHOT_PATH") else {
            return;
        };
        let mmap = std::env::var("TSA_W1_READ_MODE").is_ok_and(|mode| mode == "map");
        let index = snapshot::Snapshot::open(std::path::Path::new(&path), mmap).unwrap();
        let mut stats: Vec<_> = index
            .children(index.root())
            .iter()
            .map(|&id| index.stat(id))
            .collect();
        stats.sort_unstable_by_key(|stat| std::cmp::Reverse(stat.allocated));
        std::hint::black_box(
            stats
                .iter()
                .take(20)
                .map(|stat| {
                    (
                        index.name(stat.id),
                        stat.kind == Kind::Dir,
                        stat.flags & flags::INCOMPLETE != 0,
                    )
                })
                .collect::<Vec<_>>(),
        );
    }

    fn peak_working_set() -> usize {
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let mut info = PROCESS_MEMORY_COUNTERS {
            cb: size,
            ..Default::default()
        };
        if unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut info, size) } == 0 {
            return 0;
        }
        info.PeakWorkingSetSize
    }
}

use super::storage::{valid_id, volume_key, Store};
use super::worker_process;
use super::{
    full_check, retention, Backend, JobError, Phase, ScanMode, SnapshotInfo, Status, Ticket,
};
use crate::index::{
    raw, snapshot, IncrementalInfo, Index, IndexBuilder, MemoryIndex, Meta, UsnCheckpoint,
};
use crate::scan::{dir, mft, usn, windows as win, Observations};
use serde::{Deserialize, Serialize};
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::{FILETIME, HANDLE, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, WaitForSingleObject,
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
    #[serde(default)]
    volume_guid: String,
    pid: u32,
    birth: u64,
    #[serde(with = "DiskPhase")]
    phase: Phase,
    backend: Option<String>,
    started_at: i64,
    elapsed_ms: u64,
    entries_seen: u64,
    progress: Option<f32>,
    #[serde(default = "legacy_scan_mode")]
    mode: ScanMode,
    #[serde(default)]
    incremental_fallback: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    storage_warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open_seed_warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    full_check_warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    full_check_profile: Option<FullCheckProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    incremental_profile: Option<IncrementalProfile>,
}

#[derive(Serialize, Deserialize)]
struct IncrementalProfile {
    base_open_ms: u64,
    unpack_ms: u64,
    journal_ms: u64,
    resolve_ms: u64,
    assemble_ms: u64,
    build_ms: u64,
    #[serde(default)]
    compact_names_ms: u64,
    publish_ms: u64,
    slots_read: usize,
    #[serde(default)]
    parent_slots: usize,
    #[serde(default)]
    parent_lookup_us: u64,
    #[serde(default)]
    open_slots: usize,
    #[serde(default)]
    open_records: usize,
}

#[derive(Serialize, Deserialize)]
struct FullCheckProfile {
    journal_ms: u64,
    compare_ms: u64,
    unmatched_bytes: u64,
    unmatched_count: usize,
    learned_count: usize,
}

#[derive(Default)]
struct PublicationDetails {
    incremental_fallback: Option<String>,
    last_full_check_unmatched_bytes: Option<u64>,
}

fn legacy_scan_mode() -> ScanMode {
    ScanMode::Full
}

impl State {
    fn running(&self) -> bool {
        matches!(self.phase, Phase::Scanning | Phase::Building) && alive(self.pid, self.birth)
    }
}

pub(super) fn start(volume: &str, backend: Backend, mode: ScanMode) -> Result<Ticket, JobError> {
    let key = volume_key(volume)?;
    let volume = format!("{key}:");
    if scan_excluded(&volume).map_err(JobError::Io)? {
        return Err(JobError::VolumeExcluded(volume));
    }
    let volume_guid = win::volume_guid(&volume).map_err(|error| volume_error(&volume, error))?;
    let store = Store::open(key, true).map_err(job_io)?;
    let _lock = store.lock().map_err(job_io)?;
    let previous = store.state::<State>().map_err(job_io)?;
    if let Some(state) = previous
        .as_ref()
        .filter(|state| state.running() && same_guid(&state.volume_guid, &volume_guid))
    {
        return Ok(Ticket {
            scan_id: state.id.clone(),
            already_running: true,
        });
    }
    if backend == Backend::Mft {
        win::volume_handle(&volume).map_err(|error| volume_error(&volume, error))?;
    }
    if previous.as_ref().is_none_or(|state| !state.running()) {
        store.cleanup_interrupted();
    }

    let time = time_since_epoch();
    let id = format!("{:032x}", time.as_nanos());
    let choice = backend_name(backend);
    let child = worker_process::spawn(&volume, choice, &id).map_err(job_io)?;
    let result = (|| {
        let birth = creation_time(child.handle.as_raw_handle())?;
        store.save_state(
            &id,
            &State {
                id: id.clone(),
                volume_guid,
                pid: child.pid,
                birth,
                phase: Phase::Scanning,
                backend: (backend != Backend::Auto).then(|| choice.into()),
                started_at: time.as_secs() as i64,
                elapsed_ms: 0,
                entries_seen: 0,
                progress: None,
                mode,
                incremental_fallback: None,
                storage_warning: None,
                open_seed_warning: None,
                full_check_warning: None,
                full_check_profile: None,
                incremental_profile: None,
            },
        )
    })();
    if let Err(error) = result {
        child.terminate();
        return Err(job_io(error));
    }
    Ok(Ticket {
        scan_id: id,
        already_running: false,
    })
}

fn scan_excluded(volume: &str) -> Result<bool, String> {
    Ok(crate::drives::read_excluded()?
        .iter()
        .any(|excluded| excluded == volume))
}

pub(super) fn status(volume: &str) -> Result<Status, JobError> {
    let key = volume_key(volume)?;
    let volume = format!("{key}:");
    let volume_guid = win::volume_guid(&volume).map_err(|error| volume_error(&volume, error))?;
    status_for(volume, key, &volume_guid)
}

fn status_for(volume: String, key: char, volume_guid: &str) -> Result<Status, JobError> {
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
        base_full_snapshot_id: None,
        base_full_observed_at: None,
        chain_length: None,
        incremental_fallback: None,
        open_tracked: None,
        last_full_check_unmatched_bytes: None,
    };
    let store = match Store::open(key, false) {
        Ok(store) => store,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(result),
        Err(error) => return Err(job_io(error)),
    };
    let latest = store.latest_meta(volume_guid).map_err(job_io)?;
    if let Some(state) = store
        .state::<State>()
        .map_err(job_io)?
        .filter(|state| same_guid(&state.volume_guid, volume_guid))
    {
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
        result.incremental_fallback = state.incremental_fallback;
        if matches!(result.phase, Phase::Building | Phase::Scanning) {
            result.elapsed_ms = result
                .elapsed_ms
                .max((now() - result.started_at).max(0) as u64 * 1000);
        }
    }
    if let Some(meta) = latest {
        result.open_tracked = meta.open_tracked;
        result.last_full_check_unmatched_bytes = meta.last_full_check_unmatched_bytes;
        result.chain_length = Some(chain_length(&meta));
        if let Some((id, at)) = base_full(&meta) {
            result.base_full_snapshot_id = Some(id.to_owned());
            result.base_full_observed_at = Some(at);
        }
        if result
            .scan_id
            .as_ref()
            .is_none_or(|id| id == &meta.snapshot_id)
            && result.incremental_fallback.is_none()
        {
            result.incremental_fallback = meta.incremental_fallback;
        }
        result.latest_snapshot_id = Some(meta.snapshot_id);
        result.latest_snapshot_at = Some(meta.finished_at);
    }
    Ok(result)
}

pub(super) fn open_latest(volume: &str) -> Result<Box<dyn Index>, JobError> {
    open_snapshot(volume, 0)?.ok_or_else(|| JobError::NoSnapshot(volume.into()))
}

pub(super) fn snapshots(volume: &str) -> Result<Vec<SnapshotInfo>, JobError> {
    let key = volume_key(volume)?;
    let volume = format!("{key}:");
    let guid = win::volume_guid(&volume).map_err(|error| volume_error(&volume, error))?;
    let store = match Store::open(key, false) {
        Ok(store) => store,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(job_io(error)),
    };
    let mut entries: Vec<_> = store
        .catalog(&guid)
        .map_err(job_io)?
        .into_iter()
        .map(|(_, info)| info)
        .collect();
    retention::assign_roles(&mut entries);
    Ok(entries)
}

pub(super) fn open(volume: &str, id: &str) -> Result<Box<dyn Index>, JobError> {
    let key = volume_key(volume)?;
    let volume = format!("{key}:");
    let guid = win::volume_guid(&volume).map_err(|error| volume_error(&volume, error))?;
    let store = match Store::open(key, false) {
        Ok(store) => store,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(JobError::NoSnapshot(volume))
        }
        Err(error) => return Err(job_io(error)),
    };
    open_id(&store, &volume, &guid, id)
}

fn open_id(store: &Store, volume: &str, guid: &str, id: &str) -> Result<Box<dyn Index>, JobError> {
    if !valid_id(id) {
        return Err(JobError::NoSnapshot(volume.into()));
    }
    let (path, _) = store
        .catalog(guid)
        .map_err(job_io)?
        .into_iter()
        .find(|(_, info)| info.id == id)
        .ok_or_else(|| JobError::NoSnapshot(volume.into()))?;
    let marker = store.marker(&path);
    let opened = snapshot::Snapshot::open_for_query(&path, marker.as_ref()).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            JobError::NoSnapshot(volume.into())
        } else {
            job_io(error)
        }
    })?;
    if opened.meta().snapshot_id != id || !same_guid(&opened.meta().volume_guid, guid) {
        return Err(JobError::NoSnapshot(volume.into()));
    }
    Ok(Box::new(opened))
}

pub(super) fn open_snapshot(volume: &str, skip: usize) -> Result<Option<Box<dyn Index>>, JobError> {
    let key = volume_key(volume)?;
    let volume = format!("{key}:");
    let volume_guid = win::volume_guid(&volume).map_err(|error| volume_error(&volume, error))?;
    let store = match Store::open(key, false) {
        Ok(store) => store,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(job_io(error)),
    };
    select_snapshot(&store, &volume, &volume_guid, skip)
}

fn select_snapshot(
    store: &Store,
    volume: &str,
    volume_guid: &str,
    mut skip: usize,
) -> Result<Option<Box<dyn Index>>, JobError> {
    let mut last_error = None;
    let mut matching = false;
    let mut different = false;
    for path in store.snapshots().map_err(job_io)? {
        match snapshot::read_meta(&path) {
            Ok(meta) if same_guid(&meta.volume_guid, volume_guid) => matching = true,
            Ok(_) => {
                different = true;
                continue;
            }
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        }
        let marker = store.marker(&path);
        match snapshot::Snapshot::open_for_query(&path, marker.as_ref()) {
            Ok(index) if skip == 0 => return Ok(Some(Box::new(index))),
            Ok(_) => skip -= 1,
            Err(error) => last_error = Some(error),
        }
    }
    if different && !matching && last_error.is_none() {
        return Err(JobError::NoSnapshot(volume.into()));
    }
    last_error.map_or(Ok(None), |error| Err(job_io(error)))
}

fn same_guid(left: &str, right: &str) -> bool {
    !left.is_empty() && left.eq_ignore_ascii_case(right)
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
    let written = save_current(&store, &state).is_ok();
    i32::from(result.is_err() || !written)
}

fn execute(store: &Store, volume: &str, backend: Backend, state: &mut State) -> io::Result<()> {
    if scan_excluded(volume).map_err(io::Error::other)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{volume} is excluded from scanning"),
        ));
    }
    check_volume(volume, &state.volume_guid)?;
    let start = Instant::now();
    let mut last = start;
    let incremental = if state.mode == ScanMode::Incremental {
        match try_incremental(store, volume, &state.volume_guid, backend) {
            Ok((observations, profile)) => {
                state.incremental_profile = Some(profile);
                Some(observations)
            }
            Err(reason) => {
                state.incremental_fallback = Some(reason);
                save_current(store, state)?;
                None
            }
        }
    } else {
        None
    };
    let (mut obs, backend) = if let Some(observations) = incremental {
        (observations, Backend::Mft)
    } else {
        let (obs, backend, _) = collect(volume, backend, |backend, entries, progress| {
            state.entries_seen = entries;
            state.progress = progress;
            let name = backend_name(backend);
            if state.backend.as_deref() != Some(name)
                || last.elapsed() >= Duration::from_millis(500)
            {
                last = Instant::now();
                state.backend = Some(name.into());
                state.elapsed_ms = start.elapsed().as_millis() as u64;
                let _ = save_current(store, state);
            }
        })?;
        (obs, backend)
    };
    state.backend = Some(backend_name(backend).into());
    state.phase = Phase::Building;
    state.entries_seen = obs.entries.len() as u64;
    state.elapsed_ms = start.elapsed().as_millis() as u64;
    save_current(store, state)?;
    check_volume(volume, &state.volume_guid)?;
    let build_start = Instant::now();
    let mut raw = obs.raw.take();
    let mut details = PublicationDetails {
        incremental_fallback: state.incremental_fallback.clone(),
        last_full_check_unmatched_bytes: store
            .latest_meta(&state.volume_guid)
            .ok()
            .flatten()
            .and_then(|meta| meta.last_full_check_unmatched_bytes),
    };
    if let (Some(raw), Some(checkpoint), None) = (&mut raw, &obs.usn, &obs.incremental) {
        refresh_full_tracking(store, volume, state, raw, checkpoint);
        if let Some(check) = &state.full_check_profile {
            details.last_full_check_unmatched_bytes = Some(check.unmatched_bytes);
        }
    }
    let mut index = build_index(
        obs,
        volume,
        &state.volume_guid,
        backend,
        &state.id,
        state.started_at,
        raw.as_ref(),
        details,
    )?;
    if let Some(profile) = &mut state.incremental_profile {
        profile.build_ms = ms(build_start.elapsed());
    }
    let compact_start = Instant::now();
    index.compact_names();
    if let Some(profile) = &mut state.incremental_profile {
        profile.compact_names_ms = ms(compact_start.elapsed());
    }
    let publish_start = Instant::now();
    let staged = store.stage_snapshot(&index, &state.id, raw.as_ref())?;
    let commit = (|| {
        let _lock = store.lock()?;
        check_current(store, state)?;
        check_volume(volume, &state.volume_guid)?;
        store.commit_snapshot(&staged, &state.id)
    })();
    let (_, warning) = match commit {
        Ok(publication) => publication,
        Err(error) => {
            store.discard_staged(staged);
            return Err(error);
        }
    };
    state.storage_warning = warning;
    if let Some(profile) = &mut state.incremental_profile {
        profile.publish_ms = ms(publish_start.elapsed());
    }
    state.elapsed_ms = start.elapsed().as_millis() as u64;
    Ok(())
}

fn refresh_full_tracking(
    store: &Store,
    volume: &str,
    state: &mut State,
    raw: &mut raw::Image,
    checkpoint: &UsnCheckpoint,
) {
    let handle = match win::volume_handle(volume) {
        Ok(handle) => handle,
        Err(error) => {
            state.open_seed_warning = Some(error.to_string());
            return;
        }
    };
    // The snapshot checkpoint marks the start of the full scan. Bound the
    // comparison by the journal position at the end of its observations.
    let end = usn::checkpoint(&handle);
    let baseline = store.incremental_base(&state.volume_guid).ok().flatten();
    let previous = baseline.as_ref().and_then(|(index, file)| {
        Some((
            index,
            file.as_ref()?.view().ok()?,
            index.meta().usn.as_ref()?,
        ))
    });
    let previous_open = previous
        .as_ref()
        .and_then(|(_, view, checkpoint)| Some((*checkpoint, view.open_records?)));
    match usn::seed_open_records(&handle, checkpoint, previous_open) {
        Ok(records) => raw.open_records = Some(records),
        Err(reason) => state.open_seed_warning = Some(reason),
    }
    let Some((index, before, start)) = previous else {
        return;
    };
    if index.meta().incremental.is_none()
        || index.meta().backend != "mft"
        || !index.meta().stable_file_ids
        || !index.meta().gaps.is_empty()
    {
        return;
    }
    let journal_start = Instant::now();
    let references = end.and_then(|end| usn::references_between(&handle, start, &end));
    let (files, parents) = match references {
        Ok(references) => references,
        Err(reason) => {
            state.full_check_warning = Some(reason);
            return;
        }
    };
    let journal_ms = ms(journal_start.elapsed());
    let compare_start = Instant::now();
    let metadata = metadata_file_ids(index, volume).into_iter().collect();
    let check = full_check::compare(&before, &raw.view(), &files, &parents, &metadata);
    let mut learned_count = 0;
    if let Some(mut open) = raw.open_records.take() {
        let before = open.len();
        if let Some(records) = check.records {
            open.extend(records);
            open.sort_unstable();
            open.dedup();
            if open.len() <= usn::MAX_OPEN_RECORD_STATE {
                learned_count = open.len() - before;
                raw.open_records = Some(open);
            }
        }
        if raw.open_records.is_none() {
            state.open_seed_warning = Some("too_many_open_records".into());
        }
    }
    state.full_check_profile = Some(FullCheckProfile {
        journal_ms,
        compare_ms: ms(compare_start.elapsed()),
        unmatched_bytes: check.unmatched_bytes,
        unmatched_count: check.unmatched_count,
        learned_count,
    });
}

// C: sampled lookups took about 0.34 s for 2048 records and 0.64 s for 4096.
const INCREMENTAL_RECORD_LIMIT: usize = 2048;
const MAX_INCREMENTAL_CHAIN: u32 = 20;
const MAX_FULL_SCAN_AGE: i64 = 24 * 60 * 60;

fn chain_length(meta: &Meta) -> u32 {
    meta.incremental
        .as_ref()
        .map_or(0, |info| info.chain_length)
}

fn base_full(meta: &Meta) -> Option<(&str, i64)> {
    match &meta.incremental {
        None => Some((&meta.snapshot_id, meta.finished_at)),
        Some(info) if !info.base_full_snapshot_id.is_empty() && info.base_full_observed_at != 0 => {
            Some((&info.base_full_snapshot_id, info.base_full_observed_at))
        }
        Some(_) => None,
    }
}

fn incremental_lineage(meta: &Meta, at: i64) -> Result<IncrementalInfo, &'static str> {
    let chain = chain_length(meta);
    if chain >= MAX_INCREMENTAL_CHAIN {
        return Err("chain_limit");
    }
    let (id, observed_at) = base_full(meta).ok_or("base_full_snapshot_unknown")?;
    if !(0..MAX_FULL_SCAN_AGE).contains(&at.saturating_sub(observed_at)) {
        return Err("full_scan_age");
    }
    Ok(IncrementalInfo {
        base_snapshot_id: meta.snapshot_id.clone(),
        base_full_snapshot_id: id.to_owned(),
        base_full_observed_at: observed_at,
        changed_records: 0,
        chain_length: chain + 1,
    })
}

fn try_incremental(
    store: &Store,
    volume: &str,
    guid: &str,
    backend: Backend,
) -> Result<(Observations, IncrementalProfile), String> {
    if backend == Backend::Dir {
        return Err("backend_not_mft".into());
    }
    let base_open = Instant::now();
    let (baseline, raw) = store
        .incremental_base(guid)
        .map_err(|error| format!("incremental_baseline_open_failed: {error}"))?
        .ok_or("incremental_baseline_missing")?;
    let meta = baseline.meta();
    if !same_guid(&meta.volume_guid, guid)
        || meta.backend != "mft"
        || !meta.stable_file_ids
        || !meta.gaps.is_empty()
    {
        return Err("incremental_baseline_incomplete".into());
    }
    let image = match &raw {
        Some(image) => image.view().map(Some),
        None => baseline.embedded_raw(),
    }
    .map_err(|error| format!("incremental_baseline_invalid: {error}"))?
    .ok_or("incremental_baseline_format_unsupported")?;
    let checkpoint = meta.usn.as_ref().ok_or("incremental_checkpoint_missing")?;
    let mut lineage = incremental_lineage(meta, now())?;
    // NTFS internal allocations can change without a normal file
    // notification. This includes the journal's own sparse data stream.
    let metadata_refs = metadata_file_ids(&baseline, volume);
    let base_open_ms = ms(base_open.elapsed());
    let (mut observations, changed_records, stages) = mft::incremental(
        volume,
        checkpoint,
        &image,
        &metadata_refs,
        INCREMENTAL_RECORD_LIMIT,
    )?;
    lineage.changed_records = changed_records;
    observations.incremental = Some(lineage);
    let profile = IncrementalProfile {
        base_open_ms,
        unpack_ms: ms(stages.unpack),
        journal_ms: ms(stages.journal),
        resolve_ms: ms(stages.resolve),
        assemble_ms: ms(stages.assemble),
        build_ms: 0,
        compact_names_ms: 0,
        publish_ms: 0,
        slots_read: stages.slots_read,
        parent_slots: stages.parent_slots,
        parent_lookup_us: stages.parent_lookup_us,
        open_slots: stages.open_slots,
        open_records: stages.open_records,
    };
    Ok((observations, profile))
}

fn metadata_file_ids(index: &dyn Index, volume: &str) -> Vec<u64> {
    let mut pending: Vec<_> = index
        .resolve(&format!("{volume}\\$Extend"))
        .into_iter()
        .collect();
    let mut ids = Vec::new();
    while let Some(id) = pending.pop() {
        ids.push(index.stat(id).file_id);
        pending.extend_from_slice(index.children(id));
    }
    ids
}

fn ms(value: Duration) -> u64 {
    value.as_millis() as u64
}

fn check_volume(volume: &str, expected: &str) -> io::Result<()> {
    if same_guid(&win::volume_guid(volume)?, expected) {
        return Ok(());
    }
    Err(io::Error::other("mounted volume changed during scan"))
}

fn check_current(store: &Store, state: &State) -> io::Result<()> {
    if store.state::<State>()?.is_some_and(|current| {
        current.id == state.id
            && current.pid == state.pid
            && current.birth == state.birth
            && same_guid(&current.volume_guid, &state.volume_guid)
    }) {
        return Ok(());
    }
    Err(io::Error::other("scan worker no longer owns this volume"))
}

fn save_current(store: &Store, state: &State) -> io::Result<()> {
    let _lock = store.lock()?;
    check_current(store, state)?;
    store.save_state(&state.id, state)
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

#[cfg(test)]
fn build(
    obs: Observations,
    volume: &str,
    volume_guid: &str,
    backend: Backend,
    id: &str,
    started_at: i64,
) -> io::Result<MemoryIndex> {
    build_index(
        obs,
        volume,
        volume_guid,
        backend,
        id,
        started_at,
        None,
        PublicationDetails::default(),
    )
}

fn build_index(
    obs: Observations,
    volume: &str,
    volume_guid: &str,
    backend: Backend,
    id: &str,
    started_at: i64,
    raw: Option<&crate::index::raw::Image>,
    details: PublicationDetails,
) -> io::Result<MemoryIndex> {
    let (volume_size, volume_free) = win::volume_usage(volume)?;
    let mut builder = IndexBuilder::new(Meta {
        snapshot_id: id.into(),
        volume: volume.into(),
        volume_guid: volume_guid.into(),
        backend: backend_name(backend).into(),
        stable_file_ids: obs.stable_file_ids,
        started_at,
        finished_at: now(),
        nodes: 0,
        volume_size,
        volume_free,
        accounting: obs.accounting,
        usn: obs.usn,
        incremental: obs.incremental,
        incremental_fallback: details.incremental_fallback,
        open_tracked: raw
            .and_then(|raw| raw.open_records.as_ref())
            .map(|open| open.len() as u64),
        last_full_check_unmatched_bytes: details.last_full_check_unmatched_bytes,
        gaps: obs.gaps,
    });
    builder.reserve(obs.entries.len(), raw.map_or(0, |image| image.text.len()));
    for entry in obs.entries {
        builder.push(entry).map_err(io::Error::other)?;
    }
    if let Some(image) = raw {
        builder.build_from_mft(image.slots)
    } else {
        builder.build()
    }
    .map_err(io::Error::other)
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
#[path = "../../tests/fixtures/vhdx_guard.rs"]
mod vhdx_guard;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{flags, Kind, NodeId};
    use std::fs;
    use std::process::Command;
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };

    #[test]
    fn validates_storage_keys() {
        for input in ["C", "c:", "C:/", "C:\\"] {
            assert_eq!(volume_key(input).unwrap(), 'C');
        }
        for input in ["../C", "C:\\Windows", "C::file", "\\\\?\\C:", "C:/../D"] {
            assert!(matches!(
                volume_key(input),
                Err(JobError::VolumeNotFound(_))
            ));
        }
    }

    #[test]
    fn full_policy_uses_completed_chain_length_and_original_full_observation_time() {
        assert_eq!(ScanMode::default(), ScanMode::Incremental);
        let observed = 1234;
        let baseline_id = format!("{:032x}", 100);
        let full = fixture_index(&baseline_id, VOLUME_A, observed)
            .meta()
            .clone();
        let mut latest = full.clone();
        for chain in 1..=MAX_INCREMENTAL_CHAIN {
            let snapshot_id = format!("{:032x}", 100 + chain);
            let at = observed + i64::from(chain);
            let info = incremental_lineage(&latest, at).unwrap();
            assert_eq!(info.chain_length, chain);
            assert_eq!(info.base_snapshot_id, latest.snapshot_id);
            assert_eq!(info.base_full_snapshot_id, baseline_id);
            assert_eq!(info.base_full_observed_at, observed);
            latest.snapshot_id = snapshot_id;
            latest.finished_at = at;
            latest.incremental = Some(info);
        }
        assert_eq!(
            incremental_lineage(&latest, observed + 60),
            Err("chain_limit")
        );
        assert!(incremental_lineage(&full, observed + MAX_FULL_SCAN_AGE - 1).is_ok());
        assert_eq!(
            incremental_lineage(&full, observed + MAX_FULL_SCAN_AGE),
            Err("full_scan_age")
        );
        let mut recent = full.clone();
        recent.finished_at = observed + MAX_FULL_SCAN_AGE - 1;
        recent.incremental = Some(incremental_lineage(&full, recent.finished_at).unwrap());
        assert_eq!(
            incremental_lineage(&recent, recent.finished_at + 1),
            Err("full_scan_age")
        );
        assert_eq!(
            incremental_lineage(&full, observed - 1),
            Err("full_scan_age")
        );

        latest.incremental = Some(
            serde_json::from_str(
                r#"{"base_snapshot_id":"old","changed_records":7,"chain_length":2}"#,
            )
            .unwrap(),
        );
        assert_eq!(
            incremental_lineage(&latest, observed + 60),
            Err("base_full_snapshot_unknown")
        );
    }

    const VOLUME_A: &str = r"\\?\Volume{11111111-1111-1111-1111-111111111111}\";
    const VOLUME_B: &str = r"\\?\Volume{22222222-2222-2222-2222-222222222222}\";

    fn fixture_index(id: &str, guid: &str, clock: i64) -> MemoryIndex {
        use crate::index::Entry;
        let mut builder = IndexBuilder::new(Meta {
            snapshot_id: id.into(),
            volume: "D:".into(),
            volume_guid: guid.into(),
            backend: "mft".into(),
            stable_file_ids: true,
            started_at: clock,
            finished_at: clock,
            nodes: 0,
            volume_size: 1024,
            volume_free: 512,
            accounting: Some(crate::index::Accounting {
                physical_used_bytes: 768,
                reserved_free_bytes: 128,
                non_data_metadata_bytes: 256,
                observed_at: 2,
            }),
            usn: None,
            incremental: None,
            incremental_fallback: None,
            open_tracked: None,
            last_full_check_unmatched_bytes: None,
            gaps: Vec::new(),
        });
        for (parent, name, kind, size) in [
            (None, "D:", Kind::Dir, 0),
            (Some(0), "a.bin", Kind::File, 256),
            (Some(0), "b.bin", Kind::File, 256),
        ] {
            builder
                .push(Entry {
                    parent,
                    name: name.into(),
                    kind,
                    flags: 0,
                    logical: size,
                    allocated: size,
                    created: 0,
                    modified: 0,
                    file_id: if name == "b.bin" { 2 } else { 1 },
                    links: 1,
                })
                .unwrap();
        }
        builder.build().unwrap()
    }

    #[test]
    fn optional_accounting_round_trips_snapshot() {
        let store = Store::test_store().unwrap();
        let id = format!("{:032x}", 1);
        let index = fixture_index(&id, VOLUME_A, 1);
        let path = store.publish(&index, &id).unwrap();
        assert_eq!(
            crate::index::snapshot::read_meta(&path).unwrap().accounting,
            index.meta().accounting
        );
        let latest = select_snapshot(&store, "D:", VOLUME_A, 0).unwrap().unwrap();
        assert_eq!(latest.meta().accounting, index.meta().accounting);
    }

    #[test]
    fn mapped_query_survives_publication_and_retention_retries_after_unmap() {
        let store = Store::test_store().unwrap();
        let publish = |number, clock| {
            let id = format!("{number:032x}");
            let index = fixture_index(&id, VOLUME_A, clock);
            let staged = store.stage_snapshot(&index, &id, None).unwrap();
            let _lock = store.lock().unwrap();
            let (path, warning) = store.commit_snapshot(&staged, &id).unwrap();
            assert!(warning.is_none(), "{warning:?}");
            (id, path)
        };
        let (old_id, old_path) = publish(1, 1);
        let old_marker = old_path.with_extension("verified");
        let open_latest = || select_snapshot(&store, "D:", VOLUME_A, 0).unwrap().unwrap();

        std::thread::scope(|threads| {
            let (opened, ready) = std::sync::mpsc::channel();
            let (published, resume) = std::sync::mpsc::channel();
            let old_id = &old_id;
            let reader = threads.spawn(move || {
                let index = open_latest();
                opened.send(()).unwrap();
                resume.recv().unwrap();
                let children = index.children(index.root());
                assert_eq!(children.len(), 2);
                assert_eq!(index.stat(index.root()).allocated, 512);
                assert_eq!(&index.meta().snapshot_id, old_id);
            });
            ready.recv().unwrap();
            publish(2, 2);
            let (latest_id, _) = publish(3, 40 * 3600);
            assert!(
                old_path.try_exists().unwrap(),
                "mapped body reclaimed early"
            );
            assert!(old_marker.try_exists().unwrap());
            assert_eq!(open_latest().meta().snapshot_id, latest_id);
            published.send(()).unwrap();
            reader.join().unwrap();
        });

        let (latest_id, _) = publish(4, 40 * 3600 + 1);
        assert_eq!(open_latest().meta().snapshot_id, latest_id);
        assert!(!old_path.try_exists().unwrap());
        assert!(!old_marker.try_exists().unwrap());
    }

    #[test]
    fn stopping_before_rename_preserves_the_published_usn_checkpoint() {
        use crate::index::{raw, Entry, UsnCheckpoint};

        let store = Store::test_store().unwrap();
        let _lock = store.lock().unwrap();
        let make_index = |id: &str, next_usn| {
            let mut builder = IndexBuilder::new(Meta {
                snapshot_id: id.into(),
                volume: "D:".into(),
                volume_guid: VOLUME_A.into(),
                backend: "mft".into(),
                stable_file_ids: true,
                started_at: 1,
                finished_at: 2,
                nodes: 0,
                volume_size: 2048,
                volume_free: 1024,
                accounting: None,
                gaps: Vec::new(),
                usn: Some(UsnCheckpoint {
                    journal_id: 7,
                    next_usn,
                }),
                incremental: None,
                incremental_fallback: None,
                open_tracked: None,
                last_full_check_unmatched_bytes: None,
            });
            builder
                .push(Entry {
                    parent: None,
                    name: "D:".into(),
                    kind: Kind::Dir,
                    flags: 0,
                    logical: 0,
                    allocated: 0,
                    created: 0,
                    modified: 0,
                    file_id: 5,
                    links: 1,
                })
                .unwrap();
            builder.build().unwrap()
        };
        let raw = raw::Image {
            full_started_at: 1,
            slots: 6,
            records: vec![raw::Record {
                reference: 5,
                logical: 0,
                allocated: 0,
                metadata_clusters: 0,
                created: 0,
                modified: 0,
                first_name: 0,
                names: 0,
                first_extension: 0,
                extensions: 0,
                flags: 0,
                links: 1,
                kind: 1,
                reserved: 0,
            }],
            names: Vec::new(),
            extensions: Vec::new(),
            text: String::new(),
            open_records: Some(vec![5]),
        };
        let prior_id = format!("{:032x}", 1);
        let next_id = format!("{:032x}", 2);
        let prior = store
            .stage_snapshot(&make_index(&prior_id, 100), &prior_id, Some(&raw))
            .unwrap();
        let (prior_path, warning) = store.commit_snapshot(&prior, &prior_id).unwrap();
        assert!(warning.is_none());
        drop(prior);
        let prior_bytes = fs::read(&prior_path).unwrap();
        let unpublished = store
            .stage_snapshot(&make_index(&next_id, 200), &next_id, Some(&raw))
            .unwrap();
        drop(unpublished);

        let (reopened, raw_file) = store.incremental_base(VOLUME_A).unwrap().unwrap();
        assert_eq!(reopened.meta().snapshot_id, prior_id);
        assert_eq!(reopened.meta().usn.as_ref().unwrap().next_usn, 100);
        assert!(reopened.embedded_raw().unwrap().is_none());
        let raw_file = raw_file.unwrap();
        let view = raw_file.view().unwrap();
        assert_eq!(view.records[0].reference, 5);
        assert_eq!(view.open_records, Some([5u64].as_slice()));
        drop(raw_file);
        assert_eq!(fs::read(&prior_path).unwrap(), prior_bytes);
        assert_eq!(store.snapshots().unwrap(), vec![prior_path.clone()]);
        // Simulate a worker dying after moving the new raw file into place.
        let uncommitted_raw = store.test_path().join(format!("{:020}-{next_id}.raw", 2));
        fs::rename(
            store.test_path().join(format!("{next_id}.raw.tmp")),
            &uncommitted_raw,
        )
        .unwrap();
        let orphan_marker = uncommitted_raw.with_extension("verified");
        fs::write(&orphan_marker, b"").unwrap();
        store.cleanup_interrupted();
        assert!(!uncommitted_raw.exists());
        assert!(!orphan_marker.exists());
        assert!(!store
            .test_path()
            .join(format!("{next_id}.snapshot.tmp"))
            .exists());
        assert!(prior_path.with_extension("raw").exists());
        let next = store
            .stage_snapshot(&make_index(&next_id, 200), &next_id, Some(&raw))
            .unwrap();
        let (next_path, warning) = store.commit_snapshot(&next, &next_id).unwrap();
        assert!(warning.is_none());
        assert!(!prior_path.with_extension("raw").exists());
        assert!(prior_path.with_extension("verified").exists());
        let previous = store.marker(&prior_path);
        assert!(snapshot::Snapshot::open_verified(&prior_path, true, previous.as_ref()).is_ok());
        assert!(next_path.with_extension("raw").exists());
        fs::write(next_path.with_extension("raw"), b"invalid").unwrap();
        assert!(store.incremental_base(VOLUME_A).is_err());
        assert_eq!(
            store.latest_meta(VOLUME_A).unwrap().unwrap().snapshot_id,
            next_id
        );
    }

    #[test]
    #[ignore = "kills a worker with a staged real T: snapshot before the publication rename"]
    fn vhdx_interruption_before_snapshot_rename() {
        use std::io::{BufRead, Read, Write};
        use std::process::{Command, Stdio};

        const TEST: &str = "job::lifecycle::tests::vhdx_interruption_before_snapshot_rename";
        const CHILD: &str = "TSA_W1_VHDX_STAGE_CHILD";
        const READY: &str = "TSA_W1_VHDX_STAGE_READY";
        if !vhdx_guard::verify_test_volume() {
            eprintln!("attach target/testvol/tsa.vhdx as T: (TSATEST) to run this test");
            return;
        }
        let guid = win::volume_guid("T:").unwrap();
        let stage = |store: &Store, id: &str| {
            let mut observations = mft::scan("T:", |_, _| {}).unwrap();
            assert!(observations.gaps.is_empty());
            let raw = observations.raw.take().unwrap();
            let index = build_index(
                observations,
                "T:",
                &guid,
                Backend::Mft,
                id,
                now(),
                Some(&raw),
                PublicationDetails::default(),
            )
            .unwrap();
            assert!(
                index.meta().usn.is_some(),
                "enable the journal using the T: integration test first"
            );
            store.stage_snapshot(&index, id, Some(&raw)).unwrap()
        };
        if let Ok(child) = std::env::var(CHILD) {
            let (folder, id) = child.split_once('|').unwrap();
            assert!(folder.starts_with("tsa-test-") && valid_id(id));
            let store = Store::test_folder(folder).unwrap();
            let _staged = stage(&store, id);
            println!("{READY}");
            io::stdout().flush().unwrap();
            let _ = io::stdin().read_exact(&mut [0]);
            return;
        }

        let store = Store::test_store().unwrap();
        let prior_id = format!("{:032x}", time_since_epoch().as_nanos());
        let prior = stage(&store, &prior_id);
        let prior_path = {
            let _lock = store.lock().unwrap();
            store.commit_snapshot(&prior, &prior_id).unwrap().0
        };
        drop(prior);
        let (before, _) = store.incremental_base(&guid).unwrap().unwrap();
        let checkpoint = before.meta().usn.clone().unwrap();
        drop(before);

        let id = format!("{:032x}", time_since_epoch().as_nanos());
        let marker = std::path::Path::new(r"T:\").join(format!("tsa-interruption-{id}"));
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker)
            .unwrap()
            .write_all(b"staging a new snapshot must not replace the old checkpoint")
            .unwrap();
        let folder = store.test_path().file_name().unwrap().to_str().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--ignored", "--nocapture"])
            .env(CHILD, format!("{folder}|{id}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = child.stdout.take().unwrap();
        let (send, ready) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in io::BufReader::new(output).lines().map_while(Result::ok) {
                if line.contains(READY) {
                    let _ = send.send(());
                }
            }
        });
        let readiness = ready.recv_timeout(Duration::from_secs(30));
        let killed = child.kill();
        let exit = child.wait().unwrap();
        reader.join().unwrap();
        fs::remove_file(marker).unwrap();
        readiness.expect("T: child never reached the pre-publication boundary");
        killed.unwrap();
        assert!(!exit.success());

        let temp = store.test_path().join(format!("{id}.snapshot.tmp"));
        let staged = snapshot::read_meta(&temp).unwrap();
        assert!(staged.usn.as_ref().unwrap().next_usn > checkpoint.next_usn);
        let (after, raw) = store.incremental_base(&guid).unwrap().unwrap();
        assert_eq!(after.meta().snapshot_id, prior_id);
        assert_eq!(after.meta().usn.as_ref(), Some(&checkpoint));
        assert!(raw.is_some());
        assert_eq!(store.snapshots().unwrap(), [prior_path]);
        let _lock = store.lock().unwrap();
        store.cleanup_interrupted();
        assert!(!temp.exists());
        assert!(!store.test_path().join(format!("{id}.raw.tmp")).exists());
        eprintln!("PASS real T: process interruption before publication");
    }

    #[test]
    fn publication_compacts_v3_history_and_prunes_v2_with_its_marker() {
        let store = Store::test_store().unwrap();
        let _lock = store.lock().unwrap();
        let raw = crate::index::raw::Image {
            full_started_at: 1,
            slots: 6,
            records: Vec::new(),
            names: Vec::new(),
            extensions: Vec::new(),
            text: "old raw".repeat(1024),
            open_records: None,
        };
        let publish = |number, observed_at| {
            let id = format!("{number:032x}");
            store
                .publish(&fixture_index(&id, VOLUME_A, observed_at), &id)
                .unwrap()
        };
        let old = publish(1, 1);
        let recent = publish(2, 2);
        let convert = |path: &std::path::Path, image| {
            let temp = path.with_extension("fixture");
            snapshot::write_legacy_for_test(path, &temp, image).unwrap();
            fs::rename(temp, path).unwrap();
        };
        convert(&old, None);
        convert(&recent, Some(&raw));
        assert!(snapshot::has_embedded_raw(&recent).unwrap());
        let legacy_size = fs::metadata(&recent).unwrap().len();

        publish(3, 3);
        let original = snapshot::Snapshot::open(&recent, true).unwrap();
        assert!(!snapshot::has_embedded_raw(&recent).unwrap());
        assert!(fs::metadata(&recent).unwrap().len() + 7_000 < legacy_size);
        assert_eq!(original.children(original.root()).len(), 2);
        assert!(store.marker(&recent).is_some());
        assert!(snapshot::Snapshot::open(&old, true).is_ok());
        let old_marker = old.with_extension("verified");
        assert!(old_marker.exists());
        // The daily candidate initially retains the oldest snapshot. Make it
        // too old for that role before checking snapshot and marker removal.
        publish(4, 40 * 3600);
        assert!(!old.exists());
        assert!(!old_marker.exists());
        assert!(fs::read_dir(store.test_path())
            .unwrap()
            .flatten()
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("retention-")
            }));
    }

    #[test]
    fn blocking_retention_cleanup_keeps_the_new_publication_and_returns_a_warning() {
        let store = Store::test_store().unwrap();
        let _lock = store.lock().unwrap();
        let hash = xxhash_rust::xxh3::xxh3_128(VOLUME_A.to_ascii_lowercase().as_bytes());
        fs::create_dir(
            store
                .test_path()
                .join(format!("retention-{hash:032x}.json")),
        )
        .unwrap();
        let id = format!("{:032x}", 1);
        let staged = store
            .stage_snapshot(&fixture_index(&id, VOLUME_A, 1), &id, None)
            .unwrap();
        let (path, warning) = store.commit_snapshot(&staged, &id).unwrap();
        assert!(warning.unwrap().contains("retention cleanup error"));
        assert!(snapshot::Snapshot::open(&path, true).is_ok());
        assert_eq!(
            store.latest_meta(VOLUME_A).unwrap().unwrap().snapshot_id,
            id
        );
    }

    #[test]
    fn a_reused_drive_letter_does_not_open_another_volumes_snapshot() {
        let store = Store::test_store().unwrap();
        let _lock = store.lock().unwrap();
        let id_a = format!("{:032x}", 1);
        let id_b = format!("{:032x}", 2);
        store
            .publish(&fixture_index(&id_a, VOLUME_A, 1), &id_a)
            .unwrap();
        assert!(store.latest_meta(VOLUME_B).unwrap().is_none());
        for skip in [0, 1] {
            assert!(matches!(
                select_snapshot(&store, "D:", VOLUME_B, skip),
                Err(JobError::NoSnapshot(_))
            ));
        }
        store
            .publish(&fixture_index(&id_b, VOLUME_B, 2), &id_b)
            .unwrap();
        let latest = select_snapshot(&store, "D:", VOLUME_B, 0).unwrap().unwrap();
        assert_eq!(latest.meta().snapshot_id, id_b);
        assert!(select_snapshot(&store, "D:", VOLUME_B, 1)
            .unwrap()
            .is_none());
    }

    #[test]
    fn invalid_child_id_rejects_the_snapshot_and_keeps_the_prior_index_queryable() {
        let store = Store::test_store().unwrap();
        let _lock = store.lock().unwrap();
        let id_a = format!("{:032x}", 1);
        let id_b = format!("{:032x}", 2);
        store
            .publish(&fixture_index(&id_a, VOLUME_A, 1), &id_a)
            .unwrap();
        let newest = store
            .publish(&fixture_index(&id_b, VOLUME_A, 2), &id_b)
            .unwrap();
        let marker = store
            .marker(&newest)
            .expect("publication verification marker");
        let verified = snapshot::Snapshot::open_verified(&newest, true, Some(&marker)).unwrap();
        assert!(verified.children(NodeId::MAX).is_empty());
        assert!(verified.child(NodeId::MAX, "a.bin").is_none());
        assert!(verified.same_file(NodeId::MAX).is_empty());
        drop(verified);
        let original_write = fs::metadata(&newest).unwrap().modified().unwrap();
        snapshot::overwrite_first_child_for_test(&newest).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&newest)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(original_write))
            .unwrap();
        let error = snapshot::Snapshot::open_verified(&newest, true, Some(&marker))
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        let prior = select_snapshot(&store, "D:", VOLUME_A, 0).unwrap().unwrap();
        assert_eq!(prior.meta().snapshot_id, id_a);
        assert_eq!(prior.children(prior.root()).len(), 2);
    }

    #[test]
    fn newest_publication_survives_a_clock_reversal() {
        let store = Store::test_store().unwrap();
        let _lock = store.lock().unwrap();
        let mut expected = Vec::new();
        for clock in [8, 9, 2] {
            let id = format!("{clock:032x}");
            let path = store
                .publish(&fixture_index(&id, VOLUME_A, clock), &id)
                .unwrap();
            expected.insert(0, path);
        }
        assert_eq!(store.snapshots().unwrap(), expected[..2]);
        let latest = select_snapshot(&store, "D:", VOLUME_A, 0).unwrap().unwrap();
        assert_eq!(latest.meta().started_at, 2);
        assert_eq!(
            select_snapshot(&store, "D:", VOLUME_A, 1)
                .unwrap()
                .unwrap()
                .meta()
                .started_at,
            9
        );
    }

    #[test]
    fn named_selection_opens_a_weekly_baseline_outside_latest_two() {
        let store = Store::test_store().unwrap();
        let _lock = store.lock().unwrap();
        let ids: Vec<_> = [0, 1, 2, 8]
            .into_iter()
            .map(|day| {
                let id = format!("{:032x}", day + 1);
                store
                    .publish(&fixture_index(&id, VOLUME_A, day * 86400), &id)
                    .unwrap();
                id
            })
            .collect();
        let mut entries: Vec<_> = store
            .catalog(VOLUME_A)
            .unwrap()
            .into_iter()
            .map(|(_, info)| info)
            .collect();
        retention::assign_roles(&mut entries);
        assert_eq!(entries[0].id, ids[3]);
        assert_eq!(entries[1].id, ids[2]);
        assert!(entries[2].roles.iter().any(|role| role == "7d"));
        assert_eq!(
            open_id(&store, "D:", VOLUME_A, &ids[1])
                .unwrap()
                .meta()
                .snapshot_id,
            ids[1]
        );
        assert!(matches!(
            open_id(&store, "D:", VOLUME_B, &ids[1]),
            Err(JobError::NoSnapshot(_))
        ));
        assert!(matches!(
            open_id(&store, "D:", VOLUME_A, "..\\untrusted"),
            Err(JobError::NoSnapshot(_))
        ));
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
    #[ignore = "compares native directory and MFT file IDs with two read-only D: scans"]
    fn directory_and_mft_read_the_same_d_file_ids() {
        let volume = "D:";
        assert!(!scan_excluded(volume).unwrap());
        let guid = win::volume_guid(volume).unwrap();
        let scan = |backend| {
            let (observations, actual, _) = collect(volume, backend, |_, _, _| {}).unwrap();
            build(observations, volume, &guid, actual, "id-check", now()).unwrap()
        };
        let directory = scan(Backend::Dir);
        let raw = scan(Backend::Mft);
        assert!(directory.meta().stable_file_ids && raw.meta().stable_file_ids);
        assert_eq!(
            directory.stat(directory.root()).file_id,
            raw.stat(raw.root()).file_id
        );
        let mut checked = 0;
        for id in 0..directory.len() {
            let observed = directory.stat(id);
            if observed.kind != Kind::File || observed.flags & flags::INCOMPLETE != 0 {
                continue;
            }
            if let Some(raw_id) = raw.resolve(&directory.path(id)) {
                let expected = raw.stat(raw_id);
                if expected.kind == Kind::File && expected.created == observed.created {
                    assert_eq!(observed.file_id, expected.file_id);
                    checked += 1;
                }
            }
        }
        assert!(checked > 0, "no comparable files on the D: fixtures");
        eprintln!("D: root and {checked} files agree on native directory and MFT IDs");
    }

    #[test]
    #[ignore = "measures read-only live C: MFT lookup cost across different batch sizes"]
    fn profile_incremental_c_lookup() {
        let volume = "C:";
        assert!(!scan_excluded(volume).unwrap());
        let guid = win::volume_guid(volume).unwrap();
        let store = Store::open('C', false).unwrap();
        let (baseline, file) = store.incremental_base(&guid).unwrap().unwrap();
        let raw = match &file {
            Some(file) => file.view().unwrap(),
            None => baseline.embedded_raw().unwrap().unwrap(),
        };
        mft::profile_live_records(volume, &raw, &[256, 1024, 2048, 4096]);
    }

    #[test]
    #[ignore = "compares fresh cached top queries on newest and oldest retained C: snapshots"]
    fn profile_top_before_and_after_raw_section() {
        let guid = win::volume_guid("C:").unwrap();
        let store = Store::open('C', false).unwrap();
        const PROBE_ID: &str = "TSA_W1_TOP_ID";
        if let Ok(id) = std::env::var(PROBE_ID) {
            let index = open_id(&store, "C:", &guid, &id).unwrap();
            let mut rows: Vec<_> = index
                .children(index.root())
                .iter()
                .map(|&id| index.stat(id))
                .collect();
            rows.sort_unstable_by_key(|stat| std::cmp::Reverse(stat.allocated));
            std::hint::black_box(
                rows.iter()
                    .take(20)
                    .map(|row| index.name(row.id))
                    .collect::<Vec<_>>(),
            );
            return;
        }
        let samples: Vec<_> = store
            .catalog(&guid)
            .unwrap()
            .into_iter()
            .filter(|(_, info)| info.backend == "mft")
            .collect();
        for (path, info) in [samples.first().unwrap(), samples.last().unwrap()] {
            let bytes = fs::metadata(path).unwrap().len();
            let mut times = Vec::new();
            for _ in 0..5 {
                let start = Instant::now();
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "job::lifecycle::tests::profile_top_before_and_after_raw_section",
                        "--ignored",
                    ])
                    .env(PROBE_ID, &info.id)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stdout)
                );
                times.push(start.elapsed().as_secs_f64() * 1000.0);
            }
            eprintln!(
                "id={} snapshot_bytes={bytes} fresh_top_ms={times:.2?}",
                info.id
            );
        }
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
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_NO_BUFFERING, FILE_FLAG_SEQUENTIAL_SCAN,
        };
        let mode = std::env::var("TSA_W1_MFT_MODE").unwrap_or_else(|_| "sync4".into());
        let mut options = mft::ScanOptions::default();
        match mode.as_str() {
            "sync4" => (),
            "sync16" => options.sync_bytes = Some(16 << 20),
            "sequential4" => options.flags = FILE_FLAG_SEQUENTIAL_SCAN,
            "unbuffered4" => options.flags = FILE_FLAG_NO_BUFFERING,
            "async256" => options.overlap = Some((256 << 10, 4)),
            "async1024" => options.overlap = Some((1 << 20, 4)),
            "reuse4" => options.reuse_block = true,
            "defer" => options.defer_extensions = true,
            "defer-hint" => {
                options.defer_extensions = true;
                options.filename_reparse = true;
            }
            "defer-async2" | "defer-async4" | "defer-async8" | "defer-async16" => {
                let depth = mode.strip_prefix("defer-async").unwrap().parse().unwrap();
                options.defer_extensions = true;
                options.overlap = Some((4 << 20, depth));
            }
            "defer-hint-async8" => {
                options.defer_extensions = true;
                options.filename_reparse = true;
                options.overlap = Some((4 << 20, 8));
            }
            "defer-mux8" => {
                options.defer_extensions = true;
                options.overlap = Some((4 << 20, 8));
                options.independent_handles = true;
            }
            _ => panic!("unknown MFT profiling mode"),
        }
        let key = volume_key(volume).unwrap();
        let store = Store::open(key, true).unwrap();
        let _lock = store.lock().unwrap();
        assert!(store
            .state::<State>()
            .unwrap()
            .is_none_or(|state| !state.running()));
        let (size, free_before) = win::volume_usage(volume).unwrap();
        let (physical_before, _) = mft::ntfs_space(volume).unwrap();
        let started = time_since_epoch();
        let id = format!("{:032x}", started.as_nanos());
        let clock = Instant::now();
        let (obs, stats) = mft::scan_with(volume, |_, _| {}, options).unwrap();
        let built_at = Instant::now();
        let guid = win::volume_guid(volume).unwrap();
        let index = build(
            obs,
            volume,
            &guid,
            Backend::Mft,
            &id,
            started.as_secs() as i64,
        )
        .unwrap();
        let built = built_at.elapsed();
        let (physical_after, reserved) = mft::ntfs_space(volume).unwrap();
        let published_at = Instant::now();
        let snapshot = store.publish(&index, &id).unwrap();
        let published = published_at.elapsed();
        let elapsed = clock.elapsed();
        let read = stats.bulk_read + stats.auxiliary_read;
        let mft_bytes = stats.bulk_bytes;
        let auxiliary_bytes = stats.auxiliary_bytes;
        eprintln!(
            "{volume} {mode} total={elapsed:?} read={read:?} read_share={:.1}% bulk_read={:?} aux_read={:?} bytes={mft_bytes}/{auxiliary_bytes} decode={:?} assemble={:?} other={:?} build={built:?} publish={published:?}",
            100.0 * read.as_secs_f64() / elapsed.as_secs_f64(),
            stats.bulk_read, stats.auxiliary_read, stats.decode, stats.assemble, stats.other,
        );
        for (purpose, count) in [
            "bulk",
            "bootstrap",
            "extension",
            "attribute_list",
            "reparse",
            "recheck",
        ]
        .into_iter()
        .zip(stats.reads)
        {
            eprintln!(
                "{volume} {mode} {purpose} calls={} bytes={} elapsed={:?}",
                count.calls, count.bytes, count.elapsed
            );
        }
        eprintln!(
            "{volume} {mode} extension_record_buffer_hits={}",
            stats.cached_records
        );
        eprintln!(
            "{volume} {mode} reparse_filename_exact_mismatch_missing={:?}",
            stats.reparse_hint
        );
        eprintln!(
            "{volume} {mode} nonresident_links={}",
            stats.nonresident_links
        );
        let used_before = size - free_before;
        let used_after = index.meta().volume_size - index.meta().volume_free;
        let allocated = index.stat(index.root()).allocated;
        eprintln!("{volume} {mode} physical_used_before={physical_before} physical_used_after={physical_after} reserved_free={reserved} os_usage_adjustment={} uncovered_physical={}",
            i128::from(used_after) - i128::from(physical_after),
            i128::from(physical_after) - i128::from(allocated),
        );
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
        let fixtures = Store::test_folder("tsa-w1-ads-fixture").unwrap();
        let fixture = fixtures.test_path().join("tsa-w1-ads.bin");
        let ads = fixture.with_file_name("tsa-w1-ads.bin:fixture");
        let resident = fixture.with_file_name("tsa-w1-ads.bin:resident");
        let fixture_link = fixture.with_file_name("tsa-w1-ads-link.bin");
        let synthetic_link = fixture.with_file_name("tsa-w1-long-symlink.bin");
        if !fixture.exists() {
            fs::write(&fixture, vec![1u8; 8192]).unwrap();
            fs::write(&ads, vec![2u8; 8192]).unwrap();
            fs::hard_link(&fixture, &fixture_link).unwrap();
        }
        if !resident.exists() {
            fs::write(resident, [3u8; 53]).unwrap();
        }
        if synthetic_link.symlink_metadata().is_err() {
            let mut target = fixtures.test_path().to_path_buf();
            for _ in 0..24 {
                target.push("unused-long-target-component");
            }
            target.push("never-created.bin");
            std::os::windows::fs::symlink_file(target, &synthetic_link).unwrap();
        }
        let id = format!("{:032x}", time_since_epoch().as_nanos());
        let clock = Instant::now();
        let (obs, _, cost) = collect("C:", backend, |_, _, _| {}).unwrap();
        let scanned = clock.elapsed();
        let guid = win::volume_guid("C:").unwrap();
        let index = build(
            obs,
            "C:",
            &guid,
            backend,
            &id,
            now() - scanned.as_secs() as i64,
        )
        .unwrap();
        let built = clock.elapsed();
        let path = store.publish(&index, &id).unwrap();
        let published = clock.elapsed();
        let root = index.stat(index.root());
        let size = fs::metadata(&path).unwrap().len();
        let usage = index.meta().volume_size - index.meta().volume_free;
        let unprefixed = |path: &std::path::Path| {
            path.to_string_lossy()
                .trim_start_matches(r"\\?\")
                .to_owned()
        };
        let ads_stat = index.stat(
            index
                .resolve(&unprefixed(&fixture))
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
        let link = index.stat(index.resolve(&unprefixed(&synthetic_link)).unwrap());
        assert_eq!(link.kind, Kind::Link);
        if backend == Backend::Mft {
            let (tag, nonresident) = mft::test_reparse_tag("C:", link.file_id).unwrap();
            eprintln!("long_symlink_tag={tag:#x} nonresident={nonresident}");
            assert_eq!(tag, 0xa000_000c);
            assert!(
                nonresident,
                "expected the long symlink to use a nonresident reparse attribute"
            );
        }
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

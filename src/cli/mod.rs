//! 명령줄 해석과 JSON 출력 봉투. 계약은 work/contract.md. (W2)

mod args;
mod budget;
mod changes;
mod evidence;
mod exclusion;
mod help;
mod output;
mod placement_view;

use std::io::Write;
use std::panic::{self, AssertUnwindSafe};
use std::thread;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::drives::{self, Drive};
use crate::index::{flags, Index, NodeId};
use crate::insights;
use crate::job::{self, JobError, Phase, Status};
use crate::placement;
use crate::query::presentation::{age_days, human, local_time, now, utc};
use crate::query::{self, NodeRow, TypeRow};
use args::{Command, Options, Section};
use output::{Cursor, Frame, Rows};

pub fn run() -> i32 {
    let args: Vec<_> = match std::env::args_os()
        .skip(1)
        .map(|arg| arg.into_string())
        .collect()
    {
        Ok(args) => args,
        Err(_) if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("mcp")) => {
            eprintln!("tsa mcp arguments must be valid Unicode.");
            return 2;
        }
        Err(_) => return emit(Err(Error::bad("Arguments must be valid Unicode.")), false),
    };
    panic::set_hook(Box::new(|_| {}));
    if args.first().is_some_and(|arg| arg == "mcp") {
        return panic::catch_unwind(AssertUnwindSafe(|| crate::mcp::run(&args[1..])))
            .unwrap_or_else(|_| {
                eprintln!("tsa mcp stopped after an internal error.");
                1
            });
    }
    match panic::catch_unwind(AssertUnwindSafe(|| {
        if args.first().is_some_and(|arg| arg == "__scan") {
            return job::run_worker(&args[1..]);
        }
        if args.first().is_some_and(|arg| arg == "serve") {
            return crate::serve::run(&args[1..]);
        }
        let pretty = args.iter().any(|arg| arg == "--pretty");
        if args.first().is_some_and(|arg| arg == "journal") {
            return emit(evidence::command(&args[1..]), pretty);
        }
        match help::text(&args) {
            Ok(Some(help)) => {
                i32::from(std::io::stdout().lock().write_all(help.as_bytes()).is_err())
            }
            Ok(None) => {
                let (code, bytes) = evidence::run(&args, pretty, &[]);
                if write_stdout(&bytes) {
                    code
                } else {
                    1
                }
            }
            Err(error) => emit(Err(error), pretty),
        }
    })) {
        Ok(code) => code,
        Err(_) => emit(Err(Error::internal("The command panicked.")), false),
    }
}

pub(crate) use help::command_description;

pub(crate) fn run_mcp_command(args: &[String], exclude: &[String]) -> (i32, Vec<u8>) {
    evidence::run_mcp(args, exclude)
}

pub(crate) fn mcp_bad_args(command: &str, message: String) -> (i32, Vec<u8>) {
    evidence::invalid_mcp(command, message)
}

pub(crate) fn fields_help() -> String {
    help::text(&["help".into(), "fields".into()])
        .expect("fields help exists")
        .expect("fields is a help topic")
}

#[derive(Debug)]
struct Error {
    code: &'static str,
    message: String,
    hint: String,
}

impl Error {
    fn new(code: &'static str, message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            hint: hint.into(),
        }
    }

    fn bad(message: impl Into<String>) -> Self {
        Self::new(
            "BAD_ARGS",
            message,
            "Check the command arguments and try again.",
        )
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::new(
            "INTERNAL",
            message,
            "Check the snapshot and report the error if it persists.",
        )
    }
}

fn emit(result: Result<Vec<u8>, Error>, pretty: bool) -> i32 {
    let (code, bytes) = response(result, pretty, None);
    if !write_stdout(&bytes) {
        1
    } else {
        code
    }
}

fn write_stdout(bytes: &[u8]) -> bool {
    std::io::stdout().lock().write_all(bytes).is_ok()
}

fn response(
    result: Result<Vec<u8>, Error>,
    pretty: bool,
    evidence_id: Option<&str>,
) -> (i32, Vec<u8>) {
    match result {
        Ok(bytes) => (0, bytes),
        Err(error) => {
            let value = json!({"ok": false, "evidence_id": evidence_id, "error": {
                "code": error.code, "message": error.message, "hint": error.hint,
            }});
            let code = if error.code == "BAD_ARGS" { 2 } else { 1 };
            (
                code,
                output::serialize(&value, pretty).expect("error envelope is valid JSON"),
            )
        }
    }
}

pub fn run_readonly(args: &[String], exclude: &[String]) -> (i32, Vec<u8>) {
    let result = panic::catch_unwind(AssertUnwindSafe(|| {
        let options = args::parse(args)?;
        if matches!(options.command, Command::Scan { .. }) {
            return Err(Error::bad(
                "The read-only API accepts only drives, status and snapshot queries.",
            ));
        }
        if options.max_bytes > 256 * 1024 {
            return Err(Error::bad(
                "--max-bytes must not exceed 262144 for the read-only API.",
            ));
        }
        execute(options, None, exclude, &mut String::new())
    }))
    .unwrap_or_else(|_| Err(Error::internal("The read-only query panicked.")));
    response(result, args.iter().any(|arg| arg == "--pretty"), None)
}

fn execute(
    mut options: Options,
    evidence_id: Option<&str>,
    additional_exclusions: &[String],
    evidence_volume_guid: &mut String,
) -> Result<Vec<u8>, Error> {
    exclusion::apply(&mut options, additional_exclusions)?;
    let volume = format!("{}:", options.volume);
    let frame = |snapshot, data| Frame {
        snapshot,
        data,
        max_bytes: options.max_bytes,
        pretty: options.pretty,
        evidence_id,
    };
    match options.command {
        Command::Scan {
            backend,
            wait,
            mode,
        } => {
            let ticket = job::start_with_mode(&volume, backend, mode)
                .map_err(|error| job_error(error, &volume, true))?;
            let mut data = json!({"volume": volume, "scan_id": ticket.scan_id, "already_running": ticket.already_running});
            if wait {
                let status = wait_for(&volume, &ticket.scan_id)?;
                data["status"] = status_json(&status);
            }
            return frame(Value::Null, data).encode();
        }
        Command::Status => {
            let status = job::status(&volume).map_err(|error| job_error(error, &volume, true))?;
            let mcp = options.mcp_exclude.is_some();
            let snapshot = status.latest_snapshot_id.as_ref().map(|id| {
                if let Ok(index) = job::open_latest(&volume) {
                    if index.meta().snapshot_id == *id {
                        return snapshot_json(index.as_ref(), refreshing(&status.phase), mcp);
                    }
                }
                let mut snapshot = json!({"id": id, "volume": volume});
                set_freshness(
                    &mut snapshot,
                    status.latest_snapshot_at,
                    &volume,
                    refreshing(&status.phase),
                    mcp,
                );
                snapshot
            });
            let mut data = status_json(&status);
            data["snapshots"] = changes::catalog_json(&changes::catalog(&volume)?);
            return frame(snapshot.unwrap_or(Value::Null), data).encode();
        }
        Command::Drives => {
            let skip;
            let excluded = if options.volume.is_empty() {
                &options.exclude
            } else {
                skip = ('A'..='Z')
                    .map(|letter| format!("{letter}:"))
                    .filter(|letter| *letter != volume)
                    .collect();
                &skip
            };
            return drive_page(
                &options,
                drives::list_excluding(excluded).map_err(Error::internal)?,
                evidence_id,
            );
        }
        Command::Diff { .. } => {
            return changes::execute(&options, &volume, evidence_id, evidence_volume_guid)
        }
        _ => {}
    }
    let index = job::open_latest(&volume).map_err(|error| job_error(error, &volume, false))?;
    if evidence_id.is_some() {
        evidence_volume_guid.clone_from(&index.meta().volume_guid);
    }
    let status = job::status(&volume).map_err(|error| job_error(error, &volume, false))?;
    if matches!(options.command, Command::Placement { .. }) {
        let previous =
            job::open_previous(&volume).map_err(|error| job_error(error, &volume, false))?;
        let drives = drives::list_excluding(&options.exclude).map_err(Error::internal)?;
        let host = placement::Host::read().map_err(Error::internal)?;
        let input = PlacementInput {
            drives: &drives,
            previous: previous.as_deref(),
            host: &host,
        };
        execute_query(
            index.as_ref(),
            &options,
            refreshing(&status.phase),
            Some(input),
            evidence_id,
        )
    } else {
        execute_query(
            index.as_ref(),
            &options,
            refreshing(&status.phase),
            None,
            evidence_id,
        )
    }
}

struct DriveRows(Vec<Drive>);

impl Rows for DriveRows {
    fn len(&self) -> usize {
        self.0.len()
    }
    fn allocated(&self, position: usize) -> u64 {
        self.0[position].size.saturating_sub(self.0[position].free)
    }
    fn row(&self, position: usize, _location_limit: usize) -> (&'static str, Value) {
        ("items", placement::drive_json(&self.0[position]))
    }
}

fn drive_page(
    options: &Options,
    mut drives: Vec<Drive>,
    evidence_id: Option<&str>,
) -> Result<Vec<u8>, Error> {
    drives.sort_unstable_by(|a, b| a.letter.cmp(&b.letter));
    let generation = format!("drives-{:016x}", placement::target_identity(&drives));
    let cursor = query_cursor(options, &generation)?;
    let rows = DriveRows(drives);
    Frame {
        snapshot: Value::Null,
        data: json!({"items": [], "drive_count": rows.len()}),
        max_bytes: options.max_bytes,
        pretty: options.pretty,
        evidence_id,
    }
    .paginate(&rows, rows.len(), cursor)
}

fn wait_for(volume: &str, scan_id: &str) -> Result<Status, Error> {
    loop {
        let status = job::status(volume).map_err(|error| job_error(error, volume, true))?;
        if status.scan_id.as_deref() != Some(scan_id) {
            if status.latest_snapshot_id.as_deref() == Some(scan_id) {
                return Ok(status);
            }
            return Err(Error::new(
                "SCAN_FAILED",
                "The scan is no longer tracked.",
                format!("Run tsa status {volume}."),
            ));
        }
        match &status.phase {
            Phase::Done => return Ok(status),
            Phase::Failed(reason) => {
                return Err(Error::new(
                    "SCAN_FAILED",
                    reason,
                    format!("Run tsa status {volume}."),
                ))
            }
            Phase::Idle | Phase::Scanning | Phase::Building => {
                thread::sleep(Duration::from_millis(100))
            }
        }
    }
}

fn status_json(status: &Status) -> Value {
    let (phase, failure) = match &status.phase {
        Phase::Idle => ("idle", None),
        Phase::Scanning => ("scanning", None),
        Phase::Building => ("building", None),
        Phase::Done => ("done", None),
        Phase::Failed(reason) => ("failed", Some(reason)),
    };
    json!({
        "volume": status.volume,
        "scan_id": status.scan_id,
        "phase": phase,
        "backend": status.backend,
        "started_at": utc(status.started_at),
        "started_age_days": age_days(status.started_at, now()),
        "elapsed_ms": status.elapsed_ms,
        "entries_seen": status.entries_seen,
        "progress": status.progress,
        "failure": failure,
        "incremental_fallback": status.incremental_fallback.as_deref().map(incremental_fallback_note),
        "scan_note": "Refreshes read only changes when possible (about 2 seconds in testing). A full scan takes over when needed and produces the same result.",
        "query_note": "Queries read the last fully published snapshot. Refreshing means a newer snapshot is being prepared.",
        "latest_snapshot_id": status.latest_snapshot_id,
        "latest_snapshot_at": status.latest_snapshot_at.and_then(utc),
        "base_full_snapshot_id": status.base_full_snapshot_id,
        "base_full_observed_at": status.base_full_observed_at.and_then(utc),
        "base_full_observed_local": status.base_full_observed_at.and_then(local_time),
        "chain_length": status.chain_length,
        "open_tracked": status.open_tracked,
        "last_full_check_unmatched_bytes": status.last_full_check_unmatched_bytes,
    })
}

fn incremental_fallback_note(reason: &str) -> String {
    let (code, detail) = reason.split_once(": ").unwrap_or((reason, ""));
    let explanation = match code {
        "backend_not_mft" => "The directory backend requires a full traversal",
        "incremental_baseline_missing" => "No published baseline is available",
        "incremental_baseline_incomplete" => {
            "The published baseline lacks complete MFT observations or stable file IDs"
        }
        "incremental_baseline_open_failed" => "The published baseline could not be opened",
        "incremental_baseline_format_unsupported" => {
            "The published baseline uses a snapshot format that cannot be refreshed incrementally"
        }
        "incremental_baseline_invalid" | "invalid_incremental_baseline" => {
            "The published baseline could not be validated"
        }
        "incremental_checkpoint_missing" => {
            "The published baseline has no USN change-journal checkpoint"
        }
        "base_full_snapshot_unknown" => {
            "The full scan that started this incremental lineage cannot be verified"
        }
        "chain_limit" | "incremental_chain_limit" => {
            "The scan reached the limit of 20 consecutive incremental refreshes"
        }
        "full_scan_age" | "incremental_full_scan_due" => {
            "The last full scan is at least 24 hours old or its timestamp cannot be verified"
        }
        "journal_id_changed" | "journal_changed_during_read" => {
            "The USN change journal changed and its history cannot be reused"
        }
        "checkpoint_out_of_range" => {
            "The USN change journal no longer retains all changes since the baseline"
        }
        "journal_inactive" | "journal_query_failed" | "journal_read_failed" => {
            "The USN change journal could not be read"
        }
        "invalid_journal_bounds" | "journal_did_not_advance" => {
            "The USN change journal returned inconsistent positions"
        }
        code if code.starts_with("invalid_journal_")
            || code.starts_with("short_journal_")
            || code.starts_with("unsupported_journal_") =>
        {
            "The USN change journal returned a record or buffer that could not be verified"
        }
        "too_many_changed_records" => {
            "The volume has too many changed file records for an incremental refresh"
        }
        "mft_geometry_changed" | "mft_shrank" => "The MFT layout changed since the baseline",
        "mft_open_failed" | "file_record_read_failed" => {
            "The required MFT records could not be read"
        }
        "changed_file_outside_mft"
        | "invalid_extension_owner"
        | "changed_record_allocation_corrupt" => "A changed MFT record could not be verified",
        "incremental_edit_failed" | "incremental_assembly_failed" => {
            "The updated MFT observations could not be assembled and validated"
        }
        _ => reason.trim().trim_end_matches('.'),
    };
    let diagnostic = if explanation != reason && !detail.is_empty() {
        format!(" ({detail})")
    } else {
        String::new()
    };
    format!("{explanation}{diagnostic}. A full scan replaces this refresh. The fallback does not affect the published result.")
}

#[cfg(test)]
#[test]
fn status_explains_queries_and_incremental_fallback() {
    let mut status = Status {
        volume: "C:".into(),
        scan_id: Some("incoming".into()),
        phase: Phase::Scanning,
        backend: Some("mft".into()),
        started_at: 0,
        elapsed_ms: 0,
        entries_seen: 0,
        progress: None,
        latest_snapshot_id: Some("published".into()),
        latest_snapshot_at: None,
        base_full_snapshot_id: Some("full".into()),
        base_full_observed_at: Some(1_797_000_000),
        chain_length: Some(3),
        incremental_fallback: Some("checkpoint_out_of_range".into()),
        open_tracked: None,
        last_full_check_unmatched_bytes: None,
    };
    let value = status_json(&status);
    assert_eq!(value["latest_snapshot_id"], "published");
    assert_eq!(value["base_full_snapshot_id"], "full");
    assert_eq!(value["base_full_observed_at"], utc(1_797_000_000).unwrap());
    assert_eq!(
        value["base_full_observed_local"],
        local_time(1_797_000_000).unwrap()
    );
    assert_eq!(value["chain_length"], 3);
    assert!(value["query_note"]
        .as_str()
        .unwrap()
        .contains("last fully published snapshot"));
    let fallback = value["incremental_fallback"].as_str().unwrap();
    assert!(fallback.contains("no longer retains all changes since the baseline"));
    assert!(fallback.contains("A full scan replaces this refresh"));
    assert!(fallback.contains("does not affect the published result"));
    assert!(value["open_tracked"].is_null());
    assert!(value["last_full_check_unmatched_bytes"].is_null());
    status.open_tracked = Some(0);
    status.last_full_check_unmatched_bytes = Some(4096);
    let observed = status_json(&status);
    assert_eq!(observed["open_tracked"], 0);
    assert_eq!(observed["last_full_check_unmatched_bytes"], 4096);
}

fn refreshing(phase: &Phase) -> bool {
    matches!(phase, Phase::Scanning | Phase::Building)
}

fn set_freshness(
    snapshot: &mut Value,
    observed_at: Option<i64>,
    volume: &str,
    refreshing: bool,
    mcp: bool,
) {
    let observed_at = observed_at.filter(|&timestamp| timestamp != 0);
    let age_s = observed_at.map(|timestamp| now().saturating_sub(timestamp).max(0));
    snapshot["observed_at"] = json!(observed_at.and_then(utc));
    snapshot["observed_local"] = json!(observed_at.and_then(local_time));
    snapshot["age_s"] = json!(age_s);
    snapshot["refreshing"] = json!(refreshing);
    if age_s.is_some_and(|age| age >= 86_400) {
        snapshot["stale"] = json!(true);
        let next = if refreshing { "status" } else { "scan" };
        snapshot["hint"] = if mcp {
            json!({"tool": format!("tsa_{next}"), "arguments": {"volume": volume}})
        } else {
            json!(format!("tsa {next} {volume}"))
        };
    }
}

fn snapshot_json(index: &dyn Index, is_refreshing: bool, mcp: bool) -> Value {
    let meta = index.meta();
    let volume_used = meta.volume_size.saturating_sub(meta.volume_free);
    let mut snapshot = json!({
        "id": meta.snapshot_id,
        "volume": meta.volume,
        "volume_guid": meta.volume_guid,
        "backend": meta.backend,
        "gaps": {
            "count": meta.gaps.len(),
            "sample": meta.gaps.iter().take(3).map(|gap| json!({"path": gap.path, "reason": gap.reason})).collect::<Vec<_>>(),
        },
        "volume_used": volume_used,
        "volume_used_h": human(volume_used),
    });
    if let Some(incremental) = &meta.incremental {
        snapshot["incremental"] = json!({
            "base_snapshot_id": incremental.base_snapshot_id,
            "changed_records": incremental.changed_records,
            "chain_length": incremental.chain_length,
        });
    }
    if let Some(accounting) = &meta.accounting {
        for (field, bytes) in [
            ("physical_used", accounting.physical_used_bytes),
            ("reserved_free", accounting.reserved_free_bytes),
            ("filesystem_metadata", accounting.non_data_metadata_bytes),
        ] {
            snapshot[field] = json!(bytes);
            snapshot[format!("{field}_h")] = json!(human(bytes));
        }
        snapshot["accounting_observed_at"] = json!(utc(accounting.observed_at));
    }
    let unobserved = unobserved_bytes(index);
    snapshot["unobserved"] = json!(unobserved);
    snapshot["unobserved_h"] = json!(human(unobserved));
    set_freshness(
        &mut snapshot,
        Some(meta.finished_at),
        &meta.volume,
        is_refreshing,
        mcp,
    );
    snapshot
}

fn unobserved_bytes(index: &dyn Index) -> u64 {
    let meta = index.meta();
    let usage = meta.accounting.as_ref().map_or_else(
        || meta.volume_size.saturating_sub(meta.volume_free),
        |accounting| {
            accounting
                .physical_used_bytes
                .saturating_sub(accounting.non_data_metadata_bytes)
        },
    );
    usage.saturating_sub(index.stat(index.root()).allocated)
}

fn compact_snapshot(index: &dyn Index, is_refreshing: bool, mcp: bool) -> Value {
    let meta = index.meta();
    let mut snapshot = json!({"id": meta.snapshot_id});
    set_freshness(
        &mut snapshot,
        Some(meta.finished_at),
        &meta.volume,
        is_refreshing,
        mcp,
    );
    // A small accounting residual is expected on a live volume.
    let incomplete = index.stat(index.root()).flags & flags::INCOMPLETE != 0
        || !meta.gaps.is_empty()
        || unobserved_bytes(index) >= 256 << 20;
    if !is_refreshing {
        snapshot.as_object_mut().unwrap().remove("refreshing");
    }
    if incomplete {
        snapshot["incomplete"] = json!(true);
    }
    snapshot
}

fn job_error(error: JobError, volume: &str, scan: bool) -> Error {
    match error {
        JobError::NotElevated => Error::new(
            "NOT_ELEVATED",
            "Administrator privileges are required.",
            "Run tsa from an elevated terminal.",
        ),
        JobError::VolumeNotFound(message) => Error::new(
            "VOLUME_NOT_FOUND",
            message,
            "Check that the requested volume is mounted.",
        ),
        JobError::VolumeExcluded(volume) => exclusion::blocked(&volume),
        JobError::NoSnapshot(_) => Error::new(
            "NO_SNAPSHOT",
            format!("No published snapshot for {volume}."),
            format!("tsa scan {volume}"),
        ),
        JobError::Io(message) if scan => {
            Error::new("SCAN_FAILED", message, format!("Run tsa status {volume}."))
        }
        JobError::Io(message) => Error::internal(message),
    }
}

/// Run a query against a supplied snapshot using the same parser and output as the executable.
pub fn query_snapshot(index: &dyn Index, args: &[String], refreshing: bool) -> (i32, Vec<u8>) {
    response(
        args::parse(args)
            .and_then(|options| execute_query(index, &options, refreshing, None, None)),
        false,
        None,
    )
}

pub fn placement_snapshot(
    index: &dyn Index,
    drives: &[Drive],
    previous: Option<&dyn Index>,
    host: &placement::Host,
    args: &[String],
) -> (i32, Vec<u8>) {
    let input = PlacementInput {
        drives,
        previous,
        host,
    };
    response(
        args::parse(args)
            .and_then(|options| execute_query(index, &options, false, Some(input), None)),
        false,
        None,
    )
}

struct PlacementInput<'a> {
    drives: &'a [Drive],
    previous: Option<&'a dyn Index>,
    host: &'a placement::Host,
}

fn query_cursor(options: &Options, generation: &str) -> Result<Cursor, Error> {
    if let Some(encoded) = &options.cursor {
        let cursor = Cursor::decode(encoded)?;
        if cursor.snapshot != generation {
            return Err(Error::new(
                "CURSOR_STALE",
                "The snapshot or connected volumes changed since this cursor was issued.",
                "Run the query again without --cursor.",
            ));
        }
        if cursor.fingerprint != options.fingerprint {
            return Err(Error::bad(
                "The cursor belongs to a different query. Repeat its original arguments.",
            ));
        }
        Ok(cursor)
    } else {
        Ok(Cursor {
            snapshot: generation.to_owned(),
            fingerprint: options.fingerprint,
            offset: 0,
        })
    }
}

fn execute_query(
    index: &dyn Index,
    options: &Options,
    is_refreshing: bool,
    placement: Option<PlacementInput<'_>>,
    evidence_id: Option<&str>,
) -> Result<Vec<u8>, Error> {
    let meta = index.meta();
    let snapshot_id = &meta.snapshot_id;
    if let Some(input) = &placement {
        if !placement::source_matches(index, input.drives) {
            return Err(Error::new(
                "SNAPSHOT_STALE",
                "The source snapshot does not match the mounted volume GUID.",
                format!("Run tsa scan {} and wait for a new snapshot.", meta.volume),
            ));
        }
    }
    let summary_paging = matches!(
        options.command,
        Command::Insights { .. } | Command::Placement { .. }
    );
    let generation = placement.as_ref().map_or_else(
        || {
            if summary_paging {
                format!("{snapshot_id}:summary")
            } else {
                snapshot_id.clone()
            }
        },
        |input| {
            format!(
                "{snapshot_id}:summary:{:016x}:{}",
                placement::target_identity(input.drives),
                input
                    .previous
                    .map(|index| index.meta().snapshot_id.as_str())
                    .unwrap_or_default()
            )
        },
    );
    let cursor = query_cursor(options, &generation)?;
    let scope = options
        .path
        .as_ref()
        .map_or_else(|| Ok(index.root()), |path| resolve_path(index, path))?;
    let reference = if meta.finished_at == 0 {
        now()
    } else {
        meta.finished_at
    };
    let snapshot = compact_snapshot(index, is_refreshing, options.mcp_exclude.is_some());
    let stat = index.stat(scope);
    let mut data = json!({
        "path": index.path(scope),
        "scope_allocated": stat.allocated,
        "scope_allocated_h": human(stat.allocated),
        "items": [],
    });
    if stat.flags & flags::INCOMPLETE != 0 {
        data["incomplete"] = json!(true);
    }
    let mut fields = Map::new();
    let (rows, limit) = match &options.command {
        Command::Top { limit, order, kind } => {
            let children_allocated: u64 = query::children_stats(index, scope)
                .map(|stat| stat.allocated)
                .sum();
            if children_allocated > stat.allocated {
                data["shared_by_hardlinks"] = json!(true);
            }
            (
                ResultRows::Nodes(query::top(index, scope, *order, *kind)),
                *limit,
            )
        }
        Command::Tree { depth, min_size } => (
            ResultRows::Nodes(query::tree(index, scope, *depth, *min_size)),
            usize::MAX,
        ),
        Command::Find {
            min_size,
            older_than,
            newer_than,
            extensions,
            name,
            kind,
        } => {
            let options = query::Find {
                min_size: *min_size,
                older_than: older_than.as_ref().map(|cutoff| cutoff.at(reference)),
                newer_than: newer_than.as_ref().map(|cutoff| cutoff.at(reference)),
                extensions,
                name: name.as_ref(),
                kind: *kind,
            };
            (
                ResultRows::Nodes(query::find(index, scope, &options)),
                usize::MAX,
            )
        }
        Command::Types { limit } => (ResultRows::Types(query::types(index, scope)), *limit),
        Command::Explain => {
            let evidence = query::link_evidence(index, scope, 8);
            let rules =
                insights::explain_rules(index, scope, reference).map_err(Error::internal)?;
            data = query::explain(index, scope, reference);
            data["hardlink_paths"] = json!([]);
            data["outside_hardlinks"] = json!([]);
            data["rules"] = json!([]);
            if stat.allocated != stat.reclaimable {
                data["unverified_link_file_count"] = json!(evidence.unverified_file_count);
                data["reclaimable_note"] = json!("Files with hardlinks outside this path or unverified link counts contribute zero reclaimable bytes.");
            }
            (ResultRows::Explain(evidence, rules), usize::MAX)
        }
        Command::Insights {
            category,
            min_size,
            only,
        } => {
            for field in ["items", "scope_allocated", "scope_allocated_h"] {
                data.as_object_mut().unwrap().remove(field);
            }
            data["findings"] = json!([]);
            data["unexplained"] = json!([]);
            let mut findings =
                insights::collect(index, scope, category.as_deref(), *min_size, reference)
                    .map_err(Error::internal)?;
            if cursor.offset == 0 && matches!(only, None | Some(Section::Summary)) {
                let cleanup = findings
                    .findings
                    .iter()
                    .filter(|finding| finding.cleanup())
                    .count();
                let review = findings.findings.len() - cleanup;
                data["summary"] = findings.summary(index);
                data["summary"]["breakdown"]["min_size"] = json!(min_size);
                data["summary"]["breakdown"]["scope_allocated"] = json!(stat.allocated);
                data["summary"]["breakdown"]["scope_allocated_h"] = json!(human(stat.allocated));
                report_navigation(
                    &mut data,
                    &mut fields,
                    options,
                    &[
                        ("cleanup", cleanup),
                        ("review", review),
                        ("unexplained", findings.unexplained.len()),
                    ],
                );
            }
            if let Some(section) = only {
                findings.findings.retain(|finding| match section {
                    Section::Cleanup => finding.cleanup(),
                    Section::Review => !finding.cleanup(),
                    _ => false,
                });
                if !matches!(section, Section::Unexplained) {
                    findings.unexplained.clear();
                    if !matches!(section, Section::Summary) {
                        findings.unexplained_remainder = Default::default();
                    }
                }
            }
            (ResultRows::Insights(findings), usize::MAX)
        }
        Command::Placement {
            min_size,
            target,
            only,
            item,
        } => {
            let input = placement
                .ok_or_else(|| Error::bad("Placement requires connected drive information."))?;
            if target
                .as_deref()
                .is_some_and(|letter| placement::target_is_source(index, input.drives, letter))
            {
                return Err(Error::bad(
                    "The target drive letter identifies the source volume.",
                ));
            }
            let mut report = placement::plan(
                index,
                input.drives,
                placement::Options {
                    scope,
                    min_size: *min_size,
                    target: target.as_deref(),
                    exclude: &options.exclude,
                    previous: input.previous,
                    host: input.host,
                },
            )
            .map_err(Error::internal)?;
            let mut candidates = placement_view::candidates(&report, target.as_deref());
            if let Some(id) = item {
                let (data, fields) =
                    placement_view::detail(&report, candidates, id, &data["path"])?;
                return Frame {
                    snapshot,
                    data,
                    max_bytes: options.max_bytes,
                    pretty: options.pretty,
                    evidence_id,
                }
                .encode_with(fields);
            }
            if matches!(only, Some(section) if !matches!(section, Section::Summary)) {
                placement_view::compact_candidates(&mut candidates);
            }
            if options.mcp_exclude.is_some()
                && (cursor.offset != 0
                    || matches!(only, Some(section) if !matches!(section, Section::Summary)))
            {
                let (_, mut arguments) = report_arguments(options, &data["path"]);
                arguments["item"] = json!("<item id>");
                fields.insert(
                    "item_call".into(),
                    json!({"tool":"tsa_placement", "arguments":arguments}),
                );
            }
            for field in ["items", "scope_allocated", "scope_allocated_h"] {
                data.as_object_mut().unwrap().remove(field);
            }
            data["work"] = json!([]);
            data["kept"] = json!([]);
            data["observations"] = json!([]);
            if cursor.offset == 0 && matches!(only, Some(Section::Review)) {
                if let Some(media) = report.summary.pointer("/highlights/largest_grouped_media") {
                    data["largest_grouped_media"] = media.clone();
                }
            }
            if !matches!(only, Some(Section::Kept | Section::Observations)) {
                fields.insert("target_candidates".to_owned(), json!(candidates));
            }
            if cursor.offset == 0 && matches!(only, None | Some(Section::Summary)) {
                let count = |recommendation: &str| {
                    report
                        .work
                        .iter()
                        .filter(|item| item["recommendation"] == recommendation)
                        .count()
                };
                data["summary"] = report.summary.clone();
                data["summary"]["breakdown"]["cleanup"]["min_size"] = json!(min_size);
                report_navigation(
                    &mut data,
                    &mut fields,
                    options,
                    &[
                        (
                            "cleanup",
                            report
                                .work
                                .iter()
                                .filter(|item| placement::is_cleanup(item))
                                .count(),
                        ),
                        ("review", count("review")),
                        ("kept", report.kept.len()),
                        ("observations", report.observations.len()),
                    ],
                );
            }
            if let Some(section) = only {
                report.work.retain(|item| match section {
                    Section::Cleanup => placement::is_cleanup(item),
                    Section::Review => item["recommendation"] == "review",
                    _ => false,
                });
                if !matches!(section, Section::Kept) {
                    report.kept.clear();
                }
                if !matches!(section, Section::Observations) {
                    report.observations.clear();
                }
            }
            (ResultRows::Placement(report), usize::MAX)
        }
        Command::Scan { .. } | Command::Status | Command::Drives | Command::Diff { .. } => {
            return Err(Error::bad("A snapshot query is required."))
        }
    };
    let rows = QueryRows {
        index,
        reference,
        rows,
    };
    Frame {
        snapshot,
        data,
        max_bytes: options.max_bytes,
        pretty: options.pretty,
        evidence_id,
    }
    .paginate_with_fields(&rows, rows.len().min(limit), cursor, summary_paging, fields)
}

fn report_navigation(
    data: &mut Value,
    fields: &mut Map<String, Value>,
    options: &Options,
    sections: &[(&str, usize)],
) {
    let (command, arguments) = report_arguments(options, &data["path"]);
    let path = data["path"].as_str().unwrap().replace('\'', "''");
    let cli_command = || {
        let mut command = format!("tsa {command} '{path}'");
        for key in ["category", "target", "min_size"] {
            if let Some(value) = arguments.get(key) {
                let flag = key.replace('_', "-");
                command.push_str(&format!(
                    " --{flag} {}",
                    value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_owned)
                ));
            }
        }
        command
    };
    data["summary"]["sections"] = Value::Object(
        sections
            .iter()
            .map(|&(name, count)| (name.to_owned(), json!({"count": count})))
            .collect(),
    );
    fields.insert("view".into(), json!("summary"));
    fields.insert(
        "next".into(),
        json!(sections
            .iter()
            .filter(|(_, count)| *count > 0)
            .map(|&(name, count)| {
                let purpose = match name {
                    "cleanup" => "Inspect cleanup candidates and approval conditions",
                    "review" => "Read the questions and any conditional plans",
                    "kept" => "See what should stay available on this volume",
                    "observations" => "Inspect project and profile observations",
                    "unexplained" => "Inspect the largest unexplained paths",
                    _ => unreachable!("report section"),
                };
                let why = format!("{purpose} ({count} items).");
                if options.mcp_exclude.is_some() {
                    let mut arguments = arguments.clone();
                    arguments["only"] = json!(name);
                    json!({"why": why, "tool": format!("tsa_{command}"), "arguments": arguments})
                } else {
                    json!({"why": why, "command": format!("{} --only {name}", cli_command())})
                }
            })
            .collect::<Vec<_>>()),
    );
}

fn report_arguments(options: &Options, path: &Value) -> (&'static str, Value) {
    let (command, filter, min_size, default_min_size) = match &options.command {
        Command::Insights {
            category, min_size, ..
        } => (
            "insights",
            category.as_ref().map(|name| ("category", name)),
            *min_size,
            100 << 20,
        ),
        Command::Placement {
            target, min_size, ..
        } => (
            "placement",
            target.as_ref().map(|name| ("target", name)),
            *min_size,
            1 << 30,
        ),
        _ => unreachable!("report sections"),
    };
    let mut arguments = json!({"path": path});
    if let Some((key, value)) = filter {
        arguments[key] = json!(value);
    }
    if min_size != default_min_size {
        arguments["min_size"] = json!(min_size);
    }
    if let Some(exclude) = options
        .mcp_exclude
        .as_ref()
        .filter(|exclude| !exclude.is_empty())
    {
        arguments["exclude"] = json!(exclude);
    }
    (command, arguments)
}

#[cfg(test)]
#[test]
fn mcp_navigation_preserves_report_filters_and_path() {
    let args = [
        "insights",
        "--category=rust",
        "--min-size=2GB",
        "--exclude=D:",
        "C:/",
    ];
    let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
    let mut options = args::parse(&args).unwrap();
    options.mcp_exclude = Some(options.exclude.clone());
    let mut data = json!({"path": r"C:\A folder's name"});
    let mut fields = Map::new();
    report_navigation(&mut data, &mut fields, &options, &[("cleanup", 1)]);
    let link = &fields["next"][0];
    assert!(link.get("command").is_none());
    assert_eq!(link["tool"], "tsa_insights");
    assert_eq!(
        link["arguments"],
        json!({
            "path": r"C:\A folder's name", "only": "cleanup", "category": "rust", "min_size": 2u64 << 30, "exclude": ["D:"]
        })
    );
}

enum ResultRows {
    Nodes(Vec<NodeRow>),
    Types(Vec<TypeRow>),
    Explain(query::LinkEvidence, Vec<Value>),
    Insights(insights::Findings),
    Placement(placement::Report),
}

struct QueryRows<'a> {
    index: &'a dyn Index,
    reference: i64,
    rows: ResultRows,
}

impl Rows for QueryRows<'_> {
    fn len(&self) -> usize {
        match &self.rows {
            ResultRows::Nodes(rows) => rows.len(),
            ResultRows::Types(rows) => rows.len(),
            ResultRows::Explain(evidence, rules) => {
                evidence.links.len() + evidence.outside_sample.len() + rules.len()
            }
            ResultRows::Insights(rows) => rows.findings.len() + rows.unexplained.len(),
            ResultRows::Placement(report) => {
                report.work.len() + report.kept.len() + report.observations.len()
            }
        }
    }

    fn allocated(&self, position: usize) -> u64 {
        match &self.rows {
            ResultRows::Nodes(rows) => rows[position].allocated,
            ResultRows::Types(rows) => rows[position].allocated,
            ResultRows::Explain(_, _) => 0,
            ResultRows::Insights(rows) => rows.findings.get(position).map_or_else(
                || rows.unexplained[position - rows.findings.len()].allocated,
                |finding| finding.summary_allocated,
            ),
            ResultRows::Placement(report) => {
                if let Some(item) = report.work.get(position) {
                    item["subject"]["allocated"].as_u64().unwrap_or(0)
                } else {
                    report
                        .kept
                        .get(position - report.work.len())
                        .and_then(|item| item["allocated"].as_u64())
                        .unwrap_or(0)
                }
            }
        }
    }

    fn rest_details(&self, next: usize, rest: &mut Value) {
        if let ResultRows::Insights(rows) = &self.rows {
            let findings = &rows.findings[next.min(rows.findings.len())..];
            let unexplained = &rows.unexplained[next.saturating_sub(rows.findings.len())..];
            let allocated: u64 = findings
                .iter()
                .map(|finding| finding.summary_allocated)
                .sum();
            let (safe, review) = findings.iter().fold((0, 0), |(safe, review), finding| {
                if finding.cleanup() {
                    (safe + finding.reclaimable, review)
                } else {
                    (safe, review + finding.reclaimable)
                }
            });
            let unexplained_allocated: u64 = unexplained.iter().map(|row| row.allocated).sum();
            rest["reclaimable_safe"] = json!(safe);
            rest["reclaimable_needs_review"] = json!(review);
            rest["findings"] = json!({"count": findings.len(), "allocated": allocated, "allocated_h": human(allocated)});
            rest["unexplained"] = json!({"count": unexplained.len(), "allocated": unexplained_allocated, "allocated_h": human(unexplained_allocated)});
            let outside_list = rows.unexplained_remainder.json();
            if outside_list["allocated"]
                .as_u64()
                .is_some_and(|bytes| bytes > 0)
            {
                rest["unexplained"]["outside_list"] = outside_list;
            }
        }
        if let ResultRows::Placement(report) = &self.rows {
            let work = &report.work[next.min(report.work.len())..];
            let next = next.saturating_sub(report.work.len());
            let kept = &report.kept[next.min(report.kept.len())..];
            let next = next.saturating_sub(report.kept.len());
            let observations = &report.observations[next.min(report.observations.len())..];
            let work_allocated: u64 = work
                .iter()
                .map(|row| row["subject"]["allocated"].as_u64().unwrap_or(0))
                .sum();
            let kept_allocated: u64 = kept
                .iter()
                .map(|row| row["allocated"].as_u64().unwrap_or(0))
                .sum();
            let observed: u64 = observations
                .iter()
                .map(|row| row["allocated"].as_u64().unwrap_or(0))
                .sum();
            rest["work"] = json!({"count": work.len() + kept.len(), "allocated": work_allocated + kept_allocated,
                                 "allocated_h": human(work_allocated + kept_allocated), "kept_count": kept.len()});
            rest["observations"] = json!({"count": observations.len(), "observed_allocated": observed, "observed_allocated_h": human(observed)});
        }
    }

    fn row(&self, position: usize, location_limit: usize) -> (&'static str, Value) {
        match &self.rows {
            ResultRows::Nodes(rows) => ("items", rows[position].json(self.index, self.reference)),
            ResultRows::Types(rows) => ("items", rows[position].json()),
            ResultRows::Explain(evidence, rules) => {
                if let Some(path) = evidence.links.get(position) {
                    return ("hardlink_paths", path.clone());
                }
                let position = position - evidence.links.len();
                if let Some(sample) = evidence.outside_sample.get(position) {
                    return ("outside_hardlinks", sample.clone());
                }
                (
                    "rules",
                    rules[position - evidence.outside_sample.len()].clone(),
                )
            }
            ResultRows::Insights(rows) => {
                if let Some(finding) = rows.findings.get(position) {
                    return (
                        "findings",
                        finding.json(self.index, self.reference, location_limit),
                    );
                }
                (
                    "unexplained",
                    rows.unexplained[position - rows.findings.len()].json(self.index),
                )
            }
            ResultRows::Placement(report) => {
                if let Some(item) = report.work.get(position) {
                    return ("work", placement_view::row("work", item));
                }
                let position = position - report.work.len();
                if let Some(item) = report.kept.get(position) {
                    return ("kept", placement_view::row("kept", item));
                }
                let position = position - report.kept.len();
                (
                    "observations",
                    placement_view::row("observations", &report.observations[position]),
                )
            }
        }
    }
}

fn resolve_path(index: &dyn Index, path: &str) -> Result<NodeId, Error> {
    let mut components = path
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .peekable();
    if let Some(&volume) = components.peek() {
        if volume.ends_with(':') {
            if !volume.eq_ignore_ascii_case(&index.meta().volume) {
                return Err(Error::new(
                    "PATH_NOT_FOUND",
                    format!("{path} is outside the selected volume."),
                    format!(
                        "Use --volume {volume} to query that volume, or query {}.",
                        index.path(index.root())
                    ),
                ));
            }
            components.next();
        }
    }
    let mut normalized = Vec::new();
    for component in components {
        match component {
            "." => {}
            ".." => {
                normalized.pop();
            }
            _ => normalized.push(component),
        }
    }
    let mut closest = index.root();
    for name in normalized {
        let Some(next) = index.child(closest, name) else {
            return Err(Error::new(
                "PATH_NOT_FOUND",
                format!("Path not found in the snapshot: {path}."),
                format!("Nearest existing path: {}", index.path(closest)),
            ));
        };
        closest = next;
    }
    Ok(closest)
}

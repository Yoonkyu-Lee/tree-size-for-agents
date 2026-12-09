//! 명령줄 해석과 JSON 출력 봉투. 계약은 work/contract.md. (W2)

mod args;
mod help;
mod output;

use std::io::Write;
use std::panic::{self, AssertUnwindSafe};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use crate::drives::{self, Drive};
use crate::index::{flags, Index, NodeId};
use crate::insights;
use crate::job::{self, JobError, Phase, Status};
use crate::placement;
use crate::query::presentation::{age_days, human, now, utc};
use crate::query::{self, NodeRow, TypeRow};
use args::{Command, Options};
use output::{Cursor, Frame, Rows};

pub fn run() -> i32 {
    let args: Vec<_> = match std::env::args_os()
        .skip(1)
        .map(|arg| arg.into_string())
        .collect()
    {
        Ok(args) => args,
        Err(_) => return emit(Err(Error::bad("Arguments must be valid Unicode.")), false),
    };
    panic::set_hook(Box::new(|_| {}));
    match panic::catch_unwind(AssertUnwindSafe(|| {
        if args.first().is_some_and(|arg| arg == "__scan") {
            return job::run_worker(&args[1..]);
        }
        let pretty = args.iter().any(|arg| arg == "--pretty");
        match help::text(&args) {
            Ok(Some(help)) => {
                i32::from(std::io::stdout().lock().write_all(help.as_bytes()).is_err())
            }
            Ok(None) => emit(args::parse(&args).and_then(execute), pretty),
            Err(error) => emit(Err(error), pretty),
        }
    })) {
        Ok(code) => code,
        Err(_) => emit(Err(Error::internal("The command panicked.")), false),
    }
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
    let (code, bytes) = response(result, pretty);
    if std::io::stdout().lock().write_all(&bytes).is_err() {
        1
    } else {
        code
    }
}

fn response(result: Result<Vec<u8>, Error>, pretty: bool) -> (i32, Vec<u8>) {
    match result {
        Ok(bytes) => (0, bytes),
        Err(error) => {
            let value = json!({"ok": false, "error": {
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

fn execute(options: Options) -> Result<Vec<u8>, Error> {
    let volume = format!("{}:", options.volume);
    let frame = |snapshot, data| Frame {
        snapshot,
        data,
        max_bytes: options.max_bytes,
        pretty: options.pretty,
    };
    match options.command {
        Command::Scan { backend, wait } => {
            let ticket =
                job::start(&volume, backend).map_err(|error| job_error(error, &volume, true))?;
            let mut data = json!({"volume": volume, "scan_id": ticket.scan_id, "already_running": ticket.already_running});
            if wait {
                let status = wait_for(&volume, &ticket.scan_id)?;
                data["status"] = status_json(&status);
            }
            return frame(Value::Null, data).encode();
        }
        Command::Status => {
            let status = job::status(&volume).map_err(|error| job_error(error, &volume, true))?;
            let snapshot = status.latest_snapshot_id.as_ref().map(|id| {
                let mut snapshot = json!({"id": id, "volume": volume});
                set_freshness(
                    &mut snapshot,
                    status.latest_snapshot_at,
                    &volume,
                    refreshing(&status.phase),
                );
                snapshot
            });
            return frame(snapshot.unwrap_or(Value::Null), status_json(&status)).encode();
        }
        Command::Drives => {
            return drive_page(
                &options,
                drives::list_excluding(&options.exclude).map_err(Error::internal)?,
            );
        }
        _ => {}
    }
    let index = job::open_latest(&volume).map_err(|error| job_error(error, &volume, false))?;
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
        )
    } else {
        execute_query(index.as_ref(), &options, refreshing(&status.phase), None)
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
    fn row(&self, position: usize, _compact: bool) -> (&'static str, Value) {
        ("items", placement::drive_json(&self.0[position]))
    }
}

fn drive_page(options: &Options, mut drives: Vec<Drive>) -> Result<Vec<u8>, Error> {
    drives.sort_unstable_by(|a, b| a.letter.cmp(&b.letter));
    let generation = format!("drives-{:016x}", placement::target_identity(&drives));
    let cursor = query_cursor(options, &generation)?;
    let rows = DriveRows(drives);
    Frame {
        snapshot: Value::Null,
        data: json!({"items": [], "drive_count": rows.len()}),
        max_bytes: options.max_bytes,
        pretty: options.pretty,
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
        "latest_snapshot_id": status.latest_snapshot_id,
        "latest_snapshot_at": status.latest_snapshot_at.and_then(utc),
    })
}

fn refreshing(phase: &Phase) -> bool {
    matches!(phase, Phase::Scanning | Phase::Building)
}

fn set_freshness(snapshot: &mut Value, observed_at: Option<i64>, volume: &str, refreshing: bool) {
    let observed_at = observed_at.filter(|&timestamp| timestamp != 0);
    let age_s = observed_at.map(|timestamp| now().saturating_sub(timestamp).max(0));
    snapshot["observed_at"] = json!(observed_at.and_then(utc));
    snapshot["age_s"] = json!(age_s);
    snapshot["refreshing"] = json!(refreshing);
    if age_s.is_some_and(|age| age >= 86_400) {
        snapshot["stale"] = json!(true);
        let next = if refreshing { "status" } else { "scan" };
        snapshot["hint"] = json!(format!("tsa {next} {volume}"));
    }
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
        args::parse(args).and_then(|options| execute_query(index, &options, refreshing, None)),
        false,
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
        args::parse(args).and_then(|options| execute_query(index, &options, false, Some(input))),
        false,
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
    let generation = placement.as_ref().map_or_else(
        || snapshot_id.clone(),
        |input| {
            format!(
                "{snapshot_id}:{:016x}:{}",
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
    let volume_used = meta.volume_size.saturating_sub(meta.volume_free);
    let allocated = index.stat(index.root()).allocated;
    let unobserved = i128::from(volume_used) - i128::from(allocated);
    let unobserved = unobserved.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
    let mut snapshot = json!({
        "id": snapshot_id,
        "volume": meta.volume,
        "volume_guid": meta.volume_guid,
        "backend": meta.backend,
        "gaps": {
            "count": meta.gaps.len(),
            "sample": meta.gaps.iter().take(3).map(|gap| json!({"path": gap.path, "reason": gap.reason})).collect::<Vec<_>>(),
        },
        "volume_used": volume_used,
        "volume_used_h": human(volume_used),
        "unobserved": unobserved,
        "unobserved_h": if unobserved < 0 { format!("-{}", human(unobserved.unsigned_abs())) } else { human(unobserved as u64) },
    });
    set_freshness(
        &mut snapshot,
        Some(meta.finished_at),
        &meta.volume,
        is_refreshing,
    );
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
        Command::Insights { category, min_size } => {
            data.as_object_mut()
                .expect("query data is an object")
                .remove("items");
            data["findings"] = json!([]);
            data["unexplained"] = json!([]);
            let findings =
                insights::collect(index, scope, category.as_deref(), *min_size, reference)
                    .map_err(Error::internal)?;
            if cursor.offset == 0 {
                data["summary"] = findings.summary(index);
            }
            (ResultRows::Insights(findings), usize::MAX)
        }
        Command::Placement { min_size, target } => {
            let input = placement
                .ok_or_else(|| Error::bad("Placement requires connected drive information."))?;
            let report = placement::plan(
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
            data.as_object_mut()
                .expect("query data is an object")
                .remove("items");
            data["work"] = json!([]);
            data["kept"] = json!([]);
            data["observations"] = json!([]);
            data["target_candidates"] = json!([]);
            data["total_frees"] = json!(report.total_frees);
            data["total_frees_h"] = json!(human(report.total_frees));
            if cursor.offset == 0 {
                data["summary"] = report.summary.clone();
            }
            if let Some(churn) = &report.churn {
                data["churn"] = churn.clone();
            }
            data["work_count"] = json!(report.work.len());
            data["observation_count"] = json!(report.observations.len());
            data["target_candidate_count"] = json!(report.candidates.len());
            let mut recommendations = std::collections::BTreeMap::new();
            for item in &report.work {
                if let Some(kind) = item["recommendation"].as_str() {
                    *recommendations.entry(kind).or_insert(0) += 1;
                }
            }
            if !report.kept.is_empty() {
                recommendations.insert("keep_on_ssd", report.kept.len());
            }
            data["recommendation_counts"] = json!(recommendations);
            let mut observation_counts = std::collections::BTreeMap::new();
            for item in &report.observations {
                if let Some(kind) = item["kind"].as_str() {
                    *observation_counts.entry(kind).or_insert(0) += 1;
                }
            }
            data["observation_counts"] = json!(observation_counts);
            (ResultRows::Placement(report), usize::MAX)
        }
        Command::Scan { .. } | Command::Status | Command::Drives => {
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
    }
    .paginate(&rows, rows.len().min(limit), cursor)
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
                report.work.len()
                    + report.kept.len()
                    + report.observations.len()
                    + report.candidates.len()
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
                |finding| finding.allocated,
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
            let allocated: u64 = findings.iter().map(|finding| finding.allocated).sum();
            let reclaimable: u64 = findings.iter().map(|finding| finding.reclaimable).sum();
            let unexplained_allocated: u64 = unexplained.iter().map(|row| row.allocated).sum();
            rest["reclaimable"] = json!(reclaimable);
            rest["reclaimable_h"] = json!(human(reclaimable));
            rest["findings"] = json!({"count": findings.len(), "allocated": allocated, "allocated_h": human(allocated)});
            rest["unexplained"] = json!({"count": unexplained.len(), "allocated": unexplained_allocated, "allocated_h": human(unexplained_allocated)});
        }
        if let ResultRows::Placement(report) = &self.rows {
            let work = &report.work[next.min(report.work.len())..];
            let next = next.saturating_sub(report.work.len());
            let kept = &report.kept[next.min(report.kept.len())..];
            let next = next.saturating_sub(report.kept.len());
            let observations = &report.observations[next.min(report.observations.len())..];
            let targets = &report.candidates[next.saturating_sub(report.observations.len())..];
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
            rest["target_candidates"] = json!({"count": targets.len()});
        }
    }

    fn row(&self, position: usize, compact: bool) -> (&'static str, Value) {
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
                    let limit = if compact { 1 } else { 3 };
                    return ("findings", finding.json(self.index, self.reference, limit));
                }
                (
                    "unexplained",
                    rows.unexplained[position - rows.findings.len()].json(self.index),
                )
            }
            ResultRows::Placement(report) => {
                if let Some(item) = report.work.get(position) {
                    let mut item = item.clone();
                    if compact {
                        if let Some(locations) = item["locations"].as_array_mut() {
                            locations.truncate(1);
                        }
                    }
                    return ("work", item);
                }
                let position = position - report.work.len();
                if let Some(item) = report.kept.get(position) {
                    let mut item = item.clone();
                    item.as_object_mut().expect("kept item").remove("allocated");
                    return ("kept", item);
                }
                let position = position - report.kept.len();
                if let Some(observation) = report.observations.get(position) {
                    return ("observations", observation.clone());
                }
                (
                    "target_candidates",
                    report.candidates[position - report.observations.len()].clone(),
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

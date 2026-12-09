//! 명령줄 해석과 JSON 출력 봉투. 계약은 work/contract.md. (W2)

mod args;
mod output;

use std::io::Write;
use std::panic::{self, AssertUnwindSafe};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use crate::index::{flags, Index, NodeId};
use crate::insights;
use crate::job::{self, JobError, Phase, Status};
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
        emit(args::parse(&args).and_then(execute), pretty)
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
    let (bytes, code) = match result {
        Ok(bytes) => (bytes, 0),
        Err(error) => {
            let value = json!({"ok": false, "error": {
                "code": error.code, "message": error.message, "hint": error.hint,
            }});
            let code = if error.code == "BAD_ARGS" { 2 } else { 1 };
            match output::serialize(&value, pretty) {
                Ok(bytes) => (bytes, code),
                Err(_) => return 1,
            }
        }
    };
    if std::io::stdout().lock().write_all(&bytes).is_err() {
        1
    } else {
        code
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
            let snapshot = status.latest_snapshot_id.as_ref().map(|id| json!({
                "id": id,
                "volume": volume,
                "observed_at": status.latest_snapshot_at.and_then(utc),
                "age_s": status.latest_snapshot_at.map(|timestamp| now().saturating_sub(timestamp).max(0)),
                "refreshing": refreshing(&status.phase),
            }));
            return frame(snapshot.unwrap_or(Value::Null), status_json(&status)).encode();
        }
        _ => {}
    }
    let index = job::open_latest(&volume).map_err(|error| job_error(error, &volume, false))?;
    let status = job::status(&volume).map_err(|error| job_error(error, &volume, false))?;
    execute_query(index.as_ref(), &options, refreshing(&status.phase))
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
            format!("Run tsa scan {volume}."),
        ),
        JobError::Io(message) if scan => {
            Error::new("SCAN_FAILED", message, format!("Run tsa status {volume}."))
        }
        JobError::Io(message) => Error::internal(message),
    }
}

/// Run a query against a supplied snapshot using the same parser and output as the executable.
pub fn query_snapshot(index: &dyn Index, args: &[String], refreshing: bool) -> (i32, Vec<u8>) {
    match args::parse(args).and_then(|options| execute_query(index, &options, refreshing)) {
        Ok(bytes) => (0, bytes),
        Err(err) => {
            let value = json!({"ok": false, "error": {
                "code": err.code, "message": err.message, "hint": err.hint,
            }});
            let code = if err.code == "BAD_ARGS" { 2 } else { 1 };
            (
                code,
                output::serialize(&value, false).expect("error envelope is valid JSON"),
            )
        }
    }
}

fn execute_query(
    index: &dyn Index,
    options: &Options,
    is_refreshing: bool,
) -> Result<Vec<u8>, Error> {
    let meta = index.meta();
    let snapshot_id = &meta.snapshot_id;
    let cursor = if let Some(encoded) = &options.cursor {
        let cursor = Cursor::decode(encoded)?;
        if cursor.snapshot != *snapshot_id {
            return Err(Error::new(
                "CURSOR_STALE",
                "The cursor refers to a different snapshot.",
                "Run the query again without --cursor.",
            ));
        }
        if cursor.fingerprint != options.fingerprint {
            return Err(Error::bad(
                "The cursor belongs to a different query. Repeat its original arguments.",
            ));
        }
        cursor
    } else {
        Cursor {
            snapshot: snapshot_id.clone(),
            fingerprint: options.fingerprint,
            offset: 0,
        }
    };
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
    let snapshot = json!({
        "id": snapshot_id,
        "volume": meta.volume,
        "observed_at": utc(meta.finished_at),
        "age_s": (meta.finished_at != 0).then(|| now().saturating_sub(meta.finished_at).max(0)),
        "backend": meta.backend,
        "refreshing": is_refreshing,
        "gaps": {
            "count": meta.gaps.len(),
            "sample": meta.gaps.iter().take(3).map(|gap| json!({"path": gap.path, "reason": gap.reason})).collect::<Vec<_>>(),
        },
        "volume_used": volume_used,
        "volume_used_h": human(volume_used),
        "unobserved": unobserved,
        "unobserved_h": if unobserved < 0 { format!("-{}", human(unobserved.unsigned_abs())) } else { human(unobserved as u64) },
    });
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
            (ResultRows::Insights(findings), usize::MAX)
        }
        Command::Scan { .. } | Command::Status => {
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

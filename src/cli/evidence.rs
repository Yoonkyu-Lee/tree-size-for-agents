use std::panic::{self, AssertUnwindSafe};

use serde_json::{json, Value};

use crate::journal::{self, Entry};
use crate::query::presentation::{human, now};

use super::{args, exclusion, execute, output::Frame, response, write_stdout, Error};

pub(super) fn run(args: &[String], pretty: bool) -> i32 {
    let id = if std::env::var("TSA_NO_JOURNAL").as_deref() == Ok("1") {
        None
    } else {
        panic::catch_unwind(journal::next_id).ok()
    };
    let mut volume_guid = String::new();
    let result = panic::catch_unwind(AssertUnwindSafe(|| {
        if args.first().is_some_and(|arg| arg == "exclude") {
            exclusion::command(&args[1..], pretty, id.as_deref())
        } else {
            args::parse(args)
                .and_then(|options| execute(options, id.as_deref(), &[], &mut volume_guid))
        }
    }))
    .unwrap_or_else(|_| Err(Error::internal("The command panicked.")));
    let (code, bytes) = response(result, pretty, id.as_deref());
    if !write_stdout(&bytes) {
        return 1;
    }
    if let Some(id) = id {
        if let Ok(entry) = to_entry(id, args, code, &bytes, volume_guid) {
            let _ = panic::catch_unwind(|| journal::record(&entry));
        }
    }
    code
}

fn to_entry(
    id: String,
    args: &[String],
    exit_code: i32,
    bytes: &[u8],
    volume_guid: String,
) -> Result<Entry, serde_json::Error> {
    let value: Value = serde_json::from_slice(bytes)?;
    let snapshot = &value["snapshot"];
    Ok(Entry {
        id,
        at: now(),
        args: args.to_vec(),
        exit_code,
        snapshot_id: snapshot["id"].as_str().unwrap_or_default().to_owned(),
        volume_guid: snapshot["volume_guid"]
            .as_str()
            .map_or(volume_guid, str::to_owned),
        response: String::from_utf8_lossy(bytes).into_owned(),
    })
}

pub(super) fn command(args: &[String]) -> Result<Vec<u8>, Error> {
    let mut limit = None;
    let mut pretty = false;
    let mut clear = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pretty" if !pretty => pretty = true,
            "clear" if !clear => clear = true,
            "--limit" if limit.is_none() => {
                limit = Some(parse_limit(args.next().map(String::as_str))?);
            }
            arg if arg.starts_with("--limit=") && limit.is_none() => {
                limit = Some(parse_limit(arg.split_once('=').map(|(_, value)| value))?);
            }
            _ => {
                return Err(Error::bad(
                    "Use tsa journal [--limit N] or tsa journal clear.",
                ))
            }
        }
    }
    let data = if clear {
        if limit.is_some() {
            return Err(Error::bad("--limit applies only to listing evidence."));
        }
        journal::clear().map_err(Error::internal)?;
        json!({"cleared": true})
    } else {
        let entries = journal::list(None, limit.unwrap_or(20));
        let items: Vec<_> = entries
            .into_iter()
            .map(|entry| {
                let value: Value = serde_json::from_str(&entry.response).unwrap_or(Value::Null);
                json!({
                    "id": entry.id,
                    "at": entry.at,
                    "args": entry.args,
                    "exit_code": entry.exit_code,
                    "snapshot_id": entry.snapshot_id,
                    "volume_guid": entry.volume_guid,
                    "summary": summary(&value),
                })
            })
            .collect();
        json!({"items": items})
    };
    Frame {
        snapshot: Value::Null,
        data,
        max_bytes: usize::MAX,
        pretty,
        evidence_id: None,
    }
    .encode()
}

fn parse_limit(value: Option<&str>) -> Result<usize, Error> {
    value
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|limit| (1..=500).contains(limit))
        .ok_or_else(|| Error::bad("--limit expects an integer from 1 to 500."))
}

fn summary(value: &Value) -> String {
    if let Some(error) = value["error"]["code"].as_str() {
        return error.to_owned();
    }
    let data = &value["data"];
    if let Some(bytes) = data["summary"]["headline"]["cleanup_safe"]
        .as_u64()
        .or_else(|| data["summary"]["headline"]["reclaimable_safe"].as_u64())
    {
        return format!("{} from safe findings", human(bytes));
    }
    if let Some(bytes) = data["total_frees"]
        .as_u64()
        .or_else(|| data["summary"]["total_reclaimable"].as_u64())
    {
        return format!("{} reclaimable", human(bytes));
    }
    if let Some(phase) = data["phase"].as_str() {
        return phase.to_owned();
    }
    if let Some(items) = data["items"].as_array() {
        return format!("{} rows shown", items.len());
    }
    if let Some(bytes) = data["stat"]["allocated"].as_u64() {
        return format!("{} allocated", human(bytes));
    }
    if data["scan_id"].is_string() {
        return "Scan requested".to_owned();
    }
    "Query completed".to_owned()
}

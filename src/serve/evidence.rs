use std::iter::once;

use super::volume_key;
use crate::{job, journal::Entry};
use serde_json::{json, Value};

pub(super) fn summary(entry: &Entry) -> Value {
    json!({
        "id": entry.id, "at": entry.at, "args": entry.args, "exit_code": entry.exit_code,
        "snapshot_id": entry.snapshot_id, "volume_guid": entry.volume_guid,
    })
}

pub(crate) fn excluded(entry: &Entry, response: &Value, exclude: &[String]) -> bool {
    // Rejection envelopes report what the CLI refused. Their arguments do
    // not constitute an observation of the excluded volume.
    if entry.exit_code != 0 && response["ok"].as_bool() == Some(false) {
        return false;
    }
    let excluded = |letter: char| {
        let volume = format!("{letter}:");
        exclude.contains(&volume)
    };
    let command = entry.args.first().map(String::as_str);
    let data = &response["data"];
    if command == Some("journal") && array(&data["items"]).next().is_some() {
        // A saved listing includes summaries of other responses. Their full
        // original responses may have expired, so use the recorded exclusions.
        return exclude.iter().any(|current| {
            !array(&data["excluded_volumes"]).any(|saved| saved.as_str() == Some(current))
        });
    }
    let mut args = entry.args.iter();
    let mut excluded_arg = false;
    while let Some(arg) = args.next() {
        if arg == "--exclude" {
            args.next();
        } else if !arg.starts_with("--exclude=") && path_volume(arg).is_some_and(excluded) {
            excluded_arg = true;
            break;
        }
    }
    excluded_arg
        || volume(&response["snapshot"]["volume"]).is_some_and(excluded)
        || volume(&response["data"]["volume"]).is_some_and(excluded)
        || response["data"]["path"]
            .as_str()
            .and_then(path_volume)
            .is_some_and(excluded)
        || (command == Some("drives")
            && array(&response["data"]["items"])
                .any(|row| volume(&row["letter"]).is_some_and(excluded)))
        || targets(response).filter_map(target_letter).any(excluded)
}

pub(super) fn details(entry: &Entry, response: Value, exclude: &[String]) -> Value {
    let current = if response["ok"].as_bool() == Some(false) {
        Current::default()
    } else {
        current(entry, &response, |volume, guid| {
            connected(volume, guid, exclude)
        })
    };
    let mut item = summary(entry);
    item["response"] = response;
    item["now"] = json!({
        "snapshot_available": current.snapshot_available,
        "latest_snapshot_id": current.latest_snapshot_id,
        "volume_connected": current.volume_connected,
    });
    item
}

#[derive(Debug, Default)]
struct Current {
    snapshot_available: Option<bool>,
    latest_snapshot_id: Option<String>,
    volume_connected: Option<bool>,
}

struct Mounted {
    letter: String,
}

fn current(
    entry: &Entry,
    response: &Value,
    resolve: impl Fn(Option<char>, &str) -> Option<Mounted>,
) -> Current {
    let source_letter = volume(&response["snapshot"]["volume"])
        .or_else(|| volume(&response["data"]["volume"]))
        .or_else(|| response["data"]["path"].as_str().and_then(path_volume));
    let source_guid = entry.volume_guid.as_str();
    let source = if source_letter.is_some() || !source_guid.is_empty() {
        resolve(source_letter, source_guid)
    } else {
        None
    };
    let connection = if let Some(letter) = targets(response).find_map(target_letter) {
        let guid = targets(response)
            .filter(|target| target_letter(target) == Some(letter))
            .find_map(|target| target["volume_guid"].as_str())
            .unwrap_or_default();
        Some(resolve(Some(letter), guid).is_some())
    } else if source_letter.is_some() || !source_guid.is_empty() {
        Some(source.is_some())
    } else {
        None
    };
    let same_volume = |index: &dyn crate::index::Index| {
        source_guid.is_empty() || same_guid(&index.meta().volume_guid, source_guid)
    };
    let latest = source
        .as_ref()
        .and_then(|mounted| job::open_latest(&mounted.letter).ok())
        .filter(|index| same_volume(index.as_ref()));
    let retained_available = || {
        source
            .as_ref()
            .and_then(|mounted| job::open(&mounted.letter, &entry.snapshot_id).ok())
            .is_some_and(|index| {
                same_volume(index.as_ref()) && index.meta().snapshot_id == entry.snapshot_id
            })
    };
    Current {
        snapshot_available: (!entry.snapshot_id.is_empty()).then(|| {
            latest
                .as_ref()
                .is_some_and(|index| index.meta().snapshot_id == entry.snapshot_id)
                || retained_available()
        }),
        latest_snapshot_id: latest.map(|index| index.meta().snapshot_id.clone()),
        volume_connected: connection,
    }
}

fn connected(letter: Option<char>, guid: &str, exclude: &[String]) -> Option<Mounted> {
    #[cfg(windows)]
    {
        let mask = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
        let keys = letter
            .into_iter()
            .chain(('A'..='Z').filter(|key| !guid.is_empty() && Some(*key) != letter));
        for key in keys {
            let volume = format!("{key}:");
            if mask & (1 << (key as u8 - b'A')) == 0 || exclude.contains(&volume) {
                continue;
            }
            let Some(actual) = crate::scan::windows::volume_guid(&volume).ok() else {
                continue;
            };
            if guid.is_empty() || same_guid(&actual, guid) {
                return Some(Mounted { letter: volume });
            }
        }
    }
    let _ = (letter, guid, exclude);
    None
}

fn same_guid(left: &str, right: &str) -> bool {
    left.trim_end_matches('\\')
        .eq_ignore_ascii_case(right.trim_end_matches('\\'))
}

fn array(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn volume(value: &Value) -> Option<char> {
    volume_key(value.as_str()?)
}

fn path_volume(path: &str) -> Option<char> {
    let (_, arg) = path
        .split_once('=')
        .filter(|(key, _)| key.starts_with("--"))
        .unwrap_or(("", path));
    let arg = arg.strip_prefix(r"\\?\").unwrap_or(arg);
    let mut bytes = arg.bytes();
    let first = bytes.next()?.to_ascii_uppercase();
    (first.is_ascii_uppercase() && bytes.next() == Some(b':')).then_some(char::from(first))
}

fn targets(response: &Value) -> impl Iterator<Item = &Value> {
    let data = &response["data"];
    array(&data["work"])
        .chain(once(&data["item"]))
        .chain(once(&data["summary"]["highlights"]["largest_review"]))
        .flat_map(|item| {
            [&item["target"], &item["if_yes"]["target"]]
                .into_iter()
                .chain(array(&item["alternatives"]).map(|option| &option["target"]))
        })
        .chain(array(&response["target_candidates"]))
        .chain(array(&data["target_candidates"]))
}

fn target_letter(target: &Value) -> Option<char> {
    volume(target).or_else(|| volume(&target["letter"]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detached_placement_keeps_historical_destination() {
        let entry = Entry {
            id: "ev-fixture".into(),
            at: 1,
            args: vec!["placement".into(), "C:/".into()],
            exit_code: 0,
            snapshot_id: "old".into(),
            volume_guid: "source-guid".into(),
            response: String::new(),
        };
        let response = json!({
            "snapshot": {"volume": "C:"},
            "data": {"work": [{"target": {"letter": "D:", "volume_guid": "destination-guid", "free": 129}}]}
        });
        let state = current(&entry, &response, |letter, guid| {
            if letter == Some('D') {
                assert_eq!(guid, "destination-guid");
            }
            None
        });
        assert_eq!(state.volume_connected, Some(false));
        assert_eq!(state.snapshot_available, Some(false));
        assert_eq!(response["data"]["work"][0]["target"]["free"], 129);
        assert!(excluded(&entry, &response, &["D:".into()]));
        assert!(!excluded(&entry, &response, &["E:".into()]));
        let compact = json!({
            "snapshot": {"volume": "C:"},
            "data": {"work": [{"if_yes": {"target": "D:"}}]}
        });
        assert!(excluded(&entry, &compact, &["D:".into()]));
        assert!(!excluded(&entry, &compact, &["E:".into()]));
    }

    #[test]
    fn exclusion_rejection_remains_available_as_evidence() {
        let entry = Entry {
            id: "ev-fixture".into(),
            at: 1,
            args: vec!["scan".into(), "D:".into()],
            exit_code: 1,
            snapshot_id: String::new(),
            volume_guid: String::new(),
            response: String::new(),
        };
        let response = json!({"ok": false, "error": {"code": "VOLUME_EXCLUDED", "message": "Volume D: is excluded."}});
        let exclude = vec!["D:".into(), "E:".into()];
        assert!(!excluded(&entry, &response, &exclude));
        let evidence = details(&entry, response.clone(), &exclude);
        assert_eq!(evidence["response"], response);
        assert!(evidence["now"]["volume_connected"].is_null());
        assert!(excluded(
            &entry,
            &json!({"ok": true, "data": {"volume": "D:"}}),
            &exclude
        ));
    }

    #[test]
    fn saved_journal_listing_respects_exclusions_added_since_recording() {
        let entry = Entry {
            id: "ev-fixture".into(),
            at: 1,
            args: vec!["journal".into()],
            exit_code: 0,
            snapshot_id: String::new(),
            volume_guid: String::new(),
            response: String::new(),
        };
        let response = json!({"ok": true, "data": {
            "items": [{"args": ["top", "relative-path"]}],
            "excluded_volumes": ["E:"]
        }});
        assert!(!excluded(&entry, &response, &["E:".into()]));
        assert!(excluded(&entry, &response, &["D:".into(), "E:".into()]));
    }
}

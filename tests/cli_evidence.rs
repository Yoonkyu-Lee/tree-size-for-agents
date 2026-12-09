use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;
use tsa::cli::run_readonly;

fn readonly(args: &[&str], excluded: &[&str]) -> (i32, Value) {
    let args: Vec<_> = args.iter().map(|value| (*value).to_owned()).collect();
    let excluded: Vec<_> = excluded.iter().map(|value| (*value).to_owned()).collect();
    let (code, bytes) = run_readonly(&args, &excluded);
    (code, serde_json::from_slice(&bytes).unwrap())
}

#[test]
fn readonly_api_rejects_mutation_excluded_volumes_and_excessive_output() {
    for (args, excluded, expected_code, expected_error) in [
        (&["scan", "C:"][..], &["E:"][..], 2, "BAD_ARGS"),
        (&["scan", "C:", "--incremental"], &["E:"], 2, "BAD_ARGS"),
        (&["journal", "clear"], &["E:"], 2, "BAD_ARGS"),
        (&["top", "C:/"], &["C:", "E:"], 1, "VOLUME_EXCLUDED"),
        (
            &["placement", "C:/", "--target", "D:"],
            &["D:", "E:"],
            1,
            "VOLUME_EXCLUDED",
        ),
        (
            &["status", "C:", "--max-bytes", "262145"],
            &["E:"],
            2,
            "BAD_ARGS",
        ),
    ] {
        let (code, value) = readonly(args, excluded);
        assert_eq!(code, expected_code, "{value}");
        assert_eq!(value["error"]["code"], expected_error);
        assert!(value["evidence_id"].is_null());
    }
}

#[cfg(windows)]
#[test]
fn configured_exclusion_blocks_scan_status_queries_and_placement_targets() {
    let isolated = isolated_store();
    let added = command(&isolated, &["exclude", "add", "d:"], true);
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stdout)
    );
    let listed = command(&isolated, &["exclude"], true);
    let listed: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(listed["data"]["exclude"], serde_json::json!(["D:"]));
    for args in [
        &["scan", "D:"][..],
        &["status", "D:"],
        &["top", "D:/"],
        &["placement", "C:/", "--target", "D:"],
    ] {
        let output = command(&isolated, args, true);
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(1), "{value}");
        assert_eq!(value["error"]["code"], "VOLUME_EXCLUDED");
        assert_eq!(value["error"]["hint"], "tsa exclude remove D:");
    }
    let flag = command(&isolated, &["status", "C:", "--exclude", "C:"], true);
    let flag: Value = serde_json::from_slice(&flag.stdout).unwrap();
    assert_eq!(flag["error"]["code"], "VOLUME_EXCLUDED");
    let removed = command(&isolated, &["exclude", "remove", "D:"], true);
    assert!(removed.status.success());
    let removed: Value = serde_json::from_slice(&removed.stdout).unwrap();
    assert_eq!(removed["data"]["exclude"], serde_json::json!([]));
}

#[cfg(windows)]
#[test]
fn records_printed_success_and_error_bytes_without_recording_manage_commands() {
    let isolated = isolated_store();
    let success = command(&isolated, &["status", "C:", "--pretty"], false);
    let problem = command(&isolated, &["top", "C:/"], false);
    assert!(success.status.success());
    assert_eq!(problem.status.code(), Some(1));
    for output in [success, problem] {
        let body: Value = serde_json::from_slice(&output.stdout).unwrap();
        let id = body["evidence_id"].as_str().expect("logged response ID");
        let path = std::fs::read_dir(isolated.join("tsa").join("journal"))
            .unwrap()
            .filter_map(Result::ok)
            .find(|file| {
                file.file_name()
                    .to_string_lossy()
                    .ends_with(&format!("-{id}.json"))
            })
            .unwrap()
            .path();
        let entry: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(entry["id"], id);
        assert_eq!(
            entry["response"].as_str().unwrap().as_bytes(),
            output.stdout.as_slice()
        );
        assert_eq!(entry["exit_code"], output.status.code().unwrap());
    }
    let unlogged = command(&isolated, &["status", "C:"], true);
    let unlogged: Value = serde_json::from_slice(&unlogged.stdout).unwrap();
    assert!(unlogged["evidence_id"].is_null());
    assert!(command(&isolated, &["help"], false).status.success());
    let recent = command(&isolated, &["journal", "--limit", "5"], false);
    let recent: Value = serde_json::from_slice(&recent.stdout).unwrap();
    assert!(recent["evidence_id"].is_null());
    assert_eq!(recent["data"]["items"].as_array().unwrap().len(), 2);
    assert!(command(&isolated, &["journal", "clear"], false)
        .status
        .success());
    let recent = command(&isolated, &["journal"], false);
    let recent: Value = serde_json::from_slice(&recent.stdout).unwrap();
    assert_eq!(recent["data"]["items"].as_array().unwrap().len(), 0);
}

#[cfg(windows)]
fn isolated_store() -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let isolated = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("tsa-w2-evidence-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&isolated).unwrap();
    isolated
}

#[cfg(windows)]
fn command(local: &PathBuf, args: &[&str], disable: bool) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tsa"))
        .args(args)
        .env("LOCALAPPDATA", local)
        .env("TSA_NO_JOURNAL", if disable { "1" } else { "0" })
        .output()
        .unwrap()
}

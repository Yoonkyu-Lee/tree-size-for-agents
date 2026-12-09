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
        &["status", "--path", "D:/folder"],
        &["scan", "--path", "D:/folder"],
        &["drives", "--volume", "D:"],
        &["top", "D:/"],
        &["placement", "C:/", "--target", "D:"],
    ] {
        let output = command(&isolated, args, true);
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(1), "{value}");
        assert_eq!(value["error"]["code"], "VOLUME_EXCLUDED");
        assert_eq!(
            value["error"]["hint"],
            "This volume is excluded by the user's configuration. Do not remove the exclusion unless the user asks."
        );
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
#[test]
fn mcp_volume_paths_and_validation_errors_use_the_shared_journal() {
    use std::io::Write;
    use std::process::Stdio;

    use serde_json::json;

    let isolated = isolated_store();
    let mut server = Command::new(env!("CARGO_BIN_EXE_tsa"))
        .args(["mcp", "--exclude", "D:", "--exclude", "E:"])
        .env("LOCALAPPDATA", &isolated)
        .env("TSA_NO_JOURNAL", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let cases = [
        ("tsa_status", json!({"path": "C:\\unknown-folder"})),
        ("tsa_scan", json!({"path": "D:\\blocked"})),
        ("tsa_drives", json!({"path": "D:\\blocked"})),
        ("tsa_status", json!({"path": "D:\\blocked", "volume": "C:"})),
        ("tsa_status", json!({"pth": "C:\\"})),
        ("tsa_status", json!([])),
        ("tsa_journal", json!({"limit": 6})),
        ("tsa_help", json!({"topic": "placement"})),
    ];
    let mut input = server.stdin.take().unwrap();
    for (id, (name, arguments)) in cases.into_iter().enumerate() {
        writeln!(
            input,
            "{}",
            json!({
                "id": id, "jsonrpc": "2.0", "method": "tools/call", "params": {
                    "name": name, "arguments": arguments, "_meta": {
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientCapabilities": {}
                    }
                }
            })
        )
        .unwrap();
    }
    drop(input);
    let output = server.wait_with_output().unwrap();
    assert!(output.status.success());
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| {
            let reply: Value = serde_json::from_str(line).unwrap();
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
        })
        .collect();
    assert_eq!(replies.len(), 8);
    assert_eq!(replies[0]["ok"], true);
    assert_eq!(replies[1]["error"]["code"], "VOLUME_EXCLUDED");
    assert_eq!(replies[2]["error"]["code"], "VOLUME_EXCLUDED");
    for reply in &replies[3..6] {
        assert_eq!(reply["error"]["code"], "BAD_ARGS");
        assert!(reply["evidence_id"].is_string());
        assert!(replies[6]["data"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == reply["evidence_id"]));
    }
    let help = replies[7]["data"]["text"].as_str().unwrap();
    assert!(help.contains("tsa_placement {\"path\":\"C:\\\\\",\"item\":\"<id>\"}"));
    assert!(!help.contains("--item"));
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

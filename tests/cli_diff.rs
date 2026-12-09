#![cfg(windows)]

use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

#[test]
fn status_catalog_and_diff_missing_baseline_agree() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let isolated = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("tsa-diff-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&isolated).unwrap();
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_tsa"))
            .args(args)
            .args(["--exclude", "E:"])
            .env("LOCALAPPDATA", &isolated)
            .env("TSA_NO_JOURNAL", "1")
            .output()
            .unwrap();
        let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
        (output.status.code(), answer)
    };
    let (code, status) = run(&["status", "C:"]);
    assert_eq!(code, Some(0), "{status}");
    assert_eq!(status["data"]["snapshots"], serde_json::json!([]));
    let (code, diff) = run(&["diff", "C:/", "--from", "7d"]);
    assert_eq!(code, Some(1), "{diff}");
    assert_eq!(diff["error"]["code"], "NO_BASELINE");
    let hint = diff["error"]["hint"].as_str().unwrap();
    assert!(hint.contains("Retained snapshots: none."));
    assert!(hint.contains("tsa scan C:"));
    let (code, diff) = run(&["diff", "C:/", "--exclude", "C:"]);
    assert_eq!(code, Some(1), "{diff}");
    assert_eq!(diff["error"]["code"], "VOLUME_EXCLUDED");
    std::fs::remove_dir(&isolated).unwrap();
}

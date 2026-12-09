#![cfg(windows)]

use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tsa::journal::{self, Entry};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
            .canonicalize()
            .unwrap();
        let target = repo.join("target");
        let attributes = target.symlink_metadata().unwrap().file_attributes();
        assert_eq!(
            attributes & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
            0
        );
        assert_eq!(target.canonicalize().unwrap(), target);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let folder = target.join(format!("tsa-journal-cli-{}-{nonce}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        Self(folder)
    }

    fn cli(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tsa"));
        command
            .env("LOCALAPPDATA", &self.0)
            .env_remove("TSA_NO_JOURNAL");
        command
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self
            .cli()
            .args(["journal", "clear"])
            .stdout(Stdio::null())
            .status();
        let _ = fs::remove_file(self.0.join("tsa/journal/write.lock"));
        for path in ["tsa/journal", "tsa", ""] {
            let _ = fs::remove_dir(self.0.join(path));
        }
    }
}

#[test]
fn journal_records_concurrent_cli_errors_and_honors_opt_out() {
    let fixture = Fixture::new();
    let writers: Vec<_> = (0..24)
        .map(|ordinal| {
            fixture
                .cli()
                .args(["unknown-test-command", &ordinal.to_string()])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let mut ids = HashSet::new();
    for writer in writers {
        let output = writer.wait_with_output().unwrap();
        let body: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(body["ok"], false);
        assert!(ids.insert(body["evidence_id"].as_str().unwrap().to_owned()));
    }
    let output = fixture
        .cli()
        .env("TSA_NO_JOURNAL", "1")
        .arg("another-unknown-command")
        .output()
        .unwrap();
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(body["evidence_id"].is_null());
    let output = fixture
        .cli()
        .args(["journal", "--limit", "100"])
        .output()
        .unwrap();
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    let stored: HashSet<_> = body["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(stored, ids);
}

#[test]
#[ignore = "measures public journal API latency with 500 persisted records"]
fn measure_full_journal_public_api() {
    const ISOLATED: &str = "TSA_TEST_JOURNAL_PERF_ISOLATED";
    if std::env::var_os(ISOLATED).is_some() {
        let mut times = Vec::new();
        let response = serde_json::json!({"ok": true, "data": "x".repeat(4096)}).to_string();
        for ordinal in 0..550 {
            let start = Instant::now();
            journal::record(&Entry {
                id: journal::next_id(),
                at: ordinal,
                args: vec!["top".into(), "C:/Example".into()],
                exit_code: 0,
                snapshot_id: "fixture".into(),
                volume_guid: "fixture-volume".into(),
                response: response.clone(),
            });
            if ordinal >= 500 {
                times.push(start.elapsed().as_secs_f64() * 1000.0);
            }
        }
        assert_eq!(journal::list(None, 501).len(), 500);
        times.sort_unstable_by(f64::total_cmp);
        println!(
            "public journal (50 runs, ms) p50={:.3}, p95={:.3}, max={:.3}",
            times[25], times[47], times[49]
        );
        return;
    }
    let fixture = Fixture::new();
    let result = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "measure_full_journal_public_api",
            "--ignored",
            "--nocapture",
        ])
        .env(ISOLATED, "1")
        .env("LOCALAPPDATA", &fixture.0)
        .env_remove("TSA_NO_JOURNAL")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    print!("{}", String::from_utf8_lossy(&result.stdout));
}

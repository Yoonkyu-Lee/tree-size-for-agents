use std::process::Command;

use serde_json::Value;

#[test]
fn help_aliases_provide_the_same_small_plain_text_guide() {
    let binary = env!("CARGO_BIN_EXE_tsa");
    let mut answers = Vec::new();
    for args in [&[][..], &["help"], &["--help"]] {
        let output = Command::new(binary).args(args).output().unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert!(output.stdout.len() <= 1500);
        let guide = String::from_utf8(output.stdout).unwrap();
        assert!(guide.starts_with("tsa inspects"));
        for fragment in [
            "tsa drives",
            "tsa scan",
            "scan [--full]",
            "tsa status",
            "tsa insights",
            "tsa placement",
            "tsa explain",
            "tsa top",
            "top [-n 20]",
            "tsa find",
            "tsa diff",
            "--max-bytes",
            "next_cursor",
            "incomplete",
            "unobserved",
            "requires_review",
            "Ask the user each question",
            "deletes nothing",
            "Get user approval",
            "<evidence_id>#<item id>",
            "--category",
            "--only",
            "--max-bytes 16000",
            "--older-than 90d",
        ] {
            assert!(guide.contains(fragment), "{fragment}");
        }
        answers.push(guide);
    }
    assert!(answers.windows(2).all(|pair| pair[0] == pair[1]));
    for topic in [
        "drives",
        "scan",
        "status",
        "top",
        "tree",
        "find",
        "types",
        "explain",
        "insights",
        "placement",
        "diff",
    ] {
        let output = Command::new(binary).args(["help", topic]).output().unwrap();
        assert!(output.status.success(), "{topic}");
        let detail = String::from_utf8(output.stdout).unwrap();
        assert!(
            detail.starts_with(&format!("Usage: tsa {topic}")),
            "{detail}"
        );
        assert!(detail.contains("data."), "{detail}");
        if topic == "scan" {
            assert!(detail.contains("reads only changes"));
            assert!(detail.contains("same result"));
            assert!(!detail.contains("--incremental"));
        }
    }
    let output = Command::new(binary)
        .args(["help", "fields"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let glossary = String::from_utf8(output.stdout).unwrap();
    for term in [
        "allocated:",
        "reclaimable:",
        "risk caution:",
        "regenerable:",
        "activity:",
        "requires_review:",
        "unobserved:",
        "volume_used:",
        "scope_allocated:",
        "physical_used:",
    ] {
        assert!(glossary.contains(term), "{term}");
    }
}

#[test]
fn scan_mode_flags_are_mutually_exclusive_and_scan_only() {
    let cases: &[(&[&str], &str)] = &[
        (
            &["scan", "C:", "--full", "--incremental"],
            "mutually exclusive",
        ),
        (&["status", "C:", "--incremental"], "unavailable for status"),
        (&["status", "C:", "--full"], "unavailable for status"),
    ];
    for (args, expected) in cases {
        let output = Command::new(env!("CARGO_BIN_EXE_tsa"))
            .args(*args)
            .args(["--exclude", "C:", "--exclude", "E:"])
            .env("TSA_NO_JOURNAL", "1")
            .output()
            .unwrap();
        let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(2), "{answer}");
        assert_eq!(answer["error"]["code"], "BAD_ARGS");
        assert!(answer["error"]["message"]
            .as_str()
            .unwrap()
            .contains(expected));
    }
}

#[cfg(windows)]
#[test]
fn a_missing_snapshot_returns_the_exact_scan_command_for_the_path_volume() {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let isolated = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("tsa-no-snapshot-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&isolated).unwrap();
    for (path, hint) in [("C:/", "tsa scan C:"), ("D:/", "tsa scan D:")] {
        let output = Command::new(env!("CARGO_BIN_EXE_tsa"))
            .args(["top", path])
            .env("LOCALAPPDATA", &isolated)
            .env("TSA_NO_JOURNAL", "1")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(answer["error"]["code"], "NO_SNAPSHOT");
        assert_eq!(answer["error"]["hint"], hint);
    }
    std::fs::remove_dir(&isolated).unwrap();
}

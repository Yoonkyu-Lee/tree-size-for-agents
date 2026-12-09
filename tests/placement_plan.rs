use serde_json::Value;
use tsa::cli::placement_snapshot;
use tsa::drives::{Drive, Health, Media};
use tsa::index::{Entry, Index, IndexBuilder, Kind, MemoryIndex, Meta, NodeId};
use tsa::placement::{self, Host, InstalledApp, Options};

const GIB: u64 = 1 << 30;
const TIME: i64 = 1_797_000_000;

fn index(snapshot: &str, delta: u64) -> MemoryIndex {
    index_fixture(snapshot, delta, false)
}

fn index_fixture(snapshot: &str, delta: u64, mixed: bool) -> MemoryIndex {
    let mut index = IndexBuilder::new(Meta {
        snapshot_id: snapshot.to_owned(),
        volume: "C:".to_owned(),
        volume_guid: "c-guid".to_owned(),
        backend: "mft".to_owned(),
        stable_file_ids: true,
        started_at: TIME - 1,
        finished_at: TIME,
        nodes: 0,
        volume_size: 512 * GIB,
        volume_free: 64 * GIB,
        accounting: None,
        usn: None,
        incremental: None,
        gaps: vec![],
    });
    let mut file_id = 0;
    let mut push = |parent: Option<NodeId>, name: &str, kind, size, modified| {
        file_id += 1;
        index
            .push(Entry {
                parent,
                name: name.to_owned(),
                kind,
                flags: 0,
                logical: size,
                allocated: size,
                created: TIME - 180 * 86_400,
                modified,
                file_id,
                links: 1,
            })
            .unwrap()
    };
    let dir = Kind::Dir;
    let file = Kind::File;
    let old = TIME - 150 * 86_400;
    let root = push(None, "C:", dir, 0, 0);
    let backup = push(Some(root), "WindowsImageBackup", dir, 0, 0);
    let machine = push(Some(backup), "HOST", dir, 0, 0);
    let image = push(Some(machine), "Backup 2026-01-02 123456", dir, 0, 0);
    push(Some(image), "volume.vhdx", file, 7 * GIB + delta, old);
    let app = push(Some(root), "RegisteredApp", dir, 0, 0);
    push(Some(app), "application.exe", file, 6 * GIB, old);
    let repo = push(Some(root), "WorkProject", dir, 0, 0);
    push(Some(repo), ".git", dir, 0, 0);
    push(Some(repo), "Cargo.toml", file, 4096, TIME - 10_000);
    push(Some(repo), "src.rs", file, 3 * GIB, TIME - 5000);
    let child = push(Some(repo), "nested", dir, 0, 0);
    push(Some(child), "Cargo.toml", file, 0, TIME - 5000);
    for parent in [repo, child] {
        let target = push(Some(parent), "target", dir, 0, 0);
        push(Some(target), "CACHEDIR.TAG", file, 0, old);
        let debug = push(Some(target), "debug", dir, 0, 0);
        push(Some(debug), ".fingerprint", dir, 0, 0);
        push(Some(debug), "build.exe", file, 3 * GIB / 2, TIME - 1000);
        if mixed && parent == repo {
            push(Some(target), "original-capture.png", file, 2 * GIB, old);
        }
    }
    let dormant = push(Some(root), "Dormant", dir, 0, 0);
    push(Some(dormant), "Cargo.toml", file, 4096, old);
    let generated = push(Some(dormant), "target", dir, 0, 0);
    push(Some(generated), "CACHEDIR.TAG", file, 0, old);
    let generated = push(Some(generated), "debug", dir, 0, 0);
    push(Some(generated), ".fingerprint", dir, 0, 0);
    push(Some(generated), "app.exe", file, 2 * GIB, old);
    let users = push(Some(root), "Users", dir, 0, 0);
    let profile = push(Some(users), "test", dir, 0, 0);
    let videos = push(Some(profile), "Videos", dir, 0, 0);
    push(Some(videos), "old.mp4", file, 9 * GIB, old);
    let downloads = push(Some(profile), "Downloads", dir, 0, 0);
    push(Some(downloads), "old-installer.msi", file, 4 * GIB, old);
    let misc = push(Some(profile), "Unclassified", dir, 0, 0);
    push(Some(misc), "data.blob", file, 2 * GIB, old);
    index.build().unwrap()
}

fn drive(letter: &str, guid: &str, system: bool) -> Drive {
    Drive {
        letter: letter.to_owned(),
        volume_guid: guid.to_owned(),
        label: String::new(),
        filesystem: "NTFS".to_owned(),
        media: if system { Media::Ssd } else { Media::Hdd },
        bus: if system { "NVMe" } else { "USB" }.to_owned(),
        model: if system { "SSD example" } else { "HDD example" }.to_owned(),
        detachable: !system,
        system,
        size: 8000 * GIB,
        free: 7000 * GIB,
        firmware: "1.0".to_owned(),
        rotation_rpm: Some(if system { 0 } else { 7200 }),
        trim: Some(system),
        device_info_observed_at: None,
        health: Some(Health {
            ok: Some(true),
            ..Health::default()
        }),
    }
}

fn host() -> Host {
    let mut host = Host::default();
    host.installed.push(InstalledApp {
        name: "Registered Example".to_owned(),
        version: Some("1.0".to_owned()),
        location: "C:\\RegisteredApp".to_owned(),
    });
    host.known_folders.insert(
        "Downloads".to_owned(),
        "C:\\Users\\test\\Downloads".to_owned(),
    );
    host
}

fn report(
    current: &dyn Index,
    previous: Option<&dyn Index>,
    drives: &[Drive],
    target: Option<&str>,
) -> placement::Report {
    placement::plan(
        current,
        drives,
        Options {
            scope: current.root(),
            min_size: GIB,
            target,
            exclude: &["E:".to_owned()],
            previous,
            host: &host(),
        },
    )
    .unwrap()
}

fn action<'a>(report: &'a placement::Report, path: &str) -> &'a Value {
    report
        .work
        .iter()
        .find(|item| item["subject"]["path"] == path)
        .unwrap()
}

#[test]
fn connected_backup_has_verified_copy_and_disconnected_backup_is_blocked() {
    let current = index("current", 0);
    let drives = [drive("C:", "c-guid", true), drive("D:", "d-guid", false)];
    let connected = report(&current, None, &drives, Some("D:"));
    let item = action(&connected, "C:\\WindowsImageBackup");
    assert_eq!(item["recommendation"], "archive_copy");
    assert!(item.get("blocked").is_none());
    assert_eq!(item["target"]["volume_guid"], "d-guid");
    assert_eq!(item["target"]["model"], "HDD example");
    assert_eq!(item["frees_on_source"], 0);
    assert_eq!(item["alternatives"][0]["recommendation"], "move");
    assert!(item["alternatives"][0].get("blocked").is_none());
    assert_eq!(item["alternatives"][0]["frees_on_source"], 7 * GIB);
    assert_eq!(connected.total_frees, 5 * GIB);
    let cleanup = action(&connected, "C:\\Dormant\\target");
    assert_eq!(cleanup["recommendation"], "cleanup");
    assert_eq!(cleanup["frees_on_source"], 2 * GIB);
    assert_eq!(item["needs_on_target"], 7 * GIB);
    assert_eq!(item["method"]["steps"][0]["required_free"], 7 * GIB);
    assert!(item["method"]["steps"][0]["do"]
        .as_str()
        .unwrap()
        .contains("volume GUID"));
    assert!(item["method"]["preconditions"]
        .to_string()
        .contains("already holds"));
    let disconnected = report(&current, None, &drives[..1], Some("D:"));
    let blocked = action(&disconnected, "C:\\WindowsImageBackup");
    assert_eq!(blocked["subject_id"], item["subject_id"]);
    assert_eq!(blocked["blocked"], true);
    assert_eq!(blocked["alternatives"][0]["blocked"], true);
    assert_eq!(blocked["alternatives"][0]["frees_on_source"], 0);
    assert_eq!(blocked["target"]["letter"], "D:");
    assert!(blocked["target"]["volume_guid"].is_null());
}

#[test]
fn failing_device_or_bad_sectors_blocks_transfer() {
    let current = index("current", 0);
    for health in [
        Health {
            ok: Some(false),
            ..Health::default()
        },
        Health {
            pending_sectors: Some(2),
            ..Health::default()
        },
        Health {
            reallocated_sectors: Some(1),
            ..Health::default()
        },
    ] {
        let mut target = drive("D:", "d-guid", false);
        target.health = Some(health);
        let report = report(
            &current,
            None,
            &[drive("C:", "c-guid", true), target],
            Some("D:"),
        );
        let item = action(&report, "C:\\WindowsImageBackup");
        assert_eq!(item["blocked"], true);
        assert!(item["blocked_reason"].is_string());
        assert_eq!(report.total_frees, 5 * GIB);
    }
}

#[test]
fn stale_target_health_is_reported_and_requires_an_elevated_recheck() {
    let current = index("current", 0);
    let now = tsa::query::presentation::now();
    let warning = Value::String(
        "Re-read device health with an elevated tsa drives before writing.".to_owned(),
    );
    for (observed, ok, stale) in [
        (now - 86_401, true, true),
        (now - 86_401, false, true),
        (now - 10, false, false),
    ] {
        let mut target = drive("D:", "d-guid", false);
        target.device_info_observed_at = Some(observed);
        target.health.as_mut().unwrap().ok = Some(ok);
        let drives = [drive("C:", "c-guid", true), target];
        let args = ["placement", "--target", "D:", "--max-bytes", "35000"].map(str::to_owned);
        let (code, bytes) = placement_snapshot(&current, &drives, None, &host(), &args);
        let page: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(code, 0, "{page}");
        let item = page["data"]["work"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["subject"]["path"] == "C:\\WindowsImageBackup")
            .unwrap();
        assert_eq!(item["blocked"] == true, !ok);
        let timestamp = tsa::query::presentation::utc(observed).unwrap();
        for target in [&item["target"], &page["data"]["target_candidates"][0]] {
            assert_eq!(target["device_info_observed_at"], timestamp);
            assert_eq!(
                target["device_info_age_s"].as_i64().unwrap() >= 86_400,
                stale
            );
        }
        assert_eq!(
            item["method"]["preconditions"]
                .as_array()
                .unwrap()
                .contains(&warning),
            stale
        );
    }
}

#[test]
fn old_media_remains_a_question_and_churn_uses_the_previous_snapshot() {
    let before = index("previous", 0);
    let current = index("current", GIB);
    let drives = [drive("C:", "c-guid", true), drive("D:", "d-guid", false)];
    let report = report(&current, Some(&before), &drives, None);
    let media = action(&report, "C:\\Users\\test\\Videos\\old.mp4");
    assert_eq!(media["recommendation"], "review");
    assert!(media["question"].is_string());
    let backup = action(&report, "C:\\WindowsImageBackup");
    assert_eq!(backup["profile"]["churn"]["allocated_change"], GIB);
    assert_eq!(backup["profile"]["churn"]["files_change"], 0);
    assert!(
        report
            .kept
            .iter()
            .any(|item| item["path"] == "C:\\RegisteredApp"
                && item["kind"] == "installed_application")
    );
    let project = report
        .kept
        .iter()
        .find(|item| item["path"] == "C:\\WorkProject")
        .unwrap();
    assert_eq!(project["allocated"], 3 * GIB + 4096);
    let cleanup = action(&report, "C:\\WorkProject");
    assert_eq!(project["excludes"][0]["id"], cleanup["id"]);
    assert_eq!(
        project["excludes"][0]["allocated"],
        cleanup["subject"]["allocated"]
    );
    assert_eq!(cleanup["likely_recreated"], true);
    assert!(report
        .observations
        .iter()
        .any(|row| row["kind"] == "project_group"));
    assert!(report
        .observations
        .iter()
        .any(|row| row["kind"] == "old_download"));
    assert!(report
        .observations
        .iter()
        .any(|row| row["kind"] == "nonstandard_folder"));
}

#[test]
fn root_system_metadata_is_kept_and_archive_review_has_verified_steps() {
    let seed = index("meta", 0);
    let mut builder = IndexBuilder::new(seed.meta().clone());
    let mut id = 0;
    let mut add = |parent, name: &str, kind, allocated| {
        id += 1;
        builder
            .push(Entry {
                parent,
                name: name.into(),
                kind,
                flags: 0,
                logical: allocated,
                allocated,
                created: TIME - 40 * 86_400,
                modified: TIME - 40 * 86_400,
                file_id: id,
                links: 1,
            })
            .unwrap()
    };
    let root = add(None, "C:", Kind::Dir, 0);
    for name in ["$MFT", "bootmgr.efi"] {
        add(Some(root), name, Kind::File, 2 * GIB);
    }
    for name in ["$WinREAgent", "System Volume Information", "Recovery"] {
        let dir = add(Some(root), name, Kind::Dir, 0);
        add(Some(dir), "payload.bin", Kind::File, 2 * GIB);
    }
    let archive = add(Some(root), "ArchiveBox", Kind::Dir, 0);
    add(Some(archive), "old.tar", Kind::File, 2 * GIB);
    add(Some(archive), "other.gz", Kind::File, 2 * GIB);
    let project = add(Some(root), "Ancient", Kind::Dir, 0);
    add(Some(project), "Cargo.toml", Kind::File, 4096);
    add(Some(project), "source.rs", Kind::File, 2 * GIB);
    let current = builder.build().unwrap();
    let drives = [drive("C:", "c-guid", true), drive("D:", "d-guid", false)];
    let plan = report(&current, None, &drives, Some("D:"));
    assert_eq!(plan.kept.len(), 5);
    assert!(plan
        .kept
        .iter()
        .all(|item| ["filesystem", "system"].contains(&item["kind"].as_str().unwrap())));
    let archive = action(&plan, "C:\\ArchiveBox");
    assert_eq!(archive["if_yes"]["method"]["id"], "verified-robocopy");
    assert!(archive["if_yes"]["method"]["steps"]
        .to_string()
        .contains("separate explicit decision"));
    assert!(archive["if_yes"]["method"]["undo"].is_array());
    assert_eq!(
        archive["evidence"]["top_extensions"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        archive["evidence"]["top_extensions"][0]["share_of_files_percent"],
        50
    );
    assert!(archive["question"].as_str().unwrap().contains("archives"));
    assert_eq!(archive["evidence"]["oldest_modified_age_days"], 40);
    let project = action(&plan, "C:\\Ancient");
    assert_eq!(project["recommendation"], "review");
    assert_eq!(project["evidence"]["source_age_days"], 40);
}

#[test]
fn active_project_cleanup_uses_the_group_threshold_and_counts_each_byte_once() {
    let current = index("current", 0);
    let mut target = drive("D:", "d-guid", false);
    target.free = target.size - (711 << 20);
    let drives = [drive("C:", "c-guid", true), target];
    let args: Vec<_> = [
        "placement",
        "C:/",
        "--exclude",
        "E:",
        "--min-size",
        "2.5GB",
        "--target",
        "D:",
        "--max-bytes",
        "35000",
    ]
    .map(str::to_owned)
    .into_iter()
    .collect();
    let (code, bytes) = placement_snapshot(&current, &drives, None, &host(), &args);
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&bytes));
    let page: Value = serde_json::from_slice(&bytes).unwrap();
    let work = page["data"]["work"].as_array().unwrap();
    let group = &work[0];
    assert_eq!(group["recommendation"], "cleanup");
    assert_eq!(group["subject"]["path"], "C:\\WorkProject");
    assert_eq!(group["location_count"], 2);
    assert_eq!(group["frees_on_source"], 3 * GIB);
    assert!(group["evidence"]["recent_source_activity"].is_string());
    assert_eq!(
        page["data"]["summary"]["recommendations"]["keep_on_ssd"]["allocated"],
        9 * GIB + 4096
    );
    assert_eq!(
        page["data"]["summary"]["source_free_after_cleanup"],
        7003 * GIB
    );
    assert!(
        page["data"]["summary"]["planned_allocated"]
            .as_u64()
            .unwrap()
            <= current.stat(current.root()).allocated
    );
    let download = work
        .iter()
        .find(|item| item["subject"]["path"] == "C:\\Users\\test\\Downloads")
        .unwrap();
    assert_eq!(download["if_yes"]["recommendation"], "move");
    assert_eq!(download["if_yes"]["method"]["id"], "windows-known-folder");
    let preconditions = download["if_yes"]["method"]["preconditions"].to_string();
    assert!(!preconditions.contains("already holds"));
    assert_eq!(
        page["data"]["summary"]["cleanup_breakdown"]["frees_on_source"],
        page["data"]["total_frees"]
    );
    assert!(page["data"]["summary"]["sections"]["review"]["command"]
        .as_str()
        .unwrap()
        .contains("--only review"));
    let mut args = args;
    args.extend(["--only".to_owned(), "review".to_owned()]);
    let (code, bytes) = placement_snapshot(&current, &drives, None, &host(), &args);
    let filtered: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(code, 0, "{filtered}");
    assert!(filtered["data"].get("summary").is_none());
    assert_eq!(filtered["data"]["kept"], serde_json::json!([]));
    assert_eq!(filtered["data"]["observations"], serde_json::json!([]));
    assert!(filtered["data"]["work"]
        .as_array()
        .unwrap()
        .iter()
        .all(|item| item["recommendation"] == "review" && item["if_yes"].is_object()));
    assert!(filtered["data"]["work"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["id"] == download["id"]));
}

#[test]
fn minimum_placement_pages_keep_exact_work_and_observation_totals() {
    let current = index("minimum", 0);
    let mut target = drive("D:", "d-guid", false);
    let observed = tsa::query::presentation::now() - 180;
    target.device_info_observed_at = Some(observed);
    let target_info = placement::drive_json(&target);
    assert_eq!(
        target_info["device_info_observed_at"],
        tsa::query::presentation::utc(observed).unwrap()
    );
    assert!((180..185).contains(&target_info["device_info_age_s"].as_i64().unwrap()));
    let drives = [drive("C:", "c-guid", true), target];
    let host = host();
    let args = [
        "placement",
        "C:/",
        "--target",
        "D:",
        "--exclude",
        "E:",
        "--max-bytes",
        "1024",
    ]
    .map(str::to_owned);
    let run = |args: &[String]| {
        let (code, bytes) = placement_snapshot(&current, &drives, None, &host, args);
        let page: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(code, 0, "{page}");
        assert!(bytes.len() <= 1024);
        page
    };
    let mut page = run(&args[..]);
    assert_eq!(page["data"]["summary_only"], true);
    assert!(page["data"]["summary"]["source_free_after_cleanup"].is_number());
    let sections = ["work", "kept", "observations"];
    let count = page["rest"]["count"].as_u64().unwrap();
    let mut remaining = count;
    while let Some(cursor) = page["next_cursor"].as_str() {
        let request = [&args[..], &["--cursor".to_owned(), cursor.to_owned()]].concat();
        let next = run(&request);
        assert_ne!(next["next_cursor"], page["next_cursor"]);
        let rows: usize = sections
            .iter()
            .map(|section| next["data"][section].as_array().unwrap().len())
            .sum();
        assert!(rows > 0);
        remaining -= rows as u64;
        assert_eq!(next["rest"]["count"], remaining);
        assert!(next["rest"]["work"].is_object());
        assert!(next["rest"]["observations"].is_object());
        page = next;
    }
    assert_eq!(remaining, 0);
}

#[test]
fn mounted_source_with_a_different_guid_requires_a_new_snapshot() {
    let current = index("current", 0);
    let drives = [
        drive("C:", "different-source", true),
        drive("D:", "d-guid", false),
    ];
    let args = ["placement", "--exclude", "E:"].map(str::to_owned);
    let (code, bytes) = placement_snapshot(&current, &drives, None, &host(), &args);
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(code, 1);
    assert_eq!(value["error"]["code"], "SNAPSHOT_STALE");
    assert!(value["error"]["hint"]
        .as_str()
        .unwrap()
        .contains("tsa scan C:"));
}

#[test]
fn cargo_marker_does_not_authorize_cleaning_user_files_beside_build_outputs() {
    let current = index_fixture("mixed", 0, true);
    let drives = [drive("C:", "c-guid", true), drive("D:", "d-guid", false)];
    let report = report(&current, None, &drives, Some("D:"));
    let work = action(&report, "C:\\WorkProject");
    assert_eq!(work["frees_on_source"], 3 * GIB);
    assert_eq!(work["requires_review"], true);
    assert!(work["method"].get("command").is_none());
    assert!(work["locations"]
        .as_array()
        .unwrap()
        .iter()
        .any(|location| location["path"] == "C:\\WorkProject\\target\\debug"));
    let kept = report
        .kept
        .iter()
        .find(|item| item["path"] == "C:\\WorkProject")
        .unwrap();
    assert_eq!(kept["allocated"], 5 * GIB + 4096);
    let id = current.resolve("C:/WorkProject/target").unwrap();
    let rules = tsa::insights::explain_rules(&current, id, TIME).unwrap();
    assert_eq!(rules[0]["risk"], "review");
    assert_eq!(rules[0]["action_id"], "review_mixed_target");
}

#[test]
fn placement_cursor_rejects_a_new_guid_on_the_same_letter() {
    let current = index("current", 0);
    let host = host();
    let drives = [drive("C:", "c-guid", true), drive("D:", "d-guid", false)];
    let mut args: Vec<_> = [
        "placement",
        "--exclude",
        "E:",
        "--exclude",
        "e",
        "--target",
        "D:",
        "--max-bytes",
        "5800",
    ]
    .iter()
    .map(|arg| (*arg).to_owned())
    .collect();
    let (exit, bytes) = placement_snapshot(&current, &drives, None, &host, &args);
    assert_eq!(exit, 0, "{}", String::from_utf8_lossy(&bytes));
    assert!(bytes.len() <= 5800);
    let page: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(page["truncated"], true);
    let cursor = page["next_cursor"].as_str().unwrap();
    assert!(!page["data"]["work"].as_array().unwrap().is_empty());
    args.extend(["--cursor".to_owned(), cursor.to_owned()]);
    let (exit, bytes) = placement_snapshot(&current, &drives, None, &host, &args);
    assert_eq!(exit, 0, "{}", String::from_utf8_lossy(&bytes));
    let mut drives = drives;
    drives[1].volume_guid = "new-d-guid".to_owned();
    let (exit, bytes) = placement_snapshot(&current, &drives, None, &host, &args);
    let stale: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(exit, 1);
    assert_eq!(stale["error"]["code"], "CURSOR_STALE");
}

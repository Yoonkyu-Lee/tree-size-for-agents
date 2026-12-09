use serde_json::Value;
use tsa::cli::placement_snapshot;
use tsa::drives::{Drive, Health, Media};
use tsa::index::{Entry, Index, IndexBuilder, Kind, MemoryIndex, Meta, NodeId};
use tsa::placement::{self, Host, InstalledApp, Options};

const GIB: u64 = 1 << 30;
const TIME: i64 = 1_797_000_000;

fn index(snapshot: &str, delta: u64) -> MemoryIndex {
    let mut index = IndexBuilder::new(Meta {
        snapshot_id: snapshot.to_owned(),
        volume: "C:".to_owned(),
        backend: "mft".to_owned(),
        started_at: TIME - 1,
        finished_at: TIME,
        nodes: 0,
        volume_size: 512 * GIB,
        volume_free: 64 * GIB,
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
    push(Some(repo), "Cargo.toml", file, 4096, TIME - 10_000);
    push(Some(repo), "src.rs", file, 3 * GIB, TIME - 5000);
    let dormant = push(Some(root), "Dormant", dir, 0, 0);
    push(Some(dormant), "Cargo.toml", file, 4096, old);
    let generated = push(Some(dormant), "target", dir, 0, 0);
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
    assert_eq!(item["blocked"], false);
    assert_eq!(item["target"]["volume_guid"], "d-guid");
    assert_eq!(item["target"]["model"], "HDD example");
    assert_eq!(item["frees_on_source"], 0);
    assert_eq!(item["alternatives"][0]["recommendation"], "move");
    assert_eq!(item["alternatives"][0]["blocked"], false);
    assert_eq!(item["alternatives"][0]["frees_on_source"], 7 * GIB);
    assert_eq!(connected.total_frees, 2 * GIB);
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
        .contains("existing use"));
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
        assert_eq!(report.total_frees, 2 * GIB);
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
    assert!(media["question"].as_str().unwrap().contains("editing"));
    let backup = action(&report, "C:\\WindowsImageBackup");
    assert_eq!(backup["profile"]["churn"]["allocated_change"], GIB);
    assert_eq!(backup["profile"]["churn"]["files_change"], 0);
    assert_eq!(
        action(&report, "C:\\RegisteredApp")["evidence"]["installed_products"][0]["name"],
        "Registered Example"
    );
    assert_eq!(
        action(&report, "C:\\WorkProject")["recommendation"],
        "keep_on_ssd"
    );
    assert!(report
        .observations
        .iter()
        .any(|row| row["kind"] == "project"));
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

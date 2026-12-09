use std::time::Instant;

use serde_json::Value;
use tsa::cli::query_snapshot;
use tsa::index::{flags, Entry, Index, IndexBuilder, Kind, MemoryIndex, Meta, NodeId};

const MIB: u64 = 1 << 20;
const OBSERVED: i64 = 1_797_000_000;

fn fixture(id: &str) -> IndexBuilder {
    fixture_at(id, OBSERVED)
}

fn fixture_at(id: &str, observed: i64) -> IndexBuilder {
    with_accounting(id, observed, None)
}

fn with_accounting(
    id: &str,
    observed: i64,
    accounting: Option<tsa::index::Accounting>,
) -> IndexBuilder {
    IndexBuilder::new(fixture_meta(id, observed, accounting))
}

fn fixture_meta(id: &str, observed: i64, accounting: Option<tsa::index::Accounting>) -> Meta {
    Meta {
        snapshot_id: id.to_owned(),
        volume: "C:".to_owned(),
        volume_guid: "c-guid".to_owned(),
        backend: "mft".to_owned(),
        stable_file_ids: true,
        started_at: observed - 10,
        finished_at: observed,
        nodes: 0,
        volume_size: 500_000_000_000,
        volume_free: 400_000_000_000,
        accounting,
        usn: None,
        incremental: None,
        incremental_fallback: None,
        open_tracked: None,
        last_full_check_unmatched_bytes: None,
        gaps: Vec::new(),
    }
}

#[test]
fn queries_keep_snapshot_identity_and_omit_incremental_provenance() {
    let mut meta = fixture_meta("incremental", OBSERVED, None);
    meta.usn = Some(tsa::index::UsnCheckpoint {
        journal_id: 1,
        next_usn: 8192,
    });
    meta.incremental = Some(tsa::index::IncrementalInfo {
        base_snapshot_id: "previous".to_owned(),
        base_full_snapshot_id: "full".to_owned(),
        base_full_observed_at: OBSERVED - 3600,
        changed_records: 47,
        chain_length: 3,
    });
    let mut index = IndexBuilder::new(meta);
    push(&mut index, None, "C:", Kind::Dir, 0, 1, 1);
    let (code, page, _) = query(&index.build().unwrap(), &["top"]);
    assert_eq!(code, 0, "{page}");
    assert_eq!(page["snapshot"]["id"], "incremental");
    assert!(page["snapshot"].get("incremental").is_none());
    assert!(page["snapshot"].get("usn").is_none());
    let (_, full, _) = query(&hardlinks(), &["top"]);
    assert!(full["snapshot"].get("incremental").is_none());
}
#[test]
fn accounting_residual_does_not_subtract_reserved_free_twice() {
    let mut index = with_accounting(
        "accounting",
        OBSERVED,
        Some(tsa::index::Accounting {
            physical_used_bytes: 90_000_000_000,
            reserved_free_bytes: 10_000_000_000,
            non_data_metadata_bytes: 2_000_000_000,
            observed_at: OBSERVED - 10,
        }),
    );
    let root = push(&mut index, None, "C:", Kind::Dir, 0, 1, 1);
    push(
        &mut index,
        Some(root),
        "data.bin",
        Kind::File,
        85_000_000_000,
        2,
        1,
    );
    let (_, value, _) = query(&index.build().unwrap(), &["top"]);
    let snapshot = &value["snapshot"];
    assert_eq!(snapshot["incomplete"], true);
    for field in [
        "volume_used",
        "physical_used",
        "reserved_free",
        "filesystem_metadata",
        "unobserved",
        "volume_guid",
    ] {
        assert!(snapshot.get(field).is_none(), "{field}");
    }
    let local =
        chrono::DateTime::parse_from_rfc3339(snapshot["observed_local"].as_str().unwrap()).unwrap();
    let utc =
        chrono::DateTime::parse_from_rfc3339(snapshot["observed_at"].as_str().unwrap()).unwrap();
    assert_eq!(local, utc);
    assert!(!snapshot["observed_local"].as_str().unwrap().ends_with('Z'));
    let (_, value, _) = query(&hardlinks(), &["top"]);
    assert!(value["snapshot"].get("reserved_free").is_none());
    assert!(value["snapshot"].get("filesystem_metadata").is_none());
}

#[test]
fn snapshot_clamps_negative_unobserved_with_or_without_accounting() {
    for accounting in [
        None,
        Some(tsa::index::Accounting {
            physical_used_bytes: 95_000_000_000,
            reserved_free_bytes: 5_000_000_000,
            non_data_metadata_bytes: 1024,
            observed_at: OBSERVED,
        }),
    ] {
        let mut index = with_accounting("negative-residual", OBSERVED, accounting);
        let root = push(&mut index, None, "C:", Kind::Dir, 0, 1, 1);
        push(
            &mut index,
            Some(root),
            "data.bin",
            Kind::File,
            100_000_000_001,
            2,
            1,
        );
        let (code, page, _) = query(&index.build().unwrap(), &["top"]);
        assert_eq!(code, 0);
        assert!(page["snapshot"].get("incomplete").is_none());
    }
}

#[test]
fn insights_minimum_budget_consumes_summary_then_an_oversized_detail() {
    let mut index = fixture("long-insights");
    let root = push(&mut index, None, "C:", Kind::Dir, 0, 1, 1);
    let dir = push(
        &mut index,
        Some(root),
        &"길".repeat(900),
        Kind::Dir,
        0,
        2,
        1,
    );
    push(
        &mut index,
        Some(dir),
        "recording.mp4",
        Kind::File,
        4 << 30,
        3,
        1,
    );
    let index = index.build().unwrap();
    let args = ["insights", "C:/", "--max-bytes", "1024"];
    let (code, mut page, bytes) = query(&index, &args);
    assert_eq!(code, 0, "{page}");
    assert!(bytes <= 1024);
    assert_eq!(page["view"], "summary");
    assert!(page["data"].get("findings").is_none());
    let expected = page["rest"]["count"].as_u64().unwrap();
    let mut consumed = 0;
    while let Some(cursor) = page["page"]["next_cursor"].as_str() {
        let request = [&args[..], &["--cursor", cursor]].concat();
        let (code, next, bytes) = query(&index, &request);
        assert_eq!(code, 0, "{next}");
        assert!(bytes <= 1024);
        assert_ne!(next["page"]["next_cursor"], page["page"]["next_cursor"]);
        assert_eq!(next["page"]["details_omitted"], true);
        let details = ["findings", "unexplained"]
            .into_iter()
            .flat_map(|key| next["data"][key].as_array().unwrap());
        consumed += details.count() as u64;
        assert_eq!(next["rest"]["count"], expected - consumed);
        page = next;
    }
    assert_eq!(consumed, expected);
    assert!(consumed > 0);
}

fn push(
    index: &mut IndexBuilder,
    parent: Option<NodeId>,
    name: &str,
    kind: Kind,
    allocated: u64,
    file_id: u64,
    links: u32,
) -> NodeId {
    index
        .push(Entry {
            parent,
            name: name.to_owned(),
            kind,
            flags: 0,
            logical: allocated,
            allocated,
            created: OBSERVED - 20_000_000,
            modified: OBSERVED - 10_000_000,
            file_id,
            links,
        })
        .unwrap()
}

fn hardlinks() -> MemoryIndex {
    let mut index = fixture("hardlink.pair");
    let root = push(&mut index, None, "C:", Kind::Dir, 0, 10, 1);
    let a = push(&mut index, Some(root), "a", Kind::Dir, 0, 11, 1);
    let b = push(&mut index, Some(root), "b", Kind::Dir, 0, 12, 1);
    push(&mut index, Some(a), "big.bin", Kind::File, MIB, 50, 2);
    push(&mut index, Some(b), "big.bin", Kind::File, MIB, 50, 2);
    push(&mut index, Some(b), "own.bin", Kind::File, 4096, 51, 1);
    index.build().unwrap()
}

fn query(index: &dyn Index, args: &[&str]) -> (i32, Value, usize) {
    let args: Vec<_> = args.iter().map(|part| (*part).to_owned()).collect();
    let (code, bytes) = query_snapshot(index, &args, false);
    (code, serde_json::from_slice(&bytes).unwrap(), bytes.len())
}

#[test]
fn top_rest_and_types_surface_hardlink_accounting() {
    let index = hardlinks();
    let (code, page, _) = query(&index, &["top", "-n", "1", "--by", "reclaimable"]);
    assert_eq!(code, 0);
    assert_eq!(page["data"]["scope_allocated"], MIB + 4096);
    assert_eq!(page["data"]["shared_by_hardlinks"], true);
    assert_eq!(page["data"]["items"][0]["allocated"], MIB + 4096);
    assert_eq!(page["data"]["items"][0]["reclaimable"], 4096);
    assert_eq!(page["rest"]["count"], 1);
    assert_eq!(page["rest"]["allocated"], MIB);
    assert_eq!(page["snapshot"]["incomplete"], true);

    let (_, page, _) = query(&index, &["types"]);
    assert_eq!(page["data"]["items"][0]["extension"], "bin");
    assert_eq!(page["data"]["items"][0]["allocated"], MIB + 4096);
    assert_eq!(page["data"]["items"][0]["files"], 2);
}

#[test]
fn explain_resolves_normalized_paths_and_names_outside_hardlinks() {
    let index = hardlinks();
    let (code, page, _) = query(&index, &["explain", "c:/A/"]);
    assert_eq!(code, 0);
    assert_eq!(page["data"]["stat"]["allocated"], MIB);
    assert_eq!(page["data"]["stat"]["reclaimable"], 0);
    assert_eq!(
        page["data"]["outside_hardlinks"][0]["outside_path"],
        "C:\\b\\big.bin"
    );

    let (_, page, _) = query(&index, &["explain", "C:/A/big.BIN"]);
    assert_eq!(page["data"]["hardlink_paths"].as_array().unwrap().len(), 2);
    let (_, page, _) = query(&index, &["explain", "C:/a/nonexistent/nested"]);
    assert_eq!(page["error"]["code"], "PATH_NOT_FOUND");
    assert!(page["error"]["hint"].as_str().unwrap().contains("C:\\a"));
}

#[test]
fn relative_paths_use_the_process_directory_and_conflicting_volume_is_bad_args() {
    let cwd = std::env::current_dir().unwrap();
    let cwd = cwd.to_str().unwrap();
    let (letter, components) = cwd.split_once(':').unwrap();
    assert!(letter.eq_ignore_ascii_case("C"));
    let mut index = fixture("cwd");
    let root = push(&mut index, None, "C:", Kind::Dir, 0, 5, 1);
    let mut parent = root;
    for (number, name) in components
        .split(['\\', '/'])
        .filter(|part| !part.is_empty())
        .enumerate()
    {
        parent = push(
            &mut index,
            Some(parent),
            name,
            Kind::Dir,
            0,
            (number + 6) as u64,
            1,
        );
    }
    push(
        &mut index,
        Some(parent),
        "fixture.bin",
        Kind::File,
        4096,
        5000,
        1,
    );
    let index = index.build().unwrap();
    let (code, value, _) = query(&index, &["explain", "./fixture.bin"]);
    assert_eq!(code, 0, "{value}");
    assert_eq!(value["data"]["path"], format!("{cwd}\\fixture.bin"));
    let (code, value, _) = query(&index, &["explain", "./fixture.bin", "--volume", "D:"]);
    assert_eq!(code, 2);
    assert_eq!(value["error"]["code"], "BAD_ARGS");
}

#[test]
fn tree_and_find_filter_the_snapshot_without_following_links() {
    let mut index = fixture("tree-find");
    let root = push(&mut index, None, "C:", Kind::Dir, 0, 10, 1);
    let branch = index
        .push(Entry {
            parent: Some(root),
            name: "Branch".to_owned(),
            kind: Kind::Dir,
            flags: flags::INCOMPLETE,
            logical: 0,
            allocated: 0,
            created: 0,
            modified: 0,
            file_id: 11,
            links: 1,
        })
        .unwrap();
    push(
        &mut index,
        Some(branch),
        "MY-clip.MP4",
        Kind::File,
        100 * MIB,
        12,
        1,
    );
    push(&mut index, Some(root), "junction", Kind::Link, 0, 13, 1);
    let index = index.build().unwrap();
    let (code, tree, _) = query(&index, &["tree", "--depth", "1"]);
    assert_eq!(code, 0);
    let tree = tree["data"]["items"].as_array().unwrap();
    assert_eq!(tree.len(), 2);
    assert_eq!(tree[1]["depth"], 1);
    assert_eq!(tree[1]["incomplete"], true);
    let (code, page, _) = query(
        &index,
        &[
            "find",
            "--name",
            "my-*.mp4",
            "--ext",
            ".Mp4",
            "--older-than",
            "90d",
            "--min-size",
            "99.5MB",
        ],
    );
    assert_eq!(code, 0);
    assert_eq!(page["data"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(page["data"]["items"][0]["path"], "C:\\Branch\\MY-clip.MP4");
}

#[test]
fn pages_obey_encoded_byte_budget_and_reconstruct_the_full_result() {
    let mut index = fixture("pages");
    let root = push(&mut index, None, "C:", Kind::Dir, 0, 1, 1);
    for id in 2..52 {
        push(
            &mut index,
            Some(root),
            &format!("영상-🦀-{id:02}.log"),
            Kind::File,
            id * 4096,
            id,
            1,
        );
    }
    let index = index.build().unwrap();
    let (_, whole, _) = query(&index, &["top", "-n", "38", "--max-bytes", "40000"]);
    let all = whole["data"]["items"].as_array().unwrap();
    assert_eq!(all.len(), 38);
    let omitted_at_limit = whole["rest"]["allocated"].as_u64().unwrap();
    let mut got = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut args = vec!["top", "-n", "38", "--max-bytes", "2200", "--pretty"];
        if let Some(cursor) = &cursor {
            args.extend(["--cursor", cursor]);
        }
        let (code, page, bytes) = query(&index, &args);
        assert_eq!(code, 0, "{page}");
        assert!(serde_json::to_vec(&page).unwrap().len() < 2200);
        assert!(bytes > serde_json::to_vec(&page).unwrap().len() + 1);
        let compact_args: Vec<_> = args
            .iter()
            .copied()
            .filter(|arg| *arg != "--pretty")
            .collect();
        let (compact_code, compact, compact_bytes) = query(&index, &compact_args);
        assert_eq!(compact_code, 0);
        assert!(compact_bytes <= 2200);
        for field in ["data", "rest", "page"] {
            assert_eq!(page[field], compact[field]);
        }
        let rows = page["data"]["items"].as_array().unwrap();
        assert!(!rows.is_empty());
        got.extend(rows.iter().cloned());
        let omitted: u64 = all[got.len()..]
            .iter()
            .map(|row| row["allocated"].as_u64().unwrap())
            .sum();
        assert_eq!(page["rest"]["allocated"], omitted + omitted_at_limit);
        if page["page"]["truncated"] == false {
            assert!(page["page"].get("next_cursor").is_none());
            break;
        }
        let next = page["page"]["next_cursor"].as_str().unwrap();
        assert_ne!(cursor.as_deref(), Some(next));
        cursor = Some(next.to_owned());
    }
    assert_eq!(&got, all);
    let other_snapshot = hardlinks();
    let (_, page, _) = query(
        &other_snapshot,
        &["top", "-n", "38", "--cursor", &cursor.unwrap()],
    );
    assert_eq!(page["error"]["code"], "CURSOR_STALE");
}

#[test]
fn impossible_budget_reports_minimum_and_validation_enforces_floor() {
    let index = hardlinks();
    let (code, value, _) = query(&index, &["top", "--max-bytes", "1023"]);
    assert_eq!(code, 2);
    assert_eq!(value["error"]["code"], "BAD_ARGS");
    let (code, value, _) = query(
        &index,
        &["explain", "C:/a/big.bin", "--max-bytes", "1024", "--pretty"],
    );
    assert_eq!(code, 2);
    assert!(value["error"]["hint"]
        .as_str()
        .unwrap()
        .contains("Retry with --max-bytes"));
}

#[test]
fn stale_snapshot_recommends_scan_or_status_without_blocking_queries() {
    use tsa::query::presentation::now;

    let mut index = fixture_at("stale", now() - 86_401);
    push(&mut index, None, "C:", Kind::Dir, 0, 1, 1);
    let index = index.build().unwrap();
    let (code, stale, _) = query(&index, &["top"]);
    assert_eq!(code, 0);
    assert_eq!(stale["snapshot"]["stale"], true);
    assert_eq!(stale["snapshot"]["hint"], "tsa scan C:");
    let (_, bytes) = query_snapshot(&index, &["top".to_owned()], true);
    let refreshing: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(refreshing["snapshot"]["hint"], "tsa status C:");

    let mut index = fixture_at("fresh", now());
    push(&mut index, None, "C:", Kind::Dir, 0, 1, 1);
    let (_, fresh, _) = query(&index.build().unwrap(), &["top"]);
    assert!(fresh["snapshot"].get("stale").is_none());
    assert!(fresh["snapshot"].get("hint").is_none());
}

#[test]
#[ignore = "release measurement for 1.9 million observed paths"]
fn measure_large_index_queries() {
    let mut index = fixture("large");
    let root = push(&mut index, None, "C:", Kind::Dir, 0, 1, 1);
    for dir in 0..1900 {
        let bucket = push(
            &mut index,
            Some(root),
            &format!("bucket-{dir}"),
            Kind::Dir,
            0,
            dir + 2,
            1,
        );
        for file in 0..1000 {
            let id = 10_000 + dir * 1000 + file;
            let ext = ["bin", "txt", "rar", "cpp"][file as usize % 4];
            push(
                &mut index,
                Some(bucket),
                &format!("data-{file}.{ext}"),
                Kind::File,
                4096 * (1 + id % 64),
                id,
                1,
            );
        }
    }
    let index = index.build().unwrap();
    for args in [
        &["top"][..],
        &["tree"],
        &["find"],
        &["types"],
        &["explain", "C:/bucket-0"],
        &["insights"],
    ] {
        let start = Instant::now();
        let (code, page, bytes) = query(&index, args);
        let elapsed = start.elapsed();
        assert_eq!(code, 0, "{page}");
        println!(
            "{}: {:.2} ms, {bytes} bytes",
            args[0],
            elapsed.as_secs_f64() * 1000.0
        );
    }
}

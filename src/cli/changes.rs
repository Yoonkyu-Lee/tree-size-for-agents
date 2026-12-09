use serde_json::{json, Value};

use crate::diff::{self, Change, Report};
use crate::index::{flags, Index};
use crate::job::{self, JobError, SnapshotInfo};
use crate::query::presentation::{human, local_time, now, utc};

use super::args::{Command, Options};
use super::output::{Frame, Rows};
use super::{compact_snapshot, job_error, query_cursor, refreshing, resolve_path, Error};

pub(super) fn catalog(volume: &str) -> Result<Vec<SnapshotInfo>, Error> {
    match job::snapshots(volume) {
        Ok(snapshots) => Ok(snapshots),
        Err(JobError::NoSnapshot(_)) => Ok(Vec::new()),
        Err(error) => Err(job_error(error, volume, false)),
    }
}

pub(super) fn catalog_json(snapshots: &[SnapshotInfo]) -> Value {
    snapshot_choices(snapshots.iter())
}

fn snapshot_choices<'a>(snapshots: impl Iterator<Item = &'a SnapshotInfo>) -> Value {
    let reference = now();
    json!(snapshots
        .map(|info| json!({
            "id": info.id,
            "observed_at": utc(info.observed_at),
            "observed_local": (info.observed_at != 0).then(|| local_time(info.observed_at)).flatten(),
            "age_s": snapshot_age(info.observed_at, reference),
            "backend": info.backend,
            "stable_file_ids": info.stable_file_ids,
            "roles": info.roles,
        }))
        .collect::<Vec<_>>())
}

fn snapshot_age(observed_at: i64, reference: i64) -> Option<i64> {
    (observed_at != 0).then(|| reference.saturating_sub(observed_at).max(0))
}

pub(super) fn execute(
    options: &Options,
    volume: &str,
    evidence_id: Option<&str>,
    evidence_volume_guid: &mut String,
) -> Result<Vec<u8>, Error> {
    let Command::Diff { from, to, .. } = &options.command else {
        unreachable!("diff dispatch");
    };
    let snapshots = catalog(volume)?;
    let comparison =
        select(&snapshots, to, false).ok_or_else(|| no_baseline(volume, to, &snapshots))?;
    let baseline = if from == "auto" {
        automatic_baseline(&snapshots, comparison)
    } else {
        select(&snapshots, from, true)
    }
    .ok_or_else(|| no_baseline(volume, from, &snapshots))?;
    let open = |info: &SnapshotInfo| match job::open(volume, &info.id) {
        Ok(index) => Ok(index),
        Err(JobError::NoSnapshot(_)) => Err(no_baseline(volume, &info.id, &catalog(volume)?)),
        Err(error) => Err(job_error(error, volume, false)),
    };
    let old = open(baseline)?;
    let new = open(comparison)?;
    if evidence_id.is_some() {
        evidence_volume_guid.clone_from(&new.meta().volume_guid);
    }
    let status = job::status(volume).map_err(|error| job_error(error, volume, false))?;
    let is_refreshing =
        status.latest_snapshot_id.as_deref() == Some(&comparison.id) && refreshing(&status.phase);
    report_page(
        old.as_ref(),
        new.as_ref(),
        options,
        is_refreshing,
        evidence_id,
        &snapshots,
    )
}

fn automatic_baseline<'a>(
    snapshots: &'a [SnapshotInfo],
    comparison: &SnapshotInfo,
) -> Option<&'a SnapshotInfo> {
    const HOUR: i64 = 3600;
    let previous = snapshots
        .iter()
        .skip_while(|info| info.id != comparison.id)
        .skip(1);
    let stable = previous.clone().any(|info| info.stable_file_ids);
    let candidates = previous.filter(|info| !stable || info.stable_file_ids);
    candidates
        .clone()
        .filter_map(|info| {
            let interval = comparison.observed_at.saturating_sub(info.observed_at);
            (info.observed_at != 0 && (12 * HOUR..=36 * HOUR).contains(&interval))
                .then_some((interval.abs_diff(24 * HOUR), info))
        })
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, info)| info)
        .or_else(|| candidates.last())
}

fn select<'a>(
    snapshots: &'a [SnapshotInfo],
    selector: &str,
    baseline: bool,
) -> Option<&'a SnapshotInfo> {
    match selector {
        "latest" if !baseline => snapshots
            .iter()
            .find(|snapshot| snapshot.roles.iter().any(|role| role == selector)),
        "previous" | "1d" | "7d" if baseline => snapshots
            .iter()
            .find(|snapshot| snapshot.roles.iter().any(|role| role == selector)),
        _ => snapshots.iter().find(|snapshot| snapshot.id == selector),
    }
}

fn no_baseline(volume: &str, selector: &str, snapshots: &[SnapshotInfo]) -> Error {
    let reference = now();
    let available = if snapshots.is_empty() {
        "none".to_owned()
    } else {
        snapshots
            .iter()
            .map(|info| {
                let observed = utc(info.observed_at).unwrap_or_else(|| "unknown time".into());
                let age = snapshot_age(info.observed_at, reference)
                    .map_or_else(|| "unknown".into(), |seconds| format!("{seconds} s"));
                let roles = if info.roles.is_empty() {
                    String::new()
                } else {
                    format!(", {}", info.roles.join(", "))
                };
                format!("{} ({observed}, age {age}{roles})", info.id)
            })
            .collect::<Vec<_>>()
            .join("; ")
    };
    Error::new(
        "NO_BASELINE",
        if selector == "auto" {
            format!("No earlier retained baseline is available on {volume}.")
        } else {
            format!("No retained snapshot matches {selector} on {volume}.")
        },
        format!("Retained snapshots: {available}. Select a retained pair, or run tsa scan {volume} and wait for the next snapshot."),
    )
}

pub(super) fn report_page(
    old: &dyn Index,
    new: &dyn Index,
    options: &Options,
    is_refreshing: bool,
    evidence_id: Option<&str>,
    snapshots: &[SnapshotInfo],
) -> Result<Vec<u8>, Error> {
    let Command::Diff {
        ref from,
        min_delta,
        limit,
        ..
    } = options.command
    else {
        return Err(Error::bad("A diff query is required."));
    };
    if old.meta().volume_guid.is_empty()
        || !old
            .meta()
            .volume_guid
            .eq_ignore_ascii_case(&new.meta().volume_guid)
    {
        return Err(Error::new(
            "VOLUME_MISMATCH",
            "The selected snapshots have different or unverified volume GUIDs.",
            "Select two retained snapshots of the same volume.",
        ));
    }
    let generation = format!("{}:{}", old.meta().snapshot_id, new.meta().snapshot_id);
    let cursor = query_cursor(options, &generation)?;
    let (path, incomplete) = match &options.path {
        Some(path) => {
            let old_id = resolve_path(old, path).ok();
            let (canonical, new_id) = match resolve_path(new, path) {
                Ok(id) => (new.path(id), Some(id)),
                Err(error) => (old.path(old_id.ok_or(error)?), None),
            };
            let incomplete = old_id.is_some_and(|id| old.stat(id).flags & flags::INCOMPLETE != 0)
                || new_id.is_some_and(|id| new.stat(id).flags & flags::INCOMPLETE != 0);
            (canonical, incomplete)
        }
        None => (
            new.path(new.root()),
            old.stat(old.root()).flags & flags::INCOMPLETE != 0
                || new.stat(new.root()).flags & flags::INCOMPLETE != 0,
        ),
    };
    let report = diff::compare(
        old,
        new,
        &diff::Options {
            scope: (path != new.path(new.root())).then_some(path.as_str()),
            min_delta,
            limit,
        },
    )
    .map_err(|message| {
        if !old.meta().stable_file_ids || !new.meta().stable_file_ids {
            Error::new(
                "UNSTABLE_BASELINE",
                message,
                format!(
                    "To compare two snapshots with stable file IDs, run tsa scan {} --backend mft twice, waiting for each scan to finish.",
                    new.meta().volume
                ),
            )
        } else {
            Error::internal(message)
        }
    })?;
    let mut data = json!({
        "path": path,
        "grown": [],
        "shrunk": [],
        "moved": [],
    });
    if cursor.offset == 0 {
        data["summary"] = summary_json(&report);
        if from == "auto" {
            add_baseline_choice(&mut data["summary"]);
        }
        data["summary"]["available_baselines"] =
            snapshot_choices(snapshots.iter().filter(|info| {
                info.id != old.meta().snapshot_id && info.id != new.meta().snapshot_id
            }));
    }
    if incomplete {
        data["incomplete"] = json!(true);
    }
    let rows = ChangeRows::new(&report);
    Frame {
        snapshot: compact_snapshot(new, is_refreshing, options.mcp_exclude.is_some()),
        data,
        max_bytes: options.max_bytes,
        pretty: options.pretty,
        evidence_id,
    }
    .paginate_with_summary(&rows, rows.len(), cursor, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::args;
    use crate::index::{Entry, IndexBuilder, Kind, MemoryIndex, Meta};

    fn fixture(id: &str, change: bool) -> MemoryIndex {
        fixture_with_ids(id, change, true)
    }

    fn fixture_with_ids(id: &str, change: bool, stable_file_ids: bool) -> MemoryIndex {
        let time = 1_796_000_000 + i64::from(change) * 300;
        let mut builder = IndexBuilder::new(Meta {
            snapshot_id: id.to_owned(),
            volume: "C:".to_owned(),
            volume_guid: r"\\?\Volume{1db795d2-3876-4bd8-9d4f-ea5bde5a0051}\".to_owned(),
            backend: if stable_file_ids { "mft" } else { "dir" }.to_owned(),
            stable_file_ids,
            started_at: time - 30,
            finished_at: time,
            nodes: 0,
            volume_size: 500 << 30,
            volume_free: (100 << 30) - u64::from(change) * 4096,
            accounting: None,
            usn: None,
            incremental: None,
            incremental_fallback: None,
            open_tracked: None,
            last_full_check_unmatched_bytes: None,
            gaps: Vec::new(),
        });
        let mut push = |parent, name: &str, file_id, kind, allocated| {
            builder
                .push(Entry {
                    parent,
                    name: name.to_owned(),
                    kind,
                    flags: 0,
                    logical: allocated,
                    allocated,
                    created: time,
                    modified: time,
                    file_id,
                    links: 1,
                })
                .unwrap()
        };
        let root = push(None, "C:", 1, Kind::Dir, 0);
        push(
            Some(root),
            if change { "moved.dat" } else { "original.dat" },
            2,
            Kind::File,
            8192,
        );
        push(
            Some(root),
            "buffer.dat",
            3,
            Kind::File,
            if change { 12288 } else { 4096 },
        );
        push(
            Some(root),
            "shrunk.dat",
            4,
            Kind::File,
            if change { 4096 } else { 8192 },
        );
        builder.build().unwrap()
    }

    fn options(args: &[&str]) -> Options {
        let args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
        args::parse(&args).unwrap()
    }

    #[test]
    fn diff_cursors_bind_both_snapshots_and_keep_signed_totals() {
        let older = fixture("000000000000000018f5f6198d6b1640", false);
        let newer = fixture("000000000000000018f5f62627aadda0", true);
        let args = ["diff", "C:/", "--min-delta", "0", "--max-bytes", "1024"];
        let mut request = options(&args);
        let mut seen = Vec::new();
        loop {
            let bytes =
                report_page(&older, &newer, &request, false, Some("ev-0123456789"), &[]).unwrap();
            assert!(bytes.len() <= 1024);
            let page: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(page["evidence_id"], "ev-0123456789");
            if request.cursor.is_none() {
                assert_eq!(page["data"]["summary"]["interval_s"], 300);
                let old_age = page["data"]["summary"]["old_age_s"].as_i64().unwrap();
                let new_age = page["data"]["summary"]["new_age_s"].as_i64().unwrap();
                assert_eq!(old_age - new_age, 300);
                assert_eq!(page["data"]["summary"]["free_delta"], -4096);
                assert_eq!(page["data"]["summary"]["observed_allocated_delta"], 4096);
                assert_eq!(page["data"]["summary"]["moves"]["count"], 1);
            }
            for section in ["grown", "shrunk", "moved"] {
                for item in page["data"][section].as_array().unwrap() {
                    seen.push((section, item.clone()));
                }
            }
            if let Some(cursor) = page["page"]["next_cursor"].as_str() {
                assert_ne!(request.cursor.as_deref(), Some(cursor));
                request.cursor = Some(cursor.to_owned());
                let wrong_baseline =
                    report_page(&newer, &newer, &request, false, None, &[]).unwrap_err();
                assert_eq!(wrong_baseline.code, "CURSOR_STALE");
            } else {
                assert_eq!(page["rest"]["allocated_delta"], 0);
                assert_eq!(page["rest"]["count"], 0);
                break;
            }
        }
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[0].0, "grown");
        assert_eq!(seen[0].1["allocated_delta"], 8192);
        assert_eq!(seen[1].0, "shrunk");
        assert_eq!(seen[1].1["allocated_delta"], -4096);
        assert_eq!(seen[2].0, "moved");
        assert_eq!(seen[2].1["moved_from"], "C:\\original.dat");
        assert_eq!(seen[2].1["moved_to"], "C:\\moved.dat");
    }

    #[test]
    fn serialized_roll_ups_include_the_number_of_file_changes() {
        let old = fixture("older", false);
        let new = fixture("newer", true);
        let mut report = diff::compare(
            &old,
            &new,
            &diff::Options {
                scope: None,
                min_delta: 0,
                limit: 15,
            },
        )
        .unwrap();
        report.grown[0].rolled_up = 3;
        report.shrunk[0].rolled_up = 2;
        let rows = ChangeRows::new(&report);
        for (position, direction, count, change) in [
            (0, "increases", 3, &report.grown[0]),
            (1, "decreases", 2, &report.shrunk[0]),
        ] {
            let (_, row) = rows.row(position, 0);
            assert_eq!(row["rollup"], direction);
            assert_eq!(row["rolled_up"], count);
            assert_eq!(row["dir_old_allocated"], change.old_allocated);
            assert_eq!(row["dir_new_allocated"], change.new_allocated);
            for key in [
                "old_allocated",
                "new_allocated",
                "old_allocated_h",
                "new_allocated_h",
            ] {
                assert!(row.get(key).is_none(), "{key}");
            }
        }
        let (_, moved) = rows.row(2, 0);
        assert!(moved.get("rollup").is_none());
        assert!(moved.get("dir_old_allocated").is_none());
        assert!(moved["old_allocated"].is_number());
    }

    #[test]
    fn selected_path_can_exist_only_in_the_baseline() {
        let old = fixture("older", false);
        let new = fixture("newer", true);
        let request = options(&["diff", "C:/original.dat", "--min-delta", "0"]);
        let bytes = report_page(&old, &new, &request, false, None, &[]).unwrap();
        let page: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page["data"]["path"], "C:\\original.dat");
        assert_eq!(page["data"]["summary"]["scope_allocated_delta"], -8192);
    }

    #[test]
    fn either_unstable_snapshot_has_a_distinct_mft_hint() {
        let stable = fixture("stable", false);
        let unstable = fixture_with_ids("unstable", true, false);
        let request = options(&["diff", "C:/"]);
        for (old, new) in [(&stable, &unstable), (&unstable, &stable)] {
            let error = report_page(old, new, &request, false, None, &[]).unwrap_err();
            assert_eq!(error.code, "UNSTABLE_BASELINE");
            assert!(error.hint.contains("two snapshots"));
            assert!(error.hint.contains("tsa scan C: --backend mft"));
        }
    }

    #[test]
    fn automatic_diff_prefers_daily_distance_then_oldest_earlier_baseline() {
        let latest_time = 1_797_000_000;
        let row = |id: &str, offset: i64, stable| SnapshotInfo {
            id: id.to_owned(),
            observed_at: latest_time - offset,
            backend: "mft".to_owned(),
            stable_file_ids: stable,
            roles: Vec::new(),
        };
        let snapshots = [
            row("latest", 0, true),
            row("recent", 15, true),
            row("unstable-exact", 86_400, false),
            row("daily", 90_000, true),
            row("oldest", 3 * 86_400, true),
        ];
        assert_eq!(
            automatic_baseline(&snapshots, &snapshots[0]).unwrap().id,
            "daily"
        );
        assert_eq!(
            automatic_baseline(&snapshots, &snapshots[3]).unwrap().id,
            "oldest"
        );
        assert!(automatic_baseline(&snapshots, &snapshots[4]).is_none());

        let no_daily = [
            row("latest", 0, true),
            row("previous", 15, true),
            row("earlier", 3600, true),
        ];
        assert_eq!(
            automatic_baseline(&no_daily, &no_daily[0]).unwrap().id,
            "earlier"
        );
    }

    #[test]
    fn short_diff_notes_the_interval_and_omits_empty_moves_from_summary() {
        let old = fixture("older", false);
        let report = diff::compare(
            &old,
            &old,
            &diff::Options {
                scope: None,
                min_delta: 100,
                limit: 10,
            },
        )
        .unwrap();
        let summary = summary_json(&report);
        assert!(summary["note"].as_str().unwrap().contains("five minutes"));
        assert!(summary.get("moved_bytes").is_none());
        assert!(summary.get("moves").is_none());
    }

    #[test]
    fn substituted_baseline_and_ntfs_reservation_both_explain_short_diff() {
        let old = fixture("older", false);
        let new = fixture("newer", true);
        let mut report = diff::compare(
            &old,
            &new,
            &diff::Options {
                scope: None,
                min_delta: 0,
                limit: 10,
            },
        )
        .unwrap();
        report.summary.new_observed_at = report.summary.old_observed_at + 2 * 3600;
        report.summary.unexplained_delta = -100;
        report.summary.reserved_free_delta = Some(-85);
        let mut summary = summary_json(&report);
        add_baseline_choice(&mut summary);
        assert_eq!(summary["baseline_choice"]["wanted"], "about 24 h");
        assert_eq!(summary["baseline_choice"]["used_age_s"], 7200);
        assert!(summary["baseline_choice"]["reason"]
            .as_str()
            .unwrap()
            .contains("Oldest retained"));
        assert_eq!(summary["unexplained_basis"], "ntfs_reserved_free");
        let note = summary["note"].as_str().unwrap();
        assert!(note.contains("NTFS reserved free space") && note.contains("12–36 hour window"));

        report.summary.reserved_free_delta = Some(85);
        assert!(summary_json(&report).get("unexplained_basis").is_none());
    }

    #[test]
    fn retained_catalog_reports_actual_age_without_a_time_role() {
        let reference = now();
        let observed = reference - 3_600;
        let snapshots = [
            SnapshotInfo {
                id: "latest-id".to_owned(),
                observed_at: reference - 123,
                backend: "mft".to_owned(),
                stable_file_ids: true,
                roles: vec!["latest".to_owned()],
            },
            SnapshotInfo {
                id: "archive-id".to_owned(),
                observed_at: observed,
                backend: "dir".to_owned(),
                stable_file_ids: false,
                roles: Vec::new(),
            },
        ];
        let catalog = catalog_json(&snapshots);
        assert_eq!(catalog[1]["observed_at"], utc(observed).unwrap());
        let seconds = catalog[1]["age_s"].as_i64().unwrap();
        assert!((3600..=3660).contains(&seconds));
        assert_eq!(catalog[1]["backend"], "dir");
        assert_eq!(catalog[1]["stable_file_ids"], false);
        assert_eq!(catalog[1]["roles"], json!([]));
        assert_eq!(catalog[0]["stable_file_ids"], true);
        assert!(select(&snapshots, "1d", true).is_none());
        let unavailable = no_baseline("C:", "1d", &snapshots);
        assert_eq!(unavailable.code, "NO_BASELINE");
        assert!(unavailable
            .hint
            .contains(&format!("archive-id ({}, age 36", utc(observed).unwrap())));
        assert!(unavailable.hint.contains("latest-id"));
    }
}

fn signed_human(bytes: i64) -> String {
    let prefix = if bytes < 0 {
        "-"
    } else if bytes > 0 {
        "+"
    } else {
        ""
    };
    format!("{prefix}{}", human(bytes.unsigned_abs()))
}

fn size_fields(value: &mut Value, field: &str, bytes: Option<i64>) {
    value[field] = json!(bytes);
    value[format!("{field}_h")] = json!(bytes.map(signed_human));
}

fn summary_json(report: &Report) -> Value {
    let summary = &report.summary;
    let reference = now();
    let interval = summary
        .new_observed_at
        .saturating_sub(summary.old_observed_at);
    let mut value = json!({
        "old_snapshot_id": summary.old_snapshot_id,
        "new_snapshot_id": summary.new_snapshot_id,
        "old_observed_at": utc(summary.old_observed_at),
        "new_observed_at": utc(summary.new_observed_at),
        "old_age_s": snapshot_age(summary.old_observed_at, reference),
        "new_age_s": snapshot_age(summary.new_observed_at, reference),
        "interval_s": interval,
    });
    if interval.unsigned_abs() < 300 {
        append_summary_note(&mut value, "These snapshots are less than five minutes apart. Choose an older retained baseline for a longer view.");
    }
    if let Some(reserved) = summary.reserved_free_delta {
        let unexplained = i128::from(summary.unexplained_delta);
        let other = (unexplained - i128::from(reserved)).abs();
        if unexplained != 0 && other * 2 < unexplained.abs() {
            value["unexplained_basis"] = json!("ntfs_reserved_free");
            append_summary_note(&mut value, "Most of the unexplained change comes from NTFS reserved free space. That portion is separate from file allocation changes.");
        }
    }
    if !report.moved.is_empty() {
        value["moves"] = json!({
            "count": report.moved.len(),
            "examples": report.moved.iter().take(2).map(|movement| json!({
                "from": movement.moved_from, "to": movement.moved_to,
            })).collect::<Vec<_>>(),
        });
    }
    for (field, bytes) in [
        ("free_delta", Some(summary.free_delta)),
        (
            "observed_allocated_delta",
            Some(summary.observed_allocated_delta),
        ),
        ("unexplained_delta", Some(summary.unexplained_delta)),
        ("reserved_free_delta", summary.reserved_free_delta),
        ("non_data_metadata_delta", summary.non_data_metadata_delta),
        ("other_unexplained_delta", summary.other_unexplained_delta),
        ("scope_allocated_delta", summary.scope_allocated_delta),
    ] {
        size_fields(&mut value, field, bytes);
    }
    value
}

fn add_baseline_choice(summary: &mut Value) {
    let interval = summary["interval_s"].as_i64().unwrap_or_default();
    let in_window = (43_200..=129_600).contains(&interval);
    summary["baseline_choice"] = json!({
        "wanted": "about 24 h",
        "used_age_s": interval.unsigned_abs(),
        "reason": if in_window { "closest comparable snapshot in the 12–36 h window" }
            else { "no comparable snapshot in the 12–36 h window. Oldest retained baseline used" },
    });
    if !in_window {
        append_summary_note(summary, "No comparable snapshot was available in the 12–36 hour window. The oldest retained comparable snapshot was used.");
    }
}

fn append_summary_note(summary: &mut Value, message: &str) {
    let note = summary["note"]
        .as_str()
        .map_or_else(|| message.to_owned(), |note| format!("{note} {message}"));
    summary["note"] = json!(note);
}

struct ChangeRows<'a> {
    entries: Vec<(&'static str, &'a Change)>,
    rest_count: u64,
    rest_delta: i64,
}

impl<'a> ChangeRows<'a> {
    fn new(report: &'a Report) -> Self {
        let sections = [
            ("grown", &report.grown),
            ("shrunk", &report.shrunk),
            ("moved", &report.moved),
        ];
        let mut entries = Vec::new();
        let longest = sections
            .iter()
            .map(|(_, rows)| rows.len())
            .max()
            .unwrap_or(0);
        for position in 0..longest {
            for (section, rows) in sections {
                if let Some(change) = rows.get(position) {
                    entries.push((section, change));
                }
            }
        }
        Self {
            entries,
            rest_count: report.rest_count,
            rest_delta: report.rest_delta,
        }
    }
}

impl Rows for ChangeRows<'_> {
    fn len(&self) -> usize {
        self.entries.len()
    }

    fn allocated(&self, _: usize) -> u64 {
        0
    }

    fn rest_details(&self, next: usize, rest: &mut Value) {
        let delta = self.entries[next..]
            .iter()
            .filter(|(section, _)| *section != "moved")
            .fold(i128::from(self.rest_delta), |total, (_, change)| {
                total + i128::from(change.allocated_delta)
            });
        let delta = delta.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
        *rest = json!({
            "count": self.rest_count + (self.entries.len() - next) as u64,
            "allocated_delta": delta,
            "allocated_delta_h": signed_human(delta),
        });
    }

    fn row(&self, position: usize, _location_limit: usize) -> (&'static str, Value) {
        let (section, change) = self.entries[position];
        let mut item = json!({
            "path": change.path,
            "kind": if change.is_dir { "dir" } else { "file" },
            "files_delta": change.files_delta,
            "existed_before": change.existed_before,
            "exists_now": change.exists_now,
            "incomplete": change.incomplete,
        });
        size_fields(&mut item, "allocated_delta", Some(change.allocated_delta));
        if change.rolled_up != 0 {
            item["rolled_up"] = json!(change.rolled_up);
            item["rollup"] = json!(if section == "grown" {
                "increases"
            } else {
                "decreases"
            });
            // For a rollup the engine reports the full directory allocation at both times.
            item["dir_old_allocated"] = json!(change.old_allocated);
            item["dir_new_allocated"] = json!(change.new_allocated);
            item["dir_old_allocated_h"] = json!(human(change.old_allocated));
            item["dir_new_allocated_h"] = json!(human(change.new_allocated));
        } else {
            item["old_allocated"] = json!(change.old_allocated);
            item["new_allocated"] = json!(change.new_allocated);
            item["old_allocated_h"] = json!(human(change.old_allocated));
            item["new_allocated_h"] = json!(human(change.new_allocated));
        }
        if let Some(from) = &change.moved_from {
            item["moved_from"] = json!(from);
        }
        if let Some(to) = &change.moved_to {
            item["moved_to"] = json!(to);
        }
        (section, item)
    }
}

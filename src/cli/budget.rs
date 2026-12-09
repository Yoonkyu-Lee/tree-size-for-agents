use serde_json::{json, Value};

use super::output::Frame;

fn retain(value: &mut Value, fields: &[&str]) {
    if let Some(object) = value.as_object_mut() {
        object.retain(|name, _| fields.contains(&name.as_str()));
    }
}

fn remove(value: &mut Value, fields: &[&str]) {
    if let Some(object) = value.as_object_mut() {
        for field in fields {
            object.remove(*field);
        }
    }
}

fn remove_sizes(value: &mut Value) {
    if let Some(object) = value.as_object_mut() {
        object.retain(|name, _| !name.ends_with("_h"));
    }
}

pub(super) fn reduce_rest(rest: &mut Value, level: usize) {
    remove_sizes(rest);
    for section in ["work", "observations", "findings", "unexplained"] {
        if let Some(section) = rest.get_mut(section) {
            remove_sizes(section);
        }
    }
    if level >= 2 {
        if let Some(outside_list) = rest
            .get_mut("unexplained")
            .and_then(|section| section.get_mut("outside_list"))
        {
            retain(outside_list, &["count", "allocated"]);
        }
    }
}

pub(super) fn reduce_frame(frame: &mut Frame<'_>, level: usize) {
    let data = &mut frame.data;
    remove(
        data,
        &[
            "churn",
            "observation_counts",
            "recommendation_counts",
            "scope_allocated_h",
            "total_frees_h",
        ],
    );
    if level >= 2 {
        remove_sizes(&mut frame.snapshot);
        remove(&mut frame.snapshot, &["accounting_observed_at", "backend"]);
        if let Some(gaps) = frame.snapshot.get_mut("gaps") {
            remove(gaps, &["sample"]);
        }
        remove(data, &["target_candidates", "largest_grouped_media"]);
    } else if let Some(candidates) = data
        .get_mut("target_candidates")
        .and_then(Value::as_array_mut)
    {
        for candidate in candidates {
            retain(
                candidate,
                &[
                    "letter",
                    "volume_guid",
                    "free",
                    "device_info_observed_at",
                    "device_info_age_s",
                ],
            );
        }
    }
    if level == 3 {
        retain(
            &mut frame.snapshot,
            &[
                "id",
                "observed_at",
                "observed_local",
                "age_s",
                "stale",
                "hint",
                "refreshing",
                "incomplete",
            ],
        );
        remove(
            data,
            &[
                "path",
                "target_candidate_count",
                "work_count",
                "observation_count",
            ],
        );
    }
    let is_diff = data.get("grown").is_some();
    if let Some(summary) = data.get_mut("summary") {
        if is_diff {
            remove_sizes(summary);
            remove(summary, &["available_baselines"]);
            if level >= 2 {
                remove(&mut summary["moves"], &["examples"]);
            }
            if level == 3 {
                remove(
                    summary,
                    &[
                        "note",
                        "new_snapshot_id",
                        "new_observed_at",
                        "non_data_metadata_delta",
                        "other_unexplained_delta",
                    ],
                );
            }
            if let Some(fields) = summary.as_object_mut() {
                fields.retain(|_, value| !value.is_null());
            }
            return;
        }
        reduce_summary(summary, level);
    }
}

fn reduce_summary(summary: &mut Value, level: usize) {
    if level == 1 {
        remove(
            &mut summary["breakdown"],
            &["project_groups", "rule_subtotals"],
        );
        if let Some(categories) = summary["breakdown"]["categories"].as_array_mut() {
            categories
                .sort_unstable_by_key(|category| std::cmp::Reverse(category["allocated"].as_u64()));
        }
    } else {
        remove(summary, &["breakdown", "highlights"]);
    }
    if level == 3 {
        remove(&mut summary["headline"], &["text"]);
        remove(summary, &["sections"]);
    }
}

pub(super) fn trim_category(summary: &mut Value) -> bool {
    summary["breakdown"]["categories"]
        .as_array_mut()
        .is_some_and(|categories| categories.len() > 1 && categories.pop().is_some())
}
pub(super) fn reduce_row(section: &str, row: &mut Value, level: usize) {
    if level == 0 {
        return;
    }
    match section {
        "findings" => {
            // The finding is still identified by its rule. Keep its aggregate loss
            // and risk evidence when the full per-project distribution cannot fit.
            if let Some(evidence) = row.get_mut("evidence") {
                retain(
                    evidence,
                    &["matched_paths", "project_count", "minimum_allocated"],
                );
            }
        }
        "work" => {
            if let Some(method) = row.get_mut("method") {
                if let Some(steps) = method.get_mut("steps").and_then(Value::as_array_mut) {
                    steps.truncate(1);
                }
            }
            remove(row, &["alternatives", "profile"]);
            if let Some(plan) = row.get_mut("if_yes") {
                if let Some(target) = plan.get_mut("target") {
                    retain(target, &["letter", "volume_guid", "free"]);
                }
                if level >= 2 {
                    remove_sizes(plan);
                    if let Some(method) = plan.get_mut("method") {
                        retain(method, &["id"]);
                    }
                    remove(plan, &["blocked_reason"]);
                }
            }
        }
        "observations" => remove(row, &["detail"]),
        _ => {}
    }
    if level < 2 {
        return;
    }
    remove_sizes(row);
    remove(
        row,
        &[
            "action",
            "method",
            "evidence",
            "target",
            "locations",
            "reason",
        ],
    );
    if let Some(subject) = row.get_mut("subject") {
        retain(subject, &["path", "allocated"]);
    }
    if let Some(rest) = row.get_mut("rest") {
        remove_sizes(rest);
    }
    if level == 3 {
        // Paths and descriptions can be larger than the whole budget. Leave the
        // row's identifiers and exact amounts so this cursor still consumes it.
        if let Some(allocated) = row.pointer("/subject/allocated").and_then(Value::as_u64) {
            row["allocated"] = json!(allocated);
        }
        retain(
            row,
            &[
                "rule",
                "category",
                "risk",
                "count",
                "total_allocated",
                "reclaimable",
                "allocated_delta",
                "files_delta",
                "old_allocated",
                "new_allocated",
                "dir_old_allocated",
                "dir_new_allocated",
                "rolled_up",
                "rollup",
                "id",
                "recommendation",
                "kind",
                "allocated",
                "frees_on_source",
                "location_count",
                "requires_review",
                "activity",
                "blocked",
                "incomplete",
            ],
        );
    }
}

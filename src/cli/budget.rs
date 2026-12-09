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

pub(super) fn reduce_rest(rest: &mut Value) {
    remove_sizes(rest);
    for section in ["work", "observations", "findings", "unexplained"] {
        if let Some(section) = rest.get_mut(section) {
            remove_sizes(section);
        }
    }
}

pub(super) fn reduce_frame(frame: &mut Frame<'_>, level: usize) {
    let data = &mut frame.data;
    data["details_truncated"] = json!(true);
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
        remove(data, &["target_candidates"]);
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
                "volume",
                "volume_guid",
                "age_s",
                "stale",
                "hint",
                "gaps",
                "unobserved",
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
            if let Some(fields) = summary.as_object_mut() {
                fields.retain(|_, value| !value.is_null());
            }
            return;
        }
        reduce_summary(summary, level);
    }
}

fn reduce_summary(summary: &mut Value, level: usize) {
    remove(summary, &["project_groups"]);
    if level >= 2 {
        remove_sizes(summary);
        remove(
            summary,
            &[
                "target_candidates",
                "top_findings",
                "unexplained_top",
                "largest_location",
                "largest_file_location",
                "largest_cleanup",
                "largest_review",
            ],
        );
        if let Some(categories) = summary.get_mut("categories").and_then(Value::as_array_mut) {
            categories.sort_by_key(|group| std::cmp::Reverse(group["allocated"].as_u64()));
            for category in categories {
                remove_sizes(category);
                if let Some(findings) = category
                    .get_mut("top_findings")
                    .and_then(Value::as_array_mut)
                {
                    for finding in findings {
                        remove_sizes(finding);
                    }
                }
            }
        }
        if let Some(sections) = summary.get_mut("sections").and_then(Value::as_object_mut) {
            for section in sections.values_mut() {
                remove(section, &["command"]);
            }
        }
        if let Some(recommendations) = summary
            .get_mut("recommendations")
            .and_then(Value::as_object_mut)
        {
            for group in recommendations.values_mut() {
                remove_sizes(group);
            }
        }
    } else {
        if let Some(rows) = summary
            .get_mut("top_findings")
            .and_then(Value::as_array_mut)
        {
            rows.truncate(1);
        }
    }
    if level == 3 {
        retain(
            summary,
            &[
                "categories",
                "total_reclaimable",
                "total_allocated",
                "has_unexplained",
                "unexplained_count",
                "unexplained_total_allocated",
                "source_free_before",
                "source_free_after_cleanup",
                "review_max_possible_move",
                "cleanup_requiring_review",
                "recommendations",
            ],
        );
    }
}

pub(super) fn trim_category(summary: &mut Value, keep_one: bool) -> bool {
    let minimum = usize::from(keep_one);
    if let Some(categories) = summary.get_mut("categories").and_then(Value::as_array_mut) {
        return categories.len() > minimum && categories.pop().is_some();
    }
    if let Some(groups) = summary
        .get_mut("recommendations")
        .and_then(Value::as_object_mut)
    {
        if groups.len() > minimum {
            let name = groups
                .iter()
                .min_by_key(|(name, group)| {
                    (name.as_str() == "cleanup", group["allocated"].as_u64())
                })
                .map(|(name, _)| name.clone());
            return name.is_some_and(|name| groups.remove(&name).is_some());
        }
    }
    false
}

pub(super) fn reduce_row(section: &str, row: &mut Value, level: usize) {
    if level == 0 {
        return;
    }
    row["details_truncated"] = json!(true);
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
                "total_reclaimable",
                "allocated_delta",
                "files_delta",
                "old_allocated",
                "new_allocated",
                "id",
                "recommendation",
                "kind",
                "allocated",
                "frees_on_source",
                "location_count",
                "requires_review",
                "blocked",
                "incomplete",
                "details_truncated",
            ],
        );
    }
}

use std::cmp::Reverse;
use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::index::{flags, Index, NodeId};
use crate::insights::{self, Location, Risk, Rule};
use crate::query::is_within;
use crate::query::presentation::{age_days, human, utc};

use super::{identifier, partition, Allocation};

pub(super) struct Group {
    rule: &'static Rule,
    workspace: Option<NodeId>,
    locations: Vec<Location>,
}

pub(super) fn groups(
    index: &dyn Index,
    scope: NodeId,
    min_size: u64,
    reference: i64,
    protected_roots: &[(NodeId, &str)],
) -> Result<Vec<Group>, String> {
    let mut grouped = BTreeMap::new();
    for (rule, location) in insights::cleanup_locations(index, scope, reference)? {
        if protected_roots
            .iter()
            .any(|(root, _)| is_within(index, location.stat.id, *root))
        {
            continue;
        }
        grouped
            .entry((
                rule.id.as_str(),
                location.workspace.unwrap_or(location.stat.id),
            ))
            .or_insert_with(|| Group {
                rule,
                workspace: location.workspace,
                locations: Vec::new(),
            })
            .locations
            .push(location);
    }
    Ok(grouped
        .into_values()
        .filter_map(|mut group| {
            let roots: Vec<_> = group
                .locations
                .iter()
                .map(|location| location.stat)
                .collect();
            let threshold = min_size.max(group.rule.min_bytes);
            if partition::group_allocated(index, &roots) < threshold {
                return None;
            }
            group.locations.sort_unstable_by_key(|location| {
                (
                    location.source_modified == 0,
                    location.source_modified,
                    Reverse(location.stat.allocated),
                    location.stat.id,
                )
            });
            Some(group)
        })
        .collect())
}

impl Group {
    pub fn roots(&self) -> Vec<NodeId> {
        self.locations
            .iter()
            .map(|location| location.stat.id)
            .collect()
    }

    pub fn row(&self, index: &dyn Index, sum: Allocation, reference: i64) -> Value {
        let rule = self.rule;
        let first = &self.locations[0];
        let path = index.path(if self.locations.len() == 1 {
            first.stat.id
        } else {
            self.workspace.unwrap_or(first.stat.id)
        });
        let source = self
            .locations
            .iter()
            .map(|location| location.source_modified)
            .max()
            .unwrap_or(0);
        let age = age_days(source, reference);
        let incomplete = self
            .locations
            .iter()
            .any(|location| location.stat.flags & flags::INCOMPLETE != 0);
        let partial = self
            .locations
            .iter()
            .any(|location| location.partial_target.is_some());
        let requires_review = incomplete || partial || !matches!(rule.risk, Risk::Safe);
        let freed = if incomplete { 0 } else { sum.reclaimable };
        let mut locations = Vec::new();
        for location in &self.locations {
            let mut item = json!({
                "path": index.path(location.stat.id),
                "allocated": location.stat.allocated, "allocated_h": human(location.stat.allocated),
            });
            if let Some(cwd) = location.manifest_dir {
                item["cwd"] = json!(index.path(cwd));
                item["source_age_days"] = json!(age_days(location.source_modified, reference));
                item["artifacts_age_days"] = json!(age_days(location.stat.newest, reference));
            }
            if let Some(profile) = &location.owner_profile {
                item["owner_profile"] = json!(profile);
            }
            if let Some(proof) = location.content_evidence {
                item["content_evidence"] = json!(proof);
            }
            if let Some(target) = location.partial_target {
                item["mixed_target"] = json!(index.path(target));
                let whole = index.stat(target).allocated;
                item["whole_target_allocated"] = json!(whole);
                item["whole_target_allocated_h"] = json!(human(whole));
            }
            locations.push(item);
        }
        let mut method = json!({"id": rule.action.id, "do": rule.action.note, "loss": rule.loss,
                               "current_user_only": rule.action.current_user_only});
        if let Some(command) = rule.action.command.as_ref().filter(|_| !partial) {
            if command.contains("{path}") {
                method["command_template"] = json!(command);
                method["variables"] = json!({"path": "The absolute path of the chosen location."});
            } else {
                method["command"] = json!(command);
            }
        }
        if partial {
            method["id"] = json!("review_generated_subfolders");
            method["do"] = json!("Review the listed Cargo-generated subfolders before removing them. Preserve other paths under the target directory.");
            method["precondition"] =
                json!("Check each listed subfolder for manually stored files before removal.");
        } else if rule.id == "rust-target" {
            method["precondition"] = json!("Verify that Cargo reports the exact listed target directory for each manifest before running cargo clean.");
        }
        let id = identifier(&path, "cleanup", &rule.id);
        let mut row = json!({
            "id": id, "recommendation": if requires_review { "cleanup_after_review" } else { "cleanup_safe" }, "title": rule.title,
            "subject": {"path": path, "allocated": sum.allocated, "allocated_h": human(sum.allocated), "files": sum.files},
            "frees_on_source": freed, "frees_on_source_h": human(freed),
            "method": method, "locations": locations, "location_count": self.locations.len(),
            "evidence": {"rule": rule.id, "category": rule.category, "risk": if partial { Risk::Review } else { rule.risk },
                         "regenerable": insights::regenerable(rule, first.policy),
                         "source_last_modified": utc(source), "source_age_days": age,
                         "artifacts_last_written": utc(sum.newest), "artifacts_age_days": age_days(sum.newest, reference)},
            "profile": {"kind": if rule.workspace.is_some() { "build_tree" } else { "cleanup_candidate" },
                        "io": "unknown", "io_reason": "Allocation and modification metadata do not measure access patterns.",
                        "regenerable": insights::regenerable(rule, first.policy),
                        "needs_always_available": rule.workspace.is_some(),
                        "availability_reason": if rule.workspace.is_some() { "Build tools expect the configured output directory to be reachable." }
                            else { "Confirm the owning application is idle before clearing these contents." }},
        });
        if self.workspace.is_some() {
            row["activity"] = json!(insights::source_activity(age));
        }
        if requires_review {
            row["requires_review"] = json!(true);
        }
        if rule.id == "windows-recycle-bin" {
            let (ages, clues) = insights::recycle_bin_activity(index, first.stat.id, reference);
            row["evidence"]["payload_modified_age"] = ages;
            row["clues"] = json!(clues);
        }
        if partial {
            row["coverage_note"] = json!("Placement counts only verified generated subfolders. Insights can show the allocation of the entire mixed target.");
        }
        if incomplete {
            row["blocked"] = json!(true);
            row["blocked_reason"] = json!("Verify incomplete source observations before cleanup.");
        }
        row
    }
}

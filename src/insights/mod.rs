//! rules/*.toml을 Index에 적용해 "패턴 -> 추천 액션" finding을 만든다. (W2)

mod accounting;
mod rules;
mod unexplained;

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::OnceLock;

use serde_json::{json, Value};

use crate::index::{flags, Index, Kind, NodeId, Stat};
use crate::query::children_stats;
use crate::query::presentation::{age_days, human, utc};
use rules::{Cwd, RuleSet};

pub use rules::CATEGORIES;
pub(crate) use rules::{Risk, Rule};
pub use unexplained::Unexplained;
use unexplained::UnexplainedRemainder;

const LOCATION_LIMIT: usize = 3;
const UNEXPLAINED_LIMIT: usize = 5;
pub(crate) const RECENT_SOURCE_DAYS: u64 = 30;

pub(crate) fn source_activity(age: Option<u64>) -> &'static str {
    match age {
        Some(days) if days <= RECENT_SOURCE_DAYS => "active",
        Some(_) => "idle",
        None => "unknown",
    }
}

pub(crate) fn recycle_bin_activity(
    index: &dyn Index,
    bin: NodeId,
    reference: i64,
) -> (Value, String) {
    let mut bands = [0_u64; 4];
    let users = children_stats(index, bin)
        .filter(|stat| stat.kind == Kind::Dir && index.name(stat.id).starts_with("S-1-"));
    for stat in
        children_stats(index, bin).chain(users.flat_map(|user| children_stats(index, user.id)))
    {
        if !matches!(stat.kind, Kind::File | Kind::Dir)
            || !index
                .name(stat.id)
                .get(..2)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("$R"))
        {
            continue;
        }
        let band = match age_days(stat.newest, reference) {
            Some(0..=7) => 0,
            Some(8..=30) => 1,
            Some(_) => 2,
            None => 3,
        };
        bands[band] += 1;
    }
    let count: u64 = bands.iter().sum();
    let share = |items: u64| items.saturating_mul(100).checked_div(count).unwrap_or(0);
    let details = bands.map(|items| json!({"count": items, "percent": share(items)}));
    let clues = if count == 0 {
        "User-deleted data. No payload modification ages were available.".to_owned()
    } else {
        let percent = |items: u64| items as f64 * 100.0 / count as f64;
        format!("User-deleted data. Of {count} payloads, {:.1}% were modified within 7 days and {:.1}% over 30 days ago.",
            percent(bands[0]), percent(bands[2]))
    };
    (
        json!({"payload_count": count, "basis": "Newest observed modification time for each Recycle Bin payload.",
        "within_7d": details[0], "8_to_30d": details[1], "over_30d": details[2], "unknown": details[3]}),
        clues,
    )
}

fn likely_recreated(rule: &Rule, location: &Location, reference: i64) -> bool {
    location.policy == Policy::Eligible
        && matches!(rule.risk, Risk::Safe)
        && age_days(location.source_modified, reference)
            .is_some_and(|age| age <= RECENT_SOURCE_DAYS)
}

pub struct Findings {
    pub findings: Vec<Finding>,
    pub unexplained: Vec<Unexplained>,
    pub(crate) unexplained_remainder: UnexplainedRemainder,
    unique_allocated: u64,
    unexplained_allocated: u64,
}

pub struct Finding {
    rule: &'static Rule,
    locations: Vec<Location>,
    pub allocated: u64,
    pub reclaimable: u64,
    incomplete: bool,
    policy: Policy,
    pub(crate) summary_allocated: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Policy {
    Eligible,
    MissingEvidence,
    MixedContents,
    OtherProfile,
}

pub(crate) fn regenerable(rule: &Rule, policy: Policy) -> Value {
    if matches!(policy, Policy::MissingEvidence | Policy::MixedContents) {
        json!("unknown")
    } else {
        json!(rule.regenerable)
    }
}

pub(crate) struct Location {
    pub stat: Stat,
    pub workspace: Option<NodeId>,
    pub manifest_dir: Option<NodeId>,
    pub source_modified: i64,
    pub owner_profile: Option<String>,
    pub content_evidence: Option<&'static str>,
    pub policy: Policy,
    pub partial_target: Option<NodeId>,
}

impl Findings {
    pub fn summary(&self, index: &dyn Index) -> Value {
        let mut categories: BTreeMap<&str, Vec<&Finding>> = BTreeMap::new();
        let mut rules: BTreeMap<&str, (usize, usize, u64, u64, u64)> = BTreeMap::new();
        let mut retained = Vec::new();
        for finding in &self.findings {
            if finding.rule.retain {
                retained.push(finding);
                continue;
            }
            categories
                .entry(&finding.rule.category)
                .or_default()
                .push(finding);
            let (count, locations, allocated, safe, review) =
                rules.entry(&finding.rule.id).or_default();
            *count += 1;
            *locations += finding.locations.len();
            *allocated += finding.summary_allocated;
            if finding.cleanup() {
                *safe += finding.reclaimable;
            } else {
                *review += finding.reclaimable;
            }
        }
        let categories: Vec<_> = categories.into_iter().map(|(category, mut group)| {
            let allocated: u64 = group.iter().map(|item| item.summary_allocated).sum();
            group.sort_unstable_by_key(|item| (Reverse(item.allocated), item.rule.id.as_str(), item.policy));
            json!({
                "category": category, "count": group.len(), "allocated": allocated, "allocated_h": human(allocated),
                "top_findings": group.iter().take(2).map(|item| json!({
                    "id": item.id(), "title": item.rule.title, "allocated": item.allocated, "allocated_h": human(item.allocated),
                    "risk": if item.policy == Policy::Eligible && !item.incomplete { item.rule.risk } else { Risk::Review },
                })).collect::<Vec<_>>(),
            })
        }).collect();
        retained.sort_unstable_by_key(|item| {
            (Reverse(item.allocated), item.rule.id.as_str(), item.policy)
        });
        let retained_allocated: u64 = retained.iter().map(|item| item.summary_allocated).sum();
        let retained_top: Vec<_> = retained.iter().enumerate().filter(|(i, item)| {
            *i < 2 || item.rule.id == "tsa-snapshot-store"
        }).map(|(_, item)| {
            let mut row = json!({
            "id": item.id(), "title": item.rule.title, "category": item.rule.category,
            "allocated": item.allocated, "allocated_h": human(item.allocated), "recommendation": "keep_on_ssd",
            });
            if item.rule.id == "tsa-snapshot-store" {
                row["note"] = json!(item.rule.action.note);
            }
            row
        }).collect();
        let rule_subtotals: Vec<_> = rules
            .into_iter()
            .filter(|(_, (count, _, _, _, _))| *count > 1)
            .map(|(rule, (count, locations, allocated, safe, review))| {
                json!({
                    "rule": rule, "findings": count, "locations": locations,
                    "allocated": allocated, "allocated_h": human(allocated),
                    "reclaimable_safe": safe, "reclaimable_needs_review": review,
                })
            })
            .collect();
        let candidates = self.findings.iter().filter(|finding| !finding.rule.retain);
        let largest = candidates.clone().flat_map(|finding| finding.locations.iter().map(move |location| (finding, location)))
            .max_by_key(|(_, location)| (location.stat.allocated, Reverse(location.stat.id)))
            .map(|(finding, location)| json!({
                "rule": finding.rule.id, "path": index.path(location.stat.id),
                "allocated": location.stat.allocated, "allocated_h": human(location.stat.allocated),
            }));
        let max_file = candidates.flat_map(|finding| finding.locations.iter().filter(|location| location.stat.kind == Kind::File).map(move |location| (finding, location)))
            .max_by_key(|(_, location)| (location.stat.allocated, Reverse(location.stat.id)))
            .map(|(finding, location)| json!({
                "rule": finding.rule.id, "path": index.path(location.stat.id),
                "allocated": location.stat.allocated, "allocated_h": human(location.stat.allocated),
            }));
        let (reclaimable_safe, reclaimable_needs_review) =
            self.findings
                .iter()
                .fold((0, 0), |(safe, review), finding| {
                    if finding.cleanup() {
                        (safe + finding.reclaimable, review)
                    } else {
                        (safe, review + finding.reclaimable)
                    }
                });
        let unexplained_top: Vec<_> = self.unexplained.iter().take(3).map(|row| json!({
            "path": index.path(row.stat.id), "allocated": row.allocated, "allocated_h": human(row.allocated),
        })).collect();
        let mut summary = json!({
            "headline": {
                "reclaimable_safe": reclaimable_safe,
                "reclaimable_needs_review": reclaimable_needs_review,
                "unexplained_allocated": self.unexplained_allocated,
                "text": format!("Safe findings account for {} across rule matches. Placement uses a default 1 GB cleanup group minimum and requires review for entire groups that include mixed targets. Use placement for actionable savings. {} needs review. No rule matched {} of observed allocation in this scope.",
                    human(reclaimable_safe), human(reclaimable_needs_review), human(self.unexplained_allocated)),
            },
            "highlights": {"unexplained_top": unexplained_top,
                "largest_location": largest, "largest_file_location": max_file},
            "breakdown": {
                "categories": categories, "rule_subtotals": rule_subtotals,
                "rule_matched_allocated": self.unique_allocated, "rule_matched_allocated_h": human(self.unique_allocated),
            },
        });
        if !retained.is_empty() {
            summary["breakdown"]["retained"] = json!({
                "count": retained.len(), "allocated": retained_allocated,
                "allocated_h": human(retained_allocated), "top_findings": retained_top,
                "note": "Category totals exclude these managed paths.",
            });
        }
        summary
    }
}

impl Finding {
    fn id(&self) -> String {
        crate::query::presentation::item_id("finding", (&self.rule.id, self.policy as u8))
    }

    pub fn cleanup(&self) -> bool {
        self.policy == Policy::Eligible && !self.incomplete && matches!(self.rule.risk, Risk::Safe)
    }

    pub fn json(&self, index: &dyn Index, reference: i64, location_limit: usize) -> Value {
        let location_limit = location_limit.min(LOCATION_LIMIT);
        let rule = self.rule;
        let sample = &self.locations[..self.locations.len().min(location_limit)];
        let omitted = &self.locations[sample.len()..];
        let omitted_allocated: u64 = omitted.iter().map(|location| location.stat.allocated).sum();
        let omitted_reclaimable = rule.suggested_reclaimable(
            omitted
                .iter()
                .map(|location| location.stat.reclaimable)
                .sum(),
        );
        let cwd: BTreeSet<_> = match rule.action.cwd {
            Cwd::None => BTreeSet::new(),
            Cwd::Workspace => sample
                .iter()
                .filter_map(|location| location.manifest_dir)
                .map(|id| index.path(id))
                .collect(),
        };
        let mut evidence = json!({
            "matched_paths": self.locations.len(),
            "minimum_allocated": rule.min_bytes,
            "minimum_allocated_h": human(rule.min_bytes),
        });
        if rule.workspace.is_some() {
            let mut projects = BTreeMap::new();
            for location in &self.locations {
                let entry = projects
                    .entry(location.workspace)
                    .or_insert((0_i64, 0_i64, 0_u64));
                entry.0 = entry.0.max(location.source_modified);
                entry.1 = entry.1.max(location.stat.newest);
                entry.2 += location.stat.reclaimable;
            }
            evidence["project_count"] = json!(projects.len());
            evidence["source_age_distribution"] =
                distribution(projects.values().map(|entry| (entry.0, entry.2)), reference);
            evidence["artifact_age_distribution"] =
                distribution(projects.values().map(|entry| (entry.1, entry.2)), reference);
            if let Some(location) = self.locations.iter().find(|location| {
                projects
                    .get(&location.workspace)
                    .and_then(|project| age_days(project.0, reference))
                    .is_some_and(|days| days > 30)
            }) {
                evidence["largest_location_in_project_over_30d"] = location.json(index, reference);
            }
        }
        let eligible = self.policy == Policy::Eligible;
        let (action_id, action_note) = match self.policy {
            Policy::Eligible => (rule.action.id.as_str(), rule.action.note.as_str()),
            Policy::MissingEvidence => ("verify_contents", "Confirm this directory contains only generated artifacts before removing anything."),
            Policy::MixedContents => ("review_mixed_target", "This target also contains paths that could not be identified as generated. Preserve those files before cleaning."),
            Policy::OtherProfile => ("review_other_profile", "Ask the owning profile to check this location before clearing it."),
        };
        let mut action = json!({
            "id": action_id, "cwd": cwd, "note": action_note, "current_user_only": rule.action.current_user_only,
        });
        if let Some(command) = rule.action.command.as_ref().filter(|_| eligible) {
            if command.contains("{path}") {
                action["command_template"] = json!(command);
                action["variables"] =
                    json!({"path": "Absolute location.path displayed for the selected item"});
            } else {
                action["command"] = json!(command);
            }
        }
        if eligible && rule.id == "rust-target" {
            action["precondition"] = json!("Verify that Cargo reports this exact target directory for the manifest before running cargo clean.");
        }
        let profiles: BTreeSet<_> = self
            .locations
            .iter()
            .filter_map(|location| location.owner_profile.as_deref())
            .collect();
        let regenerable = regenerable(rule, self.policy);
        let largest = self
            .locations
            .iter()
            .map(|location| location.stat.allocated)
            .max()
            .unwrap_or(0);
        let mut value = json!({
            "id": self.id(),
            "rule": rule.id,
            "category": rule.category,
            "title": rule.title,
            "total_allocated": self.allocated,
            "total_allocated_h": human(self.allocated),
            "reclaimable": self.reclaimable,
            "reclaimable_h": human(self.reclaimable),
            "count": self.locations.len(),
            "regenerable": regenerable,
            "risk": if eligible && !self.incomplete { rule.risk } else { Risk::Review },
            "owner_profiles": profiles,
            "action": action,
            "loss": if eligible { rule.loss.as_str() } else { "The impact of removal requires review." },
            "evidence": evidence,
            "locations": sample.iter().map(|location| {
                let mut value = location.json(index, reference);
                if rule.retain {
                    value["reclaimable"] = json!(0);
                    value["reclaimable_h"] = json!(human(0));
                }
                if rule.workspace.is_some() {
                    value["activity"] = json!(source_activity(age_days(location.source_modified, reference)));
                }
                value
            }).collect::<Vec<_>>(),
            "rest": {
                "count": omitted.len(),
                "allocated": omitted_allocated,
                "allocated_h": human(omitted_allocated),
                "reclaimable": omitted_reclaimable,
                "reclaimable_h": human(omitted_reclaimable),
            },
            "largest_location_allocated": largest,
            "largest_location_allocated_h": human(largest),
        });
        if rule.retain {
            value["recommendation"] = json!("keep_on_ssd");
            let note = if rule.active_disk_image() {
                "Keep this runtime disk image available. Its allocated space is excluded from cleanup estimates."
            } else {
                &rule.action.note
            };
            value["action"] = json!({"note": note});
        }
        if rule.id == "windows-recycle-bin" {
            if let Some(location) = self.locations.first() {
                let (ages, clues) = recycle_bin_activity(index, location.stat.id, reference);
                value["evidence"]["payload_modified_age"] = ages;
                value["clues"] = json!(clues);
            }
        }
        if self.incomplete {
            value["incomplete"] = json!(true);
        }
        if rule.workspace.is_some() {
            let mut activities = self
                .locations
                .iter()
                .map(|location| source_activity(age_days(location.source_modified, reference)));
            if let Some(first) = activities.next() {
                value["activity"] = json!(if activities.all(|state| state == first) {
                    first
                } else {
                    "mixed"
                });
            }
        }
        value
    }
}

impl Location {
    fn json(&self, index: &dyn Index, reference: i64) -> Value {
        let stat = self.stat;
        let mut location = json!({
            "path": index.path(stat.id),
            "project_root": self.workspace.map(|id| index.path(id)),
            "allocated": stat.allocated,
            "allocated_h": human(stat.allocated),
            "reclaimable": stat.reclaimable,
            "reclaimable_h": human(stat.reclaimable),
            "newest": utc(stat.newest),
            "age_days": age_days(stat.newest, reference),
        });
        if stat.flags & flags::INCOMPLETE != 0 {
            location["incomplete"] = json!(true);
        }
        if let Some(manifest_dir) = self.manifest_dir {
            location["cwd"] = json!(index.path(manifest_dir));
            location["source_last_modified"] = json!(utc(self.source_modified));
            location["source_age_days"] = json!(age_days(self.source_modified, reference));
            location["artifacts_last_written"] = json!(utc(stat.newest));
            location["artifacts_age_days"] = json!(age_days(stat.newest, reference));
        }
        if let Some(owner) = &self.owner_profile {
            location["owner_profile"] = json!(owner);
            location["current_user_profile"] = json!(self.policy != Policy::OtherProfile);
        }
        if let Some(proof) = self.content_evidence {
            location["content_evidence"] = json!(proof);
        }
        if self.policy == Policy::MixedContents {
            location["coverage_note"] = json!("This amount covers the entire target. Placement may count only verified generated subfolders.");
        }
        location
    }
}

fn distribution(entries: impl IntoIterator<Item = (i64, u64)>, reference: i64) -> Value {
    let mut bands = [(0, 0); 4];
    for (modified, reclaimable) in entries {
        let band = match age_days(modified, reference) {
            Some(0..=7) => 0,
            Some(8..=30) => 1,
            Some(_) => 2,
            None => 3,
        };
        bands[band].0 += 1;
        bands[band].1 += reclaimable;
    }
    let values = bands.map(|(projects, reclaimable)| {
        json!({
            "projects": projects, "reclaimable": reclaimable, "reclaimable_h": human(reclaimable),
        })
    });
    json!({"within_7d": values[0], "8_to_30d": values[1], "over_30d": values[2], "unknown": values[3]})
}

fn rule_set() -> Result<&'static RuleSet, String> {
    static RULES: OnceLock<Result<RuleSet, String>> = OnceLock::new();
    RULES
        .get_or_init(RuleSet::embedded)
        .as_ref()
        .map_err(Clone::clone)
}

pub(crate) fn storage_rule(
    index: &dyn Index,
    stat: Stat,
    reference: i64,
) -> Result<Option<&'static Rule>, String> {
    let rules = rule_set()?;
    Ok(rules
        .matching(index, stat, reference)
        .find(|&number| stat.allocated >= rules.all[number].min_bytes)
        .map(|number| &rules.all[number]))
}

pub(crate) fn cleanup_locations(
    index: &dyn Index,
    scope: NodeId,
    reference: i64,
) -> Result<Vec<(&'static Rule, Location)>, String> {
    let rules = rule_set()?;
    let mut found = Vec::new();
    let mut source_times = BTreeMap::new();
    let profiles = Profiles::detect(index);
    let mut pending = vec![index.stat(scope)];
    while let Some(stat) = pending.pop() {
        if stat.kind != Kind::Dir || stat.allocated == 0 {
            continue;
        }
        let rule = rules
            .matching(index, stat, reference)
            .map(|number| &rules.all[number])
            .find(|rule| matches!(rule.risk, Risk::Safe) || rule.id == "windows-recycle-bin");
        if let Some(rule) = rule {
            let location = make_location(index, stat, rule, &mut source_times, &profiles);
            match location.policy {
                Policy::Eligible => found.push((rule, location)),
                Policy::MixedContents => {
                    for generated in rust_output_dirs(index, stat.id).0 {
                        let mut partial =
                            make_location(index, stat, rule, &mut source_times, &profiles);
                        partial.stat = generated;
                        partial.content_evidence = Some(".fingerprint/");
                        partial.partial_target = Some(stat.id);
                        found.push((rule, partial));
                    }
                }
                Policy::MissingEvidence | Policy::OtherProfile => {}
            }
        } else {
            pending.extend(children_stats(index, stat.id).filter(|child| child.kind == Kind::Dir));
        }
    }
    Ok(found)
}

pub fn collect(
    index: &dyn Index,
    scope: NodeId,
    category: Option<&str>,
    min_size: u64,
    reference: i64,
) -> Result<Findings, String> {
    let rules = rule_set()?;
    let scope_stat = index.stat(scope);
    let cutoff = rules
        .all
        .iter()
        .map(|rule| rule.min_bytes)
        .min()
        .unwrap_or(0)
        .max(min_size);
    let mut locations: BTreeMap<(usize, Policy), Vec<Location>> = BTreeMap::new();
    let mut classified = Vec::new();
    let mut source_times = BTreeMap::new();
    let profiles = Profiles::detect(index);
    let mut pending = vec![scope_stat];
    while let Some(stat) = pending.pop() {
        if stat.allocated < cutoff {
            continue;
        }
        let qualifying_rule = rules
            .matching(index, stat, reference)
            .find(|&number| stat.allocated >= rules.all[number].min_bytes);
        if let Some(number) = qualifying_rule {
            classified.push(Stat {
                reclaimable: rules.all[number].suggested_reclaimable(stat.reclaimable),
                ..stat
            });
            if category.is_none_or(|name| name == rules.all[number].category) {
                let location = make_location(
                    index,
                    stat,
                    &rules.all[number],
                    &mut source_times,
                    &profiles,
                );
                locations
                    .entry((number, location.policy))
                    .or_default()
                    .push(location);
            }
        } else if stat.kind == Kind::Dir {
            pending.extend(children_stats(index, stat.id));
        }
    }

    let mut summary_shared = HashMap::new();
    let mut findings: Vec<_> = locations
        .into_iter()
        .map(|((number, policy), mut locations)| {
            locations.sort_unstable_by_key(|location| {
                (
                    likely_recreated(&rules.all[number], location, reference),
                    Reverse(location.stat.allocated),
                    Reverse(location.stat.reclaimable),
                    location.stat.id,
                )
            });
            let (allocated, reclaimable, summary_allocated) =
                accounting::totals(index, &locations, &mut summary_shared);
            let reclaimable = rules.all[number].suggested_reclaimable(reclaimable);
            Finding {
                rule: &rules.all[number],
                allocated,
                reclaimable,
                policy,
                summary_allocated,
                incomplete: locations
                    .iter()
                    .any(|location| location.stat.flags & flags::INCOMPLETE != 0),
                locations,
            }
        })
        .collect();
    findings.sort_unstable_by_key(|finding| {
        (
            finding
                .locations
                .iter()
                .all(|location| likely_recreated(finding.rule, location, reference)),
            Reverse(finding.reclaimable),
            finding.rule.id.as_str(),
        )
    });
    let (unexplained, unexplained_allocated, unexplained_remainder) =
        unexplained::collect(index, scope_stat, &classified, min_size, UNEXPLAINED_LIMIT);
    let unique_allocated = findings
        .iter()
        .map(|finding| finding.summary_allocated)
        .sum();
    Ok(Findings {
        findings,
        unexplained,
        unexplained_remainder,
        unique_allocated,
        unexplained_allocated,
    })
}

fn make_location(
    index: &dyn Index,
    stat: Stat,
    rule: &'static Rule,
    source_times: &mut BTreeMap<(NodeId, &'static str), i64>,
    profiles: &Profiles,
) -> Location {
    let manifest = stat.parent.zip(rule.workspace.as_deref());
    let workspace = manifest.map(|(parent, marker)| project_root(index, parent, marker));
    let source_modified = manifest.map_or(0, |(parent, marker)| {
        *source_times
            .entry((parent, marker))
            .or_insert_with(|| source_modified(index, parent, marker))
    });
    let (policy, owner_profile, content_evidence) = location_policy(index, stat, rule, profiles);
    Location {
        stat,
        workspace,
        manifest_dir: manifest.map(|(id, _)| id),
        source_modified,
        owner_profile,
        content_evidence,
        policy,
        partial_target: None,
    }
}

pub(crate) struct Profiles {
    current: Option<NodeId>,
    users: Option<NodeId>,
}

impl Profiles {
    pub(crate) fn detect(index: &dyn Index) -> Self {
        Self {
            current: std::env::var("USERPROFILE")
                .ok()
                .and_then(|path| index.resolve(&path)),
            users: index.child(index.root(), "Users"),
        }
    }

    fn owner(&self, index: &dyn Index, stat: Stat) -> Option<(NodeId, bool)> {
        let mut stat = stat;
        loop {
            if Some(stat.id) == self.current {
                return Some((stat.id, true));
            }
            let parent = stat.parent?;
            if Some(parent) == self.users {
                return Some((stat.id, false));
            }
            stat = index.stat(parent);
        }
    }
}

pub(crate) fn location_policy(
    index: &dyn Index,
    stat: Stat,
    rule: &'static Rule,
    profiles: &Profiles,
) -> (Policy, Option<String>, Option<&'static str>) {
    let owner = profiles.owner(index, stat);
    let evidence = rule.content_evidence(index, stat.id);
    let policy = if owner.is_some_and(|(_, current)| !current) {
        Policy::OtherProfile
    } else if rule.requires_content_evidence() && evidence.is_none() {
        Policy::MissingEvidence
    } else if rule.id == "rust-target" && rust_output_dirs(index, stat.id).1 {
        Policy::MixedContents
    } else {
        Policy::Eligible
    };
    (policy, owner.map(|(id, _)| index.path(id)), evidence)
}

// Cargo markers identify the build tree. They do not identify unrelated siblings as generated.
fn rust_output_dirs(index: &dyn Index, target: NodeId) -> (Vec<Stat>, bool) {
    let fingerprint = |stat: Stat| {
        stat.kind == Kind::Dir
            && index
                .child(stat.id, ".fingerprint")
                .is_some_and(|id| index.stat(id).kind == Kind::Dir)
    };
    let mut generated = Vec::new();
    let mut mixed = false;
    for child in children_stats(index, target) {
        let name = index.name(child.id);
        if child.kind == Kind::File
            && [
                "CACHEDIR.TAG",
                ".rustc_info.json",
                ".rustdoc_fingerprint.json",
            ]
            .iter()
            .any(|known| name.eq_ignore_ascii_case(known))
        {
            continue;
        }
        if fingerprint(child) {
            generated.push(child);
        } else if child.kind == Kind::Dir
            && ["x86_64-", "i686-", "aarch64-"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
        {
            let profiles: Vec<_> = children_stats(index, child.id)
                .filter(|stat| fingerprint(*stat))
                .collect();
            mixed |= profiles.len() != index.children(child.id).len();
            generated.extend(profiles);
        } else if child.kind != Kind::Dir
            || !name.eq_ignore_ascii_case("tmp")
            || !index.children(child.id).is_empty()
        {
            mixed = true;
        }
    }
    (generated, mixed)
}

fn project_root(index: &dyn Index, parent: NodeId, marker: &str) -> NodeId {
    let mut current = Some(parent);
    let mut project = parent;
    while let Some(id) = current {
        if index.child(id, ".git").is_some() {
            return id;
        }
        if index
            .child(id, marker)
            .is_some_and(|child| index.stat(child).kind == Kind::File)
        {
            project = id;
        }
        current = index.stat(id).parent;
    }
    project
}

pub(crate) fn source_modified(index: &dyn Index, workspace: NodeId, marker: &str) -> i64 {
    let extensions: &[&str] = match marker {
        "Cargo.toml" => &["rs"],
        "package.json" => &["js", "jsx", "ts", "tsx", "cjs", "mjs", "vue", "svelte"],
        "pyproject.toml" => &["py", "pyi", "pyx"],
        "go.mod" => &["go"],
        "pom.xml" | "settings.gradle" | "settings.gradle.kts" => {
            &["java", "kt", "kts", "scala", "groovy"]
        }
        ".git" => &[
            "rs", "go", "py", "js", "jsx", "ts", "tsx", "c", "cpp", "h", "hpp", "cs", "java", "kt",
        ],
        _ => &[],
    };
    let mut newest = 0;
    let mut pending = vec![index.children(workspace).iter()];
    while let Some(children) = pending.last_mut() {
        let Some(&id) = children.next() else {
            pending.pop();
            continue;
        };
        let stat = index.stat(id);
        let name = index.name(id);
        if stat.kind == Kind::Dir
            && ![
                "target",
                ".git",
                "node_modules",
                ".venv",
                "dist",
                ".next",
                ".turbo",
                "__pycache__",
            ]
            .iter()
            .any(|skip| name.eq_ignore_ascii_case(skip))
        {
            pending.push(index.children(id).iter());
        } else if stat.kind == Kind::File
            && (extensions
                .iter()
                .any(|ext| crate::query::extension(name).eq_ignore_ascii_case(ext))
                || name.eq_ignore_ascii_case(marker))
        {
            newest = newest.max(stat.modified);
        }
    }
    newest
}

pub fn explain_rules(
    index: &dyn Index,
    scope: NodeId,
    reference: i64,
) -> Result<Vec<Value>, String> {
    let rules = rule_set()?;
    let profiles = Profiles::detect(index);
    let mut matched = Vec::new();
    let mut current = Some(scope);
    while let Some(id) = current {
        let stat = index.stat(id);
        for number in rules.matching(index, stat, reference) {
            let rule = &rules.all[number];
            let (policy, owner, proof) = location_policy(index, stat, rule, &profiles);
            let mut evidence = json!({
                "rule": rule.id,
                "category": rule.category,
                "title": rule.title,
                "matched_path": index.path(id),
                "minimum_met": stat.allocated >= rule.min_bytes,
                "risk": if policy == Policy::Eligible { rule.risk } else { Risk::Review },
                "action_id": match policy {
                    Policy::Eligible => rule.action.id.as_str(),
                    Policy::MissingEvidence => "verify_contents",
                    Policy::MixedContents => "review_mixed_target",
                    Policy::OtherProfile => "review_other_profile",
                },
                "owner_profile": owner, "content_evidence": proof,
            });
            if rule.retain {
                if rule.active_disk_image() {
                    evidence["action_id"] = json!("keep_runtime_disk");
                }
                evidence["recommendation"] = json!("keep_on_ssd");
            }
            matched.push(evidence);
        }
        current = stat.parent;
    }
    Ok(matched)
}

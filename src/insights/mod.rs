//! rules/*.toml을 Index에 적용해 "패턴 -> 추천 액션" finding을 만든다. (W2)

mod rules;

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde_json::{json, Value};

use crate::index::{flags, Index, Kind, NodeId, Stat};
use crate::query::children_stats;
use crate::query::presentation::{age_days, human, utc};
use rules::{Cwd, RuleSet};

pub use rules::CATEGORIES;
pub(crate) use rules::{Risk, Rule};

const LOCATION_LIMIT: usize = 3;
const UNEXPLAINED_LIMIT: usize = 5;

pub struct Findings {
    pub findings: Vec<Finding>,
    pub unexplained: Vec<Unexplained>,
}

pub struct Finding {
    rule: &'static Rule,
    locations: Vec<Location>,
    pub allocated: u64,
    pub reclaimable: u64,
    incomplete: bool,
}

struct Location {
    stat: Stat,
    workspace: Option<NodeId>,
    manifest_dir: Option<NodeId>,
    source_modified: i64,
}

impl Findings {
    pub fn summary(&self, index: &dyn Index) -> Value {
        let mut categories: BTreeMap<&str, (usize, u64, u64)> = BTreeMap::new();
        for finding in &self.findings {
            let (count, allocated, reclaimable) =
                categories.entry(&finding.rule.category).or_default();
            *count += 1;
            *allocated += finding.allocated;
            *reclaimable += finding.reclaimable;
        }
        let categories: Vec<_> = categories.into_iter().map(|(category, (count, allocated, reclaimable))| json!({
            "category": category, "count": count, "allocated": allocated, "allocated_h": human(allocated),
            "reclaimable": reclaimable, "reclaimable_h": human(reclaimable),
        })).collect();
        let top: Vec<_> = self
            .findings
            .iter()
            .take(3)
            .map(|finding| {
                json!({
                    "rule": finding.rule.id, "title": finding.rule.title,
                    "reclaimable": finding.reclaimable, "reclaimable_h": human(finding.reclaimable),
                })
            })
            .collect();
        let largest = self.findings.iter().flat_map(|finding| finding.locations.first().map(|location| (finding, location)))
            .max_by_key(|(_, location)| (location.stat.allocated, Reverse(location.stat.id)))
            .map(|(finding, location)| json!({
                "rule": finding.rule.id, "path": index.path(location.stat.id),
                "allocated": location.stat.allocated, "allocated_h": human(location.stat.allocated),
                "reclaimable": location.stat.reclaimable, "reclaimable_h": human(location.stat.reclaimable),
            }));
        let max_file = self.findings.iter().flat_map(|finding| finding.locations.iter().filter(|location| location.stat.kind == Kind::File).map(move |location| (finding, location)))
            .max_by_key(|(_, location)| (location.stat.allocated, Reverse(location.stat.id)))
            .map(|(finding, location)| json!({
                "rule": finding.rule.id, "path": index.path(location.stat.id),
                "allocated": location.stat.allocated, "allocated_h": human(location.stat.allocated),
            }));
        let reclaimable: u64 = self
            .findings
            .iter()
            .map(|finding| finding.reclaimable)
            .sum();
        json!({
            "categories": categories, "top_findings": top,
            "total_reclaimable": reclaimable, "total_reclaimable_h": human(reclaimable),
            "has_unexplained": !self.unexplained.is_empty(), "unexplained_count": self.unexplained.len(),
            "largest_location": largest, "largest_file_location": max_file,
        })
    }
}

impl Finding {
    pub fn json(&self, index: &dyn Index, reference: i64, location_limit: usize) -> Value {
        let location_limit = location_limit.min(LOCATION_LIMIT);
        let rule = self.rule;
        let sample = &self.locations[..self.locations.len().min(location_limit)];
        let omitted = &self.locations[sample.len()..];
        let omitted_allocated: u64 = omitted.iter().map(|location| location.stat.allocated).sum();
        let omitted_reclaimable: u64 = omitted
            .iter()
            .map(|location| location.stat.reclaimable)
            .sum();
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
        let mut action = json!({"id": rule.action.id, "cwd": cwd, "note": rule.action.note});
        if let Some(command) = &rule.action.command {
            if command.contains("{path}") {
                action["command_template"] = json!(command);
                action["variables"] =
                    json!({"path": "Absolute location.path displayed for the selected item"});
            } else {
                action["command"] = json!(command);
            }
        }
        let largest = self
            .locations
            .first()
            .map(|location| location.stat.allocated)
            .unwrap_or(0);
        let mut value = json!({
            "rule": rule.id,
            "category": rule.category,
            "title": rule.title,
            "total_allocated": self.allocated,
            "total_allocated_h": human(self.allocated),
            "total_reclaimable": self.reclaimable,
            "total_reclaimable_h": human(self.reclaimable),
            "count": self.locations.len(),
            "regenerable": rule.regenerable,
            "risk": rule.risk,
            "action": action,
            "loss": rule.loss,
            "evidence": evidence,
            "locations": sample.iter().map(|location| location.json(index, reference)).collect::<Vec<_>>(),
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
        if self.incomplete {
            value["incomplete"] = json!(true);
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

pub struct Unexplained {
    stat: Stat,
    pub allocated: u64,
    classified_reclaimable: u64,
}

impl Unexplained {
    pub fn json(&self, index: &dyn Index) -> Value {
        let mut value = json!({
            "path": index.path(self.stat.id),
            "allocated": self.allocated,
            "allocated_h": human(self.allocated),
            "scope_allocated": self.stat.allocated,
            "scope_allocated_h": human(self.stat.allocated),
            "classified_reclaimable": self.classified_reclaimable,
            "classified_reclaimable_h": human(self.classified_reclaimable),
        });
        if self.stat.flags & flags::INCOMPLETE != 0 {
            value["incomplete"] = json!(true);
        }
        value
    }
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
    let mut locations: BTreeMap<usize, Vec<Location>> = BTreeMap::new();
    let mut unexplained = Vec::new();
    let mut source_times = BTreeMap::new();
    let qualifying_rule = |stat: Stat| {
        if stat.allocated < cutoff {
            return None;
        }
        rules
            .matching(index, stat, reference)
            .find(|&number| stat.allocated >= rules.all[number].min_bytes)
    };

    if let Some(number) = qualifying_rule(scope_stat) {
        if category.is_none_or(|name| name == rules.all[number].category) {
            locations.entry(number).or_default().push(make_location(
                index,
                scope_stat,
                &rules.all[number],
                &mut source_times,
            ));
        }
    } else {
        for branch in children_stats(index, scope) {
            let mut pending = vec![branch];
            let mut covered = false;
            let mut classified_reclaimable = 0;
            while let Some(stat) = pending.pop() {
                if stat.allocated < cutoff {
                    continue;
                }
                if let Some(number) = qualifying_rule(stat) {
                    classified_reclaimable += stat.reclaimable;
                    covered |= stat.id == branch.id;
                    if category.is_none_or(|name| name == rules.all[number].category) {
                        locations.entry(number).or_default().push(make_location(
                            index,
                            stat,
                            &rules.all[number],
                            &mut source_times,
                        ));
                    }
                    // A matching subtree already accounts for all of its descendants.
                } else if stat.kind == Kind::Dir {
                    pending.extend(children_stats(index, stat.id));
                }
            }
            let allocated = branch.allocated.saturating_sub(classified_reclaimable);
            if branch.kind == Kind::Dir && !covered && allocated > 0 && allocated >= min_size {
                unexplained.push(Unexplained {
                    stat: branch,
                    allocated,
                    classified_reclaimable,
                });
            }
        }
    }

    let mut findings: Vec<_> = locations
        .into_iter()
        .map(|(number, mut locations)| {
            locations.sort_unstable_by_key(|location| {
                (
                    Reverse(location.stat.allocated),
                    Reverse(location.stat.reclaimable),
                    location.stat.id,
                )
            });
            Finding {
                rule: &rules.all[number],
                allocated: locations
                    .iter()
                    .map(|location| location.stat.allocated)
                    .sum(),
                reclaimable: locations
                    .iter()
                    .map(|location| location.stat.reclaimable)
                    .sum(),
                incomplete: locations
                    .iter()
                    .any(|location| location.stat.flags & flags::INCOMPLETE != 0),
                locations,
            }
        })
        .collect();
    findings
        .sort_unstable_by_key(|finding| (Reverse(finding.reclaimable), finding.rule.id.as_str()));
    unexplained.sort_unstable_by_key(|row| (Reverse(row.allocated), row.stat.id));
    unexplained.truncate(UNEXPLAINED_LIMIT);
    Ok(Findings {
        findings,
        unexplained,
    })
}

fn make_location(
    index: &dyn Index,
    stat: Stat,
    rule: &'static Rule,
    source_times: &mut BTreeMap<(NodeId, &'static str), i64>,
) -> Location {
    let manifest = stat.parent.zip(rule.workspace.as_deref());
    let workspace = manifest.map(|(parent, marker)| project_root(index, parent, marker));
    let source_modified = manifest.map_or(0, |(parent, marker)| {
        *source_times
            .entry((parent, marker))
            .or_insert_with(|| source_modified(index, parent, marker))
    });
    Location {
        stat,
        workspace,
        manifest_dir: manifest.map(|(id, _)| id),
        source_modified,
    }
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
    let mut matched = Vec::new();
    let mut current = Some(scope);
    while let Some(id) = current {
        let stat = index.stat(id);
        for number in rules.matching(index, stat, reference) {
            let rule = &rules.all[number];
            matched.push(json!({
                "rule": rule.id,
                "category": rule.category,
                "title": rule.title,
                "matched_path": index.path(id),
                "minimum_met": stat.allocated >= rule.min_bytes,
                "risk": rule.risk,
                "action_id": rule.action.id,
            }));
        }
        current = stat.parent;
    }
    Ok(matched)
}

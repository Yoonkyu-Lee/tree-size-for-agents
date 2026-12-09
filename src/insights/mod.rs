//! rules/*.toml을 Index에 적용해 "패턴 -> 추천 액션" finding을 만든다. (W2)

mod rules;

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde_json::{json, Value};

use crate::index::{flags, Index, Kind, NodeId, Stat};
use crate::query::children_stats;
use crate::query::presentation::{age_days, human, utc};
use rules::{Cwd, Rule, RuleSet};

pub use rules::CATEGORIES;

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
    source_modified: i64,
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
        let newest = self
            .locations
            .iter()
            .map(|location| location.stat.newest)
            .max()
            .unwrap_or(0);
        let source_modified = self
            .locations
            .iter()
            .map(|location| location.source_modified)
            .max()
            .unwrap_or(0);
        let workspaces: BTreeSet<_> = self
            .locations
            .iter()
            .filter_map(|location| location.workspace)
            .collect();
        let cwd: BTreeSet<_> = match rule.action.cwd {
            Cwd::None => BTreeSet::new(),
            Cwd::Workspace => sample
                .iter()
                .filter_map(|location| location.workspace)
                .map(|id| index.path(id))
                .collect(),
        };
        let mut evidence = json!({
            "matched_paths": self.locations.len(),
            "project_count": workspaces.len(),
            "newest_observed_file_modified": utc(newest),
            "age_days": age_days(newest, reference),
            "minimum_allocated": rule.min_bytes,
            "minimum_allocated_h": human(rule.min_bytes),
        });
        if rule.id == "rust-target" {
            evidence["source_last_modified"] = json!(utc(source_modified));
            evidence["source_age_days"] = json!(age_days(source_modified, reference));
            evidence["artifacts_last_written"] = json!(utc(newest));
            evidence["artifacts_age_days"] = json!(age_days(newest, reference));
        }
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
            "action": {
                "id": rule.action.id,
                "command": rule.action.command,
                "cwd": cwd,
                "note": rule.action.note,
            },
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
        location
    }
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
                    Reverse(location.stat.reclaimable),
                    Reverse(location.stat.allocated),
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
    rule: &Rule,
    source_times: &mut BTreeMap<NodeId, i64>,
) -> Location {
    let workspace = stat
        .parent
        .zip(rule.workspace.as_deref())
        .map(|(parent, marker)| project_root(index, parent, marker));
    let source_modified = if rule.id == "rust-target" {
        workspace.map_or(0, |workspace| {
            *source_times
                .entry(workspace)
                .or_insert_with(|| rust_source_modified(index, workspace))
        })
    } else {
        0
    };
    Location {
        stat,
        workspace,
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

fn rust_source_modified(index: &dyn Index, workspace: NodeId) -> i64 {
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
            && !["target", ".git", "node_modules", ".venv"]
                .iter()
                .any(|skip| name.eq_ignore_ascii_case(skip))
        {
            pending.push(index.children(id).iter());
        } else if stat.kind == Kind::File
            && (crate::query::extension(name).eq_ignore_ascii_case("rs")
                || name.eq_ignore_ascii_case("Cargo.toml"))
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

//! 무엇을 SSD에 두고 무엇을 다른 디스크로 옮길지: 관측 근거와 실행 가능한 작업 단위. (W2)

mod cleanup;
mod host;
mod methods;
mod observe;
mod partition;
mod targets;

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{json, Value};

use crate::drives::Drive;
use crate::index::{flags, Index, Kind, NodeId, Stat};
use crate::insights::{self, Policy, Rule, RECENT_SOURCE_DAYS};
use crate::query::presentation::{age_days, human, utc};
use crate::query::{children_stats, extension, is_within};
use host::normal_path;
use methods::Method;
use partition::Allocation;
use targets::{candidates, Destination};

pub use host::{Host, InstalledApp};
pub use targets::{drive_json, target_identity};

pub struct Options<'a> {
    pub scope: NodeId,
    pub min_size: u64,
    pub target: Option<&'a str>,
    pub exclude: &'a [String],
    pub previous: Option<&'a dyn Index>,
    pub host: &'a Host,
}

pub struct Report {
    pub work: Vec<Value>,
    pub kept: Vec<Value>,
    pub observations: Vec<Value>,
    pub candidates: Vec<Value>,
    pub total_frees: u64,
    pub summary: Value,
    pub churn: Option<Value>,
}

pub fn source_matches(index: &dyn Index, drives: &[Drive]) -> bool {
    let meta = index.meta();
    target_is_source(index, drives, &meta.volume)
}

pub(crate) fn target_is_source(index: &dyn Index, drives: &[Drive], letter: &str) -> bool {
    drives.iter().any(|drive| {
        drive.letter.eq_ignore_ascii_case(letter)
            && targets::same_guid(&drive.volume_guid, &index.meta().volume_guid)
    })
}

struct Context<'a> {
    index: &'a dyn Index,
    options: Options<'a>,
    reference: i64,
    installed: BTreeMap<NodeId, Vec<&'a InstalledApp>>,
    known_folders: HashMap<NodeId, &'a str>,
    system_roots: Vec<NodeId>,
    protected_roots: Vec<(NodeId, &'static str)>,
    program_folders: Vec<NodeId>,
    users: Option<NodeId>,
    targets: Vec<&'a Drive>,
    methods: &'static BTreeMap<String, Method>,
    profiles: insights::Profiles,
}

pub fn plan(index: &dyn Index, drives: &[Drive], options: Options<'_>) -> Result<Report, String> {
    let volume = &index.meta().volume;
    if targets::excluded(volume, options.exclude) {
        return Err("The requested source volume is excluded.".to_owned());
    }
    if !source_matches(index, drives) {
        return Err("The source snapshot does not match the mounted volume GUID.".to_owned());
    }
    if let Some(target) = options.target {
        if targets::excluded(target, options.exclude) || target_is_source(index, drives, target) {
            return Err(
                "The requested target must differ from the source and cannot be excluded."
                    .to_owned(),
            );
        }
    }
    let eligible = candidates(
        drives,
        volume,
        &index.meta().volume_guid,
        options.exclude,
        options.target,
    );
    let target_candidates: Vec<Value> = eligible.iter().filter(|drive| {
        options.target.is_none_or(|target| target.eq_ignore_ascii_case(&drive.letter))
            && (options.target.is_some() || drive.free >= options.min_size)
    }).map(|drive| {
        let mut value = drive_json(drive);
            value["reason"] = json!(if drive.system {
                "Explicitly requested system volume with observed free space."
            } else if drive.detachable {
            "Separate non-system volume with observed free space. It is available only while connected."
        } else {
            "Separate non-system volume with observed free space."
        });
        let acl_warning = targets::acl_warning(drive);
        value["blocked_reason"] = json!(targets::health_problem(drive).or(acl_warning.as_deref()));
        if let Some(warning) = acl_warning {
            value["warning"] = json!(warning);
        }
        value["suitability"] = json!(targets::suitability(drive));
        value
    }).collect();
    let root = index.root();
    let protected_roots: Vec<_> = children_stats(index, root)
        .filter_map(|stat| protected_kind(index.name(stat.id), stat).map(|kind| (stat.id, kind)))
        .collect();
    let is_system = drives
        .iter()
        .any(|drive| drive.letter.eq_ignore_ascii_case(volume) && drive.system)
        || std::env::var("SystemDrive").is_ok_and(|system| system.eq_ignore_ascii_case(volume));
    let roots = |names: &[&str]| {
        names
            .iter()
            .filter_map(|name| index.child(root, name))
            .filter(|_| is_system)
            .collect()
    };
    let context = Context {
        reference: index.meta().finished_at,
        index,
        installed: observe::installed(index, options.host),
        known_folders: options
            .host
            .known_folders
            .iter()
            .filter_map(|(name, path)| index.resolve(path).map(|id| (id, name.as_str())))
            .collect(),
        system_roots: roots(&["Windows"]),
        protected_roots,
        program_folders: roots(&["Program Files", "Program Files (x86)", "ProgramData"]),
        users: index.child(root, "Users"),
        targets: eligible,
        methods: methods::load()?,
        profiles: insights::Profiles::detect(index),
        options,
    };
    let groups = cleanup::groups(
        index,
        context.options.scope,
        context.options.min_size,
        context.reference,
        &context.protected_roots,
    )?;
    let group_roots: Vec<_> = groups.iter().map(cleanup::Group::roots).collect();
    let extracted: HashSet<_> = group_roots.iter().flatten().copied().collect();
    let residual = context.work(&extracted)?;
    let residual_roots: Vec<_> = residual.iter().map(|(stat, _)| stat.id).collect();
    let (measured, exclusions) =
        partition::measure(index, context.options.scope, &group_roots, &residual_roots);
    let (cleanup_totals, residual_totals) = measured.split_at(groups.len());
    let mut work: Vec<_> = groups
        .iter()
        .zip(cleanup_totals)
        .map(|(group, &sum)| group.row(index, sum, context.reference))
        .collect();
    let cleanup_by_root: HashMap<_, _> = group_roots
        .iter()
        .zip(&work)
        .flat_map(|(roots, item)| {
            roots.iter().map(move |root| {
                (
                    *root,
                    json!({
                        "id": item["id"], "allocated": item["subject"]["allocated"],
                        "allocated_h": item["subject"]["allocated_h"],
                    }),
                )
            })
        })
        .collect();
    for item in &mut work {
        context.cargo_target_alternative(item);
    }
    let mut kept = Vec::new();
    let mut grouped_media: Option<(Stat, NodeId, Recommendation, &str)> = None;
    for (((stat, profile), &total), excludes) in
        residual.into_iter().zip(residual_totals).zip(exclusions)
    {
        if total.allocated == 0 {
            continue;
        }
        if stat.kind == Kind::Dir {
            let threshold = grouped_media
                .as_ref()
                .map_or(context.options.min_size, |(file, ..)| {
                    file.allocated.saturating_add(1)
                });
            if total.allocated >= threshold {
                if let Some(file) = observe::largest_grouped_media(
                    index,
                    stat.id,
                    &excludes,
                    threshold,
                    context.reference,
                )? {
                    grouped_media = Some((file, stat.id, profile.recommendation, profile.reason));
                }
            }
        }
        if profile.recommendation == Recommendation::Keep {
            let path = index.path(stat.id);
            let mut kept_item = json!({
                "id": identifier(&path, "keep_on_ssd", ""), "path": path,
                "allocated": total.allocated, "allocated_h": human(total.allocated),
                "kind": profile.kind, "reason": profile.reason,
                "profile": profile.shape(), "evidence": profile.evidence,
            });
            if !excludes.is_empty() {
                let mut seen = HashSet::new();
                kept_item["excludes"] = json!(excludes
                    .iter()
                    .filter_map(|id| cleanup_by_root.get(id))
                    .filter(|item| seen.insert(item["id"].as_str()))
                    .collect::<Vec<_>>());
            }
            kept.push(kept_item);
        } else {
            work.push(context.work_item(stat, total, &excludes, profile));
        }
    }
    work.sort_unstable_by(|a, b| {
        work_priority(a).cmp(&work_priority(b)).then(
            a["subject"]["path"]
                .as_str()
                .cmp(&b["subject"]["path"].as_str()),
        )
    });
    kept.sort_unstable_by(|a, b| {
        b["allocated"]
            .as_u64()
            .cmp(&a["allocated"].as_u64())
            .then(a["path"].as_str().cmp(&b["path"].as_str()))
    });
    let total_frees = work
        .iter()
        .map(|item| number(item, "frees_on_source"))
        .sum();
    let observations = observe::list(
        index,
        context.options.scope,
        context.options.min_size,
        context.reference,
        &context.installed,
    );
    let source_free = drives
        .iter()
        .find(|drive| drive.letter.eq_ignore_ascii_case(volume))
        .map(|drive| drive.free)
        .unwrap_or(index.meta().volume_free);
    let mut summary = summary(
        &work,
        &kept,
        &observations,
        &target_candidates,
        source_free,
        total_frees,
        index.stat(context.options.scope).allocated,
    );
    if let Some((file, folder, recommendation, why)) = grouped_media {
        summary["highlights"]["largest_grouped_media"] = json!({
            "path": index.path(file.id), "allocated": file.allocated, "allocated_h": human(file.allocated),
            "grouped_under": index.path(folder),
            "group_recommendation": recommendation.name(),
            "reason": "Placement covers this file in the parent folder's recommendation.",
            "group_reason": why,
        });
    }
    let churn = context.previous().map(|previous| json!({
        "previous_snapshot_id": previous.meta().snapshot_id, "previous_observed_at": utc(previous.meta().finished_at),
        "observed_at": utc(context.reference),
    }));
    Ok(Report {
        work,
        kept,
        observations,
        candidates: target_candidates,
        total_frees,
        summary,
        churn,
    })
}

fn protected_kind(name: &str, stat: Stat) -> Option<&'static str> {
    let name = name.to_ascii_lowercase();
    if [
        "$mft",
        "$mftmirr",
        "$logfile",
        "$volume",
        "$attrdef",
        "$bitmap",
        "$boot",
        "$badclus",
        "$secure",
        "$upcase",
        "$extend",
        "$quota",
        "$objid",
        "$reparse",
        "system volume information",
    ]
    .contains(&name.as_str())
        || (name.starts_with('$') && stat.flags & flags::SYSTEM != 0 && !name.eq("$recycle.bin"))
    {
        Some("filesystem")
    } else if [
        "$winreagent",
        "recovery",
        "boot",
        "efi",
        "bootmgr",
        "bootmgr.efi",
        "bootnxt",
        "bootsect.bak",
        "boot.ini",
        "ntldr",
        "ntdetect.com",
        "hiberfil.sys",
        "pagefile.sys",
        "swapfile.sys",
    ]
    .contains(&name.as_str())
    {
        Some("system")
    } else {
        None
    }
}

fn number(value: &Value, field: &str) -> u64 {
    value[field].as_u64().unwrap_or(0)
}

pub(crate) fn is_cleanup(item: &Value) -> bool {
    matches!(
        item["recommendation"].as_str(),
        Some("cleanup_safe" | "cleanup_after_review")
    )
}

fn work_priority(item: &Value) -> (u8, Reverse<u64>, Reverse<u64>) {
    let frees = number(item, "frees_on_source");
    let allocated = number(&item["subject"], "allocated");
    match item["recommendation"].as_str() {
        Some("cleanup_safe" | "cleanup_after_review") => {
            let bucket = match item["activity"].as_str() {
                Some("idle") => 0,
                Some("active") => 2,
                _ => 1,
            };
            (bucket, Reverse(frees), Reverse(allocated))
        }
        Some("move" | "archive_copy") => (3, Reverse(frees), Reverse(allocated)),
        _ => (4, Reverse(frees), Reverse(allocated)),
    }
}

fn summary(
    work: &[Value],
    kept: &[Value],
    observations: &[Value],
    candidates: &[Value],
    free: u64,
    total_frees: u64,
    scope_allocated: u64,
) -> Value {
    let mut by_recommendation = BTreeMap::<&str, (usize, u64, u64)>::new();
    let mut by_cleanup_category = BTreeMap::<&str, u64>::new();
    let mut mixed_target_reclaimable = 0;
    for item in work {
        let (count, allocated, frees) = by_recommendation
            .entry(item["recommendation"].as_str().unwrap())
            .or_default();
        *count += 1;
        *allocated += number(&item["subject"], "allocated");
        *frees += number(item, "frees_on_source");
        if is_cleanup(item) {
            let category = item["evidence"]["category"].as_str().unwrap_or("unknown");
            let bytes = number(item, "frees_on_source");
            if item["method"]["id"] == "review_generated_subfolders" {
                mixed_target_reclaimable += bytes;
            } else {
                *by_cleanup_category.entry(category).or_default() += bytes;
            }
        }
    }
    let kept_allocated = kept.iter().map(|item| number(item, "allocated")).sum();
    by_recommendation.insert("keep_on_ssd", (kept.len(), kept_allocated, 0));
    let planned: u64 = by_recommendation
        .values()
        .map(|(_, allocated, _)| *allocated)
        .sum();
    let cleanup = |item: &&Value| is_cleanup(item);
    let cleanup_review: u64 = work
        .iter()
        .filter(|item| item["recommendation"] == "cleanup_after_review")
        .map(|item| number(item, "frees_on_source"))
        .sum();
    let largest_cleanup = work.iter().filter(cleanup).max_by_key(|item| number(item, "frees_on_source")).map(|item| json!({
        "id": item["id"], "path": item["subject"]["path"], "title": item["title"], "frees_on_source_h": item["frees_on_source_h"],
        "recommendation": item["recommendation"], "activity": item["activity"],
        "requires_review": item["requires_review"] == true, "source_age_days": item["evidence"]["source_age_days"],
        "coverage_note": item["coverage_note"],
    }));
    let largest_review = work.iter().filter(|item| item["recommendation"] == "review")
        .max_by_key(|item| number(item, "potential_move_reclaimable"))
        .filter(|item| number(item, "potential_move_reclaimable") != 0)
        .map(|item| json!({"id": item["id"], "path": item["subject"]["path"], "question": item["question"], "potential_move_h": item["potential_move_reclaimable_h"],
            "method": item["if_yes"]["method"]["id"], "target": item["if_yes"]["target"]["letter"]}));
    let by_recommendation: BTreeMap<_, _> = by_recommendation
        .into_iter()
        .map(|(name, (count, allocated, frees))| {
            (
                name,
                json!({"count": count, "allocated": allocated, "allocated_h": human(allocated),
                     "frees_on_source": frees, "frees_on_source_h": human(frees)}),
            )
        })
        .collect();
    let target_capacity = candidates
        .iter()
        .filter(|target| !target["blocked_reason"].is_string())
        .map(|target| number(target, "free"))
        .sum();
    let review_max = work
        .iter()
        .map(|item| number(item, "potential_move_reclaimable"))
        .sum::<u64>()
        .min(target_capacity);
    let cleanup_frees: u64 = work
        .iter()
        .filter(cleanup)
        .map(|item| number(item, "frees_on_source"))
        .sum();
    let category_breakdown: Vec<_> = by_cleanup_category.into_iter()
        .map(|(category, bytes)| json!({"category": category, "frees_on_source": bytes, "frees_on_source_h": human(bytes)})).collect();
    let safe_cleanup = cleanup_frees.saturating_sub(cleanup_review);
    let free_after_safe = free.saturating_add(safe_cleanup);
    let project_groups: Vec<_> = observations.iter().filter(|row| row["kind"] == "project_group").take(3).map(|row| json!({
        "path": row["path"], "projects": row["detail"]["projects"], "allocated_h": row["allocated_h"],
    })).collect();
    let other_projects = observations
        .iter()
        .filter(|row| row["kind"] == "project_group")
        .skip(3)
        .map(|row| number(&row["detail"], "projects"))
        .sum::<u64>();
    let other_groups = observations
        .iter()
        .filter(|row| row["kind"] == "project_group")
        .count()
        .saturating_sub(project_groups.len());
    let unassigned = scope_allocated.saturating_sub(planned);
    json!({
        "headline": {
            "cleanup_safe": safe_cleanup, "cleanup_needing_review": cleanup_review,
            "review_max_possible_move": review_max,
            "source_free": {"before": free, "after_safe_cleanup": free_after_safe},
            "text": format!("Safe cleanup could free {}. Cleanup needing review could free {}. Up to {} could move after the questions are answered. Free space after safe cleanup would go from {} to {}.",
                human(safe_cleanup), human(cleanup_review), human(review_max), human(free), human(free_after_safe)),
        },
        "highlights": {"largest_cleanup": largest_cleanup, "largest_review": largest_review},
        "breakdown": {
            "recommendations": by_recommendation,
            "cleanup": {"frees_on_source_including_review": cleanup_frees, "frees_on_source_including_review_h": human(cleanup_frees),
                "eligible_insights_categories": category_breakdown,
                "verified_parts_of_mixed_targets": mixed_target_reclaimable,
                "basis": "Eligible insights rules at the placement group threshold plus verified subfolders of mixed targets. Placement partitions shared files across work."},
            "source_free_after_cleanup_including_review": free.saturating_add(cleanup_frees),
            "total_frees_including_review": total_frees,
            "planned_allocated": planned, "planned_allocated_h": human(planned),
            "scope_allocated": scope_allocated, "scope_allocated_h": human(scope_allocated),
            "outside_work_allocated": unassigned,
            "project_groups": project_groups, "other_project_locations": other_groups, "other_projects": other_projects,
        },
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Recommendation {
    Keep,
    Move,
    Archive,
    Review,
}

impl Recommendation {
    fn name(self) -> &'static str {
        match self {
            Self::Keep => "keep_on_ssd",
            Self::Move => "move",
            Self::Archive => "archive_copy",
            Self::Review => "review",
        }
    }
}

struct Profile {
    kind: &'static str,
    io: &'static str,
    always: bool,
    reason: &'static str,
    recommendation: Recommendation,
    question: Option<&'static str>,
    method: Option<&'static str>,
    evidence: Value,
}

impl Profile {
    fn review(kind: &'static str, question: &'static str) -> Self {
        Self {
            kind,
            io: "unknown",
            always: false,
            reason: "Continuous availability requirements are unknown.",
            recommendation: Recommendation::Review,
            question: Some(question),
            method: None,
            evidence: json!({}),
        }
    }

    fn keep(kind: &'static str, io: &'static str, reason: &'static str) -> Self {
        Self {
            kind,
            io,
            always: true,
            reason,
            recommendation: Recommendation::Keep,
            question: None,
            method: None,
            evidence: json!({}),
        }
    }

    fn copy_after_review(mut self, kind: Kind) -> Self {
        self.method = Some(if kind == Kind::Dir {
            "verified-robocopy"
        } else {
            "verified-file-copy"
        });
        self
    }

    fn shape(&self) -> Value {
        json!({
            "kind": self.kind, "io": self.io,
            "io_reason": match self.io {
                "random" => "Observed system, build or application data can involve small random reads or writes.",
                "sequential" => "The observed media or backup layout supports sequential reading.",
                _ => "File metadata does not reveal how the contents are accessed.",
            },
            "regenerable": self.evidence.get("regenerable").cloned().unwrap_or_else(|| json!("unknown")),
            "needs_always_available": self.always,
            "availability_reason": self.reason,
        })
    }
}

impl Context<'_> {
    fn work(&self, extracted: &HashSet<NodeId>) -> Result<Vec<(Stat, Profile)>, String> {
        struct Visit {
            child: usize,
            first_row: usize,
        }
        let mut rows = Vec::new();
        let mut pending = vec![(self.index.stat(self.options.scope), None::<Visit>)];
        while let Some((stat, revisit)) = pending.pop() {
            if stat.allocated < self.options.min_size
                || stat.kind == Kind::Link
                || extracted.contains(&stat.id)
            {
                continue;
            }
            if let Some(mut visit) = revisit {
                if let Some(&child) = self.index.children(stat.id).get(visit.child) {
                    visit.child += 1;
                    pending.push((stat, Some(visit)));
                    pending.push((self.index.stat(child), None));
                    continue;
                }
                let container = stat.id == self.index.root()
                    || Some(stat.id) == self.users
                    || (self.users.is_some() && stat.parent == self.users)
                    || self.program_folders.contains(&stat.id);
                if !container
                    && !rows[visit.first_row..]
                        .iter()
                        .any(|(_, _, recognized)| *recognized)
                {
                    rows.truncate(visit.first_row);
                    let profile = self.project_profile(stat).unwrap_or_else(|| Profile::review(
                        "unclassified",
                        "Can this folder be stored offline without interrupting any current workflow?",
                    )).copy_after_review(stat.kind);
                    rows.push((stat, profile, false));
                }
                continue;
            }
            if let Some(profile) = self.classify(stat)? {
                rows.push((stat, profile, true));
            } else if stat.kind == Kind::Dir {
                let first_row = rows.len();
                pending.push((
                    stat,
                    Some(Visit {
                        child: 0,
                        first_row,
                    }),
                ));
            } else {
                let profile = Profile::review(
                    "unclassified",
                    "Can this file be stored offline without interrupting current work?",
                )
                .copy_after_review(stat.kind);
                rows.push((stat, profile, false));
            }
        }
        Ok(rows
            .into_iter()
            .map(|(stat, profile, _)| (stat, profile))
            .collect())
    }

    fn classify(&self, stat: Stat) -> Result<Option<Profile>, String> {
        let index = self.index;
        let name = index.name(stat.id);
        let ext = extension(name).to_ascii_lowercase();
        if let Some(&(_, kind)) = self
            .protected_roots
            .iter()
            .find(|(root, _)| is_within(index, stat.id, *root))
        {
            return Ok(Some(Profile::keep(
                kind,
                "random",
                "The filesystem, recovery environment or boot process manages this path.",
            )));
        }
        if self
            .system_roots
            .iter()
            .any(|&root| is_within(index, stat.id, root))
        {
            return Ok(Some(Profile::keep(
                "operating_system",
                "random",
                "Windows or boot depends on this path.",
            )));
        }
        if self.profile_tool_state(stat) {
            return Ok(Some(Profile::keep(
                "tool_state",
                "random",
                "Developer tool state and configuration must remain available in the owning profile. Only separately recognized caches are considered for cleanup.",
            )));
        }
        if let Some(rule) = insights::storage_rule(index, stat, self.reference)? {
            let profile = self.from_rule(stat, rule);
            return Ok(Some(profile));
        }
        if stat.kind == Kind::Dir {
            if let Some(profile) = self.backup_or_library(stat) {
                return Ok(Some(profile));
            }
            if let Some((root, apps)) = observe::owner(index, &self.installed, stat) {
                let mut profile = Profile::keep(
                    "installed_application",
                    "unknown",
                    "The Uninstall registry identifies this application's install path.",
                );
                profile.evidence["install_location"] = json!(index.path(root));
                profile.evidence["installed_products"] = json!(apps
                    .iter()
                    .map(|app| json!({"name": app.name, "version": app.version}))
                    .collect::<Vec<_>>());
                return Ok(Some(profile));
            }
            if let Some(folder) = self.known_folders.get(&stat.id) {
                let mut profile = Profile::review("known_folder", "Can this Windows folder be unavailable while the external drive is disconnected?");
                profile.method = Some("windows-known-folder");
                profile.reason = "Windows has registered this folder. Verify whether its consumers can tolerate an unavailable destination.";
                profile.evidence["registered_known_folder"] = json!(folder);
                return Ok(Some(profile));
            }
            if let Some(profile) = self
                .project_profile(stat)
                .filter(|profile| profile.recommendation == Recommendation::Keep)
            {
                return Ok(Some(profile));
            }
        }
        if stat.kind == Kind::File {
            if [
                "db", "sqlite", "sqlite3", "mdb", "accdb", "vhd", "vhdx", "vmdk", "vdi", "qcow2",
            ]
            .contains(&ext.as_str())
            {
                let mut profile = Profile::keep("database_or_vm", "random", "This file format commonly supports random-access workloads and may be referenced by an application.");
                profile.evidence["filename_extension"] = json!(ext);
                return Ok(Some(profile));
            }
            if ["mp4", "mkv", "mov", "avi", "webm", "wav", "flac"].contains(&ext.as_str()) {
                let mut profile = Profile::review(
                    "media",
                    "Is this completed media that can be stored offline?",
                );
                profile = profile.copy_after_review(stat.kind);
                profile.evidence["filename_extension"] = json!(ext);
                return Ok(Some(profile));
            }
        }
        if self
            .program_folders
            .iter()
            .any(|&folder| folder != stat.id && is_within(index, stat.id, folder))
        {
            return Ok(Some(Profile::keep(
                "program_data",
                "unknown",
                "This path is under a Windows-managed program or service directory.",
            )));
        }
        Ok(None)
    }

    fn profile_tool_state(&self, mut stat: Stat) -> bool {
        let Some(users) = self.users else {
            return false;
        };
        while let Some(parent) = stat.parent {
            if self.index.stat(parent).parent == Some(users) {
                return stat.kind == Kind::Dir
                    && [
                        ".claude",
                        ".codex",
                        ".vscode",
                        ".vscode-insiders",
                        ".cargo",
                        ".rustup",
                        ".nuget",
                        ".gradle",
                        ".docker",
                        ".ssh",
                        ".gnupg",
                        ".npm",
                        ".m2",
                    ]
                    .iter()
                    .any(|name| self.index.name(stat.id).eq_ignore_ascii_case(name));
            }
            stat = self.index.stat(parent);
        }
        false
    }

    fn project_profile(&self, stat: Stat) -> Option<Profile> {
        let markers = observe::project_markers(self.index, stat.id);
        if markers.is_empty() {
            return None;
        }
        let last_source = markers
            .iter()
            .map(|marker| insights::source_modified(self.index, stat.id, marker))
            .max()
            .unwrap_or(0);
        let age = age_days(last_source, self.reference);
        let mut profile = if age.is_some_and(|days| days <= RECENT_SOURCE_DAYS) {
            Profile::keep("active_project", "random", "Project sources have recent observed modifications and may be needed for ongoing work.")
        } else {
            Profile::review(
                "project",
                "Can this project be stored offline without interrupting builds or edits?",
            )
        };
        profile.evidence["project_markers"] = json!(markers);
        profile.evidence["source_last_modified"] = json!(utc(last_source));
        profile.evidence["source_age_days"] = json!(age);
        profile.evidence["recent_threshold_days"] = json!(RECENT_SOURCE_DAYS);
        Some(profile)
    }

    fn from_rule(&self, stat: Stat, rule: &'static Rule) -> Profile {
        let (policy, owner, content) =
            insights::location_policy(self.index, stat, rule, &self.profiles);
        let source_modified = stat
            .parent
            .zip(rule.workspace.as_deref())
            .map(|(parent, marker)| insights::source_modified(self.index, parent, marker));
        let source_age = source_modified.and_then(|time| age_days(time, self.reference));
        let mut profile = match rule.id.as_str() {
            "wsl-disk" | "docker-desktop-disk" => Profile::keep(
                "virtual_disk",
                "random",
                "A locally registered runtime can depend on random access to this disk image.",
            ),
            _ if rule.retain => Profile::keep(
                "managed_storage",
                "unknown",
                "The operating system or tool manages this storage through its own settings and retention.",
            ),
            "large-media" => Profile::review(
                "media",
                "Is this completed media that can be stored offline?",
            ),
            "old-installers" | "old-archives" => Profile::review(
                "download",
                "Can these downloads be stored offline until needed again?",
            ),
            "rust-target" if source_age.is_some_and(|days| days <= RECENT_SOURCE_DAYS) => {
                Profile::keep(
                    "active_build_tree",
                    "random",
                    "The source next to this build directory has recent observed changes.",
                )
            }
            "rust-target" if source_age.is_none() => Profile::review(
                "build_tree",
                "Can this build tree be taken offline while its contents and build dependencies are verified?",
            ),
            _ => Profile::review(
                "classified_storage",
                "Can this data be stored offline without affecting work, installation or recovery?",
            ),
        };
        profile.evidence["regenerable"] = insights::regenerable(rule, policy);
        profile.evidence["matched_rule"] = json!(rule.id);
        profile.evidence["risk"] = if policy == Policy::Eligible {
            json!(rule.risk)
        } else {
            json!("review")
        };
        if let Some(owner) = owner {
            profile.evidence["owner_profile"] = json!(owner);
        }
        if let Some(content) = content {
            profile.evidence["content_evidence"] = json!(content);
        }
        if let Some(time) = source_modified {
            profile.evidence["source_last_modified"] = json!(utc(time));
            profile.evidence["source_age_days"] = json!(source_age);
            profile.evidence["recent_threshold_days"] = json!(RECENT_SOURCE_DAYS);
        }
        if rule.workspace.is_some()
            || [
                "cargo-registry",
                "cargo-git",
                "npm-cache",
                "pip-cache",
                "uv-cache",
                "gradle-caches",
                "maven-repository",
                "nuget-packages",
                "go-mod-cache",
            ]
            .contains(&rule.id.as_str())
        {
            profile.always = true;
            profile.reason =
                "The local build or package tool can expect this cache path to be available.";
        }
        profile.method = match rule.id.as_str() {
            "npm-cache" => Some("npm-cache"),
            "pip-cache" => Some("pip-cache"),
            "nuget-packages" => Some("nuget-cache"),
            "cargo-registry" | "cargo-git" => Some("cargo-home"),
            "gradle-caches" => Some("gradle-home"),
            "wsl-disk"
                if stat.parent.is_some_and(|id| {
                    self.options
                        .host
                        .wsl2_distributions
                        .contains_key(&normal_path(&self.index.path(id)))
                }) =>
            {
                Some("wsl-export-import")
            }
            "docker-desktop-disk"
                if self.options.host.installed.iter().any(|app| {
                    app.name.eq_ignore_ascii_case("Docker Desktop") && app.version.is_some()
                }) =>
            {
                Some("docker-desktop-disk")
            }
            "large-media" | "old-installers" | "old-archives" => Some(if stat.kind == Kind::Dir {
                "verified-robocopy"
            } else {
                "verified-file-copy"
            }),
            _ => None,
        };
        if policy != Policy::Eligible && !rule.retain {
            profile.recommendation = Recommendation::Review;
            if profile.kind == "active_build_tree" {
                profile.kind = "build_tree";
            }
            let (question, reason) = match policy {
                Policy::OtherProfile => (
                    "Has the owning profile approved storing these contents offline after verifying a copy?",
                    "other_profile",
                ),
                Policy::MixedContents => (
                    "Can you confirm which files in this target are original data and approve preserving them in a verified copy?",
                    "mixed_target_contents",
                ),
                _ => (
                    "Does this directory contain generated artifacts exclusively?",
                    "missing_content_evidence",
                ),
            };
            profile.question = Some(question);
            profile.evidence["policy"] = json!(reason);
            profile.method = None;
        }
        profile
    }

    fn backup_or_library(&self, stat: Stat) -> Option<Profile> {
        let index = self.index;
        let name = index.name(stat.id);
        let parent = stat.parent?;
        if name.eq_ignore_ascii_case("WindowsImageBackup")
            && index.children(stat.id).iter().any(|&machine| {
                index.stat(machine).kind == Kind::Dir
                    && index.children(machine).iter().any(|&image| {
                        index.name(image).starts_with("Backup ")
                            && index.stat(image).kind == Kind::Dir
                            && index.children(image).iter().any(|&file| {
                                let ext = extension(index.name(file));
                                index.stat(file).kind == Kind::File
                                    && (ext.eq_ignore_ascii_case("vhd")
                                        || ext.eq_ignore_ascii_case("vhdx"))
                            })
                    })
            })
        {
            let mut profile = Profile {
                recommendation: Recommendation::Archive,
                io: "sequential",
                reason: "This directory has the Windows system image backup layout.",
                question: None,
                method: Some("windows-image-backup"),
                ..Profile::review("system_image_backup", "")
            };
            profile.evidence["layout"] = json!("WindowsImageBackup/<computer>/Backup */*.vhd(x)");
            return Some(profile);
        }
        if name.eq_ignore_ascii_case("common")
            && index.name(parent).eq_ignore_ascii_case("steamapps")
            && index.children(parent).iter().any(|&id| {
                let name = index.name(id);
                index.stat(id).kind == Kind::File
                    && name.starts_with("appmanifest_")
                    && name.ends_with(".acf")
            })
        {
            let mut profile = Profile::keep(
                "steam_library",
                "unknown",
                "Installed games require their registered library to be reachable.",
            );
            profile.method = Some("steam-library");
            profile.evidence["library_marker"] = json!("steamapps/appmanifest_*.acf");
            return Some(profile);
        }
        None
    }

    fn work_item(
        &self,
        original: Stat,
        total: Allocation,
        excludes: &[NodeId],
        mut profile: Profile,
    ) -> Value {
        let index = self.index;
        let stat = Stat {
            allocated: total.allocated,
            reclaimable: total.reclaimable,
            files: total.files,
            newest: total.newest,
            ..original
        };
        let path = index.path(stat.id);
        let mode = profile.recommendation;
        let question = if mode == Recommendation::Review {
            observe::review_context(
                index,
                original,
                excludes,
                &self.installed,
                self.reference,
                &mut profile.evidence,
            )
            .or_else(|| {
                if profile.kind == "unclassified" {
                    let extensions = observe::extension_labels(profile.evidence["top_extensions"].as_array()
                        .into_iter().flatten().filter_map(|row| row["extension"].as_str()));
                    if !extensions.is_empty() {
                        return Some(format!("Can this data be stored offline without disrupting its consumers? Largest extensions by allocation are {extensions}."));
                    }
                }
                profile.question.map(str::to_owned)
            })
        } else {
            profile.question.map(str::to_owned)
        };
        let method = profile.method.and_then(|id| self.methods.get(id));
        let needs = if method.is_some_and(|method| method.id == "wsl-export-import") {
            total.copy_bytes.saturating_mul(2)
        } else {
            total.copy_bytes
        };
        let destination = targets::for_work(
            &self.targets,
            self.options.target,
            needs,
            profile.always,
            true,
        );
        let source_gap = stat.flags & flags::INCOMPLETE != 0;
        let transfer = matches!(mode, Recommendation::Move | Recommendation::Archive);
        let blocked_reason = if source_gap && transfer {
            Some("Incomplete source observations need verification before changing this path.")
        } else if transfer {
            destination.map_or(Some("There is no eligible destination."), |destination| {
                destination.blocked_reason
            })
        } else {
            None
        };
        let mut frees = 0;
        if blocked_reason.is_none() && mode == Recommendation::Move {
            frees = stat.reclaimable;
        }
        let mut alternatives = Vec::new();
        let transfer_method = method.map(|method| {
            let method_destination = destination.unwrap_or(Destination {
                letter: "", drive: None, blocked_reason: Some("There is no eligible destination."),
            });
            let mut bindings =
                json!({"source": path, "sourceName": index.name(stat.id), "destination": null});
            bindings["targetVolume"] = json!(destination.map(|target| target.letter));
            if method.id == "windows-image-backup" && destination.is_some() {
                bindings["destination"] =
                    json!(format!("{}\\WindowsImageBackup", method_destination.letter));
            }
            if let Some(parent) = stat.parent {
                bindings["sourceParent"] = json!(index.path(parent));
                if let Some(distribution) = self
                    .options
                    .host
                    .wsl2_distributions
                    .get(&normal_path(&index.path(parent)))
                {
                    bindings["distribution"] = json!(distribution);
                }
            }
            let mut output = method.json(method_destination, needs, &bindings);
            if !excludes.is_empty() {
                output["preconditions"].as_array_mut().expect("method preconditions").push(json!(
                    "Complete the separate cleanup work before transferring this path, then verify its remaining size."
                ));
            }
            output
        });
        let mut potential_move = 0;
        let mut review_blocked_reason = None;
        let if_yes = if mode == Recommendation::Review {
            let blocked = if source_gap {
                Some("Source scope is incomplete.")
            } else if transfer_method.is_none() {
                Some("A supported plan needs to be verified first.")
            } else {
                destination.map_or(Some("There is no eligible destination."), |target| {
                    target.blocked_reason
                })
            };
            if let Some(reason) = blocked {
                review_blocked_reason = Some(reason);
                None
            } else {
                potential_move = total.reclaimable;
                Some(json!({
                    "recommendation": "move", "target": destination.map(Destination::json),
                    "method": transfer_method,
                    "frees_on_source": potential_move, "frees_on_source_h": human(potential_move),
                    "needs_on_target": needs, "needs_on_target_h": human(needs),
                }))
            }
        } else {
            None
        };
        if !transfer && mode != Recommendation::Review {
            if let Some((destination, method)) =
                destination
                    .zip(transfer_method.as_ref())
                    .filter(|(destination, _)| {
                        !profile.always || !destination.drive.is_some_and(|drive| drive.detachable)
                    })
            {
                let mut alternative = json!({
                    "recommendation": "move",
                    "conditional": true, "blocked": destination.blocked_reason.is_some() || source_gap,
                    "blocked_reason": destination.blocked_reason.or(source_gap.then_some("Source scope is incomplete.")),
                    "requires_answer": profile.question.is_some(),
                    "target": destination.json(), "method": method,
                    "frees_on_source": potential_move,
                    "frees_on_source_h": human(potential_move),
                    "needs_on_target": needs, "needs_on_target_h": human(needs),
                });
                omit_unset_block(&mut alternative);
                alternatives.push(alternative);
            }
        } else if mode == Recommendation::Archive {
            if let Some((destination, method)) = destination.zip(transfer_method.as_ref()) {
                let frees = if blocked_reason.is_none() {
                    stat.reclaimable
                } else {
                    0
                };
                let mut alternative = json!({
                    "id": identifier(&path, Recommendation::Move.name(), destination.drive.map_or("", |drive| &drive.volume_guid)),
                    "recommendation": Recommendation::Move.name(), "conditional": true,
                    "blocked": blocked_reason.is_some(), "blocked_reason": blocked_reason,
                    "condition": "Use the verified copy to confirm recovery before separately approving original removal.",
                    "target": destination.json(), "uses_primary_method": true, "method_id": method["id"],
                    "frees_on_source": frees, "frees_on_source_h": human(frees),
                    "needs_on_target": needs, "needs_on_target_h": human(needs),
                });
                omit_unset_block(&mut alternative);
                alternatives.push(alternative);
            }
        }
        let method = transfer.then(|| {
            transfer_method.unwrap_or_else(|| json!({"id": profile.method, "steps": [
                {"do": "Recheck the destination volume GUID and free space before any writes.", "required_free": needs}
            ], "undo": [], "preconditions": ["Connect and verify an eligible destination."]}))
        });
        let target = if transfer {
            destination.map(Destination::json)
        } else {
            None
        };
        let subject_id = identifier(&path, "", "");
        let target_guid = if transfer {
            destination
                .and_then(|target| target.drive)
                .map(|drive| drive.volume_guid.as_str())
                .unwrap_or_default()
        } else {
            ""
        };
        let id = identifier(&path, mode.name(), target_guid);
        let mut shape = profile.shape();
        if let Some(churn) = self.churn(original, &path) {
            shape["churn"] = churn;
        }
        profile.evidence["reclaimable"] = json!(stat.reclaimable);
        profile.evidence["reclaimable_h"] = json!(human(stat.reclaimable));
        profile.evidence["path_kind"] = json!(crate::query::presentation::kind_name(stat.kind));
        let mut item = json!({
            "id": id, "subject_id": subject_id,
            "subject": {"path": path, "allocated": stat.allocated, "allocated_h": human(stat.allocated),
                        "files": if stat.kind == Kind::File { 1 } else { stat.files }, "newest": utc(stat.newest), "age_days": age_days(stat.newest, self.reference)},
            "profile": shape, "recommendation": mode.name(),
            "frees_on_source": frees, "frees_on_source_h": human(frees),
            "evidence": profile.evidence,
            "confidence": if matches!(profile.kind, "operating_system" | "installed_application" | "system_image_backup") { "observed" } else { "inferred" },
        });
        if !excludes.is_empty() {
            item["subject"]["excluded_cleanup_count"] = json!(excludes.len());
        }
        if !alternatives.is_empty() {
            item["alternatives"] = json!(alternatives);
        }
        if let Some(plan) = if_yes {
            item["if_yes"] = plan;
        }
        if mode == Recommendation::Review {
            item["requires_review"] = json!(true);
        }
        if let Some(reason) = review_blocked_reason {
            item["review_blocked_reason"] = json!(reason);
        }
        if let Some(question) = question {
            item["question"] = json!(question);
        }
        if let Some(method) = method {
            item["method"] = method;
        }
        if let Some(target) = target {
            item["target"] = target;
        }
        if transfer {
            item["needs_on_target"] = json!(needs);
            item["needs_on_target_h"] = json!(human(needs));
        }
        if let Some(reason) = blocked_reason {
            item["blocked"] = json!(true);
            item["blocked_reason"] = json!(reason);
        }
        if potential_move != 0 {
            item["potential_move_reclaimable"] = json!(potential_move);
            item["potential_move_reclaimable_h"] = json!(human(potential_move));
        }
        if source_gap {
            item["subject"]["incomplete"] = json!(true);
        }
        item
    }

    fn cargo_target_alternative(&self, item: &mut Value) {
        if item["evidence"]["rule"] != "rust-target"
            || item["evidence"]["risk"] != "safe"
            || item["blocked"] == true
        {
            return;
        }
        let Some(locations) = item["locations"].as_array() else {
            return;
        };
        if locations.iter().any(|location| {
            !location["cwd"].is_string() || !location["content_evidence"].is_string()
        }) {
            return;
        }
        let needs = number(&item["subject"], "allocated");
        let Some(target) = targets::for_work(&self.targets, self.options.target, needs, true, true)
            .filter(|target| target.blocked_reason.is_none())
        else {
            return;
        };
        let Some(method) = self.methods.get("cargo-target-dir") else {
            return;
        };
        let cwd: Vec<_> = locations
            .iter()
            .filter_map(|location| location["cwd"].as_str())
            .collect();
        item["alternatives"] = json!([{
            "recommendation": "move", "conditional": true, "target": target.json(),
            "method": method.json(target, needs, &json!({"cwd": cwd, "targetVolume": target.letter})),
            "frees_on_source": item["frees_on_source"], "frees_on_source_h": item["frees_on_source_h"],
            "needs_on_target": needs, "needs_on_target_h": human(needs),
            "condition": "Redirect future build output, validate a build, then approve cleanup of the previous target separately."
        }]);
    }

    fn previous(&self) -> Option<&dyn Index> {
        let before = self.options.previous?;
        if before.meta().snapshot_id == self.index.meta().snapshot_id
            || !before
                .meta()
                .volume
                .eq_ignore_ascii_case(&self.index.meta().volume)
            || !before
                .meta()
                .volume_guid
                .eq_ignore_ascii_case(&self.index.meta().volume_guid)
        {
            return None;
        }
        Some(before)
    }

    fn churn(&self, stat: Stat, path: &str) -> Option<Value> {
        let before = self.previous()?;
        let previous = before.stat(before.resolve(path)?);
        let allocated_change = signed_change(stat.allocated, previous.allocated);
        Some(json!({
            "basis": "whole_path_before_cleanup",
            "allocated_change": allocated_change, "allocated_change_h": signed_human(allocated_change),
            "files_change": signed_change(stat.files, previous.files),
            "incomplete": (stat.flags | previous.flags) & flags::INCOMPLETE != 0,
        }))
    }
}

fn signed_change(new: u64, old: u64) -> i64 {
    (i128::from(new) - i128::from(old)).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn signed_human(bytes: i64) -> String {
    if bytes < 0 {
        format!("-{}", human(bytes.unsigned_abs()))
    } else {
        human(bytes as u64)
    }
}

fn omit_unset_block(alternative: &mut Value) {
    if alternative["blocked"] != true {
        let object = alternative
            .as_object_mut()
            .expect("alternative is an object");
        object.remove("blocked");
        object.remove("blocked_reason");
    }
}

fn identifier(path: &str, recommendation: &str, guid: &str) -> String {
    crate::query::presentation::item_id(
        recommendation,
        (normal_path(path), guid.to_ascii_uppercase()),
    )
}

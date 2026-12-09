//! 무엇을 SSD에 두고 무엇을 다른 디스크로 옮길지: 관측 근거와 실행 가능한 작업 단위. (W2)

mod host;
mod methods;
mod observe;
mod targets;

use std::collections::{BTreeMap, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};

use serde_json::{json, Value};

use crate::drives::Drive;
use crate::index::{flags, Index, Kind, NodeId, Stat};
use crate::insights::{self, Risk, Rule};
use crate::query::presentation::{age_days, human, utc};
use crate::query::{descendants, extension, is_within};
use host::normal_path;
use methods::Method;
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
    pub observations: Vec<Value>,
    pub candidates: Vec<Value>,
    pub total_frees: u64,
}

struct Context<'a> {
    index: &'a dyn Index,
    options: Options<'a>,
    reference: i64,
    installed: BTreeMap<NodeId, Vec<&'a InstalledApp>>,
    known_folders: HashMap<NodeId, &'a str>,
    system_roots: Vec<NodeId>,
    program_folders: Vec<NodeId>,
    users: Option<NodeId>,
    targets: Vec<&'a Drive>,
    methods: &'static BTreeMap<String, Method>,
}

pub fn plan(index: &dyn Index, drives: &[Drive], options: Options<'_>) -> Result<Report, String> {
    let volume = &index.meta().volume;
    if targets::excluded(volume, options.exclude) {
        return Err("The requested source volume is excluded.".to_owned());
    }
    if let Some(target) = options.target {
        if targets::excluded(target, options.exclude) || target.eq_ignore_ascii_case(volume) {
            return Err(
                "The requested target must differ from the source and cannot be excluded."
                    .to_owned(),
            );
        }
    }
    let eligible = candidates(drives, volume, options.exclude, options.target);
    let target_candidates = eligible.iter().filter(|drive| {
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
        value["blocked_reason"] = json!(targets::health_problem(drive));
        value
    }).collect();
    let root = index.root();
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
        system_roots: roots(&[
            "Windows",
            "Boot",
            "Recovery",
            "System Volume Information",
            "hiberfil.sys",
            "pagefile.sys",
            "swapfile.sys",
            "bootmgr",
        ]),
        program_folders: roots(&["Program Files", "Program Files (x86)", "ProgramData"]),
        users: index.child(root, "Users"),
        targets: eligible,
        methods: methods::load()?,
        options,
    };
    let mut work = context.work()?;
    work.sort_unstable_by(|a, b| {
        b["frees_on_source"]
            .as_u64()
            .cmp(&a["frees_on_source"].as_u64())
            .then(
                b["subject"]["allocated"]
                    .as_u64()
                    .cmp(&a["subject"]["allocated"].as_u64()),
            )
            .then(
                a["subject"]["path"]
                    .as_str()
                    .cmp(&b["subject"]["path"].as_str()),
            )
    });
    let total_frees = work
        .iter()
        .map(|item| item["frees_on_source"].as_u64().unwrap_or(0))
        .sum();
    let observations = observe::list(
        index,
        context.options.scope,
        context.options.min_size,
        context.reference,
        &context.installed,
    );
    Ok(Report {
        work,
        observations,
        candidates: target_candidates,
        total_frees,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Recommendation {
    Keep,
    Move,
    Archive,
    Cleanup,
    Review,
}

impl Recommendation {
    fn name(self) -> &'static str {
        match self {
            Self::Keep => "keep_on_ssd",
            Self::Move => "move",
            Self::Archive => "archive_copy",
            Self::Cleanup => "cleanup",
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
    rule: Option<&'static Rule>,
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
            rule: None,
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
            rule: None,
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
}

impl Context<'_> {
    fn work(&self) -> Result<Vec<Value>, String> {
        struct Visit {
            child: usize,
            first_row: usize,
        }
        let mut rows: Vec<(Value, bool)> = Vec::new();
        let mut pending = vec![(self.index.stat(self.options.scope), None::<Visit>)];
        while let Some((stat, revisit)) = pending.pop() {
            if stat.allocated < self.options.min_size || stat.kind == Kind::Link {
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
                        .any(|(_, recognized)| *recognized)
                {
                    rows.truncate(visit.first_row);
                    let profile = self.project_profile(stat).unwrap_or_else(|| Profile::review(
                        "unclassified",
                        "What is this folder used for, and must it remain available when the external drive is disconnected?",
                    )).copy_after_review(stat.kind);
                    rows.push((self.work_item(stat, profile), false));
                }
                continue;
            }
            if let Some(profile) = self.classify(stat)? {
                rows.push((self.work_item(stat, profile), true));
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
                    "Is this data needed for current work when the external drive is disconnected?",
                )
                .copy_after_review(stat.kind);
                rows.push((self.work_item(stat, profile), false));
            }
        }
        Ok(rows.into_iter().map(|(value, _)| value).collect())
    }

    fn classify(&self, stat: Stat) -> Result<Option<Profile>, String> {
        let index = self.index;
        let name = index.name(stat.id);
        let ext = extension(name).to_ascii_lowercase();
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
                let mut profile = Profile::review("media", "Is this folder used for editing source media, or does it contain completed material for offline storage?");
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
        let mut profile = if age.is_some_and(|days| days <= 30) {
            Profile::keep("active_project", "random", "Project sources have recent observed modifications and may be needed for ongoing work.")
        } else {
            Profile::review(
                "project",
                "Does anyone still build or edit this project, or can it be stored offline?",
            )
        };
        profile.evidence["project_markers"] = json!(markers);
        profile.evidence["source_last_modified"] = json!(utc(last_source));
        profile.evidence["source_age_days"] = json!(age);
        profile.evidence["recent_threshold_days"] = json!(30);
        Some(profile)
    }

    fn from_rule(&self, stat: Stat, rule: &'static Rule) -> Profile {
        let source_modified = stat
            .parent
            .zip(rule.workspace.as_deref())
            .map(|(parent, marker)| insights::source_modified(self.index, parent, marker));
        let source_age = source_modified.and_then(|time| age_days(time, self.reference));
        let mut profile = match rule.id.as_str() {
            "wsl-disk" | "docker-desktop-disk" => Profile::keep("virtual_disk", "random", "A locally registered runtime can depend on random access to this disk image."),
            "large-media" => Profile::review("media", "Is this folder used for editing source media, or does it contain completed material for offline storage?"),
            "old-installers" | "old-archives" => Profile::review("download", "Is this folder still needed for installs or work when the external drive is disconnected?"),
            "rust-target" if source_age.is_some_and(|days| days <= 30) => Profile::keep(
                "active_build_tree", "random", "The source next to this build directory has recent observed changes.",
            ),
            "rust-target" if source_age.is_none() => Profile::review(
                "build_tree", "Is a current build or project still using these generated artifacts?",
            ),
            _ if matches!(rule.risk, Risk::Safe) && stat.reclaimable > 0 => Profile {
                recommendation: Recommendation::Cleanup,
                question: None,
                ..Profile::review("regenerable_cache", "Can this cache be recreated when needed?")
            },
            _ => Profile::review("classified_storage", "Is this data or cache still needed for ongoing work, installation, or recovery?"),
        };
        profile.rule = Some(rule);
        profile.evidence["matched_rule"] = json!(rule.id);
        profile.evidence["risk"] = json!(rule.risk);
        if let Some(time) = source_modified {
            profile.evidence["source_last_modified"] = json!(utc(time));
            profile.evidence["source_age_days"] = json!(source_age);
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

    fn work_item(&self, stat: Stat, mut profile: Profile) -> Value {
        let index = self.index;
        let path = index.path(stat.id);
        let mode = profile.recommendation;
        let mut needs = 0;
        let method = profile.method.and_then(|id| self.methods.get(id));
        let destination = method.and_then(|method| {
            needs = copy_size(index, stat, &method.id);
            targets::for_work(
                &self.targets,
                self.options.target,
                needs,
                profile.always,
                true,
            )
        });
        let source_gap = stat.flags & flags::INCOMPLETE != 0;
        let transfer = matches!(mode, Recommendation::Move | Recommendation::Archive);
        let blocked_reason = if source_gap && (transfer || mode == Recommendation::Cleanup) {
            Some("Incomplete source observations need verification before changing this path.")
        } else if transfer {
            destination.map_or(Some("There is no eligible destination."), |destination| {
                destination.blocked_reason
            })
        } else {
            None
        };
        let mut frees = 0;
        if blocked_reason.is_none()
            && (mode == Recommendation::Cleanup || mode == Recommendation::Move)
        {
            frees = stat.reclaimable;
        }
        let mut alternatives = Vec::new();
        let transfer_method = method.zip(destination).map(|(method, destination)| {
            let mut bindings =
                json!({"source": path, "sourceName": index.name(stat.id), "destination": null});
            bindings["targetVolume"] = json!(destination.letter);
            if method.id == "windows-image-backup" {
                bindings["destination"] =
                    json!(format!("{}\\WindowsImageBackup", destination.letter));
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
            method.json(destination, needs, &bindings)
        });
        if !transfer {
            if let Some((destination, method)) =
                destination
                    .zip(transfer_method.as_ref())
                    .filter(|(destination, _)| {
                        !profile.always || !destination.drive.is_some_and(|drive| drive.detachable)
                    })
            {
                alternatives.push(json!({
                    "recommendation": if profile.question.is_some() { "archive_copy" } else { "move" },
                    "conditional": true, "blocked": destination.blocked_reason.is_some() || source_gap,
                    "blocked_reason": destination.blocked_reason.or(source_gap.then_some("Source scope is incomplete.")),
                    "requires_answer": profile.question.is_some(),
                    "target": destination.json(), "method": method,
                    "frees_on_source": if profile.question.is_some() { 0 } else { stat.reclaimable },
                    "frees_on_source_h": human(if profile.question.is_some() { 0 } else { stat.reclaimable }),
                    "needs_on_target": needs, "needs_on_target_h": human(needs),
                }));
            }
        } else if mode == Recommendation::Archive {
            if let Some((destination, method)) = destination.zip(transfer_method.as_ref()) {
                let frees = if blocked_reason.is_none() {
                    stat.reclaimable
                } else {
                    0
                };
                alternatives.push(json!({
                    "id": identifier(&path, Recommendation::Move.name(), destination.drive.map_or("", |drive| &drive.volume_guid)),
                    "recommendation": Recommendation::Move.name(), "conditional": true,
                    "blocked": blocked_reason.is_some(), "blocked_reason": blocked_reason,
                    "condition": "Use the verified copy to confirm recovery before separately approving original removal.",
                    "target": destination.json(), "uses_primary_method": true, "method_id": method["id"],
                    "frees_on_source": frees, "frees_on_source_h": human(frees),
                    "needs_on_target": needs, "needs_on_target_h": human(needs),
                }));
            }
        }
        let rule = profile.rule;
        let cleanup = rule.map(|rule| {
            let mut steps = vec![json!({"do": rule.action.note})];
            if let Some(command) = &rule.action.command {
                if let Some(command) = command.strip_suffix("\"{path}\"") {
                    steps[0]["command_template"] = json!(format!("{command}\"{{path}}\""));
                    steps[0]["bindings"] = json!({"path": path});
                } else {
                    steps[0]["command"] = json!(command);
                }
            }
            json!({
                "id": rule.action.id, "steps": steps, "undo": ["Regenerate or download the contents when needed."],
                "preconditions": ["Confirm this path and stop applications writing to it."],
                "cwd": stat.parent.map(|id| index.path(id)), "loss": rule.loss,
            })
        });
        let method = if transfer {
            transfer_method.unwrap_or_else(|| json!({"id": profile.method, "steps": [
                {"do": "Recheck the destination volume GUID and free space before any writes.", "required_free": needs}
            ], "undo": [], "preconditions": ["Connect and verify an eligible destination."]}))
        } else if mode == Recommendation::Cleanup {
            cleanup.unwrap_or(Value::Null)
        } else {
            json!({"id": "inspect", "steps": [], "undo": [], "preconditions": []})
        };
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
        let mut shape = json!({
            "kind": profile.kind, "io": profile.io,
            "regenerable": rule.map(|rule| json!(rule.regenerable)).unwrap_or_else(|| json!("unknown")),
            "needs_always_available": profile.always,
            "availability_reason": profile.reason,
        });
        if let Some(churn) = self.churn(stat, &path) {
            shape["churn"] = churn;
        }
        profile.evidence["reclaimable"] = json!(stat.reclaimable);
        profile.evidence["reclaimable_h"] = json!(human(stat.reclaimable));
        profile.evidence["path_kind"] = json!(crate::query::presentation::kind_name(stat.kind));
        let mut item = json!({
            "id": id, "subject_id": subject_id,
            "subject": {"path": path, "allocated": stat.allocated, "allocated_h": human(stat.allocated),
                        "files": if stat.kind == Kind::File { 1 } else { stat.files }, "newest": utc(stat.newest), "age_days": age_days(stat.newest, self.reference)},
            "profile": shape, "recommendation": mode.name(), "alternatives": alternatives,
            "question": profile.question, "frees_on_source": frees, "frees_on_source_h": human(frees),
            "needs_on_target": if transfer { needs } else { 0 }, "needs_on_target_h": human(if transfer { needs } else { 0 }),
            "target": target, "method": method, "evidence": profile.evidence,
            "blocked": blocked_reason.is_some(), "blocked_reason": blocked_reason,
            "confidence": if matches!(profile.kind, "operating_system" | "installed_application" | "system_image_backup") { "observed" } else { "inferred" },
        });
        if source_gap {
            item["subject"]["incomplete"] = json!(true);
        }
        item
    }

    fn churn(&self, stat: Stat, path: &str) -> Option<Value> {
        let before = self.options.previous?;
        if before.meta().snapshot_id == self.index.meta().snapshot_id
            || !before
                .meta()
                .volume
                .eq_ignore_ascii_case(&self.index.meta().volume)
        {
            return None;
        }
        let previous = before.stat(before.resolve(path)?);
        let allocated_change = signed_change(stat.allocated, previous.allocated);
        Some(json!({
            "previous_snapshot_id": before.meta().snapshot_id,
            "previous_observed_at": utc(before.meta().finished_at),
            "observed_at": utc(self.reference),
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

fn copy_size(index: &dyn Index, stat: Stat, method: &str) -> u64 {
    let used = if stat.kind == Kind::File {
        stat.allocated.max(stat.logical)
    } else {
        descendants(index, stat.id)
            .filter(|child| child.kind == Kind::File)
            .fold(0_u64, |sum, child| {
                sum.saturating_add(child.allocated.max(child.logical))
            })
    };
    if method == "wsl-export-import" {
        used.saturating_mul(2)
    } else {
        used
    }
}

fn identifier(path: &str, recommendation: &str, guid: &str) -> String {
    let mut hash = DefaultHasher::new();
    (normal_path(path), recommendation, guid.to_ascii_uppercase()).hash(&mut hash);
    format!("{:016x}", hash.finish())
}

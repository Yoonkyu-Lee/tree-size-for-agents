use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};

use crate::index::{flags, Index, Kind, NodeId, Stat};
use crate::query::presentation::{age_days, human, utc};
use crate::query::{children_stats, is_within};

use super::host::{Host, InstalledApp};

pub(super) const PROJECT_MARKERS: &[&str] = &[
    ".git",
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "go.mod",
    "pom.xml",
    "settings.gradle",
    "settings.gradle.kts",
];

pub(super) fn project_markers(index: &dyn Index, id: NodeId) -> Vec<&'static str> {
    PROJECT_MARKERS
        .iter()
        .copied()
        .filter(|&marker| {
            index.child(id, marker).is_some_and(|child| {
                let kind = index.stat(child).kind;
                kind == Kind::File || (marker == ".git" && kind == Kind::Dir)
            })
        })
        .collect()
}

pub(super) fn installed<'a>(
    index: &dyn Index,
    host: &'a Host,
) -> BTreeMap<NodeId, Vec<&'a InstalledApp>> {
    let mut installed: BTreeMap<NodeId, Vec<&'a InstalledApp>> = BTreeMap::new();
    for app in &host.installed {
        if let Some(id) = index.resolve(&app.location) {
            if id != index.root() && index.stat(id).kind == Kind::Dir {
                installed.entry(id).or_default().push(app);
            }
        }
    }
    installed
}

pub(super) fn owner<'a>(
    index: &dyn Index,
    installed: &'a BTreeMap<NodeId, Vec<&InstalledApp>>,
    mut stat: Stat,
) -> Option<(NodeId, &'a [&'a InstalledApp])> {
    loop {
        if let Some(apps) = installed.get(&stat.id) {
            return Some((stat.id, apps));
        }
        stat = index.stat(stat.parent?);
    }
}

pub(super) fn list(
    index: &dyn Index,
    scope: NodeId,
    min_size: u64,
    reference: i64,
    installed: &BTreeMap<NodeId, Vec<&InstalledApp>>,
) -> Vec<Value> {
    let root = index.root();
    let users = index.child(root, "Users");
    let mut rows = Vec::new();
    let mut projects = Vec::new();
    let relevant_profiles: BTreeSet<_> = users
        .iter()
        .flat_map(|&users| index.children(users).iter().copied())
        .collect();
    let mut pending = vec![(index.stat(scope), in_downloads(index, scope, users))];
    while let Some((stat, in_downloads)) = pending.pop() {
        if stat.kind == Kind::Dir {
            let name = index.name(stat.id);
            let parent = stat.parent;
            if stat.id != root {
                let markers = project_markers(index, stat.id);
                if !markers.is_empty() {
                    projects.push(stat);
                }
                if stat.allocated >= min_size
                    && ((parent == Some(root) && !standard_root(name))
                        || (parent.is_some_and(|id| relevant_profiles.contains(&id))
                            && !standard_profile(name)))
                {
                    rows.push(observation(index, stat, reference, "nonstandard_folder", json!({
                        "parent_scope": if parent == Some(root) { "drive_root" } else { "user_profile" },
                    })));
                }
            }
            if ![
                ".git",
                "target",
                "node_modules",
                ".venv",
                "Windows",
                "System Volume Information",
                "$Recycle.Bin",
                ".cargo",
                ".gradle",
                ".rustup",
                "npm-cache",
            ]
            .iter()
            .any(|skip| name.eq_ignore_ascii_case(skip))
            {
                pending.extend(children_stats(index, stat.id).map(|child| {
                    (
                        child,
                        in_downloads
                            || (relevant_profiles.contains(&stat.id)
                                && index.name(child.id).eq_ignore_ascii_case("Downloads")),
                    )
                }));
            }
        } else if stat.kind == Kind::File
            && in_downloads
            && stat.allocated >= min_size
            && age_days(stat.newest, reference).is_some_and(|days| days >= 90)
        {
            rows.push(observation(
                index,
                stat,
                reference,
                "old_download",
                json!({"minimum_age_days": 90}),
            ));
        }
    }
    rows.extend(project_groups(index, scope, projects));
    let mut grouped: BTreeMap<String, Vec<(NodeId, &InstalledApp)>> = BTreeMap::new();
    for (&id, apps) in installed {
        if !is_within(index, id, scope) {
            continue;
        }
        for &app in apps {
            grouped
                .entry(product_family(&app.name))
                .or_default()
                .push((id, app));
        }
    }
    for (family, entries) in grouped {
        let distinct_paths: BTreeSet<_> = entries.iter().map(|(id, _)| *id).collect();
        let versions: BTreeSet<_> = entries
            .iter()
            .filter_map(|(_, app)| app.version.as_deref())
            .collect();
        if distinct_paths.len() > 1 || versions.len() > 1 {
            rows.extend(entries.into_iter().map(|(id, app)| observation(
                index, index.stat(id), reference, "related_installation",
                json!({"family": family, "name": app.name, "version": app.version, "location_count": distinct_paths.len(), "version_count": versions.len()}),
            )));
        }
    }
    let local = |id, path: &[&str]| path.iter().try_fold(id, |id, name| index.child(id, name));
    let mut runtime_roots = BTreeMap::new();
    for profile in relevant_profiles {
        for (family, path) in [
            ("Rust toolchain", &[".rustup", "toolchains"][..]),
            (".NET SDK", &[".dotnet", "sdk"][..]),
            ("Gradle distribution", &[".gradle", "wrapper", "dists"][..]),
        ] {
            if let Some(id) = local(profile, path) {
                runtime_roots.insert(id, family);
            }
        }
    }
    for program_files in ["Program Files", "Program Files (x86)"] {
        if let Some(id) = local(root, &[program_files, "dotnet", "sdk"]) {
            runtime_roots.insert(id, ".NET SDK");
        }
    }
    for (id, family) in runtime_roots {
        let versions: Vec<_> = children_stats(index, id)
            .filter(|child| child.kind == Kind::Dir)
            .collect();
        if versions.len() > 1 {
            for &version in &versions {
                if is_within(index, version.id, scope) {
                    rows.push(observation(index, version, reference, "runtime_version", json!({
                        "family": family, "directory_name": index.name(version.id), "version_directory_count": versions.len(),
                    })));
                }
            }
        }
    }
    rows.sort_unstable_by(|a, b| {
        b["allocated"]
            .as_u64()
            .cmp(&a["allocated"].as_u64())
            .then(a["kind"].as_str().cmp(&b["kind"].as_str()))
            .then(a["path"].as_str().cmp(&b["path"].as_str()))
    });
    rows
}

fn project_groups(index: &dyn Index, scope: NodeId, projects: Vec<Stat>) -> Vec<Value> {
    use super::partition::group_allocated;

    let marked: BTreeSet<_> = projects.iter().map(|stat| stat.id).collect();
    let mut outer = BTreeMap::<NodeId, (Stat, u64)>::new();
    for stat in projects {
        let root = parent_paths(index, stat, scope)
            .into_iter()
            .rev()
            .find(|id| marked.contains(id))
            .map_or(stat, |id| index.stat(id));
        outer.entry(root.id).or_insert((root, 0)).1 += 1;
    }
    let mut concentrations = BTreeMap::<NodeId, u32>::new();
    for &(root, _) in outer.values() {
        for ancestor in parent_paths(index, root, scope) {
            *concentrations.entry(ancestor).or_default() += 1;
        }
    }
    let users = index.child(index.root(), "Users");
    let mut grouped = BTreeMap::<NodeId, (Vec<Stat>, u64)>::new();
    for (root, count) in outer.into_values() {
        let parents = parent_paths(index, root, scope);
        let meaningful = |id| {
            id != scope && Some(id) != users && (users.is_none() || index.stat(id).parent != users)
        };
        let fallback = parents
            .iter()
            .rev()
            .copied()
            .find(|&id| meaningful(id))
            .unwrap_or(scope);
        let group = parents
            .iter()
            .copied()
            .find(|&id| meaningful(id) && concentrations.get(&id).is_some_and(|&count| count >= 8))
            .unwrap_or(fallback);
        let row = grouped.entry(group).or_default();
        row.0.push(root);
        row.1 += count;
    }
    grouped.into_iter().map(|(id, (roots, projects))| {
        let allocated = group_allocated(index, &roots);
        json!({
            "kind": "project_group", "path": index.path(id), "allocated": allocated, "allocated_h": human(allocated),
            "detail": {"projects": projects, "outermost_projects": roots.len()},
        })
    }).collect()
}

fn parent_paths(index: &dyn Index, stat: Stat, scope: NodeId) -> Vec<NodeId> {
    let mut parents = Vec::new();
    if stat.id != scope {
        let mut cursor = stat.parent;
        while let Some(id) = cursor {
            parents.push(id);
            if id == scope {
                break;
            }
            cursor = index.stat(id).parent;
        }
    }
    parents
}

fn in_downloads(index: &dyn Index, mut id: NodeId, users: Option<NodeId>) -> bool {
    while let Some(parent) = index.stat(id).parent {
        if index.name(id).eq_ignore_ascii_case("Downloads")
            && index.stat(parent).parent == users
            && users.is_some()
        {
            return true;
        }
        id = parent;
    }
    false
}

fn standard_root(name: &str) -> bool {
    [
        "Windows",
        "Users",
        "Program Files",
        "Program Files (x86)",
        "ProgramData",
        "System Volume Information",
        "$Recycle.Bin",
        "Recovery",
        "Boot",
        "PerfLogs",
        "Documents and Settings",
    ]
    .iter()
    .any(|known| name.eq_ignore_ascii_case(known))
}

fn standard_profile(name: &str) -> bool {
    [
        "AppData",
        "Desktop",
        "Documents",
        "Downloads",
        "Pictures",
        "Music",
        "Videos",
        "Favorites",
        "Contacts",
        "Links",
        "Saved Games",
        "Searches",
        "OneDrive",
        "3D Objects",
    ]
    .iter()
    .any(|known| name.eq_ignore_ascii_case(known))
}

fn product_family(name: &str) -> String {
    let upper = name.to_ascii_uppercase();
    for prefix in [
        "MICROSOFT .NET SDK",
        "MICROSOFT .NET RUNTIME",
        "MICROSOFT ASP.NET CORE",
        "PYTHON",
        "JAVA",
        "NODE.JS",
        "ECLIPSE TEMURIN",
        "MICROSOFT VISUAL C++",
    ] {
        if upper.starts_with(prefix) {
            return prefix.to_owned();
        }
    }
    upper
}

fn observation(index: &dyn Index, stat: Stat, reference: i64, kind: &str, detail: Value) -> Value {
    let mut value = json!({
        "kind": kind, "path": index.path(stat.id), "allocated": stat.allocated, "allocated_h": human(stat.allocated),
        "files": stat.files, "newest": utc(stat.newest), "age_days": age_days(stat.newest, reference), "detail": detail,
    });
    if stat.flags & flags::INCOMPLETE != 0 {
        value["incomplete"] = json!(true);
    }
    value
}

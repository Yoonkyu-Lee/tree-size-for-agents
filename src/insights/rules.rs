use std::collections::HashMap;
use std::env;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};

use crate::index::{Index, Kind, Stat};
use crate::query::extension;

const SOURCES: &[&str] = &[
    include_str!("../../rules/rust.toml"),
    include_str!("../../rules/node.toml"),
    include_str!("../../rules/python.toml"),
    include_str!("../../rules/jvm-dotnet-go.toml"),
    include_str!("../../rules/dev-tools.toml"),
    include_str!("../../rules/windows.toml"),
    include_str!("../../rules/browsers.toml"),
    include_str!("../../rules/apps.toml"),
    include_str!("../../rules/user-files.toml"),
];
pub const CATEGORIES: &[&str] = &[
    "rust",
    "node",
    "python",
    "jvm-dotnet-go",
    "dev-tools",
    "windows",
    "browsers",
    "apps",
    "user-files",
];

#[derive(Deserialize)]
struct Source {
    category: String,
    rule: Vec<Definition>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Regenerable {
    Automatic,
    Redownload,
    Unavailable,
    SystemManaged,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    Safe,
    Review,
    Caution,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cwd {
    None,
    Workspace,
}

#[derive(Deserialize)]
pub struct Action {
    pub id: String,
    pub command: Option<String>,
    pub cwd: Cwd,
    pub note: String,
    #[serde(default)]
    pub current_user_only: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum MatchKind {
    Dir,
    File,
}

#[derive(Deserialize)]
struct Match {
    kind: Option<MatchKind>,
    #[serde(default)]
    names: Vec<String>,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    extensions: Vec<String>,
    marker: Option<String>,
    #[serde(default)]
    content_any: Vec<String>,
    older_days: Option<i64>,
}

#[derive(Deserialize)]
struct Definition {
    id: String,
    title: String,
    min_mib: u64,
    regenerable: Regenerable,
    risk: Risk,
    #[serde(default)]
    retain: bool,
    workspace: Option<String>,
    loss: String,
    #[serde(rename = "match")]
    matching: Match,
    action: Action,
}

pub struct Rule {
    pub id: String,
    pub category: String,
    pub title: String,
    pub min_bytes: u64,
    pub regenerable: Regenerable,
    pub risk: Risk,
    pub(crate) retain: bool,
    pub workspace: Option<String>,
    pub loss: String,
    pub action: Action,
    kind: Kind,
    marker: Option<String>,
    content_any: Vec<String>,
    older_days: Option<i64>,
    paths: Option<GlobSet>,
    extensions: Vec<String>,
}

pub struct RuleSet {
    pub all: Vec<Rule>,
    directory_names: HashMap<String, Vec<usize>>,
    file_names: HashMap<String, Vec<usize>>,
    file_extensions: HashMap<String, Vec<usize>>,
}

impl RuleSet {
    pub fn embedded() -> Result<Self, String> {
        let mut rules = Self {
            all: Vec::new(),
            directory_names: HashMap::new(),
            file_names: HashMap::new(),
            file_extensions: HashMap::new(),
        };
        for source in SOURCES {
            let source: Source = toml::from_str(source).map_err(|err| err.to_string())?;
            for rule in source.rule {
                let number = rules.all.len();
                let matching = rule.matching;
                let kind = match matching.kind {
                    None | Some(MatchKind::Dir) => Kind::Dir,
                    Some(MatchKind::File) => Kind::File,
                };
                let names = if kind == Kind::Dir {
                    &mut rules.directory_names
                } else {
                    &mut rules.file_names
                };
                for name in matching.names {
                    names
                        .entry(name.to_ascii_lowercase())
                        .or_default()
                        .push(number);
                }
                // Names are a cheaper prefilter when both name and extension are constrained.
                if !names
                    .values()
                    .any(|numbers| numbers.last() == Some(&number))
                {
                    for extension in &matching.extensions {
                        rules
                            .file_extensions
                            .entry(extension.to_ascii_lowercase())
                            .or_default()
                            .push(number);
                    }
                }
                let paths = if matching.paths.is_empty() {
                    None
                } else {
                    let mut globs = GlobSetBuilder::new();
                    for pattern in matching.paths.iter().filter_map(|pattern| expand(pattern)) {
                        let glob = GlobBuilder::new(&pattern)
                            .case_insensitive(true)
                            .literal_separator(true)
                            .backslash_escape(false)
                            .build()
                            .map_err(|err| err.to_string())?;
                        globs.add(glob);
                    }
                    Some(globs.build().map_err(|err| err.to_string())?)
                };
                rules.all.push(Rule {
                    id: rule.id,
                    category: source.category.clone(),
                    title: rule.title,
                    min_bytes: rule.min_mib * 1024 * 1024,
                    regenerable: rule.regenerable,
                    risk: rule.risk,
                    retain: rule.retain,
                    workspace: rule.workspace,
                    loss: rule.loss,
                    action: rule.action,
                    kind,
                    marker: matching.marker,
                    content_any: matching.content_any,
                    older_days: matching.older_days,
                    paths,
                    extensions: matching.extensions,
                });
            }
        }
        Ok(rules)
    }

    pub fn matching<'a>(
        &'a self,
        index: &'a dyn Index,
        stat: Stat,
        reference: i64,
    ) -> impl Iterator<Item = usize> + 'a {
        let name = index.name(stat.id);
        let named = match stat.kind {
            Kind::Dir => lookup(&self.directory_names, name),
            Kind::File => lookup(&self.file_names, name),
            Kind::Link => &[],
        };
        let by_ext = if stat.kind == Kind::File {
            lookup(&self.file_extensions, extension(name))
        } else {
            &[]
        };
        let mut path = None;
        named.iter().chain(by_ext).copied().filter(move |&number| {
            let rule = &self.all[number];
            if rule.kind != stat.kind
                || rule.older_days.is_some_and(|days| {
                    stat.newest == 0 || reference.saturating_sub(stat.newest) < days * 86_400
                })
                || (!rule.extensions.is_empty()
                    && !rule
                        .extensions
                        .iter()
                        .any(|ext| extension(name).eq_ignore_ascii_case(ext)))
            {
                return false;
            }
            if let Some(marker) = &rule.marker {
                if !stat
                    .parent
                    .and_then(|parent| index.child(parent, marker))
                    .is_some_and(|id| index.stat(id).kind == Kind::File)
                {
                    return false;
                }
            }
            rule.paths.as_ref().is_none_or(|globs| {
                globs.is_match(
                    path.get_or_insert_with(|| index.path(stat.id).replace('\\', "/"))
                        .as_str(),
                )
            })
        })
    }
}

impl Rule {
    pub(crate) fn active_disk_image(&self) -> bool {
        matches!(self.id.as_str(), "wsl-disk" | "docker-desktop-disk")
    }

    pub(crate) fn suggested_reclaimable(&self, bytes: u64) -> u64 {
        if self.retain {
            0
        } else {
            bytes
        }
    }
    pub fn content_evidence(&self, index: &dyn Index, id: u32) -> Option<&str> {
        self.content_any
            .iter()
            .find(|pattern| {
                let mut parts: Vec<_> = pattern.split('/').collect();
                let kind = if parts.last() == Some(&"") {
                    parts.pop();
                    Kind::Dir
                } else {
                    Kind::File
                };
                content_at(index, id, &parts, kind)
            })
            .map(String::as_str)
    }

    pub fn requires_content_evidence(&self) -> bool {
        !self.content_any.is_empty()
    }
}

fn content_at(index: &dyn Index, id: u32, parts: &[&str], kind: Kind) -> bool {
    let Some((part, remaining)) = parts.split_first() else {
        return index.stat(id).kind == kind;
    };
    if index.stat(id).kind != Kind::Dir {
        return false;
    }
    if let Some(prefix) = part.strip_suffix('*') {
        index.children(id).iter().any(|&child| {
            index.name(child).starts_with(prefix) && content_at(index, child, remaining, kind)
        })
    } else {
        index
            .child(id, part)
            .is_some_and(|child| content_at(index, child, remaining, kind))
    }
}

fn lookup<'a>(keyed: &'a HashMap<String, Vec<usize>>, term: &str) -> &'a [usize] {
    let folded = term
        .bytes()
        .any(|byte| byte.is_ascii_uppercase())
        .then(|| term.to_ascii_lowercase());
    keyed
        .get(folded.as_deref().unwrap_or(term))
        .map_or(&[], Vec::as_slice)
}

fn expand(pattern: &str) -> Option<String> {
    let mut resolved = String::new();
    let mut pieces = pattern.split('%');
    while let Some(literal) = pieces.next() {
        resolved.push_str(literal);
        if let Some(variable) = pieces.next() {
            let value = env::var(variable).ok()?;
            if value.is_empty() {
                return None;
            }
            let value = value.replace('\\', "/");
            resolved.push_str(&globset::escape(value.trim_end_matches('/')));
        }
    }
    Some(resolved)
}

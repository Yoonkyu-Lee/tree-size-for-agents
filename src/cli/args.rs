use chrono::{DateTime, NaiveDate};
use globset::{GlobBuilder, GlobMatcher};

use crate::index::Kind;
use crate::insights::CATEGORIES;
use crate::job::{Backend, ScanMode};
use crate::query::Order;

use super::Error;

pub enum Command {
    Scan {
        backend: Backend,
        wait: bool,
        mode: ScanMode,
    },
    Status,
    Top {
        limit: usize,
        order: Order,
        kind: Option<Kind>,
    },
    Tree {
        depth: usize,
        min_size: u64,
    },
    Find {
        min_size: u64,
        older_than: Option<Time>,
        newer_than: Option<Time>,
        extensions: Vec<String>,
        name: Option<GlobMatcher>,
        kind: Option<Kind>,
    },
    Types {
        limit: usize,
    },
    Explain,
    Insights {
        category: Option<String>,
        min_size: u64,
        only: Option<Section>,
    },
    Drives,
    Placement {
        min_size: u64,
        target: Option<String>,
        only: Option<Section>,
        item: Option<String>,
    },
    Diff {
        from: String,
        to: String,
        min_delta: u64,
        limit: usize,
    },
}

#[derive(Clone, Copy)]
pub enum Section {
    Summary,
    Cleanup,
    Review,
    Kept,
    Observations,
    Unexplained,
}

fn section(input: Option<&str>, placement: bool) -> Result<Option<Section>, Error> {
    input
        .map(|name| match name {
            "summary" => Ok(Section::Summary),
            "cleanup" => Ok(Section::Cleanup),
            "review" => Ok(Section::Review),
            "kept" if placement => Ok(Section::Kept),
            "observations" if placement => Ok(Section::Observations),
            "unexplained" if !placement => Ok(Section::Unexplained),
            _ => Err(Error::bad(if placement {
                "placement --only expects summary, cleanup, review, kept, or observations."
            } else {
                "insights --only expects summary, cleanup, review, or unexplained."
            })),
        })
        .transpose()
}

pub struct Options {
    pub command: Command,
    pub path: Option<String>,
    pub volume: String,
    pub max_bytes: usize,
    pub cursor: Option<String>,
    pub pretty: bool,
    pub fingerprint: u64,
    pub exclude: Vec<String>,
    pub mcp_exclude: Option<Vec<String>>,
}

pub enum Time {
    Ago(i64),
    Absolute(i64),
}

impl Time {
    pub fn at(&self, reference: i64) -> i64 {
        match *self {
            Self::Ago(seconds) => reference.saturating_sub(seconds),
            Self::Absolute(timestamp) => timestamp,
        }
    }
}

pub fn parse(args: &[String]) -> Result<Options, Error> {
    use std::collections::{BTreeMap, BTreeSet, HashSet};
    use std::hash::{DefaultHasher, Hash, Hasher};

    let lexical_error = || {
        Error::bad("Expected scan, status, top, tree, find, types, explain, insights, drives, placement, or diff.")
    };
    let mut named = BTreeMap::new();
    let mut switches = HashSet::new();
    let mut exclude = BTreeSet::new();
    let mut positionals = Vec::new();
    let mut args = args.iter();
    let mut options_enabled = true;
    while let Some(arg) = args.next() {
        if options_enabled && arg == "--" {
            options_enabled = false;
        } else if options_enabled && arg.starts_with('-') {
            let (name, inline) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(name, val)| (name, Some(val)));
            match name {
                "--pretty" | "--wait" | "--incremental" | "--full" => {
                    if inline.is_some() || !switches.insert(name) {
                        return Err(Error::bad(format!("Unexpected or repeated option {name}.")));
                    }
                }
                "--volume" | "--max-bytes" | "--cursor" | "--backend" | "-n" | "--by"
                | "--kind" | "--depth" | "--min-size" | "--older-than" | "--newer-than"
                | "--ext" | "--name" | "--category" | "--exclude" | "--target" | "--from"
                | "--to" | "--min-delta" | "--only" | "--item" | "--path" => {
                    let value = inline
                        .or_else(|| {
                            args.next()
                                .filter(|next| !next.starts_with('-'))
                                .map(String::as_str)
                        })
                        .filter(|value| !value.is_empty())
                        .ok_or_else(|| Error::bad(format!("Missing value for {name}.")))?;
                    if name == "--exclude" {
                        exclude.insert(format!("{}:", volume_key(value)?));
                    } else if named.insert(name, value).is_some() {
                        return Err(Error::bad(format!("Repeated option {name}.")));
                    }
                }
                _ => return Err(Error::bad(format!("Unknown option {name}."))),
            }
        } else {
            positionals.push(arg.as_str());
        }
    }

    let (command_name, positionals) = positionals.split_first().ok_or_else(lexical_error)?;
    if positionals.len() > 1 {
        return Err(Error::bad("Expected at most one path or volume."));
    }
    let positional = positionals.first().copied();
    let pretty = switches.remove("--pretty");
    let max_bytes = number(named.remove("--max-bytes"), 6000, "--max-bytes")?;
    if max_bytes < 1024 {
        return Err(Error::bad("--max-bytes must be at least 1024."));
    }
    let cursor = named.remove("--cursor").map(str::to_owned);
    let explicit_volume = named.remove("--volume").map(volume_key).transpose()?;
    if *command_name == "drives" && positional.is_some() {
        return Err(Error::bad("Use --volume or --path to select one drive."));
    }
    let volume_command = matches!(*command_name, "scan" | "status" | "drives");
    let path = if volume_command {
        named
            .remove("--path")
            .map(absolute_query_path)
            .transpose()?
    } else {
        positional.map(absolute_query_path).transpose()?
    };
    let inferred = path
        .as_deref()
        .map(|path| volume_key(&path[..2]))
        .transpose()?;
    let positional_volume = if volume_command {
        positional.map(volume_key).transpose()?
    } else {
        None
    };
    let mut volumes = [explicit_volume, positional_volume, inferred]
        .into_iter()
        .flatten();
    let selected = volumes.next();
    if volumes.any(|volume| Some(&volume) != selected.as_ref()) {
        return Err(Error::bad(
            "The specified path and volume must be on the same drive.",
        ));
    }
    let volume = match (selected, *command_name) {
        (Some(volume), _) => volume,
        (None, "drives") => String::new(),
        (None, "scan") => {
            return Err(Error::bad(
                "scan requires a path or a drive letter such as C:.",
            ))
        }
        (None, _) => default_volume()?,
    };
    let mut hasher = DefaultHasher::new();
    command_name.hash(&mut hasher);
    volume.hash(&mut hasher);
    path.hash(&mut hasher);
    named.hash(&mut hasher);
    let fingerprint = hasher.finish();

    let command = match *command_name {
        "scan" => {
            let incremental = switches.remove("--incremental");
            let full = switches.remove("--full");
            if full && incremental {
                return Err(Error::bad(
                    "--full and --incremental are mutually exclusive.",
                ));
            }
            Command::Scan {
                backend: match named.remove("--backend").unwrap_or("auto") {
                    "auto" => Backend::Auto,
                    "mft" => Backend::Mft,
                    "dir" => Backend::Dir,
                    _ => return Err(Error::bad("--backend expects auto, mft, or dir.")),
                },
                wait: switches.remove("--wait"),
                mode: if full {
                    ScanMode::Full
                } else {
                    ScanMode::Incremental
                },
            }
        }
        "status" => Command::Status,
        "top" => Command::Top {
            limit: limit(named.remove("-n"), 20)?,
            order: match named.remove("--by").unwrap_or("allocated") {
                "allocated" => Order::Allocated,
                "reclaimable" => Order::Reclaimable,
                "files" => Order::Files,
                _ => return Err(Error::bad("--by expects allocated, reclaimable, or files.")),
            },
            kind: kind(named.remove("--kind"))?,
        },
        "tree" => Command::Tree {
            depth: number(named.remove("--depth"), 2, "--depth")?,
            min_size: size(named.remove("--min-size").unwrap_or("100MB"))?,
        },
        "find" => Command::Find {
            min_size: size(named.remove("--min-size").unwrap_or("0"))?,
            older_than: named.remove("--older-than").map(time).transpose()?,
            newer_than: named.remove("--newer-than").map(time).transpose()?,
            extensions: named
                .remove("--ext")
                .map(extensions)
                .transpose()?
                .unwrap_or_default(),
            name: named.remove("--name").map(glob).transpose()?,
            kind: kind(named.remove("--kind"))?,
        },
        "types" => Command::Types {
            limit: limit(named.remove("-n"), 20)?,
        },
        "explain" => {
            if path.is_none() {
                return Err(Error::bad("explain requires a path."));
            }
            Command::Explain
        }
        "insights" => Command::Insights {
            category: named
                .remove("--category")
                .map(|name| {
                    CATEGORIES
                        .contains(&name)
                        .then(|| name.to_owned())
                        .ok_or_else(|| {
                            Error::bad(format!(
                                "Unknown category {name}. Choose one of {}.",
                                CATEGORIES.join(", ")
                            ))
                        })
                })
                .transpose()?,
            min_size: size(named.remove("--min-size").unwrap_or("100MB"))?,
            only: section(named.remove("--only"), false)?,
        },
        "drives" => Command::Drives,
        "placement" => {
            let target = named.remove("--target").map(volume_key).transpose()?;
            if target.as_ref() == Some(&volume) {
                return Err(Error::bad("The target must differ from the source."));
            }
            let only = section(named.remove("--only"), true)?;
            let item = named
                .remove("--item")
                .map(|id| {
                    if id.len() != 16 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                        return Err(Error::bad("--item expects a placement item ID."));
                    }
                    Ok(id.to_ascii_lowercase())
                })
                .transpose()?;
            if item.is_some() && (only.is_some() || cursor.is_some()) {
                return Err(Error::bad(
                    "--item cannot be combined with --only or --cursor.",
                ));
            }
            Command::Placement {
                min_size: size(named.remove("--min-size").unwrap_or("1GB"))?,
                target: target.map(|target| format!("{target}:")),
                only,
                item,
            }
        }
        "diff" => Command::Diff {
            from: named.remove("--from").unwrap_or("auto").to_owned(),
            to: named.remove("--to").unwrap_or("latest").to_owned(),
            min_delta: size(named.remove("--min-delta").unwrap_or("100MB"))?,
            limit: limit(named.remove("-n"), 15)?,
        },
        _ => return Err(lexical_error()),
    };
    if let Some(option) = named
        .keys()
        .copied()
        .next()
        .or_else(|| switches.into_iter().next())
    {
        return Err(Error::bad(format!(
            "{option} is unavailable for {command_name}."
        )));
    }
    if cursor.is_some() && matches!(command, Command::Scan { .. } | Command::Status) {
        return Err(Error::bad(format!(
            "--cursor is unavailable for {command_name}."
        )));
    }
    Ok(Options {
        command,
        path,
        volume,
        max_bytes,
        cursor,
        pretty,
        fingerprint,
        exclude: exclude.into_iter().collect(),
        mcp_exclude: None,
    })
}

fn default_volume() -> Result<String, Error> {
    if let Some(volume) = std::env::var("SystemDrive")
        .ok()
        .and_then(|value| volume_key(&value).ok())
    {
        return Ok(volume);
    }
    let working_dir = absolute_query_path(".")?;
    volume_key(&working_dir[..2])
}

fn absolute_query_path(path: &str) -> Result<String, Error> {
    let invalid = || Error::bad("The path must resolve to a local drive, such as C:\\Users.");
    let drive_path = path.strip_prefix(r"\\?\").unwrap_or(path);
    let local = |path: &str| matches!(path.as_bytes(), [letter, b':', b'\\' | b'/', ..] if letter.is_ascii_alphabetic());
    if local(drive_path) {
        return Ok(drive_path.to_owned());
    }
    let path = std::path::absolute(path).map_err(|_| invalid())?;
    let path = path.to_str().ok_or_else(invalid)?;
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    local(path).then(|| path.to_owned()).ok_or_else(invalid)
}

pub fn volume_key(input: &str) -> Result<String, Error> {
    let letter = input.strip_suffix(['/', '\\']).unwrap_or(input);
    let letter = letter.strip_suffix(':').unwrap_or(letter);
    if letter.len() != 1 || !letter.as_bytes()[0].is_ascii_alphabetic() {
        return Err(Error::bad("Use a drive letter such as C:."));
    }
    if letter.len() == input.len() - 1 && input.ends_with(['/', '\\']) {
        return Err(Error::bad("Use a drive letter such as C:."));
    }
    Ok(letter.to_ascii_uppercase())
}

fn number(input: Option<&str>, default: usize, option: &str) -> Result<usize, Error> {
    input.map_or(Ok(default), |value| {
        value
            .parse()
            .map_err(|_| Error::bad(format!("{option} expects a nonnegative integer.")))
    })
}

fn limit(input: Option<&str>, default: usize) -> Result<usize, Error> {
    let limit = number(input, default, "-n")?;
    if limit == 0 {
        return Err(Error::bad("-n expects a positive integer."));
    }
    Ok(limit)
}

fn kind(input: Option<&str>) -> Result<Option<Kind>, Error> {
    match input.unwrap_or("any") {
        "any" => Ok(None),
        "dir" => Ok(Some(Kind::Dir)),
        "file" => Ok(Some(Kind::File)),
        _ => Err(Error::bad("--kind expects dir, file, or any.")),
    }
}

fn size(input: &str) -> Result<u64, Error> {
    let invalid = || {
        Error::bad(format!(
            "Invalid size {input}. Use bytes or a size such as 100MB."
        ))
    };
    let end = input
        .find(|ch: char| !ch.is_ascii_digit() && ch != '.')
        .unwrap_or(input.len());
    let (number, unit) = input.split_at(end);
    let factor = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1_u128,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        "t" | "tb" | "tib" => 1 << 40,
        "p" | "pb" | "pib" => 1 << 50,
        _ => return Err(invalid()),
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, "0"));
    let whole: u128 = whole.parse().map_err(|_| invalid())?;
    let scale = 10_u128
        .checked_pow(fraction.len().try_into().map_err(|_| invalid())?)
        .ok_or_else(invalid)?;
    let fraction: u128 = fraction.parse().map_err(|_| invalid())?;
    let whole = whole.checked_mul(factor).ok_or_else(invalid)?;
    let partial = fraction
        .checked_mul(factor)
        .ok_or_else(invalid)?
        .div_ceil(scale);
    whole
        .checked_add(partial)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(invalid)
}

fn time(input: &str) -> Result<Time, Error> {
    if let Ok(timestamp) = DateTime::parse_from_rfc3339(input) {
        return Ok(Time::Absolute(timestamp.timestamp()));
    }
    if let Ok(date) = NaiveDate::parse_from_str(input, "%Y-%m-%d") {
        return Ok(Time::Absolute(
            date.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp(),
        ));
    }
    let invalid = || {
        Error::bad(format!(
            "Invalid time {input}. Use a duration such as 90d or an ISO 8601 date."
        ))
    };
    let end = input
        .find(|ch: char| !ch.is_ascii_digit())
        .ok_or_else(invalid)?;
    let (number, unit) = input.split_at(end);
    let factor = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        "w" => 604_800,
        "y" => 31_536_000,
        _ => return Err(invalid()),
    };
    let number: i64 = number.parse().map_err(|_| invalid())?;
    number
        .checked_mul(factor)
        .map(Time::Ago)
        .ok_or_else(invalid)
}

fn extensions(input: &str) -> Result<Vec<String>, Error> {
    input
        .split(',')
        .map(|extension| {
            let extension = extension.trim().trim_start_matches('.');
            if extension.is_empty() || extension.contains(['*', '?', '/', '\\']) {
                return Err(Error::bad(
                    "--ext expects a comma-separated list of filename extensions.",
                ));
            }
            Ok(extension.to_ascii_lowercase())
        })
        .collect()
}

fn glob(input: &str) -> Result<GlobMatcher, Error> {
    GlobBuilder::new(input)
        .case_insensitive(true)
        .backslash_escape(false)
        .build()
        .map(|pattern| pattern.compile_matcher())
        .map_err(|error| Error::bad(format!("Invalid --name glob. {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_incremental_flag_selects_incremental_mode() {
        for (flags, expected) in [
            (&[][..], ScanMode::Incremental),
            (&["--full"][..], ScanMode::Full),
            (&["--incremental"][..], ScanMode::Incremental),
        ] {
            let args: Vec<_> = ["scan", "C:"]
                .into_iter()
                .chain(flags.iter().copied())
                .map(str::to_owned)
                .collect();
            let options = parse(&args).unwrap();
            assert!(matches!(options.command, Command::Scan { mode, .. } if mode == expected));
        }
    }
}

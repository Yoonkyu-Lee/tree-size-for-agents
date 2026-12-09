use std::hash::{DefaultHasher, Hash, Hasher};

use serde_json::json;

use crate::drives;

use super::{args, output::Frame, Command, Error, Options};

pub(super) fn apply(options: &mut Options, additional: &[String]) -> Result<(), Error> {
    options.exclude.extend(drives::excluded());
    for input in additional {
        options
            .exclude
            .push(format!("{}:", args::volume_key(input)?));
    }
    options.exclude.sort_unstable();
    options.exclude.dedup();
    if options.exclude.contains(&format!("{}:", options.volume)) {
        return Err(blocked(&options.volume));
    }
    if let Command::Placement {
        target: Some(target),
        ..
    } = &options.command
    {
        if options.exclude.contains(target) {
            return Err(blocked(target));
        }
    }
    let mut hash = DefaultHasher::new();
    options.fingerprint.hash(&mut hash);
    options.exclude.hash(&mut hash);
    options.fingerprint = hash.finish();
    Ok(())
}

pub(super) fn blocked(volume: &str) -> Error {
    let volume = format!("{}:", volume.trim_end_matches(':').to_ascii_uppercase());
    Error::new(
        "VOLUME_EXCLUDED",
        format!("Volume {volume} is excluded."),
        "This volume is excluded by the user's configuration. Do not remove the exclusion unless the user asks.",
    )
}

pub(super) fn command(
    args: &[String],
    pretty: bool,
    evidence_id: Option<&str>,
) -> Result<Vec<u8>, Error> {
    let params: Vec<_> = args
        .iter()
        .map(String::as_str)
        .filter(|arg| *arg != "--pretty")
        .collect();
    let mut exclude = drives::excluded();
    match params.as_slice() {
        [] => {}
        [operation @ ("add" | "remove"), input] => {
            let volume = format!("{}:", args::volume_key(input)?);
            if *operation == "add" {
                exclude.push(volume);
            } else {
                exclude.retain(|letter| !letter.eq_ignore_ascii_case(&volume));
            }
            exclude.sort_unstable();
            exclude.dedup();
            drives::set_excluded(&exclude).map_err(Error::internal)?;
        }
        _ => return Err(Error::bad("Use tsa exclude [add|remove VOLUME].")),
    }
    Frame {
        snapshot: serde_json::Value::Null,
        data: json!({"exclude": exclude}),
        max_bytes: 6000,
        pretty,
        evidence_id,
    }
    .encode()
}

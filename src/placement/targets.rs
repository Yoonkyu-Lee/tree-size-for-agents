use std::hash::{DefaultHasher, Hash, Hasher};

use serde_json::{json, Value};

use crate::drives::{Drive, Media};
use crate::query::presentation::{human, now, utc};

fn device_info_age_s(drive: &Drive) -> Option<i64> {
    drive
        .device_info_observed_at
        .map(|observed| now().saturating_sub(observed).max(0))
}

pub fn drive_json(drive: &Drive) -> Value {
    json!({
        "letter": drive.letter, "volume_guid": drive.volume_guid, "label": drive.label,
        "filesystem": drive.filesystem, "media": media_name(drive.media), "bus": drive.bus,
        "model": drive.model, "firmware": drive.firmware, "rotation_rpm": drive.rotation_rpm,
        "trim": drive.trim, "system": drive.system, "detachable": drive.detachable,
        "size": drive.size, "size_h": human(drive.size), "free": drive.free, "free_h": human(drive.free),
        "device_info_observed_at": drive.device_info_observed_at.and_then(utc),
        "device_info_age_s": device_info_age_s(drive),
        "health": drive.health.as_ref().map(|health| json!({
            "ok": health.ok, "temperature_c": health.temperature_c,
            "power_on_hours": health.power_on_hours, "wear_percent": health.wear_percent,
            "written_bytes": health.written_bytes, "written_bytes_h": health.written_bytes.map(human),
            "reallocated_sectors": health.reallocated_sectors, "pending_sectors": health.pending_sectors,
        })),
    })
}

pub fn media_name(media: Media) -> &'static str {
    match media {
        Media::Ssd => "ssd",
        Media::Hdd => "hdd",
        Media::Unknown => "unknown",
    }
}

pub(super) fn suitability(drive: &Drive) -> String {
    let media = match drive.media {
        Media::Ssd => "SSD",
        Media::Hdd => "HDD",
        Media::Unknown => "unknown media",
    };
    let mut facts = format!(
        "{} {media}, {}",
        drive.bus,
        if drive.detachable {
            "detachable"
        } else {
            "fixed"
        }
    );
    if let Some(rpm) = drive.rotation_rpm.filter(|&rpm| rpm != 0) {
        facts.push_str(&format!(", {rpm} rpm"));
    }
    if drive.media == Media::Hdd {
        facts.push_str(": suited to cold or sequentially read data; prefer SSD for programs, build trees and active disk images");
    }
    if drive.detachable {
        facts.push_str(". Requires a connection for access");
    }
    facts
}

pub fn target_identity(drives: &[Drive]) -> u64 {
    let mut values: Vec<_> = drives
        .iter()
        .map(|drive| {
            (
                drive.letter.to_ascii_uppercase(),
                drive.volume_guid.to_ascii_uppercase(),
            )
        })
        .collect();
    values.sort_unstable();
    let mut hash = DefaultHasher::new();
    values.hash(&mut hash);
    hash.finish()
}

pub(super) fn excluded(letter: &str, exclude: &[String]) -> bool {
    exclude.iter().any(|item| letter.eq_ignore_ascii_case(item))
}

pub(super) fn candidates<'a>(
    drives: &'a [Drive],
    source: &str,
    exclude: &[String],
    requested: Option<&str>,
) -> Vec<&'a Drive> {
    let mut eligible: Vec<_> = drives
        .iter()
        .filter(|drive| {
            !excluded(&drive.letter, exclude)
                && (!drive.system
                    || requested.is_some_and(|target| target.eq_ignore_ascii_case(&drive.letter)))
                && !drive.letter.eq_ignore_ascii_case(source)
        })
        .collect();
    eligible.sort_unstable_by(|a, b| a.letter.cmp(&b.letter));
    eligible
}

pub(super) fn health_problem(drive: &Drive) -> Option<&'static str> {
    let health = drive.health.as_ref()?;
    if health.ok == Some(false) {
        Some("The destination device reports a failing health status.")
    } else if health.pending_sectors.unwrap_or(0) > 0 || health.reallocated_sectors.unwrap_or(0) > 0
    {
        Some("The destination device reports pending or reallocated sectors.")
    } else {
        None
    }
}

#[derive(Clone, Copy)]
pub(super) struct Destination<'a> {
    pub letter: &'a str,
    pub drive: Option<&'a Drive>,
    pub blocked_reason: Option<&'static str>,
}

impl Destination<'_> {
    pub fn has_stale_health(self) -> bool {
        let Some(drive) = self.drive else {
            return false;
        };
        device_info_age_s(drive).is_some_and(|age| age >= 86_400)
            && drive.health.as_ref().is_some_and(|health| {
                health.ok.is_some()
                    || health.pending_sectors.is_some()
                    || health.reallocated_sectors.is_some()
            })
    }

    pub fn json(self) -> Value {
        match self.drive {
            Some(drive) => {
                let detail = drive_json(drive);
                json!({
                    "letter": drive.letter, "volume_guid": drive.volume_guid,
                    "free": drive.free, "free_h": human(drive.free),
                    "filesystem": drive.filesystem, "detachable": drive.detachable,
                    "model": drive.model, "media": detail["media"], "bus": drive.bus, "health": detail["health"],
                    "device_info_observed_at": detail["device_info_observed_at"],
                    "device_info_age_s": detail["device_info_age_s"],
                })
            }
            None => json!({
                "letter": self.letter, "volume_guid": null, "free": null, "detachable": null,
                "model": null, "media": null, "bus": null, "health": null,
                "device_info_observed_at": null, "device_info_age_s": null,
            }),
        }
    }
}

pub(super) fn for_work<'a>(
    targets: &[&'a Drive],
    requested: Option<&'a str>,
    needs: u64,
    always_available: bool,
    require_ntfs: bool,
) -> Option<Destination<'a>> {
    let check = |drive: &'a Drive| {
        let blocked_reason = health_problem(drive)
            .or_else(|| {
                drive
                    .volume_guid
                    .is_empty()
                    .then_some("The destination volume GUID could not be verified.")
            })
            .or_else(|| {
                (drive.detachable && always_available)
                    .then_some("This subject depends on a continuously available volume.")
            })
            .or_else(|| {
                (drive.free < needs).then_some("The destination has insufficient free space.")
            })
            .or_else(|| {
                (require_ntfs && !drive.filesystem.eq_ignore_ascii_case("NTFS")).then_some(
                    "This method requires a destination that can preserve NTFS file metadata.",
                )
            });
        Destination {
            letter: &drive.letter,
            drive: Some(drive),
            blocked_reason,
        }
    };
    if let Some(letter) = requested {
        return Some(
            targets
                .iter()
                .find(|drive| drive.letter.eq_ignore_ascii_case(letter))
                .map_or(
                    Destination {
                        letter,
                        drive: None,
                        blocked_reason: Some(
                            "The requested destination is disconnected or unavailable.",
                        ),
                    },
                    |drive| check(drive),
                ),
        );
    }
    targets
        .iter()
        .map(|drive| check(drive))
        .find(|target| target.blocked_reason.is_none())
}

use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, SecondsFormat};
use serde_json::{json, Value};

use crate::index::{flags, Kind, Stat};

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

pub(crate) fn item_id(namespace: &str, key: impl Hash) -> String {
    let mut hash = xxhash_rust::xxh3::Xxh3::new();
    (namespace, key).hash(&mut hash);
    format!("{:016x}", hash.finish())
}

pub fn utc(seconds: i64) -> Option<String> {
    (seconds != 0)
        .then(|| DateTime::from_timestamp(seconds, 0))
        .flatten()
        .map(|time| time.to_rfc3339_opts(SecondsFormat::Secs, true))
}

#[cfg(windows)]
pub fn local_time(seconds: i64) -> Option<String> {
    use chrono::{Datelike, FixedOffset, NaiveDate, Timelike};
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::Time::SystemTimeToTzSpecificLocalTimeEx;

    let time = DateTime::from_timestamp(seconds, 0)?;
    let utc = SYSTEMTIME {
        wYear: time.year().try_into().ok()?,
        wMonth: time.month() as u16,
        wDayOfWeek: 0,
        wDay: time.day() as u16,
        wHour: time.hour() as u16,
        wMinute: time.minute() as u16,
        wSecond: time.second() as u16,
        wMilliseconds: 0,
    };
    let mut local = std::mem::MaybeUninit::<SYSTEMTIME>::uninit();
    if unsafe { SystemTimeToTzSpecificLocalTimeEx(std::ptr::null(), &utc, local.as_mut_ptr()) } == 0
    {
        return None;
    }
    let local = unsafe { local.assume_init() };
    let wall_time =
        NaiveDate::from_ymd_opt(local.wYear.into(), local.wMonth.into(), local.wDay.into())?
            .and_hms_opt(
                local.wHour.into(),
                local.wMinute.into(),
                local.wSecond.into(),
            )?;
    let offset = wall_time.and_utc().timestamp().checked_sub(seconds)?;
    let offset = FixedOffset::east_opt(offset.try_into().ok()?)?;
    Some(
        time.with_timezone(&offset)
            .to_rfc3339_opts(SecondsFormat::Secs, false),
    )
}

#[cfg(not(windows))]
pub fn local_time(seconds: i64) -> Option<String> {
    DateTime::from_timestamp(seconds, 0)
        .map(|time| time.to_rfc3339_opts(SecondsFormat::Secs, false))
}

pub fn age_days(seconds: i64, reference: i64) -> Option<u64> {
    (seconds != 0).then(|| reference.saturating_sub(seconds).max(0) as u64 / 86_400)
}

pub fn human(bytes: u64) -> String {
    let mut unit = 0;
    let mut scaled = bytes as f64;
    let units = ["B", "KB", "MB", "GB", "TB", "PB", "EB"];
    while scaled >= 1024.0 && unit + 1 < units.len() {
        scaled /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{scaled:.1} {}", units[unit])
    }
}

pub fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::File => "file",
        Kind::Dir => "dir",
        Kind::Link => "link",
    }
}

pub fn stat_json(stat: Stat, reference: i64) -> Value {
    let mut value = json!({
        "id": stat.id,
        "parent": stat.parent,
        "kind": kind_name(stat.kind),
        "flags": stat.flags,
        "logical": stat.logical,
        "logical_h": human(stat.logical),
        "allocated": stat.allocated,
        "allocated_h": human(stat.allocated),
        "reclaimable": stat.reclaimable,
        "reclaimable_h": human(stat.reclaimable),
        "files": stat.files,
        "dirs": stat.dirs,
        "created": utc(stat.created),
        "created_age_days": age_days(stat.created, reference),
        "modified": utc(stat.modified),
        "modified_age_days": age_days(stat.modified, reference),
        "newest": utc(stat.newest),
        "age_days": age_days(stat.newest, reference),
        "file_id": stat.file_id,
        "links": stat.links,
    });
    if stat.flags & flags::INCOMPLETE != 0 {
        value["incomplete"] = json!(true);
    }
    value
}
use std::hash::{Hash, Hasher};

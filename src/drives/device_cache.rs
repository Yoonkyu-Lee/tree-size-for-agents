use super::{Drive, Health};
use crate::job::storage;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::null_mut;
use std::time::{SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct DeviceInfo {
    at: i64,
    model: String,
    firmware: String,
    rotation_rpm: Option<u32>,
    health: Option<Health>,
}

impl DeviceInfo {
    pub(super) fn load(guid: &str) -> Option<Self> {
        let id = guid_key(guid)?;
        let (folder, _directories) = storage::app_folder("device-info", false).ok()?;
        read(&folder.join(format!("{id}.json")))
    }

    pub(super) fn updated(drive: &Drive, identity: bool, cached: Option<&Self>) -> Drive {
        let mut result = drive.clone();
        if !drive.model.is_empty()
            || !drive.firmware.is_empty()
            || drive.rotation_rpm.is_some()
            || drive.health.is_some()
        {
            result.device_info_observed_at = Some(now());
        }
        if let Some(cached) = cached.filter(|cached| {
            !identity || cached.model.is_empty() || drive.model.eq_ignore_ascii_case(&cached.model)
        }) {
            let mut used = false;
            if (!identity || drive.model.is_empty()) && !cached.model.is_empty() {
                result.model.clone_from(&cached.model);
                used = true;
            }
            if (!identity || drive.firmware.is_empty()) && !cached.firmware.is_empty() {
                result.firmware.clone_from(&cached.firmware);
                used = true;
            }
            if drive.bus != "Virtual"
                && (!identity || drive.rotation_rpm.is_none())
                && cached.rotation_rpm.is_some()
            {
                result.rotation_rpm = cached.rotation_rpm;
                used = true;
            }
            if drive.health.is_none() && cached.health.is_some() {
                result.health.clone_from(&cached.health);
                used = true;
            }
            if used {
                result.device_info_observed_at = Some(cached.at);
            }
        }
        result
    }

    pub(super) fn save(drive: &Drive, identity: bool) -> io::Result<()> {
        let Some(id) = guid_key(&drive.volume_guid) else {
            return Ok(());
        };
        let (folder, _directories) = storage::app_folder("device-info", true)?;
        let path = folder.join(format!("{id}.json"));
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(folder.join(format!("{id}.lock")))?;
        check_file(&lock)?;
        lock.lock()?;
        let at = now();
        let previous = read(&path);
        // A partial probe must not evict a usable SSD or HDD health observation.
        if previous.as_ref().is_some_and(|old| {
            old.at > at
                || (!identity && !old.model.is_empty())
                || (old.health.is_some()
                    && drive.health.is_none()
                    && old.model.eq_ignore_ascii_case(&drive.model))
        }) {
            return Ok(());
        }
        let info = Self {
            at,
            model: if identity {
                drive.model.clone()
            } else {
                String::new()
            },
            firmware: if identity {
                drive.firmware.clone()
            } else {
                String::new()
            },
            rotation_rpm: drive.rotation_rpm,
            health: drive.health.clone(),
        };
        let pending = folder.join(format!("{id}.pending"));
        match fs::remove_file(&pending) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&pending)?;
        file.write_all(&serde_json::to_vec(&info)?)?;
        drop(file);
        fs::rename(pending, path)
    }
}

pub(super) fn elevated() -> bool {
    let mut token = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut elevation = TOKEN_ELEVATION::default();
    let mut bytes = 0;
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut bytes,
        )
    };
    ok != 0 && elevation.TokenIsElevated != 0
}

fn read(path: &Path) -> Option<DeviceInfo> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    check_file(&file).ok()?;
    let mut data = Vec::new();
    file.take(4097).read_to_end(&mut data).ok()?;
    if data.len() > 4096 {
        return None;
    }
    serde_json::from_slice(&data).ok()
}

fn check_file(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other(
            "device cache entry must be a regular file",
        ));
    }
    Ok(())
}

fn guid_key(guid: &str) -> Option<String> {
    let guid = guid.to_ascii_lowercase();
    let id = guid.strip_prefix(r"\\?\volume{")?.strip_suffix("}\\")?;
    if id.len() != 36
        || !id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
    {
        return None;
    }
    Some(id.to_owned())
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drives::Media;

    #[test]
    fn cached_device_information_preserves_live_capacity() {
        let live = Drive {
            letter: "D:".into(),
            volume_guid: r"\\?\Volume{01234567-89ab-cdef-0123-456789ABCDEF}\".into(),
            label: "Example".into(),
            filesystem: "NTFS".into(),
            media: Media::Hdd,
            bus: "USB".into(),
            model: "USB bridge".into(),
            firmware: "Bridge firmware".into(),
            detachable: true,
            system: false,
            size: 2_000,
            free: 123,
            rotation_rpm: None,
            trim: None,
            health: None,
            device_info_observed_at: None,
        };
        let cached = DeviceInfo {
            at: 42,
            model: "Physical disk".into(),
            firmware: "Disk firmware".into(),
            rotation_rpm: Some(5400),
            health: Some(Health {
                ok: Some(true),
                ..Health::default()
            }),
        };
        let view = DeviceInfo::updated(&live, false, Some(&cached));
        assert_eq!(view.model, "Physical disk");
        assert_eq!(view.firmware, "Disk firmware");
        assert_eq!(view.rotation_rpm, Some(5400));
        assert_eq!(view.health.unwrap().ok, Some(true));
        assert_eq!(view.device_info_observed_at, Some(42));
        assert_eq!((view.size, view.free), (2_000, 123));
        assert_eq!(
            guid_key(&live.volume_guid).as_deref(),
            Some("01234567-89ab-cdef-0123-456789abcdef")
        );
        assert!(guid_key(r"\\?\Volume{..\outside}\").is_none());

        let virtual_drive = Drive {
            bus: "Virtual".into(),
            media: Media::Unknown,
            ..live
        };
        let view = DeviceInfo::updated(&virtual_drive, false, Some(&cached));
        assert_eq!(view.media, Media::Unknown);
        assert_eq!(view.rotation_rpm, None);
    }
}

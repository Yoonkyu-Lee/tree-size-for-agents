use super::device_cache::{self, DeviceInfo};
use super::{hardware, Drive, Media};
use std::io;
use std::ptr::null_mut;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};
use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    GetVolumeNameForVolumeMountPointW,
};
use windows_sys::Win32::System::SystemInformation::GetWindowsDirectoryW;

pub(super) fn list(excluded: &[String]) -> Result<Vec<Drive>, String> {
    list_with_deadline(excluded, true)
}

fn list_with_deadline(excluded: &[String], with_health: bool) -> Result<Vec<Drive>, String> {
    // Basic properties already in hand remain available when device firmware
    // takes longer to finish its SMART queries.
    let timeout = if with_health { 650 } else { 84 };
    let deadline = Instant::now() + Duration::from_millis(timeout);
    let mut mask = unsafe { GetLogicalDrives() };
    if mask == 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    for excluded in excluded {
        let letter = match excluded.as_bytes() {
            [letter] | [letter, b':'] | [letter, b':', b'\\' | b'/']
                if letter.is_ascii_alphabetic() =>
            {
                letter.to_ascii_uppercase()
            }
            _ => return Err(format!("invalid excluded drive: {excluded}")),
        };
        mask &= !(1 << (letter - b'A'));
    }
    let system = windows_letter();
    let elevated = device_cache::elevated();
    let probes = (0..26)
        .filter(|&bit| mask & (1 << bit) != 0)
        .map(|bit| request(bit, system == Some(b'A' + bit as u8), elevated))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(probes
        .iter()
        .filter_map(|probe| probe.wait(deadline, with_health))
        .collect())
}

#[derive(Default)]
struct Probe {
    state: Mutex<ProbeState>,
    ready: Condvar,
}

#[derive(Default)]
struct ProbeState {
    drive: Option<Drive>,
    basic: Option<Drive>,
    done: bool,
}

impl Probe {
    fn publish(&self, drive: &Drive) {
        self.state.lock().unwrap().drive = Some(drive.clone());
    }

    fn basic(&self, drive: &Drive) {
        self.state.lock().unwrap().basic = Some(drive.clone());
        self.ready.notify_all();
    }

    fn wait(&self, deadline: Instant, with_health: bool) -> Option<Drive> {
        let state = self.state.lock().unwrap();
        let (state, _) = self
            .ready
            .wait_timeout_while(
                state,
                deadline.saturating_duration_since(Instant::now()),
                |state| !state.done && (with_health || state.basic.is_none()),
            )
            .unwrap();
        if with_health {
            state.drive.clone()
        } else {
            state.basic.as_ref().or(state.drive.as_ref()).cloned()
        }
    }
}

// A slow USB request may finish after its caller's deadline. Share pending
// probes so concurrent or repeated calls do not queue more requests for it.
static PENDING: Mutex<[Weak<Probe>; 26]> = Mutex::new([const { Weak::new() }; 26]);

fn request(bit: usize, system: bool, elevated: bool) -> Result<Arc<Probe>, String> {
    let mut pending = PENDING.lock().unwrap();
    if let Some(probe) = pending[bit].upgrade() {
        if !probe.state.lock().unwrap().done {
            return Ok(probe);
        }
    }
    let probe = Arc::new(Probe::default());
    let worker = Arc::clone(&probe);
    std::thread::Builder::new()
        .spawn(move || {
            if let Some(mut drive) = describe(b'A' + bit as u8, system) {
                let cached = DeviceInfo::load(&drive.volume_guid);
                worker.publish(&DeviceInfo::updated(&drive, false, cached.as_ref()));
                let identified = hardware::describe(
                    &mut drive,
                    |drive| worker.basic(&DeviceInfo::updated(drive, true, None)),
                    |drive, identified| {
                        worker.publish(&DeviceInfo::updated(drive, identified, cached.as_ref()));
                    },
                );
                worker.publish(&DeviceInfo::updated(&drive, identified, cached.as_ref()));
                if elevated
                    && (identified || drive.health.is_some())
                    && crate::scan::windows::volume_guid(&drive.letter)
                        .is_ok_and(|current| current.eq_ignore_ascii_case(&drive.volume_guid))
                {
                    let _ = DeviceInfo::save(&drive, identified);
                }
            }
            worker.state.lock().unwrap().done = true;
            worker.ready.notify_all();
        })
        .map_err(|error| error.to_string())?;
    pending[bit] = Arc::downgrade(&probe);
    Ok(probe)
}

fn windows_letter() -> Option<u8> {
    let mut path = [0u16; 260];
    let len = unsafe { GetWindowsDirectoryW(path.as_mut_ptr(), path.len() as u32) } as usize;
    if !(3..path.len()).contains(&len) || path[1] != u16::from(b':') {
        return None;
    }
    let first = u8::try_from(path[0]).ok()?;
    first
        .is_ascii_alphabetic()
        .then(|| first.to_ascii_uppercase())
}

fn describe(letter: u8, system: bool) -> Option<Drive> {
    let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    let mut label = [0u16; 261];
    let mut fs = [0u16; 261];
    let mut volume_guid = [0u16; 64];
    if unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            null_mut(),
            null_mut(),
            null_mut(),
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    } == 0
    {
        return None;
    }
    if unsafe {
        GetVolumeNameForVolumeMountPointW(
            root.as_ptr(),
            volume_guid.as_mut_ptr(),
            volume_guid.len() as u32,
        )
    } == 0
    {
        volume_guid[0] = 0;
    }
    let (mut size, mut free) = (0, 0);
    if unsafe { GetDiskFreeSpaceExW(root.as_ptr(), null_mut(), &mut size, &mut free) } == 0 {
        return None;
    }
    const DRIVE_REMOVABLE: u32 = 2;
    Some(Drive {
        letter: format!("{}:", char::from(letter)),
        volume_guid: string(&volume_guid),
        label: string(&label),
        filesystem: string(&fs),
        media: Media::Unknown,
        bus: "Unknown".into(),
        model: String::new(),
        detachable: unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_REMOVABLE,
        system,
        size,
        free,
        firmware: String::new(),
        rotation_rpm: None,
        trim: None,
        health: None,
        device_info_observed_at: None,
    })
}

fn string(bytes: &[u16]) -> String {
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    String::from_utf16_lossy(&bytes[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_exclusion_is_rejected() {
        assert!(list(&["C:\\Windows".into()]).is_err());
    }

    #[test]
    #[ignore = "queries attached drive hardware; only C: and D: are selected"]
    fn c_and_d_hardware() {
        let exclude: Vec<_> = (b'A'..=b'Z')
            .filter(|letter| !matches!(letter, b'C' | b'D'))
            .map(|letter| format!("{}:", char::from(letter)))
            .collect();
        let start = std::time::Instant::now();
        let drives = crate::drives::list_excluding(&exclude).unwrap();
        eprintln!("drive list time: {:?}", start.elapsed());
        for drive in &drives {
            eprintln!("{drive:?}");
        }
        let c = drives.iter().find(|drive| drive.letter == "C:").unwrap();
        assert_eq!(c.media, Media::Ssd);
        assert_eq!(c.bus, "NVMe");
        assert!(c.system && !c.detachable);
        let d = drives.iter().find(|drive| drive.letter == "D:").unwrap();
        assert_eq!(d.media, Media::Hdd);
        assert_eq!(d.bus, "USB");
        assert!(d.detachable && !d.system);
        assert_eq!(drives.len(), 2);
    }

    #[test]
    #[ignore = "measures basic C: and D: hardware information without waiting for SMART"]
    fn c_and_d_basic_hardware() {
        let exclude: Vec<_> = (b'A'..=b'Z')
            .filter(|letter| !matches!(letter, b'C' | b'D'))
            .map(|letter| format!("{}:", char::from(letter)))
            .collect();
        let start = std::time::Instant::now();
        let drives = list_with_deadline(&exclude, false).unwrap();
        eprintln!("basic drive list time: {:?}", start.elapsed());
        assert_eq!(drives.len(), 2);
        assert!(drives.iter().all(|drive| drive.health.is_none()));
    }
}

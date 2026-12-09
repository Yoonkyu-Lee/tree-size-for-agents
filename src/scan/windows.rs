use crate::index::{flags, Kind};
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::size_of;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_NOT_ALL_ASSIGNED, INVALID_HANDLE_VALUE, LUID,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

pub(super) const SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
pub(super) const NO_FOLLOW: u32 =
    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OPEN_NO_RECALL;

pub(crate) fn volume_usage(volume: &str) -> io::Result<(u64, u64)> {
    local_volume(volume)?;
    let path = wide(&format!("{volume}\\"));
    let (mut size, mut free) = (0, 0);
    if unsafe { GetDiskFreeSpaceExW(path.as_ptr(), null_mut(), &mut size, &mut free) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((size, free))
}

pub(crate) fn volume_guid(volume: &str) -> io::Result<String> {
    local_volume(volume)?;
    let root = wide(&format!("{volume}\\"));
    let mut guid = [0u16; 64];
    let ok = unsafe {
        GetVolumeNameForVolumeMountPointW(root.as_ptr(), guid.as_mut_ptr(), guid.len() as u32)
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let end = guid
        .iter()
        .position(|&character| character == 0)
        .unwrap_or(guid.len());
    String::from_utf16(&guid[..end]).map_err(io::Error::other)
}

pub(crate) fn local_volume(volume: &str) -> io::Result<()> {
    if !matches!(volume.as_bytes(), [b'A'..=b'Z', b':']) {
        return Err(io::Error::from_raw_os_error(15));
    }
    let name = wide(volume);
    let mut target = [0u16; 1024];
    let length =
        unsafe { QueryDosDeviceW(name.as_ptr(), target.as_mut_ptr(), target.len() as u32) };
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    let prefix = "\\Device\\HarddiskVolume"
        .encode_utf16()
        .collect::<Vec<_>>();
    if !target.starts_with(&prefix) {
        return Err(io::Error::from_raw_os_error(15));
    }
    Ok(())
}

pub(super) fn allocation_unit(volume: &str) -> io::Result<u64> {
    let path = wide(&format!("{volume}\\"));
    let (mut sectors, mut bytes, mut free, mut total) = (0, 0, 0, 0);
    if unsafe {
        GetDiskFreeSpaceW(
            path.as_ptr(),
            &mut sectors,
            &mut bytes,
            &mut free,
            &mut total,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let cluster = u64::from(sectors) * u64::from(bytes);
    if cluster == 0 {
        return Err(io::Error::other("volume returned a zero allocation unit"));
    }
    Ok(cluster)
}

pub(super) fn wide(path: &str) -> Vec<u16> {
    path.encode_utf16().chain([0]).collect()
}

pub(super) fn root_handle(root: &str) -> io::Result<File> {
    local_volume(root)?;
    OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
        .share_mode(SHARE)
        .custom_flags(NO_FOLLOW)
        .open(format!(r"\\?\{root}\"))
}

pub(crate) fn volume_handle(volume: &str) -> io::Result<File> {
    volume_handle_with_flags(volume, 0)
}

pub(super) fn volume_handle_with_flags(volume: &str, flags: u32) -> io::Result<File> {
    local_volume(volume)?;
    OpenOptions::new()
        .read(true)
        .share_mode(SHARE)
        .custom_flags(flags)
        .open(format!(r"\\.\{volume}"))
}

pub(super) fn enable_backup_privilege() -> io::Result<()> {
    let mut token = null_mut();
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // A token is an owned Win32 handle and is closed by File's handle owner.
    let token = unsafe { File::from_raw_handle(token) };
    let mut luid = LUID::default();
    if unsafe { LookupPrivilegeValueW(null(), wide("SeBackupPrivilege").as_ptr(), &mut luid) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    if unsafe {
        AdjustTokenPrivileges(
            token.as_raw_handle(),
            0,
            &privileges,
            0,
            null_mut(),
            null_mut(),
        )
    } == 0
        || unsafe { GetLastError() } == ERROR_NOT_ALL_ASSIGNED
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn open_id(volume: &File, id: [u8; 16], access: u32) -> io::Result<File> {
    let mut descriptor = FILE_ID_DESCRIPTOR {
        dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: ExtendedFileIdType,
        Anonymous: FILE_ID_DESCRIPTOR_0 {
            ExtendedFileId: FILE_ID_128 { Identifier: id },
        },
    };
    if id[8..] == [0; 8] {
        descriptor.Type = FileIdType;
        descriptor.Anonymous.FileId = i64::from_le_bytes(id[..8].try_into().unwrap());
    }
    let handle = unsafe {
        OpenFileById(
            volume.as_raw_handle(),
            &descriptor,
            access,
            SHARE,
            null(),
            NO_FOLLOW,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_handle(handle) })
}

pub(super) fn info<T: Default>(file: &File, class: FILE_INFO_BY_HANDLE_CLASS) -> io::Result<T> {
    let mut value = T::default();
    let result = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            class,
            (&mut value as *mut T).cast(),
            size_of::<T>() as u32,
        )
    };
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(value)
    }
}

pub(super) fn kind(attributes: u32, tag: u32, directory: bool) -> Kind {
    const MOUNT_POINT: u32 = 0xa0000003;
    const SYMLINK: u32 = 0xa000000c;
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 && matches!(tag, MOUNT_POINT | SYMLINK) {
        Kind::Link
    } else if directory {
        Kind::Dir
    } else {
        Kind::File
    }
}

pub(super) fn stat_flags(attributes: u32) -> u32 {
    [
        (FILE_ATTRIBUTE_SPARSE_FILE, flags::SPARSE),
        (FILE_ATTRIBUTE_COMPRESSED, flags::COMPRESSED),
        (
            FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            flags::OFFLINE,
        ),
        (FILE_ATTRIBUTE_HIDDEN, flags::HIDDEN),
        (FILE_ATTRIBUTE_SYSTEM, flags::SYSTEM),
    ]
    .into_iter()
    .filter(|&(mask, _)| attributes & mask != 0)
    .fold(0, |bits, (_, flag)| bits | flag)
}

pub(super) fn unix_seconds(time: i64) -> i64 {
    if time <= 0 {
        0
    } else {
        time / 10_000_000 - 11_644_473_600
    }
}

pub(super) fn reason(error: &io::Error) -> &'static str {
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_DELETE_PENDING, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND,
    };
    match error.raw_os_error().map(|value| value as u32) {
        Some(ERROR_ACCESS_DENIED) => "access_denied",
        Some(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND | ERROR_DELETE_PENDING) => {
            "changed_during_scan"
        }
        _ => "io_error",
    }
}

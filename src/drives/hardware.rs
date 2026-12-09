use super::{smart, Drive, Media};
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Ioctl::*;
use windows_sys::Win32::System::IO::DeviceIoControl;

const SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

pub(super) fn describe(
    drive: &mut Drive,
    mut basic: impl FnMut(&Drive),
    mut progress: impl FnMut(&Drive, bool),
) -> bool {
    let Ok(volume) = device_handle(&format!(r"\\.\{}", drive.letter), false) else {
        return false;
    };
    let Some(disk) = single_disk(&volume) else {
        return false;
    };
    let path = format!(r"\\.\PhysicalDrive{disk}");
    let physical = device_handle(&path, false).ok();
    let device = physical.as_ref().unwrap_or(&volume);
    let descriptor = property(device, StorageDeviceProperty, 4096).ok();
    let details = descriptor
        .as_deref()
        .and_then(read::<STORAGE_DEVICE_DESCRIPTOR>);
    let adapter = property(device, StorageAdapterProperty, 1024).ok();
    let adapter = adapter
        .as_deref()
        .and_then(read::<STORAGE_ADAPTER_DESCRIPTOR>);
    let bus = match (
        details.map(|details| details.BusType),
        adapter.map(|adapter| i32::from(adapter.BusType)),
    ) {
        (_, Some(bus)) if bus == BusTypeUsb => BusTypeUsb,
        (Some(bus), _) if bus != BusTypeUnknown => bus,
        (_, Some(bus)) => bus,
        _ => BusTypeUnknown,
    };
    drive.bus = bus_name(bus).into();
    if let (Some(details), Some(descriptor)) = (details, descriptor.as_deref()) {
        let product = descriptor_string(descriptor, details.ProductIdOffset);
        let vendor = descriptor_string(descriptor, details.VendorIdOffset);
        drive.model = if vendor.is_empty()
            || vendor.eq_ignore_ascii_case("ATA")
            || product
                .to_ascii_lowercase()
                .starts_with(&vendor.to_ascii_lowercase())
        {
            product
        } else {
            format!("{vendor} {product}").trim().into()
        };
        drive.firmware = descriptor_string(descriptor, details.ProductRevisionOffset);
        drive.detachable |= details.RemovableMedia != 0;
    }
    drive.detachable |= [BusTypeUsb, BusTypeSd, BusTypeMmc, BusType1394].contains(&bus);
    let mut hotplug = [0; size_of::<STORAGE_HOTPLUG_INFO>()];
    if let Ok(length) = ioctl(device, IOCTL_STORAGE_GET_HOTPLUG_INFO, &[], &mut hotplug) {
        if let Some(info) = read::<STORAGE_HOTPLUG_INFO>(&hotplug[..length]) {
            drive.detachable |= info.DeviceHotplug != 0 || info.MediaRemovable != 0;
        }
    }
    let seek_penalty = property(device, StorageDeviceSeekPenaltyProperty, 32)
        .ok()
        .and_then(|data| read::<DEVICE_SEEK_PENALTY_DESCRIPTOR>(&data))
        .map(|seek| seek.IncursSeekPenalty != 0);
    drive.media = media_from_seek_penalty(bus, seek_penalty);
    drive.trim = property(device, StorageDeviceTrimProperty, 32)
        .ok()
        .and_then(|data| read::<DEVICE_TRIM_DESCRIPTOR>(&data))
        .map(|trim| trim.TrimEnabled != 0);
    if drive.media == Media::Ssd {
        drive.rotation_rpm.get_or_insert(0);
    }
    // USB storage descriptors can identify the bridge. Prefer ATA IDENTIFY
    // for the disk model when it is available.
    let descriptor_identity = bus != BusTypeUsb && !drive.model.is_empty();
    progress(drive, descriptor_identity);

    if bus == BusTypeNvme {
        basic(drive);
        drive.health = smart::nvme_health(device);
    } else if [BusTypeAta, BusTypeSata, BusTypeUsb].contains(&bus) {
        // These pass-through IOCTLs require a read/write handle. smart::ata
        // accepts only IDENTIFY, SMART READ DATA and SMART RETURN STATUS.
        if let Ok(pass) = device_handle(&path, true) {
            return smart::ata(
                &pass,
                bus == BusTypeUsb,
                drive,
                basic,
                |drive, identified| {
                    progress(drive, identified || descriptor_identity);
                },
            ) || descriptor_identity;
        } else {
            basic(drive);
        }
    } else {
        basic(drive);
    }
    descriptor_identity
}

fn media_from_seek_penalty(bus: STORAGE_BUS_TYPE, penalty: Option<bool>) -> Media {
    if bus == BusTypeVirtual || bus == BusTypeFileBackedVirtual {
        return Media::Unknown;
    }
    match penalty {
        Some(true) => Media::Hdd,
        Some(false) => Media::Ssd,
        None => Media::Unknown,
    }
}

#[test]
fn virtual_buses_do_not_reveal_the_backing_media_through_seek_penalty() {
    for bus in [BusTypeVirtual, BusTypeFileBackedVirtual] {
        for penalty in [None, Some(false), Some(true)] {
            assert_eq!(media_from_seek_penalty(bus, penalty), Media::Unknown);
        }
    }
    assert_eq!(media_from_seek_penalty(BusTypeSata, Some(true)), Media::Hdd);
    assert_eq!(
        media_from_seek_penalty(BusTypeNvme, Some(false)),
        Media::Ssd
    );
}

fn single_disk(volume: &File) -> Option<u32> {
    let mut buffer = vec![0; 16 * 1024];
    let length = ioctl(
        volume,
        IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
        &[],
        &mut buffer,
    )
    .ok()?;
    let bytes = buffer.get(..length)?;
    let count = read::<u32>(bytes)? as usize;
    let start = offset_of!(VOLUME_DISK_EXTENTS, Extents);
    let extent_size = size_of::<DISK_EXTENT>();
    let mut extents = bytes
        .get(start..start.checked_add(count.checked_mul(extent_size)?)?)?
        .chunks_exact(extent_size);
    let disk = read::<DISK_EXTENT>(extents.next()?)?.DiskNumber;
    extents
        .all(|extent| read::<DISK_EXTENT>(extent).is_some_and(|extent| extent.DiskNumber == disk))
        .then_some(disk)
}

fn device_handle(path: &str, pass: bool) -> io::Result<File> {
    let access = if pass {
        windows_sys::Win32::Foundation::GENERIC_READ | windows_sys::Win32::Foundation::GENERIC_WRITE
    } else {
        0
    };
    OpenOptions::new()
        .access_mode(access)
        .share_mode(SHARE)
        .open(path)
}

fn bus_name(bus: STORAGE_BUS_TYPE) -> &'static str {
    if bus == BusTypeNvme {
        "NVMe"
    } else if bus == BusTypeSata {
        "SATA"
    } else if bus == BusTypeUsb {
        "USB"
    } else if bus == BusTypeAta {
        "ATA"
    } else if bus == BusTypeScsi {
        "SCSI"
    } else if bus == BusTypeSas {
        "SAS"
    } else if bus == BusTypeRAID {
        "RAID"
    } else if bus == BusTypeSd {
        "SD"
    } else if bus == BusTypeMmc {
        "MMC"
    } else if bus == BusTypeiScsi {
        "iSCSI"
    } else if bus == BusType1394 {
        "IEEE1394"
    } else if bus == BusTypeVirtual || bus == BusTypeFileBackedVirtual {
        "Virtual"
    } else if bus == BusTypeSpaces {
        "Storage Spaces"
    } else {
        "Unknown"
    }
}

fn descriptor_string(bytes: &[u8], offset: u32) -> String {
    if offset == 0 {
        return String::new();
    }
    let Some(bytes) = bytes.get(offset as usize..) else {
        return String::new();
    };
    let Some(end) = bytes.iter().position(|&byte| byte == 0) else {
        return String::new();
    };
    String::from_utf8_lossy(&bytes[..end]).trim().into()
}

fn property(device: &File, property: STORAGE_PROPERTY_ID, size: usize) -> io::Result<Vec<u8>> {
    let mut input = [0; size_of::<STORAGE_PROPERTY_QUERY>()];
    input[..4].copy_from_slice(&property.to_le_bytes());
    let mut output = vec![0; size];
    let length = ioctl(device, IOCTL_STORAGE_QUERY_PROPERTY, &input, &mut output)?;
    output.truncate(length);
    Ok(output)
}

pub(super) fn ioctl(file: &File, code: u32, input: &[u8], output: &mut [u8]) -> io::Result<usize> {
    let (input_ptr, input_len) = if input.is_empty() {
        (null(), 0)
    } else {
        (input.as_ptr().cast(), input.len() as u32)
    };
    let mut done = 0;
    let result = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            code,
            input_ptr,
            input_len,
            output.as_mut_ptr().cast(),
            output.len() as u32,
            &mut done,
            null_mut(),
        )
    };
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    if done as usize > output.len() {
        return Err(io::Error::other("storage reply exceeds its buffer"));
    }
    Ok(done as usize)
}

/// Read a numeric Win32 storage descriptor, whose fields permit every bit pattern.
pub(super) fn read<T: Copy>(bytes: &[u8]) -> Option<T> {
    let prefix = bytes.get(..size_of::<T>())?;
    Some(unsafe { std::ptr::read_unaligned(prefix.as_ptr().cast()) })
}

use super::hardware::{ioctl, read};
use super::{Drive, Health, Media};
use std::fs::File;
use std::mem::{offset_of, size_of};
use std::os::windows::io::AsRawHandle;
use std::ptr::null_mut;
use windows_sys::Win32::Storage::IscsiDisc::*;
use windows_sys::Win32::System::Ioctl::*;
use windows_sys::Win32::System::IO::DeviceIoControl;

pub(super) fn nvme_health(device: &File) -> Option<Health> {
    const LOG_LENGTH: usize = 512;
    const DESCRIPTOR: usize = size_of::<STORAGE_PROTOCOL_DATA_DESCRIPTOR>();
    const SPECIFIC: usize = offset_of!(STORAGE_PROTOCOL_DATA_DESCRIPTOR, ProtocolSpecificData);
    for property in [
        StorageAdapterProtocolSpecificProperty,
        StorageDeviceProtocolSpecificProperty,
    ] {
        let mut input = vec![0; DESCRIPTOR + LOG_LENGTH];
        input[..4].copy_from_slice(&property.to_le_bytes());
        for (offset, value) in [
            (
                offset_of!(STORAGE_PROTOCOL_SPECIFIC_DATA, ProtocolType),
                ProtocolTypeNvme as u32,
            ),
            (
                offset_of!(STORAGE_PROTOCOL_SPECIFIC_DATA, DataType),
                NVMeDataTypeLogPage as u32,
            ),
            (
                offset_of!(STORAGE_PROTOCOL_SPECIFIC_DATA, ProtocolDataRequestValue),
                2,
            ),
            (
                offset_of!(STORAGE_PROTOCOL_SPECIFIC_DATA, ProtocolDataOffset),
                size_of::<STORAGE_PROTOCOL_SPECIFIC_DATA>() as u32,
            ),
            (
                offset_of!(STORAGE_PROTOCOL_SPECIFIC_DATA, ProtocolDataLength),
                LOG_LENGTH as u32,
            ),
        ] {
            input[SPECIFIC + offset..SPECIFIC + offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        let mut output = vec![0; input.len()];
        let Ok(length) = ioctl(device, IOCTL_STORAGE_QUERY_PROPERTY, &input, &mut output) else {
            continue;
        };
        let Some(descriptor) = read::<STORAGE_PROTOCOL_DATA_DESCRIPTOR>(&output[..length]) else {
            continue;
        };
        let data = descriptor.ProtocolSpecificData;
        if descriptor.Version as usize != DESCRIPTOR
            || descriptor.Size as usize != DESCRIPTOR
            || data.ProtocolType != ProtocolTypeNvme
            || data.ProtocolDataOffset < size_of::<STORAGE_PROTOCOL_SPECIFIC_DATA>() as u32
            || data.ProtocolDataLength < LOG_LENGTH as u32
        {
            continue;
        }
        let offset = SPECIFIC + data.ProtocolDataOffset as usize;
        if let Some(log) = output[..length].get(offset..offset.saturating_add(LOG_LENGTH)) {
            return nvme_log(log);
        }
    }
    None
}

fn nvme_log(log: &[u8]) -> Option<Health> {
    let temperature = u16::from_le_bytes(log.get(1..3)?.try_into().ok()?);
    let counter = |offset| {
        log.get(offset..offset + 16)
            .and_then(|value| Some(u128::from_le_bytes(value.try_into().ok()?)))
    };
    Some(Health {
        ok: Some(*log.first()? == 0),
        temperature_c: u32::from(temperature).checked_sub(273),
        power_on_hours: counter(128).and_then(|value| u64::try_from(value).ok()),
        wear_percent: Some(u32::from(*log.get(5)?)),
        written_bytes: counter(48)
            .and_then(|value| value.checked_mul(512_000))
            .and_then(|value| u64::try_from(value).ok()),
        ..Health::default()
    })
}

pub(super) fn ata(
    device: &File,
    usb: bool,
    drive: &mut Drive,
    mut basic: impl FnMut(&Drive),
    mut progress: impl FnMut(&Drive, bool),
) -> bool {
    let request = |command| {
        if usb {
            sat(device, command)
        } else {
            native_ata(device, command)
        }
    };
    let identify = request(AtaRead::Identify).and_then(|reply| reply.data);
    let mut identified = false;
    if let Some(identify) = identify.as_ref() {
        let word = |n: usize| u16::from_le_bytes([identify[n * 2], identify[n * 2 + 1]]);
        let model = identify_string(identify, 27, 20);
        let firmware = identify_string(identify, 23, 4);
        if !model.is_empty() {
            drive.model = model;
            identified = true;
        }
        if !firmware.is_empty() {
            drive.firmware = firmware;
        }
        update_rotation(drive, word(217));
        if word(169) != u16::MAX && word(80) != 0 && word(80) != u16::MAX {
            drive.trim = Some(word(169) & 1 != 0);
        }
    } else if usb {
        // Some bridges translate standard SCSI INQUIRY but reject ATA commands.
        let mut cdb = [0; 16];
        cdb[0] = 0x12; // INQUIRY
        cdb[1] = 1; // Vital Product Data
        cdb[2] = 0xb1; // Block Device Characteristics
        cdb[4] = 64;
        if let Some(reply) = scsi(device, cdb, 6, 64) {
            if reply.status == 0 && reply.length >= 6 && reply.data[1] == 0xb1 {
                update_rotation(drive, u16::from_be_bytes([reply.data[4], reply.data[5]]));
            }
        }
    }
    basic(drive);
    progress(drive, identified);
    if usb && identify.is_none() {
        return identified;
    }
    let data = request(AtaRead::SmartData).and_then(|reply| reply.data);
    if let Some(data) = &data {
        let health = ata_health(data, &drive.model, drive.media);
        if ata_reported(&health) {
            drive.health = Some(health);
            progress(drive, identified);
        }
    }
    let status = || request(AtaRead::SmartStatus).and_then(|reply| reply.status);
    let ok = status().or_else(status);
    if let Some(ok) = ok {
        drive.health.get_or_insert_with(Health::default).ok = Some(ok);
    }
    identified
}

fn ata_reported(health: &Health) -> bool {
    health.temperature_c.is_some()
        || health.power_on_hours.is_some()
        || health.reallocated_sectors.is_some()
        || health.pending_sectors.is_some()
}

fn update_rotation(drive: &mut Drive, word: u16) {
    match word {
        1 => {
            drive.rotation_rpm = Some(0);
            drive.media = Media::Ssd;
        }
        0x401..=0xfffe => {
            drive.rotation_rpm = Some(u32::from(word));
            drive.media = Media::Hdd;
        }
        _ => (),
    }
}

fn identify_string(data: &[u8; 512], start: usize, words: usize) -> String {
    let bytes = data[start * 2..(start + words) * 2]
        .chunks_exact(2)
        .flat_map(|pair| [pair[1], pair[0]])
        .collect::<Vec<_>>();
    String::from_utf8_lossy(&bytes)
        .trim_matches(|c: char| c.is_ascii_whitespace() || c == '\0')
        .into()
}

fn ata_health(data: &[u8; 512], model: &str, media: Media) -> Health {
    let mut health = Health::default();
    let model = model.to_ascii_uppercase();
    let seagate = model
        .strip_prefix("ST")
        .is_some_and(|name| name.as_bytes().first().is_some_and(u8::is_ascii_digit));
    let western_digital = model.starts_with("WDC ")
        || model.starts_with("WD ")
        || model.starts_with("WESTERN DIGITAL ");
    // ATA delegates SMART attribute semantics to the firmware. These
    // mappings apply to Seagate and Western Digital HDDs.
    if media != Media::Hdd
        || !(seagate || western_digital)
        || data.iter().fold(0u8, |sum, &byte| sum.wrapping_add(byte)) != 0
    {
        return health;
    }
    for attr in data[2..362].chunks_exact(12) {
        let mut raw = [0u8; 8];
        raw[..6].copy_from_slice(&attr[5..11]);
        let value = u64::from_le_bytes(raw);
        match attr[0] {
            5 => health.reallocated_sectors = Some(value),
            9 if seagate => {
                // Seagate uses the remaining bytes for time within the hour.
                health.power_on_hours =
                    Some(u64::from(u32::from_le_bytes(raw[..4].try_into().unwrap())));
            }
            9 => health.power_on_hours = Some(value),
            194 if (1..=127).contains(&raw[0]) => health.temperature_c = Some(u32::from(raw[0])),
            197 => health.pending_sectors = Some(value),
            _ => (),
        }
    }
    health
}

#[derive(Clone, Copy)]
enum AtaRead {
    Identify,
    SmartData,
    SmartStatus,
}

impl AtaRead {
    fn registers(self) -> [u8; 8] {
        match self {
            Self::Identify => [0, 1, 0, 0, 0, 0, 0xec, 0],
            Self::SmartData => [0xd0, 1, 0, 0x4f, 0xc2, 0, 0xb0, 0],
            Self::SmartStatus => [0xda, 0, 0, 0x4f, 0xc2, 0, 0xb0, 0],
        }
    }
    fn transfers_data(self) -> bool {
        !matches!(self, Self::SmartStatus)
    }
}

struct AtaReply {
    data: Option<[u8; 512]>,
    status: Option<bool>,
}

fn native_ata(device: &File, request: AtaRead) -> Option<AtaReply> {
    const HEADER: usize = size_of::<ATA_PASS_THROUGH_EX>();
    let data_len = if request.transfers_data() { 512 } else { 0 };
    let mut buffer = vec![0u8; HEADER + data_len];
    let header = ATA_PASS_THROUGH_EX {
        Length: HEADER as u16,
        AtaFlags: (ATA_FLAGS_DRDY_REQUIRED | if data_len == 0 { 0 } else { ATA_FLAGS_DATA_IN })
            as u16,
        DataTransferLength: data_len as u32,
        TimeOutValue: 2,
        DataBufferOffset: if data_len == 0 { 0 } else { HEADER },
        CurrentTaskFile: request.registers(),
        ..Default::default()
    };
    let length = pass_through(device, IOCTL_ATA_PASS_THROUGH, header, HEADER, &mut buffer)?;
    let result = read::<ATA_PASS_THROUGH_EX>(&buffer[..length])?;
    let registers = result.CurrentTaskFile;
    if registers[6] & 0x21 != 0 {
        return None;
    }
    if request.transfers_data() {
        if result.DataTransferLength < 512 {
            return None;
        }
        let data = buffer[..length]
            .get(HEADER..HEADER + 512)?
            .try_into()
            .ok()?;
        Some(AtaReply {
            data: Some(data),
            status: None,
        })
    } else {
        Some(AtaReply {
            data: None,
            status: smart_status(registers[3], registers[4]),
        })
    }
}

fn sat(device: &File, request: AtaRead) -> Option<AtaReply> {
    let tf = request.registers();
    let mut cdb = [0; 16];
    cdb[0] = 0x85; // ATA PASS-THROUGH (16)
    cdb[1] = if request.transfers_data() {
        4 << 1
    } else {
        3 << 1
    };
    cdb[2] = if request.transfers_data() { 0x0e } else { 0x20 };
    cdb[4] = tf[0];
    cdb[6] = tf[1];
    cdb[8] = tf[2];
    cdb[10] = tf[3];
    cdb[12] = tf[4];
    cdb[13] = tf[5];
    cdb[14] = tf[6];
    let reply = scsi(
        device,
        cdb,
        16,
        if request.transfers_data() { 512 } else { 0 },
    )?;
    let sense = ata_sense(&reply.sense);
    if reply.status != 0 && sense.is_none_or(|ata| ata[13] & 0x21 != 0) {
        return None;
    }
    if request.transfers_data() {
        if reply.length < 512 {
            return None;
        }
        Some(AtaReply {
            data: Some(reply.data),
            status: None,
        })
    } else {
        let status = sense.and_then(|ata| smart_status(ata[9], ata[11]));
        Some(AtaReply { data: None, status })
    }
}

fn smart_status(low: u8, high: u8) -> Option<bool> {
    match (low, high) {
        (0x4f, 0xc2) => Some(true),
        (0xf4, 0x2c) => Some(false),
        _ => None,
    }
}

fn ata_sense(sense: &[u8]) -> Option<&[u8]> {
    if !matches!(sense.first(), Some(0x72 | 0x73)) {
        return None;
    }
    let end = 8 + usize::from(*sense.get(7)?);
    let mut descriptors = sense.get(8..end)?;
    while descriptors.len() >= 2 {
        let length = 2 + usize::from(descriptors[1]);
        let descriptor = descriptors.get(..length)?;
        if descriptor[0] == 9 && length >= 14 {
            return Some(descriptor);
        }
        descriptors = &descriptors[length..];
    }
    None
}

struct ScsiReply {
    status: u8,
    sense: [u8; 64],
    data: [u8; 512],
    length: usize,
}

fn scsi(device: &File, cdb: [u8; 16], cdb_len: u8, data_len: usize) -> Option<ScsiReply> {
    const HEADER: usize = size_of::<SCSI_PASS_THROUGH>();
    const SENSE: usize = HEADER + 64;
    let mut buffer = vec![0u8; SENSE + data_len];
    let header = SCSI_PASS_THROUGH {
        Length: HEADER as u16,
        CdbLength: cdb_len,
        SenseInfoLength: 64,
        DataIn: if data_len == 0 {
            SCSI_IOCTL_DATA_UNSPECIFIED
        } else {
            SCSI_IOCTL_DATA_IN
        } as u8,
        DataTransferLength: data_len as u32,
        TimeOutValue: 2,
        DataBufferOffset: if data_len == 0 { 0 } else { SENSE },
        SenseInfoOffset: HEADER as u32,
        Cdb: cdb,
        ..Default::default()
    };
    let returned = pass_through(
        device,
        IOCTL_SCSI_PASS_THROUGH,
        header,
        buffer.len(),
        &mut buffer,
    )?;
    let result = read::<SCSI_PASS_THROUGH>(&buffer[..returned])?;
    let length = (result.DataTransferLength as usize)
        .min(returned.saturating_sub(SENSE))
        .min(data_len);
    let mut data = [0; 512];
    if length != 0 {
        data[..length].copy_from_slice(buffer.get(SENSE..SENSE + length)?);
    }
    Some(ScsiReply {
        status: result.ScsiStatus,
        sense: buffer[HEADER..SENSE].try_into().ok()?,
        data,
        length,
    })
}

fn pass_through<T: Copy>(
    device: &File,
    code: u32,
    header: T,
    input: usize,
    buffer: &mut [u8],
) -> Option<usize> {
    if buffer.len() < size_of::<T>() {
        return None;
    }
    let ptr = buffer.as_mut_ptr();
    // The only accepted headers are the numeric ATA/SCSI pass-through structures.
    unsafe {
        std::ptr::write_unaligned(ptr.cast(), header);
    }
    let mut returned = 0;
    let ok = unsafe {
        DeviceIoControl(
            device.as_raw_handle(),
            code,
            ptr.cast(),
            input as u32,
            ptr.cast(),
            buffer.len() as u32,
            &mut returned,
            null_mut(),
        )
    };
    (ok != 0 && returned as usize <= buffer.len()).then_some(returned as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_nvme_health_counters() {
        let mut log = [0; 512];
        log[0] = 4;
        log[1..3].copy_from_slice(&313u16.to_le_bytes());
        log[5] = 32;
        log[48..64].copy_from_slice(&9u128.to_le_bytes());
        log[128..144].copy_from_slice(&71u128.to_le_bytes());
        let health = nvme_log(&log).unwrap();
        assert_eq!(health.ok, Some(false));
        assert_eq!(health.temperature_c, Some(40));
        assert_eq!(health.wear_percent, Some(32));
        assert_eq!(health.written_bytes, Some(4_608_000));
        assert_eq!(health.power_on_hours, Some(71));
    }
}

use super::{invalid, win, Aligned, Mft};
use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, FILE_FLAG_OVERLAPPED};
use windows_sys::Win32::System::Threading::CreateEventW;
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED, OVERLAPPED_0_0};

pub(super) struct ReadAhead {
    volumes: Vec<File>,
    slots: Vec<Request>,
    next_slot: usize,
    next_offset: u64,
}

impl ReadAhead {
    pub(super) fn new(
        volume: &str,
        mft: &Mft,
        bytes: usize,
        depth: usize,
        flags: u32,
        independent: bool,
    ) -> io::Result<Self> {
        if !(2..=16).contains(&depth)
            || bytes % mft.cluster != 0
            || mft.cluster % mft.record_size != 0
            || mft.valid % mft.sector as u64 != 0
        {
            return Err(invalid(
                "unsupported geometry for the read-ahead experiment",
            ));
        }
        let mut reader = Self {
            volumes: (0..if independent { depth } else { 1 })
                .map(|_| win::volume_handle_with_flags(volume, FILE_FLAG_OVERLAPPED | flags))
                .collect::<io::Result<_>>()?,
            slots: (0..depth)
                .map(|_| Request::new(bytes, mft.alignment))
                .collect::<io::Result<_>>()?,
            next_slot: 0,
            next_offset: 0,
        };
        for index in 0..depth {
            reader.submit(mft, index)?;
        }
        Ok(reader)
    }

    pub(super) fn next(&mut self, mft: &Mft) -> io::Result<&mut [u8]> {
        let slot = self.next_slot;
        let handle = self.handle(slot);
        let previous = (slot + self.slots.len() - 1) % self.slots.len();
        if !self.slots[previous].pending {
            self.submit(mft, previous)?;
        }
        self.next_slot = (slot + 1) % self.slots.len();
        let request = &mut self.slots[slot];
        if !request.pending {
            return Err(invalid("read-ahead ended before the MFT"));
        }
        request.wait(handle)?;
        Ok(&mut request.buffer.bytes()[..request.length])
    }

    fn submit(&mut self, mft: &Mft, slot: usize) -> io::Result<()> {
        if self.next_offset >= mft.valid {
            return Ok(());
        }
        let handle = self.handle(slot);
        let request = &mut self.slots[slot];
        let length = (mft.valid - self.next_offset).min(request.buffer.length as u64) as usize;
        let (offset, length) = mft.physical_region(self.next_offset, length)?;
        if length == 0 || length % mft.record_size != 0 {
            return Err(invalid(
                "read-ahead block does not end at a record boundary",
            ));
        }
        request.submit(handle, offset, length)?;
        self.next_offset += length as u64;
        Ok(())
    }

    fn handle(&self, slot: usize) -> HANDLE {
        self.volumes[slot % self.volumes.len()].as_raw_handle()
    }
}

impl Drop for ReadAhead {
    fn drop(&mut self) {
        for (slot, request) in self
            .slots
            .iter_mut()
            .enumerate()
            .filter(|(_, request)| request.pending)
        {
            let handle = self.volumes[slot % self.volumes.len()].as_raw_handle();
            // The kernel can still access both allocations until completion.
            unsafe { CancelIoEx(handle, request.overlapped.as_ref()) };
            let _ = request.wait(handle);
        }
    }
}

struct Request {
    buffer: Aligned,
    event: OwnedHandle,
    overlapped: Box<OVERLAPPED>,
    pending: bool,
    length: usize,
}

impl Request {
    fn new(bytes: usize, alignment: usize) -> io::Result<Self> {
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            buffer: Aligned::new(bytes, alignment),
            event: unsafe { OwnedHandle::from_raw_handle(event) },
            overlapped: Box::new(OVERLAPPED::default()),
            pending: false,
            length: 0,
        })
    }

    fn submit(&mut self, handle: HANDLE, offset: u64, length: usize) -> io::Result<()> {
        *self.overlapped = OVERLAPPED {
            hEvent: self.event.as_raw_handle(),
            ..Default::default()
        };
        self.overlapped.Anonymous.Anonymous = OVERLAPPED_0_0 {
            Offset: offset as u32,
            OffsetHigh: (offset >> 32) as u32,
        };
        self.length = length;
        let result = unsafe {
            ReadFile(
                handle,
                self.buffer.bytes().as_mut_ptr(),
                length as u32,
                null_mut(),
                self.overlapped.as_mut(),
            )
        };
        if result == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(error);
            }
        }
        self.pending = true;
        Ok(())
    }

    fn wait(&mut self, handle: HANDLE) -> io::Result<()> {
        let mut bytes = 0;
        let result =
            unsafe { GetOverlappedResult(handle, self.overlapped.as_ref(), &mut bytes, 1) };
        self.pending = false;
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
        if bytes as usize != self.length {
            return Err(invalid("short overlapped read"));
        }
        Ok(())
    }
}

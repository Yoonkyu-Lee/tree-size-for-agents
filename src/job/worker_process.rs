use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, InitializeProcThreadAttributeList,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject, DETACHED_PROCESS,
    EXTENDED_STARTUPINFO_PRESENT, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW,
};

pub(super) struct Worker {
    pub(super) handle: OwnedHandle,
    pub(super) pid: u32,
}

impl Worker {
    pub(super) fn terminate(&self) {
        let handle = self.handle.as_raw_handle();
        // The parent could not record this worker's ownership. Stop this exact
        // child before its process handle is closed.
        if unsafe { TerminateProcess(handle, 1) } != 0 {
            unsafe { WaitForSingleObject(handle, 1000) };
        }
    }
}

pub(super) fn spawn(volume: &str, backend: &str, id: &str) -> io::Result<Worker> {
    let executable = std::env::current_exe()?;
    let executable: Vec<u16> = executable.as_os_str().encode_wide().chain([0]).collect();
    // The filename may contain spaces. Volume, backend, and ID are validated
    // tokens supplied by the job module, so they need no shell escaping.
    let mut command_line: Vec<u16> = [u16::from(b'"')]
        .into_iter()
        .chain(executable[..executable.len() - 1].iter().copied())
        .chain(format!("\" __scan {volume} {backend} {id}").encode_utf16())
        .chain([0])
        .collect();
    let nul = open_nul()?;
    let nul_handle = nul.as_raw_handle();
    let handles = [nul_handle];
    let mut attributes = HandleList::new(&handles)?;
    let startup = STARTUPINFOEXW {
        StartupInfo: STARTUPINFOW {
            cb: size_of::<STARTUPINFOEXW>() as u32,
            dwFlags: STARTF_USESTDHANDLES,
            hStdInput: nul_handle,
            hStdOutput: nul_handle,
            hStdError: nul_handle,
            ..Default::default()
        },
        lpAttributeList: attributes.as_mut_ptr(),
    };
    let mut process = PROCESS_INFORMATION::default();
    // STARTF_USESTDHANDLES requires inheritance. The explicit list limits it
    // to NUL, even if the caller has other inheritable handles to its pipes.
    let created = unsafe {
        CreateProcessW(
            executable.as_ptr(),
            command_line.as_mut_ptr(),
            null(),
            null(),
            1,
            DETACHED_PROCESS | EXTENDED_STARTUPINFO_PRESENT,
            null(),
            null(),
            &startup.StartupInfo,
            &mut process,
        )
    };
    if created == 0 {
        return Err(io::Error::last_os_error());
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(process.hProcess) };
    let _thread = unsafe { OwnedHandle::from_raw_handle(process.hThread) };
    Ok(Worker {
        handle,
        pid: process.dwProcessId,
    })
}

fn open_nul() -> io::Result<OwnedHandle> {
    let name = [u16::from(b'N'), u16::from(b'U'), u16::from(b'L'), 0];
    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &security,
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

struct HandleList<'a> {
    storage: Vec<usize>,
    _handles: &'a [HANDLE; 1],
}

impl<'a> HandleList<'a> {
    fn new(handles: &'a [HANDLE; 1]) -> io::Result<Self> {
        let mut size = 0;
        // The null-buffer call reports the size needed for an attribute list.
        unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size) };
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        if unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 1, 0, &mut size)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut list = Self {
            storage,
            _handles: handles,
        };
        let updated = unsafe {
            UpdateProcThreadAttribute(
                list.as_mut_ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                size_of::<[HANDLE; 1]>(),
                null_mut(),
                null(),
            )
        };
        if updated == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(list)
    }

    fn as_mut_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.storage.as_mut_ptr().cast()
    }
}

impl Drop for HandleList<'_> {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.as_mut_ptr()) };
    }
}

use super::{Options, Reply};
use serde_json::json;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    LocalFree, ERROR_NO_DATA, ERROR_PIPE_CONNECTED, ERROR_PIPE_LISTENING, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::*;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_GENERIC_READ, FILE_WRITE_DATA, PIPE_ACCESS_DUPLEX,
    SECURITY_IDENTIFICATION,
};
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, PIPE_NOWAIT,
    PIPE_REJECT_REMOTE_CLIENTS,
};
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetShellWindow, GetWindowThreadProcessId, SW_SHOWNORMAL,
};

const HIGH: u32 = 0x3000;

pub(super) fn serve(options: Options) -> io::Result<i32> {
    let own = process_token(unsafe { GetCurrentProcess() }, TOKEN_QUERY)?;
    if !ordinary(&own)? {
        if options.launch_id.is_some() {
            return Err(io::Error::other("The server child is still elevated."));
        }
        return launch(&options, &own);
    }
    let mut handshake = options
        .launch_id
        .as_deref()
        .map(|id| {
            OpenOptions::new()
                .access_mode(FILE_GENERIC_READ | FILE_WRITE_DATA)
                .security_qos_flags(SECURITY_IDENTIFICATION)
                .open(pipe_name(id))
        })
        .transpose()?;
    let start = (|| {
        let token = secret()?;
        let listener = super::bind(options.port)?;
        let port = listener.local_addr()?.port();
        let url = format!("http://127.0.0.1:{port}/#{token}");
        Ok::<_, io::Error>((listener, token, url))
    })();
    match start {
        Ok((listener, token, url)) => {
            announce(
                handshake.take(),
                json!({"ok": true, "url": url}).to_string().into_bytes(),
            )?;
            if !options.no_open {
                open_browser(&url);
            }
            super::serve(listener, token, options.exclude)?;
            Ok(0)
        }
        Err(error) if handshake.is_some() => {
            announce(
                handshake,
                Reply::error(
                    super::HttpStatus::InternalServerError,
                    "INTERNAL",
                    &error.to_string(),
                )
                .body,
            )?;
            Ok(1)
        }
        Err(error) => Err(error),
    }
}

fn announce(pipe: Option<File>, mut bytes: Vec<u8>) -> io::Result<()> {
    bytes.push(b'\n');
    match pipe {
        Some(mut pipe) => {
            pipe.write_all(&bytes)?;
            let mut acknowledged = [0];
            pipe.read_exact(&mut acknowledged)?;
            if acknowledged != [1] {
                return Err(io::Error::other(
                    "The launcher did not accept the server announcement.",
                ));
            }
            Ok(())
        }
        None => io::stdout().lock().write_all(&bytes),
    }
}

fn secret() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    crate::journal::random_bytes(&mut bytes)?;
    Ok(format!("{:032x}", u128::from_ne_bytes(bytes)))
}

fn process_token(process: HANDLE, access: TOKEN_ACCESS_MASK) -> io::Result<OwnedHandle> {
    let mut token = null_mut();
    if unsafe { OpenProcessToken(process, access, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    owned(token)
}

fn token_data(token: &OwnedHandle, class: TOKEN_INFORMATION_CLASS) -> io::Result<Vec<usize>> {
    let mut bytes = 0;
    unsafe { GetTokenInformation(token.as_raw_handle(), class, null_mut(), 0, &mut bytes) };
    if bytes == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            class,
            buffer.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(buffer)
}

fn ordinary(token: &OwnedHandle) -> io::Result<bool> {
    let elevation = token_data(token, TokenElevation)?;
    let elevated = unsafe { (*elevation.as_ptr().cast::<TOKEN_ELEVATION>()).TokenIsElevated != 0 };
    let integrity = token_data(token, TokenIntegrityLevel)?;
    let sid = unsafe {
        (*integrity.as_ptr().cast::<TOKEN_MANDATORY_LABEL>())
            .Label
            .Sid
    };
    if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
        return Err(io::Error::other(
            "The process token has no valid integrity SID.",
        ));
    }
    let count = unsafe { *GetSidSubAuthorityCount(sid) };
    if count == 0 {
        return Err(io::Error::other(
            "The process token has no integrity level.",
        ));
    }
    let rid = unsafe { *GetSidSubAuthority(sid, u32::from(count) - 1) };
    Ok(!elevated && rid < HIGH)
}

fn same_user(left: &OwnedHandle, right: &OwnedHandle) -> io::Result<bool> {
    let left = token_data(left, TokenUser)?;
    let right = token_data(right, TokenUser)?;
    let sid = |data: &[usize]| unsafe { (*data.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    Ok(unsafe { EqualSid(sid(&left), sid(&right)) } != 0)
}

fn desktop_process(own: &OwnedHandle) -> io::Result<OwnedHandle> {
    let mut pid = 0;
    let shell = unsafe { GetShellWindow() };
    if shell.is_null() || unsafe { GetWindowThreadProcessId(shell, &mut pid) } == 0 {
        return Err(io::Error::other(
            "A non-elevated desktop token is unavailable.",
        ));
    }
    let process = owned(unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_CREATE_PROCESS,
            0,
            pid,
        )
    })?;
    let token = process_token(process.as_raw_handle(), TOKEN_QUERY)?;
    if ordinary(&token)? && same_user(own, &token)? {
        Ok(process)
    } else {
        Err(io::Error::other(
            "The desktop token is elevated or belongs to another user.",
        ))
    }
}

struct DesktopAttributes<'a> {
    storage: Vec<usize>,
    _process: &'a HANDLE,
}

impl<'a> DesktopAttributes<'a> {
    fn new(process: &'a HANDLE) -> io::Result<Self> {
        let mut bytes = 0;
        unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes) };
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        if unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 1, 0, &mut bytes)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut attributes = Self {
            storage,
            _process: process,
        };
        if unsafe {
            UpdateProcThreadAttribute(
                attributes.raw(),
                0,
                PROC_THREAD_ATTRIBUTE_PARENT_PROCESS as usize,
                (process as *const HANDLE).cast(),
                size_of::<HANDLE>(),
                null_mut(),
                null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(attributes)
    }

    fn raw(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.storage.as_mut_ptr().cast()
    }
}

impl Drop for DesktopAttributes<'_> {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.raw()) };
    }
}

fn kill_on_close() -> io::Result<OwnedHandle> {
    let job = owned(unsafe { CreateJobObjectW(null(), null()) })?;
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
    let ok = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(job)
    }
}

fn launch(options: &Options, own: &OwnedHandle) -> io::Result<i32> {
    let desktop = desktop_process(own)
        .map_err(|error| io::Error::other(format!("Could not lower server privileges: {error}")))?;
    let id = secret()?;
    let job = kill_on_close()?;
    let mut pipe = handshake_pipe(&id, own)?;
    let executable = std::env::current_exe()?;
    let mut command: Vec<_> = wide("\"");
    command.pop();
    command.extend(executable.as_os_str().encode_wide());
    let mut args = format!("\" serve --port {} --launch-id {id}", options.port);
    if options.no_open {
        args.push_str(" --no-open");
    }
    for volume in &options.exclude {
        args.push_str(" --exclude ");
        args.push_str(volume);
    }
    command.extend(wide(args));
    let desktop_handle = desktop.as_raw_handle();
    let mut attributes = DesktopAttributes::new(&desktop_handle)?;
    let startup = STARTUPINFOEXW {
        StartupInfo: STARTUPINFOW {
            cb: size_of::<STARTUPINFOEXW>() as u32,
            ..Default::default()
        },
        lpAttributeList: attributes.raw(),
    };
    let mut created = PROCESS_INFORMATION::default();
    let ok = unsafe {
        CreateProcessW(
            wide(executable).as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_SUSPENDED | CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT,
            null(),
            null(),
            &startup.StartupInfo,
            &mut created,
        )
    };
    if ok == 0 {
        return Err(io::Error::other(format!(
            "Could not launch a non-elevated server: {}",
            io::Error::last_os_error()
        )));
    }
    let process = owned(created.hProcess)?;
    let thread = owned(created.hThread)?;
    let handle = process.as_raw_handle();
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), handle) } == 0 {
        let error = io::Error::last_os_error();
        unsafe { TerminateProcess(handle, 1) };
        return Err(error);
    }
    let actual = process_token(handle, TOKEN_QUERY)?;
    if !ordinary(&actual)? || !same_user(own, &actual)? {
        return Err(io::Error::other(
            "The server child does not have a non-elevated token for the current user.",
        ));
    }
    if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
        return Err(io::Error::last_os_error());
    }
    let announcement = await_announcement(&mut pipe, created.dwProcessId, handle)?;
    io::stdout().lock().write_all(&announcement)?;
    pipe.write_all(&[1])?;
    if unsafe { WaitForSingleObject(handle, INFINITE) } != WAIT_OBJECT_0 {
        return Err(io::Error::last_os_error());
    }
    let mut code = 1;
    if unsafe { GetExitCodeProcess(handle, &mut code) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(code as i32)
}

fn pipe_name(id: &str) -> String {
    format!(r"\\.\pipe\tsa-serve-{id}")
}

fn handshake_pipe(id: &str, own: &OwnedHandle) -> io::Result<File> {
    let user = token_data(own, TokenUser)?;
    let sid = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut text = null_mut();
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let size = (0..)
        .take_while(|&index| unsafe { *text.add(index) != 0 })
        .count();
    let sid = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, size) });
    unsafe { LocalFree(text.cast()) };
    // The elevated launcher owns the pipe; its medium-integrity child has
    // access through the same user SID and an explicit medium integrity label.
    let sddl = wide(format!(
        "D:P(A;;GA;;;BA)(A;;0x12008b;;;{sid})S:(ML;;NW;;;ME)"
    ));
    let mut descriptor = null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let handle = unsafe {
        CreateNamedPipeW(
            wide(pipe_name(id)).as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            4096,
            4096,
            0,
            &security,
        )
    };
    let result = owned(handle).map(File::from);
    unsafe { LocalFree(descriptor) };
    result
}

fn await_announcement(pipe: &mut File, pid: u32, process: HANDLE) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let handle = pipe.as_raw_handle();
    let mut connected = false;
    let mut message = Vec::new();
    while Instant::now() < deadline {
        if !connected {
            let ok = unsafe { ConnectNamedPipe(handle, null_mut()) };
            let error = io::Error::last_os_error();
            if ok != 0 || error.raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32) {
                let mut client = 0;
                if unsafe { GetNamedPipeClientProcessId(handle, &mut client) } == 0 || client != pid
                {
                    return Err(io::Error::other(
                        "The launch pipe client is not the expected server child.",
                    ));
                }
                connected = true;
            } else if error.raw_os_error() != Some(ERROR_PIPE_LISTENING as i32) {
                return Err(error);
            }
        }
        if connected {
            let mut buffer = [0; 4096];
            match pipe.read(&mut buffer) {
                Ok(size) if size > 0 => {
                    message.extend_from_slice(&buffer[..size]);
                    if message.len() > buffer.len() {
                        return Err(io::Error::other(
                            "The server announcement exceeded its size limit.",
                        ));
                    }
                    if message.ends_with(b"\n") {
                        return Ok(message);
                    }
                }
                Ok(_) => (),
                Err(error) if error.raw_os_error() == Some(ERROR_NO_DATA as i32) => (),
                Err(error) => return Err(error),
            }
        }
        if unsafe { WaitForSingleObject(process, 10) } == WAIT_OBJECT_0 && !connected {
            break;
        }
        if connected {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    Err(io::Error::other(
        "The non-elevated server did not announce a listening address.",
    ))
}

fn open_browser(url: &str) {
    unsafe {
        ShellExecuteW(
            null_mut(),
            wide("open").as_ptr(),
            wide(url).as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        );
    }
}

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain([0]).collect()
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

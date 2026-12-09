use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct InstalledApp {
    pub name: String,
    pub version: Option<String>,
    pub location: String,
}

#[derive(Default)]
pub struct Host {
    pub installed: Vec<InstalledApp>,
    pub known_folders: BTreeMap<String, String>,
    pub wsl2_distributions: BTreeMap<String, String>,
}

impl Host {
    pub fn read() -> Result<Self, String> {
        #[cfg(windows)]
        return windows::read();
        #[cfg(not(windows))]
        Ok(Self::default())
    }
}

pub(super) fn normal_path(path: &str) -> String {
    path.trim()
        .trim_matches('"')
        .trim_end_matches(['/', '\\'])
        .replace('/', "\\")
        .to_uppercase()
}

#[cfg(windows)]
mod windows {
    use super::{normal_path, Host, InstalledApp};
    use std::collections::BTreeSet;
    use std::iter::once;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS,
    };
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER,
        HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY,
        RRF_RT_REG_DWORD, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
    };

    const UNINSTALL: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";
    const SHELL_FOLDERS: &str =
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders";
    const LXSS: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Lxss";

    struct Key(HKEY);

    impl Drop for Key {
        fn drop(&mut self) {
            unsafe { RegCloseKey(self.0) };
        }
    }

    impl Key {
        fn open(parent: HKEY, name: &str, access: u32) -> Result<Option<Self>, String> {
            let name = wide(name);
            let mut key = null_mut();
            match unsafe { RegOpenKeyExW(parent, name.as_ptr(), 0, access, &mut key) } {
                ERROR_SUCCESS => Ok(Some(Self(key))),
                ERROR_FILE_NOT_FOUND => Ok(None),
                code => Err(format!("registry open failed with Windows error {code}")),
            }
        }

        fn value(&self, name: &str) -> Option<String> {
            let name = wide(name);
            let mut bytes = 0;
            let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
            let status = unsafe {
                RegGetValueW(
                    self.0,
                    null(),
                    name.as_ptr(),
                    flags,
                    null_mut(),
                    null_mut(),
                    &mut bytes,
                )
            };
            if status != ERROR_SUCCESS || bytes == 0 {
                return None;
            }
            let mut buffer = vec![0u16; (bytes as usize).div_ceil(2)];
            let status = unsafe {
                RegGetValueW(
                    self.0,
                    null(),
                    name.as_ptr(),
                    flags,
                    null_mut(),
                    buffer.as_mut_ptr().cast(),
                    &mut bytes,
                )
            };
            if status != ERROR_SUCCESS {
                return None;
            }
            let end = buffer
                .iter()
                .position(|&code| code == 0)
                .unwrap_or(buffer.len());
            String::from_utf16(&buffer[..end])
                .ok()
                .filter(|value| !value.trim().is_empty())
        }

        fn dword(&self, name: &str) -> Option<u32> {
            let name = wide(name);
            let mut value = 0u32;
            let mut bytes = size_of::<u32>() as u32;
            let status = unsafe {
                RegGetValueW(
                    self.0,
                    null(),
                    name.as_ptr(),
                    RRF_RT_REG_DWORD,
                    null_mut(),
                    (&mut value as *mut u32).cast(),
                    &mut bytes,
                )
            };
            (status == ERROR_SUCCESS).then_some(value)
        }

        fn names(&self) -> Result<Vec<String>, String> {
            let mut names = Vec::new();
            for index in 0.. {
                let mut buffer = [0u16; 256];
                let mut len = buffer.len() as u32;
                let status = unsafe {
                    RegEnumKeyExW(
                        self.0,
                        index,
                        buffer.as_mut_ptr(),
                        &mut len,
                        null(),
                        null_mut(),
                        null_mut(),
                        null_mut(),
                    )
                };
                match status {
                    ERROR_NO_MORE_ITEMS => return Ok(names),
                    ERROR_SUCCESS => names.push(String::from_utf16_lossy(&buffer[..len as usize])),
                    _ => {
                        return Err(format!(
                            "registry enumeration failed with Windows error {status}"
                        ))
                    }
                }
            }
            unreachable!()
        }
    }

    pub(super) fn read() -> Result<Host, String> {
        let mut host = Host::default();
        let mut seen = BTreeSet::new();
        for (hive, view) in [
            (HKEY_LOCAL_MACHINE, KEY_WOW64_64KEY),
            (HKEY_LOCAL_MACHINE, KEY_WOW64_32KEY),
            (HKEY_CURRENT_USER, 0),
        ] {
            let Some(uninstall) = Key::open(hive, UNINSTALL, KEY_READ | view)? else {
                continue;
            };
            for name in uninstall.names()? {
                let Some(key) = Key::open(uninstall.0, &name, KEY_QUERY_VALUE | view)? else {
                    continue;
                };
                let (Some(name), Some(location)) =
                    (key.value("DisplayName"), key.value("InstallLocation"))
                else {
                    continue;
                };
                let location = location
                    .trim()
                    .trim_matches('"')
                    .trim_end_matches(['/', '\\'])
                    .to_owned();
                if !location
                    .as_bytes()
                    .get(1..3)
                    .is_some_and(|prefix| prefix == b":\\" || prefix == b":/")
                {
                    continue;
                }
                let version = key.value("DisplayVersion");
                if seen.insert((name.to_uppercase(), normal_path(&location), version.clone())) {
                    host.installed.push(InstalledApp {
                        name,
                        version,
                        location,
                    });
                }
            }
        }
        if let Some(folders) = Key::open(HKEY_CURRENT_USER, SHELL_FOLDERS, KEY_QUERY_VALUE)? {
            for (label, key) in [
                ("Downloads", "{374DE290-123F-4565-9164-39C4925E467B}"),
                ("Documents", "Personal"),
                ("Pictures", "My Pictures"),
                ("Videos", "My Video"),
            ] {
                if let Some(path) = folders.value(key) {
                    host.known_folders.insert(label.to_owned(), path);
                }
            }
        }
        if let Some(lxss) = Key::open(HKEY_CURRENT_USER, LXSS, KEY_READ)? {
            for name in lxss.names()? {
                let Some(distribution) = Key::open(lxss.0, &name, KEY_QUERY_VALUE)? else {
                    continue;
                };
                if distribution.dword("Version") == Some(2) {
                    if let (Some(path), Some(name)) = (
                        distribution.value("BasePath"),
                        distribution.value("DistributionName"),
                    ) {
                        host.wsl2_distributions
                            .insert(normal_path(path.trim_start_matches(r"\\?\")), name);
                    }
                }
            }
        }
        Ok(host)
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(once(0)).collect()
    }
}

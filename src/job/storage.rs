use super::JobError;
use crate::index::{snapshot, MemoryIndex, Meta};
use serde::{de::DeserializeOwned, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

pub(super) struct Store {
    path: PathBuf,
    _directories: Vec<File>,
}

pub(super) fn volume_key(volume: &str) -> Result<char, JobError> {
    let letter = match volume.as_bytes() {
        [letter] | [letter, b':'] | [letter, b':', b'\\' | b'/'] => letter.to_ascii_uppercase(),
        _ => 0,
    };
    match letter {
        b'C' | b'D' => Ok(letter as char),
        _ => Err(JobError::VolumeNotFound(volume.into())),
    }
}

impl Store {
    pub(super) fn open(key: char, create: bool) -> io::Result<Self> {
        if !matches!(key, 'C' | 'D') {
            return Err(io::Error::other("invalid volume key"));
        }
        let local = PathBuf::from(
            std::env::var_os("LOCALAPPDATA")
                .ok_or_else(|| io::Error::other("LOCALAPPDATA is missing"))?,
        );
        if !local.is_absolute() || !is_allowed_drive(&local) {
            return Err(io::Error::other("LOCALAPPDATA must be on C: or D:"));
        }
        let (local, mut directories) = pin_local_path(&local)?;
        let base = directory(&local, "tsa", create)?;
        let volume = directory(&base.0, &key.to_string(), create)?;
        directories.extend([base.1, volume.1]);
        Ok(Self {
            path: volume.0,
            _directories: directories,
        })
    }

    pub(super) fn lock(&self) -> io::Result<File> {
        let path = self.path.join("scan.lock");
        if path.exists() {
            regular(&path)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other("scan lock is a reparse point"));
        }
        file.lock()?;
        Ok(file)
    }

    pub(super) fn state<T: DeserializeOwned>(&self) -> io::Result<Option<T>> {
        let path = self.path.join("state.json");
        match regular(&path) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        let bytes = fs::read(path)?;
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    pub(super) fn save_state(&self, id: &str, state: &impl Serialize) -> io::Result<()> {
        let temp = self.output(id, ".state.tmp")?;
        self.remove(&temp)?;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let mut writer = io::BufWriter::new(file);
        let result = (|| {
            serde_json::to_writer(&mut writer, state)?;
            writer.flush()?;
            drop(writer);
            self.replace(&temp, &self.path.join("state.json"))
        })();
        if result.is_err() {
            let _ = self.remove(&temp);
        }
        result
    }

    pub(super) fn publish(&self, index: &MemoryIndex, id: &str) -> io::Result<PathBuf> {
        let temp = self.output(id, ".snapshot.tmp")?;
        let output = self.output(id, ".tsa")?;
        let result = (|| {
            snapshot::write(index, &temp)?;
            self.replace(&temp, &output)
        })();
        if let Err(error) = result {
            let _ = self.remove(&temp);
            return Err(error);
        }
        for old in self.snapshots()?.into_iter().skip(2) {
            self.remove(&old)?;
        }
        Ok(output)
    }

    pub(super) fn snapshots(&self) -> io::Result<Vec<PathBuf>> {
        let mut snapshots = Vec::new();
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_suffix(".tsa"))
                .is_some_and(valid_id)
                && regular(&entry.path()).is_ok()
            {
                snapshots.push(entry.path());
            }
        }
        snapshots.sort_unstable_by(|a, b| b.cmp(a));
        Ok(snapshots)
    }

    pub(super) fn latest_meta(&self) -> io::Result<Option<Meta>> {
        let mut last_error = None;
        for path in self.snapshots()? {
            match snapshot::read_meta(&path) {
                Ok(meta) => return Ok(Some(meta)),
                Err(error) => last_error = Some(error),
            }
        }
        last_error.map_or(Ok(None), Err)
    }

    fn output(&self, id: &str, suffix: &str) -> io::Result<PathBuf> {
        if !valid_id(id) {
            return Err(io::Error::other("invalid scan ID"));
        }
        Ok(self.path.join(format!("{id}{suffix}")))
    }

    fn replace(&self, source: &Path, dest: &Path) -> io::Result<()> {
        self.verify_child(source)?;
        self.verify_child(dest)?;
        regular(source)?;
        match regular(dest) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        fs::rename(source, dest)
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        self.verify_child(path)?;
        match regular(path) {
            Ok(()) => fs::remove_file(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn verify_child(&self, path: &Path) -> io::Result<()> {
        if path.parent() != Some(self.path.as_path()) {
            return Err(io::Error::other("output path escaped volume storage"));
        }
        Ok(())
    }
}

fn directory(parent: &Path, name: &str, create: bool) -> io::Result<(PathBuf, File)> {
    let path = parent.join(name);
    if create {
        match fs::create_dir(&path) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error),
        }
    }
    let pinned = pin(&path)?;
    if pinned.0 != path {
        return Err(io::Error::other("storage path escaped its parent"));
    }
    Ok(pinned)
}

fn pin(path: &Path) -> io::Result<(PathBuf, File)> {
    // Deny delete/rename while the directory is in use and open the final
    // component itself, so a junction cannot redirect a write.
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other("storage must be a regular directory"));
    }
    let canonical = path.canonicalize()?;
    if !is_allowed_drive(&canonical) {
        return Err(io::Error::other("storage resolved outside C: and D:"));
    }
    Ok((canonical, file))
}

fn pin_local_path(path: &Path) -> io::Result<(PathBuf, Vec<File>)> {
    use std::path::{Component, Prefix};
    let mut parts = path.components();
    let drive = match parts.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(drive @ (b'C' | b'D')) | Prefix::VerbatimDisk(drive @ (b'C' | b'D')) => {
                drive
            }
            _ => return Err(io::Error::other("invalid storage drive")),
        },
        _ => return Err(io::Error::other("missing storage drive")),
    };
    if parts.next() != Some(Component::RootDir) {
        return Err(io::Error::other("storage directory must be absolute"));
    }
    crate::scan::windows::local_volume(&format!("{}:", char::from(drive)))?;
    let (mut path, root) = pin(Path::new(&format!("{}:\\", char::from(drive))))?;
    let mut handles = vec![root];
    for component in parts {
        let Component::Normal(name) = component else {
            return Err(io::Error::other("invalid storage path component"));
        };
        let (next, handle) = pin(&path.join(name))?;
        if next.parent() != Some(path.as_path()) {
            return Err(io::Error::other("storage path escaped its parent"));
        }
        path = next;
        handles.push(handle);
    }
    Ok((path, handles))
}

fn is_allowed_drive(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    matches!(
        path.components().next(),
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(b'C' | b'D') | Prefix::VerbatimDisk(b'C' | b'D'))
    )
}

fn regular(path: &Path) -> io::Result<()> {
    let metadata = path.symlink_metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other("storage entry must be a regular file"));
    }
    Ok(())
}

pub(super) fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

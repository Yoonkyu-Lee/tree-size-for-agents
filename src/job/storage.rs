use super::{retention::Retention, JobError, SnapshotInfo};
use crate::index::{raw, snapshot, Index, MemoryIndex, Meta};
use serde::{de::DeserializeOwned, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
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

pub(super) struct StagedSnapshot {
    path: PathBuf,
    checked: snapshot::Snapshot,
    raw: Option<PathBuf>,
}

pub(super) fn volume_key(volume: &str) -> Result<char, JobError> {
    crate::drives::volume_key(volume).ok_or_else(|| JobError::VolumeNotFound(volume.into()))
}

impl Store {
    #[cfg(test)]
    pub(super) fn test_store() -> io::Result<Self> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let name = format!("tsa-test-{}-{stamp}", std::process::id());
        Self::test_folder(&name)
    }

    #[cfg(test)]
    pub(super) fn test_folder(name: &str) -> io::Result<Self> {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (target, mut directories) = test_target(repo)?;
        let (path, folder) = directory(&target, name, true)?;
        directories.push(folder);
        Ok(Self {
            path,
            _directories: directories,
        })
    }

    #[cfg(test)]
    pub(super) fn test_path(&self) -> &Path {
        &self.path
    }

    pub(super) fn open(key: char, create: bool) -> io::Result<Self> {
        if !key.is_ascii_uppercase() {
            return Err(io::Error::other("invalid volume key"));
        }
        let (path, directories) = app_folder(&key.to_string(), create)?;
        Ok(Self {
            path,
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

    pub(super) fn stage_snapshot(
        &self,
        index: &MemoryIndex,
        id: &str,
        raw: Option<&raw::Image>,
    ) -> io::Result<StagedSnapshot> {
        let temp = self.output(id, ".snapshot.tmp")?;
        let raw = raw.filter(|_| index.meta().usn.is_some());
        let raw_temp = raw.map(|_| self.output(id, ".raw.tmp")).transpose()?;
        let write_body = || {
            snapshot::write(index, &temp)?;
            snapshot::Snapshot::open(&temp, true)
        };
        let result = if let Some((image, path)) = raw.zip(raw_temp.as_ref()) {
            std::thread::scope(|scope| {
                let writer = scope.spawn(|| {
                    raw::write(image, index.meta(), path)?;
                    raw::ImageFile::open(path, index.meta()).map(drop)
                });
                let body = write_body();
                writer
                    .join()
                    .map_err(|_| io::Error::other("raw MFT writer panicked"))??;
                body
            })
        } else {
            write_body()
        };
        match result {
            Ok(checked) => Ok(StagedSnapshot {
                path: temp,
                checked,
                raw: raw_temp,
            }),
            Err(error) => {
                let _ = self.remove(&temp);
                if let Some(path) = raw_temp {
                    let _ = self.remove(&path);
                }
                Err(error)
            }
        }
    }

    // Callers hold the short volume lock across sequence allocation and rename.
    pub(super) fn commit_snapshot(
        &self,
        staged: &StagedSnapshot,
        id: &str,
    ) -> io::Result<(PathBuf, Option<String>)> {
        if !valid_id(id) {
            return Err(io::Error::other("invalid scan ID"));
        }
        let next = self
            .snapshots()?
            .first()
            .and_then(|path| path.file_name()?.to_str().and_then(publication_sequence))
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| io::Error::other("publication sequence exhausted"))?;
        let output = self.path.join(format!("{next:020}-{id}.tsa"));
        let raw_output = output.with_extension("raw");
        if let Some(source) = &staged.raw {
            self.replace(source, &raw_output)?;
        }
        // The body rename commits the pair. Before it, readers still see the
        // previous body and its original incremental base.
        if let Err(error) = self.replace(&staged.path, &output) {
            if staged.raw.is_some() {
                let _ = self.remove(&raw_output);
            }
            return Err(error);
        }
        if let Ok(marker) = staged.checked.verification() {
            let _ = self.write_marker(&output, id, &marker);
        }
        self.cleanup_unreferenced(Some(&output));
        let warning = self
            .prune(&staged.checked.meta().volume_guid, id)
            .and_then(|()| {
                for path in self.snapshots()? {
                    if path != output && snapshot::has_embedded_raw(&path)? {
                        if let Err(error) = self.compact_legacy(&path, id) {
                            if !reader_holds_snapshot(&error) {
                                return Err(error);
                            }
                        }
                    }
                }
                Ok(())
            })
            .err()
            .map(|error| format!("Snapshot published with a retention cleanup error ({error})"));
        Ok((output, warning))
    }

    fn prune(&self, volume_guid: &str, id: &str) -> io::Result<()> {
        let retained = self.catalog(volume_guid)?;
        if retained.is_empty() {
            return Ok(());
        }
        let snapshots: Vec<_> = retained.iter().map(|(_, info)| info.clone()).collect();
        let hash = xxhash_rust::xxh3::xxh3_128(volume_guid.to_ascii_lowercase().as_bytes());
        let manifest = self.path.join(format!("retention-{hash:032x}.json"));
        let mut policy = self
            .read_retention(&manifest)
            .filter(|policy| policy.volume_guid.eq_ignore_ascii_case(volume_guid))
            .unwrap_or_else(|| Retention {
                volume_guid: volume_guid.to_owned(),
                origin: snapshots
                    .iter()
                    .map(|snapshot| snapshot.observed_at)
                    .min()
                    .unwrap_or_default(),
                archive: None,
            });
        let keep = policy.retain(&snapshots);
        let temp = self.output(id, ".retention.tmp")?;
        self.remove(&temp)?;
        let result = (|| {
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            serde_json::to_writer(file, &policy)?;
            self.replace(&temp, &manifest)
        })();
        if result.is_err() {
            let _ = self.remove(&temp);
        }
        result?;
        for (index, (old, _)) in retained.into_iter().enumerate() {
            if keep.contains(&index) {
                continue;
            }
            if let Err(error) = self.remove(&old) {
                // A reader may still hold an older mapped snapshot.
                if !reader_holds_snapshot(&error) {
                    return Err(error);
                }
            } else {
                let _ = self.remove(&old.with_extension("verified"));
            }
        }
        Ok(())
    }

    fn compact_legacy(&self, path: &Path, id: &str) -> io::Result<()> {
        let temp = self.output(id, ".compact.tmp")?;
        self.remove(&temp)?;
        let result = (|| {
            let marker = self.marker(path);
            let original = snapshot::Snapshot::open_verified(path, true, marker.as_ref())?;
            original.write_without_embedded_raw(&temp)?;
            drop(original);
            let body = snapshot::Snapshot::open(&temp, true)?;
            self.replace(&temp, path)?;
            if let Ok(marker) = body.verification() {
                let _ = self.write_marker(path, id, &marker);
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = self.remove(&temp);
        }
        result
    }

    pub(super) fn cleanup_interrupted(&self) {
        let Ok(snapshots) = self.snapshots() else {
            return;
        };
        self.cleanup_unreferenced(snapshots.first().map(PathBuf::as_path));
        let Ok(entries) = fs::read_dir(&self.path) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some((id, extension)) = name.to_str().and_then(|name| name.split_once('.')) else {
                continue;
            };
            if valid_id(id)
                && matches!(
                    extension,
                    "snapshot.tmp"
                        | "raw.tmp"
                        | "state.tmp"
                        | "verify.tmp"
                        | "retention.tmp"
                        | "compact.tmp"
                )
            {
                let _ = self.remove(&entry.path());
            }
        }
    }

    fn cleanup_unreferenced(&self, latest: Option<&Path>) {
        let Ok(entries) = fs::read_dir(&self.path) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let body = path.with_extension("tsa");
            if body
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(publication_sequence)
                .is_none()
            {
                continue;
            }
            let remove = match path.extension().and_then(|value| value.to_str()) {
                Some("raw") => latest != Some(body.as_path()),
                Some("verified") => {
                    matches!(regular(&body), Err(error) if error.kind() == io::ErrorKind::NotFound)
                        || entry.metadata().is_ok_and(|meta| meta.len() == 0)
                }
                _ => false,
            };
            if remove {
                let _ = self.remove(&path);
            }
        }
    }

    fn read_retention(&self, path: &Path) -> Option<Retention> {
        self.verify_child(path).ok()?;
        regular(path).ok()?;
        let mut bytes = Vec::new();
        File::open(path)
            .ok()?
            .take(4097)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() <= 4096)
            .then(|| serde_json::from_slice(&bytes).ok())
            .flatten()
    }

    #[cfg(test)]
    pub(super) fn publish(&self, index: &MemoryIndex, id: &str) -> io::Result<PathBuf> {
        let staged = self.stage_snapshot(index, id, None)?;
        self.commit_snapshot(&staged, id).map(|(path, _)| path)
    }

    pub(super) fn discard_staged(&self, staged: StagedSnapshot) {
        let path = staged.path;
        drop(staged.checked);
        let _ = self.remove(&path);
        if let Some(path) = staged.raw {
            let _ = self.remove(&path);
        }
    }

    pub(super) fn marker(&self, file: &Path) -> Option<snapshot::Verification> {
        let path = file.with_extension("verified");
        self.verify_child(&path).ok()?;
        regular(&path).ok()?;
        let mut bytes = Vec::new();
        File::open(path)
            .ok()?
            .take(4097)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() > 4096 {
            return None;
        }
        serde_json::from_slice(&bytes).ok()
    }

    fn write_marker(
        &self,
        file: &Path,
        id: &str,
        marker: &snapshot::Verification,
    ) -> io::Result<()> {
        let temp = self.output(id, ".verify.tmp")?;
        self.remove(&temp)?;
        let result = (|| {
            let mut file_handle = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            serde_json::to_writer(&mut file_handle, marker)?;
            drop(file_handle);
            self.replace(&temp, &file.with_extension("verified"))
        })();
        if result.is_err() {
            let _ = self.remove(&temp);
        }
        result
    }

    pub(super) fn snapshots(&self) -> io::Result<Vec<PathBuf>> {
        let mut snapshots = Vec::new();
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .and_then(publication_sequence)
                .is_some()
                && regular(&entry.path()).is_ok()
            {
                snapshots.push(entry.path());
            }
        }
        snapshots.sort_unstable_by(|a, b| {
            let sequence = |path: &Path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .and_then(publication_sequence)
                    .unwrap_or(0)
            };
            sequence(b).cmp(&sequence(a)).then_with(|| b.cmp(a))
        });
        Ok(snapshots)
    }

    pub(super) fn catalog(&self, volume_guid: &str) -> io::Result<Vec<(PathBuf, SnapshotInfo)>> {
        let mut entries = Vec::new();
        for path in self.snapshots()? {
            let Ok(meta) = snapshot::read_meta(&path) else {
                continue;
            };
            if !volume_guid.is_empty()
                && meta.volume_guid.eq_ignore_ascii_case(volume_guid)
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(snapshot_id)
                    == Some(meta.snapshot_id.as_str())
            {
                let info = SnapshotInfo {
                    id: meta.snapshot_id,
                    observed_at: meta.finished_at,
                    backend: meta.backend,
                    stable_file_ids: meta.stable_file_ids,
                    roles: Vec::new(),
                };
                entries.push((path, info));
            }
        }
        Ok(entries)
    }

    pub(super) fn latest_meta(&self, volume_guid: &str) -> io::Result<Option<Meta>> {
        let mut last_error = None;
        for path in self.snapshots()? {
            match snapshot::read_meta(&path) {
                Ok(meta) if meta.volume_guid.eq_ignore_ascii_case(volume_guid) => {
                    return Ok(Some(meta))
                }
                Ok(_) => (),
                Err(error) => last_error = Some(error),
            }
        }
        last_error.map_or(Ok(None), Err)
    }

    pub(super) fn incremental_base(
        &self,
        volume_guid: &str,
    ) -> io::Result<Option<(snapshot::Snapshot, Option<raw::ImageFile>)>> {
        let Some((path, _)) = self.catalog(volume_guid)?.into_iter().next() else {
            return Ok(None);
        };
        let marker = self.marker(&path);
        let body = snapshot::Snapshot::open_verified(&path, true, marker.as_ref())?;
        let raw = path.with_extension("raw");
        let image = match regular(&raw) {
            Ok(()) => Some(raw::ImageFile::open(&raw, body.meta())?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        Ok(Some((body, image)))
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

fn reader_holds_snapshot(error: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::{ERROR_SHARING_VIOLATION, ERROR_USER_MAPPED_FILE};
    error.raw_os_error().is_some_and(|code| {
        matches!(
            code as u32,
            ERROR_SHARING_VIOLATION | ERROR_USER_MAPPED_FILE
        )
    })
}

pub(crate) fn app_folder(name: &str, create: bool) -> io::Result<(PathBuf, Vec<File>)> {
    let (base, mut directories) = app_root(create)?;
    let (folder, handle) = directory(&base, name, create)?;
    directories.push(handle);
    Ok((folder, directories))
}

pub(crate) fn app_root(create: bool) -> io::Result<(PathBuf, Vec<File>)> {
    let local = PathBuf::from(
        std::env::var_os("LOCALAPPDATA")
            .ok_or_else(|| io::Error::other("LOCALAPPDATA is missing"))?,
    );
    let (local, mut directories) = pin_local_path(&local)?;
    let (base, base_handle) = directory(&local, "tsa", create)?;
    directories.push(base_handle);
    Ok((base, directories))
}

#[cfg(test)]
fn test_target(repo: &Path) -> io::Result<(PathBuf, Vec<File>)> {
    let (repo, mut handles) = pin_local_path(repo)?;
    let (target, handle) = directory(&repo, "target", true)?;
    handles.push(handle);
    Ok((target, handles))
}

fn publication_sequence(name: &str) -> Option<u64> {
    let stem = name.strip_suffix(".tsa")?;
    if valid_id(stem) {
        return Some(0);
    }
    let (sequence, id) = stem.split_once('-')?;
    if sequence.len() != 20 || !sequence.bytes().all(|byte| byte.is_ascii_digit()) || !valid_id(id)
    {
        return None;
    }
    sequence.parse().ok()
}

fn snapshot_id(name: &str) -> Option<&str> {
    publication_sequence(name)?;
    let stem = name.strip_suffix(".tsa")?;
    Some(stem.split_once('-').map_or(stem, |(_, id)| id))
}

pub(crate) fn directory(parent: &Path, name: &str, create: bool) -> io::Result<(PathBuf, File)> {
    use std::path::Component;
    let mut parts = Path::new(name).components();
    if !matches!(parts.next(), Some(Component::Normal(component)) if component == name)
        || parts.next().is_some()
    {
        return Err(io::Error::other("invalid storage directory name"));
    }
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
    Ok((canonical, file))
}

pub(crate) fn pin_local_path(path: &Path) -> io::Result<(PathBuf, Vec<File>)> {
    use std::path::{Component, Prefix};
    let mut parts = path.components();
    let drive = match parts.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) if drive.is_ascii_uppercase() => {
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
    if path != Path::new(&format!("\\\\?\\{}:\\", char::from(drive))) {
        return Err(io::Error::other("storage drive resolved outside its root"));
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn benchmark_target_rejects_redirected_directory() {
        let store = Store::test_store().unwrap();
        let target = store.test_path().join("target");
        let elsewhere = store.test_path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        std::os::windows::fs::symlink_dir(&elsewhere, &target).unwrap();
        assert!(test_target(store.test_path()).is_err());
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
    }
}

use crate::job::storage;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
};

const MAX_BYTES: usize = 16 * 1024;
const NAME: &str = "config.json";

#[derive(Default, Deserialize, Serialize)]
struct Config {
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(flatten)]
    other: serde_json::Map<String, serde_json::Value>,
}

pub(super) fn read() -> Result<Vec<String>, String> {
    let result = match storage::app_root(false) {
        Ok((root, _directories)) => load(&root),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Config::default()),
        Err(error) => Err(error),
    };
    let config = result.map_err(|error| format!("Could not read drive exclusions: {error}"))?;
    super::normalize_exclusions(&config.exclude)
}

pub(super) fn write(exclude: Vec<String>) -> io::Result<()> {
    let (root, _directories) = storage::app_root(true)?;
    write_at(&root, exclude)
}

fn load(root: &Path) -> io::Result<Config> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(root.join(NAME));
    let file = match file {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(error) => return Err(error),
    };
    check_file(&file)?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "config.json exceeds its size limit",
        ));
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn write_at(root: &Path, exclude: Vec<String>) -> io::Result<()> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(root.join("config.lock"))?;
    check_file(&lock)?;
    lock.lock()?;
    let previous = match load(root) {
        Ok(config) => config,
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Config::default(),
        Err(error) => return Err(error),
    };
    let config = Config {
        exclude,
        ..previous
    };
    let bytes = serde_json::to_vec_pretty(&config)?;
    if bytes.len() > MAX_BYTES {
        return Err(io::Error::other("config.json would exceed its size limit"));
    }
    let pending = root.join("config.pending");
    match fs::remove_file(&pending) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&pending)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(pending, root.join(NAME))
}

fn check_file(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other(
            "configuration path must be a regular file",
        ));
    }
    Ok(())
}

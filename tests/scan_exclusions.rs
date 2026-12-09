#![cfg(windows)]

use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
use tsa::{drives, job};
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

#[test]
fn configured_exclusions_apply_before_volume_access() {
    const ISOLATED: &str = "TSA_TEST_EXCLUSIONS_ISOLATED";
    if std::env::var_os(ISOLATED).is_some() {
        assert!(drives::excluded().is_empty());
        assert!(drives::set_excluded(&["C:/folder".into()]).is_err());
        let all_except_c: Vec<_> = (b'A'..=b'Z')
            .filter(|&letter| letter != b'C')
            .map(|letter| format!("{}:", char::from(letter)))
            .collect();
        drives::set_excluded(&all_except_c).unwrap();
        assert_eq!(drives::excluded(), all_except_c);
        assert!(drives::list_excluding(&["c:".into()]).unwrap().is_empty());
        let all: Vec<_> = (b'a'..=b'z')
            .map(|letter| format!("{}:", char::from(letter)))
            .collect();
        drives::set_excluded(&all).unwrap();
        assert!(drives::list().unwrap().is_empty());
        assert!(
            matches!(job::start("c:/", job::Backend::Mft), Err(job::JobError::VolumeExcluded(volume)) if volume == "C:")
        );
        let local = std::env::var_os("LOCALAPPDATA").unwrap();
        let base = Path::new(&local).join("tsa");
        assert!(!base.join("C").exists());
        fs::remove_file(base.join("config.json")).unwrap();
        fs::remove_file(base.join("config.lock")).unwrap();
        fs::remove_dir(base).unwrap();
        return;
    }
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()
        .unwrap();
    let target = repo.join("target");
    assert_eq!(
        target.symlink_metadata().unwrap().file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT,
        0
    );
    assert_eq!(target.canonicalize().unwrap(), target);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = target.join(format!("tsa-scan-exclusion-{}-{stamp}", std::process::id()));
    fs::create_dir(&fixture).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("configured_exclusions_apply_before_volume_access")
        .env(ISOLATED, "1")
        .env("LOCALAPPDATA", &fixture)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    fs::remove_dir(fixture).unwrap();
}

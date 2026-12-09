use std::path::Path;
use std::process::Command;

pub fn verify_test_volume() -> bool {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    let check = Command::new("powershell.exe")
        .current_dir(repo)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            r#"
            $ErrorActionPreference='Stop'
            foreach ($path in @('target','target/testvol','target/testvol/tsa.vhdx')) {
                $file=Get-Item -LiteralPath $path -ErrorAction SilentlyContinue
                if (!$file) { exit 2 }
                if ($file.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'redirected VHDX path' }
            }
            if ($file.PSIsContainer) { throw 'expected an attached VHDX file' }
            $image=Get-DiskImage -ImagePath $file.FullName
            if (!$image.Attached) { exit 2 }
            $partition=Get-Partition -DriveLetter T
            $disk=$image | Get-Disk
            $volume=Get-Volume -DriveLetter T
            if ($disk.Number -ne $partition.DiskNumber -or $image.Size -gt 536870912 `
                -or $disk.Size -gt 536870912 -or $volume.Size -gt 536870912 `
                -or $volume.FileSystemLabel -cne 'TSATEST' -or $volume.FileSystem -cne 'NTFS') {
                throw 'T: does not match the authorized NTFS test VHDX'
            }
        "#,
        ])
        .output()
        .unwrap();
    match check.status.code() {
        Some(0) => true,
        Some(2) => false,
        _ => panic!(
            "fixture verification failed: {}",
            String::from_utf8_lossy(&check.stderr)
        ),
    }
}

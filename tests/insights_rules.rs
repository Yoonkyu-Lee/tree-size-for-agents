use serde_json::Value;
use tsa::index::{Entry, Index, IndexBuilder, Kind, MemoryIndex, Meta, NodeId};
use tsa::insights;

const MIB: u64 = 1 << 20;
const OBSERVED: i64 = 1_797_000_000;
const OLD: i64 = OBSERVED - 120 * 86_400;

struct Fixture {
    builder: IndexBuilder,
    next_file_id: u64,
}

impl Fixture {
    fn new() -> Self {
        let mut fixture = Self {
            builder: IndexBuilder::new(Meta {
                snapshot_id: "rules".to_owned(),
                volume: "C:".to_owned(),
                backend: "mft".to_owned(),
                started_at: OBSERVED,
                finished_at: OBSERVED,
                nodes: 0,
                volume_size: 0,
                volume_free: 0,
                gaps: vec![],
            }),
            next_file_id: 1,
        };
        fixture.add(None, "C:", Kind::Dir, 0, 0);
        fixture
    }

    fn add(
        &mut self,
        parent: Option<NodeId>,
        name: &str,
        kind: Kind,
        allocated: u64,
        modified: i64,
    ) -> NodeId {
        let file_id = self.next_file_id;
        self.next_file_id += 1;
        self.builder
            .push(Entry {
                parent,
                name: name.to_owned(),
                kind,
                flags: 0,
                allocated,
                logical: allocated,
                created: OLD,
                modified,
                file_id,
                links: 1,
            })
            .unwrap()
    }

    fn dir(&mut self, parent: NodeId, name: &str) -> NodeId {
        self.add(Some(parent), name, Kind::Dir, 0, OLD)
    }

    fn file(&mut self, parent: NodeId, name: &str, allocated: u64, modified: i64) -> NodeId {
        self.add(Some(parent), name, Kind::File, allocated, modified)
    }

    fn finish(self) -> MemoryIndex {
        self.builder.build().unwrap()
    }
}

fn findings(index: &dyn Index, scope: NodeId) -> Vec<Value> {
    insights::collect(index, scope, None, 0, OBSERVED)
        .unwrap()
        .findings
        .into_iter()
        .map(|finding| finding.json(index, OBSERVED, 3))
        .collect()
}

#[test]
fn rust_workspace_groups_targets_and_uses_observed_timestamps() {
    let mut fixture = Fixture::new();
    let project = fixture.dir(0, "workspace");
    fixture.dir(project, ".git");
    fixture.file(project, "Cargo.toml", 0, OLD);
    let first_target = fixture.dir(project, "target");
    let first_artifact = OBSERVED - 3000;
    fixture.file(first_target, "app.exe", 200 * MIB, first_artifact);
    let crate_dir = fixture.dir(project, "child-crate");
    fixture.file(crate_dir, "Cargo.toml", 0, OLD);
    let source_modified = OBSERVED - 9000;
    fixture.file(crate_dir, "main.rs", 0, source_modified);
    let second_target = fixture.dir(crate_dir, "target");
    let second_artifact = OBSERVED - 1500;
    fixture.file(second_target, "generated.rs", 150 * MIB, second_artifact);
    let no_marker = fixture.dir(0, "other");
    let bare_target = fixture.dir(no_marker, "target");
    fixture.file(bare_target, "data", 300 * MIB, OBSERVED);
    let dormant = fixture.dir(0, "dormant");
    fixture.file(dormant, "Cargo.toml", 0, OLD);
    let dormant_target = fixture.dir(dormant, "target");
    fixture.file(dormant_target, "artifact", 120 * MIB, OLD);
    let index = fixture.finish();

    let items = findings(&index, index.root());
    assert_eq!(items.len(), 1);
    let found = &items[0];
    assert_eq!(found["rule"], "rust-target");
    assert_eq!(found["total_reclaimable"], 470 * MIB);
    assert_eq!(found["count"], 3);
    assert_eq!(found["evidence"]["project_count"], 2);
    assert!(found["action"].get("command").is_none());
    assert!(found["action"]["command_template"]
        .as_str()
        .unwrap()
        .contains("{path}"));
    assert_eq!(
        found["evidence"]["source_age_distribution"]["over_30d"]["reclaimable"],
        120 * MIB
    );
    assert_eq!(
        found["evidence"]["source_age_distribution"]["within_7d"]["reclaimable"],
        350 * MIB
    );
    let expected_time = |time: i64| {
        chrono::DateTime::from_timestamp(time, 0)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    };
    assert_eq!(
        found["locations"][1]["source_last_modified"],
        expected_time(source_modified)
    );
    assert_eq!(
        found["locations"][1]["artifacts_last_written"],
        expected_time(second_artifact)
    );
    assert_eq!(found["locations"][1]["cwd"], "C:\\workspace\\child-crate");
    assert_eq!(found["locations"][1]["project_root"], "C:\\workspace");
    assert!(findings(&index, bare_target).is_empty());
    let unexplained = insights::collect(&index, index.root(), None, 0, OBSERVED)
        .unwrap()
        .unexplained;
    assert_eq!(unexplained[0].json(&index)["path"], "C:\\other");
}

#[test]
fn overlapping_rules_claim_bytes_once_across_categories() {
    let mut fixture = Fixture::new();
    let project = fixture.dir(0, "workspace");
    fixture.file(project, "Cargo.toml", 0, OLD);
    let target = fixture.dir(project, "target");
    let temp_project = fixture.dir(target, "nested");
    fixture.file(temp_project, "package.json", 0, OLD);
    let modules = fixture.dir(temp_project, "node_modules");
    fixture.file(modules, "dependency", 180 * MIB, OLD);
    let index = fixture.finish();
    let matched = findings(&index, index.root());
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0]["rule"], "rust-target");
    assert_eq!(matched[0]["total_reclaimable"], 180 * MIB);
    assert!(
        insights::collect(&index, index.root(), Some("node"), 0, OBSERVED)
            .unwrap()
            .findings
            .is_empty()
    );
}

#[test]
fn embedded_rules_match_their_minimal_paths() {
    let cases = [
        ("rust-target", "repo/target", false, Some("Cargo.toml")),
        ("cargo-registry", "Users/test/.cargo/registry", false, None),
        ("cargo-git", "Users/test/.cargo/git", false, None),
        (
            "node-modules",
            "repo/node_modules",
            false,
            Some("package.json"),
        ),
        (
            "npm-cache",
            "Users/test/AppData/Local/npm-cache",
            false,
            None,
        ),
        (
            "pnpm-store",
            "Users/test/AppData/Local/pnpm/store",
            false,
            None,
        ),
        (
            "pip-cache",
            "Users/test/AppData/Local/pip/Cache",
            false,
            None,
        ),
        ("uv-cache", "Users/test/AppData/Local/uv/cache", false, None),
        ("python-venv", "repo/.venv", false, Some("pyproject.toml")),
        ("gradle-caches", "Users/test/.gradle/caches", false, None),
        ("maven-repository", "Users/test/.m2/repository", false, None),
        ("nuget-packages", "Users/test/.nuget/packages", false, None),
        ("go-mod-cache", "Users/test/go/pkg/mod", false, None),
        (
            "vscode-cache",
            "Users/test/AppData/Roaming/Code/Cache",
            false,
            None,
        ),
        (
            "jetbrains-cache",
            "Users/test/AppData/Local/JetBrains/Idea/caches",
            false,
            None,
        ),
        (
            "winget-cache",
            "Users/test/AppData/Local/Temp/WinGet",
            false,
            None,
        ),
        (
            "docker-desktop-disk",
            "Users/test/AppData/Local/Docker/wsl/disk/docker_data.vhdx",
            true,
            None,
        ),
        (
            "wsl-disk",
            "Users/test/AppData/Local/wsl/distro/ext4.vhdx",
            true,
            None,
        ),
        (
            "android-system-images",
            "Users/test/AppData/Local/Android/Sdk/system-images",
            false,
            None,
        ),
        ("android-avd", "Users/test/.android/avd", false, None),
        ("windows-temp", "Windows/Temp", false, None),
        (
            "windows-update-cache",
            "Windows/SoftwareDistribution/Download",
            false,
            None,
        ),
        ("windows-component-store", "Windows/WinSxS", false, None),
        ("windows-hiberfil", "hiberfil.sys", true, None),
        ("windows-pagefile", "pagefile.sys", true, None),
        ("windows-recycle-bin", "$Recycle.Bin", false, None),
        ("windows-crash-dumps", "Windows/MEMORY.DMP", true, None),
        (
            "windows-local-crash-dumps",
            "Users/test/AppData/Local/CrashDumps",
            false,
            None,
        ),
        ("windows-previous-installation", "Windows.old", false, None),
        (
            "chromium-cache",
            "Users/test/AppData/Local/Google/Chrome/User Data/Default/Cache",
            false,
            None,
        ),
        (
            "firefox-cache",
            "Users/test/AppData/Local/Mozilla/Firefox/Profiles/profile/cache2",
            false,
            None,
        ),
        (
            "discord-cache",
            "Users/test/AppData/Roaming/discord/Cache",
            false,
            None,
        ),
        (
            "slack-cache",
            "Users/test/AppData/Roaming/Slack/Cache",
            false,
            None,
        ),
        (
            "epic-launcher-cache",
            "Users/test/AppData/Local/EpicGamesLauncher/Saved/webcache",
            false,
            None,
        ),
        (
            "steam-downloads",
            "Program Files (x86)/Steam/steamapps/downloading",
            false,
            None,
        ),
        (
            "onedrive-logs",
            "Users/test/AppData/Local/Microsoft/OneDrive/logs",
            false,
            None,
        ),
        (
            "dropbox-cache",
            "Users/test/Dropbox/.dropbox.cache",
            false,
            None,
        ),
        (
            "old-installers",
            "Users/test/Downloads/install.exe",
            true,
            None,
        ),
        (
            "old-archives",
            "Users/test/Downloads/docs/old.zip",
            true,
            None,
        ),
        ("large-media", "Users/test/Videos/recording.mp4", true, None),
    ];
    for (rule, path, file, marker) in cases {
        let mut fixture = Fixture::new();
        let mut components = path.split('/').peekable();
        let mut parent = 0;
        while let Some(name) = components.next() {
            if components.peek().is_some() {
                parent = fixture.dir(parent, name);
                continue;
            }
            if let Some(marker) = marker {
                fixture.file(parent, marker, 0, OLD);
            }
            parent = if file {
                fixture.file(parent, name, 100 * MIB, OLD)
            } else {
                let dir = fixture.dir(parent, name);
                fixture.file(dir, "payload", 100 * MIB, OLD);
                dir
            };
        }
        let index = fixture.finish();
        let matched = findings(&index, parent);
        assert_eq!(matched.len(), 1, "{rule}: {matched:?}");
        assert_eq!(matched[0]["rule"], rule);
        assert_eq!(matched[0]["total_reclaimable"], 100 * MIB);
    }
}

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
                volume_guid: "c-guid".to_owned(),
                backend: "mft".to_owned(),
                stable_file_ids: true,
                started_at: OBSERVED,
                finished_at: OBSERVED,
                nodes: 0,
                volume_size: 0,
                volume_free: 0,
                accounting: None,
                usn: None,
                incremental: None,
                incremental_fallback: None,
                open_tracked: None,
                last_full_check_unmatched_bytes: None,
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

    fn rust_output(&mut self, target: NodeId) -> NodeId {
        let debug = self.dir(target, "debug");
        self.dir(debug, ".fingerprint");
        debug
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
    fixture.file(first_target, "CACHEDIR.TAG", 0, OLD);
    let first_artifact = OBSERVED - 3000;
    let first = fixture.rust_output(first_target);
    fixture.file(first, "app.exe", 200 * MIB, first_artifact);
    let crate_dir = fixture.dir(project, "child-crate");
    fixture.file(crate_dir, "Cargo.toml", 0, OLD);
    let source_modified = OBSERVED - 9000;
    fixture.file(crate_dir, "main.rs", 0, source_modified);
    let second_target = fixture.dir(crate_dir, "target");
    fixture.file(second_target, ".rustc_info.json", 0, OLD);
    let second_artifact = OBSERVED - 1500;
    let second = fixture.rust_output(second_target);
    fixture.file(second, "generated.rs", 150 * MIB, second_artifact);
    let no_marker = fixture.dir(0, "other");
    let bare_target = fixture.dir(no_marker, "target");
    fixture.file(bare_target, "data", 300 * MIB, OBSERVED);
    let dormant = fixture.dir(0, "dormant");
    fixture.file(dormant, "Cargo.toml", 0, OLD);
    let dormant_target = fixture.dir(dormant, "target");
    fixture.file(dormant_target, "CACHEDIR.TAG", 0, OLD);
    let dormant_output = fixture.rust_output(dormant_target);
    fixture.file(dormant_output, "artifact", 120 * MIB, OLD);
    let index = fixture.finish();

    let items = findings(&index, index.root());
    assert_eq!(items.len(), 1);
    let found = &items[0];
    assert_eq!(found["rule"], "rust-target");
    assert_eq!(found["reclaimable"], 470 * MIB);
    assert_eq!(found["count"], 3);
    assert_eq!(found["evidence"]["project_count"], 2);
    assert_eq!(found["action"]["command"], "cargo clean");
    assert!(found["action"].get("command_template").is_none());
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
    assert_eq!(found["locations"][0]["path"], "C:\\dormant\\target");
    assert_eq!(found["activity"], "mixed");
    assert_eq!(found["locations"][0]["activity"], "idle");
    let child = found["locations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|location| location["cwd"] == "C:\\workspace\\child-crate")
        .unwrap();
    assert_eq!(
        child["source_last_modified"],
        expected_time(source_modified)
    );
    assert_eq!(
        child["artifacts_last_written"],
        expected_time(second_artifact)
    );
    assert_eq!(child["project_root"], "C:\\workspace");
    assert_eq!(child["activity"], "active");
    assert!(findings(&index, bare_target).is_empty());
    let unexplained = insights::collect(&index, index.root(), None, 0, OBSERVED)
        .unwrap()
        .unexplained;
    assert_eq!(unexplained[0].json(&index)["path"], "C:\\other\\target");
}

#[test]
fn unexplained_descends_using_remaining_bytes_instead_of_raw_folder_sizes() {
    let mut fixture = Fixture::new();
    let users = fixture.dir(0, "Users");
    let profile = fixture.dir(users, "fixture");
    let appdata = fixture.dir(profile, "AppData");
    let store = fixture.dir(appdata, "Dataset");
    fixture.file(store, "data.bin", 900 * MIB, OLD);
    let archive = fixture.dir(profile, "Offline");
    fixture.file(archive, "archive.bin", 300 * MIB, OLD);
    let transfer = fixture.dir(profile, "Transfer");
    fixture.file(transfer, "staging.bin", 250 * MIB, OLD);
    fixture.file(profile, "unclassified.bin", 500 * MIB, OLD);
    let workspace = fixture.dir(profile, "project");
    fixture.file(workspace, "Cargo.toml", 0, OLD);
    let target = fixture.dir(workspace, "target");
    let output = fixture.rust_output(target);
    fixture.file(output, "build-cache.bin", 3_000 * MIB, OLD);
    let index = fixture.finish();
    let findings = insights::collect(&index, index.root(), None, 100 * MIB, OBSERVED).unwrap();
    assert_eq!(findings.unexplained.len(), 3);
    let summary = findings.summary(&index);
    assert_eq!(summary["headline"]["unexplained_allocated"], 1_950 * MIB);
    assert_eq!(
        summary["highlights"]["unexplained_top"][0]["path"],
        "C:\\Users\\fixture\\AppData\\Dataset"
    );
    assert_eq!(
        summary["highlights"]["unexplained_top"][0]["allocated"],
        900 * MIB
    );
    assert_eq!(
        summary["highlights"]["unexplained_top"][1]["path"],
        "C:\\Users\\fixture\\Offline"
    );
    assert_eq!(
        summary["highlights"]["unexplained_top"][2]["path"],
        "C:\\Users\\fixture\\Transfer"
    );
}

#[test]
fn unexplained_rest_accounts_for_small_paths_files_and_omitted_candidates() {
    let mut fixture = Fixture::new();
    for name in ["One", "Two", "Three", "Four", "Five", "Six"] {
        let dir = fixture.dir(0, name);
        fixture.file(dir, "data.bin", 200 * MIB, OLD);
    }
    fixture.file(0, "small.bin", 25 * MIB, OLD);
    fixture.file(0, "large.bin", 300 * MIB, OLD);
    let index = fixture.finish();
    let args = ["insights", "C:/"].map(str::to_owned);
    let (code, bytes) = tsa::cli::query_snapshot(&index, &args, false);
    let page: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(code, 0, "{page}");
    let rest = &page["rest"]["unexplained"];
    let outside = &rest["outside_list"];
    assert_eq!(rest["count"], 5);
    assert_eq!(rest["allocated"], 1_000 * MIB);
    assert_eq!(outside["count"], 3);
    assert_eq!(outside["allocated"], 525 * MIB);
    assert_eq!(outside["below_min_size"]["allocated"], 25 * MIB);
    assert_eq!(outside["outside_selected_branches"]["allocated"], 300 * MIB);
    assert_eq!(outside["beyond_list_limit"]["allocated"], 200 * MIB);
    assert_eq!(
        page["data"]["summary"]["headline"]["unexplained_allocated"],
        1_525 * MIB
    );
}

#[test]
fn managed_system_files_and_tsa_history_never_enter_recovery_totals() {
    let mut fixture = Fixture::new();
    fixture.file(0, "pagefile.sys", 12_000 * MIB, OLD);
    fixture.file(0, "hiberfil.sys", 6_000 * MIB, OLD);
    let users = fixture.dir(0, "Users");
    let profile = fixture.dir(users, "test");
    let appdata = fixture.dir(profile, "AppData");
    let local = fixture.dir(appdata, "Local");
    let tsa = fixture.dir(local, "tsa");
    fixture.file(tsa, "history.tsa", 450 * MIB, OLD);
    let index = fixture.finish();
    let report = insights::collect(&index, index.root(), None, MIB, OBSERVED).unwrap();
    let summary = report.summary(&index);
    assert_eq!(summary["headline"]["reclaimable_needs_review"], 0);
    assert_eq!(summary["breakdown"]["retained"]["allocated"], 18_450 * MIB);
    let items = findings(&index, index.root());
    let pagefile = items
        .iter()
        .find(|row| row["rule"] == "windows-pagefile")
        .unwrap();
    assert_eq!(pagefile["reclaimable"], 0);
    assert_eq!(pagefile["regenerable"], "system_managed");
    assert_eq!(pagefile["locations"][0]["reclaimable"], 0);
    let history = items
        .iter()
        .find(|row| row["rule"] == "tsa-snapshot-store")
        .unwrap();
    assert_eq!(history["recommendation"], "keep_on_ssd");
    assert!(history["action"]["note"]
        .as_str()
        .unwrap()
        .contains("four published snapshots per volume"));
}

#[test]
fn recycle_bin_reports_payload_ages_without_counting_metadata() {
    let mut fixture = Fixture::new();
    let bin = fixture.dir(0, "$Recycle.Bin");
    let user = fixture.dir(bin, "S-1-5-21-123");
    fixture.file(user, "$Rrecent", 400 * MIB, OBSERVED - 86_400);
    fixture.file(user, "$Rolder", 600 * MIB, OLD);
    fixture.file(user, "$Irecent", 4096, OBSERVED);
    let index = fixture.finish();
    let items = findings(&index, index.root());
    let row = items
        .iter()
        .find(|row| row["rule"] == "windows-recycle-bin")
        .unwrap();
    let ages = &row["evidence"]["payload_modified_age"];
    assert_eq!(ages["payload_count"], 2);
    assert_eq!(ages["within_7d"]["percent"], 50);
    assert_eq!(ages["over_30d"]["percent"], 50);
    assert!(row["clues"].as_str().unwrap().contains("User-deleted"));
    assert!(row["clues"].as_str().unwrap().contains("modified"));
}

#[test]
fn unexplained_excludes_all_aliases_of_storage_accounted_for_by_a_rule() {
    let mut fixture = Fixture::new();
    let project = fixture.dir(0, "project");
    fixture.file(project, "Cargo.toml", 0, OLD);
    let target = fixture.dir(project, "target");
    let output = fixture.rust_output(target);
    let archive = fixture.dir(0, "Archive");
    for location in [output, archive] {
        fixture
            .builder
            .push(Entry {
                parent: Some(location),
                name: "shared.bin".to_owned(),
                kind: Kind::File,
                flags: 0,
                allocated: 500 * MIB,
                logical: 500 * MIB,
                created: OLD,
                modified: OLD,
                file_id: 800,
                links: 2,
            })
            .unwrap();
    }
    fixture.file(archive, "unique.bin", 100 * MIB, OLD);
    let index = fixture.finish();
    let findings = insights::collect(&index, index.root(), None, 100 * MIB, OBSERVED).unwrap();
    let summary = findings.summary(&index);
    assert_eq!(
        summary["highlights"]["unexplained_top"][0]["path"],
        "C:\\Archive"
    );
    assert_eq!(summary["headline"]["unexplained_allocated"], 100 * MIB);
    assert_eq!(summary["breakdown"]["rule_matched_allocated"], 500 * MIB);
    assert_eq!(summary["headline"]["reclaimable_safe"], 0);
    assert_eq!(summary["headline"]["reclaimable_needs_review"], 0);
}

#[test]
fn overlapping_rules_claim_bytes_once_across_categories() {
    let mut fixture = Fixture::new();
    let project = fixture.dir(0, "workspace");
    fixture.file(project, "Cargo.toml", 0, OLD);
    let target = fixture.dir(project, "target");
    fixture.file(target, "CACHEDIR.TAG", 0, OLD);
    let build = fixture.rust_output(target);
    let temp_project = fixture.dir(build, "nested");
    fixture.file(temp_project, "package.json", 0, OLD);
    let modules = fixture.dir(temp_project, "node_modules");
    fixture.file(modules, "dependency", 180 * MIB, OLD);
    let index = fixture.finish();
    let matched = findings(&index, index.root());
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0]["rule"], "rust-target");
    assert_eq!(matched[0]["reclaimable"], 180 * MIB);
    assert!(
        insights::collect(&index, index.root(), Some("node"), 0, OBSERVED)
            .unwrap()
            .findings
            .is_empty()
    );
}

#[test]
fn project_names_without_generated_content_only_allow_review() {
    let mut fixture = Fixture::new();
    for (root, manifest, name) in [
        ("rust", "Cargo.toml", "target"),
        ("node", "package.json", "node_modules"),
        ("python", "pyproject.toml", ".venv"),
    ] {
        let root = fixture.dir(0, root);
        fixture.file(root, manifest, 0, OLD);
        let generated = fixture.dir(root, name);
        fixture.file(generated, "original_master.mov", 200 * MIB, OLD);
    }
    let index = fixture.finish();
    let items = findings(&index, index.root());
    assert_eq!(items.len(), 3);
    for item in items {
        assert_eq!(item["risk"], "review");
        assert_eq!(item["regenerable"], "unknown");
        assert_eq!(item["action"]["id"], "verify_contents");
        assert!(item["action"].get("command").is_none());
    }
    let path = index.resolve("C:/rust/target").unwrap();
    let explain = insights::explain_rules(&index, path, OBSERVED).unwrap();
    assert_eq!(explain[0]["risk"], "review");
}

#[test]
fn pip_cache_commands_are_limited_to_the_current_profile() {
    let profile = std::env::var("USERPROFILE").unwrap();
    let user = profile.rsplit(['\\', '/']).next().unwrap();
    let mut fixture = Fixture::new();
    let users = fixture.dir(0, "Users");
    for name in [user, "tsa-other-profile-fixture"] {
        let root = fixture.dir(users, name);
        let appdata = fixture.dir(root, "AppData");
        let local = fixture.dir(appdata, "Local");
        let pip = fixture.dir(local, "pip");
        let cache = fixture.dir(pip, "Cache");
        fixture.file(cache, "package.whl", 200 * MIB, OLD);
    }
    let index = fixture.finish();
    let items = findings(&index, index.root());
    assert_eq!(items.len(), 2);
    let current = items
        .iter()
        .find(|item| item["locations"][0]["current_user_profile"] == true)
        .unwrap();
    assert_eq!(current["action"]["current_user_only"], true);
    assert_eq!(current["action"]["command"], "pip cache purge");
    let other = items
        .iter()
        .find(|item| item["locations"][0]["current_user_profile"] == false)
        .unwrap();
    assert_eq!(other["risk"], "review");
    assert_eq!(other["action"]["id"], "review_other_profile");
    assert!(other["action"].get("command").is_none());
    assert_eq!(
        other["owner_profiles"][0],
        "C:\\Users\\tsa-other-profile-fixture"
    );
}

#[test]
fn finding_reclaims_a_hardlink_only_when_all_locations_are_selected() {
    let mut fixture = Fixture::new();
    let mut targets = Vec::new();
    for name in ["first", "second"] {
        let project = fixture.dir(0, name);
        fixture.file(project, "Cargo.toml", 0, OLD);
        let target = fixture.dir(project, "target");
        targets.push(target);
        fixture.file(target, "CACHEDIR.TAG", 0, OLD);
        let output = fixture.rust_output(target);
        fixture
            .builder
            .push(Entry {
                parent: Some(output),
                name: "shared.bin".to_owned(),
                kind: Kind::File,
                flags: 0,
                allocated: 200 * MIB,
                logical: 200 * MIB,
                created: OLD,
                modified: OLD,
                file_id: 800,
                links: 2,
            })
            .unwrap();
    }
    let index = fixture.finish();
    let whole = insights::collect(&index, index.root(), None, 0, OBSERVED).unwrap();
    assert_eq!(whole.findings.len(), 1);
    assert_eq!(whole.findings[0].allocated, 200 * MIB);
    assert_eq!(whole.findings[0].reclaimable, 200 * MIB);
    assert_eq!(
        whole.summary(&index)["breakdown"]["rule_matched_allocated"],
        200 * MIB
    );
    let one = findings(&index, targets[0]);
    assert_eq!(one[0]["reclaimable"], 0);
}

#[test]
fn runtime_disk_images_are_retained_outside_candidate_categories() {
    let mut fixture = Fixture::new();
    let users = fixture.dir(0, "Users");
    let profile = fixture.dir(users, "test");
    let app_data = fixture.dir(profile, "AppData");
    let roaming = fixture.dir(app_data, "Roaming");
    let code = fixture.dir(roaming, "Code");
    let cache = fixture.dir(code, "Cache");
    fixture.file(cache, "payload", 150 * MIB, OLD);
    let local = fixture.dir(app_data, "Local");
    let wsl = fixture.dir(local, "wsl");
    let distro = fixture.dir(wsl, "test-distro");
    fixture.file(distro, "ext4.vhdx", 17 * 1024 * MIB, OLD);
    let index = fixture.finish();
    let report = insights::collect(&index, index.root(), Some("dev-tools"), MIB, OBSERVED).unwrap();
    let summary = report.summary(&index);
    let breakdown = &summary["breakdown"];
    assert_eq!(breakdown["categories"][0]["allocated"], 150 * MIB);
    assert_eq!(
        breakdown["categories"][0]["top_findings"][0]["title"],
        "Visual Studio Code caches"
    );
    assert_eq!(
        breakdown["categories"][0]["top_findings"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(breakdown["retained"]["allocated"], 17 * 1024 * MIB);
    assert_eq!(
        breakdown["retained"]["top_findings"][0]["recommendation"],
        "keep_on_ssd"
    );
    assert_eq!(breakdown["rule_matched_allocated"], (17 * 1024 + 150) * MIB);
    assert_eq!(summary["headline"]["reclaimable_needs_review"], 150 * MIB);
}

#[test]
fn summary_counts_a_file_shared_between_two_findings_once() {
    let mut fixture = Fixture::new();
    let project = fixture.dir(0, "project");
    fixture.file(project, "Cargo.toml", 0, OLD);
    let target = fixture.dir(project, "target");
    let output = fixture.rust_output(target);
    let bin = fixture.dir(0, "$Recycle.Bin");
    for location in [output, bin] {
        fixture
            .builder
            .push(Entry {
                parent: Some(location),
                name: "shared.bin".to_owned(),
                kind: Kind::File,
                flags: 0,
                allocated: 200 * MIB,
                logical: 200 * MIB,
                created: OLD,
                modified: OLD,
                file_id: 800,
                links: 2,
            })
            .unwrap();
    }
    let index = fixture.finish();
    let whole = insights::collect(&index, index.root(), None, 0, OBSERVED).unwrap();
    assert_eq!(whole.findings.len(), 2);
    assert!(whole
        .findings
        .iter()
        .all(|finding| finding.allocated == 200 * MIB && finding.reclaimable == 0));
    let summary = whole.summary(&index);
    assert_eq!(summary["breakdown"]["rule_matched_allocated"], 200 * MIB);
    let categories = summary["breakdown"]["categories"].as_array().unwrap();
    assert_eq!(
        categories
            .iter()
            .map(|item| item["allocated"].as_u64().unwrap())
            .sum::<u64>(),
        200 * MIB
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
        let expected = if matches!(
            rule,
            "wsl-disk" | "docker-desktop-disk" | "windows-pagefile" | "windows-hiberfil"
        ) {
            0
        } else {
            100 * MIB
        };
        assert_eq!(matched[0]["reclaimable"], expected, "{rule}");
    }
}

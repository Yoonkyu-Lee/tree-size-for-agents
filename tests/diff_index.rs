use tsa::diff::{compare, Options};
use tsa::index::{flags, Accounting, Entry, IndexBuilder, Kind, MemoryIndex, Meta, NodeId};

const GIB: u64 = 1024 * 1024 * 1024;

struct Fixture(IndexBuilder);

impl Fixture {
    fn new(id: &str, free: u64, accounting: Option<Accounting>) -> Self {
        Self::with_identity(id, free, accounting, true)
    }

    fn with_identity(
        id: &str,
        free: u64,
        accounting: Option<Accounting>,
        stable_file_ids: bool,
    ) -> Self {
        let mut builder = IndexBuilder::new(Meta {
            snapshot_id: id.into(),
            volume: "C:".into(),
            volume_guid: "volume-fixture".into(),
            backend: "mft".into(),
            stable_file_ids,
            started_at: 1,
            finished_at: 2,
            nodes: 0,
            volume_size: 100 * GIB,
            volume_free: free,
            accounting,
            usn: None,
            incremental: None,
            incremental_fallback: None,
            open_tracked: None,
            last_full_check_unmatched_bytes: None,
            gaps: Vec::new(),
        });
        builder
            .push(Entry {
                parent: None,
                name: "C:".into(),
                kind: Kind::Dir,
                flags: 0,
                logical: 0,
                allocated: 0,
                created: 0,
                modified: 0,
                file_id: 1,
                links: 1,
            })
            .unwrap();
        Self(builder)
    }

    fn add(
        &mut self,
        parent: NodeId,
        name: &str,
        id: u64,
        kind: Kind,
        bytes: u64,
        flags: u32,
        links: u32,
    ) -> NodeId {
        self.0
            .push(Entry {
                parent: Some(parent),
                name: name.into(),
                kind,
                flags,
                logical: bytes,
                allocated: bytes,
                created: 0,
                modified: 0,
                file_id: id,
                links,
            })
            .unwrap()
    }

    fn dir(&mut self, parent: NodeId, name: &str, id: u64) -> NodeId {
        self.add(parent, name, id, Kind::Dir, 0, 0, 1)
    }

    fn file(&mut self, parent: NodeId, name: &str, id: u64, bytes: u64) {
        self.add(parent, name, id, Kind::File, bytes, 0, 1);
    }

    fn finish(self) -> MemoryIndex {
        self.0.build().unwrap()
    }
}

fn options() -> Options<'static> {
    Options {
        scope: None,
        min_delta: 0,
        limit: 15,
    }
}

#[test]
fn an_intact_20_gib_folder_move_is_one_move_and_no_growth() {
    let mut old = Fixture::new("old", 10 * GIB, None);
    let from = old.dir(0, "src", 2);
    let folder = old.dir(from, "payload", 3);
    old.file(folder, "image", 4, 20 * GIB);
    old.dir(0, "dst", 5);
    let mut new = Fixture::new("new", 10 * GIB, None);
    new.dir(0, "src", 2);
    let to = new.dir(0, "dst", 5);
    let folder = new.dir(to, "payload", 3);
    new.file(folder, "image", 4, 20 * GIB);
    let (old, new) = (old.finish(), new.finish());
    let report = compare(&old, &new, &options()).unwrap();
    assert_eq!(report.summary.observed_allocated_delta, 0);
    assert_eq!(report.summary.moved_bytes, 20 * GIB);
    assert_eq!(report.moved.len(), 1);
    assert_eq!(
        report.moved[0].moved_from.as_deref(),
        Some(r"C:\src\payload")
    );
    assert_eq!(report.moved[0].moved_to.as_deref(), Some(r"C:\dst\payload"));
    assert!(report.grown.is_empty() && report.shrunk.is_empty());
    let report = compare(
        &old,
        &new,
        &Options {
            scope: Some("C:/src"),
            ..options()
        },
    )
    .unwrap();
    assert_eq!(report.summary.scope_allocated_delta, Some(-20 * GIB as i64));
    assert_eq!(report.moved.len(), 1);
}

#[test]
fn adding_an_alias_changes_the_folder_stat_but_never_the_volume_total() {
    let mut old = Fixture::new("old", 42, None);
    let a = old.dir(0, "a", 2);
    old.dir(0, "b", 3);
    old.file(a, "real", 4, GIB);
    let mut new = Fixture::new("new", 42, None);
    let a = new.dir(0, "a", 2);
    let b = new.dir(0, "b", 3);
    new.add(a, "real", 4, Kind::File, GIB, 0, 2);
    new.add(b, "alias", 4, Kind::File, GIB, 0, 2);
    let report = compare(
        &old.finish(),
        &new.finish(),
        &Options {
            scope: Some("C:/b"),
            ..options()
        },
    )
    .unwrap();
    assert_eq!(report.summary.scope_allocated_delta, Some(GIB as i64));
    assert_eq!(report.summary.observed_allocated_delta, 0);
    assert_eq!(report.summary.moved_bytes, 0);
    assert!(report.grown.is_empty() && report.shrunk.is_empty() && report.moved.is_empty());
}

#[test]
fn replacement_keeps_file_identities_separate_and_flags_incomplete_evidence() {
    let mut old = Fixture::new("old", 42, None);
    let a = old.add(0, "a", 2, Kind::Dir, 0, flags::INCOMPLETE, 1);
    old.add(a, "payload", 4, Kind::File, 8, flags::INCOMPLETE, 1);
    let mut new = Fixture::new("new", 15, None);
    let a = new.dir(0, "a", 2);
    new.file(a, "payload", 5, 20);
    let report = compare(&old.finish(), &new.finish(), &options()).unwrap();
    assert_eq!(report.grown.len(), 1);
    let change = &report.grown[0];
    assert_eq!(change.path, r"C:\a\payload");
    assert_eq!((change.allocated_delta, change.files_delta), (20, 1));
    assert_eq!((change.old_allocated, change.new_allocated), (0, 20));
    assert!(change.incomplete && !change.existed_before && change.exists_now);
    assert_eq!(report.shrunk[0].allocated_delta, -8);
    assert!(report.shrunk[0].existed_before && !report.shrunk[0].exists_now);
    assert_eq!(report.summary.observed_allocated_delta, 12);
    assert_eq!(report.summary.unexplained_delta, 15);
}

fn assert_conserved(report: &tsa::diff::Report) {
    let visible = report
        .grown
        .iter()
        .chain(&report.shrunk)
        .chain(&report.moved)
        .map(|row| row.allocated_delta)
        .sum::<i64>();
    assert_eq!(
        visible + report.rest_delta,
        report.summary.observed_allocated_delta
    );
}

#[test]
fn file_replaced_by_directory_keeps_the_deleted_file_and_conserves_the_total() {
    let mut old = Fixture::new("old", 42, None);
    old.file(0, "x", 2, 2 * GIB);
    let mut new = Fixture::new("new", 42, None);
    let folder = new.dir(0, "x", 3);
    new.file(folder, "y", 4, GIB);
    let (old, new) = (old.finish(), new.finish());
    let report = compare(&old, &new, &options()).unwrap();
    assert_eq!(report.grown[0].path, r"C:\x\y");
    let removed = &report.shrunk[0];
    assert_eq!(removed.path, r"C:\x");
    assert!(!removed.is_dir && removed.existed_before && !removed.exists_now);
    assert_eq!(removed.old_allocated, 2 * GIB);
    assert_eq!(report.summary.observed_allocated_delta, -(GIB as i64));
    assert_conserved(&report);
    for query in [
        Options {
            limit: 0,
            ..options()
        },
        Options {
            min_delta: 2 * GIB,
            ..options()
        },
        Options {
            scope: Some("C:/x/y"),
            ..options()
        },
    ] {
        assert_conserved(&compare(&old, &new, &query).unwrap());
    }
    assert_conserved(&compare(&new, &old, &options()).unwrap());
}

#[test]
fn a_move_of_a_scope_ancestor_is_visible_from_either_endpoint() {
    let snapshot = |id, path| {
        let mut snapshot = Fixture::new(id, 42, None);
        let top = snapshot.dir(0, path, 2);
        let sub = snapshot.dir(top, "sub", 3);
        snapshot.file(sub, "payload", 4, GIB);
        snapshot.finish()
    };
    let (old, new) = (snapshot("old", "A"), snapshot("new", "B"));
    for (scope, expected) in [("C:/A/sub", -(GIB as i64)), ("C:/B/sub", GIB as i64)] {
        let report = compare(
            &old,
            &new,
            &Options {
                scope: Some(scope),
                ..options()
            },
        )
        .unwrap();
        assert_eq!(report.summary.scope_allocated_delta, Some(expected));
        assert_eq!(report.moved.len(), 1);
        assert_eq!(report.moved[0].moved_from.as_deref(), Some(r"C:\A"));
        assert_eq!(report.moved[0].moved_to.as_deref(), Some(r"C:\B"));
        assert_conserved(&report);
    }
}

#[test]
fn an_absent_path_under_an_incomplete_directory_is_uncertain() {
    let mut old = Fixture::new("old", 42, None);
    old.add(0, "a", 2, Kind::Dir, 0, flags::INCOMPLETE, 1);
    let mut new = Fixture::new("new", 15, None);
    let a = new.dir(0, "a", 2);
    new.file(a, "payload", 5, 20);
    let report = compare(&old.finish(), &new.finish(), &options()).unwrap();
    assert_eq!(report.grown[0].path, r"C:\a\payload");
    assert!(report.grown[0].incomplete);
    assert!(!report.grown[0].existed_before);
}

#[test]
fn summary_exposes_both_accounting_components_and_keeps_the_free_space_equation() {
    let accounting = |reserved, metadata| {
        Some(Accounting {
            physical_used_bytes: 123,
            reserved_free_bytes: reserved,
            non_data_metadata_bytes: metadata,
            observed_at: 2,
        })
    };
    let mut old = Fixture::new("old", 42, accounting(20, 13));
    old.file(0, "cache", 32, 20);
    let mut new = Fixture::new("new", 12, accounting(27, 21));
    new.file(0, "cache", 32, 30);
    let summary = compare(&old.finish(), &new.finish(), &options())
        .unwrap()
        .summary;
    assert_eq!(summary.free_delta, -30);
    assert_eq!(summary.observed_allocated_delta, 10);
    assert_eq!(summary.unexplained_delta, 20);
    assert_eq!(summary.reserved_free_delta, Some(7));
    assert_eq!(summary.non_data_metadata_delta, Some(8));
    assert_eq!(summary.other_unexplained_delta, Some(5));
}

#[test]
fn output_limits_count_the_omitted_disjoint_changes() {
    let old = Fixture::new("old", 90, None);
    let mut new = Fixture::new("new", 42, None);
    new.file(0, "large", 21, 30);
    new.file(0, "small", 22, 18);
    let report = compare(
        &old.finish(),
        &new.finish(),
        &Options {
            limit: 1,
            ..options()
        },
    )
    .unwrap();
    assert_eq!(report.grown[0].path, r"C:\large");
    assert_eq!((report.rest_count, report.rest_delta), (1, 18));
}

#[test]
fn subthreshold_changes_roll_up_to_the_nearest_directory_by_sign() {
    let mut old = Fixture::new("old", 90, None);
    let workspace = old.dir(0, "work", 2);
    let cache = old.dir(workspace, "cache", 3);
    old.file(cache, "old-large", 7, 72);
    old.file(cache, "old-small", 8, 38);

    let mut new = Fixture::new("new", 90, None);
    let workspace = new.dir(0, "work", 2);
    let cache = new.dir(workspace, "cache", 3);
    new.file(cache, "new-large", 4, 85);
    new.file(cache, "new-small", 5, 45);
    new.file(cache, "shown-directly", 6, 101);
    new.file(workspace, "loose", 9, 7);

    let old = old.finish();
    let new = new.finish();
    let report = compare(
        &old,
        &new,
        &Options {
            min_delta: 100,
            ..options()
        },
    )
    .unwrap();
    assert_eq!(
        report
            .grown
            .iter()
            .map(|row| (&*row.path, row.allocated_delta, row.rolled_up))
            .collect::<Vec<_>>(),
        [
            (r"C:\work\cache", 130, 2),
            (r"C:\work\cache\shown-directly", 101, 0)
        ]
    );
    assert_eq!(report.shrunk[0].path, r"C:\work\cache");
    assert_eq!(
        (report.shrunk[0].allocated_delta, report.shrunk[0].rolled_up),
        (-110, 2)
    );
    assert_eq!((report.rest_count, report.rest_delta), (1, 7));
    assert_conserved(&report);
    let scoped = compare(
        &old,
        &new,
        &Options {
            scope: Some(r"C:\work\cache"),
            min_delta: 100,
            limit: 1,
        },
    )
    .unwrap();
    assert_eq!(scoped.grown[0].path, r"C:\work\cache");
    assert_eq!(scoped.rest_delta, 108);
    assert_conserved(&scoped);
}

#[test]
fn small_changes_can_roll_up_to_the_volume_root_or_remain_below_the_threshold() {
    let old = Fixture::new("old", 90, None).finish();
    let mut new = Fixture::new("new", 90, None);
    let a = new.dir(0, "a", 2);
    let b = new.dir(0, "b", 3);
    new.file(a, "payload", 4, 60);
    new.file(b, "payload", 5, 40);
    let new = new.finish();
    let report = compare(
        &old,
        &new,
        &Options {
            min_delta: 100,
            ..options()
        },
    )
    .unwrap();
    assert_eq!(report.grown[0].path, "C:\\");
    assert_eq!(report.grown[0].rolled_up, 2);
    assert_eq!(report.rest_delta, 0);
    assert_conserved(&report);
    let report = compare(
        &old,
        &new,
        &Options {
            min_delta: 101,
            ..options()
        },
    )
    .unwrap();
    assert!(report.grown.is_empty());
    assert_eq!((report.rest_count, report.rest_delta), (2, 100));
    assert_conserved(&report);
}

#[test]
fn a_qualifying_roll_up_can_absorb_small_changes_at_its_nearest_shared_parent() {
    let mut old = Fixture::new("old", 90, None);
    old.file(0, "removed", 2, 150);
    let mut new = Fixture::new("new", 90, None);
    let work = new.dir(0, "work", 3);
    let cache = new.dir(work, "cache", 4);
    new.file(cache, "medium", 5, 75);
    new.file(cache, "small", 6, 45);
    new.file(work, "loose", 7, 19);
    new.file(0, "direct", 8, 101);
    let report = compare(
        &old.finish(),
        &new.finish(),
        &Options {
            min_delta: 100,
            ..options()
        },
    )
    .unwrap();
    assert_eq!(
        (report.summary.observed_allocated_delta, report.rest_delta),
        (90, 0)
    );
    assert_eq!(report.grown[0].path, r"C:\work");
    assert_eq!(
        (report.grown[0].allocated_delta, report.grown[0].rolled_up),
        (139, 3)
    );
    assert_eq!(
        (report.grown[1].allocated_delta, report.grown[1].rolled_up),
        (101, 0)
    );
    assert_conserved(&report);
}

#[test]
fn zero_net_change_can_require_roll_ups_in_both_directions() {
    let mut old = Fixture::new("old", 90, None);
    let gone = old.dir(0, "gone", 2);
    old.file(gone, "one", 3, 63);
    old.file(gone, "two", 4, 62);
    old.file(0, "loose-old", 5, 50);
    let mut new = Fixture::new("new", 90, None);
    let added = new.dir(0, "added", 6);
    new.file(added, "one", 7, 54);
    new.file(added, "two", 8, 61);
    new.file(0, "loose-new", 9, 60);
    let report = compare(
        &old.finish(),
        &new.finish(),
        &Options {
            min_delta: 100,
            ..options()
        },
    )
    .unwrap();
    assert_eq!(report.summary.observed_allocated_delta, 0);
    assert_eq!(report.rest_delta, 0);
    assert_eq!(
        (report.grown[0].allocated_delta, report.grown[0].rolled_up),
        (175, 3)
    );
    assert_eq!(
        (report.shrunk[0].allocated_delta, report.shrunk[0].rolled_up),
        (-175, 3)
    );
    assert_conserved(&report);
}

#[test]
fn different_volume_guid_is_rejected() {
    let make = |volume_guid: &str| {
        let mut builder = IndexBuilder::new(Meta {
            snapshot_id: "sample".into(),
            volume: "C:".into(),
            volume_guid: volume_guid.into(),
            backend: "mft".into(),
            stable_file_ids: true,
            started_at: 1,
            finished_at: 2,
            nodes: 0,
            volume_size: 0,
            volume_free: 0,
            accounting: None,
            usn: None,
            incremental: None,
            incremental_fallback: None,
            open_tracked: None,
            last_full_check_unmatched_bytes: None,
            gaps: Vec::new(),
        });
        builder
            .push(Entry {
                parent: None,
                name: "C:".into(),
                kind: Kind::Dir,
                flags: 0,
                logical: 0,
                allocated: 0,
                created: 0,
                modified: 0,
                file_id: 1,
                links: 1,
            })
            .unwrap();
        builder.build().unwrap()
    };
    assert!(compare(&make("volume-a"), &make("volume-b"), &options()).is_err());
}

#[test]
fn scan_local_ids_cannot_be_compared() {
    let unstable = Fixture::with_identity("old-dir", 10, None, false).finish();
    let stable = Fixture::new("new", 5, None).finish();
    let error = compare(&unstable, &stable, &options()).err().unwrap();
    assert!(error.contains("--backend mft"));
}

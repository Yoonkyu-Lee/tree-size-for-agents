use tsa::index::{flags, Entry, Index, IndexBuilder, Kind, Meta};

fn entry(
    parent: Option<u32>,
    name: &str,
    kind: Kind,
    file_id: u64,
    size: u64,
    links: u32,
) -> Entry {
    Entry {
        parent,
        name: name.into(),
        kind,
        flags: 0,
        logical: size,
        allocated: size,
        created: 0,
        modified: 1,
        file_id,
        links,
    }
}

fn builder() -> IndexBuilder {
    IndexBuilder::new(Meta {
        snapshot_id: "fixture".into(),
        volume: "R:".into(),
        volume_guid: String::new(),
        backend: "dir".into(),
        stable_file_ids: false,
        started_at: 0,
        finished_at: 1,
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
    })
}

#[test]
fn hardlink_pair() {
    const MIB: u64 = 1 << 20;
    const KIB4: u64 = 4 << 10;
    let mut builder = builder();
    let first = builder
        .push(entry(Some(4), "big.bin", Kind::File, 9, MIB, 2))
        .unwrap();
    let second = builder
        .push(entry(Some(3), "big.bin", Kind::File, 9, MIB, 2))
        .unwrap();
    builder
        .push(entry(Some(3), "own.bin", Kind::File, 10, KIB4, 1))
        .unwrap();
    let b = builder
        .push(entry(Some(5), "b", Kind::Dir, 3, 0, 1))
        .unwrap();
    let a = builder
        .push(entry(Some(5), "a", Kind::Dir, 4, 0, 1))
        .unwrap();
    let root = builder.push(entry(None, "R:", Kind::Dir, 5, 0, 1)).unwrap();
    let index = builder.build().unwrap();
    assert_eq!(index.root(), root);
    for (id, allocated, reclaimable, files, dirs) in [
        (root, MIB + KIB4, MIB + KIB4, 3, 2),
        (a, MIB, 0, 1, 0),
        (b, MIB + KIB4, KIB4, 2, 0),
    ] {
        let stat = index.stat(id);
        assert_eq!(
            (stat.logical, stat.allocated, stat.reclaimable),
            (allocated, allocated, reclaimable)
        );
        assert_eq!((stat.files, stat.dirs, stat.newest), (files, dirs, 1));
    }
    let mut links = index.same_file(first);
    links.sort_unstable();
    assert_eq!(links, [first, second]);
    assert_eq!(index.resolve("r:/A/BIG.bin"), Some(first));
    assert_eq!(index.resolve("R:\\b\\big.bin"), Some(second));
    assert_eq!(index.path(second), "R:\\b\\big.bin");
}

#[test]
fn reclaimable_requires_confirmed_link_count() {
    let mut builder = builder();
    let root = builder.push(entry(None, "R:", Kind::Dir, 0, 0, 1)).unwrap();
    let dir = builder
        .push(entry(Some(root), "folder", Kind::Dir, 1, 0, 1))
        .unwrap();
    for (name, file, links) in [("a", 2, 3), ("b", 2, 3), ("c", 3, 0), ("d", 4, 1)] {
        builder
            .push(entry(Some(dir), name, Kind::File, file, 4096, links))
            .unwrap();
    }
    let mut omitted = entry(Some(dir), "denied", Kind::Dir, 5, 0, 1);
    omitted.flags = flags::INCOMPLETE;
    builder.push(omitted).unwrap();
    let index = builder.build().unwrap();
    assert_eq!(index.stat(dir).allocated, 3 * 4096);
    assert_eq!(index.stat(dir).reclaimable, 4096);
    assert_eq!(index.stat(root).flags, flags::INCOMPLETE);
}

#[test]
fn repeated_observations_do_not_account_for_an_unseen_hardlink() {
    for (links, reclaimable) in [(2, 0), (1, 4096)] {
        let mut builder = builder();
        let root = builder.push(entry(None, "R:", Kind::Dir, 0, 0, 1)).unwrap();
        let first = builder
            .push(entry(Some(root), "same.bin", Kind::File, 42, 4096, links))
            .unwrap();
        let repeated = builder
            .push(entry(Some(root), "same.bin", Kind::File, 42, 4096, links))
            .unwrap();
        let index = builder.build().unwrap();
        assert_eq!(index.stat(root).allocated, 4096);
        assert_eq!(index.stat(root).files, 1);
        for id in [root, first, repeated] {
            assert_eq!(index.stat(id).reclaimable, reclaimable);
        }
    }
}

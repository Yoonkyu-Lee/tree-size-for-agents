use super::*;
use crate::index::{Index, IndexBuilder, Meta};
use std::collections::BTreeMap;

const SIZE: usize = 1024;

fn put<const N: usize>(out: &mut [u8], offset: usize, value: [u8; N]) {
    out[offset..offset + N].copy_from_slice(&value);
}

fn reference(slot: u64) -> Reference {
    Reference::of(slot, 1)
}

fn record(
    directory: bool,
    seq: u16,
    base: u64,
    names: &[(u64, &str)],
    attributes: Vec<Vec<u8>>,
) -> [u8; SIZE] {
    let mut bytes = [0; SIZE];
    put(&mut bytes, 0, *b"FILE");
    put(&mut bytes, 4, 48u16.to_le_bytes());
    put(&mut bytes, 6, 3u16.to_le_bytes());
    put(&mut bytes, 16, seq.to_le_bytes());
    put(&mut bytes, 18, (names.len() as u16).to_le_bytes());
    put(&mut bytes, 20, 56u16.to_le_bytes());
    put(
        &mut bytes,
        22,
        (1u16 | (u16::from(directory) << 1)).to_le_bytes(),
    );
    put(&mut bytes, 28, (SIZE as u32).to_le_bytes());
    put(&mut bytes, 32, base.to_le_bytes());
    let mut at = 56;
    for attr in names
        .iter()
        .map(|(parent, name)| filename(*parent, name))
        .chain(attributes)
    {
        bytes[at..at + attr.len()].copy_from_slice(&attr);
        at += attr.len();
    }
    put(&mut bytes, at, u32::MAX.to_le_bytes());
    put(&mut bytes, 24, (at as u32 + 8).to_le_bytes());
    let marker = 0x8217u16.to_le_bytes();
    put(&mut bytes, 48, marker);
    for (offset, tail) in [(50, 510), (52, 1022)] {
        let replaced: [u8; 2] = bytes[tail..tail + 2].try_into().unwrap();
        put(&mut bytes, offset, replaced);
        put(&mut bytes, tail, marker);
    }
    bytes
}

fn filename(parent: u64, name: &str) -> Vec<u8> {
    let text: Vec<_> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut value = vec![0; 66];
    put(&mut value, 0, reference(parent).0.to_le_bytes());
    value[64] = (text.len() / 2) as u8;
    value[65] = 1;
    value.extend(text);
    resident(0x30, &value)
}

fn resident(kind: u32, value: &[u8]) -> Vec<u8> {
    let len = (24 + value.len()).next_multiple_of(8);
    let mut attr = vec![0; len];
    put(&mut attr, 0, kind.to_le_bytes());
    put(&mut attr, 4, (len as u32).to_le_bytes());
    put(&mut attr, 16, (value.len() as u32).to_le_bytes());
    put(&mut attr, 20, 24u16.to_le_bytes());
    attr[24..24 + value.len()].copy_from_slice(value);
    attr
}

fn allocated_attr(kind: u32, id: u16, name: &str, clusters: u8) -> Vec<u8> {
    let name: Vec<_> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mapping = (64 + name.len()).next_multiple_of(8);
    let len = mapping + 8;
    let mut attr = vec![0; len];
    put(&mut attr, 0, kind.to_le_bytes());
    put(&mut attr, 4, (len as u32).to_le_bytes());
    attr[8] = 1;
    attr[9] = (name.len() / 2) as u8;
    put(&mut attr, 10, 64u16.to_le_bytes());
    put(&mut attr, 14, id.to_le_bytes());
    put(&mut attr, 24, (u64::from(clusters) - 1).to_le_bytes());
    put(&mut attr, 32, (mapping as u16).to_le_bytes());
    let bytes = (u64::from(clusters) * 4096).to_le_bytes();
    put(&mut attr, 40, bytes);
    put(&mut attr, 48, bytes);
    attr[64..64 + name.len()].copy_from_slice(&name);
    attr[mapping..mapping + 4].copy_from_slice(&[0x11, clusters, 70, 0]);
    attr
}

fn attr_list() -> Vec<u8> {
    let mut item = [0; 40];
    put(&mut item, 0, DATA.to_le_bytes());
    put(&mut item, 4, 40u16.to_le_bytes());
    item[6] = 3;
    item[7] = 26;
    put(&mut item, 16, reference(24).0.to_le_bytes());
    put(&mut item, 24, 7u16.to_le_bytes());
    for (index, code) in "ads".encode_utf16().enumerate() {
        put(&mut item, 26 + index * 2, code.to_le_bytes());
    }
    resident(LIST, &item)
}

fn disk_image(stage: u8) -> Vec<[u8; SIZE]> {
    let mut disk = vec![[0u8; SIZE]; 28];
    for (slot, parent, name) in [(5, 5, "."), (16, 5, "a"), (17, 5, "b")] {
        disk[slot] = record(true, 1, 0, &[(parent, name)], vec![]);
    }
    let (folder, title) = if stage == 0 {
        (16, "pack")
    } else {
        (17, "moved")
    };
    disk[18] = record(true, 1, 0, &[(folder, title)], vec![]);
    let mut anchor = vec![allocated_attr(DATA, 1, "", if stage == 0 { 1 } else { 2 })];
    anchor.push(allocated_attr(0xa0, 2, "", if stage == 0 { 1 } else { 3 }));
    if stage < 3 {
        anchor.push(attr_list());
        let clusters = if stage < 2 { 2 } else { 4 };
        disk[24] = record(
            false,
            1,
            reference(20).0,
            &[],
            vec![allocated_attr(DATA, 7, "ads", clusters)],
        );
    }
    let mut links = vec![(16, "anchor")];
    if (1..3).contains(&stage) {
        links.push((17, "shared"));
    }
    disk[20] = record(false, 1, 0, &links, anchor);
    let mut member = vec![allocated_attr(DATA, 1, "", 1)];
    if (1..3).contains(&stage) {
        member.push(allocated_attr(DATA, 2, "note", 2));
    }
    disk[21] = record(false, 1, 0, &[(18, "member")], member);
    if stage == 0 {
        disk[22] = record(
            false,
            1,
            0,
            &[(16, "doomed")],
            vec![allocated_attr(DATA, 1, "", 1)],
        );
        disk[23] = record(
            false,
            1,
            0,
            &[(16, "removed")],
            vec![allocated_attr(DATA, 1, "", 1)],
        );
    } else {
        disk[22] = record(
            false,
            2,
            0,
            &[(16, "replacement")],
            vec![allocated_attr(DATA, 1, "", 2)],
        );
        disk[25] = record(
            false,
            1,
            0,
            &[(17, "created")],
            vec![allocated_attr(DATA, 1, "", 1)],
        );
    }
    disk
}

fn parser() -> Mft {
    Mft {
        volume: File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")).unwrap(),
        journal: Err("test".into()),
        started_at: 0,
        cluster: 4096,
        total_clusters: 1024,
        alignment: 4096,
        sector: 512,
        record_size: SIZE,
        valid: (28 * SIZE) as u64,
        runs: vec![],
        read_elapsed: Duration::ZERO,
        read_bytes: 0,
        reads: [IoCount::default(); 6],
        cached_records: 0,
    }
}

fn fixture_reply(slot: u64, body: &[u8; SIZE]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(12 + SIZE);
    bytes.extend(slot.to_le_bytes());
    bytes.extend((SIZE as u32).to_le_bytes());
    bytes.extend(body);
    bytes
}

fn update(parser: &mut Mft, disk: &[[u8; SIZE]], slot: u64) -> io::Result<Update> {
    let (found, bytes) = disk
        .iter()
        .enumerate()
        .take(slot as usize + 1)
        .rfind(|(_, bytes)| bytes.get(..4) == Some(b"FILE"))
        .unwrap();
    let Some(reply) = file_record_reply(slot, &fixture_reply(found as u64, bytes))? else {
        return Ok(Update::Absent);
    };
    if reply.owner.0 != 0 {
        return Ok(Update::Extension(reply.owner));
    }
    let cache = RecordCache {
        first: 0,
        bytes: bytemuck::cast_slice(disk),
    };
    let mut bytes = *bytes;
    let record = parser
        .parse(&mut bytes, slot, None, false, |parser, extension, _| {
            parser.record(extension.index(), Purpose::Extension, Some(cache))
        })?
        .unwrap();
    assert_eq!(record.reference, reply.reference);
    Ok(Update::Record(record))
}

fn full(parser: &mut Mft, disk: &[[u8; SIZE]]) -> Vec<Option<FileRecord>> {
    disk.iter()
        .enumerate()
        .map(|(ordinal, bytes)| {
            if bytes[0] == 0 {
                return None;
            }
            match update(parser, disk, ordinal as u64).unwrap() {
                Update::Record(record) => Some(record),
                Update::Absent | Update::Extension(_) => None,
            }
        })
        .collect()
}

fn journal(slots: &[u64]) -> BTreeSet<u64> {
    let mut bytes = 600i64.to_le_bytes().to_vec();
    for (ordinal, &slot) in slots.iter().enumerate() {
        let mut record = [0; 64];
        put(&mut record, 0, 64u32.to_le_bytes());
        put(&mut record, 4, 2u16.to_le_bytes());
        put(&mut record, 8, reference(slot).0.to_le_bytes());
        put(&mut record, 24, (100i64 + ordinal as i64).to_le_bytes());
        bytes.extend(record);
    }
    let mut changes = usn::Changes::default();
    assert_eq!(
        usn::read_batch(&bytes, 100, 500, &mut changes, 12).unwrap(),
        500
    );
    changes.records.into_iter().map(Reference::index).collect()
}

#[test]
fn incremental_extension_uses_kernel_bytes_even_when_raw_identity_matches() {
    let stale = disk_image(1);
    let current = disk_image(2);
    let mut parser = parser();
    let Update::Record(stale_base) = update(&mut parser, &stale, 20).unwrap() else {
        panic!()
    };
    assert_eq!(stale_base.details.allocated, 4 * 4096);
    let mut base = current[20];
    let record = parser
        .parse(&mut base, 20, None, false, |disk, extension, owner| {
            let mut reply = fixture_reply(extension.index(), &current[24]);
            let decoded = file_record_reply(extension.index(), &reply)?;
            assert_eq!(decoded.as_ref().unwrap().reference, extension);
            assert!(disk
                .kernel_extension(None, extension, owner, &mut reply)
                .is_err());
            disk.kernel_extension(decoded, extension, owner, &mut reply)
        })
        .unwrap()
        .unwrap();
    assert_eq!(record.details.allocated, 6 * 4096);
}

#[test]
fn stale_kernel_fixup_backups_require_matching_restored_raw_attributes() {
    let mut current = disk_image(2)[24];
    let mut kernel = current;
    kernel[510..512].copy_from_slice(&current[50..52]);
    kernel[1022..1024].copy_from_slice(&current[52..54]);
    put(&mut kernel, 50, 0x1234u16.to_le_bytes());
    assert!(ntfs::prepare_kernel_record(&mut kernel).is_err());
    let mut stale = disk_image(1)[24];
    assert!(ntfs::verify_restored_kernel_record(&mut kernel, &mut stale).is_err());
    ntfs::verify_restored_kernel_record(&mut kernel, &mut current).unwrap();
    let segment = Segment::open(&mut kernel).unwrap().unwrap();
    assert_eq!(segment.reference(24), reference(24));
    assert_eq!(segment.base, reference(20));
}

#[test]
fn a_child_creation_refreshes_parent_index_allocation_without_a_parent_event() {
    let mut parser = parser();
    let disk = disk_image(0);
    let image = pack(&full(&mut parser, &disk), 0).unwrap();
    let mut disk = disk;
    disk[16] = record(
        true,
        1,
        0,
        &[(5, "a")],
        vec![allocated_attr(0xa0, 1, "", 3)],
    );
    disk[25] = record(
        false,
        1,
        0,
        &[(16, "new")],
        vec![allocated_attr(DATA, 1, "", 1)],
    );
    let mut journal = usn::Changes::default();
    journal.records.insert(reference(25));
    journal.parents.insert(reference(16));
    let (mut pending, parent_only) = changed_slots(&journal, &[]);
    assert_eq!(parent_only, BTreeSet::from([16]));
    // The fixture has no live fixed metadata beyond the root.
    pending.retain(|slot| *slot >= 16);
    let base = image.view();
    let edits = apply_changes(
        base.slots,
        &extension_owners(&base).unwrap(),
        pending,
        2,
        |slot| update(&mut parser, &disk, slot),
    )
    .unwrap();
    let image = merge_edits(&base, base.slots, edits).unwrap();
    let parent = image
        .records
        .iter()
        .find(|row| row.reference == reference(16).0)
        .unwrap();
    assert_eq!(parent.metadata_clusters, 3);
}

fn index(entries: Vec<Entry>, optimized: bool) -> impl Index {
    let mut builder = IndexBuilder::new(Meta {
        snapshot_id: String::new(),
        volume: "C:".into(),
        volume_guid: "fixture".into(),
        backend: "mft".into(),
        stable_file_ids: true,
        started_at: 0,
        finished_at: 0,
        nodes: 0,
        volume_size: 0,
        volume_free: 0,
        gaps: Vec::new(),
        accounting: None,
        usn: None,
        incremental: None,
        incremental_fallback: None,
        open_tracked: None,
        last_full_check_unmatched_bytes: None,
    });
    for entry in entries {
        builder.push(entry).unwrap();
    }
    if optimized {
        builder.build_from_mft(28).unwrap()
    } else {
        builder.build().unwrap()
    }
}

fn stats(index: &dyn Index) -> BTreeMap<String, (u64, u32, u64, u64)> {
    (0..index.len())
        .map(|id| {
            let stat = index.stat(id);
            (
                index.path(id),
                (stat.file_id, stat.links, stat.allocated, stat.reclaimable),
            )
        })
        .collect()
}

#[test]
fn byte_fixtures_cover_slot_reuse_links_directory_moves_streams_and_extension_only_updates() {
    let mut parser = parser();
    let mut image = pack(&full(&mut parser, &disk_image(0)), 0).unwrap();
    for (stage, changes) in [
        (1, &[18, 20, 21, 22, 22, 23, 24, 25][..]),
        (2, &[24][..]),
        (3, &[20, 21, 24][..]),
    ] {
        let disk = disk_image(stage);
        let encoded = image.sections(&image.header().unwrap()).concat();
        let mut aligned = vec![0u64; encoded.len().div_ceil(8)];
        let bytes = bytemuck::cast_slice_mut(&mut aligned);
        bytes[..encoded.len()].copy_from_slice(&encoded);
        let view = raw::View::decode(&bytes[..encoded.len()]).unwrap();
        let owners = extension_owners(&view).unwrap();
        let edits = apply_changes(view.slots, &owners, journal(changes), 12, |slot| {
            update(&mut parser, &disk, slot)
        })
        .unwrap();
        image = merge_edits(&view, view.slots, edits).unwrap();
        let metadata: u64 = image
            .records
            .iter()
            .map(|record| record.metadata_clusters)
            .sum();
        let actual = index(assemble_packed("C:", &image).unwrap(), true);
        let records = full(&mut parser, &disk);
        let full_metadata: u64 = records
            .iter()
            .flatten()
            .map(|record| record.details.metadata_clusters)
            .sum();
        let observed = assemble("C:", records, Vec::new()).unwrap();
        assert!(observed.gaps.is_empty(), "{:?}", observed.gaps);
        let expected = index(observed.entries, false);
        assert_eq!(metadata, full_metadata);
        assert_eq!(stats(&actual), stats(&expected));
        assert!(actual.resolve(r"C:\a\doomed").is_none());
        assert!(actual.resolve(r"C:\a\removed").is_none());
        assert_eq!(
            actual
                .stat(actual.resolve(r"C:\a\replacement").unwrap())
                .file_id,
            Reference::of(22, 2).0
        );
        assert!(actual.resolve(r"C:\b\moved\member").is_some());
        let anchor = actual.stat(actual.resolve(r"C:\a\anchor").unwrap());
        assert_eq!(
            anchor.allocated,
            [0, 4 * 4096, 6 * 4096, 2 * 4096][stage as usize]
        );
        assert_eq!(anchor.links, if stage < 3 { 2 } else { 1 });
    }
}

#[test]
fn failure_to_read_a_record_does_not_delete_the_previous_identity() {
    let mut parser = parser();
    let disk = disk_image(0);
    let image = pack(&full(&mut parser, &disk), 0).unwrap();
    let result = apply_changes(
        image.slots,
        &HashMap::new(),
        BTreeSet::from([22]),
        1,
        |_| Err(io::Error::from(io::ErrorKind::PermissionDenied)),
    );
    assert!(result.err().unwrap().starts_with("file_record_read_failed"));
    assert!(image
        .records
        .iter()
        .any(|record| record.reference == reference(22).0));
    let bytes = fixture_reply(Reference::of(22, 3).0, &disk[22]);
    assert!(file_record_reply(22, &bytes).is_err());
}

#[test]
fn validated_kernel_reply_can_supply_a_reused_slots_current_sequence() {
    let disk = disk_image(1);
    let body = disk[22];
    let mut restored = body;
    restored[510..512].copy_from_slice(&body[50..52]);
    restored[1022..1024].copy_from_slice(&body[52..54]);
    ntfs::prepare_kernel_record(&mut restored).unwrap();
    assert_eq!(restored, body);
    let reply = file_record_reply(22, &fixture_reply(22, &body))
        .unwrap()
        .unwrap();
    let mut parser = parser();
    let mut before = disk_image(0)[22];
    assert!(parser
        .decode_live_record(22, reply.reference, reply.owner, &mut before)
        .is_err());
    let Update::Record(record) = parser
        .decode_live_record(22, reply.reference, reply.owner, &mut restored)
        .unwrap()
    else {
        panic!("reused slot has a live base record")
    };
    assert_eq!(record.reference, Reference::of(22, 2));
    assert_eq!(record.details.names[0].text, "replacement");
}

use super::{Change, Options, Report, Summary};
use crate::index::{flags, Index, Kind, Meta, NodeId};
use std::collections::HashMap;

const NONE: NodeId = NodeId::MAX;

#[derive(Clone, Copy)]
struct Node {
    file_id: u64,
    allocated: u64,
    parent: NodeId,
    kind: Kind,
}

struct Side<'a> {
    index: &'a dyn Index,
    nodes: Vec<Node>,
    scope: Option<NodeId>,
    members: Option<Vec<bool>>,
}

impl<'a> Side<'a> {
    fn new(index: &'a dyn Index, scope: Option<&str>) -> Self {
        let nodes = (0..index.len())
            .map(|id| {
                let stat = index.stat(id);
                Node {
                    file_id: stat.file_id,
                    allocated: stat.allocated,
                    parent: stat.parent.unwrap_or(NONE),
                    kind: stat.kind,
                }
            })
            .collect();
        let scope_id = scope.map_or(Some(index.root()), |scope| {
            let relative = relative(scope);
            if relative.is_empty() {
                Some(index.root())
            } else {
                index.resolve(&full_path(index, relative))
            }
        });
        let members = scope.map(|_| {
            let mut members = vec![false; index.len() as usize];
            let mut pending: Vec<_> = scope_id.into_iter().collect();
            while let Some(id) = pending.pop() {
                members[id as usize] = true;
                pending.extend_from_slice(index.children(id));
            }
            members
        });
        Self {
            index,
            nodes,
            scope: scope_id,
            members,
        }
    }

    fn node(&self, id: NodeId) -> Option<Node> {
        self.nodes.get(id as usize).copied()
    }

    fn contains(&self, id: NodeId) -> bool {
        self.members
            .as_ref()
            .is_none_or(|members| members.get(id as usize).copied().unwrap_or(false))
    }

    fn scope_allocation(&self) -> u64 {
        self.scope
            .and_then(|id| self.node(id))
            .map_or(0, |node| node.allocated)
    }

    fn is_root(&self, id: NodeId) -> bool {
        id == self.index.root()
    }
}

#[derive(Clone, Copy)]
struct Seen {
    id: NodeId,
    aliases: bool,
}

impl Default for Seen {
    fn default() -> Self {
        Self {
            id: NONE,
            aliases: false,
        }
    }
}

impl Seen {
    fn add(&mut self, id: NodeId, side: &Side<'_>) {
        if self.id == NONE {
            self.id = id;
        } else {
            self.aliases = true;
            if !side.contains(self.id) && side.contains(id) {
                self.id = id;
            }
        }
    }
}

#[derive(Default)]
struct Match {
    old: Seen,
    new: Seen,
}

#[derive(Clone, Copy)]
struct Move {
    before: NodeId,
    after: NodeId,
    bytes: u64,
}

#[derive(Default, Clone, Copy)]
struct Delta {
    bytes: i128,
    files: i64,
}

pub(super) fn compare(
    old: &dyn Index,
    new: &dyn Index,
    options: &Options<'_>,
) -> Result<Report, String> {
    if old.meta().volume_guid.is_empty()
        || !old
            .meta()
            .volume_guid
            .eq_ignore_ascii_case(&new.meta().volume_guid)
    {
        return Err("Snapshots must have the same confirmed volume GUID.".into());
    }
    if !old.meta().stable_file_ids || !new.meta().stable_file_ids {
        return Err("Snapshots without stable file IDs cannot be compared. Scan with --backend mft to capture a new baseline.".into());
    }
    if let Some(scope) = options.scope {
        let prefix = scope.split(['\\', '/']).next().unwrap_or_default();
        if prefix.ends_with(':')
            && ![&old.meta().volume, &new.meta().volume]
                .iter()
                .any(|volume| prefix.eq_ignore_ascii_case(volume))
        {
            return Err("The comparison path belongs to another volume.".into());
        }
    }
    let old = Side::new(old, options.scope);
    let new = Side::new(new, options.scope);
    if old.scope.is_none() && new.scope.is_none() {
        return Err("The comparison path is absent from both snapshots.".into());
    }
    let identities = match_identities(&old, &new);
    let mut moves = locate_moves(&old, &new, &identities);
    let mut rows = HashMap::new();
    for identity in &identities {
        let before = old.node(identity.old.id);
        let after = new.node(identity.new.id);
        let bytes = |node: Option<Node>| {
            node.filter(|node| node.kind != Kind::Dir)
                .map_or(0, |node| node.allocated)
        };
        let files =
            |node: Option<Node>| i64::from(node.is_some_and(|node| node.kind == Kind::File));
        let difference = Delta {
            bytes: difference(bytes(after), bytes(before)),
            files: files(after) - files(before),
        };
        if difference.bytes == 0 && difference.files == 0 {
            continue;
        }
        let (side, id) = if difference.bytes > 0 || (difference.bytes == 0 && difference.files > 0)
        {
            (&new, identity.new.id)
        } else {
            (&old, identity.old.id)
        };
        if id != NONE && side.contains(id) {
            propagate(&mut rows, side, id, difference);
        }
    }
    let moved_bytes = moved_sizes(&old, &new, &identities, &mut moves);
    let mut moved: Vec<_> = moves
        .into_iter()
        .filter(|movement| {
            (old.contains(movement.before) || new.contains(movement.after))
                && movement.bytes >= options.min_delta
        })
        .map(|movement| movement_row(&old, &new, movement))
        .collect();
    moved.sort_unstable_by(|a, b| {
        b.old_allocated
            .min(b.new_allocated)
            .cmp(&a.old_allocated.min(a.new_allocated))
            .then_with(|| a.path.cmp(&b.path))
    });
    let (grown, shrunk, rest_count, rest_delta) = rank(&old, &new, rows, options);
    let mut summary = summary(
        old.index.meta(),
        new.index.meta(),
        difference(
            new.nodes[new.index.root() as usize].allocated,
            old.nodes[old.index.root() as usize].allocated,
        ),
    );
    summary.moved_bytes = moved_bytes;
    summary.scope_allocated_delta = options
        .scope
        .map(|_| narrow(difference(new.scope_allocation(), old.scope_allocation())));
    Ok(Report {
        summary,
        grown,
        shrunk,
        moved,
        rest_count,
        rest_delta,
    })
}

fn match_identities(old: &Side<'_>, new: &Side<'_>) -> Vec<Match> {
    let capacity = old.nodes.len().max(new.nodes.len());
    let mut positions = HashMap::with_capacity(capacity);
    let mut identities = Vec::<Match>::with_capacity(capacity);
    for (side, before) in [(old, true), (new, false)] {
        for (id, node) in side.nodes.iter().enumerate() {
            let id = id as NodeId;
            if side.is_root(id) {
                continue;
            }
            // Keep pairs in scan order so path and node reads stay local on
            // the mapped snapshots during the comparison.
            let position = *positions.entry(node.file_id).or_insert_with(|| {
                let position = identities.len();
                identities.push(Match::default());
                position
            });
            let identity = &mut identities[position];
            let seen = if before {
                &mut identity.old
            } else {
                &mut identity.new
            };
            seen.add(id, side);
        }
    }
    identities
}

fn locate_moves(old: &Side<'_>, new: &Side<'_>, identities: &[Match]) -> Vec<Move> {
    let mut moves = Vec::new();
    for identity in identities {
        if identity.old.aliases || identity.new.aliases {
            continue;
        }
        let (before, after) = (identity.old.id, identity.new.id);
        let (Some(a), Some(b)) = (old.node(before), new.node(after)) else {
            continue;
        };
        if a.kind != b.kind {
            continue;
        }
        let parent_matches = (old.is_root(a.parent) && new.is_root(b.parent))
            || old
                .node(a.parent)
                .zip(new.node(b.parent))
                .is_some_and(|(a, b)| a.file_id == b.file_id);
        if parent_matches && old.index.name(before) == new.index.name(after) {
            continue;
        }
        if relative(&old.index.path(before)) != relative(&new.index.path(after)) {
            moves.push(Move {
                before,
                after,
                bytes: 0,
            });
        }
    }
    moves.sort_unstable_by_key(|movement| movement.before);
    let moved_directories: HashMap<_, _> = moves
        .iter()
        .filter(|movement| old.nodes[movement.before as usize].kind == Kind::Dir)
        .map(|movement| (movement.before, movement.after))
        .collect();
    if !moved_directories.is_empty() {
        moves.retain(|movement| {
            let mut parent = old.nodes[movement.before as usize].parent;
            while let Some(node) = old.node(parent) {
                if let Some(&destination) = moved_directories.get(&parent) {
                    let mut new_parent = new.nodes[movement.after as usize].parent;
                    while let Some(node) = new.node(new_parent) {
                        if new_parent == destination {
                            return false;
                        }
                        new_parent = node.parent;
                    }
                }
                parent = node.parent;
            }
            true
        });
    }
    moves
}

// Nearest moved directory on each side. The two arrays use the same move
// ordinal, so an unchanged descendant counts only with its relocated parent.
fn owners(side: &Side<'_>, moved: &[Move], before: bool) -> Vec<usize> {
    let mut owner = vec![usize::MAX; side.nodes.len()];
    let mut directories = Vec::new();
    for (index, movement) in moved.iter().enumerate() {
        let id = if before {
            movement.before
        } else {
            movement.after
        };
        if side.nodes[id as usize].kind == Kind::Dir {
            owner[id as usize] = index;
            directories.push(id);
        }
    }
    while let Some(parent) = directories.pop() {
        for &id in side.index.children(parent) {
            if owner[id as usize] != usize::MAX {
                continue;
            }
            owner[id as usize] = owner[parent as usize];
            if side.nodes[id as usize].kind == Kind::Dir {
                directories.push(id);
            }
        }
    }
    owner
}

fn moved_sizes(old: &Side<'_>, new: &Side<'_>, identities: &[Match], moves: &mut [Move]) -> u64 {
    if moves.is_empty() {
        return 0;
    }
    if moves
        .iter()
        .all(|movement| old.nodes[movement.before as usize].kind != Kind::Dir)
    {
        return moves.iter_mut().fold(0u64, |total, movement| {
            movement.bytes = old.nodes[movement.before as usize]
                .allocated
                .min(new.nodes[movement.after as usize].allocated);
            total.saturating_add(movement.bytes)
        });
    }
    let mut directly_moved = HashMap::new();
    for (index, movement) in moves.iter().enumerate() {
        if old.nodes[movement.before as usize].kind != Kind::Dir {
            directly_moved.insert(movement.before, index);
        }
    }
    let (old_owner, new_owner) = (owners(old, moves, true), owners(new, moves, false));
    let mut total = 0u64;
    for identity in identities {
        let (Some(a), Some(b)) = (old.node(identity.old.id), new.node(identity.new.id)) else {
            continue;
        };
        if a.kind != b.kind || a.kind == Kind::Dir {
            continue;
        }
        let bytes = a.allocated.min(b.allocated);
        let before = old_owner[identity.old.id as usize];
        let after = new_owner[identity.new.id as usize];
        let owner = if before == after && before != usize::MAX {
            Some(before)
        } else if let Some(&index) = directly_moved.get(&identity.old.id) {
            Some(index)
        } else if identity.old.aliases || identity.new.aliases {
            shared_owner(old, new, identity, &old_owner, &new_owner)
        } else {
            None
        };
        if let Some(owner) = owner {
            moves[owner].bytes = moves[owner].bytes.saturating_add(bytes);
            total = total.saturating_add(bytes);
        }
    }
    total
}

fn shared_owner(
    old: &Side<'_>,
    new: &Side<'_>,
    identity: &Match,
    before: &[usize],
    after: &[usize],
) -> Option<usize> {
    let old_paths = old.index.same_file(identity.old.id);
    let new_paths = new.index.same_file(identity.new.id);
    old_paths
        .iter()
        .filter_map(|&id| {
            let owner = before[id as usize];
            (owner != usize::MAX && new_paths.iter().any(|&id| after[id as usize] == owner))
                .then_some(owner)
        })
        .min()
}

fn movement_row(old: &Side<'_>, new: &Side<'_>, movement: Move) -> Change {
    let before = old.index.stat(movement.before);
    let after = new.index.stat(movement.after);
    let from = old.index.path(movement.before);
    let to = new.index.path(movement.after);
    Change {
        path: to.clone(),
        is_dir: after.kind == Kind::Dir,
        allocated_delta: 0,
        files_delta: 0,
        old_allocated: before.allocated,
        new_allocated: after.allocated,
        existed_before: true,
        exists_now: true,
        moved_from: Some(from),
        moved_to: Some(to),
        incomplete: (before.flags | after.flags) & flags::INCOMPLETE != 0,
    }
}

fn propagate(rows: &mut HashMap<String, Delta>, side: &Side<'_>, id: NodeId, delta: Delta) {
    let path = side.index.path(id);
    let mut path = relative(&path);
    let mut id = id;
    loop {
        let row = match rows.get_mut(path) {
            Some(row) => row,
            None => rows.entry(path.to_owned()).or_default(),
        };
        row.bytes += delta.bytes;
        row.files += delta.files;
        if Some(id) == side.scope || path.is_empty() {
            break;
        }
        path = parent_path(path);
        id = side.nodes[id as usize].parent;
    }
}

#[derive(Default)]
struct ChildChanges {
    positive: i128,
    negative: i128,
    largest: i128,
}

fn rank(
    old: &Side<'_>,
    new: &Side<'_>,
    rows: HashMap<String, Delta>,
    options: &Options<'_>,
) -> (Vec<Change>, Vec<Change>, u64, i64) {
    let mut children = HashMap::<&str, ChildChanges>::new();
    for (path, delta) in &rows {
        if path.is_empty() {
            continue;
        }
        let change = children.entry(parent_path(path)).or_default();
        change.positive += delta.bytes.max(0);
        change.negative += (-delta.bytes).max(0);
        change.largest = change.largest.max(delta.bytes.abs());
    }
    let mut paths: Vec<_> = rows.keys().map(String::as_str).collect();
    paths.sort_unstable_by(|a, b| a.split('\\').cmp(b.split('\\')));
    let mut selected_dir = None;
    let (mut grown, mut shrunk) = (Vec::new(), Vec::new());
    let (mut omitted, mut rest) = (0u64, 0i128);
    let old_scope = old.scope.map(|id| old.index.path(id));
    let new_scope = new.scope.map(|id| new.index.path(id));
    for path in paths {
        if selected_dir.is_some_and(|parent| descendant(path, parent)) {
            continue;
        }
        let delta = rows[path];
        if delta.bytes == 0 {
            continue;
        }
        if let Some(children) = children.get(path) {
            if old_scope
                .as_deref()
                .is_some_and(|scope| relative(scope) == path)
                || new_scope
                    .as_deref()
                    .is_some_and(|scope| relative(scope) == path)
                || (children.positive > 0 && children.negative > 0)
                || children.largest * 2 > delta.bytes.abs()
            {
                continue;
            }
            selected_dir = Some(path);
        }
        if delta.bytes.abs() < i128::from(options.min_delta) {
            omitted += 1;
            rest += delta.bytes;
        } else if delta.bytes > 0 {
            grown.push((path, delta));
        } else {
            shrunk.push((path, delta));
        }
    }
    let mut changes = |mut candidates: Vec<(&str, Delta)>, growing: bool| {
        candidates.sort_unstable_by(|a, b| {
            let by_bytes = if growing {
                b.1.bytes.cmp(&a.1.bytes)
            } else {
                a.1.bytes.cmp(&b.1.bytes)
            };
            by_bytes.then_with(|| a.0.cmp(b.0))
        });
        for (_, delta) in candidates.iter().skip(options.limit) {
            omitted += 1;
            rest += delta.bytes;
        }
        candidates
            .into_iter()
            .take(options.limit)
            .map(|(path, delta)| change_row(old, new, path, delta))
            .collect()
    };
    (
        changes(grown, true),
        changes(shrunk, false),
        omitted,
        narrow(rest),
    )
}

fn descendant(path: &str, parent: &str) -> bool {
    path.strip_prefix(parent)
        .is_some_and(|suffix| suffix.starts_with('\\'))
}

fn parent_path(path: &str) -> &str {
    path.rsplit_once('\\').map_or("", |(parent, _)| parent)
}

fn relative(path: &str) -> &str {
    let path = path.trim_end_matches(['\\', '/']);
    if path.as_bytes().get(1) == Some(&b':') {
        path[2..].trim_start_matches(['\\', '/'])
    } else {
        path
    }
}

fn full_path(index: &dyn Index, path: &str) -> String {
    format!("{}\\{path}", index.meta().volume)
}

fn path_stat(index: &dyn Index, path: &str) -> (Option<crate::index::Stat>, bool) {
    let mut id = index.root();
    for part in path.split('\\').filter(|part| !part.is_empty()) {
        let Some(child) = index.child(id, part) else {
            return (None, index.stat(id).flags & flags::INCOMPLETE != 0);
        };
        id = child;
    }
    let stat = index.stat(id);
    (Some(stat), stat.flags & flags::INCOMPLETE != 0)
}

fn change_row(old: &Side<'_>, new: &Side<'_>, path: &str, delta: Delta) -> Change {
    let (before, old_gap) = path_stat(old.index, path);
    let (after, new_gap) = path_stat(new.index, path);
    Change {
        path: full_path(new.index, path),
        is_dir: after.or(before).is_some_and(|stat| stat.kind == Kind::Dir),
        allocated_delta: narrow(delta.bytes),
        files_delta: delta.files,
        old_allocated: before.map_or(0, |stat| stat.allocated),
        new_allocated: after.map_or(0, |stat| stat.allocated),
        existed_before: before.is_some(),
        exists_now: after.is_some(),
        moved_from: None,
        moved_to: None,
        incomplete: old_gap || new_gap,
    }
}

fn difference(new: u64, old: u64) -> i128 {
    i128::from(new) - i128::from(old)
}

fn narrow(value: i128) -> i64 {
    value.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn summary(old: &Meta, new: &Meta, observed: i128) -> Summary {
    let free = difference(new.volume_free, old.volume_free);
    let unexplained = -free - observed;
    let (reserved, metadata, other) = old.accounting.as_ref().zip(new.accounting.as_ref()).map_or(
        (None, None, None),
        |(old, new)| {
            let reserved = difference(new.reserved_free_bytes, old.reserved_free_bytes);
            let metadata = difference(new.non_data_metadata_bytes, old.non_data_metadata_bytes);
            (
                Some(narrow(reserved)),
                Some(narrow(metadata)),
                Some(narrow(unexplained - reserved - metadata)),
            )
        },
    );
    Summary {
        old_snapshot_id: old.snapshot_id.clone(),
        new_snapshot_id: new.snapshot_id.clone(),
        old_observed_at: old.finished_at,
        new_observed_at: new.finished_at,
        free_delta: narrow(free),
        observed_allocated_delta: narrow(observed),
        unexplained_delta: narrow(unexplained),
        reserved_free_delta: reserved,
        non_data_metadata_delta: metadata,
        other_unexplained_delta: other,
        scope_allocated_delta: None,
        moved_bytes: 0,
    }
}

#[cfg(all(test, windows))]
#[test]
#[ignore = "measures opening and comparing two existing C: snapshots"]
fn compare_live_c_snapshots() {
    let start = std::time::Instant::now();
    let before = crate::job::open_previous("C:")
        .unwrap()
        .expect("previous C: snapshot");
    let after = crate::job::open_latest("C:").unwrap();
    let opened = start.elapsed();
    let options = Options {
        scope: None,
        min_delta: 100 * 1024 * 1024,
        limit: 15,
    };
    let report = compare(before.as_ref(), after.as_ref(), &options).unwrap();
    eprintln!(
        "nodes={}/{} open={opened:?} compare={:?} total={:?} observed={} free={} moved={}",
        before.len(),
        after.len(),
        start.elapsed() - opened,
        start.elapsed(),
        report.summary.observed_allocated_delta,
        report.summary.free_delta,
        report.summary.moved_bytes,
    );
}

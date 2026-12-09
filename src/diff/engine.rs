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

    fn overlaps(&self, id: NodeId) -> bool {
        if self.contains(id) {
            return true;
        }
        let mut current = self.scope;
        while let Some(ancestor) = current {
            if ancestor == id {
                return true;
            }
            current = self
                .node(ancestor)
                .and_then(|node| (node.parent != NONE).then_some(node.parent));
        }
        false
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
    count: u64,
}

impl Delta {
    fn add(&mut self, other: Self) {
        self.bytes += other.bytes;
        self.files += other.files;
        self.count += other.count;
    }
}

#[derive(Default)]
struct PathChanges {
    total: Delta,
    leaves: Vec<(u64, Delta)>,
    positive: bool,
    negative: bool,
}

impl PathChanges {
    fn add(&mut self, delta: Delta) {
        self.total.add(delta);
        self.positive |= delta.bytes > 0;
        self.negative |= delta.bytes < 0;
    }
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
    let mut outside = Delta::default();
    for identity in &identities {
        let before = old.node(identity.old.id);
        let after = new.node(identity.new.id);
        let bytes = |node: Option<Node>| {
            node.filter(|node| node.kind != Kind::Dir)
                .map_or(0, |node| node.allocated)
        };
        let files =
            |node: Option<Node>| i64::from(node.is_some_and(|node| node.kind == Kind::File));
        let bytes = difference(bytes(after), bytes(before));
        let difference = Delta {
            bytes,
            files: files(after) - files(before),
            count: u64::from(bytes != 0),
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
        if side.contains(id) {
            propagate(&mut rows, side, id, difference);
        } else if difference.bytes != 0 {
            outside.add(difference);
        }
    }
    let moved_bytes = moved_sizes(&old, &new, &identities, &mut moves);
    let mut moved: Vec<_> = moves
        .into_iter()
        .filter(|movement| {
            (old.overlaps(movement.before) || new.overlaps(movement.after))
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
    let observed = difference(
        new.nodes[new.index.root() as usize].allocated,
        old.nodes[old.index.root() as usize].allocated,
    );
    let (grown, shrunk, rest) = rank(&old, &new, rows, options, outside, observed);
    let mut summary = summary(old.index.meta(), new.index.meta(), observed);
    summary.moved_bytes = moved_bytes;
    summary.scope_allocated_delta = options
        .scope
        .map(|_| narrow(difference(new.scope_allocation(), old.scope_allocation())));
    Ok(Report {
        summary,
        grown,
        shrunk,
        moved,
        rest_count: rest.count,
        rest_delta: narrow(rest.bytes),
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
        rolled_up: 0,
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

fn propagate(rows: &mut HashMap<String, PathChanges>, side: &Side<'_>, id: NodeId, delta: Delta) {
    let path = side.index.path(id);
    let mut path = relative(&path);
    let leaf = rows.entry(path.to_owned()).or_default();
    leaf.leaves.push((side.nodes[id as usize].file_id, delta));
    leaf.add(delta);
    let mut id = id;
    while Some(id) != side.scope && !path.is_empty() {
        path = parent_path(path);
        id = side.nodes[id as usize].parent;
        let row = match rows.get_mut(path) {
            Some(row) => row,
            None => rows.entry(path.to_owned()).or_default(),
        };
        row.add(delta);
    }
}

struct Candidate<'a> {
    path: &'a str,
    delta: Delta,
    file_id: Option<u64>,
}

#[derive(Clone, Copy)]
struct RollUp<'a> {
    directory: &'a str,
    delta: Delta,
}

fn accumulate<'a>(slot: &mut Option<RollUp<'a>>, group: RollUp<'a>) {
    if let Some(current) = slot {
        current.directory = common_directory(current.directory, group.directory);
        current.delta.add(group.delta);
    } else {
        *slot = Some(group);
    }
}

fn roll_up<'a>(
    candidates: Vec<Candidate<'a>>,
    paths: &[&'a str],
    rows: &HashMap<String, PathChanges>,
    minimum: i128,
) -> ([Vec<Candidate<'a>>; 2], [Option<RollUp<'a>>; 2]) {
    let mut ranked = [Vec::new(), Vec::new()];
    let mut pending: HashMap<&str, [Option<RollUp<'_>>; 2]> = HashMap::new();
    let mut leftovers = [None, None];
    let mut defer = |path, sign, group, pending: &mut HashMap<&'a str, _>| {
        let parent = parent_path(path);
        // Propagation stops at the selected scope, or at the volume root.
        let target = if parent != path && rows.contains_key(parent) {
            pending.entry(parent).or_default()
        } else {
            &mut leftovers
        };
        accumulate(&mut target[sign], group);
    };
    for candidate in candidates {
        let sign = usize::from(candidate.delta.bytes < 0);
        if candidate.delta.bytes.abs() >= minimum {
            ranked[sign].push(candidate);
        } else {
            let directory = if candidate.file_id.is_some() {
                parent_path(candidate.path)
            } else {
                candidate.path
            };
            defer(
                candidate.path,
                sign,
                RollUp {
                    directory,
                    delta: candidate.delta,
                },
                &mut pending,
            );
        }
    }
    // The reverse path order visits children before their directory. Once a
    // group reaches the threshold, higher directories receive no part of it.
    for &path in paths.iter().rev() {
        if let Some(changes) = pending.remove(path) {
            for (sign, group) in changes
                .into_iter()
                .enumerate()
                .filter_map(|(sign, group)| group.map(|group| (sign, group)))
            {
                if group.delta.bytes.abs() >= minimum {
                    ranked[sign].push(Candidate {
                        path,
                        delta: group.delta,
                        file_id: None,
                    });
                } else {
                    defer(path, sign, group, &mut pending);
                }
            }
        }
    }
    (ranked, leftovers)
}

fn widen_roll_ups<'a>(
    ranked: &mut [Vec<Candidate<'a>>; 2],
    leftovers: &mut [Option<RollUp<'a>>; 2],
    rows: &HashMap<String, PathChanges>,
    omitted: i128,
    target: i128,
) {
    let amounts = leftovers.map(|group| group.map_or(0, |group| group.delta.bytes));
    let current = omitted + amounts.iter().sum::<i128>();
    if current.abs() <= target {
        return;
    }
    // Pick an already qualifying directory in the same sign. Prefer the
    // deepest shared directory, keeping separately reported files intact.
    let anchors = std::array::from_fn::<_, 2, _>(|sign| {
        let group = leftovers[sign]?;
        ranked[sign]
            .iter()
            .enumerate()
            .filter(|(_, row)| row.file_id.is_none())
            .map(|(index, row)| (index, common_directory(row.path, group.directory), row))
            .filter(|(_, path, _)| rows.contains_key(*path))
            .max_by_key(|(_, path, row)| (path.len(), *path == row.path, row.path.len()))
            .map(|(index, path, _)| (index, path))
    });
    // Try both signs as well as either one. Absorbing one side alone can
    // uncover a larger signed remainder when the two sides mostly cancel.
    let Some(mask) = (1u32..=3)
        .filter(|mask| (0..2).all(|sign| mask & (1 << sign) == 0 || anchors[sign].is_some()))
        .filter_map(|mask| {
            let absorbed = (0..2)
                .filter(|sign| mask & (1 << sign) != 0)
                .map(|sign| amounts[sign])
                .sum::<i128>();
            let residual = (current - absorbed).abs();
            (residual < current.abs()).then_some((
                mask,
                (
                    residual > target,
                    if residual <= target {
                        mask.count_ones()
                    } else {
                        0
                    },
                    residual,
                ),
            ))
        })
        .min_by_key(|(_, key)| *key)
        .map(|(mask, _)| mask)
    else {
        return;
    };
    for sign in (0..2).filter(|sign| mask & (1 << sign) != 0) {
        let (index, path) = anchors[sign].unwrap();
        let row = &mut ranked[sign][index];
        row.path = path;
        row.delta.add(leftovers[sign].take().unwrap().delta);
    }
}

fn rank(
    old: &Side<'_>,
    new: &Side<'_>,
    rows: HashMap<String, PathChanges>,
    options: &Options<'_>,
    mut rest: Delta,
    observed: i128,
) -> (Vec<Change>, Vec<Change>, Delta) {
    let mut children = HashMap::<&str, i128>::new();
    for (path, delta) in &rows {
        if path.is_empty() {
            continue;
        }
        let largest = children.entry(parent_path(path)).or_default();
        *largest = (*largest).max(delta.total.bytes.abs());
    }
    let mut paths: Vec<_> = rows.keys().map(String::as_str).collect();
    paths.sort_unstable_by(|a, b| a.split('\\').cmp(b.split('\\')));
    let mut selected_dir = None;
    let mut candidates = Vec::new();
    let old_scope = old.scope.map(|id| old.index.path(id));
    let new_scope = new.scope.map(|id| new.index.path(id));
    let is_scope = |path| {
        [old_scope.as_deref(), new_scope.as_deref()]
            .into_iter()
            .flatten()
            .any(|scope| relative(scope) == path)
    };
    let mut add = |path, delta: Delta, file_id| {
        if delta.count != 0 {
            candidates.push(Candidate {
                path,
                delta,
                file_id,
            });
        }
    };
    for &path in &paths {
        if selected_dir.is_some_and(|parent| descendant(path, parent)) {
            continue;
        }
        let row = &rows[path];
        if row.leaves.is_empty()
            && !is_scope(path)
            && !(row.positive && row.negative)
            && children
                .get(path)
                .is_some_and(|largest| largest * 2 <= row.total.bytes.abs())
        {
            selected_dir = Some(path);
            add(path, row.total, None);
            continue;
        }
        for &(file_id, delta) in &row.leaves {
            add(path, delta, Some(file_id));
        }
    }
    let (mut ranked, mut leftovers) =
        roll_up(candidates, &paths, &rows, i128::from(options.min_delta));
    let sort = |candidates: &mut Vec<Candidate<'_>>| {
        candidates.sort_unstable_by(|a, b| {
            b.delta
                .bytes
                .abs()
                .cmp(&a.delta.bytes.abs())
                .then_with(|| a.path.cmp(b.path))
                .then_with(|| a.file_id.cmp(&b.file_id))
        });
    };
    for candidates in &mut ranked {
        sort(candidates);
        for candidate in candidates.drain(options.limit.min(candidates.len())..) {
            rest.bytes += candidate.delta.bytes;
            rest.count += 1;
        }
    }
    widen_roll_ups(
        &mut ranked,
        &mut leftovers,
        &rows,
        rest.bytes,
        observed.abs() / 10,
    );
    for group in leftovers.into_iter().flatten() {
        rest.add(group.delta);
    }
    let [grown, shrunk] = ranked.map(|mut candidates| {
        sort(&mut candidates);
        candidates
            .into_iter()
            .map(|candidate| change_row(old, new, candidate))
            .collect()
    });
    (grown, shrunk, rest)
}

fn descendant(path: &str, parent: &str) -> bool {
    path.strip_prefix(parent)
        .is_some_and(|suffix| suffix.starts_with('\\'))
}

fn parent_path(path: &str) -> &str {
    path.rsplit_once('\\').map_or("", |(parent, _)| parent)
}

fn common_directory<'a>(mut a: &'a str, b: &str) -> &'a str {
    while !a.is_empty() && a != b && !descendant(b, a) {
        a = parent_path(a);
    }
    a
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

fn change_row(
    old: &Side<'_>,
    new: &Side<'_>,
    Candidate {
        path,
        delta,
        file_id,
    }: Candidate<'_>,
) -> Change {
    let (before, old_gap) = path_stat(old.index, path);
    let (after, new_gap) = path_stat(new.index, path);
    let same_file =
        |stat: &crate::index::Stat| file_id.map_or(stat.kind == Kind::Dir, |id| stat.file_id == id);
    let (before, after) = (before.filter(same_file), after.filter(same_file));
    Change {
        path: full_path(new.index, path),
        is_dir: file_id.is_none() || after.or(before).is_some_and(|stat| stat.kind == Kind::Dir),
        allocated_delta: narrow(delta.bytes),
        rolled_up: if file_id.is_none() { delta.count } else { 0 },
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

use super::Error;

const OVERVIEW: &str = "tsa inspects Windows disk snapshots and plans storage changes.

Start: tsa drives -> tsa scan VOLUME -> tsa status VOLUME ->
tsa insights PATH -> tsa placement PATH. Why did space fall? tsa diff PATH.

drives: free space and device health.
scan [--full|--incremental]: start a background scan.
status: check scan and retained snapshots.
insights [--category CATEGORY]: usage patterns.
placement: plan cleanup, moves and retention.
explain: sizes, hardlinks and rules.
top: rank children.
types: group by extension.
find: filter descendants.
tree: show branches.
journal: list evidence.
serve: open evidence viewer.
exclude: manage skipped volumes.

Use tsa top and tsa types to inspect a folder, tsa explain for one path.
tsa find --older-than 90d uses modified time. Access time is unused.
Options: --volume, --exclude, --max-bytes 6000, --cursor, --pretty.
Paths infer volume. Relative paths use the working directory.
For detail try --max-bytes 16000 or --only on insights and placement.

JSON: ok selects snapshot/data or error/hint. rest counts omitted rows.
Reuse next_cursor with the same query. pages_left is approximate.
incomplete or gaps mean partial coverage. unobserved means unexplained usage.
snapshot.stale means old data.
Ask the user each question. Resolve requires_review.
Cite <evidence_id>#<item id> and open it in tsa serve.
tsa deletes nothing. Get user approval before running suggested commands.
Run tsa help <command> for options and fields.
";

const QUERY_OPTIONS: &str =
    "Query options: --volume VOLUME (system drive by default), --exclude VOLUME,
--max-bytes 6000 (compact JSON), --cursor TOKEN and --pretty.
Try --max-bytes 16000 for more detail. Cite <evidence_id>#<item id>.
With no path the query starts at the volume root.
An explicit path determines the volume. Relative paths use the working directory.
";

pub(super) fn text(args: &[String]) -> Result<Option<String>, Error> {
    match args {
        [] => Ok(Some(OVERVIEW.to_owned())),
        [command] if matches!(command.as_str(), "help" | "--help") => Ok(Some(OVERVIEW.to_owned())),
        [command, topic] if command == "help" => detail(topic).map(Some),
        [command, ..] if command == "help" || command == "--help" => {
            Err(Error::bad("Use tsa help or tsa help <command>."))
        }
        _ => Ok(None),
    }
}

fn detail(command: &str) -> Result<String, Error> {
    let (body, query) = match command {
        "drives" => ("Usage: tsa drives [--exclude VOLUME ...] [--max-bytes 6000] [--cursor TOKEN] [--pretty].
Repeat --exclude to skip probing those volumes.
data.items lists letter, volume_guid, filesystem, size, free, media, bus,
system, detachable and device health. Unknown health values are null.
device_info_observed_at and device_info_age_s describe when the device
information was observed, including for cached observations.
Use the GUID to identify a volume after reconnecting it.
", false),
        "scan" => ("Usage: tsa scan <volume> [--backend auto|mft|dir] [--full|--incremental] [--wait]
               [--volume VOLUME] [--max-bytes 6000] [--pretty].
auto selects a supported backend. mft may require an elevated terminal.
Full scans are the default. --incremental tries a USN refresh and may fall back to a full scan.
data.scan_id identifies the background scan. already_running means it reused
an existing scan. --wait includes the final data.status. Otherwise poll
tsa status <volume> and query when a snapshot is available.
", false),
        "status" => ("Usage: tsa status [volume] [--volume VOLUME] [--exclude VOLUME] [--max-bytes 6000] [--pretty].
data.phase is idle, scanning, building, done or failed. progress is a fraction
or null, and entries_seen counts observed entries. latest_snapshot_id identifies
the usable snapshot. Queries keep using it while refreshing is true.
data.snapshots lists retained IDs, observed_at, age_s, backend, stable_file_ids
and roles (latest, previous, 1d, 7d). Diff needs stable file IDs on both sides.
data.incremental_fallback gives the reason for switching to a full scan.
snapshot.incremental shows base_snapshot_id, changed_records and chain_length
when the published snapshot was built incrementally.
snapshot.stale and snapshot.hint tell you how to refresh or check progress.
", false),
        "top" => ("Usage: tsa top [path] [-n 20] [--by allocated|reclaimable|files] [--kind dir|file|any].
data.items ranks immediate children. allocated measures storage attributed
to a row, while reclaimable estimates what removing it would free.
rest covers omitted rows. When shared_by_hardlinks is true, row totals can
exceed the parent's unique allocation.
", true),
        "tree" => ("Usage: tsa tree [path] [--depth 2] [--min-size 100MB].
data.items contains the scope and descendants that reach the size threshold.
Use id, parent and depth to reconstruct the tree across pages.
", true),
        "find" => ("Usage: tsa find [path] [--min-size SIZE] [--older-than AGE] [--newer-than AGE]
                [--ext EXT,EXT] [--name GLOB] [--kind dir|file|any].
data.items lists matching descendants in allocated size order.
Size accepts bytes or units such as 1GB. Age accepts 90d or an ISO 8601 date.
--older-than 90d finds older modifications relative to snapshot time. Access
time is unused, so this filter does not establish whether data is still used.
Use tsa top to inspect immediate children and tsa types to see extension mix.
--name matches the name of a single entry, such as --name *.mp4.
", true),
        "types" => ("Usage: tsa types [path] [-n 20].
data.items groups unique files by extension and shows allocated, logical
and files. An empty extension indicates names without a suffix.
rest counts omitted extension groups.
", true),
        "explain" => ("Usage: tsa explain <path>.
data.stat shows allocation, reclaimable bytes, observed timestamps and links.
data.parent and data.volume show size shares. hardlink_paths and
outside_hardlinks explain sharing. rules lists patterns and review conditions.
", true),
        "insights" => ("Usage: tsa insights [path] [--category CATEGORY] [--min-size 100MB]
                    [--only summary|cleanup|review|unexplained].
Categories: rust, node, python, jvm-dotnet-go, dev-tools, windows, browsers,
apps, user-files. Read data.summary for totals and unexplained_top paths.
Summary categories highlight their two largest findings. rule_subtotals combines
findings split by policy. total_reclaimable includes findings that need review.
--only combines with --category. summary.sections lists counts and next commands.
data.findings show risk, evidence, locations, action and loss.
At small budgets, summary_only indicates that details start at next_cursor.
details_truncated marks shortened data. Repeat the page with a larger budget
before relying on omitted evidence or actions.
Use explain or top on an unexplained path before proposing an action.
Get user approval before running a suggested cleanup command.
", true),
        "diff" => ("Usage: tsa diff [path] [--from ID|previous|1d|7d] [--to ID|latest]
               [--min-delta 100MB] [-n 15].
Defaults to previous through latest. Find IDs and roles in tsa status. Use the
actual observed times and ages in data.summary. 1d and 7d select only
retained snapshots with the corresponding role.
free_delta measures volume free space. observed_allocated_delta measures
unique allocation. unexplained_delta includes reserved space and filesystem
metadata when known; other_unexplained_delta is the remainder. The optional
scope_allocated_delta is specific to the queried path.
data.grown and data.shrunk list the biggest signed changes (-n per list).
data.moved reports same-volume moves separately. incomplete marks uncertain
rows. rest counts unshown rows and sums their signed allocation deltas.
Use next_cursor for more rows. details_truncated means a larger byte budget
can show more fields. Earlier changes cannot be reconstructed from retained
snapshots. NO_BASELINE lists retained IDs, times and ages. UNSTABLE_BASELINE
means a selected snapshot lacks stable file IDs. Scan twice with --backend mft.
", true),
        "placement" => ("Usage: tsa placement [path] [--min-size 1GB] [--target VOLUME]
                     [--only summary|cleanup|review|kept|observations] [--exclude VOLUME ...].
Read data.summary for cleanup savings, SSD retention and the conditional move
upper bound. summary.sections lists counts and next commands. cleanup_breakdown
explains which eligible insights rules and verified subfolders contribute.
For a review, ask question before using if_yes. A null method means the tool
has no supported relocation plan. Copy verification and source removal are
separate decisions. kept.excludes lists separate cleanup IDs and sizes.
Fill method.bindings in command templates. Choose and verify a null destination.
A target is identified by volume_guid. blocked means the
operation is unavailable. At small budgets, summary_only pages continue with
next_cursor. pages_left estimates remaining pages. Repeat a page marked
details_truncated with a larger budget before
relying on omitted steps. Ask the user each question, resolve requires_review
and get approval before running any suggested command.
", true),
        "serve" => ("Usage: tsa serve [--port 0] [--no-open] [--exclude VOLUME ...].
Starts a local read-only server and prints its URL as JSON.
Port 0 lets the system choose a port. --no-open leaves the browser closed.
Repeat --exclude for volumes the server should skip.
Open <evidence_id>#<item id> in the viewer to highlight a recorded item.
", false),
        "journal" => ("Usage: tsa journal [--limit N] [--pretty] or tsa journal clear.
data.items lists recent evidence IDs, timestamps, arguments, exit codes,
snapshot IDs and summaries. --limit defaults to 20 and accepts 1 to 500.
journal clear removes the saved evidence records.
Set TSA_NO_JOURNAL=1 to turn off recording for CLI calls.
", false),
        "exclude" => ("Usage: tsa exclude [add|remove VOLUME].
data.exclude lists the saved exclusions. Use add to skip a volume and remove
to allow it again. --exclude adds a temporary exclusion to the saved list.
Commands targeting an excluded volume return VOLUME_EXCLUDED.
", false),
        "help" => return Ok(OVERVIEW.to_owned()),
        _ => return Err(Error::bad(format!("Unknown help topic {command}. Run tsa help."))),
    };
    let mut result = body.to_owned();
    if query {
        result.push('\n');
        result.push_str(QUERY_OPTIONS);
    }
    Ok(result)
}

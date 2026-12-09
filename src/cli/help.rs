use super::Error;

const OVERVIEW: &str = "tsa inspects Windows disk snapshots and plans storage changes.

Start: tsa drives -> tsa scan -> tsa status -> tsa insights -> tsa placement.
Inspect with tsa explain, tsa top, tsa find or tsa types. Compare with tsa diff.

drives: space and device health.
scan [--full]: refresh changed entries.
status: scan and retained snapshots.
insights [--category CATEGORY]: usage patterns.
placement [--only SECTION]: cleanup, moves and retention.
explain: sizes, links and rules.
top [-n 20]: rank children.
types [-n 20]: group extensions.
find [--older-than 90d]: filter by modification time.
tree [--depth 2]: show branches.
diff [--from ID]: compare snapshots.
journal: list evidence.
help: explain commands and fields.
mcp: expose tools over stdio.
serve: view evidence.
exclude: skip volumes.

Access time is unused.
Options: --volume, --exclude, --max-bytes 6000, --cursor, --pretty.
Paths infer volume. Detail: --only, --item ID, --max-bytes 16000.
JSON: ok selects data or error/hint. next links to details.
Reuse page.next_cursor. rest counts omitted rows.
incomplete means partial coverage. unobserved means unexplained volume usage.
Queries read the published snapshot. refreshing means a scan is pending.
Ask the user each question. Resolve requires_review. Cite <evidence_id>#<item id>.
Item IDs belong to their command. --item detail has its own evidence_id.
tsa deletes nothing from reviewed paths. Get user approval before running commands.
See tsa help <command> and tsa help fields.
";

const QUERY_OPTIONS: &str =
    "Query options: --volume VOLUME (system drive by default), --exclude VOLUME,
--max-bytes 6000 (compact JSON), --cursor TOKEN and --pretty.
Try --max-bytes 16000 for more detail. Cite <evidence_id>#<item id>.
Item IDs are valid within the command that listed them.
Use page.next_cursor with the same query. page.details_omitted means more
fields are available with a larger byte budget. status shows full snapshot
metadata. observed_at is UTC and observed_local includes the local offset.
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

pub(crate) fn command_description(command: &str) -> Option<&'static str> {
    OVERVIEW.lines().find_map(|line| {
        let (usage, description) = line.split_once(": ")?;
        (usage.split_whitespace().next() == Some(command)).then_some(description)
    })
}

fn detail(command: &str) -> Result<String, Error> {
    let (body, query) = match command {
        "drives" => ("Usage: tsa drives [--volume VOLUME | --path PATH] [--exclude VOLUME ...]
                 [--max-bytes 6000] [--cursor TOKEN] [--pretty].
Select a single drive by letter or infer it from a local path. Omit both to list all included drives.
Repeat --exclude to skip probing those volumes.
data.items lists letter, volume_guid, filesystem, size, free, media, bus,
system, detachable and device health. Unknown health values are null.
device_info_observed_at and device_info_age_s describe when the device
information was observed, including for cached observations.
Use the GUID to identify a volume after reconnecting it.
", false),
        "scan" => ("Usage: tsa scan <volume | --volume VOLUME | --path PATH>
               [--backend auto|mft|dir] [--full] [--wait] [--max-bytes 6000] [--pretty].
auto selects a supported backend. mft may require an elevated terminal.
The default refresh reads only changes when possible (about 2 seconds in testing).
A full scan takes over automatically when needed and produces the same result.
The next refresh runs a full scan after 20 incremental refreshes or 24 hours
since the last full scan.
Use --full to request a full scan immediately.
data.scan_id identifies the background scan. already_running means it reused
an existing scan. --wait includes the final data.status. Otherwise poll
tsa status <volume> and query when a snapshot is available.
", false),
        "status" => ("Usage: tsa status [volume | --volume VOLUME | --path PATH]
                 [--exclude VOLUME] [--max-bytes 6000] [--pretty].
data.phase is idle, scanning, building, done or failed. progress is a fraction
or null, and entries_seen counts observed entries. latest_snapshot_id identifies
the usable snapshot. Queries always read the last fully published snapshot.
Refreshing means a newer snapshot is being prepared.
Refreshes read only changes when possible (about 2 seconds in testing). When needed,
the tool switches to a full scan and produces the same result.
data.snapshots lists retained IDs, observed_at, age_s, backend, stable_file_ids
and roles (latest, previous, 1d, 7d). Diff needs stable file IDs on both sides.
data.incremental_fallback explains why a full scan replaced an incremental refresh.
data.base_full_snapshot_id and base_full_observed_at identify the full scan
that started the published snapshot's lineage. base_full_observed_local gives
its local time. data.chain_length counts completed incremental refreshes
since that full scan and is zero for a full snapshot.
data.open_tracked counts files monitored for ongoing changes. Null means
tracking has yet to initialize, and zero means the tracked set is empty.
data.last_full_check_unmatched_bytes adds the absolute changes in allocation
that the USN journal did not account for in the latest completed full-scan check.
snapshot.incremental shows base_snapshot_id, changed_records and chain_length
when the published snapshot was built incrementally. Its base_snapshot_id
identifies the immediately preceding snapshot.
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
        "fields" => ("Storage fields

allocated: disk allocation of observed files and their streams, deduplicated by file ID within a scope.
reclaimable: allocation that removing all observed links in the selected scope could free. Unknown link counts contribute zero.
risk safe: recognized cleanup with satisfied rule evidence. Get user approval before acting.
risk review: establish ownership, contents or dependencies before proposing action.
risk caution: data or system operation can be affected. App-specific checks are needed.
regenerable: expected recovery, including automatic rebuild, redownload, system management, unknown or unavailable.
activity: active means recently modified source may rebuild artifacts. idle means older source. mixed or unknown describe uncertain groups.
review: the recommendation asks a question. if_yes describes an eligible move if the answer allows it.
requires_review: an approval or verification is needed before acting. It can apply to multiple recommendations.
cleanup_after_review: the estimate applies after the stated cleanup checks and user approval.
unobserved: volume usage left unexplained after observed files and available accounting.
volume_used: total volume capacity minus reported free space.
scope_allocated: unique observed allocation beneath the queried path.
physical_used: physical usage from filesystem accounting, measured separately from reported free space.
KB, MB and GB in human-readable sizes use powers of 1024.
incomplete: partial observations or a material unexplained volume residual.
reclaimable_safe and reclaimable_needs_review: separate estimates from insights.
placement headline: safe cleanup, cleanup needing review, and conditional moves are separate estimates.
rule_matched_allocated: allocation covered by findings in this report, including managed paths and subject to category filters.
unexplained_allocated: observed allocation in the scope that matched no rule, across all categories.
rest: omitted rows and the relevant totals. Insights uses rest.findings and rest.unexplained.
Placement uses rest.work for omitted work and kept rows, and rest.observations for omitted observations.
Other lists use rest.count and rest.allocated. Diff uses a signed rest.allocated_delta.
", false),
        "insights" => ("Usage: tsa insights [path] [--category CATEGORY] [--min-size 100MB]
                    [--only summary|cleanup|review|unexplained].
Categories: rust, node, python, jvm-dotnet-go, dev-tools, windows, browsers,
apps, user-files. Default view is summary. Read summary.headline for safe and
review-dependent reclaimable space and unexplained allocation. Highlights locate
large paths. breakdown has the top two findings per category. Runtime disk images
and other managed paths appear in breakdown.retained outside category totals.
summary.sections lists counts. next gives commands. --only combines with --category.
data.findings show risk, evidence, locations, action and loss.
Use explain or top on an unexplained path before proposing an action.
Rule-matched allocation depends on category filters. Unexplained allocation is scope-wide.
rest.unexplained.outside_list counts disjoint paths and bytes below the size
threshold, outside selected branches, or beyond the five listed paths.
Get user approval before running a suggested cleanup command.
", true),
        "diff" => ("Usage: tsa diff [path] [--from auto|ID|previous|1d|7d] [--to ID|latest]
               [--min-delta 100MB] [-n 15].
Defaults to latest compared with the retained baseline closest to 24 hours
within 12 to 36 hours, or the oldest earlier snapshot. Find selected times,
ages, baseline_choice and available_baselines in summary. Intervals under five minutes are
flagged. 1d and 7d require a retained snapshot with the matching role.
free_delta measures volume free space. observed_allocated_delta measures
unique allocation. unexplained_delta includes reserved space and filesystem
metadata when known. other_unexplained_delta is the remainder. The optional
scope_allocated_delta is specific to the queried path.
data.grown and data.shrunk list the biggest signed changes (-n per list).
rollup marks a sum of rolled_up smaller increases or decreases. The
dir_old_allocated and dir_new_allocated fields show the entire directory.
data.moved reports same-volume moves. summary.moves gives count and examples
within the query's filters. incomplete marks uncertain
rows. rest counts unshown rows and sums their signed allocation deltas.
Use page.next_cursor for more rows. Earlier changes cannot be reconstructed from retained
snapshots. NO_BASELINE lists retained IDs, times and ages. UNSTABLE_BASELINE
means a selected snapshot lacks stable file IDs. Scan twice with --backend mft.
", true),
        "placement" => ("Usage: tsa placement [path] [--min-size 1GB] [--target VOLUME]
                     [--only summary|cleanup|review|kept|observations | --item ID]
                     [--exclude VOLUME ...].
Read data.summary.headline for safe cleanup, cleanup needing review, conditional
moves and free space after safe cleanup. breakdown explains the totals.
--only cleanup shows cleanup_safe and cleanup_after_review, with separate
subtotals in summary.breakdown.recommendations. Use activity to distinguish
idle sources from active sources that may recreate generated output.
Default view is summary. summary.sections lists counts. next gives commands.
largest_grouped_media identifies a large media file covered by a parent
recommendation and explains why it is absent as a separate row.
Ask question before using if_yes. review_blocked_reason explains why a review
has no executable plan. Copy verification and source removal are
separate decisions. kept.excludes lists separate cleanup IDs and sizes.
Lists show compact rows. clues ranks suffixes by unique allocated bytes.
Open an ID with --item using the same path, --min-size, --target and exclusions.
For an item seen in a list, cite that response's evidence_id#item id. The
detail response's evidence_id also refers to the same item.
data.item gives the full plan. Look up its method ID in the response's methods
dictionary and its target letter in target_candidates. Apply the plan's bindings
to command templates. Choose and verify a null destination.
A target is identified by volume_guid. blocked means the
operation is unavailable. page.shortcut shows a section filter. Ask the user
each question, resolve requires_review
and get approval before running any suggested command.
", true),
        "mcp" => ("Usage: tsa mcp [--exclude VOLUME ...].
Runs an MCP server over stdin and stdout. Supports 2026-07-28 discovery
and 2025-11-25 initialization. Repeat --exclude for drives to skip.
Scan returns a ticket immediately. Use tsa_status for progress.
Tool responses use the JSON envelope and the same evidence journal as the CLI.
", false),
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

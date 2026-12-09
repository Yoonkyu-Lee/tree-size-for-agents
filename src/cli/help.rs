use super::Error;

const OVERVIEW: &str = "tsa inspects Windows disk snapshots and plans storage changes.

Start: tsa drives -> tsa scan VOLUME -> tsa status VOLUME ->
tsa insights PATH -> tsa placement PATH ->
tsa explain PATH, tsa top PATH or tsa find PATH.

drives: volumes, free space and health.
scan <volume>: start a background scan.
status [volume]: poll for a published snapshot.
insights [path]: explain usage and suggest cleanup.
placement [path]: plan cleanup, moves and SSD retention.
explain <path>: size, hardlinks and matching rules.
top [path]: rank immediate children.
find [path]: filter descendants.
tree [path]: show large branches.
types [path]: group by extension.
journal [--limit N]: list evidence.
serve [--exclude VOLUME]: open the evidence viewer.
exclude [add|remove VOLUME]: manage skipped volumes.

Options: --volume VOLUME, --max-bytes 6000 (compact JSON), --cursor TOKEN,
--pretty. Paths infer volume. Relative paths use the working directory.
--exclude VOLUME skips a volume for this command.

JSON: ok selects snapshot/data or error/hint. rest is omitted rows.
Pass next_cursor to --cursor with the same query. incomplete or gaps signal
partial coverage. unobserved is unexplained usage after reserved_free and
filesystem_metadata when known. snapshot.stale means old data.
Ask the user each question. Resolve requires_review.
Cite evidence_id so users can check it in tsa serve.
tsa deletes nothing. Get user approval before running suggested commands.
Run tsa help <command> for options and fields.
";

const QUERY_OPTIONS: &str =
    "Query options: --volume VOLUME (system drive by default), --exclude VOLUME,
--max-bytes 6000 (compact JSON), --cursor TOKEN and --pretty.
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
Use the GUID to identify a volume after reconnecting it.
", false),
        "scan" => ("Usage: tsa scan <volume> [--backend auto|mft|dir] [--wait]
               [--volume VOLUME] [--max-bytes 6000] [--pretty].
auto selects a supported backend. mft may require an elevated terminal.
data.scan_id identifies the background scan. already_running means it reused
an existing scan. --wait includes the final data.status. Otherwise poll
tsa status <volume> and query when a snapshot is available.
", false),
        "status" => ("Usage: tsa status [volume] [--volume VOLUME] [--exclude VOLUME] [--max-bytes 6000] [--pretty].
data.phase is idle, scanning, building, done or failed. progress is a fraction
or null, and entries_seen counts observed entries. latest_snapshot_id identifies
the usable snapshot. Queries keep using it while refreshing is true.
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
Duration filters compare observed modification times with snapshot time.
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
        "insights" => ("Usage: tsa insights [path] [--category CATEGORY] [--min-size 100MB].
Categories: rust, node, python, jvm-dotnet-go, dev-tools, windows, browsers,
apps, user-files. Read data.summary for totals and unexplained_top paths.
data.findings show risk, evidence, locations, action and loss.
Use explain or top on an unexplained path before proposing an action.
Get user approval before running a suggested cleanup command.
", true),
        "placement" => ("Usage: tsa placement [path] [--min-size 1GB] [--target VOLUME] [--exclude VOLUME ...].
Read data.summary for cleanup savings, SSD retention and the conditional move
upper bound. work contains plans. kept lists SSD paths. observations group
related locations. A target is identified by volume_guid. blocked means the
operation is unavailable. Ask the user each question, resolve requires_review
and get approval before running any suggested command.
", true),
        "serve" => ("Usage: tsa serve [--port 0] [--no-open] [--exclude VOLUME ...].
Starts a local read-only server and prints its URL as JSON.
Port 0 lets the system choose a port. --no-open leaves the browser closed.
Repeat --exclude for volumes the server should skip.
Open an evidence_id in the viewer to compare the recorded result with current state.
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

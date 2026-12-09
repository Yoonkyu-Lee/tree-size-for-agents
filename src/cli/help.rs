use super::Error;

const OVERVIEW: &str = "tsa inspects Windows disk snapshots and plans storage changes.

Start: tsa drives --exclude E: -> tsa scan C: -> tsa status C: ->
tsa insights C:/ -> tsa placement C:/ --exclude E: ->
tsa explain PATH, tsa top PATH or tsa find PATH.

drives             List volumes, free space and health.
scan <volume>      Start a background scan.
status [volume]    Poll for a published snapshot.
insights [path]    Explain space usage and suggest cleanup.
placement [path]   Plan what to keep, move, review or clean.
explain <path>     Inspect size, hardlinks and matching rules.
top [path]         Rank immediate children.
find [path]        Search descendants by size, age, name or type.
tree [path]        Show large branches.
types [path]       Group files by extension.

Options: --volume C: (default), --max-bytes 6000 (compact JSON),
--cursor TOKEN, --pretty. Paths infer volume. Relative paths use the working
directory. Use --exclude VOLUME with drives or placement.

JSON: ok selects snapshot/data or error/hint. Follow the hint on errors.
rest summarizes omitted rows. Repeat the query with next_cursor until absent.
incomplete or gaps mean partial coverage. unobserved is used space minus indexed
allocation. snapshot.stale marks old data. Ask the user each question and
resolve requires_review before acting.

tsa deletes nothing. Get user approval before running a suggested cleanup or move command.
Run tsa help <command> for options and output fields.
";

const QUERY_OPTIONS: &str = "Query options: --volume C: (default), --max-bytes 6000 (compact JSON),
--cursor TOKEN and --pretty. With no path the query starts at the volume root.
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
        "status" => ("Usage: tsa status [volume] [--volume C:] [--max-bytes 6000] [--pretty].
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

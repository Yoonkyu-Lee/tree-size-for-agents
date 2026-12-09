use std::fmt::Write;

use serde_json::{json, Map, Value};

use crate::{cli, insights};

#[derive(Clone, Copy)]
enum Input {
    Text,
    Choice(&'static [&'static str]),
    Integer(u64, u64),
    Size,
    Switch,
    List,
}

#[derive(Clone, Copy)]
struct Parameter {
    name: &'static str,
    flag: &'static str,
    input: Input,
    description: &'static str,
    required: bool,
}

const fn param(
    name: &'static str,
    flag: &'static str,
    input: Input,
    description: &'static str,
) -> Parameter {
    Parameter {
        name,
        flag,
        input,
        description,
        required: false,
    }
}

const fn required(mut parameter: Parameter) -> Parameter {
    parameter.required = true;
    parameter
}

const PATH: Parameter = param(
    "path",
    "",
    Input::Text,
    "Directory or file path. Relative paths use the server's working directory.",
);
const VOLUME: Parameter = param(
    "volume",
    "--volume",
    Input::Text,
    "Drive letter. Use the drive of an explicit path.",
);
const VOLUME_PATH: Parameter = param(
    "path",
    "--path",
    Input::Text,
    "Infer the drive from this local path. The path itself need not exist.",
);
const EXCLUDE: Parameter = param(
    "exclude",
    "--exclude",
    Input::List,
    "One drive letter or an array of drive letters to skip for this request.",
);
const MAX_BYTES: Parameter = param(
    "max_bytes",
    "--max-bytes",
    Input::Integer(1024, usize::MAX as u64),
    "Maximum compact JSON bytes. Defaults to 6000.",
);
const CURSOR: Parameter = param(
    "cursor",
    "--cursor",
    Input::Text,
    "Copy page.next_cursor from a previous result and preserve the other query arguments.",
);
const PRETTY: Parameter = param(
    "pretty",
    "--pretty",
    Input::Switch,
    "Indent the JSON text. The compact result sets the budget.",
);
const N: Parameter = param(
    "n",
    "-n",
    Input::Integer(1, usize::MAX as u64),
    "Maximum number of rows.",
);
const KIND: Parameter = param(
    "kind",
    "--kind",
    Input::Choice(&["dir", "file", "any"]),
    "Filter by entry kind.",
);
const BY: Parameter = param(
    "by",
    "--by",
    Input::Choice(&["allocated", "reclaimable", "files"]),
    "Sort the immediate children.",
);
const MIN_SIZE: Parameter = param(
    "min_size",
    "--min-size",
    Input::Size,
    "Minimum allocated size in bytes or with units such as 100MB.",
);
const ONLY_INSIGHTS: Parameter = param(
    "only",
    "--only",
    Input::Choice(&["summary", "cleanup", "review", "unexplained"]),
    "Select a specific section.",
);
const ONLY_PLACEMENT: Parameter = param(
    "only",
    "--only",
    Input::Choice(&["summary", "cleanup", "review", "kept", "observations"]),
    "Select a specific section.",
);

// The same parameter entries define the input schema and produce the CLI arguments.
pub(super) struct Tool {
    command: &'static str,
    common: &'static [Parameter],
    specific: &'static [Parameter],
}

const QUERY: &[Parameter] = &[PATH, VOLUME, EXCLUDE, MAX_BYTES, CURSOR, PRETTY];
const GLOBAL: &[Parameter] = &[EXCLUDE, MAX_BYTES, PRETTY];
const TOOLS: &[Tool] = &[
    Tool {
        command: "drives",
        common: GLOBAL,
        specific: &[VOLUME_PATH, VOLUME, CURSOR],
    },
    Tool {
        command: "scan",
        common: GLOBAL,
        specific: &[
            VOLUME_PATH,
            VOLUME,
            param(
                "backend",
                "--backend",
                Input::Choice(&["auto", "mft", "dir"]),
                "Scan backend. Defaults to auto.",
            ),
            param(
                "full",
                "--full",
                Input::Switch,
                "Request a full scan. Otherwise refresh changed entries when possible.",
            ),
        ],
    },
    Tool {
        command: "status",
        common: GLOBAL,
        specific: &[VOLUME_PATH, VOLUME],
    },
    Tool {
        command: "top",
        common: QUERY,
        specific: &[N, BY, KIND],
    },
    Tool {
        command: "tree",
        common: QUERY,
        specific: &[
            param(
                "depth",
                "--depth",
                Input::Integer(0, usize::MAX as u64),
                "Maximum directory depth.",
            ),
            MIN_SIZE,
        ],
    },
    Tool {
        command: "find",
        common: QUERY,
        specific: &[
            MIN_SIZE,
            param(
                "older_than",
                "--older-than",
                Input::Text,
                "Modification cutoff in ISO 8601 or a duration such as 90d.",
            ),
            param(
                "newer_than",
                "--newer-than",
                Input::Text,
                "Modification cutoff in ISO 8601 or a duration such as 7d.",
            ),
            param(
                "ext",
                "--ext",
                Input::List,
                "An extension, comma-separated extensions, or an array of extensions.",
            ),
            param(
                "name",
                "--name",
                Input::Text,
                "Glob applied to the entry's name.",
            ),
            KIND,
        ],
    },
    Tool {
        command: "types",
        common: QUERY,
        specific: &[N],
    },
    Tool {
        command: "explain",
        common: &[required(PATH), VOLUME, EXCLUDE, MAX_BYTES, CURSOR, PRETTY],
        specific: &[],
    },
    Tool {
        command: "insights",
        common: QUERY,
        specific: &[
            param(
                "category",
                "--category",
                Input::Choice(insights::CATEGORIES),
                "Filter by category.",
            ),
            MIN_SIZE,
            ONLY_INSIGHTS,
        ],
    },
    Tool {
        command: "placement",
        common: QUERY,
        specific: &[
            MIN_SIZE,
            ONLY_PLACEMENT,
            param(
                "target",
                "--target",
                Input::Text,
                "Destination drive letter.",
            ),
            param(
                "item",
                "--item",
                Input::Text,
                "Placement item ID. Preserve the path, size and target from the list.",
            ),
        ],
    },
    Tool {
        command: "diff",
        common: QUERY,
        specific: &[
            param(
                "from",
                "--from",
                Input::Text,
                "Baseline snapshot ID or auto, previous, 1d, or 7d.",
            ),
            param(
                "to",
                "--to",
                Input::Text,
                "Comparison snapshot ID or latest.",
            ),
            param(
                "min_delta",
                "--min-delta",
                Input::Size,
                "Minimum absolute change in bytes or with units such as 100MB.",
            ),
            N,
        ],
    },
    Tool {
        command: "journal",
        common: &[],
        specific: &[param(
            "limit",
            "--limit",
            Input::Integer(1, 500),
            "Maximum number of recent records.",
        )],
    },
    Tool {
        command: "help",
        common: &[],
        specific: &[param(
            "topic",
            "",
            Input::Choice(&[
                "drives",
                "scan",
                "status",
                "top",
                "tree",
                "find",
                "types",
                "explain",
                "insights",
                "placement",
                "diff",
                "journal",
                "mcp",
                "fields",
            ]),
            "Command or fields glossary. Omit for the overview.",
        )],
    },
];

impl Input {
    fn schema(self) -> Value {
        let text = json!({"type": "string", "minLength": 1});
        match self {
            Self::Text => text,
            Self::Choice(values) => json!({"type": "string", "enum": values}),
            Self::Integer(min, max) => json!({"type": "integer", "minimum": min, "maximum": max}),
            Self::Size => json!({"anyOf": [text, {"type": "integer", "minimum": 0}]}),
            Self::Switch => json!({"type": "boolean"}),
            Self::List => json!({"anyOf": [text, {"type": "array", "minItems": 1, "items": text}]}),
        }
    }

    fn accepts(self, value: &Value) -> bool {
        let text = |item: &Value| {
            item.as_str()
                .is_some_and(|text| !text.is_empty() && !text.contains('\0'))
        };
        match self {
            Self::Text => text(value),
            Self::Choice(values) => value.as_str().is_some_and(|value| values.contains(&value)),
            Self::Integer(min, max) => value.as_u64().is_some_and(|n| (min..=max).contains(&n)),
            Self::Size => text(value) || value.as_u64().is_some(),
            Self::Switch => value.is_boolean(),
            Self::List => {
                text(value)
                    || value
                        .as_array()
                        .is_some_and(|items| !items.is_empty() && items.iter().all(text))
            }
        }
    }
}

impl Tool {
    fn parameters(&self) -> impl Iterator<Item = &Parameter> {
        self.common.iter().chain(self.specific)
    }

    fn definition(&self) -> Value {
        let mut properties = Map::new();
        let mut required = Vec::new();
        for parameter in self.parameters() {
            let mut schema = parameter.input.schema();
            schema["description"] = json!(parameter.description);
            properties.insert(parameter.name.to_owned(), schema);
            if parameter.required {
                required.push(parameter.name);
            }
        }
        let mut schema =
            json!({"type": "object", "properties": properties, "additionalProperties": false});
        if !required.is_empty() {
            schema["required"] = json!(required);
        }
        if self.command == "scan" {
            schema["anyOf"] = json!([{"required": ["path"]}, {"required": ["volume"]}]);
        }
        json!({
            "name": format!("tsa_{}", self.command),
            "description": cli::command_description(self.command).expect("tool must have an overview help entry"),
            "inputSchema": schema,
            "annotations": {"readOnlyHint": self.command != "scan", "destructiveHint": false, "openWorldHint": false},
        })
    }

    fn cli_arguments(&self, input: &Map<String, Value>) -> Result<Vec<String>, String> {
        for name in input.keys() {
            if !self.parameters().any(|parameter| name == parameter.name) {
                return Err(format!(
                    "Unknown argument {name}. See the tool's input schema."
                ));
            }
        }
        let mut args = vec![self.command.to_owned()];
        let mut positional = None;
        for parameter in self.parameters() {
            let Some(value) = input.get(parameter.name) else {
                if parameter.required {
                    return Err(format!("{} is required.", parameter.name));
                }
                continue;
            };
            if !parameter.input.accepts(value) {
                return Err(format!(
                    "Invalid value for {}. {}",
                    parameter.name, parameter.description
                ));
            }
            if parameter.flag.is_empty() {
                positional = value.as_str();
            } else if matches!(parameter.input, Input::Switch) {
                if value == true {
                    args.push(parameter.flag.to_owned());
                }
            } else if let Some(items) = value.as_array() {
                let items = items.iter().filter_map(Value::as_str);
                if parameter.name == "exclude" {
                    args.extend(items.map(|item| format!("{}={item}", parameter.flag)));
                } else {
                    args.push(format!(
                        "{}={}",
                        parameter.flag,
                        items.collect::<Vec<_>>().join(",")
                    ));
                }
            } else {
                let argument = value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned);
                args.push(format!("{}={argument}", parameter.flag));
            }
        }
        if let Some(positional) = positional {
            if positional.starts_with('-') {
                args.push("--".into());
            }
            args.push(positional.to_owned());
        }
        Ok(args)
    }

    pub(super) fn call(&self, arguments: Option<&Value>, exclude: &[String]) -> Value {
        let empty = Map::new();
        let args = match arguments {
            None => self.cli_arguments(&empty),
            Some(Value::Object(arguments)) => self.cli_arguments(arguments),
            Some(_) => Err("arguments must be an object matching the tool's input schema.".into()),
        };
        let (code, bytes) = match args {
            Ok(args) => cli::run_mcp_command(&args, exclude),
            Err(error) => cli::mcp_bad_args(self.command, error),
        };
        json!({
            "content": [{"type": "text", "text": String::from_utf8(bytes).expect("CLI envelopes are UTF-8")}],
            "isError": code != 0,
        })
    }
}

pub(super) fn tool(name: &str) -> Option<&'static Tool> {
    let command = name.strip_prefix("tsa_")?;
    TOOLS.iter().find(|tool| tool.command == command)
}

pub(super) fn list() -> Value {
    json!({"tools": TOOLS.iter().map(Tool::definition).collect::<Vec<_>>()})
}

pub(crate) fn help(topic: Option<&str>) -> String {
    let Some(command) = topic.filter(|topic| *topic != "mcp") else {
        return r#"Inspect published Windows disk snapshots with TSA MCP tools.
Start with tsa_status {"path":"C:\\"}. If a new observation is needed, call tsa_scan
with the same arguments. Poll tsa_status for the new snapshot. Then call tsa_insights
and tsa_placement with the path you want to assess. See the next array for follow-up
tool calls. Use tsa_explain, tsa_top, tsa_types or tsa_find to inspect a specific path.
Use tsa_help {"topic":"placement"} for a tool's arguments or {"topic":"fields"}
for the glossary. tools/list returns all input schemas.
Tool text contains a JSON envelope. Check ok before reading data. Follow
page.next_cursor with the same arguments plus cursor. Increase max_bytes to 16000
for more detail. Read the item's question and resolve requires_review with the
user before acting. Cite <evidence_id>#<item id> from the tool that showed it.
TSA makes no changes to analyzed paths. Get user approval before running actions.
"#
        .to_owned();
    };
    if command == "fields" {
        return cli::fields_help();
    }
    let Some(tool) = TOOLS.iter().find(|tool| tool.command == command) else {
        return "Call tools/list to see TSA's MCP tools and their input schemas.".into();
    };
    let (example, details) = match command {
        "drives" => (json!({}), "data.items shows mounted volumes, free space and health. Supply path or volume to inspect just one drive."),
        "scan" => (json!({"path": "C:\\"}), "Supply path or volume. The tool immediately returns data.scan_id. Poll tsa_status with the same drive. The default reads changes and switches to a full scan when necessary."),
        "status" => (json!({"path": "C:\\"}), "data.phase reports the latest scan and data.snapshots lists retained generations. Queries read the last fully published snapshot while refreshing is true."),
        "top" => (json!({"path": "C:\\", "n": 10}), "data.items ranks immediate children. Read allocated, reclaimable and incomplete."),
        "tree" => (json!({"path": "C:\\", "depth": 2}), "data.items lists descendants within depth and min_size."),
        "find" => (json!({"path": "C:\\", "older_than": "90d", "min_size": "1GB"}), "data.items lists matches. Age filters use modification time. Access time is unused."),
        "types" => (json!({"path": "C:\\", "n": 10}), "data.items groups allocated space by filename extension."),
        "explain" => (json!({"path": "C:\\Users"}), "data shows allocation, scope, links and any matching rules for the requested path."),
        "insights" => (json!({"path": "C:\\", "category": "rust", "only": "review"}), "The default summary gives safe and review-dependent estimates. Each next entry supplies a tool and arguments. Inspect unexplained paths with tsa_top or tsa_explain."),
        "placement" => (json!({"path": "C:\\", "only": "review"}), "The default summary gives cleanup and conditional move totals. Call the tool with the arguments in next. To read a full item plan, call tsa_placement {\"path\":\"C:\\\\\",\"item\":\"<id>\"} using the list's path, min_size, target and exclude. The list's item_call gives a template. Read method definitions and target_candidates in the details. Ask question and get user approval before taking action."),
        "diff" => (json!({"path": "C:\\", "from": "previous", "n": 10}), "data.grown, data.shrunk and data.moved describe changes. summary explains the baseline, the interval and alternative snapshots."),
        "journal" => (json!({"limit": 10}), "data.items lists recent evidence. Current volume exclusions also apply to past entries."),
        "help" => (json!({"topic": "fields"}), "data.text explains a TSA tool or the output fields. Use tools/list for input schemas."),
        _ => unreachable!("all TSA MCP tools have a help entry"),
    };
    let mut text = format!("Call tsa_{command} with {example}.\n{details}\nArguments:\n");
    for parameter in tool.parameters() {
        let _ = writeln!(text, "{}: {}", parameter.name, parameter.description);
        if let Input::Choice(values) = parameter.input {
            let _ = writeln!(text, "  Values: {}.", values.join(", "));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_and_required_fields_match_the_exposed_surface() {
        let list = list();
        assert_eq!(list["tools"].as_array().unwrap().len(), 13);
        assert!(tool("tsa_serve").is_none());
        assert!(tool("tsa_exclude").is_none());
        assert_eq!(
            tool("tsa_scan").unwrap().definition()["inputSchema"]["anyOf"],
            json!([{"required": ["path"]}, {"required": ["volume"]}])
        );
        assert_eq!(
            tool("tsa_explain").unwrap().definition()["inputSchema"]["required"],
            json!(["path"])
        );
    }

    #[test]
    fn tool_values_cannot_introduce_unadvertised_cli_flags() {
        let scan = tool("tsa_scan").unwrap();
        let input = json!({"volume": "C:", "wait": true});
        assert!(scan.cli_arguments(input.as_object().unwrap()).is_err());
        let input = json!({"volume": "--wait", "full": true});
        let args = scan.cli_arguments(input.as_object().unwrap()).unwrap();
        assert_eq!(args, ["scan", "--volume=--wait", "--full"]);
        let input = json!({"limit": "clear"});
        assert!(tool("tsa_journal")
            .unwrap()
            .cli_arguments(input.as_object().unwrap())
            .is_err());
        let input = json!({"ext": ["mkv", "mp4"], "name": "--full", "min_size": 1024});
        let args = tool("tsa_find")
            .unwrap()
            .cli_arguments(input.as_object().unwrap())
            .unwrap();
        assert_eq!(
            args,
            ["find", "--min-size=1024", "--ext=mkv,mp4", "--name=--full"]
        );
    }
}

//! JSON-RPC over newline-delimited stdio. Each tool invocation opens its own snapshot.

mod tools;

pub(crate) use tools::help;

use std::io::{self, BufRead, Read, Write};

use serde_json::{json, Map, Value};

const MODERN: &str = "2026-07-28";
const LEGACY: &str = "2025-11-25";
const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
const MAX_REQUEST_BYTES: u64 = 1024 * 1024;
const INSTRUCTIONS: &str = "Start with tsa_status. Use the published snapshot if it is available. Call tsa_scan only when a snapshot is missing or a new observation is needed, then follow progress with tsa_status. Use tsa_insights and tsa_placement for assessment and recommendations. Cite <evidence_id>#<item id> from the same tool's list. tsa leaves the analyzed files untouched and writes only snapshots and evidence to app storage. Get user approval before deleting or moving files.";

pub(crate) fn run(args: &[String]) -> i32 {
    let exclude = match exclusions(args) {
        Ok(exclude) => exclude,
        Err(error) => {
            eprintln!("tsa mcp: {error}");
            return 2;
        }
    };
    match serve(io::stdin().lock(), io::stdout().lock(), &exclude) {
        Ok(()) => 0,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => 0,
        Err(error) => {
            eprintln!("tsa mcp: {error}");
            1
        }
    }
}

fn exclusions(args: &[String]) -> Result<Vec<String>, String> {
    let mut exclude = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let value = if arg == "--exclude" {
            args.next().map(String::as_str)
        } else {
            arg.strip_prefix("--exclude=")
        };
        let volume = value.ok_or("Use tsa mcp [--exclude VOLUME ...].")?;
        exclude.push(volume.to_owned());
    }
    crate::drives::effective_exclusions(&exclude)?;
    Ok(exclude)
}

fn serve(mut input: impl BufRead, mut output: impl Write, exclude: &[String]) -> io::Result<()> {
    let mut session = Session {
        legacy_initialized: false,
        exclude,
    };
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = (&mut input)
            .take(MAX_REQUEST_BYTES + 1)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(());
        }
        let response = if line.len() as u64 > MAX_REQUEST_BYTES {
            if line.last() != Some(&b'\n') {
                input.skip_until(b'\n')?;
            }
            Some(rpc_error(
                &Value::Null,
                -32700,
                "Request exceeds the stdio message limit.",
            ))
        } else {
            match serde_json::from_slice(&line) {
                Ok(request) => session.request(request),
                Err(_) => Some(rpc_error(&Value::Null, -32700, "Invalid JSON.")),
            }
        };
        if let Some(response) = response {
            serde_json::to_writer(&mut output, &response)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
}

struct Session<'a> {
    legacy_initialized: bool,
    exclude: &'a [String],
}

impl Session<'_> {
    fn request(&mut self, request: Value) -> Option<Value> {
        let id = request.get("id").unwrap_or(&Value::Null);
        let valid_id = id.is_string() || id.as_i64().is_some() || id.as_u64().is_some();
        let Some(method) = request["method"]
            .as_str()
            .filter(|_| request["jsonrpc"] == "2.0")
        else {
            return Some(rpc_error(
                if valid_id { id } else { &Value::Null },
                -32600,
                "Invalid JSON-RPC request.",
            ));
        };
        if request.get("id").is_none() {
            // A notification cannot invoke a tool or produce a response.
            return None;
        }
        if !valid_id {
            return Some(rpc_error(
                &Value::Null,
                -32600,
                "Request ID must be a string or integer.",
            ));
        }
        Some(self.dispatch(id, method, request.get("params")))
    }

    fn dispatch(&mut self, id: &Value, method: &str, params: Option<&Value>) -> Value {
        let empty = Map::new();
        let params = match params {
            Some(Value::Object(params)) => params,
            None => &empty,
            _ => return rpc_error(id, -32602, "params must be an object."),
        };
        let version = params.get("_meta").and_then(|meta| meta.get(VERSION_KEY));
        if method == "initialize" && version.is_none() {
            return self.initialize(id, params);
        }
        let modern = match version {
            Some(Value::String(version)) if version == MODERN => {
                if !params["_meta"][CLIENT_CAPABILITIES].is_object() {
                    return rpc_error(
                        id,
                        -32602,
                        "Modern requests require client capabilities in params._meta.",
                    );
                }
                true
            }
            Some(Value::String(version)) if version == LEGACY && self.legacy_initialized => false,
            Some(Value::String(version)) => {
                if version == LEGACY {
                    return rpc_error(id, -32602, "Call initialize to use protocol 2025-11-25.");
                }
                return json!({"jsonrpc": "2.0", "id": id, "error": {
                    "code": -32022, "message": "Unsupported protocol version",
                    "data": {"supported": [MODERN, LEGACY], "requested": version},
                }});
            }
            Some(_) => return rpc_error(id, -32602, "The protocol version must be a string."),
            None if method == "ping"
                || (self.legacy_initialized && method != "server/discover") =>
            {
                false
            }
            None => {
                return rpc_error(
                    id,
                    -32602,
                    "Set the protocol version in params._meta or call initialize.",
                )
            }
        };
        let result = match method {
            "server/discover" if modern => json!({
                "supportedVersions": [MODERN],
                "capabilities": {"tools": {}},
                "instructions": INSTRUCTIONS,
            }),
            "ping" => json!({}),
            "tools/list" => {
                if params.contains_key("cursor") {
                    return rpc_error(id, -32602, "The tool list fits on one page.");
                }
                tools::list()
            }
            "tools/call" => {
                let Some(name) = params.get("name").and_then(Value::as_str) else {
                    return rpc_error(id, -32602, "tools/call requires a tool name.");
                };
                let Some(tool) = tools::tool(name) else {
                    return rpc_error(
                        id,
                        -32602,
                        "Unknown tool. Use tools/list to discover available tools.",
                    );
                };
                tool.call(params.get("arguments"), self.exclude)
            }
            _ => return rpc_error(id, -32601, "Method not found."),
        };
        rpc_result(id, result, modern)
    }

    fn initialize(&mut self, id: &Value, params: &Map<String, Value>) -> Value {
        if !params.get("protocolVersion").is_some_and(Value::is_string)
            || !params.get("capabilities").is_some_and(Value::is_object)
            || !params.get("clientInfo").is_some_and(Value::is_object)
        {
            return rpc_error(
                id,
                -32602,
                "initialize requires protocolVersion, capabilities and clientInfo.",
            );
        }
        self.legacy_initialized = true;
        rpc_result(
            id,
            json!({
                "protocolVersion": LEGACY,
                "capabilities": {"tools": {}},
                "serverInfo": implementation(),
                "instructions": INSTRUCTIONS,
            }),
            false,
        )
    }
}

fn implementation() -> Value {
    json!({"name": "tsa", "version": env!("CARGO_PKG_VERSION")})
}

fn rpc_result(id: &Value, mut result: Value, modern: bool) -> Value {
    if modern {
        result["resultType"] = json!("complete");
        result["_meta"] = json!({SERVER_INFO: implementation()});
    }
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(method: &str, id: i32, params: Value) -> Value {
        json!({"jsonrpc": "2.0", "method": method, "id": id, "params": params})
    }

    fn modern_params(version: &str) -> Value {
        json!({"_meta": {VERSION_KEY: version, CLIENT_CAPABILITIES: {}}})
    }

    #[test]
    fn modern_requests_negotiate_per_request() {
        let mut session = Session {
            legacy_initialized: false,
            exclude: &[],
        };
        let discovery = session
            .request(request("server/discover", 7, modern_params(MODERN)))
            .unwrap();
        assert_eq!(discovery["result"]["supportedVersions"], json!([MODERN]));
        assert_eq!(discovery["result"]["resultType"], "complete");
        assert_eq!(discovery["result"]["_meta"][SERVER_INFO]["name"], "tsa");
        let unsupported = session
            .request(request("tools/list", 8, modern_params("1900-01-01")))
            .unwrap();
        assert_eq!(unsupported["error"]["code"], -32022);
        assert_eq!(
            unsupported["error"]["data"]["supported"],
            json!([MODERN, LEGACY])
        );
        let missing = session
            .request(request("tools/list", 9, json!({})))
            .unwrap();
        assert_eq!(missing["error"]["code"], -32602);
        let missing_capability = session
            .request(request(
                "tools/list",
                10,
                json!({"_meta": {VERSION_KEY: MODERN}}),
            ))
            .unwrap();
        assert_eq!(missing_capability["error"]["code"], -32602);
        let mut direct = Session {
            legacy_initialized: false,
            exclude: &[],
        };
        let list = direct
            .request(request("tools/list", 11, modern_params(MODERN)))
            .unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 13);
    }

    #[test]
    fn legacy_stdio_framing_keeps_notifications_silent() {
        let initialize = request(
            "initialize",
            1,
            json!({
                "protocolVersion": LEGACY, "capabilities": {}, "clientInfo": {"name": "fixture", "version": "1"},
            }),
        );
        let notification = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        let invalid_tool = request("tools/call", 3, json!({"name": "tsa_serve"}));
        let input = format!(
            "{initialize}\r\n{notification}\n{{\n{}\n{invalid_tool}\n",
            request("ping", 2, json!({}))
        );
        let mut output = Vec::new();
        serve(input.as_bytes(), &mut output, &[]).unwrap();
        let responses: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(responses.len(), 4);
        assert_eq!(responses[0]["result"]["protocolVersion"], LEGACY);
        assert_eq!(responses[1]["error"]["code"], -32700);
        assert_eq!(responses[2]["result"], json!({}));
        assert_eq!(responses[3]["error"]["code"], -32602);
    }
}

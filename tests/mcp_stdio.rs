#![cfg(windows)]

use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const MODERN: &str = "2026-07-28";
const LEGACY: &str = "2025-11-25";
const EXCLUDED: [&str; 4] = ["--exclude", "E:", "--exclude", "D:"];
const TOOLS: [&str; 13] = [
    "tsa_drives",
    "tsa_scan",
    "tsa_status",
    "tsa_top",
    "tsa_tree",
    "tsa_find",
    "tsa_types",
    "tsa_explain",
    "tsa_insights",
    "tsa_placement",
    "tsa_diff",
    "tsa_journal",
    "tsa_help",
];

struct Process {
    child: Child,
    lines: Receiver<std::io::Result<String>>,
}

impl Process {
    fn start(command: &mut Command) -> Self {
        let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Self { child, lines }
    }

    fn receive(&self) -> Value {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        serde_json::from_str(&line)
            .unwrap_or_else(|error| panic!("invalid stdout: {error}: {line}"))
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Client {
    stdin: ChildStdin,
    server: Process,
    modern: bool,
    next_id: u64,
}

impl Client {
    fn start(modern: bool, journal: bool) -> Self {
        let mut server = Process::start(
            Command::new(env!("CARGO_BIN_EXE_tsa"))
                .arg("mcp")
                .args(EXCLUDED)
                .env("TSA_NO_JOURNAL", if journal { "0" } else { "1" })
                .stdin(Stdio::piped()),
        );
        Self {
            stdin: server.child.stdin.take().unwrap(),
            server,
            modern,
            next_id: 1,
        }
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, mut params: Value) -> Value {
        if self.modern {
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": MODERN,
                "io.modelcontextprotocol/clientCapabilities": {}
            });
        }
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}));
        let reply = self.server.receive();
        assert_eq!(reply["jsonrpc"], "2.0", "{reply}");
        assert_eq!(reply["id"], id, "{reply}");
        reply
    }

    fn result(&mut self, method: &str, params: Value) -> Value {
        let reply = self.request(method, params);
        assert!(reply["result"].is_object(), "{method}: {reply}");
        reply["result"].clone()
    }

    fn discover(&mut self) {
        let result = self.result("server/discover", json!({}));
        assert!(
            result["supportedVersions"]
                .as_array()
                .unwrap()
                .contains(&json!(MODERN)),
            "{result}"
        );
        assert!(result["capabilities"]["tools"].is_object(), "{result}");
        eprintln!("MCP selected {MODERN} from {}", result["supportedVersions"]);
    }

    fn list_tools(&mut self) {
        let result = self.result("tools/list", json!({}));
        let tools = result["tools"].as_array().unwrap();
        assert_eq!(tools.len(), TOOLS.len());
        let names: BTreeSet<_> = tools
            .iter()
            .map(|tool| {
                assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
                assert!(tool["description"].is_string(), "{tool}");
                tool["name"].as_str().unwrap()
            })
            .collect();
        assert_eq!(names, TOOLS.into_iter().collect());
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        let result = self.result("tools/call", json!({"name": name, "arguments": arguments}));
        if self.modern {
            assert_eq!(result["resultType"], "complete", "{result}");
        }
        let text = &result["content"][0];
        assert_eq!(text["type"], "text", "{result}");
        let envelope: Value = serde_json::from_str(text["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            result["isError"].as_bool().unwrap_or(false),
            !envelope["ok"].as_bool().unwrap()
        );
        envelope
    }

    fn call_ok(&mut self, name: &str, arguments: Value) -> Value {
        let value = self.call(name, arguments);
        assert_eq!(value["ok"], true, "{name}: {value}");
        value
    }
}

#[test]
fn modern_stdio_discovers_and_handles_each_request_version() {
    let mut client = Client::start(true, false);
    client.result("ping", json!({}));
    client.discover();
    client.list_tools();
    let unknown = client.request("tsa/unknown", json!({}));
    assert_eq!(unknown["error"]["code"], -32601, "{unknown}");

    let id = "unsupported-version";
    client.send(
        json!({"jsonrpc":"2.0", "id":id, "method":"ping", "params":{"_meta":{
            "io.modelcontextprotocol/protocolVersion":"1900-01-01",
            "io.modelcontextprotocol/clientCapabilities":{}
        }}}),
    );
    let reply = client.server.receive();
    assert_eq!(reply["id"], id, "{reply}");
    assert_eq!(reply["error"]["code"], -32022, "{reply}");
    assert!(
        reply["error"]["data"]["supported"]
            .as_array()
            .unwrap()
            .contains(&json!(MODERN)),
        "{reply}"
    );
    client.result("ping", json!({}));

    // The excluded path is rejected by the adapter before any volume API is used.
    let blocked = client.call("tsa_top", json!({"path":"D:/"}));
    assert_eq!(blocked["error"]["code"], "VOLUME_EXCLUDED", "{blocked}");
}

#[test]
fn legacy_stdio_initializes_and_does_not_reply_to_notifications() {
    let mut client = Client::start(false, false);
    let result = client.result(
        "initialize",
        json!({
            "protocolVersion": LEGACY,
            "capabilities": {},
            "clientInfo": {"name": "tsa-integration-test", "version": "1"}
        }),
    );
    assert_eq!(result["protocolVersion"], LEGACY, "{result}");
    assert!(result["capabilities"]["tools"].is_object(), "{result}");
    eprintln!("MCP legacy negotiated {}", result["protocolVersion"]);
    client.send(json!({"jsonrpc":"2.0", "method":"notifications/initialized"}));
    client.send(json!({"jsonrpc":"2.0", "method":"notifications/unknown"}));
    client.list_tools();
    client.call_ok("tsa_help", json!({"topic":"fields"}));
}

fn cli_scan(full: bool) -> String {
    let mode = if full { "--full" } else { "--incremental" };
    let output = Command::new(env!("CARGO_BIN_EXE_tsa"))
        .args(["scan", "C:", "--backend", "mft", mode, "--exclude", "E:"])
        .env("TSA_NO_JOURNAL", "1")
        .output()
        .unwrap();
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(output.status.success(), "{body}");
    assert_eq!(body["data"]["already_running"], false, "{body}");
    body["data"]["scan_id"].as_str().unwrap().to_owned()
}

fn observe_publication(client: &mut Client, old: &str, incoming: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut checked_old = false;
    loop {
        let status = client.call_ok("tsa_status", json!({"volume":"C:"}));
        let phase = status["data"]["phase"].as_str().unwrap();
        assert_ne!(phase, "failed", "{status}");
        assert_eq!(status["data"]["scan_id"], incoming, "{status}");
        let top = client.call_ok("tsa_top", json!({"path":"C:/", "n":1}));
        assert!(status["evidence_id"].is_null() && top["evidence_id"].is_null());
        let id = top["snapshot"]["id"].as_str().unwrap();
        assert!(id == old || id == incoming, "unexpected ID {id}");
        checked_old |= id == old;
        if phase == "done" && status["data"]["latest_snapshot_id"] == incoming {
            assert!(
                checked_old,
                "no request observed the old generation during refresh"
            );
            assert_eq!(id, incoming, "{top}");
            return status;
        }
        assert!(Instant::now() < deadline, "refresh timed out: {status}");
        std::thread::sleep(Duration::from_millis(125));
    }
}

fn check_web_evidence(envelope: &Value) {
    let browser_server = Process::start(
        Command::new(env!("CARGO_BIN_EXE_tsa"))
            .args(["serve", "--port", "0", "--no-open"])
            .args(EXCLUDED)
            .stdin(Stdio::null()),
    );
    let address = browser_server.receive();
    assert_eq!(address["ok"], true, "{address}");
    let (host, token) = address["url"]
        .as_str()
        .unwrap()
        .strip_prefix("http://")
        .unwrap()
        .split_once("/#")
        .unwrap();
    assert!(host.starts_with("127.0.0.1:"));
    let id = envelope["evidence_id"].as_str().unwrap();
    let mut stream = TcpStream::connect(host).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "GET /api/evidence/{id} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {token}\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200 "), "{response}");
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["data"]["response"], *envelope, "{body}");
}

#[test]
#[ignore = "requires an elevated Windows C: with a published MFT snapshot and a non-elevated desktop for evidence"]
fn live_stdio_runs_all_tools_during_c_volume_refreshes() {
    let baseline = tsa::job::open_latest("C:")
        .unwrap()
        .meta()
        .snapshot_id
        .clone();
    // Polling must not fill the user's bounded evidence journal.
    let mut client = Client::start(true, false);
    client.discover();
    client.list_tools();

    let start = Instant::now();
    let scan = client.call_ok("tsa_scan", json!({"volume":"C:", "backend":"mft"}));
    let elapsed = start.elapsed();
    eprintln!("tsa_scan non-waiting reply: {elapsed:?}");
    assert_eq!(scan["data"]["already_running"], false, "{scan}");
    let first = scan["data"]["scan_id"].as_str().unwrap();
    observe_publication(&mut client, &baseline, first);

    let full = cli_scan(true);
    let status = observe_publication(&mut client, first, &full);
    assert_eq!(status["data"]["chain_length"], 0, "{status}");
    eprintln!("CLI full refresh: {} ms", status["data"]["elapsed_ms"]);
    let incremental = cli_scan(false);
    let status = observe_publication(&mut client, &full, &incremental);
    let data = &status["data"];
    if let Some(reason) = data["incremental_fallback"].as_str() {
        assert_eq!(data["chain_length"], 0, "{status}");
        eprintln!(
            "CLI incremental request fell back after {} ms: {reason}",
            data["elapsed_ms"]
        );
    } else {
        assert_eq!(data["chain_length"], 1, "{status}");
        eprintln!("CLI incremental refresh: {} ms", data["elapsed_ms"]);
    }

    let snapshots = tsa::job::snapshots("C:").unwrap();
    assert!(snapshots.len() <= 4, "{snapshots:?}");
    assert_eq!(snapshots[0].id, incremental);
    assert_eq!(snapshots[1].id, full);

    let calls = [
        ("tsa_drives", json!({})),
        (
            "tsa_tree",
            json!({"path":"C:/", "depth":1, "min_size":104857600}),
        ),
        (
            "tsa_find",
            json!({"path":"C:/Windows", "name":"notepad.exe"}),
        ),
        ("tsa_types", json!({"path":"C:/Windows", "n":3})),
        ("tsa_explain", json!({"path":"C:/Windows"})),
        ("tsa_insights", json!({"path":"C:/", "only":"summary"})),
        ("tsa_placement", json!({"path":"C:/", "only":"summary"})),
        ("tsa_diff", json!({"path":"C:/", "from":"previous", "n":3})),
        ("tsa_help", json!({"topic":"fields"})),
    ];
    for (name, arguments) in calls {
        let start = Instant::now();
        let envelope = client.call_ok(name, arguments);
        if name == "tsa_drives" {
            let drives = envelope["data"]["items"].as_array().unwrap();
            assert!(drives
                .iter()
                .all(|row| row["letter"] != "E:" && row["letter"] != "D:"));
            assert!(drives.iter().any(|row| row["letter"] == "C:"));
        }
        eprintln!("{name}: {:?}", start.elapsed());
    }

    for (name, arguments) in [
        ("tsa_status", json!({"volume":"C:"})),
        ("tsa_top", json!({"path":"C:/", "n":5})),
    ] {
        let mut samples = Vec::new();
        for _ in 0..7 {
            let start = Instant::now();
            client.call_ok(name, arguments.clone());
            samples.push(start.elapsed());
        }
        samples.sort_unstable();
        eprintln!(
            "{name} warm samples: median {:?}, max {:?}",
            samples[3], samples[6]
        );
    }

    let mut evidence_client = Client::start(true, true);
    let top = evidence_client.call_ok("tsa_top", json!({"path":"C:/", "n":3}));
    let id = top["evidence_id"].as_str().unwrap();
    let recent = evidence_client.call_ok("tsa_journal", json!({"limit":3}));
    let items = recent["data"]["items"].as_array().unwrap();
    assert!(
        items.len() <= 3 && items.iter().any(|item| item["id"] == id),
        "{recent}"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&tsa::journal::get(id).unwrap().response).unwrap(),
        top
    );
    check_web_evidence(&top);
}

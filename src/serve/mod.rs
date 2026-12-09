//! `tsa serve`: 사람이 같은 근거를 브라우저로 확인하는 로컬 읽기 전용 서버. ui/ 의 정적 자산을 내장한다. (W1)
//! API 계약은 work/phase3-serve-ui.md.

mod evidence;
pub(crate) use evidence::excluded as journal_entry_excluded;
mod http;
#[cfg(windows)]
mod windows;

use self::http::{Reply, Request, Status as HttpStatus};
use crate::drives::volume_key;
use crate::{cli, drives, journal};
use serde_json::{json, Value};
use std::io::{self, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const MAX_CONNECTIONS: usize = 16;
const COMMANDS: &[&str] = &[
    "drives",
    "status",
    "top",
    "tree",
    "find",
    "types",
    "explain",
    "insights",
    "placement",
    "diff",
];

/// 서버를 띄우고 끝날 때까지 돈다. 종료 코드를 반환한다.
pub fn run(args: &[String]) -> i32 {
    let options = match Options::parse(args) {
        Ok(options) => options,
        Err(error) => return emit(2, Reply::bad(error).body),
    };
    #[cfg(windows)]
    let result = windows::serve(options);
    #[cfg(not(windows))]
    let result: io::Result<i32> = {
        let _ = options;
        Err(io::Error::other("The TSA server requires Windows."))
    };
    match result {
        Ok(code) => code,
        Err(error) => emit(
            1,
            Reply::error(
                HttpStatus::InternalServerError,
                "INTERNAL",
                &error.to_string(),
            )
            .body,
        ),
    }
}

#[derive(Debug)]
struct Options {
    port: u16,
    no_open: bool,
    exclude: Vec<String>,
    launch_id: Option<String>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, &'static str> {
        let mut options = Self {
            port: 0,
            no_open: false,
            exclude: Vec::new(),
            launch_id: None,
        };
        let mut saw_port = false;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let (name, inline) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(name, value)| (name, Some(value)));
            let mut value = || inline.or_else(|| args.next().map(String::as_str));
            match name {
                "--port" if !saw_port => {
                    options.port = value()
                        .and_then(|port| port.parse().ok())
                        .ok_or("--port requires a number from 0 to 65535.")?;
                    saw_port = true;
                }
                "--no-open" if inline.is_none() && !options.no_open => options.no_open = true,
                "--exclude" => {
                    let volume = value()
                        .and_then(volume_key)
                        .ok_or("--exclude requires a drive letter.")?;
                    let volume = format!("{volume}:");
                    if !options.exclude.contains(&volume) {
                        options.exclude.push(volume);
                    }
                }
                "--launch-id" if options.launch_id.is_none() => {
                    let id = value()
                        .filter(|id| {
                            id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
                        })
                        .ok_or("Invalid internal server launch ID.")?;
                    options.launch_id = Some(id.to_owned());
                }
                _ => return Err("Use tsa serve [--port PORT] [--no-open] [--exclude DRIVE]."),
            }
        }
        Ok(options)
    }
}

fn emit(exit_code: i32, mut bytes: Vec<u8>) -> i32 {
    bytes.push(b'\n');
    if io::stdout().lock().write_all(&bytes).is_ok() {
        exit_code
    } else {
        1
    }
}

fn bind(port: u16) -> io::Result<TcpListener> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port))
}

fn serve(listener: TcpListener, token: String, exclude: Vec<String>) -> io::Result<()> {
    let port = listener.local_addr()?.port();
    let config = Arc::new(Server {
        port,
        token,
        exclude,
    });
    let active = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        if active.fetch_add(1, Ordering::Relaxed) >= MAX_CONNECTIONS {
            active.fetch_sub(1, Ordering::Relaxed);
            continue;
        }
        let slot = Slot(Arc::clone(&active));
        let config = Arc::clone(&config);
        let _ = std::thread::Builder::new().spawn(move || {
            let _slot = slot;
            config.handle(&mut stream);
        });
    }
    Ok(())
}

struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct Server {
    port: u16,
    token: String,
    exclude: Vec<String>,
}

impl Server {
    fn handle(&self, stream: &mut TcpStream) {
        let response = http::read(stream)
            .and_then(|bytes| {
                let request = Request::parse(&bytes)?;
                request.authorize(self.port, &self.token)?;
                Ok(self.route(request.target))
            })
            .unwrap_or_else(|reply| reply);
        let _ = response.write(stream);
    }

    fn route(&self, target: &str) -> Reply {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let exclude = if path.starts_with("/api/") {
            match drives::effective_exclusions(&self.exclude) {
                Ok(exclude) => exclude,
                Err(error) => {
                    return Reply::error(HttpStatus::InternalServerError, "INTERNAL", &error)
                }
            }
        } else {
            Vec::new()
        };
        match path {
            "/" | "/index.html" => asset(
                "text/html; charset=utf-8",
                include_bytes!("../../ui/index.html"),
            ),
            "/style.css" => asset(
                "text/css; charset=utf-8",
                include_bytes!("../../ui/style.css"),
            ),
            "/app.js" => asset(
                "text/javascript; charset=utf-8",
                include_bytes!("../../ui/app.js"),
            ),
            "/api/run" => self.run_query(query, &exclude),
            "/api/journal" => self.list_journal(query, &exclude),
            _ => {
                if let Some(id) = path.strip_prefix("/api/evidence/") {
                    if query.is_empty() {
                        return self.evidence(id, &exclude);
                    }
                    return Reply::bad("Evidence requests have no query parameters.");
                }
                Reply::error(
                    HttpStatus::NotFound,
                    "NOT_FOUND",
                    "The requested route does not exist.",
                )
            }
        }
    }

    fn run_query(&self, query: &str, exclude: &[String]) -> Reply {
        let args: Result<Vec<_>, _> = pairs(query)
            .map(|pair| {
                let (key, value) = pair?;
                (key == "arg").then_some(value).ok_or(())
            })
            .collect();
        let Ok(args) = args else {
            return Reply::bad("Use repeated arg parameters for command arguments.");
        };
        if args.len() > 128
            || !args
                .first()
                .is_some_and(|first| COMMANDS.contains(&first.as_str()))
        {
            return Reply::bad("The API accepts only metadata queries.");
        }
        let (code, bytes) = cli::run_readonly(&args, exclude);
        let status = if code == 0 {
            HttpStatus::Ok
        } else {
            let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            match value["error"]["code"].as_str() {
                Some(
                    "BAD_ARGS" | "CURSOR_EXPIRED" | "STALE_CURSOR" | "CURSOR_STALE"
                    | "VOLUME_MISMATCH",
                ) => HttpStatus::BadRequest,
                Some(
                    "PATH_NOT_FOUND" | "VOLUME_NOT_FOUND" | "NO_SNAPSHOT" | "NO_BASELINE"
                    | "ITEM_NOT_FOUND",
                ) => HttpStatus::NotFound,
                Some("UNSTABLE_BASELINE") => HttpStatus::Conflict,
                Some("NOT_ELEVATED" | "VOLUME_EXCLUDED") => HttpStatus::Forbidden,
                _ => HttpStatus::InternalServerError,
            }
        };
        Reply::encoded(status, bytes)
    }

    fn list_journal(&self, query: &str, exclude: &[String]) -> Reply {
        let (mut after, mut limit) = (None, None);
        for pair in pairs(query) {
            match pair {
                Ok((key, id)) if key == "after" && after.is_none() && journal::valid_id(&id) => {
                    after = Some(id)
                }
                Ok((key, value)) if key == "limit" && limit.is_none() => {
                    limit = value
                        .parse::<usize>()
                        .ok()
                        .filter(|limit| (1..=500).contains(limit));
                    if limit.is_none() {
                        return Reply::bad("Journal limit must be between 1 and 500.");
                    }
                }
                _ => return Reply::bad("Use only after and limit for journal queries."),
            }
        }
        let limit = limit.unwrap_or(100);
        let entries = journal::list_matching(after.as_deref(), limit, |entry| {
            serde_json::from_str(&entry.response)
                .is_ok_and(|response| !evidence::excluded(entry, &response, exclude))
        });
        let entries: Vec<_> = entries.iter().map(evidence::summary).collect();
        Reply::ok(json!({"entries": entries}))
    }

    fn evidence(&self, id: &str, exclude: &[String]) -> Reply {
        if let Some(entry) = journal::get(id) {
            if let Ok(response) = serde_json::from_str(&entry.response) {
                if !evidence::excluded(&entry, &response, exclude) {
                    return Reply::ok(evidence::details(&entry, response, exclude));
                }
            }
        }
        Reply::error(
            HttpStatus::NotFound,
            "NOT_FOUND",
            "The evidence ID was not found.",
        )
    }
}

fn asset(content_type: &'static str, body: &[u8]) -> Reply {
    Reply {
        status: HttpStatus::Ok,
        content_type,
        body: body.to_vec(),
    }
}

fn pairs(query: &str) -> impl Iterator<Item = Result<(String, String), ()>> + '_ {
    query
        .split('&')
        .filter(move |_| !query.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').ok_or(())?;
            Ok((decode(key)?, decode(value)?))
        })
}

fn decode(text: &str) -> Result<String, ()> {
    let mut result = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        let byte = match byte {
            b'%' => {
                let high = char::from(bytes.next().ok_or(())?).to_digit(16).ok_or(())?;
                let low = char::from(bytes.next().ok_or(())?).to_digit(16).ok_or(())?;
                ((high << 4) | low) as u8
            }
            b'+' => b' ',
            byte => byte,
        };
        if byte.is_ascii_control() {
            return Err(());
        }
        result.push(byte);
    }
    String::from_utf8(result).map_err(|_| ())
}

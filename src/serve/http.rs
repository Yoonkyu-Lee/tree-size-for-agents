use serde_json::{json, Value};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

const MAX_REQUEST: usize = 16 * 1024;
const READ_LIMIT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub(super) struct Request<'a> {
    pub method: &'a str,
    pub target: &'a str,
    pub host: &'a str,
    pub origin: Option<&'a str>,
    pub authorization: Option<&'a str>,
    has_body: bool,
}

pub(super) fn read(stream: &mut TcpStream) -> Result<Vec<u8>, Reply> {
    let deadline = Instant::now() + READ_LIMIT;
    let mut bytes = Vec::new();
    let mut buffer = [0; 2048];
    while bytes.len() < MAX_REQUEST {
        let window = deadline.saturating_duration_since(Instant::now());
        if window.is_zero() || stream.set_read_timeout(Some(window)).is_err() {
            return Err(Reply::error(
                Status::RequestTimeout,
                "BAD_ARGS",
                "HTTP request timed out.",
            ));
        }
        let size = buffer.len().min(MAX_REQUEST - bytes.len());
        let size = match stream.read(&mut buffer[..size]) {
            Ok(0) => return Err(Reply::bad("Incomplete HTTP request.")),
            Ok(size) => size,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(Reply::error(
                    Status::RequestTimeout,
                    "BAD_ARGS",
                    "HTTP request timed out.",
                ));
            }
            Err(_) => return Err(Reply::bad("Unable to read HTTP request.")),
        };
        let previous = bytes.len();
        bytes.extend_from_slice(&buffer[..size]);
        if let Some(end) = bytes[previous.saturating_sub(3)..]
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
        {
            bytes.truncate(previous.saturating_sub(3) + end);
            return Ok(bytes);
        }
    }
    Err(Reply::error(
        Status::RequestHeaderFieldsTooLarge,
        "BAD_ARGS",
        "HTTP request headers are too large.",
    ))
}

impl<'a> Request<'a> {
    pub(super) fn parse(bytes: &'a [u8]) -> Result<Self, Reply> {
        if bytes
            .iter()
            .any(|&byte| byte >= 127 || (byte < 32 && !matches!(byte, b'\t' | b'\r' | b'\n')))
        {
            return Err(Reply::bad("HTTP request contains invalid bytes."));
        }
        let text =
            std::str::from_utf8(bytes).map_err(|_| Reply::bad("HTTP request must be ASCII."))?;
        let mut lines = text.split("\r\n");
        let mut first = lines.next().unwrap_or_default().split(' ');
        let (Some(method), Some(target), Some("HTTP/1.1" | "HTTP/1.0"), None) =
            (first.next(), first.next(), first.next(), first.next())
        else {
            return Err(Reply::bad("Invalid HTTP request line."));
        };
        if method.is_empty()
            || !method.bytes().all(token_character)
            || !target.starts_with('/')
            || target.starts_with("//")
            || target.contains('#')
            || target.bytes().any(|byte| byte.is_ascii_whitespace())
        {
            return Err(Reply::bad("Invalid HTTP request line."));
        }
        let (mut host, mut origin, mut authorization, mut content_length) =
            (None, None, None, None);
        let mut transfer_encoding = false;
        for line in lines {
            let (name, value) = line
                .split_once(':')
                .ok_or_else(|| Reply::bad("Invalid HTTP header."))?;
            if name.is_empty() || !name.bytes().all(token_character) || value.contains(['\r', '\n'])
            {
                return Err(Reply::bad("Invalid HTTP header."));
            }
            let value = value.trim_matches([' ', '\t']);
            let field = if name.eq_ignore_ascii_case("host") {
                &mut host
            } else if name.eq_ignore_ascii_case("origin") {
                &mut origin
            } else if name.eq_ignore_ascii_case("authorization") {
                &mut authorization
            } else if name.eq_ignore_ascii_case("content-length") {
                &mut content_length
            } else {
                transfer_encoding |= name.eq_ignore_ascii_case("transfer-encoding");
                continue;
            };
            if field.replace(value).is_some() {
                return Err(Reply::bad("Repeated HTTP header."));
            }
        }
        Ok(Self {
            method,
            target,
            host: host.unwrap_or_default(),
            origin,
            authorization,
            has_body: transfer_encoding || content_length.is_some_and(|length| length != "0"),
        })
    }

    pub(super) fn authorize(&self, port: u16, token: &str) -> Result<(), Reply> {
        if self.host != format!("127.0.0.1:{port}") && self.host != format!("localhost:{port}") {
            return Err(Reply::error(
                Status::Forbidden,
                "FORBIDDEN",
                "Host must match the loopback server.",
            ));
        }
        if self
            .origin
            .is_some_and(|origin| origin != format!("http://{}", self.host))
        {
            return Err(Reply::error(
                Status::Forbidden,
                "FORBIDDEN",
                "Origin must match the loopback server.",
            ));
        }
        if self.method != "GET" {
            return Err(Reply::error(
                Status::MethodNotAllowed,
                "METHOD_NOT_ALLOWED",
                "Only GET is supported.",
            ));
        }
        if self.has_body {
            return Err(Reply::bad("GET requests must not contain a body."));
        }
        if self.target.starts_with("/api/") {
            let candidate = self
                .authorization
                .and_then(|value| value.strip_prefix("Bearer "));
            if !candidate.is_some_and(|candidate| equal(candidate.as_bytes(), token.as_bytes())) {
                return Err(Reply::error(
                    Status::Unauthorized,
                    "UNAUTHORIZED",
                    "Supply the server's bearer token.",
                ));
            }
        }
        Ok(())
    }
}

fn token_character(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^`_|~".contains(&byte)
}

fn equal(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0;
    for (&left, &right) in left.iter().zip(right) {
        difference |= std::hint::black_box(left ^ right);
    }
    difference == 0
}

#[derive(Debug)]
pub(super) enum Status {
    Ok,
    BadRequest,
    Unauthorized,
    Forbidden,
    NotFound,
    MethodNotAllowed,
    RequestTimeout,
    Conflict,
    RequestHeaderFieldsTooLarge,
    InternalServerError,
}

impl Status {
    fn line(&self) -> &'static str {
        match self {
            Self::Ok => "200 OK",
            Self::BadRequest => "400 Bad Request",
            Self::Unauthorized => "401 Unauthorized",
            Self::Forbidden => "403 Forbidden",
            Self::NotFound => "404 Not Found",
            Self::MethodNotAllowed => "405 Method Not Allowed",
            Self::RequestTimeout => "408 Request Timeout",
            Self::Conflict => "409 Conflict",
            Self::RequestHeaderFieldsTooLarge => "431 Request Header Fields Too Large",
            Self::InternalServerError => "500 Internal Server Error",
        }
    }
}

#[derive(Debug)]
pub(super) struct Reply {
    pub status: Status,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

impl Reply {
    pub(super) fn json(status: Status, value: Value) -> Self {
        Self::encoded(status, value.to_string().into_bytes())
    }

    pub(super) fn encoded(status: Status, body: Vec<u8>) -> Self {
        Self {
            status,
            content_type: "application/json; charset=utf-8",
            body,
        }
    }

    pub(super) fn ok(data: Value) -> Self {
        Self::json(Status::Ok, json!({"ok": true, "data": data}))
    }

    pub(super) fn bad(message: &str) -> Self {
        Self::error(Status::BadRequest, "BAD_ARGS", message)
    }

    pub(super) fn error(status: Status, code: &str, message: &str) -> Self {
        Self::json(
            status,
            json!({
                "ok": false, "evidence_id": null,
                "error": {"code": code, "message": message, "hint": "Check the local server request."}
            }),
        )
    }

    pub(super) fn write(self, stream: &mut TcpStream) -> io::Result<()> {
        let status = self.status.line();
        let extra = match self.status {
            Status::Unauthorized => "WWW-Authenticate: Bearer\r\n",
            Status::MethodNotAllowed => "Allow: GET\r\n",
            _ => "",
        };
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nContent-Security-Policy: default-src 'self'\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n{extra}\r\n",
            self.content_type,
            self.body.len(),
        )?;
        stream.write_all(&self.body)
    }
}

#[test]
fn every_response_status_has_its_wire_status_code() {
    use Status::*;
    for (status, expected) in [
        (Ok, "200"),
        (BadRequest, "400"),
        (Unauthorized, "401"),
        (Forbidden, "403"),
        (NotFound, "404"),
        (MethodNotAllowed, "405"),
        (RequestTimeout, "408"),
        (Conflict, "409"),
        (RequestHeaderFieldsTooLarge, "431"),
        (InternalServerError, "500"),
    ] {
        assert_eq!(status.line().split_once(' ').unwrap().0, expected);
    }
}

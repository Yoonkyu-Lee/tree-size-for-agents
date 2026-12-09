#![cfg(windows)]

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn request(host: &str, method: &str, path: &str, headers: &str) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(host).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(stream, "{method} {path} HTTP/1.1\r\n{headers}\r\n").unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    let header_end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap();
    let header = std::str::from_utf8(&response[..header_end]).unwrap();
    let status = header.split(' ').nth(1).unwrap().parse().unwrap();
    assert!(header.contains("Content-Security-Policy: default-src 'self'"));
    assert!(header.contains("X-Content-Type-Options: nosniff"));
    assert!(header.contains("Cache-Control: no-store"));
    (
        status,
        header.to_owned(),
        response[header_end + 4..].to_vec(),
    )
}

#[test]
#[ignore = "requires a normal Windows token or a same-user non-elevated Explorer desktop"]
fn serve_accepts_only_authenticated_loopback_reads() {
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_tsa"))
            .args([
                "serve",
                "--port",
                "0",
                "--no-open",
                "--exclude",
                "E:",
                "--exclude",
                "D:",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut reader = BufReader::new(server.0.stdout.take().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let _ = tx.send(line);
    });
    let announcement = rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let value: Value = serde_json::from_str(&announcement).unwrap();
    assert_eq!(value["ok"], true, "{announcement}");
    let url = value["url"].as_str().unwrap();
    let (host, token) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once("/#")
        .unwrap();
    assert!(host.starts_with("127.0.0.1:"));
    let valid_host = format!("Host: {host}\r\n");
    let valid = format!("{valid_host}Authorization: Bearer {token}\r\n");
    let attacks = [
        (401, "GET", "/api/journal", valid_host.clone()),
        (
            401,
            "GET",
            "/api/journal",
            format!("{valid_host}Authorization: Bearer wrong\r\n"),
        ),
        (
            403,
            "GET",
            "/api/journal",
            "Host: invalid.example\r\n".to_owned(),
        ),
        (
            403,
            "GET",
            "/api/journal",
            format!("{valid}Origin: http://invalid.example\r\n"),
        ),
        (405, "POST", "/api/journal", valid.clone()),
        (404, "GET", "/api/evidence/ev-invalid", valid.clone()),
        (400, "GET", "/api/run?arg=scan&arg=C:", valid.clone()),
        (403, "GET", "/api/run?arg=status&arg=D:", valid.clone()),
    ];
    for (status, method, path, headers) in attacks {
        let (actual, _, body) = request(host, method, path, &headers);
        assert_eq!(actual, status, "{method} {path}");
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["ok"], false);
        assert!(body["error"]["code"].is_string());
    }
    assert_eq!(request(host, "GET", "/", &valid_host).0, 200);
    assert_eq!(request(host, "GET", "/app.js", &valid_host).0, 200);
    assert_eq!(request(host, "GET", "/style.css", &valid_host).0, 200);
    assert_eq!(
        request(host, "GET", "/api/run?arg=status&arg=C:", &valid).0,
        200
    );
    assert_eq!(request(host, "GET", "/api/journal?limit=1", &valid).0, 200);
    drop(server);
    for _ in 0..30 {
        if TcpStream::connect(host).is_err() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the socket remained open after the launcher exited");
}

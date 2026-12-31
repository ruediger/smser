//! Exit codes of the real binary, in every feature combination.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output};

const SEND: &[&str] = &["send", "-t", "+447700900123", "-m", "hi"];
/// Nothing listens here.
const NOWHERE: &str = "http://127.0.0.1:1";

fn smser(args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_smser"));
    for name in ["SMSER_MODEM_URL", "SMSER_REMOTE_URL", "SMSER_POLL_INTERVAL"] {
        command.env_remove(name);
    }
    command.args(args).output().unwrap()
}

fn remote(url: &str, args: &[&str]) -> (i32, String) {
    let output = smser(&[&["--remote-url", url], args].concat());
    let stdout = String::from_utf8(output.stdout).unwrap();
    (output.status.code().unwrap(), stdout)
}

/// Answers one request with this status and body, or hangs up without one.
fn server(reply: Option<(&str, &str)>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let reply = reply.map(|(status, body)| {
        let len = body.len();
        format!("HTTP/1.1 {status}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}")
    });
    std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        // A GET ends with an empty line, a POST with its JSON body.
        let mut request = Vec::new();
        let mut buffer = [0; 4096];
        while !(request.ends_with(b"}")
            || request.starts_with(b"GET") && request.ends_with(b"\r\n\r\n"))
        {
            let n = socket.read(&mut buffer).unwrap();
            assert_ne!(n, 0);
            request.extend_from_slice(&buffer[..n]);
        }
        if let Some(reply) = reply {
            socket.write_all(reply.as_bytes()).unwrap();
        }
    });
    url
}

#[test]
fn send_exit_codes() {
    let sent = r#"{"status": "success", "message": "sent"}"#;
    let unconfirmed = r#"{"status": "unconfirmed", "message": "unknown"}"#;
    for (reply, code) in [
        (Some(("200 OK", sent)), 0),
        (Some(("502 Bad Gateway", "modem failed")), 1),
        (Some(("200 OK", unconfirmed)), 3),
        (None, 3),
    ] {
        assert_eq!(remote(&server(reply), SEND).0, code, "{reply:?}");
    }
    assert_eq!(remote(NOWHERE, SEND).0, 1);
    assert_eq!(remote(NOWHERE, &[SEND, &["--dry-run"]].concat()).0, 0);
}

#[test]
fn receive_exit_codes() {
    let valid = r#"{"Smstat": 0, "Index": 1, "Phone": "+44", "Content": "hello", "Date": "",
        "Sca": "", "SaveType": 0, "Priority": 0, "SmsType": 1}"#;
    let list = |messages: &str| format!(r#"{{"status": "success", "messages": [{messages}]}}"#);

    let (code, stdout) = remote(&server(Some(("200 OK", &list("")))), &["receive"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("Received 0 SMS"), "{stdout}");
    let (code, stdout) = remote(&server(Some(("200 OK", &list(valid)))), &["receive"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("hello"), "{stdout}");

    // One bad message must not look like an empty inbox.
    let mixed = list(&format!(r#"{valid}, {{"Index": 2}}"#));
    for (status, body) in [
        ("200 OK", mixed.as_str()),
        ("200 OK", "{}"),
        ("200 OK", "not json"),
        ("500 Internal Server Error", "no modem"),
    ] {
        let (code, stdout) = remote(&server(Some((status, body))), &["receive"]);
        assert_eq!((code, stdout.as_str()), (1, ""), "{status} {body}");
    }
    assert_eq!(remote(NOWHERE, &["receive"]).0, 1);
}

#[test]
#[cfg(feature = "modem")]
fn modem_exit_codes() {
    let modem = |args: &[&str]| {
        let output = smser(&[&["--modem-url", NOWHERE], args].concat());
        output.status.code().unwrap()
    };
    assert_eq!(modem(SEND), 1);
    assert_eq!(modem(&[SEND, &["--dry-run"]].concat()), 0);
    assert_eq!(modem(&["receive"]), 1);
}

#[test]
#[cfg(feature = "server")]
fn configuration_exit_codes() {
    let from = ["serve", "--port", "0", "--balance-from", "1"];
    for flags in [
        &["--balance-pattern", "("][..],
        &["--balance-pattern", "no group"],
        &["--balance-pattern", "(.)", "--balance-interval-days", "0"],
        &[
            "--balance-pattern",
            "(.)",
            "--balance-request-to",
            "2",
            "--poll-interval",
            "0",
        ],
    ] {
        let output = smser(&[&from, flags].concat());
        assert_eq!(output.status.code(), Some(2), "{flags:?}");
    }
}

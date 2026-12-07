use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_fox-accounts-tool")
}

fn temp_dir(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "fox-accounts-tool-accounts-cli-test-{}-{name}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

fn credential_fixture(path: &PathBuf, expiry: &str) {
    let id_token = "x.eyJlbWFpbCI6IndvcmtAZXhhbXBsZS5jb20iLCJzdWIiOiJhYmMxMjMifQ.sig";
    let raw = format!(
        r#"{{"token":{{"access_token":"cli-old-access","token_type":"Bearer","refresh_token":"cli-refresh-token","expiry":"{expiry}"}},"auth_method":"consumer","id_token":"{id_token}"}}"#
    );
    fs::write(path, raw).unwrap();
}

fn run(args: &[&str]) -> Output {
    Command::new(bin())
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("cannot run {}: {e}", bin()))
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

struct MockCloud {
    base: String,
    requests: Arc<Mutex<Vec<(String, String, String)>>>,
    handle: JoinHandle<()>,
}

fn read_mock_request(stream: &mut TcpStream) -> (String, String, String) {
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let mut raw = Vec::new();
    let mut buf = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream.read(&mut buf).unwrap();
        assert!(n > 0, "mock request ended before headers");
        raw.extend_from_slice(&buf[..n]);
        assert!(raw.len() < 64 * 1024, "mock request headers too large");
    };
    let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap();
    let path = request_line.split_whitespace().nth(1).unwrap().to_string();
    let mut content_length = 0usize;
    let mut authorization = String::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("content-length") {
            content_length = value.trim().parse().unwrap();
        } else if name.eq_ignore_ascii_case("authorization") {
            authorization = value.trim().to_string();
        }
    }
    while raw.len() < header_end + content_length {
        let n = stream.read(&mut buf).unwrap();
        assert!(n > 0, "mock request ended before body");
        raw.extend_from_slice(&buf[..n]);
    }
    let body = String::from_utf8_lossy(&raw[header_end..header_end + content_length]).to_string();
    (path, authorization, body)
}

fn write_mock_response(stream: &mut TcpStream, body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream.write_all(response.as_bytes()).unwrap();
}

fn start_mock_cloud(expected_requests: usize) -> MockCloud {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let requests_thread = Arc::clone(&requests);
    let handle = std::thread::spawn(move || {
        for _ in 0..expected_requests {
            let (mut stream, _) = listener.accept().unwrap();
            let (path, authorization, body) = read_mock_request(&mut stream);
            requests_thread
                .lock()
                .unwrap()
                .push((path.clone(), authorization, body));
            let response = match path.as_str() {
                "/token" => {
                    r#"{"access_token":"cli-new-access","token_type":"Bearer","expires_in":3600}"#
                }
                "/v1internal:loadCodeAssist" => {
                    r#"{"cloudaicompanionProject":"cli-project","paidTier":{"id":"g1-pro-tier","name":"Pro"}}"#
                }
                "/v1internal:retrieveUserQuotaSummary" => {
                    r#"{"groups":[{"displayName":"Gemini Models","buckets":[{"bucketId":"gemini-5h","window":"5h","remainingFraction":0.37,"resetTime":"2026-01-01T01:00:00Z"},{"bucketId":"gemini-weekly","window":"weekly","remainingFraction":0.72,"resetTime":"2026-01-08T01:00:00Z"}]}]}"#
                }
                other => panic!("unexpected mock path: {other}"),
            };
            write_mock_response(&mut stream, response);
        }
    });
    MockCloud {
        base: format!("http://{addr}"),
        requests,
        handle,
    }
}

#[test]
fn cli_save_list_history_and_path() {
    let dir = temp_dir("basic");
    let store = dir.join("store");
    let fixture = dir.join("credential.json");
    credential_fixture(&fixture, "2099-01-01T00:00:00Z");
    let store_arg = store.to_string_lossy().to_string();
    let fixture_arg = fixture.to_string_lossy().to_string();

    let output = run(&[
        "--accounts-save",
        "work",
        "--credential",
        &fixture_arg,
        "--store",
        &store_arg,
    ]);
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("work@example.com"));
    assert!(!out.contains("cli-old-access"));
    assert!(!out.contains("cli-refresh-token"));

    let output = run(&["--accounts-list", "--store", &store_arg, "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let profiles: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(profiles[0]["name"], "work");
    assert_eq!(profiles[0]["email"], "work@example.com");
    assert_eq!(profiles[0]["credential_present"], true);
    assert!(!stdout(&output).contains("cli-refresh-token"));

    let output = run(&[
        "--accounts-history",
        "work",
        "--store",
        &store_arg,
        "--json",
    ]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        serde_json::from_str::<Value>(&stdout(&output)).unwrap(),
        serde_json::json!([])
    );

    let output = run(&["--accounts-path", "--store", &store_arg]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output).trim(), store_arg);

    let output = run(&[
        "--accounts-save",
        "other",
        "--credential",
        &fixture_arg,
        "--store",
        &store_arg,
    ]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("đã được lưu"));
}

#[test]
fn cli_refresh_end_to_end_uses_env_endpoints_without_leaking_tokens() {
    let dir = temp_dir("refresh");
    let store = dir.join("store");
    let fixture = dir.join("credential.json");
    credential_fixture(&fixture, "2000-01-01T00:00:00Z");
    let store_arg = store.to_string_lossy().to_string();
    let fixture_arg = fixture.to_string_lossy().to_string();
    let output = run(&[
        "--accounts-save",
        "work",
        "--credential",
        &fixture_arg,
        "--store",
        &store_arg,
    ]);
    assert!(output.status.success(), "{}", stderr(&output));

    let server = start_mock_cloud(3);
    let output = Command::new(bin())
        .args(["--accounts-refresh", "work", "--store", &store_arg])
        .env("FOX_AGY_TOKEN_URL", format!("{}/token", server.base))
        .env(
            "FOX_AGY_CLOUDCODE_BASE",
            format!("{}/v1internal", server.base),
        )
        .env("FOX_AGY_CLIENT_ID", "test-client")
        .env("FOX_AGY_CLIENT_SECRET", "test-secret")
        .output()
        .unwrap();
    server.handle.join().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("ok work <work@example.com> · token mới"));
    assert!(out.contains("Gemini 5h 37%"));
    assert!(!out.contains("cli-new-access"));
    assert!(!out.contains("cli-refresh-token"));

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1].1, "Bearer cli-new-access");
    drop(requests);

    let history = fs::read_to_string(store.join("history/work.jsonl")).unwrap();
    assert!(history.contains("cli-project"));
    assert!(!history.contains("cli-new-access"));
    assert!(!history.contains("cli-refresh-token"));
    let credential = fs::read_to_string(store.join("profiles/work.cred")).unwrap();
    assert!(credential.starts_with("fox-agy-encrypted:v1"));
    assert!(!credential.contains("cli-new-access"));
    assert!(!credential.contains("cli-refresh-token"));

    // A second list --refresh uses the unexpired access token, emits one JSON document,
    // and keeps the refreshed quota in the normal list shape.
    let server = start_mock_cloud(2);
    let output = Command::new(bin())
        .args([
            "--accounts-list",
            "--refresh",
            "--json",
            "--store",
            &store_arg,
        ])
        .env("FOX_AGY_TOKEN_URL", format!("{}/token", server.base))
        .env(
            "FOX_AGY_CLOUDCODE_BASE",
            format!("{}/v1internal", server.base),
        )
        .env("FOX_AGY_CLIENT_ID", "test-client")
        .env("FOX_AGY_CLIENT_SECRET", "test-secret")
        .output()
        .unwrap();
    server.handle.join().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let profiles: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(profiles[0]["name"], "work");
    assert_eq!(profiles[0]["quota"]["tier"], "Pro");
    assert!(!stdout(&output).contains("cli-new-access"));
}

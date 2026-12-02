//! `hedgesync mcp` over stdio, spoken to as an agent would, against the
//! HedgeDoc stand-in.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use hedgesync_testserver::TestServer;
use serde_json::{json, Value};

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<Value>,
    next_id: u64,
    /// Notifications seen while waiting for responses.
    notifications: Vec<Value>,
}

fn cookie_file() -> std::path::PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("hedgesync-mcp-test-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("cookies.json")
}

impl Mcp {
    fn start(args: &[&str], cookie: Option<&str>) -> Mcp {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_hedgesync"));
        cmd.arg("mcp")
            .args(args)
            .env("HEDGESYNC_COOKIE_FILE", cookie_file())
            .env_remove("HEDGEDOC_COOKIE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(c) = cookie {
            cmd.env("HEDGEDOC_COOKIE", c);
        }
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(|l| l.ok()) {
                let _ = tx.send(serde_json::from_str(&line).unwrap_or_else(|_| panic!("not JSON: {line}")));
            }
        });
        let mut mcp = Mcp { child, stdin, rx, next_id: 1, notifications: Vec::new() };
        let init = mcp.request(
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } }),
        );
        assert_eq!(init["result"]["serverInfo"]["name"], "hedgesync", "{init}");
        mcp.notify("notifications/initialized", json!({}));
        mcp
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let m =
                self.rx.recv_timeout(deadline - Instant::now()).unwrap_or_else(|_| panic!("no response to {method}"));
            if m["id"] == id {
                return m;
            }
            self.notifications.push(m);
        }
    }

    /// A tool's result: (text, structured content, is error).
    fn call(&mut self, tool: &str, args: Value) -> (String, Value, bool) {
        let r = self.request("tools/call", json!({ "name": tool, "arguments": args }));
        let result = &r["result"];
        assert!(result.is_object(), "{tool}: {r}");
        let text = result["content"][0]["text"].as_str().unwrap_or_default().to_owned();
        (text, result["structuredContent"].clone(), result["isError"] == true)
    }

    fn wait_notification(&mut self, method: &str) -> Value {
        if let Some(i) = self.notifications.iter().position(|n| n["method"] == method) {
            return self.notifications.remove(i);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let m = self.rx.recv_timeout(deadline - Instant::now()).unwrap_or_else(|_| panic!("no {method}"));
            if m["method"] == method {
                return m;
            }
            self.notifications.push(m);
        }
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn tools_read_edit_and_wait() {
    let server = TestServer::start();
    server.add_note("plan", "# Plan\n\n## Tasks\n- one\n\n## Notes\nhello\n");
    let url = format!("{}/plan", server.url());
    let mut mcp = Mcp::start(&[], None);

    let tools = mcp.request("tools/list", json!({}));
    let names: Vec<&str> =
        tools["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "list_notes",
            "search_notes",
            "read_note",
            "edit_note",
            "edit_section",
            "append_to_note",
            "write_note",
            "create_note",
            "wait_for_change"
        ]
    );

    let (text, structured, error) = mcp.call("read_note", json!({ "url": url }));
    assert!(!error, "{text}");
    assert!(text.contains("2│## Tasks") || text.contains("3│## Tasks"), "{text}");
    assert_eq!(structured["can_edit"], true);
    assert_eq!(structured["total_lines"], 8);

    let (text, _, error) = mcp.call("read_note", json!({ "url": url, "section": "Missing" }));
    assert!(error && text.contains("No section \"Missing\"") && text.contains("## Tasks"), "{text}");

    let (text, _, error) =
        mcp.call("edit_section", json!({ "url": url, "heading": "Tasks", "text": "- two", "mode": "append" }));
    assert!(!error, "{text}");
    assert_eq!(server.text("plan").unwrap(), "# Plan\n\n## Tasks\n- one\n- two\n\n## Notes\nhello\n");

    let (text, _, error) = mcp.call("edit_note", json!({ "url": url, "old_text": "hello", "new_text": "hi there" }));
    assert!(!error && text.starts_with("Replaced at line"), "{text}");
    let (text, _, error) = mcp.call("edit_note", json!({ "url": url, "old_text": "nowhere", "new_text": "x" }));
    assert!(error && text.contains("not found"), "{text}");

    // Someone else types; write_note refuses, wait_for_change reports it.
    server.edit("plan", &format!("{}@agent please\n", server.text("plan").unwrap()));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let r = mcp.request("resources/read", json!({ "uri": url }));
        if r["result"]["contents"][0]["text"].as_str().unwrap_or_default().contains("@agent") {
            break;
        }
        assert!(Instant::now() < deadline, "the session never saw the edit");
        std::thread::sleep(Duration::from_millis(20));
    }
    let (text, _, error) = mcp.call("write_note", json!({ "url": url, "content": "gone" }));
    assert!(error && text.contains("changed since you last read it"), "{text}");
    let (text, structured, error) = mcp
        .call("wait_for_change", json!({ "url": url, "until": "@agent", "settle_seconds": 0, "timeout_seconds": 5 }));
    assert!(!error, "{text}");
    assert_eq!(structured["changed"], true);
    assert!(structured["diff"].as_str().unwrap().contains("+@agent please"), "{structured}");
    let (text, structured, _) = mcp.call("wait_for_change", json!({ "url": url, "timeout_seconds": 0.3 }));
    assert_eq!(structured["changed"], false, "{text}");

    let (text, _, error) = mcp.call("append_to_note", json!({ "url": url, "text": "done" }));
    assert!(!error, "{text}");
    assert!(server.text("plan").unwrap().ends_with("@agent please\ndone"));

    let resource = mcp.request("resources/read", json!({ "uri": url }));
    assert!(resource["result"]["contents"][0]["text"].as_str().unwrap().ends_with("done"), "{resource}");
    let prompt = mcp.request("prompts/get", json!({ "name": "work_in_note", "arguments": { "url": url } }));
    assert!(prompt["result"]["messages"][0]["content"]["text"].as_str().unwrap().contains("until \"@agent\""));
}

#[test]
fn subscribed_notes_report_changes() {
    let server = TestServer::start();
    server.add_note("sub", "start");
    let url = format!("{}/sub", server.url());
    let mut mcp = Mcp::start(&[], None);
    let r = mcp.request("resources/subscribe", json!({ "uri": url }));
    assert!(r["result"].is_object(), "{r}");
    server.edit("sub", "start, changed");
    let n = mcp.wait_notification("notifications/resources/updated");
    assert_eq!(n["params"]["uri"], url);
}

#[test]
fn limited_servers() {
    let server = TestServer::start();
    server.sign_in("s1", "ann");
    server.add_note("a", "note a");
    server.add_note("b", "note b");
    let (a, b) = (format!("{}/a", server.url()), format!("{}/b", server.url()));
    let mut mcp = Mcp::start(&["--read-only", "--note", &a], Some("connect.sid=s1"));
    let tools = mcp.request("tools/list", json!({}));
    let names: Vec<&str> =
        tools["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["list_notes", "search_notes", "read_note", "wait_for_change"]);
    let (text, _, error) = mcp.call("read_note", json!({ "url": b }));
    assert!(error && text.contains("only gives access to"), "{text}");
    let (text, _, error) = mcp.call("read_note", json!({ "url": a }));
    assert!(!error, "{text}");
    // Reading put the note in the history; the list holds only allowed notes.
    let (text, structured, error) = mcp.call("list_notes", json!({}));
    assert!(!error, "{text}");
    assert_eq!(structured["notes"].as_array().unwrap().len(), 1, "{structured}");
    assert_eq!(structured["notes"][0]["url"], a);
    let (text, structured, error) = mcp.call("search_notes", json!({ "pattern": "NOTE" }));
    assert!(!error, "{text}");
    assert_eq!(structured["results"][0]["matches"][0]["text"], "note a");
}

/// `hedgesync mcp --http` on a free port; its endpoint URL.
struct HttpMcp {
    child: Child,
    url: String,
}

impl HttpMcp {
    fn start(args: &[&str]) -> HttpMcp {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hedgesync"))
            .args(["mcp", "--http", "127.0.0.1:0"])
            .args(args)
            .env("HEDGESYNC_COOKIE_FILE", cookie_file())
            .env_remove("HEDGEDOC_COOKIE")
            .env_remove("HEDGESYNC_MCP_TOKEN")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let url = loop {
            let line = lines.next().expect("the server printed its URL").unwrap();
            if let Some(rest) = line.strip_prefix("MCP server at ") {
                break rest.split(' ').next().unwrap().to_owned();
            }
        };
        std::thread::spawn(move || for _ in lines {});
        HttpMcp { child, url }
    }

    /// POST one JSON-RPC message; the status and the JSON reply (from JSON
    /// or the last SSE data line).
    fn post(&self, body: Value, headers: &[(&str, &str)]) -> (u16, Value) {
        let client = reqwest::blocking::Client::new();
        let mut req = client
            .post(&self.url)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-06-18")
            .body(body.to_string());
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let res = req.send().unwrap();
        let status = res.status().as_u16();
        let text = res.text().unwrap();
        let json = serde_json::from_str(&text).unwrap_or_else(|_| {
            text.lines()
                .rev()
                .filter_map(|l| l.strip_prefix("data:"))
                .find_map(|d| serde_json::from_str::<Value>(d.trim()).ok())
                .unwrap_or(Value::Null)
        });
        (status, json)
    }

    fn tool_names(&self, headers: &[(&str, &str)]) -> Vec<String> {
        let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } } });
        let (status, reply) = self.post(init, headers);
        assert_eq!(status, 200, "{reply}");
        let (status, reply) = self.post(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }), headers);
        assert_eq!(status, 200, "{reply}");
        reply["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_owned()).collect()
    }
}

impl Drop for HttpMcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn http_on_loopback_without_auth() {
    let mcp = HttpMcp::start(&[]);
    assert!(mcp.tool_names(&[]).contains(&"read_note".to_owned()));
    // A page that got the name rebound to 127.0.0.1 sends its own host.
    let (status, _) =
        mcp.post(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }), &[("host", "evil.example")]);
    assert!(status >= 400, "foreign host answered with {status}");
}

#[test]
fn http_with_a_token() {
    let mcp = HttpMcp::start(&["--token", "s3cret", "--read-only"]);
    let (status, reply) = mcp.post(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }), &[]);
    assert_eq!(status, 401, "{reply}");
    let (status, _) =
        mcp.post(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }), &[("authorization", "Bearer wrong")]);
    assert_eq!(status, 401);
    let names = mcp.tool_names(&[("authorization", "Bearer s3cret")]);
    assert_eq!(names, ["list_notes", "search_notes", "read_note", "wait_for_change"]);
}

#[test]
fn http_refuses_public_interfaces_without_auth() {
    let out = Command::new(env!("CARGO_BIN_EXE_hedgesync"))
        .args(["mcp", "--http", "0.0.0.0:0"])
        .env_remove("HEDGESYNC_MCP_TOKEN")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("without authentication"));
}

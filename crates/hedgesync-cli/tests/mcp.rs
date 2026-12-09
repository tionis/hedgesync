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
    /// The initialize (or discovery) result.
    init: Value,
    /// The 2026-07-28 request envelope, when the peer speaks that revision.
    meta: Option<Value>,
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
        Mcp::start_with(args, cookie, "2025-06-18")
    }

    fn spawn(args: &[&str], cookie: Option<&str>) -> Mcp {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_hedgesync"));
        cmd.arg("mcp")
            .args(args)
            .env("HEDGESYNC_CACHE_DIR", std::path::Path::new(&cookie_file()).with_file_name("cache"))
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
        Mcp { child, stdin, rx, next_id: 1, notifications: Vec::new(), init: Value::Null, meta: None }
    }

    fn start_with(args: &[&str], cookie: Option<&str>, version: &str) -> Mcp {
        let mut mcp = Mcp::spawn(args, cookie);
        let init = mcp.request(
            "initialize",
            json!({ "protocolVersion": version, "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } }),
        );
        assert_eq!(init["result"]["serverInfo"]["name"], "hedgesync", "{init}");
        mcp.init = init["result"].clone();
        mcp.notify("notifications/initialized", json!({}));
        mcp
    }

    /// A 2026-07-28 peer: discovery instead of `initialize`, and every
    /// request carries the revision and the client's capabilities in `_meta`.
    fn start_2026(args: &[&str]) -> Mcp {
        let mut mcp = Mcp::spawn(args, None);
        mcp.meta = Some(json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
        }));
        let init = mcp.request("server/discover", json!({}));
        assert_eq!(init["result"]["resultType"], "complete", "{init}");
        assert!(init["result"]["supportedVersions"].as_array().unwrap().iter().any(|v| v == "2026-07-28"), "{init}");
        assert_eq!(init["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"], "hedgesync", "{init}");
        mcp.init = init["result"].clone();
        mcp
    }

    fn send(&mut self, mut message: Value) {
        if let Some(meta) = &self.meta {
            let params = message["params"].as_object_mut().expect("requests carry params");
            let envelope = params.entry("_meta").or_insert_with(|| json!({}));
            let envelope = envelope.as_object_mut().expect("_meta is an object");
            for (key, value) in meta.as_object().unwrap() {
                envelope.insert(key.clone(), value.clone());
            }
        }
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
    // Huge settle_seconds must not panic Duration::from_secs_f64.
    let (text, structured, error) =
        mcp.call("wait_for_change", json!({ "url": url, "timeout_seconds": 0.05, "settle_seconds": 1e30 }));
    assert!(!error && structured["changed"] == false, "{text}");

    let (text, _, error) = mcp.call("append_to_note", json!({ "url": url, "text": "done" }));
    assert!(!error, "{text}");
    assert!(server.text("plan").unwrap().ends_with("@agent please\ndone"));

    let resource = mcp.request("resources/read", json!({ "uri": url }));
    assert!(resource["result"]["contents"][0]["text"].as_str().unwrap().ends_with("done"), "{resource}");
    let prompt = mcp.request("prompts/get", json!({ "name": "work_in_note", "arguments": { "url": url } }));
    assert!(prompt["result"]["messages"][0]["content"]["text"].as_str().unwrap().contains("until \"@agent\""));
}

#[test]
fn results_carry_result_type_for_2026_peers() {
    let server = TestServer::start();
    server.add_note("plan", "# Plan\n\nText.\n");
    let url = format!("{}/plan", server.url());
    let mut mcp = Mcp::start_2026(&["--server", server.url()]);

    let tools = mcp.request("tools/list", json!({}));
    assert_eq!(tools["result"]["resultType"], "complete", "{tools}");
    let call = mcp.request("tools/call", json!({ "name": "read_note", "arguments": { "url": url } }));
    assert_eq!(call["result"]["resultType"], "complete", "{call}");
    let resources = mcp.request("resources/list", json!({}));
    assert_eq!(resources["result"]["resultType"], "complete", "{resources}");
    let templates = mcp.request("resources/templates/list", json!({}));
    assert_eq!(templates["result"]["resultType"], "complete", "{templates}");
    let read = mcp.request("resources/read", json!({ "uri": url }));
    assert_eq!(read["result"]["resultType"], "complete", "{read}");
    let prompts = mcp.request("prompts/list", json!({}));
    assert_eq!(prompts["result"]["resultType"], "complete", "{prompts}");
    let prompt = mcp.request("prompts/get", json!({ "name": "work_in_note", "arguments": { "url": url } }));
    assert_eq!(prompt["result"]["resultType"], "complete", "{prompt}");

    // Peers on the older handshake keep the shape that predates the field.
    let mut legacy = Mcp::start(&["--server", server.url()], None);
    let tools = legacy.request("tools/list", json!({}));
    assert!(tools["result"].get("resultType").is_none(), "{tools}");
}

#[test]
fn channel_pushes_requests_and_replies_fill_them_in() {
    let server = TestServer::start();
    server.add_note("meet", "# Meeting\n\n@claude an old request\n");
    let url = format!("{}/meet", server.url());
    // Claude Code registers a channel only on a 2025 revision.
    let mut mcp = Mcp::start_with(&["--channel", &url, "--settle", "0.2"], None, "2026-07-28");
    assert_eq!(mcp.init["protocolVersion"], "2025-11-25", "{}", mcp.init);
    assert_eq!(mcp.init["capabilities"]["experimental"], json!({ "claude/channel": {} }));
    assert!(mcp.init["instructions"].as_str().unwrap().contains("<channel source=\"hedgesync\">"));
    let tools = mcp.request("tools/list", json!({}));
    assert!(tools["result"]["tools"].as_array().unwrap().iter().any(|t| t["name"] == "reply"));

    // Wait until the watcher has the note, or the edit counts as old.
    let deadline = Instant::now() + Duration::from_secs(10);
    while server.connections("meet") < 1 {
        assert!(Instant::now() < deadline, "the channel never opened the note");
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(300));
    server.edit("meet", "# Meeting\n\n@claude an old request\n\nWhat is due, @claude?\n\nNext item.");
    let event = mcp.wait_notification("notifications/claude/channel");
    let params = &event["params"];
    assert_eq!(params["meta"]["note"], url);
    assert_eq!(params["meta"]["request_id"], "r1");
    assert!(params["content"].as_str().unwrap().starts_with("What is due, @claude?\n\n"), "{event}");
    // Claimed in the note while the agent works.
    assert!(server.text("meet").unwrap().contains("What is due, @claude?\n\n> **claude:** <!-- hedgesync:"));

    let (text, _, error) = mcp.call("reply", json!({ "request_id": "r7", "text": "x" }));
    assert!(error && text.contains("Waiting: r1."), "{text}");
    let (text, _, error) = mcp.call("reply", json!({ "request_id": "r1", "text": "_Looking it up…_", "final": false }));
    assert!(!error, "{text}");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !server.text("meet").unwrap().contains("> **claude:** <!-- hedgesync:")
        || !server.text("meet").unwrap().contains("_Looking it up…_")
    {
        assert!(Instant::now() < deadline, "interim reply not shown: {:?}", server.text("meet"));
        std::thread::sleep(Duration::from_millis(50));
    }
    // Edited while the agent works: the session hears of it.
    let now = server.text("meet").unwrap();
    server.edit("meet", &now.replace("What is due, @claude?", "What is due, @claude? And by whom?"));
    let event = mcp.wait_notification("notifications/claude/channel");
    let content = event["params"]["content"].as_str().unwrap();
    assert!(content.starts_with("What is due, @claude? And by whom?\n\n(Request r1 "), "{event}");
    assert!(content.contains("was edited"), "{event}");
    let (text, _, error) = mcp.call("reply", json!({ "request_id": "r1", "text": "The report, by Friday." }));
    assert!(!error, "{text}");
    let deadline = Instant::now() + Duration::from_secs(10);
    let want = "# Meeting\n\n@claude an old request\n\nWhat is due, @claude? And by whom?\n\n> **claude:** The report, by Friday.\n\nNext item.";
    while server.text("meet").unwrap() != want {
        assert!(Instant::now() < deadline, "reply not written: {:?}", server.text("meet"));
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn channel_options_are_checked() {
    let out = Command::new(env!("CARGO_BIN_EXE_hedgesync"))
        .args(["mcp", "--channel", "https://md.example.com/abc", "--read-only"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--channel needs the edit tools"));
    let out = Command::new(env!("CARGO_BIN_EXE_hedgesync")).args(["mcp", "--allow", "alice"]).output().unwrap();
    assert!(!out.status.success());
    // Unset plugin options arrive empty: no channel.
    let mut mcp = Mcp::start(&["--channel", "", "--allow", "", "--name", ""], None);
    assert!(mcp.init["capabilities"]["experimental"].is_null(), "{}", mcp.init);
    let tools = mcp.request("tools/list", json!({}));
    assert!(!tools["result"]["tools"].as_array().unwrap().iter().any(|t| t["name"] == "reply"));
}

/// The Claude Code plugin's server arguments, with its options filled in.
fn plugin_args(values: &[(&str, &str)]) -> Vec<String> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugin/.claude-plugin/plugin.json");
    let plugin: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let mut options = plugin["userConfig"].as_object().unwrap().clone();
    for c in plugin["channels"].as_array().unwrap() {
        assert!(plugin["mcpServers"][c["server"].as_str().unwrap()].is_object(), "channel names a server");
        options.extend(c["userConfig"].as_object().unwrap().clone());
    }
    let args = plugin["mcpServers"]["hedgesync"]["args"].as_array().unwrap();
    assert_eq!(args[0], "mcp");
    args[1..]
        .iter()
        .map(|a| {
            let mut a = a.as_str().unwrap().to_owned();
            for (key, option) in &options {
                let value = values.iter().find(|(k, _)| k == key).map(|(_, v)| v.to_string());
                let value = value.unwrap_or_else(|| option["default"].as_str().unwrap().to_owned());
                a = a.replace(&format!("${{user_config.{key}}}"), &value);
            }
            assert!(!a.contains("${"), "unknown option in {a}");
            a
        })
        .collect()
}

#[test]
fn plugin_arguments_start_the_server() {
    let args = plugin_args(&[]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mcp = Mcp::start(&args, None);
    assert!(mcp.init["capabilities"]["experimental"].is_null());

    let server = TestServer::start();
    server.add_note("p", "x");
    let url = format!("{}/p", server.url());
    let args = plugin_args(&[
        ("channel_note", &url),
        ("channel_allow", "Alice"),
        ("channel_questions", "yes"),
        ("channel_hold", "20"),
        ("channel_via", "main session"),
    ]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mcp = Mcp::start(&args, None);
    assert_eq!(mcp.init["capabilities"]["experimental"], json!({ "claude/channel": {} }));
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
fn subscriptions_listen_accepts_non_canonical_uri_on_2026() {
    let server = TestServer::start();
    server.add_note("sub", "start");
    let raw_uri = format!("{}/sub?edit", server.url());
    let mut mcp = Mcp::start_2026(&[]);
    let id = mcp.next_id;
    mcp.next_id += 1;
    mcp.send(json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "subscriptions/listen",
        "params": { "notifications": { "resourceSubscriptions": [raw_uri] } }
    }));
    let ack = mcp.wait_notification("notifications/subscriptions/acknowledged");
    assert_eq!(ack["params"]["notifications"]["resourceSubscriptions"], json!([raw_uri]), "{ack}");
    // Wait until listen() has finished opening and pinning the note (it shows up in resources/list once open).
    let canonical = format!("{}/sub", server.url());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let list = mcp.request("resources/list", json!({}));
        if list["result"]["resources"].as_array().is_some_and(|a| a.iter().any(|r| r["uri"] == canonical)) {
            break;
        }
        assert!(Instant::now() < deadline, "listen never opened the note: {list}");
        std::thread::sleep(Duration::from_millis(20));
    }
    server.edit("sub", "start, changed");
    let n = mcp.wait_notification("notifications/resources/updated");
    assert_eq!(n["params"]["uri"], raw_uri, "{n}");
    mcp.notify("notifications/cancelled", json!({ "requestId": id }));
}

#[test]
fn resources_list_includes_allowed_notes_without_login() {
    let server = TestServer::start();
    server.add_note("a", "note a");
    let a = format!("{}/a", server.url());
    let mut mcp = Mcp::start(&["--note", &a], None);
    let res = mcp.request("resources/list", json!({}));
    let uris: Vec<&str> =
        res["result"]["resources"].as_array().unwrap().iter().map(|r| r["uri"].as_str().unwrap()).collect();
    assert_eq!(uris, [a.as_str()]);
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

#[test]
fn search_sees_changes_through_the_cache() {
    let server = TestServer::start();
    server.sign_in("s1", "ann");
    server.add_note("a", "first draft");
    let a = format!("{}/a", server.url());
    let mut mcp = Mcp::start(&["--server", server.url()], Some("connect.sid=s1"));
    // Reading puts the note into the history.
    assert!(!mcp.call("read_note", json!({ "url": a })).2);
    let (text, structured, _) = mcp.call("search_notes", json!({ "pattern": "draft" }));
    assert_eq!(structured["results"][0]["matches"][0]["text"], "first draft", "{text}");
    // The second search downloads only what changed, and sees the change.
    server.edit("a", "second draft");
    let (text, structured, _) = mcp.call("search_notes", json!({ "pattern": "draft" }));
    assert_eq!(structured["results"][0]["matches"][0]["text"], "second draft", "{text}");
    let (_, structured, _) = mcp.call("search_notes", json!({ "pattern": "second" }));
    assert_eq!(structured["results"].as_array().unwrap().len(), 1);

    // Ranked by words.
    server.add_note("b", "# Drafts\nmore drafting");
    assert!(!mcp.call("read_note", json!({ "url": format!("{}/b", server.url()) })).2);
    let (text, structured, error) = mcp.call("search_notes", json!({ "query": "draft*" }));
    assert!(!error, "{text}");
    assert_eq!(structured["found"], 2, "{structured}");
    assert!(structured["results"][0]["url"].as_str().unwrap().ends_with("/b"), "the title match first: {structured}");
    assert!(text.contains("**drafting**"), "{text}");
    let (text, structured, _) = mcp.call("search_notes", json!({ "query": "second draft" }));
    assert_eq!(structured["found"], 1, "{text}");
    let (text, _, _) = mcp.call("search_notes", json!({ "query": "nowhere" }));
    assert!(text.contains("No note in 2 matches"), "{text}");
    let (text, _, error) = mcp.call("search_notes", json!({ "query": "x", "pattern": "y" }));
    assert!(error && text.contains("not both"), "{text}");
    let (text, _, error) = mcp.call("search_notes", json!({}));
    assert!(error && text.contains("Give pattern"), "{text}");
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
            .env("HEDGESYNC_CACHE_DIR", std::path::Path::new(&cookie_file()).with_file_name("cache"))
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
            .body(body.to_string());
        if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("mcp-protocol-version")) {
            req = req.header("mcp-protocol-version", "2025-06-18");
        }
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
    // subscriptions/listen is rejected cleanly over stateless HTTP instead of hanging.
    let (status, reply) = mcp.post(
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "subscriptions/listen",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                },
                "notifications": { "resourceSubscriptions": ["https://md.example.com/a"] },
            },
        }),
        &[("mcp-protocol-version", "2026-07-28"), ("mcp-method", "subscriptions/listen")],
    );
    assert_eq!(status, 404, "{reply}");
    assert_eq!(reply["error"]["code"], -32601, "{reply}");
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

/// A person's website with an IndieAuth server that signs anyone in as it.
fn fake_indieauth_site() -> String {
    use axum::extract::{Query, State};
    use axum::response::{Html, IntoResponse, Redirect};
    use axum::routing::get;
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let site = format!("http://{}/", std_listener.local_addr().unwrap());
    let me = site.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            let app = axum::Router::new()
                .route(
                    "/",
                    get(|| async {
                        Html(r#"<html><head><link rel="authorization_endpoint" href="/auth"></head></html>"#)
                    }),
                )
                .route(
                    "/auth",
                    get(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                        // Signed in: back to the client with a code.
                        Redirect::to(&format!("{}?code=c0de&state={}", q["redirect_uri"], q["state"])).into_response()
                    })
                    .post(|State(me): State<String>, body: String| async move {
                        assert!(body.contains("code=c0de") && body.contains("code_verifier="), "{body}");
                        axum::Json(json!({ "me": me }))
                    }),
                )
                .with_state(me);
            let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });
    site
}

#[test]
fn http_with_oauth_and_indieauth() {
    let site = fake_indieauth_site();
    let mcp = HttpMcp::start(&["--owner", &site, "--tools", "read,edit"]);
    let base = mcp.url.trim_end_matches("/mcp").to_owned();
    let client = reqwest::blocking::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
    let query = |location: &str, key: &str| -> Option<String> {
        url::Url::parse(location).unwrap().query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.into_owned())
    };

    // Without a token: 401, pointing at the resource metadata.
    let (status, _) = mcp.post(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }), &[]);
    assert_eq!(status, 401);
    let meta: Value = client
        .get(format!("{base}/.well-known/oauth-protected-resource/mcp"))
        .send()
        .unwrap()
        .text()
        .unwrap()
        .parse::<Value>()
        .unwrap();
    assert_eq!(meta["resource"], mcp.url);
    let server_meta: Value = client
        .get(format!("{base}/.well-known/oauth-authorization-server"))
        .send()
        .unwrap()
        .text()
        .unwrap()
        .parse::<Value>()
        .unwrap();
    assert_eq!(server_meta["scopes_supported"], json!(["read", "edit"]));

    // Register, then authorize with PKCE, asking for read only.
    let reg: Value = client
        .post(format!("{base}/oauth/register"))
        .header("content-type", "application/json")
        .body(json!({ "redirect_uris": ["http://127.0.0.1/cb"], "client_name": "Test agent" }).to_string())
        .send()
        .unwrap()
        .text()
        .unwrap()
        .parse()
        .unwrap();
    let client_id = reg["client_id"].as_str().unwrap().to_owned();
    let verifier = "a-long-enough-code-verifier-for-this-test-0123456789";
    use base64::Engine;
    use sha2::Digest;
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier));
    let redirect_uri = "http://127.0.0.1:4567/cb";
    let consent_res = client
        .get(format!("{base}/oauth/authorize"))
        .query(&[
            ("response_type", "code"),
            ("client_id", &client_id),
            ("redirect_uri", redirect_uri),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("state", "st"),
            ("scope", "read"),
        ])
        .send()
        .unwrap();
    let csrf_cookie = consent_res
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .expect("consent page sets csrf cookie")
        .to_owned();
    let consent = consent_res.text().unwrap();
    assert!(consent.contains("Allow Test agent"), "{consent}");
    let request = consent.split("name=\"request\" value=\"").nth(1).unwrap().split('"').next().unwrap().to_owned();

    // Cross-site POST without the cookie (or with a foreign Origin) is rejected.
    let csrf_fail = client
        .post(format!("{base}/oauth/authorize"))
        .form(&[("request", request.as_str()), ("decision", "allow"), ("me", site.as_str())])
        .send()
        .unwrap();
    assert_eq!(csrf_fail.status(), 400);
    let origin_fail = client
        .post(format!("{base}/oauth/authorize"))
        .header("cookie", &csrf_cookie)
        .header("origin", "https://evil.example")
        .form(&[("request", request.as_str()), ("decision", "allow"), ("me", site.as_str())])
        .send()
        .unwrap();
    assert_eq!(origin_fail.status(), 400);

    // Allow, signing in with the website: off to its IndieAuth server and back.
    let res = client
        .post(format!("{base}/oauth/authorize"))
        .header("cookie", &csrf_cookie)
        .form(&[("request", request.as_str()), ("decision", "allow"), ("me", site.as_str())])
        .send()
        .unwrap();
    assert_eq!(res.status(), 302, "{}", res.text().unwrap());
    let to_indieauth = res.headers()["location"].to_str().unwrap().to_owned();
    assert!(to_indieauth.starts_with(&format!("{site}auth?")), "{to_indieauth}");
    let res = client.get(&to_indieauth).send().unwrap();
    let to_callback = res.headers()["location"].to_str().unwrap().to_owned();
    let res = client.get(&to_callback).header("cookie", &csrf_cookie).send().unwrap();
    assert_eq!(res.status(), 302);
    let to_client = res.headers()["location"].to_str().unwrap().to_owned();
    assert!(to_client.starts_with(redirect_uri), "{to_client}");
    assert_eq!(query(&to_client, "state").as_deref(), Some("st"));
    let code = query(&to_client, "code").unwrap_or_else(|| panic!("no code: {to_client}"));

    // The code for tokens: a wrong verifier fails, the right one works once.
    let exchange = |verifier: &str| -> (u16, Value) {
        let res = client
            .post(format!("{base}/oauth/token"))
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code.as_str()),
                ("client_id", client_id.as_str()),
                ("redirect_uri", redirect_uri),
                ("code_verifier", verifier),
            ])
            .send()
            .unwrap();
        (res.status().as_u16(), res.text().unwrap().parse().unwrap())
    };
    let (status, tokens) = exchange(verifier);
    assert_eq!(status, 200, "{tokens}");
    assert_eq!(tokens["scope"], "read");
    let (status, _) = exchange(verifier);
    assert_eq!(status, 400, "codes are single use");

    // The token's scope limits the tools, capabilities, instructions, and templates.
    let bearer = format!("Bearer {}", tokens["access_token"].as_str().unwrap());
    let auth = [("authorization", bearer.as_str())];
    let (status, init) = mcp.post(
        json!({ "jsonrpc": "2.0", "id": 10, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } } }),
        &auth,
    );
    assert_eq!(status, 200, "{init}");
    assert!(
        init["result"]["capabilities"]["prompts"].is_null(),
        "read-only token should not advertise prompts: {init}"
    );
    assert!(init["result"]["instructions"].as_str().unwrap().contains("Read-only"), "{init}");
    let (status, disc) = mcp.post(
        json!({ "jsonrpc": "2.0", "id": 11, "method": "server/discover", "params": { "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
        } } }),
        &[
            ("authorization", bearer.as_str()),
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-method", "server/discover"),
        ],
    );
    assert_eq!(status, 200, "{disc}");
    assert!(
        disc["result"]["_meta"]["io.modelcontextprotocol/serverCapabilities"]["prompts"].is_null(),
        "read-only discover should not advertise prompts: {disc}"
    );
    let names = mcp.tool_names(&auth);
    assert_eq!(names, ["list_notes", "search_notes", "read_note", "wait_for_change"]);

    // Refresh tokens rotate.
    let refresh = |token: &str| {
        let res = client
            .post(format!("{base}/oauth/token"))
            .form(&[("grant_type", "refresh_token"), ("refresh_token", token), ("client_id", client_id.as_str())])
            .send()
            .unwrap();
        (res.status().as_u16(), res.text().unwrap().parse::<Value>().unwrap())
    };
    let old = tokens["refresh_token"].as_str().unwrap();
    let (status, fresh) = refresh(old);
    assert_eq!(status, 200, "{fresh}");
    assert_eq!(refresh(old).0, 400, "a used refresh token is gone");
    let bearer = format!("Bearer {}", fresh["access_token"].as_str().unwrap());
    assert_eq!(mcp.tool_names(&[("authorization", bearer.as_str())]).len(), 4);
}

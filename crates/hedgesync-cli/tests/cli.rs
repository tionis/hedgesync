//! The CLI against the in-process HedgeDoc stand-in.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use hedgesync_testserver::{NoteSpec, TestServer};
use serde_json::Value;

struct Run {
    out: Output,
}

impl Run {
    fn ok(self) -> Self {
        assert!(self.out.status.success(), "failed: {}\nstderr: {}", self.stdout(), self.stderr());
        self
    }
    fn fails(self) -> Self {
        assert!(!self.out.status.success(), "should fail: {}", self.stdout());
        self
    }
    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.out.stdout).into_owned()
    }
    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.out.stderr).into_owned()
    }
    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout()).unwrap_or_else(|e| panic!("not JSON ({e}): {}", self.stdout()))
    }
}

/// An empty cookie store per test, so nothing from the real one leaks in.
fn cookie_file() -> PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("hedgesync-cli-test-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("cookies.json")
}

fn hedgesync(args: &[&str], stdin: Option<&str>) -> Run {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hedgesync"));
    cmd.args(args)
        .env("HEDGESYNC_COOKIE_FILE", cookie_file())
        .env_remove("HEDGEDOC_COOKIE")
        .env_remove("HEDGEDOC_HEADERS")
        .env("NO_COLOR", "1")
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    if let Some(input) = stdin {
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    }
    Run { out: child.wait_with_output().unwrap() }
}

fn url(server: &TestServer, note: &str) -> String {
    format!("{}/{note}", server.url())
}

#[test]
fn get_prints_the_live_text() {
    let server = TestServer::start();
    server.add_note("n", "# Hi\nthere\n");
    let run = hedgesync(&["get", &url(&server, "n"), "-q"], None).ok();
    assert_eq!(run.stdout(), "# Hi\nthere\n");
    let json = hedgesync(&["get", &url(&server, "n"), "--json"], None).ok().json();
    assert_eq!(json["success"], true);
    assert_eq!(json["content"], "# Hi\nthere\n");
}

#[test]
fn set_append_prepend() {
    let server = TestServer::start();
    server.add_note("n", "middle\n");
    let u = url(&server, "n");
    hedgesync(&["append", &u, "end", "line"], None).ok();
    assert_eq!(server.text("n").unwrap(), "middle\nend line");
    hedgesync(&["prepend", &u, "-f", "/dev/stdin"], Some("start😀\n")).ok();
    assert_eq!(server.text("n").unwrap(), "start😀\nmiddle\nend line");
    let json = hedgesync(&["set", &u, "--json"], Some("new text")).ok().json();
    assert_eq!(json["changed"], true);
    assert_eq!(server.text("n").unwrap(), "new text");
    let json = hedgesync(&["set", &u, "--json", "new text"], None).ok().json();
    assert_eq!(json["changed"], false);
}

#[test]
fn edits_without_permission_fail_with_a_hint() {
    let server = TestServer::start();
    server.add(&NoteSpec { alias: Some("n"), text: "x", permission: "editable", owner: Some("u1") });
    let run = hedgesync(&["append", &url(&server, "n"), "y"], None).fails();
    assert!(run.stderr().contains("No edit permission"), "{}", run.stderr());
    assert!(run.stderr().contains("hedgesync login"), "{}", run.stderr());
    let json = hedgesync(&["append", &url(&server, "n"), "y", "--json"], None).fails().json();
    assert_eq!(json["success"], false);
    assert_eq!(json["kind"], "forbidden");
    assert_eq!(json["permission"], "editable");
    // With the owner's cookie it works.
    hedgesync(&["append", &url(&server, "n"), "y", "-c", "connect.sid=good"], None).ok();
    assert_eq!(server.text("n").unwrap(), "xy");
}

#[test]
fn info_shows_metadata() {
    let server = TestServer::start();
    server.add(&NoteSpec { alias: Some("n"), text: "# Title\nbody\n", permission: "locked", owner: Some("u1") });
    let json = hedgesync(&["info", &url(&server, "n"), "--json"], None).ok().json();
    assert_eq!(json["permission"], "locked");
    assert_eq!(json["canEdit"], false);
    assert_eq!(json["lines"], 2);
    let run = hedgesync(&["info", &url(&server, "n"), "-q"], None).ok();
    assert!(run.stdout().contains("Permission: locked (read-only for you)"), "{}", run.stdout());
}

#[test]
fn download_publish_and_me() {
    let server = TestServer::start();
    server.add_note("n", "saved\n");
    let run = hedgesync(&["download", &url(&server, "n")], None).ok();
    assert_eq!(run.stdout(), "saved\n");
    let run = hedgesync(&["publish", &url(&server, "n")], None).ok();
    assert_eq!(run.stdout().trim(), format!("{}/s/n", server.url()));

    let run = hedgesync(&["me", server.url()], None).fails();
    assert!(run.stderr().contains("needs a session cookie"), "{}", run.stderr());
    let json = hedgesync(&["me", server.url(), "--json"], None).fails().json();
    assert_eq!(json["success"], false);
    let json = hedgesync(&["me", server.url(), "--json", "-c", "connect.sid=good"], None).ok().json();
    assert_eq!(json["id"], "u1");
}

#[test]
fn missing_notes_and_bad_urls() {
    let server = TestServer::start();
    let json = hedgesync(&["download", &url(&server, "nope"), "--json"], None).fails().json();
    assert_eq!(json["kind"], "not_found");
    let run = hedgesync(&["get", "ftp://x/y"], None).fails();
    assert!(run.stderr().contains("Expected a note URL"), "{}", run.stderr());
}

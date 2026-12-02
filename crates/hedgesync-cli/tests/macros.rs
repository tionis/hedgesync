//! `hedgesync macro` against the HedgeDoc stand-in.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hedgesync_testserver::TestServer;

fn cookie_env(cmd: &mut Command, tag: &str) {
    let dir = std::env::temp_dir().join(format!("hedgesync-macro-test-{}-{tag}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    cmd.env("HEDGESYNC_CACHE_DIR", std::path::Path::new(&dir.join("cookies.json")).with_file_name("cache"))
        .env("HEDGESYNC_COOKIE_FILE", dir.join("cookies.json"))
        .env_remove("HEDGEDOC_COOKIE");
}

fn once(url: &str, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hedgesync"));
    cmd.arg("macro").arg(url).args(args);
    cookie_env(&mut cmd, "once");
    cmd.output().unwrap()
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ok() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct Watching {
    child: Child,
    log: Arc<Mutex<Vec<String>>>,
}

impl Drop for Watching {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn watch(url: &str, args: &[&str]) -> Watching {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hedgesync"));
    cmd.arg("macro").arg(url).arg("--watch").args(args).stdin(Stdio::null()).stderr(Stdio::piped());
    cookie_env(&mut cmd, "watch");
    let mut child = cmd.spawn().unwrap();
    let stderr = child.stderr.take().unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let lines = log.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(|l| l.ok()) {
            eprintln!("{line}");
            lines.lock().unwrap().push(line);
        }
    });
    let w = Watching { child, log };
    wait_for("the macros to watch", || w.log.lock().unwrap().iter().any(|l| l.contains("Watching for changes")));
    w
}

// The commands are POSIX shell; on Windows they go to cmd.
#[cfg(unix)]
#[test]
fn expands_once() {
    let server = TestServer::start();
    server.add_note("n", "a ::sig:: b TODO todo ::up hello:: ::BEGIN:sort::\nc\na\nb\n::END:sort:: ::fail::");
    let url = format!("{}/n", server.url());
    let out = once(
        &url,
        &[
            "--json",
            "--text",
            "::sig::=— me",
            "--regex",
            "/todo/gi=[$&]",
            "--exec",
            r"/::up (\w+)::/:printf %s {1} | tr a-z A-Z",
            "--exec",
            "/::fail::/:exit 3",
            "--block",
            "sort:sort",
        ],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(server.text("n").unwrap(), "a — me b [TODO] [todo] HELLO a\nb\nc\n ::fail::");
    let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let names: Vec<&str> = result["results"].as_array().unwrap().iter().map(|r| r["macro"].as_str().unwrap()).collect();
    assert_eq!(names, ["::sig::", "todo", r"exec:::up (\w+)::", "block:sort"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("failed (exit 3)"));
}

// The commands are POSIX shell; on Windows they go to cmd.
#[cfg(unix)]
#[test]
fn note_content_never_becomes_shell_code() {
    let server = TestServer::start();
    server.add_note("n", "::echo $(echo pwned); echo 'x'::");
    let url = format!("{}/n", server.url());
    let out = once(&url, &["--exec", "/::echo (.+)::/:echo {1}"]);
    assert!(out.status.success());
    assert_eq!(server.text("n").unwrap(), "$(echo pwned); echo 'x'");
}

// The commands are POSIX shell; on Windows they go to cmd.
#[cfg(unix)]
#[test]
fn watch_expands_what_others_type_and_streams() {
    let server = TestServer::start();
    server.add_note("w", "::date:: left alone\n");
    let url = format!("{}/w", server.url());
    let _w = watch(&url, &["--built-in", "--exec", r"/::count (\d)::/:seq {1}", "--stream", "--track-state"]);
    server.edit("w", "::date:: left alone\nts ::ts::\n::count 3::\nend");
    wait_for("the expansion", || {
        let t = server.text("w").unwrap();
        t.contains("::count 3::✓\n1\n2\n3\n") && !t.contains("::ts::")
    });
    let t = server.text("w").unwrap();
    // Untouched triggers stay; the stream went below the marked trigger.
    assert!(t.starts_with("::date:: left alone\nts 1"), "{t}");
    assert!(t.ends_with("::count 3::✓\n1\n2\n3\n\nend"), "{t:?}");
}

#[test]
fn allow_user_ignores_edits_by_others() {
    let server = TestServer::start();
    server.add_note("u", "start");
    let url = format!("{}/u", server.url());
    let w = watch(&url, &["--text", "::x::=y", "--allow-user", "someone"]);
    server.edit("u", "start ::x::");
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(server.text("u").unwrap(), "start ::x::");
    drop(w);
}

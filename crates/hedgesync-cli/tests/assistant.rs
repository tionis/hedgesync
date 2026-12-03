//! `hedgesync assistant` against the HedgeDoc stand-in, with a shell
//! command as the agent.

// The agents are POSIX shell commands; on Windows they go to cmd.
#![cfg(unix)]

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hedgesync_testserver::TestServer;

struct Running {
    child: Child,
    log: Arc<Mutex<Vec<String>>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Running {
    fn logged(&self, part: &str) -> bool {
        self.log.lock().unwrap().iter().any(|l| l.contains(part))
    }
}

fn start(url: &str, args: &[&str]) -> Running {
    let dir = std::env::temp_dir().join(format!("hedgesync-assistant-test-{}-{}", std::process::id(), args.len()));
    std::fs::create_dir_all(&dir).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_hedgesync"))
        .arg("assistant")
        .arg(url)
        .args(["--settle", "0.2", "--hold", "0.5"])
        .args(args)
        .env("HEDGESYNC_CACHE_DIR", std::path::Path::new(&dir.join("cookies.json")).with_file_name("cache"))
        .env("HEDGESYNC_COOKIE_FILE", dir.join("cookies.json"))
        .env_remove("HEDGEDOC_COOKIE")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut child = child;
    let stderr = child.stderr.take().unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let lines = log.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(|l| l.ok()) {
            eprintln!("{line}");
            lines.lock().unwrap().push(line);
        }
    });
    let running = Running { child, log };
    // Edits before the note has loaded would count as existing requests.
    wait_for("the assistant to listen", || running.logged("Listening for"));
    running
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ok() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn answers_new_requests_below_them() {
    let server = TestServer::start();
    server.add_note("n", "# Notes\n\n@ai an old question\n");
    let url = format!("{}/n", server.url());
    let agent = r#"grep -q 'The request' && printf 'Hello from %s\n\nsecond line' "$HEDGESYNC_ASSISTANT_NAME""#;
    let assistant = start(&url, &["--agent", agent]);

    server.edit("n", "# Notes\n\n@ai an old question\n\nWhat now, @ai?\n\nThe end.");
    wait_for("the answer", || {
        let t = server.text("n").unwrap();
        t.contains("> **ai:** Hello from ai\n>\n> second line") && !t.contains("hedgesync:")
    });
    let text = server.text("n").unwrap();
    assert_eq!(
        text,
        "# Notes\n\n@ai an old question\n\nWhat now, @ai?\n\n> **ai:** Hello from ai\n>\n> second line\n\nThe end."
    );
    wait_for("the log", || assistant.logged("answered"));
    assert!(assistant.logged("asked \"What now, @ai?\""));
}

#[test]
fn allow_ignores_others_and_failures_are_written() {
    let server = TestServer::start();
    server.add_note("a", "start");
    let url = format!("{}/a", server.url());
    // The stand-in's edits have no user, so --allow refuses them.
    let assistant = start(&url, &["--agent", "cat", "--allow", "alice"]);
    server.edit("a", "start\n\n@ai please");
    wait_for("the refusal", || assistant.logged("not in --allow"));
    assert_eq!(server.text("a").unwrap(), "start\n\n@ai please");

    server.add_note("b", "start");
    let url = format!("{}/b", server.url());
    let _failing = start(&url, &["--agent", "echo oops >&2; exit 2", "--name", "bot"]);
    server.edit("b", "start\n\n@bot please");
    wait_for("the error", || server.text("b").unwrap().contains("> **bot:** ⚠ The agent"));
    assert!(server.text("b").unwrap().contains("exit code 2: oops"));
}

#[test]
fn questions_with_instructions_and_context() {
    let server = TestServer::start();
    server.add_note("q", "# Meeting\n\nAn old question?\n");
    let url = format!("{}/q", server.url());
    let dir = std::env::temp_dir().join(format!("hedgesync-assistant-context-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (rules, plan) = (dir.join("rules.md"), dir.join("plan.md"));
    std::fs::write(&rules, "Answer in German.").unwrap();
    std::fs::write(&plan, "The deadline is Friday.").unwrap();
    // The agent answers with what it was given, minus the note.
    let agent = r#"grep -c -e 'Answer in German.' -e 'The deadline is Friday.' -e 'path=".*plan.md"' | tr -d '\n'"#;
    let _assistant = start(
        &url,
        &[
            "--agent",
            agent,
            "--questions",
            "--instructions",
            rules.to_str().unwrap(),
            "--context",
            plan.to_str().unwrap(),
        ],
    );
    server.edit("q", "# Meeting\n\nAn old question?\n\n## When?\n\nWhen is the deadline?\n\nNo question.");
    wait_for("the answer", || server.text("q").unwrap().contains("> **ai:** 3"));
    assert_eq!(
        server.text("q").unwrap(),
        "# Meeting\n\nAn old question?\n\n## When?\n\nWhen is the deadline?\n\n> **ai:** 3\n\nNo question."
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_edited_request_is_asked_again_and_a_deleted_one_dropped() {
    let server = TestServer::start();
    server.add_note("e", "start");
    let url = format!("{}/e", server.url());
    let agent = r#"sleep 1.5; printf 'got: %s' "$HEDGESYNC_REQUEST""#;
    let assistant = start(&url, &["--agent", agent]);
    server.edit("e", "start\n\n@ai what is 1+1?");
    wait_for("the claim", || server.text("e").unwrap().contains("> **ai:** <!-- hedgesync:"));
    let now = server.text("e").unwrap();
    server.edit("e", &now.replace("what is 1+1?", "what is 2+2?"));
    wait_for("the answer", || server.text("e").unwrap().contains("> **ai:** got:"));
    assert_eq!(server.text("e").unwrap(), "start\n\n@ai what is 2+2?\n\n> **ai:** got: @ai what is 2+2?\n");
    assert!(assistant.logged("updated"));

    server.edit("e", "start\n\n@ai what is 2+2?\n\n> **ai:** got: @ai what is 2+2?\n\n@ai and 3+3?");
    wait_for("the second claim", || server.text("e").unwrap().contains("3+3?\n\n> **ai:** <!-- hedgesync:"));
    let now = server.text("e").unwrap();
    server.edit("e", &now.replace("\n\n@ai and 3+3?", ""));
    wait_for("the withdrawal", || assistant.logged("withdrawn"));
    std::thread::sleep(Duration::from_millis(2000));
    assert_eq!(server.text("e").unwrap(), "start\n\n@ai what is 2+2?\n\n> **ai:** got: @ai what is 2+2?\n");
}

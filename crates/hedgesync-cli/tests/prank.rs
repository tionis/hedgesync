//! `hedgesync prank` against the HedgeDoc stand-in.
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

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ok() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn start(url: &str, args: &[&str], ready: &str) -> Running {
    let dir = std::env::temp_dir().join(format!("hedgesync-prank-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_hedgesync"))
        .args(["prank", url])
        .args(args)
        .env("HEDGESYNC_CACHE_DIR", std::path::Path::new(&dir.join("cookies.json")).with_file_name("cache"))
        .env("HEDGESYNC_COOKIE_FILE", dir.join("cookies.json"))
        .env_remove("HEDGEDOC_COOKIE")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let lines = log.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(|l| l.ok()) {
            eprintln!("{line}");
            lines.lock().unwrap().push(line);
        }
    });
    let r = Running { child, log };
    wait_for("the prank to start", || r.logged(ready));
    r
}

#[test]
fn stutters_and_spares() {
    let server = TestServer::start();
    server.add_note("s", "x\n");
    let url = format!("{}/s", server.url());
    let prank = start(&url, &["--stutter", "100"], "Pranking");
    server.edit("s", "x\nab");
    wait_for("the stutter", || server.text("s").unwrap() == "x\naabb");
    // A paste is left alone.
    server.edit("s", "x\naabb this is pasted text");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(server.text("s").unwrap(), "x\naabb this is pasted text");
    assert!(prank.logged("stutter"));
    drop(prank);

    // --only: people it cannot identify are spared.
    let prank = start(&url, &["--stutter", "100", "--only", "^bob$"], "Pranking");
    server.edit("s", "x\nz");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(server.text("s").unwrap(), "x\nz");
    drop(prank);
}

#[test]
fn rules_rewrite_paragraphs() {
    let server = TestServer::start();
    server.add_note("r", "# Notes\n\nkeep this\n");
    let url = format!("{}/r", server.url());
    let prank = start(
        &url,
        &["--rule", "Pirate speak", "--agent", "cat >/dev/null; echo Arr, matey", "--settle", "0.2"],
        "Rules enforced by",
    );
    server.edit("r", "# Notes\n\nkeep this\n\nhello there\n");
    wait_for("the rewrite", || server.text("r").unwrap() == "# Notes\n\nkeep this\n\nArr, matey\n");
    wait_for("the log", || prank.logged("rewrote"));
}

#[test]
fn needs_a_prank() {
    let out =
        Command::new(env!("CARGO_BIN_EXE_hedgesync")).args(["prank", "https://md.example.com/x"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("No prank chosen"));
    let out = Command::new(env!("CARGO_BIN_EXE_hedgesync"))
        .args(["prank", "https://md.example.com/x", "--stutter", "lots"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("--stutter must be a percentage"));
}

#[test]
fn ghost_types_and_erases() {
    let server = TestServer::start();
    server.add_note("g", "first line\n");
    let url = format!("{}/g", server.url());
    let prank = start(&url, &["--ghost", "1.5", "--ghost-message", "boo"], "Pranking");
    server.edit("g", "first line\nsecond");
    wait_for("the remark", || server.text("g").unwrap().contains("boo"));
    wait_for("the erasing", || prank.logged("typed and erased \"boo\""));
    // Gone again, line break included (until the next appearance).
    wait_for("the note as before", || server.text("g").unwrap() == "first line\nsecond");
}

#[test]
fn bombs_explode() {
    let server = TestServer::start();
    server.add_note("b", "aaaa aaaa\n");
    let url = format!("{}/b", server.url());
    let prank = start(&url, &["--bombs", "100", "--fuse", "1", "--blast", "2"], "Pranking");
    server.edit("b", "aaaa aaaa\nbbbb bbbb");
    wait_for("the bomb", || prank.logged("planted, 1s fuse"));
    wait_for("the explosion", || server.text("b").unwrap().contains('💥'));
    assert!(server.text("b").unwrap().contains(['▓', '▒', '░']));
    assert!(prank.logged("exploded"));
}

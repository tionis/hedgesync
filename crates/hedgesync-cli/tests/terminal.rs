//! `hedgesync terminal` against the HedgeDoc stand-in.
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

fn start(url: &str, args: &[&str]) -> Running {
    let dir = std::env::temp_dir().join(format!("hedgesync-terminal-test-{}-{}", std::process::id(), args.len()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_hedgesync"))
        .args(["terminal", url, "--shell", "sh"])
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
    wait_for("the terminal", || r.logged("Terminal running"));
    r
}

/// Types `input` at the prompt, as someone pressing Enter.
fn type_command(server: &TestServer, note: &str, input: &str) {
    let text = server.text(note).unwrap();
    let at = text.rfind("$ \n```").expect("an empty prompt");
    server.edit(note, &format!("{}$ {input}\n\n{}", &text[..at], &text[at + 3..]));
}

#[test]
fn runs_commands_in_one_shell() {
    let server = TestServer::start();
    server.add_note("t", "notes\n");
    let url = format!("{}/t", server.url());
    let term = start(&url, &["--anyone"]);
    wait_for("the block", || server.text("t").unwrap() == "notes\n\n```terminal\n$ \n```\n");

    type_command(&server, "t", "cd /; echo hi; pwd");
    wait_for("the output", || server.text("t").unwrap().contains("$ cd /; echo hi; pwd\nhi\n/\n$ \n```"));
    type_command(&server, "t", "pwd; printf '\\033[1mbold\\033[0m\\n'; false");
    wait_for("the failure", || {
        server.text("t").unwrap().contains("$ pwd; printf '\\033[1mbold\\033[0m\\n'; false\n/\nbold\n[exit 1]\n$ \n```")
    });
    assert!(term.logged("exit 1"));

    // Ctrl+C closes the block.
    Command::new("kill").args(["-INT", &term.child.id().to_string()]).status().unwrap();
    wait_for("the close", || server.text("t").unwrap().ends_with("[terminal closed]\n```\n"));
}

#[test]
fn refuses_input_from_others_and_times_out() {
    let server = TestServer::start();
    server.add_note("r", "```terminal\n$ \n```\n");
    let url = format!("{}/r", server.url());
    let term = start(&url, &["-u", "someone-else", "--timeout", "0.5"]);
    type_command(&server, "r", "echo nope");
    wait_for("the refusal", || {
        server
            .text("r")
            .unwrap()
            .contains("$ echo nope\n[refused: edited by anonymous, who may not run commands here]\n$ \n```")
    });
    assert!(term.logged("refused"));
    drop(term);

    let term = start(&url, &["--anyone", "--timeout", "0.5"]);
    type_command(&server, "r", "sleep 30");
    wait_for("the timeout", || {
        server.text("r").unwrap().contains("$ sleep 30\n[timed out after 0.5s; started a new shell]\n$ \n```")
    });
    type_command(&server, "r", "echo again");
    wait_for("the new shell", || server.text("r").unwrap().contains("$ echo again\nagain\n$ \n```"));
    drop(term);
}

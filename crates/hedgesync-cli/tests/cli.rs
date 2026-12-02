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
    hedgesync_with(args, stdin, &cookie_file(), &[])
}

fn hedgesync_with(args: &[&str], stdin: Option<&str>, cookies: &std::path::Path, env: &[(&str, &str)]) -> Run {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hedgesync"));
    cmd.args(args)
        .env_remove("HEDGEDOC_PASSWORD")
        .env("HEDGESYNC_COOKIE_FILE", cookies)
        .env_remove("HEDGEDOC_COOKIE")
        .env_remove("HEDGEDOC_HEADERS")
        .env("NO_COLOR", "1")
        .envs(env.iter().copied())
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
    assert_eq!(server.text("n").unwrap(), "x\ny");
}

#[test]
fn info_shows_metadata() {
    let server = TestServer::start();
    server.add(&NoteSpec { alias: Some("n"), text: "# Title\nbody\n", permission: "locked", owner: Some("u1") });
    let json = hedgesync(&["info", &url(&server, "n"), "--json"], None).ok().json();
    assert_eq!(json["permission"], "locked");
    assert_eq!(json["canEdit"], false);
    assert_eq!(json["lines"], 3);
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

#[test]
fn insert_replace_and_line() {
    let server = TestServer::start();
    server.add_note("n", "a😀c\nTodo: one, todo: two\n");
    let u = url(&server, "n");
    hedgesync(&["insert", &u, "3", "b"], None).ok();
    assert_eq!(server.text("n").unwrap(), "a😀bc\nTodo: one, todo: two\n");
    let run = hedgesync(&["insert", &u, "2", "x"], None).fails();
    assert!(run.stderr().contains("inside a character"), "{}", run.stderr());
    let run = hedgesync(&["insert", &u, "999", "x"], None).fails();
    assert!(run.stderr().contains("past the end"), "{}", run.stderr());

    let json = hedgesync(&["replace", &u, "todo", "$&!", "--all", "--flags", "i", "--json"], None).ok().json();
    assert_eq!(json["count"], 2);
    assert_eq!(server.text("n").unwrap(), "a😀bc\n$&!: one, $&!: two\n");
    hedgesync(&["replace", &u, r"(\w+), \$&!: (\w+)", "$2, $1", "--regex"], None).ok();
    assert_eq!(server.text("n").unwrap(), "a😀bc\n$&!: two, one\n");
    let json = hedgesync(&["replace", &u, "absent", "x", "--json"], None).ok().json();
    assert_eq!((json["count"].clone(), json["changed"].clone()), (0.into(), false.into()));

    let run = hedgesync(&["line", &u, "1", "-q"], None).ok();
    assert_eq!(run.stdout(), "$&!: two, one");
    hedgesync(&["line", &u, "0", "first", "line"], None).ok();
    assert_eq!(server.text("n").unwrap(), "first line\n$&!: two, one\n");
    let run = hedgesync(&["line", &u, "7"], None).fails();
    assert!(run.stderr().contains("The note has 3 lines"), "{}", run.stderr());
}

#[test]
fn users_lists_the_others() {
    let server = TestServer::start();
    server.add_note("n", "x");
    let json = hedgesync(&["users", &url(&server, "n"), "--json"], None).ok().json();
    assert_eq!(json["count"], 0);
    let mut config = hedgesync_core::blocking::ClientConfig::new(server.url());
    config.cookie = Some("connect.sid=good".into());
    let _other = hedgesync_core::blocking::Client::new(config).unwrap().open("n").unwrap();
    let json = hedgesync(&["users", &url(&server, "n"), "--json"], None).ok().json();
    assert_eq!(json["count"], 1);
    assert_eq!(json["users"][0]["signedIn"], true);
}

#[test]
fn authors_and_authorship() {
    let server = TestServer::start();
    server.add_note("n", "abcdefghij");
    server.set_authorship(
        "n",
        serde_json::json!({ "u1": { "name": "Ann", "color": "#f00" } }),
        serde_json::json!([["u1", 0, 6, 1000, 2000], [null, 6, 10, 3000, 4000]]),
    );
    let json = hedgesync(&["authors", &url(&server, "n"), "--json"], None).ok().json();
    assert_eq!(json["authors"][0]["name"], "Ann");
    assert_eq!(json["authors"][0]["percentage"], 60.0);
    assert_eq!(json["authors"][1]["name"], "Anonymous");
    assert_eq!(json["authors"][0]["lastEdit"], "1970-01-01T00:00:02Z");
    let json = hedgesync(&["get", &url(&server, "n"), "--authors", "--json"], None).ok().json();
    assert_eq!(json["authorship"][1]["text"], "ghij");
    assert_eq!(json["authorship"][0]["author"], "Ann");
    let run = hedgesync(&["get", &url(&server, "n"), "--authors"], None).ok();
    assert_eq!(run.stdout(), "abcdefghij");
    assert!(run.stderr().contains("█ Ann"), "{}", run.stderr());
}

#[test]
fn meta_reads_and_edits_front_matter() {
    let server = TestServer::start();
    server.add_note("n", "# Body\n");
    let u = url(&server, "n");
    hedgesync(&["meta", &u, "tags", "a, b", "c"], None).ok();
    assert_eq!(server.text("n").unwrap(), "---\ntags: [a, b, c]\n---\n# Body\n");
    hedgesync(&["meta", &u, "--add-tag", "d", "--remove-tag", "a"], None).ok();
    hedgesync(&["meta", &u, "description", "Notes: weekly"], None).ok();
    let json = hedgesync(&["meta", &u, "--json"], None).ok().json();
    assert_eq!(json["settings"]["tags"], serde_json::json!(["b", "c", "d"]));
    assert_eq!(json["settings"]["description"], "Notes: weekly");
    let run = hedgesync(&["meta", &u, "description", "-q"], None).ok();
    assert_eq!(run.stdout(), "Notes: weekly\n");
    let run = hedgesync(&["meta", &u, "lang"], None).fails();
    assert!(run.stderr().contains("Its settings: tags, description"), "{}", run.stderr());
    hedgesync(&["meta", &u, "--unset", "tags", "--unset", "description"], None).ok();
    assert_eq!(server.text("n").unwrap(), "# Body\n");
}

#[test]
fn permission_and_delete_need_the_owner() {
    let server = TestServer::start();
    server.sign_in("other", "u2");
    server.add(&NoteSpec { alias: Some("n"), text: "x", permission: "editable", owner: Some("u1") });
    let u = url(&server, "n");
    let run = hedgesync(&["permission", &u, "-q"], None).ok();
    assert!(run.stdout().starts_with("editable"), "{}", run.stdout());
    let run = hedgesync(&["permission", &u, "nope"], None).fails();
    assert!(run.stderr().contains("One of: freely"), "{}", run.stderr());
    let run = hedgesync(&["permission", &u, "locked", "-c", "connect.sid=other"], None).fails();
    assert!(run.stderr().contains("Only the note's owner"), "{}", run.stderr());
    let json = hedgesync(&["permission", &u, "LOCKED", "-c", "connect.sid=good", "--json"], None).ok().json();
    assert_eq!(json["changed"], true);
    assert_eq!(server.permission("n"), "locked");

    let run = hedgesync(&["delete", &u, "-c", "connect.sid=good"], None).fails();
    assert!(run.stderr().contains("Pass --yes"), "{}", run.stderr());
    hedgesync(&["get", &u, "-c", "connect.sid=good"], None).ok();
    assert_eq!(server.history("u1").len(), 1, "opening the note put it into the history");
    let json = hedgesync(&["delete", &u, "-y", "-c", "connect.sid=good", "--json"], None).ok().json();
    assert_eq!(json["removedFromHistory"], true);
    assert_eq!(server.note_count(), 0);
    assert!(server.history("u1").is_empty());
}

#[test]
fn login_save_refresh_logout() {
    let server = TestServer::start();
    server.add_account("me@example.com", "secret", "u7");
    let store = cookie_file();
    let s = server.url();
    let run =
        hedgesync_with(&["login", s, "-u", "me@example.com", "--password-stdin"], Some("wrong\n"), &store, &[]).fails();
    assert!(run.stderr().contains("Invalid email or password"), "{}", run.stderr());
    let run = hedgesync_with(&["login", s, "-u", "x", "-p", "secret"], None, &store, &[]).fails();
    assert!(run.stderr().contains("not accepted as arguments"), "{}", run.stderr());
    let run = hedgesync_with(&["login", "oidc", s], None, &store, &[]).fails();
    assert!(run.stderr().contains("--from-browser"), "{}", run.stderr());

    // Without --save the cookie goes to stdout.
    let run =
        hedgesync_with(&["login", s, "-u", "me@example.com"], None, &store, &[("HEDGEDOC_PASSWORD", "secret")]).ok();
    let cookie = run.stdout().trim().to_owned();
    assert!(server.is_signed_in(cookie.trim_start_matches("connect.sid=")), "{cookie}");

    let json = hedgesync_with(
        &["login", "email", s, "-u", "me@example.com", "--password-stdin", "--save", "--json"],
        Some("secret\n"),
        &store,
        &[],
    )
    .ok()
    .json();
    assert_eq!(json["user"]["id"], "u7");
    assert_eq!(json["saved"], true);
    // Later commands use the saved cookie.
    let json = hedgesync_with(&["me", s, "--json"], None, &store, &[]).ok().json();
    assert_eq!(json["id"], "u7");

    let json = hedgesync_with(&["sessions", "--json"], None, &store, &[]).ok().json();
    assert_eq!(json["sessions"][0]["status"], "ok");
    assert_eq!(json["sessions"][0]["source"]["method"], "email");
    assert!(json["sessions"][0].get("cookie").is_none(), "no cookies in the listing");
    let json = hedgesync_with(&["sessions", "refresh", "--json"], None, &store, &[]).ok().json();
    assert_eq!(json["results"][0]["result"], "alive");

    let json = hedgesync_with(&["logout", s, "--json"], None, &store, &[]).ok().json();
    assert_eq!((json["endedOnServer"].clone(), json["removed"].clone()), (true.into(), true.into()));
    let run = hedgesync_with(&["me", s], None, &store, &[]).fails();
    assert!(run.stderr().contains("needs a session cookie"), "{}", run.stderr());
}

#[test]
fn refresh_reports_expired_sessions() {
    let server = TestServer::start();
    server.add_account("me", "pw", "u7");
    let store = cookie_file();
    let s = server.url();
    hedgesync_with(&["login", "ldap", s, "-u", "me", "--save"], None, &store, &[("HEDGEDOC_PASSWORD", "pw")]).ok();
    // Ending the session elsewhere (with an explicit cookie leaves the store alone).
    let cookie = serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(&store).unwrap()).unwrap()
        ["servers"][s]["cookie"]
        .as_str()
        .unwrap()
        .to_owned();
    let json = hedgesync_with(&["logout", s, "-c", &cookie, "--json"], None, &store, &[]).ok().json();
    assert_eq!(json["removed"], false);
    let run = hedgesync_with(&["sessions", "refresh", "--json"], None, &store, &[]).fails();
    assert_eq!(run.json()["results"][0]["result"], "expired");
    assert_eq!(run.json()["results"][0]["detail"], "log in again");
}

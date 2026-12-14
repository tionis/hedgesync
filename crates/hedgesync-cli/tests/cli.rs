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
        .env("HEDGESYNC_CACHE_DIR", std::path::Path::new(&cookies).with_file_name("cache"))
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
    let file = cookie_file().with_file_name("prepend.txt");
    std::fs::write(&file, "start😀\n").unwrap();
    hedgesync(&["prepend", &u, "-f", file.to_str().unwrap()], None).ok();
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
    let no_nl = std::env::temp_dir().join(format!("hedgesync-line-no-nl-{}.txt", std::process::id()));
    std::fs::write(&no_nl, "from file without newline").unwrap();
    hedgesync(&["line", &u, "0", "-f", no_nl.to_str().unwrap()], None).ok();
    let _ = std::fs::remove_file(&no_nl);
    assert_eq!(server.text("n").unwrap(), "from file without newline\n$&!: two, one\n");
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

#[test]
fn create_list_search_and_history() {
    let server = TestServer::start_with(hedgesync_testserver::Config { free_url: true, ..Default::default() });
    let s = server.url();
    fn with<'a>(args: &[&'a str]) -> Vec<&'a str> {
        [args, &["-c", "connect.sid=good"][..]].concat()
    }
    let run = hedgesync(&with(&["create", s, "-n", "plans", "-p", "private"]), Some("# Plans\nship it\n")).ok();
    assert_eq!(run.stdout().trim(), format!("{s}/plans"));
    assert_eq!(server.permission("plans"), "private");
    let json = hedgesync(&with(&["create", s, "--json"]), Some("# Other\nnothing\n")).ok().json();
    let other = json["noteId"].as_str().unwrap().to_owned();
    assert_eq!(server.text(&other).unwrap(), "# Other\nnothing\n");

    // Opening a note while signed in puts it into the history.
    hedgesync(&with(&["get", &url(&server, "plans")]), None).ok();
    hedgesync(&with(&["get", &url(&server, &other)]), None).ok();
    hedgesync(&with(&["pin", &url(&server, "plans")]), None).ok();
    let json = hedgesync(&with(&["list", s, "--json"]), None).ok().json();
    assert_eq!(json["count"], 2);
    assert_eq!(json["notes"][0]["pinned"], true, "pinned first");
    let run = hedgesync(&with(&["ls", s, "-q", "--pinned"]), None).ok();
    assert_eq!(run.stdout().trim(), format!("{s}/plans"));

    let json = hedgesync(&with(&["search", s, "SHIP", "-i", "--json"]), None).ok().json();
    assert_eq!(json["count"], 1);
    assert_eq!(json["notes"][0]["lines"][0]["line"], 2);
    let run = hedgesync(&with(&["search", s, "absent"]), None).fails();
    assert!(run.stderr().contains("0 of 2 note(s) match"), "{}", run.stderr());

    // With a cache (one per cookie store here): the first search fills it,
    // later ones download only the notes that changed.
    let jar = cookie_file();
    let in_jar = |args: &[&str]| hedgesync_with(&with(args), None, &jar, &[]);
    let run = in_jar(&["search", s, "ship"]).ok();
    assert!(run.stderr().contains("(2 downloaded, 0 unchanged)"), "{}", run.stderr());
    let run = in_jar(&["search", s, "ship"]).ok();
    assert!(run.stderr().contains("(0 downloaded, 2 unchanged)"), "{}", run.stderr());
    server.edit("plans", "# Plans\nship it today\n");
    let run = in_jar(&["search", s, "today"]).ok();
    assert!(run.stderr().contains("(1 downloaded, 1 unchanged)"), "{}", run.stderr());
    assert!(run.stdout().contains("ship it today"), "{}", run.stdout());
    let json = in_jar(&["cache", "status", s, "--json"]).ok().json();
    assert_eq!((json["notes"].as_u64(), json["downloaded"].as_u64()), (Some(2), Some(2)));

    // Offline: the cache alone, with the history's filters.
    let run = hedgesync_with(&["search", "http://127.0.0.1:9/", "--offline", "x"], None, &jar, &[]).fails();
    assert!(run.stderr().contains("Nothing cached"), "{}", run.stderr());
    let json = in_jar(&["search", s, "--offline", "today", "--json"]).ok().json();
    assert_eq!(json["notes"][0]["id"], "plans");
    let run = in_jar(&["search", s, "--offline", "--pinned", "nothing"]).fails();
    assert!(run.stderr().contains("0 of 1 note(s) match"), "{}", run.stderr());

    // Ranked by words, from the full-text index: on disk, offline, and in
    // memory without the cache.
    let json = in_jar(&["search", s, "--ranked", "ship today", "--json"]).ok().json();
    assert_eq!((json["count"].as_u64(), json["notes"][0]["id"].as_str()), (Some(1), Some("plans")), "{json}");
    assert!(json["notes"][0]["snippet"].as_str().unwrap().contains("**today**"), "{json}");
    // "Other" is in that note's title as well: it ranks first.
    let run = in_jar(&["search", s, "--ranked", "--offline", "ship OR other"]).ok();
    assert!(run.stderr().contains("2 of 2 note(s) match"), "{}", run.stderr());
    assert!(run.stdout().find(&format!("/{other}")).unwrap() < run.stdout().find("/plans").unwrap());
    let run = hedgesync(&with(&["search", s, "--ranked", "--no-cache", "nothing", "-l", "-q"]), None).ok();
    assert_eq!(run.stdout().trim(), format!("{s}/{other}"));
    let run = in_jar(&["search", s, "--ranked", "--offline", "--top", "1", "title:plans OR title:other"]).ok();
    assert!(run.stderr().contains("2 of 2 note(s) match, best 1 shown"), "{}", run.stderr());
    in_jar(&["search", s, "--ranked", "--offline", "absent"]).fails();

    // A note that leaves the history leaves the cache.
    in_jar(&["history-delete", &url(&server, &other)]).ok();
    in_jar(&["search", s, "ship"]).ok();
    let json = in_jar(&["cache", "status", s, "--json"]).ok().json();
    assert_eq!(json["notes"], 1);
    in_jar(&["cache", "clear", s]).ok();
    let json = in_jar(&["cache", "status", s, "--json"]).ok().json();
    assert_eq!(json["notes"], 0);

    assert_eq!(server.history("u1"), ["plans"]);
    hedgesync(&with(&["history", s, "--clear"]), None).ok();
    assert!(server.history("u1").is_empty());
}

#[test]
fn revisions_list_diff_restore() {
    let server = TestServer::start();
    server.add_note("n", "one\ntwo\nthree\n");
    server.add_revision("n", 1_700_000_000_000, "one\n");
    server.add_revision("n", 1_700_000_100_000, "one\ntwo\n");
    let u = url(&server, "n");
    let json = hedgesync(&["revisions", &u, "--json"], None).ok().json();
    assert_eq!(json["count"], 2);
    assert_eq!(json["revisions"][0]["time"], 1_700_000_100_000_i64, "newest first");
    let run = hedgesync(&["revisions", &u, "~1"], None).ok();
    assert_eq!(run.stdout(), "one\n");
    let run = hedgesync(&["revisions", &u, "~0", "--diff"], None).ok();
    assert!(run.stdout().contains("+++ current\n@@ -1,3 +1,4 @@\n one\n two\n+three\n"), "{}", run.stdout());
    let json = hedgesync(&["revisions", &u, "1700000000000", "--restore", "--json"], None).ok().json();
    assert_eq!((json["added"].clone(), json["removed"].clone()), (0.into(), 2.into()));
    assert_eq!(server.text("n").unwrap(), "one\n");
    let run = hedgesync(&["revisions", &u, "~5"], None).fails();
    assert!(run.stderr().contains("2 revision(s)"), "{}", run.stderr());
}

#[test]
fn upload_export_status_links() {
    let server = TestServer::start();
    server.add_note("n", "x");
    let dir = cookie_file().parent().unwrap().to_owned();
    let image = dir.join("my [shot].png");
    std::fs::write(&image, b"\x89PNG data").unwrap();
    let run = hedgesync(&["upload", server.url(), image.to_str().unwrap()], None).ok();
    assert!(run.stdout().starts_with("![my shot](http://"), "{}", run.stdout());
    assert_eq!(server.uploads()[0].1, "image/png");
    assert_eq!(server.uploads()[0].2, b"\x89PNG data");

    let zip = dir.join("notes.zip");
    hedgesync(&["export", server.url(), "-o", zip.to_str().unwrap(), "-c", "connect.sid=good"], None).ok();
    assert!(std::fs::read(&zip).unwrap().starts_with(b"PK"));

    let json = hedgesync(&["status", server.url(), "--json"], None).ok().json();
    assert_eq!(json["server"]["version"], "1.10.8");
    assert_eq!(json["status"]["notesCount"], 1);

    let json = hedgesync(&["links", &url(&server, "n"), "--json"], None).ok().json();
    assert_eq!(json["slide"], format!("{}/p/n", server.url()));
    assert_eq!(json["view"], format!("{}/n?view", server.url()));
}

/// A long-running command whose stdout lines can be read as they come.
struct Background {
    child: std::process::Child,
    lines: std::sync::mpsc::Receiver<String>,
}

impl Background {
    fn start(args: &[&str]) -> Self {
        Self::start_with(args, &cookie_file(), &[])
    }

    fn start_with(args: &[&str], cookies: &std::path::Path, env: &[(&str, &str)]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hedgesync"))
            .args(args)
            .envs(env.iter().copied())
            .env("HEDGESYNC_CACHE_DIR", std::path::Path::new(&cookies).with_file_name("cache"))
            .env("HEDGESYNC_COOKIE_FILE", cookies)
            .env_remove("HEDGEDOC_COOKIE")
            .env_remove("HEDGEDOC_HEADERS")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stdout).lines().map_while(|l| l.ok()) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self { child, lines }
    }

    /// The next line matching `pred`, within 5 s.
    fn wait_for(&self, pred: impl Fn(&str) -> bool) -> String {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut seen = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(l) if pred(&l) => return l,
                Ok(l) => seen.push(l),
                Err(e) => panic!("no matching line ({e}); saw: {seen:#?}"),
            }
        }
    }

    fn wait_exit(mut self) -> std::process::ExitStatus {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(std::time::Instant::now() < deadline, "did not exit");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn watch_prints_text_and_events() {
    let server = TestServer::start();
    server.add_note("n", "a");
    let u = url(&server, "n");
    let text = Background::start(&["watch", &u, "--json", "--settle", "50"]);
    let events = Background::start(&["watch", &u, "--events", "--json"]);
    text.wait_for(|l| l.contains("\"content\":\"a\""));
    events.wait_for(|l| l.contains("\"ready\""));
    server.edit("n", "ab");
    let line: Value = serde_json::from_str(&events.wait_for(|l| l.contains("\"change\""))).unwrap();
    assert_eq!(line["inserts"][0], serde_json::json!({ "position": 1, "text": "b" }));
    let line: Value = serde_json::from_str(&text.wait_for(|l| l.contains("\"text\""))).unwrap();
    assert_eq!(line["content"], "ab");
    server.delete("n");
    events.wait_for(|l| l.contains("\"deleted\""));
    assert!(events.wait_exit().success());
}

/// A shell script for --editor, in a fresh directory.
// The commands are POSIX shell; on Windows they go to cmd.
#[cfg(unix)]
fn script(body: &str) -> PathBuf {
    let path = cookie_file().with_file_name("editor.sh");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

// The commands are POSIX shell; on Windows they go to cmd.
#[cfg(unix)]
#[test]
fn edit_merges_saves_into_the_note() {
    let server = TestServer::start();
    server.add_note("n", "one\ntwo");
    // The editor gets the note with a final newline, which the note keeps not having.
    let editor = script(r#"test "$(cat "$1")" = "$(printf 'one\ntwo')" || exit 3; printf 'one\ntwo\nthree\n' > "$1""#);
    hedgesync(&["edit", &url(&server, "n"), "-e", editor.to_str().unwrap()], None).ok();
    assert_eq!(server.text("n").unwrap(), "one\ntwo\nthree");
    let failing = script("exit 4");
    let run = hedgesync(&["edit", &url(&server, "n"), "-e", failing.to_str().unwrap()], None);
    assert_eq!(run.out.status.code(), Some(4));
}

// The commands are POSIX shell; on Windows they go to cmd.
#[cfg(unix)]
#[test]
fn edit_new_writes_the_result_back() {
    let server = TestServer::start();
    let file = cookie_file().with_file_name("COMMIT_EDITMSG");
    std::fs::write(&file, "draft\n").unwrap();
    let editor = script(r#"printf 'final message\n' > "$1""#);
    let run = hedgesync(
        &[
            "edit",
            "--new",
            server.url(),
            file.to_str().unwrap(),
            "-e",
            editor.to_str().unwrap(),
            "--delete-after",
            "-c",
            "connect.sid=good",
        ],
        None,
    )
    .ok();
    assert!(run.stderr().contains("Editing together:"), "{}", run.stderr());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "final message\n");
    assert_eq!(server.note_count(), 0, "deleted afterwards");
}

#[test]
fn share_syncs_both_ways() {
    let server = TestServer::start();
    server.add_note("n", "a");
    let file = cookie_file().with_file_name("shared.txt");
    let share = Background::start(&["share", file.to_str().unwrap(), &url(&server, "n"), "--json"]);
    share.wait_for(|l| l.contains("\"link\""));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "a\n");
    std::fs::write(&file, "a\nmine\n").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while server.text("n").unwrap() != "a\nmine" {
        assert!(std::time::Instant::now() < deadline, "file change not sent: {:?}", server.text("n"));
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    server.edit("n", "theirs\na\nmine");
    while std::fs::read_to_string(&file).unwrap() != "theirs\na\nmine\n" {
        assert!(std::time::Instant::now() < deadline, "remote change not written");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Wait until `f` holds (5 s at most).
fn eventually(what: &str, f: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !f() {
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn mirror_one_way_with_filters() {
    let server = TestServer::start();
    server.add_note("gm", "# Mill\n<!-- gm -->\nThe miller is the cult leader.\n<!-- /gm -->\nThe door is locked.\n");
    server.add_note("players", "");
    let m = Background::start(&[
        "mirror",
        &url(&server, "gm"),
        &url(&server, "players"),
        "--strip",
        "gm",
        "--demote",
        "--json",
    ]);
    m.wait_for(|l| l.contains("\"ready\""));
    eventually("the initial copy", || server.text("players").unwrap() == "## Mill\nThe door is locked.\n");
    server.edit("gm", "# Mill\n<!-- gm -->\nThe miller is the cult leader.\n<!-- /gm -->\nThe door is open.\n");
    eventually("the change arrives", || server.text("players").unwrap() == "## Mill\nThe door is open.\n");
}

#[test]
fn mirror_both_ways_merges() {
    let server = TestServer::start();
    server.add_note("a", "one\n");
    server.add_note("b", "");
    let m = Background::start(&["mirror", &url(&server, "a"), &url(&server, "b"), "-b", "--json"]);
    m.wait_for(|l| l.contains("\"ready\""));
    eventually("the initial copy", || server.text("b").unwrap() == "one\n");
    server.edit("b", "one\ntwo\n");
    eventually("target edits reach the source", || server.text("a").unwrap() == "one\ntwo\n");
    server.edit("a", "zero\none\ntwo\n");
    server.edit("b", "one\ntwo\nthree\n");
    eventually("both edits kept", || {
        server.text("a").unwrap() == "zero\none\ntwo\nthree\n" && server.text("b").unwrap() == "zero\none\ntwo\nthree\n"
    });
}

// The commands are POSIX shell; on Windows they go to cmd.
#[cfg(unix)]
#[test]
fn clip_copy_paste_and_watch() {
    let server = TestServer::start();
    let cookies = cookie_file();
    let run = |args: &[&str], stdin: Option<&str>| hedgesync_with(args, stdin, &cookies, &[]);
    let json = run(&["clip", "setup", server.url(), "-c", "connect.sid=good", "--json"], None).ok().json();
    let note = json["url"].as_str().unwrap().rsplit('/').next().unwrap().to_owned();
    assert_eq!(server.permission(&note), "private");
    run(&["clip", "setup", server.url(), "-c", "connect.sid=good"], None).fails();

    let good = ["-c", "connect.sid=good"];
    run(&[&["clip"][..], &good].concat(), Some("first\n")).ok();
    run(&[&["clip", "copy", "second", "entry"][..], &good].concat(), None).ok();
    let paste = run(&[&["clip", "paste"][..], &good].concat(), None).ok();
    assert_eq!(paste.stdout(), "second entry\n");
    let paste = run(&[&["clip", "paste", "2"][..], &good].concat(), None).ok();
    assert_eq!(paste.stdout(), "first\n");
    let list = run(&[&["clip", "list", "--json"][..], &good].concat(), None).ok().json();
    assert_eq!(list["entries"].as_array().unwrap().len(), 2);

    // watch, with a file standing in for the system clipboard.
    let board = cookies.with_file_name("board.txt");
    std::fs::write(&board, "").unwrap();
    let b = board.to_str().unwrap();
    let copy_cmd = format!("cat > '{b}'");
    let paste_cmd = format!("cat '{b}'");
    let env = [
        ("HEDGESYNC_CLIP_COPY_CMD", copy_cmd.as_str()),
        ("HEDGESYNC_CLIP_PASTE_CMD", paste_cmd.as_str()),
        ("HEDGESYNC_CLIP_TYPES_CMD", "echo text/plain"),
    ];
    let _watch = Background::start_with(
        &["clip", "watch", "--to-clipboard", "--from-clipboard", "--interval", "250", "-c", "connect.sid=good"],
        &cookies,
        &env,
    );
    std::thread::sleep(std::time::Duration::from_millis(500));
    std::fs::write(&board, "from this machine").unwrap();
    eventually("the clipboard reaches the note", || server.text(&note).unwrap().contains("from this machine"));
    let text = server.text(&note).unwrap();
    server.edit(&note, &text.replacen("\n## ", "\n## phone\n\nfrom the phone\n\n## ", 1));
    eventually("the note reaches the clipboard", || std::fs::read_to_string(&board).unwrap() == "from the phone");
}

/// A raw HTTP/1.1 request; the status and the body.
fn http(port: u16, method: &str, path: &str, headers: &[&str], body: &str) -> (u16, String) {
    use std::io::Read;
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    let extra: String = headers.iter().map(|h| format!("{h}\r\n")).collect();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: {}\r\n{extra}\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let status = out[9..12].parse().unwrap();
    let body = out.split_once("\r\n\r\n").map(|(_, b)| b.to_owned()).unwrap_or_default();
    (status, body)
}

#[test]
fn serve_writes_into_notes() {
    let server = TestServer::start();
    server.add_note("ops", "# Ops\n\n## Timeline\n\n- alert\n\n## Notes\n");
    let note = format!("ops={}", url(&server, "ops"));
    let serve = Background::start(&["serve", "--note", &note, "--port", "0", "--token", "s3cret", "--json"]);
    let line: Value = serde_json::from_str(&serve.wait_for(|l| l.contains("\"serve\""))).unwrap();
    let port = line["port"].as_u64().unwrap() as u16;
    let auth = "Authorization: Bearer s3cret";

    assert_eq!(http(port, "GET", "/", &[], "").0, 401);
    let (status, body) = http(port, "GET", "/?token=s3cret", &[], "");
    assert_eq!((status, body.contains("\"ops\"")), (200, true), "{body}");
    let (status, _) = http(port, "POST", "/notes/ops/append?section=Timeline", &[auth], "- fixed");
    assert_eq!(status, 200);
    assert_eq!(server.text("ops").unwrap(), "# Ops\n\n## Timeline\n\n- alert\n- fixed\n\n## Notes\n");
    let (status, _) =
        http(port, "POST", "/notes/ops/append", &[auth, "Content-Type: application/json"], r#"{"text":"end"}"#);
    assert_eq!(status, 200);
    assert!(server.text("ops").unwrap().ends_with("## Notes\nend\n"));
    let (status, body) = http(port, "GET", "/notes/ops", &[auth], "");
    assert_eq!((status, body), (200, server.text("ops").unwrap()));
    assert_eq!(http(port, "POST", "/notes/ops/append?section=Nope", &[auth], "x").0, 404);
    assert_eq!(http(port, "POST", "/notes/other/append", &[auth], "x").0, 404);
    assert_eq!(http(port, "DELETE", "/notes/ops", &[auth], "").0, 405);
    let (status, _) = http(port, "PUT", "/notes/ops", &[auth], "replaced\n");
    assert_eq!(status, 200);
    assert_eq!(server.text("ops").unwrap(), "replaced\n");
}

// The commands are POSIX shell; on Windows they go to cmd.
#[cfg(unix)]
#[test]
fn exec_pipes_the_text_through_a_command() {
    let server = TestServer::start();
    server.add_note("n", "b\na\nb\n");
    let u = url(&server, "n");
    let run = hedgesync(&["exec", &u, "--dry-run", "--", "sort", "-u"], None).ok();
    assert!(run.stdout().contains("@@ -1,4 +1,3 @@\n-b\n a\n"), "{}", run.stdout());
    assert_eq!(server.text("n").unwrap(), "b\na\nb\n");
    hedgesync(&["exec", &u, "--", "sort", "-u"], None).ok();
    assert_eq!(server.text("n").unwrap(), "a\nb\n");
    hedgesync(&["exec", &u, "tr a-z A-Z"], None).ok();
    assert_eq!(server.text("n").unwrap(), "A\nB\n");
    let run = hedgesync(&["exec", &u, "exit 2"], None).fails();
    assert!(run.stderr().contains("exited with 2"), "{}", run.stderr());
    hedgesync(&["exec", &u, "true"], None).fails();
    assert_eq!(server.text("n").unwrap(), "A\nB\n");
}

#[test]
fn bridge_speaks_the_editor_protocol() {
    let info = hedgesync(&["bridge", "--info"], None).ok().json();
    assert_eq!(info["protocol"], 1);

    let server = TestServer::start();
    server.add_note("n", "ab");
    let mut child = Command::new(env!("CARGO_BIN_EXE_hedgesync"))
        .args(["bridge", &url(&server, "n")])
        .env("HEDGESYNC_CACHE_DIR", std::path::Path::new(&cookie_file()).with_file_name("cache"))
        .env("HEDGESYNC_COOKIE_FILE", cookie_file())
        .env_remove("HEDGEDOC_COOKIE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<Value>();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::BufReader::new(stdout).lines().map_while(|l| l.ok()) {
            let _ = tx.send(serde_json::from_str(&line).unwrap());
        }
    });
    let next = |t: &str| loop {
        let m = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap_or_else(|_| panic!("no {t} message"));
        if m["t"] == t {
            return m;
        }
    };
    let ready = next("ready");
    assert_eq!(ready["editable"], true);
    let reset = next("reset");
    assert_eq!(reset["text"], "ab");
    // The editor types "c" at the end: row 0, byte 2; the buffer is "abc\n" (4 bytes).
    let change = serde_json::json!({ "t": "change", "epoch": reset["epoch"], "seen": reset["seq"], "sr": 0, "sc": 2, "oer": 0, "oec": 0, "text": "c", "size": 4 });
    writeln!(stdin, "{change}").unwrap();
    eventually("the keystroke reaches the server", || server.text("n").unwrap() == "abc");
    server.edit("n", "Xabc");
    let edit = next("edit");
    assert_eq!(edit["edits"][0], serde_json::json!({ "sr": 0, "sc": 0, "er": 0, "ec": 0, "text": "X" }));
    writeln!(stdin, "{}", serde_json::json!({ "t": "close" })).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        assert!(std::time::Instant::now() < deadline, "bridge did not exit on close");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn transform_shifts_headings_with_pandoc() {
    if Command::new("pandoc").arg("--version").output().map(|o| !o.status.success()).unwrap_or(true) {
        eprintln!("skipped: no pandoc");
        return;
    }
    let server = TestServer::start();
    server.add_note("n", "# Title\n\n## Part\n\ntext\n");
    let u = url(&server, "n");
    hedgesync(&["transform", &u, "--demote"], None).ok();
    assert_eq!(server.text("n").unwrap(), "## Title\n\n### Part\n\ntext\n");
    hedgesync(&["transform", &u, "--shift", "-3"], None).ok();
    assert_eq!(server.text("n").unwrap(), "# Title\n\n# Part\n\ntext\n");
    let run = hedgesync(&["transform", &u, "--to", "html"], None).ok();
    assert!(run.stdout().contains("<h1 id=\"title\">Title</h1>"), "{}", run.stdout());
    hedgesync(&["transform", &u, "--to", "html", "--demote"], None).fails();
}

#[test]
fn version_is_bare() {
    // TypeScript installs' self-update compares this output to the version.
    let v = env!("CARGO_PKG_VERSION");
    assert_eq!(hedgesync(&["--version"], None).ok().stdout(), format!("{v}\n"));
    assert_eq!(hedgesync(&["-V"], None).ok().stdout(), format!("{v}\n"));
}

#[test]
fn agent_skill_embeds_configured_servers_and_refreshes_on_login_logout() {
    let server = TestServer::start();
    server.add_account("me@example.com", "secret", "u7");
    let s = server.url();

    let tmp = cookie_file().with_file_name(format!("agent-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let agents_dir = tmp.join(".agents");
    std::fs::create_dir_all(&agents_dir).unwrap();
    let cookies = tmp.join("cookies.json");
    let home = tmp.to_str().unwrap();

    // 1. Install with no saved logins: SKILL.md has no Configured servers section.
    let env = [("HOME", home), ("USERPROFILE", home), ("CLAUDE_CONFIG_DIR", "")];
    hedgesync_with(&["agent", "install", "--for", "agents"], None, &cookies, &env).ok();
    let skill_path = agents_dir.join("skills/hedgesync/SKILL.md");
    let initial = std::fs::read_to_string(&skill_path).unwrap();
    assert!(!initial.contains("Configured HedgeDoc servers:"), "{initial}");

    // 2. Logging in with --save automatically refreshes the installed skill.
    let login_env = [("HOME", home), ("USERPROFILE", home), ("CLAUDE_CONFIG_DIR", ""), ("HEDGEDOC_PASSWORD", "secret")];
    hedgesync_with(&["login", s, "-u", "me@example.com", "--save"], None, &cookies, &login_env).ok();
    let after_login = std::fs::read_to_string(&skill_path).unwrap();
    assert!(after_login.contains(&format!("Configured HedgeDoc servers: {s}.")), "{after_login}");
    assert!(after_login.contains(&format!("- {s}\n")), "{after_login}");
    hedgesync_with(&["agent", "status", "--for", "agents"], None, &cookies, &env).ok();

    // 3. Explicit --server adds extra servers alongside saved ones.
    let custom_dir = tmp.join("custom-skill");
    hedgesync_with(
        &["agent", "install", "--dir", custom_dir.to_str().unwrap(), "--server", "https://md.example.org/"],
        None,
        &cookies,
        &env,
    )
    .ok();
    let custom_skill = std::fs::read_to_string(custom_dir.join("SKILL.md")).unwrap();
    assert!(custom_skill.contains("https://md.example.org"), "{custom_skill}");
    assert!(custom_skill.contains(s), "{custom_skill}");

    // 4. --project install does NOT embed personal saved logins, only explicit --server.
    let proj_dir = tmp.join("proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let proj_out = Command::new(env!("CARGO_BIN_EXE_hedgesync"))
        .current_dir(&proj_dir)
        .args(["agent", "install", "--for", "agents", "--project", "--server", "https://pad.team.example"])
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("HEDGESYNC_COOKIE_FILE", &cookies)
        .env_remove("HEDGEDOC_COOKIE")
        .output()
        .unwrap();
    assert!(proj_out.status.success(), "{}", String::from_utf8_lossy(&proj_out.stderr));
    let proj_skill = std::fs::read_to_string(proj_dir.join(".agents/skills/hedgesync/SKILL.md")).unwrap();
    assert!(proj_skill.contains("https://pad.team.example"), "{proj_skill}");
    assert!(!proj_skill.contains(s), "project skill leaked personal login: {proj_skill}");

    // 5. Logging out removes the server from the installed skill automatically.
    hedgesync_with(&["logout", s], None, &cookies, &env).ok();
    let after_logout = std::fs::read_to_string(&skill_path).unwrap();
    assert!(!after_logout.contains(s), "{after_logout}");
    assert!(!after_logout.contains("Configured HedgeDoc servers:"), "{after_logout}");
    hedgesync_with(&["agent", "status", "--for", "agents"], None, &cookies, &env).ok();

    let _ = std::fs::remove_dir_all(&tmp);
}

//! The test server driven by hedgesync-core's blocking client: HedgeDoc's
//! lookup rules, and each fault hook.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use hedgesync_core::blocking::{Client, ClientConfig, CreateNote, LiveSession};
use hedgesync_core::session::{Backoff, Resync};
use hedgesync_core::{ErrorKind, Event};
use hedgesync_testserver::{Config, Fault, NoteSpec, TestServer};

fn client(server: &TestServer, cookie: Option<&str>) -> Client {
    let mut config = ClientConfig::new(server.url());
    config.cookie = cookie.map(str::to_owned);
    config.ack_timeout = Duration::from_millis(800);
    config.reconnect =
        Some(Backoff { initial: Duration::from_millis(50), max: Duration::from_millis(200), max_attempts: Some(5) });
    Client::new(config).unwrap()
}

/// Status of a plain GET (the editor page, which hedgesync never requests).
fn get_status(server: &TestServer, path: &str) -> u16 {
    let mut s = TcpStream::connect(server.url().trim_start_matches("http://")).unwrap();
    write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out.split(' ').nth(1).unwrap().parse().unwrap()
}

fn wait_for(live: &mut LiveSession, pred: impl Fn(&Event) -> bool) -> Event {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match live.next_event(Some(deadline)).unwrap() {
            Some(e) if pred(&e) => return e,
            Some(_) => {}
            None => panic!("timed out waiting for an event"),
        }
    }
}

fn wait_until(live: &mut LiveSession, text: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while live.text() != text {
        assert!(Instant::now() < deadline, "text is {:?}, expected {text:?}", live.text());
        live.next_event(Some(Instant::now() + Duration::from_millis(50))).unwrap();
    }
}

#[test]
fn only_the_editor_page_creates_missing_notes() {
    let server = TestServer::start_with(Config { free_url: true, ..Default::default() });
    let c = client(&server, None);
    // What hedgesync requests never creates a note.
    assert_eq!(c.resolve("ghost").unwrap_err().kind(), ErrorKind::NotFound);
    assert_eq!(c.download("ghost").unwrap_err().kind(), ErrorKind::NotFound);
    assert_eq!(c.info("ghost").unwrap_err().kind(), ErrorKind::NotFound);
    assert_eq!(c.revisions("ghost").unwrap_err().kind(), ErrorKind::NotFound);
    assert_eq!(c.open("ghost").err().unwrap().kind(), ErrorKind::NotFound);
    assert_eq!(server.note_count(), 0);
    // Opening the editor page does, in FreeURL mode.
    assert_eq!(get_status(&server, "/ghost"), 200);
    assert_eq!(server.note_count(), 1);
    assert_eq!(c.download("ghost").unwrap(), "");

    let strict = TestServer::start();
    assert_eq!(get_status(&strict, "/ghost"), 404);
    assert_eq!(strict.note_count(), 0);
}

#[test]
fn identity_survives_names_and_catches_reuse() {
    let server = TestServer::start_with(Config { free_url: true, ..Default::default() });
    let c = client(&server, Some("connect.sid=good"));

    // Without an alias: published under the short ID, same under every name.
    let plain = server.add(&NoteSpec { text: "plain", ..Default::default() });
    let by_long = c.resolve(&plain.long_id).unwrap();
    assert_eq!(by_long.public_id, plain.short_id);
    assert_eq!(c.resolve(&plain.short_id).unwrap(), by_long);

    // With an alias: published under the alias.
    let created = c.create(&CreateNote { text: "first", alias: Some("shared"), permission: None }).unwrap();
    assert_eq!(created.note_id, "shared");
    let first = c.resolve("shared").unwrap();
    assert_eq!(first.public_id, "shared");

    // The alias deleted and taken by a new note: a different identity.
    c.delete("shared").unwrap();
    assert_eq!(c.resolve("shared").unwrap_err().kind(), ErrorKind::NotFound);
    c.create(&CreateNote { text: "second", alias: Some("shared"), permission: None }).unwrap();
    let second = c.resolve("shared").unwrap();
    assert_eq!(second.public_id, first.public_id);
    assert_ne!(second, first);
}

#[test]
fn private_notes_are_forbidden_not_missing() {
    let server = TestServer::start();
    server.add(&NoteSpec { alias: Some("secret"), text: "x", permission: "private", owner: Some("u1") });
    assert_eq!(client(&server, None).resolve("secret").unwrap_err().kind(), ErrorKind::Forbidden);
    assert_eq!(client(&server, None).open("secret").err().unwrap().kind(), ErrorKind::Forbidden);
    assert!(client(&server, Some("connect.sid=good")).resolve("secret").is_ok());
}

#[test]
fn concurrent_edit_is_merged() {
    let server = TestServer::start();
    server.add_note("n", "one\ntwo\n");
    let c = client(&server, None);
    let mut live = c.open("n").unwrap();
    // Someone else edits; the local edit was made before seeing theirs.
    live.set_text("one\ntwo\nmine\n").unwrap();
    server.edit("n", "zero\none\ntwo\n");
    live.flush(Duration::from_secs(5)).unwrap();
    wait_until(&mut live, "zero\none\ntwo\nmine\n");
    assert_eq!(server.text("n").unwrap(), "zero\none\ntwo\nmine\n");
}

#[test]
fn dropped_operations_are_forbidden() {
    let server = TestServer::start();
    server.add_note("n", "x");
    server.drop_operations("n", true);
    let mut live = client(&server, None).open("n").unwrap();
    live.set_text("y").unwrap();
    assert_eq!(live.flush(Duration::from_secs(5)).unwrap_err().kind(), ErrorKind::Forbidden);
    assert_eq!(server.text("n").unwrap(), "x");
}

#[test]
fn disconnect_after_apply_is_acked_on_reconnect() {
    let server = TestServer::start();
    server.add_note("n", "abc");
    let mut live = client(&server, None).open("n").unwrap();
    server.fail_next_operation("n", Fault::DisconnectAfterApply);
    live.set_text("abcd").unwrap();
    assert_eq!(wait_for(&mut live, |e| matches!(e, Event::Resynced(_))), Event::Resynced(Resync::Acked));
    live.flush(Duration::from_secs(5)).unwrap();
    assert_eq!(server.text("n").unwrap(), "abcd");
    assert_eq!(server.revision("n"), 1, "applied exactly once");
}

#[test]
fn disconnect_before_apply_is_resent() {
    let server = TestServer::start();
    server.add_note("n", "abc");
    let mut live = client(&server, None).open("n").unwrap();
    server.fail_next_operation("n", Fault::DisconnectBeforeApply);
    live.set_text("abcd").unwrap();
    assert_eq!(wait_for(&mut live, |e| matches!(e, Event::Resynced(_))), Event::Resynced(Resync::Resent));
    live.flush(Duration::from_secs(5)).unwrap();
    assert_eq!(server.text("n").unwrap(), "abcd");
    assert_eq!(server.revision("n"), 1);
}

#[test]
fn edits_while_disconnected_are_rebased() {
    let server = TestServer::start();
    server.add_note("n", "one\ntwo\n");
    let mut live = client(&server, None).open("n").unwrap();
    // The edit goes out and is lost with the connection; meanwhile someone
    // else edits; the reconnect must keep both.
    server.fail_next_operation("n", Fault::DisconnectBeforeApply);
    live.set_text("one\ntwo\nmine\n").unwrap();
    server.edit("n", "zero\none\ntwo\n");
    let resync = wait_for(&mut live, |e| matches!(e, Event::Resynced(_)));
    assert_eq!(resync, Event::Resynced(Resync::Rebased));
    live.flush(Duration::from_secs(5)).unwrap();
    assert_eq!(live.text(), "zero\none\ntwo\nmine\n");
    assert_eq!(server.text("n").unwrap(), "zero\none\ntwo\nmine\n");
}

#[test]
fn disconnect_all_reconnects_and_keeps_going() {
    let server = TestServer::start();
    server.add_note("n", "a");
    let mut live = client(&server, None).open("n").unwrap();
    server.disconnect_all("n");
    assert!(matches!(wait_for(&mut live, |e| matches!(e, Event::Resynced(_))), Event::Resynced(Resync::Reset)));
    live.set_text("ab").unwrap();
    live.flush(Duration::from_secs(5)).unwrap();
    assert_eq!(server.text("n").unwrap(), "ab");
    assert_eq!(server.connections("n"), 1);
}

#[test]
fn deleting_stops_sessions() {
    let server = TestServer::start();
    server.add_note("n", "a");
    let mut live = client(&server, None).open("n").unwrap();
    server.delete("n");
    wait_for(&mut live, |e| matches!(e, Event::Deleted));
    assert_eq!(live.next_event(None).unwrap(), Some(Event::Stopped(live_stop_error())));
}

fn live_stop_error() -> hedgesync_core::Error {
    hedgesync_core::Error::new(ErrorKind::NotFound, "the note was deleted")
}

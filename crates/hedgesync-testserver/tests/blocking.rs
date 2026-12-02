//! The blocking client end to end: live editing and HTTP operations.
//! (Moved here from hedgesync-core, where they ran against the TypeScript
//! stand-in server.)

use std::time::{Duration, Instant};

use hedgesync_core::blocking::{Client, ClientConfig, CreateNote, LiveSession};
use hedgesync_core::{ErrorKind, Event};
use hedgesync_testserver::{Config, NoteSpec, TestServer};

const OWNER: Option<&str> = Some("connect.sid=good");

fn connect(server: &TestServer, cookie: Option<&str>) -> Client {
    let mut config = ClientConfig::new(server.url());
    config.cookie = cookie.map(str::to_owned);
    config.ack_timeout = Duration::from_millis(800);
    Client::new(config).unwrap()
}

/// Read events until `pred` matches one, or fail after 5 s.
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
#[test]
fn edits_reach_the_server() {
    let server = with_note("note", "hello world");
    let client = connect(&server, None);
    let mut live = client.open("note").unwrap();
    assert_eq!(live.text(), "hello world");
    assert_eq!(live.note_info().permission, "freely");
    live.set_text("hello brave world").unwrap();
    live.flush(Duration::from_secs(5)).unwrap();
    assert_eq!(client.download("note").unwrap(), "hello brave world");
}

#[test]
fn remote_edits_arrive_with_the_text() {
    let server = with_note("note", "abc");
    let client = connect(&server, None);
    let mut a = client.open("note").unwrap();
    let mut b = client.open("note").unwrap();
    a.set_text("abcd").unwrap();
    a.flush(Duration::from_secs(5)).unwrap();
    wait_for(&mut b, |e| matches!(e, Event::Remote { .. }));
    assert_eq!(b.text(), "abcd");
}

#[test]
fn merge_keeps_concurrent_edits() {
    let server = with_note("note", "one\ntwo\nthree\n");
    let client = connect(&server, None);
    let mut other = client.open("note").unwrap();
    other.set_text("one\ntwo\nthree\nfour\n").unwrap();
    other.flush(Duration::from_secs(5)).unwrap();

    // A route last synced the original text and now wants line two changed.
    let mut route = client.open("note").unwrap();
    let merged = route.merge("one\ntwo\nthree\n", "one\nTWO\nthree\n").unwrap();
    assert!(merged.merged_others);
    assert_eq!(merged.text, "one\nTWO\nthree\nfour\n");
    route.flush(Duration::from_secs(5)).unwrap();
    assert_eq!(client.download("note").unwrap(), "one\nTWO\nthree\nfour\n");

    // The strict form refuses: the note no longer holds the base.
    assert!(!route.replace_if_unchanged("one\ntwo\nthree\n", "x").unwrap());
}

#[test]
fn concurrent_edits_converge() {
    let server = with_note("note", "0123456789");
    let client = connect(&server, None);
    let mut a = client.open("note").unwrap();
    let mut b = client.open("note").unwrap();
    // Both edit before seeing each other's change.
    a.set_text("A0123456789").unwrap();
    b.set_text("0123456789B").unwrap();
    a.flush(Duration::from_secs(5)).unwrap();
    b.flush(Duration::from_secs(5)).unwrap();
    let expected = "A0123456789B";
    for live in [&mut a, &mut b] {
        let deadline = Instant::now() + Duration::from_secs(5);
        while live.text() != expected && Instant::now() < deadline {
            live.next_event(Some(Instant::now() + Duration::from_millis(100))).unwrap();
        }
        assert_eq!(live.text(), expected);
    }
    assert_eq!(client.download("note").unwrap(), expected);
}

#[test]
fn dropped_edits_are_forbidden() {
    // The client knows it may not edit a locked note.
    let server = TestServer::start();
    server.add(&NoteSpec { alias: Some("note"), text: "x", permission: "locked", owner: Some("someone-else") });
    let anonymous = connect(&server, None);
    let mut live = anonymous.open("note").unwrap();
    assert_eq!(live.set_text("y").unwrap_err().kind(), ErrorKind::Forbidden);

    // A session the client believes may edit, whose edits the server drops
    // without telling, like HedgeDoc.
    server.add_note("open", "x");
    server.drop_operations("open", true);
    let mut live = connect(&server, None).open("open").unwrap();
    live.set_text("y").unwrap();
    let err = live.flush(Duration::from_secs(5)).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Forbidden, "{err}");
    // Later calls report the same error, not a generic one.
    assert_eq!(live.next_event(None).unwrap_err(), err);
    assert_eq!(live.set_text("z").unwrap_err(), err);
}

#[test]
fn cancel_from_another_thread_is_prompt() {
    let server = with_note("note", "x");
    let client = connect(&server, None);
    let mut live = client.open("note").unwrap();
    let cancel = live.cancel_handle();
    let started = Instant::now();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        cancel.cancel();
    });
    loop {
        match live.next_event(None) {
            Ok(Some(Event::Stopped(e))) => {
                assert_eq!(e.kind(), ErrorKind::Cancelled);
                break;
            }
            Ok(_) => {}
            Err(e) => panic!("{e}"),
        }
    }
    assert!(started.elapsed() < Duration::from_millis(600), "took {:?}", started.elapsed());
}

#[test]
fn cancel_while_opening_is_prompt() {
    // A server that accepts the connection and never answers the handshake.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let held: Vec<_> = listener.incoming().take(1).collect();
        std::thread::sleep(Duration::from_secs(10));
        drop(held);
    });
    let mut config = ClientConfig::new(url);
    config.cookie = Some("connect.sid=x".into());
    let client = Client::new(config).unwrap();
    let cancel = hedgesync_core::blocking::CancelHandle::new();
    let remote = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        remote.cancel();
    });
    let started = Instant::now();
    let err = client.open_with("note", cancel).err().unwrap();
    assert_eq!(err.kind(), ErrorKind::Cancelled, "{err}");
    assert!(started.elapsed() < Duration::from_millis(600), "took {:?}", started.elapsed());
}

#[test]
fn wrong_socket_path_fails_cleanly() {
    // Nothing answers the upgrade on this path: a clean error, no hang.
    let server = TestServer::start();
    let mut config = ClientConfig::new(format!("{}/nothing-here", server.url()));
    config.reconnect = None;
    let err = Client::new(config).unwrap().open("note").err().unwrap();
    assert!(matches!(err.kind(), ErrorKind::NotFound | ErrorKind::Transport), "{err:?}");
}

#[test]
fn create_download_and_resolve() {
    let server = TestServer::start();
    let client = connect(&server, OWNER);
    let note = client.create(&CreateNote { text: "# Created\n", ..Default::default() }).unwrap();
    assert_eq!(note.server_url, server.url());
    assert_eq!(client.download(&note.note_id).unwrap(), "# Created\n");

    let identity = client.resolve(&note.note_id).unwrap();
    assert_eq!(identity.public_id, server.ids(&note.note_id).unwrap().short_id);
    assert!(!identity.created.is_empty());
    assert_eq!(client.resolve("nope").unwrap_err().kind(), ErrorKind::NotFound);
}

#[test]
fn create_with_alias_and_permission() {
    let server = TestServer::start_with(Config { free_url: true, ..Default::default() });
    let client = connect(&server, OWNER);
    let note = client.create(&CreateNote { text: "x", alias: Some("my note"), permission: Some("private") }).unwrap();
    assert_eq!(note.note_id, "my note");
    assert_eq!(note.url(), format!("{}/my%20note", server.url()));
    // Private now: the owner sees it, an anonymous session may not.
    assert!(client.resolve("my note").is_ok());
    assert_eq!(connect(&server, None).resolve("my note").unwrap_err().kind(), ErrorKind::Forbidden);
}

#[test]
fn only_the_owner_changes_permission_or_deletes() {
    let server = TestServer::start();
    let owner = connect(&server, OWNER);
    let note = owner.create(&CreateNote { text: "x", ..Default::default() }).unwrap();

    let anonymous = connect(&server, None);
    assert_eq!(anonymous.set_permission(&note.note_id, "locked").unwrap_err().kind(), ErrorKind::Unauthorized);
    assert_eq!(anonymous.delete(&note.note_id).unwrap_err().kind(), ErrorKind::Unauthorized);
    // A session the client believes signed in, but not the owner's:
    // HedgeDoc ignores the request without a word.
    let stranger = connect(&server, Some("connect.sid=other"));
    assert_eq!(stranger.set_permission(&note.note_id, "locked").unwrap_err().kind(), ErrorKind::Forbidden);
    assert_eq!(stranger.delete(&note.note_id).unwrap_err().kind(), ErrorKind::Forbidden);

    owner.set_permission(&note.note_id, "locked").unwrap();
    owner.delete(&note.note_id).unwrap();
    assert_eq!(owner.resolve(&note.note_id).unwrap_err().kind(), ErrorKind::NotFound);
}

#[test]
fn info_and_revisions() {
    let server = with_note("n", "now");
    server.add_revision("n", 1000, "then");
    server.add_revision("n", 2000, "now");
    let client = connect(&server, None);
    let info = client.info("n").unwrap();
    assert_eq!(info.title, "Untitled");
    assert!(info.update_time.is_some());
    let revisions = client.revisions("n").unwrap();
    assert_eq!(revisions.iter().map(|r| r.time).collect::<Vec<_>>(), [1000, 2000]);
    assert_eq!(client.revision("n", 1000).unwrap(), "then");
    assert_eq!(client.info("missing").unwrap_err().kind(), ErrorKind::NotFound);
}

#[test]
fn history_and_export_need_a_session() {
    let server = with_note("a", "# Alpha\n");
    let owner = connect(&server, OWNER);
    // Visiting a note while signed in puts it into the history.
    drop(owner.open("a").unwrap());
    let history = owner.history().unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!((history[0].id.as_str(), history[0].title.as_str()), ("a", "Alpha"));
    assert!(owner.export().unwrap().starts_with(b"PK"));

    let anonymous = connect(&server, None);
    assert_eq!(anonymous.history().unwrap_err().kind(), ErrorKind::Unauthorized);
    assert_eq!(anonymous.export().unwrap_err().kind(), ErrorKind::Unauthorized);
}

#[test]
fn notes_over_the_limit_are_refused() {
    let server = with_note("big", "0123456789");
    let mut config = hedgesync_core::blocking::ClientConfig::new(server.url());
    config.max_note_len = Some(5);
    let client = hedgesync_core::blocking::Client::new(config).unwrap();
    assert_eq!(client.download("big").unwrap_err().kind(), ErrorKind::TooLarge);
    assert_eq!(client.open("big").err().unwrap().kind(), ErrorKind::TooLarge);
}

fn with_note(name: &str, text: &str) -> TestServer {
    let server = TestServer::start();
    server.add_note(name, text);
    server
}

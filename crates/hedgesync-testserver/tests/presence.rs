//! Who has a note open, and their cursors, through the blocking client.

use std::time::{Duration, Instant};

use hedgesync_core::blocking::{Client, ClientConfig, LiveSession};
use hedgesync_core::{Cursor, ErrorKind, Event};
use hedgesync_testserver::{NoteSpec, TestServer};

fn client(server: &TestServer, cookie: Option<&str>) -> Client {
    let mut config = ClientConfig::new(server.url());
    config.cookie = cookie.map(str::to_owned);
    Client::new(config).unwrap()
}

/// Drive the session until `done` holds.
fn wait(live: &mut LiveSession, what: &str, done: impl Fn(&LiveSession) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done(live) {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        live.next_event(Some(Instant::now() + Duration::from_millis(50))).unwrap();
    }
}

fn other_cursor(live: &LiveSession) -> Option<Cursor> {
    live.others().next().and_then(|u| u.cursor)
}

#[test]
fn cursors_travel_between_sessions() {
    let server = TestServer::start();
    server.add_note("n", "one\ntwo\n");
    let mut a = client(&server, Some("connect.sid=good")).open("n").unwrap();
    let mut b = client(&server, None).open("n").unwrap();
    wait(&mut a, "a sees b", |s| s.others().count() == 1);
    wait(&mut b, "b sees a", |s| s.others().count() == 1);

    // Each session knows which entry is its own.
    let own = a.own_user().unwrap();
    assert_eq!(own.user_id.as_deref(), Some("u1"));
    assert!(own.login);
    let b_seen_by_a = a.others().next().unwrap().clone();
    assert_eq!(b_seen_by_a.user_id, None);
    assert!(b_seen_by_a.color.is_some());

    a.set_cursor(Some(Cursor { line: 1, ch: 2 })).unwrap();
    wait(&mut b, "b sees a's cursor", |s| other_cursor(s) == Some(Cursor { line: 1, ch: 2 }));
    a.set_cursor(Some(Cursor { line: 0, ch: 3 })).unwrap();
    wait(&mut b, "b sees it move", |s| other_cursor(s) == Some(Cursor { line: 0, ch: 3 }));
    a.set_cursor(None).unwrap();
    wait(&mut b, "b sees it hidden", |s| s.others().count() == 1 && other_cursor(s).is_none());

    drop(a);
    wait(&mut b, "b sees a leave", |s| s.others().count() == 0);
    assert_eq!(b.users().count(), 1, "only b itself is left");
}

#[test]
fn cursor_is_shown_again_after_a_reconnect() {
    let server = TestServer::start();
    server.add_note("n", "x\n");
    let mut a = client(&server, None).open("n").unwrap();
    let mut b = client(&server, None).open("n").unwrap();
    a.set_cursor(Some(Cursor { line: 0, ch: 1 })).unwrap();
    wait(&mut b, "b sees a's cursor", |s| other_cursor(s).is_some());

    server.disconnect_all("n");
    wait(&mut a, "a reconnects", |s| s.own_user().is_some() && s.users().count() == 2);
    wait(&mut b, "b sees a's cursor again", |s| {
        s.own_user().is_some() && other_cursor(s) == Some(Cursor { line: 0, ch: 1 })
    });
}

#[test]
fn owner_actions_by_another_account_fail_at_once() {
    let server = TestServer::start();
    server.sign_in("other", "u2");
    server.add(&NoteSpec { alias: Some("n"), text: "x", permission: "editable", owner: Some("u1") });
    let mut stranger = client(&server, Some("connect.sid=other")).open("n").unwrap();
    wait(&mut stranger, "the user list arrives", |s| s.own_user().is_some());
    let started = Instant::now();
    let err = stranger.set_permission("locked", Duration::from_secs(10)).unwrap_err();
    assert!(stranger.can_edit(), "editable: any signed-in account may edit");
    assert_eq!(err.kind(), ErrorKind::Forbidden);
    assert!(started.elapsed() < Duration::from_secs(1), "no waiting for a reply that never comes");
    assert_eq!(stranger.delete(Duration::from_secs(10)).unwrap_err().kind(), ErrorKind::Forbidden);
    assert_eq!(server.permission("n"), "editable");
}

#[test]
fn presence_changes_are_events() {
    let server = TestServer::start();
    server.add_note("n", "x");
    let mut a = client(&server, None).open("n").unwrap();
    let _b = client(&server, None).open("n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match a.next_event(Some(deadline)).unwrap() {
            Some(Event::Presence) if a.others().count() == 1 => break,
            Some(_) => {}
            None => panic!("no presence event"),
        }
    }
}

#[test]
fn owner_only_notes_are_not_editable_by_other_accounts() {
    let server = TestServer::start();
    server.sign_in("other", "u2");
    server.add(&NoteSpec { alias: Some("n"), text: "x", permission: "locked", owner: Some("u1") });
    let mut owner = client(&server, Some("connect.sid=good")).open("n").unwrap();
    let mut stranger = client(&server, Some("connect.sid=other")).open("n").unwrap();
    wait(&mut owner, "the owner's user list", |s| s.own_user().is_some());
    wait(&mut stranger, "the stranger's user list", |s| s.own_user().is_some());
    assert!(owner.can_edit());
    assert!(!stranger.can_edit());
    assert_eq!(stranger.set_text("y").unwrap_err().kind(), ErrorKind::Forbidden);
}

#[test]
fn authorship_arrives_with_the_note_info() {
    let server = TestServer::start();
    server.add_note("n", "abcdef");
    server.set_authorship(
        "n",
        serde_json::json!({ "u1": { "name": "Ann", "color": "#f00", "photo": "" } }),
        serde_json::json!([["u1", 0, 3, 10, 20], [null, 3, 6, 30, 40]]),
    );
    let live = client(&server, None).open("n").unwrap();
    let info = live.note_info();
    assert_eq!(info.authors.len(), 1);
    assert_eq!(info.authors[0].name, "Ann");
    assert_eq!(info.authors[0].photo, None);
    assert_eq!(info.authorship.len(), 2);
    assert_eq!(info.authorship[0].user_id.as_deref(), Some("u1"));
    assert_eq!((info.authorship[1].start, info.authorship[1].end, info.authorship[1].updated), (3, 6, Some(40)));
    assert_eq!(info.authorship[1].user_id, None);
}

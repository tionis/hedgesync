//! The tokio client against the stand-in.

use std::time::Duration;

use hedgesync_core::tokio_client::{AsyncClient, AsyncSession};
use hedgesync_core::{ClientConfig, ErrorKind, Event};
use hedgesync_testserver::{NoteSpec, TestServer};

fn client(server: &TestServer, cookie: Option<&str>) -> AsyncClient {
    let mut config = ClientConfig::new(server.url());
    config.cookie = cookie.map(str::to_owned);
    AsyncClient::new(config).unwrap()
}

/// Drive the session until `done` holds.
async fn wait(live: &mut AsyncSession, what: &str, done: impl Fn(&AsyncSession) -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !done(live) {
        match tokio::time::timeout_at(deadline, live.next_event()).await {
            Err(_) => panic!("timed out waiting until {what}"),
            Ok(Err(e)) => panic!("stopped while waiting until {what}: {e}"),
            Ok(Ok(_)) => {}
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn edits_and_remote_changes() {
    let server = TestServer::start();
    server.add_note("n", "hello");
    let mut live = client(&server, None).open("n").await.unwrap();
    assert_eq!(live.text(), "hello");
    live.set_text("hello world").unwrap();
    live.flush(Duration::from_secs(5)).await.unwrap();
    assert_eq!(server.text("n").unwrap(), "hello world");

    server.edit("n", "hello there world");
    wait(&mut live, "the remote edit arrives", |s| s.text() == "hello there world").await;
}

#[tokio::test(flavor = "current_thread")]
async fn next_event_is_cancel_safe_in_select() {
    let server = TestServer::start();
    server.add_note("n", "");
    let mut live = client(&server, None).open("n").await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(8);
    tokio::spawn(async move {
        for i in 0..20 {
            tx.send(format!("{i}\n")).await.unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });
    let mut expected = String::new();
    // Every edit cancels a pending next_event; nothing may get lost.
    while let Some(line) = rx.recv().await {
        expected.push_str(&line);
        let len = hedgesync_core::text::utf16_len(live.text());
        let mut op = hedgesync_core::TextOperation::new();
        op.retain(len).insert(&line);
        live.submit(op).unwrap();
        tokio::select! {
            _ = live.next_event() => {}
            _ = tokio::time::sleep(Duration::from_millis(1)) => {}
        }
    }
    live.flush(Duration::from_secs(5)).await.unwrap();
    assert_eq!(server.text("n").unwrap(), expected);
}

#[tokio::test(flavor = "current_thread")]
async fn reconnects_and_keeps_pending_edits() {
    let server = TestServer::start();
    server.add_note("n", "a");
    let mut live = client(&server, None).open("n").await.unwrap();
    server.disconnect_all("n");
    live.set_text("ab").unwrap();
    wait(&mut live, "reconnected and synchronized", |s| s.is_synchronized() && s.text() == "ab").await;
    assert_eq!(server.text("n").unwrap(), "ab");
}

#[tokio::test(flavor = "current_thread")]
async fn permission_changes_need_the_owner() {
    let server = TestServer::start();
    server.sign_in("other", "u2");
    server.add(&NoteSpec { alias: Some("n"), text: "x", permission: "editable", owner: Some("u1") });
    let mut stranger = client(&server, Some("connect.sid=other")).open("n").await.unwrap();
    wait(&mut stranger, "the user list", |s| s.own_user().is_some()).await;
    let err = stranger.set_permission("locked", Duration::from_secs(10)).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Forbidden);
    let mut owner = client(&server, Some("connect.sid=good")).open("n").await.unwrap();
    owner.set_permission("locked", Duration::from_secs(5)).await.unwrap();
    assert_eq!(server.permission("n"), "locked");
}

#[tokio::test(flavor = "current_thread")]
async fn missing_notes_and_stops() {
    let server = TestServer::start();
    let err = client(&server, None).open("nope").await.err().unwrap();
    assert_eq!(err.kind(), ErrorKind::NotFound);
    server.add_note("n", "x");
    let mut live = client(&server, None).open("n").await.unwrap();
    live.stop();
    loop {
        match live.next_event().await {
            Ok(Event::Stopped(e)) => {
                assert_eq!(e.kind(), ErrorKind::Cancelled);
                break;
            }
            Ok(_) => {}
            Err(e) => panic!("{e}"),
        }
    }
}

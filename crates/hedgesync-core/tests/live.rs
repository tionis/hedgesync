//! The blocking client against the TypeScript stand-in server
//! (test/e2e/server.ts, run with Bun). Skipped when Bun is missing.

#![cfg(feature = "blocking")]

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use hedgesync_core::blocking::{Client, ClientConfig};
use hedgesync_core::{ErrorKind, Event};

struct Server {
    child: Child,
    url: String,
}

impl Server {
    fn start(notes: serde_json::Value) -> Option<Server> {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut child = Command::new("bun")
            .arg("test/e2e/serve.ts")
            .arg(notes.to_string())
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .ok()?;
        let mut line = String::new();
        BufReader::new(child.stdout.as_mut()?).read_line(&mut line).ok()?;
        Some(Server { child, url: line.trim().to_owned() })
    }

    fn client(&self, cookie: Option<&str>) -> Client {
        let mut config = ClientConfig::new(&self.url);
        config.cookie = cookie.map(str::to_owned);
        config.ack_timeout = Duration::from_millis(800);
        Client::new(config).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.child.stdin.take().map(|mut s| s.flush()));
        let _ = self.child.wait();
    }
}

macro_rules! server {
    ($($notes:tt)+) => {
        match Server::start(serde_json::json!($($notes)+)) {
            Some(s) => s,
            None => {
                eprintln!("bun not available; skipping");
                return;
            }
        }
    };
}

/// Read events until `pred` matches one, or fail after 5 s.
fn wait_for(live: &mut hedgesync_core::blocking::LiveSession, pred: impl Fn(&Event) -> bool) -> Event {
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
    let server = server!({ "note": "hello world" });
    let client = server.client(None);
    let mut live = client.open("note").unwrap();
    assert_eq!(live.text(), "hello world");
    assert_eq!(live.note_info().permission, "freely");
    live.set_text("hello brave world").unwrap();
    live.flush(Duration::from_secs(5)).unwrap();
    assert_eq!(client.download("note").unwrap(), "hello brave world");
}

#[test]
fn remote_edits_arrive_with_the_text() {
    let server = server!({ "note": "abc" });
    let client = server.client(None);
    let mut a = client.open("note").unwrap();
    let mut b = client.open("note").unwrap();
    a.set_text("abcd").unwrap();
    a.flush(Duration::from_secs(5)).unwrap();
    wait_for(&mut b, |e| matches!(e, Event::Remote { .. }));
    assert_eq!(b.text(), "abcd");
}

#[test]
fn merge_keeps_concurrent_edits() {
    let server = server!({ "note": "one\ntwo\nthree\n" });
    let client = server.client(None);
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
    let server = server!({ "note": "0123456789" });
    let client = server.client(None);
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
    // The stand-in drops edits on locked notes without telling, like HedgeDoc.
    let server = server!({ "note": { "document": "x", "permission": "locked" } });
    let anonymous = server.client(None);
    let mut live = anonymous.open("note").unwrap();
    assert_eq!(live.set_text("y").unwrap_err().kind(), ErrorKind::Forbidden);

    let signed_in = server.client(Some("connect.sid=good"));
    let mut live = signed_in.open("note").unwrap();
    live.set_text("y").unwrap();
    let err = live.flush(Duration::from_secs(5)).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Forbidden, "{err}");
    // Later calls report the same error, not a generic one.
    assert_eq!(live.next_event(None).unwrap_err(), err);
    assert_eq!(live.set_text("z").unwrap_err(), err);
}

#[test]
fn cancel_from_another_thread_is_prompt() {
    let server = server!({ "note": "x" });
    let client = server.client(None);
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
    let server = server!({});
    let mut config = ClientConfig::new(format!("{}/nothing-here", server.url));
    config.reconnect = None;
    let err = Client::new(config).unwrap().open("note").err().unwrap();
    assert!(matches!(err.kind(), ErrorKind::NotFound | ErrorKind::Transport), "{err:?}");
}

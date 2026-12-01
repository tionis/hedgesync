//! HTTP calls the blocking client runs through hedgesync-core's `api`.

use hedgesync_core::blocking::{Client, ClientConfig, PublicView};
use hedgesync_core::ErrorKind;
use hedgesync_testserver::{NoteSpec, TestServer};

fn client(server: &TestServer, cookie: Option<&str>) -> Client {
    let mut config = ClientConfig::new(server.url());
    config.cookie = cookie.map(str::to_owned);
    Client::new(config).unwrap()
}

#[test]
fn profile_needs_a_signed_in_session() {
    let server = TestServer::start();
    assert_eq!(client(&server, Some("connect.sid=good")).profile().unwrap().id, "u1");
    assert_eq!(client(&server, None).profile().unwrap_err().kind(), ErrorKind::Unauthorized);
}

#[test]
fn public_links_follow_the_alias_or_short_id() {
    let server = TestServer::start();
    let plain = server.add(&NoteSpec { text: "x", ..Default::default() });
    server.add_note("named", "y");
    let c = client(&server, None);
    let url = server.url();
    assert_eq!(c.public_url(&plain.long_id, PublicView::Published).unwrap(), format!("{url}/s/{}", plain.short_id));
    assert_eq!(c.public_url("named", PublicView::Slides).unwrap(), format!("{url}/p/named"));
    assert_eq!(c.public_url("missing", PublicView::Published).unwrap_err().kind(), ErrorKind::NotFound);
}

#[test]
fn pins_in_the_history() {
    let server = TestServer::start();
    server.add_note("a", "# A\n");
    let c = client(&server, Some("connect.sid=good"));
    drop(c.open("a").unwrap());
    c.set_history_pinned("a", true).unwrap();
    assert!(c.history().unwrap()[0].pinned);
    c.set_history_pinned("a", false).unwrap();
    assert!(!c.history().unwrap()[0].pinned);
    assert_eq!(client(&server, None).set_history_pinned("a", true).unwrap_err().kind(), ErrorKind::Unauthorized);
}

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

#[test]
fn unchanged_notes_are_not_downloaded_again() {
    use hedgesync_core::api::Download;
    let server = TestServer::start();
    server.add_note("n", "first");
    let c = client(&server, None);
    let Download::Changed { text, etag } = c.download_if_changed("n", None).unwrap() else { panic!("no text") };
    assert_eq!(text, "first");
    let etag = etag.expect("an ETag");
    assert_eq!(c.download_if_changed("n", Some(&etag)).unwrap(), Download::Unchanged);
    server.edit("n", "second");
    let Download::Changed { text, etag: newer } = c.download_if_changed("n", Some(&etag)).unwrap() else {
        panic!("the change was missed")
    };
    assert_eq!(text, "second");
    assert_ne!(newer.as_deref(), Some(etag.as_str()));
    assert_eq!(c.download_if_changed("missing", Some(&etag)).unwrap_err().kind(), ErrorKind::NotFound);
}

#[test]
fn uploads_round_trip_with_spaces_limits_and_invalid_names() {
    let server = TestServer::start();
    let url = server.add_upload("a b.png", "image/png; charset=binary", b"PNGDATA");
    let name = hedgesync_core::markdown::upload_name(server.url(), &url).expect("upload name");
    assert_eq!(name, "1-a b.png");
    let c = client(&server, None);
    let got = c.run(c.api().download_upload(&name, Some(16))).unwrap();
    assert_eq!(got.data, b"PNGDATA");
    assert_eq!(got.content_type.as_deref(), Some("image/png"));
    assert_eq!(c.run(c.api().download_upload(&name, Some(3))).unwrap_err().kind(), ErrorKind::TooLarge);
    assert_eq!(c.run(c.api().download_upload("..", Some(16))).unwrap_err().kind(), ErrorKind::Protocol);
    assert_eq!(c.run(c.api().download_upload("missing.png", Some(16))).unwrap_err().kind(), ErrorKind::NotFound);
}

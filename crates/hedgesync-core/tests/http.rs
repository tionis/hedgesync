//! The blocking client's HTTP operations against the stand-in server.

#![cfg(feature = "blocking")]

mod common;

use hedgesync_core::blocking::CreateNote;
use hedgesync_core::ErrorKind;

const OWNER: Option<&str> = Some("connect.sid=good");

#[test]
fn create_download_and_resolve() {
    let server = server!({});
    let client = server.client(OWNER);
    let note = client.create(&CreateNote { text: "# Created\n", ..Default::default() }).unwrap();
    assert_eq!(note.server_url, server.url);
    assert_eq!(client.download(&note.note_id).unwrap(), "# Created\n");

    let identity = client.resolve(&note.note_id).unwrap();
    assert_eq!(identity.public_id, format!("short-{}", note.note_id));
    assert_eq!(identity.created, "2026-01-01T00:00:00.000Z");
    assert_eq!(client.resolve("nope").unwrap_err().kind(), ErrorKind::NotFound);
}

#[test]
fn create_with_alias_and_permission() {
    let server = server!({});
    let client = server.client(OWNER);
    let note = client
        .create(&CreateNote { text: "x", alias: Some("my note"), permission: Some("private") })
        .unwrap();
    assert_eq!(note.note_id, "my note");
    assert_eq!(note.url(), format!("{}/my%20note", server.url));
    // Private now: the owner sees it, an anonymous session may not.
    assert!(client.resolve("my note").is_ok());
    assert_eq!(server.client(None).resolve("my note").unwrap_err().kind(), ErrorKind::Forbidden);
}

#[test]
fn only_the_owner_changes_permission_or_deletes() {
    let server = server!({});
    let owner = server.client(OWNER);
    let note = owner.create(&CreateNote { text: "x", ..Default::default() }).unwrap();

    let anonymous = server.client(None);
    assert_eq!(anonymous.set_permission(&note.note_id, "locked").unwrap_err().kind(), ErrorKind::Unauthorized);
    assert_eq!(anonymous.delete(&note.note_id).unwrap_err().kind(), ErrorKind::Unauthorized);
    // A session the client believes signed in, but not the owner's:
    // HedgeDoc ignores the request without a word.
    let stranger = server.client(Some("connect.sid=other"));
    assert_eq!(stranger.set_permission(&note.note_id, "locked").unwrap_err().kind(), ErrorKind::Forbidden);
    assert_eq!(stranger.delete(&note.note_id).unwrap_err().kind(), ErrorKind::Forbidden);

    owner.set_permission(&note.note_id, "locked").unwrap();
    owner.delete(&note.note_id).unwrap();
    assert_eq!(owner.resolve(&note.note_id).unwrap_err().kind(), ErrorKind::NotFound);
}

#[test]
fn info_and_revisions() {
    let server = server!({ "n": { "document": "now", "permission": "freely",
        "revisions": [{ "time": 1000, "content": "then" }, { "time": 2000, "content": "now" }] } });
    let client = server.client(None);
    let info = client.info("n").unwrap();
    assert_eq!(info.title, "n");
    assert_eq!(info.update_time.as_deref(), Some("2026-01-02T00:00:00.000Z"));
    let revisions = client.revisions("n").unwrap();
    assert_eq!(revisions.iter().map(|r| r.time).collect::<Vec<_>>(), [1000, 2000]);
    assert_eq!(client.revision("n", 1000).unwrap(), "then");
    assert_eq!(client.info("missing").unwrap_err().kind(), ErrorKind::NotFound);
}

#[test]
fn history_and_export_need_a_session() {
    let server = server!({ "a": "# Alpha\n" });
    let owner = server.client(OWNER);
    // Visiting a note while signed in puts it into the history.
    drop(owner.open("a").unwrap());
    let history = owner.history().unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!((history[0].id.as_str(), history[0].title.as_str()), ("a", "Alpha"));
    assert!(owner.export().unwrap().starts_with(b"PK"));

    let anonymous = server.client(None);
    assert_eq!(anonymous.history().unwrap_err().kind(), ErrorKind::Unauthorized);
    assert_eq!(anonymous.export().unwrap_err().kind(), ErrorKind::Unauthorized);
}

#[test]
fn notes_over_the_limit_are_refused() {
    let server = server!({ "big": "0123456789" });
    let mut config = hedgesync_core::blocking::ClientConfig::new(&server.url);
    config.max_note_len = Some(5);
    let client = hedgesync_core::blocking::Client::new(config).unwrap();
    assert_eq!(client.download("big").unwrap_err().kind(), ErrorKind::TooLarge);
    assert_eq!(client.open("big").err().unwrap().kind(), ErrorKind::TooLarge);
}

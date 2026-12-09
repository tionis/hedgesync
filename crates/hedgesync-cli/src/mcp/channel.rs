//! A Claude Code channel: requests people write into notes reach the agent
//! session this server runs in, without the agent polling.
//!
//! For each note given with `--channel`, a watcher finds requests the way
//! `hedgesync assistant` does (a paragraph mentioning `@name`, or matching
//! a pattern, once typing pauses; only from allowed users), claims each
//! with a placeholder reply quote right below it, and pushes it to the
//! client as a `notifications/claude/channel` event. The agent answers
//! with the `reply` tool, which fills in the placeholder. The note stays
//! the state: a request with a reply quote below it is handled, and
//! deleting the reply asks again.
//!
//! Claude Code shows the event to the model as
//! `<channel source="hedgesync" note="..." request_id="..." from="...">`
//! (see <https://code.claude.com/docs/en/channels-reference>). Other
//! clients ignore the notification.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hedgesync_core::note_ref::NoteRef;
use rmcp::model::{CustomNotification, ServerNotification};
use rmcp::service::Peer;
use rmcp::RoleServer;
use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::context::Context;
use crate::note_assistant::{Ask, Assistant, Options, Report, Responder};

/// The notification method of Claude Code channels.
pub const METHOD: &str = "notifications/claude/channel";
/// How long a claimed request waits for the agent's reply.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30 * 60);

pub struct ChannelOptions {
    pub notes: Vec<NoteRef>,
    /// The name people mention (`@name`), also the reply quote's label.
    pub name: String,
    /// Only requests by these users (lower-case display names).
    pub allow: Option<Vec<String>>,
    /// Also paragraphs matching this.
    pub pattern: Option<regex::Regex>,
    pub settle: Duration,
    pub hold: Duration,
    /// Log on stderr why requests wait or are taken.
    pub debug: bool,
    /// Who answers from where, after the name in reply quotes.
    pub via: Option<String>,
}

struct Pending {
    /// `Ask::key`: the placeholder's marker.
    key: String,
    note: String,
    request: String,
    chunks: mpsc::UnboundedSender<String>,
    done: oneshot::Sender<Result<(), String>>,
}

/// Requests waiting for the agent's reply, by id.
#[derive(Default)]
pub struct Replies {
    pending: Mutex<HashMap<String, Pending>>,
    next: AtomicU64,
}

/// What the tools and instructions know of the channel.
#[derive(Clone)]
pub struct ChannelInfo {
    pub replies: Arc<Replies>,
    pub notes: Vec<String>,
    pub name: String,
}

impl Replies {
    fn add(&self, note: &str, ask: Ask) -> String {
        let id = format!("r{}", self.next.fetch_add(1, Ordering::SeqCst) + 1);
        let pending =
            Pending { key: ask.key, note: note.to_owned(), request: ask.request, chunks: ask.chunks, done: ask.done };
        self.pending.lock().unwrap().insert(id.clone(), pending);
        id
    }

    /// The id of the request with this key.
    fn id_of(&self, key: &str) -> Option<String> {
        self.pending.lock().unwrap().iter().find(|(_, p)| p.key == key).map(|(id, _)| id.clone())
    }

    /// Forgets the request with this key (deleted from the note); its id.
    fn withdraw(&self, key: &str) -> Option<String> {
        let id = self.id_of(key)?;
        self.pending.lock().unwrap().remove(&id);
        Some(id)
    }

    /// Answers a request: its placeholder in the note becomes `text`. Not
    /// `last`: interim text (progress), the request stays open.
    pub fn reply(&self, id: &str, text: &str, last: bool) -> Result<String, String> {
        if !last {
            let mut pending = self.pending.lock().unwrap();
            if let Some(p) = pending.get(id) {
                return match p.chunks.send(text.to_owned()) {
                    Ok(()) => Ok(format!(
                        "Shown in {} as interim text; call reply again with the answer (final defaults to true).",
                        p.note
                    )),
                    Err(_) => {
                        let note = p.note.clone();
                        pending.remove(id);
                        Err(format!(
                            "The request in {note} is no longer waiting (its placeholder was deleted, or the note closed)."
                        ))
                    }
                };
            }
        }
        let p = self.pending.lock().unwrap().remove(id);
        let Some(p) = p else {
            let mut waiting: Vec<String> = self.pending.lock().unwrap().keys().cloned().collect();
            waiting.sort();
            return Err(if waiting.is_empty() {
                format!("No request \"{id}\" is waiting for a reply (it was answered, timed out, or its placeholder was deleted); none are waiting now.")
            } else {
                format!("No request \"{id}\" is waiting for a reply. Waiting: {}.", waiting.join(", "))
            });
        };
        if p.chunks.send(text.to_owned()).is_err() {
            return Err(format!(
                "The request in {} is no longer waiting (someone deleted its placeholder, or the note closed).",
                p.note
            ));
        }
        drop(p.chunks);
        let _ = p.done.send(Ok(()));
        let short: String = p.request.chars().take(60).collect();
        Ok(format!("Replied in {} below \"{short}\".", p.note))
    }
}

/// The event's content and meta (keys: identifiers only, or Claude Code
/// drops them).
fn event(note: &str, id: &str, request: &str, user: Option<&str>) -> serde_json::Value {
    let by = user.map(|u| format!(" by {u}")).unwrap_or_default();
    let content = format!(
        "{request}\n\n(Written{by} in {note}. Do what it asks, then answer with the reply tool, request_id \"{id}\": \
your answer replaces the placeholder below the request.)"
    );
    json!({
        "content": content,
        "meta": { "note": note, "request_id": id, "from": user.unwrap_or("unknown") },
    })
}

async fn notify(peer: &Peer<RoleServer>, params: serde_json::Value) {
    let n = CustomNotification::new(METHOD, Some(params));
    let _ = peer.send_notification(ServerNotification::CustomNotification(n)).await;
}

/// Watches the notes; stops (leaving no placeholder behind) when `stop`
/// fires.
pub fn start(
    ctx: &Context,
    options: ChannelOptions,
    replies: Arc<Replies>,
    peer: Peer<RoleServer>,
    stop: CancellationToken,
) -> Vec<JoinHandle<()>> {
    let options = Arc::new(options);
    options
        .notes
        .clone()
        .into_iter()
        .map(|note| {
            let (ctx, options, replies, peer, stop) =
                (ctx.clone(), options.clone(), replies.clone(), peer.clone(), stop.clone());
            tokio::spawn(async move { watch(ctx, note, options, replies, peer, stop).await })
        })
        .collect()
}

async fn watch(
    ctx: Context,
    note: NoteRef,
    options: Arc<ChannelOptions>,
    replies: Arc<Replies>,
    peer: Peer<RoleServer>,
    stop: CancellationToken,
) {
    let url = note.url();
    let say = |text: String| {
        let peer = peer.clone();
        let url = url.clone();
        async move { notify(&peer, json!({ "content": text, "meta": { "note": url } })).await }
    };
    let mut live = match ctx.open_async_for_edit(&note).await {
        Ok(l) => l,
        Err(e) => return say(format!("hedgesync could not open {url} to listen for requests: {}", e.message)).await,
    };
    let (asks, mut incoming) = mpsc::unbounded_channel::<Ask>();
    let forward = {
        let (replies, peer, url) = (replies.clone(), peer.clone(), url.clone());
        tokio::spawn(async move {
            while let Some(ask) = incoming.recv().await {
                let (request, user) = (ask.request.clone(), ask.user.clone());
                let id = replies.add(&url, ask);
                notify(&peer, event(&url, &id, &request, user.as_deref())).await;
            }
        })
    };
    let mut runner = Assistant::new(Options {
        name: options.name.clone(),
        pattern: options.pattern.clone(),
        instructions: None,
        context: Vec::new(),
        responder: Responder::External { asks, timeout: REPLY_TIMEOUT },
        url: url.clone(),
        settle: options.settle,
        hold: options.hold,
        allow: options.allow.clone(),
        answer_existing: false,
        update: Duration::from_millis(300),
        memory: None,
        debug: options.debug,
        via: options.via.clone(),
    });
    // Edits to a request after it was pushed reach the session too.
    let mut follow = {
        let (replies, peer, url) = (replies.clone(), peer.clone(), url.clone());
        move |r: Report| {
            let content = match r {
                Report::Updated { key, request, user } => replies.id_of(&key).map(|id| {
                    let by = user.map(|u| format!(" by {u}")).unwrap_or_default();
                    (
                        id.clone(),
                        format!(
                            "{request}\n\n(Request {id} in {url} was edited{by} and now reads as above. Answer this version with the reply tool, request_id \"{id}\".)"
                        ),
                    )
                }),
                Report::Withdrawn { key } => replies.withdraw(&key).map(|id| {
                    (id.clone(), format!("Request {id} in {url} was deleted by its author: stop working on it, no reply needed."))
                }),
                _ => None,
            };
            if let Some((id, content)) = content {
                let (peer, url) = (peer.clone(), url.clone());
                tokio::spawn(async move {
                    notify(&peer, json!({ "content": content, "meta": { "note": url, "request_id": id } })).await
                });
            }
        }
    };
    let ended = runner.run(&mut live, stop.clone(), &mut follow).await;
    let _ = live.flush(Duration::from_secs(5)).await;
    live.stop();
    forward.abort();
    if !stop.is_cancelled() {
        let why = match ended {
            Ok(_) => "the note was deleted".to_owned(),
            Err(e) => format!("the connection was lost ({e})"),
        };
        say(format!("hedgesync stopped listening for requests in {url}: {why}.")).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_and_replies() {
        let e = event("https://md.example.com/a", "r1", "@claude hi", Some("Alice"));
        assert_eq!(e["meta"]["from"], "Alice");
        assert!(e["content"]
            .as_str()
            .unwrap()
            .starts_with("@claude hi\n\n(Written by Alice in https://md.example.com/a."));

        let replies = Replies::default();
        let (chunks, mut got) = mpsc::unbounded_channel();
        let (done, outcome) = oneshot::channel();
        let id = replies.add("u", Ask { key: "k".into(), request: "q".into(), user: None, chunks, done });
        assert_eq!(replies.id_of("k").as_deref(), Some("r1"));
        assert!(replies.reply("r9", "x", true).unwrap_err().contains("Waiting: r1."));
        assert!(replies.reply(&id, "working on it", false).unwrap().contains("interim"));
        assert_eq!(replies.reply(&id, "answer", true).unwrap(), "Replied in u below \"q\".");
        assert_eq!(got.try_recv().unwrap(), "working on it");
        assert_eq!(got.try_recv().unwrap(), "answer");
        assert!(got.try_recv().is_err());
        assert_eq!(outcome.blocking_recv().unwrap(), Ok(()));
        assert!(replies.reply(&id, "again", true).unwrap_err().contains("none are waiting"));

        // A dead interim reply removes the dropped request from pending.
        let (chunks, got) = mpsc::unbounded_channel();
        let (done, _) = oneshot::channel();
        let dead = replies.add("u", Ask { key: "k2".into(), request: "q2".into(), user: None, chunks, done });
        drop(got);
        assert!(replies.reply(&dead, "still working", false).unwrap_err().contains("no longer waiting"));
        assert!(replies.reply("r99", "x", true).unwrap_err().contains("none are waiting"));
    }
}

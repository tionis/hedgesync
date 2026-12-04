//! The HedgeDoc 1 protocol core of hedgesync.
//!
//! - [`operation`]: ot.js text operations (UTF-16 offsets on the wire,
//!   Rust strings at the API).
//! - [`diff`], [`merge`]: minimal edits and conditional writes as pure functions.
//! - [`session`]: the realtime session as a sans-IO state machine; no
//!   network, clock or runtime inside.
//! - [`blocking`] (feature `blocking`): a blocking client on reqwest and
//!   tungstenite that drives the session.

pub mod api;
pub mod cookie_store;
pub mod diff;
mod doc;
pub mod error;
pub mod links;
pub mod markdown;
pub mod merge;
pub mod note_ref;
pub mod operation;
pub mod presence;
pub mod session;
pub mod socketio;
pub mod text;
pub mod translate;

#[cfg(feature = "blocking")]
pub mod blocking;
#[cfg(any(feature = "blocking", feature = "tokio"))]
mod proxy;
#[cfg(feature = "tokio")]
pub mod tokio_client;
#[cfg(any(feature = "blocking", feature = "tokio"))]
mod transport;
#[cfg(any(feature = "blocking", feature = "tokio"))]
pub use transport::ClientConfig;

pub use error::{Error, ErrorKind, Result};
pub use merge::{Granularity, Merge};
pub use operation::TextOperation;
pub use presence::{Cursor, User};
pub use session::{Action, Event, Session, SessionConfig, Timestamp};

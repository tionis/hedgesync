//! Engine.IO 4 / Socket.IO 5 text packets over a websocket, the subset
//! HedgeDoc 1.10.4+ uses: the default namespace, JSON events, no binary.

use serde_json::Value;

/// One websocket text frame, decoded.
#[derive(Debug, Clone, PartialEq)]
pub enum Packet {
    /// Engine.IO open: the server's ping interval and timeout (ms).
    Open {
        ping_interval: u64,
        ping_timeout: u64,
    },
    /// Engine.IO close.
    Close,
    Ping,
    Pong,
    /// Socket.IO connected to the namespace, with the socket's ID (which
    /// HedgeDoc uses as this connection's user ID).
    Connected(Option<String>),
    /// Socket.IO connect refused (the server's message).
    ConnectError(String),
    /// Socket.IO disconnect from the server side.
    Disconnect,
    /// Socket.IO event: name and arguments.
    Event(String, Vec<Value>),
    /// Anything else (acks, binary, noop): ignored.
    Other,
}

pub fn decode(frame: &str) -> Result<Packet, String> {
    let mut chars = frame.chars();
    let Some(eio) = chars.next() else { return Err("empty frame".into()) };
    let rest = chars.as_str();
    match eio {
        '0' => {
            let v: Value = serde_json::from_str(rest).map_err(|e| format!("bad open packet: {e}"))?;
            Ok(Packet::Open {
                ping_interval: v["pingInterval"].as_u64().unwrap_or(25_000),
                ping_timeout: v["pingTimeout"].as_u64().unwrap_or(20_000),
            })
        }
        '1' => Ok(Packet::Close),
        '2' => Ok(Packet::Ping),
        '3' => Ok(Packet::Pong),
        '4' => decode_socketio(rest),
        _ => Ok(Packet::Other),
    }
}

fn decode_socketio(s: &str) -> Result<Packet, String> {
    let mut chars = s.chars();
    let Some(kind) = chars.next() else { return Err("empty socket.io packet".into()) };
    let mut rest = chars.as_str();
    // Namespace other than "/" is written as "/nsp,"; HedgeDoc uses "/" only.
    if rest.starts_with('/') {
        match rest.find(',') {
            Some(i) => rest = &rest[i + 1..],
            None => rest = "",
        }
    }
    // Optional ack id.
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    rest = &rest[digits..];
    match kind {
        '0' => {
            let v: Value = serde_json::from_str(rest).unwrap_or(Value::Null);
            Ok(Packet::Connected(v["sid"].as_str().map(str::to_owned)))
        }
        '1' => Ok(Packet::Disconnect),
        '2' => {
            let v: Value = serde_json::from_str(rest).map_err(|e| format!("bad event payload: {e}"))?;
            let Value::Array(mut items) = v else { return Err("event payload is not an array".into()) };
            if items.is_empty() {
                return Err("event without a name".into());
            }
            let Value::String(name) = items.remove(0) else { return Err("event name is not a string".into()) };
            Ok(Packet::Event(name, items))
        }
        '4' => {
            let v: Value = serde_json::from_str(rest).unwrap_or(Value::Null);
            let message = v["message"].as_str().map(str::to_owned).unwrap_or_else(|| rest.to_owned());
            Ok(Packet::ConnectError(message))
        }
        _ => Ok(Packet::Other),
    }
}

pub const PONG: &str = "3";
pub const CONNECT: &str = "40";

/// Encode an event for the default namespace.
pub fn event(name: &str, args: &[Value]) -> String {
    let mut items = Vec::with_capacity(args.len() + 1);
    items.push(Value::from(name));
    items.extend_from_slice(args);
    format!("42{}", Value::Array(items))
}

/// The websocket URL of a note's realtime channel on `server_url` (http or
/// https, optionally under a path prefix).
pub fn socket_url(server_url: &str, note_id: &str) -> String {
    let base = server_url.trim_end_matches('/');
    let base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_owned()
    };
    format!("{base}/socket.io/?noteId={}&EIO=4&transport=websocket", percent_encode(note_id))
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decodes_packets() {
        assert_eq!(
            decode(r#"0{"sid":"x","pingInterval":100,"pingTimeout":50}"#).unwrap(),
            Packet::Open { ping_interval: 100, ping_timeout: 50 }
        );
        assert_eq!(decode("2").unwrap(), Packet::Ping);
        assert_eq!(decode(r#"40{"sid":"y"}"#).unwrap(), Packet::Connected(Some("y".into())));
        assert_eq!(decode("40").unwrap(), Packet::Connected(None));
        assert_eq!(decode(r#"42["ack",3]"#).unwrap(), Packet::Event("ack".into(), vec![json!(3)]));
        assert_eq!(decode(r#"44{"message":"AUTH failed"}"#).unwrap(), Packet::ConnectError("AUTH failed".into()));
    }

    #[test]
    fn encodes() {
        assert_eq!(event("operation", &[json!(1), json!([1, "a"]), Value::Null]), r#"42["operation",1,[1,"a"],null]"#);
        assert_eq!(
            socket_url("https://md.example/pad/", "a b"),
            "wss://md.example/pad/socket.io/?noteId=a%20b&EIO=4&transport=websocket"
        );
    }
}

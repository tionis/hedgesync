//! The test server as a process, for tests outside Rust (the WASM binding
//! in Node).
//!
//! Usage: `hedgesync-testserver [NOTES]`, where NOTES is JSON mapping each
//! alias to its text, or to `{"document", "permission", "owner", "drop"}`
//! (`drop`: silently drop every edit, as HedgeDoc does where the session
//! may not write). Prints the URL on the first line of stdout and runs
//! until stdin closes.

use std::io::{Read, Write};

use hedgesync_testserver::{NoteSpec, TestServer};
use serde_json::Value;

fn main() {
    let notes: Value = match std::env::args().nth(1) {
        Some(arg) => serde_json::from_str(&arg).unwrap_or_else(|e| {
            eprintln!("hedgesync-testserver: NOTES is not JSON: {e}");
            std::process::exit(2)
        }),
        None => Value::Object(Default::default()),
    };
    let server = TestServer::start();
    for (alias, spec) in notes.as_object().into_iter().flatten() {
        let field = |name| spec.get(name).and_then(Value::as_str);
        let text = spec.as_str().or_else(|| field("document")).unwrap_or("");
        server.add(&NoteSpec {
            alias: Some(alias),
            text,
            permission: field("permission").unwrap_or("freely"),
            owner: field("owner"),
        });
        if spec.get("drop").and_then(Value::as_bool) == Some(true) {
            server.drop_operations(alias, true);
        }
    }
    println!("{}", server.url());
    std::io::stdout().flush().ok();
    // Until stdin closes.
    std::io::stdin().read_to_end(&mut Vec::new()).ok();
}

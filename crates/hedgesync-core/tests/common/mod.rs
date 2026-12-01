//! The TypeScript stand-in server (test/e2e/server.ts, run with Bun).

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use hedgesync_core::blocking::{Client, ClientConfig};

pub struct Server {
    child: Child,
    pub url: String,
}

impl Server {
    pub fn start(notes: serde_json::Value) -> Option<Server> {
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

    pub fn client(&self, cookie: Option<&str>) -> Client {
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

#[macro_export]
macro_rules! server {
    ($($notes:tt)+) => {
        match common::Server::start(serde_json::json!($($notes)+)) {
            Some(s) => s,
            None => {
                eprintln!("bun not available; skipping");
                return;
            }
        }
    };
}


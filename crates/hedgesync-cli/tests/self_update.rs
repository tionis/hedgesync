//! `hedgesync self-update` against a fake release server.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use axum::extract::Path as UrlPath;
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use serde_json::Value;
use sha2::{Digest, Sha256};

const NEW: &str = "#!/bin/sh\necho 9.9.9\n";
const ASSETS: [&str; 4] =
    ["hedgesync-linux-x64", "hedgesync-linux-arm64", "hedgesync-darwin-x64", "hedgesync-darwin-arm64"];

/// Releases: v9.9.9 (good) and v8.0.0 (its checksum does not match).
fn releases() -> String {
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}/releases", std_listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            let app = axum::Router::new()
                .route(
                    "/releases/latest",
                    get(|| async { (StatusCode::FOUND, [(header::LOCATION, "/releases/tag/v9.9.9")]).into_response() }),
                )
                .route(
                    "/releases/download/{tag}/{file}",
                    get(|UrlPath((tag, file)): UrlPath<(String, String)>| async move {
                        let sum: String = Sha256::digest(NEW).iter().map(|b| format!("{b:02x}")).collect();
                        let sum = if tag == "v8.0.0" { "0".repeat(64) } else { sum };
                        if file == "checksums.txt" {
                            ASSETS.iter().map(|a| format!("{sum}  {a}\n")).collect::<String>().into_response()
                        } else if ASSETS.contains(&file.as_str()) {
                            NEW.into_response()
                        } else {
                            StatusCode::NOT_FOUND.into_response()
                        }
                    }),
                );
            let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });
    base
}

/// A copy of the binary outside target/, so it counts as a release binary.
fn installed(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hedgesync-self-update-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("hedgesync");
    std::fs::copy(env!("CARGO_BIN_EXE_hedgesync"), &bin).unwrap();
    bin
}

fn run(bin: &Path, releases: &str, args: &[&str]) -> Output {
    Command::new(bin).args(args).env("HEDGESYNC_RELEASES_URL", releases).output().unwrap()
}

#[test]
fn updates_a_release_binary() {
    let releases = releases();
    let bin = installed("update");
    let out = run(&bin, &releases, &["--json", "self-update", "--check"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["latest"], "9.9.9");
    assert_eq!(v["updateAvailable"], true);
    assert_eq!(v["install"], "binary");

    // A checksum mismatch changes nothing.
    let out = run(&bin, &releases, &["self-update", "--to", "8.0.0"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Checksum mismatch"));
    assert_eq!(run(&bin, &releases, &["--version"]).stdout, format!("{}\n", env!("CARGO_PKG_VERSION")).as_bytes());

    let out = run(&bin, &releases, &["self-update"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(std::fs::read_to_string(&bin).unwrap(), NEW);
    assert_eq!(run(&bin, &releases, &["--version"]).stdout, b"9.9.9\n");
    // Nothing left next to it.
    assert_eq!(std::fs::read_dir(bin.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn leaves_cargo_builds_alone() {
    let releases = releases();
    let out = run(Path::new(env!("CARGO_BIN_EXE_hedgesync")), &releases, &["self-update"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("built with cargo"));
}

//! self-update: replace this binary with the latest release.
//!
//! Downloads the release's binary for this platform, checks it against the
//! release's checksums.txt, runs it once (`--version`), then puts it in
//! place of the running one. Builds from source (cargo) are left to cargo.

use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Args;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::context::Context;
use crate::error::{CliError, Result};

pub const RELEASES_URL: &str = "https://github.com/tionis/hedgesync/releases";
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Update hedgesync to the latest release
#[derive(Args)]
#[command(
    visible_alias = "upgrade",
    after_help = "Finds the latest release on GitHub, downloads the binary for this platform,
checks it against the release's checksums.txt, runs it once, then replaces
this one (keep write access to where it lives). A hedgesync built with cargo
is left alone: update it with cargo install.

The Neovim plugin follows: hedgesync edit updates an installed copy the next
time it runs (or run hedgesync editor nvim install).

ENVIRONMENT:
  HEDGESYNC_RELEASES_URL   Where releases are (default https://github.com/tionis/hedgesync/releases)"
)]
pub struct SelfUpdate {
    /// Only say whether an update is available
    #[arg(long)]
    check: bool,
    /// Install this version instead (also older ones)
    #[arg(long, value_name = "VERSION")]
    to: Option<String>,
    /// Install even if it is the running version
    #[arg(short, long)]
    force: bool,
}

#[derive(Debug, PartialEq)]
pub enum Install {
    Binary(PathBuf),
    /// Built with cargo, in a checkout's target directory or by cargo install.
    Cargo(PathBuf),
}

impl Install {
    fn kind(&self) -> &'static str {
        match self {
            Install::Binary(_) => "binary",
            Install::Cargo(_) => "cargo",
        }
    }
}

/// How the binary at `exe` was installed.
pub fn install_kind(exe: &Path, cargo_home: Option<&Path>) -> Install {
    let parts: Vec<_> = exe.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    let is_profile = |p: &str| matches!(p, "debug" | "release" | "dist");
    let in_target = parts.windows(2).any(|w| w[0] == "target" && is_profile(&w[1]))
        || parts.windows(3).any(|w| w[0] == "target" && is_profile(&w[2]));
    let cargo_bin = cargo_home.is_some_and(|h| exe.parent() == Some(&h.join("bin")));
    if in_target || cargo_bin {
        Install::Cargo(exe.to_owned())
    } else {
        Install::Binary(exe.to_owned())
    }
}

/// The release asset for a platform, named as the TypeScript releases were
/// (so their self-update finds the Rust binary). Linux binaries are static.
pub fn asset_name(os: &str, arch: &str) -> std::result::Result<String, String> {
    let arch = match arch {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => return Err(format!("No release binary for {other}")),
    };
    match (os, arch) {
        ("windows", "x64") => Ok("hedgesync-windows-x64.exe".into()),
        ("windows", _) => Err("No release binary for Windows on arm64".into()),
        ("linux" | "macos", _) => Ok(format!("hedgesync-{}-{arch}", if os == "macos" { "darwin" } else { os })),
        (other, _) => Err(format!("No release binary for {other}")),
    }
}

/// Compares versions (1.2.3, 1.2.3-beta.1); a release is newer than its
/// prereleases, prereleases compare with numbers as numbers.
pub fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let split = |v: &str| {
        let v = v.strip_prefix('v').unwrap_or(v);
        let (main, pre) = v.split_once('-').map_or((v, None), |(m, p)| (m, Some(p.to_owned())));
        let nums: Vec<u64> = main.split('.').map(|n| n.parse().unwrap_or(0)).collect();
        (nums, pre)
    };
    let ((x, xp), (y, yp)) = (split(a), split(b));
    for i in 0..3 {
        let d = x.get(i).unwrap_or(&0).cmp(y.get(i).unwrap_or(&0));
        if d != Ordering::Equal {
            return d;
        }
    }
    match (xp, yp) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(p), Some(q)) => compare_prerelease(&p, &q),
    }
}

/// Dot-separated parts; numeric parts as numbers.
fn compare_prerelease(a: &str, b: &str) -> std::cmp::Ordering {
    let (mut x, mut y) = (a.split('.'), b.split('.'));
    loop {
        match (x.next(), y.next()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(p), Some(q)) => {
                let d = match (p.parse::<u64>(), q.parse::<u64>()) {
                    (Ok(m), Ok(n)) => m.cmp(&n),
                    _ => p.cmp(q),
                };
                if d != std::cmp::Ordering::Equal {
                    return d;
                }
            }
        }
    }
}

/// The sha256 for `asset` in a checksums.txt (sha256sum format).
pub fn checksum_for(checksums: &str, asset: &str) -> Option<String> {
    checksums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let (hash, name) = (parts.next()?, parts.next()?);
        (hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()) && name.trim_start_matches('*') == asset)
            .then(|| hash.to_ascii_lowercase())
    })
}

fn client(redirects: bool) -> Result<reqwest::blocking::Client> {
    let policy = if redirects { reqwest::redirect::Policy::default() } else { reqwest::redirect::Policy::none() };
    reqwest::blocking::Client::builder()
        .user_agent(format!("hedgesync/{VERSION}"))
        .timeout(Duration::from_secs(300))
        .redirect(policy)
        .build()
        .map_err(|e| CliError::new(format!("Could not start the HTTP client: {e}")))
}

/// The latest release's version, from where /releases/latest redirects to.
fn latest_version(releases: &str) -> Result<String> {
    let url = format!("{releases}/latest");
    let resp = client(false)?.get(&url).send().map_err(|e| CliError::new(format!("Could not reach {url}: {e}")))?;
    let tag = resp
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|l| l.to_str().ok())
        .and_then(|l| l.rsplit_once("/tag/"))
        .map(|(_, t)| t.split(['?', '#']).next().unwrap_or(t).trim_start_matches('v').to_owned())
        .filter(|t| !t.is_empty() && !t.contains('/'));
    tag.ok_or_else(|| {
        CliError::new(format!("Could not find the latest release at {url} (HTTP {})", resp.status().as_u16()))
    })
}

fn download(url: &str) -> Result<Vec<u8>> {
    let fail = |e: String| CliError::new(format!("Download failed: {url} ({e})"));
    let resp = client(true)?.get(url).send().map_err(|e| fail(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(fail(format!("HTTP {}", resp.status().as_u16())));
    }
    Ok(resp.bytes().map_err(|e| fail(e.to_string()))?.to_vec())
}

fn io_error(target: &Path, e: std::io::Error) -> CliError {
    if e.kind() == std::io::ErrorKind::PermissionDenied {
        CliError::new(format!("No permission to replace {}", target.display()))
            .hint("Run it with the rights to write there (e.g. sudo hedgesync self-update).")
    } else {
        CliError::new(format!("Could not replace {}: {e}", target.display()))
    }
}

/// Downloads `version`'s binary, checks it and puts it in place of `target`.
fn replace_binary(target: &Path, version: &str, releases: &str, asset: &str) -> Result<usize> {
    let base = format!("{releases}/download/v{version}");
    let binary = download(&format!("{base}/{asset}"))?;
    let checksums = String::from_utf8_lossy(&download(&format!("{base}/checksums.txt"))?).into_owned();
    let expected = checksum_for(&checksums, asset)
        .ok_or_else(|| CliError::new(format!("checksums.txt of v{version} has no entry for {asset}")))?;
    let actual: String = Sha256::digest(&binary).iter().map(|b| format!("{b:02x}")).collect();
    if actual != expected {
        return Err(CliError::new(format!(
            "Checksum mismatch for {asset}: expected {expected}, got {actual}. Nothing was changed."
        )));
    }
    // Next to the target, so the rename stays on one file system.
    let dir = target.parent().unwrap_or(Path::new("."));
    let name = target.file_name().map_or("hedgesync".into(), |n| n.to_string_lossy().into_owned());
    let fresh = dir.join(format!(".{name}.new-{}", std::process::id()));
    struct Cleanup<'a>(&'a Path);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0);
        }
    }
    std::fs::write(&fresh, &binary).map_err(|e| io_error(target, e))?;
    let _cleanup = Cleanup(&fresh);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fresh, std::fs::Permissions::from_mode(0o755)).map_err(|e| io_error(target, e))?;
    }
    let ran = std::process::Command::new(&fresh).arg("--version").output();
    let said = ran.as_ref().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned()).unwrap_or_default();
    if !ran.as_ref().is_ok_and(|o| o.status.success()) || said != version {
        let why = match &ran {
            Err(e) => e.to_string(),
            Ok(o) => format!("exit {}, said \"{said}\"", o.status.code().unwrap_or(-1)),
        };
        return Err(CliError::new(format!("The downloaded binary does not run here ({why}). Nothing was changed.")));
    }
    if cfg!(windows) {
        // A running .exe cannot be overwritten, but it can be renamed.
        let old = target.with_extension("exe.old");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(target, &old).map_err(|e| io_error(target, e))?;
        if let Err(e) = std::fs::rename(&fresh, target) {
            let _ = std::fs::rename(&old, target);
            return Err(io_error(target, e));
        }
    } else {
        std::fs::rename(&fresh, target).map_err(|e| io_error(target, e))?;
    }
    Ok(binary.len())
}

impl SelfUpdate {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let releases = std::env::var("HEDGESYNC_RELEASES_URL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| RELEASES_URL.into())
            .trim_end_matches('/')
            .to_owned();
        let exe = std::env::current_exe()
            .and_then(|p| p.canonicalize())
            .map_err(|e| CliError::new(format!("Could not find this binary: {e}")))?;
        let cargo_home = std::env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .or_else(|| std::env::var_os("USERPROFILE"))
                    .map(|h| PathBuf::from(h).join(".cargo"))
            })
            .and_then(|p| p.canonicalize().ok());
        let install = install_kind(&exe, cargo_home.as_deref());
        if cfg!(windows) {
            // What an earlier update left behind, once it no longer runs.
            let _ = std::fs::remove_file(exe.with_extension("exe.old"));
        }
        let pinned = self.to.as_deref().map(|v| v.trim_start_matches('v').to_owned());
        let target = match &pinned {
            Some(v) => v.clone(),
            None => latest_version(&releases)?,
        };
        let newer = compare_versions(&target, VERSION).is_gt();
        let wanted = self.force || if pinned.is_some() { target != VERSION } else { newer };

        if self.check {
            ctx.result(
                json!({ "current": VERSION, "latest": target, "updateAvailable": newer, "install": install.kind() }),
                || {
                    if newer {
                        ctx.info(&format!(
                            "{} (this is {VERSION}): hedgesync self-update",
                            ctx.paint("36", &format!("hedgesync {target} is available"))
                        ));
                    } else {
                        ctx.info(&ctx.paint("32", &format!("✓ hedgesync {VERSION} is up to date")));
                    }
                },
            );
            return Ok(());
        }
        if !wanted {
            ctx.result(json!({ "current": VERSION, "latest": target, "updated": false }), || {
                ctx.info(&ctx.paint("32", &format!("✓ hedgesync {VERSION} is up to date")))
            });
            return Ok(());
        }
        let path = match &install {
            Install::Cargo(p) => {
                return Err(CliError::new(format!("This hedgesync was built with cargo ({})", p.display())).hint(
                    "Update it with cargo install --git https://github.com/tionis/hedgesync hedgesync-cli, or git pull and rebuild.",
                ));
            }
            Install::Binary(p) => p,
        };
        let asset = asset_name(std::env::consts::OS, std::env::consts::ARCH).map_err(CliError::new)?;
        ctx.info(&format!(
            "{} {}",
            ctx.paint("36", &format!("Updating {VERSION} → {target}")),
            ctx.paint("2", &path.display().to_string())
        ));
        replace_binary(path, &target, &releases, &asset)?;
        ctx.result(
            json!({ "previous": VERSION, "current": target, "updated": true, "install": install.kind() }),
            || ctx.info(&ctx.paint("32", &format!("✓ Updated to hedgesync {target}"))),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering::*;

    use super::*;

    #[test]
    fn versions() {
        assert_eq!(compare_versions("1.2.3", "1.2.3"), Equal);
        assert_eq!(compare_versions("v1.10.0", "1.9.9"), Greater);
        assert_eq!(compare_versions("3.0.0", "3.0.0-dev"), Greater);
        assert_eq!(compare_versions("3.0.0-beta.10", "3.0.0-beta.9"), Greater);
        assert_eq!(compare_versions("2.9.0", "3.0.0-dev"), Less);
    }

    #[test]
    fn assets() {
        assert_eq!(asset_name("linux", "x86_64").unwrap(), "hedgesync-linux-x64");
        assert_eq!(asset_name("macos", "aarch64").unwrap(), "hedgesync-darwin-arm64");
        assert_eq!(asset_name("windows", "x86_64").unwrap(), "hedgesync-windows-x64.exe");
        assert!(asset_name("windows", "aarch64").is_err());
        assert!(asset_name("freebsd", "x86_64").is_err());
    }

    #[test]
    fn checksums() {
        let h = "a".repeat(64);
        let text = format!("{h}  hedgesync-linux-x64\n{}  *hedgesync-windows-x64.exe\n", "B".repeat(64));
        assert_eq!(checksum_for(&text, "hedgesync-linux-x64"), Some(h));
        assert_eq!(checksum_for(&text, "hedgesync-windows-x64.exe"), Some("b".repeat(64)));
        assert_eq!(checksum_for(&text, "hedgesync-darwin-x64"), None);
    }

    #[test]
    fn install_kinds() {
        let home = Path::new("/home/u/.cargo");
        assert!(matches!(install_kind(Path::new("/repo/target/debug/hedgesync"), None), Install::Cargo(_)));
        assert!(matches!(install_kind(Path::new("/repo/target/dist/hedgesync"), None), Install::Cargo(_)));
        assert!(matches!(
            install_kind(Path::new("/repo/target/x86_64-unknown-linux-musl/release/hedgesync"), None),
            Install::Cargo(_)
        ));
        assert!(matches!(install_kind(Path::new("/home/u/.cargo/bin/hedgesync"), Some(home)), Install::Cargo(_)));
        assert!(matches!(install_kind(Path::new("/home/u/.local/bin/hedgesync"), Some(home)), Install::Binary(_)));
    }
}

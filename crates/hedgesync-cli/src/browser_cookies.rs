//! A HedgeDoc session cookie from a local browser profile.
//!
//! For servers that log in through OIDC/OAuth2/SAML a CLI can't get a
//! session itself: you sign in with your browser, and this picks the
//! session cookie out of the browser's cookie database (as yt-dlp's
//! --cookies-from-browser does).
//!
//! - Firefox and derivatives (LibreWolf, Zen): cookies.sqlite, unencrypted.
//! - Chromium family (Chrome, Chromium, Brave, Vivaldi, Edge) on Linux and
//!   macOS: the Cookies database, decrypted with the key from the OS
//!   keyring (`secret-tool`, `kwallet-query`, or the macOS Keychain via
//!   `security`). Windows' app-bound encryption is not supported.
//!
//! The cookie is the browser's own session: logging out in the browser ends
//! it for hedgesync too.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use rusqlite::{Connection, OpenFlags};
use sha2::Digest;

pub const BROWSERS: [&str; 8] = ["firefox", "librewolf", "zen", "chrome", "chromium", "brave", "vivaldi", "edge"];

#[derive(Debug)]
pub struct BrowserError {
    pub message: String,
    pub hint: Option<String>,
}

impl BrowserError {
    fn new(message: impl Into<String>, hint: impl Into<String>) -> Self {
        BrowserError { message: message.into(), hint: Some(hint.into()) }
    }
}

type Result<T> = std::result::Result<T, BrowserError>;

#[derive(Debug, Clone)]
struct Cookie {
    name: String,
    value: String,
    path: String,
    /// Milliseconds since the epoch.
    last_accessed: i64,
}

/// The cookies one profile (or container) holds for the server.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub profile: String,
    /// The Cookie header built from them.
    pub header: String,
    last_accessed: i64,
}

/// Where to look: the home directory and platform (overridable for tests).
pub struct Env {
    pub home: PathBuf,
    pub mac: bool,
    pub xdg_config: Option<PathBuf>,
    pub appdata: Option<PathBuf>,
}

impl Env {
    pub fn current() -> Option<Env> {
        let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        let home = var("HOME").or_else(|| var("USERPROFILE"))?;
        Some(Env { home, mac: cfg!(target_os = "macos"), xdg_config: var("XDG_CONFIG_HOME"), appdata: var("APPDATA") })
    }
}

/// The server's scheme, host and path, for matching cookies.
struct Target {
    https: bool,
    host: String,
    path: String,
}

impl Target {
    fn parse(server_url: &str) -> Target {
        let (scheme, rest) = server_url.split_once("://").unwrap_or(("https", server_url));
        let (authority, path) = rest.split_once('/').map(|(a, p)| (a, format!("/{p}"))).unwrap_or((rest, "/".into()));
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        let host = if host.starts_with('[') {
            host.split_inclusive(']').next().unwrap_or(host)
        } else {
            host.split(':').next().unwrap_or(host)
        };
        Target { https: scheme == "https", host: host.to_lowercase(), path }
    }
}

/// RFC 6265 domain and path matching. Secure cookies match only https
/// (and loopback hosts, which browsers treat as secure contexts).
fn cookie_matches(host: &str, path: &str, target: &Target, secure: bool) -> bool {
    if secure && !target.https && !["localhost", "127.0.0.1", "[::1]"].contains(&target.host.as_str()) {
        return false;
    }
    let domain = host.to_lowercase();
    let domain_ok = match domain.strip_prefix('.') {
        Some(bare) => target.host == bare || target.host.ends_with(&domain),
        None => target.host == domain,
    };
    if !domain_ok {
        return false;
    }
    let target_path = if target.path.ends_with('/') { target.path.clone() } else { format!("{}/", target.path) };
    let cookie_path = if path.is_empty() { "/" } else { path };
    let cookie_dir = if cookie_path.ends_with('/') { cookie_path.to_owned() } else { format!("{cookie_path}/") };
    target_path.starts_with(&cookie_dir) || target_path == cookie_path
}

fn candidate(profile: String, mut cookies: Vec<Cookie>) -> Option<Candidate> {
    if cookies.is_empty() {
        return None;
    }
    // Longer paths first, as browsers send them (RFC 6265 5.4); one per name.
    cookies.sort_by_key(|c| std::cmp::Reverse(c.path.len()));
    let mut seen = HashSet::new();
    cookies.retain(|c| seen.insert(c.name.clone()));
    Some(Candidate {
        profile,
        header: cookies.iter().map(|c| format!("{}={}", c.name, c.value)).collect::<Vec<_>>().join("; "),
        last_accessed: cookies.iter().map(|c| c.last_accessed).max().unwrap_or(0),
    })
}

/// The cookies each profile of `browser` holds for the server, freshest first.
pub fn read(browser: &str, server_url: &str, profile: Option<&str>, env: &Env) -> Result<Vec<Candidate>> {
    let target = Target::parse(server_url);
    let mut candidates = match browser {
        "firefox" | "librewolf" | "zen" => read_firefox(browser, &target, profile, env)?,
        "chrome" | "chromium" | "brave" | "vivaldi" | "edge" => read_chromium(browser, &target, profile, env)?,
        _ => {
            return Err(BrowserError::new(
                format!("Unsupported browser '{browser}'"),
                format!("Supported: {}", BROWSERS.join(", ")),
            ))
        }
    };
    candidates.sort_by_key(|c| std::cmp::Reverse(c.last_accessed));
    Ok(candidates)
}

/// Query a private copy of a database (the browser keeps the original
/// locked while it runs); WAL and journal files are copied along.
fn with_copy<T>(file: &Path, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T> {
    let fail = |e: &dyn std::fmt::Display| {
        BrowserError::new(format!("Could not read {}: {e}", file.display()), "Is the browser's profile readable?")
    };
    let mut buf = [0u8; 8];
    let _ = getrandom::fill(&mut buf);
    let rand: String = buf.iter().map(|b| format!("{b:02x}")).collect();
    let dir = std::env::temp_dir().join(format!("hedgesync-cookies-{}-{rand}", std::process::id()));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir).map_err(|e| fail(&e))?;
    let result = (|| {
        let name = file.file_name().unwrap_or_default();
        let copy = dir.join(name);
        std::fs::copy(file, &copy).map_err(|e| fail(&e))?;
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut side = file.as_os_str().to_owned();
            side.push(suffix);
            if Path::new(&side).exists() {
                let mut target = copy.as_os_str().to_owned();
                target.push(suffix);
                std::fs::copy(&side, &target).map_err(|e| fail(&e))?;
            }
        }
        let db = Connection::open_with_flags(&copy, OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(|e| fail(&e))?;
        f(&db).map_err(|e| fail(&e))
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

// --- Firefox ---------------------------------------------------------------

fn firefox_roots(browser: &str, env: &Env) -> Vec<PathBuf> {
    let h = &env.home;
    let mac = h.join("Library/Application Support");
    let mut roots = match (browser, env.mac) {
        ("firefox", true) => vec![mac.join("Firefox")],
        ("librewolf", true) => vec![mac.join("librewolf")],
        ("zen", true) => vec![mac.join("zen")],
        ("firefox", false) => vec![
            h.join(".mozilla/firefox"),
            h.join(".var/app/org.mozilla.firefox/.mozilla/firefox"),
            h.join("snap/firefox/common/.mozilla/firefox"),
            h.join(".config/mozilla/firefox"),
        ],
        ("librewolf", false) => vec![h.join(".librewolf"), h.join(".var/app/io.gitlab.librewolf-community/.librewolf")],
        _ => vec![h.join(".zen"), h.join(".var/app/app.zen_browser.zen/.zen")],
    };
    if !env.mac {
        let roaming = env.appdata.clone().unwrap_or_else(|| h.join("AppData").join("Roaming"));
        match browser {
            "firefox" => roots.push(roaming.join("Mozilla").join("Firefox")),
            "librewolf" => roots.push(roaming.join("LibreWolf")),
            _ => roots.push(roaming.join("zen")),
        }
    }
    roots
}

struct Profile {
    name: String,
    /// Shown name, if it differs (Chromium's profile menu name).
    display: Option<String>,
    dir: PathBuf,
    cookies: PathBuf,
}

/// Profiles listed in profiles.ini (else every directory with cookies.sqlite).
fn firefox_profiles(root: &Path) -> Vec<Profile> {
    let mut profiles = Vec::new();
    if let Ok(ini) = std::fs::read_to_string(root.join("profiles.ini")) {
        let mut section: Option<BTreeMap<String, String>> = None;
        let mut flush = |section: &Option<BTreeMap<String, String>>| {
            let Some(s) = section else { return };
            let Some(path) = s.get("Path") else { return };
            let dir = if s.get("IsRelative").map(String::as_str) != Some("0") {
                root.join(path)
            } else {
                PathBuf::from(path)
            };
            let name = s.get("Name").cloned().unwrap_or_else(|| file_name(&dir));
            profiles.push(Profile { name, display: None, cookies: dir.join("cookies.sqlite"), dir });
        };
        for line in ini.lines().map(str::trim) {
            if line.starts_with('[') {
                flush(&section);
                section = line.starts_with("[Profile").then(BTreeMap::new);
            } else if let (Some(s), Some((k, v))) = (section.as_mut(), line.split_once('=')) {
                s.insert(k.to_owned(), v.to_owned());
            }
        }
        flush(&section);
    }
    if profiles.is_empty() {
        for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
            let dir = entry.path();
            if dir.join("cookies.sqlite").exists() {
                profiles.push(Profile {
                    name: file_name(&dir),
                    display: None,
                    cookies: dir.join("cookies.sqlite"),
                    dir,
                });
            }
        }
    }
    profiles.retain(|p| p.cookies.exists());
    profiles
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn select(profiles: Vec<Profile>, wanted: Option<&str>, browser: &str) -> Result<Vec<Profile>> {
    let Some(wanted) = wanted else { return Ok(profiles) };
    let strip = |d: &str| d.trim_end_matches(" (flatpak)").trim_end_matches(" (snap)").to_owned();
    let (matching, rest): (Vec<Profile>, Vec<Profile>) = profiles.into_iter().partition(|p| {
        p.name == wanted
            || file_name(&p.dir) == wanted
            || p.dir == Path::new(wanted)
            || p.display.as_deref() == Some(wanted)
            || p.display.as_deref().map(strip).as_deref() == Some(wanted)
    });
    if matching.is_empty() {
        let names: Vec<String> = rest
            .iter()
            .map(|p| match &p.display {
                Some(d) => format!("{} ({d})", p.name),
                None => p.name.clone(),
            })
            .collect();
        let known = if names.is_empty() { "none found".to_owned() } else { names.join(", ") };
        return Err(BrowserError::new(format!("No {browser} profile '{wanted}'"), format!("Profiles: {known}")));
    }
    Ok(matching)
}

fn read_firefox(browser: &str, target: &Target, wanted: Option<&str>, env: &Env) -> Result<Vec<Candidate>> {
    let roots = firefox_roots(browser, env);
    let profiles = match wanted.map(Path::new) {
        Some(dir) if dir.is_absolute() && dir.join("cookies.sqlite").exists() => {
            vec![Profile { name: file_name(dir), display: None, dir: dir.into(), cookies: dir.join("cookies.sqlite") }]
        }
        _ => {
            let all: Vec<Profile> = roots.iter().flat_map(|r| firefox_profiles(r)).collect();
            if all.is_empty() {
                let looked: Vec<String> = roots.iter().map(|r| r.display().to_string()).collect();
                return Err(BrowserError::new(
                    format!("No {browser} profile found"),
                    format!("Looked in: {}", looked.join(", ")),
                ));
            }
            select(all, wanted, browser)?
        }
    };
    let mut candidates = Vec::new();
    for profile in profiles {
        let rows = with_copy(&profile.cookies, |db| {
            let mut stmt = db.prepare(
                "SELECT name, value, host, path, isSecure, lastAccessed / 1000, originAttributes FROM moz_cookies",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?.unwrap_or_else(|| "/".into()),
                    r.get::<_, i64>(4)? == 1,
                    r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                    r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })?;
        // Each container / partition (originAttributes) is a separate jar.
        let mut jars: BTreeMap<String, Vec<Cookie>> = BTreeMap::new();
        for (name, value, host, path, secure, last, jar) in rows {
            if cookie_matches(&host, &path, target, secure) {
                jars.entry(jar).or_default().push(Cookie { name, value, path, last_accessed: last });
            }
        }
        for (jar, cookies) in jars {
            let label = if jar.is_empty() {
                profile.name.clone()
            } else {
                format!("{} ({})", profile.name, jar.trim_start_matches('^'))
            };
            candidates.extend(candidate(label, cookies));
        }
    }
    Ok(candidates)
}

// --- Chromium --------------------------------------------------------------

struct ChromiumInfo {
    linux: &'static str,
    mac: &'static str,
    keyring_app: &'static str,
    safe_storage: &'static str,
    flatpak: Option<&'static str>,
    snap: Option<&'static str>,
}

fn chromium_info(browser: &str) -> ChromiumInfo {
    let i = |linux, mac, keyring_app, safe_storage, flatpak, snap| ChromiumInfo {
        linux,
        mac,
        keyring_app,
        safe_storage,
        flatpak,
        snap,
    };
    match browser {
        "chrome" => {
            i("google-chrome", "Google/Chrome", "chrome", "Chrome Safe Storage", Some("com.google.Chrome"), None)
        }
        "chromium" => i(
            "chromium",
            "Chromium",
            "chromium",
            "Chromium Safe Storage",
            Some("org.chromium.Chromium"),
            Some("chromium"),
        ),
        "brave" => i(
            "BraveSoftware/Brave-Browser",
            "BraveSoftware/Brave-Browser",
            "brave",
            "Brave Safe Storage",
            Some("com.brave.Browser"),
            Some("brave"),
        ),
        "vivaldi" => i("vivaldi", "Vivaldi", "vivaldi", "Vivaldi Safe Storage", Some("com.vivaldi.Vivaldi"), None),
        _ => i(
            "microsoft-edge",
            "Microsoft Edge",
            "chromium",
            "Microsoft Edge Safe Storage",
            Some("com.microsoft.Edge"),
            None,
        ),
    }
}

fn chromium_profiles(info: &ChromiumInfo, env: &Env) -> (String, Vec<Profile>) {
    let mut roots: Vec<(PathBuf, Option<&str>)> = Vec::new();
    if env.mac {
        roots.push((env.home.join("Library/Application Support").join(info.mac), None));
    } else {
        roots.push((env.xdg_config.clone().unwrap_or_else(|| env.home.join(".config")).join(info.linux), None));
        if let Some(f) = info.flatpak {
            roots.push((env.home.join(".var/app").join(f).join("config").join(info.linux), Some("flatpak")));
        }
        if let Some(s) = info.snap {
            roots.push((env.home.join("snap").join(s).join("current/.config").join(info.linux), Some("snap")));
        }
    }
    let mut profiles = Vec::new();
    for (root, label) in &roots {
        let Ok(entries) = std::fs::read_dir(root) else { continue };
        // Profile menu names from Local State, so --profile Work works.
        let names: serde_json::Value = std::fs::read_to_string(root.join("Local State"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let mut dirs: Vec<String> = entries.flatten().map(|e| file_name(&e.path())).collect();
        dirs.sort();
        for entry in dirs {
            let is_profile = entry == "Default"
                || entry.strip_prefix("Profile ").is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()));
            if !is_profile {
                continue;
            }
            let dir = root.join(&entry);
            let Some(cookies) = ["Network/Cookies", "Cookies"].iter().map(|r| dir.join(r)).find(|f| f.exists()) else {
                continue;
            };
            let shown = names["profile"]["info_cache"][&entry]["name"].as_str().map(str::to_owned);
            let display = match (label, shown) {
                (Some(l), shown) => Some(format!("{} ({l})", shown.unwrap_or_else(|| entry.clone()))),
                (None, shown) => shown,
            };
            profiles.push(Profile { name: entry, display, dir, cookies });
        }
    }
    let looked = roots.iter().map(|(r, _)| r.display().to_string()).collect::<Vec<_>>().join(", ");
    (looked, profiles)
}

/// The Chromium "Safe Storage" password from the OS keyring.
fn keyring_password(info: &ChromiumInfo, mac: bool) -> Option<String> {
    let run = |cmd: &str, args: &[&str]| -> Option<String> {
        let out = Command::new(cmd).args(args).output().ok()?;
        let text = String::from_utf8(out.stdout).ok()?;
        let text = text.strip_suffix('\n').unwrap_or(&text);
        (out.status.success() && !text.is_empty()).then(|| text.to_owned())
    };
    if mac {
        return run("security", &["find-generic-password", "-w", "-s", info.safe_storage]);
    }
    let folder = format!("{} Keys", info.safe_storage.trim_end_matches(" Safe Storage"));
    run("secret-tool", &["lookup", "application", info.keyring_app])
        .or_else(|| run("kwallet-query", &["--read-password", info.safe_storage, "--folder", &folder, "kdewallet"]))
}

/// Decrypt a Chromium `encrypted_value` (Linux v10/v11, macOS v10).
/// `Ok(None)`: not decryptable (unknown format, or a wrong key).
pub fn decrypt_chromium(
    data: &[u8],
    mac: bool,
    password: &mut dyn FnMut() -> Option<String>,
    host_key: &str,
    db_version: i64,
) -> Result<Option<String>> {
    if data.len() < 3 {
        return Ok(None);
    }
    let (password, iterations) = match (&data[..3], mac) {
        (b"v10", true) => (password(), 1003),
        (b"v10", false) => (Some("peanuts".to_owned()), 1),
        (b"v11", false) => (password(), 1),
        _ => return Ok(None),
    };
    let Some(password) = password else {
        let hint = if mac {
            "Allow access to the \"Safe Storage\" Keychain item when macOS asks."
        } else {
            "Install secret-tool (libsecret-tools) or kwallet-query, and unlock your keyring."
        };
        return Err(BrowserError::new("Could not get the browser's cookie encryption key from the keyring", hint));
    };
    let mut key = [0u8; 16];
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password.as_bytes(), b"saltysalt", iterations, &mut key);
    let mut buf = data[3..].to_vec();
    let Ok(plain) =
        cbc::Decryptor::<aes::Aes128>::new(&key.into(), &[b' '; 16].into()).decrypt_padded_mut::<Pkcs7>(&mut buf)
    else {
        return Ok(None); // wrong key (a stale keyring entry, say)
    };
    let mut plain = plain.to_vec();
    // Since database version 24, values start with SHA-256(host_key).
    if db_version >= 24 && plain.len() >= 32 && plain[..32] == sha2::Sha256::digest(host_key.as_bytes())[..] {
        plain.drain(..32);
    }
    Ok(String::from_utf8(plain).ok())
}

fn read_chromium(browser: &str, target: &Target, wanted: Option<&str>, env: &Env) -> Result<Vec<Candidate>> {
    if cfg!(windows) {
        return Err(BrowserError::new(
            format!("Reading {browser} cookies on Windows is not supported (app-bound encryption)"),
            "Use Firefox, or copy the connect.sid cookie from the browser's developer tools.",
        ));
    }
    let info = chromium_info(browser);
    let (looked, all) = chromium_profiles(&info, env);
    if all.is_empty() {
        return Err(BrowserError::new(format!("No {browser} profile found"), format!("Looked in: {looked}")));
    }
    let profiles = select(all, wanted, browser)?;
    let mut cached: Option<Option<String>> = None;
    let mut password = || cached.get_or_insert_with(|| keyring_password(&info, env.mac)).clone();
    let mut candidates = Vec::new();
    for profile in profiles {
        let (version, rows) = with_copy(&profile.cookies, |db| {
            let version: i64 = db
                .query_row("SELECT value FROM meta WHERE key = 'version'", [], |r| {
                    r.get::<_, String>(0).map(|v| v.parse().unwrap_or(0)).or_else(|_| r.get::<_, i64>(0))
                })
                .unwrap_or(0);
            let mut stmt = db.prepare(
                "SELECT host_key, name, value, encrypted_value, path, is_secure, last_access_utc / 1000 FROM cookies",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    r.get::<_, Option<Vec<u8>>>(3)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(4)?.unwrap_or_else(|| "/".into()),
                    r.get::<_, i64>(5)? == 1,
                    r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                ))
            })?;
            Ok((version, rows.collect::<rusqlite::Result<Vec<_>>>()?))
        })?;
        let mut cookies = Vec::new();
        for (host, name, mut value, encrypted, path, secure, last) in rows {
            if !cookie_matches(&host, &path, target, secure) {
                continue;
            }
            if value.is_empty() && !encrypted.is_empty() {
                value = decrypt_chromium(&encrypted, env.mac, &mut password, &host, version)?.unwrap_or_default();
            }
            if !value.is_empty() {
                // Chromium time: since 1601-01-01.
                cookies.push(Cookie { name, value, path, last_accessed: last - 11_644_473_600_000 });
            }
        }
        candidates.extend(candidate(profile.display.unwrap_or(profile.name), cookies));
    }
    Ok(candidates)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockEncryptMut;

    fn temp_home(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hedgesync-browser-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn matching_follows_rfc_6265() {
        let t = Target::parse("https://md.example.com/hedgedoc");
        assert!(cookie_matches("md.example.com", "/", &t, true));
        assert!(cookie_matches(".example.com", "/hedgedoc", &t, false));
        assert!(!cookie_matches("other.com", "/", &t, false));
        assert!(!cookie_matches("md.example.com", "/elsewhere", &t, false));
        let plain = Target::parse("http://md.example.com");
        assert!(!cookie_matches("md.example.com", "/", &plain, true), "secure cookies need https");
        assert!(cookie_matches("localhost", "/", &Target::parse("http://localhost:3000"), true));
    }

    #[test]
    fn firefox_profiles_and_containers() {
        let home = temp_home("firefox");
        let root = home.join(".mozilla/firefox");
        let profile = root.join("abc.default");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(
            root.join("profiles.ini"),
            "[General]\nx=1\n\n[Profile0]\nName=default\nIsRelative=1\nPath=abc.default\n",
        )
        .unwrap();
        let db = Connection::open(profile.join("cookies.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE moz_cookies (name TEXT, value TEXT, host TEXT, path TEXT, isSecure INTEGER, lastAccessed INTEGER, originAttributes TEXT);
             INSERT INTO moz_cookies VALUES ('connect.sid', 'old', 'md.example.com', '/', 1, 1000000, '');
             INSERT INTO moz_cookies VALUES ('connect.sid', 'work', 'md.example.com', '/', 1, 9000000, '^userContextId=2');
             INSERT INTO moz_cookies VALUES ('other', 'x', 'elsewhere.com', '/', 0, 1, '');",
        )
        .unwrap();
        drop(db);
        let env = Env { home: home.clone(), mac: false, xdg_config: None, appdata: None };
        let found = read("firefox", "https://md.example.com", None, &env).unwrap();
        let summary: Vec<(String, String)> = found.iter().map(|c| (c.profile.clone(), c.header.clone())).collect();
        assert_eq!(
            summary,
            [
                ("default (userContextId=2)".to_owned(), "connect.sid=work".to_owned()),
                ("default".to_owned(), "connect.sid=old".to_owned())
            ]
        );
        let err = read("firefox", "https://md.example.com", Some("nope"), &env).unwrap_err();
        assert_eq!(err.hint.as_deref(), Some("Profiles: default"));
        assert_eq!(read("firefox", "https://md.example.com", Some("default"), &env).unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(home);
    }

    fn encrypt(password: &str, iterations: u32, plain: &[u8]) -> Vec<u8> {
        let mut key = [0u8; 16];
        pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password.as_bytes(), b"saltysalt", iterations, &mut key);
        let mut buf = vec![0u8; plain.len() + 16];
        buf[..plain.len()].copy_from_slice(plain);
        let ct = cbc::Encryptor::<aes::Aes128>::new(&key.into(), &[b' '; 16].into())
            .encrypt_padded_mut::<Pkcs7>(&mut buf, plain.len())
            .unwrap()
            .to_vec();
        [b"v11".to_vec(), ct].concat()
    }

    // On Windows, Chromium cookies are refused (app-bound encryption).
    #[cfg(not(windows))]
    #[test]
    fn chromium_values_decrypt() {
        let host = "md.example.com";
        let mut value = sha2::Sha256::digest(host.as_bytes()).to_vec();
        value.extend_from_slice(b"s%3Asecret");
        let data = encrypt("keyring-pw", 1, &value);
        let mut pw = || Some("keyring-pw".to_owned());
        assert_eq!(decrypt_chromium(&data, false, &mut pw, host, 24).unwrap().as_deref(), Some("s%3Asecret"));
        let mut wrong = || Some("wrong".to_owned());
        assert_eq!(decrypt_chromium(&data, false, &mut wrong, host, 24).unwrap(), None);
        let mut none = || None;
        assert!(decrypt_chromium(&data, false, &mut none, host, 24).is_err());

        // A whole profile, with the v10 ("peanuts") scheme.
        let home = temp_home("chromium");
        let profile = home.join(".config/chromium/Default");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(
            home.join(".config/chromium/Local State"),
            r#"{"profile":{"info_cache":{"Default":{"name":"Work"}}}}"#,
        )
        .unwrap();
        let db = Connection::open(profile.join("Cookies")).unwrap();
        db.execute_batch(
            "CREATE TABLE meta (key TEXT, value TEXT); INSERT INTO meta VALUES ('version', '23');
             CREATE TABLE cookies (host_key TEXT, name TEXT, value TEXT, encrypted_value BLOB, path TEXT, is_secure INTEGER, last_access_utc INTEGER);",
        )
        .unwrap();
        let mut v10 = encrypt("peanuts", 1, b"abc");
        v10[..3].copy_from_slice(b"v10");
        db.execute(
            "INSERT INTO cookies VALUES ('md.example.com', 'connect.sid', '', ?1, '/', 1, 13000000000000000)",
            [v10],
        )
        .unwrap();
        drop(db);
        let env = Env { home: home.clone(), mac: false, xdg_config: None, appdata: None };
        let found = read("chromium", "https://md.example.com", Some("Work"), &env).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].profile.as_str(), found[0].header.as_str()), ("Work", "connect.sid=abc"));
        let _ = std::fs::remove_dir_all(home);
    }
}

//! End-to-end: headless Neovim with the plugin in editors/nvim, the Rust
//! `hedgesync bridge`, and the HedgeDoc stand-in, while another client edits
//! the same note. Everyone must end with the same text. Skipped without nvim.
//!
//! Reproduce one run with NVIM_SEED=<seed>.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use hedgesync_core::blocking::Client;
use hedgesync_core::text::utf16_len;
use hedgesync_core::{ClientConfig, Cursor, TextOperation};
use hedgesync_testserver::TestServer;

fn nvim() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join("nvim")).find(|p| p.is_file())
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 11) as f64 / (1u64 << 53) as f64 * n as f64) as usize
    }
}

fn wait_for(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

fn session(nvim: &Path, seed: u64, steps: usize, remote_edits: usize) {
    let server = TestServer::start();
    let id = format!("nvim{seed}");
    server.add_note(&id, "first line\nsecond line\n\nthird é line");
    let dir = std::env::temp_dir().join(format!("hedgesync-nvim-{}-{seed}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = |n: &str| dir.join(n);
    let cmd = serde_json::json!([env!("CARGO_BIN_EXE_hedgesync")]).to_string();
    let mut child = Command::new(nvim)
        .args(["--headless", "--clean", "-n", "-l"])
        .arg(root().join("crates/hedgesync-cli/tests/nvim-session.lua"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &dir)
        .env("NO_COLOR", "1")
        .env("HEDGESYNC_CACHE_DIR", std::path::Path::new(&file("cookies.json")).with_file_name("cache"))
        .env("HEDGESYNC_COOKIE_FILE", file("cookies.json"))
        .env("PLUGIN", root().join("editors/nvim"))
        .env("CMD", &cmd)
        .env("URL", format!("{}/{id}", server.url()))
        .env("SEED", seed.to_string())
        .env("STEPS", steps.to_string())
        .env("READY", file("ready"))
        .env("DONE", file("done"))
        .env("OUT", file("out"))
        .env("LOG", file("log"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if !wait_for(&file("ready"), Duration::from_secs(30)) {
        let _ = child.kill();
        let out = std::fs::read_to_string(file("out")).unwrap_or_default();
        panic!("nvim did not load the note: {out}");
    }

    // Another editor, typing at random.
    let client = Client::new(ClientConfig::new(server.url())).unwrap();
    let mut other = client.open(&id).unwrap();
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    for _ in 0..remote_edits {
        let doc = other.text().to_owned();
        let chars: Vec<char> = doc.chars().collect();
        let pos = r.below(chars.len() + 1);
        let len = r.below((chars.len() - pos + 1).min(3));
        let units = |n: usize| chars[..n].iter().map(|c| c.len_utf16()).sum::<usize>();
        let (start, end) = (units(pos), units(pos + len));
        let text = ["R", "rem\n", "ü", "r", "\n", "🎉"][r.below(6)];
        let mut op = TextOperation::new();
        op.retain(start).delete(end - start).insert(text).retain(utf16_len(&doc) - end);
        other.submit(op).unwrap();
        other.set_cursor(Some(Cursor { line: 0, ch: r.below(3) as u32 })).unwrap();
        let _ = other.next_event(Some(Instant::now() + Duration::from_millis(r.below(12) as u64)));
    }
    other.flush(Duration::from_secs(10)).unwrap();
    std::fs::write(file("done"), "").unwrap();

    let deadline = Instant::now() + Duration::from_secs(90);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("nvim did not finish");
        }
        let _ = other.next_event(Some(Instant::now() + Duration::from_millis(50)));
    };
    let mut stderr = String::new();
    use std::io::Read;
    child.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
    let errors: Vec<&str> =
        stderr.lines().filter(|l| l.contains("Error") || l.contains("stack traceback") || l.contains("E5")).collect();
    let notes = std::fs::read_to_string(file("log")).unwrap_or_default();
    assert!(status.success() && errors.is_empty(), "seed {seed}: {status} {errors:?}\nplugin: {notes}");
    let editor = std::fs::read_to_string(file("out")).unwrap();
    assert!(
        !notes.contains("resync") && !notes.contains("could not apply") && !notes.contains("bridge exited"),
        "seed {seed}: {notes}"
    );
    // Let the last frames arrive.
    let settle = Instant::now() + Duration::from_millis(300);
    while Instant::now() < settle {
        let _ = other.next_event(Some(settle));
    }
    let server_text = server.text(&id).unwrap();
    assert_eq!(editor, server_text, "seed {seed}: the editor differs from the server");
    assert_eq!(other.text(), server_text, "seed {seed}: the other client differs from the server");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn neovim_concurrent_editing_converges() {
    let Some(nvim) = nvim() else {
        eprintln!("nvim not found; skipped");
        return;
    };
    let seeds: Vec<u64> = match std::env::var("NVIM_SEED") {
        Ok(s) => vec![s.parse().unwrap()],
        Err(_) => vec![1, 2, 3],
    };
    for seed in seeds {
        session(&nvim, seed, 250, 150);
    }
}

/// `hedgesync edit` starts Neovim with the plugin (unpacked into the cache,
/// since --clean loads no config) and `:Hedge open`.
#[test]
fn edit_opens_the_note_live_in_neovim() {
    let Some(nvim) = nvim() else {
        eprintln!("nvim not found; skipped");
        return;
    };
    let server = TestServer::start();
    server.add_note("live", "hello");
    let dir = std::env::temp_dir().join(format!("hedgesync-nvim-edit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = "lua vim.defer_fn(function() \
        local hs = require(\"hedgesync\"); local buf = vim.api.nvim_get_current_buf(); \
        vim.wait(10000, function() local s = hs.session(buf); return s and s.loaded end, 20); \
        vim.api.nvim_buf_set_lines(buf, -1, -1, false, { \"from nvim\" }); \
        hs.close_all(5000); vim.cmd(\"qa!\") end, 50)";
    let editor = format!("{} --headless --clean -n -c '{script}'", nvim.display());
    let out = Command::new(env!("CARGO_BIN_EXE_hedgesync"))
        .args(["edit", &format!("{}/live", server.url()), "--editor", &editor])
        .env("HOME", &dir)
        .env("XDG_CACHE_HOME", dir.join("cache"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("HEDGESYNC_CACHE_DIR", std::path::Path::new(&dir.join("cookies.json")).with_file_name("cache"))
        .env("HEDGESYNC_COOKIE_FILE", dir.join("cookies.json"))
        .env_remove("HEDGEDOC_COOKIE")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(server.text("live").unwrap(), "hello\nfrom nvim");
    let cached = std::fs::read_dir(dir.join("cache/hedgesync")).unwrap().count();
    assert_eq!(cached, 1, "the plugin was unpacked into the cache");
    let _ = std::fs::remove_dir_all(&dir);
}

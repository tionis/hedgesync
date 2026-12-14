//! editor: install the editor plugins bundled with this binary.
//!
//! The plugin files are embedded at build time, so an installed copy always
//! matches the binary that installed it. A marker file records the version
//! and a hash of every file, which tells an outdated copy from a locally
//! edited one; edited copies are never overwritten without --force.
//!
//! With --lazy, install also writes a lazy.nvim spec into the Neovim config
//! (lua/plugins/hedgesync.lua), since lazy.nvim does not load the package
//! directory. The marker records its hash too, so later installs keep it
//! current and uninstall removes it, unless it was edited.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::bridge::PROTOCOL;
use crate::context::{iso_time, Context};
use crate::error::{CliError, Result};

/// Bundled files, by path relative to the install directory.
pub type Files = &'static [(&'static str, &'static str)];

/// The Neovim plugin's files, by path relative to the plugin root.
pub const NVIM_PLUGIN_FILES: Files = &[
    ("README.md", include_str!("../../../../editors/nvim/README.md")),
    ("lua/hedgesync/health.lua", include_str!("../../../../editors/nvim/lua/hedgesync/health.lua")),
    ("lua/hedgesync/init.lua", include_str!("../../../../editors/nvim/lua/hedgesync/init.lua")),
    ("lua/hedgesync/ui.lua", include_str!("../../../../editors/nvim/lua/hedgesync/ui.lua")),
    ("plugin/hedgesync.lua", include_str!("../../../../editors/nvim/plugin/hedgesync.lua")),
];

const MARKER: &str = ".hedgesync-install.json";
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Install the Neovim plugin bundled with this binary
#[derive(Args)]
#[command(after_help = "The Neovim plugin for live editing (:Hedge open <url>) ships inside this
binary, so the installed copy always matches the bridge it talks to. Run
install again after updating hedgesync. By default it goes into Neovim's
package directory, stdpath(\"data\")/site/pack/hedgesync/start/hedgesync.nvim
(respects NVIM_APPNAME and XDG_DATA_HOME).

lazy.nvim does not load that directory. --lazy also writes a lazy.nvim spec
for the plugin to stdpath(\"config\")/lua/plugins/hedgesync.lua (or
--lazy-file), which lazy.nvim's { import = \"plugins\" } picks up. Later
installs keep it current, and uninstall removes it, unless you edited it.
An existing file with other content is only replaced with --force.

status exits with 1 unless the installed copy matches this binary. Files
you edited are never overwritten or removed without --force.

EXAMPLES:
  hedgesync editor nvim install
  hedgesync editor nvim install --lazy
  hedgesync editor nvim status")]
pub struct Editor {
    /// The editor (only nvim)
    #[arg(value_parser = ["nvim", "neovim"])]
    editor: String,
    /// What to do
    #[arg(value_enum, default_value = "status")]
    action: Action,
    /// Install somewhere else
    #[arg(long, value_name = "PATH")]
    dir: Option<PathBuf>,
    /// Also write a lazy.nvim spec into the Neovim config
    #[arg(long)]
    lazy: bool,
    /// Write the spec there instead (implies --lazy)
    #[arg(long, value_name = "PATH")]
    lazy_file: Option<PathBuf>,
    /// Overwrite or remove local changes
    #[arg(long)]
    force: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum Action {
    Install,
    Status,
    Path,
    Uninstall,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Marker {
    version: String,
    protocol: u32,
    installed_at: String,
    /// sha256 of each file as installed, by relative path.
    files: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lazy_spec: Option<LazySpec>,
}

#[derive(Serialize, Deserialize, Clone)]
struct LazySpec {
    path: PathBuf,
    sha256: String,
}

#[derive(PartialEq, Clone, Copy)]
pub(crate) enum State {
    Missing,
    Unmanaged,
    Current,
    Outdated,
}

impl State {
    pub(crate) fn name(self) -> &'static str {
        match self {
            State::Missing => "missing",
            State::Unmanaged => "unmanaged",
            State::Current => "current",
            State::Outdated => "outdated",
        }
    }
}

pub(crate) struct Inspection {
    pub state: State,
    pub version: Option<String>,
    pub edited: Vec<String>,
    pub missing: Vec<String>,
    lazy_spec: Option<PathBuf>,
    lazy_spec_edited: bool,
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn file_hash(path: &Path) -> Option<String> {
    std::fs::read(path).ok().map(|b| sha256(&b))
}

pub(crate) fn home() -> PathBuf {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_default()
}

pub(crate) fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn app() -> String {
    std::env::var("NVIM_APPNAME").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "nvim".into())
}

/// Neovim's stdpath("data")/site/pack/hedgesync/start/hedgesync.nvim.
pub(crate) fn default_dir() -> PathBuf {
    let data = if cfg!(windows) {
        env_dir("LOCALAPPDATA").unwrap_or_else(|| home().join("AppData/Local")).join(format!("{}-data", app()))
    } else {
        env_dir("XDG_DATA_HOME").unwrap_or_else(|| home().join(".local/share")).join(app())
    };
    data.join("site/pack/hedgesync/start/hedgesync.nvim")
}

/// lua/plugins/hedgesync.lua in Neovim's stdpath("config").
fn default_lazy_spec_path() -> PathBuf {
    let config = if cfg!(windows) {
        env_dir("LOCALAPPDATA").unwrap_or_else(|| home().join("AppData/Local")).join(app())
    } else {
        env_dir("XDG_CONFIG_HOME").unwrap_or_else(|| home().join(".config")).join(app())
    };
    config.join("lua/plugins/hedgesync.lua")
}

/// The lazy.nvim spec file for a plugin installed in `dir`.
pub(crate) fn lazy_spec_file(dir: &Path, is_default: bool) -> String {
    let path = if is_default {
        r#"vim.fn.stdpath "data" .. "/site/pack/hedgesync/start/hedgesync.nvim""#.to_owned()
    } else {
        serde_json::to_string(&dir.to_string_lossy()).unwrap()
    };
    format!(
        r#"-- hedgesync.nvim as installed by `hedgesync editor nvim install`, so it always
-- matches the binary (run that again after updating hedgesync;
-- `:checkhealth hedgesync` tells you when). Live-edit notes with
-- `:Hedge open <url>` or `:e hedgedoc://host/id`.
-- lazy.nvim does not load Neovim's package directory, hence the `dir` spec;
-- `cond` skips it on machines where the plugin is not installed.
local dir = {path}

---@type LazySpec
return {{
  dir = dir,
  name = "hedgesync.nvim",
  cond = vim.uv.fs_stat(dir) ~= nil,
  -- Not lazy: lazy.nvim's BufReadCmd trigger loads the plugin but does not
  -- replay the `:e hedgedoc://...` that triggered it. The startup file only
  -- defines `:Hedge` and the autocmd; the module loads on first use.
  lazy = false,
  opts = {{}},
}}
"#
    )
}

fn read_marker(dir: &Path) -> Option<Marker> {
    serde_json::from_slice(&std::fs::read(dir.join(MARKER)).ok()?).ok()
}

pub(crate) fn inspect(dir: &Path, files: &[(&str, &str)]) -> Inspection {
    let mut i = Inspection {
        state: State::Missing,
        version: None,
        edited: Vec::new(),
        missing: Vec::new(),
        lazy_spec: None,
        lazy_spec_edited: false,
    };
    if !dir.exists() {
        return i;
    }
    let Some(marker) = read_marker(dir) else {
        i.state = State::Unmanaged;
        return i;
    };
    for (path, hash) in &marker.files {
        match file_hash(&dir.join(path)) {
            None => i.missing.push(path.clone()),
            Some(h) if &h != hash => i.edited.push(path.clone()),
            Some(_) => {}
        }
    }
    let same_files = files.len() == marker.files.len()
        && files.iter().all(|(p, c)| marker.files.get(*p) == Some(&sha256(c.as_bytes())));
    i.state = if same_files && i.edited.is_empty() && i.missing.is_empty() { State::Current } else { State::Outdated };
    i.version = Some(marker.version);
    // A deleted spec is a choice, not damage: it is just no longer managed.
    if let Some(spec) = marker.lazy_spec.filter(|s| s.path.exists()) {
        i.lazy_spec_edited = file_hash(&spec.path).as_ref() != Some(&spec.sha256);
        i.lazy_spec = Some(spec.path);
    }
    i
}

fn write(path: &Path, content: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| CliError::new(format!("Could not create {}: {e}", parent.display())))?;
    }
    std::fs::write(path, content).map_err(|e| CliError::new(format!("Could not write {}: {e}", path.display())))
}

/// Remove empty directories from `from` up to (not including) `stop`.
fn prune_empty_dirs(stop: &Path, from: &Path) {
    let mut dir = from.to_path_buf();
    while dir.starts_with(stop) && dir != stop {
        if std::fs::read_dir(&dir).map_or(true, |mut d| d.next().is_some()) || std::fs::remove_dir(&dir).is_err() {
            return;
        }
        if !dir.pop() {
            return;
        }
    }
}

/// Write the bundled files to `dir`, removing files a previous install left
/// that are no longer bundled.
pub(crate) fn install(
    dir: &Path,
    bundled: &[(&str, &str)],
    force: bool,
    spec_content: &str,
    spec_path: Option<&Path>,
) -> Result<Inspection> {
    let before = inspect(dir, bundled);
    if before.state == State::Unmanaged && !force {
        return Err(CliError::new(format!("{} exists but was not installed by hedgesync", dir.display()))
            .hint("Remove it, pick another --dir, or pass --force to overwrite."));
    }
    if !before.edited.is_empty() && !force {
        return Err(CliError::new(format!("The installed copy has local changes: {}", before.edited.join(", ")))
            .hint("Pass --force to overwrite them."));
    }
    let old = read_marker(dir);
    // Keep a spec an earlier --lazy wrote current while nobody edited it.
    let recorded = old.as_ref().and_then(|m| m.lazy_spec.clone()).filter(|s| s.path.exists());
    let unedited =
        |path: &Path| recorded.as_ref().is_some_and(|r| r.path == path && file_hash(path).as_ref() == Some(&r.sha256));
    let target: Option<PathBuf> = match spec_path {
        Some(path) => {
            let differs = std::fs::read_to_string(path).is_ok_and(|s| s != spec_content);
            if differs && !unedited(path) && !force {
                return Err(CliError::new(format!("{} exists with other content", path.display()))
                    .hint("Keep it (drop --lazy), or pass --force to overwrite it."));
            }
            Some(path.to_path_buf())
        }
        None => recorded.as_ref().filter(|r| unedited(&r.path)).map(|r| r.path.clone()),
    };
    let mut files = BTreeMap::new();
    for (path, content) in bundled {
        write(&dir.join(path), content.as_bytes())?;
        files.insert(path.to_string(), sha256(content.as_bytes()));
    }
    for path in old.iter().flat_map(|m| m.files.keys()) {
        if !files.contains_key(path) {
            let full = dir.join(path);
            let _ = std::fs::remove_file(&full);
            if let Some(parent) = full.parent() {
                prune_empty_dirs(dir, parent);
            }
        }
    }
    let lazy_spec = match target {
        Some(path) => {
            write(&path, spec_content.as_bytes())?;
            Some(LazySpec { path, sha256: sha256(spec_content.as_bytes()) })
        }
        None => recorded, // edited by hand: no longer updated, still reported
    };
    let marker = Marker {
        version: VERSION.into(),
        protocol: PROTOCOL,
        installed_at: iso_time(crate::commands::settings::now_ms()),
        files,
        lazy_spec,
    };
    write(&dir.join(MARKER), format!("{}\n", serde_json::to_string_pretty(&marker).unwrap()).as_bytes())?;
    Ok(inspect(dir, bundled))
}

/// Remove a copy hedgesync installed (its files only; anything else added there stays).
pub(crate) fn uninstall(dir: &Path, bundled: &[(&str, &str)], force: bool) -> Result<()> {
    if !dir.exists() {
        return Err(CliError::new(format!("Nothing installed at {}", dir.display())));
    }
    let Some(marker) = read_marker(dir) else {
        return Err(CliError::new(format!(
            "{} was not installed by hedgesync; remove it yourself if you want it gone",
            dir.display()
        )));
    };
    let edited = inspect(dir, bundled).edited;
    if !edited.is_empty() && !force {
        return Err(CliError::new(format!("The installed copy has local changes: {}", edited.join(", ")))
            .hint("Pass --force to remove it anyway."));
    }
    for path in marker.files.keys() {
        let full = dir.join(path);
        let _ = std::fs::remove_file(&full);
        if let Some(parent) = full.parent() {
            prune_empty_dirs(dir, parent);
        }
    }
    if let Some(spec) = &marker.lazy_spec {
        if spec.path.exists() && (force || file_hash(&spec.path).as_ref() == Some(&spec.sha256)) {
            let _ = std::fs::remove_file(&spec.path);
        }
    }
    let _ = std::fs::remove_file(dir.join(MARKER));
    // In the default place, also drop the empty pack/hedgesync/start folders.
    let start = dir.parent().unwrap_or(dir);
    let is_pack = start.file_name().is_some_and(|n| n == "start")
        && start.parent().and_then(|p| p.file_name()).is_some_and(|n| n == "hedgesync");
    let stop = if is_pack { start.parent().and_then(Path::parent).unwrap_or(start) } else { start };
    prune_empty_dirs(stop, dir);
    Ok(())
}

impl Editor {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let custom = self.dir.is_some();
        let dir = match &self.dir {
            Some(d) => std::path::absolute(d).unwrap_or_else(|_| d.clone()),
            None => default_dir(),
        };
        match self.action {
            Action::Path => {
                ctx.result(json!({ "dir": dir }), || println!("{}", dir.display()));
            }
            Action::Status => {
                let info = inspect(&dir, NVIM_PLUGIN_FILES);
                let data = json!({
                    "dir": dir, "state": info.state.name(), "version": info.version, "edited": info.edited,
                    "missing": info.missing, "lazySpec": info.lazy_spec, "lazySpecEdited": info.lazy_spec.as_ref().map(|_| info.lazy_spec_edited),
                    "binaryVersion": VERSION, "protocol": PROTOCOL,
                });
                ctx.result(data, || {
                    let changed = !info.edited.is_empty() || !info.missing.is_empty();
                    let by = info.version.as_deref().unwrap_or("an unknown version");
                    let line = match info.state {
                        State::Missing => ctx.paint_stdout("33", "not installed"),
                        State::Unmanaged => ctx.paint_stdout("33", "present, but not installed by hedgesync"),
                        State::Current => {
                            ctx.paint_stdout("32", &format!("installed, matches this binary ({VERSION})"))
                        }
                        State::Outdated if changed => {
                            ctx.paint_stdout("33", &format!("installed by {by}, with local changes"))
                        }
                        State::Outdated => ctx.paint_stdout(
                            "33",
                            &format!("installed by {by}, this binary bundles a different copy ({VERSION})"),
                        ),
                    };
                    let label = |s: &str| ctx.paint_stdout("36", s);
                    println!("{} {line}", label("nvim plugin:"));
                    println!("{}        {}", label("path:"), dir.display());
                    if !info.edited.is_empty() {
                        println!("{}      {}", label("edited:"), info.edited.join(", "));
                    }
                    if !info.missing.is_empty() {
                        println!("{}     {}", label("missing:"), info.missing.join(", "));
                    }
                    if let Some(spec) = &info.lazy_spec {
                        let note = if info.lazy_spec_edited {
                            ctx.paint_stdout("2", " (edited, left alone)")
                        } else {
                            String::new()
                        };
                        println!("{}   {}{note}", label("lazy spec:"), spec.display());
                    }
                    match info.state {
                        State::Missing => println!("{}", ctx.paint_stdout("2", "Run: hedgesync editor nvim install")),
                        State::Outdated => {
                            let force = if changed { " --force (discards your changes)" } else { "" };
                            println!("{}", ctx.paint_stdout("2", &format!("Run: hedgesync editor nvim install{force}")))
                        }
                        _ => {}
                    }
                });
                if info.state != State::Current {
                    return Err(CliError::exit(1));
                }
            }
            Action::Install => {
                let before = inspect(&dir, NVIM_PLUGIN_FILES);
                let spec_path = match (&self.lazy_file, self.lazy) {
                    (Some(f), _) => Some(std::path::absolute(f).unwrap_or_else(|_| f.clone())),
                    (None, true) => Some(default_lazy_spec_path()),
                    (None, false) => None,
                };
                let content = lazy_spec_file(&dir, !custom);
                let spec_before = spec_path.as_ref().and_then(|p| std::fs::read_to_string(p).ok());
                let info = install(&dir, NVIM_PLUGIN_FILES, self.force, &content, spec_path.as_deref())?;
                let action = match before.state {
                    State::Missing => "installed",
                    State::Current => "unchanged",
                    _ => "updated",
                };
                let spec = info.lazy_spec.as_ref().filter(|_| !info.lazy_spec_edited);
                let mut data = json!({ "action": action, "dir": dir, "version": VERSION });
                if let Some(s) = spec {
                    data["lazySpec"] = json!(s);
                }
                ctx.result(data, || {
                    ctx.info(&format!(
                        "{}{}",
                        ctx.paint("32", &format!("✓ hedgesync.nvim {action} ({VERSION})")),
                        ctx.paint("2", &format!(" in {}", dir.display()))
                    ));
                    if let Some(path) = &spec_path {
                        let what = match &spec_before {
                            Some(s) if *s == content => "unchanged",
                            None => "written",
                            Some(_) => "updated",
                        };
                        ctx.info(&format!(
                            "{}{}",
                            ctx.paint("32", &format!("✓ lazy.nvim spec {what}")),
                            ctx.paint("2", &format!(" in {}", path.display()))
                        ));
                    } else if before.state == State::Missing && spec.is_none() {
                        ctx.info("");
                        ctx.info("Neovim loads it from its package directory on start. lazy.nvim does not;");
                        ctx.info("with lazy.nvim, run again with --lazy to add a spec to lua/plugins/.");
                    }
                });
            }
            Action::Uninstall => {
                let spec = if dir.exists() { inspect(&dir, NVIM_PLUGIN_FILES).lazy_spec } else { None };
                uninstall(&dir, NVIM_PLUGIN_FILES, self.force)?;
                let kept = spec.as_ref().filter(|s| s.exists());
                let mut data = json!({ "action": "uninstalled", "dir": dir });
                if let Some(k) = kept {
                    data["keptLazySpec"] = json!(k);
                }
                ctx.result(data, || {
                    ctx.info(&ctx.paint("32", &format!("✓ Removed hedgesync.nvim from {}", dir.display())));
                    match (&spec, kept) {
                        (Some(s), None) => {
                            ctx.info(&ctx.paint("32", &format!("✓ Removed the lazy.nvim spec {}", s.display())))
                        }
                        (_, Some(k)) => ctx.info(
                            &ctx.paint("33", &format!("Kept {}: it was edited (--force removes it)", k.display())),
                        ),
                        _ => {}
                    }
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundles_every_plugin_file() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../editors/nvim");
        let mut on_disk = Vec::new();
        fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(root, &p, out);
                } else {
                    out.push(p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"));
                }
            }
        }
        walk(&root, &root, &mut on_disk);
        on_disk.sort();
        let bundled: Vec<String> = NVIM_PLUGIN_FILES.iter().map(|(p, _)| p.to_string()).collect();
        assert_eq!(bundled, on_disk, "add new editors/nvim files to NVIM_PLUGIN_FILES");
    }

    #[test]
    fn install_update_uninstall() {
        let tmp = std::env::temp_dir().join(format!("hedgesync-editor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let dir = tmp.join("pack/hedgesync/start/hedgesync.nvim");
        let spec = tmp.join("config/lua/plugins/hedgesync.lua");
        let content = lazy_spec_file(&dir, false);
        assert!(inspect(&dir, NVIM_PLUGIN_FILES).state == State::Missing);
        assert!(install(&dir, NVIM_PLUGIN_FILES, false, &content, Some(&spec)).unwrap().state == State::Current);
        assert_eq!(std::fs::read_to_string(&spec).unwrap(), content);
        // A local edit blocks reinstalling without --force.
        std::fs::write(dir.join("plugin/hedgesync.lua"), "-- mine").unwrap();
        let i = inspect(&dir, NVIM_PLUGIN_FILES);
        assert!(i.state == State::Outdated && i.edited == ["plugin/hedgesync.lua"]);
        assert!(install(&dir, NVIM_PLUGIN_FILES, false, &content, None).is_err());
        // Reinstalling keeps the recorded spec current.
        let i = install(&dir, NVIM_PLUGIN_FILES, true, &content, None).unwrap();
        assert!(i.state == State::Current && i.lazy_spec.as_deref() == Some(spec.as_path()));
        uninstall(&dir, NVIM_PLUGIN_FILES, false).unwrap();
        assert!(!spec.exists());
        assert!(!tmp.join("pack/hedgesync").exists(), "empty package folders are removed");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

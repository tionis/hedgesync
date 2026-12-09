//! A note and a local file: edit (in any editor) and share (both ways).

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use clap::Args;
use hedgesync_core::api::CreateNote;
use hedgesync_core::blocking::LiveSession;
use hedgesync_core::note_ref::NoteRef;
use hedgesync_core::{ErrorKind, Event};
use serde_json::json;

use crate::commands::settings::check_permission;
use crate::context::{note_arg, read_only_reason, server_arg, store, Context, ACK_TIMEOUT};
use crate::error::{CliError, Result};
use crate::interrupt;

/// How often the file is checked for saves.
const POLL: Duration = Duration::from_millis(250);

/// The note holds a file's text without its final newline, like a Neovim
/// buffer, so Neovim guests don't see an extra empty line.
pub fn note_text(file_text: &str) -> &str {
    file_text.strip_suffix('\n').unwrap_or(file_text)
}

/// The server of the only saved login.
pub fn default_server(usage: &str) -> Result<String> {
    let saved: Vec<String> = match store() {
        Some(s) => s.list()?.into_iter().map(|(server, _)| server).collect(),
        None => Vec::new(),
    };
    match saved.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err(CliError::new("Which server? (no saved login)").hint(format!("Usage: {usage}"))),
        many => Err(CliError::new("Which server?").hint(format!("Saved logins: {}. Usage: {usage}", many.join(", ")))),
    }
}

/// The server URL if `arg` names a server with no note path.
pub fn server_only(arg: &str) -> Option<String> {
    let url = url::Url::parse(arg).ok()?;
    let bare = matches!(url.scheme(), "http" | "https") && matches!(url.path(), "" | "/") && url.query().is_none();
    bare.then(|| server_arg(arg).ok()).flatten()
}

/// Create a note with `text` and, if given, a permission.
pub fn create_note(ctx: &Context, server: &str, text: &str, permission: Option<&str>) -> Result<NoteRef> {
    let permission = permission.map(check_permission).transpose()?;
    if permission.is_some() {
        ctx.require_cookie(server)?;
    }
    // An empty body would get the server's new-note template.
    let text = if text.is_empty() { "\n" } else { text };
    let note = ctx.client(server, false)?.create(&CreateNote { text, ..Default::default() })?;
    if let Some(p) = &permission {
        ctx.open(&note)?.set_permission(p, ACK_TIMEOUT)?;
    }
    Ok(note)
}

/// Where a file and a note last agreed.
struct FileSync {
    path: PathBuf,
    /// The last text both had (note form), or the file's last text when
    /// others' changes are not written back.
    base: String,
    /// The file ends with a newline that the note doesn't have.
    newline: bool,
    /// Write others' changes into the file (share), or only send the
    /// file's (edit).
    write_back: bool,
}

impl FileSync {
    fn read(&self) -> Option<String> {
        // None mid-save (some editors replace the file).
        let raw = std::fs::read_to_string(&self.path).ok()?;
        Some(if self.newline { note_text(&raw).to_owned() } else { raw })
    }

    fn write(&self, text: &str) -> Result<()> {
        let text = if self.newline { format!("{text}\n") } else { text.to_owned() };
        std::fs::write(&self.path, text)
            .map_err(|e| CliError::new(format!("Cannot write {}: {e}", self.path.display())))
    }

    /// Merge both sides' changes since the last sync; true when the note changed.
    fn sync(&mut self, live: &mut LiveSession) -> Result<bool> {
        let Some(mine) = self.read() else { return Ok(false) };
        let theirs = live.text().to_owned();
        if mine == self.base && (theirs == self.base || !self.write_back) {
            return Ok(false);
        }
        let editable = live.can_edit();
        if !self.write_back {
            if editable {
                live.merge(&self.base, &mine)?;
            }
            self.base = mine;
            return Ok(editable);
        }
        let (merged, sent) = if mine == self.base {
            (theirs.clone(), false)
        } else if editable {
            (live.merge(&self.base, &mine)?.text, true)
        } else {
            // Not sent: keep the file's changes in the file only.
            let m = hedgesync_core::merge::merge(&self.base, &mine, &theirs)
                .map_err(|e| CliError::new(format!("Could not merge: {e}")))?;
            (m.text, false)
        };
        if merged != mine {
            self.write(&merged)?;
        }
        self.base = if editable { merged } else { theirs };
        Ok(sent)
    }
}

/// The editor command line: --editor, $VISUAL, $EDITOR, else nvim.
pub fn choose_editor(option: Option<&str>) -> String {
    option
        .map(str::to_owned)
        .or_else(|| std::env::var("VISUAL").ok().filter(|v| !v.trim().is_empty()))
        .or_else(|| std::env::var("EDITOR").ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| "nvim".into())
        .trim()
        .to_owned()
}

/// Split an editor command line into program and arguments, honoring quotes.
#[cfg(any(windows, test))]
fn split_editor_command(editor: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = editor.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), ch) if ch == q => quote = None,
            (None, q @ ('"' | '\'')) => quote = Some(q),
            (None, ch) if ch.is_whitespace() => {
                if !current.is_empty() {
                    parts.push(std::mem::take(&mut current));
                }
            }
            (Some('"'), '\\') if matches!(chars.peek(), Some('"' | '\\')) => {
                current.push(chars.next().unwrap());
            }
            (_, ch) => current.push(ch),
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

/// Run an editor command line (which may carry arguments) with more arguments.
pub fn spawn_editor(editor: &str, args: &[&str], env: &[(&str, &str)]) -> Result<Child> {
    #[cfg(windows)]
    let mut cmd = {
        let parts = split_editor_command(editor);
        let Some((program, extra)) = parts.split_first() else {
            return Err(CliError::new("Editor command is empty").hint("Set $EDITOR or pass --editor."));
        };
        let mut c = Command::new(program);
        c.args(extra).args(args);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = Command::new("sh");
        c.arg("-c").arg(format!("{editor} \"$@\"")).arg("sh").args(args);
        c
    };
    cmd.envs(env.iter().copied());
    cmd.spawn().map_err(|e| CliError::new(format!("Could not start the editor: {e}")))
}

fn editor_status(editor: &str, status: std::process::ExitStatus) -> Result<u8> {
    match status.code() {
        Some(127) => Err(CliError::new(format!("Editor not found: {editor}")).hint("Set $EDITOR or pass --editor.")),
        Some(c) => Ok(u8::try_from(c).unwrap_or(1)),
        None => Ok(1),
    }
}

/// A temporary directory, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Result<Self> {
        let mut buf = [0u8; 8];
        let _ = getrandom::fill(&mut buf);
        let rand: String = buf.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("{prefix}{}-{rand}", std::process::id()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir)?;
        Ok(TempDir(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The note in a temp file: every save is merged into the note, and once
/// more when the editor exits. Returns the editor's exit status.
/// Whether an editor command runs Neovim (by the program's name).
pub fn is_neovim(editor: &str) -> bool {
    let editor = editor.trim();
    let program = match editor.chars().next() {
        Some(q @ ('"' | '\'')) => editor[1..].split(q).next().unwrap_or_default(),
        _ => editor.split_whitespace().next().unwrap_or_default(),
    };
    let name = program.rsplit(['/', '\\']).next().unwrap_or_default().to_ascii_lowercase();
    name == "nvim" || name == "nvim.exe"
}

/// A plugin directory to load if the user's config does not load one: the
/// installed copy (refreshed if it is an unedited copy from another
/// version), else a copy unpacked into the cache.
fn plugin_dir_for_session(ctx: &Context) -> Result<PathBuf> {
    use crate::commands::editor::{self, State};
    let installed = editor::default_dir();
    let info = editor::inspect(&installed, editor::NVIM_PLUGIN_FILES);
    let changed = !info.edited.is_empty() || !info.missing.is_empty();
    match info.state {
        State::Current => return Ok(installed),
        State::Outdated if !changed => {
            editor::install(
                &installed,
                editor::NVIM_PLUGIN_FILES,
                false,
                &editor::lazy_spec_file(&installed, true),
                None,
            )?;
            ctx.info(&ctx.paint("2", &format!("Updated the installed Neovim plugin to {}", env!("CARGO_PKG_VERSION"))));
            return Ok(installed);
        }
        State::Outdated => {
            // The user changed it; plain Neovim loads it from the package directory anyway.
            ctx.info(&ctx.paint(
                "2",
                "Using your locally changed Neovim plugin (hedgesync editor nvim install --force restores it)",
            ));
            return Ok(installed);
        }
        State::Missing | State::Unmanaged => {}
    }
    let all: String = editor::NVIM_PLUGIN_FILES.iter().map(|(p, c)| format!("{p}\0{c}\0")).collect();
    let base = if cfg!(windows) {
        editor::env_dir("LOCALAPPDATA").unwrap_or_else(|| editor::home().join("AppData/Local"))
    } else {
        editor::env_dir("XDG_CACHE_HOME").unwrap_or_else(|| editor::home().join(".cache"))
    };
    let dir = base.join("hedgesync").join(format!(
        "nvim-plugin-{}-{}",
        env!("CARGO_PKG_VERSION"),
        &editor::sha256(all.as_bytes())[..12]
    ));
    if editor::inspect(&dir, editor::NVIM_PLUGIN_FILES).state != State::Current {
        editor::install(&dir, editor::NVIM_PLUGIN_FILES, true, "", None)?;
    }
    Ok(dir)
}

fn lua_string(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Neovim with the plugin, running `hedge` (Hedge open <url>, Hedge browse).
/// A session given is kept alive meanwhile (--new needs its final text).
fn edit_live(ctx: &Context, editor: &str, hedge: &str, mut live: Option<&mut LiveSession>) -> Result<u8> {
    let dir = plugin_dir_for_session(ctx)?;
    // After the user's config: load the plugin unless it already did
    // (lazy.nvim resets the runtimepath, so --cmd would be too early).
    let load = format!(
        "lua if vim.fn.exists(':Hedge') ~= 2 then vim.opt.rtp:prepend({}); vim.cmd('runtime plugin/hedgesync.lua') end",
        lua_string(&dir.to_string_lossy())
    );
    let me = std::env::current_exe().map_err(|e| CliError::new(format!("Cannot find this binary: {e}")))?;
    let cmd = json!([me]).to_string();
    let mut child = spawn_editor(editor, &["-c", &load, "-c", hedge], &[("HEDGESYNC_CMD", &cmd)])?;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        match live.as_deref_mut() {
            // Errors are reported when the session is used afterwards.
            Some(l) => {
                let _ = l.next_event(Some(Instant::now() + POLL));
            }
            None => std::thread::sleep(POLL),
        }
    };
    editor_status(editor, status)
}

fn edit_file(ctx: &Context, editor: &str, live: &mut LiveSession) -> Result<u8> {
    let dir = TempDir::new("hedgesync-edit-")?;
    let name: String = live.note_id().chars().map(|c| if c.is_alphanumeric() || c == '-' { c } else { '_' }).collect();
    let path = dir.0.join(format!("{name}.md"));
    if !live.can_edit() {
        let reason = read_only_reason(&live.note_info().permission, live.server_url());
        ctx.warn(&format!(
            "Read-only, changes will not be saved{}",
            reason.map(|r| format!(": {r}")).unwrap_or_default()
        ));
    }
    let base = live.text().to_owned();
    // Editors complain about, and then add, a missing final newline: add it
    // for them and take it off again, so the note isn't changed behind the
    // user's back.
    let newline = !base.is_empty() && !base.ends_with('\n');
    let mut sync = FileSync { path: path.clone(), base, newline, write_back: false };
    sync.write(&sync.base.clone())?;
    let mut child = spawn_editor(editor, &[path.to_str().unwrap_or_default()], &[])?;
    let mut lost = None;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if lost.is_none() {
            match live.next_event(Some(Instant::now() + POLL)) {
                Ok(Some(Event::Stopped(e))) | Err(e) => lost = Some(e),
                Ok(_) => {}
            }
            if lost.is_none() {
                // Reported by the final sync.
                let _ = sync.sync(live);
            }
        } else {
            std::thread::sleep(POLL);
        }
    };
    let code = editor_status(editor, status)?;
    if let Some(e) = lost {
        return Err(CliError::from(e).hint("The session ended while editing; the file's last text was not saved."));
    }
    if live.can_edit() {
        sync.sync(live)?;
        live.flush(ACK_TIMEOUT)?;
        ctx.info(&ctx.paint("32", "✓ Note saved"));
    }
    Ok(code)
}

/// Wait until the note had no change for `quiet` (at most `max`): the last
/// edits of an editor that just closed.
fn settle(live: &mut LiveSession, quiet: Duration, max: Duration) -> Result<()> {
    let cap = Instant::now() + max;
    let mut until = Instant::now() + quiet;
    while Instant::now() < until.min(cap) {
        match live.next_event(Some(until.min(cap)))? {
            Some(Event::Remote { .. }) => until = Instant::now() + quiet,
            Some(Event::Stopped(e)) => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
}

/// With --wait, a line with only this ends the editing.
const DONE: &str = "/done";

fn done_line(text: &str) -> Option<std::ops::Range<usize>> {
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        if line.trim_end_matches('\n').trim_matches([' ', '\t']) == DONE {
            return Some(start..start + line.len());
        }
        start += line.len();
    }
    None
}

/// The text without the /done line (and a blank line it leaves at the end).
pub fn without_done(text: &str) -> String {
    let mut s = text.to_owned();
    if let Some(r) = done_line(text) {
        s.replace_range(r, "");
    }
    let trimmed = s.trim_end_matches('\n');
    if s.len() - trimmed.len() >= 2 {
        s.truncate(trimmed.len() + 1);
    }
    s
}

/// Open a note in your editor
#[derive(Args)]
#[command(after_help = "USAGE:
  hedgesync edit <url> [--editor <cmd>] [--no-live]
  hedgesync edit [<server-url>]                Browse your notes (Neovim)
  hedgesync edit --new [<server-url>] <file>   Write a file together

Opens the note in --editor, $VISUAL or $EDITOR (default: nvim).

Neovim edits live, keystroke by keystroke, through the bundled plugin
(:Hedge open <url>): others' edits and cursors appear as they type. If your
config does not load the plugin, the installed copy (hedgesync editor nvim
install) is loaded, or one unpacked into the cache. Without a note, Neovim
opens the list of your notes (:Hedge browse).

Other editors (and Neovim with --no-live) get a temp file. Each save is
merged into the note, keeping edits others made meanwhile, and once more
when the editor exits. Changes others make are not shown in the file
(hedgesync share does that).

--new makes a note from <file> (on that server, or your saved login's),
prints its link for others to join, and opens it like any note. When the
editor exits successfully, the note's final text is written back to the
file. Made for git: write a commit message or tag together with whoever you
are pairing with. If the editor fails, the file is left as it was. With
--wait no editor opens: everyone writes in the browser, and the file is
written once someone puts /done on a line of its own (that line is
dropped); Ctrl+C aborts.

The exit status is the editor's.

EXAMPLES:
  hedgesync edit https://md.example.com/abc123
  hedgesync edit https://md.example.com/abc123 -e 'code --wait'

  # A commit message written together
  GIT_EDITOR='hedgesync edit --new --delete-after' git commit")]
pub struct Edit {
    /// The note's URL (or a server, to browse); with --new, [<server-url>] <file>
    #[arg(num_args = 0..=2, value_name = "TARGET")]
    targets: Vec<String>,
    /// The editor command line (may include arguments)
    #[arg(short, long, value_name = "CMD")]
    editor: Option<String>,
    /// Edit a temp file in Neovim too, instead of live
    #[arg(long)]
    no_live: bool,
    /// Create a note from a file and write the result back to it
    #[arg(long)]
    new: bool,
    /// With --new: delete the note afterwards (needs a login)
    #[arg(long, requires = "new")]
    delete_after: bool,
    /// With --new: no editor; finish when the note has a /done line
    #[arg(long, requires = "new")]
    wait: bool,
    /// With --new: the note's permission
    #[arg(short, long, requires = "new")]
    permission: Option<String>,
}

impl Edit {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let usage = "hedgesync edit [<note-url> | <server-url>] [--editor <cmd>]";
        let editor = choose_editor(self.editor.as_deref());
        let live_editor = is_neovim(&editor) && !self.no_live;
        let code = if self.new {
            self.edit_new(ctx, &editor, live_editor)?
        } else {
            if self.targets.len() > 1 {
                return Err(CliError::new("edit takes one note URL").hint(format!("Usage: {usage}")));
            }
            // No note: browse your notes (on that server, or the saved login's).
            let server = match self.targets.first() {
                None => Some(String::new()),
                Some(t) => server_only(t),
            };
            if let Some(server) = server {
                if !live_editor {
                    return Err(CliError::new("Which note?")
                        .hint(format!("Browsing notes needs Neovim (the plugin). Usage: {usage}")));
                }
                edit_live(ctx, &editor, format!("Hedge browse {server}").trim_end(), None)?
            } else {
                let note = note_arg(&self.targets[0])?;
                let mut live = ctx.open(&note)?;
                if live_editor {
                    // Opened first, to fail here with the CLI's messages rather than in an empty editor.
                    if !live.can_edit() {
                        if let Some(r) = read_only_reason(&live.note_info().permission, live.server_url()) {
                            ctx.warn(&format!("Read-only: {r}"));
                        }
                    }
                    edit_live(ctx, &editor, &format!("Hedge open {}", note.url()), Some(&mut live))?
                } else {
                    edit_file(ctx, &editor, &mut live)?
                }
            }
        };
        if code != 0 {
            return Err(CliError::exit(code));
        }
        Ok(())
    }

    fn edit_new(&self, ctx: &Context, editor: &str, live_editor: bool) -> Result<u8> {
        let usage = "hedgesync edit --new [<server-url>] <file> [--wait] [--delete-after]";
        let (server, file) = match self.targets.as_slice() {
            [] => return Err(CliError::new("Which file?").hint(format!("Usage: {usage}"))),
            [file] => (default_server(usage)?, file),
            [server, file] => {
                let s = server_only(server).ok_or_else(|| {
                    CliError::new(format!("Not a server URL: {server}")).hint(format!("Usage: {usage}"))
                })?;
                (s, file)
            }
            _ => unreachable!("clap allows one or two"),
        };
        let file = Path::new(file);
        let original = std::fs::read_to_string(file).unwrap_or_default();
        let note = create_note(ctx, &server, note_text(&original), self.permission.as_deref())?;
        let url = note.url();
        // To stderr, so it shows even when git runs the editor.
        eprintln!("{} {url}?edit", ctx.paint("36", "Editing together:"));
        let mut live = ctx.open(&note)?;
        interrupt::install();
        let code = if self.wait {
            ctx.info(&ctx.paint(
                "2",
                &format!("No editor: write {DONE} on a line of its own in the note when done (Ctrl+C aborts)"),
            ));
            loop {
                if done_line(live.text()).is_some() {
                    break 0;
                }
                if interrupt::requested() {
                    break 130;
                }
                if let Some(Event::Stopped(e)) = live.next_event(Some(Instant::now() + POLL))? {
                    return Err(e.into());
                }
            }
        } else if live_editor {
            edit_live(ctx, editor, &format!("Hedge open {url}"), Some(&mut live))?
        } else {
            edit_file(ctx, editor, &mut live)?
        };
        if code != 0 {
            let what = if self.wait { "Aborted".to_owned() } else { format!("The editor failed (exit {code})") };
            ctx.warn(&format!("{what}; {} is unchanged. The note stays: {url}", file.display()));
            return Ok(code);
        }
        settle(&mut live, Duration::from_millis(700), Duration::from_secs(5))?;
        let mut text = without_done(live.text());
        // Keep the file's final newline convention (git messages end with one).
        if (original.is_empty() || original.ends_with('\n')) && !text.ends_with('\n') {
            text.push('\n');
        }
        std::fs::write(file, text).map_err(|e| CliError::new(format!("Cannot write {}: {e}", file.display())))?;
        if self.delete_after {
            if let Err(e) = live.delete(ACK_TIMEOUT) {
                ctx.warn(&format!("Could not delete {url}: {e}"));
            }
        }
        Ok(0)
    }
}

/// Keep a local file and a note in sync, both ways, until Ctrl+C
#[derive(Args)]
#[command(after_help = "USAGE:
  hedgesync share <file> [<server-url>]   Share the file as a new note
  hedgesync share <file> <note-url>       Join a shared note into the file

Saving the file sends your changes; others' changes are written into the
file (most editors reload it, or offer to). Changes made on both sides at
once are merged, keeping both.

People join from the printed link: in a browser, with hedgesync edit, or
with hedgesync share <their-file> <link>. Without a server, the one you
have a saved login for is used. Joining replaces the file's content with
the note's (an existing, different file needs --force).

EXAMPLES:
  hedgesync share main.go
  hedgesync share notes.txt https://md.example.com -p freely
  hedgesync share main.go https://md.example.com/abc123")]
pub struct Share {
    /// The file
    file: PathBuf,
    /// A server (to share the file as a new note) or a note (to join it)
    target: Option<String>,
    /// The new note's permission
    #[arg(short, long)]
    permission: Option<String>,
    /// Join even if the file exists with other content
    #[arg(short, long)]
    force: bool,
}

impl Share {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let usage = "hedgesync share <file> [<server-url> | <note-url>] [--permission <p>]";
        let server = match &self.target {
            None => Some(default_server(usage)?),
            Some(t) => server_only(t),
        };
        let file_text = std::fs::read_to_string(&self.file).ok();
        let note = match (&server, &self.target) {
            (Some(server), _) => {
                let Some(text) = &file_text else {
                    return Err(CliError::new(format!("No such file: {}", self.file.display()))
                        .hint("To join a note into a new file, pass the note URL."));
                };
                create_note(ctx, server, note_text(text), self.permission.as_deref())?
            }
            (None, Some(t)) => note_arg(t).map_err(|e| e.hint(format!("Usage: {usage}")))?,
            (None, None) => unreachable!(),
        };
        let url = note.url();
        let mut live = ctx.open(&note)?;
        let mut sync =
            FileSync { path: self.file.clone(), base: live.text().to_owned(), newline: true, write_back: true };
        if server.is_none() {
            // Joining: the file becomes the note.
            let differs = file_text.as_deref().is_some_and(|t| !t.is_empty() && note_text(t) != live.text());
            if differs && !self.force {
                return Err(CliError::new(format!("{} exists with other content", self.file.display()))
                    .hint("Pass --force to replace it with the note's text, or pick a new file."));
            }
            sync.write(live.text())?;
        }
        if !live.can_edit() {
            let reason = read_only_reason(&live.note_info().permission, &note.server_url);
            ctx.warn(&format!(
                "Read-only, your changes will not be sent{}",
                reason.map(|r| format!(": {r}")).unwrap_or_default()
            ));
        }
        let link = format!("{url}?edit");
        let name = self.file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        ctx.result(json!({ "action": "share", "file": self.file, "url": url, "link": link }), || {
            println!("{link}");
            ctx.info(&format!(
                "{}{}",
                ctx.paint("32", &format!("✓ Sharing {name}")),
                ctx.paint("2", " (others join from the link above; Ctrl+C stops)")
            ));
        });
        interrupt::install();
        let mut remote_due: Option<Instant> = None;
        let mut next_poll = Instant::now() + POLL;
        let stopped = loop {
            if interrupt::requested() {
                break None;
            }
            let deadline = remote_due.map_or(next_poll, |r| r.min(next_poll));
            match live.next_event(Some(deadline)) {
                Ok(Some(Event::Remote { .. } | Event::Resynced(_))) => {
                    // One write per burst of typing.
                    remote_due = Some(Instant::now() + Duration::from_millis(150));
                }
                Ok(Some(Event::Disconnected { .. })) => {
                    ctx.warn("Connection lost; reconnecting (file changes are sent once back)")
                }
                Ok(Some(Event::Deleted)) => break Some("The note was deleted; stopped syncing".to_owned()),
                Ok(Some(Event::Stopped(e))) | Err(e) => {
                    if e.kind() == ErrorKind::NotFound {
                        break Some("The note was deleted; stopped syncing".to_owned());
                    }
                    break Some(format!("Stopped syncing: {e}"));
                }
                Ok(_) => {}
            }
            let now = Instant::now();
            if now >= next_poll || remote_due.is_some_and(|r| now >= r) {
                if let Err(e) = sync.sync(&mut live) {
                    ctx.warn(&format!("Sync failed: {}", e.message));
                }
                remote_due = None;
                next_poll = now + POLL;
            }
        };
        if let Some(why) = stopped {
            ctx.warn(&why);
            return Err(CliError::silent());
        }
        // A save in the last moments.
        sync.sync(&mut live)?;
        live.flush(ACK_TIMEOUT)?;
        ctx.info(&ctx.paint("2", "Stopped sharing; the file stays as it is."));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neovim_by_program_name() {
        assert!(is_neovim("nvim"));
        assert!(is_neovim("/usr/bin/nvim -u NONE"));
        assert!(is_neovim("\"C:\\Program Files\\Neovim\\bin\\nvim.exe\" --clean"));
        assert!(!is_neovim("vim"));
        assert!(!is_neovim("code --wait"));
        assert!(!is_neovim("nvim-qt"));
    }

    #[test]
    fn done_lines() {
        assert_eq!(without_done("msg\n\n/done\n"), "msg\n");
        assert_eq!(without_done("a\n  /done \nb"), "a\nb");
        assert_eq!(without_done("no done"), "no done");
        assert!(done_line("x/done").is_none());
    }

    #[test]
    fn server_urls() {
        assert_eq!(server_only("https://md.example.com/").as_deref(), Some("https://md.example.com"));
        assert_eq!(server_only("https://md.example.com/abc"), None);
        assert_eq!(server_only("file.md"), None);
    }

    #[test]
    fn splits_editor_commands() {
        assert_eq!(split_editor_command("code --wait"), ["code", "--wait"]);
        assert_eq!(
            split_editor_command("\"C:\\Program Files\\Neovim\\bin\\nvim.exe\" -u NONE"),
            ["C:\\Program Files\\Neovim\\bin\\nvim.exe", "-u", "NONE"]
        );
    }
}

# hedgesync.nvim

Live-edit HedgeDoc notes in Neovim, keystroke by keystroke, together with
people in the browser. Their edits appear in your buffer as they type, and
their cursors are shown inline with their names.

Requires Neovim 0.11+ and the `hedgesync` CLI.

## Install

The plugin ships inside the `hedgesync` binary, so the two always match:

```sh
# 1. The CLI: a release binary (or cargo install --git https://github.com/tionis/hedgesync hedgesync-cli)
curl -fL https://github.com/tionis/hedgesync/releases/latest/download/hedgesync-linux-x64 \
  -o ~/.local/bin/hedgesync && chmod +x ~/.local/bin/hedgesync

# 2. The plugin, into Neovim's package directory
hedgesync editor nvim install

# 3. A login (the plugin uses the CLI's saved sessions)
hedgesync login https://md.example.com --from-browser firefox --save   # or -u <user>
```

Then check everything with `:checkhealth hedgesync`. After updating the CLI,
run `hedgesync editor nvim install` again (`hedgesync editor nvim status`
tells you whether you need to). Local edits to the installed plugin are never
overwritten without `--force`. If the CLI and the plugin speak different
protocol versions, the plugin refuses to start and tells you which to update.

Neovim loads the package directory by itself. lazy.nvim does not; with
lazy.nvim, install with `--lazy`:

```sh
hedgesync editor nvim install --lazy   # also writes ~/.config/nvim/lua/plugins/hedgesync.lua
```

That adds a spec for the installed copy where lazy.nvim's `{ import =
"plugins" }` finds it (`--lazy-file <path>` puts it elsewhere). Later
installs keep it current and `uninstall` removes it, unless you edited it;
an existing file with other content is only replaced with `--force`. Or add
the spec yourself:

```lua
{
  dir = vim.fn.stdpath("data") .. "/site/pack/hedgesync/start/hedgesync.nvim",
  name = "hedgesync.nvim",
  cond = vim.uv.fs_stat(vim.fn.stdpath("data") .. "/site/pack/hedgesync/start/hedgesync.nvim") ~= nil,
  lazy = false,
  opts = {},
}
```

Don't lazy-load it on `BufReadCmd`: lazy.nvim then loads the plugin but does
not replay the `:e hedgedoc://...` that triggered it. Loading it eagerly costs
nothing, because the startup file only defines `:Hedge` and an autocmd; the
module loads on first use.

To hack on the plugin, point `dir` at `editors/nvim` in a checkout instead
and run the CLI from the same checkout
(`cmd = { "cargo", "run", "-q", "--manifest-path", "<checkout>/Cargo.toml", "-p", "hedgesync-cli", "--" }`).

## Use

From the shell, `hedgesync edit <url>` starts Neovim on the note, and
`hedgesync edit` alone opens your notes to pick from (both work even before
the plugin is installed: they load the matching copy for that session).
Inside Neovim:

```vim
:Hedge open https://md.example.com/abc123
:e hedgedoc://md.example.com/abc123       " same thing; also `nvim hedgedoc://... +42`
:Hedge browse [server]                     " your notes (see below)
:Hedge find [server]                       " pick a note with vim.ui.select / your fuzzy finder
:Hedge new [title]                         " create a note and open it
:'<,'>Hedge new                            " ... with the selected lines as its content
:Hedge search <text>                       " search your notes' text into the quickfix list
:Hedge revisions                           " this note's revisions: view, diff, restore
:Hedge url [publish|slide]                 " copy the note's (published, slide) URL
:Hedge share [permission]                  " share this file buffer live (see below)
:Hedge follow [name]                       " your view follows their cursor
:Hedge users                               " who else is in the note
:Hedge status
:Hedge close                               " stop syncing this buffer
```

`:Hedge browse` lists the notes in your HedgeDoc history, pinned first,
with tags and when you last opened them. The server is the one given, the
current note's, the last one used, or your saved login's (you are asked if
there are several). Keys (`?` shows them):

| Key | | Key | |
|---|---|---|---|
| `<CR>` | open | `<C-v>` / `<C-x>` | open in a vertical / horizontal split |
| `n` | new note | `p` | pin / unpin |
| `r` | revisions | `y` | copy the URL |
| `D` | remove from history (the note stays) | `s` | search text (quickfix) |
| `R` | reload | `q` | close |

In `:Hedge revisions`, `<CR>` shows a revision, `d` diffs it against the
live note side by side, and `R` restores it. Restoring is an edit in the
live buffer, synced like typing, so `u` takes it back.

`:Hedge share` shares the file you are editing, code or anything else: a
new note gets its text, and the buffer stays your file (`:w` saves it, as
always) while it syncs with the note. The link it copies (`:Hedge url` shows
it again) opens the editor view in a browser; in Neovim, `:Hedge open
<link>` takes the filetype from it, and `hedgesync share <file> <link>`
joins from any other editor. `:Hedge close` stops sharing.

`:Hedge follow` keeps your cursor on someone else's, scrolling along, for
pairing or a walkthrough. While you follow, your own cursor is hidden from
the others. Any key stops it (`:` commands do not), as does `:Hedge follow`
again; the statusline helper shows `following <name>`.

Search results open the note live at the matching line (`:cnext` and
friends work as usual). Notes appear in your history once opened while
signed in, which includes opening them with this plugin.

There is nothing to save: every change is sent as you make it, and `:w`
just confirms the connection state. If the connection drops, keep typing;
your edits are sent once the bridge reconnects.

For a statusline: `require("hedgesync").status()` returns e.g.
`● connected`, and `b:hedgesync_title` holds the note title.

## Options

```lua
require("hedgesync").setup({
  cmd = { "hedgesync" },   -- how to run the CLI, e.g. { "/path/to/target/debug/hedgesync" }
  args = {},               -- extra args for `hedgesync bridge`, e.g. { "--cookie", "..." }
  cursors = true,          -- show other people's cursors
  cursor_debounce = 50,    -- ms before sending your cursor position
})
```

## How it works

Each note buffer starts `hedgesync bridge <url>`, which holds the HedgeDoc
connection and exchanges newline-delimited JSON with the plugin. Because the
editor and the bridge are separate processes, a remote edit can be in flight
while you type; the bridge runs a second OT link toward the editor (all
transforming happens in the bridge; the plugin applies a remote edit only if
it has typed nothing since, and the bridge resends dropped ones rebased). The
protocol is documented in `crates/hedgesync-cli/src/bridge.rs`.

The plugin does not trust `on_bytes` for content: some commands (`J`, undo)
report changes before the buffer holds the new text. It keeps a snapshot of
the lines and diffs it against the buffer after each command instead. Every
change carries the buffer size, so if the two sides ever disagree the buffer
is reset from the note rather than drifting.

`HEDGESYNC_BRIDGE_LOG=/tmp/bridge.log nvim` traces the protocol.

## Known limitations

- `u` undoes other people's edits too when they are interleaved with yours:
  Neovim has one undo history per buffer and cannot skip remote changes.
- A note is shown with lines joined by `\n`; `\r\n` line endings from
  Windows clients show as `^M`.
- HedgeDoc 1 has no "all my notes" listing: browse and search see the notes
  in your history (`hedgesync export` gets everything you own).

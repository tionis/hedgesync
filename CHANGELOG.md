# Changelog

## Unreleased

### Added

- `hedgesync agent install` (and `status`) now embed configured HedgeDoc server
  URLs into the installed `SKILL.md` (both its YAML frontmatter `description`
  and a `Configured servers` section), pulling from saved logins (`hedgesync
  sessions`) for user-level installs plus any repeatable `--server <url>`
  flags. Existing unedited user-level installs are refreshed automatically on
  `hedgesync login --save` and `hedgesync logout`.

## 3.4.0 (2026-12-09)

### Added

- `hedgesync-core`: `links`, the translation of links between an
  Obsidian-style vault and HedgeDoc that Vulcan's routes use (wikilinks and
  relative links to bound notes become note URLs, heading links get
  HedgeDoc's anchors, embedded files their upload, and HedgeDoc's links come
  back in the vault's style), over a `LinkHost` the host implements; and
  `diff_rendering` / `agree` for pairs whose forms differ otherwise.
  `markdown::heading_ids` gives the ids of a note's headings from their
  texts.
- WASM: `render_links`, `pull_links`, `agree_links` and `embedded_files`
  run that translation for JavaScript hosts (the Obsidian plugin), with the
  vault described by an object of callbacks (typed as `LinkHost` in the
  TypeScript declarations).
- WASM: the `conventions` API call reads the server's heading style and
  upload settings.
- `hedgesync-core`: `Api::download_upload` fetches a file under the
  server's `/uploads/` by name (with a size limit), for hosts that pull a
  note's images. The test server serves uploads and can be seeded with
  `TestServer::add_upload`.

### Fixed

- `mcp`: build protocol types through `rmcp`'s constructors instead of
  hand-rolled JSON, so results carry the `resultType: "complete"`
  discriminator that peers on protocol revision 2026-07-28 require (peers
  on the older `initialize` handshake still get it stripped). Also fix
  `subscriptions/listen` with non-canonical note URLs and reject it cleanly
  over stateless HTTP, scope `initialize`/`server/discover` capabilities,
  instructions and `resources/templates/list` to the HTTP OAuth token's
  scopes, list `--note` notes from `resources/list` without a login, and
  clamp `wait_for_change`'s `settle_seconds` so huge values cannot panic.
- `mcp` OAuth & `serve`: bind OAuth consent submissions and IndieAuth
  callbacks to an `HttpOnly; SameSite=Lax` cookie plus `Origin`/`Sec-Fetch-Site`
  checks to prevent cross-site consent bypass; check loopback hosts by IP
  address rather than a `127.` prefix; reject unsafe redirect URI schemes;
  pin validated IPs when fetching client metadata documents; read all
  `Link` headers and scan the prefix of large pages during IndieAuth
  discovery; reject foreign `Host` and cross-origin browser requests on
  unauthenticated loopback `serve`.
- `hedgesync-core` & WASM: fix `links::diff_rendering` UTF-8, bounds, and
  span-alignment bugs, `links` Markdown label double-escaping, inline
  3-backtick code fences, fenced-code unrendering in `Links::pull`,
  `obsidian_size` consistency with `ImageSize`, and `embedded_files`
  resolution/deduplication; decode upload names in `markdown::upload_name`
  (avoiding double percent-encoding and blocking `.`/`..` traversal),
  enforce `download_upload`'s byte limit while streaming, catch JS
  callback exceptions in `LinkHostJs`, and clamp `maxNoteLen` on wasm32.
- Neovim plugin: fix `:Hedge browse` and `:Hedge find` for the 3.x
  `list --json` schema (`title` and ISO-8601 `time`), decode JSON `null`
  as Lua `nil` so `:Hedge` pickers and `:checkhealth` don't crash on
  `vim.NIL`, and update `:checkhealth`'s install hint.
- CLI: keep file contents in `line -f` when the file lacks a trailing
  newline; emit one JSON object from `agent install`/`uninstall --json`;
  pass saved cookies and custom headers when `clip` downloads images from
  the server; avoid panics on extreme `--timeout`/`--for`/`--section-lines`
  values; recognize `target/dist` in `self-update`; kill child process
  trees on `shell::run` timeouts; use `0700` temp directories on Unix;
  support Windows Firefox profiles and quoted `$EDITOR` commands on
  Windows.

## 3.3.1 (2026-12-04)

### Fixed

- `requests --status` shows the listener's process id on Windows too (a
  locked file cannot be read there; the id is now in a file beside the
  lock).

3.2.0 was not released, and 3.3.0 was tagged but not released (its
Windows tests failed): their changes, listed below in
[CHANGELOG.md](https://github.com/tionis/hedgesync/blob/main/CHANGELOG.md),
ship with this release. Highlights: `hedgesync requests` / `reply` for
agents that read a line stream (Claude Code's Monitor), requests taken
only once their author has finished, placeholders that show each
request's state, `requests --status`, and the realtime connection through
an HTTP proxy.

## 3.3.0 (2026-12-04)

### Added

- `hedgesync requests <url>` serves a note's requests to an agent session
  through its background-process notifications (Claude Code's Monitor
  tool), no MCP server or channel flag needed: it claims each request with
  a placeholder and prints one line (`request id=... from="..." text="..."`,
  or `--json`). `hedgesync reply <url> <id> <text>` fills the placeholder,
  from any process (`--interim` for progress). Requests written while it
  was not running are taken when it starts again; unanswered placeholders
  get a notice after `--timeout` minutes. Same options as `assistant`
  (`--allow`, `--questions`, `--match`, `--settle`, `--name`).
- `hedgesync watch <url> --match <regex>` prints one line per new line (or
  `--paragraphs`) matching a pattern, once typing pauses and only once per
  match, with `--context`, `--allow` and `--existing`.
- In both, text from the note and user names are quoted and escaped
  (including Unicode line separators and bidirectional controls), so note
  text cannot end a line or forge a field.
- The assistant and the channel know who wrote requests from before they
  started (HedgeDoc's authorship), so `--allow` accepts those too.
- Half-written requests are no longer taken: besides the pause in typing
  (`--settle`), the author's cursor must have left the paragraph; while it
  is still there, a longer pause is needed (`--hold`, 15 s; without cursor
  information, until the paragraph ends like a sentence). An author whose
  editor lost focus (no cursor) is not taken as done. For `assistant`,
  `requests` and `mcp --channel`; `--debug` logs each decision on stderr
  (the author's connections and cursor lines, the pause needed).
  An author's cursor is found by account (signed-in users) or connection
  (guests), not by display name, so two people with the same name are not
  taken for one.
- Requests edited after they were taken are followed: `requests` prints an
  `update` line, the channel pushes another event for the same
  `request_id`, and the assistant starts its agent over with the new text.
  A request deleted while it waits loses its placeholder (`withdrawn`),
  after a `--hold` pause, so retyping a request from scratch is an update.
  `reply` refuses an answer while the request reads differently from what
  was last announced, and shows its current text (`--force` overrides).
- The note shows what happens to a request: its placeholder says
  `_working…_`, `_edited: answering the new text…_` after an edit, the
  agent's interim text, or, while `requests` is not running (stopped by
  Ctrl+C, SIGTERM or SIGHUP), that it is not being read; the answer
  replaces it. The assistant and the channel say "Stopped before
  answering" when they stop mid-request.
- `--via <text>` (`requests`, `assistant`, `mcp --channel`) labels reply
  quotes with who answers from where: `> **claude (main session):**`.
- `requests --for <minutes>` stops on its own (placeholders say they are
  not being read) with a `stopped` line: Claude Code kills an expired
  monitor's command outright, so `--for 29` under a 30-minute monitor
  stops cleanly first.
- The Claude Code plugin's channel options include the wait while typing
  (`--hold`) and a label for answers (`--via`).
- `hedgesync requests <url> --status` lists the open requests with age,
  state and text, who is connected, and whether a listener runs on this
  machine; a second `requests` for the same note and name is refused.
- A mention written as inline code (`` `@claude` ``) is not a request, as
  in code blocks already.

### Fixed

- The realtime connection goes through the HTTP proxy in `HTTPS_PROXY`,
  `HTTP_PROXY` or `ALL_PROXY` (honouring `NO_PROXY`), as HTTP requests
  already did. Before, every live command failed where traffic must go
  through a proxy, such as in Claude Code's sandbox (its Bash and Monitor
  tools).

## 3.2.0 (2026-12-03)

### Added

- `assistant --questions` answers paragraphs that end in a question mark,
  no `@name` needed; `--match <regex>` takes paragraphs matching any
  pattern. Headings, quotes and code are never taken.
- `assistant --instructions <file>` adds your rules to the agent's system
  prompt, and `--context <file>` (repeatable) gives it files before the
  note, both read again for every request: project context without a
  wrapper script. `--no-tools` runs `--agent claude` without tools or MCP
  servers.
- `hedgesync help assistant` shows how to keep it running with
  `systemd-run --user`.
- MCP: `--channel <note>` makes the server a Claude Code channel: requests
  written in the note (`@claude ...`, or `--questions`) are claimed with a
  placeholder and pushed into the running session as they are written, no
  polling; the agent answers with the new `reply` tool, which fills in the
  placeholder (`final: false` shows interim text there first, e.g. what
  the agent is doing). `--allow`, `--name`, `--match` and `--settle` work as in
  `assistant`. In this mode the server speaks the 2025 protocol revisions,
  since Claude Code does not register channels on 2026-07-28.
- The Claude Code plugin declares the MCP server as a channel, with options
  for the note, who may ask and whether questions count; `hedgesync agent
  config claude --channel <url> [--allow <user>] [--questions]` prints the
  setup without the plugin. Empty `mcp` options (unset plugin options) are
  ignored.
- An unknown command says which version is installed and suggests
  `hedgesync self-update`; the skill tells agents to check the version.

## 3.1.0 (2026-12-03)

### Added

- `search` keeps a copy of your notes in a local cache (SQLite, readable
  only by you) and downloads only the notes that changed since: HedgeDoc
  answers an unchanged note with an empty 304, so a search of a large
  history costs one small request per note. `search --offline` searches the
  cache without contacting the server, `--no-cache` skips it, and
  `hedgesync cache status|clear|path` shows or clears it. The MCP tool
  `search_notes` uses the same cache (not on servers limited with `--note`).
- `search --ranked` (`-R`): search by words, best matches first, from a
  full-text index (SQLite FTS5) over the cached notes, with a snippet of
  the best passage. Matches in the title and tags count for more. Words,
  `"phrases"`, `OR`, `NOT`, `prefix*`, `title:` and `tags:`; case and
  accents don't matter. `--top N` shows the best N (default 20).
- MCP: `search_notes` takes a `query` instead of `pattern` for the same
  ranked search: the best notes about a topic, with snippets.
- HTTP/2 where the server offers it: `search` and `search_notes` check 32
  notes at once over one connection (a search of 160 notes went from 1.3 s
  to about 0.6 s).
- Library: `markdown`, HedgeDoc 1's own Markdown conventions for programs
  that translate notes to and from another dialect: the ids HedgeDoc gives
  headings (all three `linkifyHeaderStyle`s, duplicates included, tested
  against HedgeDoc 1.10.4's renderer), its image size syntax (`=200x100`)
  and Obsidian's (`|200x100`), recognizing upload URLs, and `Conventions`
  (header style and upload policy) from the server's `/config`.
- Library: `translate`, keeping a host's form of a note (a vault's
  `[[wikilinks]]`) and HedgeDoc's (links as URLs) in step. A `Rendering`
  records both forms and the spans where they differ; `to_host` turns a
  changed remote text into the host's form, keeping untouched text and
  links exactly as the host wrote them and unrendering only changed lines.
  For Vulcan's vault sync and the Obsidian plugin.
- Library: `download_if_changed` (in `Api`, the blocking and the tokio
  client), a conditional download by ETag.

### Fixed

- Windows: commands that wait for changes (`watch`, `share`, ...) missed
  them and reconnected, because read timeouts were set on a duplicate of
  the socket rather than the one being read.
- Windows: cancelling while a live session is opening (Ctrl+C) no longer
  waits for the 10-second connect timeout.

### Changed

- `hedgesync macro --help` and the README say that macro placeholders
  (`{1}`, `{DOC}`, ... in `--exec` and `--block` commands) need a POSIX
  shell: on Windows, where commands run in `cmd`, they don't work.

## 3.0.0 (2026-12-02)

hedgesync is now written in Rust: the CLI is a single binary, and the
TypeScript library and CLI are retired (their code is at tag `v2.7.0`).

### Changed

- The CLI is the Rust binary from the GitHub releases, under the same asset
  names, so `hedgesync self-update` in 2.x updates a 2.x binary to it. Or
  `cargo install --git https://github.com/tionis/hedgesync hedgesync-cli`.
  Logins saved by 2.x keep working (same cookie store).
- The npm package is no longer published. Remove an npm install with
  `npm uninstall -g hedgesync` and install a release binary. The library
  has no successor with the same API: Rust programs use `hedgesync-core`,
  JavaScript hosts the WASM build (`crates/hedgesync-wasm`).
- The CLI was redesigned in places while it was ported:
  - `exec <url> <command>` pipes the note through a command, whose output
    becomes the note (merged with concurrent edits; `--dry-run`,
    `--timeout`, `--allow-empty`). It no longer runs JavaScript modules
    with a connected client.
  - `watch` prints the text whenever it changes; `--events` gives one line
    per event, and `--json` makes either JSON lines. `--ndjson` is gone.
  - `publish --slide` is `--slides`.
  - `login --timeout` and the global `--debug` are gone; `FORCE_COLOR` is
    no longer read (`NO_COLOR` and `--no-color` are).
  - `clip` decides between copying and pasting by whether stdin is a pipe;
    use `clip paste -o <file>` to paste into a file.
  - New options, among others: `delete --yes` and `--keep-history`,
    `history --clear`, `list --pinned`, `create` reading stdin,
    `upload --url-only`, `self-update --to` and `--force`, short flags for
    `macro` and `mirror`. `HEDGEDOC_HEADERS` may also be JSON.
- `--version` prints only the version number.
- License: MIT OR Apache-2.0 (was AGPL-3.0-only), for everything in the
  repository: the CLI, the libraries, the Neovim plugin and the Agent Skill.

### Added

- `hedgesync prank --ghost-persona <text>`: an AI agent (`--agent`/`--api`,
  as for `--rule`) writes the ghost's remarks in character, reacting to what
  the victim just wrote. It picks the words a remark is about, and the ghost
  types it below that line or inline after them. `--ghost-linger` leaves
  remarks in the note instead of erasing them. `--rule` also catches a
  pasted paragraph, not only one typed into.
- A Cargo workspace (`crates/`):
  - `hedgesync-core` (MIT OR Apache-2.0): the live editing session (ot.js
    operations; reconnects that fetch the edits missed meanwhile and resend
    or acknowledge unconfirmed ones; three-way merge with conflict ranges;
    who else has the note open, and their cursors), HedgeDoc's HTTP
    operations, note links and frontmatter bindings (read exactly as the
    Obsidian plugin reads them), and the session cookie store. The session
    needs no async runtime; there are a blocking and a tokio client.
  - `hedgesync-wasm`: the session for JavaScript hosts, such as Obsidian.
  - `hedgesync-testserver`: an in-process HedgeDoc 1 stand-in with fault
    hooks, for tests.
  - `hedgesync-cli`: the `hedgesync` binary, with every command of 2.x.
- `docs/cookie-store.md` documents the file `login --save` writes, so other
  programs can reuse a login.

## 2.7.0 (2026-11-17)

hedgesync for AI agents: a new MCP server with HTTP and OAuth, an Agent
Skill and a Claude Code plugin. The guide is [docs/agents.md](docs/agents.md).

### Added

- MCP tools:
  - `edit_section` replaces, appends to or prepends to the section under a
    Markdown heading, or adds the section.
  - `read_note` reads one `section` or a range of `lines`, and cuts notes
    over 40,000 characters with an outline of their headings.
  - Tools have titles, annotations and structured results; `search_notes`
    reports progress and can be cancelled; errors say how to recover
    (e.g. the note's headings when a section is not found).
- MCP resources and prompts: notes are resources (the note URL is the URI),
  with change notifications for subscribers; the `work_in_note` prompt has
  an agent take requests written into a note.
- `hedgesync mcp --read-only`, `--tools <groups>` (read, edit, create) and
  `--note <url>` (repeatable) limit what an agent can do.
- `hedgesync mcp --http [<host>:]<port>` serves MCP over Streamable HTTP:
  - without authentication on loopback only (with host and origin checks);
  - with a fixed bearer token (`--token`);
  - or with OAuth 2.1 (`--owner <website>`): a built-in authorization server
    (PKCE, resource indicators, refresh token rotation) where people approve
    agents and sign in with IndieAuth, and token scopes select the tool
    groups. Clients identify themselves with Client ID Metadata Documents,
    checked as the MCP spec asks (exact `client_id`, required fields, public
    clients only, size limit, no fetches from private addresses, caching by
    HTTP headers, a consent page showing where the client comes from), or
    by dynamic registration.
- An Agent Skill for HedgeDoc notes (`plugin/skills/hedgesync`, the open
  SKILL.md format): when to use hedgesync, how to edit safely while people
  type, and how to set up the MCP server. `hedgesync agent install`
  installs the copy bundled with the binary for Claude Code
  (`~/.claude/skills`) and agents that read `~/.agents/skills` (Codex and
  others), or into a project with `--project`; `status` and `uninstall` as
  for the Neovim plugin.
- `hedgesync agent config <client>` prints how to register the MCP server
  with Claude Code, Codex, Cursor, Gemini CLI or VS Code.
- A Claude Code plugin and marketplace in the repository (`plugin/`):
  `claude plugin marketplace add tionis/hedgesync`, then
  `claude plugin install hedgesync@hedgesync` installs the skill and
  registers the MCP server, asking for the HedgeDoc server and tool groups.
- docs/agents.md (setting up agents: skill, MCP over stdio and HTTP, OAuth
  with IndieAuth, per-client configs, security), AGENTS.md for contributors,
  and llms.txt.

### Changed

- `hedgesync mcp` is built on the official MCP SDK (v2). It speaks the
  current protocol revision (2026-07-28: no handshake, `server/discover`,
  cache hints) as well as the 2025 revisions, so older and newer clients
  both work.
- The npm package needs Node.js 20 or newer (the MCP SDK does; Node 18 is
  out of support).

## 2.6.0 (2026-11-17)

### Added

- `hedgesync prank`: annoys people typing in a note, live. Pranks combine:
  - typos: `--stutter` (`--stutter-deletes` for backspaces too),
    `--fat-fingers` (`--keyboard qwerty|qwertz`), `--transpose`,
    `--sticky-caps`, `--echo` and `--homoglyphs`;
  - over time: `--haunt` (typing disappears again a few seconds later),
    `--ghost` (a cursor types remarks next to the victim and erases them)
    and `--bombs` (defuse the ticking bomb by deleting it, or it blasts a
    round crater across the surrounding lines; `--fuse`, `--blast`);
  - control: `--deny <user>` reverts everything they type, and
    `--rule <text>` has an AI agent rewrite paragraphs to follow rules,
    using the same agents as `assistant`. With `--agent claude` it runs
    Haiku, without tools or MCP servers, since anyone who can edit the note
    writes part of its prompt.

  `--only <user>`, `--except <user>` and `--spare-me` pick who is pranked,
  by account id or display-name regex; `--except` also protects from
  `--deny`. The online users and their ids are listed at start. The library
  exports `PrankEngine` and every prank, for writing your own.
- `--model` works with `--agent` too (`assistant` and `prank --rule`):
  `--agent claude --model haiku` runs `claude -p --model haiku`, `llm` and
  `ollama` get it as well, and a custom command sees `HEDGESYNC_MODEL`.

### Fixed

- Editing a note from inside a `change` handler (say, answering a remote
  edit as it arrives) no longer desynchronizes the client. Such edits used
  to be overwritten by the OT state change still in progress, which could
  lose text. They are now applied at once and sent once the state has
  settled, past any further remote operations in the same server message.
  The `change` event for an edit made inside a handler is delivered after
  the current one, so every listener sees changes in order.

## 2.5.0 (2026-11-16)

### Added

- `hedgesync self-update` (alias `upgrade`): updates to the latest
  release. A release binary replaces itself, after checking the download
  against the release's checksums and running it once; npm and bun
  installs run their package manager. `--check` only looks, `--to`
  picks a version.
- `hedgesync assistant`: answers `@name` mentions in a note with an agent:
  Claude Code (`--agent claude`), llm, Ollama, any command reading the
  prompt on stdin, or any OpenAI-compatible API (`--api`, `--model`). The
  answer streams into a quote below the request, with the assistant's
  cursor; `--allow` limits who may ask.
- `hedgesync clip` handles images: `copy --image <file>` uploads one and
  shows it in the note, `paste -o <file>` (or piping) gets the bytes back,
  and `watch` moves screenshots and images between the clipboard and the
  note (wl-clipboard, xclip, macOS, Windows).
- `hedgesync edit --new --wait`: no local editor; everyone writes in the
  browser, and the file is written once someone adds a `/done` line.
- `hedgesync serve`: an HTTP endpoint for writing into notes from scripts
  and webhooks. Append, prepend or replace a note or one of its sections
  (`?section=Timeline`), optionally with the time in front; only the notes
  listed with `--note` are reachable, and a token is required unless it
  listens on localhost only. Edits merge live with people's typing.

### Fixed

- On Windows, a timed-out command in the note terminal (and agent, filter
  and serve commands) now ends at the timeout. Before, a process forked by
  Git's bash could survive the kill and hold it open until it finished.

## 2.4.1 (2026-11-16)

### Fixed

- `login --from-browser` with Chrome, Brave, Chromium, Edge or Vivaldi
  failed on Node.js ("Value is too large to be represented as a JavaScript
  number"): Chromium's cookie timestamps exceed what node:sqlite returns as
  numbers. They are now converted in SQL. A test runs this on Node in CI.

## 2.4.0 (2026-11-16)

### Added

- Neovim: `:Hedge browse` lists your notes (history: pinned, tags, last
  opened) to open, pin, create, remove or search; `:Hedge find` picks one
  with `vim.ui.select`; `:Hedge new [title]` creates a note and opens it
  (`:'<,'>Hedge new` from the selected lines); `:Hedge search` puts matches
  in the quickfix list; `:Hedge revisions` views a revision, diffs it
  against the live note or restores it as an undoable edit; `:Hedge url
  [publish|slide]` copies a link.
- Neovim: `:Hedge follow [name]` makes your view follow someone's cursor
  until you press a key.
- Neovim: `:Hedge share [permission]` shares the file buffer you are in
  live: a new note gets its text and the buffer stays the file (`:w` saves
  it) while syncing; the copied link carries the filetype for Neovim guests.
- `hedgesync share <file> [<server-url> | <note-url>]`: share a local file
  live from any editor, or join a shared one; file and note are synced both
  ways (three-way merges) until Ctrl+C.
- `hedgesync clip`: a private note as a clipboard across devices. `copy`,
  `paste`, `list`, and `watch` to keep the system clipboard in sync
  on Linux (wl-clipboard, xclip, xsel), macOS and Windows; copying into
  the note from the system clipboard skips entries password managers mark
  as secret.
- `hedgesync edit --new [<server>] <file>`: a new note from a file, edited
  with whoever opens its link, and written back to the file when the editor
  closes. As `GIT_EDITOR`, it lets two people write a commit message
  together. `--delete-after` removes the note again.
- `hedgesync mirror` filters: `--strip <name>` removes `<!-- name -->`
  blocks and `::name ...::` spans (a GM's secrets, internal remarks),
  `--only`, `--strip-heading`, `--replace` and `--filter <cmd>`. They fail
  closed: an unclosed block or a comment still being typed hides the rest.
- `hedgesync editor nvim install --lazy` also writes a lazy.nvim spec to
  `lua/plugins/hedgesync.lua` in the Neovim config (or `--lazy-file`), kept
  current by later installs and removed by `uninstall` unless edited.
- `hedgesync mcp`: a Model Context Protocol server, so AI agents read,
  search, create and edit notes. Edits are live (merged with people's
  typing, the agent's cursor visible), and `wait_for_change` lets an agent
  react to what people write in a note.
- `hedgesync edit` without a note opens `:Hedge browse` (on the given server
  or your saved login's).
- Release binaries for linux-arm64 and linux-x64-musl (Alpine).

### Changed

- `:e hedgedoc://...` reads the note like a file (waits for its text), so
  `nvim hedgedoc://host/id +42`, quickfix entries and jumps land on the
  right line.
- `--json` errors include the hint shown in the terminal.
- CI: current action versions (no Node 20 deprecation warnings), pinned Bun
  and Neovim, the plugin's end-to-end tests run against a real Neovim, unit
  tests also on macOS and Windows, the released binaries are the ones built
  and smoke-tested (not a rebuild), and release notes come from this file.

### Fixed

- Windows: a timed-out or stopped shell command (`exec`, macro commands)
  now stops its child processes too (`taskkill /T`); before, they ran on
  and held the output open. The note terminal still has this gap on
  Windows.
- Text files are checked out with LF everywhere, so builds on Windows embed
  the same Neovim plugin.
- Help: `append`, `prepend`, `insert` and `line` document `--file`, and
  `replace` documents `--flags`; a test keeps every option documented.

## 2.3.0 (2026-11-16)

### Added

- `hedgesync edit <url>`: open a note in `$VISUAL`/`$EDITOR` (or `-e`).
  Neovim edits live through the bundled plugin, loaded for the session if
  your config does not load it; the bridge is the binary you ran. Other
  editors get a temp file whose saves are merged into the note (three-way, so
  concurrent edits survive), and once more on exit.
- Neovim plugin (`editors/nvim`): live, keystroke-level editing of a note in
  a Neovim buffer, with collaborators' cursors shown inline. `:Hedge open
  <url>` or `:e hedgedoc://host/id`.
- `hedgesync bridge <url>`: the process behind the plugin. Exchanges edits,
  cursors and status with an editor as newline-delimited JSON on stdio and
  does all transformation itself (an editor-side OT link on top of
  HedgeDoc's), so editor plugins stay simple. Edits made while disconnected
  are kept and sent on reconnect. `HEDGESYNC_BRIDGE_LOG=<file>` traces the
  protocol. The sync core is `EditorBridge` in `src/editor-bridge.ts`.
- `hedgesync editor nvim install | status | path | uninstall`: the Neovim
  plugin ships inside the CLI and installs into Neovim's package directory,
  so plugin and bridge always match. Local edits to an installed copy are
  never overwritten without `--force`.
- The editor protocol is versioned (`hedgesync bridge --info`); the plugin
  refuses a bridge with another version and says which side to update.
- `:checkhealth hedgesync`: Neovim version, CLI and protocol, how the plugin
  was installed, saved logins, open notes.

## 2.2.0 (2026-11-15)

### Added

- `hedgesync terminal <url>`: a shared shell session in a ` ```terminal `
  block of the note. Commands typed after the `$` prompt run in one
  persistent shell on the host and their output streams into the note. Only
  the host's own account may run commands unless `--allow-user` or
  `--anyone` says otherwise; input edited by anyone else is refused. Also
  available as the `NoteTerminal` class (Node/Bun).

### Fixed

- `TextOperation.transformPosition` mixed old and new coordinates, so a
  position inside a deleted range came out wrong when the same operation
  also inserted text before it. This also affects macro range tracking.

## 2.1.0 (2026-11-15)

### Added

- Cursors: `client.setCursor({line, ch} | null)` shows collaborators where
  your cursor is (HedgeDoc's `cursor focus` / `cursor activity` /
  `cursor blur`). Others' cursors are typed (`UserInfo.cursor` is a
  `CursorPosition` or null), kept up to date on `getOnlineUsers()` entries and
  cleared on blur; malformed positions from the server become null.
- `cursorFromIndex(text, index)`, `indexFromCursor(text, cursor)` and
  `isCursorPosition(value)`, exported from both entry points.

## 2.0.1 (2026-11-15)

### Fixed

- Node runtimes with websocket-only transport sent no session cookie, so the
  server answered "AUTH failed: No cookie transmitted". engine.io's cookie jar
  replaced a `Cookie` header with its own empty `cookie`; the header key is
  now lower-case.
- `createNote()` returned the editor page's HTML as the note id when the HTTP
  transport followed the redirect itself (for example Obsidian's `requestUrl`).
  It now throws an error that explains the cause.
- Connect errors explain the usual causes: a HedgeDoc 1.10.3 or older server
  (Socket.IO 2, unsupported), a rejected session, or an untrusted TLS
  certificate.

### Changed

- `package.json` `bin` path written as npm normalizes it (`dist/cli/bin.js`),
  which silences a misleading warning on publish.

### Added

- `socketOptions` client option for extra Socket.IO/engine.io settings, such as
  `ca` or `rejectUnauthorized` for servers behind a private certificate
  authority.

## 2.0.0 (2026-11-15)

A correctness and safety overhaul, plus browser login for OIDC servers, note
management commands, session upkeep, and a protocol driver layer ready for
HedgeDoc 2. Several APIs and CLI behaviours changed; see "Breaking changes".

### Breaking changes

**Library**

- `HedgeDocClient`: the rate limiter and `startBatch`/`endBatch`/`cancelBatch`/
  `getQueuedOperationCount` are gone. Use `batch(fn)` (synchronous, rolls back
  if `fn` throws) and `await flush()` to wait for the server's acknowledgement.
- `revision` is a read-only getter. Undo/redo events carry `{ operation }`.
- `MacroEngine`: regex handlers and streaming command builders receive
  `String.replace`-style arguments `(match, ...groups, index, document)`;
  `contextCommandBuilder` and `useDocumentContext` were removed. `start()` only
  watches; call `expand()` for a one-off pass. Only edits by other users (and,
  with `allowedUserIds`, only listed accounts) trigger macros.
- Auth: `loginWithOIDC`, `loginWithOAuth2Password`, `loginWithDeviceCodeOIDC`
  and `detectAuthMethods` were removed (none can create a HedgeDoc 1.x
  session). `loginWithEmail`/`loginWithLDAP` results include `user`.
- `ServerConfig` (from `HedgeDocAPI.getConfig()`) is parsed from HedgeDoc's
  `window.*` script: `urlpath` and `userToken` replace the never-present `CSRF`.
- `parseNoteUrl` strips `/publish`, `/slide`, `/download`, ... suffixes and
  `/s/`, `/p/` prefixes.

**CLI**

- Unknown options are errors, and a flag never consumes the next argument.
- `login` accepts only `email` and `ldap`; passwords are no longer accepted
  via `-p` (use the prompt, `HEDGEDOC_PASSWORD` or `--password-stdin`).
- Server commands (`me`, `history`, `export`, `create`, `status`, `login`)
  take the server URL as given; note commands require a note URL.
- `get` prints the document verbatim (no extra trailing newline when piped).
- `replace` without `--all` replaces only the first match (it used to replace
  every match); literal searches treat `$` in the replacement literally.
- `exec` is `exec <script> [url] [-- args]`.
- `mirror` reacts only to collaborators' edits; bidirectional mode merges
  concurrent edits instead of letting the source win.
- The npm package's CLI entry point is `dist/cli/bin.js`.

### Changed

- `HedgeDocClient` is split into a protocol-neutral client and a HedgeDoc 1
  driver (`HedgeDoc1Driver`: Socket.IO, OT, permissions, reconnection) behind
  a `NoteDriver` interface, ready for a HedgeDoc 2 (Yjs) driver. The public
  API is unchanged; new options `protocol` and `driver`, new getter
  `protocol`. Private members such as `_getSessionCookie` moved to the driver.

### Fixed

- OT client rewritten: lost acknowledgements, missed broadcasts, server
  restarts and forced resets are recovered without corrupting or duplicating
  edits (fuzz-tested against an in-memory HedgeDoc server).
- Macro commands no longer splice note text into shell commands; placeholders
  become quoted environment variables, so collaborators cannot run commands.
- Email login posted to a non-existent endpoint; a wrong password looked like
  a successful login. Logins are now verified with `GET /me`.
- History deletes now send the delete token HedgeDoc requires.
- The Node build of the CLI was broken.
- `transform --to` works on read-only notes; `transform --shift <n>` exists.
- Commands no longer hang waiting for stdin on a terminal.
- `users` and `info` no longer count the CLI's own connection as an online
  user; `watch` reported user lists keyed by array index.
- `NoteMetadata` (from `/{note}/info`) now matches what HedgeDoc returns:
  `title`, `description`, `viewcount`, `createtime`, `updatetime`.
- Without a cookie, the client fetched the note page to get an anonymous
  session, which on servers with free URLs created the note if it did not
  exist (a typo in a note URL left an empty note behind). It now uses
  `/config`, which has no side effects; missing notes are reported as such.

### Added

- `NoteMirror`, `mergeText`, `createMirrorTransform` for keeping notes in sync.
- `diffToOperation`, `getSessionUser`, `parseSetCookie`, `parseServerUrl`,
  `renderShellTemplate`/`runShell`, `VERSION`.
- CLI: `login --save` and `logout` with a per-server cookie store,
  `--no-color`/`NO_COLOR`, `--version`, `--json` error output, `--opt=value`.
- Unit, fuzz and end-to-end test suites that need no network.
- `hedgesync login <server> --from-browser <browser> [--profile <name>]`
  reuses a browser's HedgeDoc session, so servers that only offer OIDC,
  OAuth2, GitHub or SAML login work from the CLI. Firefox, LibreWolf and Zen
  (including containers) and Chrome, Chromium, Brave, Vivaldi and Edge on
  Linux and macOS are supported (native, Flatpak and Snap installs); the
  session is verified against `/me`.
- New commands: `list`/`ls` (your notes from history, with tag/title
  filters), `search` (grep through the text of those notes), `permission`
  (show or change, owner only), `delete` (owner only, with confirmation),
  `upload` (images, printed as Markdown links); `create --permission`.
- `publish` (alias `links`) prints a note's published, slide and other URLs;
  `meta` shows and edits front matter settings (title, tags, type, ...) as
  minimal edits; `revisions` gained `--diff`, `--restore`, `~N` references
  and a change column; `users --watch` reports people joining and leaving;
  `info` shows the view count and published URL.
- Library: `HedgeDocAPI.getNoteLinks()`, `readFrontMatter`/`getMeta`/
  `getTags`/`setMeta`, `diffLines`/`unifiedDiff`/`diffStat`.
- Library: `HedgeDocClient.setPermission()` and `deleteNote()` wait for the
  server's confirmation (HedgeDoc ignores non-owners silently);
  `HedgeDocAPI.uploadImage()`.
- Library: `sessionFromBrowser`, `readBrowserCookies`, `BrowserCookieError`,
  `SUPPORTED_BROWSERS`.
- Saved sessions record where they came from (`source`) and when they were
  last checked.
- `hedgesync sessions` lists saved sessions; `sessions refresh` renews them
  (HedgeDoc sessions are rolling) and re-imports expired browser sessions
  when the browser is still logged in as the same account;
  `sessions install-timer` sets up a daily systemd user timer for that.
- `logout` only forgets a browser-imported session (it is shared with the
  browser) unless `--end-session` is given.
- `detectServer()` tells HedgeDoc 1 and 2 apart; `hedgesync status` shows
  the server version, and connecting to a HedgeDoc 2 server fails with a
  clear "not supported yet" error instead of a timeout.

# Roadmap

## Move to Rust

The Rust workspace (`crates/`) has the core (protocol, OT, catch-up,
presence, HTTP API, cookie store), a blocking client, the WASM build the
Obsidian plugin now runs on, and a Rust test server. Still TypeScript: the
CLI (`src/cli/`, ~9k lines, 25 commands) and the library behind it
(macros, sections, pranks, terminal, editor bridge, note assistant, ~10k
lines).

Done:

- [x] Core: sans-IO session, OT, merge, catch-up via `get_operations`,
  cursors and presence, HTTP API without I/O, cookie store.
- [x] WASM build for JavaScript hosts; the Obsidian plugin runs on it
  (obsidian-hedgesync 6a7962c).

### The Rust CLI (`crates/hedgesync-cli`)

Free to redesign (no drop-in compatibility needed). Decisions:

- One async driver (tokio) over the sans-IO session: MCP, `serve`, `mirror`
  and the editor bridge hold many sessions at once. The blocking client
  stays for simple library users.
- clap for commands; every option documented in its help (as now).
- Same cookie store (`docs/cookie-store.md`), so the TypeScript and Rust
  CLIs share logins during the switch.
- `exec` ran JavaScript modules against the client; Rust has no JS engine.
  Replace it with a command run with the note on stdin and its output as
  the new text (or a JSON-lines protocol for long-running scripts).

Order (each step ships a usable binary). Every command group is in
regular use, so all of them get ported before the TypeScript CLI goes:

- [x] Skeleton: crate, clap, global options, errors with hints (JSON under
  `--json`), tests against the Rust stand-in; the note commands (`get`,
  `set`, `append`, `prepend`, `insert`, `replace`, `line`, `info`, `users`,
  `authors`, `meta`, `permission`, `delete`), `login` (email/LDAP, browser
  cookies), `logout`, `sessions`, and the HTTP commands (`list`, `search`,
  `download`, `create`, `upload`, `publish`, `revisions`, `me`, `export`,
  `history`, `pin`/`unpin`, `history-delete`, `status`).
- [x] Live editing: `watch`, `edit` (any editor through a temp file; `--new`
  for GIT_EDITOR), `exec` (redesigned: pipe the note through a command, the
  output merged back), `mirror` (with filters), `share`, `clip`, `serve`.
  A tokio client in the core runs the commands that hold several inputs.
- [x] Editors: `bridge` (the Neovim plugin's protocol), `editor` install
  (the plugin embedded in the binary), and `edit` live in Neovim.
- [x] Agents: `mcp` (stdio, Streamable HTTP, OAuth with IndieAuth), `agent`
  setup, `assistant` (command and OpenAI-compatible agents).
- [x] The rest: `macro`, `transform` (pandoc), `terminal`, `prank`.
- [x] Distribution: `self-update`, and CI jobs that build the release
  binaries (static on Linux; the TypeScript releases' asset names, so
  either CLI's `self-update` finds them) on tags and by hand.
- [ ] Retire the TypeScript CLI and the npm package, after the Obsidian
  plugin's WASM release: the release publishes the Rust binaries, npm
  publishing stops, README, docs and the Agent Skill describe the Rust CLI.

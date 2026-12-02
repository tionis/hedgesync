# Working on hedgesync

Live (OT) editing of HedgeDoc 1 notes, in Rust: a core library, a CLI with
an MCP server, a WASM build for JavaScript hosts (the Obsidian plugin), and
a test server. (Until 2.7 this was a TypeScript library and CLI on npm; that
code is in the history, at tag `v2.7.0`.)

## Commands

```sh
cargo test --workspace                          # everything, offline, against the Rust test server
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
cargo run -p hedgesync-cli -- <command>         # the CLI
cargo build --profile dist -p hedgesync-cli     # a release binary (LTO, stripped)
crates/hedgesync-wasm/build.sh && cargo build -p hedgesync-testserver \
  && node --test crates/hedgesync-wasm/js/*.test.mjs   # the WASM build, tested in Node
```

Run one test with `cargo test -p hedgesync-cli --test mcp <name>`. The
Neovim end-to-end test (`crates/hedgesync-cli/tests/nvim.rs`) is skipped
without `nvim` on the PATH.

## Layout

- `crates/hedgesync-core` (MIT OR Apache-2.0): the sans-IO session, OT
  (`TextOperation`, UTF-16 offsets like ot.js), merge, catch-up, presence,
  the HTTP API without I/O, note links and frontmatter bindings, the cookie
  store; a blocking client (feature `blocking`) and an async one (`tokio`).
  Other programs depend on it (Vulcan, the Obsidian plugin via WASM): keep
  its API stable and documented.
- `crates/hedgesync-cli`: the `hedgesync` binary. `main.rs` parses with
  clap; each command lives in `commands/`, the engines beside them
  (`prank/`, `terminal.rs`, `macro_engine.rs`, `bridge.rs`, ...). `mcp/` is
  the MCP server: `tools.rs` (tools over a pool of live sessions),
  `server.rs`, `http.rs` (Streamable HTTP), `oauth.rs` (OAuth 2.1 with
  IndieAuth sign-in).
- `crates/hedgesync-wasm`: the session for JavaScript hosts; `js/host.mjs`
  drives it in Node.
- `crates/hedgesync-testserver`: an in-process HedgeDoc 1 stand-in with
  fault hooks; also a binary for the Node tests.
- `plugin/` the Claude Code plugin; `plugin/skills/hedgesync` the Agent
  Skill. `.claude-plugin/marketplace.json` makes the repository a
  marketplace.
- `editors/nvim/` the Neovim plugin.

## Conventions

- The Neovim plugin and the Agent Skill are compiled into the binary
  (`include_str!` in `commands/editor.rs` and `commands/agent.rs`): adding
  or removing one of their files means updating that list (a test checks).
- Every CLI option must appear in its command's help: give each clap
  argument a doc comment.
- User-facing changes go into `CHANGELOG.md` under "Unreleased", and into the
  README or `docs/` where they are documented.
- A release bumps `crates/hedgesync-cli/Cargo.toml` and
  `plugin/.claude-plugin/plugin.json` together; CI checks they agree with
  the tag and that CHANGELOG.md has the section. Release asset names stay
  as they are (`hedgesync-linux-x64`, ...): `self-update` looks for them.
- The marketplace serves `plugin/` from the default branch, so the skill
  there should describe the released CLI: push skill changes with the
  release.
- Integration tests run the real binary against `hedgesync_testserver`; set
  `HEDGESYNC_COOKIE_FILE` and remove `HEDGEDOC_COOKIE` so they never touch
  your own logins.
- MCP tool errors are read by agents: say what went wrong and what to do
  next (e.g. list the headings when a section is missing).

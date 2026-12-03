# hedgesync

Live editing of [HedgeDoc](https://hedgedoc.org/) 1 notes from the command
line, from editors and from AI agents. hedgesync joins a note's realtime
session like a browser tab does, so its edits merge with what people are
typing (operational transformation) and show up in their editors at once.

This repository is a Rust workspace:

- `hedgesync`, the CLI (`crates/hedgesync-cli`): read and edit notes, open
  them live in Neovim, share local files, mirror notes, an MCP server for AI
  agents, an assistant that answers `@mentions`, a shared terminal, macros,
  pranks, and HedgeDoc's HTTP API (history, revisions, uploads, export).
- `hedgesync-core`, the library (`crates/hedgesync-core`): the realtime
  session, OT, merging, the HTTP API and the cookie store, with a blocking
  and an async client. See [Library](#library).
- `hedgesync-wasm` (`crates/hedgesync-wasm`): the same session for
  JavaScript hosts. The Obsidian plugin (obsidian-hedgesync) runs on it.

Until 2.7.0, hedgesync was a TypeScript library and CLI on npm. That code
is in the history at tag `v2.7.0`; 3.0.0 is the first Rust release. See
[Upgrading from 2.x](#upgrading-from-2x).

## Compatibility

- HedgeDoc 1.10.4 and later (Socket.IO 4). Older versions use Socket.IO 2,
  which is not supported.
- Deployments under a sub-path (`https://example.com/hedgedoc/abc123`).
- HedgeDoc 2 is not supported yet: it uses a different realtime protocol
  (Y.js instead of OT). `hedgesync status` tells the two apart, and
  connecting to a HedgeDoc 2 server fails with a message saying so.

## Installation

### Release binaries

Each [release](https://github.com/tionis/hedgesync/releases) has a single
binary per platform, with nothing else to install:

| Platform | Asset |
|---|---|
| Linux x86-64 | `hedgesync-linux-x64` (also as `hedgesync-linux-x64-musl`) |
| Linux ARM64 | `hedgesync-linux-arm64` |
| macOS Apple silicon | `hedgesync-darwin-arm64` |
| macOS Intel | `hedgesync-darwin-x64` |
| Windows x86-64 | `hedgesync-windows-x64.exe` |

The Linux binaries are static (musl), so they run on any distribution.
`checksums.txt` has their SHA-256 sums.

```sh
curl -fL https://github.com/tionis/hedgesync/releases/latest/download/hedgesync-linux-x64 \
  -o ~/.local/bin/hedgesync && chmod +x ~/.local/bin/hedgesync
hedgesync --version
```

Later, update in place:

```sh
hedgesync self-update            # --check only looks, --to <version> picks one
```

`self-update` downloads the binary for this platform, checks it against
`checksums.txt`, runs it once and then replaces the running one.

### With cargo

```sh
cargo install --git https://github.com/tionis/hedgesync hedgesync-cli
```

This needs a Rust toolchain at least as new as the `rust-version` in
`Cargo.toml`. A binary built with cargo is not replaced by `self-update`:
update it with `cargo install` again.

### Upgrading from 2.x

- A 2.x standalone binary updates itself: run `hedgesync self-update`.
- An npm install can't be updated to 3.0: remove it with
  `npm uninstall -g hedgesync` (or `bun remove -g hedgesync`) and install a
  release binary as above.
- Logins saved by 2.x keep working: both use the same cookie store
  ([docs/cookie-store.md](docs/cookie-store.md)).
- The CLI was redesigned in the port, and some options changed (for
  example `exec` now pipes a note through a command instead of running a
  script). See [CHANGELOG.md](CHANGELOG.md), and `hedgesync <command> --help`.
- The npm library has no Rust successor with the same API; Rust programs
  use `hedgesync-core`, JavaScript hosts `hedgesync-wasm`.

## Using the CLI

Note commands take a note's URL. The forms HedgeDoc shows in the browser
all work, including published and slide links (`/s/<id>`, `/p/<id>`,
`/abc123/publish`). Server commands take the server's URL.

```sh
# Read
hedgesync get https://md.example.com/abc123 > note.md       # the live text
hedgesync get https://md.example.com/abc123 --authors       # coloured by author
hedgesync line https://md.example.com/abc123 0              # one line (from 0)
hedgesync info https://md.example.com/abc123                # title, permission, owner, who is in it
hedgesync users https://md.example.com/abc123 --watch       # people joining and leaving
hedgesync authors https://md.example.com/abc123 -v
hedgesync watch https://md.example.com/abc123               # the text, again on every change
hedgesync watch https://md.example.com/abc123 --events --json

# Edit (text from arguments, -f/--file, or stdin)
hedgesync set https://md.example.com/abc123 -f note.md
echo "- $(date): done" | hedgesync append https://md.example.com/abc123
hedgesync prepend https://md.example.com/abc123 'Updated daily.'
hedgesync insert https://md.example.com/abc123 10 'inserted text'
hedgesync line https://md.example.com/abc123 0 '# Title'
hedgesync replace https://md.example.com/abc123 'old text' 'new text' --all
hedgesync replace https://md.example.com/abc123 '(\d+) items' '$1 things' --regex --all

# Pipe the note through a command; its output becomes the note
hedgesync exec https://md.example.com/abc123 -- sort -u
hedgesync exec https://md.example.com/abc123 'sed s/colour/color/g' --dry-run

# Pandoc
hedgesync transform https://md.example.com/abc123 --demote   # or --promote, --shift <n>
hedgesync transform https://md.example.com/abc123 --to html  # convert and print (the note stays)

# Settings (HedgeDoc 1 keeps them in the note's YAML front matter)
hedgesync meta https://md.example.com/abc123                 # title, tags, type, ...
hedgesync meta https://md.example.com/abc123 tags work planning
hedgesync meta https://md.example.com/abc123 --add-tag done --remove-tag todo
hedgesync meta https://md.example.com/abc123 type slide

# Owner actions
hedgesync permission https://md.example.com/abc123           # show who can view and edit
hedgesync permission https://md.example.com/abc123 private   # change it (owner only)
hedgesync delete https://md.example.com/abc123               # asks you to type the ID

# Your notes (HedgeDoc 1 can only list your history: notes you have opened).
# search keeps a private local copy and downloads only notes that changed.
hedgesync ls https://md.example.com                          # pinned first, then most recent
hedgesync ls https://md.example.com -t project -s plan -n 10
hedgesync search https://md.example.com TODO -i              # grep through their text
hedgesync search https://md.example.com 'v\d+\.\d+' -r -l
hedgesync search https://md.example.com --offline deadline  # the local copy only
hedgesync search https://md.example.com --ranked 'release date'   # by words, best first
hedgesync search https://md.example.com -R '"next meeting" OR title:plan*' --top 5
hedgesync cache status https://md.example.com                # what search keeps locally

# HTTP API (no realtime session)
hedgesync download https://md.example.com/abc123 -o note.md  # the last saved text
hedgesync create https://md.example.com -f note.md -n my-alias
hedgesync create https://md.example.com -f secret.md -p private
hedgesync upload https://md.example.com diagram.png          # prints ![diagram](link)
hedgesync publish https://md.example.com/abc123              # the published URL; --slides, --all
hedgesync revisions https://md.example.com/abc123
hedgesync revisions https://md.example.com/abc123 ~1 --diff     # what changed since
hedgesync revisions https://md.example.com/abc123 ~3 --restore  # bring it back, as a new edit
hedgesync me https://md.example.com
hedgesync history https://md.example.com --pinned
hedgesync pin https://md.example.com/abc123                  # and unpin
hedgesync history-delete https://md.example.com/abc123       # drop it from your history
hedgesync export https://md.example.com -o notes.zip
hedgesync status https://md.example.com
```

`hedgesync --help` lists every command, and `hedgesync <command> --help`
(or `hedgesync help <command>`) describes its options, with examples.

Edits are sent as minimal changes to the live note, so collaborators'
cursors and the text around them are untouched. Commands that rewrite the
whole text through another program (`exec`, `transform`) merge three-way,
so edits others make while it runs are kept.

### Global options

```
--json                 Machine-readable output: one JSON object on stdout, errors included
-q, --quiet            No progress messages
-c, --cookie <COOKIE>  Session cookie (default: a cookie saved with hedgesync login --save)
                       [env: HEDGEDOC_COOKIE]
-H, --header <HEADER>  Extra HTTP header, "Name: value" (repeatable; also HEDGEDOC_HEADERS,
                       as JSON or "Name: value; Name2: value")
--no-color             No colours (also NO_COLOR=1)
--no-reconnect         Do not reconnect dropped realtime sessions
```

Options may come before or after the arguments, and `--` ends option
parsing (for text that starts with `-`). Status messages go to stderr, so
stdout can be piped.

Behind an HTTP proxy, `HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY` and
`NO_PROXY` apply to the HTTP requests and the realtime connection alike
(an `http://` proxy, tunnelled with `CONNECT`; credentials in its URL).
This includes sandboxes that only let traffic out through a proxy, such as
Claude Code's.

### Scripting examples

```sh
# Back up a note
hedgesync get https://md.example.com/abc123 -o backup.md

# Update a timestamp in a note
hedgesync replace https://md.example.com/abc123 'Last updated:.*' "Last updated: $(date)" --regex

# Every note tagged journal
hedgesync ls https://md.example.com -q -t journal | xargs -n1 hedgesync get

# An uploaded screenshot, appended
hedgesync upload https://md.example.com shot.png | hedgesync append https://md.example.com/abc123

# A log of every change
hedgesync watch https://md.example.com/abc123 --events --json >> changes.jsonl
```

## Authentication

Private, locked or protected notes need a HedgeDoc session cookie.
hedgesync uses, in order: `-c/--cookie`, the `HEDGEDOC_COOKIE` environment
variable, and a cookie saved for that server with `hedgesync login --save`.

### From a browser (OIDC, OAuth2, GitHub, SAML, ...)

These providers sign in through browser redirects, so hedgesync reuses the
session of a browser you are signed in with. Sign in to the server there,
then:

```sh
hedgesync login https://md.example.com --from-browser firefox --save
hedgesync login https://md.example.com -b chromium --profile Work --save
```

Supported: `firefox`, `librewolf`, `zen`, `chrome`, `chromium`, `brave`,
`vivaldi`, `edge`. hedgesync reads a copy of the browser's cookie database
(the browser may stay open), tries every profile and Firefox container,
freshest first, unless `--profile` names one, and keeps the first cookies
that the server's `/me` accepts. Native, Flatpak and Snap installs are
searched. Chromium-based browsers on Linux keep their cookie key in the
desktop keyring: install `secret-tool` (Debian/Ubuntu: `libsecret-tools`)
for GNOME Keyring, or `kwallet-query` for KDE. On macOS the Keychain asks
for permission. Chromium cookies on Windows are not supported (app-bound
encryption).

The imported session is the browser's own, so using either keeps both
alive, and `hedgesync logout` only forgets the cookie unless you pass
`--end-session` (which logs the browser out too).

### Email or LDAP

If the server has email or LDAP accounts, `login` signs in directly:

```sh
hedgesync login https://md.example.com -u user@example.com --save
hedgesync login ldap https://md.example.com -u username --save
export HEDGEDOC_COOKIE="$(hedgesync login https://md.example.com -u user@example.com)"
pass show hedgedoc | hedgesync login https://md.example.com -u user@example.com --password-stdin --save
hedgesync logout https://md.example.com      # ends the session and forgets it
```

The password is prompted for on the terminal, read from
`HEDGEDOC_PASSWORD`, or read from stdin with `--password-stdin`; never from
an argument, where other users could see it in the process list. HedgeDoc
answers a failed login exactly like a successful one, so every login is
checked against `/me`, and a wrong password is an error instead of a
useless cookie.

### Saved sessions

With `--save`, the cookie is stored for that server in
`~/.config/hedgesync/cookies.json` (mode 0600; `$XDG_CONFIG_HOME` and
`HEDGESYNC_COOKIE_FILE` are honoured, on Windows `%APPDATA%`), and later
commands pick it up. Without it, only the cookie is printed. Other programs
can read the same file; [docs/cookie-store.md](docs/cookie-store.md)
describes it.

HedgeDoc sessions expire after two weeks without use (by default), and any
request renews them:

```sh
hedgesync sessions                  # saved sessions, their source and last check
hedgesync sessions refresh          # renew them; re-import expired browser sessions
hedgesync sessions install-timer    # do that daily (systemd user timer, Linux)
```

`refresh` asks each server who you are, which renews a live session. An
expired session that came from a browser is imported again from the same
browser, as long as it is still signed in as the same account; password
logins have to be repeated. It exits with status 1 when a session needs
attention. `install-timer` writes
`~/.config/systemd/user/hedgesync-refresh.{service,timer}` and enables it;
logs are in `journalctl --user -u hedgesync-refresh`. Elsewhere, run
`hedgesync sessions refresh -q` from cron or launchd.

A cookie copied from a browser's developer tools works too:
`export HEDGEDOC_COOKIE='connect.sid=s%3A...'`.

## Permissions

| Permission | Who can view | Who can edit |
|---|---|---|
| `freely` | anyone | anyone |
| `editable` | anyone | signed-in users |
| `limited` | signed-in users | signed-in users |
| `locked` | anyone | the owner |
| `protected` | signed-in users | the owner |
| `private` | the owner | the owner |

Commands that edit check the permission first and say what is missing
(usually a login). Only the owner can change the permission, and notes
created anonymously have no owner.

## Editing from Neovim

`hedgesync edit <url>` opens a note in Neovim for live, keystroke-level
editing, with collaborators' cursors shown inline. The plugin
(`editors/nvim`) ships inside the binary; `edit` loads it for the session
if your config does not. To have `:Hedge` in every Neovim, install it:

```sh
hedgesync editor nvim install        # --lazy also writes a lazy.nvim spec
```

```vim
:Hedge open https://md.example.com/abc123
:Hedge browse                 " your notes: open, pin, create, search, revisions
:Hedge share                  " share the file you are editing, live
:Hedge follow                 " follow someone's cursor
:checkhealth hedgesync
```

Other editors get a temp file: each save is merged into the note, keeping
edits others made meanwhile.

```sh
hedgesync edit https://md.example.com/abc123 -e 'code --wait'
hedgesync edit                                   # browse your notes (Neovim)
# Write a commit message together: a note made from git's message file,
# linked for the person you pair with, written back when your editor closes
GIT_EDITOR='hedgesync edit --new --delete-after' git commit
```

The plugin runs `hedgesync bridge <url>`, which speaks newline-delimited
JSON on stdin and stdout and does all the operational transformation, so
other editors can reuse it. See [editors/nvim/README.md](editors/nvim/README.md);
the protocol is described in `crates/hedgesync-cli/src/bridge.rs`.

## Sharing a file

`hedgesync share` keeps a local file and a new note in sync, both ways,
until Ctrl+C. It works with any editor that reloads files on change:

```sh
hedgesync share main.go                                   # prints the link to give out
hedgesync share notes.txt https://md.example.com -p freely
hedgesync share main.go https://md.example.com/abc123     # join a shared file
```

## Mirroring notes

`hedgesync mirror` copies one note into another and keeps it in sync, live,
until Ctrl+C:

```sh
hedgesync mirror https://md.example.com/source https://md.example.com/target
hedgesync mirror https://md.example.com/a https://md.example.com/b --bidirectional
hedgesync mirror https://md.example.com/src https://md.example.com/dst --demote
# A player handout from the GM's note: <!-- gm -->...<!-- /gm --> and ::gm ...:: removed
hedgesync mirror https://md.example.com/gm https://md.example.com/players --strip gm
```

One-way mirrors can transform the text (`--demote`, `--promote`,
`--shift`, `--prepend`, `--append`, `--wrap-prefix`, `--wrap-suffix`) and
filter it (`--strip`, `--only`, `--strip-heading`, `--replace`, `--filter`
for any shell command). Filters fail closed: a block that is not closed
hides everything after it, and when `--filter` fails the target is not
updated. `--source-cookie` and `--target-cookie` mirror across servers.

## An assistant in a note

`hedgesync assistant` answers `@mentions` in a note with an agent of your
choice. Write `@claude ...` (or `@ai ...`), pause, and the answer streams in
below it as a quote, with the assistant's cursor visible. It sees the whole
note, so follow-ups work, and it is usable from any editor or a phone.

```sh
hedgesync assistant https://md.example.com/abc --agent claude              # Claude Code (claude -p)
hedgesync assistant https://md.example.com/abc --agent ollama:llama3.2     # a local model
hedgesync assistant https://md.example.com/abc --agent ./my-agent.sh       # anything: prompt on stdin
hedgesync assistant https://md.example.com/abc --api https://openrouter.ai/api/v1 \
  --model anthropic/claude-sonnet-4.5 --api-key-env OPENROUTER_API_KEY     # any OpenAI-compatible API
```

Everyone who can edit the note can use your agent (and your API credits);
`--allow <user>` limits it to these display names.

A request is taken once you pause typing (`--settle`, 2 s) and your cursor
has moved to another line; while your cursor is still in the paragraph, or
your editor has lost focus and the text does not end like a sentence, it
waits for a longer pause (`--hold`, 15 s), so half a sentence is not
answered (`--debug` logs why a request waits). Edit a
request while it is being answered and the agent starts over; delete it and
the reply goes too.

`--questions` answers every paragraph that ends in a question mark, no
mention needed (`--match <regex>` for other patterns). `--instructions
<file>` adds your rules to the agent's system prompt and `--context <file>`
(repeatable) gives it project files before the note; both are read again
for each request. `--no-tools` runs Claude Code with no tools, so it only
answers from what it is given:

```sh
hedgesync assistant https://md.example.com/abc --agent claude --no-tools --model sonnet \
  --questions --settle 5 --instructions rules.md --context plan.md --allow Alice
```

Replies are written under the login it runs with, so HedgeDoc's authorship
colours show them as yours; only the `> **name:**` label tells them apart.
HedgeDoc 1 takes authorship from the connection's account and clients
cannot set it, so for a separate identity sign in a second account into its
own cookie store and run the assistant with it (the note must let signed-in
users edit: `editable`, `limited` or `freely`):

```sh
export HEDGESYNC_COOKIE_FILE=~/.config/hedgesync/bot-cookies.json
hedgesync login https://md.example.com -u bot@example.com --save
hedgesync assistant https://md.example.com/abc --agent claude --name claude
```

To have an agent session that is already running answer instead (with its
own tools and memory), `hedgesync requests <url>` prints one line per new
request and claims it with a placeholder, for tools that turn a background
process's output into notifications, such as Claude Code's Monitor; the
agent answers with `hedgesync reply <url> <id> <text>`. `hedgesync watch
<url> --match <regex>` prints a line per new match of any pattern (ticked
boxes, headings) without claiming. Note text in these lines is quoted and
escaped so it cannot fake a line. The placeholder says what is going on
(working, edited, the agent's progress, not being read while `requests` is
stopped) until the answer replaces it, and `hedgesync requests <url>
--status` lists the open requests and whether a listener runs. See
[docs/agents.md](docs/agents.md#requests-as-lines-for-a-monitor).

It runs until stopped and reconnects on its own. To keep it running after
the terminal closes: `systemd-run --user --unit hedgesync-assistant
hedgesync assistant <url> ...` (log: `journalctl --user -u
hedgesync-assistant -f`).

## A shared terminal

`hedgesync terminal <url>` turns a code block in the note into a shell
that everyone in the note can see. Type a command after the `$` prompt and
press Enter; hedgesync runs it on the machine where it is running, streams
the output into the note and adds a new prompt:

````markdown
```terminal
$ cd ~/project && git log --oneline -2
a4b5e57 Release 2.1.0
f9d0028 Add cursor sharing
$
```
````

- The block is added at the end of the note if there is none (`--block`
  picks another info string). One shell runs for the whole session, so
  `cd`, variables and functions persist; `--shell` picks it (bash, else sh).
- Input that spans several lines (heredocs, pasted scripts) runs once it
  ends in an empty line.
- Commands get no stdin and no TTY: editors, pagers and password prompts do
  not work. Output is capped at `--max-output` characters per command, and
  `--timeout` kills runaway commands (restarting the shell).
- Ctrl+C ends the session and marks the block `[terminal closed]`.

**Security:** running commands means a shell on your machine, as you. By
default only the account behind your session cookie may run commands, so
you can drive it from your browser. Input that anyone else touched is
refused, not run. `--allow-user <id>` names other accounts (ids are in
`hedgesync users <url> --json`), and `--anyone` lets everyone who can edit
the note in.

## Writing into notes over HTTP

`hedgesync serve` is a small HTTP endpoint for scripts and webhooks (Home
Assistant, CI, monitoring, a phone shortcut). Only the notes you list are
reachable, and edits merge live with what people are typing:

```sh
hedgesync serve --note ops=https://md.example.com/abc --host 0.0.0.0 --token "$TOKEN"

curl -H "Authorization: Bearer $TOKEN" --data-binary '- deploy finished' \
  'http://box:8787/notes/ops/append?section=Timeline&stamp=1'
```

`GET /notes/<name>`, `POST /notes/<name>/append` and `/prepend`,
`PUT /notes/<name>`; `section=<heading>` targets a section, `stamp=1` adds
the time. Without a token it only listens on loopback.

## Clipboard across devices

A private note as a clipboard: copy on one machine, paste on another, or
open the note in a phone's browser.

```sh
hedgesync clip setup https://md.example.com   # once: creates a private note
echo 'some text' | hedgesync clip              # copy
hedgesync clip                                  # paste the newest entry
hedgesync clip list                             # older entries (hedgesync clip paste 3, ...)
hedgesync clip watch --to-clipboard             # note to this clipboard, live
hedgesync clip copy --image shot.png            # images too (uploaded, shown in the note)
hedgesync clip paste -o shot.png                # an image entry, saved
```

`watch --from-clipboard` also adds what you copy on this machine to the
note, skipping entries password managers mark as secret.

## Notes for AI agents

The full guide, with setups for Claude Code, Codex, Cursor, VS Code and
Gemini, the security model and running the HTTP server, is
[docs/agents.md](docs/agents.md).

Agents can use the CLI directly; the bundled skill teaches them how (when
to use it, safe live edits, the MCP server):

```sh
hedgesync agent install              # ~/.claude/skills and/or ~/.agents/skills
hedgesync agent config codex         # MCP setup for claude, codex, cursor, gemini, vscode
```

In Claude Code, the plugin brings the skill and the MCP server in one go
(it asks for your server URL; the `hedgesync` binary must be installed):

```sh
claude plugin marketplace add tionis/hedgesync
claude plugin install hedgesync@hedgesync
```

### MCP

`hedgesync mcp` is a [Model Context Protocol](https://modelcontextprotocol.io)
server on stdio, so agents can work in notes next to people:

```sh
claude mcp add hedgesync -- hedgesync mcp --server https://md.example.com
```

| Group | Tools |
|---|---|
| `read` | `list_notes`, `search_notes`, `read_note` (whole, by `section` or by `lines`), `wait_for_change` |
| `edit` | `edit_note` (replace exact text), `edit_section` (replace or add to the section under a heading), `append_to_note`, `write_note` |
| `create` | `create_note` |

Edits go through live sessions, like typing: they merge with what people
write at the same moment, show up in their editors at once, and the
agent's cursor marks where it worked. `wait_for_change` returns what people
changed since the agent last looked, so an agent can take requests written
into a note; the `work_in_note` prompt sets that up. Notes are also
resources (the note URL is the resource URI), and subscribers are told when
they change. Logins are the CLI's.

In Claude Code, `--channel <note>` pushes requests written in a note into
the running session instead: someone writes `@claude ...`, the agent gets
it as a [channel](https://code.claude.com/docs/en/channels) event, and its
`reply` appears below the request; the plugin has options for it (see
[docs/agents.md](docs/agents.md#requests-pushed-to-claude-code-channel)).

Limit what an agent can do:

```sh
hedgesync mcp --read-only                         # read tools only
hedgesync mcp --tools read,edit                   # no creating notes
hedgesync mcp --note https://md.example.com/plan  # only this note (repeatable)
```

Over HTTP (Streamable HTTP, at `/mcp`), for agents on other machines and
hosted ones:

```sh
hedgesync mcp --http 8788                          # this machine only, no sign-in
hedgesync mcp --http 0.0.0.0:8788 --token "$SECRET" # a fixed bearer token
hedgesync mcp --http 8788 --public-url https://mcp.example.com \
  --owner https://you.example.com                  # OAuth 2.1, signing in with IndieAuth
claude mcp add --transport http hedgedoc https://mcp.example.com/mcp
```

With `--owner`, hedgesync is its own OAuth 2.1 authorization server, as the
MCP spec expects: agents register (Client ID Metadata Documents or dynamic
registration), you approve them in the browser and prove who you are with
[IndieAuth](https://indieauth.spec.indieweb.org/), and the agent gets
tokens whose scopes (`read`, `edit`, `create`) pick its tools. Everyone let
in works as the machine's HedgeDoc login. The server speaks the current
protocol revision (2026-07-28) and the 2025 revisions.

## Macros

`hedgesync macro` replaces triggers in a note with computed values: once,
or with `--watch` continuously, as people type them.

```sh
hedgesync macro <url> --built-in --watch           # ::date::, ::time::, ::datetime::, ::ts::
hedgesync macro <url> --text '::sig::=— Signed by Bot'
hedgesync macro <url> --regex '/TODO/gi=DONE'
hedgesync macro <url> --exec '/::calc\s+(.+?)::/i:echo {1} | bc -l' --watch
hedgesync macro <url> --block 'sort:sort' --watch
hedgesync macro <url> --exec '/::ask\s+(.+?)::/i:llm {1}' --stream --track-state --watch
hedgesync macro <url> --config macros.json --watch
```

- `--text 'trigger=replacement'`: literal text; `'trigger=$(cmd)'` uses a
  command's output.
- `--regex '/pattern/flags=replacement'`: `$&` is the match, `$1`, `$2`...
  the groups.
- `--exec '/pattern/flags:command'`: the match becomes the command's
  output. If the command fails, the trigger stays.
- `--block 'name:command'`: the lines between `::BEGIN:name::` and
  `::END:name::` (each marker on its own line) go to the command's stdin,
  and its output replaces the block, markers included.
- `--stream` shows an `--exec` command's output as it comes;
  `--track-state` keeps the trigger and marks it `→` while running, `✓`
  when done, `✗` on failure, and marked triggers never run again.

In exec and block commands, `{0}` is the match, `{1}`, `{2}`... its groups,
`{DOC}` the whole note, `{BEFORE}` and `{AFTER}` the text around the match,
and `{CONTENT}` a block's content. Commands run through the shell, but note
content never becomes part of the command text: each placeholder becomes a
reference to an environment variable (`HS_1`, `HS_DOC`, ...), so text like
`$(rm -rf ~)` in the note arrives as a literal argument. Write placeholders
bare or inside quotes; each expands to exactly one argument. They expand
as POSIX shell variables (`"${HS_1}"`), so they don't work on Windows, where
commands run in `cmd`; commands without placeholders do.

A config file holds any mix:

```json
{
  "macros": [
    { "type": "text", "trigger": "::sig::", "replacement": "— Signed by Bot" },
    { "type": "regex", "pattern": "/TODO/i", "replacement": "DONE" },
    { "type": "exec", "pattern": "/::ask (.+?)::/", "command": "llm {1}",
      "streaming": true, "trackState": true, "lineBuffered": true },
    { "type": "block", "name": "sort", "command": "sort" },
    { "type": "builtin", "name": "date" }
  ]
}
```

In `--watch` mode only text touched by someone else's edit can trigger a
macro; macro output never does. `--section-heading`, `--section-lines` and
`--section-regex` limit macros to part of the note.

**Security:** anyone who can edit the note can trigger your exec and block
macros and choose their input. Shell injection is not possible, but the
command still acts on that input: `cat {1}` lets collaborators read any
file you can read, and `bash -c {1}` runs whatever they write. Restrict who
can trigger them with `--allow-user <id>` (account ids cannot be spoofed;
`--user-filter` matches display names, which can), and only template
commands that are safe for any input.

## Pranks

`hedgesync prank` connects to a note and reacts to what people type in it,
in real time, until Ctrl+C. Combine any of:

| Option | What happens |
|---|---|
| `--stutter <%>` | a typed character comes out twice: "hhello" (`--stutter-deletes`: a backspace may eat one more) |
| `--fat-fingers <%>` | a neighbouring key is hit instead: "hrllo" (`--keyboard qwertz` for German keyboards) |
| `--transpose <%>` | a letter swaps with the one before it: "teh" |
| `--sticky-caps <%>` | shift gets stuck for a run of letters: "HELLo" or "hElLo" |
| `--echo <%>` | a finished word is doubled: "the the" |
| `--homoglyphs <%>` | letters become identical-looking ones from another script; search and spell checking break |
| `--haunt <%>` | a burst of typing quietly disappears a few seconds after it ends |
| `--ghost <seconds>` | about this often, your cursor appears next to the victim, types a remark (`--ghost-message`) and erases it |
| `--ghost-persona <text>` | an AI agent writes the ghost's remarks in character, reacting to what the victim just wrote; `--ghost-linger` leaves them in |
| `--bombs <%>` | a ticking `💣15` appears near the victim; deleting it defuses it, otherwise it blasts a crater of `▓▒░` rubble across the surrounding lines (`--fuse`, `--blast`) |
| `--deny <user>` | everything that user types is reverted at once |
| `--rule <text>` | an AI agent rewrites what victims write to follow the rule |

`<%>` is a chance from 0 to 100: per typed character, per finished word for
`--echo`, per edit for `--bombs`, per burst of typing for `--haunt`. Pastes
(more than 10 characters at once) are left alone, and edits hedgesync
itself makes are never pranked.

By default everyone who edits the note is pranked, **your own browser
included**. Narrow it down with `--only <user>`, `--except <user>` (wins
over everything, `--deny` included), `--spare-me` (never the account you
are signed in as), `--allow-user <id>` and `-U, --user-filter <regex>`. A
`<user>` is an account id (matched exactly) or a display-name regex
(case-insensitive: `bob` also matches "Bobby", `^bob$` only Bob). People
can rename themselves, so ids are the safer choice; the online users and
their ids are printed at start.

```sh
hedgesync prank https://md.example.com/abc --stutter 5 --fat-fingers 3 --spare-me
hedgesync prank https://md.example.com/abc --only '^bob$' --transpose 5 --echo 10 --bombs 3 --ghost 90
hedgesync prank https://md.example.com/abc --deny mallory
hedgesync prank https://md.example.com/abc --rule 'Everything is written in pirate speak' \
  --except alice --spare-me --agent claude
hedgesync prank https://md.example.com/abc --only '^bob$' --ghost 45 \
  --ghost-persona 'a sarcastic, snarky ghost' --agent claude
```

`--rule` and `--ghost-persona` take the same agents as `hedgesync
assistant` (`--agent claude`, `llm`, `ollama:<model>`, any command, or
`--api <url> --model <model>`). Once a victim pauses (`--settle`, default
1.5 s), each paragraph they touched goes to the agent on its own, with up
to 3000 characters of the note around it, and the answer is applied as a
minimal edit if the paragraph is still unchanged. The agent's response time
is the delay people notice, so a small model works best; `--api` is
quickest, and `--agent claude` defaults to Haiku here. What victims write
ends up in the agent's prompt, so `--agent claude` runs without tools or
MCP servers; a custom `--agent` command runs as you, with whatever access
it has.

## Library

`hedgesync-core` (MIT OR Apache-2.0) is the protocol core the CLI, the
WASM build and other programs (Vulcan, the Obsidian plugin) are built on:
the realtime session as a sans-IO state machine, ot.js text operations
(UTF-16 offsets, like HedgeDoc), three-way merge and conditional writes,
presence and cursors, catching up after reconnects, HedgeDoc's HTTP API,
note links, and the cookie store. It comes with a blocking client
(feature `blocking`, the default) and an async one on tokio (feature
`tokio`). It is not on crates.io yet; depend on it from git:

```toml
[dependencies]
hedgesync-core = { git = "https://github.com/tionis/hedgesync" }
```

```rust
use std::time::Duration;

use hedgesync_core::blocking::{Client, ClientConfig};
use hedgesync_core::cookie_store::{self, CookieStore};
use hedgesync_core::Event;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let server = "https://md.example.com";
    let mut config = ClientConfig::new(server);
    // Reuse the login saved by `hedgesync login --save` (optional).
    if let Some(path) = cookie_store::default_path() {
        config.cookie = CookieStore::new(path).get(server)?.map(|s| s.cookie);
    }
    let client = Client::new(config)?;

    let mut live = client.open("abc123")?;
    let text = format!("{}\n- added by a program\n", live.text().trim_end());
    live.set_text(&text)?; // sent as a minimal edit
    live.flush(Duration::from_secs(10))?; // until the server has it

    // Print the text whenever someone else changes it.
    while let Some(event) = live.next_event(None)? {
        if let Event::Remote { .. } = event {
            println!("{}", live.text());
        }
    }
    Ok(())
}
```

`cargo doc -p hedgesync-core --open` documents the rest: `merge` and
`replace_if_unchanged` for writes that keep concurrent edits, cursors and
presence, the HTTP calls (`Client::create`, `history`, `revisions`, ...),
`tokio_client` for many sessions in one runtime, and `session::Session` for
driving the protocol over a transport of your own.

### WASM

`hedgesync-wasm` exposes the session and merge to JavaScript, with the
transport left to the host. The Obsidian plugin embeds it; `js/host.mjs`
drives it in Node. Build it with `crates/hedgesync-wasm/build.sh` (needs
the `wasm32-unknown-unknown` target and a matching `wasm-bindgen` CLI).

## How it works

HedgeDoc 1 keeps each open note on the server and syncs it over Socket.IO
with operational transformation (ot.js). hedgesync does what the browser
editor does: it gets a session cookie (HedgeDoc needs one even for
anonymous visitors), connects to the note's Socket.IO channel, receives the
text and its revision, and from then on sends its edits as operations and
transforms them against everyone else's, so all clients converge on the
same text. When the connection drops, it reconnects, fetches the operations
it missed, and resends or confirms its own unacknowledged ones.

## Development

```sh
git clone https://github.com/tionis/hedgesync && cd hedgesync
cargo test --workspace
cargo run -p hedgesync-cli -- --help
```

[AGENTS.md](AGENTS.md) has the commands (tests, clippy, fmt, release
builds, the WASM build), the layout and the conventions. Tests run offline
against `hedgesync-testserver`, an in-process HedgeDoc 1 stand-in.

## License

hedgesync is licensed under either of [MIT](LICENSE-MIT) or
[Apache-2.0](LICENSE-APACHE), at your option: the crates, the Neovim plugin
and the Agent Skill alike. Versions up to 2.7.0 (TypeScript) were released
under the AGPL-3.0.

Contributions are welcome: issues and pull requests on
[GitHub](https://github.com/tionis/hedgesync).

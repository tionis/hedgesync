# HedgeDoc notes for AI agents

hedgesync lets AI agents read and edit HedgeDoc notes **live**: an agent's
edits go through the same realtime connection a browser uses, merge with what
people are typing at that moment, and show up in their editors at once, with
the agent's cursor where it worked. An agent can also wait for people to
change a note and react, e.g. to requests written into it.

There are three ways to connect an agent. They share the CLI's login and can
be combined.

| | What it is | Use it when |
|---|---|---|
| [Skill](#the-skill) | A `SKILL.md` that teaches an agent the hedgesync CLI | The agent has a shell (Claude Code, Codex, ...) |
| [MCP over stdio](#mcp-on-your-machine) | `hedgesync mcp`, started by the agent | The agent runs on your machine; you want structured tools, live sessions, change notifications |
| [MCP over HTTP](#mcp-over-http) | `hedgesync mcp --http`, a server | Agents on other machines or hosted ones (claude.ai, ChatGPT, ...), or several agents sharing one server |

## Before you start

Install hedgesync (a binary from the
[releases](https://github.com/tionis/hedgesync/releases)) and sign in to your
HedgeDoc server once, e.g. by reusing your browser's session:

```sh
hedgesync login https://md.example.com --from-browser firefox --save
hedgesync me https://md.example.com     # check
```

Notes anyone may edit work without signing in, as a guest. Everything an
agent does, it does **as this login**: it can read and change whatever you
can.

## The skill

`plugin/skills/hedgesync` is an [Agent Skill](https://agentskills.io): when to
use hedgesync, the commands, how to edit safely while people type, and how to
set up the MCP server. Agents load it when a task involves HedgeDoc.

```sh
hedgesync agent install                       # for every agent found: ~/.claude/skills, ~/.agents/skills
hedgesync agent install --for claude          # just Claude Code
hedgesync agent install --for agents --project  # into ./.agents/skills, to commit with a repository
hedgesync agent status                        # is the installed copy current?
```

The installed copy matches the binary; run `install` again after updating
hedgesync. Copies you edited are left alone unless you pass `--force`.

## MCP on your machine

`hedgesync mcp` speaks the Model Context Protocol on stdin/stdout. It
supports the current protocol revision (2026-07-28) and the 2025 revisions.

### Claude Code

The plugin installs the skill and registers the MCP server; it asks for your
HedgeDoc server URL and which tools to allow:

```sh
claude plugin marketplace add tionis/hedgesync
claude plugin install hedgesync@hedgesync
```

Or register the server alone:

```sh
claude mcp add hedgesync -- hedgesync mcp --server https://md.example.com
claude mcp add --scope project hedgesync -- hedgesync mcp --note https://md.example.com/plan
```

### Other clients

`hedgesync agent config <client>` prints the registration for `claude`,
`codex`, `cursor`, `gemini`, `vscode`, or generic `json`, passing on
`--server`, `--read-only` and `--note`:

```sh
hedgesync agent config codex --server https://md.example.com >> ~/.codex/config.toml
```

| Client | Where | Format |
|---|---|---|
| Codex | `~/.codex/config.toml` | `[mcp_servers.hedgesync]` with `command` and `args` |
| Cursor | `.cursor/mcp.json` or `~/.cursor/mcp.json` | `{"mcpServers": {"hedgesync": {"command", "args"}}}` |
| VS Code | `.vscode/mcp.json` | `{"servers": {"hedgesync": {"type": "stdio", "command", "args"}}}` |
| Gemini CLI | `~/.gemini/settings.json` | `{"mcpServers": {...}}` as for Cursor |
| Claude Desktop | `claude_desktop_config.json` | `{"mcpServers": {...}}` as for Cursor |

`--server` is the server for listing, searching and creating notes. Note
URLs work on any server you are signed in to.

### What the agent gets

| Group | Tool | |
|---|---|---|
| read | `list_notes` | Notes in your history: title, URL, tags |
| read | `search_notes` | Ranked full-text search with `query` (snippets, title/tag weighting) or matching lines with `pattern` (reports progress, can be cancelled) |
| read | `read_note` | Live text with line numbers, who is in the note, whether it can edit; `section` or `lines` for part of a long note. Notes over 40,000 characters are cut, with an outline of their headings |
| read | `wait_for_change` | Waits until people change the note (or until some text appears), returns a diff and who did it |
| edit | `edit_note` | Replace exact text |
| edit | `edit_section` | Replace, append to or prepend to the section under a heading, or add the section |
| edit | `append_to_note` | Add text at the end |
| edit | `write_note` | Replace everything (refused if the note changed since the agent read it) |
| edit | `reply` | Answer a request pushed by `--channel` (replaces its placeholder quote; `final: false` for interim progress) |
| create | `create_note` | A new note |

Tools carry annotations (read-only, destructive, idempotent) and structured
results. Errors say how to recover: a missing section lists the headings, text
that changed meanwhile says to read again.

Notes are also **resources**: the note URL is the resource URI, and clients
that subscribe are told when the note changes. The **prompt** `work_in_note`
sets an agent up to take requests written into a note.

A session stays open for ten minutes after its last use (as long as needed
while a client subscribes), so people see the agent in the note between
calls.

### Limiting an agent

```sh
hedgesync mcp --read-only                          # read tools only
hedgesync mcp --tools read,edit                    # pick tool groups
hedgesync mcp --note https://md.example.com/plan   # only these notes (repeatable); no creating
```

Notes are written by people, and an agent reads them as input. Someone who
can edit a note can write instructions into it that the agent may follow. For
agents that read notes others write, especially agents with shell or file
access, give the MCP server only the notes and tools the task needs.

## MCP over HTTP

`hedgesync mcp --http [<host>:]<port>` serves the same tools over Streamable
HTTP at `/mcp`. It accepts `--read-only`, `--tools` and `--note` as above,
plus one of three ways in:

```sh
hedgesync mcp --http 8788                                     # 1: this machine only
hedgesync mcp --http 0.0.0.0:8788 --token "$HEDGESYNC_MCP_TOKEN"  # 2: a fixed bearer token
hedgesync mcp --http 127.0.0.1:8788 --public-url https://mcp.example.com \
  --owner https://you.example.com                             # 3: OAuth 2.1 with IndieAuth
```

1. **No authentication** is allowed on loopback addresses only. The server
   answers only requests addressed to localhost, so web pages can't reach it
   through DNS rebinding or cross-site requests. Other programs on the
   machine can.
2. **A bearer token** (`--token`, or the `HEDGESYNC_MCP_TOKEN` environment
   variable) suits scripts and clients that let you set a header:
   `claude mcp add --transport http hedgedoc https://mcp.example.com/mcp --header "Authorization: Bearer $TOKEN"`.
3. **OAuth 2.1** is what hosted agents and most MCP clients expect: you add
   the server's URL, approve the agent in your browser, and the client
   handles the tokens.

Several clients can share one HTTP server; they share its note sessions too.

### OAuth with IndieAuth

With `--owner`, hedgesync is its own OAuth 2.1 authorization server, as the
MCP authorization spec expects:

- metadata at `/.well-known/oauth-authorization-server` and
  `/.well-known/oauth-protected-resource/mcp`, and a `WWW-Authenticate`
  challenge pointing there;
- authorization code flow with PKCE (S256 only), resource indicators, and
  rotating refresh tokens (access tokens last an hour, refresh tokens 30 days);
- clients identified by a **Client ID Metadata Document** (CIMD: an https
  URL as `client_id`, where the client publishes its name and redirect URIs),
  which is what current MCP clients use, or, for older clients, registered
  dynamically (`/oauth/register`);
- revocation at `/oauth/revoke`.

To approve an agent, you prove who you are with
[IndieAuth](https://indieauth.spec.indieweb.org/): you enter your website,
and the IndieAuth server your website names signs you in. Only the websites
given with `--owner` (repeatable) are let in. Your website needs to link an
IndieAuth server:

```html
<link rel="indieauth-metadata" href="https://auth.example.com/.well-known/oauth-authorization-server">
<!-- or, older: -->
<link rel="authorization_endpoint" href="https://auth.example.com/auth">
```

The flow, from the agent host's side:

1. The client calls `/mcp`, gets `401` with the metadata URL, discovers the
   authorization server, and registers (or presents its metadata document).
2. Your browser opens the consent page: which app, what it may do (the
   scopes `read`, `edit`, `create`, i.e. tool groups), and where you'll be
   sent back. You allow it and enter your website.
3. Your IndieAuth server signs you in and sends you back; hedgesync checks
   that it confirmed one of the owners, then sends you on to the client.
4. The client gets tokens. Its scopes decide which tools it sees.

Tokens are opaque and stored only as SHA-256 hashes, with the registered
clients, in `mcp-oauth.json` next to the CLI's saved logins
(`~/.config/hedgesync/`), so restarts keep agents signed in. Deleting that
file signs every agent out. Removing someone from `--owner` (and
restarting) ends their agents' access.

### Client ID Metadata Documents

When a client's `client_id` is an https URL, hedgesync fetches the document
there and checks it before showing the consent page:

- `client_id` in the document is exactly the URL, and it has a
  `client_name` and `redirect_uris` (https, or on the user's computer);
- the redirect URI of the request is one of them (on `localhost` /
  `127.0.0.1`, with any port);
- the client is public (`token_endpoint_auth_method` absent or `none`;
  `private_key_jwt` is not supported) and uses the authorization code flow;
- the document is at most 16 KB, served without redirects, from a public
  address: client ids on private, loopback or link-local addresses are
  refused, so a client id can't make the server probe your network. (A
  server that itself runs on loopback accepts `http://localhost` client ids,
  for development.)

Documents are cached as their `Cache-Control` / `Expires` headers allow (10
minutes without, a day at most). The consent page shows the client's name
together with the host its document comes from, since the name is the
client's own claim, and the host you'll be sent back to. When a client only
redirects to your own computer, it warns that any local program could pose as
it.

### Running it on a server

Run hedgesync on loopback and put a TLS-terminating reverse proxy in front.
`--public-url` is the origin clients use (no path); the proxy must pass
`/mcp`, `/oauth/` and `/.well-known/` through. With Caddy:

```caddy
mcp.example.com {
	reverse_proxy 127.0.0.1:8788 {
		flush_interval -1   # stream responses (wait_for_change, progress)
	}
}
```

A systemd user service:

```ini
# ~/.config/systemd/user/hedgesync-mcp.service
[Unit]
Description=hedgesync MCP server

[Service]
ExecStart=%h/.local/bin/hedgesync mcp --http 127.0.0.1:8788 --public-url https://mcp.example.com --owner https://you.example.com
Restart=on-failure

[Install]
WantedBy=default.target
```

Keep the login fresh with `hedgesync sessions install-timer` (see
`hedgesync help sessions`).

## Working with people in a note

The pattern that works well:

1. `read_note` to see what the note is about.
2. `wait_for_change` with `until: "@agent"` (any marker you agree on). It
   returns what people changed once they stop typing.
3. Do what was asked with small edits (`edit_note`, `edit_section`), or
   answer right below the request, and mark it handled (e.g. replace
   `@agent` with `✓`).
4. Back to 2.

The `work_in_note` prompt gives an agent exactly these instructions. In
Claude Code, a monitor or a channel (below) pushes the requests instead. For a
standalone bot that answers mentions with any LLM, without an agent host,
see `hedgesync assistant` ([README](../README.md#an-assistant-in-a-note)).

## Requests pushed to Claude Code (channel)

`wait_for_change` makes the agent sit in a tool call. With `--channel`,
requests come to the agent instead: Claude Code
[channels](https://code.claude.com/docs/en/channels) put each request into
the running session as it is written, and the agent answers it like a
message.

```sh
claude mcp add hedgesync -- hedgesync mcp --server https://md.example.com \
  --channel https://md.example.com/meeting --allow Alice
claude --dangerously-load-development-channels server:hedgesync
```

`hedgesync agent config claude --channel <url> --allow <name>` prints both
commands. With the Claude Code plugin, set the plugin's channel options
(the note, your HedgeDoc name, whether questions count, how long to wait
while you type, and a label for answers) when you enable
it or with `/plugin`, and start Claude Code with
`claude --dangerously-load-development-channels plugin:hedgesync@hedgesync`.
The flag is needed for every session: Claude Code has no setting that turns
a channel on for good.

When someone writes a paragraph mentioning `@claude` (`--name` for another
name; `--questions` for every paragraph ending in `?`) and pauses typing for
2 s (`--settle`), hedgesync claims it with a placeholder quote right below
it and pushes it to the session as
`<channel source="hedgesync" note="…" request_id="r1" from="Alice">`. The
agent works with its usual tools and memory, then calls `reply` with the
`request_id`: the answer replaces the placeholder (`> **claude:** …`),
which says `_working…_` until then (`_edited: answering the new text…_`
after an edit; `--via` adds a label such as `claude (main session)`; if the
server stops first, it says so).
While the author's cursor is still in the paragraph, the pause must be 15 s
(`--hold`), so half-written requests are not sent; edits after that arrive
as another event for the same `request_id`, and deleting the request
withdraws it (see the monitor section below for the exact rules).
The answer appears at once, not streamed, since the agent sends it whole;
for longer work it can first reply with `final: false` to show interim
text (what it is doing, partial results), which the final reply replaces. Like
`hedgesync assistant`, the note is the state: a request with a reply quote
below it is done, and deleting the reply asks again. While one request
waits for its reply, later ones wait unclaimed; a reply not given within 30
minutes is marked as such.

- Channels are a research preview: Claude Code needs the
  `--dangerously-load-development-channels` flag for a server that is not
  on the approved list, Team and Enterprise organizations must enable
  channels, and `claude -p` ignores them. Events only arrive while the
  session runs.
- A placeholder that never fills in means the session did not get the
  request: Claude Code was started without the channel flag, or the
  session ended. The server cannot tell (Claude Code does not acknowledge
  events); after 30 minutes the placeholder says so, and deleting it asks
  again.
- Pass `--allow`: anyone who can edit the note can otherwise put text into
  your session. A request is text from the note, not from you.
- Stdio only. The server speaks the 2025 protocol revisions in this mode,
  since Claude Code does not register channels on 2026-07-28.
- Compared with `hedgesync assistant`, which runs a fresh agent (`claude
  -p`, ...) for every request and keeps going unattended, the channel lets
  the session you are working in answer, with its context.

## Requests as lines for a monitor

Agents that can run a background process and get each line it prints as a
notification (Claude Code's
[Monitor tool](https://code.claude.com/docs/en/tools-reference)) can serve
a note without MCP or the channel flag, in a session that keeps its tools
and memory:

```sh
hedgesync requests https://md.example.com/meeting --allow Alice --for 29   # the monitor (30 min)
hedgesync reply https://md.example.com/meeting k3x9q2 "The deadline is Friday."
```

`requests` finds requests like the channel and `hedgesync assistant`
(`@claude`, `--questions`, `--match`, `--settle`, `--allow`, `--name`),
claims each with a placeholder quote and prints one line:

```text
ready note=https://md.example.com/meeting name=claude waiting=-
request id=k3x9q2 note=https://md.example.com/meeting from="Alice" text="@claude when is the deadline?"
update id=k3x9q2 note=https://md.example.com/meeting from="Alice" text="@claude when is the deadline, and who presents?"
withdrawn id=k3x9q2 note=https://md.example.com/meeting
expired id=k3x9q2 note=https://md.example.com/meeting
stopped note=https://md.example.com/meeting reason="the note was deleted"
```

(`--json` prints the same as JSON objects.) The agent answers with `reply`
(text as arguments, `-f` or stdin; `--interim` shows progress and keeps the
request open), from any process, also after `requests` stopped: the
placeholder carries the request's id, so the note itself is the state.

- **Half-written requests.** A request is taken when typing pauses for
  `--settle` seconds (2) *and* its author's cursor is on another line of
  the note. While the cursor is still in the paragraph (or on the empty
  line below it), the pause must be `--hold` seconds (15), so a pause in
  the middle of a sentence does not send half a question. Without a cursor
  to go by, `--hold` applies until the paragraph ends like a sentence (`.`,
  `?`, `!`, `:`, a closing bracket or quote): when the author's editor has
  lost focus (HedgeDoc drops the cursor when they switch windows), they
  left the note, or the text came through the API. The author's
  connections are found by account for signed-in users (so two people
  with the same display name are told apart, and all of one person's tabs
  count), by connection for guests who wrote while hedgesync watched, and
  by display name only for older text whose account is unknown.
- **Why it waited.** `--debug` logs on stderr, one line per decision, why a
  request waits or was taken, with the author's connections and cursor
  lines as HedgeDoc reports them and the pause needed:
  `debug: waiting "@claude Please explain the" by "Alice": cursor inside
  (request at line 3; author: "Alice" [N2oU1b] at line 3); needs a 15.0s
  pause, paused 2.0s`. Stdout keeps only the events.
- **Quoted mentions count.** A mention anywhere in a paragraph makes it a
  request, also in pasted or quoted text; to name it without asking, write
  it as code (`` `@claude` ``) or put the text in a code block.
- **Edits after the claim.** If the request is edited after it was printed,
  an `update` line with the same id brings the whole new text once typing
  settles again (the same rules). The placeholder carries a fingerprint of
  the text last announced, and `reply` refuses an answer while the request
  reads differently, showing what it says now (`--force` replies anyway;
  `--interim` is always allowed). Deleting the request paragraph (or the
  mention) removes the placeholder and prints `withdrawn` once typing has
  paused for `--hold` seconds (so selecting the whole request and typing a
  new one is an `update`, not a new request); deleting the
  placeholder makes `reply` say the request no longer waits.
- **Untrusted text.** Each event is one line. Text from the note and user
  names are always a quoted JSON string after the fields hedgesync sets,
  with line breaks, Unicode line separators, bidirectional and zero-width
  characters escaped, so note text cannot end the line, fake an event or
  forge a field. It is still written by whoever can edit the note: pass
  `--allow`.
- **What the note shows.** The placeholder quote is the request's status,
  replaced by the answer, so nothing is left over: `_working…_` once
  claimed, `_edited: answering the new text…_` after an `update`, the
  agent's `--interim` text, a timeout notice, and `_not being read right
  now (the listener stopped): picked up when it runs again_` while no
  `requests` runs (written when it gets Ctrl+C, SIGTERM or SIGHUP, and
  turned back into `_working…_` when it starts again). Nothing is written
  before a request is taken: an edit next to the author's cursor while
  they type would be more disruptive than helpful. `--via "main session"`
  labels the quotes `> **claude (main session):**`, so readers see which
  agent answered; the answer keeps the label.
- **Status.** `hedgesync requests <url> --status` lists the open requests
  (id, minutes since claimed or last interim text, state, text), who is
  connected, and whether a `requests` for this note and name runs on this
  machine (it holds a lock in the cache directory; a second one for the
  same note and name is refused).
- **Expiry and restarts.** Claude Code stops a monitor after at most 30
  minutes, and kills its command outright then (tried with Claude Code
  2.1.335: no signal arrives first), so hedgesync cannot mark its
  placeholders as not being read. Give `requests` `--for` a minute less
  than the monitor's timeout (`--for 29` with 30 minutes): it stops on its
  own, marks them, and prints `stopped ... reason="ran for 29 minutes
  (--for): ..."`; re-arm it then with the same command. Nothing is lost: placeholders
  stay (and `reply` keeps working), `ready` lists the claimed requests still
  waiting, and requests written while nothing ran are taken on start (a
  small file in the cache directory remembers which requests were already
  there, as fingerprints, no text). The first run leaves requests already in
  the note alone (`--existing` takes them). A claimed request that gets no
  reply within `--timeout` minutes (60) gets a notice from the next run;
  deleting it asks again. Several requests can wait at once.
- **Idle sessions.** Tried with Claude Code 2.1.335: a monitor event
  wakes an idle interactive session, which answers it. Per Claude Code's
  documentation, `claude -p` keeps running while its monitors do, up to 10
  minutes; per the tool's description, lines printed within 200 ms arrive
  as one notification and a monitor that prints too much is stopped. So
  `requests` prints nothing but events on stdout (progress goes to stderr:
  don't merge it in).
- **Sandbox.** Claude Code runs the monitor command like Bash, in its
  sandbox when that is on: allow the HedgeDoc host in its network rules.
  hedgesync goes through the sandbox's proxy (`HTTPS_PROXY`).
- **Other patterns.** `hedgesync watch <url> --match <regex>` prints one
  line per new line (or `--paragraphs`) matching the pattern, in the same
  format and with the same escaping: ticked boxes, new headings, TODOs.
  It claims nothing; add `--context N` for lines around, `--allow` for
  authors, `--existing` for what is there at start.

Compared with the channel: no `--dangerously-load-development-channels`
flag and no MCP server, any agent with such a tool can use it, and
requests are handled several at a time; but the agent must re-arm the
monitor, and only Claude Code shows channel events with their metadata.

## Troubleshooting

- **"Which server?"**: pass `--server`, or give the tool a `server`
  argument. With exactly one saved login, that one is used.
- **"No edit permission"**: the note is read-only for your login (see
  `hedgesync permission <url>`), or you are not signed in.
- **"old_text not found"**: someone changed that text since the agent read
  it. Read again; agents should copy `old_text` without line-number prefixes.
- **An HTTP client gets 403 "Invalid Host" or "Invalid Origin"**: without
  authentication, the server only answers requests for localhost. Add
  `--token` or `--owner` to serve other names.
- **OAuth: "Could not find your IndieAuth server"**: your website must link
  `rel="indieauth-metadata"` or `rel="authorization_endpoint"` in its HTML or
  `Link` header, and be reachable from the machine running hedgesync.
- Inspect the server with the [MCP Inspector](https://github.com/modelcontextprotocol/inspector):
  `npx @modelcontextprotocol/inspector hedgesync mcp`.

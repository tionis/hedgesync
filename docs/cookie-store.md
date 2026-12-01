# The session cookie store

`hedgesync login --save` keeps one session cookie per HedgeDoc server in a
JSON file. Other programs on the same device (Vulcan, the Rust
`hedgesync-core` crate's `cookie_store` module) read the same file, so one
login serves all of them.

## Location

The first of these that applies:

1. `$HEDGESYNC_COOKIE_FILE`
2. `$XDG_CONFIG_HOME/hedgesync/cookies.json`
3. `%APPDATA%\hedgesync\cookies.json` (Windows)
4. `~/.config/hedgesync/cookies.json`

The file is mode 0600 and its directory 0700. It holds secrets, so it never
belongs in a vault, a repository or a backup that others can read.

## Format

```json
{
  "version": 1,
  "servers": {
    "https://md.example.org": {
      "cookie": "connect.sid=s%3A…",
      "user": { "id": "…", "name": "…" },
      "source": { "method": "browser", "browser": "firefox", "profile": "default" },
      "savedAt": "2026-12-01T12:00:00.000Z",
      "checkedAt": "2026-12-01T12:05:00.000Z",
      "status": "ok",
      "error": "…"
    }
  }
}
```

- **Keys** are server URLs: scheme, lower-case host, the port only when it
  isn't the default, and the path without a trailing slash
  (`https://MD.example.org:443/pad/` becomes `https://md.example.org/pad`).
- `cookie` (required) is the `Cookie` header value to send.
- `savedAt` (required) is when the cookie was saved.
- `user` is who the session belongs to, as `/me` reported it at login.
- `source` says how the cookie was obtained, so that `login --from-browser`
  can be repeated.
- `checkedAt` and `status` (`ok`, `expired`, `unreachable`) record the last
  check against the server. `error` gives the detail for `unreachable`.

## Rules for programs

- Readers ignore fields they don't know.
- Writers keep fields they don't know when they rewrite the file. A writer
  re-reads the file right before changing it, then replaces it atomically:
  it writes a temporary file in the same directory and renames it over the
  store.
- A missing file is an empty store. If the file can't be parsed, the Rust
  reader reports an error rather than treating the store as empty, so that a
  later write can't wipe it.
- A `version` other than 1 is a format this reader doesn't know: stop rather
  than guess.

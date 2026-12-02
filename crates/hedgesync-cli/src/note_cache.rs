//! A local copy of the notes in your history, for searching.
//!
//! HedgeDoc 1 has no search, so `search` (and the MCP tool `search_notes`)
//! read every note. With the cache, a note is only downloaded again when it
//! changed: HedgeDoc answers a download with the ETag of the last copy by an
//! empty 304. A refresh still costs one request per note, but almost no
//! transfer, and `--offline` searches the cache without any.
//!
//! One SQLite file for all servers, readable only by you: it holds copies
//! of private notes. Notes leave it when they leave your history, or when
//! the server says they are gone or no longer yours to read.
//!
//! An FTS5 index over title, tags and text, kept current by triggers,
//! answers ranked searches (`search --ranked`, `search_notes` with `query`).

use std::collections::HashMap;
use std::path::PathBuf;

use hedgesync_core::api::{Download, HistoryEntry};
use hedgesync_core::ErrorKind;
use rusqlite::{params, Connection, OptionalExtension};

/// Where the cache lives: `$HEDGESYNC_CACHE_DIR`, else the platform's cache
/// directory (`$XDG_CACHE_HOME`, `~/.cache`, `~/Library/Caches`,
/// `%LOCALAPPDATA%`), in `hedgesync/notes.sqlite`.
pub fn path() -> Option<PathBuf> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(dir) = env("HEDGESYNC_CACHE_DIR") {
        return Some(dir.join("notes.sqlite"));
    }
    let base = if cfg!(windows) {
        env("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        env("HOME").map(|h| h.join("Library/Caches"))
    } else {
        env("XDG_CACHE_HOME").or_else(|| env("HOME").map(|h| h.join(".cache")))
    }?;
    Some(base.join("hedgesync").join("notes.sqlite"))
}

/// A note as the cache has it.
#[derive(Debug, Clone)]
pub struct Cached {
    pub entry: HistoryEntry,
    pub etag: Option<String>,
    /// None until the note was downloaded once.
    pub text: Option<String>,
}

/// What checking one note against the server gave.
pub enum Outcome {
    Unchanged,
    Changed {
        text: String,
        etag: Option<String>,
    },
    /// Deleted, or no longer readable: its copy is dropped.
    Gone,
    /// Could not be checked (network, server error): the copy stays.
    Failed,
}

impl Outcome {
    pub fn of(result: hedgesync_core::Result<Download>) -> Outcome {
        match result {
            Ok(Download::Unchanged) => Outcome::Unchanged,
            Ok(Download::Changed { text, etag }) => Outcome::Changed { text, etag },
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::Forbidden | ErrorKind::Unauthorized) => {
                Outcome::Gone
            }
            Err(_) => Outcome::Failed,
        }
    }
}

pub struct NoteCache {
    conn: Connection,
    server: String,
}

impl NoteCache {
    /// The cache for one server.
    pub fn open(server: &str) -> Result<NoteCache, String> {
        let path = path().ok_or("no cache directory (set HEDGESYNC_CACHE_DIR)")?;
        Self::open_at(&path, server)
    }

    pub fn open_at(path: &std::path::Path, server: &str) -> Result<NoteCache, String> {
        let fail = |e: &dyn std::fmt::Display| format!("cannot open the note cache {}: {e}", path.display());
        if let Some(dir) = path.parent() {
            create_private_dir(dir).map_err(|e| fail(&e))?;
        }
        create_private_file(path).map_err(|e| fail(&e))?;
        let conn = Connection::open(path).map_err(|e| fail(&e))?;
        conn.busy_timeout(std::time::Duration::from_secs(5)).map_err(|e| fail(&e))?;
        Self::init(conn, server).map_err(|e| fail(&e))
    }

    /// A cache that lives only as long as this value: for ranking notes
    /// when the disk cache is not used.
    pub fn in_memory(server: &str) -> Result<NoteCache, String> {
        let conn = Connection::open_in_memory().map_err(|e| e.to_string())?;
        Self::init(conn, server).map_err(|e| e.to_string())
    }

    /// An in-memory cache holding these notes, for ranking them.
    pub fn index(server: &str, notes: &[HistoryEntry], texts: &[Option<String>]) -> Result<NoteCache, String> {
        let mut cache = Self::in_memory(server)?;
        cache.set_history(notes)?;
        let changes = notes
            .iter()
            .zip(texts)
            .filter_map(|(e, t)| Some((e.id.clone(), Outcome::Changed { text: t.clone()?, etag: None })))
            .collect();
        cache.apply(changes)?;
        Ok(cache)
    }

    fn init(conn: Connection, server: &str) -> rusqlite::Result<NoteCache> {
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version < 1 {
            conn.execute_batch(SCHEMA)?;
        }
        Ok(NoteCache { conn, server: server.trim_end_matches('/').to_owned() })
    }

    /// Every note of this server in the cache.
    pub fn notes(&self) -> Result<Vec<Cached>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, title, tags, pinned, visited, etag, content FROM notes WHERE server = ?1")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([&self.server], |r| {
                let tags: String = r.get(2)?;
                Ok(Cached {
                    entry: HistoryEntry {
                        id: r.get(0)?,
                        title: r.get(1)?,
                        tags: serde_json::from_str(&tags).unwrap_or_default(),
                        pinned: r.get(3)?,
                        time: r.get(4)?,
                    },
                    etag: r.get(5)?,
                    text: r.get(6)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
    }

    /// The cached copies by note ID: ETag and text.
    pub fn copies(&self) -> Result<HashMap<String, (Option<String>, String)>, String> {
        Ok(self.notes()?.into_iter().filter_map(|c| Some((c.entry.id, (c.etag, c.text?)))).collect())
    }

    /// Take in the current history: titles, tags and visits are updated,
    /// and notes no longer in it are dropped.
    pub fn set_history(&mut self, history: &[HistoryEntry]) -> Result<(), String> {
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        tx.execute("CREATE TEMP TABLE IF NOT EXISTS keep (id TEXT PRIMARY KEY)", []).map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM keep", []).map_err(|e| e.to_string())?;
        for e in history {
            tx.execute(
                // Unchanged rows are left alone, so the index isn't redone.
                "INSERT INTO notes (server, id, title, tags, pinned, visited) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (server, id) DO UPDATE SET title = ?3, tags = ?4, pinned = ?5, visited = ?6
                 WHERE (title, tags, pinned, visited) IS NOT (?3, ?4, ?5, ?6)",
                params![self.server, e.id, e.title, serde_json::to_string(&e.tags).unwrap(), e.pinned, e.time],
            )
            .map_err(|e| e.to_string())?;
            tx.execute("INSERT OR IGNORE INTO keep (id) VALUES (?1)", [&e.id]).map_err(|e| e.to_string())?;
        }
        tx.execute("DELETE FROM notes WHERE server = ?1 AND id NOT IN (SELECT id FROM keep)", [&self.server])
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())
    }

    /// Record what checking notes against the server gave.
    pub fn apply(&mut self, outcomes: Vec<(String, Outcome)>) -> Result<(), String> {
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        for (id, outcome) in outcomes {
            match outcome {
                Outcome::Changed { text, etag } => tx.execute(
                    "UPDATE notes SET content = ?3, etag = ?4 WHERE server = ?1 AND id = ?2",
                    params![self.server, id, text, etag],
                ),
                Outcome::Gone => tx.execute(
                    "UPDATE notes SET content = NULL, etag = NULL WHERE server = ?1 AND id = ?2",
                    params![self.server, id],
                ),
                Outcome::Unchanged | Outcome::Failed => continue,
            }
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())
    }

    /// How many notes, and how many with text, are cached for this server.
    pub fn counts(&self) -> Result<(usize, usize), String> {
        self.conn
            .query_row("SELECT count(*), count(content) FROM notes WHERE server = ?1", [&self.server], |r| {
                Ok((r.get::<_, i64>(0)? as usize, r.get::<_, i64>(1)? as usize))
            })
            .optional()
            .map(|c| c.unwrap_or((0, 0)))
            .map_err(|e| e.to_string())
    }

    /// The readable notes that match a full-text query, best first: the
    /// FTS5 syntax (words, "phrases", OR, NOT, prefix*, title:word,
    /// tags:word). A query that isn't valid syntax is taken as plain words.
    /// Matches in the snippet are wrapped in `mark`.
    pub fn ranked(&self, query: &str, mark: (&str, &str)) -> Result<Vec<Ranked>, String> {
        match self.ranked_raw(query, mark) {
            Err(rusqlite::Error::SqliteFailure(_, Some(message)))
                if ["syntax error", "no such column", "unterminated", "unknown special query"]
                    .iter()
                    .any(|m| message.contains(m)) =>
            {
                self.ranked_raw(&plain_words(query), mark).map_err(|e| e.to_string())
            }
            other => other.map_err(|e| e.to_string()),
        }
    }

    fn ranked_raw(&self, query: &str, (open, close): (&str, &str)) -> rusqlite::Result<Vec<Ranked>> {
        let mut stmt = self.conn.prepare(
            "SELECT n.id, snippet(notes_fts, -1, ?3, ?4, '…', 24), bm25(notes_fts, 10.0, 5.0, 1.0) AS score
             FROM notes_fts JOIN notes n ON n.rowid = notes_fts.rowid
             WHERE notes_fts MATCH ?2 AND n.server = ?1 AND n.content IS NOT NULL
             ORDER BY score",
        )?;
        let rows = stmt.query_map(params![self.server, query, open, close], |r| {
            let snippet: String = r.get(1)?;
            Ok(Ranked {
                id: r.get(0)?,
                snippet: snippet.split_whitespace().collect::<Vec<_>>().join(" "),
                score: -r.get::<_, f64>(2)?,
            })
        })?;
        rows.collect()
    }

    /// Forget this server's notes.
    pub fn clear(&mut self) -> Result<usize, String> {
        self.conn.execute("DELETE FROM notes WHERE server = ?1", [&self.server]).map_err(|e| e.to_string())
    }
}

/// A note that matched a full-text query.
#[derive(Debug, Clone)]
pub struct Ranked {
    pub id: String,
    /// The best passage, matches marked, on one line.
    pub snippet: String,
    /// Higher is better (BM25, with title and tags weighing more).
    pub score: f64,
}

/// Every word of the query as a quoted phrase: matches notes with all of
/// them, whatever characters they contain.
fn plain_words(query: &str) -> String {
    query.split_whitespace().map(|w| format!("\"{}\"", w.replace('"', "\"\""))).collect::<Vec<_>>().join(" ")
}

/// Version 1: the notes and their full-text index (an external-content
/// FTS5 table over notes, kept current by triggers).
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS notes (
    server TEXT NOT NULL,
    id TEXT NOT NULL,
    title TEXT NOT NULL,
    tags TEXT NOT NULL,
    pinned INTEGER NOT NULL,
    visited INTEGER NOT NULL,
    etag TEXT,
    content TEXT,
    PRIMARY KEY (server, id)
);
CREATE VIRTUAL TABLE IF NOT EXISTS notes_fts USING fts5(
    title, tags, content,
    content = 'notes', content_rowid = 'rowid',
    tokenize = 'unicode61 remove_diacritics 2', prefix = '2 3'
);
CREATE TRIGGER IF NOT EXISTS notes_fts_insert AFTER INSERT ON notes BEGIN
    INSERT INTO notes_fts (rowid, title, tags, content) VALUES (new.rowid, new.title, new.tags, new.content);
END;
CREATE TRIGGER IF NOT EXISTS notes_fts_delete AFTER DELETE ON notes BEGIN
    INSERT INTO notes_fts (notes_fts, rowid, title, tags, content)
        VALUES ('delete', old.rowid, old.title, old.tags, old.content);
END;
CREATE TRIGGER IF NOT EXISTS notes_fts_update AFTER UPDATE OF title, tags, content ON notes BEGIN
    INSERT INTO notes_fts (notes_fts, rowid, title, tags, content)
        VALUES ('delete', old.rowid, old.title, old.tags, old.content);
    INSERT INTO notes_fts (rowid, title, tags, content) VALUES (new.rowid, new.title, new.tags, new.content);
END;
-- A cache from before the index: index what it holds.
INSERT INTO notes_fts (notes_fts) VALUES ('rebuild');
PRAGMA user_version = 1;
";

fn create_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir)
}

fn create_private_file(path: &std::path::Path) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, title: &str) -> HistoryEntry {
        HistoryEntry { id: id.into(), title: title.into(), time: 1, tags: vec!["t".into()], pinned: false }
    }

    #[test]
    fn keeps_copies_and_follows_the_history() {
        let dir = std::env::temp_dir().join(format!("hedgesync-cache-{}", std::process::id()));
        let path = dir.join("notes.sqlite");
        let mut cache = NoteCache::open_at(&path, "https://md.example.com/").unwrap();
        cache.set_history(&[entry("a", "A"), entry("b", "B")]).unwrap();
        cache
            .apply(vec![
                ("a".into(), Outcome::Changed { text: "alpha".into(), etag: Some("W/1".into()) }),
                ("b".into(), Outcome::Changed { text: "beta".into(), etag: None }),
            ])
            .unwrap();
        assert_eq!(cache.copies().unwrap()["a"], (Some("W/1".into()), "alpha".into()));
        assert_eq!(cache.counts().unwrap(), (2, 2));

        // Another server's cache is separate.
        let other = NoteCache::open_at(&path, "https://other.example.com").unwrap();
        assert_eq!(other.counts().unwrap(), (0, 0));

        // b is gone from the server, a left the history.
        cache.apply(vec![("b".into(), Outcome::Gone), ("a".into(), Outcome::Unchanged)]).unwrap();
        cache.set_history(&[entry("b", "B renamed")]).unwrap();
        let notes = cache.notes().unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!((notes[0].entry.title.as_str(), notes[0].text.as_deref()), ("B renamed", None));
        assert_eq!(notes[0].entry.tags, ["t"]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(cache.clear().unwrap(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ranks_by_words_with_title_first() {
        let notes =
            [entry("a", "Groceries"), entry("b", "Meeting notes"), entry("c", "Café plans"), entry("d", "Unread")];
        let texts = [
            Some("milk, eggs\nmeeting the baker about bread".to_owned()),
            Some("# Meeting\nWe agreed on the release date.\nNext meeting: Monday".to_owned()),
            Some("Try the new cafe-bar on Main Street, with v2.1 of the plan".to_owned()),
            None,
        ];
        let cache = NoteCache::index("https://md.example.com", &notes, &texts).unwrap();
        let ids = |q: &str| cache.ranked(q, ("[", "]")).unwrap().into_iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(ids("meeting"), ["b", "a"], "the title match first");
        assert_eq!(ids("release date"), ["b"]);
        assert_eq!(ids("\"agreed on\""), ["b"]);
        assert_eq!(ids("meet*"), ["b", "a"]);
        assert_eq!(ids("cafe"), ["c"], "diacritics are ignored");
        let mut either = ids("bread OR release");
        either.sort();
        assert_eq!(either, ["a", "b"]);
        assert_eq!(ids("meeting NOT baker"), ["b"]);
        assert_eq!(ids("title:plans"), ["c"]);
        assert_eq!(ids("tags:t").len(), 3, "only readable notes");
        // Not valid FTS5 syntax: taken as plain words.
        assert_eq!(ids("cafe-bar v2.1"), ["c"]);
        assert_eq!(ids("foo:bar"), Vec::<String>::new());
        let snippet = &cache.ranked("release", ("[", "]")).unwrap()[0].snippet;
        assert!(snippet.contains("[release]") && !snippet.contains('\n'), "{snippet}");
    }
}

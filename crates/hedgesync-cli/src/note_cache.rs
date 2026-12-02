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
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS notes (
                server TEXT NOT NULL,
                id TEXT NOT NULL,
                title TEXT NOT NULL,
                tags TEXT NOT NULL,
                pinned INTEGER NOT NULL,
                visited INTEGER NOT NULL,
                etag TEXT,
                content TEXT,
                PRIMARY KEY (server, id)
            );",
        )
        .map_err(|e| fail(&e))?;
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
                "INSERT INTO notes (server, id, title, tags, pinned, visited) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (server, id) DO UPDATE SET title = ?3, tags = ?4, pinned = ?5, visited = ?6",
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

    /// Forget this server's notes.
    pub fn clear(&mut self) -> Result<usize, String> {
        self.conn.execute("DELETE FROM notes WHERE server = ?1", [&self.server]).map_err(|e| e.to_string())
    }
}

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
}

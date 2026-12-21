//! Private SQLite index for file-backed histories. Provider databases are read separately.

use crate::Session;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const APPLICATION_ID: i32 = i32::from_be_bytes(*b"SFIX");
// Bump for incompatible changes to a released schema or parsing policy.
const VERSION: i32 = 1;

// Use the same DDL for creation and validation. SQLite stores CREATE TABLE
// without the final semicolon. Even a formatting change can cause a rebuild.
const ENTRIES: &str = "CREATE TABLE entries(
                    id INTEGER PRIMARY KEY, path BLOB NOT NULL UNIQUE,
                    metadata BLOB NOT NULL, has_text INTEGER NOT NULL
                 )";
const MESSAGES: &str = "CREATE TABLE messages(
                    id INTEGER PRIMARY KEY REFERENCES entries(id) ON DELETE CASCADE,
                    prompt TEXT NOT NULL, answer TEXT NOT NULL
                 )";

#[derive(Deserialize, Serialize)]
pub(crate) struct CacheEntry {
    pub modified_ns: u128,
    pub len: u64,
    pub session: Option<Session>,
}

pub(crate) type Entries = HashMap<PathBuf, CacheEntry>;

// Both v6 writers serialized this object. We only use it to identify the
// cache. All indexed content comes from the original files.
pub(crate) fn is_legacy_index(path: &Path) -> bool {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Legacy {
        version: u8,
        #[serde(rename = "entries")]
        _entries: HashMap<String, CacheEntry>,
    }
    if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return false;
    }
    let Ok(file) = File::open(path) else {
        return false;
    };
    let mut reader = io::BufReader::new(file);
    // Serde also accepts positional arrays for structs. Neither writer used them.
    reader.fill_buf().is_ok_and(|bytes| bytes.starts_with(b"{"))
        && matches!(
            serde_json::from_reader::<_, Legacy>(reader),
            Ok(Legacy { version: 6, .. })
        )
}

// Serialize discovery through publication, including first creation and recovery.
// A separate lock stays valid when the index is atomically replaced.
pub(crate) struct Index<'a> {
    path: &'a Path,
    _lock: File,
    db: Option<Connection>,
}

impl<'a> Index<'a> {
    pub fn open(path: &'a Path, rebuild: bool) -> io::Result<(Self, Entries)> {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("invalid cache path"))?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(lock_path)?;
        lock.lock()?;
        let mut index = Self {
            path,
            _lock: lock,
            db: None,
        };
        let meta = match path.symlink_metadata() {
            Ok(meta) if !meta.is_file() => {
                return Err(io::Error::other("cache path must be a regular file"))
            }
            Ok(meta) if meta.len() == 0 => return Ok((index, Entries::new())),
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((index, Entries::new())),
            Err(e) => return Err(e),
        };
        // Resolve parent symlinks (including /var on macOS) before opening.
        let db = Connection::open_with_flags(
            path.canonicalize()?,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(io::Error::other)?;
        let app: i32 = match db.query_row("PRAGMA application_id", [], |row| row.get(0)) {
            Ok(id) => id,
            Err(e) if e.sqlite_error_code() == Some(ErrorCode::NotADatabase) => {
                if is_legacy_index(path) {
                    return Ok((index, Entries::new()));
                }
                return Err(io::Error::other(
                    "unrecognized cache file, choose a different SESSION_FINDER_CACHE path",
                ));
            }
            Err(e) => return Err(io::Error::other(e)),
        };
        if app != APPLICATION_ID {
            return Err(io::Error::other(
                "cache path contains an unrelated SQLite database",
            ));
        }
        if rebuild {
            return Ok((index, Entries::new()));
        }
        match read_index(&db) {
            Ok(Some(entries)) => {
                if meta.permissions().mode() & 0o777 != 0o600 {
                    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
                }
                index.db = Some(db);
                Ok((index, entries))
            }
            Ok(None) => Ok((index, Entries::new())),
            Err(e) if corrupt(&e) => Ok((index, Entries::new())),
            Err(e) => Err(io::Error::other(e)),
        }
    }

    pub fn needs_rebuild(&self) -> bool {
        self.db.is_none()
    }

    pub fn finish(mut self, removed: &Entries, changed: &Entries) -> io::Result<Messages> {
        if let Some(mut db) = self.db.take() {
            if !removed.is_empty() || !changed.is_empty() {
                update(&mut db, removed, changed, false).map_err(io::Error::other)?;
            }
            // Pin the row IDs before another refresh can start. Closing the
            // connection ends this read transaction after the last picker row.
            db.execute_batch("BEGIN").map_err(io::Error::other)?;
            db.query_row("SELECT EXISTS(SELECT 1 FROM entries)", [], |_| Ok(()))
                .map_err(io::Error::other)?;
            return Ok(Messages(Some(db)));
        }

        // Never truncate an old index. Parse errors and failed writes must
        // leave the previous snapshot usable by existing readers.
        let temp = tempfile::Builder::new()
            .prefix(".index-")
            .tempfile_in(self.path.parent().expect("parent checked in Index::open"))?;
        {
            let mut db = Connection::open(temp.path()).map_err(io::Error::other)?;
            update(&mut db, removed, changed, true).map_err(io::Error::other)?;
        }
        temp.persist(self.path).map_err(|e| e.error)?;
        // All session text is already owned on a full build.
        Ok(Messages(None))
    }
}

fn corrupt(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    ) || matches!(
        e,
        rusqlite::Error::InvalidColumnType(..) | rusqlite::Error::FromSqlConversionFailure(..)
    )
}

fn read_index(db: &Connection) -> rusqlite::Result<Option<Entries>> {
    let version: i32 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version != VERSION {
        return Ok(None);
    }
    let tables: i32 = db.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type='table' AND sql IN (?1,?2)",
        [ENTRIES, MESSAGES],
        |row| row.get(0),
    )?;
    if tables != 2 {
        return Ok(None);
    }
    let count: i64 = db.query_row("SELECT count(*) FROM entries", [], |row| row.get(0))?;
    let mut entries = Entries::with_capacity(usize::try_from(count).unwrap_or(0));
    let mut stmt = db.prepare("SELECT id, path, metadata, has_text FROM entries")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let Ok(mut entry) = serde_json::from_slice::<CacheEntry>(row.get_ref(2)?.as_blob()?) else {
            return Ok(None);
        };
        if row.get(3)? {
            let Some(session) = entry.session.as_mut() else {
                return Ok(None);
            };
            session.cached_text_id = Some(row.get(0)?);
        }
        // Keep Unix paths byte-exact, including names that aren't UTF-8.
        let path = PathBuf::from(OsStr::from_bytes(row.get_ref(1)?.as_blob()?));
        if entries.insert(path, entry).is_some() {
            // SQLite compares raw bytes, while Path ignores redundant separators.
            return Ok(None);
        }
    }
    Ok(Some(entries))
}

fn update(
    db: &mut Connection,
    removed: &Entries,
    changed: &Entries,
    create: bool,
) -> rusqlite::Result<()> {
    db.pragma_update(None, "foreign_keys", true)?;
    let tx = db.transaction()?;
    if create {
        tx.execute(ENTRIES, [])?;
        tx.execute(MESSAGES, [])?;
        tx.pragma_update(None, "application_id", APPLICATION_ID)?;
        tx.pragma_update(None, "user_version", VERSION)?;
    }
    {
        let mut delete = tx.prepare("DELETE FROM entries WHERE path=?1")?;
        for path in removed.keys() {
            delete.execute([path.as_os_str().as_bytes()])?;
        }
        let mut insert =
            tx.prepare("INSERT INTO entries(path,metadata,has_text) VALUES(?1,?2,?3)")?;
        let mut text = tx.prepare("INSERT INTO messages(id,prompt,answer) VALUES(?1,?2,?3)")?;
        let mut metadata = Vec::new();
        for (path, entry) in changed {
            let session = entry
                .session
                .as_ref()
                .filter(|s| !s.search_text.is_empty() || !s.assistant_text.is_empty());
            metadata.clear();
            serde_json::to_writer(&mut metadata, entry)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            insert.execute((
                path.as_os_str().as_bytes(),
                metadata.as_slice(),
                session.is_some(),
            ))?;
            if let Some(s) = session {
                text.execute((tx.last_insert_rowid(), &s.search_text, &s.assistant_text))?;
            }
        }
    }
    tx.commit()
}

#[derive(Default)]
pub(crate) struct Messages(Option<Connection>);

impl Messages {
    /// Cached SQLite strings are valid only until the statement advances.
    pub fn with_text<T>(
        &self,
        session: &Session,
        f: impl FnOnce(&str, &str) -> T,
    ) -> io::Result<T> {
        let Some(id) = session.cached_text_id else {
            return Ok(f(&session.search_text, &session.assistant_text));
        };
        let db = self
            .0
            .as_ref()
            .ok_or_else(|| io::Error::other("missing cache snapshot"))?;
        let mut stmt = db
            .prepare_cached("SELECT prompt, answer FROM messages WHERE id=?1")
            .map_err(io::Error::other)?;
        stmt.query_row([id], |row| {
            let prompt = row.get_ref(0)?.as_str()?;
            let answer = row.get_ref(1)?.as_str()?;
            Ok(f(prompt, answer))
        })
        .map_err(|e| {
            io::Error::other(format!(
                "cannot read cached messages ({e}), run with --rebuild"
            ))
        })
    }

    pub fn materialize(&self, session: &mut Session) -> io::Result<()> {
        if session.cached_text_id.is_some() {
            (session.search_text, session.assistant_text) =
                self.with_text(session, |p, a| (p.to_owned(), a.to_owned()))?;
            session.cached_text_id = None;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinct_non_utf8_paths_round_trip_and_delete_independently() {
        // Exercise Unix path bytes even on filesystems that reject these names.
        let a = Path::new(OsStr::from_bytes(b"/logs/\xfe/rollout.jsonl"));
        let b = Path::new(OsStr::from_bytes(b"/logs/\xff/rollout.jsonl"));
        let entry = |len| CacheEntry {
            modified_ns: 0,
            len,
            session: None,
        };
        let changed = Entries::from([(a.to_owned(), entry(1)), (b.to_owned(), entry(2))]);
        let mut db = Connection::open_in_memory().unwrap();
        update(&mut db, &Entries::new(), &changed, true).unwrap();
        let mut entries = read_index(&db).unwrap().unwrap();
        assert_eq!(entries[a].len, 1);
        assert_eq!(entries[b].len, 2);
        entries.remove(b);
        update(&mut db, &entries, &Entries::new(), false).unwrap();
        let remaining = read_index(&db).unwrap().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[b].len, 2);
    }
}

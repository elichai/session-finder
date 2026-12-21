//! Private SQLite index for file-backed histories. Provider databases are read separately.

use crate::Session;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

const APPLICATION_ID: i32 = i32::from_be_bytes(*b"SFIX");
// Bump when the schema or provider parsing policy changes.
const VERSION: i32 = 1;

#[derive(Deserialize, Serialize)]
pub(crate) struct CacheEntry {
    pub modified_ns: u128,
    pub len: u64,
    pub session: Option<Session>,
}

pub(crate) type Entries = HashMap<String, CacheEntry>;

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
            Err(e) if corrupt(&e) => return Ok((index, Entries::new())),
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
        "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name IN ('entries','messages')",
        [],
        |row| row.get(0),
    )?;
    if tables != 2 {
        return Ok(None);
    }
    let mut entries = Entries::new();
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
        entries.insert(row.get(1)?, entry);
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
        tx.execute_batch(
            "CREATE TABLE entries(
                    id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE,
                    metadata BLOB NOT NULL, has_text INTEGER NOT NULL
                 );
                 CREATE TABLE messages(
                    id INTEGER PRIMARY KEY REFERENCES entries(id) ON DELETE CASCADE,
                    prompt TEXT NOT NULL, answer TEXT NOT NULL
                 );",
        )?;
        tx.pragma_update(None, "application_id", APPLICATION_ID)?;
        tx.pragma_update(None, "user_version", VERSION)?;
    }
    {
        let mut delete = tx.prepare("DELETE FROM entries WHERE path=?1")?;
        for path in removed.keys() {
            delete.execute([path])?;
        }
        let mut insert =
            tx.prepare("INSERT INTO entries(path,metadata,has_text) VALUES(?1,?2,?3)")?;
        let mut text = tx.prepare("INSERT INTO messages(id,prompt,answer) VALUES(?1,?2,?3)")?;
        for (path, entry) in changed {
            let session = entry
                .session
                .as_ref()
                .filter(|s| !s.search_text.is_empty() || !s.assistant_text.is_empty());
            insert.execute((
                path,
                serde_json::to_vec(entry)
                    .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?,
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

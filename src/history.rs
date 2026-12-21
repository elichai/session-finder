//! File index maintenance, live database scans, and merging provider histories.

use crate::{
    claude, codex, copilot, cursor, opencode, session_files::SessionFiles, vscode, Session, Source,
};
use serde::{Deserialize, Serialize};
use std::collections::{hash_map::Entry, HashMap};
use std::fs;
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Instant, UNIX_EPOCH};

const CACHE_VERSION: u8 = 6;

#[derive(Deserialize, Serialize)]
struct CacheEntry {
    modified_ns: u128,
    len: u64,
    session: Option<Session>,
}

#[derive(Default, Deserialize, Serialize)]
struct Cache {
    version: u8,
    entries: HashMap<String, CacheEntry>,
}

pub(crate) struct History {
    claude_root: PathBuf,
    codex_root: PathBuf,
    codex_archive_root: PathBuf,
    copilot_root: PathBuf,
    vscode_roots: Vec<PathBuf>,
    cursor_db: PathBuf,
    opencode_db: PathBuf,
    cache_path: PathBuf,
}

impl History {
    pub fn from_env() -> Result<Self, &'static str> {
        let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is unset")?);
        let path = |variable, default| {
            std::env::var_os(variable)
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(default))
        };
        Ok(Self {
            claude_root: path("SESSION_FINDER_CLAUDE_ROOT", ".claude/projects"),
            codex_root: path("SESSION_FINDER_CODEX_ROOT", ".codex/sessions"),
            codex_archive_root: path(
                "SESSION_FINDER_CODEX_ARCHIVE_ROOT",
                ".codex/archived_sessions",
            ),
            copilot_root: std::env::var_os("SESSION_FINDER_COPILOT_ROOT")
                .map(PathBuf::from)
                .unwrap_or_else(|| path("COPILOT_HOME", ".copilot").join("session-state")),
            vscode_roots: match std::env::var_os("SESSION_FINDER_VSCODE_ROOT") {
                Some(roots) => std::env::split_paths(&roots).collect(),
                None => vscode::DEFAULT_ROOTS
                    .iter()
                    .map(|root| home.join(root))
                    .collect(),
            },
            cursor_db: path(
                "SESSION_FINDER_CURSOR_DB",
                "Library/Application Support/Cursor/User/globalStorage/state.vscdb",
            ),
            opencode_db: opencode::database_path(&home)
                .map_err(|_| "could not resolve OpenCode database path")?,
            cache_path: path("SESSION_FINDER_CACHE", ".cache/session-finder/index.json"),
        })
    }

    pub fn load(&self, rebuild: bool) -> io::Result<Vec<Session>> {
        let debug = std::env::var_os("SESSION_FINDER_DEBUG").is_some();
        let started = Instant::now();
        let cache = self.refresh_index(rebuild, debug)?;
        if debug {
            eprintln!("loaded file index in {:?}", started.elapsed());
        }
        let cursor_sessions = cursor::scan(&self.cursor_db).unwrap_or_else(|error| {
            eprintln!("Could not read Cursor history: {error}");
            Vec::new()
        });
        let opencode_sessions = opencode::scan(&self.opencode_db).unwrap_or_else(|error| {
            eprintln!("Could not read OpenCode history: {error}");
            Vec::new()
        });
        let mut workspaces = vscode::Workspaces::default();
        let sessions = merge_sessions(
            cache
                .entries
                .into_iter()
                .filter_map(|(path, entry)| {
                    entry.session.map(|mut session| {
                        if session.source == Source::VsCode {
                            workspaces.resolve_context(Path::new(&path), &mut session);
                        }
                        session
                    })
                })
                .chain(cursor_sessions)
                .chain(opencode_sessions),
        );
        if debug {
            eprintln!(
                "loaded {} sessions in {:?}",
                sessions.len(),
                started.elapsed()
            );
        }
        Ok(sessions)
    }

    fn refresh_index(&self, rebuild: bool, debug: bool) -> io::Result<Cache> {
        let old = if rebuild {
            Cache::default()
        } else {
            read_cache(&self.cache_path)
        };
        if old.version != CACHE_VERSION {
            eprintln!("Indexing local history; the first run may take a few seconds...");
        }
        let mut previous = old.entries;
        let mut next = HashMap::with_capacity(previous.len());
        let mut pending = Vec::new();

        for (files, parse, archived) in self.sources() {
            for path in files {
                let meta = match fs::metadata(&path) {
                    Ok(meta) => meta,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(read_error(&path, error)),
                };
                let modified_ns = meta
                    .modified()
                    .ok()
                    .and_then(|mtime| mtime.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |time| time.as_nanos());
                let key = path.to_string_lossy();
                let len = meta.len();
                if let Some((key, entry)) = previous.remove_entry(key.as_ref()) {
                    if entry.modified_ns == modified_ns && entry.len == len {
                        next.insert(key, entry);
                        continue;
                    }
                }
                pending.push(ChangedFile {
                    path,
                    modified_ns,
                    len,
                    parse,
                    archived,
                });
            }
        }
        let changed = pending.len();
        // Finish every fallible read before replacing the previous index.
        parse_changed(pending, debug, &mut next)?;
        let removed = !previous.is_empty();
        let cache = Cache {
            version: CACHE_VERSION,
            entries: next,
        };
        if changed > 0 || removed || old.version != CACHE_VERSION {
            let write_started = Instant::now();
            write_cache(&self.cache_path, &cache)?;
            if debug {
                eprintln!("wrote cache in {:?}", write_started.elapsed());
            }
            if changed > 0 {
                eprintln!("Indexed {changed} changed session files.");
            }
        }
        Ok(cache)
    }

    fn sources(&self) -> impl Iterator<Item = (SessionFiles, FileParser, bool)> + '_ {
        let sources: [(SessionFiles, FileParser, bool); 4] = [
            (
                claude::session_files(&self.claude_root),
                claude::parse_file,
                false,
            ),
            (
                codex::session_files(&self.codex_root),
                codex::parse_file,
                false,
            ),
            (
                codex::session_files(&self.codex_archive_root),
                codex::parse_file,
                true,
            ),
            (
                copilot::session_files(&self.copilot_root),
                copilot::parse_file,
                false,
            ),
        ];
        sources
            .into_iter()
            .chain(self.vscode_roots.iter().map(|root| {
                (
                    vscode::session_files(root),
                    vscode::parse_file as FileParser,
                    false,
                )
            }))
    }
}

type FileParser = fn(&Path) -> io::Result<Option<Session>>;

struct ChangedFile {
    path: PathBuf,
    modified_ns: u128,
    len: u64,
    parse: FileParser,
    archived: bool,
}

fn read_error(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("could not read {}: {error}", path.display()),
    )
}

impl ChangedFile {
    fn read(self, debug: bool) -> io::Result<Option<(String, CacheEntry)>> {
        let started = debug.then(Instant::now);
        let mut session = match (self.parse)(&self.path) {
            Ok(session) => session,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(read_error(&self.path, error)),
        };
        if let Some(session) = &mut session {
            session.archived = self.archived;
        }
        if let Some(started) = started {
            eprintln!(
                "parsed {} bytes in {:?}: {}",
                self.len,
                started.elapsed(),
                self.path.display()
            );
        }
        Ok(Some((
            self.path.to_string_lossy().into_owned(),
            CacheEntry {
                modified_ns: self.modified_ns,
                len: self.len,
                session,
            },
        )))
    }
}

fn parse_changed(
    files: Vec<ChangedFile>,
    debug: bool,
    entries: &mut HashMap<String, CacheEntry>,
) -> io::Result<()> {
    if files.len() < 2 {
        for file in files {
            entries.extend(file.read(debug)?);
        }
        return Ok(());
    }

    // Limit simultaneous file reads and memory used by large journals.
    let cpus = thread::available_parallelism().map_or(1, usize::from);
    let workers = files.len().min(cpus).min(8);

    // Pair each job with its own output slot. Only claiming the next job
    // needs a lock, and the results stay in discovery order.
    let mut results = Vec::with_capacity(files.len());
    results.resize_with(files.len(), || Ok(None));
    let queue = Mutex::new(files.into_iter().zip(&mut results));
    let worker = || {
        for (file, slot) in std::iter::from_fn(|| queue.lock().unwrap().next()) {
            *slot = file.read(debug);
        }
    };

    thread::scope(|scope| {
        for _ in 1..workers {
            // The main thread drains the queue even if helpers cannot start.
            if thread::Builder::new().spawn_scoped(scope, worker).is_err() {
                break;
            }
        }
        worker();
    });
    for result in results {
        entries.extend(result?);
    }
    Ok(())
}

fn vscode_priority(session: &Session) -> (vscode::StorageFormat, i64, Option<&Path>, Option<&str>) {
    let context = session.vscode.as_ref();
    (
        context.map_or(vscode::StorageFormat::Transcript, |c| c.format),
        session.updated,
        context.and_then(|c| c.target.as_deref()),
        context.map(|c| c.editor.command()),
    )
}

fn merge_sessions(parts: impl IntoIterator<Item = Session>) -> Vec<Session> {
    let parts = parts.into_iter();
    let mut merged: HashMap<(Source, String), Session> =
        HashMap::with_capacity(parts.size_hint().1.unwrap_or(0));
    for mut part in parts {
        let key = (part.source, part.id.clone());
        let existing = match merged.entry(key) {
            Entry::Vacant(entry) => {
                entry.insert(part);
                continue;
            }
            Entry::Occupied(entry) => entry.into_mut(),
        };
        if part.source == Source::VsCode {
            if vscode_priority(&part) > vscode_priority(existing) {
                *existing = part;
            }
            continue;
        }
        if part.updated > existing.updated {
            std::mem::swap(existing, &mut part);
        }
        existing.archived &= part.archived;
        for (dst, src) in [
            (&mut existing.search_text, &part.search_text),
            (&mut existing.assistant_text, &part.assistant_text),
        ] {
            if !dst.contains(src.as_str()) {
                crate::append_line(dst, src);
            }
        }
    }
    let mut sessions: Vec<_> = merged
        .into_values()
        .filter(|session| {
            session.source != Source::VsCode
                || !session.search_text.is_empty()
                || !session.assistant_text.is_empty()
        })
        .collect();
    sessions.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| a.id.cmp(&b.id)));
    sessions
}

// Keep the same JSON object as previous releases. A line boundary before
// each entry lets us decode one file at a time without buffering the whole index.
fn cache_header() -> String {
    format!("{{\"version\":{CACHE_VERSION},\"entries\":{{\n")
}

fn read_cache(path: &Path) -> Cache {
    fs::File::open(path)
        .ok()
        .and_then(|file| decode_cache(io::BufReader::with_capacity(128 * 1024, file)))
        .unwrap_or_default()
}

fn decode_cache(reader: impl io::BufRead) -> Option<Cache> {
    let mut lines = crate::json_lines::JsonLines::new(reader);
    let header = lines.next_line().ok()??;
    if header != cache_header().as_bytes() {
        // Older releases wrote the entire object on one line.
        let cache: Cache = serde_json::from_slice(header).ok()?;
        return (cache.version == CACHE_VERSION && lines.next_line().ok()?.is_none())
            .then_some(cache);
    }
    let mut entries = HashMap::new();
    loop {
        let line = lines.next_line().ok()??;
        if line == b"}}" {
            return Some(Cache {
                version: CACHE_VERSION,
                entries,
            });
        }
        let line = if entries.is_empty() {
            line
        } else {
            line.strip_prefix(b",")?
        };
        // Let serde handle quoted paths, including escapes and embedded colons.
        let mut key = serde_json::Deserializer::from_slice(line).into_iter::<String>();
        let path = key.next()?.ok()?;
        let value = line[key.byte_offset()..].strip_prefix(b":")?;
        entries.insert(path, serde_json::from_slice(value).ok()?);
    }
}

fn write_cache(path: &Path, cache: &Cache) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("cache path has no parent"))?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".index-")
        .tempfile_in(parent)?;
    {
        let mut writer = BufWriter::with_capacity(128 * 1024, tmp.as_file_mut());
        writer.write_all(cache_header().as_bytes())?;
        for (index, (path, entry)) in cache.entries.iter().enumerate() {
            if index > 0 {
                writer.write_all(b",")?;
            }
            serde_json::to_writer(&mut writer, path)?;
            writer.write_all(b":")?;
            serde_json::to_writer(&mut writer, entry)?;
            writer.write_all(b"\n")?;
        }
        writer.write_all(b"}}")?;
        writer.flush()?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resume_command;

    #[test]
    fn changed_files_skip_deletions_cache_empty_results_and_report_read_errors() {
        let job = |name: &str, parse| ChangedFile {
            path: name.into(),
            modified_ns: 1,
            len: 2,
            parse,
            archived: false,
        };
        let jobs = vec![
            job("empty", |_| Ok(None)),
            job("deleted", |_| Err(io::ErrorKind::NotFound.into())),
        ];
        let mut entries = HashMap::new();
        parse_changed(jobs, false, &mut entries).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries["empty"].session.is_none());

        let jobs = vec![
            job("empty", |_| Ok(None)),
            job("denied", |_| Err(io::ErrorKind::PermissionDenied.into())),
        ];
        let error = parse_changed(jobs, false, &mut entries).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("denied"));
    }

    #[test]
    fn migrated_vscode_copies_keep_the_known_workspace_in_either_order() {
        let empty = Session {
            source: Source::VsCode,
            id: "11111111-2222-4333-8444-555555555555".into(),
            cwd: PathBuf::new(),
            updated: 123,
            search_text: "request".into(),
            assistant_text: String::new(),
            preview: "request".into(),
            archived: false,
            vscode: Some(vscode::Context {
                format: vscode::StorageFormat::Journal,
                ..Default::default()
            }),
        };
        let mut attached = empty.clone();
        attached.cwd = "/work".into();
        attached.vscode.as_mut().unwrap().target = Some("/work".into());
        for parts in [vec![empty.clone(), attached.clone()], vec![attached, empty]] {
            let merged = merge_sessions(parts);
            assert_eq!(merged.len(), 1);
            assert_eq!(resume_command(&merged[0]).unwrap(), "code '/work'");
        }
    }

    #[test]
    fn resumed_rollouts_form_one_searchable_session() {
        let parts = vec![
            Session {
                source: Source::Codex,
                id: "same".into(),
                cwd: "/old".into(),
                updated: 10,
                search_text: "earlier words".into(),
                assistant_text: "earlier answer".into(),
                preview: "earlier".into(),
                archived: false,
                vscode: None,
            },
            Session {
                source: Source::Codex,
                id: "same".into(),
                cwd: "/new".into(),
                updated: 20,
                search_text: "later words".into(),
                assistant_text: "later answer".into(),
                preview: "later".into(),
                archived: false,
                vscode: None,
            },
        ];
        let merged = merge_sessions(parts);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].cwd, PathBuf::from("/new"));
        assert!(merged[0].search_text.contains("earlier words"));
        assert!(merged[0].search_text.contains("later words"));
        assert!(merged[0].assistant_text.contains("earlier answer"));
        assert!(merged[0].assistant_text.contains("later answer"));
    }

    #[test]
    fn cache_writes_round_trip_and_replace_with_private_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("private");
        let path = root.join("index.json");
        let mut cache = Cache {
            version: CACHE_VERSION,
            entries: HashMap::from([(
                "/fixture.jsonl".into(),
                CacheEntry {
                    modified_ns: 1_234_567_890_123_456_789,
                    len: 42,
                    session: Some(Session {
                        source: Source::Claude,
                        id: "session-id".into(),
                        cwd: "/tmp/α\\work".into(),
                        updated: 123,
                        search_text: "quoted \"message\"\nnext line".into(),
                        assistant_text: "answer\tβ".into(),
                        preview: "quoted \"message\"".into(),
                        archived: true,
                        vscode: None,
                    }),
                },
            )]),
        };
        write_cache(&path, &cache).unwrap();
        let loaded = read_cache(&path);
        assert_eq!(loaded.version, CACHE_VERSION);
        let entry = &loaded.entries["/fixture.jsonl"];
        assert_eq!(entry.modified_ns, 1_234_567_890_123_456_789);
        assert_eq!(entry.len, 42);
        let session = entry.session.as_ref().unwrap();
        assert_eq!(session.cwd, Path::new("/tmp/α\\work"));
        assert_eq!(session.search_text, "quoted \"message\"\nnext line");
        assert_eq!(session.assistant_text, "answer\tβ");
        assert!(session.archived);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );

        cache.entries.clear();
        write_cache(&path, &cache).unwrap();
        assert!(read_cache(&path).entries.is_empty());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    }

    #[test]
    fn streaming_cache_is_compatible_in_both_directions_and_rejects_partial_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let mut cache = Cache {
            version: CACHE_VERSION,
            entries: HashMap::new(),
        };
        for key in ["/one", "/path:with\n\"quotes\"\\and café"] {
            cache.entries.insert(
                key.into(),
                CacheEntry {
                    modified_ns: 1,
                    len: 2,
                    session: None,
                },
            );
        }
        let legacy = serde_json::to_vec(&cache).unwrap();
        assert_eq!(decode_cache(legacy.as_slice()).unwrap().entries.len(), 2);
        write_cache(&path, &cache).unwrap();
        let bytes = fs::read(path).unwrap();
        let parsed: Cache = serde_json::from_slice(&bytes).unwrap();
        let streamed = decode_cache(bytes.as_slice()).unwrap();
        for key in cache.entries.keys() {
            assert!(parsed.entries.contains_key(key));
            assert!(streamed.entries.contains_key(key));
        }
        for end in 0..bytes.len() {
            assert!(decode_cache(&bytes[..end]).is_none());
        }
        assert!(decode_cache(crate::json_lines::reader_failing_after(&bytes)).is_none());
    }

    #[test]
    fn rejects_old_cache_after_parser_policy_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        fs::write(&path, r#"{"version":4,"entries":{}}"#).unwrap();
        assert_eq!(read_cache(&path).version, 0);
    }
}

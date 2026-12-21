//! File index maintenance, live database scans, and merging provider histories.

use crate::{
    cache::{CacheEntry, Entries, Index, Messages},
    claude, codex, copilot, cursor, opencode,
    session_files::SessionFiles,
    vscode, MessageMode, Session, Source,
};
use std::collections::{hash_map::Entry, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Instant, UNIX_EPOCH};

pub(crate) struct Loaded {
    pub sessions: Vec<Session>,
    pub messages: Messages,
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
    default_cache: bool,
}

impl History {
    pub fn from_env() -> Result<Self, &'static str> {
        let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is unset")?);
        let path = |variable, default| {
            std::env::var_os(variable)
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(default))
        };
        let cache = std::env::var_os("SESSION_FINDER_CACHE");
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
            default_cache: cache.is_none(),
            cache_path: cache
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".cache/session-finder/index.sqlite3")),
        })
    }

    pub fn metadata(&self) -> io::Result<Vec<Session>> {
        Ok(self.load(false, MessageMode::Preview)?.sessions)
    }

    pub fn load(&self, rebuild: bool, mode: MessageMode) -> io::Result<Loaded> {
        let debug = std::env::var_os("SESSION_FINDER_DEBUG").is_some();
        let started = Instant::now();
        let (index, cursor_result, opencode_result) = thread::scope(|scope| {
            let cursor = start_scan(scope, &self.cursor_db, mode, cursor::scan);
            let opencode = start_scan(scope, &self.opencode_db, mode, opencode::scan);
            let index = self.refresh_index(scope, rebuild, debug)?;
            if debug {
                eprintln!("loaded file index in {:?}", started.elapsed());
            }
            Ok::<_, io::Error>((index, cursor(), opencode()))
        })?;
        let (entries, messages) = index;
        // List and resume commands need metadata only, even for split rollouts.
        let messages = (mode == MessageMode::Full).then_some(messages);
        let cursor_sessions = cursor_result.unwrap_or_else(|error| {
            eprintln!("Could not read Cursor history: {error}");
            Vec::new()
        });
        let opencode_sessions = opencode_result.unwrap_or_else(|error| {
            eprintln!("Could not read OpenCode history: {error}");
            Vec::new()
        });
        let mut workspaces = vscode::Workspaces::default();
        let sessions = merge_sessions(
            messages.as_ref(),
            entries
                .into_iter()
                .filter_map(|(path, entry)| {
                    entry.session.map(|mut session| {
                        if session.source == Source::VsCode {
                            workspaces.resolve_context(&path, &mut session);
                        }
                        session
                    })
                })
                .chain(cursor_sessions)
                .chain(opencode_sessions),
        )?;
        if debug {
            eprintln!(
                "loaded {} sessions in {:?}",
                sessions.len(),
                started.elapsed()
            );
        }
        Ok(Loaded {
            sessions,
            messages: messages.unwrap_or_default(),
        })
    }

    fn refresh_index<'s>(
        &'s self,
        scope: &'s thread::Scope<'s, '_>,
        rebuild: bool,
        debug: bool,
    ) -> io::Result<(Entries, Messages)> {
        let (index, mut previous) = Index::open(&self.cache_path, rebuild)?;
        if index.needs_rebuild() {
            eprintln!("Indexing local history; the first run may take a few seconds...");
        }
        let mut next = Entries::with_capacity(previous.len());
        // The number of changes is unknown and usually zero.
        let mut pending = HashMap::new();

        self.discover_files(scope, |file| {
            // Use the index's path key. Active Codex roots precede archives.
            let key = file.path.as_path();
            if next.contains_key(key) || pending.contains_key(key) {
                return Ok(());
            }
            let (modified_ns, len) = match file.stamp {
                Ok(stamp) => stamp,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(read_error(&file.path, error)),
            };
            if let Some((old_path, entry)) = previous.remove_entry(key) {
                if entry.modified_ns == modified_ns
                    && entry.len == len
                    && entry
                        .session
                        .as_ref()
                        .is_none_or(|s| s.archived == file.archived)
                {
                    next.insert(old_path, entry);
                    return Ok(());
                }
                // A changed row must be deleted using its exact stored bytes.
                previous.insert(old_path, entry);
            }
            pending.insert(
                file.path,
                ChangedFile {
                    modified_ns,
                    len,
                    parse: file.parse,
                    archived: file.archived,
                },
            );
            Ok(())
        })?;
        // Only stale or deleted rows remain in previous. Finish every
        // fallible source read before beginning the write transaction.
        let mut changed = Entries::with_capacity(pending.len());
        parse_changed(pending, debug, &mut changed)?;
        let replacing = index.needs_rebuild();
        let dirty = replacing || !previous.is_empty() || !changed.is_empty();
        let started = Instant::now();
        let messages = index.finish(&previous, &changed)?;
        if replacing && self.default_cache {
            // Only retire the old default after publishing the replacement.
            let old = self.cache_path.with_file_name("index.json");
            if crate::cache::is_legacy_index(&old) {
                if let Err(e) = fs::remove_file(&old) {
                    if e.kind() != io::ErrorKind::NotFound {
                        eprintln!("Could not remove old index {}: {e}", old.display());
                    }
                }
            }
        }
        if debug && dirty {
            eprintln!("wrote cache in {:?}", started.elapsed());
        }
        if !changed.is_empty() {
            eprintln!("Indexed {} changed session files.", changed.len());
        }
        if next.is_empty() {
            return Ok((changed, messages));
        }
        next.extend(changed);
        Ok((next, messages))
    }

    fn discover_files<'s>(
        &'s self,
        scope: &'s thread::Scope<'s, '_>,
        mut visit: impl FnMut(DiscoveredFile) -> io::Result<()>,
    ) -> io::Result<()> {
        // Keep archive and workspace precedence independent of worker scheduling.
        let codex = prefetch(scope, || {
            discover(
                codex::session_files(&self.codex_root),
                codex::parse_file,
                false,
            )
            .chain(discover(
                codex::session_files(&self.codex_archive_root),
                codex::parse_file,
                true,
            ))
        });
        let editors =
            prefetch(scope, || {
                discover(
                    copilot::session_files(&self.copilot_root),
                    copilot::parse_file,
                    false,
                )
                .chain(self.vscode_roots.iter().flat_map(|root| {
                    discover(vscode::session_files(root), vscode::parse_file, false)
                }))
            });
        discover(
            claude::session_files(&self.claude_root),
            claude::parse_file,
            false,
        )
        .try_for_each(&mut visit)?;
        codex(&mut visit)?;
        editors(&mut visit)
    }
}

struct DiscoveredFile {
    path: PathBuf,
    stamp: io::Result<(u128, u64)>,
    parse: FileParser,
    archived: bool,
}

fn discover(
    files: SessionFiles,
    parse: FileParser,
    archived: bool,
) -> impl Iterator<Item = DiscoveredFile> {
    files.map(move |path| DiscoveredFile {
        stamp: fs::metadata(&path).map(|meta| {
            let modified_ns = meta
                .modified()
                .ok()
                .and_then(|mtime| mtime.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |time| time.as_nanos());
            (modified_ns, meta.len())
        }),
        path,
        parse,
        archived,
    })
}

// Bound how far each walker can get ahead of the index. On a read error the
// receiver drops before the scope joins the worker, unblocking any send.
const DISCOVERY_BUFFER: usize = 256;

fn prefetch<'s, I>(
    scope: &'s thread::Scope<'s, '_>,
    walk: impl FnOnce() -> I + Copy + Send + 's,
) -> impl FnOnce(&mut dyn FnMut(DiscoveredFile) -> io::Result<()>) -> io::Result<()> + 's
where
    I: Iterator<Item = DiscoveredFile> + 's,
{
    let (tx, rx) = std::sync::mpsc::sync_channel(DISCOVERY_BUFFER);
    let worker = thread::Builder::new().spawn_scoped(scope, move || {
        for file in walk() {
            if tx.send(file).is_err() {
                break;
            }
        }
    });
    move |visit| match worker {
        Ok(handle) => {
            rx.into_iter().try_for_each(visit)?;
            // A panicked walker must never look like a successful partial scan.
            handle
                .join()
                .map_err(|_| io::Error::other("file discovery worker panicked"))
        }
        Err(_) => walk().try_for_each(visit),
    }
}

// Each live provider owns its read-only connection. Defer the scan to the
// caller if the database is absent or the OS cannot start another thread.
fn start_scan<'s>(
    scope: &'s thread::Scope<'s, '_>,
    path: &'s Path,
    mode: MessageMode,
    scan: fn(&Path, MessageMode) -> io::Result<Vec<Session>>,
) -> impl FnOnce() -> io::Result<Vec<Session>> + 's {
    let read = move || scan(path, mode);
    let worker = if path.exists() {
        thread::Builder::new().spawn_scoped(scope, read).ok()
    } else {
        None
    };
    move || match worker {
        Some(handle) => handle.join().expect("provider scan panicked"),
        None => read(),
    }
}

type FileParser = fn(&Path) -> io::Result<Option<Session>>;

struct ChangedFile {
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
    fn read(self, path: PathBuf, debug: bool) -> io::Result<Option<(PathBuf, CacheEntry)>> {
        let started = debug.then(Instant::now);
        let mut session = match (self.parse)(&path) {
            Ok(session) => session,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(read_error(&path, error)),
        };
        if let Some(session) = &mut session {
            session.archived = self.archived;
        }
        if let Some(started) = started {
            eprintln!(
                "parsed {} bytes in {:?}: {}",
                self.len,
                started.elapsed(),
                path.display()
            );
        }
        Ok(Some((
            path,
            CacheEntry {
                modified_ns: self.modified_ns,
                len: self.len,
                session,
            },
        )))
    }
}

fn parse_changed(
    files: HashMap<PathBuf, ChangedFile>,
    debug: bool,
    entries: &mut Entries,
) -> io::Result<()> {
    if files.len() < 2 {
        for (path, file) in files {
            entries.extend(file.read(path, debug)?);
        }
        return Ok(());
    }

    // Limit simultaneous file reads and memory used by large journals.
    let cpus = thread::available_parallelism().map_or(1, usize::from);
    let workers = files.len().min(cpus).min(8);

    // Each job owns its output slot. Only claiming the next job needs a lock.
    let mut results = Vec::with_capacity(files.len());
    results.resize_with(files.len(), || Ok(None));
    let queue = Mutex::new(files.into_iter().zip(&mut results));
    let worker = || {
        for ((path, file), slot) in std::iter::from_fn(|| queue.lock().unwrap().next()) {
            *slot = file.read(path, debug);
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

fn merge_sessions(
    messages: Option<&Messages>,
    parts: impl IntoIterator<Item = Session>,
) -> io::Result<Vec<Session>> {
    let parts = parts.into_iter();
    let mut merged: HashMap<(Source, String), Session> =
        HashMap::with_capacity(parts.size_hint().1.unwrap_or(0));
    for mut part in parts {
        // The map owns the ID during merging. Put it back before sorting.
        let key = (part.source, std::mem::take(&mut part.id));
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
        let Some(messages) = messages else { continue };
        messages.materialize(existing)?;
        messages.materialize(&mut part)?;
        for (dst, src) in [
            (&mut existing.search_text, &part.search_text),
            (&mut existing.assistant_text, &part.assistant_text),
        ] {
            if !dst.contains(src.as_str()) {
                crate::append_line(dst, src);
            }
        }
    }
    let mut sessions = Vec::with_capacity(merged.len());
    for ((_, id), mut session) in merged {
        if session.source != Source::VsCode
            || session.cached_text_id.is_some()
            || !session.search_text.is_empty()
            || !session.assistant_text.is_empty()
        {
            session.id = id;
            sessions.push(session);
        }
    }
    sessions.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| a.id.cmp(&b.id)));
    Ok(sessions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resume_command;

    fn synthetic_files() -> impl Iterator<Item = DiscoveredFile> {
        (0..DISCOVERY_BUFFER * 3).map(|i| DiscoveredFile {
            path: i.to_string().into(),
            stamp: Ok((0, i as u64)),
            parse: |_| Ok(None),
            archived: false,
        })
    }

    #[test]
    fn discovery_drains_large_streams_in_order_and_cancels_on_error() {
        thread::scope(|scope| {
            let first = prefetch(scope, synthetic_files);
            let second = prefetch(scope, synthetic_files);
            let mut count = 0;
            first(&mut |file| {
                assert_eq!(file.stamp?.1, count);
                count += 1;
                Ok(())
            })
            .unwrap();
            assert_eq!(count, (DISCOVERY_BUFFER * 3) as u64);
            let error = second(&mut |_| Err(io::ErrorKind::PermissionDenied.into())).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        });
    }

    #[test]
    fn discovery_worker_panic_does_not_report_a_complete_scan() {
        thread::scope(|scope| {
            let scan = prefetch(scope, || {
                synthetic_files().inspect(|file| {
                    if file.path == Path::new("1") {
                        panic!("simulated failure");
                    }
                })
            });
            assert!(scan(&mut |_| Ok(())).is_err());
        });
    }

    #[test]
    fn changed_files_skip_deletions_cache_empty_results_and_report_read_errors() {
        let job = |name: &str, parse| {
            (
                PathBuf::from(name),
                ChangedFile {
                    modified_ns: 1,
                    len: 2,
                    parse,
                    archived: false,
                },
            )
        };
        let jobs = HashMap::from([
            job("empty", |_| Ok(None)),
            job("deleted", |_| Err(io::ErrorKind::NotFound.into())),
        ]);
        let mut entries = HashMap::new();
        parse_changed(jobs, false, &mut entries).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[Path::new("empty")].session.is_none());

        let jobs = HashMap::from([
            job("empty", |_| Ok(None)),
            job("denied", |_| Err(io::ErrorKind::PermissionDenied.into())),
        ]);
        let error = parse_changed(jobs, false, &mut entries).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("denied"));
    }

    #[test]
    fn migrated_vscode_copies_keep_the_known_workspace_in_either_order() {
        let empty = Session {
            cached_text_id: None,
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
            let merged = merge_sessions(Some(&Messages::default()), parts).unwrap();
            assert_eq!(merged.len(), 1);
            assert_eq!(merged[0].id, "11111111-2222-4333-8444-555555555555");
            assert_eq!(resume_command(&merged[0]).unwrap(), "code '/work'");
        }
    }

    #[test]
    fn resumed_rollouts_form_one_searchable_session() {
        let parts = vec![
            Session {
                cached_text_id: None,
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
                cached_text_id: None,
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
        let merged = merge_sessions(Some(&Messages::default()), parts).unwrap();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, "same");
        assert_eq!(merged[0].cwd, PathBuf::from("/new"));
        assert!(merged[0].search_text.contains("earlier words"));
        assert!(merged[0].search_text.contains("later words"));
        assert!(merged[0].assistant_text.contains("earlier answer"));
        assert!(merged[0].assistant_text.contains("later answer"));
    }
}

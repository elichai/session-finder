mod args;
mod cache;
mod claude;
mod codex;
mod copilot;
mod cursor;
mod history;
mod json_lines;
mod opencode;
mod picker;
mod session_files;
mod timestamp;
mod vscode;
mod vscode_native;
mod vscode_open;
mod vscode_remote;

use args::{Action, Args};
use history::History;
use percent_encoding::{percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::fmt::Display;
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// RFC 3986 unreserved characters (`A-Za-z0-9-._~`) stay literal.
const URI_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Like `URI_COMPONENT`, keeping `/` literal for URI paths (matching VS Code's `URI.toString()`).
const URI_PATH: &AsciiSet = &URI_COMPONENT.remove(b'/');

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub enum Source {
    Claude,
    Codex,
    Copilot,
    OpenCode,
    Cursor,
    VsCode,
}

#[derive(Deserialize)]
pub(crate) struct BorrowedStr<'a>(#[serde(borrow)] pub(crate) Cow<'a, str>);

impl<'a> BorrowedStr<'a> {
    pub(crate) fn from_raw(raw: &'a RawValue) -> Option<Self> {
        serde_json::from_str(raw.get()).ok()
    }
}

impl std::ops::Deref for BorrowedStr<'_> {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl Display for BorrowedStr<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Session {
    pub source: Source,
    pub id: String,
    pub cwd: PathBuf,
    pub updated: i64,
    // Message bodies live in a separate table and never enter metadata JSON.
    #[serde(skip)]
    cached_text_id: Option<i64>,
    #[serde(skip)]
    pub search_text: String,
    #[serde(skip)]
    pub assistant_text: String,
    pub preview: String,
    pub archived: bool,
    pub vscode: Option<vscode::Context>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MessageMode {
    Preview,
    Full,
}

#[cfg(test)]
fn assert_previews_match(full: &[Session], previews: &[Session]) {
    // Session serialization includes all metadata and excludes search bodies.
    assert_eq!(
        serde_json::to_string(full).unwrap(),
        serde_json::to_string(previews).unwrap()
    );
    assert!(previews
        .iter()
        .all(|s| s.search_text.is_empty() && s.assistant_text.is_empty()));
}

impl Session {
    /// Appends a user or assistant message, capturing the first non-blank user turn as `preview`.
    pub(crate) fn push_message(&mut self, text: &str, assistant: bool) {
        self.record_message(text, assistant, MessageMode::Full);
    }

    fn record_message(&mut self, text: &str, assistant: bool, mode: MessageMode) {
        if text.trim().is_empty() {
            return;
        }
        if !assistant && self.preview.is_empty() {
            self.preview = text.chars().take(240).collect();
        }
        if mode == MessageMode::Preview {
            return;
        }
        append_line(
            if assistant {
                &mut self.assistant_text
            } else {
                &mut self.search_text
            },
            text,
        );
    }

    pub(crate) fn push_search_text(&mut self, text: &str) {
        append_line(&mut self.search_text, text);
    }
}

pub(crate) fn append_line(target: &mut String, text: &str) {
    if text.trim().is_empty() {
        return;
    }
    if !target.is_empty() {
        target.push('\n');
    }
    target.push_str(text);
}

/// Returns true only for canonical hyphenated 36-character UUID strings.
pub(crate) fn is_uuid(value: &str) -> bool {
    const PATTERN: &[u8; 36] = b"xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx";
    if value.len() != PATTERN.len() {
        return false;
    }
    value
        .bytes()
        .zip(PATTERN)
        .fold(true, |valid, (byte, &pattern)| {
            let matches = if pattern == b'-' {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            };
            valid & matches
        })
}

/// Valid inputs are common. The non-short-circuiting reduction lets LLVM
/// check multiple bytes at a time.
pub(crate) fn valid_bytes(bytes: &[u8], check: impl Fn(u8) -> bool) -> bool {
    bytes.iter().fold(true, |valid, &byte| valid & check(byte))
}

pub(crate) fn has_control(text: &str) -> bool {
    if text.is_ascii() {
        text.bytes()
            .fold(false, |found, b| found | b.is_ascii_control())
    } else {
        text.chars()
            .fold(false, |found, ch| found | ch.is_control())
    }
}

pub(crate) fn percent_encode_component(bytes: &[u8]) -> impl Display + '_ {
    percent_encode(bytes, URI_COMPONENT)
}

pub(crate) fn percent_encode_path(bytes: &[u8]) -> impl Display + '_ {
    percent_encode(bytes, URI_PATH)
}

/// Returns a file's modification time in Unix seconds (negative for pre-1970 timestamps).
pub(crate) fn file_modified_secs(path: &Path) -> io::Result<i64> {
    let modified = fs::metadata(path)?.modified()?;
    Ok(match modified.duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        Err(error) => -i64::try_from(error.duration().as_secs()).unwrap_or(i64::MAX),
    })
}

/// Opens a SQLite database read-only inside a transaction so queries read one consistent
/// snapshot (including committed WAL updates) without writing to or creating the file.
pub(crate) fn open_readonly_snapshot(database: &Path) -> io::Result<Option<rusqlite::Connection>> {
    if !database.try_exists()? {
        return Ok(None);
    }
    let connection =
        rusqlite::Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(io::Error::other)?;
    connection
        .busy_timeout(Duration::from_millis(200))
        .map_err(io::Error::other)?;
    connection
        .execute_batch("BEGIN")
        .map_err(io::Error::other)?;
    Ok(Some(connection))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SelectionAction {
    Copy,
    OpenGui,
}

const HELP: &str = "\
Usage: session-finder [--fuzzy] [--list | --print SESSION_ID | --open SESSION_ID] [--rebuild]

Search local Claude, Codex, Copilot CLI, OpenCode, VS Code chat, and Cursor sessions, most recent first.
VS Code includes Copilot and other native Chat participants.
Search matches the typed phrase; --fuzzy enables loose subsequence matching.
Both modes use literal characters and smart case, without extended-search operators.
Enter copies the resume command. Ctrl-O opens a supported app session. Esc cancels.
Copilot CLI sessions resume in a terminal; use Enter or --print.
OpenCode: Ctrl-O sends the session ID to OpenCode Desktop 2.4.4 or later.
Enter copies an OpenCode v2 terminal resume command.
VS Code native chats open in their recorded workspace, including saved .code-workspace files.
Enter copies a resume command; Ctrl-O opens the exact native chat without a helper extension.
Recovery-only transcripts and unknown workspaces retain workspace-opening commands.
VS Code titles, workspace targets, and participant IDs are always searchable.
Ctrl-A toggles assistant-answer search (off initially). Ctrl-R refreshes history.
The bottom pane shows a highlighted matching passage. Requires fzf 0.71.0 or later.
Assistant answers are always indexed in the private plaintext cache.
Cursor opening requires the local Session Finder helper extension.

SESSION_FINDER_CACHE sets the private cache file path.
SESSION_FINDER_CLAUDE_ROOT, SESSION_FINDER_CODEX_ROOT, and
SESSION_FINDER_CODEX_ARCHIVE_ROOT override history roots.
SESSION_FINDER_COPILOT_ROOT overrides Copilot's session-state directory.
Otherwise Copilot uses $COPILOT_HOME/session-state or ~/.copilot/session-state.
SESSION_FINDER_VSCODE_ROOT sets VS Code workspaceStorage directories (colon-separated).
Otherwise VS Code uses desktop, Insiders, and Remote server locations under $HOME.
The sibling globalStorage/emptyWindowChatSessions directory is also read.
SESSION_FINDER_CURSOR_DB overrides Cursor's local history database.
SESSION_FINDER_OPENCODE_DB overrides OpenCode's SQLite database.
Otherwise OpenCode uses $OPENCODE_DB or opencode/opencode.db under $XDG_DATA_HOME or ~/.local/share.
";

fn main() {
    if let Err(error) = run() {
        eprintln!("session-finder: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse(std::env::args().skip(1))?;
    match &args.action {
        Action::Help => {
            print!("{HELP}");
            return Ok(());
        }
        Action::PickerHeader => {
            picker::print_header();
            return Ok(());
        }
        Action::PickerPreview { path, fuzzy, query } => {
            return Ok(picker::print_preview(path, query, *fuzzy)?);
        }
        _ => (),
    }

    let history = History::from_env()?;
    let mode = match args.action {
        Action::Pick | Action::PickerRows => MessageMode::Full,
        _ => MessageMode::Preview,
    };
    let loaded = history.load(args.rebuild, mode)?;
    let sessions = &loaded.sessions;
    match &args.action {
        Action::PickerRows => {
            picker::write_rows(&loaded, &mut io::stdout().lock())?;
            return Ok(());
        }
        Action::List => {
            for session in sessions {
                println!(
                    "{}\t{}\t{}\t{}\t{}",
                    session.updated,
                    display_source(session),
                    session.id,
                    session.cwd.display(),
                    clean(&session.preview, 100)
                );
            }
            return Ok(());
        }
        Action::Print(id) | Action::Open(id) => {
            let session = find_unique_session(sessions, id)?;
            if matches!(args.action, Action::Open(_)) {
                return open_gui(session);
            }
            warn_if_missing(session);
            println!("{}", resume_command(session)?);
            return Ok(());
        }
        Action::Pick => (),
        Action::Help | Action::PickerHeader | Action::PickerPreview { .. } => unreachable!(),
    }

    if sessions.is_empty() {
        return Err(
            "no Claude, Codex, Copilot CLI, OpenCode, VS Code chat, or Cursor sessions found"
                .into(),
        );
    }
    let Some((selected, action)) = picker::choose(loaded, args.fuzzy)? else {
        return Ok(());
    };

    // Refresh runs in a picker child, so resolve its stable identity against fresh history.
    let sessions = history.metadata()?;
    let session = sessions
        .iter()
        .find(|session| matches_identity(session, &selected))
        .ok_or("selected session no longer exists; reopen the picker")?;
    if action == SelectionAction::OpenGui {
        return open_gui(session);
    }
    warn_if_missing(session);
    let command = resume_command(session)?;
    if copy_to_clipboard(&command) {
        eprintln!("Copied resume command to clipboard.");
    } else {
        eprintln!("Clipboard unavailable; command is printed below.");
    }
    println!("{command}");
    Ok(())
}

fn matches_identity(session: &Session, key: &str) -> bool {
    key.split_once(':')
        .is_some_and(|(source, id)| source == source_name(session.source) && id == session.id)
}

fn find_unique_session<'a>(sessions: &'a [Session], id: &str) -> Result<&'a Session, String> {
    // Sessions are unique by provider and ID. A custom Copilot ID may itself contain ':'.
    if id.contains(':') {
        if let Some(session) = sessions
            .iter()
            .find(|session| matches_identity(session, id))
        {
            return Ok(session);
        }
    }
    let mut matches = sessions.iter().filter(|session| session.id == id);
    match (matches.next(), matches.count()) {
        (Some(session), 0) => Ok(session),
        (first, remaining) => {
            let count = usize::from(first.is_some()) + remaining;
            Err(format!("expected one session for {id}, found {count}"))
        }
    }
}

fn copy_to_clipboard(text: &str) -> bool {
    let Ok(mut child) = Command::new("pbcopy").stdin(Stdio::piped()).spawn() else {
        return false;
    };
    let written = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
    let exited = child.wait().is_ok_and(|status| status.success());
    written && exited
}

fn desktop_url(session: &Session) -> io::Result<String> {
    let id = &session.id;
    match session.source {
        Source::Codex if is_uuid(id) => Ok(format!("codex://threads/{id}")),
        Source::Cursor if is_uuid(id) => Ok(format!(
            "cursor://session-finder.cursor-session-opener/open?id={id}&cwd={}",
            percent_encode_component(session.cwd.as_os_str().as_encoded_bytes())
        )),
        Source::OpenCode if id.len() <= 256 && opencode::is_session_id(id) => {
            Ok(format!("opencode://session/{id}"))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid {} desktop session ID", source_name(session.source)),
        )),
    }
}

fn claude_command(session: &Session) -> Result<Command, &'static str> {
    if !is_uuid(&session.id) {
        return Err("session has an invalid ID");
    }
    let mut command = Command::new("claude");
    command
        .current_dir(&session.cwd)
        .args(["--desktop", "--resume", &session.id]);
    Ok(command)
}

fn open_gui(session: &Session) -> Result<(), Box<dyn std::error::Error>> {
    warn_if_missing(session);
    let name = source_name(session.source);
    let launch_error =
        |error: io::Error| io::Error::new(error.kind(), format!("could not open {name}: {error}"));
    match session.source {
        Source::Copilot => {
            return Err("Copilot CLI has no supported desktop session link; \
                        use Enter or --print to copy its resume command"
                .into());
        }
        Source::VsCode => {
            vscode_open::open(session)?;
            println!(
                "Requested VS Code session {} in its recorded workspace.",
                session.id
            );
            return Ok(());
        }
        Source::Claude => {
            let mut command = claude_command(session)?;
            if !io::stdout().is_terminal() {
                // Claude's desktop handoff rejects redirected output, including CLI wrappers.
                let terminal = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open("/dev/tty")
                    .map_err(|_| "Claude Desktop opening requires a terminal")?;
                command.stdout(terminal.try_clone()?).stderr(terminal);
            }
            let status = command.status().map_err(launch_error)?;
            if !status.success() {
                return Err(format!("could not open {name}: {status}").into());
            }
        }
        Source::Codex | Source::Cursor | Source::OpenCode => {
            open::that(desktop_url(session)?).map_err(launch_error)?;
        }
    }
    println!(
        "Requested {name} session {} in its app. PWD: {}",
        session.id,
        session.cwd.display()
    );
    Ok(())
}

fn source_name(source: Source) -> &'static str {
    match source {
        Source::Claude => "Claude",
        Source::Codex => "Codex",
        Source::Copilot => "Copilot",
        Source::OpenCode => "OpenCode",
        Source::Cursor => "Cursor",
        Source::VsCode => "VSCode",
    }
}

fn display_source(session: &Session) -> &'static str {
    match (session.source, session.archived) {
        (Source::Claude, true) => "Claude*",
        (Source::Codex, true) => "Codex*",
        (Source::Cursor, true) => "Cursor*",
        (Source::Copilot, true) => "Copilot*",
        (Source::OpenCode, true) => "OpenCode*",
        (Source::VsCode, true) => "VSCode*",
        (source, false) => source_name(source),
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn age(updated: i64, now: i64) -> String {
    let seconds = now.saturating_sub(updated).max(0);
    if seconds < 60 {
        "now".into()
    } else if seconds < 3_600 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h ago", seconds / 3_600)
    } else {
        format!("{}d ago", seconds / 86_400)
    }
}

fn clean(value: &str, limit: usize) -> String {
    value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(limit)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn display_cwd(path: &Path, home: Option<&Path>) -> String {
    let text = match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(relative) if relative.as_os_str().is_empty() => "~".to_owned(),
        Some(relative) => format!("~/{}", relative.display()),
        None => path.display().to_string(),
    };
    let text = clean(&text, usize::MAX);
    let len = text.chars().count();
    if len > 28 {
        format!("…{}", text.chars().skip(len - 27).collect::<String>())
    } else {
        text
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn resume_command(session: &Session) -> io::Result<String> {
    let cwd = shell_quote(&session.cwd.to_string_lossy());
    let id = shell_quote(&session.id);
    Ok(match session.source {
        Source::Claude => format!("cd -- {cwd} && claude --resume {id}"),
        Source::Codex => format!("codex resume {id} -C {cwd}"),
        Source::Copilot => format!("cd -- {cwd} && copilot --resume={id}"),
        Source::OpenCode => {
            let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
            let database = opencode::database_path(&home)?;
            format!(
                "cd -- {cwd} && OPENCODE_DB={} opencode --standalone --session {id}",
                shell_quote(&database.to_string_lossy()),
            )
        }
        Source::Cursor => {
            let opener = if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            };
            format!("{opener} {}", shell_quote(&desktop_url(session)?))
        }
        Source::VsCode if vscode_open::command(session, true).is_ok() => {
            let executable = std::env::current_exe().unwrap_or_else(|_| "session-finder".into());
            format!(
                "{} --open {}",
                shell_quote(&executable.to_string_lossy()),
                shell_quote(&picker::identity(session)),
            )
        }
        Source::VsCode
            if session.cwd.as_os_str().is_empty()
                && session
                    .vscode
                    .as_ref()
                    .and_then(|context| context.target.as_ref())
                    .is_none() =>
        {
            format!(
                "# VS Code chat {}: reopen it from VS Code's Chat sessions view",
                session.id
            )
        }
        Source::VsCode => {
            let context = session.vscode.as_ref();
            let editor = context.map_or("code", |context| context.editor.command());
            let target = context
                .and_then(|context| context.target.as_deref())
                .unwrap_or(&session.cwd);
            format!("{editor} {}", shell_quote(&target.to_string_lossy()))
        }
    })
}

fn warn_if_missing(session: &Session) {
    if session.source == Source::VsCode {
        if let Some(target) = session
            .vscode
            .as_ref()
            .and_then(|context| context.target.as_deref())
        {
            if !target.exists() {
                eprintln!("Recorded workspace is missing: {}", target.display());
            }
            return;
        }
        if session.cwd.as_os_str().is_empty() {
            return;
        }
    }
    if !session.cwd.is_dir() {
        eprintln!(
            "Recorded working directory is missing: {}",
            session.cwd.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_uuid_accepts_only_canonical_hyphenated_uuids() {
        assert!(is_uuid("123e4567-e89b-12d3-a456-426614174000"));
        assert!(is_uuid("123E4567-E89B-12D3-A456-426614174000"));
        for invalid in [
            "",
            "123e4567e89b12d3a456426614174000",
            "{123e4567-e89b-12d3-a456-426614174000}",
            "urn:uuid:123e4567-e89b-12d3-a456-426614174000",
            "123e4567-e89b-12d3-a456-42661417400",
            "123e4567-e89b-12d3-a456-42661417400g",
            "123e456-7e89b-12d3-a456-426614174000",
            "123e4567_e89b-12d3-a456-426614174000",
            "123e4567-e89b-12d3-a456-4266141740é",
        ] {
            assert!(!is_uuid(invalid), "{invalid}");
        }
    }

    #[test]
    fn uuid_validation_checks_every_byte_and_separator() {
        let mut id = *b"123e4567-e89b-12d3-a456-426614174000";
        for i in 0..id.len() {
            let original = id[i];
            for byte in 0..=127 {
                id[i] = byte;
                let expected = if original == b'-' {
                    byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                };
                assert_eq!(
                    is_uuid(std::str::from_utf8(&id).unwrap()),
                    expected,
                    "byte {byte} at {i}"
                );
            }
            id[i] = original;
        }
    }

    #[test]
    fn control_checks_preserve_unicode_semantics() {
        for ch in '\0'..='\u{ff}' {
            let text = format!("start{ch}end");
            assert_eq!(has_control(&text), ch.is_control());
            assert_eq!(has_control(&format!("文{text}")), ch.is_control());
        }
    }

    #[test]
    fn resume_command_quotes_untrusted_cwd() {
        let session = Session {
            cached_text_id: None,
            source: Source::Claude,
            id: "abc".into(),
            cwd: PathBuf::from("/tmp/O'Brien; echo bad"),
            updated: 0,
            search_text: String::new(),
            assistant_text: String::new(),
            preview: String::new(),
            archived: false,
            vscode: None,
        };
        assert_eq!(
            resume_command(&session).unwrap(),
            "cd -- '/tmp/O'\\''Brien; echo bad' && claude --resume 'abc'"
        );
    }

    #[test]
    fn archived_codex_resumes_by_id() {
        let session = Session {
            cached_text_id: None,
            source: Source::Codex,
            id: "abc".into(),
            cwd: "/work".into(),
            updated: 1,
            search_text: String::new(),
            assistant_text: String::new(),
            preview: String::new(),
            archived: true,
            vscode: None,
        };
        assert_eq!(
            resume_command(&session).unwrap(),
            "codex resume 'abc' -C '/work'"
        );
    }

    #[test]
    fn gui_commands_target_exact_sessions_without_a_shell() {
        let mut session = Session {
            cached_text_id: None,
            source: Source::Codex,
            id: "019c675d-0e41-7f71-925f-1ccc0da0f692".into(),
            cwd: "/work".into(),
            updated: 0,
            search_text: String::new(),
            assistant_text: String::new(),
            preview: String::new(),
            archived: false,
            vscode: None,
        };
        assert_eq!(
            desktop_url(&session).unwrap(),
            "codex://threads/019c675d-0e41-7f71-925f-1ccc0da0f692"
        );
        session.source = Source::Claude;
        session.cwd = "/tmp/O'Brien; echo bad".into();
        let command = claude_command(&session).unwrap();
        assert_eq!(command.get_program(), "claude");
        assert_eq!(command.get_current_dir(), Some(session.cwd.as_path()));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["--desktop", "--resume", &session.id]
        );
        session.source = Source::Cursor;
        let url = "cursor://session-finder.cursor-session-opener/open?id=019c675d-0e41-7f71-925f-1ccc0da0f692&cwd=%2Ftmp%2FO%27Brien%3B%20echo%20bad";
        assert_eq!(desktop_url(&session).unwrap(), url);
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        assert_eq!(
            resume_command(&session).unwrap(),
            format!("{opener} '{url}'")
        );
        session.cwd = "/tmp/é?&#".into();
        assert!(desktop_url(&session)
            .unwrap()
            .ends_with("cwd=%2Ftmp%2F%C3%A9%3F%26%23"));
        session.id = "../new".into();
        assert!(desktop_url(&session).is_err());
        assert!(resume_command(&session).is_err());
        session.source = Source::Codex;
        assert!(desktop_url(&session).is_err());
        session.source = Source::Claude;
        assert!(claude_command(&session).is_err());

        session.source = Source::OpenCode;
        session.id = "ses_bad?prompt=unexpected".into();
        assert!(desktop_url(&session).is_err());
        session.id = format!("ses_{}", "x".repeat(252));
        assert_eq!(
            desktop_url(&session).unwrap(),
            format!("opencode://session/{}", session.id)
        );
        session.id.push('x');
        assert!(desktop_url(&session).is_err());
    }

    #[test]
    fn optional_strings_borrow_unescaped_json() {
        #[derive(Deserialize)]
        struct Field<'a> {
            #[serde(borrow)]
            value: Option<BorrowedStr<'a>>,
        }

        let plain: Field<'_> = serde_json::from_str(r#"{"value":"plain"}"#).unwrap();
        assert!(matches!(
            plain.value,
            Some(BorrowedStr(Cow::Borrowed("plain")))
        ));
        let escaped: Field<'_> = serde_json::from_str(r#"{"value":"a\"b"}"#).unwrap();
        assert!(matches!(escaped.value, Some(BorrowedStr(Cow::Owned(value))) if value == "a\"b"));
        let missing: Field<'_> = serde_json::from_str("{}").unwrap();
        assert!(missing.value.is_none());
        let direct: BorrowedStr<'_> = serde_json::from_str(r#""plain""#).unwrap();
        assert!(matches!(direct, BorrowedStr(Cow::Borrowed("plain"))));
    }
}

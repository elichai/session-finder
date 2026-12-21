//! Reader for Claude Code JSONL session logs under `~/.claude/projects`.

use crate::{
    file_modified_secs, is_uuid, json_lines::JsonLines, session_files::SessionFiles, BorrowedStr,
    Session, Source,
};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
struct ClaudeRow<'a> {
    #[serde(rename = "sessionId", borrow)]
    session_id: Option<BorrowedStr<'a>>,
    #[serde(borrow)]
    cwd: Option<&'a RawValue>,
    #[serde(rename = "type", borrow)]
    kind: Option<BorrowedStr<'a>>,
    #[serde(borrow)]
    timestamp: Option<&'a RawValue>,
    #[serde(borrow)]
    message: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct ClaudeMessage<'a> {
    #[serde(borrow)]
    content: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct ClaudeTextBlock<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<BorrowedStr<'a>>,
    #[serde(borrow)]
    text: Option<BorrowedStr<'a>>,
}

#[cfg(test)]
pub fn scan(root: &Path) -> Vec<Session> {
    let mut sessions: Vec<_> = session_files(root)
        .filter_map(|path| parse_file(&path).unwrap())
        .collect();
    sessions.sort_by_key(|session| std::cmp::Reverse(session.updated));
    sessions
}

pub fn session_files(root: &Path) -> SessionFiles {
    SessionFiles::new(root, |path| {
        path.extension().is_some_and(|ext| ext == "jsonl")
            && path
                .file_stem()
                .is_some_and(|stem| is_uuid(&stem.to_string_lossy()))
    })
    // A session's tool results and subagent logs live in <uuid>/ beside
    // <uuid>.jsonl. A UUID alone can also name a regular project directory.
    .skip_dirs(|path| {
        path.file_name()
            .and_then(|s| s.to_str())
            .is_some_and(is_uuid)
            && path
                .with_extension("jsonl")
                .symlink_metadata()
                .is_ok_and(|m| m.is_file())
    })
}

pub fn parse_file(path: &Path) -> io::Result<Option<Session>> {
    parse_reader(path, BufReader::new(fs::File::open(path)?))
}

fn parse_reader(path: &Path, reader: impl BufRead) -> io::Result<Option<Session>> {
    let Some(id) = path.file_stem() else {
        return Ok(None);
    };
    let mut session = Session {
        cached_text_id: None,
        source: Source::Claude,
        id: id.to_string_lossy().into_owned(),
        cwd: PathBuf::new(),
        updated: 0,
        search_text: String::new(),
        assistant_text: String::new(),
        preview: String::new(),
        archived: false,
        vscode: None,
    };
    let mut has_cwd = false;
    let mut genuine = false;
    let mut lines = JsonLines::new(reader);
    while let Some(line) = lines.next_line()? {
        let Ok(row) = serde_json::from_slice::<ClaudeRow<'_>>(line) else {
            continue;
        };
        if row.session_id.as_deref() != Some(session.id.as_str()) {
            continue;
        }
        if !has_cwd {
            if let Some(dir) = row.cwd.and_then(BorrowedStr::from_raw) {
                session.cwd = PathBuf::from(&*dir);
                has_cwd = true;
            }
        }
        if let Some(ts) = row
            .timestamp
            .and_then(BorrowedStr::from_raw)
            .and_then(|text| parse_timestamp(&text))
        {
            session.updated = session.updated.max(ts);
        }
        let assistant = match row.kind.as_deref() {
            Some("user") => false,
            Some("assistant") => true,
            _ => continue,
        };
        genuine |= !assistant;
        let Some(message) = row
            .message
            .and_then(|raw| serde_json::from_str::<ClaudeMessage<'_>>(raw.get()).ok())
        else {
            continue;
        };
        if let Some(text) = message_text(message.content) {
            session.push_message(&text, assistant);
        }
    }
    if !genuine || !has_cwd {
        return Ok(None);
    }
    if session.updated == 0 {
        session.updated = file_modified_secs(path)?;
    }
    Ok(Some(session))
}

fn message_text(value: Option<&RawValue>) -> Option<String> {
    let raw = value?;
    if let Some(text) = BorrowedStr::from_raw(raw) {
        return Some(text.0.into_owned());
    }
    let parts = serde_json::from_str::<Vec<&RawValue>>(raw.get()).ok()?;
    Some(
        parts
            .into_iter()
            .filter_map(|part| serde_json::from_str::<ClaudeTextBlock<'_>>(part.get()).ok())
            .filter(|part| part.kind.as_deref() == Some("text"))
            .filter_map(|part| part.text)
            .flat_map(|content| [Cow::Borrowed(" "), content.0])
            .skip(1)
            .collect(),
    )
}

fn parse_timestamp(value: &str) -> Option<i64> {
    crate::timestamp::parse(value).or_else(|| value.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_only_companion_directories_and_never_the_requested_root() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("123e4567-e89b-12d3-a456-426614174000");
        let companion = project.join("nested/123e4567-e89b-12d3-a456-426614174001");
        let log = companion.with_extension("jsonl");
        let inner = companion.join("subagents/123e4567-e89b-12d3-a456-426614174002.jsonl");
        fs::create_dir_all(inner.parent().unwrap()).unwrap();
        fs::write(&log, "").unwrap();
        fs::write(&inner, "").unwrap();
        assert_eq!(session_files(temp.path()).collect::<Vec<_>>(), [log]);
        assert_eq!(session_files(&companion).collect::<Vec<_>>(), [inner]);
    }

    #[test]
    fn read_errors_do_not_return_a_partial_session() {
        let prefix = b"{\"type\":\"user\",\"sessionId\":\"123e4567-e89b-12d3-a456-426614174000\",\"cwd\":\"/work\",\"timestamp\":\"2025-01-01T00:00:00Z\",\"message\":{\"content\":\"partial conversation\"}}\n";
        let reader = crate::json_lines::reader_failing_after(prefix);
        let path = Path::new("123e4567-e89b-12d3-a456-426614174000.jsonl");
        assert_eq!(
            parse_reader(path, reader).unwrap_err().kind(),
            io::ErrorKind::Other
        );
    }

    #[test]
    fn parse_timestamp_accepts_rfc3339_and_numeric_epoch_seconds() {
        assert_eq!(parse_timestamp("2025-01-02T03:04:05Z"), Some(1_735_787_045));
        assert_eq!(parse_timestamp("1735787045"), Some(1_735_787_045));
        assert_eq!(parse_timestamp("not-a-timestamp"), None);
    }

    #[test]
    fn scans_conversation_and_ignores_sidecar_and_bad_lines() {
        let root = tempfile::tempdir().unwrap();
        let id = "123e4567-e89b-12d3-a456-426614174000";
        fs::write(root.path().join(format!("{id}.jsonl")), format!(
            "{{\"type\":\"user\",\"sessionId\":\"{id}\",\"cwd\":\"/work\",\"timestamp\":\"2025-01-02T03:04:05.000Z\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"find this phrase\"}}]}}}}\nnot-json\n{{\"type\":\"assistant\",\"sessionId\":\"{id}\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"assistant answer\"}},{{\"type\":\"tool_use\",\"text\":\"exclude tool\"}}]}}}}\n"
        )).unwrap();
        fs::write(
            root.path()
                .join("agent-123e4567-e89b-12d3-a456-426614174000.jsonl"),
            "{}",
        )
        .unwrap();
        let found = scan(root.path());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, id);
        assert_eq!(found[0].cwd, PathBuf::from("/work"));
        assert_eq!(found[0].search_text, "find this phrase");
        assert_eq!(found[0].assistant_text, "assistant answer");
        assert_eq!(found[0].updated, 1_735_787_045);
    }

    #[test]
    fn reads_escaped_string_and_mixed_content_blocks() {
        let root = tempfile::tempdir().unwrap();
        let id = "123e4567-e89b-12d3-a456-426614174000";
        let first = serde_json::json!({
            "type": "user",
            "sessionId": id,
            "cwd": "/tmp/O'Brien\\work",
            "timestamp": "2025-01-02T03:04:05.000Z",
            "message": {"content": "quote \" and slash \\"}
        });
        let first_json = first.to_string();
        let parsed: ClaudeRow<'_> = serde_json::from_str(&first_json).unwrap();
        assert!(matches!(
            parsed.kind,
            Some(BorrowedStr(Cow::Borrowed("user")))
        ));
        assert!(
            matches!(parsed.session_id, Some(BorrowedStr(Cow::Borrowed(value))) if value == id)
        );
        let second = serde_json::json!({
            "type": "user",
            "sessionId": id,
            "message": {"content": [
                {"type": "image", "text": "ignore"},
                7,
                {"type": "text", "text": "alpha"},
                {"type": "text", "text": ""},
                {"type": "text", "text": "β"}
            ]}
        });
        let malformed_cwd = serde_json::json!({
            "type": "user",
            "sessionId": id,
            "cwd": 7,
            "message": {"content": "keep despite bad cwd"}
        });
        fs::write(
            root.path().join(format!("{id}.jsonl")),
            format!("{first}\n{second}\n{malformed_cwd}\n"),
        )
        .unwrap();

        let found = scan(root.path());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].cwd, PathBuf::from("/tmp/O'Brien\\work"));
        assert_eq!(
            found[0].search_text,
            "quote \" and slash \\\nalpha  β\nkeep despite bad cwd"
        );
        assert_eq!(found[0].preview, "quote \" and slash \\");
    }
}

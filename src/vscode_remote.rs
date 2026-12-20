//! Reopen Remote-SSH chats whose history lives under `~/.vscode-server`.
//!
//! Server storage has no `workspace.json`; its directory name is
//! `md5("vscode-remote://ssh-remote%2B<host><folder>")`. Copilot's debug log records the
//! workspace folder, so a candidate is trusted only when it reproduces that hash.

use crate::{
    is_uuid, percent_encode_component, percent_encode_path, vscode, vscode_open, BorrowedStr,
    Session,
};
use md5::{Digest, Md5};
use std::{
    collections::HashSet,
    fs,
    io::Read,
    path::{Component, Path},
};

const MARKER: &str = "workspace with the following folders:";
const SCAN_BYTES: u64 = 1024 * 1024;
const MAX_LOGS: usize = 32;
const MAX_NESTING: u8 = 4;

/// `vscode://vscode-remote/ssh-remote+HOST/FOLDER?session=...` for a verified server chat.
pub fn url(session: &Session) -> Option<String> {
    let context = session.vscode.as_ref()?;
    let storage = context.remote_storage.as_deref()?;
    let name = storage.file_name()?.to_str()?.to_ascii_lowercase();
    // VS Code appends `-N` when a storage directory name is already taken.
    let hash = name
        .split_once('-')
        .filter(|(_, n)| !n.is_empty() && crate::valid_bytes(n.as_bytes(), |b| b.is_ascii_digit()))
        .map_or(name.as_str(), |(hash, _)| hash);
    if !is_uuid(&session.id)
        || hash.len() != 32
        || !crate::valid_bytes(hash.as_bytes(), |b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let expected = u128::from_str_radix(hash, 16).ok()?.to_be_bytes();
    let hosts = hosts();
    let mut seen = HashSet::new();
    let mut matches = |folder: &str| {
        if !seen.insert(folder.to_owned()) {
            return None;
        }
        let path = encode_path(folder)?;
        hosts
            .iter()
            .find(|host| {
                let mut hasher = Md5::new();
                hasher.update(b"vscode-remote://ssh-remote%2B");
                hasher.update(host.as_bytes());
                hasher.update(path.as_bytes());
                hasher.finalize().as_slice() == expected
            })
            .map(|host| format!("{host}{path}"))
    };
    let chat = storage.join("GitHub.copilot-chat");
    // This chat's own files first, then its workspace siblings (same folder by construction).
    let ordered = |dir: &str, own: String| {
        let dir = chat.join(dir);
        let first = dir.join(&own);
        let others = fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(move |path| path.file_name().is_none_or(|name| name != own.as_str()));
        std::iter::once(first).chain(others).take(MAX_LOGS)
    };
    let cwd = session.cwd.to_str().filter(|cwd| !cwd.is_empty());
    let target = cwd
        .and_then(&mut matches)
        .or_else(|| {
            ordered("debug-logs", session.id.clone())
                .flat_map(|dir| logged_folders(&dir.join("main.jsonl")))
                .find_map(|folder| matches(&folder))
        })
        .or_else(|| {
            // Older chats lack the prompt; tool calls still mention files inside the folder.
            ordered("transcripts", format!("{}.jsonl", session.id))
                .flat_map(|file| mentioned_folders(&file))
                .find_map(|folder| matches(&folder))
        })?;
    let scheme = match context.editor {
        vscode::Editor::Code => "vscode",
        vscode::Editor::Insiders => "vscode-insiders",
    };
    Some(format!(
        "{scheme}://vscode-remote/ssh-remote+{target}?windowId=_blank&session={}",
        percent_encode_component(vscode_open::chat_resource(&session.id).as_bytes()),
    ))
}

/// Remote-SSH authorities usually match this server's full or short host name.
fn hosts() -> Vec<String> {
    let name = fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_default();
    let name = name.trim();
    let mut hosts = Vec::new();
    for host in [name, name.split('.').next().unwrap_or_default()] {
        if !host.is_empty()
            && crate::valid_bytes(host.as_bytes(), |b| {
                b.is_ascii_alphanumeric() | matches!(b, b'-' | b'.')
            })
            && !hosts.iter().any(|known| known == host)
        {
            hosts.push(host.to_owned());
        }
    }
    hosts
}

fn read_prefix(path: &Path) -> String {
    let mut bytes = Vec::new();
    let _ = fs::File::open(path).and_then(|file| file.take(SCAN_BYTES).read_to_end(&mut bytes));
    String::from_utf8_lossy(&bytes).into_owned()
}

// Decode quoted strings, including JSON arguments embedded inside other string values.
fn strings(text: &str, depth: u8, visit: &mut impl FnMut(&str)) {
    if depth >= MAX_NESTING {
        return;
    }
    for line in text.lines() {
        let mut rest = line;
        while let Some(index) = rest.find('"') {
            let input = &rest[index..];
            let mut values =
                serde_json::Deserializer::from_str(input).into_iter::<BorrowedStr<'_>>();
            // The bounded prefix can end inside a large string; do not rescan its escapes.
            let Some(Ok(value)) = values.next() else {
                break;
            };
            visit(&value);
            strings(&value, depth + 1, visit);
            rest = &input[values.byte_offset()..];
        }
    }
}

/// First folder of each "workspace with the following folders" prompt near the log start.
fn logged_folders(path: &Path) -> Vec<String> {
    let text = read_prefix(path);
    let mut folders: Vec<String> = Vec::new();
    strings(&text, 0, &mut |value| {
        for (index, _) in value.match_indices(MARKER) {
            let rest = &value[index + MARKER.len()..];
            let decoded;
            let rest = if rest.starts_with("\\n- ") {
                let quoted = format!("\"{rest}\"");
                let Ok(value) = serde_json::from_str::<String>(&quoted) else {
                    continue;
                };
                decoded = value;
                decoded.as_str()
            } else {
                rest
            };
            let Some(rest) = rest.strip_prefix("\n- ") else {
                continue;
            };
            let folder = rest.lines().next().unwrap_or_default().trim();
            if folder.starts_with('/') && !folders.iter().any(|f| f == folder) {
                folders.push(folder.to_owned());
            }
        }
    });
    folders
}

/// Quoted absolute paths and their ancestors, deepest first.
fn mentioned_folders(path: &Path) -> Vec<String> {
    let text = read_prefix(path);
    let mut folders = Vec::new();
    let mut seen = HashSet::new();
    strings(&text, 0, &mut |value| {
        if !value.starts_with('/') {
            return;
        }
        for ancestor in Path::new(value).ancestors() {
            let Some(folder) = ancestor.to_str() else {
                break;
            };
            if !seen.insert(folder.to_owned()) {
                break;
            }
            folders.push(folder.to_owned());
        }
    });
    folders
}

/// Encode a path like VS Code's `URI.toString()`: unreserved bytes and `/` stay literal.
fn encode_path(folder: &str) -> Option<String> {
    let path = Path::new(folder);
    if !path.is_absolute()
        || crate::has_control(folder)
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return None;
    }
    let trimmed = folder.trim_end_matches('/');
    let folder = if trimmed.is_empty() { "/" } else { trimmed };
    Some(percent_encode_path(folder.as_bytes()).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_matches_vscode_remote_storage_digest() {
        let digest = Md5::digest(
            b"vscode-remote://ssh-remote%2Bepgd035/mobileye/SW_archive/amitait/trees/app_09_26_v2/app/validation/integration_tests",
        );
        assert_eq!(
            digest.as_slice(),
            0xc00a_0e80_c920_b5ac_20d8_b6e6_04c5_57d0_u128.to_be_bytes()
        );
    }

    #[test]
    fn encodes_paths_like_vscode_uris() {
        assert_eq!(encode_path("/a b/c+d/").unwrap(), "/a%20b/c%2Bd");
        assert!(encode_path("relative").is_none());
        assert!(encode_path("/a/../b").is_none());
    }

    #[test]
    fn reads_single_and_double_escaped_workspace_prompts() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("main.jsonl");
        fs::write(
            &log,
            concat!(
                r#"{"a":"I am working in a workspace with the following folders:\\n- /work/one \\nI am"}"#,
                "\n",
                r#"{"a":"workspace with the following folders:\n- /work/two\n- /work/three"}"#,
                "\n",
                r#"{"a":"workspace with the following folders:\n- relative"}"#,
            ),
        )
        .unwrap();
        assert_eq!(logged_folders(&log), ["/work/one", "/work/two"]);
        let transcript = dir.path().join("t.jsonl");
        fs::write(
            &transcript,
            r#"{"args":{"filePath":"/work/app/src/a.rs","b":"/work/app/src/b.rs:12"}}"#,
        )
        .unwrap();
        assert_eq!(
            mentioned_folders(&transcript),
            [
                "/work/app/src/a.rs",
                "/work/app/src",
                "/work/app",
                "/work",
                "/",
                "/work/app/src/b.rs:12",
            ]
        );
    }
}

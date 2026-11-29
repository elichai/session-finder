//! Opens saved VS Code native chats (local and Remote-SSH) in their recorded workspace.

use crate::{
    is_uuid, percent_encode_component, percent_encode_path, vscode, vscode_remote, Session, Source,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use std::{
    io::{self, Read, Seek, SeekFrom},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Target<'a> {
    session: &'a Session,
    workspace: &'a Path,
    storage: &'a Path,
    user_data: &'a Path,
    editor: vscode::Editor,
}

impl<'a> Target<'a> {
    fn new(session: &'a Session) -> Result<Self, &'static str> {
        if session.source != Source::VsCode || !is_uuid(&session.id) {
            return Err("VS Code chat has an invalid session ID");
        }
        let context = session
            .vscode
            .as_ref()
            .ok_or("VS Code chat has no workspace metadata")?;
        if context.format == vscode::StorageFormat::Transcript {
            return Err(
                "VS Code chat has only a recovery transcript; no saved native session is available",
            );
        }
        let storage = context
            .storage
            .as_deref()
            .ok_or("VS Code chat has no recorded local workspace")?;
        if storage.components().any(|part| {
            matches!(
                part.as_os_str().to_str(),
                Some(".vscode-server" | ".vscode-server-insiders")
            )
        }) {
            return Err("Remote VS Code history cannot be opened by a local editor");
        }
        let user = storage
            .parent()
            .filter(|root| {
                root.file_name()
                    .is_some_and(|name| name == "workspaceStorage")
            })
            .and_then(Path::parent)
            .filter(|root| root.file_name().is_some_and(|name| name == "User"));
        let user_data = user
            .and_then(Path::parent)
            .ok_or("VS Code chat has an unrecognized user-data location")?;
        let workspace = context
            .target
            .as_deref()
            .ok_or("VS Code chat has no recorded workspace")?;
        for path in [workspace, user_data] {
            let text = path
                .to_str()
                .ok_or("VS Code opening requires UTF-8 paths")?;
            if !path.is_absolute() || text.chars().any(char::is_control) {
                return Err("VS Code opening requires absolute paths without control characters");
            }
        }
        Ok(Self {
            session,
            workspace,
            storage,
            user_data,
            editor: context.editor,
        })
    }

    fn cli(&self) -> Command {
        let mut command = Command::new(self.editor.command());
        command.arg("--user-data-dir").arg(self.user_data);
        command
    }

    fn url(&self, new_window: bool) -> String {
        let scheme = match self.editor {
            vscode::Editor::Code => "vscode",
            vscode::Editor::Insiders => "vscode-insiders",
        };
        let query = if new_window {
            "windowId=_blank&session="
        } else {
            "session="
        };
        format!(
            "{scheme}://file{}?{query}{}",
            percent_encode_path(self.workspace.to_str().unwrap().as_bytes()),
            percent_encode_component(chat_resource(&self.session.id).as_bytes()),
        )
    }

    fn command(&self, new_window: bool) -> Command {
        let mut command = self.cli();
        command.arg("--open-url").arg(self.url(new_window));
        command
    }

    fn check_saved(&self) -> io::Result<()> {
        if !self.workspace.is_dir()
            && !(self
                .workspace
                .extension()
                .is_some_and(|ext| ext == "code-workspace")
                && self.workspace.is_file())
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "recorded VS Code workspace is missing",
            ));
        }
        if ![".jsonl", ".json"].iter().any(|suffix| {
            self.storage
                .join("chatSessions")
                .join(format!("{}{suffix}", self.session.id))
                .is_file()
        }) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "saved VS Code chat is no longer available",
            ));
        }
        Ok(())
    }

    fn ready(&self, deadline: Instant) -> io::Result<bool> {
        let mut command = self.cli();
        command.arg("--status");
        let output = run(
            command,
            deadline.min(Instant::now() + Duration::from_secs(5)),
        )?;
        let text = String::from_utf8_lossy(&output);
        // Code exits successfully even when no instance is running.
        Ok(text.lines().any(|line| line.starts_with("Version:"))
            && text.lines().any(|line| line.starts_with("Process Argv:")))
    }
}

/// `vscode-chat-session://local/<base64url id>`.
pub(crate) fn chat_resource(id: &str) -> String {
    format!("vscode-chat-session://local/{}", URL_SAFE_NO_PAD.encode(id))
}

/// Remote-SSH terminals set `$BROWSER` to a helper that opens URLs on the client machine.
fn remote_command(url: &str) -> Command {
    let mut command =
        Command::new(std::env::var_os("BROWSER").unwrap_or_else(|| "xdg-open".into()));
    command.arg(url);
    command
}

pub fn command(session: &Session, new_window: bool) -> Result<Command, &'static str> {
    match Target::new(session) {
        Ok(target) => Ok(target.command(new_window)),
        Err(error) => vscode_remote::url(session)
            .map(|url| remote_command(&url))
            .ok_or(error),
    }
}

pub fn open(session: &Session) -> Result<(), Box<dyn std::error::Error>> {
    let target = match Target::new(session) {
        Ok(target) => target,
        Err(error) => {
            let url = vscode_remote::url(session).ok_or(error)?;
            if std::env::var_os("BROWSER").is_none() {
                println!("Open this URL on the computer running VS Code:\n{url}");
                return Ok(());
            }
            run(
                remote_command(&url),
                Instant::now() + Duration::from_secs(30),
            )?;
            return Ok(());
        }
    };
    target.check_saved()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let running = target.ready(deadline)?;
    if !running {
        let mut launch = target.cli();
        launch.arg("--new-window").arg(target.workspace);
        run(launch, deadline)?;
        while !target.ready(deadline)? {
            if Instant::now() >= deadline {
                return Err("VS Code did not become ready to open the chat".into());
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    target.check_saved()?;
    // Initial protocol URLs lose `session`; only send it after the runtime handler is ready.
    // A cold launch already opened the target, so reuse it instead of creating a duplicate.
    run(target.command(running), deadline)?;
    Ok(())
}

fn run(mut command: Command, deadline: Instant) -> io::Result<Vec<u8>> {
    // An unlinked regular file avoids pipe backpressure and EOF waits on inherited stdout.
    let mut capture = tempfile::tempfile()?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(capture.try_clone()?)
        .stderr(Stdio::null())
        .spawn()?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return Err(io::Error::other(format!(
                        "VS Code command failed: {status}"
                    )));
                }
                capture.seek(SeekFrom::Start(0))?;
                let mut output = Vec::new();
                capture.take(1024 * 1024).read_to_end(&mut output)?;
                return Ok(output);
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            result => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(result.err().unwrap_or_else(|| {
                    io::Error::new(io::ErrorKind::TimedOut, "VS Code command timed out")
                }));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn reads_output_larger_than_a_pipe_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large");
        fs::write(
            &path,
            "/bin/dd if=/dev/zero bs=1024 count=512 2>/dev/null\n",
        )
        .unwrap();
        let mut command = Command::new("/bin/sh");
        command.arg(&path);
        let output = run(command, Instant::now() + Duration::from_secs(2)).unwrap();
        assert_eq!(output.len(), 512 * 1024);
    }

    #[test]
    fn does_not_wait_for_descendants_to_close_stdout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("descendant");
        fs::write(&path, "/bin/sleep 2 &\nprintf 'ready'\n").unwrap();
        let mut command = Command::new("/bin/sh");
        command.arg(&path);
        let start = Instant::now();
        let output = run(command, start + Duration::from_millis(200)).unwrap();
        assert_eq!(output, b"ready");
        assert!(start.elapsed() < Duration::from_millis(800));
    }
}

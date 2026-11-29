use crate::{opencode, Session};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

const LIMIT: usize = 16_384;
const SETUP: &str = "OpenCode desktop helper is unavailable. Run `session-finder --install-opencode-helper`, then restart OpenCode once.";

fn base(variable: &str, fallback: &str) -> io::Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is unset"))?;
    let path = std::env::var_os(variable)
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from(home).join(fallback), PathBuf::from);
    if !path.is_absolute() {
        return Err(io::Error::other("OpenCode helper paths must be absolute"));
    }
    Ok(path)
}

pub fn install() -> io::Result<PathBuf> {
    let directory =
        base("XDG_CONFIG_HOME", ".config")?.join("opencode/plugins/session-finder-opencode");
    let files = [
        (
            "package.json",
            include_bytes!("../opencode-plugin/package.json").as_slice(),
        ),
        (
            "gui-experimental.cjs",
            include_bytes!("../opencode-plugin/gui-experimental.cjs").as_slice(),
        ),
    ];
    for (name, content) in files {
        let target = directory.join(name);
        match fs::symlink_metadata(&target) {
            Ok(metadata) if metadata.file_type().is_file() && fs::read(&target)? == content => (),
            Ok(_) => return Err(io::Error::other("Installed OpenCode helper differs; preserve or move your existing helper before installing this version")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)?;
    for (name, content) in files {
        let target = directory.join(name);
        if !target.exists() {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(target)?;
            file.write_all(content)?;
        }
    }
    Ok(directory)
}

#[derive(Serialize)]
struct Request<'a> {
    version: u8,
    id: &'a str,
    cwd: &'a Path,
}

#[derive(Deserialize)]
struct Reply {
    ok: bool,
    id: Option<String>,
    cwd: Option<PathBuf>,
    error: Option<String>,
}

fn connect(path: &Path) -> io::Result<UnixStream> {
    let directory = fs::symlink_metadata(path)?;
    let home =
        fs::metadata(std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is unset"))?)?;
    if !directory.is_dir()
        || directory.uid() != home.uid()
        || directory.permissions().mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "OpenCode helper socket must be private and owned by this user",
        ));
    }
    let mut selected = None;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("desktop-") || !name.ends_with(".sock") {
            continue;
        }
        let metadata = fs::symlink_metadata(entry.path())?;
        // The private directory guards access while Node tightens a newly bound socket's mode.
        if !metadata.file_type().is_socket() || metadata.uid() != home.uid() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "OpenCode helper socket must be private and owned by this user",
            ));
        }
        match UnixStream::connect(entry.path()) {
            Ok(stream) if selected.is_none() => selected = Some(stream),
            Ok(_) => return Err(io::Error::other("Multiple OpenCode desktop helpers are running; close the extra desktop instance before opening a session")),
            Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => (),
            Err(error) => return Err(error),
        }
    }
    selected.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, SETUP))
}

pub fn open(session: &Session) -> Result<(), Box<dyn std::error::Error>> {
    if !opencode::is_session_id(&session.id)
        || !session.cwd.is_absolute()
        || session
            .cwd
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .any(|byte| byte.is_ascii_control())
    {
        return Err("Invalid OpenCode session ID or workspace".into());
    }
    let mut request = serde_json::to_vec(&Request {
        version: 1,
        id: &session.id,
        cwd: &session.cwd,
    })?;
    request.push(b'\n');
    if request.len() > LIMIT {
        return Err("OpenCode opening request is too large".into());
    }
    let path = base("XDG_CACHE_HOME", ".cache")?.join("session-finder/opencode");
    if path.as_os_str().as_encoded_bytes().len() + 31 > 103 {
        return Err("OpenCode helper socket path is too long".into());
    }
    let mut stream = match connect(&path) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            // The helper host is deliberately ignored by OpenCode's project/new-draft link handler.
            let status = Command::new(if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            })
            .arg("opencode://session-finder")
            .status()
            .map_err(|error| {
                io::Error::new(error.kind(), [SETUP, " ", &error.to_string()].concat())
            })?;
            if !status.success() {
                return Err(SETUP.into());
            }
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                match connect(&path) {
                    Ok(stream) => break stream,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                        ) && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(100))
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                        ) =>
                    {
                        return Err(SETUP.into())
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Err(error) => return Err(error.into()),
    };
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .map_err(|error| {
            io::Error::other(["OpenCode write timeout: ", &error.to_string()].concat())
        })?;
    // Configure timeouts before the helper can reply and close its end (Darwin rejects late socket options).
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    stream.write_all(&request).map_err(|error| {
        io::Error::other(["OpenCode request write: ", &error.to_string()].concat())
    })?;
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut response = Vec::new();
    loop {
        if Instant::now() >= deadline {
            return Err("OpenCode did not confirm the selected session in time".into());
        }
        let mut bytes = [0; 512];
        let count = match stream.read(&mut bytes) {
            Ok(0) => {
                return Err("OpenCode helper disconnected before confirming the session".into())
            }
            Ok(count) => count,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue
            }
            Err(error) => return Err(error.into()),
        };
        let end = bytes[..count].iter().position(|byte| *byte == b'\n');
        response.extend_from_slice(&bytes[..end.unwrap_or(count)]);
        if response.len() > LIMIT {
            return Err("OpenCode helper reply is too large".into());
        }
        if end.is_some() {
            break;
        }
    }
    let reply: Reply = serde_json::from_slice(&response)?;
    if !reply.ok {
        return Err(reply
            .error
            .unwrap_or_else(|| "OpenCode could not open the selected session".into())
            .into());
    }
    if reply.id.as_deref() != Some(&session.id) || reply.cwd.as_deref() != Some(&session.cwd) {
        return Err("OpenCode confirmed a different session or workspace".into());
    }
    Ok(())
}

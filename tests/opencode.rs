use rusqlite::Connection;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Output},
};

const ID: &str = "ses_0123456789abcdefghijkl";

struct Fixture {
    root: PathBuf,
    db: PathBuf,
    cwd: PathBuf,
    writer: Connection,
}

impl Fixture {
    fn new(label: &str) -> Self {
        // macOS's default temporary directory leaves too little room for a Unix socket.
        let root = PathBuf::from("/tmp").join(format!(
            "sf-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = root.join("data ' store/opencode.db");
        let cwd = root.join("work O'Brien; echo bad");
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(root.join("bin")).unwrap();
        let writer = Connection::open(&db).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
            CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT NOT NULL, title TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER, revert TEXT);
            CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, time_updated INTEGER, data TEXT);
            CREATE TABLE session_part (message_id TEXT, session_id TEXT, ordinal INTEGER, type TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);").unwrap();
        writer.execute("INSERT INTO session_v2 VALUES (?1,NULL,?2,'Useful session title',1000,9000,NULL,NULL)", (ID, cwd.to_str().unwrap())).unwrap();
        for (id, kind, seq, data) in [
            ("msg_later", "user", 2, r#"{"text":"second human request"}"#),
            ("msg_first", "user", 1, r#"{"text":"find the café bug"}"#),
            (
                "msg_auto",
                "synthetic",
                3,
                r#"{"text":"hidden synthetic prompt"}"#,
            ),
            ("msg_assistant", "assistant", 4, r#"{"content":[]}"#),
        ] {
            writer
                .execute(
                    "INSERT INTO session_message VALUES (?1,?2,?3,?4,1000,2000,?5)",
                    (id, ID, kind, seq, data),
                )
                .unwrap();
        }
        for (ordinal, kind, data) in [
            (
                0,
                "reasoning",
                r#"{"type":"reasoning","text":"hidden reasoning"}"#,
            ),
            (
                1,
                "text",
                r#"{"type":"text","text":"answer with a \"quote\""}"#,
            ),
            (2, "tool", r#"{"type":"tool","text":"hidden tool output"}"#),
        ] {
            writer
                .execute(
                    "INSERT INTO session_part VALUES ('msg_assistant',?1,?2,?3,1000,2000,?4)",
                    (ID, ordinal, kind, data),
                )
                .unwrap();
        }
        let executable = root.join("bin/opencode");
        fs::write(
            &executable,
            "#!/bin/sh\nprintf '%s\\n' \"$PWD\" \"$OPENCODE_DB\" \"$@\" > \"$RESUME_LOG\"\n",
        )
        .unwrap();
        fs::set_permissions(executable, fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            root,
            db,
            cwd,
            writer,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_session-finder"));
        command
            .env_clear()
            .env("HOME", &self.root)
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("PATH", self.root.join("bin"))
            .env("SESSION_FINDER_CACHE", self.root.join("index.json"))
            .env("SESSION_FINDER_OPENCODE_DB", &self.db)
            .env("RESUME_LOG", self.root.join("resume-log"));
        for name in [
            "CLAUDE_ROOT",
            "CODEX_ROOT",
            "CODEX_ARCHIVE_ROOT",
            "COPILOT_ROOT",
            "VSCODE_ROOT",
            "CURSOR_DB",
        ] {
            command.env(format!("SESSION_FINDER_{name}"), self.root.join("missing"));
        }
        command
    }

    fn run(&self, args: &[&str]) -> String {
        success(self.command().args(args).output().unwrap())
    }
}

#[test]
fn desktop_open_waits_for_the_exact_session_and_reports_helper_errors() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    let fixture = Fixture::new("desktop");
    let directory = fixture.root.join("cache/session-finder/opencode");
    fs::create_dir_all(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    let socket = directory.join("desktop-test.sock");
    let stale = UnixListener::bind(directory.join("desktop-stale.sock")).unwrap();
    fs::set_permissions(
        directory.join("desktop-stale.sock"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    drop(stale);
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    // Node can publish the socket before its listen callback tightens its mode.
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o755)).unwrap();
    for (response, works) in [
        (
            serde_json::json!({"ok":true,"id":ID,"cwd":fixture.cwd}),
            true,
        ),
        (
            serde_json::json!({"ok":false,"error":"Desktop has a different workspace"}),
            false,
        ),
        (
            serde_json::json!({"ok":true,"id":"ses_other","cwd":fixture.cwd}),
            false,
        ),
    ] {
        std::thread::scope(|scope| {
            let server = scope.spawn(|| {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                let stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                && std::time::Instant::now() < deadline =>
                        {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        Err(error) => panic!("desktop helper did not receive a request: {error}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(
                    request,
                    serde_json::json!({"version":1,"id":ID,"cwd":fixture.cwd})
                );
                writeln!(stream.get_mut(), "{response}").unwrap();
            });
            let output = fixture.command().args(["--open", ID]).output().unwrap();
            // Report a missing implementation before waiting on the listener.
            if !works || output.status.success() {
                server.join().unwrap();
            } else {
                panic!("{}", String::from_utf8_lossy(&output.stderr));
            }
            assert_eq!(
                output.status.success(),
                works,
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            if works {
                assert!(String::from_utf8_lossy(&output.stdout).contains(ID));
            }
        });
    }
    let other_path = directory.join("desktop-other.sock");
    let other = UnixListener::bind(&other_path).unwrap();
    fs::set_permissions(&other_path, fs::Permissions::from_mode(0o600)).unwrap();
    let ambiguous = fixture.command().args(["--open", ID]).output().unwrap();
    assert!(!ambiguous.status.success());
    assert!(
        String::from_utf8_lossy(&ambiguous.stderr).contains("Multiple OpenCode desktop helpers")
    );
    use std::io::Read;
    for listener in [&listener, &other] {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_nonblocking(true).unwrap();
        let mut request = Vec::new();
        stream.read_to_end(&mut request).unwrap();
        assert!(
            request.is_empty(),
            "ambiguous helpers must receive no open request"
        );
    }
}

#[test]
fn desktop_cold_open_launches_the_native_handler_then_waits_for_its_helper() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::time::{Duration, Instant};
    let fixture = Fixture::new("cold");
    let launcher = fixture.root.join("bin").join(if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    });
    fs::write(
        &launcher,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$LAUNCH_LOG\"\n",
    )
    .unwrap();
    fs::set_permissions(launcher, fs::Permissions::from_mode(0o755)).unwrap();
    let log = fixture.root.join("launch-log");
    std::thread::scope(|scope| {
        let server = scope.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !log.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(
                fs::read_to_string(&log).unwrap(),
                "opencode://session-finder\n"
            );
            let directory = fixture.root.join("cache/session-finder/opencode");
            fs::create_dir_all(&directory).unwrap();
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
            let socket = directory.join("desktop-cold.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            listener.set_nonblocking(true).unwrap();
            fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(10))
                    }
                    Err(error) => panic!("cold desktop helper: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&line).unwrap(),
                serde_json::json!({"version":1,"id":ID,"cwd":fixture.cwd})
            );
            writeln!(
                reader.get_mut(),
                "{}",
                serde_json::json!({"ok":true,"id":ID,"cwd":fixture.cwd})
            )
            .unwrap();
        });
        let opened = fixture
            .command()
            .env("LAUNCH_LOG", &log)
            .args(["--open", ID])
            .output()
            .unwrap();
        server.join().unwrap();
        assert!(success(opened).contains(ID));
    });
}

#[test]
fn desktop_helper_installs_without_changing_config_or_overwriting_manual_edits() {
    let fixture = Fixture::new("install-helper");
    let config = fixture.root.join("config");
    fs::create_dir_all(config.join("opencode")).unwrap();
    let settings = config.join("opencode/opencode.jsonc");
    fs::write(&settings, "{ /* keep comments */ }").unwrap();
    let install = || {
        fixture
            .command()
            .env("XDG_CONFIG_HOME", &config)
            .arg("--install-opencode-helper")
            .output()
            .unwrap()
    };
    success(install());
    let bundle = config.join("opencode/plugins/session-finder-opencode/gui-experimental.cjs");
    assert!(fs::read_to_string(&bundle).unwrap().contains("setup"));
    assert_eq!(
        fs::read_to_string(&settings).unwrap(),
        "{ /* keep comments */ }"
    );
    success(install());
    fs::write(&bundle, "// manual edit").unwrap();
    assert!(!install().status.success());
    assert_eq!(fs::read_to_string(bundle).unwrap(), "// manual edit");
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn opencode_search_resume_and_live_wal_updates_work_without_the_cli_installed() {
    let fixture = Fixture::new("history");
    let listed = fixture.run(&["--list"]);
    assert_eq!(
        listed,
        format!(
            "9\tOpenCode\t{ID}\t{}\tfind the café bug\n",
            fixture.cwd.display()
        )
    );
    let rows = fixture.run(&["--picker-rows"]);
    assert!(rows.starts_with(&format!("OpenCode:{ID}\t")));
    assert!(rows.contains(
        "find the café bug\nsecond human request"
            .replace('\n', " ")
            .as_str()
    ));
    assert!(rows.contains("Useful session title"));
    assert!(rows.contains("answer with a \"quote\""));
    assert!(!rows.contains("hidden"));

    let printed = fixture.run(&["--print", &format!("OpenCode:{ID}")]);
    assert!(printed.contains("opencode --standalone --session 'ses_0123456789abcdefghijkl'"));
    let environment = fixture.command();
    let mut shell = Command::new("/bin/sh");
    shell.env_clear();
    for (key, value) in environment.get_envs() {
        shell.env(key, value.unwrap());
    }
    success(shell.args(["-c", &printed]).output().unwrap());
    assert_eq!(
        fs::read_to_string(fixture.root.join("resume-log")).unwrap(),
        format!(
            "{}\n{}\n--standalone\n--session\n{ID}\n",
            fixture.cwd.display(),
            fixture.db.display()
        )
    );
    let opened = fixture.command().args(["--open", ID]).output().unwrap();
    assert!(!opened.status.success());
    assert!(String::from_utf8_lossy(&opened.stderr).contains("OpenCode"));

    fixture
        .writer
        .execute(
            "UPDATE session_message SET data=?1 WHERE id='msg_first'",
            [r#"{"text":"changed user request"}"#],
        )
        .unwrap();
    fixture
        .writer
        .execute(
            "UPDATE session_v2 SET time_updated=17000,time_archived=16000",
            [],
        )
        .unwrap();
    let updated = fixture.run(&["--picker-rows"]);
    assert!(updated.contains("changed user request"));
    assert!(!updated.contains("find the café bug"));
    assert!(updated.contains("OpenCode*"));
    assert!(fixture.run(&["--list"]).starts_with("17\tOpenCode*"));
    fixture
        .writer
        .execute_batch("DELETE FROM session_v2")
        .unwrap();
    assert!(fixture.run(&["--list"]).is_empty());
}

#[test]
fn opencode_database_path_overrides_and_xdg_defaults_select_the_same_store() {
    let fixture = Fixture::new("paths");
    for mode in ["default", "xdg", "relative", "absolute", "override"] {
        let data = if mode == "default" {
            fixture.root.join(".local/share")
        } else {
            fixture.root.join("xdg")
        };
        let db = if mode == "absolute" || mode == "override" {
            fixture.db.clone()
        } else {
            data.join("opencode").join(if mode == "relative" {
                "channel.db"
            } else {
                "opencode.db"
            })
        };
        if db != fixture.db {
            fs::create_dir_all(db.parent().unwrap()).unwrap();
            fixture
                .writer
                .execute("VACUUM INTO ?1", [db.to_str().unwrap()])
                .unwrap();
        }
        let mut command = fixture.command();
        command
            .env_remove("SESSION_FINDER_OPENCODE_DB")
            .env("XDG_DATA_HOME", &data);
        match mode {
            "default" => {
                command.env_remove("XDG_DATA_HOME");
            }
            "relative" => {
                command.env("OPENCODE_DB", "channel.db");
            }
            "absolute" => {
                command.env("OPENCODE_DB", &db);
            }
            "override" => {
                command
                    .env("OPENCODE_DB", "wrong.db")
                    .env("SESSION_FINDER_OPENCODE_DB", &db);
            }
            _ => (),
        }
        let output = success(command.args(["--print", ID]).output().unwrap());
        assert!(
            output.contains(&db.to_string_lossy().replace('\'', "'\\''")),
            "{mode}: {output}"
        );
    }
}

#[test]
fn corrupt_opencode_database_does_not_hide_other_providers_or_create_missing_files() {
    let fixture = Fixture::new("errors");
    let claude = fixture.root.join("claude");
    fs::create_dir_all(&claude).unwrap();
    fs::write(claude.join("123e4567-e89b-12d3-a456-426614174000.jsonl"), r#"{"type":"user","sessionId":"123e4567-e89b-12d3-a456-426614174000","cwd":"/work","message":{"content":"Claude request"}}"#).unwrap();
    let corrupt = fixture.root.join("corrupt.db");
    fs::write(&corrupt, "not sqlite").unwrap();
    let output = fixture
        .command()
        .env("SESSION_FINDER_CLAUDE_ROOT", &claude)
        .env("SESSION_FINDER_OPENCODE_DB", &corrupt)
        .args(["--list"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&output.stderr).contains("Could not read OpenCode history"));
    assert!(success(output).contains("Claude request"));
    let missing = fixture.root.join("missing.db");
    assert!(fixture
        .command()
        .env("SESSION_FINDER_OPENCODE_DB", &missing)
        .args(["--list"])
        .output()
        .unwrap()
        .status
        .success());
    assert!(!missing.exists());
}

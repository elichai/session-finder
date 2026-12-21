use rusqlite::Connection;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_session-finder");
const ID: &str = "11111111-2222-4333-8444-555555555555";
const LEGACY: &[u8] = br#"{"version":6,"entries":{
"/work/a.jsonl":{"modified_ns":1,"len":42,"session":null}
}}"#;

fn command(home: &Path) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.env_clear().env("HOME", home);
    cmd
}

fn run(cmd: &mut Command) -> Output {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn index(home: &Path) -> PathBuf {
    home.join(".cache/session-finder/index.sqlite3")
}

fn rollout(home: &Path, name: &str, day: u8, prompt: &str) -> PathBuf {
    let folder = home.join(".codex/sessions");
    fs::create_dir_all(&folder).unwrap();
    let path = folder.join(format!("rollout-{name}.jsonl"));
    let meta = serde_json::json!({"type":"session_meta","payload":{"id":ID,"cwd":"/work"}});
    let msg = |role, kind, text| {
        serde_json::json!({
            "type":"response_item","timestamp":format!("2026-01-{day:02}T12:00:00Z"),
            "payload":{"type":"message","role":role,"content":[{"type":kind,"text":text}]}
        })
    };
    let user = msg("user", "input_text", prompt);
    let assistant = msg(
        "assistant",
        "output_text",
        "a private answer with β and \"quotes\"",
    );
    fs::write(&path, format!("{meta}\n{user}\n{assistant}\n")).unwrap();
    path
}

#[test]
fn replacement_is_private_and_only_removes_the_previous_default_after_success() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let path = index(home);
    let old = path.with_file_name("index.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&old, LEGACY).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(!command(home)
        .arg("--list")
        .output()
        .unwrap()
        .status
        .success());
    assert_eq!(fs::read(&old).unwrap(), LEGACY);
    fs::remove_dir(&path).unwrap();
    let custom = home.join("cache");
    fs::write(&custom, LEGACY).unwrap();
    run(command(home)
        .env("SESSION_FINDER_CACHE", &custom)
        .arg("--list"));
    assert!(old.exists());
    assert!(fs::read(custom).unwrap().starts_with(b"SQLite format 3"));
    run(command(home).arg("--list"));
    assert!(!old.exists());
    assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
}

#[test]
fn unknown_files_survive_custom_rebuild_and_default_cleanup() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let path = index(home);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let old = path.with_file_name("index.json");
    for contents in [
        "personal notes",
        "[6,{}]",
        r#"{"version":6,"entries":{"other":42}}"#,
        r#"{"version":6,"entries":{},"extra":"notes"}"#,
        r#"{"version":6,"entries":{}"#,
        r#"{"version":99,"entries":{}}"#,
    ] {
        fs::write(&old, contents).unwrap();
        for args in [&["--list"][..], &["--rebuild", "--list"]] {
            let result = command(home)
                .env("SESSION_FINDER_CACHE", &old)
                .args(args)
                .output()
                .unwrap();
            assert!(!result.status.success());
            assert_eq!(fs::read_to_string(&old).unwrap(), contents);
        }
        run(command(home).args(["--rebuild", "--list"]));
        assert_eq!(fs::read_to_string(&old).unwrap(), contents);
    }
}

#[test]
fn overlapping_codex_roots_keep_the_active_copy_on_cold_and_warm_loads() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let file = rollout(home, "overlap", 1, "first");
    let root = file.parent().unwrap();
    let list = || {
        run(command(home)
            .env("SESSION_FINDER_CODEX_ARCHIVE_ROOT", root)
            .arg("--list"))
    };
    let cold = list();
    assert!(String::from_utf8_lossy(&cold.stdout).contains("\tCodex\t"));
    let warm = list();
    assert_eq!(warm.stdout, cold.stdout);
    assert!(warm.stderr.is_empty());
    rollout(home, "overlap", 2, "changed");
    assert!(String::from_utf8_lossy(&list().stdout).contains("changed"));
    let archived = run(command(home)
        .env("SESSION_FINDER_CODEX_ROOT", home.join("missing"))
        .env("SESSION_FINDER_CODEX_ARCHIVE_ROOT", root)
        .arg("--list"));
    assert!(String::from_utf8_lossy(&archived.stdout).contains("\tCodex*\t"));
    assert!(String::from_utf8_lossy(&list().stdout).contains("\tCodex\t"));
}

#[test]
fn metadata_commands_skip_messages_and_rebuild_repairs_missing_bodies() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    rollout(home, "one", 1, "first\nsecond");
    rollout(home, "two", 2, "resumed");
    let cold = run(command(home).arg("--picker-rows"));
    assert_eq!(cold.stdout, run(command(home).arg("--picker-rows")).stdout);
    let text = String::from_utf8_lossy(&cold.stdout);
    assert!(
        text.contains("first second")
            && text.contains("resumed")
            && text.contains("private answer")
    );
    assert_eq!(text.lines().count(), 1);
    let path = index(home);
    assert_eq!(
        path.parent().unwrap().metadata().unwrap().mode() & 0o777,
        0o700
    );
    let db = Connection::open(path).unwrap();
    let count: i64 = db
        .query_row(
            "SELECT count(*) FROM entries WHERE instr(metadata,'private answer')>0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
    db.execute("DELETE FROM messages", []).unwrap();
    drop(db);
    run(command(home).arg("--list"));
    run(command(home).args(["--print", ID]));
    let broken = command(home).arg("--picker-rows").output().unwrap();
    assert!(!broken.status.success());
    assert!(String::from_utf8_lossy(&broken.stderr).contains("--rebuild"));
    run(command(home).args(["--rebuild", "--list"]));
    assert_eq!(run(command(home).arg("--picker-rows")).stdout, cold.stdout);
}

#[test]
fn an_update_rolls_back_on_error_and_leaves_unchanged_rows_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let old = rollout(home, "one", 1, "before");
    rollout(home, "two", 2, "unchanged");
    run(command(home).arg("--list"));
    let db = Connection::open(index(home)).unwrap();
    db.execute_batch("CREATE TRIGGER reject_write BEFORE INSERT ON messages BEGIN SELECT RAISE(ABORT,'write failed'); END;").unwrap();
    rollout(home, "one", 1, "a changed prompt");
    let failure = command(home).arg("--list").output().unwrap();
    assert!(!failure.status.success());
    assert!(String::from_utf8_lossy(&failure.stderr).contains("write failed"));
    let prior: String = db
        .query_row(
            "SELECT prompt FROM entries JOIN messages USING(id) WHERE path=?1",
            [old.as_os_str().as_bytes()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(prior.trim(), "before");
    db.execute_batch(
        "DROP TRIGGER reject_write;
        CREATE TRIGGER preserve BEFORE DELETE ON entries WHEN CAST(old.path AS TEXT) LIKE '%rollout-two.jsonl'
        BEGIN SELECT RAISE(ABORT,'touched unchanged row'); END;",
    )
    .unwrap();
    let after = run(command(home).arg("--picker-rows"));
    assert!(String::from_utf8_lossy(&after.stdout).contains("a changed prompt"));
    fs::remove_file(old).unwrap();
    run(command(home).arg("--list"));
    let count: i64 = db
        .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn bad_metadata_and_unknown_versions_rebuild_but_unrelated_databases_are_protected() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    rollout(home, "one", 1, "hello");
    let first = run(command(home).arg("--list"));
    let path = index(home);
    for sql in [
        "UPDATE entries SET metadata=X'FF'",
        "PRAGMA user_version=1",
        "UPDATE entries SET path=CAST(path AS TEXT)",
        "PRAGMA user_version=99",
        "DROP TABLE messages",
        "ALTER TABLE entries RENAME COLUMN metadata TO old_metadata",
        "ALTER TABLE messages RENAME COLUMN answer TO old_answer",
        "ALTER TABLE entries ADD COLUMN required TEXT NOT NULL DEFAULT 'x'",
    ] {
        Connection::open(&path).unwrap().execute_batch(sql).unwrap();
        let output = run(command(home).arg("--list"));
        assert_eq!(output.stdout, first.stdout);
        assert!(String::from_utf8_lossy(&output.stderr).contains("Indexing local history"));
    }
    let other = home.join("other.sqlite3");
    let db = Connection::open(&other).unwrap();
    db.execute_batch("CREATE TABLE important(data); INSERT INTO important VALUES(1)")
        .unwrap();
    let result = command(home)
        .env("SESSION_FINDER_CACHE", &other)
        .args(["--rebuild", "--list"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("unrelated"));
    assert!(other.exists());
    assert_eq!(
        Connection::open(other)
            .unwrap()
            .query_row("SELECT data FROM important", [], |r| r.get::<_, i32>(0))
            .unwrap(),
        1
    );
}

#[test]
fn concurrent_refreshes_and_rebuilds_return_the_same_sessions() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    rollout(home, "one", 1, "original");
    run(command(home).arg("--list"));
    rollout(home, "one", 1, "updated prompt");
    std::thread::scope(|scope| {
        for i in 0..8 {
            scope.spawn(move || {
                let mut cmd = command(home);
                if i % 3 == 0 {
                    cmd.args(["--rebuild", "--list"]);
                } else {
                    cmd.arg("--picker-rows");
                }
                let out = run(&mut cmd);
                assert!(String::from_utf8_lossy(&out.stdout).contains("updated prompt"));
            });
        }
    });
    assert!(run(command(home).arg("--list")).stderr.is_empty());
}

#[test]
fn a_picker_releases_its_snapshot_before_waiting_for_selection() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let log = rollout(home, "one", 1, "hello");
    run(command(home).arg("--list"));
    // Simulate Ctrl-R in fzf after consuming the initial rows.
    let fzf = home.join("fzf");
    fs::write(
        &fzf,
        r#"#!/bin/sh
set -e
/bin/cat >/dev/null
printf '\n' >> "$LOG"
"$BIN" --picker-rows >/dev/null
exit 130
"#,
    )
    .unwrap();
    fs::set_permissions(&fzf, fs::Permissions::from_mode(0o700)).unwrap();
    run(command(home)
        .env("PATH", home)
        .env("LOG", log)
        .env("BIN", BIN));
    assert!(run(command(home).arg("--list")).stderr.is_empty());
}

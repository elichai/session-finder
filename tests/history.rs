use std::{fs, process::Command};

#[test]
fn rebuilding_and_refreshing_mixed_history_preserves_cached_sessions() {
    let home = tempfile::tempdir().unwrap();
    let claude = home.path().join(".claude/projects");
    let codex = home.path().join(".codex/archived_sessions");
    fs::create_dir_all(&claude).unwrap();
    fs::create_dir_all(&codex).unwrap();
    let id = "11111111-2222-4333-8444-555555555555";
    let archived = codex.join("rollout-one.jsonl");
    let meta = serde_json::json!({
        "type": "session_meta", "payload": {"id": id, "cwd": "/project"}
    });
    let message = serde_json::json!({
        "type": "response_item",
        "payload": {
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "archived request"}]
        }
    });
    fs::write(&archived, format!("{meta}\n{message}")).unwrap();
    let active = claude.join(format!("{id}.jsonl"));
    let write = |prompt: &str| {
        fs::write(
            &active,
            serde_json::json!({
                "type":"user", "sessionId":id, "cwd":"/project", "timestamp":"123",
                "message":{"content":prompt}
            })
            .to_string(),
        )
        .unwrap()
    };
    write("active request");
    fs::write(
        claude.join("22222222-2222-4333-8444-555555555555.jsonl"),
        "",
    )
    .unwrap();

    let list = |changed: usize| {
        let output = Command::new(env!("CARGO_BIN_EXE_session-finder"))
            .env_clear()
            .env("HOME", home.path())
            .arg("--list")
            .output()
            .unwrap();
        let err = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{err}");
        if changed == 0 {
            assert!(err.is_empty(), "{err}");
        } else {
            assert!(
                err.contains(&format!("Indexed {changed} changed session files.")),
                "{err}"
            );
        }
        String::from_utf8(output.stdout).unwrap()
    };
    let first = list(3);
    assert_eq!(first.lines().count(), 2);
    assert!(first.contains("Codex*"));
    assert!(first.contains("active request"));
    assert_eq!(list(0), first);
    write("updated prompt");
    let updated = list(1);
    assert!(updated.contains("updated prompt"));
    assert!(updated.contains("archived request"));
    fs::remove_file(archived).unwrap();
    assert_eq!(list(0).lines().count(), 1);
}

//! Product: declarative channel lifecycle without a running supervisor.
use autobuild::{board::Board, config::Config, service::Service};
use std::{fs, process::Command};

#[test]
fn service_archives_reads_and_reenables_local_channels() {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .unwrap()
            .success()
    );
    fs::create_dir(dir.path().join(".autobuild")).unwrap();
    fs::write(
        dir.path().join("autobuild.toml"),
        "[channels.feedback]\ndescription='Feedback'\nresponder='director'\n",
    )
    .unwrap();
    let svc = || Service::for_repo(dir.path().into(), "user".into(), None).unwrap();
    let s = svc();
    let msg = s.msg_post("#feedback", "hello", None, &[]).unwrap();
    let board = s.open_board().unwrap();
    let wakes = board.list_pending_wakes(Some("director")).unwrap();
    let context = board
        .cross_channel_wake_messages(
            &wakes,
            "director",
            &["general", "intake", "merges", "escalations"],
        )
        .unwrap();
    assert!(context.iter().any(|m| m.id == msg.id));
    drop(board);
    assert!(
        s.channel_list(false)
            .unwrap()
            .iter()
            .any(|c| c["id"] == "feedback" && c["responder"] == "director")
    );
    fs::write(
        dir.path().join(".autobuild/local.toml"),
        "[channels.feedback]\nenabled=false\n",
    )
    .unwrap();
    let s = svc();
    assert!(
        !s.channel_list(false)
            .unwrap()
            .iter()
            .any(|c| c["id"] == "feedback")
    );
    assert!(
        s.channel_list(true)
            .unwrap()
            .iter()
            .any(|c| c["id"] == "feedback" && c["archived"] == true)
    );
    assert!(s.msg_post("feedback", "rejected", None, &[]).is_err());
    assert!(s.msg_pin_summary("feedback", "rejected").is_err());
    assert_eq!(s.msg_read("feedback", None, None, 10).unwrap().len(), 1);
    fs::remove_file(dir.path().join(".autobuild/local.toml")).unwrap();
    fs::write(dir.path().join("autobuild.toml"), "").unwrap();
    assert!(svc().msg_post("feedback", "rejected", None, &[]).is_err());
    fs::write(
        dir.path().join(".autobuild/local.toml"),
        "[channels.feedback]\n",
    )
    .unwrap();
    let s = svc();
    s.msg_post("feedback", "mention-only", None, &[]).unwrap();
    assert_eq!(
        s.open_board()
            .unwrap()
            .list_pending_wakes(Some("director"))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(s.msg_read("feedback", None, None, 10).unwrap().len(), 2);
}

#[test]
fn pre_custom_schema_migrates_with_live_reader_and_event_triggers() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("board.db");
    {
        let mut board = Board::open_and_init(&db).unwrap();
        board
            .post_message("general", None, "user", "old", &[])
            .unwrap();
    }
    // Recreate precisely the old channels constraint while retaining the current
    // dependent schema and triggers, then migrate with a second connection open.
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch("PRAGMA writable_schema=ON; UPDATE sqlite_master SET sql=replace(sql, '''repo'', ''build'', ''custom''', '''repo'', ''build''') WHERE name='channels'; PRAGMA writable_schema=OFF; PRAGMA schema_version=999;").unwrap();
    let mut board = Board::open_and_init(&db).unwrap();
    let mut cfg = Config::default();
    cfg.channels.insert("feedback".into(), Default::default());
    board.ensure_custom_channels(&cfg.channels).unwrap();
    board
        .post_message("feedback", None, "user", "new", &[])
        .unwrap();
    board.migrate().unwrap();
    assert_eq!(
        board
            .read_recent_messages(Some("general"), None, 10)
            .unwrap()
            .len(),
        1
    );
    let violations: i64 = conn
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(violations, 0);
    let count: i64 = conn.query_row("SELECT count(*) FROM board_events WHERE source='message' AND json_extract(payload_json, '$.channel')='feedback'", [], |r| r.get(0)).unwrap();
    assert_eq!(count, 1);
}

#[test]
fn cli_lists_channels_and_doctor_rejects_invalid_channels() {
    let dir = tempfile::tempdir().unwrap();
    Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .status()
        .unwrap();
    let run = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ab"));
        for (key, _) in std::env::vars().filter(|(k, _)| k.starts_with("AB_")) {
            cmd.env_remove(key);
        }
        cmd.current_dir(dir.path()).args(args).output().unwrap()
    };
    fs::write(
        dir.path().join("autobuild.toml"),
        "[channels.feedback]\ndescription='Feedback'\n",
    )
    .unwrap();
    let output = run(&["channel", "list", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let entries: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        entries
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["id"] == "feedback" && c["description"] == "Feedback")
    );
    fs::write(
        dir.path().join("autobuild.toml"),
        "[channels.feedback]\nenabled=false\n",
    )
    .unwrap();
    let output = run(&["channel", "list", "--all", "--json"]);
    let entries: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        entries
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["id"] == "feedback" && c["archived"] == true)
    );
    fs::write(dir.path().join("autobuild.toml"), "[channels.general]\n").unwrap();
    let output = run(&["doctor", "--json"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("invalid or reserved channel"));
}

//! `ab msg read` windows: without `--since` it returns the newest `--limit` messages (ascending,
//! oldest dropped); with `--since <id>` it pages forward ascending from that id.

use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

use autobuild::board::{Board, Message};
use autobuild::config::board_db_path;
use autobuild::service::Service;

mod support;

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

struct Repo {
    _dir: TempDir,
    root: PathBuf,
}

impl Repo {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let st = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .status()
            .unwrap();
        assert!(st.success());
        let repo = Self { _dir: dir, root };
        let out = repo.ab(&["init"]);
        assert!(out.status.success(), "init: {}", stderr(&out));
        repo
    }

    fn ab(&self, args: &[&str]) -> Output {
        support::ab_command(&PathBuf::from(env!("CARGO_BIN_EXE_ab")), &self.root)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args(args)
            .output()
            .expect("run ab")
    }

    fn read_ids(&self, args: &[&str]) -> Vec<i64> {
        let mut full = vec!["--json", "msg", "read"];
        full.extend_from_slice(args);
        let out = self.ab(&full);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        v.as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_i64().unwrap())
            .collect()
    }

    /// Posts `n` messages to `channel` (interleaved with `#escalations` noise), returning their ids.
    fn seed(&self, channel: &str, n: usize) -> Vec<i64> {
        let mut board = Board::open_and_init(&board_db_path(&self.root)).unwrap();
        (0..n)
            .map(|i| {
                board
                    .post_message("escalations", None, "system", &format!("noise {i}"), &[])
                    .unwrap();
                board
                    .post_message(channel, None, "system", &format!("m{i}"), &[])
                    .unwrap()
                    .id
            })
            .collect()
    }
}

fn ids(msgs: &[Message]) -> Vec<i64> {
    msgs.iter().map(|m| m.id).collect()
}

#[test]
fn cli_msg_read_returns_newest_window_and_since_pages_forward() {
    let repo = Repo::new();
    let posted = repo.seed("merges", 60);

    // No cursor: the 10 newest, ascending.
    assert_eq!(
        repo.read_ids(&["merges", "--limit", "10"]),
        posted[50..].to_vec()
    );
    // Default limit (50) on a 60-message channel drops the oldest 10.
    assert_eq!(repo.read_ids(&["merges"]), posted[10..].to_vec());
    // Cursor: forward pagination from the 5th message, ascending.
    assert_eq!(
        repo.read_ids(&["merges", "--since", &posted[4].to_string(), "--limit", "10"]),
        posted[5..15].to_vec()
    );

    // Text output lists the newest window too, oldest first.
    let out = repo.ab(&["msg", "read", "merges", "--limit", "2"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = String::from_utf8_lossy(&out.stdout);
    let (a, b) = (text.find("m58").unwrap(), text.find("m59").unwrap());
    assert!(a < b, "{text}");
    assert!(!text.contains("m57"), "{text}");
}

#[test]
fn service_msg_read_windows_channels_and_threads() {
    let repo = Repo::new();
    let posted = repo.seed("merges", 30);
    let svc = Service::for_repo(repo.root.clone(), "user".into(), None).unwrap();

    let recent = svc.msg_read("merges", None, None, 5).unwrap();
    assert_eq!(ids(&recent), posted[25..].to_vec());
    let forward = svc.msg_read("merges", None, Some(posted[0]), 5).unwrap();
    assert_eq!(ids(&forward), posted[1..6].to_vec());

    // Thread: root + 12 replies; the newest 4 drop the root and the oldest replies.
    let mut board = Board::open_and_init(&board_db_path(&repo.root)).unwrap();
    let root = board
        .post_message("merges", None, "system", "root", &[])
        .unwrap()
        .id;
    let replies: Vec<i64> = (0..12)
        .map(|i| {
            board
                .post_message("merges", Some(root), "system", &format!("r{i}"), &[])
                .unwrap()
                .id
        })
        .collect();
    let thread = svc.msg_read("merges", Some(root), None, 4).unwrap();
    assert_eq!(ids(&thread), replies[8..].to_vec());
    let thread_forward = svc.msg_read("merges", Some(root), Some(0), 3).unwrap();
    assert_eq!(ids(&thread_forward), vec![root, replies[0], replies[1]]);
}

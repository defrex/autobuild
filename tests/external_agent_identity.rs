//! External agent identity on the Board (ADR 018): `ab msg post` attribution via `--as`,
//! `AB_ACTOR` and agent-harness auto-detection, wake routing, and CLI text markers.
//!
//! Every `ab` child starts from `support::ab_command` (all `AB_*` and harness detector variables
//! removed) and then sets exactly the variables each case needs.

use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

mod support;

fn ab_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ab"))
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
        // These tests exercise legacy Director addressing and actor permissions.
        std::fs::create_dir(root.join(".autobuild")).unwrap();
        std::fs::write(root.join(".autobuild/autobuild.toml"), "[director]").unwrap();
        let repo = Self { _dir: dir, root };
        let out = repo.ab(&[], &["init"]);
        assert!(out.status.success(), "init: {}", stderr(&out));
        repo
    }

    fn cmd(&self, env: &[(&str, &str)]) -> Command {
        let mut cmd = support::ab_command(&ab_bin(), &self.root);
        cmd.env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE");
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd
    }

    fn ab(&self, env: &[(&str, &str)], args: &[&str]) -> Output {
        self.cmd(env).args(args).output().expect("run ab")
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut full = vec!["--json"];
        full.extend_from_slice(args);
        let out = self.ab(&[], &full);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn messages(&self, channel: &str) -> Vec<Value> {
        self.json(&["msg", "read", channel, "--limit", "200"])
            .as_array()
            .cloned()
            .unwrap()
    }

    fn author_of(&self, channel: &str, body: &str) -> Option<String> {
        self.messages(channel)
            .into_iter()
            .find(|m| m["body"] == body)
            .map(|m| m["author"].as_str().unwrap().to_string())
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn post(repo: &Repo, env: &[(&str, &str)], extra: &[&str], body: &str) -> Output {
    let mut args = vec!["msg", "post", "general", body];
    args.extend_from_slice(extra);
    repo.ab(env, &args)
}

#[test]
fn harness_env_attributes_post_and_wakes_director() {
    let repo = Repo::new();
    let out = post(&repo, &[("ANTIGRAVITY_AGENT", "1")], &[], "hi from agent");
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("as external:antigravity"),
        "{}",
        stdout(&out)
    );
    assert_eq!(
        repo.author_of("general", "hi from agent").as_deref(),
        Some("external:antigravity")
    );

    let inbox = repo.json(&["inbox", "--actor", "director"]);
    let wakes = inbox["pending_wakes"].as_array().unwrap();
    assert!(
        wakes
            .iter()
            .any(|w| w["reason"] == "external_agent_message"),
        "{inbox}"
    );
    assert!(
        !wakes.iter().any(|w| w["reason"] == "user_message"),
        "{inbox}"
    );
}

#[test]
fn as_flag_overrides_detected_harness() {
    let repo = Repo::new();
    let harness = [("CLAUDECODE", "1"), ("CLAUDE_CODE_ENTRYPOINT", "sdk-cli")];
    for (flag, body, want) in [
        (None, "detected", "external:claude"),
        (Some("claude"), "named", "external:claude"),
        (Some("external:Claude"), "prefixed", "external:claude"),
        (Some("external"), "bare", "external"),
        (Some("user"), "human", "user"),
    ] {
        let extra: Vec<&str> = flag.map(|f| vec!["--as", f]).unwrap_or_default();
        let out = post(&repo, &harness, &extra, body);
        assert!(out.status.success(), "{flag:?}: {}", stderr(&out));
        assert!(
            stdout(&out).contains(&format!(" as {want}")),
            "{}",
            stdout(&out)
        );
        assert_eq!(
            repo.author_of("general", body).as_deref(),
            Some(want),
            "{flag:?}"
        );
    }
}

#[test]
fn reserved_or_invalid_as_values_and_turn_spoofing_are_refused() {
    let repo = Repo::new();
    for (i, flag) in [
        "director",
        "system",
        "coder",
        "lead:x",
        "bad name",
        "external:",
        "\u{212A}",
    ]
    .iter()
    .enumerate()
    {
        let body = format!("refused-{i}");
        let out = post(&repo, &[], &["--as", flag], &body);
        assert!(!out.status.success(), "--as {flag:?} must fail");
        assert!(repo.author_of("general", &body).is_none(), "--as {flag:?}");
    }

    // Inside a managed turn `--as` is refused outright.
    let turn = [("AB_TURN_ID", "trn_x"), ("AB_ACTOR", "coder:demo")];
    let out = post(&repo, &turn, &["--as", "claude"], "turn-as");
    assert!(!out.status.success());
    assert!(stderr(&out).contains("--as"), "{}", stderr(&out));
    assert!(repo.author_of("general", "turn-as").is_none());

    // A managed turn posts as its AB_ACTOR even with a harness variable present.
    support::managed_turn(&repo.root, "coder", "demo", "trn_x");
    let out = post(
        &repo,
        &[
            ("AB_TURN_ID", "trn_x"),
            ("AB_ACTOR", "coder:demo"),
            ("CLAUDECODE", "1"),
        ],
        &[],
        "turn-post",
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        repo.author_of("general", "turn-post").as_deref(),
        Some("coder:demo")
    );

    // A managed turn may not claim an external agent identity via AB_ACTOR either.
    let out = post(
        &repo,
        &[("AB_ROLE", "coder"), ("AB_ACTOR", "external:claude")],
        &[],
        "turn-spoof",
    );
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("refusing to act as `external:claude`"),
        "{}",
        stderr(&out)
    );
    assert!(repo.author_of("general", "turn-spoof").is_none());
}

#[test]
fn non_messaging_commands_ignore_harness_detection() {
    let repo = Repo::new();
    // `briefing set` is gated to director/user: it only succeeds if detection stayed off.
    let out = repo.ab(&[("CLAUDECODE", "1")], &["briefing", "set", "x"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let out = repo.ab(&[("CLAUDECODE", "1")], &["status"]);
    assert!(out.status.success(), "{}", stderr(&out));
}

#[test]
fn text_output_marks_external_agents_and_json_keeps_raw_author() {
    let repo = Repo::new();
    let out = post(&repo, &[("CLAUDECODE", "1")], &[], "hello director");
    assert!(out.status.success(), "{}", stderr(&out));
    let out = post(&repo, &[], &[], "from the human");
    assert!(out.status.success(), "{}", stderr(&out));

    let marker = "external:claude [external agent]";
    let read = repo.ab(&[], &["msg", "read", "general"]);
    assert!(stdout(&read).contains(marker), "{}", stdout(&read));
    assert!(!stdout(&read).contains("user [external agent]"));

    let inbox = repo.ab(&[], &["inbox", "--actor", "director"]);
    assert!(stdout(&inbox).contains(marker), "{}", stdout(&inbox));

    let wait = repo.ab(&[], &["wait", "--for", "director", "--timeout", "1"]);
    assert!(wait.status.success(), "{}", stderr(&wait));
    assert!(stdout(&wait).contains(marker), "{}", stdout(&wait));

    let raw = repo.author_of("general", "hello director");
    assert_eq!(raw.as_deref(), Some("external:claude"));
    let inbox = repo.json(&["inbox", "--actor", "director"]);
    assert!(!inbox.to_string().contains("[external agent]"), "{inbox}");
}

#[test]
fn generic_agent_attribution_matrix_and_overrides() {
    let repo = Repo::new();
    for (i, (raw, want)) in [
        ("", "user"),
        ("  ", "user"),
        ("0", "user"),
        (" FaLsE ", "user"),
        ("1", "external"),
        ("true", "external"),
        ("yes", "external"),
        ("on", "external"),
        (" AmP ", "external:amp"),
        ("no", "external:no"),
        ("off", "external:off"),
        ("director", "external"),
        ("system", "external"),
        ("user", "external"),
        ("external:amp", "external"),
        ("bad name", "external"),
        ("K", "external"),
    ]
    .iter()
    .enumerate()
    {
        for json in [false, true] {
            let body = format!("generic-{i}-{json}");
            let out = post(
                &repo,
                &[("AI_AGENT", raw)],
                if json { &["--json"] } else { &[] },
                &body,
            );
            assert!(out.status.success(), "{}", stderr(&out));
            if json {
                assert_eq!(
                    serde_json::from_slice::<Value>(&out.stdout).unwrap()["author"],
                    *want
                );
            } else {
                assert!(stdout(&out).contains(&format!(" as {want}")));
            }
            assert_eq!(repo.author_of("general", &body).as_deref(), Some(*want));
        }
    }
    for (env, extra, want) in [
        (
            vec![("AI_AGENT", "amp"), ("CLAUDECODE", "false")],
            vec![],
            "external:claude",
        ),
        (vec![("AI_AGENT", "amp")], vec!["--as", "user"], "user"),
        (
            vec![("AI_AGENT", "amp"), ("AB_ACTOR", "user")],
            vec![],
            "user",
        ),
        (
            vec![
                ("AI_AGENT", "amp"),
                ("AB_ROLE", "coder"),
                ("AB_ACTOR", "coder:x"),
            ],
            vec![],
            "coder:x",
        ),
    ] {
        let out = post(&repo, &env, &extra, "generic-override");
        assert!(out.status.success(), "{}", stderr(&out));
        assert!(stdout(&out).contains(&format!(" as {want}")));
    }
    let out = post(
        &repo,
        &[("AI_AGENT", "amp"), ("AB_ROLE", "coder")],
        &["--as", "user"],
        "refused",
    );
    assert!(!out.status.success());
    for raw in ["amp", "true"] {
        let out = post(&repo, &[("AI_AGENT", raw)], &["--json"], "generic wake");
        assert!(out.status.success());
        let posted: Value = serde_json::from_slice(&out.stdout).unwrap();
        let inbox = repo.json(&["inbox", "--actor", "director"]);
        assert!(
            inbox["pending_wakes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w["reason"] == "external_agent_message" && w["message_id"] == posted["id"])
        );
        for args in [&["status"][..], &["briefing", "show"][..]] {
            let out = repo.ab(&[("AI_AGENT", raw)], args);
            assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        }
    }
}

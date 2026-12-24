//! #1599: the Board's stored display timezone: boot seeding (`ab up` / `ab ui`), `ab timezone`
//! / `ab timezone set`, host-`TZ`-independent Mission Control frames, and byte-stable
//! agent-facing CLI output.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use autobuild::config::Config;
use autobuild::supervisor::Supervisor;
use chrono::DateTime;
use serde_json::Value;
use tempfile::TempDir;

mod support;

const CONFIG: &str = r#"base_branch = "main-v2"

[director]
runner = "sh:cat >/dev/null"
health_check_interval_seconds = 0

[runtime]
poll_interval_ms = 50

[roles.default]
runner = "sh:cat >/dev/null"
"#;

fn ab_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ab"))
}

/// A committed temp repo initialized by `ab init` (no Board settings yet).
fn init_repo() -> (TempDir, PathBuf) {
    let dir = TempDir::new().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
    };
    git(&["init", "-b", "main-v2"]);
    git(&["config", "user.name", "Autobuild Test"]);
    git(&["config", "user.email", "test@example.com"]);
    fs::write(root.join("README.md"), "# test\n").unwrap();
    fs::write(root.join(".gitignore"), ".autobuild/\n").unwrap();
    fs::write(root.join("autobuild.toml"), CONFIG).unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "initial"]);
    ab_ok(&root, &[], &["init"]);
    (dir, root)
}

/// An isolated `ab` (no inherited `AB_*` / agent-harness env) pinned to `root`, with `env`
/// overrides applied last.
fn ab_cmd(root: &Path, env: &[(&str, &str)], args: &[&str]) -> Command {
    let mut cmd = support::ab_command(&ab_bin(), root);
    cmd.args(args).stdin(Stdio::null());
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd
}

fn ab(root: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
    ab_cmd(root, env, args).output().unwrap()
}

fn ab_ok(root: &Path, env: &[(&str, &str)], args: &[&str]) -> String {
    let out = ab(root, env, args);
    assert!(
        out.status.success(),
        "ab {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn zone_json(root: &Path) -> Value {
    serde_json::from_str(&ab_ok(root, &[], &["--json", "timezone"])).unwrap()
}

/// The persisted fields of `ab timezone --json` (the `now_*` fields advance between calls).
fn persisted(v: &Value) -> (Value, Value, Value, Value) {
    (
        v["zone"].clone(),
        v["source"].clone(),
        v["set_by"].clone(),
        v["updated_at"].clone(),
    )
}

/// Kills and reaps the child on every exit path, including a failed assertion.
struct ChildGuard(Option<Child>);

impl ChildGuard {
    /// SIGINT, then a bounded wait; kills on timeout.
    fn stop(&mut self) {
        let mut child = self.0.take().unwrap();
        let _ = Command::new("kill")
            .args(["-INT", &child.id().to_string()])
            .status();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = child.kill();
        let _ = child.wait();
        panic!("ab up did not exit within 10s of SIGINT");
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Runs `ab up --no-ui` under `TZ=tz` until it has seeded the setting, then stops it.
fn boot_up(root: &Path, tz: &str) {
    let mut guard = ChildGuard(Some(
        ab_cmd(root, &[("TZ", tz)], &["up", "--no-ui"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    ));
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if zone_json(root)["source"] != "unset" {
            break;
        }
        assert!(Instant::now() < deadline, "ab up never seeded the zone");
        thread::sleep(Duration::from_millis(50));
    }
    guard.stop();
}

#[test]
fn ab_up_seeds_the_detected_zone_once() {
    let (_dir, root) = init_repo();
    let unset = zone_json(&root);
    assert_eq!(unset["zone"], "UTC");
    assert_eq!(unset["source"], "unset");

    boot_up(&root, "America/Toronto");
    let first = zone_json(&root);
    assert_eq!(first["zone"], "America/Toronto");
    assert_eq!(first["source"], "detected");
    assert_eq!(first["set_by"], Value::Null);

    // A second boot under a different host zone never overwrites the stored value.
    let mut guard = ChildGuard(Some(
        ab_cmd(&root, &[("TZ", "Asia/Tokyo")], &["up", "--no-ui"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    // `ab up` seeds right after opening the Board, before it starts supervising.
    let stderr = guard.0.as_mut().unwrap().stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if line.contains("[ab up] supervising ") {
                let _ = tx.send(());
            }
        }
    });
    rx.recv_timeout(Duration::from_secs(15))
        .expect("second ab up never started supervising");
    guard.stop();
    assert_eq!(persisted(&zone_json(&root)), persisted(&first));
}

#[test]
fn ab_ui_dump_frame_seeds_from_tz_and_ignores_invalid_tz() {
    let (_dir, root) = init_repo();
    ab_ok(
        &root,
        &[("TZ", "Asia/Kolkata")],
        &["ui", "--dump-frame", "80x20"],
    );
    let seeded = zone_json(&root);
    assert_eq!(seeded["zone"], "Asia/Kolkata");
    assert_eq!(seeded["source"], "detected");
    ab_ok(
        &root,
        &[("TZ", "Europe/Berlin")],
        &["ui", "--dump-frame", "80x20"],
    );
    assert_eq!(persisted(&zone_json(&root)), persisted(&seeded));

    // A non-IANA `TZ` falls back to the system zone (whatever it is), never failing the boot.
    let (_dir2, root2) = init_repo();
    ab_ok(&root2, &[("TZ", "EST+5")], &["ui", "--dump-frame", "80x20"]);
    let fallback = zone_json(&root2);
    assert_eq!(fallback["source"], "detected");
    assert_ne!(fallback["zone"], "EST+5");
}

#[test]
fn set_persists_validates_and_is_director_or_user_only() {
    let (_dir, root) = init_repo();
    let text = ab_ok(&root, &[], &["timezone", "set", "europe/berlin"]);
    assert!(
        text.starts_with("Europe/Berlin (set by user)\nnow: "),
        "{text}"
    );
    let set = zone_json(&root);
    assert_eq!(set["zone"], "Europe/Berlin");
    assert_eq!(set["source"], "set");
    assert_eq!(set["set_by"], "user");
    let local = DateTime::parse_from_rfc3339(set["now_local"].as_str().unwrap()).unwrap();
    let utc = DateTime::parse_from_rfc3339(set["now_utc"].as_str().unwrap()).unwrap();
    assert_eq!(local, utc);
    assert!(set["now_utc"].as_str().unwrap().ends_with('Z'));

    let as_director = ab_ok(
        &root,
        &[("AB_ACTOR", "director")],
        &["--json", "timezone", "set", "America/Toronto"],
    );
    let v: Value = serde_json::from_str(&as_director).unwrap();
    assert_eq!(v["zone"], "America/Toronto");
    assert_eq!(v["set_by"], "director");

    let before = persisted(&zone_json(&root));
    for (actor, role) in [
        ("lead:x", "lead"),
        ("coder:x", "coder"),
        ("external:bot", ""),
    ] {
        let mut env = vec![("AB_ACTOR", actor)];
        if !role.is_empty() {
            env.push(("AB_ROLE", role));
            env.push(("AB_BUILD", "x"));
        }
        let out = ab(&root, &env, &["timezone", "set", "Asia/Tokyo"]);
        assert!(!out.status.success(), "{actor} must be refused");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("permission denied"), "{actor}: {stderr}");
    }
    assert_eq!(persisted(&zone_json(&root)), before);

    // Any actor may read it.
    let read = ab_ok(&root, &[("AB_ACTOR", "director")], &["timezone"]);
    assert!(
        read.starts_with("America/Toronto (set by director)\n"),
        "{read}"
    );
}

#[test]
fn set_rejects_unknown_zone_and_changes_nothing() {
    let (_dir, root) = init_repo();
    ab_ok(&root, &[], &["timezone", "set", "Europe/Berlin"]);
    let before = persisted(&zone_json(&root));
    let out = ab(&root, &[], &["timezone", "set", "Not/AZone"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("unknown timezone `Not/AZone`"), "{stderr}");
    assert_eq!(persisted(&zone_json(&root)), before);
}

/// The `HH:MM user` header of the posted message in a real-Board dump.
fn message_header(frame: &str, body: &str) -> String {
    let lines: Vec<&str> = frame.lines().collect();
    let idx = lines
        .iter()
        .position(|l| l.contains(body))
        .unwrap_or_else(|| panic!("message not rendered:\n{frame}"));
    // The `#general` view sits right of the channel list (`│ … ││ HH:MM user`).
    let row = lines[idx - 1];
    let header = row
        .split_once("││")
        .map_or(row, |(_, view)| view)
        .trim_start_matches('│')
        .trim_start();
    header.chars().take(5).collect()
}

#[test]
fn real_board_dump_uses_the_stored_zone_not_the_host() {
    let (_dir, root) = init_repo();
    let body = "timezone probe message";
    ab_ok(&root, &[], &["msg", "post", "general", body]);
    let msg: Value =
        serde_json::from_str(&ab_ok(&root, &[], &["--json", "msg", "read", "general"])).unwrap();
    let created = DateTime::parse_from_rfc3339(msg[0]["created_at"].as_str().unwrap()).unwrap();
    let hhmm = |tz: chrono_tz::Tz| created.with_timezone(&tz).format("%H:%M").to_string();

    let dump = |tz: &str| ab_ok(&root, &[("TZ", tz)], &["ui", "--dump-frame", "160x40"]);
    // The first boot seeds UTC; a second host zone renders the same HH:MM.
    let utc = message_header(&dump("UTC"), body);
    let ist_host = message_header(&dump("Asia/Kolkata"), body);
    assert_eq!(utc, hhmm(chrono_tz::Tz::UTC));
    assert_eq!(ist_host, utc);

    ab_ok(&root, &[], &["timezone", "set", "Asia/Kolkata"]);
    let after = message_header(&dump("UTC"), body);
    assert_eq!(after, hhmm(chrono_tz::Tz::Asia__Kolkata));
    assert_ne!(after, utc);
}

#[test]
fn agent_facing_output_is_byte_identical_across_host_tz_and_zone_changes() {
    let (_dir, root) = init_repo();
    ab_ok(&root, &[], &["msg", "post", "general", "hello agents"]);
    ab_ok(
        &root,
        &[("AB_ACTOR", "director")],
        &[
            "briefing",
            "set",
            "FYI\n- [12-09 12:00Z](time:2026-12-09T12:00Z) stable",
        ],
    );
    ab_ok(
        &root,
        &[("AB_ACTOR", "director")],
        &["timer", "set", "--in", "1h", "--note", "check back"],
    );
    let commands: &[&[&str]] = &[
        &["msg", "read", "general"],
        &["--json", "msg", "read", "general"],
        &["inbox"],
        &["--json", "inbox"],
        &["briefing", "show"],
        &["timer", "list"],
        &["--json", "timer", "list"],
    ];
    let snapshot = |tz: &str| -> Vec<Vec<u8>> {
        commands
            .iter()
            .map(|args| {
                let out = ab(&root, &[("TZ", tz), ("AB_ACTOR", "director")], args);
                assert!(
                    out.status.success(),
                    "ab {args:?}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                out.stdout
            })
            .collect()
    };
    // Warm up any read cursors so later snapshots compare quiescent state.
    let _ = snapshot("UTC");
    let base = snapshot("UTC");
    assert_eq!(snapshot("Asia/Kolkata"), base);
    ab_ok(&root, &[], &["timezone", "set", "Asia/Kolkata"]);
    assert_eq!(snapshot("UTC"), base);
    assert_eq!(snapshot("America/Toronto"), base);
}

/// Replaces the `HH:MM` after each `marker` (the clock-derived Briefing header time) with `<T>`.
fn mask_header_time(frame: &str, marker: &str) -> String {
    let mut out = String::with_capacity(frame.len());
    let mut rest = frame;
    while let Some(idx) = rest.find(marker) {
        let after = idx + marker.len();
        out.push_str(&rest[..after]);
        let tail = &rest[after..];
        let is_hhmm = tail.len() >= 5
            && tail.as_bytes()[2] == b':'
            && tail[..5]
                .bytes()
                .enumerate()
                .all(|(i, b)| i == 2 || b.is_ascii_digit());
        if is_hhmm {
            out.push_str("<T>");
            rest = &tail[5..];
        } else {
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

/// #1597: a Briefing FYI's `time:` link renders in the stored display zone, independent of the
/// host `TZ`, while `ab briefing show` keeps the stored UTC text.
#[test]
fn real_board_briefing_time_link_follows_the_stored_zone() {
    let (_dir, root) = init_repo();
    let fyi = "[12-09 16:01Z](time:2026-12-09T16:01Z)";
    ab_ok(
        &root,
        &[("AB_ACTOR", "director")],
        &["briefing", "set", &format!("FYI\n- {fyi} tz probe fyi")],
    );
    let show = || ab_ok(&root, &[("AB_ACTOR", "director")], &["briefing", "show"]);
    let shown = show();
    assert!(shown.contains(fyi), "{shown}");

    let dump = |tz: &str| ab_ok(&root, &[("TZ", tz)], &["ui", "--dump-frame", "160x40"]);
    let host_utc = dump("UTC");
    assert!(host_utc.contains("12-09 16:01 tz probe fyi"), "{host_utc}");
    assert!(!host_utc.contains("(time:"), "{host_utc}");
    assert_eq!(dump("Asia/Tokyo"), host_utc);

    ab_ok(&root, &[], &["timezone", "set", "Asia/Kolkata"]);
    let kolkata = dump("UTC");
    assert!(kolkata.contains("12-09 21:31 tz probe fyi"), "{kolkata}");
    assert!(!kolkata.contains("16:01"), "{kolkata}");

    ab_ok(&root, &[], &["timezone", "set", "America/Toronto"]);
    let toronto = dump("Asia/Tokyo");
    assert!(toronto.contains("12-09 11:01 tz probe fyi"), "{toronto}");
    assert!(!toronto.contains("16:01"), "{toronto}");

    // Only the FYI time and the clock-derived Briefing header time differ between zones.
    let normalize = |frame: &str, fyi_row: &str| {
        let masked = mask_header_time(frame, "Pinned · ");
        mask_header_time(&masked, "Updated ").replace(fyi_row, "<FYI>")
    };
    assert_eq!(
        normalize(&kolkata, "12-09 21:31 tz probe fyi"),
        normalize(&toronto, "12-09 11:01 tz probe fyi")
    );

    assert_eq!(show(), shown);
}

/// The reactive Director's fresh prompt carries the stored zone and the current local time right
/// after the `---` header (the resumed variant is covered in `supervisor_lifecycle.rs`).
#[test]
fn fresh_director_prompt_carries_the_display_timezone() {
    let side = TempDir::new().unwrap();
    let (_dir, root) = init_repo();
    fs::write(
        root.join("autobuild.toml"),
        CONFIG.replace(
            "runner = \"sh:cat >/dev/null\"\nhealth",
            &format!(
                "runner = \"sh:cat > {}/director-$AB_TURN_ID.prompt.txt\"\nhealth",
                side.path().display()
            ),
        ),
    )
    .unwrap();
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    user.timezone_set("Asia/Kolkata").unwrap();
    user.msg_post("general", "what time is it?", None, &[])
        .unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    let deadline = Instant::now() + Duration::from_secs(20);
    let prompt = loop {
        sup.tick_once().unwrap();
        let found = fs::read_dir(side.path())
            .unwrap()
            .filter_map(Result::ok)
            .find(|e| e.file_name().to_string_lossy().starts_with("director-"));
        if let Some(entry) = found
            && sup.active_count() == 0
        {
            break fs::read_to_string(entry.path()).unwrap();
        }
        assert!(Instant::now() < deadline, "no Director turn ran");
        thread::sleep(Duration::from_millis(50));
    };
    // `## Autobuild Setup` opens the generated context; the zone follows it (#1666).
    let generated = prompt.split_once("\n\n---\n\n").unwrap().1;
    assert!(generated.starts_with("## Autobuild Setup\n"), "{generated}");
    let generated = generated
        .split_once("\n\n## Display Timezone\n")
        .map(|(setup, rest)| {
            assert!(!setup.contains("\n\n"), "{setup}");
            format!("## Display Timezone\n{rest}")
        })
        .unwrap_or_else(|| panic!("no Display Timezone after the setup section:\n{prompt}"));
    assert!(
        generated.starts_with(
            "## Display Timezone\nThe user's display timezone is `Asia/Kolkata` (set). Current local time: "
        ),
        "{generated}"
    );
    let section = generated.split_once("\n\n## Active Builds\n").unwrap().0;
    assert!(section.contains("IST (UTC+05:30)"), "{section}");
}

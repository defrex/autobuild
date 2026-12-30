//! ADR 028 end to end: a new build's channel is named by its slug, legacy `build-<slug>`
//! channels keep working, and slugs share one namespace with channels.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

use autobuild::board::{Board, Wake};
use autobuild::config::board_db_path;
use autobuild::service::{BuildStartOptions, Service};

mod support;

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git command failed to spawn");
    assert!(
        out.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
}

const CONFIG: &str = r#"
base_branch = "main"

[director]
mode = "interactive"

[verify]
commands = ["true"]

[roles.default]
runner = "sh:cat >/dev/null"
"#;

/// An initialized repo on `main` with `extra` appended to the config, and its Director service.
fn repo(extra: &str) -> (TempDir, PathBuf, Service) {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();
    run_git(&root, &["init", "-b", "main"]);
    run_git(&root, &["config", "user.email", "test@autobuild.local"]);
    run_git(&root, &["config", "user.name", "Autobuild Test"]);
    fs::write(root.join("README.md"), "# Test\n").unwrap();
    fs::write(root.join(".gitignore"), ".autobuild/\n").unwrap();
    fs::write(root.join("autobuild.toml"), format!("{CONFIG}{extra}")).unwrap();
    run_git(&root, &["add", "."]);
    run_git(&root, &["commit", "-m", "initial commit"]);
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    run_git(&root, &["add", ".agents"]);
    if fs::symlink_metadata(root.join(".claude")).is_ok() {
        run_git(&root, &["add", ".claude"]);
    }
    run_git(&root, &["commit", "-m", "vendored skills"]);
    (tmp, root, director)
}

fn service(root: &Path, actor: &str, build: Option<&str>) -> Service {
    support::service_for_repo(root.to_path_buf(), actor.into(), build.map(str::to_string)).unwrap()
}

fn board(root: &Path) -> Board {
    Board::open_and_init(&board_db_path(root)).unwrap()
}

/// Completes the Lead's pending wakes (e.g. the kickoff) so later checks start from zero.
fn drain_lead_wakes(root: &Path, slug: &str) {
    let mut b = board(root);
    let claimed = b.claim_wakes_for_target(&format!("lead:{slug}")).unwrap();
    let ids: Vec<i64> = claimed.iter().map(|w| w.id).collect();
    b.complete_wakes(&ids).unwrap();
}

fn lead_wakes(root: &Path, slug: &str) -> Vec<Wake> {
    board(root)
        .list_pending_wakes(Some(&format!("lead:{slug}")))
        .unwrap()
}

fn bodies(svc: &Service, channel: &str) -> Vec<String> {
    svc.msg_read(channel, None, None, 200)
        .unwrap()
        .into_iter()
        .map(|m| m.body)
        .collect()
}

fn has_body(svc: &Service, channel: &str, needle: &str) -> bool {
    bodies(svc, channel).iter().any(|b| b.contains(needle))
}

fn ab(root: &Path, args: &[&str]) -> (bool, String, String) {
    let out = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), root)
        .args(args)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn new_build_channel_is_named_by_its_slug_end_to_end() {
    let (_tmp, root, director) = repo("");
    let ticket = director
        .ticket_create("Fix login", "Spec", "ready", None)
        .unwrap();
    let started = director
        .build_start_detailed(&ticket.id, None, None, &BuildStartOptions::default())
        .unwrap();
    let slug = started.build.slug.clone();
    assert_eq!(started.channel_id, slug);
    {
        let b = board(&root);
        let ch = b
            .get_channel(&slug)
            .unwrap()
            .expect("channel named by slug");
        assert_eq!(ch.kind, "build");
        assert_eq!(ch.build_id.as_deref(), Some(started.build.id.as_str()));
        assert!(b.get_channel(&format!("build-{slug}")).unwrap().is_none());
    }

    // `ab build show` names the channel (text and JSON).
    let show = director.build_show(Some(&slug)).unwrap();
    assert_eq!(
        show.channel.as_ref().map(|c| c.id.as_str()),
        Some(slug.as_str())
    );
    let json = serde_json::to_value(&show).unwrap();
    assert_eq!(json["channel"]["id"], slug.as_str());
    let (ok, out, err) = ab(&root, &["build", "show", &slug]);
    assert!(ok, "{err}");
    assert!(out.contains(&format!("  channel: #{slug}\n")), "{out}");

    // The kickoff landed in the channel; a user post there wakes the Lead.
    assert!(has_body(&director, &slug, "Build started for ticket"));
    drain_lead_wakes(&root, &slug);
    service(&root, "user", None)
        .msg_post(&slug, "how is it going?", None, &[])
        .unwrap();
    let wakes = lead_wakes(&root, &slug);
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].channel_id.as_deref(), Some(slug.as_str()));

    // Spawn and verify notices land in `#<slug>`.
    let lead = service(&root, &format!("lead:{slug}"), Some(&slug));
    let job = lead
        .spawn_specialist("planner", "Draft a plan", None, None, false)
        .unwrap();
    assert!(has_body(
        &lead,
        &slug,
        &format!("Queued specialist `planner` ({})", job.id)
    ));
    let receipt = lead.verify_build(None).unwrap();
    assert!(receipt.passed && receipt.clean);
    assert!(has_body(
        &lead,
        &slug,
        &format!("(receipt `{}`)", receipt.id)
    ));

    // A Lead timer defaults to its build channel.
    let timer = lead.timer_set(600, "check CI", None, None).unwrap();
    assert_eq!(timer.channel_id, slug);

    // The CLI start line prints the real channel.
    let t2 = director
        .ticket_create("Second thing", "Spec", "ready", None)
        .unwrap();
    let (ok, out, err) = ab(&root, &["build", "start", &t2.id]);
    assert!(ok, "{err}");
    let slug2 = format!("{}-second-thing", t2.id.to_ascii_lowercase());
    assert!(out.contains(&format!("channel `#{slug2}`")), "{out}");
}

#[test]
fn legacy_build_channel_keeps_working_end_to_end() {
    let (_tmp, root, director) = repo("");
    let ticket = director
        .ticket_create("Old feature", "Spec", "ready", None)
        .unwrap();
    let build = director.build_start(&ticket.id, Some("old"), None).unwrap();
    let legacy = support::rename_build_channel_to_legacy(&board_db_path(&root), &build.id);
    assert_eq!(legacy, "build-old");
    drain_lead_wakes(&root, "old");

    let show = director.build_show(Some("old")).unwrap();
    assert_eq!(show.channel.map(|c| c.id).as_deref(), Some("build-old"));

    // Posting to the legacy channel wakes the Lead there.
    service(&root, "user", None)
        .msg_post(&legacy, "status?", None, &[])
        .unwrap();
    let wakes = lead_wakes(&root, "old");
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].channel_id.as_deref(), Some("build-old"));
    drain_lead_wakes(&root, "old");

    // Specialist notices, verify posts and Lead timers use the legacy channel.
    let lead = service(&root, "lead:old", Some("old"));
    lead.spawn_specialist("planner", "Plan", None, None, false)
        .unwrap();
    assert!(has_body(&lead, &legacy, "Queued specialist `planner`"));
    let receipt = lead.verify_build(None).unwrap();
    assert!(receipt.passed && receipt.clean);
    assert!(has_body(
        &lead,
        &legacy,
        &format!("(receipt `{}`)", receipt.id)
    ));
    let timer = lead.timer_set(600, "check", None, None).unwrap();
    assert_eq!(timer.channel_id, "build-old");
    {
        let b = board(&root);
        assert!(b.get_channel("old").unwrap().is_none(), "nothing recreated");
    }

    // A specialist's report in the legacy channel wakes the Lead once it is not running.
    let planner = service(&root, "planner:old", Some("old"));
    planner
        .msg_post(&legacy, "Plan: do the thing", None, &[])
        .unwrap();
    assert_eq!(lead_wakes(&root, "old").len(), 1);

    // Merge notices go to `#merges` and the legacy channel.
    let merged = director.merge_approve("old", None, false).unwrap();
    assert_eq!(merged.build.status, "merged");
    assert!(has_body(&director, "merges", "Merged `old`"));
    assert!(has_body(&director, &legacy, "Merged `old`"));
}

#[test]
fn legacy_build_abort_posts_its_audit_to_the_legacy_channel() {
    let (_tmp, root, director) = repo("");
    let ticket = director
        .ticket_create("Doomed", "Spec", "ready", None)
        .unwrap();
    let build = director
        .build_start(&ticket.id, Some("doomed"), None)
        .unwrap();
    let legacy = support::rename_build_channel_to_legacy(&board_db_path(&root), &build.id);
    let lead = service(&root, "lead:doomed", Some("doomed"));
    let timer = lead.timer_set(600, "later", None, None).unwrap();
    assert_eq!(timer.channel_id, legacy);

    let res = director
        .build_abort("doomed", Some("wrong approach"))
        .unwrap();
    assert!(res.warnings.is_empty(), "{:?}", res.warnings);
    assert!(has_body(&director, &legacy, "wrong approach"));
    assert!(has_body(&director, "general", "wrong approach"));
    let status: String = board(&root)
        .conn()
        .query_row(
            "SELECT status FROM timers WHERE id = ?1",
            [&timer.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "cancelled");
}

#[test]
fn build_slugs_share_the_channel_namespace() {
    // `T-1` + "Feedback" derives `t-1-feedback`, which a configured channel already claims.
    let (_tmp, root, director) =
        repo("\n[channels.ops]\n\n[channels.t-1-feedback]\nenabled = false\n");
    let ticket = director
        .ticket_create("Feedback", "Spec", "ready", None)
        .unwrap();
    assert_eq!(ticket.id, "T-1");

    for (slug, why) in [
        (
            "general",
            "build slug `general` is taken: reserved repo channel #general",
        ),
        (
            "ops",
            "build slug `ops` is taken: configured channel [channels.ops]",
        ),
        (
            "dm-x",
            "build slug `dm-x` may not start with `dm-` or `build-` (reserved channel prefixes); try `b-dm-x`",
        ),
        (
            "build-x",
            "build slug `build-x` may not start with `dm-` or `build-` (reserved channel prefixes); try `b-build-x`",
        ),
    ] {
        let err = director
            .build_start(&ticket.id, Some(slug), None)
            .unwrap_err();
        assert_eq!(format!("{err:#}"), why);
    }
    // Refusals happen before any lease, worktree or build row.
    assert!(board(&root).list_builds(true).unwrap().is_empty());

    // The implicit slug skips the configured (disabled) channel name.
    let build = director.build_start(&ticket.id, None, None).unwrap();
    assert_eq!(build.slug, "t-1-feedback-2");
    assert!(
        board(&root)
            .get_channel("t-1-feedback-2")
            .unwrap()
            .is_some()
    );
}

#[test]
fn a_custom_channel_named_like_a_build_is_reported_by_sync_and_doctor() {
    let (_tmp, root, director) = repo("");
    let ticket = director
        .ticket_create("Feedback", "Spec", "ready", None)
        .unwrap();
    director
        .build_start(&ticket.id, Some("feedback"), None)
        .unwrap();

    // Declaring `[channels.feedback]` now collides with the build's channel.
    let config = fs::read_to_string(root.join("autobuild.toml")).unwrap();
    fs::write(
        root.join("autobuild.toml"),
        format!("{config}\n[channels.feedback]\n"),
    )
    .unwrap();
    let user = service(&root, "user", None);
    let err = user.msg_post("general", "hi", None, &[]).unwrap_err();
    assert!(
        format!("{err:#}").contains(
            "custom channel [channels.feedback] conflicts with build `feedback`'s channel #feedback; rename or remove it in autobuild.toml"
        ),
        "{err:#}"
    );

    let (_, out, _) = ab(&root, &["--json", "doctor"]);
    let report: serde_json::Value = serde_json::from_str(&out).unwrap();
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "config.channel_conflict:feedback")
        .unwrap_or_else(|| panic!("no conflict check in {out}"));
    assert_eq!(check["status"], "error");
    assert_eq!(
        check["detail"],
        "[channels.feedback] has the same name as build `feedback`'s channel"
    );
}

#[test]
fn retry_reuses_history_and_pin_but_gets_a_new_lead() {
    let (_tmp, root, svc) = repo("");
    let t = svc.ticket_create("First", "spec", "ready", None).unwrap();
    let first = svc.build_start(&t.id, None, None).unwrap();
    svc.msg_post(&first.slug, "preserve me", None, &[]).unwrap();
    board(&root)
        .set_pinned_summary(&first.slug, "old pin")
        .unwrap();
    board(&root)
        .conn()
        .execute("DELETE FROM leases WHERE resource LIKE 'ticket:%'", [])
        .unwrap();
    assert!(svc.build_start(&t.id, None, None).is_err());
    svc.build_abort(&first.slug, None).unwrap();
    svc.ticket_update(&t.id, Some("New title"), None, None, None)
        .unwrap();
    let (ok, out, err) = ab(&root, &["build", "start", &t.id, "--json"]);
    assert!(ok, "{err}");
    let retry: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(retry["channel_id"], first.slug);
    let second = board(&root)
        .get_build_by_slug(retry["slug"].as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_ne!(first.slug, second.slug);
    let b = board(&root);
    assert_eq!(
        b.build_channel(&first).unwrap(),
        b.build_channel(&second).unwrap()
    );
    assert_eq!(
        b.build_for_channel(&first.slug).unwrap().unwrap().id,
        second.id
    );
    assert_eq!(
        b.get_channel(&first.slug)
            .unwrap()
            .unwrap()
            .pinned_summary
            .as_deref(),
        Some("old pin")
    );
    assert!(has_body(&svc, &second.slug, "preserve me"));
    assert!(lead_wakes(&root, &first.slug).is_empty());
    assert!(!lead_wakes(&root, &second.slug).is_empty());
}

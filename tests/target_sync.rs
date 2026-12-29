#![cfg(unix)]
//! T-63 Phase 8: `ab build start` roots new worktrees on `origin/<target>` when a forge is
//! configured (forge.md §5.4). Local bare repos as `origin`; nothing touches the network.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use autobuild::service::Service;

mod support;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn ref_exists(dir: &Path, r: &str) -> bool {
    Command::new("git")
        .args(["show-ref", "--verify", "--quiet", r])
        .current_dir(dir)
        .status()
        .unwrap()
        .success()
}

fn svc(root: &Path) -> Service {
    support::service_for_repo(root.to_path_buf(), "director".into(), None).unwrap()
}

fn forge_toml(state_dir: &Path) -> String {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("fake_forge_adapter.py");
    let cmd = serde_json::json!([
        "python3",
        script,
        "--state-file",
        state_dir.join("forge-state.json"),
        "--trace-file",
        state_dir.join("forge-trace.jsonl"),
    ]);
    format!(
        "base_branch = \"main\"\n[verify]\ncommands = [\"true\"]\n\n[forge]\nprovider = \"command\"\ncommand = {cmd}\n"
    )
}

const LOCAL_TOML: &str = "base_branch = \"main\"\n[verify]\ncommands = [\"true\"]\n";

struct Fx {
    _tmp: TempDir,
    _aux: TempDir,
    root: PathBuf,
    bare: PathBuf,
    pusher: PathBuf,
}

/// `root` (main checkout on `main`) with a bare `origin` added via `remote add` (no
/// `refs/remotes/origin/*` yet), and a `pusher` clone that can move `origin/main`.
fn fixture(forge: bool) -> Fx {
    let tmp = TempDir::new().unwrap();
    let aux = TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "T"]);
    git(&root, &["config", "user.email", "t@t"]);
    fs::write(
        root.join(".gitignore"),
        ".autobuild/\n.agents/\n.claude/\nautobuild.toml\n",
    )
    .unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "init"]);
    let bare = aux.path().join("origin.git");
    git(
        aux.path(),
        &[
            "clone",
            "-q",
            "--bare",
            root.to_str().unwrap(),
            "origin.git",
        ],
    );
    git(&root, &["remote", "add", "origin", bare.to_str().unwrap()]);
    let pusher = aux.path().join("pusher");
    git(
        aux.path(),
        &["clone", "-q", bare.to_str().unwrap(), "pusher"],
    );
    git(&pusher, &["config", "user.name", "T"]);
    git(&pusher, &["config", "user.email", "t@t"]);
    let toml = if forge {
        forge_toml(aux.path())
    } else {
        LOCAL_TOML.to_string()
    };
    fs::write(root.join("autobuild.toml"), toml).unwrap();
    svc(&root).init(false).unwrap();
    Fx {
        _tmp: tmp,
        _aux: aux,
        root,
        bare,
        pusher,
    }
}

fn push_ahead(fx: &Fx) -> String {
    git(
        &fx.pusher,
        &["commit", "-q", "--allow-empty", "-m", "remote work"],
    );
    git(&fx.pusher, &["push", "-q", "origin", "main"]);
    git(&fx.pusher, &["rev-parse", "HEAD"])
}

fn start(fx: &Fx, slug: &str, target: Option<&str>) -> autobuild::service::BuildStartOutcome {
    let d = svc(&fx.root);
    let t = d.ticket_create("Feature", "Body", "ready", target).unwrap();
    d.build_start_detailed(&t.id, Some(slug), target, &Default::default())
        .unwrap()
}

fn kickoff(fx: &Fx, slug: &str) -> String {
    svc(&fx.root)
        .msg_read(slug, None, None, 50)
        .unwrap()
        .into_iter()
        .find(|m| m.body.contains("Build started"))
        .unwrap()
        .body
}

#[test]
fn build_start_roots_on_origin_and_fast_forwards_clean_checkout() {
    let fx = fixture(true);
    let tip = push_ahead(&fx);
    let out = start(&fx, "feat", None);
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    let wt = PathBuf::from(out.build.worktree_path.as_deref().unwrap());
    assert_eq!(git(&wt, &["rev-parse", "HEAD"]), tip);
    assert_eq!(out.build.head_sha.as_deref(), Some(tip.as_str()));
    assert_eq!(
        git(&fx.root, &["rev-parse", "main"]),
        tip,
        "checked-out clean target ff'd"
    );
}

#[test]
fn build_start_fast_forwards_target_not_checked_out() {
    let fx = fixture(true);
    git(&fx.root, &["checkout", "-q", "-b", "elsewhere"]);
    let tip = push_ahead(&fx);
    let out = start(&fx, "feat", None);
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    assert_eq!(git(&fx.root, &["rev-parse", "main"]), tip);
    assert_eq!(
        git(
            Path::new(out.build.worktree_path.as_deref().unwrap()),
            &["rev-parse", "HEAD"]
        ),
        tip
    );
}

#[test]
fn build_start_dirty_checkout_roots_on_origin_with_warning() {
    let fx = fixture(true);
    let before = git(&fx.root, &["rev-parse", "main"]);
    fs::write(fx.root.join("scratch.txt"), "dirty").unwrap();
    let tip = push_ahead(&fx);
    let out = start(&fx, "feat", None);
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    assert_eq!(
        git(
            Path::new(out.build.worktree_path.as_deref().unwrap()),
            &["rev-parse", "HEAD"]
        ),
        tip
    );
    assert_eq!(
        git(&fx.root, &["rev-parse", "main"]),
        before,
        "local left behind"
    );
    let body = kickoff(&fx, "feat");
    assert!(body.contains("> **Warning:**"));
    // ADR 026: the ticket body is posted under a domain-neutral heading.
    assert!(body.contains("\n### Ticket\n"), "{body}");
    assert!(!body.contains("Ticket Spec"), "{body}");
}

#[test]
fn build_start_unreachable_or_missing_origin_warns_and_uses_local() {
    let fx = fixture(true);
    let local = git(&fx.root, &["rev-parse", "main"]);
    git(
        &fx.root,
        &["remote", "set-url", "origin", "/nonexistent/path"],
    );
    let started = Instant::now();
    let out = start(&fx, "feat", None);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    // T-71: the warning carries git's `fatal:` cause, not the "…repository exists." trailer.
    assert!(
        out.warnings[0].contains("does not appear to be a git repository"),
        "{:?}",
        out.warnings
    );
    assert!(
        !out.warnings[0].contains("repository exists."),
        "{:?}",
        out.warnings
    );
    assert_eq!(
        git(
            Path::new(out.build.worktree_path.as_deref().unwrap()),
            &["rev-parse", "HEAD"]
        ),
        local
    );
    assert!(kickoff(&fx, "feat").contains("could not sync `main`"));

    git(&fx.root, &["remote", "remove", "origin"]);
    let out = start(&fx, "feat2", None);
    assert!(
        out.warnings[0].contains("no `origin` remote"),
        "{:?}",
        out.warnings
    );
    let _ = &fx.bare;
}

#[test]
fn build_start_with_local_provider_never_fetches() {
    let fx = fixture(false);
    push_ahead(&fx);
    let local = git(&fx.root, &["rev-parse", "main"]);
    let out = start(&fx, "feat", None);
    assert!(out.warnings.is_empty());
    assert!(
        !ref_exists(&fx.root, "refs/remotes/origin/main"),
        "no fetch"
    );
    assert_eq!(
        git(
            Path::new(out.build.worktree_path.as_deref().unwrap()),
            &["rev-parse", "HEAD"]
        ),
        local
    );
}

#[test]
fn build_start_on_active_integration_branch_never_fetches() {
    let fx = fixture(true);
    let parent = start(&fx, "parent", None).build;
    // A remote copy of the parent branch exists, so a fetch would create the tracking ref.
    git(&fx.root, &["push", "-q", "origin", "ab/parent"]);
    // `push` also writes the tracking ref; remove it so only a fetch could recreate it.
    git(
        &fx.root,
        &["update-ref", "-d", "refs/remotes/origin/ab/parent"],
    );
    let out = start(&fx, "child", parent.branch.as_deref());
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    assert!(
        !ref_exists(&fx.root, "refs/remotes/origin/ab/parent"),
        "an active integration-branch target is never fetched"
    );
}

#[test]
fn build_start_ignores_foreign_branch_even_on_a_multi_change_build() -> anyhow::Result<()> {
    use autobuild::board::{BuildCoordination, NewChange};
    use autobuild::context::CheckoutBinding;
    let fx = fixture(true);
    let foreign = CheckoutBinding::new(&fx.pusher)?;
    let local = CheckoutBinding::new(&fx.root)?;
    let mut db = svc(&fx.root).open_board()?;
    let make = |name, checkout, branch| NewChange {
        name,
        checkout,
        branch,
        target_branch: "base",
        owns_worktree: false,
        worktree_path: &fx.pusher,
        head_sha: None,
        integration_change_id: None,
    };
    let build = db.create_build_with_changes(
        BuildCoordination {
            slug: "other",
            ticket_id: None,
            lead_home: &fx.pusher,
            turns_budget: 10,
            owner: None,
            inherited: None,
        },
        &[make("remote", &foreign, "main")],
    )?;
    let tip = push_ahead(&fx);
    let out = start(&fx, "first", None);
    assert_eq!(
        git(
            Path::new(out.build.worktree_path.as_ref().unwrap()),
            &["rev-parse", "HEAD"]
        ),
        tip
    );

    db.add_change(
        &build.id,
        NewChange {
            worktree_path: &fx.root,
            ..make("local", &local, "main")
        },
    )?;
    push_ahead(&fx);
    let out = start(&fx, "second", None);
    assert_eq!(
        git(
            Path::new(out.build.worktree_path.as_ref().unwrap()),
            &["rev-parse", "HEAD"]
        ),
        tip
    );
    Ok(())
}

#[test]
fn managed_cleanup_through_symlink_and_detached_abort() -> anyhow::Result<()> {
    let fx = fixture(false);
    let link = support::test_state_home(&fx.root);
    let state = TempDir::new()?;
    std::os::unix::fs::symlink(state.path(), &link)?;
    let d = svc(&fx.root);
    for slug in ["abort", "land"] {
        let build = start(&fx, slug, None).build;
        let wt = Path::new(build.worktree_path.as_ref().unwrap());
        assert!(wt.starts_with(&link));
        if slug == "abort" {
            git(wt, &["checkout", "--detach"]);
            let out = d.build_abort(slug, None)?;
            assert!(out.warnings.is_empty(), "{:?}", out.warnings);
            assert!(out.worktree_removed && out.branch_deleted);
        } else {
            d.merge_complete(slug, true)?;
        }
        assert!(!wt.exists());
        assert!(!ref_exists(&fx.root, &format!("refs/heads/ab/{slug}")));
    }
    Ok(())
}

#[test]
fn abort_warns_and_preserves_a_repurposed_owned_worktree() -> anyhow::Result<()> {
    let fx = fixture(false);
    let build = start(&fx, "moved", None).build;
    let wt = Path::new(build.worktree_path.as_ref().unwrap());
    git(wt, &["checkout", "-b", "replacement"]);
    let out = svc(&fx.root).build_abort("moved", None)?;
    assert!(out.warnings.iter().any(|w| w.contains("cleanup skipped")));
    assert!(!out.worktree_removed && !out.branch_deleted);
    assert!(wt.exists() && ref_exists(&fx.root, "refs/heads/ab/moved"));
    Ok(())
}

#[test]
fn terminal_parent_retains_lineage_without_sync() -> anyhow::Result<()> {
    let fx = fixture(false);
    let parent = start(&fx, "parent", None).build;
    let child = start(&fx, "child", parent.branch.as_deref()).build;
    let d = svc(&fx.root);
    let db = d.open_board()?;
    let id = db.single_change(&parent.id)?.id;
    d.build_abort("parent", None)?;
    d.merge_complete("child", true)?;
    let journal = db.get_build_finalization(&child.id)?.unwrap();
    assert_eq!(journal.parent_build_id, Some(parent.id));
    assert_eq!(journal.parent_change_id, Some(id));
    assert_eq!(journal.parent_state, "not_applicable");
    Ok(())
}

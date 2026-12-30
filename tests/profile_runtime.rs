#![cfg(unix)]
mod support;
use autobuild::context::RuntimeContext;
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use support::{fixture_git, sanitized_command};
const COOKBOOK: &str = include_str!("../skills/guide/references/cookbook.md");
fn recipe(tag: &str) -> &str {
    COOKBOOK
        .split_once("## Run a Board outside Git")
        .unwrap()
        .1
        .split_once(tag)
        .unwrap()
        .1
        .split_once("```")
        .unwrap()
        .0
}
fn inspection_recipe(root: &Path, section: &str, line: usize, address: &str) -> String {
    let cmd = recipe(section)
        .lines()
        .nth(line)
        .unwrap()
        .replace("ADDRESS", address);
    ok(ab(root).args(cmd.split_whitespace().skip(1)))
}
fn setup() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for name in ["api", "web", "admin", "team"] {
        fs::create_dir(root.join(name)).unwrap();
    }
    for name in ["api", "web"] {
        fixture_git(&root.join(name), &["init", "-q", "-b", "main"]);
    }
    fs::write(root.join("profile.toml"), recipe("```toml-live\n")).unwrap();
    tmp
}
fn ab(dir: &Path) -> Command {
    let mut c = sanitized_command(env!("CARGO_BIN_EXE_ab"));
    c.current_dir(dir).env("AB_NO_UPDATE_CHECK", "1");
    c
}
fn profile(root: &Path) -> Command {
    let mut c = ab(root);
    c.args(["--profile", "profile.toml"]);
    c
}
fn ok(c: &mut Command) -> String {
    let o = c.output().unwrap();
    assert!(
        o.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout).unwrap()
}
fn fail(c: &mut Command) {
    let o = c.output().unwrap();
    assert!(
        !o.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&o.stdout)
    )
}
struct Up(Child, PathBuf);
impl Drop for Up {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
impl Up {
    fn start(c: &mut Command, root: &Path) -> Self {
        let log = root.join("stderr");
        let mut up = Self(
            c.args(["up", "--no-tui"])
                .stderr(Stdio::from(fs::File::create(&log).unwrap()))
                .spawn()
                .unwrap(),
            log,
        );
        up.wait(|s| s.contains("supervisor ready"));
        up
    }
    fn wait(&mut self, f: impl Fn(&str) -> bool) {
        let start = Instant::now();
        loop {
            let log = fs::read_to_string(&self.1).unwrap();
            if f(&log) {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(12) && self.0.try_wait().unwrap().is_none(),
                "{log}"
            );
            thread::sleep(Duration::from_millis(30));
        }
    }
    fn stop(mut self) {
        unsafe {
            libc::kill(self.0.id() as _, libc::SIGTERM);
        }
        let start = Instant::now();
        loop {
            if let Some(s) = self.0.try_wait().unwrap() {
                assert!(s.success());
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(12));
            thread::sleep(Duration::from_millis(30));
        }
    }
}
#[test]
fn cookbook_managed_homes_and_restart() {
    let t = setup();
    let r = t.path();
    fixture_git(
        &r.join("api"),
        &[
            "-c",
            "user.email=a@b",
            "-c",
            "user.name=A",
            "commit",
            "--allow-empty",
            "-qm",
            "first",
        ],
    );
    fixture_git(
        &r.join("api"),
        &["worktree", "add", "--detach", "../linked"],
    );
    let mut up = Up::start(&mut profile(r), r);
    let mut results = recipe("```sh\n")
        .lines()
        .map(|line| ok(ab(r).args(line.split_whitespace().skip(1))));
    let status: Value = serde_json::from_str(&results.next().unwrap()).unwrap();
    let api: Value = serde_json::from_str(&results.next().unwrap()).unwrap();
    assert_eq!(api["name"], "api");
    assert!(api["head"].is_string());
    assert!(results.nth(1).unwrap().contains("hello"));
    let ctx = RuntimeContext::profile(&r.join("profile.toml")).unwrap();
    assert_eq!(status["board_id"], ctx.identity.id);
    for (dir, name) in [
        ("api", Some("api")),
        ("linked", Some("api")),
        ("web", Some("web")),
        ("admin", None),
    ] {
        let mut c = ab(&r.join(dir));
        ctx.identity
            .child(r.join(dir), name.map(String::from))
            .apply(&mut c);
        ok(c.args(["msg", "post", "general", dir]));
        assert!(!r.join(dir).join(".autobuild").exists());
    }
    fail(profile(r).args(["status", "--checkout"]));
    fail(profile(r).args(["verify"]));
    fail(profile(r).args(["up", "--no-tui"]));
    let mut child = ab(&r.join("api"));
    ctx.identity
        .child(r.join("api"), Some("api".into()))
        .apply(&mut child);
    fail(child.args(["status", "--repo", "web"]));
    ok(profile(r).args(["restart", "--now"]));
    up.wait(|s| s.matches("supervisor ready").count() >= 2);
    let msgs: Value =
        serde_json::from_str(&ok(profile(r).args(["msg", "read", "general", "--json"]))).unwrap();
    assert_eq!(
        msgs.as_array()
            .unwrap()
            .iter()
            .map(|m| m["body"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["hello", "api", "linked", "web", "admin"]
    );
    assert!(ok(profile(r).arg("status")).contains(&ctx.identity.id));
    up.stop();
    for key in [
        "AB_HOME",
        "AB_BOARD_STATE",
        "AB_PROFILE",
        "AB_BOARD_ID",
        "AB_REPO",
        "AB_REPO_ROOT",
    ] {
        let mut child = ab(&r.join("api"));
        ctx.identity
            .child(r.join("api"), Some("api".into()))
            .apply(&mut child);
        fail(child.env_remove(key).args(["init", "--no-agent"]));
        assert!(!r.join("api/.autobuild").exists());
    }
}
#[test]
fn stopped_transfer_and_stale_children() {
    let t = setup();
    let r = t.path();
    let api = r.join("api");
    fs::write(api.join("autobuild.toml"), "base_branch='main'\n").unwrap();
    ok(ab(&api).args(["msg", "post", "general", "legacy"]));
    fail(profile(r).args(["up", "--no-tui"]));
    assert!(!r.join("state").exists());
    let mut cmd = profile(r);
    cmd.args(["up", "--handoff-from", "api/.autobuild", "--no-tui"]);
    let log = r.join("stderr");
    let mut up = Up(
        cmd.stderr(Stdio::from(fs::File::create(&log).unwrap()))
            .spawn()
            .unwrap(),
        log,
    );
    up.wait(|s| s.contains("supervisor ready"));
    let ctx = RuntimeContext::profile(&r.join("profile.toml")).unwrap();
    fail(ab(&api).args(["up", "--handoff-from", "../state", "--no-tui"]));
    fail(ab(&api).args(["msg", "post", "general", "foreign"]));
    ok(profile(r).args(["restart", "--now"]));
    up.wait(|s| s.matches("supervisor ready").count() >= 2);
    assert!(!ok(profile(r).args(["msg", "read", "general"])).contains("legacy"));
    up.stop();
    let claim = autobuild::context::RuntimeContext::legacy(&api)
        .unwrap()
        .admit(&[r.join("state")])
        .unwrap();
    let mut child = ab(&api);
    ctx.identity
        .child(api.clone(), Some("api".into()))
        .apply(&mut child);
    fail(child.args(["msg", "post", "general", "stale"]));
    assert!(ok(ab(&api).args(["msg", "read", "general"])).contains("legacy"));
    drop(claim)
}
#[test]
fn team_hook_in_plain_directory() {
    let t = setup();
    let r = t.path();
    fs::write(r.join("profile.toml"),"profile_version=1\nstate_dir='state'\n[imports.t]\nfile='team/team.toml'\nhooks={relay='relay'}").unwrap();
    fs::write(r.join("team/team.toml"),format!(r#"role_version=1
[hooks.relay]
events=['message.general']
command="""cat > event && test -z "$AB_ACTOR$AB_ROLE$AB_REPO_ROOT$AB_TURN_ID" && '{}' msg post intake delivered && touch done"""
[hooks.omitted]
command="touch BAD"
"#,env!("CARGO_BIN_EXE_ab"))).unwrap();
    let mut up = Up::start(&mut profile(r), r);
    up.wait(|_| {
        autobuild::board::Board::open(&r.join("state/board.db"))
            .unwrap()
            .get_hook_cursor("relay")
            .unwrap()
            .is_some()
    });
    fail(profile(r).args(["status", "--checkout"]));
    ok(profile(r).args(["msg", "post", "general", "trigger"]));
    up.wait(|_| r.join("team/done").exists());
    let event: Value = serde_json::from_slice(&fs::read(r.join("team/event")).unwrap()).unwrap();
    assert!(event["board_id"].is_string() && event["repo_root"].is_null());
    assert!(r.join("state/hooks/relay.log").exists());
    assert!(!r.join("team/BAD").exists());
    assert!(ok(profile(r).args(["msg", "read", "intake"])).contains("delivered"));
    up.stop()
}

#[test]
fn node_wrapper_consumes_record_and_drops_mixed_grants() {
    if sanitized_command("node").arg("--version").output().is_err() {
        return;
    }
    let tmp = setup();
    let root = tmp.path();
    for repo in ["api", "web"] {
        fs::write(root.join(repo).join("autobuild.toml"), "base_branch='main'").unwrap();
        ok(ab(&root.join(repo)).args(["msg", "post", "general", "prior"]));
    }
    let modules = root.join("node_modules/@defrex");
    let wrapper = modules.join("autobuild/bin");
    let platform = modules.join(format!(
        "autobuild-{}-{}/bin",
        if cfg!(target_os = "macos") {
            "darwin"
        } else {
            "linux"
        },
        if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x64"
        }
    ));
    fs::create_dir_all(&wrapper).unwrap();
    fs::create_dir_all(&platform).unwrap();
    fs::write(
        wrapper.join("ab.js"),
        include_bytes!("../npm/autobuild/bin/ab.js"),
    )
    .unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_ab"), platform.join("ab")).unwrap();
    let log = root.join("stderr");
    let mut up = Up(
        sanitized_command("node")
            .current_dir(root)
            .env("TMPDIR", root)
            .arg(wrapper.join("ab.js"))
            .args([
                "up",
                "--profile",
                "profile.toml",
                "--handoff-from=api/.autobuild",
                "--handoff-from",
                "web/.autobuild",
            ])
            .stderr(Stdio::from(fs::File::create(&log).unwrap()))
            .spawn()
            .unwrap(),
        log,
    );
    up.wait(|s| s.contains("supervisor ready"));
    let id = RuntimeContext::profile(&root.join("profile.toml"))
        .unwrap()
        .identity
        .id;
    ok(profile(root).args(["restart", "--now"]));
    up.wait(|s| s.matches("supervisor ready").count() == 2);
    assert!(ok(profile(root).arg("status")).contains(&id));
    up.stop();
    assert!(!fs::read_dir(root).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("ab-restart-")
    }));
}

#[test]
fn competing_aliases_transfer_gate_and_crash_recovery() {
    let tmp = setup();
    let r = tmp.path();
    std::os::unix::fs::symlink(r.join("api"), r.join("alias")).unwrap();
    let body = recipe("```toml-live\n")
        .replace("\"api\"", "\"alias\"")
        .replace("\"state\"", "\"other\"");
    fs::write(r.join("other.toml"), &body).unwrap();
    let mut first = RuntimeContext::profile(&r.join("profile.toml")).unwrap();
    let mut second = RuntimeContext::profile(&r.join("other.toml")).unwrap();
    let barrier = std::sync::Barrier::new(2);
    let (a, b) = thread::scope(|s| {
        let a = s.spawn(|| {
            barrier.wait();
            first.admit(&[])
        });
        barrier.wait();
        let b = second.admit(&[]);
        (a.join().unwrap(), b)
    });
    assert_ne!(a.is_ok(), b.is_ok());
    let (owner, other) = if a.is_ok() {
        (first, second)
    } else {
        (second, first)
    };
    let guard = owner.writer().unwrap();
    drop((a, b));
    let mut other = other.resolve_again().unwrap();
    let grants = vec![owner.identity.state.clone()];
    assert!(other.admit(&grants).is_err());
    drop(guard);
    assert!(other.admit(&[r.join("missing")]).is_err());
    assert!(!r.join("missing").exists());
    let claim = other.admit(&grants).unwrap();
    assert!(owner.writer().is_err());
    drop(claim);
    let mut launch = ab(r);
    launch
        .arg("--profile")
        .arg(other.identity.profile.as_ref().unwrap());
    let mut up = Up::start(&mut launch, r);
    up.0.kill().unwrap();
    up.0.wait().unwrap();
    let mut launch = ab(r);
    launch
        .arg("--profile")
        .arg(other.identity.profile.as_ref().unwrap());
    let next = Up::start(&mut launch, r);
    assert_eq!(other.resolve_again().unwrap().identity, other.identity);
    next.stop();
}

#[test]
fn offline_and_managed_refusals_are_read_only() {
    use clap::CommandFactory;
    autobuild::cli::Cli::command().debug_assert();
    let tmp = setup();
    let r = tmp.path();
    ok(profile(r)
        .arg("doctor")
        .env("AB_REPO_ROOT", r.join("bogus")));
    fail(profile(r).args(["doctor", "--repo", "api"]));
    fail(profile(r).args(["up", "--tui"]));
    fail(
        profile(r)
            .args(["up", "--no-tui"])
            .env("AB_RESTART_COUNT", "1"),
    );
    assert!(!r.join("state").exists());
    let mut ctx = RuntimeContext::profile(&r.join("profile.toml")).unwrap();
    drop(ctx.admit(&[]).unwrap());
    let home = r.join("admin");
    let child = ctx.identity.child(home.clone(), None);
    fixture_git(&home, &["init", "-q", "nested"]);
    let before = support::snapshot_tree(r);
    for dir in [r.join("web"), home.join("nested")] {
        let mut c = ab(&dir);
        child.apply(&mut c);
        fail(c.args(["msg", "post", "general", "wrong"]));
    }
    for (key, val) in [
        ("AB_HOME", " "),
        ("AB_BOARD_ID", "forged"),
        ("AB_REPO", "api"),
        ("AB_TURN_ID", "turn"),
    ] {
        let mut c = ab(&home);
        child.apply(&mut c);
        fail(c.env(key, val).args(["msg", "post", "general", "wrong"]));
    }
    assert!(support::snapshot_tree(r) == before);
    fs::create_dir(r.join("copy")).unwrap();
    fs::copy(ctx.identity.db(), r.join("copy/board.db")).unwrap();
    fs::write(
        r.join("profile.toml"),
        recipe("```toml-live\n").replace("\"state\"", "\"copy\""),
    )
    .unwrap();
    fail(profile(r).arg("status"));
    assert!(!r.join("copy/board.db-shm").exists());
}

#[test]
fn last_good_snapshot_survives_content_and_binding_changes() {
    let tmp = setup();
    let r = tmp.path();
    let profile = r.join("profile.toml");
    let original = recipe("```toml-live\n");
    let mut ctx = RuntimeContext::profile(&profile).unwrap();
    drop(ctx.admit(&[]).unwrap());
    assert!(!ctx.reload().unwrap());
    fs::write(&profile, original.replace("main", "next")).unwrap();
    assert!(ctx.reload().is_err());
    assert_eq!(ctx.current().repos["api"].base_branch, "main");
    fs::write(&profile, "invalid").unwrap();
    assert!(ctx.reload().is_err());
    fs::write(&profile, original.replace("machine", "desktop")).unwrap();
    assert!(ctx.reload().unwrap());
    fs::write(
        &profile,
        original.replace("[inline.repos.web]\nbase_branch = \"main\"", ""),
    )
    .unwrap();
    assert!(ctx.reload().is_err());
    assert_eq!(ctx.current().repos.len(), 2);
}

#[test]
fn checkout_hook_and_singleton_status_use_the_selected_repo() {
    let tmp = setup();
    let r = tmp.path();
    fs::write(
        r.join("profile.toml"),
        r#"profile_version=1
state_dir="state"
[checkouts]
one="api"
[imports.api]
checkout="one"
repos={default="one"}
trackers={default="tickets"}
hooks={watch="sink"}
"#,
    )
    .unwrap();
    fs::write(
        r.join("api/autobuild.toml"),
        format!(
            r#"base_branch="trunk"
[hooks.watch]
command="""cat > event && '{}' status --checkout > status.json && touch delivered"""
events=["message.general"]
"#,
            env!("CARGO_BIN_EXE_ab")
        ),
    )
    .unwrap();
    let mut up = Up::start(&mut profile(r), r);
    let ctx = RuntimeContext::profile(&r.join("profile.toml")).unwrap();
    up.wait(|_| {
        ctx.open_existing()
            .unwrap()
            .get_hook_cursor("sink")
            .unwrap()
            .is_some()
    });
    let status: Value =
        serde_json::from_str(&ok(profile(r).args(["status", "--checkout"]))).unwrap();
    assert_eq!(status["base_branch"], "trunk");
    assert_eq!(status["name"], "one");
    let selected: Value =
        serde_json::from_str(&ok(profile(r).args(["--repo", "one", "status"]))).unwrap();
    assert_eq!(selected, status);
    let rejected = profile(r)
        .args(["--repo", "one", "build", "start", "25"])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(rejected.stdout.is_empty());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("--repo requires status"));
    let board = ctx.open_existing().unwrap();
    for table in ["builds", "start_intents", "tickets"] {
        let count: i64 = board
            .conn()
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0, "{table}");
    }
    assert!(status["head"].is_null());
    ok(profile(r).args(["msg", "post", "general", "test"]));
    up.wait(|_| r.join("api/delivered").exists());
    let hook: Value = serde_json::from_slice(&fs::read(r.join("api/event")).unwrap()).unwrap();
    assert_eq!(hook["repo"], "one");
    assert_eq!(hook["repo_root"], status["main_root"]);
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(r.join("api/status.json")).unwrap()).unwrap(),
        status
    );
    assert!(!r.join("api/.autobuild").exists());
    up.stop();
    let mut stopped = RuntimeContext::profile(&r.join("profile.toml")).unwrap();
    fs::create_dir(r.join("api/.autobuild")).unwrap();
    fs::write(r.join("api/.autobuild/local.toml"), "# local override").unwrap();
    assert!(stopped.reload().unwrap());
    assert!(!stopped.reload().unwrap());
}

#[test]
fn native_restart_refuses_profile_drift_and_old_wrapper() {
    use autobuild::board::restart::RestartMode;
    for old_wrapper in [false, true] {
        let tmp = setup();
        let r = tmp.path();
        let mut cmd = profile(r);
        if old_wrapper {
            cmd.env("AB_NPM_WRAPPER", "1");
        }
        let mut up = Up::start(&mut cmd, r);
        let ctx = RuntimeContext::profile(&r.join("profile.toml")).unwrap();
        if !old_wrapper {
            fs::write(
                r.join("profile.toml"),
                recipe("```toml-live\n").replace("\"state\"", "\"changed\""),
            )
            .unwrap();
        }
        assert!(
            ctx.open_existing()
                .unwrap()
                .request_restart(RestartMode::Now, "user", "restart test")
                .unwrap()
                .is_some()
        );
        let start = Instant::now();
        let status = loop {
            if let Some(status) = up.0.try_wait().unwrap() {
                break status;
            }
            assert!(start.elapsed() < Duration::from_secs(12));
            thread::sleep(Duration::from_millis(25));
        };
        assert_eq!(
            status.code(),
            Some(1),
            "{}",
            fs::read_to_string(&up.1).unwrap()
        );
        assert!(!r.join("changed").exists());
    }
}

#[test]
fn active_build_and_orphan_hold_prevent_transfer() {
    let tmp = setup();
    let root = tmp.path();
    fs::write(
        root.join("profile.toml"),
        format!(
            "{}\n[inline.roles.boss]\nkind='project-lead'\nhome='admin'\n",
            recipe("```toml-live\n")
        ),
    )
    .unwrap();
    let mut ctx = RuntimeContext::profile(&root.join("profile.toml")).unwrap();
    drop(ctx.admit(&[]).unwrap());
    let mut board = ctx.open_existing().unwrap();
    let mut receiver = RuntimeContext::legacy(&root.join("api")).unwrap();
    let grants = [root.join("state")];
    for (resource, holder) in [
        ("turn:director", "orphan-hold:trn"),
        ("turn:director", "trn"),
        // Exercise the holder independently of the known resource prefixes.
        ("other", "orphan-hold:trn"),
    ] {
        board
            .conn()
            .execute(
                "INSERT INTO leases VALUES(?1,?2,'2099-01-01','2000-01-01')",
                [resource, holder],
            )
            .unwrap();
        assert!(receiver.admit(&grants).is_err());
        board.conn().execute("DELETE FROM leases", []).unwrap();
    }
    // Profiles have no implicit Director. Model an existing owned Build for handoff.
    assert!(board.instance("director").unwrap().is_none());
    assert_eq!(board.instance("boss").unwrap().unwrap().lifecycle, "active");
    board
        .create_build(
            "active",
            None,
            "main",
            "ab/active",
            root.join("api").to_str().unwrap(),
            None,
            5,
        )
        .unwrap();
    assert!(receiver.admit(&grants).is_err());
    let select = |repo: &str| {
        let mut c = profile(root);
        c.env("AB_BUILD", "active").args(["status", "--repo", repo]);
        c
    };
    ok(&mut select("api"));
    fail(&mut select("web"));
    assert!(!root.join("api/.autobuild").exists());
    board
        .conn()
        .execute_batch(
            "UPDATE builds SET status='merged';
             INSERT INTO build_finalizations(change_id,build_id,source,actor,sha_kind,target_branch,created_at)
             SELECT change_id,id,'local','user','merge',target_branch,'2026-01-01' FROM build_compat;",
        )
        .unwrap();
    assert!(receiver.admit(&grants).is_err());
    board
        .conn()
        .execute_batch("UPDATE build_finalizations SET completed_at='2026-01-02'")
        .unwrap();
    receiver.preflight(&grants).unwrap();
    board
        .conn()
        .execute_batch("DROP TABLE build_finalizations")
        .unwrap();
    receiver.admit(&grants).unwrap();
}

#[test]
fn legacy_launch_retries_transient_wal_and_refuses_persistent_damage() {
    let tmp = setup();
    let api = tmp.path().join("api");
    let mut ctx = RuntimeContext::legacy(&api).unwrap();
    drop(ctx.admit(&[]).unwrap());
    let wal = ctx.identity.state.join("board.db-wal");
    // Simulate the short interval after SQLite removes shared memory and
    // before it unlinks the WAL at the last connection's close.
    fs::write(&wal, []).unwrap();
    let mut cmd = ab(&api);
    thread::scope(|scope| {
        scope.spawn(|| {
            thread::sleep(Duration::from_millis(20));
            fs::remove_file(&wal).unwrap();
        });
        autobuild::context::legacy_child(&mut cmd, &api, &api).unwrap();
    });
    assert_eq!(
        cmd.get_envs()
            .find(|(name, _)| *name == "AB_BOARD_ID")
            .unwrap()
            .1
            .unwrap(),
        ctx.identity.id.as_str()
    );
    fs::write(&wal, []).unwrap();
    assert!(autobuild::context::legacy_child(&mut ab(&api), &api, &api).is_err());
    assert!(!ctx.identity.state.join("board.db-shm").exists());
}

#[test]
fn refused_first_run_leaves_ownership_untouched() {
    let tmp = setup();
    let r = tmp.path();
    let api = r.join("api");
    let owner = api.join(".git/autobuild-owner.json");
    fs::write(api.join(".gitignore"), "!/.autobuild\n").unwrap();
    let refused = |args: &[&str]| {
        let out = ab(&api)
            .args(["up", "--no-tui"])
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(!api.join(".autobuild").exists());
        String::from_utf8(out.stderr).unwrap()
    };
    assert!(refused(&[]).contains(".gitignore"));
    assert!(!owner.exists());
    assert!(!api.join(".git/autobuild-supervisor.lock").exists());
    let mut ctx = RuntimeContext::profile(&r.join("profile.toml")).unwrap();
    drop(ctx.admit(&[]).unwrap());
    let before = fs::read(&owner).unwrap();
    assert!(refused(&[]).contains("--handoff-from"));
    assert!(refused(&["--handoff-from", "../state"]).contains(".gitignore"));
    assert_eq!(fs::read(owner).unwrap(), before);
}

#[test]
fn invalid_restart_inputs_and_dangling_legacy_db_refuse_before_claim() {
    use std::os::unix::fs::symlink;
    let tmp = setup();
    let r = tmp.path();
    let record = r.join("record");
    symlink("missing", &record).unwrap();
    for (key, value) in [
        ("AB_RESTART_COUNT", "bad"),
        ("AB_RESTART_RECORD", record.to_str().unwrap()),
    ] {
        let out = profile(r)
            .args(["up", "--no-tui", "--handoff-from", "unused"])
            .env(key, value)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .to_lowercase()
                .contains("restart")
        );
    }
    fs::create_dir(r.join("api/.autobuild")).unwrap();
    symlink("missing", r.join("api/.autobuild/board.db")).unwrap();
    let mut ctx = RuntimeContext::profile(&r.join("profile.toml")).unwrap();
    assert!(ctx.admit(&[]).is_err());
    assert!(!r.join("state").exists());
    assert!(!r.join("api/.git/autobuild-owner.json").exists());
}

#[test]
fn named_interactive_session_blocks_checkout_handoff() {
    let tmp = setup();
    let root = tmp.path();
    let api = root.join("api");
    fs::write(api.join("autobuild.toml"), "base_branch='main'\n").unwrap();
    let mut checkout = RuntimeContext::legacy(&api).unwrap();
    drop(checkout.admit(&[]).unwrap());
    let mut board = checkout.open_existing().unwrap();
    assert!(
        board
            .acquire_lease("shop-lead:interactive", "session", 60)
            .unwrap()
    );
    let mut profile = RuntimeContext::profile(&root.join("profile.toml")).unwrap();
    let grants = [api.join(".autobuild")];
    let err = profile.admit(&grants).err().expect("handoff must fail");
    assert!(
        err.to_string().contains("prior Board has active work"),
        "{err}"
    );
    board
        .release_lease("shop-lead:interactive", Some("session"))
        .unwrap();
    drop(board);
    drop(profile.admit(&grants).unwrap());
}

fn plain() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for dir in ["notes", "admin", "bin"] {
        fs::create_dir(root.join(dir)).unwrap();
    }
    fs::write(root.join("notes/AGENTS.md"), "native notes").unwrap();
    fs::write(root.join("admin/CLAUDE.md"), "native admin").unwrap();
    fs::write(root.join("profile.toml"), recipe("```toml-assignments\n")).unwrap();
    let exe = root.join("bin/claude");
    fs::write(
        &exe,
        r#"#!/bin/sh
set -eu
log="$AB_BOARD_STATE/$AB_ACTOR"
test "$PWD" = "$AB_HOME"
test -z "${AB_REPO_ROOT-}${AB_REPO-}${AB_BUILD-}"
echo "$AB_TURN_ID $AB_ROLE $PWD $* ${AB_ASSIGNMENT_ID-}" >> "$log.calls"
cat AGENTS.md CLAUDE.md >> "$log.local" 2>/dev/null || true
cat > "$log.$AB_TURN_ID"
case "$AB_ACTOR" in
 helper:restart) if test -f "$AB_BOARD_STATE/pause"; then touch "$log.blocked"; sleep 60; fi ;;
 helper:block*) sleep 60 ;;
 helper:report) ab msg post general report ;;
 helper:fail) exit 1 ;;
 helper:audit) ;;
 helper:*) if test -e "$AB_BOARD_STATE/report-notes"; then ab msg post general "Read $(cat AGENTS.md)"; fi ;;
 sysadmin)
 if test -f "$AB_BOARD_STATE/delegate"; then
    rm "$AB_BOARD_STATE/delegate"
    ab spawn helper --dir ../notes --name child --prompt Check --reply-to general
    if test -f "$AB_BOARD_STATE/cancel-child"; then ab terminate helper:child; fi
 fi
 if ab spawn sysadmin --dir . --prompt clone --reply-to general; then touch "$log.bad"; fi
 ab msg post general checked
 ;;
 claude-*) ab msg post "dm-$AB_ACTOR" answered ;;
esac
touch "$log.done"
"#,
    )
    .unwrap();
    fs::set_permissions(exe, fs::Permissions::from_mode(0o755)).unwrap();
    tmp
}
fn plain_cmd(root: &Path) -> Command {
    let mut c = profile(root);
    c.env(
        "PATH",
        format!(
            "{}:{}",
            root.join("bin").display(),
            std::env::var("PATH").unwrap()
        ),
    );
    c
}
fn count(root: &Path, query: &str) -> i64 {
    autobuild::board::open_read_only(&root.join("state/board.db"))
        .unwrap()
        .query_row(query, [], |r| r.get(0))
        .unwrap()
}
fn spawn_helper(root: &Path, name: &str) -> Command {
    let mut c = profile(root);
    c.args([
        "spawn",
        "helper",
        "--dir",
        "notes",
        "--name",
        name,
        "--prompt",
        "Inspect",
        "--reply-to",
        "general",
    ]);
    c
}
#[test]
fn zero_checkout_cookbook() {
    let t = plain();
    let r = t.path();
    let mut up = Up::start(&mut plain_cmd(r), r);
    fs::write(r.join("state/report-notes"), "").unwrap();
    let mut lines = recipe("```sh-assignments\n").lines();
    let mut next = || ok(ab(r).args(lines.next().unwrap().split_whitespace().skip(1)));
    assert!(next().contains("helper:audit"));
    let generated = next();
    assert!(generated.starts_with("helper:") && !generated.contains("helper:audit"));
    up.wait(|_| {
        count(
            r,
            "SELECT count(*) FROM assignments WHERE result='succeeded'",
        ) == 2
    });
    let anonymous = generated.split_whitespace().next().unwrap();
    let board = autobuild::board::Board::open(&r.join("state/board.db")).unwrap();
    assert!(
        board
            .read_messages(Some("general"), None, None, 20)
            .unwrap()
            .iter()
            .any(|m| m.author == anonymous && m.body == "Read native notes")
    );
    fs::remove_file(r.join("state/report-notes")).unwrap();
    let detail: Value =
        serde_json::from_str(&inspection_recipe(r, "```sh-agents\n", 1, anonymous)).unwrap();
    assert_eq!(detail["address"], anonymous);
    assert!(
        detail["recent_turns"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["status"] == "completed")
    );
    let list = inspection_recipe(r, "```sh-agents\n", 0, "");
    assert!(list.contains(anonymous) && list.contains("helper:audit") && list.contains("sysadmin"));
    for args in [
        vec!["agent", "show", "helper"],
        vec!["dm", "open", "helper"],
        vec!["dm", "archive", "helper"],
        vec!["timer", "list", "--target", "helper"],
        vec!["terminate", "helper"],
    ] {
        let out = profile(r).args(&args).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && err.contains(anonymous) && err.contains("helper:audit"),
            "{args:?} {err}"
        );
    }
    assert_eq!(count(r, "SELECT count(*) FROM channels WHERE kind='dm'"), 0);
    assert!(
        ok(profile(r).args(["ui", "--dump-frame", "80x24", "--keys", "A"])).contains(anonymous)
    );
    assert!(next().contains("dm-helper-audit"));
    next();
    next();
    up.wait(|_| {
        count(
            r,
            "SELECT count(*) FROM turn_runs WHERE actor='helper:audit' AND ended_at IS NOT NULL",
        ) >= 3
    });
    assert!(next().contains("helper:audit"));
    next();
    up.wait(|s| s.matches("supervisor ready").count() >= 2);
    next();
    fail(&mut spawn_helper(r, "audit"));
    fail(profile(r).args(["msg", "post", "general", "@helper:audit"]));
    assert_eq!(
        count(
            r,
            "SELECT count(*) FROM messages WHERE author='system' AND body LIKE 'Assignment helper:audit:%'"
        ),
        1
    );
    for table in ["builds", "specialist_jobs", "tickets"] {
        assert_eq!(count(r, &format!("SELECT count(*) FROM {table}")), 0);
    }
    assert_eq!(
        count(r, "SELECT count(*) FROM instances WHERE kind='director'"),
        0
    );
    assert_eq!(
        count(
            r,
            "SELECT count(*) FROM wakes WHERE target_instance_id IS NULL"
        ),
        0
    );
    assert!(
        fs::read_to_string(r.join("state/helper:audit.local"))
            .unwrap()
            .contains("native notes")
    );
    assert!(!r.join("notes/.git").exists() && !r.join("notes/.autobuild").exists());
    up.stop()
}
#[test]
fn profile_contacts_and_home_drift() {
    let t = plain();
    let r = t.path();
    let mut up = Up::start(&mut plain_cmd(r), r);
    for args in [
        &["msg", "post", "general", "@sysadmin @helper"][..],
        &["dm", "open", "helper"],
        &["inbox", "--actor", "helper"],
        &[
            "timer", "set", "--in", "5s", "--target", "helper", "--note", "x",
        ],
        &[
            "spawn",
            "sysadmin",
            "--dir",
            ".",
            "--prompt",
            "clone",
            "--reply-to",
            "general",
        ],
        &["dm", "new", "claude", "--dir", "profile.toml"],
    ] {
        fail(plain_cmd(r).args(args));
    }
    assert_eq!(count(r, "SELECT count(*) FROM messages"), 0);
    fs::rename(r.join("admin"), r.join("original")).unwrap();
    fs::create_dir(r.join("admin")).unwrap();
    ok(profile(r).args(["msg", "post", "general", "@sysadmin inspect"]));
    ok(profile(r).args(["msg", "post", "intake", "@sysadmin inspect"]));
    assert!(ok(profile(r).arg("status")).contains("replaced"));
    assert!(ok(profile(r).args(["agent", "show", "sysadmin"])).contains("replaced"));
    up.stop();
    up = Up::start(&mut plain_cmd(r), r);
    ok(&mut spawn_helper(r, "report"));
    up.wait(|_| {
        count(
            r,
            "SELECT count(*) FROM assignments WHERE result='succeeded'",
        ) == 1
    });
    assert_eq!(
        count(
            r,
            "SELECT count(*) FROM messages WHERE author='helper:report' AND author_turn_id IS NOT NULL"
        ),
        1
    );
    assert_eq!(
        count(
            r,
            "SELECT count(*) FROM messages WHERE body LIKE 'Assignment helper:report:%'"
        ),
        0
    );
    assert!(!r.join("state/sysadmin.calls").exists());
    fs::remove_dir(r.join("admin")).unwrap();
    fs::rename(r.join("original"), r.join("admin")).unwrap();
    up.wait(|_| r.join("state/sysadmin.done").exists());
    assert!(!r.join("state/sysadmin.bad").exists());
    assert_eq!(
        count(r, "SELECT count(*) FROM turn_runs WHERE actor='sysadmin'"),
        1
    );
    assert_eq!(
        count(r, "SELECT count(*) FROM messages WHERE body='checked'"),
        1
    );
    ok(plain_cmd(r).args(["dm", "new", "claude", "--dir", "notes"]));
    ok(profile(r).args(["msg", "post", "dm-claude-1", "@helper"]));
    up.wait(|_| r.join("state/claude-1.done").exists());
    assert!(ok(profile(r).args(["msg", "read", "dm-claude-1"])).contains("answered"));
    up.stop()
}
#[test]
fn profile_capacity_termination_and_failure() {
    let t = plain();
    let r = t.path();
    let mut up = Up::start(&mut plain_cmd(r), r);
    ok(&mut spawn_helper(r, "block"));
    up.wait(|_| r.join("state/helper:block.calls").exists());
    ok(&mut spawn_helper(r, "fail"));
    ok(&mut spawn_helper(r, "queued"));
    ok(profile(r).args(["terminate", "helper:queued"]));
    ok(profile(r).args(["msg", "post", "general", "@sysadmin test"]));
    up.wait(|_| r.join("state/sysadmin.done").exists());
    assert!(!r.join("state/helper:fail.calls").exists());
    ok(profile(r).args(["terminate", "helper:block"]));
    up.wait(|_| count(r, "SELECT count(*) FROM assignments WHERE result='failed'") == 1);
    assert_eq!(
        count(
            r,
            "SELECT count(*) FROM assignments WHERE result='cancelled' AND state='terminated'"
        ),
        2
    );
    assert_eq!(
        count(
            r,
            "SELECT count(*) FROM turn_runs WHERE outcome_cause='terminated'"
        ),
        1
    );
    assert_eq!(
        count(r, "SELECT count(*) FROM wakes WHERE target='director'"),
        0
    );
    up.stop()
}

#[test]
fn managed_requester_and_atomic_admission() {
    let t = plain();
    let r = t.path();
    let mut up = Up::start(&mut plain_cmd(r), r);
    fs::write(r.join("state/delegate"), "").unwrap();
    ok(profile(r).args(["msg", "post", "general", "@sysadmin delegate"]));
    up.wait(|_| count(r,"SELECT count(*) FROM wakes WHERE reason='assignment_done' AND target_instance_id='sysadmin' AND status='done'")==1);
    assert_eq!(
        count(
            r,
            "SELECT count(*) FROM assignments WHERE requester_instance_id='sysadmin'"
        ),
        1
    );
    ok(profile(r).args(["dm", "open", "helper:child"]));
    for channel in ["dm-helper-child", "absent"] {
        fail(profile(r).args([
            "spawn",
            "helper",
            "--dir",
            "notes",
            "--prompt",
            "x",
            "--reply-to",
            channel,
        ]));
    }
    fail(spawn_helper(r, "bad").args(["--thread", "99999"]));
    fail(spawn_helper(r, "bad").arg("--force"));
    fail(spawn_helper(r, "bad").env("AB_ACTOR", "sysadmin"));
    let mut board = autobuild::board::Board::open(&r.join("state/board.db")).unwrap();
    board
        .add_instance_alias("helper:child", "helper:alias")
        .unwrap();
    fail(&mut spawn_helper(r, "alias"));
    assert_eq!(count(r, "SELECT count(*) FROM assignments"), 1);
    ok(profile(r).args(["msg", "post", "dm-helper-child", "follow-up"]));
    up.wait(|_| {
        count(
            r,
            "SELECT count(*) FROM turn_runs WHERE actor='helper:child' AND ended_at IS NOT NULL",
        ) == 2
    });
    assert_eq!(
        count(
            r,
            "SELECT count(*) FROM wakes WHERE reason='assignment_done'"
        ),
        1
    );
    up.stop();
}

#[test]
fn symlinked_assignments_and_chats_never_follow_replacement() {
    use std::os::unix::fs::symlink;
    let t = plain();
    let r = t.path();
    let link = r.join("link");
    symlink("notes", &link).unwrap();
    let up = Up::start(&mut plain_cmd(r), r);
    up.stop();
    ok(profile(r).args([
        "spawn",
        "helper",
        "--dir",
        "link",
        "--name",
        "linked",
        "--prompt",
        "Inspect",
        "--reply-to",
        "general",
    ]));
    ok(plain_cmd(r).args(["dm", "new", "claude", "--dir", "link"]));
    let chat: Value =
        serde_json::from_str(&ok(profile(r).args(["agent", "show", "claude-1", "--json"])))
            .unwrap();
    assert_eq!(chat["home"], r.join("notes").to_str().unwrap());
    assert_eq!(chat["requested"], link.to_str().unwrap());
    assert!(chat["build_id"].is_null());
    assert!(!r.join("notes/.git").exists());
    fs::remove_file(&link).unwrap();
    symlink("missing", &link).unwrap();
    fail(plain_cmd(r).args(["dm", "new", "claude", "--dir", "link"]));
    fail(profile(r).args([
        "spawn",
        "helper",
        "--dir",
        "link",
        "--prompt",
        "Inspect",
        "--reply-to",
        "general",
    ]));
    ok(profile(r).args(["msg", "post", "dm-claude-1", "hello"]));
    fs::remove_file(&link).unwrap();
    symlink("admin", &link).unwrap();
    let mut up = Up::start(&mut plain_cmd(r), r);
    assert_eq!(
        count(
            r,
            "SELECT count(*) FROM instance_home_pins WHERE hold IS NOT NULL"
        ),
        2
    );
    assert_eq!(count(r, "SELECT count(*) FROM turn_runs"), 0);
    fs::remove_file(&link).unwrap();
    symlink("notes", &link).unwrap();
    up.wait(|_| {
        count(
            r,
            "SELECT count(*) FROM turn_runs WHERE outcome='succeeded'",
        ) == 2
    });
    assert_eq!(
        count(
            r,
            "SELECT count(*) FROM instance_home_pins WHERE hold IS NOT NULL"
        ),
        0
    );
    up.stop();
}

#[test]
fn source_skill_thread_timeout_and_role_breaker() {
    let t = plain();
    let r = t.path();
    let config = r.join("profile.toml");
    let text = fs::read_to_string(&config)
        .unwrap()
        .replace("1800", "1")
        .replace(
            "instantiable = true",
            "instantiable = true\nskill = 'private/instructions.md'\nmax_turns_per_hour = 1",
        );
    fs::write(&config, text).unwrap();
    for path in ["private", "notes/private"] {
        fs::create_dir(r.join(path)).unwrap();
    }
    fs::write(r.join("private/instructions.md"), "selected-source").unwrap();
    fs::write(r.join("notes/private/instructions.md"), "decoy").unwrap();
    let mut up = Up::start(&mut plain_cmd(r), r);
    ok(profile(r).args(["msg", "post", "general", "parent"]));
    ok(spawn_helper(r, "report").args(["--thread", "1"]));
    up.wait(|_| {
        count(
            r,
            "SELECT count(*) FROM assignments WHERE result='succeeded'",
        ) == 1
    });
    assert_eq!(
        count(
            r,
            "SELECT count(*) FROM messages WHERE author='system' AND thread_id=1"
        ),
        1
    );
    let call = fs::read_to_string(r.join("state/helper:report.calls")).unwrap();
    let turn = call.split_whitespace().next().unwrap();
    let prompt = fs::read_to_string(r.join(format!("state/helper:report.{turn}"))).unwrap();
    assert!(
        prompt.contains("selected-source")
            && prompt.contains("Inspect")
            && prompt.contains("--thread 1")
            && !prompt.contains("decoy")
    );
    assert_eq!(
        fs::read_to_string(r.join("notes/private/instructions.md")).unwrap(),
        "decoy"
    );
    ok(&mut spawn_helper(r, "block"));
    up.wait(|_| {
        count(
            r,
            "SELECT count(*) FROM role_circuit_breakers WHERE role='helper' AND paused",
        ) == 1
    });
    ok(profile(r).args(["role", "resume", "helper"]));
    up.wait(|_| {
        count(
            r,
            "SELECT count(*) FROM assignments WHERE result='timed_out'",
        ) == 1
    });
    assert_eq!(
        count(r, "SELECT count(*) FROM wakes WHERE target='director'"),
        0
    );
    up.stop();
}

#[test]
fn profile_cap_reload_and_invalid_snapshot() {
    let t = plain();
    let r = t.path();
    let path = r.join("profile.toml");
    let original = fs::read_to_string(&path).unwrap();
    let mut up = Up::start(&mut plain_cmd(r), r);
    ok(&mut spawn_helper(r, "block"));
    up.wait(|_| r.join("state/helper:block.calls").exists());
    ok(&mut spawn_helper(r, "second"));
    fs::write(&path, original.replace("turns = 1", "turns = 0")).unwrap();
    up.wait(|s| s.contains("keeping previous profile"));
    assert!(!r.join("state/helper:second.calls").exists());
    fs::write(&path, original.replace("turns = 1", "turns = 2")).unwrap();
    up.wait(|_| r.join("state/helper:second.done").exists());
    ok(profile(r).args(["terminate", "helper:block"]));
    up.wait(|_| {
        count(
            r,
            "SELECT count(*) FROM assignments WHERE state='terminated'",
        ) == 1
    });
    up.stop();
}

#[test]
fn interrupted_assignment_resumes_once_in_its_original_home() {
    let t = plain();
    let r = t.path();
    let mut up = Up::start(&mut plain_cmd(r), r);
    fs::write(r.join("state/pause"), "").unwrap();
    ok(&mut spawn_helper(r, "restart"));
    up.wait(|_| r.join("state/helper:restart.blocked").exists());
    up.stop();
    assert_eq!(
        count(
            r,
            "SELECT count(*) FROM assignments WHERE completed_at IS NOT NULL"
        ),
        0
    );
    fs::remove_file(r.join("state/pause")).unwrap();
    fs::rename(r.join("notes"), r.join("saved")).unwrap();
    let mut up = Up::start(&mut plain_cmd(r), r);
    assert_eq!(
        count(
            r,
            "SELECT count(*) FROM instance_home_pins WHERE hold IS NOT NULL"
        ),
        1
    );
    fs::rename(r.join("saved"), r.join("notes")).unwrap();
    up.wait(|_| {
        count(
            r,
            "SELECT count(*) FROM assignments WHERE result='succeeded'",
        ) == 1
    });
    assert_eq!(
        count(
            r,
            "SELECT count(*) FROM turn_runs a JOIN turn_runs b ON a.resumed_from_turn_id=b.id WHERE a.instance_id=b.instance_id AND a.runner_session_id=b.runner_session_id"
        ),
        1
    );
    let helper: Value = serde_json::from_str(&ok(profile(r).args([
        "agent",
        "show",
        "helper:restart",
        "--json",
    ])))
    .unwrap();
    assert_eq!(helper["recent_turns"].as_array().unwrap().len(), 2);
    assert_eq!(helper["result"], "succeeded");
    assert_eq!(
        count(
            r,
            "SELECT count(*) FROM messages WHERE body LIKE 'Assignment helper:restart:%'"
        ),
        1
    );
    up.stop();
}

#[test]
fn missing_before_admission_and_changed_declaration_are_refused() {
    let t = plain();
    let r = t.path();
    fs::rename(r.join("admin"), r.join("saved")).unwrap();
    fail(profile(r).args(["up", "--no-tui"]));
    assert!(!r.join("state/board.db").exists());
    std::os::unix::fs::symlink("saved", r.join("admin")).unwrap();
    let up = Up::start(&mut plain_cmd(r), r);
    up.stop();
    fs::remove_file(r.join("admin")).unwrap();
    assert!(ok(profile(r).arg("status")).contains("missing home"));
    fail(profile(r).arg("doctor"));
    let path = r.join("profile.toml");
    fs::write(
        &path,
        fs::read_to_string(&path)
            .unwrap()
            .replace("home = \"admin\"", "home = \"saved\""),
    )
    .unwrap();
    fail(profile(r).arg("status"));
    fail(profile(r).args(["up", "--no-tui"]));
}

#[test]
fn stopped_profile_reconciles_roles_without_rebinding_homes() {
    let t = plain();
    let r = t.path();
    let path = r.join("profile.toml");
    let initial = fs::read_to_string(&path).unwrap();
    Up::start(&mut plain_cmd(r), r).stop();
    let changed = initial
        .replace("inline.roles.sysadmin", "inline.roles.operator")
        .replace("home = \"admin\"", "home = \"extra\"");
    fs::write(&path, changed).unwrap();
    fail(profile(r).args(["up", "--no-tui"]));
    fs::create_dir(r.join("extra")).unwrap();
    Up::start(&mut plain_cmd(r), r).stop();
    assert_eq!(
        count(
            r,
            "SELECT count(*) FROM instances WHERE (id='sysadmin' AND lifecycle='disabled') OR (id='operator' AND lifecycle='active')"
        ),
        2
    );
    fs::write(
        &path,
        initial.replace("home = \"admin\"", "home = \"notes\""),
    )
    .unwrap();
    fail(profile(r).args(["up", "--no-tui"]));
    fs::write(&path, initial).unwrap();
    Up::start(&mut plain_cmd(r), r).stop();
    assert_eq!(
        count(
            r,
            "SELECT count(*) FROM instances WHERE id='sysadmin' AND lifecycle='active'"
        ),
        1
    );
}

#[test]
fn managed_default_accepts_canonical_home_only_while_symlink_matches_pin() {
    use std::os::unix::fs::symlink;
    let t = plain();
    let r = t.path();
    fs::rename(r.join("admin"), r.join("saved")).unwrap();
    symlink("saved", r.join("admin")).unwrap();
    let up = Up::start(&mut plain_cmd(r), r);
    let ctx = RuntimeContext::profile(&r.join("profile.toml")).unwrap();
    let child = |name: &str| {
        let home = r.join(name).canonicalize().unwrap();
        let mut c = ab(&home);
        ctx.identity.child(home, None).apply(&mut c);
        c.arg("status");
        c
    };
    ok(&mut child("saved"));
    fs::remove_file(r.join("admin")).unwrap();
    symlink("notes", r.join("admin")).unwrap();
    for dir in ["saved", "notes"] {
        fail(&mut child(dir));
    }
    up.stop();
}

#[test]
fn profile_ticket_validate_uses_bound_board_and_ignores_origin_layout() {
    let tmp = setup();
    let root = tmp.path();
    let path = root.join("profile.toml");
    let adapter =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_ticket_adapter.py");
    fs::write(
        &path,
        format!(
            r#"{}
[inline.trackers.local]
source = "local"
[inline.trackers.external]
source = "command"
namespace = "external"
command = ["python3", "{}", "--state-file", "external.json"]
"#,
            recipe("```toml-live\n"),
            adapter.display()
        ),
    )
    .unwrap();
    fs::write(root.join("autobuild.toml"), "unrelated_key = true").unwrap();
    let mut ctx = RuntimeContext::profile(&path).unwrap();
    drop(ctx.admit(&[]).unwrap());
    let board = ctx.open_existing().unwrap();
    // Opening the bound Board should restore a missing default channel.
    board
        .conn()
        .execute("DELETE FROM channels WHERE id='merges'", [])
        .unwrap();
    let validate = |source: &str| -> Value {
        let out = ok(profile(root).args(["ticket", "validate", "--source", source, "--json"]));
        serde_json::from_str(&out).unwrap()
    };
    let local = validate("local");
    assert!(!autobuild::config::board_db_path(root).exists());
    assert!(board.get_channel("merges").unwrap().is_some());
    assert_eq!(local["warnings"], serde_json::json!([]));
    assert_eq!(
        validate("external")["warnings"],
        serde_json::json!(["fake adapter validation warning"])
    );
}

#[test]
fn cookbook_two_sources_one_watch_per_namespace() {
    let tmp = setup();
    let root = tmp.path();
    let adapter =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_ticket_adapter.py");
    let mut cfg = format!(
        "{}\n{}",
        recipe("```toml-live\n"),
        recipe("```toml-trackers\n")
    );
    for name in ["shop", "docs"] {
        cfg = cfg.replace(
            &format!("\"./{name}-tickets\""),
            &format!(
                "'python3','{}','--state-file','{name}.json','--trace-file','{name}.log'",
                adapter.display()
            ),
        );
        fs::write(
            root.join(format!("{name}.json")),
            r##"{"next_id":25,"ts_seq":100,"tickets":{}}"##,
        )
        .unwrap();
    }
    cfg.push_str(&format!(
        "\n[inline.trackers.api]\n{}",
        cfg.split_once("[inline.trackers.shop]")
            .unwrap()
            .1
            .split_once("[inline.trackers.docs]")
            .unwrap()
            .0
    ));
    fs::write(root.join("profile.toml"), cfg).unwrap();
    let mut up = Up::start(&mut profile(root), root);
    for name in ["shop", "docs"] {
        let out = ok(profile(root).args(["ticket", "create", name, "--source", name, "--json"]));
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["id"], "#25");
    }
    let output = profile(root)
        .args(["ticket", "show", "25"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("ambiguous"));
    let show = ok(profile(root).args(["ticket", "show", "25", "--source", "shop", "--json"]));
    let v: Value = serde_json::from_str(&show).unwrap();
    assert_eq!(v["ticket"]["title"], "shop");
    let link = v["ticket_ref"].as_str().unwrap();
    assert_eq!(
        show,
        ok(profile(root).args(["ticket", "show", link, "--json"]))
    );
    ok(profile(root).args(["ticket", "update", link, "--title", "changed"]));
    let ctx = RuntimeContext::profile(&root.join("profile.toml")).unwrap();
    let b = ctx.open_existing().unwrap();
    assert!(b.instance("director").unwrap().is_none());
    for name in ["shop", "docs"] {
        let lead = format!("{name}-lead");
        let wakes = b.list_pending_wakes(Some(&lead)).unwrap();
        assert_eq!(wakes.len(), 1, "{wakes:?}");
        let msg = b
            .read_messages(Some("intake"), None, None, 10)
            .unwrap()
            .into_iter()
            .find(|m| Some(m.id) == wakes[0].message_id)
            .unwrap();
        assert!(msg.body.contains(name));
        let (page, _) = b.delivery_page(&lead, "intake", 0, 10).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, msg.id);
        let inbox = ok(profile(root).args(["inbox", "--actor", &lead, "--json"]));
        let inbox: serde_json::Value = serde_json::from_str(&inbox).unwrap();
        assert_eq!(inbox["unread"][0]["messages"].as_array().unwrap().len(), 1);
        assert_eq!(inbox["unread"][0]["messages"][0]["id"], msg.id);
        assert_eq!(msg.body.contains(link), name == "shop");
        let log = root.join(format!("{name}.log"));
        up.wait(|_| {
            fs::read_to_string(&log)
                .unwrap_or_default()
                .contains("watch.start")
        });
        assert_eq!(
            fs::read_to_string(log)
                .unwrap()
                .matches("watch.start")
                .count(),
            1
        );
    }
    assert_eq!(b.list_tickets(None).unwrap().len(), 2);
    up.stop();
    let mut b = ctx.open_existing().unwrap();
    for t in b.list_tickets(None).unwrap() {
        let name = if t.title == "docs" { "docs" } else { "shop" };
        b.create_build_with_changes(
            autobuild::board::BuildCoordination {
                slug: name,
                ticket_id: Some(&t.id),
                lead_home: root,
                turns_budget: 10,
                owner: Some(&format!("{name}-lead")),
                inherited: None,
            },
            &[],
        )
        .unwrap();
    }
    let list: Value =
        serde_json::from_str(&ok(profile(root).args(["build", "list", "--json"]))).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 2);
    assert_eq!(list[0]["canonical_id"], list[1]["canonical_id"]);
    for k in [
        "source_id",
        "channel_id",
        "ticket_ref",
        "project_lead_address",
        "lead_address",
    ] {
        assert_ne!(list[0][k], list[1][k], "{k}");
    }
}

#[test]
fn two_checkout_bindings_for_one_tracker_share_identity() {
    let t = setup();
    let root = t.path();
    for (repo, tracker) in [("api", "Owner/Issues.git"), ("web", "owner/issues")] {
        fs::write(
            root.join(repo).join("autobuild.toml"),
            format!("[tickets]\nsource='github'\ngithub.repo='{tracker}'"),
        )
        .unwrap();
    }
    let file = root.join("profile.toml");
    fs::write(
        &file,
        r#"profile_version=1
state_dir='state'
[checkouts]
api='api'
web='web'
[imports.api]
checkout='api'
trackers.default='shop'
[imports.web]
checkout='web'
trackers.default='other'
"#,
    )
    .unwrap();
    let ctx = RuntimeContext::profile(&file).unwrap();
    let p = ctx.current();
    assert_eq!(
        p.trackers["shop"].source_id(),
        p.trackers["other"].source_id()
    );
    fs::write(
        root.join("web/autobuild.toml"),
        "[tickets]\nsource='github'\ngithub.repo='owner/issues'\nready_labels=['changed']",
    )
    .unwrap();
    assert!(RuntimeContext::profile(&file).is_err());
}

#[test]
fn equivalent_linear_bindings_resolve_the_same_sole_lead() {
    let tmp = setup();
    let path = tmp.path().join("profile.toml");
    fs::write(
        &path,
        format!(
            "{}{}",
            recipe("```toml-live\n"),
            r#"
[inline.roles.shop-lead]
kind = "project-lead"
home = "team"
[inline.trackers.api]
source = "linear"
namespace = "workspace"
linear.team_key = "eng"
[inline.trackers.web]
source = "linear"
namespace = "workspace"
linear.team_key = "ENG"
project_lead = "shop-lead"
"#
        ),
    )
    .unwrap();
    let ctx = RuntimeContext::profile(&path).unwrap();
    let trackers = &ctx.current().trackers;
    assert_eq!(trackers["api"].source_id(), trackers["web"].source_id());
    assert_eq!(
        ctx.current()
            .tracker_config("api")
            .unwrap()
            .1
            .tickets
            .project_lead
            .as_deref(),
        Some("shop-lead")
    );
}

#[test]
fn profile_roster_sync_only_on_startup_and_change() {
    use autobuild::supervisor::Supervisor;
    let tmp = setup();
    let path = tmp.path().join("profile.toml");
    let mut ctx = RuntimeContext::profile(&path).unwrap();
    let admission = ctx.admit(&[]).unwrap();
    let b = ctx.open_existing().unwrap();
    let mut sup = Supervisor::for_profile(ctx, admission);
    sup.startup().unwrap();
    assert!(b.instance("helper").unwrap().is_some());
    b.conn().execute_batch("CREATE TABLE sync_log(id TEXT);
        CREATE TRIGGER log_sync AFTER UPDATE ON instances BEGIN INSERT INTO sync_log VALUES(NEW.id); END;").unwrap();
    let count = || {
        b.conn()
            .query_row("SELECT count(*) FROM sync_log", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    sup.tick_once().unwrap();
    assert_eq!(count(), 0);
    let cfg = recipe("```toml-live\n");
    fs::write(&path, cfg.replace("Help maintain", "Please help maintain")).unwrap();
    sup.tick_once().unwrap();
    let after = count();
    assert!(after > 0);
    sup.tick_once().unwrap();
    assert_eq!(count(), after);
    sup.fenced_flag_for_tests()
        .store(true, std::sync::atomic::Ordering::SeqCst);
    fs::write(&path, cfg).unwrap();
    sup.tick_once().unwrap();
    assert_eq!(count(), after);
}

#[test]
fn profile_roster_sync_retries_unchanged_candidate_after_abort() {
    let tmp = setup();
    let path = tmp.path().join("profile.toml");
    let original = format!(
        r#"{}
[runtime]
max_concurrent_turns=2
[inline.channels.feedback]
responder="helper"
description="before"
[inline.hooks.check]
events=["message.general"]
command="true"
"#,
        recipe("```toml-live\n")
    );
    fs::write(&path, &original).unwrap();
    let mut ctx = RuntimeContext::profile(&path).unwrap();
    let admission = ctx.admit(&[]).unwrap();
    let b = ctx.open_existing().unwrap();
    let mut sup = autobuild::supervisor::Supervisor::for_profile(ctx, admission);
    sup.startup().unwrap();
    b.conn()
        .execute_batch(
            "DELETE FROM channels WHERE id='feedback'; CREATE TABLE synced(id TEXT);
        CREATE TRIGGER track_sync AFTER UPDATE ON instances BEGIN INSERT INTO synced VALUES(NEW.id); END;
        CREATE TRIGGER reject_sync AFTER UPDATE ON instances
        BEGIN SELECT RAISE(ABORT, 'injected sync failure'); END;",
        )
        .unwrap();
    let edited = original
        .replace("Help maintain", "Please help maintain")
        .replace("turns=2", "turns=1")
        .replace("before", "after")
        .replace("command=\"true\"", "command=\"echo check\"");
    fs::write(&path, edited).unwrap();
    let error = sup.tick_once().unwrap_err();
    assert!(
        format!("{error:#}").contains("injected sync failure"),
        "{error:#}"
    );
    let synced = || {
        b.conn()
            .query_row("SELECT count(*) FROM synced", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    assert_eq!(synced(), 0);
    assert!(b.get_channel("feedback").unwrap().is_none());
    b.conn().execute_batch("DROP TRIGGER reject_sync").unwrap();
    sup.tick_once().unwrap();
    assert!(synced() > 0);
    assert!(b.get_channel("feedback").unwrap().is_some());
    b.conn()
        .execute_batch(
            "CREATE TRIGGER unexpected_sync BEFORE UPDATE ON instances
        BEGIN SELECT RAISE(ABORT, 'duplicate sync'); END;",
        )
        .unwrap();
    sup.tick_once().unwrap();
}

fn planning_profile() -> tempfile::TempDir {
    let tmp = plain();
    let root = tmp.path();
    fs::create_dir(root.join("research")).unwrap();
    let adapter =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_ticket_adapter.py");
    fs::write(
        root.join("shop.json"),
        r#"{"next_id":25,"ts_seq":100,"tickets":{}}"#,
    )
    .unwrap();
    fs::write(
        root.join("profile.toml"),
        format!(
            r#"{}
[inline.roles.owner]
kind="project-lead"
home="admin"
[inline.roles.lead]
kind="build-lead"
assignment_only=true
instantiable=true
runner="claude"
prompt="Coordinate this ticket."
[inline.trackers.shop]
source="command"
namespace="shop"
command=["python3","{}","--state-file","shop.json"]
"#,
            recipe("```toml-assignments\n"),
            adapter.display()
        ),
    )
    .unwrap();
    tmp
}

#[test]
fn independent_intake_selects_root_owner_and_inherits_on_children() {
    let tmp = planning_profile();
    let root = tmp.path();
    let config = root.join("profile.toml");
    let roles = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        roles.replace(r#"allow = ["spawn"]"#, r#"allow = ["spawn", "builds"]"#),
    )
    .unwrap();
    fs::write(
        root.join("bin/claude"),
        r#"#!/bin/sh
set -eu
cat >/dev/null
test "$AB_ROLE" = sysadmin || exit 0
if ab build start 25 2>"$AB_BOARD_STATE/rejected"; then exit 1; fi
ab build start 25 --project-lead owner --json > "$AB_BOARD_STATE/parent.json"
ab build start 26 --json > "$AB_BOARD_STATE/child.json"
touch "$AB_BOARD_STATE/finished"
"#,
    )
    .unwrap();
    let mut ctx = RuntimeContext::profile(&config).unwrap();
    drop(ctx.admit(&[]).unwrap());
    ok(profile(root).args(["ticket", "create", "Parent", "--kind", "node"]));
    ok(profile(root).args(["ticket", "create", "Child", "--parent", "25"]));
    ok(profile(root).args(["msg", "post", "general", "@sysadmin start"]));
    let mut up = Up::start(&mut plain_cmd(root), root);
    up.wait(|_| root.join("state/finished").exists());
    assert!(
        fs::read_to_string(root.join("state/rejected"))
            .unwrap()
            .contains("independent intake must select --project-lead")
    );
    for path in ["state/parent.json", "state/child.json"] {
        let build: Value = serde_json::from_slice(&fs::read(root.join(path)).unwrap()).unwrap();
        assert_eq!(build["project_lead_instance_id"], "owner");
    }
    up.stop();
}

#[test]
fn planning_lead_without_repositories_survives_restart() {
    let tmp = planning_profile();
    let root = tmp.path();
    fs::write(
        root.join("bin/claude"),
        r#"#!/bin/sh
set -eu
test "$AB_ROLE" = lead
test "$PWD" = "$AB_HOME"
test -z "${AB_REPO_ROOT-}${AB_REPO-}${AB_BUILD_BRANCH-}${AB_TARGET_BRANCH-}"
cat > "$AB_BOARD_STATE/$AB_BUILD.prompt"
ab msg read "$AB_BUILD" | grep 'Build started'
if AB_BUILD=wrong ab msg post "$AB_BUILD" forged; then exit 2; fi
if AB_TURN_ID=bad ab msg post "$AB_BUILD" forged; then exit 3; fi
if AB_REPO=default AB_REPO_ROOT="$PWD" ab msg post "$AB_BUILD" forged; then exit 4; fi
ab msg post "$AB_BUILD" "Planning from $PWD"
"#,
    )
    .unwrap();
    let mut ctx = RuntimeContext::profile(&root.join("profile.toml")).unwrap();
    drop(ctx.admit(&[]).unwrap());
    for title in ["First", "Second"] {
        ok(profile(root).args(["ticket", "create", title]));
    }
    fail(profile(root).args(["build", "start", "25", "--target", "main"]));
    fail(profile(root).args(["build", "start", "25", "--lead-dir", "missing"]));
    let start = ok(profile(root).args([
        "--source",
        "shop",
        "build",
        "start",
        "25",
        "--plan-first",
        "--lead-dir",
        "./research",
        "--json",
    ]));
    let v: Value = serde_json::from_str(&start).unwrap();
    assert_eq!(v["change_count"], 0);
    assert_eq!(v["completion_mode"], "explicit");
    assert_eq!(v["lead_home"], root.join("research").to_str().unwrap());
    assert_eq!(v["project_lead_instance_id"], "owner");
    assert!(v["branch"].is_null() && v["verify_status"].is_null());
    fail(profile(root).args(["build", "start", "25"]));
    let second: Value =
        serde_json::from_str(&ok(profile(root).args(["build", "start", "26", "--json"]))).unwrap();
    assert_eq!(second["lead_home"], root.join("admin").to_str().unwrap());
    fs::rename(root.join("research"), root.join("saved")).unwrap();
    fs::create_dir(root.join("research")).unwrap();
    let mut up = Up::start(&mut plain_cmd(root), root);
    let replies = || {
        count(
            root,
            "SELECT count(*) FROM messages WHERE body LIKE 'Planning from %'",
        )
    };
    up.wait(|_| replies() == 1);
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM instance_home_pins WHERE hold IS NOT NULL"
        ),
        1
    );
    fs::remove_dir(root.join("research")).unwrap();
    fs::rename(root.join("saved"), root.join("research")).unwrap();
    up.wait(|_| replies() == 2);
    up.stop();
    Up::start(&mut plain_cmd(root), root).stop();
    assert_eq!(replies(), 2);
    assert_eq!(
        count(root, "SELECT count(*) FROM messages WHERE body='forged'"),
        0
    );
    assert_eq!(
        count(root, "SELECT count(*) FROM instances WHERE kind='lead'"),
        2
    );
    assert_eq!(count(root, "SELECT count(*) FROM changes"), 0);
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM leases WHERE holder LIKE 'build:%'"
        ),
        2
    );
    let prompt =
        fs::read_to_string(root.join(format!("state/{}.prompt", v["slug"].as_str().unwrap())))
            .unwrap();
    assert!(prompt.contains("Planning only") && prompt.contains("Coordinate this ticket."));
    assert!(!root.join(".git").exists());
}

fn shop() -> (tempfile::TempDir, String) {
    shop_with_coders(0)
}
fn shop_with_coders(cap: usize) -> (tempfile::TempDir, String) {
    shop_fixture(cap, false)
}
fn cookbook_profile(private: bool, cap: usize) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let tmp = plain();
    let root = tmp.path();
    let team = root.join("shop");
    fs::create_dir_all(team.join("instructions")).unwrap();
    fs::write(
        team.join("instructions/coder.md"),
        "Follow the selected checkout instructions.",
    )
    .unwrap();
    fs::write(team.join("team.toml"), recipe("```toml-shop\n")).unwrap();
    let tag = if private {
        "```toml-private\n"
    } else {
        "```toml-shop-binding\n"
    };
    fs::write(
        root.join("profile.toml"),
        recipe(tag).replace(
            "max_concurrent_turns = 2",
            &format!("max_concurrent_turns = {cap}"),
        ),
    )
    .unwrap();
    let executable = |file: PathBuf, script: String| {
        fs::write(&file, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
    };
    for (name, dir) in [("shop", team.as_path()), ("docs", root)] {
        fs::write(
            dir.join("tickets.json"),
            r#"{"next_id":25,"ts_seq":100,"tickets":{}}"#,
        )
        .unwrap();
        executable(
            dir.join(format!("{name}-tickets")),
            format!(
                "exec python3 '{}/tests/fixtures/fake_ticket_adapter.py' --state-file tickets.json --trace-file '{}/updates.trace' \"$@\"",
                env!("CARGO_MANIFEST_DIR"),
                root.display()
            ),
        );
    }
    for name in ["api", "web", "mobile", "docs"] {
        let dir = root.join(name);
        fs::create_dir(&dir).unwrap();
        support::init_quiet_git_repo(&dir);
        fixture_git(&dir, &["config", "user.name", "Test"]);
        fixture_git(&dir, &["config", "user.email", "test@example.org"]);
        executable(
            dir.join(format!("setup-{name}")),
            format!("echo {name} >> marker"),
        );
        executable(
            dir.join(format!("check-{name}")),
            format!("echo checking-{name}\ntest ! -f broken"),
        );
        fs::write(dir.join("AGENTS.md"), name).unwrap();
        fixture_git(&dir, &["add", "."]);
        fixture_git(&dir, &["commit", "-qm", "initial"]);
    }
    tmp
}

fn shop_fixture(cap: usize, terminal: bool) -> (tempfile::TempDir, String) {
    if terminal {
        return start_shop(cookbook_profile(false, cap.max(1)), true);
    }
    let tmp = planning_profile();
    let root = tmp.path();
    let file = root.join("profile.toml");
    let mut config = fs::read_to_string(&file).unwrap();
    if cap > 0 {
        config = config.replace(
            "max_concurrent_turns = 1",
            &format!("max_concurrent_turns = {cap}"),
        );
        config.push_str(
            r#"
[inline.roles.coder]
kind="specialist"
assignment_only=true
instantiable=true
write_access=true
runner="claude"
prompt="Follow the selected checkout instructions."
"#,
        );
    }
    config.push_str("\n[checkouts]\napi='api'\nweb='web'\nmobile='mobile'\n");
    for repo in ["api", "web", "mobile"] {
        let path = root.join(repo);
        fs::create_dir(&path).unwrap();
        support::init_quiet_git_repo(&path);
        fixture_git(&path, &["config", "user.name", "Test"]);
        fixture_git(&path, &["config", "user.email", "test@example.org"]);
        fixture_git(&path, &["commit", "--allow-empty", "-qm", "initial"]);
        config.push_str(&format!("\n[inline.repos.{repo}]\nbase_branch='main'\n[inline.repos.{repo}.commands]\nsetup='echo {repo} >> marker'\n[inline.repos.{repo}.verify]\ncommands=['echo {repo}']\n"));
    }
    fs::write(&file, config).unwrap();
    start_shop(tmp, false)
}

fn start_shop(tmp: tempfile::TempDir, terminal: bool) -> (tempfile::TempDir, String) {
    let root = tmp.path();
    let file = root.join("profile.toml");
    let mut ctx = RuntimeContext::profile(&file).unwrap();
    drop(ctx.admit(&[]).unwrap());
    ok(profile(root).args(["--source", "shop", "ticket", "create", "Shop"]));
    let mut start = profile(root);
    start.args([
        "--source",
        "shop",
        "build",
        "start",
        "25",
        "--plan-first",
        "--json",
    ]);
    if terminal {
        start.args(["--slug", "shop"]);
    }
    let start: Value = serde_json::from_str(&ok(&mut start)).unwrap();
    assert_eq!(start["change_count"], 0);
    (tmp, start["slug"].as_str().unwrap().into())
}
#[test]
fn shop_named_worktrees_preserve_coordination_and_external_edits() {
    let (tmp, b) = shop();
    let root = tmp.path();
    let cmd = || {
        let mut c = profile(root);
        c.env("XDG_STATE_HOME", root.join("xdg")).arg("--json");
        c
    };
    let list = || {
        serde_json::from_str::<Value>(&ok(cmd().args(["worktree", "list", "--build", &b]))).unwrap()
    };
    assert_eq!(list(), serde_json::json!({"changes":[],"pending":[]}));
    fail(cmd().args(["worktree", "create", "bad", "--build", &b]));
    let api: Value = serde_json::from_str(&ok(cmd().args([
        "--repo", "api", "worktree", "create", "api", "--build", &b, "--base", "main", "--target",
        "main",
    ])))
    .unwrap();
    assert_eq!(list()["changes"], serde_json::json!([api["change"]]));
    ok(cmd()
        .env("AB_BUILD", &b)
        .args(["--repo", "web", "worktree", "create", "web"]));
    let pair = list();
    for (idx, name) in ["api", "web"].iter().enumerate() {
        let c = &pair["changes"][idx];
        assert_eq!(c["repo"], *name);
        assert_eq!(c["base_sha"], c["head_sha"]);
        let dir = Path::new(c["worktree_path"].as_str().unwrap());
        assert!(dir.starts_with(root.join("xdg")));
        assert_eq!(
            fs::read_to_string(dir.join("marker")).unwrap(),
            format!("{name}\n")
        );
        assert!(!root.join(name).join(".autobuild").exists());
    }
    let mobile = root.join("mobile");
    fixture_git(
        &mobile,
        &["worktree", "add", "-b", "feature", "../mobile-wt"],
    );
    fixture_git(&mobile, &["commit", "-qm", "advance", "--allow-empty"]);
    let wt = root.join("mobile-wt");
    fs::write(wt.join("file"), "staged").unwrap();
    fixture_git(&wt, &["add", "file"]);
    fs::write(wt.join("file"), "edited").unwrap();
    fs::write(wt.join("untracked"), "keep").unwrap();
    let before = fixture_git(&wt, &["status", "--porcelain"]);
    for (repo, path) in [("web", "./mobile-wt"), ("mobile", "./mobile")] {
        fail(cmd().args([
            "--repo", repo, "worktree", "register", "mobile", "--path", path, "--build", &b,
        ]));
    }
    ok(cmd().args([
        "--repo",
        "mobile",
        "worktree",
        "register",
        "mobile",
        "--path",
        "./mobile-wt",
        "--build",
        &b,
    ]));
    let all = list();
    let changes = all["changes"].as_array().unwrap();
    assert_eq!(changes.len(), 3);
    assert_eq!(changes[0], api["change"]);
    assert_eq!(changes[2], pair["changes"][1]);
    assert!(changes[1]["base"].is_null() && changes[1]["base_sha"].is_null());
    assert_eq!(changes[1]["owns_worktree"], false);
    assert_eq!(before, fixture_git(&wt, &["status", "--porcelain"]));
    assert!(!mobile.join(".autobuild").exists());
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM builds WHERE completion_mode='explicit' AND status='active'"
        ),
        1
    );
    assert_eq!(count(root, "SELECT count(*) FROM build_channels"), 1);
    fs::remove_dir_all(wt).unwrap();
    assert_eq!(list(), all);
}

#[test]
fn shop_plain_home_lead_can_add_but_cannot_dismiss() {
    let (tmp, b) = shop();
    let root = tmp.path();
    fs::write(
        root.join("bin/claude"),
        r#"#!/bin/sh
set -eu
cat >/dev/null
test "$PWD" = "$AB_HOME"
test -z "${AB_REPO-}${AB_REPO_ROOT-}"
export XDG_STATE_HOME="$AB_BOARD_STATE/xdg"
if AB_TURN_ID=stale ab --repo api worktree create api; then exit 2; fi
ab --repo api worktree create api
ab --repo web worktree create web
if AB_TURN_ID=stale ab --repo api verify --change api; then exit 4; fi
if ab --repo web verify --change api; then exit 5; fi
if ab verify; then exit 6; fi
# Setup leaves an untracked marker. The receipt must be dirty.
ab --repo api --json verify --change api >"$AB_BOARD_STATE/verify.json" || test $? = 1
if ab worktree dismiss api --attempt stale 2>"$AB_BOARD_STATE/denied"; then exit 3; fi
ab --json worktree list >"$AB_BOARD_STATE/lead-list"
touch "$AB_BOARD_STATE/finished"
"#,
    )
    .unwrap();
    let mut up = Up::start(&mut plain_cmd(root), root);
    up.wait(|_| root.join("state/finished").exists());
    up.stop();
    assert!(
        fs::read_to_string(root.join("state/denied"))
            .unwrap()
            .contains("permission denied")
    );
    let list: Value =
        serde_json::from_slice(&fs::read(root.join("state/lead-list")).unwrap()).unwrap();
    assert_eq!(list["changes"].as_array().unwrap().len(), 2);
    assert_eq!(list["changes"][0]["build"], b);
    let receipt: Value =
        serde_json::from_slice(&fs::read(root.join("state/verify.json")).unwrap()).unwrap();
    assert_eq!(receipt["clean"], false);
    assert_eq!(receipt["passed"], true);
    assert_eq!(list["changes"][0]["verify_receipt_id"], receipt["id"]);
    assert_eq!(count(root, "SELECT count(*) FROM verify_receipts"), 1);
    let db = autobuild::board::Board::open(&root.join("state/board.db")).unwrap();
    db.conn().execute_batch("CREATE TRIGGER interrupt AFTER UPDATE OF phase ON change_intents WHEN NEW.phase='setup_running' BEGIN UPDATE leases SET expires_at='2000' WHERE holder=NEW.token; END;").unwrap();
    fail(profile(root).env("XDG_STATE_HOME", root.join("xdg")).args([
        "--repo", "mobile", "worktree", "create", "mobile", "--build", &b,
    ]));
    let pending: Value = serde_json::from_str(&ok(
        profile(root).args(["--json", "worktree", "list", "--build", &b])
    ))
    .unwrap();
    let p = &pending["pending"][0];
    let id = p["attempt"].as_str().unwrap();
    ok(profile(root).args([
        "worktree",
        "dismiss",
        "mobile",
        "--attempt",
        id,
        "--build",
        &b,
    ]));
    assert!(Path::new(p["worktree_path"].as_str().unwrap()).exists());
    assert_eq!(count(root, "SELECT count(*) FROM changes"), 2);
    assert_eq!(count(root, "SELECT count(*) FROM change_intents"), 0);
}

#[test]
fn profile_worktree_requires_the_named_change_schema() {
    let tmp = setup();
    let file = tmp.path().join("profile.toml");
    let mut ctx = RuntimeContext::profile(&file).unwrap();
    drop(ctx.admit(&[]).unwrap());
    ctx.open_existing()
        .unwrap()
        .conn()
        .execute_batch("DROP TABLE change_intents")
        .unwrap();
    let result = profile(tmp.path())
        .args(["worktree", "list", "--build", "unknown"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("up to upgrade this Board"));
}

#[test]
fn profile_hook_can_inspect_but_cannot_mutate_worktrees() {
    let (tmp, slug) = shop();
    let root = tmp.path();
    let file = root.join("profile.toml");
    let mut config = fs::read_to_string(&file).unwrap();
    config.push_str("\n[inline.hooks.check]\nevents=['message.general']\ncommand='true'\n");
    fs::write(&file, config).unwrap();
    let mut ctx = RuntimeContext::profile(&file).unwrap();
    drop(ctx.admit(&[]).unwrap());
    let hook = ctx.hook_child("check").unwrap();
    let cmd = |args: &[&str]| {
        let mut c = ab(root);
        hook.apply(&mut c);
        c.env("AB_HOOK", "check")
            .env("XDG_STATE_HOME", root.join("xdg"));
        if args[0] != "dismiss" {
            c.args(["--repo", "api"]);
        }
        c.arg("worktree").args(args).args(["--build", &slug]);
        c
    };
    ok(&mut cmd(&["list"]));
    for args in [
        &["create", "bad"][..],
        &["register", "bad", "--path", "api"],
        &["dismiss", "bad", "--attempt", "stale"],
    ] {
        let out = cmd(args).output().unwrap();
        assert!(
            !out.status.success()
                && String::from_utf8_lossy(&out.stderr).contains("permission denied: hook"),
            "{out:?}"
        );
    }
}

#[test]
fn concurrent_shop_coders_share_a_budget_and_report_independently() {
    let (tmp, b) = start_shop(cookbook_profile(false, 2), false);
    let root = tmp.path();
    let state = root.join("state");
    let db = autobuild::board::Board::open(&state.join("board.db")).unwrap();
    db.conn()
        .execute("UPDATE wakes SET status='done'", [])
        .unwrap();
    for name in ["api", "web"] {
        ok(profile(root)
            .env("XDG_STATE_HOME", root.join("xdg"))
            .args(["--repo", name, "worktree", "create", name, "--build", &b]));
    }
    let build = db.get_build_by_slug(&b).unwrap().unwrap();
    fail(profile(root).args(["spawn", "coder", "--build", &b, "--prompt", "ambiguous"]));
    for (name, prompt) in [("api", "Edit API"), ("web", "Edit web")] {
        let change = db.get_change(&build.id, name).unwrap().unwrap();

        let args = [
            "spawn", "coder", "--build", &b, "--change", name, "--prompt", prompt, "--json",
        ];
        let j: Value = serde_json::from_str(&ok(profile(root).args(args))).unwrap();
        let a: Value = serde_json::from_str(&ok(profile(root).args([
            "agent",
            "show",
            j["instance_id"].as_str().unwrap(),
            "--json",
        ])))
        .unwrap();
        assert_eq!(a["change_id"], change.id);
        assert_eq!(a["home"], change.worktree_path);
        assert_eq!(j["change_id"], change.id);
        assert_eq!(j["build_id"], build.id);
        assert_eq!(
            j["instance_id"],
            format!("coder:{}", j["id"].as_str().unwrap())
        );
        fail(profile(root).args(args));
    }
    fs::write(
        root.join("bin/claude"),
        r#"#!/bin/sh
set -eu
if test "$AB_ROLE" != coder; then cat >/dev/null; exit 0; fi
s=$AB_BOARD_STATE
cat > "$s/$AB_REPO.prompt"
test "$PWD" = "$AB_HOME"
test "$(cat AGENTS.md)" = "$AB_REPO"
test "$(git branch --show-current)" = "$AB_BUILD_BRANCH"
test "$AB_TARGET_BRANCH" = main
if AB_CHANGE_ID=wrong ab msg post "$AB_BUILD" forged; then exit 2; fi
if test "$AB_REPO" = api; then git switch --detach; ab msg post "$AB_BUILD" '@lead progress'; fi
touch "$s/$AB_REPO.started"
while ! test -e "$s/$AB_REPO.release"; do sleep .05; done
"#,
    )
    .unwrap();
    let mut up = Up::start(&mut plain_cmd(root), root);
    up.wait(|_| state.join("api.started").exists() && state.join("web.started").exists());
    assert_eq!(
        count(
            root,
            "SELECT count(distinct instance_id) FROM specialist_jobs WHERE status='running'"
        ),
        2
    );
    assert_eq!(count(root, "SELECT turns_used FROM builds"), 2);
    assert_eq!(
        count(root, "SELECT count(*) FROM wakes WHERE status!='done'"),
        0
    );
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM messages WHERE body='@lead progress' AND author_instance_id IS NOT NULL AND author_turn_id IS NOT NULL"
        ),
        1
    );
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM leases WHERE resource LIKE 'worktree-write:physical:%'"
        ),
        2
    );
    for (idx, name) in ["api", "web"].iter().enumerate() {
        let prompt = fs::read_to_string(state.join(format!("{name}.prompt"))).unwrap();
        let c = db.get_change(&build.id, name).unwrap().unwrap();
        for fact in [&c.id, &c.worktree_path, &c.branch, &c.checkout_path] {
            assert!(prompt.contains(fact), "{prompt}");
        }
        assert!(prompt.contains("Follow the selected checkout instructions."));
        fs::write(state.join(format!("{name}.release")), "").unwrap();
        up.wait(|_|count(root,"SELECT count(distinct specialist_job_id) FROM wakes WHERE reason='specialist_done'")==idx as i64+1);
        assert_eq!(
            count(
                root,
                "SELECT count(*) FROM specialist_jobs WHERE status='running'"
            ),
            1 - idx as i64
        );
    }
    up.stop();
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM wakes w JOIN messages m ON w.message_id=m.id WHERE w.reason='specialist_done' AND m.author='system'"
        ),
        1
    );
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM leases WHERE resource LIKE 'worktree-write:%'"
        ),
        0
    );
}

#[test]
fn shop_separate_home_survives_restart_and_cannot_bypass_last_slot() {
    let (tmp, b) = shop_with_coders(1);
    let root = tmp.path();
    let state = root.join("state");
    let db = autobuild::board::Board::open(&state.join("board.db")).unwrap();
    db.conn()
        .execute_batch("UPDATE wakes SET status='done'; UPDATE builds SET turns_budget=2;")
        .unwrap();
    for name in ["api", "web"] {
        ok(profile(root)
            .env("XDG_STATE_HOME", root.join("xdg"))
            .args(["--repo", name, "worktree", "create", name, "--build", &b]));
    }
    let spawn = |name: &str| {
        let mut cmd = profile(root);
        cmd.args(["spawn", "coder", "--build", &b, "--change", name]);
        cmd
    };
    fail(spawn("foreign").args(["--prompt", "bad"]));
    ok(spawn("api").args(["--dir", "notes", "--prompt", "inspect api"]));
    fs::write(
        root.join("bin/claude"),
        r#"#!/bin/sh
set -eu
s=$AB_BOARD_STATE
cat > "$s/$AB_TURN_ID.prompt"
test "$AB_ROLE" = coder
test "$PWD" = "$AB_HOME"
test -z "${AB_REPO-}${AB_REPO_ROOT-}"
test -n "$AB_CHANGE_ID"
ab msg post "$AB_BUILD" "checked separate home"
if test -z "${AB_RESUME_SESSION_ID-}"; then
 touch "$s/began"
 sleep 100
fi
touch "$s/resumed"
"#,
    )
    .unwrap();
    let mut up = Up::start(&mut plain_cmd(root), root);
    up.wait(|_| state.join("began").exists());
    up.stop();
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM specialist_jobs WHERE retry_mode='resume' AND status='queued'"
        ),
        1
    );
    ok(spawn("web").args(["--prompt", "edit web"]));
    fs::rename(root.join("notes"), root.join("saved")).unwrap();
    fs::create_dir(root.join("notes")).unwrap();
    // Both targets drift before dispatch. Only the restored one can claim the last slot.
    let web = db
        .list_changes(&db.get_build_by_slug(&b).unwrap().unwrap().id)
        .unwrap()
        .pop()
        .unwrap();
    let path = Path::new(&web.worktree_path);
    fs::rename(path, root.join("old-web")).unwrap();
    let mut up = Up::start(&mut plain_cmd(root), root);
    up.wait(|_| {
        count(
            root,
            "SELECT count(*) FROM instance_home_pins WHERE hold IS NOT NULL",
        ) == 2
    });
    fs::remove_dir(root.join("notes")).unwrap();
    fs::rename(root.join("saved"), root.join("notes")).unwrap();
    up.wait(|_| state.join("resumed").exists());
    up.wait(|_| {
        count(
            root,
            "SELECT count(*) FROM specialist_jobs WHERE status='completed'",
        ) == 1
    });
    fs::rename(root.join("old-web"), path).unwrap();
    up.wait(|_| {
        count(
            root,
            "SELECT count(*) FROM builds WHERE status='blocked' AND turns_used=2",
        ) == 1
    });
    up.stop();
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM specialist_jobs WHERE status='queued' AND turn_id IS NULL"
        ),
        1
    );
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM wakes WHERE reason='specialist_done'"
        ),
        1
    );
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM turn_runs t JOIN turn_runs p ON t.resumed_from_turn_id=p.id WHERE t.instance_id=p.instance_id AND t.runner_session_id=p.runner_session_id"
        ),
        1
    );
}

#[test]
fn linked_writers_overlap_but_forced_duplicate_waits_through_detached_head() {
    let (tmp, b) = shop_with_coders(3);
    let root = tmp.path();
    let state = root.join("state");
    let mut db = autobuild::board::Board::open(&state.join("board.db")).unwrap();
    db.conn()
        .execute("UPDATE wakes SET status='done'", [])
        .unwrap();
    let build = db.get_build_by_slug(&b).unwrap().unwrap();
    for name in ["one", "two"] {
        ok(profile(root)
            .env("XDG_STATE_HOME", root.join("xdg"))
            .args(["--repo", "api", "worktree", "create", name, "--build", &b]));
    }
    for name in ["one", "two"] {
        ok(profile(root).args([
            "spawn", "coder", "--build", &b, "--change", name, "--prompt", "edit",
        ]));
    }
    ok(profile(root).args([
        "spawn", "coder", "--build", &b, "--change", "one", "--force", "--prompt", "again",
    ]));
    let one = db.get_change(&build.id, "one").unwrap().unwrap();
    let two = db.get_change(&build.id, "two").unwrap().unwrap();
    assert_eq!(one.repository_id, two.repository_id);
    fs::write(
        root.join("bin/claude"),
        r#"#!/bin/sh
set -eu
cat >/dev/null
if test "$AB_ROLE" != coder; then exit 0; fi
s=$AB_BOARD_STATE
if ! mkdir "$s/$AB_CHANGE_ID"; then
    test -f "$s/release"
    touch "$s/duplicate"
    exit 0
fi
while ! test -f "$s/release"; do sleep .05; done
"#,
    )
    .unwrap();
    let mut up = Up::start(&mut plain_cmd(root), root);
    up.wait(|_| state.join(&one.id).exists() && state.join(&two.id).exists());
    assert_eq!(count(root, "SELECT turns_used FROM builds"), 2);
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM specialist_jobs WHERE status='queued'"
        ),
        1
    );
    let path = Path::new(&one.worktree_path);
    fixture_git(path, &["switch", "--detach"]);
    db.refresh_homes().unwrap();
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM specialist_jobs JOIN instance_home_pins USING(instance_id) WHERE status='queued' AND hold LIKE '%branch changed%'"
        ),
        1
    );
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM specialist_jobs JOIN instance_home_pins USING(instance_id) WHERE status='running' AND hold IS NOT NULL"
        ),
        0
    );
    fixture_git(path, &["switch", &one.branch]);
    fs::write(state.join("release"), "").unwrap();
    up.wait(|_| {
        count(
            root,
            "SELECT count(*) FROM specialist_jobs WHERE status='completed'",
        ) == 3
    });
    assert!(state.join("duplicate").exists());
    up.stop();
}

#[test]
fn shop_landing_cookbook_and_repository_watches() -> anyhow::Result<()> {
    use serde_json::json;
    let tmp = planning_profile();
    let root = tmp.path();
    let file = root.join("profile.toml");
    let mut config = fs::read_to_string(&file)?;
    config.push_str("\n[checkouts]\napi='api'\nweb='web'\n");
    let adapter =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_forge_adapter.py");
    for repo in ["api", "web"] {
        let path = root.join(repo);
        fs::create_dir(&path)?;
        support::init_quiet_git_repo(&path);
        fixture_git(
            &path,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "--allow-empty",
                "-qm",
                "initial",
            ],
        );
        let command = json!([
            "python3",
            adapter,
            "--state-file",
            root.join(format!("{repo}.json")),
            "--trace-file",
            root.join(format!("{repo}.trace")),
            "--merge-mode",
            "queued"
        ]);
        config.push_str(&format!(
            "
[inline.repos.{repo}]
base_branch='main'
[inline.repos.{repo}.verify]
commands=['echo {repo}']
[inline.repos.{repo}.forge]
provider='command'
command={command}
"
        ));
    }
    fs::write(&file, config)?;
    let mut ctx = RuntimeContext::profile(&file)?;
    drop(ctx.admit(&[])?);
    let db = ctx.open_existing()?;
    ok(profile(root).args(["--source", "shop", "ticket", "create", "Shop"]));
    ok(profile(root).args([
        "--source",
        "shop",
        "build",
        "start",
        "25",
        "--slug",
        "shop",
        "--plan-first",
    ]));
    for repo in ["api", "web"] {
        ok(profile(root).env("XDG_STATE_HOME", root.join("xdg")).args([
            "--repo", repo, "worktree", "create", repo, "--build", "shop",
        ]));
    }
    let b = db.get_build_by_slug("shop")?.unwrap();
    let api = db.get_change(&b.id, "api")?.unwrap();
    let web = db.get_change(&b.id, "web")?.unwrap();
    let head = autobuild::git::head_sha(Path::new(&api.worktree_path))?;
    let state = root.join("api.json");
    let mut data = json!({"prs":{"42":{"number":42,"url":"https://example.org/api/pull/42",
        "title":"API","state":"open","head_branch":api.branch,"base_branch":"main",
        "head_sha":head,"mergeable":true,"merged":false}}});
    fs::write(&state, data.to_string())?;
    let section = COOKBOOK.split_once("## Landing named changes").unwrap().1;
    let run =
        |line: &str| ok(profile(root).args(line.strip_prefix("ab ").unwrap().split_whitespace()));
    for line in section
        .split("```sh\n")
        .nth(1)
        .unwrap()
        .split("```")
        .next()
        .unwrap()
        .lines()
    {
        run(line);
    }
    let queued = db.get_change(&b.id, "api")?.unwrap();
    assert_eq!(queued.landing_state, "queued");
    assert_eq!(queued.merge_approved_sha.as_deref(), Some(head.as_str()));
    let mut up = Up::start(&mut plain_cmd(root), root);
    for (repo, change) in [("api", &api), ("web", &web)] {
        let trace = root.join(format!("{repo}.trace"));
        up.wait(|_| {
            fs::read_to_string(&trace)
                .unwrap_or_default()
                .lines()
                .any(|line| {
                    let Ok(request) = serde_json::from_str::<Value>(line) else {
                        return false;
                    };
                    let tracked = &request["params"]["tracked"];
                    request["method"] == "watch.start"
                        && tracked.as_array().unwrap().len() == 1
                        && tracked[0]["build_id"] == change.id
                        && tracked[0]["branch"] == change.branch
                })
        });
    }
    up.stop();
    let pr = &mut data["prs"]["42"];
    pr["merged"] = json!(true);
    pr["state"] = json!("merged");
    pr["head_sha"] = json!("newer");
    pr["merge_commit_sha"] = json!("landed");
    fs::write(&state, data.to_string())?;
    let complete = section
        .split('`')
        .find(|s| s.starts_with("ab merge complete"))
        .unwrap();
    run(complete);
    run(complete); // reopens and verifies the signed journal
    let landed = db.get_change(&b.id, "api")?.unwrap();
    assert_eq!(landed.landing_state, "merged");
    assert_eq!(landed.pr_head_sha.as_deref(), Some("newer"));
    assert_eq!(landed.merge_approved_sha, None);
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM build_finalizations j JOIN evidence e ON e.kind='journal' AND e.subject=j.change_id WHERE j.source='merge_complete' AND j.approval_context_json='{}' AND j.merged_sha='landed' AND j.ticket_state='not_applicable'"
        ),
        1
    );
    assert_eq!(
        db.get_change(&b.id, "web")?.unwrap().landing_state,
        "active"
    );
    assert_ne!(db.get_build_by_slug("shop")?.unwrap().status, "merged");
    assert_ne!(
        db.get_ticket(b.ticket_id.as_deref().unwrap())?
            .unwrap()
            .status,
        "done"
    );
    Ok(())
}

fn shop_command(root: &Path, operation: &str) -> Command {
    let line = COOKBOOK
        .split('`')
        .find(|l| l.starts_with(&format!("ab build {operation} shop ")))
        .unwrap();
    let mut cmd = profile(root);
    cmd.arg("--json")
        .args(line.strip_prefix("ab ").unwrap().split_whitespace());
    cmd
}

#[test]
fn shop_partial_restart_and_terminal_replay() -> anyhow::Result<()> {
    for both in [false, true] {
        let tmp = cookbook_profile(false, 2);
        let root = tmp.path();
        ok(profile(root).args(["doctor", "--json"]));
        fs::write(
            root.join("bin/claude"),
            r#"#!/bin/sh
set -eu
cat >/dev/null
s=$AB_BOARD_STATE
case "$AB_ROLE" in
lead)
  for repo in api web mobile; do test "$(cat "../$repo/AGENTS.md")" = "$repo"; done
  if ! test -e "$s/investigated"; then
    ab msg post "$AB_BUILD" "Checked api web mobile. Mobile already compatible."
    touch "$s/investigated"
  fi ;;
coder)
  test "$PWD" = "$AB_HOME"
  test "$(cat AGENTS.md)" = "$AB_REPO"
  echo "$PWD $AB_CHANGE_ID" > "$s/$AB_REPO.running"
  until test -e "$s/release"; do sleep .05; done
  echo compatible > contract
  git add contract
  git commit -qm "$AB_REPO"
  ;;
esac
"#,
        )?;
        let (tmp, slug) = start_shop(tmp, true);
        let root = tmp.path();
        let mut supervisor = Up::start(&mut plain_cmd(root), root);
        supervisor.wait(|_| root.join("state/investigated").exists());
        assert_eq!(slug, "shop");
        let db = autobuild::board::Board::open(&root.join("state/board.db"))?;
        let build = db.get_build_by_slug(&slug)?.unwrap();
        let inspect = |state: &str| {
            let start = Instant::now();
            while db.get_active_lease("supervisor").unwrap().is_some()
                && (count(
                    root,
                    "SELECT count(*) FROM wakes WHERE target='lead:shop' AND status IN ('pending','running')",
                ) != 0
                    || count(
                        root,
                        "SELECT count(*) FROM turn_runs WHERE ended_at IS NULL",
                    ) != 0)
            {
                assert!(
                    start.elapsed() < Duration::from_secs(12),
                    "unsettled {state}"
                );
                thread::sleep(Duration::from_millis(30));
            }
            let list: Value =
                serde_json::from_str(&inspection_recipe(root, "```sh-inspection\n", 0, ""))
                    .unwrap();
            assert_eq!(list.as_array().unwrap().len(), 1);
            let show: Value =
                serde_json::from_str(&inspection_recipe(root, "```sh-inspection\n", 1, ""))
                    .unwrap();
            let b = &show["build"];
            assert_eq!(b["delivery"]["state"], state, "{b}");
            assert_eq!(b["delivery"], list[0]["delivery"]);
            assert_eq!(b["project_lead_address"], "shop-lead");
            assert_eq!(b["lead_address"], "lead:shop");
            assert_eq!(b["channel_id"], show["channel"]["id"]);
            assert_eq!(b["canonical_id"], "#25");
            assert!(b["source_id"].is_string());
            let text = ok(profile(root).args(["build", "show", "shop"]));
            assert!(text.contains(state));
            if state != "planning" {
                let api = &b["changes"][0];
                assert_eq!(api["verify_status"], "passed", "{state}");
                assert_eq!(api["evidence"]["integrity"], "valid");
                assert_eq!(api["evidence"]["stale"], false);
                assert_eq!(api, &list[0]["changes"][0]);
                let receipt = api["evidence"]["receipt_id"].as_str().unwrap();
                assert!(
                    text.contains(&format!("verification passed · receipt {receipt}")),
                    "{text}"
                );
            }
            let status: Value =
                serde_json::from_str(&ok(profile(root).args(["status", "--all"]))).unwrap();
            assert_eq!(status["activity"]["builds"][0], list[0]);
            let frame = inspection_recipe(root, "```sh-inspection\n", 2, "");
            assert!(frame.contains(state), "{frame}");
            let narrow = ok(profile(root).args(["ui", "--dump-frame", "80x24", "--keys", "I"]));
            assert!(narrow.contains(state), "{narrow}");
            b.clone()
        };
        assert_eq!(inspect("planning")["changes"], serde_json::json!([]));
        ok(profile(root).args(["dm", "open", "shop-lead"]));
        ok(profile(root).args(["dm", "archive", "shop-lead"]));
        let create = |name: &str| {
            ok(profile(root).env("XDG_STATE_HOME", root.join("xdg")).args([
                "--repo", name, "worktree", "create", name, "--build", "shop",
            ]));
            let wt = PathBuf::from(
                db.get_change(&build.id, name)
                    .unwrap()
                    .unwrap()
                    .worktree_path,
            );
            fixture_git(&wt, &["add", "marker"]);
            fixture_git(&wt, &["commit", "-qm", name]);
            wt
        };
        let mobile = autobuild::git::head_sha(&root.join("mobile"))?;
        let api = create("api");
        let web = both.then(|| create("web"));
        if both {
            for name in ["api", "web"] {
                ok(profile(root).args([
                    "spawn", "coder", "--build", "shop", "--change", name, "--prompt", "Edit",
                ]));
            }
            supervisor.wait(|_| {
                ["api", "web"]
                    .iter()
                    .all(|n| root.join(format!("state/{n}.running")).exists())
            });
            for name in ["api", "web"] {
                let c = db.get_change(&build.id, name)?.unwrap();
                assert_eq!(
                    fs::read_to_string(root.join(format!("state/{name}.running")))?.trim(),
                    format!("{} {}", c.worktree_path, c.id)
                );
            }
            fs::write(root.join("state/release"), "")?;
            supervisor.wait(|_| {
                count(
                    root,
                    "SELECT count(*) FROM wakes WHERE reason='specialist_done'",
                ) == 2
            });
        }
        let review = |api: &Path, web: &Path| -> anyhow::Result<()> {
            if both {
                assert_eq!(
                    fs::read(api.join("contract"))?,
                    fs::read(web.join("contract"))?
                );
            }
            for path in [api, web] {
                assert_eq!(fixture_git(path, &["status", "--porcelain"]), "");
            }
            let joint = format!(
                "Reviewed and checked API {} with web {} and mobile {mobile}",
                autobuild::git::head_sha(api)?,
                autobuild::git::head_sha(web)?
            );
            ok(profile(root).args(["msg", "post", &slug, &joint]));
            Ok(())
        };
        let verify = |name: &str| {
            let receipt: Value = serde_json::from_str(&ok(
                profile(root).args(["verify", "--build", "shop", "--change", name, "--json"])
            ))
            .unwrap();
            assert_eq!(receipt["repo"], name);
            assert!(
                fs::read_to_string(receipt["log_file"].as_str().unwrap())
                    .unwrap()
                    .contains(&format!("checking-{name}"))
            );
            let change = db.get_change(&build.id, name).unwrap().unwrap();
            assert_eq!(change.verify_receipt_id.as_deref(), receipt["id"].as_str());
        };
        let approve = |name: &str| {
            let response: Value = serde_json::from_str(&ok(profile(root).args([
                "merge", "approve", "shop", "--change", name, "--local", "--json",
            ])))
            .unwrap();
            assert_eq!(response["repo"], name);
            assert_eq!(response["change"], name);
            assert_eq!(response["target_branch"], "main");
        };
        verify("api");
        if both {
            // The API pass cannot authorize web, even on the same ticket.
            fail(profile(root).args(["merge", "approve", "shop", "--change", "web", "--local"]));
            verify("web");
            review(&api, web.as_ref().unwrap())?;
        }
        inspect("in_progress");
        approve("api");
        assert!(api.exists());
        inspect(if both {
            "partial"
        } else {
            "awaiting_completion"
        });
        fail(profile(root).args(["verify", "--build", "shop", "--change", "api"]));
        fs::write(api.join("dirty"), "unverified")?;
        let dirty: Value =
            serde_json::from_str(&ok(profile(root).args(["build", "show", "shop", "--json"])))?;
        assert_eq!(dirty["build"]["changes"][0]["verify_status"], "stale");
        fs::remove_file(api.join("dirty"))?;
        let original = autobuild::git::head_sha(&root.join("api"))?;
        let web = web.unwrap_or_else(|| create("web"));
        fs::write(web.join("broken"), "bad")?;
        fixture_git(&web, &["add", "broken"]);
        fixture_git(&web, &["commit", "-qm", "broken"]);
        if both {
            // The previously accepted web revision has moved.
            fail(profile(root).args(["merge", "approve", "shop", "--change", "web", "--local"]));
        }
        fail(profile(root).args(["verify", "--build", "shop", "--change", "web"]));
        fail(&mut shop_command(root, "complete"));
        supervisor.stop();
        Up::start(&mut plain_cmd(root), root).stop();
        let partial = inspect("partial");
        assert_eq!(
            partial["delivery"]["summary"],
            "api landed, web verification failed"
        );
        assert_eq!(partial["changes"][0]["repo"], "api");
        assert!(partial["changes"][0]["merged_sha"].is_string());
        for args in [
            vec!["merge", "approve", "shop"],
            vec![
                "--repo", "api", "merge", "approve", "shop", "--change", "web",
            ],
        ] {
            fail(profile(root).args(args));
        }
        let refusal = profile(root)
            .args([
                "merge", "approve", "shop", "--change", "web", "--local", "--json",
            ])
            .output()?;
        assert!(!refusal.status.success());
        let err = String::from_utf8(refusal.stderr)?;
        assert!(
            err.contains("change web · repo web") && err.contains("target main"),
            "{err}"
        );
        approve("api");
        assert_eq!(original, autobuild::git::head_sha(&root.join("api"))?);
        assert_eq!(count(root, "SELECT count(*) FROM build_finalizations"), 1);
        fixture_git(&web, &["rm", "broken"]);
        fixture_git(&web, &["commit", "-qm", "repaired"]);
        verify("web");
        review(&root.join("api"), &web)?;
        assert_eq!(fs::read_to_string(root.join("api/marker"))?.trim(), "api");
        assert_eq!(fs::read_to_string(web.join("marker"))?.trim(), "web");
        assert_eq!(
            fixture_git(&root.join("mobile"), &["status", "--porcelain"]),
            ""
        );
        approve("web");
        inspect("awaiting_completion");
        assert_eq!(
            count(
                root,
                "SELECT count(*) FROM tickets WHERE status='in_progress'"
            ),
            1
        );
        assert_eq!(
            count(
                root,
                "SELECT count(*) FROM leases WHERE resource LIKE 'ticket:%'"
            ),
            1
        );
        assert!(api.exists() && web.exists());
        let killed = shop_command(root, "complete")
            .env("AB_TEST_FINALIZE_ABORT_AT", "after_cleanup")
            .output()?;
        assert!(!killed.status.success());
        assert!(!api.exists() && web.exists());
        db.conn().execute(
            "UPDATE leases SET expires_at='2000' WHERE resource='finalize:shop'",
            [],
        )?;
        let mut up = Up::start(&mut plain_cmd(root), root);
        up.wait(|_| {
            count(
                root,
                "SELECT count(*) FROM build_terminals WHERE completed_at IS NOT NULL",
            ) == 1
        });
        up.stop();
        assert!(!web.exists());
        assert_eq!(mobile, autobuild::git::head_sha(&root.join("mobile"))?);
        assert!(db.get_change(&build.id, "mobile")?.is_none());
        inspect("completed");
        for _ in 0..2 {
            let result: Value = serde_json::from_str(&ok(&mut shop_command(root, "complete")))?;
            assert_eq!(result["effects_pending"], false);
            assert_eq!(result["landed"].as_array().unwrap().len(), 2);
        }
        approve("api");
        ok(profile(root).args(["merge", "complete", "shop", "--change", "web"]));
        fail(&mut shop_command(root, "abort"));
        assert_eq!(
            count(
                root,
                "SELECT count(*) FROM leases WHERE resource LIKE 'ticket:%'"
            ),
            0
        );
        assert_eq!(
            count(root, "SELECT count(*) FROM tickets WHERE status='done'"),
            1
        );
        assert_eq!(
            count(root, "SELECT ticket_attempts FROM build_terminals"),
            1
        );
        assert_eq!(
            count(
                root,
                "SELECT count(*) FROM messages WHERE channel_id='general' AND body LIKE '%completed by%'"
            ),
            1
        );
    }
    Ok(())
}

#[test]
fn shop_abort_quiesces_web_after_api_lands() -> anyhow::Result<()> {
    let (tmp, b) = shop_fixture(1, true);
    let root = tmp.path();
    let state = root.join("state");
    let db = autobuild::board::Board::open(&state.join("board.db"))?;
    for name in ["api", "web"] {
        ok(profile(root)
            .env("XDG_STATE_HOME", root.join("xdg"))
            .args(["--repo", name, "worktree", "create", name, "--build", &b]));
    }
    ok(profile(root).args(["merge", "complete", &b, "--change", "api", "--force"]));
    db.conn().execute("UPDATE wakes SET status='done'", [])?;
    fs::write(
        root.join("bin/claude"),
        "#!/bin/sh\ncat >/dev/null\nif test \"$AB_ROLE\" = coder; then touch \"$AB_BOARD_STATE/running\"; sleep 60; fi\n",
    )?;
    ok(profile(root).args([
        "spawn", "coder", "--build", &b, "--change", "web", "--prompt", "edit",
    ]));
    let mut up = Up::start(&mut plain_cmd(root), root);
    up.wait(|_| state.join("running").exists());
    let result: Value = serde_json::from_str(&ok(&mut shop_command(root, "abort")))?;
    assert_eq!(result["landed"][0]["name"], "api");
    assert_eq!(result["effects_pending"], true);
    up.wait(|_| {
        count(
            root,
            "SELECT count(*) FROM build_terminals WHERE completed_at IS NOT NULL",
        ) == 1
    });
    up.stop();
    Up::start(&mut plain_cmd(root), root).stop();
    let history: Value =
        serde_json::from_str(&ok(profile(root).args(["build", "list", "--all", "--json"])))?;
    assert_eq!(history[0]["delivery"]["state"], "aborted");
    assert_eq!(history[0]["delivery"]["landed"], 1);
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM turn_runs WHERE outcome_cause='build-aborted'"
        ),
        1
    );
    assert_eq!(count(root, "SELECT count(*) FROM specialist_jobs"), 1);
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM changes WHERE landing_state='merged'"
        ),
        1
    );
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM changes WHERE landing_state='aborted'"
        ),
        1
    );
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM terminal_cleanup WHERE state='done'"
        ),
        2
    );
    assert_eq!(
        count(root, "SELECT count(*) FROM tickets WHERE status='ready'"),
        1
    );
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM messages WHERE channel_id='general' AND body LIKE '%Landed api%'"
        ),
        1
    );
    fail(&mut shop_command(root, "abort"));
    Ok(())
}

#[test]
fn shop_coordination_crash_boundary() -> anyhow::Result<()> {
    for (point, writes) in [
        ("after_commit", 1),
        ("before_ticket_publish", 2),
        ("after_ticket", 1),
    ] {
        let (tmp, _) = shop_fixture(0, true);
        let root = tmp.path();
        let db = autobuild::board::Board::open(&root.join("state/board.db"))?;
        let updates = || {
            fs::read_to_string(root.join("updates.trace"))
                .unwrap()
                .lines()
                .filter(|s| *s == "ticket.update")
                .count()
        };
        let before = updates();
        let out = shop_command(root, "complete")
            .env("AB_TEST_FINALIZE_ABORT_AT", point)
            .output()?;
        assert!(!out.status.success());
        assert_eq!(
            count(
                root,
                "SELECT count(*) FROM build_terminals WHERE completed_at IS NULL"
            ),
            1
        );
        assert_eq!(count(root, "SELECT count(*) FROM build_finalizations"), 0);
        fail(&mut shop_command(root, "abort"));
        db.conn().execute(
            "UPDATE leases SET expires_at='2000' WHERE resource='finalize:shop'",
            [],
        )?;
        let mut a = shop_command(root, "complete")
            .stdout(Stdio::null())
            .spawn()?;
        ok(&mut shop_command(root, "complete"));
        assert!(a.wait()?.success());
        assert_eq!(updates() - before, writes);
        assert_eq!(
            count(
                root,
                "SELECT count(*) FROM build_terminals WHERE completed_at IS NOT NULL AND ticket_attempts=1"
            ),
            1
        );
        assert_eq!(
            count(
                root,
                "SELECT count(*) FROM messages WHERE channel_id='general' AND body LIKE '%completed by%'"
            ),
            1
        );
    }
    Ok(())
}

#[test]
fn shop_abort_preserves_replaced_tree_and_external_branch() -> anyhow::Result<()> {
    let (tmp, b) = shop_fixture(0, true);
    let root = tmp.path();
    let db = autobuild::board::Board::open(&root.join("state/board.db"))?;
    ok(profile(root)
        .env("XDG_STATE_HOME", root.join("xdg"))
        .args(["--repo", "api", "worktree", "create", "api", "--build", &b]));
    let build = db.get_build_by_slug(&b)?.unwrap();
    let change = db.single_change(&build.id)?;
    let path = Path::new(&change.worktree_path);
    fs::rename(path, root.join("saved"))?;
    fs::create_dir(path)?;
    fs::copy(root.join("saved/.git"), path.join(".git"))?;
    fs::write(path.join("mine"), "replacement")?;
    fixture_git(
        &root.join("web"),
        &["worktree", "add", "-b", "external", "../external"],
    );
    ok(profile(root).args([
        "--repo", "web", "worktree", "register", "web", "--build", &b, "--path", "external",
    ]));
    let out: Value = serde_json::from_str(&ok(&mut shop_command(root, "abort")))?;
    assert!(out["warnings"].to_string().contains("replaced worktree"));
    assert!(path.join("mine").exists() && root.join("external/.git").exists());
    assert!(autobuild::git::branch_exists(
        &root.join("api"),
        &change.branch
    )?);
    assert!(autobuild::git::branch_exists(
        &root.join("web"),
        "external"
    )?);
    Ok(())
}

#[test]
fn shop_notices_replay_skips_settled_tracker_steps() -> anyhow::Result<()> {
    let (tmp, _) = shop_fixture(0, true);
    let root = tmp.path();
    let db = autobuild::board::Board::open(&root.join("state/board.db"))?;
    let interrupt = |point: &str| -> anyhow::Result<()> {
        let out = shop_command(root, "complete")
            .env("AB_TEST_FINALIZE_ABORT_AT", point)
            .output()?;
        assert!(!out.status.success());
        db.conn().execute(
            "UPDATE leases SET expires_at='2000' WHERE resource='finalize:shop'",
            [],
        )?;
        Ok(())
    };
    interrupt("after_ticket")?;
    // Model a previously recorded intake obligation in the command tracker fixture.
    db.conn().execute(
        "UPDATE build_terminals SET intake_state='pending',
         owed_intake_json=json_array((SELECT id FROM tickets))",
        [],
    )?;
    let file = root.join("profile.toml");
    let team = root.join("shop/team.toml");
    let original = fs::read_to_string(&team)?;
    let changed = original.replace("namespace = \"shop\"", "namespace = \"other\"");
    let admit = |config: &str| -> anyhow::Result<()> {
        fs::write(&team, config)?;
        drop(RuntimeContext::profile(&file)?.admit(&[])?);
        Ok(())
    };
    admit(&changed)?;
    let retry = || -> anyhow::Result<Value> {
        Ok(serde_json::from_str(&ok(
            shop_command(root, "complete").env("AB_TEST_FINALIZE_ABORT_AT", "before_intake")
        ))?)
    };
    let pending = retry()?;
    assert_eq!(pending["effects_pending"], true);
    assert!(
        pending["warnings"]
            .to_string()
            .contains("terminal tracker binding missing")
    );
    admit(&original)?;
    interrupt("after_intake")?;
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM build_terminals WHERE ticket_state='done' AND intake_state='done' AND notices_state='pending'"
        ),
        1
    );
    admit(&changed)?;
    assert_eq!(retry()?["effects_pending"], false);
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM build_terminals WHERE completed_at IS NOT NULL AND ticket_attempts=1"
        ),
        1
    );
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM messages WHERE channel_id='general' AND body LIKE '%completed by%'"
        ),
        1
    );
    Ok(())
}

#[test]
fn private_cookbook_routes_builds_and_preserves_admin_home() -> anyhow::Result<()> {
    let tmp = cookbook_profile(true, 2);
    let root = tmp.path();
    let state = root.join("state");
    let mut ctx = RuntimeContext::profile(&root.join("profile.toml"))?;
    drop(ctx.admit(&[])?);
    let mut db = ctx.open_existing()?;
    fs::write(
        root.join("bin/claude"),
        r#"#!/bin/sh
set -eu
cat >/dev/null
s=$AB_BOARD_STATE
test "$PWD" = "$AB_HOME"
case "$AB_ROLE" in
coordinator)
  ab msg post general "@shop-lead @docs-lead review publication"
  touch "$s/delegated"
  ;;
lead)
  test "$PWD" = "$(dirname "$s")/$AB_BUILD"
  test ! -e "$s/$AB_BUILD.sent" || exit 0
  ab msg post escalations "$AB_BUILD blocker"
  ab msg post merges "$AB_BUILD approval"
  ab msg post "$(cat "$s/$AB_BUILD.channel")" "@sysadmin inspect $AB_BUILD"
  touch "$s/$AB_BUILD.sent"
  until test -e "$s/shop.sent" && test -e "$s/docs.sent"; do sleep .05; done
  ;;
sysadmin)
  test "$(cat CLAUDE.md)" = "native admin"
  echo "$PWD" >> "$s/admin.calls"
  for name in shop docs; do
    channel=$(cat "$s/$name.channel")
    ab msg read "$channel" | grep "@sysadmin inspect $name"
    ab msg post "$channel" "$name inspected"
  done
  touch "$s/answered"
  ;;
esac
"#,
    )?;
    let mut up = Up::start(&mut plain_cmd(root), root);
    ok(profile(root).args([
        "msg",
        "post",
        "general",
        "@coordinator route the two publication requests",
    ]));
    up.wait(|_| state.join("delegated").exists());
    up.stop();
    for owner in ["shop-lead", "docs-lead"] {
        assert!(
            db.list_pending_wakes(Some(owner))?
                .iter()
                .any(|w| w.channel_id.as_deref() == Some("general"))
        );
    }
    let mut links = std::collections::HashSet::new();
    for name in ["shop", "docs"] {
        ok(profile(root).args(["--source", name, "ticket", "create", name]));
        let show: Value = serde_json::from_str(&ok(
            profile(root).args(["--source", name, "ticket", "show", "25", "--json"])
        ))?;
        assert!(links.insert(show["ticket_ref"].as_str().unwrap().to_owned()));
        let owner = format!("{name}-lead");
        let (page, _) = db.delivery_page(&owner, "intake", 0, 10)?;
        assert_eq!(page.len(), 1);
        assert!(page[0].body.contains(name));
        let start: Value = serde_json::from_str(&ok(profile(root).args([
            "--source",
            name,
            "build",
            "start",
            "25",
            "--slug",
            name,
            "--project-lead",
            &owner,
            "--json",
        ])))?;
        assert_eq!(start["lead_home"], root.join(name).to_str().unwrap());
        fs::write(
            state.join(format!("{name}.channel")),
            start["channel_id"].as_str().unwrap(),
        )?;
    }
    fail(profile(root).args(["ticket", "show", "25"]));
    let mut up = Up::start(&mut plain_cmd(root), root);
    up.wait(|_| {
        state.join("delegated").exists()
            && state.join("shop.sent").exists()
            && state.join("docs.sent").exists()
            && state.join("answered").exists()
    });
    for name in ["shop", "docs"] {
        let owner = format!("{name}-lead");
        let wakes = db.list_pending_wakes(Some(&owner))?;
        let delegated = db
            .read_messages(Some("general"), None, None, 20)?
            .into_iter()
            .find(|m| m.author == "coordinator")
            .unwrap();
        assert!(wakes.iter().any(|w| w.message_id == Some(delegated.id)));
        for channel in ["escalations", "merges"] {
            let messages = db.read_messages(Some(channel), None, None, 10)?;
            assert_eq!(messages.len(), 2);
            for msg in messages {
                assert_eq!(
                    wakes.iter().any(|w| w.message_id == Some(msg.id)),
                    msg.body.starts_with(name),
                    "{owner} {msg:?} {wakes:?}"
                );
            }
        }
        let channel = fs::read_to_string(state.join(format!("{name}.channel")))?;
        assert!(
            db.read_messages(Some(&channel), None, None, 20)?
                .iter()
                .any(|m| m.author == "sysadmin" && m.body == format!("{name} inspected"))
        );
        let (page, _) = db.delivery_page("sysadmin", &channel, 0, 10)?;
        assert!(
            page.iter()
                .any(|m| m.body == format!("@sysadmin inspect {name}"))
        );
    }
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM wakes JOIN messages ON wakes.message_id=messages.id WHERE target_instance_id='sysadmin' AND body LIKE '@sysadmin inspect %'"
        ),
        2
    );
    assert!(
        fs::read_to_string(state.join("admin.calls"))?
            .lines()
            .all(|p| Path::new(p) == root.join("admin"))
    );
    assert_eq!(
        count(
            root,
            "SELECT count(distinct claimed_by_turn_id) FROM wakes WHERE target_instance_id='sysadmin'"
        ),
        1
    );
    assert_eq!(
        fs::read_to_string(state.join("admin.calls"))?
            .lines()
            .count(),
        1
    );
    fail(profile(root).args([
        "spawn",
        "sysadmin",
        "--dir",
        "./docs",
        "--prompt",
        "clone",
        "--reply-to",
        "general",
    ]));
    up.stop();
    ok(profile(root).env("XDG_STATE_HOME", root.join("xdg")).args([
        "--repo", "api", "worktree", "create", "api", "--build", "shop",
    ]));
    let build = db.get_build_by_slug("shop")?.unwrap();
    let wt = PathBuf::from(db.single_change(&build.id)?.worktree_path);
    fixture_git(&wt, &["add", "marker"]);
    fixture_git(&wt, &["commit", "-qm", "api"]);
    ok(profile(root).args(["verify", "--build", "shop", "--change", "api"]));
    for name in ["docs", "shop"] {
        let actor = format!("{name}-lead");
        let turn = db.start_turn_run(None, &actor, None, "claude", None, None)?;
        // Profile Project Leads receive wakes but are not dispatched. Pin a simulated live turn.
        use std::os::unix::fs::MetadataExt;
        let meta = root.join(name).metadata()?;
        let grants = serde_json::to_string(&ctx.current().roster.get(&actor).unwrap().allow)?;
        db.conn().execute(
            "INSERT INTO instance_home_pins(instance_id,home,requested,dev,ino,grants)
             SELECT id,home,home,?2,?3,?4 FROM instances WHERE id=?1",
            rusqlite::params![actor, meta.dev() as i64, meta.ino() as i64, grants],
        )?;
        db.conn().execute(
            "INSERT INTO turn_bindings(turn_id,home,requested,dev,ino,initial,grants)
             SELECT ?1,home,requested,dev,ino,0,grants FROM instance_home_pins WHERE instance_id=?2",
            rusqlite::params![turn.id,actor],
        )?;
        let home = root.join(name);
        let mut cmd = ab(&home);
        ctx.identity.child(home, None).apply(&mut cmd);
        cmd.env("AB_ACTOR", &actor)
            .env("AB_ROLE", &actor)
            .env("AB_TURN_ID", &turn.id)
            .args(["merge", "approve", "shop", "--change", "api", "--local"]);
        if name == "shop" {
            ok(&mut cmd);
        } else {
            let out = cmd.output()?;
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                !out.status.success() && err.contains("assigned Project Lead"),
                "{err}"
            );
        }
        db.finish_turn_run(&turn.id, Some(0), 1, None, None)?;
    }
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM tickets WHERE status='in_progress'"
        ),
        2
    );
    ok(&mut shop_command(root, "complete"));
    assert_eq!(
        count(root, "SELECT count(*) FROM tickets WHERE status='done'"),
        1
    );
    Ok(())
}

#[test]
fn retry_shows_one_current_ticket_and_preserves_attempt_history() -> anyhow::Result<()> {
    let (tmp, slug) = shop_fixture(0, true);
    let root = tmp.path();
    ok(&mut shop_command(root, "abort"));
    let start: Value = serde_json::from_str(&ok(profile(root).args([
        "--source",
        "shop",
        "build",
        "start",
        "25",
        "--slug",
        "replacement",
        "--json",
    ])))?;
    let current: Value =
        serde_json::from_str(&ok(profile(root).args(["build", "list", "--json"])))?;
    let history: Value =
        serde_json::from_str(&ok(profile(root).args(["build", "list", "--all", "--json"])))?;
    assert_eq!(current.as_array().unwrap().len(), 1);
    assert_eq!(history.as_array().unwrap().len(), 2);
    assert_eq!(current[0]["slug"], "replacement");
    for row in history.as_array().unwrap() {
        assert_eq!(row["channel_id"], start["channel_id"]);
        assert_eq!(row["ticket_ref"], current[0]["ticket_ref"]);
    }
    let prior: Value =
        serde_json::from_str(&ok(profile(root).args(["build", "show", &slug, "--json"])))?;
    assert_eq!(prior["build"]["delivery"]["state"], "aborted");
    let frame = ok(profile(root).args(["ui", "--dump-frame", "160x48", "--keys", "I,Right"]));
    assert!(
        frame.contains("replacement") && frame.contains("planning"),
        "{frame}"
    );
    Ok(())
}

#[test]
fn profile_integration_children_and_coordination() -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;
    for multi in [false, true] {
        let tmp = cookbook_profile(false, 2);
        let root = tmp.path();
        let mut ctx = RuntimeContext::profile(&root.join("profile.toml"))?;
        drop(ctx.admit(&[])?);
        let board = ctx.open_existing()?;
        let start = |id: &str, slug: &str, parent: Option<&str>| {
            let mut cmd = profile(root);
            cmd.args(["--source", "shop", "ticket", "create", slug]);
            if let Some(parent) = parent {
                cmd.args(["--parent", parent]);
            } else {
                cmd.args(["--kind", "node"]);
            }
            ok(&mut cmd);
            let result: Value = serde_json::from_str(&ok(profile(root).args([
                "--source",
                "shop",
                "build",
                "start",
                id,
                "--slug",
                slug,
                "--plan-first",
                "--json",
            ])))
            .unwrap();
            assert_eq!(result["project_lead_instance_id"], "shop-lead");
            assert_eq!(result["change_count"], 0);
            result["id"].as_str().unwrap().to_owned()
        };
        let create = |slug: &str, id: &str, repo: &str, target: &str| {
            let mut cmd = ab(root);
            cmd.env("XDG_STATE_HOME", root.join("xdg"));
            if matches!(slug, "consumer" | "sibling") {
                let line = COOKBOOK
                    .lines()
                    .find(|line| {
                        line.starts_with("ab --profile profile.toml --repo ")
                            && line.contains(&format!("--build {slug} "))
                    })
                    .unwrap();
                cmd.args(line.replace("BRANCH", target).split_whitespace().skip(1));
            } else {
                cmd.args([
                    "--profile",
                    "profile.toml",
                    "--repo",
                    repo,
                    "worktree",
                    "create",
                    repo,
                    "--build",
                    slug,
                    "--base",
                    target,
                    "--target",
                    target,
                ]);
            }
            ok(&mut cmd);
            let c = board.get_change(id, repo).unwrap().unwrap();
            let wt = Path::new(&c.worktree_path);
            fs::write(wt.join(slug), slug).unwrap();
            fixture_git(wt, &["add", "."]);
            fixture_git(wt, &["commit", "-qm", slug]);
            ok(profile(root).args(["verify", "--build", slug, "--change", repo]));
            c
        };
        let approve = |slug: &str, repo: &str| {
            let mut c = profile(root);
            c.args(["merge", "approve", slug, "--change", repo, "--local"]);
            c
        };
        let complete = |slug: &str| {
            ok(profile(root).args(["build", "complete", slug, "--summary", "accepted"]));
        };
        let node = start("25", "node", None);
        let api = create("node", &node, "api", "main");
        if multi {
            create("node", &node, "mobile", "main");
        }
        let child = start("26", "consumer", Some("25"));
        let sibling = start("27", "sibling", Some("25"));
        create("consumer", &child, "api", &api.branch);
        create("sibling", &sibling, "web", "main");
        fail(&mut approve("node", "api"));
        let meta = fs::metadata(&api.worktree_path)?;
        let key = format!("worktree-write:physical:{}-{}", meta.dev(), meta.ino());
        let lock = root
            .join("state/locks")
            .join(format!("physical-{:x}.lock", Sha256::digest(key)));
        let held = autobuild::worktree_lock::WorktreeLock::try_acquire_path(&lock)?.unwrap();
        fail(&mut approve("consumer", "api"));
        drop(held);
        ok(&mut approve("consumer", "api"));
        complete("consumer");
        assert!(Path::new(&api.worktree_path).join("consumer").exists());
        assert!(!root.join("api/consumer").exists());
        fail(&mut approve("node", "api"));
        ok(profile(root).args(["verify", "--build", "node", "--change", "api"]));
        ok(&mut approve("node", "api"));
        assert!(root.join("api/consumer").exists());
        if multi {
            ok(&mut approve("node", "mobile"));
        }
        ok(&mut approve("sibling", "web"));
        complete("sibling");
        complete("node");
        let empty = start("28", "empty", None);
        complete("empty");
        assert!(board.list_changes(&empty)?.is_empty());
        for repo in ["api", "mobile", "web"] {
            let dir = root.join(repo);
            assert!(!dir.join(".autobuild").exists());
            assert_eq!(fixture_git(&dir, &["status", "--porcelain"]), "");
            assert_eq!(fixture_git(&dir, &["branch", "--list", "*empty*"]), "");
        }
    }
    Ok(())
}

#[test]
fn generated_checkout_import_is_selective() -> anyhow::Result<()> {
    let tmp = cookbook_profile(false, 2);
    let root = tmp.path();
    let docs = root.join("docs");
    let starter = autobuild::config::Config::default_toml("main", &["./check-docs"]);
    fs::write(
        docs.join("autobuild.toml"),
        format!(
            "{}\n[channels.private]\nresponder='project-lead'\n[hooks.audit]\ncommand='touch unexpected'\n[schedules.check]\ncron='* * * * *'\nchannel='private'\nmessage='unexpected'\n",
            starter
        ),
    )?;
    let path = root.join("profile.toml");
    let profile_text = "profile_version=1\nstate_dir='state'\n[checkouts]\ndocs='docs'\n[imports.docs]\ncheckout='docs'\nrepos={default='docs'}\ntrackers={default='docs'}\n";
    fs::write(&path, profile_text)?;
    ok(profile(root).args(["doctor", "--json"]));
    assert!(!root.join("state/board.db").exists());
    Up::start(&mut plain_cmd(root), root).stop();
    let mut ctx = RuntimeContext::profile(&path)?;
    let admission = ctx.admit(&[])?;
    let mut supervisor = autobuild::supervisor::Supervisor::for_profile(ctx, admission);
    supervisor.startup()?;
    fs::write(
        &path,
        format!("{profile_text}\n[runtime]\nmax_concurrent_turns=2"),
    )?;
    supervisor.tick_once()?;
    drop(supervisor);
    assert_eq!(count(root, "SELECT count(*) FROM instances"), 0);
    assert_eq!(
        count(
            root,
            "SELECT count(*) FROM messages WHERE body='unexpected'"
        ),
        0
    );
    assert_eq!(
        count(root, "SELECT count(*) FROM channels WHERE id='private'"),
        0
    );
    assert!(!docs.join("unexpected").exists());
    Ok(())
}

#[test]
fn wildcard_managed_requester_can_spawn_and_terminate() {
    let t = plain();
    let r = t.path();
    let file = r.join("profile.toml");
    fs::write(
        &file,
        fs::read_to_string(&file)
            .unwrap()
            .replace("[\"spawn\"]", "[\"*\"]"),
    )
    .unwrap();
    let mut up = Up::start(&mut plain_cmd(r), r);
    fs::write(r.join("state/delegate"), "").unwrap();
    fs::write(r.join("state/cancel-child"), "").unwrap();
    ok(profile(r).args(["msg", "post", "general", "@sysadmin delegate"]));
    up.wait(|_| count(r,"SELECT count(*) FROM assignments WHERE requester_instance_id='sysadmin' AND state='terminated'")==1);
    up.stop();
}

#[test]
fn local_multi_tracker_ticket_operands_are_decoded_once() {
    let t = setup();
    let r = t.path();
    let trackers = recipe("```toml-trackers\n")
        .lines()
        .filter(|s| !s.starts_with("command ="))
        .collect::<Vec<_>>()
        .join("\n")
        .replace("\"command\"", "\"local\"");
    fs::write(
        r.join("profile.toml"),
        format!("{}\n{trackers}", recipe("```toml-live\n")),
    )
    .unwrap();
    let up = Up::start(&mut profile(r), r);
    let create = |name| -> Value {
        serde_json::from_str(&ok(
            profile(r).args(["ticket", "create", name, "--source", "shop", "--json"])
        ))
        .unwrap()
    };
    let a = create("parent");
    let b = create("child");
    let parent = a["ticket_ref"].as_str().unwrap();
    ok(profile(r).args(["ticket", "update", parent, "--kind", "node"]));
    let child = b["ticket_ref"].as_str().unwrap();
    let bare = b["id"].as_str().unwrap();
    for id in [bare, child] {
        ok(profile(r).args([
            "ticket", "update", id, "--title", "updated", "--parent", parent,
        ]));
        ok(profile(r).args(["ticket", "block", id, "--by", parent]));
        let shown: Value =
            serde_json::from_str(&ok(profile(r).args(["ticket", "show", id, "--json"]))).unwrap();
        assert_eq!(shown["ticket"]["title"], "updated");
        assert_eq!(shown["ticket"]["parent_id"], a["id"]);
        assert_eq!(shown["ticket"]["blocked_by"][0], a["id"]);
        ok(profile(r).args(["ticket", "unblock", id, "--by", parent]));
    }
    let other: Value = serde_json::from_str(&ok(
        profile(r).args(["ticket", "create", "other", "--source", "docs", "--json"])
    ))
    .unwrap();
    fail(profile(r).args([
        "ticket",
        "block",
        child,
        "--by",
        other["ticket_ref"].as_str().unwrap(),
    ]));
    up.stop();
}

#[test]
fn up_recovers_uncheckpointed_wal_only_under_lock() {
    for is_profile in [false, true] {
        let t = setup();
        let r = t.path();
        let api = r.join("api");
        let cmd = || if is_profile { profile(r) } else { ab(&api) };
        if !is_profile {
            ok(ab(&api).arg("init"));
        }
        Up::start(&mut cmd(), r).stop();
        let state = if is_profile {
            r.join("state")
        } else {
            api.join(".autobuild")
        };
        let db = state.join("board.db");
        let wal = state.join("board.db-wal");
        let shm = state.join("board.db-shm");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .unwrap();
        conn.execute_batch("CREATE TABLE recovery_test AS SELECT 42 AS answer")
            .unwrap();
        drop(conn);
        assert!(wal.metadata().unwrap().len() > 0);
        if shm.exists() {
            fs::remove_file(&shm).unwrap();
        }
        let bytes = fs::read(&wal).unwrap();
        assert!(autobuild::context::Identity::read(&state).is_err());
        let lock = fs::File::open(state.join("artifacts/autobuild-supervisor.lock")).unwrap();
        lock.try_lock().unwrap();
        fail(cmd().args(["up", "--no-tui"]));
        drop(lock);
        assert!(!shm.exists());
        assert_eq!(fs::read(&wal).unwrap(), bytes);
        Up::start(&mut cmd(), r).stop();
        assert_eq!(
            rusqlite::Connection::open(db)
                .unwrap()
                .query_row("SELECT answer FROM recovery_test", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            42
        );
    }
}

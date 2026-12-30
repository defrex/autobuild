use super::*;
use tempfile::tempdir;

const HEADER: &str = "profile_version=1\nstate_dir='missing/../state'\n";
fn write(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("profile.toml");
    fs::write(&path, format!("{HEADER}{body}")).unwrap();
    path
}
fn load(path: &Path) -> Result<ResolvedProfile> {
    resolve_profile(path, &Default::default())
}
fn git(dir: &Path) {
    fs::create_dir_all(dir.join(".autobuild")).unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn inline_plain_home_and_policy() -> Result<()> {
    let tmp = tempdir()?;
    let dir = tmp.path().canonicalize()?;
    fs::create_dir(dir.join("office"))?;
    let body = "[inline]\nrole_version=1\n[inline.roles.admin]\nkind='reactive'\nhome='office'";
    let p = load(&write(&dir, body))?;
    assert_eq!(
        p.roster.get("admin").unwrap().home,
        Some(dir.join("office"))
    );
    assert_eq!(p.state_dir, dir.join("state"));
    assert!(!p.state_dir.exists());
    assert!(p.repo("default").is_err() && p.tracker("default").is_err());
    for bad in [
        "home='absent'",
        "home=' '",
        "skill='bad/path'",
        "kind='other'",
    ] {
        let bad = if bad.starts_with("home") {
            body.replace("home='office'", bad)
        } else {
            format!("{body}\n{bad}")
        };
        assert!(load(&write(&dir, &bad)).is_err());
    }
    git(&dir.join("app"));
    let p = load(&write(
        &dir,
        &format!("checkouts.app='app'\n{body}\n[inline.repos.app]\nbase_branch='stable'"),
    ))?;
    assert_eq!(p.repo("app")?.base_branch, "stable");
    assert!(p.repo("app")?.tracker.is_none());
    Ok(())
}

const TEAM: &str = r#"role_version=1
[roles.default]
home="."
[roles.boss]
kind="project-lead"
[roles.watch]
kind="reactive"
skill="texts/watch.md"
[roles.off]
kind="reactive"
enabled=false
[channels.alerts]
responder="watch"
[schedules.ping]
cron="0 8 * * *"
channel="alerts"
message="See #1762 and https://host/#alerts or `@boss #alerts`"
[hooks.audit]
command="echo @boss"
[repos.api]
base_branch="release"
tracker="issues"
verify.commands=["api-check"]
forge.provider="github"
forge.github.repo="team/api"
forge.merge_policy="human"
[repos.web]
tracker="issues"
verify.command="web-check"
[trackers.issues]
source="github"
github.repo="team/issues"
"#;

const SHOP: &str = r#"[checkouts]
a="api"
w="web"
[imports.shop]
file="shop/team.toml"
repos={api="a",web="w"}
trackers={issues="shop"}
"#;
const ENABLE: &str = r#"roles={boss="shop-lead",watch="observer"}
channels={alerts="shop-alerts"}
schedules={ping="daily"}
hooks={audit="log"}
"#;
fn shop(dir: &Path) -> Result<PathBuf> {
    for name in ["api", "web"] {
        git(&dir.join(name))
    }
    fs::create_dir_all(dir.join("shop/texts"))?;
    fs::write(dir.join("shop/texts/watch.md"), "watch")?;
    fs::write(dir.join("shop/team.toml"), TEAM)?;
    Ok(write(dir, SHOP))
}

#[test]
fn policy_and_automation_are_independent() -> Result<()> {
    let tmp = tempdir()?;
    let dir = tmp.path().canonicalize()?;
    let p = load(&shop(&dir)?)?;
    assert!(
        p.roster.iter().next().is_none()
            && p.channels.is_empty()
            && p.hooks.is_empty()
            && p.schedules.is_empty()
    );
    assert_eq!(p.repo("a")?.tracker, p.repo("w")?.tracker);
    assert_eq!(p.repo("a")?.forge.merge_policy, "human");
    assert_eq!(p.repo("w")?.forge.provider, "local");
    assert_eq!(p.repo("a")?.verify.resolved_commands(), ["api-check"]);
    assert_eq!(p.repo("w")?.verify.resolved_commands(), ["web-check"]);
    assert_eq!(
        p.tracker("shop")?.scope_label.as_deref(),
        Some(DEFAULT_GITHUB_SCOPE_LABEL)
    );
    assert_eq!(p.origins["repos.a.verify.commands"].base, dir.join("api"));
    assert_eq!(p.origins["trackers.shop.source"].base, dir.join("shop"));
    let active = format!("{SHOP}{ENABLE}");
    let p = load(&write(&dir, &active))?;
    assert_eq!(p.skills["observer"], dir.join("shop/texts/watch.md"));
    assert_eq!(p.origins["roles.observer.home"].key, "roles.default.home");
    assert_eq!(
        p.channels["shop-alerts"].responder.as_deref(),
        Some("observer")
    );
    assert_eq!(p.schedules["daily"].channel.as_deref(), Some("shop-alerts"));
    assert_eq!(p.hooks["log"].command.as_deref(), Some("echo @boss"));
    for bad in [
        active.replace("issues=\"shop\"", ""),
        active.replace("watch=\"observer\"", ""),
        active.replace("alerts=\"shop-alerts\"", ""),
        active.replace("observer", "shop-lead"),
        active.replace("observer", "default"),
        active.replace("watch=", "off="),
        active.replace("shop/team.toml", "absent"),
        active.replace("w=\"web\"", "w=\"api\""),
        format!("{active}\n[imports.more]\nfile='shop/team.toml'\nschedules.ping='daily'"),
    ] {
        assert!(load(&write(&dir, &bad)).is_err(), "{bad}")
    }
    let path = write(&dir, &active);
    for bad in [
        TEAM.replace("See", "@boss"),
        TEAM.replace("See", "#alerts"),
        TEAM.replace(
            "kind=\"project-lead\"",
            "kind='project-lead'\nprompt='@watch'",
        ),
        TEAM.replace("command=\"echo @boss\"", "url='secret'"),
        TEAM.replace("merge_policy", "merge_polciy"),
    ] {
        fs::write(dir.join("shop/team.toml"), bad)?;
        assert!(load(&path).is_err());
    }
    Ok(())
}

const DOCS: &str = r#"[checkouts]
docs="docs"
[imports.private]
checkout="docs"
repos.default="docs"
trackers.default="private"
roles.director="editor"
roles.feedback="docs-feedback"
"#;

#[test]
fn legacy_layouts_keep_effective_settings_and_restrictions() -> Result<()> {
    for kind in [LayoutKind::Shared, LayoutKind::Personal] {
        let tmp = tempdir()?;
        let root = tmp.path().join("docs");
        git(&root);
        let layout = Layout::new(root.clone(), kind);
        let primary = "[director]\nrunner='codex'\nfallback.runner='agy'\n[roles.director]\nrunner='claude'\n[roles.default]\nargs=['old']\n[roles.feedback]\nkind='reactive'";
        let local = "[director]\nrunner='codex'\nfallback.model='private'\n[roles.feedback]\nargs=[]\n[tickets]\nready_assignee='private'";
        fs::write(layout.primary_path(), primary)?;
        fs::write(layout.local_path(), local)?;
        let path = write(tmp.path(), DOCS);
        let p = load(&path)?;
        let cfg = layout.load()?;
        let legacy = ResolvedRoster::from_sources(&layout.read_sources()?, &root)?;
        assert_eq!(p.roster.get("editor"), legacy.get("director"));
        assert_eq!(
            p.roster.get("docs-feedback").unwrap().launch,
            cfg.resolve_role("feedback")
        );
        assert_eq!(p.tracker("private")?, &cfg.tickets);
        assert_eq!(
            p.skills["docs-feedback"],
            layout.skills_dir().join("feedback/SKILL.md")
        );
        for key in [
            "roles.editor.runner",
            "roles.editor.fallback.model",
            "roles.docs-feedback.args",
            "trackers.private.ready_assignee",
        ] {
            assert_eq!(p.origins[key].layer, "local");
        }
        assert!(
            load(&write(
                tmp.path(),
                &DOCS.replace("repos.default=\"docs\"", "repos.default='other'")
            ))
            .is_err()
        );
        write(tmp.path(), DOCS);
        let mut snap = ProfileSnapshot::load(&path, &Default::default(), &Default::default())?;
        fs::write(layout.local_path(), "base_branch='other'")?;
        assert!(load(&path).is_err());
        fs::write(layout.local_path(), local)?;
        fs::write(layout.other_primary_path(), primary)?;
        assert!(load(&path).is_err());
        fs::remove_file(layout.primary_path())?;
        assert!(
            snap.reload(&Default::default(), &Default::default())
                .is_err()
        );
    }
    Ok(())
}

#[test]
fn pinned_legacy_builtins_keep_declarations_across_local_overrides() -> Result<()> {
    let tmp = tempdir()?;
    let root = tmp.path().canonicalize()?.join("docs");
    git(&root);
    let layout = Layout::new(root.clone(), LayoutKind::Shared);
    fs::write(
        layout.primary_path(),
        "[director]\nrunner='agy'\n[roles.default]\nhome='ignored'\n[roles.feedback]\nkind='reactive'",
    )?;
    let path = write(tmp.path(), &format!("{DOCS}roles.coder='docs-coder'"));
    let runtime = Map::default();
    let mut snapshot = ProfileSnapshot::load(&path, &runtime, &Default::default())?;
    let pins = snapshot.current().live_bindings();
    fs::write(
        layout.local_path(),
        "[roles.coder]\nrunner='codex'\n[roles.director]\nrunner='claude'",
    )?;
    snapshot.reload(&runtime, &pins)?;
    let p = snapshot.current();
    assert_eq!(p.roster.get("docs-coder").unwrap().launch.runner, "codex");
    let runner = &p.origins["roles.docs-coder.runner"];
    assert_eq!(runner.file, layout.local_path());
    assert_eq!(runner.layer, "local");
    let coder = &p.origins["roles.docs-coder"];
    assert_eq!(coder.file, layout.primary_path());
    assert_eq!(coder.layer, "default");
    let director = &p.origins["roles.editor"];
    assert_eq!(director.file, layout.primary_path());
    assert_eq!(director.key, "director");
    assert_eq!(director.layer, "primary");
    assert_eq!(p.roster.get("editor").unwrap().launch.runner, "agy");
    assert_eq!(p.origins["roles.editor.runner"].layer, "primary");
    assert_eq!(p.roster.get("docs-feedback").unwrap().home, Some(root));
    let home = &p.origins["roles.docs-feedback.home"];
    assert_eq!(home.key, "roles.feedback.home");
    assert_eq!(home.layer, "default");

    let fresh = ProfileSnapshot::load(&path, &runtime, &pins)?;
    fs::remove_file(layout.local_path())?;
    snapshot.reload(&runtime, &fresh.current().live_bindings())?;
    let p = snapshot.current();
    assert_eq!(p.roster.get("docs-coder").unwrap().launch.runner, "claude");
    assert_eq!(p.origins["roles.docs-coder.runner"].layer, "default");
    Ok(())
}

fn row(scope: &str, runner: &str) -> board::RunnerOverride {
    board::RunnerOverride {
        scope: scope.into(),
        runner: runner.into(),
        model: None,
        args: vec![],
        expires_at: None,
        set_by: "user".into(),
        reason: String::new(),
        created_at: String::new(),
        source_turn_id: None,
        activated_at: Some("2020-01-01T00:00:00Z".into()),
        pending_ttl_seconds: None,
    }
}

#[test]
fn versioned_checkout_overrides_are_scoped_and_expire() -> Result<()> {
    let tmp = tempdir()?;
    let root = tmp.path().join("docs");
    git(&root);
    let primary = "role_version=1\n[roles.boss]\nkind='project-lead'\n[roles.feedback]\nkind='reactive'\n[forge]\nmerge_policy='human'";
    fs::write(root.join(CONFIG_FILE), primary)?;
    fs::write(local_config_path(&root), "roles.boss.runner='agy'")?;
    let path = write(
        tmp.path(),
        &format!(
            "{}\n[inline]\nrole_version=1\n[inline.roles.feedback]\nkind='reactive'",
            DOCS.replace("roles.director", "roles.boss")
        ),
    );
    let mut expired = row("feedback", "agy");
    expired.expires_at = Some("2020-01-01T00:00:01Z".into());
    let mut runtime = Map::from([("private".into(), vec![expired, row("default", "codex")])]);
    let p = resolve_profile(&path, &runtime)?;
    assert_eq!(p.repo("docs")?.forge.merge_policy, "human");
    assert_eq!(p.roster.get("editor").unwrap().launch.runner, "agy");
    assert_eq!(p.roster.get("feedback").unwrap().launch.runner, "claude");
    assert_eq!(
        p.roster.get("docs-feedback").unwrap().launch.runner,
        "codex"
    );
    runtime
        .get_mut("private")
        .unwrap()
        .push(row("boss", "codex"));
    let p = resolve_profile(&path, &runtime)?;
    assert_eq!(
        p.roster
            .get("editor")
            .unwrap()
            .project_lead
            .as_ref()
            .unwrap()
            .runner,
        "codex"
    );
    assert_eq!(p.origins["roles.editor.runner"].layer, "runtime");
    fs::write(
        root.join(CONFIG_FILE),
        primary.replace("kind='project-lead'", "kind='project-lead'\nrunner='bad'"),
    )?;
    assert!(load(&path).is_err());
    fs::write(
        root.join(CONFIG_FILE),
        format!("{primary}\n[hooks.off]\nenabled=false\nsecret_env='secret'"),
    )?;
    assert!(load(&path).is_err());
    Ok(())
}

#[test]
fn reload_is_atomic_and_live_pins_apply_on_first_load() -> Result<()> {
    let tmp = tempdir()?;
    let dir = tmp.path();
    shop(dir)?;
    let body = format!(
        "{SHOP}{ENABLE}\n[inline]\nrole_version=1\n[inline.roles.admin]\nkind='reactive'\nhome='.'"
    );
    let path = write(dir, &body);
    let team = dir.join("shop/team.toml");
    let mut s = ProfileSnapshot::load(&path, &Default::default(), &Default::default())?;
    let pins = s.current().live_bindings();
    let runtime = Map::default();
    fs::write(&team, TEAM.replace("api-check", "new"))?;
    write(dir, &body.replace("home='.'", "home='missing'"));
    assert!(s.reload(&runtime, &pins).is_err());
    assert_eq!(
        s.current().repo("a")?.verify.resolved_commands(),
        ["api-check"]
    );
    write(dir, &body);
    s.reload(&runtime, &pins)?;
    assert_eq!(s.current().repo("a")?.verify.resolved_commands(), ["new"]);
    for change in [
        TEAM.replace("release", "other"),
        TEAM.replace("team/api", "other/api"),
        TEAM.replace("team/issues", "other/issues"),
        TEAM.replace("responder=\"watch\"", "responder='boss'"),
    ] {
        fs::write(&team, change)?;
        assert!(ProfileSnapshot::load(&path, &runtime, &pins).is_err());
        assert!(s.reload(&runtime, &pins).is_err());
    }
    fs::write(&team, TEAM)?;
    for change in [
        body.replace("admin", "helper"),
        body.replace("home='.'", "home='api'"),
        body.replace("api=\"a\",web=\"w\"", "api='w',web='a'"),
    ] {
        write(dir, &change);
        assert!(s.reload(&runtime, &pins).is_err());
    }
    write(dir, &body.replace("home='.'", "home='api'"));
    assert!(s.reload(&runtime, &Default::default()).is_err());
    Ok(())
}

#[cfg(unix)]
#[test]
fn missing_state_parent_retarget_and_board_links_are_rejected() -> Result<()> {
    use std::os::unix::fs::symlink;
    let tmp = tempdir()?;
    let dir = tmp.path();
    let root = dir.join("docs");
    git(&root);
    fs::write(root.join(CONFIG_FILE), "roles.feedback.kind='reactive'")?;
    let path = write(dir, DOCS);
    let db = board_db_path(&root);
    rusqlite::Connection::open(&db)?.execute_batch("CREATE TABLE old(id INTEGER)")?;
    let mut s = ProfileSnapshot::load(&path, &Default::default(), &Default::default())?;
    symlink(&root, dir.join("state"))?;
    assert!(s.reload(&Default::default(), &Default::default()).is_err());
    fs::rename(&db, root.join("old"))?;
    symlink(root.join("old"), &db)?;
    assert!(load(&path).is_err());
    Ok(())
}

#[cfg(unix)]
#[test]
fn physical_bindings_follow_symlinks_only_at_initial_selection() -> Result<()> {
    use std::os::unix::fs::symlink;
    let tmp = tempdir()?;
    let dir = tmp.path();
    shop(dir)?;
    let link = dir.join("link");
    symlink("api", &link)?;
    let body = SHOP.replace("a=\"api\"", "a='link'");
    let path = write(dir, &body);
    let runtime = Map::new();
    let mut s = ProfileSnapshot::load(&path, &runtime, &Default::default())?;
    let pins = s.current().live_bindings();
    git(&dir.join("third"));
    fs::remove_file(&link)?;
    symlink("third", &link)?;
    assert!(load(&path).is_ok());
    assert!(s.reload(&runtime, &pins).is_err());
    assert!(ProfileSnapshot::load(&path, &runtime, &pins).is_err());
    assert_eq!(s.current().checkouts["a"], dir.join("api").canonicalize()?);
    assert!(load(&write(dir, &body.replace("w=\"web\"", "w='third'"))).is_err());
    assert!(
        load(&write(
            dir,
            &body.replace("w=\"web\"", "w='web/.autobuild'")
        ))
        .is_err()
    );
    let state = dir.join("state");
    symlink("api", &state)?;
    let path = write(dir, &body);
    fs::write(
        &path,
        fs::read_to_string(&path)?.replace("../state", "../state/new/db"),
    )?;
    let mut s = ProfileSnapshot::load(&path, &runtime, &Default::default())?;
    fs::remove_file(&state)?;
    symlink("third", &state)?;
    assert!(s.reload(&runtime, &Default::default()).is_err());
    Ok(())
}

#[test]
fn profile_limits_are_local_strict_and_reloadable() -> Result<()> {
    let t = tempdir()?;
    let path = write(t.path(), "");
    let mut snapshot = ProfileSnapshot::load(&path, &Default::default(), &Default::default())?;
    let pins = snapshot.current().live_bindings();
    assert_eq!(snapshot.current().runtime, RuntimeConfig::default());
    for bad in [
        "turn_timeout_seconds=0",
        "turn_timeout_seconds=2592001",
        "max_concurrent_turns=0",
        "default_turns_budget=42",
        "poll_interval_ms=100",
    ] {
        write(t.path(), &format!("[runtime]\n{bad}"));
        assert!(snapshot.reload(&Default::default(), &pins).is_err());
        assert_eq!(snapshot.current().runtime, RuntimeConfig::default());
    }
    write(
        t.path(),
        "[inline]\nrole_version=1\n[inline.runtime]\nmax_concurrent_turns=1",
    );
    assert!(load(&path).is_err());
    write(t.path(), "[runtime]\nmax_concurrent_turns=1");
    snapshot.reload(&Default::default(), &pins)?;
    let p = snapshot.current();
    assert_eq!(p.runtime.max_concurrent_turns, 1);
    assert_eq!(p.runtime.turn_timeout_seconds, 1800);
    assert_eq!(p.origins["runtime.max_concurrent_turns"].layer, "primary");
    assert_eq!(p.origins["runtime.turn_timeout_seconds"].layer, "default");
    Ok(())
}

#[test]
fn migrated_checkout_override_maps_before_profile_rename() -> Result<()> {
    let tmp = tempdir()?;
    let root = tmp.path().join("docs");
    git(&root);
    fs::write(
        root.join(CONFIG_FILE),
        "role_version=1\ndirector_migration={version=1,project_lead='boss'}\n[roles.boss]\nkind='project-lead'\nhome='.'\n[roles.feedback]\nkind='reactive'",
    )?;
    let path = write(tmp.path(), &DOCS.replace("roles.director", "roles.boss"));
    let mut runtime = Map::from([("private".into(), vec![row("director", "codex")])]);
    let profile = resolve_profile(&path, &runtime)?;
    assert_eq!(profile.roster.get("editor").unwrap().launch.runner, "codex");
    assert!(profile.roster.get("director").is_none());
    runtime
        .get_mut("private")
        .unwrap()
        .push(row("boss", "claude"));
    assert!(resolve_profile(&path, &runtime).is_err());
    Ok(())
}

#[test]
fn legacy_custom_role_import_uses_installed_builtin_skill() -> Result<()> {
    let tmp = tempdir()?;
    let root = tmp.path().join("docs");
    git(&root);
    let layout = Layout::new(root, LayoutKind::Shared);
    fs::write(
        layout.primary_path(),
        "[roles.feedback]\nkind='reactive'\nskill='director'",
    )?;
    let skill = layout.skills_dir().join("ab-director/SKILL.md");
    fs::create_dir_all(skill.parent().unwrap())?;
    fs::write(&skill, "## Repository Customizations\nKeep me")?;
    let p = load(&write(tmp.path(), DOCS))?;
    assert_eq!(p.skills["docs-feedback"], skill);
    Ok(())
}

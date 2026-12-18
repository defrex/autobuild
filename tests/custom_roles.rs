//! Product: custom configuration, sources and service authorization.
use autobuild::{
    config::{Config, Layout, LayoutKind},
    service::Service,
    skills,
};
use std::{fs, process::Command};

fn repo(config: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .unwrap()
            .success()
    );
    fs::write(dir.path().join("autobuild.toml"), config).unwrap();
    dir
}

#[test]
fn validation_and_exact_actor_capabilities() {
    let dir = repo("[roles.audit]\nkind='specialist'\nprompt='Audit'\nallow=['builds']\n");
    let cfg = Config::load(dir.path()).unwrap();
    for actor in ["audit", "audit:", "audit:b:extra", "unknown:b"] {
        assert!(!cfg.actor_has_capability(actor, "builds"), "{actor}");
    }
    assert!(cfg.actor_has_capability("audit:b", "builds"));
    assert!(!cfg.actor_has_capability("audit:b", "merge"));
    for body in [
        "[roles.coder]\nwrite_access=false",
        "[roles.coder]\nallow=[]",
        "[roles.user]\nkind='specialist'",
        "[roles.audit]\nkind='reactive'\nwrite_access=false",
        "[roles.audit]\nkind='specialist'\nmax_turns_per_hour=0",
        "[roles.audit]\nkind='reactive'\nmax_turns_per_hour=1001",
        "[roles.audit]\nkind='specialist'\nallow=['typo']",
        "[roles.audit]\nkind='specialist'\nskill='../outside'",
        "[roles.audit]\nkind='specialist'\nskill='ab-coder'",
    ] {
        fs::write(dir.path().join("autobuild.toml"), body).unwrap();
        assert!(Config::load(dir.path()).is_err(), "{body}");
    }
}

#[test]
fn source_selection_inline_and_containment() {
    let dir = repo("[roles.audit]\nkind='specialist'");
    let mut cfg = Config::load(dir.path()).unwrap();
    let role = cfg.roles.get_mut("audit").unwrap();
    let shared = Layout::new(dir.path().into(), LayoutKind::Shared);
    let personal = Layout::new(dir.path().into(), LayoutKind::Personal);
    for (layout, text) in [(&shared, "shared"), (&personal, "personal")] {
        let path = layout.skills_dir().join("audit");
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("SKILL.md"), text).unwrap();
        assert_eq!(
            skills::load_custom_skill(layout, "audit", role).unwrap(),
            text
        );
    }
    role.prompt = Some("inline".into());
    assert_eq!(
        skills::load_custom_skill(&shared, "audit", role).unwrap(),
        "inline"
    );
    role.skill = Some("audit".into());
    assert!(
        skills::load_custom_skill(&shared, "audit", role)
            .unwrap()
            .contains("shared\n\n---\n\ninline")
    );
    role.skill = Some("missing/file".into());
    assert_eq!(
        skills::load_custom_skill(&shared, "audit", role).unwrap(),
        "inline"
    );
    #[cfg(unix)]
    {
        let outside = tempfile::NamedTempFile::new().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("escape")).unwrap();
        role.skill = Some("./escape".into());
        assert!(skills::load_custom_skill(&shared, "audit", role).is_err());
    }
}

#[test]
fn service_gates_do_not_grant_unrelated_actions_or_pin_summary() {
    let dir = repo("[roles.audit]\nkind='specialist'\nprompt='Audit'\nallow=['timezone']\n");
    let service = |actor: &str| Service::for_repo(dir.path().into(), actor.into(), None).unwrap();
    assert!(service("audit:b").timezone_set("UTC").is_ok());
    for actor in ["audit", "audit:", "audit:b:extra"] {
        assert!(service(actor).timezone_set("UTC").is_err());
    }
    let s = service("audit:b");
    assert!(s.runner_list(None).is_err());
    assert!(s.msg_pin_summary("general", "forbidden").is_err());
    let list = s.role_list().unwrap();
    assert_eq!(list[0]["name"], "audit");
    assert_eq!(list[0]["write_access"], false);
}

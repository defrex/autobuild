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

#[test]
fn all_capabilities_require_the_exact_configured_actor_and_token() {
    let mut cfg = Config::default();
    for kind in [
        autobuild::config::RoleKind::Reactive,
        autobuild::config::RoleKind::Specialist,
    ] {
        for token in [
            "briefing", "builds", "merge", "spawn", "runners", "restart", "timezone", "*",
        ] {
            cfg.roles.insert(
                "audit".into(),
                autobuild::config::RoleConfig {
                    kind: Some(kind),
                    allow: Some(vec![token.into()]),
                    ..Default::default()
                },
            );
            let actor = if kind == autobuild::config::RoleKind::Reactive {
                "audit"
            } else {
                "audit:build"
            };
            for requested in [
                "briefing", "builds", "merge", "spawn", "runners", "restart", "timezone",
            ] {
                assert_eq!(
                    cfg.actor_has_capability(actor, requested),
                    token == "*" || token == requested
                );
            }
            cfg.roles.get_mut("audit").unwrap().enabled = Some(false);
            assert!(!cfg.actor_has_capability(actor, "spawn"));
        }
    }
}

#[test]
fn custom_role_count_and_name_boundaries() {
    let dir = repo("");
    for count in [64, 65] {
        let body: String = (0..count)
            .map(|n| format!("[roles.r{n}]\nkind='specialist'\nprompt='run'\n"))
            .collect();
        fs::write(dir.path().join("autobuild.toml"), body).unwrap();
        assert_eq!(Config::load(dir.path()).is_ok(), count == 64);
    }
    for length in [48, 49] {
        fs::write(
            dir.path().join("autobuild.toml"),
            format!("[roles.{}]\nkind='specialist'", "a".repeat(length)),
        )
        .unwrap();
        assert_eq!(Config::load(dir.path()).is_ok(), length == 48);
    }
}

#[test]
fn custom_running_job_suppresses_only_its_own_build_lead_wakes() {
    let dir = tempfile::tempdir().unwrap();
    let mut board = autobuild::board::Board::open_and_init(&dir.path().join("board.db")).unwrap();
    let build = board
        .create_build("demo", None, "main", "ab/demo", "/tmp/demo", None, 10)
        .unwrap();
    let job = board
        .enqueue_specialist_job(&build.id, "audit", None, "inspect", false, false)
        .unwrap();
    assert!(board.mark_specialist_running(&job.id).unwrap());
    for body in ["progress", "@lead @lead:demo progress"] {
        board
            .post_message("build-demo", None, "audit:demo", body, &[])
            .unwrap();
        assert!(
            board
                .list_pending_wakes(Some("lead:demo"))
                .unwrap()
                .is_empty()
        );
    }
    board
        .post_message("general", None, "audit:demo", "@lead:demo decision", &[])
        .unwrap();
    assert_eq!(
        board.list_pending_wakes(Some("lead:demo")).unwrap().len(),
        1
    );
    board
        .finish_specialist_job(&job.id, true, Some(0), None, None)
        .unwrap();
    board
        .post_message("build-demo", None, "audit:demo", "done", &[])
        .unwrap();
    assert_eq!(
        board.list_pending_wakes(Some("lead:demo")).unwrap().len(),
        2
    );
}

#[test]
fn service_capability_action_matrix() {
    for capability in [
        "briefing", "builds", "merge", "spawn", "runners", "restart", "timezone",
    ] {
        for (token, enabled, actor, admitted) in [
            (capability, true, "audit:b", true),
            ("*", true, "audit:b", true),
            ("", true, "audit:b", false),
            ("unrelated", true, "audit:b", false),
            (capability, false, "audit:b", false),
            (capability, true, "audit", false),
            (capability, true, "audit:b:extra", false),
        ] {
            let allow = if token.is_empty() {
                String::new()
            } else if token == "unrelated" {
                if capability == "timezone" {
                    "'briefing'".into()
                } else {
                    "'timezone'".into()
                }
            } else {
                format!("'{token}'")
            };
            let dir = repo(&format!(
                "[roles.audit]\nkind='specialist'\nprompt='Audit'\nenabled={enabled}\nallow=[{allow}]\n"
            ));
            let s = Service::for_repo(dir.path().into(), actor.into(), None).unwrap();
            let mut results = Vec::new();
            if capability == "builds" {
                results.extend([
                    s.build_start("missing", Some("missing"), None).map(|_| ()),
                    s.build_abort("missing", None).map(|_| ()),
                    s.build_update(Some("missing"), None, None, Some("test"), None)
                        .map(|_| ()),
                    s.build_reconcile_assume_dead(
                        Some("missing"),
                        false,
                        "test",
                        std::time::Duration::ZERO,
                    )
                    .map(|_| ()),
                ]);
            }
            if capability == "merge" {
                results.push(s.merge_complete("missing", false).map(|_| ()));
            }
            if capability == "runners" {
                results.extend([
                    s.runner_override("audit", "sh:true", None, &[], "1h", None)
                        .map(|_| ()),
                    s.runner_build_override(
                        "missing",
                        "audit",
                        Some("sh:true"),
                        None,
                        &[],
                        None,
                        None,
                    )
                    .map(|_| ()),
                    s.runner_clear(Some("audit"), false, None).map(|_| ()),
                ]);
            }
            results.push(match capability {
                "briefing" => s.briefing_set(Some("matrix")).map(|_| ()),
                "builds" => s.build_budget("missing", 1).map(|_| ()),
                "merge" => s.merge_approve("missing", None, false).map(|_| ()),
                "spawn" => s
                    .spawn_specialist("audit", "test", None, Some("missing"), false)
                    .map(|_| ()),
                "runners" => s.runner_list(None).map(|_| ()),
                "restart" => s.restart(false, true, None).map(|_| ()),
                "timezone" => s.timezone_set("UTC").map(|_| ()),
                _ => unreachable!(),
            });
            for result in results {
                // Missing-build errors demonstrate that authorized calls reached resource lookup;
                // denied calls must stop at the Service gate before opening/mutating Board state.
                let denied = result
                    .as_ref()
                    .err()
                    .is_some_and(|e| e.to_string().contains("permission denied"));
                assert_eq!(
                    denied, !admitted,
                    "{capability}/{token}/{actor}/{enabled}: {result:?}"
                );
            }
            if !admitted {
                assert!(!dir.path().join(".autobuild/board.db").exists());
            }
        }
    }
}

#[test]
fn reactive_routing_and_summary_authority_follow_active_configuration() {
    let dir = repo(
        "[roles.feedback]\nkind='reactive'\nprompt='Respond'\n[channels.feedback]\nresponder='feedback'\n[channels.other]\n",
    );
    let service = |actor: &str| Service::for_repo(dir.path().into(), actor.into(), None).unwrap();
    let user = service("user");
    for (author, body, reason) in [
        ("user", "hello", "user_message"),
        ("external:bot", "hello", "external_agent_message"),
        ("system", "hello", "channel_activity"),
        ("user", "@feedback hello", "mention"),
        ("schedule:daily", "@feedback hello", "schedule"),
    ] {
        let msg = service(author)
            .msg_post("feedback", body, None, &[])
            .unwrap();
        let wakes = user
            .open_board()
            .unwrap()
            .list_pending_wakes(Some("feedback"))
            .unwrap();
        let matching: Vec<_> = wakes
            .iter()
            .filter(|w| w.message_id == Some(msg.id))
            .collect();
        assert_eq!(matching.len(), 1);
        assert_eq!(matching[0].reason, reason);
    }
    for (author, body, expected) in [
        ("user", "@feedback", 1),
        ("feedback", "@feedback", 0),
        ("user", "`@feedback`", 0),
        ("user", "\\@feedback", 0),
        ("user", "@unknown", 0),
    ] {
        let msg = service(author).msg_post("other", body, None, &[]).unwrap();
        let wakes = user
            .open_board()
            .unwrap()
            .list_pending_wakes(Some("feedback"))
            .unwrap();
        assert_eq!(
            wakes
                .iter()
                .filter(|w| w.message_id == Some(msg.id))
                .count(),
            expected
        );
    }
    service("feedback")
        .msg_pin_summary("#feedback", "triaged")
        .unwrap();
    assert!(service("feedback").msg_pin_summary("other", "no").is_err());
    assert!(
        service("feedback:forged")
            .msg_pin_summary("feedback", "no")
            .is_err()
    );
    fs::create_dir_all(dir.path().join(".autobuild")).unwrap();
    fs::write(
        dir.path().join(".autobuild/local.toml"),
        "[roles.feedback]\nenabled=false\n",
    )
    .unwrap();
    let disabled = service("user");
    let msg = disabled
        .msg_post("feedback", "@feedback quiet", None, &[])
        .unwrap();
    assert!(
        !disabled
            .open_board()
            .unwrap()
            .list_pending_wakes(Some("feedback"))
            .unwrap()
            .iter()
            .any(|w| w.message_id == Some(msg.id))
    );
    assert!(
        service("feedback")
            .msg_pin_summary("feedback", "no")
            .is_err()
    );
}

#[test]
fn reactive_resume_is_operator_only_and_preserves_disabled_role_configuration() {
    let dir = repo(
        "[channels.feedback]\nresponder='feedback'\n[roles.feedback]\nkind='reactive'\nenabled=false\nprompt='Feedback'\nallow=['*']\n[roles.audit]\nkind='specialist'\nprompt='Audit'\n",
    );
    let service = |actor: &str| Service::for_repo(dir.path().into(), actor.into(), None).unwrap();
    for actor in ["feedback", "feedback:build", "audit:build"] {
        assert!(service(actor).role_resume("feedback").is_err());
    }
    for actor in ["director", "user"] {
        let state = service(actor).role_resume("feedback").unwrap();
        assert!(!state.paused);
        assert_eq!(state.resumed_by.as_deref(), Some(actor));
        assert!(state.window_floor_at.is_some());
        assert!(service(actor).role_resume("missing").is_err());
        assert!(service(actor).role_resume("audit").is_err());
    }
    let roles = service("user").role_list().unwrap();
    let feedback = roles.iter().find(|r| r["name"] == "feedback").unwrap();
    assert_eq!(feedback["enabled"], false);
    assert_eq!(feedback["paused"], false);
    assert_eq!(feedback["responder_for"], serde_json::json!(["feedback"]));
    assert_eq!(feedback["circuit_breaker"]["resumed_by"], "user");
    let status = service("user").status(false).unwrap();
    assert_eq!(status.custom_roles, roles);
}

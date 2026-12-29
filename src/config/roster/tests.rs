use super::*;

fn checkout() -> &'static Path {
    Path::new("/shop")
}

fn sources(base: &str, local: Option<&str>) -> ConfigSources {
    ConfigSources {
        base: Some(base.as_bytes().to_vec()),
        local: local.map(|s| s.as_bytes().to_vec()),
        primary_label: PERSONAL_CONFIG_LABEL,
    }
}

fn preview(body: &str) -> Result<ResolvedRoster> {
    ResolvedRoster::from_sources(
        &sources(&format!("role_version=1\n{body}"), None),
        checkout(),
    )
}

#[test]
fn generated_round_trip_and_omissions() -> Result<()> {
    let doc = RosterDocument::generated("shop-lead")?;
    let parsed: RosterDocument = toml::from_str(&toml::to_string(&doc)?)?;
    let roster = parsed.resolve(checkout())?;
    let reloaded: RosterDocument = toml::from_str(&toml::to_string(&parsed)?)?;
    assert_eq!(reloaded, doc);
    assert_eq!(reloaded.resolve(checkout())?, roster);
    assert_eq!(
        roster.iter().map(|(n, _)| n).collect::<Vec<_>>(),
        [
            "code-reviewer",
            "coder",
            "lead",
            "plan-reviewer",
            "planner",
            "reconciler",
            "shop-lead",
            "tester"
        ]
    );
    roster.validate_for_build("shop-lead")?;
    assert!(roster.validate_for_build("director").is_err());
    for (name, role) in roster.iter() {
        if name == "shop-lead" {
            assert_eq!(role.skill.as_deref(), Some("director"));
            assert_eq!(
                role.allow,
                [
                    "briefing", "builds", "merge", "spawn", "runners", "timezone"
                ]
            );
            assert_eq!(role.home.as_deref(), Some(checkout()));
            assert!(!role.instantiable);
        } else {
            assert!(role.instantiable && role.assignment_only && role.home.is_none());
            assert_eq!(role.skill.as_deref(), Some(name));
            if name == "lead" {
                assert_eq!(role.allow, ["spawn"]);
            } else {
                assert_eq!(role.kind, Kind::Specialist);
                assert!(role.allow.is_empty());
            }
        }
        assert_eq!(role.write_access, matches!(name, "coder" | "reconciler"));
        assert_eq!(
            role.launch.runner,
            if name.ends_with("-reviewer") {
                "codex"
            } else {
                "claude"
            }
        );
        let mut reduced = doc.clone();
        reduced.0["roles"].as_table_mut().unwrap().remove(name);
        let active = reduced.resolve(checkout())?;
        assert!(active.get(name).is_none());
        assert_eq!(
            active.validate_for_build("shop-lead").is_err(),
            matches!(name, "shop-lead" | "lead")
        );
    }
    for body in [
        "",
        "[roles]",
        "[roles.default]",
        "[roles.x]\nkind='reactive'\nenabled=false",
    ] {
        assert_eq!(preview(body)?.iter().count(), 0);
    }
    Ok(())
}

#[test]
fn sparse_launch_fields_are_independent_in_both_layouts() -> Result<()> {
    let raw = r#"role_version=1
[roles.default]
home="."
runner="agy"
model="base"
args=["a"]
[roles.owner]
kind="project-lead"
model="override"
mode="interactive"
health_check_interval_seconds=0
[roles.helper]
kind="reactive"
skill="director"
runner="codex"
home="ops"
args=[]
instantiable=false
[roles.other]
kind="specialist"
assignment_only=true
[roles.coder]
kind="specialist"
home="/shared"
instantiable=true
"#;
    let doc: RosterDocument = toml::from_str(raw)?;
    let written: Table = toml::from_str(&toml::to_string(&doc)?)?;
    assert_eq!(written, raw.parse::<Table>()?);
    for primary_label in [CONFIG_FILE, PERSONAL_CONFIG_LABEL] {
        let src = ConfigSources {
            primary_label,
            ..sources(raw, None)
        };
        let roster = ResolvedRoster::from_sources(&src, checkout())?;
        let owner = roster.get("owner").unwrap();
        let options = owner.project_lead.as_ref().unwrap();
        assert_eq!(options.runner, "agy");
        assert_eq!(options.model.as_deref(), Some("override"));
        assert_eq!(options.args, ["a"]);
        assert_eq!(options.mode, DirectorMode::Interactive);
        assert_eq!(options.health_check_interval_seconds, 0);
        assert_eq!(
            options.fallback_after_seconds,
            DEFAULT_FALLBACK_AFTER_SECONDS
        );
        assert_eq!(owner.home.as_deref(), Some(checkout()));
        let helper = roster.get("helper").unwrap();
        assert!(helper.allow.is_empty() && !helper.instantiable && helper.project_lead.is_none());
        assert_eq!(
            helper.launch,
            ResolvedRoleRunner {
                runner: "codex".into(),
                model: Some("base".into()),
                args: vec![]
            }
        );
        assert_eq!(helper.home, Some(checkout().join("ops")));
        let other = roster.get("other").unwrap();
        assert!(!other.instantiable && !other.has_bare_instance());
        let coder = roster.get("coder").unwrap();
        assert!(coder.instantiable && !coder.write_access);
        assert_eq!(coder.home.as_deref(), Some(Path::new("/shared")));
    }
    Ok(())
}

#[test]
fn references_require_live_bare_roles_and_an_instantiable_lead() -> Result<()> {
    for fields in [
        "",
        "enabled=false\nhome='.'",
        "assignment_only=true",
        "home='.'",
    ] {
        let body = format!(
            "[roles.owner]\nkind='project-lead'\n{fields}\n[roles.lead]\nkind='build-lead'\ninstantiable=true"
        );
        let valid = fields == "home='.'";
        assert_eq!(preview(&body)?.validate_for_build("owner").is_ok(), valid);
        assert_eq!(
            preview(&format!("{body}\n[channels.ops]\nresponder='owner'")).is_ok(),
            valid
        );
    }
    for kind in ["build-lead", "reactive", "specialist"] {
        let body = format!(
            "[roles.default]\nhome='.'\n[roles.owner]\nkind='project-lead'\n[roles.lead]\nkind='{kind}'"
        );
        assert!(preview(&body)?.validate_for_build("owner").is_err());
        assert_eq!(
            preview(&format!("{body}\n[channels.ops]\nresponder='lead'")).is_ok(),
            kind == "reactive"
        );
    }
    assert!(preview("[channels.ops]\nresponder='director'").is_err());
    preview("[channels.ops]\nresponder='director'\nenabled=false")?;
    for prefix in ["", "[channels.ops]\nenabled=false"] {
        assert!(
            preview(&format!(
                "{prefix}\n[schedules.tick]\ncron='0 0 * * *'\nchannel='ops'\nmessage='check'"
            ))
            .is_err()
        );
    }
    Ok(())
}

#[test]
fn strict_declarations_even_when_disabled() {
    for name in [
        "", "user", "Bad", "guide", "tickets", "ab-guide", "codex-2", "lead", "default", "planner",
    ] {
        assert!(RosterDocument::generated(name).is_err(), "{name}");
    }
    for field in [
        "runner='sh:'",
        "skill='../bad'",
        "skill='guide'",
        "skill='tickets'",
        "skill='.agents/skills/ab-guide/SKILL.md'",
        r"skill='.autobuild\skills\ab-tickets\SKILL.md'",
        "home='  '",
        "home='.'\nassignment_only=true",
        "allow=['unknown']",
        "unknown=true",
        "fallback_after_seconds=0",
        "fallback_cooldown_seconds=31536001",
        "health_check_interval_seconds=31536001",
        "fallback.runner='wrong'",
        "fallback.runner='agy'\nfallback.extra=true",
    ] {
        let error = preview(&format!(
            "[roles.shop]\nkind='project-lead'\nenabled=false\n{field}"
        ))
        .unwrap_err();
        assert!(
            error.to_string().contains("roles.shop"),
            "{field}: {error:#}"
        );
    }
    for body in [
        "[director]",
        "[roles.default]\nallow=[]",
        "[roles.default]\nrunner='bad'",
        "[roles.x]\nkind='reactive'\nmode='reactive'",
        "[roles.x]\nkind='specialist'\nmax_turns_per_hour=1",
        "[roles.x]\nkind='reactive'\nwrite_access=true",
        "[roles.x]\nkind='reactive'\nmax_turns_per_hour=1001",
        "[roles.x]\nkind='other'",
        "[roles.x]",
    ] {
        assert!(preview(body).is_err(), "{body}");
    }
    for version in ["1", "2", "'1'"] {
        let src = sources(&format!("role_version={version}"), None);
        assert!(
            Config::from_sources(&src)
                .unwrap_err()
                .to_string()
                .contains("role_version")
        );
        assert_eq!(
            ResolvedRoster::from_sources(&src, checkout()).is_ok(),
            version == "1"
        );
    }
}

#[test]
fn local_tuning_cannot_grant_authority_or_repair_bad_primary() -> Result<()> {
    let base = "role_version=1\n[roles.default]\nrunner='agy'\n[roles.shop]\nkind='project-lead'\nfallback.runner='claude'\n[roles.helper]\nkind='reactive'";
    let load = |base, local| ResolvedRoster::from_sources(&sources(base, Some(local)), checkout());
    let roster = load(
        base,
        "[roles.default]\nmodel='local'\n[roles.shop]\nargs=[]\nfallback.model='backup'\n[roles.helper]\nrunner='codex'",
    )?;
    let lead = roster.get("shop").unwrap().project_lead.as_ref().unwrap();
    assert_eq!(lead.model.as_deref(), Some("local"));
    let fb = lead.fallback.as_ref().unwrap();
    assert_eq!(fb.runner, "claude");
    assert_eq!(fb.model.as_deref(), Some("backup"));
    assert_eq!(roster.get("helper").unwrap().launch.runner, "codex");
    for local in [
        "[director]",
        "role_version=1",
        "[roles.new]",
        "roles.helper.kind='specialist'",
        "roles.helper.mode='interactive'",
        "roles.shop.home='.'",
        "roles.shop.allow=['*']",
        "roles.shop.instantiable=true",
        "roles.shop.skill='lead'",
        "roles.shop.enabled=true",
        "roles.default.assignment_only=true",
        "roles.shop.fallback.bad=1",
        "roles.shop.fallback.runner='bad'",
        "roles.default.runner=2",
    ] {
        let err = load(base, local).unwrap_err();
        assert!(
            err.to_string().contains(LOCAL_CONFIG_LABEL),
            "{local}: {err:#}"
        );
    }
    let error = load(
        &base.replace("'agy'", "'bad'"),
        "roles.default.runner='agy'",
    )
    .unwrap_err();
    assert!(error.to_string().contains(PERSONAL_CONFIG_LABEL));
    Ok(())
}

#[test]
fn legacy_implicit_membership_and_director_precedence() -> Result<()> {
    for base in [
        None,
        Some(""),
        Some("[roles]"),
        Some("[roles.default]\nrunner='agy'\nargs=['x']\n[roles.director]\nmodel='ignored'"),
        Some(
            "[roles.helper]\nkind='specialist'\nskill='tools/custom.md'\nwrite_access=true\nallow=['spawn']\n[roles.off]\nkind='reactive'\nenabled=false",
        ),
    ] {
        let src = ConfigSources {
            base: base.map(|s| s.as_bytes().to_vec()),
            ..Default::default()
        };
        let old = Config::from_sources(&src)?;
        let roster = ResolvedRoster::from_sources(&src, checkout())?;
        for &name in skills::ALL_ROLES {
            assert_eq!(roster.get(name).unwrap().launch, old.resolve_role(name));
        }
        assert!(roster.get("off").is_none());
        if old.custom_role("helper").is_some() {
            let helper = roster.get("helper").unwrap();
            assert!(helper.write_access);
            assert_eq!(helper.skill.as_deref(), Some("tools/custom.md"));
            assert_eq!(helper.allow, ["spawn"]);
        }
    }
    let src = sources(
        "[roles.default]\nmodel='ignored'\n[roles.director]\nargs=['ignored']\n[director]\nrunner='agy'\nfallback.runner='claude'",
        Some("[director]\nrunner='codex'\nfallback.model='backup'"),
    );
    let old = Config::from_sources(&src)?;
    let roster = ResolvedRoster::from_sources(&src, checkout())?;
    let director = roster.get("director").unwrap();
    assert_eq!(
        director.launch,
        ResolvedRoleRunner {
            runner: "codex".into(),
            model: None,
            args: vec![]
        }
    );
    assert_eq!(director.project_lead.as_ref(), Some(&old.director));
    Ok(())
}

#[test]
fn migration_marker_is_checkout_primary_only_and_reserves_director() -> Result<()> {
    let base = "role_version=1\ndirector_migration={version=1,project_lead='boss'}\n[roles.boss]\nkind='project-lead'\nhome='.'";
    assert!(config_warnings_from_sources(&sources(base, None)).is_empty());
    for invalid in [
        base.replace("version=1,", "version=2,"),
        base.replace("version=1,", "version=1,extra=1,"),
        base.replace("role_version=1", ""),
        base.replace("home='.'", "home='other'"),
        format!("{base}\n[roles.director]\nkind='reactive'"),
        format!("{base}\n[roles.other]\nkind='project-lead'"),
    ] {
        assert!(
            ResolvedRoster::from_sources(&sources(&invalid, None), checkout()).is_err(),
            "{invalid}"
        );
    }
    for local in [
        "director_migration={version=1,project_lead='boss'}",
        "[roles.director]\nmodel='unused'\nmode='interactive'",
        "[director]\nmodel='a'\n[roles.boss]\nmodel='b'",
    ] {
        assert!(ResolvedRoster::from_sources(&sources(base, Some(local)), checkout()).is_err());
    }
    let kept = base.replace("boss", "director");
    let role = ResolvedRoster::from_sources(
        &sources(
            &kept,
            Some("[director]\nmodel='active'\n[roles.director]\nmodel='dead'"),
        ),
        checkout(),
    )?;
    assert_eq!(
        role.get("director").unwrap().launch.model.as_deref(),
        Some("active")
    );
    Ok(())
}

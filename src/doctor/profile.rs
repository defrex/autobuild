//! Render only allowlisted metadata. Never print an error chain or raw input.
use crate::config::profile::ProfileSnapshot;
use serde_json::json;
use std::{collections::BTreeMap, path::Path};

pub fn run(path: &Path, json: bool) -> bool {
    let snapshot = match ProfileSnapshot::load(path, &Default::default(), &Default::default()) {
        Ok(s) => s,
        Err(e) => {
            let summary = format!("{}: {e}", path.display());
            if json {
                println!(
                    "{}",
                    json!({"ok":false,"checks":[{"id":"profile","status":"fail","summary":summary}]})
                )
            } else {
                eprintln!("{summary}")
            }
            return false;
        }
    };
    let p = snapshot.current();
    let repos = p
        .repos
        .iter()
        .map(|(name, repo)| {
            let summary = json!({
                "base_branch": repo.base_branch,
                "forge": repo.forge.provider,
                "merge_policy": repo.forge.merge_policy,
                "tracker": repo.tracker,
                "verify_count": repo.verify.resolved_commands().len()
            });
            (name, summary)
        })
        .collect::<BTreeMap<_, _>>();
    // Legacy local overlays can supply a private skill path.
    let skills = p
        .skills
        .iter()
        .filter(|(name, _)| p.origins[&format!("roles.{name}.skill")].layer != "local")
        .collect::<BTreeMap<_, _>>();
    let trackers = p
        .trackers
        .iter()
        .map(|(name, t)| (name, &t.source))
        .collect::<BTreeMap<_, _>>();
    let roles = p
        .roster
        .iter()
        .map(|(name, r)| (name, &r.home))
        .collect::<BTreeMap<_, _>>();
    let report = json!({
        "ok": true,
        "checks": [{"id": "profile", "status": "pass", "summary": "Offline candidate only"}],
        "state_dir": p.state_dir,
        "checkouts": p.checkouts,
        "repos": repos,
        "trackers": trackers,
        "roles": roles,
        "skills": skills,
        "channels": p.channels.keys().collect::<Vec<_>>(),
        "hooks": p.hooks.keys().collect::<Vec<_>>(),
        "schedules": p.schedules.keys().collect::<Vec<_>>(),
        "runtime":{"max_concurrent_turns":p.runtime.max_concurrent_turns,"turn_timeout_seconds":p.runtime.turn_timeout_seconds},"origins": p.origins
    });
    if json {
        println!("{report}")
    } else {
        println!("Offline profile candidate (no activation)");
        for key in [
            "state_dir",
            "runtime",
            "checkouts",
            "repos",
            "trackers",
            "roles",
            "skills",
            "channels",
            "hooks",
            "schedules",
        ] {
            println!("{key}  {}", report[key]);
        }
        for (key, o) in &p.origins {
            println!(
                "{key}  {} {} {} ({}, base {})",
                o.source,
                o.layer,
                o.key,
                o.file.display(),
                o.base.display()
            );
        }
    }
    true
}

mod support;

use autobuild::board::{Board, overrides::NewRunnerOverride};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.insert(path.clone(), vec![]);
            files.extend(tree(&path));
        } else {
            files.insert(path.clone(), fs::read(&path).unwrap());
        }
    }
    files
}

fn doctor(root: &Path, body: &str, json: bool, ok: bool) -> String {
    let path = root.join("profile.toml");
    fs::write(&path, body).unwrap();
    let before = tree(root);
    let mut cmd = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), root);
    cmd.current_dir(root.join("outside"))
        .args(["doctor", "--profile", "../profile.toml"]);
    if json {
        cmd.arg("--json");
    }
    let output = cmd.output().unwrap();
    assert_eq!(before, tree(root));
    let text = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
    assert!(!text.contains("SECRET"));
    assert_eq!(output.status.code(), Some(if ok { 0 } else { 1 }), "{text}");
    if json {
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["ok"], ok)
    }
    text
}

#[test]
fn cookbook_from_outside_git_is_read_only_and_redacted() {
    let cookbook = include_str!("../skills/guide/references/cookbook.md");
    let blocks: Vec<_> = cookbook
        .split_once("## Preview Shop and private Docs together")
        .unwrap()
        .1
        .split("```toml-profile\n")
        .skip(1)
        .map(|s| s.split_once("```").unwrap().0)
        .collect();
    assert_eq!(blocks.len(), 4);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for dir in ["admin", "outside", "shop", "api", "web", "docs/.autobuild"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let plain = doctor(root, blocks[3], false, true);
    assert!(plain.contains("sysadmin"));
    for dir in ["api", "web", "docs"] {
        support::fixture_git(&root.join(dir), &["init", "-q"]);
    }
    fs::write(root.join("shop/team.toml"), blocks[0]).unwrap();
    let docs = root.join("docs/.autobuild");
    fs::write(
        docs.join("autobuild.toml"),
        r#"
verify.command='touch SECRET'
[director]
args=['SECRET']
[hooks.private]
command='touch SECRET'
[tickets]
source='command'
namespace='docs'
command=['touch','SECRET']
"#,
    )
    .unwrap();
    let local = docs.join("local.toml");
    fs::write(&local, "tickets.ready_assignee='SECRET'").unwrap();
    let mut board = Board::open_and_init(&docs.join("board.db")).unwrap();
    board
        .set_runner_override(
            &NewRunnerOverride {
                scope: "director".into(),
                runner: "codex".into(),
                args: vec!["SECRET".into()],
                model: None,
                ttl_seconds: 3600,
                reason: "SECRET".into(),
            },
            "user",
        )
        .unwrap();
    drop(board);
    let policy: Value = serde_json::from_str(&doctor(root, blocks[1], true, true)).unwrap();
    assert_eq!(policy["repos"].as_object().unwrap().len(), 3);
    assert_eq!(policy["trackers"].as_object().unwrap().len(), 2);
    assert_eq!(policy["roles"], serde_json::json!({}));
    for key in ["hooks", "channels", "schedules"] {
        assert_eq!(policy[key], serde_json::json!([]))
    }
    assert_eq!(
        policy["origins"]["repos.shop-api.verify.commands"]["source"],
        "shop"
    );
    assert_eq!(
        policy["origins"]["trackers.docs.ready_assignee"]["layer"],
        "local"
    );
    let active = format!("{}{}", blocks[1], blocks[2]);
    let p: Value = serde_json::from_str(&doctor(root, &active, true, true)).unwrap();
    assert_eq!(p["roles"].as_object().unwrap().len(), 3);
    assert_eq!(p["channels"][0], "shop-alerts");
    assert_eq!(p["schedules"][0], "shop-review");
    assert_eq!(p["origins"]["roles.docs-lead.runner"]["layer"], "runtime");
    assert!(doctor(root, &active, false, true).contains("roles.docs-lead.runner"));
    assert!(
        doctor(root, &active.replace("shop-lead", "docs-lead"), true, false).contains("conflicts")
    );
    assert!(
        doctor(
            root,
            &active.replace("shop-web = \"web\"", ""),
            false,
            false
        )
        .contains("checkouts.shop-web")
    );
    fs::write(
        &local,
        "roles.helper.kind='reactive'\nroles.helper.skill='SECRET'",
    )
    .unwrap();
    let with_private_skill =
        format!("{active}\n[imports.helper]\ncheckout='docs'\nroles.helper='helper'");
    doctor(root, &with_private_skill, true, true);
    for invalid in [
        "director.runner='SECRET'",
        "tickets.ready_assignee=' SECRET '",
        "director.args=['SECRET'",
    ] {
        fs::write(&local, invalid).unwrap();
        for json in [true, false] {
            assert!(doctor(root, &active, json, false).contains("local.toml"));
        }
    }
}

#[test]
fn live_team_and_private_bindings_resolve_from_outside() {
    let block = |tag: &str| {
        include_str!("../skills/guide/references/cookbook.md")
            .split_once(&format!("```{tag}\n"))
            .unwrap()
            .1
            .split_once("```")
            .unwrap()
            .0
    };
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for dir in [
        "outside",
        "admin",
        "shop/instructions",
        "api",
        "web",
        "mobile",
        "docs",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    for repo in ["api", "web", "mobile", "docs"] {
        support::init_quiet_git_repo(&root.join(repo));
    }
    fs::write(root.join("shop/team.toml"), block("toml-shop")).unwrap();
    fs::write(
        root.join("shop/instructions/coder.md"),
        "Team coding policy",
    )
    .unwrap();
    for (tag, n) in [("toml-shop-binding", 3), ("toml-private", 4)] {
        let body = block(tag);
        let v: Value = serde_json::from_str(&doctor(root, body, true, true)).unwrap();
        assert_eq!(v["repos"].as_object().unwrap().len(), n);
        assert_eq!(v["hooks"], serde_json::json!([]));
        assert!(
            v["origins"]["repos.api.verify.commands"]
                .to_string()
                .contains("team.toml")
        );
        assert!(v["roles"].get("coder").is_some());
        doctor(
            root,
            &body.replace("mobile = \"mobile\"", "mobile = \"missing\""),
            true,
            false,
        );
    }
    doctor(
        root,
        &block("toml-private").replace("roles.sysadmin", "roles.coder"),
        true,
        false,
    );
}

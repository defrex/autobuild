//! Product schedule durability, atomicity and authority.
use autobuild::{
    board::{Board, forge::Guarded},
    config::{Config, MissedPolicy, ScheduleConfig},
};
use chrono::{DateTime, Utc};
use std::cell::Cell;
fn t(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}
fn config(count: usize) -> Config {
    let mut c = Config::default();
    for i in 0..count {
        c.schedules.insert(
            format!("test{i}"),
            ScheduleConfig {
                cron: Some("* * * * *".into()),
                channel: Some("general".into()),
                message: Some("@director hello".into()),
                missed: MissedPolicy::Each,
                ..Default::default()
            },
        );
    }
    c
}
fn setup() -> (tempfile::TempDir, Board) {
    let dir = tempfile::tempdir().unwrap();
    let mut b = Board::open_and_init(&dir.path().join("board.db")).unwrap();
    b.take_over_supervisor_lease(None, "test", 30).unwrap();
    b.tick_schedules(&config(1), "test", t("2019-12-31T23:59:00Z"), &|| false)
        .unwrap();
    (dir, b)
}
#[test]
fn replay_ten_years_and_reopen() {
    let (dir, mut b) = setup();
    let start = std::time::Instant::now();
    b.tick_schedules(&config(1), "test", t("2030-01-01T00:00:00Z"), &|| false)
        .unwrap();
    eprintln!("ten-year board {:?}", start.elapsed());
    let s = b.list_schedule_states().unwrap();
    assert_eq!(s[0].fire_count, 100);
    assert_eq!(
        b.read_messages(Some("escalations"), None, None, 10)
            .unwrap()[0]
            .body,
        "Schedule test0: dropped 5260221 earlier occurrences (replaying newest 100)."
    );
    assert!(
        b.list_pending_wakes(Some("director"))
            .unwrap()
            .iter()
            .filter(|w| w.message_id.is_some())
            .any(|w| w.reason == "schedule")
    );
    drop(b);
    let mut b = Board::open_and_init(&dir.path().join("board.db")).unwrap();
    b.tick_schedules(&config(1), "test", t("2030-01-01T00:00:00Z"), &|| false)
        .unwrap();
    assert_eq!(b.list_schedule_states().unwrap()[0].fire_count, 100);
}
#[test]
fn fencing_cancellation_and_manual_cursor() {
    let (_dir, mut b) = setup();
    let before = serde_json::to_value(b.list_schedule_states().unwrap()).unwrap();
    assert!(
        b.tick_schedules(&config(1), "wrong", t("2030-01-01T00:00:00Z"), &|| false)
            .unwrap()
            .is_fenced()
    );
    assert!(
        b.tick_schedules(&config(1), "test", t("2030-01-01T00:00:00Z"), &|| true)
            .is_err()
    );
    assert_eq!(
        serde_json::to_value(b.list_schedule_states().unwrap()).unwrap(),
        before
    );
    b.run_schedule(&config(1), "test0", t("2030-01-01T00:00:00Z"))
        .unwrap();
    let after = b.list_schedule_states().unwrap();
    assert_eq!(
        after[0].next_fire_at,
        before[0]["next_fire_at"].as_str().unwrap()
    );
    assert_eq!(after[0].fire_count, 1);
}
#[test]
fn sixty_four_schedule_measurement() {
    let (_dir, mut b) = setup();
    let c = config(64);
    b.tick_schedules(&c, "test", t("2019-12-31T23:59:00Z"), &|| false)
        .unwrap();
    let start = std::time::Instant::now();
    let result = b
        .tick_schedules(&c, "test", t("2030-01-01T00:00:00Z"), &|| false)
        .unwrap();
    eprintln!("64 ten-year schedules {:?}", start.elapsed());
    assert_eq!(result, Guarded::Done(6400));
    let states = b.list_schedule_states().unwrap();
    assert_eq!(states.len(), 64);
    assert!(states.iter().all(|s| s.fire_count == 100));
}

#[test]
fn replay_sql_failure_rolls_back_and_releases_renewal_lock() {
    let (dir, mut b) = setup();
    b.conn().execute_batch("CREATE TRIGGER fail_second_schedule BEFORE INSERT ON messages WHEN NEW.author LIKE 'schedule:%' AND EXISTS(SELECT 1 FROM messages WHERE author LIKE 'schedule:%') BEGIN SELECT RAISE(ABORT,'injected failure'); END;").unwrap();
    let before = serde_json::to_value(b.list_schedule_states().unwrap()).unwrap();
    assert!(
        b.tick_schedules(&config(1), "test", t("2030-01-01T00:00:00Z"), &|| false)
            .is_err()
    );
    assert_eq!(
        serde_json::to_value(b.list_schedule_states().unwrap()).unwrap(),
        before
    );
    assert!(b.read_messages(None, None, None, 100).unwrap().is_empty());
    assert!(b.list_pending_wakes(None).unwrap().is_empty());
    let mut other = Board::open_and_init(&dir.path().join("board.db")).unwrap();
    assert!(other.renew_supervisor_lease("test", 30).unwrap());
    b.conn()
        .execute_batch("DROP TRIGGER fail_second_schedule")
        .unwrap();
    b.tick_schedules(&config(1), "test", t("2030-01-01T00:00:00Z"), &|| false)
        .unwrap();
    assert_eq!(b.list_schedule_states().unwrap()[0].fire_count, 100);
}
// The final polls cover 100 posts, the truncation warning and the commit.
fn replay_poll_count(now: DateTime<Utc>) -> usize {
    let (_dir, mut b) = setup();
    let checks = Cell::new(0);
    let result = b
        .tick_schedules(&config(1), "test", now, &|| {
            checks.set(checks.get() + 1);
            false
        })
        .unwrap();
    assert_eq!(result, Guarded::Done(100));
    assert!(checks.get() >= 102);
    checks.get()
}

#[test]
fn slow_replay_does_not_exhaust_cron_budget() {
    let now = t("2020-01-01T02:00:00Z");
    let count = replay_poll_count(now);
    let (_dir, mut b) = setup();
    let checks = Cell::new(0);
    let result = b
        .tick_schedules(&config(1), "test", now, &|| {
            checks.set(checks.get() + 1);
            if checks.get() == count - 50 {
                std::thread::sleep(std::time::Duration::from_millis(1100));
            }
            false
        })
        .unwrap();
    assert_eq!(checks.get(), count);
    assert_eq!(result, Guarded::Done(100));
    assert_eq!(b.list_schedule_states().unwrap()[0].fire_count, 100);
    assert_eq!(
        b.read_messages(Some("general"), None, None, 101)
            .unwrap()
            .len(),
        100
    );
    let warnings = b.read_messages(Some("escalations"), None, None, 2).unwrap();
    assert_eq!(warnings.len(), 1);
    assert_eq!(
        warnings[0].body,
        "Schedule test0: dropped 21 earlier occurrences (replaying newest 100)."
    );
}

#[test]
fn cancellation_during_replay_rolls_back() {
    let now = t("2020-01-01T02:00:00Z");
    let cancel_at = replay_poll_count(now) - 50;
    let (_dir, mut b) = setup();
    let before = serde_json::to_value(b.list_schedule_states().unwrap()).unwrap();
    let checks = Cell::new(0);
    assert!(
        b.tick_schedules(&config(1), "test", now, &|| {
            checks.set(checks.get() + 1);
            checks.get() == cancel_at
        })
        .is_err()
    );
    assert_eq!(checks.get(), cancel_at);
    assert_eq!(
        serde_json::to_value(b.list_schedule_states().unwrap()).unwrap(),
        before
    );
    assert!(b.read_messages(None, None, None, 100).unwrap().is_empty());
    assert!(b.list_pending_wakes(None).unwrap().is_empty());
}

#[test]
fn cancellation_immediately_before_commit_rolls_back() {
    let (_dir, mut b) = setup();
    let checks = Cell::new(0);
    b.tick_schedules(&config(1), "test", t("2020-01-01T00:01:00Z"), &|| {
        checks.set(checks.get() + 1);
        false
    })
    .unwrap();
    let count = checks.get();
    let (_dir, mut b) = setup();
    let checks = Cell::new(0);
    assert!(
        b.tick_schedules(&config(1), "test", t("2020-01-01T00:01:00Z"), &|| {
            checks.set(checks.get() + 1);
            checks.get() == count
        })
        .is_err()
    );
    assert_eq!(b.list_schedule_states().unwrap()[0].fire_count, 0);
    assert!(b.read_messages(None, None, None, 100).unwrap().is_empty());
    assert!(b.list_pending_wakes(None).unwrap().is_empty());
}
#[test]
fn manual_service_authority_list_and_cli_json() {
    use autobuild::service::Service;
    use std::{fs, process::Command};
    let dir = tempfile::tempdir().unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .unwrap()
            .success()
    );
    fs::create_dir(dir.path().join(".autobuild")).unwrap();
    fs::write(dir.path().join("autobuild.toml"),"[schedules.daily]\ncron='@daily'\nchannel='general'\nmessage='@director hi'\ntimezone='america/toronto'\n").unwrap();
    let service = |actor: &str| Service::for_repo(dir.path().into(), actor.into(), None).unwrap();
    let entries = service("user").schedule_list().unwrap();
    assert_eq!(entries[0]["configured_timezone"], "America/Toronto");
    assert!(entries[0]["next_fire_at"].is_null());
    for actor in ["lead:test", "coder:test", "external"] {
        assert!(service(actor).schedule_run("daily").is_err(), "{actor}");
    }
    let m = service("director").schedule_run("daily").unwrap();
    assert_eq!(m.author, "schedule:daily");
    assert_eq!(
        service("user").status(false).unwrap().schedules[0]["fire_count"],
        1
    );
    let output = Command::new(env!("CARGO_BIN_EXE_ab"))
        .args(["schedule", "list", "--json"])
        .env_remove("AB_BUILD")
        .env_remove("AB_TURN_ID")
        .env_remove("AB_ROLE")
        .env("AB_REPO_ROOT", dir.path())
        .env("AB_ACTOR", "user")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let entries: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(entries[0]["fire_count"], 1);
}

#[test]
fn lease_keeper_renews_after_large_tick() {
    use autobuild::supervisor::lifecycle::{LeaseKeeper, ShutdownSignal};
    use std::sync::{Arc, atomic::AtomicBool};
    use std::time::{Duration, Instant};
    let (dir, mut b) = setup();
    let keeper = LeaseKeeper::spawn(
        dir.path().join("board.db"),
        "test".into(),
        ShutdownSignal::new(),
        Arc::new(AtomicBool::new(false)),
        Duration::from_millis(10),
        |_| {},
    );
    b.tick_schedules(&config(1), "test", t("2030-01-01T00:00:00Z"), &|| false)
        .unwrap();
    let initial = b.observe_supervisor_lease().unwrap().unwrap().expires_at;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if b.observe_supervisor_lease().unwrap().unwrap().expires_at != initial {
            break;
        }
        assert!(Instant::now() < deadline, "keeper did not renew");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(keeper);
}
#[test]
fn policies_reconciliation_and_disabled_target() {
    let (_dir, mut b) = setup();
    let mut c = config(1);
    c.schedules.get_mut("test0").unwrap().missed = MissedPolicy::Skip;
    b.tick_schedules(&c, "test", t("2020-01-01T01:00:00Z"), &|| false)
        .unwrap();
    assert_eq!(b.list_schedule_states().unwrap()[0].fire_count, 0);
    c.schedules.get_mut("test0").unwrap().missed = MissedPolicy::Once;
    b.tick_schedules(&c, "test", t("2020-01-01T02:00:00Z"), &|| false)
        .unwrap();
    assert_eq!(b.list_schedule_states().unwrap()[0].fire_count, 1);
    c.schedules.get_mut("test0").unwrap().enabled = false;
    b.tick_schedules(&c, "test", t("2020-01-01T03:00:00Z"), &|| false)
        .unwrap();
    assert!(b.list_schedule_states().unwrap().is_empty());
    c.schedules.get_mut("test0").unwrap().enabled = true;
    b.tick_schedules(&c, "test", t("2020-01-01T04:00:00Z"), &|| false)
        .unwrap();
    assert_eq!(b.list_schedule_states().unwrap()[0].fire_count, 0);
    assert_eq!(
        b.list_schedule_states().unwrap()[0].next_fire_at,
        "2020-01-01T04:01:00+00:00"
    );
}

#[test]
fn local_override_validation_and_disabled_definitions() {
    use autobuild::service::Service;
    use std::{fs, process::Command};
    let dir = tempfile::tempdir().unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .unwrap()
            .success()
    );
    fs::create_dir(dir.path().join(".autobuild")).unwrap();
    let primary = dir.path().join("autobuild.toml");
    let local = dir.path().join(".autobuild/local.toml");
    fs::write(
        &primary,
        "[schedules.test]\ncron='@daily'\nchannel='general'\nmessage='hello'\n",
    )
    .unwrap();
    fs::write(&local,"[schedules.test]\ncron='@hourly'\nchannel='intake'\nmessage='local'\ntimezone='utc'\nmissed='each'\nenabled=false\n[schedules.personal]\nenabled=false\n").unwrap();
    let s = Service::for_repo(dir.path().into(), "user".into(), None).unwrap();
    assert!(!s.config.schedules["test"].enabled);
    assert_eq!(s.config.schedules["test"].cron.as_deref(), Some("@hourly"));
    assert!(s.schedule_run("test").is_err());
    fs::remove_file(&local).unwrap();
    for body in [
        "cron='* * * * * *'\nchannel='general'\nmessage='hi'",
        "cron='@daily'\nchannel='build-any'\nmessage='hi'",
        "cron='@daily'\nchannel='unknown'\nmessage='hi'",
        "cron='@daily'\nchannel='general'\nmessage=' '",
        "enabled=false\ntimezone='bogus'",
        "enabled=false\nmissed='unknown'",
    ] {
        fs::write(&primary, format!("[schedules.test]\n{body}\n")).unwrap();
        assert!(
            Service::for_repo(dir.path().into(), "user".into(), None).is_err(),
            "{body}"
        );
    }
}
#[test]
fn timezone_fingerprint_and_target_pause() {
    let (_dir, mut b) = setup();
    let mut c = config(1);
    b.conn().execute("INSERT INTO board_settings(key,value,source,updated_at) VALUES('display_timezone','America/Toronto','set','now')",[]).unwrap();
    b.tick_schedules(&c, "test", t("2020-01-01T00:00:00Z"), &|| false)
        .unwrap();
    assert_eq!(b.list_schedule_states().unwrap()[0].fire_count, 0);
    b.conn()
        .execute(
            "INSERT INTO channels(id,kind,created_at) VALUES('feedback','custom','now')",
            [],
        )
        .unwrap();
    c.channels.insert(
        "feedback".into(),
        autobuild::config::ChannelConfig {
            enabled: false,
            ..Default::default()
        },
    );
    c.schedules.get_mut("test0").unwrap().channel = Some("feedback".into());
    b.tick_schedules(&c, "test", t("2020-01-01T00:01:00Z"), &|| false)
        .unwrap();
    let due = b.list_schedule_states().unwrap()[0].next_fire_at.clone();
    b.tick_schedules(&c, "test", t("2020-01-01T00:05:00Z"), &|| false)
        .unwrap();
    assert_eq!(b.list_schedule_states().unwrap()[0].next_fire_at, due);
    c.channels.get_mut("feedback").unwrap().enabled = true;
    b.tick_schedules(&c, "test", t("2020-01-01T00:05:00Z"), &|| false)
        .unwrap();
    assert_eq!(b.list_schedule_states().unwrap()[0].fire_count, 4);
}

#[test]
fn schedule_cap_and_name_grammar() {
    let mut c = config(64);
    c.validate().unwrap();
    c.schedules.insert(
        "65".into(),
        ScheduleConfig {
            enabled: false,
            ..Default::default()
        },
    );
    assert!(c.validate().is_err());
    for name in ["", "bad.name", "bad name", "é", &"a".repeat(65)] {
        let mut c = Config::default();
        c.schedules.insert(
            name.into(),
            ScheduleConfig {
                enabled: false,
                ..Default::default()
            },
        );
        assert!(c.validate().is_err(), "{name}");
    }
}

#[test]
fn sixty_four_toronto_backlogs_do_not_starve() {
    assert_eq!(
        jiff_tzdb::VERSION,
        Some(chrono_tz::IANA_TZDB_VERSION),
        "update the paired TZif dependency with chrono-tz"
    );
    let (_dir, mut b) = setup();
    let mut c = config(64);
    for s in c.schedules.values_mut() {
        s.timezone = Some("America/Toronto".into());
    }
    b.tick_schedules(&c, "test", t("2019-12-31T23:59:00Z"), &|| false)
        .unwrap();
    let start = std::time::Instant::now();
    let result = b
        .tick_schedules(&c, "test", t("2030-01-01T00:00:00Z"), &|| false)
        .unwrap();
    eprintln!("64 Toronto ten-year schedules {:?}", start.elapsed());
    assert_eq!(result, Guarded::Done(6400));
    let states = b.list_schedule_states().unwrap();
    assert_eq!(states.len(), 64);
    assert!(states.iter().all(|s| s.fire_count == 100));
}

#[test]
fn each_replays_skipped_date_once_including_later_windows() {
    for (rule, now, expected) in [
        ("0 0 30 DEC *", "2011-12-30T10:00:00Z", 1),
        ("0 0 30 DEC *", "2012-01-02T00:00:00Z", 1),
        ("0 0 30,31 DEC *", "2011-12-30T10:00:00Z", 1),
        ("0 0 * * *", "2012-01-01T10:00:00Z", 3),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("board.db");
        let mut b = Board::open_and_init(&path).unwrap();
        b.take_over_supervisor_lease(None, "test", 30).unwrap();
        let mut c = config(1);
        let schedule = c.schedules.get_mut("test0").unwrap();
        schedule.cron = Some(rule.into());
        schedule.timezone = Some("Pacific/Apia".into());
        b.tick_schedules(&c, "test", t("2011-12-29T10:00:00Z"), &|| false)
            .unwrap();
        b.tick_schedules(&c, "test", t(now), &|| false).unwrap();
        let state = b.list_schedule_states().unwrap();
        assert_eq!(state[0].fire_count, expected, "{rule}");
        assert!(t(&state[0].next_fire_at) > t(now));
        assert_eq!(
            b.read_messages(Some("general"), None, None, 100)
                .unwrap()
                .len() as i64,
            expected
        );
        drop(b);
        let mut b = Board::open_and_init(&path).unwrap();
        b.tick_schedules(&c, "test", t(now), &|| false).unwrap();
        assert_eq!(b.list_schedule_states().unwrap()[0].fire_count, expected);
    }
}

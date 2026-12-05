use super::*;
use crate::board::lifecycle::{OutcomeCause, TurnOutcome};

fn footer() -> TurnFooter {
    TurnFooter {
        spawn_error: None,
        interrupted: None,
        cancel: None,
        exit_code: 0,
        timed_out: false,
        duration_ms: 12,
        ended: "2026-12-05T00:00:00Z".to_string(),
        ..TurnFooter::default()
    }
}

fn transcript_with(blocks: &[String]) -> String {
    let mut t =
        format!("{TRANSCRIPT_HEADER_PREFIX}\n{TRANSCRIPT_FORMAT_V2}\n{STREAM_MARKER}\nhello\n");
    for b in blocks {
        t.push_str(b);
    }
    t
}

#[test]
fn render_parse_round_trip_all_optional_lines() {
    let f = TurnFooter {
        spawn_error: Some("boom\nsecond".into()),
        interrupted: Some("shutdown".into()),
        cancel: Some("liveness".into()),
        exit_code: -9,
        timed_out: true,
        ..footer()
    };
    let parsed = parse_authoritative_footer(&transcript_with(&[f.render()])).unwrap();
    assert_eq!(parsed.spawn_error.as_deref(), Some("boom second"));
    assert_eq!(parsed.interrupted.as_deref(), Some("shutdown"));
    assert_eq!(parsed.exit_code, -9);
    assert!(parsed.timed_out);
}

#[test]
fn classify_precedence_interrupted_first() {
    let f = TurnFooter {
        interrupted: Some("assumed-dead (manual: director)".into()),
        timed_out: true,
        exit_code: 1,
        ..footer()
    };
    let c = f.classify();
    assert_eq!(c.outcome, TurnOutcome::Interrupted);
    assert_eq!(c.cause, Some(OutcomeCause::AssumedDead));

    let f = TurnFooter {
        timed_out: true,
        cancel: Some("liveness".into()),
        exit_code: 1,
        ..footer()
    };
    let c = f.classify();
    assert_eq!(c.outcome, TurnOutcome::TimedOut);
    assert_eq!(c.cause, Some(OutcomeCause::Liveness));

    let f = TurnFooter {
        timed_out: true,
        ..footer()
    };
    assert_eq!(f.classify().cause, Some(OutcomeCause::Timeout));

    let f = TurnFooter {
        spawn_error: Some("x".into()),
        ..footer()
    };
    assert_eq!(f.classify().outcome, TurnOutcome::Failed);
    let f = TurnFooter {
        exit_code: 2,
        ..footer()
    };
    assert_eq!(f.classify().outcome, TurnOutcome::Failed);
    assert_eq!(footer().classify().outcome, TurnOutcome::Succeeded);
}

#[test]
fn last_complete_footer_wins_and_truncated_ignored() {
    let first = TurnFooter {
        exit_code: 3,
        ..footer()
    }
    .render();
    let second = TurnFooter {
        interrupted: Some("orphaned".into()),
        ..footer()
    }
    .render();
    let t = transcript_with(&[first.clone(), second]);
    assert_eq!(
        parse_footer_outcome(&t),
        Some((TurnOutcome::Interrupted, Some(OutcomeCause::Orphaned)))
    );

    // A truncated trailing block falls back to the earlier complete one.
    let truncated = format!("{FOOTER_MARKER}\ninterrupted: shutdown\nexit_code: 0 timed_");
    let t = transcript_with(&[first, truncated]);
    assert_eq!(parse_footer_outcome(&t), Some((TurnOutcome::Failed, None)));
}

#[test]
fn garbled_blocks_are_rejected() {
    let cases = [
        // missing ended
        format!("{FOOTER_MARKER}\nexit_code: 0 timed_out=false duration_ms=1\n"),
        // out of order
        format!(
            "{FOOTER_MARKER}\nexit_code: 0 timed_out=false\ninterrupted: shutdown\nended: 2026-12-05T00:00:00Z\n"
        ),
        // unknown key
        format!(
            "{FOOTER_MARKER}\nbogus: 1\nexit_code: 0 timed_out=false\nended: 2026-12-05T00:00:00Z\n"
        ),
        // no trailing newline
        format!("{FOOTER_MARKER}\nexit_code: 0 timed_out=false\nended: 2026-12-05T00:00:00Z"),
        // bad timestamp
        format!("{FOOTER_MARKER}\nexit_code: 0 timed_out=false\nended: yesterday\n"),
        // missing timed_out
        format!("{FOOTER_MARKER}\nexit_code: 0\nended: 2026-12-05T00:00:00Z\n"),
    ];
    for c in cases {
        assert_eq!(
            parse_authoritative_footer(&transcript_with(std::slice::from_ref(&c))),
            None,
            "{c}"
        );
    }
    assert_eq!(parse_authoritative_footer(&transcript_with(&[])), None);
}

#[test]
fn v1_footer_still_parses() {
    let t = transcript_with(&[format!(
        "{FOOTER_MARKER}\nexit_code: 0 timed_out=false duration_ms=5\nended: 2026-12-05T00:00:00Z\n"
    )]);
    assert_eq!(
        parse_footer_outcome(&t),
        Some((TurnOutcome::Succeeded, None))
    );
}

#[test]
fn read_footer_from_file_tail() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.log");
    let mut body = transcript_with(&[]);
    body.push_str(&"x".repeat(100 * 1024));
    body.push('\n');
    body.push_str(
        &TurnFooter {
            cancel: Some("timeout".into()),
            timed_out: true,
            ..footer()
        }
        .render(),
    );
    std::fs::write(&path, body).unwrap();
    let f = read_authoritative_footer(&path).unwrap().unwrap();
    assert!(f.timed_out);
}

#[test]
fn header_session_keys() {
    let t = format!(
        "{TRANSCRIPT_HEADER_PREFIX}\n{TRANSCRIPT_FORMAT_V2}\nsession_id: abc\nresumed_from: trn_1\n{STREAM_MARKER}\nsession_id: nope\n"
    );
    assert_eq!(
        parse_transcript_header_session(&t),
        (Some("abc".into()), Some("trn_1".into()))
    );
    assert_eq!(parse_transcript_header_session("garbage"), (None, None));
}

#[test]
fn shell_runner_session_id_line_is_init() {
    let ev = parse_stdout_line("sh+resume:echo", "ab-session-id: s-1");
    assert!(matches!(&ev[0], TurnStreamEvent::Init { session_id: Some(s), .. } if s == "s-1"));
    let ev = parse_stdout_line("unknown", "ab-session-id: s-1");
    assert!(matches!(&ev[0], TurnStreamEvent::Raw { .. }));
}

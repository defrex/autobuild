use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, Duration as ChronoDuration, Utc};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use uuid::Uuid;

use crate::config::TicketsConfig;
use crate::fnv::Fnv1a128;
use crate::tickets::intake::{format_intake_ready_body, is_ticket_ready_eligible_fields};

use super::{
    AbortBuildStats, Attachment, Board, BoardChangeSnapshot, Build, BuildTelemetry, Channel,
    ChannelTurn, ChannelUnread, CommandResultRecord, CreateTicketOptions, DrainedWork,
    IntegrationLandingUpdate, Lease, MergeBuildOutcome, Message, MirroredRemoveOutcome,
    MirroredUpsertOutcome, PostOptions, SnapshotReconcileStats, SpecialistJob, Ticket,
    TicketMutationOutcome, Timer, TimerCancel, TimerEntry, TurnRun, TurnUsage, UpdateTicketOptions,
    VerifyReceipt, Wake, dedup_case_insensitive, new_turn_id, normalize_channel_id, now_rfc3339,
    timer_kind, turn_transcript_rel_path, validate_ticket_kind, validate_ticket_priority,
    validate_ticket_status,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Container {
    Blockquote,
    List { indent: usize, empty_start: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveFence {
    byte: u8,
    len: usize,
}

#[derive(Clone, Copy)]
struct LineCursor<'a> {
    line: &'a str,
    idx: usize,
    col: usize,
    virtual_spaces: usize,
}

impl<'a> LineCursor<'a> {
    fn new(line: &'a str) -> Self {
        Self {
            line,
            idx: 0,
            col: 0,
            virtual_spaces: 0,
        }
    }

    fn remaining_str(&self) -> &'a str {
        &self.line[self.idx..]
    }

    fn is_blank(&self) -> bool {
        self.remaining_str().trim().is_empty()
    }

    /// Consume up to `max` columns of spaces/tabs (expanding tabs to 4-column stops).
    fn advance_spaces(&mut self, max: usize) -> usize {
        let mut consumed = 0;
        if self.virtual_spaces > 0 {
            let take = self.virtual_spaces.min(max);
            self.virtual_spaces -= take;
            self.col += take;
            consumed += take;
        }
        let bytes = self.line.as_bytes();
        while consumed < max && self.idx < bytes.len() {
            match bytes[self.idx] {
                b' ' => {
                    self.idx += 1;
                    self.col += 1;
                    consumed += 1;
                }
                b'\t' => {
                    let tab_width = 4 - (self.col % 4);
                    self.idx += 1;
                    let remaining = max - consumed;
                    if tab_width <= remaining {
                        self.col += tab_width;
                        consumed += tab_width;
                    } else {
                        self.col += remaining;
                        self.virtual_spaces = tab_width - remaining;
                        consumed = max;
                    }
                }
                _ => break,
            }
        }
        consumed
    }

    /// Consume all leading spaces/tabs and return the number of columns consumed.
    fn skip_all_ws(&mut self) -> usize {
        let mut consumed = self.virtual_spaces;
        self.col += self.virtual_spaces;
        self.virtual_spaces = 0;
        let bytes = self.line.as_bytes();
        while self.idx < bytes.len() {
            match bytes[self.idx] {
                b' ' => {
                    self.idx += 1;
                    self.col += 1;
                    consumed += 1;
                }
                b'\t' => {
                    let tab_width = 4 - (self.col % 4);
                    self.idx += 1;
                    self.col += tab_width;
                    consumed += tab_width;
                }
                _ => break,
            }
        }
        consumed
    }

    fn consume_ascii_bytes(&mut self, count: usize) {
        debug_assert_eq!(self.virtual_spaces, 0);
        self.idx += count;
        self.col += count;
    }
}

fn parse_fence_opener_at(rest: &str) -> Option<ActiveFence> {
    let bt_count = rest.bytes().take_while(|&b| b == b'`').count();
    if bt_count >= 3 && !rest[bt_count..].contains('`') {
        return Some(ActiveFence {
            byte: b'`',
            len: bt_count,
        });
    }

    let tilde_count = rest.bytes().take_while(|&b| b == b'~').count();
    if tilde_count >= 3 {
        return Some(ActiveFence {
            byte: b'~',
            len: tilde_count,
        });
    }

    None
}

fn is_thematic_break(rest: &str) -> bool {
    let bytes = rest.as_bytes();
    let Some(&marker) = bytes.first() else {
        return false;
    };
    if !matches!(marker, b'-' | b'*' | b'_') {
        return false;
    }
    let mut count = 0usize;
    for &b in bytes {
        if b == marker {
            count += 1;
        } else if !matches!(b, b' ' | b'\t') {
            return false;
        }
    }
    count >= 3
}

fn starts_atx_heading(rest: &str) -> bool {
    let bytes = rest.as_bytes();
    let hashes = bytes.iter().take_while(|&&b| b == b'#').count();
    (1..=6).contains(&hashes) && (hashes == bytes.len() || matches!(bytes[hashes], b' ' | b'\t'))
}

fn try_parse_list_marker(cursor: &mut LineCursor<'_>, leading: usize) -> Option<Container> {
    let rest = cursor.remaining_str();
    if rest.is_empty() || is_thematic_break(rest) {
        return None;
    }
    let bytes = rest.as_bytes();

    let marker_w = if matches!(bytes[0], b'-' | b'*' | b'+') {
        1
    } else if bytes[0].is_ascii_digit() {
        let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
        if (1..=9).contains(&digits) && digits < bytes.len() && matches!(bytes[digits], b'.' | b')')
        {
            digits + 1
        } else {
            return None;
        }
    } else {
        return None;
    };

    if marker_w == bytes.len() {
        cursor.consume_ascii_bytes(marker_w);
        return Some(Container::List {
            indent: leading.saturating_add(marker_w).saturating_add(1),
            empty_start: true,
        });
    }

    if !matches!(bytes[marker_w], b' ' | b'\t') {
        return None;
    }

    cursor.consume_ascii_bytes(marker_w);
    let mut probe = *cursor;
    let after_ws = probe.skip_all_ws();
    if probe.is_blank() {
        *cursor = probe;
        Some(Container::List {
            indent: leading.saturating_add(marker_w).saturating_add(1),
            empty_start: true,
        })
    } else if after_ws <= 4 {
        *cursor = probe;
        Some(Container::List {
            indent: leading.saturating_add(marker_w).saturating_add(after_ws),
            empty_start: false,
        })
    } else {
        // Per CommonMark 0.31.2, 5+ spaces after a list marker consume 1 separator column
        // and leave the remaining 4+ spaces as content indentation.
        cursor.advance_spaces(1);
        Some(Container::List {
            indent: leading.saturating_add(marker_w).saturating_add(1),
            empty_start: false,
        })
    }
}

fn strip_inline_code_spans(para: &str) -> String {
    let bytes = para.as_bytes();
    // Single O(N) pre-pass indexing maximal raw backtick runs by length.
    // Per CommonMark, backslashes are literal inside open code spans, so valid closing
    // delimiters are always maximal contiguous raw backtick runs of exact length `k`.
    let mut runs_by_len: HashMap<usize, (Vec<(usize, usize)>, usize)> = HashMap::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            let len = i - start;
            runs_by_len
                .entry(len)
                .or_insert_with(|| (Vec::new(), 0))
                .0
                .push((start, i));
        } else {
            i += 1;
        }
    }

    let mut out = String::with_capacity(para.len());
    let mut pos = 0;
    let mut literal_start = 0;

    while pos < bytes.len() {
        match bytes[pos] {
            b'\\' => {
                // Consume escaped backslash pairs (`\\`) and escaped backticks (`\``) outside
                // code spans so even consecutive backslash runs leave a following backtick
                // unescaped, while odd runs escape only the immediately following backtick.
                if pos + 1 < bytes.len() && matches!(bytes[pos + 1], b'\\' | b'`') {
                    pos += 2;
                } else {
                    pos += 1;
                }
            }
            b'`' => {
                let run_start = pos;
                while pos < bytes.len() && bytes[pos] == b'`' {
                    pos += 1;
                }
                let k = pos - run_start;
                let mut matched_end = None;
                if let Some((runs, next_idx)) = runs_by_len.get_mut(&k) {
                    while *next_idx < runs.len() && runs[*next_idx].0 < pos {
                        *next_idx += 1;
                    }
                    if *next_idx < runs.len() {
                        matched_end = Some(runs[*next_idx].1);
                        *next_idx += 1;
                    }
                }
                if let Some(close_end) = matched_end {
                    if literal_start < run_start {
                        out.push_str(&para[literal_start..run_start]);
                    }
                    out.push(' ');
                    pos = close_end;
                    literal_start = close_end;
                }
            }
            _ => {
                pos += 1;
            }
        }
    }

    if literal_start < bytes.len() {
        out.push_str(&para[literal_start..]);
    }
    out
}

fn flush_paragraph(para: &mut String, out: &mut String) {
    if !para.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&strip_inline_code_spans(para));
        para.clear();
    }
}

pub(crate) fn strip_markdown_code(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut para = String::new();
    let mut containers: Vec<Container> = Vec::new();
    let mut fence: Option<ActiveFence> = None;

    for line in body.lines() {
        let mut cursor = LineCursor::new(line);
        let mut matched = 0;

        for &container in &containers {
            match container {
                Container::Blockquote => {
                    let mut probe = cursor;
                    let leading = probe.skip_all_ws();
                    if leading <= 3 && probe.remaining_str().starts_with('>') {
                        probe.consume_ascii_bytes(1);
                        probe.advance_spaces(1);
                        cursor = probe;
                        matched += 1;
                    } else {
                        break;
                    }
                }
                Container::List {
                    indent,
                    empty_start,
                } => {
                    if cursor.is_blank() {
                        if empty_start {
                            // CommonMark: a list item can begin with at most one blank line.
                            break;
                        }
                        matched += 1;
                    } else {
                        let mut probe = cursor;
                        if probe.advance_spaces(indent) == indent {
                            cursor = probe;
                            matched += 1;
                        } else {
                            break;
                        }
                    }
                }
            }
        }

        if let Some(active) = fence {
            if matched == containers.len() {
                let mut probe = cursor;
                let leading = probe.skip_all_ws();
                let rest = probe.remaining_str();
                let count = rest.bytes().take_while(|&b| b == active.byte).count();
                // CommonMark 0.31.2: closing fence indentation is 0..=3 spaces relative to
                // the containing block, independent of opening-fence indentation.
                if leading <= 3 && count >= active.len && rest[count..].trim().is_empty() {
                    fence = None;
                }
                continue;
            }
            // Enclosing container exited: terminate the active fence and fall through to
            // process the current line outside the closed containers.
            fence = None;
            containers.truncate(matched);
        }

        if cursor.is_blank() {
            containers.truncate(matched);
            flush_paragraph(&mut para, &mut out);
            continue;
        }

        let mut probe = cursor;
        let leading = probe.skip_all_ws();
        let rest = probe.remaining_str();
        let starts_block = leading <= 3
            && (parse_fence_opener_at(rest).is_some()
                || is_thematic_break(rest)
                || rest.starts_with('>')
                || starts_atx_heading(rest)
                || {
                    let mut list_probe = probe;
                    try_parse_list_marker(&mut list_probe, leading).is_some()
                });

        if !starts_block {
            if matched < containers.len() {
                if para.is_empty() {
                    containers.truncate(matched);
                }
                // Otherwise keep `containers` open for CommonMark lazy paragraph continuation.
            } else {
                for c in &mut containers[..matched] {
                    if let Container::List { empty_start, .. } = c {
                        *empty_start = false;
                    }
                }
            }

            if para.is_empty() && leading >= 4 {
                para.push_str(rest);
                flush_paragraph(&mut para, &mut out);
            } else {
                if !para.is_empty() {
                    para.push('\n');
                }
                para.push_str(rest);
            }
            continue;
        }

        containers.truncate(matched);
        for c in &mut containers[..matched] {
            if let Container::List { empty_start, .. } = c {
                *empty_start = false;
            }
        }
        flush_paragraph(&mut para, &mut out);

        loop {
            let mut probe = cursor;
            let leading = probe.skip_all_ws();
            let rest = probe.remaining_str();
            if rest.is_empty() {
                break;
            }
            if leading <= 3 {
                if let Some(opened) = parse_fence_opener_at(rest) {
                    fence = Some(opened);
                    break;
                }
                if is_thematic_break(rest) {
                    break;
                }
                if rest.starts_with('>') {
                    probe.consume_ascii_bytes(1);
                    probe.advance_spaces(1);
                    cursor = probe;
                    containers.push(Container::Blockquote);
                    continue;
                }
                if let Some(list_container) = try_parse_list_marker(&mut probe, leading) {
                    cursor = probe;
                    containers.push(list_container);
                    continue;
                }
                if starts_atx_heading(rest) {
                    para.push_str(rest);
                    flush_paragraph(&mut para, &mut out);
                    break;
                }
            }

            if leading >= 4 {
                para.push_str(rest);
                flush_paragraph(&mut para, &mut out);
            } else {
                para.push_str(rest);
            }
            break;
        }
    }

    flush_paragraph(&mut para, &mut out);
    out
}

fn is_mention_trim_punct(c: char) -> bool {
    matches!(
        c,
        '(' | ')' | '[' | ']' | ',' | '.' | ':' | ';' | '!' | '?' | '"' | '\''
    )
}

/// Extracts a valid Board mention token from a single whitespace-delimited slice,
/// matching `parse_mentions` exactly.
///
/// Returns `(byte_range_of_at_and_handle, handle)` within `token`, excluding trimmed
/// leading/trailing punctuation in `()[],.:;!?"'` so callers (such as the TUI) can
/// keep punctuation plain while highlighting `@handle`.
pub(crate) fn extract_mention_token(token: &str) -> Option<(std::ops::Range<usize>, &str)> {
    let start = token
        .char_indices()
        .find(|&(_, c)| !is_mention_trim_punct(c))
        .map(|(i, _)| i)?;
    let end = token
        .char_indices()
        .rev()
        .find(|&(_, c)| !is_mention_trim_punct(c))
        .map(|(i, c)| i + c.len_utf8())?;
    if start >= end {
        return None;
    }
    let trimmed = &token[start..end];
    let handle = trimmed.strip_prefix('@')?;
    // External agent handles (ADR 019): `external:<name>` follows ADR 018's name grammar, which
    // allows interior `.` (`@external:my.bot`). Every other handle keeps the stricter path below.
    if let Some(name) = handle.strip_prefix("external:") {
        return super::validate_external_agent_name(name)
            .is_ok()
            .then_some((start..end, handle));
    }
    // `@external:` with no name trims to `@external`; it is not a mention of the bare actor.
    if handle == super::EXTERNAL_AGENT_ACTOR && token[end..].starts_with(':') {
        return None;
    }
    if handle.is_empty()
        || !handle
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'))
    {
        return None;
    }
    if token[end..].starts_with("::") {
        return Some((start..end + 2, &token[start + 1..end + 2]));
    }
    Some((start..end, handle))
}

#[allow(dead_code)]
pub(crate) fn mention_handle(token: &str) -> Option<&str> {
    extract_mention_token(token).map(|(_, handle)| handle)
}

pub fn parse_mentions(body: &str) -> Vec<String> {
    let stripped = strip_markdown_code(body);
    let mut out = Vec::new();
    for token in stripped.split_whitespace() {
        if let Some(handle) = mention_handle(token)
            && !out.iter().any(|h| h == handle)
        {
            out.push(handle.to_string());
        }
    }
    out
}

#[allow(clippy::large_enum_variant)]
enum UpsertTxResult {
    Upserted {
        previous: Option<Ticket>,
        ticket: Ticket,
    },
    SkippedStale(Ticket),
}

fn is_strictly_older_rfc3339(incoming: &str, existing: &str) -> bool {
    let Ok(inc) = DateTime::parse_from_rfc3339(incoming) else {
        return false;
    };
    let Ok(ext) = DateTime::parse_from_rfc3339(existing) else {
        return false;
    };
    inc.with_timezone(&Utc) < ext.with_timezone(&Utc)
}

fn timestamps_equal_rfc3339(incoming: &str, existing: &str) -> bool {
    let Ok(inc) = DateTime::parse_from_rfc3339(incoming) else {
        return false;
    };
    let Ok(ext) = DateTime::parse_from_rfc3339(existing) else {
        return false;
    };
    inc.with_timezone(&Utc) == ext.with_timezone(&Utc)
}

/// The actual channel for this attempt, even after a retry has taken over dispatch.
pub(crate) fn channel_for_build_conn(conn: &Connection, build_id: &str) -> Result<Option<String>> {
    conn.prepare_cached("SELECT bc.channel_id FROM build_channels bc JOIN channels c ON c.id=bc.channel_id WHERE bc.build_id=?1 AND c.kind='build'")?
        .query_row(params![build_id], |r| r.get(0))
        .optional()
        .map_err(Into::into)
}

/// `(build_id, slug)` of the build linked to the `kind = 'build'` channel `channel_id`.
pub(crate) fn build_for_channel_conn(
    conn: &Connection,
    channel_id: &str,
) -> Result<Option<(String, String)>> {
    conn.prepare_cached(
        "SELECT b.id, b.slug FROM channels c JOIN builds b ON b.id = c.build_id
         WHERE c.id = ?1 AND c.kind = 'build'",
    )?
    .query_row(params![channel_id], |r| Ok((r.get(0)?, r.get(1)?)))
    .optional()
    .map_err(Into::into)
}

fn row_to_channel(row: &Row<'_>) -> rusqlite::Result<Channel> {
    Ok(Channel {
        id: row.get("id")?,
        kind: row.get("kind")?,
        build_id: row.get("build_id")?,
        peer: row.get("peer")?,
        pinned_summary: row.get("pinned_summary")?,
        created_at: row.get("created_at")?,
        archived_at: row.get("archived_at")?,
    })
}

/// Escapes `\`, `%` and `_` for a `LIKE … ESCAPE '\'` pattern.
fn escape_like(term: &str) -> String {
    let mut out = String::with_capacity(term.len());
    for c in term.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

pub(crate) fn row_to_ticket(row: &Row<'_>) -> rusqlite::Result<Ticket> {
    let labels_json: String = row.get("labels_json")?;
    let assignees_json: String = row.get("assignees_json")?;
    let blocked_by_json: String = row.get("blocked_by_json")?;
    let blockers_resolved: i64 = row.get("blockers_resolved")?;
    let unresolved_blockers_json: String = row.get("unresolved_blockers_json")?;
    let labels: Vec<String> = serde_json::from_str(&labels_json).unwrap_or_default();
    let assignees: Vec<String> = serde_json::from_str(&assignees_json).unwrap_or_default();
    let blocked_by: Vec<String> = serde_json::from_str(&blocked_by_json).unwrap_or_default();
    let unresolved_blockers: Vec<String> =
        serde_json::from_str(&unresolved_blockers_json).unwrap_or_default();
    Ok(Ticket {
        id: row.get("id")?,
        title: row.get("title")?,
        body: row.get("body")?,
        status: row.get("status")?,
        target_branch: row.get("target_branch")?,
        labels,
        priority: row.get("priority")?,
        assignees,
        blocked_by,
        blockers_resolved: blockers_resolved != 0,
        unresolved_blockers,
        kind: row.get("kind")?,
        parent_id: row.get("parent_id")?,
        external_url: row.get("external_url")?,
        source: row.get("source")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

pub(crate) struct Kickoff<'a> {
    pub author: &'a str,
    pub turn: Option<&'a str>,
    pub body: &'a str,
    pub pin: &'a super::assignments::Pin,
    pub grants: Option<&'a [String]>,
}

pub(crate) fn row_to_build(row: &Row<'_>) -> rusqlite::Result<Build> {
    Ok(Build {
        completion_mode: row.get("completion_mode")?,
        change_count: row.get("change_count")?,
        repository_id: row.get("repository_id")?,
        project_lead_instance_id: row.get("project_lead_instance_id")?,
        id: row.get("id")?,
        slug: row.get("slug")?,
        ticket_id: row.get("ticket_id")?,
        target_branch: row.get("target_branch")?,
        branch: row.get("branch")?,
        worktree_path: row.get("worktree_path")?,
        status: row.get("status")?,
        stage: row.get("stage")?,
        summary: row.get("summary")?,
        head_sha: row.get("head_sha")?,
        verify_receipt_id: row.get("verify_receipt_id")?,
        verify_sha: row.get("verify_sha")?,
        verify_status: row.get("verify_status")?,
        blocked_reason: row.get("blocked_reason")?,
        turns_used: row.get("turns_used")?,
        turns_budget: row.get("turns_budget")?,
        merge_approved_by: row.get("merge_approved_by")?,
        merge_approved_sha: row.get("merge_approved_sha")?,
        merge_approved_at: row.get("merge_approved_at")?,
        pr_url: row.get("pr_url")?,
        pr_number: row.get("pr_number")?,
        pr_state: row.get("pr_state")?,
        pr_head_sha: row.get("pr_head_sha")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

fn row_to_message(row: &Row<'_>) -> rusqlite::Result<Message> {
    let mentions_json: String = row.get("mentions_json")?;
    let attachments_json: String = row.get("attachments_json")?;
    let mentions = serde_json::from_str(&mentions_json).unwrap_or_default();
    let attachments = serde_json::from_str(&attachments_json).unwrap_or_default();
    Ok(Message {
        author_instance_id: row.get("author_instance_id")?,
        id: row.get("id")?,
        channel_id: row.get("channel_id")?,
        thread_id: row.get("thread_id")?,
        author: row.get("author")?,
        body: row.get("body")?,
        mentions,
        attachments,
        created_at: row.get("created_at")?,
    })
}

fn row_to_receipt(row: &Row<'_>) -> rusqlite::Result<VerifyReceipt> {
    let commands_json: String = row.get("commands_json")?;
    let commands: Vec<CommandResultRecord> = serde_json::from_str(&commands_json).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let clean: i64 = row.get("clean")?;
    let passed: i64 = row.get("passed")?;
    Ok(VerifyReceipt {
        change_id: row.get("change_id")?,
        repository_id: row.get("repository_id")?,
        id: row.get("id")?,
        build_id: row.get("build_id")?,
        commit_sha: row.get("commit_sha")?,
        tree_sha: row.get("tree_sha")?,
        clean: clean != 0,
        passed: passed != 0,
        commands,
        log_path: row.get("log_path")?,
        created_at: row.get("created_at")?,
    })
}

pub(crate) fn row_to_wake(row: &Row<'_>) -> rusqlite::Result<Wake> {
    Ok(Wake {
        id: row.get("id")?,
        target: row
            .get::<_, Option<String>>("target_instance_id")?
            .unwrap_or(row.get("target")?),
        reason: row.get("reason")?,
        channel_id: row.get("channel_id")?,
        message_id: row.get("message_id")?,
        status: row.get("status")?,
        created_at: row.get("created_at")?,
        processed_at: row.get("processed_at")?,
        specialist_job_id: row.get("specialist_job_id")?,
        claimed_by_turn_id: row.get("claimed_by_turn_id")?,
    })
}

fn row_to_timer(row: &Row<'_>) -> rusqlite::Result<Timer> {
    Ok(Timer {
        id: row.get("id")?,
        target: row
            .get::<_, Option<String>>("target_instance_id")?
            .unwrap_or(row.get("target")?),
        channel_id: row.get("channel_id")?,
        note: row.get("note")?,
        fire_at: row.get("fire_at")?,
        status: row.get("status")?,
        created_at: row.get("created_at")?,
    })
}

pub(crate) fn row_to_specialist_job(row: &Row<'_>) -> rusqlite::Result<SpecialistJob> {
    let write_access: i64 = row.get("write_access")?;
    Ok(SpecialistJob {
        instance_id: row.get("instance_id")?,
        change_id: row.get("change_id")?,
        id: row.get("id")?,
        build_id: row.get("build_id")?,
        role: row.get("role")?,
        thread_id: row.get("thread_id")?,
        prompt: row.get("prompt")?,
        write_access: write_access != 0,
        status: row.get("status")?,
        exit_code: row.get("exit_code")?,
        transcript_path: row.get("transcript_path")?,
        result_summary: row.get("result_summary")?,
        created_at: row.get("created_at")?,
        started_at: row.get("started_at")?,
        ended_at: row.get("ended_at")?,
        turn_id: row.get("turn_id")?,
        retry_of_job_id: row.get("retry_of_job_id")?,
        retry_mode: row.get("retry_mode")?,
        resume_of_job_id: row.get("resume_of_job_id")?,
        assignment_updated: row.get::<_, i64>("assignment_updated")? != 0,
        spawn_override: row
            .get::<_, Option<String>>("spawn_override")?
            .as_deref()
            .and_then(|j| serde_json::from_str(j).ok()),
    })
}

pub(crate) fn row_to_turn_run(row: &Row<'_>) -> rusqlite::Result<TurnRun> {
    Ok(TurnRun {
        id: row.get("id")?,
        actor: row.get("actor")?,
        build_id: row.get("build_id")?,
        runner: row.get("runner")?,
        model: row.get("model")?,
        started_at: row.get("started_at")?,
        ended_at: row.get("ended_at")?,
        exit_code: row.get("exit_code")?,
        duration_ms: row.get("duration_ms")?,
        transcript_path: row.get("transcript_path")?,
        input_tokens: row.get("input_tokens")?,
        output_tokens: row.get("output_tokens")?,
        cached_tokens: row.get("cached_tokens")?,
        total_tokens: row.get("total_tokens")?,
        override_scope: row.get("override_scope")?,
        runner_args: row
            .get::<_, Option<String>>("runner_args")?
            .as_deref()
            .and_then(|j| serde_json::from_str(j).ok())
            .unwrap_or_default(),
        override_layers: row
            .get::<_, Option<String>>("override_layers")?
            .as_deref()
            .and_then(crate::runner_overrides::OverrideLayers::parse),
        director_launch: row.get("director_launch")?,
        outcome: row.get("outcome")?,
        outcome_cause: row.get("outcome_cause")?,
        runner_session_id: row.get("runner_session_id")?,
        session_source: row.get("session_source")?,
        resumed_from_turn_id: row.get("resumed_from_turn_id")?,
        prompt_delivery: row.get("prompt_delivery")?,
        supervisor_holder: row.get("supervisor_holder")?,
        lease_holder: row.get("lease_holder")?,
        proc_pgid: row.get("proc_pgid")?,
        proc_starttime: row.get("proc_starttime")?,
        proc_boot_id: row.get("proc_boot_id")?,
        reconcile_hold: row.get("reconcile_hold")?,
        reconcile_note: row.get("reconcile_note")?,
    })
}

impl Board {
    // --- Tickets ---

    fn dedup_exact_non_empty(values: &[String], field: &str) -> Result<Vec<String>> {
        let mut out = Vec::with_capacity(values.len());
        let mut seen = HashSet::new();
        for raw in values {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                bail!("{field} entry must not be empty or blank");
            }
            if seen.insert(trimmed.to_string()) {
                out.push(trimmed.to_string());
            }
        }
        Ok(out)
    }

    fn validate_parent_tx(
        tx: &Transaction<'_>,
        ticket_id: &str,
        parent_id: &str,
    ) -> Result<String> {
        let pid = parent_id.trim();
        if pid.is_empty() {
            bail!("parent_id must not be empty");
        }
        if pid == ticket_id {
            bail!("ticket `{ticket_id}` cannot be its own parent");
        }
        let parent_row: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT kind, parent_id FROM tickets WHERE id = ?1 AND source_id=coalesce(tracker_scope(),'local:board')",
                params![pid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((parent_kind, mut cursor)) = parent_row else {
            bail!("parent ticket not found: {pid}");
        };
        if parent_kind != "node" {
            bail!("parent ticket `{pid}` must have kind `node` (found `{parent_kind}`)");
        }
        let mut visited = HashSet::new();
        visited.insert(pid.to_string());
        while let Some(ancestor) = cursor {
            if ancestor == ticket_id {
                bail!(
                    "integration tree cycle detected: setting parent of `{ticket_id}` to `{pid}` creates a cycle"
                );
            }
            if !visited.insert(ancestor.clone()) {
                break;
            }
            cursor = tx
                .query_row(
                    "SELECT parent_id FROM tickets WHERE id = ?1",
                    params![ancestor],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
        }
        Ok(pid.to_string())
    }

    /// Returns `true` if making `ticket_id` blocked by `blocker_id` creates a direct or
    /// transitive blocker cycle (i.e. `ticket_id` is reachable by following `blocked_by` edges
    /// starting at `blocker_id`).
    fn would_create_blocker_cycle_tx(
        tx: &Transaction<'_>,
        ticket_id: &str,
        blocker_id: &str,
    ) -> Result<bool> {
        let mut queue = VecDeque::new();
        let mut visited = HashSet::new();
        queue.push_back(blocker_id.to_string());
        while let Some(curr) = queue.pop_front() {
            if curr == ticket_id {
                return Ok(true);
            }
            if !visited.insert(curr.clone()) {
                continue;
            }
            let blockers_json: Option<String> = tx
                .query_row(
                    "SELECT blocked_by_json FROM tickets WHERE id = ?1",
                    params![curr],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(json) = blockers_json {
                let next: Vec<String> = serde_json::from_str(&json).unwrap_or_default();
                for bid in next {
                    queue.push_back(bid);
                }
            }
        }
        Ok(false)
    }

    fn compute_unresolved_blockers_tx(
        tx: &Transaction<'_>,
        blocked_by: &[String],
    ) -> Result<Vec<String>> {
        let mut unresolved = Vec::new();
        for bid in blocked_by {
            let status: Option<String> = tx
                .query_row(
                    "SELECT status FROM tickets WHERE id = ?1",
                    params![bid],
                    |r| r.get(0),
                )
                .optional()?;
            if status.as_deref() != Some("done") {
                unresolved.push(bid.clone());
            }
        }
        Ok(unresolved)
    }

    /// Recomputes `blockers_resolved` and `unresolved_blockers` for every `source = 'local'`
    /// ticket whose exact `blocked_by` list contains `changed_ticket_id`, returning any
    /// tickets that transitioned from `blockers_resolved == false` to `true`.
    pub(crate) fn recompute_local_dependents_tx(
        tx: &Transaction<'_>,
        changed_ticket_id: &str,
        now: &str,
    ) -> Result<Vec<Ticket>> {
        let mut stmt = tx.prepare(
            "SELECT * FROM tickets
             WHERE source = 'local' AND source_id=(SELECT source_id FROM tickets WHERE id=?1) AND blocked_by_json != '[]'
             ORDER BY id ASC",
        )?;
        let candidates: Vec<Ticket> = stmt
            .query_map([changed_ticket_id], row_to_ticket)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);

        let mut newly_unblocked = Vec::new();
        for mut dep in candidates {
            if !dep.blocked_by.iter().any(|b| b == changed_ticket_id) {
                continue;
            }
            let next_unresolved = Self::compute_unresolved_blockers_tx(tx, &dep.blocked_by)?;
            let next_resolved = next_unresolved.is_empty();
            if next_resolved != dep.blockers_resolved || next_unresolved != dep.unresolved_blockers
            {
                let unresolved_json = serde_json::to_string(&next_unresolved)?;
                tx.execute(
                    "UPDATE tickets
                     SET blockers_resolved = ?2, unresolved_blockers_json = ?3, updated_at = ?4
                     WHERE id = ?1",
                    params![
                        dep.id,
                        if next_resolved { 1 } else { 0 },
                        unresolved_json,
                        now
                    ],
                )?;
                let flipped_resolved = !dep.blockers_resolved && next_resolved;
                dep.blockers_resolved = next_resolved;
                dep.unresolved_blockers = next_unresolved;
                dep.updated_at = now.to_string();
                if flipped_resolved {
                    newly_unblocked.push(dep);
                }
            }
        }
        Ok(newly_unblocked)
    }

    pub fn create_ticket(
        &mut self,
        title: &str,
        body: &str,
        status: &str,
        target_branch: &str,
    ) -> Result<Ticket> {
        self.create_ticket_with_options(
            title,
            body,
            status,
            target_branch,
            &CreateTicketOptions::default(),
        )
    }

    pub fn create_ticket_with_options(
        &mut self,
        title: &str,
        body: &str,
        status: &str,
        target_branch: &str,
        opts: &CreateTicketOptions,
    ) -> Result<Ticket> {
        validate_ticket_status(status)?;
        let priority = opts.priority.as_deref().unwrap_or("normal");
        validate_ticket_priority(priority)?;
        let kind = opts.kind.as_deref().unwrap_or("work");
        validate_ticket_kind(kind)?;

        let labels = dedup_case_insensitive(&opts.labels, "label")?;
        let assignees = dedup_case_insensitive(&opts.assignees, "assignee")?;
        let blocked_by = Self::dedup_exact_non_empty(&opts.blocked_by, "blocked_by")?;
        let external_url = match opts.external_url.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    bail!("external_url must not be empty");
                }
                Some(trimmed.to_string())
            }
            None => None,
        };

        let now = now_rfc3339();
        let tx = self.write_tx()?;
        let source:String=tx.query_row(
 "SELECT CASE WHEN tracker_scope() LIKE 'local:%' THEN tracker_scope() ELSE 'local:board' END",
 [],|r|r.get(0))?;
        let counter = if source == "local:board" {
            "ticket".to_owned()
        } else {
            format!("ticket:{source}")
        };
        tx.execute(
            "INSERT INTO counters (name, value) VALUES (?1, 1)
             ON CONFLICT(name) DO UPDATE SET value = value + 1",
            [&counter],
        )?;
        let seq: i64 = tx.query_row(
            "SELECT value FROM counters WHERE name = ?",
            [&counter],
            |r| r.get(0),
        )?;
        let canonical = format!("T-{seq}");
        let id = super::coordination::storage_id(&tx, &canonical)?;

        let parent_id = match opts.parent_id.as_deref() {
            Some(pid) => Some(Self::validate_parent_tx(&tx, &id, pid)?),
            None => None,
        };

        for bid in &blocked_by {
            if bid == &id {
                bail!("ticket `{id}` cannot block itself");
            }
            let exists: Option<i64> = tx
                .query_row("SELECT 1 FROM tickets WHERE id = ?1 AND source_id=coalesce(tracker_scope(),'local:board')", params![bid], |r| {
                    r.get(0)
                })
                .optional()?;
            if exists.is_none() {
                bail!("blocker ticket not found: {bid}");
            }
            if Self::would_create_blocker_cycle_tx(&tx, &id, bid)? {
                bail!("blocker cycle detected: `{id}` cannot be blocked by `{bid}`");
            }
        }

        let unresolved_blockers = Self::compute_unresolved_blockers_tx(&tx, &blocked_by)?;
        let blockers_resolved = unresolved_blockers.is_empty();

        let labels_json = serde_json::to_string(&labels)?;
        let assignees_json = serde_json::to_string(&assignees)?;
        let blocked_by_json = serde_json::to_string(&blocked_by)?;
        let unresolved_blockers_json = serde_json::to_string(&unresolved_blockers)?;

        tx.execute(
            "INSERT INTO tickets (
                id, title, body, status, target_branch,
                labels_json, priority, assignees_json,
                blocked_by_json, blockers_resolved, unresolved_blockers_json,
                kind, parent_id, external_url, source,
                created_at, updated_at,source_id,canonical_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 'local', ?15, ?15,?17,?16)",
            params![
                id,
                title,
                body,
                status,
                target_branch,
                labels_json,
                priority,
                assignees_json,
                blocked_by_json,
                if blockers_resolved { 1 } else { 0 },
                unresolved_blockers_json,
                kind,
                parent_id,
                external_url,
                now, canonical, source
            ],
        )?;
        tx.commit()?;
        self.get_ticket(&id)?
            .context("ticket missing immediately after insert")
    }

    pub fn get_ticket(&self, id: &str) -> Result<Option<Ticket>> {
        self.conn()
            .query_row(
                "SELECT * FROM tickets WHERE id = ?1",
                params![id],
                row_to_ticket,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_tickets(&self, status_filter: Option<&str>) -> Result<Vec<Ticket>> {
        let mut out = Vec::new();
        if let Some(status) = status_filter {
            let mut stmt = self
                .conn()
                .prepare("SELECT * FROM tickets WHERE (tracker_scope() IS NULL OR source_id=tracker_scope()) AND status = ?1 ORDER BY created_at ASC")?;
            let rows = stmt.query_map(params![status], row_to_ticket)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = self
                .conn()
                .prepare("SELECT * FROM tickets WHERE tracker_scope() IS NULL OR source_id=tracker_scope() ORDER BY created_at ASC")?;
            let rows = stmt.query_map([], row_to_ticket)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Searches tickets for `query` (tickets.md §7, `ab ticket search`).
    ///
    /// `query` is split on whitespace; every term must match at least one of
    /// the ticket's id, title, body or labels (terms are ANDed, fields ORed).
    /// Matching is a substring `LIKE` with `%`, `_` and `\` taken literally;
    /// SQLite folds case for ASCII only. `status` (when set) filters exactly.
    /// Results are ordered most recently updated first and capped at `limit`.
    pub fn search_tickets(
        &self,
        query: &str,
        status: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Ticket>> {
        let terms: Vec<&str> = query.split_whitespace().collect();
        if terms.is_empty() {
            bail!("search query must not be empty");
        }
        let mut sql = String::from(
            "SELECT * FROM tickets WHERE (tracker_scope() IS NULL OR source_id=tracker_scope()) = 1",
        );
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        for term in &terms {
            args.push(format!("%{}%", escape_like(term)).into());
            let n = args.len();
            sql.push_str(&format!(
                " AND (canonical_id LIKE ?{n} ESCAPE '\\' OR title LIKE ?{n} ESCAPE '\\' \
                 OR body LIKE ?{n} ESCAPE '\\' \
                 OR EXISTS (SELECT 1 FROM json_each(tickets.labels_json) je \
                            WHERE je.value LIKE ?{n} ESCAPE '\\'))"
            ));
        }
        if let Some(status) = status {
            args.push(status.to_string().into());
            sql.push_str(&format!(" AND status = ?{}", args.len()));
        }
        args.push(i64::try_from(limit).unwrap_or(i64::MAX).into());
        sql.push_str(&format!(
            " ORDER BY updated_at DESC, id ASC LIMIT ?{}",
            args.len()
        ));
        let mut stmt = self.conn().prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args), row_to_ticket)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn update_ticket(
        &mut self,
        id: &str,
        title: Option<&str>,
        body: Option<&str>,
        status: Option<&str>,
        target_branch: Option<&str>,
    ) -> Result<Ticket> {
        let outcome = self.update_ticket_with_options(
            id,
            &UpdateTicketOptions {
                title: title.map(ToString::to_string),
                body: body.map(ToString::to_string),
                status: status.map(ToString::to_string),
                target_branch: target_branch.map(ToString::to_string),
                ..UpdateTicketOptions::default()
            },
        )?;
        Ok(outcome.ticket)
    }

    /// Atomically updates a ticket inside a `BEGIN IMMEDIATE` transaction and returns
    /// the pre-update snapshot (`previous`), the updated ticket, and any newly unblocked
    /// local dependents so callers can reliably detect eligibility transitions without
    /// TOCTOU races.
    pub fn update_ticket_with_options(
        &mut self,
        id: &str,
        opts: &UpdateTicketOptions,
    ) -> Result<TicketMutationOutcome> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;

        let existing = tx
            .query_row(
                "SELECT * FROM tickets WHERE id = ?1",
                params![id],
                row_to_ticket,
            )
            .optional()?
            .with_context(|| format!("ticket not found: {id}"))?;

        let next_title = opts.title.as_deref().unwrap_or(&existing.title);
        let next_body = opts.body.as_deref().unwrap_or(&existing.body);
        let next_status = match opts.status.as_deref() {
            Some(s) => {
                validate_ticket_status(s)?;
                s
            }
            None => existing.status.as_str(),
        };
        let next_target_branch = opts
            .target_branch
            .as_deref()
            .unwrap_or(&existing.target_branch);
        let next_priority = match opts.priority.as_deref() {
            Some(p) => {
                validate_ticket_priority(p)?;
                p
            }
            None => existing.priority.as_str(),
        };
        let next_kind = match opts.kind.as_deref() {
            Some(k) => {
                validate_ticket_kind(k)?;
                k
            }
            None => existing.kind.as_str(),
        };
        let next_labels = match &opts.labels {
            Some(l) => dedup_case_insensitive(l, "label")?,
            None => existing.labels.clone(),
        };
        let next_assignees = match &opts.assignees {
            Some(a) => dedup_case_insensitive(a, "assignee")?,
            None => existing.assignees.clone(),
        };

        if existing.kind == "node" && next_kind == "work" {
            let mut stmt =
                tx.prepare("SELECT id FROM tickets WHERE parent_id = ?1 ORDER BY id ASC")?;
            let children: Vec<String> = stmt
                .query_map(params![id], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            if !children.is_empty() {
                bail!(
                    "cannot demote node ticket `{id}` to `work`: child ticket(s) still reference it as parent: {}",
                    children.join(", ")
                );
            }
        }

        let next_parent_id = match &opts.parent_id {
            None => existing.parent_id.clone(),
            Some(None) => None,
            Some(Some(pid)) => Some(Self::validate_parent_tx(&tx, id, pid)?),
        };

        let next_external_url = match &opts.external_url {
            None => existing.external_url.clone(),
            Some(None) => None,
            Some(Some(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    bail!("external_url must not be empty");
                }
                Some(trimmed.to_string())
            }
        };

        let labels_json = serde_json::to_string(&next_labels)?;
        let assignees_json = serde_json::to_string(&next_assignees)?;

        tx.execute(
            "UPDATE tickets
             SET title = ?2,
                 body = ?3,
                 status = ?4,
                 target_branch = ?5,
                 labels_json = ?6,
                 priority = ?7,
                 assignees_json = ?8,
                 kind = ?9,
                 parent_id = ?10,
                 external_url = ?11,
                 updated_at = ?12
             WHERE id = ?1",
            params![
                id,
                next_title,
                next_body,
                next_status,
                next_target_branch,
                labels_json,
                next_priority,
                assignees_json,
                next_kind,
                next_parent_id,
                next_external_url,
                now
            ],
        )?;

        let newly_unblocked = if next_status != existing.status {
            Self::recompute_local_dependents_tx(&tx, id, &now)?
        } else {
            Vec::new()
        };

        let ticket = tx
            .query_row(
                "SELECT * FROM tickets WHERE id = ?1",
                params![id],
                row_to_ticket,
            )
            .context("ticket missing after update")?;
        tx.commit()?;
        Ok(TicketMutationOutcome {
            previous: existing,
            ticket,
            newly_unblocked,
        })
    }

    pub fn add_ticket_blocker(&mut self, id: &str, blocker_id: &str) -> Result<Ticket> {
        let bid = blocker_id.trim();
        if bid.is_empty() {
            bail!("blocker ticket id must not be empty");
        }
        let now = now_rfc3339();
        let tx = self.write_tx()?;

        let existing = tx
            .query_row(
                "SELECT * FROM tickets WHERE id = ?1",
                params![id],
                row_to_ticket,
            )
            .optional()?
            .with_context(|| format!("ticket not found: {id}"))?;

        if bid == id {
            bail!("ticket `{id}` cannot block itself");
        }
        let blocker_exists: Option<i64> = tx
            .query_row("SELECT 1 FROM tickets WHERE id = ?1 AND source_id=coalesce(tracker_scope(),'local:board')", params![bid], |r| {
                r.get(0)
            })
            .optional()?;
        if blocker_exists.is_none() {
            bail!("blocker ticket not found: {bid}");
        }

        let mut blocked_by = existing.blocked_by.clone();
        if !blocked_by.iter().any(|b| b == bid) {
            if Self::would_create_blocker_cycle_tx(&tx, id, bid)? {
                bail!("blocker cycle detected: `{id}` cannot be blocked by `{bid}`");
            }
            blocked_by.push(bid.to_string());
        }

        let unresolved = Self::compute_unresolved_blockers_tx(&tx, &blocked_by)?;
        let resolved = unresolved.is_empty();
        let blocked_by_json = serde_json::to_string(&blocked_by)?;
        let unresolved_json = serde_json::to_string(&unresolved)?;

        tx.execute(
            "UPDATE tickets
             SET blocked_by_json = ?2,
                 blockers_resolved = ?3,
                 unresolved_blockers_json = ?4,
                 updated_at = ?5
             WHERE id = ?1",
            params![
                id,
                blocked_by_json,
                if resolved { 1 } else { 0 },
                unresolved_json,
                now
            ],
        )?;
        let updated = tx
            .query_row(
                "SELECT * FROM tickets WHERE id = ?1",
                params![id],
                row_to_ticket,
            )
            .context("ticket missing after adding blocker")?;
        tx.commit()?;
        Ok(updated)
    }

    pub fn remove_ticket_blocker(&mut self, id: &str, blocker_id: &str) -> Result<Ticket> {
        let (updated, _previous) = self.remove_ticket_blocker_returning_previous(id, blocker_id)?;
        Ok(updated)
    }

    /// Atomically removes a blocker inside a `BEGIN IMMEDIATE` transaction and returns
    /// `(updated_ticket, previous_ticket)` so callers can reliably detect eligibility
    /// transitions without TOCTOU races.
    pub fn remove_ticket_blocker_returning_previous(
        &mut self,
        id: &str,
        blocker_id: &str,
    ) -> Result<(Ticket, Ticket)> {
        let bid = blocker_id.trim();
        if bid.is_empty() {
            bail!("blocker ticket id must not be empty");
        }
        let now = now_rfc3339();
        let tx = self.write_tx()?;

        let existing = tx
            .query_row(
                "SELECT * FROM tickets WHERE id = ?1",
                params![id],
                row_to_ticket,
            )
            .optional()?
            .with_context(|| format!("ticket not found: {id}"))?;

        let mut blocked_by = existing.blocked_by.clone();
        blocked_by.retain(|b| b != bid);

        let unresolved = Self::compute_unresolved_blockers_tx(&tx, &blocked_by)?;
        let resolved = unresolved.is_empty();
        let blocked_by_json = serde_json::to_string(&blocked_by)?;
        let unresolved_json = serde_json::to_string(&unresolved)?;

        tx.execute(
            "UPDATE tickets
             SET blocked_by_json = ?2,
                 blockers_resolved = ?3,
                 unresolved_blockers_json = ?4,
                 updated_at = ?5
             WHERE id = ?1",
            params![
                id,
                blocked_by_json,
                if resolved { 1 } else { 0 },
                unresolved_json,
                now
            ],
        )?;
        let updated = tx
            .query_row(
                "SELECT * FROM tickets WHERE id = ?1",
                params![id],
                row_to_ticket,
            )
            .context("ticket missing after removing blocker")?;
        tx.commit()?;
        Ok((updated, existing))
    }

    /// Upserts an external-adapter mirrored ticket projection verbatim into the local Board table.
    ///
    /// Rejects `source == "local"` and refuses to overwrite any existing `source == "local"` row.
    pub fn upsert_mirrored_ticket(&mut self, ticket: &Ticket) -> Result<Ticket> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        let stored = match Self::upsert_mirrored_ticket_tx(&tx, ticket, false, &now)? {
            UpsertTxResult::Upserted { ticket, .. } | UpsertTxResult::SkippedStale(ticket) => {
                ticket
            }
        };
        tx.commit()?;
        Ok(stored)
    }

    /// Freshness-aware mirrored-ticket upsert inside a caller's transaction (finalization's
    /// fenced ticket step): applies `ticket` unless the stored projection is strictly newer.
    /// Returns `true` when the projection was written.
    pub(crate) fn upsert_mirrored_ticket_fresh_in_tx(
        tx: &Transaction<'_>,
        ticket: &Ticket,
        now: &str,
    ) -> Result<bool> {
        Ok(matches!(
            Self::upsert_mirrored_ticket_tx(tx, ticket, true, now)?,
            UpsertTxResult::Upserted { .. }
        ))
    }

    /// Upserts an external-adapter mirrored ticket projection only if its RFC 3339 `updated_at`
    /// timestamp is not strictly older than the stored mirrored row's `updated_at`.
    ///
    /// Used by read write-throughs (`Service::ticket_list` / `Service::ticket_show`). This helper
    /// never posts to `#intake`: the `ab up` Supervisor watch loop owns `#intake` announcements,
    /// so ad-hoc CLI reads must not post or race on them.
    ///
    /// It does, however, atomically maintain the ready-cycle deduplication state (see
    /// [`Self::reset_intake_cycle_without_post_tx`]) so that a read overtaking watch delivery
    /// cannot leave a stale suppression row behind that would swallow the next ready cycle's
    /// announcement.
    pub fn upsert_mirrored_ticket_if_fresh(
        &mut self,
        ticket: &Ticket,
        cfg: &TicketsConfig,
    ) -> Result<MirroredUpsertOutcome> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        let outcome = match Self::upsert_mirrored_ticket_tx(&tx, ticket, true, &now)? {
            UpsertTxResult::Upserted {
                previous,
                ticket: stored,
            } => {
                let eligible_fields = is_ticket_ready_eligible_fields(&stored, cfg);
                let was_eligible_fields = previous
                    .as_ref()
                    .map(|p| is_ticket_ready_eligible_fields(p, cfg));
                Self::reset_intake_cycle_without_post_tx(
                    &tx,
                    &stored,
                    eligible_fields,
                    was_eligible_fields,
                    &now,
                )?;
                MirroredUpsertOutcome {
                    ticket: stored,
                    skipped_stale: false,
                    intake_announced: false,
                }
            }
            UpsertTxResult::SkippedStale(existing) => MirroredUpsertOutcome {
                ticket: existing,
                skipped_stale: true,
                intake_announced: false,
            },
        };
        tx.commit()?;
        Ok(outcome)
    }

    fn upsert_mirrored_ticket_tx(
        tx: &Transaction<'_>,
        ticket: &Ticket,
        skip_if_older: bool,
        now: &str,
    ) -> Result<UpsertTxResult> {
        if ticket.id.trim().is_empty() {
            bail!("mirrored ticket id must not be empty");
        }
        if ticket.source.trim().is_empty() {
            bail!("mirrored ticket source must not be empty");
        }
        if ticket.source == "local" {
            bail!(
                "upsert_mirrored_ticket requires a non-local source (got `local` for `{}`)",
                ticket.id
            );
        }
        validate_ticket_status(&ticket.status)?;
        validate_ticket_priority(&ticket.priority)?;
        validate_ticket_kind(&ticket.kind)?;
        let bound: Option<String> = tx.query_row("SELECT tracker_scope()", [], |r| r.get(0))?;
        if let Some(scope) = bound {
            anyhow::ensure!(
                scope.starts_with(&format!("{}:", ticket.source)),
                "mismatched tracker adapter"
            )
        }
        let canonical = &ticket.id;
        let mut stored = ticket.clone();
        stored.id = super::coordination::storage_id(tx, canonical)?;
        if let Some(parent) = &ticket.parent_id {
            stored.parent_id = Some(super::coordination::storage_id(tx, parent)?);
        }
        let ticket = &stored;

        let existing: Option<Ticket> = tx
            .query_row(
                "SELECT * FROM tickets WHERE id = ?1",
                params![ticket.id],
                row_to_ticket,
            )
            .optional()?;
        if existing.as_ref().is_some_and(|e| e.source == "local") {
            bail!(
                "refusing to overwrite local ticket `{}` via upsert_mirrored_ticket",
                ticket.id
            );
        }

        if skip_if_older && let Some(prev) = &existing {
            if is_strictly_older_rfc3339(&ticket.updated_at, &prev.updated_at) {
                return Ok(UpsertTxResult::SkippedStale(prev.clone()));
            }
            // Equal-timestamp race guard during `abort_build`: between `abort_build` resetting the
            // mirror to `ready` (preserving adapter `updated_at = T1`) and the adapter `ready`
            // write-through (`T2`), an in-flight `in_progress@T1` watch event must not overwrite
            // `ready@T1` and clear the abort suppression row when there is no active build/lease.
            if timestamps_equal_rfc3339(&ticket.updated_at, &prev.updated_at)
                && ticket.status == "in_progress"
                && prev.status == "ready"
            {
                let has_active_build: bool = tx.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM builds
                        WHERE ticket_id = ?1 AND status NOT IN ('merged', 'aborted')
                    )",
                    params![ticket.id],
                    |r| r.get(0),
                )?;
                let has_active_lease: bool = tx.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM leases
                        WHERE resource = ?1 AND expires_at > ?2
                    )",
                    params![format!("ticket:{}", ticket.id), now],
                    |r| r.get(0),
                )?;
                let has_aborted_build: bool = tx.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM builds
                        WHERE ticket_id = ?1 AND status = 'aborted'
                    )",
                    params![ticket.id],
                    |r| r.get(0),
                )?;
                if !has_active_build && !has_active_lease && has_aborted_build {
                    return Ok(UpsertTxResult::SkippedStale(prev.clone()));
                }
            }
        }

        let labels_json = serde_json::to_string(&ticket.labels)?;
        let assignees_json = serde_json::to_string(&ticket.assignees)?;
        let blocked_by_json = serde_json::to_string(&ticket.blocked_by)?;
        let unresolved_blockers_json = serde_json::to_string(&ticket.unresolved_blockers)?;

        // Always use ON CONFLICT DO UPDATE (never INSERT OR REPLACE) so `ON DELETE CASCADE`
        // on `ticket_intake_announcements` never wipes ready-cycle deduplication rows.
        tx.execute(
            "INSERT INTO tickets (
                id, title, body, status, target_branch,
                labels_json, priority, assignees_json,
                blocked_by_json, blockers_resolved, unresolved_blockers_json,
                kind, parent_id, external_url, source,
                created_at, updated_at,source_id,canonical_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,coalesce(tracker_scope(),?15||':legacy'),?18)
             ON CONFLICT(id) DO UPDATE SET
                title = excluded.title,
                body = excluded.body,
                status = excluded.status,
                target_branch = excluded.target_branch,
                labels_json = excluded.labels_json,
                priority = excluded.priority,
                assignees_json = excluded.assignees_json,
                blocked_by_json = excluded.blocked_by_json,
                blockers_resolved = excluded.blockers_resolved,
                unresolved_blockers_json = excluded.unresolved_blockers_json,
                kind = excluded.kind,
                parent_id = excluded.parent_id,
                external_url = excluded.external_url,
                source = excluded.source,
                created_at = excluded.created_at,
                updated_at = excluded.updated_at",
            params![
                ticket.id,
                ticket.title,
                ticket.body,
                ticket.status,
                ticket.target_branch,
                labels_json,
                ticket.priority,
                assignees_json,
                blocked_by_json,
                if ticket.blockers_resolved { 1 } else { 0 },
                unresolved_blockers_json,
                ticket.kind,
                ticket.parent_id,
                ticket.external_url,
                ticket.source,
                ticket.created_at,
                ticket.updated_at,canonical
            ],
        )?;
        let stored = tx
            .query_row(
                "SELECT * FROM tickets WHERE id = ?1",
                params![ticket.id],
                row_to_ticket,
            )
            .context("mirrored ticket missing immediately after upsert")?;
        Ok(UpsertTxResult::Upserted {
            previous: existing,
            ticket: stored,
        })
    }

    /// Read write-through counterpart of [`Self::sync_intake_announcement_tx`] that never posts.
    ///
    /// Clears the `ticket_intake_announcements` suppression row whenever the observed projection
    /// ends a ready cycle (ineligible fields or an active lease) or starts a new one (ineligible
    /// -> eligible transition). The next watch/snapshot application of the eligible projection
    /// then finds no row and announces exactly once. An eligible -> eligible observation leaves
    /// the row untouched, preserving ordinary abort/backfill suppression.
    fn reset_intake_cycle_without_post_tx(
        tx: &Transaction<'_>,
        ticket: &Ticket,
        eligible_fields: bool,
        was_eligible_fields: Option<bool>,
        now: &str,
    ) -> Result<()> {
        let has_active_lease: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM leases
                WHERE resource = ?1 AND expires_at > ?2
            )",
            params![format!("ticket:{}", ticket.id), now],
            |r| r.get(0),
        )?;
        if !eligible_fields || has_active_lease || was_eligible_fields == Some(false) {
            tx.execute(
                "DELETE FROM ticket_intake_announcements WHERE ticket_id = ?1",
                params![ticket.id],
            )?;
        }
        Ok(())
    }

    /// Atomically updates the `ticket_intake_announcements` ready-cycle deduplication state for
    /// `ticket` and posts a single `#intake` notice when `ticket` enters an eligible `ready`
    /// cycle.
    ///
    /// Pass `was_eligible_fields = Some(false)` when the caller knows the ticket transitioned from
    /// an ineligible field state to an eligible one (e.g. a pre-upgrade or aborted `ready` ticket
    /// that was missing `ready_labels`/`ready_assignee` and just received it), clearing any stale
    /// suppression row so the newly eligible cycle announces once.
    pub fn sync_intake_announcement(
        &mut self,
        ticket: &Ticket,
        eligible_fields: bool,
        was_eligible_fields: Option<bool>,
        author: &str,
        intake_wake: bool,
    ) -> Result<bool> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        let announced = Self::sync_intake_announcement_tx(
            &tx,
            ticket,
            eligible_fields,
            was_eligible_fields,
            author,
            intake_wake,
            &now,
        )?;
        tx.commit()?;
        Ok(announced)
    }

    pub(crate) fn sync_intake_announcement_tx(
        tx: &Transaction<'_>,
        ticket: &Ticket,
        eligible_fields: bool,
        was_eligible_fields: Option<bool>,
        author: &str,
        intake_wake: bool,
        now: &str,
    ) -> Result<bool> {
        let has_active_lease: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM leases
                WHERE resource = ?1 AND expires_at > ?2
            )",
            params![format!("ticket:{}", ticket.id), now],
            |r| r.get(0),
        )?;

        if !eligible_fields || has_active_lease {
            tx.execute(
                "DELETE FROM ticket_intake_announcements WHERE ticket_id = ?1",
                params![ticket.id],
            )?;
            return Ok(false);
        }

        if was_eligible_fields == Some(false) {
            tx.execute(
                "DELETE FROM ticket_intake_announcements WHERE ticket_id = ?1",
                params![ticket.id],
            )?;
        }

        let inserted = tx.execute(
            "INSERT OR IGNORE INTO ticket_intake_announcements (ticket_id, announced_at)
             VALUES (?1, ?2)",
            params![ticket.id, now],
        )?;
        if inserted == 0 {
            return Ok(false);
        }

        let (assigned, profile): (Option<String>, bool) =
            tx.query_row("SELECT tracker_recipient(),tracker_profile()", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        let inherited = ticket
            .parent_id
            .as_deref()
            .map(|p| Self::parent_owner(tx, &ticket.id, p))
            .transpose()?
            .flatten();
        let recipient = inherited
            .or(assigned)
            .map(|n| super::instances::canonical(tx, &n))
            .transpose()?;
        if profile && recipient.is_none() {
            bail!("select a tracker project_lead for intake")
        }
        if let Some(id) = &recipient {
            anyhow::ensure!(
                tx.prepare(
                    "SELECT 1 FROM instances WHERE id=? AND kind='director' AND lifecycle='active'"
                )?
                .exists([id])?,
                "inactive tracker Project Lead"
            )
        }
        let body = format_intake_ready_body(ticket);
        Self::post_message_with_options_tx(
            tx,
            "intake",
            None,
            author,
            &body,
            &[Attachment {
                kind: "ticket".to_string(),
                reference: ticket.id.clone(),
            }],
            PostOptions {
                build_id: None,
                recipient: recipient.as_deref(),
                author_turn: None,
                suppress_lead_wake: false,
                suppress_director_wake: !intake_wake,
                suppress_mentions: true,
                director_wake_reason: Some("ticket_ready"),
                custom_responder: None,
                enabled_custom_reactive_roles: &[],
            },
            now,
        )?;
        Ok(true)
    }

    /// Atomically applies a mirrored external ticket upsert (skipping stale projections whose
    /// RFC 3339 `updated_at` is strictly older than the stored mirrored row) and reconciles its
    /// `#intake` ready announcement inside one `BEGIN IMMEDIATE` transaction.
    pub fn apply_mirrored_ticket_upsert(
        &mut self,
        ticket: &Ticket,
        cfg: &TicketsConfig,
        author: &str,
    ) -> Result<MirroredUpsertOutcome> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        let outcome = match Self::upsert_mirrored_ticket_tx(&tx, ticket, true, &now)? {
            UpsertTxResult::SkippedStale(existing) => MirroredUpsertOutcome {
                ticket: existing,
                skipped_stale: true,
                intake_announced: false,
            },
            UpsertTxResult::Upserted {
                previous,
                ticket: stored,
            } => {
                let eligible_fields = is_ticket_ready_eligible_fields(&stored, cfg);
                let was_eligible_fields = previous
                    .as_ref()
                    .map(|p| is_ticket_ready_eligible_fields(p, cfg));
                let intake_announced = Self::sync_intake_announcement_tx(
                    &tx,
                    &stored,
                    eligible_fields,
                    was_eligible_fields,
                    author,
                    cfg.intake_wake,
                    &now,
                )?;
                MirroredUpsertOutcome {
                    ticket: stored,
                    skipped_stale: false,
                    intake_announced,
                }
            }
        };
        tx.commit()?;
        Ok(outcome)
    }

    /// Atomically reconciles an authoritative `event.snapshot` from an external adapter against
    /// the local `.autobuild/board.db` mirror.
    ///
    /// - Protects existing `source = 'local'` rows from overwrite or pruning.
    /// - Skips strictly older projections (`skipped_stale`) while still counting their IDs as
    ///   present so they are never pruned.
    /// - `unapplied_present_ids` lists IDs that appeared in the raw snapshot but whose
    ///   projections could not be applied (e.g. failed validation). They are counted as present so
    ///   their existing mirrored rows are left untouched rather than pruned or closed.
    /// - Prunes vanished `source != 'local'` rows not referenced by `builds`; for FK-pinned
    ///   vanished rows, clears `ticket_intake_announcements` and marks open (`triage`/`icebox`/
    ///   `ready`) rows `closed` while preserving `updated_at`.
    pub fn reconcile_mirrored_snapshot(
        &mut self,
        tickets: &[Ticket],
        unapplied_present_ids: &[String],
        cfg: &TicketsConfig,
    ) -> Result<SnapshotReconcileStats> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        let mut stats = SnapshotReconcileStats::default();
        let present_ids: HashSet<String> = tickets
            .iter()
            .map(|t| t.id.as_str())
            .chain(unapplied_present_ids.iter().map(String::as_str))
            .map(|id| super::coordination::storage_id(&tx, id))
            .collect::<Result<_>>()?;

        for ticket in tickets {
            let existing_source: Option<String> = tx
                .query_row(
                    "SELECT source FROM tickets WHERE id = ?1",
                    params![super::coordination::storage_id(&tx, &ticket.id)?],
                    |r| r.get(0),
                )
                .optional()?;
            if existing_source.as_deref() == Some("local") {
                stats.local_collision_ids.push(ticket.id.clone());
                continue;
            }
            match Self::upsert_mirrored_ticket_tx(&tx, ticket, true, &now)? {
                UpsertTxResult::SkippedStale(_) => {
                    stats.skipped_stale += 1;
                }
                UpsertTxResult::Upserted {
                    previous,
                    ticket: stored,
                } => {
                    stats.upserted += 1;
                    let eligible_fields = is_ticket_ready_eligible_fields(&stored, cfg);
                    let was_eligible_fields = previous
                        .as_ref()
                        .map(|p| is_ticket_ready_eligible_fields(p, cfg));
                    if Self::sync_intake_announcement_tx(
                        &tx,
                        &stored,
                        eligible_fields,
                        was_eligible_fields,
                        "system",
                        cfg.intake_wake,
                        &now,
                    )? {
                        stats.announced_ids.push(stored.id);
                    }
                }
            }
        }

        let existing_mirrored: Vec<(String, String)> = {
            let mut stmt = tx.prepare(
                "SELECT id, status FROM tickets WHERE source != 'local' AND (tracker_scope() IS NULL OR source_id=tracker_scope()) ORDER BY id ASC",
            )?;
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };

        for (id, status) in existing_mirrored {
            if present_ids.contains(id.as_str()) {
                continue;
            }
            let has_build_refs: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM builds WHERE ticket_id = ?1)",
                params![id],
                |r| r.get(0),
            )?;
            if !has_build_refs {
                tx.execute("DELETE FROM tickets WHERE id = ?1", params![id])?;
                stats.pruned += 1;
            } else {
                tx.execute(
                    "DELETE FROM ticket_intake_announcements WHERE ticket_id = ?1",
                    params![id],
                )?;
                if matches!(status.as_str(), "triage" | "icebox" | "ready") {
                    // Preserve adapter `updated_at` so a ticket reappearing with an older
                    // upstream timestamp is not permanently skipped as stale.
                    tx.execute(
                        "UPDATE tickets SET status = 'closed' WHERE id = ?1",
                        params![id],
                    )?;
                }
                stats.fk_pinned_ids.push(id);
            }
        }

        tx.commit()?;
        Ok(stats)
    }

    /// Applies an adapter-pushed `event.ticket_removed` notification to the local mirror without
    /// breaking `builds.ticket_id` foreign keys or touching `source = 'local'` rows.
    ///
    /// When an FK-pinned row is open (`triage`/`icebox`/`ready`), it is marked `closed` while
    /// preserving its existing `updated_at`.
    pub fn apply_mirrored_ticket_removed(&mut self, id: &str) -> Result<MirroredRemoveOutcome> {
        let tx = self.write_tx()?;
        let id = &super::coordination::storage_id(&tx, id)?;
        let existing: Option<(String, String)> = tx
            .query_row(
                "SELECT source, status FROM tickets WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((source, status)) = existing else {
            tx.commit()?;
            return Ok(MirroredRemoveOutcome::NotFound);
        };
        if source == "local" {
            tx.commit()?;
            return Ok(MirroredRemoveOutcome::IgnoredLocal);
        }
        let build_slugs: Vec<String> = {
            let mut stmt =
                tx.prepare("SELECT slug FROM builds WHERE ticket_id = ?1 ORDER BY slug ASC")?;
            stmt.query_map(params![id], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        if !build_slugs.is_empty() {
            tx.execute(
                "DELETE FROM ticket_intake_announcements WHERE ticket_id = ?1",
                params![id],
            )?;
            let closed_open_ticket = if matches!(status.as_str(), "triage" | "icebox" | "ready") {
                // Preserve adapter `updated_at` so a ticket reappearing later is not treated as stale.
                tx.execute(
                    "UPDATE tickets SET status = 'closed' WHERE id = ?1",
                    params![id],
                )?;
                true
            } else {
                false
            };
            tx.commit()?;
            return Ok(MirroredRemoveOutcome::PinnedByBuilds {
                build_slugs,
                closed_open_ticket,
            });
        }
        tx.execute("DELETE FROM tickets WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(MirroredRemoveOutcome::Deleted)
    }

    /// Removes a mirrored ticket row if present.
    ///
    /// Refuses to remove `source == "local"` rows and fails cleanly if any `builds` row still
    /// references `ticket_id = id`.
    pub fn remove_mirrored_ticket(&mut self, id: &str) -> Result<bool> {
        let id = &self.tracker_id(id)?;
        let tx = self.write_tx()?;
        let existing_source: Option<String> = tx
            .query_row(
                "SELECT source FROM tickets WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(source) = existing_source else {
            tx.commit()?;
            return Ok(false);
        };
        if source == "local" {
            bail!("refusing to remove local ticket `{id}` via remove_mirrored_ticket");
        }
        let mut stmt =
            tx.prepare("SELECT slug FROM builds WHERE ticket_id = ?1 ORDER BY slug ASC")?;
        let referencing: Vec<String> = stmt
            .query_map(params![id], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        if !referencing.is_empty() {
            bail!(
                "cannot remove mirrored ticket `{id}`: referenced by build(s): {}",
                referencing.join(", ")
            );
        }
        let deleted = tx.execute("DELETE FROM tickets WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(deleted > 0)
    }

    // --- Leases ---

    /// Acquires (or renews) a TTL lease. Expired leases are reaped first, except non-expiring
    /// `orphan-hold:` holds. The `supervisor` lease is refused (use the takeover API).
    pub fn acquire_lease(
        &mut self,
        resource: &str,
        holder: &str,
        ttl_seconds: i64,
    ) -> Result<bool> {
        let resource = &super::instances::lease_key(self.conn(), resource)?;
        let resource = resource.as_str();
        if resource == super::lifecycle::SUPERVISOR_LEASE {
            bail!("the `supervisor` lease is only acquired through the supervisor takeover API");
        }
        if ttl_seconds <= 0 {
            bail!("lease ttl_seconds must be >= 1, got {ttl_seconds}");
        }
        let now = Utc::now();
        let delta = ChronoDuration::try_seconds(ttl_seconds)
            .with_context(|| format!("lease ttl_seconds out of range: {ttl_seconds}"))?;
        let expires_at = now
            .checked_add_signed(delta)
            .filter(|dt| dt.year() <= 9999)
            .with_context(|| {
                format!("lease expiration timestamp out of range for ttl_seconds={ttl_seconds}")
            })?;
        let now_str = now.to_rfc3339();
        let exp_str = expires_at.to_rfc3339();
        let tx = self.write_tx()?;
        // Secondary target and physical leases belong to the same unique landing
        // attempt. Once its writer lease expires the inherited flock still fences Git.
        if holder.starts_with("landing:") || holder.starts_with("finalize-parent|") {
            tx.execute("DELETE FROM leases WHERE (holder LIKE 'landing:%' OR holder LIKE 'finalize-parent|%')
              AND holder IN (SELECT holder FROM leases WHERE resource LIKE 'worktree-write:%' AND expires_at<=?)",[&now_str])?;
        }
        if resource.starts_with("worktree-write:") && super::specialists::busy(&tx, resource)? {
            return Ok(false);
        }
        if let Some(slug) = holder.strip_prefix("merge:") {
            anyhow::ensure!(!tx.prepare("SELECT 1 FROM change_intents i JOIN builds b ON b.id=i.build_id WHERE b.slug=? OR 'worktree-write:'||b.slug=?")?.exists(params![slug,resource])?,"pending worktree creation");
        }
        if let Some(id) = resource.strip_suffix(":interactive") {
            let busy = tx
                .prepare(
                    "SELECT 1 FROM leases WHERE resource IN ('turn:'||?1,?1||':fallback-hold')
                   AND (expires_at>?2 OR holder LIKE 'orphan-hold:%')
                 UNION ALL SELECT 1 FROM turn_runs WHERE instance_id=?1 AND ended_at IS NULL",
                )?
                .exists(params![id, now_str])?;
            if busy {
                return Ok(false);
            }
        } else if let Some(id) = resource.strip_prefix("turn:")
            && tx
                .prepare(
                    "SELECT 1 FROM leases WHERE resource=?1||':interactive' AND expires_at>?2",
                )?
                .exists(params![id, now_str])?
        {
            return Ok(false);
        }
        tx.execute(
            "DELETE FROM leases WHERE resource = ?1 AND expires_at <= ?2 AND holder NOT LIKE 'orphan-hold:%'",
            params![resource, now_str],
        )?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT holder FROM leases WHERE resource = ?1",
                params![resource],
                |r| r.get(0),
            )
            .optional()?;
        match existing {
            None => {
                tx.execute(
                    "INSERT INTO leases (resource, holder, expires_at, acquired_at) VALUES (?1, ?2, ?3, ?4)",
                    params![resource, holder, exp_str, now_str],
                )?;
                tx.commit()?;
                Ok(true)
            }
            Some(current) if current == holder => {
                tx.execute(
                    "UPDATE leases SET expires_at = ?2 WHERE resource = ?1",
                    params![resource, exp_str],
                )?;
                tx.commit()?;
                Ok(true)
            }
            Some(_) => {
                tx.commit()?;
                Ok(false)
            }
        }
    }

    /// Releases a lease. With `holder = None` the release is unconditional, except that it never
    /// deletes an `orphan-hold:` hold and refuses the `supervisor` lease.
    pub fn release_lease(&mut self, resource: &str, holder: Option<&str>) -> Result<()> {
        let resource = &super::instances::lease_key(self.conn(), resource)?;
        let resource = resource.as_str();
        if holder.is_none() && resource == super::lifecycle::SUPERVISOR_LEASE {
            bail!("refusing an unconditional release of the `supervisor` lease");
        }
        let tx = self.write_tx()?;
        if let Some(h) = holder {
            tx.execute(
                "DELETE FROM leases WHERE resource = ?1 AND holder = ?2",
                params![resource, h],
            )?;
        } else {
            tx.execute(
                "DELETE FROM leases WHERE resource = ?1 AND holder NOT LIKE 'orphan-hold:%'",
                params![resource],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_active_lease(&self, resource: &str) -> Result<Option<Lease>> {
        let resource = &super::instances::lease_key(self.conn(), resource)?;
        let resource = resource.as_str();
        let now = now_rfc3339();
        self.conn()
            .query_row(
                "SELECT resource, holder, expires_at, acquired_at FROM leases
                 WHERE resource = ?1 AND (expires_at > ?2 OR holder LIKE 'orphan-hold:%')",
                params![resource, now],
                |row| {
                    Ok(Lease {
                        resource: row.get(0)?,
                        holder: row.get(1)?,
                        expires_at: row.get(2)?,
                        acquired_at: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    // --- Builds ---
    pub fn parent_owner(
        db: &rusqlite::Connection,
        child: &str,
        parent: &str,
    ) -> Result<Option<String>> {
        // Bare legacy parent IDs may also exist on an unrelated tracker.
        let mut stmt = db.prepare(
            "WITH attempts AS (
                SELECT b.project_lead_instance_id AS owner, b.status NOT IN ('merged','aborted') AS active
                FROM tickets child JOIN tickets parent ON parent.id=child.parent_id
                JOIN builds b ON b.ticket_id=parent.id
                WHERE child.id=? AND parent.id=? AND child.source_id=parent.source_id
             )
             SELECT DISTINCT owner FROM attempts WHERE active=(SELECT max(active) FROM attempts)"
        )?;
        let mut owners = stmt
            .query_map(params![child, parent], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        if owners.len() > 1 {
            anyhow::bail!("ambiguous parent ownership, specify --project-lead");
        }
        Ok(owners.pop())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_build(
        &mut self,
        slug: &str,
        ticket_id: Option<&str>,
        target_branch: &str,
        branch: &str,
        worktree_path: &str,
        head_sha: Option<&str>,
        turns_budget: i64,
    ) -> Result<Build> {
        self.create_build_with_owner(
            slug,
            ticket_id,
            target_branch,
            branch,
            worktree_path,
            head_sha,
            turns_budget,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_build_with_owner(
        &mut self,
        slug: &str,
        ticket_id: Option<&str>,
        target_branch: &str,
        branch: &str,
        worktree_path: &str,
        head_sha: Option<&str>,
        turns_budget: i64,
        owner: Option<&str>,
        inherited: Option<&str>,
    ) -> Result<Build> {
        self.create_reserved_build(
            slug,
            ticket_id,
            target_branch,
            branch,
            worktree_path,
            head_sha,
            turns_budget,
            owner,
            inherited,
            None,
            false,
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub fn create_reserved_build(
        &mut self,
        slug: &str,
        ticket_id: Option<&str>,
        target_branch: &str,
        branch: &str,
        worktree_path: &str,
        head_sha: Option<&str>,
        turns_budget: i64,
        owner: Option<&str>,
        inherited: Option<&str>,
        reservation: Option<&super::coordination::Reservation>,
        ignore: bool,
    ) -> Result<Build> {
        let path = std::path::Path::new(worktree_path);
        let checkout = super::changes::registered(path).or_else(|_| -> Result<_> {
            if let Some(id) = super::read_identity(self.conn())? {
                anyhow::ensure!(id.checkouts.len() == 1, "ambiguous checkout");
                return Ok(id.checkouts.into_values().next().unwrap());
            }
            // Detached Board fixtures can model a checkout without a Git directory.
            let root = self
                .path()
                .parent()
                .context("missing Board directory")?
                .canonicalize()?;
            Ok(crate::context::CheckoutBinding {
                common_dir: root.join(".git"),
                main_root: root,
            })
        })?;
        self.create_coordinated(
            super::BuildCoordination {
                slug,
                ticket_id,
                lead_home: path,
                turns_budget,
                owner,
                inherited,
            },
            &[super::NewChange {
                name: "default",
                checkout: &checkout,
                worktree_path: path,
                owns_worktree: true,
                branch,
                target_branch,
                head_sha,
                integration_change_id: None,
            }],
            true,
            reservation,
            ignore,
            None,
        )
        .map(|(build, _)| build)
    }

    pub fn create_build_with_changes(
        &mut self,
        coord: super::BuildCoordination<'_>,
        changes: &[super::NewChange<'_>],
    ) -> Result<Build> {
        self.create_coordinated(coord, changes, false, None, false, None)
            .map(|(build, _)| build)
    }
    pub(crate) fn create_coordinated(
        &mut self,
        coord: super::BuildCoordination<'_>,
        changes: &[super::NewChange<'_>],
        legacy: bool,
        reservation: Option<&super::coordination::Reservation>,
        ignore: bool,
        kickoff: Option<Kickoff<'_>>,
    ) -> Result<(Build, String)> {
        let super::BuildCoordination {
            slug,
            ticket_id,
            lead_home,
            turns_budget,
            owner,
            inherited,
        } = coord;
        let pin = match &kickoff {
            Some(k) => Some(k.pin.clone()),
            None if !legacy => Some(super::assignments::Pin::resolve(lead_home)?),
            None => None,
        };
        let mode = if legacy { "automatic" } else { "explicit" };
        anyhow::ensure!(lead_home.is_absolute(), "absolute lead home required");
        let id = format!("bld_{}", &Uuid::new_v4().simple().to_string()[..12]);
        // ADR 028: a new build's channel is named by its slug.
        let ch_id = slug.to_string();
        let now = now_rfc3339();
        for c in changes {
            if !legacy {
                super::changes::validate_checkout(c)?;
                anyhow::ensure!(c.worktree_path.try_exists()?, "missing change worktree");
            }
            if kickoff.is_some() {
                anyhow::ensure!(
                    super::changes::registered(c.worktree_path)? == *c.checkout
                        && crate::git::current_branch(c.worktree_path)? == c.branch
                        && Some(crate::git::head_sha(c.worktree_path)?.as_str()) == c.head_sha,
                    "worktree changed before kickoff"
                );
            }
        }
        let tx = self.write_tx()?;
        anyhow::ensure!(!tx.prepare("SELECT 1 FROM build_terminals t JOIN builds b ON t.build_id=b.id WHERE b.ticket_id=? AND t.completed_at IS NULL")?.exists([ticket_id])?,"terminal effects pending");
        if let Some(r) = reservation {
            r.commit(&tx, slug, ticket_id, ignore)?;
        } else {
            let reserved = tx
                .prepare(
                    "SELECT 1 FROM leases WHERE holder LIKE 'setup:%'
 AND resource IN ('ticket:'||?1,'attempt:'||?2) AND expires_at>?3
 UNION ALL SELECT 1 FROM start_intents WHERE ticket_id=?1 OR slug=?2",
                )?
                .exists(params![ticket_id, slug, now])?;
            anyhow::ensure!(!reserved, "attempt reserved");
        }
        let owner = match owner {
            Some(id) => id.to_owned(),
            None => tx
                .query_row(
                    "SELECT min(id) FROM instances
                 WHERE kind='director' AND is_default AND lifecycle='active'
                 HAVING count(*)=1",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .context("select a unique Project Lead")?,
        };
        if let Some(parent) = inherited {
            anyhow::ensure!(
                Self::parent_owner(&tx, ticket_id.context("missing child ticket")?, parent)?
                    .as_ref()
                    == Some(&owner),
                "parent Project Lead changed"
            );
        }
        let taken: Option<String> = tx
            .query_row(
                "SELECT kind FROM channels WHERE id = ?1",
                params![ch_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(kind) = taken {
            anyhow::bail!("channel #{ch_id} already exists (kind {kind})");
        }
        anyhow::ensure!(
            tx.prepare(
                "SELECT 1 FROM instances WHERE id=? AND lifecycle='active' AND kind='director'"
            )?
            .exists([&owner])?,
            "inactive Project Lead"
        );
        for c in changes {
            if let Some(r) = reservation
                && let Some(pin) = &r.pin
            {
                pin.check()?;
            }
            let origin = reservation
                .and_then(|r| r.sha.as_deref())
                .map_or((None, None), |sha| (Some(c.target_branch), Some(sha)));
            super::changes::insert(&tx, &id, c, origin)?;
        }
        // The active-parent lookup joins builds, so siblings in this new batch
        // become visible together. Resolve them independently of input order.
        if changes.len() > 1 {
            tx.execute(
                "UPDATE changes AS child SET integration_change_id=(
                    SELECT p.id FROM changes p WHERE p.build_id=child.build_id
                    AND p.id<>child.id AND p.repository_id=child.repository_id
                    AND p.branch=child.target_branch)
                 WHERE child.build_id=? AND child.integration_change_id IS NULL",
                [&id],
            )?;
        }
        tx.execute("INSERT INTO builds(id,slug,ticket_id,status,stage,summary,turns_budget,created_at,updated_at,project_lead_instance_id,completion_mode)
          VALUES(?1,?2,?3,'active','init','Build created',?4,?5,?5,?6,?7)",params![id,slug,ticket_id,turns_budget,now,owner,mode])?;
        anyhow::ensure!(
            tx.execute(
                "UPDATE instances SET home=? WHERE build_id=? AND kind='lead' AND home=''",
                params![
                    pin.as_ref().map(|p| p.home.as_str()).or(lead_home.to_str()),
                    id
                ]
            )? == 1,
            "missing lead instance"
        );
        if let Some(pin) = pin {
            pin.check()?;
            let lead = format!("lead:{slug}");
            pin.insert(&tx, &lead)?;
            if let Some(grants) = kickoff.as_ref().and_then(|k| k.grants) {
                tx.execute(
                    "UPDATE instance_home_pins SET grants=? WHERE instance_id=?",
                    params![serde_json::to_string(grants)?, lead],
                )?;
            }
        }
        let prior: Option<String> = tx
            .query_row(
                "SELECT channel_id FROM ticket_channels WHERE ticket_id=?",
                [ticket_id],
                |r| r.get(0),
            )
            .optional()?;
        let channel = if let Some(channel) = prior {
            tx.execute(
                "UPDATE channels SET build_id=? WHERE id=?",
                params![id, channel],
            )?;
            channel
        } else {
            tx.execute(
                "INSERT INTO channels (id,kind,build_id,created_at) VALUES (?1,'build',?2,?3)",
                params![ch_id, id, now],
            )?;
            if let Some(tid) = ticket_id {
                tx.execute(
                    "INSERT INTO ticket_channels VALUES (?,?)",
                    params![tid, ch_id],
                )?;
            }
            ch_id
        };
        tx.execute(
            "INSERT INTO build_channels VALUES (?,?)",
            params![id, channel],
        )?;
        if let Some(tid) = ticket_id {
            let prev_status: Option<String> = tx
                .query_row(
                    "SELECT status FROM tickets WHERE id = ?1",
                    params![tid],
                    |r| r.get(0),
                )
                .optional()?;
            tx.execute(
                "UPDATE tickets
                 SET status = 'in_progress',
                     updated_at = CASE WHEN source = 'local' THEN ?2 ELSE updated_at END
                 WHERE id = ?1",
                params![tid, now],
            )?;
            tx.execute(
                "DELETE FROM ticket_intake_announcements WHERE ticket_id = ?1",
                params![tid],
            )?;
            if prev_status.as_deref() == Some("done") {
                let _ = Self::recompute_local_dependents_tx(&tx, tid, &now)?;
            }
        }
        if let Some(k) = kickoff {
            Self::post_message_with_options_tx(
                &tx,
                &channel,
                None,
                k.author,
                k.body,
                &[Attachment {
                    kind: "ticket".into(),
                    reference: ticket_id.context("missing ticket")?.into(),
                }],
                PostOptions {
                    author_turn: k.turn,
                    ..Default::default()
                },
                &now,
            )?;
        }
        let build = tx.query_row("SELECT * FROM build_compat WHERE id=?", [&id], row_to_build)?;
        tx.commit()?;
        Ok((build, channel))
    }

    pub fn get_build_by_slug(&self, slug: &str) -> Result<Option<Build>> {
        self.conn()
            .query_row(
                "SELECT * FROM build_compat WHERE slug = ?1 OR id = ?1",
                params![slug],
                row_to_build,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_builds(&self, include_finished: bool) -> Result<Vec<Build>> {
        let sql = if include_finished {
            "SELECT * FROM build_compat ORDER BY updated_at DESC"
        } else {
            "SELECT * FROM build_compat WHERE status NOT IN ('merged', 'aborted') ORDER BY updated_at DESC"
        };
        let mut stmt = self.conn().prepare(sql)?;
        let rows = stmt.query_map([], row_to_build)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn update_build_fields(
        &mut self,
        slug: &str,
        status: Option<&str>,
        stage: Option<&str>,
        summary: Option<&str>,
        blocked_reason: Option<Option<&str>>,
        head_sha: Option<&str>,
    ) -> Result<Build> {
        let tx = self.write_tx()?;
        Self::update_fields_tx(&tx, slug, status, stage, summary, blocked_reason, head_sha)?;
        let build = tx.query_row(
            "SELECT * FROM build_compat WHERE slug=?1 OR id=?1",
            [slug],
            row_to_build,
        )?;
        tx.commit()?;
        Ok(build)
    }

    pub(crate) fn update_fields_tx(
        tx: &Transaction<'_>,
        slug: &str,
        status: Option<&str>,
        stage: Option<&str>,
        summary: Option<&str>,
        blocked_reason: Option<Option<&str>>,
        head_sha: Option<&str>,
    ) -> Result<()> {
        let existing = tx
            .query_row(
                "SELECT * FROM build_compat WHERE slug=?1 OR id=?1",
                [slug],
                row_to_build,
            )
            .with_context(|| format!("build not found: {slug}"))?;
        anyhow::ensure!(
            !matches!(status, Some("merged" | "aborted"))
                && !matches!(existing.status.as_str(), "merged" | "aborted"),
            "terminal build status requires completion or abort"
        );
        if let Some(sha) = head_sha {
            let c = super::require_single_change_tx(tx, &existing.id)?;
            tx.execute(
                "UPDATE changes SET head_sha=? WHERE id=?",
                params![sha, c.id],
            )?;
        }
        let now = now_rfc3339();
        let next_blocked: Option<String> = match blocked_reason {
            Some(opt) => opt.map(|s| s.to_string()),
            None => existing.blocked_reason.clone(),
        };

        tx.execute(
            "UPDATE builds
             SET status = ?2, stage = ?3, summary = ?4, blocked_reason = ?5,
                 updated_at = ?6
             WHERE id = ?1",
            params![
                existing.id,
                status.unwrap_or(&existing.status),
                stage.unwrap_or(&existing.stage),
                summary.unwrap_or(&existing.summary),
                next_blocked,
                now
            ],
        )?;
        Ok(())
    }

    pub fn add_build_budget(&mut self, slug: &str, add_turns: i64) -> Result<Build> {
        if add_turns <= 0 {
            bail!("--add must be a positive integer");
        }
        let existing = self
            .get_build_by_slug(slug)?
            .with_context(|| format!("build not found: {slug}"))?;
        let now = now_rfc3339();
        let next_status = if existing.status == "blocked"
            && existing
                .blocked_reason
                .as_deref()
                .unwrap_or("")
                .contains("budget")
        {
            "active"
        } else {
            &existing.status
        };
        let next_blocked = if next_status == "active" && existing.status == "blocked" {
            None
        } else {
            existing.blocked_reason.clone()
        };
        let tx = self.write_tx()?;
        tx.execute(
            "UPDATE builds SET turns_budget = turns_budget + ?2, status = ?3, blocked_reason = ?4, updated_at = ?5 WHERE id = ?1",
            params![existing.id, add_turns, next_status, next_blocked, now],
        )?;
        tx.commit()?;
        self.get_build_by_slug(&existing.slug)?
            .context("build missing after budget update")
    }

    pub fn increment_build_turns(&mut self, build_id: &str) -> Result<(i64, i64)> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        tx.execute(
            "UPDATE builds SET turns_used = turns_used + 1, updated_at = ?2 WHERE id = ?1",
            params![build_id, now],
        )?;
        let (used, budget): (i64, i64) = tx.query_row(
            "SELECT turns_used, turns_budget FROM builds WHERE id = ?1",
            params![build_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        tx.commit()?;
        Ok((used, budget))
    }

    pub fn mark_build_merged(
        &mut self,
        build_id: &str,
        approved_by: &str,
        merged_sha: &str,
    ) -> Result<Build> {
        Ok(self
            .mark_build_merged_with_unblocked(build_id, approved_by, merged_sha)?
            .build)
    }

    /// Thin unguarded wrapper over [`Board::commit_build_finalization`] for a local merge commit
    /// (the effects journal is inserted; callers that do not run the executor leave it pending).
    pub fn mark_build_merged_with_unblocked(
        &mut self,
        build_id: &str,
        approved_by: &str,
        merged_sha: &str,
    ) -> Result<MergeBuildOutcome> {
        let commit =
            super::finalize::FinalizeCommit::local_merge(build_id, approved_by, merged_sha);
        match self.commit_build_finalization(None, &commit)? {
            super::forge::Guarded::Done(super::finalize::CommitOutcome::Committed {
                build,
                newly_unblocked,
                ..
            }) => Ok(MergeBuildOutcome {
                build,
                newly_unblocked,
            }),
            super::forge::Guarded::Done(super::finalize::CommitOutcome::AlreadyMerged {
                build,
                ..
            }) => Ok(MergeBuildOutcome {
                build,
                newly_unblocked: Vec::new(),
            }),
            super::forge::Guarded::Fenced => unreachable!("unguarded commit cannot be fenced"),
        }
    }

    /// Retires a finished build's queued work (shared by abort and merge finalization): queued
    /// specialist jobs are cancelled, pending timers cancelled, and Build assignment wakes that are
    /// `pending` or claimed-but-unstamped (`running`, `claimed_by_turn_id IS NULL`, a launch that
    /// has not committed and will be refused with `BuildFinished`) are marked `done`.
    pub(crate) fn drain_build_work_tx(
        tx: &Transaction<'_>,
        build_id: &str,
        _slug: &str,
        job_summary: &str,
        now: &str,
    ) -> Result<DrainedWork> {
        let jobs = tx.execute(
            "UPDATE specialist_jobs
             SET status = 'cancelled', ended_at = ?2, result_summary = ?3
             WHERE build_id = ?1 AND status = 'queued'",
            params![build_id, now, job_summary],
        )?;
        let wakes = tx.execute(
            "UPDATE wakes
             SET status = 'done', processed_at = ?2
             WHERE target_instance_id IN (SELECT id FROM instances WHERE build_id=?1)
               AND (status = 'pending' OR (status = 'running' AND claimed_by_turn_id IS NULL))",
            params![build_id, now],
        )?;
        let channel_id = channel_for_build_conn(tx, build_id)?;
        let timers = tx.execute(
            "UPDATE timers
             SET status = 'cancelled'
             WHERE status = 'pending' AND (target_instance_id IN (SELECT id FROM instances WHERE build_id=?1) OR (?2 IS NOT NULL AND channel_id = ?2))",
            params![build_id, channel_id],
        )?;
        Ok(DrainedWork {
            jobs,
            wakes,
            timers,
        })
    }

    pub fn abort_build(
        &mut self,
        slug_or_id: &str,
        actor: &str,
        reason: Option<&str>,
    ) -> Result<AbortBuildStats> {
        let before = self
            .get_build_by_slug(slug_or_id)?
            .with_context(|| format!("build not found: {slug_or_id}"))?;
        // This compatibility entry point has no selected repository bindings.
        anyhow::ensure!(
            before.change_count <= 1,
            "use the Service to abort a multi-change build"
        );
        self.abort_snapshot(slug_or_id, actor, reason, &self.list_changes(&before.id)?)
    }
    pub(crate) fn abort_snapshot(
        &mut self,
        slug_or_id: &str,
        actor: &str,
        reason: Option<&str>,
        changes: &[super::Change],
    ) -> Result<AbortBuildStats> {
        let clean_reason = reason.map(str::trim).filter(|s| !s.is_empty());
        let before = self
            .get_build_by_slug(slug_or_id)?
            .context("unknown build")?;
        let attempts = super::coordination::pending(self.conn(), &before.id)?;
        let _locks = attempts
            .iter()
            .map(|p| super::coordination::attempt_lock(self, &p.attempt))
            .collect::<Result<Vec<_>>>()?;
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        anyhow::ensure!(
            attempts == super::coordination::pending(&tx, &before.id)?
                && tx
                    .prepare("SELECT id FROM changes WHERE build_id=? ORDER BY name")?
                    .query_map([&before.id], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
                    .iter()
                    .eq(changes.iter().map(|c| &c.id)),
            "build changes raced abort"
        );
        let existing = tx.query_row(
            "SELECT * FROM build_compat WHERE id=?",
            [&before.id],
            row_to_build,
        )?;
        anyhow::ensure!(
            existing.status != "merged",
            "cannot abort build `{}`: build is already merged",
            existing.slug
        );
        anyhow::ensure!(
            existing.status != "aborted",
            "build `{}` is already aborted",
            existing.slug
        );
        anyhow::ensure!(
            existing.project_lead_instance_id == before.project_lead_instance_id,
            "changed Build owner"
        );
        super::terminal::check_landing(&tx, &existing)?;
        let mut warnings = attempts
            .iter()
            .map(|p| p.dismiss(&tx, &before.id, actor))
            .collect::<Result<Vec<_>>>()?;
        for c in changes {
            let c = super::changes::by_id(&tx, &c.id)?;
            if c.landing_state == "merged" {
                continue;
            }
            if (c.pr_url.is_some() || c.pr_number.is_some())
                && !matches!(c.pr_state.as_deref(), Some("closed" | "merged"))
            {
                warnings.push(format!(
                    "{} may still have an outstanding remote PR. Check it manually.",
                    c.name
                ));
            }
            tx.execute(
                "DELETE FROM evidence WHERE kind='queue' AND subject=?",
                [&c.id],
            )?;
            tx.execute("UPDATE changes SET landing_state='aborted',merge_approval_json=NULL,merge_approved_by=NULL,merge_approved_at=NULL,merge_approved_sha=NULL WHERE id=?", [&c.id])?;
        }
        let summary = format!(
            "Aborted by {actor}{}",
            clean_reason.map(|r| format!(": {r}")).unwrap_or_default()
        );
        let job_summary = format!(
            "cancelled: build aborted by {actor}{}",
            clean_reason.map(|r| format!(": {r}")).unwrap_or_default()
        );
        let drained =
            Self::drain_build_work_tx(&tx, &existing.id, &existing.slug, &job_summary, &now)?;
        let (cancelled_jobs, cancelled_wakes, cancelled_timers) =
            (drained.jobs, drained.wakes, drained.timers);

        tx.execute(
            "UPDATE builds
             SET status = 'aborted', summary = ?2, blocked_reason = NULL, updated_at = ?3
             WHERE id = ?1",
            params![existing.id, summary, now],
        )?;

        let mut lease_released = false;
        let mut ticket_reset = false;
        if let Some(tid) = existing.ticket_id.as_deref() {
            let deleted = tx.execute(
                "DELETE FROM leases WHERE resource = ?1 AND holder = ?2",
                params![format!("ticket:{tid}"), format!("build:{}", existing.slug)],
            )?;
            lease_released = deleted > 0;

            let updated = tx.execute(
                "UPDATE tickets
                 SET status = 'ready',
                     updated_at = CASE WHEN source = 'local' THEN ?2 ELSE updated_at END
                 WHERE id = ?1 AND status = 'in_progress'",
                params![tid, now],
            )?;
            ticket_reset = updated > 0;
            if ticket_reset {
                // Consistent abort -> ready policy across local and external sources:
                // suppress automatic #intake re-announcement after a manual/Director abort
                // while leaving later ineligible -> eligible transitions able to announce.
                tx.execute(
                    "INSERT OR IGNORE INTO ticket_intake_announcements (ticket_id, announced_at)
                     SELECT id, ?2 FROM tickets
                     WHERE id = ?1 AND status = 'ready' AND blockers_resolved = 1",
                    params![tid, now],
                )?;
            }
        }

        let build = tx.query_row(
            "SELECT * FROM build_compat WHERE id=?",
            [&existing.id],
            row_to_build,
        )?;
        let stats = AbortBuildStats {
            warnings,
            build,
            cancelled_jobs,
            cancelled_wakes,
            cancelled_timers,
            lease_released,
            ticket_reset,
        };
        super::terminal::record(&tx, &stats, actor, clean_reason, &[])?;
        tx.commit()?;
        Ok(stats)
    }

    pub fn get_active_build_by_branch(
        &self,
        branch: &str,
        exclude_build_id: Option<&str>,
    ) -> Result<Option<Build>> {
        let mut stmt=self.conn().prepare("SELECT c.build_id FROM changes c JOIN builds b ON b.id=c.build_id WHERE branch=?1 AND status NOT IN ('merged','aborted') AND (?2 IS NULL OR (b.id!=?2 AND repository_id=(SELECT repository_id FROM build_compat WHERE id=?2)))")?;
        let mut rows =
            stmt.query_map(params![branch, exclude_build_id], |r| r.get::<_, String>(0))?;
        let Some(id) = rows.next().transpose()? else {
            return Ok(None);
        };
        anyhow::ensure!(rows.next().is_none(), "ambiguous branch {branch}");
        self.single_change(&id)?;
        self.get_build_by_slug(&id)
    }

    pub fn list_active_children_for_branch(
        &self,
        branch: &str,
        exclude_build_id: &str,
    ) -> Result<Vec<Build>> {
        let mut stmt = self.conn().prepare(
            "SELECT * FROM build_compat
             WHERE id IN (SELECT build_id FROM changes WHERE target_branch=?1 AND landing_state IN ('active','queued') AND repository_id=(SELECT repository_id FROM build_compat WHERE id=?2))
               AND id != ?2
               AND status NOT IN ('merged', 'aborted')
             ORDER BY slug ASC",
        )?;
        let rows = stmt.query_map(params![branch, exclude_build_id], row_to_build)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn record_integration_child_merged(
        &mut self,
        parent_build_id: &str,
        new_head_sha: &str,
    ) -> Result<IntegrationLandingUpdate> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        let update = Self::record_integration_child_merged_tx(
            &tx,
            &super::require_single_change_tx(&tx, parent_build_id)?.id,
            Some(new_head_sha),
            &now,
        )?;
        tx.commit()?;
        Ok(update)
    }

    /// Records a child landing on an active parent integration build. `new_head = Some(sha)`
    /// sets the parent's `head_sha` (a landing Autobuild verified locally); `None` leaves it
    /// untouched and always invalidates a recorded verification (the parent branch moved, but
    /// nothing proves which SHA its worktree now has).
    pub(crate) fn record_integration_child_merged_tx(
        tx: &Transaction<'_>,
        parent_change_id: &str,
        new_head: Option<&str>,
        now: &str,
    ) -> Result<IntegrationLandingUpdate> {
        let change = super::changes::by_id(tx, parent_change_id)?;
        let parent_build_id = &change.build_id;
        let parent = tx
            .query_row(
                "SELECT * FROM build_compat WHERE id = ?1",
                params![parent_build_id],
                row_to_build,
            )
            .optional()?
            .with_context(|| format!("parent build not found: {parent_build_id}"))?;

        super::forge::invalidate_queued_marker_tx(tx, &change.id)?;
        let previous_verify_status = change.verify_status;
        let verify_invalidated = previous_verify_status != "none"
            && new_head.is_none_or(|h| change.verify_sha.as_deref() != Some(h));
        let head_changed = new_head.is_none_or(|h| change.head_sha.as_deref() != Some(h));
        tx.execute("UPDATE changes SET head_sha=coalesce(?2,head_sha),verify_status=CASE WHEN ?3 THEN 'none' ELSE verify_status END,
        verify_sha=CASE WHEN ?3 THEN NULL ELSE verify_sha END,verify_receipt_id=CASE WHEN ?3 THEN NULL ELSE verify_receipt_id END WHERE id=?1",params![change.id,new_head,verify_invalidated])?;
        tx.execute("UPDATE builds SET status=CASE WHEN status='ready_to_merge' AND ? THEN 'active' ELSE status END,updated_at=? WHERE id=?",params![head_changed||verify_invalidated,now,parent.id])?;
        let mut stmt = tx.prepare(
            "SELECT CASE WHEN b.change_count=1 THEN b.slug ELSE b.slug||'/'||c.name END,c.landing_state
             FROM changes c JOIN build_compat b ON b.id=c.build_id WHERE c.target_branch=? AND c.id<>? AND c.repository_id=? AND c.landing_state!='aborted' AND b.status!='aborted' ORDER BY b.slug,c.name")?;
        let child_rows = stmt.query_map(
            params![change.branch, change.id, change.repository_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?;

        let mut total_children = 0usize;
        let mut landed_children = 0usize;
        let mut active_children = Vec::new();
        for row in child_rows {
            let (slug, status) = row?;
            total_children += 1;
            if status == "merged" {
                landed_children += 1;
            } else {
                active_children.push(slug);
            }
        }
        drop(stmt);

        let updated_parent = tx
            .query_row(
                "SELECT * FROM build_compat WHERE id = ?1",
                params![parent.id],
                row_to_build,
            )
            .context("parent build missing after integration landing update")?;

        Ok(IntegrationLandingUpdate {
            parent: updated_parent,
            previous_verify_status,
            verify_invalidated,
            landed_children,
            total_children,
            active_children,
        })
    }

    // --- Channels & Messages ---

    /// The id of the `kind = 'build'` channel linked to `build_id` (ADR 028), in either naming
    /// form: `<slug>` for new builds, legacy `build-<slug>` for older ones.
    pub fn channel_for_build(&self, build_id: &str) -> Result<Option<String>> {
        channel_for_build_conn(self.conn(), build_id)
    }

    /// The build's channel id; errors when the build has no linked build channel.
    pub fn build_channel(&self, build: &Build) -> Result<String> {
        self.channel_for_build(&build.id)?
            .with_context(|| format!("build `{}` has no build channel", build.slug))
    }

    /// The build linked to `channel_id` when it is a `kind = 'build'` channel (ADR 028).
    /// Accepts a leading `#`.
    pub fn build_for_channel(&self, channel_id: &str) -> Result<Option<Build>> {
        let cid = normalize_channel_id(channel_id);
        match build_for_channel_conn(self.conn(), &cid)? {
            Some((build_id, _)) => self.get_build_by_slug(&build_id),
            None => Ok(None),
        }
    }

    pub fn get_channel(&self, channel_id: &str) -> Result<Option<Channel>> {
        let cid = normalize_channel_id(channel_id);
        self.conn()
            .query_row(
                "SELECT * FROM channels WHERE id = ?1",
                params![cid],
                row_to_channel,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn ensure_custom_channels(
        &mut self,
        channels: &std::collections::BTreeMap<String, crate::config::ChannelConfig>,
    ) -> Result<()> {
        let enabled: Vec<_> = channels
            .iter()
            .filter(|(_, c)| c.enabled)
            .map(|(name, _)| name)
            .collect();
        if enabled.is_empty()
            || self.conn().query_row(
                "SELECT NOT EXISTS (SELECT 1 FROM json_each(?1) e
             LEFT JOIN channels c ON c.id=e.value WHERE c.kind IS NOT 'custom')",
                [serde_json::to_string(&enabled)?],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Ok(());
        }
        let tx = self.write_tx()?;
        for name in enabled {
            let conflict=tx.prepare("SELECT 1 FROM builds WHERE slug=?1 AND NOT EXISTS(SELECT 1 FROM channels WHERE id=?1)
 UNION ALL SELECT 1 FROM leases WHERE resource='attempt:'||?1 AND expires_at>?2")?.exists(params![name,now_rfc3339()])?;
            if conflict {
                bail!("custom channel [channels.{name}] conflicts with build alias")
            }
            tx.execute("INSERT INTO channels (id, kind, created_at) VALUES (?1, 'custom', ?2) ON CONFLICT(id) DO NOTHING", params![name, now_rfc3339()])?;
            let kind: String =
                tx.query_row("SELECT kind FROM channels WHERE id = ?1", [name], |r| {
                    r.get(0)
                })?;
            if kind == "build" {
                // ADR 028: a new build's channel is named by its slug, so a configured channel
                // can collide with one. Say which build, and how to fix it.
                let owner = match build_for_channel_conn(&tx, name)? {
                    Some((_, slug)) => format!("build `{slug}`'s channel"),
                    None => "a build channel".to_string(),
                };
                anyhow::bail!(
                    "custom channel [channels.{name}] conflicts with {owner} #{name}; rename or remove it in autobuild.toml"
                );
            }
            if kind != "custom" {
                anyhow::bail!("channel {name} already exists with kind {kind}");
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Creates the DM channel with `peer` if it does not exist yet and returns its id
    /// (`dm-<peer>`, ADR 025). Idempotent. Fails loudly when the id is already taken by a
    /// non-DM channel or by a DM with a different peer (an id collision such as a role
    /// `lead-x` versus `lead:x`).
    pub fn ensure_dm_channel(&mut self, peer: &str) -> Result<String> {
        let tx = self.write_tx()?;
        let peer = &super::instances::delivery(&tx, peer)?;
        let peer = peer.as_str();
        if let Some(dm) = tx
            .query_row(
                "SELECT id FROM channels WHERE kind='dm' AND peer_instance_id=?",
                [peer],
                |r| r.get(0),
            )
            .optional()?
        {
            return Ok(dm);
        }
        let id = super::dm_channel_id(peer);
        tx.execute(
            "INSERT INTO channels (id, kind, peer, created_at) VALUES (?1, 'dm', ?2, ?3)
             ON CONFLICT(id) DO NOTHING",
            params![id, peer, now_rfc3339()],
        )?;
        let (kind, stored_peer): (String, Option<String>) = tx.query_row(
            "SELECT kind, peer FROM channels WHERE id = ?1",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if kind != "dm" {
            anyhow::bail!("channel {id} already exists with kind {kind}");
        }
        if stored_peer.as_deref() != Some(peer) {
            anyhow::bail!(
                "channel {id} is already the DM with {}; cannot open a DM with {peer}",
                stored_peer.as_deref().unwrap_or("(no peer)")
            );
        }
        tx.commit()?;
        Ok(id)
    }

    /// The DM channel whose peer is `peer`, if the user has opened one (ADR 025).
    pub fn dm_channel_for_peer(&self, peer: &str) -> Result<Option<Channel>> {
        self.conn()
            .query_row(
                "SELECT * FROM channels WHERE kind = 'dm' AND coalesce(peer_instance_id,peer) = coalesce((SELECT instance_id FROM instance_names WHERE name=?1),?1)",
                params![peer],
                row_to_channel,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Every DM channel with the `created_at` of its latest message, ordered by id.
    pub fn list_dm_channels(&self) -> Result<Vec<(Channel, Option<String>)>> {
        let mut stmt = self.conn().prepare(
            "SELECT c.*, (SELECT MAX(m.created_at) FROM messages m WHERE m.channel_id = c.id)
                 AS last_message_at
             FROM channels c
             WHERE c.kind = 'dm'
             ORDER BY c.id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row_to_channel(row)?, row.get("last_message_at")?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn list_channels(&self) -> Result<Vec<Channel>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT * FROM channels ORDER BY kind DESC, id ASC")?;
        let rows = stmt.query_map([], row_to_channel)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn unread_count_for_channel(&self, actor: &str, channel_id: &str) -> Result<i64> {
        let cid = super::coordination::channel_id(self.conn(), channel_id)?;
        self.conn()
            .query_row(
                "SELECT COUNT(*)
                 FROM messages m
                 LEFT JOIN actor_cursors ac
                     ON coalesce(ac.actor_instance_id,ac.actor) = coalesce((SELECT instance_id FROM instance_names WHERE name=?1),?1) AND ac.channel_id = m.channel_id
                 WHERE m.channel_id = ?2
                   AND m.id > COALESCE(ac.last_read_message_id, 0)
                   AND coalesce(m.author_instance_id,m.author) != coalesce((SELECT instance_id FROM instance_names WHERE name=?1),?1)",
                params![actor, cid],
                |r| r.get(0),
            )
            .map_err(Into::into)
    }

    pub fn list_channel_unreads(&self, actor: &str) -> Result<Vec<ChannelUnread>> {
        let mention_handle = actor.trim().trim_start_matches('@');
        let mut stmt = self.conn().prepare(
            "SELECT
                 c.id AS channel_id,
                 COALESCE(
                     SUM(
                         CASE
                             WHEN m.id IS NOT NULL
                                  AND m.id > COALESCE(ac.last_read_message_id, 0)
                                  AND coalesce(m.author_instance_id,m.author) != coalesce((SELECT instance_id FROM instance_names WHERE name=?1),?1)
                             THEN 1
                             ELSE 0
                         END
                     ),
                     0
                 ) AS unread_count,
                 COALESCE(
                     SUM(
                         CASE
                             WHEN m.id IS NOT NULL
                                  AND m.id > COALESCE(ac.last_read_message_id, 0)
                                  AND coalesce(m.author_instance_id,m.author) != coalesce((SELECT instance_id FROM instance_names WHERE name=?1),?1)
                                  AND EXISTS (
                                      SELECT 1
                                      FROM json_each(m.mentions_json) je
                                      WHERE je.value = ?2
                                  )
                             THEN 1
                             ELSE 0
                         END
                     ),
                     0
                 ) AS mention_count,
                 COALESCE(MAX(m.id), 0) AS latest_message_id
             FROM channels c
             LEFT JOIN actor_cursors ac
                 ON coalesce(ac.actor_instance_id,ac.actor) = coalesce((SELECT instance_id FROM instance_names WHERE name=?1),?1) AND ac.channel_id = c.id
             LEFT JOIN messages m
                 ON m.channel_id = c.id
             GROUP BY c.id, c.kind
             ORDER BY c.kind DESC, c.id ASC",
        )?;
        let rows = stmt.query_map(params![actor, mention_handle], |row| {
            Ok(ChannelUnread {
                channel_id: row.get("channel_id")?,
                unread_count: row.get("unread_count")?,
                mention_count: row.get("mention_count")?,
                latest_message_id: row.get("latest_message_id")?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    fn set_pinned_summary_opt(&mut self, channel_id: &str, summary: Option<&str>) -> Result<()> {
        let cid = super::coordination::channel_id(self.conn(), channel_id)?;
        let tx = self.write_tx()?;
        let changed = tx.execute(
            "UPDATE channels SET pinned_summary = ?2 WHERE id = ?1",
            params![cid, summary],
        )?;
        if changed == 0 {
            bail!("channel not found: #{cid}");
        }
        tx.commit()?;
        Ok(())
    }

    pub fn set_pinned_summary(&mut self, channel_id: &str, summary: &str) -> Result<()> {
        self.set_pinned_summary_opt(channel_id, Some(summary))
    }

    pub fn clear_pinned_summary(&mut self, channel_id: &str) -> Result<()> {
        self.set_pinned_summary_opt(channel_id, None)
    }

    pub fn post_message(
        &mut self,
        channel_id: &str,
        thread_id: Option<i64>,
        author: &str,
        body: &str,
        attachments: &[Attachment],
    ) -> Result<Message> {
        self.post_message_with_options(
            channel_id,
            thread_id,
            author,
            body,
            attachments,
            PostOptions::default(),
        )
    }

    pub fn post_message_with_options(
        &mut self,
        channel_id: &str,
        thread_id: Option<i64>,
        author: &str,
        body: &str,
        attachments: &[Attachment],
        options: PostOptions<'_>,
    ) -> Result<Message> {
        let tx = self.write_tx()?;
        let msg = Self::insert_message_tx(
            &tx,
            channel_id,
            thread_id,
            author,
            body,
            attachments,
            options,
        )?;
        tx.commit()?;
        Ok(msg)
    }

    pub(crate) fn get_channel_tx(tx: &Transaction<'_>, cid: &str) -> Result<Option<Channel>> {
        tx.query_row(
            "SELECT * FROM channels WHERE id = ?1",
            params![cid],
            row_to_channel,
        )
        .optional()
        .map_err(Into::into)
    }

    pub(crate) fn get_message_tx(tx: &Transaction<'_>, id: i64) -> Result<Option<Message>> {
        tx.query_row(
            "SELECT * FROM messages WHERE id = ?1",
            params![id],
            row_to_message,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Inserts a message (mention parsing, author cursor advance, and wake routing) entirely on the
    /// supplied transaction, returning the inserted row read back inside the same transaction.
    pub(crate) fn insert_message_tx(
        tx: &Transaction<'_>,
        channel_id: &str,
        thread_id: Option<i64>,
        author: &str,
        body: &str,
        attachments: &[Attachment],
        options: PostOptions<'_>,
    ) -> Result<Message> {
        let now = now_rfc3339();
        let msg_id = Self::post_message_with_options_tx(
            tx,
            channel_id,
            thread_id,
            author,
            body,
            attachments,
            options,
            &now,
        )?;
        Self::get_message_tx(tx, msg_id)?.context("message missing immediately after insert")
    }

    /// Inserts a message on the supplied transaction with a caller-supplied timestamp, returning
    /// the new message id. All reads go through `tx` (never public `Board` methods).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn post_message_with_options_tx(
        tx: &Transaction<'_>,
        channel_id: &str,
        thread_id: Option<i64>,
        author: &str,
        body: &str,
        attachments: &[Attachment],
        options: PostOptions<'_>,
        now: &str,
    ) -> Result<i64> {
        let cid = super::coordination::channel_id(tx, channel_id)?;
        let channel = Self::get_channel_tx(tx, &cid)?
            .with_context(|| format!("channel not found: #{cid}"))?;
        let job = super::instances::running_job(tx, author, options.author_turn)?;
        let owner = super::instances::lookup(tx, author)?;
        let bound = job
            .as_ref()
            .map(|j| j.instance.as_str())
            .or_else(|| owner.as_ref().map(|i| i.id.as_str()));
        let author_key = bound.unwrap_or(author);
        if let Some(turn) = options.author_turn {
            let live: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM turn_runs t JOIN instances i ON i.id=t.instance_id
                 WHERE t.id=?1 AND t.actor=?2 AND t.ended_at IS NULL
                 AND t.instance_id=?3 AND i.lifecycle='active')",
                params![turn, author, bound],
                |r| r.get(0),
            )?;
            anyhow::ensure!(live, "stale or mismatched managed turn");
            super::assignments::check_home(tx, author_key)?;
        }
        // ADR 025 §4: a DM is one-to-one. Only `user` and the peer may post; refuse anyone
        // else before any row is written, so a refused post leaves no message or event.
        // `system` may also post (ADR 027 §3: chat-agent failure and breaker notices); it wakes
        // nobody, because DM routing wakes only on `user`.
        let dm_peer = if channel.kind == "dm" {
            anyhow::ensure!(channel.archived_at.is_none(), "archived DM is read-only");
            let peer = channel
                .peer
                .clone()
                .with_context(|| format!("DM channel #{cid} has no peer"))?;
            let peer = super::instances::canonical(tx, &peer)?;
            if author != "user" && author != "system" && author_key != peer {
                anyhow::bail!("permission denied: only `user` and `{peer}` may post in #{cid}");
            }
            if author == "user" {
                anyhow::ensure!(!super::assignments::closing(tx, &peer)?, "inactive peer");
            }
            Some(peer)
        } else {
            None
        };
        // ADR 028: a build channel resolves to its build through the stored link, never its name.
        let build_lead: Option<String> = if channel.kind == "build" {
            match channel.build_id.as_deref() {
                Some(build_id) => tx
                    .prepare_cached("SELECT lead_instance_id FROM builds WHERE id = ?1")?
                    .query_row(params![build_id], |r| r.get(0))
                    .optional()?,
                None => None,
            }
        } else {
            None
        };
        let destination: Option<String> = if channel.kind == "repo" {
            let build = options
                .build_id
                .or_else(|| job.as_ref().map(|j| j.build_id.as_str()))
                .or_else(|| owner.as_ref()?.build_id.as_deref());
            if let Some(id) = options.recipient {
                Some(super::instances::canonical(tx, id)?)
            } else if let Some(root) = thread_id {
                tx.query_row(
                    "SELECT destination_instance_id FROM messages WHERE id=? AND channel_id=?
                     AND (SELECT explicit OR intake IS NOT NULL FROM board_routing)",
                    params![root, cid],
                    |r| r.get(0),
                )
                .optional()?
                .flatten()
            } else if let Some(id) = build {
                tx.query_row(
                    "SELECT project_lead_instance_id FROM builds WHERE id=?",
                    [id],
                    |r| r.get(0),
                )?
            } else if matches!(cid.as_str(), "merges" | "escalations")
                && owner.as_ref().is_some_and(|i| i.kind == "director")
            {
                Some(author_key.to_owned())
            } else {
                tx.query_row("SELECT intake FROM board_routing", [], |r| r.get(0))?
            }
        } else {
            None
        };
        let mentions = if options.suppress_mentions {
            Vec::new()
        } else {
            parse_mentions(body)
        };
        let mentions_json = serde_json::to_string(&mentions)?;
        let attachments_json = serde_json::to_string(attachments)?;

        let author_turn = options
            .author_turn
            .or_else(|| job.as_ref()?.turn.as_deref());
        tx.prepare_cached(
            "INSERT INTO messages (channel_id, thread_id, author, body, mentions_json,
             attachments_json, created_at, author_instance_id, author_turn_id,destination_instance_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,?10)",
        )?
        .execute(params![
            cid,
            thread_id,
            author,
            body,
            mentions_json,
            attachments_json,
            now,
            bound,
            author_turn,destination
        ])?;
        let msg_id = tx.last_insert_rowid();

        // Schedule authors never consume an inbox or hold an actor cursor.
        if author != "system" && !author.starts_with("schedule:") {
            Self::advance_cursor_past_own_messages_tx(tx, author_key, &cid)?;
        }

        // Determine wake targets triggered by this message.
        let mut wake_targets: Vec<(String, String)> = Vec::new();

        // ADR 025 §4: in a DM only a `user` post wakes the peer; the peer's own posts and any
        // `@mentions` wake nobody. Mentions are still stored on the message.
        if let Some(peer) = dm_peer {
            if author == "user" {
                wake_targets.push((peer, "user_message".to_string()));
            }
            Self::insert_message_wakes_tx(tx, wake_targets, author_key, &cid, msg_id, now)?;
            return Ok(msg_id);
        }

        for m in &mentions {
            let name = if m == "lead" {
                let Some(lead) = &build_lead else { continue };
                lead.clone()
            } else {
                m.clone()
            };
            if let Some(i) = super::instances::lookup(tx, &name)? {
                if i.kind == "chat"
                    || i.kind == "specialist"
                    || (i.kind == "director"
                        && i.lifecycle != "active"
                        && !tx.query_row("SELECT explicit FROM board_routing", [], |r| {
                            r.get::<_, bool>(0)
                        })?)
                {
                    continue;
                }
                if i.lifecycle == "retired" {
                    if i.kind == "lead" {
                        continue;
                    }
                    anyhow::bail!("retired instance {name}");
                }
                if i.kind == "reactive" && options.enabled_custom_reactive_roles.contains(&i.role) {
                    super::instances::delivery(tx, &name)?;
                }
                if i.kind != "reactive"
                    || (i.lifecycle == "active"
                        && options.enabled_custom_reactive_roles.contains(&i.role))
                {
                    wake_targets.push((i.id, "mention".into()));
                }
            } else if options.enabled_custom_reactive_roles.contains(m) {
                anyhow::bail!("no default instance for {m}");
            } else if let Some((role, _)) = m.split_once(':')
                && (matches!(role, "lead" | "director")
                    || options
                        .enabled_custom_reactive_roles
                        .iter()
                        .any(|r| r == role)
                    || super::instances::lookup(tx, role)?.is_some())
            {
                anyhow::bail!("unknown instance {m}");
            } else if let Some(target) = super::external_mention_target(m) {
                // ADR 019 §1: wake the mentioned external agent (never dispatched; it acks via
                // `ab wait --ack`). Case-insensitive self check: an `AB_ACTOR` author is verbatim.
                if !target.eq_ignore_ascii_case(author)
                    && !wake_targets.iter().any(|(t, _)| *t == target)
                {
                    wake_targets.push((target, "mention".to_string()));
                }
            }
        }

        // Human (`user`) and external agent (`external` / `external:<name>`, ADR 018) posts get
        // their own default wake reasons so coordinators can tell them apart.
        let default_reason = if author == "user" {
            "user_message"
        } else if super::is_external_agent_actor(author) {
            "external_agent_message"
        } else {
            "channel_activity"
        };

        // Default channel routing when not explicitly @mentioned:
        // - Human messages in #general or messages in #merges / #escalations / #intake wake director.
        // - Non-lead messages in a build's channel wake lead:<slug>.
        if channel.kind == "repo"
            && matches!(
                cid.as_str(),
                "general" | "intake" | "merges" | "escalations"
            )
            && let Some(dest) = destination.as_ref()
            && author_key != dest
            && !wake_targets.iter().any(|(t, _)| t == dest)
        {
            let reason = options.director_wake_reason.unwrap_or(default_reason);
            wake_targets.push((dest.clone(), reason.to_string()));
        }

        if channel.kind == "custom"
            && let Some(responder) = options.custom_responder
            && author != responder
            && !super::assignments::closing(tx, responder)?
            && !wake_targets.iter().any(|(t, _)| t == responder)
        {
            wake_targets.push((responder.to_string(), default_reason.to_string()));
        }
        if options.suppress_director_wake {
            wake_targets.retain(|(t, _)| {
                Some(t) != destination.as_ref()
                    && t != "director"
                    && options.custom_responder != Some(t)
            });
        }

        if let Some(lead_actor) = build_lead {
            if author != lead_actor && !wake_targets.iter().any(|(t, _)| t == &lead_actor) {
                wake_targets.push((lead_actor.clone(), default_reason.to_string()));
            }

            let suppress_lead = options.suppress_lead_wake
                || job
                    .as_ref()
                    .is_some_and(|j| j.build_id == channel.build_id.as_deref().unwrap_or_default());
            if suppress_lead {
                wake_targets.retain(|(t, _)| t != &lead_actor);
            }
        }

        Self::insert_message_wakes_tx(tx, wake_targets, author_key, &cid, msg_id, now)?;
        Ok(msg_id)
    }

    /// Enqueues the message-triggered wakes for `msg_id`.
    ///
    /// Suppresses wakes for finished (`merged` or `aborted`) builds so audit posts or later
    /// comments do not enqueue zombie lead wakes. Note: this covers `post_message` routing only;
    /// an already-running specialist finishing after abort may still call `enqueue_wake`
    /// (`specialist_done`), recorded as already done for the exact finished Build.
    fn insert_message_wakes_tx(
        tx: &Transaction<'_>,
        wake_targets: Vec<(String, String)>,
        author: &str,
        cid: &str,
        msg_id: i64,
        now: &str,
    ) -> Result<()> {
        let mut seen = std::collections::HashSet::new();
        for (target, reason) in wake_targets {
            let target = match super::instances::lookup(tx, &target)? {
                Some(i) if i.kind == "lead" && i.lifecycle == "retired" => continue,
                Some(i) => {
                    // A disabled Project Lead still owns its Builds. Dispatch waits
                    // for reactivation, but the post and its wake must commit together.
                    anyhow::ensure!(
                        i.lifecycle == "active"
                            || (i.kind == "director" && i.lifecycle == "disabled"),
                        "inactive target {target}"
                    );
                    i.id
                }
                None if target.contains(':') && !super::is_external_agent_actor(&target) => {
                    bail!("unknown instance {target}")
                }
                None => target,
            };
            if target == author || !seen.insert(target.clone()) {
                continue;
            }
            let reason = if author.starts_with("schedule:") {
                "schedule".to_string()
            } else {
                reason
            };
            tx.prepare_cached(
                "INSERT INTO wakes (target, reason, channel_id, message_id, status, created_at)
                 VALUES (?1, ?2, ?3, ?4, 'pending', ?5)",
            )?
            .execute(params![target, reason, cid, msg_id, now])?;
        }
        Ok(())
    }

    pub fn get_message(&self, id: i64) -> Result<Option<Message>> {
        self.conn()
            .query_row(
                "SELECT * FROM messages WHERE id = ?1",
                params![id],
                row_to_message,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Read one responder page and count only overflow visible to that instance.
    /// Legacy checkouts retain the historical raw-page cursor contract.
    pub fn delivery_page(
        &self,
        actor: &str,
        channel: &str,
        since: i64,
        limit: i64,
    ) -> Result<(Vec<Message>, usize)> {
        let responder = if super::REPO_CHANNELS.contains(&channel)
            && self.conn().query_row(
                "SELECT explicit OR (intake IS NULL AND ?1='intake') FROM board_routing",
                [channel],
                |r| r.get::<_, bool>(0),
            )? {
            self.instance(actor)?
        } else {
            None
        };
        let Some(instance) = responder else {
            let page = self.read_messages(Some(channel), None, Some(since), limit)?;
            let more = self
                .count_messages_since(channel, since)?
                .saturating_sub(page.len());
            return Ok((page, more));
        };
        let mut stmt=self.conn().prepare("SELECT m.*,count(*) OVER() AS total FROM messages m
          WHERE m.channel_id=?1 AND m.id>?2 AND coalesce(m.author_instance_id,m.author)<>?3
          AND (m.destination_instance_id=?3 OR EXISTS(SELECT 1 FROM wakes w WHERE w.message_id=m.id AND w.target_instance_id=?3))
          ORDER BY m.id LIMIT ?4")?;
        let mut total = 0usize;
        let page = stmt
            .query_map(params![channel, since, instance.id, limit], |r| {
                total = r.get("total")?;
                row_to_message(r)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let more = total.saturating_sub(page.len());
        Ok((page, more))
    }

    /// Reads forward from `since_id` (exclusive; `None` = from the start): the *oldest* `limit`
    /// matching messages, ascending. This is cursor pagination; for a bounded display window
    /// (the newest `limit` messages) use [`Self::read_recent_messages`].
    pub fn read_messages(
        &self,
        channel_id: Option<&str>,
        thread_id: Option<i64>,
        since_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<Message>> {
        let mut out = Vec::new();
        let since = since_id.unwrap_or(0);
        match (
            channel_id
                .map(|c| super::coordination::channel_id(self.conn(), c))
                .transpose()?,
            thread_id,
        ) {
            (Some(cid), Some(tid)) => {
                let mut stmt = self.conn().prepare(
                    "SELECT * FROM messages
                     WHERE channel_id = ?1 AND (id = ?2 OR thread_id = ?2) AND id > ?3
                     ORDER BY id ASC LIMIT ?4",
                )?;
                let rows = stmt.query_map(params![cid, tid, since, limit], row_to_message)?;
                for r in rows {
                    out.push(r?);
                }
            }
            (Some(cid), None) => {
                let mut stmt = self.conn().prepare(
                    "SELECT * FROM messages
                     WHERE channel_id = ?1 AND id > ?2
                     ORDER BY id ASC LIMIT ?3",
                )?;
                let rows = stmt.query_map(params![cid, since, limit], row_to_message)?;
                for r in rows {
                    out.push(r?);
                }
            }
            (None, _) => {
                let mut stmt = self
                    .conn()
                    .prepare("SELECT * FROM messages WHERE id > ?1 ORDER BY id ASC LIMIT ?2")?;
                let rows = stmt.query_map(params![since, limit], row_to_message)?;
                for r in rows {
                    out.push(r?);
                }
            }
        }
        Ok(out)
    }

    /// The newest `limit` messages for `(channel, thread)` (all channels when `channel_id` is
    /// `None`), returned in chronological (ascending id) order; older messages beyond `limit` are
    /// dropped. A thread window includes the root (`id = thread_id`) only when it is among the
    /// newest `limit`. `limit <= 0` returns nothing. For forward cursor pagination use
    /// [`Self::read_messages`] with `since_id`.
    pub fn read_recent_messages(
        &self,
        channel_id: Option<&str>,
        thread_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<Message>> {
        // SQLite treats a negative LIMIT as unlimited.
        if limit <= 0 {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        match (
            channel_id
                .map(|c| super::coordination::channel_id(self.conn(), c))
                .transpose()?,
            thread_id,
        ) {
            (Some(cid), Some(tid)) => {
                let mut stmt = self.conn().prepare(
                    "SELECT * FROM messages
                     WHERE channel_id = ?1 AND (id = ?2 OR thread_id = ?2)
                     ORDER BY id DESC LIMIT ?3",
                )?;
                let rows = stmt.query_map(params![cid, tid, limit], row_to_message)?;
                for r in rows {
                    out.push(r?);
                }
            }
            (Some(cid), None) => {
                let mut stmt = self.conn().prepare(
                    "SELECT * FROM messages
                     WHERE channel_id = ?1
                     ORDER BY id DESC LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![cid, limit], row_to_message)?;
                for r in rows {
                    out.push(r?);
                }
            }
            (None, _) => {
                let mut stmt = self
                    .conn()
                    .prepare("SELECT * FROM messages ORDER BY id DESC LIMIT ?1")?;
                let rows = stmt.query_map(params![limit], row_to_message)?;
                for r in rows {
                    out.push(r?);
                }
            }
        }
        out.reverse();
        Ok(out)
    }

    /// Counts a channel's messages strictly after `since_id` (the "N more unread" notice).
    pub fn count_messages_since(&self, channel_id: &str, since_id: i64) -> Result<usize> {
        let cid = super::coordination::channel_id(self.conn(), channel_id)?;
        let n: i64 = self.conn().query_row(
            "SELECT COUNT(*) FROM messages WHERE channel_id = ?1 AND id > ?2",
            params![cid, since_id],
            |r| r.get(0),
        )?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    /// Counts the messages [`Self::read_messages`] would return for `(channel, thread)` after
    /// `since_id`, with no row limit (thread-scoped "N more unread").
    pub fn count_thread_messages_since(
        &self,
        channel_id: &str,
        thread_id: Option<i64>,
        since_id: i64,
    ) -> Result<usize> {
        let Some(tid) = thread_id else {
            return self.count_messages_since(channel_id, since_id);
        };
        let cid = super::coordination::channel_id(self.conn(), channel_id)?;
        let n: i64 = self.conn().query_row(
            "SELECT COUNT(*) FROM messages WHERE channel_id = ?1 AND (id = ?2 OR thread_id = ?2) AND id > ?3",
            params![cid, tid, since_id],
            |r| r.get(0),
        )?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    pub fn latest_message_id(&self, channel_id: &str) -> Result<i64> {
        let cid = super::coordination::channel_id(self.conn(), channel_id)?;
        self.conn()
            .query_row(
                "SELECT COALESCE(MAX(id), 0) FROM messages WHERE channel_id = ?1",
                params![cid],
                |r| r.get(0),
            )
            .map_err(Into::into)
    }

    /// Returns the latest message ID posted by `author` in `channel_id` strictly after `since_id`.
    /// Note: Specialist actor identities are `role:slug`, so overlapping `--force` jobs of the
    /// same role share an author and cannot be attributed to individual jobs by author alone.
    pub fn latest_message_id_by_author_since(
        &self,
        channel_id: &str,
        author: &str,
        since_id: i64,
    ) -> Result<Option<i64>> {
        let cid = super::coordination::channel_id(self.conn(), channel_id)?;
        self.conn()
            .query_row(
                "SELECT MAX(id) FROM messages WHERE channel_id = ?1 AND author = ?2 AND id > ?3",
                params![cid, author, since_id],
                |r| r.get(0),
            )
            .map_err(Into::into)
    }

    pub fn get_cursor(&self, actor: &str, channel_id: &str) -> Result<i64> {
        let cid = super::coordination::channel_id(self.conn(), channel_id)?;
        Ok(self
            .conn()
            .query_row(
                "SELECT last_read_message_id FROM actor_cursors WHERE coalesce(actor_instance_id,actor) = coalesce((SELECT instance_id FROM instance_names WHERE name=?1),?1) AND channel_id = ?2",
                params![actor, cid],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0))
    }

    pub fn set_cursor(&mut self, actor: &str, channel_id: &str, last_id: i64) -> Result<()> {
        let tx = self.write_tx()?;
        Self::set_cursor_tx(&tx, actor, channel_id, last_id)?;
        tx.commit()?;
        Ok(())
    }

    /// Moves `actor`'s read cursor on `channel_id` forward to `last_id`; never backwards, so a
    /// stale snapshot cannot regress a cursor that was advanced concurrently.
    pub(super) fn set_cursor_tx(
        tx: &rusqlite::Transaction<'_>,
        actor: &str,
        channel_id: &str,
        last_id: i64,
    ) -> Result<()> {
        let cid = super::coordination::channel_id(tx, channel_id)?;
        let id = super::instances::lookup(tx, actor)?.map(|i| i.id);
        let key = id.as_deref().unwrap_or(actor);
        tx.execute("INSERT INTO actor_cursors(actor,channel_id,last_read_message_id,actor_instance_id) VALUES(?1,?2,?3,?4)
 ON CONFLICT(actor_instance_id,channel_id) WHERE actor_instance_id IS NOT NULL DO UPDATE SET last_read_message_id=max(last_read_message_id,excluded.last_read_message_id)
 ON CONFLICT(actor,channel_id) WHERE actor_instance_id IS NULL DO UPDATE SET last_read_message_id=max(last_read_message_id,excluded.last_read_message_id)",params![key,cid,last_id,id])?;
        Ok(())
    }

    /// The `ab inbox --ack` / `ab wait --ack` commit: completes `wake_ids` and advances `actor`'s
    /// read cursors (`(channel, last_read_id)`, with [`Self::set_cursor`] semantics) in one
    /// `IMMEDIATE` transaction, so a failure leaves neither half applied.
    pub fn ack_wakes_and_cursors(
        &mut self,
        actor: &str,
        wake_ids: &[i64],
        cursors: &[(String, i64)],
    ) -> Result<()> {
        if wake_ids.is_empty() && cursors.is_empty() {
            return Ok(());
        }
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        let owner = super::instances::canonical(&tx, actor)?;
        for id in wake_ids {
            anyhow::ensure!(
                tx.query_row(
                    "SELECT coalesce(target_instance_id,target)=?1 FROM wakes WHERE id=?2",
                    params![owner, id],
                    |r| r.get::<_, bool>(0)
                )?,
                "wake belongs to another actor"
            );
        }
        // A supervisor may have claimed a wake while the CLI was printing.
        // Only pending rows are still ours to acknowledge.
        for id in wake_ids {
            tx.execute(
                "UPDATE wakes SET status='done',processed_at=?2 WHERE id=?1 AND status='pending'
                 AND NOT EXISTS (SELECT 1 FROM assignments WHERE initial_wake=?1 AND completed_at IS NULL)",
                params![id, now],
            )?;
        }
        for (channel_id, last_id) in cursors {
            Self::set_cursor_tx(&tx, actor, channel_id, *last_id)?;
            Self::advance_cursor_past_own_messages_tx(&tx, actor, channel_id)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn advance_cursor_past_own_messages_tx(
        tx: &rusqlite::Transaction<'_>,
        actor: &str,
        cid: &str,
    ) -> Result<i64> {
        if actor == "system" {
            return Ok(0);
        }
        let actor = super::instances::canonical(tx, actor)?;
        let actor = actor.as_str();
        let cursor: i64 = tx
            .query_row(
                "SELECT last_read_message_id FROM actor_cursors WHERE coalesce(actor_instance_id,actor) = coalesce((SELECT instance_id FROM instance_names WHERE name=?1),?1) AND channel_id = ?2",
                params![actor, cid],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);

        let first_other: Option<i64> = tx.query_row(
            "SELECT MIN(id) FROM messages WHERE channel_id = ?1 AND id > ?2 AND coalesce(author_instance_id,author) != ?3",
            params![cid, cursor, actor],
            |r| r.get(0),
        )?;

        let next_id: Option<i64> = if let Some(bound) = first_other {
            tx.query_row(
                "SELECT MAX(id) FROM messages WHERE channel_id = ?1 AND id > ?2 AND id < ?3 AND coalesce(author_instance_id,author) = ?4",
                params![cid, cursor, bound, actor],
                |r| r.get(0),
            )?
        } else {
            tx.query_row(
                "SELECT MAX(id) FROM messages WHERE channel_id = ?1 AND id > ?2 AND coalesce(author_instance_id,author) = ?3",
                params![cid, cursor, actor],
                |r| r.get(0),
            )?
        };

        let target_id = next_id.unwrap_or(cursor);
        if target_id > cursor {
            Self::set_cursor_tx(tx, actor, cid, target_id)?;
            Ok(target_id)
        } else {
            Ok(cursor)
        }
    }

    pub fn advance_cursor_past_own_messages(
        &mut self,
        actor: &str,
        channel_id: &str,
    ) -> Result<i64> {
        if actor == "system" {
            return Ok(0);
        }
        let cid = super::coordination::channel_id(self.conn(), channel_id)?;
        let tx = self.write_tx()?;
        let advanced = Self::advance_cursor_past_own_messages_tx(&tx, actor, &cid)?;
        tx.commit()?;
        Ok(advanced)
    }

    // --- Verify Receipts ---

    #[allow(clippy::too_many_arguments)]
    pub fn record_verify_receipt(
        &mut self,
        build_id: &str,
        receipt_id: &str,
        commit_sha: &str,
        tree_sha: &str,
        clean: bool,
        passed: bool,
        commands: &[CommandResultRecord],
        log_path: &str,
    ) -> Result<VerifyReceipt> {
        let c = self.single_change(build_id)?;
        self.record_change_receipt(
            &c, receipt_id, commit_sha, tree_sha, clean, passed, commands, log_path, None,
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_change_receipt(
        &mut self,
        c: &super::Change,
        receipt_id: &str,
        commit_sha: &str,
        tree_sha: &str,
        mut clean: bool,
        passed: bool,
        commands: &[CommandResultRecord],
        log_path: &str,
        stable: Option<bool>,
    ) -> Result<VerifyReceipt> {
        let build_id = &c.build_id;
        let tx = self.write_tx()?;
        let promote = if let Some(stable) = stable {
            c.check_live(&tx)?;
            let path = std::path::Path::new(&c.worktree_path);
            let current = stable
                && crate::git::head_sha(path)? == commit_sha
                && crate::git::head_tree_sha(path)? == tree_sha;
            clean &= current && crate::git::is_clean(path)?;
            current
        } else {
            anyhow::ensure!(
                super::require_single_change_tx(&tx, build_id)?.id == c.id,
                "change ownership changed"
            );
            true
        };
        let commands_json = serde_json::to_string(commands)?;
        let now = now_rfc3339();
        let verify_status = if !clean {
            "dirty"
        } else if passed {
            "passed"
        } else {
            "failed"
        };

        tx.execute("INSERT INTO verify_receipts(id,build_id,change_id,repository_id,commit_sha,tree_sha,clean,passed,commands_json,log_path,created_at)
        VALUES(?,?,?,?,?,?,?,?,?,?,?)",params![receipt_id,build_id,c.id,c.repository_id,commit_sha,tree_sha,clean,passed,commands_json,log_path,now])?;
        super::evidence::seal(&tx, "receipt", receipt_id, None)?;
        if promote {
            tx.execute("UPDATE changes SET head_sha=?2,verify_receipt_id=?3,verify_sha=?2,verify_status=?4 WHERE id=?1 AND verify_receipt_id IS ?5",params![c.id,commit_sha,receipt_id,verify_status,c.verify_receipt_id])?;
        }
        tx.execute(
            "UPDATE builds SET updated_at=? WHERE id=?",
            params![now, build_id],
        )?;
        tx.commit()?;
        self.get_receipt(receipt_id)?
            .context("verify receipt missing after insert")
    }

    pub fn get_verify_receipt(&self, id: &str) -> Result<Option<VerifyReceipt>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT * FROM verify_receipts WHERE id=?")?;
        let mut rows = stmt.query([id])?;
        rows.next()?
            .map(|r| {
                super::evidence::check(self.conn(), "receipt", id)?;
                Ok(row_to_receipt(r)?)
            })
            .transpose()
    }

    pub fn get_receipt(&self, id: &str) -> Result<Option<VerifyReceipt>> {
        self.get_verify_receipt(id)
    }

    pub fn list_verify_receipts(&self, build_id: &str, limit: i64) -> Result<Vec<VerifyReceipt>> {
        let limit = limit.max(0);
        let mut stmt = self.conn().prepare(
            "SELECT * FROM verify_receipts
             WHERE build_id = ?1
             ORDER BY created_at DESC, rowid DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![build_id, limit], row_to_receipt)?;
        let mut out = Vec::new();
        for r in rows {
            let receipt = r?;
            super::evidence::check(self.conn(), "receipt", &receipt.id)?;
            out.push(receipt);
        }
        Ok(out)
    }

    pub fn latest_clean_passing_receipt(
        &self,
        build_id: &str,
        commit_sha: &str,
        tree_sha: &str,
    ) -> Result<Option<VerifyReceipt>> {
        self.latest_clean_passing_for(&self.single_change(build_id)?, commit_sha, tree_sha)
    }
    pub fn latest_clean_passing_for(
        &self,
        c: &super::Change,
        commit_sha: &str,
        tree_sha: &str,
    ) -> Result<Option<VerifyReceipt>> {
        let mut stmt=self.conn().prepare("SELECT * FROM verify_receipts WHERE build_id=? AND change_id=? AND repository_id=? AND commit_sha=? AND tree_sha=? AND clean=1 AND passed=1 ORDER BY created_at DESC,rowid DESC LIMIT 1")?;
        let mut rows = stmt.query(params![
            c.build_id,
            c.id,
            c.repository_id,
            commit_sha,
            tree_sha
        ])?;
        rows.next()?
            .map(|row| {
                let receipt = row_to_receipt(row)?;
                super::evidence::check(self.conn(), "receipt", &receipt.id)?;
                Ok(receipt)
            })
            .transpose()
    }

    // --- Wakes & Timers ---

    pub fn enqueue_wake(
        &mut self,
        target: &str,
        reason: &str,
        channel_id: Option<&str>,
        message_id: Option<i64>,
    ) -> Result<Wake> {
        let cid = channel_id
            .map(|c| super::coordination::channel_id(self.conn(), c))
            .transpose()?;
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        let late = reason == "specialist_done"
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM builds b JOIN channels c ON b.id=c.build_id
             WHERE b.lead_instance_id=?1 AND c.id=?2 AND b.status IN ('merged','aborted'))",
                params![target, cid],
                |r| r.get::<_, bool>(0),
            )?;
        let target = if late {
            target.into()
        } else {
            super::instances::delivery(&tx, target)?
        };
        tx.execute(
            "INSERT INTO wakes (target, reason, channel_id, message_id, status, created_at)
             VALUES (?1, ?2, ?3, ?4, ?6, ?5)",
            params![
                target,
                reason,
                cid,
                message_id,
                now,
                if late { "done" } else { "pending" }
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        self.conn()
            .query_row(
                "SELECT * FROM wakes WHERE id = ?1",
                params![id],
                row_to_wake,
            )
            .map_err(Into::into)
    }

    pub fn list_pending_wakes(&self, target: Option<&str>) -> Result<Vec<Wake>> {
        let mut out = Vec::new();
        if let Some(t) = target {
            let mut stmt = self.conn().prepare(
                "SELECT * FROM wakes WHERE status = 'pending' AND coalesce(target_instance_id,target) = coalesce((SELECT instance_id FROM instance_names WHERE name=?1),?1) ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![t], row_to_wake)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = self
                .conn()
                .prepare("SELECT * FROM wakes WHERE status = 'pending' ORDER BY id ASC")?;
            let rows = stmt.query_map([], row_to_wake)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn list_active_wakes(&self, target: &str) -> Result<Vec<Wake>> {
        let mut stmt = self.conn().prepare(
            "SELECT * FROM wakes WHERE status IN ('pending', 'running') AND coalesce(target_instance_id,target) = coalesce((SELECT instance_id FROM instance_names WHERE name=?1),?1) ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![target], row_to_wake)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn claim_wakes_for_target(&mut self, target: &str) -> Result<Vec<Wake>> {
        let tx = self.write_tx()?;
        let mut stmt = tx.prepare(
            "SELECT * FROM wakes WHERE status = 'pending' AND coalesce(target_instance_id,target) = coalesce((SELECT instance_id FROM instance_names WHERE name=?1),?1) ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![target], row_to_wake)?;
        let mut claimed = Vec::new();
        for r in rows {
            claimed.push(r?);
        }
        drop(stmt);
        if !claimed.is_empty() {
            tx.execute(
                "UPDATE wakes SET status = 'running' WHERE status = 'pending' AND coalesce(target_instance_id,target) = coalesce((SELECT instance_id FROM instance_names WHERE name=?1),?1)",
                params![target],
            )?;
        }
        tx.commit()?;
        Ok(claimed)
    }

    pub fn complete_wakes(&mut self, wake_ids: &[i64]) -> Result<()> {
        if wake_ids.is_empty() {
            return Ok(());
        }
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        Self::complete_wakes_tx(&tx, wake_ids, &now)?;
        tx.commit()?;
        Ok(())
    }

    pub fn cross_channel_wake_messages(
        &self,
        wakes: &[Wake],
        actor: &str,
        covered_channels: &[&str],
    ) -> Result<Vec<Message>> {
        let covered: HashSet<String> = covered_channels
            .iter()
            .map(|c| normalize_channel_id(c))
            .collect();
        let mut msg_ids = BTreeSet::new();
        for wake in wakes {
            let Some(mid) = wake.message_id else {
                continue;
            };
            if let Some(cid) = wake.channel_id.as_deref()
                && covered.contains(&normalize_channel_id(cid))
            {
                continue;
            }
            msg_ids.insert(mid);
        }

        let identity = super::instances::canonical(self.conn(), actor)?;
        let mut out = Vec::new();
        for mid in msg_ids {
            if let Some(msg) = self.get_message(mid)?
                && !msg.authored_by(&identity)
                && !covered.contains(&normalize_channel_id(&msg.channel_id))
            {
                out.push(msg);
            }
        }
        Ok(out)
    }

    pub fn set_timer(
        &mut self,
        target: &str,
        channel_id: &str,
        note: &str,
        delay_seconds: i64,
    ) -> Result<Timer> {
        let cid = super::coordination::channel_id(self.conn(), channel_id)?;
        let now = Utc::now();
        let fire_at = (now + ChronoDuration::seconds(delay_seconds)).to_rfc3339();
        let created_at = now.to_rfc3339();
        let tx = self.write_tx()?;
        let target = super::instances::delivery(&tx, target)?;
        let id = Self::set_timer_tx(&tx, &target, &cid, note, &fire_at, &created_at)?;
        tx.commit()?;
        self.conn()
            .query_row(
                "SELECT * FROM timers WHERE id = ?1",
                params![id],
                row_to_timer,
            )
            .map_err(Into::into)
    }

    pub fn cancel_timer(&mut self, id: &str) -> Result<bool> {
        let tx = self.write_tx()?;
        let changed = tx.execute(
            "UPDATE timers SET status = 'cancelled' WHERE id = ?1 AND status = 'pending'",
            params![id],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn list_timers(&self, status_filter: Option<&str>) -> Result<Vec<Timer>> {
        let mut out = Vec::new();
        if let Some(status) = status_filter {
            let mut stmt = self
                .conn()
                .prepare("SELECT * FROM timers WHERE status = ?1 ORDER BY created_at ASC")?;
            let rows = stmt.query_map(params![status], row_to_timer)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = self
                .conn()
                .prepare("SELECT * FROM timers ORDER BY created_at ASC")?;
            let rows = stmt.query_map([], row_to_timer)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Lists timers with their [`TimerKind`]. `status` / `target` `None` mean no filter. Ordered
    /// by `fire_at`, then `created_at`, then `id`.
    pub fn list_timer_entries(
        &self,
        status: Option<&str>,
        target: Option<&str>,
    ) -> Result<Vec<TimerEntry>> {
        let now = now_rfc3339();
        let mut holds=self.conn().prepare("SELECT 1 FROM leases WHERE resource LIKE '%:fallback-hold' AND expires_at>? AND holder='timer:'||?")?;
        let mut stmt = self.conn().prepare(
            "SELECT * FROM timers WHERE (?1 IS NULL OR status = ?1) AND (?2 IS NULL OR coalesce(target_instance_id,target)=coalesce((SELECT instance_id FROM instance_names WHERE name=?2),?2))
             ORDER BY fire_at ASC, created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![status, target], row_to_timer)?;
        let mut out = Vec::new();
        for r in rows {
            let timer = r?;
            let cooldown = timer.note == super::failover::DIRECTOR_COOLDOWN_TIMER_NOTE
                && self
                    .instance(&timer.target)?
                    .is_some_and(|i| i.kind == "director");
            let active = holds.exists(params![now, timer.id])?;
            let kind = timer_kind(&timer, (active || cooldown).then_some(timer.id.as_str()));
            out.push(TimerEntry { timer, kind });
        }
        Ok(out)
    }

    /// User-facing cancel (`ab timer cancel`). In one IMMEDIATE transaction: refuses the timer
    /// that backs the active Director fallback hold (nothing changes), otherwise cancels the timer
    /// if it is still pending.
    pub fn cancel_timer_checked(&mut self, id: &str) -> Result<TimerCancel> {
        self.cancel_timer_for(id, None)
    }

    pub(crate) fn cancel_timer_for(
        &mut self,
        id: &str,
        owner: Option<&str>,
    ) -> Result<TimerCancel> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        if let Some(owner) = owner {
            let foreign = tx
                .prepare(
                    "SELECT 1 FROM timers WHERE id=? AND status='pending'
                 AND coalesce(target_instance_id,target)<>?",
                )?
                .exists(params![id, owner])?;
            anyhow::ensure!(
                !foreign,
                "permission denied: agents may only cancel their own timers"
            );
        }
        if tx.prepare("SELECT 1 FROM leases WHERE resource LIKE '%:fallback-hold' AND expires_at>? AND holder='timer:'||?")?.exists(params![now,id])?{
            return Ok(TimerCancel::FallbackHold);
        }
        let changed = tx.execute(
            "UPDATE timers SET status = 'cancelled' WHERE id = ?1 AND status = 'pending'",
            params![id],
        )?;
        tx.commit()?;
        Ok(if changed > 0 {
            TimerCancel::Cancelled
        } else {
            TimerCancel::NotPending
        })
    }

    pub fn fire_due_timers(&mut self) -> Result<Vec<Timer>> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        let mut stmt = tx.prepare(
            "SELECT * FROM timers WHERE status = 'pending' AND fire_at <= ?1 AND NOT EXISTS (SELECT 1 FROM instances WHERE id=target_instance_id AND lifecycle='retired') ORDER BY fire_at ASC",
        )?;
        let rows = stmt.query_map(params![now], row_to_timer)?;
        let mut due = Vec::new();
        for r in rows {
            due.push(r?);
        }
        drop(stmt);

        for t in &due {
            tx.execute(
                "UPDATE timers SET status = 'fired' WHERE id = ?1",
                params![t.id],
            )?;
            let body = format!("Timer fired ({}): {}", t.id, t.note);
            tx.execute(
                "INSERT INTO messages (channel_id, thread_id, author, body, mentions_json, attachments_json, created_at)
                 VALUES (?1, NULL, 'system', ?2, '[]', '[]', ?3)",
                params![t.channel_id, body, now],
            )?;
            let msg_id = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO wakes (target, reason, channel_id, message_id, status, created_at,target_instance_id) SELECT ?1,'timer',?2,?3,'pending',?4,target_instance_id FROM timers WHERE id=?5",
                params![t.target, t.channel_id, msg_id, now,t.id],
            )?;
        }
        tx.commit()?;
        Ok(due)
    }

    // --- Specialist Jobs & Turn Runs ---

    pub fn enqueue_specialist_job(
        &mut self,
        build_id: &str,
        role: &str,
        thread_id: Option<i64>,
        prompt: &str,
        write_access: bool,
        force: bool,
    ) -> Result<SpecialistJob> {
        self.enqueue_specialist_job_with_lineage(
            build_id,
            role,
            thread_id,
            prompt,
            write_access,
            force,
            None,
            false,
            None,
        )
    }

    pub fn has_running_specialist_job(&self, build_id: &str, role: Option<&str>) -> Result<bool> {
        let found: Option<i64> = if let Some(r) = role {
            self.conn()
                .query_row(
                    "SELECT 1 FROM specialist_jobs WHERE build_id = ?1 AND role = ?2 AND status = 'running' LIMIT 1",
                    params![build_id, r],
                    |row| row.get(0),
                )
                .optional()?
        } else {
            self.conn()
                .query_row(
                    "SELECT 1 FROM specialist_jobs WHERE build_id = ?1 AND status = 'running' LIMIT 1",
                    params![build_id],
                    |row| row.get(0),
                )
                .optional()?
        };
        Ok(found.is_some())
    }

    pub fn get_specialist_job(&self, id: &str) -> Result<Option<SpecialistJob>> {
        self.conn()
            .query_row(
                "SELECT * FROM specialist_jobs WHERE id = ?1",
                params![id],
                row_to_specialist_job,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_specialist_jobs(
        &self,
        build_id: Option<&str>,
        status: Option<&str>,
    ) -> Result<Vec<SpecialistJob>> {
        let mut out = Vec::new();
        match (build_id, status) {
            (Some(bid), Some(st)) => {
                let mut stmt = self.conn().prepare(
                    "SELECT * FROM specialist_jobs WHERE build_id = ?1 AND status = ?2 ORDER BY created_at ASC",
                )?;
                for r in stmt.query_map(params![bid, st], row_to_specialist_job)? {
                    out.push(r?);
                }
            }
            (Some(bid), None) => {
                let mut stmt = self.conn().prepare(
                    "SELECT * FROM specialist_jobs WHERE build_id = ?1 ORDER BY created_at ASC",
                )?;
                for r in stmt.query_map(params![bid], row_to_specialist_job)? {
                    out.push(r?);
                }
            }
            (None, Some(st)) => {
                let mut stmt = self.conn().prepare(
                    "SELECT * FROM specialist_jobs WHERE status = ?1 ORDER BY created_at ASC",
                )?;
                for r in stmt.query_map(params![st], row_to_specialist_job)? {
                    out.push(r?);
                }
            }
            (None, None) => {
                let mut stmt = self
                    .conn()
                    .prepare("SELECT * FROM specialist_jobs ORDER BY created_at ASC")?;
                for r in stmt.query_map([], row_to_specialist_job)? {
                    out.push(r?);
                }
            }
        }
        Ok(out)
    }

    pub fn mark_specialist_running(&mut self, job_id: &str) -> Result<bool> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        let changed = tx.execute(
            "UPDATE specialist_jobs SET status = 'running', started_at = ?2 WHERE id = ?1 AND status = 'queued'",
            params![job_id, now],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn finish_specialist_job(
        &mut self,
        job_id: &str,
        succeeded: bool,
        exit_code: Option<i32>,
        transcript_path: Option<&str>,
        result_summary: Option<&str>,
    ) -> Result<()> {
        let now = now_rfc3339();
        let status = if succeeded { "completed" } else { "failed" };
        let tx = self.write_tx()?;
        tx.execute(
            "UPDATE specialist_jobs
             SET status = ?2, exit_code = ?3, transcript_path = ?4, result_summary = ?5, ended_at = ?6
             WHERE id = ?1",
            params![job_id, status, exit_code, transcript_path, result_summary, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn start_turn_run(
        &mut self,
        turn_id: Option<&str>,
        actor: &str,
        build_id: Option<&str>,
        runner: &str,
        model: Option<&str>,
        transcript_path: Option<&str>,
    ) -> Result<TurnRun> {
        let id = turn_id.map(str::to_string).unwrap_or_else(new_turn_id);
        let tpath = transcript_path
            .map(str::to_string)
            .unwrap_or_else(|| turn_transcript_rel_path(&id));
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        Self::insert_turn_run_tx(
            &tx, &id, actor, build_id, runner, model, &now, &tpath, None, None, None,
        )?;
        tx.commit()?;
        self.get_turn_run(&id)?
            .context("turn_run missing immediately after insert")
    }

    pub fn finish_turn_run(
        &mut self,
        run_id: &str,
        exit_code: Option<i32>,
        duration_ms: i64,
        transcript_path: Option<&str>,
        usage: Option<&TurnUsage>,
    ) -> Result<()> {
        let now = now_rfc3339();
        let (input_tokens, output_tokens, cached_tokens, total_tokens) = usage
            .map(|u| {
                (
                    u.input_tokens,
                    u.output_tokens,
                    u.cached_tokens,
                    u.total_tokens,
                )
            })
            .unwrap_or((None, None, None, None));
        let tx = self.write_tx()?;
        tx.execute(
            "UPDATE turn_runs
             SET ended_at = ?2,
                 exit_code = ?3,
                 duration_ms = ?4,
                 transcript_path = COALESCE(?5, transcript_path),
                 input_tokens = ?6,
                 output_tokens = ?7,
                 cached_tokens = ?8,
                 total_tokens = ?9
             WHERE id = ?1",
            params![
                run_id,
                now,
                exit_code,
                duration_ms,
                transcript_path,
                input_tokens,
                output_tokens,
                cached_tokens,
                total_tokens
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_turn_run(&self, id: &str) -> Result<Option<TurnRun>> {
        self.conn()
            .query_row(
                "SELECT * FROM turn_runs WHERE id = ?1",
                params![id],
                row_to_turn_run,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_turn_runs(&self, build_id: Option<&str>, limit: i64) -> Result<Vec<TurnRun>> {
        let limit = limit.max(0);
        let mut out = Vec::new();
        if let Some(bid) = build_id {
            let mut stmt = self.conn().prepare(
                "SELECT * FROM turn_runs
                 WHERE build_id = ?1
                 ORDER BY started_at DESC, rowid DESC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![bid, limit], row_to_turn_run)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = self.conn().prepare(
                "SELECT * FROM turn_runs
                 ORDER BY started_at DESC, rowid DESC
                 LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit], row_to_turn_run)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn list_active_turn_runs(&self) -> Result<Vec<TurnRun>> {
        let mut stmt = self.conn().prepare(
            "SELECT * FROM turn_runs
             WHERE ended_at IS NULL
             ORDER BY started_at ASC, rowid ASC",
        )?;
        let rows = stmt.query_map([], row_to_turn_run)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Non-build turns for the Agents pane (ADR 029), oldest first, each with the channels of
    /// the wakes it claimed. Bounded: the newest `limit` turns started at or after `since`,
    /// plus every still-running turn (bounded by worker slots) so a long turn that started
    /// earlier still shows.
    pub fn list_channel_turns(&self, since: &str, limit: i64) -> Result<Vec<ChannelTurn>> {
        let limit = limit.max(0);
        let mut stmt = self.conn().prepare(
            "WITH t AS (
                 SELECT * FROM (SELECT * FROM turn_runs
                                WHERE build_id IS NULL AND started_at >= ?1
                                ORDER BY started_at DESC
                                LIMIT ?2)
                 UNION
                 SELECT * FROM turn_runs WHERE build_id IS NULL AND ended_at IS NULL
             )
             SELECT t.*, w.channel_id AS claimed_channel_id
             FROM t
             LEFT JOIN wakes w
                    ON w.claimed_by_turn_id = t.id
                   AND w.claimed_by_turn_id IS NOT NULL
                   AND w.channel_id IS NOT NULL
             ORDER BY t.started_at ASC, t.id ASC",
        )?;
        let rows = stmt.query_map(params![since, limit], |row| {
            let turn = row_to_turn_run(row)?;
            let channel: Option<String> = row.get("claimed_channel_id")?;
            Ok((turn, channel))
        })?;
        let mut out: Vec<ChannelTurn> = Vec::new();
        for r in rows {
            let (turn, channel) = r?;
            let entry = match out.last_mut() {
                Some(last) if last.turn.id == turn.id => last,
                _ => {
                    out.push(ChannelTurn {
                        turn,
                        claimed_channels: Vec::new(),
                    });
                    out.last_mut().expect("just pushed")
                }
            };
            if let Some(channel) = channel {
                entry.claimed_channels.push(channel);
            }
        }
        for entry in &mut out {
            entry.claimed_channels.sort();
            entry.claimed_channels.dedup();
        }
        Ok(out)
    }

    /// Non-build channels with a pending non-Lead, non-external wake (the Agents pane's
    /// `QUEUED` status, ADR 029). Bounded by the pending queue.
    pub fn list_queued_channels(&self) -> Result<std::collections::BTreeSet<String>> {
        let mut stmt = self.conn().prepare(
            "SELECT DISTINCT w.channel_id
             FROM wakes w JOIN channels c ON c.id = w.channel_id
             WHERE w.status = 'pending'
               AND w.target NOT LIKE 'lead:%'
               AND w.target != 'external'
               AND w.target NOT LIKE 'external:%'
               AND c.kind != 'build'",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = std::collections::BTreeSet::new();
        for r in rows {
            out.insert(r?);
        }
        Ok(out)
    }

    pub fn list_running_turns(&self) -> Result<Vec<TurnRun>> {
        self.list_active_turn_runs()
    }

    pub fn list_build_telemetry(&self) -> Result<BTreeMap<String, BuildTelemetry>> {
        let mut stmt = self.conn().prepare(
            "SELECT
                 build_id,
                 COUNT(*) AS turn_count,
                 COALESCE(SUM(duration_ms), 0) AS total_duration_ms,
                 SUM(input_tokens) AS input_tokens,
                 SUM(output_tokens) AS output_tokens,
                 SUM(cached_tokens) AS cached_tokens,
                 SUM(total_tokens) AS total_tokens
             FROM turn_runs
             WHERE build_id IS NOT NULL
             GROUP BY build_id",
        )?;
        let rows = stmt.query_map([], |row| {
            let build_id: String = row.get(0)?;
            let telemetry = BuildTelemetry {
                turn_count: row.get(1)?,
                total_duration_ms: row.get(2)?,
                input_tokens: row.get(3)?,
                output_tokens: row.get(4)?,
                cached_tokens: row.get(5)?,
                total_tokens: row.get(6)?,
            };
            Ok((build_id, telemetry))
        })?;
        let mut out = BTreeMap::new();
        for r in rows {
            let (build_id, telemetry) = r?;
            out.insert(build_id, telemetry);
        }
        Ok(out)
    }

    pub fn get_turn_runs_by_ids(&self, ids: &[String]) -> Result<Vec<TurnRun>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(ids.len());
        // Chunk parameters to remain comfortably below SQLite's bind-variable limit.
        for chunk in ids.chunks(500) {
            let placeholders = (1..=chunk.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT * FROM turn_runs WHERE id IN ({placeholders}) ORDER BY started_at ASC, rowid ASC"
            );
            let mut stmt = self.conn().prepare(&sql)?;
            let params_iter = rusqlite::params_from_iter(chunk.iter());
            let rows = stmt.query_map(params_iter, row_to_turn_run)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Computes per-table 128-bit FNV-1a digests over retained Board rows in
    /// deterministic primary-key order for UI change detection (TUI polling).
    pub fn change_snapshot(&self, actor: &str) -> Result<BoardChangeSnapshot> {
        let (latest_message_id, message_count): (i64, i64) = self.conn().query_row(
            "SELECT COALESCE(MAX(id), 0), COUNT(*) FROM messages",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;

        let mut builds_h = Fnv1a128::new();
        for sql in [
            "SELECT * FROM builds ORDER BY id",
            "SELECT * FROM changes ORDER BY id",
            "SELECT * FROM instances ORDER BY rowid",
            "SELECT * FROM instance_names ORDER BY rowid",
            "SELECT * FROM instance_home_pins ORDER BY rowid",
            "SELECT * FROM assignments ORDER BY rowid",
            "SELECT * FROM build_terminals ORDER BY rowid",
            "SELECT * FROM terminal_cleanup ORDER BY rowid",
            "SELECT * FROM role_circuit_breakers ORDER BY rowid",
            "SELECT * FROM verify_receipts ORDER BY rowid",
            "SELECT kind,subject,version,tree_sha,hex(tag) FROM evidence ORDER BY rowid",
            "SELECT id,instance_id,change_id,status,result_summary FROM specialist_jobs ORDER BY rowid",
            "SELECT id,instance_id,reconcile_hold,outcome FROM turn_runs ORDER BY rowid",
            "SELECT * FROM build_finalizations ORDER BY rowid",
        ] {
            let mut stmt = self.conn().prepare(sql)?;
            let columns = stmt.column_count();
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                for i in 0..columns {
                    use rusqlite::types::ValueRef;
                    match row.get_ref(i)? {
                        ValueRef::Integer(n) => builds_h.hash_i64(n),
                        ValueRef::Null => builds_h.hash_opt_str(None),
                        v => builds_h.hash_opt_str(Some(v.as_str()?)),
                    }
                }
            }
        }

        let mut tickets_h = Fnv1a128::new();
        {
            let mut stmt = self.conn().prepare(
                "SELECT id, title, body, status, target_branch,
                        labels_json, priority, assignees_json, blocked_by_json,
                        blockers_resolved, unresolved_blockers_json,
                        kind, parent_id, external_url, source,
                        created_at, updated_at,source_id,canonical_id
                 FROM tickets
                 ORDER BY id ASC",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                tickets_h.hash_str(&row.get::<_, String>(0)?);
                tickets_h.hash_str(&row.get::<_, String>(1)?);
                tickets_h.hash_str(&row.get::<_, String>(2)?);
                tickets_h.hash_str(&row.get::<_, String>(3)?);
                tickets_h.hash_str(&row.get::<_, String>(4)?);
                tickets_h.hash_str(&row.get::<_, String>(5)?);
                tickets_h.hash_str(&row.get::<_, String>(6)?);
                tickets_h.hash_str(&row.get::<_, String>(7)?);
                tickets_h.hash_str(&row.get::<_, String>(8)?);
                tickets_h.hash_i64(row.get(9)?);
                tickets_h.hash_str(&row.get::<_, String>(10)?);
                tickets_h.hash_str(&row.get::<_, String>(11)?);
                tickets_h.hash_opt_str(row.get::<_, Option<String>>(12)?.as_deref());
                tickets_h.hash_opt_str(row.get::<_, Option<String>>(13)?.as_deref());
                tickets_h.hash_str(&row.get::<_, String>(14)?);
                tickets_h.hash_str(&row.get::<_, String>(15)?);
                tickets_h.hash_str(&row.get::<_, String>(16)?);
                for col in [17, 18] {
                    tickets_h.hash_opt_str(row.get::<_, Option<String>>(col)?.as_deref());
                }
            }
        }

        let mut channels_h = Fnv1a128::new();
        {
            let mut stmt = self.conn().prepare(
                "SELECT id, kind, build_id, pinned_summary, created_at, peer, archived_at
                 FROM channels
                 ORDER BY id ASC",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                channels_h.hash_str(&row.get::<_, String>(0)?);
                channels_h.hash_str(&row.get::<_, String>(1)?);
                channels_h.hash_opt_str(row.get::<_, Option<String>>(2)?.as_deref());
                channels_h.hash_opt_str(row.get::<_, Option<String>>(3)?.as_deref());
                channels_h.hash_str(&row.get::<_, String>(4)?);
                channels_h.hash_opt_str(row.get::<_, Option<String>>(5)?.as_deref());
                channels_h.hash_opt_str(row.get::<_, Option<String>>(6)?.as_deref());
            }
        }

        let mut wakes_h = Fnv1a128::new();
        {
            let (total_wakes, max_wake_id, max_processed_at): (i64, i64, Option<String>) =
                self.conn().query_row(
                    "SELECT COUNT(*), COALESCE(MAX(id), 0), MAX(processed_at) FROM wakes",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?;
            wakes_h.hash_i64(total_wakes);
            wakes_h.hash_i64(max_wake_id);
            wakes_h.hash_opt_str(max_processed_at.as_deref());

            let mut stmt = self.conn().prepare(
                "SELECT id, target, reason, channel_id, message_id, status, created_at, processed_at
                 FROM wakes
                 WHERE status != 'done'
                 ORDER BY id ASC",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                wakes_h.hash_i64(row.get(0)?);
                wakes_h.hash_str(&row.get::<_, String>(1)?);
                wakes_h.hash_str(&row.get::<_, String>(2)?);
                wakes_h.hash_opt_str(row.get::<_, Option<String>>(3)?.as_deref());
                wakes_h.hash_opt_i64(row.get(4)?);
                wakes_h.hash_str(&row.get::<_, String>(5)?);
                wakes_h.hash_str(&row.get::<_, String>(6)?);
                wakes_h.hash_opt_str(row.get::<_, Option<String>>(7)?.as_deref());
            }
        }

        let mut jobs_h = Fnv1a128::new();
        {
            let mut stmt = self.conn().prepare(
                "SELECT id, build_id, role, thread_id, write_access, status, exit_code,
                        transcript_path, result_summary, created_at, started_at, ended_at
                 FROM specialist_jobs
                 ORDER BY id ASC",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                jobs_h.hash_str(&row.get::<_, String>(0)?);
                jobs_h.hash_str(&row.get::<_, String>(1)?);
                jobs_h.hash_str(&row.get::<_, String>(2)?);
                jobs_h.hash_opt_i64(row.get(3)?);
                jobs_h.hash_i64(row.get(4)?);
                jobs_h.hash_str(&row.get::<_, String>(5)?);
                jobs_h.hash_opt_i64(row.get::<_, Option<i32>>(6)?.map(i64::from));
                jobs_h.hash_opt_str(row.get::<_, Option<String>>(7)?.as_deref());
                jobs_h.hash_opt_str(row.get::<_, Option<String>>(8)?.as_deref());
                jobs_h.hash_str(&row.get::<_, String>(9)?);
                jobs_h.hash_opt_str(row.get::<_, Option<String>>(10)?.as_deref());
                jobs_h.hash_opt_str(row.get::<_, Option<String>>(11)?.as_deref());
            }
        }

        let mut receipts_h = Fnv1a128::new();
        {
            let mut stmt = self.conn().prepare(
                "SELECT id, build_id, commit_sha, tree_sha, clean, passed, commands_json, log_path, created_at
                 FROM verify_receipts
                 ORDER BY id ASC",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                receipts_h.hash_str(&row.get::<_, String>(0)?);
                receipts_h.hash_str(&row.get::<_, String>(1)?);
                receipts_h.hash_str(&row.get::<_, String>(2)?);
                receipts_h.hash_str(&row.get::<_, String>(3)?);
                receipts_h.hash_i64(row.get(4)?);
                receipts_h.hash_i64(row.get(5)?);
                receipts_h.hash_str(&row.get::<_, String>(6)?);
                receipts_h.hash_str(&row.get::<_, String>(7)?);
                receipts_h.hash_str(&row.get::<_, String>(8)?);
            }
        }

        let mut turns_h = Fnv1a128::new();
        {
            let mut stmt = self.conn().prepare(
                "SELECT id, actor, build_id, runner, model, started_at, ended_at,
                        exit_code, duration_ms, transcript_path,
                        input_tokens, output_tokens, cached_tokens, total_tokens
                 FROM turn_runs
                 ORDER BY id ASC",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                turns_h.hash_str(&row.get::<_, String>(0)?);
                turns_h.hash_str(&row.get::<_, String>(1)?);
                turns_h.hash_opt_str(row.get::<_, Option<String>>(2)?.as_deref());
                turns_h.hash_str(&row.get::<_, String>(3)?);
                turns_h.hash_opt_str(row.get::<_, Option<String>>(4)?.as_deref());
                turns_h.hash_str(&row.get::<_, String>(5)?);
                turns_h.hash_opt_str(row.get::<_, Option<String>>(6)?.as_deref());
                turns_h.hash_opt_i64(row.get::<_, Option<i32>>(7)?.map(i64::from));
                turns_h.hash_opt_i64(row.get(8)?);
                turns_h.hash_opt_str(row.get::<_, Option<String>>(9)?.as_deref());
                turns_h.hash_opt_i64(row.get(10)?);
                turns_h.hash_opt_i64(row.get(11)?);
                turns_h.hash_opt_i64(row.get(12)?);
                turns_h.hash_opt_i64(row.get(13)?);
            }
        }

        let mut cursors_h = Fnv1a128::new();
        {
            let mut stmt = self.conn().prepare(
                "SELECT channel_id, last_read_message_id
                 FROM actor_cursors
                 WHERE coalesce(actor_instance_id,actor)=coalesce((SELECT instance_id FROM instance_names WHERE name=?1),?1)
                 ORDER BY channel_id ASC",
            )?;
            let mut rows = stmt.query(params![actor])?;
            while let Some(row) = rows.next()? {
                cursors_h.hash_str(&row.get::<_, String>(0)?);
                cursors_h.hash_i64(row.get(1)?);
            }
        }

        let mut overrides_h = Fnv1a128::new();
        {
            let mut stmt = self.conn().prepare(
                "SELECT scope, runner, model, args_json, expires_at, set_by, reason, created_at,
                        source_turn_id, activated_at, pending_ttl_seconds
                 FROM runner_overrides
                 ORDER BY scope ASC",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                overrides_h.hash_str(&row.get::<_, String>(0)?);
                overrides_h.hash_str(&row.get::<_, String>(1)?);
                overrides_h.hash_opt_str(row.get::<_, Option<String>>(2)?.as_deref());
                overrides_h.hash_opt_str(row.get::<_, Option<String>>(3)?.as_deref());
                overrides_h.hash_opt_str(row.get::<_, Option<String>>(4)?.as_deref());
                overrides_h.hash_str(&row.get::<_, String>(5)?);
                overrides_h.hash_str(&row.get::<_, String>(6)?);
                overrides_h.hash_str(&row.get::<_, String>(7)?);
                overrides_h.hash_opt_str(row.get::<_, Option<String>>(8)?.as_deref());
                overrides_h.hash_opt_str(row.get::<_, Option<String>>(9)?.as_deref());
                overrides_h.hash_opt_i64(row.get(10)?);
            }
            // ADR 009 amendment: per-build rows also drive the TUI overrides line.
            let mut stmt = self.conn().prepare(
                "SELECT build_id, scope, runner, model, args_json, expires_at, set_by, reason,
                        created_at
                 FROM build_runner_overrides
                 ORDER BY build_id ASC, scope ASC",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                overrides_h.hash_str(&row.get::<_, String>(0)?);
                overrides_h.hash_str(&row.get::<_, String>(1)?);
                overrides_h.hash_opt_str(row.get::<_, Option<String>>(2)?.as_deref());
                overrides_h.hash_opt_str(row.get::<_, Option<String>>(3)?.as_deref());
                overrides_h.hash_opt_str(row.get::<_, Option<String>>(4)?.as_deref());
                overrides_h.hash_opt_str(row.get::<_, Option<String>>(5)?.as_deref());
                overrides_h.hash_str(&row.get::<_, String>(6)?);
                overrides_h.hash_str(&row.get::<_, String>(7)?);
                overrides_h.hash_str(&row.get::<_, String>(8)?);
            }
            let hold: Option<(String, String)> = self
                .conn()
                .query_row(
                    "SELECT holder, expires_at FROM leases WHERE resource = ?1",
                    params![crate::runner_overrides::DIRECTOR_FALLBACK_HOLD_LEASE],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            overrides_h.hash_opt_str(hold.as_ref().map(|h| h.0.as_str()));
            overrides_h.hash_opt_str(hold.as_ref().map(|h| h.1.as_str()));
        }

        Ok(BoardChangeSnapshot {
            overrides_digest: overrides_h.finish(),
            settings_digest: super::settings::settings_digest(self.conn())?,
            latest_message_id,
            message_count,
            builds_digest: builds_h.finish(),
            tickets_digest: tickets_h.finish(),
            channels_digest: channels_h.finish(),
            wakes_digest: wakes_h.finish(),
            jobs_digest: jobs_h.finish(),
            receipts_digest: receipts_h.finish(),
            turns_digest: turns_h.finish(),
            user_cursors_digest: cursors_h.finish(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};
    use std::thread;

    use tempfile::TempDir;

    use super::*;

    fn temp_board() -> (TempDir, Board) {
        let dir = TempDir::new().expect("tempdir");
        let db = dir.path().join("board.db");
        let board = Board::open_and_init(&db).expect("open_and_init");
        (dir, board)
    }

    fn search_ids(board: &Board, query: &str, status: Option<&str>, limit: usize) -> Vec<String> {
        board
            .search_tickets(query, status, limit)
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect()
    }

    #[test]
    fn search_tickets_matches_fields_terms_status_limit_and_order() {
        let (_dir, mut board) = temp_board();
        let labelled = |labels: &[&str]| CreateTicketOptions {
            labels: labels.iter().map(ToString::to_string).collect(),
            ..CreateTicketOptions::default()
        };
        let t1 = board
            .create_ticket("Login Crash", "app dies on submit", "triage", "main")
            .unwrap();
        let t2 = board
            .create_ticket_with_options(
                "Unrelated",
                "nothing here",
                "ready",
                "main",
                &labelled(&["Needs-Design", "a,b"]),
            )
            .unwrap();
        let t3 = board
            .create_ticket("Fix 100% CPU", "busy_loop in login handler", "done", "main")
            .unwrap();
        let t4 = board
            .create_ticket("Plain", "100 percent; busyXloop", "triage", "main")
            .unwrap();
        // Deterministic recency: t1 oldest … t4 newest, then touch t1.
        for (id, at) in [
            (&t1.id, "2026-01-04T00:00:00Z"),
            (&t2.id, "2026-01-02T00:00:00Z"),
            (&t3.id, "2026-01-03T00:00:00Z"),
            (&t4.id, "2026-01-01T00:00:00Z"),
        ] {
            board
                .conn()
                .execute(
                    "UPDATE tickets SET updated_at = ?2 WHERE id = ?1",
                    params![id, at],
                )
                .unwrap();
        }

        // Each field, case-insensitively.
        assert_eq!(
            search_ids(&board, "login crash", None, 30),
            vec![t1.id.clone()]
        );
        assert_eq!(search_ids(&board, "SUBMIT", None, 30), vec![t1.id.clone()]);
        assert_eq!(
            search_ids(&board, "needs-design", None, 30),
            vec![t2.id.clone()]
        );
        assert_eq!(search_ids(&board, &t3.id, None, 30), vec![t3.id.clone()]);
        // Done tickets are included; most recently updated first.
        assert_eq!(
            search_ids(&board, "login", None, 30),
            vec![t1.id.clone(), t3.id.clone()]
        );
        // Terms are ANDed across fields.
        assert_eq!(
            search_ids(&board, "cpu handler", None, 30),
            vec![t3.id.clone()]
        );
        assert!(search_ids(&board, "cpu design", None, 30).is_empty());
        // `%`, `_` and `\` are literal.
        assert_eq!(search_ids(&board, "100%", None, 30), vec![t3.id.clone()]);
        assert_eq!(
            search_ids(&board, "busy_loop", None, 30),
            vec![t3.id.clone()]
        );
        assert!(search_ids(&board, "\\", None, 30).is_empty());
        // Labels match per label, never JSON punctuation.
        assert!(search_ids(&board, "\",\"", None, 30).is_empty());
        assert_eq!(search_ids(&board, "a,b", None, 30), vec![t2.id.clone()]);
        // Status filter and limit.
        assert_eq!(
            search_ids(&board, "login", Some("done"), 30),
            vec![t3.id.clone()]
        );
        assert!(search_ids(&board, "login", Some("ready"), 30).is_empty());
        assert_eq!(
            search_ids(&board, "e", None, 2),
            vec![t1.id.clone(), t3.id.clone()]
        );
        // Empty queries are refused.
        for q in ["", "   "] {
            let err = board.search_tickets(q, None, 30).unwrap_err();
            assert!(err.to_string().contains("must not be empty"), "{err}");
        }
    }

    #[test]
    fn duplicate_spawn_guard_enforces_active_per_build_role_and_force_override() {
        let (_dir, mut board) = temp_board();
        let b1 = board
            .create_build("alpha", None, "main-v2", "ab/alpha", "/tmp/alpha", None, 10)
            .unwrap();
        let b2 = board
            .create_build("beta", None, "main-v2", "ab/beta", "/tmp/beta", None, 10)
            .unwrap();

        let job1 = board
            .enqueue_specialist_job(&b1.id, "coder", None, "implement", true, false)
            .unwrap();
        assert_eq!(job1.status, "queued");

        // Duplicate while queued must fail naming the existing job ID and status.
        let err = board
            .enqueue_specialist_job(&b1.id, "coder", None, "implement again", true, false)
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(&job1.id), "unexpected error: {msg}");
        assert!(msg.contains("queued"), "unexpected error: {msg}");
        assert!(msg.contains("--force"), "unexpected error: {msg}");

        // Different role on the same build is allowed.
        let rev = board
            .enqueue_specialist_job(&b1.id, "code-reviewer", None, "review", false, false)
            .unwrap();
        assert_eq!(rev.status, "queued");

        // Same role on a different build is allowed.
        let other = board
            .enqueue_specialist_job(&b2.id, "coder", None, "implement beta", true, false)
            .unwrap();
        assert_eq!(other.status, "queued");

        // Duplicate while running must fail naming the existing job ID and `running`.
        assert!(board.mark_specialist_running(&job1.id).unwrap());
        assert!(
            board
                .has_running_specialist_job(&b1.id, Some("coder"))
                .unwrap()
        );
        assert!(board.has_running_specialist_job(&b1.id, None).unwrap());
        assert!(
            !board
                .has_running_specialist_job(&b1.id, Some("tester"))
                .unwrap()
        );

        let err_running = board
            .enqueue_specialist_job(&b1.id, "coder", None, "dup while running", true, false)
            .unwrap_err();
        let msg_running = err_running.to_string();
        assert!(
            msg_running.contains(&job1.id),
            "unexpected error: {msg_running}"
        );
        assert!(
            msg_running.contains("running"),
            "unexpected error: {msg_running}"
        );

        // Explicit --force override succeeds while active job exists.
        let forced = board
            .enqueue_specialist_job(&b1.id, "coder", None, "forced override", true, true)
            .unwrap();
        assert_ne!(forced.id, job1.id);
        assert_eq!(forced.status, "queued");

        // Once active jobs finish, normal spawning succeeds again without --force.
        board
            .finish_specialist_job(&job1.id, true, Some(0), None, None)
            .unwrap();
        board
            .finish_specialist_job(&forced.id, false, Some(1), None, None)
            .unwrap();
        assert!(
            !board
                .has_running_specialist_job(&b1.id, Some("coder"))
                .unwrap()
        );

        let next_round = board
            .enqueue_specialist_job(&b1.id, "coder", None, "round 2", true, false)
            .unwrap();
        assert_eq!(next_round.status, "queued");
    }

    #[test]
    fn concurrent_two_connection_enqueue_allows_only_one_without_force() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("board.db");
        let mut init_board = Board::open_and_init(&db_path).unwrap();
        let build = init_board
            .create_build("race", None, "main-v2", "ab/race", "/tmp/race", None, 10)
            .unwrap();
        drop(init_board);

        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for idx in 0..2 {
            let db_clone = db_path.clone();
            let build_id = build.id.clone();
            let b = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                let mut conn = Board::open_and_init(&db_clone).unwrap();
                b.wait();
                conn.enqueue_specialist_job(
                    &build_id,
                    "coder",
                    None,
                    &format!("worker-{idx}"),
                    true,
                    false,
                )
            }));
        }

        let results: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().expect("thread join"))
            .collect();
        let successes = results.iter().filter(|r| r.is_ok()).count();
        let failures: Vec<_> = results.iter().filter_map(|r| r.as_ref().err()).collect();

        assert_eq!(successes, 1, "expected exactly one winning enqueue");
        assert_eq!(failures.len(), 1, "expected exactly one rejected enqueue");
        assert!(
            failures[0]
                .to_string()
                .contains("refusing to queue duplicate specialist"),
            "unexpected error: {}",
            failures[0]
        );

        let verify_board = Board::open_and_init(&db_path).unwrap();
        let jobs = verify_board
            .list_specialist_jobs(Some(&build.id), None)
            .unwrap();
        assert_eq!(jobs.len(), 1);
    }

    #[test]
    fn wake_suppression_rules_for_running_specialist_user_director_and_repo_mentions() {
        let (_dir, mut board) = temp_board();
        let build = board
            .create_build("demo", None, "main-v2", "ab/demo", "/tmp/demo", None, 10)
            .unwrap();
        let job = board
            .enqueue_specialist_job(&build.id, "coder", None, "work", true, false)
            .unwrap();
        assert!(board.mark_specialist_running(&job.id).unwrap());

        // Plain post by running coder -> suppressed.
        board
            .post_message("demo", None, "coder:demo", "progress update", &[])
            .unwrap();
        assert!(
            board
                .list_pending_wakes(Some("lead:demo"))
                .unwrap()
                .is_empty()
        );

        // Explicit @lead / @lead:demo mentions by running coder -> suppressed.
        board
            .post_message(
                "demo",
                None,
                "coder:demo",
                "@lead @lead:demo finished coding",
                &[],
            )
            .unwrap();
        assert!(
            board
                .list_pending_wakes(Some("lead:demo"))
                .unwrap()
                .is_empty()
        );

        // Escalation to @director while running -> wakes director, NOT lead:demo.
        board
            .post_message(
                "demo",
                None,
                "coder:demo",
                "@director @lead need decision",
                &[],
            )
            .unwrap();
        assert!(
            board
                .list_pending_wakes(Some("lead:demo"))
                .unwrap()
                .is_empty()
        );
        let dir_wakes = board.list_pending_wakes(Some("director")).unwrap();
        assert_eq!(dir_wakes.len(), 1);
        assert_eq!(dir_wakes[0].reason, "mention");

        // Explicit suppress_lead_wake option suppresses even director/system posts.
        board
            .post_message_with_options(
                "demo",
                None,
                "director",
                "Queued specialist `coder`.",
                &[],
                PostOptions {
                    suppress_lead_wake: true,
                    ..PostOptions::default()
                },
            )
            .unwrap();
        assert!(
            board
                .list_pending_wakes(Some("lead:demo"))
                .unwrap()
                .is_empty()
        );

        // Normal user and director messages in #demo still wake lead:demo immediately.
        board
            .post_message("demo", None, "user", "please check this", &[])
            .unwrap();
        board
            .post_message("demo", None, "director", "priority update", &[])
            .unwrap();
        // Repo-channel @lead:demo mention wakes lead:demo immediately.
        board
            .post_message("merges", None, "system", "@lead:demo merge conflict", &[])
            .unwrap();

        let lead_wakes = board.list_pending_wakes(Some("lead:demo")).unwrap();
        assert_eq!(lead_wakes.len(), 3);
        assert_eq!(lead_wakes[0].reason, "user_message");
        assert_eq!(lead_wakes[1].reason, "channel_activity");
        assert_eq!(lead_wakes[2].reason, "mention");

        let ids: Vec<i64> = lead_wakes.iter().map(|w| w.id).collect();
        board.complete_wakes(&ids).unwrap();

        // After coder job finishes, ad-hoc coder:demo post wakes lead:demo normally.
        board
            .finish_specialist_job(&job.id, true, Some(0), None, None)
            .unwrap();
        board
            .post_message("demo", None, "coder:demo", "follow-up note", &[])
            .unwrap();
        let after_finish = board.list_pending_wakes(Some("lead:demo")).unwrap();
        assert_eq!(after_finish.len(), 1);
        assert_eq!(after_finish[0].reason, "channel_activity");
    }

    #[test]
    fn external_agent_posts_wake_director_with_dedicated_reason() {
        let (_dir, mut board) = temp_board();
        for channel in ["general", "intake", "merges", "escalations"] {
            for author in ["external:claude", "external"] {
                board
                    .post_message(channel, None, author, "status?", &[])
                    .unwrap();
                let wakes = board.list_pending_wakes(Some("director")).unwrap();
                assert_eq!(wakes.len(), 1, "{author} in #{channel}");
                assert_eq!(wakes[0].reason, "external_agent_message");
                board.complete_wakes(&[wakes[0].id]).unwrap();
            }
        }

        // Explicit mention keeps precedence: exactly one `mention` wake, no duplicate default.
        board
            .post_message("general", None, "external:claude", "@director hi", &[])
            .unwrap();
        let wakes = board.list_pending_wakes(Some("director")).unwrap();
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].reason, "mention");
        board.complete_wakes(&[wakes[0].id]).unwrap();

        // Existing reasons are unchanged.
        board
            .post_message("general", None, "user", "hello", &[])
            .unwrap();
        board
            .post_message("general", None, "lead:x", "update", &[])
            .unwrap();
        let reasons: Vec<String> = board
            .list_pending_wakes(Some("director"))
            .unwrap()
            .into_iter()
            .map(|w| w.reason)
            .collect();
        assert_eq!(reasons, vec!["user_message", "channel_activity"]);
    }

    #[test]
    fn external_agent_build_posts_wake_lead_even_while_specialist_runs() {
        let (_dir, mut board) = temp_board();
        let build = board
            .create_build("demo", None, "main-v2", "ab/demo", "/tmp/demo", None, 10)
            .unwrap();
        let job = board
            .enqueue_specialist_job(&build.id, "coder", None, "work", true, false)
            .unwrap();
        assert!(board.mark_specialist_running(&job.id).unwrap());

        // `external:demo` shares the build slug, so it would reach the `role:slug` branch of the
        // running-specialist suppression check without the explicit external-agent exemption.
        for author in ["external:demo", "external:claude", "external"] {
            board
                .post_message("demo", None, author, "context for you", &[])
                .unwrap();
            let wakes = board.list_pending_wakes(Some("lead:demo")).unwrap();
            assert_eq!(wakes.len(), 1, "{author}");
            assert_eq!(wakes[0].reason, "external_agent_message");
            board.complete_wakes(&[wakes[0].id]).unwrap();
        }
        assert!(
            board
                .list_pending_wakes(Some("director"))
                .unwrap()
                .is_empty(),
            "build-channel external posts must not wake the director"
        );

        // Mention precedence in build channels too.
        board
            .post_message("demo", None, "external:claude", "@lead look", &[])
            .unwrap();
        let wakes = board.list_pending_wakes(Some("lead:demo")).unwrap();
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].reason, "mention");
        board.complete_wakes(&[wakes[0].id]).unwrap();

        // Finished builds never get message-triggered wakes.
        board
            .finish_specialist_job(&job.id, true, Some(0), None, None)
            .unwrap();
        board
            .mark_build_merged(&build.id, "director", "sha_x")
            .unwrap();
        board
            .post_message("demo", None, "external:claude", "late note", &[])
            .unwrap();
        assert!(
            board
                .list_pending_wakes(Some("lead:demo"))
                .unwrap()
                .is_empty()
        );
    }

    fn pending_targets(board: &Board) -> Vec<(String, String, Option<String>, Option<i64>)> {
        board
            .list_pending_wakes(None)
            .unwrap()
            .into_iter()
            .map(|w| (w.target, w.reason, w.channel_id, w.message_id))
            .collect()
    }

    fn external_wake_targets(board: &Board) -> Vec<String> {
        board
            .list_pending_wakes(None)
            .unwrap()
            .into_iter()
            .filter(|w| crate::board::is_external_agent_actor(&w.target))
            .map(|w| w.target)
            .collect()
    }

    fn clear_wakes(board: &mut Board) {
        let ids: Vec<i64> = board
            .list_pending_wakes(None)
            .unwrap()
            .iter()
            .map(|w| w.id)
            .collect();
        board.complete_wakes(&ids).unwrap();
    }

    #[test]
    fn external_mentions_wake_external_agents() {
        let (_dir, mut board) = temp_board();
        let id = board
            .post_message("general", None, "user", "@external:claude ping", &[])
            .unwrap()
            .id;
        assert_eq!(
            pending_targets(&board),
            vec![
                (
                    "external:claude".to_string(),
                    "mention".to_string(),
                    Some("general".to_string()),
                    Some(id)
                ),
                (
                    "director".to_string(),
                    "user_message".to_string(),
                    Some("general".to_string()),
                    Some(id)
                ),
            ]
        );
        clear_wakes(&mut board);

        // Names are lowercased; interior `.` routes; trailing punctuation is trimmed.
        for (body, expected) in [
            ("@external:Claude hi", "external:claude"),
            ("ping @external:my.bot.", "external:my.bot"),
            ("(@external), hello", "external"),
            ("@external. hello", "external"),
        ] {
            board
                .post_message("general", None, "director", body, &[])
                .unwrap();
            assert_eq!(external_wake_targets(&board), vec![expected], "{body}");
            clear_wakes(&mut board);
        }

        // Invalid or empty external handles never route.
        for body in [
            "@external: hi",
            "@external:. hi",
            "(@external:)",
            "@external:_x",
            "@external:.x",
            "@external:a:b",
            "@External:claude",
            "`@external:claude`",
        ] {
            board
                .post_message("general", None, "director", body, &[])
                .unwrap();
            assert!(external_wake_targets(&board).is_empty(), "{body}");
        }
        let long = format!("@external:{}", "a".repeat(49));
        board
            .post_message("general", None, "director", &long, &[])
            .unwrap();
        assert!(external_wake_targets(&board).is_empty());
        clear_wakes(&mut board);

        // Duplicate mentions (any case) produce exactly one wake.
        board
            .post_message(
                "general",
                None,
                "director",
                "@external:Claude @external:claude @external:CLAUDE",
                &[],
            )
            .unwrap();
        assert_eq!(external_wake_targets(&board), vec!["external:claude"]);
        clear_wakes(&mut board);

        // `suppress_mentions` posts carry no mentions, so no external wake.
        board
            .post_message_with_options(
                "general",
                None,
                "director",
                "@external:claude quiet",
                &[],
                PostOptions {
                    suppress_mentions: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(external_wake_targets(&board).is_empty());
    }

    #[test]
    fn external_mentions_in_build_channels_keep_lead_default_wake() {
        let (_dir, mut board) = temp_board();
        board
            .create_build("x", None, "main-v2", "ab/x", "/tmp/x", None, 10)
            .unwrap();
        for author in ["director", "user"] {
            let id = board
                .post_message("x", None, author, "@external:claude look", &[])
                .unwrap()
                .id;
            let mut targets: Vec<(String, Option<i64>)> = board
                .list_pending_wakes(None)
                .unwrap()
                .into_iter()
                .map(|w| (w.target, w.message_id))
                .collect();
            targets.sort();
            assert_eq!(
                targets,
                vec![
                    ("external:claude".to_string(), Some(id)),
                    ("lead:x".to_string(), Some(id)),
                ],
                "{author}"
            );
            clear_wakes(&mut board);
        }
    }

    #[test]
    fn external_agents_never_wake_themselves_but_can_address_each_other() {
        let (_dir, mut board) = temp_board();
        for (author, body) in [
            ("external:claude", "@external:claude note to self"),
            ("external:claude", "@external:Claude note to self"),
            ("external:Claude", "@external:claude verbatim AB_ACTOR"),
            ("external", "@external note to self"),
        ] {
            board
                .post_message("general", None, author, body, &[])
                .unwrap();
            assert!(external_wake_targets(&board).is_empty(), "{author}: {body}");
            let director = board.list_pending_wakes(Some("director")).unwrap();
            assert_eq!(director.len(), 1, "{author}");
            assert_eq!(director[0].reason, "external_agent_message");
            clear_wakes(&mut board);
        }

        // An external agent's own posts wake no external actor unless it mentions one.
        board
            .post_message("general", None, "external:codex", "plain post", &[])
            .unwrap();
        assert!(external_wake_targets(&board).is_empty());
        board
            .post_message(
                "general",
                None,
                "external:claude",
                "@external:codex hi",
                &[],
            )
            .unwrap();
        assert_eq!(external_wake_targets(&board), vec!["external:codex"]);
        clear_wakes(&mut board);
        board
            .post_message("general", None, "external:claude", "@external hi", &[])
            .unwrap();
        assert_eq!(external_wake_targets(&board), vec!["external"]);
    }

    #[test]
    fn external_mention_wakes_reach_finished_build_channels() {
        let (_dir, mut board) = temp_board();
        let build = board
            .create_build("done", None, "main-v2", "ab/done", "/tmp/done", None, 10)
            .unwrap();
        board
            .mark_build_merged(&build.id, "director", "sha_x")
            .unwrap();
        clear_wakes(&mut board);
        board
            .post_message("done", None, "director", "@external:claude merged", &[])
            .unwrap();
        assert_eq!(
            board
                .list_pending_wakes(None)
                .unwrap()
                .into_iter()
                .map(|w| w.target)
                .collect::<Vec<_>>(),
            vec!["external:claude"]
        );
    }

    #[test]
    fn external_agent_posts_advance_their_own_cursor() {
        let (_dir, mut board) = temp_board();
        board
            .post_message("general", None, "external:claude", "hi all", &[])
            .unwrap();
        let own = board.list_channel_unreads("external:claude").unwrap();
        assert!(
            own.iter()
                .all(|u| u.channel_id != "general" || u.unread_count == 0),
            "{own:?}"
        );
        let user = board.list_channel_unreads("user").unwrap();
        let general = user.iter().find(|u| u.channel_id == "general").unwrap();
        assert_eq!(general.unread_count, 1);
    }

    #[test]
    fn self_message_cursor_advancement_and_high_volume_author_lookup() {
        let (_dir, mut board) = temp_board();
        let _build = board
            .create_build("curs", None, "main-v2", "ab/curs", "/tmp/curs", None, 10)
            .unwrap();

        // Kickoff from director (#1), then lead posts (#2) before cursor is set.
        let m1 = board
            .post_message("curs", None, "director", "kickoff", &[])
            .unwrap();
        let m2 = board
            .post_message("curs", None, "lead:curs", "Queued specialist `coder`.", &[])
            .unwrap();
        // Cursor must NOT skip director's unread message #1.
        assert_eq!(board.get_cursor("lead:curs", "curs").unwrap(), 0);

        // Lead finishes turn 1: set cursor to last_seen (m1) then advance past own contiguous posts.
        board.set_cursor("lead:curs", "curs", m1.id).unwrap();
        let adv = board
            .advance_cursor_past_own_messages("lead:curs", "curs")
            .unwrap();
        assert_eq!(adv, m2.id);
        assert_eq!(board.get_cursor("lead:curs", "curs").unwrap(), m2.id);

        // Posting another own message when caught up advances cursor immediately.
        let m3 = board
            .post_message("curs", None, "lead:curs", "another note", &[])
            .unwrap();
        assert_eq!(board.get_cursor("lead:curs", "curs").unwrap(), m3.id);

        // Interleaved user message followed by lead message must NOT skip user's message.
        let m4 = board
            .post_message("curs", None, "user", "urgent input", &[])
            .unwrap();
        let _m5 = board
            .post_message("curs", None, "lead:curs", "mid-turn post", &[])
            .unwrap();
        assert_eq!(board.get_cursor("lead:curs", "curs").unwrap(), m3.id);
        assert_eq!(
            board
                .advance_cursor_past_own_messages("lead:curs", "curs")
                .unwrap(),
            m3.id
        );

        // High-volume (>100 messages) SQL lookup still finds specialist post accurately.
        let baseline = board.latest_message_id("curs").unwrap();
        for i in 0..115 {
            board
                .post_message("curs", None, "system", &format!("log {i}"), &[])
                .unwrap();
        }
        let report = board
            .post_message("curs", None, "coder:curs", "final report", &[])
            .unwrap();
        assert_eq!(board.latest_message_id("curs").unwrap(), report.id);
        assert_eq!(
            board
                .latest_message_id_by_author_since("curs", "coder:curs", baseline)
                .unwrap(),
            Some(report.id)
        );
        assert_eq!(
            board
                .latest_message_id_by_author_since("curs", "tester:curs", baseline)
                .unwrap(),
            None
        );
        assert!(m4.id < baseline);
    }

    #[test]
    fn acquire_lease_rejects_nonpositive_and_unrepresentable_ttls_without_panicking() {
        let tmp = TempDir::new().unwrap();
        let mut board = Board::open_and_init(&tmp.path().join("board.db")).unwrap();

        for bad_ttl in [0, -5, i64::MIN, i64::MAX, 300_000_000_000] {
            let err = board
                .acquire_lease("turn:test", "holder", bad_ttl)
                .expect_err(&format!("expected ttl_seconds={bad_ttl} to fail"));
            assert!(
                err.to_string().contains("lease"),
                "unexpected error for ttl_seconds={bad_ttl}: {err}"
            );
        }

        assert!(board.acquire_lease("turn:test", "holder", 60).unwrap());
        assert!(board.get_active_lease("turn:test").unwrap().is_some());
    }

    #[test]
    fn parse_mentions_ignores_inline_and_fenced_code_and_handles_edge_cases() {
        // Normal prose mentions with punctuation, deduplication, and order preservation.
        assert_eq!(
            parse_mentions(
                "Hey (@director), please check [@lead:my-slug] with @lead, \"@director:\" and '@user_1'! Ignore @, email@example.com, and @bad/slug."
            ),
            vec!["director", "lead:my-slug", "lead", "user_1"]
        );

        // Single-backtick and multi-backtick inline code spans.
        assert_eq!(
            parse_mentions("Quoted `@director` and `@lead:foo`"),
            Vec::<String>::new()
        );
        assert_eq!(
            parse_mentions(
                "Double ``@director`` and `` ` @lead ` `` and triple ```@user``` and quad ````@lead:bar````"
            ),
            Vec::<String>::new()
        );
        // Line-start triple-backtick inline span is NOT treated as an unclosed fenced block.
        assert_eq!(
            parse_mentions("```@director```\nNext line mentions @lead:real"),
            vec!["lead:real"]
        );
        // Adjacent non-space inline spans do not merge surrounding prose tokens.
        assert_eq!(
            parse_mentions("foo`@director`bar @director`code`@lead:next"),
            vec!["director", "lead:next"]
        );
        // Multi-line single-paragraph inline code span.
        assert_eq!(
            parse_mentions("See `line one\n@director\nline three` then @user"),
            vec!["user"]
        );

        // Fenced code blocks: backticks, info strings, tildes, nested fences, trailing text on closer.
        let fenced_backticks = "\
Before @director
```rust
let msg = \"@lead:inside\";
```
After @user";
        assert_eq!(parse_mentions(fenced_backticks), vec!["director", "user"]);

        let fenced_tildes = "\
~~~bash
echo @director
~~~
Prose @lead:after";
        assert_eq!(parse_mentions(fenced_tildes), vec!["lead:after"]);

        let nested_and_bad_closer = "\
````markdown
```
@director
``` not-a-closer
~~~
@lead:still-inside
````
Outside @lead:outside";
        assert_eq!(parse_mentions(nested_and_bad_closer), vec!["lead:outside"]);

        // List-indented fences, blockquoted fences, exiting blockquote container, and CRLF endings.
        let indented_and_bq = "\
- item:\r\n\
  ```text\r\n\
  @director\r\n\
  ```\r\n\
> ```\r\n\
> @lead:bq-inside\r\n\
> ```\r\n\
> > ~~~\r\n\
> > @lead:unclosed-bq\r\n\
Unquoted prose @lead:recovered\r\n";
        assert_eq!(parse_mentions(indented_and_bq), vec!["lead:recovered"]);

        // Unclosed backticks, paragraph boundaries, glued unclosed backtick, unclosed fence at EOF.
        assert_eq!(
            parse_mentions("Unclosed ` here and @director in prose"),
            vec!["director"]
        );
        assert_eq!(
            parse_mentions("Unclosed `` before `@lead` and @director"),
            vec!["director"]
        );
        assert_eq!(
            parse_mentions("Para 1 has unclosed `\n\nPara 2 has @director\n\nPara 3 has stray `"),
            vec!["director"]
        );
        assert_eq!(
            parse_mentions("Glued unclosed `@director should not parse"),
            Vec::<String>::new()
        );
        assert_eq!(
            parse_mentions("Before @director\n```rust\n@lead:eof-inside\n"),
            vec!["director"]
        );

        // Empty, backtick-only, and multibyte UTF-8 inputs.
        assert_eq!(parse_mentions(""), Vec::<String>::new());
        assert_eq!(parse_mentions("`````"), Vec::<String>::new());
        assert_eq!(
            parse_mentions("λ ✓ @director `code ✓ @lead` 🎉 @user"),
            vec!["director", "user"]
        );

        // Large unmatched-run regression input completes linearly and parses trailing mention.
        let mut pathological = String::new();
        for n in 1..=1500 {
            let ticks = if n % 2 == 0 { "``" } else { "`" };
            pathological.push_str(ticks);
            pathological.push(' ');
        }
        // Make counts odd so runs remain unmatched, plus distinct unmatched lengths.
        pathological.push_str("```` ````` @director");
        assert_eq!(parse_mentions(&pathological), vec!["director"]);
    }

    #[test]
    fn parse_mentions_list_item_opened_fences_and_list_prose() {
        let cases: &[(&str, &str, &[&str])] = &[
            // Exact reviewer repro cases: unordered and ordered list items opening tilde & backtick fences.
            (
                "unordered dash tilde fence",
                "- ~~~text\n  @director\n  ~~~\n@user",
                &["user"],
            ),
            (
                "unordered dash backtick fence",
                "- ```text\n  @director\n  ```\n@user",
                &["user"],
            ),
            (
                "unordered asterisk tilde fence",
                "* ~~~rust\n  @director\n  ~~~\n@user",
                &["user"],
            ),
            (
                "unordered plus backtick fence",
                "+ ```bash\n  echo @director\n  ```\n- @user",
                &["user"],
            ),
            (
                "ordered dot tilde fence",
                "1. ~~~text\n   @director\n   ~~~\n@user",
                &["user"],
            ),
            (
                "ordered dot backtick fence",
                "1. ```rust\n   @director\n   ```\n2. @user",
                &["user"],
            ),
            (
                "ordered paren tilde fence",
                "10) ~~~text\n    @director\n    ~~~\n@user",
                &["user"],
            ),
            (
                "ordered paren backtick fence",
                "2) ```\n   @director\n   ```\n@user",
                &["user"],
            ),
            // Blank lines inside list-opened fences stay inside the fence.
            (
                "blank line inside list-opened fence",
                "- ```text\n  @director\n\n  @lead:still-inside\n  ```\n@user",
                &["user"],
            ),
            // Unclosed list-opened fence terminates when list container exits.
            (
                "unclosed list-opened fence exits on dedent",
                "- ```rust\n  @director\n@user",
                &["user"],
            ),
            (
                "unclosed ordered list-opened fence exits on next item",
                "1. ~~~text\n   @director\n2. @user",
                &["user"],
            ),
            // Indented nested list items and nested blockquote/list combinations.
            (
                "nested list item opening backtick fence",
                "- outer @lead:outer\n  - ```rust\n    @director\n    ```\n  - @user",
                &["lead:outer", "user"],
            ),
            (
                "double list marker opening fence",
                "- - ~~~text\n    @director\n    ~~~\n  - @user",
                &["user"],
            ),
            (
                "list inside blockquote opening fence",
                "> - ```rust\n>   @director\n>\n>   @lead:inside\n>   ```\n> @user",
                &["user"],
            ),
            (
                "blockquote inside list opening fence",
                "- > ~~~text\n  > @director\n  > ~~~\n- @user",
                &["user"],
            ),
            // Tab-aligned list-opened fence.
            (
                "tab after list marker opening fence",
                "-\t~~~text\n\t@director\n\t~~~\n@user",
                &["user"],
            ),
            // Indented fence-like line inside list-opened fence does not prematurely close it.
            (
                "over-indented closer inside list-opened fence ignored",
                "- ```markdown\n  example:\n      ```\n  @director\n  ```\n@user",
                &["user"],
            ),
            // Single-line triple-backtick inline span on a list item line is NOT an unclosed fence.
            (
                "single-line triple-backtick inline span in list item",
                "- ```@director``` and @lead:ok\n- @user",
                &["lead:ok", "user"],
            ),
            // Normal prose mentions in unordered and ordered lists remain intact.
            (
                "normal list-item prose mentions",
                "- Ping @director\n* Also @lead:alpha\n+ Plus @lead:beta\n1. First @user_1\n2) Second `@director` and @user_2",
                &["director", "lead:alpha", "lead:beta", "user_1", "user_2"],
            ),
            // Unclosed backtick in one list item does not swallow mentions in subsequent list items.
            (
                "unclosed backtick isolated to its list item",
                "- item 1 has unclosed `\n- item 2 pings @director\n- item 3 has stray `",
                &["director"],
            ),
        ];

        for &(label, input, expected) in cases {
            let expected_vec: Vec<String> = expected.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(
                parse_mentions(input),
                expected_vec,
                "case `{label}` failed for input:\n{input}"
            );
        }
    }

    #[test]
    fn parse_mentions_fence_indent_limits_and_pseudo_closers() {
        let cases: &[(&str, &str, &[&str])] = &[
            // Top-level opener indents 1..=3 with 4-space pseudo-closer (tilde fences).
            (
                "top-level tilde opener indent 1 + 4-space pseudo-closer",
                " ~~~text\n    ~~~\n@director\n~~~\n@user",
                &["user"],
            ),
            (
                "top-level tilde opener indent 2 + 4-space pseudo-closer",
                "  ~~~text\n    ~~~\n@director\n  ~~~\n@user",
                &["user"],
            ),
            (
                "top-level tilde opener indent 3 + 4-space pseudo-closer (exact repro)",
                "   ~~~text\n    ~~~\n@director\n~~~\n@user",
                &["user"],
            ),
            (
                "top-level tilde opener indent 3 + tab pseudo-closer",
                "   ~~~text\n\t~~~\n@director\n   ~~~\n@user",
                &["user"],
            ),
            // Top-level opener indents 1..=3 with 4-space pseudo-closer (backtick fences).
            (
                "top-level backtick opener indent 1 + 4-space pseudo-closer",
                " ```rust\n    ```\n@director\n```\n@user",
                &["user"],
            ),
            (
                "top-level backtick opener indent 2 + 4-space pseudo-closer",
                "  ```rust\n    ```\n@director\n  ```\n@user",
                &["user"],
            ),
            (
                "top-level backtick opener indent 3 + 4-space pseudo-closer",
                "   ```rust\n    ```\n@director\n   ```\n@user",
                &["user"],
            ),
            // Blockquote variants: `>` consumes 1 optional space, so `>     ` is 4 spaces relative to blockquote.
            (
                "blockquote tilde opener indent 1 + 4-space pseudo-closer",
                ">  ~~~text\n>     ~~~\n> @director\n> ~~~\n> @user",
                &["user"],
            ),
            (
                "blockquote tilde opener indent 2 + 4-space pseudo-closer",
                ">   ~~~text\n>     ~~~\n> @director\n>   ~~~\n> @user",
                &["user"],
            ),
            (
                "blockquote tilde opener indent 3 + 4-space pseudo-closer",
                ">    ~~~text\n>     ~~~\n> @director\n>    ~~~\n> @user",
                &["user"],
            ),
            (
                "blockquote backtick opener indent 3 + 4-space pseudo-closer",
                ">    ```rust\n>     ```\n> @director\n> ```\n> @user",
                &["user"],
            ),
            // List variants: list indent is 2 for `- ` and 3 for `1. `, so +1..+3 opens and +4 is pseudo-closer.
            (
                "unordered list tilde opener indent 1 + 4-space pseudo-closer",
                "- intro\n   ~~~text\n      ~~~\n  @director\n  ~~~\n@user",
                &["user"],
            ),
            (
                "unordered list tilde opener indent 2 + 4-space pseudo-closer",
                "- intro\n    ~~~text\n      ~~~\n  @director\n    ~~~\n@user",
                &["user"],
            ),
            (
                "unordered list tilde opener indent 3 + 4-space pseudo-closer",
                "- intro\n     ~~~text\n      ~~~\n  @director\n     ~~~\n@user",
                &["user"],
            ),
            (
                "unordered list backtick opener indent 3 + 4-space pseudo-closer",
                "- intro\n     ```rust\n      ```\n  @director\n  ```\n@user",
                &["user"],
            ),
            (
                "ordered list backtick opener indent 3 + 4-space pseudo-closer",
                "1. intro\n      ```rust\n       ```\n   @director\n      ```\n@user",
                &["user"],
            ),
            (
                "ordered list tilde opener indent 2 + 4-space pseudo-closer",
                "1. intro\n     ~~~text\n       ~~~\n   @director\n   ~~~\n@user",
                &["user"],
            ),
            // 4+ spaces before opener or container marker is NOT a fenced opener or container marker.
            (
                "4-space indented tilde line is not a fence opener",
                "    ~~~text\n@director\n    ~~~",
                &["director"],
            ),
            (
                "4-space indented backtick line is not a fence opener",
                "    ```text\n@director\n    ```",
                &["director"],
            ),
            (
                "4-space indented line inside list is not a fence opener",
                "- intro\n      ~~~text\n  @director\n      ~~~",
                &["director"],
            ),
            (
                "4-space indented line inside blockquote is not a fence opener",
                ">     ~~~text\n> @director\n>     ~~~",
                &["director"],
            ),
            (
                "4-space indented blockquote marker is not a container",
                "    > ~~~text\n@director\n    > ~~~",
                &["director"],
            ),
            (
                "4-space indented list marker is not a container",
                "    - ~~~text\n@director\n    - ~~~",
                &["director"],
            ),
        ];

        for &(label, input, expected) in cases {
            let expected_vec: Vec<String> = expected.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(
                parse_mentions(input),
                expected_vec,
                "case `{label}` failed for input:\n{input}"
            );
        }
    }

    #[test]
    fn parse_mentions_list_continuation_and_nested_container_fences() {
        let cases: &[(&str, &str, &[&str])] = &[
            // Exact reviewer repro #2 and backtick/ordered variants.
            (
                "unordered list continuation unclosed tilde fence exits on outside prose",
                "- intro\n  ~~~text\n  @director\n@user",
                &["user"],
            ),
            (
                "unordered list continuation unclosed backtick fence exits on outside prose",
                "- intro\n  ```rust\n  @director\n@user",
                &["user"],
            ),
            (
                "unordered list continuation unclosed tilde fence exits on sibling item",
                "- intro\n  ~~~text\n  @director\n- @user",
                &["user"],
            ),
            (
                "unordered list continuation unclosed backtick fence exits on sibling item",
                "* intro\n  ```rust\n  @director\n* @user",
                &["user"],
            ),
            (
                "ordered list continuation unclosed tilde fence exits on outside prose",
                "1. intro\n   ~~~text\n   @director\n@user",
                &["user"],
            ),
            (
                "ordered list continuation unclosed backtick fence exits on outside prose",
                "1) intro\n   ```rust\n   @director\n@user",
                &["user"],
            ),
            (
                "ordered list continuation unclosed tilde fence exits on next item",
                "1. intro\n   ~~~text\n   @director\n2. @user",
                &["user"],
            ),
            (
                "ordered list continuation unclosed backtick fence exits on next item",
                "10. intro\n    ```rust\n    @director\n11. @user",
                &["user"],
            ),
            // Loose list items (blank line between intro prose and continuation fence).
            (
                "unordered loose list item tilde fence exits on outside prose",
                "- intro\n\n  ~~~text\n  @director\n@user",
                &["user"],
            ),
            (
                "unordered loose list item backtick fence exits on sibling item",
                "- intro\n\n  ```rust\n  @director\n- @user",
                &["user"],
            ),
            (
                "ordered loose list item tilde fence exits on outside prose",
                "1. intro\n\n   ~~~text\n   @director\n@user",
                &["user"],
            ),
            (
                "ordered loose list item backtick fence exits on next item",
                "1. intro\n\n   ```rust\n   @director\n2. @user",
                &["user"],
            ),
            (
                "loose list item fence with internal blank line stays in list until dedent",
                "- intro\n\n  ~~~text\n  @director\n\n  @lead:still-inside\n@user",
                &["user"],
            ),
            // Nested blockquote + list continuations.
            (
                "blockquote + list continuation unclosed tilde fence exits list into blockquote",
                "> - intro\n>   ~~~text\n>   @director\n> @user",
                &["user"],
            ),
            (
                "blockquote + list continuation unclosed backtick fence exits blockquote completely",
                "> - intro\n>   ```rust\n>   @director\n@user",
                &["user"],
            ),
            (
                "blockquote + loose list continuation unclosed fence exits on dedent",
                "> - intro\n>\n>   ~~~text\n>   @director\n> @user",
                &["user"],
            ),
            (
                "list + nested blockquote continuation unclosed fence exits blockquote into list",
                "- > intro\n  > ~~~text\n  > @director\n  @user",
                &["user"],
            ),
            (
                "nested list continuation unclosed fence exits inner item to outer item",
                "- outer\n  - inner\n    ```rust\n    @director\n  - @user",
                &["user"],
            ),
            // Empty list items.
            (
                "empty unordered list item followed by continuation tilde fence",
                "-\n  ~~~text\n  @director\n@user",
                &["user"],
            ),
            (
                "empty ordered list item followed by continuation backtick fence",
                "1.\n   ```rust\n   @director\n2. @user",
                &["user"],
            ),
            (
                "empty list item with trailing spaces followed by continuation fence",
                "-   \n  ~~~text\n  @director\n@user",
                &["user"],
            ),
            (
                "empty list item inside blockquote followed by continuation fence",
                "> -\n>   ~~~text\n>   @director\n> @user",
                &["user"],
            ),
            (
                "empty list item ended by blank line makes subsequent fence top-level",
                "-\n\n  ~~~text\n  @director\n  ~~~\n@user",
                &["user"],
            ),
            // Sibling list item immediately opening a second fence after unclosed first fence.
            (
                "unclosed list continuation fence followed by sibling item opening fence",
                "- intro\n  ~~~text\n  @director\n- ~~~text\n  @lead:second\n@user",
                &["user"],
            ),
            // Closed continuation fence followed by prose inside the same list item.
            (
                "closed list continuation fence preserves prose mentions before and after",
                "- intro @lead:before\n  ~~~text\n  @director\n  ~~~\n  followup @user",
                &["lead:before", "user"],
            ),
        ];

        for &(label, input, expected) in cases {
            let expected_vec: Vec<String> = expected.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(
                parse_mentions(input),
                expected_vec,
                "case `{label}` failed for input:\n{input}"
            );
        }
    }

    #[test]
    fn parse_mentions_backslash_escape_parity_table() {
        let cases: &[(&str, &str, &[&str])] = &[
            // 1..4 backslashes before single-backtick delimiters.
            ("1 backslash + 1 tick", r"\` @director `", &["director"]),
            ("2 backslashes + 1 tick", r"\\` @director `", &[]),
            ("3 backslashes + 1 tick", r"\\\` @director `", &["director"]),
            ("4 backslashes + 1 tick", r"\\\\` @director `", &[]),
            // 1..4 backslashes before double-backtick delimiters.
            (
                "1 backslash + 2 ticks + 2-tick closer",
                r"\`` @director ``",
                &["director"],
            ),
            (
                "1 backslash + 2 ticks + 1-tick closer",
                r"\`` @director `",
                &[],
            ),
            ("2 backslashes + 2 ticks", r"\\`` @director ``", &[]),
            (
                "3 backslashes + 2 ticks + 2-tick closer",
                r"\\\`` @director ``",
                &["director"],
            ),
            (
                "3 backslashes + 2 ticks + 1-tick closer",
                r"\\\`` @director `",
                &[],
            ),
            ("4 backslashes + 2 ticks", r"\\\\`` @director ``", &[]),
            // 1..4 backslashes before triple-backtick inline delimiters.
            (
                "1 backslash + 3 ticks + 3-tick closer",
                r"x \``` @director ```",
                &["director"],
            ),
            (
                "1 backslash + 3 ticks + 2-tick closer",
                r"x \``` @director ``",
                &[],
            ),
            ("2 backslashes + 3 ticks", r"x \\``` @director ```", &[]),
            (
                "3 backslashes + 3 ticks + 3-tick closer",
                r"x \\\``` @director ```",
                &["director"],
            ),
            (
                "3 backslashes + 3 ticks + 2-tick closer",
                r"x \\\``` @director ``",
                &[],
            ),
            ("4 backslashes + 3 ticks", r"x \\\\``` @director ```", &[]),
            // Literal backslash before closer inside open code span (never escapes closer).
            (
                "literal backslash before 1-tick closer",
                r"`@director \`",
                &[],
            ),
            (
                "literal backslash before 2-tick closer",
                r"`` @director \``",
                &[],
            ),
        ];

        for &(label, input, expected) in cases {
            let expected_vec: Vec<String> = expected.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(
                parse_mentions(input),
                expected_vec,
                "case `{label}` failed for input: {input}"
            );
        }
    }

    #[test]
    fn cross_channel_wake_messages_dedups_orders_and_filters() {
        let (_dir, mut board) = temp_board();
        let _build = board
            .create_build("alpha", None, "main-v2", "ab/alpha", "/tmp/alpha", None, 10)
            .unwrap();

        let m_build = board
            .post_message("alpha", None, "director", "inside build channel", &[])
            .unwrap();
        let m_merges_1 = board
            .post_message("merges", None, "director", "rebase directive 1", &[])
            .unwrap();
        let m_self = board
            .post_message("escalations", None, "lead:alpha", "self-authored post", &[])
            .unwrap();
        let m_esc_2 = board
            .post_message("escalations", None, "user", "urgent escalation 2", &[])
            .unwrap();

        let make_wake = |id: i64, channel_id: Option<&str>, message_id: Option<i64>| Wake {
            id,
            target: "lead:alpha".to_string(),
            reason: "mention".to_string(),
            channel_id: channel_id.map(str::to_string),
            message_id,
            status: "running".to_string(),
            created_at: now_rfc3339(),
            processed_at: None,
            specialist_job_id: None,
            claimed_by_turn_id: None,
        };

        let wakes = vec![
            // Out-of-order external message + duplicate reference.
            make_wake(1, Some("escalations"), Some(m_esc_2.id)),
            make_wake(2, Some("#escalations"), Some(m_esc_2.id)),
            // Covered channel with Some(channel_id) (with '#' prefix).
            make_wake(3, Some("#alpha"), Some(m_build.id)),
            // Covered channel with None channel_id -> still filtered via loaded msg.channel_id.
            make_wake(4, None, Some(m_build.id)),
            // External message with None channel_id -> resolved and included.
            make_wake(5, None, Some(m_merges_1.id)),
            // Self-authored external message -> filtered out.
            make_wake(6, Some("escalations"), Some(m_self.id)),
            // Missing message_id or nonexistent row -> skipped gracefully.
            make_wake(7, Some("merges"), None),
            make_wake(8, Some("merges"), Some(999_999)),
        ];

        let msgs = board
            .cross_channel_wake_messages(&wakes, "lead:alpha", &["alpha"])
            .unwrap();
        let ids: Vec<i64> = msgs.iter().map(|m| m.id).collect();
        assert_eq!(ids, vec![m_merges_1.id, m_esc_2.id]);
        assert_eq!(msgs[0].channel_id, "merges");
        assert_eq!(msgs[1].channel_id, "escalations");
    }

    const LEGACY_TURN_RUNS_SCHEMA: &str = r#"
        CREATE TABLE turn_runs (
            id TEXT PRIMARY KEY,
            actor TEXT NOT NULL,
            build_id TEXT,
            runner TEXT NOT NULL,
            model TEXT,
            started_at TEXT NOT NULL,
            ended_at TEXT,
            exit_code INTEGER,
            duration_ms INTEGER,
            transcript_path TEXT
        );
    "#;

    #[test]
    fn legacy_turn_runs_migrates_cleanly_and_idempotently() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("legacy.db");

        // Create a pre-T-6 database lacking the 4 token columns, with an existing row.
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(LEGACY_TURN_RUNS_SCHEMA).unwrap();
            conn.execute(
                "INSERT INTO turn_runs (id, actor, build_id, runner, model, started_at, ended_at, exit_code, duration_ms, transcript_path)
                 VALUES ('trn_legacy01', 'lead:old', NULL, 'agy', 'model-x', '2026-01-01T00:00:00Z', '2026-01-01T00:01:00Z', 0, 1234, 'runs/trn_legacy01.log')",
                [],
            )
            .unwrap();
        }

        // First open upgrades the table cleanly.
        let mut board = Board::open_and_init(&db).unwrap();
        let legacy = board.get_turn_run("trn_legacy01").unwrap().unwrap();
        assert_eq!(legacy.actor, "lead:old");
        assert_eq!(legacy.input_tokens, None);
        assert_eq!(legacy.output_tokens, None);
        assert_eq!(legacy.cached_tokens, None);
        assert_eq!(legacy.total_tokens, None);

        // New rows can persist token counts.
        let tr = board
            .start_turn_run(None, "coder:new", None, "codex", None, None)
            .unwrap();
        let usage = TurnUsage {
            input_tokens: Some(100),
            output_tokens: Some(25),
            cached_tokens: Some(40),
            total_tokens: Some(125),
        };
        board
            .finish_turn_run(&tr.id, Some(0), 500, None, Some(&usage))
            .unwrap();
        let finished = board.get_turn_run(&tr.id).unwrap().unwrap();
        assert_eq!(finished.input_tokens, Some(100));
        assert_eq!(finished.output_tokens, Some(25));
        assert_eq!(finished.cached_tokens, Some(40));
        assert_eq!(finished.total_tokens, Some(125));

        // Repeated open_and_init is idempotent.
        drop(board);
        let board2 = Board::open_and_init(&db).unwrap();
        assert_eq!(
            board2.get_turn_run(&tr.id).unwrap().unwrap().total_tokens,
            Some(125)
        );
    }

    #[test]
    fn partially_migrated_turn_runs_adds_only_missing_columns() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("partial.db");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(LEGACY_TURN_RUNS_SCHEMA).unwrap();
            conn.execute("ALTER TABLE turn_runs ADD COLUMN input_tokens INTEGER", [])
                .unwrap();
            conn.execute(
                "INSERT INTO turn_runs (id, actor, build_id, runner, started_at, input_tokens)
                 VALUES ('trn_part01', 'director', NULL, 'claude', '2026-01-01T00:00:00Z', 77)",
                [],
            )
            .unwrap();
        }

        let board = Board::open_and_init(&db).unwrap();
        let row = board.get_turn_run("trn_part01").unwrap().unwrap();
        assert_eq!(row.input_tokens, Some(77));
        assert_eq!(row.output_tokens, None);
        assert_eq!(row.cached_tokens, None);
        assert_eq!(row.total_tokens, None);
    }

    #[test]
    fn simultaneous_legacy_open_migration_is_race_free() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("concurrent_legacy.db");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(LEGACY_TURN_RUNS_SCHEMA).unwrap();
            conn.execute(
                "INSERT INTO turn_runs (id, actor, build_id, runner, started_at)
                 VALUES ('trn_race01', 'lead:race', NULL, 'agy', '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        }

        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let db_path = db.clone();
            let b = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                b.wait();
                let board = Board::open_and_init(&db_path).expect("concurrent open_and_init");
                let row = board.get_turn_run("trn_race01").unwrap().unwrap();
                assert_eq!(row.actor, "lead:race");
                assert_eq!(row.total_tokens, None);
            }));
        }
        for h in handles {
            h.join().expect("thread panicked");
        }
    }

    #[test]
    fn turn_runs_verify_receipts_and_channel_unread_queries() {
        let (_dir, mut board) = temp_board();
        let b1 = board
            .create_build("alpha", None, "main-v2", "ab/alpha", "/tmp/alpha", None, 10)
            .unwrap();
        let b2 = board
            .create_build("beta", None, "main-v2", "ab/beta", "/tmp/beta", None, 10)
            .unwrap();

        // start_turn_run immediately records transcript_path while ended_at IS NULL.
        let t1 = board
            .start_turn_run(
                Some("trn_custom01"),
                "lead:alpha",
                Some(&b1.id),
                "agy",
                Some("gemini"),
                Some("runs/trn_custom01.log"),
            )
            .unwrap();
        assert_eq!(t1.id, "trn_custom01");
        assert_eq!(t1.transcript_path.as_deref(), Some("runs/trn_custom01.log"));
        assert!(t1.ended_at.is_none());

        // Auto-generated turn_id & transcript_path when None passed.
        let t2 = board
            .start_turn_run(None, "coder:beta", Some(&b2.id), "codex", None, None)
            .unwrap();
        assert!(t2.id.starts_with("trn_"));
        assert_eq!(
            t2.transcript_path.as_deref(),
            Some(format!("runs/{}.log", t2.id).as_str())
        );

        let active = board.list_active_turn_runs().unwrap();
        assert_eq!(active.len(), 2);
        assert_eq!(active[0].id, t1.id);
        assert_eq!(active[1].id, t2.id);
        assert_eq!(board.list_running_turns().unwrap().len(), 2);

        // finish_turn_run preserves transcript_path when None is passed and persists TurnUsage.
        let usage = TurnUsage {
            input_tokens: Some(1500),
            output_tokens: Some(300),
            cached_tokens: Some(900),
            total_tokens: Some(1800),
        };
        board
            .finish_turn_run(&t1.id, Some(0), 4200, None, Some(&usage))
            .unwrap();
        let t1_done = board.get_turn_run(&t1.id).unwrap().unwrap();
        assert!(t1_done.ended_at.is_some());
        assert_eq!(t1_done.exit_code, Some(0));
        assert_eq!(t1_done.duration_ms, Some(4200));
        assert_eq!(
            t1_done.transcript_path.as_deref(),
            Some("runs/trn_custom01.log")
        );
        assert_eq!(t1_done.input_tokens, Some(1500));
        assert_eq!(t1_done.output_tokens, Some(300));
        assert_eq!(t1_done.cached_tokens, Some(900));
        assert_eq!(t1_done.total_tokens, Some(1800));

        assert_eq!(board.list_active_turn_runs().unwrap().len(), 1);
        assert_eq!(board.list_turn_runs(Some(&b1.id), 10).unwrap().len(), 1);
        assert_eq!(board.list_turn_runs(None, 10).unwrap().len(), 2);
        assert_eq!(board.list_turn_runs(None, 1).unwrap().len(), 1);
        assert_eq!(board.list_turn_runs(None, -5).unwrap().len(), 0);

        // Verify receipt queries.
        let r1 = board
            .record_verify_receipt(
                &b1.id,
                "vfy_r1",
                "sha1",
                "tree1",
                true,
                false,
                &[],
                "verify/vfy_r1.log",
            )
            .unwrap();
        let r2 = board
            .record_verify_receipt(
                &b1.id,
                "vfy_r2",
                "sha2",
                "tree2",
                true,
                true,
                &[],
                "verify/vfy_r2.log",
            )
            .unwrap();
        // The caller-supplied ID is the one stored and pinned on the build.
        assert_eq!(r1.id, "vfy_r1");
        assert_eq!(r2.id, "vfy_r2");
        assert_eq!(r2.log_path, "verify/vfy_r2.log");
        assert_eq!(
            board
                .get_build_by_slug(&b1.slug)
                .unwrap()
                .unwrap()
                .verify_receipt_id
                .as_deref(),
            Some("vfy_r2")
        );
        assert_eq!(board.get_verify_receipt(&r1.id).unwrap().unwrap().id, r1.id);
        assert_eq!(board.get_receipt(&r2.id).unwrap().unwrap().id, r2.id);
        let listed = board.list_verify_receipts(&b1.id, 10).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, r2.id);
        assert_eq!(listed[1].id, r1.id);
        assert_eq!(board.list_verify_receipts(&b1.id, 1).unwrap().len(), 1);
        assert_eq!(board.list_verify_receipts(&b1.id, -1).unwrap().len(), 0);

        // Channels & unread/mention count queries.
        let channels = board.list_channels().unwrap();
        assert!(
            channels
                .iter()
                .any(|c| c.id == "general" && c.kind == "repo")
        );
        assert!(
            channels
                .iter()
                .any(|c| c.id == "alpha" && c.kind == "build")
        );

        let m1 = board
            .post_message("general", None, "director", "hello @user check this", &[])
            .unwrap();
        let _m2 = board
            .post_message("general", None, "user", "own message @user ignored", &[])
            .unwrap();
        let m3 = board
            .post_message("general", None, "lead:alpha", "regular update", &[])
            .unwrap();
        let _m4 = board
            .post_message("alpha", None, "lead:alpha", "ping @user and @director", &[])
            .unwrap();

        // Self messages excluded; @user mention counted using stored handle without '@'.
        assert_eq!(
            board.unread_count_for_channel("user", "#general").unwrap(),
            2
        );
        assert_eq!(board.unread_count_for_channel("user", "alpha").unwrap(), 1);

        let unreads = board.list_channel_unreads("user").unwrap();
        let general_unread = unreads.iter().find(|u| u.channel_id == "general").unwrap();
        assert_eq!(general_unread.unread_count, 2);
        assert_eq!(general_unread.mention_count, 1);
        assert_eq!(general_unread.latest_message_id, m3.id);

        let b_alpha = unreads.iter().find(|u| u.channel_id == "alpha").unwrap();
        assert_eq!(b_alpha.unread_count, 1);
        assert_eq!(b_alpha.mention_count, 1);

        // Advancing cursor reduces unread and mention counts.
        board.set_cursor("user", "general", m1.id).unwrap();
        assert_eq!(
            board.unread_count_for_channel("user", "general").unwrap(),
            1
        );
        let unreads_after = board.list_channel_unreads("user").unwrap();
        let gen_after = unreads_after
            .iter()
            .find(|u| u.channel_id == "general")
            .unwrap();
        assert_eq!(gen_after.unread_count, 1);
        assert_eq!(gen_after.mention_count, 0);
    }

    #[test]
    fn change_snapshot_detects_same_timestamp_field_edits_and_get_turn_runs_by_ids() {
        let (_dir, mut board) = temp_board();
        let build = board
            .create_build(
                "snap-test",
                None,
                "main-v2",
                "ab/snap-test",
                "/tmp/snap-test",
                Some("sha1"),
                10,
            )
            .unwrap();

        // Freeze updated_at to a fixed timestamp so we verify digest sensitivity independent of timestamps.
        let fixed_ts = "2026-12-03T12:00:00Z";
        board
            .conn()
            .execute(
                "UPDATE builds SET updated_at = ?1 WHERE id = ?2",
                params![fixed_ts, build.id],
            )
            .unwrap();

        let s0 = board.change_snapshot("user").unwrap();

        // Edit summary with identical updated_at -> builds_digest changes.
        board
            .conn()
            .execute(
                "UPDATE builds SET summary = 'Updated summary', updated_at = ?1 WHERE id = ?2",
                params![fixed_ts, build.id],
            )
            .unwrap();
        let s1 = board.change_snapshot("user").unwrap();
        assert_ne!(s0.builds_digest, s1.builds_digest);

        // Edit blocked_reason with identical updated_at -> builds_digest changes.
        board
            .conn()
            .execute(
                "UPDATE builds SET blocked_reason = 'waiting on review', updated_at = ?1 WHERE id = ?2",
                params![fixed_ts, build.id],
            )
            .unwrap();
        let s2 = board.change_snapshot("user").unwrap();
        assert_ne!(s1.builds_digest, s2.builds_digest);

        // Edit head_sha with identical updated_at -> builds_digest changes.
        board
            .conn()
            .execute(
                "UPDATE changes SET head_sha = 'sha2' WHERE build_id = (SELECT id FROM builds WHERE updated_at=?1 AND id=?2)",
                params![fixed_ts, build.id],
            )
            .unwrap();
        let s3 = board.change_snapshot("user").unwrap();
        assert_ne!(s2.builds_digest, s3.builds_digest);

        // Edit merge_approved_by with identical updated_at -> builds_digest changes.
        board
            .conn()
            .execute(
                "UPDATE changes SET merge_approved_by = 'director' WHERE build_id = (SELECT id FROM builds WHERE updated_at=?1 AND id=?2)",
                params![fixed_ts, build.id],
            )
            .unwrap();
        let s4 = board.change_snapshot("user").unwrap();
        assert_ne!(s3.builds_digest, s4.builds_digest);

        // Edit pinned_summary -> channels_digest changes.
        board
            .set_pinned_summary("snap-test", "Pinned rolling summary")
            .unwrap();
        let s5 = board.change_snapshot("user").unwrap();
        assert_ne!(s4.channels_digest, s5.channels_digest);

        // Turn run lifecycle -> turns_digest changes & get_turn_runs_by_ids resolves rows.
        let r1 = board
            .start_turn_run(
                Some("trn_snap_1"),
                "lead:snap-test",
                Some(&build.id),
                "claude",
                None,
                None,
            )
            .unwrap();
        let r2 = board
            .start_turn_run(
                Some("trn_snap_2"),
                "coder:snap-test",
                Some(&build.id),
                "codex",
                Some("o3"),
                None,
            )
            .unwrap();
        let s6 = board.change_snapshot("user").unwrap();
        assert_ne!(s5.turns_digest, s6.turns_digest);

        board
            .finish_turn_run(&r1.id, Some(0), 250, None, None)
            .unwrap();
        let s7 = board.change_snapshot("user").unwrap();
        assert_ne!(s6.turns_digest, s7.turns_digest);

        let fetched = board
            .get_turn_runs_by_ids(&[r2.id.clone(), "trn_nonexistent".to_string(), r1.id.clone()])
            .unwrap();
        assert_eq!(fetched.len(), 2);
        let ids: HashSet<String> = fetched.iter().map(|r| r.id.clone()).collect();
        assert!(ids.contains(&r1.id));
        assert!(ids.contains(&r2.id));
        assert!(board.get_turn_runs_by_ids(&[]).unwrap().is_empty());
    }

    #[test]
    fn integration_branch_queries_and_verify_invalidation() {
        let (_dir, mut board) = temp_board();
        let parent = board
            .create_build(
                "parent-int",
                None,
                "main-v2",
                "ab/parent-int",
                "/tmp/parent-int",
                Some("sha_p0"),
                20,
            )
            .unwrap();
        let c1 = board
            .create_build(
                "child-b",
                None,
                "ab/parent-int",
                "ab/child-b",
                "/tmp/child-b",
                Some("sha_c1"),
                20,
            )
            .unwrap();
        let c2 = board
            .create_build(
                "child-a",
                None,
                "ab/parent-int",
                "ab/child-a",
                "/tmp/child-a",
                Some("sha_c2"),
                20,
            )
            .unwrap();
        let c3 = board
            .create_build(
                "child-c",
                None,
                "ab/parent-int",
                "ab/child-c",
                "/tmp/child-c",
                Some("sha_c3"),
                20,
            )
            .unwrap();

        // get_active_build_by_branch matches active parent and honors exclude_build_id.
        let found = board
            .get_active_build_by_branch("ab/parent-int", Some(&c1.id))
            .unwrap()
            .unwrap();
        assert_eq!(found.id, parent.id);
        assert!(
            board
                .get_active_build_by_branch("ab/parent-int", Some(&parent.id))
                .unwrap()
                .is_none()
        );

        // list_active_children_for_branch returns deterministic slug order and excludes aborted/merged.
        let active = board
            .list_active_children_for_branch("ab/parent-int", &parent.id)
            .unwrap();
        let slugs: Vec<&str> = active.iter().map(|b| b.slug.as_str()).collect();
        assert_eq!(slugs, vec!["child-a", "child-b", "child-c"]);

        board
            .abort_build(&c3.slug, "director", Some("dropped"))
            .unwrap();
        let active_after_abort = board
            .list_active_children_for_branch("ab/parent-int", &parent.id)
            .unwrap();
        let slugs_after_abort: Vec<&str> =
            active_after_abort.iter().map(|b| b.slug.as_str()).collect();
        assert_eq!(slugs_after_abort, vec!["child-a", "child-b"]);

        // Give parent a clean passing receipt on sha_p0 and mark ready_to_merge.
        board
            .record_verify_receipt(
                &parent.id,
                "vfy_p0",
                "sha_p0",
                "tree_p0",
                true,
                true,
                &[],
                "v.log",
            )
            .unwrap();
        board
            .update_build_fields(
                &parent.slug,
                Some("ready_to_merge"),
                Some("merging"),
                None,
                None,
                None,
            )
            .unwrap();

        // Same SHA -> does NOT invalidate verify_status.
        let noop_update = board
            .record_integration_child_merged(&parent.id, "sha_p0")
            .unwrap();
        assert!(!noop_update.verify_invalidated);
        assert_eq!(noop_update.parent.verify_status.as_deref(), Some("passed"));
        assert_eq!(noop_update.parent.status, "ready_to_merge");

        // Mark child-a merged and advance parent HEAD -> invalidates passed receipt, resets ready_to_merge -> active,
        // and excludes aborted child-c from total_children (1/2).
        board
            .mark_build_merged(&c2.id, "director", "sha_p1")
            .unwrap();
        let landing1 = board
            .record_integration_child_merged(&parent.id, "sha_p1")
            .unwrap();
        assert!(landing1.verify_invalidated);
        assert_eq!(landing1.previous_verify_status, "passed");
        assert_eq!(landing1.parent.head_sha.as_deref(), Some("sha_p1"));
        assert_eq!(landing1.parent.verify_status.as_deref(), Some("none"));
        assert_eq!(landing1.parent.verify_sha, None);
        assert_eq!(landing1.parent.verify_receipt_id, None);
        assert_eq!(landing1.parent.status, "active");
        assert_eq!(landing1.landed_children, 1);
        assert_eq!(landing1.total_children, 2);
        assert_eq!(landing1.active_children, vec!["child-b".to_string()]);

        // Stale `failed` or `dirty` verify status is ALSO invalidated on new SHA.
        board
            .record_verify_receipt(
                &parent.id,
                "vfy_p1",
                "sha_p1",
                "tree_p1",
                true,
                false,
                &[],
                "v2.log",
            )
            .unwrap();
        board
            .mark_build_merged(&c1.id, "director", "sha_p2")
            .unwrap();
        let landing2 = board
            .record_integration_child_merged(&parent.id, "sha_p2")
            .unwrap();
        assert!(landing2.verify_invalidated);
        assert_eq!(landing2.previous_verify_status, "failed");
        assert_eq!(landing2.parent.verify_status.as_deref(), Some("none"));
        assert_eq!(landing2.parent.verify_sha, None);
        assert_eq!(landing2.landed_children, 2);
        assert_eq!(landing2.total_children, 2);
        assert!(landing2.active_children.is_empty());

        // Merged parent is no longer returned by get_active_build_by_branch.
        board
            .mark_build_merged(&parent.id, "director", "sha_main")
            .unwrap();
        assert!(
            board
                .get_active_build_by_branch("ab/parent-int", None)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn clear_pinned_summary_resets_column_updates_digest_and_errors_on_unknown_channel() {
        let (_dir, mut board) = temp_board();
        let snap0 = board.change_snapshot("user").unwrap();

        board
            .set_pinned_summary("general", "NEEDS YOUR INPUT\n1. Check API")
            .unwrap();
        assert_eq!(
            board
                .get_channel("general")
                .unwrap()
                .unwrap()
                .pinned_summary
                .as_deref(),
            Some("NEEDS YOUR INPUT\n1. Check API")
        );
        let snap1 = board.change_snapshot("user").unwrap();
        assert_ne!(snap0.channels_digest, snap1.channels_digest);

        board.clear_pinned_summary("general").unwrap();
        assert_eq!(
            board
                .get_channel("general")
                .unwrap()
                .unwrap()
                .pinned_summary,
            None
        );
        let snap2 = board.change_snapshot("user").unwrap();
        assert_ne!(snap1.channels_digest, snap2.channels_digest);
        assert_eq!(snap0.channels_digest, snap2.channels_digest);

        let err = board
            .clear_pinned_summary("nonexistent-channel")
            .unwrap_err();
        assert!(err.to_string().contains("channel not found"));
    }

    #[test]
    fn extract_mention_token_matches_parse_mentions_parity() {
        assert_eq!(extract_mention_token("(@user),"), Some((1..6, "user")));
        assert_eq!(
            extract_mention_token("@director:"),
            Some((0..9, "director"))
        );
        assert_eq!(
            extract_mention_token("@lead:t-103-webhook:"),
            Some((0..19, "lead:t-103-webhook"))
        );
        // External handles (ADR 019): interior `.` allowed, trailing punctuation trimmed.
        assert_eq!(
            extract_mention_token("@external:my.bot"),
            Some((0..16, "external:my.bot"))
        );
        assert_eq!(
            extract_mention_token("@external:my.bot."),
            Some((0..16, "external:my.bot"))
        );
        assert_eq!(
            extract_mention_token("(@external:my.bot),"),
            Some((1..17, "external:my.bot"))
        );
        assert_eq!(
            extract_mention_token("@external:Claude"),
            Some((0..16, "external:Claude"))
        );
        assert_eq!(extract_mention_token("@external"), Some((0..9, "external")));
        assert_eq!(
            extract_mention_token("@external."),
            Some((0..9, "external"))
        );
        // Every other handle parses exactly as before.
        assert_eq!(extract_mention_token("@director"), Some((0..9, "director")));
        assert_eq!(
            extract_mention_token("@director."),
            Some((0..9, "director"))
        );
        assert_eq!(extract_mention_token("@lead"), Some((0..5, "lead")));
        let long_name = format!("@external:{}", "a".repeat(49));
        for invalid in [
            "@director.foo",
            "@lead:x.y",
            "@external:",
            "@external:.",
            "(@external:)",
            "@external:_x",
            "@external:.x",
            "@external:a:b",
            "@external:a/b",
            "@external:é",
            long_name.as_str(),
        ] {
            assert_eq!(
                extract_mention_token(invalid),
                None,
                "expected None for `{invalid}`"
            );
            assert!(
                parse_mentions(invalid).is_empty(),
                "expected parse_mentions empty for `{invalid}`"
            );
        }
        assert!(parse_mentions("see `@external:x` here").is_empty());
        assert_eq!(
            parse_mentions("@external:my.bot. and @external:Claude, @external"),
            vec!["external:my.bot", "external:Claude", "external"]
        );
        let max_name = format!("@external:{}", "a".repeat(48));
        assert_eq!(parse_mentions(&max_name).len(), 1);
        for invalid in [
            "@bad/slug",
            "@lead's",
            "@lead—see",
            "user@example.com",
            "@",
            "@.",
            "...",
        ] {
            assert_eq!(
                extract_mention_token(invalid),
                None,
                "expected None for `{invalid}`"
            );
            assert!(
                parse_mentions(invalid).is_empty(),
                "expected parse_mentions empty for `{invalid}`"
            );
        }
    }

    fn seed_legacy_pre_t23_db(db_path: &std::path::Path) {
        let conn = rusqlite::Connection::open(db_path).expect("open legacy db");
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE tickets (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                body TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL CHECK (status IN ('triage', 'ready', 'in_progress', 'done', 'closed')),
                target_branch TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE builds (
                id TEXT PRIMARY KEY,
                slug TEXT NOT NULL UNIQUE,
                ticket_id TEXT REFERENCES tickets(id),
                target_branch TEXT NOT NULL,
                branch TEXT NOT NULL,
                worktree_path TEXT NOT NULL,
                status TEXT NOT NULL CHECK (status IN ('active', 'waiting', 'blocked', 'ready_to_merge', 'merged', 'aborted')),
                stage TEXT NOT NULL,
                summary TEXT NOT NULL DEFAULT '',
                head_sha TEXT,
                verify_receipt_id TEXT,
                verify_sha TEXT,
                verify_status TEXT NOT NULL DEFAULT 'none' CHECK (verify_status IN ('none', 'passed', 'failed', 'dirty')),
                blocked_reason TEXT,
                turns_used INTEGER NOT NULL DEFAULT 0,
                turns_budget INTEGER NOT NULL,
                merge_approved_by TEXT,
                merge_approved_sha TEXT,
                merge_approved_at TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE counters (
                name TEXT PRIMARY KEY,
                value INTEGER NOT NULL
            );
            INSERT INTO counters (name, value) VALUES ('ticket', 2);
            INSERT INTO tickets (id, title, body, status, target_branch, created_at, updated_at)
            VALUES
                ('T-1', 'Legacy active ticket', 'Body 1', 'in_progress', 'main-v2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                ('T-2', 'Legacy ready ticket', 'Body 2', 'ready', 'main-v2', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
            INSERT INTO builds (
                id, slug, ticket_id, target_branch, branch, worktree_path,
                status, stage, summary, verify_status, turns_used, turns_budget, created_at, updated_at
            ) VALUES (
                'bld_legacy1', 'legacy-build', 'T-1', 'main-v2', 'ab/legacy-build', '/tmp/legacy-build',
                'active', 'coding', 'In flight', 'none', 1, 20, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
            );
            "#,
        )
        .expect("seed legacy pre-T-23 schema");
    }

    #[test]
    fn legacy_tickets_table_migrates_online_preserving_rows_and_build_fks() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("board.db");
        seed_legacy_pre_t23_db(&db);

        let mut board = Board::open_with_checkouts(&db, false, &[crate::board::changes::fixture()])
            .expect("migrate legacy db");

        // PRAGMA foreign_keys must be restored to ON after migration.
        let fk_on: i64 = board
            .conn()
            .pragma_query_value(None, "foreign_keys", |r| r.get(0))
            .unwrap();
        assert_eq!(fk_on, 1);

        // Existing rows preserved with canonical defaults.
        let t1 = board.get_ticket("T-1").unwrap().expect("T-1 preserved");
        assert_eq!(t1.title, "Legacy active ticket");
        assert_eq!(t1.status, "in_progress");
        assert_eq!(t1.priority, "normal");
        assert_eq!(t1.kind, "work");
        assert_eq!(t1.source, "local");
        assert!(t1.labels.is_empty());
        assert!(t1.assignees.is_empty());
        assert!(t1.blocked_by.is_empty());
        assert!(t1.blockers_resolved);
        assert!(t1.unresolved_blockers.is_empty());
        assert_eq!(t1.parent_id, None);
        assert_eq!(t1.external_url, None);

        // Linked build preserved and `builds` DDL still references `tickets(id)` (not `tickets_old`).
        let b = board
            .get_build_by_slug("legacy-build")
            .unwrap()
            .expect("legacy build preserved");
        assert_eq!(b.ticket_id.as_deref(), Some("T-1"));
        let builds_ddl: String = board
            .conn()
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'builds'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            builds_ddl.contains("REFERENCES tickets(id)"),
            "builds FK DDL corrupted: {builds_ddl}"
        );
        assert!(!builds_ddl.contains("tickets_old"));

        // New `icebox` status now allowed on migrated DB.
        let t3 = board
            .create_ticket("Parked idea", "Later", "icebox", "main-v2")
            .unwrap();
        assert_eq!(t3.id, "T-3");
        assert_eq!(t3.status, "icebox");

        // Repeated opens are idempotent.
        drop(board);
        let board2 = Board::open_with_checkouts(&db, false, &[crate::board::changes::fixture()])
            .expect("idempotent reopen");
        assert_eq!(board2.list_tickets(None).unwrap().len(), 3);
    }

    #[test]
    fn fresh_and_migrated_tickets_schemas_are_identical() {
        let dir = TempDir::new().unwrap();
        let fresh_db = dir.path().join("fresh.db");
        let legacy_db = dir.path().join("legacy.db");
        seed_legacy_pre_t23_db(&legacy_db);

        let fresh =
            Board::open_with_checkouts(&fresh_db, false, &[crate::board::changes::fixture()])
                .unwrap();
        let migrated =
            Board::open_with_checkouts(&legacy_db, false, &[crate::board::changes::fixture()])
                .unwrap();

        let table_info = |b: &Board| -> Vec<(String, String, i64, Option<String>, i64)> {
            let mut stmt = b.conn().prepare("PRAGMA table_info(tickets)").unwrap();
            stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        };
        assert_eq!(table_info(&fresh), table_info(&migrated));

        let normalized_ddl = |b: &Board| -> String {
            let sql: String = b
                .conn()
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'tickets'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            sql.replace("CREATE TABLE \"tickets\"", "CREATE TABLE tickets")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        assert_eq!(normalized_ddl(&fresh), normalized_ddl(&migrated));

        let index_names = |b: &Board| -> Vec<String> {
            let mut stmt = b.conn().prepare("PRAGMA index_list(tickets)").unwrap();
            let mut names: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            names.sort();
            names
        };
        assert_eq!(index_names(&fresh), index_names(&migrated));
        assert!(
            index_names(&migrated)
                .iter()
                .any(|n| n == "idx_tickets_parent_id"),
            "missing idx_tickets_parent_id: {:?}",
            index_names(&migrated)
        );

        // CHECK constraints enforced identically on both fresh and migrated DBs.
        for b in [&fresh, &migrated] {
            assert!(
                b.conn()
                    .execute(
                        "INSERT INTO tickets (id, title, body, status, target_branch, created_at, updated_at)
                         VALUES ('BAD-S', 'x', '', 'bogus', 'main', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                        [],
                    )
                    .is_err()
            );
            assert!(
                b.conn()
                    .execute(
                        "INSERT INTO tickets (id, title, body, status, target_branch, priority, created_at, updated_at)
                         VALUES ('BAD-P', 'x', '', 'ready', 'main', 'critical', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                        [],
                    )
                    .is_err()
            );
            assert!(
                b.conn()
                    .execute(
                        "INSERT INTO tickets (id, title, body, status, target_branch, kind, created_at, updated_at)
                         VALUES ('BAD-K', 'x', '', 'ready', 'main', 'epic', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                        [],
                    )
                    .is_err()
            );
        }
    }

    #[test]
    fn simultaneous_legacy_tickets_migration_is_race_free() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("board.db");
        seed_legacy_pre_t23_db(&db);

        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let db_path = db.clone();
            let b = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                b.wait();
                let board = Board::open_with_checkouts(
                    &db_path,
                    false,
                    &[crate::board::changes::fixture()],
                )
                .expect("concurrent open_and_init");
                assert_eq!(board.list_tickets(None).unwrap().len(), 2);
                assert!(board.get_build_by_slug("legacy-build").unwrap().is_some());
            }));
        }
        for h in handles {
            h.join().expect("thread succeeded");
        }
    }

    #[test]
    fn local_ticket_metadata_priority_labels_assignees_and_digest() {
        let (_dir, mut board) = temp_board();
        let t = board
            .create_ticket_with_options(
                "Metadata ticket",
                "Spec",
                "ready",
                "main-v2",
                &CreateTicketOptions {
                    labels: vec!["Backend".into(), "backend".into(), "API".into()],
                    priority: Some("high".into()),
                    assignees: vec!["Alice".into(), "alice".into()],
                    ..CreateTicketOptions::default()
                },
            )
            .unwrap();
        assert_eq!(t.labels, vec!["Backend", "API"]);
        assert_eq!(t.priority, "high");
        assert_eq!(t.assignees, vec!["Alice"]);
        assert_eq!(t.kind, "work");
        assert_eq!(t.source, "local");

        let d0 = board.change_snapshot("user").unwrap().tickets_digest;

        board
            .update_ticket_with_options(
                &t.id,
                &UpdateTicketOptions {
                    priority: Some("urgent".into()),
                    ..UpdateTicketOptions::default()
                },
            )
            .unwrap();
        let d1 = board.change_snapshot("user").unwrap().tickets_digest;
        assert_ne!(d0, d1);

        board
            .update_ticket_with_options(
                &t.id,
                &UpdateTicketOptions {
                    labels: Some(vec!["ops".into()]),
                    ..UpdateTicketOptions::default()
                },
            )
            .unwrap();
        let d2 = board.change_snapshot("user").unwrap().tickets_digest;
        assert_ne!(d1, d2);

        board
            .update_ticket_with_options(
                &t.id,
                &UpdateTicketOptions {
                    assignees: Some(vec!["bob".into()]),
                    ..UpdateTicketOptions::default()
                },
            )
            .unwrap();
        let d3 = board.change_snapshot("user").unwrap().tickets_digest;
        assert_ne!(d2, d3);

        board
            .update_ticket_with_options(
                &t.id,
                &UpdateTicketOptions {
                    kind: Some("node".into()),
                    ..UpdateTicketOptions::default()
                },
            )
            .unwrap();
        let d4 = board.change_snapshot("user").unwrap().tickets_digest;
        assert_ne!(d3, d4);

        board
            .update_ticket_with_options(
                &t.id,
                &UpdateTicketOptions {
                    external_url: Some(Some("https://example.com/t/1".into())),
                    ..UpdateTicketOptions::default()
                },
            )
            .unwrap();
        let d5 = board.change_snapshot("user").unwrap().tickets_digest;
        assert_ne!(d4, d5);
    }

    #[test]
    fn local_ticket_blockers_resolution_cycles_and_reopen() {
        let (_dir, mut board) = temp_board();
        let t1 = board
            .create_ticket("Blocker 1", "", "ready", "main-v2")
            .unwrap();
        let t2 = board
            .create_ticket("Dependent 2", "", "ready", "main-v2")
            .unwrap();
        let t3 = board
            .create_ticket("Downstream 3", "", "ready", "main-v2")
            .unwrap();

        // Create tickets up to T-10 so we verify T-1 never substring-matches T-10.
        for i in 4..=10 {
            let _ = board
                .create_ticket(&format!("Filler {i}"), "", "triage", "main-v2")
                .unwrap();
        }
        let t10 = board.get_ticket("T-10").unwrap().unwrap();
        let t_on_10 = board
            .create_ticket_with_options(
                "Depends only on T-10",
                "",
                "ready",
                "main-v2",
                &CreateTicketOptions {
                    blocked_by: vec![t10.id.clone()],
                    ..CreateTicketOptions::default()
                },
            )
            .unwrap();
        assert!(!t_on_10.blockers_resolved);

        // Self-block & missing blocker rejected.
        assert!(board.add_ticket_blocker(&t1.id, &t1.id).is_err());
        assert!(board.add_ticket_blocker(&t1.id, "T-999").is_err());

        // T-2 blocked by T-1; idempotent add.
        let t2_b = board.add_ticket_blocker(&t2.id, &t1.id).unwrap();
        assert_eq!(t2_b.blocked_by, vec!["T-1"]);
        assert!(!t2_b.blockers_resolved);
        assert_eq!(t2_b.unresolved_blockers, vec!["T-1"]);
        let t2_b2 = board.add_ticket_blocker(&t2.id, &t1.id).unwrap();
        assert_eq!(t2_b2.blocked_by, vec!["T-1"]);

        // 2-node cycle (T-1 blocked by T-2) rejected.
        let cyc2 = board.add_ticket_blocker(&t1.id, &t2.id).unwrap_err();
        assert!(cyc2.to_string().contains("cycle"));

        // 3-node cycle (T-3 blocked by T-2, then T-1 blocked by T-3) rejected.
        board.add_ticket_blocker(&t3.id, &t2.id).unwrap();
        let cyc3 = board.add_ticket_blocker(&t1.id, &t3.id).unwrap_err();
        assert!(cyc3.to_string().contains("cycle"));

        // Non-`done` statuses (`closed`, `icebox`, `triage`, `in_progress`) do NOT resolve T-2.
        for st in ["icebox", "triage", "in_progress", "closed"] {
            let outcome = board
                .update_ticket_with_options(
                    &t1.id,
                    &UpdateTicketOptions {
                        status: Some(st.into()),
                        ..UpdateTicketOptions::default()
                    },
                )
                .unwrap();
            assert!(outcome.newly_unblocked.is_empty());
            let cur = board.get_ticket(&t2.id).unwrap().unwrap();
            assert!(
                !cur.blockers_resolved,
                "status `{st}` must not resolve blocker"
            );
        }

        // Transitioning T-1 -> done resolves T-2 and does NOT touch T-10 dependent.
        let done_out = board
            .update_ticket_with_options(
                &t1.id,
                &UpdateTicketOptions {
                    status: Some("done".into()),
                    ..UpdateTicketOptions::default()
                },
            )
            .unwrap();
        assert_eq!(done_out.newly_unblocked.len(), 1);
        assert_eq!(done_out.newly_unblocked[0].id, t2.id);
        let t2_resolved = board.get_ticket(&t2.id).unwrap().unwrap();
        assert!(t2_resolved.blockers_resolved);
        assert!(t2_resolved.unresolved_blockers.is_empty());
        assert!(
            !board
                .get_ticket(&t_on_10.id)
                .unwrap()
                .unwrap()
                .blockers_resolved
        );

        // Reopening T-1 (done -> ready) un-resolves T-2.
        board
            .update_ticket(&t1.id, None, None, Some("ready"), None)
            .unwrap();
        let t2_reblocked = board.get_ticket(&t2.id).unwrap().unwrap();
        assert!(!t2_reblocked.blockers_resolved);
        assert_eq!(t2_reblocked.unresolved_blockers, vec!["T-1"]);

        // Removing blocker (idempotent) resolves T-2.
        let t2_unblocked = board.remove_ticket_blocker(&t2.id, &t1.id).unwrap();
        assert!(t2_unblocked.blocked_by.is_empty());
        assert!(t2_unblocked.blockers_resolved);
        let t2_unblocked2 = board.remove_ticket_blocker(&t2.id, &t1.id).unwrap();
        assert!(t2_unblocked2.blockers_resolved);

        // mark_build_merged_with_unblocked transitions T-2 -> done and unblocks T-3 in same tx.
        let b2 = board
            .create_build(
                "build-t2",
                Some(&t2.id),
                "main-v2",
                "ab/build-t2",
                "/tmp/build-t2",
                None,
                10,
            )
            .unwrap();
        let merge_out = board
            .mark_build_merged_with_unblocked(&b2.id, "director", "deadbeef")
            .unwrap();
        assert_eq!(merge_out.build.status, "merged");
        assert_eq!(merge_out.newly_unblocked.len(), 1);
        assert_eq!(merge_out.newly_unblocked[0].id, t3.id);
        assert!(board.get_ticket(&t3.id).unwrap().unwrap().blockers_resolved);
    }

    #[test]
    fn local_ticket_integration_tree_validation() {
        let (_dir, mut board) = temp_board();
        let node_a = board
            .create_ticket_with_options(
                "Node A",
                "",
                "ready",
                "main-v2",
                &CreateTicketOptions {
                    kind: Some("node".into()),
                    ..CreateTicketOptions::default()
                },
            )
            .unwrap();
        let node_b = board
            .create_ticket_with_options(
                "Node B",
                "",
                "ready",
                "main-v2",
                &CreateTicketOptions {
                    kind: Some("node".into()),
                    parent_id: Some(node_a.id.clone()),
                    ..CreateTicketOptions::default()
                },
            )
            .unwrap();
        let node_c = board
            .create_ticket_with_options(
                "Node C",
                "",
                "ready",
                "main-v2",
                &CreateTicketOptions {
                    kind: Some("node".into()),
                    parent_id: Some(node_b.id.clone()),
                    ..CreateTicketOptions::default()
                },
            )
            .unwrap();
        let work = board
            .create_ticket("Work item", "", "ready", "main-v2")
            .unwrap();

        // Missing parent, non-node parent, self-parent, 2-node & 3-node cycles all rejected.
        assert!(
            board
                .create_ticket_with_options(
                    "Bad missing",
                    "",
                    "ready",
                    "main-v2",
                    &CreateTicketOptions {
                        parent_id: Some("T-999".into()),
                        ..CreateTicketOptions::default()
                    },
                )
                .is_err()
        );
        assert!(
            board
                .create_ticket_with_options(
                    "Bad work parent",
                    "",
                    "ready",
                    "main-v2",
                    &CreateTicketOptions {
                        parent_id: Some(work.id.clone()),
                        ..CreateTicketOptions::default()
                    },
                )
                .is_err()
        );
        assert!(
            board
                .update_ticket_with_options(
                    &node_a.id,
                    &UpdateTicketOptions {
                        parent_id: Some(Some(node_a.id.clone())),
                        ..UpdateTicketOptions::default()
                    },
                )
                .is_err()
        );
        // 2-node cycle: A -> B -> A
        assert!(
            board
                .update_ticket_with_options(
                    &node_a.id,
                    &UpdateTicketOptions {
                        parent_id: Some(Some(node_b.id.clone())),
                        ..UpdateTicketOptions::default()
                    },
                )
                .is_err()
        );
        // 3-node cycle: A -> C -> B -> A
        assert!(
            board
                .update_ticket_with_options(
                    &node_a.id,
                    &UpdateTicketOptions {
                        parent_id: Some(Some(node_c.id.clone())),
                        ..UpdateTicketOptions::default()
                    },
                )
                .is_err()
        );

        // Demoting node_b while node_c references it fails naming node_c.
        let demote_err = board
            .update_ticket_with_options(
                &node_b.id,
                &UpdateTicketOptions {
                    kind: Some("work".into()),
                    ..UpdateTicketOptions::default()
                },
            )
            .unwrap_err();
        assert!(demote_err.to_string().contains(&node_c.id));

        // Clearing node_c's parent allows demoting node_b -> work.
        board
            .update_ticket_with_options(
                &node_c.id,
                &UpdateTicketOptions {
                    parent_id: Some(None),
                    ..UpdateTicketOptions::default()
                },
            )
            .unwrap();
        let demoted = board
            .update_ticket_with_options(
                &node_b.id,
                &UpdateTicketOptions {
                    kind: Some("work".into()),
                    ..UpdateTicketOptions::default()
                },
            )
            .unwrap();
        assert_eq!(demoted.ticket.kind, "work");
    }

    #[test]
    fn mirrored_ticket_upsert_and_remove() {
        let (_dir, mut board) = temp_board();
        let local = board
            .create_ticket("Local ticket", "Body", "ready", "main-v2")
            .unwrap();

        let mirror = Ticket {
            id: "#42".to_string(),
            title: "GitHub Issue 42".to_string(),
            body: "Issue spec".to_string(),
            status: "ready".to_string(),
            target_branch: "main-v2".to_string(),
            labels: vec!["autobuild".into(), "backend".into()],
            priority: "high".to_string(),
            assignees: vec!["octocat".into()],
            blocked_by: vec!["other/repo#7".into()],
            blockers_resolved: false,
            unresolved_blockers: vec!["other/repo#7".into()],
            kind: "work".to_string(),
            parent_id: Some("#10".into()),
            external_url: Some("https://github.com/org/repo/issues/42".into()),
            source: "github".to_string(),
            created_at: "2026-12-01T00:00:00Z".to_string(),
            updated_at: "2026-12-01T00:00:00Z".to_string(),
        };

        // Verbatim upsert succeeds even with foreign parent_id & blockers not in DB.
        let stored = board.upsert_mirrored_ticket(&mirror).unwrap();
        assert_eq!(stored, mirror);

        // Update in place.
        let mut updated_mirror = mirror.clone();
        updated_mirror.status = "icebox".to_string();
        updated_mirror.blockers_resolved = true;
        updated_mirror.unresolved_blockers.clear();
        let stored2 = board.upsert_mirrored_ticket(&updated_mirror).unwrap();
        assert_eq!(stored2, updated_mirror);

        // Rejects source == "local".
        let mut bad_local = mirror.clone();
        bad_local.id = "#99".to_string();
        bad_local.source = "local".to_string();
        assert!(board.upsert_mirrored_ticket(&bad_local).is_err());

        // Refuses to overwrite existing local ticket even with non-local source.
        let mut overwrite_local = mirror.clone();
        overwrite_local.id = local.id.clone();
        assert!(board.upsert_mirrored_ticket(&overwrite_local).is_err());

        // Refuses to remove local ticket via remove_mirrored_ticket.
        assert!(board.remove_mirrored_ticket(&local.id).is_err());

        // Missing ID returns Ok(false).
        assert!(!board.remove_mirrored_ticket("#999").unwrap());

        // Referenced mirrored ticket cannot be removed while build references it.
        board
            .create_build(
                "gh-42",
                Some("#42"),
                "main-v2",
                "ab/gh-42",
                "/tmp/gh-42",
                None,
                10,
            )
            .unwrap();
        let ref_err = board.remove_mirrored_ticket("#42").unwrap_err();
        assert!(ref_err.to_string().contains("gh-42"));

        // Unreferenced mirrored ticket removes cleanly.
        let mut mirror2 = mirror.clone();
        mirror2.id = "#43".to_string();
        board.upsert_mirrored_ticket(&mirror2).unwrap();
        assert!(board.remove_mirrored_ticket("#43").unwrap());
        assert!(board.get_ticket("#43").unwrap().is_none());
    }

    fn sample_mirrored_ticket(id: &str, status: &str, updated_at: &str) -> Ticket {
        Ticket {
            id: id.to_string(),
            title: format!("Ticket {id}"),
            body: "Spec".to_string(),
            status: status.to_string(),
            target_branch: "main-v2".to_string(),
            labels: vec!["ready-gate".to_string()],
            priority: "normal".to_string(),
            assignees: vec!["alice".to_string()],
            blocked_by: Vec::new(),
            blockers_resolved: true,
            unresolved_blockers: Vec::new(),
            kind: "work".to_string(),
            parent_id: None,
            external_url: Some(format!("https://example.test/issues/{id}")),
            source: "github".to_string(),
            created_at: "2026-12-01T00:00:00Z".to_string(),
            updated_at: updated_at.to_string(),
        }
    }

    #[test]
    fn snapshot_removal_and_stale_events_are_scoped_to_the_tracker() -> Result<()> {
        let dir = TempDir::new()?;
        let mut b = Board::open_and_init(&dir.path().join("board.db"))?;
        let cfg = |name: &str| TicketsConfig {
            source: "github".into(),
            github: crate::config::GitHubTicketsConfig {
                repo: Some(format!("org/{name}")),
                ..Default::default()
            },
            project_lead: Some("director".into()),
            ..Default::default()
        };
        let shop = cfg("shop");
        let docs = cfg("docs");
        let ticket = sample_mirrored_ticket("#25", "ready", "2026-12-02T00:00:00Z");
        for c in [&shop, &docs] {
            b.bind_tracker(c, true)?;
            let first = b.reconcile_mirrored_snapshot(std::slice::from_ref(&ticket), &[], c)?;
            assert_eq!(first.announced_ids.len(), 1);
            let again = b.apply_mirrored_ticket_upsert(&ticket, c, "system")?;
            assert!(!again.intake_announced);
            let stale = sample_mirrored_ticket("#25", "closed", "2026-12-01T00:00:00Z");
            assert!(
                b.apply_mirrored_ticket_upsert(&stale, c, "system")?
                    .skipped_stale
            );
        }
        assert_eq!(b.reconcile_mirrored_snapshot(&[], &[], &docs)?.pruned, 1);
        assert!(b.list_tickets(None)?.is_empty());
        b.bind_tracker(&shop, true)?;
        assert_eq!(b.list_tickets(Some("ready"))?.len(), 1);
        b.apply_mirrored_ticket_removed("#25")?;
        assert!(b.list_tickets(None)?.is_empty());
        Ok(())
    }

    #[test]
    fn migration_backfills_intake_announcements_and_handles_missing_ready_label() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("board.db");

        // Create a pre-T-24 DB (missing `ticket_intake_announcements`) with tickets covering
        // all backfill states, then drop the table to simulate pre-T-24 upgrade.
        {
            let mut board = Board::open_and_init(&db_path).unwrap();
            // T-1: ready, unblocked, unleased, HAS ready label
            board
                .create_ticket_with_options(
                    "Pre-upgrade ready with label",
                    "",
                    "ready",
                    "main-v2",
                    &CreateTicketOptions {
                        labels: vec!["autobuild-ready".into()],
                        ..CreateTicketOptions::default()
                    },
                )
                .unwrap();
            // T-2: blocker (triage)
            let blocker = board
                .create_ticket("Blocker", "", "triage", "main-v2")
                .unwrap();
            // T-3: ready, BLOCKED by T-2
            board
                .create_ticket_with_options(
                    "Pre-upgrade blocked ready",
                    "",
                    "ready",
                    "main-v2",
                    &CreateTicketOptions {
                        labels: vec!["autobuild-ready".into()],
                        blocked_by: vec![blocker.id.clone()],
                        ..CreateTicketOptions::default()
                    },
                )
                .unwrap();
            // T-4: ready, unblocked, actively LEASED
            let leased = board
                .create_ticket_with_options(
                    "Pre-upgrade leased ready",
                    "",
                    "ready",
                    "main-v2",
                    &CreateTicketOptions {
                        labels: vec!["autobuild-ready".into()],
                        ..CreateTicketOptions::default()
                    },
                )
                .unwrap();
            assert!(
                board
                    .acquire_lease(&format!("ticket:{}", leased.id), "build:x", 3600)
                    .unwrap()
            );
            // T-5: ready, unblocked, unleased, MISSING required `ready_label` (Note 1 test)
            board
                .create_ticket("Pre-upgrade missing label", "", "ready", "main-v2")
                .unwrap();

            // Simulate pre-T-24 database state by dropping the new table.
            board
                .conn()
                .execute("DROP TABLE ticket_intake_announcements", [])
                .unwrap();
        }

        // Re-opening runs online migration and backfills unblocked unleased `ready` rows.
        let mut board = Board::open_and_init(&db_path).unwrap();
        let backfilled: HashSet<String> = {
            let mut stmt = board
                .conn()
                .prepare("SELECT ticket_id FROM ticket_intake_announcements")
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<HashSet<_>>>()
                .unwrap()
        };
        assert!(backfilled.contains("T-1"));
        assert!(!backfilled.contains("T-2"));
        assert!(!backfilled.contains("T-3"));
        assert!(!backfilled.contains("T-4"));
        assert!(backfilled.contains("T-5"));

        let cfg = TicketsConfig {
            ready_labels: vec!["autobuild-ready".to_string()],
            ..TicketsConfig::default()
        };

        // Editing pre-existing eligible ready ticket T-1 must NOT post to #intake.
        let t1 = board.get_ticket("T-1").unwrap().unwrap();
        assert!(
            !board
                .sync_intake_announcement(&t1, true, Some(true), "user", true)
                .unwrap()
        );
        assert!(
            board
                .read_messages(Some("intake"), None, None, 20)
                .unwrap()
                .is_empty()
        );

        // Unblocking pre-existing blocked ready ticket T-3 MUST post once.
        let (t3_updated, t3_prev) = board
            .remove_ticket_blocker_returning_previous("T-3", "T-2")
            .unwrap();
        let t3_was = is_ticket_ready_eligible_fields(&t3_prev, &cfg);
        let t3_now = is_ticket_ready_eligible_fields(&t3_updated, &cfg);
        assert!(!t3_was && t3_now);
        assert!(
            board
                .sync_intake_announcement(&t3_updated, t3_now, Some(t3_was), "user", true)
                .unwrap()
        );

        // Note 1: T-5 was backfilled despite missing `autobuild-ready`; updating it to add
        // `autobuild-ready` transitions ineligible -> eligible and MUST clear the stale backfill
        // row and announce ONCE, then subsequent edits must NOT re-post.
        let t5_outcome = board
            .update_ticket_with_options(
                "T-5",
                &UpdateTicketOptions {
                    labels: Some(vec!["autobuild-ready".into()]),
                    ..UpdateTicketOptions::default()
                },
            )
            .unwrap();
        let t5_was = is_ticket_ready_eligible_fields(&t5_outcome.previous, &cfg);
        let t5_now = is_ticket_ready_eligible_fields(&t5_outcome.ticket, &cfg);
        assert!(!t5_was && t5_now);
        assert!(
            board
                .sync_intake_announcement(&t5_outcome.ticket, t5_now, Some(t5_was), "user", true)
                .unwrap()
        );
        // Editing T-5 again does NOT re-post.
        assert!(
            !board
                .sync_intake_announcement(&t5_outcome.ticket, true, Some(true), "user", true)
                .unwrap()
        );

        let intake_msgs = board.read_messages(Some("intake"), None, None, 20).unwrap();
        assert_eq!(intake_msgs.len(), 2);
        assert!(intake_msgs[0].body.contains("T-3"));
        assert!(intake_msgs[1].body.contains("T-5"));
    }

    #[test]
    fn abort_build_suppresses_reannounce_preserves_external_timestamp_and_guards_equal_ts_race() {
        let dir = TempDir::new().unwrap();
        let mut board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
        let cfg = TicketsConfig {
            source: "github".to_string(),
            ready_labels: vec!["ready-gate".to_string()],
            ..TicketsConfig::default()
        };

        let t1 = "2026-12-01T10:00:00Z";
        let t2 = "2026-12-01T10:00:05Z";
        let t3 = "2026-12-01T10:00:10Z";
        let t4 = "2026-12-01T10:00:15Z";

        let ready_t1 = sample_mirrored_ticket("#10", "ready", t1);
        let out = board
            .apply_mirrored_ticket_upsert(&ready_t1, &cfg, "system")
            .unwrap();
        assert!(out.intake_announced);
        assert_eq!(
            board
                .read_messages(Some("intake"), None, None, 20)
                .unwrap()
                .len(),
            1
        );

        // Start build: mirror moves to in_progress@t1, create_build keeps adapter updated_at (t1)
        // and clears announcement row.
        let in_prog_t1 = sample_mirrored_ticket("#10", "in_progress", t1);
        board.upsert_mirrored_ticket(&in_prog_t1).unwrap();
        board
            .create_build(
                "gh-10",
                Some("#10"),
                "main-v2",
                "ab/gh-10",
                "/tmp/gh-10",
                None,
                10,
            )
            .unwrap();
        let after_start = board.get_ticket("#10").unwrap().unwrap();
        assert_eq!(after_start.status, "in_progress");
        assert_eq!(after_start.updated_at, t1);

        // Abort build: resets to ready, keeps adapter updated_at (t1), inserts suppression row.
        let stats = board
            .abort_build("gh-10", "director", Some("cancel"))
            .unwrap();
        assert!(stats.ticket_reset);
        let after_abort = board.get_ticket("#10").unwrap().unwrap();
        assert_eq!(after_abort.status, "ready");
        assert_eq!(after_abort.updated_at, t1);

        // Note 2 equal-timestamp race: an in-flight `in_progress@t1` watch event arriving
        // before adapter `ready@t2` write-through must be skipped as stale (keeping `ready`
        // and keeping suppression intact!).
        let race_res = board
            .apply_mirrored_ticket_upsert(&in_prog_t1, &cfg, "system")
            .unwrap();
        assert!(race_res.skipped_stale);
        assert!(!race_res.intake_announced);
        assert_eq!(board.get_ticket("#10").unwrap().unwrap().status, "ready");

        // Subsequent `ready@t2` from adapter must NOT re-post to #intake.
        let ready_t2 = sample_mirrored_ticket("#10", "ready", t2);
        let ready_res = board
            .apply_mirrored_ticket_upsert(&ready_t2, &cfg, "system")
            .unwrap();
        assert!(!ready_res.skipped_stale);
        assert!(!ready_res.intake_announced);
        assert_eq!(
            board
                .read_messages(Some("intake"), None, None, 20)
                .unwrap()
                .len(),
            1
        );

        // Moving ready -> triage -> ready starts a new cycle and announces ONCE.
        let triage_t3 = sample_mirrored_ticket("#10", "triage", t3);
        let triage_res = board
            .apply_mirrored_ticket_upsert(&triage_t3, &cfg, "system")
            .unwrap();
        assert!(!triage_res.intake_announced);

        let ready_t4 = sample_mirrored_ticket("#10", "ready", t4);
        let re_ready_res = board
            .apply_mirrored_ticket_upsert(&ready_t4, &cfg, "system")
            .unwrap();
        assert!(re_ready_res.intake_announced);
        assert_eq!(
            board
                .read_messages(Some("intake"), None, None, 20)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn stale_event_protection_timezone_comparison_and_snapshot_reconciliation_with_fk_pinned_preserve_updated_at()
     {
        let dir = TempDir::new().unwrap();
        let mut board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
        let cfg = TicketsConfig {
            source: "github".to_string(),
            ..TicketsConfig::default()
        };

        // Local row must never be overwritten or pruned.
        let local = board
            .create_ticket("Local row", "", "ready", "main-v2")
            .unwrap();

        // Seed #20 at 12:00:00Z (same as 14:00:00+02:00).
        let t20 = sample_mirrored_ticket("#20", "triage", "2026-12-01T12:00:00Z");
        board
            .apply_mirrored_ticket_upsert(&t20, &cfg, "system")
            .unwrap();

        // Incoming 13:59:59+02:00 == 11:59:59Z < 12:00:00Z -> strictly older -> skipped_stale!
        let stale_tz = sample_mirrored_ticket("#20", "ready", "2026-12-01T13:59:59+02:00");
        let stale_out = board
            .apply_mirrored_ticket_upsert(&stale_tz, &cfg, "system")
            .unwrap();
        assert!(stale_out.skipped_stale);
        assert!(!stale_out.intake_announced);
        assert_eq!(board.get_ticket("#20").unwrap().unwrap().status, "triage");

        // Seed #21 (unreferenced -> will be pruned) and #22 (FK-pinned by build -> closed, keeping updated_at).
        let t21 = sample_mirrored_ticket("#21", "ready", "2026-12-01T12:00:00Z");
        let t22 = sample_mirrored_ticket("#22", "ready", "2026-12-01T12:00:00Z");
        board.upsert_mirrored_ticket(&t21).unwrap();
        board.upsert_mirrored_ticket(&t22).unwrap();
        board
            .create_build(
                "gh-22",
                Some("#22"),
                "main-v2",
                "ab/gh-22",
                "/tmp/gh-22",
                None,
                10,
            )
            .unwrap();
        // Reset #22 to ready via abort_build so it is an open FK-pinned row.
        board.abort_build("gh-22", "director", None).unwrap();
        assert_eq!(
            board.get_ticket("#22").unwrap().unwrap().updated_at,
            "2026-12-01T12:00:00Z"
        );

        // Snapshot includes stale #20 (must NOT be pruned!), colliding local.id (skipped), and
        // omits #21 (pruned) and #22 (FK-pinned open -> closed, updated_at preserved).
        let colliding_local = sample_mirrored_ticket(&local.id, "ready", "2026-12-01T13:00:00Z");
        let stats = board
            .reconcile_mirrored_snapshot(&[stale_tz, colliding_local], &[], &cfg)
            .unwrap();
        assert_eq!(stats.skipped_stale, 1);
        assert_eq!(stats.pruned, 1);
        assert_eq!(stats.local_collision_ids, vec![local.id.clone()]);
        assert_eq!(stats.fk_pinned_ids, vec!["#22".to_string()]);

        // #20 still present & unchanged; #21 deleted; local intact; #22 closed with original updated_at!
        assert_eq!(board.get_ticket("#20").unwrap().unwrap().status, "triage");
        assert!(board.get_ticket("#21").unwrap().is_none());
        assert_eq!(
            board.get_ticket(&local.id).unwrap().unwrap().source,
            "local"
        );
        let t22_after = board.get_ticket("#22").unwrap().unwrap();
        assert_eq!(t22_after.status, "closed");
        assert_eq!(t22_after.updated_at, "2026-12-01T12:00:00Z");

        // apply_mirrored_ticket_removed tests
        assert_eq!(
            board.apply_mirrored_ticket_removed("#999").unwrap(),
            MirroredRemoveOutcome::NotFound
        );
        assert_eq!(
            board.apply_mirrored_ticket_removed(&local.id).unwrap(),
            MirroredRemoveOutcome::IgnoredLocal
        );
        assert_eq!(
            board.apply_mirrored_ticket_removed("#20").unwrap(),
            MirroredRemoveOutcome::Deleted
        );
        assert!(board.get_ticket("#20").unwrap().is_none());

        // FK-pinned open ticket via apply_mirrored_ticket_removed also preserves updated_at (Note 3).
        let t22_reopened = sample_mirrored_ticket("#22", "ready", "2026-12-01T12:05:00Z");
        board.upsert_mirrored_ticket(&t22_reopened).unwrap();
        assert_eq!(
            board.apply_mirrored_ticket_removed("#22").unwrap(),
            MirroredRemoveOutcome::PinnedByBuilds {
                build_slugs: vec!["gh-22".to_string()],
                closed_open_ticket: true,
            }
        );
        let t22_closed = board.get_ticket("#22").unwrap().unwrap();
        assert_eq!(t22_closed.status, "closed");
        assert_eq!(t22_closed.updated_at, "2026-12-01T12:05:00Z");

        // mark_build_merged_with_unblocked preserves non-local updated_at.
        let t23 = sample_mirrored_ticket("#23", "in_progress", "2026-12-01T12:10:00Z");
        board.upsert_mirrored_ticket(&t23).unwrap();
        let b23 = board
            .create_build(
                "gh-23",
                Some("#23"),
                "main-v2",
                "ab/gh-23",
                "/tmp/gh-23",
                None,
                10,
            )
            .unwrap();
        board
            .mark_build_merged_with_unblocked(&b23.id, "director", "deadbeef")
            .unwrap();
        let t23_done = board.get_ticket("#23").unwrap().unwrap();
        assert_eq!(t23_done.status, "done");
        assert_eq!(t23_done.updated_at, "2026-12-01T12:10:00Z");
    }

    fn intake_count(board: &Board) -> usize {
        board
            .read_messages(Some("intake"), None, None, 50)
            .unwrap()
            .len()
    }

    #[test]
    fn read_write_through_clears_stale_ready_cycle_suppression_without_posting() {
        let dir = TempDir::new().unwrap();
        let mut board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
        let cfg = TicketsConfig {
            source: "github".to_string(),
            ready_labels: vec!["ready-gate".to_string()],
            ..TicketsConfig::default()
        };
        let t1 = "2026-12-01T10:00:00Z";
        let t2 = "2026-12-01T10:00:05Z";
        let t3 = "2026-12-01T10:00:10Z";

        // 1. Watch announces ready@T1.
        let out = board
            .apply_mirrored_ticket_upsert(
                &sample_mirrored_ticket("#50", "ready", t1),
                &cfg,
                "system",
            )
            .unwrap();
        assert!(out.intake_announced);
        assert_eq!(intake_count(&board), 1);

        // 2. Two CLI reads overtake watch delivery: triage@T2 then ready@T3. Neither posts.
        let read_triage = board
            .upsert_mirrored_ticket_if_fresh(&sample_mirrored_ticket("#50", "triage", t2), &cfg)
            .unwrap();
        assert!(!read_triage.skipped_stale && !read_triage.intake_announced);
        let read_ready = board
            .upsert_mirrored_ticket_if_fresh(&sample_mirrored_ticket("#50", "ready", t3), &cfg)
            .unwrap();
        assert!(!read_ready.skipped_stale && !read_ready.intake_announced);
        assert_eq!(
            intake_count(&board),
            1,
            "read write-throughs must never post"
        );

        // 3. Watch delivers ready@T3: the new ready cycle announces exactly once.
        let watch_ready = board
            .apply_mirrored_ticket_upsert(
                &sample_mirrored_ticket("#50", "ready", t3),
                &cfg,
                "system",
            )
            .unwrap();
        assert!(watch_ready.intake_announced);
        assert_eq!(intake_count(&board), 2);
        let again = board
            .apply_mirrored_ticket_upsert(
                &sample_mirrored_ticket("#50", "ready", t3),
                &cfg,
                "system",
            )
            .unwrap();
        assert!(!again.intake_announced);
        assert_eq!(intake_count(&board), 2);

        // 4. Ordinary abort suppression survives an eligible -> eligible read write-through.
        board
            .upsert_mirrored_ticket(&sample_mirrored_ticket("#51", "in_progress", t1))
            .unwrap();
        board
            .create_build(
                "gh-51",
                Some("#51"),
                "main-v2",
                "ab/gh-51",
                "/tmp/gh-51",
                None,
                10,
            )
            .unwrap();
        board.abort_build("gh-51", "director", None).unwrap();
        let read_after_abort = board
            .upsert_mirrored_ticket_if_fresh(&sample_mirrored_ticket("#51", "ready", t2), &cfg)
            .unwrap();
        assert!(!read_after_abort.intake_announced);
        let watch_after_abort = board
            .apply_mirrored_ticket_upsert(
                &sample_mirrored_ticket("#51", "ready", t2),
                &cfg,
                "system",
            )
            .unwrap();
        assert!(
            !watch_after_abort.intake_announced,
            "abort suppression must be preserved"
        );
        assert_eq!(intake_count(&board), 2);

        // 5. An aborted ready ticket missing its ready label gains it, observed first by a read:
        // the ineligible -> eligible transition clears suppression and the watch announces once.
        let mut unlabeled = sample_mirrored_ticket("#52", "in_progress", t1);
        unlabeled.labels.clear();
        board.upsert_mirrored_ticket(&unlabeled).unwrap();
        board
            .create_build(
                "gh-52",
                Some("#52"),
                "main-v2",
                "ab/gh-52",
                "/tmp/gh-52",
                None,
                10,
            )
            .unwrap();
        board.abort_build("gh-52", "director", None).unwrap();
        let labeled_ready = sample_mirrored_ticket("#52", "ready", t2);
        let read_labeled = board
            .upsert_mirrored_ticket_if_fresh(&labeled_ready, &cfg)
            .unwrap();
        assert!(!read_labeled.intake_announced);
        assert_eq!(intake_count(&board), 2);
        let watch_labeled = board
            .apply_mirrored_ticket_upsert(&labeled_ready, &cfg, "system")
            .unwrap();
        assert!(watch_labeled.intake_announced);
        assert_eq!(intake_count(&board), 3);
    }

    #[test]
    fn snapshot_with_invalid_entries_never_prunes_or_closes_their_existing_rows() {
        let dir = TempDir::new().unwrap();
        let mut board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
        let cfg = TicketsConfig {
            source: "github".to_string(),
            ready_labels: vec!["ready-gate".to_string()],
            ..TicketsConfig::default()
        };
        let ts = "2026-12-01T12:00:00Z";

        // #60: unreferenced mirrored ready row (announced).
        assert!(
            board
                .apply_mirrored_ticket_upsert(
                    &sample_mirrored_ticket("#60", "ready", ts),
                    &cfg,
                    "system"
                )
                .unwrap()
                .intake_announced
        );
        // #61: FK-pinned ready row (build started then aborted -> ready + suppression row).
        board
            .upsert_mirrored_ticket(&sample_mirrored_ticket("#61", "in_progress", ts))
            .unwrap();
        board
            .create_build(
                "gh-61",
                Some("#61"),
                "main-v2",
                "ab/gh-61",
                "/tmp/gh-61",
                None,
                10,
            )
            .unwrap();
        board.abort_build("gh-61", "director", None).unwrap();
        // #62: unreferenced row genuinely absent from the snapshot (control: must be pruned).
        board
            .upsert_mirrored_ticket(&sample_mirrored_ticket("#62", "triage", ts))
            .unwrap();
        let before = intake_count(&board);

        // Snapshot carries #60 and #61 only as invalid entries (validation failed upstream of
        // reconciliation), plus a valid new ticket #63.
        let stats = board
            .reconcile_mirrored_snapshot(
                &[sample_mirrored_ticket("#63", "triage", ts)],
                &["#60".to_string(), "#61".to_string()],
                &cfg,
            )
            .unwrap();
        assert_eq!(stats.pruned, 1, "only #62 is pruned");
        assert!(
            stats.fk_pinned_ids.is_empty(),
            "#61 must not be treated as vanished"
        );
        assert!(board.get_ticket("#62").unwrap().is_none());
        assert!(board.get_ticket("#63").unwrap().is_some());

        let t60 = board.get_ticket("#60").unwrap().unwrap();
        assert_eq!(
            (t60.status.as_str(), t60.updated_at.as_str()),
            ("ready", ts)
        );
        let t61 = board.get_ticket("#61").unwrap().unwrap();
        assert_eq!(
            (t61.status.as_str(), t61.updated_at.as_str()),
            ("ready", ts)
        );

        // Their ready-cycle suppression rows are intact: re-applying the same valid projections
        // later does not re-announce.
        for id in ["#60", "#61"] {
            let out = board
                .apply_mirrored_ticket_upsert(
                    &sample_mirrored_ticket(id, "ready", ts),
                    &cfg,
                    "system",
                )
                .unwrap();
            assert!(!out.intake_announced, "{id} must not re-announce");
        }
        assert_eq!(intake_count(&board), before);
    }

    fn wake_status(board: &Board, id: i64) -> String {
        board
            .conn()
            .query_row("SELECT status FROM wakes WHERE id = ?1", [id], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn ack_wakes_and_cursors_commits_both_and_never_regresses_a_cursor() {
        let (_dir, mut board) = temp_board();
        let w = board
            .enqueue_wake("director", "mention", Some("general"), None)
            .unwrap();
        // A concurrent reader already moved #intake past the snapshot being acked.
        board.set_cursor("director", "intake", 10).unwrap();
        board
            .ack_wakes_and_cursors(
                "director",
                &[w.id],
                &[("#general".into(), 7), ("intake".into(), 5)],
            )
            .unwrap();
        assert_eq!(wake_status(&board, w.id), "done");
        // Channel IDs are normalized like `set_cursor`.
        assert_eq!(board.get_cursor("director", "general").unwrap(), 7);
        assert_eq!(board.get_cursor("director", "intake").unwrap(), 10);
    }

    #[test]
    fn ack_wakes_and_cursors_rolls_back_wakes_when_a_cursor_write_fails() {
        let (_dir, mut board) = temp_board();
        let w = board
            .enqueue_wake("director", "mention", Some("general"), None)
            .unwrap();
        board
            .conn()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_cursor BEFORE INSERT ON actor_cursors
                 BEGIN SELECT RAISE(ABORT, 'cursor write failed'); END;",
            )
            .unwrap();
        let err = board
            .ack_wakes_and_cursors("director", &[w.id], &[("general".into(), 3)])
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("cursor write failed"),
            "{err:#}"
        );
        assert_eq!(wake_status(&board, w.id), "pending", "no half ack");
        assert_eq!(board.get_cursor("director", "general").unwrap(), 0);
    }

    #[test]
    fn read_recent_messages_returns_newest_window_ascending() {
        let (_dir, mut board) = temp_board();
        let mut merges_ids = Vec::new();
        for i in 0..30 {
            // `system` posts wake no one; interleave a second channel.
            merges_ids.push(
                board
                    .post_message("merges", None, "system", &format!("m{i}"), &[])
                    .unwrap()
                    .id,
            );
            board
                .post_message("escalations", None, "system", &format!("e{i}"), &[])
                .unwrap();
        }
        let ids = |msgs: Vec<Message>| msgs.into_iter().map(|m| m.id).collect::<Vec<_>>();

        // Channel arm: the 10 newest `#merges` rows, ascending.
        let recent = ids(board
            .read_recent_messages(Some("#merges"), None, 10)
            .unwrap());
        assert_eq!(recent, merges_ids[20..].to_vec());
        // A window at least as large as the channel returns everything, ascending.
        let all = ids(board
            .read_recent_messages(Some("merges"), None, 100)
            .unwrap());
        assert_eq!(all, merges_ids);

        // Thread arm: root + 15 replies, limit 5 → the 5 newest replies (root trimmed).
        let root = board
            .post_message("merges", None, "system", "root", &[])
            .unwrap()
            .id;
        let mut replies = Vec::new();
        for i in 0..15 {
            replies.push(
                board
                    .post_message("merges", Some(root), "system", &format!("r{i}"), &[])
                    .unwrap()
                    .id,
            );
            board
                .post_message("merges", None, "system", &format!("top {i}"), &[])
                .unwrap();
        }
        let thread = ids(board
            .read_recent_messages(Some("merges"), Some(root), 5)
            .unwrap());
        assert_eq!(thread, replies[10..].to_vec());
        let whole_thread = ids(board
            .read_recent_messages(Some("merges"), Some(root), 50)
            .unwrap());
        assert_eq!(whole_thread[0], root);
        assert_eq!(whole_thread[1..].to_vec(), replies);

        // All-channels arm: the 3 globally newest rows.
        let newest = board.latest_message_id("merges").unwrap();
        let global = ids(board.read_recent_messages(None, None, 3).unwrap());
        assert_eq!(global, vec![newest - 2, newest - 1, newest]);

        // Non-positive limits return nothing (SQLite would treat a negative LIMIT as unlimited).
        assert!(
            board
                .read_recent_messages(Some("merges"), None, 0)
                .unwrap()
                .is_empty()
        );
        assert!(
            board
                .read_recent_messages(Some("merges"), None, -1)
                .unwrap()
                .is_empty()
        );
        assert!(
            board
                .read_recent_messages(None, None, -1)
                .unwrap()
                .is_empty()
        );
        assert!(
            board
                .read_recent_messages(Some("merges"), Some(root), -5)
                .unwrap()
                .is_empty()
        );

        // Regression guard: cursor pagination still reads forward, ascending, from `since_id`.
        let forward = ids(board
            .read_messages(Some("merges"), None, Some(merges_ids[4]), 5)
            .unwrap());
        assert_eq!(forward, merges_ids[5..10].to_vec());
        let oldest = ids(board.read_messages(Some("merges"), None, None, 3).unwrap());
        assert_eq!(oldest, merges_ids[..3].to_vec());
    }
}

#[cfg(test)]
mod declarative_channel_tests {
    use super::*;
    #[test]
    fn provisioning_and_routing_preserve_history() {
        let dir = tempfile::tempdir().unwrap();
        let mut board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
        let mut channels = std::collections::BTreeMap::from([(
            "feedback".into(),
            crate::config::ChannelConfig::default(),
        )]);
        board.ensure_custom_channels(&channels).unwrap();
        let original = board.get_channel("feedback").unwrap().unwrap();
        board.set_pinned_summary("feedback", "keep").unwrap();
        for (author, reason) in [
            ("user", "user_message"),
            ("external:bot", "external_agent_message"),
            ("system", "channel_activity"),
        ] {
            let msg = board
                .post_message_with_options(
                    "feedback",
                    None,
                    author,
                    "hello",
                    &[],
                    PostOptions {
                        custom_responder: Some("director"),
                        ..Default::default()
                    },
                )
                .unwrap();
            assert!(
                board
                    .list_pending_wakes(Some("director"))
                    .unwrap()
                    .iter()
                    .any(|w| w.message_id == Some(msg.id) && w.reason == reason)
            );
        }
        let count = board.list_pending_wakes(Some("director")).unwrap().len();
        board
            .post_message_with_options(
                "feedback",
                None,
                "director",
                "reply",
                &[],
                PostOptions {
                    custom_responder: Some("director"),
                    ..Default::default()
                },
            )
            .unwrap();
        board
            .post_message_with_options(
                "feedback",
                None,
                "user",
                "@director quiet",
                &[],
                PostOptions {
                    custom_responder: Some("director"),
                    suppress_director_wake: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            board.list_pending_wakes(Some("director")).unwrap().len(),
            count
        );
        channels.get_mut("feedback").unwrap().enabled = false;
        board.ensure_custom_channels(&channels).unwrap();
        channels.clear();
        board.ensure_custom_channels(&channels).unwrap();
        channels.insert("feedback".into(), Default::default());
        board.ensure_custom_channels(&channels).unwrap();
        let retained = board.get_channel("feedback").unwrap().unwrap();
        assert_eq!(retained.created_at, original.created_at);
        assert_eq!(retained.pinned_summary.as_deref(), Some("keep"));
        assert_eq!(
            board
                .read_recent_messages(Some("feedback"), None, 100)
                .unwrap()
                .len(),
            5
        );
    }
}

#[cfg(test)]
mod dm_channel_tests {
    //! ADR 025: DM channels (schema, idempotent open, routing and the peer-only post guard).
    use super::*;
    use crate::board::hooks;

    fn temp_board() -> (tempfile::TempDir, Board) {
        let dir = tempfile::tempdir().unwrap();
        let board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
        (dir, board)
    }

    fn wakes(board: &Board) -> Vec<(String, String)> {
        board
            .list_pending_wakes(None)
            .unwrap()
            .into_iter()
            .map(|w| (w.target, w.reason))
            .collect()
    }

    fn clear_wakes(board: &mut Board) {
        board.conn().execute("DELETE FROM wakes", []).unwrap();
    }

    fn post(board: &mut Board, channel: &str, author: &str, body: &str) -> Result<i64> {
        let roles = vec!["feedback".to_string(), "triage".to_string()];
        board
            .post_message_with_options(
                channel,
                None,
                author,
                body,
                &[],
                PostOptions {
                    enabled_custom_reactive_roles: &roles,
                    ..Default::default()
                },
            )
            .map(|m| m.id)
    }

    #[test]
    fn ensure_dm_channel_is_idempotent_and_records_the_peer() {
        let (_dir, mut board) = temp_board();
        assert_eq!(board.ensure_dm_channel("director").unwrap(), "dm-director");
        assert_eq!(board.ensure_dm_channel("director").unwrap(), "dm-director");
        let n: i64 = board
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM channels WHERE id = 'dm-director'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
        board
            .create_build("t-1-x", None, "main", "ab/t-1-x", "/tmp/x", None, 10)
            .unwrap();
        board.seed_reactive("lead-t-1-x");
        let id = board.ensure_dm_channel("lead:t-1-x").unwrap();
        assert_eq!(id, "dm-lead-t-1-x");
        let ch = board.get_channel(&id).unwrap().unwrap();
        assert_eq!(ch.kind, "dm");
        assert_eq!(ch.peer.as_deref(), Some("lead:t-1-x"));
        assert_eq!(
            board.dm_channel_for_peer("lead:t-1-x").unwrap().unwrap().id,
            id
        );
        assert!(board.dm_channel_for_peer("feedback").unwrap().is_none());
        // Repo channels carry no peer.
        assert!(
            board
                .get_channel("general")
                .unwrap()
                .unwrap()
                .peer
                .is_none()
        );
        // An id collision (role `lead-t-1-x` vs `lead:t-1-x`) fails loudly.
        let err = board.ensure_dm_channel("lead-t-1-x").unwrap_err();
        assert!(
            err.to_string().contains("already the DM with lead:t-1-x"),
            "{err}"
        );
        let listed = board.list_dm_channels().unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|(c, _)| c.id.as_str())
                .collect::<Vec<_>>(),
            ["dm-director", "dm-lead-t-1-x"]
        );
        assert!(listed.iter().all(|(_, last)| last.is_none()));
        post(&mut board, "dm-director", "user", "hi").unwrap();
        let listed = board.list_dm_channels().unwrap();
        assert!(listed[0].1.is_some());
    }

    #[test]
    fn user_posts_wake_only_the_peer_and_peer_posts_wake_nobody() {
        let (_dir, mut board) = temp_board();
        board
            .create_build("x", None, "main", "ab/x", "/tmp/x", None, 10)
            .unwrap();
        board.ensure_dm_channel("director").unwrap();
        board.seed_reactive("feedback");
        board.ensure_dm_channel("feedback").unwrap();
        clear_wakes(&mut board);

        post(&mut board, "dm-director", "user", "hi").unwrap();
        assert_eq!(wakes(&board), [("director".into(), "user_message".into())]);
        clear_wakes(&mut board);

        post(&mut board, "dm-director", "director", "hello @user @lead:x").unwrap();
        assert!(wakes(&board).is_empty());

        // Mentions inside a DM wake nobody but the peer's own `user_message` wake.
        let id = post(
            &mut board,
            "dm-feedback",
            "user",
            "@director @lead:x @triage @external:bot look",
        )
        .unwrap();
        assert_eq!(wakes(&board), [("feedback".into(), "user_message".into())]);
        // Mentions are still stored on the message.
        let msg = board.get_message(id).unwrap().unwrap();
        assert!(msg.mentions.iter().any(|m| m == "director"), "{msg:?}");
        clear_wakes(&mut board);
        post(&mut board, "dm-feedback", "feedback", "@director ping").unwrap();
        assert!(wakes(&board).is_empty());
    }

    #[test]
    fn dm_wakes_for_finished_builds_are_suppressed() {
        let (_dir, mut board) = temp_board();
        let build = board
            .create_build("done", None, "main", "ab/done", "/tmp/done", None, 10)
            .unwrap();
        let id = board.ensure_dm_channel("lead:done").unwrap();
        clear_wakes(&mut board);
        post(&mut board, &id, "user", "still there?").unwrap();
        assert_eq!(wakes(&board), [("lead:done".into(), "user_message".into())]);
        clear_wakes(&mut board);
        board
            .mark_build_merged(&build.id, "director", "sha_x")
            .unwrap();
        clear_wakes(&mut board);
        post(&mut board, &id, "user", "after merge").unwrap();
        assert!(wakes(&board).is_empty());
    }

    #[test]
    fn only_user_and_the_peer_may_post_and_refusals_write_nothing() {
        let (_dir, mut board) = temp_board();
        board.seed_reactive("feedback");
        board.ensure_dm_channel("feedback").unwrap();
        let before = board.change_snapshot("user").unwrap();
        let events_before: i64 = board
            .conn()
            .query_row("SELECT COUNT(*) FROM board_events", [], |r| r.get(0))
            .unwrap();
        for author in [
            "director",
            "coder:x",
            "lead:x",
            "external",
            "external:bot",
            "triage",
        ] {
            let err = post(&mut board, "dm-feedback", author, "nope").unwrap_err();
            assert!(
                err.to_string()
                    .contains("only `user` and `feedback` may post in #dm-feedback"),
                "{author}: {err}"
            );
        }
        let after = board.change_snapshot("user").unwrap();
        assert_eq!(before.message_count, after.message_count);
        let events_after: i64 = board
            .conn()
            .query_row("SELECT COUNT(*) FROM board_events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(events_before, events_after);
        post(&mut board, "dm-feedback", "user", "ok").unwrap();
        post(&mut board, "dm-feedback", "feedback", "ok").unwrap();
        // ADR 027 §3: `system` may post notices in a DM (`ab msg post --as system` stays refused).
        post(&mut board, "dm-feedback", "system", "notice").unwrap();

        // A malformed DM row with no peer refuses every post.
        board
            .conn()
            .execute(
                "INSERT INTO channels (id, kind, created_at) VALUES ('dm-ghost', 'dm', 'now')",
                [],
            )
            .unwrap();
        let err = post(&mut board, "dm-ghost", "user", "hi").unwrap_err();
        assert!(err.to_string().contains("has no peer"), "{err}");
    }

    #[test]
    fn change_snapshot_tracks_the_dm_peer() {
        let (_dir, mut board) = temp_board();
        board.ensure_dm_channel("director").unwrap();
        let before = board.change_snapshot("user").unwrap();
        board
            .conn()
            .execute(
                "UPDATE channels SET peer = 'other' WHERE id = 'dm-director'",
                [],
            )
            .unwrap();
        let after = board.change_snapshot("user").unwrap();
        assert_ne!(before.channels_digest, after.channels_digest);
    }

    #[test]
    fn pre_dm_channels_table_migrates_in_place_and_keeps_event_triggers() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("board.db");
        {
            let mut board = Board::open_and_init(&db).unwrap();
            board
                .create_build("alpha", None, "main", "ab/alpha", "/tmp/alpha", None, 10)
                .unwrap();
            board
                .ensure_custom_channels(&std::collections::BTreeMap::from([(
                    "feedback".into(),
                    crate::config::ChannelConfig::default(),
                )]))
                .unwrap();
            board.set_pinned_summary("feedback", "keep").unwrap();
            post(&mut board, "general", "user", "before").unwrap();
            // Rewind `channels` to the pre-ADR-025 shape (no `dm`, no `peer`) and leave a stale
            // `channels_new` behind as a crashed migration would.
            board
                .conn()
                .pragma_update(None, "foreign_keys", "OFF")
                .unwrap();
            let tx = board.write_tx().unwrap();
            hooks::drop_event_triggers_tx(&tx).unwrap();
            tx.execute_batch(
                "CREATE TABLE channels_old (id TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK (kind IN ('repo', 'build', 'custom')), build_id TEXT REFERENCES builds(id) ON DELETE CASCADE, pinned_summary TEXT, created_at TEXT NOT NULL);
                 INSERT INTO channels_old SELECT id, kind, build_id, pinned_summary, created_at FROM channels;
                 DROP TABLE channels; ALTER TABLE channels_old RENAME TO channels;
                 CREATE TABLE channels_new (junk TEXT);",
            )
            .unwrap();
            hooks::create_event_log_tx(&tx).unwrap();
            tx.commit().unwrap();
            board
                .conn()
                .pragma_update(None, "foreign_keys", "ON")
                .unwrap();
            assert!(!Board::schema_is_current(board.conn()).unwrap());
        }
        let mut board = Board::open_and_init(&db).unwrap();
        assert!(Board::schema_is_current(board.conn()).unwrap());
        let channels = board.list_channels().unwrap();
        for (id, kind) in [
            ("general", "repo"),
            ("alpha", "build"),
            ("feedback", "custom"),
        ] {
            let ch = channels.iter().find(|c| c.id == id).unwrap();
            assert_eq!(ch.kind, kind);
            assert!(ch.peer.is_none());
        }
        assert_eq!(
            board
                .get_channel("feedback")
                .unwrap()
                .unwrap()
                .pinned_summary
                .as_deref(),
            Some("keep")
        );
        assert!(
            channels
                .iter()
                .find(|c| c.id == "alpha")
                .unwrap()
                .build_id
                .is_some()
        );
        let stale: bool = board
            .conn()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'channels_new')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!stale);
        for name in hooks::EVENT_TRIGGER_NAMES {
            let present: bool = board
                .conn()
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'trigger' AND name = ?1)",
                    [name],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(present, "{name}");
        }
        let events = |b: &Board| -> i64 {
            b.conn()
                .query_row("SELECT COUNT(*) FROM board_events", [], |r| r.get(0))
                .unwrap()
        };
        let before = events(&board);
        let id = board.ensure_dm_channel("director").unwrap();
        post(&mut board, &id, "user", "after").unwrap();
        assert!(events(&board) > before);
        assert_eq!(
            board
                .read_recent_messages(Some("general"), None, 10)
                .unwrap()
                .len(),
            1
        );
    }
}

/// ADR 028: build channels named by their slug, resolved only through `channels.build_id`.
#[cfg(test)]
mod build_channel_tests {
    use tempfile::TempDir;

    use super::*;
    use crate::board::rename_build_channel_to_legacy;

    fn temp_board() -> (TempDir, Board) {
        let dir = TempDir::new().expect("tempdir");
        let board = Board::open_and_init(&dir.path().join("board.db")).expect("open_and_init");
        (dir, board)
    }

    fn new_build(board: &mut Board, slug: &str) -> Build {
        board
            .create_build(
                slug,
                None,
                "main",
                &format!("ab/{slug}"),
                "/tmp/wt",
                None,
                10,
            )
            .unwrap()
    }

    /// The build's channel id: the slug, or the legacy `build-<slug>` form when `legacy`.
    fn channel_in_form(board: &mut Board, build: &Build, legacy: bool) -> String {
        if legacy {
            rename_build_channel_to_legacy(board.conn(), &build.id).unwrap()
        } else {
            build.slug.clone()
        }
    }

    fn drain_lead_wakes(board: &mut Board, slug: &str) -> usize {
        let claimed = board
            .claim_wakes_for_target(&format!("lead:{slug}"))
            .unwrap();
        let ids: Vec<i64> = claimed.iter().map(|w| w.id).collect();
        board.complete_wakes(&ids).unwrap();
        ids.len()
    }

    #[test]
    fn new_build_channel_is_named_by_its_slug_and_linked() {
        let (_dir, mut board) = temp_board();
        let build = new_build(&mut board, "fix-login");
        let ch = board.get_channel("fix-login").unwrap().unwrap();
        assert_eq!(ch.kind, "build");
        assert_eq!(ch.build_id.as_deref(), Some(build.id.as_str()));
        assert!(board.get_channel("build-fix-login").unwrap().is_none());

        assert_eq!(
            board.channel_for_build(&build.id).unwrap().as_deref(),
            Some("fix-login")
        );
        assert_eq!(board.build_channel(&build).unwrap(), "fix-login");
        assert_eq!(
            board.build_for_channel("#fix-login").unwrap().unwrap().id,
            build.id
        );
        assert!(board.build_for_channel("general").unwrap().is_none());
        assert!(
            board
                .build_for_channel("build-fix-login")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn legacy_build_channel_resolves_through_the_same_link() {
        let (_dir, mut board) = temp_board();
        let build = new_build(&mut board, "old");
        board
            .post_message("old", None, "user", "before", &[])
            .unwrap();
        let legacy = rename_build_channel_to_legacy(board.conn(), &build.id).unwrap();
        assert_eq!(legacy, "build-old");
        assert_eq!(board.build_channel(&build).unwrap(), "build-old");
        assert_eq!(
            board.build_for_channel("build-old").unwrap().unwrap().slug,
            "old"
        );
        assert!(board.build_for_channel("old").unwrap().is_none());
        // History moved with the channel.
        let msgs = board
            .read_messages(Some("build-old"), None, None, 10)
            .unwrap();
        assert_eq!(msgs.len(), 1);
    }

    #[test]
    fn create_build_refuses_a_taken_channel_id() {
        let (_dir, mut board) = temp_board();
        board
            .conn()
            .execute(
                "INSERT INTO channels (id, kind, created_at) VALUES ('taken', 'custom', ?1)",
                params![now_rfc3339()],
            )
            .unwrap();
        let err = board
            .create_build("taken", None, "main", "ab/taken", "/tmp/wt", None, 10)
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("channel #taken already exists (kind custom)"),
            "{err:#}"
        );
        assert!(board.get_build_by_slug("taken").unwrap().is_none());
    }

    #[test]
    fn build_channel_errors_when_the_channel_row_is_gone() {
        let (_dir, mut board) = temp_board();
        let build = new_build(&mut board, "gone");
        board
            .conn()
            .execute("DELETE FROM channels WHERE id = 'gone'", [])
            .unwrap();
        assert!(board.channel_for_build(&build.id).unwrap().is_none());
        let err = board.build_channel(&build).unwrap_err();
        assert!(
            err.to_string()
                .contains("build `gone` has no build channel"),
            "{err}"
        );
    }

    #[test]
    fn lead_routing_follows_the_link_in_both_forms() {
        for legacy in [false, true] {
            let (_dir, mut board) = temp_board();
            let build = new_build(&mut board, "demo");
            let ch = channel_in_form(&mut board, &build, legacy);
            drain_lead_wakes(&mut board, "demo");

            // Default routing: a user or specialist post wakes the Lead; its own posts do not.
            board.post_message(&ch, None, "user", "hi", &[]).unwrap();
            assert_eq!(drain_lead_wakes(&mut board, "demo"), 1, "{ch}");
            board
                .post_message(&ch, None, "planner:demo", "plan", &[])
                .unwrap();
            assert_eq!(drain_lead_wakes(&mut board, "demo"), 1, "{ch}");
            board
                .post_message(&ch, None, "lead:demo", "ack", &[])
                .unwrap();
            assert_eq!(drain_lead_wakes(&mut board, "demo"), 0, "{ch}");

            // `@lead` from the Director wakes the build's Lead.
            board
                .post_message(&ch, None, "director", "@lead status?", &[])
                .unwrap();
            let wakes = board.list_pending_wakes(Some("lead:demo")).unwrap();
            assert_eq!(wakes.len(), 1, "{ch}");
            assert_eq!(wakes[0].channel_id.as_deref(), Some(ch.as_str()));
            drain_lead_wakes(&mut board, "demo");

            // A running specialist's own posts stay quiet until it finishes.
            let job = board
                .enqueue_specialist_job(&build.id, "coder", None, "work", true, false)
                .unwrap();
            assert!(board.mark_specialist_running(&job.id).unwrap());
            board
                .post_message(&ch, None, "coder:demo", "@lead progress", &[])
                .unwrap();
            assert_eq!(drain_lead_wakes(&mut board, "demo"), 0, "{ch}");
        }
    }

    #[test]
    fn a_build_prefixed_name_without_a_link_routes_to_no_lead() {
        let (_dir, mut board) = temp_board();
        new_build(&mut board, "ghost");
        board
            .conn()
            .execute(
                "INSERT INTO channels (id, kind, created_at) VALUES ('build-ghost', 'custom', ?1)",
                params![now_rfc3339()],
            )
            .unwrap();
        drain_lead_wakes(&mut board, "ghost");
        board
            .post_message("build-ghost", None, "user", "@lead hello", &[])
            .unwrap();
        assert!(
            board
                .list_pending_wakes(Some("lead:ghost"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn drain_cancels_build_channel_timers_in_both_forms() {
        for legacy in [false, true] {
            let (_dir, mut board) = temp_board();
            let build = new_build(&mut board, "tick");
            let ch = channel_in_form(&mut board, &build, legacy);
            // An existing legacy specialist timer must drain even though new delivery is job-only.
            board.conn().execute("INSERT INTO timers VALUES('legacy','tester:tick',?,'check','2099','pending','a',NULL)",[&ch]).unwrap();
            board.set_timer("director", "general", "other", 60).unwrap();
            let tx = board.write_tx().unwrap();
            let drained =
                Board::drain_build_work_tx(&tx, &build.id, &build.slug, "drained", &now_rfc3339())
                    .unwrap();
            tx.commit().unwrap();
            assert_eq!(drained.timers, 1, "{ch}");
            let pending: i64 = board
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM timers WHERE status = 'pending'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(pending, 1, "the #general timer survives");
        }
    }

    #[test]
    fn custom_channel_sync_names_the_conflicting_build() {
        let (_dir, mut board) = temp_board();
        new_build(&mut board, "feedback");
        let mut channels = std::collections::BTreeMap::new();
        channels.insert(
            "feedback".to_string(),
            crate::config::ChannelConfig::default(),
        );
        let err = board.ensure_custom_channels(&channels).unwrap_err();
        assert_eq!(
            err.to_string(),
            "custom channel [channels.feedback] conflicts with build `feedback`'s channel #feedback; rename or remove it in autobuild.toml"
        );
    }
}

#[cfg(test)]
mod channel_turn_tests {
    use rusqlite::params;
    use tempfile::TempDir;

    use super::*;

    fn temp_board() -> (TempDir, Board) {
        let dir = TempDir::new().expect("tempdir");
        let db = dir.path().join("board.db");
        let board = Board::open_and_init(&db).expect("open_and_init");
        (dir, board)
    }

    /// Inserts a turn with fixed times (`ended` `None` = running).
    fn turn(
        board: &mut Board,
        id: &str,
        actor: &str,
        build_id: Option<&str>,
        started: &str,
        ended: Option<&str>,
    ) {
        board
            .start_turn_run(Some(id), actor, build_id, "claude", None, None)
            .unwrap();
        board
            .conn()
            .execute(
                "UPDATE turn_runs SET started_at = ?2, ended_at = ?3 WHERE id = ?1",
                params![id, started, ended],
            )
            .unwrap();
    }

    /// Enqueues a wake and marks it `status`, claimed by `turn_id` when given.
    fn wake(
        board: &mut Board,
        target: &str,
        channel: Option<&str>,
        status: &str,
        turn_id: Option<&str>,
    ) {
        let w = board
            .enqueue_wake(target, "user_message", channel, None)
            .unwrap();
        board
            .conn()
            .execute(
                "UPDATE wakes SET status = ?2, claimed_by_turn_id = ?3 WHERE id = ?1",
                params![w.id, status, turn_id],
            )
            .unwrap();
    }

    fn ids(turns: &[ChannelTurn]) -> Vec<&str> {
        turns.iter().map(|t| t.turn.id.as_str()).collect()
    }

    #[test]
    fn list_channel_turns_attributes_claimed_wake_channels() {
        let (_dir, mut board) = temp_board();
        turn(
            &mut board,
            "t1",
            "director",
            None,
            "2026-01-01T00:00:00Z",
            Some("2026-01-01T00:01:00Z"),
        );
        wake(&mut board, "director", Some("intake"), "done", Some("t1"));
        let turns = board
            .list_channel_turns("2026-01-01T00:00:00Z", 50)
            .unwrap();
        assert_eq!(ids(&turns), ["t1"]);
        assert_eq!(turns[0].claimed_channels, ["intake"]);
    }

    #[test]
    fn list_channel_turns_lists_every_claimed_channel_once() {
        let (_dir, mut board) = temp_board();
        turn(
            &mut board,
            "t1",
            "director",
            None,
            "2026-01-01T00:00:00Z",
            Some("2026-01-01T00:01:00Z"),
        );
        wake(&mut board, "director", Some("general"), "done", Some("t1"));
        wake(&mut board, "director", Some("merges"), "done", Some("t1"));
        wake(&mut board, "director", Some("general"), "done", Some("t1"));
        // A channel-less timer wake adds no channel.
        wake(&mut board, "director", None, "done", Some("t1"));
        let turns = board
            .list_channel_turns("2026-01-01T00:00:00Z", 50)
            .unwrap();
        assert_eq!(ids(&turns), ["t1"]);
        assert_eq!(turns[0].claimed_channels, ["general", "merges"]);
    }

    #[test]
    fn list_channel_turns_excludes_build_turns_and_respects_since_and_limit() {
        let (_dir, mut board) = temp_board();
        let build = board
            .create_build("alpha", None, "main", "ab/alpha", "/tmp/alpha", None, 10)
            .unwrap();
        turn(
            &mut board,
            "old",
            "director",
            None,
            "2026-01-01T00:00:00Z",
            Some("2026-01-01T00:01:00Z"),
        );
        turn(
            &mut board,
            "b1",
            "lead:alpha",
            Some(&build.id),
            "2026-01-01T01:00:00Z",
            Some("2026-01-01T01:01:00Z"),
        );
        turn(
            &mut board,
            "n1",
            "director",
            None,
            "2026-01-01T02:00:00Z",
            Some("2026-01-01T02:01:00Z"),
        );
        turn(
            &mut board,
            "n2",
            "feedback",
            None,
            "2026-01-01T03:00:00Z",
            Some("2026-01-01T03:01:00Z"),
        );
        turn(
            &mut board,
            "n3",
            "director",
            None,
            "2026-01-01T04:00:00Z",
            Some("2026-01-01T04:01:00Z"),
        );

        let turns = board
            .list_channel_turns("2026-01-01T01:00:00Z", 50)
            .unwrap();
        assert_eq!(
            ids(&turns),
            ["n1", "n2", "n3"],
            "no build turn, none before since"
        );

        let turns = board.list_channel_turns("2026-01-01T01:00:00Z", 2).unwrap();
        assert_eq!(ids(&turns), ["n2", "n3"], "limit keeps the newest");

        assert!(
            board
                .list_channel_turns("2026-01-01T00:00:00Z", -1)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn list_channel_turns_keeps_running_turns_older_than_since() {
        let (_dir, mut board) = temp_board();
        turn(
            &mut board,
            "long",
            "director",
            None,
            "2026-01-01T00:00:00Z",
            None,
        );
        turn(
            &mut board,
            "done",
            "director",
            None,
            "2026-01-01T00:00:10Z",
            Some("2026-01-01T00:01:00Z"),
        );
        turn(
            &mut board,
            "new",
            "director",
            None,
            "2026-01-01T05:00:00Z",
            Some("2026-01-01T05:01:00Z"),
        );
        wake(
            &mut board,
            "director",
            Some("general"),
            "running",
            Some("long"),
        );
        let turns = board
            .list_channel_turns("2026-01-01T04:00:00Z", 50)
            .unwrap();
        assert_eq!(ids(&turns), ["long", "new"]);
        assert_eq!(turns[0].claimed_channels, ["general"]);
        assert!(turns[0].turn.ended_at.is_none());
    }

    #[test]
    fn list_channel_turns_unclaimed_turn_has_no_channels() {
        let (_dir, mut board) = temp_board();
        turn(
            &mut board,
            "t1",
            "director",
            None,
            "2026-01-01T00:00:00Z",
            Some("2026-01-01T00:01:00Z"),
        );
        // A wake claimed by another (older, finished) turn is not this turn's.
        turn(
            &mut board,
            "other",
            "director",
            None,
            "2025-12-31T00:00:00Z",
            Some("2025-12-31T00:01:00Z"),
        );
        wake(
            &mut board,
            "director",
            Some("intake"),
            "done",
            Some("other"),
        );
        let turns = board
            .list_channel_turns("2026-01-01T00:00:00Z", 50)
            .unwrap();
        assert_eq!(ids(&turns), ["t1"]);
        assert!(turns[0].claimed_channels.is_empty());
    }

    #[test]
    fn list_queued_channels_counts_pending_non_lead_wakes_only() {
        let (_dir, mut board) = temp_board();
        board
            .create_build("alpha", None, "main", "ab/alpha", "/tmp/alpha", None, 10)
            .unwrap();
        wake(&mut board, "director", Some("intake"), "pending", None);
        wake(&mut board, "director", Some("merges"), "running", None);
        wake(&mut board, "director", Some("escalations"), "done", None);
        wake(&mut board, "lead:alpha", Some("general"), "pending", None);
        wake(&mut board, "external:bot", Some("general"), "pending", None);
        wake(&mut board, "external", Some("general"), "pending", None);
        wake(&mut board, "director", Some("alpha"), "pending", None);
        wake(&mut board, "director", None, "pending", None);
        let queued = board.list_queued_channels().unwrap();
        assert_eq!(queued.into_iter().collect::<Vec<_>>(), ["intake"]);
    }
}

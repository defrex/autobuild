//! Resume engine (T-41 CP5, ADR 010): coordinator candidate selection and the continuation
//! prompt for resumed sessions. Eligibility itself is the pure
//! [`crate::board::lifecycle::eligible`].

use anyhow::Result;

use crate::board::lifecycle::{Ineligible, PromptDelivery, ResumeContext, eligible};
use crate::board::{Board, Message, TurnRun};
use crate::runner::LaunchMode;

/// Byte bound for the rendered Board delta (same as fresh prompts' message sections).
pub const CONTINUATION_DELTA_MAX_BYTES: usize = 32 * 1024;

/// A resumable candidate and how to launch it.
#[derive(Debug, Clone)]
pub struct ResumePlan {
    pub candidate: TurnRun,
    pub mode: LaunchMode,
    /// The candidate's delivery record (the base of the cumulative record).
    pub prev_delivery: PromptDelivery,
}

/// Coordinator resume pre-check: the actor's latest finished turn must pass [`eligible`] and
/// carry a parsable delivery record. `Ok(Err(_))` means "launch fresh" with the reason.
pub fn coordinator_resume_plan(
    board: &Board,
    actor: &str,
    ctx: &ResumeContext,
) -> Result<std::result::Result<ResumePlan, Ineligible>> {
    let Some(candidate) = board.latest_finished_turn_for_actor(actor)? else {
        return Ok(Err(Ineligible::Outcome(None)));
    };
    turn_resume_plan(board, candidate, ctx, true)
}

/// Resume pre-check for a specific turn (specialists resume the turn linked to their job).
pub fn turn_resume_plan(
    board: &Board,
    candidate: TurnRun,
    ctx: &ResumeContext,
    require_delivery: bool,
) -> Result<std::result::Result<ResumePlan, Ineligible>> {
    let depth = board.resume_chain_depth(&candidate.id, ctx.max_resume_chain)?;
    if let Err(reason) = eligible(&candidate, depth, ctx) {
        return Ok(Err(reason));
    }
    let prev_delivery = match candidate
        .prompt_delivery
        .as_deref()
        .and_then(PromptDelivery::parse)
    {
        Some(d) => d,
        None if require_delivery => return Ok(Err(Ineligible::NoDelivery)),
        None => PromptDelivery::new(),
    };
    let Some(session_id) = candidate.runner_session_id.clone() else {
        return Ok(Err(Ineligible::NoSession));
    };
    Ok(Ok(ResumePlan {
        mode: LaunchMode::Resume {
            session_id,
            from_turn_id: candidate.id.clone(),
        },
        candidate,
        prev_delivery,
    }))
}

/// Where a continuation delta read starts for one channel: `max(cursor, previous through)`, so
/// an `ab inbox --ack` the session ran is respected and nothing delivered is re-presented.
pub fn delta_since(cursor: i64, prev: &PromptDelivery, channel: &str) -> i64 {
    prev.through(channel).map_or(cursor, |t| t.max(cursor))
}

/// Oldest-first row bound of a coordinator prompt's per-channel read (fresh and continuation).
pub const PROMPT_READ_LIMIT: i64 = 100;

/// One bounded per-channel read for a coordinator prompt (runtime.md §1 delivery records).
#[derive(Debug, Clone)]
pub struct ChannelRead {
    /// Rows shown to the session (the actor's own posts filtered out).
    pub delta: ChannelDelta,
    /// The last row actually read (own posts included), else `since`: the record's `through`.
    pub through: i64,
}

/// Reads `channel` after `since` (oldest first, [`PROMPT_READ_LIMIT`] rows) for `actor`.
pub fn read_channel(board: &Board, actor: &str, channel: &str, since: i64) -> Result<ChannelRead> {
    let identity = crate::board::instances::canonical(board.conn(), actor)?;
    let raw = board.read_messages(Some(channel), None, Some(since), PROMPT_READ_LIMIT)?;
    let more_unread = board
        .count_messages_since(channel, since)?
        .saturating_sub(raw.len());
    let through = raw.last().map(|m| m.id).unwrap_or(since);
    Ok(ChannelRead {
        delta: ChannelDelta {
            channel: channel.to_string(),
            messages: raw
                .into_iter()
                .filter(|m| !m.authored_by(&identity))
                .collect(),
            more_unread,
        },
        through,
    })
}

/// Row bound of a specialist continuation's thread-scoped delta read.
pub const SPECIALIST_DELTA_LIMIT: i64 = 25;

/// A specialist continuation delta: the job's thread (or channel) after `since`, oldest first,
/// bounded to [`SPECIALIST_DELTA_LIMIT`] rows, the actor's own posts filtered out, with the rows
/// beyond the bound counted in `more_unread`.
pub fn read_specialist_delta(
    board: &Board,
    actor: &str,
    channel: &str,
    thread_id: Option<i64>,
    since: i64,
) -> Result<ChannelDelta> {
    let identity = crate::board::instances::canonical(board.conn(), actor)?;
    let raw = board.read_messages(
        Some(channel),
        thread_id,
        Some(since),
        SPECIALIST_DELTA_LIMIT,
    )?;
    let more_unread = board
        .count_thread_messages_since(channel, thread_id, since)?
        .saturating_sub(raw.len());
    Ok(ChannelDelta {
        channel: channel.to_string(),
        messages: raw
            .into_iter()
            .filter(|m| !m.authored_by(&identity))
            .collect(),
        more_unread,
    })
}

/// One channel's unseen messages for a continuation prompt.
#[derive(Debug, Clone)]
pub struct ChannelDelta {
    pub channel: String,
    pub messages: Vec<Message>,
    /// Rows beyond the bounded read that remain unread.
    pub more_unread: usize,
}

/// Inputs of [`compose_continuation_prompt`].
#[derive(Debug, Clone)]
pub struct ContinuationInput<'a> {
    pub prev_turn_id: &'a str,
    pub cause: Option<&'a str>,
    /// How long the interrupted turn ran (`turn_runs.duration_ms`).
    pub elapsed_ms: Option<i64>,
    pub ended_at: Option<&'a str>,
    pub new_turn_id: &'a str,
    pub updated_assignment: Option<&'a str>,
    pub deltas: &'a [ChannelDelta],
    /// Cross-channel messages of newly claimed wakes not yet delivered.
    pub cross_new: &'a [Message],
    /// Newly claimed wakes whose messages the session already saw (listed by ID only).
    pub cross_already_delivered: &'a [i64],
}

fn render_message(m: &Message) -> String {
    format!(
        "[#{}] {}: {}\n",
        m.id,
        crate::board::format_author_code(&m.author),
        m.body
    )
}

/// Renders messages up to `budget` bytes; returns the text and the omitted ID range, if any.
fn render_bounded(msgs: &[Message], budget: &mut usize) -> (String, Option<(i64, i64)>) {
    let mut out = String::new();
    let mut omitted: Option<(i64, i64)> = None;
    for m in msgs {
        let line = render_message(m);
        if omitted.is_none() && line.len() <= *budget {
            *budget -= line.len();
            out.push_str(&line);
        } else {
            omitted = Some(match omitted {
                None => (m.id, m.id),
                Some((a, b)) => (a.min(m.id), b.max(m.id)),
            });
        }
    }
    (out, omitted)
}

/// The prompt a resumed session receives instead of the full rebuilt prompt: an interruption
/// notice, an optional updated assignment, and the Board delta the session has not yet seen.
pub fn compose_continuation_prompt(input: &ContinuationInput<'_>) -> String {
    let mut out = String::new();
    out.push_str("# Autobuild: session resumed\n\n");
    out.push_str(&format!(
        "Your previous turn `{}` was interrupted{}{}{}. This is a new turn: `AB_TURN_ID={}`.\n",
        input.prev_turn_id,
        input.cause.map(|c| format!(" ({c})")).unwrap_or_default(),
        input
            .elapsed_ms
            .map(|ms| format!(" after {}", crate::duration_fmt::format_elapsed_ms(ms)))
            .unwrap_or_default(),
        input
            .ended_at
            .map(|t| format!(" (ended {t})"))
            .unwrap_or_default(),
        input.new_turn_id
    ));
    out.push_str(
        "Before anything else, check `git status` and `git diff` for uncommitted work from the interrupted turn, then continue where you left off.\n",
    );
    if let Some(assignment) = input.updated_assignment {
        out.push_str("\n## Updated Assignment\n\n");
        out.push_str(assignment.trim_end());
        out.push('\n');
    }
    let mut budget = CONTINUATION_DELTA_MAX_BYTES;
    let any_delta = input.deltas.iter().any(|d| !d.messages.is_empty());
    if any_delta || !input.cross_new.is_empty() || !input.cross_already_delivered.is_empty() {
        out.push_str("\n## New on the Board since your last turn\n");
    } else {
        out.push_str("\nNo new Board messages since your last turn.\n");
    }
    for d in input.deltas {
        if d.messages.is_empty() && d.more_unread == 0 {
            continue;
        }
        out.push_str(&format!("\n### #{}\n\n", d.channel));
        let (text, omitted) = render_bounded(&d.messages, &mut budget);
        out.push_str(&text);
        if let Some((a, b)) = omitted {
            out.push_str(&format!(
                "(messages #{a}–#{b} omitted for size; run `ab msg read {}`)\n",
                d.channel
            ));
        }
        if d.more_unread > 0 {
            let through = d.messages.last().map(|m| m.id).unwrap_or_default();
            out.push_str(&format!(
                "({} more unread after #{through}; run `ab inbox`)\n",
                d.more_unread
            ));
        }
    }
    if !input.cross_new.is_empty() || !input.cross_already_delivered.is_empty() {
        out.push_str("\n### Cross-Channel Mentions\n\n");
        let (text, omitted) = render_bounded(input.cross_new, &mut budget);
        out.push_str(&text);
        if let Some((a, b)) = omitted {
            out.push_str(&format!("(mentions #{a}–#{b} omitted for size)\n"));
        }
        if !input.cross_already_delivered.is_empty() {
            let ids: Vec<String> = input
                .cross_already_delivered
                .iter()
                .map(|i| format!("#{i}"))
                .collect();
            out.push_str(&format!(
                "Already delivered earlier in this session: {}\n",
                ids.join(", ")
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests;

//! Native Rust Terminal UI (`ratatui` + `crossterm`) for Autobuild 2.0.
//!
//! Queries `.autobuild/board.db` directly via [`Board`] and tails live turn
//! transcripts from `.autobuild/artifacts/runs/` with zero HTTP overhead.

pub(crate) mod agent_stream;
pub mod app;
pub mod attachments;
#[cfg(feature = "desktop-launcher")]
pub mod chooser;
pub mod clipboard;
pub mod clipboard_copy;
pub mod composer;
pub mod data;
pub mod dm;
mod inspect;
type Profile = Arc<crate::context::RuntimeContext>;
pub mod markdown;
pub mod palette;
pub(crate) mod probe;
#[cfg(test)]
mod probe_loop_tests;
pub mod record;
pub mod selection;
pub mod terminal;
pub mod ui;
pub mod update;
pub mod update_worker;

use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{DateTime, Utc};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{self, Event, KeyEvent, KeyEventKind};

use crate::supervisor::{SupervisorLogBuffer, SupervisorLogSink};

use crate::board::Message;
pub use app::{
    App, AppAction, BuildStatusInfo, BuildTreeRow, DashboardFocus, FeedItem, GanttWindow,
    HitRegions, ScriptEvent, StatusTone, parse_frame_size, parse_input_script, parse_key_sequence,
};
use clipboard::{IngestJob, IngestWorker};
use clipboard_copy::{CopyCmd, CopySequencer, CopyWorker};
use composer::DirectorDraft;
use data::{TuiDataLoader, TuiPollUpdate};
use palette::{ProbedColors, derive_pulse_palette};
use probe::{FilterOutput, ProbeReplyFilter, ProbeSlot};
use terminal::TerminalGuard;
use update_worker::{EXIT_DRAIN_LIMIT, UpdateJob, UpdateJobSink, UpdateWorker};

pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(200);
const EVENT_POLL_TIMEOUT: Duration = Duration::from_millis(100);
/// Shorter input-poll timeout used only while the Director is working, so the `● working`
/// pulse animates smoothly without raising idle redraw cost.
const ANIMATION_POLL_TIMEOUT: Duration = Duration::from_millis(50);
/// Input-poll timeout while a clipboard/path ingest request is in flight.
const INGEST_POLL_TIMEOUT: Duration = Duration::from_millis(50);

/// Fast poll only while the visible channel's reply indicator is animating.
fn event_poll_timeout(animating: bool) -> Duration {
    if animating {
        ANIMATION_POLL_TIMEOUT
    } else {
        EVENT_POLL_TIMEOUT
    }
}

/// After a normal exit, keep consuming color-probe replies until `sent_at` + this window so
/// a late reply does not reach the shell.
const EXIT_DRAIN_WINDOW: Duration = Duration::from_millis(200);

pub struct TuiOptions {
    pub profile: Option<Profile>,
    pub launch: crate::restart::LaunchContext,
    pub repo_root: PathBuf,
    pub fixture_label: Option<String>,
    pub supervisor_logs: Option<Arc<SupervisorLogBuffer>>,
    pub log_sink: Option<SupervisorLogSink>,
    pub external_shutdown: Option<Arc<AtomicBool>>,
    pub supervisor_finished: Option<Arc<AtomicBool>>,
    pub poll_interval: Duration,
    /// Background GitHub Releases update checker (ADR 021 §1); `None` for fixtures, headless
    /// rendering and when disabled. Dropped with the TUI when [`run_live`] returns.
    pub update_checker: Option<crate::updates::UpdateChecker>,
    /// Mirrors [`App::has_unsent_draft`] after every input pump, for the supervisor's
    /// draft-safe `when_idle` restart (ADR 021 §4).
    pub unsent_draft: Option<Arc<AtomicBool>>,
}

impl TuiOptions {
    pub fn standalone(repo_root: PathBuf, fixture_label: Option<String>) -> Self {
        Self::with_launch(
            repo_root,
            fixture_label,
            crate::restart::LaunchContext::capture(),
        )
    }
    pub fn with_launch(
        repo_root: PathBuf,
        fixture_label: Option<String>,
        launch: crate::restart::LaunchContext,
    ) -> Self {
        Self {
            profile: None,
            launch,
            repo_root,
            fixture_label,
            supervisor_logs: None,
            log_sink: None,
            external_shutdown: None,
            supervisor_finished: None,
            poll_interval: DEFAULT_POLL_INTERVAL,
            update_checker: None,
            unsent_draft: None,
        }
    }
}

/// Where [`AppAction::CopySelection`] goes: the live clipboard pipeline, or a recorder in
/// tests. Headless rendering never uses a sink (it simulates the copy).
pub(crate) trait CopySink {
    fn copy(&mut self, app: &mut App, text: String, now: Instant);
}

/// Test sink: records copy requests without touching any clipboard.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct RecordingCopy {
    pub requests: Vec<String>,
}

#[cfg(test)]
impl CopySink for RecordingCopy {
    fn copy(&mut self, _app: &mut App, text: String, _now: Instant) {
        self.requests.push(text);
    }
}

/// The live copy pipeline: the pure sequencer orders requests, the worker runs the local
/// tool jobs, and OSC 52 goes to the terminal.
struct LiveCopy {
    seq: CopySequencer,
    worker: CopyWorker,
    cmds: Vec<CopyCmd>,
}

impl CopySink for LiveCopy {
    fn copy(&mut self, _app: &mut App, text: String, now: Instant) {
        let cmds = self.seq.request(text, now);
        self.cmds.extend(cmds);
    }
}

impl LiveCopy {
    fn new() -> Self {
        Self {
            seq: CopySequencer::new(),
            worker: CopyWorker::new(),
            cmds: Vec::new(),
        }
    }

    /// Drains job events into the sequencer, runs its watchdogs, and executes every pending
    /// command (OSC 52 writes, job starts/terminations, toasts).
    fn service(&mut self, app: &mut App, guard: &mut TerminalGuard, now: Instant) {
        for (id, ev) in self.worker.drain() {
            let cmds = self.seq.local_event(id, ev, now);
            self.cmds.extend(cmds);
        }
        let cmds = self.seq.tick(now);
        self.cmds.extend(cmds);
        for cmd in std::mem::take(&mut self.cmds) {
            match cmd {
                CopyCmd::WriteOsc52(text) => {
                    let _ = guard.write_osc52(&text);
                }
                CopyCmd::StartLocal { id, text } => self.worker.start(id, text),
                CopyCmd::TerminateLocal { id } => self.worker.terminate(id),
                CopyCmd::Toast(kind) => app.show_toast(kind, now),
            }
        }
    }

    fn active(&self) -> bool {
        self.seq.is_active() || !self.cmds.is_empty()
    }

    /// Releases a proven holder (so the clipboard outlives `ab ui`) and kills the rest.
    fn shutdown(&mut self) {
        self.worker.shutdown(self.seq.release_candidate());
    }
}

/// Per-iteration control flags produced by [`dispatch_event`].
#[derive(Debug, Default)]
struct LoopFlags {
    force_refresh: bool,
    quit_now: bool,
    /// A DM operation to run off the UI thread (`OpenDm`, `NewChat`, `ArchiveDm`), started by
    /// the run loop.
    dm_op: Option<dm::DmOp>,
}

/// Runs `ab dm open` / `dm new` / `dm archive` semantics on a one-shot thread and sends the
/// result to `tx`.
fn spawn_dm_op(
    profile: Option<Profile>,
    repo_root: PathBuf,
    op: dm::DmOp,
    tx: mpsc::Sender<dm::DmOpDone>,
) {
    std::thread::spawn(move || {
        let result = if let Some(ctx) = profile {
            data::profile_dm(&ctx, &op)
        } else {
            match &op {
                dm::DmOp::Open(peer) => {
                    data::open_dm(&repo_root, peer).map(|id| (peer.clone(), id))
                }
                dm::DmOp::New { runner, model } => {
                    data::new_chat(&repo_root, runner, model.as_deref())
                }
                dm::DmOp::Archive { peer, .. } => {
                    data::archive_dm(&repo_root, peer).map(|id| (peer.clone(), id))
                }
            }
        };
        let _ = tx.send(dm::DmOpDone { op, result });
    });
}

/// The [`dm::DmOp`] of a DM action, if `action` is one.
fn dm_op_of(action: &AppAction) -> Option<dm::DmOp> {
    match action {
        AppAction::OpenDm { peer } => Some(dm::DmOp::Open(peer.clone())),
        AppAction::NewChat { runner, model } => Some(dm::DmOp::New {
            runner: runner.clone(),
            model: model.clone(),
        }),
        AppAction::ArchiveDm { peer } => Some(dm::DmOp::Archive {
            peer: peer.clone(),
            id: crate::board::dm_channel_id(peer),
        }),
        _ => None,
    }
}

/// Routes one terminal input event to the app and performs the resulting [`AppAction`].
#[allow(clippy::too_many_arguments)]
fn dispatch_event(
    ev: Event,
    app: &mut App,
    loader: &mut TuiDataLoader,
    ingest: &mut IngestWorker,
    copy: &mut dyn CopySink,
    jobs: &mut dyn UpdateJobSink,
    last_hits: &HitRegions,
    flags: &mut LoopFlags,
) {
    let action = match ev {
        Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
            app.handle_key(key)
        }
        Event::Mouse(mouse) => app.handle_mouse(mouse, last_hits),
        Event::Paste(text) => app.handle_paste(&text),
        Event::Resize(..) => {
            // A reflow: selections anchored to the old wrapping never survive.
            app.bump_view_epoch();
            AppAction::None
        }
        _ => AppAction::None,
    };
    match action {
        AppAction::CopySelection { text } => {
            let now = app.instant_now();
            copy.copy(app, text, now);
        }
        AppAction::Quit => flags.quit_now = true,
        AppAction::SelectionChanged => flags.force_refresh = true,
        AppAction::OpenDm { .. } | AppAction::NewChat { .. } | AppAction::ArchiveDm { .. } => {
            // An archive already moved the selection: reload the newly selected feed now, so
            // the archived chat's messages never render under the next chat's title.
            flags.force_refresh |= matches!(action, AppAction::ArchiveDm { .. });
            if let Some(op) = dm_op_of(&action)
                && app.begin_dm_op(op.clone())
            {
                flags.dm_op = Some(op);
            }
        }
        AppAction::SendChannelMessage { channel_id, draft } => {
            flags.force_refresh |= dispatch_channel_send(app, &channel_id, &draft, |cid, d| {
                loader.post_channel_message(cid, &d.text, &d.attachments)
            });
        }
        AppAction::ReadClipboard { channel_id } => {
            let res = ingest.submit(IngestJob::Clipboard);
            app.note_ingest_submit(res, true, channel_id);
        }
        AppAction::IngestPath {
            path,
            raw,
            channel_id,
        } => {
            match ingest.submit(IngestJob::Path {
                path,
                raw: raw.clone(),
            }) {
                Ok(id) => app.note_ingest_submit(Ok(id), false, channel_id),
                Err(msg) => {
                    // Never lose the paste: insert the raw text verbatim into its channel.
                    app.insert_raw_paste(&channel_id, &raw);
                    app.note_ingest_submit(Err(msg), false, channel_id);
                }
            }
        }
        AppAction::RunUpgrade { .. } | AppAction::RequestRestartNow { .. }
            if app.inspection.profile =>
        {
            app.show_toast(
                app::ToastKind::Warn("Upgrade filing requires a checkout".into()),
                app.instant_now(),
            );
        }
        AppAction::RunUpgrade {
            job_id,
            current,
            update,
        } => {
            jobs.publish_input(app);
            jobs.submit(UpdateJob::RunUpgrade {
                retry: app.update_jobs.retry(&update.version),
                id: job_id,
                current,
                update,
            });
        }
        AppAction::RequestRestartNow { job_id, version } => {
            jobs.submit(UpdateJob::RequestRestartNow {
                id: job_id,
                version,
            });
        }
        AppAction::None => {}
    }
}

/// Input seam for the live loop so `pump_input` / `exit_drain` can be driven by a
/// virtual clock in tests.
pub(crate) trait EventSource {
    fn now(&self) -> Instant;
    fn poll(&mut self, timeout: Duration) -> io::Result<bool>;
    fn read(&mut self) -> io::Result<Event>;
}

/// The real terminal: `Instant::now` + crossterm's `event::poll` / `event::read`.
struct CrosstermSource;

impl EventSource for CrosstermSource {
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn poll(&mut self, timeout: Duration) -> io::Result<bool> {
        event::poll(timeout)
    }
    fn read(&mut self) -> io::Result<Event> {
        event::read()
    }
}

/// Delivers filter outputs in order, stopping (and dropping the rest) on `Break`.
fn drain_outputs(
    out: &mut Vec<FilterOutput>,
    on: &mut impl FnMut(FilterOutput) -> ControlFlow<()>,
) -> ControlFlow<()> {
    for o in out.drain(..) {
        on(o)?;
    }
    ControlFlow::Continue(())
}

/// Waits up to `base` for input, then drains every queued event through the probe reply
/// filter, handing its outputs to `on`.
///
/// Invariant: this never returns while the filter holds a header prefix. While a prefix is
/// held it polls only until the hold's deadline, so `draw()` / `poll_updates` never run
/// during a hold and bytes that queued while the loop was busy are read as one burst at
/// the same `now` (never mistaken for a gap). Disarmed, the call sequence is exactly
/// `poll(base)`, then `read` + `poll(0)` until it reports no input.
fn pump_input<S: EventSource>(
    src: &mut S,
    filter: &mut ProbeReplyFilter,
    base: Duration,
    mut on: impl FnMut(FilterOutput) -> ControlFlow<()>,
) -> io::Result<ControlFlow<()>> {
    let (mut wait, mut out) = (base, Vec::new());
    loop {
        if let Some(deadline) = filter.next_deadline() {
            wait = deadline.saturating_duration_since(src.now());
        }
        let got = src.poll(wait)?;
        if got {
            let ev = src.read()?;
            filter.push(ev, src.now(), &mut out);
        } else {
            filter.expire(src.now(), &mut out);
        }
        // Outputs after a Quit are dropped.
        if drain_outputs(&mut out, &mut on).is_break() {
            return Ok(ControlFlow::Break(()));
        }
        if !got && filter.next_deadline().is_none() {
            return Ok(ControlFlow::Continue(()));
        }
        wait = Duration::ZERO;
    }
}

/// After a normal loop exit, keeps feeding input through the filter (discarding outputs)
/// until it disarms or `deadline` passes, so a late probe reply is not echoed into the
/// shell. Poll/read errors end the drain silently.
fn exit_drain<S: EventSource>(src: &mut S, filter: &mut ProbeReplyFilter, deadline: Instant) {
    let mut scratch = Vec::new();
    loop {
        let now = src.now();
        if !filter.is_armed() || now >= deadline {
            break;
        }
        match src.poll(deadline.saturating_duration_since(now)) {
            Ok(true) => match src.read() {
                Ok(ev) => {
                    filter.push(ev, src.now(), &mut scratch);
                    scratch.clear();
                }
                Err(_) => break,
            },
            Ok(false) => {}
            Err(_) => break,
        }
    }
}

/// Records a probe reply and recomputes the pulse palette.
fn apply_probe_reply(
    app: &mut App,
    probed: &mut ProbedColors,
    slot: ProbeSlot,
    rgb: Option<palette::Rgb>,
) {
    match slot {
        ProbeSlot::Background => probed.background = rgb,
        ProbeSlot::Cyan => probed.cyan = rgb,
    }
    app.pulse_palette = derive_pulse_palette(*probed);
}

/// The live loop's handler for one filter output.
#[allow(clippy::too_many_arguments)]
fn handle_output(
    o: FilterOutput,
    app: &mut App,
    loader: &mut TuiDataLoader,
    ingest: &mut IngestWorker,
    copy: &mut dyn CopySink,
    jobs: &mut dyn UpdateJobSink,
    last_hits: &HitRegions,
    flags: &mut LoopFlags,
    probed: &mut ProbedColors,
) -> ControlFlow<()> {
    match o {
        FilterOutput::Deliver(ev) => {
            dispatch_event(ev, app, loader, ingest, copy, jobs, last_hits, flags);
            if flags.quit_now {
                return ControlFlow::Break(());
            }
        }
        FilterOutput::Reply(slot, rgb) => apply_probe_reply(app, probed, slot, rgb),
    }
    ControlFlow::Continue(())
}

/// True when the OSC 11 / OSC 4;6 color probe should be sent: truecolor terminals without
/// `NO_COLOR` (set and non-empty). Mirrors crossterm 0.28, where a non-Unicode `NO_COLOR` value
/// counts as absent (callers pass `std::env::var("NO_COLOR").ok()`).
fn color_probe_enabled(truecolor: bool, no_color: Option<&str>) -> bool {
    truecolor && no_color.is_none_or(str::is_empty)
}

/// Sends the OSC 11 / OSC 4;6 color probe (unix truecolor terminals only) and returns the
/// matching reply filter plus `sent_at`.
#[cfg(unix)]
fn start_color_probe(
    guard: &mut TerminalGuard,
    truecolor: bool,
) -> (ProbeReplyFilter, Option<Instant>) {
    if truecolor {
        let sent_at = guard.send_color_queries();
        (ProbeReplyFilter::armed(), Some(sent_at))
    } else {
        (ProbeReplyFilter::disarmed(), None)
    }
}

#[cfg(not(unix))]
fn start_color_probe(
    _guard: &mut TerminalGuard,
    _truecolor: bool,
) -> (ProbeReplyFilter, Option<Instant>) {
    (ProbeReplyFilter::disarmed(), None)
}

/// Why [`run_live`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiExit {
    /// The user quit (`q` / `Ctrl-C` key).
    Quit,
    /// `external_shutdown` became true (a signal, or the supervisor ending, e.g. for a restart).
    /// Never a user quit on its own: the caller tracks signals separately.
    Shutdown,
}

/// Runs the interactive live TUI until the user quits (`q` / `Ctrl-C`) or
/// `external_shutdown` becomes true, and reports which one ended it.
pub fn run_live(opts: TuiOptions) -> Result<TuiExit> {
    // A named binding (never `let _ =`) keeps the checker alive until `run_live` returns on any
    // path, so it stops with the TUI. The badge reads its snapshot before every draw.
    let _update_checker = opts.update_checker;
    let update_reader = _update_checker
        .as_ref()
        .map(crate::updates::UpdateChecker::reader);
    let fixture_release = fixture_update(opts.fixture_label.as_deref());
    let mut loader = TuiDataLoader::new(opts.repo_root.clone());
    loader.profile = opts.profile.clone();
    // Only the live loop offers just the chat harnesses on `PATH`, read once here (ADR 027 §2).
    loader.set_harness_probe(data::HarnessProbe::Path(std::env::var_os("PATH")));
    let fixture = opts.fixture_label.is_some();
    let mut app = App::new(opts.fixture_label);
    app.restart_foreground = opts.unsent_draft.is_some();
    app.truecolor = app::colorterm_supports_truecolor(std::env::var("COLORTERM").ok().as_deref());

    let initial = loader.load_full(app.active_feed_load_target())?;
    app.apply_snapshot(initial);
    if let Some(buf) = &opts.supervisor_logs {
        app.supervisor_logs = buf.snapshot();
    }

    let mut guard = TerminalGuard::enter(opts.log_sink)?;
    // Probe before the first draw; replies are consumed by the input filter whenever they
    // arrive (see `probe`), so startup never waits on the terminal.
    let (mut filter, sent_at) = start_color_probe(
        &mut guard,
        color_probe_enabled(app.truecolor, std::env::var("NO_COLOR").ok().as_deref()),
    );
    let mut probed = ProbedColors::default();
    let mut src = CrosstermSource;
    let mut last_poll = Instant::now();
    let anim_start = Instant::now();
    // Clipboard/dropped-path ingestion lives only here: headless rendering never creates it.
    // Declared after `guard`, so on `?` error exits and panic unwinds its `Drop` (which kills
    // in-flight clipboard tool groups) runs before the terminal is restored.
    let mut ingest = IngestWorker::new();
    // Copy-on-select clipboard writes; like `ingest`, live mode only.
    let mut copy = LiveCopy::new();
    let mut jobs = UpdateWorker::new(
        opts.repo_root.clone(),
        opts.launch,
        fixture || opts.profile.is_some(),
        opts.unsent_draft,
    );
    jobs.publish_input(&app);
    let mut reload = false;
    // Off-thread DM operations (ADR 025, ADR 027): one-shot threads report back here.
    let (dm_tx, dm_rx) = mpsc::channel::<dm::DmOpDone>();

    let exit = loop {
        if let Some(shutdown) = &opts.external_shutdown
            && shutdown.load(Ordering::SeqCst)
        {
            break TuiExit::Shutdown;
        }
        if let Some(finished) = &opts.supervisor_finished
            && finished.load(Ordering::SeqCst)
        {
            app.supervisor_stopped = true;
        }
        if let Some(buf) = &opts.supervisor_logs {
            app.supervisor_logs = buf.snapshot();
        }

        for (id, outcome) in ingest.poll(Instant::now()) {
            app.apply_ingest_result(id, outcome);
        }
        let mut job_refresh = false;
        for done in jobs.poll() {
            job_refresh |= app.apply_update_job_result(done);
        }
        // Reconcile optimistic PRs even if a poll already saw the merge, and
        // reflect live restart requests before another click can override them.
        reload |= job_refresh;
        if reload && (job_refresh || last_poll.elapsed() >= opts.poll_interval) {
            last_poll = Instant::now();
            match loader.load_full(app.active_feed_load_target()) {
                Ok(snap) => {
                    app.apply_snapshot(snap);
                    app.last_error = None;
                    reload = false;
                }
                Err(err) => app.last_error = Some(format!("{err:#}")),
            }
        }
        app.available_update = update_reader
            .as_ref()
            .and_then(crate::updates::UpdateSnapshot::get)
            .or_else(|| fixture_release.clone());

        app.expire_toast(Instant::now());
        app.anim_elapsed = anim_start.elapsed();
        let mut last_hits = HitRegions::default();
        guard.terminal_mut().draw(|frame| {
            last_hits = ui::render(frame, &app);
        })?;
        app.sync_layout_metrics(&last_hits);

        let mut flags = LoopFlags::default();
        let mut base = event_poll_timeout(app.visible_channel_replying());
        if ingest.busy() || copy.active() || jobs.busy() || app.dm_op_pending.is_some() {
            // Surface ingest, copy and DM-open results promptly without raising idle redraw cost.
            base = base.min(INGEST_POLL_TIMEOUT);
        }
        let now = Instant::now();
        if let Some(due) = app.autoscroll_due(now) {
            base = base.min(due.max(Duration::from_millis(1)));
        }
        if let Some(rem) = app.toast_remaining(now) {
            base = base.min(rem.max(Duration::from_millis(1)));
        }
        // A `Break` (Quit) is mirrored in `flags.quit_now`, checked below.
        let _ = pump_input(&mut src, &mut filter, base, |o| {
            handle_output(
                o,
                &mut app,
                &mut loader,
                &mut ingest,
                &mut copy,
                &mut jobs,
                &last_hits,
                &mut flags,
                &mut probed,
            )
        })?;
        jobs.publish_input(&app);

        if flags.quit_now || app.should_quit {
            break TuiExit::Quit;
        }

        let now = Instant::now();
        app.tick_autoscroll(&last_hits, now);
        copy.service(&mut app, &mut guard, now);

        if let Some(op) = flags.dm_op.take() {
            spawn_dm_op(
                opts.profile.clone(),
                opts.repo_root.clone(),
                op,
                dm_tx.clone(),
            );
        }
        // Drained right before the poll, so a just-opened DM is selected and loaded in the same
        // iteration and the previous channel's messages never render under its title.
        while let Ok(done) = dm_rx.try_recv() {
            flags.force_refresh |= app.finish_dm_op(done);
        }

        if !reload && (flags.force_refresh || last_poll.elapsed() >= opts.poll_interval) {
            last_poll = Instant::now();
            let target = app.active_feed_load_target().cloned();
            match loader.poll_updates(target.as_ref()) {
                Ok(TuiPollUpdate::Full(snap)) => {
                    app.apply_snapshot(*snap);
                    app.last_error = None;
                }
                Ok(TuiPollUpdate::AgentStreamOnly {
                    agent_turn,
                    events,
                    raw_lines,
                    pos,
                    live_tokens,
                }) => {
                    app.apply_agent_stream(agent_turn.map(|b| *b), events, raw_lines, pos);
                    app.loaded_agent_live_tokens = live_tokens;
                    app.last_error = None;
                }
                Ok(TuiPollUpdate::Unchanged) => {
                    app.last_error = None;
                }
                Err(err) => {
                    app.last_error = Some(format!("{err:#}"));
                }
            }
        }
    };

    // Give an in-flight upgrade (or restart request) a bounded chance to finish, so a
    // quit right after `[Upgrade]` does not strand an adapter create before its mirror.
    if jobs.busy() {
        app.set_notice("Finishing upgrade request…", false);
        let _ = guard.terminal_mut().draw(|frame| {
            let _ = ui::render(frame, &app);
        });
        let _ = jobs.drain(EXIT_DRAIN_LIMIT);
    }

    // Kill in-flight clipboard tools before the exit drain so quit never waits on them. A
    // proven copy holder is released instead, so the copied text outlives `ab ui`.
    copy.shutdown();
    ingest.shutdown();

    // Normal exits only: error exits (`?` on draw/poll/read above) skip this drain, so a
    // reply still in flight at that moment may reach the shell.
    if let Some(sent_at) = sent_at {
        exit_drain(&mut src, &mut filter, sent_at + EXIT_DRAIN_WINDOW);
    }

    Ok(exit)
}

/// Posts `draft` to `channel_id` exactly once via `post` and applies the result to `app` (the
/// channel's draft is only cleared on success). Returns true when the Board should be
/// refreshed.
pub(crate) fn dispatch_channel_send(
    app: &mut App,
    channel_id: &str,
    draft: &DirectorDraft,
    post: impl FnOnce(&str, &DirectorDraft) -> Result<Message>,
) -> bool {
    match post(channel_id, draft) {
        Ok(_) => {
            app.last_error = None;
            app.finish_channel_send(channel_id, Ok(draft.attachments.len()));
            true
        }
        Err(err) => {
            app.finish_channel_send(channel_id, Err(format!("{err:#}")));
            false
        }
    }
}

/// Renders the TUI headlessly into [`TestBackend`] at `(width, height)`, optionally
/// replaying scripted key presses, and returns trimmed plain-text lines without touching
/// the real terminal or mutating Board read cursors/wakes.
///
/// This reads the real clock on every call (appropriate for dumps of a live Board), so two
/// calls can differ once time-relative output such as the Gantt crosses a column boundary.
/// Callers that compare frames (tests, `--fixture --dump-frame`) must build the fixture
/// with [`FixtureWorkspace::create_at`](crate::fixtures::FixtureWorkspace::create_at) and
/// render with [`render_frame_to_string_at`], both pinned to
/// [`fixture_fixed_now`](crate::fixtures::fixture_fixed_now).
pub fn render_frame_to_string(
    repo_root: &Path,
    width: u16,
    height: u16,
    keys: &[KeyEvent],
    fixture_label: Option<&str>,
) -> Result<String> {
    render_frame_to_string_at(repo_root, width, height, keys, fixture_label, None)
}

/// Like [`render_frame_to_string`], but with an optional fixed wall clock. With
/// `Some(now)`, the TUI's own time-relative computations (Gantt window, elapsed labels,
/// override/hold lines, and clock-sensitive key replay such as `[`/`]` zoom and Gantt
/// scrolling) use `now` instead of the real clock, so the output is reproducible across
/// processes.
///
/// Board-side expiry filters are not injected: the loader's reads of active runner
/// overrides and of the Director fallback-hold lease still compare `expires_at` against
/// the real clock. That is constant for the Showcase fixture, which seeds none of them, but a
/// fixture that seeds expiring rows would need those reads routed through `now` too.
pub fn render_frame_to_string_at(
    repo_root: &Path,
    width: u16,
    height: u16,
    keys: &[KeyEvent],
    fixture_label: Option<&str>,
    now: Option<DateTime<Utc>>,
) -> Result<String> {
    let events: Vec<ScriptEvent> = keys.iter().copied().map(ScriptEvent::Key).collect();
    render_script_to_string_at(repo_root, width, height, &events, fixture_label, now)
}

/// [`render_frame_to_string_at`] for a `--keys` script that may include mouse tokens.
pub fn render_script_to_string_at(
    repo_root: &Path,
    width: u16,
    height: u16,
    events: &[ScriptEvent],
    fixture_label: Option<&str>,
    now: Option<DateTime<Utc>>,
) -> Result<String> {
    let buffer = render_frame_to_buffer_at(repo_root, width, height, events, fixture_label, now)?;
    buffer_text(buffer, width, height)
}
pub fn render_profile(
    ctx: crate::context::RuntimeContext,
    width: u16,
    height: u16,
    events: &[ScriptEvent],
) -> Result<String> {
    let mut loader = TuiDataLoader::new(ctx.identity.state.clone());
    loader.profile = Some(Arc::new(ctx));
    let (_, buffer) = render_loader(loader, width, height, events, None, None)?;
    buffer_text(buffer, width, height)
}
fn buffer_text(buffer: ratatui::buffer::Buffer, width: u16, height: u16) -> Result<String> {
    let mut lines = Vec::with_capacity(height as usize);
    for y in 0..height {
        let mut row = String::with_capacity(width as usize);
        for x in 0..width {
            if let Some(cell) = buffer.cell((x, y)) {
                row.push_str(cell.symbol());
            }
        }
        lines.push(row.trim_end().to_string());
    }
    Ok(lines.join("\n"))
}

/// Applies one headless action. Strictly read-only: sends are simulated, the OS clipboard
/// and filesystem are never touched, and a copy only shows the simulated success toast.
/// Returns true on quit.
fn apply_headless_action(
    app: &mut App,
    loader: &mut TuiDataLoader,
    action: AppAction,
) -> Result<bool> {
    match action {
        AppAction::Quit => return Ok(true),
        AppAction::SelectionChanged => {
            let target = app.active_feed_load_target().cloned();
            let snap = loader.load_full(target.as_ref())?;
            app.apply_snapshot(snap);
        }
        AppAction::SendChannelMessage { channel_id, draft } => {
            app.finish_channel_send(&channel_id, Ok(draft.attachments.len()));
        }
        AppAction::CopySelection { text } => app.note_copy_simulated(&text),
        AppAction::OpenDm { peer } => {
            if let Some(id) = app
                .channels
                .iter()
                .find(|c| c.kind == "dm" && c.peer.as_deref() == Some(peer.as_str()))
                .map(|c| c.id.clone())
            {
                // Already on the Board: reopen it locally (an archived role chat comes back),
                // focus it, then load its real messages.
                if let Some(c) = app.channels.iter_mut().find(|c| c.id == id) {
                    c.archived_at = None;
                }
                app.focus_dm_channel(&id, &peer);
                reload_feed_keeping_local_chats(app, loader)?;
            } else {
                // Headless mode never writes to the Board: show a local, empty DM. No load, since
                // a snapshot would replace `app.channels` and drop the local row.
                let id = crate::board::dm_channel_id(&peer);
                app.focus_dm_channel(&id, &peer);
                app.reset_loaded_channel(&id);
            }
        }
        AppAction::NewChat { runner, model } => {
            // A local, empty chat for the next `<runner>-<n>`; nothing is written.
            let n = app
                .chat_agents
                .keys()
                .filter_map(|p| p.strip_prefix(&format!("{runner}-")))
                .filter_map(|n| n.parse::<u64>().ok())
                .max()
                .unwrap_or(0)
                + 1;
            let peer = format!("{runner}-{n}");
            let id = crate::board::dm_channel_id(&peer);
            app.chat_agents.insert(peer.clone(), (runner, model));
            app.focus_dm_channel(&id, &peer);
            app.reset_loaded_channel(&id);
        }
        AppAction::ArchiveDm { peer } => {
            // Archive locally (the App already moved the selection), then load the newly
            // selected feed so the archived chat's messages never show under the next title.
            let id = crate::board::dm_channel_id(&peer);
            if let Some(c) = app.channels.iter_mut().find(|c| c.id == id) {
                c.archived_at = Some("archived".into());
            }
            app.dm_archive_pending.remove(&id);
            reload_feed_keeping_local_chats(app, loader)?;
        }
        AppAction::RunUpgrade { .. } | AppAction::RequestRestartNow { .. } => {
            // The App already admitted the job (`[Upgrading…]` / `↻ Restarting…` show); headless
            // mode never writes to the Board.
        }
        AppAction::ReadClipboard { .. } | AppAction::IngestPath { .. } | AppAction::None => {
            // Never probe the OS clipboard or filesystem in headless mode.
        }
    }
    Ok(false)
}

/// Loads the selected feed headlessly but keeps the local chat state (archived rows, local
/// chats and chat agents), which a snapshot of the read-only Board would otherwise undo.
fn reload_feed_keeping_local_chats(app: &mut App, loader: &mut TuiDataLoader) -> Result<()> {
    let channels = app.channels.clone();
    let chat_agents = app.chat_agents.clone();
    let target = app.active_feed_load_target().cloned();
    let snap = loader.load_full(target.as_ref())?;
    app.apply_snapshot(snap);
    app.channels = channels;
    app.chat_agents = chat_agents;
    Ok(())
}

/// The deterministic mock release a fixture scenario publishes (only `update` has one); live
/// fixtures never start the real checker.
pub(crate) fn fixture_update(label: Option<&str>) -> Option<Arc<crate::updates::AvailableUpdate>> {
    use clap::ValueEnum;
    let scenario = crate::fixtures::FixtureScenario::from_str(label?, true).ok()?;
    scenario.mock_update().map(Arc::new)
}

/// Replays `events` headlessly and returns the final [`TestBackend`] buffer. A frame is
/// rendered before each mouse event so it hit-tests against fresh regions, exactly like the
/// live loop (draw, then input).
pub fn render_frame_to_buffer_at(
    repo_root: &Path,
    width: u16,
    height: u16,
    events: &[ScriptEvent],
    fixture_label: Option<&str>,
    now: Option<DateTime<Utc>>,
) -> Result<ratatui::buffer::Buffer> {
    render_headless(repo_root, width, height, events, fixture_label, now).map(|(_, b)| b)
}

/// [`render_frame_to_buffer_at`] that also returns the final [`App`] (for tests).
pub(crate) fn render_headless(
    repo_root: &Path,
    width: u16,
    height: u16,
    events: &[ScriptEvent],
    fixture_label: Option<&str>,
    now: Option<DateTime<Utc>>,
) -> Result<(App, ratatui::buffer::Buffer)> {
    render_loader(
        TuiDataLoader::new(repo_root.to_path_buf()),
        width,
        height,
        events,
        fixture_label,
        now,
    )
}
fn render_loader(
    mut loader: TuiDataLoader,
    width: u16,
    height: u16,
    events: &[ScriptEvent],
    fixture_label: Option<&str>,
    now: Option<DateTime<Utc>>,
) -> Result<(App, ratatui::buffer::Buffer)> {
    loader.read_only = true;
    let mut app = App::new(fixture_label.map(str::to_string));
    app.available_update = fixture_update(fixture_label);
    // Set before the initial load and key replay: some keys (zoom/scroll) read the clock.
    app.set_fixed_now(now);
    // One fixed instant: scripted clicks always fall inside the double-click window.
    app.fixed_instant = Some(Instant::now());

    let initial = loader.load_full(app.active_feed_load_target())?;
    app.apply_snapshot(initial);

    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend)?;
    // Like the live loop, draw before reading input, so keys that depend on the layout
    // (Gantt zoom and pan at this width, composer wrapping) see it.
    if !events.is_empty() {
        let mut hits = HitRegions::default();
        terminal.draw(|frame| {
            hits = ui::render(frame, &app);
        })?;
        app.sync_layout_metrics(&hits);
    }
    for ev in events {
        let action = match *ev {
            ScriptEvent::Key(key) => app.handle_key(key),
            ScriptEvent::Mouse(mouse) => {
                let mut hits = HitRegions::default();
                terminal.draw(|frame| {
                    hits = ui::render(frame, &app);
                })?;
                app.sync_layout_metrics(&hits);
                app.handle_mouse(mouse, &hits)
            }
        };
        if apply_headless_action(&mut app, &mut loader, action)? {
            break;
        }
    }

    let mut hits = HitRegions::default();
    terminal.draw(|frame| {
        hits = ui::render(frame, &app);
    })?;
    if hits.selection_invalid {
        app.sync_layout_metrics(&hits);
        terminal.draw(|frame| {
            let _ = ui::render(frame, &app);
        })?;
    }
    let buffer = terminal.backend().buffer().clone();
    Ok((app, buffer))
}

#[cfg(test)]
#[path = "selection_flow_tests.rs"]
mod selection_flow_tests;

#[cfg(test)]
#[path = "update_frame_tests.rs"]
mod update_frame_tests;

#[cfg(test)]
#[path = "dm_tests.rs"]
mod dm_tests;

#[cfg(test)]
#[path = "dashboard_tests.rs"]
mod dashboard_tests;

#[cfg(test)]
#[path = "narrow_layout_tests.rs"]
mod narrow_layout_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::Board;

    #[test]
    fn color_probe_disabled_under_no_color() {
        assert!(color_probe_enabled(true, None));
        assert!(!color_probe_enabled(true, Some("1")));
        // crossterm treats a set-but-empty NO_COLOR as unset.
        assert!(color_probe_enabled(true, Some("")));
        assert!(!color_probe_enabled(false, None));
        assert!(!color_probe_enabled(false, Some("1")));
    }
    use crate::config::board_db_path;
    use crate::fixtures::{FixtureScenario, FixtureWorkspace, fixture_fixed_now};

    #[test]
    fn event_poll_timeout_shortens_only_while_visible_channel_is_replying() {
        assert_eq!(event_poll_timeout(true), Duration::from_millis(50));
        assert_eq!(event_poll_timeout(false), EVENT_POLL_TIMEOUT);
        assert!(event_poll_timeout(true) < event_poll_timeout(false));
    }

    /// T-36: Shift+Enter in the composer adds lines and the composer box grows to fit them.
    #[test]
    fn headless_shift_enter_grows_composer_with_new_lines() {
        let fixture = FixtureWorkspace::create(FixtureScenario::Showcase, false).unwrap();
        let render = |keys: &str| {
            render_frame_to_string(
                fixture.repo_root(),
                120,
                40,
                &app::parse_key_sequence(keys).unwrap(),
                Some("showcase"),
            )
            .unwrap()
        };
        let divider_row = |frame: &str| {
            frame
                .lines()
                .position(|l| l.contains("├────"))
                .unwrap_or_else(|| panic!("no composer divider in frame:\n{frame}"))
        };
        let base = render("i,a");
        let multi = render("i,a,Shift+Enter,b,Shift+Enter,c");
        assert_eq!(
            divider_row(&base) - divider_row(&multi),
            2,
            "composer must grow by two rows:\n{multi}"
        );
        let lines: Vec<&str> = multi.lines().collect();
        let t = divider_row(&multi);
        assert!(lines[t + 1].contains("│ > a "), "{}", lines[t + 1]);
        assert!(lines[t + 2].contains("│   b "), "{}", lines[t + 2]);
        assert!(lines[t + 3].contains("│   c "), "{}", lines[t + 3]);
    }

    #[test]
    fn headless_frame_dumps_are_deterministic() {
        // T-78: pin both the fixture anchor and the render clock. With the wall clock, the
        // two renders differed by one Gantt column whenever a column boundary fell between
        // them.
        let now = fixture_fixed_now();
        let fixture = FixtureWorkspace::create_at(FixtureScenario::Showcase, false, now).unwrap();
        let dump = |root: &Path, at: DateTime<Utc>| {
            render_frame_to_string_at(root, 120, 40, &[], Some("showcase"), Some(at)).unwrap()
        };
        let a = dump(fixture.repo_root(), now);
        let b = dump(fixture.repo_root(), now);
        assert_eq!(a, b);

        // Independent of when the workspace was generated: a second workspace built at the
        // same anchor renders byte-identically.
        let other = FixtureWorkspace::create_at(FixtureScenario::Showcase, false, now).unwrap();
        assert_eq!(a, dump(other.repo_root(), now));

        // Non-vacuity: the injected clock really drives the Gantt. Moving it forward changes
        // the timeline rows, so the equalities above hold because the clock is pinned, not
        // because the Gantt is static.
        let later = dump(fixture.repo_root(), now + chrono::Duration::minutes(10));
        let gantt_a = gantt_rows(&a);
        assert!(!gantt_a.is_empty(), "no Gantt rows in frame:\n{a}");
        assert_ne!(
            gantt_a,
            gantt_rows(&later),
            "Gantt rows must move with the injected clock:\n{later}"
        );
    }

    /// The Builds panel's timeline header (ends in `NOW│`) followed by every Gantt row up to
    /// the panel's bottom border.
    fn gantt_rows(frame: &str) -> Vec<&str> {
        frame
            .lines()
            .skip_while(|line| !line.ends_with("NOW│"))
            .take_while(|line| !line.starts_with('└'))
            .collect()
    }

    /// T-56: a Showcase build with no turns yet (queued for its planner) keeps its fallback
    /// `▎plan` stage card; the queued idle tail must not paint over it.
    #[test]
    fn headless_dump_zero_turn_build_shows_fallback_stage_card() {
        let fixture = FixtureWorkspace::create(FixtureScenario::Showcase, false).unwrap();
        let board = Board::open(&board_db_path(fixture.repo_root())).unwrap();
        let build = board
            .get_build_by_slug("t-113-verify-retry-budget")
            .unwrap()
            .expect("zero-turn showcase build");
        assert!(
            board
                .list_turn_runs(Some(&build.id), 100)
                .unwrap()
                .is_empty(),
            "fixture build must have no turns"
        );
        let ticket = board
            .get_ticket(build.ticket_id.as_deref().expect("linked ticket"))
            .unwrap()
            .expect("ticket");
        assert_eq!(ticket.title, "Retry budget for flaky verify commands");
        drop(board);

        let frame =
            render_frame_to_string(fixture.repo_root(), 160, 60, &[], Some("showcase")).unwrap();
        let needle = "#t-113-verify-retry-budget".to_string();
        let line = frame
            .lines()
            .find(|l| l.contains(&needle))
            .unwrap_or_else(|| panic!("no row for {needle:?} in frame:\n{frame}"));
        assert!(line.contains("QUEUED"), "{line}");
        assert!(line.contains("▎plan"), "{line}");
        assert!(!line.contains('╌') && !line.contains('╍'), "{line}");
        assert!(!line.contains("queue"), "{line}");

        // Neighbouring rows still render as before in the same frame.
        assert!(frame.contains("├─#t-102-streaming-log-tailer"), "{frame}");
        assert!(frame.contains("╍ blocked ╍"), "{frame}");
    }

    #[test]
    fn test_backend_renders_showcase_and_responds_to_keys_without_mutating_cursors() {
        let fixture = FixtureWorkspace::create(FixtureScenario::Showcase, false).unwrap();

        let board_before = Board::open(&board_db_path(fixture.repo_root())).unwrap();
        let unreads_before = board_before.list_channel_unreads("user").unwrap();
        let wakes_before = board_before.list_pending_wakes(None).unwrap().len();
        drop(board_before);

        let frame_120 =
            render_frame_to_string(fixture.repo_root(), 120, 40, &[], Some("showcase")).unwrap();
        assert!(frame_120.contains(&format!("Autobuild {}", crate::updates::RUNNING_VERSION)));
        assert!(frame_120.contains("[FIXTURE: showcase]"));
        assert!(frame_120.contains(" Agents "));
        assert!(!frame_120.contains("Agents ("));
        assert!(!frame_120.contains("window:"));
        assert!(!frame_120.contains("[*] "));
        // CHANNEL column shows each ticket row's channel id (ADR 029).
        assert!(frame_120.contains("◈ #t-105-observability-v2"));
        assert!(frame_120.contains("COLLECTING"));
        assert!(frame_120.contains("QUEUED"));
        assert!(frame_120.contains("├─#t-102-streaming-log-tailer"));
        assert!(!frame_120.contains("Observability v2 integration"));
        assert!(frame_120.contains("Dashboard"));
        assert!(frame_120.contains("Channels"));
        assert!(frame_120.contains("NEEDS YOUR INPUT"));
        // Unified `#general` frame with `Pinned · HH:MM` on the right and no background working badge.
        assert!(frame_120.contains("┌ #general ─"));
        assert!(frame_120.contains("Pinned · "));
        assert!(!frame_120.contains("┌ Briefing ─"));
        assert!(!frame_120.contains("┌ @director ─"));
        assert!(!frame_120.contains("● working"));
        assert!(!frame_120.contains("last seen"));
        // Dark-tinted inline phase cards + dashed tails (no legend needed); the footer shows the
        // zoom keys while the Agents pane is focused.
        assert!(frame_120.contains("▎plan"));
        assert!(frame_120.contains("╍ blocked ╍"));
        assert!(frame_120.contains("↑/↓: zoom"));

        // Scripted keys: `j` zooms out and `BackTab` focuses the `#general` composer; `Tab`
        // focuses the channel list.
        let keys = parse_key_sequence("j,BackTab").unwrap();
        let frame_80 =
            render_frame_to_string(fixture.repo_root(), 80, 24, &keys, Some("showcase")).unwrap();
        assert!(frame_80.contains("Pinned · "));
        assert!(!frame_80.contains("[*] "));
        assert_ne!(frame_120, frame_80);

        let modal_keys = parse_key_sequence("Tab").unwrap();
        let frame_modal =
            render_frame_to_string(fixture.repo_root(), 120, 40, &modal_keys, Some("showcase"))
                .unwrap();
        assert!(frame_modal.contains("┌ Channels ─"));
        assert!(!frame_modal.contains("Channels ("));
        assert!(!frame_modal.contains("[*] "));
        assert!(frame_modal.contains("#escalations"));
        assert!(frame_modal.contains("#merges"));

        // Rendering & navigating must be strictly read-only (no cursor/wake mutations).
        let board_after = Board::open(&board_db_path(fixture.repo_root())).unwrap();
        let unreads_after = board_after.list_channel_unreads("user").unwrap();
        let wakes_after = board_after.list_pending_wakes(None).unwrap().len();
        assert_eq!(unreads_before, unreads_after);
        assert_eq!(wakes_before, wakes_after);
    }

    #[test]
    fn test_backend_renders_empty_fixture_cleanly() {
        let fixture = FixtureWorkspace::create(FixtureScenario::Empty, false).unwrap();
        let frame =
            render_frame_to_string(fixture.repo_root(), 100, 30, &[], Some("empty")).unwrap();
        assert!(frame.contains(&format!("Autobuild {}", crate::updates::RUNNING_VERSION)));
        assert!(frame.contains("[FIXTURE: empty]"));
        assert!(frame.contains(" Agents "));
        assert!(!frame.contains("Agents ("));
        assert!(!frame.contains("[*] "));
        assert!(frame.contains("(no agents running — post in #general below)"));
        assert!(frame.contains("┌ #general ─"));
        assert!(frame.contains("Pinned"));
        assert!(frame.contains("Nothing needs your input"));
        assert!(frame.contains("(no messages)"));
    }

    /// Renders `app` at 120x32 and returns the frame text.
    fn render_app_text(app: &App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
        terminal
            .draw(|frame| {
                ui::render(frame, app);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf.cell((x, y)).unwrap().symbol());
            }
            out.push('\n');
        }
        out
    }

    /// Opens the showcase `@<actor>` stream (unreachable by keys since ADR 029) at the fixed
    /// fixture clock and renders a 160x50 frame.
    fn render_showcase_agent_stream(ws: &FixtureWorkspace, actor: &str) -> String {
        let mut loader = TuiDataLoader::new(ws.repo_root().to_path_buf());
        let mut app = App::new(Some("showcase".to_string()));
        app.set_fixed_now(Some(fixture_fixed_now()));
        app.apply_snapshot(loader.load_full(app.active_feed_load_target()).unwrap());
        let turn_id = app
            .active_turn_runs
            .iter()
            .find(|t| t.actor == actor)
            .unwrap_or_else(|| panic!("no running @{actor}"))
            .id
            .clone();
        assert_eq!(app.open_agent_stream(turn_id), AppAction::SelectionChanged);
        app.apply_snapshot(loader.load_full(app.active_feed_load_target()).unwrap());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        terminal
            .draw(|frame| {
                ui::render(frame, &app);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf.cell((x, y)).unwrap().symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The live coder streams render at the fixed fixture clock, identically across separately
    /// built fixtures: `RUNNING · elapsed`, the runner line, and the parsed stream.
    #[test]
    fn showcase_agent_streams_render_parsed_at_the_fixed_clock() {
        let fixed = fixture_fixed_now();
        let a = FixtureWorkspace::create_at(FixtureScenario::Showcase, false, fixed).unwrap();
        let b = FixtureWorkspace::create_at(FixtureScenario::Showcase, false, fixed).unwrap();

        let agent = render_showcase_agent_stream(&a, "coder:t-102-streaming-log-tailer");
        assert_eq!(
            agent,
            render_showcase_agent_stream(&b, "coder:t-102-streaming-log-tailer")
        );
        assert!(
            agent.contains("@coder:t-102-streaming-log-tailer [RUNNING · 05:30"),
            "agent feed must be open with fixed-clock elapsed:\n{agent}"
        );
        assert!(
            agent.contains("runner: agy · model: gemini-2.5-pro"),
            "{agent}"
        );
        // Parsed stream: coalesced `text_delta` frames, a compact edit, a failed command, and
        // no per-step usage rows.
        assert!(agent.contains("✓ Edit  src/tui/data.rs · 12ms"), "{agent}");
        assert!(
            !agent.contains("    + const MAX_LIVE_EVENTS: usize = 300;"),
            "{agent}"
        );
        assert!(agent.contains("✗ Run  cargo test tailer · 4.2s"), "{agent}");
        assert!(
            agent.contains("Implementing incremental offset reader with partial-line"),
            "{agent}"
        );
        assert!(!agent.contains("[usage]"), "{agent}");

        // The `claude` `stream-json` coder: `tool_result`s recover their tool names from the
        // calls.
        let claude = render_showcase_agent_stream(&a, "coder:t-109-worktree-gc-sweep");
        assert_eq!(
            claude,
            render_showcase_agent_stream(&b, "coder:t-109-worktree-gc-sweep")
        );
        assert!(
            claude.contains("@coder:t-109-worktree-gc-sweep [RUNNING · 04:50"),
            "{claude}"
        );
        assert!(
            claude.contains("runner: claude · model: claude-opus-5-5"),
            "{claude}"
        );
        assert!(claude.contains("✓ Read"), "{claude}");
        assert!(claude.contains("✗ Bash"), "{claude}");
        assert!(claude.contains("✓ Edit  src/worktree.rs"), "{claude}");
        assert!(!claude.contains("error[E0425]"), "{claude}");
        assert!(!claude.contains("✓ tool"), "{claude}");
        assert!(!claude.contains("[usage]"), "{claude}");
    }

    #[test]
    fn agent_stream_stays_open_after_finishing_until_another_selection() {
        let fixture = FixtureWorkspace::create(FixtureScenario::Showcase, false).unwrap();
        let mut loader = TuiDataLoader::new(fixture.repo_root().to_path_buf());
        let mut app = App::new(Some("showcase".to_string()));
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);

        // Open the first running agent's stream (`@coder:t-102-streaming-log-tailer`).
        // 8 build workers + `@director` + the reactive custom role `@feedback`.
        let initial_running = app.active_turn_runs.len();
        assert_eq!(initial_running, 10);
        assert!(app.active_turn_runs.iter().any(|t| t.actor == "feedback"));
        let active_id = app.active_turn_runs[0].id.clone();
        let actor = app.active_turn_runs[0].actor.clone();
        app.open_agent_stream(active_id.clone());
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);
        assert!(render_app_text(&app).contains(&format!("@{actor} [RUNNING · ")));

        // Finish that turn on the Board.
        let mut board = Board::open(&board_db_path(fixture.repo_root())).unwrap();
        board
            .finish_turn_run(&active_id, Some(0), 12000, None, None)
            .unwrap();
        drop(board);

        // Reload: the agent is no longer active, yet its stream stays open as finished.
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);
        assert_eq!(app.active_turn_runs.len(), initial_running - 1);
        assert_eq!(
            app.selected_feed,
            data::FeedLoadTarget::Agent(active_id.clone())
        );
        let txt = render_app_text(&app);
        assert!(txt.contains(&format!("@{actor} [")), "{txt}");
        assert!(!txt.contains(&format!("@{actor} [RUNNING")), "{txt}");

        // Switching to `#general` drops the finished stream immediately.
        app.select_channel("general".to_string());
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);
        assert!(!render_app_text(&app).contains(&format!("@{actor} [")));
    }

    #[test]
    fn finished_agent_stream_survives_leaving_the_dashboard_until_another_selection() {
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        enum CloseMethod {
            Esc,
            KeyTwo,
            ClickTicketsTab,
        }

        for method in [
            CloseMethod::Esc,
            CloseMethod::KeyTwo,
            CloseMethod::ClickTicketsTab,
        ] {
            let fixture = FixtureWorkspace::create(FixtureScenario::Showcase, false).unwrap();
            let mut loader = TuiDataLoader::new(fixture.repo_root().to_path_buf());
            let mut app = App::new(Some("showcase".to_string()));
            let snap = loader.load_full(app.active_feed_load_target()).unwrap();
            app.apply_snapshot(snap);

            let active_id = app.active_turn_runs[0].id.clone();
            let actor = app.active_turn_runs[0].actor.clone();

            // Open the running agent's stream.
            app.open_agent_stream(active_id.clone());
            let snap = loader.load_full(app.active_feed_load_target()).unwrap();
            app.apply_snapshot(snap);

            // Finish that turn on the Board and reload while the stream is open.
            let mut board = Board::open(&board_db_path(fixture.repo_root())).unwrap();
            board
                .finish_turn_run(&active_id, Some(0), 9000, None, None)
                .unwrap();
            drop(board);

            let snap = loader.load_full(app.active_feed_load_target()).unwrap();
            app.apply_snapshot(snap);
            assert!(!app.active_turn_runs.iter().any(|t| t.id == active_id));
            assert!(render_app_text(&app).contains(&format!("@{actor} [")));

            // Cycling focus inside the Dashboard keeps the finished stream selected.
            app.handle_key(parse_key_sequence("Tab").unwrap()[0]);
            assert_eq!(app.dashboard_focus, DashboardFocus::Agents);
            assert_eq!(
                app.selected_feed,
                data::FeedLoadTarget::Agent(active_id.clone())
            );

            // Leave the Dashboard using each supported exit path.
            match method {
                CloseMethod::Esc => {
                    // Esc focuses top-level tabs; Right switches to Tickets.
                    app.handle_key(parse_key_sequence("Esc").unwrap()[0]);
                    assert!(app.tabs_focused);
                    app.handle_key(parse_key_sequence("Right").unwrap()[0]);
                    app.handle_key(parse_key_sequence("Tab").unwrap()[0]);
                }
                CloseMethod::KeyTwo => {
                    app.handle_key(parse_key_sequence("2").unwrap()[0]);
                }
                CloseMethod::ClickTicketsTab => {
                    let backend = TestBackend::new(120, 32);
                    let mut terminal = Terminal::new(backend).unwrap();
                    let mut hits = HitRegions::default();
                    terminal
                        .draw(|frame| {
                            hits = ui::render(frame, &app);
                        })
                        .unwrap();
                    let back = hits
                        .tab_regions
                        .iter()
                        .find(|(_, tab)| *tab == crate::tui::app::ScreenTab::Tickets)
                        .map(|(r, _)| *r)
                        .expect("Tickets tab");
                    app.handle_mouse(
                        MouseEvent {
                            kind: MouseEventKind::Down(MouseButton::Left),
                            column: back.x + 1,
                            row: back.y,
                            modifiers: KeyModifiers::NONE,
                        },
                        &hits,
                    );
                }
            }

            assert!(app.tickets_open);
            // The explicitly opened `@agent` stream stays selected (ADR 029).
            assert_eq!(
                app.selected_feed,
                data::FeedLoadTarget::Agent(active_id.clone())
            );

            // Back on the Dashboard (`1`), the still-selected stream is shown again as finished,
            // and selecting a channel drops it for good.
            app.handle_key(parse_key_sequence("1").unwrap()[0]);
            let snap = loader.load_full(app.active_feed_load_target()).unwrap();
            app.apply_snapshot(snap);
            let txt = render_app_text(&app);
            assert!(txt.contains(&format!("@{actor} [")), "{txt}");
            assert!(!txt.contains(&format!("@{actor} [RUNNING")), "{txt}");
            app.select_channel("general".to_string());
            let snap = loader.load_full(app.active_feed_load_target()).unwrap();
            app.apply_snapshot(snap);
            assert!(!render_app_text(&app).contains(&format!("@{actor} [")));
        }
    }

    #[test]
    fn sticky_finished_channel_clears_when_feeds_close_and_unfocused_snapshot_clears_stale_feed() {
        let fixture = FixtureWorkspace::create(FixtureScenario::Showcase, false).unwrap();
        let mut loader = TuiDataLoader::new(fixture.repo_root().to_path_buf());
        let mut app = App::new(Some("showcase".to_string()));
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);

        // Open `#t-102-streaming-log-tailer` in the Channels tab.
        let target_slug = "t-102-streaming-log-tailer";
        let target_ch = target_slug.to_string();
        app.select_channel(target_ch.clone());
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);
        assert!(app.visible_channels().iter().any(|c| c.id == target_ch));

        // Merge the build on the Board while the Channels tab is inspecting its channel.
        let board = Board::open(&board_db_path(fixture.repo_root())).unwrap();
        board
            .conn()
            .execute(
                "UPDATE builds SET status='merged',updated_at=? WHERE slug=?",
                rusqlite::params![crate::board::now_rfc3339(), target_slug],
            )
            .unwrap();
        drop(board);

        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);
        // Channel stays pinned while the Channels tab remains open.
        assert!(app.visible_channels().iter().any(|c| c.id == target_ch));
        assert_eq!(
            app.selected_feed,
            data::FeedLoadTarget::Channel(target_ch.clone())
        );

        // Leave the Dashboard (`Esc` -> `Left` to Tickets, then `Tab` into it): the finished build
        // channel drops and `selected_feed` falls back.
        app.handle_key(parse_key_sequence("Esc").unwrap()[0]);
        assert!(app.tabs_focused);
        app.handle_key(parse_key_sequence("Left").unwrap()[0]);
        app.handle_key(parse_key_sequence("Tab").unwrap()[0]);
        assert!(app.tickets_open);
        assert!(!app.visible_channels().iter().any(|c| c.id == target_ch));
        assert_ne!(
            app.selected_feed,
            data::FeedLoadTarget::Channel(target_ch.clone())
        );

        // Back on the Dashboard (`1`), a reload does NOT resurrect the finished channel.
        app.handle_key(parse_key_sequence("1").unwrap()[0]);
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);
        assert!(!app.visible_channels().iter().any(|c| c.id == target_ch));

        // Leave for Tickets via `2`: an agent finishing meanwhile leaves no sticky pin, and the
        // explicitly opened `@agent` stream stays selected.
        app.handle_key(parse_key_sequence("2").unwrap()[0]);
        let agent_id = app.active_turn_runs[0].id.clone();
        app.selected_feed = data::FeedLoadTarget::Agent(agent_id.clone());
        let mut board = Board::open(&board_db_path(fixture.repo_root())).unwrap();
        board
            .finish_turn_run(&agent_id, Some(0), 4000, None, None)
            .unwrap();
        drop(board);

        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);
        assert_eq!(app.selected_feed, data::FeedLoadTarget::Agent(agent_id));
    }

    #[test]
    fn showcase_ticket_links_click_through_to_the_issue_detail() {
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let fixture = FixtureWorkspace::create(FixtureScenario::Showcase, false).unwrap();
        let mut loader = TuiDataLoader::new(fixture.repo_root().to_path_buf());
        let mut app = App::new(Some("showcase".to_string()));
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);

        let mut terminal = Terminal::new(TestBackend::new(160, 64)).unwrap();
        let draw = |terminal: &mut Terminal<TestBackend>, app: &App| {
            let mut hits = HitRegions::default();
            terminal
                .draw(|frame| {
                    hits = ui::render(frame, app);
                })
                .unwrap();
            let buf = terminal.backend().buffer().clone();
            (hits, buf)
        };
        let (hits, buf) = draw(&mut terminal, &app);
        let rendered: String = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        // Only the briefing's literal code examples show link syntax; no ` (ticket:…)` suffix.
        assert!(
            !rendered.contains(" (ticket:"),
            "suffix leaked:\n{rendered}"
        );
        assert!(rendered.contains("[T-1](ticket:T-1)"), "{rendered}");

        // Every Dashboard link rect shows (a prefix of) a ticket label; pick the link to the
        // `done` ticket, which is outside the Tickets sidebar.
        let done = app
            .tickets
            .iter()
            .find(|t| t.status == "done" && t.title == "Durable webhook delivery log")
            .expect("showcase has a done link target")
            .clone();
        let hit = hits
            .ticket_links
            .iter()
            .find(|h| matches!(&h.target, app::LinkTarget::Ticket(id) if id == &done.id))
            .unwrap_or_else(|| panic!("no link to {}: {:?}", done.id, hits.ticket_links))
            .clone();
        assert!(hits.ticket_links.len() >= 5, "{:?}", hits.ticket_links);

        // Links in selectable panes open on release: Down arms, Up on the same link opens
        // (switching to Tickets).
        for (kind, expected) in [
            (MouseEventKind::Down(MouseButton::Left), AppAction::None),
            (
                MouseEventKind::Up(MouseButton::Left),
                AppAction::SelectionChanged,
            ),
        ] {
            let action = app.handle_mouse(
                MouseEvent {
                    kind,
                    column: hit.rect.x,
                    row: hit.rect.y,
                    modifiers: KeyModifiers::NONE,
                },
                &hits,
            );
            assert_eq!(action, expected);
        }
        // A snapshot refresh keeps the pinned non-sidebar ticket.
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);
        let (_, buf) = draw(&mut terminal, &app);
        let title_row: String = (0..buf.area.width)
            .map(|x| buf[(x, 2)].symbol().to_string())
            .collect();
        assert!(
            title_row.contains(&format!("{} {}", done.id, done.title)),
            "{title_row}"
        );
        assert_eq!(app.pinned_ticket_id.as_deref(), Some(done.id.as_str()));
    }

    /// ADR 029: clicking an Agents row opens its channel with the composer focused; clicks
    /// elsewhere in the pane focus it; the wheel scrolls rows; hovering selects nothing.
    #[test]
    fn mouse_agents_row_click_opens_its_channel_and_focus_clicks_work() {
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let fixture = FixtureWorkspace::create(FixtureScenario::Showcase, false).unwrap();
        let mut loader = TuiDataLoader::new(fixture.repo_root().to_path_buf());
        let mut app = App::new(Some("showcase".to_string()));
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);

        let backend = TestBackend::new(130, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut hits = HitRegions::default();
        terminal
            .draw(|frame| {
                hits = ui::render(frame, &app);
            })
            .unwrap();
        app.sync_layout_metrics(&hits);

        assert!(hits.agents_rows.len() >= 3);
        let (row2_y, row2_channel) = hits.agents_rows[1].clone();
        let pane = hits.agents_pane.unwrap();
        let mouse = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let click = |column, row| mouse(MouseEventKind::Down(MouseButton::Left), column, row);

        // Hovering a row changes nothing.
        let before = app.dashboard_focus;
        app.handle_mouse(mouse(MouseEventKind::Moved, pane.x + 4, row2_y), &hits);
        assert_eq!(app.dashboard_focus, before);

        // A click in the `#general` view below focuses the channel.
        let view_rect = hits.modal_view.unwrap();
        app.handle_mouse(click(view_rect.x + 2, view_rect.y + 1), &hits);
        assert_eq!(app.dashboard_focus, DashboardFocus::Channel);
        assert!(app.is_feed_channel_composer_active());

        // A click on the pane's ruler (no row) focuses the Agents pane.
        app.handle_mouse(click(pane.x + 4, pane.y + 1), &hits);
        assert_eq!(app.dashboard_focus, DashboardFocus::Agents);
        assert_eq!(app.active_tab(), crate::tui::app::ScreenTab::Dashboard);

        // The wheel scrolls rows within bounds.
        app.handle_mouse(mouse(MouseEventKind::ScrollDown, pane.x + 4, row2_y), &hits);
        assert_eq!(app.agents_scroll, 1.min(app.agents_max_scroll));
        app.handle_mouse(mouse(MouseEventKind::ScrollUp, pane.x + 4, row2_y), &hits);
        assert_eq!(app.agents_scroll, 0);

        // One click on row 2 opens its channel with the composer focused.
        let act = app.handle_mouse(click(pane.x + 4, row2_y), &hits);
        assert_eq!(act, AppAction::SelectionChanged);
        assert_eq!(app.dashboard_focus, DashboardFocus::Channel);
        assert_eq!(
            app.selected_feed,
            crate::tui::data::FeedLoadTarget::Channel(row2_channel)
        );
        assert!(app.is_feed_channel_composer_active());
    }

    /// Keys that select build `slug`'s channel
    /// in the channel list with the list focused, derived from the real sidebar order so
    /// fixture additions don't silently shift hardcoded key counts.
    fn keys_to_select_build(repo_root: &Path, slug: &str) -> String {
        let mut loader = TuiDataLoader::new(repo_root.to_path_buf());
        let mut app = App::new(Some("showcase".to_string()));
        let snap = loader.load_full(None).unwrap();
        app.apply_snapshot(snap);
        let build = app.builds.iter().find(|b| b.slug == slug).unwrap();
        let channel = crate::tui::data::build_channel_in(&app.channels, &build.id).unwrap();
        let items = app.feed_items();
        let idx = items
            .iter()
            .position(|i| *i == crate::tui::app::FeedItem::Channel(channel.clone()))
            .unwrap_or_else(|| panic!("channel {channel} not in the sidebar: {items:?}"));
        format!("Tab{}", ",j".repeat(idx))
    }

    #[test]
    fn feed_mode_build_header_and_receipt_inspector_toggle_and_noop_without_receipt() {
        let fixture = FixtureWorkspace::create(FixtureScenario::Showcase, false).unwrap();

        let board_before = Board::open(&board_db_path(fixture.repo_root())).unwrap();
        let unreads_before = board_before.list_channel_unreads("user").unwrap();
        let wakes_before = board_before.list_pending_wakes(None).unwrap().len();
        drop(board_before);

        // 1. Open `#t-104-sqlite-wal-checkpoint` -> build header + `v receipt`
        let to_t104 = keys_to_select_build(fixture.repo_root(), "t-104-sqlite-wal-checkpoint");
        let open_t104 = parse_key_sequence(&to_t104).unwrap();
        let frame_msgs =
            render_frame_to_string(fixture.repo_root(), 120, 40, &open_t104, Some("showcase"))
                .unwrap();
        assert!(frame_msgs.contains("ab/t-104-sqlite-wal-checkpoint"));
        assert!(frame_msgs.contains("main-v2"));
        assert!(frame_msgs.contains("merging"));
        assert!(frame_msgs.contains("passed"));
        assert!(frame_msgs.contains("e5f6071"));
        assert!(frame_msgs.contains("9/25"));
        assert!(frame_msgs.contains("PASS"));
        assert!(frame_msgs.contains("3/3 cmds"));
        assert!(frame_msgs.contains("v receipt"));
        // Sidebar focus: the footer advertises the receipt key only because this channel has one.
        let footer = frame_msgs.lines().last().unwrap();
        assert_eq!(footer, "Tab: pane  v: receipt  Esc: tabs  q: quit");

        // 2. Press `v` -> Verify Receipt inspector with commands, durations, and matching log excerpt.
        let open_receipt = parse_key_sequence(&format!("{to_t104},v")).unwrap();
        // Tall enough for the log excerpt below the Agents pane.
        let frame_rcpt = render_frame_to_string(
            fixture.repo_root(),
            120,
            64,
            &open_receipt,
            Some("showcase"),
        )
        .unwrap();
        assert!(frame_rcpt.contains("[Verify Receipt]"));
        assert!(frame_rcpt.contains("v messages"));
        assert_eq!(
            frame_rcpt.lines().last().unwrap(),
            "Tab: pane  v: messages  Esc: tabs  q: quit"
        );
        assert!(frame_rcpt.contains("COMMANDS (3/3 passed)"));
        assert!(frame_rcpt.contains("exit 0"));
        assert!(frame_rcpt.contains("170ms"));
        assert!(frame_rcpt.contains("2.29s"));
        assert!(frame_rcpt.contains("4.89s"));
        assert!(frame_rcpt.contains("cargo fmt --check"));
        assert!(frame_rcpt.contains("cargo clippy --all-targets -- -D warnings"));
        assert!(frame_rcpt.contains("cargo test"));
        assert!(frame_rcpt.contains("==> $ cargo fmt --check"));
        assert!(frame_rcpt.contains("<== exit_code=0 duration_ms=170"));
        assert!(frame_rcpt.contains("<== exit_code=0 duration_ms=2290"));
        assert!(frame_rcpt.contains("<== exit_code=0 duration_ms=4890"));
        assert!(frame_rcpt.contains("test result: ok. 142 passed"));

        // 3. Press `v` again -> cleanly toggles back to channel messages.
        let toggle_back = parse_key_sequence(&format!("{to_t104},v,v")).unwrap();
        let frame_back =
            render_frame_to_string(fixture.repo_root(), 120, 40, &toggle_back, Some("showcase"))
                .unwrap();
        assert!(!frame_back.contains("[Verify Receipt]"));
        assert!(frame_back.contains("v receipt"));
        assert!(frame_back.contains("Verification passed, code review approved"));

        // 4. Build without receipt (`t-102-streaming-log-tailer`, row 2: the first child of the
        //    promoted integration root) -> no `v receipt`, `v` is no-op.
        let to_t102 = keys_to_select_build(fixture.repo_root(), "t-102-streaming-log-tailer");
        let no_rcpt_keys = parse_key_sequence(&format!("{to_t102},v")).unwrap();
        let frame_no_rcpt = render_frame_to_string(
            fixture.repo_root(),
            120,
            40,
            &no_rcpt_keys,
            Some("showcase"),
        )
        .unwrap();
        assert!(frame_no_rcpt.contains("ab/t-102-streaming-log-tailer"));
        assert!(frame_no_rcpt.contains("verify: none"));
        assert!(frame_no_rcpt.contains("receipt: none"));
        assert!(!frame_no_rcpt.contains("v receipt"));
        assert!(!frame_no_rcpt.contains("[Verify Receipt]"));
        assert_eq!(
            frame_no_rcpt.lines().last().unwrap(),
            "Tab: pane  Esc: tabs  q: quit"
        );

        // 5. Repo channel (`#general`) -> no `v receipt`, `v` is no-op.
        let general_keys = parse_key_sequence("Tab,v").unwrap();
        let frame_gen = render_frame_to_string(
            fixture.repo_root(),
            120,
            40,
            &general_keys,
            Some("showcase"),
        )
        .unwrap();
        assert!(!frame_gen.contains("v receipt"));
        assert!(!frame_gen.contains("[Verify Receipt]"));

        // 6. Read-only invariant preserved across all Feed & Receipt navigation.
        let board_after = Board::open(&board_db_path(fixture.repo_root())).unwrap();
        assert_eq!(
            board_after.list_channel_unreads("user").unwrap(),
            unreads_before
        );
        assert_eq!(
            board_after.list_pending_wakes(None).unwrap().len(),
            wakes_before
        );
    }

    #[test]
    fn stale_target_guard_prevents_leaking_build_header_or_receipt_on_failed_reload() {
        let fixture = FixtureWorkspace::create(FixtureScenario::Showcase, false).unwrap();
        let mut loader = TuiDataLoader::new(fixture.repo_root().to_path_buf());
        let mut app = App::new(Some("showcase".to_string()));
        let snap = loader.load_full(None).unwrap();
        app.apply_snapshot(snap);

        // Open `#t-104-sqlite-wal-checkpoint` and load its build + receipt.
        app.dashboard_focus = DashboardFocus::List;
        app.select_channel("t-104-sqlite-wal-checkpoint".to_string());
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);
        assert!(app.active_channel_build().is_some());
        assert!(app.active_channel_receipt().is_some());

        // Enter receipt view, then switch to `#general` WITHOUT applying a new snapshot
        // (simulating a failed reload where `loaded_channel_id` still points at t-104).
        let v_key = parse_key_sequence("v").unwrap()[0];
        app.handle_key(v_key);
        assert!(app.feed_receipt_view);

        // Even if someone manually changes selected_feed without clearing fields,
        // the `loaded_channel_id` guard must block stale build/receipt access & `v`.
        app.selected_feed = data::FeedLoadTarget::Channel("general".to_string());
        assert!(app.active_channel_build().is_none());
        assert!(app.active_channel_receipt().is_none());

        app.feed_receipt_view = false;
        app.handle_key(v_key);
        assert!(
            !app.feed_receipt_view,
            "`v` must be a no-op when target is stale"
        );

        // Rendering must not show t-104's header or `v receipt` hint on `#general`.
        let backend = TestBackend::new(120, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                let _ = ui::render(frame, &app);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let mut text = String::new();
        for y in 0..40 {
            for x in 0..120 {
                if let Some(cell) = buf.cell((x, y)) {
                    text.push_str(cell.symbol());
                }
            }
            text.push('\n');
        }
        assert!(!text.contains("v receipt"));
        assert!(!text.contains("ab/t-104-sqlite-wal-checkpoint"));

        // Normal `select_channel` also clears `loaded_channel_build`, `loaded_channel_receipt`,
        // and `feed_receipt_view`.
        app.select_channel("t-104-sqlite-wal-checkpoint".to_string());
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);
        app.handle_key(v_key);
        assert!(app.feed_receipt_view);
        app.select_channel("general".to_string());
        assert!(!app.feed_receipt_view);
        assert!(app.loaded_channel_build.is_none());
        assert!(app.loaded_channel_receipt.is_none());
    }

    #[test]
    fn real_board_failing_dirty_stale_receipt_with_missing_log_renders_at_120x40_and_80x24() {
        use crate::board::CommandResultRecord;
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let mut board = Board::open_and_init(&board_db_path(dir.path())).unwrap();
        let build = board
            .create_build(
                "t-77-failing-verify-check",
                None,
                "main-v2",
                "ab/t-77-failing-verify-check",
                "/tmp/wt/t-77",
                Some("aaaa1111bbbb2222cccc3333"),
                20,
            )
            .unwrap();
        board
            .update_build_fields(
                &build.slug,
                Some("blocked"),
                Some("coding"),
                Some("Verify failed on dirty tree"),
                Some(Some("cargo test failed")),
                None,
            )
            .unwrap();
        // Record a failing, dirty receipt pointing at a missing log file, then advance
        // `head_sha` to a newer commit so `head_sha != verify_sha` triggers `(stale)`.
        board
            .record_verify_receipt(
                &build.id,
                "vfy_missing",
                "999988887777666655554444",
                "111122223333444455556666",
                false,
                false,
                &[
                    CommandResultRecord {
                        cmd: "cargo fmt --check".to_string(),
                        exit_code: 0,
                        duration_ms: 95,
                    },
                    CommandResultRecord {
                        cmd: "cargo test".to_string(),
                        exit_code: 1,
                        duration_ms: 3120,
                    },
                ],
                "verify/does-not-exist.log",
            )
            .unwrap();
        board
            .update_build_fields(
                &build.slug,
                None,
                None,
                None,
                None,
                Some("aaaa1111bbbb2222cccc3333"),
            )
            .unwrap();

        let unreads_before = board.list_channel_unreads("user").unwrap();
        let wakes_before = board.list_pending_wakes(None).unwrap().len();
        drop(board);

        let to_build = keys_to_select_build(dir.path(), &build.slug);
        let keys_receipt = parse_key_sequence(&format!("{to_build},v")).unwrap();
        for (w, h) in [(120, 40), (80, 24)] {
            let frame = render_frame_to_string(dir.path(), w, h, &keys_receipt, None).unwrap();
            assert!(
                frame.contains("[Verify Receipt]"),
                "missing [Verify Receipt] at {w}x{h}:\n{frame}"
            );
            assert!(
                frame.contains("coding") && frame.contains("BLOCKED"),
                "missing stage/status at {w}x{h}:\n{frame}"
            );
            assert!(
                frame.contains("dirty") && frame.contains("9999888") && frame.contains("(stale)"),
                "missing verify status/sha/stale at {w}x{h}:\n{frame}"
            );
            assert!(
                frame.contains("FAIL") && frame.contains("1/2"),
                "missing receipt outcome/ratio at {w}x{h}:\n{frame}"
            );
            assert!(
                frame.contains("exit 0") && frame.contains("exit 1"),
                "missing per-command exit codes at {w}x{h}:\n{frame}"
            );
            assert!(
                frame.contains("log unavailable"),
                "missing graceful missing-log notice at {w}x{h}:\n{frame}"
            );
            assert!(
                frame.contains("v messages"),
                "missing v messages border hint at {w}x{h}:\n{frame}"
            );
            assert_eq!(
                frame.lines().last().unwrap(),
                "Tab: pane  v: messages  Esc: tabs  q: quit"
            );
        }

        let board_after = Board::open(&board_db_path(dir.path())).unwrap();
        assert_eq!(
            board_after.list_channel_unreads("user").unwrap(),
            unreads_before
        );
        assert_eq!(
            board_after.list_pending_wakes(None).unwrap().len(),
            wakes_before
        );
    }

    fn render_test_frame(
        app: &mut App,
        width: u16,
        height: u16,
    ) -> (ratatui::buffer::Buffer, HitRegions) {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut hits = HitRegions::default();
        terminal
            .draw(|frame| {
                hits = ui::render(frame, app);
            })
            .unwrap();
        app.sync_layout_metrics(&hits);
        (terminal.backend().buffer().clone(), hits)
    }

    fn pane_inner_rows(
        buf: &ratatui::buffer::Buffer,
        pane: ratatui::layout::Rect,
    ) -> Vec<(u16, String)> {
        // Feed view uses `Borders::ALL` + `Padding::horizontal(1)`.
        let x0 = pane.x.saturating_add(2);
        let x1 = pane.x.saturating_add(pane.width).saturating_sub(2);
        let y0 = pane.y.saturating_add(1);
        let y1 = pane.y.saturating_add(pane.height).saturating_sub(1);
        let mut rows = Vec::new();
        for y in y0..y1 {
            let mut text = String::new();
            for x in x0..x1 {
                if let Some(cell) = buf.cell((x, y)) {
                    text.push_str(cell.symbol());
                }
            }
            rows.push((y, text.trim_end().to_string()));
        }
        rows
    }

    #[test]
    fn feed_mode_pins_channel_summary_above_scrollable_messages_across_scroll_positions() {
        use crate::board::CommandResultRecord;
        use ratatui::crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let mut board = Board::open_and_init(&board_db_path(dir.path())).unwrap();
        let build = board
            .create_build(
                "t-22-sticky-pin",
                None,
                "main-v2",
                "ab/t-22-sticky-pin",
                "/tmp/wt/t-22",
                Some("1111222233334444"),
                20,
            )
            .unwrap();
        let build_ch = board.build_channel(&build).unwrap();
        board
            .set_pinned_summary(
                &build_ch,
                "T-22: **Sticky** `pinned_summary` approved by @lead",
            )
            .unwrap();
        board
            .set_pinned_summary("general", "Director briefing that must not show Pinned:")
            .unwrap();
        board.set_pinned_summary("merges", "   \n\t  ").unwrap();
        board
            .record_verify_receipt(
                &build.id,
                "vfy_sticky",
                "1111222233334444",
                "5555666677778888",
                true,
                true,
                &[CommandResultRecord {
                    cmd: "cargo test".to_string(),
                    exit_code: 0,
                    duration_ms: 420,
                }],
                "verify/vfy_sticky.log",
            )
            .unwrap();
        for i in 1..=24 {
            board
                .post_message(
                    &build_ch,
                    None,
                    "coder:t-22-sticky-pin",
                    &format!("MSG-{i:02} scrollable channel update line"),
                    &[],
                )
                .unwrap();
        }
        drop(board);

        let mut loader = TuiDataLoader::new(dir.path().to_path_buf());
        let mut app = App::new(None);
        app.select_channel(build_ch.clone());
        app.dashboard_focus = DashboardFocus::List;
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);

        // 1. Initial follow-bottom render: `Pinned` column sits side-by-side on the right
        //    with the latest message (`MSG-24`) visible on the left and oldest (`MSG-01`) scrolled off.
        let (buf_bottom, hits_bottom) = render_test_frame(&mut app, 100, 28);
        assert!(app.feed_follow_bottom);
        assert!(
            hits_bottom.modal_view_max_scroll > 0,
            "expected scrollable messages viewport"
        );
        let view_rect = hits_bottom.modal_view.expect("modal_view hit rect");
        let pinned_rect = hits_bottom
            .modal_pinned_pane
            .expect("modal_pinned_pane hit rect");
        let rows_bottom = pane_inner_rows(&buf_bottom, view_rect);
        assert!(
            rows_bottom.iter().any(|(_, r)| r.contains("Pinned")),
            "Pinned column missing at bottom scroll:\n{rows_bottom:?}"
        );
        assert!(
            rows_bottom.iter().any(|(_, r)| r.contains("Sticky")),
            "Pinned summary body missing:\n{rows_bottom:?}"
        );
        assert!(
            rows_bottom.iter().any(|(_, r)| r.contains("MSG-24")),
            "latest message missing at follow_bottom:\n{rows_bottom:?}"
        );
        assert!(
            !rows_bottom.iter().any(|(_, r)| r.contains("MSG-01")),
            "oldest message should be scrolled off at follow_bottom"
        );

        // 2. Focus channel View via `Tab` (composer active), then scroll messages via `PageUp`.
        app.handle_key(parse_key_sequence("Tab").unwrap()[0]);
        assert_eq!(app.dashboard_focus, DashboardFocus::Channel);
        assert!(app.is_feed_channel_composer_active());
        app.handle_key(parse_key_sequence("PageUp").unwrap()[0]);
        assert!(!app.feed_follow_bottom);
        assert!(
            app.feed_scroll < app.feed_max_scroll,
            "expected feed_scroll ({}) < feed_max_scroll ({})",
            app.feed_scroll,
            app.feed_max_scroll
        );

        let (buf_mid, hits_mid) = render_test_frame(&mut app, 100, 28);
        let rows_mid = pane_inner_rows(&buf_mid, hits_mid.modal_view.unwrap());
        assert!(rows_mid.iter().any(|(_, r)| r.contains("Pinned")));
        assert!(rows_mid.iter().any(|(_, r)| r.contains("Sticky")));
        assert!(
            !rows_mid.iter().any(|(_, r)| r.contains("MSG-24")),
            "MSG-24 should scroll off after PageUp"
        );

        // 3. Mouse wheel ScrollUp over the messages column scrolls messages while keeping Pinned fixed.
        let scroll_before_wheel = app.feed_scroll;
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: view_rect.x + 4,
                row: view_rect.y + 6,
                modifiers: KeyModifiers::NONE,
            },
            &hits_mid,
        );
        assert!(
            app.feed_scroll < scroll_before_wheel,
            "mouse ScrollUp over messages column must scroll messages up"
        );
        // Mouse wheel over the pinned column scrolls pinned independently (never mutates feed_scroll).
        let feed_scroll_snapshot = app.feed_scroll;
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: pinned_rect.x + 2,
                row: pinned_rect.y + 1,
                modifiers: KeyModifiers::NONE,
            },
            &hits_mid,
        );
        assert_eq!(app.feed_scroll, feed_scroll_snapshot);

        // 4. PageUp reaches top (`MSG-01`); PageDown returns to bottom (`MSG-24`).
        for _ in 0..20 {
            app.handle_key(parse_key_sequence("PageUp").unwrap()[0]);
        }
        assert_eq!(app.feed_scroll, 0);
        let (buf_top, _) = render_test_frame(&mut app, 100, 28);
        let rows_top = pane_inner_rows(&buf_top, view_rect);
        assert!(rows_top.iter().any(|(_, r)| r.contains("Pinned")));
        assert!(
            rows_top.iter().any(|(_, r)| r.contains("MSG-01")),
            "MSG-01 missing at top:\n{rows_top:?}"
        );

        for _ in 0..20 {
            if app.feed_follow_bottom {
                break;
            }
            app.handle_key(parse_key_sequence("PageDown").unwrap()[0]);
        }
        assert!(
            app.feed_follow_bottom,
            "PageDown should reach the feed bottom"
        );
        let (buf_back, _) = render_test_frame(&mut app, 100, 28);
        let rows_back = pane_inner_rows(&buf_back, view_rect);
        assert!(rows_back.iter().any(|(_, r)| r.contains("Pinned")));
        assert!(rows_back.iter().any(|(_, r)| r.contains("MSG-24")));

        // 5. Return to the channel list (`Shift+Tab`) so `v` toggles Verify Receipt (hiding Pinned) and restores it.
        app.handle_key(parse_key_sequence("BackTab").unwrap()[0]);
        assert_eq!(app.dashboard_focus, DashboardFocus::List);
        app.handle_key(parse_key_sequence("v").unwrap()[0]);
        assert!(app.feed_receipt_view);
        let (_, hits_rcpt) = render_test_frame(&mut app, 100, 28);
        assert!(
            hits_rcpt.modal_pinned_pane.is_none(),
            "Pinned pane must hide in Verify Receipt view"
        );
        app.handle_key(parse_key_sequence("v").unwrap()[0]);
        assert!(!app.feed_receipt_view);
        let (_, hits_restored) = render_test_frame(&mut app, 100, 28);
        assert!(hits_restored.modal_pinned_pane.is_some());

        // 6. Stale `loaded_channel_id` guard prevents leaking pinned_summary across channels.
        app.selected_feed = data::FeedLoadTarget::Channel("intake".to_string());
        let (_, hits_stale) = render_test_frame(&mut app, 100, 28);
        assert!(
            hits_stale.modal_pinned_pane.is_none(),
            "stale loaded_channel_id must not leak pinned_summary"
        );

        // 7. `#general` renders its Pinned briefing in Channels with full Dashboard parity.
        app.select_channel("general".to_string());
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);
        let (buf_gen, hits_gen) = render_test_frame(&mut app, 100, 28);
        assert!(
            hits_gen.modal_pinned_pane.is_some(),
            "#general must show Pinned briefing in Channels"
        );
        let rows_gen = pane_inner_rows(&buf_gen, hits_gen.modal_view.unwrap());
        assert!(rows_gen.iter().any(|(_, r)| r.contains("Pinned")));

        // 8. Whitespace-only `pinned_summary` (`#merges`) omits the Pinned pane cleanly.
        app.select_channel("merges".to_string());
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);
        let (_, hits_ws) = render_test_frame(&mut app, 100, 28);
        assert!(hits_ws.modal_pinned_pane.is_none());
    }

    #[test]
    fn feed_mode_caps_long_multiline_pinned_summary_and_preserves_divider_and_messages() {
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let mut board = Board::open_and_init(&board_db_path(dir.path())).unwrap();
        let build = board
            .create_build(
                "t-22-long-pin",
                None,
                "main-v2",
                "ab/t-22-long-pin",
                "/tmp/wt/t-22-long",
                Some("aaaa1111bbbb2222"),
                20,
            )
            .unwrap();
        let build_ch = board.build_channel(&build).unwrap();
        let long_summary = [
            "T-22: **Long** `pinned_summary` for @lead with wide Unicode 日本語 🚀 and lots of context that wraps cleanly across multiple terminal rows.",
            "  - Bullet 1: verify height cap keeps message viewport healthy.",
            "  - Bullet 2: confirm ellipsis truncation preserves the bottom divider.",
            "  - Bullet 3: additional line that forces overflow truncation.",
            "  - Bullet 4: extra line beyond cap.",
            "  - Bullet 5: extra line beyond cap.",
            "  - Bullet 6: extra line beyond cap.",
            "  - Bullet 7: extra line beyond cap.",
            "  - Bullet 8: extra line beyond cap.",
            "  - Bullet 9: extra line beyond cap.",
            "  - Bullet 10: extra line beyond cap.",
        ]
        .join("\n");
        board.set_pinned_summary(&build_ch, &long_summary).unwrap();
        for i in 1..=15 {
            board
                .post_message(
                    &build_ch,
                    None,
                    "coder:t-22-long-pin",
                    &format!("LONG-MSG-{i:02} body text"),
                    &[],
                )
                .unwrap();
        }
        drop(board);

        let mut loader = TuiDataLoader::new(dir.path().to_path_buf());
        let mut app = App::new(None);
        app.select_channel(build_ch);
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);

        for (w, h) in [(120, 32), (80, 24)] {
            let (buf, hits) = render_test_frame(&mut app, w, h);
            let view_rect = hits.modal_view.expect("modal_view rect");
            let pinned_rect = hits.modal_pinned_pane.expect("modal_pinned_pane rect");
            let rows = pane_inner_rows(&buf, view_rect);

            // Side-by-side at 120 cols (pane width >= 72), stacked at 80 cols.
            if w >= 120 {
                assert!(pinned_rect.x > view_rect.x);
            } else {
                assert_eq!(pinned_rect.x, view_rect.x + 1);
            }
            assert!(
                rows.iter().any(|(_, r)| r.contains("Pinned")),
                "Pinned header missing at {w}x{h}:\n{rows:?}"
            );
            assert!(
                rows.iter().any(|(_, r)| r.contains("LONG-MSG-15")),
                "at {w}x{h} latest message missing alongside pinned pane:\n{rows:?}"
            );
            assert!(
                rows.iter().any(|(_, r)| r.contains("Type a message")),
                "at {w}x{h} inline channel composer missing:\n{rows:?}"
            );
        }
    }

    #[test]
    fn feed_mode_pinned_summary_narrow_and_tiny_terminals_render_cleanly() {
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let mut board = Board::open_and_init(&board_db_path(dir.path())).unwrap();
        let build = board
            .create_build(
                "t-22-bounds",
                None,
                "main-v2",
                "ab/t-22-bounds",
                "/tmp/wt/t-22-bounds",
                Some("cccc3333dddd4444"),
                20,
            )
            .unwrap();
        let build_ch = board.build_channel(&build).unwrap();
        board
            .set_pinned_summary(
                &build_ch,
                "Build channel pinned summary with enough words to wrap on narrow widths",
            )
            .unwrap();
        board
            .post_message(
                &build_ch,
                None,
                "lead:t-22-bounds",
                "BUILD-MSG-LATEST visible in viewport",
                &[],
            )
            .unwrap();
        board
            .set_pinned_summary(
                "merges",
                "Merge queue pinned summary with enough words to wrap on narrow widths",
            )
            .unwrap();
        board
            .post_message(
                "merges",
                None,
                "director",
                "MERGE-MSG-LATEST visible in viewport",
                &[],
            )
            .unwrap();
        drop(board);

        let mut loader = TuiDataLoader::new(dir.path().to_path_buf());
        let mut app = App::new(None);

        // Heights add the Agents pane above the channel area.
        // 1. Build channel: stacked at 80x24 shows Pinned + messages; tiny height omits Pinned gracefully.
        app.select_channel(build_ch);
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);

        let (buf_b24, hits_b24) = render_test_frame(&mut app, 80, 31);
        assert!(hits_b24.modal_pinned_pane.is_some());
        let rows_b24 = pane_inner_rows(&buf_b24, hits_b24.modal_view.unwrap());
        assert!(rows_b24.iter().any(|(_, r)| r.contains("Pinned")));
        assert!(rows_b24.iter().any(|(_, r)| r.contains("BUILD-MSG-LATEST")));

        // At 80x11, content_area.height < 7: stacked Pinned omits gracefully, messages remain visible.
        let (buf_b11, hits_b11) = render_test_frame(&mut app, 80, 15);
        assert!(hits_b11.modal_pinned_pane.is_none());
        let rows_b11 = pane_inner_rows(&buf_b11, hits_b11.modal_view.unwrap());
        assert!(
            rows_b11.iter().any(|(_, r)| r.contains("BUILD-MSG-LATEST")),
            "messages must stay visible at 80x11:\n{rows_b11:?}"
        );

        // 2. Non-build channel (`#merges`): stacked at 80x14 shows Pinned; tiny 80x9 omits Pinned cleanly.
        app.select_channel("merges".to_string());
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);

        let (buf_m14, hits_m14) = render_test_frame(&mut app, 80, 20);
        assert!(hits_m14.modal_pinned_pane.is_some());
        let rows_m14 = pane_inner_rows(&buf_m14, hits_m14.modal_view.unwrap());
        assert!(rows_m14.iter().any(|(_, r)| r.contains("Pinned")));
        assert!(rows_m14.iter().any(|(_, r)| r.contains("MERGE-MSG-LATEST")));

        let (buf_m9, hits_m9) = render_test_frame(&mut app, 80, 14);
        assert!(hits_m9.modal_pinned_pane.is_none());
        let rows_m9 = pane_inner_rows(&buf_m9, hits_m9.modal_view.unwrap());
        assert!(
            rows_m9.iter().any(|(_, r)| r.contains("MERGE-MSG-LATEST")),
            "messages must stay visible on #merges at 80x9:\n{rows_m9:?}"
        );

        // 3. Narrow & extreme tiny terminals: no-panic smoke tests (note: widths < 20 return early
        //    from `render_channels_screen` / `render`, verifying graceful no-panic handling).
        for (w, h) in [(80, 24), (40, 8), (20, 8), (12, 8), (10, 6)] {
            let _ = render_test_frame(&mut app, w, h);
        }
    }

    #[test]
    fn real_board_markdown_feeds_and_director_chat_render_and_scroll_at_120x40_and_80x24() {
        use ratatui::crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let mut board = Board::open_and_init(&board_db_path(dir.path())).unwrap();
        let build = board
            .create_build(
                "t-20-markdown-demo",
                None,
                "main-v2",
                "ab/t-20-markdown-demo",
                "/tmp/wt/t-20",
                Some("1234567890abcdef"),
                20,
            )
            .unwrap();
        let build_ch = board.build_channel(&build).unwrap();

        // Set Markdown pinned summaries for both Briefing (`#general`) and `#build-<slug>`.
        board
            .set_pinned_summary(
                "general",
                "NEEDS YOUR INPUT\n1. Approve *GFM* ~~draft~~ [design](https://example.com/md) for @user",
            )
            .unwrap();
        board
            .set_pinned_summary(
                &build_ch,
                "## Build Status\n- [x] Plan approved\n- [ ] Verify build-<slug>",
            )
            .unwrap();

        // Rich Markdown message in `#general` (`@director` chat).
        board
            .post_message(
                "general",
                None,
                "director",
                "## Director Update\n\
                 Check **bold**, *italic*, ~~old~~, `inline()`, and [docs](https://autobuild.dev) for @user.\n\
                 - [x] Parsed tables\n\
                 - [ ] Shipped release\n\n\
                 > Blockquote note with **emphasis**\n\n\
                 ```rust\n\
                 let msg = \"\x1b[31m@lead **raw**\x1b[0m\";\n\
                 ```\n\n\
                 | Stage | Status | Notes |\n\
                 |---|:---:|---:|\n\
                 | Plan | **ok** | 100% |\n\
                 | Code | `wip` | 80% |\n\n\
                 ---\n\
                 DIRECTOR_CHAT_BOTTOM_MARKER",
                &[],
            )
            .unwrap();

        // Rich Markdown root message + `↳` thread reply in `#build-<slug>`.
        let root_msg = board
            .post_message(
                &build_ch,
                None,
                "planner:t-20-markdown-demo",
                "## Implementation Plan\n\
                 Run `ab msg post build-<slug>` after checks:\n\
                 - Top item\n\
                   - Nested item\n\
                 - [x] Ready for review\n\
                 - [ ] Pending verify\n\n\
                 > Quote from reviewer\n\n\
                 ```rust\n\
                 let secret = \"\x1b[32m@director **literal**\x1b[0m\";\n\
                 ```\n\n\
                 | Check | Result |\n\
                 |---|---:|\n\
                 | fmt | pass |\n\
                 | clippy | pass |\n\n\
                 ---\n\
                 FEED_ROOT_MARKER",
                &[],
            )
            .unwrap();
        board
            .post_message(
                &build_ch,
                Some(root_msg.id),
                "coder:t-20-markdown-demo",
                "Reply to @lead:t-20-markdown-demo with [link](https://example.org/pr) and **wrapped** tail FEED_REPLY_BOTTOM_MARKER",
                &[],
            )
            .unwrap();
        // Treat the lead as having handled these posts so the build channel's inline
        // `○ waiting for lead…` indicator does not shift the scroll geometry under test.
        let lead_wake_ids: Vec<i64> = board
            .list_active_wakes(&format!("lead:{}", build.slug))
            .unwrap()
            .iter()
            .map(|w| w.id)
            .collect();
        board.complete_wakes(&lead_wake_ids).unwrap();

        let unreads_before = board.list_channel_unreads("user").unwrap();
        let wakes_before = board.list_pending_wakes(None).unwrap().len();
        drop(board);

        let render_app_text = |app: &App, w: u16, h: u16| -> (String, HitRegions) {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            let mut hits = HitRegions::default();
            terminal
                .draw(|frame| {
                    hits = ui::render(frame, app);
                })
                .unwrap();
            let buf = terminal.backend().buffer();
            let mut out = Vec::with_capacity(h as usize);
            for y in 0..h {
                let mut row = String::with_capacity(w as usize);
                for x in 0..w {
                    if let Some(cell) = buf.cell((x, y)) {
                        row.push_str(cell.symbol());
                    }
                }
                out.push(row.trim_end().to_string());
            }
            (out.join("\n"), hits)
        };

        // Each height adds the Agents pane (6 rows here) above the original channel area.
        for (w, h) in [(120, 46), (80, 30)] {
            let mut loader = TuiDataLoader::new(dir.path().to_path_buf());
            let mut app = App::new(None);
            let snap = loader.load_full(app.active_feed_load_target()).unwrap();
            app.apply_snapshot(snap);

            // 1. Build mode: Briefing + `@director` chat follow_bottom shows bottom marker + table + zero ANSI leaks.
            let (build_bottom, hits) = render_app_text(&app, w, h);
            app.sync_layout_metrics(&hits);
            assert!(
                !build_bottom.contains('\x1b'),
                "raw ANSI leaked in Build mode at {w}x{h}:\n{build_bottom}"
            );
            assert!(
                build_bottom.contains("DIRECTOR_CHAT_BOTTOM_MARKER"),
                "follow_bottom clipped @director chat bottom at {w}x{h}:\n{build_bottom}"
            );
            assert!(
                build_bottom.contains("Code") && build_bottom.contains("80%"),
                "missing GFM table body row in @director chat at {w}x{h}:\n{build_bottom}"
            );
            assert!(
                build_bottom.contains("GFM") && build_bottom.contains("https://example.com/md"),
                "missing Briefing GFM inline markdown at {w}x{h}:\n{build_bottom}"
            );

            // Scroll `@director` chat up 1 tick (3 rows) via mouse wheel to verify the GFM table header rule `┼`.
            // Messages sit below the stacked Pinned pane: wheel over them, above the composer.
            let chat_rect = hits.modal_view.expect("#general view");
            app.handle_mouse(
                MouseEvent {
                    kind: MouseEventKind::ScrollUp,
                    column: chat_rect.x + 2,
                    row: chat_rect.bottom() - 4,
                    modifiers: KeyModifiers::NONE,
                },
                &hits,
            );
            let (build_mid, _) = render_app_text(&app, w, h);
            assert!(
                build_mid.contains("┼"),
                "missing GFM table header rule `┼` after scrolling @director chat at {w}x{h}:\n{build_mid}"
            );

            // Scroll `@director` chat to top via mouse wheel up, then back to bottom via PageDown.
            for _ in 0..30 {
                app.handle_mouse(
                    MouseEvent {
                        kind: MouseEventKind::ScrollUp,
                        column: chat_rect.x + 2,
                        row: chat_rect.bottom() - 4,
                        modifiers: KeyModifiers::NONE,
                    },
                    &hits,
                );
            }
            let (build_top, _) = render_app_text(&app, w, h);
            assert!(
                build_top.contains("Director Update") && !build_top.contains("## Director Update"),
                "heading should render cleanly at top of @director chat at {w}x{h}:\n{build_top}"
            );
            if h >= 40 {
                assert!(
                    build_top.contains("[x] Parsed tables")
                        && build_top.contains("[ ] Shipped release"),
                    "tasklists missing in @director chat at {w}x{h}:\n{build_top}"
                );
            } else {
                // At 80x24 the stacked chat pane is only 4 rows tall; scroll down 1 tick to see tasklists.
                app.handle_mouse(
                    MouseEvent {
                        kind: MouseEventKind::ScrollDown,
                        column: chat_rect.x + 2,
                        row: chat_rect.bottom() - 4,
                        modifiers: KeyModifiers::NONE,
                    },
                    &hits,
                );
                let (build_top_next, _) = render_app_text(&app, w, h);
                assert!(
                    build_top_next.contains("[x] Parsed tables")
                        && build_top_next.contains("[ ] Shipped release"),
                    "tasklists missing after scrolling down in 80x24 @director chat:\n{build_top_next}"
                );
            }

            app.dashboard_focus = DashboardFocus::Channel;
            let page_down = parse_key_sequence("PageDown").unwrap()[0];
            for _ in 0..40 {
                if app.feed_follow_bottom {
                    break;
                }
                app.handle_key(page_down);
            }
            assert!(
                app.feed_follow_bottom,
                "PageDown should reach `#general` chat bottom at {w}x{h}"
            );
            let (build_back_bottom, _) = render_app_text(&app, w, h);
            assert!(
                build_back_bottom.contains("DIRECTOR_CHAT_BOTTOM_MARKER"),
                "PageDown should return `#general` chat to bottom at {w}x{h}:\n{build_back_bottom}"
            );

            // 2. Channels tab: open `#t-20-markdown-demo` (a click on its Agents row).
            let channel = data::build_channel_in(&app.channels, &app.builds[0].id).unwrap();
            let act = app.open_channel_link(&channel);
            assert_eq!(act, AppAction::SelectionChanged);
            let snap = loader.load_full(app.active_feed_load_target()).unwrap();
            app.apply_snapshot(snap);

            let (feed_bottom, feed_hits) = render_app_text(&app, w, h);
            app.sync_layout_metrics(&feed_hits);
            assert!(
                !feed_bottom.contains('\x1b'),
                "raw ANSI leaked in the Channels tab at {w}x{h}:\n{feed_bottom}"
            );
            assert!(
                feed_bottom.contains("↳") && feed_bottom.contains("FEED_REPLY_BOTTOM_MARKER"),
                "missing thread reply marker/tail at bottom of Feed at {w}x{h}:\n{feed_bottom}"
            );
            assert!(
                feed_bottom.contains("https://example.org/pr"),
                "missing link URL in reply at {w}x{h}:\n{feed_bottom}"
            );
            if h >= 40 {
                assert!(
                    feed_bottom.contains("┼"),
                    "missing GFM table separator in Feed at {w}x{h}:\n{feed_bottom}"
                );
            } else {
                // At 80x24 stacked (Pinned + inline composer), scroll up slightly to inspect the GFM table.
                let view_rect = feed_hits.modal_view.unwrap();
                app.handle_mouse(
                    MouseEvent {
                        kind: MouseEventKind::ScrollUp,
                        column: view_rect.x + 2,
                        row: view_rect.y + view_rect.height / 2,
                        modifiers: KeyModifiers::NONE,
                    },
                    &feed_hits,
                );
                let (feed_table, _) = render_app_text(&app, w, h);
                assert!(
                    feed_table.contains("┼"),
                    "missing GFM table separator in Feed at {w}x{h} after scroll:\n{feed_table}"
                );
            }

            // Scroll Feed view to top with PageUp presses (while channel composer is focused) and verify Pinned + top blocks.
            app.dashboard_focus = DashboardFocus::Channel;
            let page_up = parse_key_sequence("PageUp").unwrap()[0];
            for _ in 0..20 {
                app.handle_key(page_up);
            }
            let (feed_top, _) = render_app_text(&app, w, h);
            assert!(
                feed_top.contains("Pinned") && feed_top.contains("Build Status"),
                "missing multi-line Markdown pinned summary in Feed at {w}x{h}:\n{feed_top}"
            );
            assert!(
                feed_top.contains("build-<slug>"),
                "raw HTML `<slug>` placeholder lost in Feed at {w}x{h}:\n{feed_top}"
            );
            assert!(
                feed_top.contains("Implementation Plan")
                    && !feed_top.contains("## Implementation Plan"),
                "heading raw hashes leaked in Feed at {w}x{h}:\n{feed_top}"
            );

            // Scroll slightly down via mouse wheel to verify blockquote & code block bars render cleanly.
            let view_rect = feed_hits.modal_view.unwrap();
            let ticks = if h >= 40 { 3 } else { 2 };
            for _ in 0..ticks {
                app.handle_mouse(
                    MouseEvent {
                        kind: MouseEventKind::ScrollDown,
                        column: view_rect.x + 2,
                        row: view_rect.y + view_rect.height / 2,
                        modifiers: KeyModifiers::NONE,
                    },
                    &feed_hits,
                );
            }
            let (feed_mid, _) = render_app_text(&app, w, h);
            assert!(
                feed_mid.contains("▎") && feed_mid.contains("│"),
                "missing blockquote `▎` or code `│` bar in Feed at {w}x{h}:\n{feed_mid}"
            );
            assert!(
                !feed_mid.contains("[32m"),
                "ANSI CSI params leaked from fenced code block at {w}x{h}:\n{feed_mid}"
            );

            // Return to bottom with PageDown.
            for _ in 0..40 {
                if app.feed_follow_bottom {
                    break;
                }
                app.handle_key(page_down);
            }
            assert!(
                app.feed_follow_bottom,
                "PageDown should reach Feed bottom at {w}x{h}"
            );
            let (feed_end, _) = render_app_text(&app, w, h);
            assert!(
                feed_end.contains("FEED_REPLY_BOTTOM_MARKER"),
                "PageDown should return Feed to bottom at {w}x{h}:\n{feed_end}"
            );
        }

        // Rendering & scrolling must stay strictly read-only.
        let board_after = Board::open(&board_db_path(dir.path())).unwrap();
        assert_eq!(
            board_after.list_channel_unreads("user").unwrap(),
            unreads_before
        );
        assert_eq!(
            board_after.list_pending_wakes(None).unwrap().len(),
            wakes_before
        );
    }

    #[test]
    fn dispatch_channel_send_posts_once_and_keeps_draft_until_success() {
        use crate::tui::composer::PendingAttachment;
        use std::cell::Cell;

        let mut app = App::new(None);
        app.handle_key(parse_key_sequence("i").unwrap()[0]);
        app.draft_for_mut("general").insert_str("hello");
        app.draft_for_mut("general")
            .add_attachment(PendingAttachment {
                display_name: "image-1.png".to_string(),
                ext: "png",
                bytes: b"\x89PNG\r\n\x1a\n".to_vec(),
            })
            .unwrap();
        let calls = Cell::new(0);
        let enter = parse_key_sequence("Enter").unwrap()[0];

        let AppAction::SendChannelMessage { draft, .. } = app.handle_key(enter) else {
            panic!("expected send");
        };
        // Enter while pending never yields a second send.
        assert_eq!(app.handle_key(enter), AppAction::None);
        let refresh = dispatch_channel_send(&mut app, "general", &draft, |_, _| {
            calls.set(calls.get() + 1);
            anyhow::bail!("board locked")
        });
        assert!(!refresh);
        assert_eq!(calls.get(), 1);
        assert_eq!(app.draft_for("general").text(), "hello");
        assert_eq!(app.draft_for("general").attachments().len(), 1);

        let AppAction::SendChannelMessage { draft: retry, .. } = app.handle_key(enter) else {
            panic!("expected retry");
        };
        assert_eq!(retry, draft);
        let refresh = dispatch_channel_send(&mut app, "general", &retry, |_, d| {
            calls.set(calls.get() + 1);
            assert_eq!(d.attachments.len(), 1);
            Ok(Message {
                author_instance_id: None,
                id: 1,
                channel_id: "general".to_string(),
                thread_id: None,
                author: "user".to_string(),
                body: d.text.clone(),
                mentions: Vec::new(),
                attachments: Vec::new(),
                created_at: "2026-12-05T00:00:00Z".to_string(),
            })
        });
        assert!(refresh);
        assert_eq!(calls.get(), 2);
        assert!(!app.draft_for("general").has_draft());
        assert_eq!(
            app.status_notice.as_deref(),
            Some("Sent to #general (+1 image)")
        );
    }

    #[test]
    fn headless_ignores_clipboard_and_path_actions() {
        let fixture = FixtureWorkspace::create(FixtureScenario::Showcase, false).unwrap();
        let keys = parse_key_sequence("i,ctrl+v,h,i,Enter").unwrap();
        let frame =
            render_frame_to_string(fixture.repo_root(), 120, 40, &keys, Some("showcase")).unwrap();
        assert!(frame.contains("Sent to #general"), "{frame}");
        assert!(!frame.contains("Reading clipboard"), "{frame}");
    }
}

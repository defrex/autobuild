use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

use crate::config::{RUNNER_SPEC_FORMS, UiConfig};
use crate::fixtures::FixtureScenario;

pub const NON_TTY_FALLBACK_NOTICE: &str =
    "[ab up] stdin/stdout is not a TTY; falling back to headless stderr mode";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UpUiFlags {
    pub tui: bool,
    pub no_tui: bool,
    pub no_ui: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedUpUi {
    pub run_tui: bool,
    pub non_tty_fallback_notice: Option<&'static str>,
}

/// Resolves whether `ab up` runs the foreground Terminal UI from `[ui]` config, CLI flags,
/// and TTY availability.
pub fn resolve_up_ui(cfg: &UiConfig, flags: &UpUiFlags, is_tty: bool) -> Result<ResolvedUpUi> {
    let want_tui = !flags.no_ui && (flags.tui || (!flags.no_tui && cfg.tui));

    if !is_tty && want_tui {
        if flags.tui {
            bail!(
                "--tui requires an interactive TTY (stdin and stdout must be terminals); omit --tui or pass --no-tui / --no-ui for headless mode"
            );
        }
        return Ok(ResolvedUpUi {
            run_tui: false,
            non_tty_fallback_notice: Some(NON_TTY_FALLBACK_NOTICE),
        });
    }

    Ok(ResolvedUpUi {
        run_tui: want_tui,
        non_tty_fallback_notice: None,
    })
}

/// Autobuild 1.x top-level commands removed in 2.0, with what to use instead.
const REMOVED_1X_COMMANDS: &[(&str, &str)] = &[("dispatch", "use `ab up`")];

/// For an unknown subcommand: the error line naming a removed 1.x command and its 2.0
/// replacement, or `None`. `args` excludes the program name; global `--json` is skipped.
pub fn removed_1x_command_hint<S: AsRef<str>>(args: &[S]) -> Option<String> {
    let cmd = args
        .iter()
        .map(AsRef::as_ref)
        .find(|a| !a.starts_with('-'))?;
    REMOVED_1X_COMMANDS
        .iter()
        .find(|(name, _)| *name == cmd)
        .map(|(name, hint)| {
            format!("error: `ab {name}` is an Autobuild 1.x command removed in 2.0; {hint}")
        })
}

#[derive(Debug, Parser)]
#[command(
    name = "ab",
    version,
    about = "Autobuild 2.0 — agent-led software development over a durable local message board"
)]
pub struct Cli {
    /// Select a personal Board. With doctor, preview the profile offline.
    #[arg(long, global = true, value_name = "PATH")]
    pub profile: Option<PathBuf>,
    /// Tracker binding for ticket commands and build start.
    #[arg(long, global = true, value_name = "NAME")]
    pub source: Option<String>,
    /// Select a checkout for status or named worktree operations.
    #[arg(long, global = true, value_name = "NAME")]
    pub repo: Option<String>,
    /// Emit machine-readable JSON output
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Set up Autobuild: personal by default (Git-ignored `.autobuild/`), shared with `--shared`; board, starter config and skills (never fails on a broken or 1.x config), then the `ab doctor` report; in a terminal, offers a setup agent (ADR 022, ADR 023)
    Init {
        /// Choose the shared, committed setup (`autobuild.toml`, `.agents/skills`) on a fresh checkout; repairs an existing shared setup; on a personal setup, previews and shares it (promotion: asks first, `--yes` skips the question)
        #[arg(long)]
        shared: bool,

        /// Promote a personal setup without asking (with `--shared`; review the preview first)
        #[arg(long, requires = "shared")]
        yes: bool,

        /// Overwrite the selected layout's Autobuild skills (`.autobuild/skills/ab-*` personal, `.agents/skills/ab-*` shared) and reset their baseline; shared also replaces non-symlink `.claude/skills/ab-*` entries
        #[arg(long)]
        overwrite_skills: bool,

        /// Deprecated: use `ab doctor` (runs it after initialization)
        #[arg(long)]
        validate: bool,

        /// Skip launching the interactive setup agent; print the doctor report and guide pointers
        #[arg(long)]
        no_agent: bool,
    },

    /// Read-only health report: config, skills, runners, ticket/forge adapters, Git (ADR 022)
    Doctor,

    /// Start the local reactive supervisor daemon (with foreground TUI by default)
    Up {
        /// Take ownership from this stopped Board state directory (repeat per Board).
        #[arg(long, value_name = "STATE_DIR")]
        handoff_from: Vec<PathBuf>,
        #[cfg(feature = "desktop-launcher")]
        /// Desktop TUI: choose a folder, attach to its supervisor or start one
        #[arg(long, num_args = 0..=1, require_equals = true, value_name = "FOLDER",
              conflicts_with_all = ["no_tui", "no_ui"])]
        choose: Option<Option<PathBuf>>,

        /// Force-enable the foreground Terminal UI (fails if stdin/stdout is not a TTY)
        #[arg(long, conflicts_with = "no_tui")]
        tui: bool,

        /// Disable the foreground Terminal UI and run headless on stderr
        #[arg(long = "no-tui", conflicts_with = "tui")]
        no_tui: bool,

        /// Disable the foreground Terminal UI (alias of `--no-tui`)
        #[arg(long = "no-ui", conflicts_with = "tui")]
        no_ui: bool,
    },

    /// Launch the standalone Terminal UI
    Ui {
        /// Launch the native Terminal UI (default)
        #[arg(long)]
        tui: bool,

        /// Run against an ephemeral fixture workspace instead of the repository Board (default: `showcase`)
        #[arg(
            long,
            value_enum,
            num_args = 0..=1,
            default_missing_value = "showcase",
            value_name = "SCENARIO"
        )]
        fixture: Option<FixtureScenario>,

        /// Disable the background fixture live-activity simulator thread (requires `--fixture`)
        #[arg(long = "no-sim", requires = "fixture")]
        no_sim: bool,

        /// Render a single TUI frame headlessly at `<W>x<H>` (e.g. `120x40`) to stdout and exit
        #[arg(long = "dump-frame", value_name = "WxH")]
        dump_frame: Option<String>,

        /// Comma-separated input script to feed before dumping the frame (requires
        /// `--dump-frame`): key tokens (e.g. `i,a,Shift+Enter,b,Enter`) plus mouse tokens
        /// `click:X:Y` (press + release) and `drag:X1:Y1:X2:Y2` (press, drag, release), in
        /// 0-based terminal cells
        #[arg(long, value_name = "SEQ", requires = "dump_frame")]
        keys: Option<String>,

        /// Record a scripted fixture session headlessly to an asciicast v2 file, from a JSON
        /// recording script (requires `--fixture`; see docs/design/interface.md)
        #[arg(
            long,
            value_name = "SCRIPT",
            requires = "fixture",
            conflicts_with = "dump_frame"
        )]
        record: Option<PathBuf>,

        /// Where `--record` writes the cast (default: stdout)
        #[arg(long, value_name = "FILE", requires = "record")]
        out: Option<PathBuf>,
    },

    /// Launch an interactive native CLI session in the Director role
    Director {
        #[arg(long)]
        project_lead: Option<String>,
    },

    /// Inspect configured custom roles
    Role {
        #[command(subcommand)]
        cmd: RoleCommands,
    },

    /// Inspect or immediately trigger declarative schedules
    Schedule {
        #[command(subcommand)]
        cmd: ScheduleCommands,
    },

    /// Inspect declarative channels and retained history
    Channel {
        #[command(subcommand)]
        cmd: ChannelCommands,
    },

    /// Direct messages between the user and one agent (user only)
    Dm {
        #[command(subcommand)]
        cmd: DmCommands,
    },

    /// Overview of active builds, running turns, pending wakes, and tickets
    Status {
        /// Inspect one selected checkout.
        #[arg(long)]
        checkout: bool,
        /// Include merged and aborted builds
        #[arg(long)]
        all: bool,
    },

    /// Show unread messages across repo-wide channels and pending wakes
    Inbox {
        /// Target actor (defaults to the caller: `--as`, AB_ACTOR, a detected external agent, or
        /// `user`). External agent targets are wake-only.
        #[arg(long)]
        actor: Option<String>,

        /// Act as `user`, `external`, `external:<name>`, or an external agent `<name>` (refused
        /// inside Autobuild turns)
        #[arg(long = "as", value_name = "ACTOR")]
        as_actor: Option<String>,

        /// Advance read cursors and mark pending wakes done
        #[arg(long)]
        ack: bool,
    },

    /// Block until a wake or unread message arrives for an actor (or timeout expires)
    Wait {
        /// Target address from `ab agent list` (`project-lead` on fresh setups). Defaults to the caller
        /// (an external agent waits for its own mentions)
        #[arg(long = "for")]
        target: Option<String>,

        /// Act as `user`, `external`, `external:<name>`, or an external agent `<name>` (refused
        /// inside Autobuild turns)
        #[arg(long = "as", value_name = "ACTOR")]
        as_actor: Option<String>,

        /// Mark exactly the returned wakes done (and advance read cursors past the returned
        /// messages for cursor-based targets) so the next wait blocks again
        #[arg(long)]
        ack: bool,

        /// Maximum wait time in seconds (0 = no deadline)
        #[arg(long, default_value_t = 120)]
        timeout: u64,
    },

    /// Manage tickets (local Board or configured external adapter)
    Ticket {
        #[command(subcommand)]
        cmd: TicketCmd,
    },

    /// Manage named changes on a Build
    Worktree {
        #[command(subcommand)]
        cmd: WorktreeCmd,
    },
    /// Inspect agent instances and their launch directories
    Agent {
        #[command(subcommand)]
        cmd: AgentCmd,
    },
    /// Manage builds
    Build {
        #[command(subcommand)]
        cmd: BuildCmd,
    },

    /// Post and read messages on Board channels
    Msg {
        #[command(subcommand)]
        cmd: MsgCmd,
    },

    /// Show or update the Director Briefing (`#general` pinned summary)
    Briefing {
        #[arg(long, global = true, default_value = "general")]
        channel: String,
        #[command(subcommand)]
        cmd: BriefingCmd,
    },

    /// Queue a specialist agent inside the current build worktree
    Spawn {
        /// Named change within this Build. Required for writers when several exist.
        #[arg(long)]
        change: Option<String>,
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        reply_to: Option<String>,
        /// Specialist role: planner, plan-reviewer, coder, code-reviewer, tester, reconciler
        role: String,

        /// Assignment prompt for the specialist. Optional when the latest job of this role was
        /// interrupted (its assignment is reused); required otherwise
        #[arg(long)]
        prompt: Option<String>,

        /// Optional thread root message ID
        #[arg(long)]
        thread: Option<i64>,

        /// Optional explicit build slug (defaults to AB_BUILD)
        #[arg(long)]
        build: Option<String>,

        /// Override the duplicate-spawn guard when an active job for the same role already exists
        #[arg(long)]
        force: bool,

        /// Continue an interrupted job in a fresh session instead of resuming its native session
        #[arg(long)]
        fresh: bool,

        /// Route this job to a different runner. A runner that differs from the one that would
        /// otherwise resolve drops the inherited model and args (only --model/--arg apply)
        #[arg(long, help = format!("Runner for this job only (drops inherited model and args when it changes the runner): {RUNNER_SPEC_FORMS}"))]
        runner: Option<String>,

        /// Model for this job only; keeps the runner and args that would otherwise resolve
        #[arg(long)]
        model: Option<String>,

        /// Runner argument for this job only (repeatable; replaces inherited args)
        #[arg(long = "arg", allow_hyphen_values = true, value_name = "ARG")]
        args: Vec<String>,
    },

    /// Permanently retire a standalone assignment on a profile Board
    Terminate { address: String },
    /// Schedule, list, or cancel self-wake timers
    Timer {
        #[command(subcommand)]
        cmd: TimerCmd,
    },

    /// Show or set the display timezone used by Mission Control (set: Director / User only)
    Timezone {
        #[command(subcommand)]
        cmd: Option<TimezoneCmd>,
    },

    /// Request a clean in-place restart of the running `ab up` supervisor (ADR 021; Director / User only)
    Restart {
        /// Restart now through the graceful shutdown drain instead of waiting for idle
        #[arg(long, conflicts_with = "cancel")]
        now: bool,

        /// Cancel a pending restart request
        #[arg(long)]
        cancel: bool,

        /// Why the restart is requested (default: `manual restart`)
        #[arg(long, conflicts_with = "cancel")]
        reason: Option<String>,
    },

    /// Director-driven ephemeral runner overrides (ADR 009; Director / User only)
    Runner {
        #[command(subcommand)]
        cmd: RunnerCmd,
    },

    /// Run configured verification commands and record a commit-bound Verify Receipt
    Verify {
        /// Named change (required for unassigned multi-change builds)
        #[arg(long)]
        change: Option<String>,
        /// Optional explicit build slug (defaults to AB_BUILD, then the build worktree containing the current directory)
        #[arg(long)]
        build: Option<String>,
    },

    /// Upgrade the `ab` binary deterministically for its install method (global npm/bun/pnpm,
    /// Homebrew, standalone release binary; repo-pinned installs get a worktree plan), or print the
    /// exact manual command. Never invokes an agent (ADR 030 §1)
    Upgrade {
        /// Target version (SemVer, optional leading `v`); default: the latest release on your track
        #[arg(long, value_name = "VER", value_parser = crate::upgrade::target::parse_version_arg)]
        version: Option<semver::Version>,

        /// Report the detected install method and planned actions without changing anything
        #[arg(long)]
        dry_run: bool,

        /// Do not request a restart of a running `ab up` supervisor after upgrading
        #[arg(long)]
        no_restart: bool,
    },

    /// Upgrade or check the vendored Autobuild skills (never invokes an agent)
    Skills {
        #[command(subcommand)]
        cmd: SkillsCmd,
    },

    /// Merge management (Director / User authority)
    Merge {
        #[command(subcommand)]
        cmd: MergeCmd,
    },

    /// Stream Board messages live in the terminal
    ///
    /// With `--json`, prints one compact JSON message object per line (NDJSON), each the shape of
    /// an `ab --json msg read` element. Exits cleanly when the reader closes the pipe.
    Tail {
        /// Optional channel filter (e.g. `merges` or `build-foo`); omit for all channels
        channel: Option<String>,

        /// Number of recent messages to print initially
        #[arg(long, default_value_t = 20)]
        last: usize,
    },
}

#[derive(Debug, Subcommand)]
pub enum SkillsCmd {
    /// Three-way merge the embedded default skills into the selected skills directory
    /// (`.autobuild/skills/` for personal setups, `.agents/skills/` for shared setups)
    /// (base = pristine baseline, local = live, incoming = default). Applies clean outcomes,
    /// reports conflicts with their inputs, and never invokes an agent
    Upgrade {
        /// Validate instead of upgrading: no conflict markers, intact frontmatter `name`, baseline
        /// equal to the embedded defaults, and unchanged clean regions of any pending merge
        #[arg(long)]
        check: bool,
        /// Print the version-matched upgrade ticket body (the full Lead, reconciler and
        /// code-reviewer procedure) for the current tree instead of upgrading. Read-only
        #[arg(long, conflicts_with = "check")]
        ticket_body: bool,
        /// Dry run: classify the pending upgrade (tier 0 none / 1 mechanical / 2 agent) without
        /// writing anything. Exits 0 for every tier; non-zero only when the run is refused
        #[arg(long, conflicts_with_all = ["check", "ticket_body"])]
        plan: bool,
        /// Convert legacy checkout roles separately from skill updates.
        #[arg(long, conflicts_with_all=["check","ticket_body"])]
        migrate_roles: bool,
        /// Restore the private personal role migration backup.
        #[arg(long, conflicts_with_all=["check","ticket_body","plan","migrate_roles"])]
        rollback_roles: bool,
        /// Preferred portable address for the existing Director.
        #[arg(long, requires = "migrate_roles")]
        project_lead: Option<String>,
    },

    /// Expose the non-role skills (`ab-guide`, `ab-tickets`) to outside coding agents: a
    /// user-level copy in `$HOME/.agents/skills/` (`--user`, recommended; works anywhere) or
    /// Git-ignored links into a personal setup's `.autobuild/skills/` (`--local`). Never installs
    /// role skills
    #[command(group(clap::ArgGroup::new("scope").required(true).args(["user", "local"])))]
    Install {
        /// Install into `$HOME/.agents/skills/` (with baselines) and link `$HOME/.claude/skills/`
        #[arg(long)]
        user: bool,
        /// Link `.agents/skills/ab-*` (and `.claude/skills/ab-*`) to `.autobuild/skills/` in this
        /// personal repository, ignored through `.git/info/exclude`
        #[arg(long)]
        local: bool,
        /// `--user`: replace edited skill files; `--local`: replace foreign symlinks
        #[arg(long)]
        force: bool,
    },

    /// Remove what `ab skills install` added: unmodified user-level files, baselines and exact
    /// links (`--user`), or exact `--local` links and their exclude lines (`--local`)
    #[command(group(clap::ArgGroup::new("scope").required(true).args(["user", "local"])))]
    Uninstall {
        /// Remove the user-level install from `$HOME/.agents/skills/` and `$HOME/.claude/skills/`
        #[arg(long)]
        user: bool,
        /// Remove this personal repository's `--local` links and exclude lines
        #[arg(long)]
        local: bool,
        /// `--user`: also delete edited skill files (no effect with `--local`)
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum TicketCmd {
    /// Create a ticket
    Create {
        title: String,
        /// Ticket body (`-` reads it from stdin)
        #[arg(long)]
        body: Option<String>,
        /// Read the ticket body from a file (`-` reads stdin)
        #[arg(long = "body-file", value_name = "PATH", conflicts_with = "body")]
        body_file: Option<PathBuf>,
        /// Lifecycle status: triage, icebox, ready, in_progress, done, closed
        #[arg(long, default_value = "ready")]
        status: String,
        #[arg(long)]
        target: Option<String>,
        /// User-visible label (repeatable)
        #[arg(long = "label")]
        labels: Vec<String>,
        /// Ticket priority: urgent, high, normal, low (defaults to `normal` locally)
        #[arg(long)]
        priority: Option<String>,
        /// Assigned user handle (repeatable)
        #[arg(long = "assignee")]
        assignees: Vec<String>,
        /// Ticket kind: work (default) or node (integration-branch parent)
        #[arg(long)]
        kind: Option<String>,
        /// Optional parent `node` ticket ID
        #[arg(long)]
        parent: Option<String>,
        /// Prerequisite blocker ticket ID (repeatable)
        #[arg(long = "blocked-by")]
        blocked_by: Vec<String>,
    },
    /// List tickets (hides `done` and `closed` by default unless `--all` or `--status` is passed)
    List {
        #[arg(long)]
        status: Option<String>,
        /// Include `done` and `closed` tickets when no `--status` filter is specified
        #[arg(long)]
        all: bool,
    },
    /// Search tickets for duplicates or related work (every status, including `done` and
    /// `closed`, unless `--status` is passed)
    ///
    /// Query semantics depend on the ticket source. Local tickets match when every term is
    /// a case-insensitive substring of the id, title, body or a label. External adapters use
    /// their backend's search syntax: on GitHub, plain words match title, body and comments,
    /// and labels need a qualifier, e.g. `ab ticket search "label:needs-design"`.
    Search {
        /// Search terms, interpreted by the ticket source (plain words work everywhere)
        query: String,
        /// Only tickets in this status: triage, icebox, ready, in_progress, done, closed
        #[arg(long)]
        status: Option<String>,
        /// Maximum results (1-100; default 30)
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=100))]
        limit: Option<u32>,
    },
    /// Show a ticket
    Show { id: String },
    /// Update a ticket
    Update {
        id: String,
        #[arg(long)]
        title: Option<String>,
        /// Replace the body (`-` reads it from stdin)
        #[arg(long)]
        body: Option<String>,
        /// Replace the body with a file's contents (`-` reads stdin)
        #[arg(long = "body-file", value_name = "PATH", conflicts_with = "body")]
        body_file: Option<PathBuf>,
        /// Lifecycle status: triage, icebox, ready, in_progress, done, closed
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        target: Option<String>,
        /// Replace labels with a comma-separated list (pass `""` to clear)
        #[arg(long)]
        labels: Option<String>,
        /// Ticket priority: urgent, high, normal, low
        #[arg(long)]
        priority: Option<String>,
        /// Replace assignees with a comma-separated list (pass `""` to clear)
        #[arg(long)]
        assignees: Option<String>,
        /// Ticket kind: work or node
        #[arg(long)]
        kind: Option<String>,
        /// Set parent `node` ticket ID
        #[arg(long, conflicts_with = "clear_parent")]
        parent: Option<String>,
        /// Clear parent ticket ID
        #[arg(long = "clear-parent", conflicts_with = "parent")]
        clear_parent: bool,
    },
    /// Mark a ticket as blocked by another ticket
    Block {
        id: String,
        /// Prerequisite blocker ticket ID
        #[arg(long = "by")]
        by: String,
    },
    /// Remove a blocker from a ticket
    Unblock {
        id: String,
        /// Prerequisite blocker ticket ID to remove
        #[arg(long = "by")]
        by: String,
    },
    /// Validate the configured ticket source / external adapter
    Validate,
    /// Export tickets to a portable bundle directory (`manifest.json` + `tickets/*.md`)
    ///
    /// Exports open tickets (triage, icebox, ready, in_progress) by default. Refuses a
    /// non-empty directory unless `--force` is passed; `--force` replaces only `manifest.json`
    /// and `tickets/`.
    Export {
        /// Destination directory (missing or empty unless `--force`)
        dir: PathBuf,
        /// Export exactly these statuses (comma-separated, e.g. `ready,triage`)
        #[arg(long, value_name = "S,...")]
        status: Option<String>,
        /// Also export `done` and `closed` tickets
        #[arg(long, conflicts_with = "status")]
        all: bool,
        /// Replace an existing bundle in a non-empty directory
        #[arg(long)]
        force: bool,
    },
    /// Import tickets from a 2.0 bundle, a 1.x `ab ticket export` archive, or a 1.x
    /// `source = "file"` directory (e.g. `.autobuild/tickets`)
    ///
    /// Parents and blockers are created first and remapped to the new ids. `id-map.json`
    /// records `old → new` so re-running the same command resumes an interrupted import.
    Import {
        /// Bundle or 1.x ticket directory
        dir: PathBuf,
        /// Import only tickets whose (mapped) status is listed (comma-separated)
        #[arg(long, value_name = "S,...")]
        status: Option<String>,
        /// Show the plan and warnings without writing anything
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Where to read and write the id map (default `<dir>/id-map.json`)
        #[arg(long = "map-file", value_name = "PATH")]
        map_file: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum AgentCmd {
    List {
        #[arg(long)]
        all: bool,
    },
    Show {
        address: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum BuildCmd {
    /// Inspect a pending checkout start by slug, including the attempt UUID and any Git resources
    PendingStart { slug: String },
    /// Dismiss a stranded checkout setup or rollback. Leaves Git, files and tracker untouched
    DismissStart {
        slug: String,
        /// Exact UUID from build pending-start. Inspect preserved resources before retrying
        #[arg(long)]
        attempt: String,
    },
    /// Start a build and wake its Lead. Checkouts create a Git branch and worktree unless --plan-first
    Start {
        /// Start coordination without creating a branch or worktree (default on profiles)
        #[arg(long)]
        plan_first: bool,
        /// Existing launch directory for this Build Lead
        #[arg(long)]
        lead_dir: Option<std::path::PathBuf>,
        #[arg(long)]
        project_lead: Option<String>,
        ticket_id: String,
        #[arg(long)]
        slug: Option<String>,
        #[arg(long)]
        target: Option<String>,
        /// Start even though the ticket has unresolved blockers (recorded in the start post;
        /// log your rationale)
        #[arg(long)]
        ignore_blockers: bool,
    },
    /// List builds
    List {
        #[arg(long)]
        all: bool,
    },
    /// Show detailed build state, latest receipt, and specialist jobs
    Show { slug: Option<String> },
    /// Update build fields or PR linkage. Assigned write specialists can edit PR linkage only
    Update {
        #[arg(long)]
        build: Option<String>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        stage: Option<String>,
        #[arg(long)]
        summary: Option<String>,
        #[arg(long)]
        blocked: Option<String>,
        /// Clear any existing blocked reason
        #[arg(long)]
        unblock: bool,
        /// Link a pull request by URL (http(s); the PR number is parsed when recognizable)
        #[arg(long, conflicts_with = "clear_pr")]
        pr: Option<String>,
        /// Link (or override the parsed) pull request number
        #[arg(long = "pr-number", conflicts_with = "clear_pr")]
        pr_number: Option<i64>,
        /// Clear the linked pull request
        #[arg(long = "clear-pr")]
        clear_pr: bool,
        #[arg(long)]
        change: Option<String>,
    },
    /// Grant additional turns to a build (Director / User)
    Budget {
        slug: String,
        #[arg(long)]
        add: i64,
    },
    /// Resolve held (unverifiable) orphaned turns of a build, the Director's, or a reactive custom
    /// role's, as assumed dead (Director / User). Refuses (exit 3) if any held turn has a verified
    /// live process.
    #[command(group(
        clap::ArgGroup::new("reconcile_target")
            .required(true)
            .multiple(false)
            .args(["slug", "director", "role"])
    ))]
    Reconcile {
        slug: Option<String>,
        /// Target the held reactive Director turn instead of a build
        #[arg(long)]
        director: bool,
        /// Target a reactive custom role's held turn instead of a build
        #[arg(long, value_name = "NAME")]
        role: Option<String>,
        /// Required: declare the held turns dead (there is no bare form)
        #[arg(long, required = true)]
        assume_dead: bool,
        /// Required: why you are sure the processes are gone (recorded and posted)
        #[arg(long, required = true)]
        reason: String,
    },
    /// Close a Build after joint acceptance of all delivered changes
    Complete {
        slug: String,
        #[arg(long)]
        summary: String,
    },
    /// Abort an active or blocked build and clean up its worktree, branch, and queued work (Director / User)
    Abort {
        slug: String,
        /// Optional reason for aborting the build
        #[arg(long)]
        reason: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum MsgCmd {
    /// Post a message to a channel (or thread)
    Post {
        channel: String,
        body: String,
        #[arg(long)]
        thread: Option<i64>,
        /// Optional attachment in `kind:ref` form (repeatable)
        #[arg(long = "attach")]
        attachments: Vec<String>,
        /// Post as `user`, `external`, `external:<name>`, or an external agent `<name>` (refused
        /// inside Autobuild turns)
        #[arg(long = "as", value_name = "ACTOR")]
        as_actor: Option<String>,
    },
    /// Read messages from a channel or thread: the newest `--limit` in chronological order
    /// (older ones dropped); with `--since`, the oldest `--limit` after that id
    Read {
        channel: String,
        /// Read only this thread (its root message plus replies)
        #[arg(long)]
        thread: Option<i64>,
        /// Page forward: messages with an id greater than this
        #[arg(long)]
        since: Option<i64>,
        /// Max messages to return
        #[arg(long, default_value_t = 50)]
        limit: i64,
    },
    /// Update the channel's pinned rolling summary
    PinSummary { channel: String, summary: String },
}

#[derive(Debug, Subcommand)]
pub enum BriefingCmd {
    /// Show the current Director Briefing (`#general` pinned summary)
    Show,
    /// Replace or clear the Director Briefing (Director / User only)
    #[command(group(
        clap::ArgGroup::new("briefing_input")
            .required(true)
            .multiple(false)
            .args(["text", "file", "stdin", "clear"])
    ))]
    Set {
        /// Inline briefing text (allows leading `-`, e.g. FYI-only bullets)
        #[arg(allow_hyphen_values = true)]
        text: Option<String>,
        /// Read briefing text from a file path
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
        /// Read briefing text from standard input
        #[arg(long)]
        stdin: bool,
        /// Clear the current briefing
        #[arg(long)]
        clear: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum TimezoneCmd {
    /// Store an IANA zone (e.g. `America/Toronto`) as the display timezone (Director / User only)
    Set {
        /// IANA timezone name (case-insensitive; stored canonically)
        zone: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum TimerCmd {
    /// Schedule a future self-wake timer
    Set {
        /// Delay duration (e.g. `30s`, `5m`, `1h`)
        #[arg(long = "in")]
        delay: String,
        /// Reminder note posted when the timer fires
        #[arg(long)]
        note: String,
        #[arg(long)]
        channel: Option<String>,
        /// Target address (only user can target another instance)
        #[arg(long)]
        target: Option<String>,
    },
    /// List timers (default: pending timers for your own actor; every target for `user`)
    List {
        /// Timer status to show
        #[arg(long, value_enum, default_value_t = TimerStatusArg::Pending)]
        status: TimerStatusArg,
        /// Target actor (`director`, `lead:<slug>`, ...) or `all`
        #[arg(long)]
        target: Option<String>,
    },
    /// Cancel your own pending timer (user may cancel other targets, fallback holds are protected)
    Cancel { id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum TimerStatusArg {
    Pending,
    Fired,
    Cancelled,
    All,
}

impl TimerStatusArg {
    /// Board status filter (`None` = every status).
    pub fn as_filter(self) -> Option<&'static str> {
        match self {
            Self::Pending => Some("pending"),
            Self::Fired => Some("fired"),
            Self::Cancelled => Some("cancelled"),
            Self::All => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        self.as_filter().unwrap_or("all")
    }
}

#[derive(Debug, Subcommand)]
pub enum RunnerCmd {
    /// Set (replace) the runner override for a scope: `director`, `default`, or a role name
    Override {
        /// Override scope: `director`, `default`, or a build-scoped role (`lead`, `coder`, ...)
        scope: String,
        /// Scope the override to one build (partial: any of --runner/--model/--arg; `director`
        /// is repo-wide only)
        #[arg(long)]
        build: Option<String>,
        /// Runner spec (help text is generated from `RUNNER_SPEC_FORMS` so it matches validation)
        #[arg(long, help = format!("Runner (required without --build): {RUNNER_SPEC_FORMS}"))]
        runner: Option<String>,
        /// Optional model (repo-wide: never inherited from config when omitted; --build: keeps
        /// the resolved runner and args when --runner is omitted)
        #[arg(long)]
        model: Option<String>,
        /// Extra runner argument (repeatable; repo-wide: never inherited from config when
        /// omitted; --build: replaces inherited args)
        #[arg(long = "arg", allow_hyphen_values = true, value_name = "ARG")]
        args: Vec<String>,
        /// Time-to-live (e.g. `30m`, `2h`, or bare seconds). Required for repo-wide overrides;
        /// optional with --build
        #[arg(long)]
        ttl: Option<String>,
        /// Why the override is being set (shown in the `#general` notice)
        #[arg(long)]
        reason: Option<String>,
    },
    /// Clear the override for one scope, or every override with `--all`
    #[command(group(
        clap::ArgGroup::new("clear_target")
            .required(true)
            .multiple(false)
            .args(["scope", "all"])
    ))]
    Clear {
        /// Override scope to clear
        scope: Option<String>,
        /// Clear every override: repo-wide and per-build (also lifts a Director fallback hold).
        /// With --build, only that build's overrides (never lifts the hold)
        #[arg(long)]
        all: bool,
        /// Clear per-build overrides of this build instead of repo-wide ones
        #[arg(long)]
        build: Option<String>,
    },
    /// List active runner overrides: repo-wide (including pending Director fallback rows),
    /// per-build, and per-spawn jobs
    List {
        /// Only per-build and per-spawn entries of this build (repo-wide rows are always shown)
        #[arg(long)]
        build: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum MergeCmd {
    /// Authorize and execute a local merge for a verified build (Director / User only)
    Approve {
        slug: String,
        #[arg(long)]
        change: Option<String>,
        /// Explicitly waive the clean passing Verify Receipt check with a logged reason
        #[arg(long)]
        waive_verify: Option<String>,
        /// Allow merging a parent integration branch while non-merged, non-aborted child builds still target it
        #[arg(long = "allow-active-children")]
        allow_active_children: bool,
        /// Land locally even when a forge PR is linked (e.g. during a forge outage)
        #[arg(long, conflicts_with_all = ["method", "auto"])]
        local: bool,
        /// Forge merge method (overrides `[forge.github].merge_method`)
        #[arg(long, value_enum)]
        method: Option<MergeMethodArg>,
        /// Request forge auto-merge / merge queue instead of an immediate merge
        #[arg(long)]
        auto: bool,
    },
    /// Finalize a build whose PR already merged upstream (or resume an incomplete finalization)
    Complete {
        slug: String,
        #[arg(long)]
        change: Option<String>,
        /// Finalize without confirming the landing with the forge (landing SHA unknown)
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum MergeMethodArg {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethodArg {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Squash => "squash",
            Self::Rebase => "rebase",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_cli(args: &[&str]) -> std::result::Result<Cli, clap::Error> {
        Cli::try_parse_from(args)
    }

    #[test]
    fn runner_override_help_lists_every_runner_form() {
        use clap::CommandFactory;

        let mut cmd = Cli::command();
        let help = cmd
            .find_subcommand_mut("runner")
            .and_then(|runner| runner.find_subcommand_mut("override"))
            .expect("`ab runner override` subcommand")
            .render_help()
            .to_string();
        assert!(help.contains(RUNNER_SPEC_FORMS), "{help}");
        for form in [
            "claude",
            "codex",
            "agy",
            "sh:<cmd>",
            "cmd:<path>",
            "sh+resume:<cmd>",
            "cmd+resume:<path>",
        ] {
            assert!(
                help.contains(&format!("`{form}`")),
                "missing `{form}`: {help}"
            );
        }
        assert!(
            help.contains("Required for repo-wide overrides; optional with --build"),
            "{help}"
        );
    }

    #[test]
    fn build_start_ignore_blockers_flag_parses() {
        for (args, expected) in [
            (vec!["ab", "build", "start", "T-2"], false),
            (
                vec!["ab", "build", "start", "T-2", "--ignore-blockers"],
                true,
            ),
        ] {
            let cli = parse_cli(&args).unwrap();
            match cli.command {
                Commands::Build {
                    cmd:
                        BuildCmd::Start {
                            ticket_id,
                            ignore_blockers,
                            ..
                        },
                } => {
                    assert_eq!(ticket_id, "T-2");
                    assert_eq!(ignore_blockers, expected);
                }
                other => panic!("unexpected command: {other:?}"),
            }
        }
    }

    #[test]
    fn up_help_matches_desktop_feature() {
        let err = parse_cli(&["ab", "up", "--help"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
        assert_eq!(
            err.to_string().contains("--choose"),
            cfg!(feature = "desktop-launcher")
        );
    }

    #[cfg(not(feature = "desktop-launcher"))]
    #[test]
    fn up_rejects_desktop_flags() {
        for flag in ["--choose", "--choose=/tmp"] {
            let err = parse_cli(&["ab", "up", flag]).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
        }
    }

    #[cfg(feature = "desktop-launcher")]
    #[test]
    fn desktop_flag_parsing_and_conflicts() {
        for (flag, expected) in [
            ("--choose", None),
            ("--choose=/tmp", Some(PathBuf::from("/tmp"))),
        ] {
            let cli = parse_cli(&["ab", "up", flag]).unwrap();
            let Commands::Up { choose, .. } = cli.command else {
                panic!("expected up")
            };
            assert_eq!(choose, Some(expected));
        }
        assert!(parse_cli(&["ab", "up", "--choose=/tmp", "--no-ui"]).is_err());
        assert!(parse_cli(&["ab", "up", "--choose", "--no-tui"]).is_err());
    }

    #[test]
    fn up_flag_parsing_and_conflicts() {
        // Default `ab up`
        let cli = parse_cli(&["ab", "up"]).unwrap();
        match cli.command {
            Commands::Up {
                tui,
                no_tui,
                no_ui,
                #[cfg(feature = "desktop-launcher")]
                choose,
                ..
            } => {
                #[cfg(feature = "desktop-launcher")]
                assert!(choose.is_none());
                assert!(!tui && !no_tui && !no_ui);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        assert!(parse_cli(&["ab", "up", "--tui"]).is_ok());
        assert!(parse_cli(&["ab", "up", "--no-tui"]).is_ok());
        assert!(parse_cli(&["ab", "up", "--no-ui"]).is_ok());
        assert!(parse_cli(&["ab", "up", "--no-ui", "--no-tui"]).is_ok());

        // Conflicts
        assert!(parse_cli(&["ab", "up", "--tui", "--no-tui"]).is_err());
        assert!(parse_cli(&["ab", "up", "--no-ui", "--tui"]).is_err());

        // Removed Web UI flags (T-68) are parse errors.
        for args in [
            &["ab", "up", "--web"][..],
            &["ab", "up", "--no-web"],
            &["ab", "up", "--ui-host", "x"],
            &["ab", "up", "--ui-port", "1"],
        ] {
            assert!(parse_cli(args).is_err(), "{args:?} should be rejected");
        }
    }

    #[test]
    fn resolve_up_ui_truth_table() {
        let default_cfg = UiConfig::default(); // tui=true
        let tui_off_cfg = UiConfig { tui: false };

        // TTY: defaults -> TUI on
        assert_eq!(
            resolve_up_ui(&default_cfg, &UpUiFlags::default(), true).unwrap(),
            ResolvedUpUi {
                run_tui: true,
                non_tty_fallback_notice: None,
            }
        );

        // Non-TTY: default TUI falls back cleanly with notice
        assert_eq!(
            resolve_up_ui(&default_cfg, &UpUiFlags::default(), false).unwrap(),
            ResolvedUpUi {
                run_tui: false,
                non_tty_fallback_notice: Some(NON_TTY_FALLBACK_NOTICE),
            }
        );

        // Non-TTY: explicit --tui fails cleanly
        let err = resolve_up_ui(
            &default_cfg,
            &UpUiFlags {
                tui: true,
                ..UpUiFlags::default()
            },
            false,
        )
        .unwrap_err();
        assert!(err.to_string().contains("TTY"));

        // --no-tui / --no-ui -> TUI off, no fallback notice (TTY or not)
        for flags in [
            UpUiFlags {
                no_tui: true,
                ..UpUiFlags::default()
            },
            UpUiFlags {
                no_ui: true,
                ..UpUiFlags::default()
            },
        ] {
            for is_tty in [true, false] {
                assert_eq!(
                    resolve_up_ui(&default_cfg, &flags, is_tty).unwrap(),
                    ResolvedUpUi {
                        run_tui: false,
                        non_tty_fallback_notice: None,
                    }
                );
            }
        }

        // Config tui=false on non-TTY -> headless, no fallback notice
        assert_eq!(
            resolve_up_ui(&tui_off_cfg, &UpUiFlags::default(), false).unwrap(),
            ResolvedUpUi {
                run_tui: false,
                non_tty_fallback_notice: None,
            }
        );

        // TTY: --tui overrides config tui=false
        assert_eq!(
            resolve_up_ui(
                &tui_off_cfg,
                &UpUiFlags {
                    tui: true,
                    ..UpUiFlags::default()
                },
                true,
            )
            .unwrap(),
            ResolvedUpUi {
                run_tui: true,
                non_tty_fallback_notice: None,
            }
        );
    }

    #[test]
    fn build_reconcile_takes_exactly_one_target() {
        let base = ["ab", "build", "reconcile"];
        let tail = ["--assume-dead", "--reason", "gone"];
        let parse = |target: &[&str]| {
            let args: Vec<&str> = base.iter().chain(target).chain(&tail).copied().collect();
            parse_cli(&args)
        };
        for ok in [&["held"][..], &["--director"], &["--role", "feedback"]] {
            assert!(parse(ok).is_ok(), "{ok:?}");
        }
        for bad in [
            &[][..],
            &["held", "--director"],
            &["held", "--role", "feedback"],
            &["--director", "--role", "feedback"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn ui_flag_parsing_conflicts_and_requirements() {
        // Default `ab ui`
        assert!(parse_cli(&["ab", "ui"]).is_ok());
        assert!(parse_cli(&["ab", "ui", "--tui"]).is_ok());

        // Fixture forms
        match parse_cli(&["ab", "ui", "--fixture"]).unwrap().command {
            Commands::Ui { fixture, .. } => assert_eq!(fixture, Some(FixtureScenario::Showcase)),
            other => panic!("unexpected: {other:?}"),
        }
        match parse_cli(&["ab", "ui", "--fixture", "empty"])
            .unwrap()
            .command
        {
            Commands::Ui { fixture, .. } => assert_eq!(fixture, Some(FixtureScenario::Empty)),
            other => panic!("unexpected: {other:?}"),
        }
        match parse_cli(&["ab", "ui", "--fixture=empty"]).unwrap().command {
            Commands::Ui { fixture, .. } => assert_eq!(fixture, Some(FixtureScenario::Empty)),
            other => panic!("unexpected: {other:?}"),
        }
        match parse_cli(&["ab", "ui", "--fixture", "--dump-frame", "120x40"])
            .unwrap()
            .command
        {
            Commands::Ui {
                fixture,
                dump_frame,
                ..
            } => {
                assert_eq!(fixture, Some(FixtureScenario::Showcase));
                assert_eq!(dump_frame.as_deref(), Some("120x40"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert!(parse_cli(&["ab", "ui", "--fixture", "--no-sim"]).is_ok());
        assert!(parse_cli(&["ab", "ui", "--dump-frame", "80x24", "--keys", "j,Tab"]).is_ok());

        // Conflicts & requirements
        assert!(parse_cli(&["ab", "ui", "--no-sim"]).is_err());
        assert!(parse_cli(&["ab", "ui", "--keys", "j"]).is_err());
        assert!(parse_cli(&["ab", "ui", "--fixture", "nonexistent"]).is_err());

        // Removed Web UI flags (T-68) are parse errors.
        for args in [
            &["ab", "ui", "--web"][..],
            &["ab", "ui", "--host", "x"],
            &["ab", "ui", "--port", "1"],
            &["ab", "ui", "--ui-dir", "x"],
        ] {
            assert!(parse_cli(args).is_err(), "{args:?} should be rejected");
        }
    }

    #[test]
    fn build_update_pr_flag_parsing() {
        match parse_cli(&[
            "ab",
            "build",
            "update",
            "--pr",
            "https://github.com/o/r/pull/42",
            "--pr-number",
            "42",
        ])
        .unwrap()
        .command
        {
            Commands::Build {
                cmd:
                    BuildCmd::Update {
                        pr,
                        pr_number,
                        clear_pr,
                        ..
                    },
            } => {
                assert_eq!(pr.as_deref(), Some("https://github.com/o/r/pull/42"));
                assert_eq!(pr_number, Some(42));
                assert!(!clear_pr);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        match parse_cli(&["ab", "build", "update", "--clear-pr"])
            .unwrap()
            .command
        {
            Commands::Build {
                cmd: BuildCmd::Update { clear_pr, pr, .. },
            } => {
                assert!(clear_pr);
                assert_eq!(pr, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(
            parse_cli(&[
                "ab",
                "build",
                "update",
                "--clear-pr",
                "--pr",
                "https://x/pull/1"
            ])
            .is_err()
        );
        assert!(parse_cli(&["ab", "build", "update", "--clear-pr", "--pr-number", "1"]).is_err());
    }

    #[test]
    fn merge_forge_flag_parsing() {
        match parse_cli(&[
            "ab", "merge", "approve", "foo", "--method", "squash", "--auto",
        ])
        .unwrap()
        .command
        {
            Commands::Merge {
                cmd:
                    MergeCmd::Approve {
                        local,
                        method,
                        auto,
                        ..
                    },
            } => {
                assert!(!local);
                assert_eq!(method, Some(MergeMethodArg::Squash));
                assert!(auto);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(parse_cli(&["ab", "merge", "approve", "foo", "--local", "--auto"]).is_err());
        assert!(
            parse_cli(&[
                "ab", "merge", "approve", "foo", "--local", "--method", "merge"
            ])
            .is_err()
        );
        assert!(parse_cli(&["ab", "merge", "approve", "foo", "--method", "octopus"]).is_err());
        match parse_cli(&["ab", "merge", "complete", "foo", "--force"])
            .unwrap()
            .command
        {
            Commands::Merge {
                cmd: MergeCmd::Complete { slug, force, .. },
            } => {
                assert_eq!(slug, "foo");
                assert!(force);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn merge_approve_flag_parsing() {
        match parse_cli(&["ab", "merge", "approve", "foo"])
            .unwrap()
            .command
        {
            Commands::Merge {
                cmd:
                    MergeCmd::Approve {
                        slug,
                        waive_verify,
                        allow_active_children,
                        ..
                    },
            } => {
                assert_eq!(slug, "foo");
                assert_eq!(waive_verify, None);
                assert!(!allow_active_children);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        match parse_cli(&["ab", "merge", "approve", "foo", "--allow-active-children"])
            .unwrap()
            .command
        {
            Commands::Merge {
                cmd:
                    MergeCmd::Approve {
                        slug,
                        waive_verify,
                        allow_active_children,
                        ..
                    },
            } => {
                assert_eq!(slug, "foo");
                assert_eq!(waive_verify, None);
                assert!(allow_active_children);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        match parse_cli(&[
            "ab",
            "merge",
            "approve",
            "foo",
            "--waive-verify",
            "emergency",
            "--allow-active-children",
        ])
        .unwrap()
        .command
        {
            Commands::Merge {
                cmd:
                    MergeCmd::Approve {
                        slug,
                        waive_verify,
                        allow_active_children,
                        ..
                    },
            } => {
                assert_eq!(slug, "foo");
                assert_eq!(waive_verify.as_deref(), Some("emergency"));
                assert!(allow_active_children);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn briefing_flag_parsing_inputs_and_conflicts() {
        // Show forms (with --json before or after)
        for args in [
            &["ab", "briefing", "show"][..],
            &["ab", "--json", "briefing", "show"][..],
            &["ab", "briefing", "show", "--json"][..],
        ] {
            let cli = parse_cli(args).unwrap();
            assert!(matches!(
                cli.command,
                Commands::Briefing {
                    channel: _,
                    cmd: BriefingCmd::Show
                }
            ));
        }

        // Inline text (normal and leading hyphen, e.g. FYI-only bullets)
        match parse_cli(&["ab", "briefing", "set", "FYI\n- merged foo"])
            .unwrap()
            .command
        {
            Commands::Briefing {
                channel: _,
                cmd:
                    BriefingCmd::Set {
                        text,
                        file,
                        stdin,
                        clear,
                    },
            } => {
                assert_eq!(text.as_deref(), Some("FYI\n- merged foo"));
                assert!(file.is_none());
                assert!(!stdin);
                assert!(!clear);
            }
            other => panic!("unexpected: {other:?}"),
        }

        match parse_cli(&["ab", "briefing", "set", "- merged foo"])
            .unwrap()
            .command
        {
            Commands::Briefing {
                channel: _,
                cmd: BriefingCmd::Set { text, .. },
            } => assert_eq!(text.as_deref(), Some("- merged foo")),
            other => panic!("unexpected: {other:?}"),
        }

        // --file, --stdin, --clear, and --json placement
        match parse_cli(&["ab", "briefing", "set", "--file", "/tmp/brief.md", "--json"])
            .unwrap()
            .command
        {
            Commands::Briefing {
                channel: _,
                cmd:
                    BriefingCmd::Set {
                        text,
                        file,
                        stdin,
                        clear,
                    },
            } => {
                assert!(text.is_none());
                assert_eq!(file.as_deref(), Some(std::path::Path::new("/tmp/brief.md")));
                assert!(!stdin);
                assert!(!clear);
            }
            other => panic!("unexpected: {other:?}"),
        }

        match parse_cli(&["ab", "--json", "briefing", "set", "--stdin"])
            .unwrap()
            .command
        {
            Commands::Briefing {
                channel: _,
                cmd: BriefingCmd::Set { stdin, .. },
            } => assert!(stdin),
            other => panic!("unexpected: {other:?}"),
        }

        match parse_cli(&["ab", "briefing", "set", "--clear"])
            .unwrap()
            .command
        {
            Commands::Briefing {
                channel: _,
                cmd: BriefingCmd::Set { clear, .. },
            } => assert!(clear),
            other => panic!("unexpected: {other:?}"),
        }

        // Missing input and every mutually exclusive pair must fail.
        for bad in [
            &["ab", "briefing", "set"][..],
            &["ab", "briefing", "set", "hi", "--file", "/tmp/b.md"][..],
            &["ab", "briefing", "set", "hi", "--stdin"][..],
            &["ab", "briefing", "set", "hi", "--clear"][..],
            &["ab", "briefing", "set", "--file", "/tmp/b.md", "--stdin"][..],
            &["ab", "briefing", "set", "--file", "/tmp/b.md", "--clear"][..],
            &["ab", "briefing", "set", "--stdin", "--clear"][..],
        ] {
            assert!(
                parse_cli(bad).is_err(),
                "expected invalid args to fail: {bad:?}"
            );
        }
    }

    #[test]
    fn ticket_cli_flag_parsing_and_conflicts() {
        // Create with all metadata flags
        match parse_cli(&[
            "ab",
            "ticket",
            "create",
            "Ship primitives",
            "--body",
            "Details",
            "--status",
            "icebox",
            "--target",
            "main-v2",
            "--label",
            "backend",
            "--label",
            "core",
            "--priority",
            "high",
            "--assignee",
            "alice",
            "--assignee",
            "bob",
            "--kind",
            "work",
            "--parent",
            "T-1",
            "--blocked-by",
            "T-2",
            "--blocked-by",
            "T-3",
        ])
        .unwrap()
        .command
        {
            Commands::Ticket {
                cmd:
                    TicketCmd::Create {
                        title,
                        body,
                        body_file,
                        status,
                        target,
                        labels,
                        priority,
                        assignees,
                        kind,
                        parent,
                        blocked_by,
                    },
            } => {
                assert_eq!(title, "Ship primitives");
                assert_eq!(body.as_deref(), Some("Details"));
                assert_eq!(body_file, None);
                assert_eq!(status, "icebox");
                assert_eq!(target.as_deref(), Some("main-v2"));
                assert_eq!(labels, vec!["backend", "core"]);
                assert_eq!(priority.as_deref(), Some("high"));
                assert_eq!(assignees, vec!["alice", "bob"]);
                assert_eq!(kind.as_deref(), Some("work"));
                assert_eq!(parent.as_deref(), Some("T-1"));
                assert_eq!(blocked_by, vec!["T-2", "T-3"]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Plain create omits priority and kind so adapters without those capabilities succeed
        match parse_cli(&["ab", "ticket", "create", "Plain title"])
            .unwrap()
            .command
        {
            Commands::Ticket {
                cmd:
                    TicketCmd::Create {
                        title,
                        priority,
                        kind,
                        ..
                    },
            } => {
                assert_eq!(title, "Plain title");
                assert_eq!(priority, None);
                assert_eq!(kind, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // `--body-file <PATH>` (or `-`) on create and update; `--body -` parses as a value.
        for (args, want_body, want_file) in [
            (
                &["ab", "ticket", "create", "T", "--body-file", "spec.md"][..],
                None,
                Some("spec.md"),
            ),
            (
                &["ab", "ticket", "create", "T", "--body-file", "-"][..],
                None,
                Some("-"),
            ),
            (
                &["ab", "ticket", "create", "T", "--body", "-"][..],
                Some("-"),
                None,
            ),
            (&["ab", "ticket", "create", "T"][..], None, None),
            (
                &["ab", "ticket", "update", "T-1", "--body-file", "spec.md"][..],
                None,
                Some("spec.md"),
            ),
            (
                &["ab", "ticket", "update", "T-1", "--body", "-"][..],
                Some("-"),
                None,
            ),
            (&["ab", "ticket", "update", "T-1"][..], None, None),
        ] {
            let (body, body_file) = match parse_cli(args).unwrap().command {
                Commands::Ticket {
                    cmd:
                        TicketCmd::Create {
                            body, body_file, ..
                        },
                }
                | Commands::Ticket {
                    cmd:
                        TicketCmd::Update {
                            body, body_file, ..
                        },
                } => (body, body_file),
                other => panic!("unexpected command: {other:?}"),
            };
            assert_eq!(body.as_deref(), want_body, "{args:?}");
            assert_eq!(body_file, want_file.map(PathBuf::from), "{args:?}");
        }
        for bad in [
            &[
                "ab",
                "ticket",
                "create",
                "T",
                "--body",
                "x",
                "--body-file",
                "p",
            ][..],
            &[
                "ab",
                "ticket",
                "update",
                "T-1",
                "--body",
                "x",
                "--body-file",
                "p",
            ][..],
            &["ab", "ticket", "create", "T", "--body-file"][..],
        ] {
            assert!(parse_cli(bad).is_err(), "{bad:?}");
        }

        // `ab skills upgrade [--check]`, with `--json` after the subcommand.
        match parse_cli(&["ab", "skills", "upgrade"]).unwrap().command {
            Commands::Skills {
                cmd:
                    SkillsCmd::Upgrade {
                        check,
                        ticket_body,
                        plan,
                        ..
                    },
            } => assert!(!check && !ticket_body && !plan),
            other => panic!("unexpected command: {other:?}"),
        }
        let cli = parse_cli(&["ab", "skills", "upgrade", "--check", "--json"]).unwrap();
        assert!(cli.json);
        match cli.command {
            Commands::Skills {
                cmd:
                    SkillsCmd::Upgrade {
                        check,
                        ticket_body,
                        plan,
                        ..
                    },
            } => assert!(check && !ticket_body && !plan),
            other => panic!("unexpected command: {other:?}"),
        }
        match parse_cli(&["ab", "skills", "upgrade", "--ticket-body"])
            .unwrap()
            .command
        {
            Commands::Skills {
                cmd:
                    SkillsCmd::Upgrade {
                        check,
                        ticket_body,
                        plan,
                        ..
                    },
            } => assert!(!check && ticket_body && !plan),
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(parse_cli(&["ab", "skills", "upgrade", "--ticket-body", "--check"]).is_err());

        // `ab skills upgrade --plan [--json]`, exclusive with `--check` and `--ticket-body`.
        match parse_cli(&["ab", "skills", "upgrade", "--plan"])
            .unwrap()
            .command
        {
            Commands::Skills {
                cmd:
                    SkillsCmd::Upgrade {
                        check,
                        ticket_body,
                        plan,
                        ..
                    },
            } => assert!(!check && !ticket_body && plan),
            other => panic!("unexpected command: {other:?}"),
        }
        let cli = parse_cli(&["ab", "skills", "upgrade", "--plan", "--json"]).unwrap();
        assert!(cli.json);
        assert!(matches!(
            cli.command,
            Commands::Skills {
                cmd: SkillsCmd::Upgrade { plan: true, .. }
            }
        ));
        for bad in [
            &["ab", "skills", "upgrade", "--plan", "--check"][..],
            &["ab", "skills", "upgrade", "--check", "--plan"][..],
            &["ab", "skills", "upgrade", "--plan", "--ticket-body"][..],
            &["ab", "skills", "upgrade", "--ticket-body", "--plan"][..],
        ] {
            assert!(parse_cli(bad).is_err(), "{bad:?}");
        }
        assert!(parse_cli(&["ab", "skills"]).is_err());

        // `ab skills install|uninstall (--user | --local) [--force]`: exactly one scope.
        for verb in ["install", "uninstall"] {
            assert!(parse_cli(&["ab", "skills", verb]).is_err(), "{verb}");
            assert!(
                parse_cli(&["ab", "skills", verb, "--user", "--local"]).is_err(),
                "{verb}"
            );
            assert!(
                parse_cli(&["ab", "skills", verb, "--force"]).is_err(),
                "{verb}"
            );
        }
        let cli = parse_cli(&["ab", "skills", "install", "--user", "--force", "--json"]).unwrap();
        assert!(cli.json);
        match cli.command {
            Commands::Skills {
                cmd: SkillsCmd::Install { user, local, force },
            } => assert!(user && !local && force),
            other => panic!("unexpected command: {other:?}"),
        }
        match parse_cli(&["ab", "skills", "uninstall", "--local"])
            .unwrap()
            .command
        {
            Commands::Skills {
                cmd: SkillsCmd::Uninstall { user, local, force },
            } => assert!(!user && local && !force),
            other => panic!("unexpected command: {other:?}"),
        }

        // Validate subcommand and `ab init --validate`
        assert!(matches!(
            parse_cli(&["ab", "ticket", "validate"]).unwrap().command,
            Commands::Ticket {
                cmd: TicketCmd::Validate
            }
        ));
        match parse_cli(&["ab", "init", "--validate"]).unwrap().command {
            Commands::Init {
                shared,
                yes,
                overwrite_skills,
                validate,
                no_agent,
            } => {
                assert!(!shared);
                assert!(!yes);
                assert!(!overwrite_skills);
                assert!(validate);
                assert!(!no_agent);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        match parse_cli(&["ab", "init"]).unwrap().command {
            Commands::Init {
                shared,
                yes,
                overwrite_skills,
                validate,
                no_agent,
            } => {
                assert!(!shared);
                assert!(!yes);
                assert!(!overwrite_skills);
                assert!(!validate);
                assert!(!no_agent);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(matches!(
            parse_cli(&["ab", "init", "--shared"]).unwrap().command,
            Commands::Init { shared: true, .. }
        ));
        assert!(matches!(
            parse_cli(&["ab", "init", "--no-agent"]).unwrap().command,
            Commands::Init { no_agent: true, .. }
        ));
        assert!(matches!(
            parse_cli(&["ab", "init", "--shared", "--yes"])
                .unwrap()
                .command,
            Commands::Init {
                shared: true,
                yes: true,
                ..
            }
        ));
        // `--yes` only means something for a promotion.
        assert!(parse_cli(&["ab", "init", "--yes"]).is_err());

        // Search with --status / --limit, and bounded limits
        let cli = parse_cli(&[
            "ab",
            "ticket",
            "search",
            "dup terms",
            "--status",
            "done",
            "--limit",
            "5",
            "--json",
        ])
        .unwrap();
        assert!(cli.json);
        match cli.command {
            Commands::Ticket {
                cmd:
                    TicketCmd::Search {
                        query,
                        status,
                        limit,
                    },
            } => {
                assert_eq!(query, "dup terms");
                assert_eq!(status.as_deref(), Some("done"));
                assert_eq!(limit, Some(5));
            }
            other => panic!("unexpected command: {other:?}"),
        }
        match parse_cli(&["ab", "ticket", "search", "x"]).unwrap().command {
            Commands::Ticket {
                cmd: TicketCmd::Search { status, limit, .. },
            } => assert!(status.is_none() && limit.is_none()),
            other => panic!("unexpected command: {other:?}"),
        }
        for bad in ["0", "101", "-1"] {
            assert!(
                parse_cli(&["ab", "ticket", "search", "x", "--limit", bad]).is_err(),
                "--limit {bad}"
            );
        }
        assert!(parse_cli(&["ab", "ticket", "search"]).is_err());

        // Export / import flags (tickets.md §7.1), `--json` before or after.
        for args in [
            &[
                "ab",
                "--json",
                "ticket",
                "export",
                "out",
                "--status",
                "ready,triage",
                "--force",
            ][..],
            &[
                "ab",
                "ticket",
                "export",
                "out",
                "--status",
                "ready,triage",
                "--force",
                "--json",
            ][..],
        ] {
            let cli = parse_cli(args).unwrap();
            assert!(cli.json);
            match cli.command {
                Commands::Ticket {
                    cmd:
                        TicketCmd::Export {
                            dir,
                            status,
                            all,
                            force,
                        },
                } => {
                    assert_eq!(dir, PathBuf::from("out"));
                    assert_eq!(status.as_deref(), Some("ready,triage"));
                    assert!(!all && force);
                }
                other => panic!("unexpected command: {other:?}"),
            }
        }
        match parse_cli(&["ab", "ticket", "export", "out", "--all"])
            .unwrap()
            .command
        {
            Commands::Ticket {
                cmd:
                    TicketCmd::Export {
                        status, all, force, ..
                    },
            } => assert!(status.is_none() && all && !force),
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(
            parse_cli(&[
                "ab", "ticket", "export", "out", "--all", "--status", "ready"
            ])
            .is_err(),
            "--all conflicts with --status"
        );
        assert!(parse_cli(&["ab", "ticket", "export"]).is_err());
        let cli = parse_cli(&[
            "ab",
            "ticket",
            "import",
            ".autobuild/tickets",
            "--status",
            "triage,icebox",
            "--dry-run",
            "--map-file",
            "map.json",
            "--json",
        ])
        .unwrap();
        assert!(cli.json);
        match cli.command {
            Commands::Ticket {
                cmd:
                    TicketCmd::Import {
                        dir,
                        status,
                        dry_run,
                        map_file,
                    },
            } => {
                assert_eq!(dir, PathBuf::from(".autobuild/tickets"));
                assert_eq!(status.as_deref(), Some("triage,icebox"));
                assert!(dry_run);
                assert_eq!(map_file, Some(PathBuf::from("map.json")));
            }
            other => panic!("unexpected command: {other:?}"),
        }
        match parse_cli(&["ab", "ticket", "import", "b"]).unwrap().command {
            Commands::Ticket {
                cmd:
                    TicketCmd::Import {
                        status,
                        dry_run,
                        map_file,
                        ..
                    },
            } => assert!(status.is_none() && !dry_run && map_file.is_none()),
            other => panic!("unexpected command: {other:?}"),
        }

        // List with --all and --status
        match parse_cli(&["ab", "ticket", "list", "--all"])
            .unwrap()
            .command
        {
            Commands::Ticket {
                cmd: TicketCmd::List { status, all },
            } => {
                assert_eq!(status, None);
                assert!(all);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Update with CSV metadata + --clear-parent
        match parse_cli(&[
            "ab",
            "ticket",
            "update",
            "T-5",
            "--status",
            "icebox",
            "--labels",
            "a,b",
            "--priority",
            "urgent",
            "--assignees",
            "",
            "--kind",
            "node",
            "--clear-parent",
        ])
        .unwrap()
        .command
        {
            Commands::Ticket {
                cmd:
                    TicketCmd::Update {
                        id,
                        status,
                        labels,
                        priority,
                        assignees,
                        kind,
                        parent,
                        clear_parent,
                        ..
                    },
            } => {
                assert_eq!(id, "T-5");
                assert_eq!(status.as_deref(), Some("icebox"));
                assert_eq!(labels.as_deref(), Some("a,b"));
                assert_eq!(priority.as_deref(), Some("urgent"));
                assert_eq!(assignees.as_deref(), Some(""));
                assert_eq!(kind.as_deref(), Some("node"));
                assert_eq!(parent, None);
                assert!(clear_parent);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // --parent and --clear-parent must conflict
        assert!(
            parse_cli(&[
                "ab",
                "ticket",
                "update",
                "T-5",
                "--parent",
                "T-1",
                "--clear-parent",
            ])
            .is_err()
        );

        // Block and unblock
        match parse_cli(&["ab", "ticket", "block", "T-2", "--by", "T-1"])
            .unwrap()
            .command
        {
            Commands::Ticket {
                cmd: TicketCmd::Block { id, by },
            } => {
                assert_eq!(id, "T-2");
                assert_eq!(by, "T-1");
            }
            other => panic!("unexpected command: {other:?}"),
        }
        match parse_cli(&["ab", "ticket", "unblock", "T-2", "--by", "T-1"])
            .unwrap()
            .command
        {
            Commands::Ticket {
                cmd: TicketCmd::Unblock { id, by },
            } => {
                assert_eq!(id, "T-2");
                assert_eq!(by, "T-1");
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(parse_cli(&["ab", "ticket", "block", "T-2"]).is_err());
        assert!(parse_cli(&["ab", "ticket", "unblock", "T-2"]).is_err());
    }

    #[test]
    fn doctor_parses_and_removed_1x_commands_hint() {
        assert!(matches!(
            parse_cli(&["ab", "doctor"]).unwrap().command,
            Commands::Doctor
        ));
        assert!(parse_cli(&["ab", "--json", "doctor"]).unwrap().json);

        // `ab upgrade` is a 2.0 command again (ADR 030 §1).
        assert_eq!(removed_1x_command_hint(&["upgrade"]), None);
        match parse_cli(&["ab", "upgrade", "--version", "2.3.0", "--dry-run"])
            .unwrap()
            .command
        {
            Commands::Upgrade {
                version,
                dry_run,
                no_restart,
            } => {
                assert_eq!(version, Some(semver::Version::new(2, 3, 0)));
                assert!(dry_run);
                assert!(!no_restart);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        match parse_cli(&[
            "ab",
            "--json",
            "upgrade",
            "--version",
            "v2.3.0-beta.1",
            "--no-restart",
        ])
        .unwrap()
        .command
        {
            Commands::Upgrade {
                version,
                no_restart,
                ..
            } => {
                assert_eq!(version.unwrap().to_string(), "2.3.0-beta.1");
                assert!(no_restart);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(parse_cli(&["ab", "upgrade", "--version", "x"]).is_err());
        // The root `--version` still prints the version.
        assert_eq!(
            parse_cli(&["ab", "--version"]).unwrap_err().kind(),
            clap::error::ErrorKind::DisplayVersion
        );
        let dispatch = removed_1x_command_hint(&["--json", "dispatch", "--x"]).unwrap();
        assert!(dispatch.contains("use `ab up`"), "{dispatch}");
        assert_eq!(removed_1x_command_hint(&["skills", "upgrade"]), None);
        assert_eq!(removed_1x_command_hint(&["frobnicate"]), None);
        assert_eq!(removed_1x_command_hint::<&str>(&[]), None);
        // `dispatch` is not a (hidden) subcommand: it still fails to parse.
        assert_eq!(
            parse_cli(&["ab", "dispatch"]).unwrap_err().kind(),
            clap::error::ErrorKind::InvalidSubcommand
        );
    }
}

#[derive(Debug, Subcommand)]
pub enum ChannelCommands {
    /// List active channels, optionally including archived custom history
    List {
        #[arg(long)]
        all: bool,
    },
}

#[derive(Debug, clap::Subcommand)]
pub enum DmCommands {
    /// Open (creating if needed) the DM with a peer and print its channel id
    Open {
        /// Active Project Lead (`project-lead` on fresh setups), reactive agent, Build Lead
        /// or unarchived chat agent. Use the address from `ab agent list` and post to
        /// the returned channel id
        peer: String,
    },
    /// Start a chat with a raw agent harness (`claude`, `codex`, `agy`) on its CLI's default
    /// model or `--model`, and print the new peer and channel id
    New {
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
        /// The harness: `claude`, `codex` or `agy` (its CLI must be on PATH)
        runner: String,
        /// The model to pass to the harness (unvalidated; omit for the harness default)
        #[arg(long)]
        model: Option<String>,
    },
    /// Archive a chat: read-only and hidden, history kept, pending wakes dropped. A chat
    /// agent's archive is final; `ab dm open` reopens any other peer's chat
    Archive {
        /// The peer address from `ab agent list` (e.g. `project-lead`)
        peer: String,
    },
    /// List DMs with their peer, active/read-only state and last message time
    List {
        /// List only archived chats
        #[arg(long)]
        archived: bool,
    },
}

#[derive(Debug, clap::Subcommand)]
pub enum RoleCommands {
    /// Clear a reactive role's durable pause and reset its hourly window.
    Resume {
        name: String,
        #[arg(long)]
        json: bool,
    },
    List {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, clap::Subcommand)]

pub enum ScheduleCommands {
    List,
    Run { name: String },
}

#[derive(Debug, clap::Args)]
pub struct ChangeArgs {
    pub name: String,
    #[arg(long)]
    pub build: Option<String>,
    #[arg(long)]
    pub base: Option<String>,
    #[arg(long)]
    pub target: Option<String>,
    #[arg(long)]
    pub branch: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum WorktreeCmd {
    /// Inspect committed changes and unfinished creation attempts
    List {
        #[arg(long)]
        build: Option<String>,
    },
    /// Prepare an owned linked worktree
    Create {
        #[command(flatten)]
        args: ChangeArgs,
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Attach an existing linked worktree without modifying it
    Register {
        #[command(flatten)]
        args: ChangeArgs,
        #[arg(long)]
        path: PathBuf,
        #[arg(long)]
        take_ownership: bool,
    },
    /// Release an abandoned reservation without touching Git resources
    Dismiss {
        name: String,
        #[arg(long)]
        attempt: String,
        #[arg(long)]
        build: Option<String>,
    },
}

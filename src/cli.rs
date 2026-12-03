use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "ab",
    version,
    about = "Autobuild 2.0 — agent-led software development over a durable local message board"
)]
pub struct Cli {
    /// Emit machine-readable JSON output
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Initialize `.autobuild/board.db`, starter `autobuild.toml`, and vendored role skills
    Init {
        /// Overwrite existing vendored skills in `.agents/skills/ab-*`
        #[arg(long)]
        overwrite_skills: bool,
    },

    /// Start the local reactive supervisor daemon
    Up {
        /// Disable the embedded local Web UI HTTP + SSE server
        #[arg(long)]
        no_ui: bool,

        /// Override the Web UI bind host (defaults to `[ui].host` in `autobuild.toml`)
        #[arg(long = "ui-host")]
        ui_host: Option<String>,

        /// Override the Web UI bind port (defaults to `[ui].port` in `autobuild.toml`)
        #[arg(long = "ui-port")]
        ui_port: Option<u16>,
    },

    /// Start the local HTTP + SSE API and Web UI server standalone
    Ui {
        /// Bind host IP address or `localhost` (defaults to `[ui].host` in `autobuild.toml`)
        #[arg(long)]
        host: Option<String>,

        /// Bind TCP port (use `0` for an ephemeral OS-assigned port; defaults to `[ui].port`)
        #[arg(long)]
        port: Option<u16>,

        /// Serve static frontend assets from an external directory instead of embedded assets
        #[arg(long = "ui-dir")]
        ui_dir: Option<PathBuf>,
    },

    /// Launch an interactive native CLI session in the Director role
    Director,

    /// Overview of active builds, running turns, pending wakes, and tickets
    Status {
        /// Include merged and aborted builds
        #[arg(long)]
        all: bool,
    },

    /// Show unread messages across repo-wide channels and pending wakes
    Inbox {
        /// Target actor (defaults to AB_ACTOR or `user`)
        #[arg(long)]
        actor: Option<String>,

        /// Advance read cursors and mark pending wakes done
        #[arg(long)]
        ack: bool,
    },

    /// Block until a wake or unread message arrives for an actor (or timeout expires)
    Wait {
        /// Target actor to wait for (e.g. `director`)
        #[arg(long = "for")]
        target: String,

        /// Maximum wait time in seconds
        #[arg(long, default_value_t = 120)]
        timeout: u64,
    },

    /// Manage local bootstrap tickets
    Ticket {
        #[command(subcommand)]
        cmd: TicketCmd,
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

    /// Queue a specialist agent inside the current build worktree
    Spawn {
        /// Specialist role: planner, plan-reviewer, coder, code-reviewer, tester, reconciler
        role: String,

        /// Clear assignment prompt for the specialist
        #[arg(long)]
        prompt: String,

        /// Optional thread root message ID
        #[arg(long)]
        thread: Option<i64>,

        /// Optional explicit build slug (defaults to AB_BUILD)
        #[arg(long)]
        build: Option<String>,

        /// Override the duplicate-spawn guard when an active job for the same role already exists
        #[arg(long)]
        force: bool,
    },

    /// Schedule or cancel self-wake timers
    Timer {
        #[command(subcommand)]
        cmd: TimerCmd,
    },

    /// Run configured verification commands and record a commit-bound Verify Receipt
    Verify {
        /// Optional explicit build slug (defaults to AB_BUILD)
        #[arg(long)]
        build: Option<String>,
    },

    /// Merge management (Director / User authority)
    Merge {
        #[command(subcommand)]
        cmd: MergeCmd,
    },

    /// Stream Board messages live in the terminal
    Tail {
        /// Optional channel filter (e.g. `merges` or `build-foo`); omit for all channels
        channel: Option<String>,

        /// Number of recent messages to print initially
        #[arg(long, default_value_t = 20)]
        last: usize,
    },
}

#[derive(Debug, Subcommand)]
pub enum TicketCmd {
    /// Create a local ticket
    Create {
        title: String,
        #[arg(long, default_value = "")]
        body: String,
        #[arg(long, default_value = "ready")]
        status: String,
        #[arg(long)]
        target: Option<String>,
    },
    /// List tickets
    List {
        #[arg(long)]
        status: Option<String>,
    },
    /// Show a ticket
    Show { id: String },
    /// Update a ticket
    Update {
        id: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        body: Option<String>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        target: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum BuildCmd {
    /// Start a build for a ticket (provisions Git worktree, branch, channel, and wakes Build Lead)
    Start {
        ticket_id: String,
        #[arg(long)]
        slug: Option<String>,
        #[arg(long)]
        target: Option<String>,
    },
    /// List builds
    List {
        #[arg(long)]
        all: bool,
    },
    /// Show detailed build state, latest receipt, and specialist jobs
    Show { slug: Option<String> },
    /// Update build status, stage, summary, or blocker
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
    },
    /// Grant additional turns to a build (Director / User)
    Budget {
        slug: String,
        #[arg(long)]
        add: i64,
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
    },
    /// Read messages from a channel or thread
    Read {
        channel: String,
        #[arg(long)]
        thread: Option<i64>,
        #[arg(long)]
        since: Option<i64>,
        #[arg(long, default_value_t = 50)]
        limit: i64,
    },
    /// Update the channel's pinned rolling summary
    PinSummary { channel: String, summary: String },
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
        #[arg(long)]
        target: Option<String>,
    },
    /// Cancel a pending timer
    Cancel { id: String },
}

#[derive(Debug, Subcommand)]
pub enum MergeCmd {
    /// Authorize and execute a local merge for a verified build (Director / User only)
    Approve {
        slug: String,
        /// Explicitly waive the clean passing Verify Receipt check with a logged reason
        #[arg(long)]
        waive_verify: Option<String>,
    },
}

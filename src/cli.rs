use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

use crate::config::UiConfig;
use crate::fixtures::FixtureScenario;

pub const NON_TTY_FALLBACK_NOTICE: &str =
    "[ab up] stdin/stdout is not a TTY; falling back to headless stderr mode";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UpUiFlags {
    pub tui: bool,
    pub no_tui: bool,
    pub web: bool,
    pub no_web: bool,
    pub no_ui: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedUpUi {
    pub run_tui: bool,
    pub run_web: bool,
    pub non_tty_fallback_notice: Option<&'static str>,
}

/// Resolves effective UI modes for `ab up` from `[ui]` config, CLI flags, and TTY availability.
pub fn resolve_up_ui(cfg: &UiConfig, flags: &UpUiFlags, is_tty: bool) -> Result<ResolvedUpUi> {
    let (want_tui, want_web) = if flags.no_ui {
        (false, false)
    } else {
        let tui = if flags.tui {
            true
        } else if flags.no_tui {
            false
        } else {
            cfg.tui
        };
        let web = if flags.web {
            true
        } else if flags.no_web {
            false
        } else {
            cfg.web
        };
        (tui, web)
    };

    if !is_tty {
        if want_tui && flags.tui {
            bail!(
                "--tui requires an interactive TTY (stdin and stdout must be terminals); omit --tui or pass --no-tui / --no-ui for headless mode"
            );
        }
        if want_tui {
            return Ok(ResolvedUpUi {
                run_tui: false,
                run_web: want_web,
                non_tty_fallback_notice: Some(NON_TTY_FALLBACK_NOTICE),
            });
        }
    }

    Ok(ResolvedUpUi {
        run_tui: want_tui,
        run_web: want_web,
        non_tty_fallback_notice: None,
    })
}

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
        /// Overwrite existing vendored skills in `.agents/skills/ab-*` and replace existing non-symlink entries in `.claude/skills/ab-*`
        #[arg(long)]
        overwrite_skills: bool,

        /// Validate the configured ticket source / external adapter after initialization
        #[arg(long)]
        validate: bool,
    },

    /// Start the local reactive supervisor daemon (with foreground TUI by default)
    Up {
        /// Force-enable the foreground Terminal UI (fails if stdin/stdout is not a TTY)
        #[arg(long, conflicts_with = "no_tui")]
        tui: bool,

        /// Disable the foreground Terminal UI and run headless on stderr
        #[arg(long = "no-tui", conflicts_with = "tui")]
        no_tui: bool,

        /// Enable the opt-in local Web UI HTTP + SSE server
        #[arg(long, conflicts_with = "no_web")]
        web: bool,

        /// Disable the local Web UI HTTP + SSE server
        #[arg(long = "no-web", conflicts_with = "web")]
        no_web: bool,

        /// Disable both the foreground TUI and the local Web UI server
        #[arg(long = "no-ui", conflicts_with_all = ["tui", "web"])]
        no_ui: bool,

        /// Override the Web UI bind host (defaults to `[ui].host` in `autobuild.toml`)
        #[arg(long = "ui-host")]
        ui_host: Option<String>,

        /// Override the Web UI bind port (defaults to `[ui].port` in `autobuild.toml`)
        #[arg(long = "ui-port")]
        ui_port: Option<u16>,
    },

    /// Launch the standalone Terminal UI (default) or opt-in local Web UI server
    Ui {
        /// Launch the native Terminal UI (default)
        #[arg(long, conflicts_with = "web")]
        tui: bool,

        /// Launch the opt-in local HTTP + SSE API and Web UI server
        #[arg(long, conflicts_with = "tui")]
        web: bool,

        /// Bind host IP address or `localhost` (requires `--web`; defaults to `[ui].host`)
        #[arg(long, requires = "web")]
        host: Option<String>,

        /// Bind TCP port (requires `--web`; use `0` for an ephemeral OS-assigned port)
        #[arg(long, requires = "web")]
        port: Option<u16>,

        /// Serve static frontend assets from an external directory instead of embedded assets (requires `--web`)
        #[arg(long = "ui-dir", requires = "web")]
        ui_dir: Option<PathBuf>,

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
        #[arg(long = "dump-frame", value_name = "WxH", conflicts_with = "web")]
        dump_frame: Option<String>,

        /// Comma-separated key sequence to feed before dumping the frame (requires `--dump-frame`),
        /// e.g. `i,a,Shift+Enter,b,Enter`
        #[arg(
            long,
            value_name = "SEQ",
            requires = "dump_frame",
            conflicts_with = "web"
        )]
        keys: Option<String>,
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

    /// Manage tickets (local Board or configured external adapter)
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

    /// Show or update the Director Briefing (`#general` pinned summary)
    Briefing {
        #[command(subcommand)]
        cmd: BriefingCmd,
    },

    /// Queue a specialist agent inside the current build worktree
    Spawn {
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
    },

    /// Schedule or cancel self-wake timers
    Timer {
        #[command(subcommand)]
        cmd: TimerCmd,
    },

    /// Director-driven ephemeral runner overrides (ADR 009; Director / User only)
    Runner {
        #[command(subcommand)]
        cmd: RunnerCmd,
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
    /// Create a ticket
    Create {
        title: String,
        #[arg(long, default_value = "")]
        body: String,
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
    /// Show a ticket
    Show { id: String },
    /// Update a ticket
    Update {
        id: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        body: Option<String>,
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
        /// Link a pull request by URL (http(s); the PR number is parsed when recognizable)
        #[arg(long, conflicts_with = "clear_pr")]
        pr: Option<String>,
        /// Link (or override the parsed) pull request number
        #[arg(long = "pr-number", conflicts_with = "clear_pr")]
        pr_number: Option<i64>,
        /// Clear the linked pull request
        #[arg(long = "clear-pr")]
        clear_pr: bool,
    },
    /// Grant additional turns to a build (Director / User)
    Budget {
        slug: String,
        #[arg(long)]
        add: i64,
    },
    /// Resolve held (unverifiable) orphaned turns of a build, or the Director's, as assumed dead
    /// (Director / User). Refuses (exit 3) if any held turn has a verified live process.
    #[command(group(
        clap::ArgGroup::new("reconcile_target")
            .required(true)
            .multiple(false)
            .args(["slug", "director"])
    ))]
    Reconcile {
        slug: Option<String>,
        /// Target the held reactive Director turn instead of a build
        #[arg(long)]
        director: bool,
        /// Required: declare the held turns dead (there is no bare form)
        #[arg(long, required = true)]
        assume_dead: bool,
        /// Required: why you are sure the processes are gone (recorded and posted)
        #[arg(long, required = true)]
        reason: String,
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
pub enum RunnerCmd {
    /// Set (replace) the runner override for a scope: `director`, `default`, or a role name
    Override {
        /// Override scope: `director`, `default`, or a build-scoped role (`lead`, `coder`, ...)
        scope: String,
        /// Runner: `claude`, `codex`, `agy`, `sh:<cmd>`, or `cmd:<path>`
        #[arg(long)]
        runner: String,
        /// Optional model (never inherited from config when omitted)
        #[arg(long)]
        model: Option<String>,
        /// Extra runner argument (repeatable; never inherited from config when omitted)
        #[arg(long = "arg", allow_hyphen_values = true, value_name = "ARG")]
        args: Vec<String>,
        /// Optional time-to-live (e.g. `30m`, `2h`); omit for no expiry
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
        /// Clear every override (also lifts a Director fallback hold)
        #[arg(long)]
        all: bool,
    },
    /// List active runner overrides (including pending Director fallback rows)
    List,
}

#[derive(Debug, Subcommand)]
pub enum MergeCmd {
    /// Authorize and execute a local merge for a verified build (Director / User only)
    Approve {
        slug: String,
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
    fn up_flag_parsing_and_conflicts() {
        // Default `ab up`
        let cli = parse_cli(&["ab", "up"]).unwrap();
        match cli.command {
            Commands::Up {
                tui,
                no_tui,
                web,
                no_web,
                no_ui,
                ..
            } => {
                assert!(!tui && !no_tui && !web && !no_web && !no_ui);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Combinable flags
        assert!(parse_cli(&["ab", "up", "--tui", "--web"]).is_ok());
        assert!(parse_cli(&["ab", "up", "--no-tui", "--web", "--ui-port", "0"]).is_ok());
        assert!(parse_cli(&["ab", "up", "--tui", "--no-web"]).is_ok());
        assert!(parse_cli(&["ab", "up", "--no-ui"]).is_ok());

        // Conflicts
        assert!(parse_cli(&["ab", "up", "--tui", "--no-tui"]).is_err());
        assert!(parse_cli(&["ab", "up", "--web", "--no-web"]).is_err());
        assert!(parse_cli(&["ab", "up", "--no-ui", "--tui"]).is_err());
        assert!(parse_cli(&["ab", "up", "--no-ui", "--web"]).is_err());
    }

    #[test]
    fn resolve_up_ui_truth_table() {
        let default_cfg = UiConfig::default(); // tui=true, web=false
        let web_on_cfg = UiConfig {
            tui: false,
            web: true,
            ..UiConfig::default()
        };

        // TTY: defaults -> TUI on, Web off
        assert_eq!(
            resolve_up_ui(&default_cfg, &UpUiFlags::default(), true).unwrap(),
            ResolvedUpUi {
                run_tui: true,
                run_web: false,
                non_tty_fallback_notice: None,
            }
        );

        // Non-TTY: default TUI falls back cleanly with notice
        assert_eq!(
            resolve_up_ui(&default_cfg, &UpUiFlags::default(), false).unwrap(),
            ResolvedUpUi {
                run_tui: false,
                run_web: false,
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

        // Non-TTY: --no-tui or --no-ui emits no fallback notice
        assert_eq!(
            resolve_up_ui(
                &default_cfg,
                &UpUiFlags {
                    no_tui: true,
                    web: true,
                    ..UpUiFlags::default()
                },
                false,
            )
            .unwrap(),
            ResolvedUpUi {
                run_tui: false,
                run_web: true,
                non_tty_fallback_notice: None,
            }
        );
        assert_eq!(
            resolve_up_ui(
                &web_on_cfg,
                &UpUiFlags {
                    no_ui: true,
                    ..UpUiFlags::default()
                },
                false,
            )
            .unwrap(),
            ResolvedUpUi {
                run_tui: false,
                run_web: false,
                non_tty_fallback_notice: None,
            }
        );

        // Config web=true, tui=false on non-TTY -> no fallback notice, web stays on
        assert_eq!(
            resolve_up_ui(&web_on_cfg, &UpUiFlags::default(), false).unwrap(),
            ResolvedUpUi {
                run_tui: false,
                run_web: true,
                non_tty_fallback_notice: None,
            }
        );
    }

    #[test]
    fn ui_flag_parsing_conflicts_and_requirements() {
        // Default `ab ui`
        assert!(parse_cli(&["ab", "ui"]).is_ok());
        assert!(parse_cli(&["ab", "ui", "--tui"]).is_ok());
        assert!(parse_cli(&["ab", "ui", "--web", "--port", "0"]).is_ok());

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
        assert!(parse_cli(&["ab", "ui", "--fixture", "--no-sim", "--web", "--port", "0"]).is_ok());
        assert!(parse_cli(&["ab", "ui", "--dump-frame", "80x24", "--keys", "j,Tab"]).is_ok());

        // Conflicts & requirements
        assert!(parse_cli(&["ab", "ui", "--tui", "--web"]).is_err());
        assert!(parse_cli(&["ab", "ui", "--port", "0"]).is_err());
        assert!(parse_cli(&["ab", "ui", "--host", "127.0.0.1"]).is_err());
        assert!(parse_cli(&["ab", "ui", "--ui-dir", "/tmp"]).is_err());
        assert!(parse_cli(&["ab", "ui", "--no-sim"]).is_err());
        assert!(parse_cli(&["ab", "ui", "--keys", "j"]).is_err());
        assert!(parse_cli(&["ab", "ui", "--web", "--dump-frame", "80x24"]).is_err());
        assert!(parse_cli(&["ab", "ui", "--fixture", "nonexistent"]).is_err());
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
                cmd: MergeCmd::Complete { slug, force },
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
                cmd: BriefingCmd::Set { stdin, .. },
            } => assert!(stdin),
            other => panic!("unexpected: {other:?}"),
        }

        match parse_cli(&["ab", "briefing", "set", "--clear"])
            .unwrap()
            .command
        {
            Commands::Briefing {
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
                assert_eq!(body, "Details");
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

        // Validate subcommand and `ab init --validate`
        assert!(matches!(
            parse_cli(&["ab", "ticket", "validate"]).unwrap().command,
            Commands::Ticket {
                cmd: TicketCmd::Validate
            }
        ));
        match parse_cli(&["ab", "init", "--validate"]).unwrap().command {
            Commands::Init {
                overwrite_skills,
                validate,
            } => {
                assert!(!overwrite_skills);
                assert!(validate);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        match parse_cli(&["ab", "init"]).unwrap().command {
            Commands::Init {
                overwrite_skills,
                validate,
            } => {
                assert!(!overwrite_skills);
                assert!(!validate);
            }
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
}

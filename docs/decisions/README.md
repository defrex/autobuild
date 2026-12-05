# Architectural Decision Records

Short records capturing *why* key architectural decisions were made (or outlining active `[OPEN]` trade-offs before implementation).

| ADR | Status | Summary |
|---|---|---|
| [`001-local-first.md`](001-local-first.md) | Decided | Local-first execution with Git worktrees; defer cloud-native agent runners |
| [`002-reactive-builds.md`](002-reactive-builds.md) | Decided | Reactive wake-on-event coordinators with self-scheduled timers |
| [`003-director-merge-authority.md`](003-director-merge-authority.md) | Decided | Director owns merge authority to prevent parallel merge thrash |
| [`004-implementation-stack.md`](004-implementation-stack.md) | Decided | Rust core (`ab` binary), language-independent extensions, CLI-first / MCP-ready |
| [`005-local-web-ui.md`](005-local-web-ui.md) | Superseded (partial) | Local Vite Web UI served by `ab` (now opt-in via ADR 006), live file-backed turn streaming, message-first control |
| [`006-tui-default.md`](006-tui-default.md) | Decided | Native Rust TUI (`ratatui`) as default interface for `ab up` and `ab ui`; Web UI opt-in; fixture & frame-dump harness; reactive Director default & Briefing workflow |
| [`007-distribution.md`](007-distribution.md) | Decided | GitHub Releases single-binary matrix (`darwin`/`linux-musl`) + `@defrex/autobuild` npm `optionalDependencies` packages (`next` for prereleases, zero `postinstall`) + `cargo binstall` |
| [`008-ticket-adapters.md`](008-ticket-adapters.md) | Decided | Storage-agnostic canonical ticket primitives (`icebox`, `create_labels`, priority, assignees, blockers, integration tree), out-of-process stdio NDJSON adapter protocol with push events, and companion `ab-tickets-github` adapter |
| [`009-director-runner-overrides.md`](009-director-runner-overrides.md) | Decided | Director-owned soft model policy via ephemeral Board-backed `ab runner override`s, failed `lead` turns escalate to Director, and a deterministic any-failure / liveness-timeout `[director.fallback]` — no error classification, no 1.x `alternates` |
| [`010-interrupted-turn-resume.md`](010-interrupted-turn-resume.md) | Decided | Turns that end normally stay fresh. Turns interrupted by timeout, shutdown, or crash resume their native CLI session (claude/codex/agy) when runner and model are unchanged. Shutdown and startup reconciliation auto-resume operator-caused interruptions; timeouts go to the Lead; a failed resume falls back to fresh once |
| [`011-mid-turn-messages.md`](011-mid-turn-messages.md) | Decided | Messages arriving mid-turn are never lost (pinned by tests). Staleness is handled by a skill-level, non-acking check for newer messages before irreversible actions and before exiting. A deterministic unseen-message guard and live injection stay `[OPEN]` until real use shows they are needed |
| [`012-inherited-env-guard.md`](012-inherited-env-guard.md) | Decided | `ab` honors an inherited `AB_REPO_ROOT` only when it matches the current directory's repository (or, outside Git, the directory itself) and refuses otherwise. A process carrying `AB_TURN_ID`/`AB_ROLE` can never act as `user`. Shared sanitizing test helpers and a hostile-env regression suite stand in for a source lint; the matching-cwd case stays a documented residual risk |
| [`013-turn-budget-backstop.md`](013-turn-budget-backstop.md) | Decided | The turn budget is a runaway backstop, not a work meter. Hard cap raised to 75 and still pauses. A soft `review_turns_interval` (25) wakes the Director for review without pausing. Leads self-monitor for churn. T-48's turn-counting exceptions are dropped |

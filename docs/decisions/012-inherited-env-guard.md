# ADR 012: Guard Against Inherited Turn Environments

- **Status:** Decided
- **Date:** 2026-12-05

## Context

Agent turns run with `AB_REPO_ROOT`, `AB_ACTOR`, `AB_ROLE`, `AB_TURN_ID`, and (for build-scoped turns) `AB_BUILD*` exported, so that every `ab` call they make reaches the right Board as the right actor ([`design/runtime.md`](../design/runtime.md) §2). Every process those turns spawn inherits the same values: scratch shells, test suites, and the `ab` binaries those tests launch.

Before this change, `ab` honored `AB_REPO_ROOT` whenever the path existed and never looked at the current directory. It also fell back to the actor `user` whenever `AB_ACTOR` was unset. That allowed several incidents on the live Board:

- Scratch experiments (`ab init`, `ab msg post`, `ab ticket create`, `ab build start`) run from a temp directory inside a turn wrote to the live Board. `ab init` vendored skills and `.claude/skills` into the live repository.
- Integration tests that spawned `ab` without fully sanitizing the environment posted fixture messages and created fixture tickets on the live Board.
- Processes that dropped `AB_ACTOR` but kept the rest of the turn environment posted as `user`, impersonating the human.

## Decision

1. **Root guard.** `ab` honors an inherited `AB_REPO_ROOT` only when it matches the current directory. Inside Git, the current directory's main repository root (via the Git common directory) must equal it. Outside Git, the current directory must be it. Comparison is canonical. If `AB_REPO_ROOT` cannot be resolved to a directory, `ab` refuses, with distinct diagnostics for "does not exist" and other resolution errors. Unset or empty `AB_REPO_ROOT` keeps plain Git discovery. The refusal happens in `Service::from_env` before any configuration load, Board open, or file write. Full rules: [`design/runtime.md`](../design/runtime.md) §2 "Repository Root Resolution & Inherited-Environment Guard".
2. **Actor guard.** An empty `AB_ACTOR` counts as unset. While `AB_TURN_ID` or `AB_ROLE` is set, the actor `user` is refused, whether it came from the default or from an explicit `AB_ACTOR=user`. Scope: [`design/board.md`](../design/board.md) §4 "Actor Identity & Scoping".
3. **Opt-in is the existing variable.** To use a scratch board, set `AB_REPO_ROOT` to that directory (`cd "$(mktemp -d)" && AB_REPO_ROOT="$PWD" ab init`), or unset it. No new flag.
4. **Test hygiene through shared helpers.** Integration tests launch `ab` through shared helpers that strip every inherited `AB_*` and pin cwd and `AB_REPO_ROOT` to the test's temp repository. A hostile-environment regression suite proves zero writes to a snapshot of a temp "live" repository, comparing directories, file bytes, and symlink targets.

## Alternatives Rejected

- **Detect "running under a test" from `CARGO_*` variables.** Fragile, test-runner specific, and it also fires for agents that legitimately use `cargo run`.
- **A `--repo` flag.** Not needed: setting `AB_REPO_ROOT` already expresses the opt-in.
- **Warn only.** A warning still writes to the live Board, which is the failure we want to prevent.
- **A source-text lint over test files banning direct `ab` spawns and `AB_*` loops.** A line-substring heuristic rejects legitimate hostile-env fixture construction, comments, and strings. It misses aliased or multi-line `Command` construction. It would also force concurrent builds to rewrite safe tests. Dropped in favor of the shared helpers plus the regression suite.

## Consequences

- **Fail-closed on stale roots.** A nonexistent `AB_REPO_ROOT` left in a human's shell now errors instead of silently falling back to the current directory. The message names the remedy.
- **Matching-cwd residual risk.** A process whose cwd is inside the live repository with a matching (or absent) `AB_REPO_ROOT` looks exactly like a legitimate turn or a human, and is allowed. This includes an agent that strips every `AB_*` variable, and a test that spawns `ab` from the live worktree without pinning cwd. No lint catches the latter; the shared helpers and the hostile-env suite are the mitigation.
- **Actor guard scope.** The guard covers identity resolved by `Service::from_env` (CLI, `ab up` / `ab ui` startup). The HTTP Web UI and TUI human actions construct `user` explicitly and are outside it.
- Inherited `AB_ACTOR` / `AB_BUILD` still apply on a scratch board that was opted into via `AB_REPO_ROOT`. This is harmless, and `user` impersonation stays impossible while turn markers are present.

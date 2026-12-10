# ADR 022: Agent-Driven Initialization (`ab init`) and Diagnostic Health Reports (`ab doctor`)

- **Status:** Decided
- **Date:** 2026-12-10

## Context

Autobuild 2.0's initial `ab init` combined mechanical setup (creating `.autobuild/board.db`, installing vendored skills, syncing `.claude/skills/ab-*`) with config loading (`Config::load`) and an optional `--validate` adapter check. Real repository migrations from Autobuild 1.x (Wren, Flint) and fresh repository setups exposed two structural problems:

1. **Chicken-and-egg failure on unmigrated or partial repos.** `ab init` ran `Config::load` *before* installing skills. Any 1.x repository carrying `tickets.source = "file"`, `tickets.source = "hosted"`, scalar `forge = "github"`, `[hooks.*].url`, or a 1.x `.autobuild/local.toml` failed `ab init` before `ab-guide` (and `references/migrate-1x.md`) was installed — even though the config error itself directed the user to run `ab init` to install `migrate-1x.md`.
2. **Fail-fast validation is hostile to agent-driven setup.** When an agent sets up a new repository or migrates a 1.x repository, bailing on the first config or adapter error forces slow, blind trial-and-error. What an agent actually needs is a complete, non-fatal health report of everything currently right, partial, or legacy in the repository so it can fix issues in one informed pass and re-check until clean.

## Decision

### 1. Mechanical-First, Agent-Driven `ab init`

`ab init` separates deterministic mechanical scaffolding from judgment-heavy repository setup and 1.x migration:

- **Mechanical phase (always runs, never fails on invalid/1.x config):**
  1. Creates `.autobuild/` state directories and initializes `.autobuild/board.db`.
  2. Writes a starter `autobuild.toml` only when none exists (never overwrites an existing file).
  3. Installs the 9 embedded 2.0 skills (8 role skills + `ab-guide` with `references/`) and their pristine baselines under `.agents/skills/.ab-pristine/` without clobbering existing edited files (unless `--overwrite-skills` is passed).
  4. Syncs relative `.claude/skills/ab-*` symlinks whenever `.claude` exists or (if config parses cleanly) any role uses `claude`.
  5. Ensures `.autobuild/` is excluded via `.git/info/exclude` when not already ignored by Git.
  6. Runs the `ab doctor` diagnostic report against the repository.
- **Two invocation modes:**
  - **Agent / non-TTY mode** (detected coding-agent harness env, inherited `AB_*`, non-TTY stdio, `--no-agent`, or `--json`): runs the mechanical phase only and outputs the structured `ab doctor` report plus a pointer to `ab-guide` (and `references/migrate-1x.md` when legacy 1.x artifacts are detected). This lets an already-running coding agent drive setup or migration cleanly.
  - **Interactive human TTY mode** (human terminal without `--no-agent` or `--json`): after the mechanical phase, probes installed local coding CLIs (`claude`, `codex`, `agy`) and launches an interactive setup agent session seeded with the `ab doctor` report and `ab-guide` so the agent can inspect the repo, configure `autobuild.toml` / `[verify].commands` / adapters (or guide a 1.x → 2.0 upgrade), and re-run `ab doctor` until clean. If no supported CLI is on `PATH`, prints the doctor report and next steps cleanly.
- **`ab init --validate` replaced by `ab doctor`:** `--validate` is deprecated in favor of `ab doctor` (kept as a transitional alias that emits a deprecation notice and prints the `ab doctor` report so existing scripts do not break abruptly).

### 2. Dedicated `ab doctor` Diagnostic Command

`ab doctor [--json]` is a read-only, non-failing diagnostic command designed primarily for agents (and readable by humans):

- **Collects every check it can in one pass** instead of aborting on the first failure. Dependent checks (such as network adapter validation when config fails to parse) are explicitly reported as `skipped` with their reason.
- **Classifies overall repository state** into one of:
  - `uninitialized` — `.autobuild/board.db` or vendored skills not installed yet;
  - `legacy_1x` — unambiguous Autobuild 1.x artifacts detected (`autobuild.toml` 1.x keys/sources, 1.x `.autobuild/local.toml`, leftover 1.x `ab-*` skills, 1.x `ab-guide` content, `.autobuild/tickets/`, or `.autobuild/autobuild.sqlite` without migrated 2.0 config);
  - `partial` — 2.0 initialized, but one or more checks reported `error` or blocking setup gaps (e.g., empty `[verify].commands`, missing credentials, failing adapter check);
  - `healthy` — zero `error` findings (may still include `warn` / `info`).
- **Diagnostic categories:**
  1. **Config (`autobuild.toml` & `.autobuild/local.toml`):** parse errors, validation errors, full 1.x key/role/source migration hints (covering `baseBranch`, `capacity`, `forge = "..."`, `tickets.source = "file"|"hosted"|"linear"`, `roles.{plan,plan-review,implement,code-review,reconcile,finalize,propose,harvest,judge}`, `roles.*.{runtime,alternates,account,sessionBudgetSeconds}`, `[profiles]`, `plugins`, `[workspace]`, `[accounts]`, `[store]`, `[[generated]]`, `[[merge]]`/`[[landing]]`, `[policy]`, `[finalize]`, `[pr]`, `[orchestrator]`, `[upgrade]`, `ticketScanIntervalSeconds`, `[hooks.*].{url,secretEnv,timeoutSeconds}`), and empty `[verify].commands`.
  2. **Skills:** missing vendored skills, baseline drift (`ab skills upgrade --check` rules), leftover 1.x `ab-*` skills, **1.x `ab-guide` content detection** (catching legacy `ab-guide` that shares the 2.0 skill name), and `.claude/skills/ab-*` symlink health.
  3. **Runners & Environment:** whether every configured `[director]`, `[director.fallback]`, and `[roles.*]` CLI executable resolves on `PATH` (or exists for `cmd:`), `gh` CLI availability when GitHub adapters are configured, and a notice when a repo-root `.env` exists while expected adapter credentials are absent from the shell environment (since 2.0 does not auto-load `.env`).
  4. **Tickets:** runs `ticket.validate` (credentials, repo access, permissions, missing managed/scope labels with ready-to-run `gh label create` commands), surfaces legacy 1.x GitHub state/link labels (e.g., open in-scope issues carrying `autobuild:doing`), and notes leftover 1.x `.autobuild/tickets/` directories.
  5. **Forge:** runs `forge.validate` (credentials, repo reachability, `gh` presence).
  6. **Git & Worktrees:** verifies `base_branch` exists, `.autobuild/` is ignored by Git, and flags leftover in-repo `.autobuild/worktrees/` or stale pre-existing `ab/*` branches.
- **Exit status & `--json`:** `--json` emits `{ state, ok, checks: [{ id, category, status, summary, detail?, hint?, commands? }] }` where `status` is `ok | info | warn | error | skipped`. Exits `0` when `ok` (zero `error` findings) and non-zero when any `error` exists, while always printing the complete JSON report to stdout so an agent can parse and act on partial states.

## Consequences

- **No more migration deadlocks:** Running `ab init` on any 1.x repository always installs `ab-guide` and hands the agent a complete `ab doctor` report identifying every 1.x artifact and config delta.
- **Better first-run onboarding:** Fresh repositories get guided setup (detecting build/test commands for `[verify].commands`, picking runners and ticket/forge adapters) without encoding repo-specific heuristics in Rust core.
- **Single source of truth for readiness:** Replaces scattered startup warnings and `--validate` flags with one structured health surface usable by setup agents, human operators, and CI scripts.

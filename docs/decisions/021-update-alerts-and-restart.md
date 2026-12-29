# ADR 021: Update Alerts, Agent-Led Upgrades, and Self-Restart

- **Status:** Decided (amended by [ADR 030](030-tiered-deterministic-upgrades.md))
- **Date:** 2026-12-09
- **Hat:** Product

## Context

Autobuild 2.0 already handles the **post-binary-upgrade** half of upgrades: under [ADR 017](017-skill-upgrades.md), when a newer `ab` binary starts up, `Supervisor::startup` detects skill drift against `.agents/skills/.ab-pristine/` and wakes the Director to file and run a skill-upgrade build.

Three gaps remain in the end-to-end upgrade experience:

1. **Discovery:** A running Mission Control dashboard (`ab up` / `ab ui`) never checks whether a newer release of Autobuild exists, so users only learn about releases manually.
2. **Actionability:** Upgrading `ab` itself (bumping a repo-pinned `@defrex/autobuild` dependency, updating a global npm/bun/Homebrew/standalone install, and merging updated skills) still requires the user to run shell commands manually. Because Autobuild is already running coding agents in the repository, upgrades should be agent-led, visible in the **Builds** pane, and fast-tracked so a routine version bump and skill merge does not drag through full feature planning and acceptance testing.
3. **Restarting `ab up`:** Even after an upgrade lands on disk, the running `ab up` process stays on the old binary until restarted. Requiring the user to figure out a quiet moment, quit, and re-run `ab up` adds friction; the Director can choose a quiet window and trigger a clean self-restart automatically, while keeping a manual one-click restart available in the TUI.

All agent work during an upgrade must remain **native and visible on the Board** — never a hidden background LLM inside a CLI command (1.x's `ab upgrade` pattern stays rejected). In 2.0, `ab skills upgrade` is purely deterministic `git merge-file` and never invokes an agent; conflict resolution happens via visible specialists spawned by the Build Lead.

## Decision

### 1. Periodic, Track-Aware Update Check

- **Release source:** Unauthenticated GitHub Releases API (`GET https://api.github.com/repos/defrex/autobuild/releases?per_page=100`, `Accept: application/vnd.github+json`, `User-Agent: autobuild/<version>`), using conditional `If-None-Match` (`ETag`) so unchanged checks return `304 Not Modified`. Transport uses `ureq` + `rustls` (already in the workspace via `crates/ab-github`) with a short total timeout (`5s`).
- **Track-aware semver matching:** Compare `CARGO_PKG_VERSION` against non-draft release tags (`v<semver>` or `<semver>`):
  - **Stable binary (`2.x.y`, no pre-release):** only alert on strictly newer stable releases (no pre-release suffix).
  - **Pre-release binary (e.g. `2.0.0-beta.3`):** alert on strictly newer stable releases *or* strictly newer pre-releases on the same pre-release track (`beta` matches `beta.*`, `alpha` matches `alpha.*`, `rc` matches `rc.*`).
  - Pick the highest matching semver release strictly greater than the running version.
- **Shared user-level cache:** Persist the latest fetch result at `$XDG_CACHE_HOME/autobuild/update-check.json` (fallback: `$HOME/.cache/autobuild/update-check.json` on Linux, `~/Library/Caches/autobuild/update-check.json` on macOS), written atomically (temp file + rename). Storing the filtered release list (up to 20 releases, each release `body` capped at `16 KiB`) lets multiple repositories on different tracks share one check without duplicate API traffic.
- **Cadence & hygiene:** Checked asynchronously on `ab up` / `ab ui` startup and periodically every `[updates].check_interval_seconds` (default `21600` = 6 hours, valid `300..=604800`, hot-reloaded; `0` disables periodic re-checks). Controlled by `[updates].check` (default `true`; both `[updates]` keys are allowed in `.autobuild/local.toml`) and `AB_NO_UPDATE_CHECK` (any non-empty value disables). Unconditionally disabled in `--fixture`, `--dump-frame`, and automated tests. Network/parse errors fail silently (never block startup, ticks, or the TUI, and never display error banners).

### 2. Mission Control Top-Bar Badge & Update Modal

- **Top-bar badge:** Rendered beside `Autobuild 2.0` on the left of the top bar (omitted cleanly only when terminal width cannot fit tabs + badge). At most one state shows, in priority order:
  1. **`↻ Restart <ver>`** (or `↻ Restarting…` while draining / `↻ Restart pending` while deferred for an unsent draft): shown when the resolved on-disk `ab` binary is strictly newer than the running `ab up` binary. Clicking requests an immediate graceful restart (`ab restart --now`).
  2. **`↑ Upgrading <ver>`**: shown while a non-terminal ticket (`triage`/`ready`/`in_progress`) or non-terminal build titled `Upgrade Autobuild to <ver>` is open. Clicking jumps to that build's channel on `Feeds` (if active) or its ticket on `Issues`, preventing duplicate upgrade tickets.
  3. **`↑ <ver>`**: shown when a strictly newer track-compatible release is available and no upgrade ticket is open for it. Clicking (or pressing `u` outside composers/modals) opens the **Update modal**.
- **Update modal:** Centered overlay titled `Autobuild Update · <current> → <latest>`, displaying the GitHub Release notes rendered through the existing CommonMark + GFM Markdown renderer (scrollable) and two actions: **`[Upgrade]`** (default focus, `Enter`) and **`[Cancel]`** (`Esc`). `Cancel` simply closes the modal and leaves the top-bar badge visible — there is no skip/hide state.
- **Immediate bare ticket creation:** Pressing **`[Upgrade]`** runs off the UI thread (non-blocking), deduplicates against open `Upgrade Autobuild to <version>` tickets, and files a `ready` ticket as `user` via `Service::create_ticket`:
  - Title: `Upgrade Autobuild to <version>`
  - Body: intentionally minimal — states the current version, target version, release URL, and points to `## Autobuild Upgrade Builds` without hard-coding package managers or install paths so the agents adapt to the repository's environment.
  - Normal `#intake` routing wakes the Director to start the build directly into the **Builds** pane.

### 3. Agent-Led Upgrade Builds (Skills, Zero Hidden Agents)

Canonical `skills/lead/SKILL.md` generalizes `## Skill Upgrade Builds` into **`## Autobuild Upgrade Builds`**, covering both `Upgrade Autobuild to <version>` (binary + skills) and `Upgrade Autobuild skills to <version>` (ADR 017 post-manual-upgrade skill drift):

- **Fast-track lifecycle:** Skips `planner`, `plan-reviewer`, and `tester` (unless the upgrade breaks repository tests or touches non-Autobuild code).
- **Native agent execution:**
  1. Stage `coding`: the Lead spawns **`coder`** to detect how `ab` is installed (repo-pinned `@defrex/autobuild` in `package.json` with bun/npm/pnpm, global npm/bun, Homebrew, `cargo binstall`, standalone tarball, etc.), upgrade `ab` to `<version>`, confirm `<new-ab> --version` matches `<version>`, and run `<new-ab> skills upgrade --json` in the worktree (which is purely deterministic `git merge-file` and never invokes a hidden agent).
  2. **Conflict resolution:** If any skill files are `conflicted`, the Lead spawns **`reconciler`** (or **`coder`**) visibly inside the build to resolve conflicts natively under the ADR 017 resolution contract, then reruns `<new-ab> skills upgrade`.
  3. **Verification with the new binary:** `ab verify` must be invoked using the **newly installed** `ab` binary (e.g. `./node_modules/.bin/ab verify` in a repo-pinned JS project, or updated `ab` on `PATH` globally) so the auto-run `ab skills upgrade --check` validates against the new binary's embedded defaults rather than the running supervisor's older binary.
  4. **Zero-diff global upgrades:** If `ab` is installed globally (not pinned in the repository) and all skills are already `current` (empty git diff), the Lead confirms `<new-ab> --version` matches `<version>` and asks `@director` to close the ticket / complete the build without opening an empty PR.
  5. **Review & merge:** Otherwise, the Lead spawns **`code-reviewer`** (reviewing the dependency diff and ADR 017 semantic skill-merge checks) and requests merge in `#merges` as usual.
- **Post-merge sync (Director skill):** After merging an `Upgrade Autobuild to <version>` PR into `base_branch` in a repo-pinned JS repository, the Director checks `./node_modules/.bin/ab --version` in the main checkout and runs the repository's package-manager install (`bun install` / `npm install` / `pnpm install`) if the main checkout's `node_modules` has not yet updated to `<version>`.

### 4. On-Disk Version Probe, Durable Restart Signal, and In-Place Re-Exec

#### On-disk binary probe
- At `ab up` startup, the runtime captures its `running_version` (`CARGO_PKG_VERSION`), its resolved launch target (before any upgrade unlinks/replaces the binary on disk), and a probe command (`<resolved_exe> --version`, or via `ab.js` when launched from npm).
- Off the supervisor tick thread (2s timeout, non-blocking), `ab up` probes the on-disk binary's `--version` periodically (every 30s) and immediately after build finalizations or upgrade ticket completions.
- When `on_disk_version > running_version`, the supervisor records `supervisor_runtime` (`running_version`, `on_disk_version`, `holder`, `checked_at`) in `board_settings` (ownership-guarded). Because `BoardChangeSnapshot.settings_digest` covers `board_settings`, `ab status`, standalone `ab ui`, and Director prompts / health checks all observe `restart_ready` automatically.

#### Durable restart signal (`ab restart`)
- `ab restart [--now] [--cancel] [--reason <text>] [--json]` — authority: **`director` or `user` only**.
- Writes `restart_request` to `board_settings` stamped with the active `supervisor` lease holder (`incarnation`), `mode` (`when_idle` default, or `now`), `requested_by`, `reason`, and `requested_at`. Refuses when no supervisor lease is active (unless `--cancel`).
- An agent never signals or kills `ab up` directly; the supervisor drives teardown cleanly:
  - **`mode = "when_idle"` (Director automatic restart):**
    1. Supervisor enters **draining-for-restart**: stops launching new wakes, specialist jobs, and health checks.
    2. Waits until `running_turns == 0` (so the Director's own turn that called `ab restart` finishes cleanly) **and**, when the foreground TUI is attached, the TUI reports no unsent composer draft (no non-empty draft text, no pending image attachments, and no active modal/drag/paste). If a draft is present, the top bar shows `↻ Restart pending` and defers until the user sends/clears the draft or clicks `↻ Restart`.
    3. Once clear, clears `restart_request`, exits the TUI cleanly (restoring terminal state and popping Kitty keyboard flag 1), stops background threads, releases the `supervisor` lease, and re-execs.
  - **`mode = "now"` (user clicking `↻ Restart` or `ab restart --now`):**
    1. Supersedes any pending `when_idle` request and enters the exact same bounded graceful shutdown drain as `q` / `Ctrl-C` (interrupted turns finalize as `interrupted: shutdown` and auto-resume on startup per [ADR 010](010-interrupted-turn-resume.md)).
    2. Clears `restart_request`, releases the `supervisor` lease, and re-execs immediately.

- **Amendment (2026-12-11, #1613):** a clean `ab up` exit deletes its own `supervisor_runtime` / `restart_request` together with the `supervisor` lease, and out-of-process readers (`ab status`, `ab restart`, Mission Control) hide rows whose lease holder is gone or replaced, by the startup takeover rule (board.md §2).

#### In-place re-exec without an external shim daemon
- **Direct native binary** (standalone tarball, Homebrew, `cargo binstall`, PATH binary): `ab up` resolves its executable path from `argv[0]` at startup (via `PATH` lookup if bare, else absolutized — never post-unlink `/proc/self/exe`, which appends ` (deleted)` on Linux after atomic replacement). After full drain and lease release, `ab up` calls Unix `exec()` (`CommandExt::exec`) in-place with the original `argv` and `cwd` — same PID, same TTY, zero wrapper process.
- **npm wrapper (`npm/autobuild/bin/ab.js`):** `ab.js` sets `AB_NPM_WRAPPER=1` in the child environment and intercepts exit code **`75`** (`AB_EXIT_RESTART`). When `ab up` requests a restart under `AB_NPM_WRAPPER=1`, it exits `75`; `ab.js` re-resolves `@defrex/autobuild-<platform>/bin/ab` fresh from disk (supporting `pnpm`/`bun` content-addressed paths and updated `optionalDependencies`) and respawns `ab` with identical `argv` and inherited stdio, with zero process stacking. (If launched by an older `ab.js` lacking `AB_NPM_WRAPPER=1`, `ab up` falls back to direct `exec()` on its captured launch path, or prints a clear manual restart hint if unavailable.)
- **Loop guard:** Re-exec passes `AB_RESTART_COUNT` (incremented on each restart; reset after the new supervisor runs healthily for `30s`). If `exec()` fails or `AB_RESTART_COUNT >= 3` within `30s`, `ab up` stops, prints a clear diagnostic to `stderr`, and exits non-zero rather than spinning.

#### Director auto-restart heuristics (`skills/director/SKILL.md`)
- Kept in the Director skill rather than hard-coded in core:
  - When `restart_ready` appears in the Director's prompt or health check (and right after landing an upgrade build):
    - If no other non-terminal builds have active running turns, call `ab restart --reason "upgraded to <version>"` (default `when_idle`).
    - If other builds are actively running turns, do not interrupt them; wait for a quiet window on the next merge/abort or health check. If builds stay continuously busy, optionally hold new promotions briefly to drain a quiet window, or note in Briefing `FYI` that `↻ Restart` is available in the top bar whenever the user wants to restart immediately.

## Alternatives Rejected

- **Manual copy-command / user-driven upgrade modal:** Forces the user out of Mission Control into a shell to remember their package manager and then manually restart. Agents already run in the repository and can handle repo-pinned and global installs natively.
- **Separate long-lived supervisor shim daemon:** Adds another process lifecycle, signal-forwarding layer, and orphan-process surface. In-place Unix `exec()` for native binaries plus exit-code `75` re-resolution inside the existing `ab.js` launcher achieves seamless restart with zero extra daemons.
- **Hidden-agent `ab upgrade` CLI (1.x):** Invisible on the Board, bypasses the Director's merge authority and PR/CI workflow, and duplicates agent-orchestration plumbing.
- **Skip / dismiss-forever state on the update badge:** Adds persistent state and hides real drift; closing the modal with `Cancel` while keeping the compact top-bar badge is simpler and keeps upgrade state obvious.

## Consequences

- Running dashboards surface new Autobuild releases within one check interval with zero UI blocking and zero manual shell commands.
- Upgrades appear as first-class, fast-tracked builds in **Builds**, using visible agents (`coder`, `reconciler`, `code-reviewer`) and respecting forge PR and merge gates.
- After an upgrade lands, the Director can restart `ab up` automatically during a quiet window without losing unsent TUI drafts or interrupting active specialists, while the user can always click `↻ Restart` immediately.
- `ab` gains a small HTTP client dependency (`ureq` + `rustls`, already present in `Cargo.lock`) behind the opt-outable update checker.
- ADR 017's startup skill-drift detection remains intact as a safety net whenever someone upgrades `ab` manually outside Mission Control.

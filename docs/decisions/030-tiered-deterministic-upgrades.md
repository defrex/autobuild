# ADR 030: Tiered Deterministic Upgrades (Fast Path Before Agent Builds)

- **Status:** Decided
- **Date:** 2026-12-29
- **Hat:** Product
- **Amends:** [ADR 015](015-forge-adapters.md), [ADR 017](017-skill-upgrades.md), [ADR 021](021-update-alerts-and-restart.md), [ADR 023](023-personal-by-default.md)

## Context

[ADR 017](017-skill-upgrades.md) (skill upgrades) and [ADR 021](021-update-alerts-and-restart.md) (update alerts, agent-led upgrades, and self-restart) deliberately avoided 1.x's hidden-LLM `ab upgrade` by routing upgrades through visible Board builds. In practice, unconditionally taking the agent-build road causes unnecessary worktree, ticket, PR, and LLM turn overhead on the common cases:

1. **Mission Control `[Upgrade]`** always creates an `Upgrade Autobuild to <version>` ticket and launches a Build Lead + `coder` + `code-reviewer`, even for a global binary upgrade in a personal layout or a release with zero skill changes (where the build ends in a zero-diff abort).
2. **`ab up` startup skill-drift detection** always wakes the Director in shared layouts to open a ticket and full build for any baseline diff, even when the repository never customized the changed skills — or only added repository policy inside `## Repository Customizations` that merges cleanly. In personal layouts, it forces the user to run `ab skills upgrade` manually even for pure `adopted` updates.

Agent-led upgrades are only needed when an upstream skill change overlaps with user-customized upstream prose, produces a conflict/block, or causes verification/CI to fail. Everything below that threshold is deterministic and should run without tickets, builds, or LLM turns — while still preserving 2.0's core rule of **zero hidden LLMs**.

## Decision

Split upgrades into two deterministic phases shared by both Mission Control **`[Upgrade]`** and a restored, purely deterministic **`ab upgrade`** CLI, escalating to a visible Board build **only** when deterministic classification finds real customization overlap or a verify/CI/merge failure.

### 1. Phase 1 — Deterministic Binary Upgrade (`ab upgrade` & install detection)

`ab upgrade [--version <ver>] [--dry-run] [--no-restart] [--json]` is restored as a 2.0 command (removing `upgrade` from `REMOVED_1X_COMMANDS`). It never invokes an LLM.

Install detection inspects `LaunchContext` (`src/restart/mod.rs`) and `repo_root` / `package.json`, classifying into one of five modes without ever guessing or silently switching install methods:

| Mode | Detection | Deterministic action |
|---|---|---|
| **Repo-pinned npm/bun/pnpm/yarn** | `LaunchContext.npm.anchor` is inside `repo_root` (canonical prefix match), or `exe` is under `<repo_root>/node_modules/` and `package.json` declares `@defrex/autobuild` | Create a temporary worktree off `base_branch` (`ab/upgrade-<ver>`), run `<pm> add [-D] @defrex/autobuild@<ver>` (preserving dependency section; lockfile chooses `bun` / `pnpm` / `yarn` / `npm`), confirm `<worktree>/node_modules/.bin/ab --version` matches `<ver>`, then immediately run Phase 2 with `<new-ab>` so binary and skills land in one commit/PR |
| **Global npm/bun/pnpm** | `LaunchContext.npm.anchor` is outside `repo_root` | Run `<pm> add -g @defrex/autobuild@<ver>` (`bun` / `pnpm`) or `npm install -g @defrex/autobuild@<ver>` directly, verify via `probe_command`, zero repo diff |
| **Homebrew** | `exe` (or resolved symlink target) lives under a Homebrew prefix and `brew list --formula autobuild` succeeds | For stable releases, run `brew upgrade autobuild` and verify probe matches `<ver>`; for prereleases or when the formula lags `<ver>`, return `manual_required` with exact manual guidance rather than switching install methods |
| **Standalone GitHub Release binary** | `npm` is `None`, `exe` is a writable regular file in a writable parent directory, and NOT inside a Cargo `target/` tree, Homebrew prefix, read-only/system package path (`/usr/bin`, `/bin`, `/nix/store`), or `~/.cargo/bin` without companion binaries | Download `autobuild-v<ver>-<target>.tar.gz` and `SHA256SUMS.txt` from GitHub Releases, verify SHA-256 (fail closed on mismatch/missing entry), extract `ab` and its companion binaries (`ab-tickets-github`, `ab-tickets-linear`, `ab-forge-github`) into a temp dir in `exe`'s parent directory, verify extracted `ab --version == <ver>`, and atomically rename (`0755`) each binary into place |
| **Manual / unsupported** | Dev builds (`target/debug/ab`, `target/release/ab`), `cargo install` without companions, read-only paths, distro packages, unrecognized launchers | Mutate nothing; return structured `manual_required` naming the detected binary path and exact manual command |

- **Cross-repo serialization:** Global, Homebrew, and standalone binary upgrades hold an exclusive `flock` at `$XDG_CACHE_HOME/autobuild/binary-upgrade.lock` (fallback `$HOME/.cache/autobuild/binary-upgrade.lock`) so concurrent `ab up` instances never race a shared binary.
- **Target version:** `--version <ver>` pins a specific SemVer; omitted uses the track-aware update checker (`select_update`). Already at or newer than target returns `already_current` (exit 0).
- **Restart handoff:** After a global/Homebrew/standalone upgrade succeeds under a running `ab up` supervisor (and `--no-restart` is not set), the supervisor probes the new binary immediately and requests `when_idle` restart when quiet (or surfaces `↻ Restart <ver>` if builds are active or an unsent draft exists, per ADR 021 §4).

### 2. Phase 2 — Dry-Run Skill Classification (`ab skills upgrade --plan`)

`ab skills upgrade --plan [--json]` (mutually exclusive with `--check` and `--ticket-body`) runs Phases A and B (refusal checks, evidence load, and temp-dir `git merge-file` simulation) without writing a single byte to skills, `.claude/skills/`, artifacts, or the evidence store.

#### Pragmatic `customization_only` rule for clean 3-way merges
When a file's simulated outcome is `merged`, `ab skills upgrade --plan` checks whether every local customization is confined strictly to the `## Repository Customizations` slot:
- `customization_only = true` iff both `base` (pristine) and `local` (live) contain a `## Repository Customizations` heading line (matching after trimming trailing whitespace/CR) **and** all bytes strictly before that heading in `local` are byte-identical to `base` before its heading (and the heading line itself matches modulo trailing whitespace/CR).
- Reference files (`references/*.md`, which have no customization slot) and any file where local edits touched upstream prose above the heading (or removed/altered the heading) have `customization_only = false`.

#### Tier classification
Every planned run yields one deterministic tier:

| Tier | Name | Condition |
|---|---|---|
| **0** | `none` | Every distributed file is `current` |
| **1** | `mechanical` | Not Tier 0, and every non-`current` file is `adopted`, `installed`, `removed`, or `merged` with `customization_only == true` (zero `conflicted`, `blocked`, `released`, or upstream-edited `merged` files). Also reports `auto_merged_skills` (skills with `customization_only` clean merges) |
| **2** | `agent` | Any file is `conflicted`, `blocked`, `released`, or `merged` with `customization_only == false` |

`--plan` exits `0` for all three tiers; it exits non-zero only on a refused run (shared-parent symlink fault or corrupt/unreadable evidence store).

### 3. Tiered Execution Matrix (Layout × Forge × Tier)

Phase 2 runs in two entry points:
1. **`ab up` startup** (replacing the unconditional notice in `notify_skill_upgrade_if_pending` right after a global/manual upgrade or restart), and
2. **Repo-pinned `ab upgrade` / Mission Control `[Upgrade]`** (inside the temporary worktree, invoking `<worktree>/node_modules/.bin/ab skills upgrade --plan --json`).

#### Personal layout (`.autobuild/skills/`)
- **Tier 0 (`none`):** Clear stale personal notice rows. A global upgrade is **done on restart** (0 tickets, 0 builds, 0 PRs, 0 LLM turns).
- **Tier 1 (`mechanical`):** `ab up` auto-applies `ab skills upgrade` and `ab skills upgrade --check` directly on `.autobuild/skills/`. If user-level non-role skills (`$HOME/.agents/skills/ab-guide` or `ab-tickets`) are already installed via `ab skills install --user`, `ab up` also refreshes unmodified files in place (`external_skills::user::install(..., force=false)` — never installs uninvited and never overwrites user edits). Posts one quiet `#general` notice (mentions and Director wake suppressed), naming any `auto_merged_skills`.
- **Tier 2 (`agent`):** Auto-applies all non-conflicting files (leaving conflicted files untouched with evidence under `.autobuild/skills-upgrade/personal/`), refreshes unmodified user-level non-role skills if installed, and posts the `#general` local notice naming the conflicted or upstream-edited files and `ab skills upgrade` / `--check`. Still zero repo tickets, builds, commits, or PRs.

#### Shared layout (`.agents/skills/`), `forge = "local"`
- **Tier 0 (`none`):**
  - Skills-only (`ab up` startup): clear stale notice rows, done.
  - Repo-pinned: commit `package.json` + lockfile only in the worktree and land via the Tier 1 local path below.
- **Tier 1 (`mechanical`):** In a temporary worktree on `ab/upgrade-<ver>` (repo-pinned) or `ab/upgrade-skills-<ver>` (skills-only), run `<new-ab> skills upgrade` + `<new-ab> skills upgrade --check` (bundled with the `package.json` + lockfile update if repo-pinned), commit cleanly, and fast-forward land onto `base_branch` using the existing [ADR 014](014-merge-guard-managed-artifacts.md) cleanliness guard when the main checkout is clean and fast-forwardable.
  - If the main checkout is dirty or diverged, leave the committed branch intact and post a `#general` / `#intake` notice instead of clobbering local work.
  - If `auto_merged_skills` is non-empty, post a concise notice so the Director can record a brief Briefing `FYI` listing the auto-merged skills.
- **Tier 2 (`agent`):** File or wake the Director for `Upgrade Autobuild to <ver>` (repo-pinned) or `Upgrade Autobuild skills to <ver>` (skills-only) and run the existing fast-track ADR 017 / ADR 021 build (`reconciler` + `code-reviewer` + `<new-ab> verify`).

#### Shared layout (`.agents/skills/`), `forge = "github"` (or adapter with `capabilities.create_pr`)
- **Tier 0 (repo-pinned) & Tier 1 (`mechanical`):** Apply the deterministic commit in a temporary worktree (`ab/upgrade-<ver>` or `ab/upgrade-skills-<ver>`), run `<new-ab> skills upgrade --check`, push the branch, and open/update a **ticketless mechanical PR** via forge adapter RPC `pr.create` — zero tracker issue, zero `builds` row, zero LLM turns.
  - **Forge protocol extension:** `ab-forge-protocol` adds optional `capabilities.create_pr: bool` (`#[serde(default)]`, preserving full backward compatibility with existing custom adapters) and `pr.create` (`{ head, base, title, body, draft? } -> { number, url, head_sha, state, existing }`, idempotent for an existing open PR matching `head -> base`). `ab-forge-github` implements `pr.create` over `crates/ab-github`. Custom forge adapters without `capabilities.create_pr` fall back cleanly to the Tier 2 `#intake` notice.
  - **Durable tracking & landing:** `ab up` persists the open mechanical PR in Board state (`mechanical_upgrade_prs`, scoped by branch/fingerprint, supervisor-lease fenced) and polls it via `pr.get` on the forge poll interval:
    - Under `merge_policy = "director"`: if `[forge.github].auto_merge = true`, requests `pr.merge(auto: true)` immediately; otherwise, once CI is green (or no checks exist), there are no human `changes_requested` reviews, and no sibling builds are `ready_to_merge`, `ab up` merges it via `pr.merge` at exact `head_sha`. Zero LLM turns.
    - Under `merge_policy = "human"`: never merges automatically; posts the PR URL so the Director surfaces it in the Briefing (`NEEDS YOUR INPUT`), and finalizes quietly once merged on the forge.
    - If `auto_merged_skills` is non-empty, notifies `#general` / Director to add a brief `FYI` naming the auto-merged skills.
    - After a repo-pinned mechanical PR lands and the main checkout's `package.json` reaches `<ver>`, runs the package-manager install sync (`bun`/`npm`/`pnpm`/`yarn install`) and triggers an immediate on-disk version probe for restart.
  - **Escalation on failure:** If CI fails, a human posts `changes_requested`, or `pr.merge` fails with conflict/not-mergeable, `ab up` marks the mechanical PR escalated and posts once to `#intake` (waking the Director) to open a Tier 2 agent build referencing the existing branch/PR.
- **Tier 2 (`agent`):** Same as local — file/wake the Director for the existing fast-track agent build.

### 4. Mission Control `[Upgrade]` & Top-Bar Badge

Pressing **`[Upgrade]`** in the Update modal runs the deterministic upgrade worker off the UI thread instead of unconditionally filing an `Upgrade Autobuild to <ver>` ticket:

- **Global / Homebrew / Standalone:** Upgrades on disk, triggers an immediate version probe, and transitions the badge directly to `↻ Restart <ver>` (or requests `when_idle` restart if supervised and quiet).
- **Repo-pinned / Shared Tier 1 on forge:** Opens the ticketless mechanical PR and surfaces it in the top-bar badge (`↑ PR #<n>` / status) until merged, with zero tracker noise.
- **Tier 2 (customization overlap):** Files the existing `Upgrade Autobuild to <ver>` ticket (keeping `.autobuild/locks/upgrade-ticket.lock` deduplication from ADR 021).
- **Manual / unsupported:** Displays the detected binary path and exact manual command cleanly in Mission Control — never files a doomed upgrade ticket.

### 5. Deduplication & Fencing

Startup Tier 1/2 handling reuses `skill_upgrade_notices` (keyed by embedded defaults fingerprint / `personal:<fingerprint>`) and `supervisor_guard_tx` fencing so restarts never re-attempt an already-applied, already-opened, or escalated upgrade for the same embedded defaults, while a newer embedded distribution fingerprint triggers cleanly again.

## Alternatives Rejected

- **Strict Tier 1 (Option A — any `merged` file goes to Tier 2):** Repositories commonly add a few repository-policy bullets inside `## Repository Customizations` on `ab-director` or `ab-tickets`. Under Option A, every upstream change to those skills would still fall back to the slow agent-build road even when `git merge-file` merged cleanly with zero edits to upstream prose. Option B keeps the fast path working for customized repos while still catching upstream-prose edits in Tier 2 and surfacing auto-merged skills via `FYI`.
- **Opening a tracker ticket for Shared Tier 1 mechanical PRs:** Adds tracker issue churn and requires Director/Lead turns to close/manage a purely mechanical diff. A ticketless PR keeps Git history and GitHub CI/branch-protection auditability with zero issue tracker noise and zero LLM turns.
- **Switching install methods automatically when binary upgrade fails (e.g., downloading a tarball over a Homebrew or `cargo` install):** Leaves conflicting binaries across prefixes and breaks future package-manager updates. Returning `manual_required` with exact instructions is safer and more predictable.

## Consequences

- **Global + personal / unmodified upgrades become instant:** Zero tickets, zero builds, zero PRs, zero LLM turns; restart completes the upgrade.
- **Shared repos with standard `## Repository Customizations` get one-PR, zero-LLM upgrades:** Deterministic worktree apply + `--check` + mechanical PR + CI-gated merge (or local fast-forward under `forge = "local"`).
- **Agent builds stay reserved for genuine conflicts and semantic overlap:** `reconciler` and `code-reviewer` only spin up when upstream edits collide with user edits outside `## Repository Customizations`, a file is `released`/`blocked`, or CI fails.
- **`ab upgrade` returns as a clean, deterministic 2.0 CLI:** Still honors 2.0's zero-hidden-LLM rule.
- **`ab-forge-protocol` gains optional `pr.create`:** Backward-compatible (`#[serde(default)]`); adapters without it degrade gracefully to the existing `#intake` build flow.

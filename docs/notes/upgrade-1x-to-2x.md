# Notes: Upgrading Repositories from Autobuild 1.x to 2.0

Living field notes collected from real repository migrations (starting with Wren). The goal is to accumulate concrete config mappings, edge cases, and ergonomics gaps here so we can later ship a built-in Autobuild 2.0 **upgrade skill** that reliably guides agents through converting any 1.x repository.

> **Status:** `[OPEN]` Living notes — append findings from each upgraded repo before distilling into a shipped skill.

---

## 1. Config Mapping (`autobuild.toml`)

Autobuild 2.0 parses `autobuild.toml` with `#[serde(default)]` so unknown keys remain non-fatal, and emits actionable unknown-key warnings with targeted 1.x → 2.0 migration hints on key CLI commands (human mode) and supervisor startup/hot-reload. Stale 1.x config should still be replaced cleanly rather than patched piecemeal.

| Autobuild 1.x | Autobuild 2.0 | Notes / Caveats |
|---|---|---|
| `baseBranch = "main"` | `base_branch = "main"` | `camelCase` → `snake_case`. |
| `capacity = 5` | `[runtime]` `max_concurrent_turns = 5` | 1.x capped concurrent builds/jobs; 2.0 caps concurrent IC (specialist) turns across all builds; Director/Lead turns are uncapped (ADR 016). |
| `[commands]` `setup = "..."` | `[commands]` `setup = "..."` | Identical — executed automatically on `ab build start` inside the new worktree. |
| `[commands]` `lint`, `type-check`, `unit`, `integration`, ... + `[verify]` `steps = [[...], ...]` + `[verify.<name>]` (`kind = "check"`) | `[verify]` `commands = ["...", "..."]` | 2.0 runs a flat sequential command list. No named `[commands].*` indirection, no parallel groups, and no built-in `paths = [...]` globs yet. |
| `[verify.<name>]` `paths = [...]` | Repo-local path-guarded wrapper script in `[verify].commands` | Until 2.0 adds native path filters, monorepos with slow secondary stacks (e.g. Rust/Tauri beside JS) should wrap those checks in a script checking `git diff` against `AB_TARGET_BRANCH` / `base_branch`. |
| `[verify.acceptance]` (`kind = "agent"`, `skill = "..."`) | First-class **`tester`** role (`ab-tester`) + repo acceptance skill | Acceptance testing is no longer a verify hook; the Build Lead spawns `tester` after code review. Migrate custom verifier skills off 1.x CLI commands (`ab context`, `$AB_CONTEXT_DIR`, `ab verdict`, `ab artifact put`, `ab observe`, `ab escalate`) onto 2.0 (`ab build show "$AB_BUILD"`, `ab msg read/post "build-$AB_BUILD"`, `ab ticket create --status triage`, `.ab/` scratch). |
| `[roles.default]` `runtime = "antigravity"`, `model = "..."` | `[roles.default]` `runner = "agy"`, `model = "..."` + `[director]` `mode = "reactive"`, `runner = "agy"`, `model = "..."` | `runtime` → `runner`; `"antigravity"` → `"agy"`. Configure `[director]` explicitly too (its default runner is `"claude"`, independent of `[roles.default]`). |
| `[roles.plan-review]`, `[roles.code-review]` | `[roles.plan-reviewer]`, `[roles.code-reviewer]` | Role names use `-reviewer` in 2.0. |
| `[roles.*]` `alternates = [...]` | *(Replaced)* | Drop. Director swaps runners on the fly with `ab runner override`; configure `[director.fallback]` for Director itself (ADR 009). |
| `[policy]` (`stallRounds`, `maxVerifyAttempts`, `maxReconcileAttempts`, `maxReviewRounds`, `harvestThreshold`) | `[runtime]` `default_turns_budget = 75` (hard backstop) + `review_turns_interval = 25` (soft Director review) + Lead SOP judgment | Replaced by per-build turn budgets and agent-led Lead judgment (no harvest daemon in 2.0). |
| `[[merge]]` (`from = "leaf" mode = "auto"`, `from = "node" mode = "consent"`) | Director SOP policy (and `AGENTS.md`) | Merge authority belongs to the Director. Document repo-specific consent rules (e.g., ask user via Briefing `NEEDS YOUR INPUT` before merging integration branches) where skill upgrades keep them, e.g. under the skill's `## Repository Customizations` section, which `ab skills upgrade` preserves (see §3). |
| `[tickets]` (`source = "file"`, `createLabels`, `readyLabels`, `createAssignee`, `readyAssignee`, `readyState` / `claimedState` / `doneState`) | `[tickets]` (`source = "local"` default, `create_labels`, `ready_labels`, `create_assignee`, `ready_assignee`, `intake_wake`, `poll_interval_seconds`, `[tickets.github]`) | 2.0 stores local tickets in `.autobuild/board.db` via `ab ticket ...` rather than markdown files in `.autobuild/tickets/`. `source = "file"` is **rejected by config validation** — remove `source = "file"` (or set `source = "local"`). Rename 1.x `camelCase` keys (`createLabels` → `create_labels`, `readyLabels` → `ready_labels`, `createAssignee` → `create_assignee`, `readyAssignee` → `ready_assignee`); replace `readyState`/`claimedState`/`doneState` with canonical 2.0 statuses (`triage`, `icebox`, `ready`, `in_progress`, `done`, `closed`) or `[tickets.github].state_labels`. |
| `[finalize]` `steps = []` | *(Dropped)* | No separate finalize phase in 2.0. |
| `forge = "github"` | `[forge]` `provider = "github"`, `merge_policy = "director"` (or `"human"`) + optional `[forge.github]` (`repo`, `merge_method`, `auto_merge`, `delete_branch_on_merge`, `ignore_bot_comments`) | 1.x's top-level scalar becomes a table. A leftover scalar `forge = "…"` fails config parsing with a pointer to this table. Agents push `ab/<slug>`, open the PR with `gh pr create`, and record it with `ab build update --pr <url>`; `ab up` watches the PR via the `ab-forge-github` adapter (`docs/design/forge.md`). |
| `forge = "local-git"` | *(Omit `[forge]`)* | `provider = "local"` is the default: builds land locally with `ab merge approve`. |
| `[pr]` (`imageHost`, …) | *(Dropped)* | Core no longer renders PR bodies; agents write them with `gh pr create`. Put any PR-body conventions in your repo SOP (`AGENTS.md`). |

### GitHub Issues tickets (`[tickets]` with a GitHub tracker)

| Autobuild 1.x | Autobuild 2.0 | Notes / Caveats |
|---|---|---|
| GitHub issue source | `[tickets]` `source = "github"` + `[tickets.github]` `repo = "owner/name"` (optional; defaults to the `origin` remote) | Runs the bundled `ab-tickets-github` adapter; `ab ticket validate` checks credentials, repository access and labels. |
| `readyState` / `claimedState` / `doneState` labels | `[tickets.github]` `state_labels = { icebox = "...", ready = "...", in_progress = "..." }` | Values are suffixes resolved to `autobuild:<value>` (defaults `autobuild:icebox` / `autobuild:ready` / `autobuild:in-progress`); `done` / `closed` come from the closed issue's state reason, not a label. Relabel existing 1.x state labels or point `state_labels` at them ([`tickets.md`](../design/tickets.md) §2). |
| `createLabels` | `create_labels` | Applied to every `ab ticket create`. |
| `readyLabels` | `ready_labels` | Extra labels a ticket must carry to count as `ready`. |
| `readyAssignee` | `ready_assignee` | A literal GitHub login, or `"me"` for the authenticated user (resolved when the adapter starts; a credential without a user, e.g. a GitHub App token, needs a literal login). |
| `createAssignee` | `create_assignee` | |
| *(polling interval)* | `poll_interval_seconds` (default `30`, must be `>= 5`) | Under `ab up`, the adapter's watch polls with conditional (ETag) requests, so idle polls cost no rate-limit points. Validators live in the watch process's memory only: each restart starts with one full poll. |

---

## 2. Step-by-Step Upgrade Checklist (Observed Pattern)

1. **Upgrade package:** `bun add -D @defrex/autobuild@<2.0-version>` (or `npm i -D ...`) and verify `./node_modules/.bin/ab --version`.
2. **Audit repo coupling before editing `autobuild.toml`:**
   - Search the repo for imports/reads of `autobuild.toml` (tests or scripts may assert 1.x TOML structure!).
   - Search for 1.x CLI invocations (`ab context`, `ab verdict`, `ab artifact put`, `ab observe`, `ab escalate`, `ab-operate`, `verify:acceptance`).
   - Check E2E/test harnesses for `AB_BUILD` and `.ab/` assumptions (both work in 2.0 out of the box!).
3. **Rewrite `autobuild.toml`** cleanly using the 2.0 schema.
4. **Swap 1.x skills for 2.0 skills:**
   - Run `./node_modules/.bin/ab init` (creates `.autobuild/board.db`, installs the 8 Autobuild 2.0 skills in `.agents/skills/ab-*` without touching existing 1.x `.autobuild/` files, automatically syncs relative `.claude/skills/ab-*` symlinks whenever `.claude` exists or any role uses `runner = "claude"`, records the pristine baseline for the skills it writes under `.agents/skills/.ab-pristine/ab-<role>/` (ADR 017), and emits a non-fatal warning listing any leftover 1.x `ab-*` skills or 1.x entries under `.agents/skills/.ab-pristine/` (entries that are not 2.0 roles, such as `ab-plan`) without deleting them).
   - Compare each warned 1.x `ab-*` skill with its baseline in `.agents/skills/.ab-pristine/` to see whether it had local customizations, then manually remove the leftover 1.x `ab-*` skills and their 1.x `.ab-pristine/ab-*` entries. Keep the 2.0 `.ab-pristine/ab-<role>/` baselines: `ab skills upgrade` needs them.
   - Migrate custom acceptance skills and update `AGENTS.md`.
5. **Migrate local file tickets (if using `source = "file"`):**
   - First remove `source = "file"` (or switch to `source = "local"`) in `autobuild.toml` — config validation rejects `source = "file"` before `ab ticket create` can run.
   - Inspect `.autobuild/tickets/triage/*.md` (and `ready/*.md` if any).
   - **Gotcha:** In 1.x's file tracker, rejected proposals stay inside `triage/` with `"rejected"` in their TOML `labels` array — map those to `--status closed` instead of `--status triage`!
   - Import via `ab ticket create "<title>" --body "<body>" --status <triage|icebox|ready|closed> [--label <l>...] [--priority <p>] [--assignee <a>...] [--kind <work|node>] [--parent <id>] [--blocked-by <id>...]`, preserving any original IDs in the body footer if helpful. Leave `.autobuild/tickets/` and `.autobuild/autobuild.sqlite` intact as backups until the team is confident on 2.0.
6. **Forge (GitHub PR) repos:** Replace `forge = "github"` with a `[forge]` table (§1). `ab-forge-github` ships in the npm and release-tarball bundles next to `ab` (a `cargo install --git` install does not include it; build it separately or set `[forge] command`). Run `ab init --validate` to confirm the adapter is found and can reach the repo, and authenticate with `gh auth login` or `GITHUB_TOKEN`.
7. **Clean stale `.ab/` scratch:** Remove leftover 1.x harvest/context JSON files in `.ab/`, keeping `.ab/.gitignore`.
8. **Verify end-to-end:**
   - Run `ab status` and `ab ui --dump-frame 120x34` against the live `.autobuild/board.db`.
   - Run all commands in `[verify].commands` to confirm nothing broke.

---

## 3. Product & Ergonomics Gaps Identified

### Quick wins (tracked as tickets)
- **Unknown-key warnings in `autobuild.toml`:** *(Implemented)* Warns on unknown keys and legacy 1.x sections with targeted 1.x → 2.0 migration hints on key CLI entry points and supervisor startup/hot-reload.
- **Inject `AB_TARGET_BRANCH` (and `AB_BUILD_BRANCH`) in `ab verify` & agent turns:** Lets path-guarded verify scripts diff against integration branches cleanly rather than hardcoding `main`.
- **`.claude/skills/ab-*` symlink sync & 1.x skill detection in `ab init` *(shipped)*:** `ab init` now syncs relative `.claude/skills/ab-*` symlinks whenever `.claude` exists or any configured role uses `runner = "claude"`, and emits non-fatal warnings when leftover 1.x `ab-*` skills or 1.x entries under `.ab-pristine/` are detected (the 2.0 baseline `.ab-pristine/ab-<role>/` is not flagged).

### Larger design items (`[OPEN]`)
- **Repo-specific skill customization vs. `ab init --overwrite-skills` *(decided, ADR 017)*:** Editing `.agents/skills/ab-director/SKILL.md` or `ab-tester/SKILL.md` directly puts repo policies at risk of being overwritten on future `ab init --overwrite-skills` upgrades. Decided in [ADR 017](../decisions/017-skill-upgrades.md): pristine baseline + three-way merge, as in 1.x. `ab skills upgrade` merges new defaults into customized skills (put repository policy under `## Repository Customizations`), and `ab skills upgrade --check` validates the result; see [`design/runtime.md`](../design/runtime.md) §4 "Skill Upgrades".
- **Native path-scoped & parallel `[verify]` steps:** Multi-language monorepos benefit from path filters and parallel check groups without hand-rolling wrapper scripts.
- **Runner fallback / `alternates` *(decided, ADR 009)*:** Replaced by Director-driven `ab runner override`s plus a deterministic `[director.fallback]`; tracked in T-29.
- **Built-in 1.x → 2.0 upgrade skill (and optional ticket importer):** Ship a dedicated skill once we have data from 2–3 real repo upgrades.

---

## 4. Repo Migration Log

### Wren (`~/code/wren`) — 2026-12-04 (`1.13.0` → `2.0.0-alpha.1`)
- **Stack:** Bun 1.4.0 monorepo (Next.js web app + Playwright E2E harness + Rust/Tauri/QML desktop app).
- **Package install:** `bun add -D @defrex/autobuild@2.0.0-alpha.1` resolved `@defrex/autobuild-linux-x64` in 528ms with zero lockfile or script issues.
- **Surprises caught:**
  - `apps/desktop/scripts/tests/verifier-paths.test.ts` directly imported `autobuild.toml` to assert `config.verify.desktop.paths` — replaced with a path-guarded wrapper (`apps/desktop/scripts/verify-if-changed.ts`) plus updated test asserting both the wrapper wiring and globs.
  - 4 of 84 `.autobuild/tickets/triage/*.md` files had `"rejected"` in `labels` — imported as `--status closed`, remaining 80 as `--status triage`.
  - Cold `desktop:check && desktop:test` takes ~36s even warm (and much longer cold in fresh worktrees), confirming path-guarded verification is essential for multi-language monorepos.
  - Wren's Playwright E2E harness (`apps/web/e2e/state.ts` reading `AB_BUILD` and writing `.ab/`) worked with zero changes.
  - All 14 1.x skills were pristine (100% identical to `.ab-pristine/`); custom repo rules lived in `verify-acceptance/SKILL.md` (202 lines) and `AGENTS.md`.

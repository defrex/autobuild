# Notes: Upgrading Repositories from Autobuild 1.x to 2.0

Living field notes collected from real repository migrations (Wren, Flint). The goal is to accumulate concrete config mappings, edge cases, and ergonomics gaps here so we can later ship a built-in Autobuild 2.0 **upgrade skill** that reliably guides agents through converting any 1.x repository.

> **Status:** `[OPEN]` Living notes — append findings from each upgraded repo. The first distillation shipped (#1563) as the product `ab-guide` skill: `skills/guide/references/migrate-1x.md` (checklist, config mapping, skills, tickets, CLI deltas) and `skills/guide/references/cookbook.md` (2.0 patterns for 1.x features). Fold new findings into those files, keeping them repo-agnostic.

---

## 1. Config Mapping (`autobuild.toml`)

Autobuild 2.0 parses `autobuild.toml` with `#[serde(default)]` so unknown keys remain non-fatal, and emits actionable unknown-key warnings with targeted 1.x → 2.0 migration hints on key CLI commands (human mode) and supervisor startup/hot-reload. Stale 1.x config should still be replaced cleanly rather than patched piecemeal.

| Autobuild 1.x | Autobuild 2.0 | Notes / Caveats |
|---|---|---|
| `baseBranch = "main"` | `base_branch = "main"` | `camelCase` → `snake_case`. |
| `capacity = 5` | `[runtime]` `max_concurrent_turns = 5` | 1.x capped concurrent builds/jobs; 2.0 caps concurrent IC (specialist) turns across all builds; Director/Lead turns are uncapped (ADR 016). When migrating from cloud sandboxes to local execution, dial down cloud capacities (e.g., `8` → `4`). |
| `[workspace]` (`provider = "vercel-sandbox"`, `provisioning`, `runtimeProvisioning`, `environmentVariables`, …), `[accounts.*]`, `[store]` (`url = "..."`), `[roles.*].account` | *(Dropped in local 2.0)* | Local 2.0 invokes installed CLI tools (`claude`, `codex`, `agy`, `gh`) directly with local `.env`/shell credentials; hosted sandbox provisioning and account blocks are unused. |
| `[commands]` `setup = "..."` | `[commands]` `setup = "..."` | Identical — executed automatically on `ab build start` inside the new worktree (not for Director turns, so hosted-1.x operator-sandbox guards like checking `CONVEX_DEV_DEPLOY_KEY` before running worktree setup can be simplified). |
| `[[generated]]` (`paths = [...]`, `command = "..."`) | `ab-reconciler` (and `ab-coder`) `## Repository Customizations` | No declarative `[[generated]]` table in 2.0. Move regeneration instructions (e.g. `bun run backend codegen --typecheck disable` for `packages/backend/convex/_generated/**`) into `ab-reconciler`'s `## Repository Customizations` section so agents regenerate cleanly on rebase/reconcile conflicts. |
| `[commands]` `lint`, `type-check`, `unit`, `integration`, ... + `[verify]` `steps = [[...], ...]` + `[verify.<name>]` (`kind = "check"`) | `[verify]` `commands = ["...", "..."]` | 2.0 runs a flat sequential command list. No named `[commands].*` indirection, no parallel groups, and no built-in `paths = [...]` globs yet. |
| `[verify.<name>]` `paths = [...]` | Repo-local path-guarded wrapper script in `[verify].commands` | Until 2.0 adds native path filters, monorepos with slow secondary stacks (e.g. Rust/Tauri beside JS) should wrap those checks in a script checking `git diff` against `AB_TARGET_BRANCH` / `base_branch`. |
| `[verify.acceptance]` (`kind = "agent"`, `skill = "..."`) | First-class **`tester`** role (`ab-tester`) + repo acceptance skill | Acceptance testing is no longer a verify hook; the Build Lead spawns `tester` after code review. Migrate custom verifier skills off 1.x CLI commands (`ab context`, `$AB_CONTEXT_DIR`, `ab verdict`, `ab artifact put`, `ab observe`, `ab escalate`) onto 2.0 (`ab build show "$AB_BUILD"`, `ab msg read/post "build-$AB_BUILD"`, `ab ticket create --status triage`, `.ab/` scratch). |
| `[roles.default]` `runtime = "antigravity"`, `model = "..."` | `[roles.default]` `runner = "agy"`, `model = "..."` + `[director]` `mode = "reactive"`, `runner = "agy"`, `model = "..."` | `runtime` → `runner`; `"antigravity"` → `"agy"`. Configure `[director]` explicitly too (its default runner is `"claude"`, independent of `[roles.default]`). |
| `[roles.plan-review]`, `[roles.code-review]` | `[roles.plan-reviewer]`, `[roles.code-reviewer]` | Role names use `-reviewer` in 2.0. |
| `[roles.*]` `alternates = [...]` | *(Replaced)* | Drop. Director swaps runners on the fly with `ab runner override`; configure `[director.fallback]` for Director itself (ADR 009). |
| `[policy]` (`stallRounds`, `maxVerifyAttempts`, `maxReconcileAttempts`, `maxReviewRounds`, `harvestThreshold`) | `[runtime]` `default_turns_budget = 75` (hard backstop) + `review_turns_interval = 25` (soft Director review) + Lead SOP judgment | Replaced by per-build turn budgets and agent-led Lead judgment (no harvest daemon in 2.0). |
| `[[merge]]` (`from = "leaf" mode = "auto"`, `from = "node" mode = "consent"`) | Director SOP policy (and `AGENTS.md`) | Merge authority belongs to the Director. Document repo-specific consent rules (e.g., ask user via Briefing `NEEDS YOUR INPUT` before merging integration branches) where skill upgrades keep them, e.g. under the skill's `## Repository Customizations` section, which `ab skills upgrade` preserves (see §3). |
| `[tickets]` (`source = "file"`, `source = "hosted"`, `teamKey`, `createLabels`, `readyLabels`, `createAssignee`, `readyAssignee`, `readyState` / `createState` / `backlogState` / `claimedState` / `doneState` / `rejectedState`) | `[tickets]` (`source = "local"` default or `source = "github"`, `create_labels`, `ready_labels`, `create_assignee`, `ready_assignee`, `intake_wake`, `poll_interval_seconds`, `[tickets.github]`) | 2.0 stores local tickets in `.autobuild/board.db` via `ab ticket ...` rather than markdown files in `.autobuild/tickets/`, and drops the 1.x hosted store client (`source = "hosted"`). Both `source = "file"` and `source = "hosted"` are **rejected by config validation** — switch to `source = "local"` (or omit) or `source = "github"`. **Hosted repos must export any open tickets they want to keep BEFORE upgrading `@defrex/autobuild`.** Rename 1.x `camelCase` keys (`createLabels` → `create_labels`, `readyLabels` → `ready_labels`, `createAssignee` → `create_assignee`, `readyAssignee` → `ready_assignee`); replace state-name keys with canonical 2.0 statuses (`triage`, `icebox`, `ready`, `in_progress`, `done`, `closed`) or `[tickets.github].state_labels`. |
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

1. **Export hosted 1.x tickets BEFORE upgrading (if using `source = "hosted"`):**
   - Unlike `source = "file"` repos (whose `.autobuild/tickets/*.md` files stay on disk), repos on 1.x's hosted store lose their `ab ticket show` client as soon as `@defrex/autobuild` is upgraded to 2.0. Export any tickets you want to preserve (e.g. `bun ab ticket show <id> --json`) to a scratch file first.
2. **Upgrade package:** `bun add -D @defrex/autobuild@<2.0-version>` (or `npm i -D ...`) and verify `./node_modules/.bin/ab --version`. (Under Bun's isolated linker, platform binaries land in `node_modules/.bun/@defrex+autobuild-<platform>@.../bin/` rather than hoisted; `ab.js` and companion adapter discovery resolve them automatically.)
3. **Audit repo coupling before editing `autobuild.toml`:**
   - Search the repo for imports/reads of `autobuild.toml` (tests or scripts may assert 1.x TOML structure!).
   - Search for 1.x CLI invocations (`ab context`, `ab verdict`, `ab artifact put`, `ab observe`, `ab escalate`, `ab ticket search`, `ab ticket ... --state/--labels`, `ab-operate`, `verify:acceptance`) across **both** `.agents/skills/` **and** `.claude/skills/` (repos may have custom Claude-only skills such as `feedback-triage` outside `.agents/skills/`).
   - Check E2E/test harnesses and scripts for `AB_BUILD` (works in 2.0 out of the box), `AB_CONTEXT_DIR` (gone in 2.0; confirm fallback to `.ab/...`), and hosted-service directories (e.g. `services/autobuild/`).
4. **Rewrite `autobuild.toml`** cleanly using the 2.0 schema.
5. **Swap 1.x skills for 2.0 skills:**
   - Run `./node_modules/.bin/ab init --validate` (creates `.autobuild/board.db`, installs the 8 Autobuild 2.0 skills in `.agents/skills/ab-*` without touching existing 1.x `.autobuild/` files, automatically syncs relative `.claude/skills/ab-*` symlinks whenever `.claude` exists or any role uses `runner = "claude"`, records pristine baselines under `.agents/skills/.ab-pristine/ab-<role>/` (ADR 017), validates configured ticket/forge adapters, and emits a non-fatal warning listing any leftover 1.x `ab-*` skills or 1.x entries under `.agents/skills/.ab-pristine/` without deleting them).
   - Compare each warned 1.x `ab-*` skill with its baseline in `.agents/skills/.ab-pristine/` to identify local customizations (`ab-plan` → `ab-planner`, `ab-plan-review` → `ab-plan-reviewer`, `ab-implement` → `ab-coder`, `ab-code-review` → `ab-code-reviewer`, `ab-operate` → `ab-director`), and place all migrated repository policies strictly under each 2.0 skill's `## Repository Customizations` section so future `ab skills upgrade` merges preserve them cleanly. Also move `[[generated]]` regeneration rules into `ab-reconciler` (and `ab-coder`), `[[merge]]` consent & briefing rules into `ab-director`, and custom `verify-acceptance` instructions into `ab-tester`.
   - Manually remove the leftover 1.x `ab-*` skills, their `.claude/skills/ab-*` symlinks, and their 1.x `.ab-pristine/ab-*` entries (keeping the 8 new 2.0 `.ab-pristine/ab-<role>/` baselines). Run `./node_modules/.bin/ab skills upgrade --check` to verify ADR 017 compliance.
   - Update any custom non-`ab-*` skills (in `.agents/skills/` or `.claude/skills/`) for 2.0 CLI flags (`--status`, `--label`, `ab --json ticket list` object wrapper vs 1.x array, and `gh issue list --search` or `ab ticket list --all` in place of 1.x `ab ticket search`) and update `AGENTS.md` / repo docs.
6. **Migrate tickets:**
   - **Local file tickets (`source = "file"` → `source = "local"`):** First remove `source = "file"` (or switch to `source = "local"`) in `autobuild.toml` — config validation rejects `source = "file"` before `ab ticket create` can run. Inspect `.autobuild/tickets/triage/*.md` (and `ready/*.md` if any). **Gotcha:** In 1.x's file tracker, rejected proposals stay inside `triage/` with `"rejected"` in their TOML `labels` array — map those to `--status closed` instead of `--status triage`! Leave `.autobuild/tickets/` and `.autobuild/autobuild.sqlite` intact as backups until the team is confident on 2.0.
   - **GitHub Issues (`source = "github"`):** Pre-create managed labels (`autobuild:icebox`, `autobuild:ready`, `autobuild:in-progress`, `priority:urgent`, `priority:high`, `priority:low`, `node`) plus any repo labels (`consent`, `horizon`) for tidy GitHub UI colors/descriptions (`ab ticket validate` currently passes even if they don't exist yet).
   - Import via `ab ticket create "<title>" --body "<body>" --status <triage|icebox|ready|closed> [--label <l>...] [--priority <p>] [--assignee <a>...] [--kind <work|node>] [--parent <id>] [--blocked-by <id>...]`, preserving original IDs in the body footer. Note that `--body` is an inline string (not a file path like 1.x), and after bulk creation on GitHub allow ~1–2 seconds for GitHub's label index to settle before asserting `ab ticket list --status ...` counts.
7. **Forge (GitHub PR) repos:** Replace `forge = "github"` with a `[forge]` table (§1). `ab-forge-github` ships in the npm and release-tarball bundles next to `ab` (a `cargo install --git` install does not include it; build it separately or set `[forge] command`). Run `ab init --validate` to confirm both ticket and forge adapters are found and can reach the repo, and authenticate with `gh auth login` or `GITHUB_TOKEN`.
8. **Clean stale `.ab/` scratch carefully:** Only remove known 1.x scratch files (harvest/context JSONs), keeping `.ab/.gitignore` and **never blindly wiping `.ab/`** — repos may store active non-Autobuild or user-referenced artifacts there (e.g. Flint's `.ab/evals/` model bakeoff reports).
9. **Verify end-to-end:**
   - Run `ab status`, `ab ticket validate`, `ab init --validate` (confirming 0 warnings), `ab skills upgrade --check`, and `ab ui --dump-frame 120x34` against the live `.autobuild/board.db`.
   - Run all commands in `[verify].commands` to confirm nothing broke.

---

## 3. Product & Ergonomics Gaps Identified

### Quick wins (tracked as tickets)
- **Unknown-key warnings in `autobuild.toml`:** *(Implemented; follow-up needed for hosted/generated keys)* Warns on unknown keys and legacy 1.x sections with targeted 1.x → 2.0 migration hints on key CLI entry points and supervisor startup/hot-reload. Still missing targeted hints in `src/config.rs` for `[workspace]`, `[accounts]`, `[store]`, `[[generated]]`, `[pr]`, `roles.*.account`, `tickets.{teamKey,createState,backlogState,rejectedState}`, and `source = "hosted"`.
- **Fix repo-internal path in `forge = "..."` parse error:** `src/config.rs` currently emits `see docs/notes/upgrade-1x-to-2x.md` when encountering 1.x scalar `forge = "github"`, which only exists in the `autobuild` repo itself, not in user repositories. Replace with a public URL or self-contained guidance.
- **`ab ticket create --body-file <path>` (or `--body -`):** 1.x accepted `--body <file>`; 2.0 only accepts inline `--body <BODY>`, which is clunky from shell commands for long markdown specs.
- **`ab ticket validate` / `ab init --validate` missing-label diagnostics:** Currently passes silently when default GitHub labels (`autobuild:icebox`, `autobuild:ready`, `autobuild:in-progress`, `priority:*`, `node`) do not yet exist in the repo. Reporting missing managed labels (or offering `--create-labels`) would make fresh GitHub repo setup smoother.
- **Avoid redundant `/.autobuild/` in `.git/info/exclude`:** `ab init` appends `/.autobuild/` to `.git/info/exclude` even when `.gitignore` already ignores `.autobuild/`.
- **Inject `AB_TARGET_BRANCH` (and `AB_BUILD_BRANCH`) in `ab verify` & agent turns:** Lets path-guarded verify scripts diff against integration branches cleanly rather than hardcoding `main`.
- **`.claude/skills/ab-*` symlink sync & 1.x skill detection in `ab init` *(shipped)*:** `ab init` now syncs relative `.claude/skills/ab-*` symlinks whenever `.claude` exists or any configured role uses `runner = "claude"`, and emits non-fatal warnings when leftover 1.x `ab-*` skills or 1.x entries under `.ab-pristine/` are detected (2.0 baselines under `.ab-pristine/ab-<name>/` are not flagged). Since #1563, `ab-guide` is a distributed 2.0 skill, so a 1.x `ab-guide` is no longer flagged by name; `migrate-1x.md` covers replacing it in both `.agents/skills/` and `.claude/skills/`.

### Larger design items (`[OPEN]`)
- **Repo-specific skill customization vs. `ab init --overwrite-skills` *(decided, ADR 017)*:** Editing `.agents/skills/ab-director/SKILL.md` or `ab-tester/SKILL.md` directly puts repo policies at risk of being overwritten on future `ab init --overwrite-skills` upgrades. Decided in [ADR 017](../decisions/017-skill-upgrades.md): pristine baseline + three-way merge, as in 1.x. `ab skills upgrade` merges new defaults into customized skills (put repository policy under `## Repository Customizations`), and `ab skills upgrade --check` validates the result; see [`design/runtime.md`](../design/runtime.md) §4 "Skill Upgrades". *(Validated end-to-end on Flint with 5 customized 1.x skills + `verify-acceptance` + `[[generated]]` + `[[merge]]`.)*
- **`ab ticket search` (1.x CLI parity):** Custom repo workflows (e.g. Flint's `feedback-triage` skill) rely on `ab ticket search "<terms>" --json` to find duplicates/related tickets. Without it, skills must drop down to tracker-specific commands (`gh issue list --search`) or slow `ab ticket list --all`.
- **GitHub `ab ticket list --all` performance on PR-heavy repos:** GitHub's REST `/repos/{owner}/{repo}/issues?state=all` paginates all historical closed PRs alongside issues before client-side filtering (~6–8s on `defrex/flint` with ~545 closed PRs and only 4 issues; label-filtered queries like `--status icebox` stay fast). Using GraphQL or the Search API (`is:issue`) would avoid paginating PRs.
- **Native path-scoped & parallel `[verify]` steps:** Multi-language monorepos benefit from path filters and parallel check groups without hand-rolling wrapper scripts. *(Conversely, Flint showed that sequential `[verify].commands` avoids 1.x's manual grouping workaround when a step like Convex `codegen` temporarily mutates files checked by `typecheck`.)*
- **Runner fallback / `alternates` *(decided, ADR 009)*:** Replaced by Director-driven `ab runner override`s plus a deterministic `[director.fallback]`; tracked in T-29.
- **Built-in 1.x → 2.0 upgrade skill *(shipped in `ab-guide`, #1563)* (and optional ticket importer, still open):** The upgrade guidance ships as `references/migrate-1x.md` in the product `ab-guide` skill. Note CLI contract changes for scripts/skills: `--state`/`--labels` → `--status`/`--label`, and `ab --json ticket list` emits an object wrapper rather than 1.x's bare `Ticket[]` array.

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

### Flint (`~/code/flint`) — 2026-12-06 (`1.24.0` hosted → `2.0.0-alpha.2` local + GitHub)
- **Stack:** Bun 1.4.5 monorepo (React 19 + Vite 8 web SPA + Convex 1.51 backend + Playwright interface probe + standalone `services/autobuild/` Next.js 16 hosted 1.x app, kept untouched on branch `upgrade/autobuild-v2`).
- **Package install:** `bun add -D @defrex/autobuild@2.0.0-alpha.2` resolved in 715ms. Under Bun 1.4.5's isolated linker, `@defrex/autobuild-linux-x64` was stored under `node_modules/.bun/@defrex+autobuild-linux-x64@2.0.0-alpha.2/.../bin/` (not hoisted); `ab.js` and companion adapter discovery (`ab-tickets-github`, `ab-forge-github`) resolved seamlessly with zero PATH tweaks.
- **What worked great:**
  - `ab init --validate` detected all 42 leftover 1.x skill artifacts (14 each across `.agents/skills/`, `.claude/skills/`, and `.ab-pristine/`), installed the 8 new 2.0 skills + baselines, synced relative `.claude/skills/ab-*` symlinks, and validated both GitHub adapters.
  - ADR 017 `## Repository Customizations` cleanly absorbed all 5 locally customized 1.x skills (`ab-plan`, `ab-plan-review`, `ab-implement`, `ab-code-review`, `ab-operate`), plus `verify-acceptance`, `[[generated]]` (`packages/backend/convex/_generated/**`), and `[[merge]]` consent/briefing policies, passing `ab skills upgrade --check`.
  - Sequential `[verify].commands` naturally kept `bash scripts/check-codegen.sh` isolated from `bun run typecheck` (which 1.x had to hand-order outside its parallel group).
  - `scripts/lib/lease.ts` (`AB_BUILD`) worked with zero changes, and `scripts/probe/cli.ts` / `scripts/eval/cli.ts` (`AB_CONTEXT_DIR`) cleanly fell back to `.ab/{probe,evals}/`.
- **Surprises & friction caught:**
  - **Hosted export ordering:** Had to export the 4 `horizon` tickets (`FLINT-1498`–`1501`) via 1.x `bun ab ticket show --json` *before* installing `2.0.0-alpha.2`, since 2.0 drops the hosted store client. Imported into GitHub Issues `#546`–`#549` (`icebox`, `priority:low`, `horizon`).
  - **1.x `forge = "github"` error path:** Emitted `see docs/notes/upgrade-1x-to-2x.md`, which only exists in the `autobuild` repo, not in Flint.
  - **Missing managed labels not flagged by validate:** `ab init --validate` and `ab ticket validate` both passed before creating `autobuild:*`, `priority:*`, and `node` labels on `defrex/flint` (created 9 labels manually with `gh label create`).
  - **GitHub eventual consistency & PR pagination:** Immediate `ab ticket list --status icebox` right after bulk `ab ticket create` showed 2/4 until retried ~2s later (4/4); `ab ticket list --all` took ~6–8s on `defrex/flint` because REST `/issues?state=all` paginates ~545 historical closed PRs.
  - **Custom Claude-only skill:** `.claude/skills/feedback-triage/SKILL.md` (not in `.agents/skills/`) used 1.x `ab ticket search` (absent in 2.0 → switched to `gh issue list --search`), `--state`/`--labels`, and deleted 1.x skills (`ab-guide`, `ab-spec`, `ab-tickets`).
  - **Non-scratch `.ab/` data:** `.ab/evals/` held active model-bakeoff reports referenced by `docs/architecture/decisions.md` — confirmed upgrade guidance must never suggest wiping `.ab/` blindly.
  - **CLI deltas:** No `--body-file` on `ab ticket create`, `ab --json ticket list` emits an object wrapper instead of 1.x's bare array, and `ab init` duplicated `/.autobuild/` in `.git/info/exclude` despite `.gitignore` already ignoring `.autobuild/`.

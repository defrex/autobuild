# Personal and shared setup

Product: [ADR 031](../decisions/031-multiple-directories.md) amends the single-checkout specification below. Where they differ, this opening section takes precedence. The earlier mechanics remain the baseline for unchanged behavior.

## Explicit roles and configuration sources

A user profile can run a Board entirely outside a repository. With no profile selected, keep the existing single-checkout discovery, personal default and shared promotion below. Never silently combine existing Boards. An explicit import references configuration, leaving the source Board and team files untouched. Require a deliberate handoff before managing an already supervised checkout from another Board. Keep one active supervisor per Board and exclusive management of a checkout across Boards.

- The profile selects Board state, participating configuration files, local checkout paths and the active roster, channels and schedules. It may supply everything inline. A shared setup can live in a team home and describe several checkouts by portable names. Bind those names to machine paths in the profile. A home may be a plain folder.
- Resolve existing primary, restricted local overrides and runtime overrides within their original scopes. Keep checkout-relative paths for existing setups, including personal primaries under `.autobuild/`. Resolve new profile paths relative to the profile file. Imported defaults and relative paths retain their source context. Select verify, target, merge policy and forge per repository, ticket adapter per source. Multiple changes can share a ticket source.
- Importing repo settings alone activates no roles, hooks, channels or schedules. Explicitly select active definitions. Allow local renaming with consistent structured references. Reject collisions, unresolved references, ambiguous free-text routing and missing paths with source diagnostics. Never rewrite team prose implicitly. Validate before activation, retain the last good snapshot on bad reload and show effective origins in doctor. Moving homes or rebinding a live resource requires explicit reconciliation.
- Generate the full default roster including Project Lead, Build Lead and every specialist. Role declarations opt in to participation. Missing roles stay absent. Validate required references for enabled workflows. `[roles.default]` supplies field-by-field runner, model, argument and home defaults, including for Project Leads. Keep authority, write access and `instantiable` explicit per role. A configured role can be assignment-only, suppressing an inherited home for bare calls. Reference skills such as ab-guide stay outside the roster.
- The role key is an address, separate from skill and authority. Suggest a stable shared name such as `shop-lead` at init. Keep `lead` for Build Leads. Generated roles enable instantiation for Build Leads and specialists. Ordinary named agents default to singleton. Use one common role configuration path for Project Lead mode, fallback, health checks and runner options.

### Personal profile preview

Use `ab doctor --profile PATH [--json]` from any directory to resolve one offline candidate. The [Shop and Docs recipe](../../skills/guide/references/cookbook.md#preview-shop-and-private-docs-together) exercises the format. For live use, run `ab up --profile PATH` from any directory. It starts headless and creates `state_dir/board.db` directly. Only the owning setup may reopen a Board. The UUID, physical state, setup and selected bindings are persisted together. A standalone installation can adopt its existing unmarked database in place. A profile needs fresh state or its own initialized Board.

Only selected repos are claimed. For each prior Board, finish all active work, resolve holds and stop its supervisor cleanly. Pass a separate `--handoff-from STATE_DIR` to the receiving `ab up` as the user. This works in either direction, including back to standalone use. A missing prior database, live lease or wrong grant blocks transfer. Recover a crashed owner by starting and cleanly stopping that same setup first. Never copy or merge history during handoff. See the [live recipe](../../skills/guide/references/cookbook.md#run-a-board-outside-git).

- Require `profile_version = 1` and a nonblank `state_dir`. The state directory can be absent. Optional `[checkouts]` maps local names to distinct existing main Git roots. Linked worktrees and subdirectories are errors. Resolve these paths, file imports and inline relative paths from the profile directory.
- An optional `[inline]` is a complete team document including `role_version = 1`. Select every enabled declaration under its original name. Each `[imports.<id>]` specifies exactly one `file` (standalone team document) or `checkout` (local checkout name with one existing primary). Reserve `inline`. No recursive imports, ambient overlays on team documents or implicit selections.
- In each import use maps named `repos`, `trackers`, `roles`, `channels`, `schedules` and `hooks`. Keys name original definitions. Values name final bindings, unique per namespace. Repo values also identify checkouts. Use 1–64 ASCII letters, digits, underscores or hyphens for source and binding names, subject to the stricter role and channel rules. A checkout exposes the repo and tracker as `default`. Bind that repo only to its own checkout and explicitly map its tracker. Both layouts retain checkout-relative homes, skills and commands, the existing restricted local layer and legacy Director precedence.
- Team documents use version 1 roles and the existing channel, schedule and hook tables. `[repos.<name>]` accepts `base_branch`, `commands`, `verify`, `forge` (including `merge_policy`) and an optional `tracker` naming a `[trackers.<key>]` table with the existing tickets schema. Multiple repos can share this key. Resolve team homes, explicit skill paths, tracker and hook working directories from the team directory. Bare skills keep the original lookup name. Bind setup, verify and forge commands to the selected checkout.
- Select referenced trackers, responders and non-system destination channels explicitly within the same source. Resolve structured names before combining. Reject disabled or missing selections, duplicate destinations, invalid paths and stale routing tokens in active prompts or scheduled messages. Correct the source text explicitly or omit the selection. Commands and prose stay unchanged. No compatibility aliases are synthesized.

### Role schema preview

The offline roster resolver recognizes top-level `role_version = 1`. Live loaders reject the marker until rollout. Init still generates unversioned files. Other versions and mixing the marker with `[director]` are errors. Without the marker, retain implicit built-ins, enabled custom roles and the effective `[director]` settings in full, even when `[roles.director]` or `[roles.default]` overlap.

- `[roles.default]` accepts only `runner`, `model`, `args` and `home`. Each field resolves from the role, then the shared default, then the baseline (Claude, no model, empty arguments, no home). An explicit empty array clears inherited arguments. Resolve relative homes from the checkout in either layout. A blank home is invalid.
- Each other `[roles.<address>]` requires a `kind` of `project-lead`, `build-lead`, `reactive` or `specialist`. Use `skill` for a bare skill key or safe checkout-relative source. Keep `description`, `prompt`, `enabled`, reactive `max_turns_per_hour` and specialist `write_access` on the declaration. Only Project Leads accept Director mode, fallback and timers. Disabled roles still undergo validation.
- Grants (`allow`) default to empty. Write access, `instantiable` and `assignment_only` default to false. Assignment-only roles suppress inherited homes and cannot declare a home. A bare instance needs a home. An enabled channel responder must resolve to a bare reactive role or Project Lead. Enabled schedules cannot target disabled channels.
- Empty and partial rosters are valid. The build recipe requires a bare Project Lead owner and an instantiable Build Lead at `lead`. The generator accepts a Project Lead address, reuses the `director` skill and grants briefing, builds, merge, spawn, runners and timezone. It grants spawn to the Build Lead. Build Lead and all six specialists are assignment-only and instantiable. Both reviewers override Claude with Codex. Only coder and reconciler get write access.

## Versioned transition

Read unversioned setups with their original implicit defaults until migrated. Plan against the effective old configuration, including the separate Director runner and any overlapping role overrides. Materialize the roster, preserving custom skills, permissions, fallback, restrictions and local-only values at their original privacy level. Compare before and after, show differences, back up and support restart-safe application or rollback. Route shared edits through the normal reviewed upgrade path. Do not change a running agent's identity mid-turn.

Migrate Director duties to Project Lead. Prefer a single persisted, collision-free address chosen in the setup. Keep the existing address if ambiguous, and preserve `director` as a compatibility alias when renamed. Alias resolution must be unique within a Board. When combining multiple legacy setups, require explicit mappings for conflicting addresses and report old references requiring attention. Preserve DMs, history, timers, holds, overrides and existing build ownership. Preserve legacy CLI/config entry points through translation to the selected instance, rejecting ambiguous calls.

The canonical `skills/guide` is the setup agent's entry point. Ship a decision guide, worked configs, migration checks and troubleshooting for each ADR 031 scenario. Distinguish config from local instructions, show effective paths, test a launch, confirm escalation and merge routing, and explain how to add a repo without activating its automation. Update the system, config, CLI and cookbook references alongside each feature.

---

Product: Start Autobuild with `ab up` in a Git checkout. Share the setup later with `ab init --shared` ([ADR 023](../decisions/023-personal-by-default.md)).

## 1. Resolve the setup once

Use the existing main checkout resolution and inherited `AB_REPO_ROOT` guard, including from linked and external build worktrees. Core supplies one resolved layout to all consumers. Paths below are relative to the main checkout unless specified.

| Resource | Personal | Shared |
|---|---|---|
| Full primary config | `.autobuild/autobuild.toml` | `autobuild.toml` |
| Editable roles and non-role skills (`ab-guide`, `ab-tickets`) | `.autobuild/skills/ab-*` | `.agents/skills/ab-*` |
| Pristine baseline | `.autobuild/skills/.ab-pristine/` | `.agents/skills/.ab-pristine/` |
| Claude discovery links | None (optional `--local` links for non-role skills, §5) | Existing conditional `.claude/skills/ab-*` |
| Restricted overrides | `.autobuild/local.toml` | `.autobuild/local.toml` |
| Board and runtime state | `.autobuild/` | `.autobuild/` |

- One primary present selects that layout, even if parsing fails. Both present is a conflict. Show both paths and ask the user to move the unwanted primary aside after reviewing differences. Doctor can still inspect the conflict. Refuse setup writes, startup and policy-dependent operations until resolved. Never merge primaries.
- Without a primary, existing shared Autobuild skills, links, baseline or legacy installation artifacts indicate a shared repair. Unrelated agent skills and personal repo-local discovery symlinks targeting `.autobuild/skills/` (§5) do not count. Otherwise default to personal. A Board or local overrides alone do not establish a shared installation. Preserve existing state.
- Use the same full schema and defaults for either primary. Keep project-relative paths relative to the checkout. Validate the primary independently, then apply the existing restricted overrides and runtime overrides in order. Diagnostics name the actual files.
- Watch both primary locations and the override file. Reload edits within the selected layout as in [runtime §1](runtime.md). On conflict or a change of layout, keep the last good settings and skill root, surface the problem and require a restart to switch. Do not adopt another layout mid-session. If the active primary disappears and no other primary exists, retain the current layout and apply the existing missing-file defaults until it returns or the process restarts.

## 2. First run and repair

On a fresh checkout, bare `ab init` prepares personal files. Repeating it repairs the selected layout. `ab init --shared` on a fresh checkout explicitly chooses shared. `ab init --shared` on a personal setup is promotion (§4). Personal init requires a Git work tree. Preserve [runtime §7](runtime.md) setup-agent detection, structured reporting, migration support and overwrite safeguards.

For personal setup, first ensure Git ignores `/.autobuild/` using the existing local exclude mechanism. If exclusion cannot be established or setup destinations are tracked or unsafe, stop with a remedy before writing personal files. Leave tracked ignore rules, project instructions, agent discovery directories, index and existing edits alone. The setup agent follows the same boundary. Configure verification in the personal primary using existing project commands. Start with local tickets and local forge unless the user chooses integrations. Personal describes file ownership. Configured integrations can still publish work.

On first `ab up` with no primary and no shared repair indicators, run that same initialization before acquiring the supervisor lease or dispatching. In a human terminal, wait for setup and recheck with doctor. On success continue directly into normal startup. On cancellation, launch failure or remaining errors, give actionable next steps and exit unsuccessfully without dispatch. Remember unfinished first-run setup under ignored state so a retry resumes without overwriting edits. Clear the pending state on successful setup. Agent and non-TTY invocations never launch an interactive child. Print the report and exit with setup instructions if incomplete. Keep normal startup for existing configured installations. Direct legacy or incomplete shared setups without a primary to `ab init` for repair. The pending state is `.autobuild/first-run.json`. A report that is already `ok` after initialization continues in every mode. A setup session that exits unsuccessfully counts as cancellation. A dual-primary conflict prints the doctor report and refuses. See [runtime §7](runtime.md) "`ab up` first run".

Doctor stays read-only. Init and doctor report the layout and resolved primary, skills, guide and tickets paths in text and JSON, with both candidates on conflict. Retain existing check IDs. Evaluate the selected tree only. Skip shared Claude link checks in personal mode (report §5 external discovery checks instead). A healthy personal setup needs no shared artifacts.

## 3. Agents and upgrades

Supply the layout and absolute primary, overrides, skills, guide and tickets paths to setup, interactive and reactive agents, including specialists. Use the effective settings for policy decisions. Load role text only from the selected skills with the existing embedded fallback for missing roles. Never copy private files into worktrees. Canonical skills and guide examples must work from either layout.

Personal installation includes the guide references and the same editable skills, customization sections, baselines and path protections as shared installation. Preserve personal config, overrides, skills, baselines and unresolved upgrade evidence across runtime cleanup. Explain what to back up before removing the directory. Git cannot restore these files. The guide's "Personal setup: back up and recover" (`skills/guide/references/system.md`) is that explanation.

Use [runtime §4](runtime.md) merge, evidence and check rules for both layouts. Under [ADR 030](../decisions/030-tiered-deterministic-upgrades.md), upgrades classify deterministically via `ab skills upgrade --plan` into Tier 0 (`current`), Tier 1 (`mechanical`, including clean merges whose local edits stay strictly inside `## Repository Customizations`), and Tier 2 (`agent`). Personal upgrades always target the main checkout's personal tree, even from a build, and keep evidence separate by layout, preserving existing shared evidence: on startup, `ab up` auto-applies Tier 1 personal skill updates (plus unmodified user-level non-role skills if installed via `ab skills install --user`) and posts a quiet `#general` note; for Tier 2 conflicts it applies clean files, leaves conflicted files untouched with personal evidence, and posts a local notice with `ab skills upgrade` and `ab skills upgrade --check`. No repo ticket, build, commit or PR is ever created for personal skills. In personal mode `--ticket-body` explains the local procedure and exits unsuccessfully. Shared Tier 1 upgrades land mechanically (local fast-forward or ticketless mechanical PR under a forge supporting `pr.create`); only Shared Tier 2 (or mechanical verify/CI/merge failures) escalate to an upgrade build.

## 4. Share an existing personal setup

1. Stop the supervisor before promotion. `ab init --shared` previews source and destination files, including customized skills and baseline, warns about personal values in the primary and skills, and asks for confirmation. Allow explicit `--yes` for unattended promotion. Without confirmation leave the setup intact. Do not combine promotion with `--overwrite-skills`.
2. Validate the source and preflight the entire destination. Refuse unsafe paths, collisions, invalid configuration or unresolved skill upgrades with recovery instructions. Personal repo-local ignored symlinks targeting `.autobuild/skills/` (§5) are recognized and scheduled for clean retirement (along with their `.git/info/exclude` lines) rather than treated as collisions; a tracked one is still a collision. Paths under a retired link are planned as absent, and the "Git ignores" preview warning checks the link path itself and drops only matches decided by a retired `info/exclude` line. Export the primary itself, never the merged settings. Copy distributed skill files and their matching baselines, preserving edits. Leave overrides, unrelated files, Board, logs and runtime data private. Apply shared Claude link rules.
3. Retire the personal primary to a reported, non-discoverable backup under `.autobuild/`. Retain the personal skill tree for recovery. On failure roll back only this operation's writes or report explicit recovery paths after interruption. Never silently activate a partial export. Read-only `ab doctor` surfaces unfinished or unreadable promotion journals with recovery guidance even when configuration cannot load.
4. Show the files to review and how to restore personal use before committing. Do not stage, commit, push or create a PR. Subsequent commands resolve shared. A fresh clone with the shared setup uses it directly.

If a team independently introduces a shared primary, use the conflict procedure in §1. Promotion never overwrites a team's setup.

## 5. External-agent discovery for non-role skills

[ADR 026](../decisions/026-ticket-authoring-and-external-skill-discovery.md). In a personal setup, `.autobuild/skills/` is Git-ignored and outside coding harnesses do not auto-scan it. Users choose how to expose Autobuild's non-role skills (`NON_ROLE_SKILLS`: `ab-guide`, `ab-tickets` — never the eight internal workflow roles) to external agents:

1. **User-level install (`ab skills install --user`, recommended):** Installs `NON_ROLE_SKILLS` into `$HOME/.agents/skills/ab-<name>/` (with pristine baselines in `$HOME/.agents/skills/.ab-pristine/ab-<name>/`) and syncs relative symlinks at `$HOME/.claude/skills/ab-<name> -> ../../.agents/skills/ab-<name>` whenever `$HOME/.claude` exists or (inside a repo) a configured role uses `claude`. Uses `skill_fs` path-safety rules; unmodified Autobuild-managed files refresh cleanly on rerun while locally edited files are preserved unless `--force` is passed. Works outside a Git repository. In shared repos, project-level `.agents/skills/` takes precedence in agent harnesses; in personal repos, canonical `ab-guide` and `ab-tickets` instruct agents to read `.autobuild/skills/ab-<name>/SKILL.md` if present for repo-local `## Repository Customizations`. `ab skills uninstall --user` removes unmodified managed files, baselines and exact-target Claude links (`--force` removes edited files too).
2. **Per-repo committed / shared setup (`ab init --shared`):** Vendors all distributed skills into `.agents/skills/ab-*` and syncs `.claude/skills/ab-*` for the team (§4).
3. **Per-repo non-committed / ignored links (`ab skills install --local`):** Personal layout inside a Git work tree only. Creates relative symlinks `.agents/skills/ab-<name> -> ../../.autobuild/skills/ab-<name>` (and `.claude/skills/ab-<name> -> ../../.autobuild/skills/ab-<name>` when `.claude` exists or a configured role uses `claude`) for `NON_ROLE_SKILLS`, and appends exact lines (`/.agents/skills/ab-<name>`, and `/.claude/skills/ab-<name>` when linked) to `.git/info/exclude`. Preflight refuses tracked paths, non-matching existing entries, unsafe parent symlinks or overriding ignore rules. Real editable files stay in `.autobuild/skills/`, so edits cannot be lost if Git overwrites an ignored symlink. `ab skills uninstall --local` removes only exact-target links into `.autobuild/skills/` and their managed `info/exclude` lines.
4. **Skip:** Leave external discovery unconfigured; Autobuild's own agents still receive `Guide:` and `Tickets:` in `## Autobuild Setup`.

Neither `ab init` nor `ab up` silently writes to `$HOME` or `.agents/skills/` in personal mode. During interactive personal setup, when neither user-level nor `--local` non-role skills are installed, the setup prompt asks the user to choose among these options (recommending `ab skills install --user`). `ab doctor` reports `skills.user_skills` (`ok` when installed and current, `warn` when drifted or links are stale, `info` when absent in personal mode without `--local` links) and artifact-only `skills.local_links` in personal mode.

**`ab skills install|uninstall (--user | --local) [--force] [--json]`** (implemented). Exactly one scope is required. The CLI handles both before `Service::from_env`, so neither needs a Board or a loadable config. Output lists every non-`current` file and non-`kept` link, then warnings and a summary; `--json` prints the report (`ok`, `scope`, `action`, `root`, `skills_dir`, `files`, `links`, `excludes_added`, `excludes_removed`, `warnings`). The command exits `1` when the report is not `ok` (a `preserved` or `blocked` file) and on any refusal (an error naming its remedy).

- **`--user` install.** `HOME` must be set, non-empty and absolute. Inside a repository the config is read best effort, only to decide whether the `claude` runner wants links. A read-only preflight probes `~/.agents`, `~/.agents/skills`, its `.ab-pristine/`, and every live and baseline leaf of both skills. Any symlink, non-file or I/O fault refuses the whole run with nothing written. Per file (L live, P baseline, I this release):

  | Case | Outcome | Writes |
  |---|---|---|
  | L absent | `installed` | L, P |
  | L = I, P ≠ I | `baselined` | P |
  | L = I = P | `current` | — |
  | L = P ≠ I | `updated` | L, P |
  | L ≠ I, P = I (edited, baseline current) | `current`; `--force`: `overwritten` | `--force`: L |
  | L ≠ I, P absent or L ≠ P ≠ I | `preserved` (not ok); `--force`: `overwritten` | `--force`: L, P |
  | dropped upstream, L = P or absent | `removed` | delete L, P |
  | dropped upstream, L edited | `released` | delete P |

  A leaf that changes or is redirected mid-run is `blocked` (not ok). Live-only extra files are never touched. Claude links follow the repository rules (whole-directory aliases need none; a non-aliasing symlinked `~/.claude` or `~/.claude/skills` is skipped with a warning). A non-symlink `~/.claude/skills/ab-<name>` entry is always preserved, even with `--force`.
- **`--user` uninstall.** Same preflight; already absent is an `ok` no-op. A file is deleted with its baseline when it is unedited (L = P, L absent, or L = I without P); an edited one is `preserved` (not ok) unless `--force`. Empty skill and baseline directories are pruned, never `~/.agents/skills` or `~/.agents`; unmanaged extras stay, with a warning. A `~/.claude/skills/ab-<name>` link is removed only when `~/.claude/skills` is a real directory, its target is exactly `../../.agents/skills/ab-<name>`, and the skill directory is gone.
- **`--local` install.** It resolves the main checkout (the inherited-`AB_REPO_ROOT` guard applies). Each refusal is read-only and names a remedy:
  - not a Git work tree;
  - an unfinished promotion (its recovery steps, as for `ab init`);
  - a shared layout (its `.agents/skills/` already exposes the skills);
  - a dual-primary conflict;
  - a fresh checkout (`ab init` first);
  - a missing `.autobuild/skills/ab-<name>`;
  - a symlinked or non-directory parent;
  - an existing entry that is not the exact link (a foreign symlink only under `--force`, which `replaced`s it);
  - a tracked target;
  - a target still not ignored after adding the exact `/<path>` lines. The lines this run added are removed again and the deciding rule is named.

  `.claude/skills/ab-<name>` is a target when `.claude` exists or the config uses `claude`, unless `.claude` or `.claude/skills` aliases `.agents/skills`. The alias is checked canonically, or lexically before `.agents/skills` exists. A non-aliasing link is skipped with a warning. Only after every check passes does it create the real parent directories, then the links.
- **`--local` uninstall.** It needs a Git work tree and a non-conflict layout. It removes only exact links (real parents, byte-exact `../../.autobuild/skills/ab-<name>` target) and leaves a tracked one alone with a warning. It then removes the four managed exclude lines (the file is rewritten atomically, keeping every other byte and its mode, and only when a line matched). Finally it removes `.agents/skills`, `.agents` and `.claude/skills` when each is a real, empty directory, never `.claude`. `--force` has no effect.
- **Doctor.** `skills.user_skills` is `skipped` when `HOME` is unusable or on a conflict. It is `ok` or `warn` when installed, never `error`. It is `info` only when unconfigured in a personal layout without `--local` links, which is the signal the setup prompt keys on. `skills.local_links` is emitted only when an exact link exists (runtime §7).

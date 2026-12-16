# Personal and shared setup

Product: Start Autobuild with `ab up` in a Git checkout. Share the setup later with `ab init --shared` ([ADR 023](../decisions/023-personal-by-default.md)).

## 1. Resolve the setup once

Use the existing main checkout resolution and inherited `AB_REPO_ROOT` guard, including from linked and external build worktrees. Core supplies one resolved layout to all consumers. Paths below are relative to the main checkout unless specified.

| Resource | Personal | Shared |
|---|---|---|
| Full primary config | `.autobuild/autobuild.toml` | `autobuild.toml` |
| Editable roles and guide | `.autobuild/skills/ab-*` | `.agents/skills/ab-*` |
| Pristine baseline | `.autobuild/skills/.ab-pristine/` | `.agents/skills/.ab-pristine/` |
| Claude discovery links | None | Existing conditional `.claude/skills/ab-*` |
| Restricted overrides | `.autobuild/local.toml` | `.autobuild/local.toml` |
| Board and runtime state | `.autobuild/` | `.autobuild/` |

- One primary present selects that layout, even if parsing fails. Both present is a conflict. Show both paths and ask the user to move the unwanted primary aside after reviewing differences. Doctor can still inspect the conflict. Refuse setup writes, startup and policy-dependent operations until resolved. Never merge primaries.
- Without a primary, existing shared Autobuild skills, links, baseline or legacy installation artifacts indicate a shared repair. Unrelated agent skills do not count. Otherwise default to personal. A Board or local overrides alone do not establish a shared installation. Preserve existing state.
- Use the same full schema and defaults for either primary. Keep project-relative paths relative to the checkout. Validate the primary independently, then apply the existing restricted overrides and runtime overrides in order. Diagnostics name the actual files.
- Watch both primary locations and the override file. Reload edits within the selected layout as in [runtime §1](runtime.md). On conflict or a change of layout, keep the last good settings and skill root, surface the problem and require a restart to switch. Do not adopt another layout mid-session. If the active primary disappears and no other primary exists, retain the current layout and apply the existing missing-file defaults until it returns or the process restarts.

## 2. First run and repair

On a fresh checkout, bare `ab init` prepares personal files. Repeating it repairs the selected layout. `ab init --shared` on a fresh checkout explicitly chooses shared. `ab init --shared` on a personal setup is promotion (§4). Personal init requires a Git work tree. Preserve [runtime §7](runtime.md) setup-agent detection, structured reporting, migration support and overwrite safeguards.

For personal setup, first ensure Git ignores `/.autobuild/` using the existing local exclude mechanism. If exclusion cannot be established or setup destinations are tracked or unsafe, stop with a remedy before writing personal files. Leave tracked ignore rules, project instructions, agent discovery directories, index and existing edits alone. The setup agent follows the same boundary. Configure verification in the personal primary using existing project commands. Start with local tickets and local forge unless the user chooses integrations. Personal describes file ownership. Configured integrations can still publish work.

On first `ab up` with no primary and no shared repair indicators, run that same initialization before acquiring the supervisor lease or dispatching. In a human terminal, wait for setup and recheck with doctor. On success continue directly into normal startup. On cancellation, launch failure or remaining errors, give actionable next steps and exit unsuccessfully without dispatch. Remember unfinished first-run setup under ignored state so a retry resumes without overwriting edits. Clear the pending state on successful setup. Agent and non-TTY invocations never launch an interactive child. Print the report and exit with setup instructions if incomplete. Keep normal startup for existing configured installations. Direct legacy or incomplete shared setups without a primary to `ab init` for repair. The pending state is `.autobuild/first-run.json`. A report that is already `ok` after initialization continues in every mode. A setup session that exits unsuccessfully counts as cancellation. A dual-primary conflict prints the doctor report and refuses. See [runtime §7](runtime.md) "`ab up` first run".

Doctor stays read-only. Init and doctor report the layout and resolved primary, skills and guide paths in text and JSON, with both candidates on conflict. Retain existing check IDs. Evaluate the selected tree only. Skip Claude link checks in personal mode. A healthy personal setup needs no shared artifacts.

## 3. Agents and upgrades

Supply the layout and absolute primary, overrides, skills and guide paths to setup, interactive and reactive agents, including specialists. Use the effective settings for policy decisions. Load role text only from the selected skills with the existing embedded fallback for missing roles. Never copy private files into worktrees. Canonical skills and guide examples must work from either layout.

Personal installation includes the guide references and the same editable skills, customization sections, baselines and path protections as shared installation. Preserve personal config, overrides, skills, baselines and unresolved upgrade evidence across runtime cleanup. Explain what to back up before removing the directory. Git cannot restore these files. The guide's "Personal setup: back up and recover" (`skills/guide/references/system.md`) is that explanation.

Use [runtime §4](runtime.md) merge, evidence and check rules for both layouts. Shared upgrades keep the existing current-worktree behavior and upgrade build. Personal upgrades always target the main checkout's personal tree, even from a build. Keep evidence separate by layout, preserving existing shared evidence. When defaults change, give a local notice with `ab skills upgrade` and `ab skills upgrade --check`. The user can request agent assistance with conflicts. No automatic edit, ticket, build, commit or PR for personal skills. In personal mode `--ticket-body` explains the local procedure and exits unsuccessfully. Binary update checks remain independent.

## 4. Share an existing personal setup

1. Stop the supervisor before promotion. `ab init --shared` previews source and destination files, including customized skills and baseline, warns about personal values in the primary and skills, and asks for confirmation. Allow explicit `--yes` for unattended promotion. Without confirmation leave the setup intact. Do not combine promotion with `--overwrite-skills`.
2. Validate the source and preflight the entire destination. Refuse unsafe paths, collisions, invalid configuration or unresolved skill upgrades with recovery instructions. Export the primary itself, never the merged settings. Copy distributed skill files and their matching baselines, preserving edits. Leave overrides, unrelated files, Board, logs and runtime data private. Apply shared Claude link rules.
3. Retire the personal primary to a reported, non-discoverable backup under `.autobuild/`. Retain the personal skill tree for recovery. On failure roll back only this operation's writes or report explicit recovery paths after interruption. Never silently activate a partial export. Read-only `ab doctor` surfaces unfinished or unreadable promotion journals with recovery guidance even when configuration cannot load.
4. Show the files to review and how to restore personal use before committing. Do not stage, commit, push or create a PR. Subsequent commands resolve shared. A fresh clone with the shared setup uses it directly.

If a team independently introduces a shared primary, use the conflict procedure in §1. Promotion never overwrites a team's setup.

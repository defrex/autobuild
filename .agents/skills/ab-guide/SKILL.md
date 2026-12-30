---
name: ab-guide
description: Reference guide for Autobuild 2.0 as installed in this repository. Covers roles and authority, the Board and its channels, the build lifecycle, the `autobuild.toml` configuration surface, the `ab` CLI, skills and `## Repository Customizations`, integration branches, ticket and forge adapters, custom runner adapters for other agent CLIs, a cookbook of idiomatic patterns for features that 1.x hard-coded, and the 1.x to 2.0 migration checklist. Use when configuring, operating, customizing, or migrating Autobuild, when editing `autobuild.toml` or an installed `ab-*` skill, or when a question mentions Autobuild or the `ab` CLI.
---
<!-- Vendored from Autobuild and three-way merged on upgrade. Put repository policy in "## Repository Customizations" at the end of this file; change the text above it only to deliberately change a default. -->

# Autobuild Guide (`ab-guide`)

## Choose a setup

A fresh `ab up` or `ab init` writes an [explicit roster](references/config.md#explicit-roster). Address the Project Lead as `@project-lead`. For a shared setup suggest a stable team address such as `shop-lead` before first use. Keep `lead` for Build Leads. Existing primaries retain their roles on repair and promotion.

- Keep [one checkout](references/cookbook.md#one-checkout) for ordinary single-repository work. Default intake prepares one worktree.
- Share portable roles and repository checks with [Shared Shop](references/cookbook.md#shared-shop). Bind checkout paths on each machine.
- Combine sources and private roles with a [private multi-team Board](references/cookbook.md#private-multi-team-board). Select each shared definition once.
- Contact a [singleton sysadmin](references/cookbook.md#singleton-sysadmin) for work in its fixed home. For a new instance in a caller-selected directory [delegate work in plain folders](references/cookbook.md#delegate-work-in-plain-folders).

For an optional 2.0 roster conversion, follow [Migrate an existing Director](references/cookbook.md#migrate-an-existing-director). Ask for explicit selection before changing role configuration.

Use the [inspection examples](references/cookbook.md#inspect-a-delivery-and-its-agents) to locate a ticket channel, inspect partial landings and check an agent’s directory and holds. In Mission Control use `I` for delivery or `A` for agents.

Reference material for an agent helping someone configure, operate, customize, or migrate Autobuild 2.0 in this repository.
This skill describes the system.
It drives no build stage and changes no files on its own.

For several Project Leads sharing a checkout see [Assign Project Leads](references/cookbook.md#assign-project-leads).

If you read this file from a user-level install (`~/.agents/skills/ab-guide/`), also read `.autobuild/skills/ab-guide/SKILL.md` in the current repository when it exists.
Its `## Repository Customizations` hold that repository's policy and take precedence.

For a private roster, multiple directories or a plain folder, start with the [offline profile recipe](references/cookbook.md#preview-shop-and-private-docs-together). Check paths and origins before planning any handoff. Keep local instructions and private settings in their own directories.

Follow the [live Board recipe](references/cookbook.md#run-a-board-outside-git) to start a headless Board and inspect selected checkouts. Finish active work and stop prior supervisors before transferring ownership.

## When to Use

- Answering how Autobuild works, or why a build did what it did.
- Editing the primary config, an installed `ab-*` skill, or a verify script.
- Reproducing a feature that Autobuild 1.x hard-coded (merge consent, generated files, path-scoped verify, optimization nodes, and so on).
- Upgrading a repository from Autobuild 1.x.

`ab-guide` is a reference skill, not a role.
It is never a Board actor and is never spawned: `ab spawn guide`, `[roles.guide]` and `ab runner override guide` are all rejected.

## Ground Rules

1. **The repository decides its own configuration.**
   For anything repository-specific, read the primary config, the installed `ab-*/SKILL.md` files (which may have been customized), and the repository's own `AGENTS.md` / `CLAUDE.md`.
   A personal setup keeps them in `.autobuild/autobuild.toml` and `.autobuild/skills/`, a shared one in `autobuild.toml` and `.agents/skills/`; Autobuild agent prompts name the exact paths under `## Autobuild Setup`.
   When this guide and the repository disagree about the repository, the repository wins.
2. **Answer what was asked.**
   This guide is background knowledge, not a mandate to audit or change anything the user did not ask about.
3. **Confirm flags before you use them.**
   Run `ab <command> --help` (for example `ab ticket create --help`); the installed binary is the source of truth for its own flags.
4. **Policy goes in skills, not core.**
   Repository policy belongs in the `## Repository Customizations` section at the end of the relevant installed skill, where `ab skills upgrade` preserves it.
   Autobuild deliberately keeps opinions out of core code; see `references/cookbook.md` before asking for a new config key.
5. **Never hand-edit Autobuild's own state.**
   Do not edit `.ab-pristine/` in the skills directory (the pristine skill baseline), `.autobuild/board.db`, or anything under `.autobuild/skills-upgrade/`.
   A personal setup's `.autobuild/` holds files Git cannot restore; see "Personal setup: back up and recover" in `references/system.md` before deleting it.
6. **Scratch experiments with `ab` run in an isolated directory.**
   Use a fresh temporary directory outside any repository (or `git init` it first), unset every inherited `AB_*` variable, then set `AB_REPO_ROOT` to the scratch directory.
   `ab` refuses to run when an inherited `AB_REPO_ROOT` does not match the current repository.
   See "Scratch Experiments" in `references/system.md` for a copyable recipe.
7. **An `ab-guide` or `ab-tickets` from 1.x is replaced, not kept.**
   If an `ab-guide` in `.agents/skills/` or `.claude/skills/` predates 2.0, follow "Replace a 1.x `ab-guide`" in `references/migrate-1x.md`.
   For a 1.x `ab-tickets`, follow "Replace a 1.x `ab-tickets`" there.

## References

Read only the file your task needs.

| File | Read when |
|---|---|
| `references/system.md` | You need the 2.0 model: roles and authority, the Board and channels, the build lifecycle, turn budgets, integration branches, ticket and forge adapters, skills and upgrades, and update alerts, upgrade builds and restart. |
| `references/config.md` | You are reading or editing the primary config. |
| `references/cli.md` | You need an `ab` command or flag. |
| `references/cookbook.md` | You want a 1.x feature, or a policy that is not a config key, in 2.0. |
| `references/custom-runners.md` | You are wiring another agent CLI (Pi, OpenCode, Gemini CLI, a wrapper) in as a runner with `cmd:` / `sh:`. |
| `references/migrate-1x.md` | You are upgrading a repository from Autobuild 1.x. |

For writing or grooming a ticket, read the sibling `ab-tickets` skill (`Tickets:` under `## Autobuild Setup`).

## Quick Start

```sh
ab up
```

- On a fresh checkout, the first `ab up` prepares a personal setup (as `ab init` does) before it starts anything.
  In a human terminal it then launches a setup agent (`claude`, `codex` or `agy`) to finish the setup with you, re-checks with `ab doctor`, and starts the supervisor and the terminal UI once the report is clean.
  From a coding agent, `--json` or a non-terminal it prints the report and exits `1` until the setup is complete; it never launches a setup agent.
  If you cancel the session or errors remain, nothing starts; your edits stay in `.autobuild/` and the next `ab up` resumes where you left off.
  A checkout with shared Autobuild files but no `autobuild.toml` is directed to `ab init`, and one with both primaries refuses with the `ab doctor` report.
- `ab init` sets up a **personal** setup explicitly (and repairs one): `.autobuild/board.db`, a starter `.autobuild/autobuild.toml` and the Autobuild skills in `.autobuild/skills/ab-*` with their pristine baseline, all Git-ignored and yours alone.
  It needs Git: it first makes sure `/.autobuild/` is excluded (adding it to `.git/info/exclude` when nothing ignores it yet), and refuses when it cannot, or when those destinations are tracked or are symlinks. A refusal writes no personal setup files, but a previously appended `/.autobuild/` line in `.git/info/exclude` may remain.
  It never touches `.gitignore`, `AGENTS.md`/`CLAUDE.md`, `.agents/`, `.claude/` or the Git index.
- `ab init --shared` chooses the **shared**, committed setup instead: a starter `autobuild.toml`, skills in `.agents/skills/ab-*`, and `.claude/skills/ab-*` links when Claude is in use.
  A checkout that already has `autobuild.toml` or vendored `.agents/skills` stays shared with plain `ab init`.
- `ab init --shared` on a personal setup **promotes** it: it previews what becomes shared, asks (or takes `--yes`), exports the primary and skills, and retires the personal primary to a backup under `.autobuild/promoted/`.
  Review the shared files for personal values before committing; see "Share a personal setup" in `references/system.md`.
- Re-running `ab init` repairs the selected setup and preserves your config and skill edits.
  It never fails on a broken or 1.x config, and it ends with the `ab doctor` report.
  From a coding agent (or with `--no-agent` / `--json`) it stops there; in a human terminal it launches a setup agent (`claude`, `codex` or `agy`) to finish the setup with you.
- `ab doctor` is a read-only health report: its `layout:` block names the selected setup's files; fix what it flags (empty `[verify].commands`, missing runner CLIs, adapter credentials, 1.x leftovers) and re-run it until it exits `0`.
  In a shared setup, re-run `ab init` after config changes so the `.claude/skills` links follow the configured runners.
- `ab up` on a configured checkout starts the supervisor and the terminal UI; talk to the Director in `#general`.
- Commit only shared files: `autobuild.toml`, and (recommended, so the team shares the same skills) `.agents/skills/` and `.claude/skills/`. Never commit `.autobuild/`.

## Upgrading Autobuild

Use `ab upgrade --dry-run` to preview a binary upgrade and `ab upgrade` to run it. Use `ab skills upgrade --plan` for a read-only classification. Tier 0 means every file is current. Tier 1 covers mechanical installs, removals, adoptions and clean merges limited to `## Repository Customizations`. Tier 2 covers other merges and any conflicted, blocked or released file. See `references/system.md` for local landing, ticketless PRs, manual installs and restart.

## Repository Customizations

This section holds this repository's policy for this skill.
Where it conflicts with the defaults above, this section takes precedence.

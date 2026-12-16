---
title: Getting started
group: start
order: 2
description: Install Autobuild and run ab up for guided personal setup that continues into the dashboard.
---

# Getting started

Start in a Git repository you trust, with at least one commit. Have Claude Code, Codex or Antigravity installed and signed in on macOS or Linux.

> **Coming from 1.x?** [Follow the migration checklist](https://github.com/defrex/autobuild/blob/main/skills/guide/references/migrate-1x.md) before upgrading. Finish active builds and export tickets with the old CLI first.

## Install the CLI

From the root of your npm project, install Autobuild locally.

```sh
npm install -D @defrex/autobuild
```

## Start with guided setup

Run this yourself in the terminal where you want the dashboard.

```sh
npx ab up
```

On a fresh checkout, Autobuild prepares a personal, Git-ignored setup in `.autobuild/`. When configuration is needed, it opens a setup agent to help you finish.

Tell the agent which tools you use, how you test changes and who should merge them.

> Use Codex for every role. Start with local tickets and local merges. Use the same checks as our CI and let me know when the repository is ready.

Review the changes together. Autobuild checks the result with `ab doctor` and automatically continues into the dashboard when setup is healthy. A configured checkout starts normally.

If you cancel setup or errors remain, Autobuild keeps your edits without starting the team. Resolve the reported issues and run `npx ab up` again to resume.

The dashboard runs the team in the same process. **Leave it running** while the agents work. Quitting the dashboard stops the team too.

For explicit setup or repair, use `npx ab init`; existing shared setups stay shared. To opt into sharing with teammates, use `npx ab init --shared`. When promoting a personal setup, stop Autobuild first, review the preview for personal values, then review the resulting shared configuration and skills before committing them. Never commit `.autobuild/`.

[Give the director your first ticket →](tickets.md)

## For coding agents

If a user sent you here, handle setup and leave the dashboard launch to them.

1. **Inspect the repository.** Check the package manager, base branch, CI and available coding CLIs. If you find Autobuild 1.x, follow the [migration checklist](https://github.com/defrex/autobuild/blob/main/skills/guide/references/migrate-1x.md) before upgrading.
2. **Initialize.** After [installing the CLI](#install-the-cli), run `npx ab --json init`. This returns the health report and layout paths without launching another agent. Read the guide at `layout.guide` reported by init or doctor for instructions matching the installed version.
3. **Configure.** Edit the primary configuration at the reported `layout.primary` path and preserve existing settings. Confirm the base branch, ticket source and merge policy. Check the director, default runner and both reviewer overrides. Set verification commands from CI and add worktree setup if needed.

By default, personal setup uses `.autobuild/autobuild.toml` and `.autobuild/skills/ab-*`. Shared setup uses `autobuild.toml` and `.agents/skills/ab-*` instead. Keep the selected layout; do not promote it unless the user asks.

For example, an npm project with a lockfile and a test script might use these settings.

```toml
[commands]
setup = "npm ci"

[verify]
commands = ["npm test"]
```

Re-run init to repair setup; in shared setups, this also refreshes discovery links after runner changes. Resolve the errors reported by doctor until `ok` is true.

```sh
npx ab init --no-agent
npx ab --json doctor
```

Summarize the changes for review. Personal configuration and skills stay Git-ignored in `.autobuild/`. For shared setups, review only the shared configuration, skills and generated links for commit on the base branch. Never commit `.autobuild/`. Prompt the user to run `npx ab up` in their own terminal.

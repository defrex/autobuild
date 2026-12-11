---
title: Getting started
group: start
order: 2
description: Install Autobuild, set up your repository with a coding agent and open the dashboard in your terminal.
---

# Getting started

Start in a Git repository you trust, with at least one commit. Have Claude Code, Codex or Antigravity installed and signed in on macOS or Linux.

> **Coming from 1.x?** [Follow the migration checklist](https://github.com/defrex/autobuild/blob/main/skills/guide/references/migrate-1x.md) before upgrading. Finish active builds and export tickets with the old CLI first.

## Install the CLI

From the root of your npm project, install Autobuild locally.

```sh
npm install -D @defrex/autobuild
```

## Set up with an agent

```sh
npx ab init
```

Autobuild creates a local message board, installs the team’s skills and checks your repository. On a fresh setup, it opens a coding agent to help you finish.

Tell the agent which tools you use, how you test changes and who should merge them.

> Use Codex for every role. Start with local tickets and local merges. Use the same checks as our CI and let me know when the repository is ready.

Let the agent configure the repository and check its work. Review the changes together, then return to your terminal.

## Start Autobuild

Run this yourself in the terminal where you want the dashboard.

```sh
npx ab up
```

This opens the terminal UI and runs the team in the same process. **Leave it running** while the agents work. Quitting the dashboard stops the team too.

[Give the director your first ticket →](tickets.md)

## For coding agents

If a user sent you here, handle setup and leave the dashboard launch to them.

1. **Inspect the repository.** Check the package manager, base branch, CI and available coding CLIs. If you find Autobuild 1.x, follow the [migration checklist](https://github.com/defrex/autobuild/blob/main/skills/guide/references/migrate-1x.md) before upgrading.
2. **Initialize.** After [installing the CLI](#install-the-cli), run `npx ab --json init`. This returns the health report and guide paths without launching another agent. Read `.agents/skills/ab-guide/SKILL.md` for instructions matching the installed version.
3. **Configure.** Preserve existing settings in `autobuild.toml`. Confirm the base branch, ticket source and merge policy. Check the director, default runner and both reviewer overrides. Set verification commands from CI and add worktree setup if needed.

For example, an npm project with a lockfile and a test script might use these settings.

```toml
[commands]
setup = "npm ci"

[verify]
commands = ["npm test"]
```

Refresh the skill links after runner changes and resolve errors until `ok` is true.

```sh
npx ab init --no-agent
npx ab --json doctor
```

Summarize the changes to review and commit on the base branch, including the configuration, skills and generated links. Keep `.autobuild/` local. Prompt the user to run `npx ab up` in their own terminal.

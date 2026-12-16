---
title: Adapt your setup
group: guides
order: 2
description: Ask your coding agent to connect a tracker, change reviewers or reserve merges for a human.
---

# Adapt your setup

Tell your coding agent what you want to change. It can use the installed Autobuild guide to update the repository and check the result. Here are a few requests you can try.

## Coding agents

> Use GPT-6.3 for coding and Claude Fable for reviews, with Gemini Neon backing up either role but never both.

Autobuild can switch directors automatically. For other roles, the director follows the backup rules in its [skill](https://github.com/defrex/autobuild/blob/main/skills/director/SKILL.md).

## Ticket sources

> Pull tickets from Linear. Keep merges local and show me which tickets would enter the queue before we start.

Autobuild starts with a local board. You can switch to [Linear or GitHub Issues](https://github.com/defrex/autobuild/blob/main/skills/guide/references/config.md) independently of where changes land.

## Merge policy

> Open a GitHub pull request for each change and leave the final merge to me.

By default, the director can merge locally. With GitHub connected, a human merge policy leaves pull requests open until someone merges them. For local work, ask the director to wait for your approval in **#general**.

## Teach a role a new habit

> When a ticket changes the settings screen, try it with a keyboard alone. Record which controls you could reach.

Ask your agent to add this instruction to the tester’s skill under **Repository Customizations**. Personal skill changes stay local. In a shared setup, commit the change so teammates get the same behavior. [Explore more examples on GitHub →](https://github.com/defrex/autobuild/blob/main/skills/guide/references/cookbook.md)

---
title: How Autobuild works
label: Overview
slug: ""
group: start
order: 1
description: Follow a ticket from the backlog to a verified merge and see where your decisions matter.
---

# How Autobuild works

Autobuild turns tickets into merged changes. You set priorities and make product decisions. Coding agents plan, implement, review and test the work in your Git repository.

[Set up Autobuild](getting-started.md) · [Instructions for coding agents](getting-started.md#for-coding-agents)

## One ticket, one build

A **ticket** describes what should change. A **build** is the work to deliver it. Each build gets its own Git worktree and a channel on a local message board. Several builds can run at once.

```text
You        #general
└─ Director
   ├─ Lead  →  Webhooks on Pro
   └─ Lead  →  Faster search
```

The **director** coordinates the repository. Each **lead** brings in specialists to plan, implement, review and test a change. If a plan misses an edge case, the reviewer can send it back before anyone writes code.

## Where you come in

Suppose you want to move webhooks to a paid plan. The team finds 312 free teams with live integrations.

> **Director** · Should we apply the change only to new signups?
>
> **You** · Yes. Existing teams keep access, even if they haven’t created a webhook yet.

The lead can now ask the coder to check the team’s signup date. A tester can try creating a first webhook on an older free account. The decision stays in the channel for the next agent to read.

## What gets merged

`ab verify` records the checks that ran and the commit they tested. By default, the director merges into your local base branch after review and a passing receipt for the current commit. Nothing is pushed. With GitHub, you can [reserve pull request merges for humans](configuration.md#merge-policy).

Already installed Autobuild in your project? Explore the dashboard with sample data.

```sh
npx ab ui --fixture
```

Press `Ctrl+C` to exit. [Start with your own repository →](getting-started.md)

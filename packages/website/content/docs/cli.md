---
title: CLI
group: reference
order: 16
description: "Every command, grouped by your responsibilities and your operator agent’s."
---

# CLI

Run `bun ab <command>`; `bun ab help <command>` lists flags and subcommands. See [Operating](operating.md) for workflows.

## For you

- `accounts` — Authorize a ChatGPT subscription for a local dispatcher or connected project.

- `dispatch` — Run the dispatcher and dashboard; `--web` also serves the [web UI](operator-surfaces.md). Missing selected account credentials refuse local startup before the lease. See [account admission](accounts.md#dispatcher-admission).
- `init` — Install skills and hand setup to a coding agent.
- `upgrade` — Update Autobuild and merge default skills.
- `connect` — Connect to a hosted service with browser approval.
- `disconnect` — Revoke and remove the saved credential.
- `forge` — Register or verify the repository's GitHub webhook on a hosted service. See [Webhook endpoint](dispatcher-hosting.md#webhook-endpoint).
- `secrets` — List metadata, set or remove write-only project secrets. Project members and super users can also use the web Settings tab; renewing refreshing ChatGPT credentials stays in `ab accounts login <account> --project`.
- `web` — Serve a read-only web UI of this repository's builds on loopback; `web status` prints the hosted and live local web UI URLs from local metadata. See [Operator surfaces](operator-surfaces.md).

## For your operator agent

- `help` — Show the overview or one command's help.
- `ticket` — Create, groom, inspect, and move tickets.
- `repository` — Inspect durable dispatcher settings.
- `operator` — Read or save the local dispatcher ownership preference.
- `merges` — List merges awaiting consent.
- `builds` — List builds and status.
- `build` — Inspect one build's state and events.
- `watch` — Follow events with a resumable cursor. Opt-in `--operator` registers advisory liveness for a repository-wide standing watch; unflagged watches write nothing.
- `wait` — Block until a build condition holds; print one record.
- `mcp` — Serve the operator tools over stdio.
- `pause` — Request a build or repository pause.
- `resume` — Resume a paused build or repository.
- `start` — Ask the running dispatcher to start one ticket, even while intake is off. See [Operating](operating.md).
- `answer` — Answer escalations or request a retry.
- `abort` — Request irreversible build termination and cleanup.
- `restack` — Request a node restack onto its current parent.
- `priority` — Set an active build's slot-admission level: urgent, high, normal or low.
- `objective` — Show, revise or stop an optimization node's objective and progress.
- `hold` — Hold a merge, withdrawing consent.
- `merge` — Consent to a ready merge.
- `reopen` — Send a finished, unmerged build back to implement with feedback, or to plan with a revised spec.
- `models` — Search Pi's model catalog.
- `plugin` — Inspect, diagnose, and contract-test adapters.
- `context` — Materialize the current phase's inputs.
- `artifact` — Deposit, fetch, or download versioned artifacts.
- `observe` — Record an observation outside the build's scope.
- `issue` — Downgrade a linked issue from closes to refs, with a reason.
- `done` — Complete a producer phase.
- `verdict` — Complete a review or verification phase.
- `escalate` — Park the build with a question for external judgment.
- `wait-on` — Park the build on other tickets without holding a slot; it ends when the tickets complete or an operator answers.
- `propose` — Complete an optimization node's propose phase with typed proposals, or none with a reason; the dispatcher files them as attempts.
- `harvest` — Inspect or drive observation harvesting.
- `judge` — Read a judge panel session's context and record its one preference.

Phase and judge commands (`context`, `done`, `verdict`, `propose`, `judge`) use runner-scoped session authority: the runner starts phase agents, never your operator agent. See [Skills](skills.md).


Permanent hosted data removal is available on the web app's Projects page to
super users and owners of the project's organization. `ab disconnect` only
revokes a credential; admin `projects remove` only unregisters access and retains
data. Project deletion removes hosted builds, tickets, blobs, secrets and accounts,
revokes every credential and retains only a minimal deletion audit. It does not
change local files or configuration. Failed cleanup is retryable with access
already refused. Reconnecting requires fresh browser approval and starts empty,
with hosted ticket numbering reset to 1. See
[permanent project deletion](operator-api.md#permanent-project-deletion).

## Dispatcher ownership

Read `ab repository status --json` before starting a dispatcher. The shared
`dispatcherRunning` field (also in the `repository.status` operator tool) is true
when a holder, expired holder or unfinished handoff names a draining predecessor.
An empty drain map does not prove retirement. Missing or unreadable running
status fails closed: never start while running or while that fact is unknown.

`ab operator dispatcher --json` reads the checkout's preference; save a choice
with `ab operator dispatcher human` or `ab operator dispatcher agent`. The optional
`[operator] dispatcher = "human" | "agent"` lives only in `.autobuild/local.toml`;
no choice is assumed when unset. Even an empty `[operator]` is rejected in
`autobuild.toml`. Saving preserves other settings semantically and may normalize
TOML formatting. It needs no store or credential, writes no event, and is refused
inside build or harvest sessions. Reading a missing local file creates nothing.

Repository instructions take precedence. With none running, follow the saved
preference or ask who should run it and offer to save the answer. For human
ownership, give startup instructions and wait. For agent ownership, start
`ab dispatch --web --plain --json` under the harness's managed background lifetime
and give the person its URL. Stop only a dispatcher this session started, only
when requested, using a clean stop with drain. Never adopt, restart, kill or manage
another session's process; a preference does not authorize takeover.

`ab web [--json]` is always allowed, even while a dispatcher exists: it serves a
read-only UI without acquiring a dispatcher lease. `ab dispatch --web` serves the
same UI, overview included, alongside dispatch, reading nothing for it while no
browser is connected; `--plain` keeps the URL on stdout and diagnostics on
stderr; a TTY dashboard keeps it on its top line. Both default to loopback. Serving beyond loopback has no access control;
see [operator surfaces](operator-surfaces.md) for binding and refresh details.
To find a UI that is already running, run `ab web status --json` instead of
starting another server.

---
title: "Operator surfaces"
group: "reference"
description: "Watch and act through the terminal, CLI, local stdio MCP, or Operator API with your operator agent."
label: "Operator surfaces"
order: 12
---

# Operator surfaces

## Responsibility

Operator surfaces are where you and your operator agent inspect tickets and builds, answer escalations, pause work and authorize merge. Autobuild never hosts or starts your agent; it runs anywhere.

## Shipped arrangements

### Terminal dashboard and local CLI

A local Store needs no dashboard credential:

<!-- seam-config:start -->
```toml
[tickets]
source = "file"
readyState = "ready"
```
<!-- seam-config:end -->

```sh
bun ab dispatch
bun ab builds
bun ab build status example-build --json
```

- Interactive `dispatch` shows the terminal dashboard.
- A shell-capable agent follows progress and acts through the CLI, including `bun ab watch` and `bun ab wait`.
- A standing CLI operator uses `bun ab watch --operator --json` after checking `bun ab repository status --json` for existing presence. It operates the builds the repository's dispatcher dispatches and adopts new ones.
- `bun ab watch` and `bun ab wait` exit 1 on a reducer incompatibility (`incompatible reducer …`) instead of retrying it; the operator aligns the CLI with the service (service first), then re-arms.
- Presence is advisory and allows multiple registrations. MCP repository status marks it `unavailable`, which is not evidence of absence. Termination attempts withdrawal; routine timeout/count re-arms keep the five-minute grace. SIGKILL and failed withdrawal rely on TTL expiry.
- Dashboard and API share one lifecycle vocabulary.

When a leaf with an open pull request waits on the PR but has no landing decision for its current candidate, `ab build status <slug>` prints a `landing: undecided — <reason>` line, and `--json` includes an optional `landingUndecided` string. The reason names what is holding the decision back:

- an open session, a pause, a terminal state, an open escalation, or a pending pause or abort request;
- a compatibility deferral;
- a failed dispatcher janitor attempt, with its message and next attempt time;
- a latest build pipeline configuration the dispatcher cannot read, even when the build's verification pin is still readable;
- no recorded base for the merge candidate.

If none of these apply, the line says no refusal is recorded and the dispatcher decides at its next janitor poll. Repository-wide forge deferrals appear in `ab repository status`. When a decision is recorded for the current candidate, the line and the field are no longer shown.

Status output reports each nonterminal build's slot state, by the rules the dispatcher admits work by ([slots](dispatcher.md#ready-work-becomes-a-build)):

| Surface | Text | JSON |
|---|---|---|
| `ab builds`, `ab build status` | `SLOT` column, `slot:` line | `slot` |
| `ab repository status` | `slots:` line after `capacity:` | `capacity.slots`, by slug |

- Values: `{"state":"held"}`, `{"state":"requested","request":…,"priority":"high"}` (`request` is `resume`, `reconcile`, `verification`, `reopen` or `propose`; `priority` is `urgent`, `high` or `low`, omitted for normal), or `{"state":"none"}`.
- `capacity.occupied` counts exactly the `held` entries. A requested build is a slot waiter.
- A missing value is unknown, from a server older than this field. It is never `none`, and text prints `unknown`. A `done` build reports no slot state.

### Status words

Every nonterminal build row on both dashboards, `ab builds` and `ab build status` shows one word from one closed vocabulary. The color says whether the build holds a slot; the word says why, and a short note says which case.

| Word | Color | Slot | Shown when |
|---|---|---|---|
| `RUNNING` | green | held | A runner is working. |
| `STARTING` | green | held | No runner works yet: a newly claimed build provisioning, a relaunch, spec publication, an upgrade drain, a suspended session. |
| `PAUSING` | green | held | A pause was requested and the runner is still stopping. |
| `ABORTING` | green | held | An abort was requested and the runner is still stopping. |
| `QUEUED` | teal | requested | Parked work waiting for admission. The note names the request (`resume`, `reconcile`, `verification`, `reopen`, `propose`) and marks urgent, high and low waiters. |
| `WAITING` | amber | none | A finished pipeline waiting for a merge decision (`merge decision`) or on hold (`on hold`), a ticket wait (`on <ids>`), or a `revise-spec` answer waiting for its revision (`spec revision`). |
| `MERGING` | amber | none | A finished pipeline with merge consent, waiting for merge gates or the forge, or a merged PR whose completion is pending (note `merged`). |
| `PAUSED` | amber | none | An acknowledged pause. |
| `COLLECTING` | amber | none | An integration build collecting child work. |
| `BLOCKED` | red | none | An open escalation, or a failed node verification waiting for a repair child. The note `done` marks a completed build with an open escalation, such as a post-landing audit or an escalation raised during abort cleanup; the row stays until `ab answer` acknowledges it. |
| `CLEANING` | dim | none | Abort cleanup. |

- Green means held: the active counter `<occupied>/<capacity>` counts the green rows.
- `PAUSING` and `ABORTING` appear only on a build that holds a slot. A build without one keeps its word until the pause or abort is acknowledged.
- A Harvest row never holds a slot: `HARVESTING` (teal) while it works, `PAUSED` or `SUSPENDED` (amber) while stopped, `ESCALATED` or `FAILED` (red) when it needs a human.
- `ab builds` prints the word and note in `STATUS`; JSON adds `statusWord` (`{word, tone, note?}`), while `status` stays the lifecycle status the filters select on.
- `ab builds` and `ab build status` color the word with its tone on an interactive terminal, and print it plain when piped or under `--json`.

A local CLI can use a remote Store:

<!-- seam-config:start -->
```toml
[store]
url = "https://builds.example.com"

[tickets]
source = "file"
readyState = "ready"
```
<!-- seam-config:end -->

`bun ab connect https://builds.example.com` approves the registered project and saves its credential outside the checkout; CI sets `AB_TOKEN` instead. It authorizes the project only, not forge or runtime access. See [Build store](build-store.md).

### Web UI (`ab web`)

```sh
bun ab web
```

- Read-only: it appends no event, takes no dispatcher lease and registers no operator presence.
- Binds `127.0.0.1` on a free port (`--port` picks one) and refuses requests whose Host is not loopback or the bound address.
- `--host <addr>` serves beyond loopback with no access control; `ab web` warns that anyone who can reach the port can read the repository's builds.
- `--json` prints one line, `{"url":"http://127.0.0.1:<port>/"}`, for agents that open or hand off the page.
- Stops cleanly on Ctrl-C, `SIGTERM` or `SIGHUP`.
- Reads nothing from the store while no browser is connected; open tabs share one refresh loop.
- While idle, each poll reads only the repository change position.
- A fresh process starts the overview from the build roster and the `doneEscalations` rollup. It reads each live build, each aborted build among the roster's 10 newest finished builds (to show aborts still cleaning up), and every done build with an open escalation, whatever its age. An older abort still cleaning up appears at its next change. Startup never scans history.
- A build change reads that build only, plus one roster read when a build starts, finishes or aborts. The overview never lists builds, and nothing reads event history.
- A remote store server too old to serve the roster, a compatible `doneEscalations` rollup, the changed-builds feed or the filtered listing fails the read with a typed error instead of falling back.
- Pages:
  - The overview (`/`) shows the dispatcher's mode, capacity, what needs attention, and active, queued and recently finished builds. Each row links to its build page.
  - A build page (`/builds/<slug>`) shows an active or queued build's ticket, phase, steps and attention. A done build with an open escalation keeps a full attention row and page, outside the newest-finished cap, until the question is answered. Any other recently finished build's page shows only its outcome, kind and completion time, because the roster keeps no finished tickets. Every build page ends with that build's timeline, including builds the overview does not list.
  - Analytics (`/analytics`) shows the Gantt of builds and the step-duration table; see [Timeline and analytics](#timeline-and-analytics).
  - Pages update live and offer no actions.
- Analytics and timelines are explicit reads from `/api/analytics` and `/api/builds/<slug>/timeline`, never polled:
  - A page fetches on load and on every filter, window or page change. For the same query, it fetches again only when the change position moves.
  - Every request reads the change position. When the position has moved, it also reads the changed-builds feed, and the builds the feed names leave the in-memory timeline cache.
  - An analytics answer that is not in memory reads one rollup value, one listing page and at most 25 saved timelines (only the builds not in memory).
  - A build timeline that is not in memory reads the build and its saved timeline.

`ab dispatch --web` and `ab dispatch --viewer --web` serve the same UI from the dispatcher or viewer process:

- `--port`, `--host` and `--json` work as for `ab web` and require `--web`; `--json` changes only the URL announcement line.
- A TTY keeps the terminal dashboard, which keeps the URL right-aligned on its top line in every view, viewer mode included. Under `--plain` or without a TTY, the web UI is the only presentation: stdout carries only the URL line, and warnings and diagnostics stay on stderr.
- Serves the same overview and build pages as `ab web`, at `ab web`'s refresh cadence, once the dispatcher's store is open.
- While no browser is connected, it adds no store reads to dispatch. While one is, open tabs share `ab web`'s bounded reads: rollups on start, changed builds only, the change position while idle.
- Analytics and build timelines work once the dispatcher's store is open, as explicit reads.
- Binds before the repository lease; a taken port fails dispatch before it claims anything.
- The URL keeps working across automatic runtime upgrades. Only the first generation announces it on stdout; a TTY dashboard keeps showing it on its top line, successors included. Ctrl-C closes it. `--once` is refused.
- Publishes the same runtime record as `ab web` (below), with `kind` `dispatch` or `viewer` and, for a supervised generation, its `launcherPid`. A successor writes its own record once it holds the pinned port; the predecessor removes its own as it retires. Origin-mode dispatch (`--repository`) publishes none.

#### Finding a running web UI (`ab web status`)

Each local web server (`ab web`, `ab dispatch --web`) keeps one record per serving process:

- Path: `<state root>/web/<pid>.json`. The state root is `.autobuild/` in the main checkout (linked worktrees share it), or the local `--store` directory.
- Fields: `url`, `host`, `port`, `pid`, `launcherPid` (`null` unless a launcher supervises the generation), `kind` (`web`, `dispatch` or `viewer`), `repo`, `startedAt`.
- Written atomically once the server is bound, before the URL is announced. A clean stop (Ctrl-C, `SIGTERM`, `SIGHUP`, lease yield, upgrade retirement) removes only that process's file.
- A failed write or removal warns on stderr and never stops serving. A crash leaves a stale file; readers skip it.
- Records never touch the BuildStore.

```sh
bun ab web status [--json] [--store <ref>]
```

- Reads Git metadata, `autobuild.toml` and the records only: no store reads, no network requests.
- `hostedUrl` is `<service URL>/?repo=<encoded repo>` when the selected store (`--store` > `AB_STORE` > `[store] url`) is an HTTP(S) URL, else `null`.
- `local` lists live servers: `dispatch`, then `viewer`, then `web`, newest first. Records of exited processes are skipped and pruned; malformed files are ignored.
- `mode` is `hosted` when `hostedUrl` is set, else `local`. `url` is `hostedUrl` in hosted mode, else the first local server's URL, else `null`.
- `--json` prints one object, `{"repo","mode","url","hostedUrl","local":[…records]}`, and exits 0 even when nothing is running.

### Local stdio MCP

For an agent with an MCP client but no convenient shell, configure the client to launch:

```sh
bun ab mcp
```

- **Scope.** Run from the connected project, or pass `--store` and `--repo` to constrain authority.
- **Lifetime.** Serves the operator tool registry over stdio; exits on client EOF. No daemon.
- **Phase refusal.** Refuses phase-session `AB_*` authority, including malformed tuples: repository-wide tools can't be narrowed to one phase.
- **Attribution.** Sessionless writes use the local user identity, like the CLI.

## Writing your own

There's no operator-surface plugin map. Build a client of the versioned, authenticated Operator API, or launch local stdio MCP.

- One registry defines tools, schemas, annotations and execution, keeping CLI, API and MCP at parity.
- Follow the API's request, version and authentication requirements; don't scrape dashboard markup.
- A new surface adds no pipeline phase and no embedded operator agent.

[Writing a plugin](plugin-authoring.md) covers infrastructure adapters.


### Forge cooldown admission and explicit recovery

Hosted repository event appends and atomic artifact deposits validate
`dispatcher.forge-degraded` and `forge.credential-limited` before any durable
mutation. The payload must match its event schema, with a finite ISO `resetAt` at most 24 hours after server time
(inclusive). Already-expired deadlines are accepted. Invalid or out-of-horizon
writes return `400 validation` (the remote adapter exposes `EventValidationError`);
the server never clamps or invents a provider reset. Historical decoding has no clock-relative restriction.

Build-runner and build-phase grants may POST only the kernel-authored
`forge.credential-limited` and `dispatcher.forge-degraded` repository facts
through the events route. Current runners and phase sessions record only
`forge.credential-limited` attention; the `dispatcher.forge-degraded` exception
remains for runners pinned to older releases. The
preceding `requireProject` check binds this exception to the exact repository
in the delegated claim. A hosted project identifies one repository. Delegates
cannot write recovery, deposits or other repository facts, regardless of the
actor claimed in an envelope.

An authorized operator can explicitly clear erroneous state through
`repository.forge_clear {repo, forge, reason}` or
`ab repository forge-clear --forge <name> --reason <text> [--json] [--store <ref>]`.
The reason is required and nonblank. The result contains the durable recovery
`event`, attributed to the authenticated human with normal `via` attribution.
Build and harvest delegates cannot invoke this operator mutation. CLI use
requires an operator outside build/harvest sessions. This is an override, not
proof of provider success. A clear appends once without reading history, even
when already healthy; later degradation wins by ordinary journal order.
Existing dispatcher/kernel automatic recovery and old payloads remain valid;
the recovered payload additionally accepts an optional nonblank `reason`.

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

## Timeline and analytics

The analytics page (`/analytics`) shows where build time goes. A window and two filters apply to both charts:

| Control | Choices |
|---|---|
| Window | 24 hours, 7 days (default), 30 days, all retained history (400 days) |
| Outcome | merged (default), all |
| Kind | leaf (default), node, all |

- **Gantt.** One row per build, coloured by phase and wait, 25 builds to a page, most recently active first. A page holds builds the store wrote to during the window, including writes that are not events, such as an artifact or a lease release. Newer and Older page through them.
- **Axis.** Clock aligns actual times across builds; from start aligns each build's start.
- **Rows.** A build expands into one row per segment. Hovering a segment, or focusing its bar, shows its step, round, build, start, end and duration.
- **Segments.** Repeated phase rounds stay separate segments, and parallel verify steps may overlap. Queued, ticket-wait, paused, escalated and awaiting-merge segments show waiting rather than execution. Open segments grow with the clock.
- **Step durations.** Steps in pipeline order, waits last. Per run shows the mean bar with P50, P90 and P99 markers; total time shows the summed time and its share. Totals reveal where work adds up; a slow run and a large total answer different questions.
- **Build timeline.** Each build page ends with the same chart for that build, expanded to its segments.

The window starts at UTC midnight of the first day it overlaps, the same day the step-duration rollup reads from.

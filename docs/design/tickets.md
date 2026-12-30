# Design: Ticket Primitives, Stdio Adapter Protocol, GitHub Issues & Linear Adapters

Product: [ADR 031](../decisions/031-multiple-directories.md) defines the coordination model. Ticket identity includes the source. Each terminal update applies to the recorded attempt on that source.

## Source-qualified coordination

Ticket commands accept the `ticket_ref` from JSON output for the ticket, parent and blocker. Decode each operand once against the selected source. Reject cross-source relationships before calling the adapter.

### Build completion and abort

Only the terminal decision updates the qualified ticket and releases its Build-held lease. Success marks the local projection done and records newly unblocked local tickets for intake. Abort resets only an in-progress projection to ready and suppresses immediate reannouncement. Preserve the upstream timestamp until a fresh projection arrives. Ticketless attempts skip these steps.

Resolve the recorded source and verify the current attempt before writing the adapter-local ID. Publish a fresh response and acknowledge its step in one fenced transaction. Retry done with bounded backoff and report abort reset failures as warnings. A crash after remote acceptance but before local acknowledgement can repeat the remote write. Committed Board effects run once.

Bind the adapter and its tracker namespace to a stable source identity. Qualify claims, ticket links, event cursors, caches and terminal writes by that identity plus canonical ticket ID. Two checkouts reading the same tracker must agree on the claim. Distinct trackers can both have ticket 25. Keep short IDs in unambiguous contexts and require a source when ambiguous. Route profile intake to the selected Project Lead inbox. The user starts the Build. In a checkout a separate intake responder may triage without inheriting the owner’s authority. Preserve adapter-local IDs on the wire.

Use the adapter kind and stable tracker namespace as the source ID. Local storage defaults to `local:board`. GitHub uses the lowercase `github.com/owner/repo` for a configured repo or recognized checkout origin. For Linear set `namespace` to the workspace identity. Autobuild adds the team key. Profiles require a namespace for command adapters and trackers with no configured identity. A single checkout without that information uses a legacy identity per adapter. Set a namespace before switching upstreams. Old external history binds once when opened with matching checkout configuration.

Use `--source <binding>` on ticket commands. An unqualified ID across sources requires a successful read of every distinct tracker and exactly one match. For lists, imports, creation and other operations without an ID, choose a tracker when more than one exists. Profile JSON includes `source_id` and single-ticket results include `ticket_ref`. The Markdown destination `ticket:ab1.<source-hex>.<id-hex>` encodes each UTF-8 component separately. Keep adapter IDs opaque on protocol v1. Neither `namespace` nor `project_lead` is an adapter option. See the [two-tracker example](../../skills/guide/references/cookbook.md#select-one-of-two-trackers).

A node groups subtickets. Parentage alone never creates a branch or selects a target. Each ticket has one channel, including when its work spans repos. Keep blockers, readiness and parent validation independent of Git. The single-repo skill can still select a parent integration branch. Only terminal Build handling updates the overall ticket. Intermediate PRs must not auto-close it.

---

Autobuild 2.0 treats **Ticket** concepts (lifecycle states, labels, priority, assignees, blockers, and integration trees) as first-class, storage-agnostic primitives in core, while delegating external tracker persistence and ingestion to out-of-process adapters over a line-delimited JSON-RPC 2.0 (`stdin`/`stdout`) bridge (see [ADR 008](../decisions/008-ticket-adapters.md) and [ADR 004](../decisions/004-implementation-stack.md)).

---

## 1. Canonical Ticket Primitives

Every ticket in Autobuild — whether stored locally in `.autobuild/board.db` (`source = "local"`) or backed by an external adapter (`source = "github"`, `source = "linear"` or `source = "command"`) — uses the same canonical model:

| Field | Type | Default / Semantics |
|---|---|---|
| `id` | `string` | Source-assigned canonical ID (e.g. `T-1` for `local`, `#42` for `github`, `ENG-42` for `linear`). Adapters normalize user inputs (e.g. `42`, `#42`, `gh#42` → `#42`; `42`, `eng-42` → `ENG-42`). |
| `title` | `string` | Short human-readable summary. |
| `body` | `string` | Free-form Markdown description (goal/context, scope/non-goals, concrete acceptance criteria / definition of done; software specifications are a common specialization — see `ab-tickets` and [ADR 026](../decisions/026-ticket-authoring-and-external-skill-discovery.md)). |
| `status` | `enum` | One of `triage`, `icebox`, `ready`, `in_progress`, `done`, `closed`. |
| `target_branch` | `string` | Target Git branch (defaults to repository `base_branch` when not overridden by the source/ticket). |
| `labels` | `string[]` | Ordinary user-visible labels (excludes adapter-internal managed labels such as state/priority/kind markers). |
| `priority` | `enum` | One of `urgent`, `high`, `normal`, `low` (default `normal`). |
| `assignees` | `string[]` | Deduplicated list of assigned user handles (empty by default). |
| `blocked_by` | `string[]` | Canonical IDs of prerequisite tickets blocking this ticket. |
| `blockers_resolved` | `bool` | `true` when every entry in `blocked_by` is resolved (`done`), `false` otherwise. |
| `unresolved_blockers` | `string[]` | Subset of `blocked_by` not yet resolved (may include foreign/cross-repo IDs on adapters that support them). |
| `kind` | `enum` | `work` (default — individual deliverable ticket) or `node` (composite parent ticket decomposing into children, optionally backed by integration branches). |
| `parent_id` | `string \| null` | Optional canonical ID of the `node` ticket that groups this ticket. |
| `external_url` | `string \| null` | Optional canonical web URL for external tracker tickets (e.g. GitHub issue HTML URL, Linear issue URL). |
| `created_at` | `string` (RFC 3339) | Creation timestamp. |
| `updated_at` | `string` (RFC 3339) | Last modification timestamp. |

### Lifecycle Status Semantics

- **`triage`**: Newly filed or reopened work awaiting grooming by the User / Director.
- **`icebox`**: Explicitly parked or deferred ideas kept out of active `triage` and `ready` queues until intentionally revived. `icebox` tickets do not inflate `triage`, `queued`, or `open` active-pipeline counts, and never trigger `#intake` Director wakes.
- **`ready`**: Groomed, actionable ticket eligible for intake and dispatch (subject to `ready_labels`, `ready_assignee`, and resolved blockers).
- **`in_progress`**: Claimed by an active Build (`ab build start` transitions `ready` → `in_progress`; `ab build abort` resets `in_progress` → `ready`).
- **`done`**: Delivered and merged (`ab merge approve` transitions the linked ticket → `done`). Resolves downstream blockers.
- **`closed`**: Cancelled, duplicate, or not planned. Never eligible for dispatch and never resolves a blocker.

### Ticket Authoring Guidance (`ab-tickets`)

Core treats `body` as opaque Markdown and never enforces domain-specific sections. Universal ticket-authoring guidance — goal and context, scope and non-goals, concrete independently verifiable acceptance criteria, metadata and linking discipline (`--blocked-by`, `kind = "node"`, `--parent`, `[<id>](ticket:<id>)`, `triage`/`icebox`/`ready`), and software specifications as a specialization — ships in the distributed non-role skill `ab-tickets` ([ADR 026](../decisions/026-ticket-authoring-and-external-skill-discovery.md)). Repositories encode their own ticket standards in `ab-tickets`'s `## Repository Customizations` section so both internal Autobuild roles and external coding agents follow the same rules.

### Auto-Applied Creation Labels (`create_labels`)

Repositories sharing a tracker between human-filed reports and Autobuild-filed tickets can configure `[tickets].create_labels` (e.g. `create_labels = ["autobuild"]`):

- **Where applied:** Every ticket created through Autobuild (`ab ticket create` / `Service::ticket_create`).
- **Union semantics:** Explicit `--labels` passed to `ab ticket create` are preserved and unioned with `create_labels` (deduplicated case-insensitively); neither replaces the other.
- **Not a ready gate by itself:** `create_labels` are ordinary labels and only satisfy `ready_labels` if listed in both. When pairing `create_labels = ["autobuild"]` with `github`, teams should set `ready_labels` explicitly (`[]` to remove the label gate, or a distinct readiness label such as `["autobuild-ready"]`) if they do not want every Autobuild-created ticket to pass `ready_labels` automatically.
- **Validation:** Blank or whitespace-padded entries fail config validation. Adapters additionally refuse reserved managed label names (e.g., `autobuild:*`, `priority:*`, `node` on `github`; `node` on `linear`).

### Tracker Scope (`scope_label`)

A tracker can hold more issues than Autobuild should manage: human-filed reports, another tool's work, or a second Autobuild install (e.g. a 1.x dispatcher) sharing the same repository. `[tickets].scope_label` names one label that marks the subset of the tracker that belongs to this Autobuild install.

- **Defaults & opt-out:**
  - With `source = "github"`, `scope_label` **defaults to `"autobuild"`** when omitted, matching Autobuild 1.x's convention that Autobuild-managed GitHub issues carry the `autobuild` label so unrelated human issues do not flood `triage` and nominal 1.x → 2.0 GitHub upgrades work seamlessly. Set `scope_label = ""` explicitly to opt out to unscoped (whole-repository) mode.
  - With `source = "linear"`, `scope_label` defaults to unset (`None`): `[tickets.linear].team_key` already bounds the tracker, and 1.x's Linear source managed the whole team, so a nominal 1.x → 2.0 Linear upgrade keeps seeing every team issue. An explicit non-empty value is honoured fully (§6.4).
  - With `source = "local"`, `scope_label` defaults to unset (`None`) and is ignored with a warning if set (every local ticket is already Autobuild's).
  - With `source = "command"`, `scope_label` defaults to unset (`None`) and is forwarded only when explicitly configured to a non-empty string.
- **Visibility:** External adapters list, mirror, watch and announce only issues carrying the scope label. An out-of-scope issue does not exist for Autobuild: `ticket.get` / `ab ticket show` answer `-32001` (`not_found`), and it never reaches `#intake`. The GitHub and Linear adapters filter server-side (§5.2, §6.4).
- **Entering and leaving scope:** A human adds the label on the tracker to bring an issue in; the next poll upserts it. An issue that loses the label is removed with reason `out_of_scope`, handled like a transfer. Autobuild never adds the scope label to existing issues on its own (there is no bulk adoption).
- **Applied on create, preserved on update:** Every ticket created through Autobuild gets the scope label in addition to `create_labels`, so Autobuild-filed tickets are always in scope. It is a managed label: hidden from visible `labels`, kept across every write (including closes and heals), and dropped as redundant if named in explicit `--labels`.
- **Relations may cross scope:** A blocker or parent outside the scope still counts by its own state (an open out-of-scope blocker keeps its dependent blocked; a closed-completed one resolves it). Such issues are read for that purpose only and are never mirrored, listed, healed or promoted. "Read for that purpose only" governs relation *resolution*: an in-scope ticket may still be given, or lose, an out-of-scope blocker or parent (`--blocked-by`, `ab ticket block` / `unblock`, `--parent`), since those writes go through the in-scope child's `dependencies` endpoint or the parent's `sub_issues` endpoint (on Linear, a `blocks` relation or the child's `parentId`) and change neither the out-of-scope issue's labels nor its state.
- **State labels are unaffected:** Two installs with disjoint scope labels can share the same `autobuild:<state>` labels, since each only sees its own issues.
- **Validation:** When non-empty, `scope_label` must be trimmed, at most 50 characters, with no `,` or control characters. An explicit empty string `""` opts out of scoping (resolves to `None`). A whitespace-only string (e.g. `"  "`) is a validation error. With `source = "github"`, a non-empty `scope_label` follows the same reserved-name rules as `create_labels` (no `autobuild:` or `priority:` prefix, not `node`); with `source = "linear"` it must not be `node` in any case. Listing the effective `scope_label` in `ready_labels` is a warning (always satisfied). With `source = "local"` a non-empty `scope_label` is ignored with a warning. `ticket.validate` warns when the label does not exist on the repository yet; the first create makes it.
- **Adapter contract:** Core passes the effective `scope_label` in the `initialize` config (omitted when unset or opted out via `""`) and requires the adapter to advertise `capabilities.scope: true`. If a non-empty `scope_label` is active and the adapter does not advertise it (e.g. an older third-party adapter that ignores the unknown key), core refuses to use the adapter with an error naming the missing capability, rather than letting it manage the whole tracker.

---

## 2. Configuration (`[tickets]` in `autobuild.toml`)

```toml
[tickets]
source = "local"                 # "local" (default) | "github" | "linear" | "command"
# command = ["my-adapter"]       # required when source = "command"; optional override for "github" / "linear"
# scope_label = "autobuild"      # default "autobuild" on github ("" opts out to whole repo); unset on local/linear/command
create_labels = []               # labels auto-applied to every ticket created by Autobuild
ready_labels = []                # optional readiness gate (all listed labels required for intake)
# create_assignee = "me"         # optional default assignee on Autobuild-created tickets
# ready_assignee = "me"          # optional assignee filter for ready intake
intake_wake = true               # whether newly ready intake events auto-wake reactive Director
poll_interval_seconds = 30       # hint passed to polling adapters (github, linear)

[tickets.github]
# repo = "owner/name"            # optional; defaults to parsing git remote `origin`
# state_labels = { icebox = "icebox", ready = "ready", in_progress = "in-progress" }

[tickets.linear]
# team_key = "ENG"               # required when source = "linear"; ids read ENG-42
# state_map = { in_progress = "Doing", icebox = "backlog" }  # optional; a state name or a state type per status
```

### Configuration Rules & Validation
- Omitting `[tickets]` defaults to `source = "local"`, zero subprocesses, and exact backward compatibility with existing 2.0 repos.
- `source = "command"` requires a non-empty `command` array (`command[0]` executable + args).
- `source = "github"` / `source = "linear"` resolve the companion `ab-tickets-github` / `ab-tickets-linear` binary in the same directory as the running `ab` binary first, then on `PATH` (unless `command` overrides it).
- `source = "linear"` reads its credential from `LINEAR_API_KEY` in the adapter's environment (a Linear personal API key, §6.1). It is never stored in `autobuild.toml`; `ab doctor` warns (`runners.linear_api_key`) when it is unset.
- `poll_interval_seconds` must be `>= 5` (validated in `Config::validate`).
- Personal keys `ready_assignee`, `create_assignee`, `intake_wake` and `poll_interval_seconds` may be overridden per checkout in `.autobuild/local.toml`; every other `[tickets]` key is restricted to the [selected primary configuration](setup.md) ([`runtime.md`](runtime.md) §6 "Local Overrides").
- `create_labels` and `ready_labels` entries must be non-empty and trimmed (`entry == entry.trim()`).
- `scope_label` (§1, Tracker Scope) defaults to `"autobuild"` when `source = "github"` and is unset (`None`) on `local` / `linear` / `command`. Setting `scope_label = ""` explicitly disables scoping (`None`). Any non-empty value must be trimmed, at most 50 characters and free of `,` and control characters (whitespace-only strings fail validation). Core checks this format for every source (`Config::validate`); the adapter checks it again together with its reserved names (`ab-tickets-github`: no `autobuild:` / `priority:` prefix, not `node`; `ab-tickets-linear`: not `node`), and a violation there is a configuration error that blocks every operation (§5, §6), so a bad scope never falls back to managing the whole tracker. Config warnings (shown by `ab doctor`, the CLI, `ab up`, and `ab ticket validate`): non-empty `scope_label` with `source = "local"` is ignored; effective `scope_label` also listed in `ready_labels` (case-insensitive) is always satisfied.
- `[tickets.github].repo` must match `owner/name` (owner `[A-Za-z0-9-]+`, name `[A-Za-z0-9._-]+`, not `.`/`..`, optional `.git`); errors name the key and the problem but never echo the value. The grammar is shared with `ab-github` via `ab_ticket_protocol::repo_slug`.
- `[tickets.github].state_labels` (validated by `ab-tickets-github`, surfaced through `initialize` warnings and `ticket.validate`):
  - Keys must be `icebox`, `ready` or `in_progress`; any other key is an error.
  - Values are trimmed **suffixes** resolved to `autobuild:<value>` (`ready = "go"` → `autobuild:go`). A value already starting with `autobuild:` (case-insensitive) is accepted as the full label name for compatibility.
  - Each resolved name must have a nonempty suffix, be at most 50 characters (GitHub's label limit), contain no `,` or control characters, and be distinct from the others (case-insensitive).
  - Defaults: `autobuild:icebox`, `autobuild:ready`, `autobuild:in-progress`.
- With `source = "github"`, `create_labels` / `ready_labels` entries carrying the reserved `autobuild:` prefix or a `priority:` prefix (both case-insensitive), or naming `node` in any case, are configuration errors.
- With `source = "github"`, `create_assignee` / `ready_assignee` must be `me` or a syntactically valid GitHub login (1–39 ASCII letters, digits or hyphens, not starting with a hyphen); anything else is a configuration error.
- `[tickets.linear].team_key` is required when `source = "linear"`: non-empty, trimmed, ASCII alphanumeric, at most 10 characters (permissive; Linear owns the real rule). The adapter uppercases it. A missing key names the 1.x move: "tickets.linear.team_key is required when tickets.source = "linear" (1.x `tickets.teamKey` moved to `[tickets.linear].team_key`)".
- `[tickets.linear].state_map`:
  - Keys must be the six canonical statuses (`triage`, `icebox`, `ready`, `in_progress`, `done`, `closed`); any other key is an error.
  - Values must be non-empty and trimmed (checked by core).
  - The adapter resolves each value against the team's workflow states (§6.2): a state **name** (case-insensitive), or else one of the six Linear state types (`triage`, `backlog`, `unstarted`, `started`, `completed`, `canceled`). A value naming no state, or two statuses resolving to one state, is a configuration error.
- With `source = "linear"`, `scope_label`, `create_labels` and `ready_labels` entries naming `node` in any case are configuration errors. There are no `autobuild:` / `priority:` reservations: state and priority are native Linear fields.
- With `source = "linear"`, a `ready_assignee` containing `@` is a configuration error (core): "Linear matches `ready_assignee` against display names; use `me` or the user's Linear display name (1.x `readyAssignee` emails no longer apply)". `create_assignee` only needs to be non-empty and trimmed (a display name or an email, §6.5).
- `ready_assignee` is compared case-insensitively against mirrored `assignees` handles during core ready-eligibility checks. `ready_assignee = "me"` is resolved to the adapter's `InitializeResult.authenticated_user` (§3.1) into a single **effective `TicketsConfig`** that both the Service adapter path (CLI `ticket list` / `show`) and the Supervisor watch loop (`#intake` eligibility) use, so the CLI and the watch always agree on what is ready. A literal handle is used as-is. With `source = "local"` there is no adapter identity: `ready_assignee` (including `me`) is matched literally against local assignee handles.
- Unknown-key warnings (`config_warnings_from_bytes`) recognize `[tickets]`, `[tickets.github]` and `[tickets.linear]` and emit targeted 1.x → 2.0 migration hints for camelCase 1.x keys (`createLabels` → `create_labels`, `readyLabels` → `ready_labels`, `readyAssignee` → `ready_assignee`, `createAssignee` → `create_assignee`, `teamKey` → `[tickets.linear].team_key`, `readyState` / `claimedState` / `doneState` / `triageState` / `proposalState` → canonical 2.0 statuses, `[tickets.github].state_labels` or `[tickets.linear].state_map`, `backlogState` → `[tickets.linear].state_map.icebox`, `rejectedState` → `[tickets.linear].state_map.closed`).
- 1.x ticket sources: `tickets.source = "file"` and `"hosted"` are errors with migration hints; `"linear"` is a supported 2.0 source.

---

## 3. Out-of-Process Stdio NDJSON Adapter Protocol

Autobuild core communicates with external ticket adapters over **line-delimited JSON-RPC 2.0 (NDJSON)** on `stdin` (core → adapter) and `stdout` (adapter → core). Each JSON message is a single UTF-8 line terminated by `\n`. `stderr` is reserved for human-readable adapter logs captured by the supervisor log sink or surfaced on CLI errors.

- **Line-size cap & oversized-line recovery:** NDJSON messages are bounded by `MAX_NDJSON_LINE_BYTES` (**64 MiB**). Full `event.snapshot` payloads must fit within this cap. In streaming watch mode, if an adapter emits a line exceeding 64 MiB, core drains and discards bytes through the next `\n` (or EOF), logs a deduplicated `ProtocolError`, and keeps the watch session alive on the next line. Short-lived CLI RPCs fail cleanly and terminate the child on oversized lines.
- **Lenient additive decoding:** Core protocol deserialization ignores unknown JSON fields (never `deny_unknown_fields`) and defaults omitted optional/collection fields (such as `diagnostics`, `warnings`, `errors`, `labels`, `assignees`, `blocked_by`, `priority`, `kind`, and `blockers_resolved`) so minimal spec-shaped payloads and future additive protocol extensions decode cleanly.
- **Clean exit on `stdin` EOF:** Every adapter process (short-lived CLI RPC and watch mode alike) is spawned in its own process group on Unix (`process_group(0)`) so terminal `SIGINT`/`SIGHUP` signals do not race the graceful `watch.stop` + `shutdown` sequence. Because orphaned adapter children only receive `stdin` EOF if `ab` is `SIGKILL`ed or crashes, adapters **MUST** exit cleanly when `stdin` reaches EOF.
- **Bounded teardown:** Every host → adapter `stdin` write (requests, `watch.stop`, `shutdown`) is bounded by the RPC/shutdown deadline, so an adapter that stops reading its input (filling the pipe buffer) surfaces a timeout instead of hanging the caller. On teardown core waits a short grace period for the adapter to exit, then kills the adapter's **entire process group** (also when the leader already exited) so descendants that inherited `stdout`/`stderr` cannot keep the pipes — and therefore `ab ticket ...`, Supervisor shutdown, or hot-reload — blocked. Joining the host's pipe reader threads is likewise time-bounded. Adapters must not rely on background descendants outliving the adapter process. Process-group cleanup has a single owner (the RPC session or the watch handle's stop): exit is only *observed* with `waitid(..., WNOWAIT)` (e.g. when the watch dispatcher reports `Disconnected`), which leaves the adapter leader an unreaped zombie so its PID — and therefore the adapter's PGID — cannot be recycled however late teardown runs. Teardown kills the group while the leader is still unreaped, then reaps it exactly once; after the reap the cached PID/PGID is never signalled again. When an adapter exits early during a short-lived RPC or watch startup — surfacing as stdout EOF, or as a request write (including `initialize`) failing with `EPIPE` — the CLI/startup error carries the adapter's stderr tail, captured after process-group teardown and the bounded reader-thread joins rather than at the moment of failure; because those joins are time-bounded (a drainer held open by an escaped descendant is detached), the tail is whatever the drainer had read by then.
- **Environment isolation:** Adapter children never inherit any `AB_*` environment variable from the host process (`AB_REPO_ROOT`, `AB_BUILD`, `AB_ACTOR`, `AB_ROLE`, `AB_TURN_ID`, `AB_BUILD_BRANCH`, `AB_TARGET_BRANCH`, or any future `AB_*` key). The repository root, base branch, and configuration are delivered exclusively via `initialize`; inheriting a specialist turn's context could otherwise make an adapter (or an `ab` invocation it makes) resolve a different repository's board.

### 3.1 Handshake & Capabilities (`initialize`)

Immediately after spawning the adapter, core sends:

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "initialize",
  "params": {
    "protocol_version": 1,
    "repo_root": "/path/to/repo",
    "base_branch": "main-v2",
    "config": {
      "scope_label": "autobuild",
      "create_labels": ["autobuild"],
      "ready_labels": [],
      "create_assignee": null,
      "ready_assignee": null,
      "poll_interval_seconds": 30,
      "adapter": { "repo": "owner/name" }
    }
  }
}
```

The adapter validates its config and replies:

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "result": {
    "protocol_version": 1,
    "name": "github",
    "version": "0.1.0",
    "capabilities": {
      "watch": true,
      "priority": true,
      "assignees": true,
      "blockers": true,
      "integration_tree": true,
      "scope": true,
      "validate": true,
      "search": true
    },
    "warnings": [],
    "authenticated_user": "octocat"
  }
}
```

`authenticated_user` is present only when `config.ready_assignee` is `"me"` (see *Handshake identity resolution* below).

- **Capability enforcement:** If a caller requests a mutating operation requiring an unsupported capability (e.g., setting `--assignees` or `--parent` on an adapter that declares `assignees: false` or `integration_tree: false`), Autobuild core rejects the request cleanly with an error naming the adapter before mutating anything.
- **Search capability (`search`):** `ab ticket search` requires `capabilities.search`. Core checks it right after `initialize`, before any `ticket.search` RPC, and refuses with an actionable error naming the adapter (`ticket adapter `<name>` does not support capability `search` …; upgrade the adapter, or use `ab ticket list --all` and filter`). An adapter that advertises `search` but answers `-32601` gets the same error instead of a raw method-not-found. Older adapters that omit the field decode as `search: false`.
- **Graceful validation degradation (`validate: false`):** If an adapter declares `capabilities.validate = false`, `ab ticket validate` and `ab doctor` (and its deprecated alias `ab init --validate`) skip the `ticket.validate` RPC after a successful `initialize` handshake and return `ok: true` alongside an actionable warning noting that deep validation is unsupported.
- **Handshake identity resolution (external adapters):** `InitializeResult` carries an optional, additive `authenticated_user: Option<String>` (absent decodes as `None` under lenient additive decoding, so older adapters stay compatible). An adapter fills it only when `ready_assignee` is `"me"`, with the login it resolved for its credential (the GitHub adapter uses its memoized `GET /user`; the Linear adapter its memoized `viewer.displayName`). Core substitutes it for `"me"` in the effective `TicketsConfig` (§2). If `ready_assignee = "me"` and the adapter returns no `authenticated_user`, `initialize` fails with an actionable error asking for a literal login. Core never compares the unresolved `"me"` sentinel against assignees: the effective config records that it was resolved, so an authenticated login that is itself `me` is matched like any other login. The check runs right after `initialize`, before any operation RPC (so an unresolved `me` never reaches a write) and before `watch.start` (the watch logs the failure and retries with backoff). With `source = "local"` there is no adapter identity; `ready_assignee` (including `me`) is matched literally.

### 3.2 Request / Response RPC Methods (Core → Adapter)

| Method | Params | Result |
|---|---|---|
| `initialize` | `{ protocol_version, repo_root, base_branch, config }` | `{ protocol_version, name, version, capabilities, warnings, authenticated_user? }` |
| `ticket.list` | `{ status?: string, include_closed?: bool }` | `{ tickets: Ticket[], diagnostics: string[] }` |
| `ticket.search` | `{ query: string, status?: string, limit?: u32 }` | `{ tickets: Ticket[], diagnostics: string[] }` |
| `ticket.get` | `{ id: string }` | `{ ticket: Ticket \| null, diagnostics: string[], resolved_id?: string }` |
| `ticket.create` | `{ title, body, status, target_branch?, labels?, priority?, assignees?, blocked_by?, kind?, parent_id? }` | `{ ticket: Ticket, diagnostics: string[] }` |
| `ticket.update` | `{ id, title?, body?, status?, target_branch?, labels?, priority?, assignees?, kind?, parent_id? }` (explicit `null` clears nullable fields such as `parent_id`) | `{ ticket: Ticket, diagnostics: string[] }` |
| `ticket.add_blocker` | `{ id: string, blocker_id: string }` | `{ ticket: Ticket }` |
| `ticket.remove_blocker` | `{ id: string, blocker_id: string }` | `{ ticket: Ticket }` |
| `ticket.validate` | `{}` | `{ ok: bool, errors: string[], warnings: string[] }` |
| `watch.start` | `{}` | `{ watching: true }` |
| `watch.stop` | `{}` | `{ watching: false }` |
| `shutdown` | `{}` | `{ ok: true }` |

**Standard Error Codes:**
- `-32001`: `not_found` (unknown ticket ID)
- `-32002`: `invalid_input` (malformed ID, reserved label, cycle in integration tree, unknown assignee)
- `-32003`: `unsupported_capability` (adapter does not implement requested primitive)
- `-32004`: `auth_or_permission` (missing credential, insufficient repo role, silently dropped labels/assignees)
- `-32005`: `rate_limited` (includes `data.retry_after_seconds` when known)
- `-32006`: `upstream_error` (transient network / 5xx error)

**`ticket.search` semantics:** query semantics are adapter-defined. Each adapter passes `query` to its backend's native search, so which fields match, how terms combine, and whether qualifiers or negation are supported vary by adapter. For example, the GitHub adapter uses GitHub Issue Search syntax (§5.7) and the Linear adapter Linear's full-text `searchIssues` (§6.9). The id/title/body/labels AND-substring contract belongs only to the local source, which core searches directly in the Board without this RPC (§7). Callers that need portable results should use plain words. The rest of the contract is shared by every adapter. An absent `status` means every status, including `done` and `closed` (finding closed duplicates is the point). An absent `limit` means 30; adapters clamp `limit` to 1–100. Result order is adapter-defined: most relevant or most recently updated first. Core sends `ticket.search` only to adapters that advertise `capabilities.search` (§3.1). There are no pagination cursors.

**`ticket.add_blocker` idempotency:** adding an edge that already exists must be a no-op that returns the ticket, not an error. The local source and the GitHub and Linear adapters (§5.4, §6.5) already behave this way, and `ab ticket import` relies on it to resume an import that stopped between attaching a deferred blocker and recording it (§7.1).

**`ticket.get` `resolved_id`:** optional and adapter-owned: the canonical ID the adapter parsed the requested `id` to (for example `5` → `#5`). It may be present when `ticket` is `null` (missing issue, pull request) so core can name the canonical ID in not-found messages. Core treats it as opaque display text and never normalizes IDs itself; when it is absent, or the adapter answers `-32001`, core shows the ID as typed.

### 3.3 Streaming Push Notifications (Adapter → Core)

While watching (`watch.start` active), the adapter pushes JSON-RPC notifications (no `id` field) on `stdout`:

- **`event.snapshot`**: `{ tickets: Ticket[], diagnostics?: string[] }`
  - Emitted after initial sync (and optionally on periodic reconciliation) so core can reconcile its local mirror cleanly. Snapshots are authoritative for `source != 'local'` rows: mirrored rows absent from the snapshot are pruned unless referenced by `builds.ticket_id`, in which case their `ticket_intake_announcements` row is cleared and open rows (`triage`/`icebox`/`ready`) are marked `closed` while preserving their existing `updated_at` (`in_progress`, `done`, and `closed` rows are left untouched). Existing `source = 'local'` rows are never overwritten or pruned. Snapshot entries that fail validation (e.g. an unknown `status`, `priority`, or `kind`) are skipped and logged exactly like an invalid `event.ticket_upserted`, but their IDs still count as present: an invalid entry never prunes, closes, or otherwise modifies the ticket's existing mirrored row.
- **`event.ticket_upserted`**: `{ ticket: Ticket }`
  - Emitted whenever a ticket is created or changed upstream.
- **`event.ticket_removed`**: `{ id: string, reason?: string }`
  - Emitted when a ticket is deleted, transferred, moved out of the tracker scope (reason `out_of_scope`, §1), or quarantined (e.g., malformed multi-state labels). Core handles every reason the same way. Applies the same `source = 'local'` protection and FK-pinned `closed` handling (preserving `updated_at`) as snapshot pruning.
- **`event.diagnostic`**: `{ level: "info" | "warn" | "error", code: string, message: string }`
  - Emitted for operational issues (malformed labels, stale reopen past timeline window, unassigned ready issues under `ready_assignee`, rate-limit cooldown entered/cleared). `ab-tickets-github` uses these codes (§5.5): `quarantined`, `reopen_undecidable`, `omitted`, `ready_unassigned`, `closed_state`, `poll_failed`, `snapshot_too_large` (warn; `poll_failed` is `error` for auth/configuration failures), `rate_limited` (warn) and `rate_limit_cleared` (info). `ab-tickets-linear` uses (§6.6): `poll_failed` (warn; `error` for auth/configuration failures), `omitted`, `ready_unassigned`, `snapshot_too_large` (warn), `rate_limited` (warn) and `rate_limit_cleared` (info).

A notification that fails protocol decoding is logged as a watch protocol error and skipped; the session continues. The error names the event method and, when available, the ticket ID (`event.ticket_upserted` / `event.ticket_removed`) or the failing entry index and ID (`event.snapshot`; any undecodable entry rejects the whole snapshot). The quoted ID has control characters stripped and is capped at 120 characters; the rest of the message is the decoder's text and may quote other adapter-supplied strings. This decode step is separate from the mirror's semantic validation above (unknown `status`/`priority`/`kind`), which skips individual entries.

Because push delivery is strictly decoupled from how events are discovered, a polling adapter (GitHub Issues and Linear today) and a future webhook/server-pushed adapter use the exact same protocol.

### 3.4 Process Lifecycle Modes

1. **Daemon watch mode (`ab up` Supervisor):**
   - When `[tickets].source != "local"`, `Supervisor` spawns a dedicated background thread supervising the adapter process: `initialize` → `watch.start` → read `stdout` notifications continuously.
   - On unexpected exit, logs stderr tail to the supervisor log sink and restarts with exponential backoff (`2s`, `4s`, `8s`, ..., capped at `60s`).
   - On `autobuild.toml` `[tickets]` hot-reload or clean shutdown, sends `watch.stop` + `shutdown` (graceful timeout, then kill).
   - The `initialize` / `watch.start` handshake is stop-aware (100ms slices). A shutdown or hot-reload during a hung handshake abandons it, then kills and reaps the adapter's process group, typically within about 2s, instead of waiting out the 30s RPC timeout. The stop is not counted as a startup failure. During `ab up` shutdown this teardown overlaps the turn TERM grace and never defers turn SIGKILL escalation ([`runtime.md`](runtime.md) §Graceful shutdown).
2. **CLI / Service command mode (`ab ticket ...`, `ab build start`, `ab merge approve`, `ab build abort`, `ab doctor`):**
   - Spawns a short-lived adapter invocation (`initialize` → single RPC → `shutdown`), applies a bounded timeout, and writes the returned canonical `Ticket` through to the local `.autobuild/board.db` mirror immediately so the TUI reflects CLI mutations without waiting for the next watch event.
   - **Timeouts:** one shared **30s** session deadline (`DEFAULT_RPC_TIMEOUT`). It starts once the adapter is spawned and covers `initialize` **and** the operation; each RPC does not get a fresh 30s.
     - **`ticket.list`** is the exception. `initialize` stays within the 30s session deadline. The `ticket.list` RPC then gets its own deadline, `LIST_RPC_TIMEOUT` = **300s**, taken when the list call starts and covering both the request write and the response wait. It is a hang guard, not a performance budget: a listing is read-only, stays stop-aware (Ctrl-C), and the GitHub adapter caps it at 100 pages, but paging a very large repository can pass 30s.
     - Teardown (the `shutdown` grace, then a process-group kill) is unchanged by the list bound. The same structure as `pr.merge` in [`forge.md`](forge.md) §4.5.

---

## 4. Local Board Mirror, `#intake` Routing & Lifecycle Sync

### 4.1 SQLite Mirror Schema (`.autobuild/board.db`)

The `tickets` table is migrated online (in a `BEGIN IMMEDIATE` transaction preserving existing rows and `builds.ticket_id` foreign keys) to support `icebox` and canonical primitive columns:

- `status CHECK (status IN ('triage', 'icebox', 'ready', 'in_progress', 'done', 'closed'))`
- Additive columns with backward-compatible defaults:
  - `labels_json TEXT NOT NULL DEFAULT '[]'`
  - `priority TEXT NOT NULL DEFAULT 'normal' CHECK (priority IN ('urgent', 'high', 'normal', 'low'))`
  - `assignees_json TEXT NOT NULL DEFAULT '[]'`
  - `blocked_by_json TEXT NOT NULL DEFAULT '[]'`
  - `blockers_resolved INTEGER NOT NULL DEFAULT 1`
  - `unresolved_blockers_json TEXT NOT NULL DEFAULT '[]'`
  - `kind TEXT NOT NULL DEFAULT 'work' CHECK (kind IN ('work', 'node'))`
  - `parent_id TEXT`
  - `external_url TEXT`
  - `source TEXT NOT NULL DEFAULT 'local'`

For `source = "local"`, `Board` computes `blockers_resolved` / `unresolved_blockers` directly from referenced `tickets` rows and validates cycles/node rules inside SQLite transactions. For external adapters, `Board::upsert_mirrored_ticket` stores the adapter's authoritative projection verbatim (always using `ON CONFLICT(id) DO UPDATE`, never `INSERT OR REPLACE`, so foreign-key cascades never clear `ticket_intake_announcements`).

- **Intake deduplication table (`ticket_intake_announcements`):** Stores `(ticket_id TEXT PRIMARY KEY REFERENCES tickets(id) ON DELETE CASCADE, announced_at TEXT NOT NULL)` to track whether an `#intake` notice has been posted for a ticket's current `ready` cycle across restarts and repeated snapshots. On first migration adding the table, existing unblocked, unleased `status = 'ready'` tickets are backfilled so pre-upgrade tickets are never re-announced on edits or initial snapshots.
- **Stale-event protection & adapter timestamp isolation:** Watch events (`event.snapshot`, `event.ticket_upserted`) and read write-throughs (`ticket_list`, `ticket_show`, `ticket_search`) parse RFC 3339 `updated_at` timestamps as UTC instants and skip incoming projections strictly older (`<`) than the stored mirrored row (`skipped_stale`), while still counting stale IDs as present during snapshot reconciliation so they are never pruned. Build lifecycle mutations (`create_build`, `mark_build_merged_with_unblocked`, `abort_build`) and FK-pinned `closed` transitions never overwrite `updated_at` on `source != 'local'` rows with local wall-clock time so clock skew cannot poison stale-event comparisons. Additionally, an incoming `in_progress` event whose timestamp equals (`==`) a mirrored `ready` row on a ticket with an aborted build and no active build/lease is skipped as stale so an in-flight poll racing `abort_build` cannot overwrite `ready` or clear abort suppression (without switching the general `<` rule to `<=`).

### 4.2 Build Lifecycle Synchronization

| Autobuild Action | Ticket Transition |
|---|---|
| `ab build start <id>` | Fetches fresh ticket from adapter (normalizing ID and failing with an explicit mixed-source error if the ID only exists as a leftover `source = 'local'` row), mirrors into `board.db`, refuses if the fresh ticket has unresolved blockers (naming them) unless `--ignore-blockers` is passed, which is recorded in the build's start post ([ADR 016](../decisions/016-director-queue-and-health-check.md)), acquires `ticket:<id>` lease, creates worktree, and transitions ticket status → `in_progress`. Definitive RPC failures roll back worktree, branch, and lease cleanly; ambiguous timeout/transport failures attempt a short-timeout best-effort revert to the pre-start status before rollback and surface any revert warning clearly. |
| `ab merge approve <slug>` / `ab merge complete <slug>` / `event.pr_merged` | Every landing route marks the linked ticket `done` in the `ticket` step of the shared durable finalization ([`design/forge.md`](forge.md) §5.1). The step runs after the Build is committed `merged` and transitions the ticket via the adapter, mirroring the result. Any adapter failure never fails or rolls back the landed merge. It is retried with backoff (3 attempts; CLI runs exhaust them inline), recorded in `MergeApproveResponse.warnings` (serialized in JSON and printed to CLI stderr), and posted as a system warning to `#merges`. |
| `ab build abort <slug>` | After Build is marked `aborted` and mirrored status resets `in_progress` → `ready` (preserving adapter `updated_at` and suppressing `#intake` re-announcement), resets the linked ticket → `ready` via the adapter and mirrors the result. Any adapter failure is recorded in `BuildAbortResponse.warnings` without failing the committed abort. |

When an external source is active, `Supervisor`'s reactive Director ready-ticket prompt filters out leftover `source = 'local'` rows so stale local tickets are not proposed for dispatch under an external tracker.

### 4.3 `#intake` Notifications & Reactive Director Wakes

When a ticket transitions into eligible **`ready`** state (either via `ab ticket create/update/unblock`, `ab merge approve` unblocking a downstream local ticket, or via an adapter-pushed `event.snapshot` / `event.ticket_upserted`):

- **Eligibility check:** `status == "ready"`, carries every label in `[tickets].ready_labels` (case-insensitive; for external sources an entry equal to `scope_label` is always satisfied, since every in-scope ticket carries it but adapters hide it from visible `labels`), matches the effective `ready_assignee` (case-insensitive; for external sources `me` is resolved per §3.1) if configured, has `blockers_resolved == true`, and does not already hold an active `ticket:<id>` build lease.
- **Deduplication & ready-cycle rules:** Core atomically reconciles `ticket_intake_announcements` inside the same `BEGIN IMMEDIATE` transaction as the `#intake` post so restarts, snapshots, and edits to already-eligible `ready` tickets never spam `#intake`:
  - Becoming ineligible (leaving `ready`, losing required labels/assignee, becoming blocked, or acquiring a `ticket:<id>` lease) deletes the announcement row so the next eligible `ready` cycle announces once.
  - Transitioning from an ineligible field state to an eligible field state always clears any stale backfill or abort-suppression row before `INSERT OR IGNORE`, ensuring tickets that later gain required `ready_labels`/`ready_assignee` still announce once.
  - **Read write-throughs (`ab ticket list` / `ab ticket show` / `ab ticket search`) never post** to `#intake` (the `ab up` watch owns announcements), but they apply the same ready-cycle state transitions atomically: an observed ineligible projection, an active lease, or an ineligible → eligible transition clears the announcement row, while an eligible → eligible observation leaves it untouched (preserving abort/backfill suppression). A CLI read that overtakes watch delivery therefore cannot swallow the next cycle's announcement — the subsequent watch/snapshot application of the eligible projection announces exactly once.
  - **`abort -> ready` policy (consistent across local and external sources):** `ab build abort` resets an `in_progress` ticket to `ready` and records a suppression row in `ticket_intake_announcements` so aborting a build does **not** auto-re-announce to `#intake` (preventing unwanted reactive Director re-dispatch). Moving the ticket out of `ready` and back into `ready` starts a new cycle and announces once.
- **Routing:** Core posts a concise intake notice to `#intake` (authored by `system` for adapter-pushed events and unblocked merge dependents, or the calling actor for CLI writes) with a `ticket:<id>` attachment.
  - When `[tickets].intake_wake = true` (default), the `#intake` post enqueues a `ticket_ready` Wake for `director` (respecting `[director].mode`).
  - When `[tickets].intake_wake = false`, the notice is recorded in `#intake` without waking `director`.
  - Tickets in **`triage`** or **`icebox`** are mirrored silently into `.autobuild/board.db` (immediately visible in `ab ticket list` and the TUI) without posting to `#intake` or waking `director`.

---

## 5. First-Party GitHub Issues Adapter (`ab-tickets-github`)

`ab-tickets-github` is a standalone Rust binary in this workspace (`crates/ab-tickets-github`) implementing the §3 stdio NDJSON protocol against GitHub's REST (`2022-11-28`) and GraphQL APIs, adapting proven semantics from Autobuild 1.0's GitHub ticket source. It shares the internal workspace library `crates/ab-github` (repository resolution, credential precedence, ETag HTTP transport, and rate-limit tracking) with `ab-forge-github` ([`design/forge.md`](forge.md) §6.1) while remaining an independently configured and packaged companion binary (never linked into core `ab`).

**Current capability set (T-25 + T-26 + T-27):** `initialize` advertises `watch`, `validate`, `priority`, `assignees`, `blockers`, `integration_tree` and `scope` as `true` (watch semantics in §5.5). Not yet supported:
- A `target_branch` other than `base_branch` is refused with `-32003` before any HTTP request; tickets project `target_branch: null` (core then defaults to `base_branch`).

**Configuration errors block operations.** Any configuration error (§2: bad `state_labels`, reserved `create_labels` / `ready_labels`, a bad or reserved `scope_label`, malformed assignee settings) makes every `ticket.list` / `ticket.get` / `ticket.create` / `ticket.update` fail with `-32002` before any HTTP request — including the read-triggered heals of §5.2. Only `ticket.validate` runs, and it reports the errors.

### 5.1 Repository Resolution & Authentication
- **Repository:** `[tickets.github].repo` (`owner/name`) if set; otherwise inferred from `git -C <repo_root> remote get-url origin` (supporting HTTPS and SSH GitHub URLs).
- **`initialize` never fails on configuration, repository or credential problems.** It records them: configuration errors are summarized in `InitializeResult.warnings`; repository failures surface on every later call as `-32002`, credential failures as `-32004` (both before any HTTP request), and `ticket.validate` reports all of them with remediation hints.
- **Pointing at a mock or proxy:** core strips every inherited `AB_*` variable from adapter children (§3, environment isolation), so `AB_GITHUB_API_BASE` must be injected through the configured command, e.g. `command = ["env", "AB_GITHUB_API_BASE=http://127.0.0.1:8080", "ab-tickets-github"]`. `env` applies the assignment after core strips the environment.
- **Push sync:** under `ab up`, the watch (§5.5) pushes changes made directly on GitHub into the board mirror and `#intake`; outside `ab up` the mirror refreshes through CLI write-throughs and explicit `ab ticket list` / `show` calls. Every ticket the adapter returns (list, get, create, update, block, unblock) is fully hydrated with priority, kind, assignees, blockers and parent, because core mirrors write results verbatim.
- **Credential precedence:** `GITHUB_TOKEN` → `GH_TOKEN` → `gh auth token` (invoked lazily with a 60s miss TTL and refreshed once on `401 Unauthorized`). Tokens are never stored in `autobuild.toml`.
- **Shared transport details:** the HTTP stack, `AB_GITHUB_API_BASE` test override, single-flight credential refresh, sanitization guarantee and rate-limit cooldown rules live in `crates/ab-github` and are specified once in [`design/forge.md`](forge.md) §6.1.
- **Fail-closed permission checks:**
  - `ticket.validate` returns `{ok, errors, warnings}` (`ok = errors.is_empty()`), checking in order and skipping network checks once a prerequisite fails:
    1. Configuration (§2) — errors; assignee settings — warnings.
    2. Repository resolution — "set `[tickets.github].repo` or add a GitHub `origin` remote".
    3. Credential — "set GITHUB_TOKEN / GH_TOKEN or run `gh auth login`".
    4. `GET /repos/{owner}/{repo}`: `401` (invalid or expired token), `404` (not found or not accessible), `has_issues: false` (Issues disabled), and the token's role. **Permissions fail closed:** a response without `permissions` is an error ("cannot determine the token's role"), as is a role with none of `triage` / `push` / `maintain` / `admin` (e.g. pull-only). No collaborator-permission lookup is attempted (it needs push access itself).
    5. Each `ready_labels` entry missing on the repository is a warning (ready labels are never auto-created).
       - **Managed labels.** When the configuration has no errors, Autobuild-managed labels missing on the repository are reported as one warning. These are the configured state labels, then `priority:urgent` / `priority:high` / `priority:low`, then `node` (at most one `GET /labels/{name}` each). Each is created automatically on first use. The warning carries a ready-to-run, shell-quoted `gh label create '<name>' --repo <owner/repo> --color <c> [--description '<d>']` per label, with the color and description the adapter itself uses, so labels created ahead of time are identical to auto-created ones and can be applied from GitHub's UI.
       - **A lookup failure stops the check.** It reports the labels found missing so far ("missing (checked so far)") and a "could not check remaining Autobuild-managed labels … (stopped at `<label>`)" warning.
       - **No `--create-labels`.** `ticket.validate` is read-only.
       - **Scope label.** A `scope_label` missing on the repository is a separate warning, with its own `gh label create` command: no issue is in scope until the first `ab ticket create` creates it or it is added on GitHub.
       - **Legacy 1.x state labels.** When `autobuild:doing` is not one of the configured `state_labels` (it is not by default; `in_progress = "doing"` makes it one), `ticket.validate` checks whether the repository carries an `autobuild:doing` label (and lists open in-scope issues carrying it, from one bounded page of 100) and emits a read-only warning offering both options: set `[tickets.github].state_labels.in_progress = "doing"` to preserve 1.x's label verbatim, or relabel open issues to `autobuild:in-progress`. (Surfaced directly by `ab doctor` as well.)
       - **Other legacy 1.x labels.** When the configuration has no errors and Issues are enabled, `ticket.validate` also lists the repository's labels (`GET /labels`, at most 5 pages of 100) and picks the other ones 2.0 never reads: `autobuild:*` labels that are neither a configured state label nor `autobuild:doing` (which the warning above owns, so no label is reported twice), e.g. 1.x's `autobuild:aborted` or `autobuild:proposal`, then `autobuild-link:*`. Labels that cannot be quoted in a search qualifier (`"`, `,`, control characters) are skipped, as is the whole check when `scope_label` contains `"`. If any exist, it counts open in-scope issues carrying them with `per_page=1` Issue Searches (`repo:<o/r> is:issue is:open label:"a","b",…` plus `label:"<scope>"`), batched so each query stays within 200 characters (GitHub refuses over 256), at most 5 searches (`at least N` when batched; unchecked labels are counted in the warning). A count above zero is one warning naming the labels (at most 8), the configured state labels, and both fixes: relabel the issues, or map `[tickets.github].state_labels` to the 1.x names. No legacy labels means no search; a list or search failure is a `could not check legacy Autobuild 1.x labels …` warning. `ab doctor` surfaces both warnings under `tickets.validate_warnings`.
    6. `ready_assignee` / `create_assignee`: `me` is resolved through `GET /user` (a credential without a user, e.g. a GitHub App token, is an error), then `GET /repos/{owner}/{repo}/assignees/{login}`; a `404` (not assignable) is an error, any other failure of either check is a warning.
  - Because GitHub silently ignores label (and assignee) writes from under-privileged tokens, every write that sends labels — `ticket.create`, the close that follows a closed-status create, every `ticket.update` PATCH, and read-triggered heals — verifies that the returned issue carries exactly the sent label set (case-insensitive), failing with `-32004` (`auth_or_permission`) if GitHub dropped any (with `scope_label` set, a response missing only the scope label is a scope loss instead; see §5.3, "Scope during writes"). Writes that send `assignees` likewise verify that the returned issue carries exactly the sent login set (case-insensitive), failing with `-32004` that names both dropped additions and logins GitHub did not remove, so an ignored replacement or clear never reports success. A failed heal never reports success.

### 5.2 IDs, Filtering & State Mapping
- **IDs:** Canonical `#<number>` (e.g. `#42`). Inputs accept `42`, `#42`, and `gh#42`. Pull requests (`issue.pull_request != null`) are always excluded.
- **Listing source:** Every one-shot `ticket.list` reads one GraphQL `repository.issues(states: [OPEN] | [OPEN, CLOSED] | [CLOSED])` connection (`query AbIssueList`, oldest first): `[OPEN]` for open listings (no `status`, or an open status), `[OPEN, CLOSED]` for `include_closed` with no `status`, `[CLOSED]` for `status` `done` / `closed`. Watch polls instead page REST `GET /issues?state=open` with conditional requests, so an idle poll costs only `304`s (§5.5).
  - Why GraphQL: REST `GET /issues` also pages through pull requests (every closed one, for `state=all|closed`), and the connection carries each issue's blockers inline (`blockedBy`, §5.4) instead of one REST read per issue. That connection returns issues only.
  - Its nodes are renamed into the REST issue shape and decoded by the same model, so tickets and diagnostics are identical to the REST listing. Labels are requested in `CREATED_AT` order, which is the order REST returns them in.
  - A node whose labels (over 100) or assignees (over 20) were truncated is re-read with `GET /issues/{n}`. A `404` / `410` on that re-read omits the issue.
  - A number seen twice keeps the later-read copy.
  - **Fallback is narrow.** Only a static schema-validation failure falls back to the REST listing (`state=open|all|closed`) and per-issue blocker reads: no `data`, and every error has no `type` and an `extensions.code` of `undefinedField`, `argumentNotAccepted` or `undefinedType` (e.g. an older GHES without sub-issues, dependencies or `Issue.blockedBy`). The fallback is silent, and slower.
  - Every other failure propagates with the error codes below, including rate limits, auth and HTTP errors, typed GraphQL errors and partial data. A malformed page or node (a missing or wrongly typed selected field, or a connection count below its nodes), a pagination cursor that does not advance, or more than 100 pages is an error, never a partial list.
- **Scope filter:** With `[tickets].scope_label` set, every issue listing (`ticket.list` and each watch poll) filters server-side: `labels=<scope_label>` on REST, `filterBy: {labels: [<scope_label>]}` on the GraphQL listing. and `ticket.get`, write paths and the watch's per-issue re-reads treat an issue without the label as out of scope (§1, Tracker Scope). A watched issue that drops the label is removed with reason `out_of_scope`. An out-of-scope issue is never classified, timeline-checked or healed: a listed issue without the label (a filter race) is omitted silently, and a reopen detail re-read or a read-path heal *observed* to lose only the scope label omits it the same way (`ticket.get` answers `-32001`) and the watch removes it as `out_of_scope` rather than carrying it forward. A heal response that drops every label stays the `-32004` read failure below.
- **State labels (`autobuild:<state>`):**
  - Default mapping (configurable via `[tickets.github].state_labels`):
    - `triage`: open issue with **no** `autobuild:<state>` label (issues filed directly on GitHub land in `triage` automatically).
    - `icebox`: open issue with `autobuild:icebox`.
    - `ready`: open issue with `autobuild:ready`.
    - `in_progress`: open issue with `autobuild:in-progress` (configurable).
    - `done`: closed issue with `state_reason == "completed"` or `null` (legacy closures before GitHub close reasons).
    - `closed`: closed issue with `state_reason == "not_planned"` or `"duplicate"`.
  - **Closing strips state labels:** Transitioning to `done` or `closed` strips the configured state labels so manually reopening an issue in GitHub's UI returns it cleanly to `triage`. Changing done-ness on an already-closed issue (`done` ↔ `closed`) reopens and re-closes with the target reason (GitHub ignores `state_reason` unless `state` changes). Closed issues ignore leftover state labels when read; an unrecognized `state_reason` reads as `done` with a diagnostic.
  - **Unknown `autobuild:*` labels** (e.g. 1.x's `autobuild:doing`, or a label renamed out of `state_labels`) are hidden from visible `labels` and preserved across writes, but are **not** state labels: they never cause quarantine and are not stripped on close.
  - **Multi-state-label quarantine:** An open issue carrying 2+ `autobuild:<state>` labels is omitted from listings (or emitted as `event.ticket_removed` if previously mirrored) alongside an `event.diagnostic` naming the issue and conflicting labels.
  - **Reopened-issue stale-label check:** If an open issue has `state_reason == "reopened"` and still holds an `autobuild:<state>` label (e.g., closed outside Autobuild before reopening), the adapter runs a bounded GraphQL `timelineItems(last: 100, itemTypes: [REOPENED_EVENT, LABELED_EVENT])` check:
    - Most recent decisive event is `LabeledEvent` for that label → **fresh** (keep state).
    - Most recent decisive event is `ReopenedEvent` → **stale** (strip the stale state label via PATCH and read as `triage`).
    - Neither found in last 100 events → **undecidable** (fail closed: omit from listings and emit diagnostic; `ticket.get` returns `-32002`).
    - Timeline nodes arrive chronologically and are examined **newest-first**.
    - A GraphQL rate limit fails the whole call (`-32005` with `retry_after_seconds`); other GraphQL failures omit the issue with a diagnostic (`ticket.get` returns the mapped error). In a watch poll an auth failure (`401` / non-rate-limit `403`) also fails the whole poll (§5.5). The old state is never blessed.
  - **Heals** (stale label) PATCH `labels` = current labels minus the stale label (visible and unknown reserved labels are kept) and verify the response. `-32004` / `-32005` heal failures fail the whole `ticket.list` / `ticket.get`; other heal failures omit the issue from listings with a "stale label heal failed" diagnostic.
  - **Quarantine on reads and edits:** a conflicting issue makes `ticket.get` return `-32002` (never `null`, so it is not mistaken for "not found"); `ticket.update` without `status` is refused with `-32002`, and an explicit `status` is the repair path.
- **`ticket.update` resolves the current state before planning any write:**
  - A reopened issue with one state label and **no** explicit `status` runs the timeline check first: Fresh keeps the state; Stale makes the edit also heal (projecting `triage`); Undecidable is refused with `-32002` ("pass --status to repair") and nothing is written; a GraphQL error is returned and nothing is written. With an explicit `status`, no timeline lookup is made.
  - **Labels are sent only when they must change:** explicit `labels`, a state-label change (status change, heal, repair or relabel), or closing an open issue that carries state labels. A title/body-only edit sends neither `labels` nor `state` / `state_reason`, so it cannot clobber concurrent label writers.
  - **Closed issues stay closed:** an edit of a closed issue whose target has the same done-ness never sends `state` / `state_reason` (a `duplicate` reason is never rewritten and the issue is never reopened).
  - **Two-step ordering:** reopening into `icebox` / `ready` / `in_progress` first PATCHes `state: open` without the target label, then adds the label; relabelling a reopened issue with the label it already carries (and repairing a reopened conflict whose target label is present) first clears, then re-adds it. Our `LabeledEvent` is thus newer than any `ReopenedEvent`, so the adapter's own writes read back Fresh. Reopening into `triage` is a single PATCH (triage has no state label).
  - If the second PATCH fails, the error keeps its mapped code and names the partial state (`#n reopened but re-close failed: …`, `#n label cleared but re-label failed: …`).
  - A request that changes nothing sends no PATCH and returns the current projection.
  - `ticket.create` creates the issue with `labels ∪ create_labels` (plus the state label for `icebox` / `ready` / `in_progress`), then — for `done` / `closed` — closes it with the matching `state_reason`; both responses are label-verified and errors name the created `#n` and URL.
- **Error codes:** rate limits → `-32005` (with `retry_after_seconds`, rounded up, on every path including heals and GraphQL); missing credentials, `401` and non-rate-limit `403` → `-32004`; repository-level `404` / `410` → `-32004`; `422` → `-32002`; transport, `5xx`, decode and GraphQL errors → `-32006`; listing more than 100 pages of 100 issues → `-32006`.

### 5.3 Labels & `create_labels`
- Visible `labels` exclude managed labels: every `autobuild:*` label, every `priority:*` label (case-insensitive prefix), the exact `node` label and the `scope_label` (case-insensitive). A repository label spelled differently (`Node`, `NODE`) is visible and never means `kind: node`.
- On `ticket.create`, `[tickets].create_labels` are unioned with explicit `labels` (deduplicated case-insensitively), plus the `scope_label` when set.
- **The scope label is managed:** it is applied on create (created on demand like any missing label), kept in every label set a write sends (updates, closes, reopen two-steps, repairs and heals; in the issue's own spelling when it carries one), hidden from visible `labels`, and dropped as redundant (never refused) when named in explicit `labels`.
- **Scope during writes:** a write's target must be in scope before anything is written (`-32001` otherwise, with no request but GETs). After that, every issue response the adapter receives — each PATCH response, the create `POST`, the sub-issue `422` read-back, the post-write re-fetches — is checked before any further issue write, hydration or result. An observed loss is an execution failure: code `-32001`, nothing further is written, no ticket is returned, and the message names what was already done (e.g. `#n (url) was created and left in triage, but …`, `#n: 1 of 2 writes applied (left reopened); #n lost the scope label …`). Precedence where a write verifies labels:
  - A response with exactly the expected labels passes.
  - An **empty** label response to a write that expected labels is always dropped labels (`-32004`).
  - Only a **non-empty** response equal to the expected set minus the scope label is an observed scope loss (`-32001`; on the read path the issue is omitted as out of scope, §5.2).
  - When the scope label was the only expected label (a plain `triage` create without `create_labels`, a heal of an issue carrying only the scope and stale state labels), the two causes are indistinguishable and the adapter reports dropped labels: a permissions problem is never misreported as a scope change. If a human really did remove the label, the next watch poll converges anyway (the issue leaves the `labels=` listing and is removed as `out_of_scope`).
  - Writes without label verification (title, body, state or assignee only) check the scope first, so a concurrent removal is never reported as a permissions problem. The closing PATCH after create sends no labels but keeps the expected-label verification above.

  This is not atomic isolation: GitHub has no conditional PATCH, so a label removal between a read and the next write is not seen until the next observation, and a PATCH that sends `labels` (which always include the scope label) re-adds it. The guarantee is that no write is issued after a response that *showed* the loss, and no out-of-scope ticket is returned or mirrored on the basis of one. A ticket re-adopted inside that window stays in scope (it carries the label); a human can remove the label again.
- Missing labels (state labels, priority labels, `node`, and user/`create_labels`) are created on demand via `POST /repos/{owner}/{repo}/labels`. Labels the adapter creates use description "Autobuild ticket state (managed)" for state labels, "Autobuild integration node" (color `0e8a16`) for `node`, and an empty description otherwise; a `422` on label creation counts as success only if a re-read finds the label.
- Raw label writes are refused with `-32002` (`invalid_input`) before any HTTP request when they name an `autobuild:*` label, a `priority:*` label ("set priority with --priority instead"), or `node` in any case ("set --kind node (or work) instead"). A raw `node` together with `kind: "node"` is redundant and dropped instead.
- **`node` is exact-spelling.** GitHub label names are case-insensitive, so a repository label `Node` would absorb a write of `node`. Before writing `kind: node`, the adapter reads `GET /labels/node` during validation and refuses with `-32002` ("rename it to exactly `node` on GitHub") if the repository's label is spelled differently; if it is missing it is created in the write phase, and a `422` race re-reads and again requires the exact spelling.

### 5.4 Priority, Assignees, Blockers & Integration Tree Storage
- **Priority (`priority: true`):**
  - Stored as at most one label: `priority:urgent`, `priority:high`, or `priority:low`; `normal` has no priority label.
  - If multiple hand-added priority labels exist on an issue, the highest wins on read and the next priority write collapses them to one. Any other `priority:*` label is hidden and kept until the next priority write, which replaces every `priority:*` label.
  - Priority labels are stripped from visible `labels`; raw label writes, `create_labels`, or `ready_labels` naming a `priority:*` label are refused (§2, §5.3).
- **Assignees (`assignees: true`):**
  - Mapped directly to GitHub issue `assignees` logins (at most 10 per issue, GitHub's limit).
  - `"me"` resolves once per adapter process via memoized `GET /user`; a credential without a user (`403` / `404`, e.g. a GitHub App token) is `-32002` ("use a literal login").
  - Written logins are deduplicated case-insensitively, validated in the validation phase via memoized `GET /repos/{owner}/{repo}/assignees/{login}` (`404` → `-32002` "cannot be assigned issues"), and verified post-write (§5.1, `-32004`).
  - On `ticket.create`, if no explicit `assignees` are supplied and `create_assignee` is configured, it is applied automatically. On `ticket.update`, `assignees` replaces the whole set; an empty list clears it.
  - When `ready_assignee` is configured, `ticket.list` with `status: ready` returns only issues assigned to that user (`me` resolved as above). Unfiltered listings stay complete because they feed the mirror. Listings that cover `ready` (unfiltered or `status: ready`) add a bounded `ready but unassigned` diagnostic for up to 10 open `ready` issues with no assignee that carry every `ready_labels` entry, plus a "K more" line. (Watch polls report the same diagnostics, §5.5.) When `ready_assignee = "me"`, the adapter returns the resolved login as `InitializeResult.authenticated_user` (§3.1) so core `#intake` eligibility uses the same user.
- **Blockers (`blockers: true`):**
  - Stored via GitHub's native issue dependencies endpoints:
    - Read: `GET /repos/{owner}/{repo}/issues/{number}/dependencies/blocked_by` (paginated)
    - Add: `POST /repos/{owner}/{repo}/issues/{number}/dependencies/blocked_by` with `{ "issue_id": <blocker_db_id> }`
    - Remove: `DELETE /repos/{owner}/{repo}/issues/{number}/dependencies/blocked_by/{blocker_db_id}`
  - Same-repo blockers use canonical `#<number>` and resolve when closed as `completed`/null; cross-repo blockers format as `owner/repo#<number>` and stay unresolved (per 1.0 fail-closed semantics).
  - Every edge's repository is decoded from its `repository_url` (falling back to `url` / `html_url`); an edge whose repository cannot be determined fails the read with `-32006` rather than being guessed local.
  - **`ticket.list` reads blockers inline** from the listing's `blockedBy(first: 20) { totalCount nodes { number databaseId state stateReason url repository { nameWithOwner } } }` (about 3 GraphQL points per 100-issue page), so a listing makes no per-issue dependency request.
    - Only a **complete** connection is used: `totalCount` equals the nodes returned and no node is `null`. An issue with more than 20 blockers, or with a blocker the token cannot see (a `null` node), reads `GET …/dependencies/blocked_by` instead, which stays authoritative.
    - The selected fields are validated like every other listing field: a missing or wrongly typed connection or blocker field, or `totalCount` below the nodes returned, fails the whole list.
    - A number listed twice uses the blockers of its later read; if that read's connection is incomplete, the issue reads REST.
    - An auth (`-32004`) or rate-limit (`-32005`) failure in any relation read during a listing (a REST blocker read, an out-of-scope parent lookup) fails the whole list. Any other relation failure omits only that issue with a `could not read relations` diagnostic.
  - REST listings (watch polls and the schema fallback) keep the per-issue read: a closed issue whose `issue_dependencies_summary` reports no blockers skips the dependencies request; open issues always read it (one dependency GET per open ticket per listing; in the watch it is conditional and an unchanged list costs a `304`, §5.5). `ticket.get` and write paths read it the same way.
  - **Canonical order:** `blocked_by` lists local `#n` by number, then foreign references by `owner/repo` (case-insensitive) and number; `unresolved_blockers` keeps the same relative order. GitHub's REST and GraphQL serve blockers in different orders, so every source (listing, `ticket.get`, writes, watch) projects the same vectors and alternating list and watch never rewrites the mirror. Mirrors written before this order was introduced see a one-time reorder (same members) of affected tickets on their next read.
  - **`ticket.add_blocker`**: the target must exist (`-32001`) and not be quarantined (`-32002`); the blocker must be a same-repository issue (`-32002`). Adding an edge that already exists is a no-op; a `422` on the POST counts as success only if a re-read finds the edge.
  - **`ticket.remove_blocker`** matches the hydrated edge by full repository-qualified reference (so `other/repo#7` never removes local `#7`) and deletes it by the edge's database id; removing an absent edge is a no-op, and a `404` on the DELETE counts as success. Cross-repository edges can be removed.
  - Both methods resolve the target's state without an explicit status: a stale reopened state label is healed by a label PATCH in the write phase (also when the edge change itself is a no-op); a conflict or undecidable label is refused. Both return the re-read, fully hydrated ticket.
  - **Staged create:** Creating a `ready` issue that has `blocked_by` opens it without the ready label first, attaches the parent and every blocker dependency, and only then PATCHes the ready label on, so no concurrent watcher can observe it as unblocked.
- **Integration Tree (`integration_tree: true`):**
  - `kind = "node"` maps to the exact `node` label (§5.3); `parent_id` maps to GitHub's native sub-issues relation (`parent_issue_url` on read; `POST /repos/{owner}/{repo}/issues/{parent}/sub_issues` with `{ "sub_issue_id": <child_db_id>, "replace_parent": true }` and `DELETE /repos/{owner}/{repo}/issues/{parent}/sub_issue` with `{ "sub_issue_id": … }` on write).
  - A parent issue is treated as an Autobuild integration `parent_id` only when it is in the same repository, is not a pull request and carries the `node` label. Ordinary non-node parents are plain GitHub grouping, and a foreign parent reads as `null` without any request.
  - Writes validate before mutating:
    - the target parent must exist, not be a pull request, and be `kind == "node"` ("promote it first");
    - no self-parenting and no cycle: the parent's local ancestors are walked (at most 10 hops, with a visited set; a pre-existing loop or a deeper chain is refused). A foreign ancestor ends the walk, and GitHub's own `422` is the backstop for cycles routed through other repositories;
    - an issue that is already a sub-issue of a foreign parent or of a local non-node grouping issue is refused ("remove it there first") rather than silently moved by `replace_parent`; re-setting the current parent is a no-op;
    - a `node` with any sub-issue (any repository, pull requests included) cannot be demoted to `work`; one page of `GET /issues/{n}/sub_issues` plus a positive `sub_issues_summary.total` suffices to refuse.
  - `clear_parent` removes only a local node parent; anything else already reads as `parent_id: null` and is a no-op.
  - A `422` on the sub-issue POST counts as success only if the child now reads back with that parent.
- **Relation reference policy:**

  | Reference | Create relation | Read | Remove |
  |---|---|---|---|
  | Same repository (`#n`, `n`, `gh#n`, `owner/repo#n` of this repo) | allowed | `#n` | allowed |
  | Other repository (`owner/repo#n`) | `-32002` "cross-repository … must be added on GitHub" | `owner/repo#n` blocker (never resolved); parent → `null` | blockers: allowed; parents: no-op |

- **Write phases and failure semantics (`ticket.create`, `ticket.update`, `add_blocker`, `remove_blocker`):**
  - Each call runs a **validation phase** of pure checks and GETs (state resolution, label inspection, assignee checks, blocker and parent targets, tree walks); every refusal (`-32001` / `-32002` / `-32003`) happens there, before any write.
  - The **write phase** then runs in a fixed order. `ticket.create`: labels, node label, `POST /issues` (staged without the ready label when blocked), parent, blockers, ready-label PATCH or close. `ticket.update`: labels, node label, the parent write first, then the issue PATCH(es) — so a refused parent change leaves the issue untouched.
  - After any relation write the issue is re-read before hydration so the result reflects GitHub's state.
  - Failures after the first write — a concurrent upstream edit, a rate limit or `5xx` mid-sequence, a post-write hydration error — are **execution failures**: earlier writes stay applied, the error keeps its mapped code, and its message names what was done (`#n (url) was created and left in triage, but attaching blocker #2 failed: …`, `#n parent set to #3 but update failed: …`). A hydration failure fails the whole call, so core never mirrors a partially hydrated ticket.

### 5.5 Conditional ETag Polling & Rate Limits (`watch.start`)

`watch.start` (after `initialize`) runs the same configuration/repository/credential gate as every request — failures return their codes (`-32002` / `-32004`) with no HTTP, and core retries with backoff — then starts a background worker thread that polls every `poll_interval_seconds`. `watch.start` while already watching is a no-op returning `{watching: true}`. Requests keep being served on the main thread while a poll runs.

**One poll** reads the open listing and classifies and hydrates it exactly like `ticket.list` (shared code), then diffs the result against the last committed projection:
- **Initial `event.snapshot`** (tickets plus the poll's diagnostic strings) after the first poll with no transient omissions. Core treats a snapshot as authoritative and prunes absent rows, so while any issue is transiently omitted (below) partial polls send per-ticket `event.ticket_upserted`s instead and never removals. A snapshot line over the 64 MiB cap falls back to per-ticket upserts plus a `snapshot_too_large` warning (rows missing upstream are then not pruned).
- **Then deltas:** a new or changed ticket (any projected field, e.g. `blockers_resolved` flipping when a blocker closes) → `event.ticket_upserted`. A ticket that is no longer projected:
  - quarantined (conflicting state labels, undecidable reopen) → `event.ticket_removed` with reason `quarantined` (plus the diagnostic); repairing it upserts it again;
  - transiently omitted (the T-26 relation-read `5xx`, a failed reopen check or heal) → **carried forward**: no event, last projection kept, an `omitted` diagnostic;
  - gone from the open listing, or still listed open while its authoritative detail re-read (a reopen candidate) is closed → a conditional `GET /issues/{n}`: closed → one terminal upsert as `done` / `closed` (then dropped from the projection); `404` / `410` → removed `deleted`; `301` → removed `transferred`; still open (listing lag) or a transient failure (including the closed issue's relation reads) → carried forward;
  - listed but a pull request → removed `not an issue`;
  - out of scope (`scope_label` set): listed without the label, or its reopen detail re-read or heal shows the label lost → removed `out_of_scope`. A departed issue's conditional `GET /issues/{n}` is checked for the label before the open/closed handling, so an issue that lost the label (open or closed) is removed `out_of_scope` rather than upserted as a terminal state.
- **Transactional:** a poll builds a draft and commits it only at the end. A rate limit, auth failure (including on the reopen timeline check) or cancellation anywhere — including late in disappearance processing — discards the whole draft: no events, and the projection, snapshot flag, active diagnostics and reopen memo stay exactly as they were. Other failures of the listing itself report a deduplicated `poll_failed` diagnostic and the next poll retries.
- **Diagnostics are deduplicated** against the previous committed poll by `(code, message)`; one that clears and later reappears is sent again.
- A Stale reopened label is healed (label PATCH) during a poll exactly as on `ticket.list` (§5.2).

**Conditional requests.** Each watch generation owns an in-memory ETag cache (URL → validator, body, next link). Listing pages, issue details (`GET /issues/{n}` for reopen candidates, departed issues and out-of-listing parents), blocker lists and label lookups (`GET /labels/{name}`) send `If-None-Match`, and a `304 Not Modified` is served from the cache. An idle poll is therefore all `304`s: zero primary rate-limit points and no GraphQL. Entries not touched by a committed poll are dropped, bounding the cache. `GET /user` occurs once per adapter process at `initialize` when `ready_assignee = "me"` (memoized; reused by ready listings and polls) and on write/validation paths that resolve `me`; `/assignees/{login}` and sub-issues only occur on write/validation paths. One-shot RPCs (`ticket.list` / `get` / writes) never use the cache and stay unconditional.

**Reopen-check memo.** A listed issue that needs a reopen check (§5.2) is first re-read through its conditional detail GET; the detail is authoritative and is re-classified. The GraphQL timeline check is skipped when the memo holds a `Fresh` verdict for that issue's current detail ETag. Only `Fresh` with a validator is memoized: no validator, `Stale` (healed anyway) and `Undecidable` are re-checked every poll, so a repaired issue never stays quarantined. A changed detail ETag (any issue revision, even one invisible in the listed fields) forces a new check; a timeline change without a new issue revision is not re-checked. Memo changes are staged with the poll and applied on commit.

**Rate limits.** The shared client tracks primary (`X-RateLimit-Remaining: 0` + `X-RateLimit-Reset`, including a preemptive `remaining: 0` on a success), `Retry-After`, secondary-limit `403` / `429` bodies, bare `429` strikes and GraphQL `RATE_LIMITED` ([`forge.md`](forge.md) §6.1). While any cooldown is active a poll sends nothing, and the next poll waits until the cooldown ends (at least `poll_interval_seconds`) — no tight loop, no crash. Diagnostics are edge-detected from the cooldown state: `rate_limited` (warn, naming the limit and `paused until <epoch seconds>`) when a cooldown opens or extends, `rate_limit_cleared` (info) when none is active any more.

**Generations, stop and shutdown.**
- Every output line (responses and events) is written whole under one output lock, so lines never interleave. A worker writes only while its generation is current and watching; `watch.stop` clears that under the same lock before its `{watching: false}` response is written, so **no event line follows the `watch.stop` response**.
- `watch.stop` does not join the worker (an in-flight request can take up to the HTTP timeout). Every HTTP exchange of a poll — each page, each `304` fallback, the GraphQL check and the heal PATCH — first checks that its generation is still current, so a stopped or superseded generation completes **at most the one request already in flight** and then sends, emits and commits nothing. A heal PATCH in flight is idempotent and correct for the data it was based on.
- Validators and the reopen memo are **per generation** (process memory only): each `watch.start` starts cold, so its first poll is unconditional — the same cost as an adapter restart, which is how core reconnects anyway. A late write by an old generation lands in maps no other generation reads.
- `shutdown` / stdin EOF stop watching and wait at most 1 second for workers, then exit.
- **Lost stdout:** if an event line cannot be written (e.g. `EPIPE` after core closed its end), the adapter exits immediately with code `3`, without waiting for stdin or another request, and writes nothing further (a partial line may already have been written). Core observes the exit and restarts the watch with backoff. A failed response write ends the request loop the same way it always has.

**Testing seam.** `AB_GITHUB_POLL_INTERVAL_MS` overrides the interval (milliseconds, at least 50) for tests. Core strips `AB_*` from adapter children, so it only takes effect through an explicit `env` wrapper in `[tickets].command`; it is not a user setting.

### 5.6 Distribution
- `ab-tickets-github` is built as a companion binary in the Rust workspace alongside `ab` (a `default-members` entry, so `cargo build --release` produces both), packaged into every GitHub Release archive (`autobuild-v<version>-<target>.tar.gz` containing `ab` and `ab-tickets-github`, both mode `0755`) and every `@defrex/autobuild-<platform>` npm package (`bin/ab` and `bin/ab-tickets-github`). `ab` finds it as a sibling of its own executable first, then on `PATH`.
- `cargo install --git` and `cargo binstall` currently install only `ab`; GitHub ticket users installing that way must also build or download `ab-tickets-github` (see [ADR 007](../decisions/007-distribution.md)).
- `ab-tickets-github --version` (or `-V`) prints `ab-tickets-github <version>` and `--help` (or `-h`) prints usage to stdout, both exiting `0`; any other argument (or more than one) prints usage to stderr and exits `2`. With no arguments it serves the protocol on stdio; the binary is otherwise only meant to be spawned by `ab`.

### 5.7 Search (`ticket.search`)

The adapter advertises `capabilities.search = true` and searches with GitHub's Issue Search API (`GET /search/issues`). It makes one unconditional request per search, with no `sort`, so results come back in best-match order.

**Query semantics.** The user's terms use [GitHub Issue Search syntax](https://docs.github.com/en/search-github/searching-on-github/searching-issues-and-pull-requests), not the local Board's literal-substring contract (§7). Plain words match the issue title, body and comments by default (GitHub's ranking and word matching, not substrings); they do **not** match labels, so use `label:needs-design` to find a labelled issue. Narrowing qualifiers (`label:`, `in:title`, `author:`, …) and negation (`-label:bug`) pass through, subject to the refusals below.

**Query construction.** `is:issue repo:<owner>/<name>`, then `label:"<scope_label>"` when `scope_label` is set, then a status prefilter, then the user's terms verbatim. The status prefilter is only a coarse candidate superset:

| `status` | Prefilter | Over-fetch |
|---|---|---|
| none | (none: open and closed) | no |
| `triage` | `is:open` | yes |
| `icebox` / `ready` / `in_progress` | `is:open label:"<state label>"` | no |
| `done` / `closed` | `is:closed` | yes |

`triage` deliberately uses no negative state-label filters. A reopened issue that still carries a stale state label heals to triage (§5.2), so `-label:` filters would drop a ticket that `ticket.list --status triage` returns.

**Filtering order.** Correctness never depends on GitHub parsing the query:
1. Drop items whose `repository_url` names another repository (case-insensitive owner/name).
2. Drop pull requests.
3. When scoped, drop items without the scope label.
4. Project the survivors exactly like `ticket.list`: classify, quarantine conflicts, check reopen history, heal stale labels, re-check scope after reads, and hydrate relations.
5. Keep tickets whose canonical (post-heal) status matches `status`.
6. Restore GitHub's rank order, since the projection sorts by number.
7. Truncate to `limit`.

Steps 1–3 run before any per-issue request, so a widened response never triggers timeline reads, heal writes or relation hydration on foreign, pull-request or out-of-scope issues.

**Bounded over-fetch.** When the prefilter is coarser than the canonical status (`triage`, `done`, `closed`), the adapter fetches the top 100 best-match hits and filters them. If more than 100 hits in other states rank above the matches, the result can hold fewer than `limit` tickets even though more matches exist; narrow the terms. Other statuses request exactly `limit` hits.

**Side effects.** Like `ticket.list`, a search heals a stale reopened label on a matching issue (§5.2). The work is bounded by the page size, so a search makes at most 100 reopen-timeline reads.

**Refused input (`-32002`, before any HTTP).** The adapter refuses an empty query, and terms with a token starting (case-insensitively, optionally after `-`) with `repo:`, `org:` or `user:`. It also refuses a scope or state label containing `"`, which cannot be quoted. The qualifier check is input policy, a courtesy token-prefix check and not a GitHub query parser; the post-filters above are the scope guarantee. Narrowing qualifiers such as `label:bug` or `in:title` pass through.

**Rate limits and incomplete results.** Search requests use GitHub's separate `search` rate-limit scope (30 requests/minute), so a search cooldown never blocks core API calls or the watch. A search rate limit keeps `-32005` and `data.retry_after_seconds`, and its message is prefixed with `GitHub issue search is rate limited (30 requests/minute): `. Other errors keep their own code and message. When GitHub reports `incomplete_results`, the result carries the diagnostic `GitHub search results are incomplete (search timed out); retry or narrow the query`.

---

## 6. First-Party Linear Adapter (`ab-tickets-linear`)

`ab-tickets-linear` is a standalone Rust binary in this workspace (`crates/ab-tickets-linear`) implementing the §3 stdio NDJSON protocol against Linear's GraphQL API (`https://api.linear.app/graphql`), adapting proven semantics from Autobuild 1.x's Linear ticket source. It depends only on `ab-ticket-protocol` and a small GraphQL client of its own: it does **not** use `crates/ab-github` ([ADR 008](../decisions/008-ticket-adapters.md) §5). Its stdio server is a port of `ab-tickets-github`'s, so §5.5 "Generations, stop and shutdown" applies verbatim (one output lock, no event line after the `watch.stop` response, lost stdout exits `3`, `shutdown` / EOF waits at most 1 s, an oversized input line answers `-32700` and the session continues).

**Capability set:** `initialize` advertises `watch`, `validate`, `priority`, `assignees`, `blockers`, `integration_tree`, `scope` and `search` as `true`. Not supported:
- A `target_branch` other than `base_branch` is refused with `-32003` before any request; tickets project `target_branch: null`.

**Configuration errors block operations.** Any configuration error (§2: bad `team_key` or `state_map` keys, a reserved `node` in `scope_label` / `create_labels` / `ready_labels`; §6.2: a `state_map` value naming no state, or two statuses on one state) makes every operation except `ticket.validate` fail with `-32002` before any write (static errors before any request). `ticket.validate` reports them.

**Native states, no label machinery.** State, priority and assignee are native Linear fields, so none of §5.2's label mechanisms exist here: no state labels, no multi-state quarantine, no reopen timeline check, no heals, no `autobuild:` / `priority:` reservations.

### 6.1 Team Resolution & Authentication
- **Team:** `[tickets.linear].team_key` (§2), uppercased. Resolved once per process (`AbTeam`: `teams(filter: {key: {eq}})`) to the team id and its workflow states (`id`, `name`, `type`, `position`), then memoized.
- **Credential:** `LINEAR_API_KEY` from the environment, sent as `Authorization: <key>` (Linear's personal-key convention; no `Bearer`). There is no OAuth and no fallback.
- **Secrecy:** the key is never logged, echoed, or included in errors, diagnostics, stderr or `--help`. Error text carries only the sanitized GraphQL `message` and `extensions.code`, never a raw response body.
- **`initialize` never fails on configuration or credential problems.** It records them: configuration errors are summarized in `InitializeResult.warnings` and answer `-32002` on every later call; a missing key answers `-32004`. `ticket.validate` reports all of them.
- **Push sync** works as on GitHub (§5.1): the watch (§6.6) feeds the mirror under `ab up`; every returned ticket (list, get, search, create, update, block, unblock) is fully hydrated.
- **Pointing at a mock:** `AB_LINEAR_API_URL` overrides the endpoint. Core strips `AB_*` from adapter children (§3), so inject it through the command: `command = ["env", "AB_LINEAR_API_URL=http://127.0.0.1:8080/graphql", "ab-tickets-linear"]`.
- **`ticket.validate`** returns `{ok, errors, warnings}` (`ok = errors.is_empty()`), checking in order and skipping network checks once a prerequisite fails:
  1. Configuration (§2) — errors.
  2. `LINEAR_API_KEY` present — "export LINEAR_API_KEY (Linear → Settings → Security & access → Personal API keys)".
  3. `viewer` — an invalid or revoked key is an error.
  4. Team by key — not found or not accessible is an error.
  5. `state_map` resolution (§6.2) — an unknown name or two statuses on one state is an error; an unresolvable `triage` is an error (create needs it); any other unresolvable status is a warning.
  6. `scope_label` missing in the team or workspace — warning: no issue is in scope until the first `ab ticket create` creates it or it is added in Linear.
  7. Each `ready_labels` entry missing — warning (ready labels are never auto-created).
  8. The `node` label — spelled differently (`Node`) is an error ("rename it to exactly `node` in Linear"); missing is a warning ("created automatically on first use").
  9. `ready_assignee` — `me` resolves to the viewer; a literal resolves by display name only. A literal that matches only a user's email is an error naming the fix ("`ready_assignee = "alice@example.com"` is an email; set it to the display name `alice`"); no match is an error. Then `create_assignee` (display name or email); no match is an error.
- **Error codes:**

  | Condition | Code |
  |---|---|
  | Missing key, HTTP `401`, `AUTHENTICATION_ERROR`, `FORBIDDEN` | `-32004` |
  | Labels missing from a write's response (§6.4) | `-32004` |
  | GraphQL `RATELIMITED` (HTTP `400`) or HTTP `429` | `-32005` with `retry_after_seconds` (rounded up) |
  | Entity not found | `ticket.get`: `ticket: null` + `resolved_id`; writes: `-32001` |
  | Other `INPUT_ERROR` / `BAD_USER_INPUT` on writes | `-32002` |
  | Transport, `5xx`, decode, stalled cursor, page cap, `QUERY_COMPLEXITY` | `-32006` |

### 6.2 IDs, Not-Found Semantics & State Mapping
- **IDs:** canonical form is the Linear identifier `TEAM-n` with the key uppercased (e.g. `ENG-42`).
  - `eng-42`, `ENG-42`, `42`, `042` and `ENG-042` all normalize to `ENG-42` (leading zeros stripped; a bare number takes the configured team).
  - `0`, `ENG-0`, empty input, non-digit numbers and anything not `<alnum key>-<digits>` or `<digits>` answer `-32002`.
  - Another team's identifier (`OPS-7`) parses as **foreign**: valid only as a relation reference (§6.5).
  - Issues are read with `issue(id:)`: by identifier for user input, by UUID for watch re-reads (stable across team moves). Linear's `INPUT_ERROR` "Entity not found" means not found.
- **`ticket.get`:**

  | Case | Answer |
  |---|---|
  | Our team, found | `{ ticket, resolved_id: "ENG-42" }` |
  | Our team, missing or trashed | `{ ticket: null, resolved_id: "ENG-42", diagnostics: [] }`, so `ab ticket show 42` prints `ticket not found: ENG-42` |
  | Our team, archived in an open state (§6.3) | `{ ticket: null, resolved_id: "ENG-42", diagnostics: ["ENG-42 is archived in Linear"] }` |
  | Our team's identifier now resolving to an issue moved to another team | `{ ticket: null, resolved_id: "ENG-42", diagnostics: ["ENG-42 moved to another team (now OPS-n)"] }`; writes answer `-32001` |
  | Out of scope (`scope_label` set, label missing) | `-32001` |
  | Foreign team (`OPS-7`) | `-32001`, "OPS-7 belongs to team OPS; this install manages ENG" |

- **Writes** (`ticket.update`, `add_blocker`, `remove_blocker`) on a target that is missing, trashed, archived-open, out of scope or foreign answer `-32001` before anything is written.
- **State mapping:** every Linear workflow state has a `type`. By default each canonical status maps to one type:

  | Canonical | Linear state type |
  |---|---|
  | `triage` | `triage` |
  | `icebox` | `backlog` |
  | `ready` | `unstarted` |
  | `in_progress` | `started` |
  | `done` | `completed` |
  | `closed` | `canceled` |

  - **Writes** go to the lowest-`position` state of the target type.
  - **Reads** map every state by its type, so `In Review` (started) reads `in_progress` and `Duplicate` (canceled) reads `closed`.
  - **`[tickets.linear].state_map`** overrides per status: the value is a state name (case-insensitive) or, when no state has that name, a type name (its lowest-position state). An entry sets the write target and claims that state for reads; every other state still reads by type. A value naming no state, or two statuses resolving to one state, is a configuration error.
  - **Triage-less team** (no `triage`-type state and no `state_map.triage`): `triage` uses the `backlog` type in both directions, and `icebox` has no default.
  - **Unresolvable statuses never panic.** Resolution is a pure function over the team's states yielding at most one state per status. A write to an unresolvable status is refused in the validation phase with `-32002` ("map `[tickets.linear].state_map.<status>` to a state"); `ticket.validate` reports it (§6.1 step 5). Reads always succeed, since every state has a type. This also covers a team with neither triage nor backlog states.
- **Listing:** `ticket.list` pages `issues(filter: {team, …}, first: 25, after)` (`AbIssueList`), with the scope filter (§6.4) and the archive rule (§6.3). More than 200 pages (5,000 issues) or a cursor that does not advance is `-32006`, never a partial list. An issue whose labels or relations were truncated (`hasNextPage`) is completed with follow-up reads before it is projected.

### 6.3 Archived & Trashed Issues
One shared classifier, `classify(issue) → Live(status) | Gone(reason)`, serves get, list, search, writes and both watch poll kinds, so they never disagree or flip-flop.

| Issue | get | list / search | watch | writes |
|---|---|---|---|---|
| `trashed: true` | not found | dropped | removed `deleted` | `-32001` |
| Archived (`archivedAt` set, not trashed) in an open type (`triage` / `backlog` / `unstarted` / `started`) | not found + "archived in Linear" diagnostic | dropped | removed `archived` | `-32001` |
| Archived in `completed` / `canceled` | `done` / `closed` | projected | projected | normal |

- Archived-open issues stay unresolved as blockers. Unarchiving one in Linear brings it back on the next poll.
- Linear auto-archives closed issues, so archived `done` / `closed` issues stay visible as history.
- **`ticket.list` source:** open listings (no `status`, or an open status, without `include_closed`) send `includeArchived: false`. `include_closed: true`, or `status` `done` / `closed`, send `includeArchived: true` and drop trashed and archived-open issues client-side, so `ab ticket list --all`, `--status done|closed` and `ab ticket export --all` include auto-archived closed issues.

### 6.4 Labels, Exact `node` & Scope
- **Visible `labels`** exclude the exact `node` label and the `scope_label` (case-insensitive). A `Node` / `NODE` label is visible and never means `kind: node`.
- **Lookup** (`AbLabels`) is case-insensitive and restricted to **our team's labels plus workspace labels** (`or: [{team: {id: {eq: <team>}}}, {team: {null: true}}]`), so other teams' labels never match. A team label wins over a workspace label. Label groups are never applied.
- **Missing labels** (user labels, `create_labels`, the scope label, `node`) are created on demand as **team** labels (`issueLabelCreate({name, teamId})`). A duplicate-name failure counts as success only if a re-read finds the label.
- **Label writes are incremental:** `issueUpdate(input: {addedLabelIds, removedLabelIds})`, never a full `labelIds` replacement, so concurrent label writers and the scope label are never clobbered. Labels are sent only when they must change; a title-only edit sends none.
- **Verification:** every write that sends labels checks the returned issue carries every added label and no removed one; a dropped label is `-32004`.
- **`create_labels`:** `ticket.create` applies `labels ∪ create_labels` (deduplicated case-insensitively), plus the `scope_label` when set.
- **Reserved name:** raw label writes, `create_labels`, `ready_labels` and `scope_label` naming `node` in any case are refused (`-32002` on writes, "set --kind node (or work) instead"; configuration error in config). Linear label names are unique case-insensitively, so a user label `Node` would collide with the managed one.
- **`node` is exact-spelling** (as on GitHub, §5.3). Before writing `kind: node`, the validation phase looks the label up case-insensitively; one spelled differently is refused with `-32002` ("rename it to exactly `node` in Linear"). A missing label is created in the write phase, and a duplicate-name race re-reads and again requires the exact spelling.
- **Scope filter:** with `scope_label` set, listings filter server-side (`labels: {some: {name: {eqIgnoreCase: <scope>}}}`); `ticket.get`, writes and watch re-reads treat an issue without the label as out of scope (§1). Issue payloads carry only the first 20 labels, so when that page is truncated and does not show the scope label, the remaining label pages are read before deciding (in listings, search and both watch poll kinds); a transient failure of that read omits the issue with a diagnostic rather than treating it as out of scope.
- **The scope label is managed:** applied on create, never in `removedLabelIds`, hidden from visible `labels`, and dropped as redundant when named in explicit `labels`.
- **Scope during writes** follows §5.3's precedence. The target must be in scope before anything is written (`-32001`). After that, every issue payload a mutation returns is checked before any further write, hydration or result:

  | Response labels | Verdict |
  |---|---|
  | Every added label present, no removed label present, scope label present | pass |
  | **Empty**, when the write expected labels | dropped labels, `-32004` |
  | **Non-empty**, and only the scope label is missing | observed scope loss, `-32001` |
  | The scope label was the only expected label | indistinguishable; reported as dropped labels `-32004` (a permissions problem is never misreported as a scope change; the watch converges) |

  - Writes that send no labels (title, body, state, assignee, parent) still check the scope label on their response.
  - A scope loss after the first write is an execution failure whose message names what was done (§6.5).

### 6.5 Priority, Assignees, Blockers & Integration Tree
- **Priority (`priority: true`)**, native field:

  | Linear | Canonical (read) | Write |
  |---|---|---|
  | `1` Urgent | `urgent` | `urgent` → `1` |
  | `2` High | `high` | `high` → `2` |
  | `3` Medium, `0` No priority | `normal` | `normal` → `3`, unless the issue is already `0` or `3` (no churn) |
  | `4` Low | `low` | `low` → `4` |

  A create without `priority` sends none, so Linear's default applies.
- **Assignees (`assignees: true`):** the handle is the Linear user's **display name** (unique per workspace), compared case-insensitively.
  - Read: `assignees = [assignee.displayName]`, or `[]`.
  - Write inputs (`--assignee`, `create_assignee`) accept a display name or an email, resolved with `users(filter: {or: [{displayName: {eqIgnoreCase}}, {email: {eqIgnoreCase}}]})`. An unknown user is `-32002`.
  - Linear issues have **one** assignee: more than one in a write is `-32002` ("Linear issues have a single assignee"); `[]` clears it.
  - `me` resolves to `viewer.displayName`, memoized per process. `InitializeResult.authenticated_user` carries it only when `ready_assignee = "me"` (§3.1).
  - `ready_assignee` is `me` or a display name, never an email (§2): core matches it literally against `assignees`.
  - On `ticket.create`, `create_assignee` applies when no `assignees` are given.
  - When `ready_assignee` is configured, `ticket.list` with `status: ready` returns only issues assigned to that user (client-side, case-insensitive); unfiltered listings stay complete for the mirror. Listings that cover `ready` add the bounded `ready but unassigned` diagnostic as on GitHub (§5.4).
- **Blockers (`blockers: true`):** native `blocks` relations.
  - B blocks X ⇔ X has an `inverseRelations` node with `type == "blocks"` whose `issue` is B. Other relation types are ignored.
  - Add: `issueRelationCreate({issueId: B, relatedIssueId: X, type: blocks})`. An existing edge is a no-op.
  - Remove: find the relation id, then `issueRelationDelete(id)`. An absent edge, or a not-found delete, is a no-op.
  - Resolved ⇔ the blocker's state type is `completed` (archived or not). `canceled` never resolves (§1); neither does an archived-open blocker.
  - Cross-team (`OPS-7`) and out-of-scope blockers can be read **and** written: one workspace is one tracker, and the relation lives on our issue. They resolve by their own state type; `state_map` applies only to our team.
  - Canonical order: our team by number, then others by `(team key, number)`; `unresolved_blockers` keeps the same relative order.
  - Truncated relations (`hasNextPage`) are fetched in full (`AbIssueRelations`) before projecting. Blockers are never partial.
- **Integration Tree (`integration_tree: true`):**
  - `kind = "node"` ⇔ the issue carries a label named exactly `node` (§6.4).
  - `parent_id` = the Linear `parent` when it is in **our team** and carries the exact `node` label, whether or not it carries `scope_label` (§1, "Relations may cross scope"). A cross-team parent reads `null` with no extra request; a same-team non-node parent is plain Linear grouping and reads `null`.
  - Write with `issueUpdate(parentId)`; clear with `parentId: null`. An out-of-scope same-team node parent can be set and cleared.
  - Writes validate before mutating:
    - the target parent exists, is in our team and has exact `node` ("promote it first"); a cross-team `--parent` is `-32002` ("cross-team parents must be set in Linear");
    - no self-parenting and no cycle: an ancestor walk of at most 10 hops with a visited set; a cross-team ancestor ends the walk;
    - an issue already under a cross-team or non-node parent is refused ("remove it there first"); re-setting the current parent is a no-op;
    - a `node` with children cannot be demoted to `work` (the only place children are queried, `AbIssueChildren`).
  - Clearing the parent removes only a same-team node parent; anything else already reads `null` and is a no-op.
- **Relation reference policy:**

  | Reference | Create relation | Read | Remove |
  |---|---|---|---|
  | Our team (`ENG-n`, `n`) | allowed | `ENG-n` | allowed |
  | Other team (`OPS-n`) | blockers: allowed; parents: `-32002` | `OPS-n` blocker (resolved by its own state type); parent → `null` | blockers: allowed; parents: no-op |

- **Write phases and failure semantics** follow §5.4:
  - A **validation phase** of pure checks and reads (state resolution, label inspection, assignee lookup, blocker and parent targets, tree walks) makes every refusal (`-32001` / `-32002` / `-32003`) before any write.
  - The **write phase** creates any missing labels first, then runs the issue mutations (`issueCreate` / `issueUpdate`, relation writes, the staged ready move) in a fixed order. Updates send only changed fields.
  - **Staged create** is needed only for a `ready` create with `blocked_by`: `issueCreate` in the triage-equivalent state (already carrying `parentId`, which `IssueCreateInput` accepts), then attach the blockers, then move to the ready state, so no watcher sees it ready and unblocked. A `ready` create with only a parent is a single `issueCreate`.
  - Failures after the first write are **execution failures**: earlier writes stay applied, the error keeps its mapped code, and the message names what was done (`ENG-42 (url) was created and left in triage, but attaching blocker ENG-7 failed: …`). After relation writes the issue is re-read, and a hydration failure fails the whole call, so core never mirrors a partially hydrated ticket.

### 6.6 Polling & Rate Limits (`watch.start`)

`watch.start` runs the same configuration/credential gate as every request (failures return `-32002` / `-32004`, and core retries with backoff), then starts a worker thread polling every `poll_interval_seconds`. Linear has no conditional requests, so re-reading the full listing every poll would spend rate limit for nothing; the watch is a **hybrid**:

- **Full reconcile poll:** the first poll, every 10th poll, **and** every poll until a clean `event.snapshot` has been sent and the high-water mark (`hwm`) is seeded.
  - Lists open in-scope team issues (state type not `completed` / `canceled`, `includeArchived: false`), hydrates them like `ticket.list` (shared code) and diffs against the last committed projection.
  - The first poll with no transient omissions sends `event.snapshot`; over 64 MiB it falls back to per-ticket upserts plus `snapshot_too_large` (§5.5).
  - **Departures:** a projected ticket missing from the listing is re-read with `issue(id: <uuid>)` and classified in this order:
    1. not found or trashed → removed `deleted`;
    2. archived in an open state → removed `archived`;
    3. team changed → removed `transferred`;
    4. lost `scope_label` → removed `out_of_scope`;
    5. `completed` / `canceled`, or a state `state_map` reads as `done` / `closed` → one terminal upsert as `done` / `closed`, then dropped from the projection (the same test `ticket.list` applies);
    6. still open (listing lag) → carried forward; a transient read failure → carried forward with an `omitted` diagnostic.

    Scope and team are checked before open/closed, as on GitHub (§5.5), so an issue that left the team or the scope before closing is removed rather than upserted as terminal.
- **`hwm` seeding:** the `Date` header of the full poll's first response (server time, captured before the listing). The 5 s overlap is applied only when building the delta query. An empty listing still seeds it. A missing or unparseable header leaves it unseeded and the next poll is full again; the local clock is never used.
- **Delta polls** in between:
  - `issues(filter: {team, updatedAt: {gte: hwm − 5s}}, includeArchived: true, first: 25)`, paged, with **no** scope filter so label loss is seen.
  - Each hit goes through §6.3's classifier: live and in scope → upsert if changed; terminal → terminal upsert if projected; gone → removal if projected; out of scope → `out_of_scope` removal if projected.
  - Projected tickets whose `blocked_by` or `parent_id` name a changed issue are re-hydrated, so `blockers_resolved` flips within one delta poll.
  - `hwm = max(hwm, max updatedAt seen)`, all server time. Cross-team blocker changes, and issues moved to another team (which leave the team-filtered delta), converge by the next full reconcile.
- **`ready_unassigned`** is computed over the watch's full draft projection on both poll kinds, so it stays stable and edge-triggered.
- **Transactional, per generation, deduplicated** exactly as §5.5: a poll builds a draft and commits it at the end; a rate limit, auth failure or cancellation discards it. Diagnostics are deduplicated by `(code, message)` against the previous committed poll. Projection, `hwm`, poll counter and snapshot flag live in process memory per watch generation, so each `watch.start` begins with a full poll.
- **Rate limits:** GraphQL `extensions.code == "RATELIMITED"` (HTTP `400`) or HTTP `429`. The cooldown ends at the max of `X-RateLimit-Requests-Reset` / `X-RateLimit-Complexity-Reset` (epoch ms) present, else after 60 s. While it is active a poll sends nothing. Diagnostics are edge-detected: `rate_limited` (warn, `paused until <epoch seconds>`) when the cooldown opens or extends, `rate_limit_cleared` (info) when it ends.
- **Bounded backoff:** after `n` consecutive transient `poll_failed` polls the next delay is `min(interval × 2^n, max(interval, 300 s))`; a successful poll resets it. Auth and configuration failures are `poll_failed` at `error` level.
- **Diagnostic codes:** `poll_failed`, `omitted`, `ready_unassigned`, `snapshot_too_large`, `rate_limited`, `rate_limit_cleared`.
- **Testing seams** (not user settings; core strips `AB_*`, so inject through an `env` wrapper in `[tickets].command`):
  - `AB_LINEAR_API_URL` overrides `https://api.linear.app/graphql`.
  - `AB_LINEAR_POLL_INTERVAL_MS` overrides the interval (milliseconds, at least 50).

### 6.7 Query Complexity Budget
Linear rejects any query scoring over **10,000** complexity points. Every `ab-tickets-linear` query stays within **8,000**.
- **Cost model** (Linear's): 0.1 per scalar, 1 per object, `1 + first × node cost` per connection; an omitted `first` counts as 50, so every connection passes it explicitly.
- **Shapes:**
  - Outer pages are `first: 25`; nested `labels(first: 20)` and `inverseRelations(first: 20)`, with `hasNextPage` follow-ups (`AbIssueLabels`, `AbIssueRelations`, `first: 100`).
  - `parent` is narrowed to `parent { id identifier team { key } labels(filter: {name: {eq: "node"}}, first: 1) { nodes { name } } }`; the exact name is re-checked client-side.
  - `children` appears only in the demotion check (`AbIssueChildren`, `children(first: 1)`).
  - One shared `IssueFields` fragment (≈ 131 points per issue). `searchIssues` returns `IssueSearchPayload { nodes: [IssueSearchResult!]! }`, a distinct type, so search uses a matching `IssueSearchFields` fragment decoded into the same model.
- **Worst cases:** a listing, delta or search page ≈ 3,280 points (25 × fragment); a single issue read or mutation ≈ 131–133; `AbIssueRelations` ≈ 463; `AbTeam` ≈ 144; `AbLabels` ≈ 101.
- **Enforcement:** a unit test estimates every query constant at maximum variables and asserts ≤ 8,000, and both mock servers refuse an over-budget query with a Linear-shaped `QUERY_COMPLEXITY` error. A real `QUERY_COMPLEXITY` from Linear is `-32006` with a sanitized message, so a miss is loud, not silent.

### 6.8 Distribution
- `ab-tickets-linear` is built, packaged and resolved exactly like `ab-tickets-github` (§5.6): a `default-members` entry, shipped in every release archive and every `@defrex/autobuild-<platform>` npm package (`bin/ab-tickets-linear`, mode `0755`), found next to `ab` first, then on `PATH`.
- `cargo install --git` and `cargo binstall` deliver only `ab` ([ADR 007](../decisions/007-distribution.md) known gap).
- `ab-tickets-linear --version` (or `-V`) prints `ab-tickets-linear <version>` and `--help` (or `-h`) prints usage to stdout, both exiting `0`; any other argument (or more than one) prints usage to stderr and exits `2`. With no arguments it serves the protocol on stdio.

### 6.9 Search (`ticket.search`)
The adapter advertises `capabilities.search = true` and uses Linear's native full-text search, `searchIssues(term:, filter:, first: 25, after:, includeArchived: true)`. Query semantics are Linear's (§3.2).
- **Filter:** our team, the scope label when set, and the exact state ids for `status` when set (native states mean no over-fetch).
- **Paging:** pages of 25 until `limit` survivors are collected, results run out, or `ceil(limit / 25) + 1` pages have been read (at most 5 for `limit = 100`). Each page stays within the complexity budget (§6.7).
- **Post-filters** (correctness never depends on Linear's filter): drop other teams, out-of-scope, trashed and archived-open issues (§6.3), and any whose canonical status does not match `status`.
- Linear's rank order is kept; results are truncated to `limit` (clamped to 1–100).
- An empty query is `-32002`. A rate limit is `-32005` with `retry_after_seconds`.

---

## 7. CLI & TUI Surface

- **CLI (`ab ticket`):**
  - `ab ticket create <title> [--body <text> | --body-file <path>] [--status triage|icebox|ready|...] [--target <branch>] [--label <l>...] [--priority urgent|high|normal|low] [--assignee <u>...] [--kind work|node] [--parent <id>] [--blocked-by <id>...]` (`--priority` and `--kind` are optional and omitted on the wire unless explicitly provided, defaulting locally to `normal` / `work` so plain creation succeeds against adapters declaring `priority: false` or `integration_tree: false`)
  - `ab ticket list [--status <status>] [--all]` (default omits `done`/`closed`; `--status icebox` lists parked items cleanly)
  - `ab ticket search <query> [--status <status>] [--limit 1..100]` searches tickets for duplicates or related work across **every status** (including `done`/`closed`) unless `--status` is passed; `--limit` defaults to 30. Human output uses the `ab ticket list` line format, and `--json` prints the same `{"tickets": [...], "diagnostics": [...]}` envelope.
    - **Query semantics are adapter-defined** (§3.2); plain words work everywhere.
    - **Local source:** every whitespace-separated term must match the ticket's id, title, body or one of its labels (terms ANDed, fields ORed) as a case-insensitive substring. SQLite folds ASCII case only, and `%` / `_` / `\` match literally. Results are most recently updated first.
    - **External sources:** `ticket.search` (§3.2), in the adapter's order. Results are mirrored like `ab ticket list` (a read write-through that never posts to `#intake`). An adapter without `capabilities.search` gets the actionable error in §3.1. The GitHub adapter takes GitHub Issue Search syntax, where plain words match title, body and comments and labels need `label:<name>` (§5.7); the Linear adapter uses Linear's full-text search (§6.9).
  - `ab ticket show <id>` (displays status, priority, labels, assignees, blockers, kind/parent, external URL, and body). A missing ticket exits nonzero with `ticket not found: <id>`, naming the adapter's `resolved_id` when it supplies one (e.g. `#999` for `ab ticket show 999`, `ENG-999` on Linear).
  - **Adapter diagnostics:** `ticket.list` / `ticket.search` / `ticket.get` `diagnostics` are always printed to stderr, one `warning: ticket adapter: <text>` line each, before any stdout, in both human and `--json` modes. Control characters are stripped for the terminal; text is not truncated. (Diagnostics from create/update/block/unblock and `ab build start` are not yet surfaced.)
  - **`--json` shapes:** these commands print an envelope that carries the raw diagnostics:
    - `ab ticket list --json` / `ab ticket search <query> --json` → `{"tickets": [Ticket, ...], "diagnostics": [string, ...]}`
    - `ab ticket show <id> --json` → `{"ticket": Ticket | null, "diagnostics": [string, ...]}`. A missing ticket prints `{"ticket": null, "diagnostics": [...]}` and still exits nonzero. Transport and other adapter errors print no JSON.
    - The local source always reports `"diagnostics": []`.
    - **Migration (T-43; previously a bare array / bare ticket):** `ab ticket list --json | jq '.tickets[]'` (was `jq '.[]'`); `ab ticket show <id> --json | jq '.ticket'` (was `jq '.'`).
  - **Body input:** `--body-file <path>` reads the body from a file, and `-` on either `--body` or `--body-file` reads stdin to EOF. Content is kept byte-exact and must be UTF-8. The two flags conflict, and a body that cannot be read fails before anything is written. An omitted body stays `""` on create and unchanged on update; an empty file or empty stdin sets an empty body.
  - `ab ticket update <id> [--title ...] [--body ... | --body-file <path>] [--status ...] [--target ...] [--labels <csv>] [--priority ...] [--assignees <csv>] [--kind work|node] [--parent <id> | --clear-parent]`
  - `ab ticket block <id> --by <blocker_id>` / `ab ticket unblock <id> --by <blocker_id>`
  - `ab ticket validate` (and `ab doctor`, [ADR 022](../decisions/022-agent-driven-init-and-doctor.md)): invokes `ticket.validate` on the configured adapter and prints actionable errors/warnings.
  - **Portable export & import (§7.1):** `ab ticket export <dir> [--status <s,...> | --all] [--force]` and `ab ticket import <dir> [--status <s,...>] [--dry-run] [--map-file <path>]`; both take the global `--json`.
- **Native TUI (`src/tui/`):**
  - Top header pipeline counts remain `<N> active · <M> queued · <K> triage` (excluding `icebox` from `triage` and `queued` so parked work never looks urgent).

### 7.1 Portable Export & Import (`ab ticket export` / `ab ticket import`)

Nominal upgrades that stay on the same ticket provider (e.g. Autobuild 1.x GitHub Issues → 2.0 GitHub Issues, using the aligned default `scope_label = "autobuild"`, or 1.x Linear → 2.0 Linear, which reads the same team) require **no** ticket export or import: Autobuild 2.0 reads the existing tracker directly. Export and import exist for switching ticket providers (e.g. `local` ↔ `github` ↔ `linear` ↔ `command`) and for migrating off retired 1.x stores (`source = "file"`, `source = "hosted"`, or 1.x `ab ticket export` archives):

- **`ab ticket export <dir> [--status <s,...> | --all] [--force]`:**
  - Reads tickets from the configured `[tickets].source` and writes a portable, human-readable bundle into `<dir>`.
  - **Selection:** open statuses by default (`triage`, `icebox`, `ready`, `in_progress`); `--all` adds `done`/`closed`; `--status` exports exactly a comma-separated set and conflicts with `--all`. An empty `--status ""` is rejected. Closed tickets are only fetched from the source when the selection includes `done` or `closed`.
  - **Layout:** `<dir>/manifest.json` plus `<dir>/tickets/<file>.md`. Tickets sit in a subdirectory so a bundle is never confused with 1.x `<state>/` directories, and `id-map.json` can live at the root.
    - `manifest.json`: `{ format: "autobuild-tickets", version: 1, source, adapter?, base_branch, exported_at, autobuild_version, statuses, ticket_count }`. `source` is the exporter's `[tickets].source`, `statuses` the effective filter, and `ticket_count` lets import detect a truncated bundle.
    - Ticket files: TOML frontmatter between `+++` fences (the 1.x fence, so one parser reads both), then the body byte-exact. Keys are the canonical snake_case fields: `id`, `title`, `status`, `priority`, `labels`, `assignees`, `kind`, `parent_id`, `blocked_by`, `target_branch`, `external_url` (`parent_id` and `external_url` omitted when null), plus informational `created_at`/`updated_at` that import ignores.
    - File names are the ID with a leading `#` stripped, `/` and `#` replaced by `-`, other characters outside `[A-Za-z0-9._-]` replaced by `_`, and `-2`, `-3`, ... on collisions. The real ID lives in the frontmatter.
  - **Destination:** a missing or empty `<dir>` is fine; a non-empty one needs `--force`; a file is refused. This pre-flight runs before the ticket source is read.
  - **Publication:** ticket files are staged into `tickets.tmp-<token>/` and the manifest into `manifest.json.tmp-<token>`. Only after staging succeeds does `--force` remove the old `manifest.json` (first) and `tickets/`; the staged directory is then renamed into place and the manifest renamed **last**, so `manifest.json` is the completeness marker. A failed export leaves any previous bundle intact. `--force` never deletes anything but `manifest.json`, `tickets/` and stale `tickets.tmp-*` / `manifest.json.tmp-*` entries (swept before staging); `id-map.json` and other files stay.
- **`ab ticket import <dir> [--status <s,...>] [--dry-run] [--map-file <path>]`:**
  - **Layout detection** is fail-closed and ordered:
    1. `<dir>/manifest.json` present → it must be a valid 2.0 manifest (JSON, `format = "autobuild-tickets"`, a known `version`, and exactly `ticket_count` files in `tickets/`), otherwise import errors. There is no fallthrough to 1.x.
    2. `<dir>/.ab-migration.json` present → an **Autobuild 1.x `ab ticket export` archive**. Its `roles` decide each state directory's status: the first role in 1.x priority order (`done` → `done`, `rejected` → `closed`, `claimed` → `in_progress`, `ready` → `ready`, `backlog` → `icebox`, `triage`/`proposal`/`create` → `triage`).
    3. `<dir>/tickets/` without either manifest → error: an interrupted 2.0 export, never read as a 1.x store.
    4. Subdirectories holding `+++`-fenced `*.md` files → an **Autobuild 1.x `source = "file"` directory** (e.g. `.autobuild/tickets/<state>/*.md`).
    5. Anything else → error naming the expected layouts.
  - **1.x mapping:** without roles, state directory names map case-insensitively (`triage`/`proposal` → `triage`, `backlog`/`icebox` → `icebox`, `ready`, `doing`/`in-progress`/`claimed` → `in_progress`, `done`, `rejected`/`not-planned`/`canceled`/`closed` → `closed`); an unknown name maps to `triage` with a warning. A `triage` ticket carrying the `"rejected"` label becomes `closed`. `target` is the parent, `blockedBy` the blockers. Non-empty 1.x `comments` are appended to the body under `## Imported comments`, non-empty `issueLinks` become a footer note, and attachments are counted and warned about but never imported.
  - **Validation:** malformed frontmatter, a missing `id` or `title`, duplicate IDs, and invalid status, priority or kind values are all reported together, and nothing is written.
  - **Selection:** every status in the input by default; `--status` filters on the mapped 2.0 status. The selected tickets are the only universe for relations: a parent or blocker outside them resolves through the id-map when it was imported before, and is otherwise warned about, dropped and recorded in the body footer (`Unmapped blockers: …` / `Unmapped parent: …`). A self-blocker, or a parent that is not a `node` ticket, is treated the same way.
  - **Topological creation & ID remapping:** pure integration-tree cycles and pure blocker cycles are errors that name the cycle. Tickets are then created in Kahn order over parent and blocker edges (ties in natural ID order), so each create already carries its remapped `parent_id` and `blocked_by` in a single write. A mixed cycle (e.g. a node blocked by its own child) is broken by creating the earliest remaining ticket whose parent already exists and **deferring** its pending blocker edges, which are attached with `ticket.add_blocker` after every ticket exists. The order and the deferred edges are computed over all selected tickets, including already-imported ones, so a resumed import still attaches them.
  - **Create requests** go through the normal ticket create path, so `create_labels`, `create_assignee` and `scope_label` apply and `ready` tickets are announced in `#intake`. `priority` and `kind` are sent only when not `normal`/`work`, and `target_branch` only when it differs from the bundle's `base_branch`. `external_url` is never sent.
  - **Provenance:** every imported ticket gets an origin footer at create time, `---` then `Imported from <origin>:<old_id>` (plus ` (<old external_url>)` when known) and any notes. It is always appended because new IDs are assigned by the target during the create, so the footer cannot depend on them. The origin is the bundle's `source` (e.g. `local`), `1.x-<source>` for 1.x exports (e.g. `1.x-github`), or `1.x-file`.
  - **Idempotency (`id-map.json`):** `{ version: 1, origin, target_source, entries: { old: new }, applied_blocks: [[dependent_old, blocker_old]] }`, at `<dir>/id-map.json` or `--map-file <path>`. It is written once up front (so an unwritable location fails before any ticket exists), after each successful create, and after each deferred blocker. Re-running the same command skips mapped tickets and already-applied deferred edges, so an interruption can duplicate at most the one in-flight ticket. A map written for a different origin or target source is refused. Entries are trusted, not re-checked against the tracker.
  - `--dry-run` reads the bundle and any id-map, prints the planned statuses, hierarchy and warnings, and writes nothing (no tickets, no map, no adapter process). Plan errors exit 1 in both modes; `--json` prints the report (`steps`, `would_create`, `created`, `skipped`, `deferred_blocks`, `warnings`, `errors`) either way.
  - Imported `in_progress` tickets have no 2.0 build and are warned about; move them to `ready` to dispatch them.

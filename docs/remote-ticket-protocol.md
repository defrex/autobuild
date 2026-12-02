# Hosted ticket protocol

A conforming hosted instance implements this normative remote ticket contract
for the complete `TicketSource` port without
exposing backend credentials. It shares the Autobuild and remote protocol
version headers with the remote BuildStore. The version must be in the
published service window and the protocol must
match its recorded release-line identity (`6` for published 1.2 and 1.3 clients).

A published release line stays supported by a service until both at least two newer minor lines have been published and 90 days have passed since the first release of the line that superseded it. The rule spans majors: a new major keeps supporting earlier lines on the same terms. The policy floor is 1.2: lines before 1.2 are refused regardless of publication dates because their clients rebuild server state from the journal. Lines newer than the service stay unsupported (service first). Supported means the published clients of that line can use the service’s retained protocol handlers and read its reduced answers in the shapes their released clients accept.

Stable patches never reset a line’s first-publication date. Only actually published
lines at or below the service line count; prereleases do not start retirement clocks.
Publication facts survive removal of retired identities, contracts, and handlers.
Patch releases must retain their line’s protocol identity. Unknown historical
protocol identities are refused independently of the numeric window.
Stable and prerelease service and client identities share their numeric major/minor
line. Malformed or missing identities, build metadata (`+…`), prefixes and
whitespace are refused with HTTP 409.
A newer client receives an instance-upgrade diagnostic; a client below the window is
told to upgrade the project's Autobuild. Diagnostics name the service version
and supported range.

Unauthenticated `GET /health` publishes `ok`, `autobuildVersion`,
`protocolVersion`, and `supportedClientRange: { minVersion, maxVersionExclusive }`.
Range endpoints remain stable versions. The range is inclusive at the minimum
and exclusive at the maximum; a 1.3.x
service publishes `>=1.2.0 <1.4.0` until later publication facts permit retirement.
The service reads the clock for each decision, so retirement needs no redeploy. Health needs no credentials, version
headers, or available backend.

## Authentication and context

Every request is `POST /tickets/<operation>`, has `Content-Type: application/json`,
and requires `Authorization: Bearer <project credential>`. Authentication and
registration checks precede body parsing and source construction. Owner admin
is the explicit cross-project exception; internal operator signatures have no
ticket authority. Clients may also send the optional, diagnostic
`X-Autobuild-Caller` attribution header described in the remote store
protocol's transport conventions; the service never authorizes on it.

Project credentials are opaque `abp_1_<id>_<secret>` bearer values bound to one
registered normalized repository. The service stores only a SHA-256 digest of
the random secret, plus project, creator, creation time, last use, expiry and
revocation metadata. It checks credential status and project registration on
every request. Registry, grant authentication and adapters share one full
registration/deletion admission per repository within that request; the next
request admits afresh. Each mutation transaction checks and locks the admitted
generation before writing. Deletion invalidates that generation with its initial
purge, so a later transaction in the same request may be refused atomically;
earlier committed operations remain committed. Reads need no further admission.
Revocation takes effect on the next request without affecting
other credentials. Unknown, expired or revoked credentials receive `401 auth`;
removed projects receive `403 auth` with `project not registered` when the
repository is established independently. Permanent project deletion removes
credentials, so old credentials receive `401` unknown or revoked credential,
including on `/connect/v1/status`, and remain invalid after reconnection.
See [permanent project deletion](operator-api.md#permanent-project-deletion)
for purge, retry and generation-bound confirmation semantics.

Obtain a project credential with `ab connect <instance-url>` or from the
instance, and use `AB_TOKEN` on non-interactive clients. Interactive connection
saves the credential outside the repository. Retired credential formats are
refused with a credential-format-changed diagnostic; supported old protocol
shapes still require current credentials. Compatibility does not restore retired
authentication. Versioned, attributed owner-admin credentials are an explicit
cross-project exception and must never be supplied to build agents.

Hosted tickets, comments, blockers, creation-key deduplication and assets belong
to exactly one registered project, even when projects use the same team key.
Project credentials select that repository. An optional `context.repo` selector
must match the credential's project; mismatches are 403. Owner admin requests
require this selector and registration is checked before configuration is read.
Internal operator credentials remain forbidden on machine ticket routes.

Hosted ticket attachments use the ticket service's existing repository-keyed
asset routes with the ticket connection's URL and credential, independently
of the build store. Names, revisions, tombstones and service limits are
unchanged. Existing service attachments need no migration; old local
attachments are not moved or used as a fallback. A claim or ticket spec re-pin
copies exact revisions into immutable chunked repository artifacts in the
destination build store. Build pins reference explicit snapshot manifests;
build-scoped asset reads need no ticket credentials. Old pins without snapshot
references keep their existing ticket-row lookup.

The strict request envelope is:

```json
{
  "context": {
    "teamKey": "ENG",
    "claimedState": "Doing",
    "createState": "Triage"
  },
  "input": {}
}
```

`teamKey` remains required for older client compatibility. It and the optional
`claimedState` / `createState` fields are ignored as policy inputs. The service
loads the project's durable independent ticket policy. Project authority publishes
version 1 policy through `POST /tickets/policy`, using the usual context/input
envelope. The input contains only `version` and `tickets`: source, teamKey,
readyState, triageState, claimedState, doneState, createState, proposalState,
optional readyLabels, the optional backlogState and rejectedState roles, and
optional createLabels (present only when nonempty). URL,
secrets, and pipeline configuration are rejected.
Only project or owner authority can publish. This does not append BuildStore
history. Registration removal invalidates policy and grants from that registration.

For compatibility, projects without independent policy use their latest uploaded
dispatcher configuration with the old `Backlog`, `Doing`, `Done` defaults.
New policy defaults are `triage`, `ready`, `doing`, `done`; create/proposal follow
triage. States are persistent project data, including empty states and optional
one-line purposes. Configured role names always exist; removed roles remain as
custom states and keep their tickets. Explicit settings preserve state spelling.
State lookup prefers an exact match, then a unique case-insensitive match;
unknown or ambiguous names are refused. Lists order configured triage, ready,
doing, done first (deduplicated), then other names alphabetically.

`backlogState` and `rejectedState` have no defaults: an unset role holds no state,
and a policy that names neither behaves exactly as before. Each must differ,
case-insensitively, from the ready, claimed, done, triage and proposal states and
from the other; a publish that overlaps is refused with `400` naming the keys.
A named role's state is created when missing. Role names match existing states
case-insensitively, so `backlogState = "icebox"` next to an existing `icebox` (or
`Icebox`) state creates nothing: that state and its tickets now hold the role.
Removing a role leaves its state in place as a custom state. Operator and MCP
ticket tools resolve role moves through these policy names.

Clients that understand the roles send `x-autobuild-ticket-policy-roles: 1`. With
it, a publish is the complete policy, and omitting a role clears it. Without it,
as from released 1.2–1.4 clients, each omitted role keeps its saved value for the
same registration, so an older client never erases a newer client's mapping. If
a kept role would then name the same state as a lifecycle name that publish
sets, the service keeps the whole saved policy unchanged, answers
`200 { "ok": true }`, and records a diagnostic naming the colliding keys. A
policy read (`input: null`) includes the roles only with the header. Every
`/tickets/*` response, including errors, carries
`x-autobuild-ticket-policy-roles: 1`; a client publishing a role that receives
`400` without it reports that the service predates policy roles.

`createLabels` is `[tickets].createLabels`: the service's own operator ticket
create (MCP and `POST …/tickets`) unions it into the labels a create names.
Clients that understand it send `x-autobuild-ticket-policy-create-labels: 1`,
independently of the roles header. With it, a publish is complete and omitting
`createLabels` removes it. Without it, as from every client released before the
field, a saved `createLabels` is kept, and a policy read omits it. Every
`/tickets/*` response carries `x-autobuild-ticket-policy-create-labels: 1`; a
client publishing `createLabels` that receives `400` without it reports that
the service predates createLabels in ticket policy.

`[tickets] url` selects the ticket service independently of the build store;
otherwise the selected remote build store is used. A local build store requires
an explicit ticket URL. Credentials are resolved for that selected service.
`ab connect --tickets URL` registers and publishes policy before any dispatcher run.

`POST /tickets/grants` issues, renews or revokes short-lived, digest-stored ticket
grants. Project authority issues runner grants scoped to project and execution;
runners may issue only read-only phase children bound to themselves. Runner grants
allow read and create; phase grants allow read only. Policy, claim, moves, comments,
updates, blocker changes, BuildStore, and credential administration are denied.
AB_TICKET_URL and AB_TICKET_TOKEN carry this authority separately from AB_STORE and
AB_TOKEN. Revocation, expiry, parent revocation and registration changes invalidate
grants. Existing combined-service BuildStore delegation remains supported.

The service never contacts Linear or relays external trackers. If the project's
source is Linear, GitHub, file or another non-hosted source, machine HTTP, operator and
MCP ticket surfaces refuse with a message naming that project and source: its
tickets live in its own source, accessed directly by its dispatcher. This is a
409 conflict, not an empty queue. The dispatcher's direct adapters are unchanged.
Configuration refusals carry a `code`: `external-ticket-source` for a non-hosted
source, `no-dispatcher-run` when a project has neither a published ticket policy
nor any recorded dispatcher run, and `effective-config-unavailable` for other
missing or unreadable configuration.

## Operations

The operation names and `input` values are:

| Operation | Input | Successful response |
|---|---|---|
| `states` | `{}` | `{name, tickets, about?}[]`, including empty states |
| `add-state` | `{name, about?: string}` | `{state: {name,tickets,about?}, created: boolean}` |
| `state-counts` | `{names: string[]}` (1–16) | `{name, tickets}[]` for the names that resolve |
| `list-ready` | `{labels?: string[], state?: string}` | `TicketListing` |
| `list-targeting` | `{nodeId: string}` | `TicketListing` of every state |
| `list-page` | `{criteria: {labels?, state?, excludeLabels?, since?, until?}, page: {limit, offset?, order?}}` | `TicketPageListing` (`{tickets, diagnostics, total}`) |
| `search` | `{text, state?, labels?, limit, cursor?}` | `{tickets: {id, title, state?, labels, kind, target?, priority?}[], cursor?, diagnostics}` |
| `get` | `{id}` | `Ticket \| null` |
| `claim` | `{id}` | `{claimed: boolean}` |
| `comment` | `{id, body}` | `{ok: true}` |
| `transition` | `{id, state}` | `{ok: true}` |
| `create` | `{draft, options?}` | `Ticket` |
| `update` | `{id, patch}` | `{ok: true}` |
| `add-blocker` | `{id, blockerId}` | `{ok: true}` |
| `remove-blocker` | `{id, blockerId}` | `{ok: true}` |
| `dependency-states` | `{ids}` | `DependencyState[]` in input order |

Requests and responses reject unknown fields. Tickets include `ref`, optional
`creationKey`, `title`, `body`, optional `state`, `labels`, and optional
`blockedBy`. The client projects every returned `ref.source` as `hosted` while
preserving backend ids, URLs, titles, lifecycle values, labels, creation keys,
and blockers.

Ticket body strings are opaque. Clients, JSON handling, the service, and the
database backend must not trim or normalize bytes, newlines, Unicode, blank
lines, or trailing whitespace.

## Readable ticket identity

New hosted tickets use `<teamKey>-<n>`, for example `ENG-1`. The effective
project configuration supplies the literal prefix; the request's `teamKey`
does not choose it. Numbers start at 1 in each project, increase atomically
across concurrent creates, and are never reused after individual ticket deletion. Permanent project deletion removes the counter; an approved reconnection starts at 1. Projects sharing
a team key have independent counters. Changing `teamKey` affects only future
ids and continues the same numbering; existing ids retain their captured prefix.

Every ticket operation, CLI command, MCP tool and blocker input accepts readable
ids in any letter case. Legacy storage ids (such as `ticket-<uuid>`) remain
aliases, including references in existing builds, harvest records and assets.
Current ticket and blocker output uses the canonical readable id. The exception
is `dependency-states`: each result's `id` echoes the requested id for correlation,
while its `blockedBy` edges are canonical. Raw historical events and artifacts
remain unchanged. These rules apply only to hosted tickets, not file or Linear ids.

## Errors and conformance

Errors are JSON `{ "error": string, "kind": "validation" | "not-found" |
"auth" | "conflict" | "internal" | "unavailable" }`. Authentication runs before
body parsing or backend construction. Responses never include exception causes,
stacks, environment values, or credentials. Client 401/403 responses become
`AuthError`; other backend messages remain actionable.

A hosted service answers `503` with kind `unavailable` and a `Retry-After`
header in seconds when its database is saturated (no free connection slots, or
a pool acquisition timed out) or when the service is shutting down. The
response carries no backend detail.

The client retries transient failures exactly as the store client does: a
`429`, `502`, `503`, `504`, a `500` with `kind: "internal"` or no protocol body,
or a transport failure, at most three attempts within one 10 s bound.

- **Retried on any transient failure:** `policy`, `list-ready`,
  `list-targeting`, `list-page`, `search`, `states`, `state-counts`, `get`,
  `dependency-states`, `transition`, `update`, `add-blocker`, `remove-blocker`,
  `mutate-if-revision`, and `create` with an idempotency key. Each is a read or
  a set-or-replace write; a repeated revision check fails as a typed conflict.
- **Never retried after a response:** `claim`, `comment`, `add-state` and an
  unkeyed `create`. They retry only a `429` or a transport failure that
  preceded delivery.
- **Exhaustion** surfaces as `RemoteUnavailableError` with the service's
  message; `AuthError` and the typed protocol errors keep precedence.

A dispatcher publishes `policy` and settles `list-targeting` at its first tick
boundary rather than while it starts, so a transient failure there fails only
that tick.

The shared `TicketSource` contract is normative for protocol implementations.
Project partitions must be isolated. The direct Linear client retains its
separate opt-in GraphQL contract; this protocol does not proxy Linear.

Every ticket returned by list, get, or create requires a boolean `resolved`,
with the same source-native completion semantics as `DependencyState.resolved`.
The client preserves it when remapping ticket references. Missing or non-boolean
values fail wire validation. Client and service follow the published compatibility window.

Legacy 0.9.x and 0.10.x ticket responses omit `resolved` and `blockersResolved`
because those clients use strict decoders without these fields. This projection
applies to list-ready, get, and create responses. Current clients retain the
current required resolution fields; domain and storage types are unchanged.

## Delegated execution credentials

Build and harvest runners exchange project authority for signed, project-bound
execution and phase credentials through `/credentials/delegate` (see the remote
store protocol). Build-runner and build-phase credentials cannot call any ticket
operation. Harvest-phase credentials permit only list-ready, list-targeting, get
and dependency-states. Harvest-runner credentials permit those reads plus create
for filing proposals. Claim, comment, transition, update, add-blocker and
remove-blocker require project or admin authority; their access is unchanged.
Denied delegated calls return 403 with an error naming the grant kind and
operation before body parsing or source construction. Lifecycle retirement and
project removal are also checked before parsing or source construction.

Ticket admission and assets use the authenticated project, including for
delegated harvest grants.

Custom state creation uses `/^[a-z][a-z0-9-]{0,39}$/`; an optional purpose must
be one nonblank line. A duplicate in any letter case is refused without
changing purpose. `add-state` requires project or owner machine authority;
ticket grants and harvest delegations can read states but cannot create them.
`state-counts` returns bounded per-state totals only, never ticket rows, with
each name resolved exactly or by one case-insensitive match. It requires project
or owner authority, not ticket grants or harvest delegations. A source without
state counts answers 409 conflict, with no listing fallback.
Request context cannot supply lifecycle policy or insert another project's
states. These operations use the existing wire version and strict envelopes.

## Revision-checked ticket writes

Every ticket read includes an opaque `revision`. Pass it as `expectedRevision`
(on MCP/operator requests) or `--expected-revision <opaque>` on `ab ticket update`,
`move`, `block` and `unblock`. A stale write fails without changing anything and
reports the current revision. Omission preserves unguarded behavior. Blocker
checks cover the entire batch. Dispatcher moves remain unguarded and change the
revision. Sources without guarded writes, including Linear and GitHub, refuse
supplied revisions rather than ignoring them.

`ab ticket edit <id>` opens `$VISUAL`, falling back to `$EDITOR`, using TOML
frontmatter and a Markdown body. Only title, body and labels are editable;
id, blockers, creation key and reference comments are read-only. It saves only
changed fields with the opening revision. Sources without guarded writes,
including Linear and GitHub, re-read the ticket immediately before an
unguarded write and refuse a changed revision, with the no-lock race window of file checks. Unchanged or formatting-only edits
write nothing. On conflict, invalid input or editor failure, the error names an
absolute file path containing the edited text. Read the current ticket and
reapply the intended changes before retrying; conflicts are never merged.

File and Linear revisions fingerprint title, body, canonical label/blocker sets
and state; reverting identical content restores its fingerprint. File checks
re-read immediately before writing, with the existing no-lock race window.
Direct file edits and state-directory moves change revisions. File revisions also
cover structured comments and portable attachments. Legacy file comments change
the body; structured comments preserve it. Separate hosted comments do not change
ticket revisions. Hosted revisions
are monotonic decimal bigint strings, and checks run under the same row lock
and transaction as all requested changes. Hosted reads return a coherent
snapshot of fields, blockers and revision.

### Guarded mutation transport

`POST /tickets/mutate-if-revision` accepts the usual authenticated context and
`input: { id, expectedRevision, mutation }`. Mutation is one of
`{ kind: "update", patch: { title?, body?, labels?, kind?, target?,
priority?: "urgent" | "high" | "normal" | "low" } }`,
`{ kind: "transition", state }`, or
`{ kind: "blockers", operation: "block" | "unblock", ids: string[] }`.
Unknown keys and empty patches are refused. Success returns `{ ok: true }`.
A revision conflict returns HTTP 409 with `kind: "conflict"`, `error`, `id`,
`expectedRevision` and `currentRevision`. Delegated credentials retain existing
permissions: none of the guarded mutation variants grants additional access.
Ticket responses include `revision` only when the request advertises
`x-autobuild-ticket-revisions: 1`. The current hosted client sends this header
on every request and requires revision-bearing responses. Released clients
through 0.12.x omit the header and retain their strict decoder's original
response shape on get, list-ready and create. This explicit capability also
supports new source checkouts that still report version 0.12.0; version alone
cannot distinguish them from released clients. Unknown capability values do
not opt in. Clients before 0.11 also omit the existing resolution projections.
The capability does not change authentication, authorization or the remote
BuildStore protocol version.

## Requested ids for migration

Create options accept optional `requestedId: string` alongside `state` and
`idempotencyKey`. Older clients omit it and responses are unchanged. Unsupported
sources reject supplied ids. Linear is not an import target. GitHub rejects
supplied ids but is an import target: it allocates every issue number itself and
import remaps each ticket to the number GitHub returns, as described in the
migration procedure's GitHub section. File sources keep filesystem-safe ids
exactly and never overwrite an occupied id.

Hosted sources preserve only literal own-team `<teamKey>-<n>` ids, where `n` is a
positive canonical decimal within PostgreSQL bigint bounds. For example,
`AUT-706` in team `AUT` keeps 706; `OTHER-706`, `AUT-01` and `AUT-0` use ordinary
allocation. Overflow canonical numbers are rejected. A matching creation key is
adopted before occupancy checks. A kept number belonging to a different ticket
fails without replacing it. Creation and counter advancement share the existing
project transaction and counter lock. Later automatic numbers exceed both the
counter and highest occupied number; importing a lower number never lowers the
counter. Requested ids require project or owner authority. Ticket grants and
delegated credentials receive 403 for create options containing `requestedId`,
before source construction. Their ordinary create grants remain unchanged.

See the [migration procedure](ticket-migration.md) for preflight, state mapping,
resumption and portable file records.

## Integration tree metadata

Hosted tickets store `kind` (`work` or `node`, default `work`) and optional
`target`, the canonical readable id of a node in the same project. Create accepts
both fields; update and guarded update preserve omitted fields and accept
`target: null` to clear an edge. Targets must exist and be nodes. Self-targets,
ancestor cycles, and demoting a node with targeting tickets (including completed
work) are rejected before any part of a mixed patch is written. Graph mutations
serialize per project in the same transaction as validation and revision checks.
Effective metadata changes increment the revision; equivalent aliases are no-ops.

Ticket responses include these fields only with `x-autobuild-ticket-tree: 1`.
This capability is independent of revision and comment capabilities and of the
client version. Without it, both fields are projected away, preserving historical
strict decoders. Current hosted clients send every capability header and
default absent kind to `work`. Unfiltered listing includes all ticket states and
empty nodes for `ab ticket tree`; dispatch and merge behavior are unchanged.

### Targeted listing

`list-targeting` returns every ticket in every state whose `target` is exactly
`nodeId`, equal to unfiltered `list-ready` filtered by target, read through the
project's target index so its cost follows the node's children rather than the
project's ticket count. An unknown id returns an empty listing. A backing source
without targeted listing answers `409` with `code: "targeting-unsupported"`; the
service never filters a full listing instead. Ticket grants and harvest
delegations may call it wherever they may call `list-ready`.

Every `/tickets/*` response, including errors, carries
`x-autobuild-ticket-targeting: 1`. A current client declares `listTargeting`
only after a response from the service has carried that header, and settles the
decision before use: from the policy sync, or else from one `list-targeting`
probe for the reserved id `~negotiate`, which never names a ticket. An ok
response without the header, or a `404` or `400` refusal of `list-targeting`
without it, means the service predates the operation. Against such a service
the client never declares it, and integration observation uses the exhaustive
listing by that explicit decision. An inconclusive probe (a network failure or
an unmarked gateway error) fails preparation. An ordinary consumer prepares
while constructing the source, so construction fails. A dispatcher prepares at
its first tick boundary: exhausted transient unavailability fails that tick and
preparation runs again at the next one, while any other failure stops the run.
A targeted read the service later refuses fails closed, with no fallback within
the pass.

## Issue links

Hosted tickets store forge issue links as `issueLinks`, an array of
`{ "issue": N, "intent": "closes" | "refs" }` with unique positive issue numbers.
Create, update and guarded update accept the field; intent is required on the
wire. Update replaces the whole set and `[]` clears it. The service stores links
sorted by issue number. Effective changes increment the revision, and rewriting
an identical set is a no-op.

Ticket responses include nonempty `issueLinks` only with
`x-autobuild-ticket-issue-links: 1`, independently of the other capabilities and
of the client version. Without it, links are projected away for historical strict
decoders, and stored links survive their writes. Every `/tickets/*` response,
including errors, carries `x-autobuild-ticket-issue-links: 1`.

`dependency-states` entries for existing tickets include `state`, the blocker's
native state name, only with `x-autobuild-ticket-dependency-state: 1`. Without
it the field is projected away for historical strict decoders. A service that
predates the capability ignores the header and omits the field, which is
optional. Clients apply the configured rejected role to it; the service never
interprets it.

A service whose backing source cannot store links refuses a write naming them,
including `[]`, with `409 { "kind": "conflict", "code": "issue-links-unsupported" }`
before anything is written. A service predating issue links refuses the unknown
field with a `400` validation error and no capability header. Clients report both
as `TicketIssueLinksUnsupported`.

Completed ticket imports record `tickets.migration-recorded` in the selected
BuildStore repository journal, with export identity, origin/destination adapter
names and the actual complete ID mapping. Requested-ID preservation alone does
not establish continuity for in-flight builds; see the migration procedure.

## Priority

Hosted tickets store `priority`: `"urgent"`, `"high"`, `"normal"` or `"low"`.
Create, update and guarded update accept it as an optional field. A create that
omits it files a normal ticket, and an update that omits it never changes it.
Tickets that existed before the field read as normal. A priority change
increments the revision, and rewriting the same value is a no-op.

Ticket responses project priority by the capability headers the client sends,
independently of the other capabilities and of the client version:

| Client sends | Response `priority` |
|---|---|
| `x-autobuild-ticket-priority-levels: 1` | the stored level, on every ticket, `normal` included |
| only `x-autobuild-ticket-priority: 1` | `urgent` stays `urgent`; `high`, `low` and `normal` read as `normal` |
| neither | absent, for historical strict decoders, whose writes never name it and so never clear it |

Search hits carry an optional `priority`, projected the same way and stripped
for clients without the levels header. Every `/tickets/*` response, including
errors, carries both `x-autobuild-ticket-priority: 1` and
`x-autobuild-ticket-priority-levels: 1`.

`list-ready` returns urgent tickets first, then high, then normal, then low,
each level in filing order, for every client. Ordering happens within the
existing listing; it adds no per-ticket reads. `list-ready` stays exhaustive;
paged reads use `list-page`.

Refusals, all before anything is written:

- A service whose backing source cannot store the level answers
  `409 { "kind": "conflict", "code": "priority-unsupported" }`.
- A service predating priority refuses the unknown field with a `400`
  validation error and no capability header.
- A service that stores only `urgent` and `normal` refuses `high` or `low`
  with a `400` validation error and no `x-autobuild-ticket-priority-levels`
  header. The client sends the request; the older service rejects it before
  persisting anything.

Clients report each as `TicketPriorityUnsupported` naming the `hosted` source.
Current clients omit `normal` on create, so a plain create still works against
an older service.

## Paged listing

`list-page` answers one window of the tickets matching `criteria`, from the
backing source's native paging. `limit` and `offset` are nonnegative integers;
`offset` defaults to 0. `order` is `oldest` (the default), which is priority
order: urgent, then high, then normal, then low, each in filing order. `newest`
is newest filed first, regardless of priority. Offset and limit apply after ordering, so
consecutive windows traverse the listing with no omissions or duplicates.
`total` counts every match before slicing, also for a zero limit or an offset
past the end. The service returns the page in the order the source answered;
it does not re-sort it by priority. Cost follows the window, not the project's
ticket count.

A backing source without native paging answers `409` with
`code: "paging-unsupported"`. The service never slices a full listing instead.
`list-page` is an operator listing: it requires project or owner authority, and
ticket grants and harvest delegations receive `403`.

Every `/tickets/*` response, including errors, carries
`x-autobuild-ticket-paging: 1`. A current client declares `listPage` only after
a response from the service has carried that header. It settles the decision on
the response that already finishes preparation (the policy sync or the
targeted-listing probe), with no extra probe, whether preparation runs during
ordinary source construction or at a dispatcher's first tick. An ok response without the header
means the service predates the operation. Against such a service the client
never declares `listPage`, and paged operator listings read `list-ready` and
slice it, as for any source without native paging. A `list-page` request that the
service later refuses with `404` or `400` and no header, or answers with
`paging-unsupported`, or answers with a page that contradicts the request (more
tickets than `limit`, a window beyond `total`, or a malformed body), fails with
`HostedTicketPagingError`. There is no fallback within that call. After a
refusal without the header, the client stops declaring `listPage`, so the next
listing takes the `list-ready` path by that explicit decision.

The capability is additive. It does not change the remote BuildStore protocol
version, and released clients, which never send `list-page`, are unaffected.

## Completion listing

Recently completed work is listed through `list-page` with completion criteria,
negotiated by `x-autobuild-ticket-completion: 1`:

- **Ticket fields.** `resolvedAt` (ISO-8601, when the ticket entered its done
  state) and `targetTitle` (the target node's title, beside `target`) appear on
  tickets in every operation's answer, only for clients that send the header.
  Released strict decoders never see them. PostgreSQL stamps the completion time
  on entering the done state and clears it on leaving; a done ticket written
  before that completes at its last update.
- **Criteria.** `excludeLabels` drops any ticket carrying any named label.
  `since` (inclusive) and `until` (exclusive) bound `resolvedAt`, ISO-8601 with
  an offset; tickets without a completion time never match. `order: "completed"`
  is most recently completed first, ties newest filed first, then tickets
  without a completion time, newest filed first. Any of them requires
  `criteria.state`, or the request is a `400` validation error.
- **Cap.** The PostgreSQL backend accepts a state and range holding at most
  5,000 tickets. It answers with up to two index range scans, each stopping at
  5,001 rows: one counts the matches, the second reads the requested window. A
  zero `limit` or a refusal stops after the first. When the count scan reaches
  the 5,001st row, the request answers
  `409 {kind: "conflict", code: "completion-range-too-broad", error, limit}`;
  the client reports `TicketCompletionRangeTooBroad` with the `limit`. Narrow
  `since`/`until`. Within the cap, `total` is exact.
- **Refusal.** A backing source that cannot honour completion criteria answers
  `409` with `code: "paging-unsupported"`.
- **Negotiation.** Every `/tickets/*` response, including errors, carries the
  header. A client sends completion criteria only after a response carried it
  and `list-page` is declared; otherwise it fails with `HostedTicketPagingError`
  (`service-predates`) before any request, and operator listings filter
  `list-ready` instead.

## Search

`search` answers one page of compact hits from the backing source's own search,
for duplicate checks before filing:

- **Matching.** `text` is nonblank. Every whitespace-separated term must occur,
  case-insensitively, in the title or the body; each term may hit either field.
  `%`, `_` and `\` are literal. `state` resolves as in `list-ready` (exact, else
  one case-insensitive match); `labels` are ANDed. Absent `state` searches every
  state.
- **Paging.** `limit` is an integer from 1 to 100. Order is source-defined and
  stable across pages: the PostgreSQL backend answers newest ticket number
  first. `cursor` is opaque; pass the previous page's `cursor` with the same
  text and filters. It is absent on the last page.
- **Hits.** `id`, `title`, `state`, `labels`, `kind`, `target` and `priority`
  come from the search read itself; `priority` follows the
  [priority projection](#priority). Bodies are never returned, and there is no read per hit.
- **Refusals.** A backing source without search answers `409` with
  `code: "search-unsupported"`. A malformed or foreign cursor answers `400` with
  `code: "search-cursor-invalid"` and the `cursor`. Clients report them as
  `TicketSearchUnsupported` and `TicketSearchCursorInvalid`. The service never
  filters a full listing instead.
- **Authority.** `search` is an operator read: it requires project or owner
  authority, and ticket grants and harvest delegations receive `403`.
- **Cost.** One request per page, answered by PostgreSQL in one bounded
  statement. Cost follows the page, not the project's ticket count.

Every `/tickets/*` response, including errors, carries
`x-autobuild-ticket-search: 1`. A current client declares `search` only after a
response from the service has carried that header, settled on the response that
already finishes preparation, with no extra probe. Against a service
predating the operation (an ok response without the header) the client never
declares `search`, so callers refuse with `TicketSearchUnsupported` before any
request and nothing is listed. A `search` request that the service later refuses
with `404` or `400` and no header fails with `TicketSearchUnsupported`, with no
fallback, and the client stops declaring `search`.

The capability is additive. It does not change the remote BuildStore protocol
version, and released clients, which never send `search`, are unaffected.

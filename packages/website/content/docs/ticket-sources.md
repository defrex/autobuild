---
title: "Tickets"
group: "reference"
description: "Configure file, Linear, hosted, or GitHub tickets and implement a ticket-source adapter."
label: "Ticket sources"
order: 13
---

# Tickets

## Responsibility

A ticket source owns ticket CRUD, lifecycle transitions, claiming, labels, blockers and creation identity. The build's pinned spec, history, transcripts and artifacts live in the BuildStore; editing a ticket after claim doesn't replace the pinned spec. See [Tickets are the interface](tickets.md) for grooming and the ready gate.

## Creation labels

`[tickets].createLabels` marks every ticket Autobuild files, so a shared tracker can tell them apart from reports people file:

```toml
[tickets]
source = "github"
readyLabels = []
createLabels = ["autobuild"]
```

- **Where.** `ab ticket create`, the operator `tickets.create` tool, harvest proposals and optimization attempts add the labels.
- **Union.** Labels a create names are kept, and the creation labels are added after them; they never replace each other. A harvest proposal carries `autobuild:proposal` plus the creation labels, including when a retried create adopts the ticket it already filed.
- **Import.** `ab ticket import` keeps the exported labels and never adds creation labels.
- **Not a ready gate.** Creation labels are ordinary labels and count toward `readyLabels` only if listed there too. A name in both lists makes every Autobuild-filed ticket pass the label gate. On `github` and `linear` an omitted `readyLabels` defaults to `["autobuild"]`, so pair `createLabels = ["autobuild"]` with an explicit `readyLabels`, as above.
- **Reserved names.** `github` refuses `autobuild:<state>` and `autobuild-link:` labels and `node`; `linear` refuses `node`. `[]` or omission adds none.
- **Hosted.** The service's own operator `tickets.create` applies the value from the published ticket policy, so it sees a change at the next publish: any non-delegated `ab` ticket command, `ab connect`, or dispatcher start. A service older than this field refuses a policy naming it.

## Shipped adapters

Install with `bun add -d --exact @defrex/autobuild`. Examples are complete minimal `autobuild.toml` files. Credentials go in the dispatcher environment or an ignored `.env`, never TOML.

| Source | Choose it for | Credential |
|---|---|---|
| `file` | tickets you edit as plain files | none |
| `linear` | a team already grooming in Linear | `LINEAR_API_KEY` |
| `hosted` | a project tracker shared by agents and clients | saved `ab connect` credential |
| `github` | a team already working in the repository's GitHub issues | `GITHUB_TOKEN`, `GH_TOKEN` or `gh auth login` |

### Local files (`file`)

Tickets live in a writable directory, `.autobuild/tickets/` by default; the default follows a local Store root and stays local with a remote Store. An explicit `dir` resolves from the repository root and isn't git-ignored automatically.

<!-- seam-config:start -->
```toml
[tickets]
source = "file"
dir = ".tickets"
readyState = "ready"
readyLabels = []
createState = "triage"
triageState = "triage"
proposalState = "triage"
doneState = "done"
backlogState = "backlog"
rejectedState = "rejected"
```
<!-- seam-config:end -->

- **States are directories** (`.tickets/ready/`, `.tickets/doing/`). Claims move to `doing`; `claimedState` isn't configurable.
- **Claiming** needs `readyState`, every `readyLabels` entry and resolved blockers; `[]` adds no label gate.
- **Backlog and rejected** directories are created on the first role move into them.

Initialize with `bun ab init`; manage with `bun ab ticket states` and the other ticket commands.

### Linear (`linear`)

Export a personal API key from [Linear's API setup](https://linear.app/developers/graphql) as `LINEAR_API_KEY` on the dispatcher host. It needs team access and must read issues, teams, workflow states, labels and dependencies, and write issues, comments, labels and blocking relationships.

<!-- seam-config:start -->
```toml
[tickets]
source = "linear"
teamKey = "ENG"
readyState = "Todo"
readyLabels = ["autobuild"]
claimedState = "In Progress"
createState = "Backlog"
triageState = "Backlog"
proposalState = "Backlog"
doneState = "Done"
rejectedState = "Canceled"
```
<!-- seam-config:end -->

Replace `ENG` and the case-sensitive workflow names with your team's.

- **Admission.** `teamKey` selects the team; `readyState`, every `readyLabels` entry and optional `readyAssignee` filter it.
- **Labels.** `readyLabels` defaults to `["autobuild"]`; `[]` removes the gate.
- **No `project` key.** Scope the queue through team access, states and labels.
- **Priority.** Urgent, High and Low read as `urgent`, `high` and `low`; Medium and No priority read as `normal`. `--priority urgent|high|low` sets the matching Linear priority. `--priority normal` sets No priority on an Urgent, High or Low issue and leaves Medium untouched. The revision covers priority.
- **Rate limits** are shared with your other API callers.
- **Backlog and rejected.** Neither role has a default, and neither may share a state with triage. Here `Backlog` is the triage state, so a deferred-work state needs its own name, such as `backlogState = "Icebox"`. Linear counts `Canceled` as complete; mapped to `rejectedState`, it no longer resolves blockers.

### Hosted (`hosted`)

An independent tracker (not a Linear proxy) that works with local builds too. Connect the project:

```sh
bun ab connect --tickets https://tickets.example.com
```

The saved credential authorizes ticket operations and policy publication.

<!-- seam-config:start -->
```toml
[tickets]
source = "hosted"
teamKey = "ENG"
url = "https://tickets.example.com"
readyState = "ready"
readyLabels = []
claimedState = "doing"
createState = "triage"
triageState = "triage"
proposalState = "triage"
doneState = "done"
backlogState = "backlog"
rejectedState = "rejected"
```
<!-- seam-config:end -->

- `teamKey` identifies the registered project's team.
- **URL.** `tickets.url` defaults to the remote BuildStore service (`AB_STORE` or `[store].url`); it's required with a local Store, as here.
- **Authority.** A separate ticket service needs its own project credential; a Store connection grants nothing there. Delegated child sessions are read-only and can't redefine policy.
- **Backlog and rejected.** `ab connect` and every policy publication carry both roles, so operator and MCP role moves use them too. Mapping a role onto an existing state, such as `backlogState = "icebox"`, keeps that state and its tickets; a missing role state is created. Blocker facts carry each blocker's state, so a rejected blocker is named in diagnostics.

### GitHub (`github`)

Tickets are the issues of the forge repository, the GitHub repository that `origin` names, so a team grooms and tracks work where it already looks. The source authenticates as the `github` forge does: `GITHUB_TOKEN`, then `GH_TOKEN`, then the gh CLI's `gh auth login`. A fine-grained token needs Issues read and write, and Metadata read, on the repository, and a user token's user needs triage or write access: GitHub silently drops label changes from anyone below that, so a label write that doesn't come back fails with a permission error instead of reporting success. `ab init --validate` names a missing token, a token that can't read and write issues, a user who can't set labels, disabled issues, an `origin` that isn't a GitHub repository, a state that can't be a label, and a `readyAssignee` or `createAssignee` that names no user who can be assigned issues in the repository, or `"me"` with a credential that has no user.

<!-- seam-config:start -->
```toml
[tickets]
source = "github"
readyState = "ready"
readyLabels = ["autobuild"]
claimedState = "doing"
createState = "triage"
triageState = "triage"
proposalState = "triage"
doneState = "done"
backlogState = "backlog"
rejectedState = "rejected"
```
<!-- seam-config:end -->

`source = "github"` alone is enough: every other key shown is its default, except the two roles, which `ab init` writes. `teamKey`, `dir` and `url` are refused.

- **Ids** are issue numbers; commands accept `123` and `#123`. Title, body and labels are the issue's. Pull requests are never tickets.
- **States are `autobuild:` labels.** An open issue with one `autobuild:<state>` label is in that state, and an open issue with none is in triage, so issues filed on GitHub arrive there. An issue with two or more state labels is left out of listings with a diagnostic naming it and its labels. `ab ticket state create icebox --about "…"` creates the `autobuild:icebox` label, with the purpose as its description. A name is one to forty lowercase letters, digits or hyphens, starting with a letter.
- **Closing reasons.** Closed as completed, or closed before GitHub recorded reasons, is done. Closed as not planned or duplicate is in the `rejectedState` state; without `rejectedState` it reads as a fixed `not-planned` state that is never ready, never resolves a blocker and can't be moved into. Moving to done or rejected closes the issue with that reason (an issue already closed with the other reason is reopened and closed again, because GitHub changes a reason only with the state); moving to any other state opens it with exactly that state's label.
- **Reopen goes to triage.** If a state label survived the close, the adapter strips that stale label the first time it reads the reopened issue. It tells stale from fresh by the issue's last 100 label and reopen events; an issue whose deciding event is older than that is left out of listings with a diagnostic until its state label is removed and re-added.
- **Labels.** `readyLabels` defaults to `["autobuild"]`; `[]` removes the gate. Missing labels, [creation labels](#creation-labels) included, are created on demand. State and link labels are never part of a ticket's labels, and a write that names one is refused. The `autobuild:proposal` and `autobuild:aborted` labels that harvest and abort apply are ordinary labels, so `proposal` and `aborted` can't be states.
- **Priority** is one label: `priority:urgent`, `priority:high` or `priority:low`, none for normal, matched case-insensitively. With several, the highest wins and the next `--priority` write leaves one. Priority labels show as the ticket's `priority`, never in its labels; label writes, filters and `readyLabels`/`createLabels` entries naming one are refused. See Optional priority below.
- **Assignee.** `readyAssignee = "me"` keeps only issues assigned to the login that owns the GitHub credential; a username, including an Enterprise Managed User login such as `mona_acme`, names a specific user. The ready read itself is narrowed by assignee, an unassigned issue is never ready, and any one of several assignees matches. While `readyAssignee` is set, each scan reports open ready issues that carry every `readyLabels` entry but have no assignee in the ticket diagnostics, which `ab repository status` and the dashboards show, naming the ten lowest-numbered and counting the rest. The report never claims or assigns them; assigning one makes it claimable. `"me"` costs one `GET /user` per dispatcher start, never during a tick, so a reload that enables it needs no restart unless startup couldn't resolve the credential's owner.
- **Assignees.** Tickets carry the issue's assignees as an `assignees` array of usernames in JSON reads, whether they were set on GitHub or through `ab`, and `ab ticket show` prints them. They aren't part of the ticket's `revision`. `--assignees` on `ab ticket create` and `ab ticket update`, and the `assignees` field of the operator `tickets.create` and `tickets.update` tools, set them: each entry is a username or `me`, at most ten entries counted before duplicates collapse, and an update replaces the whole set. `createAssignee = "me"` (or a username) assigns every ticket Autobuild creates, through `ab ticket create`, operator `tickets.create` and harvest proposals, unless the create names its own assignees; a harvest proposal goes to the owner of the filing dispatcher's credential. That pairs with `readyAssignee = "me"`, so each person's dispatcher picks up the tickets they file. A create or update fails, naming the cause and writing nothing, when `me` has no user behind the credential (a GitHub App installation token has none) or a user can't be assigned issues in the repository. GitHub silently drops assignees a token without push access sets, so a write whose assignees don't come back fails, naming the issue and saying it is unassigned; a retried harvest create adopts that issue, assigns it and adds any requested labels it is missing. A write naming assignees costs one check per user per process, `me` reuses the `readyAssignee` `GET /user`, and reads cost nothing extra.
- **Blockers** are native issue dependencies ("blocked by"), visible on both issues, including ones added on GitHub. A blocker resolves when its issue is done. One in another repository never resolves and is named in the dependency diagnostics. GitHub's dependency summary lags the edges by seconds, so reads that can lead to a claim (`ab ticket show`, the ready scan, dependency checks) read the dependency list instead; broad listings (`ab ticket list` outside the ready state) and export trust the summary and can miss a blocker recorded seconds earlier. Claim re-reads the dependency list fresh: a ticket whose blocker was added after the scan's dependency check stays ready and counts as dependency-blocked until a later scan. `ab ticket create --blocked-by` into the ready state opens the issue in triage, records every blocker, then moves it to ready; a partial failure says so and leaves it in triage. An issue transferred to another repository is no longer a ticket here: its old number reads as missing, so it is never written and never resolves a blocker.
- **Issue links.** The ticket's own issue is always a `closes` link that can't be removed. Links to other issues are labels named `autobuild-link:<intent> #<n>`, such as `autobuild-link:refs #820`, so they show on the issue and survive edits on GitHub. Each linked issue and intent adds one repository label, which appears in GitHub's label picker; unused link labels are never deleted.
- **Comments and assets.** Dispatcher notices post as issue comments, but tickets carry no comment history, so `ab ticket show` lists none; export and import read comment history explicitly. Assets live in the BuildStore, with the usual note left as an issue comment.
- **Nodes and targets.** A node is an issue with the exact `node` label. A ticket targets a node by being a sub-issue of the node's issue, so the node's sub-issue list on GitHub shows its children. A parent without the `node` label, or in another repository, is ordinary grouping: it gives no target, never blocks dispatch and is left untouched, so `--target` on such an issue is refused and `--no-target` doesn't remove it. Sub-issues and `node` labels added or removed on GitHub read the same as `ab ticket` writes. GitHub allows 100 direct sub-issues per issue and 8 levels of nesting. A repository label named `Node` or another casing must be renamed to `node` first.
- **Export and import.** `ab ticket export` covers every issue, closed ones included. `ab ticket import` remaps every id to a new issue number and resumes by creation key, as the ticket migration procedure's GitHub section describes.
- **Not supported:** guarded writes (`--expected-revision` is refused, as with Linear).
- **Cost.** Dispatcher reads are conditional requests. Their validators live under the local state root, in `github-tickets/<owner>/<repo>/validators/`, and are evicted after 7 days unused, so a tick on an unchanged repository spends no primary rate-limit budget. A process without them, such as a cold hosted instance, pays one read sized by the ready candidates. A ready candidate whose parent issue isn't in the listing adds one conditional read of that parent, at most one per distinct parent. Each ready candidate adds one conditional read of its dependency list, free while it is unchanged; a tick with no ready issues adds none. Each claim attempt adds one fresh dependency read, plus one per further page of 100 blockers. A node's completeness check reads the node issue and its sub-issues, conditionally, whatever the repository's size. With `readyAssignee` set, the unassigned-issue report adds one conditional read per scan, plus one per further page, which is free on an unchanged repository; its failure, a rate limit included, is a diagnostic that never stops assigned tickets from being listed and claimed. Rate limits surface as the ticket-source rate-limit error, with GitHub's reset time.
- **Search.** `ab ticket search` and `tickets.search` send one [`GET /search/issues`](https://docs.github.com/en/rest/search/search#search-issues-and-pull-requests) per page, scoped to the repository, newest filed first, with no read per hit, so hits carry no target. Matching is GitHub's case-insensitive word matching on title and body. The text splits on whitespace into words, and each word is quoted, so search syntax in the text stays literal; double quotes in the text are removed rather than read as phrase syntax, a word that was only quotes is dropped, and text with no words left is refused. The quoted words may total at most 256 characters. A label filter containing a comma or double quote, or a state filter containing a double quote, is refused before any request. GitHub serves only the first 1,000 matches; the page that reaches that cap says so in a diagnostic. Done and rejected filters follow close reasons as listings do, and closures from before GitHub's close reasons are done; because a state filter is applied to a broader GitHub query, a filtered page can come back shorter than its limit with a cursor still set, so follow the cursor. A reopened issue's stale state label reports its label's state until a read strips it, and GitHub's search index can lag a just-filed or relabelled issue by seconds. Search has its own [30-per-minute quota](https://docs.github.com/en/rest/rate-limit/rate-limit): exhausting it refuses only further searches until GitHub's reset, while listing and claiming continue. A [secondary rate limit](https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api#about-secondary-rate-limits), or any limit GitHub doesn't attribute to the search quota, pauses the whole source until its reset, as for every other GitHub request.
- **State counts** are display-only: one fresh GraphQL request per call, plus one more for each further page of 100 `autobuild:` labels, never cached and never reading issue history, with done and rejected subject to GitHub's search-index lag. Three cases approximate. A stale reopen label counts in its label's state until the first read strips it. An issue with two or more state labels counts once in each until its labels are fixed; the first read reports it. A closure that predates GitHub's close reasons reads as done but may count as rejected or `not-planned`, and never heals.
- **Creation keys** live in a hidden marker in the issue body. A keyed create needs `idempotencyKeyReservedAt`; harvest supplies it.

Issues filed directly on GitHub aren't assigned by Autobuild, so under `readyAssignee` they never become ready until someone assigns them. A small Actions workflow can assign each opened issue to its author:

```yaml
on: { issues: { types: [opened] } }
permissions: { issues: write }
jobs:
  assign:
    runs-on: ubuntu-latest
    steps:
      - run: gh issue edit "$NUMBER" --repo "$REPO" --add-assignee "$AUTHOR"
        env:
          GH_TOKEN: ${{ github.token }}
          NUMBER: ${{ github.event.issue.number }}
          REPO: ${{ github.repository }}
          AUTHOR: ${{ github.event.issue.user.login }}
```

### Optional issue links

The `file`, `hosted` and `github` sources store [forge issue links](tickets.md#groom-a-buildable-spec): as `issueLinks` frontmatter (`file`), transactional project data (`hosted`), or `autobuild-link:<intent> #<n>` labels (`github`), where the ticket's own issue is a `closes` link with no label. `linear` doesn't, because Linear links GitHub issues natively through its own integration; a create or update that names issue links is refused with an error naming the source, and nothing is written.

### Optional priority

A ticket is `urgent`, `high`, `normal` (the default) or `low`. The dispatcher claims ready work by level, urgent first and low last, each level in the source's order and ahead of lower-level builds waiting for a slot; each build takes its ticket's level.

| Source | Storage | Ready order |
| --- | --- | --- |
| `file` | `priority = "<level>"` frontmatter; no key for normal | filing order |
| `hosted` | transactional project data | urgent, high, normal, low, each in filing order |
| `linear` | native priority, described in its section above | Linear's order |
| `github`, plugins without `priority` | one `priority:urgent`, `priority:high` or `priority:low` label; none for normal | the source's order |

Native sources cover priority in their revisions. On the label fallback, the revision changes with priority because it covers labels, and:

- **Reads.** Priority labels match case-insensitively, hand-added ones included; with several, the highest wins. They are reported as the ticket's `priority`, never in its `labels`, and cost no extra request.
- **Writes.** A priority write leaves exactly one priority label (none for normal) and touches no other label. A labels replacement neither adds nor removes priority labels.
- **Refusals.** A label write, a listing or search filter, or a `readyLabels` or `createLabels` entry naming a priority label is refused (configuration at startup); set priority with `--priority`. Priority labels therefore never satisfy or block `readyLabels`.

### Optional ticket tree

The `file`, `hosted`, `linear` and `github` sources declare `integrationTree: true`, storing kind and target as frontmatter (`file`), transactional project data (`hosted`), the exact `node` label plus the parent relationship (`linear`), or the exact `node` label plus sub-issues (`github`).

- **Targets** resolve to canonical ids in the same source and pick the integration destination, not execution order; blockers are a separate graph. See [integration](integration-overview.md).
- **Updates.** Omitted `kind` or `target` keeps the value. New tickets default to work; `kind = "work"` resets kind; `target = null` clears a target in the typed API (not TOML syntax).
- **Validation.** Target existence, node kind, self/ancestor cycles, corrupt ancestor chains and demoting a node with children are checked before any write; invalid metadata rejects the whole patch.
- **Enumeration.** `listAll` lists every state, ignoring ready filters. `listTargeting`, when provided, lists the tickets targeting one node and is what integration observation uses; `github` and `hosted` provide it.
- **Without the capability**, a source keeps CRUD but must refuse kind/target writes, not drop them.

## Writing your own

Implement `TicketSource`, register it in the manifest's `ticketSources` map, and select it with `tickets.source`. Import from `@defrex/autobuild/plugin-sdk`, never internal paths. [Writing a plugin](plugin-authoring.md) covers factories, registration and publishing.

An adapter must:

- preserve lifecycle, claim and blocker-completion semantics
- create idempotently under retries, with stable visible creation keys
- if its key lookup is bounded by time, require `idempotencyKeyReservedAt`, the earliest time the key could first have been used, and refuse a keyed create without it
- return valid records from `listReady` with diagnostics for malformed ones, but propagate infrastructure failures
- declare revision support honestly: guarded writes reject stale revisions; unsupported guards fail explicitly
- never report success for a partial mixed update

Test with a `TicketSourceContractFactory` returning a `TicketSourceContractHarness` (source, lifecycle states, a writable fixture label, cleanup). Live fixtures reserve creation keys before creating, so cleanup survives a lost response. Run `describeTicketSourceContract` unchanged, or expose the fixture through the plugin contract descriptor and run:

```sh
bun ab plugin test ticket-source acme
```

Declare `readyAssignee` only if `listReady` filters by `criteria.assignee`; without it, a configured `readyAssignee` is refused, naming your source. See the [optional ready assignee capability](plugin-authoring.md#optional-ready-assignee-capability).

Declare `assignees` only if you store, return and verify ticket assignees; without it, a write naming assignees and a configured `createAssignee` are refused, naming your source. See the [optional assignees capability](plugin-authoring.md#optional-assignees-capability).

Labels need no capability: every source stores them. Callers union `[tickets].createLabels` into the draft's `labels` before `create`, so a draft's labels are always exact.

Declare `priority` only if you store all four levels natively; without it, Autobuild stores priority as labels for you. See the [optional priority capability](plugin-authoring.md#optional-priority-capability).

Declare tree support only if you keep the [optional tree contract](plugin-authoring.md#optional-ticket-tree-capability) on the same port and harness: exhaustive pagination, canonical targets, revision coverage and atomic rejection.

Native paging is an optional API 1.9 ticket-source capability:
`listPage?(criteria: TicketPageCriteria, page: TicketPage): Promise<TicketPageListing>`.
The SDK exports these types; the result is `TicketListing & { total: number }`.
Criteria retain state, labels (AND), and assignee semantics. The page has a
nonnegative integer `limit`, optional nonnegative integer `offset` (default 0),
and optional `order: 'oldest' | 'newest'` (default oldest). Oldest is
priority order: urgent, high, normal, then low tickets, each in listing order.
Newest is newest filed first: creation time descending, regardless of
priority, with a stable tie-break. It is not the reverse of priority order. Offset and limit apply after ordering. Total counts all matches, even
with limit zero or an offset past the end. Records, diagnostics and errors
match the exhaustive listing. The shared `describeTicketSourceContract` suite
automatically compares declared native paging with full-read windows.

Only paged operator listings select this capability. Sources without it retain
the full-read fallback, which orders the listing before offset and limit: by
default a stable priority sort (urgent, high, normal, then low, each in source
order), or for newest the reversed listing, which is newest filed first for
sources that list in filing order (file, GitHub, Linear). Native errors
propagate. Unpaged operator listings, CLI ticket lists and dispatcher ready
scans remain exhaustive through `listReady`/`listAll`. The hosted PostgreSQL
source counts matches without bodies and reads only the SQL-bounded window.
File, Linear and GitHub retain fallback; the remote `HostedTicketSource`
forwards pages to the service's native paging (`list-page`), falling back only
against a service predating it. The POST list-ready protocol stays exhaustive.

Completion listing is an optional API 1.13 extension of native paging.
`listPage` takes `TicketPageCriteria`: the criteria above plus
`excludeLabels` (drop any ticket carrying any named label), and `since`
(inclusive) and `until` (exclusive) bounds on `Ticket.resolvedAt`; tickets
without a completion time never match. `TicketPage.order` adds `completed`:
tickets with `resolvedAt` first, most recent first, ties newest filed first,
then the rest newest filed first. Declare `completionPaging: true` only when
`listPage` honours all of these; callers send them only to sources declaring it
and otherwise filter the exhaustive listing with the SDK's shared semantics. A
native source may refuse a range broader than its per-request cap with
`TicketCompletionRangeTooBroad` (the SDK exports it and
`TICKET_COMPLETION_SCAN_LIMIT`); callers surface it as the
`completion-range-too-broad` refusal and never fall back. The shared contract
suite checks declared completion paging.

Tickets may carry two listing-time facts outside `revision`: `resolvedAt`, the
ISO-8601 time the ticket entered its completed state (only when `resolved`),
and `targetTitle`, the target node's title (only beside `target`). Return them
when your read already has them. The hosted PostgreSQL source records
`resolvedAt` when a ticket enters the done state, uses the last update for done
tickets that predate it, and projects `targetTitle` in its listing statements.
GitHub reports `closed_at` for completed issues and the parent title it reads
for targeting; Linear reports `completedAt` (or `canceledAt`) and the parent's
title. The file source reports no `resolvedAt`; operator listings fill a
missing `targetTitle` from tickets already listed, then with one `get` per
remaining parent.

Search is an optional API 1.11 ticket-source capability:
`search?(query: TicketSearchQuery): Promise<TicketSearchPage>`. It matches
every query word against titles and bodies, filters by state and labels, and
returns compact hits with an opaque cursor; `tickets.search` and
`ab ticket search` call it. The file source implements it with one tracker scan
per call, and the in-memory fake used for tests implements it too. The hosted
source searches through the service's `search` operation, which PostgreSQL
answers with one bounded statement per page; against a service predating it,
the hosted source refuses with `search-unsupported`. PostgreSQL search
case-folds title and body with the ICU root collation `und-x-icu`, so a server
built without ICU refuses search with `search-unsupported`; PostgreSQL 16 and
later build with ICU by default. The Linear source answers each page with one
GraphQL `issues` request filtered to the configured team: every query word must
match the title or description through Linear's `containsIgnoreCase`, newest
first, archived issues included. A hit lists at most 50 labels, with a
diagnostic beyond that. The GitHub source answers each page with one GitHub
issue search request scoped to the repository, using GitHub's case-insensitive
word matching on title and body; the GitHub section's **Search** bullet covers
its limits. Nothing falls back to a listing. See the
[optional ticket search capability](plugin-authoring.md#optional-ticket-search-capability).

Bounded state counts are another optional capability:
`countStates?(names: readonly string[]): Promise<TicketStateCount[]>`. It returns
`{name, tickets}` for each requested name that resolves (exactly, else by one
case-insensitive match) and never returns ticket rows. Only interactive
dashboards and viewers read it, for the header's triage count: a dashboard
viewer, or a dispatcher driving an interactive dashboard or feeding a viewer,
samples it in the background at most once per 60 s, never inside a dispatcher
tick. Without it, the header shows `–`, and nothing falls back to a listing. A store-backed source should answer from maintained
totals so the cost does not grow with the number of tickets: the hosted
PostgreSQL source reads trigger-maintained totals, and the remote
`HostedTicketSource` forwards the read to the server. The file source counts
each matched state's directory entries without parsing a ticket, so its local
cost grows with the files in that state. The GitHub source sends one GraphQL request per call, plus one per further page of 100 `autobuild:` labels, so its cost grows with matching labels rather than tickets, and keeps no count between calls. Linear does not implement it. When a source declares
both `countStates` and `listStates`, the shared contract suite checks that they
agree.

# Integration trees

Autobuild organizes work as a tree rooted at the configured `baseBranch`.
Work tickets are leaves; node tickets are finite integration points that collect
children before merge into their parent. Nodes can nest. An omitted target
means the root, so repositories can continue sending every leaf directly there.
Blockers form a separate graph. In repositories with nodes, a blocker with a
build resolves only when its change identity is present in the dependent's
sampled destination, regardless of source completion. Without nodes, or for a
blocker without a build, native done-state resolution remains in effect.
See [restacking](restacking.md) for change identity and replay.

Presence is checked only at claim, never to interrupt existing work. The newest
build generation supplies evidence; ambiguous or unavailable evidence leaves the
dependent queued. Confirmed merge SHA reachability can prove presence without
a trailer, and a merged node transports its whole owned contribution. A child
whose commit became empty and was dropped by a forge rebase merge still counts as
landed through that contribution. Empty
completed nodes contribute nothing. Sibling work waits for merge into the common
ancestor and demand the minimal restack path; same-node merges satisfy presence directly.

## Choosing a destination

First decide whether the feature should be more than one ticket at all; the
[spec standard](spec-standard.md#sizing-and-splitting) prefers fewer, larger
tickets cut at seams. Whenever grooming produces more than one ticket for a
feature, explicitly choose root or a node before filing. Use a node when the set should reach the base branch
as one integrated change, or intermediate states should not ship independently.
Use root when every ticket is independently valuable and safe to merge alone.
Nested nodes can collect a subfeature before contributing it to a larger feature.
A node provides one integrated delivery to its parent under the configured forge
method; it does not promise one physical Git commit.

Blockers and targets are independent: blockers order work; targets decide where
it merges. A blocker inside the same node resolves when its change merges into that
node, so a dependency chain can advance without waiting for root consent, subject
to the normal claim gates and presence rules. Dependencies across destinations
still need the presence evidence described above and in
[blocker resolution](ticket-dependencies.md#when-a-blocker-resolves).

Read the consuming repository's `autobuild.toml` and evaluate its effective
[merge policy](merge-policy.md) for the actual ticket kinds, destinations and
labels. Ordered `[[merge]]` rules use the first match; `from`, `into`, `label`,
`paths` and `within` predicates are ANDed, with omitted predicates acting as
wildcards. `paths` and `within` match the paths the candidate head changes. Without a
match, leaves default to auto and nodes to consent. Explain the resulting merge
and consent flow to the human in plain terms. Ask when grooming does not make the
destination choice clear. This decision is separate from workflow-state placement
and never authorizes promoting tickets to ready.

For example, **if** the matched rules require consent into root and allow automatic
merge into nodes (the staged-release example in the policy reference), a
root-targeted chain waits for consent separately for each ticket and ships each
intermediate change to the base branch. Under those same rules, children collect
automatically in a node and the verified, complete node waits for consent once
into root. Other matching rules can produce different flows; auto authorization
still obeys every readiness and merge gate. If the live dispatcher rejected a
configuration reload, the edited file is not evidence of its effective policy.
Resolve or report that uncertainty using existing operator repository status
and configuration-reload evidence before claiming which policy is active.

## Tickets and admission

Tickets default to `kind = "work"` with no `target`. A target is a node ticket
id in the same source. Targets must exist and be nodes; self-targets and ancestor
cycles are refused. A node with targeting tickets cannot be demoted, even when
those children are completed. Clear or reparent its children first.

File tickets persist kind and target in frontmatter. Hosted tickets validate
changes transactionally within the project. Existing tickets default to work with
no target; metadata changes increment the revision once, while equivalent aliases
and unchanged values do not. Legacy plugins without `integrationTree` support
read as work with no target and refuse explicit metadata writes, including clears
and mixed patches, with guidance to use a capable source.

Linear uses the exact `node` label for kind and the parent relation for target only when that parent has the node
label. Ordinary grouping parents remain grouping and survive unrelated edits;
explicit target clear clears the parent relation. Label replacement can demote a
node and receives the same guards; explicit kind and labels must agree. Linear
label and parent connections are fully paginated and guarded writes are refused.
Kind and target participate in content revisions; file writes retain their
best-effort unlocked semantics. `ab ticket edit` displays these fields read-only.

GitHub also uses the exact `node` label for kind. A ticket targets a node by
being a sub-issue of the node's issue, so each node's children show in its
sub-issue list on GitHub. A parent without the `node` label, or in another
repository, is grouping: it gives no target, never blocks dispatch, and is left
untouched. `--target` on a sub-issue of a grouping parent is refused, naming the
parent, and `--no-target` never removes grouping. Setting a target replaces a
node parent. Adding or removing a sub-issue or the `node` label in the GitHub
UI reads back the same as `ab ticket`. Sub-issue lists are fully paginated.
GitHub caps a node at 100 direct sub-issues and 8 levels of nesting. A
repository label cased otherwise, such as `Node`, must be renamed to `node`
before tickets can become nodes. There are no guarded writes.

A ready node opens `ab-node/<slug>` at its parent's sampled head. Opening intent
and acknowledgement are durable. Its branch admits children immediately, with
no placeholder commit or PR. Idle nodes need no provisioned workspace, runner,
execution lease or dispatch capacity. A PR opens or is adopted when the node
has commits its current parent lacks; parent-only advancement remains empty.


A node takes a slot only by admission for runner work: `reconcile` for a
restack conflict, `verification` for an integration cycle or a measurement, and
`propose` for an optimization node's open proposal request. The request is
durable and is admitted before ticket claims at its level, higher levels first. Until
the node holds its slot, intake reserves one slot for it ahead of claims at its
own level and below, and the dispatcher checks its admission every tick
regardless of idle node polling. A slot freed in any tick goes to the node, not
to a new claim at its level or below; higher-level demand can take it first.
Admission counts every build that holds a slot, as every admission does.

- **Recorded before provisioning.** Admission is a durable `slot.admitted`
  fact naming the work it admitted.
- **Held through the work.** The node keeps the slot through provisioning,
  launch and relaunch after a crashed runner or expired lease, and across a
  dispatcher restart, until that work is done: the cycle verified or failed,
  the measurement recorded, the proposal deposited or the restack settled.
  A restack conflict's runner starts whichever visit recorded the conflict:
  a conflicted node that holds its slot with no runner is a continuation,
  provisioned and launched ahead of admissions and claims in a bounded pass
  (by the lease sweep in an unbounded one), and a provision or launch a
  bounded pass deferred runs first in the next pass.
- **Released on an outside wait.** A paused node, or one blocked on a question
  (a restack conflict's escalation included), holds none. Once answered or
  resumed, it requests its slot again.
- **Never held by idling.** An idle collecting node, a node waiting for a
  repair child and a node's retained workspace hold none. Paused descendants,
  and blocked ones with nothing still working on them, hold none either, so they never stand between a node and the
  slot it needs to unblock them.

Status and both dashboards report occupancy against configured capacity, and
each node waiting for a slot ahead of ticket claims at its level, marking
urgent, high and low ones.
Status also reports every build's slot state (`slot`, `capacity.slots`):
an admitted node reports `held`; a node awaiting admission reports its request.

Claims freeze the destination build generation and branch. Missing, unopened,
merged, closed or aborted targets leave work queued with diagnostics. The newest
generation wins; a closed generation never falls back to an older open one.
Source metadata and effective ancestry are different: `ab ticket tree` shows
source targets, while build status shows the effective destination.

## Collect, verify and merge

Node `verify:*` sessions receive frozen contribution provenance; see
[node verification context](#node-verification-context).

Create a node and direct work into it (replace ids with those returned by your
source):

```sh
ab ticket create "Release candidate" --body candidate.md --kind node
ab ticket update WORK-2 --target NODE-1
ab ticket tree
ab ticket tree --json
```

Use the ordinary native ticket lifecycle and ready gate to dispatch the node
and children. The tree includes completed work and empty nodes, sorted by id
among siblings; invalid external graphs and listing diagnostics remain explicit.
Each leaf runs the normal spec, plan/review, implement/review, verify and finalize
pipeline against its frozen destination.

A node collects until every ticket targeting it is natively done or cancelled,
or sits in the configured rejected state, all frozen child claims have settled,
and at least one contribution has merged. Triage, backlog and ready children
keep it incomplete; a rejected child does not. Exhaustive enumeration of the
tickets targeting it (a source's `listTargeting` when present, as the GitHub
and hosted sources provide, otherwise `listAll`) fails closed. Completeness is sampled again before verification and
publication; tracker edits cannot be transactional with a forge write.

The kernel runs all configured verify steps with normal path applicability on
the exact node head and parent. Either moving invalidates eligibility, even a
clean restack. Failed verification blocks the node and emits `integration.verification-failed` once per prepared cycle. Default `ab watch` includes it; `ab wait --for attention` also detects the current failure before notification. The fact names failed steps, head, parent and repair guidance. Watch baselines prior failures; reconcile status after arming. A new cycle can notify again, while historical facts do not keep a repaired node blocked. Recovery reports only the latest prepared cycle while its head and parent remain current; superseded failures are not backfilled. Recheck current status before filing a repair, since the node may have advanced after notification. To recover, file a repair child targeting
it; the repaired merged head permits a new cycle. If the contract changed, an
operator can explicitly revise the spec instead and verify again on the same head
(see operator node spec revisions below). Historical reports keep their
actual head/base citations. Integration grammar is collect → verify → merge →
close, with restacking and repair cycles along the way.

[Merge policy](merge-policy.md) defaults nodes to consent. Once complete and
verified, `ab merge <slug>` authorizes merge; it refuses incomplete nodes and
names open children. `ab hold <slug>` works before readiness and withdraws
consent. Automatic authorization still requires every readiness and merge gate.
A merged node completes its ticket and closes admission; it is not a perpetual
staging branch. Releases remain separate maintainer operations.

Issue links close when the node lands. On GitHub, a child's PR into a node
ends with one `Refs #N` line per linked issue, so each issue shows the PR that
did the work, but it never closes anything, and its landed commit carries no
lines. As each child lands, its links, downgrades included, are recorded on the
node, and a nested node passes its own links and its set up to its parent. On a
forge that closes issues and can update PR bodies (GitHub), the root node's PR
into the default branch carries one line per issue for the node's own links and
every contribution, kept current as children land and refreshed before the
kernel lands it. A downgrade by any child makes the issue `Refs`. Merging the
root node PR, by the kernel or a human, closes the rest, including the node's
own issue; landed child commits keep their own messages.

Human forge merges are an explicit escape hatch, including while incomplete,
paused or unverified. The janitor records human provenance and whether the actual
merged head was verified, then completes the ticket. A recorded landing, by the
kernel or a human, ends the node's verification: no new cycle is prepared, and
an open one is cancelled. Its runner stops the running check and ends open
sessions as an operator stop does, without recording results, and the janitor
completes the node once that execution has ended. A node whose head is its
parent's, such as one the parent was fast-forwarded onto, has nothing to verify
and never prepares a cycle. A human merge of an
optimization attempt also skips its landing measurement; when the merged head
was never measured, the attempt stays in flight and keeps its concurrency slot
until an operator settles it with `ab objective <node> --settle-unmeasured`
(see [landing and settlement](optimization-nodes.md#landing-and-settlement)).
Closing without merge or aborting closes admission and returns the ticket to
triage (or ready with `ab abort --to ready`), except that an optimization
attempt settles `aborted` and its ticket moves to rejected; already claimed
children retain their frozen destination.

### Optimization nodes

A node becomes an optimization node when its spec carries exactly one fenced
block whose info string is exactly `autobuild-objective`, holding a TOML
objective: a purpose, a command metric with a direction or a judge panel, a
harness of path selectors, an epsilon, and a budget of `maxAttempts`,
`maxHours` (active hours, not wall-clock time) or both. A threshold and a plateau are optional; the stop mode
defaults to `abort` and proposer concurrency to 1. The ticket's kind stays
`node`; no label or state marks it. A heading named "Objective", a `toml` block,
prose, inline code, a fence nested inside another fence (a Markdown example of
the block) and a block inside an HTML comment do not count. See
[optimization nodes](optimization-nodes.md) for when to use one, a run end to
end, grooming guidance, a valid example, the complete schema and the scanning
rules.

The dispatcher checks the block when it prepares a claimed ticket, before spec
authoring. Two or more blocks, an invalid block, a missing budget limit, a
ticket source without `[tickets].rejectedState`
or a work ticket carrying the block refuse the ticket: it returns to triage
with a comment naming every reason, and no build is created. A refused node
never opens as a plain node. Fix the block, or file the ticket with
`--kind node`, and move it to ready again. An accepted node records its
objective, pins its harness at the opening commit, and measures its starting
value and noise.

`ab ticket tree` labels an optimization node `[node, optimization]`, and status
labels its build `optimization node`. The dashboards, status and watch show its
[objective row](optimization-nodes.md#where-progress-appears). `ab objective
<node>` shows the effective objective and its full progress, and its flags
revise the stopping, budget and epsilon knobs; see [quick revision](optimization-nodes.md#revisions). A quick
revision is never written back to the ticket, so `ab ticket show` prints the
effective objective and marks each field that differs from the ticket's block
`(revised)`, or every field when the ticket's block was removed or made invalid.

Progress is derived from the node's log: starting value and noise spread,
current and best values, attempts filed, accepted, rejected and running, the
plateau counter, active hours and attempts against the budget, and stop
eligibility by threshold, plateau and budget. A child is an attempt only when
its ticket was created from a recorded proposal of the node; a repair child
filed by hand counts toward neither budget nor plateau. Rejected attempts are
no-improvement, declined, stopped and aborted settlements; only no-improvement
and declined advance the plateau. See
[progress](optimization-nodes.md#progress) for the full definitions.

A child of an optimization node lands only with a measurement of its exact head
against the node's exact current head: an attempt must improve by at least ε,
and any other child must not regress by more than ε. A sibling landing first
makes the measurement stale, and the child restacks and is measured again. An
attempt that does not land settles and its ticket moves to the rejected role,
including after an operator abort; it never returns to triage. See
[landing and settlement](optimization-nodes.md#landing-and-settlement).
An optimization node follows `branch opening → starting measurement →
(propose → collecting)*`, then completes, verifies and merges like any node.
Once the starting value is measured, the dispatcher requests a `propose`
session whenever the node has room within its concurrency and attempts budget.
The request takes a slot ahead of ticket claims at the node's level, like node reconcile and
verification. The session runs the `ab-propose` skill on the node head, reads
the attempt ledger and deposits proposals with `ab propose`; it never creates
tickets. The dispatcher files each proposal as a work ticket targeting the
node, in the ready role, deduplicated by proposal id. Two consecutive empty
proposals stop the node as `exhausted`. See the
[proposer phase](optimization-nodes.md#proposer-phase).

The dispatcher stops an optimization node on the first tick a threshold,
plateau or budget cause is eligible; `ab objective <node> --stop` stops it by
hand. A stopped node cancels or aborts its in-flight attempts according to its
stop mode. An optimization node is complete only once it has stopped and no
attempt is running or waiting to land; stopping is not consent, so land it with
`ab merge <node>`. See
[stopping and completion](optimization-nodes.md#stopping-and-completion).

### Node verification context

In node `verify:*` context, `nodeVerification` in the manifest identifies the
frozen `range`, `indexPath`, `contributions`, `handPushedCommits` and
`unattributedCommits`. Each contribution has `build`, its preparation-time
stored `ticket` identity, `spec: {kind: 'spec', rev}` (the event-authorized
revision), `specPath` and `commits`. The JSON index repeats this metadata and
adds the exhaustive ordered `commits: [{sha, build?}]` mapping. Paths are
workspace-relative and reflect scratch allocation, including legacy
tracked-file collisions. Contribution specs normally live at
`$AB_CONTEXT_DIR/contributions/<build>/spec.md` and the index at
`$AB_CONTEXT_DIR/node-verification.json`; both are marked `derived` in
`materialized`, with their source build and revision recorded in the metadata.
Read them through the manifest's allocated paths.

Membership comes from build identity trailers on every commit reachable in the
frozen parent-to-head range, including earlier-cycle contributions and merge
side history. Commits without an identity are listed as unattributed, a
mechanical absence of a trailer rather than an authorization verdict.
`handPushedCommits: [{sha, originalSha, message}]`, in the manifest and the
index, identifies node-owned hand-pushed commits in the frozen range. Ownership
uses the durable first-parent contribution boundary; inherited and merge-side
history are not automatically owned. Confirmed rewrite aliases preserve
original identity across restacks, and `message` is the full commit message.

Hand-pushed messages express maintainer-authorized intent: judge quality and
consistency, and never fail these commits solely for lacking a covering spec.
Other node changes are authorized when covered by the current event-authorized
node spec or the spec of the contribution introducing it; use the commit
mapping to find that spec.

The dispatcher collects these inputs with repository authority while preparing
the exact cycle head, before launching verification, and atomically deposits a
versioned node-owned `node-verification-context` artifact cited by exact
revision in `integration.prepared`. Specs use the event-authorized revision at
preparation, never an unsanctioned latest deposit or mutable ticket body.
Contributor specs freeze at preparation; resumed and concurrent verifiers read
the same cycle input, and a new cycle collects fresh contributor identities and
specs.

Hydration reads only that cited artifact, validates its cycle and range, and
allocates the public paths. It grants no general contributor read authority and
performs no Git provenance discovery; session and build scope permissions are
unchanged. Unknown identities, ambiguous or invalid trailers, and missing
source data prevent preparation; missing, corrupt or mismatched prepared inputs
fail hydration without publishing a manifest. Historical agent cycles without a
citation require a new prepared cycle; check-only cycles need no contributor
inputs. Leaf verification omits node provenance; leaf context is unchanged.

See [iterating inside a node](#iterating-inside-a-node) for authoring and
evolving these sources of intent.

## Iterating inside a node

Write the node spec as a finite integration charter: its goal, observable
completion conditions for the whole, and destination and merge expectations
under the effective policy. Put feature specifics in spec-standard children.
An open node supports three ways to iterate:

- **Add children.** Create spec-standard tickets targeting the node's ticket id,
  for example `ab ticket create "Account settings" --body settings.md --target <node-id>`.
  Ordinary children run their normal pipeline. Verification uses the provenance
  mapping to judge changes against the introducing child's spec or the current
  event-authorized node charter; a child contribution need not also be promised
  independently by the charter.
- **Push small maintainer-authorized tweaks.** Push to the node's recorded branch
  with meaningful commit messages describing intent. Verification reads the frozen
  range's owned `handPushedCommits` messages, judges quality and consistency, and
  cannot fail a tweak solely because it lacks a covering spec. Tweaks need no
  `Autobuild-Build:` trailer and land with the node exactly as pushed. Keep the
  node branch linear: rebase rather than merge, because landing refuses a merge
  commit or broken ancestry and raises operator attention naming the commit. This
  is maintainer iteration, not permission for phase agents to bypass their
  publication boundary.
- **Revise the charter when the charter itself changes.** Use
  `ab answer <node> --revise-spec replacement.md`, or update the ticket and import
  it with `ab answer <node> --revise-spec-from-ticket`. A ticket edit alone does
  not revise an active build. Children retain their specs, claims and targets;
  the node recollects and verifies the replacement revision, including on the
  same head and parent after failed verification. See
  [operator node spec revisions](#operator-node-spec-revisions) for admission
  restrictions.

Open children keep the node incomplete, including triage, backlog and ready
children. A child in the configured rejected state is not open. Completion remains finite: merged or otherwise ended nodes close
admission. Iteration does not relax verification of the exact head and parent,
or the configured readiness, consent and merge gates described above.

## Changing a parent

`ab ticket update NODE-1 --target NODE-2` reparents an open node;
`--no-target` moves it to the root. Omitted fields preserve existing values;
`--kind work` resets kind when valid. Only owned contributions replay onto the
new parent, then the same PR is retargeted. Empty and same-head moves need no
new commit or PR. Descendants restack only on their own demand.

The request is durable before the provider write. Source readback accepts the
new effective ancestry; branch publication, PR retargeting and completion have
separate receipts. Pending moves fence verification and merge and keep both
parents incomplete. Reparenting revokes merge consent; holds survive. Policy is
sampled again for the new parent, including when both parents have the same SHA.

Cycles, unopened/terminal parents, merge or closing nodes, unsupported PR
retargeting and busy writer operations refuse or defer the move with a reason.
Invalid direct provider edits leave effective ancestry unchanged and produce
durable diagnostics; restoring it clears the current refusal. Missing source
reads withhold acceptance, while an accepted operation can finish its reserved
Git/PR effects without the tracker. Ambiguous writes are reread on recovery.
Changing a claimed work ticket's target is refused before any combined patch is
written: abort and re-dispatch instead.

See [forge requirements](merge-policy.md#forge-requirements),
[restacking](restacking.md), and [migration from 0.x](migration-1.0.md).

## Integration detail

Both dashboards show destination (with the configured-base annotation for root
targets), row progress and steps, branch/restack state, and all open and merged
children with titles and states. Open children come first; live children show
their current phase, unbuilt children read `queued`, contributions read `merged`.
Cancelled tickets without contributions are excluded. Verification names the
expected steps and only outcomes bound to the current node head and destination;
failures name the repair-child instruction. Merge explains the rule and mode;
ready consent names `l` and `ab merge <slug>`. Conflicts name recorded files.
These are Store-only projections: additive `integration.observed.children`
metadata carries source/id, optional title and contribution build identity;
`node.item-conflicted.files` and conflicted `restack.replayed.files` retain paths.
Older events remain readable, with explicit unavailable titles/files. Display
metadata never changes completeness or merge eligibility.

## Demand-driven parent freshness

Collecting nodes may intentionally trail their parent. They refresh before
verification and merge, for queued dependency presence, on operator request,
and after accepted re-parenting. Descendants need independent demand; presence
requests follow only the minimal proven ancestor path. Unavailable immediate-parent
identities remain pending; durable availability facts bound idle preparation across
restart. Head, request, ancestry, alias and confirmed landing changes trigger a fresh
assessment. Re-parenting to another branch explicitly disposes of old destination
requests without claiming coverage. See
[restacking](restacking.md#timing-and-evidence) for timing, requests and distance.

## Polling and status

Opened integration nodes poll every tick until their durable activity has been
quiet for `policy.nodeIdleAfterSeconds` (default 600 seconds), then poll every
`policy.nodeIdlePollSeconds` (default 120 seconds). Holds and waiting for consent
qualify normally. Child claims, PR and merge activity, operator commands
(including repeated holds), restack requests and answers wake the next tick.
GitHub-only changes are discovered on the next due check, within the idle
interval plus normal tick scheduling while the dispatcher is running; failure,
cooldown and transport-budget gates still apply. Pending operations retain
active polling and action-time readiness checks remain fresh. Successful
`node.poll-checked` advisory facts preserve quiet history across restarts.
Each successfully observed activity or policy epoch records one quiet-period
anchor; unchanged active checks add no checkpoints. At the quiet threshold a
check may be immediately due, then each successful due idle check records its
completion. Growth is bounded by one anchor per observed epoch plus due idle
checks. Missing or unusable evidence forces a fresh check; interrupted or
contended writes leave the durable deadline unchanged and retry conservatively. `ab build status` reports active or idle cadence and the
last durably recorded successful check (or unrecorded evidence); this timestamp
can trail successful active checks.

## Operator node spec revisions

Operators may explicitly revise an opened idle collecting node or a node blocked on failed
integration verification without an escalation. Use
`ab answer <node> --revise-spec replacement.md` or, after amending its ticket,
`ab answer <node> --revise-spec-from-ticket`. Ticket edits alone do not revise
the build. Both forms enforce the same spec standard as leaf revisions.
Each kernel `spec.revised` records the exact artifact and operator identity
(with optional transport provenance); earlier revisions remain readable.
Ticket-origin revisions re-pin assets; supplied bodies preserve asset pins.
The node recollects and verifies the new revision, including on the same head
and parent after a failed cycle. Earlier cycles remain historical evidence
and cannot block or authorize merge under the replacement. Children keep
their specs, claims and targets; contributions are not restarted.
Active verification/reconcile or writer work, restack/reparent work, pause,
pending controls, merge intent and ended PRs refuse the no-escalation path.
A concurrent state change refuses publication with a retry explanation;
uncited artifacts are inert. Leaves still require an open escalation and
restart from `plan` after any unfinished reconcile resumes under the revised
spec and its publication is confirmed. A settled, unmerged leaf awaiting merge
revises without an escalation through `ab reopen`.
A revision of an optimization node may change its `autobuild-objective` block
but cannot remove it, and a revision of a plain node or a leaf cannot add one;
both refusals record nothing.



Parent node restacks are kernel rewrites. Child admission uses the dispatcher's
bounded indexed publication-receipt proof, retained in `target.moved.lineage`,
including after a child was paused across multiple restacks. External rewrites
without proof raise attention; node ownership alone never authorizes replay.
See [restacking](restacking.md).

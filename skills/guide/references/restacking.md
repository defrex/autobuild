# Restacking and change identity

A leaf contributes one net change, independent of its WIP commit count. Before
verification the kernel collapses its contribution relative to the effective
diff base and replays it onto the sampled destination. Implementation and review
do not rewrite history; the one exception is a build resuming from a ticket
wait, which the kernel restacks between phases so the resumed phase sees the
merged blockers. A build with nothing published fast-forwards to the
destination only when its local branch has no commits the destination lacks and
its workspace has no uncommitted tracked changes; otherwise the restack fails
and that local work is never discarded. Verification failures return to implementation; later
commits append until the next approved cycle. Later reviews use the effective
base from the preceding successful restack; the original cut remains provenance.

The terminal `Autobuild-Build: <slug>` trailer identifies a change across SHA
rewrites. Reachable identities determine presence, including blockers; old SHAs
alone do not. Each canonical leaf replay has one parent and one identity,
including an empty resolved change. Root leaf squash retains that identity;
node fast-forwards preserve ordered contributing identities.

## Timing and evidence

Destination heads come only from the authoritative forge branch; dispatcher-host
refs are never a fallback. Failed remote reads retain the accepted observation;
dispatcher-classified rate limits use repository forge degradation and cooldown. Changed
heads require immutable commit ancestry proof against the accepted target and
the destination base already used by replay. Missing capability or failed proof
defers new replay. A non-descendant without kernel lineage records
`target.rewritten` with branch,
previous SHA and observed SHA, and retains the accepted target. Repeated rewrite
pairs are deduplicated. Returning to a safe target clears the wait
(`target.rewrite-cleared` when the accepted tip is unchanged). Upstream
force-pushes are never adopted on top of existing work automatically:

- A leaf with no work of its own (no published head, no PR, no commits beyond
  its base in use) is reprovisioned from the current target by its next runner,
  without operator action: `target.rewrite-reprovision-prepared`, a branch
  reset, then `target.rewrite-recovered` (`reprovisioned`). A runner that dies
  mid-reset completes it forward.
- A leaf with work raises one `policy/target-rewritten` escalation per episode
  (a run of rewrites of the same rejected base), naming that base, the new
  target head and its own commits. `ab answer <slug> --accept-target` waives
  the rejected base (`target.rewrite-recovered`, `accepted`) and restacks its
  own commits onto the target at the next replay boundary; `ab abort` is the
  other way out.
- A node waits, and raises watch/wait attention once per episode.

`ab build status` names a leaf's recovery state, and the base when the build's
first provision adopted it from a pre-existing branch. Accepted node reparenting
starts a new branch scope; frozen transactions recover their retained inputs.

Kernel restacks of a node are admitted through durable guarded publication
receipts, not treated as external force-pushes. The dispatcher walks an index
keyed by node and previous head, at most 64 receipt lookups from each child
baseline; cost is capped independently of journal length or total receipts.
Exact links use point lookups. When forward child landings separate restacks,
the dispatcher walks backwards from the latest publication with an indexed
previous-receipt cursor. Every gap requires immutable ancestry from the earlier
published head to the later receipt's previous head, as do the baseline and tip
ends of the proof. Missing links never imply rewrite authority.
The proven receipts travel in `target.moved.lineage`; build-scoped runners use
that recorded proof without reading another build. Clearing attention for an
unchanged accepted SHA retains newly proven lineage in `target.rewrite-cleared`.
Missing receipts or a gap
over 64 still record `target.rewritten` and raise attention. Each hop makes at
most two immutable ancestry comparisons. The exact walk and gap recovery share
the same 64-read cap, including unsuccessful lookups. Unchanged accepted
polls read no receipts or event rows.


Accepted destination observations are durable `target.moved` facts, including while an
agent runs. Verify-entry restack freezes a current base before verification;
path selection excludes upstream-only paths. A build leaving a ticket wait
restacks with trigger `wait-resume` before its declaring phase resumes, when the
target moved from the base its work sits on; an unchanged target resumes
without a restack. Published work replays through the guarded restack, and a
conflict runs reconcile before the declaring phase resumes. A clean replay for
a wait declared in verify or finalize starts a fresh verification cycle on the
restacked base: every configured step re-runs at a new attempt before finalize
or merge. With nothing
published, the local branch fast-forwards to the target (`restack.advanced`)
only when it has no commits the target lacks and the workspace has no
uncommitted tracked changes; unpublished local commits or uncommitted tracked
changes prevent the advance and are never discarded. A wait declared by a
reconcile session whose replay recorded no publish intent supersedes that
replay when the target moved, discarding its undeposited resolution, and
replays the published head onto the current target instead. After finalize and post-steps,
waiting leaves restack when the target moves. Node-target finalize contributions
are canonicalized before guarded merge even when the target SHA is unchanged.
Clean replay starts no agent. A clean awaiting-merge leaf rewrite preserves completed
verification when build-owned config is unchanged, even when replay replaces
the pin commit's ancestry, unless a
[clean-restack policy](#clean-restack-re-verification) opts steps in for a
root-targeting leaf. Reports retain their actual cycle base/head.
Changed config still starts a fresh verification cycle while waiting. Before
running further verification steps, cycles also require known pin ancestry;
a future cycle captures fresh config from its checkout. Configuration
supersession is separate from replay and reconcile. Conflicted replay runs
reconcile and verification, and initial verification cannot be skipped through
post-reconcile policy.

A replay that conflicts only in declared generated files is regenerated rather
than reconciled; see [Generated-file conflicts](#generated-file-conflicts).

Nodes observe parent movement durably but restack only on demand: before a
complete nonempty node verifies; before merge if its parent moved; when queued
dependency presence requires an ancestor change; on `ab restack <node>`; or on
accepted re-parenting. There is no eager mode or cadence option. Nested nodes
need their own demand. Existing frozen transactions, including ones reserved
before upgrade, finish first; later demand coalesces onto the latest parent.
Leaves keep verify-entry, wait-resume and awaiting-merge restacks for every target.

For observation cadence, durable wakes and last-check evidence, see
[node polling and status](integration-tree.md#polling-and-status).

Presence demand uses change identities, never ticket resolution alone. It follows
only the path from the nearest proven ancestor source down to the dependent's
actual destination, processing ancestors first. Unrelated siblings stay idle;
changes absent from all ancestors cannot trigger a speculative replay. Tickets
remain queued until presence is observed in their destination.

A presence request whose identities are absent from its immediate parent remains
pending while ancestors restack or reconcile. A durable availability observation
allows unchanged idle ticks, including after restart, to skip repository preparation
and native auto-merge cancellation. Exact node/parent heads, contribution base,
request contents, accepted ancestry, foreign aliases and confirmed landing evidence
invalidate that observation when they change; polling timestamps do not. Confirmed
landing evidence comes from every repository build, including mixed-version deferred
builds whose own decisions stay withheld, so the dispatcher check and the node
transaction assess the same fingerprint. Failed assessments never establish
unavailability. Availability is not proof of destination
coverage. Moving to another destination branch explicitly settles obsolete requests
with `destination-changed`; losing identities on the same branch leaves them waiting.
Native auto-merge is suspended with confirmed, reusable receipts only when replay
is actionable, and is revalidated during recovery before rewrite effects.


`ab restack <node>` (operator tool `builds.restack`, input `{repo, slug}`) records
a durable request, coalescing pending demand. It refuses leaves, terminal nodes,
and unopened nodes. Paused or blocked nodes wait for their normal safety gates.
A request arriving during replay survives until its parent and required identities
are covered. Re-parenting invalidates requests for the old destination.

Both dashboards use `+N` beside the destination for commits it has that the
build lacks, no suffix when current, and `+?` when unknown. Merged and closed
builds omit the suffix. Terminal list rows put `→ destination +N` on the slug
line; work steps follow immediately and integration progress keeps only the
bar and child counts. Detail target/Parent fields use the same suffix.

Work distance counts destination commits absent from the sampled current build
head (`BUILD..TARGET`). It is advisory durable telemetry refreshed during normal
target polls, including when the build head changes. Unavailable or stale samples
are unknown; this observation does not change merge or restack decisions.

Integration parent distance counts commits reachable from the observed parent
but not the last confirmed contribution base; it is not elapsed time or poll
count. Samples are invalidated by replay or re-parenting. This freshness gate
applies to nodes: a stale node cannot verify or merge; inventory and child merges
continue while it collects.

Restack and reconcile publication reject tracked modifications with the existing
clean-worktree error. Before a replay, preparation handles them as described in
[Tracked dirt before preparation](#tracked-dirt-before-preparation). Nonignored untracked files do not block publication and
remain unpublished and untouched; each publication that encounters them records
a path-bearing `observation.recorded` followup, deduplicated by operation,
transaction, candidate SHA and exact path list on recovery. The phase-terminal
D5 clean-worktree rule for `ab done` remains unchanged.

Before a leaf replacement (automatic restack, reconcile or remote publication
settlement) the kernel keeps the tips named by history and rewrite facts, the
displaced heads and the temporary change, best effort, per commit:

| Order | Where | Recorded by |
|---|---|---|
| 1 | Immutable archive ref `refs/autobuild/archive/<slug>/<sha>`, exact readback | `archives` on `restack.rewritten` / `reconcile.rewritten` |
| 2 | Forge refused: BuildStore `history-objects-<sha>`, a thin pack of objects the frozen target base does not reach (chunked like replay copies); an ancestor of that base needs no copy (`target`) | `history.retained` `store` / `target` |
| 3 | Copy failed too: nothing; the rewrite proceeds with one build-scoped `history-unretained` followup observation | `history.retained` `unretained` |

- `history.retained {operation, id, base, store, target, unretained}` is decisive;
  older runtimes defer on it.
- Retention never uses a branch or tag. An archive ref naming a different commit
  is an `ArchiveConflictError`: never retried, never a fallback. Transient forge
  failures retry.
- Readers (preparation, regenerated-restack adoption, candidate recovery)
  restore in the same order: local repository, archive ref, store copies
  (`reconcile-change-<sha>`, `replay-objects-<sha>`, `history-objects-<sha>`),
  then the published build and target branches.
- A commit retained nowhere redoes the work: an unpublished transaction
  re-prepares from the published branch as `<id>-redo`; a requested candidate is
  retired through `publication.candidate-retired`.
- Node writes (restack, landing, integration landing, node verify head) retain
  the same way, excluding the published head they build on, and record non-forge
  outcomes in decisive `node.history-retained {operation: restack | landing |
  integration-landing | verify, ...}`. Inputs kept nowhere stay reachable from
  published branches, so the write proceeds after the shared warning.
- Node recovery (restack, landing, closed-node settlement, node-conflict
  reconcile) restores reserved inputs before reading them; an input kept nowhere
  before the guarded update landed abandons the reservation, and the next node
  transaction reserves again from the published branches.
- Workspace preservation is strict: archive ref, else a `history-objects-<sha>`
  store copy over the preservation base, else release is refused. Abort cleanup
  is one exception: when preservation fails it records
  `workspace.commits-lost` and releases. Merged completion is the other: the
  merged commit is on the target, so a merged build's workspace is released
  without preservation, after `build.completed` is recorded.
  Before cleanup, a pending `publication.requested` is covered when its commit
  equals the merged PR's head or landing, or a host-side forge ancestry proof
  places it below either. A covered request is recorded `publication.lost`
  without settlement; an uncovered request, or one whose ancestry is unknown,
  is settled as every release settles it. A cleanup the pass cannot finish
  leaves the build completed with `releasePending` set, and later janitor
  visits retry it. Store-kept
  heads go on decisive `workspace.commits-retained`, and replacement
  provisioning restores them on any host.

Remote archives also publish
commits present only on the remote: GitHub uses create-only Git-reference REST creation
when the workspace lacks the commit, retaining guarded Git pushes for local objects.
When the environment refuses a non-branch Git push of an archive ref, as Claude Code on
the web's GitHub proxy does, GitHub creates the identical archive ref through the same
REST call; a commit that exists only in the local workspace cannot use this fallback and
fails naming both refusals, which leaf retention absorbs into its BuildStore copy. Vercel Sandbox workspaces get the same fallback:
the guest pushes first, the dispatcher creates the ref with host-held credentials after a
refusal, and the guest's exact readback confirms it.
Exact remote readback confirms publication, then a non-shallow fetch of only that exact
archive ref (without tags, configured refmap expansion or a depth limit) restores
missing commits and their missing ancestry, writes no shallow boundary, leaves an
already-shallow repository's existing boundaries unchanged, and verifies the commits
locally before returning. `restack.*` facts record
preparation, replay, intent, retained replacement, contention and completion.
Unpublished request/loss records alone cannot preserve objects from a released
sandbox. The forge is authoritative for publication: after a push or on recovery,
its branch head must equal the intended SHA before completion. Local refs are
caches refreshed without an expected-old guard after confirmation; checkout files
are untouched. Local-git's shared database is the forge and retains authoritative
CAS. Remote publication uses exact expected-head leases and durable reservations; contention retains evidence
and retries without overwriting another writer. An overtaken successful guarded
write can retain its factual receipt, but unconfirmed candidate ancestry cannot
prove a write or promote a base. Contribution ownership uses recorded boundaries,
stable build identities and confirmed foreign rewrite aliases, never a merge-base
against the current destination. Remote guests park for trusted
publication after teardown. Historical merge reconciliations keep their original
interpretation and supply a promoted contribution base for later replay.

Replay retention (`replay-objects-<sha>`) and leaf history retention (`history-objects-<sha>`) store thin Git packs in bounded binary chunks, with a fixed-size completion manifest written only after every chunk is acknowledged. Digest-keyed chunks make interrupted writes retryable; incomplete uploads are never restored. Recovery validates all chunk sizes and the pack digest before installation, and requires the base objects (restoring node prefixes in order). Existing single-artifact base64 packs remain readable. Retained replay and history artifacts are read only when the requested commit is missing locally, never by idle polling.

## Clean-restack re-verification

A cleanly restacked waiting leaf lands without re-running verification by
default. To catch semantic drift a clean replay cannot see, such as a new lint
rule, a tightened type or a changed shared export on the target, opt steps in:

```toml
[verify.lint]
kind = "check"
command = "lint"
afterCleanRestack = true
```

| Setting | Default | Effect |
|---|---|---|
| `[verify].afterCleanRestack` | `false` (omitted) | Repository default for every step. |
| `[verify.<step>].afterCleanRestack` | inherited | Overrides the default in either direction. |

- **Scope.** Only a root-targeting leaf's clean awaiting-merge restack,
  including a resolved `[[generated]]` regeneration. A leaf targeting an
  integration node relies on the node's own verification before root.
- **Frozen policy.** When at least one step is enabled, the runner records the
  resolved ordered policy as `cleanRestackPolicy` on
  `restack.publish-intended`, `restack.rewritten` and `restack.completed`.
  Recovery after a crash keeps it, even if configuration changed.
- **Fresh cycle.** That completion starts a verify cycle at a new attempt on
  the restacked base and head. Opted-in steps run under the usual plan and
  `paths` rules; the others record `skipped` with
  `skipCause = "clean-restack-policy"`. No further restack runs.
- **Landing.** The leaf does not land until the cycle is satisfied. A failure
  routes to implement, code review and ordinary verification, and counts
  toward `maxVerifyAttempts`. On success, landing consent survives as for any
  clean restack.
- **Cost.** Every target move under a waiting leaf re-runs the opted-in steps.
  Prefer cheap deterministic checks; an agent step re-runs only when opted in.

Omitted or all-false settings record nothing, so existing builds behave
exactly as before.

## Node contributions and recovery

Node replay enumerates oldest-first first-parent contributions above the last
completed boundary (initially the opening SHA). Inherited foreign history is
excluded from node ownership; the boundary advances only on confirmed completion.
Ordered source identities survive, and identities already reachable upstream
are dropped. Untagged commits, including empty ones, are foreign.

A separate node writer lease and durable reservation serialize restacks and
child merges. Reservations freeze expected head, parent, contribution boundary,
archives, changes and merge proofs. Lease expiry recovers the same operation,
not a competing one. Prepared/conflicted/replayed item receipts, publication
intent, proven replacement and settlement distinguish each recovery boundary.
Inventory retains its sampled source boundary even while the confirmed parent
boundary stays unchanged. It exposes source identities, hand-pushed changes (node-owned foreign commits), active operation,
conflict item and unsafe merge evidence.

Only a conflicted item attaches a runner. An item that conflicts only in
declared generated files is regenerated by that runner with no session (see
[Generated-file conflicts](#generated-file-conflicts)); any other conflicted
item runs a reconcile session. That session receives the original
source build's pinned spec, approved plan and implement-notes, with the integration
owner identified separately. Missing artifacts or invalid identity escalate.
Foreign conflicts receive commit metadata and a diff; unclear intent escalates.
Completion validates exactly one commit on the item's replay base, preserving
identity or foreign status. The agent never publishes the stack; dispatcher
publication waits for session and execution settlement.

## Generated-file conflicts

A repository declares generated files and the commands that rebuild them in
`autobuild.toml`'s `[[generated]]` table. When every conflicted path of a
replay is declared, the runner regenerates instead of starting a reconcile
session. It takes the target's side of each conflicted file, runs each owning
command once from the workspace root, and commits the result as the change's
replay with its original message and author. Edits that applied cleanly are
committed unchanged.

- **Leaf restack.** `restack.regenerated` records the files, the commands and
  the outcome. A `resolved` replay's head is retained before the fact is
  written, and then publishes like a clean restack, so verification follows the
  clean-restack rules, including any
  [clean-restack policy](#clean-restack-re-verification) while waiting to merge;
  the configured verify steps still check the result.
  The regeneration counts as conflict resolution for merge consent: consent
  given under a `paths` or `within` rule is revoked, with
  `landing.consent-revoked`, when the regenerated files match it, even though
  no reconcile session ran.
  After a crash or on a replacement workspace, the runner restores that
  retained head instead of rerunning the commands.
- **Node item.** The item's runner regenerates in the node's execution sandbox,
  records `node.item-regenerated`, retains the head and writes the item's
  receipt. No reconcile session starts; the next dispatch continues with the
  remaining items. A resolved fact whose receipt is missing is finished from the
  retained head on the next attempt.
- **Fallback.** `skipped` (some conflicted path is undeclared) and `failed` (a
  non-zero exit, a write outside the declarations, the command changed the Git
  index, or conflict markers left) commit nothing. The command's output is removed, the recorded conflict is
  restored, and an ordinary reconcile session resolves it.
- **Mixed conflicts.** The reconcile context lists the conflicted generated
  files and their commands as `generated`, and a failure's reason as
  `regeneration.reason`. The agent resolves the other files first, then runs
  the commands and stages their output; it never hand-merges a generated file.

`ab build status` adds `(regenerated: <commands>)` to a leaf's `restack:` line,
and `· N regenerated` or `· regeneration failed` to a node's restack lines.
`ab watch --event 'restack.*'` or `--event 'node.item-*'` shows each outcome.
Repositories that declare nothing restack exactly as before.

## Tracked dirt before preparation

Uncommitted changes to tracked files, typically left by `[commands].setup` on
a relaunch, never strand a restack or reconcile preparation:

| Dirt | Outcome |
|---|---|
| Only declared `[[generated]]` paths | Restored to `HEAD`, one `followup` observation recorded, replay proceeds |
| Any undeclared path | Preparation refuses, touches nothing, raises `policy/dirty-worktree` naming the undeclared paths |

The same classification runs again just before a completed automatic replay
or an intended candidate publishes, so a relaunch or crash at any point of the
replay cannot reach publication with dirt. A fresh automatic restack and a
fresh epilogue reconcile check before
`restack.prepared` or `reconcile.started`, so a refusal freezes nothing and
spends no phase-failure budget. Answering the escalation with guidance or a
bare retry returns the build to `implement`:

- **Nothing frozen.** `implement` runs with the question, its paths and the
  answer as feedback.
- **Frozen, no publish intent.** The kernel records `reconcile.superseded
  {cause: dirty-worktree}`, returns a workspace the replay left detached to
  the build branch with the changes intact, then runs `implement`. If the
  target also changed a dirty file, so Git cannot carry it, the changes are
  first set aside as artifact `dirty-worktree-<escalation>`, as below. The
  abandoned restack is decided again from the new head.
- **Frozen, publish intent recorded.** The candidate settles first: the
  undeclared changes are stored as artifact `dirty-worktree-<escalation>` (a
  byte-exact binary patch, captured without textconv or external diff
  drivers) with observation `dirty-worktree:<escalation>:set-aside`,
  restored, and the frozen candidate publishes as recorded. The `implement`
  feedback names the artifact and how to re-apply it. If the set-aside runs
  again before the restore (after a stop, or when relaunch setup rewrote a
  path), a changed tree is stored as a new artifact revision first; it keeps
  every file an earlier revision held, so the latest revision is complete.

Autobuild never commits or discards undeclared changes on its own, and the
escalation never needs an abort.

## Foreign merges

Before any replay or publication, inspect every merge's non-first-parent history,
including nested side history, against identities reachable in the frozen parent.
Flattening is safe only when the merge has no own identity and every side-history
identity is already present upstream. It becomes one foreign first-parent delta,
including resolution content or an empty result; side identities stay inherited.
An identity-bearing merge, absent upstream side identity, malformed or ambiguous
identity refuses the whole restack. The branch and contribution boundary remain
untouched and the integration build escalates with offending evidence. The kernel
never preserves merge topology or decomposes an unsafe merge automatically.

See [integration trees](integration-tree.md), [merge](merge-policy.md), and
[migration](migration-1.0.md).

Native cancellation receipts are candidate- and operation-specific. Publication
retries confirm forge state before reusing a receipt; external re-enables require
another confirmed cancellation. Classified transient merge failures retain
retry eligibility and recheck authorization after repository forge cooldown.

## Leaf publication retry recovery

A historical `publication.lost` does not prove that every copy of its candidate
is gone. Recovery checks the exact branch and private archive refs and retained
store copies first. Replay copies are read in either format (chunked manifest or
legacy base64 pack); a thin pack whose base is missing fetches the published target
first and applies with `git index-pack --fix-thin`. An available candidate is
retained best effort before guarded publication continues; a refused archive does
not block it. A genuinely missing reconcile or automatic restack candidate records
`publication.candidate-retired`, abandons its obsolete request, and replays the
producing operation with a fresh transaction identity. Its frozen target,
reconcile occurrence or automatic trigger, cycle, and message survive. The
retired candidate is excluded from retention requirements unless independently
required by proven history. This reconstruction consumes no infrastructure
attempt and no additional conflict occurrence; it needs no operator guidance.
A bare retry also clears an existing infrastructure-limit escalation through
ordinary retry semantics. Unavailable inspection defers rather than proving loss.

Leaf restack and reconcile publication retry classified transient forge or transport
failures six times after the initial attempt, waiting 30, 60, 120, 240, 300 and
300 seconds. `publication.retry-scheduled` records the operation, frozen rewrite
identity, episode anchor, failure ordinal, last error and absolute retry time;
restart resumes that schedule without rerunning a resolver whose candidate remains available. These retries do
not consume `maxPhaseAttempts`. A seventh transient failure records
`publication.retry-exhausted` and raises `publication-retry-limit`, naming the last
error and six retries. Answering that escalation opens a fresh publication episode
for the same retained intent without resetting agent phase failures. Pending
publication keeps its workspace through backoff and unresolved exhaustion.
Dispatcher-classified rate limits retain repository cooldown and consume no publication
retry allowance. Rejected pushes, lease conflicts, dirty trees and unclassified
errors retain their existing behavior.

Preserved restoration checkpoints survive repeated replacement; a published
reconcile or restack rewrite retires the old checkpoint. Node, restack and
reconcile rewrites also supersede a branch checkpoint that the build's bounded
record of its latest 64 replaced heads covers: provisioning keeps its archived
objects but never restores it over the branch. Coverage older than that bound
falls back to refusing divergent branch work.
Recovery context applies to the following session and its repeated hydration; later
sessions do not inherit obsolete reconstruction instructions.

## Ticket preparation before build creation

Before claiming, the dispatcher journals a repository-scoped preparation intent;
a won claim, the selected creation slug and, when the build store attests keyed
creation, the attempt's creation key are durable boundaries. Caught
asset-copy, spec-authoring, naming, and build-creation failures return the ticket
to configured Ready; a nonconforming spec goes to configured Triage. Once a
confirmed claim's ticket is back, one repository `ticket.handed-back` reports it
(cause `preparation-failed` or `spec-bounce`, with the missing spec parts) before
the attempt resolves; an attempt reports at most once. Recovery
point-reads the selected slug and, for a keyed attempt, the canonical slug derived
from the repository, selected slug and key: one matching record and atomic
`build.created` retain ownership even if creation threw after committing or its
response was lost.
A bounded hosted invocation may journal an admission without a claim, when the
preparation would not fit before its work deadline, and stamps every intent with
that deadline. An attempt the deadline interrupted, with no failure or bounce
recorded, is carried: the next bounded invocation resumes it first in its floor
place (`early-starts` for urgent or manual starts, `admission` for other
preparations) from its durable boundaries, and it is never returned to Ready.
Unavailable or conflicting readback never authorizes release or a replacement
build. Pending attempts retain the original failure, latest recovery error and
retry deadline in the canonical repository reduced value; resolved attempts
leave that value. Under repository ownership, each tick admits at most eight
due recovery attempts, before intake and independently of capacity or intake
settings, with a 30-second durable retry delay after recovery failure. Unresolved
ticket identities remain withheld. An uncertain claim outcome or unrelated
external ticket state, missing ticket/state, conflicting slug ownership, builds at
both identities, or an unknown creation outcome (an unkeyed attempt on a store
that allocates slugs, where absence is not evidence) terminates automatic
recovery with an `abandoned` resolution and diagnostic reason. The
ticket is left unchanged; an operator can leave it finished or cancelled, or
inspect ownership and explicitly return it to Ready for another attempt. These
cases stop provider polling and further durable diagnostic appends. The tick
that records the abandonment reports one dispatcher diagnostic naming the
ticket and attempt, whether the claim was confirmed or its provider outcome is
unknown, and the recorded reason. If that tick fails for any reason, its
failure error carries the diagnostics instead. Later ticks do not repeat it.
The `abandoned` resolution event records whether the claim was confirmed, and
default `ab watch` repository attention reports the same line once as it lands,
whether or not its tick failed; a fresh watch does not replay historical
abandonments.
Recovery failures are
reported without preventing janitor, lease sweep, or other dispatch recovery.
This is not general process
crash recovery. Confirmed Ready/Triage transitions settle idempotently, so a
failed bounce comment does not return an invalid ticket to Ready.

Once a build is established, ordinary interrupted-dispatch recovery completes
its missing boundaries; preparation cleanup cannot release its claim.

## Spec revision during leaf reconcile

If a leaf spec revision arrives during an unfinished reconcile, the same reconcile attempt resumes under the revised spec on its retained frozen target. Its replay and committed contribution remain owned by reconcile. Confirmed publication must settle before the fresh plan loop opens; prior approvals and verification remain invalidated. The retained transaction and restack identity are reused; no abort or destructive reset is needed.

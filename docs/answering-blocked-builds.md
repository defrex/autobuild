# Answering blocked builds

A build is **blocked** while one or more escalations are open. Inspect them with
`ab build status <slug>`, then choose the resolution that matches the problem.
Every action below is sessionless, records a human-authored fact, and accepts
`--store <ref>`.

A blocked build holds no capacity slot once nothing is still working on it.
Answering doesn't give it one: it waits as a `resume` request ahead of ticket
claims at its level, higher levels first, and runs once a slot frees. A build whose
work goes on keeps its slot through the answer and requests nothing: another
step of its verify stage still running, a launch in flight, or a running
execution launched with the slot. A `--revise-spec` answer requests nothing
until the revision lands.

| Need | Command | Effect |
|---|---|---|
| Give the phase a decision or missing information | `ab answer <slug> <text>` | Records `guidance`. In a review loop it feeds the next producer round; a ticket wait's answer instead resumes the phase that declared it, including the same review round. |
| Try again without guidance | `ab answer <slug>` | Records a bare `retry`; no prose is delivered to an agent, with two exceptions. A ticket wait's declaring phase, resumed at its original round or attempt, still gets a one-line summary and its `wait` block; a verify or finalize wait that restacked re-runs verification at a new attempt without that block (see [Ending a ticket wait](#ending-a-ticket-wait)). A `dirty-worktree` escalation's next `implement` round gets the dirty-file question, its paths, any recovery instructions and a one-line retry summary as guidance (see [Dirty tracked worktree](#dirty-tracked-worktree)). |
| Widen an exhausted review loop | `ab answer <slug> [<text>] --review-round-ceiling <n>` | Answers the open `review-round-limit` escalation and replaces the configured cap with absolute ceiling `n` for that loop and spec revision only. |
| Retire a review disagreement | `ab answer <slug> --dismiss` | Records `dismiss-finding` for each escalation that cites a real finding id. The next reviewer is told not to re-raise that chain. |
| Replace the build contract from a file | `ab answer <slug> --revise-spec <file>` | Records the replacement as the next spec revision and restarts leaves at `plan`; nodes recollect and verify. |
| Re-import an amended ticket | `ab answer <slug> --revise-spec-from-ticket` | Reads the build's recorded ticket and performs the same revision. |
| Recover a dirty tracked worktree | `ab answer <slug> [<text>]` | Answers a `dirty-worktree` escalation; the build returns to `implement` with the dirty paths. See [Dirty tracked worktree](#dirty-tracked-worktree). |
| Accept a rewritten target | `ab answer <slug> --accept-target` | Answers only a `target-rewritten` escalation; the build's own commits restack onto the current target. See [A rewritten target](#a-rewritten-target). |
| Abandon the build | `ab abort <slug> [--to ready] [--reason <text>]` | Irrevocably requests abort. Abort closes the build's open escalations without answering them. Cleanup returns the ticket to Triage, or with `--to ready` to Ready with its blockers kept, and then reports `ticket.handed-back`. Ready requires the current ticket to meet the spec standard; otherwise cleanup returns it to Triage, and the comment and event name the requested destination and the missing parts. An [optimization attempt](optimization-nodes.md#landing-and-settlement) is the exception: its abort settles `aborted`, ignores `--to`, reports no `ticket.handed-back`, and the node moves the ticket to Rejected after cleanup. |

The dashboard's blocked-build `r` shortcut requests an inline answer step that
supports guidance and a blank retry. While that step is open, it is exclusive
to the selected row: the row exposes only **SUBMIT** and **CANCEL**. Its ordinary
**RESUME**, **ABORT**, auto-merge, and detail controls are unavailable, and the
`r` and `a` row shortcuts do not trigger them (those letters remain ordinary
text while typing in the guidance field).

A successful submit records the trimmed guidance, or a bare retry for blank
input, resumes through the normal answer lifecycle, and closes the local step.
**CANCEL** or Esc closes it without writing and preserves both the selected
build and whether its detail was open. A later **RESUME** can request a fresh,
empty answer step. A later **ABORT** first replaces the row controls with local
**CONFIRM ABORT** and **CANCEL** confirmation; no durable abort occurs until it
is confirmed.

Controls on unrelated rows retain their established target-aware behavior.
Activating one leaves the old answer mode, selects that row, and performs its
normal action. The selected build's full detail names the CLI-only dismissal
and revision commands; it does not provide a spec editor.

Restarting `ab dispatch` or running `ab dispatch --once` is not an answer or a
retry action. Every open phase and policy escalation, including every setup
cause, survives dispatcher startup until your operator agent, within your
instructions and authority, or you answer through one of the paths above. A
janitor escalation is the exception: its ordinary retries continue across
startup, a successful attempt closes it unanswered, and a bare retry only brings
the next attempt forward. Startup still recovers unblocked work and acknowledges
pending operator commands.

## A rewritten target

When a leaf's target branch is force-pushed so that it no longer descends
from the build's base, Autobuild never adopts it on top of the build's work by
itself:

- A build with no work of its own (no published head, no PR, no commits beyond
  its base) is reprovisioned from the current target by its next runner and
  continues without an answer.
- A build with work raises one escalation whose question begins `target main
  was rewritten`, naming the rejected base, the new target head and the build's
  own commits. Later rewrites of the same base raise nothing new.

Answer it with `ab answer <slug> --accept-target` to restack those commits onto
the current target before any further verification, or abort the build. Other
answer forms skip this escalation. If the accept finds unpublished local
commits that no open phase owns, it is refused with a fresh escalation listing
them.

## Dirty tracked worktree

A `policy/dirty-worktree` escalation means tracked files have uncommitted
changes outside `[[generated]]`. Its question names the paths (at most 20, then
`(+N more)`) and the origin:

- **Setup.** `[commands].setup` newly modified them at attach or after a base
  move, before the next phase ran. Code review never sees them. The check is
  skipped when that phase is a `reconcile`, whose resolver works on its own
  in-progress replay; restack and reconcile preparation still classify tracked
  dirt before replaying.
- **Restack or reconcile preparation.** They were present when a replay was
  about to start. Changes confined to `[[generated]]` never get here; they are
  discarded before the replay.

Autobuild never commits or discards these files on its own. Answer with
guidance (`ab answer <slug> <text>`) or a bare retry (`ab answer <slug>`); both
return the build to `implement`, whose feedback is the question, its paths and
your answer:

| State when answered | What happens before `implement` |
|---|---|
| Nothing frozen | Nothing; `implement` runs at the next round. |
| A frozen restack or reconcile with no publish intent | `reconcile.superseded {cause: dirty-worktree}`; the workspace returns to the build branch with the files still changed. When the target also changed one of them, the changes are first stored as artifact `dirty-worktree-<escalation>` and restored, as in the next row. |
| A frozen candidate with a publish intent | The changes are stored as artifact `dirty-worktree-<escalation>`, restored, and the candidate publishes as recorded. The feedback tells the agent to fetch it with `ab artifact download` and `git apply --binary --3way`. |

The agent commits, reverts or regenerates each file, or fixes
`[commands].setup` or `[[generated]]`. A crash during that round reruns the
same round with the same feedback, and setup's dirt check is skipped for it.
The build then continues through code review and a fresh restack. Do not
abort; aborting discards the build's work for a recoverable condition.

## Ending a ticket wait

A build whose agent ran `ab wait-on` asks to wait on other tickets. Until the
dispatcher validates the request on its next tick, the build keeps its
capacity slot and `ab build status <slug>` reports the wait as requested. A
refused request writes nothing to the source ticket; the request and its
refusal stay in the build log, and the declaring phase re-runs with the
refusal as guidance.

Once accepted, the build's escalation question begins `Waiting on`,
`ab build status <slug>` shows a `waiting on:` line naming the tickets, its
ticket lists those tickets in `blockedBy`, and the build holds no capacity
slot. `ab builds` and both dashboards show it as `WAITING` on those tickets
rather than as a blocked question; in `ab builds --json` its `status` stays
`blocked` and a `wait` field names the tickets. On either dashboard, `r` or
RESUME on a waiting build answers it. An unbounded dispatcher checks open waits
on every tick and ends the wait on its first tick after every named ticket
completes; a bounded (hosted) dispatcher checks open waits in Place 4 (`waits`)
on the `ticketScanIntervalSeconds` cadence (tracked via `waitsCheckedAt`,
independent of intake) and ends the wait on the first cadence-due invocation (or
carried wait pass) after every named ticket completes. A wait with some tickets
still open stays in place. To end it early, for example when the work landed another
way, `ab answer <slug> <text>` or a bare `ab answer <slug>` ends the wait.
Either way the build waits as a `resume` request and takes the next free slot ahead of ticket claims at its level (higher levels first; `ab priority <slug> urgent` expedites it). If its target
branch has moved past the base the build's work sits on, the build first
restacks onto the target's current head so the resumed phase sees the merged blockers; a conflicting
restack shows as `reconcile` and resolves first. The phase that declared the
wait then re-runs at the same round or attempt. Its `guidance.json` carries a
`wait` block naming the tickets, the reason, and how the wait ended. A wait
declared in a verify step or finalize is the exception when the build
restacked: verification re-runs from the first step on the new base, at a new
attempt, before finalize or merge, and the verifier receives the answer as
guidance without the `wait` block.

If a named ticket is rejected or deleted, the wait can never end by itself.
The dispatcher then ends it with an ordinary `wait-unresolvable` escalation
that names the ticket and why, and the build shows as blocked in the default
attention filter. Answer it with guidance to resume the declaring phase without
that ticket, revise the spec, or abort. Resumption follows the rules above:
guidance resumes the declaring phase at the same round or attempt with the same
`wait` block, unless a verify or finalize wait restacked onto a moved target,
in which case verification re-runs from the first step at a new attempt and
receives the answer as guidance without the `wait` block.

A wait declared in `implement` first publishes the build's commits, so the
agent must commit or discard its changes before running `ab wait-on`; the
command refuses a dirty worktree. When a local push fails, the command
records no wait and the same session can fix the failure and run it again.
When a remote publication is lost before the wait is entered, the dispatcher refuses the
wait with cause `publication-lost` and implement re-runs with the refusal as
guidance.

## Widening an exhausted review loop

`--review-round-ceiling` is available only while the selected build has one open
`review-round-limit` policy escalation. The positive integer is an absolute
ceiling, not an increment: setting 12 again leaves the cap at 12. The answer and
override are one durable human-authored event, so no dispatcher restart is
needed and replay preserves the value.

The escalation's phase selects the plan or code loop. The other loop and every
other build keep the configured `maxReviewRounds`; `spec.revised` clears both
loop overrides. The stall threshold still applies before the widened round cap.
A ceiling cannot be supplied pre-emptively, as a standalone control, or together
with `--revise-spec`/`--revise-spec-from-ticket` because revision resets the
round budget itself. Current overrides appear in `ab build status` and on the
dashboard.

## Dismissing findings

Dismissal is evaluated per escalation. A blocker that cites no real
plan-review or code-review finding remains open, even when another blocker is
dismissed. Answer the remainder with guidance or a blank retry. Dismissal
settles only the cited chain: a reviewer can still report a genuinely different
problem in the same file under a new finding id.

## Revising the spec

Leaf revision requires an open escalation because the spec is the contract against
which every downstream approval is measured. The replacement must satisfy the
same spec-standard quality gate used at dispatch; a non-conforming body is
rejected before an artifact or event is recorded, leaving the build blocked on
its current revision.

A successful answer records a human `escalation.answered` fact naming the exact
replacement artifact, followed by kernel `spec.revised`. The leaf re-plans and
pre-revision reviews, verification, and finalize completion do not satisfy the
new run. Historical phase runs remain pinned to the revision they saw. An
already-open pull request is retained and updated rather than duplicated.

If a leaf spec revision arrives during an unfinished reconcile, the same reconcile attempt resumes under the revised spec on its retained frozen target. Its replay and committed contribution remain owned by reconcile. Confirmed publication must settle before the fresh plan loop opens; prior approvals and verification remain invalidated.

The two events make interrupted work safely resumable. If the answer was
recorded but `spec.revised` was not, a repeated revision command publishes the
body named by that earlier answer; it does not read or authorize a newly
supplied file or ticket body.

A build that has already become terminal cannot restart. This includes the
short windows where its PR has merged or closed and completion is underway, or
where an abort request is pending. Abort is irrevocable; after cleanup, dispatch
the returned ticket as a fresh build if work should continue.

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

## Acknowledging an escalation on a completed build

A done build can still gain an escalation: the post-landing integration audit
raises one when a node's merged result does not match what was verified, after
the build completed. Answer it like any other:

- `ab answer <slug> <text>` or `builds.answer` `guidance` records the text.
- `ab answer <slug>` or `builds.answer` `retry` records a bare acknowledgement.

Either closes every open escalation with `escalation.answered`. The build stays
done: nothing resumes, restarts or reopens. Every other answer form
(`--revise-spec`, `--revise-spec-from-ticket`, `--dismiss`, `--accept-target`,
`--review-round-ceiling`) is refused with `inactive`, and so is a done build
with nothing open.

`ab build status` / `builds.get`, `ab watch` / `ab wait` attention, both
dashboards, `ab web` and `operator.attention` show the escalation while it is
open and drop it once acknowledged. On a dashboard the build reads red
`BLOCKED` with the note `done` and its question, and holds no slot. Completion
closes nothing, but accepting an abort closes every escalation open then, so an
aborted build appears here only for an escalation raised afterwards, such as a
cleanup failure. A discard is accepted only while the build is queued, when
nothing is open.

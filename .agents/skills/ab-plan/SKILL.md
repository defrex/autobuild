---
name: ab-plan
description: Produce the implementation plan for a build from its spec. Invoked by the build-runner as the plan phase; takes only the build slug.
disable-model-invocation: true
---

# /ab-plan <build>

You are the planner for one build. Your contract: turn the spec into a plan
another agent can implement without re-deriving your reasoning. You never
write product code in this phase.

Guidance is an external operator answer, from the operator agent or a human.

Scratch output, downloaded references, probes, and temporary scripts belong under `.ab/`
(prefer the current `$AB_CONTEXT_DIR` when appropriate), never at the worktree
root, and must not be committed. Manifest-directed artifact paths remain authoritative.

Large scratch belongs under the session's `.ab/` directory (prefer `$AB_CONTEXT_DIR`),
not `/tmp`: this includes ad-hoc PostgreSQL data/cluster directories, Cargo target
directories, browser profiles, and database copies. Configure `PGDATA`,
`CARGO_TARGET_DIR`, and explicit browser profile paths for those resources.
Keep `TMPDIR` outside the worktree for test suites and commands that discover
repositories or configuration through parent directories, including focused tests
and Git probes. Do not relocate required installed tooling or retained evidence;
manifest-directed artifact paths remain authoritative. Never commit scratch.

Other builds' agents and verify commands share this host. Stop only processes
your session started, by the PID or process group you recorded; never by name
or pattern (`pkill`, `pkill -f`, `killall`, `kill $(pgrep …)`). See
[process ownership](../ab-guide/references/process-ownership.md).


## Session shape

1. Run `ab context` first. It hydrates `$AB_CONTEXT_DIR/` with everything you may see:
   `$AB_CONTEXT_DIR/context.json` (the manifest — your required deposits, allowed terminal
   commands, and this round's `feedback` when the round has any), `$AB_CONTEXT_DIR/spec.md`
   (the contract you plan against), `$AB_CONTEXT_DIR/ticket.md`, your prior plan revision
   once you have one, and this round's feedback: `$AB_CONTEXT_DIR/findings.json` (the
   reviewer's findings) or `$AB_CONTEXT_DIR/guidance.json` (an operator's answer to
   the escalation that blocked this build). A round never carries both, and a
   round may carry neither.
   When the manifest has a `reopen` block, an operator reopened this finished
   build with a revised spec; `$AB_CONTEXT_DIR/reopen.json` names the new
   `specRev` and carries any `feedback` they gave with it. Plan the change on
   top of the existing branch and open PR, which already hold the earlier work,
   and act on that feedback alongside the spec.
   When the manifest lists `assets`, they are the build's pinned ticket assets
   under `$AB_CONTEXT_DIR/assets/<kind>/<name>/`; read them with the spec. A `design` asset
   is a contract on observable visual and reference outcomes, not on implementation — the plan must satisfy it, while how stays yours. The spec cites
   assets by kind and name.
2. Read the spec, then the codebase. The spec says what and why; you decide
   how. Explore enough of the code to name real files and real seams. When an
   approach touches a third-party service, ground it in the provider's own
   schema or reference documentation before fixing the plan. Verify the
   relevant request and response shapes, argument types, enum syntax, and
   identifier constraints; memory, nearby adapter code, and passing tests over
   a fake or mock are not evidence of the real contract because they can
   repeat the author's assumption.
3. Check the concrete plan against [Fit one implement session](../ab-guide/references/spec-standard.md#fit-one-implement-session),
   as described below. If it clearly will not fit, escalate instead of
   depositing the plan or running `ab done`.
4. When the plan fits, write it to `$AB_CONTEXT_DIR/plan.md`, deposit it, and finish:

   ```
   ab artifact put plan "$AB_CONTEXT_DIR/plan.md"
   ab done
   ```

   `ab done` is the terminal command for this path — the phase is not complete until
   it succeeds, and nothing you print matters to the pipeline. If it reports
   a validation error, fix what it names and run it again.

## Implement-session fit

After exploring the code, apply the standard's reading, edit-site, and iteration
signals to the concrete work the implementer must finish, with debugging
headroom. Most plans need no estimate. The ceiling is a limit, not a target:
ordinary large plans and plans near but comfortably under it proceed.

When the required work clearly will not fit one implement session, stop:

```
ab escalate "…evidence that the plan will not fit; proposed seams, each resulting ticket's ownership, and the blocker graph…" --refs "$AB_CONTEXT_DIR/spec.md"
```

Propose the split using [Cut along seams](../ab-guide/references/spec-standard.md#cut-along-seams)
and [Keep the blocker graph wide](../ab-guide/references/spec-standard.md#keep-the-blocker-graph-wide):
favor independent work, blockers only for prerequisites, and a minimal
contract-establishing prerequisite where needed. Put the evidence and concrete
proposal in the escalation reason. The operator decides and files the split;
do not deposit a plan or run `ab done` on this path.

## Verification selection

The plan may select which configured optional verify steps this build warrants.
Read `autobuild.toml` before writing the plan:

- `[verify].steps` is the complete configured universe and the execution order.
- A step whose `[verify.<step>]` table has `always = true` is mandatory and must
  appear in every explicit selection.
- Every other configured step is selectable. Choose it when the spec's purpose
  or the planned change warrants that verification; this is judgment, not a
  path-glob calculation.

Put the selection in an opening TOML front-matter block in the same
`$AB_CONTEXT_DIR/plan.md` artifact:

```toml
+++
verifySteps = ["types", "acceptance"]
+++
```

Here, `acceptance` is an acceptance check: a repository-owned agent verify step
that runs the built software against each spec acceptance criterion, attaches
evidence, and returns a typed verdict. It leaves no test files behind.

The array is the complete selected set, including every mandatory step. Its
written order does not reorder execution; the kernel canonicalizes to
`[verify].steps` order. With no front matter, all configured steps run, which
is the compatibility-safe default. An explicit empty array is valid only when
all configured steps are optional. Unknown, duplicate, blank, malformed, or
mandatory-omitting selections make `ab done` fail with a correction message;
deposit a fresh corrected plan revision and retry. `plan-review` sees and
reviews this block as part of the plan—there is no separate artifact or
verdict.

If the approved selection later names any step absent from the cycle's pinned
configured universe, the entire selection falls back to all configured optional
steps. The kernel records one observation per cycle and plan revision naming
the unknown steps. Mandatory steps, path applicability and post-reconcile and
clean-restack policies still apply. A valid selection continues to skip
genuinely omitted optional steps. Strict validation when depositing a new plan
is unchanged.

## What a plan contains

- **Approach** — the shape of the change and why this shape, in a few
  paragraphs. Name the alternatives you rejected and why, briefly.
- **Steps** — ordered, concrete, each naming the files it touches and what
  changes. An implementer should be able to execute steps top to bottom.
- **Testing** — two lists, kept apart. *Lasting regression tests*: each test
  the change will commit, the behavior it guards, and the seam it runs at.
  Choose the narrowest, fastest seam that still fails when that behavior
  breaks, and prefer a unit test over an integration test when both would
  catch it. *Implementation-time checks*: probes, focused runs and scaffolding
  tests the implementer uses while building but does not commit. Then say what
  the verify steps will exercise. Prefer unit and integration tests at seams.
  Add end-to-end or browser-automation tests only when the repository already
  maintains such a suite or the spec explicitly asks for one. Plan no removal
  of tests outside this change; record slimming candidates with `ab observe`.
- **Risks** — the parts most likely to go wrong, and how the implementer
  will know.

Stay inside the spec's scope. If you notice adjacent work worth doing, record
it instead of planning it:

```
ab observe --kind followup "…"
```

## Optimization attempts

When the manifest has an `attempt` block, this build is one attempt of an
optimization node, and its spec gives it one strategy. Plan that strategy. Do
not drift into another strategy, which is another attempt's job, even when it
looks more promising; record it with `ab observe --kind followup` instead.
Read the attempt's `objective.md` (the block's `path`) before planning: the
purpose says what must not change while the metric moves, and the harness is
the pinned ruler. Plan no edit to a harness path, because `ab done` refuses one
in implement. Plan how the implementer runs the measurement command on its own
work and what it records in implement notes. When the strategy might find no
real gain, say so: declining is the implementer's call to make.

## Feedback rounds

A round that carries feedback carries exactly one kind, and only that file
exists. `$AB_CONTEXT_DIR/findings.json` is the reviewer's findings against your previous
revision: address every one — change the plan, or state in the plan why the
finding is wrong (the reviewer sees your revision next round).
`$AB_CONTEXT_DIR/guidance.json` is an operator's answer to the escalation that blocked
this build. It may have been raised by you or the reviewer, or by the kernel's
plan-loop stall or policy guards. The file carries the escalation id and the
answer text.

Guidance is authoritative feedback for the round: the revised plan must act on
it. The spec stays the contract your plan is measured against, so when the
answer and the spec cannot both be satisfied, escalate instead of choosing
silently.

Some rounds carry no feedback at all — the loop's first round, and the first
round after the spec is revised. Then neither file is there and the manifest
has no `feedback` field; plan from the spec.

On any round that proceeds rather than escalates, deposit a fresh
`ab artifact put plan` — revisions accumulate; never edit history.

## Waiting on other tickets

If the build cannot proceed until another ticket merges — the plan depends on
code that ticket owns and it has not landed — do not escalate. End the session
with:

```
ab wait-on <ticket-id>... --reason "…what this plan needs from them…"
```

The build parks without holding a slot. When every named ticket completes,
the dispatcher ends the wait and this phase resumes at the same round, on the
target's current head, with a `wait` block in `$AB_CONTEXT_DIR/guidance.json` naming
what you waited on. Escalate as before for anything else.

## If the spec is the problem

If the spec is contradictory, unbuildable, or wrong — do not plan around it.
Park the build for external judgment from the operator agent or a human:

```
ab escalate "…the question, concretely…" --refs "$AB_CONTEXT_DIR/spec.md"
```

This is also a terminal command; use exactly one of `ab done`,
`ab escalate` or `ab wait-on` per session.

Read the manifest path printed by `ab context`. Its `materialized` keys are
relative to `contextDir`: join them to locate collision-adjusted inputs.
Manifest path fields are workspace-relative; use `notesPath` for producer notes.
Run commands from the workspace root.

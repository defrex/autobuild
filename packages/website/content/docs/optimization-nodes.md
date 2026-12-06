---
title: "Optimization nodes"
group: "concepts"
description: "Let a node propose, measure and land its own attempts toward a metric or a judge panel, within a budget you approve once."
label: "Optimization"
order: 4.5
---

# Optimization nodes

An optimization node is a node whose spec declares an objective: a metric, a
direction or a judge panel, a target, a budget and a purpose. Instead of
collecting children a human filed, it proposes its own attempts, measures each
one against its current head with a ruler the attempts cannot edit, lands only
the ones that improve it, and moves the rest to the rejected role. It stops on
a threshold, a plateau, its budget or your word, and then lands like any other
node, once you approve it.

This page covers when to use one, how a run goes from start to finish, how to
write the objective, and then the full contract: how the marker is found, what
refuses an objective, how a node and its attempts are measured, how the
objective is revised, which facts the log records, what is derived from them,
how the node proposes its own attempts, and how it stops and completes. The
objective is the only marker. The ticket's `kind` stays `node`, and no label,
ticket state or source setting marks it. Because the marker makes a node file
and dispatch its own work, the rules below leave no room for a false positive
and no silent fallback in either direction.

## When to use one

Use an optimization node when:

- the goal is to improve a number, or a judgment two variants can be compared
  on, rather than to ship a known change;
- you don't know which strategy will work, and many independent tries are
  cheaper than deciding up front;
- a harness that attempts cannot edit can measure the code being improved.

Don't use one when the change is already known (file a work ticket or a plain
node), when two identical runs disagree by more than the gain you care about
(see the noise check under [opening](#opening)), when success needs
product judgment no rubric captures, or when your ticket source has no
rejected role.

## A run, end to end

1. You groom the node ticket with an objective block; see
   [grooming an optimization node](#grooming-an-optimization-node).
2. The dispatcher [opens](#opening) the node and pins the harness at its
   opening commit.
3. The node measures its opening head against itself for a starting value and
   runs the [noise check](#opening).
4. The [proposer](#proposer-phase) reads the objective and the ledger of
   earlier attempts and proposes strategies; the dispatcher files each as a
   ready attempt ticket that targets the node.
5. Each [attempt](#attempts) builds like any work ticket: plan, review,
   implement, review, verify.
6. The [landing gate](#landing-and-settlement) measures each attempt against
   the current node head, ratchet-style. An attempt lands only when it
   improves the head; a sibling that lands first makes the others measure
   again.
7. Attempts that don't improve the head, or that their implementer declines,
   close unmerged and their tickets move to the rejected role.
8. The node [stops](#stopping-and-completion) on its threshold, a plateau,
   its budget, an empty proposal or your `ab objective <node> --stop`.
9. Once nothing is in flight, the node completes and verifies.
10. You [land it](#landing-the-node) with `ab merge <node>`.

## The marker

A node becomes an optimization node only when its spec carries exactly one
fenced block whose info string is exactly `autobuild-objective`.

The scan follows CommonMark fences:

- A fence opens on a line indented at most three spaces with three or more
  backticks or tildes, and closes on a line of the same character, at least as
  long, carrying no info string.
- Only a fence whose trimmed info string equals `autobuild-objective`,
  case-sensitively, counts.
- A backtick line whose info string contains a backtick is inline code, not a
  fence.

None of these count:

- a fence nested inside another open fence, so a Markdown example that shows
  the block (as below) never marks the spec that contains it;
- a fence line that begins with a blockquote or list marker, or is indented
  four or more spaces;
- a fence inside an HTML block, such as an HTML comment, so a commented-out
  example never counts;
- a heading named "Objective";
- a `toml` block, or a fence with any other info string, such as
  `Autobuild-Objective` or `autobuild-objective toml`;
- prose describing an objective, and inline code.

A node spec with no block is a plain node. A work ticket that carries the
block is refused at dispatch; see [Refusals](#refusals).

## The objective

The block's content is TOML. This command objective is valid as written:

````markdown
```autobuild-objective
purpose = """
p95 latency of the catalog search query, because users wait on it at every
keystroke. Results, their order and the query's semantics must not change.
"""

[metric]
kind = "command"                 # or "panel"
command = "bun bench/search.ts"  # prints one JSON object: {"value": <number>}
direction = "minimize"
samples = 7                      # paired runs per side
harness = ["bench/search/**", "bench/fixtures/catalog.sql"]

[target]
threshold = 40                   # milliseconds; optional
epsilon = { relative = 0.03 }    # or { absolute = 2 }

[budget]                         # at least one limit is required
maxAttempts = 60
maxHours = 24

[stop]
plateau = { attempts = 12 }      # optional
mode = "abort"                   # or "drain"; default "abort"

[proposer]
concurrency = 4                  # attempts in flight
```
````

A panel replaces the metric for work without a mechanical measure. Judges
compare two variants and state a preference, so a panel always maximizes a win
rate:

```toml
[metric]
kind = "panel"
judges = 5
rubric = "evals/prose-rubric.md"   # a harness path
harness = ["evals/**"]
```

### Schema

Every table is strict: an unknown key is refused and named, for example
`unknown field metric.cmd`. The stored objective is the normalized form, with
defaults applied.

| Field | Required | Constraint | Default |
|---|---|---|---|
| `purpose` | yes | Nonblank string. | — |
| `metric.kind` | yes | `"command"` or `"panel"`. | — |
| `metric.command` | command | Nonblank string. Refused for a panel. | — |
| `metric.direction` | command | `"minimize"` or `"maximize"`. Refused for a panel. | — |
| `metric.samples` | command | Integer from 1 to 100. Refused for a panel. | — |
| `metric.judges` | panel | Integer from 1 to 20. Refused for a command. | — |
| `metric.rubric` | panel | A literal repository-relative path, no `*` or `?`, matched by `metric.harness`. Refused for a command. | — |
| `metric.harness` | yes | Nonempty array of path selectors (below). | — |
| `target.epsilon` | yes | Exactly one of `{ absolute = n }` with n > 0, or `{ relative = n }` with 0 < n < 1. A panel accepts only an absolute value below 0.5. | — |
| `target.threshold` | no | A number. A panel threshold is a win rate in (0.5, 1]. | none |
| `budget.maxAttempts` | at least one | Integer ≥ 1. | none |
| `budget.maxHours` | at least one | Number > 0. | none |
| `stop.plateau.attempts` | no | Integer ≥ 1. | none |
| `stop.mode` | no | `"abort"` or `"drain"`. | `"abort"` |
| `proposer.concurrency` | no | Integer ≥ 1. | `1` |

Harness entries are path selectors, the grammar `[[merge]]` and verify `paths`
already use: positive, repository-relative, case-sensitive Git-style globs made
of literal characters, `*`, `?` and whole-segment `**`. Absolute paths,
backslashes, negation, empty or `.`/`..` segments, character classes, braces
and extglobs are refused, naming the entry, for example
`metric.harness[1]: path selectors must be repository-relative`.

## Refusals

Each refusal names its reason:

| Condition | Reason |
|---|---|
| Two or more blocks | `exactly one autobuild-objective block (found N)` |
| A block never closed | `a valid autobuild-objective block: the fence is never closed` |
| A TOML syntax error | `a valid autobuild-objective block: TOML syntax error at line L: …` |
| A schema failure | `a valid autobuild-objective block: <field>: <message>`, for example `metric.rubric: must be inside metric.harness` |
| No budget limit | `a budget limit in the autobuild-objective block: set budget.maxAttempts or budget.maxHours` |
| No rejected role in the ticket source | `a rejected role for optimization attempts: set [tickets].rejectedState` |
| A work ticket carrying the block | `no autobuild-objective block in a work ticket: the block marks an optimization node (file it with --kind node)` |

The dispatcher checks the ticket body when it prepares a claimed ticket, before
any spec authoring. A refusal bounces the ticket back to triage with a comment
naming every reason and creates no build. A refused node never opens as a plain
node instead. Fix the block, or file the ticket with `--kind node`, and move it
to ready again.

## Grooming an optimization node

The node ticket is still a spec-standard charter, with what and why,
acceptance criteria, out of scope and evidence. The block adds what to
improve and when to stop.

### Writing the purpose

Write the purpose for an agent that will try to game the number. Say why
the metric matters, what it stands in for, and what must not change while it
moves: behavior, output, semantics, interfaces. "p95 latency of catalog search,
because users wait on it at every keystroke; results and their order must not
change" is a purpose. "Make search faster" is not.

### Choosing the harness

Choose the harness as everything that decides the number. Include the
measurement command's script, its fixtures and datasets, and a panel's rubric.
The harness is the ruler, pinned at the node's opening commit (`harnessPin`),
not the code under improvement, so leave that code out. Keep selectors narrow:
a harness that covers the code being optimized pins the very code attempts are
meant to change.

### Measuring where builds run

Measure the evidence, the threshold and ε in the environment builds run in.

- With a remote workspace such as a sandbox, get the benchmark run there.
- If you can't, say so in the evidence. Leave the threshold out, and set it
  with `ab objective <node> --threshold n` once the node reports its starting
  value.
- Why: absolute timings from a workstation don't transfer to a sandbox. The
  node's opening measurement and noise check run in the build environment, so
  a threshold or ε from elsewhere may be unreachable or below the noise.

### Choosing ε and the noise check

Choose ε above the noise. ε is the smallest gain worth landing. Run the
command several times on the same tree first, in the environment builds run
in. If the median moves by more than
your ε between identical runs, raise ε or `samples`. The node checks this when
it opens: its starting measurement raises `optimization.noise-exceeded` when ε
is below the measured spread. A panel node judges its opening head against
itself the same way; raise ε or `judges` if that panel strays from 0.5 by more
than ε. A relative ε suits
metrics whose scale may change; an absolute ε suits metrics with a natural
unit. A panel's ε is a win-rate margin above 0.5, such as 0.1.

When the check fires, `ab watch` reports the node's
`optimization.noise-exceeded` as attention, naming ε and the spread. The node
still opens and runs. Raise ε in place with `ab objective <node> --epsilon …`
(see [revisions](#revisions)), or raise `samples` or `judges` with a spec
revision, before the gate starts accepting noise.

### Writing a panel rubric

Write a panel's rubric for comparing two variants. Judges see two
variants side by side and say which is better, so write criteria a reader can
apply to a pair: "which explains the setup steps in fewer, clearer sentences"
compares; "scores 1–10 on clarity" does not. Name what must not be traded away,
and say that text written for the judges rather than for the reader counts
against a variant. Keep the rubric and any fixtures the judges read inside the
harness, so the pin fixes them. Choose `judges` for cost against noise: each
judge costs one agent session per comparison when its primary target succeeds,
and more judges narrow the win rate's spread. A judge that falls back to
provider alternates, or is retried after a failure, runs one more session for
each alternate or retry. Five suits most prose; use more when a single preference
should not decide an ε of 0.1. See [judge panels](#judge-panels).

### Choosing a budget

Choose a budget you would sign off on unattended. It is the limit a human
approves once for the whole run. `maxAttempts` bounds cost; `maxHours` bounds
[active hours](#active-hours): time the node's attempts, proposer or
measurements actually run, not wall-clock time since opening. Time an attempt
spends queued for a slot, parked on an escalation or paused is not charged. Set a plateau when a run of failed strategies should end the search
early. Set a threshold only when there is a value at which you would stop
looking. Use `concurrency` above 1 only when attempts are independent enough to
run side by side.

### Configure the rejected role

Configure the rejected role first. The ticket source must name
`[tickets].rejectedState`, or the node is refused. Every attempt that does not
land ends there.

## Opening

Opening an optimization node records `optimization.objective-accepted` with the
objective, revision 1, a `harnessPin` equal to the node's opening commit, and
the spec revision it was parsed from. It is recorded before `node.opened`, so an
opened optimization node always has an accepted objective.

Every optimization node then measures its opening head against itself and
records `optimization.baseline-measured` with the starting value and the noise
spread. A command node uses the objective's pairing and sample count (see
[Measurement](#measurement)). A panel node runs one
[judge panel](#judge-panels) of its harness pin against itself: its starting
value is 0.5, and its spread is the distance of that self-comparison win rate
from 0.5. The dispatcher admits that run as it admits a node verification: the
node holds a runner slot from admission until the starting value is recorded,
through any relaunch of its runner. The workspace for the run is provisioned
after admission and released separately; it never holds the slot.

**Noise check.** When ε, in metric units, is smaller than the measured spread,
the gate would accept noise. A panel's ε is a win-rate margin, compared with
the self-comparison's distance from 0.5. The node records
`optimization.noise-exceeded` naming both numbers, which `ab watch` reports as
attention. The node still opens: raise `target.epsilon` with `ab objective`,
or raise `metric.samples` (a command) or `metric.judges` (a panel) with a spec
revision. A relative ε over a starting value of 0 is 0, so any spread exceeds
it.

## Revisions

Two paths change the objective of an open optimization node.

**Quick revision.** `ab objective <node>` shows the effective objective and
progress. Flags revise the knobs that only change when to stop, how much to
spend or how large a gain must be:

```sh
ab objective <node> [--threshold n] [--epsilon n|n%] [--max-attempts n] \
  [--max-hours n] [--plateau n] [--stop-mode abort|drain] [--concurrency n] \
  [--json] [--store <ref>]
ab objective <node> --stop [--drain | --abort] [--json] [--store <ref>]
```

`--epsilon 2` is absolute; `--epsilon 3%` is relative 0.03. A revision records
`optimization.objective-revised` with the changes and the next revision, then
shows the result. The operator tool `optimization.revise` does the same; see the
[operator API](operator-api.md#optimization-objective-revision). Both refuse a
build that is not a node, a node with no accepted objective and a terminal node,
and the revised objective must still validate. Running attempts are unaffected
and nothing is replanned: the dispatcher checks the revised threshold, budget
and plateau on its next tick, so lowering the threshold to the current value or
the budget to what was already spent stops the node then. A stop is final; a
revision after it is recorded but never resumes proposing. `--stop` is
described under [stopping and completion](#stopping-and-completion).

**Spec revision.** `ab answer <node> --revise-spec <file>` or
`--revise-spec-from-ticket` changes anything else: the metric, the harness or
the purpose. The replacement may change the objective, but it must keep exactly
one valid block:

- removing the block from an optimization node is refused; close the node and
  open a new one instead;
- adding a block to a plain node or a work build is refused;
- an invalid replacement block is refused, naming the field.

A refused revision records nothing. After an accepted one, the dispatcher
records `optimization.objective-accepted` again with the next revision. When the
metric changed, or the purpose of a panel (judges read it), it pins the harness
again at the current node head and starts a new ruler: earlier measurements stay
in history but are never compared with new ones, and the node measures the new
pin against itself for a new starting value and noise check; a panel node runs
a new self-comparison panel. Otherwise the pin is unchanged.

A quick revision is never written back to the ticket. `ab ticket show` prints
the effective objective of an open optimization node and marks each field that
differs from the ticket's block `(revised)`, so a stale ticket is visible. The
open build, not the ticket body, decides this: when an edit removes the block or
leaves it invalid, every field is marked.
`ab ticket tree` labels the ticket `[node, optimization]`, and status labels the
build `optimization node`.

## Measurement

A measurement compares two heads in one execution, so both sides run on the
same hardware. A stored number from another machine is never a baseline.

**Pairing.** The measurer makes two detached worktrees, one at the candidate
and one at the baseline. A round runs the metric command once in each, and
the rounds alternate which side runs first, so a warming cache or a
throttling CPU cancels out. There are `samples` rounds. When `[commands].setup`
is configured, it runs once in each worktree first, because a fresh worktree
has no installed dependencies.

**Harness pinning.** Before any run, every path matched by `metric.harness` is
overwritten in both worktrees with its contents at `harnessPin`, and a harness
file the pin lacks is deleted. A candidate that edits the benchmark, or a
harness change arriving through a node restack, never moves the ruler.
Attempts can read and run the harness; they cannot change what counts.

**Output contract.** Each run must exit 0 and print exactly one JSON object
whose `value` is a finite number, such as `{"value": 41.7}`. Each run, and each
setup run, has a 30-minute timeout.

**Decision.** The value of a side is the median of its samples. The delta is
positive for an improvement: `baseline − candidate` when minimizing,
`candidate − baseline` when maximizing. ε in metric units is the absolute ε,
or the relative ε times the baseline median's magnitude. A delta of at least ε
is `improved`; anything less is `no-improvement`. A starting measurement's
value is the median of all samples, and its spread is the distance between the
two sides' medians. A panel decides by win rate instead, with ties counted as
half: a win rate of at least 0.5 + ε is `improved`, so 3 of 5 judges meets an
ε of 0.1, and anything less is `no-improvement`. Its delta is
`winRate − 0.5`.

**Spread beside every delta.** A command's `attempt.measured` carries the
node's starting spread as `spread`, and `ab watch` prints it next to the
delta, such as `delta 6 (noise ±0.4)`. The raw per-sample values, or a
panel's judgments, are deposited as a `measurement-samples` artifact
referenced by `report`.

**Attempts.** An `attempt.measurement-requested` names the candidate, the
baseline, the harness pin, the objective revision and the node's metric. A
panel request also carries the objective's purpose, which its judges read. A
parked attempt with such a request takes a runner slot as a re-verify does,
and its runner samples in the attempt's own workspace and records
`attempt.sampled`. For a panel, the runner runs one [judge
panel](#judge-panels) of the attempt's head against the node head and records
the win rate, with the judge count as `samples`. The runner reads only its own
build, so the dispatcher decides: it reads the node once, checks that the
request's revision and harness pin are still the node's ruler, and records
`attempt.measured` using the node's current ε and, for a command, its starting
spread. A panel decision needs no starting value. A quick ε revision made while
the samples ran therefore applies. A request whose ruler or pin was replaced
while it was sampled records no decision; the attempt needs a fresh request.
A request whose baseline is no longer the node head the attempt last observed
is skipped before sampling: it takes no slot, and the landing gate requests a
current pair once the attempt has restacked. The recorded decision and the
landing gate use the same effective ε, so they always agree.

**Failures.** None of these record a value or a decision:

- the command exits nonzero, times out, or prints anything other than one
  JSON object with a numeric `value`;
- a worktree or setup command fails;
- a judge panel fails: a judge failed twice, or the variants could not be
  prepared;
- a request names no metric, a panel request names no purpose, or its ruler
  is no longer the node's.

Instead, the build escalates with target `measurement` and policy cause
`measurement-failed`. The question names the cause, the failing sample and
the output tail. Answering a runner failure measures again; for a panel the
answer starts a fresh panel, while a crash resumes the same one and keeps its
judgments. Abort still aborts. A refusal of samples taken under a replaced ruler stays refused after
the answer, because sampling the same request again cannot succeed.

## Judge panels

A panel objective is measured by agent judges instead of a command. A panel
run compares two heads, a candidate and a baseline, under one harness pin, and
returns the candidate's win rate. A panel node runs one for its starting
measurement (its pin against itself; see [Opening](#opening)) and one for its
progress after each accepted attempt. Attempt acceptance runs a panel against the current node head and records
its decision in `attempt.measured.winRate` (see [Measurement](#measurement)
and [Landing and settlement](#landing-and-settlement)).

**Progress.** After each accepted attempt the node runs one panel: the head the
attempt landed as (the candidate) against the starting head (the baseline). It
records the win rate as `optimization.progress-measured`, which becomes the
node's current value; a panel threshold is that win rate. Every accepted head
gets its own panel, in landing order. While a progress panel is owed, the
node's next child waits to land (landing verdict `wait-progress`), so the node
head never moves past an unmeasured head. Progress is measured while a node
drains after a stop, too.

**Node panel failures.** A failed starting or progress panel records no value.
The node escalates with target `measurement` and policy cause
`measurement-failed`, naming the judge and its last outcome. A restart before
the answer resumes the same run. Answering it runs a new panel with fresh
judges.

**The run.** `panel.started` records the run's inputs: the candidate, the
baseline, the harness pin, the purpose, the rubric path, the harness and the
judge count. Every judge then runs in its own session, all of them at once,
under the `judge` role. Judges are build sessions, so the build's profile
applies to them.

**Blind, pinned variants.** Each judge gets a fresh root in the system
temporary directory, outside any repository. The root holds the two variants
as plain trees labeled `A/` and `B/`, a brief, and the `ab-judge` skill. Each
judge's order is drawn at random. Both trees carry the exact committed bytes
at every path, with no line-ending, filter or keyword conversion. Every harness
path, the rubric included, carries the harness pin's bytes, and a harness file
the pin lacks is absent. The skill is copied from the harness pin's
`.agents/skills/ab-judge/SKILL.md`, so a candidate cannot rewrite its own
judges' instructions. The variants are checked out from private Git material
outside the roots, and that material is deleted before any judge starts.

**Protected locations.** The workspace, its checkout, its Git common directory,
the main checkout that owns that directory, and a local store are protected
locations. Before writing anything, the runner refuses a temporary directory
at or under one of them. It checks each judge root again after preparing it.
Git discovery from the scratch location runs across filesystem boundaries, and
only a clean "not a git repository" counts as outside. Any other result, such
as a dubious-ownership error, fails the run. A failed check names the cause,
not the path. Point `TMPDIR` outside any repository.

**What a judge can learn.** Nothing Autobuild gives a judge reveals which
variant is the candidate or where it came from. That covers its context, its
environment, its labels, the location and names of its variant trees, its
store credential, any Git metadata reachable from its working directory, its
`ab` command and that command's process arguments. Nothing under the judge's
root links back to the repository it was prepared from, and no value Autobuild
supplies names a protected location.

- The judge's inherited environment is scrubbed: every value that names a
  protected location is dropped, such as `INIT_CWD` or `npm_package_json`, and
  so is every `PATH` entry under one. A path counts whether it names the real
  location or reaches it through a symlinked checkout, ancestor or file, and
  whether it stands alone, follows a prefix such as `-I`, or sits on one line
  of a multiline value; a path that cannot be resolved is dropped as well. This can also drop a provider variable
  whose value points inside the repository. Keep runtime credentials and tools
  outside it.
- The judge's `ab` is a self-contained, judge-only launcher written beside the
  roots in the temporary directory. It is not a path into the Autobuild
  installation. It runs `ab judge context` and `ab judge prefer` and refuses
  every other command. Its content names no protected location and no
  installation path, and it runs as `bun <launcher> judge …`.
- If the `bun` interpreter or the judge runtime's executable resolves only at
  or under a protected location, for example only in the repository's
  `node_modules/.bin`, the run fails before any judge starts. Install both
  outside the repository. A runtime that would load Autobuild files from a
  protected location by path fails the judge's start the same way: the `pi`
  runtime does this with its bridge extension when Autobuild is installed
  inside the repository.

The guarantee covers what Autobuild supplies. A judge process that
deliberately searches the filesystem outside its root, for example through
`/proc`, the home directory or a scan for repositories, crosses the shared
trust boundary of unconfined local agent sessions. Autobuild does not claim a
general sandbox.

**The order is recorded where judges cannot read it.** The kernel records each
judge's order in `panel.judge-started` before the session starts. No judge
channel reads the log. The judge's environment carries `AB_JUDGE`
(`<build>:<panel>:<judge>`), `AB_SESSION` and `AB_CONTEXT_DIR`. Only with a
remote store does it also carry `AB_STORE` and a `build-judge` credential in
`AB_TOKEN`. It carries no `AB_BUILD`, no `AB_PHASE`, no inherited `AB_*` or
`GIT_*` value and no `PWD`. A judge never learns a local store's path. The
remote credential is write-only: it can append exactly one `panel.preferred`
for its own panel, judge and session while the session is open, and every read
is refused. Any read command run with `AB_JUDGE` set fails.

**The terminal.** A judge runs `ab judge context`, which writes `purpose.md`,
`rubric.md` and `context.json` from its brief and reads no store. It compares
`A/` and `B/` and ends with exactly one
`ab judge prefer <A|B|tie> --reason "<paragraph>"`. The reason must not be
blank, and a second call is refused. With a remote store, the preference is
appended over the write-only credential. The server checks the session and
appends in one conditional step, so two concurrent calls from one session
record at most one preference, and the other is refused. With a local store,
`ab judge prefer` saves the preference once to `preference.json` in the
judge's context directory, and a second or concurrent call is refused. The
runner commits that file as the judge's `panel.preferred` when the turn ends,
with the same atomic check. After the turn, the kernel records `panel.judged`
with the judge's index, its order, the preference and the reason.

**Win rate.** A judge who prefers the candidate scores 1, a tie scores 0.5 and
a preference for the baseline scores 0. The win rate is the mean over the
recorded judgments, so ties count as half.

**Resumption.** A run resumed after a crash or restart keeps every recorded
judgment. A dangling session is closed as `reclaimed`. A preference a local
judge saved before the crash is committed first, while its session is still
open. A dangling session's stream, if it has one, is closed after that
commit and before the `reclaimed` end. A judge whose preference was recorded is completed from that preference
and its recorded order without a new session. Only judges with no recorded preference run
again, each with a freshly drawn order.

**Failures.** A judge's turn that ends without a preference (`no-terminal`),
fails (`failed`) or exceeds the session budget (`expired`) counts as a
failure. A failure that a provider alternate replaced does not count; only the
last session of a judge's chain does. An alternate whose executable is
refused is not started, and the failure it would have replaced counts. After two counted failures for one judge, the run fails and names the
judge and its last outcome. A shutdown records `interrupted`, which does not
count. A run that cannot prepare its variants fails with the Git output tail.
A variant holding a committed symlink that resolves outside its judge root
fails the run before any judge starts, naming the link. A temporary directory
in a protected location, an interpreter or runtime executable found only
inside one, and a launcher that would name one also fail the run before any
judge starts. A local judge's saved preference that is malformed, or names
another judge or session, ends that judge as `no-terminal` with the reason.
Every judge root and the launcher directory are removed when the run ends.

**Provider alternates.** A judge launch follows the `judge` role's provider
alternates under the same eligibility rules as a build phase: an availability
or exhaustion failure, or a thrown start, moves to the next target; a
credentials or configuration failure, a failed credential delegation, an
expired budget and a shutdown do not. Each target is its own judge session in
the same root and with the same order, with its own `panel.judge-started`
(whose `substitution` names the failed session), credential, stream and
transcript. Before an alternate launches, its executable is checked against
the judge's filtered `PATH` and protected locations, like the primary's; a
refused alternate is not started, ends the chain, and its reason is appended
to the failed session's error. An alternate starts only after the failed
session's saved preference is settled and its `panel.judge-ended` is recorded,
and never after any preference, saved outbox or unreadable outbox for that
judge.

**Watching a judge.** A judge session streams like any other build session
when its runtime can stream: the stream's session identity carries the `judge`
role, the runtime and the phase `judge:<panel>:<judge>`, and never the order,
a side or the root. Its id is recorded on `panel.judge-started`, and it closes
before `panel.judge-ended`, `completed` when the session preferred and
`aborted` otherwise. The dashboard's session rows show each judge session,
including replaced ones, attributed to the panel and judge, without the
blinded order.

## Events

| Event | Log | Facts |
|---|---|---|
| `optimization.objective-accepted` | node | objective, revision, harnessPin, specRev |
| `optimization.objective-revised` | node | changes, revision (human) |
| `optimization.baseline-measured` | node | revision, head, harnessPin, samples, median, spread, report |
| `optimization.noise-exceeded` | node | revision, head, harnessPin, median, spread, epsilon, effective ε (advisory) |
| `optimization.proposal-requested` | node | id, node head, room, budget used (attempts, active hours) (dispatcher) |
| `optimization.attempts-proposed` | node | request, proposals (id, ticket, title, strategy), reason when empty; recorded after every ticket exists (dispatcher) |
| `attempt.measurement-requested` | attempt | id, node, candidate, baseline, harnessPin, revision, metric, purpose (panel) |
| `attempt.sampled` | attempt | request, candidate, baseline, harnessPin, revision, samples (judges for a panel), medians or win rate, report |
| `attempt.measured` | attempt | request, candidate, baseline, harnessPin, revision, samples, medians or win rate, delta, decision, spread, report |
| `optimization.proposal-deferred` | node | reason: `paused`, `blocked`, `command`, `restack`, `integration`, `landing` or `compatibility` (dispatcher) |
| `optimization.proposal-withdrawn` | node | request, reason: `stopped`, `budget` or `concurrency` (dispatcher) |
| `propose.started` | node | round, request (kernel) |
| `propose.completed` | node | round, request, proposal ids, `attempts` artifact (proposer) |
| `optimization.progress-measured` | node | revision, head, starting head, win rate, judges |
| `implement.declined` | attempt | round, reason, artifact? (agent) |
| `attempt.settled` | node | attempt (proposal, ticket, build, branch?), outcome, measurement (revision, baseline, candidate, delta), policy?, mergedSha?, note, head (accepted only) |
| `attempt.merged-unmeasured` | node | proposal, ticket, build, merged head (sha?), reason, measuredCandidate? |
| `optimization.stopped` | node | cause, mode |
| `optimization.activity-recorded` | node | attempt execution facts (build, n, instance, started or ended, at), accounted counts, released builds?, watermark, starts?, settles? (dispatcher) |
| `execution.accounted` | attempt | count: execution facts the node has accounted (dispatcher, advisory) |
| `attempt.ticket-rejected` | node | proposal, ticket, rejected state the ticket moved to |
| `attempt.branch-deleted` | node | proposal, build, branch |
| `attempt.branch-cleanup-failed` | node | proposal, build?, branch, error |
| `panel.started` | panel host | panel, candidate, baseline, harnessPin, purpose, rubric, harness, judges |
| `panel.judge-started` | panel host | panel, judge, session, order, runner, model?, account?, stream?, substitution? |
| `panel.preferred` | panel host | panel, judge, session, preference, reason (agent) |
| `panel.judged` | panel host | panel, judge, session, order, preference, reason |
| `panel.judge-ended` | panel host | panel, judge, session, outcome, error?, transcript? |

`decision` is `improved`, `no-improvement`, `non-regressing` or `regressed`.
`outcome` is `accepted`, `no-improvement`, `declined`, `stopped`, `aborted` or
`merged-unmeasured`. `accepted` and `no-improvement` carry their measurement.
`merged-unmeasured` carries a `policy` and never a measurement. Only `declined`
and `no-improvement` carry a `branch` to clean up. A `reason` is `absent`,
`stale-head`, `unrelated` or `unresolvable`; only `unresolvable` lacks the
merged head. `cause` is
`threshold`, `plateau`, `budget`, `exhausted` or `operator`. `report`,
`spread`, a request's `metric` and a settlement's `head` are optional: older
facts lack them. `head` is the node head an `accepted` attempt landed as, which
a panel node's progress panel measures.
`attempt.sampled` records samples, never a decision; `attempt.measured` is the
decision.
The panel facts live on the log of the build that runs the panel. `order` is
`candidate-first` or `baseline-first`, `preference` is `A`, `B` or `tie`, and
a judge's `outcome` is `completed`, `no-terminal`, `failed`, `expired`,
`interrupted` or `reclaimed`. `panel.preferred` never carries the order.
The dispatcher records `exhausted` after two consecutive empty proposals.

A positive delta is an improvement in the objective's direction:
`baseline − candidate` when minimizing, `candidate − baseline` when maximizing,
and `winRate − 0.5` for a panel. `revision` counts every acceptance and quick
revision, starting at 1; measurement facts carry the revision they ran under.

## Progress

Progress is derived from the node's log, never recorded:

- **Starting value and noise spread** from the baseline measurement under the
  current ruler. A panel's starting value is 0.5, and its spread comes from
  the self-comparison panel.
- **Current value**: for a command, the candidate value of the latest accepted
  attempt, else the starting value; for a panel, the latest
  `optimization.progress-measured` win rate against the starting head, else
  0.5. **Best value** in the objective's direction.
- **Attempts**: filed, accepted, rejected (no-improvement, declined, stopped or
  aborted), merged unmeasured (released by an operator) and running. Two kinds
  of attempt still occupy a concurrency slot: settled attempts whose ticket has
  not yet moved to the rejected role or whose branch is not yet deleted, and
  running attempts that merged without a landing measurement. A tracker or
  forge that refuses its step therefore stalls new proposals instead of piling
  them up. `ab objective` lists each unmeasured merge (`unmeasured merge: …;
  holds a concurrency slot until settled`) and each pending branch cleanup
  (`branch cleanup pending: <branch> (<build>)[: <error>]`). `ab build status
  <node>` prints the same lines, and the objective row adds `N merged
  unmeasured (slot held)` while any remain.
- **Plateau counter**: consecutive `no-improvement` or `declined` settlements
  since the last `accepted`; `stopped` and `aborted` leave it unchanged.
- **Budget used**: [active hours](#active-hours), against `maxHours`, and
  attempts filed, against `maxAttempts`.
- **Stop eligibility** by threshold, plateau and budget, and whether the node
  has stopped. Once stopped, `ab objective` also shows what still blocks
  completion, or `ready for node verification`.

The attempt ledger holds one entry per settled attempt: strategy, outcome,
measured delta and closing note. A **near miss** is a `no-improvement`
settlement that improved by less than ε (0 < delta < ε, with a relative ε
scaled by the baseline's magnitude).

## Where progress appears

Every surface shows the same objective row, read from the node's digest alone:

- The terminal dashboard prints it under the node's progress bar and as the
  `Objective` field of the detail view.
- `ab status` prints it on a continuation line under the node's row, and
  `ab build status <node>` prints it under `optimization node: objective
  revision N`.
- `--json` summaries, the `builds.list` and `builds.get` operator tools, and
  `ab watch --json` records (`state.objective`) carry it as `objective`;
  `builds.get` also carries the dashboard's `objectiveRow`. `ab watch` appends
  it to the line of every optimization event.

```text
objective 50 → 44 (minimize) · threshold 35 · noise ±1.5
attempts 1 accepted · 3 rejected · 0 running
budget 4/60 attempts · 3.1/24 active hours
stopped plateau (drain)
```

A panel shows `win rate 50% → 70%` instead. Only configured budgets appear,
`no threshold` and `objective not measured` stand in for absent values, and
the `stopped` segment appears once the node stops. Budget hours are active
hours and stop growing at the stop; `(settling)` follows them until the
dispatcher has accounted attempt runs from before the stop. A watch record
evaluates them at its own timestamp. `ab objective`
remains the full view, with the best value, plateau and stop eligibility.

## Proposer phase

An optimization node proposes its own attempts. Its grammar is
`branch opening → starting measurement → (propose → collecting)*`, followed by
the node's normal completion, verification and merge. Grooming the objective,
its purpose, budget and stop policy, is the dispatch decision for every attempt
the node generates: the proposer's attempts go straight to ready, within that
budget, and each must pass the measurement gate before it lands.

**Admission.** The dispatcher records `optimization.proposal-requested` when
the node is open, has not stopped and no stop cause is eligible, has a starting measurement under the
current ruler, has no open request, has fewer than two consecutive empty
proposals, and has room. Room is the smaller of the free concurrency slots
(`proposer.concurrency` minus attempts queued or running) and the attempts
the budget still allows, and is 0 once the attempts or hours budget is spent.
An open request reserves the node's single outstanding proposal round, so no
second request is made while it is open. It may be waiting for capacity,
running, or awaiting filing after its session deposited. A proposer session is
running only once its matching phase and session have started, not merely
because a request is open. A node that is paused, blocked, has a pending command, an active or
conflicted node restack, a landing intent or a merged or closed PR, or is
deferred for runtime compatibility gets `optimization.proposal-deferred` with
that reason instead, and is reconsidered once a fact that can clear it lands.
The request takes a slot ahead of ticket claims at the node's level, like node reconcile and
verification. Before the session starts, the dispatcher re-checks the request:
when the node stopped, the active-hours budget is spent, or room fell below the
recorded room, it records `optimization.proposal-withdrawn`, which clears the
request and never counts as an empty proposal. A session that already started
keeps the room it was granted.

**Context.** The session runs the `ab-propose` skill on the node head, checked
out detached. `ab context` writes:

- `objective.json`: the effective objective, its revision and the fields
  quick-revised since its latest acceptance;
- `progress.json`: starting, current, best and threshold values, attempt
  counts, attempts in flight, the plateau counter, consecutive empty proposals,
  the opening time (`openedAt`), `activeHours` and the request (`id`, `head`,
  `room`). `activeHours` is the active-hours budget used so far, evaluated when
  the context is materialized; `openedAt` is opening metadata, not the budget
  clock;
- `ledger.json`: `settled`, one entry per settled attempt with `nearMiss: true`
  on a near miss, and `inFlight`, the running attempts with their titles and
  strategies;

plus the spec, answered guidance and ticket assets. The manifest's
`optimization` names the request, head and room.

**`ab propose`.** The session ends with `ab propose <file>`,
`ab propose --none <reason>` or `ab escalate`; `ab done` and `ab verdict` are
refused. The file is JSON:

```json
{"proposals": [{"id": "batch-index-lookups", "title": "…", "strategy": "…", "body": "…"}], "reason": "…"}
```

- `id` matches `^[a-z0-9][a-z0-9-]{0,63}$`, is unique in the file and was never
  used by this node before, whether settled, pending or in flight.
- `title` is one line of at most 200 characters; `strategy` is one line of at
  most 300 characters naming one strategy.
- `body` meets the [spec standard](spec-standard.md) (what and why,
  `## Acceptance criteria` with at least one item, `## Out of scope`) and
  carries no `autobuild-objective` block.
- The count is at most the request's room. An empty list needs a `reason`.

A valid file is deposited as an `attempts` artifact together with
`propose.completed`. The proposer never creates tickets.

**Filing.** The dispatcher reads the deposit once and creates one work ticket
per proposal, targeting the node, in the source's ready role. Each ticket
carries every `readyLabels` entry and any `[tickets].createLabels` and, when
`[tickets].readyAssignee` is set,
is assigned to that user, adopted tickets included, so intake lists it. Each creation
carries an idempotency key derived from the repository, the node and the
proposal id, so a crash between the deposit, the creation and the record
adopts the ticket an earlier try created instead of filing it twice. Until the
record lands, intake withholds ready tickets whose creation key matches a
deposited proposal. Once every ticket exists, the dispatcher records
`optimization.attempts-proposed` and releases the node's workspace. If that
release never happens, after a crash, a failed release or a runner still
leased, a later dispatcher pass releases any optimization-node workspace that
no runner, starting or progress measurement, proposal, restack or integration work owns. A ticket source without integration-tree support, or an unreadable deposit, raises an
escalation on the node instead of creating anything.

**Exhausted.** Two consecutive empty proposals stop the node: the dispatcher
records `optimization.stopped` with cause `exhausted` and the objective's stop
mode, and requests no further proposals. The shared stop enforcer applies the
recorded mode to attempts already in flight, just as for every other stop cause.

Starting and progress measurements have precedence over new proposer admission.
An open but unstarted proposer request waits while a measurement is owed or running.
A proposer already admitted when a measurement becomes due finishes or resumes
with its granted allowance, and its deposit is filed normally. Measurement runs
next, before another proposer. The node workspace remains held while either a
starting or progress measurement or a
proposal request or session needs it; neither owner releases the other’s workspace.

## Attempts

A build is an attempt of a node exactly when its ticket was created from a
recorded proposal of that node (`optimization.attempts-proposed`), which the
dispatcher files from the proposer's deposit. Children
filed any other way, for example a repair child, are not attempts and count
toward neither the budget nor the plateau. The proposal's ticket and the
build's ticket are compared through any recorded ticket-source migration, so a
proposal recorded before a migration still matches its child. When that
continuity cannot be resolved, the command refuses with `cannot resolve
optimization attempt identity for build <slug>: …` rather than treating the
build as an ordinary child.

An attempt keeps the ordinary work grammar: plan, plan review, implement, code
review, verify and finalize.

An attempt claims at its node's level, any of `urgent`, `high`, `normal` or
`low`, whether or not the ticket source stores priority. `ab priority <node>
high` puts the node's attempts claimed afterwards in the high tier; an attempt
already claimed keeps its build's level. Nothing is reserved: an attempt waits
for a free slot like any ready ticket, preempts nothing, and follows the
source's order within its tier.

### Attempt context

In every phase of an attempt, `ab context` writes a derived `objective.md` and
adds an `attempt` block to the manifest. Reviewers need the purpose as much as
the implementer does. The document names the node and the objective revision
and gives:

- the purpose, verbatim;
- the measurement: the command, its direction and samples, or a panel's judges
  and rubric;
- the harness selectors, with a note that the harness is pinned and `ab done`
  refuses any change to it;
- ε, the threshold if any, and the node's current value ("not measured yet"
  before a baseline), with the best and starting values when present.

The manifest block is
`{node, proposal, revision, purpose, metric: {kind, command?, direction?,
samples?, judges?, rubric?}, harness, current?, path}`, where `path` is the
workspace-relative `objective.md`.

### Harness edits are refused

The harness is the ruler. In an attempt's implement phase, `ab done` compares
the net contribution (`base..head`, renames as delete plus add) with
`metric.harness`. A change to a matching path is refused before anything is
deposited or published, as other invalid deposits are, so no event is written
and code review never sees it:

```text
publication rejected: an optimization attempt must not change its harness (the measurement's ruler):
  bench/search/run.ts
Revert these paths to the contribution base, commit, then retry 'ab done'.
```

Only the net diff counts: a harness edit reverted in a later commit changes
nothing the ruler measures. Children that are not attempts are not checked.

### Declining

When a strategy finds no real gain, the implementer declines:

```sh
ab done --no-improvement "<what was tried and why it did not help>" [--notes <file>]
```

It records `implement.declined {round, reason, artifact?}`, with the notes as
`implement-notes` when `--notes` is given. The reason is trimmed and must be 1
to 4000 characters. Declining needs no commits and no clean worktree, and it
publishes nothing. No review, verification, finalize or measurement follows.
The dispatcher then appends `attempt.settled {outcome: declined, note}` to the
node with the reason as the note, releases the attempt's workspace, and
completes the build `closed-unmerged`. A declined settlement enters the ledger
the proposer reads and advances the plateau counter. If an earlier implement
round published the attempt's branch, the node's poll deletes it before moving
the ticket (see [Landing and settlement](#landing-and-settlement)).

Declining is a successful outcome: a specific reason tells the proposer what
not to try again. The flag is refused outside implement (`'--no-improvement'
is only valid in implement of an optimization attempt`) and in a build that is
not an attempt (`ab done --no-improvement is only for optimization attempts:
build <slug> is not an attempt of an optimization node`).

## Landing and settlement

Passing verify and finalize is not enough for a child of an optimization node
to land. Verify asks whether a change is correct; measurement asks whether it
helped. Once a child is ready to land, the dispatcher records
`attempt.measurement-requested` on the child's log for one exact pair: the
child's candidate head and the node head it would land on. The child lands only
with an `attempt.measured` result for that same pair, under the accepted
harness pin and the current ruler. The node writer's guarded merge is guarded
on that measured node head.

- **Freshness.** When a sibling lands first, the node head moves and the
  measurement no longer applies. The child restacks and a new measurement is
  requested. A request the child already saw superseded is never sampled, so
  no paired measurement is spent on a pair that cannot land; samples already
  running when the head moves are recorded and then rejected as stale.
  A clean restack keeps verification; it never keeps a measurement.
  The node writer is never held while a measurement runs.
  A landing interrupted after its writer reservation publishes on recovery only
  while that pair still passes the gate; after a revision it does not pass, the
  reservation is abandoned.
- **Attempts must improve.** An attempt lands when its delta is at least ε;
  on a panel objective, when its win rate against the current node head
  reaches 0.5 + ε. Anything less settles it `no-improvement`: its PR closes
  without merging and no further implement round runs.
- **Other children must not regress.** A child that is not an attempt lands
  when its delta is at least −ε, or its win rate at least 0.5 − ε. A
  regressing child escalates with both medians or the win rate, the delta and
  ε; answering asks for a fresh measurement. These
  children never settle and count toward neither budget nor plateau.
- **Harness edits escalate.** An attempt whose head changes a harness path is
  never measured. It escalates naming the paths, and that head stays
  unmeasured even after an answer; revise the attempt or abort it.
- **Turn.** An attempt overtaken by sibling landings three consecutive times
  gets the next turn. Later candidates neither request measurements nor land
  until it lands, closes, or escalates.
- **Progress first.** While a panel node owes a progress panel for an accepted
  head, a child that would otherwise land waits (`wait-progress`). Its
  measurement may still run; it lands once the progress is recorded.

`ab watch` and `ab build status <child>` print the recorded measurement: a
command's medians or a panel's win rate, the delta and the decision, such as
`win rate 0.8: delta 0.3 → improved`.

Every attempt settles exactly once, on the node's log. A measured settlement
records the medians, or for a panel a baseline of 0.5 and the win rate as the
candidate:

| How the attempt ends | Outcome | Ticket role |
|---|---|---|
| Merged into the node, with a measurement of the merged head; records the merged head | `accepted` | done |
| Landing measurement shows no improvement | `no-improvement` | rejected |
| Its implementer declines it (`ab done --no-improvement`) | `declined` | rejected |
| Node stops | `stopped` | rejected |
| Operator abort, or a human closes its PR | `aborted` | rejected |
| Merged without a measurement of the merged head, then released by an operator | `merged-unmeasured` | done |

**Unmeasured merges.** A human forge merge bypasses the landing gate. An
attempt settles `accepted` only with a result for exactly the merged head that
answers this node's request. Otherwise the dispatcher records
`attempt.merged-unmeasured` on the node once, with its reason, and one followup
observation on the child. The attempt stays in flight and keeps its concurrency
slot. Its build and ticket still complete. The dispatcher reconciles merges that
completed without either record on its next node tick. Release the slot
explicitly:

```sh
ab objective <node> --settle-unmeasured <proposal|build> --policy release-unmeasured [--note <text>]
```

A connected agent calls the operator tool `optimization.settle-unmeasured`
with `{repo, slug, attempt, policy, note?}`. The policy is required.
`release-unmeasured` records `attempt.settled {outcome: merged-unmeasured,
policy, mergedSha}` with you as the actor. The slot is released exactly once
and the attempt is counted as merged unmeasured, never accepted. The current
and best values, the baseline and the plateau counter do not move, and the
ledger entry has no measurement. The action works on a stopped node. It refuses
an attempt that is not in flight, has not merged unmeasured, or whose merged
head has a valid measurement, and it refuses a terminal node.

**Rejected tickets and branch cleanup.** This is the one case in which the
dispatcher moves a ticket into the rejected role. Once the attempt's build is
done (or it never had one), the node's poll moves the ticket, comments the
outcome, and records `attempt.ticket-rejected`. An aborted or closed attempt
never returns to triage. A completed node keeps being polled until every such
move has committed.

A `declined` or `no-improvement` attempt that published its branch (it
completed an implement round or opened a PR) leaves a cleanup obligation on
that pending rejection. Before moving the ticket, the poll deletes exactly that
build's branch from the forge and records `attempt.branch-deleted`. A branch
that is already gone counts as deleted. The poll never deletes the node's
branch, its base or another build's branch. A failed or refused deletion
records `attempt.branch-cleanup-failed` once per distinct error, keeps the
slot, and retries on later polls without changing the settlement. An attempt
that never published needs no deletion. Aborted and stopped attempts keep abort
cleanup's own branch deletion.

## Active hours

`maxHours` counts the time the node's optimization work actually runs:

- **What counts.** An attempt from its `execution.started` to its
  `execution.ended`, and the node's own runs that started while its proposer
  or a measurement was due. Overlapping runs count once.
- **What doesn't.** An attempt queued for a slot has no execution. A runner
  ends its execution whenever the build waits: paused, blocked on an
  escalation, on a ticket wait or awaiting merge. Other node runs, such as a
  branch reconcile, don't count.
- **How it is kept.** The node's digest holds an exact union of execution
  intervals. Its own runs fold from its log. Attempt runs arrive in
  `optimization.activity-recorded` batches: on each tick the dispatcher reads
  an attempt build's `executionIntervals` value only when the build's digest
  shows new execution facts, records them on the node, then acknowledges them
  on the build with `execution.accounted`. An idle tick reads nothing. The
  first pass over a node starts its clock with a `starts` batch, so an
  attempt that settles before the dispatcher saw it run is still charged.
- **At a stop.** `optimization.stopped` closes every interval at the stop
  time, so the value never grows afterwards. The next tick records one
  settling batch with every attempt run from before the stop the node had not
  yet accounted; a large one is chunked, and only its last chunk settles. Until then surfaces show `settling`, because that batch may
  change the value once.
- **Nodes opened before active hours.** Their own past proposer and
  measurement runs count. Attempts still in flight are charged their whole
  run history once the dispatcher first sees them; attempts that settled
  before the clock's starting batch are not charged. A completed node reports its own runs,
  clipped at its stop.

## Stopping and completion

An optimization node is done when the number is good enough, when it stops
getting better, when the budget runs out, or when an operator takes the
progress so far. Every accepted attempt improved the node head, so stopping at
any point lands real, verified progress.

**Causes.** The node records `optimization.stopped {cause, mode}` once:

| Cause | When |
|---|---|
| `threshold` | The node head's current value has reached `target.threshold` in the objective's direction; for a panel, the head's recorded win rate against the starting head. |
| `plateau` | `stop.plateau.attempts` consecutive `no-improvement` or `declined` settlements. |
| `budget` | Attempts filed reached `maxAttempts`, or [active hours](#active-hours) reached `maxHours`. |
| `exhausted` | The proposer has nothing left to try. |
| `operator` | A human stopped it with `ab objective <node> --stop` or `optimization.stop`. |

The dispatcher checks every open, unpaused optimization node on every tick and
records the first eligible of threshold, plateau and budget, with the
objective's stop mode. It checks the effective objective, so a quick revision
takes effect on the next tick.

**Stopping by hand.** `ab objective <node> --stop` uses the objective's stop
mode, `abort` unless the objective says otherwise; `--stop --drain` and
`--stop --abort` override it for this stop. The operator tool
`optimization.stop` takes an optional `mode`; see the
[operator API](operator-api.md#optimization-stop). Both refuse a build that is
not a node, a plain node, a terminal node and a node that has already stopped.
`--stop` cannot be combined with revision flags.

**Modes.** Every cause, `exhausted` included, applies the same modes:

- **abort**: queued attempts are cancelled and running attempts are aborted
  through the ordinary abort saga, with a dispatcher `build.abort-requested`
  naming the stop. Those aborted by the stop settle `stopped`.
- **drain**: queued attempts are cancelled and settle `stopped`; running
  attempts finish and face the landing gate.

The first recorded `build.abort-requested` fixes the abort's cause. A node-stop
request records `origin {kind: optimization-stop, node}`; an operator request has
operator origin (no node-stop origin). Abort cleanup alone settles an aborted
build: `stopped` for a node-stop request, `aborted` for an operator request.
An existing request is never replaced: identical repeats are idempotent and
conflicting operator requests are refused. The stop enforcer waits for a pending
abort, so an operator abort before a stop remains `aborted`; an operator abort
during drain is also `aborted`. Settlement is conditional on the attempt still
being in flight, and the existing node sweep alone moves its ticket to rejected.

An attempt with no build yet is cancelled and settles `stopped` in both modes. No new proposer
session is admitted after a stop. A proposer session that had already started
keeps the allowance it was granted and may finish or resume; its deposited
proposals are filed and recorded, but the stopped node's attempt handling
cancels and settles those attempts, so no fresh attempt work runs. Dispatch
refuses an attempt ticket of a stopped node with
`target optimization node <id> has stopped; attempt <ticket> is cancelled`.
Children filed by hand, such as repair tickets, are still admitted.

**Completion.** The node is complete when it has stopped, no attempt is running
or waiting to land, and every child is otherwise resolved under the ordinary
node completion rule. It then verifies, authorizes and merges like any other
node. Stopping is not consent: once the node is ready, land it with
`ab merge <node>`. `ab merge` refuses an optimization node that has not
stopped, or whose attempts are still in flight, and names which.

## Landing the node

`ab merge <node>` approves the node's branch: the verified accumulation of
every accepted attempt, each of which improved the head it landed on, plus any
children filed by hand. Rejected attempts never reach the node branch, because
the landing gate closes them unmerged. The node then lands into its target
like any other node; see [integration trees](integration-tree.md).

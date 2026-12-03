# Configuration reference

Install Autobuild in the target repository with `bun add -d --exact @defrex/autobuild`.
Here, `ab <command>` means the repository-installed CLI; run it as
`bun ab <command>`, for example `bun ab init`.

Autobuild reads one declarative `autobuild.toml` from the repository root.
Commands in the file are shell strings; the file itself is never evaluated as
code. A running dispatcher owns an accepted snapshot from the main checkout,
while scoped phase commands read the build worktree's branch-owned file.
Configuration changes therefore move through review like any other change and,
once merged, can be adopted by the running dispatcher. Personal settings, such
as capacity, roles and hooks, can be overridden per checkout in an uncommitted
[`.autobuild/local.toml`](#local-overrides-autobuildlocaltoml).

This document covers the complete accepted TOML surface. Follow the
[installation and repository setup procedure](setup.md) for the supported local
versus Vercel decision flow, credential checklist, reproducible provisioning,
and sessionless `ab init --validate` readiness check. Examples labelled as
fragments are intended to be added to an existing file; the [complete
example](#complete-example) is valid on its own.

An **acceptance check** is a repository-owned agent verify step that runs the built software, exercises each acceptance criterion in the spec, attaches evidence, and returns a typed verdict. Every repository must configure one. It is not a test suite and leaves no test files behind.

## `[accounts]`

Named accounts select billing for Claude Code or Codex using the user's own
subscription or membership. Provision Claude and Kimi credentials manually on
the dispatcher host; Autobuild never runs `claude setup-token` or collects its
output. ChatGPT subscription accounts use OpenAI's browser authorization through
`ab accounts login NAME`; see [ChatGPT subscriptions](accounts.md#chatgpt-subscriptions)
for destinations, protected storage and the single-refresher rule.

<!-- config-fragment:accounts -->
```toml
[accounts.personal]
kind = "claude-subscription"
credentialEnv = "CLAUDE_CODE_OAUTH_TOKEN"

[accounts.kimi]
kind = "kimi-code"
credentialEnv = "KIMI_CODE_KEY"
region = "overseas"

[accounts.kimi-china]
kind = "kimi-code"
credentialEnv = "KIMI_CHINA_KEY"
region = "china"

[roles.implement]
runtime = "claude"
account = "kimi"
model = "kimi-for-coding"
```

`account` inherits independently on roles and alternates. Without an explicit
selection, a Claude route chooses the sole Claude subscription account; multiple
Claude subscription accounts require an explicit selection. ChatGPT accounts
require explicit selection on Codex; Claude and Kimi accounts require Claude Code.
Incompatible runtime selections are rejected. Repositories with no accounts
retain legacy authentication.
Locally a Claude subscription can use its named token or the host login; Kimi
requires its membership key. Invalid Claude/Kimi credentials need renewal
(`claude setup-token` for Claude, replacement membership key for Kimi). Invalid
ChatGPT credentials require `ab accounts login NAME` for the owning destination;
quota and overload failures retain alternate fallback.

Selected Claude/Kimi credentials stay out of process arguments: each invocation
uses a private 0700 directory and a regular 0600 settings file, removed after
normal exit, launch failure or cancellation. The settings preserve selected-account
authentication precedence over saved user/project settings. Remote settings and
environments continue to contain placeholders only.

Choose the region of your Kimi membership. The default `overseas` selects
`https://api.kimi.ai/coding/`; `china` selects `https://api.kimi.com/coding/`.
The base URL and egress hostname are fixed together and cannot be overridden
independently. There is no cross-region retry or assertion that keys work across
regions. Claude Code keeps its native User-Agent.

In Vercel Sandbox the guest holds stable nonsecret placeholders, including when
credential variables are explicitly allowlisted. The host egress policy replaces
an exact account placeholder header only on its provider's exact hostname.
The next dispatcher observation tick refreshes credentials for subsequent
requests without reprovisioning. Changing a local dispatcher's `.env` still needs
a restart. Accounts are deployment-owned descriptors; configuration artifacts
contain variable names, never values. ChatGPT accounts must use credential slots
distinct from every other account. Existing ChatGPT descriptors cannot be
replaced or removed during live configuration reload: stop dispatch first, or
introduce a new account name. This restriction qualifies the hot-reload entries
below.

Validation reports credential readiness and makes one minimal model request per
declared account, including unused accounts, through its runtime (Claude Code
for Claude/Kimi, Codex for ChatGPT) in the disposable sandbox. Hosted ChatGPT,
Claude and Kimi project secrets report readiness from write-only status metadata
instead; the first hosted build is the live check. See
[Accounts](accounts.md) and
[ChatGPT subscriptions](accounts.md#chatgpt-subscriptions).

<!-- configuration-reference:accounts -->

#### `accounts`

**TOML key:** `accounts`

- **Type:** `table`
- **Default:** `{}`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Named Claude subscription, Kimi Code, or ChatGPT subscription billing accounts. Descriptors contain credential variable names only.

**Constraints:** Entry names: nonempty

#### `accounts.<name>`

**TOML key:** `accounts.<name>`

- **Type:** `strict table | strict table | strict table`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Named nonsecret billing account descriptor.

**Constraints:** None beyond the input type.

#### `accounts.<name>.kind` (kind = "chatgpt-subscription")

**TOML key:** `accounts.<name>.kind`

- **Type:** `"chatgpt-subscription"`
- **Default:** `omitted`
- **Required:** Required when kind = "chatgpt-subscription"
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Claude subscription, Kimi Code membership, or ChatGPT subscription (Codex only).

**Constraints:** None beyond the input type.

#### `accounts.<name>.credentialEnv` (kind = "chatgpt-subscription")

**TOML key:** `accounts.<name>.credentialEnv`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Required when kind = "chatgpt-subscription"
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Host credential variable name; ChatGPT names a host-resolved access-token slot, never a credential value.

**Constraints:** matches /^[A-Za-z_][A-Za-z0-9_]*$/; Autobuild control variables cannot hold account credentials; Portable environment variable identifier; AB_ control variables are reserved.

#### `accounts.<name>.kind` (kind = "claude-subscription")

**TOML key:** `accounts.<name>.kind`

- **Type:** `"claude-subscription"`
- **Default:** `omitted`
- **Required:** Required when kind = "claude-subscription"
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Claude subscription, Kimi Code membership, or ChatGPT subscription (Codex only).

**Constraints:** None beyond the input type.

#### `accounts.<name>.credentialEnv` (kind = "claude-subscription")

**TOML key:** `accounts.<name>.credentialEnv`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Required when kind = "claude-subscription"
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Host credential variable name; ChatGPT names a host-resolved access-token slot, never a credential value.

**Constraints:** matches /^[A-Za-z_][A-Za-z0-9_]*$/; Autobuild control variables cannot hold account credentials; Portable environment variable identifier; AB_ control variables are reserved.

#### `accounts.<name>.kind` (kind = "kimi-code")

**TOML key:** `accounts.<name>.kind`

- **Type:** `"kimi-code"`
- **Default:** `omitted`
- **Required:** Required when kind = "kimi-code"
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Claude subscription, Kimi Code membership, or ChatGPT subscription (Codex only).

**Constraints:** None beyond the input type.

#### `accounts.<name>.credentialEnv` (kind = "kimi-code")

**TOML key:** `accounts.<name>.credentialEnv`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Required when kind = "kimi-code"
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Host credential variable name; ChatGPT names a host-resolved access-token slot, never a credential value.

**Constraints:** matches /^[A-Za-z_][A-Za-z0-9_]*$/; Autobuild control variables cannot hold account credentials; Portable environment variable identifier; AB_ control variables are reserved.

#### `accounts.<name>.region` (kind = "kimi-code")

**TOML key:** `accounts.<name>.region`

- **Type:** `"overseas" | "china"`
- **Default:** `"overseas"`
- **Required:** Optional when kind = "kimi-code"
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Membership region: overseas (default) or china. Selects the base URL and exact egress host together.

**Constraints:** None beyond the input type.

<!-- configuration-reference:/accounts -->

## `[store]`

<!-- configuration-reference:store -->

#### `store`

**TOML key:** `store`

- **Type:** `strict table`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Optional remote BuildStore connection. Credentials live outside TOML.

**Constraints:** None beyond the input type.

#### `store.url`

**TOML key:** `store.url`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Absolute HTTPS service base URL; loopback HTTP is allowed for development. No credentials, query or fragment. Trailing slashes are normalized.

**Constraints:** Absolute HTTPS service URL; loopback HTTP allowed. No credentials, query or fragment. Trailing slashes normalized.

<!-- configuration-reference:/store -->

Selection is explicit `--store` > nonblank `AB_STORE` > `[store] url` > the main
checkout's `.autobuild/`. A configured service without a user credential fails
with `ab connect` guidance. `AB_TOKEN` overrides the saved service/project
credential. See [connecting a project](setup.md#connect-a-project).
Changing the store requires restarting dispatch.

## Strict parsing and validation

Parsing is strict. Unknown top-level keys or tables, unknown fields in a known
table, fields from the wrong step variant, malformed values, and dangling
command references are errors. The open maps are `[accounts]`, `[commands]`, `[hooks]`, `[roles]`,
`[profiles]`, `[profiles.<name>.roles]`, `[workspace.config]`, `[workspace.config.runtimeProvisioning]`,
`[verify.<step>]`, and `[finalize.<step>]`. Autobuild
validates repository-defined command, role, and step entries.
`[workspace.config]` is plugin-owned and passed through unchanged for plugin
providers; the builtin `git-worktree` provider requires it to be empty, while
`vercel-sandbox` interprets it as a closed, typed table.
Every other known table is closed to unknown keys.

There are three validation layers:

1. TOML syntax and schema/cross-field validation happen while
   `autobuild.toml` is loaded. Errors start with the file path and either
   `TOML syntax error` or `invalid config`; schema errors then identify paths
   such as `verify.acceptance.skill` or `tickets.teamKey`.
2. Configured plugin modules are resolved from the repository, evaluated,
   manifest-validated, checked for plugin-API compatibility, and registered
   before production adapters, stores, claims, or runners are started.
3. Runtime/model compatibility is checked eagerly after the configured
   adapters are wired. Its separate `invalid runtime/model configuration`
   error reports every incompatible declared role before a build launches.

Run `ab dispatch --once` from the repository to exercise production loading
and adapter validation. It is a real dispatcher pass, not a read-only linter,
so run it only when one intake/janitor tick is acceptable.

TOML does not return to the root after entering a table. Put root scalars before
the first table header; otherwise a value such as `capacity` becomes an unknown
field in whichever table precedes it.

## Reloading a running dispatcher

A long-running `ab dispatch` watches the main checkout's `autobuild.toml` and
checks it before every dispatch tick. A valid save is adopted within that tick.
In origin mode (`ab dispatch --repository <origin>`, no checkout) the same
cadence reads `autobuild.toml` from the forge at the current `baseBranch`
instead: a push to the base branch is honored by a later tick without
restarting anything. Hot fields apply immediately; restart-classified fields
keep the startup-built adapters and file the existing restart-required notice
(a long-lived origin-mode watch picks them up on its next process restart;
origin-mode dispatch reads configuration from the forge).
Each dispatch, build, check, or agent action captures the accepted configuration
snapshot at its start boundary: work already running is not interrupted, while
the next setup or pipeline step of the same in-flight build uses the new
snapshot. Raising capacity can fill the new slots immediately; lowering it
prevents new claims without terminating builds already above the limit. `ab
dispatch --once` performs one pass and does not watch or reload.

The sections `autobuild.toml` delivers to a build fall into three ownership
classes. **Build-owned** sections define the pipeline a build runs — `[verify]`
with `[verify.<step>]`, `[finalize]` with `[finalize.<step>]`, `[commands]`,
and `[workspace]` (provider and config, including `provisioning` and
`runtimeProvisioning`). They are pinned to the build's own branch: the
dispatcher reads them at the build's recorded base commit, or at its branch
head once the build has published commits, and records the exact commit in the
effective-config artifact metadata. In checkout mode the worktree read is the
exception: when it cannot be attributed to the branch-head commit — because
the worktree file has uncommitted edits, because the clean/dirty comparison
could not be performed (non-git workspace or a transient git error), or because
the branch head never carried the file — the deposit records the source
`worktree-dirty` with no commit. The build still runs the worktree bytes, but
provenance declines to attribute them to any commit. **Deployment-owned** sections — `[accounts]`, `[roles]`
(runtime, model, account, args, alternates, per-role `sessionBudgetSeconds`),
`[profiles]`, `[policy]` and `[[generated]]` — keep flowing live. **Dispatcher-owned** sections (`baseBranch`,
`capacity`, `ticketScanIntervalSeconds`, `forge`, `plugins`, `pr`, `tickets`, `orchestrator`, `hooks`) configure the
dispatcher itself and are never interpreted by the build runner.

Consequently, an accepted base-branch reload re-deposits only the
deployment-owned sections to active builds; it does not retarget an in-flight
build's verify universe, finalize steps, commands, or provisioning. A build
that receives a pipeline change in its checkout picks it up at the next
settled verify boundary. In-flight environments are never re-provisioned: a fresh build
from the new base is the path for a changed provisioning definition.

At every verify-cycle entry, after restack or reconcile settles, the runner
reads `autobuild.toml` from the execution checkout at resolved `HEAD` (including
detached integration heads). `verify.config-captured` cites an immutable
`verify-cycle-config` artifact revision, checkout head, build-owned content
identity and truthful source metadata. Dirty worktree bytes carry
`worktree-dirty` without a commit. A settled stage boundary rechecks the
build-owned sections and the known source commit's ancestry. A change or
non-ancestor source records `verify.config-superseded` and starts a fresh cycle
before constructing any further member. Already launched siblings settle first.
A leaf awaiting merge with completed verification retains its receipts after a
clean rewrite when build-owned config is unchanged, even when the rewrite
replaces the pin commit's ancestry. Two clean restacks are different: each
starts a new verification cycle even when config is unchanged, and the earlier
results cannot satisfy it. A clean landing restack of a root-targeting leaf
whose frozen `afterCleanRestack` policy enables any step re-verifies on the
restacked base and head (see
[Clean-restack re-verification](restacking.md#clean-restack-re-verification)).
A clean wait-resume restack after a verify or finalize ticket wait re-verifies
on the resumed base. Changed config still supersedes while waiting; a
future verification cycle always captures fresh config before running steps.
Old pass/skip receipts cannot satisfy that cycle, and supersession creates no
failure or failure-budget charge. Unchanged config on a descendant head retains
its pin; every new cycle still rereads the checkout. Read, parse and Git evidence
failures block verification as infrastructure failures. Recovery and readiness
read the capture's exact revision, so a concurrent deployment reload cannot
replace its build-owned sections. Historical streams capture before further
verification. Deployment-owned reloads remain live; environments are not
re-provisioned.

Every accepted revision is deposited verbatim as a `dispatcher-config`
repository artifact and referenced by a `dispatcher.config-reloaded` repository
event. The dashboard reports the reload and reprojects values such as capacity;
plain watch mode writes the reload notice to stdout. A missing or unreadable
file, invalid syntax or schema, or invalid runtime routing is a rejected
candidate: it cannot replace or partially modify the last valid snapshot. The
dispatcher keeps that snapshot active, reports an actionable notice in the
dashboard notice row or on plain-mode stderr, and suppresses repeats while the
same failure remains. Restoring `autobuild.toml` with valid configuration clears
the rejection and ordinary live reload resumes without a dispatcher restart.

Dispatcher merge readiness, startup resume, and execution recovery use the same pinned
commands, verify, and finalize configuration as the build runner. Missing pins retain
the legacy live-configuration fallback.

These fields hot-reload:

| Field or table | Boundary where a new value applies |
|---|---|
| `baseBranch` | Next dispatch or base fallback decision; existing `build.created` facts remain immutable. |
| `ticketScanIntervalSeconds` | Next tick; evaluates elapsed time against the new interval. |
| `capacity` | Next dispatcher tick. |
| `[pr]` | Next build creation. |
| `[merge]` (ordered `[[merge]]` rules) | Dispatcher-owned policy; next new readiness decision. Existing decisions retain their sampled rule. |
| `[generated]` | Next restack replay that conflicts. The declarations come from the dispatcher's live snapshot, not the build's branch. |
| `[commands]` | Next setup, verify check, or finalize check selected for a build whose OWN branch carries it. Dispatcher readiness, resume, and recovery use the same pin. A base-branch reload does not retarget an in-flight build. |
| `[verify]` and `[finalize]` | Next engine step selection for a build whose OWN branch carries it. Dispatcher readiness, resume, and recovery use the same pin. An approved plan's selection applies unless unknown names require default-all fallback, and a base-branch reload does not retarget an in-flight build. |
| `[workspace]` provider and config (including `provisioning`) | Next launch of a build whose OWN branch carries it. A base-branch reload never re-provisions an in-flight build. |
| `[accounts]` | Descriptors are adopted atomically with roles at the next session boundary, except existing ChatGPT descriptors require stopped dispatch before replacement or removal (see [accounts](#accounts)); credentials refresh on observation ticks. |
| `[roles]` | Next agent invocation for that role. Runtime, model, args, alternates, and the session budget are captured together and delivered live. |
| `[profiles]` | Next agent session of a build that selected the profile; builds without it are unaffected. A build's selected profile name never changes after claim. |
| `[operator]` | Next explicit ownership decision; never starts or restarts a dispatcher. |
| `[upgrade]` | Cancels preparation when disabled; automatic target checks every 60 seconds. |
| `[hooks]` | After the next dispatcher tick: an added hook starts at its baseline, a removed one stops, and a changed one resumes from its saved progress. |
| `[policy]` | Next policy, convergence, or agent-session boundary, delivered live. A running session keeps its captured budget. |
| `tickets.readyLabels`, `tickets.readyState`, `tickets.readyAssignee` | Next ready-ticket scan. |
| `tickets.triageState`, `tickets.proposalState` | Next dispatcher handback or harvest filing boundary. |
| `tickets.createAssignee`, `tickets.createLabels` | Next ticket create, including the next harvest filing. |
| `tickets.backlogState`, `tickets.rejectedState` | Next role move, ready-ticket scan, or node completeness observation. |

Adapter selectors and factory inputs are constructed once and require a
restart. A valid save may still apply its hot fields, but these changed paths
remain pinned to their startup values and are reported explicitly:

| Restart-required field | Reason |
|---|---|
| `store` | Store selection and project authority are fixed when dispatch starts. |
| `plugins` | Plugin modules and registration catalogs load before wiring. |
| `forge` | Selects the constructed Forge adapter. |
| `workspace.provider`, `workspace.config` | Select and configure the constructed workspace provider. |
| `tickets.source`, `tickets.teamKey`, `tickets.claimedState`, `tickets.createState`, `tickets.dir` | Select or configure the constructed TicketSource. |
| `orchestrator` | Tool availability and the dispatcher's sandbox idle settlement are startup-constructed. |

The dispatch process reads the main checkout because it owns repository intake.
Scoped phase commands still read the build worktree's `autobuild.toml`; this is
the existing build-context boundary and is not unified by hot reload.

Regenerate the schema-derived field blocks with `bun run docs:configuration`.
`bun run check` rejects drift or missing field descriptions. Prose outside the
generated markers is maintained by hand. Defaults below are parser input defaults;
resolver inheritance is described separately. Nested required fields are required
when their containing table or array entry is supplied.

## `[operator]`

<!-- configuration-reference:operator -->

#### `operator`

**TOML key:** `operator`

- **Type:** `strict table`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Local only: set in .autobuild/local.toml; rejected in autobuild.toml.

**Description:** Local-only dispatcher ownership preference; set in .autobuild/local.toml.

**Constraints:** None beyond the input type.

#### `operator.dispatcher`

**TOML key:** `operator.dispatcher`

- **Type:** `"human" | "agent"`
- **Default:** `Unset; ask who should run it.`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Local only: set in .autobuild/local.toml; rejected in autobuild.toml.

**Description:** Who runs the dispatcher when none is running. Repository instructions take precedence.

**Constraints:** None beyond the input type.

<!-- configuration-reference:/operator -->

`[operator]` is local-only, even when empty. Read or set the optional ownership
choice with `ab operator dispatcher [human|agent] [--json]`. Unset has no default;
repository instructions take precedence. Changes are hot and never start or stop
a dispatcher. See [dispatcher ownership](dispatcher.md#dispatcher-ownership).

## Local overrides (`.autobuild/local.toml`)

Some settings are personal: how many builds one machine runs, which model
subscriptions a person holds, which notifications they want. Put those in
`.autobuild/local.toml` instead of editing the committed file.

- **Location:** `.autobuild/local.toml` beside `autobuild.toml` in the checkout.
  `ab init` adds `.autobuild/` to `.gitignore`, so the file is never committed.
  Edit overrides by hand, or use `ab operator dispatcher [human|agent] [--json]`
  for ownership; saving may normalize TOML formatting.
- **Readers:** every `ab` command that reads configuration from that checkout,
  including a checkout-mode `ab dispatch`. Build worktrees never contain the
  file, so scoped phase commands are unaffected. Origin-mode and hosted
  dispatchers have no checkout and never read it.
- **Merge:** tables merge key by key, so setting `[roles.default] model` keeps
  the role's committed `runtime` and `args`. Scalars and arrays (including
  arrays of tables) replace the committed value whole. A local file adds or
  changes keys; it cannot remove a committed key, role or hook.
- **Validation:** the merged result is validated exactly like `autobuild.toml`.
  An invalid local value gets the same message it would get in
  `autobuild.toml`, prefixed with the local file's path.
- **Committed-only sections are rejected:** a local file that sets one is
  refused with
  `<path>/.autobuild/local.toml: <key> can only be set in autobuild.toml`.
  An unknown key is refused with
  `<path>/.autobuild/local.toml: "<key>" is not a configuration setting`. Both
  messages go on to list the sections a local file accepts. No flag overrides
  this.
- **Reload:** a running dispatcher reads both files before every tick as one
  candidate, with the same hot or restart treatment per field. A rejected local
  file leaves the last accepted configuration running, exactly like a rejected
  `autobuild.toml` save. Deleting the file returns to the committed values.
- **Visibility:** the dispatcher records the settings it took from the file in
  the metadata of its `dispatcher-effective-config` artifact.
  `ab repository status` prints `dispatcher local overrides (<path>): <settings>`
  and its `--json` output carries `localOverrides: { file, settings }`.

| Section | Local override |
|---|---|
| `capacity` | Allowed |
| `ticketScanIntervalSeconds` | Allowed |
| `[operator]` | Allowed |
| `[upgrade]` | Allowed |
| `[hooks]` | Allowed |
| `[roles]` | Allowed |
| `[accounts]` | Allowed |
| `[store]` | Committed only |
| `baseBranch` | Committed only |
| `forge` | Committed only |
| `plugins` | Committed only |
| `[[merge]]` (and deprecated `[[landing]]`) | Committed only |
| `[pr]` | Committed only |
| `[[generated]]` | Committed only |
| `[profiles]` | Committed only |
| `[policy]` | Committed only |
| `[orchestrator]` | Committed only |
| `[tickets]` | Committed only |
| `[workspace]` | Committed only (build-owned) |
| `[commands]` | Committed only (build-owned) |
| `[verify]` | Committed only (build-owned) |
| `[finalize]` | Committed only (build-owned) |

Allowed sections describe the local machine and process (`capacity`,
`ticketScanIntervalSeconds`, `[upgrade]`), personal notifications (`[hooks]`),
the subscriptions a person holds (`[roles]`, `[accounts]`), or personal dispatcher
ownership (`[operator]`, which is local-only). Everything else
must agree across everyone sharing the repository's store, ticket source and
forge, or defines a build's pipeline, which comes from the build's own branch
on every machine. Each field block below repeats its section's classification.

<!-- config-fragment:local-overrides -->
```toml
# .autobuild/local.toml
capacity = 4

[roles.plan-review]
model = "claude-opus-5-5"

[hooks.desk]
command = "notify-send autobuild"
```

## Root scalars

All root scalars are optional and receive defaults. They must appear before
any table header.

<!-- configuration-reference:root -->

#### `baseBranch`

**TOML key:** `baseBranch`

- **Type:** `string`
- **Default:** `"main"`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Branch used to cut builds, target PRs, and merge during reconciliation.

**Constraints:** minimum length 1

#### `capacity`

**TOML key:** `capacity`

- **Type:** `number`
- **Default:** `1`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Slots for this repository. A build holds one from admission (a ticket claim, a start request or an admitted slot request) until it waits on a human, another ticket, the forge or its children, or ends. A build whose outside wait ends is admitted again ahead of ticket claims at its level, higher levels first (see [slot admission order](dispatcher.md#slot-admission-order)). Occupancy never exceeds capacity.

**Constraints:** safe integer; > 0

#### `ticketScanIntervalSeconds`

**TOML key:** `ticketScanIntervalSeconds`

- **Type:** `number`
- **Default:** `60`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Ticket-source ready scan cadence; tick spacing is the effective minimum.

**Constraints:** safe integer; > 0

#### `forge`

**TOML key:** `forge`

- **Type:** `string`
- **Default:** `"github"`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Forge adapter name. Shipped values are `github` and `local-git`; configured plugins may register other names.

**Constraints:** forge adapter name must be nonblank

#### `plugins`

**TOML key:** `plugins`

- **Type:** `array of string`
- **Default:** `[]`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Trusted Bun plugin modules loaded by dispatch, `ab ticket`, and scoped phase CLI processes.

**Constraints:** Exact module specifiers must be unique.; Each item: plugin module specifiers must be nonblank

<!-- configuration-reference:/root -->

Ticket-source ready scans run immediately when no completed measurement exists,
then every
`ticketScanIntervalSeconds` (default 60 seconds, a positive integer). Actual
tick spacing is the floor when the configured interval is shorter. A
same-repository `pr.merged`, `build.completed`, or `build.aborted` fact forces
another scan on the next tick; changed ready criteria also force a scan.
Housekeeping keeps its ordinary tick cadence. Between scans, queue depth and
standing diagnostics repeat the last completed measurement, including across
process restarts. Tickets groomed directly in the tracker are picked up within
one scan interval plus one tick when capacity permits. Observation while intake
is off shares the cadence; an observation measurement cannot suppress a fresh
admission scan when intake is enabled. In bounded (hosted) passes,
`ticketScanIntervalSeconds` also governs how often open ticket waits are checked
in Place 4 (`waits`, tracked via `waitsCheckedAt` in `dispatcher.pass-state`,
independent of whether intake is enabled); newly requested waits (`waitPending`)
on woken builds are still validated without waiting for the cadence.

Only changed scan outcomes append `dispatcher.ticket-scan-completed`; comparison
includes counts, ordered diagnostics, readiness and criteria fingerprints, and
mode. Its `startedAt` is the measurement time of the last recorded outcome,
not a last-scanned heartbeat. A single replaceable, repository-keyed cadence
cache survives fresh dispatcher processes and acknowledges that canonical fact
by sequence. It contains scheduling metadata only, never counts or lifecycle
state, and is distinct from reducer checkpoints. Missing or stale metadata
falls back to the recorded fact and can cause one safe extra scan without
reconstructing history. Successful unchanged scans advance this cache only.
While less than one interval has elapsed since the recorded fact's
measurement, with unchanged readiness and criteria fingerprints and no
admission following an observation measurement, a tick defers without reading
the cache, because the cache only acknowledges that measurement or a later one.
If the wall clock moved backwards, a cache entry dated later than the current
clock is therefore consulted only once that window ends, at most one scan
interval after the recorded measurement; the dispatcher then treats it as a
clock rollback, rescans, and resets the cache to the current clock.


### Plugin modules

<!-- config-fragment:plugins -->
```toml
plugins = ["./plugins/company.ts", "@acme/autobuild-plugin"]
```

Repository-path specifiers (relative, absolute, and `file:`) resolve from the
root whose config is being read. In a scoped phase process that root is the
immutable build worktree. Bare npm package specifiers resolve first from the
consuming repository's main checkout and therefore use its installed
dependencies; a package the repository lacks then resolves from Autobuild's own
installation as a fallback. Install extensions in the consuming repository with
`bun add -d --exact @defrex/autobuild-<extension>`. A
repository copy always wins over an installed one. This package lookup remains
stable when a relocated local store places a linked worktree outside the
checkout. Dispatch and sessionless commands use the main checkout for both
repository roots. `ab plugin list` reports which root satisfied each package
(`from=repository` or `from=installation`). Missing packages fail loading;
Autobuild does not install them.

Every configured specifier string must be unique. An exact repeat fails schema
validation before any plugin resolves or evaluates; the diagnostic identifies
the repeated value and both list positions and asks you to remove or
deduplicate the entry. Distinct specifier strings remain separate declarations.
Each module must default-export a strict manifest with a plugin name, a semver
range in `apiVersion`, and optional `ticketSources`, `agentRuntimes`,
`workspaceProviders`, and `forges` factory maps. One manifest may contribute to
several ports.

Plugin modules execute in-process during `ab dispatch`, sessionless `ab ticket`
commands, and configured scoped phase CLI composition. They have the same trust
as repository-supplied commands;
there is no sandbox. A missing module, module
that throws, malformed manifest, incompatible API range, or adapter-name
collision fails startup before a ticket claim. Builtin names and names from
earlier configured plugins are reserved, and declaration order never permits
shadowing. A collision between distinct plugin declarations continues to name
the conflicting adapter and both owners.

Two transitional downgrade paths announce themselves instead of failing
startup (AUT-517). First, while the builtin hosts the `vercel-sandbox`
implementation, a configured plugin that re-registers that workspace-provider
name — `@defrex/autobuild-vercel-sandbox` is exactly such a plugin — is
skipped with a one-line notice and the builtin keeps serving the provider:

```text
plugin "autobuild-vercel-sandbox" declares only builtin workspace-provider registration(s) "vercel-sandbox"; skipping it — the builtin keeps serving the provider
```

The skip applies only when the manifest declares at least one registration,
only workspace-provider registrations, and every declared name collides with
a builtin registration; any other collision still throws. The rule keys on
builtin ownership, so it retires itself when the builtin is removed and a
second plugin registering the name collides and fails startup as always.
`ab plugin list` and `ab plugin doctor` show skipped modules as `SKIP` lines
and exit 0. Second, guest processes (build and harvest children,
`ab init`'s guest readiness probe, and scoped phase CLI commands) tolerate a
configured bare package specifier they cannot resolve — guests never
construct workspace providers, so a provider plugin they need not load is
skipped with a notice instead of failing the process:

```text
plugin module "@defrex/autobuild-vercel-sandbox" could not be resolved from repository "…" or installation "…"; guests never construct workspace providers, so the provider plugin is skipped here
```

Repository-path specifiers and every post-resolution failure (evaluation,
manifest, collision) stay fail-closed everywhere, including guests. The guest
readiness probe surfaces a resolution-stage skip in its `configuration and
plugins` check detail: the detail names the missing module (the skip notice
quoted above) and the remediation — add the package to the repository's
dependencies so it resolves from the repository install during
`commands.setup`.

Plugin authors import the stable surface from `@defrex/autobuild/plugin-sdk`, normally
with `import type`, and can develop against Autobuild as a dev/peer dependency
without adding a runtime Autobuild dependency to the plugin. That entry point
exports the manifest/factory types, port types, fake adapters, and reusable
TicketSource, AgentRunner, WorkspaceProvider, Forge, BuildStore, and BlobStore
contract suites. Adapter values may use the backward-compatible bare factory or
carry a contract fixture descriptor.
TicketSource adapters must populate the required `Ticket.resolved` boolean on
listReady, get, and create projections, using the same native lifecycle rules as
`dependencyStates`. Plugin authors upgrading older adapters must add this field;
ready-state membership does not imply that a ticket is unresolved. Dispatch
reuses these facts only within the current tick. Ticket sources may also declare
`requiredEnv`; the host checks every declared variable for a nonempty value
before invoking the adapter factory. Plugins using Forge abort-cleanup and
AgentRunner turn-cancellation capabilities introduced in API 1.2 should require
`^1.2.0`. The structured failure `cause` and provider-exhaustion contract
scenario were added in API 1.3; a runtime plugin that relies on them should
require `^1.3.0`. API 1.4 adds the optional `Ticket.creationKey` projection: a
ticket-source plugin should return its stable external create/adoption key from
create, get, and ready listings so dispatch can correlate Autobuild's durable
in-flight creations. Legacy tickets may omit it and remain dispatchable.
API 1.6 adds workspace-provider capability declarations: a
`workspaceProviders` registration may carry a `capabilities` object declaring
its `[workspace.config]` schema (or an outright refusal), required runtime
provisioning, supported forges, required environment groups (with per-site
messages), variables that must exist in the launcher process environment,
additional operator-sandbox forbidden variable names, HTTPS/token store
requirements, an origin validator, and a remote readiness validation for
`ab init --validate`. The host enforces every declared capability at its seam
without naming the provider; required environment belongs on
`capabilities.requiredEnv` (a descriptor-level `requiredEnv` is rejected at
manifest parse), and each `capabilities.requiredEnv` group must declare at
least one of `dispatchMessage` / `validationMessage` — a group with neither is
rejected at manifest parse, because the host would silently skip it at both
enforcement sites. API 1.7 extends the workspace-provider factory context with
the host-derived seams: `storeRef` and `delegateCredential` (guaranteed present under
`capabilities.storeRequirements`), `runtimeReferences`, and the checkout-less
`origin` and `remoteBranchHead` readers, all optional and ignored by factories
that do not read them. A plugin reading the new seams should require `^1.7.0`.

```ts
import type { AutobuildPluginManifest } from '@defrex/autobuild/plugin-sdk'

export default {
  name: 'acme-integrations',
  apiVersion: '^1.2.0',
  ticketSources: {
    jira: {
      requiredEnv: ['JIRA_TOKEN'],
      factory: ({ config, env, repoRoot }) => createJira(config, env, repoRoot),
      contract: {
        // Return the TicketSourceContractFactory consumed by the shared suite.
        factory: ({ env }) => makeJiraContractFactory(env),
        live: true,
      },
    },
  },
} satisfies AutobuildPluginManifest
```

Use the sessionless authoring loop from the repository checkout:

```sh
ab plugin list
ab plugin doctor
ab plugin test ticket-source jira
AB_RUN_LIVE_PORT_CONTRACTS=1 ab plugin test ticket-source jira
```

The four test port tokens are `ticket-source`, `agent-runtime`,
`workspace-provider`, and `forge`. `list` includes builtins and successful
plugin registrations with module, resolved path/kind, owner, API status, and
contract availability. `doctor` attempts every configured module in declaration
order, reports each resolution/evaluation/manifest/registration result, and
exits nonzero if any fail. Dispatch intentionally differs: it stops on the
first plugin failure before opening stores or claiming work. `test` invokes one
unchanged shared suite under `bun test`; Bun's per-test output and exit status
are authoritative. A missing `contract.factory` is an actionable error. A
`live = true` descriptor cannot launch or create its harness unless
`AB_RUN_LIVE_PORT_CONTRACTS=1` is explicitly set. Plugin authors should run the
corresponding contract suite against every adapter, including
`describeAgentRunnerContract` for each runtime.

Ticket-source, forge, workspace, and agent-runtime selection are open. Set
`[tickets].source`, the root `forge` scalar, `[workspace].provider`, or any
`[roles.*].runtime` to a registered name; omission selects the builtin defaults
where applicable. A selected plugin forge factory receives an empty
adapter-specific `config` object, while a workspace factory receives
`[workspace.config]`; both receive the process environment and absolute
repository root and are invoked lazily after the complete plugin catalog loads.
Unknown names fail with the available names for that port, and factory failures
are contextualized with the adapter and plugin names. Scoped build-session CLI
processes repeat forge config/plugin loading from the build worktree, so phase
terminal plumbing uses the same configured forge. The returned forge is not
wrapped: an absent `prAttachments` capability intentionally selects text-only
attachment summaries, while a present capability serves upload and terminal
reclamation.

Plugin runtimes receive empty adapter config, the process environment, and the
absolute repository root. They participate in the same eager exact-name,
model-family, and default-model role validation as builtins, and their
registration key is used for session event and transcript attribution. A
runtime's optional one-shot capability serves slug naming and lazy upgrade
conflict resolution; when absent, each caller retains its existing safe
fallback.

## `[[merge]]`

An ordered list of strict merge rules. Predicates within one rule are ANDed;
the first matching rule wins. Omitted predicates match everything. With no
matching rule, leaves default to `auto` and nodes to `consent`. Besides
`from`, `into` and `label`, a rule can match the paths a candidate head
changes: `paths` when any changed path matches, `within` when every one does.
Path selectors use the `[verify.<step>].paths` grammar. A head without
recorded changed paths defers a decision that reaches a path rule. See
[changed paths](merge-policy.md#changed-paths).

The deprecated `[[landing]]` spelling accepts identical rules and emits a migration warning.
Do not declare both spellings, even as empty arrays. `ab upgrade` migrates the
old key without changing policy values or order. See [deprecated spellings](merge-policy.md#deprecated-spellings).

<!-- configuration-reference:merge -->

#### `merge`

**TOML key:** `merge`

- **Type:** `array of strict table`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Ordered merge rules; the first matching rule controls consent.

**Constraints:** None beyond the input type.

#### `merge[].into`

**TOML key:** `merge[].into`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Optional destination: `root`, any `node`, or an exact frozen destination node ticket id.

**Constraints:** into must be root, node, or a nonblank node ticket id

#### `merge[].from`

**TOML key:** `merge[].from`

- **Type:** `"leaf" | "node"`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Restrict this rule to one source build kind; omission matches all kinds.

**Constraints:** None beyond the input type.

#### `merge[].label`

**TOML key:** `merge[].label`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Optional exact, case-sensitive label on the source ticket. Blank labels are invalid.

**Constraints:** label must be nonblank (labels match exactly, including case)

#### `merge[].paths`

**TOML key:** `merge[].paths`

- **Type:** `array of string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Match when at least one changed path matches a selector. Same glob grammar and case sensitivity as `[verify.<step>].paths`.

**Constraints:** minimum length 1; Each item: Positive repository-relative globs with literal characters, *, ?, and whole-segment ** only. No NUL, absolute paths, backslashes, negation, empty or traversal segments, character classes, brace expansion or extglobs.

#### `merge[].within`

**TOML key:** `merge[].within`

- **Type:** `array of string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Match when every changed path matches a selector and at least one path changed.

**Constraints:** minimum length 1; Each item: Positive repository-relative globs with literal characters, *, ?, and whole-segment ** only. No NUL, absolute paths, backslashes, negation, empty or traversal segments, character classes, brace expansion or extglobs.

#### `merge[].mode`

**TOML key:** `merge[].mode`

- **Type:** `"auto" | "consent"`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Choose automatic merge or require recorded consent.

**Constraints:** None beyond the input type.

<!-- configuration-reference:/merge -->

For example, put a rule with `into = "root"` and `mode = "consent"`
before a catch-all rule with `mode = "auto"` to request consent only at the
root. A catch-all placed first shadows every later rule. Specific-node rules
match the build's frozen destination, rather than the ticket's current parent.

A readiness decision retains the complete matched rule and index (or an explicit
default), source kind, destination and sampled labels. Later policy edits do not
rewrite this provenance. Merge policy belongs to the live dispatcher config;
it is excluded from pinned pipeline settings and integration verification inputs.
See [worked merge configurations and forge requirements](merge-policy.md),
[operating controls](#merge-policy), and
[migration from 0.x](migration-1.0.md).

## `[pr]`

Optional. Omitting the table leaves attachment hosting off; attached artifacts
still receive exact BuildStore download commands in the PR summary.

<!-- configuration-reference:pr -->

#### `pr`

**TOML key:** `pr`

- **Type:** `strict table`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Pull request review image hosting configuration.

**Constraints:** None beyond the input type.

#### `pr.imageHost`

**TOML key:** `pr.imageHost`

- **Type:** `strict table`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Copy attached images to a temporary public review location so they can render inline.

**Constraints:** None beyond the input type.

<!-- configuration-reference:/pr -->

### `[pr.imageHost]`

<!-- configuration-reference:pr-imageHost -->

#### `pr.imageHost.provider`

**TOML key:** `pr.imageHost.provider`

- **Type:** `"github-release"`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Select the GitHub release adapter.

**Constraints:** None beyond the input type.

#### `pr.imageHost.repository`

**TOML key:** `pr.imageHost.repository`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Public repository containing the existing review release.

**Constraints:** matches /^[^/\s]+\/[^/\s]+$/

#### `pr.imageHost.releaseId`

**TOML key:** `pr.imageHost.releaseId`

- **Type:** `number`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Numeric id of an existing published, mutable release.

**Constraints:** safe integer; > 0

<!-- configuration-reference:/pr-imageHost -->

This optional nested table selects the one shipped image-host adapter. If the
table exists, all three fields are required.


<!-- config-fragment:image-host -->
```toml
[pr.imageHost]
provider = "github-release"
repository = "acme/public-review-assets"
releaseId = 123456
```

Agents opt in one artifact at a time with
`ab artifact put <kind> <file> --attach`. Every designation remains available
through a pinned `ab artifact download <build> <kind>@<rev> --output <file>`
command. With an image host configured, only normalized `image/*` attachments
are copied and rendered inline; non-images remain text-download-only.

The repository must be public because GitHub renders release assets without
authentication. A private source repository can name a separate public asset
repository. Autobuild creates no repository, release, or tag. The release must
already be published and mutable, and the `gh` identity running Autobuild needs
Contents write permission there. Obtain a release's numeric id with, for
example:

```sh
gh api repos/acme/public-review-assets/releases/tags/review-window --jq .id
```

Configuring this table is an explicit temporary-public-disclosure opt-in.
Hosted copies are deleted after `build.completed`; failed deletions remain
durable and retry on later dispatcher ticks. Upload, target-validation, and
timeout failures create follow-up observations but preserve every text download
command and do not fail verification or finalize. BuildStore artifacts remain
the authoritative copies under the store's own retention policy.
Retention-managed kinds keep their latest 200 revisions
(`AB_ARTIFACT_RETENTION_MAX_REVISIONS` overrides the bound): dispatcher
run/config, the dispatcher's janitor visit samples
(`dispatcher-janitor-visits`), hook progress, operator notes, and the
agent-context record, pointer and continuation slots. Other kinds are never
pruned.

## `[workspace]`

Optional. Omission preserves the shipped git-worktree behavior. The surrounding
table is strict; only the explicit nested `config` table is plugin-owned.

<!-- configuration-reference:workspace -->

#### `workspace`

**TOML key:** `workspace`

- **Type:** `strict table`
- **Default:** `{} (input supplied on omission; nested defaults apply)`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Workspace provider selector and provider-specific configuration.

**Constraints:** None beyond the input type.

#### `workspace.provider`

**TOML key:** `workspace.provider`

- **Type:** `string`
- **Default:** `"git-worktree"`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Select the provider used for provisioning, recovery, PR epilogue working-directory calls, and release.

**Constraints:** [workspace].provider must be a nonblank provider name

#### `workspace.config`

**TOML key:** `workspace.config`

- **Type:** `table`
- **Default:** `{} (input supplied on omission)`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Adapter-specific declarative configuration passed unchanged to the selected plugin factory.

**Constraints:** Entry names: any; provider = "git-worktree": [workspace.config] is not supported by the builtin "git-worktree" provider — remove it or select a plugin workspace provider

#### `workspace.config.<name>`

**TOML key:** `workspace.config.<name>`

- **Type:** `plugin-owned TOML value`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Plugin-owned value passed through unchanged. Builtin providers validate their own declared schema.

**Constraints:** None beyond the input type.

<!-- configuration-reference:/workspace -->

<!-- config-fragment:workspace -->
```toml
[workspace]
provider = "company-container"

[workspace.config]
image = "ghcr.io/acme/build:bun"
writableCache = true
```

The builtin `git-worktree` provider needs no table and accepts no adapter
configuration. A plugin factory receives exactly `[workspace.config]`, the
process environment, and the absolute repository root. Every declared key
reaches the factory verbatim. Factory invocation is lazy; unknown names fail
before claims and list every available builtin and plugin provider.

### Vercel Sandbox

Remote execution is explicit and requires an HTTPS remote store that speaks the remote BuildStore protocol plus its
scoped token, an HTTPS `github.com/owner/repository` origin, `forge = "github"`,
and Vercel authentication. Use either `VERCEL_OIDC_TOKEN`, or all of
`VERCEL_TOKEN`, `VERCEL_TEAM_ID`, and `VERCEL_PROJECT_ID`. The dispatcher also
requires a push-capable `GITHUB_TOKEN` or `GH_TOKEN`; this is validated before
ready tickets are listed or claimed. Keyring-only `gh auth login` is not enough
because publication injects the credential through Vercel's network transform.

<!-- config-fragment:workspace-vercel -->
```toml
[workspace]
provider = "vercel-sandbox"

[workspace.config]
image = "vercel/sandbox/universal:latest"
vcpus = 4
timeoutSeconds = 2700
operationTimeoutMs = 30000
recoveryTimeoutMs = 120000
snapshotExpirationSeconds = 86400
region = "iad1"
failoverRegions = ["sfo1"]
environmentVariables = ["AI_GATEWAY_API_KEY"]
provisioning = [
  { name = "system-install", command = """apt-get update
DEBIAN_FRONTEND=noninteractive apt-get install -y chromium""" },
  { name = "browser-smoke", command = "CHROMIUM_BIN=/usr/bin/chromium ./scripts/browser-smoke.sh", timeoutSeconds = 300 },
]
# Private repositories only:
gitUsernameEnv = "AB_GIT_READ_USER"
gitPasswordEnv = "AB_GIT_READ_TOKEN"

[workspace.config.runtimeProvisioning.pi]
install = "npm install --global --ignore-scripts @earendil-works/pi-coding-agent@0.84.4"
preflight = "test \"$(pi --version)\" = \"0.84.4\" && pi update --models"
```

<!-- configuration-reference:workspace-vercel-sandbox -->

#### `workspace.config`

**TOML key:** `workspace.config`

- **Type:** `strict table`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Strict Vercel workspace provisioning configuration.

**Constraints:** Environment variable and failover region lists must be unique. Failovers exclude the primary region. Provisioning names must be unique. Clone credential names must be configured together, excluded from runtime environmentVariables, and separate from Forge and Vercel credentials.

#### `workspace.config.image`

**TOML key:** `workspace.config.image`

- **Type:** `string`
- **Default:** `"vercel/sandbox/universal:latest"`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Managed image used to provision the workspace.

**Constraints:** Autobuild Bun provisioning is validated only on the vercel/sandbox/universal managed image; use its bare name, a tag, or a sha256 digest containing exactly 64 lowercase hexadecimal characters

#### `workspace.config.vcpus`

**TOML key:** `workspace.config.vcpus`

- **Type:** `number`
- **Default:** `4`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Virtual CPUs allocated to each workspace; provider account limits may further restrict allocation.

**Constraints:** safe integer; ≥ 1; ≤ 32

#### `workspace.config.timeoutSeconds`

**TOML key:** `workspace.config.timeoutSeconds`

- **Type:** `number`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** VM/session lifetime in seconds and abrupt-orphan bound. Provider plan limits also apply.

**Constraints:** safe integer; ≥ 60; ≤ 86400

#### `workspace.config.operationTimeoutMs`

**TOML key:** `workspace.config.operationTimeoutMs`

- **Type:** `number`
- **Default:** `30000`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Deadline in milliseconds for each provider acknowledgement, independent of session lifetime.

**Constraints:** safe integer; ≥ 1000; ≤ 300000

#### `workspace.config.recoveryTimeoutMs`

**TOML key:** `workspace.config.recoveryTimeoutMs`

- **Type:** `number`
- **Default:** `120000`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Ceiling in milliseconds for one stopped-sandbox recovery: an explicit cold resume plus the guest git work that follows it, including a push. A bounded invocation starts a recovery when a realistic resume (about 45 s) plus its cleanup reserve still fits, and its deadline bounds the recovery further. Separate from operationTimeoutMs.

**Constraints:** safe integer; ≥ 1000; ≤ 600000

#### `workspace.config.snapshotExpirationSeconds`

**TOML key:** `workspace.config.snapshotExpirationSeconds`

- **Type:** `number`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Snapshot expiration in seconds. Omission uses the provider expiration policy.

**Constraints:** safe integer; ≥ 300; ≤ 2592000

#### `workspace.config.region`

**TOML key:** `workspace.config.region`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Primary region; omission uses the provider region selection.

**Constraints:** minimum length 1

#### `workspace.config.failoverRegions`

**TOML key:** `workspace.config.failoverRegions`

- **Type:** `array of string`
- **Default:** `[]`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Ordered alternative regions used if the primary region cannot provision a workspace.

**Constraints:** Each item: minimum length 1

#### `workspace.config.environmentVariables`

**TOML key:** `workspace.config.environmentVariables`

- **Type:** `array of string`
- **Default:** `[]`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** unique API-credential variable names copied into runtime and agent/check commands

**Constraints:** Each item: matches /^[A-Za-z_][A-Za-z0-9_]*$/

#### `workspace.config.provisioning`

**TOML key:** `workspace.config.provisioning`

- **Type:** `array of strict table`
- **Default:** `[]`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** ordered strict inline tables `{ name, command, timeoutSeconds? }`; names and commands are nonblank and names are unique

**Constraints:** None beyond the input type.

#### `workspace.config.provisioning[].name`

**TOML key:** `workspace.config.provisioning[].name`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Unique provisioning step name. Must contain a non-whitespace character.

**Constraints:** provisioning step name must be nonblank

#### `workspace.config.provisioning[].command`

**TOML key:** `workspace.config.provisioning[].command`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Shell command executed in declaration order during provisioning. Must contain a non-whitespace character.

**Constraints:** provisioning step command must be nonblank

#### `workspace.config.provisioning[].timeoutSeconds`

**TOML key:** `workspace.config.provisioning[].timeoutSeconds`

- **Type:** `number`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Optional per-step timeout in seconds (default 600, at most 840). The sandbox kills the step when it elapses, and provisioning fails with the step name, command, elapsed time, and output so far.

**Constraints:** safe integer; ≥ 1; ≤ 840

#### `workspace.config.runtimeProvisioning`

**TOML key:** `workspace.config.runtimeProvisioning`

- **Type:** `table`
- **Default:** `{} (input supplied on omission)`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** open map keyed by every effective role/alternate runtime; each entry requires `install` and `preflight`

**Constraints:** Entry names: nonblank

#### `workspace.config.runtimeProvisioning.<name>`

**TOML key:** `workspace.config.runtimeProvisioning.<name>`

- **Type:** `strict table`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Installation and preflight commands for an effective runtime. Every effective role or alternate runtime must have an entry.

**Constraints:** None beyond the input type.

#### `workspace.config.runtimeProvisioning.<name>.install`

**TOML key:** `workspace.config.runtimeProvisioning.<name>.install`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** required nonblank shell command; use an immutable package version, digest, or commit; also reruns in place when the runtime's preflight fails at a relaunch, so it must be safe to run over an existing install

**Constraints:** install must be nonblank

#### `workspace.config.runtimeProvisioning.<name>.preflight`

**TOML key:** `workspace.config.runtimeProvisioning.<name>.preflight`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** required nonblank shell command; verify the expected executable and exact version

**Constraints:** preflight must be nonblank

#### `workspace.config.gitUsernameEnv`

**TOML key:** `workspace.config.gitUsernameEnv`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** optional variable name for the dedicated read-only clone username; requires `gitPasswordEnv`

**Constraints:** matches /^[A-Za-z_][A-Za-z0-9_]*$/

#### `workspace.config.gitPasswordEnv`

**TOML key:** `workspace.config.gitPasswordEnv`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** optional variable name for the dedicated read-only clone password; requires `gitUsernameEnv`

**Constraints:** matches /^[A-Za-z_][A-Za-z0-9_]*$/

<!-- configuration-reference:/workspace-vercel-sandbox -->

`snapshotExpirationSeconds` is a billing safety net: snapshot cleanup normally
purges on release, but a crash that loses the workspace before cleanup can
strand snapshots that hold billed storage until Vercel's 30-day default expiry.
A configured bound ages those stranded snapshots out instead. Omitting the key
keeps today's behavior (the provider default), and `0` ("no expiration") is
rejected because never-expiring snapshots would contradict the setting's
purpose.

Each `[workspace.config.runtimeProvisioning.<runtime>]` entry is strict:


Runtime names are not a built-in enum. Plugin registrations work with the same
map, for example `[workspace.config.runtimeProvisioning.opencode]` with a pinned
plugin-owned install command and its executable/version preflight.

The built-in adapter supports only Vercel's
`vercel/sandbox/universal` managed image, selected by its bare/default name, a
tag, or a digest. Other managed images and arbitrary VCR images are rejected at
configuration load because their package tools, libc/CPU, and filesystem
contract have not been validated. The universal image must retain working
Node/npm, `sh`, and the ordinary writable filesystem layout. Autobuild does not
rely on image-preinstalled Bun: on each fresh sandbox it uses npm to install the
pinned `bun@1.4.4` package under `/opt/autobuild-runtime`, verifies that the
executable's `--version` reports exactly that version, and uses it for Autobuild
and Bun-lockfile dependency installation. A reused sandbox whose Bun reports
another version, or none, is reinstalled at the pin before any distribution
refresh, runtime preflight, or runner launch; a sandbox that cannot reach the pin
is released through the cleanup path and never launched. Package-registry
network access is therefore required during provisioning. The child launch prepends the adapter-owned Bun directory
to `PATH`, so setup, checks, agents, and their descendants resolve the same Bun.

`provisioning` is repository-owned declarative data; Autobuild never evaluates
configuration as code. After pinned Bun is verified, each command runs serially
as `sh -c <command>` with provider `sudo: true` and
`/vercel/sandbox/workspace` as its working directory. Distribution installation,
lockfile dependency bootstrap, `[commands].setup`, and every agent session occur
after these system steps. Put system packages here, not in repeated setup.
Commands that need a browser should set the repository-controlled location,
for example `CHROMIUM_BIN=/usr/bin/chromium bun test`; the example's checked-in
`scripts/browser-smoke.sh` must start a local dev server, launch
`"$CHROMIUM_BIN" --headless` against it in the same guest, verify the rendered
page, and exit nonzero on failure.

The private-repository token must grant repository contents read and no
contents write. It must be distinct from Forge and Vercel credentials and may
not also appear in `environmentVariables`. Autobuild gives its firewall broker
only exact upload-pack GET/POST matchers, scrubs origin credentials, credential
helpers, and extra headers after clone, and gives normal sessions no Forge
credential. After Bun verification, every declared system step runs before the
Autobuild distribution and dependency bootstrap. Then runtime provisioning runs
each referenced runtime's `install` and `preflight` commands in sorted
runtime-name order from the checkout. Only `environmentVariables` values enter
runtime commands. The same sequence runs in fresh readiness sandboxes and every
replacement sandbox. A relaunch into an existing sandbox reruns each selected
runtime's `preflight`; when one fails, that runtime's `install` runs in place
and its `preflight` runs again, so a `[roles]` change that selects a new
runtime reaches existing sandboxes at their next launch. Provisioning writes its readiness marker only after all
scrubbing, Bun verification, system steps, distribution installation,
dependency bootstrap, and runtime preflights complete; distribution
packing/install disables package lifecycle scripts so
checkout-only hooks such as Husky are not provisioning dependencies. A Bun
install or verification failure identifies the configured image and expected
universal-image capabilities, deletes the partial environment, and leaves no
readiness marker. A retry also deletes any named sandbox without that marker
instead of adopting partial setup. The installed distribution's identity — package version, remote-store
protocol version and SHA256 of the exact installed archive — is recorded in the guest's
`/opt/autobuild/.distribution-version` marker; a reused sandbox whose marker
no longer matches the identity the current system would deliver is refreshed
by reinstalling the archive before reuse, so an upgraded dispatcher retrofits
its persistent guests. Cached registry generations deliver their own manifest
version’s validated GitHub release asset, resolved on first guest use and cached
separately from the normalized host archive. Local launches need no asset fetch; source generations deliver exact packed source bytes (see "Guest distribution version selection and delivery"
in docs/setup.md for the release-and-upgrade delivery path and the instance
store's supported client window). Immediately
before every build-child launch, the adapter verifies the
provisioned absolute Bun executable and every referenced runtime again. A
failure names the runtime, selecting role/alternate, stage, and provisioning
field, launches no child, and asks you to fix/reprovision. This
fails closed for stale marked snapshots. Runtime installation is deliberately
separate from `[commands].setup`, which starts inside the runner and cannot make
the runtime available before the first agent session. Branch publication is
requested durably, then performed by the
local supervisor only after the remote command exits, the VM is stopped, and
the execution lease is released. The supervisor uses a narrow credential
transform for a fixed non-force push and verifies the remote head before
recording completion; PR API work stays local. If that acknowledgement is lost
after the push succeeds, the next launch observes the exact remote branch head and
records the missing completion before allowing a replacement phase to run.
Available candidates continue publication; confirmed missing candidates require
reconstruction by the producing phase or, for reconcile/restack, a fresh replay
under the retained intent and frozen target. Before every guest runner launch,
the provider reasserts the normal receive-pack-free policy, so a failed policy
restore cannot expose publication authority to later setup or plugin code.
Ordinary completion deletes the sandbox.

A Vercel VM is disposable, not durable build state. Every execution records its
Autobuild instance, deterministic sandbox name, and Vercel session id. After a
lease expires, recovery first fences the exact old name without deleting it.
Before deletion, it verifies archival of reachable unpublished commits to private
refs and records a durable preservation receipt, or records a loss receipt for
confirmed absence. Unknown inspection or transport outcomes defer cleanup. Only
after that boundary does it delete the old environment and provision the next
generation. An interrupted create is retried with the same deterministic generation/name, so an unknown response
cannot fan out duplicate VMs. Provisioning starts from the published build branch
when it exists and otherwise the original recorded branch-cut SHA, then restores
the exact preserved private refs with branch ancestry checks before sessions
resume. Setup reruns and open sessions are reclaimed by the normal durable
protocol. Uncommitted files and `.ab` scratch may be lost; Store events/artifacts
and verified Git checkpoints remain authoritative. See the
[workspace recovery contract](architecture.md#key-boundaries).

Paused and policy-blocked builds release their sandbox after the execution
lease expires. Resume creates a replacement and reruns setup. Graceful shutdown
bounds stop/delete calls by `operationTimeoutMs`; an unknown acknowledgement
keeps ownership fenced until lease expiry and is retried visibly.

A persistent sandbox that stopped (for example, on its own timeout) is never
treated as running:

- **Finished work settles.** The guest runner records its exit on the
  sandbox filesystem. Observing a stopped sandbox resumes it, reads that
  record, and stops it again, so a finished session's `publication.requested`
  is published instead of the execution being declared lost.
- **Resume has its own budget.** Preservation and publication resume a
  stopped sandbox explicitly. `recoveryTimeoutMs` (default 120 s) is the
  ceiling for the cold resume plus the guest git work and push.
  `operationTimeoutMs` still bounds each metadata acknowledgement.
- **The invocation deadline wins.** A hosted invocation starts a recovery
  only while a realistic resume (about 45 s) plus the cleanup reserve
  (`2 × operationTimeoutMs`) still fits, and stops recovery early enough to
  restore policy and stop the sandbox before it ends. A resume the deadline
  cuts short is stopped, or left uncertain until a later fence, and charges
  no infrastructure attempt.
- **Deferred work runs first in its place next time.** Work that cannot fit is deferred:
  the tick counts it as `recoveryDeferred`, logs
  `build <slug>: <step> deferred by the invocation budget`, and records the
  build in the dispatcher's latest-only `dispatcher.pass-state` fact
  (`placePending.continuations`, `placePending.settlement`, or
  `placePending.storeSettlement`). The next invocation serves carried
  continuations and recovery work first in `continuations` using all time before
  the admission and intake floor, and carried open-execution observations first
  in `settlement`. A launch the work deadline cuts after claiming the build's
  execution lease is carried the same way, as step `launch`: teardown fences the
  sandbox if the start was requested, then releases the lease, or the next
  invocation finishes the release in `store-settlement` or fence/launch in
  `continuations` first.
- **No redundant stops.** Fence and cleanup skip `stop()` for a sandbox the
  provider already reports stopped.
- **Failures name their step.** `infrastructure.failed` and the exhaustion
  escalation say which step failed: `resume`, `fence`, `preserve`, or
  `cleanup`. See [troubleshooting](troubleshooting.md#infrastructure-escalation-names-a-recovery-step). After abrupt
supervisor loss, Vercel's configured `timeoutSeconds` bounds orphan compute, and
the next dispatcher waits for lease expiry before exact-name cleanup. Provider
quota/vCPU/duration messages are retained verbatim in infrastructure events and
status output. A failed system step records its name, exact shell command, exit
status, labeled stdout and stderr, and `ab init --validate` remediation. It never
writes the marker or launches setup/an agent; the partial sandbox is deleted.
The existing `infrastructure.failed` stream exposes the diagnostic in `ab
status` and both dashboards, consumes `maxInfrastructureAttempts`, and raises
one setup-targeted escalation when exhausted. If cleanup also fails, both the
step output and cleanup uncertainty remain durable instead of hiding the root
cause. A marked sandbox does not repeat provisioning; every replacement/new
generation does. A named sandbox left without the completion marker, for example
after a provision timeout, is flagged `cleanup-required` and never launched into.
The dispatcher releases it automatically, recording an empty
`workspace.commits-lost` when no checkout exists, or `workspace.commits-preserved`
(`workspace.commits-retained` when an earlier head is a store copy) when a
checkout that never started executing lacks its objects, and provisions
the next generation. A sandbox whose provisioning a dispatcher teardown cut off
is different: the next invocation verifies it and finishes it in the same
generation, resuming after its last completed stage at the commit it cloned. If it cannot be finished, it is released and replaced without
consuming `maxInfrastructureAttempts`. A bounded dispatcher invocation does not
start provisioning with less than about 150 s of budget left; it records
`provisioningDeferred` in the tick report, logs the build, and records it in
`dispatcher.pass-state`, so the next invocation provisions it first in
`continuations`. That includes the first provision of a build intake just
claimed: the build keeps its slot, and the next invocation completes its
dispatch first in `continuations`. Intake starts a ticket preparation (claim,
spec import, build creation) only with about 30 s left. Otherwise it holds the
admitted ticket, logs `ticket <id>: preparation carried by the invocation budget`,
and the next invocation resumes carried urgent/manual start preparations in
`early-starts` and other carried preparations in `admission` inside the floor.
A preparation the work deadline cuts is carried the same way. Neither is
handed back to Ready.

The representative actual-provider check is opt-in and must point at an
independent consuming repository whose `autobuild.toml` selects the universal
image above, contains one ready ticket, and declares the `system-install` and
`browser-smoke` provisioning steps shown above. The checked-in browser smoke
must use `CHROMIUM_BIN`, serve a page, render it with headless Chromium in the
same guest, and fail if any stage fails. With hosted Store, Vercel, GitHub,
and configured agent-runtime credentials available, run:

```sh
AB_RUN_VERCEL_SANDBOX_LIVE=1 \
AB_VERCEL_SANDBOX_LIVE_REPO=/absolute/path/to/consumer \
AB_STORE=https://store.example AB_TOKEN=… \
bun test packages/core/src/scenarios/vercel-sandbox.live.integration.test.ts
```

The suite first runs `ab init` readiness validation through the production
adapter: it creates an unnamed fresh sandbox, reports both named provisioning
steps, accepts the structured guest probe marker, and verifies deletion by
querying that exact sandbox identity. A separate
case runs a complete child-driven build to publish and finalize, then requests
cleanup and verifies sandbox deletion. It does not demonstrate support for other
Vercel images or package managers.

Vercel workspaces return an absolute guest `path` plus an opaque sandbox-name
`ref`; they omit dispatcher-local path evidence. Branch config, relative/package
plugins, installed skills, setup, runtimes, checks, and phase CLI commands all
resolve in the guest checkout. Only names in `environmentVariables`, declared account placeholders, and scoped `AB_STORE`/`AB_TOKEN` enter
commands—dispatcher environment variables are never copied wholesale. Pi in a
sandbox should use an API-key provider such as `vercel-ai-gateway/...` with
`AI_GATEWAY_API_KEY`; never copy dispatcher `~/.pi` state, Pi OAuth refresh tokens,
or attempt an interactive login. Plugin runtimes retain their existing API authentication. Claude Code can select a subscription or Kimi billing account. Codex can explicitly select a ChatGPT subscription authorized with `bun ab accounts login NAME`; one local dispatcher or hosted refreshing secret owns renewal, and the real tokens stay on the host.

The opt-in live lifecycle suite is
`packages/core/src/scenarios/vercel-sandbox.live.integration.test.ts`. Set
`AB_RUN_VERCEL_SANDBOX_LIVE=1`, `AB_VERCEL_SANDBOX_LIVE_REPO` to an independent
checkout with a ready file ticket and this provider configuration, plus the
hosted Store, Vercel, runtime, and GitHub credentials above. Its readiness case
creates and probes a fresh sandbox, parses the guest marker, and confirms
deletion by exact identity. Separately, its interruption case deletes the first
build sandbox while its durable execution identity is live, waits through the
lease fence, and asserts a distinct replacement sandbox/session identity,
successful continuation, and final provider cleanup. The suite is credentialed,
long-running, and mutates the configured test repository/Store; it is skipped
unless the opt-in flag is set.

## `[commands]`

An optional open map of repository-defined names to shell strings. Its default
is `{}`. `setup`, `lint`, `type-check`, and `test` are conventions, not fixed
schema fields.

<!-- configuration-reference:commands -->

#### `commands`

**TOML key:** `commands`

- **Type:** `table`
- **Default:** `{} (input supplied on omission)`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Named shell commands used by setup and deterministic checks.

**Constraints:** Entry names: nonempty

#### `commands.<name>`

**TOML key:** `commands.<name>`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Named deterministic shell command.

**Constraints:** minimum length 1

<!-- configuration-reference:/commands -->

<!-- config-fragment:commands -->
```toml
[commands]
setup = "bun install"
typecheck = "bun tsc --noEmit"
test = "bun test"
publish = "bun run publish"
```

`setup` is special by convention: the kernel runs it at every runner
attachment (workspace provision, sandbox rehydration, resume), and again before
the next workspace-using phase, check, finalize or measurement step whenever a
restack, wait-resume advance or completed reconcile moves the build onto a new
base. Every base move counts as a dependency change; agent commits and an
in-progress reconcile replay do not trigger a rerun. A failure is recorded durably with its command,
exit status, attempt, and output. Retries are bounded by
`policy.maxSetupAttempts`; exhaustion blocks on a setup-targeted policy
escalation without creating a phase or verification result. A failure after a
base move stops dependent work the same way. Only a later successful attachment
clears the current error projection. Setup must not modify tracked files: paths
it newly changes outside `[[generated]]` raise `policy/dirty-worktree` naming
them before the next phase runs (see
[Answering blocked builds](answering-blocked-builds.md#dirty-tracked-worktree)).
The check is skipped when that phase is a `reconcile`, whose resolver works on
its own in-progress replay, and while an answered dirty-worktree recovery is
pending; restack and reconcile preparation still classify tracked dirt before
replaying. Other names run only when
referenced by a configured check. A check's `command` value is the key in this
map, not an inline shell command. The kernel passes the mapped string to a shell
as written.

## `[[generated]]`

An optional ordered array of generated-file declarations. Each entry names the
files a deterministic command rebuilds and that command. Omitting the table
declares nothing, and restacks behave exactly as they do without it.

<!-- configuration-reference:generated -->

#### `generated`

**TOML key:** `generated`

- **Type:** `array of strict table`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Generated files that a declared command rebuilds. Restack replays that conflict only in these files are regenerated instead of reconciled by an agent, and uncommitted changes to them are discarded before a replay.

**Constraints:** A path selector string may be declared by only one entry.

#### `generated[].paths`

**TOML key:** `generated[].paths`

- **Type:** `array of string`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Generated files this entry owns. When selectors of several entries match a file, the first entry in declaration order owns it.

**Constraints:** minimum length 1; Each item: Positive repository-relative globs with literal characters, *, ?, and whole-segment ** only. No NUL, absolute paths, backslashes, negation, empty or traversal segments, character classes, brace expansion or extglobs.

#### `generated[].command`

**TOML key:** `generated[].command`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Shell command, run with `sh -c` from the workspace root after `[commands].setup`, that rebuilds every file this entry owns.

**Constraints:** command must be a nonblank shell command

<!-- configuration-reference:/generated -->

<!-- config-fragment:generated -->
```toml
[[generated]]
paths = ["src/schema/shapes.json"]
command = "bun tools/shapes.ts"

[[generated]]
paths = ["site/snapshots/**"]
command = "bun run snapshots"
```

When a restack replays one change onto a moved target and every conflicted path
is owned by a declaration, the kernel resolves the conflict without an agent. It
starts each conflicted file from the target's side, runs the owning commands
from the workspace root (after `[commands].setup` has run there), stages the
result and commits it as that change's replay. This applies to a leaf build's
automatic restack and to every item of a node restack. The rules:

- `paths` uses the same selector grammar as `[verify.<step>].paths`. When the
  selectors of several entries match a file, the first entry in declaration
  order owns it. A selector string declared by two entries is rejected.
- `command` is a shell string run with `sh -c`. Each owning command runs once
  per replay, in declaration order. It must write only paths the declarations
  cover and must leave the Git index unchanged: the kernel stages the declared
  output itself. Writing anything else, staging changes, exiting non-zero, or
  leaving conflict markers fails the regeneration, and the replay falls back to
  an ordinary agent reconcile.
- A failed regeneration commits nothing. The workspace returns to the recorded
  conflict and an ordinary reconcile session resolves it, with the failure
  reason in its context. A replay that also conflicts in undeclared files goes
  to the agent as well; its context lists the generated files and their
  commands, and the agent rebuilds them with the command instead of
  hand-merging them.
- Uncommitted changes to declared files, such as outputs `[commands].setup`
  rewrote, are restored to `HEAD` before any restack or reconcile replay. Any
  undeclared tracked change refuses preparation instead; see
  [Tracked dirt before preparation](restacking.md#tracked-dirt-before-preparation).

See [Generated-file conflicts](restacking.md#generated-file-conflicts) for the
recorded facts and how status reports them.

## `[verify]` and `[verify.<step>]`

Post-reconcile verification defaults to enabled: `[verify].afterReconcile = true`.
Set it to `false` to retain pre-reconcile verification and skip all steps after
reconciliation. An optional boolean `[verify.<step>].afterReconcile` overrides
the repository setting in either direction; overrides require a configured step.
For example, set `afterReconcile = false` in `[verify]` and
`afterReconcile = true` in `[verify.types]` to keep only that step re-running.

The kernel freezes the resolved ordered policy in
`verify.reconcile-policy-captured` at the next engine action after reconcile
completion. A cycle already started keeps its policy through recovery.
Configuration supersession starts a fresh cycle and captures a new policy for
its configured universe, retaining the original reconcile identity. Historical cycles already started
without a captured policy retain the rerun-all behavior. Initial verification
and verification after subsequent code review always use ordinary applicability.
Policy exclusion precedes plan selection and paths, including `always = true`.
Enabled steps still follow plan selection and path rules. Excluded steps record
`verify.completed` with outcome `skipped`, `skipCause = "post-reconcile-policy"`,
and a reason naming the setting. Dashboards and PR summaries call this
"skipped by post-reconcile policy"; it is never a pass. Forge-side required
checks and branch protections still gate merge. For excluded steps, merged code
is not re-verified, so breakage that only exists in the combination can merge.

Clean-restack re-verification defaults to disabled: omitting
`[verify].afterCleanRestack` means `false`. An optional boolean
`[verify.<step>].afterCleanRestack` overrides it in either direction. When a
root-targeting leaf waiting to land restacks cleanly (including a
`[[generated]]` regeneration), opted-in steps re-run on the restacked head
before it lands; the rest record `skipped` with
`skipCause = "clean-restack-policy"` ("skipped by clean-restack policy").
A failure routes through the ordinary repair loop. Opt in per step on cheap
deterministic checks, for example `afterCleanRestack = true` in
`[verify.lint]`: every target move under a waiting leaf re-runs them. Leaves
targeting an integration node rely on the node's verification instead. See
[Restacking](restacking.md#clean-restack-re-verification).


`[verify].steps` defines the configured universe and execution order. It is
optional and defaults to no verify phases. Every listed name needs one matching
subtable, and every named subtable must be listed; a defined-but-unlisted step
never silently disappears.

There are two strict step variants:

- `kind = "check"` runs a configured command directly and decides pass/fail
  from its exit status. It starts no agent session.
- `kind = "agent"` runs the exact configured skill, which terminates with an
  `ab verdict` of `pass`, `fail`, or `skip`.

<!-- configuration-reference:verify -->

#### `verify`

**TOML key:** `verify`

- **Type:** `table`
- **Default:** `{} (input supplied on omission)`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Ordered verification steps and applicability rules. Step names use ASCII letters, digits, ., _ and -; exactly . and .. are forbidden.

**Constraints:** None beyond the input type.

#### `verify.steps`

**TOML key:** `verify.steps`

- **Type:** `array of (string | array of string)`
- **Default:** `[]`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Ordered verify stages: a name is a singleton stage; a nonempty array runs its members concurrently. Names must be unique within and across stages. Names contain only ASCII letters, digits, ., _ and -, excluding "." and "..". Every listed step must have a table and every table must be listed.

**Constraints:** Each name is nonempty; each grouped stage contains at least one nonempty name. Names must be unique within and across stages.

#### `verify.afterReconcile`

**TOML key:** `verify.afterReconcile`

- **Type:** `boolean`
- **Default:** `true`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Whether verification runs after reconciliation. A step override takes precedence.

**Constraints:** None beyond the input type.

#### `verify.afterCleanRestack`

**TOML key:** `verify.afterCleanRestack`

- **Type:** `boolean`
- **Default:** `false (omission is preserved)`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Whether verification re-runs on the restacked head after a clean awaiting-landing restack of a root-targeting leaf, before it lands. A step override takes precedence.

**Constraints:** None beyond the input type.

#### `verify.<step>`

**TOML key:** `verify.<step>`

- **Type:** `strict table | strict table`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Named step. Select exactly one strict variant using kind; command belongs only to check, skill only to agent.

**Constraints:** None beyond the input type.

#### `verify.<step>.kind` (kind = "check")

**TOML key:** `verify.<step>.kind`

- **Type:** `"check"`
- **Default:** `omitted`
- **Required:** Required when kind = "check"
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Select the strict step variant. Fields from another variant are rejected.

**Constraints:** None beyond the input type.

#### `verify.<step>.command` (kind = "check")

**TOML key:** `verify.<step>.command`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Required when kind = "check"
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Name of an existing command in [commands]; required for check steps and forbidden for agent steps.

**Constraints:** minimum length 1

#### `verify.<step>.failFast` (kind = "check")

**TOML key:** `verify.<step>.failFast`

- **Type:** `boolean`
- **Default:** `false (omission is preserved)`
- **Required:** Optional when kind = "check"
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Cancel unfinished members of this stage when this step fails. Defaults to false.

**Constraints:** None beyond the input type.

#### `verify.<step>.afterReconcile` (kind = "check")

**TOML key:** `verify.<step>.afterReconcile`

- **Type:** `boolean`
- **Default:** `omitted`
- **Required:** Optional when kind = "check"
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Step override wins over `[verify].afterReconcile`; false skips this step after reconciliation only.

**Constraints:** None beyond the input type.

#### `verify.<step>.afterCleanRestack` (kind = "check")

**TOML key:** `verify.<step>.afterCleanRestack`

- **Type:** `boolean`
- **Default:** `omitted`
- **Required:** Optional when kind = "check"
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Step override wins over `[verify].afterCleanRestack`; true re-runs this step on the restacked head after a clean awaiting-landing restack of a root-targeting leaf, false records it skipped.

**Constraints:** None beyond the input type.

#### `verify.<step>.paths` (kind = "check")

**TOML key:** `verify.<step>.paths`

- **Type:** `array of string`
- **Default:** `omitted`
- **Required:** Optional when kind = "check"
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Apply only when at least one changed path matches. Available to both variants.

**Constraints:** minimum length 1; Each item: Positive repository-relative globs with literal characters, *, ?, and whole-segment ** only. No NUL, absolute paths, backslashes, negation, empty or traversal segments, character classes, brace expansion or extglobs.

#### `verify.<step>.always` (kind = "check")

**TOML key:** `verify.<step>.always`

- **Type:** `boolean`
- **Default:** `omitted`
- **Required:** Optional when kind = "check"
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** `true` makes the step mandatory in plan selection and bypasses path gating. Available to both variants.

**Constraints:** None beyond the input type.

#### `verify.<step>.kind` (kind = "agent")

**TOML key:** `verify.<step>.kind`

- **Type:** `"agent"`
- **Default:** `omitted`
- **Required:** Required when kind = "agent"
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Select the strict step variant. Fields from another variant are rejected.

**Constraints:** None beyond the input type.

#### `verify.<step>.skill` (kind = "agent")

**TOML key:** `verify.<step>.skill`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Required when kind = "agent"
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Exact installed skill name; required for agent steps and forbidden for check steps.

**Constraints:** minimum length 1

#### `verify.<step>.failFast` (kind = "agent")

**TOML key:** `verify.<step>.failFast`

- **Type:** `boolean`
- **Default:** `false (omission is preserved)`
- **Required:** Optional when kind = "agent"
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Cancel unfinished members of this stage when this step fails. Defaults to false.

**Constraints:** None beyond the input type.

#### `verify.<step>.afterReconcile` (kind = "agent")

**TOML key:** `verify.<step>.afterReconcile`

- **Type:** `boolean`
- **Default:** `omitted`
- **Required:** Optional when kind = "agent"
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Step override wins over `[verify].afterReconcile`; false skips this step after reconciliation only.

**Constraints:** None beyond the input type.

#### `verify.<step>.afterCleanRestack` (kind = "agent")

**TOML key:** `verify.<step>.afterCleanRestack`

- **Type:** `boolean`
- **Default:** `omitted`
- **Required:** Optional when kind = "agent"
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Step override wins over `[verify].afterCleanRestack`; true re-runs this step on the restacked head after a clean awaiting-landing restack of a root-targeting leaf, false records it skipped.

**Constraints:** None beyond the input type.

#### `verify.<step>.paths` (kind = "agent")

**TOML key:** `verify.<step>.paths`

- **Type:** `array of string`
- **Default:** `omitted`
- **Required:** Optional when kind = "agent"
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Apply only when at least one changed path matches. Available to both variants.

**Constraints:** minimum length 1; Each item: Positive repository-relative globs with literal characters, *, ?, and whole-segment ** only. No NUL, absolute paths, backslashes, negation, empty or traversal segments, character classes, brace expansion or extglobs.

#### `verify.<step>.always` (kind = "agent")

**TOML key:** `verify.<step>.always`

- **Type:** `boolean`
- **Default:** `omitted`
- **Required:** Optional when kind = "agent"
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** `true` makes the step mandatory in plan selection and bypasses path gating. Available to both variants.

**Constraints:** None beyond the input type.

<!-- configuration-reference:/verify -->

<!-- config-fragment:verify -->
```toml
[commands]
typecheck = "bun tsc --noEmit"

[verify]
steps = ["types", "acceptance"]

[verify.types]
kind = "check"
command = "typecheck"
always = true

[verify.acceptance]
kind = "agent"
skill = "verify-acceptance" # repository-authored skill
paths = ["web/**", "src/routes/**"]
```

Autobuild does not ship a generic agent verifier. `verify-acceptance` above is a
skill authored by the repository for its own running application.

Cross-field validation rejects:

- a listed step without its `[verify.<step>]` table;
- a named table not present in `steps`;
- a check whose command is absent from `[commands]`;
- fields from the other kind, unknown fields, and malformed selectors.

A `check` command runs with `AB_VERIFY_BASE` set to the verify diff base: the
commit [path applicability](#path-applicability) diffs from on a leaf, or the
integration cycle parent on a node. It is absent outside a build, under an
older runtime, and for a leaf with no provisioned base, so a check that needs
it must handle its absence. See
[what a check command receives](verification.md#what-a-check-command-receives).

`always = true` does not make malformed `paths` acceptable: all supplied
selectors are validated even though the mandatory step will not use them for
applicability.

Agent verify steps on a node receive `nodeVerification` in their context
manifest: the frozen range, contribution specs at their event-authorized
revisions, an exhaustive commit provenance index, and owned hand-pushed commits.
The dispatcher prepares these inputs once per integration cycle; leaf
verification omits them. See
[node verification context](integration-tree.md#node-verification-context)
for the complete field list, authorization rule, and failure behavior.

### Role routing for an agent verify step

An agent verify step selects `[roles.<step>]` by its **logical step name** —
the name in `[verify].steps`, not the skill it runs. This is the same rule an
agent finalize post-step follows.

<!-- config-fragment:verify-role -->
```toml
[verify]
steps = ["acceptance"]

[verify.acceptance]
kind = "agent"
skill = "verify-acceptance" # repository-authored skill

[roles.acceptance]        # the STEP name — not "verify-acceptance"
runtime = "pi"
model = "openai-codex/gpt-5.6-sol"
```

The step's configured skill name remains a deprecated alias for existing
configurations and will be removed in a future release. It is consulted only
when `[roles.<step>]` is undeclared, so the step name always wins when both are
present, and `ab dispatch` reports the alias with the step name to rename it to.

### Plan-selected steps

A plan may open with strict TOML front matter naming the complete set of
optional verification warranted by that plan:

<!-- plan-front-matter -->
```toml
+++
verifySteps = ["types", "acceptance"]
+++
```

No opening metadata selects every configured step, preserving older plans. An
explicit `verifySteps = []` selects none and is valid only when no configured
step has `always = true`. Names must be known, nonempty, unpadded, and unique.
Unknown names, duplicate names, malformed metadata, or omission of a mandatory
step make the planner's `ab done` fail before `plan.completed` is recorded.

The list is a set: its written order never reorders execution. The selected
steps are stored in `[verify].steps` order from the exact plan completion later
approved by plan review. A spec restart replaces the selection with the newly
approved plan; reconciliation reuses it.

If the approved selection later names any step absent from the cycle's pinned
configured universe, the entire selection falls back to all configured optional
steps. The kernel records one observation per cycle and plan revision naming
the unknown steps. Mandatory steps, path applicability and post-reconcile and
clean-restack policies still apply. A valid selection continues to skip
genuinely omitted optional steps. Strict validation when depositing a new plan
is unchanged.

For each step the kernel evaluates approved-plan selection first, then path
applicability. Exclusion by either mechanism records a queryable `skipped`
outcome. A selection exclusion or path miss starts no check or agent.
An `always = true` step cannot be excluded by the plan and runs regardless of
its `paths` value.

### Path applicability

Selectors are case-sensitive over Git's `/`-separated repository-relative
paths. Supported syntax is literal characters, `*`, `?`, and `**` only as a
complete path segment. The following are rejected: absolute paths, `.` or `..`
traversal segments, empty segments, NUL bytes, negation,
backslashes/escapes, character classes, brace expansion, extglobs, and `**`
embedded in another segment. Selectors and changed paths use any-match
semantics.

Immediately before a selected conditional step, the runner performs a
NUL-delimited, no-rename Git name diff from the initial branch-cut SHA to the
current `HEAD`. Adds, modifications, deletions, and both sides of a rename can
therefore make a step apply. After a completed reconcile, the refreshed base
becomes the diff base: upstream-only paths merged from the base are excluded,
while build-owned changes and conflict resolutions remain visible. A Git or
base-resolution failure is an infrastructure failure, never a permissive skip.

### Pass, fail, and skip

A passing check or agent satisfies its member of the current stage. The next
stage starts only after every member has passed or been skipped; finalize
starts after the last stage is satisfied.

By default, a failure lets the stage's other members finish before routing the
build to implement once with every failed member's report. Later stages do not
run. An agent failure requires `ab verdict fail --report <file>`; check failures
retain command output as implementation feedback. A failed cycle consumes one
unit of the `policy.maxVerifyAttempts` retry budget, regardless of how many
members failed.

If a member configured with `failFast = true` fails, unfinished siblings are
cancelled instead. Members that already reached an outcome keep it. Cancelled
members are listed as not run, with their cancellation cause, in implement's
context; cancellation does not satisfy a verification gate. See
[verification outcomes](verification.md#steps-and-outcomes) for cancellation,
escalation and recovery details.

An agent may instead use `ab verdict skip --reason <text>` when the configured
judgment genuinely does not apply. The trimmed reason must be nonblank, and no
failure report is required. Plan and path exclusions are kernel-authored skips
with deterministic reasons. Every skip satisfies only that member of the stage
and remains distinct from a pass. It does not mask another member's failure or
consume the failure retry budget; advancement still requires the whole stage
to pass or skip.

## `[finalize]` and `[finalize.<step>]`

`[finalize].steps` is an optional ordered list of post-PR actions and defaults
to `[]`. These run after the finalize agent writes the PR description and the
kernel opens the PR. Like verify, every listed name requires one matching table
and every table must be listed.

Finalize has a smaller strict union. Verify-only `paths` and `always` fields
are errors.

<!-- configuration-reference:finalize -->

#### `finalize`

**TOML key:** `finalize`

- **Type:** `table`
- **Default:** `{} (input supplied on omission)`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Ordered post-PR steps. Failures are recorded without blocking the PR. Step names use ASCII letters, digits, ., _ and -; exactly . and .. are forbidden.

**Constraints:** None beyond the input type.

#### `finalize.steps`

**TOML key:** `finalize.steps`

- **Type:** `array of string`
- **Default:** `[]`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Ordered names of the configured step tables. Names contain only ASCII letters, digits, ., _ and -, excluding "." and "..". Every listed step must have a table and every table must be listed.

**Constraints:** Each item: minimum length 1

#### `finalize.<step>`

**TOML key:** `finalize.<step>`

- **Type:** `strict table | strict table`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Named step. Select exactly one strict variant using kind; command belongs only to check, skill only to agent.

**Constraints:** None beyond the input type.

#### `finalize.<step>.kind` (kind = "check")

**TOML key:** `finalize.<step>.kind`

- **Type:** `"check"`
- **Default:** `omitted`
- **Required:** Required when kind = "check"
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Select the strict step variant. Fields from another variant are rejected.

**Constraints:** None beyond the input type.

#### `finalize.<step>.command` (kind = "check")

**TOML key:** `finalize.<step>.command`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Required when kind = "check"
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Name of an existing command in [commands]; required for check steps and forbidden for agent steps.

**Constraints:** minimum length 1

#### `finalize.<step>.kind` (kind = "agent")

**TOML key:** `finalize.<step>.kind`

- **Type:** `"agent"`
- **Default:** `omitted`
- **Required:** Required when kind = "agent"
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Select the strict step variant. Fields from another variant are rejected.

**Constraints:** None beyond the input type.

#### `finalize.<step>.skill` (kind = "agent")

**TOML key:** `finalize.<step>.skill`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Required when kind = "agent"
- **Reload:** Hot: next dispatcher action captures the accepted value. Build-owned pipeline: captured from the execution checkout each verify cycle; later base-branch edits do not replace it. Workspace provisioning applies at the next build launch. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Exact installed skill name; required for agent steps and forbidden for check steps.

**Constraints:** minimum length 1

<!-- configuration-reference:/finalize -->

<!-- config-fragment:finalize -->
```toml
[commands]
publish = "bun run publish"

[finalize]
steps = ["publish", "release-notes"]

[finalize.publish]
kind = "check"
command = "publish"

[finalize.release-notes]
kind = "agent"
skill = "ab-release-notes"
```

The logical step name selects `[roles.<step>]` for an agent post-step — the
same rule an agent verify step follows, so one convention covers both:

<!-- config-fragment:finalize-role -->
```toml
[verify]
steps = ["acceptance"]

[verify.acceptance]
kind = "agent"
skill = "verify-acceptance" # repository-authored skill

[finalize]
steps = ["release-notes"]

[finalize.release-notes]
kind = "agent"
skill = "ab-release-notes"

[roles.acceptance]              # verify STEP name — not "verify-acceptance"
runtime = "pi"

[roles.release-notes]    # finalize step name
runtime = "pi"
```

For an agent *verify* step, the step's configured skill name remains a
deprecated alias for existing configurations and will be removed in a future
release. Finalize has never had such an alias.

Both
kinds are failure-tolerant: nonzero commands, launch/execution errors, and
structured agent failures record `ok = false` plus a follow-up observation,
then the sequence continues. A post-step cannot turn an otherwise green build
red.

A content-producing step selects and commits only its intended files locally
and must leave a clean worktree. The runner proves the last published head is
an ancestor, then performs a regular non-force push through the Forge port to
extend the open PR branch. Agents never push. An unchanged `HEAD` creates and
pushes no commit. Dirty output, rewritten history, Git errors, and publication
failures become failure-tolerant follow-up observations.

## `[roles]`

An open map from a nonempty role name to four primary agent axes (runtime,
model, account, and args), one wall-clock session budget, and an ordered
alternate list. All six live fields
inherit independently. The reserved
`default` entry is required to name a runtime, is the raw base for every other
role, and is never dispatched itself. Missing it fails eagerly before any
session starts, with a copyable table and all registered runtime names.

<!-- configuration-reference:roles -->

#### `roles`

**TOML key:** `roles`

- **Type:** `table`
- **Default:** `{} (input supplied on omission)`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Named agent roles. The reserved default role provides inherited runtime axes.

**Constraints:** Entry names: nonempty

#### `roles.<name>`

**TOML key:** `roles.<name>`

- **Type:** `strict table`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Named role inheriting each omitted axis from roles.default. The default role must name a registered runtime.

**Constraints:** None beyond the input type.

#### `roles.<name>.account`

**TOML key:** `roles.<name>.account`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Named billing account; inherits independently. Claude selects the sole subscription account when omitted.

**Constraints:** minimum length 1; matches /\S/

#### `roles.<name>.runtime`

**TOML key:** `roles.<name>.runtime`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Select an agent adapter.

**Constraints:** minimum length 1; Required on roles.default by runtime resolution; other roles inherit it. Must name a registered runtime.

#### `roles.<name>.model`

**TOML key:** `roles.<name>.model`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Select the exact model. Codex uses unqualified `gpt-*`; Antigravity uses unqualified `gemini-*`, `claude-*` or `gpt-*` slugs; Pi ids are provider-qualified.

**Constraints:** minimum length 1; Omission inherits the base model, otherwise uses the selected runtime default. Must be compatible with that runtime.

#### `roles.<name>.args`

**TOML key:** `roles.<name>.args`

- **Type:** `array of string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Ordered extra CLI argv tokens applied to every phase and tool-free one-shot invocation. A supplied list replaces, rather than unions with, the inherited list.

**Constraints:** Omission inherits the base list, otherwise resolves to an empty list; an explicit list replaces it.; Each item: minimum length 1

#### `roles.<name>.extensions`

**TOML key:** `roles.<name>.extensions`

- **Type:** `array of string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Compatibility-only field. Dispatch warns for each declaring role; migrate explicit runtime options to `args`.

**Constraints:** Each item: minimum length 1

#### `roles.<name>.sessionBudgetSeconds`

**TOML key:** `roles.<name>.sessionBudgetSeconds`

- **Type:** `number`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Active-time budget for each build phase session routed through this logical role. Suspended intervals are excluded; native continuation retains the original ceiling and accumulated active time. One budget covers the primary and every alternate target.

**Constraints:** safe integer; > 0; Omission inherits roles.default.sessionBudgetSeconds, otherwise policy.sessionBudgetSeconds.

#### `roles.<name>.alternates`

**TOML key:** `roles.<name>.alternates`

- **Type:** `array of strict table`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Failure-triggered execution targets (provider failures and a runtime whose CLI is not installed). A role's list replaces the inherited list wholesale; each entry overlays that role's effective primary axes. `extensions` is accepted there only as the same deprecated no-op.

**Constraints:** Omission inherits the base alternate list, otherwise resolves to an empty list; each alternate overlays the resolved primary axes.

#### `roles.<name>.alternates[].account`

**TOML key:** `roles.<name>.alternates[].account`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Named billing account; inherits independently. Claude selects the sole subscription account when omitted.

**Constraints:** minimum length 1; matches /\S/

#### `roles.<name>.alternates[].runtime`

**TOML key:** `roles.<name>.alternates[].runtime`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Select an agent adapter.

**Constraints:** minimum length 1; Required on roles.default by runtime resolution; other roles inherit it. Must name a registered runtime.

#### `roles.<name>.alternates[].model`

**TOML key:** `roles.<name>.alternates[].model`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Select the exact model. Codex uses unqualified `gpt-*`; Antigravity uses unqualified `gemini-*`, `claude-*` or `gpt-*` slugs; Pi ids are provider-qualified.

**Constraints:** minimum length 1; Omission inherits the base model, otherwise uses the selected runtime default. Must be compatible with that runtime.

#### `roles.<name>.alternates[].args`

**TOML key:** `roles.<name>.alternates[].args`

- **Type:** `array of string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Ordered extra CLI argv tokens applied to every phase and tool-free one-shot invocation. A supplied list replaces, rather than unions with, the inherited list.

**Constraints:** Each item: minimum length 1

#### `roles.<name>.alternates[].extensions`

**TOML key:** `roles.<name>.alternates[].extensions`

- **Type:** `array of string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Compatibility-only field. Dispatch warns for each declaring role; migrate explicit runtime options to `args`.

**Constraints:** Each item: minimum length 1

<!-- configuration-reference:/roles -->

<!-- config-fragment:roles -->
```toml
[roles.default]
runtime = "claude"
args = []
alternates = [
  { runtime = "pi", model = "openai-codex/gpt-5.6-sol", args = ["--extension", "./tools/pi.js"] },
]

[roles.plan]
args = ["--effort", "high"]
alternates = [] # replace the inherited list for this role

[roles.code-review]
runtime = "pi"
model = "kimi-coding/k3"
args = ["--extension", "./tools/web-access.js"]
sessionBudgetSeconds = 7200
```

Inheritance is mechanical per field. For example, changing only a child
runtime does not discard a model inherited from `default`; the resulting exact
pair must be compatible. Autobuild never searches for a runtime that happens
to serve a configured model and never substitutes a different model to repair
an invalid pair. The only implicit fill is when neither the role nor `default`
names a model: a `claude` route selecting a Kimi Code account defaults to
`kimi-for-coding`, while every other route uses its runtime's own default. Every
alternate overlays that concrete role's effective primary runtime, model, account,
and args, then undergoes the same exact-pair validation. Model defaults are applied
after these axes are merged, so an alternate without an explicit or inherited
model uses the default for its own selected account and runtime. Each configured string is
one argv token; Autobuild does not shell-expand it. The narrow rejected set is
derived from the model and machine-readable protocol options each adapter emits:
Claude rejects `-p`/`--print`, `--output-format`, and `--model`; Codex rejects
`--json` and `--model`/`-m`; Pi rejects `--mode` and `--model`; Antigravity
rejects `-p`/`--print`/`--prompt`, `--output-format`, `--input-format`, and
`--model`. Claude and Codex
also reject a standalone `--` because Autobuild owns and appends that structural
separator immediately before their positional prompt. Claude routes with a selected
account additionally reject `--settings`, `--setting-sources`, and `--bare`
because Autobuild owns their authentication settings. Codex routes selecting a
ChatGPT subscription account additionally reject `-c`, `--config`, `--profile`,
`-p`, `--enable`, and `--disable` because Autobuild owns their provider and
configuration routing. This includes using `-c` to set reasoning effort. Routes
without an account retain the existing argument behavior. Those option spellings,
`--option=value` forms, compact documented short aliases, and the exact affected
prompt separator join the eager aggregated startup error with a
role/runtime-specific diagnostic. Antigravity also owns conversation
selection: a role argument naming `--conversation`, `--continue`/`-c`, or
`--prompt-interactive`/`-i`, including `--option=value` forms, is not an eager
startup error but fails each turn as a configuration failure before `agy`
launches. Every other option passes through without
Autobuild validation, including sandbox, approval, session, tool, skill,
thinking, extension, lifecycle, unknown options, and arguments that merely
contain two hyphens, even when they supplement another occurrence emitted by the
adapter. Unknown fields,
runtimes, and incompatible models in any indexed entry join the aggregated
eager startup error; they never first surface during an outage.

Four runtimes ship: `claude`, `codex`, `pi`, and `antigravity`; `ab plugin list`
projects all four as builtin agent runtimes, and trusted plugins may register additional
names. The `pi` runtime requires a locally installed Pi CLI version 0.84.3 or
newer and uses that installation's login and model catalog through headless RPC;
Autobuild does not install Pi. `ab init` reports a missing or older executable
as unusable, and `pi` must be logged in for every configured model. `ab models`
lists this local catalog, while `ab models --available` limits it to models with
configured credentials. Builtin and plugin runtimes use the same exact-pair
validation and event attribution. With no configured or inherited model, a Claude
route selecting a Kimi Code account uses `kimi-for-coding`. Other routes use their
runtime's declared default when present: Claude and Codex delegate to their local
CLI's selected default, while Pi declares `kimi-coding/k3`. Codex accepts unqualified `gpt-*`
ids. Antigravity accepts unqualified `gemini-*`, `claude-*` and `gpt-*` slugs,
delegates an omitted model to its local `agy` default, and declares no tool-free
one-shot. Pi ids remain provider-qualified—including the independent
`openai-codex/*` route—and `ab models [query]` looks them up. Pi always passes
`--no-extensions` to disable ambient package discovery and loads the Autobuild
bridge explicitly. Repeatable `--extension <path>` tokens in `args` supplement
that setup and expose every tool registered by that explicitly loaded extension;
without them, no user-installed extension loads. A plugin may declare
optional tool-free one-shot completion for `slug` and `upgrade`; absence keeps
each caller's existing fail-safe behavior. Role `args` apply to those one-shots
too. Effective arguments are recorded on session-start facts.

The injected Codex protocol/contract suite is deterministic and credential-free:
`bun test packages/core/src/ports/runner/codex.integration.test.ts`. An authenticated local smoke run is
opt-in:
`AB_RUN_LIVE_PORT_CONTRACTS=1 AB_CODEX_CONTRACT_MODEL=gpt-… bun test packages/core/src/ports/runner/codex.live.integration.test.ts`.

Core agent phases route by phase name (`plan`, `plan-review`, `implement`,
`code-review`, `finalize`, `reconcile`, and an optimization node's `propose`). Agent verify steps and agent
finalize post-steps both route by their logical step name. The verify step's
configured skill name remains a deprecated alias for existing configurations
and will be removed in a future release. Repository judgments use `harvest` and
`harvest-review`; each judge session of an optimization objective's judge panel
uses `judge`; `slug` and `upgrade` configure tool-free one-shot judgments.
Arbitrary additional role keys are accepted, but only a name selected by one of
these routes affects a session.

A declared key that no route requests is resolved and validated like any other,
and then never used — `ab dispatch` reports it at startup, naming the key and
the keys valid for this configuration, and reports a deprecated skill-name key
with the step name to rename it to. Both stay warnings; neither blocks a
session or changes which runtime and model run. `kind = "check"` steps start no
session and so are not a route: naming a role after one does not make it
consumed. It is reported only when that check step is its sole apparent route —
a check step named `plan` leaves `[roles.plan]` consumed by the core `plan`
phase, and nothing is reported. `[profiles.<name>.roles.<role>]` entries are
reported the same way, named by their profile table, against the profile's own
list of valid keys. A profile entry on `slug`, `upgrade`, `harvest` or
`harvest-review` counts as unconsumed, because those sessions never use a
profile.

Resolver construction validates `default`, every declared role, and every
alternate eagerly and aggregates all unknown-runtime and incompatible-model
problems. Unknown-runtime diagnostics list every builtin and materialized
plugin runtime. A deliberately different reviewer model is valid and often
useful; mixed models are not a configuration inconsistency.

Each session attempt starts with its role's primary. Overload, rate limits, 5xx,
timeout, transport, unknown provider failures, and quota/usage/billing
exhaustion try alternates in declaration order inside that same phase attempt.
Authentication, permission, and local runtime-configuration failures do not, with one exception: a runtime whose CLI executable is not installed is skipped like any other eligible failure, so the phase runs on the first declared target whose CLI is present. An unsupported installed version is still a stopping configuration failure. If no target's CLI is installed, the chain ends in one non-retried `configuration` failure carrying the last target's missing-CLI message. The remote provisioning preflight stays fail-closed: a missing runtime there is a provisioning defect.
Each target gets a separate session and transcript; a continuation that moves
to another target starts fresh from durable context and cannot inherit the
failed provider's conversation. Selection is not sticky: the next phase, next
review-loop continuation, and next attempt begin at the primary again.

Trying alternates does not consume additional phase attempts. Only an exhausted
or non-eligible chain writes `phase.failed`; its final failure controls retry
policy, so final quota/usage/billing exhaustion parks immediately while a final
availability failure consumes one existing bounded attempt. `session.started`
records each selected runtime/model and substitution cause, and an exhausted
failure records every tried target and verbatim error for policy escalation.
The chain applies to core phases, agent verify/finalize steps, Harvest, and
the judge sessions of a judge panel. A judge's alternate runs in the same judge
root and order; its start is `panel.judge-started` rather than
`session.started`, and only the chain's last failure counts toward the judge.
Tool-free one-shot completions such as slug and upgrade use only the primary.

For build sessions, the kernel starts the captured role budget after the durable
`session.started` event. Expiry aborts and ends the session best-effort, drops
producer continuation state, and records `phase.failed` with
`phase session budget expired after <seconds> seconds`. It does not select an
alternate because it is kernel policy, not a provider failure. The ordinary
phase-attempt guard retries from the primary and raises an answerable policy
escalation when exhausted. Operator cancellation does not disable the captured
deadline: a cooperative adapter still returns promptly, while an adapter that
ignores cancellation is released when the deadline arrives. If your agent aborts
arrived first, that release stays an abort control outcome, starts no alternate,
and records no `phase.failed`. A typed terminal deposited before either boundary
remains authoritative. Agent finalize post-step expiry instead records that
failure-tolerant step as `ok = false` and files its follow-up observation.
Harvest sessions and direct verify/finalize check commands are not covered by
this setting.

## `[profiles]`

`[roles]` applies to every build. A profile lets one ticket's build use
different role settings without touching the roles every other build reads.
Each `[profiles.<name>]` names one ticket `label` and overrides only the role
fields it declares:

<!-- config-fragment:profiles -->
```toml
[profiles.deep]
label = "deep"

[profiles.deep.roles.plan-review]
model = "claude-opus-5-5"

[profiles.deep.roles.implement]
args = ["--effort", "high"]
```

A ticket labelled `deep` builds with those two overrides; every other field and
role comes from `[roles.<role>]`, then `[roles.default]`, exactly as without the
profile. An entry may name any role, including agent verify and finalize step
names and roles `[roles]` does not declare, and accepts the `[roles.<role>]`
fields. A declared `alternates` list, including `[]`, replaces the inherited
list. An entry named `default` is refused.

Labels match case-insensitively after trimming. The dispatcher fixes a build's
profile when it claims the ticket and records it on the build; relabelling
later has no effect. A ready ticket carrying two profiles' labels is not
claimed and appears in the scan's ticket diagnostics (`ab repository status`)
until it carries at most one. The profile's contents are read at every session
boundary, so an edit reaches the builds that selected it at their next
session. If a reload removes the profile, those builds continue on the
repository roles and `ab build status` reports the profile as no longer
configured. Duplicate labels, a blank label, and an entry whose effective
runtime, model, args or account is invalid are refused at load, by
`ab init --validate`, and on live reload. Judge sessions are build sessions, so
the build's profile applies to them. Sessions outside a build (`slug`,
`upgrade`, `harvest`, `harvest-review`) never use a profile. As for
`[roles]`, `ab dispatch` warns at startup for a profile entry nothing requests,
a deprecated skill-name key, or deprecated `extensions`, naming the
`[profiles.<name>.roles.<role>]` table to change.

<!-- configuration-reference:profiles -->

#### `profiles`

**TOML key:** `profiles`

- **Type:** `table`
- **Default:** `{} (input supplied on omission)`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Named role profiles selected by ticket label. A profile overrides only the role fields it declares, for the builds that selected it.

**Constraints:** Entry names: nonempty

#### `profiles.<name>`

**TOML key:** `profiles.<name>`

- **Type:** `strict table`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Named role profile. The build's profile is fixed when its ticket is claimed; the profile's contents are read at each session boundary.

**Constraints:** None beyond the input type.

#### `profiles.<name>.label`

**TOML key:** `profiles.<name>.label`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Ticket label that selects this profile, matched case-insensitively after trimming. A ticket carrying two profiles' labels is not claimed.

**Constraints:** Nonblank; unique across profiles after trimming and case folding.

#### `profiles.<name>.roles`

**TOML key:** `profiles.<name>.roles`

- **Type:** `table`
- **Default:** `{} (input supplied on omission)`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Role entries this profile overrides. Any role name is accepted except the reserved default.

**Constraints:** An entry named default is refused; Entry names: nonempty

#### `profiles.<name>.roles.<name>`

**TOML key:** `profiles.<name>.roles.<name>`

- **Type:** `strict table`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Role override for builds whose ticket carries the profile's label. Omitted fields inherit `[roles.<role>]`, then `[roles.default]`; a declared alternates list, including [], replaces the inherited list.

**Constraints:** None beyond the input type.

#### `profiles.<name>.roles.<name>.account`

**TOML key:** `profiles.<name>.roles.<name>.account`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Named billing account; inherits independently. Claude selects the sole subscription account when omitted.

**Constraints:** minimum length 1; matches /\S/

#### `profiles.<name>.roles.<name>.runtime`

**TOML key:** `profiles.<name>.roles.<name>.runtime`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Select an agent adapter.

**Constraints:** minimum length 1; Required on roles.default by runtime resolution; other roles inherit it. Must name a registered runtime.

#### `profiles.<name>.roles.<name>.model`

**TOML key:** `profiles.<name>.roles.<name>.model`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Select the exact model. Codex uses unqualified `gpt-*`; Antigravity uses unqualified `gemini-*`, `claude-*` or `gpt-*` slugs; Pi ids are provider-qualified.

**Constraints:** minimum length 1; Omission inherits the base model, otherwise uses the selected runtime default. Must be compatible with that runtime.

#### `profiles.<name>.roles.<name>.args`

**TOML key:** `profiles.<name>.roles.<name>.args`

- **Type:** `array of string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Ordered extra CLI argv tokens applied to every phase and tool-free one-shot invocation. A supplied list replaces, rather than unions with, the inherited list.

**Constraints:** Omission inherits the base list, otherwise resolves to an empty list; an explicit list replaces it.; Each item: minimum length 1

#### `profiles.<name>.roles.<name>.extensions`

**TOML key:** `profiles.<name>.roles.<name>.extensions`

- **Type:** `array of string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Compatibility-only field. Dispatch warns for each declaring role; migrate explicit runtime options to `args`.

**Constraints:** Each item: minimum length 1

#### `profiles.<name>.roles.<name>.sessionBudgetSeconds`

**TOML key:** `profiles.<name>.roles.<name>.sessionBudgetSeconds`

- **Type:** `number`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Active-time budget for each build phase session routed through this role in a profiled build. Suspended intervals are excluded; native continuation retains the original ceiling and accumulated active time. One budget covers the primary and every alternate target.

**Constraints:** safe integer; > 0; Omission inherits roles.<role>.sessionBudgetSeconds, then roles.default.sessionBudgetSeconds, otherwise policy.sessionBudgetSeconds.

#### `profiles.<name>.roles.<name>.alternates`

**TOML key:** `profiles.<name>.roles.<name>.alternates`

- **Type:** `array of strict table`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Failure-triggered execution targets (provider failures and a runtime whose CLI is not installed). A role's list replaces the inherited list wholesale; each entry overlays that role's effective primary axes. `extensions` is accepted there only as the same deprecated no-op.

**Constraints:** Omission inherits the base alternate list, otherwise resolves to an empty list; each alternate overlays the resolved primary axes.

#### `profiles.<name>.roles.<name>.alternates[].account`

**TOML key:** `profiles.<name>.roles.<name>.alternates[].account`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Named billing account; inherits independently. Claude selects the sole subscription account when omitted.

**Constraints:** minimum length 1; matches /\S/

#### `profiles.<name>.roles.<name>.alternates[].runtime`

**TOML key:** `profiles.<name>.roles.<name>.alternates[].runtime`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Select an agent adapter.

**Constraints:** minimum length 1; Required on roles.default by runtime resolution; other roles inherit it. Must name a registered runtime.

#### `profiles.<name>.roles.<name>.alternates[].model`

**TOML key:** `profiles.<name>.roles.<name>.alternates[].model`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Select the exact model. Codex uses unqualified `gpt-*`; Antigravity uses unqualified `gemini-*`, `claude-*` or `gpt-*` slugs; Pi ids are provider-qualified.

**Constraints:** minimum length 1; Omission inherits the base model, otherwise uses the selected runtime default. Must be compatible with that runtime.

#### `profiles.<name>.roles.<name>.alternates[].args`

**TOML key:** `profiles.<name>.roles.<name>.alternates[].args`

- **Type:** `array of string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Ordered extra CLI argv tokens applied to every phase and tool-free one-shot invocation. A supplied list replaces, rather than unions with, the inherited list.

**Constraints:** Each item: minimum length 1

#### `profiles.<name>.roles.<name>.alternates[].extensions`

**TOML key:** `profiles.<name>.roles.<name>.alternates[].extensions`

- **Type:** `array of string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Compatibility-only field. Dispatch warns for each declaring role; migrate explicit runtime options to `args`.

**Constraints:** Each item: minimum length 1

<!-- configuration-reference:/profiles -->

## `[policy]`

Optional. Every field receives its own default unless noted. All are positive
integers except `harvestMaxDrift`, which is nonnegative so zero can disable that
trigger, and the open-PR backpressure keys: `maxOpenPrs` has no default (unset
disables backpressure), `resumeOpenPrs` is a nonnegative integer that defaults
to `maxOpenPrs - 1` and may not exceed it, and `excludeHeldOpenPrs` is a boolean
that defaults to `false`.

While open unmerged root PRs (leaves and integration nodes; not children of a
node) reach `maxOpenPrs`, the dispatcher makes no new ordinary ready-queue
claim of a `high`, `normal` or `low` ticket until the count drops to `resumeOpenPrs`. Reaching `maxOpenPrs` takes
precedence: when `resumeOpenPrs` equals `maxOpenPrs`, intake stays paused at
that count and resumes once the count falls below it. Urgent claims, in-flight
builds, reconciles and landings continue; capacity is unchanged. Every `ab start`
(`tickets.start`) tier bypasses backpressure for its one ticket, still subject to
capacity and repository pause. `ab repository
status` reports the state as `capacity.backpressure`.

<!-- configuration-reference:policy -->

#### `policy`

**TOML key:** `policy`

- **Type:** `strict table`
- **Default:** `{} (input supplied on omission; nested defaults apply)`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Lifecycle budgets, retries, convergence and harvest limits.

**Constraints:** None beyond the input type.

#### `policy.upgradeDrainSeconds`

**TOML key:** `policy.upgradeDrainSeconds`

- **Type:** `number`
- **Default:** `900`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Deadline for a retiring generation, relative to handoff start; hot-reloaded during drain.

**Constraints:** safe integer; > 0

#### `policy.dispatchLeaseTimeoutSeconds`

**TOML key:** `policy.dispatchLeaseTimeoutSeconds`

- **Type:** `number`
- **Default:** `60`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** How long the repository dispatch lease survives without renewal. A dispatcher that stalls longer reclaims it on waking unless another run took it; a standby takes over a dead holder within this bound. A change takes effect at the dispatcher's next tick.

**Constraints:** safe integer; > 0; Must be greater than `dispatchLeaseRenewalSeconds`.

#### `policy.dispatchLeaseRenewalSeconds`

**TOML key:** `policy.dispatchLeaseRenewalSeconds`

- **Type:** `number`
- **Default:** `20`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Interval between repository dispatch lease renewals; adopted together with the timeout.

**Constraints:** safe integer; > 0; Must be less than `dispatchLeaseTimeoutSeconds`.

#### `policy.sessionBudgetSeconds`

**TOML key:** `policy.sessionBudgetSeconds`

- **Type:** `number`
- **Default:** `3600`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Active-time bound for each build agent session unless its logical role overrides it. Native continuation retains the original ceiling; suspension does not consume it.

**Constraints:** safe integer; > 0

#### `policy.stallRounds`

**TOML key:** `policy.stallRounds`

- **Type:** `number`
- **Default:** `3`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Escalate when the same review finding survives this many rounds.

**Constraints:** safe integer; > 0

#### `policy.maxVerifyAttempts`

**TOML key:** `policy.maxVerifyAttempts`

- **Type:** `number`
- **Default:** `3`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Bound failure-driven verify → implement retry cycles.

**Constraints:** safe integer; > 0

#### `policy.maxDispatchAttempts`

**TOML key:** `policy.maxDispatchAttempts`

- **Type:** `number`
- **Default:** `3`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Bound consecutive dispatch failures before a setup-targeted `dispatch-failure-limit` escalation.

**Constraints:** safe integer; > 0

#### `policy.maxSetupAttempts`

**TOML key:** `policy.maxSetupAttempts`

- **Type:** `number`
- **Default:** `3`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Bound consecutive workspace setup failures before a setup-targeted policy escalation.

**Constraints:** safe integer; > 0

#### `policy.maxInfrastructureAttempts`

**TOML key:** `policy.maxInfrastructureAttempts`

- **Type:** `number`
- **Default:** `3`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Bound consecutive provision/start/wait/cleanup failures before a setup-targeted policy escalation; a `retry` answer from your operator agent or you re-arms this budget. Provisioning abandoned at a recorded dispatcher teardown never consumes it.

**Constraints:** safe integer; > 0

#### `policy.maxReconcileAttempts`

**TOML key:** `policy.maxReconcileAttempts`

- **Type:** `number`
- **Default:** `3`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Bound completed reconciles that leave the PR conflicted against an unchanged authoritative base. Moving-base races do not consume the bound.

**Constraints:** safe integer; > 0

#### `policy.maxReviewRounds`

**TOML key:** `policy.maxReviewRounds`

- **Type:** `number`
- **Default:** `6`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Default bound for each plan/review and implement/review convergence loop. Your agent may replace it for one parked build loop and current spec revision with `ab answer --review-round-ceiling`; other builds are unaffected.

**Constraints:** safe integer; > 0

#### `policy.harvestThreshold`

**TOML key:** `policy.harvestThreshold`

- **Type:** `number`
- **Default:** `5`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** New unclaimed observation occurrences needed to start one harvest run.

**Constraints:** safe integer; > 0

#### `policy.janitorFailureAttentionSeconds`

**TOML key:** `policy.janitorFailureAttentionSeconds`

- **Type:** `number`
- **Default:** `600`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Consecutive janitor failure duration before build attention.

**Constraints:** safe integer; > 0

#### `policy.janitorFailureEscalationSeconds`

**TOML key:** `policy.janitorFailureEscalationSeconds`

- **Type:** `number`
- **Default:** `3600`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Consecutive janitor failure duration before the build raises one escalation; the janitor keeps retrying.

**Constraints:** safe integer; > 0

#### `policy.nodeIdleAfterSeconds`

**TOML key:** `policy.nodeIdleAfterSeconds`

- **Type:** `number`
- **Default:** `600`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Quiet period before opened integration nodes enter idle polling.

**Constraints:** safe integer; > 0

#### `policy.nodeIdlePollSeconds`

**TOML key:** `policy.nodeIdlePollSeconds`

- **Type:** `number`
- **Default:** `120`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Interval between idle node checks; durable activity wakes the next tick.

**Constraints:** safe integer; > 0

#### `policy.janitorBackoffMaxSeconds`

**TOML key:** `policy.janitorBackoffMaxSeconds`

- **Type:** `number`
- **Default:** `300`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Cap on exponential janitor retry delay, starting at 30 seconds.

**Constraints:** safe integer; > 0

#### `policy.dispatchBackstopSeconds`

**TOML key:** `policy.dispatchBackstopSeconds`

- **Type:** `number`
- **Default:** `3600`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Longest a work build goes without a janitor visit when nothing wakes it or makes it due; the dispatcher sweeps every work build from digests once per interval.

**Constraints:** safe integer; > 0

#### `policy.forgeSafetyPollSeconds`

**TOML key:** `policy.forgeSafetyPollSeconds`

- **Type:** `number`
- **Default:** `600`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Interval between forge safety polls of a build that waits on the forge, while the repository's GitHub webhook delivery is verified. Unverified, degraded or non-GitHub delivery polls every pass.

**Constraints:** safe integer; > 0

#### `policy.harvestMaxDrift`

**TOML key:** `policy.harvestMaxDrift`

- **Type:** `number`
- **Default:** `3`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Other builds merged after the oldest unclaimed observation needed to start a run; `0` disables drift.

**Constraints:** safe integer; ≥ 0

#### `policy.maxOpenPrs`

**TOML key:** `policy.maxOpenPrs`

- **Type:** `number`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Open unmerged root build PRs (leaves and integration nodes) at which the dispatcher stops ordinary ready-queue claims of `high`, `normal` and `low` tickets. In-flight work, reconciles, landings, `urgent` claims and every `ab start` (`tickets.start`) request continue, subject to capacity and repository pause. Unset disables open-PR backpressure.

**Constraints:** safe integer; > 0

#### `policy.resumeOpenPrs`

**TOML key:** `policy.resumeOpenPrs`

- **Type:** `number`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Open root PR count at or below which paused high, normal and low intake resumes; defaults to `maxOpenPrs - 1`. Reaching `maxOpenPrs` takes precedence, so when this equals `maxOpenPrs` intake stays paused at that count and resumes once the count falls below `maxOpenPrs`. Inert without `maxOpenPrs`.

**Constraints:** safe integer; ≥ 0; Must not exceed `maxOpenPrs`.

#### `policy.excludeHeldOpenPrs`

**TOML key:** `policy.excludeHeldOpenPrs`

- **Type:** `boolean`
- **Default:** `false`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Leave PRs whose active landing command is `hold` out of the open-PR backpressure count. Inert without `maxOpenPrs`.

**Constraints:** None beyond the input type.

<!-- configuration-reference:/policy -->

Dispatch failures share a `[policy].maxDispatchAttempts` budget (default 3) across
create, workspace, spec, comment, and launch stages. Exhaustion raises one
`dispatch-failure-limit` policy escalation naming the latest stage and error,
and parks dispatch until answered. Both bare `ab answer <slug>` retries and
text guidance grant a fresh budget; abort does not. Confirmed runner attachment
clears the streak. Recovery-provider workspace failures belong exclusively to
the infrastructure budget. Exhaustion is repaired from durable facts on restart
before further dispatch work.

The dispatcher also applies a fixed, non-configurable limit of three consecutive
executions that complete normally with exit code zero and no durable build
progress. Execution start/end, runner attachment and workspace lifecycle
bookkeeping do not count as progress. Pipeline, session, spec, publication/PR,
observation and acknowledged operator facts reset the streak; infrastructure,
budget and provider failures do not consume the allowance and retain their own
retry limits. Before a fourth actionable launch, the dispatcher raises one
setup-targeted `execution-no-progress` policy escalation naming the count and
the next action it expected the runner to take. Waiting, paused and terminal
builds are left parked, and pending operator commands remain executable.
Answering that escalation with guidance or a bare `ab answer <slug>` retry grants
three fresh executions. The guard is derived from durable facts, including on
supervisor restart, and uses the ordinary watch, dashboard and operator API
attention paths.

For each repeat conflict, Autobuild compares the base merged by the most recent
completed reconcile with a fresh authoritative base snapshot. An advanced base
proves the attempt lost a race and permits another reconcile regardless of the
attempt high-water. An unchanged base consumes `maxReconcileAttempts` and
escalates when the bound is exhausted. Every current policy escalation carries
a closed `policyCause`; reconcile no-progress uses `reconcile-no-progress`,
while `round` remains occurrence scope. Answering a runner-failure cause re-arms
only its matching phase and round. The phase-level `verify-failure-limit` cause
explicitly re-arms all rounds for its verify target, while
`reconcile-no-progress` and the setup-only cause reset no phase-runner failures.
The closed cause map forces every future policy condition to choose one of these
semantics instead of inheriting behavior from a missing `round`. Runner failures
while checking progress or refreshing the base therefore remain counted after a
roundless no-progress answer. If the unchanged-base bound is already exhausted,
Autobuild raises the matching no-progress escalation before starting another
reconcile. Cause-less historical raises retain their former round-shaped reset
behavior, and roundless policy/reconcile raises retain their former no-progress
meaning, on replay without migration. Post-reconcile verification still runs in
full and remains independently bounded by `maxVerifyAttempts`.

Harvest is driven by repository pressure during dispatcher ticks, not a wall
clock, and is independent of build `capacity`. A run starts when observation
count reaches `harvestThreshold` **or** drift reaches `harvestMaxDrift`. Drift
uses the oldest unclaimed observation, counts only later same-repository
`pr.merged` facts from other builds, and ignores aborted and closed-unmerged
builds. Whichever trigger fires, Harvest claims the complete current
accumulation and records `count`, `drift`, or `both` on the durable start fact.
Unclaimed observation pressure is not shown in the dashboard header, which
reads `triage <count> | queue <depth> | active <current>/<limit>`. A running or
paused Harvest row shows its run's observations, and `ab harvest status`
reports Harvest state. Neither `policy.harvestThreshold` nor
`policy.harvestMaxDrift` is displayed in the header. The fixed per-run recovery budget is an implementation
invariant, not an additional configuration field.

The repository dispatch lease is configured by
`policy.dispatchLeaseTimeoutSeconds` (default 60) and
`policy.dispatchLeaseRenewalSeconds` (default 20). The renewal interval must be
less than the timeout; configuration that breaks this is refused when it loads.
A dispatcher adopts a changed pair at its next tick. A dispatcher that stalls
longer than the timeout reclaims its lease on waking unless another dispatcher
took it, and a standby takes over from a dead holder within the timeout.

## `[tickets]`

### Ticket kind and target metadata

`kind` and `target` are fields on individual tickets, not `[tickets]` TOML keys.
`kind` defaults to `work`; `node` creates a finite integration point. Omitted
`target` means the configured `baseBranch` root. A target must be a same-source
node ticket id. `ab ticket update <id> --target <node-id>` changes it;
`--no-target` clears it and `--kind work` resets kind. Omitted update fields
preserve values. Claimed work targets cannot change: abort and re-dispatch.
Open nodes can reparent under the guarded protocol, revoking merge consent.

File tickets persist the fields in frontmatter; hosted tickets store them with
project-scoped transactional validation. Linear maps kind to the exact `node`
label and target to a parent carrying that label. Ordinary grouping parents do
not impose targets; explicit clear removes the parent relation. Node demotion
with targeting children and cycles are refused regardless of child state.
GitHub also maps kind to the exact `node` label, and target to the sub-issue
relation with a node's issue; other parents are grouping and stay untouched.
See [integration trees](integration-tree.md) for admission, lifecycle and commands.

### Source configuration

To move an existing project between sources, follow the
[ticket migration procedure](ticket-migration.md).

Required in practice: `readyState` deliberately has no default, so omitting the
table fails at `tickets.readyState` rather than allowing tickets from every
state. Within a present table, `source` is required; `hosted` and `github` default `readyState` to `ready`; `file`, `linear` and plugin sources require it.

<!-- configuration-reference:tickets -->

#### `tickets`

**TOML key:** `tickets`

- **Type:** `strict table`
- **Default:** `{"source":"file"} (input supplied on omission; nested defaults apply)`
- **Required:** Optional
- **Reload:** Mixed: see individual fields for dispatcher reload behavior. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Ticket source and lifecycle vocabulary. Omitting the table supplies source=file but still requires readyState.

**Constraints:** readyState is required except for hosted and github, whose omitted value resolves to ready. url is forbidden for file, linear and github; hosted URLs must be absolute HTTPS (loopback HTTP allowed), without credentials, query or fragment, and are normalized.

#### `tickets.url`

**TOML key:** `tickets.url`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Ticket service independent of [store] url and AB_STORE. Required with local builds.

**Constraints:** Forbidden for file, linear and github. Hosted omission uses the selected remote BuildStore URL; with a local BuildStore an explicit hosted URL is required.

#### `tickets.source`

**TOML key:** `tickets.source`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Select the ticket adapter after configured plugins load.

**Constraints:** [tickets].source must be a nonblank builtin or plugin ticket source name

#### `tickets.readyLabels`

**TOML key:** `tickets.readyLabels`

- **Type:** `array of string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Require every listed label in addition to the state gate.

**Constraints:** Omission uses source readiness defaults (Linear and GitHub: autobuild label; file: none). Explicit [] disables label gating.; Each item: minimum length 1

#### `tickets.readyState`

**TOML key:** `tickets.readyState`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Required unless source = "hosted" or "github"; omission there resolves to "ready". GitHub states are `autobuild:<state>` labels.
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** The one workflow state eligible for dispatch.

**Constraints:** [tickets].readyState must not be blank — name the one workflow state a ticket must sit in to be dispatched (e.g. "ready").

#### `tickets.readyAssignee`

**TOML key:** `tickets.readyAssignee`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Require the ticket to be assigned to one user, in addition to the state and label gates.

**Constraints:** [tickets].readyAssignee must be a nonblank value with no surrounding whitespace; Allowed for sources that can filter by assignee: linear ("me" or an email), github ("me" or a GitHub username, including managed-user logins such as mona_acme), and plugin sources that declare readyAssignee. Refused for file and hosted.

#### `tickets.createAssignee`

**TOML key:** `tickets.createAssignee`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Assign every ticket Autobuild creates (`ab ticket create`, operator `tickets.create`, harvest proposals) to one user unless the create names its own assignees.

**Constraints:** [tickets].createAssignee must be a nonblank value with no surrounding whitespace; Allowed for github ("me" or a GitHub username) and plugin sources that declare assignees. Refused for file, hosted and linear.

#### `tickets.createLabels`

**TOML key:** `tickets.createLabels`

- **Type:** `array of string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Add these labels to every ticket Autobuild creates (`ab ticket create`, operator `tickets.create`, harvest proposals, optimization attempts), unioned with any labels the create names.

**Constraints:** Omission or [] adds none. Refused on github for `autobuild:<state>` and `autobuild-link:` labels and `node`, and on linear for `node`. On hosted, the ticket service must support createLabels in the published ticket policy. Ordinary labels: a name also in readyLabels, or covered by the github/linear default ["autobuild"], makes every Autobuild-filed ticket pass the label gate. `ab ticket import` never applies them.; Each item: [tickets].createLabels entries must be nonblank label names with no surrounding whitespace

#### `tickets.teamKey`

**TOML key:** `tickets.teamKey`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Required for linear and hosted; forbidden for file and github; optional for plugins.
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Backend team key such as `"ENG"`, or an existing plugin config field.

**Constraints:** minimum length 1

#### `tickets.claimedState`

**TOML key:** `tickets.claimedState`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Workflow state entered when a ticket is claimed.

**Constraints:** minimum length 1; state must be nonblank; Forbidden for file. Resolution uses In Progress for direct Linear, doing for hosted and github.

#### `tickets.doneState`

**TOML key:** `tickets.doneState`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Project completion state and merged-ticket transition.

**Constraints:** minimum length 1; state must be nonblank; Hosted and github resolution uses done when omitted. A github ticket is done when its issue is closed as completed.

#### `tickets.createState`

**TOML key:** `tickets.createState`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Default state for newly created tickets when `ab ticket create` omits `--state`.

**Constraints:** minimum length 1; state must be nonblank; Omission uses the source creation state (Linear team default; file Triage; github triage).

#### `tickets.triageState`

**TOML key:** `tickets.triageState`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** State used for spec-gate bounces, aborts (unless `ab abort --to ready` with a ticket that meets the spec standard), and closed-unmerged PRs. An optimization attempt never returns here: an abort or closed PR settles it `aborted` and moves its ticket to rejectedState.

**Constraints:** minimum length 1; state must be nonblank; Omission resolves to Backlog for Linear, triage for hosted and github, Triage for file/plugin sources.

#### `tickets.proposalState`

**TOML key:** `tickets.proposalState`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** State harvest files its synthesized proposals into. Setting it to `readyState` waives the human grooming gate, not dependency eligibility.

**Constraints:** minimum length 1; state must be nonblank; Omission uses the resolved triageState.

#### `tickets.backlogState`

**TOML key:** `tickets.backlogState`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** State that holds deliberately deferred work (the backlog role). Optional and recommended; unset means the role does not exist.

**Constraints:** minimum length 1; state must be nonblank; Optional for every source, no default; `ab init` writes it for new configurations. Must differ from the ready, claimed, done, triage and proposal states and from rejectedState (case-insensitive).

#### `tickets.rejectedState`

**TOML key:** `tickets.rejectedState`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** State that holds considered-and-declined work (the rejected role). A rejected ticket never resolves a blocker and never keeps a node incomplete. Optional and recommended; an optimization node requires it and is refused at dispatch without it, and the dispatcher moves each attempt that settles no-improvement, declined, stopped or aborted into it.

**Constraints:** minimum length 1; state must be nonblank; Optional for every source, no default, but required to open an optimization node; `ab init` writes it for new configurations. On github it maps to an issue closed as not planned. Must differ from the ready, claimed, done, triage and proposal states and from backlogState (case-insensitive).

#### `tickets.dir`

**TOML key:** `tickets.dir`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Root containing file-source state directories, or an existing plugin config field. Relative file paths resolve from the repository.

**Constraints:** minimum length 1; Forbidden for linear, hosted and github. File omission resolves to the selected local state root tickets directory; plugin omission remains omitted.

<!-- configuration-reference:/tickets -->

`readyAssignee` narrows readiness to tickets assigned to one user, so one
committed `readyAssignee = "me"` makes each person's local dispatcher take only
the work assigned to them. It is a ticket-source capability: `linear`, `github`
and plugin sources that declare it accept it, each with its own value forms.

- **Linear:** `"me"` is the user who owns `LINEAR_API_KEY`; an email names a
  specific user, for a shared or bot key.
- **GitHub:** `"me"` is the login that owns the GitHub credential the source
  authenticates with; a GitHub username, including an Enterprise Managed User
  login such as `mona_acme`, names a specific user. An issue with several
  assignees is ready when the user is any one of them.

The gate is conjunctive with `readyState` and `readyLabels`, and a ticket with
no assignee is never ready while it is set; the GitHub source reports such ready
issues in the ticket diagnostics. It applies to every ready surface
(dispatch, the queued count, and `ab ticket list` without filters); blockers
still prevent claim. A blank value, or one outside the source's forms, fails
validation. `file`, `hosted` and plugin sources that don't declare the
capability refuse it: startup and `ab init --validate` fail with an error that
names the source. `ab init --validate` prints the user the gate resolves to
and fails when it names nobody: a Linear email that matches no workspace user,
a GitHub `"me"` whose credential has no user (a GitHub App installation
token), or a GitHub user who can't be assigned issues in the repository. The
field reloads without a restart; a reload that names it for a source without
the capability, or a GitHub `"me"` the startup credential couldn't resolve, is
rejected and the previous configuration stays active.

When `readyLabels` is absent, direct Linear and GitHub use `["autobuild"]`; hosted, file,
and plugin sources use `[]`, meaning no host-imposed label gate. An explicit value always
wins. A nonempty list is
conjunctive: every configured label must be present. `readyState` is
independent of labels: it is required except for hosted and GitHub, which
default it to `ready`. Linear compares state and label names exactly
and case-sensitively. The file source matches state names case-insensitively against the directories
under the tracker root: the four lifecycle directories (`triage/`, `ready/`,
`doing/`, `done/`, always present) plus any directory the repository adds, such
as `needs-design/`. A name matching no directory is an error listing those that
exist, so creating a state stays an explicit act: `ab ticket state create <name>
[--about <text>]` makes one, and `ab ticket states` lists every state with its
roles, ticket count, and purpose. A purpose is stored as a one-line `.about` file
inside the state directory, so it travels with a git-tracked `dir` and is never
read as a ticket. `createState`, `readyState`,
`triageState`, and `proposalState` may each name any existing directory;
`ab ticket list` with no filter still lists only `readyState`.

`backlogState` and `rejectedState` map the optional backlog and rejected
lifecycle roles: deliberately deferred work, and work that was considered and
declined. Both are recommended, and `ab init` writes `backlogState = "backlog"`
and `rejectedState = "rejected"` into new file configurations. Neither has a
default: an unset key means the role does not exist, and a state that only
shares its name is an ordinary custom state. `ab ticket move <id> --role
backlog` (or `rejected`, `triage`, `ready`) moves a ticket by role; a role the
repository has not configured is refused with the key to set, and a source that
creates states creates the role state on first use. The dispatcher never claims
from, moves into, or files proposals into either state, with one exception: an
optimization attempt that settles `no-improvement`, `declined`, `stopped` or
`aborted` (including an operator abort) moves to the rejected role instead of
triage. An `accepted` attempt, or a merged attempt an operator released as
`merged-unmeasured`, stays done. A rejected ticket never
resolves a blocker, even where the source natively counts it complete (a Linear
`Canceled` state mapped to rejected), and a rejected node child no longer keeps
its node incomplete. Moving the ticket out of the state restores ordinary
behavior. An [optimization node](optimization-nodes.md) needs the rejected role for
the attempts it rejects, so it requires `rejectedState`, with no inferred
default: without it the dispatcher refuses to open the node and returns the
ticket to triage. Ordinary nodes and
work tickets never require it.

Source-specific validation is strict:

- Linear and hosted require `teamKey` and reject `dir`.
- File rejects `teamKey` and `claimedState`; `dir` is optional.
- `createState`, `triageState`, and `proposalState` are valid for every source,
  but the named state must exist in that provider when used.
- `backlogState` and `rejectedState` are valid for every source. Neither may
  name the same state, case-insensitively, as the ready, claimed, done, triage
  or proposal role, or as each other; startup, reload and `ab init --validate`
  refuse such a configuration, naming both roles. `ab init --validate` prints a
  note when either is unset, and warns when a configured one names no state in
  a source that cannot create it.
- Plugin sources receive the existing fields in this table unchanged and own
  any additional semantic validation. No untyped plugin-options table exists.

Hosted states are durable service data scoped to a project. `ab ticket states`
lists role-holding states in workflow order (triage, create, proposal, backlog,
ready, claimed, done, rejected), then the rest, with counts and optional purposes. `ab ticket state create <name> [--about <text>]`
adds a state using the file source's lowercase name grammar. Hosted duplicates
in any letter case are refused; file creation remains idempotent. Configured
names always exist, preserve their spelling, and remain custom states after
removal from config. Any existing state supports ticket create, move, and list;
unknown names report the available states. Purposes must be one nonblank line.

For Linear, omitting `createState` lets the team's default state apply. For the
file source it defaults to `Triage`. A caller may override that default for one
create with `ab ticket create --state <state>`; the value is passed unchanged to
the selected source, which owns its workflow vocabulary and rejects unknown
states before creating anything. An omitted Linear `triageState` uses `Backlog`,
because every team has it while the optional Linear triage feature may be
disabled. The file source uses `Triage`.

`proposalState` names the one state observation harvest files proposals into,
and defaults to the resolved `triageState` — proposals wait for a human, which
is the grooming gate the pipeline is built around. Naming `readyState` here
waives that gate for this repository: every proposal the harvest loop approves
enters the ordinary dispatch eligibility checks without being read, protected
by that loop's own review and by the spec gate at dispatch. The producer and
reviewer see scan-time existence and resolution for every distinct ticket that
originated a claimed observation. Approved creates may carry evidence-backed
source-local `blockedBy` ids for other prerequisites. Immediately before create,
harvest refreshes declared ids and matching-source origins through the selected
TicketSource. Unknown declared ids fail; missing or resolved origins are dropped;
still-unresolved origins are deduplicated into `blockedBy` automatically.
Harvest status and the filing report distinguish declared blockers from those
derived from originating tickets. An unresolved harvested blocker still
prevents claim until the source reports completion or the relationship is
deliberately removed. It is a separate field precisely so
the waiver stays narrow. Redirecting `triageState` instead would also send
spec-gate bounces, aborts, and closed-unmerged PRs into the ready state, where
a bounced ticket is reclaimed and bounced again on every tick.

The default file directory follows a selected local `AB_STORE` root and writes
its own self-excluding `.gitignore`. An explicitly configured `dir` belongs to
the repository owner and is not automatically ignored.

<!-- config-fragment:linear-tickets -->
```toml
[tickets]
source = "linear"
teamKey = "ENG"
readyState = "Todo"
readyLabels = ["autobuild"]
claimedState = "In Progress"
createState = "Backlog"
triageState = "Backlog"
```

Linear credentials do not belong in this table. Set `LINEAR_API_KEY` in the
environment or local `.env` file described below.

[Linear's request budget](https://linear.app/developers/rate-limiting) is shared
by every dispatcher and `ab ticket` command using the API key, and by other keys
belonging to the same authenticated user. A rate-limited ready scan or dependency
read fails the evaluation tick without new intake claims or synthetic
dependency-blocked counts. That source instance suppresses requests until the
reported reset time; the next call then runs normally. Missing, invalid or expired
reset headers use a conservative 60-second cooldown. Cooldowns are local to the
instance: processes and restarts do not coordinate their budgets.

For a hosted backend, repository policy remains local while credentials remain
at the service:

<!-- config-fragment:hosted-tickets -->
```toml
[tickets]
source = "hosted"
teamKey = "ENG"
readyState = "Ready"
readyLabels = []
claimedState = "Doing"
createState = "Triage"
triageState = "Triage"
```

Set `AB_STORE` to the service's HTTP(S) URL and `AB_TOKEN` to a stored credential
for that registered project (`credentials issue REPOSITORY --user IDENTITY`). The same source-agnostic wiring powers dispatch, harvest, ticket-aware
skills, and all seven command families: `ab ticket create`, `update`, `block`,
`unblock`, `list`, `show`, and `move`. See the
[hosted ticket protocol](remote-ticket-protocol.md). Tickets are partitioned by
the credential's registered project; lifecycle comes from its latest effective
configuration. The service has no Linear backend and refuses ticket operations
for projects using external sources. Direct Linear remains dispatcher-side.

When filing dependent tickets into the ready state, follow the
[safe blocker-filing workflow](ticket-dependencies.md). Direct Linear
creates the issue before recording its blockers, so `create --blocked-by` is not
an atomic publication guarantee. Stage outside ready, verify the relationships,
then move to the intended ready state last.

A plugin registration is selected the same way. `ab dispatch` and every
`ab ticket` subcommand load the plugin and route through that source. Within a
dispatch process, one selected instance serves dependencies, claim/projections,
harvest filing, and janitor completion. Unknown names fail with the available
builtin and loaded plugin names. Missing descriptor credentials name both the
source and each variable.

<!-- config-fragment:plugin-tickets -->
```toml
plugins = ["./plugins/company.ts"]

[tickets]
source = "company"
readyState = "Ready"
claimedState = "Doing"
createState = "Triage"
triageState = "Triage"
```

Set `COMPANY_TICKET_TOKEN` in the environment, never in this table.

## `[orchestrator]`

Enables the credential-free per-owner sandbox environments driven by external
operators through `sandbox.*`, archive cleanup and dispatcher idle settlement.
Autobuild does not host an operator agent. The table is closed to unknown keys
and restart-classified as a whole. The removed runner keys `model`,
`invocationBudgetSeconds`, `approvals` and `wake` are rejected with a diagnostic;
existing effective-config artifacts remain readable without changing stored bytes.

`enabled` defaults per host:

| `enabled` | Hosted deployment | Local `ab mcp`, dispatch, `ab init` |
|---|---|---|
| unset | on | off |
| `true` | on | on |
| `false` | off | off |

Dispatcher releases older than the hosted default deposit an explicit
`enabled = false`, so their projects stay off until they upgrade.

<!-- configuration-reference:orchestrator -->

#### `orchestrator`

**TOML key:** `orchestrator`

- **Type:** `strict table`
- **Default:** `{} (input supplied on omission; nested defaults apply)`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Operator-agent sandbox settings. This table does not start or host an operator agent.

**Constraints:** None beyond the input type.

#### `orchestrator.enabled`

**TOML key:** `orchestrator.enabled`

- **Type:** `boolean`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Enables externally driven sandbox tools, archive cleanup and dispatcher idle settlement. Operators run in external agent harnesses. Unset: enabled when served by a hosted deployment, disabled for local `ab mcp`, dispatch and init; an explicit value wins on every host.

**Constraints:** None beyond the input type.

#### `orchestrator.sandbox`

**TOML key:** `orchestrator.sandbox`

- **Type:** `strict table`
- **Default:** `{} (input supplied on omission; nested defaults apply)`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Sandbox behavior knobs.

**Constraints:** None beyond the input type.

#### `orchestrator.sandbox.idleMinutes`

**TOML key:** `orchestrator.sandbox.idleMinutes`

- **Type:** `number`
- **Default:** `30`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Minutes without a sandbox tool call after which the operator sandbox stops, keeping its snapshot; a later sandbox.open resumes it. On vercel-sandbox the provider's own timer stops it, and every tool call extends that timer, so no dispatcher tick is needed; the dispatcher tick's janitor also stops an environment whose journal evidence is older, so it is no longer the only idle stop.

**Constraints:** safe integer; > 0

#### `orchestrator.sandbox.environmentVariables`

**TOML key:** `orchestrator.sandbox.environmentVariables`

- **Type:** `array of string`
- **Default:** `[]`
- **Required:** Optional
- **Reload:** Dispatcher restart required; startup adapters retain their configuration. A running invocation keeps its captured values.
- **Local override:** Committed only: set in autobuild.toml.

**Description:** Names of non-secret host variables forwarded into the sandbox — the only non-toolchain environment it ever sees, during provisioning/setup and tool exec/start alike. Unset means none.

**Constraints:** Unless `enabled = false`, forwarding store, forge, ticket-provider, model or Vercel credentials, or builtin-provider forbidden names, is rejected.; Each item: minimum length 1

<!-- configuration-reference:/orchestrator -->

`[orchestrator.sandbox]` fields:


The credential-free rule is structural: the environment receives no store,
forge, ticket-provider, or model credential, and naming any of `AB_STORE`,
`AB_TOKEN`, `GITHUB_TOKEN`, `GH_TOKEN`, `LINEAR_API_KEY`, `VERCEL_OIDC_TOKEN`,
`VERCEL_TOKEN`, `VERCEL_TEAM_ID`, `VERCEL_PROJECT_ID`, or `AI_GATEWAY_API_KEY`
in `environmentVariables` is a config error. The typed operator tools remain
the only route to build state from inside the sandbox. A workspace-provider
plugin can declare additional forbidden names via its registration's
`capabilities.sandboxForbiddenEnv`; those are enforced at the post-load seams
(provider construction and `ab init --validate`) rather than at config parse,
because plugins are not loaded when configuration is parsed — a deliberate
deferral, not an oversight. Concretely, the shared names above are rejected
when the config is parsed, plugin-declared extras are rejected when the
provider is constructed (dispatch and `ab mcp`), and `ab init --validate`
re-checks both sets after plugins load, before any infrastructure is
provisioned.

Lifecycle:

- **Open, then poll.** `sandbox.open` returns at once and provisions or
  resumes in the background; poll `sandbox.status` until it reports `ready`.
  Status is a bounded poll whose only write records a finished background
  outcome, once.
- **Not ready refuses.** Until then other sandbox tools refuse with
  `sandbox-not-ready`, naming the `state`.
- **Close and refresh keep work.** `sandbox.close` stops the environment and
  keeps the checkout; `sandbox.refresh` fast-forwards a clean checkout to the
  current base head and refuses a dirty or diverged one.
- **Reset discards it.** `sandbox.reset` re-provisions in the background.
- **Idle stops.** On vercel-sandbox the provider's timer stops an idle
  environment after `idleMinutes`, and every tool call extends it; the
  dispatcher janitor is a second stop. A stopped environment refuses with
  `sandbox-not-ready` (`stopped`) until `sandbox.open` resumes it intact. The
  slow provisioning tail (dependencies, runtimes, setup) runs inside the
  sandbox, not in the serving request.
- **Failures are kept until recorded.** A failed environment is stopped by its
  timer or by `sandbox.close`, never discarded, until the next `sandbox.open`
  records its failure and re-provisions, or until `sandbox.reset`. A failure
  inside a stopped sandbox surfaces through `sandbox.open`, because
  `sandbox.status` never resumes a sandbox.
- A provider without the lifecycle answers `sandbox-unsupported`.

Tool bounds: `sandbox.exec` waits at most 300 seconds; stdout and stderr are
each truncated at 65,536 bytes with a
`[truncated by autobuild: output exceeded 65536 bytes]` marker; `sandbox.reset`
and archiving your last session are destructive; there is at most one
environment per user and repository.

<!-- config-fragment:orchestrator -->
```toml
[orchestrator]
enabled = true

[orchestrator.sandbox]
idleMinutes = 30
environmentVariables = ["MY_TOOL_CONFIG"]
```

Set `MY_TOOL_CONFIG` in the host environment of the `ab mcp` process; a missing
value fails the tool call that needs it, named as a typed `environment` error.

On a hosted deployment:

- **Listing.** `/mcp` lists every `sandbox.*` tool whenever the deployment has
  a public origin. Listing reads nothing from the store. A per-repository MCP
  URL lists them only when that repository's latest deposited effective config
  also enables `[orchestrator]`, at one latest-artifact read per listing.
- **Gate.** Each call reads the repository's latest deposited effective config.
  A closed gate is a typed refusal instead of a missing tool:
  `sandbox-orchestrator-disabled`, `sandbox-no-effective-config`,
  `sandbox-effective-config-invalid`, `sandbox-credentials-missing` when the
  fallback provider below lacks a deployment credential (the message names
  which), or `sandbox-backend-unavailable` for a provider or forge
  construction failure, which also raises a diagnostic.
- **Fallback provider.** Only `vercel-sandbox` can host a sandbox on a
  deployment. A project with any other `[workspace].provider`, such as
  `git-worktree` dispatched locally, gets its sandbox from the deployment's
  Vercel Sandbox provider. It needs the deployment's Vercel credential (below)
  and `GITHUB_TOKEN` or `GH_TOKEN`. The sandbox is created without a git
  source and clones inside the guest; the forge token is the read credential,
  injected only by the host-side egress transform on upload-pack requests.
  Neither the guest nor the Vercel source API sees it, and a project's own
  `gitPasswordEnv` still may not name it.
- **Reuse.** The backend is composed once per process, repository,
  effective-config revision and OIDC value, then reused. Its repo-scoped store
  credential is cached until near expiry.
- **Credentials.** `/mcp` forwards the request's `x-vercel-oidc-token` to the
  in-process operator call, where it authenticates the Sandbox SDK. An explicit
  `VERCEL_OIDC_TOKEN` takes precedence, and the durable
  `VERCEL_TOKEN`/`VERCEL_TEAM_ID`/`VERCEL_PROJECT_ID` triple needs no header.
  Archive cleanup uses the same credential. Guests receive no credential.

The dispatcher retains idle settlement but never constructs a turn runner.
External harnesses own approvals.

## `[hooks]`

A hook is a named, observe-only consumer of the same records `ab watch --json`
prints. The lease-holding dispatcher delivers each record that matches a
hook's filter to the hook's command or URL, one record per delivery, so tooling can
react to escalations, merges awaiting consent, or tickets handed back without
keeping its own `ab watch` process alive. A hook cannot change any build's state,
phase, verdict or merge decision; gating belongs to `[verify]`, `[finalize]` and
`[[merge]]`.

<!-- configuration-reference:hooks -->

#### `hooks`

**TOML key:** `hooks`

- **Type:** `table`
- **Default:** `{}`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Named observe-only hooks: the dispatcher delivers each matching watch record to a command or URL, in order and at least once.

**Constraints:** Entry names: nonempty

#### `hooks.<name>`

**TOML key:** `hooks.<name>`

- **Type:** `strict table`
- **Default:** `omitted`
- **Required:** Required
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Named observe-only hook delivered matching watch records by the dispatcher.

**Constraints:** Hook names use ASCII letters, digits, ., _ and -. Exactly one of command or url. A url hook requires secretEnv naming a set, nonempty variable in the dispatcher environment. The hosted dispatcher rejects command hooks and delivers url hooks.

#### `hooks.<name>.command`

**TOML key:** `hooks.<name>.command`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Shell command run from the repository checkout once per record, with the record as one JSON line on stdin. Exit status 0 within the timeout is success. Set exactly one of command or url.

**Constraints:** hook command must be nonblank

#### `hooks.<name>.url`

**TOML key:** `hooks.<name>.url`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** HTTPS endpoint that receives each record as a signed JSON POST; http only to loopback. A 2xx response within the timeout is success; redirects are not followed.

**Constraints:** Absolute HTTPS URL; HTTP allowed only to loopback (localhost, 127.0.0.0/8, [::1]). No credentials or fragment. Query strings are kept.

#### `hooks.<name>.secretEnv`

**TOML key:** `hooks.<name>.secretEnv`

- **Type:** `string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Name of the dispatcher environment variable holding the HMAC signing secret; required with url. The value never appears in config, events, status or logs.

**Constraints:** matches /^[A-Za-z_][A-Za-z0-9_]*$/

#### `hooks.<name>.events`

**TOML key:** `hooks.<name>.events`

- **Type:** `array of string`
- **Default:** `omitted`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Event globs with `ab watch --event` grammar, validated against the build and repository catalogs. Absent means the default attention filter of `ab watch`.

**Constraints:** minimum length 1; Each item: event globs must be nonblank

#### `hooks.<name>.timeoutSeconds`

**TOML key:** `hooks.<name>.timeoutSeconds`

- **Type:** `number`
- **Default:** `30`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Seconds one delivery may take (a command run or a request) before it is stopped and counted as a failure.

**Constraints:** safe integer; > 0; ≤ 3600

<!-- configuration-reference:/hooks -->

<!-- config-fragment -->
```toml
[hooks.notify]
command = "./tools/notify.sh"

[hooks.audit]
command = "cat >> .autobuild/audit.jsonl"
events = ["escalation.*", "ticket.handed-back", "hook.*"]
timeoutSeconds = 10

[hooks.relay]
url = "https://hooks.example.com/autobuild"
secretEnv = "RELAY_HOOK_SECRET"
```

**Names and validation.** Hook names use ASCII letters, digits, `.`, `_` and
`-`. Each `[hooks.<name>]` table is declared once and sets exactly one target:
a `command` or a `url`. A `url` must use `https`, or `http` only to a loopback
host (`localhost`, `127.0.0.0/8`, `[::1]`), and may not carry credentials or a
fragment. A url hook needs `secretEnv`, the name of the environment variable
holding its signing secret; `secretEnv` is rejected on a command hook. The
dispatcher checks that the variable is set and not blank in its own
environment, and the error names the variable, never a value. Each `events`
entry uses the `ab watch --event` grammar and must match an event type in the
build or repository catalog, or `dispatcher.lost`; a glob that matches nothing
is rejected. Every error names the hook, at startup and on reload.

**Default filter.** A hook without `events` receives exactly `ab watch`'s default
attention set: the build attention events, the derived
`build.consent-ready` and `build.merge-decision` observations, repository
attention including `hook.failing`, `hook.recovered` and `hook.skipped`, the
derived persistent-failure observations, and `dispatcher.lost`. Supplying
`events` replaces that set entirely, as `--event` does.

**The record.** A command runs with `sh -c` from the repository checkout. Its
stdin carries one record as a single JSON line, identical to the line `ab watch
--json` prints for the same event under the same filter, including derived
records. The environment is the dispatcher's, without build or session
identity variables, plus `AB_HOOK=<name>`.

```json
{"id":"build:add-login-7f3a:12","build":"add-login-7f3a","event":{"build":"add-login-7f3a","seq":12,"type":"escalation.raised","payload":{"id":"esc_4","question":"Which auth store?"},"…":"…"},"state":{"status":"blocked","phase":"implement","…":"…"},"cursor":"v1.…"}
```

`id` is the record's stable identity: `build:<slug>:<seq>` for a build event,
`repo:<seq>` for a repository event, `<observation type>:<identity>` for a derived
observation, and `dispatcher.lost:<run>`. `cursor` is the hook's position after
the record and is a valid `ab watch --since` cursor.

**Delivery guarantee.** For a command, exit status 0 within `timeoutSeconds` is
success; anything else, including a timeout, is failure, and the command's whole
process group is killed. For a URL, a 2xx response within `timeoutSeconds` is
success; any other status, a redirect, a timeout or a connection error is
failure. Each hook receives its records in order, one invocation at a
time: a record is not delivered until the previous one succeeded. Delivery is
at least once — a consumer can see a record again after a restart or a failed
attempt — so deduplicate by `id`. Each hook has its own loop outside the
dispatch tick; one hook's failures or slowness never delay another hook, a tick,
or a build.

**Progress.** Each hook's position is durable, keyed by its name, and survives
dispatcher restarts, hot upgrades and config reloads: delivery resumes after the
last successful record. Changing a hook's command or filter resumes from its
saved position. A hook with a new name starts when it is first loaded and does
not replay history, so renaming a hook starts it fresh; re-adding a removed name
resumes where it stopped. If a hook falls so far behind that its undelivered
history can no longer be read, it resumes from the current position and records
`hook.skipped` with the skipped ranges. `ab dispatch --once` makes one delivery
pass per hook and stops at the first failure; the next invocation retries.

**Webhook delivery.** A url hook receives one `POST` per record. The body is the
record line without its trailing newline, sent as `Content-Type:
application/json` with `User-Agent: autobuild-hook`, and these headers:

| Header | Value |
| --- | --- |
| `Autobuild-Hook` | The hook name. |
| `Autobuild-Delivery` | The record `id`, the same on every redelivery. Deduplicate on it. |
| `Autobuild-Timestamp` | Unix seconds when this attempt was sent. |
| `Autobuild-Signature` | `v1=` and the lowercase hex HMAC-SHA256 of `<timestamp>.<body>`, keyed by the secret's UTF-8 bytes. |

Redirects are not followed, the response body is ignored, and failure text
records only the status or the kind of error, never the URL, headers, body or
secret.

**Verifying a signature.** A receiver recomputes the HMAC over the timestamp
header, a `.`, and the raw request body, compares it in constant time, and
rejects a timestamp too far from its own clock so a captured request cannot be
replayed later. Five minutes is a reasonable tolerance.

```ts
import { createHmac, timingSafeEqual } from 'node:crypto'

const TOLERANCE_SECONDS = 5 * 60

export async function verifyAutobuildHook(request: Request, secret: string): Promise<string> {
  const timestamp = request.headers.get('autobuild-timestamp') ?? ''
  const signature = request.headers.get('autobuild-signature') ?? ''
  const body = await request.text() // the raw body, before any JSON parsing
  const expected = `v1=${createHmac('sha256', secret).update(`${timestamp}.${body}`).digest('hex')}`
  const age = Math.abs(Date.now() / 1000 - Number(timestamp))
  if (
    !(age <= TOLERANCE_SECONDS) ||
    signature.length !== expected.length ||
    !timingSafeEqual(Buffer.from(signature), Buffer.from(expected))
  )
    throw new Error('invalid Autobuild hook signature')
  return body // JSON.parse(body) is the record; skip it if Autobuild-Delivery was already handled
}
```

As a test vector, the secret `example-secret`, timestamp `1794909600` and body
`{"id":"c1.0"}` sign to
`v1=8c513d8d2b28c00d3c4f56b8afacc447ba1bd294e1df5f1b60b0ea1fe7d57a54`.

**Failures and status.** A failed delivery is retried with increasing delay, up
to one minute between attempts. After five minutes of continuous failure the
dispatcher records `hook.failing` with the hook name and latest error, once per
failure episode; the first later success records `hook.recovered`. `ab
repository status` lists each configured hook with its last successful delivery,
its pending backlog or "caught up", and whether it is failing.

**Hosted dispatchers.** Command hooks need a dispatcher that can run local
commands. The hosted dispatcher rejects a configured command hook as a config
error naming the hook; it is never silently ignored. Url hooks work on local and
hosted dispatchers alike: the variable `secretEnv` names must be set in the
environment of whichever dispatcher delivers them. Each hosted invocation makes
one delivery pass, and a delivery still in flight at the invocation's deadline
is stopped and redelivered by the next one.

## Complete example

The following deliberately exercises every fixed table and both verify/finalize
step variants. Replace commands, paths, roles, and ticket states with values
that exist in your repository and providers.

<!-- complete-config -->
```toml
baseBranch = "main"
capacity = 2
forge = "github"
plugins = ["./plugins/company.ts", "@acme/autobuild-plugin"]

[workspace]
provider = "company-container"

[workspace.config]
image = "ghcr.io/acme/build:bun"

[pr.imageHost]
provider = "github-release"
repository = "acme/public-review-assets"
releaseId = 123456

[commands]
setup = "bun install"
typecheck = "bun tsc --noEmit"
test = "bun test"
publish = "bun run publish"

[verify]
steps = ["types", "unit", "acceptance"]

[verify.types]
kind = "check"
command = "typecheck"
always = true

[verify.unit]
kind = "check"
command = "test"

[verify.acceptance]
kind = "agent"
skill = "verify-acceptance" # repository-authored skill
paths = ["web/**", "src/routes/**"]

[finalize]
steps = ["publish", "release-notes"]

[finalize.publish]
kind = "check"
command = "publish"

[finalize.release-notes]
kind = "agent"
skill = "ab-release-notes"

[roles.default]
runtime = "claude"
args = []

[roles.plan]
args = ["--effort", "high"]

[roles.code-review]
runtime = "pi"
model = "kimi-coding/k3"
args = ["--extension", "./tools/web-access.js"]
sessionBudgetSeconds = 7200

[policy]
sessionBudgetSeconds = 3600
stallRounds = 3
maxVerifyAttempts = 3
maxDispatchAttempts = 3
maxSetupAttempts = 3
maxInfrastructureAttempts = 3
maxReconcileAttempts = 3
maxReviewRounds = 6
harvestThreshold = 5
harvestMaxDrift = 3
# maxOpenPrs = 12
# resumeOpenPrs = 9
# excludeHeldOpenPrs = false

[tickets]
source = "file"
readyState = "ready"
readyLabels = []
createState = "Triage"
triageState = "Triage"
proposalState = "Triage"
dir = "tickets"

[hooks.notify]
command = "./tools/notify.sh"
events = ["escalation.*", "ticket.handed-back"]
timeoutSeconds = 10
```

This repository's [`autobuild.toml`](../autobuild.toml) is another worked
example.

## What `ab init` generates

On the first `ab init [target]`, when `autobuild.toml` is absent, Autobuild
writes a valid stack-neutral skeleton. Deterministic init code does not inspect
package manifests, infer commands, or ask a fixed adapter survey. It vendors the
editable skills, records their pristine bases, updates `.gitignore`, and probes
every registered runtime for executable/authentication usability. The
Antigravity probe makes one minimal headless request per configured model, in
an empty temporary directory, because a model listing does not prove
authentication; it spends a few tokens.

Init reports every probe result and chooses a setup launcher from the fixed
product preference `claude`, then `codex`, then `pi`, then `antigravity`. That choice only starts
setup; the temporary `[roles.default].runtime` skeleton value does not constrain
the role runtimes or models the setup agent ultimately configures. When a
shipped runtime is usable, no Claude discovery conflict remains, and both stdin
and stdout are attached to a TTY, init starts the selected coding-agent CLI in
the target repository with a short prompt pointing to the locally editable
`.agents/skills/ab-guide/references/setup.md` guide reference. The user can
answer its repository- and team-specific questions directly. When launched,
the child exit status is init's exit status, and the direct handoff creates no
build or BuildStore data.

When no discovery conflict exists but no shipped runtime is usable or either
terminal stream is non-interactive, init still completes deterministic
installation and exits successfully. It prints the same setup pointer prompt verbatim
with instructions to run it in a coding agent; unusable runtime reports include
their reasons. The setup agent reads the installed guide reference, derives
commands and verification from the actual repository, chooses pipeline roles,
configures ticket workflow and environment-only credentials, arranges
an acceptance check through a repository-owned agent verify skill in every
repository. Wire an existing maintained end-to-end or browser test suite into an ordinary `check` step. If none exists, do not create one during setup. The acceptance check neither substitutes for nor seeds a suite. It completes `bun ab init --validate`, fixing failures and reviewing
warnings. You then start `bun ab dispatch` and open your operator agent with
`ab-operate` loaded to create and groom the first ticket, then check operator presence
before taking the role. An existing operator picks up ready work.

After installation, init reports `autobuild.toml: written|skipped`, counts all
skill outcomes, names attention-worthy local edits, and prints runtime probe
results. A distinct real `.claude/skills/ab-*` directory is an actionable
discovery conflict rather than an alias: init processes every skill, summarizes
all such conflicts with move/remove guidance, skips the setup handoff, and exits
1. Redirected/non-TTY output is plain text.

The generated file is an active-only, schema-valid skeleton. It writes
`baseBranch = "main"`, `capacity = 4`, empty `[commands]`, empty verify and
finalize step arrays, all six default policy values, a valid local file-ticket
gate, and the selected setup runtime as a temporary explicit role default. It
contains no setup command, package-manager command, language assumption, or
repository-derived value. Therefore repositories containing only `package.json`
or only `Cargo.toml` receive byte-identical config on the same machine.

The config rule is intentionally one-way: once `autobuild.toml` exists,
`ab init` does not reconcile or overwrite the file. This remains true with
`--force`; that flag can overwrite locally edited vendored skills, never
configuration. The setup prompt instead asks the agent to review and improve
the existing config.

Re-running init still maintains the `.autobuild/` ignore rule and skill
installation. `ab upgrade` migrates an absent merge policy from the target
repository journal; explicit merge arrays are preserved. See
[migration from 0.x](migration-1.0.md). By default it first updates a recognized
Bun installation — from the npm registry
for a registry install, or from GitHub Releases for a `github:` install — and
then merges vendored skills from that distribution. For a local install, Bun may update the
*owning* project's Autobuild dependency in `package.json` and `bun.lock`; this
package-manager side effect is separate from target-repository configuration.
Use `ab upgrade --no-self-update` for merge-only behavior.

By default, upgrade makes one local commit on the target's current HEAD after a
successful merge. It stages only paths it owns: each reported skill's canonical
`.agents` tree, `.ab-pristine` record, and `.claude` discovery path, plus the
target repository's `package.json` and `bun.lock` when this run's local Bun
self-update wrote them. A global Bun update changes no target path, and a no-op
skill merge creates no commit. Additions, modifications, links, and deletions
are included. The message identifies `ab upgrade` and pairs every skill whose
bytes changed with its reported outcome; unrelated staged, unstaged, and
untracked work remains untouched.

Use `ab upgrade --no-commit` to leave all output uncommitted for manual review.
The flag is forwarded when self-update hands off to the replacement binary, and
the default path likewise carries its pre-update Git baseline through that
handoff. If a replacement child receives the handoff marker without that
baseline — possible when an older parent launches a newer child — it suppresses
the entire automatic commit, names the cross-version compatibility reason, and
leaves all upgrade-owned changes uncommitted for you. Skill-upgrade
results and the merge-derived exit status remain unchanged. Upgrade likewise
suppresses the whole commit and names why when any skill or Claude discovery
path conflicts, an owned path was already dirty, the target is not a Git
repository, HEAD/worktree identity changes, or Git is mid-merge, mid-rebase, or
mid-cherry-pick. If upgrade cannot snapshot the worktree's Git index, it warns
and declines to stage. A failed staging or commit attempt restores that exact
pre-attempt index and reports the original Git failure; merged worktree files
remain in place and the merge's exit status is unchanged. Upgrade never pushes
or rewrites history.

Autobuild now installs 14 skills; only `ab-spec`, `ab-tickets`, `ab-guide`,
and `ab-operate` are model-invocable. The setup reference is an ordinary support file in the
editable/pristine `ab-guide` tree and participates in the same three-way
upgrade merge as every other vendored file.

Upgrade has two one-time retirement classifications for the former
`ab-setup` and `ab-verify-e2e` defaults. `removed` means pristine provenance
existed and either the unreferenced live tree matched it and was removed with
its owned discovery link, or the canonical live tree was already missing and
upgrade cleared provenance plus any owned dangling link. `kept` normally means
the tree was customized, still configured, or could not be proved safe to
remove; upgrade preserves it and clears obsolete pristine ownership. It also
means an otherwise removable canonical tree was deleted while a user-owned
`.claude/skills/<name>` discovery entry — a distinct real directory or foreign
symlink — was preserved byte-for-byte and remains discoverable. For a symlink,
its link text and target are unchanged. That entry enters the ordinary
structured discovery conflict report, so upgrade exits nonzero. A same-named
repository-authored skill with no pristine provenance is never removed, and a
second upgrade neither recreates a dangling link nor resurrects or re-reports
either retirement.

## Durable settings outside TOML

Three repository-wide choices intentionally live as facts in the
BuildStore repository journal, not in `autobuild.toml`. They are latest-write
wins, survive process restarts, and are sampled by every dispatcher on its
poll. Editing TOML cannot change them.

| Setting | Fresh-repository default | Controls | Scope |
|---|---:|---|---|
| Ticket intake | on | `ab dispatch --intake` / `--no-intake`; `i` on the dashboard's global row, and `p` (pause all) / `r` (resume all) on that row or their sessionless equivalents `ab pause --all` / `ab resume --all`, which turn intake off and on as part of quiescing the repository | When off, skip only ordinary ready-queue listing, claims, and dispatch. A pending `ab start` (`tickets.start`) request still claims its one named ticket while intake is off, subject to repository pause, capacity, and the usual ticket gates. Janitor work, lease recovery, in-flight builds, and harvesting continue. Turning intake off does not hold builds the repository has already accepted — that is the repository pause below. |
| Repository pause | off | `p` (pause all) / `r` (resume all) on the dashboard's global row, or `ab pause --all` / `ab resume --all` | While on, the dashboard controls line shows `repository PAUSED`, and each held queued row shows `(held)` beside its `STARTING` status. No dispatcher tick attaches a runner to such a build — recovery, startup resume, and the lease sweep all skip them. Running builds are parked by the per-build pauses the same command writes; the janitor still settles aborts and discards. |
| Harvest gate | on | `h` on the dashboard's global row | Pauses or resumes repository observation harvesting. The header shows the kernel-acknowledged gate, not merely a pending keypress. |

The opposite flag forms for each dispatch setting are mutually exclusive.
Omitting both writes nothing and reuses the durable value. Per-build
pause/resume and merge controls are separate facts and do not alter these
repository settings; merge authorization follows `[[merge]]`. Pause all and
resume all write two facts each — the
repository pause first, then intake — so a partial failure still leaves the
repository at least as quiesced as asked; `ab pause --all` reports on stderr
which of them was recorded when a walk stops partway. The current release has no TOML
field for either the harvest gate or the repository pause, and no command that
sets the repository pause on its own without also moving intake; inspect the
harvest gate with `ab harvest status`.

## Environment and credentials

Secrets and store selection accompany the file through environment variables:

| Variable | Used for | Notes |
|---|---|---|
| `LINEAR_API_KEY` | Direct Linear ticket source | Required and nonempty when `tickets.source = "linear"`; never used by the hosted service. |
| `AB_STORE` | BuildStore and hosted ticket selection | A local path or HTTP(S) remote-store URL. Hosted tickets use this only when `[tickets] url` is absent; local builds with hosted tickets require `[tickets] url`. A command's explicit `--store` wins for BuildStore selection, then nonblank `AB_STORE`, then `[store] url`, then the main checkout's `.autobuild/`. Relative local paths resolve from the main checkout. |
| `AB_TOKEN` | Protected remote BuildStore and hosted tickets | Bearer credential forwarded to the service. Hosted tickets require a stored credential for a registered project. Owner admin is an explicit break-glass exception. Empty means no token; nonempty token bytes are treated as opaque. |

A local store selection relocates the state database, blobs, worktrees, and the
default file-ticket directory together. With a remote store, Git worktrees and
default file tickets remain under the repository's local `.autobuild/` root.
An explicitly configured `tickets.dir` remains independent and resolves as
described in its field row.

The `ab` binary loads exactly `<cwd>/.env` before routing a command. Its minimal
parser accepts `KEY=VALUE`, an optional `export ` prefix, full-line `#`
comments, and matching single or double quotes around the entire value. It
trims surrounding whitespace, keeps additional `=` characters in values, does
not perform interpolation or escape processing, and silently skips malformed
lines. A missing or unreadable file is a no-op. Any key already present in the
real process environment—even an empty string—wins over `.env`.

Variables such as `AB_BUILD`, `AB_PHASE`, `AB_SESSION`, and the harvest-session
identity tuple are runner-owned ambient authorization. You should not
set or copy them into `.env`; the runner stamps them for each session.
Likewise the runner sets `AB_VERIFY_BASE` for each `check` verify command, and
clears any inherited value when the build has no base.

Forge and agent credentials remain adapter-owned. The `local-git` forge uses no
credentials or network access: it keeps durable PR records under private Git
refs, leaves each work build at `refs/heads/ab/<slug>`, and merges root leaves by
squash under the recorded merge authorization. Node merges use guarded
fast-forwards; see [merge methods](merge-policy.md#merge-methods).
The squash author and committer come from the
repository's ordinary Git identity, as resolved for a plain `git commit`; the
merge is always unsigned even when `commit.gpgsign` is enabled. If Git cannot
resolve that identity, the PR remains open and `ab build status <slug>` names
`user.name` / `user.email` setup commands; dispatcher ticks retry automatically
after you configure them. A dirty checked-out base does not by itself
block the merge: tracked and untracked work on paths untouched by the squash
survives.
If the squash would overwrite your work, the PR remains open, `ab build
status <slug>` shows a path-bearing observation, and later dispatcher ticks retry
automatically after you commit, stash, or discard the collision;
Autobuild never mutates that work. Inspect an open local change with `git diff
main...ab/<slug>`. It has no review web UI and no image-hosting capability; attached artifacts use
the existing text-download projection.

- for `forge = "github"`, either export a `GITHUB_TOKEN` or `GH_TOKEN` or run `gh auth login`:
  the kernel speaks the GitHub REST API directly, taking `GITHUB_TOKEN`, then `GH_TOKEN`, then the
  gh CLI's stored login (`gh auth token`) — so a local dispatcher needs only the gh login, while a
  host without gh (including sandboxed dispatchers) must export a token. Separately make sure the
  Git remote can fetch/push with the process's Git credentials;
- Claude sessions invoke the local `claude` CLI and use its configured login;
  install Claude Code, launch `claude`, and complete login before dispatching;
- Codex sessions invoke the local `codex` CLI. Without a named ChatGPT account,
  run `codex login` before dispatching. Named ChatGPT accounts use
  `ab accounts login NAME --local` for a local dispatcher or `--project` for a
  connected project; they preserve the user's ambient Codex login. See
  [ChatGPT subscriptions](accounts.md#chatgpt-subscriptions);
- Pi sessions use Pi's provider authentication: start `pi` and run `/login`
  inside the interactive session, or, for non-interactive use, supply the
  provider credentials Pi supports (such as provider API keys in the environment);
- Antigravity sessions invoke the local `agy` CLI with its ambient
  authentication: sign in by running `agy` interactively, export
  `GEMINI_API_KEY` with `modelProvider = "gemini"` in Antigravity's settings, or
  set `AGY_ADC_AUTH=true` after `gcloud auth application-default login`.

No provider API key, GitHub token, or remote-store bearer token belongs in
`autobuild.toml`.

## Troubleshooting

See [Troubleshooting](troubleshooting.md) for symptom-led diagnosis and recovery.

### Reading an invalid-config error

Start with `ab dispatch --once` when a real single tick is safe. A syntax error
looks like:

```text
/path/to/autobuild.toml: TOML syntax error: ...
```

Fix TOML structure first. A schema failure starts with:

```text
/path/to/autobuild.toml: invalid config
  verify.acceptance.skill: ...
  tickets.teamKey: ...
```

Each indented path is independently actionable. Common causes are a root scalar
placed after a table, a misspelled strict field, a step listed without its
subtable (or vice versa), a check naming no `[commands]` key, a field used on
the wrong step kind, or source-specific ticket fields used together.

Runtime routing failures use a separate heading and list all bad roles. Check
the merged `default` plus child values, not just the child table: each axis
inherits independently. Confirm the runtime name is shipped or registered by a configured plugin and
use `ab models [query]` (or the plugin's documentation) to choose a model family
that runtime serves.

### `tick: idle` with expected work

In plain/non-TTY mode, `tick: idle` means the pass recorded no dispatcher
action. Check the gates in this order:

1. **Durable intake:** for ordinary ready-queue work, the dashboard header must
   show intake on, or explicitly run a future dispatcher with `--intake`.
   Intake off skips the ready scan even when tickets exist. To run one ticket
   without opening the whole queue, use `ab start <ticket-id>` instead; its
   pending request and settled outcome appear in `ab repository status` and
   `ab watch`.
2. **Repository pause:** a pause all holds every queued build, so the dashboard
   controls line shows `repository PAUSED` and an existing held build shows
   `(held)` beside its `STARTING` status. Intake off alone shows neither
   pause indication. `r` on the dashboard's global row or `ab resume --all`
   releases the hold and restores intake.
3. **Ready state:** the ticket must be in exactly `tickets.readyState`. Linear
   is case-sensitive; file tickets must physically be in the corresponding
   state directory.
4. **Labels:** the ticket must carry every effective `readyLabels` value,
   including Linear's default `autobuild` label when the field is omitted.
5. **Dependencies:** every `blockedBy` ticket must exist and be complete in the
   same source. This includes harvest proposals filed directly into the ready
   state. Plain dispatch output reports unresolved ids and cycles.
6. **Capacity:** a build holds a slot from admission while Autobuild owes its
   next move, runner or not. Paused builds, builds blocked on a question once
   nothing is still working on them, builds waiting for a merge decision or
   merge gates, and builds waiting on other tickets hold none. An answered or resumed build, one whose ticket wait ended,
   and one that must re-verify or reconcile reserve a slot ahead of claims at
   their level until admitted; higher levels go first (see
   [slot admission order](dispatcher.md#slot-admission-order)). Inspect `ab repository status`, `ab builds --queued` and
   `ab build status <slug>` rather than looking only for a live process.
7. **Duplicate work:** a ready ticket already represented by an active build is
   deliberately excluded from the queue.

If the expected work is observation harvesting instead of a ticket, check the
acknowledged harvest gate, `ab harvest status`, and the configured triggers.
Harvest starts when `policy.harvestThreshold` unclaimed observations exist or
when `policy.harvestMaxDrift` other builds have merged since the oldest one; a
drift limit of zero disables the second condition. The dashboard header shows
neither count nor drift pressure. Harvest does not consume build capacity.

### Authentication failures

- **Linear:** `LINEAR_API_KEY is not set` means the selected source was wired
  without a nonempty key. Set it in the real environment or `<cwd>/.env` and
  rerun. For API rejections, verify the personal key, `teamKey`, and that every
  configured workflow state exists in that team.
- **GitHub and Git:** run `gh auth status` for PR, auto-merge, and release API
  calls; verify repository permissions and separately test the Git remote's
  fetch/push credentials. Image hosting additionally requires a public host
  repository, an existing published mutable release, the numeric release id,
  and Contents write permission.
- **Agent runtime/provider:** authenticate the runtime selected by the merged
  role. A missing Codex adapter diagnostic names both `codex runtime` and the
  `codex` executable; install it. For legacy Codex authentication, run
  `codex login`. For a named ChatGPT account, sign in again with
  `ab accounts login NAME --local` or `--project` for the owning destination; see
  [ChatGPT subscriptions](accounts.md#chatgpt-subscriptions). A 401/402/403,
  permission, quota, or billing rejection is treated as a permanent provider
  failure rather than retried indefinitely. For Pi, confirm the
  provider-qualified model and provider login.
- **Remote BuildStore:** confirm the effective `AB_STORE` URL and `AB_TOKEN`.
  A protected store reports 401 for a missing, invalid, or expired token and
  403 when the token is valid but scoped to another build/session.

## Hosted service client compatibility

A published release line stays supported by a service until both at least two newer minor lines have been published and 90 days have passed since the first release of the line that superseded it. The rule spans majors: a new major keeps supporting earlier lines on the same terms. The policy floor is 1.2: lines before 1.2 are refused regardless of publication dates because their clients rebuild server state from the journal. Lines newer than the service stay unsupported (service first). Supported means the published clients of that line can use the service’s retained protocol handlers and read its reduced answers in the shapes their released clients accept.

Stable patches never reset a line’s first-publication date. Only actually published
lines at or below the service line count; prereleases do not start retirement clocks.
Publication facts survive removal of retired identities, contracts, and handlers.
Patch releases must retain their line’s protocol identity. Unknown historical
protocol identities are refused independently of the numeric window.
Stable and prerelease service and client identities share their numeric major/minor
line. Malformed or missing identities, build metadata (`+…`), prefixes and
whitespace are refused with HTTP 409.
A newer client is told to upgrade the service; a client below the window is
told to upgrade the project's Autobuild. Diagnostics name the service version
and supported range.

Unauthenticated `GET /health` publishes `ok`, `autobuildVersion`,
`protocolVersion`, and `supportedClientRange: { minVersion, maxVersionExclusive }`.
Range endpoints remain stable versions. The range is inclusive at the minimum
and exclusive at the maximum; a 1.3.x
service publishes `>=1.2.0 <1.4.0` until later publication facts permit retirement.
The service reads the clock for each decision, so retirement needs no redeploy. Health needs no credentials, version
headers, or available backend.

Remote workspace factories must use `delegateCredential(storeRef, undefined,
target)` to obtain per-resource grants before provisioning or launching guests.
The callback keeps parent authority in host composition. `storeToken` is retired
and is never supplied; factory environments also exclude `AB_TOKEN`. Launch
credentials travel through the separate transient execution-auth argument, never
through serialized execution identity. Existing plugins that forwarded
`storeToken` must migrate to this callback and fail closed if it is unavailable.

## Merge policy

The [`[[merge]]` table](#merge) defines ordered authorization rules and
readiness provenance. See [merge policy](merge-policy.md) for examples,
merge methods and forge capability requirements.

`ab hold <slug>` durably suppresses merge and revokes previous consent, even
before readiness; `--reason <text>` records why (1–2000 characters after
trimming), shown wherever the hold is until a later hold or merge replaces it.
`ab merge <slug>` requires readiness, clears hold, and consents
to this build/node merge into its effective destination. Consent survives head
replacement, clean restacking, verification and re-finalization until another
hold, reopen or completion. Consent given under a rule with `paths` or `within`
predicates is revoked when a reconcile's own edits, or a leaf restack's
generated-file regeneration, touch a file those predicates match (the recorded
resolution, not upstream-only changes); `landing.consent-revoked` raises default
attention naming the files and both heads, and the build returns to the consent
queue for its new head. Accepted node reparenting revokes consent; holds survive.
Accepted reopening of a settled, unmerged leaf revokes consent immediately; a
hold survives. See [Send a finished build back](operating.md#send-a-finished-build-back)
for the command and for asynchronous cancellation of an armed native auto-merge.
Failing forge CI at a finished leaf's live PR head raises default
`pr.checks-failed` attention once per head and failing set; it is reported, not
acted on, and unreadable CI is unknown rather than green or red.
It is consent to the merge, not approval of an immutable diff.
The optional `ab merge <slug> --head <sha>` (operator `head`) refuses with
`head-mismatch`, recording nothing, unless `<sha>` (full or at least seven
characters) is the current candidate head. The consented head is the head of
the recorded decision the consent named; `--head` does not change survival.
Commands and acknowledgements are sequence-correlated; hold acknowledgement
requires confirmed native cancellation, while merge acknowledgement accepts
consent without claiming that merge gates passed. The same actions are available
through the MCP/operator build-control tools. The terminal uses `l` for merge and
`o` for hold on the selected merge.

The repository auto-merge default and its fan-out are retired. Historical events
still replay; explicit old per-build commands map to consent/hold until a new
merge command supersedes them, while old default seeds confer no consent.
`ab upgrade` samples the target repository's configured journal and writes leaf
auto for old ON, leaf consent for old OFF (including no fact), and node consent
in either case. Explicit merge arrays remain byte-for-byte unchanged; deprecated
`landing` arrays are renamed to `merge` without changing policy values or order,
and without reading the legacy journal. Declaring both keys is an error. Missing
configuration or unavailable journals fail with recovery guidance. Fresh init
uses the no-rules fallback.

Native auto-merge is reconciled on every janitor poll against durable desired
merge state. While a consented request is armed and the build is eligible, each
poll also reads the forge's armed merge method and message (on GitHub, the PR
read the poll already made plus one conditional repository settings read; a
PR's commit messages are read only when the squash settings need them, and are
cached per commit set, so a moved head or base re-reads them). A request with a different method, headline, body or
`Autobuild-Build` trailer, including one a human enabled, is replaced under the
consent and gate guards before it counts as applied. A matching request costs
no mutation, consent read or event. It is disabled while held, unauthorized, unready, or replacement
publication is pending or just completed; enabling binds to the current head
through the forge's expected-head guard. Every replacement publication confirms
cancellation first, and its first following poll re-reads and reconciles native
state before other build actions. Native receipts bind to exact candidates;
consent does not. A stale enable completing after cancellation is repaired by
poll reconciliation. This is an explicitly bounded failure model: native merge
is used only behind a merge-blocking gate, and checks on a replacement head must
take far longer than one poll interval, allowing cancellation before they pass.
There is no durable native-effect reservation protocol. An undesired forge
merge is classified from the kernel's last durable native application state, without changing provider contracts. A confirmed disabled
state with no enable in flight or indeterminate means a deliberate human forge
merge, which supplies consent. Record whether it overrode a hold: an unheld
human merge needs no attention from your agent; overriding a hold is informational.
If native auto-merge was armed, or an enable was in flight or indeterminate,
record a possible stale-enable merge as contrary to policy and notify your agent
attention. Autobuild never rewrites the target to undo either outcome. Merge
gates and the serialized node-writer publication rules remain authoritative.
### Failure budgets and own-build read deferrals

For leaves, `policy.maxVerifyAttempts` counts distinct failed logical verify cycles after
the latest spec revision. Passing and skipped cycles, including target movement
through restack or reconcile, consume zero. Cycle identifiers remain monotonic;
pass, pass, pass, fail at cycle 4 spends one failure. Duplicate completion
evidence for a failed cycle does not charge it twice.

Classified session deferrals consume no phase failures. Unsupported decisive
facts retain the mixed-version wait gate and durable compatibility diagnostic.
When the scoped `ab context` initial own-build read fails, the CLI best-effort
writes `session.build-read-failed` with exact session, phase, round, operation
`context`, reason `own-build-read`, and diagnostic. A valid terminal from that
session, or from its native continuation, wins if the agent recovers; a
continuation inherits its predecessor's pending deferral, so a chain parks at
most once. A later successful own-build read in the same session records
`session.build-read-recovered`, which a newer classified failure invalidates. A
finalize post-step, which has no terminal, settles as recovered only with that
evidence and a completed turn, and the kernel then records its
`finalize.step-completed`. Otherwise settlement records `phase.deferred`
and `phase.deferral-escalated`, immediately projecting ordinary blocked attention.
The raise cites `own-build-read:<evidenceSeq>`; replay repairs either settlement
crash gap before launching another agent. An `escalation.answered` retry or
guidance authorizes one fresh session without resetting genuine phase failures;
a new classified failure parks again. There are zero automatic paid retries
after this deferral. If evidence cannot be written, ordinary recovery applies;
agent output and `no-terminal` alone never classify a read failure or settle
one as recovered.

Ordinary silence, provider failures and session timeouts retain the runner's
phase failure limit (`BuildRunnerOpts.maxPhaseAttempts`, default 2). This is
an internal runner option, not an accepted `[policy]` TOML key. Reconcile
execution and unchanged-base progress budgets retain their existing accounting.

Default `ab watch` and `ab wait --for attention` include
`phase.deferral-escalated`; explicit event filters replace the default set.

## Integration verification attention

A failed node verification cycle records `integration.verification-failed` with its prepared cycle id, failed steps, exact head and parent, and guidance to file a repair child targeting the node. The kernel reports durable failed receipts; dispatcher housekeeping recovers missing reports for the current cycle using a per-cycle CAS guard. Superseded cycles are never backfilled with repair instructions: recovery requires the latest prepared cycle to match the node’s observed head and parent. This fact is decisive evidence and bookkeeping, and does not change verification or leaf routing.

Default `ab watch` includes this event. Watch cursors deliver each failed cycle once and baseline failures when first armed; reconcile build status after arming. `ab wait --for attention` also detects a current failed node cycle before the report is written. Historical facts remain queryable after repair without retaining current attention. Explicit event globs and existing stored wake choices are preserved.

## Immutable dispatcher generations

Resident checkout dispatch runs from an immutable generation snapshot under the
main checkout's `.autobuild/runtime/` cache. Configuration and plugin selection
still use the checkout. A launcher freezes the currently installed distribution
and production dependencies offline; all later local runners and agent CLIs use
that same snapshot. Automatic adoption is enabled by default through `[upgrade]`
below; a manual restart is required when automatic upgrades are disabled or the
launcher contract changes. `--once` and origin mode retain their
direct execution paths.

## `[upgrade]`

`[upgrade]` is a strict, hot-reloaded table:

<!-- configuration-reference:upgrade -->

#### `upgrade`

**TOML key:** `upgrade`

- **Type:** `strict table`
- **Default:** `{} (input supplied on omission; nested defaults apply)`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Automatic dispatcher runtime target checks and adoption.

**Constraints:** None beyond the input type.

#### `upgrade.automatic`

**TOML key:** `upgrade.automatic`

- **Type:** `boolean`
- **Default:** `true`
- **Required:** Optional
- **Reload:** Hot: next dispatcher action captures the accepted value. A running invocation keeps its captured values.
- **Local override:** Allowed in .autobuild/local.toml.

**Description:** Check and adopt changed runtime targets automatically.

**Constraints:** None beyond the input type.

<!-- configuration-reference:/upgrade -->


<!-- config-fragment -->
```toml
[upgrade]
automatic = true
```

`automatic` defaults to true, including for older saved configuration. Resident
checkout dispatchers check immediately and every **60 seconds**, independently
of ticket scans. A dependency or devDependency declaration of
`@defrex/autobuild` on the authoritative forge base branch selects **pinned**
mode. Manifest and `bun.lock` must agree at the same commit. Working-tree pins,
feature branches and stale tracking refs never select a runtime. Unsupported or
missing declared-dependency metadata raises attention rather than switching modes.
Without a declaration, **installed** mode rereads the original installation
pathname across handoffs. A launch from a source root sharing the dispatched
repository's Git common directory selects **source** mode first. The launcher
freezes that eligibility and the initial packaged-content baseline across
successors; changing the operator checkout cannot change what a generation runs.
Source targets use the forge-authoritative base commit. Installation exports that
exact commit into private cache staging, requires the committed Bun lock, and runs
`bun install --frozen-lockfile --ignore-scripts --no-progress --production --filter ./`.
Only the root package's production dependencies are materialized, and each must
resolve inside the export; the frozen lock still covers every workspace. The
immutable cached distribution records that commit and follows normal cache pruning.

Source equality compares actual packed contents and production-reachable lock
records, including nested dependencies, rather than version or SHA. An excluded
RFC, website or test change does not hand off; documentation included by the
package's files rules does. Unrelated workspace lock records do not trigger an
upgrade. Unsupported reachable dependency metadata raises attention.

A successor first validates configuration and the actual selected store without
starting repository work or terminal input/output. Provider compatibility evidence
chooses drain when sharing is safe and cutover otherwise. SQLite compares its
untouched catalog with target requirements; HTTP uses the live service's client
and protocol admission. Missing evidence chooses cutover. A target outside the hosted client overlap
window also requires cutover; target admission and successful protocol writes
are still mandatory. Cutover never makes a rejected target runnable. Successful durable
protocol writes are also required: a service that admits the client but rejects
a new yield fact fails preflight, leaving the predecessor active with target and
reason in repository attention. Failed targets are not retried every tick; a change in selected-store compatibility
evidence allows the normal target-check cadence to retry.

Local harvest suspends durably before repository lease release on handoff or
clean stop. The next generation resumes eligible native sessions with fresh
logical credentials, or records a reasoned `harvest.session.resume-fallback`
and starts fresh. Orderly suspension spends no recovery attempt; real crashes
retain recovery accounting.
A hosted harvest launch that is still preparing stops at its next boundary, and
teardown joins it before releasing the lease. A harvest that a dispatcher
launches never claims, renews or releases the repository lease on its own
behalf.

The predecessor serializes acceptance with ticks and launch admission, joins
repository-owned harvest and provisioning work, and records the exact local
executions, start time and deadline. Its terminal frontend removes and joins
input/render work before acknowledging terminal release. Only after that durable
acknowledgement and a successful repository lease claim may the successor draw
or consume input. Only the successor ticks, claims, runs janitor/harvest and
launches runners. Execution leases remain with existing local runners; remote
executions detach immediately. Their exact instances and recorded guest runtimes
are captured separately on `dispatcher.handoff-started.remoteBuilds`. This
authorization work survives local retirement completion and late attachment;
it never adds to local drain counts or delays predecessor exit. Guests retain
their leases and heartbeats and request neutral relaunch after their current
phase completes. The successor re-attaches with refreshed guest bytes.

A draining predecessor supervises its captured local executions until they settle
or `policy.upgradeDrainSeconds` (900 seconds by default) elapses. The deadline
tracks accepted live policy changes relative to the original start. Remaining
local sessions suspend through the normal durable native-resume path before
process-group cleanup. Cutover uses this suspension path immediately and waits
for predecessor stop before takeover. Retirement completion records drained and
suspended counts separately from takeover. A successor reconstructs unfinished
retirement from execution leases and durable build facts after predecessor death.
An unrelated dispatcher taking the lease still causes ordinary supersession and
teardown.

With rollback-capable launcher and generation peers, three failed successor exits
within ten minutes of the original durable takeover restore the immediately previous
cached runtime. The first two failures restart the same runtime without repeating
preflight. Preflight failures never count; outside that window ordinary failure
exit behavior applies. Rollback goes back one runtime only. The launcher opens no
store: it passes a validated, versioned recovery context to the restored generation,
which records `dispatcher.runtime-rolled-back` under repository authority and holds
the failed target for that launcher lineage. Store compatibility changes, resolution
errors and disabling/re-enabling upgrades do not clear this hold. A successfully
resolved different target records `dispatcher.rollback-hold-cleared`; a fresh operator
launch starts a new lineage. Both previous and held runtimes remain protected from
cache pruning. Existing phase executions keep their leases and continue on the
restored runtime at the next boundary; unreadable decisive facts defer a build with
attention before any action. Peers without negotiated rollback capability retain
existing failure behavior and report that capable runtimes are required.

Repository status shows the current generation's resolved target and latest
outcome, the live handoff, and the latest settled outcome from an earlier
generation; a failure that later evidence replaced is marked superseded.
`dispatcher.upgrade-target-resolved` records the first successful resolution and
later changed observations, including equal-content advances. Its source mode,
base and target SHA remain visible separately from the running commit and earlier
handoff/failure facts. Repeated identical polls append no resolution facts.

Repository status exposes both generations, mode, takeover, outstanding draining executions and deadline, plus the current target and the latest failure, marked superseded once a later different target or generation replaces it. Upgrade
failure is repository attention, naming the target and reason. Resolution/install
failure leaves the running generation active and suppresses the same failed input
until target or selected-store compatibility evidence changes or a fresh operator launch. Unrelated base advances do not
retry failed installs. Operator stop always wins over replacement startup.

Set `automatic = false` to cancel pending preparation and retain manual restart
behavior. A launcher contract change also requires a manual restart. A legacy v1 launcher
without overlap supervision requires restart before another automatic adoption. `--once`,
origin-mode dispatch and direct development presentation modes do not auto-upgrade.
`ab upgrade` still updates the pin/installation and merges skills locally, commits
when eligible, and never pushes. Pinned dispatchers follow after that commit
reaches the base branch; installed-mode dispatchers follow their replaced install.
Source-mode dispatchers follow changes to packaged inputs merged to the base,
including shipped canonical skills, without a version bump.

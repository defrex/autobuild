---
title: "Writing a plugin"
group: "guides"
description: "Build, contract-test, package, and publish an Autobuild infrastructure adapter."
label: "Plugins"
order: 7
---

# Writing a plugin

A plugin is a trusted Bun module, loaded in-process from the consuming repository, that connects Autobuild to another ticket tracker, agent runtime, workspace system or forge.

Install Autobuild in the target repository with `bun add -d --exact @defrex/autobuild`; `ab <command>` below means `bun ab <command>` there.

**Definition of done for an adapter: the unchanged shared contract suite for its port passes.** Interface conformance or a clean `ab plugin doctor` is not enough.

## 1. Choose the port and preserve its semantics

Import public types only from `@defrex/autobuild/plugin-sdk`; internal module paths are not API.

| Port | Manifest map | Factory returns | Selected by |
|---|---|---|---|
| `ticket-source` | `ticketSources` | `TicketSource` | `[tickets].source` |
| `agent-runtime` | `agentRuntimes` | `RuntimeRegistration` | `[roles.*].runtime` |
| `workspace-provider` | `workspaceProviders` | `WorkspaceProvider` | `[workspace].provider` |
| `forge` | `forges` | `Forge` | root `forge` key |

All four manifest maps have production selectors. Omitted forge and workspace selectors default to builtin `github` and `git-worktree`; roles keep normal runtime inheritance.

`BuildStore` and `BlobStore` contract types are exported for remote-server authors, but BuildStore is **not** an in-process manifest map: implement the language-neutral remote store protocol and run its conformance path. The optional `BuildStore.getLatestArtifactMeta` capability must return only the latest metadata in constant-size reads without loading blob content or listing revisions; omit it when unsupported. `TelemetrySource` is a frozen port type with no plugin registration surface in this release.

### `ticket-source`

Lists, gets and claims tickets to start builds; receives comments, transitions, creates and updates. Owns lifecycle names, dependency completion, idempotent creation with a stable external creation-key projection, and partial-list diagnostics. A build never consults it mid-build. The dispatcher reads tickets and adds blockers to validate a declared ticket wait, and while any ticket wait is open it makes one batched `dependencyStates` read — once per tick on unbounded passes, and on the `ticketScanIntervalSeconds` cadence (or immediately when carried) on bounded (hosted) passes — to release waits whose tickets completed and escalate waits on rejected or deleted tickets. Not artifact storage.

### `agent-runtime`

Wrap an `AgentRunner` that supports:

- start, continue and end, with complete transcripts and usage
- per-turn environment refresh, and cancellation that keeps an endable handle for transcript deposition
- typed failures: verbatim message, retry-compatible `permanent` bit, optional `cause: availability | exhaustion | credentials | configuration` routing evidence
- the distribution-managed `ab` launcher

Declare served model prefixes and a default. Optional tool-free `oneShot` sits beside the runner interface. An optional `startPrompt(opts)` returns the exact first message `start` sends, which the kernel records on `session.started`.

### `workspace-provider`

- Provision an absolute, writable working copy for the requested branch; return durable base evidence.
- Resume an intact branch non-destructively, never silently re-cut from a newer base. Rematerialize a lost copy. Make release idempotent.
- Optional `provision.publication` supplies a durable confirmed SHA and known cache tips for authoritative readback and cache repair. Preserve unknown unpublished work.
- Optional `provision.fresh: { owner }` marks a build's first provision. A pre-existing branch of that name is not the build's work: never return it as the base unless you hold your own creation receipt for `owner` (stable across that build's retries). Cut from `baseBranch` and keep the old tip recoverable. Providers that ignore it rely on claim-time deduplication.
- Optional `provision.signal` is the invocation's teardown token: abort in-flight provisioning promptly and record nothing; the dispatcher records the abandonment. Optional `provision.onProgress({ stage, step? })` reports each stage just before it runs, so a teardown can name it; it must never block or throw.
- Optional `localBranchExists(repo, branch)` reports a local `refs/heads/<branch>` in the checkout you create branches in, and throws when the probe fails. Dispatch calls it only at claim time and skips such a slug. Omit it when your branches aren't local; `remoteBranchExists` covers those.

### `forge`

- Kernel-owned regular pushes, idempotent PR opening, PR-state projection, gated and ungated auto-merge, head-guarded squash merge, and comments. Agents never receive forge credentials or push.
- API 1.2: optional idempotent `closePr` and `deleteBranch` for abort cleanup. `closePr` must preserve a racing merge. Without them, cleanup stays visibly pending.
- Optional `prAttachments` hosts images; the text-only path must work without it.
- Optional `closesIssues: true` declares that closing keywords reaching the default branch close issues. Only then does the kernel pass `issueLinks` (`{ issue, intent }[]`). For a leaf aimed at the default branch it passes the build's sealed links to `openPr` and in `BuildLandingOptions` to `setAutoMerge` and `squashMerge`. Compose them with the SDK helpers: `neutralizeClosingReferences(title, links, { repository })` for the PR title and squash headline, `withIssueKeywords(body, links, { repository, trailers: false })` for the PR body so it ends with the `Closes #N` / `Refs #N` lines, and `landingMessage(message, buildSlug, links, { repository })` for the landed message, which puts the keyword paragraph before the trailer block. `repository` is `owner/name`, so qualified references to other repositories are left alone. Compare an already-applied landing request against the same composition, or auto-merge churns. The kernel calls `setAutoMerge(…, true, options)` on every eligible poll while a request is armed: return `applied` without mutating when the armed method and message match, and call `options.canApply()` before any mutation that repairs them. Without the flag no links are passed and none are written. A leaf aimed at a node passes its links to `openPr` with every intent `refs` (and none to the landing calls), a root node's PR receives the node's own links merged with its landed children's union, and a nested node's PR receives that set with every intent `refs`. When `openPr` adopts an existing open PR for the head and links are present, converge it: neutralize the existing title, recompose the existing body with `withIssueKeywords`, write only the fields that changed, and confirm by readback, without replacing the title, prose or merge message. To keep a node's PR current, implement the optional `updatePrIssueLinks(workspacePath, number, issueLinks)`: read the PR, neutralize its title and compose its body with `withIssueKeywords(body, links, { repository, trailers: false })`, write only when either changed, re-read and throw when the readback disagrees or the PR is not open. Without the method a node's set is recorded but never written.
- A forge that cannot arm a gated root landing natively may return `polling` from `setAutoMerge(…, true, options)`, with `headSha` and `clear` true only when the forge reports the PR clear to merge at that head, or `human-merge` when the base requires a merge queue. The kernel then squashes a clear PR with `options.requireClearState`. Honour it: re-read the PR, refuse with an ordinary error unless it is still clear at the expected head, call `options.canApply()` immediately before the merge request, and raise the forge's refusal of that request as the SDK's `ForgeRejection`, which settles the landing as awaiting a human merge. Never rely on the forge refusing a premature merge.

### Reconcile rewrites

Reconcile requires the optional grouped `Forge.rewrite` capability:

1. Snapshot the actual build branch into a build-private ref.
2. Publish immutable exact-SHA refs under `refs/autobuild/archive/<slug>/<sha>`. Remote
   archives also publish commits present only on the remote: GitHub uses create-only
   Git-reference REST creation when the workspace lacks the commit, retaining guarded
   Git pushes for local objects. When a non-branch Git push of the archive ref is
   refused (not a transient failure), GitHub creates the identical ref through the same
   REST call; the readback still decides. Exact remote readback confirms publication, then a
   non-shallow fetch of only that exact archive ref (without tags, configured refmap
   expansion or a depth limit) restores missing commits and their missing ancestry,
   writes no shallow boundary, leaves an already-shallow repository's existing
   boundaries unchanged, and verifies the commits locally before returning.

   Failure classes from `archive`:

   | Failure | Throw | Kernel response |
   |---|---|---|
   | Refusal (namespace, permission, policy) | a plain `Error` | Leaf: BuildStore copy or warning, rewrite proceeds. Node: stops. |
   | Immutable ref already names a different SHA | `ArchiveConflictError` (SDK, with `isArchiveConflict`) | Never retried, never a fallback |
   | Transient transport or rate limit | `ForgeFailure` / `ForgeRequestDeferred` | Retried |
3. Replace the explicit branch, leased on an explicit expected remote head.

- Return `lease-mismatch` separately from transport, auth and policy failures.
- If the CAS succeeds but another writer advances the branch before readback, return `lease-mismatch` with `rewritten: true` and the observed `actual` head. The kernel records the write and retries without claiming completion.
- After an acknowledged replacement, reattach the matching detached workspace HEAD to the build branch so later publication works.
- Never overwrite unknown work or fall back to merging, ordinary pushes, archive branches or tags.
- Older forge plugins still load; reconcile refuses them actionably.
- Remote workspace providers also need trusted `WorkspacePublication.rewrite` after guest teardown; ordinary `publish` can't publish a restack.
- `WorkspacePublication.rewrite` input may carry `retain({ exec, workspacePath, archive, ref, sha })`. When present, call it once per `archives` entry instead of `archive`, passing your trusted Git transport; it owns the leaf fallback and does not throw for a refusal. A provider that ignores it archives strictly.

### Destination observation and ancestry

`remoteBranchSha(branch)` must read the authoritative forge branch. Its absence
or failure defers observation; there is no host-checkout fallback. The optional
`isCommitAncestor(ancestor, descendant)` compares immutable full OIDs: return
false only for a proven non-descendant, and throw for missing objects, transport,
authentication, malformed responses or rate limits. Missing capability withholds
new replay requiring proof. GitHub uses exact-SHA comparison; local-git requires
an explicit served `repoRoot`. Unknown ancestry never authorizes replay.

The optional `remoteBranchExists(branch)` returns false only for proven absence
and throws on failure. Dispatch uses it at claim time to skip slugs whose build
branch another store already published, and to recognize a target node branch
another store opened. A throw during slug selection fails that claim: no build
is created and the ticket is handed back to retry on a later tick, never named
without the check. A throw while diagnosing a target node leaves the plain
pending diagnostic. Without the capability, slugs are deduplicated against the
local store, plus local branches when the workspace provider implements
`localBranchExists`, and the dispatcher records a startup warning.

Stores may expose `getNodeRewrite(node, previousHead, beforePrevious)` as a bounded point
lookup of a durable `node.rewritten` receipt. Built-in adapters index these
validated publication facts atomically with append, including transactional
deposits. The dispatcher uses at most 64 hops per baseline to prove kernel node
restacks and records `target.moved.lineage` for scoped runners. There is no
history-download fallback when the capability or a receipt is absent.
With `beforePrevious`, return the publication immediately preceding the latest
receipt keyed by that previous head, using indexed cursor and result lookups.
This lets lineage proofs cross forward sibling landings between restacks; every
intervening forward gap still requires immutable ancestry proof.


### Workspace preservation

Remote providers expose trusted `WorkspacePublication.preserve` and
`recoverCandidate`; local providers may supply `WorkspaceProvider.preservation`
without changing the remote-publication discriminator. `recoverCandidate` may
receive `replayBase` and `targetBranch`: fetch the published target before
applying a thin replay pack whose base is missing, and return true for an
available leaf candidate even when archiving it is refused. Missing capabilities fail
safely at destructive boundaries. `WorkspaceRecovery.fence(handle)` reports
confirmed, absent, or unknown without deleting an environment or its snapshots.
Outside merged completion, dispatcher-authorized reap follows only the durable
fence and preservation/loss receipt. `provision` accepts exact `restoration` heads; branch ancestry must be
verified, and detached producer objects must never overwrite the named branch.
`provision` also receives `restorationArchives`: `local` for the local-git
forge, whose repository already holds the archive refs and must not be fetched
from, and `remote` otherwise, in which case a provider sharing the repository
must fetch each exact archive ref from origin before verifying it.
`preserve` receives `replaced`, and `provision` receives `restorationReplaced`:
the build's bounded record of the latest 64 shas recorded rewrites replaced.
A branch head equal to or contained in one of them is superseded. Preserve
archives it only as a producer; provision skips it before any branch mutation
and reports each skipped head, as `contained` or `superseded`, in the result's
`restorationSkipped`. The dispatcher demotes exact matches itself, so a
provider that ignores these fields stays safe. `preserve` also receives
`neverExecuted` when no execution ever started in the environment: a missing
base, `HEAD`, branch, or candidate object then means nothing to preserve rather
than an error. A provider that ignores it stays strict, and cleanup fails safely.
`preserve` may also receive `retain({ exec, workspacePath, sha, base })`: when your
archive transport refuses a head's archive ref, call it with your trusted Git
transport. It keeps the head as a BuildStore copy and resolves to the copy's
exclusion base; record the head with that `storeBase` in place of `remoteRef`.
It throws when the head cannot be kept; rethrow so release is refused. A
provider that ignores it preserves strictly. Abort cleanup is one exception:
when preservation fails, the dispatcher records the commits as lost
(`workspace.commits-lost`) and releases anyway. Merged completion is the other:
the merged commit is on the target, so the dispatcher records `build.completed`
first, then reaps the workspace with no fence, `preserve` call or resume. A
pending publication passes the merged pre-release guard before reap. For a
merged build, `reap` can rely only on that guard having run and on the build
being terminal; it must not expect a fence or receipt, and a reap that cannot
finish stays pending and is retried on later janitor visits. Every other
release keeps the strict ordering above. A `restoration` head may name
`storeBase` instead of `remoteRef`. Then `provision` receives
`restoreStored({ exec, workspacePath, sha })`: when the commit is absent, call
it with your trusted transport, and fail provisioning when it resolves false.
The store is read dispatcher-side, so the guest never holds store credentials.
Provision/start failures signal `WorkspaceCleanupRequired` rather than deleting
or implicitly recreating an existing checkout. A confirmed `snapshot_not_found`
lookup, or a resume refused because no snapshot is available, establishes
filesystem absence, while retaining the stale name for
dispatcher-authorized deletion. Other provider failures remain unknown and must
never be converted into loss evidence. Credentials stay in trusted transport policy,
never guest environment or agent commands.

### Publication readback

Publication succeeds only when an authoritative branch-head readback equals the frozen intended SHA, including recovery after a failed push. Unconfirmed candidate ancestry never proves publication.

- `pushBranch(workspacePath, branch, sha?)` receives the frozen SHA from kernel callers and stays fast-forward only. Legacy callers may omit the SHA to select HEAD.
- `confirmPublication` inspects the authoritative head and refreshes caches only on an exact SHA match. Kernel callers refuse adapters lacking it before pushing.
- Remote-backed local refs are caches: set them unconditionally after confirmation, fetching the advertised ref if objects are missing, without resetting checkout files. `localExpected` is historical input only. Local-git's shared ref database stays authoritative and keeps CAS.
- Hosted `WorkspacePublication` must provide authoritative `isPublished`, and confirm after writing and before retrying.
- Remote inspection must not resume a stopped guest or run commands in it; refresh the guest cache inside trusted publication before stopping it. Missing inspection fails actionably.

### Forge failures and request accounting

API 1.8 adds optional forge failure classification. Import `ForgeFailure` and `isForgeFailure`, plus the types `ForgeFailureDetails`, `ForgeRequestObserver` and `ForgeRequestContext`, from `@defrex/autobuild/plugin-sdk`.

```ts
// Rate limit, with a valid ISO reset timestamp:
throw new ForgeFailure(message, { kind: 'rate-limited', resetAt })
// The limited request carried no credential: say why, so the limit stays local
// to the caller instead of pausing the repository:
throw new ForgeFailure(message, { kind: 'rate-limited', resetAt, unauthenticated: reason })
// Retryable transport error:
throw new ForgeFailure(message, { kind: 'transient', retry: 'retryable' })
```

- Don't classify ordinary policy and permission refusals; they remain deferrals. Never include credentials.
- The `forgeFailure: 'autobuild.forge-failure.v1'` discriminant and validated details work across separately loaded SDK copies. Arbitrary legacy errors aren't classified.

Optional `Forge.observeRequests(observer): () => void` returns a disposer and calls each observer once per wire request, including failures and pagination.

- Pass `ForgeRequestContext` with the build slug, or `{}` when unknown; the host fills missing attribution from its current build-scoped operation, else the request is repository/unattributed. Capture context before awaiting transport; notify after the outcome.
- Credential discovery and skipped calls are not provider requests.
- Optionally add `rateLimit: { resource, limit, remaining, resetAt }` from the response's primary rate-limit headers (`resetAt` as an ISO timestamp), including on 304s and limited failures; omit it when the response carries none, and never make an extra request for it. The host carries the latest valid reading per resource in tick telemetry and `ab repository status`.

| `outcome` | Request |
|---|---|
| `restPrimary` | REST HTTP response other than 304 |
| `restNotModified` | REST 304 |
| `graphql` | GraphQL call, including failures |
| omitted | network failure (no proven REST debit) |

```ts
observeRequests(observer: ForgeRequestObserver) {
  this.observers.add(observer)
  return () => { this.observers.delete(observer) }
}
// Capture context before awaiting the transport. After response/failure:
for (const observer of this.observers) {
  observer({ build: context.build, ...(outcome ? { outcome } : {}) })
}
```

Declare `apiVersion: '^1.8.0'` for these capabilities. Legacy 1.x plugins load without observers and show unavailable counts.

### Read scopes

Forge optimizations that don't change the required plugin API version:

- **`withReadScope(work)`** wraps a dispatcher tick, sharing promises and observations across builds; tears down on rejection too. Operations outside the scope stay independent.
- **`primeNodeReads({workspacePath, parent, head, prNumber?})`** seeds opened-node facts. Non-cooldown failures emit a diagnostic and fall through to ordinary stage reads, preserving recovery when the previous parent disappeared.

Invalidate observations before writes, including uncertain writes and Git pushes. Acknowledgement and readiness reads stay fresh. Branch and ref endpoints share normalized facts, never HTTP validators.

### Forge CI

The optional **`inspectHeadChecks(workspacePath, sha)`** reports CI at exactly `sha` as `{kind: 'known', failing, pending}` or `{kind: 'unknown', reason}`. Report a failing set only when the provider proves it, and `unknown` when a listing is incomplete with no visible failure. Throw on transport, authorization, rate-limit or parse failure. The dispatcher treats a throw, or a forge without the capability, as unknown CI: never green, never red. Report the live PR head as `headSha` on an open `getPrState` result when the provider has it, so a moved head clears an older failure. Keep the read cheap; it runs on every janitor poll of a finished leaf.

### API versions

A plugin relying on a capability declares an `apiVersion` range containing its version (for example `^1.5.0`). Legacy plugins without newer fields keep working.

- **1.2** Forge `closePr` and `deleteBranch`.
- **1.3** `AgentRunner` failure `cause` and the `exhaustion-failure` contract scenario. Without `cause`, `permanent: false` is eligible for a configured alternate; `permanent: true` stops the chain.
- **1.4** Optional `Ticket.creationKey`: the stable external create/adoption key, projected from `create`, `get` and `listReady`, correlating ready tickets with durable Harvest reservations while blocker recording is unfinished. Legacy tickets may omit it.
- **1.5** `path` is the path in the workspace environment; set optional `localPath` only when the dispatcher can reach that same copy directly. Workspace-owned executors receive the durable provider locator as `BuildExecutionStart.workspaceRef`; local PID supervision stays host-owned.
- **1.7** Workspace factory seams.
- **1.8** Forge failure classification and request observers.
- **1.9** Optional native ticket-source paging (`listPage`); older sources retain operator slicing.
- **1.10** Optional ticket-source ready-assignee capability (`readyAssignee`, with `prepareReadyAssignee`, `readyAssigneeRefusal` and `describeReadyAssignee`); sources without it refuse `[tickets].readyAssignee`. Also optional targeted ticket listing (`listTargeting`); older tree sources are observed through `listAll`.
- **1.11** Optional ticket-source search (`search`); callers refuse sources without it and never fall back to a listing.
- **1.12** Host-provided factory-context `fetch` and `invocationSignal` for bounded-invocation cancellation.
- **1.13** Optional ticket completion listing (`completionPaging`, with `TicketPageCriteria`, order `completed` and the `TicketCompletionRangeTooBroad` refusal), and the listing-time `Ticket.resolvedAt` and `Ticket.targetTitle`; callers filter the exhaustive listing for sources without it.

## 2. Create a repository-local module

```text
my-repository/
├── autobuild.toml
└── autobuild-plugin.ts
```

Use `import type` for SDK symbols that are only types:

```ts
import type {
  AutobuildPluginManifest,
  ForgePluginFactory,
} from '@defrex/autobuild/plugin-sdk'
import { AcmeForge } from '@acme/forge-client'

const createForge: ForgePluginFactory = ({ config, env, repoRoot }) => {
  const token = env.ACME_FORGE_TOKEN
  if (!token) throw new Error('ACME_FORGE_TOKEN is required')
  return new AcmeForge({ token, config, repoRoot })
}

export default {
  name: 'acme-forge',
  apiVersion: '^1.2.0',
  forges: { acme: createForge },
} satisfies AutobuildPluginManifest
```

### The manifest

Every module default-exports one strict `AutobuildPluginManifest`:

- **`name`** Nonblank diagnostic and ownership identity; need not equal the npm package name.
- **`apiVersion`** A semver **range accepted by the plugin**, not its package version: the narrowest range containing the host plugin API you ran contracts against. `ab plugin list` reports it beside the host version; invalid or incompatible ranges fail loading.
- **Registration keys** Only `ticketSources`, `agentRuntimes`, `workspaceProviders` and `forges`; unknown fields fail validation.
- **Adapter names** Register verbatim. Declare `__proto__` computed, `{ ['__proto__']: factory }`; a plain `__proto__:` key sets the prototype. Parsed maps have a null prototype, so undeclared names read `undefined`. Blank or whitespace-only names are rejected.
- **Registrations** A bare adapter factory, or `{ factory, contract: { factory, live? } }` whose contract factory returns that port suite's fixture factory. Ticket-source descriptors may declare a deduplicated `requiredEnv` list; the host rejects missing or empty credentials before invoking the selected factory.

### Factory context

Every adapter and contract factory receives `{ config, env, repoRoot }`: read-only `config`, the process `env`, and `repoRoot`, the absolute consuming-repository root.

Ticket-source, forge and workspace-provider factories also receive `fetch` and `invocationSignal` from a host that provides API 1.12. A bounded dispatcher invocation (the hosted cron) cancels requests at its deadline through them:

- **`fetch`** Use it for provider HTTP. Every request is cancelled at the current invocation phase's deadline, together with any `init.signal` you pass; outside a bounded invocation it is plain `fetch`.
- **`invocationSignal()`** Call it at request time, not at construction, for other transports (SQL clients, subprocesses, SDKs with their own HTTP). It returns `undefined` outside a bounded invocation.
- An adapter that ignores both still works, but at the deadline its requests are abandoned rather than cancelled.

| Port | `config` |
|---|---|
| ticket-source | the existing strict `[tickets]` fields; no untyped plugin-options table |
| workspace-provider | the open `[workspace.config]` table, the only place for adapter-owned settings |
| agent-runtime, forge | an empty object |

Workspace-provider factories also receive optional host-derived seams (API 1.7), absent when the call site has none; ignoring them changes nothing.

- **`storeRef`, `delegateCredential`** Store URL and credential-exchange callback; guaranteed when the registration declares `capabilities.storeRequirements`. In a bounded invocation the exchange goes through the host `fetch`, so it is cancelled at the deadline too.
- **`runtimeReferences`** The host's effective runtime routes.
- **`origin`, `remoteBranchHead`** Checkout-less readers; when absent, fall back to host `git` from `repoRoot`.

Remote workspace factories must call `delegateCredential(storeRef, undefined, target)` for per-resource grants before provisioning or launching guests; parent authority stays in host composition.

- `storeToken` is retired and never supplied; factory environments exclude `AB_TOKEN`. Plugins that forwarded it must migrate to the callback and fail closed without it.
- Launch credentials travel through the separate transient execution-auth argument, never serialized execution identity.

### Configure and resolve

List module specifiers at the TOML root, before any table, and select adapters:

```toml
plugins = ["./autobuild-plugin.ts"]
forge = "acme"

[tickets]
source = "file"
readyState = "ready"
```

- Repository-path specifiers resolve from the config-bearing root, which is the immutable build worktree in scoped phases.
- npm package specifiers resolve from the consuming main checkout's installed dependencies first, then from the Autobuild installation the CLI runs from.
- Install extensions in the consuming repository with `bun add -d --exact @defrex/autobuild-<extension>`; a repository copy wins over an installed one, and missing packages fail and are never installed automatically.
- Specifiers must be unique: an exact repeat fails config validation before any plugin loads, naming the value and both positions.

### Loading rules

- Modules load in declaration order; registration is atomic per manifest.
- Resolution or evaluation failure, a missing or malformed default export, an incompatible API range, or a collision fails before any claims or builds.
- Within one port, builtin and earlier-plugin names can't be shadowed; a collision names the adapter and both owners. Different ports may share a name.
- Plugins are trusted like configured shell commands: Bun evaluates them in-process with repository authority and no sandbox.

### Cached dispatcher generations

In a cached dispatcher generation, selection uses the same roots, but selected external plugin code and its installed dependency closure are copied into an immutable auxiliary snapshot.

- ESM, CommonJS `require`, delayed imports, export-from and module-anchored `createRequire` all resolve the core package, SDK values and classes included, to the same frozen runtime, without loader hooks or source transforms.
- Repo-path modules copy their literal import closure and literal `new URL(..., import.meta.url)` assets, not the checkout or unused dev dependencies. Packaged plugins keep their package's assets and dependency graph.
- Package-relative assets stay beside copied modules. `import.meta.url` and filenames name the snapshot; cwd and factory `repoRoot` remain the consuming checkout. Explicit absolute paths stay plugin-controlled external resources.
- Snapshots use neutral compiler boundaries; cached Bun entrypoints pin the core config with `--no-install --tsconfig-override`. Autobuild-owned compiler chains can't escape the runtime; installed third-party development configs are preserved byte-for-byte.
- New selections can prepare new snapshots without changing the generation's core identity. Live plugin processes keep their core runtime independently of Store leases.
- Plugin-loading CLI calls reclaim dead snapshots, so edits between phase commands don't pile up checkout-sized copies.

Noncached consumers follow the separately loaded SDK compatibility rules in section 1.

## 3. Keep secrets out of source and config

- Never put credentials in `autobuild.toml`, the manifest, committed fixtures or contract output.
- Read them from the factory's `env` (for example `env.ACME_FORGE_TOKEN`), document the required environment variables, and keep local values in ignored env files or a secret manager.
- Validate credentials when the selected adapter or live fixture is created, not at module top level, so registration stays lazy and diagnostics can inspect unrelated adapters. Ticket-source descriptors should declare `requiredEnv`; other ports check in their factories.

## 4. Add the contract harness first

A contract-bearing registration:

```ts
const manifest = {
  name: 'acme',
  apiVersion: '^1.2.0',
  ticketSources: {
    acme: {
      factory: createAcmeTicketSource,
      contract: { factory: createAcmeTicketContract },
    },
  },
} satisfies AutobuildPluginManifest
```

The contract factory returns a `TicketSourceContractFactory`, `AgentRunnerContractFactory`, `WorkspaceProviderContractFactory` or `ForgeContractFactory` (harness types from `@defrex/autobuild/plugin-sdk`). The host runs the unchanged shared suite; don't copy, wrap, skip or weaken its assertions.

Contract fixtures must:

- isolate resources (UUID-namespaced records, branches, PRs, sessions or workspaces)
- expose the independent controls and probes their harness type requires
- clean up in `cleanup`, even after an assertion failure
- make retries and release idempotent where the port requires it

A fixture that contacts a provider or mutates external resources must declare `contract: { factory, live: true }` and runs only with an explicit opt-in:

```sh
AB_RUN_LIVE_PORT_CONTRACTS=1 ab plugin test forge acme
```

Author loop:

```sh
ab plugin list
ab plugin doctor
ab plugin test ticket-source acme
```

| Command | Does |
|---|---|
| `list` | builtins and configured registrations: provenance, resolution, API compatibility, contract availability |
| `doctor` | loads every configured module, nonzero if any fail; not a semantics check |
| `test` | runs the unchanged suite for one port and adapter, forwards per-test output, returns its exit status |

Repeat after every adapter change until the suite is green, with the live opt-in when applicable.

## 5. Zero-network wiring walkthrough

This scratch example proves module resolution, manifest spelling, configuration and the TicketSource contract bridge offline. It uses Autobuild's reference fake, so it is **only a wiring exercise**; your real adapter's harness must still pass the same suite.

Create `autobuild-plugin.ts`:

<!-- plugin-authoring-walkthrough-module:start -->
```ts
import { FakeTicketSource } from '@defrex/autobuild/plugin-sdk'
import type {
  AutobuildPluginManifest,
  TicketSourceContractFactory,
  TicketSourcePluginFactory,
} from '@defrex/autobuild/plugin-sdk'

const createSource: TicketSourcePluginFactory = () => new FakeTicketSource()

const ticketContract: TicketSourceContractFactory = async () => ({
  source: new FakeTicketSource([], {
    createState: 'Triage',
    doneState: 'Done',
  }),
  states: { ready: 'Ready', claimed: 'Doing', completed: 'Done' },
  editableLabel: 'contract',
})

export default {
  name: 'walkthrough',
  apiVersion: '^1.2.0',
  ticketSources: {
    walkthrough: {
      factory: createSource,
      contract: { factory: () => ticketContract },
    },
  },
} satisfies AutobuildPluginManifest
```
<!-- plugin-authoring-walkthrough-module:end -->

Create `autobuild.toml`:

<!-- plugin-authoring-walkthrough-config:start -->
```toml
plugins = ["./autobuild-plugin.ts"]

[tickets]
source = "walkthrough"
readyState = "ready"
```
<!-- plugin-authoring-walkthrough-config:end -->

Then run:

```sh
ab init
ab plugin doctor
ab plugin list
ab plugin test ticket-source walkthrough
```

`ab init` keeps the existing config and vendors this guide. Doctor and list show the `walkthrough` plugin and adapter; the contract run exits zero.

## 6. Package and publish when reuse warrants it

A repository-local module needs no packaging. An npm plugin needs one public module plus ordinary test and typecheck setup:

```text
acme-autobuild-plugin/
├── src/index.ts
├── package.json
├── tsconfig.json
└── bun.lock
```

Replace `<tested-version>` with the exact Autobuild release your contracts passed against: the version `bun add -d --exact @defrex/autobuild` recorded, also the first line of `ab --version`. That output's plugin API line is the version your `apiVersion` range must contain. Keep the peer at that tested release; widen it to a range only after the unchanged contracts pass on each added host.

<!-- plugin-authoring-package-manifest:start -->
```json
{
  "name": "@acme/autobuild-plugin",
  "version": "1.0.0",
  "type": "module",
  "exports": { ".": "./src/index.ts" },
  "files": ["src", "README.md"],
  "scripts": {
    "typecheck": "tsc --noEmit",
    "test": "bun test",
    "prepublishOnly": "bun run typecheck && bun test"
  },
  "devDependencies": { "@defrex/autobuild": "<tested-version>", "typescript": "5.9.3" },
  "peerDependencies": { "@defrex/autobuild": "<tested-version>" },
  "peerDependenciesMeta": { "@defrex/autobuild": { "optional": true } }
}
```
<!-- plugin-authoring-package-manifest:end -->

- **Dependencies.** Type-only SDK imports erase, so Autobuild is a dev dependency, not a runtime `dependencies` entry. The optional peer names the tested host without loading a second Autobuild copy. Runtime imports, such as the reference fake, need a runtime dependency; never ship the fake as a production adapter.
- **Versions.** Package semver is independent of the host range and `apiVersion`. On an incompatible host plugin API, update adapter and contracts, change the range once they pass, and version the package by the user-visible compatibility change.

Before publishing:

```sh
bun run typecheck
bun test
npm pack --dry-run
npm pack
# inspect the tarball, then install that exact .tgz in a scratch consumer
npm publish --access public
```

1. Check the dry-run and tarball file lists for source, secrets, local fixtures and missing exports.
2. Install the tarball in a scratch consuming repository with `plugins = ["@acme/autobuild-plugin"]`.
3. Rerun `ab plugin doctor`, `ab plugin list` and the contract command.

Drop `--access public` when the registry or access policy says otherwise.

Official npm references: [`package.json` fields](https://docs.npmjs.com/cli/v11/configuring-npm/package-json),
[`npm pack`](https://docs.npmjs.com/cli/v11/commands/npm-pack), and
[`npm publish`](https://docs.npmjs.com/cli/v11/commands/npm-publish).

## Optional ticket tree capability

Existing ticket sources stay compatible unchanged. Raw `Ticket.kind` is optional; public projections normalize it to `work`.

An adapter opts in with `integrationTree: true` and must:

- implement `listAll(): Promise<TicketListing>` over every state, ignoring ready filters, exhausting pagination and propagating infrastructure failures
- persist `kind?: 'work' | 'node'` and `target?: string | null` on drafts and updates: omitted preserves or defaults, explicit `work` resets kind, `null` clears target
- read targets as source-local canonical ticket ids
- before writing any mixed patch, including revision-checked writes, validate same-source existence, node kind, self and ancestor cycles, corrupt chains, and demotion of a node with children
- expose kind and target in revisions

Optionally (API 1.10), implement `listTargeting(nodeId: string): Promise<TicketListing>`: every ticket in every state whose target is `nodeId`, exhausting pagination and propagating infrastructure failures. It must equal `listAll()` filtered by `target === nodeId`, with diagnostics only for excluded records it read. Integration observation prefers it, so a node's completeness read can cost what its children cost instead of a full scan; a failure never falls back to `listAll`. The shared `describeTicketSourceContract` suite checks the equality for any source that declares it.

Don't opt in unless the source preserves these semantics. Legacy sources get ordinary CRUD; the compatibility facade refuses metadata writes before legacy methods run, and unsupported sources should also refuse metadata at their own write boundary.

## Optional issue links capability

An adapter opts in with `issueLinks: true` and must persist
`issueLinks?: IssueLink[]` (`{ issue: number, intent: 'closes' | 'refs' }`) on
create, update and revision-checked update, return them on every read sorted by
issue number (absent means none), treat an update's set as a complete replacement
where `[]` clears, and include nonempty links in revisions. `normalizeIssueLinks`
validates, defaults intent to `closes` and sorts. Without the flag, the
compatibility facade refuses any write naming links with
`TicketIssueLinksUnsupported` before your methods run, and strips links from reads.

## Optional priority capability

Ticket priority has four levels, highest first: `urgent`, `high`, `normal`
(the default) and `low`. Declare `priority: true` only if you store all four
natively. Then you must:

- persist `priority?: TicketPriority` on create, update and revision-checked
  update; an update that omits it never changes it
- return the level on every read, omitting the field for normal
- include any level other than normal in revisions

Without the flag, the compatibility facade stores priority as labels for you:
`priority:urgent`, `priority:high` or `priority:low`, none for normal. It reads
them case-insensitively (the highest wins when several are present), reports
them as `priority` and never in `labels`, keeps them across labels
replacements, never touches any other label, and refuses label writes,
criteria and `readyLabels` or `createLabels` entries that name one. If your
source records the `node` kind as a label rather than natively, declare
`kindLabel` with that label's name: a kind change written beside a priority
then adds or removes it. A raw source used outside the facade
without the flag refuses any level but `normal` with
`TicketPriorityUnsupported`.

The dispatcher claims ready tickets by level, urgent first and low last, each
level in your listing order and ahead of lower-level builds waiting for a
slot. The SDK exports `TICKET_PRIORITIES`, `ticketPriority` (absent reads as
normal), `dispatchPriority` (the level a ticket is claimed at), `byPriority`
(a stable four-level sort), and, for the label fallback, `priorityLabelSource`,
`PRIORITY_LABEL_PREFIX` and `priorityLabel`.

## Optional ready assignee capability

An adapter opts in to `[tickets].readyAssignee` with `readyAssignee: true` and
must then honour `criteria.assignee` in `listReady` (and `listPage`, if
implemented): only tickets assigned to that user are ready, and an unassigned
ticket is never ready while it is set. `"me"` means the owner of the source's
credential; any other value's forms are the source's to define and enforce.
`create` must also honour `options.readyAssignee`, which the dispatcher passes
when it files optimization attempts: assign the created ticket, or the ticket a
creation key adopts, to that user so the same `listReady` includes it, or fail
without recording the create.
Without the flag, dispatcher startup, `ab init --validate` and live reloads
refuse a configured `readyAssignee` with an error naming the source and plugin.

Three optional methods support it:

- `prepareReadyAssignee(): Promise<void>` is called once at dispatcher startup,
  before the loop and never in a tick, whether or not `readyAssignee` or
  `createAssignee` is set.
  Resolve whatever `"me"` needs and memoize it. A credential with no user is a
  recorded result, not a throw; throw only for infrastructure failures, which
  fail startup when `readyAssignee` or `createAssignee` is set and are
  otherwise a warning.
- `readyAssigneeRefusal(value): string | undefined` is synchronous and makes no
  request. Return why the value can't be honoured from what was prepared, or
  `undefined`. Startup and every reload call it, so a refused reload keeps the
  previous configuration.
- `describeReadyAssignee(value): Promise<string>` serves `ab init --validate`:
  return a one-line summary of who the value names, such as `me → @octocat`,
  or throw an error that says how to fix a value that names nobody.

## Optional assignees capability

An adapter opts in with `assignees: true` and must then accept
`assignees?: string[]` on create, update and revision-checked update, where
each entry is a username or `me` (the owner of the source's credential) and an
update replaces the whole set, `[]` clearing it. Return `assignees` on every
read, `[]` when unassigned, and leave it out of revisions. Check each user
before any write and refuse, writing nothing, when one can't be assigned. A
write the provider accepts without the requested assignees must fail rather
than report success, and a retried keyed create that adopts an existing ticket
must leave it with the requested assignees. Without the flag, the
compatibility facade refuses any write naming assignees, including `[]`, with
`TicketAssigneesUnsupported` before your methods run, strips them from reads,
and dispatcher startup, `ab init --validate` and live reloads refuse a
configured `[tickets].createAssignee`, naming the source and plugin.

Callers apply `createAssignee` themselves, so a draft's assignees are always
exact. To support it, implement `createAssigneeRefusal(value)`, synchronous
and request-free like `readyAssigneeRefusal`, and
`describeCreateAssignee(value)` for `ab init --validate`. `"me"` should reuse
what `prepareReadyAssignee` resolved, so a dispatcher never resolves it in a
tick.

Callers likewise union `[tickets].createLabels` into `labels`, so a draft's
labels are always exact. Every source already stores labels, so there is no
capability to declare; refuse any names your source reserves at `create`, as
for any other label.

## Optional ticket paging capability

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

## Optional ticket search capability

Text search is an optional API 1.11 ticket-source capability:
`search?(query: TicketSearchQuery): Promise<TicketSearchPage>`. The SDK exports
the types and the `TicketSearchCursorInvalid` and `TicketSearchUnsupported`
errors.

| Type | Fields |
| --- | --- |
| `TicketSearchQuery` | `text`, optional `state`, optional `labels`, `limit`, optional `cursor` |
| `TicketSearchHit` | `id`, `title`, optional `state`, `labels`, `kind`, optional `target`, optional `priority` (`TicketPriority`) |
| `TicketSearchPage` | `tickets: TicketSearchHit[]`, optional `cursor`, `diagnostics` |

- **Matching.** A ticket matches when every whitespace-separated term of
  `text` occurs, case-insensitively, in its title or body; each term may hit
  either field. A provider-backed source may apply its provider's word matching
  instead.
- **Filters.** `state` resolves as `listReady` resolves it; absent means every
  state, including completed and rejected tickets. `labels` are ANDed.
- **Paging.** `limit` is positive and already bounded by the caller. `cursor`
  is opaque and source-defined; return one only when more matches remain. Order
  is source-defined and stable across pages. Reject a malformed or foreign
  cursor with the SDK's `TicketSearchCursorInvalid(sourceName, cursor)`;
  callers map it to the `search-cursor-invalid` refusal.
- **Priority.** Set `priority` on a hit whose ticket is `urgent`, `high` or
  `low`, taken from the search read itself; `normal` may be omitted.
- **Cost.** Build each hit from the search read itself, never from a follow-up
  read per result. A failure rejects; it never falls back to `listAll`.

Sources that cannot search omit the method. Callers (`tickets.search`,
`ab ticket search`) then refuse with `TicketSearchUnsupported`, naming the
source, before reading any ticket. The shared `describeTicketSourceContract`
suite checks declared search automatically and skips it otherwise.

Hosted cooldown recording rejects observed reset deadlines beyond the 24-hour
admission horizon explicitly; adapters must not shorten or invent a provider
reset to evade this validation. Operator forge-clear is an audited override,
not a successful provider observation. Only limits the dispatcher's own forge
classifies, without `unauthenticated`, record repository cooldown; others are
local to the process and reported as `forge.credential-limited` attention.

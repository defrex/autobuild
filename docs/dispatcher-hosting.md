---
title: "Dispatcher hosting"
group: "reference"
description: "Run a local dispatcher with local or remote workspaces over durable state."
label: "Dispatcher hosting"
order: 11
---

# Dispatcher hosting

## Responsibility

The dispatcher claims eligible tickets, starts and observes build runners, settles publication and merge, and recovers durable work. Local and origin-mode arrangements run the same kernel. Your operator agent acts through the CLI or MCP; Autobuild never starts it.

## Viewing from a local checkout

A plain `ab dispatch` reads dispatch placement once before starting local execution.
For a hosted project it opens the viewer automatically, displaying
`viewer · dispatched by <host>` from the placement origin (including a nondefault
port). `--once`, `--plain`, and `--interval` retain their viewer meanings.
The viewer reads its dashboard from the Store; its one ticket-source read is
the header's triage count, through the source's optional `countStates`.
`--takeover` explicitly dispatches locally, with a warning that it can displace
the hosted dispatcher; it cannot be combined with `--viewer`. Startup intake
flags require `--takeover` when placement selects viewer.

An unreadable placement fails closed with a typed error naming the cause:
use `--viewer` to watch or `--takeover` to dispatch locally. Both explicit modes
skip placement discovery. Older services without the capability and projects
with unknown or nonhosted placement retain local dispatch behavior. Local stores
need no placement request. Failing to resolve the checkout's store selection
(for example, a malformed `autobuild.toml`) is not a placement failure: default
startup reports it as a repository resolution error naming its cause, and
neither explicit mode bypasses it. Origin mode (`--repository` or
`AB_REPOSITORY`) and hosted cron dispatch bypass this check. Placement is a startup snapshot, not a
liveness probe or a polling input.


Humans can watch any arrangement through `bun ab dispatch --viewer`, optionally
adding `--dispatched-by <label>` to name where dispatching runs. An explicitly supplied label is descriptive input. Each frame keeps `viewer` visible; plain
output states it at startup. This mode only reads shared state until an operator
uses a shared-store control. It takes no lease and performs no dispatch work.
Ctrl-C closes the viewer without stopping the dispatcher. `--once` reads one
snapshot, `--plain` selects line output, and `--interval <s>` sets polling cadence.
It requires a checkout and rejects `--repository` and startup intake flags.
See [viewer controls](dispatcher.md#watch-a-dispatcher-running-elsewhere).
Operator agents must not launch it.

## Shipped arrangements

### Local process

<!-- seam-config:start -->
```toml
forge = "github"

[tickets]
source = "file"
readyState = "ready"
```
<!-- seam-config:end -->

```sh
bun ab dispatch
# Or perform one bounded pass:
bun ab dispatch --once
```

Local startup checks selected primary and alternate account sources before
acquiring the repository lease, in both watch and `--once` modes. Missing
credentials refuse startup with every account's source and remedy. Successor
preflight also refuses missing sources and keeps the running generation active.
Unused declared accounts do not block dispatch. See [account admission](accounts.md#dispatcher-admission).

The host needs:

- the runtime CLI, dependencies, Git and check tools ([Workspaces](workspaces.md))
- runtime authentication and forge credentials ([Forges](forges.md) covers precedence)
- credentials for a remote Store or workspace provisioning, if used

A service manager may own the process under an identity with the same configuration and credentials. To restart, stop gracefully and let drain and suspension finish; work resumes from durable state. A restart never answers escalations or grants merge consent. See [the dispatcher lifecycle](dispatcher.md).

Hosted cron ticks hold new account-dependent work behind one durable repository
condition per missing project secret. Use `bun ab secrets set VARIABLE`, or
`bun ab accounts login NAME --project` for refreshing ChatGPT credentials; the
next tick recovers automatically without spending build infrastructure attempts.
Project account slots never fall back to service-environment credentials.
Observation, controls and cleanup continue during the hold.

Each hosted invocation is one bounded pass. Admission and intake get a floor of
every pass that earlier stages can't spend: F = min(max(4p, W/3), W/2) for work
window W and preparation estimate p, with intake's reserve I = min(F/2, p + 15 s)
inside it. The default 210 s window and 30 s estimate give F = 105 s and I = 45 s.
Before the floor, the janitor, the lease sweep and deferred work may each start
items for half of the time left when they begin, the continuations stage for
all of it, and the other stages for a quarter. Admission stops when intake's reserve begins, and intake stops
claiming 5 s before the work deadline so its ticket scan completes. Loops whose items stay listed (settlement,
hand-backs, dispatch recovery, resume and the lease sweep) carry on next
invocation by recording their unreached identities as owed suffixes and
serving them first. Historical cursor positions remain readable and clear once;
canonical pass state emits empty `cursors`.
Priority-ordered loops (node admission, start requests, ready tickets, ticket
waits) keep their order.

The janitor doesn't walk every build. Each pass visits:

- builds still pending from an earlier pass, and last, builds whose visit an
  earlier pass started and did not finish;
- builds that woke since the recorded wake watermark, plus the integration
  nodes their digests target;
- work builds due by now (a janitor backoff, an integration poll, a lease
  expiry);
- builds that wait on the forge (an open PR, or a target that can move): every
  pass, or once per `policy.forgeSafetyPollSeconds` (600 by default) while
  GitHub webhook delivery is verified (see [delivery health](#webhook-endpoint)).

Refresh starts a lazy epoch without build listings. Named reads resolve only
wake/due/pending/duty candidates, local changes and due safety identities. Full,
backstop, owed, identity-coverage and degraded sweeps share the work-build index;
settled history is excluded. Every nonterminal build qualifies for safety
polling. Full discovery seeds the durable schedule, targeted passes preserve
future entries they did not resolve, and overflow owes a sweep. An idle pass
reads zero event rows and writes nothing, at constant store-read cost even in
a fresh process with thousands of parked or settled builds.

A visit's own bookkeeping writes never wake its build again, so an idle pass
visits nothing. A full pass queues every work build and drains them over as
many invocations as it takes; it follows missing pass state, a wake head below
the watermark (a reset store), and a repository wake such as pause, resume, a
setting change or a configuration reload. A backstop sweep visits every work
build at least once per `policy.dispatchBackstopSeconds` (3600 by default).
If the wake reads fail, the pass visits every work build. The watermark,
pending and retried builds, the safety schedule, deferred work and owed suffixes are one latest-only
`dispatcher.pass-state` fact, written at most once per invocation, in
teardown, and only when it changed.

Each pass logs a `stages:` line, plus a per-operation `janitor:` line when it visited builds; see
[a stage keeps stopping at the work deadline](troubleshooting.md#a-stage-keeps-stopping-at-the-work-deadline).
Deferred work is every start a pass admitted but didn't finish (a ticket
preparation, a provision, a launch the work deadline cut, or a stopped-sandbox
recovery); the next invocation runs it first. A ticket preparation that won't
fit, or that the deadline cuts, keeps its ticket and is never handed back to
Ready. A parked leaf build that waited for this pass's intake to rank ticket
claims, when that intake didn't finish, is carried too. A later invocation
decides it without waiting for intake: first, when it can rebuild slot
occupancy from what the pass recorded, otherwise on the lease sweep's ordinary
visit. It's admitted only into a free slot that no recorded higher-level ticket
demand, start request or waiter takes.

A continuation is a build that holds its slot and owes its next run, such as a
leaf between phases or a conflicted node waiting to reconcile. Each pass
launches continuations before it admits waiting builds or claims tickets; only
manual and urgent start requests go first. A continuation the pass doesn't
reach is carried, and the next invocation launches it first. The `stages:` line
counts them as `continuations launched N, carried M`.

### Origin-mode dispatcher with remote workspaces

Commit a remote-compatible configuration to the base branch:

<!-- seam-config:start -->
```toml
forge = "github"
plugins = ["@defrex/autobuild-vercel-sandbox"]

[store]
url = "https://builds.example.com"

[tickets]
source = "hosted"
teamKey = "ENG"

[workspace]
provider = "vercel-sandbox"

[workspace.config]
timeoutSeconds = 2700
environmentVariables = ["AI_GATEWAY_API_KEY"]

[workspace.config.runtimeProvisioning.pi]
install = "npm install --global --ignore-scripts @earendil-works/pi-coding-agent@0.84.4"
preflight = "test \"$(pi --version)\" = \"0.84.4\" && pi update --models"

[roles.default]
runtime = "pi"
model = "vercel-ai-gateway/anthropic/claude-sonnet-4.6"
```
<!-- seam-config:end -->

Run the supported CLI from an HTTPS GitHub origin:

```sh
bun ab dispatch --repository https://github.com/acme/app --plain --store https://builds.example.com
```

Use a remote store that speaks the remote BuildStore protocol.
Connect the project with `ab connect` or supply `AB_TOKEN`. Hosted tickets use
that registered project's team key. Install the Sandbox plugin on the dispatcher
host and replace the example runtime and model with your account's values.
Origin mode reads configuration from the forge and cannot load checkout-relative
plugins. Export push-capable `GITHUB_TOKEN` or `GH_TOKEN`; forge credentials stay
on the host. Sandbox provisioning needs `VERCEL_OIDC_TOKEN` or the durable
`VERCEL_TOKEN`/`VERCEL_TEAM_ID`/`VERCEL_PROJECT_ID` tuple. Guests receive runtime
API credentials allowlisted through `environmentVariables`, nonsecret billing
account placeholders, and scoped Store execution authority. Real account
credentials stay on the host and are applied by provider-scoped egress header
transforms.
See [origin-mode setup](setup.md#running-the-dispatcher-without-a-checkout-origin-mode) and [Workspaces](workspaces.md).

Configured hooks on the hosted dispatcher deployment must be URL hooks: it
rejects command hooks, and delivers URL hooks once their `secretEnv` variable is
set in its environment. See [`[hooks]`](configuration.md#hooks).

Integration nodes need Git on the dispatcher host even in origin mode: the
kernel bare-clones the origin to snapshot, restack, check presence and land.
The hosted dispatcher deployment ships its own self-contained `linux-x64` Git
(its glibc, loader, HTTPS helpers and CA bundle), so it needs only an x86_64
Linux kernel and a writable `/tmp`; see
[shipped Git](../packages/hosted-dispatcher/README.md#shipped-git). Kernel Git
resolves the shipped Git whether the kernel runs it directly or from a shell
pipeline. When the shipped Git cannot run, the dispatcher records one durable
`dispatcher.kernel-git-unavailable` repository condition, node janitors defer
instead of failing per node, and `dispatcher.kernel-git-recovered` ends it.

## Webhook endpoint

A hosted service accepts GitHub webhook deliveries so builds wake when the
forge changes, instead of waiting for a poll.

| | |
|---|---|
| URL | `https://SERVICE/webhooks/v1/github/ENDPOINT`, one random endpoint per project |
| Content type | `application/json` |
| Events | `pull_request`, `pull_request_review`, `check_suite`, `status`, `merge_group`, `push`, `issues` |
| Signature | `X-Hub-Signature-256` under the project's signing key |

### Register the hook

Run `ab forge webhook` from the repository root after `ab connect`. It uses
the saved owner credential and the dispatcher's forge token.

- **The token can manage webhooks:** it creates, verifies or repairs the hook
  and requests a ping. Every hook write sets a known signing key, rotating
  when none is in hand.
- **It cannot:** it prints the payload URL, content type, events and the
  signing key, shown once, to enter in the repository's webhook settings.
  Later runs print a `--rotate` hint instead of the key.
- **Qualifying GitHub tokens:** classic `admin:repo_hook`, `write:repo_hook`
  or `repo`, or `public_repo` on a public repository; or fine-grained
  Webhooks read and write. Repository admin is required in every case.
  Fine-grained and `public_repo` tokens are tried; a refused write falls back
  to manual setup.
- **`ab forge webhook --rotate`** replaces the signing key. When the token
  can manage webhooks, it writes the new key to the hook. Otherwise it prints
  the new key once; replace the secret in the repository's webhook settings
  within 24 hours, while the previous key still verifies. Run it when a key
  is lost, or when the command reports refused deliveries.

**Daily ping.** A dispatcher on a hosted store pings the hook at most once a
day, so a quiet repository still shows recent deliveries. It records
`dispatcher.webhook-ping-reserved` before any forge call; a fresh process
never pings twice in a day.

**Signing key.** The service generates it and keeps it encrypted with
`AB_PROJECT_SECRETS_KEY`, apart from project secrets, so it never reaches a
dispatcher, kernel or guest environment. `ab forge webhook` is its client.
For reference, `POST /webhooks/v1/key` with an
owner credential and `{"version": 1, "repo": REPO}` answers the URL, content
type and events. The key appears in the first answer only. Send
`"rotate": true` to get a new key, shown once. The old key keeps verifying
for 24 hours while you update the hook. If you lose a key, rotate.

**What a delivery records.**

- One `forge.signaled` wake on each affected work build: the PR's build, the
  builds at a commit, every PR build on a merge group's base branch, the
  builds targeting a pushed branch or owning it, and the build that claimed
  an edited or labeled issue.
- Nothing for a push or `synchronize` of a SHA the kernel published for that
  build.
- One quiet `forge.webhook-received` repository event per verified delivery,
  pings included.

**Limits.**

- The handler does no forge, git or provider work. Each visit re-reads
  forge state.
- Unsigned or mismatched deliveries get `401` and are only counted on the key
  record; they write no event.
- Very large `push` payloads can exceed the platform's request limit before
  GitHub's 25 MB cap. The dispatcher's forge safety poll still catches those
  changes.

### Delivery health

The dispatcher widens its forge safety poll only while deliveries prove the
hook works, and narrows it again when they stop.

| State | Means | Safety poll |
|---|---|---|
| Unverified | No verified delivery or ping yet, or the forge isn't GitHub | Every pass |
| Verified | A delivery or ping arrived; a quiet repository stays verified | Once per `policy.forgeSafetyPollSeconds` |
| Degraded | 3 unannounced changes within 24 hours | Every pass, for at least 24 hours |

- **Unannounced change.** A safety poll observes a merge, closed PR, CI
  result, target move or GitHub ticket-target edit with no matching
  `forge.signaled` since the build's previous visit. It records a quiet
  `forge.webhook-unannounced`. Mergeability changes and other ticket sources
  never count.
- **Degraded.** The third within 24 hours records `forge.webhook-degraded`.
  It is attention in `ab repository status` and `ab watch --operator`: check
  the hook's recent deliveries and its subscribed events.
- **Recovery.** The first delivery or ping after the 24-hour hold records
  `forge.webhook-recovered` and widens the poll again.

## Writing your own

There's no hosting plugin port. Invoke the local or origin dispatcher entrypoints with supported Store, workspace and forge adapters, and keep coordination in durable state, never private channels between processes.

See [Writing a plugin](plugin-authoring.md) for adapters and [Build store](build-store.md#writing-your-own) for custom storage.

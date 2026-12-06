---
title: "Forges"
group: "reference"
description: "Choose GitHub or local git and implement safe code publication and merge."
label: "Forges"
order: 9
---

# Forges

## Responsibility

The forge publishes code and represents pull requests.

- **The kernel owns the forge.** Pushes, PRs, comments, merge and merge happen in deterministic code.
- **Agents only commit locally.** They never push or see forge credentials.
- **Publication is exact.** The branch head read back from the forge must equal the intended SHA.

## Shipped adapters

### GitHub

The default, selected explicitly in this complete configuration:

<!-- seam-config:start -->
```toml
forge = "github"

[tickets]
source = "file"
readyState = "ready"
```
<!-- seam-config:end -->

Export a token for the dispatcher:

```sh
export GITHUB_TOKEN='<push-capable repository token>'
bun ab init --validate
```

Credential precedence:

1. `GITHUB_TOKEN`, if nonblank
2. `GH_TOKEN`, if nonblank
3. local `gh auth token` login, checkout-mode local workspaces only

Origin mode and Vercel Sandbox need an exported token. Never forward kernel credentials to guests; private cloning uses a separate read-only identity.

| Permission | Used for |
|---|---|
| Contents: write | publishing branches |
| Pull requests: write | opening and updating PRs |
| Metadata, Administration: read | readiness checks |
| Webhooks: read and write (optional) | `ab forge webhook` and the daily ping on a hosted store |

A classic token on a private repository needs the `repo` scope instead. Validation doesn't guarantee a merge: branch protection, required checks, merge settings and permissions can still defer merge.

### Local git

<!-- seam-config:start -->
```toml
forge = "local-git"

[tickets]
source = "file"
readyState = "ready"
```
<!-- seam-config:end -->

Needs only Git and a writable repository.

- **Pull requests** are JSON records under private `refs/autobuild/` refs, linking to local branch refs.
- **Publication** confirms the local branch; nothing is uploaded.
- **Merge** makes a head-guarded squash commit with compare-and-swap ref updates, waiting while the checked-out destination has unsafe local changes.

It can't serve remote sandboxes; use GitHub there.

## Writing your own

[Writing a plugin](plugin-authoring.md) covers the module, packaging and capability contract. For a forge:

1. Register a `ForgePluginFactory` in `forges`.
2. Expose a `ForgeContractFactory`.
3. Run the shared harness unchanged before dispatching:

```sh
bun ab plugin test forge acme
```

Then select it:

<!-- seam-config:start -->
```toml
plugins = ["./autobuild-plugin.ts"]
forge = "acme"

[tickets]
source = "file"
readyState = "ready"
```
<!-- seam-config:end -->

An adapter must provide:

- idempotent PR creation
- exact-SHA publication confirmation, never inferred from ancestry or a push response
- guarded merge and comments
- every capability it advertises

Reconciliation needs the optional `Forge.rewrite` group: immutable exact-SHA archives, branch snapshots and head-guarded replacement. Archives are best effort: throw a plain error for a refusal (the kernel keeps a BuildStore copy instead) and `ArchiveConflictError` when the immutable ref names a different SHA. Report lease mismatches separately and preserve unknown work. Without it, reconciliation fails with an actionable refusal, never an ordinary push.

[Repository agent context](dispatcher.md#repository-agent-context) capture needs `remoteBranchSha` and two optional read capabilities:

- `readTree(commit)` returns the commit's complete recursive tree, directories included, each entry with its object id and each blob with its exact byte size. Never return a partial listing: throw `ForgeTreeUnlistable` (SDK, with `isForgeTreeUnlistable`) naming the directory you cannot list completely.
- `readBlob(oid)` returns the blob's exact bytes, verified against `oid`.

Without them the dispatcher still dispatches; it reports `unavailable` once and captures no agent context.

[Webhook registration](dispatcher-hosting.md#webhook-endpoint) needs all three optional capabilities below; the daily ping needs only `inspectWebhooks` and `pingWebhook`:

- `inspectWebhooks()` lists the repository's hooks and reports whether the credential can `manage` them, is `unknown` until a write settles it, or is `denied`. A refused listing reports `denied`; never throw for it.
- `ensureWebhook(spec)` creates, verifies or repairs the hook whose URL equals `spec.url` exactly. A matching hook with no `spec.secret` is left unwritten. Any write needs `spec.secret`: without it, throw `ForgeWebhookSecretRequired` before writing.
- `pingWebhook(id)` asks the forge to deliver a ping.

Throw `ForgeWebhookDenied` (SDK, with `isForgeWebhookDenied`) when the forge refuses a write or ping. Without all three, `ab forge webhook` prints manual setup. Without `inspectWebhooks` or `pingWebhook`, the dispatcher also sends no ping.

Classify failures with `ForgeFailure` (API 1.8):

```ts
{ kind: 'rate-limited', resetAt }            // resetAt: a valid ISO timestamp
{ kind: 'rate-limited', resetAt, unauthenticated } // the request had no credential; why
{ kind: 'transient', retry: 'retryable' }    // retryable transport failures
```

Ordinary policy or permission refusals stay deferrals.

Optional `observeRequests` observers count every wire request, including failures and pagination, attributed to a build when known, excluding skipped calls and credential discovery; no observer means "unknown", not zero. Keep tokens out of failures and telemetry.

Destination polling requires authoritative `remoteBranchSha`; automatic restack
admission also requires immutable `isCommitAncestor` proof. Failed reads or
missing capabilities defer work. Proven upstream rewrites retain the accepted
target and raise attention; local dispatcher refs never substitute for the forge.

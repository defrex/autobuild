# Self-hosting the Autobuild service

> **Unsupported. Buyer beware.** Self-hosting the Autobuild service is not
> fully production-ready and is not a supported product path. Its packaging,
> environment variables and procedure may change without notice in any
> release. You run it at your own risk and pay its infrastructure costs.

This guide ships inside `@defrex/autobuild-hosted-store-service`. Every
deployment installs that package, so an agent working in the deployment folder
can read this file at
`node_modules/@defrex/autobuild-hosted-store-service/SELF-HOSTING.md`.

## What you deploy

The service hosts the BuildStore, hosted tickets, the operator dashboard,
sign-in and the MCP server on one origin. Each project also gets its own MCP
URL, shown on its Settings tab. A deployment takes one of two shapes:

- **Store-only** (the default). The deployment holds state. Each project
  dispatches from its own machine or from an origin-mode dispatcher.
- **Dispatcher-enabled.** The deployment also owns the dispatch kernel. A
  per-minute cron calls `GET /api/dispatch`, which runs builds in Vercel
  Sandbox.

You need:

- Bun 1.4.x;
- a Vercel project (a per-minute dispatcher needs a paid plan; see
  [Vercel requirements](#vercel-requirements));
- a PostgreSQL database;
- a blob backend, either Vercel Blob or an S3-compatible bucket;
- a GitHub OAuth app for sign-in.

## Store-only deployment

The template is this package's `deployment/package.json` and
`deployment/vercel.json`, also on GitHub at
[`templates/hosted-service/`](https://github.com/defrex/autobuild/tree/main/templates/hosted-service).
Put them in their own folder, which can be a small Git repository of its own.
Replace `VERSION` with one exact Autobuild release. Every `@defrex/*` pin must
be that same exact release.

`package.json`:

```json
{
  "private": true,
  "scripts": {
    "build": "ab-hosted-service-build"
  },
  "dependencies": {
    "@defrex/autobuild-hosted-store-service": "VERSION",
    "@defrex/autobuild": "VERSION",
    "next": "16.1.6",
    "react": "19.2.4",
    "react-dom": "19.2.4"
  }
}
```

`vercel.json`:

```json
{
  "$schema": "https://openapi.vercel.sh/vercel.json",
  "framework": "nextjs",
  "installCommand": "bun install --frozen-lockfile",
  "buildCommand": "bun run build",
  "bunVersion": "1.4.x"
}
```

Run `bun install` and commit `bun.lock`. Add these entries to `.gitignore`:

```gitignore
node_modules/
.next/
.vercel/
app/
next.config.ts
next-env.d.ts
tsconfig.json
.autobuild-service-assets.json
# Dispatcher-enabled deployments only:
.autobuild-dist/
.autobuild-git/
```

`ab-hosted-service-build` generates the application on every build. It stages
the Next.js `app/` tree, `next.config.ts`, `next-env.d.ts` and `tsconfig.json`
into the folder, and records their hashes in `.autobuild-service-assets.json`.
It refuses to overwrite a file it does not own or that was edited since it
wrote it, so do not edit the generated files. It then migrates PostgreSQL and
runs `next build`. The database and blob variables must therefore be set for
the build as well as at runtime.

A store-only deployment has no cron. Its `GET /api/dispatch` answers 503 with
`{"error":"dispatch runs elsewhere for this deployment"}`.

## Store-only and dispatcher-enabled compared

| | Store-only | Dispatcher-enabled |
| --- | --- | --- |
| Extra dependencies | none | `@defrex/autobuild-hosted-dispatcher`, `@defrex/autobuild-vercel-sandbox` |
| `GET /api/dispatch` | 503, dispatch runs elsewhere | runs one bounded dispatcher tick |
| Cron | none | one `crons` entry in `vercel.json` |
| Build | stage, migrate, `next build` | also packs the guest distribution and ships Git and provider plugins |
| Variables | [service variables](#service-variables) | also the [dispatcher variables](#dispatcher-variables) |
| Who runs builds | each project's own dispatcher | this deployment |

## Dispatcher-enabled deployment

### Extra dependencies

Add the hosted dispatcher and the Vercel Sandbox provider plugin to the
template's `dependencies`, pinned to the same release:

```json
"@defrex/autobuild-hosted-dispatcher": "VERSION",
"@defrex/autobuild-vercel-sandbox": "VERSION"
```

Run `bun install` and commit `bun.lock`. With the dispatcher installed,
`ab-hosted-service-build` stages the real dispatch route. It runs
`ab-hosted-dispatcher pack-distribution` before `next build` and
`ab-hosted-dispatcher ship-deployment` after it. These commands put the guest
distribution archive, its manifest and the selected provider plugins into the
`/api/dispatch` function. The function also ships its own self-contained Git
for node operations, because the Vercel Function runtime has none. It targets
`linux-x64`: the build must run on a `linux-x64` host, as Vercel's builds do,
and the runtime needs an x86_64 Linux kernel and a writable `/tmp`. See
[shipped Git](https://github.com/defrex/autobuild/blob/main/packages/hosted-dispatcher/README.md#shipped-git).

### Which provider plugins ship

The first rule that applies decides:

1. `ship-deployment --plugin NAME` flags. The template's build runs
   `ship-deployment` without flags, so this rule does not apply to it.
2. The deployment `package.json` field `"autobuild": { "plugins": [...] }`.
   An explicit `[]` ships none.
3. By default, each `dependencies` entry whose installed `package.json` peers
   on `@defrex/autobuild`, except Autobuild's own service packages.

With the template plus the two extra dependencies, rule 3 ships
`@defrex/autobuild-vercel-sandbox`. A selected plugin that is not installed,
does not bundle, or is not a valid plugin fails the build by name. See
[which provider plugins ship](https://github.com/defrex/autobuild/blob/main/packages/hosted-dispatcher/README.md#which-provider-plugins-ship)
for the full rule.

### Cron entry

Add a cron to the deployment's `vercel.json`, and leave the rest of the
template as it is:

```json
"crons": [{ "path": "/api/dispatch", "schedule": "* * * * *" }]
```

Vercel calls the path with `Authorization: Bearer <CRON_SECRET>`.

### Function duration and budget

The staged dispatch route declares `maxDuration = 300`. For a Next.js App
Router function, the duration comes from the route file.

- `AB_DISPATCHER_BUDGET_SECONDS` (default 240; clamped to 10–780) bounds the
  dispatcher's work and teardown.
- Work stops `min(30 s, budget/4)` before the budget ends, and in-flight store,
  ticket, forge and sandbox requests are cancelled then.
- Teardown runs in that reserve: abandoning in-flight provisioning, releasing
  the repository lease and recording `dispatcher.run-stopped` as a normal stop.
  A teardown write that storage cannot finish by the budget end is abandoned,
  and the lease is left to expire.
- Credential cleanup comes last. Deleting the invocation's credential gets the
  remaining budget, and at least 5 seconds even past the budget end. Issuance or
  deletion that has not settled by then is reported as a failure, and the row
  falls back to its expiry, at most 60 seconds after the budget end.
- **Required margin:** keep the budget at least 30 seconds below
  `maxDuration`. That covers cold start, the store connection opened before the
  budget clock starts, the 5 second credential-cleanup grace and the response.
  With the 300 second route, leave the budget unset (240) or set it to at most
  270.
- Budgets under about 30 seconds leave no repository the 20 seconds of work it
  needs to start.

The route is a generated file that the builder will not let you edit, so an
installed deployment cannot raise the 300 second duration today, even on a
plan that allows longer functions. Work that does not finish in one invocation
resumes on the next tick. Provisioning or a stopped-sandbox recovery that
would not fit the remaining budget waits for the next invocation, which serves
it first in its place (`continuations` using all time before the admission and
intake floor, or `settlement` for open-execution observation), and provisioning
cut off at the budget resumes there.

- Each invocation serves work in ten priority-ordered places divided at the
  admission and intake floor (`store-settlement`, `continuations`, `settlement`,
  `waits`, `woken`, `due` before the floor; `early-starts`, `floor-continuations`,
  `admission`, `intake` inside the floor), polling mid-pass wakes between work
  items so newly woken higher-priority work runs in the same pass. Any item cut
  by a place limit, the floor, or the work deadline is carried as pending for
  its place and served first there next invocation. The janitor visits only
  builds that woke (in `woken`, priority-ordered), came due, wait on the forge,
  or are still pending (in `due`), plus a backstop sweep of every work build
  once per `policy.dispatchBackstopSeconds`. Each invocation logs a `stages:`
  line with each place's time and `started/finished/carried` counts, and a
  `janitor:` line with the janitor's cost per operation.

### Check the endpoint

```sh
curl -H "Authorization: Bearer $CRON_SECRET" https://ORIGIN/api/dispatch
# Or start a single-repository pass (used by the webhook fast path):
curl -H "Authorization: Bearer $CRON_SECRET" \
  "https://ORIGIN/api/dispatch?repository=https%3A%2F%2Fgithub.com%2FOWNER%2FREPO"
```

- 200 with `{"ok":true,"repositories":[...]}`: the cron tick (or an inline
  single-repository pass without a background seam) ran, with one outcome per
  repository.
- 202 with `{"ok":true,"accepted":true,"repository":"..."}`: a single-repository
  pass was accepted and runs inside the function's `after()` window.
- 400: the `repository` query parameter is blank or invalid.
- 401: the bearer is missing or wrong.
- 403: `CRON_SECRET` is unset or blank, so the endpoint is disabled.
- 500: the dispatcher configuration is invalid. The message names the
  variable, never its value.

### Webhook fast path

When a verified GitHub webhook delivery signals at least one build on a project
this deployment dispatches, the webhook handler checks the repository lease,
claims a durable 10-second rate-limit slot in PostgreSQL, and triggers
`GET ${AB_DISPATCHER_ORIGIN}/api/dispatch?repository=REPO` inside `after()`.

- `AB_DISPATCHER_ORIGIN` must be reachable from the deployment's own functions
  (for example, Vercel Deployment Protection must not block self-requests to
  `/api/dispatch`).
- The staged webhook route declares `maxDuration = 60` so the `after()` trigger
  start finishes inside the function's duration while the pass itself runs
  inside `/api/dispatch`'s 300-second window.
- See [Webhook endpoint](https://github.com/defrex/autobuild/blob/main/docs/dispatcher-hosting.md#webhook-endpoint)
  for trigger eligibility, overlap handling, and rate limits.

### Pausing

Unset or blank `CRON_SECRET` to stop all hosted dispatch (both the scheduled
cron and webhook-triggered single-repository passes). Removing the cron entry
stops only the per-minute scheduled cron, and rotating `CRON_SECRET` to another
nonblank value keeps webhook-triggered passes running because the webhook
handler reads the same variable. To stop intake for one repository, turn it off
from the dashboard.

## Vercel requirements

Autobuild needs only these things from Vercel: the environment variables
below, the cron, the function duration and, in a monorepo, the Root
Directory.

- **Cron.** Hobby projects can run a cron at most once a day, and a
  per-minute expression fails the deployment. A per-minute dispatcher needs a
  Pro or Enterprise plan. See
  [cron usage and pricing](https://vercel.com/docs/cron-jobs/usage-and-pricing).
- **Function duration.** 300 seconds is Vercel's default and the Hobby
  maximum with fluid compute. See
  [configuring function duration](https://vercel.com/docs/functions/configuring-functions/duration).

## Environment variables

Every variable is server-only. Never give any of them a `NEXT_PUBLIC_` name.
Set the database and blob variables for the build environment as well as at
runtime.

### Service variables

Database:

- `AB_POSTGRES_URL` or `DATABASE_URL` (required): the PostgreSQL connection
  URL. `AB_POSTGRES_URL` wins when both are set. Build and runtime must use the
  same database.
  - On a serverless platform, use a pooled endpoint, such as Neon's `-pooler`
    host. The service keeps no session state, which transaction-mode pooling
    requires.
- `AB_POSTGRES_POOL_MAX` (optional): connections per process (default 5).
  - Every Postgres-backed store in one process shares one pool per URL, capped
    at this value. Queries beyond the cap wait for a free connection.
  - Sign-in keeps its own pool with the same cap, so a service process holds
    at most twice this value. A dispatcher process holds at most this value.
  - Size it against the database's connection limit divided by the number of
    concurrent instances.

When Postgres refuses connections (SQLSTATE `53300`) or a pool cannot acquire
one in time, the service answers `503` with `Retry-After` and kind
`unavailable` rather than `500`.

Blob storage:

- `AB_BLOB_BACKEND` (required): `vercel` or `s3`.
- For `vercel`:
  - `AB_VERCEL_BLOB_ACCESS` (required): `public` or `private`.
  - `BLOB_READ_WRITE_TOKEN`, or `BLOB_STORE_ID` together with the function's
    `VERCEL_OIDC_TOKEN` (one of the two is required).
- For `s3`:
  - `AB_S3_BUCKET`, `AB_S3_REGION`, `AB_S3_ACCESS_KEY_ID` and
    `AB_S3_SECRET_ACCESS_KEY` (required).
  - `AB_S3_ENDPOINT` (optional): an S3-compatible endpoint.
  - `AB_S3_SESSION_TOKEN` (optional): temporary credentials.
  - `AB_S3_FORCE_PATH_STYLE` (optional): `true` or `false`.
- `AB_BLOB_PREFIX` (optional): a key prefix inside the store.
- `AB_ARTIFACT_RETENTION_MAX_REVISIONS` (optional): revisions kept per
  bounded artifact kind (default 200).

Service:

- `AB_STORE_SECRET` (required): signs machine tokens. Never give it to a
  dispatcher or a build agent.
- `AB_PROJECT_SECRETS_KEY` (optional): base64 of exactly 32 random bytes
  (`openssl rand -base64 32`). It is required before any project can save
  secrets or fetch a webhook signing key, which it also encrypts, and it
  cannot be rotated. See
  [project-secret encryption](README.md#project-secret-encryption).

Web sign-in:

- `BETTER_AUTH_SECRET` (required): the session secret, at least 32
  high-entropy characters. Rotate it to end every browser session.
- `BETTER_AUTH_URL` (required): the exact public origin, such as
  `https://autobuild.example.com`.
- `GITHUB_CLIENT_ID` and `GITHUB_CLIENT_SECRET` (required): the GitHub OAuth
  app. Set its callback URL to `https://ORIGIN/api/auth/callback/github`.
- `AB_WEB_AUTH_PROVIDERS` (required): `github`.
- `AB_WEB_SUPER_USER_EMAILS` (required): comma-separated super-user emails.
  These people maintain the deployment.
- `AB_WEB_MCP_RESOURCE` (optional): the resource the MCP server binds tokens
  to. Defaults to `<BETTER_AUTH_URL>/mcp`. Per-repository resources are
  `<resource>/<host>/<path>`; see
  [per-repository MCP URLs](https://github.com/defrex/autobuild/blob/main/docs/operator-api.md#per-repository-mcp-urls).

Retired or deprecated:

- `AB_WEB_REPOSITORIES` is deprecated. It imports project registrations once
  per database and never again.
- `AB_WEB_ALLOWED_EMAILS` is refused at startup. Use `AB_WEB_SUPER_USER_EMAILS`.
- `AB_TICKET_BACKEND` and `LINEAR_API_KEY` are ignored. The service has no
  Linear backend.

Bare Bun only: outside Vercel, `bun run hosted-store` serves the machine
routes and reads `PORT` (default 3000) and `AB_HOST` (default `0.0.0.0`). On
SIGTERM or SIGINT it stops accepting connections, finishes in-flight requests,
closes its Postgres pool and exits. A second signal exits at once. Serverless
platforms reclaim the process instead; there the cap and a pooled endpoint
bound connections.

### Dispatcher variables

Set these only on a dispatcher-enabled deployment:

- `CRON_SECRET` (required): the cron bearer secret. Unset or blank disables the
  endpoint, dispatch placement, and the webhook fast path.
- `AB_DISPATCHER_ORIGIN` (required): the deployment's public https origin.
  The kernel, the hosted ticket source and the guests use it as their store.
- `AB_DISPATCHER_REPOSITORIES` (optional): comma-separated repositories to
  serve, in order. Unset serves every registered project.
- `AB_DISPATCHER_BUDGET_SECONDS` (optional): the per-invocation wall-time
  budget for work and teardown. Keep it at least 30 seconds below `maxDuration`.
  See [function duration and budget](#function-duration-and-budget).
- `AB_DISPATCHER_TOKEN_TTL_SECONDS` (optional): the upper bound on a cron
  credential's lifetime (default 7 days, minimum 3600).
- `GITHUB_TOKEN` or `GH_TOKEN` (required unless every served repository has an
  override): the forge credential for pushes and pull requests. There is no
  gh CLI fallback.
- `AB_DISPATCHER_GITHUB_TOKENS` (optional): JSON mapping repositories to their
  own forge tokens.
- Runtime variables for build sessions, such as `AI_GATEWAY_API_KEY`: the
  dispatcher forwards them to guest sessions.
- `AB_DISTRIBUTION_ARCHIVE` (optional): an explicit guest archive path.
  Normally leave it unset; the build packs the archive.

Do not set `VERCEL_TOKEN`. The Sandbox SDK authenticates with the function's
own OIDC identity. See
[dispatcher environment variables](https://github.com/defrex/autobuild/blob/main/packages/hosted-dispatcher/README.md#dispatcher-environment-variables)
for full semantics.

## Deploying inside another monorepo

The folder can be a Bun workspace member of another project's repository:

1. Put the template folder at a path such as `apps/autobuild`, and list it in
   the root `package.json` `workspaces`.
2. Bun's isolated linker does not hoist the tooling `next build` loads, so the
   member's `package.json` also declares `typescript`, `@types/bun`,
   `@types/node`, `@types/react` and `@types/react-dom`. Use the versions in
   this package's own `package.json` `dependencies`.
3. Keep `vercel.json` in the folder. Run `bun install` at the workspace root
   and commit the root `bun.lock`.
4. In the Vercel project settings, set **Root Directory** to the folder
   (`apps/autobuild`).

The builder finds the workspace root and traces the build from there. A
dependency that is installed outside that root fails the build by name.

## Bring-up checks and the first project

1. `GET https://ORIGIN/health` answers once the deployment is live.
2. Sign in at `https://ORIGIN/sign-in` with a super-user GitHub account.
3. Register a project. From the project's checkout, run
   `ab connect https://ORIGIN` and approve it in the browser. With database
   access, you can instead run
   `ab-hosted-store projects add <origin> --user <identity>` from the
   deployment folder. See [connected projects](README.md#connected-projects)
   and the credential commands in this package's [README](README.md).
4. Create the first organization in the dashboard, then add members by email
   and assign projects to it. See
   [organization management](https://github.com/defrex/autobuild/blob/main/docs/operator-api.md#organization-management-browser).

## Request logs

The service writes one JSON line per request to its runtime log (on Vercel,
the function logs). Filter on `"type":"autobuild.store-request"`.

| Field | Meaning |
| --- | --- |
| `method`, `path` | Request method and path; never the query string |
| `backend` | `store`, `operator`, `tickets`, `secrets`, `connections`, `health`, `client-errors`, or `null` for an unknown route |
| `status` | Response status |
| `ms` | Time to the response object, rounded; a streamed body may finish later |
| `caller` | Who the client says it is, from the `X-Autobuild-Caller` header; `null` for an older client or a non-Autobuild caller |
| `principal` | Who it authenticated as; `null` before authentication or when it failed |

`caller` is untrusted and diagnostic only: the service bounds and sanitizes it
and never authorizes on it.

| `caller.kind` | Keys | Sent by |
| --- | --- | --- |
| `dispatcher` | `invocation`, `run`, `stage` | A dispatcher pass; `invocation` on a hosted dispatcher |
| `runner` | `runner` (`build` or `harvest`), `build`, `harvest`, `execution`, `session`, `phase`, `command` | Build and harvest runners, and `ab` commands inside their sessions |
| `operator` | `client` (`cli`, `mcp` or `web`), `command` | `ab` commands, MCP tool calls and the operator app |

`stage` is the active pass place (`store-settlement`, `continuations`,
`settlement`, `waits`, `woken`, `due`, `early-starts`, `floor-continuations`,
`admission`, `intake`), `setup` for hosted setup before a run starts, or
`teardown`. A dispatcher line without `stage` is pass bookkeeping outside a
place: the lease, the tick boundary, hooks. Provisioning, landing and harvest
triggers carry the place that started them; the harvest runner's own traffic is
`kind: runner`.

`principal` carries a `kind` and opaque identifiers only: `purpose` and
`credential` (id) for a project credential, `delegation.kind` and
`delegation.id` (build slug or harvest run) for a delegated runner token,
`grant` for a ticket grant, `via` for an operator session. User identities,
tokens and authorization headers are never logged. `Hosted store internal
error` lines carry the same `caller` and `principal`.

To find a traffic burst, group a window of lines by `caller.kind` and
`caller.stage`, then by `caller.run` or `caller.build`:

```sh
jq -r 'select(.type == "autobuild.store-request")
  | [.caller.kind, .caller.stage // .caller.runner // .caller.client] | @tsv' \
  requests.jsonl | sort | uniq -c | sort -rn
```

## Browser errors

Uncaught errors and unhandled promise rejections in the operator app's
browser code are written to the service's runtime log (on Vercel, the
function logs). This includes errors thrown while a script is still loading,
before the app renders. Filter on `"type":"autobuild.browser-error"`. Each
line carries `kind`, `message`, `stack`, `path` (without query or fragment),
`userAgent`, `deployment` (the deployment that served the page) and
`serverDeployment`.

A page load reports each distinct message once and at most 5 reports in
total. The `POST /client-errors` endpoint needs no session and reads no
database rows. It rejects bodies over 16 KiB and truncates long fields. Stacks
point into `/_next/static/chunks/`; each chunk's trailing `sourceMappingURL`
comment names its published source map in the same directory. For grouping, alerting or retention,
attach a log drain of your choice.

## Upgrading

Bump every `@defrex/*` pin to the same new release, run `bun install`, commit
the lockfile and push. The next build migrates the database. Upgrade the
service before the projects connected to it.

## Further reading

- [This package's README](README.md): credentials, project administration and
  access.
- [Hosted dispatcher README](https://github.com/defrex/autobuild/blob/main/packages/hosted-dispatcher/README.md)
- [Remote store protocol](https://github.com/defrex/autobuild/blob/main/docs/remote-store-protocol.md)
- [Operator API](https://github.com/defrex/autobuild/blob/main/docs/operator-api.md)
- [Remote ticket protocol](https://github.com/defrex/autobuild/blob/main/docs/remote-ticket-protocol.md)

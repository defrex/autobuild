import { accountEnvironment } from '../ports/runner/account-env'
import { selectAccount, kimiEndpoint, type Accounts } from '../config/accounts'
import { accountRedactor, redactAccountStore } from '../store/account-redaction'
import { temporaryDirectories as ownTempDirectories } from '../testing/temp-directories'
import { authorizeRemoteHandoffs } from '../kernel/dispatch-drain-recovery'
import { readBuildFacts } from '../store/reduced-reads'
import { relaunchTarget } from '../processes/execution-relaunch'
import { runtimeIdentity } from '../runtime-identity'
import { distributionStampFor } from '../ports/workspace/distribution-archive'
import { afterEach, expect, test } from 'bun:test'
import { mkdir, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import type { NetworkPolicy } from '@vercel/sandbox'
import { abDispatch, type DispatchWiring } from '../cli/dispatch'
import { agentActor, DISPATCHER, KERNEL } from '../events/envelope'
import { randomUuids, sequentialIds } from '../ids'
import { FakeForge } from '../ports/forge/fake'
import { ScriptedAgentRunner, defaultTurnResult } from '../ports/runner/fake'
import { FakeTicketSource } from '../ports/tickets/fake'
import { spawnExec, type Exec } from '../ports/workspace/git-worktree'
import {
  VERCEL_AUTOBUILD_PATH,
  VERCEL_BUN_BIN_PATH,
  VERCEL_BUN_EXECUTABLE,
  VERCEL_BUN_PREFIX,
  VERCEL_BUN_VERSION,
  VERCEL_DISTRIBUTION_VERSION_MARKER,
  VERCEL_WORKSPACE_PATH,
  VercelSandboxProvider,
  type VercelCommand,
  type VercelCommandLookup,
  type VercelSandboxFacade,
  type VercelSandboxHandle,
} from '../ports/workspace/vercel-sandbox'
import { MemoryBuildStore } from '../store/memory'
import { systemClock } from '../store/types'

import { parseConfig } from '../config/load'
import { Dispatcher } from '../processes/dispatcher'
import { BuildRunner } from '../processes/build-runner'
import { FakeWorkspaceProvider } from '../ports/workspace/fake'
import { settleSummaryRequests } from '../cli/pr-summary-publication'
import { manualClock } from '../testing/fixed'
import { controlBuild } from '../cli/build-control'
import { recordInfrastructureFailure as appendInfrastructureFailure } from '../processes/infrastructure-failure-budget'

const mkdtemp = ownTempDirectories(afterEach)

const SHA = 'a'.repeat(40)
const BASE = 'b'.repeat(40)

/** Composes dispatch, the Vercel provider, remote park facts, exact-SHA
 * settlement, and PR creation without any host worktree or local child. The
 * fake guest writes only Store facts; SDK output is deliberately empty apart
 * from `bun --version`. The `bun` axis models a reused guest whose Bun drifts
 * to 1.4.0 after implement: `stale` is refreshed to the pin before the next
 * runner, `stuck` cannot reach the pin and is never launched again. */
test.each([
  ['legacy', 'pinned'],
  ['mixed', 'pinned'],
  ['same-provider', 'pinned'],
  ['legacy', 'stale'],
  ['legacy', 'stuck'],
] as const)(
  'fake Vercel SDK lifecycle reaches PR creation across publication parks (%s, Bun %s)',
  async (billing, bun) => {
    const tmp = await mkdtemp(join(tmpdir(), 'ab-vercel-composed-'))
    const repo = join(tmp, 'repo')
    const accounts: Accounts =
      billing === 'legacy'
        ? {}
        : {
            primary: { kind: 'kimi-code', credentialEnv: 'PRIMARY_MEMBERSHIP', region: 'overseas' },
            reviewer:
              billing === 'mixed'
                ? { kind: 'claude-subscription', credentialEnv: 'REVIEW_MEMBERSHIP' }
                : { kind: 'kimi-code', credentialEnv: 'REVIEW_MEMBERSHIP', region: 'overseas' },
          }
    const hostEnv = {
      GITHUB_TOKEN: 'publication-secret',
      PRIMARY_MEMBERSHIP: 'sentinel-primary-membership',
      REVIEW_MEMBERSHIP: 'sentinel-review-membership',
    }
    const rawStore = new MemoryBuildStore()
    const store = redactAccountStore(
      rawStore,
      accountRedactor(() => accounts, hostEnv),
    )
    const billed: string[] = []
    const ids = sequentialIds()
    const forge = new FakeForge({ headSha: SHA })
    const remote = { head: null as string | null }
    let stage = 0
    const commands: Array<Record<string, unknown>> = []

    class SandboxDouble implements VercelSandboxHandle {
      readonly name = 'autobuild-composed'
      policy: NetworkPolicy = 'allow-all'
      provisioned = false
      deleted = false
      /** The commit the guest checkout is on, moved by `checkout -B`. */
      head = BASE
      /** Simulated `/opt/autobuild/.distribution-version` marker content. */
      distributionVersion: string | undefined
      /** The version the guest's provisioned Bun reports. */
      bunVersion = 'none'
      /** The version a pinned `npm install bun@X` yields; defaults to X. */
      bunInstallVersion: string | undefined
      /** Exit code of the most recent detached command, for `getCommand`
       * re-observation. The plain lookup reports `null` until some wait has
       * observed an exit — exactly the provider's behavior — and a wait while
       * the guest is still running blocks until its signal aborts. */
      lastExitCode: number | null = null
      getCommand(): Promise<VercelCommandLookup> {
        return Promise.resolve({
          exitCode: this.lastExitCode,
          wait: (waitParams?: { signal?: AbortSignal }) =>
            this.lastExitCode === null
              ? new Promise<never>((_, reject) => {
                  waitParams?.signal?.addEventListener(
                    'abort',
                    () => reject(waitParams.signal!.reason ?? new Error('aborted')),
                    { once: true },
                  )
                })
              : Promise.resolve({ exitCode: this.lastExitCode }),
        })
      }

      async runCommand(params: Record<string, unknown>) {
        commands.push(params)
        if (
          params.cmd === VERCEL_BUN_EXECUTABLE &&
          (params.args as string[] | undefined)?.[0] === '--version'
        ) {
          return { exitCode: 0, stdout: async () => `${this.bunVersion}\n` }
        }
        if (params.cmd === 'npm') {
          const requested = (params.args as string[]).find((arg) => arg.startsWith('bun@'))
          if (requested !== undefined)
            this.bunVersion = this.bunInstallVersion ?? requested.slice('bun@'.length)
        }
        if (params.cmd === 'test') return { exitCode: this.provisioned ? 0 : 1 }
        if (params.cmd === 'touch') this.provisioned = true
        const git = params.cmd === 'git' ? ((params.args as string[] | undefined) ?? []) : []
        if (git[0] === 'checkout' && git[1] === '-B') this.head = git[3]!
        if (git[0] === 'rev-parse' && git.includes('HEAD^{commit}'))
          return { exitCode: 0, stdout: async () => `${this.head}\n${this.head}\n` }
        if (
          params.cmd === 'cat' &&
          (params.args as string[])?.[0] === VERCEL_DISTRIBUTION_VERSION_MARKER
        ) {
          if (this.distributionVersion === undefined) return { exitCode: 1 }
          return { exitCode: 0, stdout: async () => this.distributionVersion }
        }
        if (
          params.cmd === 'sh' &&
          (params.args as string[])?.[1] === 'printf %s "$1" > "$2"' &&
          (params.args as string[])?.[4] === VERCEL_DISTRIBUTION_VERSION_MARKER
        ) {
          this.distributionVersion = (params.args as string[])![3] as string
          return { exitCode: 0 }
        }
        if (params.cmd === 'git' && (params.args as string[] | undefined)?.includes('push')) {
          const [sha, ref] = (params.args as string[]).at(-1)!.split(':')
          remote.head = sha!
          forge.seedBranch(ref!.replace(/^refs\/heads\//, ''), sha!)
        }
        if (params.detached === true) {
          const launch = JSON.parse(
            (params.env as Record<string, string>).AB_BUILD_RUNNER_OPTIONS!,
          ) as { slug: string }
          const command: VercelCommand = {
            exitCode: null,
            cmdId: 'cmd-e2e',
            kill: async () => undefined,
            wait: async () => {
              stage += 1
              if (billing !== 'legacy' && stage <= 2) {
                const name = stage === 1 ? 'primary' : 'reviewer'
                const account = selectAccount(accounts, 'claude', name, 'scenario')!
                const guest = accountEnvironment(params.env as Record<string, string>, account)
                const claude = account.descriptor.kind === 'claude-subscription'
                const host =
                  account.descriptor.kind === 'kimi-code'
                    ? kimiEndpoint(account.descriptor.region).host
                    : 'api.anthropic.com'
                const header = claude ? 'authorization' : 'x-api-key'
                const value = claude
                  ? `Bearer ${guest.CLAUDE_CODE_OAUTH_TOKEN}`
                  : guest.ANTHROPIC_API_KEY
                const allow = (
                  this.policy as {
                    allow: Record<
                      string,
                      Array<{
                        match?: { headers?: Array<{ value?: { exact?: string } }> }
                        transform?: Array<{ headers?: Record<string, string> }>
                      }>
                    >
                  }
                ).allow
                const rule = allow[host]!.find(
                  (rule) => rule.match?.headers?.[0]?.value?.exact === value,
                )
                expect(rule?.transform?.[0]?.headers?.[header]).toBe(
                  (claude ? 'Bearer ' : '') +
                    hostEnv[account.descriptor.credentialEnv as keyof typeof hostEnv],
                )
                billed.push(name)
                await store.putArtifact(launch.slug, {
                  kind: `guest-environment:${name}`,
                  content: JSON.stringify(guest),
                })
                await store.putArtifact(launch.slug, {
                  kind: `native-transcript:${name}`,
                  content: `untrusted tool echo: ${hostEnv.PRIMARY_MEMBERSHIP} ${hostEnv.REVIEW_MEMBERSHIP}`,
                })
              }
              if (stage === 1) {
                const plan = await store.putArtifact(launch.slug, {
                  kind: 'plan',
                  content: '# Plan',
                })
                await store.append(launch.slug, {
                  actor: agentActor('plan', 's-plan'),
                  type: 'plan.completed',
                  payload: {
                    round: 1,
                    artifact: { kind: plan.kind, rev: plan.revision },
                    verifySteps: [],
                  },
                })
                const review = await store.putArtifact(launch.slug, {
                  kind: 'plan-review',
                  content: 'approved',
                })
                await store.append(launch.slug, {
                  actor: agentActor('plan-review', 's-plan-review'),
                  type: 'plan-review.verdict',
                  payload: {
                    round: 1,
                    verdict: 'approve',
                    findings: [],
                    artifact: { kind: review.kind, rev: review.revision },
                  },
                })
                const notes = await store.putArtifact(launch.slug, {
                  kind: 'implement-notes',
                  content: 'implemented',
                })
                await store.append(launch.slug, {
                  actor: agentActor('implement', 's-implement'),
                  type: 'publication.requested',
                  payload: {
                    operation: 'implement',
                    branch: `ab/${launch.slug}`,
                    sha: SHA,
                    round: 1,
                    base: BASE,
                    artifact: { kind: notes.kind, rev: notes.revision },
                  },
                })
              } else if (stage === 2) {
                const review = await store.putArtifact(launch.slug, {
                  kind: 'code-review',
                  content: 'approved',
                })
                await store.append(launch.slug, {
                  actor: agentActor('code-review', 's-code-review'),
                  type: 'code-review.verdict',
                  payload: {
                    round: 1,
                    verdict: 'approve',
                    findings: [],
                    artifact: { kind: review.kind, rev: review.revision },
                  },
                })
                await store.append(launch.slug, {
                  actor: KERNEL,
                  type: 'verify.completed',
                  payload: { step: 'types', attempt: 1, outcome: 'pass' },
                })
                const report = await store.putArtifact(launch.slug, {
                  kind: 'verify-report:e2e',
                  content: 'agent verification passed',
                })
                await store.append(launch.slug, {
                  actor: agentActor('verify:e2e', 's-verify'),
                  type: 'verify.completed',
                  payload: {
                    step: 'e2e',
                    attempt: 1,
                    outcome: 'pass',
                    report: { kind: report.kind, rev: report.revision },
                  },
                })
                await store.append(launch.slug, {
                  actor: KERNEL,
                  type: 'publication.requested',
                  payload: {
                    operation: 'finalize-step',
                    step: 'release-notes',
                    branch: `ab/${launch.slug}`,
                    sha: SHA,
                  },
                })
              } else if (stage === 3) {
                const description = await store.putArtifact(launch.slug, {
                  kind: 'pr-description',
                  content: '# Composed remote build\n\nCreated through fake Vercel.\n',
                })
                await store.append(launch.slug, {
                  actor: agentActor('finalize', 's-finalize'),
                  type: 'publication.requested',
                  payload: {
                    operation: 'finalize',
                    branch: `ab/${launch.slug}`,
                    sha: SHA,
                    description: { kind: description.kind, rev: description.revision },
                  },
                })
              } else {
                // Reconcile re-attachment is idempotent: a runner that starts
                // after the reconcile request already exists appends nothing.
                const existing = await store.getEvents(launch.slug)
                if (
                  !existing.some(
                    (event) =>
                      event.type === 'publication.requested' &&
                      event.payload.operation === 'reconcile',
                  )
                ) {
                  await store.append(launch.slug, {
                    actor: KERNEL,
                    type: 'reconcile.started',
                    payload: { attempt: 1, baseSha: BASE },
                  })
                  const notes = await store.putArtifact(launch.slug, {
                    kind: 'reconcile-notes',
                    content: 'merged updated base',
                  })
                  await store.append(launch.slug, {
                    actor: agentActor('reconcile', 's-reconcile'),
                    type: 'publication.requested',
                    payload: {
                      operation: 'reconcile',
                      branch: `ab/${launch.slug}`,
                      sha: 'c'.repeat(40),
                      artifact: { kind: notes.kind, rev: notes.revision },
                    },
                  })
                }
              }
              const result = { exitCode: 0 }
              this.lastExitCode = result.exitCode
              return result
            },
          }
          return command
        }
        return {
          exitCode:
            params.cmd === 'git' && (params.args as string[] | undefined)?.includes('--unset-all')
              ? 5
              : 0,
        }
      }
      async writeFiles() {}
      async stop() {}
      async delete() {
        this.deleted = true
      }
      async extendTimeout() {}
      async update(params: { networkPolicy?: NetworkPolicy }) {
        if (params.networkPolicy !== undefined) this.policy = params.networkPolicy
      }
    }

    const sandbox = new SandboxDouble()
    let created = false
    const facade: VercelSandboxFacade = {
      get: async () => (created && !sandbox.deleted ? sandbox : null),
      create: async () => {
        created = true
        sandbox.deleted = false
        return sandbox
      },
      listSnapshots: async () => [],
      deleteSnapshot: async () => {},
    }
    const hostCommands: string[][] = []
    const exec: Exec = async (cmd, options) => {
      hostCommands.push([...cmd])
      const ref = cmd.at(-1)
      if (cmd.includes('get-url'))
        return { stdout: 'https://github.com/acme/app.git\n', stderr: '', exitCode: 0 }
      if (cmd.includes('ls-remote')) {
        const sha = ref === 'refs/heads/main' ? BASE : remote.head
        return { stdout: sha === null ? '' : `${sha}\t${ref}\n`, stderr: '', exitCode: 0 }
      }
      return spawnExec(cmd, options)
    }

    try {
      await mkdir(repo, { recursive: true })
      await Bun.write(
        join(repo, 'autobuild.toml'),
        '[tickets]\nsource = "file"\nreadyState = "Ready"\n[roles.default]\nruntime = "claude"\n',
      )
      await writeFile(join(repo, 'README.md'), 'fixture')
      await spawnExec(['git', 'init', '-q', '-b', 'main'], { cwd: repo })
      await spawnExec(['git', 'add', '.'], { cwd: repo })
      await spawnExec(
        [
          'git',
          '-c',
          'user.name=Autobuild Test',
          '-c',
          'user.email=test@invalid',
          'commit',
          '-qm',
          'fixture',
        ],
        { cwd: repo },
      )
      const tickets = new FakeTicketSource([
        {
          revision: 'fixture',
          ref: { source: 'file', id: 'T-1', title: 'Composed remote build' },
          title: 'Composed remote build',
          body: '## Problem\nRemote.\n## Acceptance criteria\n- Works.\n## Out of scope\n- None.\n',
          state: 'Ready',
          resolved: false,
          labels: [],
        },
      ])
      Object.defineProperty(tickets, 'name', { value: 'file' })
      const provider = new VercelSandboxProvider({
        config: {
          image: 'vercel/sandbox/universal:latest',
          vcpus: 4,
          timeoutSeconds: 2700,
          failoverRegions: [],
          environmentVariables: [],
        },
        env: hostEnv,
        accounts: () => accounts,
        storeRef: 'https://store.example.test',
        storeToken: 'scoped-token',
        delegateCredential: async () => 'delegated-token',
        repo,
        facade,
        exec,
        // Bounded observation waits resolve in milliseconds, never the 5 s default.
        observeWaitMs: 25,
        packageArchive: async () => new Uint8Array([1]),
      })
      const runner = new ScriptedAgentRunner({
        script: async () => defaultTurnResult('unused local runtime'),
      })
      const wiring: DispatchWiring = {
        credentialIssuer: async () => 'delegated-token',
        store,
        tickets,
        forge,
        workspaces: provider,
        buildExecution: provider.buildExecution,
        runtimes: { claude: { runner, servesModels: [] } },
        storeRef: 'https://store.example.test',
        token: 'scoped-token',
        ids,
        uuids: randomUuids(),
        clock: systemClock,
      }
      const dispatch = () =>
        abDispatch({
          targetRepo: repo,
          env: { GITHUB_TOKEN: 'publication-secret' },
          exec,
          stdout: () => undefined,
          stderr: () => undefined,
          once: true,
          plain: true,
          wire: () => wiring,
        })

      // Each --once settles the PREVIOUS execution at its settlement stage and
      // launches the next runner; a launch may land in the kicking invocation's
      // background continuation or in the next invocation's recovery, so the
      // sequence waits on durable facts rather than dispatch counts.
      const requested =
        (operation: string) =>
        (events: Awaited<ReturnType<typeof store.getEvents>>): boolean =>
          events.some(
            (event) =>
              event.type === 'publication.requested' && event.payload.operation === operation,
          )
      const dispatchUntil = async (
        predicate: (events: Awaited<ReturnType<typeof store.getEvents>>) => boolean,
      ): Promise<void> => {
        for (let attempt = 0; attempt < 6; attempt += 1) {
          await dispatch()
          const slug = (await store.listBuilds())[0]?.slug
          const events = slug === undefined ? [] : await store.getEvents(slug)
          if (predicate(events)) return
        }
        throw new Error('log never reached the expected state')
      }

      await dispatchUntil(requested('implement')) // provision + implementation publication request
      expect(sandbox.bunVersion).toBe('1.4.4')
      const launchesBeforeDrift = commands.filter((command) => command.detached === true).length
      if (bun !== 'pinned') sandbox.bunVersion = '1.4.0'
      if (bun === 'stuck') {
        sandbox.bunInstallVersion = '1.4.0'
        const commandsBeforeDrift = commands.length
        // The start failure takes the existing cleanup-pending route.
        await dispatchUntil((events) =>
          events.some(
            (event) =>
              event.type === 'infrastructure.failed' &&
              event.payload.operation === 'start' &&
              event.payload.cleanupPending === true &&
              String(event.payload.error).includes('found 1.4.0 (pin 1.4.4)'),
          ),
        )
        // The refresh was attempted, and no runner ever started on the old Bun.
        expect(commands.slice(commandsBeforeDrift).some((command) => command.cmd === 'npm')).toBe(
          true,
        )
        expect(commands.filter((command) => command.detached === true)).toHaveLength(
          launchesBeforeDrift,
        )
        return
      }
      const commandsBeforeDrift = commands.length
      await dispatchUntil(requested('finalize-step')) // settles implement; verification request
      if (bun === 'stale') {
        // The reused guest was reinstalled at the pin before its next runner.
        const since = commands.slice(commandsBeforeDrift)
        const refresh = since.findIndex((command) => command.cmd === 'npm')
        expect(refresh).toBeGreaterThanOrEqual(0)
        expect(since[refresh]!.args).toContain('bun@1.4.4')
        expect(refresh).toBeLessThan(since.findIndex((command) => command.detached === true))
        expect(sandbox.bunVersion).toBe('1.4.4')
      }
      await dispatchUntil(requested('finalize')) // settles the finalize step; PR publication request

      const build = (await store.listBuilds())[0]!
      await store.append(build.slug, {
        actor: DISPATCHER,
        type: 'pr.conflicted',
        payload: { baseSha: BASE },
      })
      await dispatchUntil((events) => events.some((event) => event.type === 'reconcile.started'))
      await dispatch() // settles the reconcile publication

      const events = await store.getEvents(build.slug)
      if (billing !== 'legacy') {
        expect(billed).toEqual(['primary', 'reviewer'])
        const artifacts = await rawStore.listArtifacts(build.slug)
        const blobs = await Promise.all(
          artifacts.map(async (meta) =>
            new TextDecoder().decode(
              (await rawStore.getArtifact(build.slug, meta.kind, meta.revision))!.content,
            ),
          ),
        )
        const persisted = JSON.stringify(events) + blobs.join('')
        expect(persisted).not.toContain(hostEnv.PRIMARY_MEMBERSHIP)
        expect(persisted).not.toContain(hostEnv.REVIEW_MEMBERSHIP)
        expect(JSON.stringify(commands)).not.toContain('sentinel-')
      }
      expect(events.filter((event) => event.type === 'publication.requested')).toHaveLength(4)
      expect(events.some((event) => event.type === 'implement.completed')).toBe(true)
      expect(events.some((event) => event.type === 'verify.completed')).toBe(true)
      expect(
        events.some(
          (event) =>
            event.type === 'finalize.step-completed' &&
            event.payload.ok &&
            event.payload.headSha === SHA,
        ),
      ).toBe(true)
      expect(events.some((event) => event.type === 'finalize.completed')).toBe(true)
      expect(events.some((event) => event.type === 'reconcile.completed')).toBe(true)
      expect(events.some((event) => event.type === 'phase.failed')).toBe(false)
      expect(forge.opened).toHaveLength(1)
      expect(remote.head).toBe('c'.repeat(40))
      const detached = commands.filter((command) => command.detached === true)
      expect(detached).toHaveLength(5)
      expect(commands).toContainEqual(
        expect.objectContaining({
          cmd: 'npm',
          args: [
            'install',
            '--prefix',
            VERCEL_BUN_PREFIX,
            '--no-save',
            `bun@${VERCEL_BUN_VERSION}`,
          ],
        }),
      )
      expect(commands.filter((command) => command.cmd === 'npm')).toHaveLength(
        bun === 'stale' ? 2 : 1,
      )
      expect(
        commands.filter(
          (command) =>
            command.cmd === VERCEL_BUN_EXECUTABLE &&
            (command.args as string[] | undefined)?.[0] === '--version',
        ),
      ).toHaveLength(bun === 'stale' ? 7 : 6)
      for (const launch of detached) {
        expect(launch).toMatchObject({
          cmd: 'sh',
          args: [
            '-c',
            `PATH=${VERCEL_BUN_BIN_PATH}:$PATH exec ${VERCEL_BUN_EXECUTABLE} ${VERCEL_AUTOBUILD_PATH}/bin/ab-build-runner.ts`,
          ],
        })
      }
      expect(hostCommands.some((command) => command.includes('worktree'))).toBe(false)
    } finally {
      await store.close()
      await rm(tmp, { recursive: true, force: true })
    }
  },
  30_000,
)

/** The detached-guest settlement scenario (AUT-352): the launching invocation
 * detaches while the guest is still running, the guest then exits, and the
 * next invocation's settlement observes the recorded command through the
 * provider's real contract — the plain lookup reports no exit until some wait
 * observed one — and settles the build within that one tick. Proves
 * `execution.ended` with the observed exit code, the `implement.completed`
 * completion fact with the settled publication, the next phase's runner
 * re-attached in place, and no reap of the environment. Each `--once`
 * invocation wires a fresh provider, exactly as separate invocation processes
 * do, so the detached execution's in-memory supervision never leaks into the
 * invocation that settles it. */
for (const upgrading of [false, true])
  test(`a detached guest settles and reattaches (runtime handoff: ${upgrading})`, async () => {
    const tmp = await mkdtemp(join(tmpdir(), 'ab-vercel-detached-'))
    const repo = join(tmp, 'repo')
    const store = new MemoryBuildStore()
    const ids = sequentialIds()
    const forge = new FakeForge({ headSha: SHA })
    const remote = { head: null as string | null }
    const commands: Array<Record<string, unknown>> = []
    let archiveByte = 1
    const installed: Uint8Array[] = []
    const guestRuntime = {
      ...runtimeIdentity(),
      source: { kind: 'package' as const, location: VERCEL_AUTOBUILD_PATH },
    }
    const target = {
      ...runtimeIdentity(),
      commit: 'f'.repeat(40),
      source: { kind: 'package' as const, location: '/host/cache/new' },
    }

    class DetachedSandboxDouble implements VercelSandboxHandle {
      readonly name = 'autobuild-detached'
      provisioned = false
      deleted = false
      /** The commit the guest checkout is on, moved by `checkout -B`. */
      head = BASE
      /** Simulated `/opt/autobuild/.distribution-version` marker content. */
      distributionVersion: string | undefined
      /** The version the guest's provisioned Bun reports. */
      bunVersion = 'none'
      /** The version a pinned `npm install bun@X` yields; defaults to X. */
      bunInstallVersion: string | undefined
      /** Observed exit per command id: what the plain lookup reports, `null`
       * until some wait has observed an exit — the provider's behavior. */
      readonly observed = new Map<string, number | null>()
      /** Wait calls per command id. The first wait on a command is the
       * launching invocation's supervision long-poll, which blocks until its
       * teardown detach aborts it; the guest keeps running. */
      private readonly waits = new Map<string, number>()
      /** Durable acts the guest performs when a later invocation's bounded
       * observation wait reaches its exit; one-shot, then the guest is gone. */
      guestActs: (() => Promise<void>) | undefined
      launches = 0

      getCommand(cmdId: string): Promise<VercelCommandLookup> {
        if (!this.observed.has(cmdId)) {
          return Promise.reject(
            Object.assign(new Error('command not found'), { response: { status: 404 } }),
          )
        }
        return Promise.resolve({
          exitCode: this.observed.get(cmdId) ?? null,
          wait: (waitParams?: { signal?: AbortSignal }) => this.waitCommand(cmdId, waitParams),
        })
      }

      private waitCommand(
        cmdId: string,
        params?: { signal?: AbortSignal },
      ): Promise<{ exitCode: number }> {
        const count = (this.waits.get(cmdId) ?? 0) + 1
        this.waits.set(cmdId, count)
        if (count > 1 && this.guestActs !== undefined) {
          // A later invocation's bounded observation wait reaches the guest's
          // exit: the guest performs its final acts and exits 0, and the plain
          // lookup reports the exit from now on.
          const acts = this.guestActs
          this.guestActs = undefined
          return acts().then(() => {
            this.observed.set(cmdId, 0)
            return { exitCode: 0 }
          })
        }
        // The launching invocation's supervision long-poll (first wait), or an
        // observation of a guest still running: blocks until its signal
        // aborts, modelling an interrupted long-poll.
        return new Promise<never>((_, reject) => {
          params?.signal?.addEventListener(
            'abort',
            () => reject(params.signal!.reason ?? new Error('aborted')),
            { once: true },
          )
        })
      }

      async runCommand(params: Record<string, unknown>) {
        commands.push(params)
        if (
          params.cmd === VERCEL_BUN_EXECUTABLE &&
          (params.args as string[] | undefined)?.[0] === '--version'
        ) {
          return { exitCode: 0, stdout: async () => `${this.bunVersion}\n` }
        }
        if (params.cmd === 'npm') {
          const requested = (params.args as string[]).find((arg) => arg.startsWith('bun@'))
          if (requested !== undefined)
            this.bunVersion = this.bunInstallVersion ?? requested.slice('bun@'.length)
        }
        if (params.cmd === 'test') return { exitCode: this.provisioned ? 0 : 1 }
        if (params.cmd === 'touch') this.provisioned = true
        const git = params.cmd === 'git' ? ((params.args as string[] | undefined) ?? []) : []
        if (git[0] === 'checkout' && git[1] === '-B') this.head = git[3]!
        if (git[0] === 'rev-parse' && git.includes('HEAD^{commit}'))
          return { exitCode: 0, stdout: async () => `${this.head}\n${this.head}\n` }
        if (
          params.cmd === 'cat' &&
          (params.args as string[])?.[0] === VERCEL_DISTRIBUTION_VERSION_MARKER
        ) {
          if (this.distributionVersion === undefined) return { exitCode: 1 }
          return { exitCode: 0, stdout: async () => this.distributionVersion }
        }
        if (
          params.cmd === 'sh' &&
          (params.args as string[])?.[1] === 'printf %s "$1" > "$2"' &&
          (params.args as string[])?.[4] === VERCEL_DISTRIBUTION_VERSION_MARKER
        ) {
          this.distributionVersion = (params.args as string[])![3] as string
          return { exitCode: 0 }
        }
        if (params.cmd === 'git' && (params.args as string[] | undefined)?.includes('push')) {
          const [sha, ref] = (params.args as string[]).at(-1)!.split(':')
          remote.head = sha!
          forge.seedBranch(ref!.replace(/^refs\/heads\//, ''), sha!)
        }
        if (params.detached === true) {
          this.launches += 1
          if (upgrading && this.launches === 2) {
            expect(installed.map((bytes) => [...bytes])).toEqual([[1], [2]])
            expect(this.distributionVersion).toBe(await distributionStampFor(new Uint8Array([2])))
            const launch = JSON.parse(
              (params.env as Record<string, string>).AB_BUILD_RUNNER_OPTIONS!,
            ) as { slug: string; instance: string }
            const attach = await store.append(launch.slug, {
              actor: KERNEL,
              type: 'runner.attached',
              payload: { instance: launch.instance, host: 'guest' },
            })
            await store.append(launch.slug, {
              actor: KERNEL,
              type: 'runner.runtime-recorded',
              payload: {
                instance: launch.instance,
                attachedSeq: attach.seq,
                runtime: { ...target, source: guestRuntime.source },
              },
            })
          }
          const cmdId = `cmd-e2e-${this.launches}`
          this.observed.set(cmdId, null)
          const command: VercelCommand = {
            exitCode: null,
            cmdId,
            kill: async () => undefined,
            wait: (waitParams?: { signal?: AbortSignal }) => this.waitCommand(cmdId, waitParams),
          }
          return command
        }
        return {
          exitCode:
            params.cmd === 'git' && (params.args as string[] | undefined)?.includes('--unset-all')
              ? 5
              : 0,
        }
      }
      async writeFiles(files: Array<{ path: string; content: Uint8Array }>) {
        for (const file of files)
          if (file.path.endsWith('.tgz')) installed.push(file.content.slice())
      }
      async stop() {}
      async delete() {
        this.deleted = true
      }
      async update(_params: { networkPolicy?: NetworkPolicy }) {}
      async extendTimeout() {}
    }

    const sandbox = new DetachedSandboxDouble()
    let created = false
    let creates = 0
    const facade: VercelSandboxFacade = {
      get: async () => (created && !sandbox.deleted ? sandbox : null),
      create: async () => {
        created = true
        creates += 1
        sandbox.deleted = false
        return sandbox
      },
      listSnapshots: async () => [],
      deleteSnapshot: async () => {},
    }
    const hostCommands: string[][] = []
    const exec: Exec = async (cmd, options) => {
      hostCommands.push([...cmd])
      const ref = cmd.at(-1)
      if (cmd.includes('get-url'))
        return { stdout: 'https://github.com/acme/app.git\n', stderr: '', exitCode: 0 }
      if (cmd.includes('ls-remote')) {
        const sha = ref === 'refs/heads/main' ? BASE : remote.head
        return { stdout: sha === null ? '' : `${sha}\t${ref}\n`, stderr: '', exitCode: 0 }
      }
      return spawnExec(cmd, options)
    }

    try {
      await mkdir(repo, { recursive: true })
      await Bun.write(
        join(repo, 'autobuild.toml'),
        '[tickets]\nsource = "file"\nreadyState = "Ready"\n[roles.default]\nruntime = "claude"\n',
      )
      await writeFile(join(repo, 'README.md'), 'fixture')
      await spawnExec(['git', 'init', '-q', '-b', 'main'], { cwd: repo })
      await spawnExec(['git', 'add', '.'], { cwd: repo })
      await spawnExec(
        [
          'git',
          '-c',
          'user.name=Autobuild Test',
          '-c',
          'user.email=test@invalid',
          'commit',
          '-qm',
          'fixture',
        ],
        { cwd: repo },
      )
      const tickets = new FakeTicketSource([
        {
          revision: 'fixture',
          ref: { source: 'file', id: 'T-1', title: 'Detached guest settlement' },
          title: 'Detached guest settlement',
          body: '## Problem\nRemote.\n## Acceptance criteria\n- Works.\n## Out of scope\n- None.\n',
          state: 'Ready',
          resolved: false,
          labels: [],
        },
      ])
      Object.defineProperty(tickets, 'name', { value: 'file' })
      const runner = new ScriptedAgentRunner({
        script: async () => defaultTurnResult('unused local runtime'),
      })
      // Fresh provider per invocation, sharing the one environment double: the
      // model of separate invocation processes around one persistent sandbox.
      const makeWiring = (): DispatchWiring => {
        const provider = new VercelSandboxProvider({
          config: {
            image: 'vercel/sandbox/universal:latest',
            vcpus: 4,
            timeoutSeconds: 2700,
            failoverRegions: [],
            environmentVariables: [],
          },
          env: { GITHUB_TOKEN: 'publication-secret' },
          storeRef: 'https://store.example.test',
          storeToken: 'scoped-token',
          delegateCredential: async () => 'delegated-token',
          repo,
          facade,
          exec,
          // Bounded observation waits resolve in milliseconds, never the 5 s
          // default.
          observeWaitMs: 25,
          packageArchive: async () => new Uint8Array([archiveByte]),
        })
        return {
          credentialIssuer: async () => 'delegated-token',
          store,
          tickets,
          forge,
          workspaces: provider,
          buildExecution: provider.buildExecution,
          runtimes: { claude: { runner, servesModels: [] } },
          storeRef: 'https://store.example.test',
          token: 'scoped-token',
          ids,
          uuids: randomUuids(),
          clock: systemClock,
        }
      }
      const dispatch = () =>
        abDispatch({
          targetRepo: repo,
          env: { GITHUB_TOKEN: 'publication-secret' },
          exec,
          stdout: () => undefined,
          stderr: () => undefined,
          once: true,
          plain: true,
          wire: () => makeWiring(),
        })

      // The guest's final acts, performed when the settlement invocation's
      // bounded observation wait reaches the detached command: the same
      // durable sequence the incident evidence recorded (plan, approved plan
      // review, implement notes, and the implement publication request).
      sandbox.guestActs = async () => {
        const slug = (await store.listBuilds())[0]!.slug
        const plan = await store.putArtifact(slug, { kind: 'plan', content: '# Plan' })
        await store.append(slug, {
          actor: agentActor('plan', 's-plan'),
          type: 'plan.completed',
          payload: {
            round: 1,
            artifact: { kind: plan.kind, rev: plan.revision },
            verifySteps: [],
          },
        })
        const review = await store.putArtifact(slug, {
          kind: 'plan-review',
          content: 'approved',
        })
        await store.append(slug, {
          actor: agentActor('plan-review', 's-plan-review'),
          type: 'plan-review.verdict',
          payload: {
            round: 1,
            verdict: 'approve',
            findings: [],
            artifact: { kind: review.kind, rev: review.revision },
          },
        })
        const notes = await store.putArtifact(slug, {
          kind: 'implement-notes',
          content: 'implemented',
        })
        await store.append(slug, {
          actor: agentActor('implement', 's-implement'),
          type: 'publication.requested',
          payload: {
            operation: 'implement',
            branch: `ab/${slug}`,
            sha: SHA,
            round: 1,
            base: BASE,
            artifact: { kind: notes.kind, rev: notes.revision },
          },
        })
      }

      const countEvents = async (type: string): Promise<number> => {
        const slug = (await store.listBuilds())[0]?.slug
        if (slug === undefined) return 0
        return (await store.getEvents(slug)).filter((event) => event.type === type).length
      }
      const dispatchUntil = async (predicate: () => Promise<boolean>): Promise<void> => {
        for (let attempt = 0; attempt < 6; attempt += 1) {
          await dispatch()
          if (await predicate()) return
        }
        throw new Error('log never reached the expected state')
      }

      // First invocation: provisions, launches the implement guest, and
      // detaches at teardown while the guest is still running — its
      // supervision long-poll blocks and is aborted, so no exit is observed.
      await dispatchUntil(async () => (await countEvents('execution.started')) >= 1)
      const slug = (await store.listBuilds())[0]!.slug
      const firstCommandId = [...sandbox.observed.keys()][0]!
      expect(sandbox.launches).toBe(1)
      // The provider's plain lookup still reports no exit: nothing has waited.
      expect(sandbox.observed.get(firstCommandId)).toBeNull()

      if (upgrading) {
        const started = (await store.getEvents(slug)).findLast(
          (e) => e.type === 'execution.started',
        )!
        if (started.type !== 'execution.started') throw new Error('missing execution')
        const instance = started.payload.instance
        await store.claimLease(slug, instance, 60_000)
        const attach = await store.append(slug, {
          actor: KERNEL,
          type: 'runner.attached',
          payload: { instance, host: 'guest' },
        })
        await store.append(slug, {
          actor: KERNEL,
          type: 'runner.runtime-recorded',
          payload: { instance, attachedSeq: attach.seq, runtime: guestRuntime },
        })
        const build = (await store.getBuild(slug))!
        const handoff = {
          correlation: 'remote-upgrade',
          run: 'predecessor',
          lineage: 'launcher',
          from: runtimeIdentity(),
          to: target,
          root: target.source.location,
          cacheId: 'target',
          target: { mode: 'installed' as const, key: 'target', source: '/install' },
        }
        await store.appendRepo(build.repo, {
          actor: DISPATCHER,
          type: 'dispatcher.target-prepared',
          payload: handoff,
        })
        await store.appendRepo(build.repo, {
          actor: DISPATCHER,
          type: 'dispatcher.yield-requested',
          payload: { ...handoff, successor: 'successor', mode: 'drain', evidence: 'compatible' },
        })
        await store.appendRepo(build.repo, {
          actor: DISPATCHER,
          type: 'dispatcher.handoff-started',
          payload: {
            ...handoff,
            successor: 'successor',
            mode: 'drain',
            builds: [],
            remoteBuilds: [{ slug, instance, runtime: guestRuntime }],
          },
        })
        // The predecessor is already gone while the old guest still holds its lease.
        await store.appendRepo(build.repo, {
          actor: DISPATCHER,
          type: 'dispatcher.handoff-completed',
          payload: { ...handoff, successor: 'successor' },
        })
        await authorizeRemoteHandoffs(store, build.repo)
        expect((await store.getBuild(slug))!.lease).toEqual(build.lease)
        expect(await store.heartbeat(slug, instance)).toBe(true)
        expect((await store.getEvents(slug)).some((e) => e.type === 'execution.ended')).toBe(false)
        const finishPhase = sandbox.guestActs!
        sandbox.guestActs = async () => {
          await finishPhase()
          const facts = (await readBuildFacts(store, slug)).value
          const request = relaunchTarget(facts.state, instance, guestRuntime)
          expect(request).toBeDefined()
          await store.append(slug, {
            actor: KERNEL,
            type: 'execution.relaunch-requested',
            payload: request!,
          })
        }
        archiveByte = 2
      }

      // Second invocation: settlement observes the recorded command — the
      // lookup shows no exit, so its bounded wait performs the guest's final
      // acts and observes exit 0 — and settles the execution, lease, and
      // publication.
      await dispatchUntil(async () => (await countEvents('execution.ended')) >= 1)
      const events = await store.getEvents(slug)
      const ended = events.find((event) => event.type === 'execution.ended')
      expect(ended?.payload).toMatchObject({
        outcome: upgrading ? 'relaunch' : 'completed',
        exitCode: 0,
      })
      expect((ended!.payload as { workspaceRef: string }).workspaceRef).toMatch(
        /^autobuild-detached-guest-settlement-g0-/,
      )
      expect(events.some((event) => event.type === 'implement.completed')).toBe(true)
      expect(remote.head).toBe(SHA)
      // The lookup now reports the exit the wait observed.
      expect(sandbox.observed.get(firstCommandId)).toBe(0)

      // The next phase re-attaches in place: a second runner launches on the
      // same environment, and nothing reaps it.
      await dispatchUntil(async () => (await countEvents('execution.started')) >= 2)
      const detached = commands.filter((command) => command.detached === true)
      expect(detached).toHaveLength(2)
      expect(sandbox.launches).toBe(2)
      expect(sandbox.deleted).toBe(false)
      expect(creates).toBe(1)
      if (upgrading) {
        expect(installed.map((bytes) => [...bytes])).toEqual([[1], [2]])
        expect(sandbox.distributionVersion).toBe(await distributionStampFor(new Uint8Array([2])))
        const finalEvents = await store.getEvents(slug)
        expect(finalEvents.filter((e) => e.type === 'execution.relaunch-requested')).toHaveLength(1)
        const attaches = (await readBuildFacts(store, slug)).value.runnerAttaches
        expect(attaches.at(-1)?.runtime).toEqual({ ...target, source: guestRuntime.source })
        const relaunch = finalEvents.find((e) => e.type === 'execution.relaunch-requested')!
        const ended = finalEvents.find((e) => e.type === 'execution.ended')!
        expect(relaunch.seq).toBeLessThan(ended.seq)
        expect(ended.seq).toBeLessThan(attaches.at(-1)!.seq)
        expect(finalEvents.some((e) => e.type === 'infrastructure.failed')).toBe(false)
      }
      expect(hostCommands.some((command) => command.includes('worktree'))).toBe(false)
    } finally {
      await store.close()
      await rm(tmp, { recursive: true, force: true })
    }
  }, 30_000)

// A guest can exit successfully after a verifier's terminal but before its
// session bracket closes. The dispatcher settles that bracket in place and
// the host publishes the summary, with no runner; a verifier that never
// reported is rerun despite awaiting-pr.
test.each(['orphaned', 'normal'] as const)(
  'ended remote final verifier is summarized and considered for landing next tick (%s)',
  async (mode) => {
    const path = await mkdtemp(join(tmpdir(), 'ab-vercel-orphan-'))
    const toml =
      '[tickets]\nsource = "file"\nreadyState = "Ready"\n[roles.default]\nruntime = "scripted"\n[verify]\nsteps = [["e2e"]]\n[verify.e2e]\nkind = "agent"\nskill = "verify-e2e"\n'
    await writeFile(join(path, 'autobuild.toml'), toml)
    const config = parseConfig(toml)
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    const slug = 'orphaned-final-verifier'
    const branch = `ab/${slug}`
    const forge = new FakeForge({ headSha: SHA })
    forge.seedBranch('main', BASE)
    forge.seedBranch(branch, SHA)
    forge.setPrState(1, { state: 'open', mergeable: true })
    await store.createBuild({ slug, repo: path, branch, ticket: { source: 'fake', id: 'T-1' } })
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        repo: path,
        baseBranch: 'main',
        ticket: { source: 'fake', id: 'T-1', title: 'Recover verifier' },
      },
    })
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.provisioned',
      payload: {
        provider: 'fake',
        ref: path,
        path,
        remote: true,
        branch,
        base: { source: 'remote', sha: BASE },
      },
    })
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'spec.imported',
      payload: {
        artifact: { kind: 'spec', rev: 0 },
        ticket: { source: 'fake', id: 'T-1', title: 'Recover verifier' },
      },
    })
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'target.moved',
      payload: { branch: 'main', sha: BASE },
    })
    await store.append(slug, {
      actor: KERNEL,
      type: 'runner.attached',
      payload: { instance: 'old', host: 'remote' },
    })
    await store.append(slug, { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
    await store.append(slug, {
      actor: agentActor('plan', 'plan'),
      type: 'plan.completed',
      payload: { round: 1, artifact: { kind: 'plan', rev: 0 } },
    })
    await store.append(slug, { actor: KERNEL, type: 'plan-review.started', payload: { round: 1 } })
    await store.append(slug, {
      actor: agentActor('plan-review', 'review'),
      type: 'plan-review.verdict',
      payload: {
        round: 1,
        verdict: 'approve',
        findings: [],
        artifact: { kind: 'plan-review', rev: 0 },
      },
    })
    await store.append(slug, { actor: KERNEL, type: 'implement.started', payload: { round: 1 } })
    await store.append(slug, {
      actor: agentActor('implement', 'implement'),
      type: 'implement.completed',
      payload: {
        round: 1,
        commits: { base: BASE, head: SHA },
        artifact: { kind: 'implement-notes', rev: 0 },
      },
    })
    await store.append(slug, { actor: KERNEL, type: 'code-review.started', payload: { round: 1 } })
    await store.append(slug, {
      actor: agentActor('code-review', 'review'),
      type: 'code-review.verdict',
      payload: {
        round: 1,
        verdict: 'approve',
        findings: [],
        artifact: { kind: 'code-review', rev: 0 },
      },
    })
    await store.append(slug, {
      actor: KERNEL,
      type: 'verify.started',
      payload: { step: 'e2e', attempt: 1 },
    })
    if (mode === 'orphaned')
      await store.append(slug, {
        actor: KERNEL,
        type: 'session.started',
        payload: {
          session: 'orphan',
          role: 'verify-e2e',
          runner: 'scripted',
          phase: 'verify:e2e',
          round: 1,
        },
      })
    if (mode === 'orphaned')
      await store.append(slug, {
        actor: agentActor('verify-e2e', 'orphan'),
        type: 'verify.completed',
        payload: { step: 'e2e', attempt: 1, outcome: 'pass' },
      })
    await store.append(slug, {
      actor: KERNEL,
      type: 'finalize.completed',
      payload: { pr: { number: 1, url: 'https://fake.forge/pr/1', headSha: SHA } },
    })
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: { provider: 'fake', workspaceRef: path, instance: 'old' },
    })
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.ended',
      payload: { instance: 'old', workspaceRef: path, outcome: 'completed', exitCode: 0 },
    })
    const tickets = new FakeTicketSource([])
    await tickets.create(
      { title: 'Recover verifier', body: '', labels: [] },
      { requestedId: 'T-1' },
    )
    let launches = 0
    let verifierCalls = 0
    const exec: Exec = async () => ({
      stdout: `${BASE}\trefs/heads/main\n`,
      stderr: '',
      exitCode: 0,
    })
    const dispatcher = () =>
      new Dispatcher({
        store,
        config,
        clock,
        repo: path,
        ids: sequentialIds(),
        forge,
        exec,
        tickets,
        workspaces: new FakeWorkspaceProvider({ root: path, mode: 'logical' }),
        // The host's publication settlement, as the dispatch loop wires it.
        settlePublication: (slug) =>
          settleSummaryRequests({
            store,
            forge,
            slug,
            workspacePath: path,
            storeRef: 'https://store.test',
            clock,
            holder: 'host',
          }),
        launchRunner: async () => {
          launches++
          const runner = new BuildRunner({
            store: store.scopeBuild(slug),
            config,
            clock,
            slug,
            branch,
            workspacePath: path,
            instance: 'replacement',
            host: 'test',
            ids: sequentialIds(),
            forge,
            exec,
            runtimes: {
              scripted: {
                runner: new ScriptedAgentRunner({
                  script: async (ctx) => {
                    verifierCalls++
                    if (mode === 'orphaned') throw new Error('completed verifier must not rerun')
                    await store.append(slug, {
                      actor: agentActor('verify-e2e', ctx.opts.env.AB_SESSION!),
                      type: 'verify.completed',
                      payload: { step: 'e2e', attempt: 1, outcome: 'pass' },
                    })
                    await new Promise<void>((resolve) => setImmediate(resolve))
                    return defaultTurnResult('complete')
                  },
                }),
                servesModels: [],
              },
            },
          })
          await runner.run()
          await store.releaseLease(slug, 'replacement')
          await settleSummaryRequests({
            store,
            forge,
            slug,
            workspacePath: path,
            storeRef: 'https://store.test',
            clock,
            holder: 'host',
          })
          return 'scheduled'
        },
      })
    const d = dispatcher()
    // An orphaned bracket is settled in place, without a runner.
    expect((await d.tick({ acceptNewWork: false })).swept).toBe(mode === 'orphaned' ? 0 : 1)
    await d.tick({ acceptNewWork: false })
    await d.tick({ acceptNewWork: false })
    const events = await store.getEvents(slug)
    const ended = events.find((e) => e.type === 'session.ended')!
    expect(ended).toBeDefined()
    if (mode === 'orphaned') expect(ended.payload).toMatchObject({ outcome: 'reclaimed' })
    expect(events.some((e) => e.type === 'session.suspended')).toBe(false)
    expect(events.some((e) => e.type === 'pr-summary.requested')).toBe(true)
    expect(events.some((e) => e.type === 'pr-summary.settled')).toBe(true)
    expect(events.find((e) => e.type === 'landing.decided')?.payload).toMatchObject({
      candidate: { head: SHA, parent: BASE },
      mode: 'auto',
      rule: { default: true },
    })
    expect(verifierCalls).toBe(mode === 'orphaned' ? 0 : 1)
    expect((await readBuildFacts(store, slug)).value.state.sessions.open).toHaveLength(0)
    await dispatcher().tick({ acceptNewWork: false })
    // The stale verify occurrence coalesces into the rerun verifier's cycle,
    // so the normal mode no longer spends a launch on its summary handoff;
    // the orphaned mode needs none at all.
    expect(launches).toBe(mode === 'orphaned' ? 0 : 1)
  },
)

const output = (exitCode: number, stdout = '', stderr = '') => ({
  exitCode,
  stdout: async () => stdout,
  stderr: async () => stderr,
})

async function partialSandboxFixture(opts: {
  slug: string
  maxInfrastructureAttempts: number
  partial: VercelSandboxHandle['runCommand']
}) {
  const path = await mkdtemp(join(tmpdir(), `ab-vercel-${opts.slug}-`))
  const toml = `[tickets]\nsource = "file"\nreadyState = "Ready"\n[roles.default]\nruntime = "scripted"\n[policy]\nmaxInfrastructureAttempts = ${opts.maxInfrastructureAttempts}\nmaxDispatchAttempts = 10\n`
  const config = parseConfig(toml)
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  const slug = opts.slug
  const branch = `ab/${slug}`
  const forge = new FakeForge({ headSha: SHA })
  forge.seedBranch('main', BASE)
  const ticket = { source: 'fake', id: 'T-1', title: opts.slug }
  await store.createBuild({ slug, repo: path, branch, ticket })
  await store.append(slug, {
    actor: DISPATCHER,
    type: 'build.created',
    payload: { repo: path, baseBranch: 'main', ticket },
  })
  await store.append(slug, {
    actor: DISPATCHER,
    type: 'spec.imported',
    payload: { artifact: { kind: 'spec', rev: 0 }, ticket },
  })
  await store.append(slug, {
    actor: DISPATCHER,
    type: 'target.moved',
    payload: { branch: 'main', sha: BASE },
  })
  const tickets = new FakeTicketSource([])
  await tickets.create({ title: opts.slug, body: '', labels: [] }, { requestedId: 'T-1' })

  const deleted: string[] = []
  const created: string[] = []
  const sandboxes = new Map<string, VercelSandboxHandle>()
  const handle = (name: string, run: VercelSandboxHandle['runCommand']): VercelSandboxHandle => ({
    name,
    getCommand: async () => {
      throw new Error('no commands were started')
    },
    runCommand: run,
    writeFiles: async () => {},
    stop: async () => undefined,
    delete: async () => {
      sandboxes.delete(name)
    },
    update: async () => {},
    extendTimeout: async () => {},
  })
  /** A provision that completes: markers persist and Bun reports the pin. */
  const healthy = (name: string) => {
    let provisioned = false
    let distribution: string | undefined
    let head = BASE
    return handle(name, async (params) => {
      const args = params.args ?? []
      if (params.cmd === VERCEL_BUN_EXECUTABLE && args[0] === '--version')
        return output(0, `${VERCEL_BUN_VERSION}\n`)
      if (params.cmd === 'test') return output(provisioned ? 0 : 1)
      if (params.cmd === 'touch') provisioned = true
      if (params.cmd === 'git' && args[0] === 'checkout' && args[1] === '-B') head = args[3]!
      if (params.cmd === 'git' && args[0] === 'rev-parse' && args.includes('HEAD^{commit}'))
        return output(0, `${head}\n${head}\n`)
      if (params.cmd === 'cat' && args[0] === VERCEL_DISTRIBUTION_VERSION_MARKER)
        return distribution === undefined ? output(1) : output(0, distribution)
      if (params.cmd === 'sh' && args[4] === VERCEL_DISTRIBUTION_VERSION_MARKER)
        distribution = args[3]
      if (params.cmd === 'git' && args.includes('--unset-all')) return output(5)
      return output(0)
    })
  }
  const facade: VercelSandboxFacade = {
    get: async (name) => sandboxes.get(name) ?? null,
    create: async (input) => {
      created.push(input.name)
      if (input.name.includes('-g0-')) {
        // The VM is registered, then the invocation ends mid-provision.
        sandboxes.set(input.name, handle(input.name, opts.partial))
        throw new Error('provision timed out')
      }
      const sandbox = healthy(input.name)
      sandboxes.set(input.name, sandbox)
      return sandbox
    },
    deleteByName: async (name) => {
      deleted.push(name)
      return sandboxes.delete(name) ? 'confirmed' : 'absent'
    },
    listSnapshots: async () => [],
    deleteSnapshot: async () => {},
  }
  const exec: Exec = async (cmd) => {
    if (cmd.includes('get-url'))
      return { stdout: 'https://github.com/acme/app.git\n', stderr: '', exitCode: 0 }
    if (cmd.includes('ls-remote')) {
      // The build branch was never published, so the recorded base applies.
      const ref = cmd.at(-1)
      return {
        stdout: ref === 'refs/heads/main' ? `${BASE}\t${ref}\n` : '',
        stderr: '',
        exitCode: 0,
      }
    }
    return { stdout: '', stderr: '', exitCode: 0 }
  }
  const provider = new VercelSandboxProvider({
    config: {
      image: 'vercel/sandbox/universal:latest',
      vcpus: 4,
      timeoutSeconds: 2700,
      failoverRegions: [],
      environmentVariables: [],
    },
    env: { GITHUB_TOKEN: 'publication-secret' },
    storeRef: 'https://store.example.test',
    storeToken: 'scoped-token',
    delegateCredential: async () => 'delegated-token',
    repo: path,
    facade,
    exec,
    observeWaitMs: 25,
    packageArchive: async () => new Uint8Array([1]),
  })
  const launchedInto: Array<string | undefined> = []
  const dispatcher = new Dispatcher({
    store,
    config,
    clock,
    repo: path,
    ids: sequentialIds(),
    forge,
    exec,
    tickets,
    workspaces: provider,
    launchRunner: async (launched) => {
      launchedInto.push((await readBuildFacts(store, launched)).value.workspace?.ref)
      return 'scheduled'
    },
  })
  const tick = async () => {
    await dispatcher.tick({ acceptNewWork: false })
    await dispatcher.drainProvisioning()
    clock.advance(10 * 60_000)
  }
  return { path, config, store, slug, provider, created, deleted, launchedInto, tick }
}

/** AUT-1086 regression: a provision that times out leaves a named VM with no
 * marker and no checkout. Every git or agent command in it fails exactly as
 * observed. Release must record the loss, delete the VM by name and reach a
 * fresh next-generation provision without any tick ending abnormally. */
test('a half-provisioned sandbox is released and replaced without stopping the dispatcher', async () => {
  const chdir = `chdir ${VERCEL_WORKSPACE_PATH}: no such file or directory`
  const bun = 'fork/exec /opt/autobuild-runtime/node_modules/.bin/bun: no such file or directory'
  const detached: string[] = []
  const { path, config, store, slug, provider, created, deleted, launchedInto, tick } =
    await partialSandboxFixture({
      slug: 'half-provisioned',
      maxInfrastructureAttempts: 2,
      partial: async (params) => {
        if (params.detached === true) {
          detached.push('partial')
          throw new Error(bun)
        }
        if (params.cwd === VERCEL_WORKSPACE_PATH) throw new Error(chdir)
        if (params.cmd === 'test') return { exitCode: 1 }
        return { exitCode: 0 }
      },
    })
  const types = async () => (await store.getEvents(slug)).map((event) => event.type)

  // 1. Provision times out, leaving g0 without a marker or checkout.
  await tick()
  expect(created).toHaveLength(1)
  const g0 = created[0]!
  expect(g0).toContain('-g0-')
  expect(await types()).toContain('dispatch.failed')
  // 2. The retry finds the marker-less VM and flags it.
  for (let n = 0; n < 4 && !(await types()).includes('workspace.cleanup-required'); n++) {
    const state = (await readBuildFacts(store, slug)).value.state
    if (state.openEscalations.length > 0)
      await controlBuild({ store, repo: path, slug, user: 'ops', action: { kind: 'answer' } })
    await tick()
  }
  expect(await types()).toContain('workspace.cleanup-required')
  // 3. The observed start failure exhausts the infrastructure budget; the
  // operator answers with a bare retry.
  await appendInfrastructureFailure(
    { store, ids: sequentialIds() },
    {
      slug,
      events: (await readBuildFacts(store, slug)).value,
      maxAttempts: config.policy.maxInfrastructureAttempts,
      provider: provider.name,
      workspaceRef: g0,
      instance: 'dispatcher-recovery',
      operation: 'start',
      error: new Error(bun),
      cleanupPending: false,
    },
  )
  // 4. Every tick completes until the next generation is provisioned.
  for (let n = 0; n < 6 && !created.some((name) => name.includes('-g1-')); n++) {
    const state = (await readBuildFacts(store, slug)).value.state
    if (state.openEscalations.length > 0)
      await controlBuild({ store, repo: path, slug, user: 'ops', action: { kind: 'answer' } })
    await tick()
  }

  expect(detached).toEqual([])
  expect(launchedInto).not.toContain(g0)
  expect(deleted).toContain(g0)
  expect(created.some((name) => name.includes('-g1-'))).toBe(true)
  const events = await store.getEvents(slug)
  const order = [
    'workspace.cleanup-required',
    'workspace.fenced',
    'workspace.commits-lost',
    'infrastructure.cleanup-attempted',
    'workspace.released',
  ].map((type) => events.findIndex((event) => event.type === type))
  expect(order.every((index) => index >= 0)).toBe(true)
  expect([...order].sort((a, b) => a - b)).toEqual(order)
  expect(events.find((event) => event.type === 'workspace.commits-lost')?.payload).toMatchObject({
    shas: [],
  })
  expect(
    events.find((event) => event.type === 'infrastructure.cleanup-attempted')?.payload,
  ).toMatchObject({ outcome: 'confirmed' })
  expect(
    events.find(
      (event) =>
        event.type === 'workspace.provision-started' && event.seq > events[order.at(-1)!]!.seq,
    )?.payload,
  ).toMatchObject({ generation: 1 })
})

test('a half-provisioned sandbox whose clone lacks the base is released without escalation', async () => {
  const { store, slug, created, deleted, tick } = await partialSandboxFixture({
    slug: 'half-cloned',
    maxInfrastructureAttempts: 3,
    partial: async (params) => {
      if (params.detached === true) throw new Error('a half-cloned VM never executes')
      const args = params.args ?? []
      if (params.cmd === 'test') return output(args[0] === '-e' ? 0 : 1)
      if (params.cmd === 'git' && args[0] === 'cat-file')
        return output(128, '', `fatal: Not a valid object name ${args[2]}\n`)
      if (params.cmd === 'git' && args.includes('HEAD^{commit}'))
        return output(128, '', 'fatal: Needed a single revision\n')
      if (params.cmd === 'git' && args[0] === 'rev-parse') return output(1)
      return output(0)
    },
  })
  const provisioned = async () =>
    (await store.getEvents(slug)).find(
      (event) => event.type === 'workspace.provisioned' && event.payload.ref.includes('-g1-'),
    )

  for (let n = 0; n < 8 && !(await provisioned()); n++) {
    await tick()
  }

  const g0 = created[0]!
  expect(g0).toContain('-g0-')
  expect(deleted).toContain(g0)
  const events = await store.getEvents(slug)
  const order = [
    'workspace.cleanup-required',
    'workspace.fenced',
    'workspace.commits-preserved',
    'infrastructure.cleanup-attempted',
    'workspace.released',
  ].map((type) => events.findIndex((event) => event.type === type))
  expect(order.every((index) => index >= 0)).toBe(true)
  expect([...order].sort((a, b) => a - b)).toEqual(order)
  expect(
    events.find((event) => event.type === 'workspace.commits-preserved')?.payload,
  ).toMatchObject({ ref: g0, heads: [] })
  expect(
    events.find((event) => event.type === 'infrastructure.cleanup-attempted')?.payload,
  ).toMatchObject({ outcome: 'confirmed' })
  // Detecting the missing marker is an ordinary provision failure; cleanup
  // itself (fence through release) records none.
  const fenced = events[order[1]!]!.seq
  expect(
    events.filter(
      (event) =>
        event.type === 'infrastructure.failed' &&
        (event.seq > fenced || event.payload.operation === 'reconcile'),
    ),
  ).toEqual([])
  expect((await readBuildFacts(store, slug)).value.state.openEscalations).toEqual([])
  expect(await provisioned()).toBeDefined()
})

/** Bounded hosted invocations over the real provider: each invocation is a
 * fresh Dispatcher and provider over one store, facade and manual clock, a
 * tick under a 240 s `deadlineAt`, and a teardown at the deadline. The guest
 * double keeps per-name checkout, marker, Bun and checkpoint state, refuses a
 * checkout of any commit but the one it cloned, and logs each provisioning
 * stage command it receives in `ran`; `gate` holds one provisioning command
 * until the test rejects it. `moveMain` advances the remote target. */
async function boundedInvocations(
  slug: string,
  scenario: { provisioning?: Array<{ name: string; command: string }> } = {},
) {
  const path = await mkdtemp(join(tmpdir(), `ab-vercel-${slug}-`))
  const config = parseConfig(
    '[tickets]\nsource = "file"\nreadyState = "Ready"\n[roles.default]\nruntime = "scripted"\n[policy]\nmaxInfrastructureAttempts = 1\nmaxDispatchAttempts = 10\n',
  )
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  const branch = `ab/${slug}`
  const forge = new FakeForge({ headSha: SHA })
  forge.seedBranch('main', BASE)
  const ticket = { source: 'fake', id: 'T-1', title: slug }
  await store.createBuild({ slug, repo: path, branch, ticket })
  await store.append(slug, {
    actor: DISPATCHER,
    type: 'build.created',
    payload: { repo: path, baseBranch: 'main', ticket },
  })
  await store.append(slug, {
    actor: DISPATCHER,
    type: 'spec.imported',
    payload: { artifact: { kind: 'spec', rev: 0 }, ticket },
  })
  await store.append(slug, {
    actor: DISPATCHER,
    type: 'target.moved',
    payload: { branch: 'main', sha: BASE },
  })
  const tickets = new FakeTicketSource([])
  await tickets.create({ title: slug, body: '', labels: [] }, { requestedId: 'T-1' })

  const created: string[] = []
  const launchedInto: Array<string | undefined> = []
  const guests = new Map<
    string,
    {
      checkout: boolean
      provisioned: boolean
      head: string
      cloned: string
      bun: string
      stamp?: string
      checkpoints: Map<string, string>
      ran: string[]
    }
  >()
  const sandboxes = new Map<string, VercelSandboxHandle>()
  const control = {
    /** Advanced on each `create`, modelling the provider's wall time. */
    createMs: 0,
    /** The remote target head `ls-remote refs/heads/main` reports. */
    mainHead: BASE,
    /** Blocks the matching provisioning command on the returned promise,
     * which may also supply the command's result. */
    gate: undefined as
      | ((params: Record<string, unknown>) =>
          | Promise<{
              exitCode: number
              stdout?: () => Promise<string>
              stderr?: () => Promise<string>
            }>
          | undefined)
      | undefined,
  }
  const double = (name: string): VercelSandboxHandle => {
    const guest = guests.get(name)!
    return {
      name,
      getCommand: async () => {
        throw new Error('no detached commands in this scenario')
      },
      runCommand: async (params) => {
        const args = (params.args as string[] | undefined) ?? []
        const stage =
          params.cmd === 'git' && args[0] === 'checkout'
            ? 'checkout'
            : params.cmd === 'npm'
              ? 'bun'
              : params.cmd === 'sh' && params.sudo === true
                ? `step:${args[1]}`
                : params.cmd === 'tar'
                  ? 'distribution'
                  : params.cmd === 'sh' && args[1]?.includes('--frozen-lockfile')
                    ? 'dependencies'
                    : params.cmd === 'touch'
                      ? 'marker'
                      : undefined
        if (stage !== undefined) guest.ran.push(stage)
        const held = control.gate?.(params)
        if (held !== undefined) return held
        if (params.cmd === 'sh' && args[2] === 'provision-checkpoint') {
          guest.checkpoints.set(args[4]!, args[5]!)
          return { exitCode: 0 }
        }
        if (params.cmd === 'sh' && args[2] === 'provision-checkpoints') {
          const listing = [...guest.checkpoints].map(([key, fp]) => `${key} ${fp}\n`).join('')
          return { exitCode: 0, stdout: async () => listing, stderr: async () => '' }
        }
        if (params.cmd === 'sh' && args[2] === 'provision-checkpoints-clear') {
          for (const key of args.slice(4)) guest.checkpoints.delete(key)
          return { exitCode: 0 }
        }
        if (params.cmd === 'test')
          return {
            exitCode: (
              args[1] === `${VERCEL_WORKSPACE_PATH}/.git`
                ? guest.checkout
                : guest.provisioned
            )
              ? 0
              : 1,
          }
        if (params.cmd === 'touch') guest.provisioned = true
        if (params.cmd === VERCEL_BUN_EXECUTABLE && args[0] === '--version')
          return { exitCode: 0, stdout: async () => `${guest.bun}\n` }
        if (params.cmd === 'npm') {
          const requested = args.find((arg) => arg.startsWith('bun@'))
          if (requested !== undefined) guest.bun = requested.slice('bun@'.length)
        }
        if (params.cmd === 'cat' && args[0] === VERCEL_DISTRIBUTION_VERSION_MARKER)
          return guest.stamp === undefined
            ? { exitCode: 1 }
            : { exitCode: 0, stdout: async () => guest.stamp! }
        if (
          params.cmd === 'sh' &&
          args[1] === 'printf %s "$1" > "$2"' &&
          args[4] === VERCEL_DISTRIBUTION_VERSION_MARKER
        )
          guest.stamp = args[3]
        if (params.cmd === 'git' && args[0] === 'checkout' && args[1] === '-B') {
          if (args[3] !== guest.cloned)
            return { exitCode: 128, stderr: async () => `fatal: not a commit: ${args[3]}` }
          guest.head = args[3]!
        }
        if (params.cmd === 'git' && args[0] === 'rev-parse' && args[1] === '--verify')
          return { exitCode: 0, stdout: async () => `${guest.head}\n`, stderr: async () => '' }
        if (params.cmd === 'git' && args[0] === 'rev-parse' && args.includes('HEAD^{commit}'))
          return { exitCode: 0, stdout: async () => `${guest.head}\n${guest.head}\n` }
        if (params.cmd === 'git' && args.includes('--unset-all')) return { exitCode: 5 }
        return { exitCode: 0 }
      },
      writeFiles: async () => {},
      stop: async () => undefined,
      delete: async () => {
        sandboxes.delete(name)
      },
      update: async () => {},
      extendTimeout: async () => {},
    }
  }
  const facade: VercelSandboxFacade = {
    get: async (name) => sandboxes.get(name) ?? null,
    create: async (input) => {
      created.push(input.name)
      clock.advance(control.createMs)
      const revision = (input.source as { revision: string }).revision
      guests.set(input.name, {
        checkout: true,
        provisioned: false,
        head: revision,
        cloned: revision,
        bun: 'none',
        checkpoints: new Map(),
        ran: [],
      })
      sandboxes.set(input.name, double(input.name))
      return sandboxes.get(input.name)!
    },
    deleteByName: async (name) => (sandboxes.delete(name) ? 'confirmed' : 'absent'),
    listSnapshots: async () => [],
    deleteSnapshot: async () => {},
  }
  const exec: Exec = async (cmd) => {
    if (cmd.includes('get-url'))
      return { stdout: 'https://github.com/acme/app.git\n', stderr: '', exitCode: 0 }
    if (cmd.includes('ls-remote')) {
      const ref = cmd.at(-1)
      return {
        stdout: ref === 'refs/heads/main' ? `${control.mainHead}\t${ref}\n` : '',
        stderr: '',
        exitCode: 0,
      }
    }
    return { stdout: '', stderr: '', exitCode: 0 }
  }
  const BUDGET_MS = 240_000
  /** One bounded invocation: `preTickMs` of earlier tick work, the tick, then
   * provisioning drained or, past the deadline, torn down. */
  const invoke = async (
    opts: { preTickMs?: number; running?: Promise<void>; onDeadline?: () => void } = {},
  ) => {
    const start = clock().getTime()
    const deadlineAt = start + BUDGET_MS
    const dispatcher = new Dispatcher({
      store,
      config,
      clock,
      repo: path,
      ids: sequentialIds(),
      forge,
      exec,
      tickets,
      workspaces: new VercelSandboxProvider({
        config: {
          image: 'vercel/sandbox/universal:latest',
          vcpus: 4,
          timeoutSeconds: 2700,
          failoverRegions: [],
          environmentVariables: [],
          provisioning: scenario.provisioning ?? [],
        },
        env: { GITHUB_TOKEN: 'publication-secret' },
        storeRef: 'https://store.example.test',
        storeToken: 'scoped-token',
        delegateCredential: async () => 'delegated-token',
        repo: path,
        facade,
        exec,
        observeWaitMs: 25,
        packageArchive: async () => new Uint8Array([1]),
        runtimeReferences: [],
      }),
      launchRunner: async (launched) => {
        launchedInto.push((await readBuildFacts(store, launched)).value.workspace?.ref)
        return 'scheduled'
      },
    })
    clock.advance(opts.preTickMs ?? 0)
    const report = await dispatcher.tick({ acceptNewWork: false, deadlineAt })
    await opts.running
    if (opts.onDeadline !== undefined) {
      // The provision is still running at the budget: tear it down.
      clock.set(new Date(deadlineAt).toISOString())
      await dispatcher.stopProvisioning()
      opts.onDeadline()
    }
    await dispatcher.drainProvisioning()
    if (clock().getTime() < deadlineAt) clock.set(new Date(deadlineAt).toISOString())
    clock.advance(60_000)
    return report
  }
  const events = () => store.getEvents(slug)
  /** Move the remote target branch between invocations. */
  const moveMain = (sha: string) => {
    control.mainHead = sha
    forge.seedBranch('main', sha)
  }
  return { invoke, events, created, launchedInto, guests, control, moveMain }
}

test('a provision the remaining budget cannot cover is deferred and launched by the next invocation', async () => {
  const h = await boundedInvocations('budget-deferred')
  h.control.createMs = 140_000

  // Invocation 1: the claim lands 120 s in, under the 150 s estimate.
  const first = await h.invoke({ preTickMs: 120_000 })
  expect(first.provisioningDeferred).toBe(1)
  expect(h.created).toEqual([])
  // Invocation 2: a full budget covers the 140 s provision.
  const second = await h.invoke()
  expect(second.provisioning).toBe(1)
  expect(h.created).toHaveLength(1)
  expect(h.launchedInto).toEqual([h.created[0]])
  const events = await h.events()
  expect(events.filter((event) => event.type === 'infrastructure.failed')).toEqual([])
  expect(events.filter((event) => event.type === 'escalation.raised')).toEqual([])
})

/** One invocation provisions until the first command `held` matches, which is
 * still running at the deadline and rejects after teardown kills it. */
async function invokeUntilTeardown(
  h: Awaited<ReturnType<typeof boundedInvocations>>,
  held: (params: Record<string, unknown>) => boolean,
  /** The stage the abandonment fact must name. */
  during: string,
) {
  let reject!: (error: Error) => void
  let reached!: () => void
  const running = new Promise<void>((resolve) => {
    reached = resolve
  })
  h.control.gate = (params) => {
    if (!held(params)) return undefined
    reached()
    return new Promise<never>((_, rejectHeld) => {
      reject = rejectHeld
    })
  }
  const first = await h.invoke({
    running,
    onDeadline: () => {
      h.control.gate = undefined
      reject(new Error('command killed'))
    },
  })
  expect(first.provisioning).toBe(1)
  const torn = await h.events()
  expect(torn.at(-1)?.payload).toMatchObject({
    abandoned: 'teardown',
    error: expect.stringMatching(
      new RegExp(
        `^provisioning abandoned at dispatcher teardown during ${during} after \\d+s; the next supervisor adopts the open marker$`,
      ),
    ),
  })
}

const isDependencyInstall = (params: Record<string, unknown>) =>
  params.cmd === 'sh' && String((params.args as string[])[1]).includes('--frozen-lockfile')

/** Invocation 1 provisions until the dependency install and is torn down. */
async function abandonAtDependencyInstall(slug: string) {
  const h = await boundedInvocations(slug)
  await invokeUntilTeardown(h, isDependencyInstall, 'dependency install')
  const g0 = h.created[0]!
  expect(h.guests.get(g0)).toMatchObject({ checkout: true, provisioned: false })
  return { h, g0 }
}

test('provisioning cut off at teardown is finished in the same generation by the next invocation', async () => {
  const { h, g0 } = await abandonAtDependencyInstall('teardown-adopted')

  await h.invoke()
  expect(h.created).toEqual([g0])
  expect(h.guests.get(g0)?.provisioned).toBe(true)
  expect(h.launchedInto).toEqual([g0])
  const events = await h.events()
  expect(events.filter((event) => event.type === 'workspace.cleanup-required')).toEqual([])
  expect(events.filter((event) => event.type === 'infrastructure.failed')).toEqual([])
  expect(
    events
      .filter((event) => event.type === 'workspace.provision-started')
      .map((event) => event.payload),
  ).toEqual([
    expect.objectContaining({ generation: 0 }),
    expect.objectContaining({ generation: 0 }),
  ])
})

test('a provision longer than one invocation resumes across invocations without repeating completed stages while main advances', async () => {
  const NEXT = 'c'.repeat(40)
  const NEXT2 = 'd'.repeat(40)
  const h = await boundedInvocations('teardown-resumed', {
    provisioning: [
      { name: 'first', command: 'step first' },
      { name: 'second', command: 'step second' },
    ],
  })
  await invokeUntilTeardown(
    h,
    (params) => params.cmd === 'sh' && (params.args as string[])[1] === 'step second',
    'system provisioning step second',
  )
  h.moveMain(NEXT)
  await invokeUntilTeardown(h, isDependencyInstall, 'dependency install')
  h.moveMain(NEXT2)
  await h.invoke()

  const g0 = h.created[0]!
  expect(h.created).toEqual([g0])
  expect(h.launchedInto).toEqual([g0])
  const events = await h.events()
  for (const type of ['workspace.cleanup-required', 'infrastructure.failed', 'escalation.raised'])
    expect(events.filter((event) => event.type === type)).toEqual([])
  expect(
    events
      .filter((event) => event.type === 'workspace.provision-started')
      .map((event) => event.payload),
  ).toEqual([0, 0, 0].map((generation) => expect.objectContaining({ generation })))
  expect(events.findLast((event) => event.type === 'workspace.provisioned')?.payload).toMatchObject(
    { base: { sha: BASE } },
  )
  // Each stage ran once, except the two a teardown cut off, which reran once.
  expect(h.guests.get(g0)?.ran).toEqual([
    'checkout',
    'bun',
    'step:step first',
    'step:step second',
    'step:step second',
    'distribution',
    'dependencies',
    'dependencies',
    'marker',
  ])
})

test('an abandoned sandbox that cannot be finished is replaced without consuming an infrastructure attempt', async () => {
  const { h, g0 } = await abandonAtDependencyInstall('teardown-replaced')
  h.guests.get(g0)!.checkout = false

  for (let n = 0; n < 4 && h.launchedInto.length === 0; n++) await h.invoke()
  const events = await h.events()
  expect(events.some((event) => event.type === 'workspace.cleanup-required')).toBe(true)
  expect(events.findLast((event) => event.type === 'workspace.released')?.payload).toMatchObject({
    ref: g0,
  })
  expect(h.created).toHaveLength(2)
  expect(h.created[1]).toContain('-g1-')
  expect(h.launchedInto).toEqual([h.created[1]])
  expect(events.filter((event) => event.type === 'infrastructure.failed')).toEqual([])
  expect(events.filter((event) => event.type === 'escalation.raised')).toEqual([])
})

test('a failed provisioning command reaches dispatch.failed with its argv and stderr (#1399)', async () => {
  const h = await boundedInvocations('bun-install-failed')
  h.control.gate = (params) =>
    params.cmd === 'npm'
      ? Promise.resolve({
          exitCode: 1,
          stdout: async () => '',
          stderr: async () => 'npm ERR! 503 Service Unavailable',
        })
      : undefined

  await h.invoke()

  const events = await h.events()
  const failed = events.findLast((event) => event.type === 'dispatch.failed')
  const escalation = events.findLast((event) => event.type === 'escalation.raised')
  for (const part of [
    'requires dispatcher-authorized cleanup',
    'could not provision Bun',
    'sandbox command npm exited 1',
    `argv: npm install --prefix ${VERCEL_BUN_PREFIX} --no-save bun@${VERCEL_BUN_VERSION}`,
    'npm ERR! 503 Service Unavailable',
  ])
    expect((failed?.payload as { error?: string } | undefined)?.error).toContain(part)
  expect(escalation?.payload).toMatchObject({
    question: expect.stringContaining('npm ERR! 503 Service Unavailable'),
  })
})

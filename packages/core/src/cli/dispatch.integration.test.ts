import { LocalGitForge } from '../ports/forge/local-git'
import {
  temporaryDirectories as ownTempDirectories,
  temporaryOriginScratch,
} from '../testing/temp-directories'
import { runtimeIdentity } from '../runtime-identity'
import { RepositoryAttention } from '../kernel/repository-attention'
import { reduceBuild } from '../kernel/reducer'
import { gitRewrite } from '../ports/forge/git-rewrite'
/**
 * `ab dispatch` (src/cli/dispatch.ts): the operator entry into the outer loop.
 *
 * The orchestration-unique surface is tested here — config loading, ticket
 * source selection, and the in-process fire-and-forget `launchRunner` that a
 * `--once` pass must drain before exiting. The Dispatcher + BuildRunner +
 * real-CLI pipeline itself is proven exhaustively by the integration harness
 * (src/scenarios/*.test.ts); this drives abDispatch over that same machinery
 * (real git worktrees, scripted agents on the REAL `ab` CLI) but with fakes
 * injected through the `wire` seam, and asserts a Ready ticket reaches PR-open
 * in one pass.
 */
import { createHash, randomUUID } from 'node:crypto'
import { afterEach, describe, expect, spyOn, test } from 'bun:test'
import { existsSync, readdirSync } from 'node:fs'
import { mkdir, realpath, rename, rm, unlink, writeFile } from 'node:fs/promises'
import { hostname, tmpdir } from 'node:os'
import { join } from 'node:path'
import { pathToFileURL } from 'node:url'
import { configSchema, ticketsSchema } from '../config/schema'
import { resolveCliEnv } from './env'
import { runCli } from './main'
import { abDispatch as realAbDispatch, type DispatchOpts, type DispatchWiring } from './dispatch'
import {
  dashboardContentWidth,
  detailScrollLimit,
  renderDashboard,
  stripAnsi,
  type DashboardRenderer,
} from './dashboard/render'
import { projectHarvest, type DashboardModel } from './dashboard/model'
import { paintableRows } from './dashboard/live'
import type { TerminalInput, TerminalInputEvent, TerminalInputHooks, TerminalOut } from './terminal'
import { createTerminalModeController } from './terminal-restore'
import type { UpgradeNoticeScheduler, UpgradeNoticeTimer } from './upgrade-notice'
import { DISPATCHER, KERNEL, agentActor, humanActor } from '../events/envelope'
import { readHookProgress } from '../processes/hooks'
import type { RepositoryEvent } from '../events/repository'
import { randomUuids, sequentialIds } from '../ids'
import { reduceDispatchStatus } from '../kernel/dispatch-status'
import { reduceDispatchSettings } from '../kernel/dispatch-settings'
import { normalizeGitRemoteUrl } from '../kernel/origin'
import { reduceHarvest } from '../kernel/harvest'
import { FakeForge } from '../ports/forge/fake'
import { FakeWorkspaceProvider } from '../ports/workspace/fake'
import type { PluginRegistry } from '../plugins/registry'
import type { OneShotCompletionInput } from '../ports/runner/one-shot'
import { defaultTurnResult, ScriptedAgentRunner, type ScriptContext } from '../ports/runner/fake'
import { createTicketSource } from '../ports/tickets/create'
import { HostedTicketSource, hostedTicketPolicy } from '../ports/tickets/remote'
import { RemoteUnavailableError } from '../store/remote/retry'
import { AuthError } from '../store/remote/client'
import { FakeTicketSource } from '../ports/tickets/fake'
import { TicketSourceRateLimitError } from '../ports/types'
import type { Ticket, WorkspaceHandle, WorkspaceProvider } from '../ports/types'
import {
  BUILD_EXECUTION_LEASE_TTL_MS,
  type BuildExecution,
} from '../ports/workspace/build-execution'
import { GitWorktreeProvider, spawnExec, type Exec } from '../ports/workspace/git-worktree'
import { InProcessBuildExecution } from '../ports/workspace/in-process-build-execution'
import { WorkspaceRecoveryDeferred } from '../ports/workspace/recovery-step'
import { MemoryBuildStore } from '../store/memory'
import { executionNoProgressReducer } from '../processes/execution-no-progress'
import { BuildRunner, LeaseHeldError, SetupFailureError } from '../processes/build-runner'
import {
  BUILD_EFFECTIVE_CONFIG_ARTIFACT,
  diagnosticArtifact,
  parseBuildConfigMetadata,
  parseEffectiveBuildConfig,
  selectOpenWorkspace,
} from '../processes/build-execution-state'
import {
  makeHarvestScanPacket,
  sampleUnclaimedObservationCount,
  scanUnclaimedObservations,
} from '../processes/harvest'
import {
  promptPart,
  reasoningDeltaPart,
  reasoningEndPart,
  reasoningStartPart,
  sessionPart,
  startPart,
  startStepPart,
  textDeltaPart,
  textEndPart,
  textStartPart,
  toolInputPart,
  toolOutputPart,
} from '../ports/runner/stream-parts'
import { assembleUIMessageDocument } from '../store/streams/assemble'
import type { HarvestExecution, HarvestExecutionStart } from '../ports/workspace/harvest-execution'
import { systemClock, textContent, type BuildStore, type Clock } from '../store/types'
import { manualClock, steppingClock } from '../testing/fixed'
import {
  budgetedFetch,
  createInvocationBudget,
  InvocationBudgetExhaustedError,
  InvocationDeadlineError,
  invocationSignal,
  type InvocationBudget,
} from '../processes/invocation-budget'
import { stallingFetch } from '../testing/invocation-budget'
import { FakeRefreshScheduler } from '../testing/refresh-scheduler'
import {
  CONFORMING_BODY,
  GIT_ID,
  git,
  happyHandlers,
  type Cli,
  type SkillHandlers,
} from '../scenarios/harness'

const mkdtemp = ownTempDirectories(afterEach)
const trackOrigin = temporaryOriginScratch(afterEach)
const abDispatch: typeof realAbDispatch = async (options) => {
  if (options.repository) trackOrigin(options.repository)
  return realAbDispatch(options)
}

// The injected wire supplies a FakeTicketSource and ignores adapter details,
// but `[tickets]` is still required to name the mandatory ready state. This
// fixture pins that the complete table parses and flows through.
const DISPATCH_CONFIG_TOML = `
baseBranch = "main"
capacity = 1

[commands]
test = "test -f ok.marker"

[verify]
steps = ["unit"]

[verify.unit]
kind = "check"
command = "test"

[policy]
stallRounds = 3

[roles.default]
runtime = "claude"

[tickets]
source = "file"
dir = "tickets"
readyLabels = ["autobuild"]
# These tests inject a FakeTicketSource (exact, case-sensitive state match) whose
# tickets default to state "Ready", so the gate names that state verbatim — the
# file source's canonicalization is exercised in dispatcher-file-tickets.integration.test.ts.
readyState = "Ready"

[[merge]]
mode = "consent"
`

async function initOrigin(dir: string, toml = DISPATCH_CONFIG_TOML): Promise<void> {
  await mkdir(dir, { recursive: true })
  await git(['init', '-q', '-b', 'main'], dir)
  await writeFile(join(dir, 'autobuild.toml'), toml)
  await writeFile(join(dir, 'README.md'), 'dispatch e2e origin\n')
  await git(['add', '-A'], dir)
  await git([...GIT_ID, 'commit', '-q', '-m', 'initial'], dir)
  const remote = join(dir, '..', 'origin.git')
  await git(['init', '-q', '--bare', remote], dir)
  await git(['remote', 'add', 'origin', remote], dir)
  await git(['push', '-q', '--set-upstream', 'origin', 'main'], dir)
}

interface Fixture {
  tmp: string
  /** Repository identity: the checkout's normalized origin remote. Since the
   * fixture origin is a local bare repo, this is its path — the store-keyed
   * key for every journal/build event, exactly what the production
   * dispatcher serves. */
  origin: string
  /** The physical main checkout: filesystem consumers (config path, plugin
   * code, worktree state roots, process cwd). */
  checkout: string
  store: MemoryBuildStore
  tickets: FakeTicketSource
  forge: FakeForge
  agents: ScriptedAgentRunner
  cliErrors: string[]
  err: string[]
  /** The injectable wire abDispatch is called with (fakes over real git). */
  wire: () => DispatchWiring
  cleanup: () => Promise<void>
}

/** A wire that supplies fakes over a REAL git worktree provider and a scripted
 * agent driving the real `ab` CLI (the harness happy-path handlers). */
async function makeFixture(
  ticket: Ticket | Ticket[],
  handlers: SkillHandlers,
  toml = DISPATCH_CONFIG_TOML,
  clock: Clock = systemClock,
): Promise<Fixture> {
  const tmp = await mkdtemp(join(tmpdir(), 'ab-dispatch-'))
  const originPath = join(tmp, 'origin')
  await initOrigin(originPath, toml)
  // Git reports its common directory canonically (macOS temp paths gain the
  // `/private` prefix), so fixtures use that same repository identity.
  const checkout = await realpath(originPath)
  // Identity is the checkout's normalized origin remote — the bare fixture
  // remote's path. Store keys and filesystem paths no longer coincide.
  const origin = await realpath(join(tmp, 'origin.git'))

  const ids = sequentialIds()
  const store = new MemoryBuildStore({ clock })
  const forge = new FakeForge()
  const served = new LocalGitForge({ repoRoot: origin })
  forge.remoteBranchSha = (branch) => served.remoteBranchSha(branch)
  forge.isCommitAncestor = (ancestor, descendant) => served.isCommitAncestor(ancestor, descendant)
  const recordPush = forge.pushBranch.bind(forge)
  forge.pushBranch = async (cwd, branch, sha) => {
    await recordPush(cwd, branch, sha)
    await git(['push', '-q', 'origin', `HEAD:refs/heads/${branch}`], cwd)
  }
  forge.rewrite = gitRewrite(spawnExec, false)
  await git(['config', 'user.name', 'ab-test'], checkout)
  await git(['config', 'user.email', 'ab-test@example.invalid'], checkout)
  await git(['config', 'commit.gpgsign', 'false'], checkout)
  const tickets = new FakeTicketSource(Array.isArray(ticket) ? ticket : [ticket])
  const workspaces = new GitWorktreeProvider({ root: join(tmp, 'worktrees') })
  const cliErrors: string[] = []

  // The script IS the agent (§9): route by skill, hand the handler the real
  // CLI bound to this turn's ambient env (D8) over the shared store — exactly
  // as the integration harness does.
  const makeCli = (ctx: ScriptContext): Cli => {
    const env = resolveCliEnv(ctx.opts.env)
    const ws = ctx.opts.workspacePath
    const run = async (argv: string[]): Promise<string[]> => {
      const out: string[] = []
      const errLines: string[] = []
      const code = await runCli(argv, {
        store,
        env,
        workspacePath: ws,
        forge,
        exec: spawnExec,
        ids,
        clock,
        stdout: (line) => out.push(line),
        stderr: (line) => errLines.push(line),
      })
      if (code !== 0) {
        const message = `ab ${argv.join(' ')} exited ${code}: ${errLines.join('\n') || '(no stderr)'}`
        cliErrors.push(message)
        throw new Error(message)
      }
      return out
    }
    return { run, ws, round: env.round, env, ctx }
  }
  const agents = new ScriptedAgentRunner({
    script: async (ctx) => {
      const handler = handlers[ctx.opts.skill] ?? handlers[ctx.opts.skill.replace(/^ab-/, '')]
      if (handler === undefined) throw new Error(`no handler for skill "${ctx.opts.skill}"`)
      return (await handler(makeCli(ctx))) ?? defaultTurnResult(`${ctx.opts.skill} finished`)
    },
  })

  const runtimes = {
    claude: { runner: agents, servesModels: [] },
    scripted: { runner: agents, servesModels: [] },
  }
  // The in-process execution double composes child-side runtimes itself. Keep
  // the plugin fixture available there without registering it in the kernel's
  // builtin map (the real plugin materialization path is still exercised).
  const executionRuntimes = {
    ...runtimes,
    'custom-runtime': {
      runner: agents,
      servesModels: ['custom/'],
      defaultModel: 'custom/default',
    },
  }
  const buildExecution = new InProcessBuildExecution(async (input) => {
    const record = await store.getBuild(input.slug)
    const workspace = selectOpenWorkspace(await store.getEvents(input.slug))
    const artifact = await store.getArtifact(input.slug, BUILD_EFFECTIVE_CONFIG_ARTIFACT)
    if (record === null || workspace === null || artifact === null)
      throw new Error('missing launch state')
    let config = parseEffectiveBuildConfig(artifact)
    try {
      await new BuildRunner({
        store: store.scopeBuild(input.slug),
        config,
        getConfig: async () => {
          const latest = await store.getArtifact(input.slug, BUILD_EFFECTIVE_CONFIG_ARTIFACT)
          if (latest !== null) config = parseEffectiveBuildConfig(latest)
          return config
        },
        runtimes: executionRuntimes,
        workspacePath: workspace.path,
        branch: record.branch ?? `ab/${input.slug}`,
        slug: input.slug,
        exec: spawnExec,
        forge,
        ids,
        clock,
        instance: input.instance,
        host: 'dispatch-test',
        sessionEnv: { AB_STORE: 'memory' },
      }).run()
    } catch (error) {
      await store.putArtifact(
        input.slug,
        diagnosticArtifact({
          instance: input.instance,
          outcome:
            error instanceof LeaseHeldError
              ? 'lease-held'
              : error instanceof SetupFailureError
                ? 'setup-failed'
                : 'failed',
          error: error instanceof Error ? error.message : String(error),
        }),
      )
      throw error
    }
  })

  const wire = (): DispatchWiring => ({
    store,
    tickets,
    forge,
    workspaces,
    buildExecution,
    runtimes,
    storeRef: 'memory', // unused: the scripted CLI writes the shared store by ref
    ids,
    uuids: randomUuids(),
    clock,
  })

  return {
    tmp,
    origin,
    checkout,
    store,
    tickets,
    forge,
    agents,
    cliErrors,
    err: [],
    wire,
    cleanup: async () => {
      await store.close()
      await rm(tmp, { recursive: true, force: true })
    },
  }
}

function readyTicket(id: string, over: Partial<Omit<Ticket, 'ref'>> = {}): Ticket {
  const title = over.title ?? 'Add rate limiting'
  return {
    revision: 'fixture',
    ref: { source: 'fake', id, title },
    ...(over.creationKey !== undefined ? { creationKey: over.creationKey } : {}),
    title,
    body: over.body ?? CONFORMING_BODY,
    state: over.state ?? 'Ready',
    resolved: over.resolved ?? over.state === 'Done',
    labels: over.labels ?? ['autobuild'],
    ...(over.blockedBy !== undefined ? { blockedBy: over.blockedBy } : {}),
  }
}

describe('abDispatch guards', () => {
  for (const [name, toml, expected] of [
    ['missing autobuild.toml is an actionable error', undefined, /autobuild\.toml: not found/],
    [
      'a config with no [tickets] table fails at tickets.readyState',
      'baseBranch = "main"\ncapacity = 1\n',
      'tickets.readyState',
    ],
    [
      'plugin bootstrap failures',
      'plugins = ["missing-dispatch-plugin"]\n[tickets]\nsource = "file"\nreadyState = "ready"\n',
      /missing-dispatch-plugin.*could not be resolved/,
    ],
    [
      'unknown forge selection fails with available names',
      'forge = "missing"\n[tickets]\nsource = "file"\nreadyState = "ready"\n',
      'unknown forge adapter "missing"; available forges: github, local-git',
    ],
  ] as const)
    test(`startup refuses before wiring: ${name}`, async () => {
      const tmp = await mkdtemp(join(tmpdir(), 'ab-dispatch-'))
      try {
        if (toml !== undefined) await writeFile(join(tmp, 'autobuild.toml'), toml)
        let wired = false
        await expect(
          abDispatch({
            targetRepo: tmp,
            env: {},
            exec: spawnExec,
            stdout: () => {},
            stderr: () => {},
            once: true,
            wire: () => {
              wired = true
              throw new Error('wire must not run before startup validation')
            },
          }),
        ).rejects.toThrow(expected)
        expect(wired).toBe(false)
      } finally {
        await rm(tmp, { recursive: true, force: true })
      }
    })

  test('vercel publication credentials fail before production wiring can list or claim tickets', async () => {
    const tmp = await mkdtemp(join(tmpdir(), 'ab-dispatch-vercel-auth-'))
    const repo = join(tmp, 'repo')
    const toml =
      'forge = "github"\n' +
      '[workspace]\nprovider = "vercel-sandbox"\n' +
      '[workspace.config]\ntimeoutSeconds = 2700\n' +
      '[workspace.config.runtimeProvisioning.claude]\ninstall = "true"\npreflight = "true"\n' +
      '[roles.default]\nruntime = "claude"\n' +
      '[tickets]\nsource = "file"\nreadyState = "ready"\n'
    try {
      await initOrigin(repo, toml)
      const exec: Exec = async (cmd, opts) =>
        cmd.includes('get-url')
          ? { stdout: 'https://github.com/acme/app.git\n', stderr: '', exitCode: 0 }
          : spawnExec(cmd, opts)
      await expect(
        abDispatch({
          targetRepo: repo,
          env: { VERCEL_OIDC_TOKEN: 'oidc', AB_TOKEN: 'scoped' },
          exec,
          stdout: () => {},
          stderr: () => {},
          once: true,
          storeRef: 'https://store.example.test',
          takeover: true,
        }),
      ).rejects.toThrow(/publication requires GITHUB_TOKEN or GH_TOKEN/)
    } finally {
      await rm(tmp, { recursive: true, force: true })
    }
  })

  test('origin mode: startup config is fetched from the forge, base branch re-fetched, and local plugins rejected', async () => {
    const baseToml = DISPATCH_CONFIG_TOML
    const branchToml = baseToml.replace('capacity = 1', 'capacity = 4')
    const files = new Map<string, string>([['autobuild.toml', baseToml]])
    const requests: string[] = []
    const transport = (async (
      method: string,
      path: string,
      opts?: { query?: Record<string, string> },
    ) => {
      requests.push(
        `${method} ${path}${opts?.query?.ref !== undefined ? `?ref=${opts.query.ref}` : ''}`,
      )
      if (method === 'GET' && path.includes('/contents/autobuild.toml')) {
        const content = files.get('autobuild.toml')
        if (content === undefined) throw new Error('unreachable')
        return {
          status: 200,
          headers: {},
          bytes: new TextEncoder().encode(opts?.query?.ref === 'main' ? branchToml : content),
        }
      }
      throw new Error(`unexpected GitHub request: ${method} ${path}`)
    }) as never

    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    const wiredOpts: DispatchOpts[] = []
    const dispatch = abDispatch({
      targetRepo: '/this/checkout/does/not/exist',
      repository: 'git@github.com:acme/checkoutless.git',
      originConfigTransport: transport,
      env: {
        AB_STORE: 'https://store.example.test',
        AB_TOKEN: 'scoped',
        GITHUB_TOKEN: 'forge-secret',
      },
      exec: (async () => {
        throw new Error('host exec must not run in origin mode')
      }) as Exec,
      stdout: () => {},
      stderr: () => {},
      once: true,
      wire: (config, opts, state) => {
        wiredOpts.push(opts)
        // Pin the startup config: the FORGE content won (base branch), with
        // no checkout file ever read and no host exec anywhere.
        expect(config.capacity).toBe(4)
        expect(state.repo).toBe('https://github.com/acme/checkoutless')
        expect(state.checkout).not.toBe('/this/checkout/does/not/exist')
        return {
          store,
          tickets: new FakeTicketSource([]),
          forge: new FakeForge(),
          workspaces: new FakeWorkspaceProvider({ root: '/ws', mode: 'logical' }),
          buildExecution: {
            start: () => {
              throw new Error('no builds in origin mode')
            },
          },
          runtimes: {
            claude: {
              runner: new ScriptedAgentRunner({ script: () => defaultTurnResult() }),
              servesModels: [],
            },
          },
          storeRef: 'https://store.example.test',
          ids: sequentialIds(),
          uuids: randomUuids(),
          clock,
          plugins: {
            forges: new Map(),
            workspaceProviders: new Map(),
            runtimes: new Map(),
            ticketSources: new Map(),
            agentRuntimes: new Map(),
            adapters: new Map(),
            registration: [],
            register: () => undefined,
          } as unknown as PluginRegistry,
        }
      },
    })
    await dispatch
    // Startup fetch: default branch, then the configured base branch.
    expect(requests).toEqual([
      'GET repos/acme/checkoutless/contents/autobuild.toml',
      'GET repos/acme/checkoutless/contents/autobuild.toml?ref=main',
    ])
    expect(wiredOpts[0]?.repo).toBe('https://github.com/acme/checkoutless')
    expect((await store.getRepo(wiredOpts[0]!.repo!))?.repo).toBe(
      'https://github.com/acme/checkoutless',
    )
  }, 10_000)

  test('origin mode refuses a config declaring repository-path plugins and missing credentials', async () => {
    const files = new Map<string, string>([
      [
        'autobuild.toml',
        DISPATCH_CONFIG_TOML.replace(
          '[commands]',
          'plugins = ["./checkoutless-local-plugin.ts"]\n[commands]',
        ),
      ],
    ])
    const transport = (async () => ({
      status: 200,
      headers: {},
      bytes: new TextEncoder().encode(files.get('autobuild.toml')),
    })) as never
    const common = {
      targetRepo: '/this/checkout/does/not/exist',
      repository: 'https://github.com/acme/checkoutless',
      env: {
        AB_STORE: 'https://store.example.test',
        AB_TOKEN: 'scoped',
        GITHUB_TOKEN: 'forge-secret',
      },
      exec: spawnExec,
      stdout: () => {},
      stderr: () => {},
      once: true,
      wire: () => {
        throw new Error('wire must not run when the config is rejected')
      },
    }
    await expect(
      abDispatch({ ...common, originConfigTransport: transport } as never),
    ).rejects.toThrow(
      /origin-mode dispatch cannot load the repository-path plugin "\.\/checkoutless-local-plugin\.ts"/,
    )

    // Requirements are validated before the forge fetch.
    await expect(
      abDispatch({
        ...common,
        originConfigTransport: transport,
        env: { AB_STORE: 'http://insecure' },
      } as never),
    ).rejects.toThrow(/origin-mode dispatch requires an HTTPS BuildStore/)
    await expect(
      abDispatch({ ...common, originConfigTransport: transport, env: {} } as never),
    ).rejects.toThrow(/requires an HTTPS BuildStore/)
    // Origin mode never consults the gh CLI: a checkout-less host has none.
    const probes: string[][] = []
    await expect(
      abDispatch({
        ...common,
        originConfigTransport: transport,
        env: { AB_STORE: 'https://store.example.test', AB_TOKEN: 'scoped' },
        exec: async (cmd: string[]) => {
          probes.push([...cmd])
          return { stdout: 'gho_from_keyring\n', stderr: '', exitCode: 0 }
        },
      } as never),
    ).rejects.toThrow('origin-mode dispatch requires GITHUB_TOKEN or GH_TOKEN for the GitHub API')
    // An exported-but-empty placeholder is no credential either.
    await expect(
      abDispatch({
        ...common,
        originConfigTransport: transport,
        env: { AB_STORE: 'https://store.example.test', AB_TOKEN: 'scoped', GITHUB_TOKEN: '' },
        exec: async (cmd: string[]) => {
          probes.push([...cmd])
          return { stdout: 'gho_from_keyring\n', stderr: '', exitCode: 0 }
        },
      } as never),
    ).rejects.toThrow('origin-mode dispatch requires GITHUB_TOKEN or GH_TOKEN for the GitHub API')
    expect(probes).toEqual([])
  }, 10_000)

  test('origin mode accepts a bare provider-plugin specifier, skips it with a notice, and proceeds (AUT-517)', async () => {
    const files = new Map<string, string>([
      [
        'autobuild.toml',
        DISPATCH_CONFIG_TOML.replace(
          '[commands]',
          'plugins = ["@defrex/autobuild-vercel-sandbox"]\n[commands]',
        ),
      ],
    ])
    const transport = (async (_method: string, path: string) => {
      if (path.includes('/contents/autobuild.toml')) {
        const content = files.get('autobuild.toml')
        if (content === undefined) throw new Error('unreachable')
        return { status: 200, headers: {}, bytes: new TextEncoder().encode(content) }
      }
      throw new Error(`unexpected GitHub request: ${path}`)
    }) as never

    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    const stderrLines: string[] = []
    const dispatch = abDispatch({
      targetRepo: '/this/checkout/does/not/exist',
      repository: 'git@github.com:acme/checkoutless.git',
      originConfigTransport: transport,
      env: {
        AB_STORE: 'https://store.example.test',
        AB_TOKEN: 'scoped',
        GITHUB_TOKEN: 'forge-secret',
      },
      exec: (async () => {
        throw new Error('host exec must not run in origin mode')
      }) as Exec,
      stdout: () => {},
      stderr: (line) => stderrLines.push(line),
      once: true,
      wire: (_config, _opts, state) => {
        // The tick proceeds past plugin loading with the configured plugin
        // skipped: the builtin keeps serving vercel-sandbox.
        expect(state.repo).toBe('https://github.com/acme/checkoutless')
        return {
          store,
          tickets: new FakeTicketSource([]),
          forge: new FakeForge(),
          workspaces: new FakeWorkspaceProvider({ root: '/ws', mode: 'logical' }),
          buildExecution: {
            start: () => {
              throw new Error('no builds in origin mode')
            },
          },
          runtimes: {
            claude: {
              runner: new ScriptedAgentRunner({ script: () => defaultTurnResult() }),
              servesModels: [],
            },
          },
          storeRef: 'https://store.example.test',
          ids: sequentialIds(),
          uuids: randomUuids(),
          clock,
          plugins: {
            forges: new Map(),
            workspaceProviders: new Map(),
            runtimes: new Map(),
            ticketSources: new Map(),
            agentRuntimes: new Map(),
            adapters: new Map(),
            registration: [],
            register: () => undefined,
          } as unknown as PluginRegistry,
        }
      },
    })
    await dispatch
    expect(
      stderrLines.some(
        (line) =>
          line.includes('autobuild-vercel-sandbox') && line.includes('the builtin keeps serving'),
      ),
    ).toBe(true)
  }, 10_000)

  test('origin mode resolves plugins from the scratch root, never the targetRepo token (AUT-604)', async () => {
    // Negative pin for the defined origin-mode candidate-root semantics:
    // with the exact hosted-dispatcher token as `targetRepo` and an
    // unresolvable bare specifier, the rejection names the absolute
    // per-origin scratch root and the installation candidate — and never
    // contains the token. The token is a caller-facing identity label that
    // `resolveOriginModeState` replaces before plugin loading; if this ever
    // fails because the message names '<hosted-dispatcher>', the
    // normalization guarantee has regressed.
    const files = new Map<string, string>([
      [
        'autobuild.toml',
        DISPATCH_CONFIG_TOML.replace(
          '[commands]',
          'plugins = ["missing-origin-probe-package"]\n[commands]',
        ),
      ],
    ])
    const transport = (async () => ({
      status: 200,
      headers: {},
      bytes: new TextEncoder().encode(files.get('autobuild.toml')),
    })) as never
    const error = await abDispatch({
      // The exact token hosted-dispatcher passes — not a resolvable path.
      targetRepo: '<hosted-dispatcher>',
      // Unique origin: the scratch path is a deterministic hash of the
      // normalized origin, so uniqueness avoids colliding with another
      // test's scratch root.
      repository: `git@github.com:acme/token-exclusion-${randomUUID()}.git`,
      originConfigTransport: transport,
      env: {
        AB_STORE: 'https://store.example.test',
        AB_TOKEN: 'scoped',
        GITHUB_TOKEN: 'forge-secret',
      },
      exec: spawnExec,
      stdout: () => {},
      stderr: () => {},
      once: true,
    } as never).catch((caught: unknown) => caught)
    expect(error).toBeInstanceOf(Error)
    const message = (error as Error).message
    // The repository candidate is the absolute per-origin scratch root.
    expect(message).toMatch(/could not be resolved from repository "\/.*autobuild\//)
    // The installation candidate is still offered (AUT-517).
    expect(message).toContain('or installation "')
    // The token never reaches resolution — the defined outcome, beyond
    // non-hanging (which AUT-597's loader-level pin owns).
    expect(message).not.toContain('<hosted-dispatcher>')
  }, 10_000)

  test('origin mode seeds plugin resolution with the per-origin scratch root (AUT-604)', async () => {
    // Positive pin: a bare specifier staged under the scratch root the way
    // `resolveOriginModeState` computes it (sha256 of the normalized origin,
    // 16 hex chars under tmpdir()/autobuild) resolves and registers —
    // origin mode *seeds* the disk walk with the scratch root rather than
    // merely failing a non-filesystem token.
    const origin = `git@github.com:acme/scratch-seeded-${randomUUID()}.git`
    trackOrigin(origin)
    const scratch = join(
      tmpdir(),
      'autobuild',
      createHash('sha256').update(normalizeGitRemoteUrl(origin)).digest('hex').slice(0, 16),
    )
    const pluginName = 'origin-scratch-pin-package'
    await mkdir(join(scratch, 'node_modules', pluginName), { recursive: true })
    await writeFile(
      join(scratch, 'node_modules', pluginName, 'package.json'),
      JSON.stringify({ name: pluginName, type: 'module', exports: './plugin.ts' }),
    )
    await writeFile(
      join(scratch, 'node_modules', pluginName, 'plugin.ts'),
      `export default { name: '${pluginName}', apiVersion: '^1.0.0', forges: { '${pluginName}': () => ({}) } }\n`,
    )
    const files = new Map<string, string>([
      [
        'autobuild.toml',
        DISPATCH_CONFIG_TOML.replace('[commands]', `plugins = ["${pluginName}"]\n[commands]`),
      ],
    ])
    const transport = (async () => ({
      status: 200,
      headers: {},
      bytes: new TextEncoder().encode(files.get('autobuild.toml')),
    })) as never
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    const registries: PluginRegistry[] = []
    try {
      const dispatch = abDispatch({
        targetRepo: '<hosted-dispatcher>',
        repository: origin,
        originConfigTransport: transport,
        env: {
          AB_STORE: 'https://store.example.test',
          AB_TOKEN: 'scoped',
          GITHUB_TOKEN: 'forge-secret',
        },
        exec: (async () => {
          throw new Error('host exec must not run in origin mode')
        }) as Exec,
        stdout: () => {},
        stderr: () => {},
        once: true,
        wire: (_config, _opts, _state, plugins) => {
          registries.push(plugins)
          return {
            store,
            tickets: new FakeTicketSource([]),
            forge: new FakeForge(),
            workspaces: new FakeWorkspaceProvider({ root: '/ws', mode: 'logical' }),
            buildExecution: {
              start: () => {
                throw new Error('no builds in origin mode')
              },
            },
            runtimes: {
              claude: {
                runner: new ScriptedAgentRunner({ script: () => defaultTurnResult() }),
                servesModels: [],
              },
            },
            storeRef: 'https://store.example.test',
            ids: sequentialIds(),
            uuids: randomUuids(),
            clock,
            plugins: {
              forges: new Map(),
              workspaceProviders: new Map(),
              runtimes: new Map(),
              ticketSources: new Map(),
              agentRuntimes: new Map(),
              adapters: new Map(),
              registration: [],
              register: () => undefined,
            } as unknown as PluginRegistry,
          }
        },
      })
      await dispatch
      // Startup proceeded past plugin loading, and the staged package
      // resolved from the scratch root into the loaded registry.
      expect(registries).toHaveLength(1)
      expect(registries[0]!.forges.get(pluginName)?.owner).toEqual({
        kind: 'plugin',
        name: pluginName,
      })
    } finally {
      await rm(scratch, { recursive: true, force: true })
    }
  }, 10_000)

  test('--once with an already-passed deadline skips the tick and the drain but still tears down', async () => {
    const clock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        once: true,
        plain: true,
        kernelRunId: 'hosted-dispatcher-expired',
        deadlineAt: clock().getTime() - 1000,
        wire: fx.wire,
      })
      const repoEvents = await fx.store.getRepoEvents(fx.origin)
      const types = repoEvents.map((event) => event.type)
      expect(types).toContain('dispatcher.run-started')
      const start = repoEvents.find((e) => e.type === 'dispatcher.run-started')!
      expect(repoEvents.find((e) => e.type === 'dispatcher.runtime-recorded')?.payload).toEqual({
        run: 'hosted-dispatcher-expired',
        startedSeq: start.seq,
        runtime: runtimeIdentity(),
      })
      expect(types).toContain('dispatcher.run-stopped')
      expect(types).not.toContain('dispatcher.tick-started')
      expect(types).not.toContain('dispatcher.tick-completed')
      const stopped = repoEvents.find((event) => event.type === 'dispatcher.run-stopped')
      expect(stopped).toMatchObject({ payload: { outcome: 'normal', exitCode: 0 } })
      // Teardown released the repository lease for the next invocation.
      expect((await fx.store.getRepo(fx.origin))?.lease).toBeUndefined()
    } finally {
      await fx.cleanup()
    }
  }, 10_000)

  test('a forge without remote branch existence records one durable startup warning', async () => {
    for (const capable of [true, false]) {
      const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML)
      try {
        const err: string[] = []
        await abDispatch({
          targetRepo: fx.checkout,
          env: {},
          exec: spawnExec,
          stdout: () => {},
          stderr: (line) => err.push(line),
          once: true,
          plain: true,
          wire: () => {
            const wiring = fx.wire()
            if (capable) return wiring
            const inner = wiring.forge
            wiring.forge = new Proxy(inner, {
              get: (target, key, receiver) =>
                key === 'remoteBranchExists' ? undefined : Reflect.get(target, key, receiver),
              has: (target, key) => key !== 'remoteBranchExists' && Reflect.has(target, key),
            })
            return wiring
          },
        })
        const marker = 'cross-store branch collision protection is unavailable'
        const events = await fx.store.getRepoEvents(fx.origin)
        const carrying = events.filter((event) => JSON.stringify(event.payload).includes(marker))
        const start = events.find((event) => event.type === 'dispatcher.run-started')
        if (capable) {
          expect(carrying).toEqual([])
          expect(err.join('\n')).not.toContain(marker)
        } else {
          expect(carrying.map((event) => event.type)).toEqual(['dispatcher.run-started'])
          expect(start?.type === 'dispatcher.run-started' && start.payload.roleWarnings).toEqual([
            expect.stringContaining(`forge fake: ${marker}`),
          ])
          expect(err.filter((line) => line.includes(marker))).toHaveLength(1)
        }
      } finally {
        await fx.cleanup()
      }
    }
  }, 20_000)

  test('each cold --once loads the bounded journal, including foreign durable facts', async () => {
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML)
    try {
      const once = () =>
        abDispatch({
          targetRepo: fx.checkout,
          env: {},
          exec: spawnExec,
          stdout: () => {},
          stderr: () => {},
          once: true,
          plain: true,
          wire: fx.wire,
        })
      let rows = 0
      // The Harvest runner is a launched child with its own journal reads when
      // a harvest is due; the dispatcher's view is what this test measures.
      const fromHarvestRunner = () => new Error().stack?.includes('harvest-runner') === true
      const read = fx.store.getRepoEvents.bind(fx.store)
      const readState = fx.store.getRepoStateEvents.bind(fx.store)
      fx.store.getRepoEvents = async (...args) => {
        const events = await read(...args)
        if (!fromHarvestRunner()) rows += events.length
        return events
      }
      fx.store.getRepoStateEvents = async (...args) => {
        const events = await readState(...args)
        if (!fromHarvestRunner()) rows += events.length
        return events
      }
      await once()
      rows = 0
      await once()
      expect(rows).toBe(0)
      await fx.store.appendRepo(fx.origin, {
        actor: humanActor('op'),
        type: 'dispatcher.intake-set',
        payload: { enabled: true },
      })
      await fx.store.appendRepo(fx.origin, {
        actor: humanActor('op'),
        type: 'dispatcher.intake-set',
        payload: { enabled: false },
      })
      rows = 0
      await once()
      expect(rows).toBe(0)
    } finally {
      await fx.cleanup()
    }
  }, 20_000)

  test('--once deadline reached mid-drain stops awaiting a slow local-parent execution, which teardown stops', async () => {
    const clock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    const slug = 'deadline-drain'
    await seedDrainBuild(fx, slug)

    const completion = deferred()
    let stopCalls = 0
    const execution: BuildExecution = {
      async start(input) {
        return {
          supervision: 'local-parent',
          identity: { provider: 'fake', workspaceRef: input.workspaceRef },
          // Resolves only via stop(): if the drain still awaited it past the
          // deadline, this invocation would never return and the test would
          // time out — the deadline is what lets teardown cut it short.
          completion: completion.promise.then(() => ({ exitCode: 0 })),
          async stop() {
            stopCalls += 1
            completion.resolve()
            return { outcome: 'confirmed' }
          },
          async detach() {},
        }
      },
    }
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        once: true,
        plain: true,
        deadlineAt: clock().getTime() + 150,
        wire: () => ({ ...fx.wire(), buildExecution: execution }),
      })
      expect(stopCalls).toBe(1)
      const events = await fx.store.getEvents(slug)
      const ended = events.filter((event) => event.type === 'execution.ended')
      expect(ended).toHaveLength(1)
      expect(ended[0]).toMatchObject({ payload: { outcome: 'stopped' } })
      // The stopped execution's lease was released for the next invocation.
      expect((await fx.store.getBuild(slug))?.lease).toBeUndefined()
    } finally {
      completion.resolve()
      await fx.cleanup()
    }
  }, 10_000)

  /** Pump the event loop with macrotask turns (no timers, no real-time waits)
   * until the predicate holds — lets the drain reach its expiry race before
   * the fake scheduler's handle is fired or the build set is released. */
  async function pumpUntil(predicate: () => boolean, what: string): Promise<void> {
    for (let i = 0; i < 10_000; i++) {
      if (predicate()) return
      await new Promise<void>((resolve) => setTimeout(resolve, 1))
    }
    throw new Error(`timed out pumping the event loop waiting for ${what}`)
  }

  /** Fake scheduler over the `timers` seam: handles are recorded, never fire
   * on their own, and can be fired manually — both drain-race outcomes are
   * then deterministic, with `manualClock` supplying `remainingMs`. */
  class ManualTimers {
    readonly pending = new Map<unknown, () => void>()
    readonly delays = new Map<unknown, number>()
    setTimeoutCalls = 0
    setTimeout(handler: () => void, ms: number): unknown {
      this.setTimeoutCalls += 1
      const handle = { id: this.setTimeoutCalls }
      this.pending.set(handle, handler)
      this.delays.set(handle, ms)
      return handle
    }

    clearTimeout(handle: unknown): void {
      this.pending.delete(handle)
      this.delays.delete(handle)
    }

    /** Fire every pending timer armed with exactly this delay. */
    fire(ms: number): void {
      for (const [handle, handler] of [...this.pending]) {
        if (this.delays.get(handle) !== ms) continue
        this.clearTimeout(handle)
        handler()
      }
    }

    fireAll(): void {
      for (const [handle, handler] of [...this.pending]) {
        this.pending.delete(handle)
        handler()
      }
    }
  }

  /** Seed the mid-drain fixture build: created → provisioned → spec imported
   * → plan started, enough log for startup resume to attach a runner. */
  async function seedDrainBuild(
    fx: Fixture,
    slug: string,
    provider = 'git-worktree',
  ): Promise<void> {
    const branch = `ab/${slug}`
    await fx.store.createBuild({ slug, repo: fx.origin, branch })
    await fx.store.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        ticket: { source: 'fake', id: `T-${slug}`, title: slug },
        repo: fx.origin,
        baseBranch: 'main',
      },
    })
    await fx.store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.provisioned',
      payload: {
        provider,
        ref: 'ws-g0',
        path: '/deadline/workspace',
        branch,
        base: { source: 'remote', sha: 'a'.repeat(40) },
      },
    })
    await fx.store.appendWithArtifacts(
      slug,
      [{ kind: 'spec', content: '# Spec' }],
      (deposited) => ({
        actor: DISPATCHER,
        type: 'spec.imported',
        payload: {
          artifact: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
          ticket: { source: 'fake', id: `T-${slug}`, title: slug },
        },
      }),
    )
    await fx.store.append(slug, {
      actor: KERNEL,
      type: 'plan.started',
      payload: { round: 1 },
    })
  }

  test('a launch the budget defers is counted, named and persisted, never idle', async () => {
    const clock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    await seedDrainBuild(fx, 'deferred-launch')
    const execution: BuildExecution = {
      async start() {
        throw new WorkspaceRecoveryDeferred('resume', { remainingMs: 50_000, requiredMs: 105_000 })
      },
    }
    const out: string[] = []
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        once: true,
        plain: true,
        deadlineAt: clock().getTime() + 60_000,
        wire: () => ({ ...fx.wire(), buildExecution: execution }),
      })
      expect(out).toContainEqual(
        expect.stringMatching(
          /^build deferred-launch: resume deferred by the invocation budget; the next invocation runs it first — /,
        ),
      )
      const tick = out.find((line) => line.startsWith('tick: '))
      expect(tick).toContain('recoveryDeferred=1')
      expect(tick).not.toContain('deferredDiagnostics')
      expect(out).not.toContain('tick: idle')
      expect([...out, ...fx.err].some((line) => line.startsWith('tick failed:'))).toBe(false)
      // Nothing is charged, and the tick finished with the counter persisted.
      const types = (await fx.store.getEvents('deferred-launch')).map((event) => event.type)
      expect(types).not.toContain('infrastructure.failed')
      const repoEvents = await fx.store.getRepoEvents(fx.origin)
      const completed = repoEvents.findLast((event) => event.type === 'dispatcher.tick-completed')
      expect(completed?.payload).toMatchObject({ counters: { recoveryDeferred: 1 } })
      expect(
        (
          repoEvents.findLast((event) => event.type === 'dispatcher.pass-state')?.payload as
            | { placePending?: { continuations?: unknown } }
            | undefined
        )?.placePending?.continuations,
      ).toEqual([{ slug: 'deferred-launch', step: 'resume' }])
    } finally {
      await fx.cleanup()
    }
  }, 10_000)

  test('drain race, build set wins: the expiry timer is cleared, no handle outlives the invocation', async () => {
    const clock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    const timers = new ManualTimers()
    await seedDrainBuild(fx, 'drain-winner')

    const release = deferred()
    const execution: BuildExecution = {
      async start(input) {
        return {
          supervision: 'local-parent',
          identity: { provider: 'fake', workspaceRef: input.workspaceRef },
          completion: release.promise.then(() => ({ exitCode: 0 })),
          async stop() {
            return { outcome: 'confirmed' }
          },
          async detach() {},
        }
      },
    }
    try {
      const dispatch = abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        once: true,
        plain: true,
        deadlineAt: clock().getTime() + 60_000,
        timers,
        wire: () => ({ ...fx.wire(), buildExecution: execution }),
      })
      // The drain is racing the in-flight build set against the expiry timer.
      await pumpUntil(() => timers.pending.size === 1, 'the expiry timer')
      expect(timers.setTimeoutCalls).toBe(1)
      // The build set wins the race — well before the (never self-firing)
      // expiry deadline.
      release.resolve()
      await dispatch

      // obs_e7fb42f0: the winning branch must clear the expiry handle, so the
      // scheduler holds zero pending timers once the invocation resolves.
      expect(timers.pending.size).toBe(0)
      // The build reached its natural durable boundary (no teardown stop).
      const events = await fx.store.getEvents('drain-winner')
      expect(events.filter((event) => event.type === 'execution.ended')).toHaveLength(1)
      expect((await fx.store.getBuild('drain-winner'))?.lease).toBeUndefined()
    } finally {
      release.resolve()
      await fx.cleanup()
    }
  }, 10_000)

  // ── Bounded invocation budget (hosted cron) ─────────────────────────────────
  // The budget is armed on the fixture's manual clock with manual timers: the
  // work deadline is the 210 s timer, cleanup 230 s, the hard end 240 s.
  const WORK_MS = 210_000
  const CLEANUP_MS = 230_000

  function boundedOnce(fx: Fixture, clock: Clock, timers: ManualTimers) {
    const start = clock().getTime()
    const budget = createInvocationBudget({
      workDeadlineAt: start + WORK_MS,
      hardDeadlineAt: start + 240_000,
      now: () => clock().getTime(),
      timers,
    })
    const out: string[] = []
    const opts = {
      targetRepo: fx.checkout,
      env: {},
      exec: spawnExec,
      stdout: (line: string) => out.push(line),
      stderr: () => {},
      once: true,
      plain: true,
      kernelRunId: 'hosted-dispatcher-budget',
      invocationBudget: budget,
      timers,
    } satisfies Partial<DispatchOpts>
    return { budget, out, opts }
  }

  /** What a budgeted fetch does on the wire: reject when the ambient phase
   * signal aborts. */
  function stallUntilPhaseEnds<T>(): Promise<T> {
    const signal = invocationSignal()
    return new Promise<T>((_, reject) =>
      signal?.addEventListener('abort', () => reject(signal.reason), { once: true }),
    )
  }

  async function expectCleanBudgetStop(fx: Fixture): Promise<void> {
    const events = await fx.store.getRepoEvents(fx.origin)
    expect(events.find((event) => event.type === 'dispatcher.run-stopped')?.payload).toMatchObject({
      outcome: 'normal',
      exitCode: 0,
    })
    expect(events.some((event) => event.type === 'dispatcher.tick-failed')).toBe(false)
    expect((await fx.store.getRepo(fx.origin))?.lease).toBeUndefined()
  }

  for (const cooperative of [true, false])
    test(`a bounded --once whose tick read stalls (${cooperative ? 'cancelled by the signal' : 'ignoring the signal'}) still releases its lease and stops normally`, async () => {
      const clock = manualClock()
      const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
      const timers = new ManualTimers()
      const { budget, out, opts } = boundedOnce(fx, clock, timers)
      let leased = false
      let stalled = false
      const claim = fx.store.claimRepoLease.bind(fx.store)
      fx.store.claimRepoLease = async (...args) => {
        leased = true
        return claim(...args)
      }
      const digests = fx.store.getRepoBuildDigests.bind(fx.store)
      fx.store.getRepoBuildDigests = (...args) => {
        if (!leased || stalled) return digests(...args)
        stalled = true
        return cooperative ? stallUntilPhaseEnds() : new Promise(() => {})
      }
      try {
        const dispatch = abDispatch({ ...opts, wire: fx.wire })
        await pumpUntil(() => stalled, 'the stalled tick read')
        timers.fire(WORK_MS)
        await dispatch
        await expectCleanBudgetStop(fx)
        expect(out.join('\n')).toContain('invocation work deadline reached')
        budget.dispose()
        expect(timers.pending.size).toBe(0)
      } finally {
        await fx.cleanup()
      }
    }, 10_000)

  test('a pass the work deadline cuts short names the stage in flight and records its stages', async () => {
    const clock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    const timers = new ManualTimers()
    const { budget, out, opts } = boundedOnce(fx, clock, timers)
    await seedDrainBuild(fx, 'slow-resume')
    // An earlier runner's unexpired lease: not a continuation, so startup
    // resume is the first stage to attempt it (#1491).
    expect(await fx.store.claimLease('slow-resume', 'earlier-runner', 600_000)).toBe(true)
    // Startup resume's target read for the build stalls until the deadline.
    let stalled = false
    const remote = fx.forge.remoteBranchSha.bind(fx.forge)
    fx.forge.remoteBranchSha = (branch) => {
      if (stalled) return remote(branch)
      stalled = true
      return stallUntilPhaseEnds()
    }
    try {
      const dispatch = abDispatch({ ...opts, wire: fx.wire })
      await pumpUntil(() => stalled, 'the stalled resume')
      timers.fire(WORK_MS)
      await dispatch
      const lines = out.join('\n')
      expect(lines).toContain('tick: work deadline reached during admission (started 1, finished 0')
      expect(out.filter((line) => line.startsWith('stages: '))).toHaveLength(1)
      // The janitor's per-operation breakdown follows it, once (#1481).
      const janitorLines = out.filter((line) => line.startsWith('janitor: '))
      expect(janitorLines).toHaveLength(1)
      expect(out.indexOf(janitorLines[0]!)).toBe(
        out.findIndex((line) => line.startsWith('stages: ')) + 1,
      )
      expect(lines).not.toContain('tick: idle')
      const finished = (await fx.store.getRepo(fx.origin))?.tick?.finished
      expect(finished?.outcome === 'completed' && finished.counters.places?.at(-1)).toMatchObject({
        place: 'admission',
        stopped: 'deadline',
      })
      // Teardown records where the abandoned loop reached: the next
      // invocation retains the visit the deadline cut short.
      const positions = (await fx.store.getRepoEvents(fx.origin)).findLast(
        (event) => event.type === 'dispatcher.pass-state',
      )
      expect(positions?.payload).toMatchObject({
        pending: ['slow-resume'],
      })
      expect((positions?.payload as { cursors?: unknown } | undefined)?.cursors).toBeUndefined()
      await expectCleanBudgetStop(fx)
      budget.dispose()
    } finally {
      await fx.cleanup()
    }
  }, 10_000)

  test('a stalled pass-summary write never postpones unrelated execution cleanup', async () => {
    const clock = manualClock()
    const fx = await makeFixture(
      [],
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('capacity = 1', 'capacity = 2'),
      clock,
    )
    const timers = new ManualTimers()
    const { budget, opts } = boundedOnce(fx, clock, timers)
    await seedDrainBuild(fx, 'resume-a')
    await seedDrainBuild(fx, 'resume-b')
    // Both owe their next run (#1491): the first continuation launches a live
    // execution; the second stalls past the work deadline, and teardown's
    // write carrying it stalls until cleanup ends.
    let started = false
    let stalled = false
    let carryStalled = false
    let stops = 0
    const completion = deferred()
    const remote = fx.forge.remoteBranchSha.bind(fx.forge)
    fx.forge.remoteBranchSha = (branch) => {
      if (!started) return remote(branch)
      stalled = true
      return stallUntilPhaseEnds()
    }
    const appendRepo = fx.store.appendRepo.bind(fx.store)
    fx.store.appendRepo = (repo, write) => {
      if (write.type !== 'dispatcher.pass-state') return appendRepo(repo, write)
      carryStalled = true
      return stallUntilPhaseEnds()
    }
    const execution: BuildExecution = {
      async start(input) {
        started = true
        return {
          supervision: 'local-parent',
          identity: { provider: 'fake', workspaceRef: input.workspaceRef },
          completion: completion.promise.then(() => ({ exitCode: 0 })),
          async stop() {
            stops++
            completion.resolve()
            return { outcome: 'confirmed' }
          },
          async detach() {},
        }
      },
    }
    try {
      const dispatch = abDispatch({
        ...opts,
        wire: () => ({ ...fx.wire(), buildExecution: execution }),
      })
      await pumpUntil(() => stalled, 'the stalled second continuation')
      timers.fire(WORK_MS)
      await pumpUntil(() => carryStalled, 'the stalled carry write')
      await pumpUntil(() => stops > 0, 'execution cleanup while cleanup time remains')
      timers.fire(CLEANUP_MS)
      await dispatch
      expect(stops).toBe(1)
      budget.dispose()
    } finally {
      completion.resolve()
      await fx.cleanup()
    }
  }, 10_000)

  test('a deferral noted after the work deadline records its hint under the cleanup signal', async () => {
    const clock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    const timers = new ManualTimers()
    const { budget, opts } = boundedOnce(fx, clock, timers)
    await seedDrainBuild(fx, 'late-deferral')
    const execution: BuildExecution = {
      async start() {
        // The recovery's cleanup runs into the work deadline first.
        timers.fire(WORK_MS)
        throw new WorkspaceRecoveryDeferred('resume', { remainingMs: 0 })
      },
    }
    const hintSignals: (AbortSignal | undefined)[] = []
    const appendRepo = fx.store.appendRepo.bind(fx.store)
    fx.store.appendRepo = async (repo, write) => {
      if (write.type === 'dispatcher.pass-state') hintSignals.push(invocationSignal())
      return appendRepo(repo, write)
    }
    try {
      await abDispatch({ ...opts, wire: () => ({ ...fx.wire(), buildExecution: execution }) })
      expect(hintSignals).toEqual([budget.cleanup])
      const hint = (await fx.store.getRepoEvents(fx.origin)).findLast(
        (event) => event.type === 'dispatcher.pass-state',
      )
      expect(
        (hint?.payload as { placePending?: { continuations?: unknown } } | undefined)?.placePending
          ?.continuations,
      ).toEqual([{ slug: 'late-deferral', step: 'resume' }])
      budget.dispose()
    } finally {
      await fx.cleanup()
    }
  }, 10_000)

  /** #1415: a launch the work deadline cuts after its execution-lease claim
   * is settled in bounded teardown under the cleanup signal, before the
   * repository lease is released, and carried as a `launch` entry. */
  async function expectCutLaunchCarried(
    fx: Fixture,
    slug: string,
    budget: InvocationBudget,
    out: string[],
    order: string[],
    hintSignals: (AbortSignal | undefined)[],
  ): Promise<void> {
    expect((await fx.store.getBuild(slug))?.lease).toBeUndefined()
    const repoEvents = await fx.store.getRepoEvents(fx.origin)
    expect(
      (
        repoEvents.findLast((event) => event.type === 'dispatcher.pass-state')?.payload as
          | { placePending?: { continuations?: unknown } }
          | undefined
      )?.placePending?.continuations,
    ).toEqual([{ slug, step: 'launch' }])
    expect(hintSignals).toEqual([budget.cleanup])
    expect(
      out.filter((line) =>
        line.startsWith(`build ${slug}: launch deferred by the invocation budget`),
      ),
    ).toHaveLength(1)
    // The closed tick of the cut pass counts the carried launch.
    const finished = (await fx.store.getRepo(fx.origin))?.tick?.finished
    expect(finished?.outcome === 'completed' && finished.counters.recoveryDeferred).toBe(1)
    const types = (await fx.store.getEvents(slug)).map((event) => event.type)
    expect(types).not.toContain('infrastructure.failed')
    expect(
      repoEvents.some(
        (event) =>
          event.type === 'dispatcher.runner-settled' &&
          (event.payload as { outcome: string }).outcome === 'launch-failed',
      ),
    ).toBe(false)
    // Teardown settled the cut before the repository lease was released.
    expect(order.indexOf(`release:${slug}`)).toBeGreaterThanOrEqual(0)
    expect(order.indexOf(`release:${slug}`)).toBeLessThan(order.indexOf('repo-release'))
    expect(order.indexOf('hint')).toBeLessThan(order.indexOf('repo-release'))
  }

  function recordTeardownOrder(fx: Fixture) {
    const order: string[] = []
    const hintSignals: (AbortSignal | undefined)[] = []
    const appendRepo = fx.store.appendRepo.bind(fx.store)
    fx.store.appendRepo = async (repo, write) => {
      if (write.type === 'dispatcher.pass-state') {
        hintSignals.push(invocationSignal())
        order.push('hint')
      }
      return appendRepo(repo, write)
    }
    const releaseLease = fx.store.releaseLease.bind(fx.store)
    fx.store.releaseLease = async (slug, holder) => {
      order.push(`release:${slug}`)
      return releaseLease(slug, holder)
    }
    const releaseRepoLease = fx.store.releaseRepoLease.bind(fx.store)
    fx.store.releaseRepoLease = async (...args) => {
      order.push('repo-release')
      return releaseRepoLease(...args)
    }
    return { order, hintSignals }
  }

  test('a launch the work deadline cuts before its provider start releases its lease in teardown', async () => {
    const clock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    const timers = new ManualTimers()
    const { budget, out, opts } = boundedOnce(fx, clock, timers)
    await seedDrainBuild(fx, 'cut-early')
    const claimLease = fx.store.claimLease.bind(fx.store)
    fx.store.claimLease = async (slug, holder, ttl) => {
      const claimed = await claimLease(slug, holder, ttl)
      if (claimed && slug === 'cut-early') timers.fire(WORK_MS)
      return claimed
    }
    const { order, hintSignals } = recordTeardownOrder(fx)
    let starts = 0
    const execution: BuildExecution = {
      async start() {
        starts++
        throw new Error('unreachable: no launch starts after the work deadline')
      },
    }
    try {
      await abDispatch({ ...opts, wire: () => ({ ...fx.wire(), buildExecution: execution }) })
      expect(starts).toBe(0)
      await expectCutLaunchCarried(fx, 'cut-early', budget, out, order, hintSignals)
      budget.dispose()
    } finally {
      await fx.cleanup()
    }
  }, 10_000)

  test('a lease claim whose acknowledgement the work deadline cancels is released in teardown and carried', async () => {
    const clock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    const timers = new ManualTimers()
    const { budget, out, opts } = boundedOnce(fx, clock, timers)
    await seedDrainBuild(fx, 'cut-claim')
    // The claim commits; the deadline cancels its response.
    const claimLease = fx.store.claimLease.bind(fx.store)
    fx.store.claimLease = async (slug, holder, ttl) => {
      const claimed = await claimLease(slug, holder, ttl)
      if (claimed && slug === 'cut-claim') {
        timers.fire(WORK_MS)
        throw new Error('work deadline cancelled the claim acknowledgement')
      }
      return claimed
    }
    const { order, hintSignals } = recordTeardownOrder(fx)
    let starts = 0
    const execution: BuildExecution = {
      async start() {
        starts++
        throw new Error('unreachable: no launch starts after the work deadline')
      },
    }
    try {
      await abDispatch({ ...opts, wire: () => ({ ...fx.wire(), buildExecution: execution }) })
      expect(starts).toBe(0)
      await expectCutLaunchCarried(fx, 'cut-claim', budget, out, order, hintSignals)
      budget.dispose()
    } finally {
      await fx.cleanup()
    }
  }, 10_000)

  test('a launch the work deadline cuts after its provider start is fenced, then released, in teardown', async () => {
    const clock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    const timers = new ManualTimers()
    const { budget, out, opts } = boundedOnce(fx, clock, timers)
    await seedDrainBuild(fx, 'cut-late', 'remote-test')
    // Its last execution ended: the build relaunches in its sandbox.
    for (const event of [
      {
        type: 'execution.started',
        payload: { provider: 'remote-test', workspaceRef: 'ws-g0', instance: 'cut-late-1' },
      },
      {
        type: 'execution.ended',
        payload: {
          instance: 'cut-late-1',
          workspaceRef: 'ws-g0',
          outcome: 'completed',
          exitCode: 0,
        },
      },
    ])
      await fx.store.append('cut-late', { actor: DISPATCHER, ...event } as never)
    const { order, hintSignals } = recordTeardownOrder(fx)
    const fenceSignals: (AbortSignal | undefined)[] = []
    const remote = blockingRemote()
    const provider: WorkspaceProvider = {
      ...remote.provider,
      recovery: {
        ...remote.provider.recovery!,
        fence: async () => {
          fenceSignals.push(invocationSignal())
          order.push('fence')
          return { outcome: 'confirmed' }
        },
      },
    }
    const execution: BuildExecution = {
      async start() {
        // The start is in flight when the work deadline cancels it.
        timers.fire(WORK_MS)
        throw invocationSignal()?.reason ?? new Error('no ambient signal')
      },
    }
    try {
      await abDispatch({
        ...opts,
        wire: () => ({ ...fx.wire(), workspaces: provider, buildExecution: execution }),
      })
      expect(fenceSignals).toEqual([budget.cleanup])
      expect(order.indexOf('fence')).toBeLessThan(order.indexOf('release:cut-late'))
      await expectCutLaunchCarried(fx, 'cut-late', budget, out, order, hintSignals)
      budget.dispose()
    } finally {
      await fx.cleanup()
    }
  }, 10_000)

  test('a launch the work deadline cuts before execution.started commits is detached, fenced and carried', async () => {
    const clock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    const timers = new ManualTimers()
    const { budget, out, opts } = boundedOnce(fx, clock, timers)
    await seedDrainBuild(fx, 'cut-handle', 'remote-test')
    for (const event of [
      {
        type: 'execution.started',
        payload: { provider: 'remote-test', workspaceRef: 'ws-g0', instance: 'cut-handle-1' },
      },
      {
        type: 'execution.ended',
        payload: {
          instance: 'cut-handle-1',
          workspaceRef: 'ws-g0',
          outcome: 'completed',
          exitCode: 0,
        },
      },
    ])
      await fx.store.append('cut-handle', { actor: DISPATCHER, ...event } as never)
    const { order, hintSignals } = recordTeardownOrder(fx)
    const remote = blockingRemote()
    const provider: WorkspaceProvider = {
      ...remote.provider,
      recovery: {
        ...remote.provider.recovery!,
        fence: async () => {
          order.push('fence')
          return { outcome: 'confirmed' }
        },
      },
    }
    // The provider returned its handle; the deadline cancels the durable
    // start record.
    const append = fx.store.append.bind(fx.store)
    fx.store.append = async (slug, write) => {
      if (write.type === 'execution.started' && slug === 'cut-handle') {
        timers.fire(WORK_MS)
        throw new Error('work deadline cancelled execution.started')
      }
      return append(slug, write)
    }
    const handleCalls: string[] = []
    const execution: BuildExecution = {
      async start() {
        return {
          supervision: 'environment',
          identity: { provider: 'remote-test', workspaceRef: 'ws-g0' },
          completion: new Promise(() => {}),
          detach: async () => {
            handleCalls.push('detach')
          },
          stop: async () => {
            handleCalls.push('stop')
            return { outcome: 'confirmed' }
          },
        }
      },
    }
    try {
      await abDispatch({
        ...opts,
        wire: () => ({ ...fx.wire(), workspaces: provider, buildExecution: execution }),
      })
      // Detached (teardown may also detach it), never stopped: the fence stops the guest.
      expect(handleCalls).toContain('detach')
      expect(handleCalls).not.toContain('stop')
      expect(order.indexOf('fence')).toBeGreaterThanOrEqual(0)
      expect(order.indexOf('fence')).toBeLessThan(order.indexOf('release:cut-handle'))
      await expectCutLaunchCarried(fx, 'cut-handle', budget, out, order, hintSignals)
      budget.dispose()
    } finally {
      await fx.cleanup()
    }
  }, 10_000)

  test('a build launch whose credential delegation stalls is cancelled at the work deadline', async () => {
    const clock = manualClock()
    const fx = await makeFixture(
      readyTicket('stalled-delegation'),
      happyHandlers(),
      DISPATCH_CONFIG_TOML,
      clock,
    )
    const timers = new ManualTimers()
    const { budget, opts } = boundedOnce(fx, clock, timers)
    const wire = stallingFetch()
    let starts = 0
    try {
      const dispatch = abDispatch({
        ...opts,
        wire: () => {
          const wiring = fx.wire()
          // A remote store: the launch delegates through the real helper and
          // the bounded host fetch `defaultWire` installs.
          wiring.storeRef = 'http://store.invalid'
          wiring.token = 'parent-token'
          wiring.budgetSeams = { fetchFn: budgetedFetch(wire.base), invocationSignal }
          wiring.buildExecution = {
            start: async () => {
              starts++
              throw new Error('unreachable: delegation never answered')
            },
          }
          return wiring
        },
      })
      await pumpUntil(() => wire.signals.length > 0, 'the stalled delegation request')
      timers.fire(WORK_MS)
      await dispatch
      expect(wire.signals[0]?.reason).toBeInstanceOf(InvocationDeadlineError)
      expect(starts).toBe(0)
      await expectCleanBudgetStop(fx)
      budget.dispose()
    } finally {
      await fx.cleanup()
    }
  }, 10_000)

  /** A remote provider whose provision blocks until the ambient phase signal
   * fires, except for the calls `instant` lets through. */
  function blockingRemote(instant = 0): { provider: WorkspaceProvider; calls: () => number } {
    let calls = 0
    const provider: WorkspaceProvider = {
      name: 'remote-test',
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        reap: async () => ({
          outcome: 'confirmed',
          snapshots: { outcome: 'confirmed', deleted: 0 },
        }),
      },
      provision: async (provisionOpts) => {
        calls += 1
        if (calls > instant) {
          // Provider calls take no signal: only the ambient phase signal (what
          // the budgeted fetch observes) cancels them.
          const abort = invocationSignal()
          await new Promise<never>((_, reject) =>
            abort?.addEventListener('abort', () => reject(new Error('provision aborted')), {
              once: true,
            }),
          )
        }
        return {
          provider: 'remote-test',
          ref: `sandbox-${calls}`,
          path: '/remote/workspace',
          branch: provisionOpts.branch,
          base: { source: 'existing', sha: 'a'.repeat(40) },
        }
      },
      release: async () => {},
    }
    return { provider, calls: () => calls }
  }

  async function expectAbandoned(fx: Fixture, slug: string): Promise<void> {
    const events = await fx.store.getEvents(slug)
    const failed = events.filter((event) => event.type === 'dispatch.failed')
    expect(failed.map((event) => event.payload)).toEqual([
      expect.objectContaining({ abandoned: 'teardown' }),
    ])
    expect(events.some((event) => event.type === 'infrastructure.failed')).toBe(false)
    expect((await fx.store.getBuild(slug))?.lease).toBeUndefined()
  }

  test('a stalled execution detach cannot skip provisioning abandonment', async () => {
    const clock = manualClock()
    const fx = await makeFixture(
      [
        readyTicket('T-detach', { title: 'Detach stalls' }),
        readyTicket('T-provision', { title: 'Provision blocks' }),
      ],
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('capacity = 1', 'capacity = 2'),
      clock,
    )
    const timers = new ManualTimers()
    const { opts } = boundedOnce(fx, clock, timers)
    // The first build provisions at once and launches an environment guest
    // whose detach never returns; the second build's provisioning blocks.
    const remote = blockingRemote(1)
    let started = false
    const execution: BuildExecution = {
      async start(input) {
        started = true
        return {
          supervision: 'environment',
          identity: {
            provider: 'remote-test',
            workspaceRef: input.workspaceRef,
            environmentId: 'sandbox-1',
            sessionId: 'session-1',
          },
          completion: new Promise(() => {}),
          async stop() {
            return { outcome: 'confirmed' }
          },
          detach: () => new Promise(() => {}),
        }
      },
    }
    try {
      const dispatch = abDispatch({
        ...opts,
        wire: () => ({ ...fx.wire(), workspaces: remote.provider, buildExecution: execution }),
      })
      await pumpUntil(() => started && remote.calls() === 2, 'the launch and the blocked provision')
      timers.fire(WORK_MS)
      // Execution teardown hangs in detach until the cleanup deadline.
      await pumpUntil(
        () => timers.delays.size > 0 && [...timers.delays.values()].includes(CLEANUP_MS),
        'cleanup',
      )
      timers.fire(CLEANUP_MS)
      await dispatch
      const blocked = (await fx.store.listBuilds()).find(
        (build) => build.ticket?.id === 'T-provision',
      )
      await expectAbandoned(fx, blocked!.slug)
      await expectCleanBudgetStop(fx)
    } finally {
      await fx.cleanup()
    }
  }, 10_000)

  test('one stalled abandonment write does not starve another continuation', async () => {
    const clock = manualClock()
    const fx = await makeFixture(
      [
        readyTicket('T-first', { title: 'First provision' }),
        readyTicket('T-second', { title: 'Second provision' }),
      ],
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('capacity = 1', 'capacity = 2'),
      clock,
    )
    const timers = new ManualTimers()
    const { opts } = boundedOnce(fx, clock, timers)
    const remote = blockingRemote()
    let stalledSlug: string | undefined
    const append = fx.store.append.bind(fx.store)
    fx.store.append = ((slug: string, event: Parameters<typeof append>[1]) => {
      const abandoned =
        event.type === 'dispatch.failed' &&
        (event.payload as { abandoned?: string }).abandoned === 'teardown'
      if (abandoned && stalledSlug === undefined) {
        // Never settles: an entry processed after it would never run.
        stalledSlug = slug
        return new Promise(() => {})
      }
      return append(slug, event)
    }) as typeof fx.store.append
    try {
      const dispatch = abDispatch({
        ...opts,
        wire: () => ({ ...fx.wire(), workspaces: remote.provider }),
      })
      await pumpUntil(() => remote.calls() === 2, 'both blocked provisions')
      timers.fire(WORK_MS)
      await pumpUntil(() => stalledSlug !== undefined, 'the stalled abandonment write')
      timers.fire(CLEANUP_MS)
      await dispatch
      const other = (await fx.store.listBuilds()).find((build) => build.slug !== stalledSlug)
      await expectAbandoned(fx, other!.slug)
      await expectCleanBudgetStop(fx)
    } finally {
      await fx.cleanup()
    }
  }, 10_000)

  for (const committed of [true, false])
    test(`a startup deposit the work deadline cuts off ${committed ? 'after it committed records a normal stop' : 'before it committed is reported as an exhausted budget'}`, async () => {
      const clock = manualClock()
      const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
      const timers = new ManualTimers()
      const { opts } = boundedOnce(fx, clock, timers)
      let pending = false
      const deposit = fx.store.appendRepoWithArtifacts.bind(fx.store)
      fx.store.appendRepoWithArtifacts = (async (...args: Parameters<typeof deposit>) => {
        // The server commits (or never receives) `run-started`; the response
        // never arrives before the work deadline.
        if (committed) await deposit(...args)
        pending = true
        return stallUntilPhaseEnds()
      }) as typeof deposit
      try {
        const dispatch = abDispatch({ ...opts, wire: fx.wire })
        const outcome = dispatch.then(
          () => undefined,
          (error: unknown) => error,
        )
        await pumpUntil(() => pending, 'the startup deposit')
        timers.fire(WORK_MS)
        const error = await outcome
        const types = (await fx.store.getRepoEvents(fx.origin)).map((event) => event.type)
        if (committed) {
          expect(error).toBeUndefined()
          expect(types).toContain('dispatcher.run-started')
          const stopped = (await fx.store.getRepoEvents(fx.origin)).find(
            (event) => event.type === 'dispatcher.run-stopped',
          )
          expect(stopped?.payload).toMatchObject({
            run: 'hosted-dispatcher-budget',
            outcome: 'normal',
            exitCode: 0,
          })
        } else {
          expect(error).toBeInstanceOf(InvocationBudgetExhaustedError)
          expect(types).not.toContain('dispatcher.run-started')
          expect(types).not.toContain('dispatcher.run-stopped')
        }
      } finally {
        await fx.cleanup()
      }
    }, 10_000)

  for (const peer of [false, true])
    test(`a lease claim whose response the work deadline cuts off ${peer ? 'leaves a peer lease untouched' : 'is still released'}`, async () => {
      const clock = manualClock()
      const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
      const timers = new ManualTimers()
      const { opts } = boundedOnce(fx, clock, timers)
      await fx.store.ensureRepo(fx.origin)
      if (peer) await fx.store.claimRepoLease(fx.origin, 'peer-dispatcher', 3_600_000)
      let claimed = false
      const claim = fx.store.claimRepoLease.bind(fx.store)
      fx.store.claimRepoLease = async (...args) => {
        // The server commits (or refuses) the claim; its response never arrives.
        await claim(...args)
        claimed = true
        return stallUntilPhaseEnds()
      }
      try {
        const dispatch = abDispatch({ ...opts, wire: fx.wire })
        await pumpUntil(() => claimed, 'the committed claim')
        timers.fire(WORK_MS)
        await dispatch
        const events = await fx.store.getRepoEvents(fx.origin)
        const types = events.map((event) => event.type)
        expect(types).not.toContain('dispatcher.tick-yielded')
        expect(types).not.toContain('dispatcher.tick-completed')
        expect(
          events.find((event) => event.type === 'dispatcher.run-stopped')?.payload,
        ).toMatchObject({ outcome: 'normal', exitCode: 0 })
        expect((await fx.store.getRepo(fx.origin))?.lease?.holder).toBe(
          peer ? 'peer-dispatcher' : undefined,
        )
      } finally {
        await fx.cleanup()
      }
    }, 10_000)

  test('origin mode accepts loopback http store origins and still rejects other http origins', async () => {
    const transportCalls: string[] = []
    const transport = (async (method: string, path: string) => {
      transportCalls.push(`${method} ${path}`)
      if (method === 'GET' && path.includes('/contents/autobuild.toml')) {
        return {
          status: 200,
          headers: {},
          bytes: new TextEncoder().encode(DISPATCH_CONFIG_TOML),
        }
      }
      throw new Error(`unexpected GitHub request: ${method} ${path}`)
    }) as never
    const common = {
      targetRepo: '/this/checkout/does/not/exist',
      repository: 'https://github.com/acme/checkoutless',
      originConfigTransport: transport,
      env: {
        AB_TOKEN: 'scoped',
        GITHUB_TOKEN: 'forge-secret',
      },
      exec: spawnExec,
      stdout: () => {},
      stderr: () => {},
      once: true,
      plain: true,
      wire: () => {
        throw new Error('loopback wire seam reached: origin-mode validation passed')
      },
    }
    // Loopback http origins pass store validation and reach the wiring seam.
    for (const store of ['http://127.0.0.1:8123', 'http://localhost:8123', 'http://[::1]:8123']) {
      await expect(
        abDispatch({ ...common, env: { ...common.env, AB_STORE: store } } as never),
      ).rejects.toThrow(/loopback wire seam reached/)
    }
    expect(transportCalls.length).toBeGreaterThan(0)

    // Every other non-https origin keeps the existing error, before any
    // config fetch or side effect.
    transportCalls.length = 0
    await expect(
      abDispatch({
        ...common,
        env: { ...common.env, AB_STORE: 'http://insecure.example.test' },
      } as never),
    ).rejects.toThrow(/origin-mode dispatch requires an HTTPS BuildStore/)
    expect(transportCalls).toEqual([])
  }, 10_000)

  test('loads, materializes, resolves, and runs a configured plugin runtime', async () => {
    const toml =
      'plugins = ["./runtime-plugin.ts"]\n' +
      DISPATCH_CONFIG_TOML.replace('runtime = "claude"', 'runtime = "custom-runtime"')
    const fx = await makeFixture(
      readyTicket('PLUG-1', { title: 'Use plugin runtime' }),
      happyHandlers(),
      toml,
    )
    const globals = globalThis as Record<string, unknown>
    globals.__abDispatchPluginRunner = fx.agents
    try {
      await writeFile(
        join(fx.checkout, 'runtime-plugin.ts'),
        `export default {
          name: 'dispatch-runtime-fixture',
          apiVersion: '^1.0.0',
          agentRuntimes: {
            'custom-runtime': (context: unknown) => {
              globalThis.__abDispatchPluginContext = context
              return {
                runner: globalThis.__abDispatchPluginRunner,
                servesModels: ['custom/'],
                defaultModel: 'custom/default',
                oneShot: {
                  complete: async (input: unknown) => {
                    globalThis.__abDispatchPluginOneShot = input
                    return { text: 'plugin-runtime-build' }
                  },
                },
              }
            },
          },
        }\n`,
      )

      await abDispatch({
        targetRepo: fx.checkout,
        env: { PLUGIN_TOKEN: 'secret' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })

      const context = globals.__abDispatchPluginContext as {
        config: Record<string, unknown>
        env: Record<string, string | undefined>
        repoRoot: string
      }
      expect(context.config).toEqual({})
      expect(context.env.PLUGIN_TOKEN).toBe('secret')
      expect(context.repoRoot).toBe(fx.checkout)
      const oneShot = globals.__abDispatchPluginOneShot as {
        model?: string
        cwd: string
      }
      expect(oneShot.model).toBe('custom/default')
      expect(oneShot.cwd).toBe(fx.checkout)

      const events = await fx.store.getEvents('plugin-runtime-build')
      const sessions = events.filter((event) => event.type === 'session.started')
      expect(sessions).toHaveLength(5)
      expect(sessions.every((event) => event.payload.runner === 'custom-runtime')).toBe(true)
      expect(sessions.every((event) => event.payload.model === 'custom/default')).toBe(true)
      expect(fx.agents.sessions.size).toBe(5)
      expect(fx.forge.opened).toHaveLength(1)
      expect(fx.cliErrors).toEqual([])
      expect(fx.err).toEqual([])
    } finally {
      delete globals.__abDispatchPluginRunner
      delete globals.__abDispatchPluginContext
      delete globals.__abDispatchPluginOneShot
      await fx.cleanup()
    }
  }, 30_000)

  test('production wiring selects a plugin-registered ticket source', async () => {
    const tmp = await mkdtemp(join(tmpdir(), 'ab-dispatch-plugin-source-'))
    const origin = join(tmp, 'repo')
    try {
      await initOrigin(
        origin,
        'plugins = ["./tickets-plugin.ts"]\n[roles.default]\nruntime = "claude"\n[tickets]\nsource = "journal"\nreadyState = "Ready"\n',
      )
      await writeFile(
        join(origin, 'tickets-plugin.ts'),
        `
          const source = {
            name: 'journal',
            listReady: async () => ({ tickets: [], diagnostics: ['plugin ticket source selected'] }),
            get: async () => null,
            claim: async () => false,
            comment: async () => {},
            transition: async () => {},
            create: async () => { throw new Error('unused') },
            update: async () => {},
            addBlocker: async () => {},
            removeBlocker: async () => {},
            dependencyStates: async () => [],
          }
          export default {
            name: 'journal-plugin',
            apiVersion: '^1.1.0',
            ticketSources: { journal: { factory: async () => source, requiredEnv: ['JOURNAL_TOKEN'] } },
          }
        `,
      )
      const errors: string[] = []
      await abDispatch({
        targetRepo: origin,
        env: { JOURNAL_TOKEN: 'secret' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => errors.push(line),
        once: true,
      })
      expect(errors).toContain('plugin ticket source selected')
    } finally {
      await rm(tmp, { recursive: true, force: true })
    }
  })

  test('production wiring selects a plugin forge factory before the first tick', async () => {
    const tmp = await mkdtemp(join(tmpdir(), 'ab-dispatch-forge-plugin-'))
    const marker = join(tmp, 'forge-selected.txt')
    try {
      await writeFile(
        join(tmp, 'forge-plugin.ts'),
        `import { writeFileSync } from 'node:fs'\n` +
          `export default { name: 'test-forge', apiVersion: '^1.0.0', forges: {\n` +
          `  custom: ({ env }) => {\n` +
          `    writeFileSync(env['FORGE_MARKER'], 'selected')\n` +
          `    return { name: 'custom', pushBranch: async () => {}, openPr: async () => ({ number: 1, url: 'https://example.test/pr/1', headSha: 'head' }), getPrState: async () => ({ state: 'open', mergeable: null }), setAutoMerge: async () => ({ kind: 'applied' }), squashMerge: async () => {}, commentOnPr: async () => {} }\n` +
          `  }\n` +
          `} }\n`,
      )
      await writeFile(
        join(tmp, 'autobuild.toml'),
        'forge = "custom"\nplugins = ["./forge-plugin.ts"]\n[roles.default]\nruntime = "claude"\n[tickets]\nsource = "file"\nreadyState = "ready"\n',
      )
      await abDispatch({
        targetRepo: tmp,
        env: { FORGE_MARKER: marker },
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        once: true,
      })
      expect(await Bun.file(marker).text()).toBe('selected')
    } finally {
      await rm(tmp, { recursive: true, force: true })
    }
  })

  test('uses --store over AB_STORE and normalizes either against the main repo', async () => {
    const fx = await makeFixture([], happyHandlers())
    const seen: string[] = []
    try {
      const run = (env: Record<string, string | undefined>, storeRef?: string) =>
        abDispatch({
          targetRepo: fx.checkout,
          env,
          exec: spawnExec,
          stdout: () => {},
          stderr: (line) => fx.err.push(line),
          once: true,
          ...(storeRef !== undefined ? { storeRef } : {}),
          wire: (_config, resolved) => {
            seen.push(resolved.storeRef!)
            return fx.wire()
          },
        })

      await run({ AB_STORE: 'environment-state' }, 'flag-state')
      await run({ AB_STORE: 'environment-state' })
      await run({})
      expect(seen).toEqual([
        join(fx.checkout, 'flag-state'),
        join(fx.checkout, 'environment-state'),
        join(fx.checkout, '.autobuild'),
      ])
      expect(fx.err).toEqual([])
    } finally {
      await fx.cleanup()
    }
  })

  test('a config naming an unregistered runtime fails loudly at startup, before any build (§9)', async () => {
    const tmp = await mkdtemp(join(tmpdir(), 'ab-dispatch-'))
    try {
      await writeFile(
        join(tmp, 'autobuild.toml'),
        '[tickets]\nsource = "file"\nreadyState = "ready"\n[roles.default]\nruntime = "ghost"\n',
      )
      const store = new MemoryBuildStore({ clock: systemClock })
      await expect(
        abDispatch({
          targetRepo: tmp,
          env: {},
          exec: spawnExec,
          stdout: () => {},
          stderr: () => {},
          once: true,
          wire: () => ({
            store,
            tickets: new FakeTicketSource([]),
            forge: new FakeForge(),
            workspaces: new GitWorktreeProvider({ root: join(tmp, 'worktrees') }),
            buildExecution: new InProcessBuildExecution(async () => {}),
            runtimes: {
              claude: {
                runner: new ScriptedAgentRunner({ script: () => defaultTurnResult() }),
                servesModels: ['claude-'],
              },
            },
            storeRef: join(tmp, 'store'),
            ids: sequentialIds(),
            uuids: randomUuids(),
            clock: systemClock,
          }),
        }),
      ).rejects.toThrow(/runtime "ghost", which is not registered/)
      await store.close()
    } finally {
      await rm(tmp, { recursive: true, force: true })
    }
  })
})

/** The regression guard for the invisible-dispatcher bug: every `abDispatch`
 * invocation — kernel child or plain `ab dispatch` — now carries one durable
 * journaling run id, synthesized `<host>-dispatch-<id>` when no kernelRunId is
 * supplied, and every journal write plus the repository lease share it. */
describe('dispatcher run identity without a kernelRunId', () => {
  test('a plain --once dispatch journals run boundaries, tick facts, and lease under one synthesized run id', async () => {
    const fx = await makeFixture([], happyHandlers())
    try {
      const leaseHolders: string[] = []
      const originalClaim = fx.store.claimRepoLease.bind(fx.store)
      fx.store.claimRepoLease = async (repo, holder, ttl) => {
        leaseHolders.push(holder)
        return originalClaim(repo, holder, ttl)
      }
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        once: true,
        plain: true,
        wire: fx.wire,
      })

      const repoEvents = await fx.store.getRepoEvents(fx.origin)
      const runEvents = repoEvents.filter(
        (event) =>
          event.type === 'dispatcher.run-started' ||
          event.type === 'dispatcher.runtime-recorded' ||
          event.type === 'dispatcher.tick-started' ||
          event.type === 'dispatcher.tick-completed' ||
          event.type === 'dispatcher.run-stopped',
      )
      expect(runEvents.map((event) => event.type)).toEqual([
        'dispatcher.run-started',
        'dispatcher.runtime-recorded',
        'dispatcher.tick-started',
        'dispatcher.tick-completed',
        'dispatcher.run-stopped',
      ])
      // One run id across every boundary and tick fact — the id abDispatch
      // mints exactly once per invocation.
      const runs = new Set(runEvents.map((event) => event.payload.run))
      expect(runs.size).toBe(1)
      const run = runEvents[0]!.payload.run
      expect(run.startsWith(`${hostname()}-dispatch-`)).toBe(true)

      const stopped = runEvents.find(
        (event): event is Extract<RepositoryEvent, { type: 'dispatcher.run-stopped' }> =>
          event.type === 'dispatcher.run-stopped',
      )
      expect(stopped).toMatchObject({ payload: { outcome: 'normal', exitCode: 0 } })

      // "Who holds this repository?" and "who is writing this journal?" are
      // the same string while the invocation owns the lease.
      expect(leaseHolders.length).toBeGreaterThan(0)
      expect(leaseHolders.every((holder) => holder === run)).toBe(true)
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('startup launch-flag writes carry the invocation run id and stay human-authored', async () => {
    const fx = await makeFixture([], happyHandlers())
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        once: true,
        plain: true,
        intake: false,
        defaultAutoMerge: true,
        wire: fx.wire,
      })

      const repoEvents = await fx.store.getRepoEvents(fx.origin)
      const started = repoEvents.find(
        (event): event is Extract<RepositoryEvent, { type: 'dispatcher.run-started' }> =>
          event.type === 'dispatcher.run-started',
      )
      const intake = repoEvents.find(
        (event): event is Extract<RepositoryEvent, { type: 'dispatcher.intake-set' }> =>
          event.type === 'dispatcher.intake-set',
      )
      const autoMerge = repoEvents.find(
        (event): event is Extract<RepositoryEvent, { type: 'dispatcher.auto-merge-default-set' }> =>
          event.type === 'dispatcher.auto-merge-default-set',
      )
      expect(started).toBeDefined()
      // The writing dispatcher is identifiable from the setting facts, while
      // the operator intent stays a human actor.
      expect(intake?.actor.kind).toBe('human')
      expect(autoMerge).toBeUndefined()
      expect(intake?.payload).toEqual({ enabled: false, run: started!.payload.run })
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('a failing tick without a kernelRunId journals dispatcher.tick-failed under the synthesized run', async () => {
    const fx = await makeFixture([], happyHandlers())
    const stop = new AbortController()
    try {
      fx.store.beginRepoTick = async () => {
        throw new Error('injected tick failure')
      }
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        signal: stop.signal,
        intervalMs: 1,
        sleep: async () => {
          stop.abort()
        },
        wire: fx.wire,
      })

      const repoEvents = await fx.store.getRepoEvents(fx.origin)
      const started = repoEvents.find(
        (event): event is Extract<RepositoryEvent, { type: 'dispatcher.run-started' }> =>
          event.type === 'dispatcher.run-started',
      )
      const failed = repoEvents.find(
        (event): event is Extract<RepositoryEvent, { type: 'dispatcher.tick-failed' }> =>
          event.type === 'dispatcher.tick-failed',
      )
      expect(started).toBeDefined()
      expect(failed).toMatchObject({
        actor: { kind: 'dispatcher' },
        payload: {
          run: started!.payload.run,
          error: expect.stringContaining('injected tick failure'),
        },
      })
      // The invocation still closes its run boundary cleanly.
      expect(
        repoEvents.some(
          (event) =>
            event.type === 'dispatcher.run-stopped' && event.payload.run === started!.payload.run,
        ),
      ).toBe(true)
    } finally {
      stop.abort()
      await fx.cleanup()
    }
  }, 30_000)
})

describe('abDispatch long-running view (AUT-647)', () => {
  test('repository controls written by another handle between ticks reach the next tick', async () => {
    const scanClock = manualClock()
    const fx = await makeFixture(
      readyTicket('T-first', { title: 'First' }),
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('capacity = 1', 'capacity = 3'),
      scanClock,
    )
    const stop = new AbortController()
    try {
      let sleeps = 0
      const claimsAtSleep: string[][] = []
      await abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'owner' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        signal: stop.signal,
        intervalMs: 1,
        sleep: async () => {
          scanClock.advance(60_000)
          sleeps += 1
          claimsAtSleep.push([...fx.tickets.claims])
          if (sleeps === 1) {
            // Another process turns intake off and files a ticket behind it.
            await fx.store.appendRepo(fx.origin, {
              actor: { kind: 'human', user: 'op' },
              type: 'dispatcher.intake-set',
              payload: { enabled: false },
            })
            fx.tickets.add(readyTicket('T-second', { title: 'Second' }))
          } else if (sleeps === 2) {
            // Intake back on, with the claim-time auto-merge default.
            await fx.store.appendRepo(fx.origin, {
              actor: { kind: 'human', user: 'op' },
              type: 'dispatcher.intake-set',
              payload: { enabled: true },
            })
            await fx.store.appendRepo(fx.origin, {
              actor: { kind: 'human', user: 'op' },
              type: 'dispatcher.auto-merge-default-set',
              payload: { enabled: true },
            })
          } else if (sleeps >= 3) {
            stop.abort()
          }
        },
        wire: fx.wire,
      })

      // Tick 1 (cold) claimed the first ticket; tick 2 saw intake OFF and left
      // the second alone; tick 3 saw intake ON and claimed it.
      expect(claimsAtSleep[0]).toEqual(['T-first'])
      expect(claimsAtSleep[1]).toEqual(['T-first'])
      expect(fx.tickets.claims).toEqual(['T-first', 'T-second'])
      const second = (await fx.store.listBuilds()).find(
        (record) => record.ticket?.id === 'T-second',
      )
      expect(second).toBeDefined()
      expect(
        (await fx.store.getEvents(second!.slug)).some(
          (event) => event.type === 'build.auto-merge-requested',
        ),
      ).toBe(false)
    } finally {
      stop.abort()
      await fx.cleanup()
    }
  }, 60_000)
})

describe('abDispatch local wake (SPEC §7.2)', () => {
  /** Runs a watch loop over an empty ticket source with a 10 s interval and
   * 1 s wake checks; `onSleep` sees each sleep request and the ticks so far. */
  async function watch(
    fx: Fixture,
    stop: AbortController,
    onSleep: (ms: number, ticks: number, call: number) => Promise<void>,
    wire: () => DispatchWiring = fx.wire,
  ) {
    let call = 0
    // Idle ticks publish no tick events, so count the tick boundary itself.
    let ticks = 0
    const begin = fx.store.beginRepoTick.bind(fx.store)
    fx.store.beginRepoTick = (...args) => {
      ticks++
      return begin(...args)
    }
    await abDispatch({
      targetRepo: fx.checkout,
      env: {},
      exec: spawnExec,
      stdout: () => {},
      stderr: () => {},
      signal: stop.signal,
      intervalMs: 10_000,
      wakeCheckMs: 1000,
      sleep: (ms) => onSleep(ms, ticks, ++call),
      wire,
    })
  }
  const intakeOn = (fx: Fixture) =>
    fx.store.appendRepo(fx.origin, {
      actor: { kind: 'human', user: 'op' },
      type: 'dispatcher.intake-set',
      payload: { enabled: true },
    })

  test('a wake ends the sleep at the next check; quiet writes and idle ticks do not', async () => {
    const fx = await makeFixture([], happyHandlers())
    const stop = new AbortController()
    try {
      const sleeps: [number, number][] = []
      await watch(fx, stop, async (ms, ticks, call) => {
        sleeps.push([ms, ticks])
        // Quiet writes during the first gap: the full interval elapses.
        if (ticks === 1)
          await fx.store.appendRepo(fx.origin, {
            actor: DISPATCHER,
            type: 'dispatcher.tick-failed',
            payload: { run: 'other', error: 'noise' },
          })
        // A wake during the second gap's second step ends it there.
        if (ticks === 2 && call === 12) await intakeOn(fx)
        if (ticks === 3) stop.abort()
      })
      expect(sleeps).toEqual([
        ...Array.from({ length: 10 }, (): [number, number] => [1000, 1]),
        [1000, 2],
        [1000, 2],
        [1000, 3],
      ])
    } finally {
      stop.abort()
      await fx.cleanup()
    }
  }, 30_000)

  test('a remote store keeps one plain sleep per gap and reads no wake head', async () => {
    const fx = await makeFixture([], happyHandlers())
    const stop = new AbortController()
    try {
      let heads = 0
      const read = fx.store.getRepoWakeHead.bind(fx.store)
      fx.store.getRepoWakeHead = (repo) => {
        heads++
        return read(repo)
      }
      const sleeps: number[] = []
      await watch(
        fx,
        stop,
        async (ms, ticks) => {
          sleeps.push(ms)
          await intakeOn(fx)
          if (ticks === 2) stop.abort()
        },
        () => ({ ...fx.wire(), storeRef: 'https://store.example.test' }),
      )
      expect(sleeps).toEqual([10_000, 10_000])
      // Only each pass's own janitor wake read (#1493); the gaps add none.
      expect(heads).toBe(2)
    } finally {
      stop.abort()
      await fx.cleanup()
    }
  }, 30_000)

  test('the gap after a failed tick stays one plain sleep', async () => {
    const fx = await makeFixture([], happyHandlers())
    const stop = new AbortController()
    try {
      fx.store.beginRepoTick = async () => {
        throw new Error('injected tick failure')
      }
      const sleeps: number[] = []
      await watch(fx, stop, async (ms) => {
        sleeps.push(ms)
        await intakeOn(fx)
        if (sleeps.length === 2) stop.abort()
      })
      expect(sleeps).toEqual([10_000, 10_000])
    } finally {
      stop.abort()
      await fx.cleanup()
    }
  }, 30_000)
})

describe('abDispatch --once', () => {
  test('dispatches a Ready ticket and runs the build in-process to PR-open', async () => {
    const fx = await makeFixture(readyTicket('T-1'), happyHandlers())
    const out: string[] = []
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })

      // Seam integrity: no `ab` invocation failed inside the scripted agents.
      expect(fx.cliErrors).toEqual([])

      // The ticket produced exactly one build, dispatched and claimed.
      const builds = await fx.store.listBuilds()
      expect(builds).toHaveLength(1)
      const slug = builds[0]!.slug
      // This injected runtime has no optional one-shot capability, so the CLI
      // still completes through the deterministic title fallback.
      expect(slug).toBe('add-rate-limiting')
      expect(builds[0]!.branch).toBe('ab/add-rate-limiting')
      expect(builds[0]!.ticket?.id).toBe('T-1')

      // launchRunner actually RAN the build in-process (drain-on-once): the
      // happy path walks all the way to finalize, whose `ab done` opens the PR.
      const events = (await fx.store.getEvents(slug)).map((e) => e.type)
      expect(events).toContain('spec.imported')
      expect(events).toContain('finalize.completed')
      expect(fx.forge.opened).toHaveLength(1)

      // The operator saw the build park.
      expect(out.some((line) => line.includes(`build ${slug} parked`))).toBe(true)
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('a registry-selected source serves dispatch, dependencies, build projection, and completion', async () => {
    const config = `
plugins = ["./journal-plugin.ts"]
baseBranch = "main"
capacity = 1
[commands]
test = "test -f ok.marker"
[verify]
steps = ["unit"]
[verify.unit]
kind = "check"
command = "test"
[roles.default]
runtime = "claude"
[tickets]
source = "journal"
readyState = "Ready"
readyLabels = ["autobuild"]
claimedState = "Doing"
createState = "Triage"
triageState = "Triage"
`
    const fx = await makeFixture([], happyHandlers(), config)
    const fakeModule = pathToFileURL(
      join(import.meta.dir, '..', 'ports', 'tickets', 'fake.ts'),
    ).href
    const pluginPath = join(fx.checkout, 'journal-plugin.ts')
    try {
      await writeFile(
        pluginPath,
        `
          import { FakeTicketSource } from ${JSON.stringify(fakeModule)}
          export const source = new FakeTicketSource([
            ${JSON.stringify({ ...readyTicket('B-1', { title: 'Resolved dependency', state: 'Done', labels: [] }), ref: { source: 'journal', id: 'B-1' } })},
            ${JSON.stringify({ ...readyTicket('P-1', { title: 'Plugin lifecycle', blockedBy: ['B-1'] }), ref: { source: 'journal', id: 'P-1' } })},
          ], { doneState: 'Done' })
          Object.defineProperty(source, 'name', { value: 'journal' })
          export default {
            name: 'journal-plugin',
            apiVersion: '^1.1.0',
            ticketSources: {
              journal: { factory: async () => source, requiredEnv: ['JOURNAL_TOKEN'] },
            },
          }
        `,
      )
      await git(['add', 'journal-plugin.ts'], fx.checkout)
      await git([...GIT_ID, 'commit', '-q', '-m', 'add ticket plugin'], fx.checkout)
      await git(['push', '-q'], fx.checkout)

      const pluginWire: NonNullable<DispatchOpts['wire']> = async (
        parsed,
        opts,
        state,
        plugins,
      ): Promise<DispatchWiring> => ({
        ...fx.wire(),
        tickets: await createTicketSource(
          parsed.tickets,
          opts.env,
          state.repo,
          state.localStateRoot,
          plugins,
        ),
      })

      await abDispatch({
        targetRepo: fx.checkout,
        env: { JOURNAL_TOKEN: 'secret' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: pluginWire,
      })

      const [build] = await fx.store.listBuilds()
      expect(build?.ticket?.id).toBe('P-1')
      expect(textContent((await fx.store.getArtifact(build!.slug, 'spec'))!)).toBe(CONFORMING_BODY)

      fx.forge.setPrState(1, {
        state: 'merged',
        sha: 'plugin-merge-sha',
      })
      await abDispatch({
        targetRepo: fx.checkout,
        env: { JOURNAL_TOKEN: 'secret' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: pluginWire,
      })

      const loaded = (await import(pathToFileURL(pluginPath).href)) as {
        source: FakeTicketSource
      }
      expect(loaded.source.dependencyQueries).toContainEqual(['B-1'])
      expect(loaded.source.claims).toContain('P-1')
      expect(loaded.source.comments.some(({ id }) => id === 'P-1')).toBe(true)
      expect(loaded.source.transitions).toContainEqual({ id: 'P-1', state: 'Done' })
      expect((await fx.store.getEvents(build!.slug)).map(({ type }) => type)).toContain(
        'build.completed',
      )
      expect(fx.cliErrors).toEqual([])
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('explicit intake off persists across restart while janitor continues, and explicit on replaces it', async () => {
    const fx = await makeFixture(
      readyTicket('T-existing', { title: 'Existing work' }),
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('capacity = 1', 'capacity = 2'),
    )
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })
      const [existing] = await fx.store.listBuilds()
      expect(existing).toBeDefined()
      expect(fx.tickets.claims).toEqual(['T-existing'])

      fx.forge.setPrState(1, { state: 'merged', sha: 'merged-existing' })
      fx.tickets.add(readyTicket('T-new', { title: 'New work' }))
      await abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'drain-op' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        intake: false,
        wire: fx.wire,
      })

      expect(fx.tickets.claims).toEqual(['T-existing'])
      expect((await fx.store.listBuilds()).map((record) => record.slug)).toEqual([existing!.slug])
      expect(
        (await fx.store.getEvents(existing!.slug)).some(
          (event) => event.type === 'build.completed' && event.payload.outcome === 'merged',
        ),
      ).toBe(true)

      // Omission reuses the durable OFF setting; the waiting ticket remains
      // unclaimed after a dispatcher restart.
      await abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'restart-op' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })
      expect(fx.tickets.claims).toEqual(['T-existing'])

      // An explicit opposite flag appends the new repository value and the
      // same tick immediately samples it.
      await abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'resume-op' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        intake: true,
        wire: fx.wire,
      })
      expect(fx.tickets.claims).toEqual(['T-existing', 'T-new'])
      expect(
        (await fx.store.getRepoEvents(fx.origin))
          .filter((event) => event.type === 'dispatcher.intake-set')
          .map((event) => ({ actor: event.actor, enabled: event.payload.enabled })),
      ).toEqual([
        { actor: { kind: 'human', user: 'drain-op' }, enabled: false },
        { actor: { kind: 'human', user: 'resume-op' }, enabled: true },
      ])
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('routes the slug role to a one-shot capability with the full spec and configured model', async () => {
    const toml = `${DISPATCH_CONFIG_TOML.replace('runtime = "claude"', 'runtime = "scripted"')}
[roles.slug]
runtime = "namer"
model = "gpt-slug-name"
args = ["--naming-style", "concise"]
`
    const fx = await makeFixture(
      readyTicket('T-named', {
        title: 'Please add support for throttling repeated login attempts',
      }),
      happyHandlers(),
      toml,
    )
    const calls: OneShotCompletionInput[] = []
    const baseWire = fx.wire
    const wire = (): DispatchWiring => {
      const wiring = baseWire()
      const oneShot = {
        complete: async (input: OneShotCompletionInput) => {
          calls.push(input)
          return { text: 'login-rate-limit' }
        },
      }
      return {
        ...wiring,
        runtimes: {
          ...wiring.runtimes,
          namer: {
            runner: wiring.runtimes.scripted!.runner,
            oneShot,
            servesModels: ['gpt-'],
          },
        },
      }
    }

    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: { NAMING_API_KEY: 'secret' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire,
      })

      expect(calls).toHaveLength(1)
      expect(calls[0]?.prompt).toContain(CONFORMING_BODY)
      expect(calls[0]?.prompt).toContain('one to three meaningful words')
      expect(calls[0]?.cwd).toBe(fx.checkout)
      expect(calls[0]?.env.NAMING_API_KEY).toBe('secret')
      expect(calls[0]?.model).toBe('gpt-slug-name')
      expect(calls[0]?.args).toEqual(['--naming-style', 'concise'])
      expect(calls[0]?.signal).toBeInstanceOf(AbortSignal)

      const [build] = await fx.store.listBuilds()
      expect(build?.slug).toBe('login-rate-limit')
      expect(build?.branch).toBe('ab/login-rate-limit')
      expect(fx.cliErrors).toEqual([])
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  /**
   * The observability criterion: a dependency-blocked ticket and its
   * unresolved blockers must be discoverable from dispatcher output alone —
   * no provider API, filesystem, or database inspection.
   *
   * Also the regression guard for printReport's shape assumption: it filters
   * `Object.entries(report)` by `count > 0`, which silently drops a non-numeric
   * field (an array is never `> 0`, and TypeScript does not complain). Without
   * this test, the diagnostics could vanish from output while the counter
   * incremented, and every other test would still pass.
   */
  test('prints dependency, creation-withheld and invalid-ticket diagnostics while keeping numeric counts', async () => {
    const creationKey = crypto.randomUUID()
    const fx = await makeFixture(
      [
        readyTicket('T-blocked', { title: 'Blocked work', blockedBy: ['T-9'] }),
        readyTicket('T-9', { title: 'The blocker', state: 'In Progress' }),
        readyTicket('T-creating', { title: 'Generated work', creationKey }),
        // Last, so capacity 1 proves every gate is per ticket, not a per-tick abort.
        readyTicket('T-free', { title: 'Unrelated work' }),
      ],
      happyHandlers(),
    )
    const originalListReady = fx.tickets.listReady.bind(fx.tickets)
    const diagnostic = '/repo/tickets/done/notes.md: invalid frontmatter — title is required'
    fx.tickets.listReady = async (criteria) => {
      const listing = await originalListReady(criteria)
      return { ...listing, diagnostics: [diagnostic] }
    }
    const out: string[] = []
    try {
      await fx.store.ensureRepo(fx.origin)
      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.started',
        payload: {
          run: 'h_creating',
          observations: [{ build: 'origin', seq: 1 }],
          scan: { kind: 'harvest-scan', rev: 0 },
        },
      })
      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.proposal.id-reserved',
        payload: { run: 'h_creating', proposalKey: 'cluster-creating', id: creationKey },
      })
      // Keep this fixture's incomplete Harvest run from being executed by the
      // post-tick coordinator; pause is orthogonal to creation activity.
      await fx.store.appendRepo(fx.origin, { actor: KERNEL, type: 'harvest.paused', payload: {} })

      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })

      expect(out).toContain('ticket T-blocked blocked by T-9 (not complete)')
      expect(out).toContainEqual(
        expect.stringContaining(
          'ticket T-creating: creation withheld — Harvest run h_creating, proposal cluster-creating',
        ),
      )
      // Invalid-ticket diagnostics go to stderr, and nothing else does.
      expect(fx.err).toEqual([diagnostic])
      const tick = out.find((line) => line.startsWith('tick: '))
      expect(tick).toContain('dispatched=1')
      expect(tick).toContain('dependencyBlocked=1')
      expect(tick).toContain('creationWithheld=1')
      expect(tick).toContain('invalidTickets=1')
      // The counts line survives the array fields rather than throwing or
      // rendering `dependencyDiagnostics=[object Object]`.
      expect(tick).not.toContain('dependencyDiagnostics')
      expect(tick).not.toContain('creationDiagnostics')
      expect(tick).not.toContain('ticketDiagnostics')
      // The gated tickets built nothing, while the unrelated eligible ticket
      // in the same ready list dispatched. (T-9 never appears: `readyState =
      // "Ready"` gates the scan, so an In-Progress ticket is not a candidate in
      // the first place — see readyCriteria.)
      expect((await fx.store.listBuilds()).map((build) => build.ticket?.id)).toEqual(['T-free'])
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('prints contained janitor failures with build attribution and a numeric count', async () => {
    const fx = await makeFixture(readyTicket('T-poll'), happyHandlers())
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })
      const [build] = await fx.store.listBuilds()
      expect(build).toBeDefined()
      fx.err.length = 0
      fx.forge.getPrState = async () => {
        throw new Error('forge poll timed out')
      }
      const out: string[] = []

      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })

      expect(fx.err).toEqual([`build ${build!.slug}: janitor failed — forge poll timed out`])
      const tick = out.find((line) => line.startsWith('tick: '))
      expect(tick).toContain('janitorFailed=1')
      expect(tick).not.toContain('janitorDiagnostics')
      expect(out).not.toContain('tick: idle')
      expect([...out, ...fx.err].some((line) => line.startsWith('tick failed:'))).toBe(false)
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('a failed execution start releases its reserved lease for the next invocation', async () => {
    const fx = await makeFixture(readyTicket('T-start-failure'), happyHandlers())
    const baseWire = fx.wire()
    let starts = 0
    const execution: BuildExecution = {
      async start(input) {
        starts += 1
        if (starts === 1) throw new Error('executor unavailable')
        return baseWire.buildExecution.start(input)
      },
    }
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        once: true,
        wire: () => ({ ...baseWire, buildExecution: execution }),
      })

      const [record] = await fx.store.listBuilds()
      expect(record).toBeDefined()
      expect((await fx.store.getBuild(record!.slug))?.lease).toBeUndefined()
      expect(
        (await fx.store.getEvents(record!.slug)).some(
          (event) => event.type === 'dispatch.failed' && event.payload.stage === 'launch',
        ),
      ).toBe(true)

      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        once: true,
        wire: () => ({ ...baseWire, buildExecution: execution }),
      })
      expect(
        (await fx.store.getEvents(record!.slug)).some(
          (event) => event.type === 'finalize.completed',
        ),
      ).toBe(true)
      expect((await fx.store.getBuild(record!.slug))?.lease).toBeUndefined()
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('repeated --once and watch startups leave a policy-blocked build parked and report it', async () => {
    const handlers = happyHandlers()
    let planAttempts = 0
    handlers.plan = async () => {
      planAttempts += 1
      return defaultTurnResult('ended without a terminal')
    }
    const fx = await makeFixture(readyTicket('T-retry'), handlers)
    const firstOut: string[] = []
    try {
      // The first invocation exhausts the runner's two-attempt infra budget
      // and parks on a policy escalation.
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => firstOut.push(line),
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })
      const [record] = await fx.store.listBuilds()
      expect(record).toBeDefined()
      const slug = record!.slug
      const parked = await fx.store.getEvents(slug)
      const openIds = parked
        .filter((event) => event.type === 'escalation.raised')
        .map((event) => event.payload.id)
      expect(openIds).toHaveLength(1)
      expect(parked.at(-1)?.type).toBe('execution.ended')
      expect((await fx.store.getBuild(slug))?.lease).toBeUndefined()
      const diagnostic = `build ${slug} skipped: open escalations ${openIds.join(', ')}`

      for (let pass = 0; pass < 2; pass += 1) {
        const out: string[] = []
        await abDispatch({
          targetRepo: fx.checkout,
          env: {},
          exec: spawnExec,
          stdout: (line) => out.push(line),
          stderr: (line) => fx.err.push(line),
          once: true,
          wire: fx.wire,
        })
        expect(out).toContain(diagnostic)
        expect(out).not.toContain('tick: idle')
        expect(
          (await fx.store.getEvents(slug)).filter((e) => e.type !== 'target.distance'),
        ).toEqual(parked.filter((e) => e.type !== 'target.distance'))
      }

      const stop = new AbortController()
      const watchOut: string[] = []
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => watchOut.push(line),
        stderr: (line) => fx.err.push(line),
        signal: stop.signal,
        intervalMs: 1,
        sleep: async () => stop.abort(),
        wire: fx.wire,
      })
      expect(watchOut.filter((line) => line === diagnostic)).toHaveLength(1)
      expect(watchOut).not.toContain('tick: idle')
      expect((await fx.store.getEvents(slug)).filter((e) => e.type !== 'target.distance')).toEqual(
        parked.filter((e) => e.type !== 'target.distance'),
      )
      expect(parked.some((event) => event.type === 'escalation.answered')).toBe(false)
      expect(planAttempts).toBe(2)
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('resumes an open harvest on startup and a later --once tick does not re-file it', async () => {
    const fx = await makeFixture(
      readyTicket('T-standing'),
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('stallRounds = 3', 'stallRounds = 3\nharvestThreshold = 1'),
    )
    const run = 'h_dispatch_resume'
    const out: string[] = []
    try {
      await fx.store.createBuild({ slug: 'observation-source', repo: fx.origin })
      await fx.store.append('observation-source', {
        actor: agentActor('implement', 's_old'),
        type: 'observation.recorded',
        payload: {
          id: 'obs-dispatch-resume',
          kind: 'latent-bug',
          summary: 'resume the repository workflow on dispatcher startup',
        },
      })
      const scan = await scanUnclaimedObservations(fx.store, fx.origin)
      const packet = await makeHarvestScanPacket({
        store: fx.store,
        tickets: fx.tickets,
        repo: fx.origin,
        run,
        observations: scan.observations,
        state: scan.state,
      })
      await fx.store.appendRepoWithArtifacts(
        fx.origin,
        [{ kind: 'harvest-scan', content: JSON.stringify(packet) }],
        (deposited) => ({
          actor: KERNEL,
          type: 'harvest.started',
          payload: {
            run,
            observations: scan.observations.map((item) => item.occurrence),
            scan: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
          },
        }),
      )
      const proposals = {
        proposals: [
          {
            action: 'create' as const,
            title: 'Resume repository harvest safely',
            whatWhy: 'A durable open workflow must resume after dispatch restarts.',
            acceptanceCriteria: ['The existing proposal is filed exactly once.'],
            outOfScope: ['Unrelated dispatcher behavior.'],
            observations: scan.observations.map((item) => item.occurrence),
          },
        ],
      }
      await fx.store.appendRepoWithArtifacts(
        fx.origin,
        [{ kind: 'harvest-proposals', content: JSON.stringify(proposals) }],
        (deposited) => ({
          actor: agentActor('harvest', 'hs_old'),
          type: 'harvest.proposals.submitted',
          payload: {
            run,
            round: 1,
            artifact: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
          },
        }),
      )
      await fx.store.appendRepoWithArtifacts(
        fx.origin,
        [{ kind: 'harvest-review', content: 'approved before restart\n' }],
        (deposited) => ({
          actor: agentActor('harvest-review', 'hr_old'),
          type: 'harvest.review.verdict',
          payload: {
            run,
            round: 1,
            verdict: 'approve',
            findings: [],
            artifact: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
          },
        }),
      )

      const originalCreate = fx.tickets.create.bind(fx.tickets)
      let releaseCreate!: () => void
      const createGate = new Promise<void>((resolve) => {
        releaseCreate = resolve
      })
      let markCreateStarted!: () => void
      const createStarted = new Promise<void>((resolve) => {
        markCreateStarted = resolve
      })
      fx.tickets.create = async (...args) => {
        markCreateStarted()
        await createGate
        return originalCreate(...args)
      }
      const standingDiagnostic = 'ticket source retained diagnostic'
      const originalListReady = fx.tickets.listReady.bind(fx.tickets)
      fx.tickets.listReady = async (criteria) => ({
        ...(await originalListReady(criteria)),
        diagnostics: [standingDiagnostic],
      })

      let releaseStatus!: () => void
      const statusGate = new Promise<void>((resolve) => {
        releaseStatus = resolve
      })
      let markStatusStarted!: () => void
      const statusStarted = new Promise<void>((resolve) => {
        markStatusStarted = resolve
      })
      const originalFinish = fx.store.finishRepoTick.bind(fx.store)
      let delayedStatus = false
      fx.store.finishRepoTick = async (...args) => {
        if (!delayedStatus && args[1] === 'harvest-accounting') {
          delayedStatus = true
          markStatusStarted()
          await statusGate
        }
        return originalFinish(...args)
      }

      const dispatch = abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        once: true,
        intake: false,
        kernelRunId: 'harvest-accounting',
        wire: fx.wire,
      })
      let dispatchSettled = false
      void dispatch.then(
        () => {
          dispatchSettled = true
        },
        () => {
          dispatchSettled = true
        },
      )
      await Promise.all([createStarted, statusStarted])
      await Promise.resolve()
      expect(dispatchSettled).toBe(false)
      // Let Harvest settle while the operational tick's durable completion is
      // still awaiting the Store. A reset-after-await implementation erases
      // these newly arrived counters.
      releaseCreate()
      await waitFor(() => out.includes(`harvest ${run} completed`))
      releaseStatus()
      await dispatch

      const firstEvents = await fx.store.getRepoEvents(fx.origin)
      expect(reduceHarvest(firstEvents).latest).toMatchObject({
        run,
        status: 'completed',
      })
      expect((await fx.tickets.get('fake-1'))?.state).toBe('Triage')
      expect(await fx.tickets.get('fake-2')).toBeNull()
      expect(out).toContain('tick: harvestResumed=1 harvestCompleted=1')

      const firstTicks = firstEvents.filter(
        (event): event is Extract<RepositoryEvent, { type: 'dispatcher.tick-completed' }> =>
          event.type === 'dispatcher.tick-completed' && event.payload.run === 'harvest-accounting',
      )
      expect(firstTicks).toHaveLength(2)
      expect(firstTicks.every((event) => !('observations' in event.payload))).toBe(true)
      expect(
        firstEvents.filter(
          (event) =>
            event.type === 'dispatcher.tick-started' && event.payload.run === 'harvest-accounting',
        ),
      ).toHaveLength(1)
      expect(firstTicks.map((event) => event.payload.counters.harvestResumed)).toEqual([0, 1])
      expect(firstTicks.map((event) => event.payload.counters.harvestCompleted)).toEqual([0, 1])
      expect(firstTicks[1]!.payload).toMatchObject({
        queued: 1,
        ticketDiagnostics: [standingDiagnostic],
        counters: { harvestResumed: 1, harvestCompleted: 1 },
      })

      const nextOut: string[] = []
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => nextOut.push(line),
        stderr: (line) => fx.err.push(line),
        once: true,
        kernelRunId: 'harvest-accounting-next',
        wire: fx.wire,
      })
      expect(await fx.tickets.get('fake-2')).toBeNull()
      const nextTicks = (await fx.store.getRepoEvents(fx.origin)).filter(
        (event): event is Extract<RepositoryEvent, { type: 'dispatcher.tick-completed' }> =>
          event.type === 'dispatcher.tick-completed' &&
          event.payload.run === 'harvest-accounting-next',
      )
      expect(nextTicks).toHaveLength(1)
      expect(nextTicks[0]!.payload.counters).toMatchObject({
        harvestStarted: 0,
        harvestResumed: 0,
        harvestCompleted: 0,
        harvestEscalated: 0,
        harvestFailed: 0,
      })
      expect(nextOut.some((line) => line.includes('harvestResumed='))).toBe(false)
      expect(fx.cliErrors).toEqual([])
      expect(fx.err).toEqual([standingDiagnostic, standingDiagnostic])
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('automatically recovers a failed approved run before starting anything new', async () => {
    const fx = await makeFixture(
      [],
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('stallRounds = 3', 'stallRounds = 3\nharvestThreshold = 1'),
    )
    const run = 'h_failed_dispatch'
    const out: string[] = []
    try {
      await fx.store.createBuild({ slug: 'failed-source', repo: fx.origin })
      await fx.store.append('failed-source', {
        actor: agentActor('implement', 's_failed'),
        type: 'observation.recorded',
        payload: {
          id: 'obs-failed-dispatch',
          kind: 'latent-bug',
          summary: 'recover this approved run automatically',
        },
      })
      const scan = await scanUnclaimedObservations(fx.store, fx.origin)
      const packet = await makeHarvestScanPacket({
        store: fx.store,
        tickets: fx.tickets,
        repo: fx.origin,
        run,
        observations: scan.observations,
        state: scan.state,
      })
      await fx.store.appendRepoWithArtifacts(
        fx.origin,
        [{ kind: 'harvest-scan', content: JSON.stringify(packet) }],
        (deposited) => ({
          actor: KERNEL,
          type: 'harvest.started',
          payload: {
            run,
            observations: scan.observations.map((item) => item.occurrence),
            scan: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
          },
        }),
      )
      await fx.store.appendRepoWithArtifacts(
        fx.origin,
        [
          {
            kind: 'harvest-proposals',
            content: JSON.stringify({
              proposals: [
                {
                  action: 'create',
                  title: 'Recover approved harvest automatically',
                  whatWhy: 'The approved work must survive an infrastructure stop.',
                  acceptanceCriteria: ['The frozen proposal is filed once.'],
                  outOfScope: ['Starting a replacement harvest run.'],
                  observations: scan.observations.map((item) => item.occurrence),
                },
              ],
            }),
          },
        ],
        (deposited) => ({
          actor: agentActor('harvest', 'hs_failed'),
          type: 'harvest.proposals.submitted',
          payload: {
            run,
            round: 1,
            artifact: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
          },
        }),
      )
      await fx.store.appendRepoWithArtifacts(
        fx.origin,
        [{ kind: 'harvest-review', content: 'approved before failure\n' }],
        (deposited) => ({
          actor: agentActor('harvest-review', 'hr_failed'),
          type: 'harvest.review.verdict',
          payload: {
            run,
            round: 1,
            verdict: 'approve',
            findings: [],
            artifact: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
          },
        }),
      )
      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.failed',
        payload: {
          run,
          step: 'file',
          attempt: 2,
          error: 'temporary ticket outage',
          willRetry: false,
        },
      })

      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })

      const events = await fx.store.getRepoEvents(fx.origin)
      expect(reduceHarvest(events).latest).toMatchObject({
        run,
        status: 'completed',
        recoveryRequests: [{ attempt: 1, limit: 2, acknowledgedSeq: expect.any(Number) }],
      })
      expect(events.filter((event) => event.type === 'harvest.started')).toHaveLength(1)
      expect(events.filter((event) => event.type === 'harvest.recovery-requested')).toHaveLength(1)
      expect(events.filter((event) => event.type === 'harvest.proposal.filed')).toHaveLength(1)
      expect(await fx.tickets.get('fake-1')).not.toBeNull()
      expect(await fx.tickets.get('fake-2')).toBeNull()
      expect(out).toContain('tick: harvestResumed=1 harvestCompleted=1')
      expect(fx.err).toEqual([])
    } finally {
      await fx.cleanup()
    }
  }, 30_000)
})

/** Drive one build through a paused+resume cycle with the pipeline-source
 * reads poisoned at the resume re-attach — the second `publishBuildConfig` a
 * whole-pipeline execution otherwise never exercises. `mode` picks which read
 * fails: `transient-base-read` (the branch does not resolve and the recorded
 * base is unreadable — the documented fallback order, quiet) or
 * `branch-source-read` (the branch resolves but its file cannot be read —
 * actionable). Returns what the run deposited and diagnosed. */
async function runPipelineFallbackScenario(
  mode: 'transient-base-read' | 'branch-source-read',
): Promise<{
  finalizeCompleted: boolean
  postgresVerifyStarts: number
  fallbackObservations: Array<{ summary: string }>
  pinned:
    | {
        meta: ReturnType<typeof parseBuildConfigMetadata>
        deposited: ReturnType<typeof parseEffectiveBuildConfig>
      }
    | undefined
}> {
  const handlers = happyHandlers()
  const implement = handlers.implement!
  let releaseImplement!: () => void
  const implementGate = new Promise<void>((resolve) => {
    releaseImplement = resolve
  })
  let markImplementStarted!: () => void
  const implementStarted = new Promise<void>((resolve) => {
    markImplementStarted = resolve
  })
  handlers.implement = async (cli) => {
    markImplementStarted()
    await implementGate
    const result = await implement(cli)
    // This config-publication scenario requires the terminal-winning order.
    await fx.store.append((await fx.store.listBuilds())[0]!.slug, {
      actor: humanActor('operator'),
      type: 'build.pause-requested',
      payload: {},
    })
    return result
  }
  const clock = manualClock()
  const fx = await makeFixture(
    readyTicket('T-pipeline-fallback'),
    handlers,
    DISPATCH_CONFIG_TOML,
    clock,
  )
  const stop = new AbortController()
  // The base branch gains an always-on verify step while the build is in
  // flight, so the LIVE dispatcher snapshot and the build's pinned pipeline
  // diverge — the divergence a failed resolution must not deposit.
  const baseWithPostgres = DISPATCH_CONFIG_TOML.replace(
    'test = "test -f ok.marker"',
    'test = "test -f ok.marker"\npostgres = "test -f postgres.marker"',
  )
    .replace('steps = ["unit"]', 'steps = ["unit", "postgres"]')
    .replace('stallRounds = 3', 'stallRounds = 7')
    .concat('\n[verify.postgres]\nkind = "check"\ncommand = "postgres"\nalways = true\n')
  // The checkout-mode resolver's reads are git through the dispatcher's exec:
  // fail exactly them to simulate the read failure. `transient-base-read`
  // fails rev-parse (unpublished branch) plus the base `git show`;
  // `branch-source-read` lets the branch resolve but fails its `git show`.
  let poison = false
  const poisonedExec: Exec = async (cmd, opts) => {
    if (
      poison &&
      cmd[0] === 'git' &&
      (cmd[1] === 'show' ||
        (mode === 'transient-base-read' &&
          cmd[1] === 'rev-parse' &&
          cmd.slice(2).some((arg) => arg.startsWith('refs/heads/'))))
    ) {
      return { stdout: '', stderr: 'poisoned pipeline-source read', exitCode: 1 }
    }
    return spawnExec(cmd, opts)
  }
  let slug: string | undefined
  let workspacePath: string | undefined
  let pausedHandled = false
  let resumed = false
  let observed = false
  try {
    await abDispatch({
      targetRepo: fx.checkout,
      env: {},
      exec: poisonedExec,
      stdout: () => {},
      stderr: (line) => fx.err.push(line),
      signal: stop.signal,
      intervalMs: 1,
      // The watch loop is sequential (tick, then sleep), so this hook must
      // return quickly and advance the scenario one step per call; the build
      // child drives its own pipeline between ticks, but the lease sweep that
      // forces the second launch only runs on ticks.
      sleep: async () => {
        if (slug === undefined) {
          await implementStarted
          slug = (await fx.store.listBuilds())[0]?.slug
          await writeFile(join(fx.checkout, 'autobuild.toml'), baseWithPostgres)
          // The handler pauses after its terminal to force a second launch.
          releaseImplement()
          return
        }
        const events = await fx.store.getEvents(slug)
        if (!pausedHandled) {
          // The runner acknowledges the pause at its next boundary and
          // parks; the execution ends. Break the branch-source read (the
          // open worktree's file leaves and the committed `git show` fails),
          // then queue the resume and age past the lease/grace window so the
          // sweep re-attaches on the next tick — a fresh launch whose deposit
          // must survive the poisoned reads.
          if (events.some((event) => event.type === 'build.paused')) {
            if (mode === 'branch-source-read') {
              const open = selectOpenWorkspace(events)
              if (open !== null) {
                workspacePath = open.path
                // Hidden from the worktree without becoming tracked dirt, which
                // would block the build's restack on a dirty-worktree escalation.
                await spawnExec(['git', 'update-index', '--skip-worktree', 'autobuild.toml'], {
                  cwd: open.path,
                })
                await rename(
                  join(open.path, 'autobuild.toml'),
                  join(open.path, 'autobuild.toml.pinned-test'),
                )
              }
            }
            poison = true
            await fx.store.append(slug, {
              actor: humanActor('operator'),
              type: 'build.resume-requested',
              payload: {},
            })
            clock.advance(61_000)
            pausedHandled = true
          }
          return
        }
        if (!resumed) {
          // The re-attach (and its poisoned deposit) precedes the resumed
          // runner's own acknowledgement. The transient case files no
          // diagnostic, so the resume itself ends its poisoned window; the
          // actionable case waits for the observation.
          if (events.some((event) => event.type === 'build.resumed')) {
            resumed = true
            if (mode === 'transient-base-read') {
              poison = false
              observed = true
            }
          }
          return
        }
        if (!observed) {
          const followup = events.find(
            (event) =>
              event.type === 'observation.recorded' &&
              event.payload.kind === 'followup' &&
              event.payload.summary.includes('pipeline-source resolution failed'),
          )
          if (mode === 'branch-source-read') {
            if (followup === undefined) return
            // The diagnostic is on the log: put the branch source back.
            if (workspacePath !== undefined) {
              await rename(
                join(workspacePath, 'autobuild.toml.pinned-test'),
                join(workspacePath, 'autobuild.toml'),
              )
              await spawnExec(['git', 'update-index', '--no-skip-worktree', 'autobuild.toml'], {
                cwd: workspacePath,
              })
            }
          } else if (followup !== undefined) {
            // The quiet fallback went loud — stop the poisoning and let the
            // assertions fail on the recorded observation.
          } else {
            return
          }
          poison = false
          observed = true
          return
        }
        if (events.some((event) => event.type === 'finalize.completed')) stop.abort()
      },
      wire: fx.wire,
    })

    const events = await fx.store.getEvents(slug!)
    const artifact = await fx.store.getArtifact(slug!, BUILD_EFFECTIVE_CONFIG_ARTIFACT)
    return {
      finalizeCompleted: events.some((event) => event.type === 'finalize.completed'),
      postgresVerifyStarts: events.filter(
        (event) => event.type === 'verify.started' && event.payload.step === 'postgres',
      ).length,
      fallbackObservations: events
        .filter(
          (event) =>
            event.type === 'observation.recorded' &&
            event.payload.kind === 'followup' &&
            (event.payload as { summary: string }).summary.includes(
              'pipeline-source resolution failed',
            ),
        )
        .map((event) => ({ summary: (event.payload as { summary: string }).summary })),
      pinned:
        artifact === null
          ? undefined
          : {
              meta: parseBuildConfigMetadata(artifact),
              deposited: parseEffectiveBuildConfig(artifact),
            },
    }
  } finally {
    stop.abort()
    await fx.cleanup()
  }
}

describe('abDispatch watch build-runner coordination', () => {
  test('kernel shutdown stops and awaits every active build execution before returning', async () => {
    const fx = await makeFixture(
      [readyTicket('T-shutdown-reap-1'), readyTicket('T-shutdown-reap-2')],
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('capacity = 1', 'capacity = 2'),
    )
    const stop = new AbortController()
    const stopEntered = deferred()
    const releaseStop = deferred()
    const completion = deferred()
    let startCalls = 0
    let stopCalls = 0
    const startedSlugs: string[] = []
    const execution: BuildExecution = {
      async start(input) {
        startCalls += 1
        startedSlugs.push(input.slug)
        return {
          supervision: 'local-parent',
          completion: completion.promise.then(() => ({ exitCode: 0 })),
          async stop() {
            stopCalls += 1
            stopEntered.resolve()
            await releaseStop.promise
            completion.resolve()
          },
          async detach() {},
        }
      },
    }
    const baseWire = fx.wire()
    const dispatch = abDispatch({
      targetRepo: fx.checkout,
      env: {},
      exec: spawnExec,
      stdout: () => {},
      stderr: () => {},
      signal: stop.signal,
      intervalMs: 60_000,
      wire: () => ({ ...baseWire, buildExecution: execution }),
    })
    let returned = false
    void dispatch.then(() => {
      returned = true
    })

    try {
      await waitFor(() => startCalls === 2)
      for (const slug of startedSlugs) {
        expect((await fx.store.getBuild(slug))?.lease).toBeDefined()
      }
      stop.abort()
      await stopEntered.promise
      await Bun.sleep(20)
      expect(stopCalls).toBe(2)
      expect(returned).toBe(false)
      for (const slug of startedSlugs) {
        expect((await fx.store.getBuild(slug))?.lease).toBeDefined()
      }

      releaseStop.resolve()
      await dispatch
      expect(returned).toBe(true)
      for (const slug of startedSlugs) {
        expect((await fx.store.getBuild(slug))?.lease).toBeUndefined()
      }
    } finally {
      releaseStop.resolve()
      completion.resolve()
      await dispatch
      await fx.cleanup()
    }
  }, 10_000)

  test('--once awaits a remote provisioning continuation, then returns without draining the environment guest, lease retained', async () => {
    const fx = await makeFixture(readyTicket('T-once-provision'), happyHandlers())
    const completion = deferred()
    let slug: string | undefined
    const execution: BuildExecution = {
      async start(input) {
        slug = input.slug
        return {
          supervision: 'environment',
          identity: {
            provider: 'remote-test',
            workspaceRef: input.workspaceRef,
            environmentId: 'sandbox-g0',
            sessionId: 'session-g0',
          },
          completion: completion.promise.then(() => ({ exitCode: 0 })),
          async stop() {
            return { outcome: 'confirmed' }
          },
          async detach() {},
        }
      },
    }
    let provisions = 0
    const remote: WorkspaceProvider = {
      name: 'remote-test',
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        reap: async () => ({
          outcome: 'confirmed',
          snapshots: { outcome: 'confirmed', deleted: 0 },
        }),
      },
      provision: async (opts) => {
        provisions += 1
        // A real sandbox takes a while to create and bootstrap; the one-shot
        // invocation must still be here when it finishes.
        await new Promise<void>((resolve) => setTimeout(resolve, 25))
        return {
          provider: 'remote-test',
          ref: 'sandbox-g0',
          path: '/remote/workspace',
          branch: opts.branch,
          base: { source: 'existing', sha: 'a'.repeat(40) },
        }
      },
      release: async () => {},
    }
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        once: true,
        plain: true,
        wire: () => ({ ...fx.wire(), workspaces: remote, buildExecution: execution }),
      })
      expect(provisions).toBe(1)
      expect(slug).toBeDefined()
      const events = await fx.store.getEvents(slug!)
      const types = events.map((event) => event.type)
      expect(types).toContain('workspace.provision-started')
      expect(types).toContain('workspace.provisioned')
      expect(types).toContain('execution.started')
      // Nothing was abandoned at teardown: the continuation ran to its launch.
      expect(events.some((event) => event.type === 'dispatch.failed')).toBe(false)
      // The guest keeps running past the invocation, lease retained for it.
      expect((await fx.store.getBuild(slug!))?.lease).toBeDefined()
      expect(events.some((event) => event.type === 'execution.ended')).toBe(false)
      expect(events.some((event) => event.type === 'infrastructure.failed')).toBe(false)
    } finally {
      completion.resolve()
      await fx.cleanup()
    }
  }, 15_000)

  test('watch teardown of a remote execution detaches it: no stop, no durable end, lease retained', async () => {
    const fx = await makeFixture(readyTicket('T-unknown-stop'), happyHandlers())
    const stop = new AbortController()
    const completion = deferred()
    let slug: string | undefined
    const execution: BuildExecution = {
      async start(input) {
        slug = input.slug
        return {
          supervision: 'environment',
          identity: {
            provider: 'remote-test',
            workspaceRef: input.workspaceRef,
            environmentId: 'sandbox-g0',
            sessionId: 'session-g0',
          },
          completion: completion.promise.then(() => ({ exitCode: 0 })),
          async stop() {
            return { outcome: 'unknown', error: 'stop acknowledgement timed out' }
          },
          async detach() {},
        }
      },
    }
    const baseWire = fx.wire()
    const remote: WorkspaceProvider = {
      name: 'remote-test',
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        reap: async () => ({
          outcome: 'confirmed',
          snapshots: { outcome: 'confirmed', deleted: 0 },
        }),
      },
      // The fake records its own name; this fixture stands in as the remote
      // provider, so the recorded fact must name it.
      provision: async (opts) => ({
        ...(await baseWire.workspaces.provision(opts)),
        provider: 'remote-test',
      }),
      release: (handle) => baseWire.workspaces.release(handle),
    }
    const dispatch = abDispatch({
      targetRepo: fx.checkout,
      env: {},
      exec: spawnExec,
      stdout: () => {},
      stderr: () => {},
      signal: stop.signal,
      intervalMs: 60_000,
      wire: () => ({ ...baseWire, workspaces: remote, buildExecution: execution }),
    })
    try {
      await waitFor(() => slug !== undefined)
      stop.abort()
      await dispatch
      const record = await fx.store.getBuild(slug!)
      // The guest outlives the supervisor: no stop was attempted, the exact
      // lease stays with the recorded instance, and no durable end was
      // fabricated by the dying process.
      expect(record?.lease).toBeDefined()
      const events = await fx.store.getEvents(slug!)
      expect(events.some((event) => event.type === 'execution.ended')).toBe(false)
      expect(events.some((event) => event.type === 'infrastructure.failed')).toBe(false)
    } finally {
      completion.resolve()
      await dispatch
      await fx.cleanup()
    }
  }, 10_000)

  test('an invalid new worktree destination fails fresh provisioning while a legacy workspace resumes and releases', async () => {
    const fx = await makeFixture(readyTicket('T-fresh'), happyHandlers())
    // The isolated destination itself holds a node_modules: never valid.
    const bad = join(fx.tmp, 'bad-state', 'autobuild', 'worktrees', 'k')
    await mkdir(join(bad, 'node_modules'), { recursive: true })
    const legacyRoot = join(fx.checkout, '.autobuild', 'worktrees')
    const workspaces = new GitWorktreeProvider({ root: legacyRoot, isolatedRoot: bad })
    const slug = 'legacy-build'
    const branch = `ab/${slug}`
    const worktree = join(legacyRoot, `ab-${slug}`)
    await git(['worktree', 'add', '-q', '-b', branch, worktree], fx.checkout)
    const sha = (await spawnExec(['git', 'rev-parse', 'HEAD'], { cwd: worktree })).stdout.trim()
    const ticket = { source: 'fake', id: 'T-legacy', title: 'legacy' }
    await fx.store.createBuild({ slug, repo: fx.origin, branch })
    await fx.store.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: { ticket, repo: fx.origin, baseBranch: 'main' },
    })
    await fx.store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.provisioned',
      payload: {
        provider: 'git-worktree',
        ref: worktree,
        path: worktree,
        localPath: worktree,
        branch,
        base: { source: 'remote', sha },
      },
    })
    await fx.store.appendWithArtifacts(
      slug,
      [{ kind: 'spec', content: '# Spec' }],
      (deposited) => ({
        actor: DISPATCHER,
        type: 'spec.imported',
        payload: { artifact: { kind: deposited[0]!.kind, rev: deposited[0]!.revision }, ticket },
      }),
    )

    try {
      // Startup never refuses: the first pass resumes the legacy build to its
      // PR; once that merges, the second pass releases its recorded worktree.
      const pass = () =>
        abDispatch({
          targetRepo: fx.checkout,
          env: {},
          exec: spawnExec,
          stdout: () => {},
          stderr: () => {},
          once: true,
          wire: () => ({ ...fx.wire(), workspaces }),
        })
      await pass()
      let legacy = await fx.store.getEvents(slug)
      const started = legacy.find((event) => event.type === 'execution.started')
      expect(started?.payload).toMatchObject({ workspaceRef: worktree })
      const finalized = legacy.find((event) => event.type === 'finalize.completed')
      expect(finalized).toBeDefined()
      fx.forge.setPrState((finalized!.payload as { pr: { number: number } }).pr.number, {
        state: 'merged',
        sha: 'merged-legacy',
      })
      await pass()
      legacy = await fx.store.getEvents(slug)
      expect(legacy.find((event) => event.type === 'workspace.released')?.payload).toMatchObject({
        ref: worktree,
      })
      expect(existsSync(worktree)).toBe(false)
      const list = await spawnExec(['git', 'worktree', 'list', '--porcelain'], {
        cwd: fx.checkout,
      })
      expect(list.stdout).not.toContain(worktree)

      const fresh = (await fx.store.listBuilds()).find((build) => build.slug !== slug)
      expect(fresh).toBeDefined()
      const freshEvents = await fx.store.getEvents(fresh!.slug)
      const failed = freshEvents.find(
        (event) => event.type === 'dispatch.failed' && event.payload.stage === 'workspace',
      )
      expect(JSON.stringify(failed?.payload)).toContain('is not isolated')
      expect(freshEvents.some((event) => event.type === 'workspace.provisioned')).toBe(false)
      expect(readdirSync(bad)).toEqual(['node_modules'])
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('a build still in a retired local worktree launches through that runtime, not the remote one', async () => {
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML)
    const slug = 'retired-local-build'
    const branch = `ab/${slug}`
    await fx.store.createBuild({ slug, repo: fx.origin, branch })
    await fx.store.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        ticket: { source: 'fake', id: 'T-retired', title: 'retired' },
        repo: fx.origin,
        baseBranch: 'main',
      },
    })
    const worktree = `${fx.checkout}/.autobuild/worktrees/ab-${slug}`
    await fx.store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.provisioned',
      payload: {
        provider: 'git-worktree',
        ref: worktree,
        path: worktree,
        localPath: worktree,
        branch,
        base: { source: 'remote', sha: 'a'.repeat(40) },
      },
    })
    await fx.store.appendWithArtifacts(
      slug,
      [{ kind: 'spec', content: '# Spec' }],
      (deposited) => ({
        actor: DISPATCHER,
        type: 'spec.imported',
        payload: {
          artifact: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
          ticket: { source: 'fake', id: 'T-retired', title: 'retired' },
        },
      }),
    )

    const starts: string[] = []
    const remote: WorkspaceProvider = {
      name: 'remote-test',
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        async reap(handle) {
          starts.push(`reap:${handle.provider}:${handle.ref}`)
          return { outcome: 'confirmed', snapshots: { outcome: 'confirmed', deleted: 0 } }
        },
      },
      async provision() {
        throw new Error('the remote provider must not provision for a local build')
      },
      async release() {},
    }
    const remoteExecution: BuildExecution = {
      async start(input) {
        starts.push(`remote:${input.workspaceRef}`)
        throw new Error('the remote executor must not start a local worktree')
      },
    }
    const baseWire = fx.wire()
    const localExecution: BuildExecution = {
      async start(input) {
        starts.push(`local:${input.workspaceRef}`)
        return baseWire.buildExecution.start(input)
      },
    }
    const retiredLocal: WorkspaceProvider = {
      name: 'git-worktree',
      async provision() {
        throw new Error('retired providers never provision')
      },
      async release() {},
    }
    const wire = () => ({
      ...baseWire,
      workspaces: remote,
      buildExecution: remoteExecution,
      retiredWorkspaces: [{ provider: retiredLocal, execution: localExecution }],
    })

    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        once: true,
        wire,
      })
      expect(starts).toEqual([`local:${worktree}`])
      const events = await fx.store.getEvents(slug)
      const started = events.find((event) => event.type === 'execution.started')
      expect(started?.payload).toMatchObject({ workspaceRef: worktree })
      expect(events.some((event) => event.type === 'infrastructure.cleanup-attempted')).toBe(false)
      expect(events.some((event) => event.type === 'infrastructure.failed')).toBe(false)
    } finally {
      await fx.cleanup()
    }
  }, 10_000)

  test('recurring remote wait loss retains leases and reaches the infrastructure retry limit', async () => {
    const clock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    const slug = 'remote-wait-loss'
    const branch = `ab/${slug}`
    await fx.store.createBuild({ slug, repo: fx.origin, branch })
    await fx.store.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        ticket: { source: 'fake', id: 'T-loss', title: 'loss' },
        repo: fx.origin,
        baseBranch: 'main',
      },
    })
    await fx.store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.provisioned',
      payload: {
        provider: 'remote-test',
        ref: 'sandbox-g0',
        path: '/remote/workspace',
        branch,
        base: { source: 'remote', sha: 'a'.repeat(40) },
      },
    })
    await fx.store.appendWithArtifacts(
      slug,
      [{ kind: 'spec', content: '# Spec' }],
      (deposited) => ({
        actor: DISPATCHER,
        type: 'spec.imported',
        payload: {
          artifact: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
          ticket: { source: 'fake', id: 'T-loss', title: 'loss' },
        },
      }),
    )
    await fx.store.append(slug, {
      actor: KERNEL,
      type: 'runner.attached',
      payload: { instance: 'old', host: 'remote' },
    })
    await fx.store.append(slug, {
      actor: KERNEL,
      type: 'plan.started',
      payload: { round: 1 },
    })

    let generation = 0
    const remote: WorkspaceProvider = {
      name: 'remote-test',
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        reap: async () => ({
          outcome: 'confirmed',
          snapshots: { outcome: 'confirmed', deleted: 0 },
        }),
      },
      async provision(opts) {
        generation += 1
        return {
          provider: 'remote-test',
          ref: `sandbox-g${generation}`,
          path: '/remote/workspace',
          branch: opts.branch,
          base: { source: 'existing', sha: opts.revision! },
        }
      },
      async release() {},
    }
    const execution: BuildExecution = {
      async start(input) {
        return {
          supervision: 'environment',
          identity: {
            provider: 'remote-test',
            workspaceRef: input.workspaceRef,
            environmentId: input.workspaceRef,
            sessionId: `session-${generation}`,
          },
          completion: Promise.reject(new Error('remote environment no longer exists')),
          async stop() {
            return { outcome: 'confirmed' }
          },
          async detach() {},
        }
      },
    }
    const baseWire = fx.wire()
    const wire = () => ({ ...baseWire, workspaces: remote, buildExecution: execution })

    try {
      for (let attempt = 1; attempt <= 3; attempt += 1) {
        await abDispatch({
          targetRepo: fx.checkout,
          env: {},
          exec: spawnExec,
          stdout: () => {},
          stderr: () => {},
          once: true,
          wire,
        })
        if (attempt < 3) clock.advance(BUILD_EXECUTION_LEASE_TTL_MS + 1)
      }
      const events = await fx.store.getEvents(slug)
      const failures = events.filter((event) => event.type === 'infrastructure.failed')
      expect(failures.map((event) => event.payload.attempt)).toEqual([1, 2, 3])
      expect(failures.map((event) => event.payload.cause)).toEqual([
        'missing',
        'missing',
        'missing',
      ])
      expect(
        events.filter(
          (event) =>
            event.type === 'escalation.raised' &&
            event.payload.policyCause === 'infrastructure-failure-limit',
        ),
      ).toHaveLength(1)
    } finally {
      await fx.cleanup()
    }
  }, 10_000)

  test('repairs an already-landed abandoned publication before replacement execution starts', async () => {
    const clock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    const slug = 'remote-landed-publication'
    const branch = `ab/${slug}`
    const base = 'a'.repeat(40)
    const head = 'b'.repeat(40)
    fx.forge.seedBranch(branch, head)
    await fx.store.createBuild({ slug, repo: fx.origin, branch })
    await fx.store.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        ticket: { source: 'fake', id: 'T-landed', title: 'merged publication' },
        repo: fx.origin,
        baseBranch: 'main',
      },
    })
    await fx.store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.provisioned',
      payload: {
        provider: 'remote-test',
        ref: 'sandbox-g0',
        path: '/remote/workspace',
        branch,
        base: { source: 'remote', sha: base },
      },
    })
    await fx.store.appendWithArtifacts(
      slug,
      [
        { kind: 'spec', content: '# Spec' },
        { kind: 'plan', content: '# Plan' },
        { kind: 'plan-review', content: 'approved' },
        { kind: 'implement-notes', content: 'merged remotely' },
      ],
      (deposited) => ({
        actor: DISPATCHER,
        type: 'spec.imported',
        payload: {
          artifact: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
          ticket: { source: 'fake', id: 'T-landed', title: 'merged publication' },
        },
      }),
    )
    await fx.store.append(slug, {
      actor: agentActor('plan', 'plan-session'),
      type: 'plan.completed',
      payload: { round: 1, artifact: { kind: 'plan', rev: 0 }, verifySteps: [] },
    })
    await fx.store.append(slug, {
      actor: agentActor('plan-review', 'review-session'),
      type: 'plan-review.verdict',
      payload: {
        round: 1,
        verdict: 'approve',
        findings: [],
        artifact: { kind: 'plan-review', rev: 0 },
      },
    })
    await fx.store.append(slug, {
      actor: KERNEL,
      type: 'implement.started',
      payload: { round: 1 },
    })
    await fx.store.append(slug, {
      actor: KERNEL,
      type: 'session.started',
      payload: {
        session: 'lost-ack-session',
        role: 'implement',
        runner: 'pi',
        phase: 'implement',
        round: 1,
      },
    })
    await fx.store.append(slug, {
      actor: agentActor('implement', 'lost-ack-session'),
      type: 'publication.requested',
      payload: {
        operation: 'implement',
        branch,
        sha: head,
        round: 1,
        base,
        artifact: { kind: 'implement-notes', rev: 0 },
      },
    })
    await fx.store.append(slug, {
      actor: KERNEL,
      type: 'session.ended',
      payload: {
        session: 'lost-ack-session',
        outcome: 'reclaimed',
        reclaimedBy: { instance: 'replacement', resumedFromSeq: 0 },
      },
    })
    await fx.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: {
        provider: 'remote-test',
        workspaceRef: 'sandbox-g0',
        instance: 'lost-instance',
        environmentId: 'sandbox-g0',
        sessionId: 'lost-session',
      },
    })
    expect(await fx.store.claimLease(slug, 'lost-instance', 100)).toBe(true)
    clock.advance(101)

    let publishCalls = 0
    let startSawCompletion = false
    const remote: WorkspaceProvider = {
      name: 'remote-test',
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      publication: {
        isPublished: async (input) => input.sha === head && input.branch === branch,
        publish: async () => {
          publishCalls += 1
        },
      },
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        reap: async () => ({
          outcome: 'confirmed',
          snapshots: { outcome: 'confirmed', deleted: 0 },
        }),
      },
      provision: async (opts) => ({
        provider: 'remote-test',
        ref: 'sandbox-g1',
        path: '/remote/workspace',
        branch: opts.branch,
        base: { source: 'existing', sha: opts.revision! },
      }),
      release: async () => undefined,
    }
    const execution: BuildExecution = {
      async start(input) {
        startSawCompletion = (await fx.store.getEvents(input.slug)).some(
          (event) => event.type === 'implement.completed' && event.payload.commits.head === head,
        )
        return {
          supervision: 'environment',
          completion: Promise.resolve({ exitCode: 0 }),
          stop: async () => ({ outcome: 'confirmed' }),
          detach: async () => {},
        }
      },
    }
    const baseWire = fx.wire()

    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        once: true,
        wire: () => ({ ...baseWire, workspaces: remote, buildExecution: execution }),
      })
      expect(startSawCompletion).toBe(true)
      expect(publishCalls).toBe(0)
      expect(
        (await fx.store.getEvents(slug)).filter((event) => event.type === 'implement.completed'),
      ).toHaveLength(1)
    } finally {
      await fx.cleanup()
    }
  }, 10_000)

  test.each(['expired-lease', 'launch'] as const)(
    'a forge-rejected finalize PR create escalates once instead of failing the sandbox start (%s)',
    async (path) => {
      const clock = manualClock()
      const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
      const slug = 'remote-rejected-finalize'
      const branch = `ab/${slug}`
      const base = 'a'.repeat(40)
      const head = 'b'.repeat(40)
      fx.forge.seedBranch(branch, head)
      await fx.store.createBuild({ slug, repo: fx.origin, branch })
      await fx.store.append(slug, {
        actor: DISPATCHER,
        type: 'build.created',
        payload: {
          ticket: { source: 'fake', id: 'T-rejected', title: 'rejected finalize' },
          repo: fx.origin,
          baseBranch: 'main',
        },
      })
      await fx.store.append(slug, {
        actor: DISPATCHER,
        type: 'workspace.provisioned',
        payload: {
          provider: 'remote-test',
          ref: 'sandbox-g0',
          path: '/remote/workspace',
          branch,
          base: { source: 'remote', sha: base },
        },
      })
      await fx.store.appendWithArtifacts(
        slug,
        [
          { kind: 'spec', content: '# Spec' },
          { kind: 'plan', content: '# Plan' },
          { kind: 'plan-review', content: 'approved' },
          { kind: 'implement-notes', content: 'implemented' },
          { kind: 'code-review', content: 'approved' },
          { kind: 'pr-description', content: '# Rejected title\n\nBody.\n' },
        ],
        (deposited) => ({
          actor: DISPATCHER,
          type: 'spec.imported',
          payload: {
            artifact: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
            ticket: { source: 'fake', id: 'T-rejected', title: 'rejected finalize' },
          },
        }),
      )
      await fx.store.append(slug, {
        actor: agentActor('plan', 'plan-session'),
        type: 'plan.completed',
        payload: { round: 1, artifact: { kind: 'plan', rev: 0 }, verifySteps: [] },
      })
      await fx.store.append(slug, {
        actor: agentActor('plan-review', 'review-session'),
        type: 'plan-review.verdict',
        payload: {
          round: 1,
          verdict: 'approve',
          findings: [],
          artifact: { kind: 'plan-review', rev: 0 },
        },
      })
      await fx.store.append(slug, {
        actor: KERNEL,
        type: 'implement.started',
        payload: { round: 1 },
      })
      await fx.store.append(slug, {
        actor: DISPATCHER,
        type: 'implement.completed',
        payload: {
          round: 1,
          commits: { base, head },
          artifact: { kind: 'implement-notes', rev: 0 },
        },
      })
      await fx.store.append(slug, {
        actor: KERNEL,
        type: 'code-review.started',
        payload: { round: 1 },
      })
      await fx.store.append(slug, {
        actor: agentActor('code-review', 'code-review-session'),
        type: 'code-review.verdict',
        payload: {
          round: 1,
          verdict: 'approve',
          findings: [],
          artifact: { kind: 'code-review', rev: 0 },
        },
      })
      await fx.store.append(slug, { actor: KERNEL, type: 'finalize.started', payload: {} })
      await fx.store.append(slug, {
        actor: KERNEL,
        type: 'session.started',
        payload: {
          session: 'finalize-session',
          role: 'finalize',
          runner: 'pi',
          phase: 'finalize',
        },
      })
      await fx.store.append(slug, {
        actor: agentActor('finalize', 'finalize-session'),
        type: 'publication.requested',
        payload: {
          operation: 'finalize',
          branch,
          sha: head,
          description: { kind: 'pr-description', rev: 0 },
        },
      })
      await fx.store.append(slug, {
        actor: KERNEL,
        type: 'session.ended',
        payload: {
          session: 'finalize-session',
          outcome: 'reclaimed',
          reclaimedBy: { instance: 'replacement', resumedFromSeq: 0 },
        },
      })
      await fx.store.append(slug, {
        actor: DISPATCHER,
        type: 'execution.started',
        payload: {
          provider: 'remote-test',
          workspaceRef: 'sandbox-g0',
          instance: 'finalize-instance',
          environmentId: 'sandbox-g0',
          sessionId: 'finalize-execution',
        },
      })
      if (path === 'expired-lease') {
        expect(await fx.store.claimLease(slug, 'finalize-instance', 100)).toBe(true)
        clock.advance(101)
      } else {
        // The incident shape: the guest ended normally and the next launch
        // settles the finalize request before starting anything.
        await fx.store.append(slug, {
          actor: DISPATCHER,
          type: 'execution.ended',
          payload: {
            instance: 'finalize-instance',
            workspaceRef: 'sandbox-g0',
            outcome: 'completed',
            exitCode: 0,
          },
        })
      }
      const message = `Validation Failed: No commits between main and ${branch}`
      fx.forge.rejectNextOpenPr(422, message, 'GitHub')

      let starts = 0
      const remote: WorkspaceProvider = {
        name: 'remote-test',
        preservation: async () => ({ outcome: 'preserved', heads: [] }),
        publication: {
          isPublished: async (input) => input.sha === head && input.branch === branch,
          publish: async () => {},
        },
        recovery: {
          fence: async () => ({ outcome: 'confirmed' }),
          reap: async () => ({
            outcome: 'confirmed',
            snapshots: { outcome: 'confirmed', deleted: 0 },
          }),
        },
        provision: async (opts) => ({
          provider: 'remote-test',
          ref: 'sandbox-g1',
          path: '/remote/workspace',
          branch: opts.branch,
          base: { source: 'existing', sha: opts.revision! },
        }),
        release: async () => undefined,
      }
      const execution: BuildExecution = {
        async start() {
          starts += 1
          return {
            supervision: 'environment',
            completion: Promise.resolve({ exitCode: 0 }),
            stop: async () => ({ outcome: 'confirmed' }),
            detach: async () => {},
          }
        },
      }
      const baseWire = fx.wire()
      const dispatchOnce = () =>
        abDispatch({
          targetRepo: fx.checkout,
          env: {},
          exec: spawnExec,
          stdout: () => {},
          stderr: () => {},
          once: true,
          wire: () => ({ ...baseWire, workspaces: remote, buildExecution: execution }),
        })

      try {
        await dispatchOnce()
        clock.advance(60_000)
        await dispatchOnce()
        const events = await fx.store.getEvents(slug)
        const escalations = events.filter((event) => event.type === 'escalation.raised')
        expect(escalations).toHaveLength(1)
        expect(escalations[0]).toMatchObject({
          payload: {
            phase: 'finalize',
            source: 'policy',
            policyCause: 'non-retryable-phase-failure',
            question: expect.stringContaining(
              `GitHub rejected the PR create with HTTP 422: ${message}`,
            ),
          },
        })
        expect(events.filter((event) => event.type === 'infrastructure.failed')).toHaveLength(0)
        expect(
          (await fx.store.getRepoEvents(fx.origin)).filter(
            (event) =>
              event.type === 'dispatcher.runner-settled' &&
              event.payload.slug === slug &&
              event.payload.outcome === 'launch-failed',
          ),
        ).toHaveLength(0)
        expect(events.filter((event) => event.type === 'finalize.completed')).toHaveLength(0)
        expect(starts).toBe(0)
        expect(fx.forge.openPrAttempts).toBe(1)
      } finally {
        await fx.cleanup()
      }
    },
    10_000,
  )

  test('retains the accepted config across deletion and reloads after restoration', async () => {
    const scanClock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, scanClock)
    const stop = new AbortController()
    const out: string[] = []
    const restored = DISPATCH_CONFIG_TOML.replace('readyState = "Ready"', 'readyState = "Queued"')
    let sleeps = 0
    let claimsDuringAbsence: string[] = []
    let reloadsDuringAbsence = -1
    let workspaceRuntimeReadyState: string | undefined
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        signal: stop.signal,
        intervalMs: 1,
        sleep: async () => {
          scanClock.advance(60_000)
          sleeps += 1
          if (sleeps === 1) {
            await unlink(join(fx.checkout, 'autobuild.toml'))
            fx.tickets.add(readyTicket('T-retained-ready', { body: 'not a complete spec' }))
          } else if (sleeps === 2) {
            claimsDuringAbsence = [...fx.tickets.claims]
            reloadsDuringAbsence = (await fx.store.getRepoEvents(fx.origin)).filter(
              (event) => event.type === 'dispatcher.config-reloaded',
            ).length
          } else if (sleeps === 3) {
            await writeFile(join(fx.checkout, 'autobuild.toml'), restored)
            fx.tickets.add(
              readyTicket('T-restored-queued', {
                body: 'not a complete spec',
                state: 'Queued',
              }),
            )
          } else {
            stop.abort()
          }
        },
        wire: () => ({
          ...fx.wire(),
          updateRuntimeReferences: (config) => {
            workspaceRuntimeReadyState = config.tickets.readyState
          },
        }),
      })

      const missingWarnings = fx.err.filter((line) =>
        line.includes('is missing during live reload'),
      )
      expect(missingWarnings).toHaveLength(1)
      expect(missingWarnings[0]).toContain('the last valid configuration snapshot remains active')
      expect(missingWarnings[0]).toContain('restore a valid autobuild.toml to resume live reload')
      expect(claimsDuringAbsence).toEqual(['T-retained-ready'])
      expect(reloadsDuringAbsence).toBe(0)
      expect(fx.tickets.claims).toEqual(['T-retained-ready', 'T-restored-queued'])
      expect(out).toContain('autobuild.toml reloaded (revision 1)')
      expect(workspaceRuntimeReadyState).toBe('Queued')

      const reloads = (await fx.store.getRepoEvents(fx.origin)).filter(
        (event) => event.type === 'dispatcher.config-reloaded',
      )
      expect(reloads).toHaveLength(1)
      expect(reloads[0]?.payload).toMatchObject({
        restartRequired: [],
        effectiveChanged: true,
      })
      const artifact = await fx.store.getRepoArtifact(
        fx.origin,
        reloads[0]!.payload.artifact.kind,
        reloads[0]!.payload.artifact.rev,
      )
      expect(new TextDecoder().decode(artifact?.content)).toBe(restored)
    } finally {
      stop.abort()
      await fx.cleanup()
    }
  }, 30_000)

  test('layers .autobuild/local.toml, rejects committed-only local keys and reloads local edits', async () => {
    const scanClock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, scanClock)
    const stop = new AbortController()
    const localPath = join(fx.checkout, '.autobuild', 'local.toml')
    let sleeps = 0
    try {
      await mkdir(join(fx.checkout, '.autobuild'), { recursive: true })
      await writeFile(localPath, 'capacity = 3\n')
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        signal: stop.signal,
        intervalMs: 1,
        sleep: async () => {
          scanClock.advance(60_000)
          sleeps += 1
          if (sleeps === 1) await writeFile(localPath, 'capacity = 3\n[verify]\nsteps = []\n')
          else if (sleeps === 2)
            await writeFile(localPath, 'capacity = 3\nticketScanIntervalSeconds = 30\n')
          else stop.abort()
        },
        wire: () => fx.wire(),
      })

      const events = await fx.store.getRepoEvents(fx.origin)
      const started = events.find((event) => event.type === 'dispatcher.run-started')!
      const startup = await fx.store.getRepoArtifact(
        fx.origin,
        started.payload.effectiveConfig.kind,
        started.payload.effectiveConfig.rev,
      )
      expect(JSON.parse(new TextDecoder().decode(startup?.content)).capacity).toBe(3)
      expect(startup?.meta.metadata.localOverrides).toEqual({
        file: localPath,
        settings: ['capacity'],
      })

      const rejected = events.filter((event) => event.type === 'dispatcher.config-rejected')
      expect(rejected).toHaveLength(1)
      expect(rejected[0]?.payload.error).toStartWith(
        `${localPath}: verify can only be set in autobuild.toml`,
      )

      const reloads = events.filter((event) => event.type === 'dispatcher.config-reloaded')
      expect(reloads).toHaveLength(1)
      const reloaded = await fx.store.getRepoArtifact(
        fx.origin,
        reloads[0]!.payload.effectiveConfig!.kind,
        reloads[0]!.payload.effectiveConfig!.rev,
      )
      const effective = JSON.parse(new TextDecoder().decode(reloaded?.content))
      expect(effective.ticketScanIntervalSeconds).toBe(30)
      expect(effective.verify.steps).toEqual(['unit'])
      expect(reloaded?.meta.metadata.localOverrides).toEqual({
        file: localPath,
        settings: ['capacity', 'ticketScanIntervalSeconds'],
      })
      const committed = await fx.store.getRepoArtifact(
        fx.origin,
        reloads[0]!.payload.artifact.kind,
        reloads[0]!.payload.artifact.rev,
      )
      expect(new TextDecoder().decode(committed?.content)).toBe(DISPATCH_CONFIG_TOML)
    } finally {
      stop.abort()
      await fx.cleanup()
    }
  }, 30_000)

  test('rejects an invalid save, then adopts and durably records a mixed hot/restart save', async () => {
    const fx = await makeFixture([], happyHandlers())
    const stop = new AbortController()
    const out: string[] = []
    const valid = DISPATCH_CONFIG_TOML.replace('capacity = 1', 'capacity = 2\nforge = "local-git"')
    let sleeps = 0
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        signal: stop.signal,
        intervalMs: 1,
        sleep: async () => {
          sleeps += 1
          if (sleeps === 1) {
            await writeFile(
              join(fx.checkout, 'autobuild.toml'),
              DISPATCH_CONFIG_TOML.replace('capacity = 1', 'capacity = 0'),
            )
          } else if (sleeps === 2) {
            await writeFile(join(fx.checkout, 'autobuild.toml'), valid)
          } else {
            stop.abort()
          }
        },
        wire: fx.wire,
      })

      expect(fx.err.some((line) => line.includes('config reload rejected'))).toBe(true)
      expect(fx.err.some((line) => line.includes('requires dispatch restart for: forge'))).toBe(
        true,
      )
      expect(out).toContain('autobuild.toml reloaded (revision 1)')
      const reloads = (await fx.store.getRepoEvents(fx.origin)).filter(
        (event) => event.type === 'dispatcher.config-reloaded',
      )
      expect(reloads).toHaveLength(1)
      expect(reloads[0]?.payload).toMatchObject({
        restartRequired: ['forge'],
        effectiveChanged: true,
      })
      const artifact = await fx.store.getRepoArtifact(
        fx.origin,
        reloads[0]!.payload.artifact.kind,
        reloads[0]!.payload.artifact.rev,
      )
      expect(new TextDecoder().decode(artifact?.content)).toBe(valid)
    } finally {
      stop.abort()
      await fx.cleanup()
    }
  }, 30_000)

  test('pins a build pipeline to its own branch across a base-branch reload (AUT-366)', async () => {
    const handlers = happyHandlers()
    const implement = handlers.implement!
    let releaseImplement!: () => void
    const implementGate = new Promise<void>((resolve) => {
      releaseImplement = resolve
    })
    let markImplementStarted!: () => void
    const implementStarted = new Promise<void>((resolve) => {
      markImplementStarted = resolve
    })
    handlers.implement = async (cli) => {
      markImplementStarted()
      await implementGate
      return implement(cli)
    }
    const fx = await makeFixture(readyTicket('T-pinned-pipeline'), handlers)
    const stop = new AbortController()
    // The base branch gains an always-on verify step after this build's base
    // was cut — exactly what blocked AUT-366. Its command/script do not exist
    // in the build's branch, so running it would fail verify.
    const baseWithPostgres = DISPATCH_CONFIG_TOML.replace(
      'test = "test -f ok.marker"',
      'test = "test -f ok.marker"\npostgres = "test -f postgres.marker"',
    )
      .replace('steps = ["unit"]', 'steps = ["unit", "postgres"]')
      .replace('stallRounds = 3', 'stallRounds = 7')
      .concat('\n[verify.postgres]\nkind = "check"\ncommand = "postgres"\nalways = true\n')
    let slug: string | undefined
    let sleeps = 0
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        signal: stop.signal,
        intervalMs: 1,
        sleep: async () => {
          sleeps += 1
          if (sleeps === 1) {
            await implementStarted
            slug = (await fx.store.listBuilds())[0]?.slug
            await writeFile(join(fx.checkout, 'autobuild.toml'), baseWithPostgres)
          } else if (sleeps === 2) {
            releaseImplement()
          } else {
            await waitFor(async () => {
              if (slug === undefined) return false
              return (await fx.store.getEvents(slug)).some(
                (event) => event.type === 'finalize.completed',
              )
            }, 10_000)
            stop.abort()
          }
        },
        wire: fx.wire,
      })

      expect(slug).toBeDefined()
      const events = await fx.store.getEvents(slug!)
      expect(events.some((event) => event.type === 'finalize.completed')).toBe(true)
      // The base-branch step never entered this build's verify universe.
      expect(
        events.filter(
          (event) => event.type === 'verify.started' && event.payload.step === 'postgres',
        ),
      ).toHaveLength(0)
      // The artifact records the pinned pipeline source and keeps the pipeline
      // sections the build's own branch carried.
      const artifact = await fx.store.getArtifact(slug!, BUILD_EFFECTIVE_CONFIG_ARTIFACT)
      expect(artifact).not.toBeNull()
      const meta = parseBuildConfigMetadata(artifact!)
      expect(meta.pipelineSource?.ref).toBe('branch-head')
      expect(meta.pipelineSource?.commit).toMatch(/^[0-9a-f]{40}$/)
      // The reload re-deposited (revision advanced) and delivered the
      // deployment-owned policy change...
      expect(meta.revision).toBeGreaterThanOrEqual(1)
      const deposited = parseEffectiveBuildConfig(artifact!)
      expect(deposited.policy.stallRounds).toBe(7)
      // ...while the build-owned pipeline stayed pinned to the build branch.
      expect(deposited.verify.steps).toEqual(['unit'])
      expect(deposited.commands.postgres).toBeUndefined()
    } finally {
      stop.abort()
      await fx.cleanup()
    }
  }, 30_000)

  test('a pipeline-source resolution failure never rewrites a pinned pipeline (AUT-366)', async () => {
    const outcome = await runPipelineFallbackScenario('transient-base-read')
    expect(outcome.finalizeCompleted).toBe(true)
    expect(outcome.postgresVerifyStarts).toBe(0)
    // A transient git failure during resolution degraded to the documented
    // fallback (an unpublished branch or an unreadable legacy base is normal
    // resolution order), which files no diagnostic — but the deposit still
    // kept the build's own pinned pipeline and the recorded source.
    expect(outcome.fallbackObservations).toHaveLength(0)
    expect(outcome.pinned).toBeDefined()
    expect(outcome.pinned?.meta.pipelineSource?.ref).toBe('branch-head')
    expect(outcome.pinned?.meta.pipelineSource?.commit).toMatch(/^[0-9a-f]{40}$/)
    expect(outcome.pinned?.deposited.verify.steps).toEqual(['unit'])
    expect(outcome.pinned?.deposited.commands.postgres).toBeUndefined()
    // The live divergence still reached deployment-owned sections.
    expect(outcome.pinned?.deposited.policy.stallRounds).toBe(7)
  }, 30_000)

  test('an actionable pipeline-source failure keeps the pinned pipeline and files an observation', async () => {
    const outcome = await runPipelineFallbackScenario('branch-source-read')
    expect(outcome.finalizeCompleted).toBe(true)
    expect(outcome.postgresVerifyStarts).toBe(0)
    // The branch resolved but its source could not be read: the deposit kept
    // the last pinned pipeline (never the live base snapshot) and diagnosed
    // the failure on the build's log, naming the degraded deposit.
    expect(outcome.fallbackObservations).toHaveLength(1)
    expect(outcome.fallbackObservations[0]?.summary).toContain('pipeline-source resolution failed')
    expect(outcome.fallbackObservations[0]?.summary).toContain('kept the last pinned pipeline')
    expect(outcome.fallbackObservations[0]?.summary).toContain('branch-source')
    expect(outcome.pinned).toBeDefined()
    expect(outcome.pinned?.meta.pipelineSource?.ref).toBe('branch-head')
    expect(outcome.pinned?.deposited.verify.steps).toEqual(['unit'])
    expect(outcome.pinned?.deposited.commands.postgres).toBeUndefined()
    expect(outcome.pinned?.deposited.policy.stallRounds).toBe(7)
  }, 30_000)

  test('stale-lease polling cannot open competing sessions for one phase attempt', async () => {
    const handlers = happyHandlers()
    const happyCodeReview = handlers['code-review']!
    let releaseFirst!: () => void
    let firstReleased = false
    const firstGate = new Promise<void>((resolve) => {
      releaseFirst = () => {
        if (firstReleased) return
        firstReleased = true
        resolve()
      }
    })
    let markFirstStarted!: () => void
    const firstStarted = new Promise<void>((resolve) => {
      markFirstStarted = resolve
    })
    let reviewTurns = 0
    handlers['code-review'] = async (cli) => {
      reviewTurns += 1
      if (reviewTurns === 1) {
        markFirstStarted()
        await firstGate
        return defaultTurnResult('first review ended without a terminal')
      }
      return happyCodeReview(cli)
    }

    const clock = manualClock()
    const fx = await makeFixture(
      readyTicket('T-session-single-flight'),
      handlers,
      DISPATCH_CONFIG_TOML,
      clock,
    )
    const stop = new AbortController()
    const out: string[] = []
    let sleeps = 0
    let turnsWhileFirstLive = 0
    let sessionsWhileFirstLive = 0
    let attachmentsWhileFirstLive = 0
    let dispatch: Promise<void> | undefined

    try {
      dispatch = abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        signal: stop.signal,
        intervalMs: 1,
        sleep: async () => {
          sleeps += 1
          if (sleeps === 1) {
            // Hold the real code-review turn open, then make its build lease
            // look stale before the next watch tick. The heartbeat uses real
            // time, so this manual-clock jump creates the reported race
            // deterministically without waiting a minute.
            await firstStarted
            clock.advance(61_000)
            return
          }
          if (sleeps === 2) {
            // Permit another full lease-sweep tick over the same stale record.
            return
          }

          const [record] = await fx.store.listBuilds()
          const events = await fx.store.getEvents(record!.slug)
          const ended = new Set(
            events
              .filter((event) => event.type === 'session.ended')
              .map((event) => event.payload.session),
          )
          const liveReviews = events.filter(
            (event) =>
              event.type === 'session.started' &&
              event.payload.phase === 'code-review' &&
              !ended.has(event.payload.session),
          )
          turnsWhileFirstLive = reviewTurns
          sessionsWhileFirstLive = liveReviews.length
          attachmentsWhileFirstLive = events.filter(
            (event) => event.type === 'runner.attached',
          ).length

          // The first session is now confirmed ended without a terminal. The
          // same BuildRunner's bounded retry may start one fresh session; it
          // must happen sequentially, never as a polling-launched competitor.
          releaseFirst()
          await waitFor(
            async () =>
              (await fx.store.getEvents(record!.slug)).some(
                (event) => event.type === 'finalize.completed',
              ),
            10_000,
          )
          stop.abort()
        },
        wire: fx.wire,
      })
      await dispatch

      expect(sleeps).toBe(3)
      expect(turnsWhileFirstLive).toBe(1)
      expect(sessionsWhileFirstLive).toBe(1)
      expect(attachmentsWhileFirstLive).toBe(1)

      const [record] = await fx.store.listBuilds()
      const events = await fx.store.getEvents(record!.slug)
      const reviewSessionIds = new Set(
        events.flatMap((event) =>
          event.type === 'session.started' && event.payload.phase === 'code-review'
            ? [event.payload.session]
            : [],
        ),
      )
      const reviewStarts = events.filter(
        (event) => event.type === 'session.started' && event.payload.phase === 'code-review',
      )
      const reviewEnds = events.filter(
        (event) => event.type === 'session.ended' && reviewSessionIds.has(event.payload.session),
      )
      const reviewFailures = events.filter(
        (event) =>
          event.type === 'phase.failed' &&
          event.payload.phase === 'code-review' &&
          event.payload.round === 1,
      )
      const verdicts = events.filter((event) => event.type === 'code-review.verdict')

      expect(reviewStarts).toHaveLength(2)
      expect(reviewEnds).toHaveLength(2)
      expect(reviewFailures).toHaveLength(1)
      expect(verdicts).toHaveLength(1)
      expect(reviewEnds[0]!.seq).toBeLessThan(reviewStarts[1]!.seq)
      expect(events.filter((event) => event.type === 'runner.attached')).toHaveLength(1)
      // Suppressed sweeps are no-ops, not inflated observability counters;
      // one successful verdict also means there was no D5 terminal race.
      expect(out.some((line) => line.includes('swept='))).toBe(false)
      expect(fx.cliErrors).toEqual([])
      expect(fx.err).toEqual([])
    } finally {
      releaseFirst()
      stop.abort()
      await dispatch?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('a launch preflight failure releases the slug for a later sweep', async () => {
    const fx = await makeFixture(readyTicket('T-launch-preflight-retry'), happyHandlers())
    const originalGetBuild = fx.store.getBuild.bind(fx.store)
    let failedPreflight = false
    fx.store.getBuild = async (slug) => {
      const record = await originalGetBuild(slug)
      // uniqueSlug probes before createBuild and sees null. Fail only the first
      // post-provision lookup inside DispatchLoop.launchRunner.
      if (record !== null && !failedPreflight) {
        failedPreflight = true
        throw new Error('scripted launch preflight failure')
      }
      return record
    }

    const stop = new AbortController()
    const err: string[] = []
    let sleeps = 0
    let dispatch: Promise<void> | undefined
    try {
      dispatch = abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => err.push(line),
        signal: stop.signal,
        intervalMs: 1,
        sleep: async () => {
          sleeps += 1
          if (sleeps === 1) return
          const [record] = await fx.store.listBuilds()
          await waitFor(
            async () =>
              (await fx.store.getEvents(record!.slug)).some(
                (event) => event.type === 'finalize.completed',
              ),
            10_000,
          )
          stop.abort()
        },
        wire: fx.wire,
      })
      await dispatch

      expect(failedPreflight).toBe(true)
      expect(sleeps).toBe(2)
      expect(err).toEqual(['build add-rate-limiting runner failed: child exited 1'])
      const [record] = await fx.store.listBuilds()
      const events = await fx.store.getEvents(record!.slug)
      expect(events.filter((event) => event.type === 'dispatch.failed')).toHaveLength(0)
      expect(events.filter((event) => event.type === 'runner.attached')).toHaveLength(1)
      expect((await fx.store.getBuild(record!.slug))?.lease).toBeUndefined()
      expect(fx.cliErrors).toEqual([])
    } finally {
      stop.abort()
      await dispatch?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)
})

async function seedOpenHarvest(
  fx: Fixture,
  run: string,
  observationId: string,
  summary: string,
): Promise<void> {
  await fx.store.ensureRepo(fx.origin)
  const packet = {
    repo: fx.origin,
    run,
    observations: [
      {
        occurrence: { build: 'observation-source', seq: 1 },
        id: observationId,
        kind: 'latent-bug' as const,
        summary,
        ts: '2026-07-15T12:00:00.000Z',
      },
    ],
    ledger: [],
  }
  await fx.store.appendRepoWithArtifacts(
    fx.origin,
    [{ kind: 'harvest-scan', content: JSON.stringify(packet) }],
    (deposited) => ({
      actor: KERNEL,
      type: 'harvest.started',
      payload: {
        run,
        observations: [{ build: 'observation-source', seq: 1 }],
        scan: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
      },
    }),
  )
}

describe('abDispatch watch harvest coordination', () => {
  test('shutdown waits for harvest cleanup and atomic suspension before releasing the repository', async () => {
    const fx = await makeFixture(
      [],
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('stallRounds = 3', 'stallRounds = 3\nharvestThreshold = 1'),
    )
    const entered = deferred(),
      cleanupEntered = deferred(),
      cleanupGate = deferred(),
      persistenceEntered = deferred(),
      persistenceGate = deferred()
    const stop = new AbortController()
    const agents = new ScriptedAgentRunner({
      nativeState: new Map(),
      script: async ({ opts }) => {
        entered.resolve()
        await new Promise<void>((resolve) =>
          opts.signal!.addEventListener('abort', () => resolve(), { once: true }),
        )
        return defaultTurnResult('interrupted')
      },
    })
    const end = agents.end.bind(agents)
    agents.end = async (session) => {
      cleanupEntered.resolve()
      await cleanupGate.promise
      return end(session)
    }
    const append = fx.store.appendRepoWithArtifacts.bind(fx.store)
    fx.store.appendRepoWithArtifacts = async (...args) => {
      if (
        stop.signal.aborted &&
        args[1].some((artifact) => artifact.kind === 'harvest-transcript')
      ) {
        persistenceEntered.resolve()
        await persistenceGate.promise
      }
      return append(...args)
    }
    let settled = false
    let dispatch: Promise<void> | undefined
    try {
      await seedOpenHarvest(
        fx,
        'h_stop_barriers',
        'obs-stop-barriers',
        'suspension is a durable boundary',
      )
      dispatch = abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        signal: stop.signal,
        intervalMs: 1,
        sleep: async () => {
          await entered.promise
          stop.abort()
        },
        wire: () => ({
          ...fx.wire(),
          runtimes: {
            claude: { runner: agents, servesModels: [] },
            scripted: { runner: agents, servesModels: [] },
          },
        }),
      }).then(() => {
        settled = true
      })
      await cleanupEntered.promise
      expect(settled).toBe(false)
      expect((await fx.store.getRepo(fx.origin))?.lease).toBeDefined()
      cleanupGate.resolve()
      await persistenceEntered.promise
      expect(settled).toBe(false)
      expect((await fx.store.getRepo(fx.origin))?.lease).toBeDefined()
      expect(
        (await fx.store.getRepoEvents(fx.origin)).some(
          (e) => e.type === 'harvest.session.suspended',
        ),
      ).toBe(false)
      persistenceGate.resolve()
      await dispatch
      const events = await fx.store.getRepoEvents(fx.origin)
      expect(events.some((e) => e.type === 'harvest.session.suspended')).toBe(true)
      expect(
        events.some(
          (e) => e.type === 'harvest.failed' || e.type === 'dispatcher.harvest-runner-failed',
        ),
      ).toBe(false)
      expect((await fx.store.getRepo(fx.origin))?.lease).toBeUndefined()
      expect(fx.err).toEqual([])
    } finally {
      stop.abort()
      cleanupGate.resolve()
      persistenceGate.resolve()
      await dispatch?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('long harvest work permits ticks and SIGINT durably suspends it', async () => {
    const fx = await makeFixture(
      [],
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('stallRounds = 3', 'stallRounds = 3\nharvestThreshold = 1'),
    )
    let releaseTurn!: () => void
    const turnGate = new Promise<void>((resolve) => {
      releaseTurn = resolve
    })
    let markStarted!: () => void
    const agentStarted = new Promise<void>((resolve) => {
      markStarted = resolve
    })
    let turnReleased = false
    const blockingAgents = new ScriptedAgentRunner({
      script: async () => {
        markStarted()
        await turnGate
        return defaultTurnResult('released without terminal')
      },
    })
    const run = 'h_watch_responsive'
    const stop = new AbortController()
    const out: string[] = []
    let sleeps = 0

    try {
      await seedOpenHarvest(
        fx,
        run,
        'obs-watch-responsive',
        'a long harvest must not stop the outer loop',
      )

      const dispatch = abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        signal: stop.signal,
        intervalMs: 1,
        sleep: async () => {
          sleeps += 1
          if (sleeps === 1) {
            await agentStarted
          } else {
            stop.abort()
          }
        },
        wire: () => ({
          ...fx.wire(),
          runtimes: {
            claude: { runner: blockingAgents, servesModels: [] },
            scripted: { runner: blockingAgents, servesModels: [] },
          },
        }),
      })

      let timeout: ReturnType<typeof setTimeout> | undefined
      try {
        await Promise.race([
          dispatch,
          new Promise<never>((_, reject) => {
            timeout = setTimeout(
              () => reject(new Error('dispatch stayed blocked on harvest')),
              1_000,
            )
          }),
        ])
      } finally {
        if (timeout !== undefined) clearTimeout(timeout)
      }
      expect(turnReleased).toBe(false)
      expect(sleeps).toBe(2)
      expect(blockingAgents.sessions.size).toBe(1)
      expect(out).toContain('ab dispatch stopped')

      turnReleased = true
      releaseTurn()
      await waitFor(async () =>
        (await fx.store.getRepoEvents(fx.origin)).some(
          (event) => event.type === 'harvest.session.suspended',
        ),
      )
      expect(
        (await fx.store.getRepoEvents(fx.origin)).some((event) => event.type === 'harvest.failed'),
      ).toBe(false)
      await waitFor(async () => (await fx.store.getRepo(fx.origin))?.lease === undefined)
      expect(fx.err).toEqual([])
    } finally {
      if (!turnReleased) releaseTurn()
      await fx.cleanup()
    }
  }, 30_000)

  test('retains settled Harvest counters when tick completion publication fails', async () => {
    const fx = await makeFixture(
      [],
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('stallRounds = 3', 'stallRounds = 3\nharvestThreshold = 1'),
    )
    const firstTurnGate = deferred()
    const firstAgentStarted = deferred()
    const publicationGate = deferred()
    const publicationStarted = deferred()
    const secondLeaseGate = deferred()
    const secondLeaseStarted = deferred()
    const agents = new ScriptedAgentRunner({
      script: async () => {
        firstAgentStarted.resolve()
        await firstTurnGate.promise
        return defaultTurnResult('released without terminal')
      },
    })
    const run = 'h_watch_publish_failure'
    const kernelRun = 'harvest-publish-failure-accounting'
    const stop = new AbortController()
    const out: string[] = []
    const standingDiagnostic = 'retained ticket-source diagnostic'
    let sleeps = 0
    let repoHeartbeats = 0
    let rejectedPayload:
      | Extract<RepositoryEvent, { type: 'dispatcher.tick-completed' }>['payload']
      | undefined
    let dispatch: Promise<void> | undefined

    const originalListReady = fx.tickets.listReady.bind(fx.tickets)
    fx.tickets.listReady = async (criteria) => ({
      ...(await originalListReady(criteria)),
      diagnostics: [standingDiagnostic],
    })

    const originalHeartbeatRepo = fx.store.heartbeatRepo.bind(fx.store)
    fx.store.heartbeatRepo = async (...args) => {
      repoHeartbeats += 1
      if (repoHeartbeats === 2) {
        // The second heartbeat belongs to the resumed run's replacement; the
        // adopting runner no longer claims its own lease, so the publication
        // race is injected at its liveness boundary instead.
        secondLeaseStarted.resolve()
        await secondLeaseGate.promise
        throw new Error('injected Harvest lease publication-race failure')
      }
      return originalHeartbeatRepo(...args)
    }

    const originalFinishRepoTick = fx.store.finishRepoTick.bind(fx.store)
    fx.store.finishRepoTick = async (repo, holder, completion, events) => {
      for (const event of events) await intercept(event)
      return originalFinishRepoTick(repo, holder, completion, events)
    }
    const intercept = async (event: import('../events/repository').RepositoryEventWrite) => {
      if (event.type === 'dispatcher.tick-completed') {
        // RepositoryEventWrite omits envelope fields from the catalog union as
        // a whole, so its `type` does not preserve payload discrimination.
        const payload = event.payload as Extract<
          RepositoryEvent,
          { type: 'dispatcher.tick-completed' }
        >['payload']
        if (
          rejectedPayload === undefined &&
          payload.run === kernelRun &&
          payload.counters.harvestResumed === 1 &&
          payload.counters.harvestFailed === 1
        ) {
          rejectedPayload = payload
          publicationStarted.resolve()
          await publicationGate.promise
          throw new Error('injected dispatcher.tick-completed rejection')
        }
      }
    }

    try {
      await seedOpenHarvest(
        fx,
        run,
        'obs-watch-publish-failure',
        'Harvest accounting must survive rejected status publication',
      )

      dispatch = abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        signal: stop.signal,
        intervalMs: 1,
        sleep: async () => {
          sleeps += 1
          if (sleeps === 1) {
            // The first operational completion is already durable. Settle the
            // resumed run before the next tick snapshots pending counters.
            await firstAgentStarted.promise
            firstTurnGate.resolve()
            await waitFor(() => out.includes(`harvest ${run} failed`))
            return
          }
          if (sleeps === 2) return
          stop.abort()
        },
        kernelRunId: kernelRun,
        wire: () => ({
          ...fx.wire(),
          runtimes: {
            claude: { runner: agents, servesModels: [] },
            scripted: { runner: agents, servesModels: [] },
          },
        }),
      })

      await Promise.all([publicationStarted.promise, secondLeaseStarted.promise])
      // This failure settles after publishTickReport has captured its snapshot,
      // while that snapshot's durable append is still in flight.
      secondLeaseGate.resolve()
      await waitFor(async () =>
        (await fx.store.getRepoEvents(fx.origin)).some(
          (event) =>
            event.type === 'dispatcher.harvest-runner-failed' && event.payload.run === kernelRun,
        ),
      )
      publicationGate.resolve()
      await dispatch

      expect(rejectedPayload).toMatchObject({
        run: kernelRun,
        queued: 0,
        janitorDiagnostics: [],
        ticketDiagnostics: [standingDiagnostic],
        dependencyDiagnostics: [],
        counters: { invalidTickets: 1, harvestResumed: 1, harvestFailed: 1 },
      })
      expect(rejectedPayload).not.toHaveProperty('observations')

      const events = await fx.store.getRepoEvents(fx.origin)
      const ticks = events.filter(
        (event): event is Extract<RepositoryEvent, { type: 'dispatcher.tick-completed' }> =>
          event.type === 'dispatcher.tick-completed' && event.payload.run === kernelRun,
      )
      expect(
        events.filter(
          (event) => event.type === 'dispatcher.tick-started' && event.payload.run === kernelRun,
        ),
      ).toHaveLength(3)
      expect(
        events.filter(
          (event) => event.type === 'dispatcher.tick-failed' && event.payload.run === kernelRun,
        ),
      ).toHaveLength(1)
      // The rejected second tick has no substitute completion. The next tick
      // publishes both its retained snapshot and the concurrent arrival once.
      expect(ticks).toHaveLength(2)
      expect(ticks[0]!.payload.counters).toMatchObject({
        harvestStarted: 0,
        harvestResumed: 0,
        harvestCompleted: 0,
        harvestEscalated: 0,
        harvestFailed: 0,
      })
      expect(ticks[1]!.payload).toMatchObject({
        run: kernelRun,
        queued: 0,
        janitorDiagnostics: [],
        ticketDiagnostics: [standingDiagnostic],
        dependencyDiagnostics: [],
        counters: {
          invalidTickets: 1,
          harvestStarted: 0,
          harvestResumed: 1,
          harvestCompleted: 0,
          harvestEscalated: 0,
          harvestFailed: 2,
        },
      })
      expect(ticks[1]!.payload).not.toHaveProperty('observations')
      expect(
        ticks.reduce(
          (totals, event) => ({
            resumed: totals.resumed + event.payload.counters.harvestResumed,
            failed: totals.failed + event.payload.counters.harvestFailed,
          }),
          { resumed: 0, failed: 0 },
        ),
      ).toEqual({ resumed: 1, failed: 2 })
      expect(fx.err).toEqual([
        standingDiagnostic,
        'harvest runner failed: injected Harvest lease publication-race failure',
        expect.stringContaining('tick failed: injected dispatcher.tick-completed rejection'),
        standingDiagnostic,
      ])
      expect(fx.cliErrors).toEqual([])
    } finally {
      firstTurnGate.resolve()
      secondLeaseGate.resolve()
      publicationGate.resolve()
      stop.abort()
      await dispatch?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('publishes a Harvest result that settles at the watch shutdown boundary', async () => {
    const fx = await makeFixture(
      [],
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('stallRounds = 3', 'stallRounds = 3\nharvestThreshold = 1'),
    )
    let releaseTurn!: () => void
    const turnGate = new Promise<void>((resolve) => {
      releaseTurn = resolve
    })
    let markStarted!: () => void
    const agentStarted = new Promise<void>((resolve) => {
      markStarted = resolve
    })
    const blockingAgents = new ScriptedAgentRunner({
      script: async () => {
        markStarted()
        await turnGate
        return defaultTurnResult('released without terminal')
      },
    })
    const run = 'h_watch_shutdown'
    const stop = new AbortController()
    const out: string[] = []
    let sleeps = 0

    try {
      await seedOpenHarvest(
        fx,
        run,
        'obs-watch-shutdown',
        'a settled shutdown result must reach dispatcher accounting',
      )
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        signal: stop.signal,
        intervalMs: 1,
        sleep: async () => {
          sleeps += 1
          if (sleeps === 1) {
            await agentStarted
            return
          }
          releaseTurn()
          await waitFor(() => out.includes(`harvest ${run} failed`))
          stop.abort()
        },
        kernelRunId: 'harvest-shutdown-accounting',
        wire: () => ({
          ...fx.wire(),
          runtimes: {
            claude: { runner: blockingAgents, servesModels: [] },
            scripted: { runner: blockingAgents, servesModels: [] },
          },
        }),
      })

      const events = await fx.store.getRepoEvents(fx.origin)
      const ticks = events.filter(
        (event): event is Extract<RepositoryEvent, { type: 'dispatcher.tick-completed' }> =>
          event.type === 'dispatcher.tick-completed' &&
          event.payload.run === 'harvest-shutdown-accounting',
      )
      const starts = events.filter(
        (event) =>
          event.type === 'dispatcher.tick-started' &&
          event.payload.run === 'harvest-shutdown-accounting',
      )
      expect(ticks).toHaveLength(starts.length + 1)
      expect(ticks.at(-1)!.payload.counters).toMatchObject({
        harvestResumed: 1,
        harvestFailed: 1,
      })
      expect(out).toContain('tick: harvestResumed=1 harvestFailed=1')
      expect(fx.err).toEqual([])
    } finally {
      releaseTurn()
      stop.abort()
      await fx.cleanup()
    }
  }, 30_000)
})

/** Test convenience names map to the raw normalized events production emits.
 * Command letters remain printable text at the terminal seam. */
type FakeInputKey =
  | 'up'
  | 'down'
  | 'left'
  | 'right'
  | 'home'
  | 'end'
  | 'auto-merge'
  | 'hold'
  | 'land'
  | 'intake'
  | 'pause'
  | 'resume'
  | 'harvest-gate'
  | 'letter-d'
  | 'letter-a'
  | 'interrupt'
  | 'enter'
  | 'newline'
  | 'backspace'
  | 'escape'

function controlHistory(events: Awaited<ReturnType<BuildStore['getEvents']>>) {
  return events.filter(
    (event) =>
      ![
        'target.distance',
        'landing.native-applied',
        'landing.native-enable-started',
        'landing.decided',
        'landing.command-acknowledged',
      ].includes(event.type),
  )
}

function fakeInputEvent(key: FakeInputKey): TerminalInputEvent {
  switch (key) {
    case 'auto-merge':
      return { type: 'text', text: 'm' }
    case 'hold':
      return { type: 'text', text: 'o' }
    case 'land':
      return { type: 'text', text: 'l' }
    case 'intake':
      return { type: 'text', text: 'i' }
    case 'pause':
      return { type: 'text', text: 'p' }
    case 'resume':
      return { type: 'text', text: 'r' }
    case 'harvest-gate':
      return { type: 'text', text: 'h' }
    case 'letter-d':
      return { type: 'text', text: 'd' }
    case 'letter-a':
      return { type: 'text', text: 'a' }
    default:
      return { type: key }
  }
}

/** A TerminalInput that records lifecycle and can send text/editing events. */
function fakeInput(
  initial: FakeInputKey[] = [],
  onCleanup: () => void = () => {},
): TerminalInput & {
  press: (key: FakeInputKey) => void
  text: (text: string) => void
  paste: (text: string) => void
  listening: () => void
  keyboardFlags: (flags: number) => void
  deviceAttributes: () => void
  starts: number
  cleanups: number
} {
  let onInput: ((input: TerminalInputEvent) => void) | undefined
  let inputHooks: TerminalInputHooks | undefined
  const input = {
    starts: 0,
    cleanups: 0,
    start(handler: (event: TerminalInputEvent) => void, hooks?: TerminalInputHooks): () => void {
      input.starts += 1
      onInput = handler
      inputHooks = hooks
      for (const key of initial) handler(fakeInputEvent(key))
      let cleaned = false
      return () => {
        if (cleaned) return
        cleaned = true
        input.cleanups += 1
        onInput = undefined
        inputHooks = undefined
        onCleanup()
      }
    },
    press(key: FakeInputKey): void {
      onInput?.(fakeInputEvent(key))
    },
    text(text: string): void {
      onInput?.({ type: 'text', text })
    },
    /** One bracketed paste, exactly as the terminal seam delivers it: whole,
     * with its line structure, and never split into keystrokes. */
    paste(text: string): void {
      onInput?.({ type: 'paste', text })
    },
    listening(): void {
      inputHooks?.onListening?.()
    },
    keyboardFlags(flags: number): void {
      inputHooks?.onKeyboardFlags?.(flags)
    },
    deviceAttributes(): void {
      inputHooks?.onDeviceAttributes?.()
    },
  }
  return input
}

function deferred(): {
  promise: Promise<void>
  resolve: () => void
  reject: (error: unknown) => void
} {
  let resolve!: () => void
  let reject!: (error: unknown) => void
  const promise = new Promise<void>((res, rej) => {
    resolve = res
    reject = rej
  })
  return { promise, resolve, reject }
}

async function waitFor(
  predicate: () => boolean | Promise<boolean>,
  timeoutMs = 6_000,
): Promise<void> {
  const end = Date.now() + timeoutMs
  while (!(await predicate())) {
    if (Date.now() >= end) throw new Error('timed out waiting for condition')
    await new Promise((resolve) => setTimeout(resolve, 5))
  }
}

function fakeTerminal(
  interactive = true,
  size: { columns?: number; rows?: number } = {},
): TerminalOut & { frames: string[]; all: () => string } {
  const frames: string[] = []
  const write = (chunk: string): void => {
    frames.push(chunk)
  }
  return {
    frames,
    all: () => frames.join(''),
    write,
    modes: createTerminalModeController(write),
    columns: size.columns ?? 120,
    rows: size.rows ?? 40,
    interactive,
  }
}

class ManualUpgradeScheduler implements UpgradeNoticeScheduler {
  cadenceCallbacks: Array<() => void> = []
  activeCadence = true

  interval(callback: () => void): UpgradeNoticeTimer {
    this.cadenceCallbacks.push(callback)
    return { clear: () => (this.activeCadence = false), unref: () => {} }
  }

  timeout(): UpgradeNoticeTimer {
    return { clear: () => {}, unref: () => {} }
  }

  cadence(): void {
    if (this.activeCadence) for (const callback of this.cadenceCallbacks) callback()
  }
}

function latestDashboardFrame(term: { frames: string[] }): string {
  return stripAnsi(
    [...term.frames].reverse().find((frame) => stripAnsi(frame).includes('Autobuild')) ?? '',
  )
}

/** The repository-setting facts a dashboard action durably wrote, in journal
 * order — `[type, payload]` pairs, so both the values and their ORDER are
 * assertable. Order matters: the pause fact is the quiescence boundary and must
 * precede intake (src/cli/bulk-control.ts). Run-boundary and tick facts the
 * loop now journals unconditionally are excluded — the setting-write path is
 * what this helper is for. */
function settingWritesFilter(type: RepositoryEvent['type']): boolean {
  return (
    type === 'dispatcher.pause-set' ||
    type === 'dispatcher.intake-set' ||
    type === 'dispatcher.auto-merge-default-set'
  )
}

async function settingWrites(
  store: BuildStore,
  repo: string,
): Promise<[string, { enabled: boolean }][]> {
  return (await store.getRepoEvents(repo))
    .filter((event) => settingWritesFilter(event.type))
    .map((event) => [event.type, event.payload as { enabled: boolean }])
}

function latestPaintedFrame(term: { frames: string[] }): string {
  return stripAnsi([...term.frames].reverse().find((frame) => frame.includes('\n')) ?? '')
}

/** The longest run of consecutive painted lines the region wrote — i.e. the
 * tallest frame the terminal had to display. */
function tallestFrame(term: { frames: string[] }): number {
  return Math.max(
    0,
    ...term.frames
      .filter((chunk) => chunk.includes('\n'))
      .map((chunk) => chunk.split('\n').length - 1),
  )
}

describe('abDispatch interactive upgrade notice', () => {
  test('checks at startup and on the cadence, retains the dedicated notice across polls, and stays silent', async () => {
    const fx = await makeFixture([], happyHandlers())
    const term = fakeTerminal()
    const stop = new AbortController()
    const scheduler = new ManualUpgradeScheduler()
    let probes = 0
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {
          throw new Error('interactive release checks must not write stdout')
        },
        stderr: () => {
          throw new Error('interactive release checks must not write stderr')
        },
        signal: stop.signal,
        intervalMs: 1,
        sleep: async () => {
          // The startup check finds nothing; the next cadence finds the
          // release without a restart.
          await waitFor(() => probes === 1)
          expect(latestDashboardFrame(term)).not.toContain('run ab upgrade')
          scheduler.cadence()
          await waitFor(() => latestDashboardFrame(term).includes('run ab upgrade'))
          await new Promise((resolve) => setTimeout(resolve, 20))
          stop.abort()
        },
        wire: fx.wire,
        terminal: term,
        kernelRunId: 'upgrade-run',
        upgradeNoticeScheduler: scheduler,
        availableReleaseProbe: async () => {
          probes += 1
          return probes === 1 ? undefined : '9.1.0'
        },
      })

      expect(probes).toBe(2)
      expect(
        (await fx.store.getRepoEvents(fx.origin)).some(
          (event) =>
            event.type === 'dispatcher.upgrade-available' &&
            event.payload.run === 'upgrade-run' &&
            event.payload.version === '9.1.0',
        ),
      ).toBe(true)
      const frame = latestDashboardFrame(term)
      expect(frame).toContain('Autobuild v9.1.0 is available — run ab upgrade')
      expect(frame).toContain('no active builds')
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('plain, non-interactive, and once dispatch never invoke the probe', async () => {
    const fx = await makeFixture([], happyHandlers())
    let probes = 0
    const probe = async (): Promise<string | undefined> => {
      probes += 1
      return '9.3.0'
    }
    try {
      for (const mode of ['plain', 'noninteractive'] as const) {
        const stop = new AbortController()
        await abDispatch({
          targetRepo: fx.checkout,
          env: {},
          exec: spawnExec,
          stdout: () => {},
          stderr: () => {},
          signal: stop.signal,
          sleep: async () => stop.abort(),
          wire: fx.wire,
          terminal: fakeTerminal(mode !== 'noninteractive'),
          ...(mode === 'plain' ? { plain: true } : {}),
          availableReleaseProbe: probe,
        })
      }
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        once: true,
        wire: fx.wire,
        terminal: fakeTerminal(),
        availableReleaseProbe: probe,
      })
      expect(probes).toBe(0)
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('a hanging probe is aborted without delaying interactive shutdown', async () => {
    const fx = await makeFixture([], happyHandlers())
    const stop = new AbortController()
    let probeSignal: AbortSignal | undefined
    try {
      await Promise.race([
        abDispatch({
          targetRepo: fx.checkout,
          env: {},
          exec: spawnExec,
          stdout: () => {},
          stderr: () => {},
          signal: stop.signal,
          sleep: async () => stop.abort(),
          wire: fx.wire,
          terminal: fakeTerminal(),
          availableReleaseProbe: (signal) => {
            probeSignal = signal
            return new Promise<string | undefined>(() => {})
          },
        }),
        new Promise<never>((_, reject) =>
          setTimeout(() => reject(new Error('dispatch shutdown waited for release probe')), 2_000),
        ),
      ])
      expect(probeSignal?.aborted).toBe(true)
    } finally {
      await fx.cleanup()
    }
  }, 30_000)
})

describe('abDispatch --once with an interactive terminal', () => {
  // The existing tests above pass an opts object with NO terminal, and they
  // pass unchanged — that is the regression proof for "absent terminal ⇒
  // non-interactive ⇒ plain ⇒ today's exact behavior". These add the
  // interactive path on top.

  test('paints a dashboard frame naming the build and its progress', async () => {
    const fx = await makeFixture(readyTicket('T-tty'), happyHandlers())
    const term = fakeTerminal()
    const out: string[] = []
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
        terminal: term,
      })

      const builds = await fx.store.listBuilds()
      const slug = builds[0]!.slug
      const painted = term.all()
      const header = latestDashboardFrame(term).split('\n')[0]!
      const firstPaintOrigin = term.frames.indexOf('\x1b[2J\x1b[1;1H')
      expect(firstPaintOrigin).toBeGreaterThanOrEqual(0)
      expect(stripAnsi(term.frames[firstPaintOrigin + 1] ?? '').split('\n')[0]).toContain(
        'Autobuild',
      )
      expect(header).toContain('queue 0 | active 1')
      expect(header).not.toMatch(/\bonce\b/)
      expect(painted).toContain(slug)
      // A progress row, with the pipeline in it.
      expect(painted).toContain('plan')
      expect(painted).toMatch(/\[[x> ]\]/)
      // The cursor is always restored, however the pass ends.
      expect(painted).toContain('\x1b[?25h')
      // Startup stays in-frame: routine notices never reach stdout or stderr,
      // and the line-oriented banners are not painted either.
      expect(out).toEqual([])
      expect(fx.err).toEqual([])
      const plainPainted = stripAnsi(painted)
      expect(plainPainted).toContain(`build ${slug} parked`)
      expect(plainPainted).not.toContain('tick:')
      expect(plainPainted).not.toContain(`one pass over ${fx.checkout}`)
      expect(plainPainted).not.toContain('Ctrl-C to stop')
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  // Reply variants (partial, device attributes) are protocol cases in keyboard.test.ts.
  test('negotiates keyboard mode around the alternate screen', async () => {
    const fx = await makeFixture([], happyHandlers())
    const base = fakeTerminal()
    let hooks: TerminalInputHooks | undefined
    let cleanup = 0
    const input: TerminalInput = {
      start: (_handler, nextHooks) => {
        hooks = nextHooks
        // The query is unlocked by the real input seam, not dashboard paint.
        expect(base.all()).not.toContain('\x1b[?u')
        hooks?.onListening?.()
        hooks?.onKeyboardFlags?.(0)
        return () => {
          cleanup += 1
        }
      },
    }
    const write = (chunk: string): void => {
      base.write(chunk)
      if (chunk === '\x1b[?u\x1b[c') {
        queueMicrotask(() => hooks?.onKeyboardFlags?.(29))
      }
    }
    const terminal: TerminalOut & { frames: string[]; all: () => string } = {
      ...base,
      write,
      modes: createTerminalModeController(write),
    }
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
        terminal,
        input,
      })

      const writes = base.frames
      expect(cleanup).toBe(1)
      expect(writes.filter((chunk) => chunk === '\x1b[?u')).toHaveLength(1)
      expect(writes.filter((chunk) => chunk === '\x1b[>29u')).toHaveLength(1)
      expect(writes.filter((chunk) => chunk === '\x1b[?u\x1b[c')).toHaveLength(1)
      expect(writes.filter((chunk) => chunk === '\x1b[<1u')).toHaveLength(1)
      expect(writes.indexOf('\x1b[?u')).toBeLessThan(writes.indexOf('\x1b[?1049h'))
      expect(writes.indexOf('\x1b[?1049h')).toBeLessThan(writes.indexOf('\x1b[>29u'))
      expect(writes.indexOf('\x1b[<1u')).toBeLessThan(writes.indexOf('\x1b[?1049l'))
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('shows configured capacity and an unknown triage count for queued/non-row work and a paused gate', async () => {
    const config = DISPATCH_CONFIG_TOML.replace('capacity = 1', 'capacity = 5').replace(
      'stallRounds = 3',
      'stallRounds = 3\nharvestThreshold = 7\nharvestMaxDrift = 1',
    )
    const fx = await makeFixture([], happyHandlers(), config, steppingClock())
    const source = 'pressure-source'
    const firstTerminal = fakeTerminal()
    try {
      await fx.store.createBuild({ slug: source, repo: fx.origin })
      for (let index = 1; index <= 5; index += 1) {
        await fx.store.append(source, {
          actor: agentActor('implement', `s_pressure_${index}`),
          type: 'observation.recorded',
          payload: {
            id: `obs-pressure-${index}`,
            kind: 'followup',
            summary: `pending observation ${index}`,
          },
        })
      }
      await fx.store.createBuild({ slug: 'pressure-merged', repo: fx.origin })
      await fx.store.append('pressure-merged', {
        actor: DISPATCHER,
        type: 'pr.merged',
        payload: { sha: 'pressure-merged-sha' },
      })
      await fx.store.append('pressure-merged', {
        actor: DISPATCHER,
        type: 'build.completed',
        payload: { outcome: 'merged' },
      })
      await fx.store.ensureRepo(fx.origin)
      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.paused',
        payload: {},
      })

      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
        terminal: firstTerminal,
      })

      const firstFrame = latestDashboardFrame(firstTerminal)
      // The fake ticket source cannot enumerate states: unknown, never zero.
      expect(firstFrame).toContain('triage – | queue 0 | active 1/5')
      expect(firstFrame).not.toContain('observations')
      // Pending observations still feed Harvest; the header no longer shows them.
      expect(await sampleUnclaimedObservationCount(fx.store, fx.origin)).toBe(5)
      expect(firstFrame).not.toMatch(/\bdrift\b/i)
      expect(firstFrame).toContain('harvest OFF')
      expect(firstFrame).toContain('pressure-source')
      expect(firstFrame).toContain('STARTING')
      expect(firstFrame).toContain('dispatch initialization pending')

      const run = 'h_pressure_claimed'
      const scan = await scanUnclaimedObservations(fx.store, fx.origin)
      const packet = await makeHarvestScanPacket({
        store: fx.store,
        tickets: fx.tickets,
        repo: fx.origin,
        run,
        observations: scan.observations,
        state: scan.state,
      })
      await fx.store.appendRepoWithArtifacts(
        fx.origin,
        [{ kind: 'harvest-scan', content: JSON.stringify(packet) }],
        (deposited) => ({
          actor: KERNEL,
          type: 'harvest.started',
          payload: {
            run,
            observations: scan.observations.map((item) => item.occurrence),
            scan: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
          },
        }),
      )

      const claimedTerminal = fakeTerminal()
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
        terminal: claimedTerminal,
      })
      const claimedFrame = latestDashboardFrame(claimedTerminal)
      expect(claimedFrame).toContain('triage – | queue 0 | active 1/5')
      expect(await sampleUnclaimedObservationCount(fx.store, fx.origin)).toBe(0)
      // The claiming run's Harvest row keeps its own observation identity.
      expect(claimedFrame).toContain('5 observations')
      expect(claimedFrame).not.toMatch(/\bdrift\b/i)
      expect(claimedFrame).toContain('harvest OFF')
      expect(fx.err).toEqual([])
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('shutdown joins an older poll before reading and copying the final frame', async () => {
    const fx = await makeFixture([], happyHandlers())
    const term = fakeTerminal()
    const oldPoll = deferred()
    const oldPollStarted = deferred()
    const finalRead = deferred()
    const finalReadStarted = deferred()
    const teardownStarted = deferred()
    let tearingDown = false
    let finalReads = 0
    const input = fakeInput([], () => {
      tearingDown = true
      teardownStarted.resolve()
    })
    // The dashboard's discovery reads: its cold start lists the open builds,
    // and every later poll reads the changed-builds feed.
    const originalOpen = fx.store.listOpenBuilds.bind(fx.store)
    const originalChanged = fx.store.listBuildsChangedSince.bind(fx.store)
    let firstRead = true
    fx.store.listOpenBuilds = async (repo) => {
      if (firstRead) {
        firstRead = false
        const staleSnapshot = await originalOpen(repo)
        oldPollStarted.resolve()
        await oldPoll.promise
        return staleSnapshot
      }
      return originalOpen(repo)
    }
    fx.store.listBuildsChangedSince = async (repo, position) => {
      if (tearingDown) {
        finalReads += 1
        finalReadStarted.resolve()
        await finalRead.promise
      }
      return originalChanged(repo, position)
    }

    let run: Promise<void> | undefined
    try {
      run = abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
        terminal: term,
        input,
      })

      await oldPollStarted.promise
      await teardownStarted.promise
      // Let the teardown continuation run. Without the join, its final read
      // crosses the fence immediately while the older snapshot is unresolved.
      await new Promise((resolve) => setTimeout(resolve, 0))
      expect(finalReads).toBe(0)

      const slug = 'newest-shutdown-state'
      const ticket = {
        source: 'fake',
        id: 'T-newest-shutdown-state',
        title: 'Newest shutdown state',
      }
      await fx.store.createBuild({
        slug,
        repo: fx.origin,
        ticket,
        branch: `ab/${slug}`,
      })
      await fx.store.append(slug, {
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ticket, repo: fx.origin, baseBranch: 'main' },
      })
      await fx.store.append(slug, {
        actor: KERNEL,
        type: 'runner.attached',
        payload: { instance: 'shutdown-test', host: 'test-host' },
      })

      oldPoll.resolve()
      await finalReadStarted.promise
      expect(finalReads).toBe(1)
      finalRead.resolve()
      await run
      run = undefined

      const copied = latestDashboardFrame(term)
      expect(copied).toContain(slug)
      expect(copied).not.toContain('no active builds')
      expect(input.cleanups).toBe(1)
      expect(term.all()).toContain('\x1b[?1049l')
      expect(term.all()).toContain('\x1b[?25h')
      expect(fx.err).toEqual([])
    } finally {
      oldPoll.resolve()
      finalRead.resolve()
      await run?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  for (const exit of ['signal', 'exception'] as const)
    test(`${exit} shutdown restores input and the terminal when the final read fails`, async () => {
      const fx = await makeFixture([], happyHandlers())
      await fx.store.ensureRepo(fx.origin)
      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.paused',
        payload: {},
      })
      const term = fakeTerminal()
      // The next idle poll is 5 s away on test time, not wall time.
      const time = new FakeRefreshScheduler()
      const pollGate = deferred()
      const pollStarted = deferred()
      const sleepStarted = deferred()
      const sleepGate = deferred()
      const teardownStarted = deferred()
      const stop = new AbortController()
      const dispatchError = new Error('watch sleep failed')
      let gateNextPoll = false
      let tearingDown = false
      let finalReads = 0
      const input = fakeInput([], () => {
        tearingDown = true
        teardownStarted.resolve()
      })
      // Every dashboard poll after its cold start reads the changed-builds feed.
      const originalChanged = fx.store.listBuildsChangedSince.bind(fx.store)
      fx.store.listBuildsChangedSince = async (repo, position) => {
        if (gateNextPoll) {
          gateNextPoll = false
          // The signal row's in-flight poll fails; the exception row's poll
          // returns a stale snapshot after teardown has begun.
          const staleSnapshot = await originalChanged(repo, position)
          pollStarted.resolve()
          await pollGate.promise
          if (exit === 'signal') throw new Error('poll read failed during shutdown')
          return staleSnapshot
        }
        if (tearingDown) {
          finalReads += 1
          throw new Error('final read failed during shutdown')
        }
        return originalChanged(repo, position)
      }

      let run: Promise<void> | undefined
      try {
        run = abDispatch({
          targetRepo: fx.checkout,
          env: {},
          exec: spawnExec,
          stdout: () => {},
          stderr: (line) => fx.err.push(line),
          intervalMs: 1,
          ...(exit === 'signal' ? { signal: stop.signal } : {}),
          sleep: async () => {
            sleepStarted.resolve()
            await sleepGate.promise
          },
          wire: fx.wire,
          terminal: term,
          input,
          refreshScheduler: time,
        })
        const outcome = run.then(
          () => undefined,
          (error: unknown) => error,
        )

        await sleepStarted.promise
        await waitFor(() => stripAnsi(term.all()).includes('Autobuild'))
        gateNextPoll = true
        await time.advance(5_001)
        await pollStarted.promise

        if (exit === 'signal') {
          stop.abort()
          sleepGate.resolve()
        } else sleepGate.reject(dispatchError)
        await teardownStarted.promise
        pollGate.resolve()
        const error = await outcome
        run = undefined

        if (exit === 'signal') {
          expect(error).toBeUndefined()
          expect(stripAnsi(term.all())).toContain(
            'dashboard render failed: poll read failed during shutdown',
          )
        } else {
          // The original error wins over the failed final read.
          expect(error).toBe(dispatchError)
          expect(latestDashboardFrame(term)).toContain('Autobuild')
        }
        expect(finalReads).toBe(1)
        expect(input.cleanups).toBe(1)
        expect(term.all()).toContain('\x1b[?1049l')
        expect(term.all()).toContain('\x1b[?25h')
        expect(fx.err).toEqual([])
      } finally {
        stop.abort()
        sleepGate.resolve()
        pollGate.resolve()
        await run?.catch(() => {})
        await fx.cleanup()
      }
    }, 30_000)

  test('the frame is STRICTLY shorter than the terminal — rows are wired through', async () => {
    // f_d2e4b3ee + f_c9449563. Two bugs, one assertion:
    //
    //   `<= rows` is the off-by-one (round 3): the region terminates every
    //   line with \n, so an N-line frame occupies N rows and leaves the cursor
    //   on an N+1th. At N === rows the header scrolls off and lands in
    //   scrollback on every repaint — f_d2e4b3ee's exact failure, surviving at
    //   the boundary its fix aimed for.
    //
    //   no clamp at all is the original bug.
    //
    // This is the seam that owns the invariant: render.ts counts lines and
    // cannot see the trailing newline; live.test.ts's fake collects strings and
    // cannot see scrolling. Only here do a real frame and a real row count meet.
    //
    // rows: 5 is deliberately tight — this fixture's natural frame is 5 lines,
    // so an unclamped or off-by-one frame lands exactly on the failing value.
    // A looser rows would fit anyway and prove nothing.
    const fx = await makeFixture(readyTicket('T-rows'), happyHandlers())
    const rows = 5
    const term = fakeTerminal(true, { columns: 80, rows })
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
        terminal: term,
      })
      expect(fx.cliErrors).toEqual([])
      expect(tallestFrame(term)).toBeGreaterThan(0) // it really did paint
      expect(tallestFrame(term)).toBeLessThan(rows) // STRICTLY — see above
      expect(term.all()).toContain('Autobuild') // the title survives
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('startup Up/Down clamp on global, so a following i still toggles intake', async () => {
    const fx = await makeFixture([], happyHandlers())
    const term = fakeTerminal()
    // Delivered synchronously in input.start, before the first projection.
    const input = fakeInput(['up', 'down', 'intake'])
    const out: string[] = []
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
        terminal: term,
        input,
      })
      const painted = stripAnsi(term.all())
      expect(painted).toContain('> Autobuild')
      expect(painted).toContain('intake OFF')
      expect(painted).not.toContain('dispatcher intake OFF')
      expect(painted).not.toContain('no active row is selected')
      expect(painted).toContain('no active builds')
      expect(out).toEqual([])
      expect(
        (await fx.store.getRepoEvents(fx.origin)).some(
          (event) => event.type === 'dispatcher.intake-set' && event.payload.enabled === false,
        ),
      ).toBe(true)
      expect(fx.err).toEqual([])
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  for (const mode of ['non-interactive terminal', 'plain: true on an interactive terminal'])
    test(`a ${mode} preserves exact plain output with no escapes at all`, async () => {
      const fx = await makeFixture([], happyHandlers())
      // The interactive terminal row stays escape-free only because of `plain`.
      const plain = mode !== 'non-interactive terminal'
      const term = fakeTerminal(/* interactive */ plain)
      const out: string[] = []
      try {
        await abDispatch({
          targetRepo: fx.checkout,
          env: {},
          exec: spawnExec,
          stdout: (line) => out.push(line),
          stderr: (line) => fx.err.push(line),
          once: true,
          ...(plain ? { plain: true } : {}),
          wire: fx.wire,
          terminal: term,
        })
        expect(term.all()).toBe('')
        expect(out).toEqual([
          `ab dispatch — one pass over ${fx.checkout} (capacity 1)`,
          'tick: idle',
        ])
        expect(out.join('\n')).not.toContain('\x1b')
        expect(fx.err).toEqual([])
      } finally {
        await fx.cleanup()
      }
    }, 30_000)

  test('watch: routine diagnostics and counts stay hidden', async () => {
    const fx = await makeFixture(
      [
        readyTicket('T-blocked-tty', { title: 'Blocked work', blockedBy: ['T-9'] }),
        readyTicket('T-9', { title: 'The blocker', state: 'In Progress' }),
      ],
      happyHandlers(),
    )
    const invalid = 'done/notes.md: invalid frontmatter'
    const originalListReady = fx.tickets.listReady.bind(fx.tickets)
    fx.tickets.listReady = async (criteria) => {
      const listing = await originalListReady(criteria)
      return { ...listing, diagnostics: [invalid] }
    }
    const out: string[] = []
    const term = fakeTerminal()
    const controller = new AbortController()
    let sleeps = 0
    const sleep = async (): Promise<void> => {
      sleeps += 1
      await new Promise((resolve) => setTimeout(resolve, 30))
      if (sleeps >= 2) controller.abort()
    }
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        once: false,
        intervalMs: 1,
        sleep,
        signal: controller.signal,
        wire: fx.wire,
        terminal: term,
      })

      const diagnostic = 'ticket T-blocked-tty blocked by T-9 (not complete)'
      const painted = stripAnsi(term.all())
      expect(out).toEqual([])
      expect(fx.err).toEqual([])
      expect(painted).not.toContain(invalid)
      expect(painted).not.toContain(diagnostic)
      expect(painted).not.toContain('tick: invalidTickets=1 dependencyBlocked=1')
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  /** Install counting state-count reads on the fixture's fake source, which
   * otherwise cannot enumerate states, and mark each dispatcher tick from
   * `beginRepoTick` until `finishRepoTick` settles so a count read inside a
   * tick is visible. The file default triage name `Triage` resolves against
   * the lowercase state case-insensitively. */
  function countingTriageStates(
    tickets: object,
    store: MemoryBuildStore,
    fail: (call: number) => boolean = () => false,
  ): { counts: number; lists: number; inTick: number; ticks: number; tickOpen: boolean } {
    const probe = { counts: 0, lists: 0, inTick: 0, ticks: 0, tickOpen: false }
    const begin = store.beginRepoTick.bind(store)
    const finish = store.finishRepoTick.bind(store)
    Object.assign(store, {
      beginRepoTick: async (...args: Parameters<typeof begin>) => {
        probe.tickOpen = true
        probe.ticks += 1
        return await begin(...args)
      },
      finishRepoTick: async (...args: Parameters<typeof finish>) => {
        try {
          return await finish(...args)
        } finally {
          probe.tickOpen = false
        }
      },
    })
    Object.assign(tickets, {
      countStates: async () => {
        probe.counts += 1
        if (probe.tickOpen) probe.inTick += 1
        if (fail(probe.counts)) throw new Error('ticket states unavailable')
        return [{ name: 'triage', tickets: 3 }]
      },
      // Present so the sampler's preference for `countStates` is observable.
      listStates: async () => {
        probe.lists += 1
        return [
          { name: 'triage', tickets: 3 },
          { name: 'ready', tickets: 0 },
        ]
      },
    })
    return probe
  }

  test('watch samples the triage count between ticks at most once per 60 s and retains it when a later read fails', async () => {
    // A 1 ms step keeps several ticks well under 60 s; the sleep jumps past it.
    const clock = steppingClock(undefined, 1)
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    const term = fakeTerminal()
    const stop = new AbortController()
    const probe = countingTriageStates(fx.tickets, fx.store, (call) => call === 2)
    let sleeps = 0
    let eventsAfterFirstTick = 0
    const tickCompleted = async () =>
      (await fx.store.getRepoEvents(fx.origin))
        .slice(eventsAfterFirstTick)
        .filter((event) => event.type === 'dispatcher.tick-completed')
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 1,
        signal: stop.signal,
        sleep: async () => {
          sleeps += 1
          if (sleeps === 1) {
            await waitFor(() =>
              latestDashboardFrame(term).includes('triage 3 | queue 0 | active 0/1'),
            )
            eventsAfterFirstTick = (await fx.store.getRepoEvents(fx.origin)).length
          }
          // Only the startup poke has read while the ticks stay under 60 s.
          if (sleeps <= 3) expect(probe.counts).toBe(1)
          if (sleeps === 3) clock.advance(60_000)
          // Past 60 s, the poke after the fourth tick returned read again.
          if (sleeps === 4) expect(probe.counts).toBe(2)
          if (sleeps === 5) stop.abort()
        },
        wire: fx.wire,
        terminal: term,
      })

      expect(probe.ticks).toBeGreaterThanOrEqual(5)
      expect(probe.counts).toBe(2)
      expect(probe.inTick).toBe(0)
      expect(probe.lists).toBe(0)
      // The second read failed: the header keeps the last value, no tick
      // fails, and the failure appends nothing.
      const frame = latestDashboardFrame(term)
      expect(frame).toContain('triage 3 | queue 0 | active 0/1')
      expect(frame).not.toContain('triage 0')
      expect(frame).not.toContain('ticket states unavailable')
      const events = await fx.store.getRepoEvents(fx.origin)
      expect(events.some((event) => event.type === 'dispatcher.tick-failed')).toBe(false)
      expect(await tickCompleted()).toEqual([])
      expect(fx.err).toEqual([])
    } finally {
      stop.abort()
      await fx.cleanup()
    }
  }, 30_000)

  test('only interactive dispatchers sample the triage count or publish it', async () => {
    const run = async (
      opts: { kernelRunId?: string; frontendStatus?: boolean },
      source: 'counting' | 'without-counts' = 'counting',
    ) => {
      // 100 ms a clock read keeps both ticks inside one 60 s sample interval.
      const fx = await makeFixture(
        [],
        happyHandlers(),
        DISPATCH_CONFIG_TOML,
        steppingClock(undefined, 100),
      )
      const probe =
        source === 'counting'
          ? countingTriageStates(fx.tickets, fx.store)
          : { counts: 0, lists: 0, inTick: 0 }
      // A source without bounded counts offers only a full state listing.
      if (source === 'without-counts')
        Object.assign(fx.tickets, {
          listStates: async () => {
            probe.lists += 1
            return [{ name: 'triage', tickets: 9 }]
          },
        })
      const stop = new AbortController()
      let sleeps = 0
      try {
        await abDispatch({
          targetRepo: fx.checkout,
          env: {},
          exec: spawnExec,
          stdout: () => {},
          stderr: (line) => fx.err.push(line),
          intervalMs: 1,
          signal: stop.signal,
          sleep: async () => {
            sleeps += 1
            if (sleeps === 2) stop.abort()
          },
          wire: fx.wire,
          ...opts,
        })
        const completed = (await fx.store.getRepoEvents(fx.origin)).filter(
          (event) => event.type === 'dispatcher.tick-completed',
        )
        return {
          counts: probe.counts,
          lists: probe.lists,
          inTick: probe.inTick,
          payloads: completed.map((event) => event.payload),
          err: [...fx.err],
        }
      } finally {
        stop.abort()
        await fx.cleanup()
      }
    }

    // Plain and hosted-style kernels (kernelRunId alone) never read counts.
    const plain = await run({})
    expect(plain.counts).toBe(0)
    const hosted = await run({ kernelRunId: 'triage-hosted-kernel' })
    expect(hosted.counts).toBe(0)
    expect(hosted.payloads.length).toBeGreaterThan(0)
    for (const payload of hosted.payloads) expect(payload).not.toHaveProperty('triage')

    // The interactive frontend's kernel child publishes its bounded sample.
    const frontend = await run({ kernelRunId: 'triage-frontend-kernel', frontendStatus: true })
    expect(frontend.counts).toBe(1)
    expect(frontend.payloads.at(-1)).toMatchObject({ triage: 3 })
    // A source without bounded counts is never listed, so the frontend's
    // kernel child publishes no triage at all.
    const countless = await run(
      { kernelRunId: 'triage-unsupported-kernel', frontendStatus: true },
      'without-counts',
    )
    expect(countless.payloads.length).toBeGreaterThan(0)
    for (const payload of countless.payloads) expect(payload).not.toHaveProperty('triage')
    for (const result of [plain, hosted, frontend, countless]) {
      expect(result.lists).toBe(0)
      expect(result.inTick).toBe(0)
      expect(result.err).toEqual([])
    }
  }, 30_000)

  test('--once ticks exactly ONCE — a ticket that turns Ready mid-drain is not claimed', async () => {
    // The AC says --once selects eligible tickets only during its initial pass.
    // Today's --once already calls tick() once and then drains; the render loop
    // only READS, so this is a constraint to preserve, not to implement.
    const late = readyTicket('T-late')
    const handlers = happyHandlers()
    const happyPlan = handlers.plan!
    // Capacity 2: with capacity 1 the dispatcher's own active-count gate
    // blocks the second claim, and the test would pass even if --once ticked
    // twice — a false green.
    const fx = await makeFixture(
      readyTicket('T-first'),
      handlers,
      DISPATCH_CONFIG_TOML.replace('capacity = 1', 'capacity = 2'),
    )
    // Make the late ticket Ready while the first build is still in flight.
    let seeded = false
    handlers.plan = async (cli) => {
      fx.tickets.add(late)
      seeded = true
      return happyPlan(cli)
    }
    const out: string[] = []
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
        terminal: fakeTerminal(),
      })
      // The oracle only means anything if the late ticket really did become
      // Ready mid-drain and the pass really did finish.
      expect(seeded).toBe(true)
      expect(fx.cliErrors).toEqual([])
      // T-late really was on offer by the time the pass drained…
      const ready = await fx.tickets.listReady({ labels: ['autobuild'], state: 'Ready' })
      expect(ready.tickets.map((t) => t.ref.id)).toEqual(['T-late'])
      expect((await fx.tickets.get('T-first'))?.state).toBe('Doing')

      // …and the pass still built only the ticket its ONE tick selected.
      const builds = await fx.store.listBuilds()
      expect(builds.map((b) => b.ticket?.id)).toEqual(['T-first'])
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('watch: a renderer swap repaints without replacing the in-flight dispatcher, runner, or input', async () => {
    const handlers = happyHandlers()
    const happyPlan = handlers.plan!
    let releasePlan!: () => void
    let planReleased = false
    const planGate = new Promise<void>((resolve) => {
      releasePlan = () => {
        if (planReleased) return
        planReleased = true
        resolve()
      }
    })
    let markPlanStarted!: () => void
    const planStarted = new Promise<void>((resolve) => {
      markPlanStarted = resolve
    })
    handlers.plan = async (cli) => {
      markPlanStarted()
      await planGate
      return happyPlan(cli)
    }

    const fx = await makeFixture(
      readyTicket('T-hot-render', { title: 'Hot render work' }),
      handlers,
    )
    const originalListReady = fx.tickets.listReady.bind(fx.tickets)
    let readyScans = 0
    fx.tickets.listReady = async (criteria) => {
      readyScans += 1
      return originalListReady(criteria)
    }

    const markedRenderer =
      (marker: string): DashboardRenderer =>
      (model, opts) => {
        const lines = renderDashboard(model, opts)
        return lines.length === 0 ? lines : [`${marker}  ${lines[0]}`, ...lines.slice(1)]
      }
    let currentRenderer = markedRenderer('renderer A')
    const term = fakeTerminal(true, { columns: 160 })
    const input = fakeInput()
    const stop = new AbortController()
    let wakeSleep!: () => void
    let sleepReleased = false
    const sleepGate = new Promise<void>((resolve) => {
      wakeSleep = () => {
        if (sleepReleased) return
        sleepReleased = true
        resolve()
      }
    })
    let sleeps = 0
    let dispatchLaunches = 0
    let run: Promise<void> | undefined

    try {
      run = abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 1,
        signal: stop.signal,
        sleep: async () => {
          sleeps += 1
          await sleepGate
        },
        wire: () => {
          dispatchLaunches += 1
          return fx.wire()
        },
        terminal: term,
        input,
        resolveDashboardRenderer: () => currentRenderer,
      })

      await planStarted
      await waitFor(() => stripAnsi(term.all()).includes('renderer A'))
      await waitFor(() => input.starts === 1 && sleeps === 1)

      const [record] = await fx.store.listBuilds()
      expect(record).toBeDefined()
      const slug = record!.slug
      const leaseHolder = (await fx.store.getBuild(slug))?.lease?.holder
      expect(typeof leaseHolder).toBe('string')
      const attachedBefore = (await fx.store.getEvents(slug)).filter(
        (event) => event.type === 'runner.attached',
      )
      expect(attachedBefore).toHaveLength(1)
      const [openSession] = [...fx.agents.sessions.values()]
      expect(openSession).toBeDefined()
      expect(openSession!.ended).toBe(false)
      expect(dispatchLaunches).toBe(1)
      expect(readyScans).toBe(1)
      expect(sleeps).toBe(1)
      expect(input.starts).toBe(1)

      // Simulate Bun re-evaluating the dev entry: only the mutable renderer
      // pointer changes. The existing tick timer performs the next paint.
      currentRenderer = markedRenderer('renderer B')
      await waitFor(() => stripAnsi(term.all()).includes('renderer B'))

      expect(dispatchLaunches).toBe(1)
      expect(readyScans).toBe(1)
      expect(sleeps).toBe(1)
      expect(input.starts).toBe(1)
      expect(fx.agents.sessions.size).toBe(1)
      expect(fx.agents.sessions.get(openSession!.session.id)?.ended).toBe(false)
      expect(
        (await fx.store.getEvents(slug)).filter((event) => event.type === 'runner.attached'),
      ).toHaveLength(1)
      expect((await fx.store.getBuild(slug))?.lease?.holder).toBe(leaseHolder)

      // The very same blocked phase resumes and completes normally after the
      // presentation swap; no replacement runner is needed.
      releasePlan()
      await waitFor(
        async () =>
          (await fx.store.getEvents(slug)).some((event) => event.type === 'finalize.completed'),
        10_000,
      )
      expect(
        (await fx.store.getEvents(slug)).filter((event) => event.type === 'runner.attached'),
      ).toHaveLength(1)
      expect((await fx.store.getBuild(slug))?.lease).toBeUndefined()

      stop.abort()
      wakeSleep()
      await run
      expect(input.cleanups).toBe(1)
      expect(term.all()).toContain('\x1b[?25h')
      expect(fx.cliErrors).toEqual([])
      expect(fx.err).toEqual([])
    } finally {
      releasePlan()
      stop.abort()
      wakeSleep()
      await run?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('watch: the merge-waiting elapsed advances on the tick timer, with the store unchanged (AC 8)', async () => {
    // The decoupled paint (DASHBOARD_TICK_MS) is what makes a running elapsed
    // tick between store reads. Drain a build to PR-open in a first pass, then
    // WATCH it: the dispatcher tick interval is 10 s (so it does nothing during
    // the window and the store never changes), yet the merge `(waiting, …)`
    // elapsed still advances across repaints, driven purely by the render clock.
    const fx = await makeFixture(readyTicket('T-tick'), happyHandlers())
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
        terminal: fakeTerminal(),
      })
      expect(fx.forge.opened).toHaveLength(1) // parked at merge-waiting

      const term = fakeTerminal()
      const controller = new AbortController()
      // ~1.3 s guarantees at least one whole-second boundary crossing, so the
      // formatted elapsed changes at least once regardless of sub-second phase.
      setTimeout(() => controller.abort(), 1_300).unref?.()
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: false,
        intervalMs: 10_000,
        signal: controller.signal,
        wire: fx.wire,
        terminal: term,
      })

      const waits = new Set(
        [...stripAnsi(term.all()).matchAll(/merge\(waiting, ([^)]+)\)/g)].map((m) => m[1]),
      )
      // More than one distinct elapsed ⇒ the frame repainted with a moving clock
      // while the store held still.
      expect(waits.size).toBeGreaterThanOrEqual(2)
    } finally {
      await fx.cleanup()
    }
  }, 30_000)
})

describe('abDispatch interactive keyboard controls', () => {
  test('two dispatchers poll the same durable settings, toggle current state, and gate every tick', async () => {
    const fx = await makeFixture([], {})
    const termA = fakeTerminal()
    const termB = fakeTerminal()
    const inputA = fakeInput()
    const inputB = fakeInput()
    let runA: Promise<void> | undefined
    let runB: Promise<void> | undefined
    try {
      runA = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'operator-a' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 20,
        wire: fx.wire,
        terminal: termA,
        input: inputA,
      })
      runB = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'operator-b' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 20,
        wire: fx.wire,
        terminal: termB,
        input: inputB,
      })
      await waitFor(
        () =>
          latestDashboardFrame(termA).includes('intake ON') &&
          latestDashboardFrame(termB).includes('intake ON'),
      )
      // A keystroke on B keeps its dashboard on the interactive cadence, so
      // it reads A's writes from the store without a 5 s idle poll.
      inputB.text('')

      inputA.press('intake')
      await waitFor(async () =>
        (await fx.store.getRepoEvents(fx.origin)).some(
          (event) => event.type === 'dispatcher.intake-set' && event.payload.enabled === false,
        ),
      )
      await waitFor(() => latestDashboardFrame(termB).includes('intake OFF'))

      inputB.press('intake')
      await waitFor(
        async () => reduceDispatchSettings(await fx.store.getRepoEvents(fx.origin)).intake,
      )
      await waitFor(() => latestDashboardFrame(termA).includes('intake ON'))
      // Turn intake off once more, add work only after both processes have
      // observed it, and allow several ticks in each process. Neither may
      // claim from a value cached at startup or from its prior tick.
      inputA.press('intake')
      await waitFor(
        async () => !reduceDispatchSettings(await fx.store.getRepoEvents(fx.origin)).intake,
      )
      await waitFor(
        () =>
          latestDashboardFrame(termA).includes('intake OFF') &&
          latestDashboardFrame(termB).includes('intake OFF'),
      )
      fx.tickets.add(readyTicket('T-cross-process', { body: 'not a conforming spec' }))
      await new Promise((resolve) => setTimeout(resolve, 120))
      expect(fx.tickets.claims).toEqual([])

      const settings = (await fx.store.getRepoEvents(fx.origin)).filter((event) =>
        event.type.startsWith('dispatcher.'),
      )
      // The losing invocation records its yield once; the winner performs the
      // settings actions both operators pressed. Every run boundary and tick
      // fact now also journals unconditionally (run identity is synthesized
      // for plain dispatchers), so the equality below scopes itself to the
      // durable setting writes.
      const yields = settings.filter((event) => event.type === 'dispatcher.tick-yielded')
      expect(yields).toHaveLength(1)
      expect(yields[0]?.actor.kind).toBe('dispatcher')
      expect(
        settings
          .filter(
            (event) =>
              event.type === 'dispatcher.intake-set' ||
              event.type === 'dispatcher.auto-merge-default-set',
          )
          .map((event) => [
            event.actor.kind === 'human' ? event.actor.user : event.actor.kind,
            event.type,
            event.payload.enabled,
            // A dashboard keypress names the invocation that performed the
            // write, so the two write paths stay distinguishable in the journal.
            typeof event.payload.run === 'string' && event.payload.run.length > 0,
          ]),
      ).toEqual([
        ['operator-a', 'dispatcher.intake-set', false, true],
        ['operator-b', 'dispatcher.intake-set', true, true],
        ['operator-a', 'dispatcher.intake-set', false, true],
      ])

      inputA.press('interrupt')
      inputB.press('interrupt')
      await Promise.all([runA, runB])
      runA = undefined
      runB = undefined
    } finally {
      inputA.press('interrupt')
      inputB.press('interrupt')
      await Promise.all([runA?.catch(() => {}), runB?.catch(() => {})])
      await fx.cleanup()
    }
  }, 30_000)

  test('global controls stay scoped, rapid h toggles pending gate intent, and a running Harvest row has no p action', async () => {
    const fx = await makeFixture(
      [
        readyTicket('T-alpha-harvest', { title: 'Alpha work' }),
        readyTicket('T-beta-harvest', { title: 'Beta work' }),
      ],
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('capacity = 1', 'capacity = 2'),
    )
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })
      await fx.store.ensureRepo(fx.origin)
      await fx.store.appendRepoWithArtifacts(
        fx.origin,
        [{ kind: 'harvest-scan', content: '{}' }],
        (deposited) => ({
          actor: KERNEL,
          type: 'harvest.started',
          payload: {
            run: 'harvest_keyboard_internal',
            observations: [{ build: 'alpha-work', seq: 1 }],
            scan: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
          },
        }),
      )
      // Keep the staged run visibly open without letting this control-focused
      // test launch harvest agents. The production runner returns `held`.
      expect(await fx.store.claimRepoLease(fx.origin, 'other-dispatcher', 3_600_000)).toBe(true)

      const beforeRepo = await fx.store.getRepoEvents(fx.origin)
      const beforeBuilds = new Map(
        await Promise.all(
          ['alpha-work', 'beta-work'].map(
            async (slug) => [slug, await fx.store.getEvents(slug)] as const,
          ),
        ),
      )
      const term = fakeTerminal()
      const input = fakeInput()
      const out: string[] = []
      const run = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'harvest-op' },
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        intervalMs: 60_000,
        wire: fx.wire,
        terminal: term,
        input,
      })
      await waitFor(() => stripAnsi(term.all()).includes('> Autobuild'))

      for (const slug of ['alpha-work', 'beta-work']) {
        expect(await fx.store.getEvents(slug)).toEqual(beforeBuilds.get(slug)!)
      }

      input.press('harvest-gate')
      await waitFor(async () =>
        (await fx.store.getRepoEvents(fx.origin))
          .slice(beforeRepo.length)
          .some((event) => event.type === 'harvest.pause-requested'),
      )
      // A request is not an acknowledgement: the durable header remains ON.
      expect(stripAnsi(term.all())).toContain('harvest ON')

      input.press('harvest-gate')
      await waitFor(async () =>
        (await fx.store.getRepoEvents(fx.origin))
          .slice(beforeRepo.length)
          .some((event) => event.type === 'harvest.resume-requested'),
      )
      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.resumed',
        payload: {},
      })

      input.press('down')
      await waitFor(() => /^ > .*Harvest/m.test(stripAnsi(term.all())))
      const beforeRunningAction = (await fx.store.getRepoEvents(fx.origin)).length
      input.press('auto-merge')
      input.press('intake')
      input.press('harvest-gate')
      input.press('pause')
      // A later serialized selection move is the synchronization point for
      // every routine no-op action; none gets a transient message row.
      input.press('down')
      await waitFor(() => /^ > .*alpha-work/m.test(stripAnsi(term.all())))
      expect(await fx.store.getRepoEvents(fx.origin)).toHaveLength(beforeRunningAction)
      expect(stripAnsi(term.all())).toContain('intake ON')
      expect(stripAnsi(term.all())).not.toContain('Harvest auto-merge unavailable')
      expect(stripAnsi(term.all())).not.toContain('harvest run has no available action')

      const repoAdded = (await fx.store.getRepoEvents(fx.origin)).slice(beforeRepo.length)
      // The loop journals its synthesized run boundary first, then yields the
      // repository lease to the standing holder; the yield is its only durable
      // tick record.
      expect(
        repoAdded
          .slice(0, 3)
          .map((event) => ({ actor: event.actor, type: event.type, payload: event.payload })),
      ).toEqual([
        {
          actor: { kind: 'dispatcher' },
          type: 'dispatcher.run-started',
          payload: {
            run: expect.stringMatching(/-dispatch-/),
            pid: expect.any(Number),
            host: expect.any(String),
            effectiveConfig: { kind: 'dispatcher-effective-config', rev: expect.any(Number) },
            roleWarnings: [],
          },
        },
        {
          actor: { kind: 'dispatcher' },
          type: 'dispatcher.runtime-recorded',
          payload: {
            run: expect.stringMatching(/-dispatch-/),
            startedSeq: repoAdded[0]!.seq,
            runtime: runtimeIdentity(),
          },
        },
        {
          actor: { kind: 'dispatcher' },
          type: 'dispatcher.tick-yielded',
          payload: { run: expect.stringMatching(/-dispatch-/), holder: 'other-dispatcher' },
        },
      ])
      expect(repoAdded.slice(3).map((event) => event.type)).toEqual([
        'harvest.pause-requested',
        'harvest.resume-requested',
        'harvest.resumed',
      ])
      for (const event of repoAdded.slice(3, 5)) {
        expect(event.actor).toEqual({
          kind: 'human',
          user: 'harvest-op',
        })
      }
      for (const slug of ['alpha-work', 'beta-work']) {
        const added = (await fx.store.getEvents(slug)).slice(beforeBuilds.get(slug)!.length)
        expect(added.some((event) => event.actor.kind === 'human')).toBe(false)
      }
      expect(out).toEqual([])

      const repoBeforeBuildKeys = (await fx.store.getRepoEvents(fx.origin)).length
      input.press('intake')
      input.press('harvest-gate')
      input.press('hold')
      input.press('pause')
      await waitFor(async () => {
        const events = await fx.store.getEvents('alpha-work')
        return (
          events.some((event) => event.type === 'build.hold-requested') &&
          events.some((event) => event.type === 'build.pause-requested')
        )
      })
      expect(await fx.store.getRepoEvents(fx.origin)).toHaveLength(repoBeforeBuildKeys)
      input.press('interrupt')
      await run

      const human = (await fx.store.getEvents('alpha-work')).filter(
        (event) => event.actor.kind === 'human',
      )
      expect(human.slice(-2).map((event) => event.type)).toEqual([
        'build.hold-requested',
        'build.pause-requested',
      ])
      expect(
        human
          .slice(-2)
          .every((event) => event.actor.kind === 'human' && event.actor.user === 'harvest-op'),
      ).toBe(true)
      // Raw Ctrl-C follows the ordinary LiveRegion teardown: one mode restore
      // each, including the final-frame alternate-screen exit, never an
      // emergency duplicate.
      expect(term.frames.filter((chunk) => chunk === '\x1b[?2004l')).toHaveLength(1)
      expect(term.frames.filter((chunk) => chunk === '\x1b[?1049l')).toHaveLength(1)
      expect(term.frames.filter((chunk) => chunk === '\x1b[?25h')).toHaveLength(1)
      expect(term.modes.activeModes).toEqual([])
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('legacy repository defaults never seed an in-flight build', async () => {
    const fx = await makeFixture(
      readyTicket('T-existing', { title: 'Existing work' }),
      happyHandlers(),
    )
    try {
      await fx.store.ensureRepo(fx.origin)
      await fx.store.appendRepo(fx.origin, {
        actor: { kind: 'human', user: 'legacy' },
        type: 'dispatcher.auto-merge-default-set',
        payload: { enabled: true },
      })
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        once: true,
        wire: fx.wire,
      })
      expect(
        (await fx.store.getEvents('existing-work')).some(
          (event) => event.type === 'build.auto-merge-requested',
        ),
      ).toBe(false)
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('Harvest p acknowledges exhaustion and escalation without ever toggling the gate', async () => {
    const fx = await makeFixture([], happyHandlers())
    const term = fakeTerminal()
    const input = fakeInput()
    let run: Promise<void> | undefined
    try {
      await fx.store.ensureRepo(fx.origin)
      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.started',
        payload: {
          run: 'harvest_errored',
          observations: [{ build: 'observed-build', seq: 1 }],
          scan: { kind: 'harvest-scan', rev: 0 },
        },
      })
      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.failed',
        payload: {
          run: 'harvest_errored',
          step: 'file',
          attempt: 2,
          error: 'ticket provider unavailable',
          willRetry: false,
        },
      })
      for (const attempt of [1, 2]) {
        await fx.store.appendRepo(fx.origin, {
          actor: KERNEL,
          type: 'harvest.recovery-requested',
          payload: { run: 'harvest_errored', attempt, limit: 2 },
        })
        await fx.store.appendRepo(fx.origin, {
          actor: KERNEL,
          type: 'harvest.resumed',
          payload: {},
        })
        await fx.store.appendRepo(fx.origin, {
          actor: KERNEL,
          type: 'harvest.failed',
          payload: {
            run: 'harvest_errored',
            step: 'file',
            attempt: attempt + 2,
            error: 'ticket provider unavailable',
            willRetry: false,
          },
        })
      }
      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.recovery-exhausted',
        payload: {
          run: 'harvest_errored',
          step: 'file',
          error: 'ticket provider unavailable',
          attempts: 2,
          limit: 2,
          releasedObservations: [{ build: 'observed-build', seq: 1 }],
          committedDispositions: [],
          pendingProposals: [],
        },
      })
      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.started',
        payload: {
          run: 'harvest_after_exhaustion',
          observations: [{ build: 'later-exhausted', seq: 1 }],
          scan: { kind: 'harvest-scan', rev: 1 },
        },
      })
      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.completed',
        payload: {
          run: 'harvest_after_exhaustion',
          dispositions: [
            {
              occurrence: { build: 'later-exhausted', seq: 1 },
              action: 'suppressed',
              proposalKey: 'later-exhausted',
            },
          ],
          report: { kind: 'harvest-report', rev: 1 },
        },
      })
      const before = (await fx.store.getRepoEvents(fx.origin)).length

      run = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'error-op' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 60_000,
        wire: fx.wire,
        terminal: term,
        input,
      })
      await waitFor(() => /Harvest.*FAILED/.test(stripAnsi(term.all())))
      input.press('down')
      await waitFor(() => /^ > .*Harvest.*FAILED/m.test(stripAnsi(term.all())))

      input.press('pause')
      await waitFor(async () =>
        (await fx.store.getRepoEvents(fx.origin))
          .slice(before)
          .some((event) => event.type === 'harvest.resume-requested'),
      )
      let added = (await fx.store.getRepoEvents(fx.origin)).slice(before)
      // The unconditional run boundary and the tick facts precede the human
      // control write (this invocation holds the repository lease and ticks).
      expect(
        added
          .filter((event) => event.type !== 'dispatcher.ticket-scan-completed')
          .map((event) => event.type),
      ).toEqual([
        'dispatcher.run-started',
        'dispatcher.runtime-recorded',
        // The first pass records its pass state (#1493).
        'dispatcher.pass-state',
        'dispatcher.tick-started',
        'dispatcher.tick-completed',
        'harvest.resume-requested',
      ])
      expect(added.find((event) => event.type === 'harvest.resume-requested')?.actor).toEqual({
        kind: 'human',
        user: 'error-op',
      })
      expect(added.some((event) => event.type === 'harvest.pause-requested')).toBe(false)

      // A second p while the request is pending is a no-op. The queued Up is
      // its serialization fence; neither action needs a transient notice.
      input.press('pause')
      input.press('up')
      await waitFor(() => /^ > Autobuild/m.test(latestDashboardFrame(term)))
      // No additional facts after the completed tick and human control write.
      expect(await fx.store.getRepoEvents(fx.origin)).toHaveLength(before + added.length)
      expect(stripAnsi(term.all())).not.toContain('harvest run: resume acknowledgement pending')

      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.resumed',
        payload: {},
      })
      await waitFor(() => {
        const latest = [...term.frames]
          .reverse()
          .find((frame) => stripAnsi(frame).includes('Autobuild'))
        return (
          latest !== undefined &&
          !/Harvest.*FAILED/.test(stripAnsi(latest)) &&
          /^ > Autobuild/m.test(stripAnsi(latest))
        )
      })

      // A deliberate escalation uses the same run-attention request and stays
      // visible until the kernel acknowledges that exact post-terminal fact.
      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.started',
        payload: {
          run: 'harvest_escalated',
          observations: [{ build: 'observed-build', seq: 1 }],
          scan: { kind: 'harvest-scan', rev: 1 },
        },
      })
      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.escalated',
        payload: {
          run: 'harvest_escalated',
          source: 'agent',
          reason: 'operator judgment required',
          observations: [{ build: 'observed-build', seq: 1 }],
        },
      })
      await waitFor(() => /Harvest.*ESCALATED/.test(stripAnsi(term.all())))
      input.press('down')
      await waitFor(() => /^ > .*Harvest.*ESCALATED/m.test(stripAnsi(term.all())))
      const beforeEscalatedAction = (await fx.store.getRepoEvents(fx.origin)).length
      input.press('pause')
      await waitFor(async () =>
        (await fx.store.getRepoEvents(fx.origin))
          .slice(beforeEscalatedAction)
          .some((event) => event.type === 'harvest.resume-requested'),
      )
      added = (await fx.store.getRepoEvents(fx.origin)).slice(beforeEscalatedAction)
      expect(added.map((event) => event.type)).toEqual(['harvest.resume-requested'])
      expect(added.some((event) => event.type === 'harvest.pause-requested')).toBe(false)
      expect(stripAnsi(term.all())).toMatch(/Harvest.*ESCALATED/)
      expect(stripAnsi(term.all())).not.toContain('harvest: escalation acknowledgement requested')

      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.resumed',
        payload: {},
      })
      await waitFor(() => {
        const latest = [...term.frames]
          .reverse()
          .find((frame) => stripAnsi(frame).includes('Autobuild'))
        // The acknowledged row disappears entirely and the selection that sat
        // on it reconciles to the global row.
        return (
          latest !== undefined &&
          !/Harvest.*ESCALATED/.test(stripAnsi(latest)) &&
          !/^ {3}Harvest/m.test(stripAnsi(latest)) &&
          /^ > Autobuild/m.test(stripAnsi(latest))
        )
      })

      input.press('interrupt')
      await run
      expect(fx.cliErrors).toEqual([])
      expect(fx.err).toEqual([])
    } finally {
      input.press('interrupt')
      await run?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('a paused gate routes run attention to header h, whose acknowledgement also dismisses escalation', async () => {
    const fx = await makeFixture([], happyHandlers())
    const term = fakeTerminal(true, { columns: 180 })
    const input = fakeInput()
    let run: Promise<void> | undefined
    try {
      await fx.store.ensureRepo(fx.origin)
      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.started',
        payload: {
          run: 'harvest_paused_escalation',
          observations: [{ build: 'observed-build', seq: 1 }],
          scan: { kind: 'harvest-scan', rev: 0 },
        },
      })
      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.escalated',
        payload: {
          run: 'harvest_paused_escalation',
          source: 'agent',
          reason: 'human judgment required',
          observations: [{ build: 'observed-build', seq: 1 }],
        },
      })
      await fx.store.appendRepo(fx.origin, {
        actor: humanActor('prior-operator'),
        type: 'harvest.pause-requested',
        payload: {},
      })
      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.paused',
        payload: {},
      })
      const before = (await fx.store.getRepoEvents(fx.origin)).length

      run = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'attention-op' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 60_000,
        wire: fx.wire,
        terminal: term,
        input,
      })
      await waitFor(() => {
        const frame = latestDashboardFrame(term)
        return frame.includes('harvest OFF') && /Harvest.*ESCALATED/.test(frame)
      })
      input.press('down')
      await waitFor(() => /^ > .*Harvest.*ESCALATED/m.test(latestDashboardFrame(term)))
      input.press('pause')
      input.press('up')
      // The selection move is serialized after the no-op run action. The run
      // boundary is the invocation's only durable write up to this point.
      await waitFor(() => /^ > Autobuild/m.test(latestDashboardFrame(term)))
      expect(
        (await fx.store.getRepoEvents(fx.origin))
          .slice(before)
          .filter((e) => e.type !== 'dispatcher.ticket-scan-completed')
          .map((e) => e.type),
      ).toEqual([
        'dispatcher.run-started',
        'dispatcher.runtime-recorded',
        // The first pass records its pass state (#1493).
        'dispatcher.pass-state',
        'dispatcher.tick-started',
        'dispatcher.tick-completed',
      ])
      expect(stripAnsi(term.all())).not.toContain(
        'harvest run action unavailable while harvest is OFF',
      )

      input.press('harvest-gate')
      await waitFor(async () =>
        (await fx.store.getRepoEvents(fx.origin))
          .slice(before)
          .some((event) => event.type === 'harvest.resume-requested'),
      )
      expect(latestDashboardFrame(term)).toContain('harvest OFF')
      expect(stripAnsi(term.all())).not.toContain('harvest gate: resume requested')
      const request = (await fx.store.getRepoEvents(fx.origin)).at(-1)
      expect(request?.actor).toEqual({ kind: 'human', user: 'attention-op' })

      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.resumed',
        payload: {},
      })
      await waitFor(() => {
        const frame = latestDashboardFrame(term)
        return (
          frame.includes('harvest ON') &&
          !/Harvest.*ESCALATED/.test(frame) &&
          /^ > Autobuild/m.test(frame)
        )
      })

      input.press('interrupt')
      await run
      run = undefined
      expect(fx.err).toEqual([])
    } finally {
      input.press('interrupt')
      await run?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('Down selects by slug; pause and repeated hold commands stay ordered', async () => {
    const fx = await makeFixture(
      [
        readyTicket('T-alpha', { title: 'Alpha work' }),
        readyTicket('T-beta', { title: 'Beta work' }),
      ],
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('capacity = 1', 'capacity = 2'),
    )
    try {
      // First create two durable, merge-waiting builds. The second invocation
      // is pure dashboard control over those rows.
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })
      const records = (await fx.store.listBuilds()).sort((a, b) => a.slug.localeCompare(b.slug))
      expect(records.map((record) => record.slug)).toEqual(['alpha-work', 'beta-work'])

      const term = fakeTerminal()
      const input = fakeInput()
      const run = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'dashboard-op' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 60_000,
        wire: fx.wire,
        terminal: term,
        input,
      })
      await waitFor(() => stripAnsi(term.all()).includes('alpha-work'))

      input.press('down')
      input.press('down')
      await waitFor(() => /^ > .*beta-work/m.test(stripAnsi(term.all())))
      input.press('pause')
      // A merge-waiting build holds no slot, so it keeps its word until the
      // pause is acknowledged; only the control changes (SPEC §14).
      await waitFor(() => latestDashboardFrame(term).includes('p cancel pause'))
      expect(latestDashboardFrame(term)).toMatch(/beta-work.*\(merge decision\) WAITING/)
      input.press('pause')
      input.press('hold')
      input.press('hold')
      await waitFor(async () => {
        const events = await fx.store.getEvents('beta-work')
        return (
          events.filter((event) =>
            [
              'build.pause-requested',
              'build.resume-requested',
              'build.hold-requested',
              'build.hold-requested',
            ].includes(event.type),
          ).length === 4
        )
      })
      await waitFor(() => /beta-work.*\(on hold\) WAITING/.test(latestDashboardFrame(term)))

      // Removing the selected final row chooses its predecessor, not a stale
      // row index. Let the polling projection reconcile, then p must target
      // alpha rather than the now-done beta.
      await fx.store.append('beta-work', {
        actor: { kind: 'dispatcher' },
        type: 'build.completed',
        payload: { outcome: 'merged' },
      })
      await new Promise((resolve) => setTimeout(resolve, 600))
      input.press('pause')
      await waitFor(async () =>
        (await fx.store.getEvents('alpha-work')).some(
          (event) => event.type === 'build.pause-requested',
        ),
      )
      input.press('interrupt')
      await run

      const alpha = await fx.store.getEvents('alpha-work')
      expect(alpha.at(-1)?.type).toBe('build.pause-requested')
      const commands = (await fx.store.getEvents('beta-work')).filter(
        (event) => event.actor.kind === 'human',
      )
      expect(commands.map((event) => event.type).slice(-4)).toEqual([
        'build.pause-requested',
        'build.resume-requested',
        'build.hold-requested',
        'build.hold-requested',
      ])
      expect(
        commands
          .slice(-4)
          .every((event) => event.actor.kind === 'human' && event.actor.user === 'dashboard-op'),
      ).toBe(true)
      expect(input.starts).toBe(1)
      expect(input.cleanups).toBe(1)
      expect(term.all()).toContain('\x1b[?25h')
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('an already-paused repository is visible on first paint and clears held state on resume', async () => {
    const fx = await makeFixture([], happyHandlers())
    const term = fakeTerminal()
    const input = fakeInput()
    let run: Promise<void> | undefined
    try {
      const slug = 'held-queued-work'
      const ticket = { source: 'fake', id: 'T-held', title: 'Held queued work' }
      await fx.store.createBuild({
        slug,
        repo: fx.origin,
        ticket,
        branch: `ab/${slug}`,
      })
      await fx.store.append(slug, {
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ticket, repo: fx.origin, baseBranch: 'main' },
      })
      await fx.store.ensureRepo(fx.origin)
      await fx.store.appendRepo(fx.origin, {
        actor: humanActor('other-operator'),
        type: 'dispatcher.pause-set',
        payload: { enabled: true },
      })
      await fx.store.appendRepo(fx.origin, {
        actor: humanActor('other-operator'),
        type: 'dispatcher.intake-set',
        payload: { enabled: false },
      })

      run = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'attaching-operator' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 60_000,
        wire: fx.wire,
        terminal: term,
        input,
      })

      await waitFor(() => {
        const frame = latestDashboardFrame(term)
        return (
          frame.includes('repository PAUSED') &&
          frame.includes('intake OFF') &&
          /T-held.*\(held\)\s+STARTING/.test(frame)
        )
      })
      const firstFrame = term.frames.find((frame) => stripAnsi(frame).includes('Autobuild'))
      expect(firstFrame).toBeDefined()
      expect(stripAnsi(firstFrame!)).toContain('repository PAUSED')
      expect(stripAnsi(firstFrame!)).toMatch(/T-held.*\(held\)\s+STARTING/)

      input.press('resume')
      await waitFor(() => {
        const frame = latestDashboardFrame(term)
        return (
          frame.includes('held-queued-work') &&
          frame.includes('intake ON') &&
          !frame.includes('repository PAUSED') &&
          !frame.includes('(held)')
        )
      })

      input.press('interrupt')
      await run
      run = undefined
      expect(fx.err).toEqual([])
    } finally {
      input.press('interrupt')
      await run?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('global p/r pause and resume every build and flip intake, leaving build-row p/r alone', async () => {
    const fx = await makeFixture(
      [
        readyTicket('T-alpha', { title: 'Alpha work' }),
        readyTicket('T-beta', { title: 'Beta work' }),
      ],
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('capacity = 1', 'capacity = 2'),
    )
    let run: Promise<void> | undefined
    const term = fakeTerminal()
    const input = fakeInput()
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })
      const slugs = (await fx.store.listBuilds()).map((record) => record.slug).sort()
      expect(slugs).toEqual(['alpha-work', 'beta-work'])

      const countCommands = async (slug: string, type: string): Promise<number> =>
        (await fx.store.getEvents(slug)).filter((event) => event.type === type).length
      const bothHave = async (type: string, n: number): Promise<boolean> =>
        (await countCommands('alpha-work', type)) === n &&
        (await countCommands('beta-work', type)) === n
      const ack = async (slug: string, type: 'build.paused' | 'build.resumed'): Promise<void> => {
        await fx.store.append(slug, { actor: KERNEL, type, payload: {} })
      }

      run = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'bulk-op' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 60_000,
        wire: fx.wire,
        terminal: term,
        input,
      })
      // The default selection is the global row, so no navigation is needed.
      await waitFor(() => /^ > Autobuild/m.test(latestDashboardFrame(term)))
      await waitFor(() => stripAnsi(term.all()).includes('alpha-work'))
      expect(latestDashboardFrame(term)).toContain('p pause all  r resume all')

      // Uppercase: the dashboard's keys are case-insensitive everywhere.
      input.text('P')
      await waitFor(() => bothHave('build.pause-requested', 1))
      await waitFor(() => latestDashboardFrame(term).includes('intake OFF'))
      await waitFor(() => latestDashboardFrame(term).includes('repository PAUSED'))
      expect(latestDashboardFrame(term)).not.toContain(
        'pause all: pause requested for 2 builds; queued builds held; intake OFF',
      )
      // The wiring assertion: the fact the dashboard writes is the one the
      // dispatcher reads, and it lands before intake.
      expect(await settingWrites(fx.store, fx.origin)).toEqual([
        ['dispatcher.pause-set', { enabled: true }],
        ['dispatcher.intake-set', { enabled: false }],
      ])
      // The repository facts carry the dashboard operator, like the build ones.
      expect(
        (await fx.store.getRepoEvents(fx.origin))
          .filter((event) => settingWritesFilter(event.type))
          .every((event) => event.actor.kind === 'human' && event.actor.user === 'bulk-op'),
      ).toBe(true)

      // No live runner in this fixture, so the kernel's acknowledgement — the
      // thing that actually settles a pause — is written explicitly.
      await ack('alpha-work', 'build.paused')
      await ack('beta-work', 'build.paused')
      await waitFor(() => {
        const frame = latestDashboardFrame(term)
        return /alpha-work.*PAUSED/.test(frame) && /beta-work.*PAUSED/.test(frame)
      })

      input.text('R')
      await waitFor(() => bothHave('build.resume-requested', 1))
      await waitFor(() => latestDashboardFrame(term).includes('intake ON'))
      expect(latestDashboardFrame(term)).not.toContain(
        'resume all: resume requested for 2 builds; queued builds released; intake ON',
      )
      expect(latestDashboardFrame(term)).not.toContain('repository PAUSED')
      expect(await settingWrites(fx.store, fx.origin)).toEqual([
        ['dispatcher.pause-set', { enabled: true }],
        ['dispatcher.intake-set', { enabled: false }],
        ['dispatcher.pause-set', { enabled: false }],
        ['dispatcher.intake-set', { enabled: true }],
      ])

      await ack('alpha-work', 'build.resumed')
      await ack('beta-work', 'build.resumed')
      await waitFor(() => {
        const frame = latestDashboardFrame(term)
        // Settled builds hold no slot: they read WAITING again, not RUNNING.
        return (
          /alpha-work.*\(merge decision\) WAITING/.test(frame) &&
          /beta-work.*\(merge decision\) WAITING/.test(frame)
        )
      })

      // A running build is the one state in which build-row `p` is offered. Intake
      // staying ON is the sharpest proof the per-build route ran, not the bulk.
      input.press('down')
      await waitFor(() => /^ > .*alpha-work/m.test(latestDashboardFrame(term)))
      input.press('pause')
      await waitFor(async () => (await countCommands('alpha-work', 'build.pause-requested')) === 2)
      await waitFor(() => {
        const frame = latestDashboardFrame(term)
        // Without a slot, alpha keeps its word until the pause is acknowledged.
        return (
          frame.includes('p cancel pause') &&
          /alpha-work.*\(merge decision\) WAITING/.test(frame) &&
          /beta-work.*\(merge decision\) WAITING/.test(frame)
        )
      })
      expect(await countCommands('beta-work', 'build.pause-requested')).toBe(1)
      expect(latestDashboardFrame(term)).toContain('intake ON')

      await ack('alpha-work', 'build.paused')
      await waitFor(() => /alpha-work.*PAUSED/.test(latestDashboardFrame(term)))
      input.press('resume')
      await waitFor(async () => (await countCommands('alpha-work', 'build.resume-requested')) === 2)
      expect(await countCommands('beta-work', 'build.resume-requested')).toBe(1)
      expect(latestDashboardFrame(term)).toContain('intake ON')

      input.press('interrupt')
      await run
      run = undefined

      const bulkWrites = (await fx.store.getEvents('beta-work')).filter(
        (event) => event.actor.kind === 'human',
      )
      expect(bulkWrites.map((event) => event.type)).toEqual([
        'build.pause-requested',
        'build.resume-requested',
      ])
      expect(
        bulkWrites.every((event) => event.actor.kind === 'human' && event.actor.user === 'bulk-op'),
      ).toBe(true)
      expect(fx.err).toEqual([])
    } finally {
      input.press('interrupt')
      await run?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('Enter is a read-only no-op on the Dispatcher and Harvest rows', async () => {
    const fx = await makeFixture([], happyHandlers())
    const term = fakeTerminal()
    const input = fakeInput()
    let run: Promise<void> | undefined
    try {
      await fx.store.ensureRepo(fx.origin)
      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.started',
        payload: {
          run: 'harvest_enter_noop',
          observations: [{ build: 'observed-build', seq: 1 }],
          scan: { kind: 'harvest-scan', rev: 0 },
        },
      })
      await fx.store.appendRepo(fx.origin, {
        actor: KERNEL,
        type: 'harvest.escalated',
        payload: {
          run: 'harvest_enter_noop',
          source: 'agent',
          reason: 'operator attention',
          observations: [{ build: 'observed-build', seq: 1 }],
        },
      })

      run = abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 60_000,
        wire: fx.wire,
        terminal: term,
        input,
      })
      await waitFor(() => /^ > Autobuild/m.test(latestDashboardFrame(term)))
      // Rendering starts concurrently with the first tick, so the first frame
      // can paint before that tick journals. Snapshot only after it completes;
      // the 60 s interval keeps a second tick out of the window.
      await waitFor(async () =>
        (await fx.store.getRepoEvents(fx.origin)).some(
          (event) => event.type === 'dispatcher.tick-completed',
        ),
      )
      const before = await fx.store.getRepoEvents(fx.origin)

      // Down/Up are serialization fences. If either preceding Enter opened a
      // nested view, these keys would move nested selection instead.
      input.press('enter')
      input.press('down')
      await waitFor(() => /^ > .*Harvest/m.test(latestDashboardFrame(term)))
      expect(latestPaintedFrame(term)).not.toContain('Transcript  ')

      input.press('enter')
      input.press('up')
      await waitFor(() => /^ > Autobuild/m.test(latestDashboardFrame(term)))
      expect(await fx.store.getRepoEvents(fx.origin)).toEqual(before)

      input.press('interrupt')
      await run
      run = undefined
      expect(fx.err).toEqual([])
    } finally {
      input.press('interrupt')
      await run?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('detail view routes hold and blocked resume to its build and Escape cancels only the modal', async () => {
    const fx = await makeFixture(
      readyTicket('T-detail-actions', { title: 'Detail actions' }),
      happyHandlers(),
    )
    const term = fakeTerminal(true, { columns: 160, rows: 60 })
    const input = fakeInput()
    let run: Promise<void> | undefined
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })
      await fx.store.append('detail-actions', {
        actor: KERNEL,
        type: 'finalize.started',
        payload: {},
      })
      await fx.store.append('detail-actions', {
        actor: agentActor('finalize', 's_detail_blocked'),
        type: 'escalation.raised',
        payload: {
          id: 'esc_detail_actions',
          phase: 'finalize',
          source: 'agent',
          question: 'Which detail action should resume this build?',
        },
      })

      run = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'detail-op' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 60_000,
        wire: fx.wire,
        terminal: term,
        input,
      })
      await waitFor(() => latestDashboardFrame(term).includes('detail-actions'))
      input.press('down')
      input.press('enter')
      await waitFor(() => latestPaintedFrame(term).includes('Build  detail-actions'))

      input.press('hold')
      await waitFor(async () =>
        (await fx.store.getEvents('detail-actions')).some(
          (event) =>
            event.type === 'build.hold-requested' &&
            event.actor.kind === 'human' &&
            event.actor.user === 'detail-op',
        ),
      )
      const afterAutoMerge = await fx.store.getEvents('detail-actions')

      input.press('resume')
      await waitFor(() => latestPaintedFrame(term).includes('Resume '))
      expect(await fx.store.getEvents('detail-actions')).toEqual(afterAutoMerge)
      expect(latestPaintedFrame(term)).toContain('Which detail action should resume this build?')

      input.press('escape')
      await waitFor(
        () =>
          latestPaintedFrame(term).includes('Build  detail-actions') &&
          !latestPaintedFrame(term).includes('Resume '),
      )
      expect(await fx.store.getEvents('detail-actions')).toEqual(afterAutoMerge)
      expect(latestPaintedFrame(term)).not.toContain('Autobuild')

      input.press('letter-a')
      await waitFor(() => latestPaintedFrame(term).includes('Abort detail-actions'))
      expect(await fx.store.getEvents('detail-actions')).toEqual(afterAutoMerge)
      input.press('escape')
      await waitFor(() => !latestPaintedFrame(term).includes('Abort detail-actions'))

      input.press('interrupt')
      await run
      run = undefined
      expect(fx.err).toEqual([])
    } finally {
      input.press('interrupt')
      await run?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('poll-time detail clamping uses the effective resume-panel projection without background drift', async () => {
    const fx = await makeFixture(
      readyTicket('T-resume-clamp', { title: 'Resume clamp' }),
      happyHandlers(),
    )
    const term = fakeTerminal(true, { columns: 120, rows: 16 })
    const input = fakeInput()
    const captures: Array<{
      model: DashboardModel
      width: number
      height: number
      storeRead: number
    }> = []
    let storeReads = 0
    const originalPosition = fx.store.getRepoChangePosition.bind(fx.store)
    fx.store.getRepoChangePosition = async (repo) => {
      const position = await originalPosition(repo)
      storeReads += 1
      return position
    }
    const renderer: DashboardRenderer = (model, opts) => {
      captures.push({
        model,
        width: dashboardContentWidth(opts.width),
        height: opts.height ?? Number.POSITIVE_INFINITY,
        storeRead: storeReads,
      })
      return renderDashboard(model, opts)
    }
    const latestDetail = (predicate: (model: DashboardModel) => boolean = () => true) =>
      [...captures]
        .reverse()
        .find((capture) => capture.model.view?.kind === 'detail' && predicate(capture.model))
    const waitForStorePaint = async (read: number) => {
      await waitFor(() =>
        captures.some(
          (capture) =>
            capture.storeRead >= read &&
            capture.height === paintableRows(term.rows) &&
            capture.model.view?.kind === 'detail',
        ),
      )
      return latestDetail()!
    }
    let run: Promise<void> | undefined
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })
      const question = Array.from(
        { length: 60 },
        (_, index) => `Long blocker detail line ${String(index + 1).padStart(2, '0')}`,
      ).join('\n')
      await fx.store.append('resume-clamp', {
        actor: agentActor('plan', 's_resume_clamp'),
        type: 'escalation.raised',
        payload: {
          id: 'esc_resume_clamp',
          phase: 'plan',
          source: 'agent',
          question,
        },
      })
      const before = await fx.store.getEvents('resume-clamp')

      run = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'dashboard-op' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 60_000,
        wire: fx.wire,
        terminal: term,
        input,
        resolveDashboardRenderer: () => renderer,
      })
      await waitFor(() => latestDashboardFrame(term).includes('resume-clamp'))
      input.press('down')
      input.press('enter')
      await waitFor(() => latestDetail() !== undefined)
      for (let index = 0; index < 100; index += 1) input.press('down')
      await waitFor(() => {
        const capture = latestDetail()
        if (capture?.model.view?.kind !== 'detail') return false
        const limit = detailScrollLimit(capture.model, capture.width, capture.height)
        return limit > 0 && capture.model.view.scroll === limit
      })

      input.press('resume')
      await waitFor(() => latestDetail((model) => model.resumeInput !== undefined) !== undefined)
      const opened = latestDetail((model) => model.resumeInput !== undefined)!
      if (opened.model.view?.kind !== 'detail') throw new Error('expected detail capture')
      const retained = opened.model.view.scroll
      expect(retained).toBeGreaterThan(0)

      // Find a resize where the offset is valid for the painted resume panel,
      // but not for the unoverlaid one-line detail legend. This is the exact
      // range in which clamping the durable projection would drift upward.
      let driftRows: number | undefined
      for (let rows = term.rows + 1; rows <= 100; rows += 1) {
        const height = paintableRows(rows)
        const effectiveLimit = detailScrollLimit(opened.model, opened.width, height)
        const durableLimit = detailScrollLimit(
          { ...opened.model, resumeInput: undefined },
          opened.width,
          height,
        )
        if (durableLimit < retained && retained <= effectiveLimit) {
          driftRows = rows
          break
        }
      }
      expect(driftRows).toBeDefined()
      Object.assign(term, { rows: driftRows! })

      const firstPoll = storeReads + 1
      const afterFirstPoll = await waitForStorePaint(firstPoll)
      expect(afterFirstPoll.model.view).toMatchObject({ kind: 'detail', scroll: retained })
      const secondPoll = storeReads + 1
      const afterSecondPoll = await waitForStorePaint(secondPoll)
      expect(afterSecondPoll.model.view).toMatchObject({ kind: 'detail', scroll: retained })

      // A genuinely stale offset still clamps against the modal geometry and
      // remains stable on the following poll.
      let clampRows: number | undefined
      let clampLimit = retained
      for (let rows = driftRows! + 1; rows <= 300; rows += 1) {
        const limit = detailScrollLimit(opened.model, opened.width, paintableRows(rows))
        if (limit < retained) {
          clampRows = rows
          clampLimit = limit
          break
        }
      }
      expect(clampRows).toBeDefined()
      Object.assign(term, { rows: clampRows! })
      const clampPoll = storeReads + 1
      const clamped = await waitForStorePaint(clampPoll)
      expect(clamped.model.view).toMatchObject({ kind: 'detail', scroll: clampLimit })
      const stablePoll = storeReads + 1
      const stable = await waitForStorePaint(stablePoll)
      expect(stable.model.view).toMatchObject({ kind: 'detail', scroll: clampLimit })

      // Escape removes the process-local overlay synchronously. The restored
      // detail controls get their own bound immediately, and the tail remains
      // reachable after returning to the original viewport.
      input.press('escape')
      await waitFor(() => latestDetail((model) => model.resumeInput === undefined) !== undefined)
      const restored = latestDetail((model) => model.resumeInput === undefined)!
      if (restored.model.view?.kind !== 'detail')
        throw new Error('expected restored detail capture')
      expect(restored.model.view.scroll).toBeLessThanOrEqual(
        detailScrollLimit(restored.model, restored.width, restored.height),
      )
      Object.assign(term, { rows: 16 })
      for (let index = 0; index < 100; index += 1) input.press('down')
      await waitFor(() => {
        const capture = latestDetail((model) => model.resumeInput === undefined)
        if (capture?.model.view?.kind !== 'detail' || capture.height !== paintableRows(term.rows)) {
          return false
        }
        const limit = detailScrollLimit(capture.model, capture.width, capture.height)
        return limit > 0 && capture.model.view.scroll === limit
      })
      expect(latestPaintedFrame(term)).toContain('runtime')
      expect(controlHistory(await fx.store.getEvents('resume-clamp'))).toEqual(
        controlHistory(before),
      )

      input.press('interrupt')
      await run
      run = undefined
      expect(fx.err).toEqual([])
    } finally {
      input.press('interrupt')
      await run?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('Enter drills into a build and pinned transcript without appending facts, then Escape restores the row', async () => {
    const fx = await makeFixture(
      readyTicket('T-drill', { title: 'Drilldown work' }),
      happyHandlers(),
    )
    let run: Promise<void> | undefined
    const input = fakeInput()
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })

      const term = fakeTerminal(true, { columns: 160, rows: 60 })
      run = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'reader' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 60_000,
        wire: fx.wire,
        terminal: term,
        input,
      })
      await waitFor(() => latestDashboardFrame(term).includes('drilldown-work'))
      input.press('down')
      await waitFor(() => /^ > .*drilldown-work/m.test(latestDashboardFrame(term)))
      const before = await fx.store.getEvents('drilldown-work')
      const repoBefore = await fx.store.getRepoEvents(fx.origin)

      input.press('enter')
      await waitFor(() => latestPaintedFrame(term).includes('Build  drilldown-work'))
      const detail = latestPaintedFrame(term)
      expect(detail).toContain('Pipeline')
      expect(detail).toContain('Sessions')
      expect(detail).toContain('runtime')
      expect(detail).not.toContain('Autobuild')

      // Outside the resume prompt `newline` drives the SAME action as `enter`.
      // That is the structural mitigation for the terminal seam now telling CR
      // from LF: if some terminal reports Return as LF, only the composer can
      // tell, and Enter cannot stop working anywhere else.
      input.press('escape')
      await waitFor(() => /^ > .*drilldown-work/m.test(latestDashboardFrame(term)))
      input.press('newline')
      await waitFor(() => latestPaintedFrame(term).includes('Build  drilldown-work'))

      input.press('enter')
      await waitFor(() => latestPaintedFrame(term).includes('Transcript  drilldown-work'))
      expect(latestPaintedFrame(term)).toContain('Producer boundary record')

      input.press('escape')
      await waitFor(() => latestPaintedFrame(term).includes('Build  drilldown-work'))
      input.press('escape')
      await waitFor(() => /^ > .*drilldown-work/m.test(latestDashboardFrame(term)))

      expect(controlHistory(await fx.store.getEvents('drilldown-work'))).toEqual(
        controlHistory(before),
      )
      expect(await fx.store.getRepoEvents(fx.origin)).toEqual(repoBefore)
      input.press('interrupt')
      await run
      run = undefined
      expect(fx.err).toEqual([])
    } finally {
      input.press('interrupt')
      await run?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('Enter on a session with a stream opens the read-only live view; every control key is inert; Escape returns to the same session', async () => {
    const fx = await makeFixture(readyTicket('T-watch', { title: 'Watch work' }), happyHandlers())
    let run: Promise<void> | undefined
    const input = fakeInput()
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })

      // Seed the live session: a build-scope stream plus its session.started
      // carrier, mid-turn — a prompt, reasoning, answer text, and a tool call
      // whose output has not landed yet.
      const stream = await fx.store.createStream(
        { kind: 'build', build: 'watch-work' },
        'session:s_watch',
      )
      await fx.store.appendStreamParts(stream.id, [
        sessionPart({
          session: 's_watch',
          role: 'implement',
          runner: 'pi',
          phase: 'implement',
          round: 1,
        }),
        promptPart('watch the limiter'),
        startPart('m1'),
        startStepPart(),
        reasoningStartPart('r1'),
        reasoningDeltaPart('r1', 'weighing the throttle window'),
        reasoningEndPart('r1'),
        textStartPart('t1'),
        textDeltaPart('t1', 'adding the limiter now'),
        toolInputPart('c1', 'bash', { command: 'bun test' }),
      ])
      await fx.store.append('watch-work', {
        actor: KERNEL,
        type: 'session.started',
        payload: {
          session: 's_watch',
          role: 'implement',
          runner: 'pi',
          phase: 'implement',
          round: 1,
          stream: stream.id,
        },
      })

      const term = fakeTerminal(true, { columns: 160, rows: 20 })
      run = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'reader' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 60_000,
        wire: fx.wire,
        terminal: term,
        input,
      })
      await waitFor(() => latestDashboardFrame(term).includes('watch-work'))
      input.press('down')
      await waitFor(() => /^ > .*watch-work/m.test(latestDashboardFrame(term)))
      input.press('enter')
      await waitFor(() => latestPaintedFrame(term).includes('Build  watch-work'))
      // Left/Right selection clamps at the last session — the live one.
      for (let index = 0; index < 30; index += 1) input.press('right')
      await waitFor(() => latestPaintedFrame(term).includes(`stream ${stream.id} (open)`))

      const before = await fx.store.getEvents('watch-work')
      const repoBefore = await fx.store.getRepoEvents(fx.origin)
      input.press('enter')
      await waitFor(() => latestPaintedFrame(term).includes('Session  watch-work'))
      const sessionFrame = latestPaintedFrame(term)
      expect(sessionFrame).toContain(`session s_watch · ${stream.id} · live`)
      expect(sessionFrame).toContain('implement · pi · phase implement (round 1)')
      expect(sessionFrame).toContain('Prompt: watch the limiter')
      expect(sessionFrame).toContain('~ weighing the throttle window')
      expect(sessionFrame).toContain('adding the limiter now')
      expect(sessionFrame).toContain('bash({"command":"bun test"})')
      expect(sessionFrame).toContain('waiting for output')
      expect(sessionFrame).toContain('following tail')

      // New parts appear within one poll interval while the view is open.
      await fx.store.appendStreamParts(stream.id, [
        toolOutputPart('c1', 'all green'),
        textDeltaPart('t1', ' with tests'),
      ])
      await waitFor(() => latestPaintedFrame(term).includes('all green'))
      expect(latestPaintedFrame(term)).not.toContain('waiting for output')

      // The view is strictly read-only: control keys append nothing, open no
      // abort confirmation, and leave the view open.
      for (const key of [
        'auto-merge',
        'intake',
        'pause',
        'resume',
        'letter-d',
        'letter-a',
        'harvest-gate',
        'enter',
      ] as const) {
        input.press(key)
      }
      input.text('x')
      input.paste('pasted')
      await new Promise((resolve) => setTimeout(resolve, 700))
      expect(controlHistory(await fx.store.getEvents('watch-work'))).toEqual(controlHistory(before))
      // The dispatcher's own passes keep writing in the background (a pass
      // that woke work settles with a further pass, #1493); the keys add nothing.
      const operatorEvents = (events: typeof repoBefore) =>
        events.filter((event) => event.actor.kind !== 'dispatcher')
      expect(operatorEvents(await fx.store.getRepoEvents(fx.origin))).toEqual(
        operatorEvents(repoBefore),
      )
      expect(latestPaintedFrame(term)).toContain('Session  watch-work')
      expect(latestPaintedFrame(term)).not.toContain('Abort watch-work')

      // Up off the tail pauses following (the legend says so); Down back to
      // the bottom resumes it. Grow the content beyond the 20-row viewport
      // first so there is a tail to leave.
      await fx.store.appendStreamParts(
        stream.id,
        Array.from({ length: 15 }, (_, index) => textDeltaPart(`u${index}`, `extra ${index}`)),
      )
      await waitFor(() => latestPaintedFrame(term).includes('extra 14'))
      input.press('up')
      await waitFor(() => latestPaintedFrame(term).includes('(paused)'))
      expect(latestPaintedFrame(term)).not.toContain('following tail')
      input.press('down')
      await waitFor(() => latestPaintedFrame(term).includes('following tail'))

      input.press('escape')
      await waitFor(() => latestPaintedFrame(term).includes('Build  watch-work'))
      // The same session stays selected; a selection move reveals its row
      // within the small viewport.
      input.press('right')
      await waitFor(() => latestPaintedFrame(term).includes(`stream ${stream.id} (open)`))
      expect(latestPaintedFrame(term)).toMatch(/>\s+implement phase implement round 1 runtime pi/)
      expect(controlHistory(await fx.store.getEvents('watch-work'))).toEqual(controlHistory(before))

      input.press('interrupt')
      await run
      run = undefined
      expect(fx.err).toEqual([])
    } finally {
      input.press('interrupt')
      await run?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('a closed session with a pruned chunk log renders the deposited document', async () => {
    const fx = await makeFixture(readyTicket('T-closed', { title: 'Closed work' }), happyHandlers())
    let run: Promise<void> | undefined
    const input = fakeInput()
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })

      const stream = await fx.store.createStream(
        { kind: 'build', build: 'closed-work' },
        'session:s_closed',
      )
      const parts = [
        sessionPart({ session: 's_closed', role: 'plan', runner: 'pi', phase: 'plan' }),
        promptPart('draft the plan'),
        startPart('m1'),
        textStartPart('t1'),
        textDeltaPart('t1', 'the finalized answer'),
        textEndPart('t1'),
        toolInputPart('c1', 'bash', { command: 'ls' }),
        toolOutputPart('c1', Array.from({ length: 12 }, (_, i) => `row-${i}`).join('\n')),
      ]
      await fx.store.appendStreamParts(stream.id, parts)
      const { document } = await assembleUIMessageDocument(parts)
      // The retention pruner removed the chunks: the artifact is all that is
      // left. Deposit it exactly as closeStream would.
      await fx.store.putArtifact('closed-work', {
        kind: `stream:${stream.id}`,
        content: JSON.stringify(document),
        metadata: { stream: stream.id },
      })
      await fx.store.closeStream(stream.id, 'completed')
      await fx.store.append('closed-work', {
        actor: KERNEL,
        type: 'session.started',
        payload: {
          session: 's_closed',
          role: 'plan',
          runner: 'pi',
          phase: 'plan',
          stream: stream.id,
        },
      })

      // The proxy stands in for the retention pruner: reads of this stream
      // return closed with no chunks, forcing the artifact fallback.
      const pruned = new Proxy(fx.store, {
        get(target, property) {
          if (property === 'readStream') {
            return async (streamId: string, opts?: { since?: number }) => {
              const read = await target.readStream(streamId, opts)
              return streamId === stream.id ? { ...read, chunks: [] } : read
            }
          }
          const value = Reflect.get(target, property, target) as unknown
          return typeof value === 'function' ? value.bind(target) : value
        },
      }) as typeof fx.store
      const wired = ((config, opts, state, plugins) => ({
        ...(
          fx.wire as unknown as (
            c: typeof config,
            o: typeof opts,
            s: typeof state,
            p: typeof plugins,
          ) => DispatchWiring
        )(config, opts, state, plugins),
        store: pruned,
      })) as DispatchOpts['wire']

      const term = fakeTerminal(true, { columns: 160, rows: 24 })
      run = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'reader' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 60_000,
        wire: wired,
        terminal: term,
        input,
      })
      await waitFor(() => latestDashboardFrame(term).includes('closed-work'))
      input.press('down')
      await waitFor(() => /^ > .*closed-work/m.test(latestDashboardFrame(term)))
      input.press('enter')
      await waitFor(() => latestPaintedFrame(term).includes('Build  closed-work'))
      for (let index = 0; index < 30; index += 1) input.press('right')
      await waitFor(() => latestPaintedFrame(term).includes(`stream ${stream.id} (closed)`))
      input.press('enter')
      await waitFor(() => latestPaintedFrame(term).includes('Session  closed-work'))
      const frame = latestPaintedFrame(term)
      expect(frame).toContain('Stream closed: completed')
      expect(frame).toContain('the finalized answer')
      // The document path renders the tool output with the row cap.
      expect(frame).toContain('bash({"command":"ls"})')
      expect(frame).toContain('… 4 more rows withheld')
      // No silent empty view: the artifact's content is on screen.
      expect(frame).toContain('Prompt: draft the plan')

      input.press('escape')
      await waitFor(() => latestPaintedFrame(term).includes('Build  closed-work'))
      input.press('interrupt')
      await run
      run = undefined
      expect(fx.err).toEqual([])
    } finally {
      input.press('interrupt')
      await run?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('an open-session transcript message clears when polling observes session.ended', async () => {
    const fx = await makeFixture(
      readyTicket('T-session-close', { title: 'Session close' }),
      happyHandlers(),
    )
    let run: Promise<void> | undefined
    const input = fakeInput()
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })
      await fx.store.append('session-close', {
        actor: KERNEL,
        type: 'session.started',
        payload: {
          session: 's_late_open',
          role: 'code-review',
          runner: 'scripted',
          phase: 'code-review',
          round: 2,
        },
      })

      // This UI fixture represents a live turn. An unleased open bracket after
      // a completed execution is now correctly reclaimed by the first sweep.
      expect(await fx.store.claimLease('session-close', 'transcript-fixture', 120_000)).toBe(true)

      const term = fakeTerminal(true, { columns: 160, rows: 16 })
      run = abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 60_000,
        // The fixture writes session events by hand, and those wake the
        // repository: one plain sleep keeps them from starting a tick.
        wakeCheckMs: 60_000,
        wire: fx.wire,
        terminal: term,
        input,
      })
      await waitFor(() => latestDashboardFrame(term).includes('session-close'))
      input.press('down')
      input.press('enter')
      await waitFor(() => latestPaintedFrame(term).includes('Build  session-close'))
      expect(latestPaintedFrame(term)).toContain('Pipeline')
      const beforeNavigation = await fx.store.getEvents('session-close')
      for (let index = 0; index < 30; index += 1) input.press('down')
      await waitFor(() => latestPaintedFrame(term).includes('Sessions'))
      for (let index = 0; index < 30; index += 1) input.press('up')
      await waitFor(() => latestPaintedFrame(term).includes('Pipeline'))
      expect(await fx.store.getEvents('session-close')).toEqual(beforeNavigation)
      Object.assign(term, { rows: 8 })

      // Detail Up/Down scrolls; Left/Right retains session selection and brings
      // the selected session back into this two-row body viewport. Its nonzero
      // offset leaves feedback appended after the selected session off-screen.
      for (let index = 0; index < 20; index += 1) input.press('right')
      await waitFor(() =>
        latestPaintedFrame(term).includes('code-review phase code-review round 2'),
      )
      const beforeFeedback = await fx.store.getEvents('session-close')
      input.press('enter')
      await waitFor(() =>
        latestPaintedFrame(term).includes(
          'Transcript unavailable while this session is still open.',
        ),
      )
      expect(await fx.store.getEvents('session-close')).toEqual(beforeFeedback)
      await new Promise((resolve) => setTimeout(resolve, 600))
      expect(latestPaintedFrame(term)).toContain(
        'Transcript unavailable while this session is still open.',
      )

      // Revealing is action-local: manual scrolling can immediately hide the
      // retained message, and neither a poll nor session navigation follows it.
      for (let index = 0; index < 3; index += 1) input.press('up')
      await waitFor(() => !latestPaintedFrame(term).includes('still open'))
      await new Promise((resolve) => setTimeout(resolve, 600))
      expect(latestPaintedFrame(term)).not.toContain('still open')
      expect(latestPaintedFrame(term)).not.toContain('code-review phase code-review round 2')
      input.press('right')
      await waitFor(() =>
        latestPaintedFrame(term).includes('code-review phase code-review round 2'),
      )
      expect(latestPaintedFrame(term)).not.toContain('still open')

      await fx.store.appendWithArtifacts(
        'session-close',
        [
          {
            kind: 'transcript',
            content: JSON.stringify({
              turns: [
                { prompt: 'review', text: 'finished', usage: { inputTokens: 1, outputTokens: 1 } },
              ],
            }),
          },
        ],
        ([transcript]) => ({
          actor: KERNEL,
          type: 'session.ended' as const,
          payload: {
            session: 's_late_open',
            transcript: { kind: transcript!.kind, rev: transcript!.revision },
            usage: { inputTokens: 1, outputTokens: 1, turns: 1 },
          },
        }),
      )
      await waitFor(() => !latestPaintedFrame(term).includes('still open'))
      expect(latestPaintedFrame(term)).toContain('tokens 1 in/1 out, 1 turns')

      await fx.store.append('session-close', {
        actor: KERNEL,
        type: 'session.started',
        payload: {
          session: 's_reclaimed',
          role: 'reconcile',
          runner: 'pi',
          phase: 'reconcile',
          round: 1,
        },
      })
      const resumeBoundary = (await fx.store.getEvents('session-close')).at(-1)!.seq
      await fx.store.append('session-close', {
        actor: KERNEL,
        type: 'session.ended',
        payload: {
          session: 's_reclaimed',
          outcome: 'reclaimed',
          reclaimedBy: { instance: 'runner-2', resumedFromSeq: resumeBoundary },
        },
      })
      Object.assign(term, { rows: 30 })
      await waitFor(() => latestPaintedFrame(term).includes('reconcile phase reconcile round 1'))
      input.press('right')
      await waitFor(() =>
        latestPaintedFrame(term).includes('>   reconcile phase reconcile round 1'),
      )
      expect(latestPaintedFrame(term)).toContain('reclaimed')
      expect(latestPaintedFrame(term)).toContain('transcript unavailable')
      input.press('enter')
      await waitFor(() =>
        latestPaintedFrame(term).includes(
          'This session was reclaimed by a recovering runner; transcript unavailable.',
        ),
      )
      await new Promise((resolve) => setTimeout(resolve, 600))
      expect(latestPaintedFrame(term)).toContain('reclaimed by a recovering runner')

      input.press('interrupt')
      await run
      run = undefined
      expect(fx.err).toEqual([])
    } finally {
      input.press('interrupt')
      await run?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('r on a blocked build opens input without writing; typed guidance answers it as the configured human', async () => {
    const fx = await makeFixture(
      readyTicket('T-guidance', { title: 'Guidance work' }),
      happyHandlers(),
    )
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })
      await fx.store.append('guidance-work', {
        actor: KERNEL,
        type: 'finalize.started',
        payload: {},
      })
      await fx.store.append('guidance-work', {
        actor: agentActor('finalize', 's_blocked'),
        type: 'escalation.raised',
        payload: {
          id: 'esc_guidance',
          phase: 'finalize',
          source: 'agent',
          question: 'Should finalize use the manual merge path?',
        },
      })
      const before = await fx.store.getEvents('guidance-work')

      const term = fakeTerminal()
      const input = fakeInput()
      const run = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'dashboard-op' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 60_000,
        wire: fx.wire,
        terminal: term,
        input,
      })
      await waitFor(() =>
        stripAnsi(term.all()).includes('Should finalize use the manual merge path?'),
      )
      input.press('down')
      await waitFor(() => /^ > .*guidance-work/m.test(stripAnsi(term.all())))

      input.press('resume')
      await waitFor(() => stripAnsi(term.all()).includes('Resume '))
      expect(controlHistory(await fx.store.getEvents('guidance-work'))).toHaveLength(
        controlHistory(before).length,
      )

      // Escape cancels the prompt: no event, the blocker stays visible, and the
      // draft is discarded (the answer below never contains it).
      input.text('do not submit this')
      input.press('escape')
      await waitFor(() => !latestPaintedFrame(term).includes('Resume '))
      await new Promise((resolve) => setTimeout(resolve, 30))
      expect(controlHistory(await fx.store.getEvents('guidance-work'))).toEqual(
        controlHistory(before),
      )
      expect(stripAnsi(term.all())).toContain('Should finalize use the manual merge path?')
      input.press('resume')
      await waitFor(() => latestPaintedFrame(term).includes('Resume '))

      // m/p/d are feedback characters while the modal is active, never global
      // actions. Backspace edits by code point before Enter submits.
      input.text('Use pmdX')
      input.press('backspace')
      input.text(' after checks. ')
      input.press('enter')
      await waitFor(async () =>
        (await fx.store.getEvents('guidance-work')).some(
          (event) => event.type === 'escalation.answered',
        ),
      )
      input.press('interrupt')
      await run

      const added = (await fx.store.getEvents('guidance-work')).slice(before.length)
      expect(added.filter((event) => event.type === 'escalation.answered')).toHaveLength(1)
      const answer = added.find((event) => event.type === 'escalation.answered')
      expect(answer?.actor).toEqual({ kind: 'human', user: 'dashboard-op' })
      expect(answer?.payload).toEqual({
        id: 'esc_guidance',
        answer: 'Use pmd after checks.',
        resolution: 'guidance',
      })
      expect(answer?.seq).toBeGreaterThan(before.at(-1)!.seq)
      expect(Date.parse(answer!.ts)).not.toBeNaN()
      expect(
        added.some((event) =>
          [
            'build.pause-requested',
            'build.auto-merge-requested',
            'build.auto-merge-cancelled',
          ].includes(event.type),
        ),
      ).toBe(false)
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  /** One blocked build with an open escalation, its dashboard running, its
   * resume prompt open, and nothing written yet. */
  async function promptOpen(
    fx: Awaited<ReturnType<typeof makeFixture>>,
    slug: string,
    question: string,
    escalationId: string,
  ) {
    await abDispatch({
      targetRepo: fx.checkout,
      env: {},
      exec: spawnExec,
      stdout: () => {},
      stderr: (line) => fx.err.push(line),
      once: true,
      wire: fx.wire,
    })
    await fx.store.append(slug, {
      actor: KERNEL,
      type: 'escalation.raised',
      payload: { id: escalationId, phase: 'plan', source: 'agent', question },
    })
    const before = await fx.store.getEvents(slug)
    const term = fakeTerminal()
    const input = fakeInput()
    const run = abDispatch({
      targetRepo: fx.checkout,
      env: { USER: 'dashboard-op' },
      exec: spawnExec,
      stdout: () => {},
      stderr: (line) => fx.err.push(line),
      intervalMs: 60_000,
      wire: fx.wire,
      terminal: term,
      input,
    })
    await waitFor(() => stripAnsi(term.all()).includes(question))
    input.press('down')
    await waitFor(() => new RegExp(`^ > .*${slug}`, 'm').test(stripAnsi(term.all())))
    input.press('resume')
    await waitFor(() => stripAnsi(term.all()).includes(`Resume ${slug}`))
    expect(controlHistory(await fx.store.getEvents(slug))).toHaveLength(
      controlHistory(before).length,
    )
    return { term, input, run, before }
  }

  test('guidance typed across a newline reaches the agent with its line structure intact', async () => {
    const fx = await makeFixture(
      readyTicket('T-multiline', { title: 'Multiline work' }),
      happyHandlers(),
    )
    try {
      const { term, input, run, before } = await promptOpen(
        fx,
        'multiline-work',
        'Which merge strategy should finalize use?',
        'esc_multiline',
      )

      input.text('first line')
      input.press('newline')
      input.text('second line')
      // Home/End are LOGICAL line bounds, so this edits the second line only.
      input.press('home')
      input.text('> ')
      input.press('end')
      await waitFor(() => stripAnsi(term.all()).includes('> second line'))
      // Up belongs to the composer while the prompt is open: it moves the
      // caret to the first line (clamped to its end), never the selected row.
      input.press('up')
      await new Promise((resolve) => setTimeout(resolve, 30))
      expect(stripAnsi(term.all())).toMatch(/^ > .*multiline-work/m)
      input.text('X')
      input.press('enter')

      await waitFor(async () =>
        (await fx.store.getEvents('multiline-work')).some(
          (event) => event.type === 'escalation.answered',
        ),
      )
      input.press('interrupt')
      await run

      const added = (await fx.store.getEvents('multiline-work')).slice(before.length)
      const answers = added.filter((event) => event.type === 'escalation.answered')
      // Same event type, same id, same resolution vocabulary as the one-line
      // prompt wrote — the write path is untouched.
      expect(answers).toHaveLength(1)
      expect(answers[0]?.payload).toEqual({
        id: 'esc_multiline',
        answer: 'first lineX\n> second line',
        resolution: 'guidance',
      })
      expect(answers[0]?.actor).toEqual({ kind: 'human', user: 'dashboard-op' })
      // The selection never left the build row, so no other build's controls
      // were ever addressed.
      expect(stripAnsi(term.all())).not.toMatch(/^ > Autobuild/m)
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('a multi-line paste inserts wholly without submitting, and Enter then sends all of it', async () => {
    const fx = await makeFixture(readyTicket('T-paste', { title: 'Paste work' }), happyHandlers())
    try {
      const { term, input, run, before } = await promptOpen(
        fx,
        'paste-work',
        'Which reconciliation approach should the agent take?',
        'esc_paste',
      )

      const pasted =
        'rebase onto main — “safe”\nkeep 日本語 and naïve intact\nre-run verify:test 🇺🇸 👨‍👩‍👧‍👦'
      input.paste(pasted)
      await waitFor(() => stripAnsi(term.all()).includes('re-run verify:test'))
      // No part of the paste is interpreted as submit, however many line
      // breaks it carries.
      await new Promise((resolve) => setTimeout(resolve, 30))
      expect(controlHistory(await fx.store.getEvents('paste-work'))).toHaveLength(
        controlHistory(before).length,
      )

      input.press('enter')
      await waitFor(async () =>
        (await fx.store.getEvents('paste-work')).some(
          (event) => event.type === 'escalation.answered',
        ),
      )
      input.press('interrupt')
      await run

      const answer = (await fx.store.getEvents('paste-work'))
        .slice(before.length)
        .find((event) => event.type === 'escalation.answered')
      // Asserted against the EXACT pasted text, so a cap or a dropped tail
      // fails here too.
      expect(answer?.payload).toEqual({
        id: 'esc_paste',
        answer: pasted,
        resolution: 'guidance',
      })
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('blank blocked resume retries every captured source and also unpauses a paused+blocked build', async () => {
    const fx = await makeFixture(readyTicket('T-retry', { title: 'Retry work' }), happyHandlers())
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })
      await fx.store.append('retry-work', {
        actor: KERNEL,
        type: 'finalize.started',
        payload: {},
      })
      for (const [id, source] of [
        ['esc_agent', 'agent'],
        ['esc_stall', 'stall'],
        ['esc_policy', 'policy'],
      ] as const) {
        await fx.store.append('retry-work', {
          actor: source === 'agent' ? agentActor('finalize', 's_blocked') : KERNEL,
          type: 'escalation.raised',
          payload: {
            id,
            phase: 'finalize',
            source,
            ...(source === 'policy' ? { policyCause: 'phase-attempt-limit' as const } : {}),
            question: `${source} blocker remains unresolved`,
          },
        })
      }
      await fx.store.append('retry-work', {
        actor: KERNEL,
        type: 'build.paused',
        payload: {},
      })
      const before = await fx.store.getEvents('retry-work')

      const input = fakeInput()
      const term = fakeTerminal()
      const run = abDispatch({
        targetRepo: fx.checkout,
        env: {}, // stable fallback user: dashboard
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 60_000,
        wire: fx.wire,
        terminal: term,
        input,
      })
      await waitFor(() => input.starts === 1)
      await new Promise((resolve) => setTimeout(resolve, 20))
      input.press('down')
      await waitFor(() => /^ > .*retry-work/m.test(stripAnsi(term.all())))
      input.press('resume')
      await waitFor(() => stripAnsi(term.all()).includes('Resume '))
      input.text('   ')
      input.press('enter')
      await waitFor(async () => {
        const added = (await fx.store.getEvents('retry-work')).slice(before.length)
        return (
          added.filter((event) => event.type === 'escalation.answered').length === 3 &&
          added.some((event) => event.type === 'build.resume-requested')
        )
      })
      input.press('interrupt')
      await run

      const added = (await fx.store.getEvents('retry-work')).slice(before.length)
      const answers = added.filter((event) => event.type === 'escalation.answered')
      expect(answers.map((event) => event.payload.id)).toEqual([
        'esc_agent',
        'esc_stall',
        'esc_policy',
      ])
      expect(
        answers.every(
          (event) =>
            event.payload.resolution === 'retry' &&
            event.payload.answer.toLowerCase().includes('no feedback') &&
            event.actor.kind === 'human' &&
            event.actor.user === 'dashboard',
        ),
      ).toBe(true)
      expect(added.map((event) => event.type).slice(-1)).toEqual(['build.resume-requested'])
      expect(added.some((event) => event.type === 'build.pause-requested')).toBe(false)
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('native enable failure after finalize is retried by the janitor and a hold withdraws consent', async () => {
    const fx = await makeFixture(
      readyTicket('T-finalize-retry', { title: 'Finalize retry' }),
      happyHandlers(),
    )
    const run = () =>
      abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })
    try {
      await run()
      const slug = 'finalize-retry'
      await fx.store.append(slug, {
        actor: { kind: 'human', user: 'operator' },
        type: 'build.auto-merge-requested',
        payload: {},
      })
      const set = fx.forge.setAutoMerge.bind(fx.forge)
      fx.forge.setAutoMerge = async (...args) => {
        if (args[2]) throw new Error('permission denied enabling native auto-merge')
        return set(...args)
      }
      await run()
      expect(fx.err.join(' ')).toContain('permission denied enabling native auto-merge')
      await fx.store.append(slug, {
        actor: { kind: 'human', user: 'operator' },
        type: 'build.hold-requested',
        payload: {},
      })
      await run()
      const events = await fx.store.getEvents(slug)
      expect(events.filter((event) => event.type === 'finalize.completed')).toHaveLength(1)
      expect(events.some((event) => event.type === 'escalation.raised')).toBe(false)
      expect(fx.forge.isAutoMergeEnabled(1)).toBe(false)
      expect(reduceBuild(events).landing?.command?.kind).toBe('hold')
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('r on an authoritatively paused build writes resume-requested while p is inert', async () => {
    const fx = await makeFixture(readyTicket('T-paused', { title: 'Paused work' }), happyHandlers())
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })
      await fx.store.append('paused-work', {
        actor: { kind: 'kernel' },
        type: 'build.paused',
        payload: {},
      })

      const input = fakeInput()
      const term = fakeTerminal()
      const run = abDispatch({
        targetRepo: fx.checkout,
        env: {}, // stable nonempty fallback actor
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 60_000,
        wire: fx.wire,
        terminal: term,
        input,
      })
      await waitFor(() => input.starts === 1)
      // Let the initial projection establish the global selection, then move
      // to the build row before applying its contextual action.
      await new Promise((resolve) => setTimeout(resolve, 20))
      input.press('down')
      await waitFor(() => /^ > .*paused-work/m.test(latestDashboardFrame(term)))
      const beforePauseKey = await fx.store.getEvents('paused-work')
      input.press('pause')
      input.press('up')
      await waitFor(() => /^ > Autobuild/m.test(latestDashboardFrame(term)))
      input.press('down')
      await waitFor(() => /^ > .*paused-work/m.test(latestDashboardFrame(term)))
      expect(await fx.store.getEvents('paused-work')).toEqual(beforePauseKey)
      input.press('resume')
      await waitFor(async () =>
        (await fx.store.getEvents('paused-work')).some(
          (event) => event.type === 'build.resume-requested',
        ),
      )
      input.press('interrupt')
      await run

      const resume = (await fx.store.getEvents('paused-work')).find(
        (event) => event.type === 'build.resume-requested',
      )
      expect(resume?.actor).toEqual({ kind: 'human', user: 'dashboard' })
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('a on a paused list row requires confirmation, Escape cancels, and Enter attributes abort', async () => {
    const fx = await makeFixture(
      readyTicket('T-abort-list', { title: 'Abort list' }),
      happyHandlers(),
    )
    const input = fakeInput()
    const term = fakeTerminal(true, { columns: 160, rows: 40 })
    let run: Promise<void> | undefined
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })
      const slug = (await fx.store.listBuilds())[0]!.slug
      await fx.store.append(slug, { actor: KERNEL, type: 'build.paused', payload: {} })

      run = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'abort-list-op' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 60_000,
        wire: fx.wire,
        terminal: term,
        input,
      })
      await waitFor(() => latestDashboardFrame(term).includes(slug))
      input.press('down')
      await waitFor(() => new RegExp(`^ > .*${slug}`, 'm').test(latestDashboardFrame(term)))

      input.press('letter-a')
      await waitFor(() => latestDashboardFrame(term).includes(`Abort ${slug}`))
      expect(
        (await fx.store.getEvents(slug)).some((event) => event.type === 'build.abort-requested'),
      ).toBe(false)
      input.press('escape')
      await waitFor(() => !latestDashboardFrame(term).includes(`Abort ${slug}`))
      expect(
        (await fx.store.getEvents(slug)).some((event) => event.type === 'build.abort-requested'),
      ).toBe(false)

      input.press('letter-a')
      await waitFor(() => latestDashboardFrame(term).includes(`Abort ${slug}`))
      input.press('enter')
      await waitFor(async () =>
        (await fx.store.getEvents(slug)).some((event) => event.type === 'build.abort-requested'),
      )
      const request = (await fx.store.getEvents(slug)).find(
        (event) => event.type === 'build.abort-requested',
      )
      expect(request?.actor).toEqual({ kind: 'human', user: 'abort-list-op' })
      input.press('interrupt')
      await run
      run = undefined
    } finally {
      input.press('interrupt')
      await run?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('a enters confirmation from build detail and stale terminalization clears it', async () => {
    const fx = await makeFixture(
      readyTicket('T-abort-detail', { title: 'Abort detail' }),
      happyHandlers(),
    )
    const input = fakeInput()
    const term = fakeTerminal(true, { columns: 160, rows: 40 })
    let run: Promise<void> | undefined
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })
      const slug = (await fx.store.listBuilds())[0]!.slug
      run = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'abort-detail-op' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 60_000,
        wire: fx.wire,
        terminal: term,
        input,
      })
      await waitFor(() => latestDashboardFrame(term).includes(slug))
      input.press('down')
      input.press('enter')
      await waitFor(() => stripAnsi(term.all()).includes(`Build  ${slug}`))
      input.press('letter-a')
      await waitFor(() => latestPaintedFrame(term).includes(`Abort ${slug}`))

      await fx.store.append(slug, {
        actor: DISPATCHER,
        type: 'build.completed',
        payload: { outcome: 'abandoned' },
      })
      await waitFor(() => !latestPaintedFrame(term).includes(`Abort ${slug}`))
      // Terminalization also leaves the drilled-in detail for the active list.
      await waitFor(
        () =>
          /^ > Autobuild/m.test(latestPaintedFrame(term)) &&
          !latestPaintedFrame(term).includes(`Build  ${slug}`),
      )
      expect(latestPaintedFrame(term)).toContain('no active builds')
      input.press('enter')
      await new Promise((resolve) => setTimeout(resolve, 20))
      expect(
        (await fx.store.getEvents(slug)).some((event) => event.type === 'build.abort-requested'),
      ).toBe(false)
      input.press('interrupt')
      await run
      run = undefined
      expect(fx.err).toEqual([])
    } finally {
      input.press('interrupt')
      await run?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('external abort progress persists through acknowledgement and cleanup with inert row controls', async () => {
    const fx = await makeFixture(
      readyTicket('T-abort-progress', { title: 'Abort progress' }),
      happyHandlers(),
    )
    const input = fakeInput()
    const term = fakeTerminal(true, { columns: 160, rows: 40 })
    let run: Promise<void> | undefined
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })
      const record = (await fx.store.listBuilds())[0]!
      const slug = record.slug
      run = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'dashboard-op' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 60_000,
        wire: fx.wire,
        terminal: term,
        input,
      })
      await waitFor(() => latestDashboardFrame(term).includes(slug))
      input.press('down')
      input.press('enter')
      await waitFor(() => latestPaintedFrame(term).includes(`Build  ${slug}`))

      // A process-local prompt must disappear when a different process records
      // durable abort intent; the same repaint shows the first progress stage.
      input.press('letter-a')
      await waitFor(() => latestPaintedFrame(term).includes(`Abort ${slug}`))
      await fx.store.append(slug, {
        actor: humanActor('cli-operator'),
        type: 'build.abort-requested',
        payload: {},
      })
      // A merge-waiting build holds no slot, so it keeps its word until the
      // abort is acknowledged (SPEC §14); the progress stage still shows.
      await waitFor(() => {
        const frame = latestPaintedFrame(term)
        return (
          frame.includes('waiting for running work to stop') &&
          !frame.includes(`Abort ${slug} and delete`)
        )
      })
      let frame = latestPaintedFrame(term)
      expect(frame).toContain('status WAITING (merge decision)')
      expect(frame).not.toMatch(/\b[prda] (?:pause|cancel pause|resume|discard|abort)\b/)

      const afterRequest = await fx.store.getEvents(slug)
      input.press('pause')
      input.press('resume')
      input.press('letter-d')
      input.press('letter-a')
      await new Promise((resolve) => setTimeout(resolve, 30))
      expect(await fx.store.getEvents(slug)).toEqual(afterRequest)
      expect(latestPaintedFrame(term)).not.toContain(`Abort ${slug} and delete`)

      await fx.store.append(slug, { actor: KERNEL, type: 'build.aborted', payload: {} })
      await waitFor(() => latestPaintedFrame(term).includes('status CLEANING'))
      frame = latestPaintedFrame(term)
      expect(frame).toContain(`Build  ${slug}`)
      expect(frame).toContain('abort cleanup pending or in progress')

      await fx.store.append(slug, {
        actor: DISPATCHER,
        type: 'abort.remote-branch-deleted',
        payload: { branch: record.branch! },
      })
      await waitFor(() => latestPaintedFrame(term).includes('status CLEANING'))
      expect(latestPaintedFrame(term)).toContain(`Build  ${slug}`)

      await fx.store.append(slug, {
        actor: DISPATCHER,
        type: 'build.completed',
        payload: { outcome: 'abandoned' },
      })
      await waitFor(() => !latestPaintedFrame(term).includes(slug))
      expect(latestPaintedFrame(term)).toContain('active 0/1')

      input.press('interrupt')
      await run
      run = undefined
    } finally {
      input.press('interrupt')
      await run?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('d discards the selected queued row with dashboard attribution', async () => {
    const ticket = readyTicket('T-discard-key', { title: 'Discard key' })
    const fx = await makeFixture(ticket, {})
    const input = fakeInput()
    const term = fakeTerminal(true, { columns: 160, rows: 40 })
    let run: Promise<void> | undefined
    try {
      await fx.tickets.claim(ticket.ref.id)
      await fx.store.createBuild({
        slug: 'discard-key',
        repo: fx.origin,
        ticket: ticket.ref,
        branch: 'ab/discard-key',
      })
      await fx.store.append('discard-key', {
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ticket: ticket.ref, repo: fx.origin, baseBranch: 'main' },
      })
      const wiring = fx.wire()
      wiring.workspaces.provision = async () => {
        throw new Error('permanent workspace failure')
      }

      run = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'discard-op' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intake: false,
        intervalMs: 60_000,
        wire: () => wiring,
        terminal: term,
        input,
      })
      await waitFor(() => latestDashboardFrame(term).includes('discard-key'))
      input.press('down')
      await waitFor(() => /^ > .*discard-key/m.test(latestDashboardFrame(term)))
      expect(latestDashboardFrame(term)).toContain('a abort')
      expect(latestDashboardFrame(term)).toContain('d discard')
      input.press('letter-a')
      await waitFor(() => latestDashboardFrame(term).includes('Abort discard-key'))
      expect(
        (await fx.store.getEvents('discard-key')).some(
          (event) => event.type === 'build.abort-requested',
        ),
      ).toBe(false)
      input.press('escape')
      input.press('letter-d')
      await waitFor(async () =>
        (await fx.store.getEvents('discard-key')).some(
          (event) => event.type === 'build.discard-requested',
        ),
      )
      const request = (await fx.store.getEvents('discard-key')).find(
        (event) => event.type === 'build.discard-requested',
      )
      expect(request?.actor).toEqual({ kind: 'human', user: 'discard-op' })
      input.press('interrupt')
      await run
      run = undefined
    } finally {
      input.press('interrupt')
      await run?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('explicit intake and global i persist, a no-flag restart reuses them, and d stays inert on global', async () => {
    const scanClock = manualClock()
    const fx = await makeFixture(
      readyTicket('T-intake-off', { body: 'not a conforming spec' }),
      {},
      DISPATCH_CONFIG_TOML,
      scanClock,
    )
    try {
      const input = fakeInput()
      const term = fakeTerminal()
      let sleeps = 0
      await abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'intake-op' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intake: false,
        intervalMs: 1,
        sleep: async () => {
          scanClock.advance(60_000)
          sleeps += 1
          if (sleeps === 1) {
            expect(fx.tickets.claims).toEqual([])
            expect(stripAnsi(term.all())).toContain('intake OFF')
            input.press('letter-d')
            await new Promise((resolve) => setTimeout(resolve, 0))
            expect(stripAnsi(term.all())).toContain('intake OFF')
            input.press('intake')
            await waitFor(
              async () => reduceDispatchSettings(await fx.store.getRepoEvents(fx.origin)).intake,
            )
            await waitFor(() => latestDashboardFrame(term).includes('intake ON'))
          } else {
            input.press('interrupt')
          }
        },
        wire: fx.wire,
        terminal: term,
        input,
      })
      expect(fx.tickets.claims).toEqual(['T-intake-off'])
      expect(
        (await fx.store.getRepoEvents(fx.origin))
          .filter((event) => event.type === 'dispatcher.intake-set')
          .map((event) => ({ actor: event.actor, enabled: event.payload.enabled })),
      ).toEqual([
        { actor: { kind: 'human', user: 'intake-op' }, enabled: false },
        { actor: { kind: 'human', user: 'intake-op' }, enabled: true },
      ])

      // A new DispatchLoop samples the toggled ON value. A newly ready ticket
      // is claimed on its first tick without another operator toggle.
      scanClock.advance(60_000)
      fx.tickets.add(readyTicket('T-fresh', { body: 'still nonconforming' }))
      const freshInput = fakeInput()
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 1,
        sleep: async () => freshInput.press('interrupt'),
        wire: fx.wire,
        terminal: fakeTerminal(),
        input: freshInput,
      })
      expect(fx.tickets.claims).toEqual(['T-intake-off', 'T-fresh'])
    } finally {
      await fx.cleanup()
    }
  }, 30_000)
})

/**
 * The legacy dashboard's bounded repository read (AUT-545). The in-process
 * DispatchLoop's per-frame journal read must be the AUT-489 bounded subset —
 * never a from-zero full-journal read — in steady state, in --once, and over a
 * journal with no record yet; and the frame it renders must be indistinguishable
 * from the full-journal projection for the frame's consumers.
 */
describe('abDispatch legacy dashboard reads the bounded journal subset (AUT-545)', () => {
  /** A counting proxy over the fixture store: records every repository-journal
   * read by shape. `getRepo` is the helper's missing-record probe, so a read
   * path through `readRepoEventsIfRecorded` shows up as exactly one `getRepo`
   * plus one `getRepoStateEvents` per frame; a full per-frame read would show
   * up as `getRepoEvents` calls with from-zero reads (all repo events). */
  function countingStore(store: MemoryBuildStore): {
    store: BuildStore
    fullFromZeroReads: () => number
    stateReads: () => number
    repoProbes: () => number
  } {
    let fullFromZero = 0
    let state = 0
    let probes = 0
    const proxied = new Proxy(store, {
      get(target, property) {
        if (property === 'getRepoEvents') {
          return async (repo: string, sinceSeq = 0) => {
            if (sinceSeq === 0) fullFromZero += 1
            return target.getRepoEvents(repo, sinceSeq)
          }
        }
        if (property === 'getRepoStateEvents') {
          return async (repo: string) => {
            state += 1
            return target.getRepoStateEvents(repo)
          }
        }
        if (property === 'getRepo') {
          return async (repo: string) => {
            probes += 1
            return target.getRepo(repo)
          }
        }
        const value = Reflect.get(target, property, target) as unknown
        return typeof value === 'function' ? value.bind(target) : value
      },
    }) as BuildStore
    return {
      store: proxied,
      fullFromZeroReads: () => fullFromZero,
      stateReads: () => state,
      repoProbes: () => probes,
    }
  }

  /** Wrap the fixture's wire so abDispatch reads the counting proxy. */
  function wired(fx: Fixture, counted: BuildStore): DispatchOpts['wire'] {
    return ((config, opts, state, plugins) => ({
      ...(
        fx.wire as unknown as (
          c: typeof config,
          o: typeof opts,
          s: typeof state,
          p: typeof plugins,
        ) => DispatchWiring
      )(config, opts, state, plugins),
      store: counted,
    })) as DispatchOpts['wire']
  }

  test('watch-mode steady-state frames never re-read the full journal', async () => {
    const fx = await makeFixture(readyTicket('T-bounded'), happyHandlers())
    const term = fakeTerminal()
    const input = fakeInput()
    const counted = countingStore(fx.store)
    const time = new FakeRefreshScheduler()
    let run: Promise<void> | undefined
    try {
      run = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'bounded-op' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 20,
        wire: wired(fx, counted.store),
        terminal: term,
        input,
        refreshScheduler: time,
      })
      // A live dashboard frame proves renderOnce ran at least once; stepping
      // the refresh clock then releases idle discovery (up to five seconds)
      // and live refreshes without waiting them out.
      await waitFor(() => latestDashboardFrame(term).includes('Autobuild'))
      const framesAfterFirst = term.frames.length
      await waitFor(async () => {
        await time.advance(1_000)
        return term.frames.length >= framesAfterFirst + 10
      }, 10_000)

      // Every repository read the frames issued was bounded: no from-zero
      // full-journal read at all. The helper's probe + subset pair is what
      // the frames DID issue (at least one per frame).
      expect(counted.fullFromZeroReads()).toBe(0)
      expect(counted.stateReads()).toBe(0)
      expect(counted.repoProbes()).toBeGreaterThanOrEqual(1)

      input.press('interrupt')
      await run
      run = undefined
      expect(fx.err).toEqual([])
    } finally {
      input.press('interrupt')
      await run?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('--once renders its snapshot through the bounded read too', async () => {
    const fx = await makeFixture(readyTicket('T-once-bounded'), happyHandlers())
    const term = fakeTerminal()
    const counted = countingStore(fx.store)
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: wired(fx, counted.store),
        terminal: term,
      })
      // The snapshot frame painted from the bounded subset; the full journal
      // was never read from zero.
      expect(latestDashboardFrame(term)).toContain('Autobuild')
      expect(counted.fullFromZeroReads()).toBe(0)
      expect(counted.stateReads()).toBe(0)
      expect(fx.err).toEqual([])
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('a repository with no journal record renders the empty frame and creates none (AUT-524)', async () => {
    const fx = await makeFixture([], happyHandlers())
    const term = fakeTerminal()
    const input = fakeInput()
    const counted = countingStore(fx.store)
    let run: Promise<void> | undefined
    try {
      run = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'empty-op' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 20,
        wire: wired(fx, counted.store),
        terminal: term,
        input,
      })
      await waitFor(() => latestDashboardFrame(term).includes('Autobuild'))
      // The frame painted before any journal record existed — the read path's
      // missing-record treatment is the helper's read-only empty journal. The
      // dispatcher's own lease/tick machinery may create the record later in
      // the tick, so the assertion is about the FRAME, not the store's final
      // state: the frame painted without a record and the reads that produced
      // it were probe + bounded subset, never a full journal read.
      expect(counted.fullFromZeroReads()).toBe(0)
      expect(counted.repoProbes()).toBeGreaterThanOrEqual(1)

      input.press('interrupt')
      await run
      run = undefined
      expect(fx.err).toEqual([])
    } finally {
      input.press('interrupt')
      await run?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)

  test('frame equivalence: harvest and settings fields match the full-journal projection', async () => {
    const fx = await makeFixture(readyTicket('T-equiv'), happyHandlers())
    const term = fakeTerminal()
    const input = fakeInput()
    const repo = fx.origin
    let run: Promise<void> | undefined
    try {
      // Seed the journal with durable facts the frame renders — an escalated
      // harvest run plus settings — burying them under run-scoped noise.
      await fx.store.ensureRepo(repo)
      await fx.store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'dispatcher.run-started',
        payload: {
          run: 'noise-run',
          pid: 1,
          effectiveConfig: { kind: 'dispatcher-config', rev: 1 },
          roleWarnings: [],
        },
      })
      await fx.store.appendRepo(repo, {
        actor: humanActor('op'),
        type: 'dispatcher.intake-set',
        payload: { enabled: false },
      })
      await fx.store.appendRepo(repo, {
        actor: humanActor('op'),
        type: 'dispatcher.auto-merge-default-set',
        payload: { enabled: true },
      })
      await fx.store.appendRepo(repo, {
        actor: KERNEL,
        type: 'harvest.started',
        payload: {
          run: 'equiv-run',
          observations: [{ build: 'observed-build', seq: 1 }],
          scan: { kind: 'harvest-scan', rev: 0 },
        },
      })
      await fx.store.appendRepo(repo, {
        actor: KERNEL,
        type: 'harvest.escalated',
        payload: {
          run: 'equiv-run',
          source: 'stall',
          reason: 'no progress for 3 rounds',
          round: 1,
          observations: [{ build: 'observed-build', seq: 1 }],
        },
      })
      await fx.store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'dispatcher.tick-started',
        payload: { run: 'noise-run' },
      })
      await fx.store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'dispatcher.tick-completed',
        payload: {
          run: 'noise-run',
          queued: 0,
          counters: {
            merged: 0,
            closed: 0,
            conflicted: 0,
            abandoned: 0,
            discarded: 0,
            janitorFailed: 0,
            recovered: 0,
            dispatchFailed: 0,
            resumed: 0,
            swept: 0,
            dispatched: 0,
            authored: 0,
            bounced: 0,
            claimRaces: 0,
            invalidTickets: 0,
            dependencyBlocked: 0,
            harvestStarted: 0,
            harvestResumed: 0,
            harvestCompleted: 0,
            harvestEscalated: 0,
            harvestFailed: 0,
          },
          janitorDiagnostics: [],
          ticketDiagnostics: [],
          dependencyDiagnostics: [],
        },
      })
      const full = await fx.store.getRepoEvents(repo)
      const expectedHarvest = projectHarvest(full)
      const expectedSettings = reduceDispatchSettings(full)

      run = abDispatch({
        targetRepo: fx.checkout,
        env: { USER: 'equiv-op' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        intervalMs: 20,
        wire: wired(fx, countingStore(fx.store).store),
        terminal: term,
        input,
      })
      await waitFor(() => latestDashboardFrame(term).includes('Autobuild'))

      // The painted frame itself: the harvest row and the settings chrome the
      // bounded read produced must equal what the full journal projects.
      const frame = latestDashboardFrame(term)
      expect(frame).toContain('Harvest')
      expect(frame).toContain('ESCALATED')
      expect(frame).toContain('no progress for 3 rounds')
      expect(frame).toContain('intake OFF')
      expect(frame).not.toContain('auto merge ON')
      expect(expectedHarvest?.run).toBe('equiv-run')
      expect(expectedSettings).toEqual({ intake: false, paused: false, defaultAutoMerge: true })

      input.press('interrupt')
      await run
      run = undefined
      expect(fx.err).toEqual([])
    } finally {
      input.press('interrupt')
      await run?.catch(() => {})
      await fx.cleanup()
    }
  }, 30_000)
})

/**
 * Startup role-key diagnostics (SPEC §9). These reach the operator through the
 * seam `ab dispatch` already uses for configuration-level notices, and both
 * surfaces get the IDENTICAL strings in full — stderr writes them verbatim, the
 * dashboard wraps them into its warning region. No fixture here dispatches a
 * build: the diagnostic is emitted before the first tick and is what is under
 * test.
 */
describe('abDispatch: deprecated [[landing]] notices are bounded', () => {
  // The build branch is cut from this main, so every phase launch resolves an
  // in-flight branch config that still declares `landing`.
  const LEGACY = DISPATCH_CONFIG_TOML.replace('[[merge]]', '[[landing]]')
  const landingLines = (lines: readonly string[]) =>
    lines.filter((line) => line.includes('[[landing]] is deprecated'))

  test('headless dispatch warns once at startup, not per phase launch', async () => {
    const error = spyOn(console, 'error').mockImplementation(() => {})
    const fx = await makeFixture(readyTicket('T-landing'), happyHandlers(), LEGACY)
    const stop = new AbortController()
    let slug: string | undefined
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        signal: stop.signal,
        intervalMs: 1,
        sleep: async () => {
          await waitFor(async () => {
            slug = (await fx.store.listBuilds())[0]?.slug
            if (slug === undefined) return false
            return (await fx.store.getEvents(slug)).some(
              (event) => event.type === 'finalize.completed',
            )
          }, 10_000)
          stop.abort()
        },
        wire: fx.wire,
      })

      const sessions = (await fx.store.getEvents(slug!)).filter(
        (event) => event.type === 'session.started',
      )
      expect(sessions.length).toBeGreaterThanOrEqual(2)
      expect(landingLines(fx.err)).toEqual([
        `${join(fx.checkout, 'autobuild.toml')}: [[landing]] is deprecated; use [[merge]] instead`,
      ])
      // The scripted sessions run their own `ab done` in-process; that explicit
      // command reads its worktree file and keeps the user-facing default. No
      // dispatcher parse (checkout file or `autobuild.toml@<ref>` pipeline
      // source) writes raw.
      for (const [line] of error.mock.calls) {
        expect(String(line)).toContain('/worktrees/')
        expect(String(line)).not.toStartWith(join(fx.checkout, 'autobuild.toml'))
        expect(String(line)).not.toStartWith('autobuild.toml@')
      }
    } finally {
      stop.abort()
      error.mockRestore()
      await fx.cleanup()
    }
  }, 30_000)

  test('the interactive dashboard shows the notice in its warning region, never raw', async () => {
    const error = spyOn(console, 'error').mockImplementation(() => {})
    const fx = await makeFixture([], happyHandlers(), LEGACY)
    const term = fakeTerminal(true)
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
        terminal: term,
      })
      expect(latestDashboardFrame(term)).toContain('[[landing]] is deprecated')
      // Only painted dashboard frames carry the line.
      for (const frame of term.frames)
        if (stripAnsi(frame).includes('[[landing]]'))
          expect(stripAnsi(frame)).toContain('Autobuild')
      expect(fx.err).toEqual([])
      expect(error).not.toHaveBeenCalled()
    } finally {
      error.mockRestore()
      await fx.cleanup()
    }
  }, 30_000)

  test('a changed candidate is noticed once, pending until adopted', async () => {
    const error = spyOn(console, 'error').mockImplementation(() => {})
    const fx = await makeFixture([], happyHandlers())
    const stop = new AbortController()
    // Schema-valid, but routed to a runtime the dispatcher never registered.
    const rejected = LEGACY.replace('runtime = "claude"', 'runtime = "ghost"')
    const adopted = LEGACY.replace('capacity = 1', 'capacity = 2')
    let sleeps = 0
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        signal: stop.signal,
        intervalMs: 1,
        sleep: async () => {
          sleeps += 1
          if (sleeps === 1) await writeFile(join(fx.checkout, 'autobuild.toml'), rejected)
          else if (sleeps === 4) await writeFile(join(fx.checkout, 'autobuild.toml'), adopted)
          else if (sleeps >= 7) stop.abort()
        },
        wire: fx.wire,
      })

      expect(fx.err.filter((line) => line.includes('config reload rejected'))).toHaveLength(1)
      const landing = landingLines(fx.err)
      expect(landing.filter((line) => line.includes('pending autobuild.toml change'))).toHaveLength(
        1,
      )
      expect(landing.filter((line) => !line.includes('pending'))).toHaveLength(1)
      expect(landing).toHaveLength(2)
      expect(error).not.toHaveBeenCalled()
    } finally {
      stop.abort()
      error.mockRestore()
      await fx.cleanup()
    }
  }, 30_000)
})

describe('abDispatch: unconsumed and deprecated [roles] keys', () => {
  /** A stray key plus a deprecated skill-name alias for a real agent step. */
  const BROKEN_ROLES_TOML = DISPATCH_CONFIG_TOML.replace(
    'steps = ["unit"]',
    'steps = ["unit", "e2e"]',
  ).replace(
    '[policy]',
    `[verify.e2e]
kind = "agent"
skill = "ab-verify-e2e"

[roles.ghost]
runtime = "claude"

[roles.typo]
runtime = "claude"

[roles.ab-verify-e2e]
runtime = "claude"

[policy]`,
  )

  /** Every detail an operator needs to act, on either surface. */
  const DETAILS = [
    '[roles.ghost]',
    '[roles.typo]',
    '[roles.ab-verify-e2e]',
    '[roles.e2e]',
    'harvest-review',
    'plan-review',
    'reconcile',
  ]

  test('a `[roles."__proto__"]` entry reaches the operator like any other stray key', async () => {
    // The sharpest open-map key: legal TOML, but assigning it into a normal
    // object invokes the legacy prototype setter instead of creating an own
    // key. It used to parse fine and then be invisible to every surface —
    // never resolved, never dispatchable, never warned about. Driven through
    // a real autobuild.toml on disk, so nothing about the config path is faked.
    const toml = DISPATCH_CONFIG_TOML.replace(
      '[policy]',
      '[roles."__proto__"]\nruntime = "claude"\n\n[policy]',
    )
    const fx = await makeFixture([], happyHandlers(), toml)
    const out: string[] = []
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })

      expect(fx.err).toEqual([
        'autobuild.toml: [roles.__proto__] is declared but nothing requests it — its runtime, model, and args never reach a session.',
        'Valid role keys: code-review, default, finalize, harvest, harvest-review, implement, judge, plan, plan-review, propose, reconcile, slug, upgrade',
      ])
      for (const line of out) expect(line).not.toContain('[roles.')
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('line-oriented mode writes every notice to stderr, in full, and leaves stdout clean', async () => {
    const fx = await makeFixture([], happyHandlers(), BROKEN_ROLES_TOML)
    const out: string[] = []
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
      })

      expect(fx.err).toEqual([
        'autobuild.toml: [roles.ghost], [roles.typo] are declared but nothing requests them — their runtime, model, and args never reach a session.',
        'Valid role keys: code-review, default, e2e, finalize, harvest, harvest-review, implement, judge, plan, plan-review, propose, reconcile, slug, upgrade',
        'autobuild.toml: [roles.ab-verify-e2e] should be [roles.e2e] — it is the deprecated skill-name key for agent verify step "e2e" and stops working in a future release.',
      ])
      // Scripted stdout consumers stay clean.
      for (const line of out) expect(line).not.toContain('[roles.')
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('routine ticket diagnostics do not enter the sticky config warning region', async () => {
    const fx = await makeFixture(readyTicket('T-sticky'), happyHandlers(), BROKEN_ROLES_TOML)
    const originalListReady = fx.tickets.listReady.bind(fx.tickets)
    const transient = '/repo/tickets/done/notes.md: invalid frontmatter — title is required'
    fx.tickets.listReady = async (criteria) => {
      const listing = await originalListReady(criteria)
      return { ...listing, diagnostics: [transient] }
    }
    const term = fakeTerminal()
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: fx.wire,
        terminal: term,
      })

      // The whole frame, because details legitimately land on continuation
      // rows — that is what wrapping means.
      const frame = latestDashboardFrame(term)
      for (const detail of DETAILS) expect(frame).toContain(detail)
      // Uncapped: no notice is dropped by count. (`~` is deliberately NOT
      // asserted absent — packLines truncating an over-wide single token is
      // an inherited invariant this change does not own.)
      expect(frame).not.toMatch(/\+\d+ more/)
      expect(frame).not.toContain('invalid frontmatter')
    } finally {
      await fx.cleanup()
    }
  }, 60_000)
})

// ── Hosted harvest (AUT-305): the dispatch loop launches harvest through a
// provider `harvestExecution` capability instead of a local runner. ──────────

describe('abDispatch hosted harvest execution', () => {
  interface FakeHarvest {
    execution: HarvestExecution
    starts: HarvestExecutionStart[]
    reapCalls: WorkspaceHandle[]
    /** Resolve the next (or every) guest completion. */
    settle: (exitCode?: number) => void
  }

  function fakeHarvestExecution(
    providerName: string,
    options: { deferred?: boolean } = {},
  ): FakeHarvest {
    const starts: HarvestExecutionStart[] = []
    const reapCalls: WorkspaceHandle[] = []
    const pending: Array<(value: { exitCode: number }) => void> = []
    const execution: HarvestExecution = {
      start: async (input) => {
        starts.push(input)
        const completion =
          options.deferred === true
            ? new Promise<{ exitCode: number }>((resolve) => {
                pending.push(resolve)
              })
            : Promise.resolve({ exitCode: 0 })
        return {
          supervision: 'environment',
          identity: {
            provider: providerName,
            workspaceRef: 'harvest-env-1',
            environmentId: 'harvest-env-1',
            sessionId: 'session-1',
            commandId: 'cmd-1',
          },
          completion,
          stop: async () => ({ outcome: 'confirmed' as const }),
          detach: async () => {
            // Detach hands the wait back: the pending completion resolves
            // while the guest keeps running — exactly the shape the
            // completion chain must recognize through the shared detach
            // flag instead of classifying and reaping a live guest.
            for (const resolve of pending.splice(0)) resolve({ exitCode: 0 })
          },
        }
      },
    }
    return {
      execution,
      starts,
      reapCalls,
      settle: (exitCode = 0) => {
        for (const resolve of pending.splice(0)) resolve({ exitCode })
      },
    }
  }

  /** The fixture wire with a hosted-harvest capability layered over the
   * real git-worktree provider. The fake identity names the fixture
   * provider so release routes through the fake recovery seam. */
  function hostedWire(
    fx: Awaited<ReturnType<typeof makeFixture>>,
    fake: FakeHarvest,
  ): () => DispatchWiring {
    const base = fx.wire()
    const providerName = base.workspaces.name
    const workspaces = new Proxy(base.workspaces, {
      get(target, key, receiver) {
        if (key === 'harvestExecution') return fake.execution
        if (key === 'recovery') {
          return {
            reap: async (handle: WorkspaceHandle) => {
              fake.reapCalls.push(handle)
              return {
                outcome: 'confirmed' as const,
                snapshots: { outcome: 'confirmed' as const, deleted: 2 },
              }
            },
          }
        }
        return Reflect.get(target, key, receiver)
      },
    })
    void providerName
    return () => ({ ...base, workspaces })
  }

  async function seedObservation(
    fx: Awaited<ReturnType<typeof makeFixture>>,
    build: string,
    id: string,
  ): Promise<void> {
    await fx.store.createBuild({ slug: build, repo: fx.origin })
    await fx.store.append(build, {
      actor: agentActor('implement', `s-${build}`),
      type: 'observation.recorded',
      payload: { id, kind: 'latent-bug', summary: `hosted harvest gate: ${id}` },
    })
  }

  test('at threshold it provisions, journals execution identity, and releases with snapshot proof', async () => {
    const fake = fakeHarvestExecution('git-worktree')
    const fx = await makeFixture(
      [],
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('stallRounds = 3', 'stallRounds = 3\nharvestThreshold = 1'),
    )
    const out: string[] = []
    try {
      await seedObservation(fx, 'gate-source', 'obs-at-threshold')
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: hostedWire(fx, fake),
      })
      // Let the completion chain settle before asserting.
      for (let i = 0; i < 50; i += 1) {
        const events = await fx.store.getRepoEvents(fx.origin)
        if (events.some((event) => event.type === 'harvest.execution.released')) break
        await new Promise((resolve) => setTimeout(resolve, 10))
      }
      expect(fake.starts).toHaveLength(1)
      expect(fake.starts[0]).toMatchObject({ repo: fx.origin, baseBranch: 'main' })
      expect(fake.starts[0]!.instance).toMatch(/-harvest-/)
      const events = await fx.store.getRepoEvents(fx.origin)
      const started = events.find((event) => event.type === 'harvest.execution.started')
      const released = events.find((event) => event.type === 'harvest.execution.released')
      expect(started).toMatchObject({
        actor: DISPATCHER,
        payload: {
          execution: fake.starts[0]!.instance,
          provider: 'git-worktree',
          environmentId: 'harvest-env-1',
          sessionId: 'session-1',
          commandId: 'cmd-1',
        },
      })
      expect(released).toMatchObject({
        actor: DISPATCHER,
        payload: {
          execution: fake.starts[0]!.instance,
          environmentId: 'harvest-env-1',
          snapshots: { outcome: 'confirmed', deleted: 2 },
        },
      })
      expect(fake.reapCalls).toHaveLength(1)
      expect(fake.reapCalls[0]).toMatchObject({ ref: 'harvest-env-1' })
      // The guest exited without writing any run fact: classified idle —
      // no terminal outcome line, no failure warning.
      expect(fx.err).toEqual([])
      expect(out.some((line) => line.startsWith('harvest '))).toBe(false)
    } finally {
      await fx.cleanup()
    }
  })

  test('below-threshold pressure never provisions, but an open run bypasses the gate to resume', async () => {
    const fake = fakeHarvestExecution('git-worktree')
    const fx = await makeFixture(
      [],
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('stallRounds = 3', 'stallRounds = 3\nharvestThreshold = 5'),
    )
    const once = () =>
      abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: hostedWire(fx, fake),
      })
    try {
      await seedObservation(fx, 'resume-source', 'obs-open-run')
      // Below-threshold unclaimed pressure (1 < 5) and no open run: nothing provisions.
      await once()
      expect(fake.starts).toEqual([])
      expect(
        (await fx.store.getRepoEvents(fx.origin)).some(
          (event) => event.type === 'harvest.execution.started',
        ),
      ).toBe(false)
      expect(fx.err).toEqual([])
      const scan = await scanUnclaimedObservations(fx.store, fx.origin)
      const packet = await makeHarvestScanPacket({
        store: fx.store,
        tickets: fx.tickets,
        repo: fx.origin,
        run: 'h_open',
        observations: scan.observations,
        state: scan.state,
      })
      await fx.store.appendRepoWithArtifacts(
        fx.origin,
        [{ kind: 'harvest-scan', content: JSON.stringify(packet) }],
        (deposited) => ({
          actor: KERNEL,
          type: 'harvest.started',
          payload: {
            run: 'h_open',
            observations: scan.observations.map((item) => item.occurrence),
            scan: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
          },
        }),
      )
      await once()
      // Still below-threshold unclaimed pressure, but the open run forces
      // provisioning so the guest can resume it under the repository lease.
      expect(fake.starts).toHaveLength(1)
      expect(fx.err).toEqual([])
    } finally {
      await fx.cleanup()
    }
  })

  test('a completed run predating this execution is not re-reported by an idle guest', async () => {
    const fake = fakeHarvestExecution('git-worktree')
    const fx = await makeFixture(
      [],
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('stallRounds = 3', 'stallRounds = 3\nharvestThreshold = 1'),
    )
    const out: string[] = []
    try {
      await seedObservation(fx, 'done-source', 'obs-completed-run')
      const scan = await scanUnclaimedObservations(fx.store, fx.origin)
      const packet = await makeHarvestScanPacket({
        store: fx.store,
        tickets: fx.tickets,
        repo: fx.origin,
        run: 'h_done',
        observations: scan.observations,
        state: scan.state,
      })
      await fx.store.appendRepoWithArtifacts(
        fx.origin,
        [{ kind: 'harvest-scan', content: JSON.stringify(packet) }],
        (deposited) => ({
          actor: KERNEL,
          type: 'harvest.started',
          payload: {
            run: 'h_done',
            observations: scan.observations.map((item) => item.occurrence),
            scan: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
          },
        }),
      )
      await fx.store.appendRepoWithArtifacts(
        fx.origin,
        [
          {
            kind: 'harvest-report',
            content: JSON.stringify({
              run: 'h_done',
              dispositions: scan.observations.map((observation) => ({
                occurrence: observation.occurrence,
                action: 'suppressed',
                proposalKey: 'k',
                reason: 'already tracked',
              })),
              proposals: [],
            }),
          },
        ],
        (deposited) => ({
          actor: KERNEL,
          type: 'harvest.completed',
          payload: {
            run: 'h_done',
            dispositions: scan.observations.map((observation) => ({
              occurrence: observation.occurrence,
              action: 'suppressed' as const,
              proposalKey: 'k',
              reason: 'already tracked',
            })),
            report: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
          },
        }),
      )
      // A second, unclaimed observation keeps the threshold gate open even
      // though the completed run predates this execution.
      await seedObservation(fx, 'fresh-source', 'obs-after-completion')

      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: hostedWire(fx, fake),
      })
      for (let i = 0; i < 50; i += 1) {
        const events = await fx.store.getRepoEvents(fx.origin)
        if (events.some((event) => event.type === 'harvest.execution.released')) break
        await new Promise((resolve) => setTimeout(resolve, 10))
      }
      expect(fake.starts).toHaveLength(1)
      // The completed fact predates this execution's started fact: the
      // execution that produced it already counted and announced it, so an
      // idle guest must not re-report it.
      expect(out.some((line) => line === 'harvest h_done completed')).toBe(false)
      expect(
        out.some((line) => line.includes('harvestResumed=') || line.includes('harvestCompleted=')),
      ).toBe(false)
      expect(fx.err).toEqual([])
    } finally {
      await fx.cleanup()
    }
  })

  test('a run resumed and completed during this execution reports through the counters and line', async () => {
    const fake = fakeHarvestExecution('git-worktree', { deferred: true })
    const fx = await makeFixture(
      [],
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('stallRounds = 3', 'stallRounds = 3\nharvestThreshold = 1'),
    )
    const out: string[] = []
    try {
      await seedObservation(fx, 'resume-source', 'obs-resumed-complete')
      const scan = await scanUnclaimedObservations(fx.store, fx.origin)
      const packet = await makeHarvestScanPacket({
        store: fx.store,
        tickets: fx.tickets,
        repo: fx.origin,
        run: 'h_resumed',
        observations: scan.observations,
        state: scan.state,
      })
      await fx.store.appendRepoWithArtifacts(
        fx.origin,
        [{ kind: 'harvest-scan', content: JSON.stringify(packet) }],
        (deposited) => ({
          actor: KERNEL,
          type: 'harvest.started',
          payload: {
            run: 'h_resumed',
            observations: scan.observations.map((item) => item.occurrence),
            scan: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
          },
        }),
      )
      // The guest completes the pre-existing run only once it is live: the
      // completion fact must postdate this execution's started fact.
      const background = (async () => {
        await waitFor(() => fake.starts.length === 1)
        await fx.store.appendRepoWithArtifacts(
          fx.origin,
          [
            {
              kind: 'harvest-report',
              content: JSON.stringify({
                run: 'h_resumed',
                dispositions: scan.observations.map((observation) => ({
                  occurrence: observation.occurrence,
                  action: 'suppressed',
                  proposalKey: 'k',
                  reason: 'already tracked',
                })),
                proposals: [],
              }),
            },
          ],
          (deposited) => ({
            actor: KERNEL,
            type: 'harvest.completed',
            payload: {
              run: 'h_resumed',
              dispositions: scan.observations.map((observation) => ({
                occurrence: observation.occurrence,
                action: 'suppressed' as const,
                proposalKey: 'k',
                reason: 'already tracked',
              })),
              report: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
            },
          }),
        )
        fake.settle(0)
      })()
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        once: true,
        wire: hostedWire(fx, fake),
      })
      await background
      expect(fake.starts).toHaveLength(1)
      expect(out).toContain('harvest h_resumed completed')
      expect(out.some((line) => line.includes('harvestResumed=1 harvestCompleted=1'))).toBe(true)
      expect(fx.err).toEqual([])
    } finally {
      await fx.cleanup()
    }
  })

  test('watch mode re-launches hosted harvest and teardown detaches a live guest', async () => {
    const fake = fakeHarvestExecution('git-worktree', { deferred: true })
    const fx = await makeFixture(
      [],
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('stallRounds = 3', 'stallRounds = 3\nharvestThreshold = 1'),
    )
    const out: string[] = []
    const stop = new AbortController()
    let sleeps = 0
    try {
      await seedObservation(fx, 'watch-source', 'obs-watch-hosted')
      const dispatch = abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => out.push(line),
        stderr: (line) => fx.err.push(line),
        signal: stop.signal,
        intervalMs: 1,
        sleep: async () => {
          sleeps += 1
          if (sleeps === 1) {
            // The first tick launched the hosted harvest: let the guest exit
            // and the completion chain settle fully — release, close fact,
            // and the single-flight clear — before the next tick.
            await waitFor(() => fake.starts.length === 1)
            fake.settle(0)
            await waitFor(async () =>
              (await fx.store.getRepoEvents(fx.origin)).some(
                (event) => event.type === 'harvest.execution.released',
              ),
            )
            await new Promise((resolve) => setTimeout(resolve, 20))
          } else {
            // Wait until the second execution is durably launched, then tear
            // down while its guest is still live.
            await waitFor(
              async () =>
                (await fx.store.getRepoEvents(fx.origin)).filter(
                  (event) => event.type === 'harvest.execution.started',
                ).length === 2,
            )
            stop.abort()
          }
        },
        wire: hostedWire(fx, fake),
      })
      await dispatch
      // The single-flight guard must have cleared after the first execution
      // or the second tick would never have re-launched.
      expect(fake.starts).toHaveLength(2)
      // Teardown detached a live guest: the completion chain must recognize
      // the detach and leave the execution open — no classification, no
      // release, no reap for the second environment.
      await new Promise((resolve) => setTimeout(resolve, 50))
      const events = await fx.store.getRepoEvents(fx.origin)
      const released = events.filter((event) => event.type === 'harvest.execution.released')
      expect(released).toHaveLength(1)
      expect(released[0]).toMatchObject({ payload: { environmentId: 'harvest-env-1' } })
      expect(fake.reapCalls).toHaveLength(1)
      expect(fx.err).toEqual([])
    } finally {
      await fx.cleanup()
    }
  }, 30_000)
})

describe('dispatch rate-limit journaling', () => {
  for (const failure of ['ready', 'dependency', 'observe'] as const) {
    test(`--once journals ${failure} failure once and releases its run`, async () => {
      const fx = await makeFixture(
        [readyTicket('T-1', { title: 'Free work' }), readyTicket('T-2', { blockedBy: ['T-9'] })],
        happyHandlers(),
      )
      const error = new TicketSourceRateLimitError('fake', 1_800_000_120_000)
      try {
        if (failure === 'dependency')
          fx.tickets.dependencyStates = async () => {
            throw error
          }
        else
          fx.tickets.listReady = async () => {
            throw error
          }
        await expect(
          abDispatch({
            targetRepo: fx.checkout,
            env: {},
            exec: spawnExec,
            stdout: () => {},
            stderr: () => {},
            once: true,
            plain: true,
            ...(failure === 'observe'
              ? { intake: false, plain: false, terminal: fakeTerminal() }
              : {}),
            wire: fx.wire,
          }),
        ).rejects.toBe(error)
        const events = await fx.store.getRepoEvents(fx.origin)
        const failures = events.filter((event) => event.type === 'dispatcher.tick-failed')
        expect(failures).toHaveLength(1)
        expect(failures[0]).toMatchObject({
          payload: { error: expect.stringContaining(error.message) },
        })
        expect(events.some((event) => event.type === 'dispatcher.tick-completed')).toBe(false)
        expect(events.some((event) => event.type === 'dispatcher.run-stopped')).toBe(true)
        expect((await fx.store.getRepo(fx.origin))?.lease).toBeUndefined()
        expect(fx.tickets.claims).toEqual([])
        expect(await fx.store.listBuilds()).toEqual([])
      } finally {
        await fx.cleanup()
      }
    }, 30_000)
  }

  test('watch journals the limit and recovers on the next tick', async () => {
    const fx = await makeFixture([], happyHandlers())
    const stop = new AbortController()
    const original = fx.tickets.listReady.bind(fx.tickets)
    let reads = 0
    let sleeps = 0
    const error = new TicketSourceRateLimitError('fake', 1_800_000_120_000)
    fx.tickets.listReady = async (...args) => {
      reads += 1
      if (reads === 1) throw error
      return original(...args)
    }
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        plain: true,
        signal: stop.signal,
        intervalMs: 1,
        sleep: async () => {
          if (++sleeps === 2) stop.abort()
        },
        wire: fx.wire,
      })
      const events = await fx.store.getRepoEvents(fx.origin)
      expect(events.filter((event) => event.type === 'dispatcher.tick-failed')).toHaveLength(1)
      expect(events.find((event) => event.type === 'dispatcher.tick-failed')).toMatchObject({
        payload: { error: expect.stringContaining(error.message) },
      })
      expect(reads).toBe(2)
      expect(events.some((event) => event.type === 'dispatcher.tick-completed')).toBe(true)
    } finally {
      stop.abort()
      await fx.cleanup()
    }
  }, 30_000)
})

test('a yielding dispatcher resolves holder identity and rejects a predecessor heartbeat', async () => {
  const clock = manualClock()
  const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
  try {
    await fx.store.ensureRepo(fx.origin)
    const start = async (run: string) =>
      fx.store.appendRepo(fx.origin, {
        actor: DISPATCHER,
        type: 'dispatcher.run-started',
        payload: {
          run,
          pid: 123,
          host: 'holder-host',
          effectiveConfig: { kind: 'config', rev: 0 },
          roleWarnings: [],
        },
      })
    await start('predecessor')
    await fx.store.claimRepoLease(fx.origin, 'predecessor', 60000)
    await fx.store.heartbeatRepo(fx.origin, 'predecessor')
    await fx.store.releaseRepoLease(fx.origin, 'predecessor')
    clock.advance(2000)
    await start('owner')
    await fx.store.claimRepoLease(fx.origin, 'owner', 60000)
    const messages: string[] = []
    const dispatch = () =>
      abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: (line) => messages.push(line),
        stderr: (line) => messages.push(line),
        once: true,
        plain: true,
        wire: fx.wire,
      })
    await dispatch()
    expect(messages.join('\n')).toContain('owner; pid 123; host holder-host; started ')
    expect(messages.join('\n')).toContain('heartbeat unknown (no renewal attributable to this run)')
    expect(fx.tickets.claims).toEqual([])
    await fx.store.heartbeatRepo(fx.origin, 'owner')
    clock.advance(500)
    messages.length = 0
    await dispatch()
    expect(messages.join('\n')).toContain('heartbeat 500ms ago')
    expect(fx.tickets.claims).toEqual([])
  } finally {
    await fx.cleanup()
  }
})

test('cold dispatch invocations retain queue measurements and publish scan configuration', async () => {
  const clock = manualClock()
  const fx = await makeFixture(
    { ...readyTicket('waiting'), blockedBy: ['missing'] },
    {},
    DISPATCH_CONFIG_TOML,
    clock,
  )
  let scans = 0
  const list = fx.tickets.listReady.bind(fx.tickets)
  fx.tickets.listReady = async (...args) => {
    scans++
    return list(...args)
  }
  try {
    const invoke = () =>
      abDispatch({
        targetRepo: fx.checkout,
        once: true,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        wire: fx.wire,
      })
    await invoke()
    clock.advance(30_000)
    await invoke()
    expect(scans).toBe(1)
    const ticks = (await fx.store.getRepoEvents(fx.origin)).filter(
      (e) => e.type === 'dispatcher.tick-completed',
    )
    expect(ticks.map((e) => e.payload.queued)).toEqual([1, 1])
    expect(ticks.map((e) => e.payload.dependencyDiagnostics)).toEqual([
      ['ticket waiting blocked by missing, which does not exist in this ticket source'],
      ['ticket waiting blocked by missing, which does not exist in this ticket source'],
    ])
    const config = await fx.store.getRepoArtifact(fx.origin, 'dispatcher-effective-config')
    expect(JSON.parse(new TextDecoder().decode(config!.content)).ticketScanIntervalSeconds).toBe(60)
    clock.advance(30_000)
    await invoke()
    expect(scans).toBe(2)
    expect(fx.tickets.claims).toEqual([])
  } finally {
    await fx.cleanup()
  }
})

test('interactive watch keeps standby across retry ticks, refreshes peers and clears on takeover without replaying history', async () => {
  const clock = manualClock()
  const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
  const terminal = fakeTerminal(true, { columns: 180 })
  const controller = new AbortController()
  const frames: DashboardModel[] = []
  const originalEvents = fx.store.getRepoEvents.bind(fx.store)
  let fullReads = 0
  fx.store.getRepoEvents = async (repo, cursor = 0) => {
    if (cursor === 0) fullReads++
    return originalEvents(repo, cursor)
  }
  const start = (run: string, pid: number) =>
    fx.store.appendRepo(fx.origin, {
      actor: DISPATCHER,
      type: 'dispatcher.run-started',
      payload: {
        run,
        pid,
        host: `host-${run}`,
        roleWarnings: [],
        effectiveConfig: { kind: 'config', rev: 0 },
      },
    })
  let step = 0
  let baseline = 0
  try {
    await fx.store.ensureRepo(fx.origin)
    await start('owner', 123)
    await fx.store.claimRepoLease(fx.origin, 'owner', 60000)
    await fx.store.heartbeatRepo(fx.origin, 'owner')
    await abDispatch({
      targetRepo: fx.checkout,
      env: {},
      exec: spawnExec,
      wire: fx.wire,
      stdout: () => {},
      stderr: (line) => fx.err.push(line),
      terminal,
      input: fakeInput(),
      signal: controller.signal,
      resolveDashboardRenderer: () => (model) => {
        frames.push(model)
        return ['frame']
      },
      sleep: async () => {
        await waitFor(() => frames.length > 0)
        const frame = frames.at(-1)!
        if (step === 0) {
          expect(frame.standby).toContain('owner; pid 123; host host-owner;')
          baseline = fullReads
          clock.advance(500)
        } else if (step === 1) {
          expect(frame.standby).toContain('heartbeat 500ms ago')
          expect(fullReads).toBe(baseline)
          await fx.store.releaseRepoLease(fx.origin, 'owner')
          await start('peer', 456)
          await fx.store.claimRepoLease(fx.origin, 'peer', 60000)
        } else if (step === 2) {
          expect(frame.standby).toContain('peer; pid 456; host host-peer;')
          expect(fullReads).toBe(baseline)
          await fx.store.releaseRepoLease(fx.origin, 'peer')
          await fx.store.claimRepoLease(fx.origin, 'owner', 60000)
        } else if (step === 3) {
          expect(frame.standby).toContain('owner; pid 123;')
          expect(fullReads).toBe(baseline)
          await fx.store.releaseRepoLease(fx.origin, 'owner')
        } else {
          expect(frame).not.toHaveProperty('standby')
          controller.abort()
        }
        step++
      },
    })
    expect(step).toBe(5)
    expect(fx.err.join('\n')).not.toContain('tick yielded:')
    expect(frames.flatMap((frame) => frame.warningLines ?? []).join('\n')).not.toContain(
      'tick yielded:',
    )
    expect(fx.tickets.claims).toEqual([])
  } finally {
    controller.abort()
    await fx.cleanup()
  }
})

test('plain watch retains the single startup yield warning without retry output', async () => {
  const clock = manualClock()
  const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
  const stop = new AbortController()
  let ticks = 0
  const stdout: string[] = []
  try {
    await fx.store.ensureRepo(fx.origin)
    await fx.store.claimRepoLease(fx.origin, 'another-run', 60000)
    await abDispatch({
      targetRepo: fx.checkout,
      env: {},
      exec: spawnExec,
      wire: fx.wire,
      plain: true,
      signal: stop.signal,
      stdout: (line) => stdout.push(line),
      stderr: (line) => fx.err.push(line),
      sleep: async () => {
        if (++ticks === 3) stop.abort()
      },
    })
    expect(fx.err).toEqual([
      'tick yielded: repository held by another-run; pid unknown; host unknown; started unknown; heartbeat unknown (no renewal attributable to this run)',
    ])
    expect(stdout.join('\n')).not.toContain('standby')
  } finally {
    stop.abort()
    await fx.cleanup()
  }
})

test('dispatcher settles remote summary-only boundaries before launch and after guest completion', async () => {
  const fx = await makeFixture([], happyHandlers())
  const slug = 'remote-summaries'
  const branch = `ab/${slug}`
  const ticket = { source: 'fake', id: 'SUMMARY', title: 'Summary boundaries' }
  try {
    await fx.store.createBuild({ slug, repo: fx.origin, branch, ticket })
    await fx.store.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: { ticket, repo: fx.origin, baseBranch: 'main' },
    })
    await fx.store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.provisioned',
      payload: {
        provider: 'git-worktree',
        remote: true,
        ref: 'summary-workspace',
        path: '/guest',
        branch,
        base: { source: 'existing', sha: 'base' },
      },
    })
    const spec = await fx.store.putArtifact(slug, { kind: 'spec', content: CONFORMING_BODY })
    await fx.store.append(slug, {
      actor: DISPATCHER,
      type: 'spec.imported',
      payload: { ticket, artifact: { kind: spec.kind, rev: spec.revision } },
    })
    await fx.store.append(slug, { actor: DISPATCHER, type: 'dispatch.comment-posted', payload: {} })
    const pr = await fx.forge.openPr({
      workspacePath: fx.checkout,
      head: branch,
      base: 'main',
      title: 'Summary',
      body: '',
    })
    await fx.store.append(slug, { actor: KERNEL, type: 'finalize.completed', payload: { pr } })
    const prior = await fx.store.append(slug, {
      actor: KERNEL,
      type: 'verify.started',
      payload: { step: 'prior', attempt: 1 },
    })
    const completed = await fx.store.append(slug, {
      actor: KERNEL,
      type: 'verify.completed',
      payload: { step: 'prior', attempt: 1, outcome: 'pass' },
    })
    await fx.store.append(slug, {
      actor: KERNEL,
      type: 'pr-summary.requested',
      payload: { occurrence: prior.seq, boundary: completed.seq },
    })
    fx.forge.setPrState(pr.number, { state: 'open', mergeable: false })
    await fx.store.append(slug, {
      actor: DISPATCHER,
      type: 'pr.conflicted',
      payload: { baseSha: 'upstream' },
    })
    let starts = 0
    const execution: BuildExecution = {
      async start(input) {
        starts++
        // A replacement may start only after the credentialed host has settled.
        expect(fx.forge.comments).toHaveLength(1)
        expect(fx.forge.comments[0]!.body).toContain('<code>prior</code>')
        expect((await fx.store.getBuild(slug))!.lease?.holder).toBe(input.instance)
        const occurrence = await fx.store.append(slug, {
          actor: KERNEL,
          type: 'verify.started',
          payload: { step: 'screens', attempt: 1 },
        })
        for (let i = 0; i < 300; i++) {
          await fx.store.appendWithArtifacts(
            slug,
            [{ kind: `frame:${i}`, content: 'pixels' }],
            (metas) => ({
              actor: agentActor('verify:screens', 'guest'),
              type: 'pr-attachment.designated',
              payload: {
                artifact: { kind: metas[0]!.kind, rev: metas[0]!.revision },
                filename: `frame-${i}.png`,
                mediaType: 'image/png',
              },
            }),
          )
        }
        const boundary = await fx.store.append(slug, {
          actor: KERNEL,
          type: 'verify.completed',
          payload: { step: 'screens', attempt: 1, outcome: 'pass' },
        })
        await fx.store.append(slug, {
          actor: KERNEL,
          type: 'pr-summary.requested',
          payload: { occurrence: occurrence.seq, boundary: boundary.seq },
        })
        expect(
          (await fx.store.getEvents(slug)).filter((event) => event.type === 'pr-summary.attempted'),
        ).toHaveLength(1)
        return {
          supervision: 'local-parent',
          identity: { provider: 'git-worktree', workspaceRef: 'summary-workspace' },
          completion: Promise.resolve({ exitCode: 0 }),
          stop: async () => ({ outcome: 'confirmed' }),
          detach: async () => {},
        }
      },
    }
    await abDispatch({
      targetRepo: fx.checkout,
      env: {},
      exec: spawnExec,
      stdout: (line) => fx.err.push(line),
      stderr: (line) => fx.err.push(line),
      once: true,
      plain: true,
      wire: () => ({ ...fx.wire(), buildExecution: execution }),
    })
    expect(
      starts,
      JSON.stringify(
        (await fx.store.getEvents(slug)).filter((event) => event.type === 'dispatch.failed'),
      ),
    ).toBe(1)
    expect(
      (await fx.store.getEvents(slug)).filter((event) => event.type === 'pr-summary.attempted'),
    ).toHaveLength(2)
    expect(fx.forge.comments).toHaveLength(1)
    const full = textContent((await fx.store.getArtifact(slug, 'pr-summary', 0))!)
    expect(full).toContain('frame-299.png')
    expect(full).toContain('<code>screens</code> (attempt 1): pass')
    expect((await fx.store.getBuild(slug))!.lease).toBeUndefined()
  } finally {
    await fx.cleanup()
  }
}, 30_000)

/** Seeds a remote build with an open PR, a completed verify occurrence and a
 * reconcile trigger, then runs one dispatch whose fake guest models `guest`.
 * `holdPrelaunch` makes pre-launch summary settlement fail so an older
 * request outlives the launch fence unsettled. */
async function runRemoteSummaryExit(opts: {
  slug: string
  preexisting?: 'eligible' | 'cooldown'
  holdPrelaunch?: boolean
  guest: (ctx: {
    fx: Fixture
    occurrence: { occurrence: number; boundary: number }
    inStart: boolean
  }) => Promise<void>
  guestBeforeHandle?: boolean
}) {
  const fx = await makeFixture([], happyHandlers())
  const { slug } = opts
  const branch = `ab/${slug}`
  const ticket = { source: 'fake', id: 'HANDOFF', title: 'Summary handoff' }
  const stdout: string[] = []
  const stderr: string[] = []
  await fx.store.createBuild({ slug, repo: fx.origin, branch, ticket })
  await fx.store.append(slug, {
    actor: DISPATCHER,
    type: 'build.created',
    payload: { ticket, repo: fx.origin, baseBranch: 'main' },
  })
  await fx.store.append(slug, {
    actor: DISPATCHER,
    type: 'workspace.provisioned',
    payload: {
      provider: 'git-worktree',
      remote: true,
      ref: 'handoff-workspace',
      path: '/guest',
      branch,
      base: { source: 'existing', sha: 'base' },
    },
  })
  const spec = await fx.store.putArtifact(slug, { kind: 'spec', content: CONFORMING_BODY })
  await fx.store.append(slug, {
    actor: DISPATCHER,
    type: 'spec.imported',
    payload: { ticket, artifact: { kind: spec.kind, rev: spec.revision } },
  })
  await fx.store.append(slug, { actor: DISPATCHER, type: 'dispatch.comment-posted', payload: {} })
  const pr = await fx.forge.openPr({
    workspacePath: fx.checkout,
    head: branch,
    base: 'main',
    title: 'Handoff',
    body: '',
  })
  await fx.store.append(slug, { actor: KERNEL, type: 'finalize.completed', payload: { pr } })
  const prior = await fx.store.append(slug, {
    actor: KERNEL,
    type: 'verify.started',
    payload: { step: 'prior', attempt: 1 },
  })
  const completed = await fx.store.append(slug, {
    actor: KERNEL,
    type: 'verify.completed',
    payload: { step: 'prior', attempt: 1, outcome: 'pass' },
  })
  const occurrence = { occurrence: prior.seq, boundary: completed.seq }
  if (opts.preexisting === 'cooldown') {
    // An earlier occurrence's rate limit keeps every publication deferred.
    const attempt = await fx.store.append(slug, {
      actor: KERNEL,
      type: 'pr-summary.attempted',
      payload: { occurrence: prior.seq - 1, boundary: prior.seq - 1, pr: pr.number },
    })
    await fx.store.append(slug, {
      actor: KERNEL,
      type: 'pr-summary.result',
      payload: {
        attempt: attempt.seq,
        outcome: 'rate-limited',
        eligibleAfter: '2999-01-01T00:00:00.000Z',
      },
    })
  }
  if (opts.preexisting !== undefined)
    await fx.store.append(slug, {
      actor: KERNEL,
      type: 'pr-summary.requested',
      payload: occurrence,
    })
  fx.forge.setPrState(pr.number, { state: 'open', mergeable: false })
  await fx.store.append(slug, {
    actor: DISPATCHER,
    type: 'pr.conflicted',
    payload: { baseSha: 'upstream' },
  })
  // Pre-launch settlement cannot record anything summary-related.
  let held = opts.holdPrelaunch === true
  const append = fx.store.append.bind(fx.store)
  const appendIfCurrent = fx.store.appendIfCurrent.bind(fx.store)
  const refuse = (type: string) => {
    if (held && type.startsWith('pr-summary.')) throw new Error('summary store unavailable')
  }
  fx.store.append = (async (s: string, event: { type: string }) => {
    refuse(event.type)
    return append(s, event as never)
  }) as typeof fx.store.append
  fx.store.appendIfCurrent = (async (s: string, seq: number, event: { type: string }) => {
    refuse(event.type)
    return appendIfCurrent(s, seq, event as never)
  }) as typeof fx.store.appendIfCurrent
  let starts = 0
  const execution: BuildExecution = {
    async start() {
      starts++
      held = false
      if (opts.guestBeforeHandle) await opts.guest({ fx, occurrence, inStart: true })
      const completion = (async () => {
        if (!opts.guestBeforeHandle) {
          // Model a guest that runs after the launch is recorded.
          while (!(await fx.store.getEvents(slug)).some((e) => e.type === 'execution.started'))
            await Bun.sleep(1)
          await opts.guest({ fx, occurrence, inStart: false })
        }
        return { exitCode: 0 }
      })()
      return {
        supervision: 'local-parent',
        identity: { provider: 'git-worktree', workspaceRef: 'handoff-workspace' },
        completion,
        stop: async () => ({ outcome: 'confirmed' }),
        detach: async () => {},
      }
    },
  }
  await abDispatch({
    targetRepo: fx.checkout,
    env: {},
    exec: spawnExec,
    stdout: (line) => stdout.push(line),
    stderr: (line) => stderr.push(line),
    once: true,
    plain: true,
    wire: () => ({ ...fx.wire(), buildExecution: execution }),
  })
  expect(starts).toBe(1)
  const repo = await fx.store.getRepoEvents(fx.origin)
  const events = await fx.store.getEvents(slug)
  return {
    fx,
    stdout,
    stderr,
    handoffs: repo.filter(
      (event) => event.type === 'dispatcher.summary-handoff' && event.payload.slug === slug,
    ),
    parked: repo.filter(
      (event) =>
        event.type === 'dispatcher.runner-settled' &&
        event.payload.slug === slug &&
        event.payload.outcome === 'parked',
    ),
    requests: events.filter((event) => event.type === 'pr-summary.requested'),
    settled: events.filter((event) => event.type === 'pr-summary.settled'),
  }
}

/** The guest completes a new verify occurrence and requests its summary. */
async function guestRequestsNewOccurrence({ fx }: { fx: Fixture }, slug: string) {
  const started = await fx.store.append(slug, {
    actor: KERNEL,
    type: 'verify.started',
    payload: { step: 'guest', attempt: 1 },
  })
  const boundary = await fx.store.append(slug, {
    actor: KERNEL,
    type: 'verify.completed',
    payload: { step: 'guest', attempt: 1, outcome: 'pass' },
  })
  await fx.store.append(slug, {
    actor: KERNEL,
    type: 'pr-summary.requested',
    payload: { occurrence: started.seq, boundary: boundary.seq },
  })
}

describe('remote summary handoff classification', () => {
  test('a guest that wrote a summary request records a routine handoff, not parked', async () => {
    const slug = 'handoff-new'
    const run = await runRemoteSummaryExit({
      slug,
      guest: (ctx) => guestRequestsNewOccurrence(ctx, slug),
    })
    try {
      expect(run.handoffs).toHaveLength(1)
      expect(run.handoffs[0]!.payload).toMatchObject({ status: expect.any(String) })
      expect(run.parked).toHaveLength(0)
      expect(run.stdout.join('\n')).not.toContain('parked')
      expect(run.stderr).toContain(`build ${slug} handed off its PR summary`)
      // The finally still settles the guest's request.
      expect(run.settled.map((event) => event.payload.request)).toContain(run.requests.at(-1)!.seq)
    } finally {
      await run.fx.cleanup()
    }
  }, 30_000)

  test('a guest request written before execution.started under cooldown is still a handoff', async () => {
    const slug = 'handoff-race'
    const run = await runRemoteSummaryExit({
      slug,
      preexisting: 'cooldown',
      guestBeforeHandle: true,
      guest: (ctx) => guestRequestsNewOccurrence(ctx, slug),
    })
    try {
      const guestRequest = run.requests.at(-1)!
      const executionStarted = (await run.fx.store.getEvents(slug)).find(
        (event) => event.type === 'execution.started',
      )!
      expect(guestRequest.seq).toBeLessThan(executionStarted.seq)
      expect(run.handoffs).toHaveLength(1)
      expect(run.parked).toHaveLength(0)
      expect(run.fx.forge.comments).toHaveLength(0)
    } finally {
      await run.fx.cleanup()
    }
  }, 30_000)

  test('a guest that re-asserts an eligible outstanding request hands off and publishes once', async () => {
    const slug = 'handoff-reassert'
    const run = await runRemoteSummaryExit({
      slug,
      preexisting: 'eligible',
      holdPrelaunch: true,
      guest: async ({ fx, occurrence }) => {
        await fx.store.append(slug, {
          actor: KERNEL,
          type: 'pr-summary.requested',
          payload: occurrence,
        })
      },
    })
    try {
      expect(run.requests).toHaveLength(2)
      expect(run.handoffs).toHaveLength(1)
      expect(run.parked).toHaveLength(0)
      expect(run.settled.map((event) => event.payload.request).sort()).toEqual(
        run.requests.map((event) => event.seq).sort(),
      )
      expect(run.fx.forge.comments.length).toBeLessThanOrEqual(1)
    } finally {
      await run.fx.cleanup()
    }
  }, 30_000)

  test('an older eligible request does not make an unrelated exit a handoff', async () => {
    const slug = 'handoff-eligible-old'
    const run = await runRemoteSummaryExit({
      slug,
      preexisting: 'eligible',
      holdPrelaunch: true,
      // Shutdown, relaunch, mixed-version or control acknowledgement: no write.
      guest: async () => {},
    })
    try {
      expect(run.requests).toHaveLength(1)
      expect(run.handoffs).toHaveLength(0)
      expect(run.parked).toHaveLength(1)
      expect(run.stdout.join('\n')).toContain(`build ${slug} parked (`)
    } finally {
      await run.fx.cleanup()
    }
  }, 30_000)
})

test('dispatch repository config deposits preserve the post-reconcile opt-out across invocations', async () => {
  const fx = await makeFixture(
    [],
    happyHandlers(),
    DISPATCH_CONFIG_TOML.replace('[verify]\n', '[verify]\nafterReconcile = false\n'),
  )
  try {
    for (let invocation = 0; invocation < 2; invocation++) {
      await abDispatch({
        targetRepo: fx.checkout,
        once: true,
        plain: true,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        wire: fx.wire,
      })
      const artifact = await fx.store.getRepoArtifact(fx.origin, 'dispatcher-effective-config')
      expect(artifact).not.toBeNull()
      expect(
        configSchema.parse(JSON.parse(new TextDecoder().decode(artifact!.content))).verify
          .afterReconcile,
      ).toBe(false)
    }
    expect(fx.err).toEqual([])
  } finally {
    await fx.cleanup()
  }
})

test('dispatcher repairs an incompatible parked build pin from its branch without another execution', async () => {
  const fx = await makeFixture(readyTicket('T-repair-pin'), happyHandlers())
  const stop = new AbortController()
  let slug: string | undefined
  let sleeps = 0
  let sessions = 0
  try {
    await abDispatch({
      targetRepo: fx.checkout,
      env: {},
      exec: spawnExec,
      stdout: () => {},
      stderr: (line) => fx.err.push(line),
      signal: stop.signal,
      intervalMs: 1,
      sleep: async () => {
        sleeps++
        if (sleeps === 1) {
          await waitFor(async () => {
            slug = (await fx.store.listBuilds())[0]?.slug
            return (
              slug !== undefined &&
              (await fx.store.getEvents(slug)).some((event) => event.type === 'finalize.completed')
            )
          }, 10_000)
          sessions = fx.agents.sessions.size
          await fx.store.putArtifact(slug!, {
            kind: BUILD_EFFECTIVE_CONFIG_ARTIFACT,
            content: '{"schemaFromFuture":true}',
          })
        } else {
          const artifact = await fx.store.getArtifact(slug!, BUILD_EFFECTIVE_CONFIG_ARTIFACT)
          expect(artifact).not.toBeNull()
          expect(parseEffectiveBuildConfig(artifact!).verify.steps).toEqual(['unit'])
          expect(parseBuildConfigMetadata(artifact!).pipelineSource?.ref).toBe('branch-head')
          expect(fx.agents.sessions.size).toBe(sessions)
          stop.abort()
        }
      },
      wire: fx.wire,
    })
    expect(
      (await fx.store.getEvents(slug!)).filter((e) => e.type === 'execution.started'),
    ).toHaveLength(1)
    expect(fx.cliErrors).toEqual([])
  } finally {
    stop.abort()
    await fx.cleanup()
  }
}, 30_000)

for (const selected of [false, true]) {
  test(`reconcile adopts branch pipeline at the next publication (explicit selection=${selected})`, async () => {
    const handlers = happyHandlers()
    if (selected) {
      handlers.plan = async (cli) => {
        await cli.run(['context'])
        const path = join(cli.ws, '.ab/plan.md')
        await writeFile(path, '+++\nverifySteps = ["unit"]\n+++\n\nAdd rate limiting.\n')
        await cli.run(['artifact', 'put', 'plan', path])
        await cli.run(['done'])
      }
    }
    handlers.implement = async (cli) => {
      await cli.run(['context'])
      await writeFile(join(cli.ws, 'ok.marker'), 'ok\n')
      const toml = await Bun.file(join(cli.ws, 'autobuild.toml')).text()
      await writeFile(
        join(cli.ws, 'autobuild.toml'),
        toml.replace('steps = ["unit"]', 'steps = ["unit"] # leaf contribution'),
      )
      await git(['add', 'ok.marker', 'autobuild.toml'], cli.ws)
      await git([...GIT_ID, 'commit', '-qm', 'implement leaf configuration'], cli.ws)
      const notes = join(cli.ws, '.ab/implement-notes.md')
      await writeFile(notes, 'Implemented the leaf configuration.\n')
      await cli.run(['done', '--notes', notes])
    }
    const clock = manualClock()
    const fx = await makeFixture(
      readyTicket('T-reconcile-pin'),
      handlers,
      DISPATCH_CONFIG_TOML,
      clock,
    )
    const stop = new AbortController()
    let slug: string | undefined
    let stage = 0
    const nextToml =
      DISPATCH_CONFIG_TOML.replace('steps = ["unit"]', 'steps = ["unit", "new"]') +
      '\n[verify.new]\nkind = "check"\ncommand = "test"\nalways = true\n'
    handlers.reconcile = async (cli) => {
      await cli.run(['context'])
      // Both branches changed the same verify declaration; resolve the actual
      // replay conflict so this exercises the conflicted policy path.
      await writeFile(join(cli.ws, 'autobuild.toml'), nextToml)
      await git(['add', 'autobuild.toml'], cli.ws)
      await git([...GIT_ID, 'cherry-pick', '--continue'], cli.ws)
      // The kernel has already replayed the change on the captured base.
      const notes = join(cli.ws, '.ab/reconcile-notes.md')
      await writeFile(notes, 'Merged current base configuration.\n')
      await cli.run(['done', '--notes', notes])
      // Pin this test to the terminal-winning order of the pause race.
      await fx.store.append(slug!, {
        actor: humanActor('operator'),
        type: 'build.pause-requested',
        payload: {},
      })
    }
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        signal: stop.signal,
        intervalMs: 1,
        wire: fx.wire,
        sleep: async () => {
          if (stage === 0) {
            await waitFor(async () => {
              slug = (await fx.store.listBuilds())[0]?.slug
              return (
                slug !== undefined &&
                (await fx.store.getEvents(slug)).some((e) => e.type === 'finalize.completed')
              )
            }, 10_000).catch(async (error) => {
              const evidence =
                slug === undefined
                  ? []
                  : (await fx.store.getEvents(slug)).filter(
                      (e) =>
                        e.type === 'phase.failed' ||
                        e.type === 'escalation.raised' ||
                        e.type === 'execution.ended',
                    )
              throw new Error(JSON.stringify({ errors: fx.err, cli: fx.cliErrors, evidence }), {
                cause: error,
              })
            })
            await writeFile(join(fx.checkout, 'autobuild.toml'), nextToml)
            await git(['add', 'autobuild.toml'], fx.checkout)
            await git([...GIT_ID, 'commit', '-qm', 'add mandatory verify'], fx.checkout)
            await git(['push', '-q', 'origin', 'main'], fx.checkout)
            clock.advance(120_000)
            fx.forge.setPrState(1, { state: 'open', mergeable: false })
            stage = 1
          } else if (stage === 1) {
            await waitFor(
              async () => (await fx.store.getEvents(slug!)).some((e) => e.type === 'build.paused'),
              10_000,
            ).catch(async (error) => {
              const evidence = (await fx.store.getEvents(slug!)).filter(
                (e) => e.type !== 'session.ended',
              )
              throw new Error(
                JSON.stringify({
                  errors: fx.err,
                  cli: fx.cliErrors,
                  evidence: evidence.slice(-18),
                }),
                { cause: error },
              )
            })
            fx.forge.setPrState(1, { state: 'open', mergeable: true })
            await fx.store.append(slug!, {
              actor: humanActor('operator'),
              type: 'build.resume-requested',
              payload: {},
            })
            stage = 2
          } else {
            await waitFor(
              async () =>
                (await fx.store.getEvents(slug!)).some(
                  (e) => e.type === 'verify.completed' && e.payload.step === 'new',
                ),
              10_000,
            )
            stop.abort()
          }
        },
      })
      const artifact = await fx.store.getArtifact(slug!, BUILD_EFFECTIVE_CONFIG_ARTIFACT)
      expect(parseEffectiveBuildConfig(artifact!).verify.steps).toEqual(['unit', 'new'])
      const events = await fx.store.getEvents(slug!)
      expect(events.filter((e) => e.type === 'execution.started')).toHaveLength(3)
      expect(events.filter((e) => e.type === 'reconcile.completed')).toHaveLength(1)
      expect(events.filter((e) => e.type === 'verify.started').map((e) => e.payload.step)).toEqual([
        'unit',
        'unit',
        'new',
      ])
      expect(fx.cliErrors).toEqual([])
    } finally {
      stop.abort()
      await fx.cleanup()
    }
  }, 30_000)
}

for (const queued of [false, true]) {
  test(`quiet watch keeps bounded journal with ${queued ? 'unchanged nonempty' : 'empty'} queue and fresh independent liveness`, async () => {
    const clock = manualClock()
    const fx = await makeFixture(
      queued ? [1, 2, 3].map((id) => readyTicket(`queued-idle-${id}`)) : [],
      happyHandlers(),
      `ticketScanIntervalSeconds = 3600\n${DISPATCH_CONFIG_TOML}`,
      clock,
    )
    const stop = new AbortController()
    let ticks = 0
    let baseline = 0
    try {
      // Restart with a recorded sample from another run and the same queue.
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        wire: fx.wire,
        kernelRunId: 'previous-quiet-run',
        once: true,
        intake: false,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
      })
      expect(
        reduceDispatchStatus(await fx.store.getRepoEvents(fx.origin), 'previous-quiet-run').queued,
      ).toBe(queued ? 3 : 0)
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        wire: fx.wire,
        kernelRunId: 'quiet-regression',
        intake: false,
        signal: stop.signal,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        sleep: async () => {
          const events = await fx.store.getRepoEvents(fx.origin)
          if (ticks === 0) baseline = events.length
          expect(events).toHaveLength(baseline)
          const { readDispatcherLiveness } = await import('./dispatcher-liveness')
          const { dispatcher } = await readDispatcherLiveness(fx.store, fx.origin, clock())
          expect(dispatcher.state).toBe('held')
          expect(dispatcher.holder!.lastTickAt).toBe(clock().toISOString())
          expect(dispatcher.holder!.lastTickAgeMs).toBe(0)
          expect(
            events.filter(
              (e) => e.type === 'dispatcher.tick-completed' && e.payload.run === 'quiet-regression',
            ),
          ).toHaveLength(1)
          expect(reduceDispatchStatus(events, 'quiet-regression').queued).toBe(queued ? 3 : 0)
          if (++ticks === 30) stop.abort()
          clock.advance(1000)
        },
      })
      expect(ticks).toBe(30)
      expect(fx.tickets.claims).toEqual([])
      expect(fx.err).toEqual([])
    } finally {
      await fx.cleanup()
    }
  })
}

for (const condition of ['dependency', 'invalid', 'creation'] as const) {
  test(`quiet watch preserves standing ${condition} diagnostics with bounded journal`, async () => {
    const clock = manualClock()
    const creationKey = crypto.randomUUID()
    const fx = await makeFixture(
      condition === 'dependency'
        ? [
            readyTicket('T-blocked', { blockedBy: ['T-9'] }),
            readyTicket('T-9', { state: 'In Progress' }),
          ]
        : condition === 'creation'
          ? [readyTicket('T-creating', { creationKey })]
          : [],
      happyHandlers(),
      `ticketScanIntervalSeconds = 1\n${DISPATCH_CONFIG_TOML}`,
      clock,
    )
    const stop = new AbortController()
    let ticks = 0
    let baseline = 0
    let initialDiagnostics: string[] = []
    let changed = false
    const listing = fx.tickets.listReady.bind(fx.tickets)
    if (condition === 'invalid')
      fx.tickets.listReady = async (criteria) => ({
        ...(await listing(criteria)),
        diagnostics: [changed ? 'invalid changed' : 'invalid original'],
      })
    try {
      if (condition === 'creation') {
        await fx.store.ensureRepo(fx.origin)
        await fx.store.appendRepo(fx.origin, {
          actor: KERNEL,
          type: 'harvest.started',
          payload: {
            run: 'h_idle',
            observations: [{ build: 'origin', seq: 1 }],
            scan: { kind: 'harvest-scan', rev: 0 },
          },
        })
        await fx.store.appendRepo(fx.origin, {
          actor: KERNEL,
          type: 'harvest.proposal.id-reserved',
          payload: {
            run: 'h_idle',
            proposalKey: 'idle',
            id: creationKey,
          },
        })
        await fx.store.appendRepo(fx.origin, { actor: KERNEL, type: 'harvest.paused', payload: {} })
      }
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        wire: fx.wire,
        kernelRunId: 'standing-idle',
        signal: stop.signal,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        sleep: async () => {
          ++ticks
          const events = await fx.store.getRepoEvents(fx.origin)
          const completions = events.filter((e) => e.type === 'dispatcher.tick-completed')
          const status = reduceDispatchStatus(events, 'standing-idle')
          const scan = events.findLast((e) => e.type === 'dispatcher.ticket-scan-completed')!
          const counter =
            condition === 'dependency'
              ? 'dependencyBlocked'
              : condition === 'invalid'
                ? 'invalidTickets'
                : 'creationWithheld'
          expect(scan.type).toBe('dispatcher.ticket-scan-completed')
          if (scan.type === 'dispatcher.ticket-scan-completed')
            expect(scan.payload[counter]).toBe(changed && condition === 'creation' ? 0 : 1)
          const completion = completions.at(-1)!
          if (completion.type === 'dispatcher.tick-completed')
            expect(completion.payload.counters[counter]).toBe(
              changed && condition === 'creation' ? 0 : 1,
            )

          if (!changed) expect(status.diagnostics.length).toBeGreaterThan(0)
          if (ticks === 1) initialDiagnostics = status.diagnostics
          if (ticks === 10) baseline = events.length
          const limit = condition === 'dependency' ? 1000 : 20
          if (ticks >= 10 && ticks <= limit) {
            expect(events.length).toBe(baseline)
            expect(completions).toHaveLength(1)
            expect(status.diagnostics).toEqual(initialDiagnostics)
          }
          const { readDispatcherLiveness } = await import('./dispatcher-liveness')
          const { dispatcher } = await readDispatcherLiveness(fx.store, fx.origin, clock())
          expect(dispatcher.state).toBe('held')
          const { projectRepositoryStatus } = await import('./repository-status')
          expect(projectRepositoryStatus(fx.origin, events, dispatcher).dispatcher).toEqual(
            dispatcher,
          )

          expect(dispatcher.holder!.lastTickAt).toBe(clock().toISOString())
          expect(dispatcher.holder!.lastTickAgeMs).toBe(0)
          if (ticks === limit) {
            changed = true
            if (condition === 'dependency')
              fx.tickets.add(readyTicket('T-blocked', { blockedBy: ['T-other'] }))
            if (condition === 'creation')
              fx.tickets.add(readyTicket('T-creating', { creationKey, state: 'Triage' }))
          }
          if (ticks > limit) {
            expect(completions).toHaveLength(2)
            expect(status.diagnostics).not.toEqual(initialDiagnostics)
            if (ticks === limit + 3) stop.abort()
          }
          clock.advance(ticks === limit ? 1000 : 10)
        },
      })
      expect(fx.tickets.claims).toEqual([])
    } finally {
      stop.abort()
      await fx.cleanup()
    }
  }, 30_000)
}

test('a holder change at begin fences the tick before ticket work', async () => {
  const fx = await makeFixture(readyTicket('fenced-ticket'), happyHandlers())
  const begin = fx.store.beginRepoTick.bind(fx.store)
  fx.store.beginRepoTick = async (repo, holder) => {
    await fx.store.releaseRepoLease(repo, holder)
    await fx.store.claimRepoLease(repo, 'replacement', 60_000)
    return begin(repo, holder)
  }
  try {
    await abDispatch({
      targetRepo: fx.checkout,
      kernelRunId: 'fenced-run',
      once: true,
      env: {},
      exec: spawnExec,
      wire: fx.wire,
      stdout: () => {},
      stderr: () => {},
    })
    expect(fx.tickets.claims).toEqual([])
    expect(await fx.store.listBuilds()).toEqual([])
    const events = await fx.store.getRepoEvents(fx.origin)
    expect(
      events.filter(
        (event) =>
          event.type === 'dispatcher.tick-started' ||
          event.type === 'dispatcher.tick-completed' ||
          event.type === 'dispatcher.tick-failed',
      ),
    ).toEqual([])
    expect((await fx.store.getRepo(fx.origin))!.lease!.holder).toBe('replacement')
  } finally {
    await fx.cleanup()
  }
})

for (const lost of ['recorded', 'idle', 'failed'] as const) {
  test(`watch survives a lost finish response after a committed ${lost} tick`, async () => {
    const clock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    const stop = new AbortController()
    const finish = fx.store.finishRepoTick.bind(fx.store)
    let finishes = 0
    let lostResponses = 0
    let ticks = 0
    let readBlocked = false
    const read = fx.store.getReducerValue.bind(fx.store)
    fx.store.getReducerValue = async (...args) => {
      if (readBlocked) throw new Error('read blocked after lost response')
      return read(...args)
    }
    fx.store.finishRepoTick = async (...args) => {
      // Simulate remote JSON decoding, including object-valued wire telemetry.
      if (args[2].outcome === 'completed')
        args[2].counters.forgeRequests = {
          total: 3,
          unattributed: 0,
          builds: [{ build: 'hot', requests: 3 }],
          complete: true,
        }
      const result = await finish(...args)
      finishes++
      if (finishes === (lost === 'idle' ? 2 : 1)) {
        expect(result).not.toBeNull()
        lostResponses++
        readBlocked = true
        throw new Error('injected response loss after commit')
      }
      return result
    }
    const getRepo = fx.store.getRepo.bind(fx.store)
    fx.store.getRepo = async (...args) => {
      const record = await getRepo(...args)
      return record === null ? null : structuredClone(record)
    }
    if (lost === 'failed') {
      const listReady = fx.tickets.listReady.bind(fx.tickets)
      let scans = 0
      fx.tickets.listReady = async (...args) => {
        if (++scans === 1) throw new Error('injected ticket scan failure')
        return listReady(...args)
      }
    }
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        kernelRunId: 'lost-finish-response',
        env: {},
        exec: spawnExec,
        wire: fx.wire,
        signal: stop.signal,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        sleep: async () => {
          expect((await fx.store.getRepo(fx.origin))!.tick!.finished!.completedAt).toBe(
            clock().toISOString(),
          )
          readBlocked = false
          if (++ticks === 3) stop.abort()
          clock.advance(1000)
        },
      })
      expect(ticks).toBe(3)
      expect(finishes).toBe(3)
      expect(lostResponses).toBe(1)
      const events = await fx.store.getRepoEvents(fx.origin)
      expect(events.filter((event) => event.type === 'dispatcher.tick-completed')).toHaveLength(1)
      expect(events.filter((event) => event.type === 'dispatcher.tick-failed')).toHaveLength(
        lost === 'failed' ? 1 : 0,
      )
      expect(events.findLast((event) => event.type === 'dispatcher.run-stopped')).toMatchObject({
        payload: { outcome: 'normal' },
      })
      expect(fx.err).toEqual(
        lost === 'failed'
          ? [expect.stringContaining('tick failed: injected ticket scan failure')]
          : [],
      )
    } finally {
      stop.abort()
      await fx.cleanup()
    }
  })
}

test('unfocused frontend leaves the supervised kernel ticking and running a ready ticket', async () => {
  const { DispatchFrontend } = await import('./dispatch-frontend')
  const fx = await makeFixture(readyTicket('T-focus-kernel'), happyHandlers())
  const stop = new AbortController()
  let focus: ((focused: boolean) => void) | undefined
  let reads = 0
  const presentationStore = new Proxy(fx.store, {
    get(target, key) {
      const value = Reflect.get(target, key, target)
      if (typeof value !== 'function') return value
      return (...args: unknown[]) => {
        if (/^(get|list|read)/u.test(String(key))) reads++
        return Reflect.apply(value, target, args)
      }
    },
  })
  const term = fakeTerminal()
  const frontend = new DispatchFrontend({
    repo: fx.origin,
    checkout: fx.checkout,
    storeRef: 'memory',
    store: presentationStore,
    env: {},
    once: false,
    terminal: term,
    input: {
      start(_handler, hooks) {
        focus = hooks!.onFocus
        focus!(false)
        reads = 0 // The bounded startup seed precedes input/focus ownership.
        return () => {}
      },
    },
    launchChild: ({ run }) => {
      const completed = abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        kernelRunId: run,
        wire: fx.wire,
        signal: stop.signal,
        intervalMs: 20,
      }).then(() => ({ outcome: 'normal' as const, exitCode: 0 }))
      return {
        completed,
        async stop() {
          stop.abort()
          await completed
        },
      }
    },
  })
  let running: Promise<void> | undefined
  try {
    running = frontend.run()
    await waitFor(async () => {
      const builds = await fx.store.listBuilds()
      if (builds.length === 0) return false
      return (await fx.store.getEvents(builds[0]!.slug)).some(
        (event) => event.type === 'session.started',
      )
    })
    // The tick that launched the session completes after its last stage.
    await waitFor(async () =>
      (await fx.store.getRepoEvents(fx.origin)).some(
        (event) => event.type === 'dispatcher.tick-completed',
      ),
    )
    expect(fx.tickets.claims.length).toBeGreaterThan(0)
    const slug = (await fx.store.listBuilds())[0]!.slug
    await waitFor(() => term.all().includes(slug))
    focus!(true)
    expect(reads).toBeGreaterThan(0)
  } finally {
    stop.abort()
    await running
    await fx.cleanup()
  }
}, 30_000)
for (const intake of [true, false]) {
  for (const hosted of [true, false]) {
    for (const interactive of [false, true]) {
      test(`warmed idle tick makes exactly thirteen backing calls (intake=${intake}, hosted=${hosted}, interactive=${interactive})`, async () => {
        const clock = manualClock()
        const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
        await fx.store.ensureRepo(fx.origin)
        await fx.store.appendRepo(fx.origin, {
          actor: DISPATCHER,
          type: 'dispatcher.handoff-started',
          payload: {
            correlation: 'historical-remote',
            run: 'historical-predecessor',
            lineage: 'old-launcher',
            from: runtimeIdentity(),
            to: runtimeIdentity(),
            root: '/cache',
            cacheId: 'old',
            target: { mode: 'installed', key: 'old', source: '/old' },
            remoteBuilds: Array.from({ length: 100 }, (_, i) => ({
              slug: `finished-${i}`,
              instance: `old-${i}`,
            })),
          },
        })
        const stop = new AbortController()
        const calls: string[] = []
        let measuring = false
        let ticks = 0
        // The repository lease heartbeat, captured so one healthy beat can be
        // measured alongside the idle tick.
        const interval = globalThis.setInterval
        let beat: (() => void) | undefined
        globalThis.setInterval = ((callback: () => void, delay: number, ...args: unknown[]) => {
          if (delay === 20_000) beat = callback
          return interval(callback, delay, ...args)
        }) as typeof setInterval
        const store = new Proxy(fx.store, {
          get(target, key) {
            const value = Reflect.get(target, key)
            if (typeof value !== 'function') return value
            return (...args: unknown[]) => {
              if (measuring) calls.push(String(key))
              return value.apply(target, args)
            }
          },
        })
        try {
          await abDispatch({
            targetRepo: fx.checkout,
            kernelRunId: 'idle-count',
            env: {},
            exec: spawnExec,
            wire: () => {
              const wiring = fx.wire()
              if (hosted) {
                wiring.workspaces = Object.assign(wiring.workspaces, {
                  harvestExecution: {
                    start: async () => {
                      throw new Error('quiet tick provisioned harvest')
                    },
                  } as unknown as HarvestExecution,
                })
              }
              return { ...wiring, store }
            },
            intake,
            terminal: interactive ? fakeTerminal() : undefined,
            signal: stop.signal,
            stdout: () => {},
            stderr: (line) => fx.err.push(line),
            sleep: async () => {
              // Include the asynchronous launch gate and any work it initiates.
              await new Promise((resolve) => setTimeout(resolve, 0))
              if (++ticks === 1) {
                measuring = true
                return
              }
              measuring = false
              expect(calls).toEqual([
                'beginRepoTick',
                'getRepo',
                'getReducerValue',
                'listBuilds',
                'getRepoBuildDigests',
                // Observation samples readiness before janitor work.
                ...(!intake ? ['getRepoReadiness'] : []),
                // The janitor's wake head and due builds (#1493); no feed
                // read while the head has not moved.
                'getRepoWakeHead',
                'listWorkBuilds',
                // Bounded duty reads: settlement's open executions, then the
                // sweep's ticket waits and lease due times. Recovery needs
                // no listing on a quiet tick. None reads an event row.
                'listWorkBuilds',
                'listWorkBuilds',
                // Node admission's open-node duty query (#1511).
                'listWorkBuilds',
                'listWorkBuilds',
                // The checkpoint samples a single readiness head (#1522).
                ...(intake ? ['getRepoReadiness'] : []),
                'finishRepoTick',
              ])
              // A healthy renewal of an idle holder's lease is one request:
              // reclaiming adds nothing while the lease is healthy.
              calls.length = 0
              measuring = true
              beat!()
              await settleBeat()
              measuring = false
              expect(calls).toEqual(['heartbeatRepo'])
              stop.abort()
            },
          })
          expect(ticks).toBe(2)
          expect(fx.err).toEqual([])
          expect(fx.agents.sessions.size).toBe(0)
        } finally {
          globalThis.setInterval = interval
          stop.abort()
          await fx.cleanup()
        }
      })
    }
  }
}

/** Let a fired heartbeat's store calls (beat, then the resolver's read and
 * claim) settle without a timer. */
async function settleBeat(): Promise<void> {
  for (let turn = 0; turn < 20; turn++) await Promise.resolve()
}

for (const renewal of ['success', 'error', 'lost', 'peer'] as const) {
  test(`lease currency uses safe heartbeat deadlines (${renewal})`, async () => {
    const clock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    const stop = new AbortController()
    const interval = globalThis.setInterval
    let beat: (() => void) | undefined
    globalThis.setInterval = ((callback: () => void, delay: number, ...args: unknown[]) => {
      if (delay === 20_000) beat = callback
      return interval(callback, delay, ...args)
    }) as typeof setInterval
    const claim = fx.store.claimRepoLease.bind(fx.store)
    const heartbeat = fx.store.heartbeatRepo.bind(fx.store)
    let claims = 0
    let ticks = 0
    let holder: string | undefined
    fx.store.claimRepoLease = async (repo, claimant, ttl) => {
      if (claimant !== 'peer') claims++
      holder ??= claimant
      return claim(repo, claimant, ttl)
    }
    fx.store.heartbeatRepo = async (...args) => {
      if (renewal === 'error') throw new Error('unreachable')
      // A beat the store refuses while the record still names this run (a
      // stalled host's lapsed lease) is reclaimed, never read as a takeover.
      if (renewal === 'lost') return false
      return heartbeat(...args)
    }
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        wire: fx.wire,
        signal: stop.signal,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        sleep: async () => {
          ticks++
          if (ticks === 1) {
            expect(claims).toBe(1)
            if (renewal === 'peer') {
              // The holder stalls past expiry and a live peer takes over.
              clock.advance(61_000)
              expect(await fx.store.claimRepoLease(fx.origin, 'peer', 60_000)).toBe(true)
              beat!()
              await settleBeat()
              return
            }
            clock.advance(50_000)
            beat!()
            await settleBeat()
            clock.advance(11_000)
          } else if (ticks === 2) {
            expect(claims).toBe(renewal === 'success' ? 1 : 2)
            // Expire even the successfully renewed grant; reclaim next tick.
            clock.advance(61_000)
          } else {
            expect(claims).toBe(renewal === 'success' ? 2 : 3)
            stop.abort()
          }
        },
      })
      expect(ticks).toBe(renewal === 'peer' ? 1 : 3)
      expect(fx.err).toEqual(
        renewal === 'peer' ? ['dispatcher superseded by another invocation — detaching'] : [],
      )
      const repoEvents = await fx.store.getRepoEvents(fx.origin)
      // Never a yield to ourselves.
      expect(
        repoEvents.filter(
          (event) => event.type === 'dispatcher.tick-yielded' && event.payload.holder === holder,
        ),
      ).toEqual([])
      const stopped = repoEvents.filter((event) => event.type === 'dispatcher.run-stopped')
      expect(
        stopped.map((event) => (event.payload as { reason?: string }).reason ?? 'normal'),
      ).toEqual([renewal === 'peer' ? 'superseded' : 'normal'])
      if (renewal === 'peer')
        expect((await fx.store.getRepo(fx.origin))?.lease?.holder).toBe('peer')
    } finally {
      globalThis.setInterval = interval
      stop.abort()
      await fx.cleanup()
    }
  })
}

/** Durable evidence of a run's stop and of any yield naming `holder`. */
async function leaseOutcome(fx: Fixture, holder: string | undefined) {
  const events = await fx.store.getRepoEvents(fx.origin)
  return {
    selfYields: events.filter(
      (event) => event.type === 'dispatcher.tick-yielded' && event.payload.holder === holder,
    ).length,
    stops: events
      .filter((event) => event.type === 'dispatcher.run-stopped')
      .map((event) => (event.payload as { reason?: string }).reason ?? 'normal'),
  }
}

for (const stage of ['tick-start', 'begin', 'finish'] as const) {
  test(`a stall past lease expiry at ${stage} reclaims and keeps dispatching`, async () => {
    const clock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    const stop = new AbortController()
    const claim = fx.store.claimRepoLease.bind(fx.store)
    const begin = fx.store.beginRepoTick.bind(fx.store)
    const finish = fx.store.finishRepoTick.bind(fx.store)
    let holder: string | undefined
    let claims = 0
    let armed = false
    let finished = 0
    fx.store.claimRepoLease = async (repo, claimant, ttl) => {
      holder ??= claimant
      claims++
      return claim(repo, claimant, ttl)
    }
    fx.store.beginRepoTick = async (repo, run) => {
      if (armed && stage === 'begin') {
        armed = false
        clock.advance(61_000)
      }
      return begin(repo, run)
    }
    fx.store.finishRepoTick = async (repo, run, completion, events) => {
      if (armed && stage === 'finish') {
        armed = false
        clock.advance(61_000)
      }
      const result = await finish(repo, run, completion, events)
      if (result !== null) finished++
      return result
    }
    let ticks = 0
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        wire: fx.wire,
        signal: stop.signal,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        sleep: async () => {
          ticks++
          if (ticks === 1) {
            expect(finished).toBe(1)
            if (stage === 'tick-start') clock.advance(61_000)
            else armed = true
          } else if (ticks === 2) {
            // The stalled tick reclaimed its own lease and closed its boundary.
            expect(claims).toBe(2)
            expect(finished).toBe(2)
          } else {
            expect(finished).toBe(3)
            stop.abort()
          }
        },
      })
      expect(ticks).toBe(3)
      expect(fx.err).toEqual([])
      expect(await leaseOutcome(fx, holder)).toEqual({ selfYields: 0, stops: ['normal'] })
    } finally {
      stop.abort()
      await fx.cleanup()
    }
  })
}

test('configured lease timing sets the beat interval and the stored expiry', async () => {
  const clock = manualClock()
  const fx = await makeFixture(
    [],
    happyHandlers(),
    DISPATCH_CONFIG_TOML.replace(
      '[policy]\n',
      '[policy]\ndispatchLeaseTimeoutSeconds = 120\ndispatchLeaseRenewalSeconds = 30\n',
    ),
    clock,
  )
  const stop = new AbortController()
  const interval = globalThis.setInterval
  const delays: number[] = []
  globalThis.setInterval = ((callback: () => void, delay: number, ...args: unknown[]) => {
    delays.push(delay)
    return interval(callback, delay, ...args)
  }) as typeof setInterval
  try {
    await abDispatch({
      targetRepo: fx.checkout,
      env: {},
      exec: spawnExec,
      wire: fx.wire,
      signal: stop.signal,
      stdout: () => {},
      stderr: (line) => fx.err.push(line),
      sleep: async () => {
        const lease = (await fx.store.getRepo(fx.origin))?.lease
        expect(Date.parse(lease!.expiresAt)).toBe(clock().getTime() + 120_000)
        stop.abort()
      },
    })
    expect(delays).toContain(30_000)
    expect(delays).not.toContain(20_000)
  } finally {
    globalThis.setInterval = interval
    stop.abort()
    await fx.cleanup()
  }
})

for (const adoption of ['claimed', 'claim-throws'] as const) {
  test(`a reloaded lease pair is adopted at the next tick through one claim (${adoption})`, async () => {
    const clock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    const stop = new AbortController()
    const interval = globalThis.setInterval
    const clear = globalThis.clearInterval
    const beats = new Map<unknown, { delay: number; callback: () => void }>()
    globalThis.setInterval = ((callback: () => void, delay: number, ...args: unknown[]) => {
      const handle = interval(callback, delay, ...args)
      if (delay === 20_000 || delay === 90_000) beats.set(handle, { delay, callback })
      return handle
    }) as typeof setInterval
    globalThis.clearInterval = ((handle: Parameters<typeof clearInterval>[0]) => {
      beats.delete(handle)
      return clear(handle)
    }) as typeof clearInterval
    const claim = fx.store.claimRepoLease.bind(fx.store)
    const ttls: number[] = []
    let failAdoption = adoption === 'claim-throws'
    fx.store.claimRepoLease = async (repo, claimant, ttl) => {
      ttls.push(ttl)
      if (ttl === 120_000 && failAdoption) {
        failAdoption = false
        throw new Error('store unreachable')
      }
      return claim(repo, claimant, ttl)
    }
    const expiry = async () => Date.parse((await fx.store.getRepo(fx.origin))!.lease!.expiresAt)
    let ticks = 0
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        wire: fx.wire,
        signal: stop.signal,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        sleep: async () => {
          ticks++
          if (ticks === 1) {
            expect(await expiry()).toBe(clock().getTime() + 60_000)
            expect([...beats.values()].map((beat) => beat.delay)).toEqual([20_000])
            expect(ttls).toEqual([60_000])
            await writeFile(
              join(fx.checkout, 'autobuild.toml'),
              DISPATCH_CONFIG_TOML.replace(
                '[policy]\n',
                '[policy]\ndispatchLeaseTimeoutSeconds = 120\ndispatchLeaseRenewalSeconds = 90\n',
              ),
            )
            clock.advance(1_000)
            return
          }
          if (ticks === 2 && adoption === 'claim-throws') {
            // The held pair stays in force; the next tick retries.
            expect(ttls).toEqual([60_000, 120_000])
            expect([...beats.values()].map((beat) => beat.delay)).toEqual([20_000])
            return
          }
          const adopted = adoption === 'claimed' ? [60_000, 120_000] : [60_000, 120_000, 120_000]
          expect(ttls).toEqual(adopted)
          expect(await expiry()).toBe(clock().getTime() + 120_000)
          const live = [...beats.values()]
          expect(live.map((beat) => beat.delay)).toEqual([90_000])
          clock.advance(5_000)
          live[0]!.callback()
          await settleBeat()
          expect(await expiry()).toBe(clock().getTime() + 120_000)
          expect(ttls).toEqual(adopted)
          stop.abort()
        },
      })
      expect(fx.err).toEqual([])
    } finally {
      globalThis.setInterval = interval
      globalThis.clearInterval = clear
      stop.abort()
      await fx.cleanup()
    }
  })
}

for (const race of ['stale-beat', 'overlapping-reclaim'] as const) {
  test(`a shortened lease pair is never undone by an older renewal (${race})`, async () => {
    const clock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    const stop = new AbortController()
    const interval = globalThis.setInterval
    let beat: (() => void) | undefined
    globalThis.setInterval = ((callback: () => void, delay: number, ...args: unknown[]) => {
      if (delay === 20_000) beat ??= callback
      return interval(callback, delay, ...args)
    }) as typeof setInterval
    const claim = fx.store.claimRepoLease.bind(fx.store)
    const heartbeat = fx.store.heartbeatRepo.bind(fx.store)
    const begin = fx.store.beginRepoTick.bind(fx.store)
    const ttls: number[] = []
    let delayNextClaim = false
    let releaseClaim: (() => void) | undefined
    fx.store.claimRepoLease = async (repo, claimant, ttl) => {
      if (claimant === 'peer') return claim(repo, claimant, ttl)
      if (delayNextClaim) {
        delayNextClaim = false
        // The beat's reclaim lands in the store, but its answer is late.
        const granted = await claim(repo, claimant, ttl)
        ttls.push(ttl)
        await new Promise<void>((resolve) => {
          releaseClaim = resolve
          setTimeout(resolve, 20)
        })
        return granted
      }
      ttls.push(ttl)
      return claim(repo, claimant, ttl)
    }
    let staleBeat: ((alive: boolean) => void) | undefined
    fx.store.heartbeatRepo = async (...args) => {
      if (race === 'overlapping-reclaim') {
        // A refused beat hands the lease to the resolver, which reclaims
        // under the held 60 s TTL while the reload is adopted.
        delayNextClaim = true
        return false
      }
      const alive = await heartbeat(...args)
      return new Promise<boolean>((resolve) => {
        staleBeat = () => resolve(alive)
      })
    }
    let begins = 0
    fx.store.beginRepoTick = async (repo, run) => {
      begins++
      return begin(repo, run)
    }
    const expiry = async () => Date.parse((await fx.store.getRepo(fx.origin))!.lease!.expiresAt)
    let ticks = 0
    let beginsBefore = 0
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        wire: fx.wire,
        signal: stop.signal,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        sleep: async () => {
          ticks++
          if (ticks === 1) {
            // A beat is sent under 60/20, then the pair is reloaded as 30/10.
            beat!()
            await settleBeat()
            await writeFile(
              join(fx.checkout, 'autobuild.toml'),
              DISPATCH_CONFIG_TOML.replace(
                '[policy]\n',
                '[policy]\ndispatchLeaseTimeoutSeconds = 30\ndispatchLeaseRenewalSeconds = 10\n',
              ),
            )
            clock.advance(1_000)
            return
          }
          if (ticks === 2) {
            releaseClaim?.()
            // The stale beat answers only after the shorter pair was adopted.
            staleBeat?.(true)
            await settleBeat()
            // The adoption was the last write to the stored TTL.
            expect(ttls.at(-1)).toBe(30_000)
            expect(await expiry()).toBe(clock().getTime() + 30_000)
            // The host stalls past the new expiry and a live peer takes over.
            clock.advance(31_000)
            expect(await fx.store.claimRepoLease(fx.origin, 'peer', 60_000)).toBe(true)
            beginsBefore = begins
            return
          }
          stop.abort()
        },
      })
      // The local deadline followed the stored 30 s TTL, so the woken run
      // resolved the takeover before opening another tick boundary.
      expect(begins).toBe(beginsBefore)
      expect(fx.err).toEqual(['dispatcher superseded by another invocation — detaching'])
      expect((await fx.store.getRepo(fx.origin))?.lease?.holder).toBe('peer')
    } finally {
      globalThis.setInterval = interval
      stop.abort()
      await fx.cleanup()
    }
  })
}

for (const point of ['after-execution-lease', 'last-await'] as const) {
  test(`a launch that resumes after a peer took over starts nothing (${point})`, async () => {
    const clock = manualClock()
    const fx = await makeFixture(
      readyTicket('stalled-launch'),
      happyHandlers(),
      DISPATCH_CONFIG_TOML,
      clock,
    )
    const stop = new AbortController()
    const takeOver = async () => {
      clock.advance(61_000)
      expect(await fx.store.claimRepoLease(fx.origin, 'peer', 60_000)).toBe(true)
    }
    let launchSlug: string | undefined
    const claimLease = fx.store.claimLease.bind(fx.store)
    fx.store.claimLease = async (slug, holder, ttl) => {
      const claimed = await claimLease(slug, holder, ttl)
      if (point === 'after-execution-lease' && launchSlug === undefined) {
        launchSlug = slug
        // The host stalls right after the launch reserved its execution lease.
        await takeOver()
      }
      return claimed
    }
    let starts = 0
    const pushesBefore = () => fx.forge.pushes.length
    let pushes = 0
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        wire: () => {
          const wiring = fx.wire()
          const execution = wiring.buildExecution
          wiring.buildExecution = {
            start: async (...args) => {
              starts++
              return execution.start(...args)
            },
          }
          if (point === 'last-await') {
            wiring.storeRef = 'http://store.invalid'
            wiring.credentialIssuer = (async (
              _ref: string,
              _token: unknown,
              scope: { id: string },
            ) => {
              launchSlug = scope.id
              // The last await before the executor starts.
              await takeOver()
              return 'scoped-token'
            }) as unknown as typeof wiring.credentialIssuer
          }
          return wiring
        },
        signal: stop.signal,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        sleep: async () => {
          pushes = fx.forge.pushes.length
          stop.abort()
        },
      })
      expect(launchSlug).toBeDefined()
      const slug = launchSlug!
      expect(starts).toBe(0)
      const buildEvents = await fx.store.getEvents(slug)
      expect(
        buildEvents.filter((event) =>
          ['execution.started', 'infrastructure.failed', 'dispatch.failed'].includes(event.type),
        ),
      ).toEqual([])
      const repoEvents = await fx.store.getRepoEvents(fx.origin)
      expect(repoEvents.filter((event) => event.type === 'dispatcher.runner-settled')).toEqual([])
      expect(
        repoEvents
          .filter((event) => event.type === 'dispatcher.run-stopped')
          .map((event) => (event.payload as { reason?: string }).reason),
      ).toEqual(['superseded'])
      // The execution lease was released, so the peer can launch at once.
      expect(await fx.store.claimLease(slug, 'peer-execution', 60_000)).toBe(true)
      expect(fx.forge.pushes.length).toBe(pushes)
      expect(pushesBefore()).toBe(pushes)
      expect((await fx.store.getRepo(fx.origin))?.lease?.holder).toBe('peer')
    } finally {
      stop.abort()
      await fx.cleanup()
    }
  })
}

test('a child that exits after a peer took over settles nothing on the forge', async () => {
  const clock = manualClock()
  const fx = await makeFixture(
    readyTicket('late-exit'),
    happyHandlers(),
    DISPATCH_CONFIG_TOML,
    clock,
  )
  const stop = new AbortController()
  let slug: string | undefined
  let pushesAtTakeover: number | undefined
  let forgeCallsAfter = 0
  try {
    await abDispatch({
      targetRepo: fx.checkout,
      env: {},
      exec: spawnExec,
      wire: () => {
        const wiring = fx.wire()
        const execution = wiring.buildExecution
        wiring.buildExecution = {
          start: async (input, auth) => {
            slug = input.slug
            const handle = await execution.start(input, auth)
            return {
              ...handle,
              completion: handle.completion.then(async (exit) => {
                // The host stalls while the child finishes; a peer takes over.
                clock.advance(61_000)
                expect(await fx.store.claimRepoLease(fx.origin, 'peer', 60_000)).toBe(true)
                pushesAtTakeover = fx.forge.pushes.length
                return exit
              }),
            }
          },
        }
        const forge = wiring.forge
        wiring.forge = new Proxy(forge, {
          get(target, key) {
            const value = Reflect.get(target, key, target)
            if (typeof value !== 'function') return value
            return (...args: unknown[]) => {
              if (
                pushesAtTakeover !== undefined &&
                !['observeRequests', 'withReadScope'].includes(String(key))
              )
                forgeCallsAfter++
              return value.apply(target, args)
            }
          },
        })
        return wiring
      },
      signal: stop.signal,
      stdout: () => {},
      stderr: (line) => fx.err.push(line),
      sleep: async () => {
        await waitFor(async () =>
          slug === undefined
            ? false
            : (await fx.store.getEvents(slug)).some((event) => event.type === 'execution.ended'),
        )
        stop.abort()
      },
    })
    expect(slug).toBeDefined()
    const events = await fx.store.getEvents(slug!)
    expect(events.filter((event) => event.type === 'execution.ended')).toHaveLength(1)
    const repoEvents = await fx.store.getRepoEvents(fx.origin)
    expect(repoEvents.filter((event) => event.type === 'dispatcher.runner-settled')).toEqual([])
    expect(
      repoEvents
        .filter((event) => event.type === 'dispatcher.run-stopped')
        .map((event) => (event.payload as { reason?: string }).reason),
    ).toEqual(['superseded'])
    expect(fx.forge.pushes.length).toBe(pushesAtTakeover!)
    expect(forgeCallsAfter).toBe(0)
    // The execution lease was released: the peer can launch at once.
    expect(await fx.store.claimLease(slug!, 'peer-execution', 60_000)).toBe(true)
  } finally {
    stop.abort()
    await fx.cleanup()
  }
})

for (const failingRead of ['getBuild', 'getReducerValue'] as const) {
  test(`harvest launch gate contains a transient ${failingRead} failure and retries next tick`, async () => {
    const fx = await makeFixture(readyTicket('gate-read-failure'), happyHandlers())
    const stop = new AbortController()
    let failGateRead = false
    let failures = 0
    let ticks = 0
    const create = fx.store.createBuild.bind(fx.store)
    fx.store.createBuild = async (...args) => {
      const result = await create(...args)
      // Creating a build dirties the view's digests and that build's record
      // after the tick's initial refresh, so the launch gate must read the
      // backing store (one getBuild for the record, not a roster listing).
      failGateRead = true
      return result
    }
    const store = new Proxy(fx.store, {
      get(target, key) {
        const value = Reflect.get(target, key, target)
        if (typeof value !== 'function') return value
        return (...args: unknown[]) => {
          const digestRead =
            key === 'getReducerValue' &&
            (args[1] as { reducer?: string } | undefined)?.reducer === 'buildDigest'
          if (failGateRead && (failingRead === 'getBuild' ? key === 'getBuild' : digestRead)) {
            failGateRead = false
            failures++
            throw new Error('transient gate read outage')
          }
          return value.apply(target, args)
        }
      },
    })
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        wire: () => ({ ...fx.wire(), store }),
        signal: stop.signal,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        sleep: async () => {
          // Let the entire fire-and-forget chain settle; an unhandled
          // rejection here fails the test even if the tick itself returned.
          await new Promise((resolve) => setTimeout(resolve, 0))
          ticks++
          expect(failures).toBe(1)
          if (ticks === 2) stop.abort()
        },
      })
      expect(ticks).toBe(2)
      expect(fx.err).toContain('harvest launch failed: transient gate read outage')
      expect(fx.err.filter((line) => line.includes('transient gate read outage'))).toHaveLength(1)
    } finally {
      stop.abort()
      await fx.cleanup()
    }
  })
}

test('startup forge hard failures are durable once per run, redacted, and do not gate dispatch', async () => {
  const { readinessChecks } = await import('../ports/forge/readiness')
  const fx = await makeFixture([], {})
  try {
    fx.forge.readiness = readinessChecks('fail', 'disabled secret-token')
    let calls = 0
    fx.forge.inspectReadiness = async () => {
      calls++
      return fx.forge.readiness
    }
    for (let i = 0; i < 2; i++)
      await abDispatch({
        targetRepo: fx.checkout,
        exec: spawnExec,
        env: { GITHUB_TOKEN: 'secret-token' },
        once: true,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        wire: fx.wire,
      })
    expect(calls).toBe(2)
    const events = (await fx.store.getRepoEvents(fx.origin)).filter(
      (event) => event.type === 'dispatcher.forge-readiness-failed',
    )
    // Four hard checks per run; archive refs are a recommendation with a
    // BuildStore fallback for leaf rewrites.
    expect(events).toHaveLength(8)
    expect(new Set(events.map((event) => event.payload.run)).size).toBe(2)
    expect(JSON.stringify(events)).not.toContain('secret-token')
    expect(
      events.every(
        (event) =>
          !['linear-history', 'root-freshness', 'archive-refs'].includes(event.payload.check),
      ),
    ).toBe(true)
    expect(fx.err.join('\n')).toContain('WARN Forge linear-history')
    expect(fx.err.join('\n')).toContain('WARN Forge archive-refs')
  } finally {
    await fx.cleanup()
  }
})

test('lease losers never inspect forge readiness', async () => {
  const fx = await makeFixture([], {})
  try {
    let calls = 0
    fx.forge.inspectReadiness = async () => {
      calls++
      return fx.forge.readiness
    }
    await fx.store.ensureRepo(fx.origin)
    await fx.store.claimRepoLease(fx.origin, 'other-holder', 60_000)
    await abDispatch({
      targetRepo: fx.checkout,
      env: {},
      exec: spawnExec,
      once: true,
      stdout: () => {},
      stderr: () => {},
      wire: fx.wire,
    })
    expect(calls).toBe(0)
    expect(
      (await fx.store.getRepoEvents(fx.origin)).filter(
        (event) => event.type === 'dispatcher.forge-readiness-failed',
      ),
    ).toHaveLength(0)
  } finally {
    await fx.cleanup()
  }
})
test('startup journal failures fail dispatch instead of claiming forge notices were delivered', async () => {
  const { readinessChecks } = await import('../ports/forge/readiness')
  const fx = await makeFixture([], {})
  try {
    fx.forge.readiness = readinessChecks('fail', 'Disabled')
    const append = fx.store.appendRepo.bind(fx.store)
    fx.store.appendRepo = async (repo, event) => {
      if (event.type === 'dispatcher.forge-readiness-failed')
        throw new Error('readiness journal unavailable')
      return append(repo, event)
    }
    await expect(
      abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        once: true,
        stdout: () => {},
        stderr: () => {},
        wire: fx.wire,
      }),
    ).rejects.toThrow('readiness journal unavailable')
    const events = await fx.store.getRepoEvents(fx.origin)
    expect(events.some((event) => event.type === 'dispatcher.tick-started')).toBe(false)
    expect(
      events.some(
        (event) => event.type === 'dispatcher.run-stopped' && event.payload.outcome === 'abnormal',
      ),
    ).toBe(true)
  } finally {
    await fx.cleanup()
  }
})
test('--web on a taken port fails before wiring, the lease or any startup append', async () => {
  const { WebPortInUseError } = await import('../web/server')
  const fx = await makeFixture([], {})
  const taken = Bun.serve({
    hostname: '127.0.0.1',
    port: 0,
    reusePort: false,
    fetch: () => new Response(),
  })
  try {
    let wired = false
    await expect(
      abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        plain: true,
        stdout: () => {},
        stderr: () => {},
        web: { port: taken.port!, json: false },
        wire: () => {
          wired = true
          return fx.wire()
        },
      }),
    ).rejects.toThrow(WebPortInUseError)
    expect(wired).toBe(false)
    const record = await fx.store.getRepo(fx.origin)
    expect(record?.lease).toBeUndefined()
    if (record !== null)
      expect(
        (await fx.store.getRepoEvents(fx.origin)).some(
          (event) => event.type === 'dispatcher.run-started',
        ),
      ).toBe(false)
  } finally {
    await taken.stop(true)
    await fx.cleanup()
  }
})

test('multiple watch ticks and refreshes inspect and publish each hard requirement only once', async () => {
  const { hardReadinessKeys, readinessChecks } = await import('../ports/forge/readiness')
  const fx = await makeFixture([], {})
  try {
    fx.forge.readiness = readinessChecks('fail', 'Disabled')
    let calls = 0
    fx.forge.inspectReadiness = async () => {
      calls++
      return fx.forge.readiness
    }
    const controller = new AbortController()
    let ticks = 0
    await abDispatch({
      targetRepo: fx.checkout,
      env: {},
      exec: spawnExec,
      signal: controller.signal,
      stdout: () => {},
      stderr: () => {},
      wire: fx.wire,
      sleep: async () => {
        if (++ticks >= 3) controller.abort()
      },
    })
    expect(calls).toBe(1)
    expect(
      (await fx.store.getRepoEvents(fx.origin)).filter(
        (event) => event.type === 'dispatcher.forge-readiness-failed',
      ),
    ).toHaveLength(hardReadinessKeys.length)
  } finally {
    await fx.cleanup()
  }
})

for (const network of [false, true]) {
  test(`compatibility dashboard keeps polling unfocused (network=${network})`, async () => {
    const fx = await makeFixture([], happyHandlers())
    const slug = 'focus-cadence'
    const ticket = { source: 'fake', id: 'FOCUS-CADENCE', title: 'Focus cadence' }
    await fx.store.createBuild({ slug, repo: fx.origin, ticket, branch: `ab/${slug}` })
    await fx.store.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: { repo: fx.origin, ticket, baseBranch: 'main' },
    })
    const stop = new AbortController()
    const term = fakeTerminal()
    let focus!: (focused: boolean) => void
    let positions = 0
    const store = new Proxy(fx.store, {
      get(target, key) {
        if (key === 'networkReads') return network
        const value = Reflect.get(target, key, target)
        if (typeof value !== 'function') return value
        return (...args: unknown[]) => {
          if (key === 'getRepoChangePosition') positions++
          return Reflect.apply(value, target, args)
        }
      },
    })
    // Presentation refresh runs on test time: the unfocused idle cadence is
    // 5 s, which the test advances instead of waiting out.
    const time = new FakeRefreshScheduler()
    const running = abDispatch({
      targetRepo: fx.checkout,
      env: {},
      exec: spawnExec,
      stdout: () => {},
      stderr: () => {},
      intervalMs: 60_000,
      wire: () => ({ ...fx.wire(), store }),
      terminal: term,
      signal: stop.signal,
      refreshScheduler: time,
      input: {
        start(_handler, hooks) {
          focus = hooks!.onFocus!
          return () => {}
        },
      },
    })
    try {
      await waitFor(() => term.all().includes('Autobuild'))
      focus(false)
      positions = 0
      await time.advance(750)
      // Let any read the advance released reach the store.
      await new Promise((resolve) => setTimeout(resolve, 100))
      if (network) expect(positions).toBe(0)
      else expect(positions).toBeGreaterThan(0)
      await time.advance(5_000)
      await waitFor(() => positions > 0)
      const before = positions
      focus(true)
      await waitFor(() => positions > before)
    } finally {
      stop.abort()
      await running
      await fx.cleanup()
    }
  }, 15_000)
}

for (const mode of [
  'rejected',
  'invalid',
  'degraded',
  'failure-publication',
  'publication-before-begin',
  'publication-lost-response',
  'outage-shutdown',
  'persistent',
] as const) {
  test(`watch survives repository read failure: ${mode}`, async () => {
    const clock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    const stop = new AbortController()
    const get = fx.store.getReducerValue.bind(fx.store)
    const begin = fx.store.beginRepoTick.bind(fx.store)
    const append = fx.store.appendRepo.bind(fx.store)
    const finish = fx.store.finishRepoTick.bind(fx.store)
    const outage = [
      'failure-publication',
      'publication-before-begin',
      'publication-lost-response',
      'outage-shutdown',
    ].includes(mode)
    let reportingAttempts = 0
    fx.store.finishRepoTick = async (...args) => {
      if (outage && args[2].outcome === 'failed' && sleeps < 3) {
        reportingAttempts++
        throw new Error('report writes refused')
      }
      return finish(...args)
    }
    let armed = false
    let failures = 0
    let sleeps = 0
    const warnings: string[] = []
    fx.store.beginRepoTick = async (...args) => {
      if (mode === 'publication-before-begin' && sleeps === 0) {
        armed = true
        throw new Error('injected repository read failure')
      }
      const result = await begin(...args)
      if (sleeps === 0 && mode !== 'degraded') armed = true
      return result
    }
    fx.store.appendRepo = async (...args) => {
      if (outage && args[1].type === 'dispatcher.tick-failed') {
        reportingAttempts++
        if (sleeps < 3) throw new Error('report writes refused')
        if (mode === 'publication-lost-response' && sleeps === 3) {
          await append(...args)
          throw new Error('report response lost')
        }
      }
      const result = await append(...args)
      if (
        mode === 'degraded' &&
        failures === 0 &&
        args[1].type === 'dispatcher.ticket-source-degraded'
      )
        armed = true
      return result
    }
    fx.store.getReducerValue = async (scope, request) => {
      const result = await get(scope, request)
      if (armed && request.reducer === 'repositoryReadFacts') {
        failures++
        if (mode !== 'persistent' && !outage) armed = false
        if (mode === 'invalid') {
          const value = structuredClone(result.value) as Record<string, unknown>
          value.settings = { intake: 'broken' }
          return { ...result, value: value as typeof result.value }
        }
        throw new Error('injected repository read failure')
      }
      return result
    }
    const originalList = fx.tickets.listReady.bind(fx.tickets)
    if (mode === 'degraded')
      fx.tickets.listReady = async (...args) => {
        if (sleeps === 0) throw new TicketSourceRateLimitError('fake', clock().getTime() + 1000)
        return originalList(...args)
      }
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => warnings.push(line),
        plain: true,
        signal: stop.signal,
        intervalMs: 1,
        wire: fx.wire,
        sleep: async (ms) => {
          sleeps++
          if (outage) {
            if (sleeps <= (mode === 'publication-lost-response' ? 4 : 3))
              expect(ms).toBeGreaterThanOrEqual(1000)
            clock.advance(ms)
            if (mode === 'outage-shutdown' || sleeps === 5) {
              armed = false
              stop.abort()
            }
            if (sleeps >= 3) armed = false
            return
          }
          if (mode === 'persistent' && sleeps === 7) {
            const attention = new RepositoryAttention()
            for (const event of await fx.store.getRepoEvents(fx.origin)) attention.fold(event)
            expect(
              attention
                .pending(clock())
                .some((item) => item.observation.type === 'dispatcher.tick-failure-persistent'),
            ).toBe(true)
          }
          if (mode === 'persistent' && sleeps < 7) {
            clock.advance(60_000)
          } else {
            armed = false
            if (sleeps >= (mode === 'persistent' ? 8 : 2)) stop.abort()
          }
        },
      })
      const events = await fx.store.getRepoEvents(fx.origin)
      const failed = events.filter((event) => event.type === 'dispatcher.tick-failed')
      if (outage) {
        expect(reportingAttempts).toBeGreaterThan(0)
        expect(warnings).toContainEqual(
          expect.stringContaining('tick failed: injected repository read failure'),
        )
        expect(warnings).toContainEqual(
          expect.stringContaining('tick failure unreported: report writes refused'),
        )
        if (mode === 'outage-shutdown') {
          expect(sleeps).toBe(1)
          expect(failed).toHaveLength(0)
        } else {
          expect(failed).toHaveLength(mode === 'publication-lost-response' ? 2 : 1)
          expect(failed[0]!.payload.error).toContain(
            'original tick error: injected repository read failure',
          )
          expect(failed[0]!.payload.error).toContain('3 failures')
        }
      } else expect(failed).toHaveLength(mode === 'persistent' ? 7 : 1)
      if (mode !== 'publication-before-begin') expect(failures).toBeGreaterThan(0)
      const attention = new RepositoryAttention()
      for (const event of events) attention.fold(event)
      expect(attention.pending(clock())).toEqual([])
      if (mode !== 'outage-shutdown')
        expect(events.some((event) => event.type === 'dispatcher.tick-completed')).toBe(true)
      expect(events.filter((event) => event.type === 'dispatcher.run-started')).toHaveLength(1)
      expect(events.filter((event) => event.type === 'dispatcher.run-stopped')).toHaveLength(1)
      expect(events.find((event) => event.type === 'dispatcher.run-stopped')).toMatchObject({
        payload: { outcome: 'normal' },
      })
      if (mode === 'invalid') {
        const error = failed[0]!.payload.error
        for (const field of [
          'repositoryReadFacts',
          '$.settings.intake',
          'cursor=',
          'autobuild=',
          'commit=',
        ])
          expect(error).toContain(field)
        expect(warnings.some((line) => line.includes(error))).toBe(true)
      }
    } finally {
      stop.abort()
      await fx.cleanup()
    }
  }, 30_000)
}

for (const shutdown of [false, true])
  test(`reporting outage preserves a peer's tick and lease (shutdown=${shutdown})`, async () => {
    const clock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    const stop = new AbortController()
    const finish = fx.store.finishRepoTick.bind(fx.store)
    const append = fx.store.appendRepo.bind(fx.store)
    let sleeps = 0
    let deferredReports = 0
    let peerTick: NonNullable<Awaited<ReturnType<typeof fx.store.getRepo>>>['tick']
    fx.tickets.listReady = async () => {
      throw new Error('tick unavailable')
    }
    fx.store.finishRepoTick = async () => {
      if (sleeps === 0) throw new Error('report unavailable')
      throw new Error('predecessor must never finish a peer tick')
    }
    fx.store.appendRepo = async (...args) => {
      if (args[1].type === 'dispatcher.tick-failed') {
        if (sleeps === 0) throw new Error('report unavailable')
        deferredReports++
      }
      return append(...args)
    }
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        plain: true,
        wire: fx.wire,
        intervalMs: 0,
        signal: stop.signal,
        sleep: async (ms) => {
          expect(ms).toBe(1000)
          expect(++sleeps).toBe(1)
          clock.advance(3_600_000)
          expect(await fx.store.claimRepoLease(fx.origin, 'peer', 3_600_000)).toBe(true)
          await fx.store.beginRepoTick(fx.origin, 'peer')
          peerTick = (await fx.store.getRepo(fx.origin))!.tick
          if (shutdown) stop.abort()
        },
      })
      const repo = (await fx.store.getRepo(fx.origin))!
      expect(repo.lease?.holder).toBe('peer')
      expect(repo.tick).toEqual(peerTick)
      expect(deferredReports).toBe(shutdown ? 0 : 1)
    } finally {
      fx.store.finishRepoTick = finish
      stop.abort()
      await fx.cleanup()
    }
  })

test('once retains the original tick error when failure publication is refused', async () => {
  const fx = await makeFixture([], happyHandlers())
  const original = new Error('original tick failure')
  const finish = fx.store.finishRepoTick.bind(fx.store)
  fx.tickets.listReady = async () => {
    throw original
  }
  fx.store.finishRepoTick = async (...args) => {
    if (args[2].outcome === 'failed') throw new Error('failure publication refused')
    return finish(...args)
  }
  try {
    await expect(
      abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        once: true,
        plain: true,
        wire: fx.wire,
      }),
    ).rejects.toBe(original)
    // An unreported failure stays an abnormal stop.
    const stopped = (await fx.store.getRepoEvents(fx.origin)).filter(
      (event) => event.type === 'dispatcher.run-stopped',
    )
    expect(stopped.map((event) => event.payload.outcome)).toEqual(['abnormal'])
  } finally {
    await fx.cleanup()
  }
})

describe('transient ticket and store failures (#1357)', () => {
  const once = (fx: Fixture, wire: () => DispatchWiring = fx.wire) =>
    abDispatch({
      targetRepo: fx.checkout,
      env: {},
      exec: spawnExec,
      stdout: () => {},
      stderr: () => {},
      once: true,
      plain: true,
      wire,
    })
  const stops = (events: RepositoryEvent[]) =>
    events.flatMap((event) => (event.type === 'dispatcher.run-stopped' ? [event.payload] : []))

  test('a once tick failure records tick-failed and stops normally with the evidence', async () => {
    const fx = await makeFixture([], happyHandlers())
    const original = new RemoteUnavailableError('hosted store is unavailable', { status: 503 })
    fx.tickets.listReady = async () => {
      throw original
    }
    try {
      await expect(once(fx)).rejects.toBe(original)
      const events = await fx.store.getRepoEvents(fx.origin)
      const run = events.find((event) => event.type === 'dispatcher.run-started')!.payload.run
      expect(events.filter((event) => event.type === 'dispatcher.tick-failed')).toHaveLength(1)
      expect(stops(events)).toEqual([
        { run, outcome: 'normal', exitCode: 1, error: 'hosted store is unavailable' },
      ])
    } finally {
      await fx.cleanup()
    }
  })

  test('exhausted policy preparation fails each tick and persists across one-tick runs', async () => {
    const clock = manualClock()
    const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
    let healthy = false
    const requests: string[] = []
    const hosted = new HostedTicketSource({
      url: 'https://tickets.example',
      token: 't0k',
      teamKey: 'ENG',
      fetchFn: async (input) => {
        requests.push(new URL(String(input)).pathname)
        return healthy
          ? Response.json({ ok: true })
          : Response.json(
              { error: 'hosted store is unavailable', kind: 'internal' },
              { status: 503 },
            )
      },
      retry: {
        sleep: async () => {},
        timeout: () => ({ signal: new AbortController().signal, cancel: () => {} }),
      },
    })
    const policy = hostedTicketPolicy(
      ticketsSchema.parse({ source: 'hosted', teamKey: 'ENG', readyState: 'Ready' }),
    )
    let listings = 0
    const listReady = fx.tickets.listReady.bind(fx.tickets)
    fx.tickets.listReady = async (...args) => {
      listings++
      return listReady(...args)
    }
    const wire = () => ({ ...fx.wire(), prepareTickets: () => hosted.prepareForDispatch(policy) })
    const pending = async () => {
      const attention = new RepositoryAttention()
      for (const event of await fx.store.getRepoEvents(fx.origin)) attention.fold(event)
      return attention
        .pending(clock())
        .filter((entry) => entry.observation.type === 'dispatcher.tick-failure-persistent')
    }
    try {
      for (let run = 0; run < 6; run++) {
        if (run > 0) clock.advance(60_000)
        requests.length = 0
        await expect(once(fx, wire)).rejects.toBeInstanceOf(RemoteUnavailableError)
        expect(requests).toEqual(['/tickets/policy', '/tickets/policy', '/tickets/policy'])
        expect(await pending()).toHaveLength(run === 5 ? 1 : 0)
      }
      const events = await fx.store.getRepoEvents(fx.origin)
      expect(events.filter((event) => event.type === 'dispatcher.run-started')).toHaveLength(6)
      expect(events.filter((event) => event.type === 'dispatcher.tick-failed')).toHaveLength(6)
      expect(stops(events).map(({ outcome, exitCode }) => ({ outcome, exitCode }))).toEqual(
        Array(6).fill({ outcome: 'normal', exitCode: 1 }),
      )
      expect(listings).toBe(0)
      expect(await fx.store.listBuilds()).toEqual([])

      healthy = true
      clock.advance(60_000)
      await once(fx, wire)
      expect(await pending()).toEqual([])
    } finally {
      await fx.cleanup()
    }
  })

  test('a fatal ticket preparation stops abnormally without a tick failure', async () => {
    const fx = await makeFixture([], happyHandlers())
    const original = new AuthError('expired')
    try {
      await expect(
        once(fx, () => ({
          ...fx.wire(),
          prepareTickets: async () => {
            throw original
          },
        })),
      ).rejects.toBe(original)
      const events = await fx.store.getRepoEvents(fx.origin)
      expect(events.some((event) => event.type === 'dispatcher.tick-failed')).toBe(false)
      expect(stops(events)).toMatchObject([{ outcome: 'abnormal', exitCode: 1, error: 'expired' }])
    } finally {
      await fx.cleanup()
    }
  })

  test('watch mode retries a transient preparation on the next tick, then never again', async () => {
    const fx = await makeFixture([], happyHandlers())
    const stop = new AbortController()
    let preparations = 0
    let sleeps = 0
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        signal: stop.signal,
        intervalMs: 1,
        sleep: async () => {
          if (++sleeps === 3) stop.abort()
        },
        wire: () => ({
          ...fx.wire(),
          prepareTickets: async () => {
            if (++preparations === 1)
              throw new RemoteUnavailableError('hosted store is unavailable', { status: 503 })
          },
        }),
      })
      const types = (await fx.store.getRepoEvents(fx.origin)).map((event) => event.type)
      expect(types.filter((type) => type === 'dispatcher.tick-failed')).toHaveLength(1)
      expect(types.indexOf('dispatcher.tick-completed')).toBeGreaterThan(
        types.indexOf('dispatcher.tick-failed'),
      )
      expect(preparations).toBe(2)
    } finally {
      stop.abort()
      await fx.cleanup()
    }
  }, 30_000)
})

test('dispatcher runtime persistence failure prevents claims and ticks', async () => {
  const fx = await makeFixture(readyTicket('T-runtime'), happyHandlers())
  const append = fx.store.appendRepo.bind(fx.store)
  fx.store.appendRepo = async (...args) => {
    if (args[1].type === 'dispatcher.runtime-recorded')
      throw new Error('runtime metadata unavailable')
    return append(...args)
  }
  try {
    await expect(
      abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        once: true,
        plain: true,
        wire: fx.wire,
      }),
    ).rejects.toThrow('runtime metadata unavailable')
    const events = await fx.store.getRepoEvents(fx.origin)
    const starts = events.filter((e) => e.type === 'dispatcher.run-started')
    expect(starts).toHaveLength(1)
    const stops = events.filter((e) => e.type === 'dispatcher.run-stopped')
    expect(stops).toHaveLength(1)
    expect(stops[0]?.payload).toEqual({
      run: starts[0]!.payload.run,
      outcome: 'abnormal',
      exitCode: 1,
      error: 'runtime metadata unavailable',
    })
    expect(events.filter((e) => e.type === 'dispatcher.runtime-recorded')).toHaveLength(0)
    expect(events.filter((e) => e.type === 'dispatcher.tick-started')).toHaveLength(0)
    expect(await fx.store.listBuilds()).toHaveLength(0)
  } finally {
    await fx.cleanup()
  }
})

for (const scenario of [
  'natural',
  'remote',
  'relaunch',
  'failed-relaunch',
  'stopped-relaunch',
  'foreign-relaunch',
  'deadline',
  'committed-error',
  'read-error',
  'uncommitted-read-error',
  'authorization-error',
  'rejected',
  'expired-lease',
  'peer-lease',
] as const)
  test(`handoff acceptance preserves execution fencing (${scenario})`, async () => {
    const deadline = scenario === 'deadline' || scenario === 'stopped-relaunch'
    const harvested = deferred()
    const agents = new ScriptedAgentRunner({
      script: async ({ opts }) => {
        expect(opts.signal?.aborted).toBe(false)
        harvested.resolve()
        await new Promise<void>((resolve) =>
          opts.signal!.addEventListener('abort', () => resolve(), { once: true }),
        )
        return defaultTurnResult('interrupted')
      },
    })
    const clock = manualClock()
    const fx = await makeFixture(
      [],
      happyHandlers(),
      DISPATCH_CONFIG_TOML.replace('stallRounds = 3', 'stallRounds = 3\nupgradeDrainSeconds = 1'),
      clock,
    )
    const completion = deferred(),
      ready = deferred(),
      request = deferred(),
      yielded = deferred()
    const abort = new AbortController()
    const slug = 'draining-build'
    let starts = 0,
      stops = 0
    const tickCalls: string[] = [],
      claimCalls: string[] = []
    const begin = fx.store.beginRepoTick.bind(fx.store),
      claim = fx.store.claimRepoLease.bind(fx.store)
    fx.store.beginRepoTick = (repo, holder) => {
      tickCalls.push(holder)
      return begin(repo, holder)
    }
    fx.store.claimRepoLease = (repo, holder, ttl) => {
      claimCalls.push(holder)
      return claim(repo, holder, ttl)
    }
    // Acceptance reads the repository record once: an own lease that expired
    // while the host stalled, or a record naming another run.
    let leaseOverride: 'expired' | 'peer' | undefined
    const getRepo = fx.store.getRepo.bind(fx.store)
    fx.store.getRepo = async (repo) => {
      const record = await getRepo(repo)
      const override = leaseOverride
      if (override === undefined || !record?.lease) return record
      leaseOverride = undefined
      return {
        ...record,
        lease:
          override === 'peer'
            ? { ...record.lease, holder: 'peer' }
            : { ...record.lease, expiresAt: new Date(clock().getTime() - 1).toISOString() },
      }
    }

    let rejectRead = false
    let readFailures = 0
    let lostAcceptances = 0
    let authorizationFailures = 0
    const getReducerValue = fx.store.getReducerValue.bind(fx.store)
    fx.store.getReducerValue = async (...args) => {
      if (rejectRead && args[1].reducer === 'dispatchUpgrade') {
        rejectRead = false
        readFailures++
        throw new Error('acceptance read unavailable')
      }
      return getReducerValue(...args)
    }
    const appendBuild = fx.store.append.bind(fx.store)
    fx.store.append = async (...args) => {
      if (
        scenario === 'authorization-error' &&
        args[1].type === 'execution.drain-authorized' &&
        authorizationFailures++ === 0
      )
        throw new Error('authorization unavailable')
      return appendBuild(...args)
    }
    const appendRepo = fx.store.appendRepo.bind(fx.store)
    let refusedReports = 0
    fx.store.appendRepo = async (...args) => {
      if (
        scenario === 'read-error' &&
        args[1].type === 'dispatcher.tick-failed' &&
        refusedReports++ < 2
      )
        throw new Error('handoff reporting unavailable')
      if (args[1].type === 'dispatcher.handoff-started') {
        if (scenario === 'rejected') {
          await seedOpenHarvest(
            fx,
            'h_rejected_yield',
            'obs-rejected-yield',
            'resume after rejection',
          )
          throw new Error('acceptance rejected')
        }
        if (scenario === 'committed-error' || scenario === 'read-error') {
          await appendRepo(...args)
          rejectRead = scenario === 'read-error'
          throw new Error('acceptance response lost')
        }
        // The first attempt never commits and its decision is unreadable;
        // a later tick must retry acceptance rather than wedge or cut over.
        if (scenario === 'uncommitted-read-error' && lostAcceptances++ === 0) {
          rejectRead = true
          throw new Error('acceptance unavailable')
        }
      }
      return appendRepo(...args)
    }
    const root = (await import('../distribution')).distributionRoot()
    const handoff = {
      correlation: 'test-handoff',
      run: 'predecessor',
      lineage: 'test-launcher',
      from: runtimeIdentity(),
      to: { ...runtimeIdentity(), version: '2.0.0' },
      root: '/cached/target',
      cacheId: 'target',
      target: { mode: 'installed' as const, key: 'target', source: '/installation' },
    }
    const release = fx.store.releaseRepoLease.bind(fx.store)
    fx.store.releaseRepoLease = async (repo, holder) => {
      await release(repo, holder)
      if (holder === 'predecessor') yielded.resolve()
    }
    const execution: BuildExecution = {
      async start(input) {
        starts++
        return {
          supervision: scenario === 'remote' ? 'environment' : 'local-parent',
          identity: { provider: 'fake', workspaceRef: input.workspaceRef },
          completion: completion.promise.then(() => ({
            exitCode: scenario === 'failed-relaunch' ? 1 : 0,
          })),
          stop: async () => {
            stops++
            completion.resolve()
            return { outcome: 'confirmed' }
          },
          detach: async () => {},
        }
      },
    }
    await fx.store.createBuild({ slug, repo: fx.origin, branch: `ab/${slug}` })
    await fx.store.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        ticket: { source: 'fake', id: 'T-drain', title: 'draining' },
        repo: fx.origin,
        baseBranch: 'main',
      },
    })
    await fx.store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.provisioned',
      payload: {
        provider: 'git-worktree',
        ...(scenario === 'remote' ? { remote: true } : {}),
        ref: 'ws-drain',
        path: '/draining/workspace',
        branch: `ab/${slug}`,
        base: { source: 'remote', sha: 'a'.repeat(40) },
      },
    })
    await fx.store.appendWithArtifacts(
      slug,
      [{ kind: 'spec', content: '# Spec' }],
      (deposited) => ({
        actor: DISPATCHER,
        type: 'spec.imported',
        payload: {
          artifact: { kind: 'spec', rev: deposited[0]!.revision },
          ticket: { source: 'fake', id: 'T-drain', title: 'draining' },
        },
      }),
    )
    await fx.store.append(slug, { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
    let sleeps = 0
    const running = abDispatch({
      targetRepo: fx.checkout,
      env: {
        AB_DISPATCH_LAUNCH_CONTEXT: JSON.stringify({
          version: 1,
          overlapVersion: 1,
          runtimeRoot: root,
          checkout: fx.checkout,
          originalInstall: root,
          run: 'predecessor',
          lineage: 'test-launcher',
        }),
      },
      exec: spawnExec,
      stdout: () => {},
      stderr: () => {},
      plain: true,
      signal: abort.signal,
      sleep: async () => {
        if (sleeps++ === 0) {
          ready.resolve()
          await request.promise
        } else if (scenario === 'rejected') {
          await harvested.promise
          abort.abort()
        }
      },
      wire: () => ({
        ...fx.wire(),
        buildExecution: execution,
        runtimes: {
          scripted: { runner: agents, servesModels: [] },
          claude: { runner: agents, servesModels: [] },
        },
      }),
    })
    try {
      await ready.promise
      expect(starts).toBe(1)
      const lease = (await fx.store.getBuild(slug))!.lease!
      if (scenario === 'remote') {
        const attach = await fx.store.append(slug, {
          actor: KERNEL,
          type: 'runner.attached',
          payload: { instance: lease.holder, host: 'guest' },
        })
        await fx.store.append(slug, {
          actor: KERNEL,
          type: 'runner.runtime-recorded',
          payload: {
            instance: lease.holder,
            attachedSeq: attach.seq,
            runtime: {
              ...runtimeIdentity(),
              source: { kind: 'package', location: '/opt/autobuild' },
            },
          },
        })
      }
      await fx.store.appendRepo(fx.origin, {
        actor: DISPATCHER,
        type: 'dispatcher.upgrade-detected',
        payload: {
          correlation: handoff.correlation,
          run: handoff.run,
          lineage: handoff.lineage,
          from: handoff.from,
          target: handoff.target,
        },
      })
      await fx.store.appendRepo(fx.origin, {
        actor: DISPATCHER,
        type: 'dispatcher.target-prepared',
        payload: handoff,
      })
      await fx.store.appendRepo(fx.origin, {
        actor: DISPATCHER,
        type: 'dispatcher.yield-requested',
        payload: {
          ...handoff,
          successor: 'successor',
          mode: 'drain',
          evidence: 'test shared store',
        },
      })
      const claimsBeforeRequest = claimCalls.filter((holder) => holder === 'predecessor').length
      if (scenario === 'expired-lease') leaseOverride = 'expired'
      if (scenario === 'peer-lease') leaseOverride = 'peer'
      request.resolve()
      if (scenario === 'peer-lease') {
        await running
        const events = await fx.store.getRepoEvents(fx.origin)
        expect(events.some((event) => event.type === 'dispatcher.handoff-started')).toBe(false)
        expect(
          events
            .filter((event) => event.type === 'dispatcher.run-stopped')
            .map((event) => (event.payload as { reason?: string }).reason),
        ).toEqual(['superseded'])
        expect(claimCalls.filter((holder) => holder === 'predecessor')).toHaveLength(
          claimsBeforeRequest,
        )
        return
      }
      if (scenario === 'rejected') {
        await running
        const events = await fx.store.getRepoEvents(fx.origin)
        expect(events.some((event) => event.type === 'dispatcher.upgrade-failed')).toBe(true)
        expect(events.some((event) => event.type === 'dispatcher.handoff-started')).toBe(false)
        expect(events.some((event) => event.type === 'harvest.session.suspended')).toBe(true)
        return
      }
      await yielded.promise
      // The stalled holder reclaimed its own lease before accepting.
      if (scenario === 'expired-lease')
        expect(claimCalls.filter((holder) => holder === 'predecessor')).toHaveLength(
          claimsBeforeRequest + 1,
        )
      if (scenario === 'read-error' || scenario === 'uncommitted-read-error')
        expect(readFailures).toBe(1)
      if (scenario === 'read-error') expect(refusedReports).toBe(2)
      if (scenario === 'uncommitted-read-error') expect(lostAcceptances).toBe(2)
      if (scenario === 'authorization-error') expect(authorizationFailures).toBe(2)
      const authorization = (await fx.store.getEvents(slug)).findLast(
        (event) => event.type === 'execution.drain-authorized',
      )
      const targetHandoff = (await fx.store.getRepoEvents(fx.origin)).findLast(
        (event) => event.type === 'dispatcher.handoff-started',
      )
      expect(authorization?.payload.targetRuntime).toEqual(targetHandoff?.payload.to)
      expect(authorization?.payload.instance).toBe(lease.holder)
      if (scenario === 'remote') {
        await running // The guest completion promise is deliberately still pending.
        expect(targetHandoff?.payload.builds).toEqual([])
        expect(targetHandoff?.payload.remoteBuilds).toMatchObject([
          { slug, instance: lease.holder, runtime: { source: { location: '/opt/autobuild' } } },
        ])
        expect(authorization?.payload.runtime.source.location).toBe('/opt/autobuild')
        expect((await fx.store.getBuild(slug))!.lease).toEqual(lease)
        expect(await fx.store.heartbeat(slug, lease.holder)).toBe(true)
        expect((await fx.store.getEvents(slug)).some((e) => e.type === 'execution.ended')).toBe(
          false,
        )
        expect(
          (await fx.store.getRepoEvents(fx.origin)).some(
            (e) => e.type === 'dispatcher.handoff-completed',
          ),
        ).toBe(true)
        expect(stops).toBe(0)
        return
      }
      if (scenario.includes('relaunch')) {
        await fx.store.append(slug, {
          actor: KERNEL,
          type: 'execution.relaunch-requested',
          payload: {
            instance: scenario === 'foreign-relaunch' ? 'older-execution' : lease.holder,
            correlation: handoff.correlation,
            from: handoff.from,
            to: handoff.to,
          },
        })
      }
      const oldTicks = tickCalls.filter((holder) => holder === 'predecessor').length
      const oldClaims = claimCalls.filter((holder) => holder === 'predecessor').length
      expect((await fx.store.getBuild(slug))!.lease?.holder).toBe(lease.holder)
      expect(stops).toBe(0)
      // A successor performs a real tick while the old execution is still held.
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        once: true,
        plain: true,
        wire: () => ({ ...fx.wire(), buildExecution: execution }),
      })
      expect(starts).toBe(1)
      if (deadline) clock.advance(1_001)
      else completion.resolve()
      await running
      expect(stops).toBe(deadline ? 1 : 0)
      expect(tickCalls.filter((holder) => holder === 'predecessor')).toHaveLength(oldTicks)
      expect(claimCalls.filter((holder) => holder === 'predecessor')).toHaveLength(oldClaims)
      expect(tickCalls.some((holder) => holder !== 'predecessor')).toBe(true)
      const events = await fx.store.getRepoEvents(fx.origin)
      const accepted = events.find((event) => event.type === 'dispatcher.handoff-started')!
      expect(events.filter((event) => event.type === 'dispatcher.handoff-started')).toHaveLength(1)
      if (scenario === 'read-error')
        expect(events.some((event) => event.type === 'dispatcher.tick-failed')).toBe(false)
      else if (scenario.endsWith('read-error') || scenario === 'authorization-error')
        expect(events.some((event) => event.type === 'dispatcher.tick-failed')).toBe(true)
      expect(
        events.filter(
          (event) =>
            event.type === 'dispatcher.tick-started' &&
            event.payload.run === 'predecessor' &&
            event.seq > accepted.seq,
        ),
      ).toHaveLength(0)
      expect(
        events.some(
          (event) =>
            event.type === 'dispatcher.tick-started' &&
            event.payload.run !== 'predecessor' &&
            event.seq > accepted.seq,
        ),
      ).toBe(true)
      expect(events.some((event) => event.type === 'dispatcher.handoff-completed')).toBe(true)
      if (scenario.includes('relaunch')) {
        const buildEvents = await fx.store.getEvents(slug)
        const ended = buildEvents.filter((event) => event.type === 'execution.ended')
        expect(ended).toHaveLength(1)
        expect(ended[0]).toMatchObject({
          payload: {
            instance: lease.holder,
            outcome: deadline ? 'stopped' : scenario === 'relaunch' ? 'relaunch' : 'completed',
            exitCode: scenario === 'failed-relaunch' ? 1 : 0,
          },
        })
        const settlements = events.filter(
          (event) =>
            event.type === 'dispatcher.runner-settled' &&
            event.payload.slug === slug &&
            event.payload.run === 'predecessor',
        )
        if (deadline) expect(settlements).toHaveLength(0)
        else {
          expect(settlements).toHaveLength(1)
          expect(settlements[0]).toMatchObject({
            payload: {
              outcome:
                scenario === 'relaunch'
                  ? 'relaunch'
                  : scenario === 'failed-relaunch'
                    ? 'failed'
                    : 'parked',
            },
          })
        }
        expect((await fx.store.getBuild(slug))?.lease).toBeUndefined()
        expect(events.find((event) => event.type === 'dispatcher.drain-settled')).toMatchObject({
          payload: { instance: lease.holder, outcome: 'drained' },
        })
        if (scenario === 'relaunch') {
          expect(executionNoProgressReducer.reduce(buildEvents).count).toBe(0)
          const completed = events.find((event) => event.type === 'dispatcher.handoff-completed')!
          expect(completed.payload).toMatchObject({ drained: 1, suspended: 0 })
          // The manual clock never reaches the deadline: retirement depends
          // on confirmed relaunch teardown, not the deadline suspension path.
          expect(Date.parse(completed.payload.endedAt!)).toBeLessThan(
            Date.parse(accepted.payload.deadline!),
          )
          expect(
            buildEvents.some(
              (event) =>
                event.type === 'infrastructure.failed' || event.type === 'runner.setup-failed',
            ),
          ).toBe(false)
        }
      }

      expect(
        events.some(
          (event) =>
            event.type === 'dispatcher.upgrade-failed' &&
            event.payload.correlation === handoff.correlation,
        ),
      ).toBe(false)
    } finally {
      abort.abort()
      request.resolve()
      completion.resolve()
      await running
      await fx.cleanup()
    }
  }, 15_000)

for (const automatic of [true, false])
  test(`a yield request between ticks is observed without another tick (automatic=${automatic})`, async () => {
    const fx = await makeFixture(
      [],
      happyHandlers(),
      automatic ? undefined : `${DISPATCH_CONFIG_TOML}\n[upgrade]\nautomatic = false\n`,
    )
    const abort = new AbortController()
    const between = deferred(),
      resume = deferred()
    const handoff = {
      correlation: 'observed-handoff',
      run: 'predecessor',
      lineage: 'test-launcher',
      from: runtimeIdentity(),
      to: { ...runtimeIdentity(), version: '2.0.0' },
      root: '/cached/target',
      cacheId: 'target',
      target: { mode: 'installed' as const, key: 'target', source: '/installation' },
    }
    const repoEvents = () => fx.store.getRepoEvents(fx.origin)
    const until = async (done: () => Promise<boolean>) => {
      const deadline = Date.now() + 5_000
      while (Date.now() < deadline && !(await done()))
        await new Promise<void>((resolve) => setTimeout(resolve, 20))
    }
    let sleeps = 0
    const tickCalls: string[] = [],
      claimCalls: string[] = []
    const begin = fx.store.beginRepoTick.bind(fx.store),
      claim = fx.store.claimRepoLease.bind(fx.store)
    fx.store.beginRepoTick = (repo, holder) => {
      tickCalls.push(holder)
      return begin(repo, holder)
    }
    fx.store.claimRepoLease = (repo, holder, ttl) => {
      claimCalls.push(holder)
      return claim(repo, holder, ttl)
    }
    let upgradeReads = 0
    const getReducerValue = fx.store.getReducerValue.bind(fx.store)
    fx.store.getReducerValue = async (...args) => {
      if (args[1].reducer === 'dispatchUpgrade') upgradeReads++
      return getReducerValue(...args)
    }
    const root = (await import('../distribution')).distributionRoot()
    const running = abDispatch({
      targetRepo: fx.checkout,
      env: {
        AB_DISPATCH_LAUNCH_CONTEXT: JSON.stringify({
          version: 1,
          overlapVersion: 1,
          runtimeRoot: root,
          checkout: fx.checkout,
          originalInstall: root,
          run: 'predecessor',
          lineage: 'test-launcher',
        }),
      },
      exec: spawnExec,
      stdout: () => {},
      stderr: () => {},
      plain: true,
      signal: abort.signal,
      sleep: async () => {
        if (sleeps++ === 0) {
          // The fixture forge cannot resolve a target, so the enabled
          // controller's first check fails; prepare after it, as a cutover would.
          if (automatic)
            await until(async () =>
              (await repoEvents()).some((event) => event.type === 'dispatcher.upgrade-failed'),
            )
          await fx.store.appendRepo(fx.origin, {
            actor: DISPATCHER,
            type: 'dispatcher.target-prepared',
            payload: handoff,
          })
          return
        }
        // The ordinary interval never elapses: only the observation can accept.
        between.resolve()
        await resume.promise
      },
      wire: fx.wire,
    })
    try {
      await between.promise
      const ticks = tickCalls.length,
        claims = claimCalls.length,
        readsBefore = upgradeReads
      await fx.store.appendRepo(fx.origin, {
        actor: DISPATCHER,
        type: 'dispatcher.yield-requested',
        payload: { ...handoff, successor: 'successor', mode: 'drain', evidence: 'test' },
      })
      const accepted = async () =>
        (await repoEvents()).some((event) => event.type === 'dispatcher.handoff-started')
      // Declined: the observation's read plus the acceptance attempt's own.
      await until(async () => (automatic ? accepted() : upgradeReads >= readsBefore + 2))
      expect(await accepted()).toBe(automatic)
      expect(upgradeReads).toBeGreaterThanOrEqual(readsBefore + 2)
      expect({ sleeps, ticks: tickCalls.length, claims: claimCalls.length }).toEqual({
        sleeps: 2,
        ticks,
        claims,
      })
    } finally {
      if (!automatic) abort.abort()
      resume.resolve()
      await running
      await fx.cleanup()
    }
    const events = await fx.store.getRepoEvents(fx.origin)
    expect(events.some((event) => event.type === 'dispatcher.handoff-completed')).toBe(automatic)
  }, 15_000)

for (const peer of [false, true]) {
  test(`once teardown releases only its own lease (peer=${peer})`, async () => {
    const fx = await makeFixture([], happyHandlers())
    try {
      await fx.store.ensureRepo(fx.origin)
      if (peer) await fx.store.claimRepoLease(fx.origin, 'peer', 60000)
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        once: true,
        plain: true,
        wire: fx.wire,
      })
      expect((await fx.store.getRepo(fx.origin))?.lease?.holder).toBe(peer ? 'peer' : undefined)
      const events = await fx.store.getRepoEvents(fx.origin)
      expect(
        events.filter((event) => event.type === 'dispatcher.run-stopped').at(-1)?.payload.outcome,
      ).toBe('normal')
    } finally {
      await fx.cleanup()
    }
  })
}

describe('account credentials precede local repository authority', () => {
  for (const once of [true, false]) {
    test(`missing selected accounts refuse ${once ? 'once' : 'watch'} before any lease or launch`, async () => {
      const toml =
        DISPATCH_CONFIG_TOML.replace(
          '[roles.default]',
          '[roles.default]\naccount = "primary"\nalternates = [{ account = "backup" }]',
        ) +
        `
[workspace]
provider = "vercel-sandbox"
[workspace.config]
timeoutSeconds = 2700
[workspace.config.runtimeProvisioning.claude]
install = "true"
preflight = "true"
[workspace.config.runtimeProvisioning.codex]
install = "true"
preflight = "true"
[accounts.primary]
kind = "claude-subscription"
credentialEnv = "PRIMARY_TOKEN"
[accounts.backup]
kind = "claude-subscription"
credentialEnv = "BACKUP_TOKEN"
[accounts.unused]
kind = "chatgpt-subscription"
credentialEnv = "UNUSED_TOKEN"
`
      const f = await makeFixture([], happyHandlers(), toml)
      try {
        let claims = 0
        f.store.claimRepoLease = async () => {
          claims++
          return true
        }
        let launches = 0
        const wiring = f.wire()
        wiring.buildExecution.start = async () => {
          launches++
          throw new Error('unexpected launch')
        }
        const failure = await abDispatch({
          targetRepo: f.checkout,
          env: {},
          exec: spawnExec,
          stdout: () => {},
          stderr: () => {},
          once,
          wire: () => wiring,
        }).catch((error) => error)
        expect(failure).toBeInstanceOf(Error)
        expect(failure.message).toContain('PRIMARY_TOKEN')
        expect(failure.message).toContain('BACKUP_TOKEN')
        expect(failure.message).toContain('claude setup-token')
        expect(failure.message).not.toContain('UNUSED_TOKEN')
        expect(claims).toBe(0)
        expect(launches).toBe(0)
        expect(await f.store.listBuilds()).toEqual([])
      } finally {
        await f.cleanup()
      }
    })
  }
})

test('startup inspects peer-owned credentials and yields without renewal or claim', async () => {
  const f = await makeFixture(
    [],
    happyHandlers(),
    DISPATCH_CONFIG_TOML.replace('runtime = "claude"', 'runtime = "codex"\naccount = "personal"') +
      `
[accounts.personal]
kind = "chatgpt-subscription"
credentialEnv = "CHATGPT"
`,
  )
  try {
    const wiring = f.wire()
    wiring.runtimes.codex = {
      ...wiring.runtimes.claude!,
      servesModels: ['gpt-'],
      defaultModel: 'gpt-5',
    }
    let inspected = false
    wiring.inspectAccounts = () => {
      inspected = true
      return { CHATGPT: 'local-refreshing-source' }
    }
    wiring.renewAccounts = async () => {
      throw new Error('must not claim before lease')
    }
    wiring.store.claimRepoLease = async () => false
    await abDispatch({
      targetRepo: f.checkout,
      env: {},
      exec: spawnExec,
      stdout: () => {},
      stderr: () => {},
      once: true,
      wire: () => wiring,
    })
    expect(inspected).toBe(true)
  } finally {
    await f.cleanup()
  }
})

test('worktree Claude host login reaches the lease without a named token', async () => {
  const f = await makeFixture(
    [],
    happyHandlers(),
    DISPATCH_CONFIG_TOML +
      `
[accounts.personal]
kind = "claude-subscription"
credentialEnv = "CLAUDE_TOKEN"
`,
  )
  try {
    const wiring = f.wire()
    let claims = 0
    wiring.store.claimRepoLease = async () => {
      claims++
      return false
    }
    await abDispatch({
      targetRepo: f.checkout,
      env: {},
      exec: spawnExec,
      stdout: () => {},
      stderr: () => {},
      once: true,
      wire: () => wiring,
    })
    expect(claims).toBe(1)
  } finally {
    await f.cleanup()
  }
})

test('viewer routing bypasses injected execution wiring and missing execution configuration', async () => {
  const targetRepo = await mkdtemp(join(tmpdir(), 'ab-viewer-direct-'))
  const lines: string[] = []
  await realAbDispatch({
    targetRepo,
    env: {},
    exec: spawnExec,
    stdout: (line) => lines.push(line),
    stderr: () => {},
    viewer: true,
    once: true,
    plain: true,
    wire: () => {
      throw new Error('viewer entered execution wiring')
    },
  })
  expect(lines.join('\n')).toContain('No dispatcher has run for this project yet.')
  await expect(
    realAbDispatch({
      targetRepo,
      env: {},
      exec: async () => {
        throw new Error('origin fetch')
      },
      stdout: () => {},
      stderr: () => {},
      viewer: true,
      repository: 'https://example/repo',
      once: true,
    }),
  ).rejects.toThrow('local checkout')
})

for (const plain of [true, false])
  test(`hosted default direct dispatch uses viewer (plain=${plain}) before execution wiring`, async () => {
    const { MemoryBuildStore } = await import('../store/memory')
    const targetRepo = await mkdtemp(join(tmpdir(), 'ab-hosted-direct-'))
    const store = new MemoryBuildStore()
    await store.ensureRepo(targetRepo)
    let placementReads = 0
    const service = {
      store,
      placement: async () => {
        placementReads++
        return { status: 'known', placement: { hosted: true, origin: 'https://app.autobuild.run' } }
      },
    }
    const server = Bun.serve({
      port: 0,
      fetch: async (request) => {
        const path = new URL(request.url).pathname
        if (path === '/health') return Response.json({ capabilities: ['dispatch-placement-v1'] })
        if (path.endsWith('/placement')) {
          try {
            return Response.json(await service.placement())
          } catch {
            return new Response('placement unavailable', { status: 503 })
          }
        }
        if (path.endsWith('/change-position')) return Response.json({ position: '0' })
        if (path.endsWith('/reducer-values')) {
          const { version, cursor, value } = await store.getReducerValue(
            { kind: 'repo', repo: targetRepo },
            await request.json(),
          )
          return Response.json({ version, cursor, value })
        }
        if (/^\/repos\/[^/]+$/.test(path)) return Response.json(await store.getRepo(targetRepo))
        throw new Error(`Unexpected viewer request: ${request.method} ${path}`)
      },
    })
    const lines: string[] = []
    try {
      await realAbDispatch({
        targetRepo,
        env: {},
        exec: spawnExec,
        storeRef: server.url.origin,
        stdout: (line) => lines.push(line),
        stderr: () => {},
        once: true,
        plain,
        wire: () => {
          throw new Error('entered execution wiring')
        },
      })
      expect(placementReads).toBe(1)
      expect(lines.join('\n')).toContain('viewer · dispatched by app.autobuild.run')
    } finally {
      await server.stop(true)
    }
  })

test('malformed local store configuration reports repository resolution, not placement', async () => {
  const targetRepo = await mkdtemp(join(tmpdir(), 'ab-unresolved-direct-'))
  await writeFile(join(targetRepo, 'autobuild.toml'), '[store\nurl = ')
  const error = await realAbDispatch({
    targetRepo,
    env: {},
    exec: spawnExec,
    stdout: () => {},
    stderr: () => {},
    once: true,
    wire: () => {
      throw new Error('entered execution wiring')
    },
  }).catch((error: unknown) => error)
  expect(error).toBeInstanceOf(Error)
  expect((error as Error).message).toContain('Cannot resolve the repository')
  expect((error as Error).message).not.toContain('Cannot read dispatch placement')
})

test('unreadable placement never reaches execution wiring; explicit takeover warns and reaches config', async () => {
  const targetRepo = await mkdtemp(join(tmpdir(), 'ab-unreadable-direct-'))
  const server = Bun.serve({ port: 0, fetch: () => new Response('unavailable', { status: 503 }) })
  const warnings: string[] = []
  const opts = {
    targetRepo,
    env: {},
    exec: spawnExec,
    storeRef: server.url.origin,
    stdout: () => {},
    stderr: (line: string) => warnings.push(line),
    once: true,
    wire: () => {
      throw new Error('entered execution wiring')
    },
  }
  try {
    await expect(realAbDispatch(opts)).rejects.toThrow('Cannot read dispatch placement')
    await expect(realAbDispatch({ ...opts, takeover: true })).rejects.toThrow('autobuild.toml')
    expect(warnings).toHaveLength(1)
    expect(warnings[0]).toContain('displace')
    // Explicit viewer skips failed health discovery and proceeds to Store reads.
    await expect(realAbDispatch({ ...opts, viewer: true })).rejects.not.toThrow(
      'Cannot read dispatch placement',
    )
  } finally {
    await server.stop(true)
  }
})

for (const privateOpts of [
  { kernelRunId: 'already-selected' },
  {
    env: {
      AB_DISPATCH_LAUNCH_CONTEXT: JSON.stringify({
        version: 1,
        run: 'selected',
        lineage: 'lineage',
        originalInstall: '/install',
      }),
    },
  },
])
  test(`private dispatcher preserves selected mode (${Object.keys(privateOpts)[0]})`, async () => {
    const targetRepo = await mkdtemp(join(tmpdir(), 'ab-private-selection-'))
    let requests = 0
    const server = Bun.serve({
      port: 0,
      fetch: () => {
        requests++
        return new Response('unavailable', { status: 503 })
      },
    })
    const warnings: string[] = []
    try {
      await expect(
        realAbDispatch({
          targetRepo,
          env: {},
          exec: spawnExec,
          stdout: () => {},
          stderr: (line) => warnings.push(line),
          storeRef: server.url.origin,
          once: true,
          takeover: true,
          ...privateOpts,
        }),
      ).rejects.toThrow('autobuild.toml')
      expect(requests).toBe(0)
      expect(warnings).toEqual([])
    } finally {
      await server.stop(true)
    }
  })

test('explicit takeover enters execution wiring once while placement is unavailable', async () => {
  const fx = await makeFixture([], happyHandlers())
  let requests = 0
  const server = Bun.serve({
    port: 0,
    fetch: () => {
      requests++
      return new Response('unavailable', { status: 503 })
    },
  })
  const warnings: string[] = []
  try {
    await expect(
      realAbDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => warnings.push(line),
        storeRef: server.url.origin,
        once: true,
        takeover: true,
        wire: () => {
          throw new Error('execution wiring reached')
        },
      }),
    ).rejects.toThrow('execution wiring reached')
    expect(requests).toBe(0)
    expect(warnings).toHaveLength(1)
    expect(warnings[0]).toContain('displace')
  } finally {
    await server.stop(true)
    await fx.cleanup()
  }
})

describe('abDispatch configured hooks', () => {
  const HOOKED = `${DISPATCH_CONFIG_TOML}
[hooks.notify]
command = "true"
`
  const handBack = (fx: Fixture, attempt: string) =>
    fx.store.appendRepo(fx.origin, {
      actor: DISPATCHER,
      type: 'ticket.handed-back',
      payload: {
        ticket: { source: 'file', id: `T-${attempt}` },
        attempt,
        cause: 'preparation-failed',
        state: 'Backlog',
        role: 'triage',
      },
    })

  test('watch mode delivers records, follows a reload and stops with the dispatcher', async () => {
    const fx = await makeFixture([], happyHandlers(), HOOKED)
    const stop = new AbortController()
    const delivered: { hook: string; id: string }[] = []
    const progress = (hook: string) => readHookProgress(fx.store, fx.origin, hook)
    let sleeps = 0
    try {
      await abDispatch({
        targetRepo: fx.checkout,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        signal: stop.signal,
        intervalMs: 1,
        invokeHook: async (hook, line) => {
          delivered.push({ hook: hook.name, id: JSON.parse(line).id })
          return { ok: true }
        },
        sleep: async () => {
          sleeps += 1
          if (sleeps === 1) {
            await waitFor(async () => (await progress('notify')) !== undefined)
            await handBack(fx, 'h1')
            await waitFor(() => delivered.length === 1)
            await writeFile(
              join(fx.checkout, 'autobuild.toml'),
              `${HOOKED}\n[hooks.second]\ncommand = "true"\n`,
            )
          } else if (sleeps === 2) {
            await waitFor(async () => (await progress('second')) !== undefined)
            await handBack(fx, 'h2')
            await waitFor(() => delivered.length === 3)
            stop.abort()
          }
        },
        wire: fx.wire,
      })
      const handedBack = (await fx.store.getRepoEvents(fx.origin))
        .filter((event) => event.type === 'ticket.handed-back')
        .map((event) => `repo:${event.seq}`)
      expect(delivered[0]).toEqual({ hook: 'notify', id: handedBack[0]! })
      expect(delivered.slice(1).sort((a, b) => a.hook.localeCompare(b.hook))).toEqual([
        { hook: 'notify', id: handedBack[1]! },
        { hook: 'second', id: handedBack[1]! },
      ])
      await handBack(fx, 'h3')
      await new Promise((resolve) => setTimeout(resolve, 1_500))
      expect(delivered).toHaveLength(3)
      expect((await progress('notify'))?.delivered).toBe(2)
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  const URL_HOOKED = `${DISPATCH_CONFIG_TOML}
[hooks.relay]
url = "https://hooks.example/autobuild"
secretEnv = "HOOK_SECRET"
`

  test('--once on a hosted dispatcher baselines a new url hook, then a later pass drains what landed with its record', async () => {
    const fx = await makeFixture([], happyHandlers(), URL_HOOKED)
    const delivered: { hook: string; id: string; record: string | undefined }[] = []
    const once = () =>
      abDispatch({
        targetRepo: fx.checkout,
        env: { HOOK_SECRET: 's' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        localCommands: false,
        invokeHook: async (hook, line, _signal, record) => {
          delivered.push({ hook: hook.name, id: JSON.parse(line).id, record: record?.id })
          return { ok: true }
        },
        wire: fx.wire,
      })
    try {
      await fx.store.ensureRepo(fx.origin)
      await handBack(fx, 'before')
      await once()
      expect(delivered).toEqual([])
      expect(await readHookProgress(fx.store, fx.origin, 'relay')).toBeDefined()
      await handBack(fx, 'after')
      await once()
      const after = (await fx.store.getRepoEvents(fx.origin)).find(
        (event) => event.type === 'ticket.handed-back' && event.payload.attempt === 'after',
      )!
      expect(delivered).toEqual([
        { hook: 'relay', id: `repo:${after.seq}`, record: `repo:${after.seq}` },
      ])
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('a dispatcher that cannot run local commands rejects a command hook, and a url hook without its secret, by name', async () => {
    const fx = await makeFixture([], happyHandlers(), HOOKED)
    const dispatch = (env: Record<string, string | undefined>) =>
      abDispatch({
        targetRepo: fx.checkout,
        env,
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        once: true,
        localCommands: false,
        wire: fx.wire,
      })
    try {
      await expect(dispatch({})).rejects.toThrow('[hooks.notify] is a command hook')
      await writeFile(join(fx.checkout, 'autobuild.toml'), URL_HOOKED)
      for (const env of [{}, { HOOK_SECRET: '' }, { HOOK_SECRET: ' ' }])
        await expect(dispatch(env)).rejects.toThrow(
          '[hooks.relay].secretEnv names HOOK_SECRET, which is unset or empty in the dispatcher environment',
        )
    } finally {
      await fx.cleanup()
    }
  }, 30_000)

  test('the invocation deadline stops an in-flight hook delivery for redelivery', async () => {
    const fx = await makeFixture([], happyHandlers(), URL_HOOKED)
    const pending = new Map<number, () => void>()
    let next = 0
    const timers = {
      setTimeout: (handler: () => void) => {
        next += 1
        pending.set(next, handler)
        return next
      },
      clearTimeout: (handle: unknown) => void pending.delete(handle as number),
    }
    const attempts: string[] = []
    const once = (hang: boolean) =>
      abDispatch({
        targetRepo: fx.checkout,
        env: { HOOK_SECRET: 's' },
        exec: spawnExec,
        stdout: () => {},
        stderr: (line) => fx.err.push(line),
        once: true,
        localCommands: false,
        deadlineAt: Date.now() + 10 * 60_000,
        timers,
        invokeHook: async (_hook, line, signal) => {
          attempts.push(JSON.parse(line).id)
          if (!hang) return { ok: true }
          // The deadline passes while the receiver hangs.
          queueMicrotask(() => {
            for (const handler of [...pending.values()]) handler()
          })
          return new Promise((resolve) =>
            signal.addEventListener('abort', () => resolve({ ok: false, error: 'stopped' }), {
              once: true,
            }),
          )
        },
        wire: fx.wire,
      })
    try {
      await fx.store.ensureRepo(fx.origin)
      await once(false)
      await handBack(fx, 'slow')
      await once(true)
      expect(attempts).toHaveLength(1)
      const progress = await readHookProgress(fx.store, fx.origin, 'relay')
      expect(progress?.delivered).toBe(0)
      expect(progress?.failing).toBeUndefined()
      expect(pending.size).toBe(0)
      await once(false)
      expect(attempts).toHaveLength(2)
      expect(attempts[1]).toBe(attempts[0])
      expect((await readHookProgress(fx.store, fx.origin, 'relay'))?.delivered).toBe(1)
    } finally {
      await fx.cleanup()
    }
  }, 30_000)
})

describe('forge rate-limit readings survive ticks, failures and restarts', () => {
  type Observation = { resource: string; remaining: number }
  /** Every request observer registered during this process sees the batch,
   * as if the process's requests had carried those headers. */
  function observeScripted(forge: FakeForge, clock: () => Date, batch: Observation[]) {
    const observable = forge as FakeForge & {
      observeRequests?: (observer: (context: object) => void) => () => void
    }
    observable.observeRequests = (observer) => {
      for (const { resource, remaining } of batch)
        observer({
          outcome: 'restPrimary',
          rateLimit: {
            resource,
            limit: 5000,
            remaining,
            resetAt: new Date(clock().getTime() + 3_600_000).toISOString(),
          },
        })
      return () => {}
    }
  }
  const sample = async (fx: Fixture) => {
    const finished = (await fx.store.getRepo(fx.origin))!.tick!.finished!
    const requests =
      finished.outcome === 'completed' ? finished.counters.forgeRequests : finished.forgeRequests
    return { finished, requests }
  }
  const readings = async (fx: Fixture) =>
    ((await sample(fx)).requests?.rateLimits ?? []).map(({ resource, remaining, observedAt }) => ({
      resource,
      remaining,
      observedAt,
    }))
  const dispatchOnce = (fx: Fixture) =>
    abDispatch({
      targetRepo: fx.checkout,
      env: {},
      exec: spawnExec,
      stdout: () => {},
      stderr: () => {},
      once: true,
      plain: true,
      wire: fx.wire,
    })

  for (const variant of ['tick throws', 'fails before the dispatcher tick'] as const) {
    test(`a fresh process whose first tick ${variant} keeps the newest unpublished readings`, async () => {
      const clock = manualClock()
      const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
      try {
        // Process 1: an older reading, then a newer one plus a new resource.
        observeScripted(fx.forge, clock, [{ resource: 'core', remaining: 100 }])
        await dispatchOnce(fx)
        clock.advance(60_000)
        observeScripted(fx.forge, clock, [
          { resource: 'core', remaining: 0 },
          { resource: 'search', remaining: 9 },
        ])
        await dispatchOnce(fx)
        const newest = await readings(fx)
        expect(newest.map(({ resource, remaining }) => [resource, remaining])).toEqual([
          ['core', 0],
          ['search', 9],
        ])
        const expectNewest = async () => expect(await readings(fx)).toEqual(newest)

        // Process 2: no forge request, and the tick fails.
        clock.advance(60_000)
        observeScripted(fx.forge, clock, [])
        let restore = () => {}
        if (variant === 'tick throws') {
          const listReady = fx.tickets.listReady.bind(fx.tickets)
          fx.tickets.listReady = async () => {
            throw new Error('injected ticket scan failure')
          }
          restore = () => {
            fx.tickets.listReady = listReady
          }
        } else {
          const begin = fx.store.beginRepoTick.bind(fx.store)
          const listBuilds = fx.store.listBuilds.bind(fx.store)
          let armed = false
          fx.store.beginRepoTick = async (...args) => {
            armed = true
            return begin(...args)
          }
          fx.store.listBuilds = async (...args) => {
            if (armed) {
              armed = false
              throw new Error('injected refresh failure')
            }
            return listBuilds(...args)
          }
          restore = () => {
            fx.store.beginRepoTick = begin
            fx.store.listBuilds = listBuilds
          }
        }
        await dispatchOnce(fx).catch(() => {})
        restore()
        expect((await sample(fx)).finished.outcome).toBe('failed')
        if (variant === 'fails before the dispatcher tick')
          expect((await sample(fx)).requests?.complete).toBe(false)
        await expectNewest()

        // Process 3: an idle cooldown tick with no requests.
        clock.advance(60_000)
        await dispatchOnce(fx)
        expect((await sample(fx)).finished.outcome).toBe('completed')
        await expectNewest()
        const { getRepositoryStatus } = await import('../operator/query')
        const status = await getRepositoryStatus(fx.store, fx.origin, clock())
        expect(
          status.forgeRateLimit?.limits.map(({ resource, remaining, observedAt }) => ({
            resource,
            remaining,
            observedAt,
          })),
        ).toEqual(newest)
      } finally {
        await fx.cleanup()
      }
    }, 30_000)
  }

  test('carried readings add no store reads', async () => {
    const counted = async (script: Observation[][]) => {
      const clock = manualClock()
      const fx = await makeFixture([], happyHandlers(), DISPATCH_CONFIG_TOML, clock)
      const counts = { getRepo: 0, getReducerValue: 0, getRepoEvents: 0 }
      try {
        for (const method of Object.keys(counts) as (keyof typeof counts)[]) {
          const original = (fx.store[method] as (...args: unknown[]) => unknown).bind(fx.store)
          ;(fx.store as unknown as Record<string, unknown>)[method] = (...args: unknown[]) => {
            counts[method]++
            return original(...args)
          }
        }
        for (let tick = 0; tick < 3; tick++) {
          observeScripted(fx.forge, clock, script[tick] ?? [])
          await dispatchOnce(fx)
          clock.advance(60_000)
        }
        return counts
      } finally {
        await fx.cleanup()
      }
    }
    const baseline = await counted([])
    const seeded = await counted([[{ resource: 'core', remaining: 10 }], [], []])
    expect(seeded).toEqual(baseline)
  }, 30_000)
})

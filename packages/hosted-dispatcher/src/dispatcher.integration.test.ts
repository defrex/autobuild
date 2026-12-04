import { emptySecrets } from './testing/secrets'
import { testProjects } from './testing/projects'
import { describe, expect, test } from 'bun:test'
import {
  InvocationBudgetExhaustedError,
  type DispatchOpts,
  type TimerScheduler,
  currentStoreCaller,
} from '@defrex/autobuild/cli'
import { MemoryBuildStore } from '@defrex/autobuild/plugin-sdk'
import { parseHostedStoreEnv } from '@defrex/autobuild-hosted-store-service'
import {
  createDispatcherEndpoint as realCreateDispatcherEndpoint,
  createHostedDispatcher as realCreateHostedDispatcher,
  parseHostedDispatcherEnv,
  type HostedDispatcherOptions,
} from './dispatcher'
import type { ShippedGitManifest } from './shipped-git'

// Issuance seam records an opaque, distinct project-bound credential per tick.
const issued = new Map<string, { repo: string; creator: string; expiresAt: Date }>()
async function issueDispatcherCredential(repo: string, creator: string, expiresAt: Date) {
  const token = `abp_1_${crypto.randomUUID()}`
  issued.set(token, { repo, creator, expiresAt })
  return { token, credential: { id: token } }
}
const openDispatcherCredentials = async () => ({
  issue: issueDispatcherCredentialAdapter,
  deleteDispatcherCredential: async (_repo: string, _id: string) => 1,
  pruneDispatcherCredentials: async () => 0,
  close: async () => {},
})
async function issueDispatcherCredentialAdapter(
  repo: string,
  creator: string,
  options?: { expiresAt?: Date },
) {
  const result = await issueDispatcherCredential(repo, creator, options!.expiresAt!)
  return {
    ...result,
    credential: {
      ...result.credential,
      repo,
      purpose: 'dispatcher' as const,
      createdAt: at.toISOString(),
      createdBy: creator,
      lastUsedAt: null,
      revokedAt: null,
      expiresAt: options!.expiresAt!.toISOString(),
    },
  }
}
const createHostedDispatcher = (options: HostedDispatcherOptions) =>
  realCreateHostedDispatcher({
    syncPlacement: async () => {},
    openDispatcherCredentials,
    openSecrets: emptySecrets,
    ...options,
  })
const createDispatcherEndpoint = (options: HostedDispatcherOptions) =>
  realCreateDispatcherEndpoint({
    syncPlacement: async () => {},
    openDispatcherCredentials,
    openSecrets: emptySecrets,
    ...options,
  })

const storeEnv = {
  AB_STORE_SECRET: 'test-signing-secret',
  AB_POSTGRES_URL: 'postgres://unused/test',
  AB_BLOB_BACKEND: 's3',
  AB_S3_BUCKET: 'unused',
  AB_S3_REGION: 'us-east-1',
  AB_S3_ACCESS_KEY_ID: 'unused',
  AB_S3_SECRET_ACCESS_KEY: 'unused',
}

const baseEnv = {
  ...storeEnv,
  AB_DISPATCHER_ORIGIN: 'https://hosted.example.test',
  AB_DISPATCHER_REPOSITORIES: 'https://github.com/acme/one,git@github.com:acme/two.git',
  CRON_SECRET: 'cron-secret',
}

const at = new Date('2026-09-10T00:00:00.000Z')
const clock = () => at

describe('parseHostedDispatcherEnv', () => {
  test('parses defaults, normalizes and deduplicates repositories, and keeps order', () => {
    const config = parseHostedDispatcherEnv(baseEnv)
    // The signing secret is the store secret, through the one validated source.
    expect(config.secret).toBe(parseHostedStoreEnv(baseEnv).secret)
    expect(config.origin).toBe('https://hosted.example.test')
    expect(config.repositories).toEqual([
      'https://github.com/acme/one',
      'https://github.com/acme/two',
    ])
    expect(config.budgetSeconds).toBe(240)
    expect(config.tokenTtlSeconds).toBe(604800)
    expect(config.cronSecret).toBe('cron-secret')
  })

  test('falls back to AB_WEB_REPOSITORIES when AB_DISPATCHER_REPOSITORIES is unset', () => {
    const config = parseHostedDispatcherEnv({
      ...baseEnv,
      AB_DISPATCHER_REPOSITORIES: undefined,
      AB_WEB_REPOSITORIES: 'git@github.com:acme/web.git, https://github.com/acme/web',
    })
    expect(config.repositories).toBeUndefined()
  })

  test('rejects an empty repository set, unsafe repositories, and a bad origin', () => {
    expect(() =>
      parseHostedDispatcherEnv({ ...baseEnv, AB_DISPATCHER_REPOSITORIES: '  ' }),
    ).toThrow(/AB_DISPATCHER_REPOSITORIES/)
    expect(() =>
      parseHostedDispatcherEnv({ ...baseEnv, AB_DISPATCHER_REPOSITORIES: 'file:///etc/repo' }),
    ).toThrow()
    expect(() =>
      parseHostedDispatcherEnv({ ...baseEnv, AB_DISPATCHER_ORIGIN: 'hosted.example.test' }),
    ).toThrow(/AB_DISPATCHER_ORIGIN must be an absolute/)
    expect(() =>
      parseHostedDispatcherEnv({
        ...baseEnv,
        AB_DISPATCHER_ORIGIN: 'https://hosted.example.test/app',
      }),
    ).toThrow(/without credentials or a path/)
    expect(() =>
      parseHostedDispatcherEnv({
        ...baseEnv,
        NODE_ENV: 'production',
        AB_DISPATCHER_ORIGIN: 'http://hosted.example.test',
      }),
    ).toThrow(/must use https in production/)
  })

  test('clamps the budget and enforces the token TTL minimum', () => {
    expect(
      parseHostedDispatcherEnv({ ...baseEnv, AB_DISPATCHER_BUDGET_SECONDS: '99999' }).budgetSeconds,
    ).toBe(780)
    expect(
      parseHostedDispatcherEnv({ ...baseEnv, AB_DISPATCHER_BUDGET_SECONDS: '1' }).budgetSeconds,
    ).toBe(10)
    expect(() =>
      parseHostedDispatcherEnv({ ...baseEnv, AB_DISPATCHER_BUDGET_SECONDS: 'soon' }),
    ).toThrow(/must be an integer/)
    expect(
      parseHostedDispatcherEnv({ ...baseEnv, AB_DISPATCHER_TOKEN_TTL_SECONDS: '7200' })
        .tokenTtlSeconds,
    ).toBe(7200)
    expect(() =>
      parseHostedDispatcherEnv({ ...baseEnv, AB_DISPATCHER_TOKEN_TTL_SECONDS: '3599' }),
    ).toThrow(/must be at least 3600/)
    // Blank CRON_SECRET means the endpoint is disabled, not a missing variable.
    expect(parseHostedDispatcherEnv({ ...baseEnv, CRON_SECRET: '  ' }).cronSecret).toBeUndefined()
  })

  test('parses per-repository forge credential overrides, normalized to served identities', () => {
    const config = parseHostedDispatcherEnv({
      ...baseEnv,
      AB_DISPATCHER_GITHUB_TOKENS: JSON.stringify({
        'git@github.com:acme/one.git': 'override-one',
        'https://github.com/acme/two': 'override-two',
      }),
    })
    expect([...config.githubTokenOverrides.entries()]).toEqual([
      ['https://github.com/acme/one', 'override-one'],
      ['https://github.com/acme/two', 'override-two'],
    ])
  })

  test('unset or blank AB_DISPATCHER_GITHUB_TOKENS means no overrides', () => {
    expect(parseHostedDispatcherEnv(baseEnv).githubTokenOverrides.size).toBe(0)
    expect(
      parseHostedDispatcherEnv({ ...baseEnv, AB_DISPATCHER_GITHUB_TOKENS: '  ' })
        .githubTokenOverrides.size,
    ).toBe(0)
  })

  test('rejects malformed AB_DISPATCHER_GITHUB_TOKENS without echoing values', () => {
    const token = 'secret-forge-token'
    const cases: Array<Record<string, string | undefined>> = [
      // Malformed JSON — JSON.parse error text can embed input fragments, so
      // the rethrown message is fixed and never contains the input.
      { AB_DISPATCHER_GITHUB_TOKENS: `{"https://github.com/acme/one": "${token}"` },
      // Not a JSON object.
      { AB_DISPATCHER_GITHUB_TOKENS: JSON.stringify([token]) },
      { AB_DISPATCHER_GITHUB_TOKENS: JSON.stringify(token) },
      // Blank value.
      { AB_DISPATCHER_GITHUB_TOKENS: JSON.stringify({ 'https://github.com/acme/one': '  ' }) },
      // Non-string value.
      { AB_DISPATCHER_GITHUB_TOKENS: JSON.stringify({ 'https://github.com/acme/one': 42 }) },
      // Key outside the resolved served set (and an unsafe spelling).
      { AB_DISPATCHER_GITHUB_TOKENS: JSON.stringify({ 'https://github.com/acme/other': token }) },
      { AB_DISPATCHER_GITHUB_TOKENS: JSON.stringify({ 'file:///etc/repo': token }) },
      // Two spellings normalizing to the same served identity.
      {
        AB_DISPATCHER_GITHUB_TOKENS: JSON.stringify({
          'https://github.com/acme/one': token,
          'git@github.com:acme/one.git': 'other-token',
        }),
      },
    ]
    for (const env of cases) {
      let message = ''
      try {
        parseHostedDispatcherEnv({ ...baseEnv, ...env })
      } catch (error) {
        message = error instanceof Error ? error.message : String(error)
      }
      expect(message).toContain('AB_DISPATCHER_GITHUB_TOKENS')
      expect(message).not.toContain(token)
      expect(message).not.toContain('other-token')
    }
  })
})

describe('createHostedDispatcher', () => {
  function recordingDispatch(outcomes: Array<'ok' | 'throw'>) {
    const calls: DispatchOpts[] = []
    const callers: unknown[] = []
    const dispatch = async (opts: DispatchOpts): Promise<void> => {
      calls.push(opts)
      callers.push(currentStoreCaller())
      if (outcomes[calls.length - 1] === 'throw') throw new Error('AB_STORE is misconfigured')
    }
    return { calls, callers, dispatch }
  }

  function dispatcher(env: Record<string, string | undefined>, outcomes: Array<'ok' | 'throw'>) {
    const { calls, callers, dispatch } = recordingDispatch(outcomes)
    const options: HostedDispatcherOptions = {
      env,
      clock,
      dispatch,
      log: () => {},
      logError: () => {},
    }
    return {
      calls,
      callers,
      ...createHostedDispatcher({
        syncPlacement: async () => {},
        openProjectRegistry: async () =>
          testProjects(['https://github.com/acme/one', 'https://github.com/acme/two']),
        ...options,
      }),
    }
  }

  test('ticks each repository sequentially with isolated kernel env, identity, and deadline', async () => {
    const { calls, callers, tick } = dispatcher(baseEnv, ['ok', 'ok'])
    const summary = await tick()
    expect(summary.deadlineAt).toBe(at.getTime() + 240 * 1000)
    expect(summary.repositories).toEqual([
      { repository: 'https://github.com/acme/one', outcome: 'ticked', runId: expect.any(String) },
      { repository: 'https://github.com/acme/two', outcome: 'ticked', runId: expect.any(String) },
    ])
    expect(calls).toHaveLength(2)
    for (const [index, call] of calls.entries()) {
      expect(call.repository).toBe(summary.repositories[index]!.repository)
      expect(call.once).toBe(true)
      expect(call.plain).toBe(true)
      // Hosted dispatchers cannot run configured command hooks.
      expect(call.localCommands).toBe(false)
      // Work stops a teardown reserve (30 s) before the 240 s budget ends;
      // the kernel gets the whole budget to finish teardown.
      expect(call.deadlineAt).toBe(at.getTime() + 210 * 1000)
      expect(summary.workDeadlineAt).toBe(call.deadlineAt!)
      expect(call.invocationBudget?.hardDeadlineAt).toBe(summary.deadlineAt)
      expect(call.kernelRunId).toMatch(/^hosted-dispatcher-/)
      expect(call.env?.AB_STORE).toBe('https://hosted.example.test')
      const token = call.env?.AB_TOKEN ?? ''
      expect(issued.get(token)).toEqual({
        repo: call.repository!,
        creator: `system:${call.kernelRunId}`,
        expiresAt: new Date(at.getTime() + 300000),
      })
    }
    expect(calls[0]!.kernelRunId).not.toBe(calls[1]!.kernelRunId)
    // Store requests the kernel makes name this invocation and run.
    expect(callers).toEqual(
      calls.map((call) => ({
        kind: 'dispatcher',
        invocation: expect.stringMatching(/^inv_/),
        run: call.kernelRunId,
        stage: 'setup',
      })),
    )
  })

  test('one repository failing never stops another and carries a variable-naming error', async () => {
    const { tick } = dispatcher(baseEnv, ['throw', 'ok'])
    const summary = await tick()
    expect(summary.repositories[0]).toMatchObject({
      repository: 'https://github.com/acme/one',
      outcome: 'failed',
      error: 'AB_STORE is misconfigured',
    })
    expect(summary.repositories[1]).toMatchObject({
      repository: 'https://github.com/acme/two',
      outcome: 'ticked',
    })
  })

  test('an expired budget records further repositories as skipped', async () => {
    let now = at.getTime()
    const advancingClock = () => new Date(now)
    const { calls: dispatchCalls, dispatch: record } = recordingDispatch(['ok'])
    // The first repository's tick spends the whole work budget.
    const dispatch = async (opts: DispatchOpts) => {
      await record(opts)
      now += 1000 * 1000
    }
    const summary = await createHostedDispatcher({
      syncPlacement: async () => {},
      openProjectRegistry: async () =>
        testProjects(['https://github.com/acme/one', 'https://github.com/acme/two']),
      env: baseEnv,
      clock: advancingClock,
      log: () => {},
      logError: () => {},
      dispatch,
    }).tick()
    expect(dispatchCalls).toHaveLength(1)
    expect(summary.repositories).toEqual([
      { repository: 'https://github.com/acme/one', outcome: 'ticked', runId: expect.any(String) },
      { repository: 'https://github.com/acme/two', outcome: 'skipped' },
    ])
  })

  test('an override authenticates one repository while the other keeps the shared credential', async () => {
    const env = {
      ...baseEnv,
      GITHUB_TOKEN: 'shared-forge-token',
      AB_DISPATCHER_GITHUB_TOKENS: JSON.stringify({
        'https://github.com/acme/one': 'override-forge-token',
      }),
    }
    const { calls, tick } = dispatcher(env, ['ok', 'ok'])
    const summary = await tick()
    expect(summary.repositories.every((entry) => entry.outcome === 'ticked')).toBe(true)
    // The overridden repository's kernel env carries the override on BOTH
    // variables, so no reader can straddle two identities within one tick.
    expect(calls[0]!.env?.GITHUB_TOKEN).toBe('override-forge-token')
    expect(calls[0]!.env?.GH_TOKEN).toBe('override-forge-token')
    // The non-overridden repository's env keeps the shared credential
    // unchanged — the fallback path.
    expect(calls[1]!.env?.GITHUB_TOKEN).toBe('shared-forge-token')
    expect(calls[1]!.env?.GH_TOKEN).toBeUndefined()
  })

  test('an override works with no shared forge credential in the environment at all', async () => {
    const { calls, tick } = dispatcher(
      {
        ...baseEnv,
        AB_DISPATCHER_GITHUB_TOKENS: JSON.stringify({
          'https://github.com/acme/two': 'override-forge-token',
        }),
      },
      ['ok', 'ok'],
    )
    await tick()
    expect(calls[0]!.env?.GITHUB_TOKEN).toBeUndefined()
    expect(calls[1]!.env?.GITHUB_TOKEN).toBe('override-forge-token')
    expect(calls[1]!.env?.GH_TOKEN).toBe('override-forge-token')
  })

  test('token material never appears in the tick summary or a failed outcome', async () => {
    const override = 'override-forge-token'
    const { tick } = dispatcher(
      {
        ...baseEnv,
        GITHUB_TOKEN: 'shared-forge-token',
        AB_DISPATCHER_GITHUB_TOKENS: JSON.stringify({ 'https://github.com/acme/one': override }),
      },
      ['throw', 'ok'],
    )
    const summary = await tick()
    expect(JSON.stringify(summary)).not.toContain(override)
    expect(JSON.stringify(summary)).not.toContain('shared-forge-token')
  })

  test('a misconfigured deployment fails loudly per invocation, naming the variable', async () => {
    const { tick } = dispatcher({ ...baseEnv, AB_DISPATCHER_ORIGIN: undefined }, [])
    expect(tick()).rejects.toThrow(/AB_DISPATCHER_ORIGIN/)
  })
})

describe('createDispatcherEndpoint', () => {
  function endpoint(options: HostedDispatcherOptions = {}) {
    return createDispatcherEndpoint({
      syncPlacement: async () => {},
      openProjectRegistry: async () =>
        testProjects(['https://github.com/acme/one', 'https://github.com/acme/two']),
      clock,
      log: () => {},
      logError: () => {},
      ...options,
    })
  }
  const url = 'https://hosted.example.test/api/dispatch'
  const authorized = { authorization: 'Bearer cron-secret' }

  test('answers GET only', async () => {
    const response = await endpoint({ env: baseEnv }).fetch(
      new Request(url, { method: 'POST', body: '{}' }),
    )
    expect(response.status).toBe(405)
  })

  test('is disabled without CRON_SECRET and never runs work', async () => {
    let dispatched = false
    const response = await endpoint({
      env: { ...baseEnv, CRON_SECRET: undefined },
      dispatch: async () => {
        dispatched = true
      },
    }).fetch(new Request(url))
    expect(response.status).toBe(403)
    expect(await response.json()).toMatchObject({ kind: 'disabled' })
    expect(dispatched).toBe(false)
  })

  test('rejects wrong and missing bearers with 401 and no work', async () => {
    let dispatched = false
    const dispatch = async (): Promise<void> => {
      dispatched = true
    }
    for (const headers of [
      { authorization: 'Bearer wrong' },
      { authorization: 'bearer cron-secret' },
      {} as Record<string, string>,
    ]) {
      const response = await endpoint({ env: baseEnv, dispatch }).fetch(
        new Request(url, { headers }),
      )
      expect(response.status).toBe(401)
      expect(dispatched).toBe(false)
    }
  })

  test('authorized GET runs one tick and answers the per-repository summary', async () => {
    const response = await endpoint({
      env: baseEnv,
      dispatch: async () => {},
    }).fetch(new Request(url, { headers: authorized }))
    expect(response.status).toBe(200)
    expect(response.headers.get('cache-control')).toBe('private, no-store')
    expect(await response.json()).toEqual({
      ok: true,
      repositories: [
        { repository: 'https://github.com/acme/one', outcome: 'ticked', runId: expect.any(String) },
        { repository: 'https://github.com/acme/two', outcome: 'ticked', runId: expect.any(String) },
      ],
    })
  })

  test('the authorized response body never carries forge credential material', async () => {
    const override = 'override-forge-token'
    const response = await endpoint({
      env: {
        ...baseEnv,
        GITHUB_TOKEN: 'shared-forge-token',
        AB_DISPATCHER_GITHUB_TOKENS: JSON.stringify({ 'https://github.com/acme/one': override }),
      },
      dispatch: async () => {},
    }).fetch(new Request(url, { headers: authorized }))
    expect(response.status).toBe(200)
    const body = await response.text()
    expect(body).not.toContain(override)
    expect(body).not.toContain('shared-forge-token')
  })

  test('a misconfigured deployment surfaces as a 500 naming the variable, never a value', async () => {
    const response = await endpoint({
      env: { ...baseEnv, AB_STORE_SECRET: undefined },
    }).fetch(new Request(url, { headers: authorized }))
    expect(response.status).toBe(500)
    const body = (await response.json()) as { error: string }
    expect(body.error).toContain('AB_STORE_SECRET')
    expect(body.error).not.toContain('cron-secret')
  })
})

describe('hosted dispatcher kernel Git', () => {
  const url = 'https://hosted.example.test/api/dispatch'
  const authorized = { authorization: 'Bearer cron-secret' }

  /** A stand-in shipped tree whose `git` records how it was invoked. */
  async function fakeShippedGit() {
    const { chmod, mkdir, mkdtemp, writeFile } = await import('node:fs/promises')
    const { tmpdir } = await import('node:os')
    const { join } = await import('node:path')
    const root = await mkdtemp(join(tmpdir(), 'ab-shipped-git-'))
    const calls = join(root, 'calls.log')
    await mkdir(join(root, 'bin'))
    await writeFile(
      join(root, 'bin', 'git'),
      `#!/bin/sh\nprintf '%s|%s|%s|%s\\n' "$0" "$*" "$GIT_EXEC_PATH" "$GIT_CONFIG_COUNT" >> '${calls}'\n`,
    )
    await chmod(join(root, 'bin', 'git'), 0o755)
    const manifest: ShippedGitManifest = {
      schema: 1,
      platform: 'linux-x64',
      gitVersion: '2.99.0',
      glibcVersion: '2.34',
      minimumKernel: '3.2.0',
      root,
      git: 'bin/git',
      execPath: 'libexec/git-core',
      lib: 'lib',
      caBundle: 'ssl/ca-bundle.crt',
      files: ['bin/git'],
      executables: ['bin/git'],
      bytes: 0,
    }
    return { root, calls, git: { root, manifest } }
  }

  test('every kernel Git command of a tick runs the shipped Git, never the host PATH', async () => {
    const { readFile, rm } = await import('node:fs/promises')
    const { join } = await import('node:path')
    const { GitHubForge } = await import('@defrex/autobuild/testing')
    const shipped = await fakeShippedGit()
    const lines: string[] = []
    try {
      const response = await createDispatcherEndpoint({
        openProjectRegistry: async () => testProjects(['https://github.com/acme/one']),
        env: {
          ...baseEnv,
          AB_DISPATCHER_REPOSITORIES: 'https://github.com/acme/one',
          PATH: '/nonexistent-bin',
        },
        clock,
        log: (line) => lines.push(line),
        logError: () => {},
        locateGit: async () => ({ ok: true, git: shipped.git }),
        dispatch: async (opts) => {
          // The plain exec seam.
          expect((await opts.exec(['git', '--version'], {})).exitCode).toBe(0)
          // The forge's credentialed kernelExec, as origin mode wires it.
          const forge = new GitHubForge({
            env: opts.env,
            repository: opts.repository!,
            exec: opts.exec,
            token: 't',
          })
          await forge.kernelExec(['git', 'ls-remote', 'origin'], { cwd: shipped.root })
        },
      }).fetch(new Request(url, { headers: authorized }))
      expect(response.status).toBe(200)
      expect(lines).toContainEqual(expect.stringContaining('kernelGit=shipped:2.99.0'))
      const gitPath = join(shipped.root, 'bin', 'git')
      const execPath = join(shipped.root, 'libexec', 'git-core')
      expect((await readFile(shipped.calls, 'utf8')).trim().split('\n')).toEqual([
        `${gitPath}|--version|${execPath}|`,
        `${gitPath}|ls-remote origin|${execPath}|7`,
      ])
    } finally {
      await rm(shipped.root, { recursive: true, force: true })
    }
  })

  test('a deployment without a usable shipped Git falls back to the host and says why', async () => {
    const { spawnExec } = await import('@defrex/autobuild/git-worktree')
    const lines: string[] = []
    let exec: unknown
    await createDispatcherEndpoint({
      openProjectRegistry: async () => testProjects(['https://github.com/acme/one']),
      env: { ...baseEnv, AB_DISPATCHER_REPOSITORIES: 'https://github.com/acme/one' },
      clock,
      log: (line) => lines.push(line),
      logError: () => {},
      locateGit: async () => ({
        ok: false,
        reason: 'no .autobuild-git/manifest.json under /var/task',
      }),
      dispatch: async (opts) => {
        exec = opts.exec
      },
    }).fetch(new Request(url, { headers: authorized }))
    expect(exec).toBe(spawnExec)
    expect(lines).toContainEqual(
      expect.stringContaining(
        'kernelGit=host-path (no .autobuild-git/manifest.json under /var/task)',
      ),
    )
  })
})

describe('hosted dispatcher runtime logging', () => {
  const url = 'https://hosted.example.test/api/dispatch'
  const authorized = { authorization: 'Bearer cron-secret', 'user-agent': 'vercel-cron/1.0' }

  function sinks() {
    const lines: string[] = []
    const errors: string[] = []
    return {
      lines,
      errors,
      log: (line: string) => lines.push(line),
      logError: (line: string) => errors.push(line),
    }
  }

  test('an authorized invocation logs the request, every repository outcome, and completion', async () => {
    const { lines, errors, log, logError } = sinks()
    const response = await createDispatcherEndpoint({
      syncPlacement: async () => {},
      openProjectRegistry: async () =>
        testProjects(['https://github.com/acme/one', 'https://github.com/acme/two']),
      env: baseEnv,
      clock,
      log,
      logError,
      dispatch: async (opts) => {
        opts.stdout?.('tick: idle')
        opts.stderr?.('tick failed: something transient')
      },
    }).fetch(new Request(url, { headers: authorized }))
    expect(response.status).toBe(200)
    const body = (await response.json()) as {
      repositories: Array<{ repository: string; runId: string }>
    }
    const invocation = lines[0]!.match(/^hosted-dispatcher (inv_[0-9a-f]{8}): /)?.[1]
    expect(invocation).toBeDefined()
    // Every line of one invocation carries the same correlation id.
    for (const line of [...lines, ...errors])
      expect(line).toContain(`hosted-dispatcher ${invocation}:`)
    expect(lines[0]).toContain('GET /api/dispatch agent="vercel-cron/1.0"')
    expect(lines).toContainEqual(
      expect.stringContaining(
        'tick start repositories=2 budgetSeconds=240 origin=https://hosted.example.test',
      ),
    )
    for (const entry of body.repositories) {
      expect(lines).toContainEqual(
        expect.stringContaining(`${entry.repository} tick run=${entry.runId}`),
      )
      expect(lines).toContainEqual(
        expect.stringMatching(new RegExp(`${entry.repository} ticked run=${entry.runId} ms=\\d+`)),
      )
      // The kernel's own report lines are forwarded, attributed to the repository.
      expect(lines).toContainEqual(
        expect.stringContaining(`${entry.repository} [kernel] tick: idle`),
      )
      expect(errors).toContainEqual(
        expect.stringContaining(`${entry.repository} [kernel] tick failed: something transient`),
      )
    }
    expect(lines).toContainEqual(
      expect.stringContaining('tick complete ticked=2 failed=0 skipped=0'),
    )
    expect(lines.at(-1)).toMatch(/200 ok ms=\d+$/)
  })

  test('a caller-provided stdout keeps kernel lines out of the operational log', async () => {
    const { lines, log, logError } = sinks()
    const out: string[] = []
    await createHostedDispatcher({
      syncPlacement: async () => {},
      openProjectRegistry: async () =>
        testProjects(['https://github.com/acme/one', 'https://github.com/acme/two']),
      env: baseEnv,
      clock,
      log,
      logError,
      stdout: (line) => out.push(line),
      dispatch: async (opts) => {
        opts.stdout?.('tick: idle')
      },
    }).tick()
    expect(out).toEqual(['tick: idle', 'tick: idle'])
    expect(lines.some((line) => line.includes('[kernel]'))).toBe(false)
  })

  test('a failed repository tick logs the kernel error with its stack at error level', async () => {
    const { lines, errors, log, logError } = sinks()
    await createHostedDispatcher({
      syncPlacement: async () => {},
      openProjectRegistry: async () =>
        testProjects(['https://github.com/acme/one', 'https://github.com/acme/two']),
      env: baseEnv,
      clock,
      log,
      logError,
      dispatch: async (opts) => {
        if (opts.repository === 'https://github.com/acme/one') {
          throw new Error(
            'origin-mode dispatch requires GITHUB_TOKEN or GH_TOKEN for the GitHub API',
            {
              cause: new Error('underlying transport refused'),
            },
          )
        }
      },
    }).tick()
    const failure = errors.find((line) =>
      line.includes('https://github.com/acme/one failed run=hosted-dispatcher-'),
    )
    expect(failure).toBeDefined()
    expect(failure).toContain('origin-mode dispatch requires GITHUB_TOKEN or GH_TOKEN')
    expect(failure).toContain('    at ')
    expect(failure).toContain('caused by: Error: underlying transport refused')
    expect(lines).toContainEqual(
      expect.stringContaining('tick complete ticked=1 failed=1 skipped=0'),
    )
  })

  test('rejections and configuration failures are logged with their reason', async () => {
    const { errors, log, logError } = sinks()
    const endpoint = (env: Record<string, string | undefined>) =>
      createDispatcherEndpoint({
        syncPlacement: async () => {},
        openProjectRegistry: async () =>
          testProjects(['https://github.com/acme/one', 'https://github.com/acme/two']),
        env,
        clock,
        log,
        logError,
        dispatch: async () => {},
      })
    await endpoint(baseEnv).fetch(new Request(url, { method: 'POST', body: '{}' }))
    await endpoint({ ...baseEnv, CRON_SECRET: undefined }).fetch(new Request(url))
    await endpoint(baseEnv).fetch(new Request(url))
    await endpoint(baseEnv).fetch(new Request(url, { headers: { authorization: 'Bearer nope' } }))
    await endpoint({
      ...baseEnv,
      AB_DISPATCHER_ORIGIN: 'invalid',
    }).fetch(new Request(url, { headers: authorized }))
    expect(errors).toEqual([
      expect.stringContaining('rejected 405 method-not-allowed'),
      expect.stringContaining(
        'rejected 403 disabled: the dispatcher endpoint is disabled: CRON_SECRET is not configured',
      ),
      expect.stringContaining(
        'rejected 401 unauthorized: dispatcher endpoint requires the cron bearer token (authorization header absent)',
      ),
      expect.stringContaining(
        'rejected 401 unauthorized: dispatcher endpoint requires the cron bearer token (authorization header present but wrong)',
      ),
      expect.stringMatching(
        /500 configuration invalid ms=\d+: Error: AB_DISPATCHER_ORIGIN must be an absolute/,
      ),
    ])
  })

  test('no log line ever carries the cron secret, the store secret, a forge token, or a minted token', async () => {
    const { lines, errors, log, logError } = sinks()
    const override = 'override-forge-token'
    const minted: string[] = []
    await createDispatcherEndpoint({
      syncPlacement: async () => {},
      openProjectRegistry: async () =>
        testProjects(['https://github.com/acme/one', 'https://github.com/acme/two']),
      env: {
        ...baseEnv,
        GITHUB_TOKEN: 'shared-forge-token',
        AB_DISPATCHER_GITHUB_TOKENS: JSON.stringify({ 'https://github.com/acme/one': override }),
      },
      clock,
      log,
      logError,
      dispatch: async (opts) => {
        minted.push(opts.env?.AB_TOKEN ?? '')
        opts.stdout?.('tick: idle')
        throw new Error('kernel failure that names AB_TOKEN but never its value')
      },
    }).fetch(new Request(url, { headers: authorized }))
    // Also the wrong-bearer path: the presented header value is never echoed.
    await createDispatcherEndpoint({
      syncPlacement: async () => {},
      openProjectRegistry: async () =>
        testProjects(['https://github.com/acme/one', 'https://github.com/acme/two']),
      env: baseEnv,
      clock,
      log,
      logError,
    }).fetch(new Request(url, { headers: { authorization: 'Bearer attacker-guess' } }))
    expect(minted.every((token) => token.length > 20)).toBe(true)
    const everything = [...lines, ...errors].join('\n')
    expect(everything.length).toBeGreaterThan(0)
    for (const secret of [
      'cron-secret',
      'test-signing-secret',
      'shared-forge-token',
      override,
      'attacker-guess',
      ...minted,
    ]) {
      expect(everything).not.toContain(secret)
    }
  })
})

describe('hosted dispatcher sandbox credentials', () => {
  const url = 'https://hosted.example.test/api/dispatch'
  const authorized = { authorization: 'Bearer cron-secret' }
  const headerToken = 'header.oidc.token'

  function capture() {
    const envs: Array<Record<string, string | undefined> | undefined> = []
    const lines: string[] = []
    const errors: string[] = []
    const options: HostedDispatcherOptions = {
      clock,
      log: (line) => lines.push(line),
      logError: (line) => errors.push(line),
      dispatch: async (opts) => {
        envs.push(opts.env)
      },
    }
    return { envs, lines, errors, options }
  }

  test('the x-vercel-oidc-token request header becomes the kernel VERCEL_OIDC_TOKEN', async () => {
    const { envs, lines, errors, options } = capture()
    const response = await createDispatcherEndpoint({
      syncPlacement: async () => {},
      openProjectRegistry: async () =>
        testProjects(['https://github.com/acme/one', 'https://github.com/acme/two']),
      ...options,
      env: baseEnv,
    }).fetch(
      new Request(url, { headers: { ...authorized, 'x-vercel-oidc-token': ` ${headerToken} ` } }),
    )
    expect(response.status).toBe(200)
    expect(envs).toHaveLength(2)
    for (const env of envs) expect(env?.VERCEL_OIDC_TOKEN).toBe(headerToken)
    expect(lines).toContainEqual(expect.stringContaining('sandboxAuth=oidc-header'))
    // The token itself never reaches a log line or the response body.
    expect([...lines, ...errors].join('\n')).not.toContain(headerToken)
    expect(await response.text()).not.toContain(headerToken)
  })

  test('an environment VERCEL_OIDC_TOKEN keeps precedence over the header', async () => {
    const { envs, lines, options } = capture()
    await createDispatcherEndpoint({
      syncPlacement: async () => {},
      openProjectRegistry: async () =>
        testProjects(['https://github.com/acme/one', 'https://github.com/acme/two']),
      ...options,
      env: { ...baseEnv, VERCEL_OIDC_TOKEN: 'env.oidc.token' },
    }).fetch(new Request(url, { headers: { ...authorized, 'x-vercel-oidc-token': headerToken } }))
    expect(envs[0]?.VERCEL_OIDC_TOKEN).toBe('env.oidc.token')
    expect(lines).toContainEqual(expect.stringContaining('sandboxAuth=oidc-env'))
  })

  test('without a header or environment token the kernel env carries none and the log says so', async () => {
    const { envs, lines, options } = capture()
    await createDispatcherEndpoint({
      syncPlacement: async () => {},
      openProjectRegistry: async () =>
        testProjects(['https://github.com/acme/one', 'https://github.com/acme/two']),
      ...options,
      env: baseEnv,
    }).fetch(new Request(url, { headers: authorized }))
    expect(envs[0]?.VERCEL_OIDC_TOKEN).toBeUndefined()
    expect(lines).toContainEqual(expect.stringContaining('sandboxAuth=none'))
    const { lines: durable, options: durableOptions } = capture()
    await createDispatcherEndpoint({
      syncPlacement: async () => {},
      openProjectRegistry: async () =>
        testProjects(['https://github.com/acme/one', 'https://github.com/acme/two']),
      ...durableOptions,
      env: { ...baseEnv, VERCEL_TOKEN: 't', VERCEL_TEAM_ID: 'team', VERCEL_PROJECT_ID: 'prj' },
    }).fetch(new Request(url, { headers: authorized }))
    expect(durable).toContainEqual(expect.stringContaining('sandboxAuth=token'))
  })
})

test('warm ticks discover current registration, explicit selection intersects in configured order', async () => {
  const one = 'https://github.com/acme/one'
  const two = 'https://github.com/acme/two'
  const projects = testProjects([])
  const calls: string[] = []
  let opens = 0
  const options = {
    env: {
      ...baseEnv,
      AB_DISPATCHER_REPOSITORIES: undefined,
      AB_DISPATCHER_GITHUB_TOKENS: JSON.stringify({ [one]: 'override' }),
    },
    openProjectRegistry: async () => {
      opens++
      return projects
    },
    dispatch: async (opts: DispatchOpts) => {
      calls.push(opts.repository!)
    },
    log: () => {},
    logError: () => {},
    clock,
  }
  const dynamic = createHostedDispatcher(options)
  expect((await dynamic.tick()).repositories).toEqual([])
  await projects.add(one, 'Ada')
  await dynamic.tick()
  expect(calls).toEqual([one])
  await projects.remove(one, 'Ada')
  await projects.add(two, 'Ada')
  await dynamic.tick()
  expect(calls).toEqual([one, two])
  expect(opens).toBe(1)
  await projects.add(one, 'Ada')
  calls.length = 0
  const explicit = createHostedDispatcher({
    syncPlacement: async () => {},
    ...options,
    env: { ...baseEnv, AB_DISPATCHER_REPOSITORIES: `${two},${one}` },
  })
  await explicit.tick()
  expect(calls).toEqual([two, one])
  await projects.remove(two, 'Ada')
  calls.length = 0
  await explicit.tick()
  expect(calls).toEqual([one])
})

test('close drains the in-flight tick, closes what it opened once, then refuses ticks', async () => {
  const closes = { registry: 0, secrets: 0 }
  let release!: () => void
  const gate = new Promise<void>((resolve) => (release = resolve))
  let entered!: () => void
  const dispatching = new Promise<void>((resolve) => (entered = resolve))
  const endpoint = createDispatcherEndpoint({
    env: { ...baseEnv, AB_DISPATCHER_REPOSITORIES: 'https://github.com/acme/one' },
    clock,
    log: () => {},
    logError: () => {},
    openProjectRegistry: async () => ({
      ...testProjects(['https://github.com/acme/one']),
      close: async () => {
        closes.registry += 1
      },
    }),
    openSecrets: async () => ({
      ...(await emptySecrets()),
      close: async () => {
        closes.secrets += 1
      },
    }),
    dispatch: async () => {
      entered()
      await gate
    },
  })
  const request = () =>
    new Request('https://hosted.example.test/cron', {
      headers: { authorization: 'Bearer cron-secret' },
    })
  const inFlight = endpoint.fetch(request())
  await dispatching
  const closed = endpoint.close()
  const refused = await endpoint.fetch(request())
  expect(refused.status).toBe(503)
  expect(refused.headers.get('retry-after')).toBe('2')
  expect(await refused.json()).toMatchObject({ kind: 'unavailable' })
  expect(closes).toEqual({ registry: 0, secrets: 0 })
  release()
  expect((await inFlight).status).toBe(200)
  await closed
  await endpoint.close()
  expect(closes).toEqual({ registry: 1, secrets: 1 })
})

test('unauthorized requests never open registry; failed initialization is retryable', async () => {
  let opens = 0
  const endpoint = createDispatcherEndpoint({
    syncPlacement: async () => {},
    env: baseEnv,
    log: () => {},
    logError: () => {},
    openProjectRegistry: async () => {
      opens++
      if (opens === 1) throw new Error('registry unavailable')
      return testProjects([])
    },
  })
  const request = (token?: string) =>
    new Request('https://hosted.example.test/cron', {
      headers: token ? { authorization: `Bearer ${token}` } : {},
    })
  expect((await endpoint.fetch(request())).status).toBe(401)
  expect(opens).toBe(0)
  expect((await endpoint.fetch(request('cron-secret'))).status).toBe(500)
  expect((await endpoint.fetch(request('cron-secret'))).status).toBe(200)
  expect(opens).toBe(2)
})

describe('cron credential lifecycle', () => {
  const repo = 'https://github.com/acme/one'
  const env = { ...baseEnv, AB_DISPATCHER_REPOSITORIES: repo }
  const registry = () => testProjects([repo])
  test('100 fresh idle invocations keep live credentials and stored rows bounded', async () => {
    const { testCredentials } = await import('./testing/credentials')
    const projects = registry()
    const { store } = testCredentials(projects, '', clock)
    let maximum = 0
    for (let i = 0; i < 100; i++) {
      const dispatcher = realCreateHostedDispatcher({
        syncPlacement: async () => {},
        env,
        clock,
        openSecrets: emptySecrets,
        openProjectRegistry: async () => projects,
        openDispatcherCredentials: async () => store,
        log: () => {},
        logError: () => {},
        dispatch: async ({ env: child }) => {
          const rows = await store.list(repo)
          maximum = Math.max(maximum, rows.length)
          expect(rows).toHaveLength(1)
          expect(await store.authenticate(child!.AB_TOKEN!, at)).not.toBeNull()
          expect(rows[0]!.expiresAt).toBe(new Date(at.getTime() + 300_000).toISOString())
        },
      })
      expect((await dispatcher.tick()).repositories[0]!.outcome).toBe('ticked')
      expect(await store.list(repo)).toHaveLength(0)
    }
    expect(maximum).toBe(1)
  })

  for (const failAt of ['prune', 'issue', 'mark', 'dispatch', 'cleanup', 'both'] as const) {
    test(`${failAt} failure closes storage, cleans issued rows, and reports diagnostics`, async () => {
      const calls: string[] = []
      const logs: string[] = []
      const dispatcher = realCreateHostedDispatcher({
        syncPlacement: async () => {},
        env,
        clock,
        openProjectRegistry: async () => registry(),
        openSecrets: async () => ({
          ...(await emptySecrets()),
          markSupplied: async () => {
            calls.push('mark')
            if (failAt === 'mark') throw new Error('mark failure')
          },
        }),
        openDispatcherCredentials: async () => ({
          pruneDispatcherCredentials: async () => {
            calls.push('prune')
            if (failAt === 'prune') throw new Error('prune failure')
            return 0
          },
          issue: async (repo, creator, options) => {
            calls.push('issue')
            if (failAt === 'issue') throw new Error('issue failure')
            return issueDispatcherCredentialAdapter(repo, creator, options)
          },
          deleteDispatcherCredential: async () => {
            calls.push('cleanup')
            if (failAt === 'cleanup' || failAt === 'both')
              throw new Error('private token cleanup detail')
            return 1
          },
          close: async () => {
            calls.push('close')
          },
        }),
        dispatch: async ({ env: child }) => {
          calls.push('dispatch')
          if (failAt === 'dispatch' || failAt === 'both')
            throw new Error(`dispatch failure ${child!.AB_TOKEN}`)
        },
        log: (line) => logs.push(line),
        logError: (line) => logs.push(line),
      })
      const outcome = (await dispatcher.tick()).repositories[0]!
      expect(outcome.outcome).toBe('failed')
      expect(calls.at(-1)).toBe('close')
      expect(calls.includes('cleanup')).toBe(!['prune', 'issue'].includes(failAt))
      if (failAt === 'prune') expect(calls).toEqual(['prune', 'close'])
      if (failAt === 'both') {
        expect(outcome.error).toContain('dispatch failure')
        expect(outcome.error).toContain('cleanup failed')
      }
      expect(logs.join('\n')).not.toContain('private token')
      expect(JSON.stringify(outcome)).not.toContain('abp_1_')
    })
  }

  test('overlapping invocations delete only their own credential', async () => {
    const { testCredentials } = await import('./testing/credentials')
    const projects = registry()
    const { store } = testCredentials(projects, '', clock)
    let release!: () => void
    const gate = new Promise<void>((resolve) => {
      release = resolve
    })
    let started!: () => void
    const ready = new Promise<void>((resolve) => {
      started = resolve
    })
    const make = (dispatch: NonNullable<HostedDispatcherOptions['dispatch']>) =>
      realCreateHostedDispatcher({
        syncPlacement: async () => {},
        env,
        clock,
        openSecrets: emptySecrets,
        openProjectRegistry: async () => projects,
        openDispatcherCredentials: async () => store,
        dispatch,
        log: () => {},
        logError: () => {},
      })
    let firstToken = ''
    const first = make(async ({ env: child }) => {
      firstToken = child!.AB_TOKEN!
      started()
      await gate
    }).tick()
    await ready
    await make(async () => {
      expect(await store.list(repo)).toHaveLength(2)
    }).tick()
    expect(await store.authenticate(firstToken, at)).not.toBeNull()
    expect(await store.list(repo)).toHaveLength(1)
    release()
    await first
    expect(await store.list(repo)).toHaveLength(0)
    const abandoned = await store.issue(repo, 'abandoned', {
      purpose: 'dispatcher',
      expiresAt: new Date(at.getTime() + 1),
    })
    expect(await store.pruneDispatcherCredentials(repo, new Date(at.getTime() + 2))).toBe(1)
    expect(await store.authenticate(abandoned.token, at)).toBeNull()
  })
})

test('cron publishes excluded projects and stops only projects whose placement sync fails', async () => {
  const one = 'https://github.com/acme/one',
    two = 'https://github.com/acme/two'
  const synced: [string, unknown][] = [],
    dispatched: string[] = []
  let fail = false
  const dispatcher = createHostedDispatcher({
    env: { ...baseEnv, AB_DISPATCHER_REPOSITORIES: one },
    clock,
    openProjectRegistry: async () => testProjects([one, two]),
    syncPlacement: async (repo, desired) => {
      synced.push([repo, desired])
      if (fail && repo === one) throw new Error('unavailable')
    },
    dispatch: async (opts) => {
      dispatched.push(opts.repository!)
    },
    log: () => {},
    logError: () => {},
  })
  await dispatcher.tick()
  expect(synced).toEqual([
    [one, { hosted: true, origin: baseEnv.AB_DISPATCHER_ORIGIN }],
    [two, { hosted: false }],
  ])
  expect(dispatched).toEqual([one])
  fail = true
  const summary = await dispatcher.tick()
  expect(summary.repositories).toEqual([
    { repository: one, outcome: 'failed', error: 'placement synchronization failed' },
  ])
  expect(dispatched).toEqual([one])
})

describe('hosted dispatcher invocation budget', () => {
  const WORK_MS = 210_000
  const FINAL_MS = 240_000
  const REPO = 'https://github.com/acme/one'

  /** Manual scheduler: timers fire only when the test fires their delay. */
  class PhaseTimers implements TimerScheduler {
    readonly pending = new Map<object, { handler: () => void; ms: number }>()
    setTimeout(handler: () => void, ms: number): unknown {
      const handle = {}
      this.pending.set(handle, { handler, ms })
      return handle
    }
    clearTimeout(handle: unknown): void {
      this.pending.delete(handle as object)
    }
    fire(ms: number): void {
      for (const [handle, timer] of [...this.pending])
        if (timer.ms === ms) {
          this.pending.delete(handle)
          timer.handler()
        }
    }
  }

  async function pumpUntil(predicate: () => boolean): Promise<void> {
    for (let i = 0; i < 1_000 && !predicate(); i++)
      await new Promise<void>((resolve) => setTimeout(resolve, 0))
    expect(predicate()).toBe(true)
  }

  function later<T>() {
    let resolve!: (value: T) => void
    const promise = new Promise<T>((done) => {
      resolve = done
    })
    return { promise, resolve }
  }

  /** A credential store whose `issue` the test controls. */
  function credentials(issue: () => Promise<{ token: string; credential: { id: string } }>) {
    const deleted: string[] = []
    let closed = 0
    let issues = 0
    const store = {
      issue: () => {
        issues += 1
        return issue()
      },
      deleteDispatcherCredential: async (_repo: string, id: string) => {
        deleted.push(id)
        return 1
      },
      pruneDispatcherCredentials: async () => 0,
      close: async () => {
        closed += 1
      },
    }
    return { store, deleted, closed: () => closed, issues: () => issues }
  }

  function budgeted(options: Partial<HostedDispatcherOptions>) {
    const timers = new PhaseTimers()
    const logs: string[] = []
    const dispatched: DispatchOpts[] = []
    const { tick } = createHostedDispatcher({
      env: { ...baseEnv, AB_DISPATCHER_REPOSITORIES: REPO },
      clock,
      timers,
      openProjectRegistry: async () => testProjects([REPO, 'https://github.com/acme/two']),
      log: (line) => logs.push(line),
      logError: (line) => logs.push(line),
      dispatch: async (opts) => {
        dispatched.push(opts)
      },
      ...options,
    })
    return { timers, logs, dispatched, tick }
  }

  test('a placement sync stalled past the work deadline defers the rest and skips the repository', async () => {
    let syncs = 0
    const { timers, logs, dispatched, tick } = budgeted({
      syncPlacement: () => {
        syncs += 1
        return new Promise(() => {})
      },
    })
    const summary = tick()
    await pumpUntil(() => syncs === 1)
    timers.fire(WORK_MS)
    expect((await summary).repositories).toEqual([{ repository: REPO, outcome: 'skipped' }])
    expect(syncs).toBe(1)
    expect(dispatched).toEqual([])
    expect(logs.join('\n')).toContain('placement sync deferred for 2 repositories')
  })

  test('a kernel that never returns is abandoned at the hard deadline; its credential is still deleted', async () => {
    const issued = credentials(async () => ({ token: 'abp_live', credential: { id: 'row-1' } }))
    let calls = 0
    const { timers, tick } = budgeted({
      openDispatcherCredentials: async () => issued.store as never,
      dispatch: () => {
        calls += 1
        return new Promise(() => {})
      },
    })
    const summary = tick()
    await pumpUntil(() => calls === 1)
    timers.fire(WORK_MS)
    timers.fire(FINAL_MS)
    expect((await summary).repositories).toEqual([
      expect.objectContaining({
        outcome: 'failed',
        error: 'kernel teardown did not finish before the invocation deadline',
      }),
    ])
    expect(issued.deleted).toEqual(['row-1'])
    expect(issued.closed()).toBe(1)
  })

  test('a credential issued after the work deadline is never supplied and is deleted by id', async () => {
    const pending = later<{ token: string; credential: { id: string } }>()
    const issued = credentials(() => pending.promise)
    const { timers, logs, dispatched, tick } = budgeted({
      openDispatcherCredentials: async () => issued.store as never,
    })
    const summary = tick()
    await pumpUntil(() => issued.issues() === 1)
    timers.fire(WORK_MS)
    pending.resolve({ token: 'abp_late_token', credential: { id: 'late' } })
    const result = await summary
    expect(result.repositories).toEqual([expect.objectContaining({ outcome: 'skipped' })])
    expect(dispatched).toEqual([])
    expect(issued.deleted).toEqual(['late'])
    expect(issued.closed()).toBe(1)
    expect(`${logs.join('\n')}${JSON.stringify(result)}`).not.toContain('abp_late_token')
  })

  test('an issue that never settles ends at the cleanup grace and names the row expiry', async () => {
    const issued = credentials(() => new Promise(() => {}))
    const { timers, dispatched, tick } = budgeted({
      openDispatcherCredentials: async () => issued.store as never,
    })
    const summary = tick()
    await pumpUntil(() => issued.issues() === 1)
    timers.fire(WORK_MS)
    // The hard deadline and the cleanup grace (the remaining budget) are both armed.
    await pumpUntil(
      () => [...timers.pending.values()].filter((timer) => timer.ms === FINAL_MS).length === 2,
    )
    timers.fire(FINAL_MS)
    const [outcome] = (await summary).repositories
    expect(outcome?.outcome).toBe('skipped')
    expect(outcome?.error).toContain(
      `issuance did not settle before the invocation deadline; the row expires at ${new Date(at.getTime() + 300_000).toISOString()}`,
    )
    expect(dispatched).toEqual([])
    expect(issued.deleted).toEqual([])
    expect(issued.closed()).toBe(1)
  })

  test('a credential store opened after the work deadline is closed and never issues', async () => {
    const opening = later<never>()
    const issued = credentials(async () => ({ token: 'abp_x', credential: { id: 'x' } }))
    let opened = false
    const { timers, dispatched, tick } = budgeted({
      openDispatcherCredentials: () => {
        opened = true
        return opening.promise
      },
    })
    const summary = tick()
    await pumpUntil(() => opened)
    timers.fire(WORK_MS)
    opening.resolve(issued.store as never)
    expect((await summary).repositories).toEqual([expect.objectContaining({ outcome: 'skipped' })])
    expect(issued.closed()).toBe(1)
    expect(issued.issues()).toBe(0)
    expect(dispatched).toEqual([])
  })

  test('a kernel that reports the budget spent before its run started is skipped', async () => {
    const { tick } = budgeted({
      dispatch: async () => {
        throw new InvocationBudgetExhaustedError()
      },
    })
    expect((await tick()).repositories).toEqual([expect.objectContaining({ outcome: 'skipped' })])
  })
})

describe('single-repository mode (webhook fast path)', () => {
  const ONE = 'https://github.com/acme/one'
  const TWO = 'https://github.com/acme/two'

  class ManualTimers implements TimerScheduler {
    readonly pending = new Map<object, { handler: () => void; ms: number }>()
    setTimeout(handler: () => void, ms: number): unknown {
      const handle = {}
      this.pending.set(handle, { handler, ms })
      return handle
    }
    clearTimeout(handle: unknown): void {
      this.pending.delete(handle as object)
    }
    fire(ms: number): number {
      let fired = 0
      for (const [handle, timer] of [...this.pending]) {
        if (timer.ms === ms) {
          this.pending.delete(handle)
          timer.handler()
          fired += 1
        }
      }
      return fired
    }
  }

  async function pumpUntil(predicate: () => boolean): Promise<void> {
    for (let i = 0; i < 1_000 && !predicate(); i++)
      await new Promise<void>((resolve) => setTimeout(resolve, 0))
    expect(predicate()).toBe(true)
  }

  test('runs exactly the requested repository (including brand-new repo) without calling projects.list', async () => {
    const leaseStore = new MemoryBuildStore({ clock })
    let listCalls = 0
    const synced: string[] = []
    const deleted: string[] = []
    const calls: DispatchOpts[] = []
    let leaseDuringDispatch: string | undefined
    const dispatcher = createHostedDispatcher({
      env: baseEnv,
      clock,
      log: () => {},
      logError: () => {},
      repoLease: async () => leaseStore,
      syncPlacement: async (repo) => {
        synced.push(repo)
      },
      openProjectRegistry: async () => ({
        list: async () => {
          listCalls += 1
          return []
        },
        has: async (repo) => repo === ONE || repo === TWO,
      }),
      openDispatcherCredentials: async () => ({
        issue: issueDispatcherCredentialAdapter,
        deleteDispatcherCredential: async (_repo, id) => {
          deleted.push(id)
          return 1
        },
        pruneDispatcherCredentials: async () => 0,
        close: async () => {},
      }),
      dispatch: async (opts) => {
        calls.push(opts)
        leaseDuringDispatch = (await leaseStore.getRepo(ONE))?.lease?.holder
        // Same-holder claim succeeds, matching the real kernel.
        expect(await leaseStore.claimRepoLease(ONE, opts.kernelRunId!, 90_000)).toBe(true)
      },
    })

    // Brand-new repo: no prior repo_streams row exists in leaseStore yet.
    expect(await leaseStore.getRepo(ONE)).toBeNull()
    const summary = await dispatcher.tick(
      'inv_single',
      {},
      { repository: 'git@github.com:acme/one.git' },
    )
    expect(listCalls).toBe(0)
    expect(synced).toEqual([ONE])
    expect(calls).toHaveLength(1)
    expect(calls[0]!.repository).toBe(ONE)
    expect(calls[0]!.deadlineAt).toBe(at.getTime() + 210_000)
    expect(calls[0]!.env?.AB_STORE).toBe('https://hosted.example.test')
    expect(leaseDuringDispatch).toBe(calls[0]!.kernelRunId)
    expect(deleted).toHaveLength(1)
    expect(summary.repositories).toEqual([
      { repository: ONE, outcome: 'ticked', runId: calls[0]!.kernelRunId },
    ])
    // Lease is released in finally.
    expect((await leaseStore.getRepo(ONE))?.lease).toBeUndefined()
  })

  test('skips unregistered or unselected repositories with reason not-served and zero side effects', async () => {
    const leaseStore = new MemoryBuildStore({ clock })
    let credOpens = 0
    let dispatches = 0
    const dispatcher = createHostedDispatcher({
      env: { ...baseEnv, AB_DISPATCHER_REPOSITORIES: ONE },
      clock,
      log: () => {},
      logError: () => {},
      repoLease: async () => leaseStore,
      openProjectRegistry: async () => testProjects([ONE, TWO]),
      openDispatcherCredentials: async () => {
        credOpens += 1
        return openDispatcherCredentials()
      },
      dispatch: async () => {
        dispatches += 1
      },
    })

    const unselected = await dispatcher.tick('inv_unselected', {}, { repository: TWO })
    const unregistered = await dispatcher.tick(
      'inv_unreg',
      {},
      { repository: 'https://github.com/acme/unknown' },
    )
    expect(unselected.repositories).toEqual([
      { repository: TWO, outcome: 'skipped', reason: 'not-served' },
    ])
    expect(unregistered.repositories).toEqual([
      { repository: 'https://github.com/acme/unknown', outcome: 'skipped', reason: 'not-served' },
    ])
    expect(credOpens).toBe(0)
    expect(dispatches).toBe(0)
    expect(await leaseStore.getRepo(TWO)).toBeNull()
  })

  test('quietly skips when a live peer holds the lease (including racing between endpoint check and pre-claim) and claims an expired lease', async () => {
    let now = at.getTime()
    const advancingClock = () => new Date(now)
    const leaseStore = new MemoryBuildStore({ clock: advancingClock })
    await leaseStore.ensureRepo(ONE)
    await leaseStore.claimRepoLease(ONE, 'peer-live', 60_000)

    let placementSyncs = 0
    let credOpens = 0
    let dispatches = 0
    const dispatcher = createHostedDispatcher({
      env: { ...baseEnv, AB_DISPATCHER_REPOSITORIES: ONE },
      clock: advancingClock,
      log: () => {},
      logError: () => {},
      repoLease: async () => leaseStore,
      syncPlacement: async () => {
        placementSyncs += 1
      },
      openProjectRegistry: async () => testProjects([ONE]),
      openDispatcherCredentials: async () => {
        credOpens += 1
        return openDispatcherCredentials()
      },
      dispatch: async () => {
        dispatches += 1
      },
    })

    const liveSkip = await dispatcher.tick('inv_held', {}, { repository: ONE })
    expect(liveSkip.repositories).toEqual([
      { repository: ONE, outcome: 'skipped', reason: 'lease-held', runId: expect.any(String) },
    ])
    expect(placementSyncs).toBe(0)
    expect(credOpens).toBe(0)
    expect(dispatches).toBe(0)
    expect(await leaseStore.getRepoEvents(ONE)).toEqual([])

    // Competing claim racing inside projects.has (after webhook endpoint read a
    // free lease and before single-repo pre-claim): quiet skip, zero journal writes.
    await leaseStore.releaseRepoLease(ONE, 'peer-live')
    const racingDispatcher = createHostedDispatcher({
      env: { ...baseEnv, AB_DISPATCHER_REPOSITORIES: ONE },
      clock: advancingClock,
      log: () => {},
      logError: () => {},
      repoLease: async () => leaseStore,
      syncPlacement: async () => {
        placementSyncs += 1
      },
      openProjectRegistry: async () => ({
        list: async () => [],
        has: async (repo) => {
          await leaseStore.claimRepoLease(repo, 'racing-peer', 60_000)
          return repo === ONE
        },
      }),
      openDispatcherCredentials: async () => {
        credOpens += 1
        return openDispatcherCredentials()
      },
      dispatch: async () => {
        dispatches += 1
      },
    })
    const raceSkip = await racingDispatcher.tick('inv_race', {}, { repository: ONE })
    expect(raceSkip.repositories).toEqual([
      { repository: ONE, outcome: 'skipped', reason: 'lease-held', runId: expect.any(String) },
    ])
    expect(placementSyncs).toBe(0)
    expect(credOpens).toBe(0)
    expect(dispatches).toBe(0)
    expect(await leaseStore.getRepoEvents(ONE)).toEqual([])

    // Once the peer's lease expires, single-repository mode claims it and runs.
    now += 61_000
    const afterExpiry = await dispatcher.tick('inv_after_expiry', {}, { repository: ONE })
    expect(afterExpiry.repositories).toEqual([
      { repository: ONE, outcome: 'ticked', runId: expect.any(String) },
    ])
    expect(placementSyncs).toBe(1)
    expect(dispatches).toBe(1)
    expect((await leaseStore.getRepo(ONE))?.lease).toBeUndefined()
  })

  test('bootstrap heartbeat keeps the pre-claimed lease alive past 60 s during slow setup and stops/releases on failure', async () => {
    let now = at.getTime()
    const advancingClock = () => new Date(now)
    const leaseStore = new MemoryBuildStore({ clock: advancingClock })
    const timers = new ManualTimers()
    let releaseSetup!: () => void
    const setupBarrier = new Promise<void>((resolve) => {
      releaseSetup = resolve
    })
    let placementStarted = false

    const dispatcher = createHostedDispatcher({
      env: { ...baseEnv, AB_DISPATCHER_REPOSITORIES: ONE },
      clock: advancingClock,
      timers,
      log: () => {},
      logError: () => {},
      repoLease: async () => leaseStore,
      openProjectRegistry: async () => testProjects([ONE]),
      syncPlacement: async () => {
        placementStarted = true
        await setupBarrier
      },
      dispatch: async () => {},
    })

    const running = dispatcher.tick('inv_hb', {}, { repository: ONE })
    await pumpUntil(() => placementStarted)

    // Advance past the 60 s bootstrap TTL in 20 s heartbeat steps.
    for (let step = 0; step < 4; step++) {
      now += 20_000
      expect(timers.fire(20_000)).toBe(1)
      await new Promise<void>((resolve) => setTimeout(resolve, 0))
    }
    // 80 s elapsed, yet the 20 s heartbeat kept the lease alive so a peer is refused.
    expect(await leaseStore.claimRepoLease(ONE, 'interloper', 60_000)).toBe(false)

    releaseSetup()
    expect((await running).repositories[0]?.outcome).toBe('ticked')
    expect((await leaseStore.getRepo(ONE))?.lease).toBeUndefined()
    // No lingering 20 s heartbeat timer after completion.
    expect([...timers.pending.values()].filter((t) => t.ms === 20_000)).toHaveLength(0)

    // Placement failure releases the lease and stops the heartbeat.
    const placementFailTimers = new ManualTimers()
    const placementFail = createHostedDispatcher({
      env: { ...baseEnv, AB_DISPATCHER_REPOSITORIES: ONE },
      clock: advancingClock,
      timers: placementFailTimers,
      log: () => {},
      logError: () => {},
      repoLease: async () => leaseStore,
      openProjectRegistry: async () => testProjects([ONE]),
      syncPlacement: async () => {
        throw new Error('placement boom')
      },
      dispatch: async () => {},
    })
    const pf = await placementFail.tick('inv_pf', {}, { repository: ONE })
    expect(pf.repositories[0]?.outcome).toBe('failed')
    expect((await leaseStore.getRepo(ONE))?.lease).toBeUndefined()
    expect([...placementFailTimers.pending.values()].filter((t) => t.ms === 20_000)).toHaveLength(0)

    // Secrets failure also releases the lease and stops the heartbeat.
    const secretsFailTimers = new ManualTimers()
    const secretsFail = createHostedDispatcher({
      env: { ...baseEnv, AB_DISPATCHER_REPOSITORIES: ONE },
      clock: advancingClock,
      timers: secretsFailTimers,
      log: () => {},
      logError: () => {},
      repoLease: async () => leaseStore,
      openProjectRegistry: async () => testProjects([ONE]),
      openSecrets: async () => {
        throw new Error('secrets boom')
      },
      dispatch: async () => {},
    })
    const sf = await secretsFail.tick('inv_sf', {}, { repository: ONE })
    expect(sf.repositories[0]?.outcome).toBe('failed')
    expect((await leaseStore.getRepo(ONE))?.lease).toBeUndefined()
    expect([...secretsFailTimers.pending.values()].filter((t) => t.ms === 20_000)).toHaveLength(0)
  })

  test('work deadline during pre-claim open, ensureRepo, or in-flight claim leaves no orphan lease', async () => {
    const WORK_MS = 210_000
    const FINAL_MS = 240_000
    function later<T>() {
      let resolve!: (value: T) => void
      const promise = new Promise<T>((done) => {
        resolve = done
      })
      return { promise, resolve }
    }

    // 1. Deadline hits while repoLease opener is pending: releasing opener later never claims a lease.
    {
      const leaseStore = new MemoryBuildStore({ clock })
      const timers = new ManualTimers()
      const opening = later<MemoryBuildStore>()
      let opened = false
      let dispatched = 0
      const dispatcher = createHostedDispatcher({
        env: { ...baseEnv, AB_DISPATCHER_REPOSITORIES: ONE },
        clock,
        timers,
        log: () => {},
        logError: () => {},
        openProjectRegistry: async () => testProjects([ONE]),
        repoLease: () => {
          opened = true
          return opening.promise
        },
        dispatch: async () => {
          dispatched += 1
        },
      })
      const pending = dispatcher.tick('inv_open_timeout', {}, { repository: ONE })
      await pumpUntil(() => opened)
      timers.fire(WORK_MS)
      const summary = await pending
      expect(summary.repositories).toEqual([
        { repository: ONE, outcome: 'skipped', runId: expect.any(String) },
      ])
      opening.resolve(leaseStore)
      await new Promise<void>((resolve) => setTimeout(resolve, 0))
      expect(await leaseStore.getRepo(ONE)).toBeNull()
      expect(dispatched).toBe(0)
    }

    // 2. Deadline hits while ensureRepo is pending: releasing ensureRepo later never starts claimRepoLease.
    {
      const leaseStore = new MemoryBuildStore({ clock })
      const timers = new ManualTimers()
      const ensuring = later<void>()
      let ensureStarted = false
      let claimCalls = 0
      const wrapped = {
        ensureRepo: async (repo: string) => {
          ensureStarted = true
          await ensuring.promise
          return leaseStore.ensureRepo(repo)
        },
        claimRepoLease: async (repo: string, holder: string, ttlMs: number) => {
          claimCalls += 1
          return leaseStore.claimRepoLease(repo, holder, ttlMs)
        },
        heartbeatRepo: leaseStore.heartbeatRepo.bind(leaseStore),
        releaseRepoLease: leaseStore.releaseRepoLease.bind(leaseStore),
      }
      const dispatcher = createHostedDispatcher({
        env: { ...baseEnv, AB_DISPATCHER_REPOSITORIES: ONE },
        clock,
        timers,
        log: () => {},
        logError: () => {},
        openProjectRegistry: async () => testProjects([ONE]),
        repoLease: async () => wrapped,
        dispatch: async () => {},
      })
      const pending = dispatcher.tick('inv_ensure_timeout', {}, { repository: ONE })
      await pumpUntil(() => ensureStarted)
      timers.fire(WORK_MS)
      const summary = await pending
      expect(summary.repositories).toEqual([
        { repository: ONE, outcome: 'skipped', runId: expect.any(String) },
      ])
      ensuring.resolve()
      await new Promise<void>((resolve) => setTimeout(resolve, 0))
      expect(claimCalls).toBe(0)
      expect((await leaseStore.getRepo(ONE))?.lease).toBeUndefined()
    }

    // 3. Deadline hits while claimRepoLease is in flight and resolves true within cleanup grace:
    // cleanup waits for the claim to settle and then releases the exact holder.
    {
      const leaseStore = new MemoryBuildStore({ clock })
      const timers = new ManualTimers()
      const claiming = later<void>()
      let claimStarted = false
      let releaseCalls = 0
      const wrapped = {
        ensureRepo: leaseStore.ensureRepo.bind(leaseStore),
        claimRepoLease: async (repo: string, holder: string, ttlMs: number) => {
          claimStarted = true
          await claiming.promise
          return leaseStore.claimRepoLease(repo, holder, ttlMs)
        },
        heartbeatRepo: leaseStore.heartbeatRepo.bind(leaseStore),
        releaseRepoLease: async (repo: string, holder: string) => {
          releaseCalls += 1
          return leaseStore.releaseRepoLease(repo, holder)
        },
      }
      const dispatcher = createHostedDispatcher({
        env: { ...baseEnv, AB_DISPATCHER_REPOSITORIES: ONE },
        clock,
        timers,
        log: () => {},
        logError: () => {},
        openProjectRegistry: async () => testProjects([ONE]),
        repoLease: async () => wrapped,
        dispatch: async () => {},
      })
      const pending = dispatcher.tick('inv_claim_late', {}, { repository: ONE })
      await pumpUntil(() => claimStarted)
      timers.fire(WORK_MS)
      // Cleanup waits for the pending claim; release has not raced ahead of it.
      await new Promise<void>((resolve) => setTimeout(resolve, 0))
      expect(releaseCalls).toBe(0)
      claiming.resolve()
      const summary = await pending
      expect(summary.repositories).toEqual([
        { repository: ONE, outcome: 'skipped', runId: expect.any(String) },
      ])
      expect(releaseCalls).toBe(1)
      expect((await leaseStore.getRepo(ONE))?.lease).toBeUndefined()
    }

    // 4. Deadline hits and claimRepoLease outlives cleanup grace: reports the error
    // and still compensates by releasing the exact holder if it resolves later.
    {
      const leaseStore = new MemoryBuildStore({ clock })
      const timers = new ManualTimers()
      const claiming = later<void>()
      let claimStarted = false
      let releaseCalls = 0
      const wrapped = {
        ensureRepo: leaseStore.ensureRepo.bind(leaseStore),
        claimRepoLease: async (repo: string, holder: string, ttlMs: number) => {
          claimStarted = true
          await claiming.promise
          return leaseStore.claimRepoLease(repo, holder, ttlMs)
        },
        heartbeatRepo: leaseStore.heartbeatRepo.bind(leaseStore),
        releaseRepoLease: async (repo: string, holder: string) => {
          releaseCalls += 1
          return leaseStore.releaseRepoLease(repo, holder)
        },
      }
      const dispatcher = createHostedDispatcher({
        env: { ...baseEnv, AB_DISPATCHER_REPOSITORIES: ONE },
        clock,
        timers,
        log: () => {},
        logError: () => {},
        openProjectRegistry: async () => testProjects([ONE]),
        repoLease: async () => wrapped,
        dispatch: async () => {},
      })
      const pending = dispatcher.tick('inv_claim_grace_timeout', {}, { repository: ONE })
      await pumpUntil(() => claimStarted)
      timers.fire(WORK_MS)
      await pumpUntil(
        () => [...timers.pending.values()].filter((timer) => timer.ms === FINAL_MS).length === 2,
      )
      timers.fire(FINAL_MS)
      const summary = await pending
      expect(summary.repositories).toEqual([
        {
          repository: ONE,
          outcome: 'skipped',
          runId: expect.any(String),
          error: 'repository lease claim did not settle before the invocation deadline',
        },
      ])
      claiming.resolve()
      await pumpUntil(() => releaseCalls === 1)
      expect((await leaseStore.getRepo(ONE))?.lease).toBeUndefined()
    }
  })

  test('endpoint handles ?repository= auth, validation, 202 background seam, 200 inline, and logged background errors', async () => {
    const leaseStore = new MemoryBuildStore({ clock })
    let registryOpened = 0
    const dispatched: string[] = []
    const errors: string[] = []
    const ep = createDispatcherEndpoint({
      env: baseEnv,
      clock,
      log: () => {},
      logError: (line) => errors.push(line),
      repoLease: async () => leaseStore,
      openProjectRegistry: async () => {
        registryOpened += 1
        return testProjects([ONE, TWO])
      },
      dispatch: async (opts) => {
        dispatched.push(opts.repository!)
      },
    })

    // Unauthorized: 401 and opens nothing.
    const unauth = await ep.fetch(
      new Request(`https://hosted.example.test/api/dispatch?repository=${encodeURIComponent(ONE)}`),
    )
    expect(unauth.status).toBe(401)
    expect(registryOpened).toBe(0)

    // Blank or malformed repository: 400 invalid-repository, opens nothing.
    for (const bad of ['', 'file:///etc/passwd']) {
      const res = await ep.fetch(
        new Request(
          `https://hosted.example.test/api/dispatch?repository=${encodeURIComponent(bad)}`,
          { headers: { authorization: 'Bearer cron-secret' } },
        ),
      )
      expect(res.status).toBe(400)
      expect(await res.json()).toMatchObject({ kind: 'invalid-repository' })
    }
    expect(registryOpened).toBe(0)

    // With background seam: 202 accepted, work promise resolves to summary.
    const bg: Promise<unknown>[] = []
    const accepted = await ep.fetch(
      new Request(
        `https://hosted.example.test/api/dispatch?repository=${encodeURIComponent(ONE)}`,
        {
          headers: {
            authorization: 'Bearer cron-secret',
            'user-agent': 'autobuild-webhook-trigger',
          },
        },
      ),
      { background: (work) => bg.push(work) },
    )
    expect(accepted.status).toBe(202)
    expect(accepted.headers.get('cache-control')).toBe('private, no-store')
    expect(await accepted.json()).toEqual({ ok: true, accepted: true, repository: ONE })
    expect(bg).toHaveLength(1)
    const bgSummary = await bg[0]
    expect(bgSummary).toMatchObject({
      repositories: [{ repository: ONE, outcome: 'ticked', runId: expect.any(String) }],
    })
    expect(dispatched).toEqual([ONE])

    // Without background seam: 200 summary inline.
    const inline = await ep.fetch(
      new Request(
        `https://hosted.example.test/api/dispatch?repository=${encodeURIComponent(TWO)}`,
        {
          headers: { authorization: 'Bearer cron-secret' },
        },
      ),
    )
    expect(inline.status).toBe(200)
    expect(await inline.json()).toMatchObject({
      ok: true,
      repositories: [{ repository: TWO, outcome: 'ticked', runId: expect.any(String) }],
    })
    expect(dispatched).toEqual([ONE, TWO])

    // A rejected tick under background is logged at error level and never unhandled.
    const badEnvErrors: string[] = []
    const badEp = createDispatcherEndpoint({
      env: { ...baseEnv, AB_DISPATCHER_ORIGIN: undefined },
      clock,
      log: () => {},
      logError: (line) => badEnvErrors.push(line),
    })
    const badBg: Promise<unknown>[] = []
    const badRes = await badEp.fetch(
      new Request(
        `https://hosted.example.test/api/dispatch?repository=${encodeURIComponent(ONE)}`,
        {
          headers: { authorization: 'Bearer cron-secret' },
        },
      ),
      { background: (work) => badBg.push(work) },
    )
    expect(badRes.status).toBe(202)
    expect(await badBg[0]).toBeUndefined()
    expect(badEnvErrors.join('\n')).toContain('AB_DISPATCHER_ORIGIN')
  })
})

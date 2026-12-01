import { temporaryDirectories as ownTempDirectories } from '../../testing/temp-directories'
/** TicketSource selection and construction tests. */
import { afterEach, beforeEach, describe, expect, test } from 'bun:test'
import { readdir, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import type { TicketSource } from '../types'
import type { PluginFactoryContext } from '../../plugins/manifest'
import { PluginRegistry } from '../../plugins/registry'
import { describeTicketSourceContract } from './contract'
import { createTicketSource, githubCoordinates } from './create'
import { GitHubTicketSource } from './github'
import { FakeTicketSource } from './fake'
import { FileTicketSource } from './file'
import { LinearTicketSource } from './linear'
import { HostedTicketSource } from './remote'
import { ForgeCredentialMissing } from '../forge-failure'

const mkdtemp = ownTempDirectories(afterEach)

const LINEAR_CONFIG = {
  source: 'linear' as const,
  teamKey: 'ENG',
  readyState: 'Todo',
}
const FILE_CONFIG = { source: 'file' as const, readyState: 'ready' }
const ENV = { LINEAR_API_KEY: 'lin_api_abc' }
const REPO = '/repo'

describe('createTicketSource — hosted', () => {
  const config = { source: 'hosted', teamKey: 'ENG', readyState: 'Ready' }

  test('constructs from the shared service URL and operator token', async () => {
    const original = globalThis.fetch
    globalThis.fetch = (async () => Response.json({ ok: true })) as unknown as typeof fetch
    try {
      const source = await createTicketSource(
        config,
        { AB_STORE: 'https://store.example/', AB_TOKEN: 'operator-token' },
        REPO,
      )
      expect(source).toBeInstanceOf(HostedTicketSource)
      expect(source.name).toBe('hosted')
    } finally {
      globalThis.fetch = original
    }
  })

  test('every hosted source leaves the factory with a settled targeting decision', async () => {
    const env = { AB_STORE: 'https://store.example/', AB_TOKEN: 'operator-token' }
    const echo = { 'x-autobuild-ticket-targeting': '1' }
    const original = globalThis.fetch
    const calls: string[] = []
    const answer = (respond: (url: string) => Response) => {
      globalThis.fetch = (async (url: string | URL | Request) => {
        calls.push(new URL(String(url)).pathname)
        return respond(String(url))
      }) as unknown as typeof fetch
    }
    try {
      // The policy sync settles it: no probe.
      answer(() => Response.json({ ok: true }, { headers: echo }))
      const synced = await createTicketSource(config, env, REPO)
      expect(calls).toEqual(['/tickets/policy'])
      expect(synced.listTargeting).toBeDefined()
      // A delegated phase skips the sync and spends exactly one probe.
      calls.length = 0
      answer(() => Response.json({ tickets: [], diagnostics: [] }, { headers: echo }))
      const current = await createTicketSource(config, { ...env, AB_PHASE: 'implement' }, REPO)
      expect(calls).toEqual(['/tickets/list-targeting'])
      expect(current.listTargeting).toBeDefined()
      calls.length = 0
      answer(() => Response.json({ error: 'no route', kind: 'not-found' }, { status: 404 }))
      const older = await createTicketSource(config, { ...env, AB_PHASE: 'implement' }, REPO)
      expect(calls).toEqual(['/tickets/list-targeting'])
      expect(older.listTargeting).toBeUndefined()
      // An inconclusive probe yields no source at all.
      answer(() => new Response('bad gateway', { status: 502 }))
      await expect(
        createTicketSource(config, { ...env, AB_PHASE: 'implement' }, REPO),
      ).rejects.toThrow('could not negotiate targeted listing')
    } finally {
      globalThis.fetch = original
    }
  })

  test('the dispatcher seam defers policy sync and negotiation to its preparation', async () => {
    const env = { AB_STORE: 'https://store.example/', AB_TOKEN: 'operator-token' }
    const original = globalThis.fetch
    const calls: string[] = []
    globalThis.fetch = (async (url: string | URL | Request) => {
      calls.push(new URL(String(url)).pathname)
      return Response.json({ ok: true })
    }) as unknown as typeof fetch
    try {
      let prepare: (() => Promise<void>) | undefined
      const source = await createTicketSource(config, env, REPO, undefined, undefined, {
        deferPreparation: (work) => {
          prepare = work
        },
      })
      expect(source.name).toBe('hosted')
      expect(calls).toEqual([])
      await prepare!()
      // An ok policy answer without the echo settles targeting: no probe.
      expect(calls).toEqual(['/tickets/policy'])
    } finally {
      globalThis.fetch = original
    }
  })

  test('requires an HTTP(S) service, token, and team', async () => {
    await expect(createTicketSource(config, {}, REPO)).rejects.toThrow('AB_STORE')
    await expect(
      createTicketSource(config, { AB_STORE: '/local/store', AB_TOKEN: 'token' }, REPO),
    ).rejects.toThrow('[tickets] url')
    await expect(
      createTicketSource(config, { AB_STORE: 'https://store.example' }, REPO),
    ).rejects.toThrow('AB_TOKEN')
    await expect(
      createTicketSource(
        { source: 'hosted', readyState: 'Ready' },
        { AB_STORE: 'https://store.example', AB_TOKEN: 'token' },
        REPO,
      ),
    ).rejects.toThrow('teamKey')
  })
})

describe('createTicketSource — github', () => {
  const config = { source: 'github', readyState: 'ready' }

  test('takes coordinates from AB_REPOSITORY and keeps validators under the state root', async () => {
    const root = await mkdtemp(join(tmpdir(), 'ab-create-github-'))
    const source = await createTicketSource(
      config,
      { AB_REPOSITORY: 'https://github.com/acme/widgets.git', GITHUB_TOKEN: 'token' },
      REPO,
      root,
    )
    expect(source).toBeInstanceOf(GitHubTicketSource)
    expect(source.name).toBe('github')
  })

  test('constructs with readyAssignee, which github declares', async () => {
    const source = await createTicketSource(
      { ...config, readyAssignee: 'me' },
      { AB_REPOSITORY: 'acme/widgets', GITHUB_TOKEN: 'token' },
      REPO,
    )
    expect(source.readyAssignee).toBe(true)
  })

  test('a guest-marked environment refuses anonymous issue reads; an unmarked one keeps sending', async () => {
    // No gh on PATH and no token: the credential lookup is a miss.
    const empty = await mkdtemp(join(tmpdir(), 'ab-create-github-nogh-'))
    const path = process.env.PATH
    const fetchBefore = globalThis.fetch
    const requests: string[] = []
    process.env.PATH = empty
    globalThis.fetch = (async (url: string | URL | Request) => {
      requests.push(String(url))
      return Response.json({ message: 'Not Found' }, { status: 404 })
    }) as unknown as typeof fetch
    try {
      const guest = await createTicketSource(
        config,
        { AB_REPOSITORY: 'acme/widgets', AB_GITHUB_REQUIRE_CREDENTIAL: '1' },
        REPO,
      )
      const refused = (await guest.get('1').catch((caught: unknown) => caught)) as Error
      expect(refused.message).toContain('remote guest process: GitHub API request refused')
      expect(refused.cause).toBeInstanceOf(ForgeCredentialMissing)
      expect(requests).toEqual([])
      const operator = await createTicketSource(config, { AB_REPOSITORY: 'acme/widgets' }, REPO)
      await operator.get('1').catch(() => undefined)
      expect(requests.length).toBeGreaterThan(0)
    } finally {
      process.env.PATH = path
      globalThis.fetch = fetchBefore
    }
  })

  test('refuses an origin that is not on github.com', async () => {
    await expect(
      createTicketSource(config, { AB_REPOSITORY: 'https://gitlab.com/acme/widgets' }, REPO),
    ).rejects.toThrow(
      '[tickets].source = "github" needs an origin on github.com; origin is https://gitlab.com/acme/widgets',
    )
  })

  test('github coordinates accept slugs, https and ssh spellings only on github.com', () => {
    expect(githubCoordinates('acme/widgets')).toEqual({ owner: 'acme', name: 'widgets' })
    expect(githubCoordinates('git@github.com:acme/widgets.git')).toEqual({
      owner: 'acme',
      name: 'widgets',
    })
    expect(githubCoordinates('https://GitHub.com/acme/widgets')).toEqual({
      owner: 'acme',
      name: 'widgets',
    })
    expect(githubCoordinates('https://ghe.example.com/acme/widgets')).toBeNull()
    expect(githubCoordinates('/srv/git/widgets')).toBeNull()
  })
})

describe('createTicketSource — linear', () => {
  test('constructs a LinearTicketSource from config and env', async () => {
    const source = await createTicketSource({ ...LINEAR_CONFIG, claimedState: 'Doing' }, ENV, REPO)
    expect(source).toBeInstanceOf(LinearTicketSource)
    expect(source.name).toBe('linear')
  })

  test('missing or empty LINEAR_API_KEY errors naming the variable', async () => {
    await expect(createTicketSource(LINEAR_CONFIG, {}, REPO)).rejects.toThrow(
      /LINEAR_API_KEY is not set/,
    )
    await expect(createTicketSource(LINEAR_CONFIG, { LINEAR_API_KEY: '' }, REPO)).rejects.toThrow(
      /LINEAR_API_KEY is not set/,
    )
    await expect(createTicketSource(LINEAR_CONFIG, {}, REPO)).rejects.toThrow(
      /Linear personal API key.*\[tickets\]\.source = "linear"/,
    )
  })

  test('missing teamKey errors even with a key set', async () => {
    await expect(
      createTicketSource({ source: 'linear', readyState: 'Todo' }, ENV, REPO),
    ).rejects.toThrow(/requires teamKey/)
  })
})

describe('createTicketSource — file', () => {
  let repo: string

  beforeEach(async () => {
    repo = await mkdtemp(join(tmpdir(), 'ab-create-repo-'))
  })

  afterEach(async () => {
    await rm(repo, { recursive: true, force: true })
  })

  test('constructs a FileTicketSource, no LINEAR_API_KEY needed', async () => {
    const source = await createTicketSource({ ...FILE_CONFIG, dir: 'tickets' }, {}, repo)
    expect(source).toBeInstanceOf(FileTicketSource)
    expect(source.name).toBe('file')
  })

  test('no dir defaults beneath repo state and gitignores itself', async () => {
    const source = await createTicketSource(FILE_CONFIG, {}, repo)
    await source.create({ title: 'T', body: 'b' })
    expect(await readdir(join(repo, '.autobuild', 'tickets', 'triage'))).toEqual(['file-1.md'])
    expect(await readdir(join(repo, '.autobuild', 'tickets'))).toContain('.gitignore')
  })

  test('a selected local state root relocates a default tracker', async () => {
    const stateRoot = join(repo, 'alternate-state')
    const source = await createTicketSource(FILE_CONFIG, {}, repo, stateRoot)
    await source.create({ title: 'T', body: 'b' })
    expect(await readdir(join(stateRoot, 'tickets', 'triage'))).toEqual(['file-1.md'])
  })

  test('an explicit relative dir resolves against the repo and is not gitignored', async () => {
    const source = await createTicketSource({ ...FILE_CONFIG, dir: 'tickets' }, {}, repo)
    await source.create({ title: 'T', body: 'b' })
    expect(await readdir(join(repo, 'tickets', 'triage'))).toEqual(['file-1.md'])
    expect(await readdir(join(repo, 'tickets'))).not.toContain('.gitignore')
  })

  test('an absolute dir is used as given', async () => {
    const dir = join(repo, 'elsewhere')
    const source = await createTicketSource({ ...FILE_CONFIG, dir }, {}, repo)
    await source.create({ title: 'T', body: 'b' })
    expect(await readdir(join(dir, 'triage'))).toEqual(['file-1.md'])
  })

  test('createState flows through to created tickets', async () => {
    const source = await createTicketSource(
      { ...FILE_CONFIG, dir: 'tickets', createState: 'Ready' },
      {},
      repo,
    )
    expect((await source.create({ title: 'T', body: 'b' })).state).toBe('ready')
  })
})

function pluginRegistry(
  factory: (context: PluginFactoryContext) => TicketSource | Promise<TicketSource>,
  requiredEnv?: string[],
): PluginRegistry {
  const registry = new PluginRegistry()
  registry.register({
    name: 'acme-tracker',
    apiVersion: '^1.0.0',
    ticketSources: {
      jira: requiredEnv === undefined ? factory : { factory, requiredEnv },
    },
  })
  return registry
}

describe('createTicketSource — plugin', () => {
  test('passes full context to an async registered factory', async () => {
    const contexts: unknown[] = []
    const expected = new FakeTicketSource()
    const registry = pluginRegistry(async (context) => {
      contexts.push(context)
      return expected
    })
    const config = {
      source: 'jira',
      readyState: 'Open',
      claimedState: 'Doing',
      createState: 'Triage',
      backlogState: 'Icebox',
      rejectedState: "Won't do",
      teamKey: 'APP',
      dir: 'adapter-option',
    }
    const env = { JIRA_TOKEN: 'secret' }
    const source = await createTicketSource(config, env, './repo', undefined, registry)

    expect(source.name).toBe(expected.name)
    expect(await source.listReady({})).toEqual(await expected.listReady({}))
    expect(contexts).toEqual([
      {
        config,
        env,
        repoRoot: resolve('./repo'),
        fetch: globalThis.fetch,
        invocationSignal: expect.any(Function),
      },
    ])
  })

  test('rejects every missing or empty declared credential before invocation', async () => {
    let invoked = false
    const registry = pluginRegistry(() => {
      invoked = true
      return new FakeTicketSource()
    }, ['JIRA_TOKEN', 'JIRA_SITE'])

    await expect(
      createTicketSource(
        { source: 'jira', readyState: 'Open' },
        { JIRA_TOKEN: '', JIRA_SITE: undefined },
        REPO,
        undefined,
        registry,
      ),
    ).rejects.toThrow(/jira.*acme-tracker.*JIRA_TOKEN.*JIRA_SITE/)
    expect(invoked).toBe(false)
  })

  test('unknown names list builtins and loaded plugin sources', async () => {
    const registry = pluginRegistry(() => new FakeTicketSource())
    await expect(
      createTicketSource({ source: 'missing', readyState: 'Open' }, {}, REPO, undefined, registry),
    ).rejects.toThrow(/unknown ticket source "missing".*file, github, hosted, jira, linear/)
  })

  test('readyAssignee needs the constructed source to declare the capability', async () => {
    const config = { source: 'jira', readyState: 'Open', readyAssignee: 'me' }
    await expect(
      createTicketSource(
        config,
        {},
        REPO,
        undefined,
        pluginRegistry(() => new FakeTicketSource()),
      ),
    ).rejects.toThrow(
      'ticket source "jira" from plugin "acme-tracker" cannot filter ready tickets by assignee',
    )
    const capable = new FakeTicketSource()
    Object.defineProperty(capable, 'readyAssignee', { value: true })
    const source = await createTicketSource(
      config,
      {},
      REPO,
      undefined,
      pluginRegistry(() => capable),
    )
    // The facade forwards the declaration.
    expect(source.readyAssignee).toBe(true)
  })

  test('factory failures retain cause and identify source ownership', async () => {
    const cause = new Error('transport setup exploded')
    const registry = pluginRegistry(() => Promise.reject(cause))
    try {
      await createTicketSource(
        { source: 'jira', readyState: 'Open' },
        {},
        REPO,
        undefined,
        registry,
      )
      throw new Error('expected construction to fail')
    } catch (error) {
      expect((error as Error).message).toMatch(/jira.*acme-tracker.*transport setup exploded/)
      expect((error as Error).cause).toBe(cause)
    }
  })
})

describeTicketSourceContract('plugin-selected FakeTicketSource', async () => {
  const registry = pluginRegistry(
    () => new FakeTicketSource([], { createState: 'Triage', doneState: 'Done' }),
  )
  return {
    source: await createTicketSource(
      { source: 'jira', readyState: 'Ready' },
      {},
      REPO,
      undefined,
      registry,
    ),
    states: { ready: 'Ready', claimed: 'Doing', completed: 'Done' },
    editableLabel: 'contract-editable',
  }
})

describeTicketSourceContract('frozen object-literal plugin', async () => {
  const fake = new FakeTicketSource([], { createState: 'Triage', doneState: 'Done' })
  const plugin: TicketSource = Object.freeze({
    name: fake.name,
    requestedIds: fake.requestedIds,
    async get(this: TicketSource, id: string) {
      expect(this).toBe(plugin)
      return fake.get(id)
    },
    async listReady(this: TicketSource, criteria: Parameters<TicketSource['listReady']>[0]) {
      expect(this).toBe(plugin)
      return fake.listReady(criteria)
    },
    create: fake.create.bind(fake),
    update: fake.update.bind(fake),
    claim: fake.claim.bind(fake),
    comment: fake.comment.bind(fake),
    transition: fake.transition.bind(fake),
    addBlocker: fake.addBlocker.bind(fake),
    removeBlocker: fake.removeBlocker.bind(fake),
    dependencyStates: fake.dependencyStates.bind(fake),
    mutateIfRevision: fake.mutateIfRevision.bind(fake),
  })
  return {
    source: await createTicketSource(
      { source: 'jira', readyState: 'Ready' },
      {},
      REPO,
      undefined,
      pluginRegistry(() => plugin),
    ),
    states: { ready: 'Ready', claimed: 'Doing', completed: 'Done' },
    editableLabel: 'contract-editable',
  }
})

test('independent ticket service uses its own credential and publishes policy before use', async () => {
  const { ProjectCredentials } = await import('../../cli/project-credentials')
  const home = await mkdtemp(join(tmpdir(), 'ab-ticket-credentials-'))
  const env = {
    XDG_CONFIG_HOME: home,
    AB_STORE: 'https://builds.test',
    AB_TOKEN: 'wrong-build-token',
  }
  const id = 'a'.repeat(32),
    token = `abp_1_${id}_${'b'.repeat(64)}`
  new ProjectCredentials(env).save({ service: 'https://tickets.test', repo: REPO, id, token })
  const calls: Array<{ url: string; token: string | null; body: unknown }> = []
  const original = globalThis.fetch
  globalThis.fetch = (async (url: string | URL | Request, init?: RequestInit) => {
    calls.push({
      url: String(url),
      token: new Headers(init?.headers).get('authorization'),
      body: JSON.parse(String(init?.body)),
    })
    return Response.json({ ok: true })
  }) as unknown as typeof fetch
  try {
    await createTicketSource(
      { source: 'hosted', url: 'https://tickets.test', teamKey: 'ENG', readyState: 'ready' },
      env,
      REPO,
    )
    expect(calls).toHaveLength(1)
    expect(calls[0]?.url).toBe('https://tickets.test/tickets/policy')
    expect(calls[0]?.token).toBe(`Bearer ${token}`)
    expect(JSON.stringify(calls[0]?.body)).not.toContain('wrong-build-token')
    await expect(
      createTicketSource(
        { source: 'hosted', url: 'https://tickets.test', teamKey: 'ENG', readyState: 'ready' },
        { ...env, AB_TICKET_URL: 'https://other.test', AB_TICKET_TOKEN: 'abt_scoped' },
        REPO,
      ),
    ).rejects.toThrow('does not match')
    expect(calls).toHaveLength(1)
    const published = (call: (typeof calls)[number] | undefined) =>
      (call!.body as { input: { tickets: Record<string, unknown> } }).input.tickets
    expect(published(calls[0])).not.toHaveProperty('backlogState')
    expect(published(calls[0])).not.toHaveProperty('rejectedState')
    await createTicketSource(
      {
        source: 'hosted',
        url: 'https://tickets.test',
        teamKey: 'ENG',
        readyState: 'ready',
        backlogState: 'icebox',
        rejectedState: 'rejected',
      },
      env,
      REPO,
    )
    expect(published(calls[1])).toMatchObject({ backlogState: 'icebox', rejectedState: 'rejected' })
  } finally {
    globalThis.fetch = original
    await rm(home, { recursive: true, force: true })
  }
})

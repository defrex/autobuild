/**
 * Source-agnostic `ab ticket` operations (SPEC §8.8): config selects the
 * adapter, secrets come from the process env, and errors are agent feedback
 * (D6) naming what would be accepted.
 */
import { afterEach, beforeEach, describe, expect, test } from 'bun:test'
import { existsSync } from 'node:fs'
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import type { TicketsConfig } from '../config/schema'
import { FakeTicketSource } from '../ports/tickets/fake'
import { FileTicketSource } from '../ports/tickets/file'
import { loadConfig } from '../config/load'
import { buildRegistry } from '../operator/registry'
import { MemoryBuildStore } from '../store/memory'
import { GitHubTicketSource } from '../ports/tickets/github'
import { FakeGitHubIssues } from '../ports/tickets/github-fake'
import type {
  Ticket,
  TicketCreateOptions,
  TicketDraft,
  TicketListing,
  TicketSource,
  TicketUpdate,
} from '../ports/types'
import { runCli } from './main'
import {
  abTicket,
  abTicketBlock,
  abTicketCreate,
  abTicketList,
  abTicketMove,
  abTicketShow,
  abTicketUnblock,
  abTicketUpdate,
  openTicketSource,
  stateRoles,
} from './ticket'

let tmp: string

beforeEach(async () => {
  tmp = await mkdtemp(join(tmpdir(), 'ab-ticket-'))
})

afterEach(async () => {
  await rm(tmp, { recursive: true, force: true })
})

const FILE_TICKETS_TOML = ['[tickets]', 'source = "file"', 'dir = "tickets"', ''].join('\n')

/**
 * `[tickets].readyState` is required, and every normal fixture here goes
 * through `parseConfig`. Inject it into an existing tickets table or prepend a
 * minimal file-source table when the fixture is about another config section.
 */
function withReadyState(toml: string): string {
  if (/(^|\n)\s*readyState\s*=/.test(toml)) return toml
  if (/(^|\n)\[tickets\]/.test(toml)) {
    return toml.replace(/(^|\n)(\[tickets\][^\n]*\n)/, `$1$2readyState = "ready"\n`)
  }
  return `[tickets]\nsource = "file"\nreadyState = "ready"\n${toml}`
}

async function writeRepo(configToml: string): Promise<void> {
  await writeFile(join(tmp, 'autobuild.toml'), withReadyState(configToml))
}

/**
 * A capturing fake: records the draft and config it was constructed from.
 * `known` is the set of ids `dependencyStates` reports as existing — how the
 * blocker-validation tests distinguish a real blocker from a typo.
 */
function fakeFactory(
  created: {
    config?: TicketsConfig
    env?: Record<string, string | undefined>
    targetRepo?: string
    draft?: TicketDraft
    createOptions?: TicketCreateOptions
    update?: { id: string; patch: TicketUpdate }
    blockerAdds?: Array<{ id: string; blockerId: string }>
    blockerRemovals?: Array<{ id: string; blockerId: string }>
  },
  known: string[] = [],
) {
  return (
    config: TicketsConfig,
    env: Record<string, string | undefined>,
    targetRepo: string,
  ): TicketSource => {
    created.config = config
    created.env = env
    created.targetRepo = targetRepo
    return {
      name: 'fake',
      // Declared so label-based priority never rewrites the recorded patch.
      priority: true,
      listReady: () => Promise.resolve({ tickets: [], diagnostics: [] }),
      get: () => Promise.resolve(null),
      claim: () => Promise.resolve(false),
      comment: () => Promise.resolve(),
      transition: () => Promise.resolve(),
      update: (id, patch) => {
        created.update = {
          id,
          patch: {
            ...(patch.title !== undefined ? { title: patch.title } : {}),
            ...(patch.body !== undefined ? { body: patch.body } : {}),
            ...(patch.labels !== undefined ? { labels: [...patch.labels] } : {}),
          },
        }
        return Promise.resolve()
      },
      addBlocker: (id, blockerId) => {
        if (created.blockerAdds === undefined) created.blockerAdds = []
        created.blockerAdds.push({ id, blockerId })
        return Promise.resolve()
      },
      removeBlocker: (id, blockerId) => {
        if (created.blockerRemovals === undefined) created.blockerRemovals = []
        created.blockerRemovals.push({ id, blockerId })
        return Promise.resolve()
      },
      dependencyStates: (ids: string[]) =>
        Promise.resolve(
          ids.map((id) => ({
            id,
            exists: known.includes(id),
            resolved: false,
            blockedBy: [],
          })),
        ),
      create: (draft: TicketDraft, options?: TicketCreateOptions): Promise<Ticket> => {
        created.draft = draft
        created.createOptions = options
        return Promise.resolve({
          revision: 'fixture',
          ref: { source: 'fake', id: 'fake-1', url: 'https://example.test/fake-1' },
          title: draft.title,
          body: draft.body,
          state: 'Triage',
          resolved: false,
          labels: draft.labels ?? [],
          ...(draft.blockedBy !== undefined ? { blockedBy: draft.blockedBy } : {}),
        })
      },
    }
  }
}

describe('plugin-selected ticket commands', () => {
  test('loads plugins before selection and enforces descriptor credentials', async () => {
    await writeFile(
      join(tmp, 'tickets-plugin.ts'),
      `
        const ticket = {
          ref: { source: 'journal', id: 'J-1' },
          title: 'Plugin ticket',
          body: 'plugin spec',
          state: 'Ready',
          labels: [],
        }
        const source = {
          name: 'journal',
          listReady: async () => ({ tickets: [ticket], diagnostics: [] }),
          get: async (id) => id === 'J-1' ? ticket : null,
          claim: async () => true,
          comment: async () => {},
          transition: async () => {},
          create: async () => ticket,
          update: async () => {},
          addBlocker: async () => {},
          removeBlocker: async () => {},
          dependencyStates: async (ids) => ids.map((id) => ({ id, exists: false, resolved: false, blockedBy: [] })),
        }
        export default {
          name: 'journal-plugin',
          apiVersion: '^1.1.0',
          ticketSources: {
            journal: { factory: async () => source, requiredEnv: ['JOURNAL_TOKEN'] },
          },
        }
      `,
    )
    await writeRepo(
      'plugins = ["./tickets-plugin.ts"]\n\n[tickets]\nsource = "journal"\nreadyState = "Ready"\n',
    )

    const out: string[] = []
    await abTicketList({
      targetRepo: tmp,
      env: { JOURNAL_TOKEN: 'secret' },
      stdout: (line) => out.push(line),
      stderr: () => {},
    })
    expect(out.join('\n')).toContain('journal:J-1')

    await expect(
      abTicketList({
        targetRepo: tmp,
        env: {},
        stdout: () => {},
        stderr: () => {},
      }),
    ).rejects.toThrow(/journal.*journal-plugin.*JOURNAL_TOKEN/)
  })
})

describe('openTicketSource', () => {
  test('explicit store selection relocates default file tickets ahead of AB_STORE', async () => {
    await writeRepo('[tickets]\nsource = "file"\n')
    let localStateRoot: string | undefined
    const resolved = await openTicketSource(
      {
        targetRepo: tmp,
        env: { AB_STORE: 'env-root' },
        stdout: () => {},
        storeRef: 'explicit-root',
        sourceFactory: (_config, _env, _repo, root) => {
          localStateRoot = root
          return new FakeTicketSource()
        },
      },
      'ab answer --revise-spec-from-ticket',
    )
    expect(resolved.source.name).toBe('fake')
    expect(localStateRoot).toBe(join(tmp, 'explicit-root'))
  })

  test('missing config errors name the calling command', async () => {
    await expect(
      openTicketSource(
        { targetRepo: tmp, env: {}, stdout: () => {} },
        'ab answer --revise-spec-from-ticket',
      ),
    ).rejects.toThrow(/ab answer --revise-spec-from-ticket.*reads autobuild.toml/)
  })
})

describe('abTicketCreate', () => {
  test('files the body file through the configured source and prints the ref', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, '## What and why\n\nBecause.\n')
    const created: Parameters<typeof fakeFactory>[0] = {}
    const out: string[] = []

    await abTicketCreate({
      targetRepo: tmp,
      title: 'Add rate limiting',
      bodyFile,
      labels: ['autobuild'],
      blockedBy: ['AUT-8', 'AUT-9', 'AUT-8'],
      env: { LINEAR_API_KEY: 'k' },
      stdout: (line) => out.push(line),
      sourceFactory: fakeFactory(created, ['AUT-8', 'AUT-9']),
    })

    // The CLI hands the factory the config verbatim plus the repo: resolving a
    // relative dir (and deciding it was defaulted) is the factory's job now.
    expect(created.config).toEqual({
      source: 'file',
      readyState: 'ready',
      dir: 'tickets',
    })
    expect(created.targetRepo).toBe(tmp)
    expect(created.env).toEqual({ LINEAR_API_KEY: 'k' })
    expect(created.draft).toEqual({
      title: 'Add rate limiting',
      body: '## What and why\n\nBecause.\n',
      labels: ['autobuild'],
      blockedBy: ['AUT-8', 'AUT-9'],
    })
    expect(created.createOptions).toBeUndefined()
    expect(out).toEqual([
      'ticket created: fake:fake-1 (Triage) — blocked by AUT-8, AUT-9 — https://example.test/fake-1',
    ])
  })

  test('passes an explicit source-local state unchanged as create options', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    const created: Parameters<typeof fakeFactory>[0] = {}

    await abTicketCreate({
      targetRepo: tmp,
      title: 'Awaiting external review',
      bodyFile,
      state: ' Awaiting Partner Review ',
      env: {},
      stdout: () => {},
      sourceFactory: fakeFactory(created),
    })

    expect(created.createOptions).toEqual({ state: ' Awaiting Partner Review ' })
  })

  test('an explicit state overrides createState and composes with body, labels, and blockers', async () => {
    await writeRepo('[tickets]\nsource = "file"\ndir = "tickets"\ncreateState = "done"\n')
    const blockerBody = join(tmp, 'blocker.md')
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(blockerBody, 'blocker body\n')
    await writeFile(bodyFile, 'dependent body\n')
    await abTicketCreate({
      targetRepo: tmp,
      title: 'Blocker',
      bodyFile: blockerBody,
      env: {},
      stdout: () => {},
    })
    const out: string[] = []

    await abTicketCreate({
      targetRepo: tmp,
      title: 'Ready dependent',
      bodyFile,
      state: 'ready',
      labels: ['api', 'groomed'],
      blockedBy: ['file-1'],
      env: {},
      stdout: (line) => out.push(line),
    })

    expect(out).toEqual(['ticket created: file:file-2 (ready) — blocked by file-1'])
    expect(existsSync(join(tmp, 'tickets', 'done', 'file-2.md'))).toBe(false)
    const written = await readFile(join(tmp, 'tickets', 'ready', 'file-2.md'), 'utf8')
    expect(written).toContain('title = "Ready dependent"')
    expect(written).toContain('labels = [ "api", "groomed" ]')
    expect(written).toContain('blockedBy = [ "file-1" ]')
    expect(written).toContain('dependent body')
  })

  test('omitting state still uses a configured createState', async () => {
    await writeRepo('[tickets]\nsource = "file"\ndir = "tickets"\ncreateState = "done"\n')
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    const out: string[] = []

    await abTicketCreate({
      targetRepo: tmp,
      title: 'Use configured default',
      bodyFile,
      env: {},
      stdout: (line) => out.push(line),
    })

    expect(out).toEqual(['ticket created: file:file-1 (done)'])
    expect(await readFile(join(tmp, 'tickets', 'done', 'file-1.md'), 'utf8')).toContain(
      'title = "Use configured default"',
    )
  })

  test('an adapter-owned invalid explicit state creates no ticket', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')

    await expect(
      abTicketCreate({
        targetRepo: tmp,
        title: 'Invalid destination',
        bodyFile,
        state: 'Review',
        env: {},
        stdout: () => {},
      }),
    ).rejects.toThrow(
      'unknown state "Review" — this tracker\'s states are the directories: triage, ready, doing, done',
    )
    for (const state of ['triage', 'ready', 'doing', 'done']) {
      expect(existsSync(join(tmp, 'tickets', state, 'file-1.md'))).toBe(false)
    }
  })

  test('a missing autobuild.toml is an error naming the path', async () => {
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    expect(
      abTicketCreate({
        targetRepo: tmp,
        title: 't',
        bodyFile,
        env: {},
        stdout: () => {},
      }),
    ).rejects.toThrow(/autobuild\.toml: not found/)
  })

  test('a config without [tickets] fails at the mandatory ready-state path', async () => {
    await writeFile(join(tmp, 'autobuild.toml'), 'baseBranch = "main"\n')
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, '## What and why\n\nBecause.\n')

    await expect(
      abTicketCreate({
        targetRepo: tmp,
        title: 'Rate-limit auth',
        bodyFile,
        env: {},
        stdout: () => {},
      }),
    ).rejects.toThrow('tickets.readyState')
  })

  test('an explicit file source with no dir uses .autobuild/tickets', async () => {
    await writeRepo('[tickets]\nsource = "file"\n')
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, '## What and why\n\nBecause.\n')
    const lines: string[] = []

    await abTicketCreate({
      targetRepo: tmp,
      title: 'Rate-limit auth',
      bodyFile,
      env: {},
      stdout: (line) => lines.push(line),
    })

    const path = join(tmp, '.autobuild', 'tickets', 'triage', 'file-1.md')
    expect(await readFile(path, 'utf8')).toContain('title = "Rate-limit auth"')
    expect(lines).toEqual(['ticket created: file:file-1 (triage)'])
  })

  test('AB_STORE relocates the default file tracker with local state', async () => {
    await writeRepo('[tickets]\nsource = "file"\n')
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')

    await abTicketCreate({
      targetRepo: tmp,
      title: 'Alternate tracker',
      bodyFile,
      env: { AB_STORE: 'alternate-state' },
      stdout: () => {},
    })

    expect(
      await readFile(join(tmp, 'alternate-state', 'tickets', 'triage', 'file-1.md'), 'utf8'),
    ).toContain('title = "Alternate tracker"')
  })

  test('normalizes a linked-worktree cwd before resolving default file tickets', async () => {
    await writeRepo('[tickets]\nsource = "file"\n')
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')

    await abTicketCreate({
      targetRepo: join(tmp, 'linked-worktree'),
      exec: async () => ({
        stdout: `${join(tmp, '.git')}\n${join(tmp, '.git')}\n${tmp}\n`,
        stderr: '',
        exitCode: 0,
      }),
      title: 'Main tracker only',
      bodyFile,
      env: {},
      stdout: () => {},
    })

    expect(
      await readFile(join(tmp, '.autobuild', 'tickets', 'triage', 'file-1.md'), 'utf8'),
    ).toContain('title = "Main tracker only"')
  })

  test('an unknown blocker is an actionable error and NO ticket is created', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    const created: Parameters<typeof fakeFactory>[0] = {}

    await expect(
      abTicketCreate({
        targetRepo: tmp,
        title: 'Dependent work',
        bodyFile,
        blockedBy: ['AUT-8', 'AUT-99'],
        env: {},
        stdout: () => {},
        sourceFactory: fakeFactory(created, ['AUT-8']),
      }),
    ).rejects.toThrow(
      /--blocked-by: no ticket "AUT-99" in the configured fake ticket source — blocker ids are source-local \(e\.g\. AUT-8 for linear, file-1 for file\)/,
    )
    // Validation precedes creation: nothing was filed.
    expect(created.draft).toBeUndefined()
  })

  test('with source = "file", --blocked-by records the blocker in TOML frontmatter', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'blocker body\n')
    const out: string[] = []
    await abTicketCreate({
      targetRepo: tmp,
      title: 'Blocker',
      bodyFile,
      env: {},
      stdout: (line) => out.push(line),
    })

    expect(out).toEqual(['ticket created: file:file-1 (triage)'])
    const first = await readFile(join(tmp, 'tickets', 'triage', 'file-1.md'), 'utf8')
    expect(first).toContain('title = "Blocker"')
    expect(first).toContain('blocker body')
    expect(first).not.toContain('state =')
    out.length = 0
    await abTicketCreate({
      targetRepo: tmp,
      title: 'Dependent',
      bodyFile,
      blockedBy: ['file-1'],
      env: {},
      stdout: (line) => out.push(line),
    })

    expect(out).toEqual(['ticket created: file:file-2 (triage) — blocked by file-1'])
    const written = await readFile(join(tmp, 'tickets', 'triage', 'file-2.md'), 'utf8')
    expect(written).toContain('blockedBy = [ "file-1" ]')
  })

  test('a missing body file is an error naming the path', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    expect(
      abTicketCreate({
        targetRepo: tmp,
        title: 't',
        bodyFile: join(tmp, 'nope.md'),
        env: {},
        stdout: () => {},
      }),
    ).rejects.toThrow(/--body .*nope\.md: file not found/)
  })
})

describe('abTicket update/block/unblock', () => {
  test('update builds one partial patch from flags and prints a stable confirmation', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'replacement.md')
    await writeFile(bodyFile, 'replacement spec\n')
    const created: Parameters<typeof fakeFactory>[0] = {}
    const out: string[] = []

    await abTicketUpdate({
      targetRepo: tmp,
      id: 'AUT-7',
      title: 'Renamed ticket',
      bodyFile,
      labels: [],
      env: { LINEAR_API_KEY: 'secret' },
      stdout: (line) => out.push(line),
      sourceFactory: fakeFactory(created),
    })

    expect(created.update).toEqual({
      id: 'AUT-7',
      patch: {
        title: 'Renamed ticket',
        body: 'replacement spec\n',
        labels: [],
      },
    })
    expect(created.env).toEqual({ LINEAR_API_KEY: 'secret' })
    expect(out).toEqual(['ticket updated: fake:AUT-7'])
  })

  test('block and unblock preserve target/blocker ordering through the source', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const target = seededTicket({ ref: { source: 'fake', id: 'AUT-9' }, blockedBy: undefined })
    const blocker = seededTicket({ ref: { source: 'fake', id: 'AUT-8' }, blockedBy: undefined })
    const source = new FakeTicketSource([target, blocker])
    const out: string[] = []
    const common = {
      targetRepo: tmp,
      id: 'AUT-9',
      blockerIds: ['AUT-8'],
      env: {},
      stdout: (line: string) => out.push(line),
      sourceFactory: () => source,
    }

    await abTicketBlock(common)
    await abTicketUnblock(common)

    expect(source.blockerAdds).toEqual([{ id: 'AUT-9', blockerId: 'AUT-8' }])
    expect(source.blockerRemovals).toEqual([{ id: 'AUT-9', blockerId: 'AUT-8' }])
    expect(out).toEqual([
      'ticket blocker added: fake:AUT-9 — blocked by AUT-8',
      'ticket blocker removed: fake:AUT-9 — no longer blocked by AUT-8',
    ])
  })

  test('preflights complete blocker lists before writing any relationship', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const source = new FakeTicketSource([
      seededTicket({ ref: { source: 'fake', id: 'AUT-9' }, blockedBy: undefined }),
      seededTicket({ ref: { source: 'fake', id: 'AUT-8' }, blockedBy: undefined }),
    ])
    const common = {
      targetRepo: tmp,
      id: 'AUT-9',
      env: {},
      stdout: () => {},
      sourceFactory: () => source,
    }

    await expect(abTicketBlock({ ...common, blockerIds: ['AUT-8', 'AUT-404'] })).rejects.toThrow(
      'AUT-404',
    )
    await expect(abTicketUnblock({ ...common, blockerIds: ['AUT-8', 'AUT-404'] })).rejects.toThrow(
      'AUT-404',
    )
    await expect(abTicketBlock({ ...common, blockerIds: ['AUT-8', 'AUT-9'] })).rejects.toThrow(
      'AUT-9',
    )

    expect(source.blockerAdds).toEqual([])
    expect(source.blockerRemovals).toEqual([])
    expect((await source.get('AUT-9'))?.blockedBy).toBeUndefined()
  })

  test('a missing update body file fails before constructing or mutating a source', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const created: Parameters<typeof fakeFactory>[0] = {}

    await expect(
      abTicketUpdate({
        targetRepo: tmp,
        id: 'AUT-7',
        bodyFile: join(tmp, 'missing.md'),
        env: {},
        stdout: () => {},
        sourceFactory: fakeFactory(created),
      }),
    ).rejects.toThrow(/--body .*missing\.md: file not found/)
    expect(created.config).toBeUndefined()
    expect(created.update).toBeUndefined()
  })
})

class CapturingTicketSource extends FakeTicketSource {
  readonly listCriteria: Array<{ labels?: string[]; state?: string }> = []
  readonly diagnostics: string[] = []

  override async listReady(criteria: {
    labels?: string[]
    state?: string
  }): Promise<TicketListing> {
    this.listCriteria.push({
      ...(criteria.labels !== undefined ? { labels: [...criteria.labels] } : {}),
      ...(criteria.state !== undefined ? { state: criteria.state } : {}),
    })
    const listing = await super.listReady(criteria)
    return { ...listing, diagnostics: [...this.diagnostics] }
  }
}

function seededTicket(overrides: Partial<Ticket> = {}): Ticket {
  return {
    revision: 'fixture',
    ref: { source: 'fake', id: 'AUT-1', url: 'https://example.test/AUT-1' },
    title: 'Throttle repeated logins',
    body: '## What and why\n\nProtect accounts.\n',
    state: 'Ready',
    resolved: false,
    labels: ['security', 'api'],
    blockedBy: ['AUT-0'],
    ...overrides,
  }
}

describe('abTicketList', () => {
  test('an unfiltered CLI list uses ready-state defaults, not operator triage defaults', async () => {
    const cases = [
      {
        config: '[tickets]\nsource = "file"\ntriageState = "backlog"\nreadyState = "ready"\n',
        expected: { labels: [], state: 'ready' },
      },
      {
        config:
          '[tickets]\nsource = "linear"\nteamKey = "AUT"\ntriageState = "Backlog"\nreadyState = "Todo"\n',
        expected: { labels: ['autobuild'], state: 'Todo' },
      },
    ]

    for (const { config, expected } of cases) {
      await writeRepo(config)
      const source = new CapturingTicketSource()
      await abTicketList({
        targetRepo: tmp,
        env: {},
        stdout: () => {},
        stderr: () => {},
        sourceFactory: () => source,
      })
      expect(source.listCriteria).toEqual([expected])
    }
  })

  test('explicit filters forward only the criteria the caller supplied', async () => {
    await writeRepo(FILE_TICKETS_TOML)

    const labelsOnly = new CapturingTicketSource()
    await abTicketList({
      targetRepo: tmp,
      labels: ['security', 'api'],
      env: {},
      stdout: () => {},
      stderr: () => {},
      sourceFactory: () => labelsOnly,
    })
    expect(labelsOnly.listCriteria).toEqual([{ labels: ['security', 'api'] }])

    const stateOnly = new CapturingTicketSource()
    await abTicketList({
      targetRepo: tmp,
      state: 'Triage',
      env: {},
      stdout: () => {},
      stderr: () => {},
      sourceFactory: () => stateOnly,
    })
    expect(stateOnly.listCriteria).toEqual([{ state: 'Triage' }])
  })

  test('labels retain the port all-match semantics and JSON is a bare Ticket array', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const source = new CapturingTicketSource([
      seededTicket(),
      seededTicket({
        ref: { source: 'fake', id: 'AUT-2' },
        title: 'Only security',
        labels: ['security'],
      }),
    ])
    const out: string[] = []
    const errors: string[] = []
    source.diagnostics.push('/repo/tickets/done/notes.md: invalid frontmatter — title is required')

    await abTicketList({
      targetRepo: tmp,
      labels: ['security', 'api'],
      json: true,
      env: {},
      stdout: (line) => out.push(line),
      stderr: (line) => errors.push(line),
      sourceFactory: () => source,
    })

    const parsed = JSON.parse(out.join('\n')) as Ticket[]
    expect(parsed.map((ticket) => ticket.ref.id)).toEqual(['AUT-1'])
    expect(errors).toEqual(['/repo/tickets/done/notes.md: invalid frontmatter — title is required'])
    expect(source.listCriteria).toEqual([{ labels: ['security', 'api'] }])
  })

  test('human output is compact and an empty result is explicit', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const out: string[] = []
    await abTicketList({
      targetRepo: tmp,
      state: 'Ready',
      env: {},
      stdout: (line) => out.push(line),
      stderr: () => {},
      sourceFactory: () => new FakeTicketSource([seededTicket()]),
    })
    expect(out).toHaveLength(1)
    expect(out[0]).toContain('fake:AUT-1 (Ready) — Throttle repeated logins')
    expect(out[0]).toContain('labels: security, api')
    expect(out[0]).toContain('blocked by: AUT-0')
    expect(out[0]).toContain('https://example.test/AUT-1')

    const empty: string[] = []
    await abTicketList({
      targetRepo: tmp,
      env: {},
      stdout: (line) => empty.push(line),
      stderr: () => {},
      sourceFactory: () => new FakeTicketSource(),
    })
    expect(empty).toEqual(['no tickets matched in the configured fake ticket source'])
  })
})

describe('ab ticket search', () => {
  async function seedSearchTickets(): Promise<void> {
    await writeRepo(FILE_TICKETS_TOML)
    const seed = async (state: string, id: string, title: string, body: string, extra = '') => {
      await mkdir(join(tmp, 'tickets', state), { recursive: true })
      await writeFile(
        join(tmp, 'tickets', state, `${id}.md`),
        `+++\nid = "${id}"\ntitle = "${title}"\n${extra}+++\n${body}\n`,
      )
    }
    await seed('ready', 'file-1', 'Rate limit auth', 'Token bucket.', 'labels = [ "bug" ]\n')
    await seed('done', 'file-2', 'Auth docs', 'Mention the RATE LIMIT.', 'kind = "node"\n')
    await seed('triage', 'file-3', 'Unrelated', 'Nothing here.')
  }

  test('human output lists hits, the no-match line and the next-page cursor', async () => {
    await seedSearchTickets()
    const out: string[] = []
    await abTicket(['search', 'rate', 'LIMIT'], cliOpts(tmp, out))
    expect(out.sort()).toEqual([
      'file:file-1 (ready) [work] — Rate limit auth — labels: bug',
      'file:file-2 (done) [node] — Auth docs',
    ])

    out.length = 0
    await abTicket(['search', 'rate', '--limit', '1'], cliOpts(tmp, out))
    expect(out).toHaveLength(2)
    expect(out[1]).toBe('more matches: rerun with --cursor 1')

    out.length = 0
    await abTicket(['search', 'missing', '--state', 'READY'], cliOpts(tmp, out))
    expect(out).toEqual(['no tickets matched "missing" in the configured file ticket source'])
  })

  test('--json is exactly the tickets.search tool result', async () => {
    await seedSearchTickets()
    const config = await loadConfig(join(tmp, 'autobuild.toml'))
    const registry = buildRegistry({
      store: new MemoryBuildStore(),
      tickets: {
        contextFor: async (repo) => ({ repo, tickets: config.tickets, teamKey: '' }),
        sourceFor: () => new FileTicketSource({ dir: join(tmp, 'tickets') }),
        statesFor: () => [],
      },
    })
    for (const [args, input] of [
      [['auth'], { query: 'auth' }],
      [
        ['auth', '--labels', 'bug', '--state', 'ready'],
        { query: 'auth', labels: ['bug'], state: 'ready' },
      ],
      [['auth', '--limit', '1', '--cursor', '1'], { query: 'auth', limit: 1, cursor: '1' }],
    ] as const) {
      const out: string[] = []
      await abTicket(['search', ...args, '--json'], cliOpts(tmp, out))
      expect(JSON.parse(out.join('\n'))).toEqual(
        await registry.call('tickets.search', { repo: tmp, ...input }),
      )
    }
  })

  test('usage errors and a source without search', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    for (const args of [
      ['search'],
      ['search', 'x', '--limit', '0'],
      ['search', 'x', '--limit', 'abc'],
    ]) {
      await expect(abTicket(args, cliOpts(tmp))).rejects.toThrow('usage: ab ticket search')
    }
    const searchless = (): TicketSource =>
      Object.defineProperties(Object.create(new FakeTicketSource()), {
        name: { value: 'example' },
        search: { value: undefined },
      })
    await expect(
      abTicket(['search', 'x'], { ...cliOpts(tmp), sourceFactory: searchless }),
    ).rejects.toThrow('example ticket source does not support search; no tickets were read')
  })
})

describe('abTicketShow', () => {
  test('real file comments remain embedded in the body without structured history', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const { FileTicketSource } = await import('../ports/tickets/file')
    const source = new FileTicketSource({ dir: join(tmp, 'tickets') })
    const ticket = await source.create({ title: 'File', body: 'original\n' })
    const path = join(tmp, 'tickets/triage', `${ticket.ref.id}.md`)
    await writeFile(path, (await readFile(path, 'utf8')).replace('comments = []\n', ''))
    await source.comment(ticket.ref.id, 'embedded comment\n')
    const stored = await source.get(ticket.ref.id)
    expect(stored?.body).toContain('embedded comment')
    expect(stored?.comments).toBeUndefined()
    for (const json of [true, false]) {
      const out: string[] = []
      await abTicketShow({
        targetRepo: tmp,
        id: ticket.ref.id,
        env: {},
        json,
        stdout: (line) => out.push(line),
      })
      if (json) expect(JSON.parse(out[0]!)).toEqual({ ...stored, priority: 'normal', assets: [] })
      else {
        expect(out.at(-1)).toBe(stored?.body)
        expect(out.some((line) => line.startsWith('Comment '))).toBe(false)
      }
    }
  })

  test('structured comments retain complete bodies in human and JSON output', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const comments = [
      { body: '  ☃\r\n\r\nend\n', createdAt: '2026-01-01T00:00:00.000Z', author: 'Ada' },
      { body: 'notice\n', createdAt: '2026-01-02T00:00:00.000Z' },
    ]
    const ticket = seededTicket({ comments })
    for (const json of [false, true]) {
      const out: string[] = []
      await abTicketShow({
        targetRepo: tmp,
        id: ticket.ref.id,
        env: {},
        json,
        stdout: (line) => out.push(line),
        sourceFactory: () => {
          const source = new FakeTicketSource([ticket])
          source.get = async () => ticket
          return source
        },
      })
      if (json)
        expect(JSON.parse(out[0]!)).toEqual({
          ...ticket,
          kind: 'work',
          priority: 'normal',
          assets: [],
          blockers: [{ id: 'AUT-0', exists: false, resolved: false, rejected: false }],
        })
      else
        expect(out.slice(-5)).toEqual([
          ticket.body,
          'Comment 2026-01-01T00:00:00.000Z — Ada',
          comments[0]!.body,
          'Comment 2026-01-02T00:00:00.000Z',
          comments[1]!.body,
        ])
    }
  })

  test('human output includes metadata and preserves the multiline body exactly', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const body = 'first line\n\nlast line\n'
    const out: string[] = []
    await abTicketShow({
      targetRepo: tmp,
      id: 'AUT-1',
      env: {},
      stdout: (line) => out.push(line),
      sourceFactory: () => new FakeTicketSource([seededTicket({ body })]),
    })

    expect(out.slice(0, -1).join('\n')).toContain('ticket fake:AUT-1')
    expect(out.slice(0, -1).join('\n')).toContain('blocked by: AUT-0')
    expect(out.slice(0, -1).join('\n')).toContain('url:     https://example.test/AUT-1')
    expect(out.at(-1)).toBe(body)
  })

  test('JSON is the complete Ticket and an unknown id names the source and id', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const ticket = seededTicket()
    const out: string[] = []
    await abTicketShow({
      targetRepo: tmp,
      id: ticket.ref.id,
      json: true,
      env: {},
      stdout: (line) => out.push(line),
      sourceFactory: () => new FakeTicketSource([ticket]),
    })
    // The complete Ticket plus the ticket's current assets.
    expect(JSON.parse(out.join('\n'))).toEqual({
      ...ticket,
      kind: 'work',
      priority: 'normal',
      revision: expect.any(String),
      assets: [],
      blockers: [{ id: 'AUT-0', exists: false, resolved: false, rejected: false }],
    })

    await expect(
      abTicketShow({
        targetRepo: tmp,
        id: 'AUT-404',
        env: {},
        stdout: () => {},
        sourceFactory: () => new FakeTicketSource(),
      }),
    ).rejects.toThrow('no ticket "AUT-404" in the configured fake ticket source')
  })
})

describe('abTicketMove', () => {
  test('the real file source moves without rewriting, canonicalizes state, and emits post-move JSON', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'line one\n\nline two\n')
    await abTicketCreate({
      targetRepo: tmp,
      title: 'Move without rewriting',
      bodyFile,
      labels: ['api'],
      env: {},
      stdout: () => {},
    })
    const triagePath = join(tmp, 'tickets', 'triage', 'file-1.md')
    const readyPath = join(tmp, 'tickets', 'ready', 'file-1.md')
    const rawBefore = await readFile(triagePath, 'utf8')
    const human: string[] = []

    await abTicketMove({
      targetRepo: tmp,
      id: 'file-1',
      state: 'ready',
      env: {},
      stdout: (line) => human.push(line),
    })

    expect(existsSync(triagePath)).toBe(false)
    expect(await readFile(readyPath, 'utf8')).toBe(rawBefore)
    expect(human).toEqual([
      'ticket moved: file:file-1 (ready) — Move without rewriting — labels: api',
    ])

    const json: string[] = []
    await abTicketMove({
      targetRepo: tmp,
      id: 'file-1',
      state: 'doing',
      json: true,
      env: {},
      stdout: (line) => json.push(line),
    })
    const moved = JSON.parse(json.join('\n')) as Ticket
    expect(moved.state).toBe('doing')
    expect(moved.body).toBe('line one\n\nline two\n')
  })

  test('unknown ids and invalid states fail with adapter-aware messages', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    await expect(
      abTicketMove({
        targetRepo: tmp,
        id: 'file-404',
        state: 'Ready',
        env: {},
        stdout: () => {},
      }),
    ).rejects.toThrow('no ticket "file-404" in the configured file ticket source')

    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    await abTicketCreate({
      targetRepo: tmp,
      title: 'Known ticket',
      bodyFile,
      env: {},
      stdout: () => {},
    })
    await expect(
      abTicketMove({
        targetRepo: tmp,
        id: 'file-1',
        state: 'Review',
        env: {},
        stdout: () => {},
      }),
    ).rejects.toThrow(
      'unknown state "Review" — this tracker\'s states are the directories: triage, ready, doing, done',
    )
  })
})

describe('runCli — ticket routing', () => {
  function sessionlessDeps() {
    const out: string[] = []
    const err: string[] = []
    return {
      deps: {
        workspacePath: tmp,
        exec: async () => ({
          stdout: `${join(tmp, '.git')}\n${join(tmp, '.git')}\n${tmp}\n`,
          stderr: '',
          exitCode: 0,
        }),
        stdout: (line: string) => out.push(line),
        stderr: (line: string) => err.push(line),
      },
      out,
      err,
    }
  }

  test('export and import route before forge access and reject missing or extra paths', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const { deps, err, out } = sessionlessDeps()
    const guarded = Object.defineProperty(deps, 'forge', {
      get() {
        throw new Error('forge accessed')
      },
    })
    const dir = join(tmp, 'export')
    expect(await runCli(['ticket', 'export', dir], guarded)).toBe(0)
    expect(await runCli(['ticket', 'import', dir], guarded)).toBe(0)
    expect(err).toEqual([])
    expect(out.some((line) => line === `mapping: ${join(dir, '.ab-import-map.json')}`)).toBe(true)
    for (const command of ['export', 'import']) {
      expect(await runCli(['ticket', command], guarded)).toBe(1)
      expect(await runCli(['ticket', command, dir, 'extra'], guarded)).toBe(1)
    }
  })

  test('migration recording validates export evidence and import retries a failed journal append', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const { FileTicketSource } = await import('../ports/tickets/file')
    const { exportTickets } = await import('../ports/tickets/migration')
    const { MemoryBuildStore } = await import('../store/memory')
    const original = new FileTicketSource({ dir: join(tmp, 'old') })
    await original.create(
      { title: 'Migrated', body: 'spec' },
      { requestedId: 'OLD-1', idempotencyKey: 'key' },
    )
    const dir = join(tmp, 'export')
    await exportTickets({ source: original, repo: 'https://example.test/owner/repo', dir })
    const path = join(dir, '.ab-migration.json')
    const manifest = JSON.parse(await readFile(path, 'utf8'))
    manifest.source = 'linear:https://example.test/owner/repo'
    await writeFile(path, JSON.stringify(manifest))
    const store = new MemoryBuildStore()
    const append = store.appendRepo.bind(store)
    let fail = true
    store.appendRepo = async (...args) => {
      if (fail) {
        fail = false
        throw new Error('journal offline')
      }
      return append(...args)
    }
    let migrationRepo = ''
    const ensure = store.ensureRepo.bind(store)
    store.ensureRepo = async (repo) => {
      migrationRepo = repo
      return ensure(repo)
    }
    const target = new FileTicketSource({ dir: join(tmp, 'tickets') })
    const opts = {
      targetRepo: tmp,
      env: {},
      exec: async (cmd: string[]) => ({
        stdout: cmd.includes('remote.origin.url')
          ? 'https://example.test/org/repo.git'
          : `${join(tmp, '.git')}\n${join(tmp, '.git')}\n${tmp}\n`,
        stderr: '',
        exitCode: 0,
      }),
      stdout: () => {},
      stderr: () => {},
      openStore: () => store,
      sourceFactory: () => target,
    }
    await expect(abTicket(['import', dir], opts)).rejects.toThrow('continuity was not recorded')
    expect((await target.listReady({})).tickets).toHaveLength(1)
    expect(await store.getRepoEvents(migrationRepo)).toEqual([])
    await abTicket(['import', dir], opts)
    const events = await store.getRepoEvents(migrationRepo)
    expect(events).toHaveLength(1)
    expect(events[0]?.payload).toEqual({
      identity: manifest.identity,
      from: 'linear',
      to: 'file',
      mapping: { 'OLD-1': 'OLD-1' },
    })
    await abTicket(['migration', 'record', dir], opts)
    expect(await store.getRepoEvents(migrationRepo)).toHaveLength(1)
    await target.update('OLD-1', { title: 'Changed content still has same identity' })
    await abTicket(['migration', 'record', dir], opts)
    await target.create({ title: 'unrelated', body: '' }, { requestedId: 'OTHER' })
    manifest.keys.OTHER = 'wrong-key'
    await writeFile(path, JSON.stringify(manifest))
    await expect(abTicket(['migration', 'record', dir], opts)).rejects.toThrow(
      'migration evidence mismatch for OTHER',
    )
    expect(await store.getRepoEvents(migrationRepo)).toHaveLength(1)
  })

  test('import --states refuses to leave an unfinished build behind; export refuses --states', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const { FileTicketSource } = await import('../ports/tickets/file')
    const { exportTickets } = await import('../ports/tickets/migration')
    const { MemoryBuildStore } = await import('../store/memory')
    const original = new FileTicketSource({ dir: join(tmp, 'old') })
    await original.create(
      { title: 'Ready', body: 'spec' },
      { requestedId: 'OLD-1', state: 'ready' },
    )
    await original.create(
      { title: 'Doing', body: 'spec' },
      { requestedId: 'OLD-2', state: 'doing' },
    )
    const dir = join(tmp, 'export')
    await exportTickets({ source: original, repo: 'https://example.test/owner/repo', dir })
    const store = new MemoryBuildStore()
    const ensure = store.ensureRepo.bind(store)
    store.ensureRepo = async (repo) => {
      const record = await ensure(repo)
      if (!(await store.getBuild('b-1')))
        await store.createBuild({ slug: 'b-1', repo, ticket: { source: 'file', id: 'OLD-2' } })
      return record
    }
    const target = new FileTicketSource({ dir: join(tmp, 'tickets') })
    let writes = 0
    target.create = async () => {
      writes++
      throw new Error('unexpected write')
    }
    const opts = {
      targetRepo: tmp,
      env: {},
      exec: async (cmd: string[]) => ({
        stdout: cmd.includes('remote.origin.url')
          ? 'https://example.test/org/repo.git'
          : `${join(tmp, '.git')}\n${join(tmp, '.git')}\n${tmp}\n`,
        stderr: '',
        exitCode: 0,
      }),
      stdout: () => {},
      stderr: () => {},
      openStore: () => store,
      sourceFactory: () => target,
    }
    await expect(abTicket(['import', dir, '--states', 'ready'], opts)).rejects.toThrow(
      'build b-1 is unfinished for ticket OLD-2, which --states excludes',
    )
    expect(writes).toBe(0)
    await expect(
      abTicket(['export', join(tmp, 'again'), '--states', 'ready'], opts),
    ).rejects.toThrow('--states selects what to import')
    await expect(abTicket(['import', dir, '--states', ','], opts)).rejects.toThrow(
      '--states needs at least one state',
    )
  })

  test('direct export recording accepts new tickets in the configured tracker and still checks every original ID', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const { FileTicketSource } = await import('../ports/tickets/file')
    const { exportTickets } = await import('../ports/tickets/migration')
    const { MemoryBuildStore } = await import('../store/memory')
    const original = new FileTicketSource({ dir: join(tmp, 'old') })
    await original.create(
      { title: 'Exported work', body: 'body' },
      { requestedId: 'OLD-1', idempotencyKey: 'export-key' },
    )
    const dir = join(tmp, 'tickets')
    await exportTickets({ source: original, repo: 'repo', dir })
    const manifestPath = join(dir, '.ab-migration.json')
    const manifest = JSON.parse(await readFile(manifestPath, 'utf8'))
    manifest.source = 'linear:repo'
    await writeFile(manifestPath, JSON.stringify(manifest))
    const target = new FileTicketSource({ dir })
    await target.create({ title: 'Filed after export', body: 'new work' }, { requestedId: 'LATER' })
    const store = new MemoryBuildStore()
    let repo = ''
    const ensure = store.ensureRepo.bind(store)
    store.ensureRepo = async (id) => {
      repo = id
      return ensure(id)
    }
    const { deps } = sessionlessDeps()
    const opts = {
      targetRepo: tmp,
      env: {},
      exec: deps.exec,
      stdout: () => {},
      stderr: () => {},
      openStore: () => store,
      sourceFactory: () => target,
    }
    await abTicket(['migration', 'record', dir], opts)
    await abTicket(['migration', 'record', dir], opts)
    expect((await store.getRepoEvents(repo)).map((event) => event.payload)).toEqual([
      { identity: manifest.identity, from: 'linear', to: 'file', mapping: { 'OLD-1': 'OLD-1' } },
    ])
    expect(await target.get('LATER')).not.toBeNull()
    const path = join(dir, 'triage', 'OLD-1.md')
    const raw = await readFile(path, 'utf8')
    await writeFile(
      path,
      raw.replace('idempotencyKey = "export-key"', 'idempotencyKey = "wrong-key"'),
    )
    await expect(abTicket(['migration', 'record', dir], opts)).rejects.toThrow(
      'migration evidence mismatch for OLD-1',
    )
    await rm(path)
    await expect(abTicket(['migration', 'record', dir], opts)).rejects.toThrow(
      'migration evidence mismatch for OLD-1',
    )
    expect(await store.getRepoEvents(repo)).toHaveLength(1)
  })

  test('--state creates directly in the named source state and reports it', async () => {
    await writeRepo('[tickets]\nsource = "file"\ndir = "tickets"\ncreateState = "done"\n')
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    const { deps, out } = sessionlessDeps()

    expect(
      await runCli(
        ['ticket', 'create', 'Ready', 'now', '--body', bodyFile, '--state', 'ready'],
        deps,
      ),
    ).toBe(0)
    expect(out).toEqual(['ticket created: file:file-1 (ready)'])
    expect(existsSync(join(tmp, 'tickets', 'ready', 'file-1.md'))).toBe(true)
    expect(existsSync(join(tmp, 'tickets', 'done', 'file-1.md'))).toBe(false)
    expect(await readFile(join(tmp, 'tickets', 'ready', 'file-1.md'), 'utf8')).toContain(
      'title = "Ready now"',
    )
  })

  test('--blocked-by parses comma-separated ids and reaches the source', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    const { deps, out } = sessionlessDeps()
    expect(await runCli(['ticket', 'create', 'Blocker', '--body', bodyFile], deps)).toBe(0)
    expect(
      await runCli(
        ['ticket', 'create', 'Dependent', '--body', bodyFile, '--blocked-by', 'file-1'],
        deps,
      ),
    ).toBe(0)
    expect(out.join('\n')).toContain('ticket created: file:file-2 (triage) — blocked by file-1')
  })

  test('an unknown --blocked-by id exits nonzero with the actionable error', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    const { deps, err } = sessionlessDeps()
    expect(
      await runCli(
        ['ticket', 'create', 'Dependent', '--body', bodyFile, '--blocked-by', 'file-404'],
        deps,
      ),
    ).toBe(1)
    expect(err.join('\n')).toContain('--blocked-by: no ticket "file-404"')
  })

  test('--issues records links on create, shows them, and update replaces or clears them', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    const { deps, out } = sessionlessDeps()
    expect(
      await runCli(
        ['ticket', 'create', 'Linked', '--body', bodyFile, '--issues', '824,820:refs'],
        deps,
      ),
    ).toBe(0)
    expect(out.at(-1)).toBe('ticket created: file:file-1 (triage) — refs #820, closes #824')

    expect(await runCli(['ticket', 'show', 'file-1'], deps)).toBe(0)
    expect(out.join('\n')).toContain('  issues:  refs #820, closes #824')
    expect(await runCli(['ticket', 'show', 'file-1', '--json'], deps)).toBe(0)
    expect((JSON.parse(out.at(-1)!) as Ticket).issueLinks).toEqual([
      { issue: 820, intent: 'refs' },
      { issue: 824, intent: 'closes' },
    ])

    expect(
      await runCli(['ticket', 'update', 'file-1', '--issues', '#9:refs', '--json'], deps),
    ).toBe(0)
    expect((JSON.parse(out.at(-1)!) as Ticket).issueLinks).toEqual([{ issue: 9, intent: 'refs' }])

    expect(await runCli(['ticket', 'update', 'file-1', '--issues', '', '--json'], deps)).toBe(0)
    const cleared = JSON.parse(out.at(-1)!) as Ticket
    expect('issueLinks' in cleared).toBe(false)
    expect(await readFile(join(tmp, 'tickets', 'triage', 'file-1.md'), 'utf8')).not.toContain(
      'issueLinks',
    )
  })

  test('an explicitly empty --issues on create is refused by a source without links', async () => {
    await writeFile(
      join(tmp, 'tickets-plugin.ts'),
      `
        const source = {
          name: 'journal',
          listReady: async () => ({ tickets: [], diagnostics: [] }),
          get: async () => null,
          claim: async () => true,
          comment: async () => {},
          transition: async () => {},
          create: async () => { throw new Error('create reached the source') },
          update: async () => {},
          addBlocker: async () => {},
          removeBlocker: async () => {},
          dependencyStates: async (ids) => ids.map((id) => ({ id, exists: false, resolved: false, blockedBy: [] })),
        }
        export default {
          name: 'journal-plugin',
          apiVersion: '^1.1.0',
          ticketSources: { journal: { factory: async () => source } },
        }
      `,
    )
    await writeRepo(
      'plugins = ["./tickets-plugin.ts"]\n\n[tickets]\nsource = "journal"\nreadyState = "Ready"\n',
    )
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    const { deps, err } = sessionlessDeps()
    expect(
      await runCli(['ticket', 'create', 'Linked', '--body', bodyFile, '--issues', ''], deps),
    ).toBe(1)
    expect(err.join('\n')).toContain('journal ticket source cannot store issue links')
    expect(err.join('\n')).not.toContain('create reached the source')
  })

  test('--priority marks urgent on create and update, and JSON always names priority', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    const { deps, out } = sessionlessDeps()
    expect(
      await runCli(
        ['ticket', 'create', 'Hotfix', '--body', bodyFile, '--priority', 'urgent'],
        deps,
      ),
    ).toBe(0)
    expect(out.at(-1)).toBe('ticket created: file:file-1 (triage) — urgent')
    expect(await runCli(['ticket', 'create', 'Routine', '--body', bodyFile], deps)).toBe(0)

    expect(await runCli(['ticket', 'list', '--state', 'triage'], deps)).toBe(0)
    expect(out.at(-2)).toBe('file:file-1 (triage) — urgent — Hotfix')
    expect(out.at(-1)).toBe('file:file-2 (triage) — Routine')
    expect(await runCli(['ticket', 'list', '--state', 'triage', '--json'], deps)).toBe(0)
    expect((JSON.parse(out.at(-1)!) as Ticket[]).map((ticket) => ticket.priority)).toEqual([
      'urgent',
      'normal',
    ])

    expect(await runCli(['ticket', 'show', 'file-2'], deps)).toBe(0)
    expect(out).toContain('  priority: normal')
    expect(await runCli(['ticket', 'show', 'file-2', '--json'], deps)).toBe(0)
    const normal = JSON.parse(out.at(-1)!) as Ticket
    expect(normal.priority).toBe('normal')

    expect(
      await runCli(
        [
          'ticket',
          'update',
          'file-2',
          '--priority',
          'urgent',
          '--expected-revision',
          normal.revision,
          '--json',
        ],
        deps,
      ),
    ).toBe(0)
    const urgent = JSON.parse(out.at(-1)!) as Ticket
    expect(urgent.priority).toBe('urgent')
    expect(urgent.revision).not.toBe(normal.revision)
    expect(await readFile(join(tmp, 'tickets', 'triage', 'file-2.md'), 'utf8')).toContain(
      'priority = "urgent"',
    )

    const { deps: stale, err } = sessionlessDeps()
    expect(
      await runCli(
        [
          'ticket',
          'update',
          'file-2',
          '--priority',
          'normal',
          '--expected-revision',
          normal.revision,
        ],
        stale,
      ),
    ).toBe(1)
    expect(err.join('\n')).toContain('changed: expected revision')
    expect(await runCli(['ticket', 'show', 'file-2', '--json'], deps)).toBe(0)
    expect((JSON.parse(out.at(-1)!) as Ticket).priority).toBe('urgent')

    expect(
      await runCli(['ticket', 'update', 'file-2', '--priority', 'normal', '--json'], deps),
    ).toBe(0)
    expect((JSON.parse(out.at(-1)!) as Ticket).priority).toBe('normal')
    expect(await readFile(join(tmp, 'tickets', 'triage', 'file-2.md'), 'utf8')).not.toContain(
      'priority =',
    )
  })

  test('a source that cannot store assignees refuses --assignees and writes nothing', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    const { deps, out, err } = sessionlessDeps()
    for (const value of ['alice', '']) {
      expect(
        await runCli(
          ['ticket', 'create', 'Hotfix', '--body', bodyFile, '--assignees', value],
          deps,
        ),
      ).toBe(1)
      expect(err.join('\n')).toContain('file ticket source cannot store assignees')
    }
    expect(existsSync(join(tmp, 'tickets', 'triage', 'file-1.md'))).toBe(false)
    expect(await runCli(['ticket', 'create', 'Plain', '--body', bodyFile, '--json'], deps)).toBe(0)
    expect(JSON.parse(out.pop()!)).not.toHaveProperty('assignees')
    err.length = 0
    expect(
      await runCli(['ticket', 'update', 'file-1', '--title', 'New', '--assignees', 'alice'], deps),
    ).toBe(1)
    expect(err.join('\n')).toContain('file ticket source cannot store assignees')
  })

  test('an invalid --priority exits nonzero naming the flag', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    const { deps, err } = sessionlessDeps()
    expect(
      await runCli(
        ['ticket', 'create', 'Hotfix', '--body', bodyFile, '--priority', 'medium'],
        deps,
      ),
    ).toBe(1)
    expect(err.join('\n')).toContain('--priority: expected urgent, high, normal or low')
    expect(existsSync(join(tmp, 'tickets', 'triage', 'file-1.md'))).toBe(false)
  })

  test('a file ticket reports every level on show, list and search', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    const { deps, out, err } = sessionlessDeps()
    const json = () => JSON.parse(out.at(-1)!)
    expect(await runCli(['ticket', 'create', 'Ranked', '--body', bodyFile, '--json'], deps)).toBe(0)
    expect(json().priority).toBe('normal')
    const file = join(tmp, 'tickets', 'triage', 'file-1.md')
    expect(await runCli(['ticket', 'update', 'file-1', '--priority', 'high'], deps)).toBe(0)
    expect(await readFile(file, 'utf8')).toContain('priority = "high"')
    expect(await runCli(['ticket', 'show', 'file-1', '--json'], deps)).toBe(0)
    expect(json().priority).toBe('high')
    expect(await runCli(['ticket', 'search', 'Ranked', '--json'], deps)).toBe(0)
    expect(json().tickets).toEqual([expect.objectContaining({ id: 'file-1', priority: 'high' })])
    expect(
      await runCli(['ticket', 'create', 'Plain', '--body', bodyFile, '--kind', 'node'], deps),
    ).toBe(0)
    expect(await runCli(['ticket', 'tree', '--json'], deps)).toBe(0)
    const tree = json() as {
      children: Array<{ ticket: { ref: { id: string }; priority: string } }>
    }
    expect(
      Object.fromEntries(
        tree.children.map((entry) => [entry.ticket.ref.id, entry.ticket.priority]),
      ),
    ).toEqual({ 'file-1': 'high', 'file-2': 'normal' })
    const before = await readFile(file, 'utf8')
    expect(await runCli(['ticket', 'update', 'file-1', '--priority', 'medium'], deps)).toBe(1)
    expect(err.join('\n')).toContain('expected urgent, high, normal or low, got "medium"')
    expect(await readFile(file, 'utf8')).toBe(before)
  })

  test('a source without priority stores the level as a label', async () => {
    await writeFile(
      join(tmp, 'tickets-plugin.ts'),
      `
        let ticket = {
          ref: { source: 'journal', id: 'J-1', title: 'Existing' },
          revision: 'r1', title: 'Existing', body: 'body', state: 'Ready', resolved: false, labels: ['web'],
        }
        const source = {
          name: 'journal',
          listReady: async () => ({ tickets: [ticket], diagnostics: [] }),
          get: async (id) => (id === 'J-1' ? { ...ticket, labels: [...ticket.labels] } : null),
          claim: async () => true,
          comment: async () => {},
          transition: async () => {},
          create: async (draft) => ({
            ...ticket,
            ref: { source: 'journal', id: 'J-2', title: draft.title },
            title: draft.title,
            labels: [...(draft.labels ?? [])],
          }),
          update: async (_id, patch) => {
            if (patch.labels) ticket = { ...ticket, labels: [...patch.labels] }
          },
          addBlocker: async () => {},
          removeBlocker: async () => {},
          dependencyStates: async (ids) => ids.map((id) => ({ id, exists: false, resolved: false, blockedBy: [] })),
        }
        globalThis.journalLabels = () => ticket.labels
        export default {
          name: 'journal-plugin',
          apiVersion: '^1.1.0',
          ticketSources: { journal: { factory: async () => source } },
        }
      `,
    )
    await writeRepo(
      'plugins = ["./tickets-plugin.ts"]\n\n[tickets]\nsource = "journal"\nreadyState = "Ready"\n',
    )
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    const { deps, out } = sessionlessDeps()
    const json = () => JSON.parse(out.at(-1)!) as Ticket
    expect(
      await runCli(
        ['ticket', 'create', 'Hotfix', '--body', bodyFile, '--priority', 'high', '--json'],
        deps,
      ),
    ).toBe(0)
    expect(json()).toMatchObject({ priority: 'high', labels: [] })
    expect(await runCli(['ticket', 'update', 'J-1', '--priority', 'low', '--json'], deps)).toBe(0)
    expect(json()).toMatchObject({ priority: 'low', labels: ['web'] })
    const raw = (globalThis as { journalLabels?: () => string[] }).journalLabels!
    expect(raw()).toEqual(['web', 'priority:low'])
    expect(await runCli(['ticket', 'update', 'J-1', '--priority', 'normal', '--json'], deps)).toBe(
      0,
    )
    expect(json().priority).toBe('normal')
    expect(raw()).toEqual(['web'])
  })

  test('an invalid --issues item exits nonzero naming the flag', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    const { deps, err } = sessionlessDeps()
    expect(
      await runCli(['ticket', 'create', 'Linked', '--body', bodyFile, '--issues', '1:fixes'], deps),
    ).toBe(1)
    expect(err.join('\n')).toContain('--issues: invalid issue link "1:fixes"')
    expect(existsSync(join(tmp, 'tickets', 'triage', 'file-1.md'))).toBe(false)
  })

  test('routes list, show, and move with human and JSON output', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'the exact body\n')
    const { deps, out } = sessionlessDeps()
    expect(
      await runCli(
        ['ticket', 'create', 'Portable', 'operations', '--body', bodyFile, '--labels', 'api,cli'],
        deps,
      ),
    ).toBe(0)

    expect(await runCli(['ticket', 'list', '--json'], deps)).toBe(0)
    expect(JSON.parse(out.at(-1)!)).toEqual([])

    expect(await runCli(['ticket', 'move', 'file-1', 'ready'], deps)).toBe(0)
    expect(out.at(-1)).toContain('file:file-1 (ready)')

    expect(await runCli(['ticket', 'list', '--labels', 'api,cli', '--json'], deps)).toBe(0)
    expect((JSON.parse(out.at(-1)!) as Ticket[])[0]?.ref.id).toBe('file-1')

    expect(await runCli(['ticket', 'show', 'file-1', '--json'], deps)).toBe(0)
    expect((JSON.parse(out.at(-1)!) as Ticket).body).toBe('the exact body\n')

    expect(await runCli(['ticket', 'move', 'file-1', 'done', '--json'], deps)).toBe(0)
    expect((JSON.parse(out.at(-1)!) as Ticket).state).toBe('done')
  })

  test('a custom icebox/ directory is a state for show, list --state, and move', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'the exact body\n')
    const { deps, out, err } = sessionlessDeps()
    expect(await runCli(['ticket', 'create', 'Parked', '--body', bodyFile], deps)).toBe(0)

    // A state exists when its directory does: no directory, loud error.
    expect(await runCli(['ticket', 'move', 'file-1', 'icebox'], deps)).toBe(1)
    expect(err.join('\n')).toContain('unknown state "icebox"')

    await mkdir(join(tmp, 'tickets', 'icebox'))
    expect(await runCli(['ticket', 'move', 'file-1', 'icebox', '--json'], deps)).toBe(0)
    expect((JSON.parse(out.at(-1)!) as Ticket).state).toBe('icebox')

    expect(await runCli(['ticket', 'show', 'file-1', '--json'], deps)).toBe(0)
    expect((JSON.parse(out.at(-1)!) as Ticket).state).toBe('icebox')
    expect(await runCli(['ticket', 'list', '--state', 'icebox', '--json'], deps)).toBe(0)
    expect((JSON.parse(out.at(-1)!) as Ticket[]).map((t) => t.ref.id)).toEqual(['file-1'])
    expect(await runCli(['ticket', 'list', '--json'], deps)).toBe(0)
    expect(JSON.parse(out.at(-1)!)).toEqual([])

    expect(await runCli(['ticket', 'move', 'file-1', 'ready', '--json'], deps)).toBe(0)
    expect((JSON.parse(out.at(-1)!) as Ticket).state).toBe('ready')
  })

  test('every mutator JSON form emits the complete resulting ticket and no prose', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'original body\n')
    const { deps, out } = sessionlessDeps()

    expect(
      await runCli(['ticket', 'create', 'First blocker', '--body', bodyFile, '--json'], deps),
    ).toBe(0)
    const first = JSON.parse(out.at(-1)!) as Ticket
    expect(first.ref.id).toBe('file-1')
    expect(out).toHaveLength(1)
    expect(await runCli(['ticket', 'show', 'file-1', '--json'], deps)).toBe(0)
    expect(JSON.parse(out.at(-1)!)).toEqual({ ...first, assets: [] })

    expect(
      await runCli(['ticket', 'create', 'Second blocker', '--body', bodyFile, '--json'], deps),
    ).toBe(0)
    expect((JSON.parse(out.at(-1)!) as Ticket).ref.id).toBe('file-2')

    expect(await runCli(['ticket', 'create', 'Target', '--body', bodyFile, '--json'], deps)).toBe(0)
    expect((JSON.parse(out.at(-1)!) as Ticket).ref.id).toBe('file-3')

    expect(
      await runCli(['ticket', 'update', 'file-3', '--title', 'Updated target', '--json'], deps),
    ).toBe(0)
    const updated = JSON.parse(out.at(-1)!) as Ticket
    expect(updated.title).toBe('Updated target')
    expect(await runCli(['ticket', 'show', 'file-3', '--json'], deps)).toBe(0)
    expect(JSON.parse(out.at(-1)!)).toEqual({ ...updated, assets: [] })

    expect(
      await runCli(['ticket', 'block', 'file-3', 'file-2,file-1,file-2', '--json'], deps),
    ).toBe(0)
    const blocked = JSON.parse(out.at(-1)!) as Ticket
    expect(blocked.blockedBy).toEqual(['file-2', 'file-1'])
    expect(await runCli(['ticket', 'show', 'file-3', '--json'], deps)).toBe(0)
    expect(JSON.parse(out.at(-1)!)).toEqual({
      ...blocked,
      assets: [],
      blockers: ['file-2', 'file-1'].map((id) => ({
        id,
        exists: true,
        resolved: false,
        state: 'triage',
        rejected: false,
      })),
    })

    expect(await runCli(['ticket', 'unblock', 'file-3', 'file-1,file-2', '--json'], deps)).toBe(0)
    const unblocked = JSON.parse(out.at(-1)!) as Ticket
    expect(unblocked.blockedBy).toBeUndefined()

    expect(await runCli(['ticket', 'show', 'file-3', '--json'], deps)).toBe(0)
    expect(JSON.parse(out.at(-1)!)).toEqual({ ...unblocked, assets: [] })
    for (const line of out) expect(() => JSON.parse(line)).not.toThrow()
  })

  test('comma-separated block and unblock are atomic, deduplicated, and idempotent', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    const { deps, out, err } = sessionlessDeps()
    for (const title of ['First', 'Second', 'Target']) {
      expect(await runCli(['ticket', 'create', title, '--body', bodyFile], deps)).toBe(0)
    }
    const path = join(tmp, 'tickets', 'triage', 'file-3.md')

    expect(await runCli(['ticket', 'block', 'file-3', 'file-2,file-1,file-2'], deps)).toBe(0)
    expect(out.at(-1)).toBe('ticket blocker added: file:file-3 — blocked by file-2, file-1')
    expect(await runCli(['ticket', 'block', 'file-3', 'file-1,file-2'], deps)).toBe(0)
    let written = await readFile(path, 'utf8')
    expect(written.match(/file-1/g) ?? []).toHaveLength(1)
    expect(written.match(/file-2/g) ?? []).toHaveLength(1)

    expect(await runCli(['ticket', 'block', 'file-3', 'file-1,file-404'], deps)).toBe(1)
    expect(err.at(-1)).toContain('file-404')
    expect(await readFile(path, 'utf8')).toBe(written)

    expect(await runCli(['ticket', 'block', 'file-3', 'file-1,file-3'], deps)).toBe(1)
    expect(err.at(-1)).toContain('file-3')
    expect(await readFile(path, 'utf8')).toBe(written)

    expect(await runCli(['ticket', 'unblock', 'file-3', 'file-1,file-404'], deps)).toBe(1)
    expect(err.at(-1)).toContain('file-404')
    expect(await readFile(path, 'utf8')).toBe(written)

    expect(await runCli(['ticket', 'unblock', 'file-3', 'file-2,file-1,file-2'], deps)).toBe(0)
    expect(out.at(-1)).toBe(
      'ticket blocker removed: file:file-3 — no longer blocked by file-2, file-1',
    )
    expect(await runCli(['ticket', 'unblock', 'file-3', 'file-1,file-2'], deps)).toBe(0)
    written = await readFile(path, 'utf8')
    expect(written).not.toContain('blockedBy')
    expect(await runCli(['ticket', 'unblock', 'file-3', 'file-3'], deps)).toBe(0)
    expect(await runCli(['ticket', 'unblock', 'file-3', 'file-404'], deps)).toBe(1)
    expect(await readFile(path, 'utf8')).toBe(written)
  })

  test('list routes malformed-record diagnostics to stderr while JSON stdout stays bare', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    const { deps, out, err } = sessionlessDeps()
    await runCli(['ticket', 'create', 'Valid', '--body', bodyFile], deps)
    await runCli(['ticket', 'move', 'file-1', 'ready'], deps)
    const malformedPath = join(tmp, 'tickets', 'done', 'notes.md')
    await mkdir(join(tmp, 'tickets', 'done'), { recursive: true })
    await writeFile(malformedPath, '# not ticket frontmatter\n')

    expect(await runCli(['ticket', 'list', '--json'], deps)).toBe(0)

    expect((JSON.parse(out.at(-1)!) as Ticket[]).map((ticket) => ticket.ref.id)).toEqual(['file-1'])
    expect(err).toContain(`${malformedPath}: malformed ticket file — missing opening "+++" fence`)
  })

  test('update partially replaces a real file ticket and explicit empty labels clear', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const originalBody = join(tmp, 'original.md')
    const replacementBody = join(tmp, 'replacement.md')
    await writeFile(originalBody, 'original body\n')
    await writeFile(replacementBody, 'replacement body\n')
    const { deps, out } = sessionlessDeps()

    expect(
      await runCli(
        ['ticket', 'create', 'Original title', '--body', originalBody, '--labels', 'bug,api'],
        deps,
      ),
    ).toBe(0)
    expect(
      await runCli(
        ['ticket', 'update', 'file-1', '--title', 'Renamed title', '--body', replacementBody],
        deps,
      ),
    ).toBe(0)

    const path = join(tmp, 'tickets', 'triage', 'file-1.md')
    let written = await readFile(path, 'utf8')
    expect(written).toContain('title = "Renamed title"')
    expect(written).toContain('labels = [ "bug", "api" ]')
    expect(written).toContain('replacement body')
    expect(written).not.toContain('original body')
    expect(written).not.toContain('state =')

    expect(await runCli(['ticket', 'update', 'file-1', '--labels', ''], deps)).toBe(0)
    written = await readFile(path, 'utf8')
    expect(written).not.toContain('labels =')
    expect(written).toContain('replacement body')
    expect(out).toContain('ticket updated: file:file-1')
  })

  test('new write failures name self, missing blocker, unknown target, and invalid fields', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    const { deps, err } = sessionlessDeps()
    await runCli(['ticket', 'create', 'Target', '--body', bodyFile], deps)

    expect(await runCli(['ticket', 'block', 'file-1', 'file-1'], deps)).toBe(1)
    expect(err.at(-1)).toContain('file-1')
    expect(await runCli(['ticket', 'block', 'file-1', 'file-404'], deps)).toBe(1)
    expect(err.at(-1)).toContain('file-404')
    expect(await runCli(['ticket', 'update', 'file-404', '--title', 'New'], deps)).toBe(1)
    expect(err.at(-1)).toContain('file-404')
    expect(await runCli(['ticket', 'update', 'file-1', '--title', '   '], deps)).toBe(1)
    expect(err.at(-1)).toContain('title')
    expect(await readFile(join(tmp, 'tickets', 'triage', 'file-1.md'), 'utf8')).not.toContain(
      'blockedBy',
    )
  })

  test('update resolves an autobuild worktree cwd back to the main tracker', async () => {
    await writeRepo('[tickets]\nsource = "file"\n')
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    const { deps } = sessionlessDeps()
    await runCli(['ticket', 'create', 'Original', '--body', bodyFile], deps)
    deps.workspacePath = join(tmp, 'linked-worktree')

    expect(await runCli(['ticket', 'update', 'file-1', '--title', 'From worktree'], deps)).toBe(0)
    expect(
      await readFile(join(tmp, '.autobuild', 'tickets', 'triage', 'file-1.md'), 'utf8'),
    ).toContain('title = "From worktree"')
  })

  test('unknown ticket ids exit nonzero and name the id', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    for (const argv of [
      ['ticket', 'show', 'file-404'],
      ['ticket', 'move', 'file-404', 'Ready'],
    ]) {
      const { deps, err } = sessionlessDeps()
      expect(await runCli(argv, deps)).toBe(1)
      expect(err.join('\n')).toContain('file-404')
      expect(err.join('\n')).toContain('configured file ticket source')
    }
  })

  test('ticket subcommands share diagnostics without sharing flag vocabularies', async () => {
    const cases: Array<{ argv: string[]; diagnostic: string }> = [
      {
        argv: ['ticket', 'list', '--json', '--json'],
        diagnostic: '--json may be supplied only once',
      },
      {
        argv: ['ticket', 'create', 'Title', '--body', '--labels', 'api'],
        diagnostic: '--body requires a value, got "--labels"',
      },
      {
        argv: ['ticket', 'show', 'file-1', '--state', 'Ready'],
        diagnostic: 'unknown flag --state',
      },
      {
        argv: ['ticket', 'update', 'file-1', '--json'],
        diagnostic: 'usage: ab ticket update',
      },
      {
        argv: ['ticket', 'create', 'Title', '--body', 'spec.md', '--json', '--json'],
        diagnostic: '--json may be supplied only once',
      },
      {
        argv: ['ticket', 'block', 'file-1', 'file-2', '--json', '--json'],
        diagnostic: '--json may be supplied only once',
      },
      {
        argv: ['ticket', 'block', 'file-1', 'file-2', '--force'],
        diagnostic: 'unknown flag --force',
      },
    ]

    for (const { argv, diagnostic } of cases) {
      const { deps, err, out } = sessionlessDeps()
      expect(await runCli(argv, deps)).toBe(1)
      expect(err.join('\n')).toContain(diagnostic)
      expect(err.join('\n')).toContain('usage: ab ticket create')
      expect(err.join('\n')).toContain('usage: ab ticket move')
      expect(out).toEqual([])
    }
  })

  test('malformed argv and unknown subcommands print every ticket form', async () => {
    const cases = [
      ['ticket'],
      ['ticket', 'create', 'a', 'title'],
      ['ticket', 'frobnicate'],
      ['ticket', 'create', 'Title', '--body', 'spec.md', '--state'],
      ['ticket', 'create', 'Title', '--body', 'spec.md', '--state', ''],
      ['ticket', 'list', 'extra'],
      ['ticket', 'list', '--state'],
      ['ticket', 'list', '--state', '--json'],
      ['ticket', 'list', '--json', '--json'],
      ['ticket', 'show'],
      ['ticket', 'show', 'one', 'two'],
      ['ticket', 'move', 'file-1'],
      ['ticket', 'move', 'file-1', 'Ready', 'extra'],
      ['ticket', 'show', 'file-1', '--state', 'Ready'],
      ['ticket', 'update', 'file-1'],
      ['ticket', 'update', 'file-1', '--title', 'x', 'extra'],
      ['ticket', 'update', 'file-1', '--state', 'Done'],
      ['ticket', 'block', 'file-1'],
      ['ticket', 'block', 'file-1', ','],
      ['ticket', 'block', 'file-1', 'file-2', 'extra'],
      ['ticket', 'unblock', 'file-1', ','],
      ['ticket', 'unblock', 'file-1', 'file-2', '--force'],
    ]
    for (const argv of cases) {
      const { deps, err, out } = sessionlessDeps()
      expect(await runCli(argv, deps)).toBe(1)
      const usage = err.join('\n')
      for (const form of [
        'ab ticket create',
        'ab ticket update',
        'ab ticket block',
        'ab ticket unblock',
        'ab ticket list',
        'ab ticket show',
        'ab ticket move',
      ]) {
        expect(usage).toContain(form)
      }
      expect(out).toEqual([])
    }
  })
})

describe('ab ticket states / state create', () => {
  const tickets = (over: Partial<TicketsConfig> = {}): TicketsConfig =>
    ({ source: 'file', readyState: 'ready', labels: [], ...over }) as TicketsConfig

  test('states prints the table, and --json is exactly one bare array', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    await abTicket(['state', 'create', 'icebox', '--about', 'Worth doing, not now'], cliOpts(tmp))
    const human: string[] = []
    await abTicket(['states'], cliOpts(tmp, human))
    expect(human).toEqual([
      'triage  triage,create,proposal  0 tickets',
      'ready   ready                   0 tickets',
      'doing   claimed                 0 tickets',
      'done    done                    0 tickets',
      'icebox  none                    0 tickets  Worth doing, not now',
    ])
    const json: string[] = []
    await abTicket(['states', '--json'], cliOpts(tmp, json))
    expect(JSON.parse(json.join('\n'))).toEqual([
      { name: 'triage', roles: ['triage', 'create', 'proposal'], tickets: 0 },
      { name: 'ready', roles: ['ready'], tickets: 0 },
      { name: 'doing', roles: ['claimed'], tickets: 0 },
      { name: 'done', roles: ['done'], tickets: 0 },
      { name: 'icebox', roles: [], tickets: 0, about: 'Worth doing, not now' },
    ])
    expect(json).toHaveLength(1)
  })

  test('backlog and rejected appear in the roles column, rows in workflow order', async () => {
    await writeRepo(`${FILE_TICKETS_TOML}backlogState = "backlog"\nrejectedState = "rejected"\n`)
    await abTicket(['state', 'create', 'rejected'], cliOpts(tmp))
    await abTicket(['state', 'create', 'icebox'], cliOpts(tmp))
    await abTicket(['state', 'create', 'backlog'], cliOpts(tmp))
    const json: string[] = []
    await abTicket(['states', '--json'], cliOpts(tmp, json))
    expect(
      (JSON.parse(json.join('\n')) as Array<{ name: string; roles: string[] }>).map(
        ({ name, roles }) => [name, roles],
      ),
    ).toEqual([
      ['triage', ['triage', 'create', 'proposal']],
      ['backlog', ['backlog']],
      ['ready', ['ready']],
      ['doing', ['claimed']],
      ['done', ['done']],
      ['rejected', ['rejected']],
      ['icebox', []],
    ])
    expect(stateRoles(tickets({ backlogState: 'Icebox' }), ['icebox']).get('icebox')).toEqual([
      'backlog',
    ])
    // A state merely named backlog holds no role while the key is unset.
    expect(stateRoles(tickets(), ['backlog']).get('backlog')).toEqual([])
  })

  test('move --role resolves the configured state; an unset role names the key', async () => {
    await writeRepo(`${FILE_TICKETS_TOML}backlogState = "icebox"\n`)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    await abTicketCreate({ targetRepo: tmp, title: 'Later', bodyFile, env: {}, stdout: () => {} })
    const out: string[] = []
    await abTicket(['move', 'file-1', '--role', 'backlog'], cliOpts(tmp, out))
    expect(out.at(-1)).toContain('ticket moved: file:file-1 (icebox)')
    await expect(abTicket(['move', 'file-1', '--role', 'rejected'], cliOpts(tmp))).rejects.toThrow(
      'set [tickets].rejectedState',
    )
    await expect(abTicket(['move', 'file-1', '--role', 'doing'], cliOpts(tmp))).rejects.toThrow(
      'unknown --role "doing"',
    )
    await expect(
      abTicket(['move', 'file-1', 'ready', '--role', 'backlog'], cliOpts(tmp)),
    ).rejects.toThrow('ab ticket move <id> (<state> | --role')
    await expect(abTicket(['move', 'file-1'], cliOpts(tmp))).rejects.toThrow('usage')
    await abTicket(['move', 'file-1', '--role', 'ready', '--json'], cliOpts(tmp, out))
    expect(JSON.parse(out.at(-1)!).state).toBe('ready')
  })

  test('show names a rejected blocker in text and JSON', async () => {
    await writeRepo(`${FILE_TICKETS_TOML}rejectedState = "rejected"\n`)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    for (const title of ['One', 'Two', 'Three'])
      await abTicketCreate({ targetRepo: tmp, title, bodyFile, env: {}, stdout: () => {} })
    await abTicket(['block', 'file-3', 'file-1,file-2'], cliOpts(tmp))
    await abTicket(['move', 'file-1', '--role', 'rejected'], cliOpts(tmp))
    const text: string[] = []
    await abTicket(['show', 'file-3'], cliOpts(tmp, text))
    expect(text).toContain('  blocked by: file-1 (rejected), file-2')
    const json: string[] = []
    await abTicket(['show', 'file-3', '--json'], cliOpts(tmp, json))
    expect(JSON.parse(json.join('\n')).blockers).toEqual([
      { id: 'file-1', exists: true, resolved: false, state: 'rejected', rejected: true },
      { id: 'file-2', exists: true, resolved: false, state: 'triage', rejected: false },
    ])
  })

  test('state create is idempotent, reports purpose updates, and feeds ticket move', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    await abTicketCreate({ targetRepo: tmp, title: 'Later', bodyFile, env: {}, stdout: () => {} })
    const out: string[] = []
    await abTicket(['state', 'create', 'icebox'], cliOpts(tmp, out))
    await abTicket(['state', 'create', 'icebox'], cliOpts(tmp, out))
    await abTicket(['state', 'create', 'icebox', '--about', 'Parked'], cliOpts(tmp, out))
    await abTicket(['state', 'create', 'ready'], cliOpts(tmp, out))
    expect(out).toEqual([
      'ticket state created: icebox',
      'ticket state already exists: icebox',
      'ticket state already exists: icebox (purpose updated)',
      'ticket state already exists: ready',
    ])
    const json: string[] = []
    await abTicket(['state', 'create', 'icebox', '--json'], cliOpts(tmp, json))
    expect(JSON.parse(json.join('\n'))).toEqual({
      name: 'icebox',
      roles: [],
      tickets: 0,
      about: 'Parked',
      created: false,
    })
    const moved: string[] = []
    await abTicket(['move', 'file-1', 'icebox'], cliOpts(tmp, moved))
    expect(moved[0]).toContain('(icebox)')
  })

  test('invalid names and usage errors create nothing', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    await expect(abTicket(['state', 'create', 'Ice Box'], cliOpts(tmp))).rejects.toThrow(
      'lowercase letters, digits, and hyphens',
    )
    expect(existsSync(join(tmp, 'tickets', 'Ice Box'))).toBe(false)
    for (const argv of [
      ['state', 'create'],
      ['state', 'create', 'a', 'b'],
      ['state', 'create', 'a', '--about', ' '],
      ['state', 'delete', 'a'],
      ['state'],
      ['states', 'extra'],
    ]) {
      await expect(abTicket(argv, cliOpts(tmp))).rejects.toThrow('usage: ab ticket')
    }
  })

  test('a source without the optional methods fails naming the source and operation', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bare = (): TicketSource =>
      Object.defineProperty(Object.create(new FakeTicketSource()), 'name', { value: 'linear' })
    const factoryOpts = { ...cliOpts(tmp), sourceFactory: bare }
    await expect(abTicket(['states'], factoryOpts)).rejects.toThrow(
      'ticket source "linear" does not support state discovery (ab ticket states)',
    )
    await expect(abTicket(['state', 'create', 'icebox'], factoryOpts)).rejects.toThrow(
      'ticket source "linear" does not support state creation (ab ticket state create)',
    )
  })
})

function cliOpts(targetRepo: string, out: string[] = []) {
  return { targetRepo, env: {}, stdout: (line: string) => out.push(line), stderr: () => {} }
}

describe('ticket metadata CLI', () => {
  test('create, metadata-only update and tree JSON use the complete source', async () => {
    await writeRepo(`baseBranch = "trunk"\n${FILE_TICKETS_TOML}`)
    const body = join(tmp, 'spec.md')
    await writeFile(body, 'spec')
    const source = new FakeTicketSource()
    const out: string[] = []
    const opts = {
      targetRepo: tmp,
      env: {},
      stdout: (line: string) => out.push(line),
      stderr: () => {},
      sourceFactory: () => source,
    }
    await abTicket(['create', 'Node', '--body', body, '--kind', 'node', '--json'], opts)
    const node = JSON.parse(out.pop()!)
    expect(node.kind).toBe('node')
    await abTicket(['create', 'Child', '--body', body, '--target', node.ref.id, '--json'], opts)
    const child = JSON.parse(out.pop()!)
    expect(child.target).toBe(node.ref.id)
    await source.transition(child.ref.id, 'Done')
    await abTicket(['tree', '--json'], opts)
    const tree = JSON.parse(out.pop()!)
    expect(tree.root).toBe('trunk')
    expect(tree.children[0].children[0].ticket.state).toBe('Done')
    await abTicket(['show', child.ref.id], opts)
    expect(out.join('\n')).toContain(`target:  ${node.ref.id}`)
    out.length = 0
    await abTicket(['update', child.ref.id, '--no-target', '--json'], opts)
    expect(JSON.parse(out.pop()!).target).toBeUndefined()
    await abTicket(['update', node.ref.id, '--kind', 'work'], opts)
    expect((await source.get(node.ref.id))!.kind).toBe('work')
  })

  test('--assignees and createAssignee assign github tickets, and show and JSON read them', async () => {
    await writeRepo('[tickets]\nsource = "github"\ncreateAssignee = "me"\n')
    const body = join(tmp, 'spec.md')
    await writeFile(body, 'spec')
    const issues = new FakeGitHubIssues()
    for (const login of ['alice', 'bob', 'carol']) issues.assignable.add(login)
    const source = new GitHubTicketSource({
      transport: issues.transportAs('alice'),
      repository: issues.repository,
      lifecycle: {
        triage: 'triage',
        ready: 'ready',
        doing: 'doing',
        done: 'done',
        create: 'triage',
        proposal: 'triage',
      },
      readyLabels: [],
    })
    const out: string[] = []
    const opts = {
      targetRepo: tmp,
      env: {},
      stdout: (line: string) => out.push(line),
      stderr: () => {},
      sourceFactory: () => source,
    }
    // The configured default: the credential owner.
    await abTicket(['create', 'Default', '--body', body], opts)
    expect(out.pop()).toContain('— assigned to alice')
    await abTicket(['create', 'Default', '--body', body, '--json'], opts)
    const defaulted = JSON.parse(out.pop()!)
    expect(defaulted.assignees).toEqual(['alice'])
    // Explicit assignees replace the default; '' creates an unassigned ticket.
    await abTicket(
      ['create', 'Explicit', '--body', body, '--assignees', 'bob,carol', '--json'],
      opts,
    )
    expect(JSON.parse(out.pop()!).assignees).toEqual(['bob', 'carol'])
    await abTicket(['create', 'Nobody', '--body', body, '--assignees', '', '--json'], opts)
    const nobody = JSON.parse(out.pop()!)
    expect(nobody.assignees).toEqual([])
    expect(issues.issue(Number(nobody.ref.id))?.assignees).toEqual([])

    // Update replaces the set, '' clears it, and omission leaves it alone.
    await abTicket(['update', nobody.ref.id, '--assignees', 'carol,me', '--json'], opts)
    expect(JSON.parse(out.pop()!).assignees).toEqual(['carol', 'alice'])
    await abTicket(['update', nobody.ref.id, '--title', 'Renamed', '--json'], opts)
    expect(JSON.parse(out.pop()!).assignees).toEqual(['carol', 'alice'])
    await abTicket(['show', nobody.ref.id], opts)
    expect(out).toContain('  assignees: carol, alice')
    out.length = 0
    await abTicket(['update', nobody.ref.id, '--assignees', ''], opts)
    await abTicket(['show', nobody.ref.id], opts)
    expect(out.some((line) => line.startsWith('  assignees:'))).toBe(false)
    await abTicket(['show', nobody.ref.id, '--json'], opts)
    expect(JSON.parse(out.pop()!).assignees).toEqual([])
    await abTicket(['list', '--state', 'triage', '--json'], opts)
    const listed = new Map(
      (JSON.parse(out.pop()!) as Ticket[]).map((ticket) => [ticket.ref.id, ticket.assignees]),
    )
    expect(listed.get(defaulted.ref.id)).toEqual(['alice'])
    expect(listed.get(nobody.ref.id)).toEqual([])

    // An unassignable user writes nothing.
    const before = issues.issueCount()
    await expect(
      abTicket(['create', 'Ghost', '--body', body, '--assignees', 'ghost'], opts),
    ).rejects.toThrow('"ghost" cannot be assigned issues in acme/widgets')
    expect(issues.issueCount()).toBe(before)
  })

  test('kind and target commands and tree JSON work against the github source', async () => {
    await writeRepo('baseBranch = "trunk"\n[tickets]\nsource = "github"\n')
    const body = join(tmp, 'spec.md')
    await writeFile(body, 'spec')
    const issues = new FakeGitHubIssues()
    const source = new GitHubTicketSource({
      transport: issues.transport,
      repository: issues.repository,
      lifecycle: {
        triage: 'triage',
        ready: 'ready',
        doing: 'doing',
        done: 'done',
        create: 'triage',
        proposal: 'triage',
      },
      readyLabels: [],
    })
    const out: string[] = []
    const opts = {
      targetRepo: tmp,
      env: {},
      stdout: (line: string) => out.push(line),
      stderr: () => {},
      sourceFactory: () => source,
    }
    await abTicket(['create', 'Node', '--body', body, '--kind', 'node', '--json'], opts)
    const node = JSON.parse(out.pop()!)
    expect(node.kind).toBe('node')
    expect(issues.issue(Number(node.ref.id))?.labels).toEqual(['node'])
    await abTicket(['create', 'Other node', '--body', body, '--kind', 'node', '--json'], opts)
    const other = JSON.parse(out.pop()!)
    await abTicket(['create', 'Child', '--body', body, '--target', node.ref.id, '--json'], opts)
    const child = JSON.parse(out.pop()!)
    expect(child.target).toBe(node.ref.id)
    expect(issues.subIssues(Number(node.ref.id))).toEqual([Number(child.ref.id)])
    const group = issues.fileIssue({ title: 'Grouping' })
    await abTicket(['create', 'Grouped', '--body', body, '--json'], opts)
    const grouped = JSON.parse(out.pop()!)
    issues.uiAddSubIssue(group, Number(grouped.ref.id))

    await abTicket(['tree', '--json'], opts)
    const tree = JSON.parse(out.pop()!)
    expect(tree.root).toBe('trunk')
    const roots = tree.children.map(
      (entry: { ticket: { ref: { id: string } } }) => entry.ticket.ref.id,
    )
    expect(roots).toEqual([node.ref.id, other.ref.id, String(group), grouped.ref.id].sort())
    const nodeEntry = tree.children.find(
      (entry: { ticket: { ref: { id: string } } }) => entry.ticket.ref.id === node.ref.id,
    )
    expect(nodeEntry.ticket.kind).toBe('node')
    expect(
      nodeEntry.children.map((entry: { ticket: { ref: { id: string } } }) => entry.ticket.ref.id),
    ).toEqual([child.ref.id])

    await abTicket(['update', child.ref.id, '--target', other.ref.id, '--json'], opts)
    expect(JSON.parse(out.pop()!).target).toBe(other.ref.id)
    expect(issues.subIssues(Number(other.ref.id))).toEqual([Number(child.ref.id)])
    await expect(abTicket(['update', other.ref.id, '--kind', 'work'], opts)).rejects.toThrow(
      `cannot change node ${other.ref.id} to work: ticket ${child.ref.id} targets it`,
    )
    await abTicket(['update', child.ref.id, '--no-target', '--json'], opts)
    expect(JSON.parse(out.pop()!).target).toBeUndefined()
    expect(issues.subIssues(Number(other.ref.id))).toEqual([])
    await abTicket(['update', other.ref.id, '--kind', 'work'], opts)
    expect((await source.get(other.ref.id))!.kind).toBe('work')
    expect(issues.issue(Number(other.ref.id))?.labels).toEqual([])
  })

  test('invalid kind, blank ids and conflicting flags fail before writes', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const source = new FakeTicketSource()
    const ticket = await source.create({ title: 'Work', body: 'spec' })
    const opts = {
      targetRepo: tmp,
      env: {},
      stdout: () => {},
      stderr: () => {},
      sourceFactory: () => source,
    }
    for (const flags of [
      ['--kind', 'other'],
      ['--target', '  '],
      ['--target', 'x', '--no-target'],
    ])
      await expect(abTicket(['update', ticket.ref.id, ...flags], opts)).rejects.toThrow()
    expect(source.updates).toHaveLength(0)
  })
})

describe('[tickets].createLabels on ab ticket create', () => {
  const GITHUB_LIFECYCLE = {
    triage: 'triage',
    ready: 'ready',
    doing: 'doing',
    done: 'done',
    create: 'triage',
    proposal: 'triage',
  }

  async function createJson(
    opts: Parameters<typeof abTicket>[1] & { stdout: (line: string) => void },
    out: string[],
    args: string[],
  ): Promise<Ticket> {
    const body = join(tmp, 'spec.md')
    await writeFile(body, 'spec')
    await abTicket(['create', ...args, '--body', body, '--json'], opts)
    return JSON.parse(out.pop()!) as Ticket
  }

  test('file: created tickets carry the creation labels, unioned with --labels', async () => {
    await writeRepo(`${FILE_TICKETS_TOML}createLabels = ["autobuild"]\n`)
    const { FileTicketSource } = await import('../ports/tickets/file')
    const source = new FileTicketSource({ dir: join(tmp, 'tickets') })
    const out: string[] = []
    const opts = {
      targetRepo: tmp,
      env: {},
      stdout: (line: string) => out.push(line),
      stderr: () => {},
      sourceFactory: () => source,
    }
    const configured = await createJson(opts, out, ['Configured'])
    const union = await createJson(opts, out, ['Union', '--labels', 'bug'])
    const explicit = await createJson(opts, out, ['Explicit', '--labels', 'autobuild,bug'])
    const reread = new FileTicketSource({ dir: join(tmp, 'tickets') })
    expect((await reread.get(configured.ref.id))?.labels).toEqual(['autobuild'])
    expect((await reread.get(union.ref.id))?.labels).toEqual(['bug', 'autobuild'])
    expect((await reread.get(explicit.ref.id))?.labels).toEqual(['autobuild', 'bug'])
  })

  test('github: created issues carry the creation labels, unioned with --labels', async () => {
    await writeRepo('[tickets]\nsource = "github"\ncreateLabels = ["autobuild"]\n')
    const issues = new FakeGitHubIssues()
    const source = new GitHubTicketSource({
      transport: issues.transport,
      repository: issues.repository,
      lifecycle: GITHUB_LIFECYCLE,
      readyLabels: [],
    })
    const out: string[] = []
    const opts = {
      targetRepo: tmp,
      env: {},
      stdout: (line: string) => out.push(line),
      stderr: () => {},
      sourceFactory: () => source,
    }
    expect(issues.label('autobuild')).toBeUndefined()
    const configured = await createJson(opts, out, ['Configured'])
    const union = await createJson(opts, out, ['Union', '--labels', 'bug'])
    // A label missing from the repository is created on demand.
    expect(issues.label('autobuild')).toBeDefined()
    // triage is an open issue with no state label.
    expect(issues.issue(Number(configured.ref.id))!.labels).toEqual(['autobuild'])
    expect([...issues.issue(Number(union.ref.id))!.labels].sort()).toEqual(['autobuild', 'bug'])
    expect(union.labels).toEqual(['bug', 'autobuild'])
  })

  test('import keeps the exported labels and never adds the creation labels', async () => {
    await writeRepo(`${FILE_TICKETS_TOML}createLabels = ["autobuild"]\n`)
    const { FileTicketSource } = await import('../ports/tickets/file')
    const { exportTickets } = await import('../ports/tickets/migration')
    const { MemoryBuildStore } = await import('../store/memory')
    const original = new FileTicketSource({ dir: join(tmp, 'old') })
    await original.create({ title: 'Plain', body: 'spec' }, { idempotencyKey: 'plain' })
    await original.create(
      { title: 'Labelled', body: 'spec', labels: ['bug'] },
      { idempotencyKey: 'labelled' },
    )
    const dir = join(tmp, 'export')
    await exportTickets({ source: original, repo: 'https://example.test/owner/repo', dir })
    const target = new FileTicketSource({ dir: join(tmp, 'tickets') })
    await abTicket(['import', dir], {
      targetRepo: tmp,
      env: {},
      exec: async (cmd: string[]) => ({
        stdout: cmd.includes('remote.origin.url')
          ? 'https://example.test/owner/repo.git'
          : `${join(tmp, '.git')}\n${join(tmp, '.git')}\n${tmp}\n`,
        stderr: '',
        exitCode: 0,
      }),
      stdout: () => {},
      stderr: () => {},
      openStore: () => new MemoryBuildStore(),
      sourceFactory: () => target,
    })
    const imported = await target.listAll()
    expect(
      Object.fromEntries(imported.tickets.map((ticket) => [ticket.title, ticket.labels])),
    ).toEqual({ Plain: [], Labelled: ['bug'] })
  })
})

describe('ticket issue links on a source without support', () => {
  test('create and update refuse, name the source, and write nothing', async () => {
    await writeRepo(FILE_TICKETS_TOML)
    const bodyFile = join(tmp, 'spec.md')
    await writeFile(bodyFile, 'body\n')
    const created: Parameters<typeof fakeFactory>[0] = {}
    await expect(
      abTicketCreate({
        targetRepo: tmp,
        title: 'Linked',
        bodyFile,
        issueLinks: [{ issue: 824, intent: 'closes' }],
        env: {},
        stdout: () => {},
        sourceFactory: fakeFactory(created),
      }),
    ).rejects.toThrow('fake ticket source cannot store issue links; nothing was written')
    expect(created.draft).toBeUndefined()

    await expect(
      abTicketUpdate({
        targetRepo: tmp,
        id: 'fake-1',
        issueLinks: [],
        env: {},
        stdout: () => {},
        sourceFactory: fakeFactory(created),
      }),
    ).rejects.toThrow('fake ticket source cannot store issue links')
    expect(created.update).toBeUndefined()
  })
})

describe('ab ticket edit', () => {
  test('edits a github ticket, which has no guarded writes', async () => {
    await writeRepo('[tickets]\nsource = "github"\n')
    const issues = new FakeGitHubIssues()
    const source = new GitHubTicketSource({
      transport: issues.transport,
      repository: issues.repository,
      lifecycle: {
        triage: 'triage',
        ready: 'ready',
        doing: 'doing',
        done: 'done',
        create: 'triage',
        proposal: 'triage',
      },
      readyLabels: [],
    })
    const ticket = await source.create({ title: 'Original', body: 'spec\n' })
    const out: string[] = []
    await abTicket(['edit', ticket.ref.id], {
      targetRepo: tmp,
      env: { EDITOR: 'editor' },
      stdout: (line) => out.push(line),
      stderr: () => {},
      sourceFactory: () => source,
      editorRunner: async (_, path) => {
        await writeFile(path, (await readFile(path, 'utf8')).replace('Original', 'Edited'))
        return 0
      },
    })
    expect(out).toEqual([`ticket edit complete: github:${ticket.ref.id}`])
    expect(issues.issue(Number(ticket.ref.id))?.title).toBe('Edited')
  })
})

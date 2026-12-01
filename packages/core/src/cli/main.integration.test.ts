/**
 * `runCli` routing tests (SPEC §8.2): argv dispatch, exit codes, errors as
 * agent feedback on stderr — plus a full walk of §8.7's implementer session
 * (context → observe → done) over fakes, asserting the final event sequence.
 */
import { afterEach, beforeEach, describe, expect, test } from 'bun:test'
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { existsSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { DISPATCHER, KERNEL, agentActor, humanActor } from '../events/envelope'
import { FakeForge } from '../ports/forge/fake'
import { openLocalStore } from '../store/local/store'
import { MemoryBuildStore } from '../store/memory'
import type { BuildStore } from '../store/types'
import { steppingClock } from '../testing/fixed'
import { bulkControlRepository } from './bulk-control'
import {
  buildControlConfirmation,
  isSessionlessInvocation,
  runCli,
  SESSIONLESS_COMMANDS,
} from './main'
import {
  BRANCH,
  BUILD,
  commitFile,
  initBareOrigin,
  initWorkspaceRepo,
  makeDeps,
  makeEnv,
  runGit,
  seedStore,
  withFailingAppend,
  type TestDeps,
} from './testkit'

let tmp: string
let store: MemoryBuildStore

beforeEach(async () => {
  tmp = await mkdtemp(join(tmpdir(), 'ab-main-'))
  store = await seedStore()
})

afterEach(async () => {
  await rm(tmp, { recursive: true, force: true })
  await store.close()
})

function deps(): TestDeps {
  return makeDeps({ store, env: makeEnv({ phase: 'plan', round: 1 }) })
}

describe('runCli — routing and exit codes', () => {
  test('no arguments prints help to stderr and exits 1', async () => {
    const d = deps()
    expect(await runCli([], d)).toBe(1)
    expect(d.err.join('\n')).toContain('ab — agent-driven software delivery')
    expect(d.out).toEqual([])
  })

  test('help prints the layered command overview to stdout and exits 0', async () => {
    const d = deps()
    expect(await runCli(['help'], d)).toBe(0)
    const help = d.out.join('\n')
    for (const command of [
      'ab context',
      'ab artifact',
      'ab observe',
      'ab done',
      'ab verdict',
      'ab escalate',
    ]) {
      expect(help).toContain(command)
    }
    expect(help).not.toContain('ab artifact put')
    expect(help).not.toContain('ab server')
  })

  test('ticket help documents every source-agnostic ticket operation', async () => {
    const d = deps()
    expect(await runCli(['help', 'ticket'], d)).toBe(0)
    const help = d.out.join('\n')
    for (const form of [
      'ab ticket create <title> --body <file> [--state <state>] [--labels a,b] [--blocked-by id,id] [--issues N[:refs],...] [--priority urgent|high|normal|low] [--assignees a,b] [--kind work|node] [--target <id> | --no-target] [--json]',
      'ab ticket tree [--json]',
      'ab ticket edit <id>',
      'ab ticket update <id> [--kind work|node] [--target <id> | --no-target] [--title <title>] [--body <file>] [--labels a,b] [--issues N[:refs],...] [--priority urgent|high|normal|low] [--assignees a,b] [--expected-revision <opaque>] [--json]',
      'ab ticket block <id> <blocker-id[,blocker-id...]> [--expected-revision <opaque>] [--json]',
      'ab ticket unblock <id> <blocker-id[,blocker-id...]> [--expected-revision <opaque>] [--json]',
      'ab ticket list [--state <state>] [--labels a,b] [--json]',
      'ab ticket search <query> [--state <state>] [--labels a,b] [--limit <n>] [--cursor <cursor>] [--json]',
      'ab ticket show <id> [--store <ref>] [--json]',
      'ab ticket move <id> (<state> | --role triage|ready|backlog|rejected) [--expected-revision <opaque>] [--json]',
      'ab ticket states [--json]',
      'ab ticket state create <name> [--about <text>] [--json]',
      'ab ticket attach <id> <kind> <path> [--name <name>] [--store <ref>] [--json]',
      'ab ticket asset get <id> <kind> <name> <dest> [--rev <n>] [--store <ref>] [--json]',
      'ab ticket asset rm <id> <kind> <name> [--store <ref>] [--json]',
    ]) {
      expect(help).toContain(form)
    }
    expect(help).toContain('--state overrides [tickets].createState')
    expect(help).toContain('passed through unchanged and validated by the source')
    expect(help).toContain('same ready criteria as dispatch')
    expect(help).toContain('show one ticket, including its body/spec')
    expect(help).toContain('the first id is always the ticket being changed')
  })

  test('detailed help documents status and every sessionless build-control command', async () => {
    const d = deps()
    for (const command of [
      'repository',
      'builds',
      'build',
      'pause',
      'resume',
      'hold',
      'land',
      'priority',
      'answer',
      'abort',
    ]) {
      expect(await runCli(['help', command], d)).toBe(0)
    }
    const help = d.out.join('\n')
    expect(help).toContain('ab repository status [--json] [--store <ref>]')
    expect(help).toContain('repository pause off')
    expect(help).toContain('starts no dispatcher')
    expect(help).toContain('ab builds [--queued] [--all] [--json] [--store <ref>]')
    expect(help).toContain('ab build status <slug> [--events <n>] [--json] [--store <ref>]')
    expect(help).toContain('running, paused, blocked')
    for (const command of [
      'ab pause <slug>',
      'ab resume <slug>',
      'ab hold <slug>',
      'ab merge <slug>',
      'ab priority <slug> urgent|high|normal|low',
      'ab answer <slug>',
      'ab answer <slug> [<text>] --review-round-ceiling <n>',
      'ab answer <slug> [<text>] --dismiss',
      'ab answer <slug> [<text>] --revise-spec <file>',
      'ab answer <slug> [<text>] --revise-spec-from-ticket',
      'ab abort <slug>',
    ]) {
      expect(help).toContain(command)
    }
    expect(help).toContain('Leaves require an open escalation and restart from plan')
    expect(help).toContain('Idle collecting or verification-failed nodes need no escalation')
  })

  test('plugin help documents the sessionless diagnostics and contract verb', async () => {
    const d = deps()
    expect(await runCli(['help', 'plugin'], d)).toBe(0)
    const help = d.out.join('\n')
    expect(help).toContain('ab plugin list')
    expect(help).toContain('ab plugin doctor')
    expect(help).toContain(
      'ab plugin test <ticket-source|agent-runtime|workspace-provider|forge> <adapter>',
    )
    expect(help).toContain('AB_RUN_LIVE_PORT_CONTRACTS=1')
  })

  test('an unknown command prints the help and exits 1', async () => {
    const d = deps()
    expect(await runCli(['frobnicate'], d)).toBe(1)
    expect(d.err.join('\n')).toContain('unknown command "frobnicate"')
    expect(d.err.join('\n')).toContain('ab context')
  })

  test('an unknown flag is a usage error on stderr with exit 1', async () => {
    const d = deps()
    expect(await runCli(['done', '--force'], d)).toBe(1)
    expect(d.err.join('\n')).toContain('unknown flag --force')
  })

  test('errors surface as agent feedback: wrong verdict vocabulary names what is accepted', async () => {
    const d = makeDeps({ store, env: makeEnv({ phase: 'code-review', round: 1 }) })
    expect(await runCli(['verdict', 'pass'], d)).toBe(1)
    expect(d.err.join('\n')).toContain('code-review accepts: approve|revise|escalate')
  })

  test('verdict without a kind prints usage and exits 1', async () => {
    const d = makeDeps({ store, env: makeEnv({ phase: 'code-review' }) })
    expect(await runCli(['verdict'], d)).toBe(1)
    expect(d.err.join('\n')).toContain('usage: ab verdict <approve|revise|escalate|pass|fail|skip>')
  })

  const BUILD_SESSION_COMMANDS = [
    ['context', ['context']],
    ['artifact put', ['artifact', 'put', 'notes', 'notes.md']],
    ['artifact get', ['artifact', 'get', 'notes']],
    ['observe', ['observe', '--kind', 'followup', 'record this']],
    ['issue downgrade', ['issue', 'downgrade', '824', '--reason', 'partial']],
    ['done', ['done']],
    ['verdict', ['verdict', 'approve']],
    ['escalate', ['escalate', 'Which behavior is intended?']],
  ] as const

  test.each(BUILD_SESSION_COMMANDS)(
    'dependency-light ab %s reports complete build-session guidance',
    async (_label, argv) => {
      const out: string[] = []
      const err: string[] = []
      const code = await runCli([...argv], {
        workspacePath: tmp,
        stdout: (line) => out.push(line),
        stderr: (line) => err.push(line),
      })
      const result = { code, stdout: out.join('\n'), stderr: err.join('\n') }
      expect(result.code).toBe(1)
      expect(result.stdout).toBe('')
      expect(result.stderr).toContain(`'ab ${argv[0]}' runs inside a build session`)
      for (const name of ['AB_STORE', 'AB_BUILD', 'AB_PHASE', 'AB_SESSION']) {
        expect(result.stderr).toContain(name)
        expect(result.stderr).not.toContain(`${name} is not set`)
      }
    },
  )

  const HARVEST_SESSION_COMMANDS = [
    ['context', ['harvest', 'context']],
    ['submit', ['harvest', 'submit', 'proposals.json']],
    ['verdict', ['harvest', 'verdict', 'approve', '--notes', 'review.md']],
  ] as const

  test.each(HARVEST_SESSION_COMMANDS)(
    'dependency-light ab harvest %s reports complete harvest-session guidance',
    async (subcommand, argv) => {
      const out: string[] = []
      const err: string[] = []
      const code = await runCli([...argv], {
        workspacePath: tmp,
        stdout: (line) => out.push(line),
        stderr: (line) => err.push(line),
      })
      const result = { code, stdout: out.join('\n'), stderr: err.join('\n') }
      expect(result.code).toBe(1)
      expect(result.stdout).toBe('')
      expect(result.stderr).toContain(
        `'ab harvest ${subcommand}' runs inside a harvest agent session`,
      )
      for (const name of ['AB_STORE', 'AB_REPO', 'AB_HARVEST', 'AB_PHASE', 'AB_SESSION']) {
        expect(result.stderr).toContain(name)
        expect(result.stderr).not.toContain(`${name} is not set`)
      }
    },
  )

  test('build-session guidance keeps precedence where it did before argument parsing', async () => {
    for (const argv of [
      ['context', '--store', 'state'],
      ['done', '--json'],
      ['artifact', 'put', 'plan', 'plan.md', '--output', 'copy'],
    ]) {
      const err: string[] = []
      expect(
        await runCli(argv, {
          workspacePath: tmp,
          stdout: () => {},
          stderr: (line) => err.push(line),
        }),
      ).toBe(1)
      expect(err.join('\n')).toContain('runs inside a build session')
      expect(err.join('\n')).toContain('AB_SESSION')
    }
  })
})

describe('runCli — command-scoped flag contracts', () => {
  test('a flag accepted by one route is unknown on unrelated phase, nested, and sessionless routes', async () => {
    const cases: Array<{
      argv: string[]
      flag: string
      usage: string
    }> = [
      {
        argv: ['context', '--store', 'state'],
        flag: '--store',
        usage: 'usage: ab context [--json]',
      },
      {
        argv: ['done', '--json'],
        flag: '--json',
        usage: 'usage: ab done [--notes <file>]',
      },
      {
        argv: ['artifact', 'put', 'plan', 'plan.md', '--output', 'copy'],
        flag: '--output',
        usage: 'usage: ab artifact put <kind> <file>',
      },
      {
        argv: ['harvest', 'context', '--store', 'state'],
        flag: '--store',
        usage: 'usage: ab harvest context [--json]',
      },
      {
        argv: ['harvest', 'submit', 'proposals.json', '--json'],
        flag: '--json',
        usage: 'usage: ab harvest submit <proposals.json>',
      },
      {
        argv: ['harvest', 'verdict', 'approve', '--notes', 'review.md', '--report', 'report.md'],
        flag: '--report',
        usage: 'usage: ab harvest verdict',
      },
      {
        argv: ['repository', 'status', '--events', '2'],
        flag: '--events',
        usage: 'usage: ab repository status',
      },
      {
        argv: ['builds', '--notes', 'notes.md'],
        flag: '--notes',
        usage: 'usage: ab builds',
      },
      {
        argv: ['build', 'status', 'build-1', '--queued'],
        flag: '--queued',
        usage: 'usage: ab build status',
      },
      {
        argv: ['pause', 'build-1', '--events', '2'],
        flag: '--events',
        usage: 'usage: ab pause',
      },
      {
        argv: ['artifact', 'download', 'build-1', 'plan', '--output', 'plan.md', '--json'],
        flag: '--json',
        usage: 'usage: ab artifact download',
      },
      {
        argv: ['harvest', 'status', '--reason', 'why'],
        flag: '--reason',
        usage: 'usage: ab harvest status',
      },
      {
        argv: ['dispatch', '--notes', 'notes.md'],
        flag: '--notes',
        usage: 'usage: ab dispatch',
      },
    ]

    for (const { argv, flag, usage } of cases) {
      const d = deps()
      expect(await runCli(argv, d)).toBe(1)
      const feedback = d.err.join('\n')
      expect(feedback).toContain(`unknown flag ${flag}`)
      expect(feedback).toContain(usage)
      expect(d.out).toEqual([])
    }
  })

  test('duplicate singleton flags use the same usage-bearing error across routes', async () => {
    const cases: Array<{ argv: string[]; diagnostic: string; usage: string }> = [
      {
        argv: ['done', '--notes', 'one.md', '--notes', 'two.md'],
        diagnostic: '--notes may be supplied only once',
        usage: 'usage: ab done',
      },
      {
        argv: ['context', '--json', '--json'],
        diagnostic: '--json may be supplied only once',
        usage: 'usage: ab context',
      },
      {
        argv: ['repository', 'status', '--json', '--json'],
        diagnostic: '--json may be supplied only once',
        usage: 'usage: ab repository status',
      },
      {
        argv: ['builds', '--all', '--all'],
        diagnostic: '--all may be supplied only once',
        usage: 'usage: ab builds',
      },
      {
        argv: [
          'artifact',
          'download',
          'build-1',
          'plan',
          '--output',
          'one.md',
          '--output',
          'two.md',
        ],
        diagnostic: '--output may be supplied only once',
        usage: 'usage: ab artifact download',
      },
      {
        argv: ['dispatch', '--once', '--once'],
        diagnostic: '--once may be supplied only once',
        usage: 'usage: ab dispatch',
      },
    ]

    for (const { argv, diagnostic, usage } of cases) {
      const d = deps()
      expect(await runCli(argv, d)).toBe(1)
      expect(d.err.join('\n')).toContain(diagnostic)
      expect(d.err.join('\n')).toContain(usage)
      expect(d.out).toEqual([])
    }
  })

  test('flag-shaped values are rejected consistently before any handler runs', async () => {
    const cases: Array<{ argv: string[]; diagnostic: string; usage: string }> = [
      {
        argv: ['done', '--notes', '--report'],
        diagnostic: '--notes requires a value, got "--report"',
        usage: 'usage: ab done',
      },
      {
        argv: ['repository', 'status', '--store', '--json'],
        diagnostic: '--store requires a value, got "--json"',
        usage: 'usage: ab repository status',
      },
      {
        argv: ['builds', '--store', '--json'],
        diagnostic: '--store requires a value, got "--json"',
        usage: 'usage: ab builds',
      },
      {
        argv: ['harvest', 'status', '--events', '--json'],
        diagnostic: '--events requires a value, got "--json"',
        usage: 'usage: ab harvest status',
      },
    ]

    for (const { argv, diagnostic, usage } of cases) {
      const d = deps()
      expect(await runCli(argv, d)).toBe(1)
      expect(d.err.join('\n')).toContain(diagnostic)
      expect(d.err.join('\n')).toContain(usage)
      expect(d.out).toEqual([])
    }
  })

  test('no-flag forms reject flags and undocumented extra positionals', async () => {
    const cases = [
      { argv: ['help', 'extra', 'position'], usage: 'usage: ab help' },
      {
        argv: ['artifact', 'get', 'plan', 'extra'],
        usage: 'usage: ab artifact get',
      },
      {
        argv: ['harvest', 'submit', 'proposals.json', 'extra'],
        usage: 'usage: ab harvest submit',
      },
    ]

    for (const { argv, usage } of cases) {
      const d = deps()
      expect(await runCli(argv, d)).toBe(1)
      expect(d.err.join('\n')).toContain(usage)
      expect(d.out).toEqual([])
    }
  })
})

describe('SESSIONLESS_COMMANDS', () => {
  // Flat names route on this set; mixed namespaces route through
  // isSessionlessInvocation. runCli tests cannot see the pre-routing ambient
  // auth failure, so both classifiers and the real binary are exercised.
  test('contains the status and build-control commands', () => {
    for (const command of [
      'builds',
      'build',
      'watch',
      'wait',
      'repository',
      'pause',
      'resume',
      'hold',
      'land',
      'priority',
      'answer',
      'abort',
      'plugin',
    ]) {
      expect(SESSIONLESS_COMMANDS.has(command)).toBe(true)
    }
  })

  test('every literal formerly hardcoded in bin/ab.ts survives the lift', () => {
    for (const command of [
      'init',
      'upgrade',
      'update',
      'ticket',
      'dispatch',
      'help',
      '--help',
      '-h',
      '--version',
    ]) {
      expect(SESSIONLESS_COMMANDS.has(command)).toBe(true)
    }
  })

  test('session commands are absent — they require AB_* and must not route sessionless', () => {
    for (const command of ['context', 'done', 'verdict', 'escalate', 'observe', 'artifact']) {
      expect(SESSIONLESS_COMMANDS.has(command)).toBe(false)
    }
  })

  test('every sessionless verb routes to its own command — never phase-required or unknown', async () => {
    // The gap this closes (f_e67aeaef): a verb in SESSIONLESS_COMMANDS but
    // missing from the dispatch switch falls through to phase-required
    // routing outside a phase, i.e. is unreachable as an operator command.
    // Deps carry no exec seam, so verbs that would do real work fail fast at
    // their wiring check; verbs whose bare form probes the environment
    // (init, upgrade, update, models) are excluded — their own tests own
    // the routing assertion.
    for (const command of SESSIONLESS_COMMANDS) {
      if (command.startsWith('-') || ['init', 'upgrade', 'update', 'models'].includes(command)) {
        continue
      }
      const out: string[] = []
      const err: string[] = []
      await runCli([command], {
        workspacePath: '/no/sessionless/dependencies',
        stdout: (line) => out.push(line),
        stderr: (line) => err.push(line),
      })
      const output = [...out, ...err].join('\n')
      expect(output).not.toContain(`unknown command "${command}"`)
      expect(output).not.toContain('runs inside a build session')
      expect(output).not.toContain('runs inside a harvest agent session')
    }
  })

  test('only artifact download is sessionless inside the mixed artifact namespace', () => {
    expect(isSessionlessInvocation(['artifact', 'download'])).toBe(true)
    expect(isSessionlessInvocation(['artifact', 'put'])).toBe(false)
    expect(isSessionlessInvocation(['artifact', 'get'])).toBe(false)
    expect(isSessionlessInvocation(['artifact'])).toBe(false)
  })

  test('only harvest status is sessionless inside the mixed harvest namespace', () => {
    expect(isSessionlessInvocation(['harvest', 'status'])).toBe(true)
    expect(isSessionlessInvocation(['harvest', 'context'])).toBe(false)
    expect(isSessionlessInvocation(['harvest', 'submit'])).toBe(false)
    expect(isSessionlessInvocation(['harvest', 'verdict'])).toBe(false)
    expect(isSessionlessInvocation(['harvest'])).toBe(false)
  })
})

describe('runCli — read-only status routing', () => {
  /** Sessionless deps: no store, no env, no forge — exactly what bin/ab.ts's
   * sessionless branch passes. If these commands ever reach requireSession,
   * these tests fail with its AB_* error. */
  function sessionlessDeps(): {
    workspacePath: string
    stdout: (line: string) => void
    stderr: (line: string) => void
    exec: TestDeps['exec']
    processEnv: Record<string, string | undefined>
    out: string[]
    err: string[]
  } {
    const out: string[] = []
    const err: string[] = []
    return {
      workspacePath: tmp,
      stdout: (line) => out.push(line),
      stderr: (line) => err.push(line),
      exec: async () => ({ stdout: '', stderr: 'not a git repo', exitCode: 128 }),
      processEnv: { AB_STORE: join(tmp, 'store') },
      out,
      err,
    }
  }

  test('forge-clear routes with required arguments and refuses phase use', async () => {
    for (const argv of [
      ['repository', 'forge-clear'],
      ['repository', 'forge-clear', '--forge', 'github'],
    ]) {
      const d = sessionlessDeps()
      expect(await runCli(argv, d)).toBe(1)
      expect(d.err.join(' ')).toContain('--reason')
    }
    const d = sessionlessDeps()
    d.processEnv = { AB_BUILD: 'one', AB_SESSION: 'phase' }
    expect(
      await runCli(['repository', 'forge-clear', '--forge', 'github', '--reason', 'override'], d),
    ).toBe(1)
    expect(d.err.join(' ')).toContain('outside a build or harvest session')
  })

  test('ab repository status routes sessionless and reports empty-journal defaults', async () => {
    const d = sessionlessDeps()
    expect(await runCli(['repository', 'status', '--json'], d)).toBe(0)
    expect(d.err).toEqual([])
    expect(JSON.parse(d.out.join('\n'))).toEqual({
      repo: tmp,
      intake: true,
      paused: false,
      defaultAutoMerge: false,
      dispatcher: {
        state: 'absent',
        holder: null,
        expiredHolder: null,
        latestRun: null,
        latestStoppedRun: null,
      },
      operator: { presence: 'loaded', registrations: [] },
      sandboxes: [],
      upgradeStatus: {},
      dispatcherRunning: false,
      upgrades: { runs: {}, holds: {}, lineages: {}, rollbackIds: [] },
      publications: [],
      hooks: [],
    })
  })

  test('ab repository rejects missing/unknown subcommands and extra positionals', async () => {
    for (const argv of [
      ['repository'],
      ['repository', 'frobnicate'],
      ['repository', 'status', 'extra'],
    ]) {
      const d = sessionlessDeps()
      expect(await runCli(argv, d)).toBe(1)
      expect(d.err.join('\n')).toContain('usage: ab repository status')
      expect(d.out).toEqual([])
    }
  })

  test('ab builds routes with NO AB_* env — it never hits requireSession', async () => {
    const d = sessionlessDeps()
    expect(await runCli(['builds'], d)).toBe(0)
    expect(d.err.join('\n')).not.toContain('runs inside a build session')
    // An empty store for this repo: the honest empty line, naming the filter.
    expect(d.out.join('\n')).toContain('no active builds')
  })

  test('ab builds --all reports the widened filter in its empty line', async () => {
    const d = sessionlessDeps()
    expect(await runCli(['builds', '--all'], d)).toBe(0)
    expect(d.out.join('\n')).toContain('no builds for')
  })

  function injectedQueryDeps(queryStore: MemoryBuildStore) {
    const d = sessionlessDeps()
    const opened: Array<{ ref: string; token: string | undefined }> = []
    let closeCount = 0
    queryStore.close = async () => {
      closeCount += 1
    }
    return {
      deps: {
        ...d,
        processEnv: { AB_STORE: 'injected-query-store' },
        openStore: (ref: string, token?: string): BuildStore => {
          opened.push({ ref, token })
          return queryStore
        },
      },
      opened,
      closeCount: () => closeCount,
    }
  }

  test('all read-only query routes use and close the injected store', async () => {
    const queryStore = new MemoryBuildStore()
    await queryStore.createBuild({ slug: 'query-build', repo: tmp })
    await queryStore.append('query-build', {
      actor: KERNEL,
      type: 'runner.attached',
      payload: { instance: 'runner-1', host: 'host-1', resumedFromSeq: 0 },
    })
    const bytes = new Uint8Array([137, 80, 78, 71, 0, 255, 9])
    await queryStore.putArtifact('query-build', { kind: 'visual:query', content: bytes })
    await queryStore.ensureRepo(tmp)
    await queryStore.appendRepo(tmp, {
      actor: humanActor('operator'),
      type: 'dispatcher.pause-set',
      payload: { enabled: true },
    })
    const tracked = injectedQueryDeps(queryStore)

    expect(await runCli(['repository', 'status', '--json'], tracked.deps)).toBe(0)
    expect(JSON.parse(tracked.deps.out.join('\n'))).toMatchObject({ repo: tmp, paused: true })
    expect(tracked.closeCount()).toBe(1)

    tracked.deps.out.length = 0
    expect(await runCli(['builds'], tracked.deps)).toBe(0)
    expect(tracked.deps.err).toEqual([])
    expect(tracked.deps.out.join('\n')).toContain('query-build')
    expect(tracked.closeCount()).toBe(2)

    tracked.deps.out.length = 0
    expect(await runCli(['build', 'status', 'query-build'], tracked.deps)).toBe(0)
    expect(tracked.deps.err).toEqual([])
    expect(tracked.deps.out[0]).toBe('build query-build')
    expect(tracked.closeCount()).toBe(3)

    tracked.deps.out.length = 0
    const output = join(tmp, 'query-output', 'visual.png')
    expect(
      await runCli(
        ['artifact', 'download', 'query-build', 'visual:query@0', '--output', output],
        tracked.deps,
      ),
    ).toBe(0)
    expect(tracked.deps.err).toEqual([])
    expect(tracked.deps.out).toEqual([`downloaded visual:query@0 to ${output}`])
    expect(new Uint8Array(await Bun.file(output).bytes())).toEqual(bytes)
    expect(tracked.closeCount()).toBe(4)
    expect(tracked.opened).toEqual(
      Array.from({ length: 4 }, () => ({
        ref: join(tmp, 'injected-query-store'),
        token: undefined,
      })),
    )
  })

  test('status and artifact failures keep exact diagnostics and close injected stores', async () => {
    const queryStore = new MemoryBuildStore()
    await queryStore.createBuild({ slug: 'foreign-build', repo: '/other/repository' })
    const tracked = injectedQueryDeps(queryStore)

    const runFailure = async (argv: string[], diagnostic: string): Promise<void> => {
      tracked.deps.out.length = 0
      tracked.deps.err.length = 0
      const closesBefore = tracked.closeCount()
      expect(await runCli(argv, tracked.deps)).toBe(1)
      expect(tracked.deps.out).toEqual([])
      expect(tracked.deps.err).toEqual([diagnostic])
      expect(tracked.closeCount()).toBe(closesBefore + 1)
    }

    await runFailure(
      ['build', 'status', 'missing-status'],
      'no build "missing-status" in this store — run \'ab builds --all\' to list ' +
        "this repo's builds, or pass --store <ref> if it lives in another store",
    )
    await runFailure(
      ['build', 'status', 'foreign-build'],
      `build "foreign-build" belongs to repository "/other/repository", not "${tmp}"`,
    )

    const missingOutput = join(tmp, 'missing-artifact.bin')
    await runFailure(
      ['artifact', 'download', 'missing-artifact', 'plan', '--output', missingOutput],
      'no build "missing-artifact" in this store — run \'ab builds --all\' or pass --store <ref>',
    )
    expect(existsSync(missingOutput)).toBe(false)

    const foreignOutput = join(tmp, 'foreign-artifact.bin')
    await runFailure(
      ['artifact', 'download', 'foreign-build', 'plan', '--output', foreignOutput],
      `build "foreign-build" belongs to repository "/other/repository", not "${tmp}"`,
    )
    expect(existsSync(foreignOutput)).toBe(false)
    expect(tracked.opened).toHaveLength(4)
  })

  test('an unknown slug exits 1 and names the slug and how to list builds', async () => {
    const d = sessionlessDeps()
    expect(await runCli(['build', 'status', 'no-such-build'], d)).toBe(1)
    const err = d.err.join('\n')
    expect(err).toContain('no-such-build')
    expect(err).toContain('ab builds --all')
  })

  test('a non-positive or non-numeric --events count is an actionable error', async () => {
    for (const value of ['0', '-1', 'abc', '1.5']) {
      const d = sessionlessDeps()
      expect(await runCli(['build', 'status', 'b1', '--events', value], d)).toBe(1)
      expect(d.err.join('\n')).toContain('--events requires a positive integer')
    }
  })

  test('--events with no value is a usage error', async () => {
    const d = sessionlessDeps()
    expect(await runCli(['build', 'status', 'b1', '--events'], d)).toBe(1)
    expect(d.err.join('\n')).toContain('--events requires a value')
    expect(d.err.join('\n')).toContain('usage: ab build status')
  })

  test('--store with no value is a usage error', async () => {
    const d = sessionlessDeps()
    expect(await runCli(['builds', '--store'], d)).toBe(1)
    expect(d.err.join('\n')).toContain('--store requires a value')
  })

  // Without the flag-shaped-value guard this exits 0: --json is swallowed as
  // the store REF, a local store is created on demand in a directory named
  // "--json", and the caller who asked for JSON gets human text and a
  // plausible-looking empty list. A wrong answer beats an error only if you
  // never notice it.
  test('--store followed by another flag is an error, not a store named --json', async () => {
    const d = sessionlessDeps()
    expect(await runCli(['builds', '--store', '--json'], d)).toBe(1)
    expect(d.err.join('\n')).toContain('--store requires a value')
    expect(d.err.join('\n')).toContain('--json')
    expect(d.out).toEqual([])
  })

  test('--store followed by another flag is an error on build status too', async () => {
    const d = sessionlessDeps()
    expect(await runCli(['build', 'status', 'b1', '--store', '--json'], d)).toBe(1)
    expect(d.err.join('\n')).toContain('--store requires a value')
    expect(d.out).toEqual([])
  })

  test('--events followed by another flag is an error', async () => {
    const d = sessionlessDeps()
    expect(await runCli(['build', 'status', 'b1', '--events', '--json'], d)).toBe(1)
    expect(d.err.join('\n')).toContain('--events requires a value, got "--json"')
    expect(d.out).toEqual([])
  })

  test('an unknown flag on either command exits 1', async () => {
    const d1 = sessionlessDeps()
    expect(await runCli(['builds', '--frobnicate'], d1)).toBe(1)
    expect(d1.err.join('\n')).toContain('unknown flag --frobnicate')

    const d2 = sessionlessDeps()
    expect(await runCli(['build', 'status', 'b1', '--frobnicate'], d2)).toBe(1)
    expect(d2.err.join('\n')).toContain('unknown flag --frobnicate')
  })

  test('ab build with no or unknown subcommand prints usage', async () => {
    const d1 = sessionlessDeps()
    expect(await runCli(['build'], d1)).toBe(1)
    expect(d1.err.join('\n')).toContain('usage: ab build status <slug>')

    const d2 = sessionlessDeps()
    expect(await runCli(['build', 'frobnicate'], d2)).toBe(1)
    expect(d2.err.join('\n')).toContain('usage: ab build status <slug>')
  })

  test('ab build status with no slug prints usage', async () => {
    const d = sessionlessDeps()
    expect(await runCli(['build', 'status'], d)).toBe(1)
    expect(d.err.join('\n')).toContain('usage: ab build status <slug>')
  })

  // The flag-set leakage guard: status and phase routes supply independent
  // contracts to the shared parser, so status/ticket flags stay invalid here.
  test('sessionless and ticket-only flags did not leak into phase commands', async () => {
    const cases: Array<{ argv: string[]; flag: string }> = [
      { argv: ['done', '--store', '/tmp/x'], flag: '--store' },
      {
        argv: ['observe', '--kind', 'followup', '--events', '3', 'x'],
        flag: '--events',
      },
      { argv: ['done', '--state', 'Ready'], flag: '--state' },
      { argv: ['done', '--labels', 'api'], flag: '--labels' },
      { argv: ['done', '--body', 'spec.md'], flag: '--body' },
    ]
    for (const { argv, flag } of cases) {
      const d = deps()
      expect(await runCli(argv, d)).toBe(1)
      expect(d.err.join('\n')).toContain(`unknown flag ${flag}`)
    }
  })
})

describe('runCli — sessionless build controls', () => {
  const slug = 'control-build'

  async function seedControlStore(
    storeRef: string,
    opts: {
      escalations?: string[]
      queuedSlug?: string
      ticket?: { source: string; id: string }
    } = {},
  ): Promise<void> {
    const local = openLocalStore(storeRef)
    await local.createBuild({
      slug,
      repo: tmp,
      ...(opts.ticket !== undefined ? { ticket: opts.ticket } : {}),
    })
    await local.append(slug, {
      actor: KERNEL,
      type: 'runner.attached',
      payload: { instance: 'runner-1', host: 'host-1', resumedFromSeq: 0 },
    })
    for (const id of opts.escalations ?? []) {
      await local.append(slug, {
        actor: agentActor('implement', `session-${id}`),
        type: 'escalation.raised',
        payload: {
          id,
          phase: 'implement',
          round: 1,
          source: 'agent',
          question: `Question ${id}?`,
        },
      })
    }
    if (opts.queuedSlug !== undefined) {
      await local.createBuild({ slug: opts.queuedSlug, repo: tmp })
    }
    await local.close()
  }

  function controlDeps(storeRef: string, env: Record<string, string | undefined> = {}) {
    const out: string[] = []
    const err: string[] = []
    return {
      workspacePath: tmp,
      stdout: (line: string) => out.push(line),
      stderr: (line: string) => err.push(line),
      exec: async () => ({ stdout: '', stderr: 'not a git repo', exitCode: 128 }),
      processEnv: { AB_STORE: storeRef, USER: 'cli-op', ...env },
      out,
      err,
    }
  }

  test('routes every explicit command to its durable event and joins answer text', async () => {
    const storeRef = join(tmp, 'controls-store')
    await seedControlStore(storeRef, { escalations: ['esc-1', 'esc-2'] })
    const invocations = [
      ['pause', slug],
      ['resume', slug],
      ['hold', slug],
      ['hold', slug],
      ['abort', slug],
      ['answer', slug, 'Use', 'the', 'safe', 'path.'],
    ]
    for (const argv of invocations) {
      const d = controlDeps(storeRef)
      expect(await runCli(argv, d)).toBe(0)
      expect(d.err).toEqual([])
      expect(d.out).toHaveLength(1)
    }

    const local = openLocalStore(storeRef)
    const events = await local.getEvents(slug)
    expect(events.slice(-7).map((event) => event.type)).toEqual([
      'build.pause-requested',
      'build.resume-requested',
      'build.hold-requested',
      'build.hold-requested',
      'build.abort-requested',
      'escalation.answered',
      'escalation.answered',
    ])
    const answers = events.filter((event) => event.type === 'escalation.answered')
    expect(answers.map((event) => event.payload.answer)).toEqual([
      'Use the safe path.',
      'Use the safe path.',
    ])
    expect(
      events
        .slice(-7)
        .every((event) => event.actor.kind === 'human' && event.actor.user === 'cli-op'),
    ).toBe(true)
    await local.close()
  })

  test('abort records a destination and reason, and refuses an unknown destination before any write', async () => {
    const storeRef = join(tmp, 'abort-destination-store')
    await seedControlStore(storeRef, {})
    const refused = controlDeps(storeRef)
    expect(await runCli(['abort', slug, '--to', 'backlog'], refused)).toBe(1)
    expect(refused.err.join('\n')).toContain('--to must be one of: triage, ready')
    let local = openLocalStore(storeRef)
    const before = (await local.getEvents(slug)).length
    await local.close()
    const d = controlDeps(storeRef)
    expect(await runCli(['abort', slug, '--to', 'ready', '--reason', 'waiting on T-2'], d)).toBe(0)
    expect(d.out).toEqual([`build ${slug}: abort requested; ticket returns to ready`])
    local = openLocalStore(storeRef)
    const events = await local.getEvents(slug)
    expect(events).toHaveLength(before + 1)
    expect(events.at(-1)).toMatchObject({
      type: 'build.abort-requested',
      payload: { to: 'ready', reason: 'waiting on T-2' },
    })
    await local.close()
    // An identical repeat is the same request; a different one is refused.
    const repeat = controlDeps(storeRef)
    expect(
      await runCli(['abort', slug, '--to', 'ready', '--reason', 'waiting on T-2'], repeat),
    ).toBe(0)
    const different = controlDeps(storeRef)
    expect(await runCli(['abort', slug], different)).toBe(1)
    expect(different.err.join('\n')).toContain(
      'already has an abort request returning its ticket to ready',
    )
    local = openLocalStore(storeRef)
    expect(await local.getEvents(slug)).toHaveLength(before + 1)
    await local.close()
  })

  async function settle(storeRef: string): Promise<void> {
    const local = openLocalStore(storeRef)
    const finalize = await local.append(slug, {
      actor: KERNEL,
      type: 'finalize.completed',
      payload: { pr: { number: 3, url: 'https://forge/3', headSha: 'head' } },
    })
    await local.append(slug, {
      actor: DISPATCHER,
      type: 'pipeline.settled',
      payload: { cycle: finalize.seq },
    })
    await local.close()
  }

  test('reopen refuses bad usage before any store open and confirms each route', async () => {
    const storeRef = join(tmp, 'reopen-store')
    await seedControlStore(storeRef, {})
    await settle(storeRef)
    for (const [args, message] of [
      [['reopen', slug], 'a reopen needs --feedback, a spec revision, or both'],
      [['reopen', slug, '--feedback', '  '], '--feedback must not be blank'],
      [
        ['reopen', slug, '--revise-spec', 'x.md', '--revise-spec-from-ticket'],
        'mutually exclusive',
      ],
      [['reopen'], 'usage: ab reopen <slug>'],
    ] as const) {
      const d = controlDeps(join(tmp, 'never-opened'))
      expect(await runCli([...args], d)).toBe(1)
      expect(d.err.join('\n')).toContain(message)
    }
    expect(existsSync(join(tmp, 'never-opened'))).toBe(false)

    const missing = controlDeps(storeRef)
    expect(await runCli(['reopen', slug, '--revise-spec', join(tmp, 'absent.md')], missing)).toBe(1)
    expect(missing.err.join('\n')).toContain('file not found')

    const d = controlDeps(storeRef)
    expect(await runCli(['reopen', slug, '--feedback', 'rename the flag'], d)).toBe(0)
    expect(d.out).toEqual([
      `build ${slug}: reopened; consent revoked; returning to implement with feedback — waiting for a slot`,
    ])
    const local = openLocalStore(storeRef)
    expect((await local.getEvents(slug)).at(-1)).toMatchObject({
      type: 'build.reopened',
      actor: { kind: 'human', user: 'cli-op' },
      payload: { feedback: 'rename the flag' },
    })
    await local.close()
  })

  test('reopen with a spec file records the revision and restarts from plan', async () => {
    const storeRef = join(tmp, 'reopen-spec-store')
    await seedControlStore(storeRef, {})
    await settle(storeRef)
    const specPath = join(tmp, 'reopen-spec.md')
    await writeFile(
      specPath,
      '# Replacement\n\n## Acceptance criteria\n- It works.\n\n## Out of scope\n- Nothing.\n',
    )
    const d = controlDeps(storeRef)
    expect(await runCli(['reopen', slug, '--revise-spec', specPath], d)).toBe(0)
    expect(d.out).toEqual([
      `build ${slug}: reopened; consent revoked; spec rev 0 recorded; restarting from plan — waiting for a slot`,
    ])
    const again = controlDeps(storeRef)
    expect(await runCli(['reopen', slug, '--feedback', 'more'], again)).toBe(1)
    expect(again.err.join('\n')).toContain('has not settled awaiting merge')
  })

  test('hold records a trimmed reason and refuses a blank one before any write', async () => {
    const storeRef = join(tmp, 'hold-reason-store')
    await seedControlStore(storeRef, {})
    let local = openLocalStore(storeRef)
    const before = (await local.getEvents(slug)).length
    await local.close()
    const blank = controlDeps(storeRef)
    expect(await runCli(['hold', slug, '--reason', '   '], blank)).toBe(1)
    expect(blank.err.join('\n')).toContain('hold reason must be 1–2000 characters')
    const d = controlDeps(storeRef)
    expect(await runCli(['hold', slug, '--reason', '  waiting on T-2 '], d)).toBe(0)
    expect(d.out).toEqual([`build ${slug}: merge hold requested (reason: waiting on T-2)`])
    local = openLocalStore(storeRef)
    const events = await local.getEvents(slug)
    expect(events).toHaveLength(before + 1)
    expect(events.at(-1)).toMatchObject({
      type: 'build.hold-requested',
      payload: { reason: 'waiting on T-2' },
    })
    await local.close()
  })

  test('priority sets an active build priority and refuses an unknown value before any write', async () => {
    const storeRef = join(tmp, 'priority-store')
    await seedControlStore(storeRef, {})
    let local = openLocalStore(storeRef)
    const before = (await local.getEvents(slug)).length
    await local.close()
    const usage = controlDeps(storeRef)
    expect(await runCli(['priority', slug], usage)).toBe(1)
    expect(usage.err.join('\n')).toContain('usage: ab priority <slug> urgent|high|normal|low')
    const invalid = controlDeps(storeRef)
    expect(await runCli(['priority', slug, 'medium'], invalid)).toBe(1)
    expect(invalid.err.join('\n')).toContain('expected urgent, high, normal or low')
    const d = controlDeps(storeRef)
    expect(await runCli(['priority', slug, 'urgent'], d)).toBe(0)
    expect(d.out).toEqual([`build ${slug}: priority set to urgent`])
    local = openLocalStore(storeRef)
    const events = await local.getEvents(slug)
    expect(events).toHaveLength(before + 1)
    expect(events.at(-1)).toMatchObject({
      type: 'build.priority-set',
      payload: { priority: 'urgent' },
    })
    await local.close()
  })

  test('answer with no text selects retry', async () => {
    const storeRef = join(tmp, 'retry-store')
    await seedControlStore(storeRef, { escalations: ['esc-retry'] })
    const d = controlDeps(storeRef)
    expect(await runCli(['answer', slug], d)).toBe(0)

    const local = openLocalStore(storeRef)
    const event = (await local.getEvents(slug)).at(-1)
    expect(event?.type).toBe('escalation.answered')
    if (event?.type === 'escalation.answered') {
      expect(event.payload.resolution).toBe('retry')
      expect(event.payload.answer).toContain('no feedback')
    }
    await local.close()
  })

  test('parses, records, and confirms a review round ceiling', async () => {
    const storeRef = join(tmp, 'review-ceiling-store')
    await seedControlStore(storeRef)
    const local = openLocalStore(storeRef)
    await local.append(slug, {
      actor: KERNEL,
      type: 'escalation.raised',
      payload: {
        id: 'esc-rounds',
        phase: 'code-review',
        round: 6,
        source: 'policy',
        policyCause: 'review-round-limit',
        question: 'round limit',
      },
    })
    await local.close()

    const d = controlDeps(storeRef)
    expect(await runCli(['answer', slug, '--review-round-ceiling', '12'], d)).toBe(0)
    expect(d.out.join('\n')).toContain('code review round ceiling set to 12')
    const after = openLocalStore(storeRef)
    const event = (await after.getEvents(slug)).at(-1)
    expect(event?.type).toBe('escalation.answered')
    if (event?.type === 'escalation.answered') expect(event.payload.reviewRoundCeiling).toBe(12)
    await after.close()
  })

  test('rejects invalid ceilings and spec-revision combinations before opening the store', async () => {
    for (const value of ['0', '-1', '1.5', 'nope']) {
      const d = controlDeps(join(tmp, `invalid-ceiling-${value}`))
      expect(await runCli(['answer', slug, '--review-round-ceiling', value], d)).toBe(1)
      expect(d.err.join('\n')).toContain('requires a positive integer')
    }
    const d = controlDeps(join(tmp, 'ceiling-revision-conflict'))
    expect(
      await runCli(
        ['answer', slug, '--review-round-ceiling', '12', '--revise-spec-from-ticket'],
        d,
      ),
    ).toBe(1)
    expect(d.err.join('\n')).toContain('revision resets the loop round budget on its own')
  })

  test('routes --revise-spec lazily and confirms the new revision', async () => {
    const storeRef = join(tmp, 'revise-store')
    await seedControlStore(storeRef, { escalations: ['esc-spec'] })
    const local = openLocalStore(storeRef)
    const original = await local.putArtifact(slug, { kind: 'spec', content: 'old' })
    await local.append(slug, {
      actor: agentActor('spec', 'spec-session'),
      type: 'spec.authored',
      payload: {
        artifact: { kind: 'spec', rev: original.revision },
        session: 'spec-session',
      },
    })
    await local.close()
    const path = join(tmp, 'replacement.md')
    await writeFile(
      path,
      '# Replacement\n\n## Acceptance criteria\n- Works.\n\n## Out of scope\n- Nothing.\n',
    )
    const d = controlDeps(storeRef)
    expect(await runCli(['answer', slug, '--revise-spec', path], d)).toBe(0)
    expect(d.out.join('\n')).toContain('with revise-spec (spec rev 1); restarting from plan')

    const after = openLocalStore(storeRef)
    expect((await after.getEvents(slug)).slice(-2).map((event) => event.type)).toEqual([
      'escalation.answered',
      'spec.revised',
    ])
    await after.close()
  })

  test('node file revision reports collection without an escalation', async () => {
    const storeRef = join(tmp, 'node-revision-store')
    await seedControlStore(storeRef, { escalations: [] })
    const local = openLocalStore(storeRef)
    await local.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        repo: tmp,
        ticket: { source: 'file', id: 'NODE' },
        baseBranch: 'main',
        kind: 'node',
      },
    })
    await local.append(slug, { actor: DISPATCHER, type: 'node.opened', payload: { sha: 'base' } })
    await local.close()
    const path = join(tmp, 'node-replacement.md')
    await writeFile(
      path,
      '# Revised\n\n## Acceptance criteria\n- Works\n\n## Out of scope\n- Other work\n',
    )
    const d = controlDeps(storeRef)
    expect(await runCli(['answer', slug, '--revise-spec', path], d)).toBe(0)
    expect(d.out.join('\n')).toContain('collecting for a new verification cycle')
    expect(d.out.join('\n')).not.toContain('restarting from plan')
  })

  test('from-ticket accepts a hosted legacy alias returning its canonical readable id', async () => {
    const storeRef = join(tmp, 'hosted-alias-store')
    await writeFile(
      join(tmp, 'autobuild.toml'),
      '[tickets]\nsource = "hosted"\nteamKey = "ENG"\nreadyState = "Ready"\n',
    )
    await seedControlStore(storeRef, {
      escalations: ['esc-alias'],
      ticket: { source: 'hosted', id: 'ticket-legacy' },
    })
    const local = openLocalStore(storeRef)
    const original = await local.putArtifact(slug, { kind: 'spec', content: 'old' })
    await local.append(slug, {
      actor: agentActor('spec', 'source-spec'),
      type: 'spec.authored',
      payload: { artifact: { kind: 'spec', rev: original.revision }, session: 'source-spec' },
    })
    await local.close()
    const body =
      'Fix the defect.\n\n## Acceptance criteria\n- Works.\n\n## Out of scope\n- Other work.\n'
    const requests: string[] = []
    const server = Bun.serve({
      hostname: '127.0.0.1',
      port: 0,
      fetch: async (request) => {
        if (new URL(request.url).pathname.endsWith('/assets/list')) return Response.json([])
        if (new URL(request.url).pathname.endsWith('/tickets/policy')) {
          return Response.json({ ok: true })
        }
        const input = (await request.json()) as { input: { id: string } }
        requests.push(input.input.id)
        return Response.json({
          ref: { source: 'database', id: 'ENG-1' },
          revision: '1',
          title: 'Canonical',
          body,
          state: 'Doing',
          resolved: false,
          labels: [],
        })
      },
    })
    try {
      const d = {
        ...controlDeps(`http://127.0.0.1:${server.port}`, { AB_TOKEN: 'test' }),
        openStore: () => openLocalStore(storeRef),
      }
      expect(await runCli(['answer', slug, '--revise-spec-from-ticket'], d)).toBe(0)
      expect(requests).toEqual(['ticket-legacy', 'ticket-legacy'])
      const after = openLocalStore(storeRef)
      expect(new TextDecoder().decode((await after.getArtifact(slug, 'spec'))!.content)).toBe(body)
      await after.close()
    } finally {
      server.stop(true)
    }
  })

  test('node from-ticket revision imports the amended body without an escalation', async () => {
    const storeRef = join(tmp, 'node-hosted-alias-store')
    await writeFile(
      join(tmp, 'autobuild.toml'),
      '[tickets]\nsource = "hosted"\nteamKey = "ENG"\nreadyState = "Ready"\n',
    )
    await seedControlStore(storeRef, {
      escalations: [],
      ticket: { source: 'hosted', id: 'ticket-legacy' },
    })
    const local = openLocalStore(storeRef)
    await local.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        repo: tmp,
        ticket: { source: 'hosted', id: 'ticket-legacy' },
        baseBranch: 'main',
        kind: 'node',
      },
    })
    await local.append(slug, { actor: DISPATCHER, type: 'node.opened', payload: { sha: 'base' } })
    const original = await local.putArtifact(slug, { kind: 'spec', content: 'old' })
    await local.append(slug, {
      actor: agentActor('spec', 'source-spec'),
      type: 'spec.authored',
      payload: { artifact: { kind: 'spec', rev: original.revision }, session: 'source-spec' },
    })
    await local.close()
    const body =
      'Fix the defect.\n\n## Acceptance criteria\n- Works.\n\n## Out of scope\n- Other work.\n'
    const requests: string[] = []
    const server = Bun.serve({
      hostname: '127.0.0.1',
      port: 0,
      fetch: async (request) => {
        if (new URL(request.url).pathname.endsWith('/assets/list')) return Response.json([])
        if (new URL(request.url).pathname.endsWith('/tickets/policy')) {
          return Response.json({ ok: true })
        }
        const input = (await request.json()) as { input: { id: string } }
        requests.push(input.input.id)
        return Response.json({
          ref: { source: 'database', id: 'ENG-1' },
          revision: '1',
          title: 'Canonical',
          body,
          state: 'Doing',
          resolved: false,
          labels: [],
        })
      },
    })
    try {
      const d = {
        ...controlDeps(`http://127.0.0.1:${server.port}`, { AB_TOKEN: 'test' }),
        openStore: () => openLocalStore(storeRef),
      }
      expect(await runCli(['answer', slug, '--revise-spec-from-ticket'], d)).toBe(0)
      expect(d.out.join('\n')).toContain('collecting for a new verification cycle')
      expect(requests).toEqual(['ticket-legacy', 'ticket-legacy'])
      const after = openLocalStore(storeRef)
      expect(new TextDecoder().decode((await after.getArtifact(slug, 'spec'))!.content)).toBe(body)
      await after.close()
    } finally {
      server.stop(true)
    }
  })

  test('resolution flags are mutually exclusive', async () => {
    const d = controlDeps(join(tmp, 'grammar-store'))
    expect(await runCli(['answer', slug, '--dismiss', '--revise-spec-from-ticket'], d)).toBe(1)
    expect(d.err.join('\n')).toContain('resolution flags are mutually exclusive')
    expect(await runCli(['answer', slug, '--accept-target', '--dismiss'], d)).toBe(1)
    expect(
      await runCli(['answer', slug, '--accept-target', '--review-round-ceiling', '3'], d),
    ).toBe(1)
    expect(d.err.join('\n')).toContain('cannot combine --review-round-ceiling with --accept-target')
  })

  test('from-ticket refuses a configured source that differs from the build ticket', async () => {
    const storeRef = join(tmp, 'source-mismatch-store')
    await writeFile(
      join(tmp, 'autobuild.toml'),
      '[tickets]\nsource = "file"\nreadyState = "ready"\n',
    )
    await seedControlStore(storeRef, {
      escalations: ['esc-source'],
      ticket: { source: 'linear', id: 'AUT-42' },
    })
    const local = openLocalStore(storeRef)
    const original = await local.putArtifact(slug, { kind: 'spec', content: 'old' })
    await local.append(slug, {
      actor: agentActor('spec', 'source-spec'),
      type: 'spec.authored',
      payload: { artifact: { kind: 'spec', rev: original.revision }, session: 'source-spec' },
    })
    const before = await local.getEvents(slug)
    await local.close()

    const d = controlDeps(storeRef)
    expect(await runCli(['answer', slug, '--revise-spec-from-ticket'], d)).toBe(1)
    expect(d.err.join('\n')).toContain('build control-build ticket linear:AUT-42')
    expect(d.err.join('\n')).toContain('ab ticket migration record')
    const after = openLocalStore(storeRef)
    expect(await after.getEvents(slug)).toEqual(before)
    await after.close()
  })

  test('new answer confirmations are honest about completion, blockers, and terminal races', () => {
    expect(
      buildControlConfirmation({
        kind: 'answered',
        slug,
        count: 0,
        resolution: 'revise-spec',
        resumed: false,
        specRev: 2,
        authorizedEarlier: true,
      }),
    ).toContain('body supplied now was not used')
    expect(
      buildControlConfirmation({
        kind: 'answered',
        slug,
        count: 1,
        resolution: 'dismiss-finding',
        resumed: false,
        remainingOpen: 1,
      }),
    ).toContain('1 blocker remains')
    expect(
      buildControlConfirmation({
        kind: 'answered',
        slug,
        count: 1,
        resolution: 'retry',
        resumed: false,
        reviewRoundCeiling: { loop: 'plan', value: 12 },
      }),
    ).toContain('plan review round ceiling set to 12')
    expect(
      buildControlConfirmation({
        kind: 'answered',
        slug,
        count: 1,
        resolution: 'guidance',
        resumed: false,
        acknowledged: true,
      }),
    ).toBe(`build ${slug}: acknowledged 1 escalation on the completed build; status stays done`)

    const terminalResults = [
      {
        kind: 'answered' as const,
        slug,
        count: 1,
        resolution: 'revise-spec' as const,
        resumed: false,
        terminalSignal: { kind: 'terminal-status' as const, status: 'aborted' as const },
      },
      {
        kind: 'answered' as const,
        slug,
        count: 1,
        resolution: 'revise-spec' as const,
        resumed: false,
        terminalSignal: {
          kind: 'terminal-status' as const,
          status: 'done' as const,
          outcome: 'merged' as const,
        },
      },
      {
        kind: 'answered' as const,
        slug,
        count: 1,
        resolution: 'revise-spec' as const,
        resumed: false,
        terminalSignal: { kind: 'abort-requested' as const },
      },
      ...(['merged', 'closed'] as const).map((state) => ({
        kind: 'answered' as const,
        slug,
        count: 1,
        resolution: 'revise-spec' as const,
        resumed: false,
        terminalSignal: { kind: 'pr-ended' as const, state },
      })),
    ]
    for (const result of terminalResults) {
      const confirmation = buildControlConfirmation(result)
      expect(confirmation).toContain('will not restart')
      expect(confirmation).not.toContain('restarting from plan')
    }
  })

  test('every verb refuses an own-phase target before appending', async () => {
    const storeRef = join(tmp, 'self-store')
    await seedControlStore(storeRef, { escalations: ['esc-self'] })
    const attempts = [
      ['pause', slug],
      ['resume', slug],
      ['hold', slug],
      ['hold', slug],
      ['answer', slug, 'retry please'],
      ['abort', slug],
      ['restack', slug],
    ]
    for (const argv of attempts) {
      const d = controlDeps(storeRef, {
        AB_SESSION: 'phase-session',
        AB_BUILD: slug,
      })
      expect(await runCli(argv, d)).toBe(1)
      expect(d.err.join('\n')).toContain('own phase session')
      expect(d.err.join('\n')).toContain('AB_SESSION/AB_BUILD conflict')
    }

    const local = openLocalStore(storeRef)
    expect(await local.getEvents(slug)).toHaveLength(2)
    await local.close()
  })

  test('a phase session may control a different build', async () => {
    const storeRef = join(tmp, 'other-build-store')
    await seedControlStore(storeRef)
    const d = controlDeps(storeRef, {
      AB_SESSION: 'phase-session',
      AB_BUILD: 'another-build',
    })
    expect(await runCli(['pause', slug], d)).toBe(0)

    const local = openLocalStore(storeRef)
    expect((await local.getEvents(slug)).at(-1)?.type).toBe('build.pause-requested')
    await local.close()
  })

  test('rejects missing, inactive, and unblocked targets with named conflicts', async () => {
    const storeRef = join(tmp, 'precondition-store')
    await seedControlStore(storeRef, { queuedSlug: 'queued-build' })

    const missing = controlDeps(storeRef)
    expect(await runCli(['abort', 'missing-build'], missing)).toBe(1)
    expect(missing.err.join('\n')).toContain('no build "missing-build"')

    const inactive = controlDeps(storeRef)
    expect(await runCli(['pause', 'queued-build'], inactive)).toBe(1)
    expect(inactive.err.join('\n')).toContain('not active (status: queued)')

    const unblocked = controlDeps(storeRef)
    expect(await runCli(['answer', slug, 'guidance'], unblocked)).toBe(1)
    expect(unblocked.err.join('\n')).toContain('no open escalations')
  })

  test('--store overrides AB_STORE for every control shell', async () => {
    const explicit = join(tmp, 'explicit-controls')
    await seedControlStore(explicit)
    const d = controlDeps(join(tmp, 'wrong-store'))
    expect(await runCli(['pause', slug, '--store', explicit], d)).toBe(0)

    const local = openLocalStore(explicit)
    expect((await local.getEvents(slug)).at(-1)?.type).toBe('build.pause-requested')
    await local.close()
  })

  test('command grammars reject missing values, extras, bad settings, and flags', async () => {
    const cases = [
      ['pause'],
      ['pause', slug, 'extra'],
      ['resume', slug, '--unknown'],
      ['hold'],
      ['land', slug, 'maybe'],
      ['answer'],
      ['answer', slug, '--unknown'],
      ['abort', slug, '--store', '--unknown'],
    ]
    for (const argv of cases) {
      const d = controlDeps(join(tmp, 'grammar-store'))
      expect(await runCli(argv, d)).toBe(1)
      expect(d.err.join('\n')).toContain('usage: ab')
      expect(d.out).toEqual([])
    }
  })
})

describe('runCli — sessionless repository-wide controls', () => {
  type BulkSeed = 'queued' | 'running' | 'pausing' | 'paused' | 'blocked' | 'paused-and-blocked'

  /** Seeds are expressed only in events, so the reduced status is the store's
   * answer rather than the test's — as in bulk-control.test.ts. */
  async function seedBulkBuilds(store: BuildStore, seeds: Record<string, BulkSeed>): Promise<void> {
    for (const [slug, seed] of Object.entries(seeds)) {
      await store.createBuild({ slug, repo: tmp })
      if (seed === 'queued') continue
      await store.append(slug, {
        actor: KERNEL,
        type: 'runner.attached',
        payload: { instance: `runner-${slug}`, host: 'host-1', resumedFromSeq: 0 },
      })
      if (seed === 'blocked' || seed === 'paused-and-blocked') {
        await store.append(slug, {
          actor: agentActor('implement', `session-${slug}`),
          type: 'escalation.raised',
          payload: {
            id: `esc-${slug}`,
            phase: 'implement',
            round: 1,
            source: 'agent',
            question: 'Which way?',
          },
        })
      }
      if (seed === 'pausing' || seed === 'paused' || seed === 'paused-and-blocked') {
        await store.append(slug, {
          actor: { kind: 'human', user: 'someone-else' },
          type: 'build.pause-requested',
          payload: {},
        })
      }
      if (seed === 'paused' || seed === 'paused-and-blocked') {
        await store.append(slug, { actor: KERNEL, type: 'build.paused', payload: {} })
      }
    }
  }

  async function seedBulkStore(storeRef: string, seeds: Record<string, BulkSeed>): Promise<void> {
    const local = openLocalStore(storeRef)
    await seedBulkBuilds(local, seeds)
    await local.close()
  }

  async function memoryBulkStore(seeds: Record<string, BulkSeed>): Promise<MemoryBuildStore> {
    const memory = new MemoryBuildStore({ clock: steppingClock() })
    await seedBulkBuilds(memory, seeds)
    return memory
  }

  function bulkDeps(storeRef: string, env: Record<string, string | undefined> = {}) {
    const out: string[] = []
    const err: string[] = []
    return {
      workspacePath: tmp,
      stdout: (line: string) => out.push(line),
      stderr: (line: string) => err.push(line),
      exec: async () => ({ stdout: '', stderr: 'not a git repo', exitCode: 128 }),
      processEnv: { AB_STORE: storeRef, USER: 'cli-op', ...env },
      out,
      err,
    }
  }

  async function eventTypes(storeRef: string): Promise<Record<string, string[]>> {
    const local = openLocalStore(storeRef)
    const shot: Record<string, string[]> = {}
    for (const record of await local.listBuilds()) {
      shot[record.slug] = (await local.getEvents(record.slug)).map((event) => event.type)
    }
    await local.close()
    return shot
  }

  async function intakeWrites(storeRef: string): Promise<boolean[]> {
    const local = openLocalStore(storeRef)
    const events = await local.getRepoEvents(tmp)
    await local.close()
    return events.flatMap((event) =>
      event.type === 'dispatcher.intake-set' ? [event.payload.enabled] : [],
    )
  }

  /** The repository hold the walk wrote, in write order. */
  async function pauseWrites(storeRef: string): Promise<boolean[]> {
    const local = openLocalStore(storeRef)
    const events = await local.getRepoEvents(tmp)
    await local.close()
    return events.flatMap((event) =>
      event.type === 'dispatcher.pause-set' ? [event.payload.enabled] : [],
    )
  }

  test('pause --all requests every running build and durably turns intake off', async () => {
    const storeRef = join(tmp, 'bulk-pause-store')
    await seedBulkStore(storeRef, {
      'a-running': 'running',
      'b-pausing': 'pausing',
      'c-paused': 'paused',
      'd-queued': 'queued',
      'e-running': 'running',
    })

    const d = bulkDeps(storeRef)
    expect(await runCli(['pause', '--all'], d)).toBe(0)
    expect(d.err).toEqual([])
    expect(d.out).toEqual([
      'pause all: pause requested for 2 builds; queued builds held; intake OFF',
      'build a-running: pause requested',
      'build e-running: pause requested',
    ])

    const local = openLocalStore(storeRef)
    for (const slug of ['a-running', 'e-running']) {
      const last = (await local.getEvents(slug)).at(-1)
      expect(last?.type).toBe('build.pause-requested')
      expect(last?.actor).toEqual({ kind: 'human', user: 'cli-op' })
    }
    // A build already on its way to paused keeps exactly one pending pause.
    const pausing = await local.getEvents('b-pausing')
    expect(pausing.filter((event) => event.type === 'build.pause-requested')).toHaveLength(1)
    expect(pausing.filter((event) => event.type === 'build.resume-requested')).toHaveLength(0)
    // Both repository facts, the hold first — the sessionless surface writes the
    // same quiescence boundary in the same order as the dashboard walk, and the
    // queued build (`d-queued`) is covered by that hold rather than by a
    // per-build request.
    const repoEvents = await local.getRepoEvents(tmp)
    expect(repoEvents.map((event) => event.type)).toEqual([
      'dispatcher.pause-set',
      'dispatcher.intake-set',
    ])
    for (const event of repoEvents) {
      expect(event.actor).toEqual({ kind: 'human', user: 'cli-op' })
    }
    expect((await local.getEvents('d-queued')).map((event) => event.type)).not.toContain(
      'build.pause-requested',
    )
    await local.close()
    expect(await pauseWrites(storeRef)).toEqual([true])
    expect(await intakeWrites(storeRef)).toEqual([false])
  })

  test('resume --all requests every cleanly paused build and turns intake back on', async () => {
    const storeRef = join(tmp, 'bulk-resume-store')
    await seedBulkStore(storeRef, {
      'a-paused': 'paused',
      'b-running': 'running',
      'c-paused-blocked': 'paused-and-blocked',
      'd-paused': 'paused',
    })

    const d = bulkDeps(storeRef)
    expect(await runCli(['resume', '--all'], d)).toBe(0)
    expect(d.err).toEqual([])
    expect(d.out).toEqual([
      'resume all: resume requested for 2 builds; queued builds released; intake ON',
      'build a-paused: resume requested',
      'build d-paused: resume requested',
    ])

    const local = openLocalStore(storeRef)
    for (const slug of ['a-paused', 'd-paused']) {
      const last = (await local.getEvents(slug)).at(-1)
      expect(last?.type).toBe('build.resume-requested')
      expect(last?.actor).toEqual({ kind: 'human', user: 'cli-op' })
    }
    // A blocked build is left to `ab answer`, not resumed by the walk.
    expect((await local.getEvents('c-paused-blocked')).at(-1)?.type).toBe('build.paused')
    await local.close()
    expect(await pauseWrites(storeRef)).toEqual([false])
    expect(await intakeWrites(storeRef)).toEqual([true])
  })

  test('--json emits the summary as one parseable object and no human lines', async () => {
    const storeRef = join(tmp, 'bulk-json-store')
    await seedBulkStore(storeRef, { 'a-running': 'running', 'b-queued': 'queued' })

    const d = bulkDeps(storeRef)
    expect(await runCli(['pause', '--all', '--json'], d)).toBe(0)
    expect(d.err).toEqual([])
    expect(d.out).toHaveLength(1)
    expect(JSON.parse(d.out.join('\n'))).toEqual({
      direction: 'pause',
      slugs: ['a-running'],
      paused: true,
      intake: false,
    })
    expect(d.out.join('\n')).not.toContain('pause all:')
  })

  test('the CLI and the dashboard walk write the same durable state (AC2)', async () => {
    const seeds: Record<string, BulkSeed> = {
      'a-queued': 'queued',
      'b-running': 'running',
      'c-pausing': 'pausing',
      'd-paused': 'paused',
      'e-blocked': 'blocked',
      'f-paused-blocked': 'paused-and-blocked',
      'g-running': 'running',
    }

    for (const direction of ['pause', 'resume'] as const) {
      const viaCli = join(tmp, `equivalence-cli-${direction}`)
      const viaWalk = join(tmp, `equivalence-walk-${direction}`)
      await seedBulkStore(viaCli, seeds)
      await seedBulkStore(viaWalk, seeds)

      const d = bulkDeps(viaCli)
      expect(await runCli([direction, '--all'], d)).toBe(0)

      const walkStore = openLocalStore(viaWalk)
      await bulkControlRepository({
        store: walkStore,
        repo: tmp,
        env: { USER: 'cli-op' },
        direction,
      })
      await walkStore.close()

      expect(await eventTypes(viaCli)).toEqual(await eventTypes(viaWalk))
      expect(await pauseWrites(viaCli)).toEqual(await pauseWrites(viaWalk))
      expect(await intakeWrites(viaCli)).toEqual(await intakeWrites(viaWalk))
    }
  })

  test('re-running against an already quiesced repository changes nothing further (AC4)', async () => {
    const storeRef = join(tmp, 'bulk-idempotent-store')
    await seedBulkStore(storeRef, { 'a-running': 'running', 'b-running': 'running' })

    const first = bulkDeps(storeRef)
    expect(await runCli(['pause', '--all'], first)).toBe(0)
    const after = await eventTypes(storeRef)

    const second = bulkDeps(storeRef)
    expect(await runCli(['pause', '--all'], second)).toBe(0)
    expect(second.out).toEqual(['pause all: no pausable builds; queued builds held; intake OFF'])

    // No build gains a second pending pause; the only new events anywhere are
    // the two repository setters re-asserting the values the repository already
    // holds. Both are absolute, so a rerun is idempotent in effect.
    expect(await eventTypes(storeRef)).toEqual(after)
    for (const types of Object.values(after)) {
      expect(types.filter((type) => type === 'build.pause-requested')).toHaveLength(1)
    }
    expect(await pauseWrites(storeRef)).toEqual([true, true])
    expect(await intakeWrites(storeRef)).toEqual([false, false])
  })

  test('--all is refused from a phase session in both directions and appends nothing', async () => {
    const storeRef = join(tmp, 'bulk-self-store')
    await seedBulkStore(storeRef, { 'a-running': 'running', 'b-paused': 'paused' })
    const before = await eventTypes(storeRef)

    for (const direction of ['pause', 'resume']) {
      const d = bulkDeps(storeRef, { AB_SESSION: 'phase-session', AB_BUILD: 'a-running' })
      expect(await runCli([direction, '--all'], d)).toBe(1)
      expect(d.out).toEqual([])
      expect(d.err.join('\n')).toContain('own phase session')
      expect(d.err.join('\n')).toContain('AB_SESSION/AB_BUILD conflict')
    }

    expect(await eventTypes(storeRef)).toEqual(before)
    // The refusal precedes even `ensureRepo`, so no repository row was created.
    const local = openLocalStore(storeRef)
    expect(await local.getRepo(tmp)).toBeNull()
    await local.close()
  })

  test('the --all grammar rejects slugs, bare --json, and abort', async () => {
    const storeRef = join(tmp, 'bulk-grammar-store')
    await seedBulkStore(storeRef, { 'a-running': 'running' })

    for (const argv of [
      ['pause', '--all', 'some-slug'],
      ['pause', '--json'],
      ['abort', '--all'],
      ['resume', '--all', '--unknown'],
    ]) {
      const d = bulkDeps(storeRef)
      expect(await runCli(argv, d)).toBe(1)
      expect(d.out).toEqual([])
      expect(d.err.join('\n')).toContain('usage: ab')
    }

    // Splitting abort out of the shared case block left its grammar intact.
    const abort = bulkDeps(storeRef)
    expect(await runCli(['abort', 'a-running'], abort)).toBe(0)
    expect(abort.out).toEqual(['build a-running: abort requested; ticket returns to triage'])
  })

  test('--store beats AB_STORE for the repository-wide form too', async () => {
    const explicit = join(tmp, 'bulk-explicit-store')
    await seedBulkStore(explicit, { 'a-running': 'running' })

    const d = bulkDeps(join(tmp, 'bulk-wrong-store'))
    expect(await runCli(['pause', '--all', '--store', explicit], d)).toBe(0)
    expect(d.out).toContain('build a-running: pause requested')
    expect(await intakeWrites(explicit)).toEqual([false])
  })

  test('a walk that fails partway reports its progress on stderr and exits 1 (AC5)', async () => {
    const memory = await memoryBulkStore({
      'a-run': 'running',
      'b-run': 'running',
      'c-run': 'running',
    })
    const wrapped = withFailingAppend(memory, 'b-run', new Error('store write rejected'))
    const d = { ...bulkDeps(join(tmp, 'injected-store')), openStore: () => wrapped }

    expect(await runCli(['pause', '--all'], d)).toBe(1)
    // Nothing partial reaches stdout: a script reading stdout sees no success.
    expect(d.out).toEqual([])
    const err = d.err.join('\n')
    expect(err).toContain('pause all: failed; queued builds held; intake OFF written')
    expect(err).toContain('store write rejected')
    expect(err).toContain('requested: a-run')
    expect(err).toContain('failed at: b-run')
    expect(err).toContain('not attempted: c-run')

    expect((await memory.getEvents('a-run')).at(-1)?.type).toBe('build.pause-requested')
    expect((await memory.getEvents('c-run')).map((event) => event.type)).not.toContain(
      'build.pause-requested',
    )
    await memory.close()
  })

  test('a failed walk with --json emits parseable progress on stderr and exits 1 (AC5)', async () => {
    const memory = await memoryBulkStore({
      'a-run': 'running',
      'b-run': 'running',
      'c-run': 'running',
    })
    const wrapped = withFailingAppend(memory, 'b-run', new Error('store write rejected'))
    const d = { ...bulkDeps(join(tmp, 'injected-json-store')), openStore: () => wrapped }

    expect(await runCli(['pause', '--all', '--json'], d)).toBe(1)
    expect(d.out).toEqual([])
    expect(JSON.parse(d.err.join('\n'))).toEqual({
      direction: 'pause',
      paused: true,
      pausedWritten: true,
      intake: false,
      intakeWritten: true,
      slugs: ['a-run'],
      failedSlug: 'b-run',
      remaining: ['c-run'],
      error: 'store write rejected',
    })
    await memory.close()
  })

  test('the failure branch stays silent when the walk succeeds', async () => {
    const memory = await memoryBulkStore({ 'a-run': 'running', 'z-queued': 'queued' })
    // The wrapped slug is never eligible, so its append is never attempted.
    const wrapped = withFailingAppend(memory, 'z-queued', new Error('store write rejected'))
    const d = { ...bulkDeps(join(tmp, 'injected-ok-store')), openStore: () => wrapped }

    expect(await runCli(['pause', '--all'], d)).toBe(0)
    expect(d.err).toEqual([])
    expect(d.out).toEqual([
      'pause all: pause requested for 1 build; queued builds held; intake OFF',
      'build a-run: pause requested',
    ])
    await memory.close()
  })
})

describe('runCli — context', () => {
  test('context --json prints the manifest as parseable JSON', async () => {
    const workspace = join(tmp, 'ws-json')
    await initWorkspaceRepo(workspace)
    const d = makeDeps({
      store,
      env: makeEnv({ phase: 'plan', round: 1 }),
      workspacePath: workspace,
    })
    expect(await runCli(['context', '--json'], d)).toBe(0)
    const manifest = JSON.parse(d.out.join('\n'))
    expect(manifest.build).toBe(BUILD)
    expect(manifest.phase).toBe('plan')
    expect(manifest.required).toEqual(['plan'])
    expect(existsSync(join(workspace, '.ab/plan', 'context.json'))).toBe(true)
  })

  test('context without --json prints the human summary', async () => {
    const workspace = join(tmp, 'ws-human')
    await initWorkspaceRepo(workspace)
    const d = makeDeps({
      store,
      env: makeEnv({ phase: 'plan', round: 1 }),
      workspacePath: workspace,
    })
    expect(await runCli(['context'], d)).toBe(0)
    const output = d.out.join('\n')
    expect(output).toContain(`context materialized for ${BUILD} — plan@1`)
    expect(output).toContain('required deposits: plan')
    expect(output).toContain('spec.md — spec@0')
  })
})

describe('runCli — artifact and observe', () => {
  test('artifact put prints the assigned rev; get writes the content to stdout', async () => {
    const file = join(tmp, 'plan.md')
    await writeFile(file, '# The plan\n')
    const d = deps()

    expect(await runCli(['artifact', 'put', 'plan', file], d)).toBe(0)
    expect(d.out).toEqual(['0'])

    const getter = deps()
    expect(await runCli(['artifact', 'get', 'plan@0'], getter)).toBe(0)
    expect(getter.out).toEqual(['# The plan\n'])
  })

  test('artifact put --attach prints only the rev and hosts attachments without publishing a summary', async () => {
    await store.close()
    store = await seedStore({
      imageHost: {
        provider: 'github-release',
        repository: 'acme/review-assets',
        releaseId: 42,
      },
    })
    const forge = new FakeForge({ prAttachments: true })
    const pr = await forge.openPr({
      workspacePath: tmp,
      head: BRANCH,
      base: 'main',
      title: 'Existing PR',
      body: 'Body',
    })
    await store.append(BUILD, {
      actor: KERNEL,
      type: 'finalize.completed',
      payload: { pr },
    })
    const file = join(tmp, 'late.png')
    const bytes = new Uint8Array([137, 80, 78, 71, 9])
    await writeFile(file, bytes)
    const d = makeDeps({
      store,
      env: makeEnv({
        phase: 'verify:visual-check',
        round: 2,
        session: 's_late',
      }),
      workspacePath: tmp,
      forge,
    })

    expect(await runCli(['artifact', 'put', 'visual:late', file, '--attach'], d)).toBe(0)
    expect(d.out).toEqual(['0'])
    expect(forge.prAttachmentUploads).toHaveLength(1)
    expect(forge.comments).toHaveLength(0)
    expect((await store.getEvents(BUILD)).map((event) => event.type)).toContain(
      'pr-attachment.designated',
    )
  })

  test('a late hosted-fact write failure leaves a durable public-asset cleanup pointer', async () => {
    await store.close()
    store = await seedStore({
      imageHost: {
        provider: 'github-release',
        repository: 'acme/review-assets',
        releaseId: 42,
      },
    })
    const forge = new FakeForge({ prAttachments: true })
    const pr = await forge.openPr({
      workspacePath: tmp,
      head: BRANCH,
      base: 'main',
      title: 'Existing PR',
      body: 'Body',
    })
    await store.append(BUILD, {
      actor: KERNEL,
      type: 'finalize.completed',
      payload: { pr },
    })
    const append = store.append.bind(store)
    let failHostedFactOnce = true
    store.append = (async (slug, event) => {
      if (event.type === 'pr-attachment.hosted' && failHostedFactOnce) {
        failHostedFactOnce = false
        throw new Error('hosted fact store unavailable')
      }
      return append(slug, event)
    }) as typeof store.append

    const file = join(tmp, 'late-failure.png')
    await writeFile(file, new Uint8Array([137, 80, 78, 71, 10]))
    const d = makeDeps({
      store,
      env: makeEnv({
        phase: 'verify:visual-check',
        round: 2,
        session: 's_late_failure',
      }),
      workspacePath: tmp,
      forge,
    })

    expect(await runCli(['artifact', 'put', 'visual:late-failure', file, '--attach'], d)).toBe(0)
    expect(d.out).toEqual(['0'])
    expect(forge.prAttachmentUploads).toHaveLength(1)
    expect(forge.comments).toHaveLength(0)

    const events = await store.getEvents(BUILD)
    expect(events.some((event) => event.type === 'pr-attachment.hosted')).toBe(false)
    const observation = events.findLast((event) => event.type === 'observation.recorded')
    const assetRef = 'github-release:acme/review-assets:release/42:asset/1'
    expect(observation?.payload.summary).toContain(`public copy ${assetRef} was uploaded`)
    expect(observation?.payload.summary).toContain('hosted fact store unavailable')
    expect(observation?.payload.refs).toEqual(['visual:late-failure@0', assetRef])
  })

  test('artifact download runs without a phase tuple and writes exact binary bytes', async () => {
    const storeRef = join(tmp, 'artifact-download-store')
    const local = openLocalStore(storeRef)
    await local.createBuild({ slug: 'finished', repo: tmp })
    const bytes = new Uint8Array([137, 80, 78, 71, 0, 255, 1])
    await local.putArtifact('finished', {
      kind: 'visual:wide',
      content: bytes,
    })
    await local.close()
    const out: string[] = []
    const err: string[] = []
    const output = join(tmp, 'frames', 'wide.png')
    const code = await runCli(
      ['artifact', 'download', 'finished', 'visual:wide@0', '--output', output],
      {
        workspacePath: tmp,
        processEnv: { AB_STORE: storeRef },
        exec: async () => ({
          stdout: '',
          stderr: 'not a git repository',
          exitCode: 128,
        }),
        stdout: (line) => out.push(line),
        stderr: (line) => err.push(line),
      },
    )
    expect(code).toBe(0)
    expect(err).toEqual([])
    expect(out.join('\n')).toContain('visual:wide@0')
    expect(new Uint8Array(await Bun.file(output).bytes())).toEqual(bytes)
  })

  test('artifact download validates its nested grammar', async () => {
    for (const argv of [
      ['artifact', 'download'],
      ['artifact', 'download', 'build', 'kind'],
      ['artifact', 'download', 'build', 'kind', '--output'],
      ['artifact', 'download', 'build', 'kind', '--output', '--store'],
      ['artifact', 'download', 'build', 'kind', '--unknown', 'x'],
      ['artifact', 'download', 'build', 'kind', '--output', 'x', '--attach'],
    ]) {
      const d = deps()
      expect(await runCli(argv, d)).toBe(1)
      expect(d.err.join('\n')).toContain('usage: ab artifact download')
    }
  })

  test('--attach is scoped to artifact put', async () => {
    const d = deps()
    expect(await runCli(['artifact', 'get', 'spec', '--attach'], d)).toBe(1)
    expect(d.err.join('\n')).toContain('usage: ab artifact get')
  })

  test('artifact with a bad subcommand prints usage and exits 1', async () => {
    const d = deps()
    expect(await runCli(['artifact', 'list'], d)).toBe(1)
    expect(d.err.join('\n')).toContain('usage: ab artifact <put|get|download>')
  })

  test('observe requires --kind', async () => {
    const d = deps()
    expect(await runCli(['observe', 'a summary'], d)).toBe(1)
    expect(d.err.join('\n')).toContain('requires --kind')
  })

  test('observe records and prints the stamped id; flags split on commas', async () => {
    const d = makeDeps({ store, env: makeEnv({ phase: 'implement', round: 1 }) })
    expect(
      await runCli(
        ['observe', '--kind', 'latent-bug', '--files', 'a.ts,b.ts', 'races', 'under', 'load'],
        d,
      ),
    ).toBe(0)
    expect(d.out).toEqual(['observation recorded: obs_1'])
    const events = await store.getEvents(BUILD)
    const observation = events[events.length - 1]!
    expect(observation.type).toBe('observation.recorded')
    expect(observation.payload).toEqual({
      id: 'obs_1',
      kind: 'latent-bug',
      summary: 'races under load',
      files: ['a.ts', 'b.ts'],
    })
  })
})

describe('runCli — escalate and removed commands', () => {
  test('escalate joins the positional question and passes refs', async () => {
    const d = makeDeps({ store, env: makeEnv({ phase: 'plan', round: 1 }) })
    expect(await runCli(['escalate', 'is', 'the', 'spec', 'right?', '--refs', 'spec@0'], d)).toBe(0)
    expect(d.out).toEqual(['escalation raised: esc_1'])
    const events = await store.getEvents(BUILD)
    const raised = events[events.length - 1]!
    expect(raised.type).toBe('escalation.raised')
    expect(raised.payload).toEqual({
      id: 'esc_1',
      phase: 'plan',
      round: 1,
      source: 'agent',
      question: 'is the spec right?',
      refs: ['spec@0'],
    })
  })

  test('the removed server command fails as unknown', async () => {
    const d = makeDeps({ store, env: makeEnv({ phase: 'implement' }), workspacePath: tmp })
    expect(await runCli(['server', 'start'], d)).toBe(1)
    expect(d.err.join('\n')).toContain('unknown command "server"')
    expect(d.out).toEqual([])
  })

  test('help for the removed server command fails by name', async () => {
    const d = deps()
    expect(await runCli(['help', 'server'], d)).toBe(1)
    expect(d.err.join('\n')).toContain('unknown help command "server"')
  })
})

describe('runCli — §8.7 walkthrough: the implementer session over fakes', () => {
  test('context → (work, commit) → observe → done, asserting the final event sequence', async () => {
    const workspace = join(tmp, 'ws-walk')
    await initWorkspaceRepo(workspace)
    const base = await runGit(['rev-parse', 'main'], workspace)
    await initBareOrigin(workspace, join(tmp, 'walkthrough-origin.git'), BRANCH, base)
    await store.append(BUILD, {
      actor: KERNEL,
      type: 'workspace.provisioned',
      payload: {
        provider: 'git-worktree',
        ref: workspace,
        branch: BRANCH,
        base: { source: 'remote', sha: base },
      },
    })
    await store.append(BUILD, {
      actor: KERNEL,
      type: 'implement.started',
      payload: { round: 1 },
    })
    const d = makeDeps({
      store,
      env: makeEnv({ phase: 'implement', round: 1 }),
      workspacePath: workspace,
    })

    // ab context — hydrates .ab/ with the phase's inputs.
    expect(await runCli(['context'], d)).toBe(0)
    expect(existsSync(join(workspace, '.ab/implement', 'spec.md'))).toBe(true)

    // (work, commit) — .ab/ is gitignored, so notes there keep the tree clean.
    const head = await commitFile(workspace, 'limiter.ts', 'export {}\n', 'add limiter')
    await writeFile(join(workspace, '.ab/implement', 'implement-notes.md'), 'added the limiter\n')

    // ab observe — structured, mid-phase, not a terminal.
    expect(
      await runCli(['observe', '--kind', 'refactor', 'auth', 'module', 'needs', 'splitting'], d),
    ).toBe(0)

    // ab done — validates clean worktree, pushes the branch, emits the event.
    expect(
      await runCli(['done', '--notes', join(workspace, '.ab/implement', 'implement-notes.md')], d),
    ).toBe(0)
    expect(d.out[d.out.length - 1]).toMatch(/implement\.completed recorded \(seq \d+\)/)

    // The final event sequence, exactly (§8.7).
    const events = await store.getEvents(BUILD)
    expect(events.map((event) => event.type)).toEqual([
      'build.created',
      'spec.imported',
      'workspace.provisioned',
      'implement.started',
      'observation.recorded',
      'implement.completed',
    ])
    const completed = events[events.length - 1]!
    expect(completed.payload).toEqual({
      round: 1,
      commits: { base, head },
      artifact: { kind: 'implement-notes', rev: 0 },
    })
    // D7: the push happened kernel-side, triggered by the terminal.
    expect(d.forge.pushes).toEqual([{ workspacePath: workspace, branch: BRANCH }])
  })
})

describe('runCli — ab dispatch flag parsing (§3.3)', () => {
  // `dispatch` routes before any store/env requirement and does its own heavy
  // wiring, so malformed argv must stop before config/store access. Valid argv
  // reaches the real one-shot dispatcher over an empty file-ticket repo.
  async function writeDispatchConfig(): Promise<void> {
    await writeFile(
      join(tmp, 'autobuild.toml'),
      '[roles.default]\nruntime = "claude"\n[tickets]\nsource = "file"\nreadyState = "ready"\ndir = "tickets"\n',
    )
  }

  test('--plain parses', async () => {
    const d = deps()
    expect(await runCli(['dispatch', '--once', '--plain'], { ...d, workspacePath: tmp })).toBe(1)
    expect(d.err.join('\n')).toContain('autobuild.toml: not found')
    expect(d.err.join('\n')).not.toContain('unknown argument')
  })

  test('--store with no value is the same usage error as other sessionless commands', async () => {
    const d = deps()
    expect(await runCli(['dispatch', '--store'], { ...d, workspacePath: tmp })).toBe(1)
    const err = d.err.join('\n')
    expect(err).toContain('--store requires a value')
    expect(err).toContain('usage: ab dispatch')
    expect(d.out).toEqual([])
  })

  test('--store followed by --once rejects before dispatch or state access', async () => {
    await writeDispatchConfig()
    const d = deps()
    const stop = new AbortController()
    stop.abort()

    expect(
      await runCli(['dispatch', '--store', '--once'], {
        ...d,
        workspacePath: tmp,
        signal: stop.signal,
      }),
    ).toBe(1)
    const err = d.err.join('\n')
    expect(err).toContain('--store requires a value')
    expect(err).toContain('--once')
    expect(err).toContain('usage: ab dispatch')
    expect(d.out).toEqual([])
    expect(existsSync(join(tmp, '--once'))).toBe(false)
  })

  test('a valid --store value preserves one-shot dispatch flag ordering', async () => {
    // The local-git forge serves this repository (no base branch yet).
    await runGit(['init'], tmp)
    await writeDispatchConfig()
    await writeFile(
      join(tmp, 'autobuild.toml'),
      `forge = "local-git"\n${await readFile(join(tmp, 'autobuild.toml'), 'utf8')}`,
    )
    const cases = [
      ['--store', join(tmp, 'store-first'), '--once', '--plain', '--interval', '0.001'],
      ['--once', '--plain', '--interval', '0.001', '--store', join(tmp, 'store-last')],
      ['--interval', '0.001', '--store', join(tmp, 'store-middle'), '--plain', '--once'],
    ]

    for (const args of cases) {
      const d = deps()
      expect(await runCli(['dispatch', ...args], { ...d, workspacePath: tmp })).toBe(0)
      expect(d.err).toEqual([])
      expect(d.out.join('\n')).toContain('ab dispatch — one pass')
      expect(d.out.join('\n')).toContain('tick: idle')
      const storeRef = args[args.indexOf('--store') + 1]!
      expect(existsSync(join(storeRef, 'autobuild.sqlite'))).toBe(true)
    }
  })

  test('omitted flags write nothing while explicit forms persist repository facts', async () => {
    await writeDispatchConfig()
    const storeRef = join(tmp, 'durable-flags')
    const d = deps()
    const commandDeps = {
      ...d,
      workspacePath: tmp,
      processEnv: { USER: 'launch-user' },
    }

    expect(await runCli(['dispatch', '--once', '--plain', '--store', storeRef], commandDeps)).toBe(
      0,
    )
    let persisted = openLocalStore(storeRef)
    // The loop's own run boundaries and tick facts now journal unconditionally;
    // omission must still write no durable *setting* fact.
    expect(
      (await persisted.getRepoEvents(tmp)).filter((event) => event.type.endsWith('-set')),
    ).toEqual([])
    await persisted.close()

    expect(
      await runCli(
        ['dispatch', '--once', '--plain', '--store', storeRef, '--no-intake'],
        commandDeps,
      ),
    ).toBe(0)
    persisted = openLocalStore(storeRef)
    expect(
      (await persisted.getRepoEvents(tmp))
        .filter((event) => event.type.endsWith('-set'))
        .map((event) => ({
          actor: event.actor,
          type: event.type,
          payload: event.payload,
        })),
    ).toEqual([
      {
        actor: { kind: 'human', user: 'launch-user' },
        type: 'dispatcher.intake-set',
        payload: { enabled: false, run: expect.stringMatching(/-dispatch-/) },
      },
    ])
    await persisted.close()

    // A no-flag restart reuses the stored projection rather than appending
    // inferred defaults over the operator's explicit choices.
    expect(await runCli(['dispatch', '--once', '--plain', '--store', storeRef], commandDeps)).toBe(
      0,
    )
    persisted = openLocalStore(storeRef)
    expect(
      (await persisted.getRepoEvents(tmp)).filter((event) => event.type.endsWith('-set')).length,
    ).toBe(1)
    await persisted.close()
  })

  test('both forms of each durable repository setting parse', async () => {
    for (const flag of ['--intake', '--no-intake']) {
      const d = deps()
      expect(await runCli(['dispatch', '--once', flag], { ...d, workspacePath: tmp })).toBe(1)
      expect(d.err.join('\n')).toContain('autobuild.toml: not found')
      expect(d.err.join('\n')).not.toContain('unknown argument')
    }
  })

  test('--intake and --no-intake together are a usage error in either order', async () => {
    for (const flags of [
      ['--intake', '--no-intake'],
      ['--no-intake', '--intake'],
    ]) {
      const d = deps()
      expect(await runCli(['dispatch', ...flags], { ...d, workspacePath: tmp })).toBe(1)
      const err = d.err.join('\n')
      expect(err).toContain('--intake and --no-intake cannot be combined')
      expect(err).toContain('usage: ab dispatch')
    }
  })

  test('--auto-merge and --no-auto-merge together are a usage error in either order', async () => {
    for (const flags of [
      ['--auto-merge', '--no-auto-merge'],
      ['--no-auto-merge', '--auto-merge'],
    ]) {
      const d = deps()
      expect(await runCli(['dispatch', ...flags], { ...d, workspacePath: tmp })).toBe(1)
      const err = d.err.join('\n')
      expect(err).toContain('Auto-merge flags are retired')
      expect(err).toContain('usage: ab dispatch')
    }
  })

  test('the intake and auto-merge flag pairs are independent', async () => {
    const d = deps()
    expect(
      await runCli(['dispatch', '--once', '--no-intake', '--auto-merge'], {
        ...d,
        workspacePath: tmp,
      }),
    ).toBe(1)
    expect(d.err.join('\n')).toContain('Auto-merge flags are retired')
    expect(d.err.join('\n')).not.toContain('cannot be combined')
  })

  test('an unknown dispatch flag still errors with the usage string', async () => {
    const d = deps()
    expect(await runCli(['dispatch', '--dashboard'], { ...d, workspacePath: tmp })).toBe(1)
    const err = d.err.join('\n')
    expect(err).toContain('unknown flag --dashboard')
    expect(err).toContain('[--plain]')
    expect(err).toContain('[--intake | --no-intake]')
    expect(err).toContain('[--intake | --no-intake]')
  })

  test('dispatch help advertises both durable repository settings and stored fallback', async () => {
    const d = deps()
    await runCli(['help', 'dispatch'], d)
    const help = d.out.join('\n')
    expect(help).toContain(
      'ab dispatch [--once] [--interval <s>] [--store <ref>] [--plain] [--intake | --no-intake]',
    )
    expect(help).toContain('Durably turn new ticket intake')
    expect(help).toContain('omission')
    expect(help).toContain('On a build, pause or cancel a pending pause')
    expect(help).toContain('On a build, resume a paused or blocked build')
    expect(help).toContain('pause every pausable build and turn intake')
    expect(help).toContain('resume every paused build and turn intake')
  })
})

test('ticket export routes the CLI cancellation signal into migration', async () => {
  await runGit(['init'], tmp)
  await writeFile(join(tmp, 'autobuild.toml'), '[tickets]\nsource = "file"\nreadyState = "ready"\n')
  const controller = new AbortController()
  controller.abort(new Error('export cancelled by caller'))
  const d = deps()
  const destination = join(tmp, 'export')
  expect(
    await runCli(['ticket', 'export', destination], {
      ...d,
      workspacePath: tmp,
      processEnv: { AB_STORE: join(tmp, 'store') },
      signal: controller.signal,
    }),
  ).toBe(1)
  expect(d.err.join('\n')).toContain('export cancelled by caller')
  expect(existsSync(destination)).toBe(false)
})

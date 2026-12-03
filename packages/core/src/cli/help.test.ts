import { describe, expect, test } from 'bun:test'
import { HELP_CATALOG, recognizeHelpRequest, renderCommandHelp, renderTopLevelHelp } from './help'
import { isSessionlessInvocation, runCli } from './main'

const COMMANDS = [
  'operator',
  'help',
  'init',
  'accounts',
  'secrets',
  'connect',
  'disconnect',
  'forge',
  'upgrade',
  'dispatch',
  'ticket',
  'repository',
  'merges',
  'builds',
  'build',
  'watch',
  'web',
  'wait',
  'mcp',
  'pause',
  'resume',
  'answer',
  'start',
  'abort',
  'restack',
  'objective',
  'reopen',
  'hold',
  'merge',
  'priority',
  'models',
  'plugin',
  'context',
  'artifact',
  'observe',
  'issue',
  'done',
  'verdict',
  'propose',
  'escalate',
  'wait-on',
  'harvest',
  'judge',
] as const

function deps(): {
  workspacePath: string
  stdout: (line: string) => void
  stderr: (line: string) => void
  out: string[]
  err: string[]
} {
  const out: string[] = []
  const err: string[] = []
  return {
    workspacePath: '/no/help/dependencies',
    stdout: (line) => out.push(line),
    stderr: (line) => err.push(line),
    out,
    err,
  }
}

describe('layered CLI help catalog', () => {
  test('contains every routed command family once in audience order', () => {
    expect(HELP_CATALOG.map((entry) => entry.name)).toEqual([...COMMANDS])
    expect(new Set(HELP_CATALOG.map((entry) => entry.name)).size).toBe(HELP_CATALOG.length)
    const firstAi = HELP_CATALOG.findIndex((entry) => entry.audience === 'ai')
    expect(firstAi).toBeGreaterThan(0)
    expect(HELP_CATALOG.slice(0, firstAi).every((entry) => entry.audience === 'human')).toBe(true)
    expect(HELP_CATALOG.slice(firstAi).every((entry) => entry.audience === 'ai')).toBe(true)
  })

  test('overview orients before exactly two audience sections and keeps entries one-line', () => {
    const help = renderTopLevelHelp()
    const lines = help.split('\n')
    const human = lines.indexOf('Human-first commands:')
    const ai = lines.indexOf('AI-first commands:')

    expect(help).toContain('Primary human workflow:')
    expect(help).toContain('bun add -d --exact @defrex/autobuild')
    expect(help).toContain('`bun ab init`')
    expect(help).toContain('`bun ab dispatch`')
    expect(help).toContain('ab help <command>')
    expect(help).toContain('ab <command> --help')
    expect(human).toBeGreaterThan(lines.indexOf('Primary human workflow:'))
    expect(ai).toBeGreaterThan(human)
    expect(lines.filter((line) => line.endsWith('-first commands:'))).toEqual([
      'Human-first commands:',
      'AI-first commands:',
    ])

    const entries = lines.filter((line) => /^ {2}ab [a-z-]+\s{2,}\S/.test(line))
    expect(entries).toHaveLength(COMMANDS.length)
    expect(entries.map((line) => /^ {2}ab ([a-z-]+)/.exec(line)?.[1])).toEqual([...COMMANDS])
    for (const line of entries) {
      expect(line).not.toContain('[')
      expect(line).not.toContain('<')
      expect(line.split('\n')).toHaveLength(1)
    }
  })

  test('help, --help, and -h are byte-identical while bare ab uses stderr', async () => {
    const outputs: string[] = []
    for (const alias of ['help', '--help', '-h']) {
      const d = deps()
      expect(await runCli([alias], d)).toBe(0)
      expect(d.err).toEqual([])
      expect(d.out).toHaveLength(1)
      outputs.push(d.out[0]!)
    }
    expect(new Set(outputs)).toEqual(new Set([renderTopLevelHelp()]))

    const bare = deps()
    expect(await runCli([], bare)).toBe(1)
    expect(bare.out).toEqual([])
    expect(bare.err).toEqual([renderTopLevelHelp()])
  })

  test('both detailed forms are byte-identical for every family without session deps', async () => {
    for (const command of COMMANDS) {
      const canonical = deps()
      const flag = deps()
      expect(await runCli(['help', command], canonical)).toBe(0)
      expect(await runCli([command, '--help'], flag)).toBe(0)
      expect(canonical.err).toEqual([])
      expect(flag.err).toEqual([])
      expect(canonical.out).toEqual([renderCommandHelp(command)])
      expect(flag.out).toEqual(canonical.out)
    }
  })

  test('update help resolves to the canonical upgrade page without adding an overview row', async () => {
    const outputs: string[] = []
    for (const argv of [
      ['help', 'upgrade'],
      ['upgrade', '--help'],
      ['help', 'update'],
      ['update', '--help'],
    ]) {
      const d = deps()
      expect(await runCli(argv, d)).toBe(0)
      expect(d.err).toEqual([])
      expect(d.out).toHaveLength(1)
      outputs.push(d.out[0]!)
    }

    expect(new Set(outputs)).toEqual(new Set([renderCommandHelp('upgrade')]))
    expect(renderCommandHelp('update')).toBe(renderCommandHelp('upgrade'))
    expect(outputs[0]).toContain('`ab update` is an accepted alias')
    expect(HELP_CATALOG.filter((entry) => entry.name === 'upgrade')).toHaveLength(1)
    expect(HELP_CATALOG.some((entry) => entry.name === 'update')).toBe(false)
    expect(renderTopLevelHelp()).not.toMatch(/^ {2}ab update\s/m)
  })

  test('detailed pages retain nested forms, flags, and behavioral notes from flat help', () => {
    const expected: Record<(typeof COMMANDS)[number], string[]> = {
      operator: [
        'ab operator dispatcher [human|agent] [--json]',
        '.autobuild/local.toml',
        'normalize',
        'no store',
      ],
      merges: ['ab merges', '--json', '--store', 'ab merge', 'ab hold'],
      accounts: ['accounts login NAME', '--local', '--project', 'tokens are never printed'],
      secrets: ['secrets set NAME', 'stdin', 'owner credential'],
      connect: ['ab connect [--tickets] [url]', 'approval', 'credential'],
      disconnect: ['ab disconnect', 'Revokes', 'locally'],
      forge: ['ab forge webhook [--rotate]', 'shown once', 'at most once a day'],
      help: ['ab help <command>', 'requires no', 'AB_*'],
      init: [
        'ab init [target] [--force]',
        'stack-neutral',
        'fixed product',
        'setup agent',
        'exit status',
        'never overwrites autobuild.toml',
      ],
      upgrade: [
        'ab upgrade [target]',
        '`ab update` is an accepted alias',
        '--no-self-update',
        '--version <semver>',
        '--no-commit',
        'latest published',
        'package.json',
        'bun.lock',
        'Three-way merge',
        'Unrelated staged',
        'missing its pre-update baseline',
        'pre-attempt index',
        'merge-derived exit status',
        'outside sessions',
      ],
      dispatch: [
        '--takeover',
        'Hosted placement defaults to viewer',
        'Unreadable placement fails closed',
        '--viewer',
        '--dispatched-by <label>',
        'Every viewer frame says viewer',
        'close only the viewer',
        '--intake | --no-intake',
        'omission',
        '--no-intake',
        'TTY controls:',
        'Up/Down',
        'h         Toggle harvesting when the global row is selected.',
        'i         Toggle intake when the global row is selected.',
        'l         Merge the selected ready build.',
        'p         On the global row, pause every pausable build and turn intake',
        'On a build, pause or cancel a pending pause; on Harvest,',
        'r         On the global row, resume every paused build and turn intake',
        'On a build, resume a paused or blocked build.',
        'ab pause --all and ab resume --all are the sessionless equivalents',
        'Enter submits',
        '--plain',
        '[--web [--port <n>] [--host <addr>] [--json]]',
        'As for ab web; valid only with --web',
        'only the URL announcement line',
        'under --plain or without a TTY the web',
        'While no browser is connected',
        'binds before the repository lease',
        'keeps working across automatic runtime upgrades',
        '--web cannot be combined with --once',
      ],
      ticket: [
        'ticket create',
        '--state <state>',
        'overrides [tickets].createState',
        'passed through unchanged and validated by the source',
        'ticket update',
        'ticket block',
        'ticket unblock',
        'ticket list',
        'ticket search',
        'ticket show',
        'ticket move',
        'same ready criteria as dispatch',
        'first id is always the ticket being changed',
      ],
      repository: [
        'repository status [--json] [--store <ref>]',
        'ticket-intake setting',
        'repository-wide pause',
        '[[merge]]',
        'intake on and repository pause off',
        '--store overrides AB_STORE',
        'starts no dispatcher',
        'writes no state',
      ],
      builds: [
        '--queued',
        '--all',
        '--json',
        '--store',
        'running, paused, blocked',
        'requires no session identity',
        'repository-wide list is denied',
        'malformed or partial identity is rejected',
      ],
      build: [
        'build status',
        '--events <n>',
        'escalations',
        'lease',
        'requires no session identity',
        'permits only the ambient build',
      ],
      watch: [
        '--operator registers advisory presence',
        'Only flagged watches write liveness',
        'ab watch [<slug>...] [--repository] [--operator] [--event <glob>]... [--since <cursor>] [--timeout <duration>] [--interval <duration>] [--count <n>] [--json] [--store <ref>]',
        '--repository',
        '--event <glob>',
        '--since <cursor>',
        '--timeout <dur>',
        '--interval <dur>',
        '--count <n>',
        '--json',
        '--store <ref>',
        'escalation.raised',
        'dispatcher.tick-failure-persistent',
        'build.merge-decision',
        'harvest.recovery-exhausted',
        '15 minutes',
        'five minutes',
        'Old v1',
        'openEscalations',
        'once per failing read source',
        '"cursor": …',
        'exit 0',
        'exit 1',
        'appends no event',
        'permits only the ambient build',
      ],
      web: [
        'ab web [--port <n>] [--host <addr>] [--json] [--store <ref>]',
        'appends no event',
        'no dispatcher lease',
        'operator presence',
        'Host header',
        'beyond loopback',
        'already in use',
        '{"url":"http://127.0.0.1:<port>/"}',
        'reads nothing',
        'ab web status [--json] [--store <ref>]',
        '<state root>/web/<pid>.json',
        'no store reads, no network',
      ],
      wait: [
        'ab wait [<slug>...] (--for <condition> | --event <glob>)... [--since <cursor>] [--timeout <duration>] [--interval <duration>] [--json] [--store <ref>]',
        '--for',
        '--event <glob>',
        '--since <cursor>',
        '--timeout',
        '--interval',
        '--json',
        '--store <ref>',
        'pr=merged',
        'phase=<phase>',
        'verify:<step>',
        'attention',
        'kubectl wait',
        '--event conditions match only events appended after the command started',
        'cursor-resumed backlog after --since',
        'exit 0',
        'exit 1',
        'exit 2',
        'exit 3',
        'exit 4',
        '"cursor": …',
        'condition',
        'once per failing read source',
        'appends no event',
        'permits only the ambient build',
      ],
      mcp: ['ab mcp [--store <ref>] [--repo <id>]', 'primary local', 'fails closed'],
      pause: [
        'pause <slug>',
        '--store',
        'sessionless',
        'ab pause --all [--store <ref>] [--json]',
        'durably holds every queued build',
        'turns ticket intake off',
        'no dispatcher tick gives a',
        'queued build a runner',
        'pending',
        'pause is never cancelled',
        '--json emits that summary as JSON',
        'phase session may not use --all',
        'exits',
        'nonzero and reports which of',
        'the two repository facts landed and which builds were requested',
      ],
      resume: [
        'resume <slug>',
        'does not answer open',
        'ab answer',
        'ab resume --all [--store <ref>] [--json]',
        'durably releases the queued-build hold',
        'turns ticket intake back on',
        'launchable on the next ordinary tick',
        'left to ab answer',
        '--json emits that',
        'A phase session may not',
        'use --all',
      ],
      answer: ['answer <slug>', 'bare retry', 'resume is requested last'],
      start: [
        'start <ticket-id>',
        '--priority manual|urgent|high|normal|low',
        '--cancel',
        'whether or not intake is on',
        'open-PR backpressure',
        'manual is admission-only',
        'ticket.start-settled',
      ],
      abort: ['abort <slug>', '--store', 'sessionless'],
      restack: ['restack <node>', '--store', 'sessionless'],
      objective: [
        'objective <node>',
        '--threshold',
        '--epsilon n|n%',
        '--stop-mode',
        '--stop [--drain|--abort]',
        'not merge',
        'sessionless',
      ],
      reopen: [
        'reopen <slug> --feedback',
        '--revise-spec-from-ticket',
        'reopen.json',
        'sessionless',
      ],
      hold: ['hold <slug>'],
      merge: ['merge <slug>'],
      priority: [
        'priority <slug> urgent|high|normal|low',
        'build.priority-set',
        'never the ticket',
      ],
      models: ['models [query] [--available]', 'provider-qualified', 'outside sessions'],
      plugin: ['plugin list', 'plugin doctor', 'plugin test', 'AB_RUN_LIVE_PORT_CONTRACTS=1'],
      context: ['context [--json]', 'Hydrate $AB_CONTEXT_DIR/', 'inside a build session'],
      artifact: [
        'artifact put',
        '--attach',
        'artifact get',
        'artifact download',
        'exact artifact bytes',
        'requires no session identity',
        'only the ambient build',
        'stream:<id>[@rev]',
        'ab harvest status',
        'fails closed',
      ],
      observe: ['followup|refactor|latent-bug', '--files', '--refs', 'not a terminal'],
      issue: ['downgrade <N> --reason <text>', 'one-way', 'not a terminal'],
      done: [
        'done [--notes <file>] [--no-improvement <reason>]',
        'terminal command',
        'exactly one terminal',
        'harness path is refused',
      ],
      propose: ['propose <file>', '--none <reason>', 'never create tickets', 'exactly one'],
      verdict: [
        'approve|revise|escalate|pass|fail|skip',
        '--findings',
        '--report',
        'phase-dependent',
      ],
      escalate: [
        'escalate <question>',
        '--refs',
        'Park the build',
        'external judgment',
        'operator agent or a human',
        'terminal command',
      ],
      'wait-on': [
        'wait-on <ticket-id>...',
        '--reason',
        'terminal command',
        'without holding',
        'ab answer',
        'restacks onto its target',
        'clean worktree',
      ],
      harvest: [
        'harvest status',
        'harvest context',
        'harvest submit',
        'harvest verdict',
        'sessionless',
        'harvest session',
      ],
      judge: [
        'judge context',
        'judge prefer <A|B|tie>',
        '--reason-file',
        'reads no store',
        'exactly once',
        'runner-provided judge',
      ],
    }

    for (const command of COMMANDS) {
      const detail = renderCommandHelp(command)
      for (const fact of expected[command]) expect(detail).toContain(fact)
    }

    const escalate = renderCommandHelp('escalate')
    expect(escalate).not.toContain('for a human')
    expect(escalate).not.toContain('human input')

    const dispatch = renderCommandHelp('dispatch')
    expect(renderTopLevelHelp()).not.toContain('ab server')
    expect(dispatch).not.toContain('p         Toggle intake')
    expect(dispatch).not.toContain('selected Harvest workflow or build')
  })

  test('store-read failure wording states the per-source scope, not an unconditional once', () => {
    // page() joins help entries with '\n', so a phrase can be split across an
    // entry boundary; normalize whitespace so the stale-phrase guard below is
    // wrap-insensitive and fails however the wording happens to be wrapped.
    const unwrapped = (text: string): string => text.replace(/\s+/g, ' ')
    // By-construction pin: a phrase wrapped exactly the way the wait help
    // wraps its store-read sentence is reassembled by the normalizer, so the
    // negative guard cannot be defeated by moving the wrap.
    expect(unwrapped('is reported once\non stderr')).toContain('is reported once on stderr')
    expect(unwrapped('once per failing\nread source')).toContain('once per failing read source')
    for (const command of ['watch', 'wait'] as const) {
      const detail = unwrapped(renderCommandHelp(command))
      expect(detail).toContain('once per failing read source')
      // The stale claim overstated deduplication: on the remote path each
      // tracked stream and the discovery pass carries its own failure streak.
      expect(detail).not.toContain('is reported once on stderr')
    }
  })

  test('unknown and malformed help requests fail with targeted feedback', async () => {
    for (const command of ['frobnicate', 'server']) {
      const unknown = deps()
      expect(await runCli(['help', command], unknown)).toBe(1)
      expect(unknown.out).toEqual([])
      expect(unknown.err.join('\n')).toContain(`unknown help command "${command}"`)
    }

    const malformed = deps()
    expect(await runCli(['help', 'context', 'extra'], malformed)).toBe(1)
    expect(malformed.err.join('\n')).toContain('usage: ab help [command]')
  })

  test('the recognizer and binary classifier lift exact help forms only', () => {
    expect(recognizeHelpRequest(['help'])).toEqual({ kind: 'overview' })
    expect(recognizeHelpRequest(['help', 'context'])).toEqual({
      kind: 'command',
      command: 'context',
    })
    expect(recognizeHelpRequest(['context', '--help'])).toEqual({
      kind: 'command',
      command: 'context',
    })
    expect(recognizeHelpRequest(['help', '--help'])).toEqual({
      kind: 'command',
      command: 'help',
    })
    expect(recognizeHelpRequest(['context', '--help', 'extra'])).toBeUndefined()
    expect(isSessionlessInvocation(['update', '--help'])).toBe(true)

    for (const command of [
      'context',
      'artifact',
      'observe',
      'issue',
      'server',
      'done',
      'verdict',
      'escalate',
      'harvest',
    ]) {
      expect(isSessionlessInvocation([command, '--help'])).toBe(true)
    }
    expect(isSessionlessInvocation(['operator', 'dispatcher'])).toBe(true)
    expect(isSessionlessInvocation(['repository', 'status'])).toBe(true)
    expect(isSessionlessInvocation(['mcp'])).toBe(true)
    expect(isSessionlessInvocation(['mcp', '--repo', 'acme/widgets'])).toBe(true)
    expect(isSessionlessInvocation(['context'])).toBe(false)
    expect(isSessionlessInvocation(['context', '--help', 'extra'])).toBe(false)
    expect(isSessionlessInvocation(['artifact', 'put'])).toBe(false)
    expect(isSessionlessInvocation(['harvest', 'context'])).toBe(false)
  })
})

test('watch help names every durable default and wait help includes failed nodes', async () => {
  const { BUILD_ATTENTION_EVENTS } = await import('./watch')
  const watch = renderCommandHelp('watch')
  for (const type of BUILD_ATTENTION_EVENTS) expect(watch).toContain(type)
  expect(watch).toContain('failed node verification')
  expect(renderCommandHelp('wait')).toContain('failed node verification')
  const defaults = watch.slice(watch.indexOf('Default filter'), watch.indexOf('Restack conflicts'))
  expect(defaults).not.toContain('restack.replayed')
  expect(defaults).not.toContain('node.item-conflicted')
  expect(renderCommandHelp('wait')).toContain('--for restack-conflicted')
})

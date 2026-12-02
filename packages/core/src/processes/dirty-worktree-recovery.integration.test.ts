import { temporaryDirectories as ownTempDirectories } from '../testing/temp-directories'
import { afterEach, expect, test } from 'bun:test'
import { mkdir, readFile, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { seedStore, BUILD, BRANCH } from '../cli/testkit'
import { parseConfig } from '../config/load'
import { KERNEL, humanActor } from '../events/envelope'
import type { AbEvent, EventWrite } from '../events/catalog'
import { sequentialIds } from '../ids'
import { LocalGitForge } from '../ports/forge/local-git'
import { bunExec } from '../ports/forge/github'
import type { Exec } from '../ports/workspace/git-worktree'
import { defaultTurnResult, ScriptedAgentRunner } from '../ports/runner/fake'
import { leafRestackLog } from '../kernel/generators/leaf-restack-log'
import { done, verdict } from '../cli/terminals'
import { buildContext } from '../cli/context'
import { parseAbPhase } from '../cli/env'
import { readBuildFacts } from '../store/reduced-reads'
import { BuildRunner } from './build-runner'

const mkdtemp = ownTempDirectories(afterEach)

const configToml = (setup?: string) => `
[roles.default]
runtime = "scripted"
[tickets]
source = "file"
readyState = "ready"
[commands]
test = "true"
${setup === undefined ? '' : `setup = ${JSON.stringify(setup)}`}
[[generated]]
paths = ["gen.txt"]
command = "true"
[verify]
steps = ["unit"]
[verify.unit]
kind = "check"
command = "test"
`

type Env = Parameters<typeof done>[0]['env']

/**
 * A leaf build whose change edits src/b.ts while main moved elsewhere, so
 * its verify-entry restack replays cleanly. The seed ends at code-review
 * approval (`through: 'approved'`) or at implement completion (`'implemented'`).
 * Implement sessions commit src/a.ts and revert gen.txt; code-review approves.
 */
async function dirtyLeaf(
  opts: {
    setup?: string
    through?: 'approved' | 'implemented'
    /** The target's upstream commit; by default it touches no leaf path. */
    upstream?: Record<string, string>
    /** Extra base-commit files and repository config. */
    files?: Record<string, string | Uint8Array>
    config?: [string, string][]
  } = {},
) {
  const cwd = await mkdtemp(join(tmpdir(), 'ab-dirty-leaf-'))
  const git = async (args: string[]) => {
    const result = await bunExec(['git', ...args], { cwd })
    if (result.exitCode !== 0) throw new Error(result.stderr)
    return result.stdout.trim()
  }
  const commit = async (files: Record<string, string | Uint8Array>, message: string) => {
    for (const [name, text] of Object.entries(files)) {
      await mkdir(dirname(join(cwd, name)), { recursive: true })
      await writeFile(join(cwd, name), text)
    }
    await git(['add', '-A'])
    await git(['commit', '-qm', message])
    return git(['rev-parse', 'HEAD'])
  }
  const toml = configToml(opts.setup)
  await git(['init', '-q', '-b', 'main'])
  for (const [key, value] of [
    ['user.name', 'Test'],
    ['user.email', 'test@example.invalid'],
    ['commit.gpgsign', 'false'],
    ...(opts.config ?? []),
  ])
    await git(['config', key!, value!])
  const base = await commit(
    {
      'autobuild.toml': toml,
      '.gitignore': '.ab/\n',
      'gen.txt': 'base\n',
      'src/a.ts': 'a0\n',
      'src/b.ts': 'b0\n',
      ...opts.files,
    },
    'base',
  )
  await git(['checkout', '-qb', BRANCH])
  const oldHead = await commit({ 'src/b.ts': 'b1\n' }, 'leaf')
  await git(['checkout', '-q', 'main'])
  const target = await commit(opts.upstream ?? { 'main.txt': 'upstream\n' }, 'upstream')
  await git(['checkout', '-q', BRANCH])

  const store = await seedStore()
  await store.append(BUILD, {
    actor: KERNEL,
    type: 'workspace.provisioned',
    payload: {
      provider: 'git-worktree',
      remote: false,
      ref: cwd,
      branch: BRANCH,
      base: { source: 'remote', sha: base },
    },
  })
  await store.putArtifact(BUILD, { kind: 'pr-description', content: 'Leaf change\n' })
  for (const event of leafRestackLog().slice(2, opts.through === 'implemented' ? 5 : 6)) {
    const payload =
      event.type === 'implement.completed'
        ? { ...event.payload, commits: { base, head: oldHead } }
        : event.payload
    await store.append(BUILD, { actor: event.actor, type: event.type, payload })
  }
  await store.append(BUILD, {
    actor: KERNEL,
    type: 'target.moved',
    payload: { branch: 'main', sha: target },
  })
  const forge = new LocalGitForge({ exec: bunExec, repoRoot: cwd })
  const sessions: string[] = []
  const guidance: string[] = []
  const deps = {
    store: store.scopeBuild(BUILD),
    config: parseConfig(toml),
    runtimes: {
      scripted: {
        runner: new ScriptedAgentRunner({
          script: async (ctx) => {
            const parsed = parseAbPhase(ctx.opts.env.AB_PHASE!)
            sessions.push(`${parsed.phase}@${parsed.round}`)
            const env: Env = {
              store: 'local',
              build: BUILD,
              phase: parsed.phase,
              round: parsed.round,
              session: ctx.opts.env.AB_SESSION!,
            }
            const manifest = await buildContext({ store, env, workspacePath: cwd, exec: bunExec })
            const guidancePath = join(cwd, manifest.contextDir, 'guidance.json')
            if (manifest.feedback !== undefined && 'guidance' in manifest.feedback)
              guidance.push(await readFile(guidancePath, 'utf8'))
            await rm(join(cwd, manifest.contextDir), { recursive: true, force: true })
            const notes = `${cwd}-notes.md`
            await writeFile(notes, 'Handled the dirty worktree.\n')
            const terminal = {
              store,
              forge,
              workspacePath: cwd,
              exec: bunExec,
              ids: sequentialIds(),
              env,
            }
            try {
              if (parsed.phase === 'implement') {
                // Follow set-aside guidance: re-apply the patch, keep its side.
                const setAside = guidance.at(-1)?.match(/download \\"\$AB_BUILD\\" (\S+)/)?.[1]
                if (setAside !== undefined && (await git(['status', '--porcelain'])) === '') {
                  const patch = `${cwd}-set-aside.patch`
                  await writeFile(patch, (await store.getArtifact(BUILD, setAside))!.content)
                  await bunExec(['git', 'apply', '--binary', '--3way', patch], { cwd })
                  await rm(patch)
                  expect(await readFile(join(cwd, 'src/a.ts'), 'utf8')).toContain('dirty')
                  await writeFile(join(cwd, 'src/a.ts'), 'dirty\n')
                }
                await git(['checkout', '-q', 'HEAD', '--', 'gen.txt'])
                await git(['add', 'src/a.ts'])
                await git(['commit', '-qm', 'Keep the src/a.ts change'])
                await done(terminal, { notes })
              } else if (parsed.phase === 'code-review') {
                await verdict(terminal, { verdict: 'approve', notes })
              } else throw new Error(`unexpected ${parsed.phase} session`)
            } finally {
              await rm(notes, { force: true })
            }
            return defaultTurnResult()
          },
        }),
        servesModels: [],
      },
    },
    workspacePath: cwd,
    branch: BRANCH,
    slug: BUILD,
    exec: bunExec as Exec,
    forge,
    ids: sequentialIds(),
    clock: () => new Date(),
    instance: 'test',
    host: 'test',
    opts: { maxPhaseAttempts: 3 },
  }
  await store.claimLease(BUILD, 'test', 3_600_000)
  const events = () => store.getEvents(BUILD)
  const facts = async () => (await readBuildFacts(store, BUILD)).value
  const dirtyRaises = async () =>
    (await events()).filter(
      (event): event is Extract<AbEvent, { type: 'escalation.raised' }> =>
        event.type === 'escalation.raised' && event.payload.policyCause === 'dirty-worktree',
    )
  return {
    cwd,
    git,
    store,
    deps,
    oldHead,
    sessions,
    guidance,
    events,
    facts,
    dirtyRaises,
    dirty: (files: Record<string, string | Uint8Array>) =>
      Promise.all(Object.entries(files).map(([name, text]) => writeFile(join(cwd, name), text))),
    answer: async (resolution: 'guidance' | 'retry' = 'guidance') => {
      const open = (await facts()).state.openEscalations
      expect(open.map((e) => e.policyCause)).toEqual(['dirty-worktree'])
      await store.append(BUILD, {
        actor: humanActor('operator'),
        type: 'escalation.answered',
        payload: {
          id: open[0]!.id,
          answer: resolution === 'guidance' ? 'Commit src/a.ts.' : 'Retry without guidance.',
          resolution,
        },
      })
    },
    /** Step until a restack completes after code round 2's approval. */
    runToRecovered: async (limit = 14) => {
      for (let step = 0; step < limit; step++) {
        const current = await facts()
        if (current.log.restack.completed && current.log.code.rounds.get(2)?.verdict) return
        await new BuildRunner(deps).step()
      }
      throw new Error('the build did not recover')
    },
  }
}

const recoveredOnBranch = async (leaf: Awaited<ReturnType<typeof dirtyLeaf>>) => {
  expect(await leaf.git(['show', `${BRANCH}:src/a.ts`])).toBe('dirty')
  expect(await leaf.git(['status', '--porcelain', '--untracked-files=no'])).toBe('')
  expect((await leaf.events()).some((event) => event.type === 'build.aborted')).toBe(false)
  expect(await leaf.dirtyRaises()).toHaveLength(1)
}

test('declared generated dirt is discarded before a restack replays', async () => {
  const leaf = await dirtyLeaf()
  await leaf.dirty({ 'gen.txt': 'stale\n' })
  await new BuildRunner(leaf.deps).step()
  const facts = await leaf.facts()
  expect(facts.log.restack.completed).toBeDefined()
  expect(await leaf.git(['show', `${BRANCH}:gen.txt`])).toBe('base')
  expect(
    facts.state.observations.filter((o) => o.id.includes(':generated-dirt:')).map((o) => o.files),
  ).toEqual([['gen.txt']])
})

test('undeclared dirt refuses a fresh restack with its paths and recovers through implement', async () => {
  const leaf = await dirtyLeaf()
  await leaf.dirty({ 'src/a.ts': 'dirty\n', 'gen.txt': 'stale\n' })
  await new BuildRunner(leaf.deps).step()
  const events = await leaf.events()
  expect(events.some((e) => e.type === 'restack.prepared' || e.type === 'phase.failed')).toBe(false)
  const [raise] = await leaf.dirtyRaises()
  expect(raise!.payload.question).toContain(
    'restack preparation found uncommitted tracked changes outside [[generated]]: src/a.ts.',
  )
  expect(raise!.payload.question).not.toContain('gen.txt')
  expect(await readFile(join(leaf.cwd, 'gen.txt'), 'utf8')).toBe('stale\n')
  await leaf.answer('retry')
  await leaf.runToRecovered()
  expect(leaf.sessions).toEqual(['implement@2', 'code-review@2'])
  expect(leaf.guidance[0]).toContain('src/a.ts')
  expect(leaf.guidance[0]).toContain('Operator answer: retry.')
  await recoveredOnBranch(leaf)
})

test('a frozen restack without intent is superseded, keeping the dirt for implement', async () => {
  const leaf = await dirtyLeaf()
  // Interrupt the first replay checkout, after restack.prepared is durable.
  let interrupt = true
  leaf.deps.exec = (async (argv, options) => {
    if (interrupt && argv[1] === 'checkout' && argv[2] === '--detach') {
      interrupt = false
      return { exitCode: 1, stdout: '', stderr: 'interrupted' }
    }
    return bunExec(argv, options)
  }) as Exec
  await new BuildRunner(leaf.deps).step()
  const prepared = (await leaf.facts()).log.restack.active
  expect(prepared).toBeDefined()
  await leaf.dirty({ 'src/a.ts': 'dirty\n' })
  await new BuildRunner(leaf.deps).step()
  expect((await leaf.dirtyRaises())[0]!.payload.question).toContain('src/a.ts')
  await leaf.answer()
  expect((await new BuildRunner(leaf.deps).step()).kind).toBe('supersede-dirty-preparation')
  const superseded = (await leaf.events()).findLast((e) => e.type === 'reconcile.superseded')
  expect(superseded?.payload).toMatchObject({ cause: 'dirty-worktree', restackId: prepared!.id })
  expect((await leaf.facts()).log.restack.active).toBeUndefined()
  expect(await readFile(join(leaf.cwd, 'src/a.ts'), 'utf8')).toBe('dirty\n')
  await leaf.runToRecovered()
  expect(leaf.guidance[0]).toContain('Operator answer: Commit src/a.ts.')
  await recoveredOnBranch(leaf)
})

/** Record a restack's publish intent, then stop before the forge replace. */
async function intendedLeaf(opts: Parameters<typeof dirtyLeaf>[0] = {}) {
  const leaf = await dirtyLeaf(opts)
  const original = leaf.deps.forge.rewrite
  let interrupt = true
  Object.defineProperty(leaf.deps.forge, 'rewrite', {
    get: () => ({
      ...original,
      replace: async (input: Parameters<typeof original.replace>[0]) => {
        if (interrupt) {
          interrupt = false
          throw new Error('stopped before the forge replace')
        }
        return original.replace(input)
      },
    }),
  })
  await new BuildRunner(leaf.deps).step()
  const intent = (await leaf.facts()).log.restack.intent
  expect(intent).toBeDefined()
  return { leaf, intent: intent! }
}

for (const workspace of ['a replacement workspace', 'the same workspace'] as const)
  test(`an intended restack in ${workspace} settles first with the dirt set aside`, async () => {
    const { leaf, intent } = await intendedLeaf()
    if (workspace === 'a replacement workspace') {
      await leaf.git(['checkout', '-q', BRANCH])
      expect(await leaf.git(['rev-parse', 'HEAD'])).toBe(leaf.oldHead)
    } else expect(await leaf.git(['rev-parse', 'HEAD'])).toBe(intent.headSha)
    await leaf.dirty({ 'src/a.ts': 'dirty\n' })
    await new BuildRunner(leaf.deps).step()
    // Only the interrupted forge replace failed; the dirt raised, never failed.
    expect((await leaf.events()).filter((e) => e.type === 'phase.failed')).toHaveLength(1)
    const [raise] = await leaf.dirtyRaises()
    expect(raise!.payload.question).toContain('src/a.ts')
    await leaf.answer()
    await new BuildRunner(leaf.deps).step()
    const facts = await leaf.facts()
    expect(facts.log.restack.completed?.headSha).toBe(intent.headSha)
    expect(facts.state.observations.map((o) => o.id)).toContain(
      `dirty-worktree:${raise!.payload.id}:set-aside`,
    )
    const patch = await leaf.store.getArtifact(BUILD, `dirty-worktree-${raise!.payload.id}`)
    const patchFile = join(leaf.cwd, '.ab', 'set-aside.patch')
    await mkdir(dirname(patchFile), { recursive: true })
    await writeFile(patchFile, patch!.content)
    await leaf.git(['apply', '--binary', '--3way', patchFile])
    await rm(patchFile)
    expect(await readFile(join(leaf.cwd, 'src/a.ts'), 'utf8')).toBe('dirty\n')
    await leaf.runToRecovered()
    expect(leaf.guidance[0]).toContain(`dirty-worktree-${raise!.payload.id}`)
    await recoveredOnBranch(leaf)
  })

test('a set-aside interrupted before its reset preserves what setup rewrote on relaunch', async () => {
  const { leaf } = await intendedLeaf({ setup: "printf 'second\\n' > src/a.ts" })
  await leaf.dirty({ 'src/a.ts': 'first\n', 'src/b.ts': 'dirty b\n' })
  await new BuildRunner(leaf.deps).step()
  const [raise] = await leaf.dirtyRaises()
  await leaf.answer()
  const exec = leaf.deps.exec
  leaf.deps.exec = (async (argv, options) => {
    if (argv[1] === 'reset' && argv[2] === '-q') throw new Error('stopped before the reset')
    return exec(argv, options)
  }) as Exec
  await expect(new BuildRunner(leaf.deps).step()).rejects.toThrow('stopped before the reset')
  leaf.deps.exec = exec
  const relaunched = new BuildRunner(leaf.deps)
  await relaunched.attach()
  expect(await readFile(join(leaf.cwd, 'src/a.ts'), 'utf8')).toBe('second\n')
  await relaunched.step()
  expect((await leaf.facts()).log.restack.completed).toBeDefined()
  const kind = `dirty-worktree-${raise!.payload.id}`
  const text = async (rev?: number) =>
    new TextDecoder().decode((await leaf.store.getArtifact(BUILD, kind, rev))!.content)
  expect(await text(0)).toContain('+first')
  expect(await text()).toContain('+second')
  expect(await text()).toContain('+dirty b')
})

test('a set-aside patch round-trips textconv and binary files byte-exactly', async () => {
  const bytes = (...values: number[]) => new Uint8Array(values)
  const { leaf } = await intendedLeaf({
    files: { '.gitattributes': 'src/a.ts diff=conv\n', 'logo.bin': bytes(0, 1, 2, 0xff) },
    config: [['diff.conv.textconv', 'sed s/^/CONV:/']],
  })
  const dirt = { 'src/a.ts': 'dirty\n', 'logo.bin': bytes(0, 0xfe, 0x80, 9, 0) }
  await leaf.dirty(dirt)
  await new BuildRunner(leaf.deps).step()
  const [raise] = await leaf.dirtyRaises()
  await leaf.answer()
  await new BuildRunner(leaf.deps).step()
  expect((await leaf.facts()).log.restack.completed).toBeDefined()
  expect(await leaf.git(['status', '--porcelain', '--untracked-files=no'])).toBe('')
  const patch = await leaf.store.getArtifact(BUILD, `dirty-worktree-${raise!.payload.id}`)
  expect(new TextDecoder().decode(patch!.content)).not.toContain('CONV:')
  const patchFile = join(leaf.cwd, '.ab', 'set-aside.patch')
  await mkdir(dirname(patchFile), { recursive: true })
  await writeFile(patchFile, patch!.content)
  await leaf.git(['apply', '--binary', '--3way', patchFile])
  for (const [name, content] of Object.entries(dirt))
    expect(new Uint8Array(await readFile(join(leaf.cwd, name)))).toEqual(
      typeof content === 'string' ? new TextEncoder().encode(content) : content,
    )
})

test('generated dirt at an intended head is discarded and the candidate publishes', async () => {
  const { leaf, intent } = await intendedLeaf()
  await leaf.dirty({ 'gen.txt': 'stale\n' })
  await new BuildRunner(leaf.deps).step()
  const facts = await leaf.facts()
  expect(facts.log.restack.completed?.headSha).toBe(intent.headSha)
  expect(await leaf.dirtyRaises()).toEqual([])
  expect(facts.state.observations.some((o) => o.id.includes(':generated-dirt:'))).toBe(true)
})

/** Replay the leaf, stopping the process after its cherry-pick and before
 * `restack.replayed`; returns the phase-failure count at that point. */
const interruptReplay = async (leaf: Awaited<ReturnType<typeof dirtyLeaf>>) => {
  const append = leaf.deps.store.append.bind(leaf.deps.store)
  let interrupt = true
  leaf.deps.store.append = (async (slug: string, write: EventWrite) => {
    if (interrupt && write.type === 'restack.replayed') {
      interrupt = false
      throw new Error('process stopped')
    }
    return append(slug, write)
  }) as typeof leaf.deps.store.append
  await new BuildRunner(leaf.deps).step()
  expect(await leaf.git(['show', '-s', '--format=%P', 'HEAD'])).not.toBe(leaf.oldHead)
  return (await leaf.events()).filter((e) => e.type === 'phase.failed').length
}

for (const dirt of ['generated', 'undeclared'] as const)
  test(`${dirt} dirt after a cherry-pick recovered before its replay fact is classified`, async () => {
    const leaf = await dirtyLeaf()
    const failed = await interruptReplay(leaf)
    await leaf.dirty(dirt === 'generated' ? { 'gen.txt': 'stale\n' } : { 'src/a.ts': 'dirty\n' })
    await new BuildRunner(leaf.deps).step()
    expect((await leaf.events()).filter((e) => e.type === 'phase.failed')).toHaveLength(failed)
    if (dirt === 'generated') {
      expect((await leaf.facts()).log.restack.completed).toBeDefined()
      expect(await leaf.dirtyRaises()).toEqual([])
      return
    }
    const [raise] = await leaf.dirtyRaises()
    expect(raise!.payload.question).toContain('outside [[generated]]: src/a.ts.')
    await leaf.answer()
    await leaf.runToRecovered()
    await recoveredOnBranch(leaf)
  })

test('dirt the target also changed is set aside when the superseded replay returns to the branch', async () => {
  const leaf = await dirtyLeaf({ upstream: { 'src/a.ts': 'upstream\n' } })
  const failed = await interruptReplay(leaf)
  await leaf.dirty({ 'src/a.ts': 'dirty\n' })
  await new BuildRunner(leaf.deps).step()
  const [raise] = await leaf.dirtyRaises()
  await leaf.answer()
  // Git refuses to carry src/a.ts onto the branch, so the supersede sets it aside.
  for (let step = 0; step < 6 && !leaf.sessions.includes('implement@2'); step++)
    await new BuildRunner(leaf.deps).step()
  const events = await leaf.events()
  expect(events.some((e) => e.type === 'reconcile.superseded')).toBe(true)
  expect(events.filter((e) => e.type === 'phase.failed')).toHaveLength(failed)
  expect(events.some((e) => e.type === 'build.aborted')).toBe(false)
  const artifact = `dirty-worktree-${raise!.payload.id}`
  expect(
    new TextDecoder().decode((await leaf.store.getArtifact(BUILD, artifact))!.content),
  ).toContain('+dirty')
  expect(leaf.guidance[0]).toContain(artifact)
  expect((await leaf.facts()).log.code.rounds.get(2)?.completedSeq).toBeDefined()
  expect(await leaf.git(['show', `${BRANCH}:src/a.ts`])).toBe('dirty')
  expect(await leaf.git(['status', '--porcelain', '--untracked-files=no'])).toBe('')
})

test('setup dirtying an undeclared file on relaunch blocks before code-review and recovers', async () => {
  const setup = 'printf dirty > src/a.ts; printf generated > gen.txt'
  const leaf = await dirtyLeaf({ setup, through: 'implemented' })
  await new BuildRunner(leaf.deps).attach()
  const [raise] = await leaf.dirtyRaises()
  expect(raise!.payload.question).toContain(
    `[commands].setup ${JSON.stringify(setup)} modified tracked files outside [[generated]]: src/a.ts.`,
  )
  expect((await leaf.events()).some((e) => e.type === 'code-review.started')).toBe(false)
  expect(await new BuildRunner(leaf.deps).step()).toEqual({ kind: 'wait', reason: 'blocked' })
  await leaf.answer()
  // A crash after implement.started and before its session: the relaunch,
  // whose setup re-dirties the file, reruns the same round with its guidance.
  const decision = await (async () => {
    const facts = await leaf.facts()
    const { decideNextFromFacts } = await import('../kernel/engine')
    return decideNextFromFacts(facts.state, facts.log, leaf.deps.config)
  })()
  if (decision.kind !== 'run-phase') throw new Error(decision.kind)
  await leaf.store.append(BUILD, {
    actor: KERNEL,
    type: 'implement.started',
    payload: { round: decision.round, feedback: decision.feedback },
  } satisfies EventWrite<'implement.started'>)
  await leaf.git(['checkout', '-q', 'HEAD', '--', 'src/a.ts', 'gen.txt'])
  const relaunched = new BuildRunner(leaf.deps)
  await relaunched.attach()
  expect(await leaf.dirtyRaises()).toHaveLength(1)
  await relaunched.step()
  expect(leaf.sessions).toEqual([`implement@${decision.round}`])
  expect(leaf.guidance[0]).toContain('src/a.ts')
  await leaf.runToRecovered()
  await recoveredOnBranch(leaf)
})

test('setup writing only declared generated files raises nothing', async () => {
  const leaf = await dirtyLeaf({ setup: 'printf generated > gen.txt', through: 'implemented' })
  await new BuildRunner(leaf.deps).attach()
  expect(await leaf.dirtyRaises()).toEqual([])
})

const intent = (await leaf.events()).findLast((e) => e.type === 'restack.publish-intended')
if (intent?.type !== 'restack.publish-intended') throw new Error('missing intent')
expect((await leaf.completion())?.cleanRestackPolicy).toEqual(intent.payload.cleanRestackPolicy)
import { temporaryDirectories as ownTempDirectories } from '../testing/temp-directories'
import { afterEach, expect, test } from 'bun:test'
import { writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { seedStore, BUILD, BRANCH } from '../cli/testkit'
import { parseConfig } from '../config/load'
import { KERNEL } from '../events/envelope'
import type { EventWrite } from '../events/catalog'
import { sequentialIds } from '../ids'
import { LocalGitForge } from '../ports/forge/local-git'
import { bunExec } from '../ports/forge/github'
import { ScriptedAgentRunner } from '../ports/runner/fake'
import { leafRestackLog } from '../kernel/generators/leaf-restack-log'
import { decideNextFromFacts } from '../kernel/engine'
import { readBuildFacts } from '../store/reduced-reads'
import { BuildRunner } from './build-runner'

const mkdtemp = ownTempDirectories(afterEach)

/** `lint` fails once main declares the `rule` the leaf's feature violates. */
const configToml = (policy: string) => `
[roles.default]
runtime = "scripted"
[tickets]
source = "file"
readyState = "ready"
[commands]
lint = "! { test -f rule && grep -q bad feature; }"
test = "true"
[[generated]]
paths = ["gen.txt"]
command = "cat feature > gen.txt"
[verify]
steps = ["lint", "unit"]
[verify.lint]
kind = "check"
command = "lint"
${policy}
[verify.unit]
kind = "check"
command = "test"
`
const OPTED_IN = 'afterCleanRestack = true'

/**
 * A root-targeting leaf verified on its entry restack, finalized with an open
 * PR, then main moves under it. `feature` is the leaf's change.
 */
async function awaitingLanding(policy: string, feature: string) {
  const cwd = await mkdtemp(join(tmpdir(), 'ab-clean-restack-'))
  const git = async (args: string[]) => {
    const result = await bunExec(['git', ...args], { cwd })
    if (result.exitCode !== 0) throw new Error(result.stderr)
    return result.stdout.trim()
  }
  const commit = async (files: Record<string, string>, message: string) => {
    for (const [name, text] of Object.entries(files)) await writeFile(join(cwd, name), text)
    await git(['add', '-A'])
    await git(['commit', '-qm', message])
    return git(['rev-parse', 'HEAD'])
  }
  const toml = configToml(policy)
  await git(['init', '-q', '-b', 'main'])
  await git(['config', 'user.name', 'Test'])
  await git(['config', 'user.email', 'test@example.invalid'])
  await git(['config', 'commit.gpgsign', 'false'])
  await git(['config', 'rerere.enabled', 'false'])
  const base = await commit(
    { 'autobuild.toml': toml, '.gitignore': '.ab/\n', 'gen.txt': 'base\n' },
    'base',
  )
  await git(['checkout', '-qb', BRANCH])
  const oldHead = await commit({ feature, 'gen.txt': feature }, 'leaf')
  await git(['checkout', '-q', 'main'])
  const entry = await commit({ upstream: 'one\n' }, 'upstream')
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
  for (const event of leafRestackLog().slice(2, 6)) {
    const payload =
      event.type === 'implement.completed'
        ? { ...event.payload, commits: { base, head: oldHead } }
        : event.payload
    await store.append(BUILD, { actor: event.actor, type: event.type, payload })
  }
  await store.append(BUILD, {
    actor: KERNEL,
    type: 'target.moved',
    payload: { branch: 'main', sha: entry },
  })
  const forge = new LocalGitForge({ exec: bunExec, repoRoot: cwd })
  const deps = {
    store: store.scopeBuild(BUILD),
    config: parseConfig(toml),
    runtimes: {
      scripted: {
        runner: new ScriptedAgentRunner({
          script: async () => {
            throw new Error('no agent session expected')
          },
        }),
        servesModels: [],
      },
    },
    workspacePath: cwd,
    branch: BRANCH,
    slug: BUILD,
    exec: bunExec,
    forge,
    ids: sequentialIds(),
    clock: () => new Date(),
    instance: 'test',
    host: 'test',
    opts: { maxPhaseAttempts: 2 },
  }
  await store.claimLease(BUILD, 'test', 3_600_000)
  const runner = new BuildRunner(deps)
  const facts = async () => (await readBuildFacts(store, BUILD)).value
  const next = async () => {
    const value = await facts()
    return decideNextFromFacts(value.state, value.log, deps.config)
  }
  const events = async () => store.getEvents(BUILD)
  const verifyFacts = async () =>
    (await events()).filter((e) => e.type === 'verify.completed').map((e) => e.payload)

  // Entry restack, then both steps pass on the first verified head.
  expect(await runner.step()).toMatchObject({ kind: 'restack', trigger: 'verify-entry' })
  expect(await runner.step()).toMatchObject({ kind: 'run-check', step: 'lint', attempt: 1 })
  expect(await runner.step()).toMatchObject({ kind: 'run-check', step: 'unit', attempt: 1 })
  if ((await facts()).state.pendingCommands.length)
    await store.append(BUILD, { actor: KERNEL, type: 'build.resumed', payload: {} })
  const pr = await forge.openPr({
    workspacePath: cwd,
    head: BRANCH,
    base: 'main',
    title: 'Verified contribution',
    body: 'Clean-restack fixture',
  })
  await store.append(BUILD, { actor: KERNEL, type: 'finalize.completed', payload: { pr } })
  expect(await next()).toEqual({ kind: 'wait', reason: 'awaiting-pr' })

  /** Commit `files` on main and observe the move. */
  const moveMain = async (files: Record<string, string>) => {
    await git(['checkout', '-q', 'main'])
    const sha = await commit(files, 'main moved')
    await git(['checkout', '-q', BRANCH])
    await store.append(BUILD, {
      actor: KERNEL,
      type: 'target.moved',
      payload: { branch: 'main', sha },
    })
    return sha
  }
  const completion = async () => {
    const value = (await events()).findLast((e) => e.type === 'restack.completed')
    return value?.type === 'restack.completed' ? value.payload : undefined
  }
  return { git, store, deps, runner, next, events, verifyFacts, moveMain, completion }
}

test('omitted policy: a clean landing restack retains verification and records no policy', async () => {
  const leaf = await awaitingLanding('', 'bad\n')
  const before = await leaf.verifyFacts()
  await leaf.moveMain({ rule: 'no bad\n' })
  expect(await leaf.runner.step()).toMatchObject({ kind: 'restack', trigger: 'awaiting-landing' })
  expect((await leaf.completion())?.cleanRestackPolicy).toBeUndefined()
  expect(await leaf.next()).toEqual({ kind: 'wait', reason: 'awaiting-pr' })
  expect(await leaf.verifyFacts()).toEqual(before)
})

test('an opted-in check re-runs on the restacked head before landing; others record policy skips', async () => {
  const leaf = await awaitingLanding(OPTED_IN, 'good\n')
  const target = await leaf.moveMain({ rule: 'no bad\n' })
  expect(await leaf.runner.step()).toMatchObject({ kind: 'restack', trigger: 'awaiting-landing' })
  const completed = await leaf.completion()
  expect(completed?.cleanRestackPolicy).toEqual({
    steps: [
      { step: 'lint', enabled: true, source: 'verify.lint.afterCleanRestack' },
      { step: 'unit', enabled: false, source: 'verify.afterCleanRestack' },
    ],
  })
  expect(await leaf.runner.step()).toMatchObject({ kind: 'run-check', step: 'lint', attempt: 2 })
  expect(await leaf.runner.step()).toMatchObject({
    kind: 'skip-verify',
    step: 'unit',
    skipCause: 'clean-restack-policy',
  })
  const cycle = (await leaf.verifyFacts()).slice(-2)
  expect(cycle).toEqual([
    expect.objectContaining({
      step: 'lint',
      outcome: 'pass',
      baseSha: target,
      headSha: completed!.headSha,
    }),
    expect.objectContaining({
      step: 'unit',
      outcome: 'skipped',
      skipCause: 'clean-restack-policy',
      reason: 'skipped by clean-restack policy: verify.afterCleanRestack = false',
      baseSha: target,
      headSha: completed!.headSha,
    }),
  ])
  expect(await leaf.next()).toEqual({ kind: 'wait', reason: 'awaiting-pr' })
  // No second replay: the re-verification is not a verify-entry restack.
  expect((await leaf.events()).filter((e) => e.type === 'restack.completed')).toHaveLength(2)
})

test('an opted-in check failing on the restacked head routes to repair, never landing', async () => {
  const leaf = await awaitingLanding(OPTED_IN, 'bad\n')
  await leaf.moveMain({ rule: 'no bad\n' })
  expect(await leaf.runner.step()).toMatchObject({ kind: 'restack', trigger: 'awaiting-landing' })
  expect(await leaf.runner.step()).toMatchObject({ kind: 'run-check', step: 'lint', attempt: 2 })
  expect((await leaf.verifyFacts()).at(-1)).toMatchObject({ step: 'lint', outcome: 'fail' })
  expect(await leaf.next()).toMatchObject({ kind: 'run-phase', phase: 'implement', round: 2 })
})

test('a generated-file regeneration restack also re-runs the opted-in check', async () => {
  const leaf = await awaitingLanding(OPTED_IN, 'good\n')
  await leaf.moveMain({ 'gen.txt': 'upstream\n', rule: 'no bad\n' })
  expect(await leaf.runner.step()).toMatchObject({ kind: 'restack', trigger: 'awaiting-landing' })
  const events = await leaf.events()
  expect(events.findLast((e) => e.type === 'restack.regenerated')?.payload).toMatchObject({
    outcome: 'resolved',
  })
  expect(events.some((e) => e.type === 'reconcile.started')).toBe(false)
  expect((await leaf.completion())?.cleanRestackPolicy).toBeDefined()
  expect(await leaf.runner.step()).toMatchObject({ kind: 'run-check', step: 'lint', attempt: 2 })
})

test('a recovered landing restack completes with its intent frozen policy', async () => {
  const leaf = await awaitingLanding(OPTED_IN, 'good\n')
  await leaf.moveMain({ rule: 'no bad\n' })
  const append = leaf.deps.store.append.bind(leaf.deps.store)
  let interrupt = true
  leaf.deps.store.append = (async (slug: string, write: EventWrite) => {
    if (interrupt && write.type === 'restack.completed') {
      interrupt = false
      throw new Error('process stopped')
    }
    return append(slug, write)
  }) as typeof leaf.deps.store.append
  await leaf.runner.step()
  expect(await leaf.completion()).toMatchObject({ trigger: 'verify-entry' })
  // The replacement runner's configuration no longer opts in.
  const restarted = new BuildRunner({ ...leaf.deps, config: parseConfig(configToml('')) })
  expect(await restarted.step()).toMatchObject({ kind: 'restack', trigger: 'awaiting-landing' })
  const intent = (await leaf.events()).findLast((e) => e.type === 'restack.publish-intended')
  expect((await leaf.completion())?.cleanRestackPolicy).toEqual(
    intent?.type === 'restack.publish-intended' ? intent.payload.cleanRestackPolicy : 'missing',
  )
  expect((await leaf.completion())?.cleanRestackPolicy).toBeDefined()
})

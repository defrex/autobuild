import { afterEach, beforeEach, describe, expect, spyOn, test } from 'bun:test'
import { mkdir, mkdtemp, readFile, readdir, rm, symlink, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { manualClock } from '../../testing/fixed'
import { describeTicketSourceContract } from './contract'
import { FileTicketSource } from './file'

let dir: string

beforeEach(async () => {
  dir = await mkdtemp(join(tmpdir(), 'ab-file-tickets-'))
})

afterEach(async () => {
  await rm(dir, { recursive: true, force: true })
})

function source(opts: Partial<ConstructorParameters<typeof FileTicketSource>[0]> = {}) {
  return new FileTicketSource({
    dir,
    clock: manualClock('2026-07-15T12:00:00.000Z'),
    ...opts,
  })
}

describeTicketSourceContract('FileTicketSource', async () => {
  const contractDir = await mkdtemp(join(tmpdir(), 'ab-file-ticket-contract-'))
  return {
    source: new FileTicketSource({ dir: contractDir }),
    states: { ready: 'ready', claimed: 'doing', completed: 'done' },
    editableLabel: 'contract-editable',
    cleanup: () => rm(contractDir, { recursive: true, force: true }),
  }
})

const SPEC_BODY = [
  '# Rate-limit auth endpoints',
  '',
  '## What',
  'Add a token bucket to /auth/*.',
  '',
  '## Acceptance criteria',
  '- 429 after N attempts',
  '',
].join('\n')

/** Seed `<state>/<id>.md` — the state is the directory, so it's a param of the path. */
async function seedTicket(
  id: string,
  over: {
    state?: string
    labels?: string[]
    body?: string
    blockedBy?: string[]
  } = {},
): Promise<string> {
  const state = (over.state ?? 'ready').toLowerCase()
  const lines = ['+++', `id = ${JSON.stringify(id)}`, `title = "Ticket ${id}"`]
  if (over.labels !== undefined) {
    lines.push(`labels = [ ${over.labels.map((l) => JSON.stringify(l)).join(', ')} ]`)
  }
  if (over.blockedBy !== undefined) {
    lines.push(`blockedBy = [ ${over.blockedBy.map((b) => JSON.stringify(b)).join(', ')} ]`)
  }
  lines.push('+++')
  const content = `${lines.join('\n')}\n${over.body ?? SPEC_BODY}`
  await mkdir(join(dir, state), { recursive: true })
  await writeFile(join(dir, state, `${id}.md`), content)
  return content
}

const path = (state: string, id: string) => join(dir, state, `${id}.md`)

describe('FileTicketSource', () => {
  test('full CRUD round-trip: create → get → listReady → claim → transition → comment', async () => {
    const tickets = source({ createState: 'Ready' })

    const created = await tickets.create({
      title: 'Rate-limit auth',
      body: SPEC_BODY,
      labels: ['autobuild'],
    })
    expect(created.ref).toEqual({
      source: 'file',
      id: 'file-1',
      title: 'Rate-limit auth',
    })
    expect(created.state).toBe('ready')

    const got = await tickets.get('file-1')
    expect(got).toEqual(created)

    expect(
      (await tickets.listReady({ labels: ['autobuild'], state: 'Ready' })).tickets.map(
        (t) => t.ref.id,
      ),
    ).toEqual(['file-1'])

    expect(await tickets.claim('file-1')).toBe(true)
    expect((await tickets.get('file-1'))?.state).toBe('doing')

    await tickets.transition('file-1', 'Done')
    expect((await tickets.get('file-1'))?.state).toBe('done')

    await tickets.comment('file-1', 'Build started.')
    const after = await tickets.get('file-1')
    expect(after?.body).not.toContain('Build started.')
    expect(after?.comments).toEqual([
      { body: 'Build started.', createdAt: '2026-07-15T12:00:00.000Z' },
    ])
  })

  // ── The state is the directory ─────────────────────────────────────────────

  test('create adopts an idempotency key across adapter restarts and state moves', async () => {
    const first = await source().create(
      { title: 'Harvested', body: SPEC_BODY },
      { state: 'Triage', idempotencyKey: 'harvest-cluster-1' },
    )
    expect(first.ref.id).toBe('file-1')
    expect(first.creationKey).toBe('harvest-cluster-1')
    await source().transition(first.ref.id, 'Done')

    const adopted = await source().create(
      { title: 'Changed retry prose', body: 'different' },
      { state: 'Triage', idempotencyKey: 'harvest-cluster-1' },
    )
    expect(adopted.ref.id).toBe('file-1')
    expect(adopted.creationKey).toBe('harvest-cluster-1')
    expect((await source().get('file-1'))?.creationKey).toBe('harvest-cluster-1')
    expect(adopted.state).toBe('done')
    expect(await readdir(join(dir, 'triage'))).toEqual([])
    expect(await readFile(path('done', 'file-1'), 'utf8')).toContain(
      'idempotencyKey = "harvest-cluster-1"',
    )
  })

  test('create state override wins over the adapter default', async () => {
    const created = await source({ createState: 'Ready' }).create(
      { title: 'Harvested', body: SPEC_BODY },
      { state: 'Triage' },
    )
    expect(created.state).toBe('triage')
    expect(await readdir(join(dir, 'triage'))).toContain('file-1.md')
  })

  test('create lands the ticket in triage/ (§12) and round-trips labels and body', async () => {
    const tickets = source()
    const created = await tickets.create({
      title: 'Proposal',
      body: 'evidence…',
      labels: ['ingest:sentry'],
    })

    expect(created.state).toBe('triage')
    expect(await readdir(join(dir, 'triage'))).toEqual([`${created.ref.id}.md`])
    expect(await readdir(join(dir, 'ready'))).toEqual([])

    const got = await tickets.get(created.ref.id)
    expect(got?.labels).toEqual(['ingest:sentry'])
    expect(got?.body).toBe('evidence…')
  })

  test('a ticket moved into ready/ by hand is what listReady returns', async () => {
    await seedTicket('file-1', { state: 'ready' })
    await seedTicket('file-2', { state: 'triage' })

    // No label on either: `mv` into ready/ is sufficient — the headline claim.
    expect((await source().listReady({ state: 'Ready' })).tickets.map((t) => t.ref.id)).toEqual([
      'file-1',
    ])
  })

  test('transition moves the file and leaves the bytes identical', async () => {
    const seeded = await seedTicket('file-1', {
      state: 'ready',
      body: SPEC_BODY,
    })
    const tickets = source()

    await tickets.transition('file-1', 'Done')

    expect(seeded).not.toContain('blockedBy')
    expect(await readFile(path('done', 'file-1'), 'utf8')).toBe(seeded)
    expect(await readdir(join(dir, 'ready'))).toEqual([])
    expect((await tickets.get('file-1'))?.state).toBe('done')
  })

  // Idempotency, not the early-return at file.ts:208. This test CANNOT
  // distinguish that guard from its absence: rename(2) on two paths resolving
  // to the same file is defined to "return successfully and perform no other
  // action", so ino/mtime/ctime are all untouched either way and there is
  // nothing to observe. Do not try to give it teeth via stat() — only a spy on
  // rename could tell the two apart, and that tests the implementation.
  //
  // What it does pin is a contract the dispatcher depends on for crash
  // resumption (§3.3): dispatcher.ts:378 transitions a merged ticket to Done
  // BEFORE appending build.completed. A crash between the two leaves the build
  // un-completed, so the next janitor tick re-enters that branch and transitions
  // an already-Done ticket again. If that threw, the janitor would wedge on the
  // build forever. Same shape for the bounce/abort paths to Triage.
  test('transition to the current state succeeds and leaves the ticket untouched', async () => {
    const seeded = await seedTicket('file-1', {
      state: 'ready',
      body: SPEC_BODY,
    })
    const tickets = source()

    await tickets.transition('file-1', 'Ready')
    await tickets.transition('file-1', 'Ready') // retried after a crash

    expect((await tickets.get('file-1'))?.state).toBe('ready')
    expect(await readFile(path('ready', 'file-1'), 'utf8')).toBe(seeded)
    expect(await readdir(join(dir, 'ready'))).toEqual(['file-1.md'])
  })

  test('transition on an unknown ticket throws', async () => {
    await expect(source().transition('nope', 'Done')).rejects.toThrow('unknown ticket')
  })

  test('state names are case-insensitive in, canonical out', async () => {
    await seedTicket('file-1', { state: 'triage' })
    const tickets = source()

    // `[tickets] readyState = "ready"` must mean the ready/ directory.
    await tickets.transition('file-1', 'ready')
    expect((await tickets.get('file-1'))?.state).toBe('ready')
    expect((await tickets.listReady({ state: 'READY' })).tickets.map((t) => t.ref.id)).toEqual([
      'file-1',
    ])
  })

  test('an unknown state name is an error listing the directories that exist', async () => {
    await seedTicket('file-1')
    await expect(source().transition('file-1', 'Shipped')).rejects.toThrow(
      /unknown state "Shipped".*triage, ready, doing, done/s,
    )
    await expect(source().listReady({ state: 'Backlog' })).rejects.toThrow(
      'unknown state "Backlog"',
    )
  })

  // ── Custom states: every directory under the root is a state ───────────────

  describe('custom state directories', () => {
    test('a ticket in icebox/ is found, shown, and reported as icebox', async () => {
      await seedTicket('file-7', { state: 'icebox' })
      const found = await source().get('file-7')
      expect(found?.state).toBe('icebox')
    })

    test('listReady --state matches case-insensitively and never leaks custom states', async () => {
      await seedTicket('file-7', { state: 'icebox' })
      await seedTicket('file-8', { state: 'ready' })
      const tickets = source()
      expect((await tickets.listReady({ state: 'icebox' })).tickets.map((t) => t.ref.id)).toEqual([
        'file-7',
      ])
      expect((await tickets.listReady({ state: 'ICEBOX' })).tickets.map((t) => t.ref.id)).toEqual([
        'file-7',
      ])
      expect((await tickets.listReady({ state: 'Ready' })).tickets.map((t) => t.ref.id)).toEqual([
        'file-8',
      ])
    })

    test('transition into and out of icebox/ renames without rewriting', async () => {
      const content = await seedTicket('file-7', { state: 'ready' })
      await mkdir(join(dir, 'icebox'))
      const tickets = source()

      await tickets.transition('file-7', 'icebox')
      expect(await readFile(path('icebox', 'file-7'), 'utf8')).toBe(content)
      expect(await readdir(join(dir, 'ready'))).toEqual([])

      await tickets.transition('file-7', 'ready')
      expect(await readFile(path('ready', 'file-7'), 'utf8')).toBe(content)
      expect(await readdir(join(dir, 'icebox'))).toEqual([])
    })

    test('a missing state fails naming it and the existing ones, changing no file', async () => {
      const content = await seedTicket('file-7', { state: 'ready' })
      for (const state of ['icebox', 'triage', 'doing', 'done']) {
        await mkdir(join(dir, state))
      }
      const before = (await readdir(dir)).sort()
      const tickets = source()
      const message = /unknown state "parked".*triage, ready, doing, done, icebox/s

      await expect(tickets.transition('file-7', 'parked')).rejects.toThrow(message)
      await expect(tickets.create({ title: 'T', body: 'b' }, { state: 'parked' })).rejects.toThrow(
        message,
      )
      await expect(tickets.listReady({ state: 'parked' })).rejects.toThrow(message)
      expect((await readdir(dir)).sort()).toEqual(before)
      expect(await readFile(path('ready', 'file-7'), 'utf8')).toBe(content)
      expect(await readdir(join(dir, 'triage'))).toEqual([])
    })

    test('createState and doneState may name an existing custom directory', async () => {
      await mkdir(join(dir, 'icebox'))
      const tickets = source({ createState: 'icebox', doneState: 'ICEBOX' })
      const created = await tickets.create({ title: 'T', body: 'b' })
      expect(created.state).toBe('icebox')
      expect(await readdir(join(dir, 'icebox'))).toEqual([`${created.ref.id}.md`])
      expect(() => source({ createState: 'parked' })).toThrow(/unknown state "parked"/)
    })

    test('a symlinked state directory is a state for configuration and per-call resolution', async () => {
      const target = await mkdtemp(join(tmpdir(), 'ab-file-icebox-target-'))
      try {
        await mkdir(dir, { recursive: true })
        await symlink(target, join(dir, 'icebox'))
        const tickets = source({ createState: 'icebox', doneState: 'icebox' })
        expect((await tickets.create({ title: 'T', body: 'b' })).state).toBe('icebox')
        expect((await tickets.listReady({ state: 'icebox' })).tickets).toHaveLength(1)
      } finally {
        await rm(target, { recursive: true, force: true })
      }
    })

    test('create with an explicit custom state writes into that directory', async () => {
      await mkdir(join(dir, 'icebox'))
      const created = await source().create({ title: 'T', body: 'b' }, { state: 'icebox' })
      expect(created.state).toBe('icebox')
      expect(await readdir(join(dir, 'icebox'))).toEqual([`${created.ref.id}.md`])
    })

    test('a custom readyState directory is claimable; doing and done are not', async () => {
      await seedTicket('file-1', { state: 'queued' })
      await seedTicket('file-2', { state: 'doing' })
      await seedTicket('file-3', { state: 'done' })
      const tickets = source()
      expect(await tickets.claim('file-1')).toBe(true)
      expect(await readdir(join(dir, 'queued'))).toEqual([])
      expect(await readdir(join(dir, 'doing'))).toContain('file-1.md')
      expect(await tickets.claim('file-2')).toBe(false)
      expect(await tickets.claim('file-3')).toBe(false)
    })

    test('a blocker in a custom state exists but is unresolved until it is done', async () => {
      await seedTicket('file-1', { state: 'icebox' })
      const tickets = source()
      expect(await tickets.dependencyStates(['file-1'])).toEqual([
        { id: 'file-1', exists: true, resolved: false, state: 'icebox', blockedBy: [] },
      ])
      await tickets.transition('file-1', 'done')
      expect(await tickets.dependencyStates(['file-1'])).toEqual([
        { id: 'file-1', exists: true, resolved: true, state: 'done', blockedBy: [] },
      ])
    })

    test('the same id in icebox/ and ready/ is a fatal duplicate naming both paths', async () => {
      await seedTicket('file-1', { state: 'icebox' })
      await seedTicket('file-1', { state: 'ready' })
      const tickets = source()
      for (const run of [() => tickets.get('file-1'), () => tickets.listReady({})]) {
        await expect(run()).rejects.toThrow(/icebox.*file-1\.md.*ready.*file-1\.md|ready.*icebox/s)
      }
    })

    test('dot directories and root files are not states', async () => {
      await seedTicket('file-1', { state: '.hidden' })
      await writeFile(join(dir, 'notes.txt'), 'hi')
      const tickets = source()
      expect((await tickets.listReady({})).tickets).toEqual([])
      expect(await tickets.get('file-1')).toBeNull()
      await expect(tickets.listReady({ state: 'notes.txt' })).rejects.toThrow(/unknown state/)
      await expect(tickets.listReady({ state: '.hidden' })).rejects.toThrow(/unknown state/)
    })

    test('first write creates only the lifecycle directories, never a custom one', async () => {
      await source().create({ title: 'A', body: 'a' })
      expect((await readdir(dir)).sort()).toEqual(['doing', 'done', 'ready', 'triage'])
    })
  })

  // ── Claim ──────────────────────────────────────────────────────────────────

  test('claim moves ready/ → doing/ once; a second claim is false and listReady is empty', async () => {
    await seedTicket('file-1', { state: 'ready' })
    const tickets = source()

    expect(await tickets.claim('file-1')).toBe(true)
    // The relocation IS the claim record — the ticket visibly leaves ready/.
    expect(await readdir(join(dir, 'ready'))).toEqual([])
    expect(await readdir(join(dir, 'doing'))).toEqual(['file-1.md'])

    expect(await tickets.claim('file-1')).toBe(false)
    expect(await tickets.listReady({ state: 'Ready' })).toEqual({
      tickets: [],
      diagnostics: [],
    })
  })

  test('claim succeeds on a ticket in triage/ — readyState = "Triage" must not stall', async () => {
    // Regression guard, not an arbitrary edge case: claim refuses tickets
    // ALREADY in Doing/Done rather than requiring Ready. Tighten it back to
    // "must be Ready" and a legal `[tickets] readyState = "Triage"` silently
    // stalls forever — listReady yields triage/ tickets and every claim refuses.
    await seedTicket('file-1', { state: 'triage' })
    const tickets = source()

    expect(await tickets.claim('file-1')).toBe(true)
    expect(await readdir(join(dir, 'doing'))).toEqual(['file-1.md'])
  })

  test('claim is false for a ticket already in doing/ or done/, and for unknown ids', async () => {
    await seedTicket('file-1', { state: 'doing' })
    await seedTicket('file-2', { state: 'done' })
    const tickets = source()

    expect(await tickets.claim('file-1')).toBe(false)
    expect(await tickets.claim('file-2')).toBe(false)
    expect(await tickets.claim('nope')).toBe(false)
  })

  test('claim preserves the body', async () => {
    await seedTicket('file-1', { state: 'ready', body: SPEC_BODY })
    const tickets = source()

    await tickets.claim('file-1')
    expect((await tickets.get('file-1'))?.body).toBe(SPEC_BODY)
  })

  // ── Duplicates: the failure that would be silent double-dispatch ───────────

  test('the same id in two state dirs is an error naming both paths, even when one copy is malformed', async () => {
    await seedTicket('file-1', { state: 'ready' })
    await mkdir(join(dir, 'triage'), { recursive: true })
    await writeFile(path('triage', 'file-1'), '# malformed duplicate\n')
    const tickets = source()

    for (const op of [
      () => tickets.get('file-1'),
      () => tickets.listReady({ state: 'Ready' }),
      () => tickets.claim('file-1'),
    ]) {
      const rejects = expect(op()).rejects
      await rejects.toThrow(path('ready', 'file-1'))
      await rejects.toThrow(path('triage', 'file-1'))
      await rejects.toThrow('use mv, not cp')
    }
  })

  test('a .md at the tracker root is an error naming the path and the state dirs', async () => {
    await seedTicket('file-1', { state: 'ready' })
    await mkdir(join(dir, 'icebox'))
    await writeFile(join(dir, 'loose.md'), '+++\nid = "loose"\ntitle = "x"\n+++\nbody\n')

    await expect(source().listReady({})).rejects.toThrow(
      /loose\.md.*outside a state directory.*triage\/, ready\/, doing\/, done\/, icebox\//s,
    )
  })

  // ── Layout and the self-excluding .gitignore ───────────────────────────────

  test('selfIgnore writes <dir>/.gitignore = * and is idempotent', async () => {
    const tickets = source({ selfIgnore: true })

    await tickets.create({ title: 'A', body: 'a' })
    expect(await readFile(join(dir, '.gitignore'), 'utf8')).toBe('*\n')

    await tickets.create({ title: 'B', body: 'b' })
    expect(await readFile(join(dir, '.gitignore'), 'utf8')).toBe('*\n')
  })

  test('without selfIgnore no .gitignore is written — an explicit dir is the user’s', async () => {
    await source().create({ title: 'A', body: 'a' })
    expect(await readdir(dir)).not.toContain('.gitignore')
  })

  test('the four state dirs are created on first write', async () => {
    await source().create({ title: 'A', body: 'a' })
    expect((await readdir(dir)).sort()).toEqual(['doing', 'done', 'ready', 'triage'])
  })

  test('listReady on a tracker that does not exist yet returns []', async () => {
    const tickets = new FileTicketSource({ dir: join(dir, 'missing') })
    expect(await tickets.listReady({})).toEqual({
      tickets: [],
      diagnostics: [],
    })
  })

  // ── listReady filtering ────────────────────────────────────────────────────

  test('search does one tracker scan and no per-result reads', async () => {
    await seedTicket('file-1', { state: 'ready', body: 'needle one' })
    await seedTicket('file-2', { state: 'done', body: 'NEEDLE two' })
    await seedTicket('file-3', { state: 'triage', body: 'needle three' })
    await seedTicket('file-4', { state: 'ready', body: 'haystack' })
    await seedTicket('file-5', { state: 'icebox', body: 'haystack' })
    const tickets = source()
    // Private TS methods are ordinary prototype methods, so they can be spied.
    const internals = tickets as unknown as {
      scan(): Promise<unknown>
      loadAt(found: unknown): Promise<unknown>
      locate(id: string): Promise<unknown>
    }
    const spies = {
      scan: spyOn(internals, 'scan'),
      loadAt: spyOn(internals, 'loadAt'),
      locate: spyOn(internals, 'locate'),
      get: spyOn(tickets, 'get'),
      fetch: spyOn(globalThis, 'fetch'),
    }
    try {
      const first = await tickets.search({ text: 'needle', limit: 2 })
      expect(first.tickets).toHaveLength(2)
      expect(first.cursor).toBeDefined()
      expect(spies.scan).toHaveBeenCalledTimes(1)
      expect(spies.loadAt).toHaveBeenCalledTimes(5)
      expect(spies.locate).not.toHaveBeenCalled()
      expect(spies.get).not.toHaveBeenCalled()
      expect(spies.fetch).not.toHaveBeenCalled()

      for (const spy of Object.values(spies)) spy.mockClear()
      const rest = await tickets.search({ text: 'needle', limit: 2, cursor: first.cursor! })
      expect(rest.cursor).toBeUndefined()
      expect([...first.tickets, ...rest.tickets].map((hit) => hit.id).sort()).toEqual([
        'file-1',
        'file-2',
        'file-3',
      ])
      expect(spies.scan).toHaveBeenCalledTimes(1)
    } finally {
      for (const spy of Object.values(spies)) spy.mockRestore()
    }

    expect((await tickets.search({ text: 'needle', state: 'READY', limit: 10 })).tickets).toEqual([
      { id: 'file-1', title: 'Ticket file-1', state: 'ready', labels: [], kind: 'work' },
    ])
    await expect(tickets.search({ text: 'needle', state: 'Backlog', limit: 10 })).rejects.toThrow(
      'unknown state "Backlog"',
    )
  })

  test('listReady requires every requested label and matches state', async () => {
    await seedTicket('file-1', {
      state: 'ready',
      labels: ['autobuild', 'bug'],
    })
    await seedTicket('file-2', { state: 'ready', labels: ['autobuild'] })
    await seedTicket('file-3', {
      state: 'triage',
      labels: ['autobuild', 'bug'],
    })
    const tickets = source()

    const ready = await tickets.listReady({
      labels: ['autobuild', 'bug'],
      state: 'Ready',
    })
    expect(ready.tickets.map((t) => t.ref.id)).toEqual(['file-1'])
    expect(ready.diagnostics).toEqual([])
    expect((await tickets.listReady({})).tickets).toHaveLength(3)
  })

  test('a malformed terminal record is diagnosed without hiding valid ready work', async () => {
    await seedTicket('file-1', { state: 'ready' })
    const malformedPath = path('done', 'notes')
    const malformed = '+++\nid = "notes"\n+++\nold operator notes\n'
    await mkdir(join(dir, 'done'), { recursive: true })
    await writeFile(malformedPath, malformed)

    const listing = await source().listReady({ state: 'Ready' })

    expect(listing.tickets.map((ticket) => ticket.ref.id)).toEqual(['file-1'])
    expect(listing.diagnostics).toHaveLength(1)
    expect(listing.diagnostics[0]).toContain(malformedPath)
    expect(listing.diagnostics[0]).toMatch(/invalid frontmatter.*title/s)
    expect(await readFile(malformedPath, 'utf8')).toBe(malformed)
  })

  test('filesystem failures still reject the whole listing rather than becoming diagnostics', async () => {
    await seedTicket('file-1', { state: 'ready' })
    const directoryMasqueradingAsTicket = path('ready', 'unreadable')
    await mkdir(directoryMasqueradingAsTicket)

    await expect(source().listReady({ state: 'Ready' })).rejects.toThrow()
  })

  test('a malformed ready record is diagnosed, excluded, and cannot be claimed', async () => {
    await seedTicket('file-1', { state: 'ready' })
    const malformedPath = path('ready', 'broken')
    const malformed = '# just markdown\n'
    await writeFile(malformedPath, malformed)
    const tickets = source()

    const listing = await tickets.listReady({ state: 'Ready' })

    expect(listing.tickets.map((ticket) => ticket.ref.id)).toEqual(['file-1'])
    expect(listing.diagnostics).toEqual([
      `${malformedPath}: malformed ticket file — missing opening "+++" fence`,
    ])
    await expect(tickets.claim('broken')).rejects.toThrow(/malformed ticket file — missing opening/)
    await expect(tickets.transition('broken', 'Ready')).rejects.toThrow(
      /malformed ticket file — missing opening/,
    )
    expect(await readFile(malformedPath, 'utf8')).toBe(malformed)
    // readdir order is filesystem-defined; only the set of files is asserted.
    expect((await readdir(join(dir, 'ready'))).sort()).toEqual(['broken.md', 'file-1.md'])
  })

  // ── Comments ───────────────────────────────────────────────────────────────

  test('comments preserve spec bytes, clock order and transition bytes', async () => {
    await seedTicket('file-1', { body: SPEC_BODY })
    const clock = manualClock('2026-07-15T12:00:00.000Z')
    const tickets = source({ clock })

    const before = await readFile(path('ready', 'file-1'), 'utf8')
    await tickets.comment('file-1', 'Spec imported as rev 0.')
    const after = await readFile(path('ready', 'file-1'), 'utf8')

    expect(after.startsWith(before)).toBe(true)
    expect(after.slice(before.length)).toBe(
      '\n## Comment (2026-07-15T12:00:00.000Z)\n\nSpec imported as rev 0.\n',
    )
    expect((await tickets.get('file-1'))?.body).toBe(
      `${SPEC_BODY}\n## Comment (2026-07-15T12:00:00.000Z)\n\nSpec imported as rev 0.\n`,
    )
    clock.advance(60_000)
    await tickets.comment('file-1', 'second')
    // The whole body: the first comment survives the second append, in order.
    expect((await tickets.get('file-1'))?.body).toBe(
      `${SPEC_BODY}\n## Comment (2026-07-15T12:00:00.000Z)\n\nSpec imported as rev 0.\n` +
        '\n## Comment (2026-07-15T12:01:00.000Z)\n\nsecond\n',
    )
    const commented = await readFile(path('ready', 'file-1'), 'utf8')
    await tickets.transition('file-1', 'Done')
    expect(await readFile(path('done', 'file-1'), 'utf8')).toBe(commented)
  })

  test('comment on an unknown ticket throws', async () => {
    await expect(source().comment('nope', 'hi')).rejects.toThrow('unknown ticket')
  })

  // ── Frontmatter ────────────────────────────────────────────────────────────

  test('labels are optional: id + title alone parses', async () => {
    await mkdir(join(dir, 'ready'), { recursive: true })
    await writeFile(path('ready', 'file-1'), '+++\nid = "file-1"\ntitle = "x"\n+++\nbody\n')

    const got = await source().get('file-1')
    expect(got?.labels).toEqual([])
    expect(got?.title).toBe('x')
  })

  test('plain create omits labels and blockedBy from the frontmatter', async () => {
    const created = await source().create({ title: 'A', body: 'a' })
    const written = await readFile(path('triage', created.ref.id), 'utf8')
    expect(written).not.toContain('labels')
    expect(written).not.toContain('blockedBy')
  })

  test('a stray state key in frontmatter is an error naming the file', async () => {
    // Migration is out of scope (pre-release): an old flat-format file fails
    // loudly and names itself rather than being silently misread.
    await mkdir(join(dir, 'ready'), { recursive: true })
    await writeFile(
      path('ready', 'file-1'),
      '+++\nid = "file-1"\ntitle = "x"\nstate = "Ready"\nlabels = [ ]\n+++\nbody\n',
    )
    await expect(source().get('file-1')).rejects.toThrow(path('ready', 'file-1'))
  })

  test('malformed TOML stays loud for targeted reads and becomes a listing diagnostic', async () => {
    await mkdir(join(dir, 'ready'), { recursive: true })
    await writeFile(path('ready', 'broken'), '+++\nid = broken oops\n+++\nbody\n')
    const tickets = source()

    await expect(tickets.get('broken')).rejects.toThrow(path('ready', 'broken'))
    const listing = await tickets.listReady({})
    expect(listing.tickets).toEqual([])
    expect(listing.diagnostics).toHaveLength(1)
    expect(listing.diagnostics[0]).toContain(path('ready', 'broken'))
    expect(listing.diagnostics[0]).toContain('malformed TOML frontmatter')
  })

  test('missing fences and missing required fields also name the file', async () => {
    await mkdir(join(dir, 'ready'), { recursive: true })
    await writeFile(path('ready', 'no-fence'), '# just markdown\n')
    await expect(source().get('no-fence')).rejects.toThrow(path('ready', 'no-fence'))

    await writeFile(path('ready', 'missing-field'), '+++\nid = "missing-field"\n+++\nbody\n')
    await expect(source().get('missing-field')).rejects.toThrow(path('ready', 'missing-field'))
  })

  test('a frontmatter id that disagrees with the filename is a targeted error and listing diagnostic', async () => {
    await mkdir(join(dir, 'ready'), { recursive: true })
    await writeFile(path('ready', 'file-1'), '+++\nid = "file-9"\ntitle = "x"\n+++\nbody\n')
    const tickets = source()
    await expect(tickets.get('file-1')).rejects.toThrow(path('ready', 'file-1'))
    expect(await tickets.listReady({ state: 'Ready' })).toEqual({
      tickets: [],
      diagnostics: [`${path('ready', 'file-1')}: frontmatter id "file-9" does not match filename`],
    })
  })

  // ── Ids ────────────────────────────────────────────────────────────────────

  test('create allocates the next free n across every state dir', async () => {
    await seedTicket('file-1', { state: 'done' })
    await seedTicket('file-3', { state: 'ready' })
    const tickets = source()

    // Gaps are reused, but an id taken in ANY state is taken.
    expect((await tickets.create({ title: 'A', body: 'a' })).ref.id).toBe('file-2')
    expect((await tickets.create({ title: 'B', body: 'b' })).ref.id).toBe('file-4')
  })

  test('ids that escape the ticket directory are rejected', async () => {
    await expect(source().get('../escape')).rejects.toThrow('invalid ticket id')
  })

  // ── Editable fields and blocker writes ─────────────────────────────────────

  test('update rewrites in place while preserving state, blockers, body, and idempotency metadata', async () => {
    const tickets = source()
    const blocker = await tickets.create(
      { title: 'Blocker', body: 'blocker body' },
      { state: 'Doing', idempotencyKey: 'blocker-key' },
    )
    const created = await tickets.create(
      {
        title: 'Original',
        body: SPEC_BODY,
        labels: ['old'],
        blockedBy: [blocker.ref.id],
      },
      { state: 'Ready', idempotencyKey: 'dependent-key' },
    )
    await tickets.comment(created.ref.id, 'preserve this comment')
    const bodyBefore = (await tickets.get(created.ref.id))?.body

    await tickets.update(created.ref.id, {
      title: 'Renamed',
      labels: ['new'],
    })

    expect(await readdir(join(dir, 'ready'))).toEqual([`${created.ref.id}.md`])
    expect(await tickets.get(created.ref.id)).toMatchObject({
      revision: expect.any(String),
      ref: { title: 'Renamed' },
      title: 'Renamed',
      body: bodyBefore,
      state: 'ready',
      labels: ['new'],
      blockedBy: [blocker.ref.id],
    })
    const written = await readFile(path('ready', created.ref.id), 'utf8')
    expect(written).toContain('idempotencyKey = "dependent-key"')
    expect(written).toContain('preserve this comment')
  })

  test('issue links round-trip through TOML and clearing restores the original bytes', async () => {
    const tickets = source()
    const created = await tickets.create(
      { title: 'Unlinked', body: SPEC_BODY, labels: ['a'] },
      { state: 'Ready', idempotencyKey: 'links-key' },
    )
    const original = await readFile(path('ready', created.ref.id), 'utf8')
    expect(original).not.toContain('issueLinks')

    await tickets.update(created.ref.id, { issueLinks: [] })
    expect(await readFile(path('ready', created.ref.id), 'utf8')).toBe(original)

    await tickets.update(created.ref.id, {
      issueLinks: [
        { issue: 824, intent: 'closes' },
        { issue: 820, intent: 'refs' },
      ],
    })
    const linked = await readFile(path('ready', created.ref.id), 'utf8')
    expect(linked).toContain('[[issueLinks]]')
    expect((await source().get(created.ref.id))?.issueLinks).toEqual([
      { issue: 820, intent: 'refs' },
      { issue: 824, intent: 'closes' },
    ])

    await tickets.update(created.ref.id, { issueLinks: [] })
    expect(await readFile(path('ready', created.ref.id), 'utf8')).toBe(original)
  })

  test('every level round-trips through TOML and normal restores the original bytes', async () => {
    const tickets = source()
    const created = await tickets.create(
      { title: 'Normal', body: SPEC_BODY, labels: ['a'] },
      { state: 'Ready', idempotencyKey: 'priority-key' },
    )
    const file = path('ready', created.ref.id)
    const original = await readFile(file, 'utf8')
    expect(original).not.toContain('priority =')

    await tickets.update(created.ref.id, { priority: 'normal' })
    expect(await readFile(file, 'utf8')).toBe(original)

    const revisions = [created.revision]
    for (const level of ['urgent', 'high', 'low'] as const) {
      await tickets.update(created.ref.id, { priority: level })
      expect(await readFile(file, 'utf8')).toContain(`priority = "${level}"`)
      const read = await source().get(created.ref.id)
      expect(read?.priority).toBe(level)
      expect(revisions).not.toContain(read?.revision)
      revisions.push(read!.revision)
    }

    await tickets.update(created.ref.id, { priority: 'normal' })
    expect(await readFile(file, 'utf8')).toBe(original)
    expect((await source().get(created.ref.id))?.revision).toBe(created.revision)
  })

  test('a hand-written normal priority reads as normal', async () => {
    await seedTicket('file-1', { state: 'ready' })
    await writeFile(
      path('ready', 'hand'),
      '+++\nid = "hand"\ntitle = "Hand"\npriority = "normal"\n+++\nbody\n',
    )
    await writeFile(
      path('ready', 'bad'),
      '+++\nid = "bad"\ntitle = "Bad"\npriority = "medium"\n+++\nbody\n',
    )
    const listing = await source().listReady({ state: 'Ready' })
    expect(listing.tickets.map((ticket) => ticket.ref.id).sort()).toEqual(['file-1', 'hand'])
    expect(listing.tickets.some((ticket) => 'priority' in ticket)).toBe(false)
    expect(listing.diagnostics.join('\n')).toContain('priority')
  })

  test('invalid on-disk issue links are a listing diagnostic, not a crash', async () => {
    await seedTicket('file-1', { state: 'ready' })
    await writeFile(
      path('ready', 'dup'),
      '+++\nid = "dup"\ntitle = "Dup"\n\n[[issueLinks]]\nissue = 1\nintent = "closes"\n\n[[issueLinks]]\nissue = 1\nintent = "refs"\n+++\nbody\n',
    )
    await writeFile(
      path('ready', 'str'),
      '+++\nid = "str"\ntitle = "Str"\n\n[[issueLinks]]\nissue = "1"\nintent = "closes"\n+++\nbody\n',
    )
    const listing = await source().listReady({ state: 'Ready' })
    expect(listing.tickets.map((ticket) => ticket.ref.id)).toEqual(['file-1'])
    expect(listing.diagnostics).toHaveLength(2)
    expect(listing.diagnostics.join('\n')).toContain('duplicate issue #1')
  })

  test('a body-only update preserves frontmatter and does not move the ticket', async () => {
    const tickets = source()
    const created = await tickets.create(
      { title: 'Original', body: SPEC_BODY, labels: ['autobuild'] },
      { state: 'Doing', idempotencyKey: 'body-sync-key' },
    )

    await tickets.update(created.ref.id, { body: '# Replacement\n' })

    expect((await tickets.get(created.ref.id))?.body).toBe('# Replacement\n')
    expect((await tickets.get(created.ref.id))?.labels).toEqual(['autobuild'])
    expect(await readdir(join(dir, 'doing'))).toEqual([`${created.ref.id}.md`])
    expect(await readFile(path('doing', created.ref.id), 'utf8')).toContain(
      'idempotencyKey = "body-sync-key"',
    )
  })

  test('blocker retries do not duplicate entries and final removal omits blockedBy', async () => {
    const tickets = source()
    const blocker = await tickets.create(
      { title: 'Blocker', body: 'blocker body' },
      { state: 'Doing' },
    )
    const dependent = await tickets.create(
      { title: 'Dependent', body: SPEC_BODY },
      { state: 'Ready', idempotencyKey: 'dependent-key' },
    )

    await tickets.addBlocker(dependent.ref.id, blocker.ref.id)
    const once = await readFile(path('ready', dependent.ref.id), 'utf8')
    await tickets.addBlocker(dependent.ref.id, blocker.ref.id)
    expect(await readFile(path('ready', dependent.ref.id), 'utf8')).toBe(once)
    expect(once.match(new RegExp(blocker.ref.id, 'g')) ?? []).toHaveLength(1)

    await tickets.removeBlocker(dependent.ref.id, blocker.ref.id)
    const removed = await readFile(path('ready', dependent.ref.id), 'utf8')
    expect(removed).not.toContain('blockedBy')
    expect(removed).toContain('idempotencyKey = "dependent-key"')
    expect(removed).toContain(SPEC_BODY)
  })

  // ── Dependencies (§13) ─────────────────────────────────────────────────────

  test('create records blockedBy in the frontmatter and reports it back', async () => {
    const tickets = source()

    const created = await tickets.create({
      title: 'Dependent',
      body: 'body',
      blockedBy: ['file-9', 'file-10'],
    })

    expect(created.blockedBy).toEqual(['file-9', 'file-10'])
    const written = await readFile(path('triage', created.ref.id), 'utf8')
    expect(written).toContain('blockedBy = [ "file-9", "file-10" ]')
    expect((await source().get(created.ref.id))?.blockedBy).toEqual(['file-9', 'file-10'])
  })

  test('a ticket without blockedBy is valid and reports no dependencies', async () => {
    await seedTicket('file-1')
    const tickets = source()

    const ticket = await tickets.get('file-1')

    expect(ticket?.blockedBy).toBeUndefined()
    expect(await tickets.dependencyStates(['file-1'])).toEqual([
      { id: 'file-1', exists: true, resolved: false, state: 'ready', blockedBy: [] },
    ])
  })

  test('dependencyStates: only the done state resolves; every other state blocks', async () => {
    await seedTicket('file-1', { state: 'Done' })
    await seedTicket('file-2', { state: 'Ready' })
    await seedTicket('file-3', { state: 'Doing' })
    await seedTicket('file-4', { state: 'Triage' })
    const tickets = source()

    const states = await tickets.dependencyStates(['file-1', 'file-2', 'file-3', 'file-4'])

    expect(states.map((s) => s.resolved)).toEqual([true, false, false, false])
  })

  /** The done state is configurable, but only within the closed set of state
   * directories — `doneState` is canonicalized like every other state name,
   * so it can rename which directory means complete, never invent a fifth. */
  test('dependencyStates honors a custom doneState', async () => {
    await seedTicket('file-1', { state: 'Doing' })
    const tickets = source({ doneState: 'Doing' })

    expect((await tickets.dependencyStates(['file-1']))[0]?.resolved).toBe(true)
    // …and the default no longer resolves it.
    expect((await source().dependencyStates(['file-1']))[0]?.resolved).toBe(false)
  })

  test('claim refuses the configured doneState without moving the ticket', async () => {
    await seedTicket('file-1', { state: 'Triage' })
    const tickets = source({ doneState: 'Triage' })

    expect(await tickets.claim('file-1')).toBe(false)
    expect((await tickets.get('file-1'))?.state).toBe('triage')
  })

  test('an unknown doneState is a loud error, not a silently dead gate', async () => {
    expect(() => source({ doneState: 'Shipped' })).toThrow(/unknown state "Shipped"/)
  })

  test('dependencyStates covers every requested id, in request order', async () => {
    await seedTicket('file-2', { state: 'Done', blockedBy: ['file-7'] })
    const tickets = source()

    const states = await tickets.dependencyStates(['file-404', 'file-2'])

    expect(states).toEqual([
      { id: 'file-404', exists: false, resolved: false, blockedBy: [] },
      { id: 'file-2', exists: true, resolved: true, state: 'done', blockedBy: ['file-7'] },
    ])
  })

  /** A bad reference is a missing dependency, not a crashed tick. */
  test('dependencyStates reports an unusable id as missing rather than throwing', async () => {
    const tickets = source()

    expect(await tickets.dependencyStates(['../escape'])).toEqual([
      { id: '../escape', exists: false, resolved: false, blockedBy: [] },
    ])
  })

  /** …but a malformed file IS operator error about a real ticket: it throws,
   * and the dispatcher confines the damage to the ticket that referenced it. */
  test('dependencyStates throws on a malformed blocker file', async () => {
    await mkdir(join(dir, 'ready'), { recursive: true })
    await writeFile(path('ready', 'file-1'), '+++\nnot toml =\n+++\nbody\n')
    const tickets = source()

    await expect(tickets.dependencyStates(['file-1'])).rejects.toThrow(
      /file-1\.md: malformed TOML frontmatter/,
    )
  })
})

describe('state discovery and creation', () => {
  test('listStates puts the lifecycle four first, then custom states alphabetically, with counts', async () => {
    await mkdir(join(dir, 'zeta'), { recursive: true })
    await mkdir(join(dir, 'icebox'), { recursive: true })
    await mkdir(join(dir, '.hidden'), { recursive: true })
    await writeFile(join(dir, 'stray.txt'), 'x')
    await seedTicket('file-1', { state: 'ready' })
    await seedTicket('file-2', { state: 'icebox' })
    await seedTicket('file-3', { state: 'icebox' })
    expect(await source().listStates()).toEqual([
      { name: 'triage', tickets: 0 },
      { name: 'ready', tickets: 1 },
      { name: 'doing', tickets: 0 },
      { name: 'done', tickets: 0 },
      { name: 'icebox', tickets: 2 },
      { name: 'zeta', tickets: 0 },
    ])
  })

  test('addState creates a state that accepts transitions and creates', async () => {
    const tickets = source()
    const result = await tickets.addState('icebox')
    expect(result).toEqual({ state: { name: 'icebox', tickets: 0 }, created: true })
    const ticket = await tickets.create({ title: 'Later', body: 'b' }, { state: 'icebox' })
    expect(ticket.state).toBe('icebox')
    await tickets.transition(ticket.ref.id, 'triage')
    await tickets.transition(ticket.ref.id, 'icebox')
    expect((await tickets.listStates()).find((s) => s.name === 'icebox')?.tickets).toBe(1)
  })

  test('purpose round-trips, is replaced by a new --about, and survives a bare re-create', async () => {
    const tickets = source()
    await tickets.addState('icebox', { about: 'Worth doing, not now' })
    expect((await tickets.listStates()).find((s) => s.name === 'icebox')?.about).toBe(
      'Worth doing, not now',
    )
    const same = await tickets.addState('icebox')
    expect(same).toEqual({
      state: { name: 'icebox', tickets: 0, about: 'Worth doing, not now' },
      created: false,
    })
    const updated = await tickets.addState('icebox', { about: 'Parked' })
    expect(updated.created).toBe(false)
    expect(updated.state.about).toBe('Parked')
    expect(await readFile(join(dir, 'icebox', '.about'), 'utf8')).toBe('Parked\n')
  })

  test('lifecycle states already exist and may carry a purpose', async () => {
    const tickets = source()
    expect((await tickets.addState('ready')).created).toBe(false)
    const withAbout = await tickets.addState('done', { about: 'Merged work' })
    expect(withAbout.created).toBe(false)
    expect(withAbout.state.about).toBe('Merged work')
  })

  test('rejects invalid names and creates nothing', async () => {
    const tickets = source()
    for (const name of [
      '',
      'a'.repeat(41),
      '1icebox',
      '-icebox',
      'Icebox2',
      'ice_box',
      'ice box',
      '../escape',
      'a/b',
    ]) {
      await expect(tickets.addState(name)).rejects.toThrow(
        'one to forty characters of lowercase letters, digits, and hyphens, starting with a letter',
      )
      expect((await tickets.listStates()).map((s) => s.name)).toEqual([
        'triage',
        'ready',
        'doing',
        'done',
      ])
    }
  })

  test('accepts a forty-character name', async () => {
    const name = `a${'b'.repeat(39)}`
    expect((await source().addState(name)).created).toBe(true)
  })

  test('rejects a name that matches an existing state under a different spelling', async () => {
    await mkdir(join(dir, 'Icebox'), { recursive: true })
    await expect(source().addState('icebox')).rejects.toThrow(
      /collides with the existing state "Icebox"/,
    )
    await expect(source().addState('READY')).rejects.toThrow(/invalid state name/)
    expect((await readdir(dir)).sort()).toEqual(['Icebox'])
  })

  test('rejects a blank or multiline purpose', async () => {
    await expect(source().addState('icebox', { about: '  ' })).rejects.toThrow(/one nonblank line/)
    await expect(source().addState('icebox', { about: 'a\nb' })).rejects.toThrow(
      /one nonblank line/,
    )
    expect(await readdir(dir)).toEqual([])
  })

  test('purposes are never tickets: scans, listings, and dependencies are unchanged', async () => {
    const tickets = source()
    await seedTicket('file-1', { state: 'ready' })
    await tickets.addState('icebox', { about: 'Parked' })
    await tickets.addState('ready', { about: 'Dispatchable' })
    await writeFile(join(dir, '.about'), 'root\n')
    const listing = await tickets.listReady({})
    expect(listing.tickets.map((t) => t.ref.id)).toEqual(['file-1'])
    expect(listing.diagnostics).toEqual([])
    expect(await tickets.get('.about')).toBeNull()
    expect(await tickets.dependencyStates(['file-1'])).toHaveLength(1)
  })

  test('a tracker holding only purposes has zero tickets', async () => {
    const tickets = source()
    await tickets.addState('icebox', { about: 'Parked' })
    expect((await tickets.listReady({})).tickets).toEqual([])
  })

  test('listing states works with a malformed ticket present and through a symlinked state', async () => {
    await seedTicket('file-1', { state: 'ready' })
    await writeFile(join(dir, 'ready', 'file-1.md'), 'not a ticket')
    const target = await mkdtemp(join(tmpdir(), 'ab-state-target-'))
    try {
      await symlink(target, join(dir, 'linked'))
      const states = await source().listStates()
      expect(states.find((s) => s.name === 'ready')?.tickets).toBe(1)
      expect(states.map((s) => s.name)).toContain('linked')
    } finally {
      await rm(target, { recursive: true, force: true })
    }
  })

  test('countStates matches listStates, resolves case-insensitively and omits unknown names', async () => {
    await mkdir(join(dir, 'icebox'), { recursive: true })
    await seedTicket('file-1', { state: 'triage' })
    await seedTicket('file-2', { state: 'icebox' })
    await writeFile(join(dir, 'triage', 'file-1.md'), 'not a ticket')
    const tickets = source()
    const listed = await tickets.listStates()
    expect(await tickets.countStates(listed.map((s) => s.name))).toEqual(
      listed.map(({ name, tickets }) => ({ name, tickets })),
    )
    expect(await tickets.countStates(['Triage', 'missing', 'TRIAGE'])).toEqual([
      { name: 'triage', tickets: 1 },
    ])
  })
})

test('guarded file writes detect direct body edits and directory moves without losing either', async () => {
  const tickets = source()
  const created = await tickets.create({ title: 'Original', body: 'Body' }, { state: 'ready' })
  const path = join(dir, 'ready', `${created.ref.id}.md`)
  const raw = await readFile(path, 'utf8')
  await writeFile(path, raw.replace('Body', 'Human body'))
  await expect(
    tickets.mutateIfRevision(created.ref.id, created.revision, {
      kind: 'update',
      patch: { title: 'Stale' },
    }),
  ).rejects.toThrow('current revision')
  expect((await tickets.get(created.ref.id))?.body).toBe('Human body')
  const edited = (await tickets.get(created.ref.id))!
  await tickets.transition(created.ref.id, 'done')
  await expect(
    tickets.mutateIfRevision(created.ref.id, edited.revision, {
      kind: 'transition',
      state: 'ready',
    }),
  ).rejects.toThrow('current revision')
  expect((await tickets.get(created.ref.id))?.state).toBe('done')
})

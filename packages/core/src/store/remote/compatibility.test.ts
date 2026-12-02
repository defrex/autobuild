import { AUTOBUILD_VERSION, REMOTE_STORE_PROTOCOL_VERSION } from './version'
import { expect, test } from 'bun:test'
import semver from 'semver'
import {
  clientSupportsIntegrationAuditPending,
  classifyClient,
  supportedClientRange,
  clientIdentityError,
  healthIdentity,
  releaseVersion,
  reducerValueForClient,
} from './compatibility'
import { repositoryReadFactsReducer } from '../../kernel/read-facts'
import { projectReducerValue } from '../reducer-value-validation'

test('audit capability follows its introduction line independently of admission', () => {
  for (const version of [
    '0.14.0',
    '0.14.999',
    '0.14.0-beta.0',
    '0.15.0',
    '1.0.0-beta.0',
    '1.0.0',
    AUTOBUILD_VERSION,
    '1.99.0',
    '2.0.0',
  ])
    expect(clientSupportsIntegrationAuditPending(version)).toBe(true)
  for (const version of [
    '0.0.0',
    '0.12.0',
    '0.13.999',
    null,
    undefined,
    '',
    'v1.0.0',
    '1.0',
    '1.0.0+build',
    '01.0.0',
    '1.0.0-01',
    ' 1.0.0',
  ])
    expect(clientSupportsIntegrationAuditPending(version)).toBe(false)
  expect(clientIdentityError('0.13.0', '3', '1.3.0', '6')).toContain('policy floor 1.2')
  expect(clientSupportsIntegrationAuditPending('0.13.0')).toBe(false)
})

test('bounded event protocol rejects peers without the new required operations', () => {
  expect(REMOTE_STORE_PROTOCOL_VERSION).toBe('7')
  expect(clientIdentityError(AUTOBUILD_VERSION, '4')).toContain('unsupported protocol identity')
  expect(clientIdentityError(AUTOBUILD_VERSION, '5')).toContain('unsupported protocol identity')
  // Published protocol-6 lines stay admitted; this line's own clients speak 7.
  expect(clientIdentityError('1.3.0', '6')).toBeUndefined()
  expect(clientIdentityError(AUTOBUILD_VERSION, '7')).toBeUndefined()
})

test('supported peer admission does not make advisory polling facts decisive', async () => {
  const { buildEventPolicy } = await import('../../events/policy')
  const { initialCompatibility, advanceCompatibility, decodeStoredEvent } = await import(
    '../../events/compatibility'
  )
  const { newerFact } = await import('../../testing/newer-writer')
  const { mixedVersionDeferred } = await import('../../kernel/mixed-version')
  expect(clientIdentityError('1.2.0', '6', '1.3.0', '6')).toBeUndefined()
  const classification = buildEventPolicy['node.poll-checked']
  expect(classification).toBe('advisory')
  const opaque = { ...newerFact(1, classification), type: 'old-reader-unknown.node.poll-checked' }
  expect(decodeStoredEvent(opaque)).toBeNull()
  const compatibility = initialCompatibility()
  advanceCompatibility(compatibility, [opaque])
  expect(mixedVersionDeferred({ compatibility })).toBe(false)
  advanceCompatibility(compatibility, [newerFact(2, 'decisive')])
  expect(mixedVersionDeferred({ compatibility })).toBe(true)
})

test('unrecorded clients receive the canonical answer', () => {
  const value = repositoryReadFactsReducer.finish(repositoryReadFactsReducer.initial())
  const answer = { version: repositoryReadFactsReducer.version, cursor: 7, value }
  for (const version of [null, 'constructor', '0.0.0-policy-excluded'])
    expect(reducerValueForClient({ version, projects: false }, 'repositoryReadFacts', answer)).toBe(
      answer,
    )
})

import {
  RELEASED_CLIENTS,
  supportedPublishedLines,
  validatePublications,
  type ReleasedClient,
} from './released-clients'
import { RELEASED_REDUCER_VALUES } from './released-reducer-values'
import { REDUCERS } from '../../kernel/reducer-registry'
import { REDUCER_VALUE_CONTRACT_IDENTITY } from '../reducer-value-validation'
const epoch = Date.parse('2026-10-29T00:00:00Z')
const day = 86400000
const record = (version: string, days: number): ReleasedClient => ({
  version,
  publishedAt: new Date(epoch + days * day).toISOString(),
  protocol: '6',
  contract: 'synthetic.json',
  provenance: { tag: `v${version}` },
})
const ledger = [record('1.2.0', 0), record('1.4.0', 1), record('2.0.0', 2)]

test('retirement needs both two newer publications and exactly 90 UTC days since successor', () => {
  for (const delta of [-1, 0, 1]) {
    const now = epoch + 91 * day + delta
    expect(supportedClientRange('2.0.0', now, ledger).minVersion).toBe(
      delta < 0 ? '1.2.0' : '1.4.0',
    )
    const error = clientIdentityError('1.2.99', '6', '2.0.0', '6', now, ledger)
    if (delta < 0) expect(error).toBeUndefined()
    else {
      expect(error).toContain('>=1.4.0 <2.1.0')
      expect(error).toContain('90 days')
      expect(error).toContain('policy floor 1.2')
    }
  }
  expect(supportedClientRange('1.4.0', epoch + 900 * day, ledger).minVersion).toBe('1.2.0')
  expect(supportedClientRange('1.2.0', epoch + 900 * day, ledger).minVersion).toBe('1.2.0')
  expect(supportedClientRange('2.0.0', epoch + 50 * day, ledger).minVersion).toBe('1.2.0')
  expect(
    supportedClientRange('2.0.0', epoch + 91 * day, [...ledger, record('2.1.0', 3)]).minVersion,
  ).toBe('1.4.0')
})

test('patches and prereleases never start or reset stable line clocks', () => {
  const extra = [...ledger, record('2.1.0-beta.1', 3), record('1.4.1', 50)]
  expect(supportedClientRange('2.0.0', epoch + 91 * day, extra).minVersion).toBe('1.4.0')
  expect(
    supportedPublishedLines('2.0.0', epoch + 91 * day, [
      ...ledger.slice(0, 2),
      record('2.0.0-beta.1', 2),
    ]),
  ).toEqual(['1.2.0', '1.4.0'])
})

test('floor, gaps, future lines and protocol identities fail closed', () => {
  for (const client of ['0.99.0', '1.0.0', '1.1.999', '1.1.0-beta.1'])
    expect(
      clientIdentityError(client, '6', '2.0.0', '6', epoch, [record('1.1.0', 0), ...ledger]),
    ).toContain('policy floor 1.2')
  expect(clientIdentityError('1.3.0', '6', '2.0.0', '6', epoch, ledger)).toContain(
    'unsupported protocol identity',
  )
  expect(clientIdentityError('2.1.0', '6', '2.0.0', '6', epoch, ledger)).toContain('service first')
  expect(clientIdentityError('1.2.0', '5', '2.0.0', '6', epoch, ledger)).toContain('90 days')
  expect(clientIdentityError('2.2.999-rc.1', '7', '2.2.0-rc.2', '7', epoch, ledger)).toBeUndefined()
  for (const value of [null, '', 'v1.2.0', '1.2', '1.2.0+build', '01.2.0', '1.2.0-01', ' 1.2.0']) {
    expect(releaseVersion(value)).toBeUndefined()
    expect(classifyClient(value, supportedClientRange())).toBe('invalid')
  }
})

test('retired identities and contracts can be removed without readmission', () => {
  const retired = ledger.map((entry, index) =>
    index
      ? entry
      : { version: entry.version, publishedAt: entry.publishedAt, provenance: entry.provenance },
  )
  expect(clientIdentityError('1.2.0', '6', '2.0.0', '6', epoch + 91 * day, retired)).toContain(
    'upgrade',
  )
  expect(clientIdentityError('1.4.0', '6', '2.0.0', '6', epoch + 91 * day, retired)).toBeUndefined()
})

test('publication evidence is ordered, unique, and timestamped', () => {
  expect(() => validatePublications(RELEASED_CLIENTS)).not.toThrow()
  expect(() => validatePublications([...ledger, ledger[0]!])).toThrow('ordered')
  expect(() => validatePublications([{ ...ledger[0]!, publishedAt: 'not a date' }])).toThrow(
    'timestamp',
  )
})

// A fixed clock makes coverage independent of the day CI happens to run.
const contractTestClock = Date.parse('2026-10-30T00:00:00Z')
const supportedReleases = RELEASED_CLIENTS.filter((entry) =>
  supportedPublishedLines(AUTOBUILD_VERSION, contractTestClock).includes(
    `${entry.version.split('.').slice(0, 2).join('.')}.0`,
  ),
)
// Model the first header-sending published line using an immutable old catalog.
// The base is published before this service's version: a release gate adds the
// target's own entry, whose contract is the current catalog, not an old one.
const matrixReleases = [
  ...supportedReleases,
  {
    ...supportedReleases.findLast((entry) => semver.lt(entry.version, AUTOBUILD_VERSION))!,
    version: '1.4.0',
    projects: true,
    catalogIdentity: 'frozen-published-1.4-catalog',
  },
]
/** Whether a frozen catalog's schemas declare the property: additive fields
 * reach only the clients whose published contract already names them. */
const catalogDeclares = (catalog: object, property: string) =>
  JSON.stringify(catalog).includes(JSON.stringify(property))

test('released clients receive build digests without the additive node targets', async () => {
  const { buildDigestReducer } = await import('../digest')
  const value = buildDigestReducer.finish({
    ...buildDigestReducer.initial(),
    nodeTargets: ['node-a'],
  })
  const answer = { version: buildDigestReducer.version, cursor: 3, value }
  let projected = 0
  for (const release of matrixReleases) {
    const catalog = RELEASED_REDUCER_VALUES[release.contract!]
    if (!catalog || !Object.hasOwn(catalog.versions, 'buildDigest')) continue
    const adapted = reducerValueForClient(
      {
        version: release.version,
        projects: release.projects ?? false,
        catalogIdentity: release.catalogIdentity,
      },
      'buildDigest',
      answer,
      matrixReleases,
    )
    expect(adapted.version).toBe(catalog.versions.buildDigest!)
    if (catalogDeclares(catalog, 'nodeTargets'))
      expect(adapted.value).toHaveProperty('nodeTargets', ['node-a'])
    else expect(adapted.value).not.toHaveProperty('nodeTargets')
    expect(projectReducerValue('buildDigest', adapted.value, catalog)).toEqual({
      value: adapted.value,
    })
    projected++
  }
  expect(projected).toBeGreaterThan(0)
})

test('released clients receive presence observations without the additive probe', () => {
  const observed = {
    branch: 'main',
    destination: 'root:main',
    head: 'a'.repeat(40),
    evidence: `presence-v4:${'0'.repeat(64)}`,
    identities: ['build:blocker'],
  }
  const value = {
    ...repositoryReadFactsReducer.finish(repositoryReadFactsReducer.initial()),
    presence: {
      'root:main': {
        ...observed,
        probe: {
          version: 1 as const,
          questions: ['build:blocker' as const],
          commits: ['a'.repeat(40)],
          reachable: ['a'.repeat(40)],
          builds: ['build:blocker' as const],
          trailers: [],
        },
      },
    },
  }
  const answer = { version: repositoryReadFactsReducer.version, cursor: 3, value }
  let projected = 0
  for (const release of matrixReleases) {
    const catalog = RELEASED_REDUCER_VALUES[release.contract!]
    if (!catalog || !Object.hasOwn(catalog.versions, 'repositoryReadFacts')) continue
    const adapted = reducerValueForClient(
      {
        version: release.version,
        projects: release.projects ?? false,
        catalogIdentity: release.catalogIdentity,
      },
      'repositoryReadFacts',
      answer,
      matrixReleases,
    )
    expect(adapted.version).toBe(catalog.versions.repositoryReadFacts!)
    expect((adapted.value as typeof value).presence['root:main']).toEqual(
      catalogDeclares(catalog, 'probe')
        ? value.presence['root:main']
        : (observed as (typeof value.presence)['root:main']),
    )
    expect(projectReducerValue('repositoryReadFacts', adapted.value, catalog)).toEqual({
      value: adapted.value,
    })
    projected++
  }
  expect(projected).toBeGreaterThan(0)
})

test('released clients receive high and low builds, starts and claim demand as normal', async () => {
  const { buildReducer } = await import('../../kernel/reducer')
  const build = {
    ...buildReducer.finish(buildReducer.initial()),
    priority: 'normal' as const,
    priorityLevel: 'high' as const,
  }
  const facts = repositoryReadFactsReducer.finish(repositoryReadFactsReducer.initial())
  const repository = {
    ...facts,
    scan: {
      startedAt: '2026-11-30T00:00:00.000Z',
      mode: 'admission' as const,
      readinessFingerprint: 'r',
      criteriaFingerprint: 'c',
      queued: 2,
      invalidTickets: 0,
      ticketDiagnostics: [],
      dependencyBlocked: 0,
      dependencyDiagnostics: [],
      creationWithheld: 0,
      creationDiagnostics: [],
      highWaiting: 1,
      normalWaiting: 1,
    },
    ticketStarts: {
      ...facts.ticketStarts,
      pending: {
        'fake:T-1': {
          seq: 1,
          ts: '2026-11-30T00:00:00.000Z',
          ticket: { source: 'fake', id: 'T-1' },
          priority: 'normal' as const,
          level: 'low' as const,
        },
      },
    },
  }
  let projected = 0
  for (const release of matrixReleases) {
    const catalog = RELEASED_REDUCER_VALUES[release.contract!]
    if (!catalog) continue
    const client = {
      version: release.version,
      projects: release.projects ?? false,
      catalogIdentity: release.catalogIdentity,
    }
    for (const [reducer, value, keys] of [
      ['build', build, ['priorityLevel']],
      ['repositoryReadFacts', repository, ['highWaiting', 'normalWaiting', 'level']],
    ] as const) {
      if (!Object.hasOwn(catalog.versions, reducer)) continue
      const answer = { version: REDUCERS[reducer]!.reducer.version, cursor: 3, value }
      const adapted = reducerValueForClient(client, reducer, answer, matrixReleases)
      // Projected, never refused: the levels are additive keys.
      expect(adapted.version).toBe(catalog.versions[reducer]!)
      expect(projectReducerValue(reducer, adapted.value, catalog)).toEqual({ value: adapted.value })
      const text = JSON.stringify(adapted.value)
      for (const key of keys)
        if (!catalogDeclares(catalog, key)) expect(text).not.toContain(JSON.stringify(key))
      projected++
    }
  }
  expect(projected).toBeGreaterThan(0)
})

for (const release of matrixReleases) {
  test(`published ${release.version}: every named reducer fits its frozen acceptance contract`, () => {
    expect(release.protocol).toBeDefined()
    expect(release.contract).toBeDefined()
    const catalog = RELEASED_REDUCER_VALUES[release.contract!]!
    expect(catalog).toBeDefined()
    for (const [name, entry] of Object.entries(REDUCERS)) {
      if (!('scope' in entry.valueRead) || !Object.hasOwn(catalog.versions, name)) continue
      expect(catalog.roots[name], name).toBeDefined()
      expect(catalog.versions[name], name).toBeNumber()
      const value = entry.reducer.finish(entry.reducer.initial())
      const answer = { version: entry.reducer.version, cursor: 999, value }
      const before = JSON.stringify(answer)
      const adapted = reducerValueForClient(
        {
          version: release.version,
          projects: release.projects ?? false,
          catalogIdentity: release.catalogIdentity,
        },
        name,
        answer,
        matrixReleases,
      )
      expect(projectReducerValue(name, adapted.value, catalog), name).toEqual({
        value: adapted.value,
      })
      expect(adapted.version, name).toBe(catalog.versions[name]!)
      expect(adapted.cursor).toBe(999)
      expect(JSON.stringify(answer)).toBe(before)
    }
    const value = repositoryReadFactsReducer.finish(repositoryReadFactsReducer.initial())
    const broken = { version: 99, cursor: 7, value: null }
    expect(
      reducerValueForClient(
        {
          version: release.version,
          projects: release.projects ?? false,
          catalogIdentity: release.catalogIdentity,
        },
        'repositoryReadFacts',
        broken,
        matrixReleases,
      ),
    ).toBe(broken)
    const unknown = { ...broken, value }
    expect(
      reducerValueForClient({ version: release.version, projects: false }, 'constructor', unknown),
    ).toBe(unknown)
  })
}

test('current catalog preserves full fidelity without weakening released projections', () => {
  const answer = { version: 99, cursor: 4, value: { future: 'field' } }
  expect(
    reducerValueForClient(
      {
        version: AUTOBUILD_VERSION,
        projects: true,
        catalogIdentity: REDUCER_VALUE_CONTRACT_IDENTITY,
      },
      'build',
      answer,
    ),
  ).toBe(answer)
})

test('the client contract identity names a release only when its frozen versions match', () => {
  // A fold-only revision changes versions without changing shapes; a client
  // claiming the release would be answered at the release's older versions.
  for (const release of RELEASED_CLIENTS) {
    if (release.catalogIdentity !== REDUCER_VALUE_CONTRACT_IDENTITY) continue
    const { versions } = RELEASED_REDUCER_VALUES[release.contract!]!
    for (const [reducer, version] of Object.entries(versions))
      expect([reducer, REDUCERS[reducer]?.reducer.version]).toEqual([reducer, version])
  }
})

test('unrecognized source catalogs preserve canonical fields and event facts', () => {
  const answer = {
    version: 99,
    cursor: 4,
    value: {
      value: 'abc',
      addedAfter130: 'required by the source client',
      seenTypes: ['future.event'],
      lastEvent: { type: 'future.event' },
    },
  }
  expect(
    reducerValueForClient(
      { version: '1.3.0', projects: true, catalogIdentity: 'fingerprint-of-newer-main' },
      'recordedBaseShaValue',
      answer,
    ),
  ).toBe(answer)
})

import { MemoryBuildStore } from '../memory'
import { agentActor, DISPATCHER, humanActor, KERNEL } from '../../events/envelope'

for (const release of matrixReleases)
  test(`published ${release.version}: new latest-event discriminants are omitted only from optional display fields, including nested state`, async () => {
    const catalog = RELEASED_REDUCER_VALUES[release.contract!]!
    const store = new MemoryBuildStore()
    await store.createBuild({ slug: 'released-new-event', repo: 'repo' })
    await store.append('released-new-event', {
      actor: KERNEL,
      type: 'node.restack-availability-observed',
      payload: {
        version: 1,
        fingerprint: 'fp',
        branch: 'node',
        parentBranch: 'main',
        head: 'head',
        parent: 'parent',
        base: 'base',
        available: ['head'],
      },
    })
    for (const reducer of ['build', 'buildReadFacts', 'buildStreamSeed']) {
      const answer = await store.getReducerValue(
        { kind: 'build', slug: 'released-new-event' },
        { reducer },
      )
      const before = JSON.stringify(answer)
      function futureEvents(input: unknown): unknown {
        if (Array.isArray(input)) return input.map(futureEvents)
        if (!input || typeof input !== 'object') return input
        return Object.fromEntries(
          Object.entries(input).map(([key, value]) => [
            key,
            key === 'lastEvent' && value && typeof value === 'object'
              ? { ...value, type: 'future.released-reader-unknown' }
              : key === 'seenTypes' && Array.isArray(value)
                ? [...value, 'future.released-reader-unknown']
                : futureEvents(value),
          ]),
        )
      }
      const input = { ...answer, value: futureEvents(answer.value) }
      const projected = reducerValueForClient(
        {
          version: release.version,
          projects: release.projects ?? false,
          catalogIdentity: release.catalogIdentity,
        },
        reducer,
        input,
        matrixReleases,
      )
      expect(projectReducerValue(reducer, projected.value, catalog)).toEqual({
        value: projected.value,
      })
      expect(projected.cursor).toBe(answer.cursor)
      function assertDisplay(input: unknown) {
        if (!input || typeof input !== 'object') return
        expect(input).not.toHaveProperty('lastEvent')
        for (const nested of Object.values(input))
          if (nested && typeof nested === 'object') assertDisplay(nested)
      }
      assertDisplay(projected.value)
      expect(JSON.stringify(answer)).toBe(before)
    }
    const { buildReducer } = await import('../../kernel/reducer')
    const state = buildReducer.finish(buildReducer.initial())
    const malformed = { ...state, lastEvent: { type: 'build.created' } }
    const broken = { version: 99, value: malformed }
    expect(
      reducerValueForClient(
        {
          version: release.version,
          projects: release.projects ?? false,
          catalogIdentity: release.catalogIdentity,
        },
        'build',
        broken,
        matrixReleases,
      ),
    ).toBe(broken)
  })

for (const release of matrixReleases)
  test(`published ${release.version}: recorded head paths and node resolutions project away`, async () => {
    const catalog = RELEASED_REDUCER_VALUES[release.contract!]!
    const store = new MemoryBuildStore()
    const slug = 'released-head-paths'
    await store.createBuild({ slug, repo: 'repo' })
    await store.append(slug, {
      actor: KERNEL,
      type: 'head.paths-recorded',
      payload: {
        source: 'node-rewrite',
        head: 'a'.repeat(40),
        destination: 'b'.repeat(40),
        mergeBase: 'c'.repeat(40),
        total: 2,
        preview: ['a.ts', 'b.ts'],
        resolution: { total: 1, preview: ['a.ts'] },
        artifact: { kind: 'head-paths', rev: 0 },
      },
    })
    for (const write of [
      {
        type: 'node.writer-reserved' as const,
        payload: {
          id: 'rw',
          operation: 'restack' as const,
          expected: 'old',
          parent: 'parent',
          oldBase: 'base',
          archive: 'refs/autobuild/archive/x',
          changes: [{ sha: 'change', build: 'child' }],
          upstreamBuilds: [],
          merges: [],
        },
      },
      { type: 'node.item-prepared' as const, payload: { id: 'rw', index: 0, base: 'parent' } },
      {
        type: 'node.item-conflicted' as const,
        payload: { id: 'rw', index: 0, base: 'parent', files: ['a.ts'] },
      },
      {
        type: 'node.item-replayed' as const,
        payload: { id: 'rw', index: 0, base: 'parent', head: 'resolved', dropped: false },
      },
    ])
      await store.append(slug, { actor: KERNEL, ...write } as never)
    let checked = 0
    for (const reducer of ['build', 'buildReadFacts', 'buildStreamSeed', 'nodeRestack']) {
      if (!Object.hasOwn(catalog.versions, reducer)) continue
      const answer = await store.getReducerValue({ kind: 'build', slug }, { reducer })
      expect(JSON.stringify(answer.value)).toMatch(/"(headPaths|resolved)":/)
      const projected = reducerValueForClient(
        {
          version: release.version,
          projects: release.projects ?? false,
          catalogIdentity: release.catalogIdentity,
        },
        reducer,
        answer,
        matrixReleases,
      )
      expect(projected.version, reducer).toBe(catalog.versions[reducer]!)
      expect(projectReducerValue(reducer, projected.value, catalog), reducer).toEqual({
        value: projected.value,
      })
      const served = JSON.stringify(projected.value)
      if (catalogDeclares(catalog, 'headPaths'))
        expect(served, reducer).toMatch(/"(headPaths|resolved)":/)
      else expect(served, reducer).not.toMatch(/"(headPaths|resolved)":/)
      checked++
    }
    expect(checked).toBeGreaterThan(0)
  })

for (const release of matrixReleases)
  test(`published ${release.version}: merge path predicates, matches and deferrals project away`, async () => {
    const catalog = RELEASED_REDUCER_VALUES[release.contract!]!
    const store = new MemoryBuildStore()
    const slug = 'released-merge-paths'
    await store.createBuild({ slug, repo: 'repo' })
    const candidate = { head: 'a'.repeat(40), parent: 'b'.repeat(40), cycle: '1' }
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'landing.decided',
      payload: {
        candidate,
        from: 'leaf',
        into: { kind: 'root' },
        labels: [],
        mode: 'auto',
        rule: { index: 0, snapshot: { within: ['docs/**'], mode: 'auto' } },
        paths: { total: 1, preview: ['docs/a.md'] },
      },
    })
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'landing.deferred',
      payload: {
        candidate: { ...candidate, head: 'c'.repeat(40) },
        reason: 'paths-unrecorded',
        rule: { index: 0, snapshot: { paths: ['autobuild.toml'], mode: 'consent' } },
        policy: 'sha256:policy',
      },
    })
    const added = /"deferral":\{"candidate"|"within":|"paths":\{"total"/
    let checked = 0
    for (const reducer of ['build', 'buildReadFacts', 'buildStreamSeed']) {
      if (!Object.hasOwn(catalog.versions, reducer)) continue
      const answer = await store.getReducerValue({ kind: 'build', slug }, { reducer })
      expect(JSON.stringify(answer.value)).toMatch(added)
      const projected = reducerValueForClient(
        {
          version: release.version,
          projects: release.projects ?? false,
          catalogIdentity: release.catalogIdentity,
        },
        reducer,
        answer,
        matrixReleases,
      )
      expect(projected.version, reducer).toBe(catalog.versions[reducer]!)
      expect(projectReducerValue(reducer, projected.value, catalog), reducer).toEqual({
        value: projected.value,
      })
      // `pollingActivity` holds opaque canonical strings, not structure.
      const served = JSON.stringify(projected.value, (key, value) =>
        key === 'pollingActivity' ? undefined : value,
      )
      if (catalogDeclares(catalog, 'within')) expect(served, reducer).toMatch(added)
      else expect(served, reducer).not.toMatch(added)
      checked++
    }
    expect(checked).toBeGreaterThan(0)
  })

for (const release of matrixReleases)
  test(`published ${release.version}: protected consent rules and revocations project away`, async () => {
    const catalog = RELEASED_REDUCER_VALUES[release.contract!]!
    const store = new MemoryBuildStore()
    const rule = { index: 0, snapshot: { paths: ['autobuild.toml'], mode: 'consent' as const } }
    const decide = (head: string) => ({
      actor: DISPATCHER,
      type: 'landing.decided' as const,
      payload: {
        candidate: { head, parent: 'b'.repeat(40), cycle: '1' },
        from: 'leaf' as const,
        into: { kind: 'root' as const },
        labels: [],
        mode: 'consent' as const,
        rule,
        paths: { total: 1, preview: ['autobuild.toml'] },
      },
    })
    // One build keeps protected consent; the other has it revoked.
    for (const slug of ['released-consent-rule', 'released-consent-revoked']) {
      await store.createBuild({ slug, repo: 'repo' })
      const decided = await store.append(slug, decide('a'.repeat(40)))
      const consent = await store.append(slug, {
        actor: humanActor('operator'),
        type: 'build.land-requested',
        payload: { decisionSeq: decided.seq },
      })
      if (slug === 'released-consent-revoked')
        await store.append(slug, {
          actor: KERNEL,
          type: 'landing.consent-revoked',
          payload: {
            commandSeq: consent.seq,
            source: 'reconcile',
            rule,
            previousHead: 'a'.repeat(40),
            head: 'c'.repeat(40),
            consentedHead: 'a'.repeat(40),
            paths: { total: 1, preview: ['autobuild.toml'] },
          },
        })
    }
    const added = /"command":\{[^{}]*"rule":|"previousHead":/
    let checked = 0
    for (const slug of ['released-consent-rule', 'released-consent-revoked'])
      for (const reducer of ['build', 'buildReadFacts', 'buildStreamSeed']) {
        if (!Object.hasOwn(catalog.versions, reducer)) continue
        const answer = await store.getReducerValue({ kind: 'build', slug }, { reducer })
        expect(JSON.stringify(answer.value)).toMatch(added)
        const projected = reducerValueForClient(
          {
            version: release.version,
            projects: release.projects ?? false,
            catalogIdentity: release.catalogIdentity,
          },
          reducer,
          answer,
          matrixReleases,
        )
        expect(projected.version, reducer).toBe(catalog.versions[reducer]!)
        expect(projectReducerValue(reducer, projected.value, catalog), reducer).toEqual({
          value: projected.value,
        })
        const served = JSON.stringify(projected.value, (key, value) =>
          key === 'pollingActivity' ? undefined : value,
        )
        if (catalogDeclares(catalog, 'previousHead')) expect(served, reducer).toMatch(added)
        else expect(served, reducer).not.toMatch(added)
        checked++
      }
    expect(checked).toBeGreaterThan(0)
  })

test('default and next-minor services admit only recorded historical protocols', () => {
  for (const service of ['1.3.0', '1.4.0']) {
    for (const client of ['1.2.0', '1.2.999', '1.3.0', '1.3.999'])
      expect(clientIdentityError(client, '6', service, '7')).toBeUndefined()
    expect(clientIdentityError('1.2.0', '7', service, '7')).toContain('unsupported protocol')
    expect(clientIdentityError(service, '7', service, '7')).toBeUndefined()
  }
})

test('health echoes only admitted same-line protocols with a published public default', () => {
  for (const [client, protocol, expected] of [
    [null, null, '6'],
    ['1.3.0', '6', '6'],
    ['1.3.0', '7', '7'],
    ['1.3.999', '7', '7'],
    ['1.2.0', '6', '6'],
    ['invalid', '7', '6'],
    ['1.3.0', 'invented', '6'],
    ['1.4.0', '7', '6'],
  ])
    expect(healthIdentity(client!, protocol!, '1.3.0', '7').protocolVersion).toBe(expected!)
  expect(healthIdentity(null, null, '1.4.0', '7').protocolVersion).toBe('7')
})

for (const release of matrixReleases)
  test(`published ${release.version}: repository facts with an active kernel Git condition project to the released contract`, async () => {
    const catalog = RELEASED_REDUCER_VALUES[release.contract!]!
    const store = new MemoryBuildStore()
    await store.ensureRepo('repo')
    await store.appendRepo('repo', {
      actor: DISPATCHER,
      type: 'dispatcher.kernel-git-unavailable',
      payload: { executable: 'git', detail: 'Executable not found in $PATH: "git"' },
    })
    const answer = await store.getReducerValue(
      { kind: 'repo', repo: 'repo' },
      { reducer: 'repositoryReadFacts' },
    )
    expect((answer.value as { kernelGit?: { executable: string } }).kernelGit?.executable).toBe(
      'git',
    )
    const projected = reducerValueForClient(
      {
        version: release.version,
        projects: release.projects ?? false,
        catalogIdentity: release.catalogIdentity,
      },
      'repositoryReadFacts',
      answer,
      matrixReleases,
    )
    expect(projected.version).toBe(catalog.versions.repositoryReadFacts!)
    expect(projectReducerValue('repositoryReadFacts', projected.value, catalog)).toEqual({
      value: projected.value,
    })
  })

import { CURRENT_REDUCER_VALUES } from '../reducer-value-validation'
import { RELEASED_VALUE_POLICY } from './released-value-policy'
import {
  populatedSamples,
  releasedValueChecker,
  replaceAt,
  sampleSitePath,
  valueAt,
} from '../../testing/released-value-coverage'

const identityOf = (release: ReleasedClient) => ({
  version: release.version,
  projects: release.projects ?? false,
  catalogIdentity: release.catalogIdentity,
})
const contractReleases = [
  ...new Map(matrixReleases.map((release) => [release.contract!, release])).values(),
]
const scopedReducers = Object.entries(REDUCERS)
  .filter(([, entry]) => 'scope' in entry.valueRead)
  .map(([name]) => name)
const checkerFor = (release: ReleasedClient) =>
  releasedValueChecker({
    current: CURRENT_REDUCER_VALUES,
    contract: RELEASED_REDUCER_VALUES[release.contract!]!,
    policy: RELEASED_VALUE_POLICY,
    serve: (reducer, value) =>
      reducerValueForClient(identityOf(release), reducer, { version: 0, value }, matrixReleases)
        .value,
  })
const samplesOf = (reducer: string) =>
  populatedSamples(CURRENT_REDUCER_VALUES, CURRENT_REDUCER_VALUES.roots[reducer]!.value)

for (const release of contractReleases)
  test(`published ${release.contract}: populated base values with every array element and optional field present fit their frozen contract`, () => {
    const catalog = RELEASED_REDUCER_VALUES[release.contract!]!
    const check = checkerFor(release)
    let checked = 0
    for (const name of scopedReducers) {
      if (!Object.hasOwn(catalog.versions, name)) continue
      const result = check(name, samplesOf(name)[0])
      expect('failure' in result ? result.failure : undefined, name).toBeUndefined()
      checked++
    }
    expect(checked).toBeGreaterThan(0)
  })

test('released contracts: populated values at every map and omit site behave as declared', () => {
  let rewritten = 0
  for (const release of contractReleases) {
    const catalog = RELEASED_REDUCER_VALUES[release.contract!]!
    const check = checkerFor(release)
    for (const entry of RELEASED_VALUE_POLICY) {
      if (entry.kind === 'refuse') continue
      const literals = entry.kind === 'map' ? Object.keys(entry.map) : entry.values
      for (const site of entry.sites) {
        const reducer = site.slice(0, site.indexOf(':'))
        if (!Object.hasOwn(catalog.versions, reducer)) continue
        const path = sampleSitePath(site)
        const host = samplesOf(reducer).find((sample) => typeof valueAt(sample, path) === 'string')
        expect(host, site).toBeDefined()
        for (const literal of literals) {
          const result = check(reducer, replaceAt(host, path, literal))
          if ('failure' in result)
            throw new Error(`${site} ${literal} ${release.version}: ${result.failure}`)
          const served = valueAt(result.served, path)
          // A release that knows the literal receives it unchanged.
          if (served === literal) continue
          // A release that predates the field receives no value there at all.
          if (valueAt(result.served, path.slice(0, path.lastIndexOf('.'))) === undefined) continue
          rewritten++
          if (entry.kind === 'map') expect(served, site).toBe(entry.map[literal]!)
          else {
            const parent = valueAt(result.served, path.slice(0, path.lastIndexOf('.')))
            expect(parent, site).toBeObject()
            expect(parent, site).not.toHaveProperty(path.slice(path.lastIndexOf('.') + 1))
          }
        }
      }
    }
  }
  expect(rewritten).toBeGreaterThan(0)
})

test('the 1.10.0 contract is in the released matrix', () => {
  expect(matrixReleases.map((release) => release.version)).toContain('1.10.0')
})

for (const release of matrixReleases)
  test(`published ${release.version}: repository facts with provisioning and failed sandboxes project to the released contract`, async () => {
    const catalog = RELEASED_REDUCER_VALUES[release.contract!]!
    const store = new MemoryBuildStore()
    await store.ensureRepo('repo')
    const ops = humanActor('ops')
    const environment = (id: string) => ({ operator: 'ops', environmentId: id })
    const sandbox = (type: string, payload: object) =>
      store.appendRepo('repo', { actor: ops, type, payload } as never)
    await sandbox('orchestrator.sandbox.provisioning', {
      ...environment('env-provisioning'),
      provider: 'git-worktree',
      kind: 'provision',
    })
    await sandbox('orchestrator.sandbox.provisioning', {
      ...environment('env-failed'),
      provider: 'git-worktree',
      kind: 'provision',
    })
    await sandbox('orchestrator.sandbox.provision-failed', {
      ...environment('env-failed'),
      stage: 'setup',
      message: 'boom',
    })
    await sandbox('orchestrator.sandbox.provisioned', {
      ...environment('env-live'),
      provider: 'vercel-sandbox',
      workspacePath: '/vercel/sandbox/workspace',
    })
    await sandbox('orchestrator.sandbox.released', {
      ...environment('env-live-released'),
      snapshots: { outcome: 'confirmed' },
    })
    await store.appendRepo('repo', {
      actor: DISPATCHER,
      type: 'dispatcher.kernel-git-unavailable',
      payload: { executable: 'git', detail: 'Executable not found in $PATH: "git"' },
    })
    const answer = await store.getReducerValue(
      { kind: 'repo', repo: 'repo' },
      { reducer: 'repositoryReadFacts' },
    )
    type Sandboxes = {
      sandboxes: {
        environmentId: string
        state: string
        operator: string
        provider: string
        lastEvidenceTs: string
      }[]
      kernelGit?: unknown
    }
    const canonical = answer.value as Sandboxes
    expect(canonical.sandboxes.map((sandbox) => sandbox.state)).toEqual([
      'provisioning',
      'failed',
      'live',
      'released',
    ])
    const projected = reducerValueForClient(
      identityOf(release),
      'repositoryReadFacts',
      answer,
      matrixReleases,
    )
    expect(projected.version).toBe(catalog.versions.repositoryReadFacts!)
    expect(projectReducerValue('repositoryReadFacts', projected.value, catalog)).toEqual({
      value: projected.value,
    })
    const served = projected.value as Sandboxes
    // Sandbox states provisioning and failed arrived in the 1.11 contract.
    const widened = semver.lt(release.contract!.replace(/\.json$/, ''), '1.11.0')
    if (release.version === '1.10.0') expect(widened).toBe(true)
    expect(served.sandboxes.map((sandbox) => sandbox.state)).toEqual(
      widened
        ? ['stopped', 'stopped', 'live', 'released']
        : ['provisioning', 'failed', 'live', 'released'],
    )
    // Identity, provider, evidence and order are preserved, as is the repository's other state.
    const facts = (sandbox: Sandboxes['sandboxes'][number]) => [
      sandbox.operator,
      sandbox.environmentId,
      sandbox.provider,
      sandbox.lastEvidenceTs,
    ]
    expect(served.sandboxes.map(facts)).toEqual(canonical.sandboxes.map(facts))
    expect(served.kernelGit).toEqual(
      catalogDeclares(catalog, 'kernelGit') ? canonical.kernelGit : undefined,
    )
  })

for (const release of matrixReleases)
  test(`published ${release.version}: a well-formed display event carrying a newer payload literal is omitted`, async () => {
    const catalog = RELEASED_REDUCER_VALUES[release.contract!]!
    const store = new MemoryBuildStore()
    const slug = 'released-widened-event'
    await store.createBuild({ slug, repo: 'repo' })
    await store.append(slug, {
      actor: agentActor('implement', 's_1'),
      type: 'escalation.raised',
      payload: { id: 'esc-1', phase: 'implement', round: 1, source: 'agent', question: 'Which?' },
    })
    await store.append(slug, {
      actor: humanActor('operator'),
      type: 'escalation.answered',
      payload: { id: 'esc-1', answer: 'Continue.', resolution: 'accept-target' },
    })
    const answer = await store.getReducerValue({ kind: 'build', slug }, { reducer: 'build' })
    const projected = reducerValueForClient(identityOf(release), 'build', answer, matrixReleases)
    expect(projectReducerValue('build', projected.value, catalog)).toEqual({
      value: projected.value,
    })
    const served = projected.value as {
      lastEvent?: { type: string }
      answeredEscalations: { id: string; resolution: string }[]
    }
    expect(served.answeredEscalations.map((escalation) => escalation.id)).toEqual(['esc-1'])
    if (catalogDeclares(catalog, 'accept-target')) {
      expect(served.lastEvent?.type).toBe('escalation.answered')
      expect(served.answeredEscalations[0]!.resolution).toBe('accept-target')
    } else {
      expect(served).not.toHaveProperty('lastEvent')
      expect(served.answeredEscalations[0]!.resolution).toBe('retry')
    }
  })

/** The released engines' legacy marker (engine reconcileNoProgressRaisedAfter):
 * a reconcile policy escalation with neither cause nor round. */
const legacyReconcileNoProgress = (escalation: {
  source: string
  phase: string
  policyCause?: string
  round?: number
}) =>
  escalation.source === 'policy' &&
  escalation.phase === 'reconcile' &&
  escalation.policyCause === undefined &&
  escalation.round === undefined

for (const release of matrixReleases)
  test(`published ${release.version}: a policy cause the release predates refuses instead of becoming the legacy reconcile marker`, async () => {
    const catalog = RELEASED_REDUCER_VALUES[release.contract!]!
    const store = new MemoryBuildStore()
    const slug = 'released-target-rewrite'
    await store.createBuild({ slug, repo: 'repo' })
    // The build runner raises exactly this during a reconcile target rewrite.
    await store.append(slug, {
      actor: KERNEL,
      type: 'escalation.raised',
      payload: {
        id: 'esc-1',
        phase: 'reconcile',
        source: 'policy',
        policyCause: 'target-rewritten',
        question: 'Accept the rewritten target?',
      },
    })
    await store.append(slug, {
      actor: humanActor('operator'),
      type: 'escalation.answered',
      payload: { id: 'esc-1', answer: 'Accept.', resolution: 'accept-target' },
    })
    const knows = catalogDeclares(catalog, 'target-rewritten')
    for (const reducer of ['build', 'buildReadFacts', 'buildStreamSeed']) {
      if (!Object.hasOwn(catalog.versions, reducer)) continue
      const answer = await store.getReducerValue({ kind: 'build', slug }, { reducer })
      const served = reducerValueForClient(identityOf(release), reducer, answer, matrixReleases)
      if (!knows) {
        // Canonical answer back: the client raises its typed incompatibility.
        expect(served, reducer).toBe(answer)
        expect(projectReducerValue(reducer, served.value, catalog), reducer).toHaveProperty('path')
        continue
      }
      const value = served.value as Record<string, unknown>
      const state = (
        reducer === 'build' ? value : value[reducer === 'buildReadFacts' ? 'state' : 'build']
      ) as {
        answeredEscalations: Parameters<typeof legacyReconcileNoProgress>[0][]
      }
      expect(state.answeredEscalations.map(legacyReconcileNoProgress), reducer).toEqual([false])
      expect(state.answeredEscalations[0]!.policyCause, reducer).toBe('target-rewritten')
    }
  })

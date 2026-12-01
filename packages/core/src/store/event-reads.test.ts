import { describe, expect, test } from 'bun:test'
import type { AbEvent } from '../events/catalog'
import {
  CheckpointIntegrityError,
  isTerminalEventReadError,
  readBuildTail,
  type EventReadOptions,
} from './event-reads'
import { ReducerValueIncompatibilityError } from './remote/compatibility'
import type { BuildStore } from './types'

const event = (seq: number) => ({ seq }) as AbEvent

/** A paging fake whose reduced read throws: following a tail never seeds. */
function pagedStore(pages: { events: number[]; cursor: number; hasMore: boolean }[]) {
  const calls: { since?: number; opts?: EventReadOptions }[] = []
  const store = {
    getReducerValue: () => {
      throw new Error('a tail read must not read a reduced value')
    },
    getBuildEventPage: async (_slug: string, since?: number, opts?: EventReadOptions) => {
      calls.push({ since, opts })
      const page = pages.shift()!
      return { ...page, events: page.events.map(event) }
    },
  } as unknown as BuildStore
  return { store, calls }
}

describe('readBuildTail', () => {
  test('pages from the cursor with no seed read, holding only the first page', async () => {
    const signal = new AbortController().signal
    const { store, calls } = pagedStore([
      { events: [4, 5], cursor: 5, hasMore: true },
      { events: [6], cursor: 6, hasMore: false },
    ])
    const events = await readBuildTail(store, 'b', 3, { waitSeconds: 25, signal })
    expect(events.map((e) => e.seq)).toEqual([4, 5, 6])
    expect(calls).toEqual([
      { since: 3, opts: { waitSeconds: 25, signal } },
      { since: 5, opts: { waitSeconds: 0, signal } },
    ])
  })

  test('a nonadvancing page is an integrity error', async () => {
    const { store } = pagedStore([{ events: [], cursor: 3, hasMore: true }])
    await expect(readBuildTail(store, 'b', 3)).rejects.toBeInstanceOf(CheckpointIntegrityError)
  })

  test('an adapter without pages reads its array method', async () => {
    const store = {
      getEvents: async (_slug: string, since?: number) => [event((since ?? 0) + 1)],
    } as unknown as BuildStore
    expect((await readBuildTail(store, 'b', 7)).map((e) => e.seq)).toEqual([8])
  })
})

test('a reducer incompatibility is a terminal read error with upgrade advice', () => {
  const error = new ReducerValueIncompatibilityError(
    'repositoryReadFacts',
    { kind: 'repo', repo: 'repo' },
    51,
    54,
    'invalid finished value at $.sandboxes[0].state: expected "released"',
  )
  expect(isTerminalEventReadError(error)).toBe(true)
  // Classified by name, so a copy that crossed a module boundary still ends the command.
  const renamed = Object.assign(new Error('copy'), { name: 'ReducerValueIncompatibilityError' })
  expect(isTerminalEventReadError(renamed)).toBe(true)
  expect(isTerminalEventReadError(new TypeError('fetch failed'))).toBe(false)
  expect(error.message).toStartWith(
    'incompatible reducer repositoryReadFacts: client version 51, server version 54; invalid finished value',
  )
  expect(error.message).toContain('upgrade the service first')
})

import { expect, test } from 'bun:test'
import { EVENT_TYPES } from '../events/payloads'
import { reduceBuildDigest, type DigestEvent } from './digest'
import { isReadinessFact } from './readiness'

test('the readiness fact list matches the digest for every catalog type', () => {
  for (const type of EVENT_TYPES) {
    const digest = reduceBuildDigest([{ type, seq: 1, ts: '2026-12-03T00:00:00Z' } as DigestEvent])
    expect(digest.readinessChangeSeq !== undefined).toBe(isReadinessFact(type))
  }
})

import { describe, expect, test } from 'bun:test'
import { DISPATCH_FACTS_DDL, DISPATCH_FACTS_TRIGGER_VERSION } from '../store/local/wake-index'
import {
  isWakeBuildEventType,
  isWakeRepositoryEventType,
  QUIET_BUILD_EVENT_TYPES,
  WAKE_REPOSITORY_EVENT_TYPES,
} from './wake'

describe('wake classification', () => {
  test('the quiet build types are exactly the visit bookkeeping types', () => {
    expect(QUIET_BUILD_EVENT_TYPES.toSorted()).toEqual([
      'build.janitor-attempt-failed',
      'build.janitor-escalated',
      'build.janitor-failing',
      'build.janitor-recovered',
      'node.poll-checked',
      'observation.recorded',
      'target.distance',
    ])
    expect(isWakeBuildEventType('session.ended')).toBe(true)
    expect(isWakeBuildEventType('session.suspended')).toBe(true)
    expect(isWakeBuildEventType('forge.signaled')).toBe(true)
    expect(isWakeBuildEventType('future.fixture.control')).toBe(true)
  })

  test('only the listed repository types wake; unknown repository types are quiet', () => {
    expect(WAKE_REPOSITORY_EVENT_TYPES.toSorted()).toEqual([
      'account.credentials-recovered',
      'dispatcher.auto-merge-default-set',
      'dispatcher.config-reloaded',
      'dispatcher.forge-recovered',
      'dispatcher.handoff-completed',
      'dispatcher.intake-set',
      'dispatcher.kernel-git-recovered',
      'dispatcher.open-pr-backpressure-cleared',
      'dispatcher.pause-set',
      'dispatcher.rollback-hold-cleared',
      'dispatcher.runtime-rolled-back',
      'dispatcher.ticket-source-recovered',
    ])
    expect(isWakeRepositoryEventType('dispatcher.tick-completed')).toBe(false)
    expect(isWakeRepositoryEventType('future.fixture.control')).toBe(false)
    expect(isWakeRepositoryEventType('forge.webhook-received')).toBe(false)
  })

  test('the generated SQLite trigger text is pinned to its trigger version', () => {
    // The triggers are generated from these lists. A file that already has
    // triggers at this version keeps them, so changing a list or a trigger
    // without bumping DISPATCH_FACTS_TRIGGER_VERSION would leave existing
    // stores on the old triggers. Bump the constant, then update this pin.
    const digest = new Bun.CryptoHasher('sha256').update(DISPATCH_FACTS_DDL).digest('hex')
    expect({ version: DISPATCH_FACTS_TRIGGER_VERSION, digest }).toEqual({
      version: 4,
      digest: 'cd2fb1843f8caa6f3178a2cc1f7e75442ac09140eb76137ae1789337ca4c6d62',
    })
  })
})

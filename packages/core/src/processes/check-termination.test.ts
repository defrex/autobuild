import { describe, expect, test } from 'bun:test'
import { describeCheckTermination, signalFromExitStatus } from './check-termination'

describe('signalFromExitStatus', () => {
  test('maps 128+N exit statuses to signal names', () => {
    expect(signalFromExitStatus(143)).toBe('SIGTERM')
    expect(signalFromExitStatus(137)).toBe('SIGKILL')
    expect(signalFromExitStatus(130)).toBe('SIGINT')
  })

  test('ignores ordinary exit statuses', () => {
    for (const code of [0, 1, 128, 255]) expect(signalFromExitStatus(code)).toBeUndefined()
  })
})

describe('describeCheckTermination', () => {
  test('distinguishes an external kill from the runner shutdown', () => {
    const external = describeCheckTermination(143, false)
    const shutdown = describeCheckTermination(143, true)
    expect(external?.metadata).toEqual({ signal: 'SIGTERM', runnerShutdown: false })
    expect(shutdown?.metadata).toEqual({ signal: 'SIGTERM', runnerShutdown: true })
    expect(external?.line).toContain('another process sent the signal')
    expect(shutdown?.line).toContain('not counted')
  })

  test('says nothing for a non-signal exit', () => {
    expect(describeCheckTermination(1, false)).toBeUndefined()
    expect(describeCheckTermination(1, true)).toBeUndefined()
  })
})

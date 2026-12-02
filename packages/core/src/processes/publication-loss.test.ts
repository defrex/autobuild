import { describe, expect, test } from 'bun:test'
import { mergedHeadCovers } from './publication-loss'

/** A → B (PR head); S is a squash landing on the base, M a merge landing over B. */
const parents: Record<string, string[]> = { B: ['A'], A: ['base'], S: ['base'], M: ['base', 'B'] }
const ancestry = async (ancestor: string, descendant: string): Promise<boolean> => {
  const pending = [descendant]
  while (pending.length) {
    const sha = pending.pop()!
    if (sha === ancestor) return true
    if (parents[sha] === undefined && sha !== 'base') throw new Error(`unknown ${sha}`)
    pending.push(...(parents[sha] ?? []))
  }
  return false
}

describe('mergedHeadCovers', () => {
  test('equal to a merged head is covered without an ancestry proof', async () => {
    const never = async () => {
      throw new Error('not called')
    }
    expect(await mergedHeadCovers('B', ['B', 'S'], never)).toBe(true)
    expect(await mergedHeadCovers('S', [undefined, 'S'])).toBe(true)
  })

  test('below the PR head of a squash landing, or below a merge landing, is covered', async () => {
    expect(await mergedHeadCovers('A', ['B', 'S'], ancestry)).toBe(true)
    expect(await mergedHeadCovers('A', [undefined, 'M'], ancestry)).toBe(true)
  })

  test('no capability, a throwing proof or no descendant head is not covered', async () => {
    expect(await mergedHeadCovers('A', ['B', 'S'])).toBe(false)
    expect(await mergedHeadCovers('A', ['unknown'], ancestry)).toBe(false)
    expect(await mergedHeadCovers('X', ['B', 'S'], ancestry)).toBe(false)
    expect(await mergedHeadCovers('A', [undefined, 'S'], ancestry)).toBe(false)
  })
})

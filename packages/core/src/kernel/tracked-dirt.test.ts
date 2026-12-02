import { describe, expect, test } from 'bun:test'
import {
  classifyTrackedDirt,
  dirtyWorktreeGuidance,
  dirtyWorktreeQuestion,
  formatPathList,
  mergePatches,
  parsePorcelainZ,
} from './tracked-dirt'

describe('tracked dirt', () => {
  test('porcelain -z parsing keeps both sides of a rename and paths with spaces', () => {
    expect(
      parsePorcelainZ(' M src/a b.ts\0R  new.ts\0old.ts\0D  gone.ts\0 M src/a b.ts\0'),
    ).toEqual(['gone.ts', 'new.ts', 'old.ts', 'src/a b.ts'])
    expect(parsePorcelainZ('')).toEqual([])
  })

  test('classification splits declared generated paths from undeclared ones', () => {
    const declarations = [
      { paths: ['convex/_generated/**'], command: 'gen' },
      { paths: ['gen.txt', 'convex/_generated/api.d.ts'], command: 'other' },
    ]
    expect(
      classifyTrackedDirt(['convex/_generated/api.d.ts', 'gen.txt', 'src/a.ts'], declarations),
    ).toEqual({ generated: ['convex/_generated/api.d.ts', 'gen.txt'], undeclared: ['src/a.ts'] })
    expect(classifyTrackedDirt(['gen.txt'], [])).toEqual({ generated: [], undeclared: ['gen.txt'] })
  })

  test('path lists are bounded', () => {
    const paths = Array.from({ length: 23 }, (_, i) => `f${i}`)
    expect(formatPathList(paths)).toEndWith('f19 (+3 more)')
    expect(formatPathList(['a', 'b'])).toBe('a, b')
  })

  test('the question names the origin and the paths', () => {
    expect(
      dirtyWorktreeQuestion({ origin: 'setup', command: 'bun install', paths: ['src/a.ts'] }),
    ).toContain(
      '[commands].setup "bun install" modified tracked files outside [[generated]]: src/a.ts',
    )
    expect(dirtyWorktreeQuestion({ origin: 'restack', paths: ['src/a.ts'] })).toStartWith(
      'restack preparation found uncommitted tracked changes outside [[generated]]: src/a.ts',
    )
  })

  test('guidance carries the answer and, when set aside, the artifact', () => {
    const plain = dirtyWorktreeGuidance({ question: 'Q' })
    expect(plain).toContain('Operator answer: retry.')
    expect(plain).toContain('still in the worktree')
    const aside = dirtyWorktreeGuidance({
      question: 'Q',
      answer: 'keep',
      setAside: 'dirty-worktree-e',
    })
    expect(aside).toContain('Operator answer: keep')
    expect(aside).toContain('git apply --binary --3way .ab/dirty-worktree-e.patch')
  })
  test('a later capture replaces its files and keeps files only the earlier one held', () => {
    const file = (path: string, line: string) =>
      `diff --git a/${path} b/${path}\nindex 1..2 100644\n--- a/${path}\n+++ b/${path}\n@@ -1 +1 @@\n-0\n+${line}\n`
    expect(mergePatches(file('a', 'first') + file('b', 'kept'), file('a', 'second'))).toBe(
      file('a', 'second') + file('b', 'kept'),
    )
    expect(mergePatches('', file('a', 'x'))).toBe(file('a', 'x'))
  })
})

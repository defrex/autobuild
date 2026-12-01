import { expect, test } from 'bun:test'
import { formatExecutionExit, parseExecutionExit } from './execution-exit-marker'

test('an exit record parses only for its own instance and an integer code', () => {
  expect(parseExecutionExit(formatExecutionExit('i-1', 0), 'i-1')).toBe(0)
  expect(parseExecutionExit(formatExecutionExit('i-1', 3), 'i-1')).toBe(3)
  expect(parseExecutionExit(formatExecutionExit('i-1', 0), 'i-2')).toBeNull()
  expect(parseExecutionExit('{"instance":"i-1"', 'i-1')).toBeNull()
  expect(parseExecutionExit('{"instance":"i-1","exitCode":1.5}', 'i-1')).toBeNull()
  expect(parseExecutionExit('null', 'i-1')).toBeNull()
})

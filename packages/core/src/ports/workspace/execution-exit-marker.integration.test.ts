import { expect, test } from 'bun:test'
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { parseExecutionExit, writeExecutionExitSync } from './execution-exit-marker'

test('the runner exit record creates its directory and never throws', async () => {
  const root = await mkdtemp(join(tmpdir(), 'ab-exit-marker-'))
  try {
    const path = join(root, 'nested', 'executions', 'i-1.json')
    writeExecutionExitSync(path, 'i-1', 0)
    expect(parseExecutionExit(await readFile(path, 'utf8'), 'i-1')).toBe(0)

    // A file where a directory should be makes the write impossible.
    const blocker = join(root, 'blocker')
    await writeFile(blocker, '')
    expect(() => writeExecutionExitSync(join(blocker, 'x.json'), 'i-1', 0)).not.toThrow()
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

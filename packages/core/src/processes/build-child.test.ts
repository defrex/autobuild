import { expect, test } from 'bun:test'
import { currentStoreCaller } from '../store/caller-attribution'
import { runBuildChild } from './build-child'

test('a build child attributes its hosted requests to its build', async () => {
  let caller: unknown
  const opened = runBuildChild(
    { slug: 'my-build', storeRef: 'https://store.test', instance: 'inst-1', workspaceRef: 'w' },
    {},
    () => {
      caller = currentStoreCaller()
      throw new Error('captured')
    },
  )
  await expect(opened).rejects.toThrow('captured')
  expect(caller).toEqual({
    kind: 'runner',
    runner: 'build',
    build: 'my-build',
    execution: 'inst-1',
  })
})

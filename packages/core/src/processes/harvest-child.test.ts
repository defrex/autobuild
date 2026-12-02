import { expect, test } from 'bun:test'
import { resolve } from 'node:path'
import { guestTicketSourceArgs, runHarvestChild } from './harvest-child'
import { currentStoreCaller } from '../store/caller-attribution'

test('a local-path store ref selects the resolved store ref as the guest local state root', () => {
  const workspace = '/synthetic/checkout'
  const args = guestTicketSourceArgs(
    {
      storeRef: 'state-store',
      repo: '/repo',
      instance: 'host-harvest-i1',
      baseBranch: 'main',
      supervision: { kind: 'environment' },
    },
    workspace,
  )
  expect(args.localStateRoot).toBe(resolve(workspace, 'state-store'))
})

test('a harvest child attributes its hosted requests to its execution', async () => {
  let caller: unknown
  const opened = runHarvestChild(
    {
      storeRef: 'https://store.test',
      repo: '/repo',
      instance: 'host-harvest-i1',
      baseBranch: 'main',
      preparedRun: { run: 'harvest-7' },
      supervision: { kind: 'environment' },
    },
    {},
    () => {
      caller = currentStoreCaller()
      throw new Error('captured')
    },
  )
  await expect(opened).rejects.toThrow('captured')
  expect(caller).toEqual({
    kind: 'runner',
    runner: 'harvest',
    execution: 'host-harvest-i1',
    harvest: 'harvest-7',
  })
})

import { expect, test } from 'bun:test'
import { startHostedStoreServer } from './serve'

const env = {
  AB_STORE_SECRET: 'secret',
  AB_HOST: '127.0.0.1',
  AB_POSTGRES_URL: 'postgres://unused/db',
  AB_BLOB_BACKEND: 's3',
  AB_S3_BUCKET: 'unused',
  AB_S3_REGION: 'unused',
  AB_S3_ACCESS_KEY_ID: 'unused',
  AB_S3_SECRET_ACCESS_KEY: 'unused',
}

test('shutdown lets in-flight requests finish, then closes the service, then the pools', async () => {
  const order: string[] = []
  let release!: () => void
  const gate = new Promise<void>((resolve) => (release = resolve))
  let entered!: () => void
  const handling = new Promise<void>((resolve) => (entered = resolve))
  const server = startHostedStoreServer({
    env,
    port: 0,
    service: {
      fetch: async () => {
        entered()
        await gate
        order.push('response')
        return new Response('done')
      },
      close: async () => {
        order.push('service.close')
      },
    },
    closePools: async () => {
      order.push('closePools')
    },
  })
  const inFlight = fetch(server.url)
  await handling
  const stopped = server.shutdown()
  expect(server.shutdown()).toBe(stopped)
  for (let turn = 0; turn < 20; turn += 1) await Promise.resolve()
  expect(order).toEqual([])

  release()
  const response = await inFlight
  expect(response.status).toBe(200)
  expect(await response.text()).toBe('done')
  await stopped
  expect(order).toEqual(['response', 'service.close', 'closePools'])
  await expect(fetch(server.url)).rejects.toThrow()
})

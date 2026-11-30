import { startHostedStoreServer } from './src/serve'

const server = startHostedStoreServer({ env: process.env })

// Graceful stop: drain in-flight requests, close stores and the shared
// Postgres pools, then exit. A second signal while draining forces exit.
let stopping = false
const stop = () => {
  if (stopping) process.exit(1)
  stopping = true
  server.shutdown().then(
    () => process.exit(0),
    (error: unknown) => {
      console.error('hosted store shutdown failed', error)
      process.exit(1)
    },
  )
}
process.on('SIGTERM', stop)
process.on('SIGINT', stop)

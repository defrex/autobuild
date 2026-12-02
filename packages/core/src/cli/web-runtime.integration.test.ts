import { afterEach, expect, test } from 'bun:test'
import { access, readFile, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { distributionPath } from '../distribution'
import { inheritedGitConfigIsolation } from '../testing/git-config-isolation'
import { temporaryDirectories } from '../testing/temp-directories'

const mkdtemp = temporaryDirectories(afterEach)
const ORIGIN = 'https://github.com/example/web-discovery'

async function checkout(): Promise<{ cwd: string; env: Record<string, string | undefined> }> {
  const cwd = await mkdtemp(join(tmpdir(), 'ab-web-runtime-'))
  const env = { PATH: process.env.PATH, HOME: process.env.HOME, ...inheritedGitConfigIsolation() }
  for (const args of [
    ['init', '-q'],
    ['remote', 'add', 'origin', `${ORIGIN}.git`],
  ]) {
    const git = Bun.spawnSync(['git', ...args], { cwd, env })
    if (git.exitCode !== 0) throw new Error(`git ${args[0]} failed: ${git.stderr.toString()}`)
  }
  return { cwd, env }
}

/** Start `ab web --json` and read its one announcement line. */
async function serve(cwd: string, env: Record<string, string | undefined>) {
  const child = Bun.spawn([process.execPath, distributionPath('bin/ab.ts'), 'web', '--json'], {
    cwd,
    env,
    stdout: 'pipe',
    stderr: 'pipe',
  })
  const reader = child.stdout.getReader()
  const decoder = new TextDecoder()
  let output = ''
  while (!output.includes('\n')) {
    const chunk = await reader.read()
    if (chunk.done) throw new Error(`ab web exited: ${await new Response(child.stderr).text()}`)
    output += decoder.decode(chunk.value, { stream: true })
  }
  reader.releaseLock()
  const { url } = JSON.parse(output.split('\n')[0]!) as { url: string }
  const record = join(cwd, '.autobuild', 'web', `${child.pid}.json`)
  return { child, url, record }
}

function status(cwd: string, env: Record<string, string | undefined>, ...args: string[]) {
  const run = Bun.spawnSync(
    [process.execPath, distributionPath('bin/ab.ts'), 'web', 'status', ...args],
    { cwd, env },
  )
  return { code: run.exitCode, stdout: run.stdout.toString(), stderr: run.stderr.toString() }
}

test('ab web publishes its record, ab web status reads it locally, and a clean stop removes it', async () => {
  const { cwd, env } = await checkout()
  const { child, url, record } = await serve(cwd, env)
  try {
    expect(JSON.parse(await readFile(record, 'utf8'))).toMatchObject({
      url,
      host: '127.0.0.1',
      port: Number(new URL(url).port),
      pid: child.pid,
      launcherPid: null,
      kind: 'web',
      repo: ORIGIN,
    })

    const exited = Bun.spawn(['true'])
    await exited.exited
    const dead = join(cwd, '.autobuild', 'web', `${exited.pid}.json`)
    await writeFile(
      dead,
      JSON.stringify({
        url: 'http://127.0.0.1:1/',
        host: '127.0.0.1',
        port: 1,
        pid: exited.pid,
        launcherPid: null,
        kind: 'dispatch',
        repo: ORIGIN,
        startedAt: new Date().toISOString(),
      }),
    )
    await writeFile(join(cwd, '.autobuild', 'web', '1.json'), '{not json')

    const local = status(cwd, env, '--json')
    expect(local.code).toBe(0)
    const parsed = JSON.parse(local.stdout) as { local: { pid: number }[] }
    expect(parsed).toMatchObject({ repo: ORIGIN, mode: 'local', url, hostedUrl: null })
    expect(parsed.local.map((server) => server.pid)).toEqual([child.pid])
    await expect(access(dead)).rejects.toThrow()

    // A configured hosted store is reported without being contacted.
    await writeFile(join(cwd, 'autobuild.toml'), '[store]\nurl = "https://builds.example.com/"\n')
    const hostedUrl = `https://builds.example.com/?repo=${encodeURIComponent(ORIGIN)}`
    const hosted = status(cwd, env, '--json')
    expect(hosted.code).toBe(0)
    expect(JSON.parse(hosted.stdout)).toMatchObject({
      mode: 'hosted',
      url: hostedUrl,
      hostedUrl,
      local: [{ pid: child.pid, url }],
    })

    const usage = status(cwd, env, '--port', '1')
    expect(usage.code).not.toBe(0)
    expect(usage.stderr).toContain('usage: ab web status [--json] [--store <ref>]')
  } finally {
    child.kill('SIGTERM')
  }
  expect(await child.exited).not.toBe(0)
  expect(child.signalCode).toBe('SIGTERM')
  await expect(access(record)).rejects.toThrow()
})

for (const signal of ['SIGHUP', 'SIGINT'] as const)
  test(`ab web removes its record on ${signal}`, async () => {
    const { cwd, env } = await checkout()
    const { child, record } = await serve(cwd, env)
    await access(record)
    child.kill(signal)
    const code = await child.exited
    if (signal === 'SIGINT') expect(code).toBe(0)
    else expect(child.signalCode).toBe(signal)
    await expect(access(record)).rejects.toThrow()
  })

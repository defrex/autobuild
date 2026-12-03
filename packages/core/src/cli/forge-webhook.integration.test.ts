import { afterEach, expect, test } from 'bun:test'
import { mkdtemp, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { GITHUB_WEBHOOK_EVENTS } from '../forge-signals/github'
import type { Exec } from '../ports/workspace/git-worktree'
import { AUTOBUILD_VERSION, AUTOBUILD_VERSION_HEADER } from '../store/remote/version'
import { runCli } from './main'

const dirs: string[] = []
afterEach(async () => {
  await Promise.all(dirs.splice(0).map((d) => rm(d, { recursive: true, force: true })))
})

test('ab forge webhook asks the key route under AB_TOKEN and falls back to manual setup', async () => {
  const requests: { path: string; headers: Headers; body: unknown }[] = []
  const server = Bun.serve({
    hostname: '127.0.0.1',
    port: 0,
    async fetch(request) {
      requests.push({
        path: new URL(request.url).pathname,
        headers: request.headers,
        body: await request.json(),
      })
      return Response.json({
        version: 1,
        url: `http://127.0.0.1/webhooks/v1/github/${'e'.repeat(32)}`,
        contentType: 'application/json',
        events: [...GITHUB_WEBHOOK_EVENTS],
        generation: 1,
        revealedAt: '2026-12-02T00:00:00.000Z',
        refused: { count: 0 },
        key: 'marker-signing-key',
      })
    },
  })
  try {
    const cwd = await mkdtemp(join(tmpdir(), 'ab-forge-webhook-'))
    dirs.push(cwd)
    const service = `http://127.0.0.1:${server.port}`
    await writeFile(
      join(cwd, 'autobuild.toml'),
      `forge = "local-git"\n[store]\nurl = "${service}"\n[tickets]\nsource = "file"\nreadyState = "Ready"\n`,
    )
    const exec: Exec = async (cmd) =>
      cmd[1] === 'remote'
        ? { exitCode: 0, stdout: 'https://github.com/acme/project', stderr: '' }
        : { exitCode: 1, stdout: '', stderr: '' }
    const out: string[] = []
    const err: string[] = []
    const env = { XDG_CONFIG_HOME: join(cwd, 'user'), AB_TOKEN: 'owner-token' }
    const cli = (processEnv: Record<string, string>) =>
      runCli(['forge', 'webhook'], {
        workspacePath: cwd,
        processEnv,
        exec,
        stdout: (line) => out.push(line),
        stderr: (line) => err.push(line),
      })

    expect(await cli(env), err.join('\n')).toBe(0)
    expect(requests).toHaveLength(1)
    expect(requests[0]!.path).toBe('/webhooks/v1/key')
    expect(requests[0]!.headers.get('authorization')).toBe('Bearer owner-token')
    expect(requests[0]!.headers.get(AUTOBUILD_VERSION_HEADER)).toBe(AUTOBUILD_VERSION)
    expect(requests[0]!.body).toEqual({ version: 1, repo: 'https://github.com/acme/project' })
    expect(out.join('\n')).toContain('forge `local-git` cannot manage webhooks')
    expect(out.join('\n')).toContain('Secret: marker-signing-key (shown once; store it now)')

    expect(await cli({ ...env, AB_BUILD: 'some-build' })).toBe(1)
    expect(err.at(-1)).toContain('unavailable inside build or harvest sessions')
    expect(requests).toHaveLength(1)
  } finally {
    server.stop(true)
  }
})

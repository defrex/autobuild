import { describe, expect, test } from 'bun:test'
import type { Exec } from '../ports/workspace/git-worktree'
import { parseWebCommand, WEB_USAGE } from './web'
import {
  abWebStatus,
  aliveAfterSignalError,
  hostedWebUrl,
  parseWebRuntimeRecord,
  publishWebRuntimeRecord,
  readLiveWebRuntimeRecords,
  WEB_STATUS_USAGE,
  type WebRuntimePort,
  type WebRuntimeRecord,
} from './web-runtime'

function errno(code: string): Error {
  return Object.assign(new Error(code), { code })
}

/** An in-memory filesystem with a liveness set. */
function memoryPort(pid: number, files = new Map<string, string>(), live = new Set<number>()) {
  const ops: string[] = []
  const fail: Partial<Record<'write' | 'remove' | 'rename', Error>> = {}
  const port: WebRuntimePort = {
    pid,
    now: () => new Date('2026-12-02T16:00:00.000Z'),
    mkdir: (dir) => void ops.push(`mkdir ${dir}`),
    write: (path, text) => {
      if (fail.write) throw fail.write
      ops.push(`write ${path}`)
      files.set(path, text)
    },
    rename: (from, to) => {
      if (fail.rename) throw fail.rename
      ops.push(`rename ${from} ${to}`)
      files.set(to, files.get(from)!)
      files.delete(from)
    },
    remove: (path) => {
      if (fail.remove) throw fail.remove
      if (!files.delete(path)) throw errno('ENOENT')
      ops.push(`remove ${path}`)
    },
    list: (dir) => {
      const names = [...files.keys()]
        .filter((path) => path.startsWith(`${dir}/`))
        .map((path) => path.slice(dir.length + 1))
      if (names.length === 0 && ![...ops].some((op) => op === `mkdir ${dir}`)) throw errno('ENOENT')
      return names
    },
    read: (path) => {
      const text = files.get(path)
      if (text === undefined) throw errno('ENOENT')
      return text
    },
    alive: (candidate) => live.has(candidate),
  }
  return { port, files, live, ops, fail }
}

const ROOT = '/repo/.autobuild'
const DIR = `${ROOT}/web`
const fields = {
  url: 'http://127.0.0.1:41234/',
  host: '127.0.0.1',
  port: 41234,
  launcherPid: null,
  kind: 'web' as const,
  repo: 'https://github.com/o/r',
}

function record(over: Partial<WebRuntimeRecord> & { pid: number }): WebRuntimeRecord {
  return { ...fields, startedAt: '2026-12-02T16:00:00.000Z', ...over }
}

describe('publishWebRuntimeRecord', () => {
  test('writes a temporary file, renames it to <pid>.json, and removes only its own file', () => {
    const io = memoryPort(12)
    const err: string[] = []
    io.files.set(`${DIR}/34.json`, 'dispatch record')
    const handle = publishWebRuntimeRecord({
      localStateRoot: ROOT,
      fields,
      command: 'ab web',
      stderr: (line) => err.push(line),
      port: io.port,
    })
    expect(io.ops[1]).toMatch(/^write \/repo\/\.autobuild\/web\/\.12\.json\..+\.tmp$/)
    expect(io.ops[2]).toMatch(/^rename .+\.tmp \/repo\/\.autobuild\/web\/12\.json$/)
    const written = parseWebRuntimeRecord(io.files.get(`${DIR}/12.json`)!, 12)
    expect(written).toEqual(record({ pid: 12 }))
    expect([...io.files.keys()].sort()).toEqual([`${DIR}/12.json`, `${DIR}/34.json`])

    handle.remove()
    handle.remove()
    expect([...io.files.entries()]).toEqual([[`${DIR}/34.json`, 'dispatch record']])
    expect(err).toEqual([])
  })

  test('a failed write warns once and yields a no-op handle; a failed removal warns', () => {
    const io = memoryPort(12)
    io.fail.rename = new Error('read-only file system')
    const err: string[] = []
    const handle = publishWebRuntimeRecord({
      localStateRoot: ROOT,
      fields,
      command: 'ab web',
      stderr: (line) => err.push(line),
      port: io.port,
    })
    expect(err).toEqual([
      'ab web: web runtime record /repo/.autobuild/web/12.json not written: read-only file system',
    ])
    expect(io.files.size).toBe(0)
    handle.remove()
    expect(err).toHaveLength(1)

    const removing = memoryPort(12)
    const later: string[] = []
    const published = publishWebRuntimeRecord({
      localStateRoot: ROOT,
      fields,
      command: 'ab dispatch',
      stderr: (line) => later.push(line),
      port: removing.port,
    })
    removing.fail.remove = errno('EACCES')
    published.remove()
    published.remove()
    expect(later).toEqual([
      'ab dispatch: web runtime record /repo/.autobuild/web/12.json not removed: EACCES',
    ])
  })
})

describe('readLiveWebRuntimeRecords', () => {
  test('returns [] for a missing directory', () => {
    expect(readLiveWebRuntimeRecords({ localStateRoot: ROOT, port: memoryPort(1).port })).toEqual(
      [],
    )
  })

  test('keeps live valid records sorted, skips invalid ones and prunes dead ones', () => {
    const io = memoryPort(1)
    const put = (name: string, value: unknown) =>
      io.files.set(`${DIR}/${name}`, typeof value === 'string' ? value : JSON.stringify(value))
    const web = record({ pid: 10, kind: 'web', startedAt: '2026-12-02T18:00:00.000Z' })
    const viewer = record({ pid: 11, kind: 'viewer' })
    const older = record({ pid: 12, kind: 'dispatch', startedAt: '2026-12-02T15:00:00.000Z' })
    const newer = record({ pid: 14, kind: 'dispatch', launcherPid: 9 })
    const tie = record({ pid: 13, kind: 'dispatch', launcherPid: 9 })
    for (const r of [web, viewer, older, newer, tie]) {
      put(`${r.pid}.json`, r)
      io.live.add(r.pid)
    }
    put('20.json', record({ pid: 20 }))
    put('21.json', '{not json')
    put('22.json', { ...record({ pid: 22 }), port: '1' })
    put('23.json', record({ pid: 99 }))
    put('.24.json.x.tmp', record({ pid: 24 }))
    for (const pid of [21, 22, 23, 24]) io.live.add(pid)

    expect(readLiveWebRuntimeRecords({ localStateRoot: ROOT, port: io.port })).toEqual([
      tie,
      newer,
      older,
      viewer,
      web,
    ])
    expect(io.files.has(`${DIR}/20.json`)).toBe(false)
    expect(io.files.has(`${DIR}/21.json`)).toBe(true)

    // A prune that fails (permission, concurrent removal) is not an error.
    put('20.json', record({ pid: 20 }))
    io.fail.remove = errno('EPERM')
    expect(readLiveWebRuntimeRecords({ localStateRoot: ROOT, port: io.port })).toHaveLength(5)
  })

  test('only ESRCH proves a process dead', () => {
    expect(aliveAfterSignalError('ESRCH')).toBe(false)
    expect(aliveAfterSignalError('EPERM')).toBe(true)
    expect(aliveAfterSignalError(undefined)).toBe(true)
  })
})

test('hostedWebUrl derives the hosted project route for remote stores only', () => {
  const repo = 'https://github.com/o/r'
  expect(hostedWebUrl('https://h.example/', repo)).toBe(
    'https://h.example/?repo=https%3A%2F%2Fgithub.com%2Fo%2Fr',
  )
  expect(hostedWebUrl('https://h.example/base//', repo)).toBe(
    'https://h.example/base/?repo=https%3A%2F%2Fgithub.com%2Fo%2Fr',
  )
  expect(hostedWebUrl('http://builds.internal/', repo)).toBe(
    'http://builds.internal/?repo=https%3A%2F%2Fgithub.com%2Fo%2Fr',
  )
  expect(hostedWebUrl('/repo/.autobuild', repo)).toBeNull()
})

describe('abWebStatus', () => {
  function gitOnly() {
    const commands: string[] = []
    const exec: Exec = async ([cmd, ...args]) => {
      commands.push(cmd!)
      if (cmd !== 'git') throw new Error(`unexpected ${cmd}`)
      if (args[0] === 'rev-parse')
        return { stdout: '/repo/.git\n/repo/.git\n/repo\n', stderr: '', exitCode: 0 }
      if (args[0] === 'remote')
        return { stdout: 'git@github.com:o/r.git\n', stderr: '', exitCode: 0 }
      return { stdout: '', stderr: '', exitCode: 1 }
    }
    return { exec, commands }
  }

  async function run(storeRef: string, live: WebRuntimeRecord[], json: boolean) {
    const io = memoryPort(1)
    for (const r of live) {
      io.files.set(`/repo/.autobuild/web/${r.pid}.json`, JSON.stringify(r))
      io.live.add(r.pid)
    }
    const { exec, commands } = gitOnly()
    const out: string[] = []
    const status = await abWebStatus({
      targetRepo: '/repo',
      exec,
      env: { AB_STORE: '/elsewhere' },
      storeRef,
      json,
      stdout: (line) => out.push(line),
      port: io.port,
    })
    expect(new Set(commands)).toEqual(new Set(['git']))
    return { status, out }
  }

  const dispatch = record({ pid: 7, kind: 'dispatch', launcherPid: 6 })

  test('hosted mode reports the hosted URL and still lists local servers', async () => {
    const { status, out } = await run('https://h.example', [dispatch], true)
    const hostedUrl = 'https://h.example/?repo=https%3A%2F%2Fgithub.com%2Fo%2Fr'
    expect(JSON.parse(out.join('\n'))).toEqual({
      repo: 'https://github.com/o/r',
      mode: 'hosted',
      url: hostedUrl,
      hostedUrl,
      local: [dispatch],
    })
    expect(Object.keys(status)).toEqual(['repo', 'mode', 'url', 'hostedUrl', 'local'])
  })

  test('local mode reports the first live server, or none', async () => {
    const web = record({ pid: 8 })
    const { out } = await run('/repo/.autobuild', [web, dispatch], false)
    expect(out).toEqual([
      'repository: https://github.com/o/r',
      'mode: local',
      `url: ${dispatch.url}`,
      `local: dispatch ${dispatch.url} pid 7 launcher 6`,
      `local: web ${web.url} pid 8`,
    ])

    const none = await run('/repo/.autobuild', [], true)
    expect(none.status).toMatchObject({ mode: 'local', url: null, hostedUrl: null, local: [] })
    const human = await run('/repo/.autobuild', [], false)
    expect(human.out.slice(2)).toEqual(['url: none', 'local: none'])
  })
})

test('parseWebCommand separates status from serving', () => {
  expect(parseWebCommand(['status', '--json', '--store', 's'])).toEqual({
    command: 'status',
    json: true,
    storeRef: 's',
  })
  expect(() => parseWebCommand(['status', '--port', '1'])).toThrow(
    `unknown flag --port — ${WEB_STATUS_USAGE}`,
  )
  expect(() => parseWebCommand(['status', '--host', 'x'])).toThrow('unknown flag --host')
  expect(() => parseWebCommand(['status', 'extra'])).toThrow(WEB_STATUS_USAGE)
  expect(() => parseWebCommand(['bogus'])).toThrow(WEB_USAGE)
  expect(parseWebCommand(['--port', '80', '--host', '0.0.0.0', '--json'])).toEqual({
    command: 'serve',
    port: 80,
    host: '0.0.0.0',
    json: true,
    storeRef: undefined,
  })
})

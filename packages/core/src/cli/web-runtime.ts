/**
 * Local web UI discovery. Every local web server (`ab web`, checkout-scoped
 * `ab dispatch --web`) publishes `<localStateRoot>/web/<pid>.json` while it
 * serves and removes its own file on a clean stop. `ab web status` reads those
 * records, plus the hosted operator URL derived from the store selection, from
 * local metadata alone: no BuildStore read, no network request.
 */
import {
  mkdirSync,
  readdirSync,
  readFileSync,
  renameSync,
  unlinkSync,
  writeFileSync,
} from 'node:fs'
import { join } from 'node:path'
import { normalizeServiceURL } from '../connection'
import type { Exec } from '../ports/workspace/git-worktree'
import { isRemoteStoreRef, resolveRepoState } from './repo-state'

export const WEB_RUNTIME_DIR = 'web'

export type WebRuntimeKind = 'web' | 'dispatch' | 'viewer'

/** One live local web server, as written to `<localStateRoot>/web/<pid>.json`. */
export interface WebRuntimeRecord {
  url: string
  host: string
  port: number
  /** The process serving HTTP; also the file name. */
  pid: number
  /** A supervised `ab dispatch --web` generation's launcher; otherwise null. */
  launcherPid: number | null
  kind: WebRuntimeKind
  repo: string
  startedAt: string
}

export function webRuntimeDir(localStateRoot: string): string {
  return join(localStateRoot, WEB_RUNTIME_DIR)
}

/** Filesystem and process access, narrow so every rule is testable in memory. */
export interface WebRuntimePort {
  pid: number
  now(): Date
  mkdir(dir: string): void
  write(path: string, text: string): void
  rename(from: string, to: string): void
  remove(path: string): void
  /** File names in `dir`; throws `ENOENT` when it does not exist. */
  list(dir: string): string[]
  read(path: string): string
  alive(pid: number): boolean
}

/** Whether `process.kill(pid, 0)` failing with `code` still means a live
 * process: only `ESRCH` proves it gone, so nothing live is wrongly pruned. */
export function aliveAfterSignalError(code: string | undefined): boolean {
  return code !== 'ESRCH'
}

export function productionWebRuntimePort(): WebRuntimePort {
  return {
    pid: process.pid,
    now: () => new Date(),
    mkdir: (dir) => mkdirSync(dir, { recursive: true }),
    write: (path, text) => writeFileSync(path, text),
    rename: (from, to) => renameSync(from, to),
    remove: (path) => unlinkSync(path),
    list: (dir) => readdirSync(dir),
    read: (path) => readFileSync(path, 'utf8'),
    alive: (pid) => {
      try {
        process.kill(pid, 0)
        return true
      } catch (error) {
        return aliveAfterSignalError((error as NodeJS.ErrnoException).code)
      }
    },
  }
}

const KINDS: readonly WebRuntimeKind[] = ['dispatch', 'viewer', 'web']
const RECORD_NAME = /^(\d+)\.json$/

function positiveInteger(value: unknown): value is number {
  return typeof value === 'number' && Number.isInteger(value) && value > 0
}

/** A record read from `<filePid>.json`, or undefined when it is not one. */
export function parseWebRuntimeRecord(text: string, filePid: number): WebRuntimeRecord | undefined {
  let value: unknown
  try {
    value = JSON.parse(text)
  } catch {
    return undefined
  }
  if (typeof value !== 'object' || value === null || Array.isArray(value)) return undefined
  const r = value as Record<string, unknown>
  if (
    typeof r.url !== 'string' ||
    typeof r.host !== 'string' ||
    typeof r.port !== 'number' ||
    !Number.isInteger(r.port) ||
    r.port < 0 ||
    r.port > 65535 ||
    !positiveInteger(r.pid) ||
    r.pid !== filePid ||
    !(r.launcherPid === null || positiveInteger(r.launcherPid)) ||
    !KINDS.includes(r.kind as WebRuntimeKind) ||
    typeof r.repo !== 'string' ||
    typeof r.startedAt !== 'string' ||
    Number.isNaN(Date.parse(r.startedAt))
  )
    return undefined
  return {
    url: r.url,
    host: r.host,
    port: r.port,
    pid: r.pid,
    launcherPid: r.launcherPid as number | null,
    kind: r.kind as WebRuntimeKind,
    repo: r.repo,
    startedAt: r.startedAt,
  }
}

export interface WebRuntimeHandle {
  /** Remove this process's record. Idempotent and best-effort. */
  remove(): void
}

const NO_RECORD: WebRuntimeHandle = { remove: () => {} }

function message(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

function errorCode(error: unknown): string | undefined {
  return (error as NodeJS.ErrnoException | undefined)?.code
}

/**
 * Atomically write this process's record (a temporary file renamed into
 * place). A failure warns once on stderr and yields a handle that removes
 * nothing: discovery is never a reason to stop serving.
 */
export function publishWebRuntimeRecord(opts: {
  localStateRoot: string
  fields: Omit<WebRuntimeRecord, 'pid' | 'startedAt'>
  /** Names the command in warnings. */
  command: string
  stderr: (line: string) => void
  port?: WebRuntimePort
}): WebRuntimeHandle {
  const io = opts.port ?? productionWebRuntimePort()
  const dir = webRuntimeDir(opts.localStateRoot)
  const path = join(dir, `${io.pid}.json`)
  const record: WebRuntimeRecord = {
    ...opts.fields,
    pid: io.pid,
    startedAt: io.now().toISOString(),
  }
  const temporary = join(dir, `.${io.pid}.json.${Math.random().toString(36).slice(2)}.tmp`)
  try {
    io.mkdir(dir)
    io.write(temporary, `${JSON.stringify(record)}\n`)
    io.rename(temporary, path)
  } catch (error) {
    opts.stderr(`${opts.command}: web runtime record ${path} not written: ${message(error)}`)
    try {
      io.remove(temporary)
    } catch {
      // Best effort: the temporary file may never have been created.
    }
    return NO_RECORD
  }
  let removed = false
  return {
    remove: () => {
      if (removed) return
      removed = true
      try {
        io.remove(path)
      } catch (error) {
        if (errorCode(error) === 'ENOENT') return
        opts.stderr(`${opts.command}: web runtime record ${path} not removed: ${message(error)}`)
      }
    },
  }
}

/**
 * The live local web servers recorded under `localStateRoot`, dispatch first,
 * then viewer, then web; newest first within a kind, then by PID. Malformed
 * files are skipped; a dead PID's file is pruned best-effort.
 */
export function readLiveWebRuntimeRecords(opts: {
  localStateRoot: string
  port?: WebRuntimePort
}): WebRuntimeRecord[] {
  const io = opts.port ?? productionWebRuntimePort()
  const dir = webRuntimeDir(opts.localStateRoot)
  let names: string[]
  try {
    names = io.list(dir)
  } catch {
    return []
  }
  const live: WebRuntimeRecord[] = []
  for (const name of names) {
    const match = RECORD_NAME.exec(name)
    if (match === null) continue
    const filePid = Number(match[1])
    const path = join(dir, name)
    let text: string
    try {
      text = io.read(path)
    } catch {
      continue
    }
    const record = parseWebRuntimeRecord(text, filePid)
    if (record === undefined) continue
    if (io.alive(record.pid)) {
      live.push(record)
      continue
    }
    try {
      io.remove(path)
    } catch {
      // Removed concurrently, or not ours to remove: ignoring it is enough.
    }
  }
  return live.sort(
    (a, b) =>
      KINDS.indexOf(a.kind) - KINDS.indexOf(b.kind) ||
      Date.parse(b.startedAt) - Date.parse(a.startedAt) ||
      a.pid - b.pid,
  )
}

/** The hosted operator web app's project URL for a remote store selection,
 * or null for a local one. A reference the URL validator rejects still gets
 * a best-effort URL: status is read-only and must not fail on it. */
export function hostedWebUrl(storeRef: string, repo: string): string | null {
  if (!isRemoteStoreRef(storeRef)) return null
  let base: string
  try {
    base = normalizeServiceURL(storeRef)
  } catch {
    base = storeRef.replace(/\/+$/, '')
  }
  return `${base}/?repo=${encodeURIComponent(repo)}`
}

export const WEB_STATUS_USAGE = 'usage: ab web status [--json] [--store <ref>]'

export interface WebStatus {
  repo: string
  mode: 'hosted' | 'local'
  url: string | null
  hostedUrl: string | null
  local: WebRuntimeRecord[]
}

/** `ab web status`: Git metadata, config and local files only. */
export async function abWebStatus(opts: {
  targetRepo: string
  exec: Exec
  env: Record<string, string | undefined>
  storeRef?: string
  json: boolean
  stdout: (line: string) => void
  port?: WebRuntimePort
}): Promise<WebStatus> {
  const state = await resolveRepoState({
    targetRepo: opts.targetRepo,
    exec: opts.exec,
    ...(opts.storeRef !== undefined ? { storeRef: opts.storeRef } : {}),
    ...(opts.env.AB_STORE !== undefined ? { envStore: opts.env.AB_STORE } : {}),
  })
  const hostedUrl = hostedWebUrl(state.storeRef, state.repo)
  const local = readLiveWebRuntimeRecords({
    localStateRoot: state.localStateRoot,
    ...(opts.port !== undefined ? { port: opts.port } : {}),
  })
  const mode = hostedUrl !== null ? 'hosted' : 'local'
  const status: WebStatus = {
    repo: state.repo,
    mode,
    url: mode === 'hosted' ? hostedUrl : (local[0]?.url ?? null),
    hostedUrl,
    local,
  }
  if (opts.json) {
    opts.stdout(JSON.stringify(status))
    return status
  }
  opts.stdout(`repository: ${status.repo}`)
  opts.stdout(`mode: ${status.mode}`)
  opts.stdout(`url: ${status.url ?? 'none'}`)
  if (hostedUrl !== null) opts.stdout(`hosted: ${hostedUrl}`)
  if (local.length === 0) opts.stdout('local: none')
  for (const server of local)
    opts.stdout(
      `local: ${server.kind} ${server.url} pid ${server.pid}${
        server.launcherPid !== null ? ` launcher ${server.launcherPid}` : ''
      }`,
    )
  return status
}

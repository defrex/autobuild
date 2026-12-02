/**
 * Caller attribution for hosted store requests.
 *
 * Every hosted store and ticket client sends one optional, bounded
 * `x-autobuild-caller` header naming who made the request: a dispatcher
 * (invocation, run, pass stage), a runner (build or harvest), or an operator
 * client (CLI, MCP, web). The value comes from an ambient scope that process
 * entries establish, so clients need no caller parameter threaded through
 * every store opener.
 *
 * The header is diagnostic only. The server parses it as untrusted input,
 * never uses it for authorization or routing, and treats a missing header as
 * an unattributed request from an older client.
 *
 * This module deliberately imports nothing but `node:async_hooks`, so local
 * import graphs that never reach a hosted store gain nothing from it.
 */
import { AsyncLocalStorage } from 'node:async_hooks'

export const STORE_CALLER_HEADER = 'x-autobuild-caller'
export const STORE_CALLER_VALUE_MAX = 96
export const STORE_CALLER_HEADER_MAX = 512
const STORE_CALLER_PARSE_MAX = 1024

export type StoreCaller =
  | { kind: 'dispatcher'; invocation?: string; run?: string; stage?: string }
  | {
      kind: 'runner'
      runner: 'build' | 'harvest'
      build?: string
      harvest?: string
      execution?: string
      session?: string
      phase?: string
      command?: string
    }
  | { kind: 'operator'; client: 'cli' | 'mcp' | 'web'; command?: string }

/** Allowlisted keys, in wire order. */
const KEYS = [
  'kind',
  'client',
  'runner',
  'invocation',
  'run',
  'stage',
  'build',
  'harvest',
  'execution',
  'session',
  'phase',
  'command',
] as const
const ALLOWED: ReadonlySet<string> = new Set(KEYS)

/** Restricts a value to a log-safe charset and bounds its length. The
 * charset excludes whitespace, quotes, `;` and `=`, so a sanitized value can
 * never break the header format or a JSON log line. */
export function sanitizeCallerValue(value: string): string {
  return value.replace(/[^A-Za-z0-9._:@+/-]/g, '_').slice(0, STORE_CALLER_VALUE_MAX)
}

export function encodeStoreCaller(caller: StoreCaller): string {
  const fields = caller as Record<string, unknown>
  let out = ''
  for (const key of KEYS) {
    const raw = fields[key]
    if (typeof raw !== 'string' || raw === '') continue
    const pair = `${key}=${sanitizeCallerValue(raw)}`
    const next = out === '' ? pair : `${out};${pair}`
    if (next.length > STORE_CALLER_HEADER_MAX) break
    out = next
  }
  return out
}

/** Server-side parse of an untrusted header value. Returns only allowlisted
 * keys with sanitized values, or `null` when nothing usable survives. */
export function parseStoreCaller(raw: string | null | undefined): Record<string, string> | null {
  if (raw == null) return null
  const parsed: Record<string, string> = {}
  let any = false
  for (const part of raw.slice(0, STORE_CALLER_PARSE_MAX).split(';')) {
    const eq = part.indexOf('=')
    if (eq < 0) continue
    const key = part.slice(0, eq).trim()
    if (!ALLOWED.has(key) || Object.hasOwn(parsed, key)) continue
    const value = sanitizeCallerValue(part.slice(eq + 1).trim())
    if (value === '') continue
    parsed[key] = value
    any = true
  }
  return any ? parsed : null
}

const scope = new AsyncLocalStorage<StoreCaller>()

export const currentStoreCaller = (): StoreCaller | undefined => scope.getStore()

export function withStoreCaller<T>(caller: StoreCaller, work: () => T): T {
  return scope.run(caller, work)
}

/** Names the dispatcher pass stage for requests made inside `work`. Outside a
 * dispatcher scope this is a plain call. */
export function withCallerStage<T>(stage: string, work: () => T): T {
  const current = scope.getStore()
  if (current?.kind !== 'dispatcher') return work()
  return scope.run({ ...current, stage }, work)
}

/** Enters a dispatcher run: keeps the hosted invocation id when there is one
 * and clears any setup stage. */
export function withDispatcherRun<T>(run: string, work: () => T): T {
  const current = scope.getStore()
  const invocation = current?.kind === 'dispatcher' ? current.invocation : undefined
  return scope.run({ kind: 'dispatcher', ...(invocation ? { invocation } : {}), run }, work)
}

/** The header to send: the explicit caller when given, else the ambient one,
 * else nothing. */
export function storeCallerHeaders(explicit?: StoreCaller): Record<string, string> {
  const caller = explicit ?? scope.getStore()
  if (!caller) return {}
  const value = encodeStoreCaller(caller)
  return value === '' ? {} : { [STORE_CALLER_HEADER]: value }
}

const nonblank = (value: string | undefined): string | undefined =>
  value != null && value.trim() !== '' ? value : undefined

/** Who a CLI invocation is, from its command and session environment. Only
 * the command name is used, never its arguments. */
export function cliStoreCaller(
  argv: readonly string[],
  env: Readonly<Record<string, string | undefined>>,
): StoreCaller {
  const command = argv[0]
  if (command === 'dispatch') {
    return argv.includes('--viewer')
      ? { kind: 'operator', client: 'cli', command: 'dispatch-viewer' }
      : { kind: 'dispatcher' }
  }
  const session = nonblank(env.AB_SESSION)
  const phase = nonblank(env.AB_PHASE)
  const build = nonblank(env.AB_BUILD)
  if (build) {
    return {
      kind: 'runner',
      runner: 'build',
      build,
      ...(session ? { session } : {}),
      ...(phase ? { phase } : {}),
      ...(command ? { command } : {}),
    }
  }
  const harvest = nonblank(env.AB_HARVEST)
  if (harvest) {
    return {
      kind: 'runner',
      runner: 'harvest',
      harvest,
      ...(session ? { session } : {}),
      ...(phase ? { phase } : {}),
      ...(command ? { command } : {}),
    }
  }
  if (command === 'mcp') return { kind: 'operator', client: 'mcp', command: 'mcp' }
  return { kind: 'operator', client: 'cli', ...(command ? { command } : {}) }
}

import {
  parseStoreCaller,
  sanitizeCallerValue,
  STORE_CALLER_HEADER,
} from '@defrex/autobuild/remote-store'
import type { MachinePrincipal } from './machine-auth'

/** The tag every structured request line carries, for filtering and drains. */
export const STORE_REQUEST_LOG_TYPE = 'autobuild.store-request'

/** What a request log may say about an authenticated principal: its kind
 * and opaque identifiers. Never a user identity, a token or a credential's
 * creator. */
export type PrincipalLogFields =
  | { kind: 'project'; purpose: string; credential: string }
  | { kind: 'delegated'; delegation: { kind: string; id: string } }
  | { kind: 'ticket-grant'; grant: string }
  | { kind: 'internal'; via?: { kind: string; client?: string } }
  | { kind: 'admin' }

export function principalLogFields(
  principal: MachinePrincipal | undefined,
): PrincipalLogFields | null {
  switch (principal?.kind) {
    case undefined:
      return null
    case 'project':
      return {
        kind: 'project',
        purpose: principal.credential.purpose,
        credential: principal.credential.id,
      }
    case 'delegated':
      return {
        kind: 'delegated',
        delegation: {
          kind: principal.delegation.kind,
          id: sanitizeCallerValue(principal.delegation.id),
        },
      }
    case 'ticket-grant':
      return { kind: 'ticket-grant', grant: principal.grant.kind }
    case 'internal': {
      const via = principal.via
      if (via === undefined) return { kind: 'internal' }
      return {
        kind: 'internal',
        via:
          via.kind === 'mcp'
            ? { kind: 'mcp', client: sanitizeCallerValue(via.client) }
            : { kind: via.kind },
      }
    }
    case 'admin':
      return { kind: 'admin' }
  }
}

/** The caller a request names for itself: untrusted, parsed and bounded. */
export const requestCaller = (req: Request): Record<string, string> | null =>
  parseStoreCaller(req.headers.get(STORE_CALLER_HEADER))

/** One structured line per request. Only the method, path (never the query),
 * backend, status, duration, the parsed caller and the principal summary
 * appear; no other header and no body. */
export function storeRequestLine(fields: {
  method: string
  path: string
  backend: string | null
  status: number
  ms: number
  caller: Record<string, string> | null
  principal: PrincipalLogFields | null
}): string {
  return JSON.stringify({
    type: STORE_REQUEST_LOG_TYPE,
    method: fields.method,
    path: fields.path,
    backend: fields.backend,
    status: fields.status,
    ms: Math.round(fields.ms),
    caller: fields.caller,
    principal: fields.principal,
  })
}

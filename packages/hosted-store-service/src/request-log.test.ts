import { expect, test } from 'bun:test'
import type { MachinePrincipal } from './machine-auth'
import { principalLogFields } from './request-log'

test('principal summaries carry kinds and opaque ids, never users or tokens', () => {
  const repo = 'https://github.com/acme/a'
  const user = 'person@example.test'
  const principals: [MachinePrincipal, unknown][] = [
    [
      {
        kind: 'delegated',
        repo,
        user,
        delegation: { repo, kind: 'build-runner', id: 'slug-1', anchor: 3, session: 's' },
      },
      { kind: 'delegated', delegation: { kind: 'build-runner', id: 'slug-1' } },
    ],
    [
      {
        kind: 'ticket-grant',
        repo,
        user: 'ticket-grant',
        grant: {
          id: 'g',
          repo,
          execution: 'e',
          kind: 'phase',
          parent: null,
          expiresAt: 'x',
        },
      },
      { kind: 'ticket-grant', grant: 'phase' },
    ],
    [
      { kind: 'internal', repo, user, via: { kind: 'mcp', client: 'Claude "Desktop"\n' } },
      { kind: 'internal', via: { kind: 'mcp', client: 'Claude__Desktop__' } },
    ],
    [
      { kind: 'internal', repo, user, via: { kind: 'session', id: 'sess-1' } },
      { kind: 'internal', via: { kind: 'session' } },
    ],
    [{ kind: 'admin', user }, { kind: 'admin' }],
  ]
  for (const [principal, fields] of principals) {
    expect(principalLogFields(principal)).toEqual(fields as never)
    expect(JSON.stringify(principalLogFields(principal))).not.toContain(user)
  }
  expect(principalLogFields(undefined)).toBeNull()
})

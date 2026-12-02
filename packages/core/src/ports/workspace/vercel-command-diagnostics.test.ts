import { describe, expect, test } from 'bun:test'
import { classifyInfrastructureFailure } from '../../processes/infrastructure-failure-budget'
import {
  formatSandboxCommandFailure,
  outputTail,
  redactArgv,
  redactSandboxText,
} from './vercel-command-diagnostics'

describe('sandbox command diagnostics (#1399)', () => {
  test('redacts credentials from argv without losing the command shape', () => {
    const argv = redactArgv(
      [
        'git',
        'clone',
        'https://x-access-token:ghp_secret@github.com/acme/app.git',
        '-c',
        'http.extraheader=AUTHORIZATION: basic dXNlcjpwYXNz',
        '--token=tok_value',
        '--password',
        'hunter2',
        'Bearer abc.def',
        'prefix-runtime-secret-suffix',
        'checkout',
      ],
      ['runtime-secret'],
    )
    expect(argv).toEqual([
      'git',
      'clone',
      'https://[REDACTED]@github.com/acme/app.git',
      '-c',
      'http.extraheader=AUTHORIZATION: basic [REDACTED]',
      '--token=[REDACTED]',
      '--password',
      '[REDACTED]',
      'Bearer [REDACTED]',
      'prefix-[REDACTED]-suffix',
      'checkout',
    ])
    expect(redactSandboxText('api_key=k1 Authorization: Bearer t1 user=me')).toBe(
      'api_key=[REDACTED] Authorization: Bearer [REDACTED] user=me',
    )
  })

  test('redacts credentials inside an sh -c command string, quoted values whole', () => {
    const message = formatSandboxCommandFailure({
      cmd: 'sh',
      args: [
        '-c',
        `installer --password hunter2 --github-token=abc123 --api-key 'k e y' && curl -H "Authorization: Bearer t0k" https://x.test && export DB_PASSWORD="hello world" && login --secret "two words"`,
      ],
      outcome: { kind: 'exit', code: 1 },
    })
    for (const leaked of ['hunter2', 'abc123', 'k e y', 't0k', 'hello', 'world', 'two words'])
      expect(message).not.toContain(leaked)
    expect(message).toContain(
      `argv: sh -c "installer --password [REDACTED] --github-token=[REDACTED] --api-key [REDACTED] && curl -H \\"Authorization: Bearer [REDACTED]\\" https://x.test && export DB_PASSWORD=[REDACTED] && login --secret [REDACTED]"`,
    )
    expect(redactSandboxText(`password='a b' user=me --author Ada`)).toBe(
      'password=[REDACTED] user=me --author Ada',
    )
  })

  test('keeps the last lines of output within both bounds', () => {
    const lines = Array.from({ length: 30 }, (_, index) => `line ${index + 1}`).join('\n')
    expect(outputTail(lines)).toBe(
      [
        '…(10 earlier lines omitted)',
        ...Array.from({ length: 20 }, (_, i) => `line ${i + 11}`),
      ].join('\n'),
    )
    expect(outputTail(`${'a'.repeat(50)}END`, { maxChars: 10 })).toBe(`…${'a'.repeat(7)}END`)
    expect(outputTail('  \n\t')).toBe('(empty)')
  })

  test('an exit failure keeps the grep-able header and shows tails', () => {
    const message = formatSandboxCommandFailure({
      cmd: 'git',
      args: ['checkout', '-B', 'ab/build', 'b'.repeat(40)],
      cwd: '/vercel/sandbox/workspace',
      stage: 'checkout',
      outcome: { kind: 'exit', code: 128 },
      stderr: 'fatal: reference is not a tree\n',
      stdout: '',
    })
    expect(message.split('\n')).toEqual([
      'sandbox command git exited 128',
      'stage: checkout',
      `argv: git checkout -B ab/build ${'b'.repeat(40)}`,
      'cwd: /vercel/sandbox/workspace',
      'stderr (tail):',
      'fatal: reference is not a tree',
      'stdout (tail):',
      '(empty)',
    ])
  })

  test('a timeout names the stage and elapsed time and classifies as a timeout', () => {
    const message = formatSandboxCommandFailure({
      cmd: 'sh',
      args: ['-c', 'apt-get update'],
      stage: 'system provisioning step browser-deps',
      outcome: { kind: 'timeout', timeoutMs: 600_000, elapsedMs: 600_400 },
      outputUnavailable: 'the command did not report back before the host backstop',
    })
    expect(message).toStartWith(
      'sandbox command sh exceeded its 600s provisioning timeout after 600s',
    )
    expect(message).toContain('stage: system provisioning step browser-deps')
    expect(message).toContain('argv: sh -c "apt-get update"')
    expect(message).toContain('output: unavailable (the command did not report back')
    expect(classifyInfrastructureFailure(message, true)).toBe('timeout')
  })

  test('missing status and request errors have their own headers; secrets never leak', () => {
    expect(
      formatSandboxCommandFailure({ cmd: 'touch', outcome: { kind: 'no-status' } }).split('\n')[0],
    ).toBe('sandbox command touch did not return an exit status')
    const message = formatSandboxCommandFailure({
      cmd: 'sh',
      args: ['-c', 'install runtime-secret'],
      secrets: ['runtime-secret'],
      outcome: { kind: 'error', message: 'socket closed for runtime-secret' },
      stderr: 'token runtime-secret rejected',
      stdout: 'password=hunter2',
    })
    expect(message.split('\n')[0]).toBe('sandbox command sh failed: socket closed for [REDACTED]')
    expect(message).not.toContain('runtime-secret')
    expect(message).not.toContain('hunter2')
  })
})

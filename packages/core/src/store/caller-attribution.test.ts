import { describe, expect, test } from 'bun:test'
import {
  STORE_CALLER_HEADER,
  STORE_CALLER_HEADER_MAX,
  STORE_CALLER_VALUE_MAX,
  type StoreCaller,
  cliStoreCaller,
  currentStoreCaller,
  encodeStoreCaller,
  parseStoreCaller,
  storeCallerHeaders,
  withCallerStage,
  withDispatcherRun,
  withStoreCaller,
} from './caller-attribution'

describe('caller codec', () => {
  test('each caller kind round-trips through the server parse', () => {
    const callers: StoreCaller[] = [
      { kind: 'dispatcher', invocation: 'inv_1', run: 'host-dispatch-a', stage: 'janitor' },
      {
        kind: 'runner',
        runner: 'build',
        build: 'my-slug',
        execution: 'inst-1',
        session: 's1',
        phase: 'implement',
        command: 'done',
      },
      { kind: 'runner', runner: 'harvest', harvest: 'harvest-1', execution: 'inst-2' },
      { kind: 'operator', client: 'mcp' },
    ]
    for (const caller of callers) {
      expect(parseStoreCaller(encodeStoreCaller(caller))).toEqual({ ...caller } as Record<
        string,
        string
      >)
    }
  })

  test('hostile values come out charset-clean and bounded', () => {
    const hostile = `a b"c\n;d=eé${'x'.repeat(10_000)}`
    const encoded = encodeStoreCaller({ kind: 'operator', client: 'cli', command: hostile })
    expect(encoded.length).toBeLessThanOrEqual(STORE_CALLER_HEADER_MAX)
    const parsed = parseStoreCaller(encoded)!
    expect(parsed.command).toMatch(/^[A-Za-z0-9._:@+/-]+$/)
    expect(parsed.command!.startsWith('a_b_c__d_e_')).toBe(true)
    expect(parsed.command).toHaveLength(STORE_CALLER_VALUE_MAX)
  })

  test('the encoded header drops whole trailing pairs past its bound', () => {
    const long = 'v'.repeat(500)
    const encoded = encodeStoreCaller({
      kind: 'runner',
      runner: 'build',
      build: long,
      harvest: long,
      execution: long,
      session: long,
      phase: long,
      command: long,
    })
    expect(encoded.length).toBeLessThanOrEqual(STORE_CALLER_HEADER_MAX)
    for (const pair of encoded.split(';')) expect(pair).toMatch(/^[a-z]+=[^;=]+$/)
    expect(parseStoreCaller(encoded)?.kind).toBe('runner')
  })

  test('the parse keeps allowlisted keys only, first wins, within 1024 characters', () => {
    expect(parseStoreCaller('kind=runner;evil=1;kind=operator; stage = sweep ')).toEqual({
      kind: 'runner',
      stage: 'sweep',
    })
    expect(parseStoreCaller(`kind=x;${'a'.repeat(2000)};stage=late`)).toEqual({ kind: 'x' })
    for (const raw of [null, undefined, '', '   ', 'garbage', 'evil=1;=2', 'kind='])
      expect(parseStoreCaller(raw)).toBeNull()
  })
})

describe('ambient caller scope', () => {
  test('stage applies only to dispatchers; a run keeps the invocation and clears the stage', () => {
    withStoreCaller({ kind: 'operator', client: 'cli' }, () =>
      withCallerStage('sweep', () =>
        expect(currentStoreCaller()).toEqual({ kind: 'operator', client: 'cli' }),
      ),
    )
    withStoreCaller({ kind: 'dispatcher', invocation: 'inv_1', stage: 'setup' }, () => {
      withDispatcherRun('r1', () => {
        expect(currentStoreCaller()).toEqual({ kind: 'dispatcher', invocation: 'inv_1', run: 'r1' })
        withCallerStage('janitor', () =>
          expect(storeCallerHeaders()).toEqual({
            [STORE_CALLER_HEADER]: 'kind=dispatcher;invocation=inv_1;run=r1;stage=janitor',
          }),
        )
        expect(currentStoreCaller()).toEqual({ kind: 'dispatcher', invocation: 'inv_1', run: 'r1' })
      })
    })
    expect(currentStoreCaller()).toBeUndefined()
    expect(storeCallerHeaders()).toEqual({})
  })

  test('concurrent scopes stay isolated across awaits', async () => {
    const seen = await Promise.all(
      ['a', 'b'].map((stage) =>
        withStoreCaller({ kind: 'dispatcher' }, () =>
          withCallerStage(stage, async () => {
            await Promise.resolve()
            return (currentStoreCaller() as { stage?: string }).stage
          }),
        ),
      ),
    )
    expect(seen).toEqual(['a', 'b'])
  })
})

describe('cliStoreCaller', () => {
  test('names the CLI caller from the command and session env, never arguments', () => {
    const env = { AB_TOKEN: 'secret', HOME: '/home/x' }
    expect(cliStoreCaller(['dispatch', '--once'], env)).toEqual({ kind: 'dispatcher' })
    expect(cliStoreCaller(['dispatch', '--viewer'], env)).toEqual({
      kind: 'operator',
      client: 'cli',
      command: 'dispatch-viewer',
    })
    expect(
      cliStoreCaller(['done', '--notes', 'n.md'], {
        ...env,
        AB_BUILD: 'slug',
        AB_SESSION: 's1',
        AB_PHASE: 'implement',
      }),
    ).toEqual({
      kind: 'runner',
      runner: 'build',
      build: 'slug',
      session: 's1',
      phase: 'implement',
      command: 'done',
    })
    expect(cliStoreCaller(['context'], { ...env, AB_BUILD: ' ', AB_HARVEST: 'h1' })).toEqual({
      kind: 'runner',
      runner: 'harvest',
      harvest: 'h1',
      command: 'context',
    })
    expect(cliStoreCaller(['mcp'], env)).toEqual({
      kind: 'operator',
      client: 'mcp',
      command: 'mcp',
    })
    const plain = cliStoreCaller(['watch', 'secret-arg'], env)
    expect(plain).toEqual({ kind: 'operator', client: 'cli', command: 'watch' })
    expect(encodeStoreCaller(plain)).not.toContain('secret')
  })
})

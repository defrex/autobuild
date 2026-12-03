import { describe, expect, test } from 'bun:test'
import { parse as parseToml, stringify as stringifyToml } from 'smol-toml'
import { ConfigError, parseConfig } from './load'
import {
  BUILTIN_WORKSPACE_PROVIDER_CONFIG,
  TOP_LEVEL_SCALARS,
  vercelSandboxConfigSchema,
  orchestratorEnabled,
  type WorkspaceProviderConfigDeclaration,
} from './schema'

const READY = '[tickets]\nsource = "file"\nreadyState = "ready"\n'

const COMPLETE_EXAMPLE = `baseBranch = "main"
capacity = 3
forge = "gitlab"
plugins = ["./plugins/local.ts", "@acme/autobuild-plugin"]

[workspace]
provider = "container"

[workspace.config]
image = "bun:latest"
writable = true

[pr.imageHost]
provider = "github-release"
repository = "owner/public-review-assets"
releaseId = 123456

[commands]
setup = "bun install"
lint = "bun lint"
typecheck = "bun tsc --noEmit"
test = "bun test"
publish = "bun run publish"

[verify]
steps = ["types", "unit", "e2e"]

[verify.types]
kind = "check"
command = "typecheck"

[verify.unit]
kind = "check"
command = "test"

[verify.e2e]
kind = "agent"
skill = "ab-verify-e2e"
paths = ["web/**", "src/routes/**"]

[finalize]
steps = ["publish", "release-notes"]

[finalize.publish]
kind = "check"
command = "publish"

[finalize.release-notes]
kind = "agent"
skill = "ab-release-notes"

[roles.default]
runtime = "claude"

[roles.code-review]
runtime = "pi"
model = "kimi-k3"
sessionBudgetSeconds = 7200

[policy]
sessionBudgetSeconds = 1800
stallRounds = 3
maxVerifyAttempts = 3
maxSetupAttempts = 3
maxInfrastructureAttempts = 3
maxReconcileAttempts = 3
maxReviewRounds = 4
harvestThreshold = 7
harvestMaxDrift = 9

[tickets]
source = "file"
readyLabels = ["autobuild"]
readyState = "ready"
`

function parseError(toml: string, source?: string): ConfigError {
  try {
    parseConfig(toml, source)
  } catch (error) {
    if (error instanceof ConfigError) return error
    throw error
  }
  throw new Error('expected parseConfig to throw ConfigError')
}

describe('parseConfig — complete flattened surface', () => {
  test('every field merges where expected', () => {
    expect(parseConfig(COMPLETE_EXAMPLE)).toEqual({
      accounts: {},
      upgrade: { automatic: true },
      hooks: {},
      landing: [],
      baseBranch: 'main',
      capacity: 3,
      ticketScanIntervalSeconds: 60,
      forge: 'gitlab',
      plugins: ['./plugins/local.ts', '@acme/autobuild-plugin'],
      workspace: {
        provider: 'container',
        config: { image: 'bun:latest', writable: true },
      },
      pr: {
        imageHost: {
          provider: 'github-release',
          repository: 'owner/public-review-assets',
          releaseId: 123456,
        },
      },
      commands: {
        setup: 'bun install',
        lint: 'bun lint',
        typecheck: 'bun tsc --noEmit',
        test: 'bun test',
        publish: 'bun run publish',
      },
      verify: {
        afterReconcile: true,
        steps: ['types', 'unit', 'e2e'],
        stepConfigs: {
          types: { kind: 'check', command: 'typecheck' },
          unit: { kind: 'check', command: 'test' },
          e2e: {
            kind: 'agent',
            skill: 'ab-verify-e2e',
            paths: ['web/**', 'src/routes/**'],
          },
        },
      },
      finalize: {
        steps: ['publish', 'release-notes'],
        stepConfigs: {
          publish: { kind: 'check', command: 'publish' },
          'release-notes': { kind: 'agent', skill: 'ab-release-notes' },
        },
      },
      roles: {
        default: { runtime: 'claude' },
        'code-review': { runtime: 'pi', model: 'kimi-k3', sessionBudgetSeconds: 7200 },
      },
      profiles: {},
      policy: {
        upgradeDrainSeconds: 900,
        dispatchLeaseTimeoutSeconds: 60,
        dispatchLeaseRenewalSeconds: 20,
        sessionBudgetSeconds: 1800,
        stallRounds: 3,
        maxVerifyAttempts: 3,
        maxDispatchAttempts: 3,
        maxSetupAttempts: 3,
        maxInfrastructureAttempts: 3,
        maxReconcileAttempts: 3,
        maxReviewRounds: 4,
        harvestThreshold: 7,
        harvestMaxDrift: 9,
        janitorFailureAttentionSeconds: 600,
        janitorFailureEscalationSeconds: 3600,
        janitorBackoffMaxSeconds: 300,
        dispatchBackstopSeconds: 3600,
        forgeSafetyPollSeconds: 600,
        nodeIdleAfterSeconds: 600,
        nodeIdlePollSeconds: 120,
        excludeHeldOpenPrs: false,
      },
      tickets: {
        source: 'file',
        readyLabels: ['autobuild'],
        readyState: 'ready',
      },
      orchestrator: {
        sandbox: { idleMinutes: 30, environmentVariables: [] },
      },
    })
  })
})

describe('parseConfig — defaults', () => {
  test('an empty file fails at tickets.readyState — the gate has no default', () => {
    const error = parseError('')
    expect(error.message).toContain('tickets.readyState')
    expect(error.message).toContain('is required')
  })

  test('a minimal valid [tickets] yields every other default', () => {
    expect(parseConfig(READY)).toEqual({
      accounts: {},
      upgrade: { automatic: true },
      hooks: {},
      landing: [],
      baseBranch: 'main',
      capacity: 1,
      ticketScanIntervalSeconds: 60,
      forge: 'github',
      plugins: [],
      workspace: { provider: 'git-worktree', config: {} },
      commands: {},
      verify: { afterReconcile: true, steps: [], stepConfigs: {} },
      finalize: { steps: [], stepConfigs: {} },
      roles: {},
      profiles: {},
      policy: {
        upgradeDrainSeconds: 900,
        dispatchLeaseTimeoutSeconds: 60,
        dispatchLeaseRenewalSeconds: 20,
        sessionBudgetSeconds: 3600,
        stallRounds: 3,
        maxVerifyAttempts: 3,
        maxDispatchAttempts: 3,
        maxSetupAttempts: 3,
        maxInfrastructureAttempts: 3,
        maxReconcileAttempts: 3,
        maxReviewRounds: 6,
        harvestThreshold: 5,
        harvestMaxDrift: 3,
        janitorFailureAttentionSeconds: 600,
        janitorFailureEscalationSeconds: 3600,
        janitorBackoffMaxSeconds: 300,
        dispatchBackstopSeconds: 3600,
        forgeSafetyPollSeconds: 600,
        nodeIdleAfterSeconds: 600,
        nodeIdlePollSeconds: 120,
        excludeHeldOpenPrs: false,
      },
      tickets: { source: 'file', readyState: 'ready' },
      orchestrator: {
        sandbox: { idleMinutes: 30, environmentVariables: [] },
      },
    })
  })

  test('workspace defaults to git-worktree and preserves plugin-owned nested config', () => {
    expect(parseConfig(READY).workspace).toEqual({
      provider: 'git-worktree',
      config: {},
    })
    expect(
      parseConfig(
        `[workspace]\nprovider = "container"\n[workspace.config]\nimage = "bun:latest"\nlimits = { cpu = 2 }\n${READY}`,
      ).workspace,
    ).toEqual({
      provider: 'container',
      config: { image: 'bun:latest', limits: { cpu: 2 } },
    })
  })

  test('workspace envelope is strict and the configless builtin rejects adapter config', () => {
    expect(() => parseConfig(`[workspace]\nprovider = "   "\n${READY}`)).toThrow(
      /workspace\.provider/,
    )
    expect(() =>
      parseConfig(`[workspace]\nprovider = "git-worktree"\nextra = true\n${READY}`),
    ).toThrow(/workspace:.*extra/)
    expect(() => parseConfig(`[workspace.config]\nroot = "elsewhere"\n${READY}`)).toThrow(
      /workspace\.config/,
    )
  })

  // `[workspace.config]` is a plugin-owned pass-through: Autobuild does not
  // interpret these keys, so losing one is undetectable downstream. Everything
  // below drives `parseConfig` rather than a hand-built config object, because
  // a directly constructed map bypasses the exact step that used to lose the
  // entry.
  const pluginWorkspace = (table: string) =>
    parseConfig(`[workspace]\nprovider = "container"\n[workspace.config]\n${table}${READY}`)
      .workspace.config

  for (const key of ['__proto__', 'constructor', 'toString']) {
    test(`a [workspace.config] key named "${key}" reaches the provider intact`, () => {
      const config = pluginWorkspace(`"${key}" = "kept"\nimage = "bun:latest"\n`)
      expect(Object.keys(config)).toContain(key)
      expect(Object.getOwnPropertyDescriptor(config, key)?.value).toBe('kept')
      // The ordinary key alongside it is untouched.
      expect(config.image).toBe('bun:latest')
    })
  }

  test('a parsed workspace config never answers with an inherited member', () => {
    const declared = pluginWorkspace('image = "bun:latest"\n')
    expect(Object.getPrototypeOf(declared)).toBeNull()
    expect(declared.toString).toBeUndefined()
    expect(declared.constructor).toBeUndefined()
    // Including when the table is absent entirely — `prefault` runs the
    // transform, where `default` would hand back a plain `{}`.
    expect(Object.getPrototypeOf(parseConfig(READY).workspace.config)).toBeNull()
  })

  test('a blank [workspace.config] key is plugin-addressable, not an error', () => {
    // Autobuild does not interpret these keys, so it is not Autobuild's place
    // to narrow what a plugin may declare. This is the assertion that fails if
    // this map's `keys: 'any'` policy is ever "tidied" back to the default.
    const config = pluginWorkspace('"" = "addressable"\n')
    expect(config['']).toBe('addressable')
  })

  test('[commands] and [roles] still reject a blank entry name', () => {
    // The new axis is per-map, not a global relaxation: these two name things
    // Autobuild itself must address.
    expect(() => parseConfig(`[commands]\n"" = "echo hi"\n${READY}`)).toThrow(/commands/)
    expect(() => parseConfig(`[roles.""]\nruntime = "claude"\n${READY}`)).toThrow(/roles/)
  })

  test('git-worktree still rejects a [workspace.config] holding only a hazardous key', () => {
    // The regression that matters most: these tables used to parse to an empty
    // map, so the unsupported-table diagnostic never fired. Match the
    // diagnostic itself, not just its path — a blank-key rejection would be
    // reported under `workspace.config` too, and must not pass for it.
    const unsupported = /is not supported by the builtin "git-worktree" provider/
    for (const table of ['"__proto__" = "kept"', '"" = "addressable"']) {
      expect(() => parseConfig(`[workspace.config]\n${table}\n${READY}`)).toThrow(unsupported)
      expect(() =>
        parseConfig(
          `[workspace]\nprovider = "git-worktree"\n[workspace.config]\n${table}\n${READY}`,
        ),
      ).toThrow(unsupported)
    }
  })

  test('an absent or genuinely empty [workspace.config] draws no git-worktree diagnostic', () => {
    for (const source of [
      READY,
      `[workspace]\nprovider = "git-worktree"\n${READY}`,
      `[workspace.config]\n${READY}`,
    ]) {
      expect(Object.keys(parseConfig(source).workspace.config)).toHaveLength(0)
    }
  })

  test('the parse-site refusal fires only for a declaration carrying configRefusalMessage', () => {
    // A provider absent from BUILTIN_WORKSPACE_PROVIDER_CONFIG passes its
    // [workspace.config] through unchanged; only git-worktree — whose
    // declaration carries configRefusalMessage — refuses, with its message.
    const passThrough = parseConfig(
      `[workspace]\nprovider = "container"\n[workspace.config]\nimage = "bun:latest"\n${READY}`,
    ).workspace
    expect(passThrough.config).toEqual({ image: 'bun:latest' })
    expect(() =>
      parseConfig(
        `[workspace]\nprovider = "git-worktree"\n[workspace.config]\nimage = "bun:latest"\n${READY}`,
      ),
    ).toThrow(/is not supported by the builtin "git-worktree" provider/)
  })

  test('a builtin declaration with neither configSchema nor configRefusalMessage never refuses at parse time', () => {
    // The shipped table cannot express this case — its only schemaless entry
    // (git-worktree) carries the message — so a temporary declaration is
    // injected. The const is typed ReadonlyMap but is a runtime Map, hence
    // the cast; it is restored in the finally so no other test observes it.
    const table = BUILTIN_WORKSPACE_PROVIDER_CONFIG as unknown as Map<
      string,
      WorkspaceProviderConfigDeclaration
    >
    table.set('schemaless', {})
    try {
      expect(
        parseConfig(
          `[workspace]\nprovider = "schemaless"\n[workspace.config]\nimage = "bun:latest"\n${READY}`,
        ).workspace.config,
      ).toEqual({ image: 'bun:latest' })
    } finally {
      table.delete('schemaless')
    }
  })

  test('every builtin declaration without configSchema carries configRefusalMessage', () => {
    // The WorkspaceProviderConfigDeclaration JSDoc states the rule: a
    // schemaless declaration must carry configRefusalMessage for nonempty
    // [workspace.config] to be refused. The table is host-controlled and
    // plugin-inaccessible, so the pairing can only drift in an Autobuild PR —
    // this pin makes that PR fail here instead of silently passing operator
    // config through.
    for (const [name, declaration] of BUILTIN_WORKSPACE_PROVIDER_CONFIG) {
      if (declaration.configSchema === undefined) {
        expect(
          declaration.configRefusalMessage,
          `builtin workspace provider "${name}" declares neither configSchema nor ` +
            'configRefusalMessage — a schemaless builtin must carry configRefusalMessage ' +
            'to refuse [workspace.config] (see WorkspaceProviderConfigDeclaration)',
        ).toBeTruthy()
      }
    }
  })

  // Complement of the AUT-565 pin above, which covers the NEITHER-key side
  // of the pairing; this covers the BOTH-keys side (AUT-572).
  test('no builtin declaration carries both configSchema and configRefusalMessage', () => {
    // The WorkspaceProviderConfigDeclaration JSDoc states the rule: a builtin
    // declaration carries exactly one of configSchema / configRefusalMessage.
    // `configSchema`'s superRefine in config/schema.ts checks
    // `configRefusalMessage` BEFORE `configSchema`, so a declaration with
    // both keys would take the refusal branch and its schema would silently
    // never apply — dead schema no operator or test would notice. The table
    // is host-controlled and plugin-inaccessible, so the pairing can only
    // drift in an Autobuild PR — this pin makes that PR fail here instead of
    // shipping a builtin whose schema never runs. A future provider that
    // legitimately needs schema-validated shape AND refusal of all nonempty
    // config is a deliberate design decision to record: it requires deciding
    // the superRefine branch ordering explicitly, not adding a second key to
    // the table.
    for (const [name, declaration] of BUILTIN_WORKSPACE_PROVIDER_CONFIG) {
      if (declaration.configSchema !== undefined) {
        expect(
          declaration.configRefusalMessage,
          `builtin workspace provider "${name}" declares both configSchema and ` +
            'configRefusalMessage — the superRefine in config/schema.ts checks ' +
            'configRefusalMessage first, so the refusal branch would win and the ' +
            "declaration's configSchema would silently never apply (dead schema; see " +
            'WorkspaceProviderConfigDeclaration). A provider needing both semantics is a ' +
            'deliberate design decision to record, not a table edit — decide the ' +
            'superRefine ordering explicitly first',
        ).toBeUndefined()
      }
    }
  })

  test('vercel-sandbox accepts only universal managed-image names, tags, and digests', () => {
    const imageConfig = (image: string) =>
      parseConfig(
        `[workspace]\nprovider = "vercel-sandbox"\n[workspace.config]\ntimeoutSeconds = 600\nimage = "${image}"\n${READY}`,
      ).workspace.config

    for (const image of [
      'vercel/sandbox/universal',
      'vercel/sandbox/universal:latest',
      'vercel/sandbox/universal:2025-03-03',
      `vercel/sandbox/universal@sha256:${'a'.repeat(64)}`,
    ]) {
      expect(imageConfig(image).image).toBe(image)
    }

    for (const image of [
      'vercel/sandbox/node:latest',
      'vercel/sandbox/python:latest',
      'vercel/sandbox/ubuntu:latest',
      'acme/project/custom:latest',
      'vcr.vercel.com/acme/project/custom:latest',
    ]) {
      const error = parseError(
        `[workspace]\nprovider = "vercel-sandbox"\n[workspace.config]\ntimeoutSeconds = 600\nimage = "${image}"\n${READY}`,
      )
      expect(error.message).toContain('workspace.config.image')
      expect(error.message).toContain('Bun provisioning is validated only')
    }

    for (const digest of [`A${'a'.repeat(63)}`, 'a'.repeat(63), `${'a'.repeat(63)}g`]) {
      const image = `vercel/sandbox/universal@sha256:${digest}`
      const error = parseError(
        `[workspace]\nprovider = "vercel-sandbox"\n[workspace.config]\ntimeoutSeconds = 600\nimage = "${image}"\n${READY}`,
      )
      expect(error.message).toContain('workspace.config.image')
      expect(error.message).toContain('64 lowercase hexadecimal characters')
    }
  })

  test('vercel-sandbox provisioning is ordered, strict, named, and declarative', () => {
    const config = parseConfig(`[workspace]
provider = "vercel-sandbox"
[workspace.config]
timeoutSeconds = 600
provisioning = [
  { name = "browser packages", command = """apt-get update
apt-get install -y chromium""" },
  { name = "browser smoke", command = "CHROMIUM_BIN=/usr/bin/chromium ./scripts/browser-smoke.sh" },
  { name = "quick", command = "true", timeoutSeconds = 1 },
  { name = "slow", command = "true", timeoutSeconds = 840 },
]
${READY}`).workspace.config
    expect(config.provisioning).toEqual([
      { name: 'browser packages', command: 'apt-get update\napt-get install -y chromium' },
      {
        name: 'browser smoke',
        command: 'CHROMIUM_BIN=/usr/bin/chromium ./scripts/browser-smoke.sh',
      },
      { name: 'quick', command: 'true', timeoutSeconds: 1 },
      { name: 'slow', command: 'true', timeoutSeconds: 840 },
    ])
    expect(
      vercelSandboxConfigSchema.parse(
        parseConfig(
          `[workspace]\nprovider = "vercel-sandbox"\n[workspace.config]\ntimeoutSeconds = 600\n${READY}`,
        ).workspace.config,
      ).provisioning,
    ).toEqual([])

    for (const declaration of [
      'provisioning = [{ name = "", command = "ok" }]',
      'provisioning = [{ name = "blank", command = "   " }]',
      'provisioning = [{ name = "same", command = "one" }, { name = "same", command = "two" }]',
      'provisioning = [{ name = "step", command = "ok", unknown = true }]',
      'provisioning = [{ name = "step", command = "ok", timeoutSeconds = 0 }]',
      'provisioning = [{ name = "step", command = "ok", timeoutSeconds = 841 }]',
      'provisioning = [{ name = "step", command = "ok", timeoutSeconds = 1.5 }]',
      'provisioning = [{ name = "step", command = "ok", timeoutSeconds = "60" }]',
    ]) {
      expect(() =>
        parseConfig(
          `[workspace]\nprovider = "vercel-sandbox"\n[workspace.config]\ntimeoutSeconds = 600\n${declaration}\n${READY}`,
        ),
      ).toThrow(/workspace\.config\.provisioning/)
    }
    expect(() =>
      parseConfig(
        `[workspace]\nprovider = "git-worktree"\n[workspace.config]\nprovisioning = []\n${READY}`,
      ),
    ).toThrow(/is not supported by the builtin "git-worktree" provider/)
  })

  test('vercel-sandbox config is strict, bounded, and references secrets by name', () => {
    const workspace = parseConfig(`[workspace]
provider = "vercel-sandbox"
[workspace.config]
timeoutSeconds = 2700
operationTimeoutMs = 30000
vcpus = 8
image = "vercel/sandbox/universal:latest"
region = "iad1"
failoverRegions = ["sfo1"]
environmentVariables = ["ANTHROPIC_API_KEY"]
gitUsernameEnv = "AB_GIT_READ_USER"
gitPasswordEnv = "AB_GIT_READ_TOKEN"
${READY}`).workspace
    expect(workspace.provider).toBe('vercel-sandbox')
    expect(workspace.config.timeoutSeconds).toBe(2700)
    expect(workspace.config.operationTimeoutMs).toBe(30_000)
    expect(workspace.config.snapshotExpirationSeconds).toBeUndefined()
    expect(
      parseConfig(`[workspace]
provider = "vercel-sandbox"
[workspace.config]
timeoutSeconds = 2700
snapshotExpirationSeconds = 86400
${READY}`).workspace.config.snapshotExpirationSeconds,
    ).toBe(86_400)

    for (const table of [
      'timeoutSeconds = 59',
      'timeoutSeconds = 86401',
      'timeoutSeconds = 600\noperationTimeoutMs = 999',
      'timeoutSeconds = 600\noperationTimeoutMs = 300001',
      'timeoutSeconds = 600\nsnapshotExpirationSeconds = 299',
      'timeoutSeconds = 600\nsnapshotExpirationSeconds = 2592001',
      'timeoutSeconds = 600\nsnapshotExpirationSeconds = 86400.5',
      'timeoutSeconds = 600\nsnapshotExpirationSeconds = 0',
      'timeoutSeconds = 600\nsnapshotExpirationSeconds = -1',
      'timeoutSeconds = 600\nsnapshotExpirationSeconds = 86400\nunknown = true',
      'timeoutSeconds = 600\nunknown = true',
      'timeoutSeconds = 600\nenvironmentVariables = ["TOKEN", "TOKEN"]',
      'timeoutSeconds = 600\ngitPasswordEnv = "AB_GIT_READ_TOKEN"',
      'timeoutSeconds = 600\ngitUsernameEnv = "x"\ngitPasswordEnv = "GITHUB_TOKEN"',
    ]) {
      expect(() =>
        parseConfig(
          `[workspace]\nprovider = "vercel-sandbox"\n[workspace.config]\n${table}\n${READY}`,
        ),
      ).toThrow(/workspace\.config/)
    }
  })

  test('vercel runtime provisioning is open by runtime name, strict by entry, and covers every effective route', () => {
    const source = `[workspace]
provider = "vercel-sandbox"
[workspace.config]
timeoutSeconds = 600
[workspace.config.runtimeProvisioning.pi]
install = "npm install -g pi@1.2.3"
preflight = "pi --version"
[workspace.config.runtimeProvisioning."plugin.runtime"]
install = "install-plugin@abc123"
preflight = "plugin-runtime --version"
[roles.default]
runtime = "pi"
alternates = [{ runtime = "plugin.runtime" }]
${READY}`
    const parsed = parseConfig(source)
    expect(
      Object.keys(vercelSandboxConfigSchema.parse(parsed.workspace.config).runtimeProvisioning),
    ).toEqual(['pi', 'plugin.runtime'])

    for (const entry of [
      'install = ""\npreflight = "pi --version"',
      'install = "npm install pi@1"',
      'install = "npm install pi@1"\npreflight = "pi --version"\nunknown = true',
    ]) {
      expect(() =>
        parseConfig(
          `[workspace]\nprovider = "vercel-sandbox"\n[workspace.config]\ntimeoutSeconds = 600\n[workspace.config.runtimeProvisioning.pi]\n${entry}\n[roles.default]\nruntime = "pi"\n${READY}`,
        ),
      ).toThrow(/workspace\.config\.runtimeProvisioning\.pi/)
    }
  })

  test('vercel missing-runtime remediation round-trips every supported TOML key shape', () => {
    const cases = [
      ['pi', 'pi'],
      ['plugin.runtime', '"plugin.runtime"'],
      ['plugin"runtime', '"plugin\\"runtime"'],
      ['plugin\\runtime', '"plugin\\\\runtime"'],
      ['plugin\u0001runtime', '"plugin\\u0001runtime"'],
      ['plugin\u007fruntime', '"plugin\\u007Fruntime"'],
      ['插件', '"\\u63D2\\u4EF6"'],
      ['plugin😀', '"plugin\\U0001F600"'],
    ] as const

    for (const [runtime, renderedKey] of cases) {
      const source = stringifyToml({
        workspace: {
          provider: 'vercel-sandbox',
          config: { timeoutSeconds: 600 },
        },
        roles: { default: { runtime } },
        tickets: { source: 'file', readyState: 'ready' },
      })
      const error = parseError(source)
      const header = error.message.match(
        /add (\[workspace\.config\.runtimeProvisioning\..+?\]) with/,
      )?.[1]

      expect(header, `missing remediation header for ${JSON.stringify(runtime)}`).toBe(
        `[workspace.config.runtimeProvisioning.${renderedKey}]`,
      )
      const parsed = parseToml(header!) as {
        workspace: { config: { runtimeProvisioning: Record<string, unknown> } }
      }
      expect(Object.keys(parsed.workspace.config.runtimeProvisioning)).toEqual([runtime])
    }
  })

  test('forge defaults to GitHub and accepts nonblank plugin adapter names', () => {
    expect(parseConfig(READY).forge).toBe('github')
    expect(parseConfig(`forge = "gitlab"\n${READY}`).forge).toBe('gitlab')
    for (const value of ['""', '"   "', '1']) {
      expect(() => parseConfig(`forge = ${value}\n${READY}`)).toThrow(/forge/)
    }
  })

  test('plugins default empty and accept repository paths and package specifiers', () => {
    expect(parseConfig(READY).plugins).toEqual([])
    expect(
      parseConfig(`plugins = ["./plugins/local.ts", "@acme/autobuild-plugin"]\n${READY}`).plugins,
    ).toEqual(['./plugins/local.ts', '@acme/autobuild-plugin'])
    for (const value of ['[""]', '["   "]', '[1]']) {
      expect(() => parseConfig(`plugins = ${value}\n${READY}`)).toThrow(/plugins/)
    }
  })

  test('rejects every later occurrence of an exact duplicate plugin specifier', () => {
    const pathError = parseError(
      `plugins = ["./plugins/local.ts", "@acme/autobuild-plugin", "./plugins/local.ts"]\n${READY}`,
    )
    expect(pathError.message).toContain(
      'plugins[2]: duplicate plugin module specifier "./plugins/local.ts"',
    )
    expect(pathError.message).toContain(
      'first declared at plugins[0]; remove or deduplicate this entry',
    )

    const packageError = parseError(
      `plugins = ["@acme/autobuild-plugin", "./plugins/local.ts", "@acme/autobuild-plugin", "@acme/autobuild-plugin"]\n${READY}`,
    )
    expect(packageError.message).toContain(
      'plugins[2]: duplicate plugin module specifier "@acme/autobuild-plugin"',
    )
    expect(packageError.message).toContain(
      'plugins[3]: duplicate plugin module specifier "@acme/autobuild-plugin"',
    )
    expect(packageError.message).toContain(
      'first declared at plugins[0]; remove or deduplicate this entry',
    )
  })

  test('top-level scalars and positive numeric knobs accept overrides', () => {
    const config = parseConfig(`baseBranch = "trunk"
capacity = 4
${READY}
[policy]
harvestThreshold = 2
`)
    expect(config.baseBranch).toBe('trunk')
    expect(config.capacity).toBe(4)
    expect(config.policy.harvestThreshold).toBe(2)
    expect(config.policy.harvestMaxDrift).toBe(3)
  })

  test('harvest drift accepts zero as disabled and rejects invalid values', () => {
    expect(parseConfig(`${READY}[policy]\nharvestMaxDrift = 0\n`).policy.harvestMaxDrift).toBe(0)
    expect(parseConfig(`${READY}[policy]\nharvestMaxDrift = 8\n`).policy.harvestMaxDrift).toBe(8)
    for (const value of ['-1', '1.5']) {
      expect(() => parseConfig(`${READY}[policy]\nharvestMaxDrift = ${value}\n`)).toThrow(
        /policy\.harvestMaxDrift/,
      )
    }
  })

  test('dispatch attempts default to three and accept only positive integer overrides', () => {
    expect(parseConfig(READY).policy.maxDispatchAttempts).toBe(3)
    expect(
      parseConfig(`${READY}[policy]\nmaxDispatchAttempts = 7\n`).policy.maxDispatchAttempts,
    ).toBe(7)
    for (const value of ['0', '-1', '1.5', '"three"']) {
      expect(() => parseConfig(`${READY}[policy]\nmaxDispatchAttempts = ${value}\n`)).toThrow(
        /policy\.maxDispatchAttempts/,
      )
    }
    expect(() => parseConfig(`${READY}[policy]\nmaxDispatchAttempt = 3\n`)).toThrow()
  })

  test('dispatch lease timing defaults to 60/20 and refuses renewal at or above the timeout', () => {
    const defaults = parseConfig(READY).policy
    expect(defaults.dispatchLeaseTimeoutSeconds).toBe(60)
    expect(defaults.dispatchLeaseRenewalSeconds).toBe(20)
    const configured = parseConfig(
      `${READY}[policy]\ndispatchLeaseTimeoutSeconds = 120\ndispatchLeaseRenewalSeconds = 30\n`,
    ).policy
    expect(configured.dispatchLeaseTimeoutSeconds).toBe(120)
    expect(configured.dispatchLeaseRenewalSeconds).toBe(30)
    const bothNamed = (message: string) =>
      message.includes('dispatchLeaseTimeoutSeconds') &&
      message.includes('dispatchLeaseRenewalSeconds')
    for (const policy of [
      'dispatchLeaseTimeoutSeconds = 30\ndispatchLeaseRenewalSeconds = 30',
      'dispatchLeaseTimeoutSeconds = 30\ndispatchLeaseRenewalSeconds = 45',
      'dispatchLeaseRenewalSeconds = 60',
      'dispatchLeaseTimeoutSeconds = 0',
      'dispatchLeaseTimeoutSeconds = -5',
      'dispatchLeaseRenewalSeconds = 0',
      'dispatchLeaseRenewalSeconds = -1',
    ]) {
      let message = ''
      try {
        parseConfig(`${READY}[policy]\n${policy}\n`)
      } catch (error) {
        message = error instanceof Error ? error.message : String(error)
      }
      expect(bothNamed(message)).toBe(true)
    }
  })

  test('root and policy numeric values must be positive integers', () => {
    for (const [field, value] of [
      ['capacity', '0'],
      ['capacity', '1.5'],
    ]) {
      expect(() => parseConfig(`${field} = ${value}\n${READY}`)).toThrow(field)
    }
    for (const value of ['0', '-1', '1.5']) {
      expect(() => parseConfig(`${READY}[policy]\nharvestThreshold = ${value}\n`)).toThrow(
        /policy\.harvestThreshold/,
      )
      expect(() => parseConfig(`${READY}[policy]\nsessionBudgetSeconds = ${value}\n`)).toThrow(
        /policy\.sessionBudgetSeconds/,
      )
      expect(() =>
        parseConfig(`${READY}[policy]\njanitorFailureEscalationSeconds = ${value}\n`),
      ).toThrow(/policy\.janitorFailureEscalationSeconds/)
      expect(() =>
        parseConfig(`${READY}[roles.default]\nruntime = "pi"\nsessionBudgetSeconds = ${value}\n`),
      ).toThrow(/roles\.default\.sessionBudgetSeconds/)
    }
  })

  test('agent verification needs only its skill', () => {
    const config = parseConfig(`${READY}
[verify]
steps = ["e2e"]
[verify.e2e]
kind = "agent"
skill = "ab-verify-e2e"
`)
    expect(config.verify.stepConfigs.e2e).toEqual({
      kind: 'agent',
      skill: 'ab-verify-e2e',
    })
  })

  test('partial [policy] keeps every other per-key default', () => {
    expect(parseConfig(`${READY}[policy]\nstallRounds = 7\n`).policy).toEqual({
      upgradeDrainSeconds: 900,
      dispatchLeaseTimeoutSeconds: 60,
      dispatchLeaseRenewalSeconds: 20,
      sessionBudgetSeconds: 3600,
      stallRounds: 7,
      maxVerifyAttempts: 3,
      maxDispatchAttempts: 3,
      maxSetupAttempts: 3,
      maxInfrastructureAttempts: 3,
      maxReconcileAttempts: 3,
      maxReviewRounds: 6,
      harvestThreshold: 5,
      harvestMaxDrift: 3,
      janitorFailureAttentionSeconds: 600,
      janitorFailureEscalationSeconds: 3600,
      janitorBackoffMaxSeconds: 300,
      dispatchBackstopSeconds: 3600,
      forgeSafetyPollSeconds: 600,
      nodeIdleAfterSeconds: 600,
      nodeIdlePollSeconds: 120,
      excludeHeldOpenPrs: false,
    })
  })

  test('forgeSafetyPollSeconds is a positive integer', () => {
    expect(
      parseConfig(`[policy]\nforgeSafetyPollSeconds = 30\n${READY}`).policy.forgeSafetyPollSeconds,
    ).toBe(30)
    expect(() => parseConfig(`[policy]\nforgeSafetyPollSeconds = 0\n${READY}`)).toThrow(
      /forgeSafetyPollSeconds/,
    )
  })
})

describe('parseConfig — optional PR image hosting', () => {
  test('accepts one explicit target and otherwise stays off', () => {
    const enabled = parseConfig(`${READY}
[pr.imageHost]
provider = "github-release"
repository = "acme/review-assets"
releaseId = 123456
`)
    expect(enabled.pr?.imageHost?.repository).toBe('acme/review-assets')
    expect(parseConfig(READY).pr).toBeUndefined()
  })

  test('is strict and validates provider, repository, and release id', () => {
    expect(() =>
      parseConfig(`${READY}[pr.imageHost]\nprovider = "s3"\nrepository = "a/b"\nreleaseId = 1\n`),
    ).toThrow(/pr\.imageHost/)
    expect(() =>
      parseConfig(
        `${READY}[pr.imageHost]\nprovider = "github-release"\nrepository = "bad"\nreleaseId = 1\n`,
      ),
    ).toThrow(/pr\.imageHost\.repository/)
    expect(() =>
      parseConfig(
        `${READY}[pr.imageHost]\nprovider = "github-release"\nrepository = "a/b"\nreleaseId = 0\n`,
      ),
    ).toThrow(/pr\.imageHost\.releaseId/)
    expect(() => parseConfig(`${READY}[pr]\nunknown = true\n`)).toThrow(/pr/)
  })

  test('rejects the removed dashboardFrames table', () => {
    expect(() =>
      parseConfig(
        `${READY}[dashboardFrames]\nprovider = "github-release"\nrepository = "a/b"\nreleaseId = 1\n`,
      ),
    ).toThrow(/dashboardFrames/)
  })
})

describe('parseConfig — verify path applicability', () => {
  test('check and agent steps accept paths and always', () => {
    const parsed = parseConfig(`${READY}
[commands]
test = "bun test"
[verify]
steps = ["unit", "dashboard"]
[verify.unit]
kind = "check"
command = "test"
paths = ["src/**/*.ts", "package.json"]
always = false
[verify.dashboard]
kind = "agent"
skill = "ab-verify-dashboard"
paths = ["src/cli/dashboard/**"]
always = true
`)
    expect(parsed.verify.stepConfigs.unit).toEqual({
      kind: 'check',
      command: 'test',
      paths: ['src/**/*.ts', 'package.json'],
      always: false,
    })
    expect(parsed.verify.stepConfigs.dashboard).toEqual({
      kind: 'agent',
      skill: 'ab-verify-dashboard',
      paths: ['src/cli/dashboard/**'],
      always: true,
    })
  })

  test('rejects unsafe, malformed, and unsupported selectors at the named step', () => {
    const invalid: Array<[string, string]> = [
      ['[]', 'at least one'],
      ['[""]', 'nonempty'],
      ['["/src/**"]', 'repository-relative'],
      ['["src/../secret"]', 'traversal'],
      ['["src//file.ts"]', 'empty path segments'],
      ['["src/**file.ts"]', 'complete path segment'],
      ['["src/[ab].ts"]', 'character classes'],
      ['["!src/**"]', 'negation'],
      ['["src/@(a|b).ts"]', 'extglobs'],
      ['["src\\\\file.ts"]', 'backslashes'],
    ]
    for (const [value, expected] of invalid) {
      const error = parseError(`${READY}
[commands]
test = "bun test"
[verify]
steps = ["dashboard"]
[verify.dashboard]
kind = "check"
command = "test"
paths = ${value}
`)
      expect(error.message).toContain('verify.dashboard')
      expect(error.message).toContain(expected)
    }
  })
})

describe('parseConfig — verify cross-validation', () => {
  test('listed-without-table, orphan-table, and missing-command errors name the step', () => {
    const missing = parseError(`${READY}[verify]\nsteps = ["types"]\n`)
    expect(missing.message).toContain('verify.steps[0]')
    expect(missing.message).toContain('[verify.types]')

    const orphan = parseError(
      `${READY}[commands]\ntypecheck = "tsc"\n[verify.types]\nkind = "check"\ncommand = "typecheck"\n`,
    )
    expect(orphan.message).toContain('verify.types')
    expect(orphan.message).toContain('not listed')

    const command = parseError(
      `${READY}[verify]\nsteps = ["types"]\n[verify.types]\nkind = "check"\ncommand = "typecheck"\n`,
    )
    expect(command.message).toContain('verify.types.command')
    expect(command.message).toContain('[commands] has no entries')
  })

  test('removed server configuration fails with focused guidance', () => {
    const server = parseError(`${READY}[server]\nstart = "bun dev"\nurl = "http://localhost"\n`)
    expect(server.message).toContain('[server] was removed')

    for (const value of ['true', 'false']) {
      const needsServer = parseError(
        `${READY}[verify]\nsteps = ["e2e"]\n[verify.e2e]\nkind = "agent"\nskill = "ab-verify-e2e"\nneedsServer = ${value}\n`,
      )
      expect(needsServer.message).toContain('verify.e2e')
      expect(needsServer.message).toContain('needsServer was removed')
    }

    const mixed = parseError(
      `${READY}[verify]\nsteps = ["e2e"]\n[verify.e2e]\nkind = "agent"\nskill = "ab-verify-e2e"\nneedsServer = true\nbogus = 1\n`,
    )
    expect(mixed.message).toContain('verify.e2e.needsServer')
    expect(mixed.message).toContain('needsServer was removed')
    expect(mixed.message).toContain('"bogus"')
  })
})

describe('parseConfig — what an operator sees for a malformed step table', () => {
  test('the whole error block, verbatim', () => {
    const error = parseError(`${READY}[commands]
test = "bun test"

[verify]
steps = ["unit", "e2e"]

[verify.unit]
kind = "check"
command = "test"
bogus = 1

[verify.e2e]
kind = "browser"
skill = "ab-verify-e2e"
`)

    // Every line an operator gets, in order. The second is the tagged-choice
    // message: [verify.<step>] is a discriminated union, which names the tags it
    // expected and so has no branch detail to expand.
    expect(error.message).toBe(
      [
        'autobuild.toml: invalid config',
        '  verify.unit: Unrecognized key: "bogus"',
        "  verify.e2e.kind: Invalid discriminator value. Expected 'check' | 'agent'",
      ].join('\n'),
    )

    // And the structured payload keeps what validation reported, rather than the
    // `custom` re-encoding the entry boundary used to apply on the way out.
    expect(error.issues).toEqual([
      expect.objectContaining({
        code: 'unrecognized_keys',
        keys: ['bogus'],
        path: ['verify', 'unit'],
      }),
      expect.objectContaining({
        code: 'invalid_union',
        path: ['verify', 'e2e', 'kind'],
      }),
    ])
  })
})

describe('parseConfig — first-class finalize steps', () => {
  test('accepts strict check and agent tables in configured order', () => {
    const config = parseConfig(`${READY}
[commands]
publish = "bun publish"
[finalize]
steps = ["publish", "notes"]
[finalize.publish]
kind = "check"
command = "publish"
[finalize.notes]
kind = "agent"
skill = "custom-release-notes"
`)
    expect(config.finalize).toEqual({
      steps: ['publish', 'notes'],
      stepConfigs: {
        publish: { kind: 'check', command: 'publish' },
        notes: { kind: 'agent', skill: 'custom-release-notes' },
      },
    })
  })

  test('listed-without-table, orphan-table, and missing-command errors name the step', () => {
    const missing = parseError(`${READY}[finalize]\nsteps = ["publish"]\n`)
    expect(missing.message).toContain('finalize.steps[0]')
    expect(missing.message).toContain('[finalize.publish]')

    const orphan = parseError(
      `${READY}[commands]\npublish = "bun publish"\n[finalize.publish]\nkind = "check"\ncommand = "publish"\n`,
    )
    expect(orphan.message).toContain('finalize.publish')
    expect(orphan.message).toContain('not listed')

    const command = parseError(
      `${READY}[finalize]\nsteps = ["publish"]\n[finalize.publish]\nkind = "check"\ncommand = "missing"\n`,
    )
    expect(command.message).toContain('finalize.publish.command')
    expect(command.message).toContain('does not name a key in [commands]')
  })

  test('removed needsServer guidance does not mislabel a finalize step', () => {
    const error = parseError(`${READY}
[finalize]
steps = ["notes"]
[finalize.notes]
kind = "agent"
skill = "ab-notes"
needsServer = true
`)
    expect(error.message).toContain('finalize.notes.needsServer')
    expect(error.message).toContain("inside this step's command or skill")
    expect(error.message).not.toContain("this verify step's")
  })

  test('rejects empty entries, malformed kinds, unknown fields, and verify-only fields', () => {
    expect(parseError(`${READY}[finalize]\nsteps = ["notes", ""]\n`).message).toContain(
      'finalize.steps[1]',
    )

    for (const body of [
      'kind = "chek"\ncommand = "publish"',
      'kind = "agent"\nskill = "ab-notes"\nextra = true',
      'kind = "agent"\nskill = "ab-notes"\nneedsServer = true',
      'kind = "check"\ncommand = "publish"\npaths = ["src/**"]',
      'kind = "check"\ncommand = "publish"\nalways = true',
    ]) {
      const error = parseError(`${READY}
[commands]
publish = "bun publish"
[finalize]
steps = ["notes"]
[finalize.notes]
${body}
`)
      expect(error.message).toContain('finalize.notes')
    }
  })
})

describe('parseConfig — [tickets]', () => {
  test('valid file and Linear sources parse', () => {
    expect(parseConfig(READY).tickets).toEqual({
      source: 'file',
      readyState: 'ready',
    })
    expect(
      parseConfig('[tickets]\nsource = "linear"\nteamKey = "ENG"\nreadyState = "Todo"\n').tickets,
    ).toEqual({
      source: 'linear',
      teamKey: 'ENG',
      readyState: 'Todo',
    })
    expect(
      parseConfig('[tickets]\nsource = "hosted"\nteamKey = "ENG"\nreadyState = "Ready"\n').tickets,
    ).toEqual({ source: 'hosted', teamKey: 'ENG', readyState: 'Ready' })
  })

  test('plugin source names parse while source and readyState remain nonblank', () => {
    expect(
      parseConfig(
        '[tickets]\nsource = "jira-cloud"\nreadyState = "Open"\nteamKey = "APP"\nclaimedState = "Doing"\ndir = "plugin-option"\n',
      ).tickets,
    ).toEqual({
      source: 'jira-cloud',
      readyState: 'Open',
      teamKey: 'APP',
      claimedState: 'Doing',
      dir: 'plugin-option',
    })
    expect(parseError('[tickets]\nsource = "   "\nreadyState = "Open"\n').message).toContain(
      'tickets.source',
    )
    expect(parseError('[tickets]\nsource = "file"\n').message).toContain('tickets.readyState')
    expect(parseError('[tickets]\nsource = "file"\nreadyState = "   "\n').message).toContain(
      'must not be blank',
    )
  })

  test('readyAssignee accepts "me" or an email on linear and rejects everything else', () => {
    const linear = (value: string) =>
      `[tickets]\nsource = "linear"\nteamKey = "ENG"\nreadyState = "Todo"\nreadyAssignee = ${value}\n`
    expect(parseConfig(linear('"me"')).tickets.readyAssignee).toBe('me')
    expect(parseConfig(linear('"person@example.com"')).tickets.readyAssignee).toBe(
      'person@example.com',
    )
    expect(
      parseConfig('[tickets]\nsource = "linear"\nteamKey = "ENG"\nreadyState = "Todo"\n').tickets
        .readyAssignee,
    ).toBeUndefined()
    for (const bad of ['""', '"   "', '"ME"', '"someone"', '"a@b"', '" me"', '" a@b.co"']) {
      expect(parseError(linear(bad)).message).toContain('readyAssignee')
    }
    for (const source of ['file', 'hosted']) {
      const message = parseError(
        `[tickets]\nsource = "${source}"\nteamKey = "ENG"\nreadyState = "Todo"\nreadyAssignee = "me"\n`,
      ).message
      expect(message).toContain('tickets.readyAssignee')
      expect(message).toContain(`selected source: "${source}"`)
      expect(message).toContain('cannot filter ready tickets by assignee')
    }
    // A plugin source's capability is unknown until it is constructed, so it
    // parses here and createTicketSource checks the declaration.
    expect(
      parseConfig(
        '[tickets]\nsource = "jira-cloud"\nteamKey = "ENG"\nreadyState = "Todo"\nreadyAssignee = "me"\n',
      ).tickets.readyAssignee,
    ).toBe('me')
  })

  test('readyAssignee accepts "me" or a GitHub username on github and rejects everything else', () => {
    const github = (value: string) => `[tickets]\nsource = "github"\nreadyAssignee = ${value}\n`
    for (const good of [
      'me',
      'octocat',
      'Mona-Cat',
      'mona_acme',
      'mona-cat_octo',
      `${'a'.repeat(31)}_shortco`, // 39 characters
    ]) {
      expect(parseConfig(github(JSON.stringify(good))).tickets.readyAssignee).toBe(good)
    }
    for (const bad of [
      '',
      ' me',
      'a@b.co',
      '-bad',
      'x'.repeat(40),
      `${'a'.repeat(32)}_shortco`, // 40 characters
      'bot[bot]',
      'mona_ac',
      'mona_acmeacme1',
      'mona_acme_x',
      '_acme',
      'mona_ac-me',
    ]) {
      const message = parseError(github(JSON.stringify(bad))).message
      expect(message).toContain('tickets.readyAssignee')
      if (bad.trim().length > 0 && bad === bad.trim())
        expect(message).toContain(
          'or a GitHub username (e.g. "octocat", or a managed user\'s "mona_acme") for source = "github"',
        )
    }
  })

  test('createAssignee accepts "me" or a GitHub username on github and is refused elsewhere', () => {
    const github = (value: string) => `[tickets]\nsource = "github"\ncreateAssignee = ${value}\n`
    for (const good of ['me', 'octocat', 'mona_acme'])
      expect(parseConfig(github(JSON.stringify(good))).tickets.createAssignee).toBe(good)
    expect(parseConfig('[tickets]\nsource = "github"\n').tickets.createAssignee).toBeUndefined()
    for (const bad of ['', ' me', 'a@b.co', '-bad', 'bot[bot]']) {
      const message = parseError(github(JSON.stringify(bad))).message
      expect(message).toContain('tickets.createAssignee')
      if (bad.trim().length > 0 && bad === bad.trim())
        expect(message).toContain('[tickets].createAssignee must be "me"')
    }
    for (const source of ['file', 'hosted', 'linear']) {
      const message = parseError(
        `[tickets]\nsource = "${source}"\nteamKey = "ENG"\nreadyState = "Todo"\ncreateAssignee = "me"\n`,
      ).message
      expect(message).toContain('tickets.createAssignee')
      expect(message).toContain(`selected source: "${source}"`)
      expect(message).toContain('cannot assign tickets')
    }
    // A plugin source's capability is checked once constructed.
    expect(
      parseConfig(
        '[tickets]\nsource = "jira-cloud"\nteamKey = "ENG"\nreadyState = "Todo"\ncreateAssignee = "me"\n',
      ).tickets.createAssignee,
    ).toBe('me')
  })

  test('createLabels accepts label lists on every source and refuses reserved names', () => {
    const configs: Record<string, string> = {
      file: '[tickets]\nsource = "file"\nreadyState = "ready"\n',
      github: '[tickets]\nsource = "github"\n',
      linear: '[tickets]\nsource = "linear"\nteamKey = "ENG"\nreadyState = "Todo"\n',
      hosted:
        '[tickets]\nsource = "hosted"\nteamKey = "ENG"\nurl = "https://tickets.example.com"\n',
      'jira-cloud': '[tickets]\nsource = "jira-cloud"\nteamKey = "ENG"\nreadyState = "Todo"\n',
    }
    const labelled = (source: string, value: string) =>
      `${configs[source]}createLabels = ${value}\n`
    for (const source of Object.keys(configs)) {
      expect(parseConfig(configs[source]!).tickets.createLabels).toBeUndefined()
      expect(parseConfig(labelled(source, '["autobuild"]')).tickets.createLabels).toEqual([
        'autobuild',
      ])
      expect(parseConfig(labelled(source, '[]')).tickets.createLabels).toEqual([])
      for (const bad of ['""', '" autobuild"', '"autobuild "']) {
        const message = parseError(labelled(source, `["ok", ${bad}]`)).message
        expect(message).toContain('tickets.createLabels[1]')
        expect(message).toContain('[tickets].createLabels entries must be nonblank label names')
      }
    }
    for (const [label, reason] of [
      ['autobuild:ready', 'reserved autobuild: prefix'],
      ['AUTOBUILD:doing', 'reserved autobuild: prefix'],
      ['autobuild-link:closes #1', 'reserved autobuild-link: prefix'],
      ['node', 'node kind label'],
    ] as const) {
      const message = parseError(labelled('github', JSON.stringify(['ok', label]))).message
      expect(message).toContain('tickets.createLabels[1]')
      expect(message).toContain(`[tickets].createLabels entry "${label}"`)
      expect(message).toContain(reason)
      expect(message).toContain('selected source: "github"')
    }
    expect(
      parseConfig(labelled('github', '["autobuild:proposal", "autobuild:aborted", "Node"]')).tickets
        .createLabels,
    ).toEqual(['autobuild:proposal', 'autobuild:aborted', 'Node'])
    const linear = parseError(labelled('linear', '["node"]')).message
    expect(linear).toContain('tickets.createLabels[0]')
    expect(linear).toContain('node kind label')
    expect(linear).toContain('selected source: "linear"')
    expect(parseConfig(labelled('linear', '["autobuild:ready"]')).tickets.createLabels).toEqual([
      'autobuild:ready',
    ])
    for (const source of ['file', 'hosted', 'jira-cloud'])
      expect(
        parseConfig(labelled(source, '["node", "autobuild:ready", "autobuild-link:x"]')).tickets
          .createLabels,
      ).toEqual(['node', 'autobuild:ready', 'autobuild-link:x'])
  })

  test('github needs no other key and refuses Linear, file and hosted keys', () => {
    const tickets = parseConfig('[tickets]\nsource = "github"\n').tickets
    expect(tickets.readyState).toBe('ready')
    expect(tickets.readyLabels).toBeUndefined()
    for (const [line, key, applies] of [
      ['teamKey = "ENG"', 'teamKey', '"linear" or "hosted"'],
      ['dir = "tickets"', 'dir', '"file"'],
    ] as const) {
      const message = parseError(`[tickets]\nsource = "github"\n${line}\n`).message
      expect(message).toContain(`tickets.${key}`)
      expect(message).toContain(`[tickets].${key} applies only to source = ${applies}`)
    }
    expect(
      parseError('[tickets]\nsource = "github"\nurl = "https://tickets.example"\n').message,
    ).toContain('[tickets].url applies only to source = "hosted"')
  })

  test('source-specific fields are cross-validated', () => {
    expect(parseError('[tickets]\nsource = "linear"\nreadyState = "Todo"\n').message).toContain(
      'tickets.teamKey',
    )
    expect(
      parseError(
        '[tickets]\nsource = "linear"\nteamKey = "ENG"\nreadyState = "Todo"\ndir = "tickets"\n',
      ).message,
    ).toContain('tickets.dir')
    const file = parseError(
      '[tickets]\nsource = "file"\nreadyState = "ready"\nteamKey = "ENG"\nclaimedState = "Doing"\n',
    )
    expect(file.message).toContain('tickets.teamKey')
    expect(file.message).toContain('tickets.claimedState')
    expect(parseError('[tickets]\nsource = "hosted"\nreadyState = "Ready"\n').message).toContain(
      'tickets.teamKey',
    )
    expect(
      parseError(
        '[tickets]\nsource = "hosted"\nteamKey = "ENG"\nreadyState = "Ready"\ndir = "tickets"\n',
      ).message,
    ).toContain('tickets.dir')
  })

  test('readiness labels and lifecycle states retain their surface', () => {
    const config = parseConfig(
      '[tickets]\nsource = "file"\nreadyState = "ready"\nreadyLabels = []\ncreateState = "Triage"\ntriageState = "Triage"\nproposalState = "ready"\ndir = "tickets"\n',
    )
    expect(config.tickets).toEqual({
      source: 'file',
      readyState: 'ready',
      readyLabels: [],
      createState: 'Triage',
      triageState: 'Triage',
      proposalState: 'ready',
      dir: 'tickets',
    })
  })
})

describe('parseConfig — roles and strictness', () => {
  test('[roles.default] and per-role overrides accept the axes and alternate list', () => {
    const config = parseConfig(`${READY}
[roles.default]
runtime = "pi"
model = "kimi-k3"
args = ["--extension", "./web-access.js"]
extensions = ["deprecated-token"]
alternates = [{ runtime = "claude", model = "claude-opus", args = [], extensions = [] }]
[roles.plan]
args = []
alternates = []
`)
    expect(config.roles).toEqual({
      default: {
        runtime: 'pi',
        model: 'kimi-k3',
        args: ['--extension', './web-access.js'],
        extensions: ['deprecated-token'],
        alternates: [{ runtime: 'claude', model: 'claude-opus', args: [], extensions: [] }],
      },
      plan: { args: [], alternates: [] },
    })
    expect(parseError(`${READY}[roles.default]\nruntime = "pi"\nargs = [""]\n`).message).toContain(
      'Too small',
    )
    expect(
      parseError(`${READY}[roles.default]\nruntime = "pi"\nalternates = [{ extra = true }]\n`)
        .message,
    ).toContain('extra')
    expect(
      parseError(
        `${READY}[roles.default]\nruntime = "pi"\nalternates = [{ sessionBudgetSeconds = 2 }]\n`,
      ).message,
    ).toContain('sessionBudgetSeconds')
  })

  test('unknown root/table/step keys are rejected', () => {
    const root = parseError(`${READY}[polcy]\nstallRounds = 3\n`)
    expect(root.message).toContain('"polcy"')
    expect(root.message).toContain('known top-level keys: baseBranch, capacity')
    expect(root.message).toContain(
      'known tables: store, operator, upgrade, hooks, merge, landing, pr, workspace, commands',
    )

    expect(parseError(`${READY}[policy]\nstallRound = 3\n`).message).toContain('"stallRound"')
    expect(parseError(`${READY}[roles.default]\nmdel = "x"\n`).message).toContain('"mdel"')
    expect(parseError(`${READY}[verify]\nfoo = "bar"\n`).message).toContain('verify.foo')
  })

  test('removed tables are ordinary unknown top-level keys with no aliases', () => {
    for (const [table, body] of [
      ['project', 'baseBranch = "trunk"'],
      ['dispatcher', 'capacity = 2'],
      ['harvest', 'threshold = 2'],
      ['outer', '"ingest:sentry" = { cron = "0 * * * *" }'],
    ]) {
      const error = parseError(`${READY}[${table}]\n${body}\n`)
      expect(error.message).toContain(`"${table}"`)
      expect(error.message).toContain('known top-level keys')
    }
  })

  test('legacy [agent] retains its focused replacement hint', () => {
    const error = parseError(`${READY}[agent]\nruntime = "pi"\n`)
    expect(error.message).toContain('[agent] was removed')
    expect(error.message).toContain('[roles.default]')
  })
})

describe('parseConfig — TOML syntax errors', () => {
  test('surface with the source name', () => {
    expect(parseError('[unclosed\n', 'repo/autobuild.toml').message).toContain(
      'repo/autobuild.toml: TOML syntax error',
    )
  })
})

describe('parseConfig — [orchestrator] sandbox gate', () => {
  test('an absent table keeps enabled unset, resolving per host', () => {
    const config = parseConfig(READY)
    expect(config.orchestrator).toEqual({
      sandbox: { idleMinutes: 30, environmentVariables: [] },
    })
    expect(orchestratorEnabled(config, 'hosted')).toBe(true)
    expect(orchestratorEnabled(config, 'local')).toBe(false)
    for (const enabled of [true, false]) {
      const explicit = parseConfig(`${READY}[orchestrator]\nenabled = ${enabled}\n`)
      expect(orchestratorEnabled(explicit, 'hosted')).toBe(enabled)
      expect(orchestratorEnabled(explicit, 'local')).toBe(enabled)
    }
  })

  test('accepts explicit enablement, idle minutes, and forwarded variables', () => {
    const config = parseConfig(
      `${READY}[orchestrator]\nenabled = true\n\n[orchestrator.sandbox]\nidleMinutes = 5\nenvironmentVariables = ["MY_TOOL_CONFIG"]\n`,
    )
    expect(config.orchestrator).toEqual({
      enabled: true,
      sandbox: { idleMinutes: 5, environmentVariables: ['MY_TOOL_CONFIG'] },
    })
  })

  for (const [key, value] of Object.entries({
    model: '"test/mock"',
    invocationBudgetSeconds: '240',
    approvals: '[]',
    wake: '[]',
  })) {
    test(`rejects removed runner setting ${key} even when disabled`, () => {
      const error = parseError(`${READY}[orchestrator]\nenabled = false\n${key} = ${value}\n`)
      expect(error.message).toContain(key)
      expect(error.message).toContain('embedded runner was removed')
      expect(error.message).toContain('operators run externally')
    })
  }

  test('is strict against unknown keys at both nesting levels', () => {
    const tableError = parseError(`${READY}[orchestrator]\nenabled = true\nextra = 1\n`)
    expect(tableError.message).toContain('orchestrator')
    const sandboxError = parseError(
      `${READY}[orchestrator]\nenabled = true\n\n[orchestrator.sandbox]\nidleMinutes = 5\nextra = 1\n`,
    )
    expect(sandboxError.message).toContain('sandbox')
  })

  test('rejects nonpositive idle minutes', () => {
    const error = parseError(`${READY}[orchestrator.sandbox]\nidleMinutes = 0\n`)
    expect(error.message).toContain('idleMinutes')
  })

  test('refuses forwarding a credential name, naming its class and path', () => {
    for (const name of [
      'AB_STORE',
      'AB_TOKEN',
      'GITHUB_TOKEN',
      'GH_TOKEN',
      'LINEAR_API_KEY',
      'VERCEL_OIDC_TOKEN',
      'VERCEL_TOKEN',
      'VERCEL_TEAM_ID',
      'VERCEL_PROJECT_ID',
      'AI_GATEWAY_API_KEY',
    ]) {
      const error = parseError(
        `${READY}[orchestrator]\nenabled = true\n\n[orchestrator.sandbox]\nenvironmentVariables = ["${name}"]\n`,
      )
      expect(error.message).toContain('credential')
      expect(error.message).toContain(name)
    }
  })

  test('the forwarding check runs unless enabled = false', () => {
    const sandbox = '[orchestrator.sandbox]\nenvironmentVariables = ["GITHUB_TOKEN"]\n'
    expect(parseError(`${READY}${sandbox}`).message).toContain('GITHUB_TOKEN')
    expect(parseError(`${READY}[orchestrator]\nenabled = true\n\n${sandbox}`).message).toContain(
      'GITHUB_TOKEN',
    )
    expect(
      parseConfig(`${READY}[orchestrator]\nenabled = false\n\n${sandbox}`).orchestrator.sandbox
        .environmentVariables,
    ).toEqual(['GITHUB_TOKEN'])
  })
})

describe('ticketScanIntervalSeconds', () => {
  test('defaults, override and root metadata', () => {
    expect(TOP_LEVEL_SCALARS).toContain('ticketScanIntervalSeconds')
    expect(parseConfig(READY).ticketScanIntervalSeconds).toBe(60)
    expect(parseConfig(`ticketScanIntervalSeconds = 15\n${READY}`).ticketScanIntervalSeconds).toBe(
      15,
    )
  })
  for (const value of ['0', '-1', '0.5', 'inf', 'nan', '"60"']) {
    test(`rejects ${value}`, () => {
      expect(() => parseConfig(`ticketScanIntervalSeconds = ${value}\n${READY}`)).toThrow()
    })
  }
})

describe('post-reconcile verification policy', () => {
  const tables = '\n[commands]\ntest = "bun test"\n[verify]\nsteps = ["unit"]\n'
  const unit = '\n[verify.unit]\nkind = "check"\ncommand = "test"\n'
  test('defaults on and preserves unspecified overrides', () => {
    const config = parseConfig(READY + tables + unit)
    expect(config.verify.afterReconcile).toBe(true)
    expect(config.verify.stepConfigs.unit?.afterReconcile).toBeUndefined()
  })
  test.each([true, false])('step overrides repository %s in either direction', (enabled) => {
    const config = parseConfig(
      `${READY + tables}afterReconcile = ${enabled}${unit}afterReconcile = ${!enabled}`,
    )
    expect(config.verify.afterReconcile).toBe(enabled)
    expect(config.verify.stepConfigs.unit?.afterReconcile).toBe(!enabled)
  })
  test('rejects invalid booleans, unknown steps, and finalize policy', () => {
    for (const raw of [
      `${READY + tables}afterReconcile = "false"${unit}`,
      `${READY + tables + unit}afterReconcile = 0`,
      READY +
        tables +
        unit +
        '\n[verify.unknown]\nkind = "check"\ncommand = "test"\nafterReconcile = false',
      `${READY}\n[finalize]\nafterReconcile = false`,
    ])
      expect(() => parseConfig(raw)).toThrow()
  })
})

describe('clean-restack verification policy', () => {
  const tables = '\n[commands]\ntest = "bun test"\n[verify]\nsteps = ["unit"]\n'
  const unit = '\n[verify.unit]\nkind = "check"\ncommand = "test"\n'
  test('omission stays absent rather than false', () => {
    const config = parseConfig(READY + tables + unit)
    expect('afterCleanRestack' in config.verify).toBe(false)
    expect(config.verify.stepConfigs.unit?.afterCleanRestack).toBeUndefined()
  })
  test.each([true, false])('step overrides repository %s in either direction', (enabled) => {
    const config = parseConfig(
      `${READY + tables}afterCleanRestack = ${enabled}${unit}afterCleanRestack = ${!enabled}`,
    )
    expect(config.verify.afterCleanRestack).toBe(enabled)
    expect(config.verify.stepConfigs.unit?.afterCleanRestack).toBe(!enabled)
  })
  test('rejects invalid booleans and finalize policy', () => {
    expect(() => parseConfig(`${READY + tables}afterCleanRestack = "true"${unit}`)).toThrow(
      'afterCleanRestack',
    )
    expect(() => parseConfig(`${READY + tables + unit}afterCleanRestack = 1`)).toThrow(
      'afterCleanRestack',
    )
    expect(() => parseConfig(`${READY}\n[finalize]\nafterCleanRestack = true`)).toThrow()
  })
})

test('hosted lifecycle roles may overlap and doneState must be nonblank', () => {
  const config =
    '[tickets]\nsource = "hosted"\nteamKey = "ENG"\nreadyState = "Open"\nclaimedState = "Open"\ntriageState = "Inbox"\ncreateState = "Draft"\nproposalState = "Inbox"\ndoneState = "Shipped"\n'
  expect(parseConfig(config).tickets.doneState).toBe('Shipped')
  expect(() => parseConfig(config.replace('doneState = "Shipped"', 'doneState = " "'))).toThrow(
    'doneState',
  )
})

describe('ordered merge configuration', () => {
  test('normalizes absent rules and preserves written rule order', () => {
    expect(parseConfig(READY).landing).toEqual([])
    expect(
      parseConfig(`${READY}
[[merge]]
into = "root"
from = "node"
label = "release"
mode = "consent"
[[merge]]
mode = "auto"
`).landing,
    ).toEqual([{ into: 'root', from: 'node', label: 'release', mode: 'consent' }, { mode: 'auto' }])
  })

  test('rejects malformed rules with indexed diagnostics', () => {
    for (const body of [
      'mode = "manual"',
      'mode = "auto"\nfrom = "build"',
      'mode = "auto"\nlabel = " "',
      'mode = "auto"\ninto = ""',
      'mode = "auto"\nunknown = true',
      'from = "leaf"',
    ]) {
      expect(() => parseConfig(`${READY}\n[[landing]]\n${body}`)).toThrow('landing[0]')
    }
  })
})

for (const key of ['nodeIdleAfterSeconds', 'nodeIdlePollSeconds']) {
  test.each(['0', '-1', '1.5', '"120"', 'true'])(`policy.${key} rejects %s`, (value) => {
    expect(() => parseConfig(`${READY}\n[policy]\n${key} = ${value}\n`)).toThrow()
  })
}
describe('automatic upgrade configuration', () => {
  test('defaults old saved inputs, accepts opt-out and rejects unknown keys', () => {
    expect(parseConfig(READY).upgrade.automatic).toBe(true)
    expect(parseConfig(`${READY}\n[upgrade]\nautomatic=false\n`).upgrade.automatic).toBe(false)
    expect(() => parseConfig(`${READY}\n[upgrade]\ninterval=1\n`)).toThrow('interval')
  })
})

for (const kind of ['verify', 'finalize'] as const) {
  test(`${kind} rejects unsafe list and table names with a named diagnostic`, () => {
    for (const name of ['a/b', 'a\\b', 'a b', 'a:b', '../x', 'é', '.', '..']) {
      for (const listed of [true, false]) {
        const input = `${READY}\n[${kind}]\nsteps = ${JSON.stringify(listed ? [name] : [])}\n[${kind}.${JSON.stringify(name)}]\nkind = "agent"\nskill = "custom"\n`
        expect(() => parseConfig(input)).toThrow(name)
      }
    }
  })
  test(`${kind} accepts path-safe names including prototype keys`, () => {
    for (const name of ['Ab1', '.hidden', 'a.b_c-d', '__proto__']) {
      expect(() =>
        parseConfig(
          `${READY}\n[${kind}]\nsteps = [${JSON.stringify(name)}]\n[${kind}.${JSON.stringify(name)}]\nkind = "agent"\nskill = "custom"\n`,
        ),
      ).not.toThrow()
    }
  })
}

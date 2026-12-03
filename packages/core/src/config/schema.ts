import { accountSchema, selectAccount } from './accounts'
import { isSafeStepName } from '../context-directory'
/**
 * autobuild.toml schema (SPEC §16.1, D9): the one declarative per-repo config
 * file. Declarative, not executable — the kernel, dispatcher, CLI, and any
 * future tooling parse it without evaluating anything; commands are plain
 * shell strings.
 *
 * Strictness policy (§16.1): unknown top-level keys/tables and unknown keys
 * inside known tables are ERRORS — a typo must not silently disable a
 * verifier. Open maps ([commands], [roles], [workspace.config], and the named
 * [verify.<step>] and [finalize.<step>] table sets) are exempt by construction:
 * their keys are user-chosen names, while every value remains strictly
 * validated.
 */
import { z } from 'zod'
import { documentSchema, documentFields } from './reference-metadata'
import { landingRuleSchema } from './landing'
import { pathSelectorSchema } from './path-selectors'
export { landingRuleSchema, type LandingRule } from './landing'
import { normalizeServiceURL } from '../connection'
import { holdsState, ticketLifecycle } from '../ports/tickets/lifecycle'
import { prImageHostSchema } from '../ontology'
import { SANDBOX_FORBIDDEN_ENV } from '../ports/workspace/operator-sandbox'
import {
  runtimeProvisioningMap,
  runtimeProvisioningMissingMessage,
  sandboxForbiddenEnvMessage,
} from '../ports/workspace/provider-capabilities'
import { defineEntry, openMap, ownEntries, parseEntry } from '../open-map'
import { forwardIssues } from '../zod-issues'
import { compileEventGlobs } from '../events/globs'
import { displayName, effectiveRuntimeReferences, RESERVED_ROLE } from './roles'
import { normalizeProfileLabel, profileRoles } from './profiles'
import {
  createAssigneeUnsupported,
  GITHUB_CREATE_ASSIGNEE,
  GITHUB_READY_ASSIGNEE,
  LINEAR_READY_ASSIGNEE,
  readyAssigneeUnsupported,
} from './ready-assignee'
import { createLabelRefusal } from './create-labels'

// ── Open maps ────────────────────────────────────────────────────────────────

//
// Every open map below is parsed through `../open-map`, which keeps a
// user-chosen key intact instead of losing it to the prototype chain: the
// perfectly valid TOML table `[roles."__proto__"]` would otherwise vanish while
// parsing SUCCEEDS — never eagerly resolved, never dispatchable, and invisible
// to the unconsumed-key warning that exists to catch exactly this class of dead
// configuration (§9). A silent drop is the one outcome the strictness policy
// above rules out.
//
// The TOML parser already hands us null-prototype tables with the key intact,
// and `openMap` keeps it that way end to end.
//
// `[workspace.config]` is the one open map here whose keys are PLUGIN-owned
// rather than Autobuild-owned, which makes faithful pass-through more important
// rather than less. Autobuild cannot validate a key it does not interpret, so a
// dropped one is undetectable downstream: the plugin sees an absent key and
// cannot tell an operator who omitted it from one who declared it, then reports
// its own error against a table that plainly contains it.

/**
 * A section mixing ONE known key (`steps`) with an open set of named step
 * tables — the same preservation contract as `openMap`.
 *
 * Without it a valid `[verify."__proto__"]` table vanished before
 * cross-validation, which then reported "is listed in verify.steps but has no
 * [verify.__proto__] table" about a table sitting right there in the file. Loud
 * rather than silent, but a diagnostic that contradicts the source is its own
 * defect: §16.1 errors are feedback to whoever edits the file.
 */
function stepSection<T, C, S = string[]>(
  label: string,
  stepsSchema: z.ZodType<S>,
  tableSchema: z.ZodType<T>,
  compose: (steps: S, stepConfigs: Record<string, T>, policies: VerifyPolicies) => C,
  allowVerifyPolicies = false,
) {
  const afterReconcileSchema = z.boolean().default(true)
  const afterCleanRestackSchema = z.boolean().optional()
  const schema = z
    .unknown()
    .transform((input, ctx): C => {
      const stepConfigs: Record<string, T> = Object.create(null)
      let steps = stepsSchema.parse(undefined)
      const policies: VerifyPolicies = { afterReconcile: afterReconcileSchema.parse(undefined) }
      for (const [key, raw] of ownEntries(input, label, ctx)) {
        if (key === 'afterReconcile' && allowVerifyPolicies) {
          const parsed = afterReconcileSchema.safeParse(raw)
          if (parsed.success) policies.afterReconcile = parsed.data
          else forwardIssues(parsed.error.issues, ctx, [key])
          continue
        }
        if (key === 'afterCleanRestack' && allowVerifyPolicies) {
          const parsed = afterCleanRestackSchema.safeParse(raw)
          if (parsed.success) {
            if (parsed.data !== undefined) policies.afterCleanRestack = parsed.data
          } else forwardIssues(parsed.error.issues, ctx, [key])
          continue
        }
        if (key === 'steps') {
          const parsed = stepsSchema.safeParse(raw)
          if (parsed.success) steps = parsed.data
          else forwardIssues(parsed.error.issues, ctx, ['steps'])
          continue
        }
        const table = parseEntry(tableSchema, raw, key, ctx)
        if (table.ok) defineEntry(stepConfigs, key, table.value)
      }
      return compose(steps, stepConfigs, policies)
    })
    .prefault({})
  documentSchema(stepsSchema, {
    ...(allowVerifyPolicies
      ? {
          constraints:
            'Each name is nonempty; each grouped stage contains at least one nonempty name. Names must be unique within and across stages.',
        }
      : {}),
    description:
      (allowVerifyPolicies
        ? 'Ordered verify stages: a name is a singleton stage; a nonempty array runs its members concurrently. Names must be unique within and across stages. '
        : 'Ordered names of the configured step tables. ') +
      'Names contain only ASCII letters, digits, ., _ and -, excluding "." and "..". Every listed step must have a table and every table must be listed.',
  })
  documentSchema(tableSchema, {
    description:
      'Named step. Select exactly one strict variant using kind; command belongs only to check, skill only to agent.',
  })
  documentSchema(afterReconcileSchema, {
    description:
      'Whether verification runs after reconciliation. A step override takes precedence.',
  })
  documentSchema(afterCleanRestackSchema, {
    default: 'false (omission is preserved)',
    description:
      'Whether verification re-runs on the restacked head after a clean awaiting-landing restack of a root-targeting leaf, before it lands. A step override takes precedence.',
  })
  return documentSchema(schema, {
    structure: {
      kind: 'steps',
      steps: stepsSchema,
      table: tableSchema,
      ...(allowVerifyPolicies
        ? { afterReconcile: afterReconcileSchema, afterCleanRestack: afterCleanRestackSchema }
        : {}),
    },
  })
}

/** Repository-wide verify policy scalars parsed beside `steps`. */
interface VerifyPolicies {
  afterReconcile: boolean
  /** Present only when the source sets it, preserving configuration identity. */
  afterCleanRestack?: boolean
}

// ── [pr] / [pr.imageHost] ────────────────────────────────────────────────────

/** Optional public GitHub release used for review-window image copies.
 * Omission is intentionally `undefined`: hosting is off by default. */
export const imageHostSchema = prImageHostSchema

documentFields(imageHostSchema, {
  provider: 'Select the GitHub release adapter.',
  repository: 'Public repository containing the existing review release.',
  releaseId: 'Numeric id of an existing published, mutable release.',
})
export type ImageHostConfig = z.infer<typeof imageHostSchema>

export const prSchema = z.strictObject({
  imageHost: imageHostSchema.optional(),
})

documentFields(prSchema, {
  imageHost:
    'Copy attached images to a temporary public review location so they can render inline.',
})
export type PrConfig = z.infer<typeof prSchema>

// ── [workspace] ─────────────────────────────────────────────────────────────

const envNameSchema = z
  .string()
  .regex(/^[A-Za-z_][A-Za-z0-9_]*$/, 'must be a nonblank environment variable name')

/** Strict built-in Vercel configuration. Values are operational policy only;
 * credentials are referenced by variable name and never accepted as literals. */
const nonblankProvisioningString = (field: string) =>
  z.string().refine((value) => value.trim().length > 0, `${field} must be nonblank`)

/** Default and ceiling for one declared Vercel provisioning step's timeout.
 * The ceiling stays under the ~15-minute request timeout Bun's native fetch
 * puts on the SDK's command long-poll. */
export const VERCEL_PROVISIONING_STEP_TIMEOUT_DEFAULT_SECONDS = 600
export const VERCEL_PROVISIONING_STEP_TIMEOUT_MAX_SECONDS = 840

export const vercelProvisioningStepSchema = z.strictObject({
  name: nonblankProvisioningString('provisioning step name'),
  command: nonblankProvisioningString('provisioning step command'),
  timeoutSeconds: z
    .number()
    .int()
    .min(1)
    .max(VERCEL_PROVISIONING_STEP_TIMEOUT_MAX_SECONDS)
    .optional(),
})

documentFields(vercelProvisioningStepSchema, {
  name: 'Unique provisioning step name. Must contain a non-whitespace character.',
  command:
    'Shell command executed in declaration order during provisioning. Must contain a non-whitespace character.',
  timeoutSeconds: `Optional per-step timeout in seconds (default ${VERCEL_PROVISIONING_STEP_TIMEOUT_DEFAULT_SECONDS}, at most ${VERCEL_PROVISIONING_STEP_TIMEOUT_MAX_SECONDS}). The sandbox kills the step when it elapses, and provisioning fails with the step name, command, elapsed time, and output so far.`,
})
export type VercelProvisioningStep = z.infer<typeof vercelProvisioningStepSchema>

const vercelUniversalImageSchema = z
  .string()
  .refine(
    (image) =>
      /^vercel\/sandbox\/universal(?::[A-Za-z0-9_][A-Za-z0-9._-]{0,127}|@sha256:[0-9a-f]{64})?$/.test(
        image,
      ),
    'Autobuild Bun provisioning is validated only on the vercel/sandbox/universal managed image; use its bare name, a tag, or a sha256 digest containing exactly 64 lowercase hexadecimal characters',
  )

export const runtimeProvisioningEntrySchema = z.strictObject({
  install: z.string().refine((value) => value.trim().length > 0, 'install must be nonblank'),
  preflight: z.string().refine((value) => value.trim().length > 0, 'preflight must be nonblank'),
})

documentFields(runtimeProvisioningEntrySchema, {
  install:
    "required nonblank shell command; use an immutable package version, digest, or commit; also reruns in place when the runtime's preflight fails at a relaunch, so it must be safe to run over an existing install",
  preflight: 'required nonblank shell command; verify the expected executable and exact version',
})
documentSchema(runtimeProvisioningEntrySchema, {
  description:
    'Installation and preflight commands for an effective runtime. Every effective role or alternate runtime must have an entry.',
})
export type RuntimeProvisioningEntry = z.infer<typeof runtimeProvisioningEntrySchema>

export const runtimeProvisioningSchema = openMap(
  '[workspace.config.runtimeProvisioning]',
  runtimeProvisioningEntrySchema,
  { keys: 'nonblank' },
)

export const vercelSandboxConfigSchema = z
  .strictObject({
    image: vercelUniversalImageSchema.default('vercel/sandbox/universal:latest'),
    vcpus: z.number().int().min(1).max(32).default(4),
    timeoutSeconds: z.number().int().min(60).max(86_400),
    /** Deadline for each provider acknowledgement; distinct from VM lifetime. */
    operationTimeoutMs: z.number().int().min(1_000).max(300_000).default(30_000),
    /** Ceiling for one stopped-sandbox recovery: explicit resume plus guest git. */
    recoveryTimeoutMs: z.number().int().min(1_000).max(600_000).default(120_000),
    /** Billing safety net: snapshots created for this environment expire after
     * this duration instead of the provider's 30-day default. Absent means the
     * provider default. */
    snapshotExpirationSeconds: z.number().int().min(300).max(2_592_000).optional(),
    region: z.string().min(1).optional(),
    failoverRegions: z.array(z.string().min(1)).default([]),
    environmentVariables: z.array(envNameSchema).default([]),
    provisioning: z.array(vercelProvisioningStepSchema).default([]),
    runtimeProvisioning: runtimeProvisioningSchema,
    gitUsernameEnv: envNameSchema.optional(),
    gitPasswordEnv: envNameSchema.optional(),
  })
  .superRefine((value, ctx) => {
    const unique = (entries: readonly string[], path: string) => {
      const seen = new Set<string>()
      entries.forEach((entry, index) => {
        if (seen.has(entry))
          ctx.addIssue({
            code: 'custom',
            path: [path, index],
            message: `duplicate environment variable ${JSON.stringify(entry)}`,
          })
        seen.add(entry)
      })
    }
    unique(value.environmentVariables, 'environmentVariables')
    unique(value.failoverRegions, 'failoverRegions')
    const provisioningNames = new Map<string, number>()
    value.provisioning.forEach((step, index) => {
      const first = provisioningNames.get(step.name)
      if (first !== undefined) {
        ctx.addIssue({
          code: 'custom',
          path: ['provisioning', index, 'name'],
          message: `duplicate provisioning step name ${JSON.stringify(step.name)} — first declared at provisioning[${first}].name`,
        })
      } else {
        provisioningNames.set(step.name, index)
      }
    })
    if (value.region !== undefined && value.failoverRegions.includes(value.region)) {
      ctx.addIssue({
        code: 'custom',
        path: ['failoverRegions'],
        message: 'failover regions must not include the primary region',
      })
    }
    if ((value.gitUsernameEnv === undefined) !== (value.gitPasswordEnv === undefined)) {
      ctx.addIssue({
        code: 'custom',
        path: ['gitPasswordEnv'],
        message: 'gitUsernameEnv and gitPasswordEnv must be configured together',
      })
    }
    for (const [key, name] of [
      ['gitUsernameEnv', value.gitUsernameEnv],
      ['gitPasswordEnv', value.gitPasswordEnv],
    ] as const) {
      if (name !== undefined && value.environmentVariables.includes(name)) {
        ctx.addIssue({
          code: 'custom',
          path: [key],
          message:
            'private repository clone credentials must not be exposed as runtime environment variables',
        })
      }
      if (
        name !== undefined &&
        /^(?:GITHUB_TOKEN|GH_TOKEN|VERCEL_(?:TOKEN|OIDC_TOKEN|TEAM_ID|PROJECT_ID))$/.test(name)
      ) {
        ctx.addIssue({
          code: 'custom',
          path: [key],
          message:
            'private repository read credentials must be separate from Forge and Vercel credentials',
        })
      }
    }
  })

documentFields(vercelSandboxConfigSchema, {
  image: 'Managed image used to provision the workspace.',
  vcpus:
    'Virtual CPUs allocated to each workspace; provider account limits may further restrict allocation.',
  timeoutSeconds:
    'VM/session lifetime in seconds and abrupt-orphan bound. Provider plan limits also apply.',
  operationTimeoutMs:
    'Deadline in milliseconds for each provider acknowledgement, independent of session lifetime.',
  recoveryTimeoutMs:
    'Ceiling in milliseconds for one stopped-sandbox recovery: an explicit cold resume plus the guest git work that follows it, including a push. A bounded invocation starts a recovery when a realistic resume (about 45 s) plus its cleanup reserve still fits, and its deadline bounds the recovery further. Separate from operationTimeoutMs.',
  snapshotExpirationSeconds:
    'Snapshot expiration in seconds. Omission uses the provider expiration policy.',
  region: 'Primary region; omission uses the provider region selection.',
  failoverRegions:
    'Ordered alternative regions used if the primary region cannot provision a workspace.',
  environmentVariables:
    'unique API-credential variable names copied into runtime and agent/check commands',
  provisioning:
    'ordered strict inline tables `{ name, command, timeoutSeconds? }`; names and commands are nonblank and names are unique',
  runtimeProvisioning:
    'open map keyed by every effective role/alternate runtime; each entry requires `install` and `preflight`',
  gitUsernameEnv:
    'optional variable name for the dedicated read-only clone username; requires `gitPasswordEnv`',
  gitPasswordEnv:
    'optional variable name for the dedicated read-only clone password; requires `gitUsernameEnv`',
})
documentSchema(vercelSandboxConfigSchema, {
  description: 'Strict Vercel workspace provisioning configuration.',
  constraints:
    'Environment variable and failover region lists must be unique. Failovers exclude the primary region. Provisioning names must be unique. Clone credential names must be configured together, excluded from runtime environmentVariables, and separate from Forge and Vercel credentials.',
})
type NormalizedVercelSandboxConfig = z.infer<typeof vercelSandboxConfigSchema>
/** Direct provider construction remains source-compatible; schema-parsed
 * production config always materializes operationTimeoutMs. */
export type VercelSandboxConfig = Omit<
  NormalizedVercelSandboxConfig,
  'operationTimeoutMs' | 'recoveryTimeoutMs' | 'provisioning' | 'runtimeProvisioning'
> & {
  operationTimeoutMs?: number
  recoveryTimeoutMs?: number
  /** Optional only for source compatibility with direct adapter construction;
   * schema-loaded repository configuration always materializes this list. */
  provisioning?: VercelProvisioningStep[]
  /** Optional only for source compatibility in direct adapter construction;
   * parsed production configuration always materializes this map. */
  runtimeProvisioning?: NormalizedVercelSandboxConfig['runtimeProvisioning']
}

/** Workspace selector. The host validates the selector envelope; plugin nested
 * config remains open, while built-in config is validated by configSchema. */
export const workspaceSchema = z.strictObject({
  provider: z
    .string()
    .refine(
      (value) => value.trim().length > 0,
      '[workspace].provider must be a nonblank provider name',
    )
    .default('git-worktree'),
  config: openMap(
    '[workspace.config]',
    documentSchema(z.unknown(), {
      description:
        'Plugin-owned value passed through unchanged. Builtin providers validate their own declared schema.',
    }),
    { keys: 'any' },
  ),
})

documentFields(workspaceSchema, {
  provider:
    'Select the provider used for provisioning, recovery, PR epilogue working-directory calls, and release.',
  config:
    'Adapter-specific declarative configuration passed unchanged to the selected plugin factory.',
})
export type WorkspaceConfig = z.infer<typeof workspaceSchema>

/**
 * The parse-time subset of workspace-provider behavior a builtin declares
 * (AUT-516). This table lives in `config/schema.ts` because the
 * `[workspace.config]` validation runs inside `configSchema`'s
 * `superRefine` — at parse time, long before plugins load, in processes that
 * never touch the registry. The full capability objects (including the
 * registry-seam declarations) are assembled in
 * `ports/workspace/builtin-capabilities.ts`, which takes this subset from
 * here — a parity now enforced by
 * `ports/workspace/builtin-capabilities.test.ts` (AUT-573), so a builtin
 * added to only one table fails tests rather than compiling silently. The
 * construction-site refusal text differs by design from the
 * parse-site one, so it is NOT copied from this table.
 */
export interface WorkspaceProviderConfigDeclaration {
  /** Strict schema applied to `[workspace.config]`. A builtin declaration
   * carries EXACTLY ONE of `configSchema` / `configRefusalMessage`: when the
   * schema is absent, the declaration must carry `configRefusalMessage` for
   * nonempty provider config to be refused (the neither-key side is pinned by
   * the AUT-565 test in config.integration.test.ts), and carrying BOTH is forbidden —
   * `configSchema`'s superRefine checks `configRefusalMessage` first, so the
   * refusal branch would win and the schema would silently never apply (the
   * both-keys side is pinned by its sibling test). Providers absent from
   * `BUILTIN_WORKSPACE_PROVIDER_CONFIG` are plugin-owned pass-throughs and
   * are never refused here. */
  configSchema?: z.ZodType
  /** Parse-site refusal text for a provider that rejects `[workspace.config]`
   * outright. This is the sole parse-site refusal key: a declaration without
   * it never refuses `[workspace.config]` here, with or without a schema.
   * Distinct from the capability's construction-site `configRefusal`. */
  configRefusalMessage?: string
  /** Referenced runtimes must have `[workspace.config.runtimeProvisioning]`
   * entries (checked only once roles, verify, and finalize are all present). */
  requireRuntimeProvisioning?: boolean
  /** Names added to the operator-sandbox forbidden-forwarding set beyond
   * `SANDBOX_FORBIDDEN_ENV`. */
  sandboxForbiddenEnv?: readonly string[]
}

/** Parse-time behavior of every builtin workspace provider, keyed by the
 * provider name an operator writes in `[workspace].provider`. No provider
 * name appears in any validation branch — every check reads this table. */
export const BUILTIN_WORKSPACE_PROVIDER_CONFIG: ReadonlyMap<
  string,
  WorkspaceProviderConfigDeclaration
> = new Map([
  [
    'git-worktree',
    {
      configRefusalMessage:
        '[workspace.config] is not supported by the builtin "git-worktree" provider — remove it or select a plugin workspace provider',
    },
  ],
  [
    'vercel-sandbox',
    {
      configSchema: vercelSandboxConfigSchema,
      requireRuntimeProvisioning: true,
      // Its credentials are already in SANDBOX_FORBIDDEN_ENV.
      sandboxForbiddenEnv: [],
    },
  ],
])

// ── [commands] ───────────────────────────────────────────────────────────────
//
// Open map of deterministic verbs the kernel may run. `setup`, `lint`,
// `typecheck`, `test` are conventions, not required keys (§16.1).

export const commandsSchema = openMap(
  '[commands]',
  documentSchema(z.string().min(1), {
    description: 'Named deterministic shell command.',
  }),
)
export type Commands = z.infer<typeof commandsSchema>

// ── [[generated]] ────────────────────────────────────────────────────────────
//
// Generated outputs a declared command rebuilds. A restack replay whose
// conflicts are all declared here is regenerated instead of reconciled by an
// agent. Absence (not an empty default) preserves serialized config identity.

export const generatedEntrySchema = z.strictObject({
  paths: z
    .array(pathSelectorSchema)
    .min(1, 'paths must contain at least one repository-relative glob'),
  command: z
    .string()
    .refine((value) => value.trim().length > 0, 'command must be a nonblank shell command'),
})

documentFields(generatedEntrySchema, {
  paths:
    'Generated files this entry owns. When selectors of several entries match a file, the first entry in declaration order owns it.',
  command:
    'Shell command, run with `sh -c` from the workspace root after `[commands].setup`, that rebuilds every file this entry owns.',
})
export type GeneratedEntry = z.infer<typeof generatedEntrySchema>

// ── [verify.<step>] ──────────────────────────────────────────────────────────

export {
  pathSelectorError as verifyPathGlobError,
  pathSelectorSchema as verifyPathGlobSchema,
} from './path-selectors'

const verifyApplicabilityShape = {
  /** Absence preserves historical serialized configuration identity. */
  failFast: documentSchema(z.boolean().optional(), {
    default: 'false (omission is preserved)',
  }),
  afterReconcile: z.boolean().optional(),
  afterCleanRestack: z.boolean().optional(),
  /** Any-match positive path selectors; absent means unconditional. */
  paths: z
    .array(pathSelectorSchema)
    .min(1, 'paths must contain at least one repository-relative glob')
    .optional(),
  /** Explicit mandatory-gate guard: true takes precedence over paths and a
   * plan may not deselect the step. */
  always: z.boolean().optional(),
}

export const verifyCheckStepSchema = z.strictObject({
  /** Deterministic: command + pass/fail (§16.1). */
  kind: z.literal('check'),
  /** Ref into [commands] — cross-validated below. */
  command: z.string().min(1),
  ...verifyApplicabilityShape,
})

documentFields(verifyCheckStepSchema, {
  kind: 'Select the strict step variant. Fields from another variant are rejected.',
  command:
    'Name of an existing command in [commands]; required for check steps and forbidden for agent steps.',
  afterReconcile:
    'Step override wins over `[verify].afterReconcile`; false skips this step after reconciliation only.',
  afterCleanRestack:
    'Step override wins over `[verify].afterCleanRestack`; true re-runs this step on the restacked head after a clean awaiting-landing restack of a root-targeting leaf, false records it skipped.',
  failFast: 'Cancel unfinished members of this stage when this step fails. Defaults to false.',
  paths: 'Apply only when at least one changed path matches. Available to both variants.',
  always:
    '`true` makes the step mandatory in plan selection and bypasses path gating. Available to both variants.',
})

export const verifyAgentStepSchema = z.strictObject({
  /** Agent-verify: skill + verdict schema (§16.1). */
  kind: z.literal('agent'),
  skill: z.string().min(1),
  ...verifyApplicabilityShape,
})

documentFields(verifyAgentStepSchema, {
  kind: 'Select the strict step variant. Fields from another variant are rejected.',
  skill: 'Exact installed skill name; required for agent steps and forbidden for check steps.',
  afterReconcile:
    'Step override wins over `[verify].afterReconcile`; false skips this step after reconciliation only.',
  afterCleanRestack:
    'Step override wins over `[verify].afterCleanRestack`; true re-runs this step on the restacked head after a clean awaiting-landing restack of a root-targeting leaf, false records it skipped.',
  failFast: 'Cancel unfinished members of this stage when this step fails. Defaults to false.',
  paths: 'Apply only when at least one changed path matches. Available to both variants.',
  always:
    '`true` makes the step mandatory in plan selection and bypasses path gating. Available to both variants.',
})

export const verifyStepConfigSchema = z.discriminatedUnion('kind', [
  verifyCheckStepSchema,
  verifyAgentStepSchema,
])
export type VerifyStepConfig = z.infer<typeof verifyStepConfigSchema>

export interface VerifyConfig {
  afterReconcile: boolean
  /** Repository default for clean-restack re-verification; absent means false. */
  afterCleanRestack?: boolean
  /** Step order — each entry names a `verify:<step>` phase (§15.2.1). */
  steps: string[]
  /** Present only when the source contains grouped entries. */
  stages?: string[][]
  /** The [verify.<step>] tables, keyed by step name. */
  stepConfigs: Record<string, VerifyStepConfig>
}

/**
 * [verify] mixes known scalars (`steps`, `afterReconcile`, `afterCleanRestack`) with per-step
 * subtables, so it cannot be a strictObject; every other key is
 * validated as a step table — nothing passes through loosely, and no step name
 * is lost to the prototype chain (see `stepSection`).
 */
export const verifySectionSchema = stepSection(
  '[verify]',
  z
    .array(
      z.union([
        z.string().min(1),
        z.array(z.string().min(1)).min(1, 'verify stage must not be empty'),
      ]),
    )
    .default([]),
  verifyStepConfigSchema,
  (entries, stepConfigs, { afterReconcile, afterCleanRestack }): VerifyConfig => ({
    steps: entries.flat(),
    stepConfigs,
    afterReconcile,
    ...(afterCleanRestack !== undefined ? { afterCleanRestack } : {}),
    ...(entries.some(Array.isArray)
      ? {
          stages: entries.map((entry) => (typeof entry === 'string' ? [entry] : entry)),
        }
      : {}),
  }),
  true,
)

/** Historical configurations have singleton stages without additional metadata. */
export function verifyStages(config: VerifyConfig): readonly (readonly string[])[] {
  return config.stages ?? config.steps.map((step) => [step])
}

// ── [finalize.<step>] ────────────────────────────────────────────────────────

/** Finalize steps deliberately omit verify-only applicability fields. */
export const finalizeCheckStepSchema = z.strictObject({
  kind: z.literal('check'),
  /** Ref into [commands] — cross-validated below. */
  command: z.string().min(1),
})

documentFields(finalizeCheckStepSchema, {
  kind: 'Select the strict step variant. Fields from another variant are rejected.',
  command:
    'Name of an existing command in [commands]; required for check steps and forbidden for agent steps.',
})

export const finalizeAgentStepSchema = z.strictObject({
  kind: z.literal('agent'),
  /** Exact installed skill name passed to the configured runtime. */
  skill: z.string().min(1),
})

documentFields(finalizeAgentStepSchema, {
  kind: 'Select the strict step variant. Fields from another variant are rejected.',
  skill: 'Exact installed skill name; required for agent steps and forbidden for check steps.',
})

export const finalizeStepConfigSchema = z.discriminatedUnion('kind', [
  finalizeCheckStepSchema,
  finalizeAgentStepSchema,
])
export type FinalizeStepConfig = z.infer<typeof finalizeStepConfigSchema>

export interface FinalizeConfig {
  /** Ordered, failure-tolerant post-steps (§5). */
  steps: string[]
  /** The [finalize.<step>] tables, keyed by logical step name. */
  stepConfigs: Record<string, FinalizeStepConfig>
}

/** Like [verify], [finalize] mixes `steps` with a strict named table set. */
export const finalizeSectionSchema = stepSection(
  '[finalize]',
  z.array(z.string().min(1, 'finalize.steps entries must be nonempty step names')).default([]),
  finalizeStepConfigSchema,
  (steps, stepConfigs): FinalizeConfig => ({ steps, stepConfigs }),
)

// ── [roles] ──────────────────────────────────────────────────────────────────
//
// Open map: role → fields on the runtime, model, and args axes (SPEC §9,
// §16.1). The reserved `default` entry is the raw inheritance base and must
// name a runtime; registry-aware enforcement lives in the eager resolver;
// every other role overrides it independently per field. Registry-dependent
// compatibility validation happens in the eager runtime resolver, because the
// config loader does not know the injected runtime registry.

const roleArgsSchema = z.array(z.string().min(1))

const runtimeAxesSchema = z.strictObject({
  account: z.string().min(1).regex(/\S/).optional(),
  runtime: z.string().min(1).optional(),
  model: z.string().min(1).optional(),
  args: roleArgsSchema.optional(),
  // Deprecated compatibility field. It remains schema-valid but is a warning-only no-op.
  extensions: z.array(z.string().min(1)).optional(),
})

documentFields(runtimeAxesSchema, {
  account:
    'Named billing account; inherits independently. Claude selects the sole subscription account when omitted.',
  runtime: 'Select an agent adapter.',
  model:
    'Select the exact model. Codex uses unqualified `gpt-*`; Antigravity uses unqualified `gemini-*`, `claude-*` or `gpt-*` slugs; Pi ids are provider-qualified.',
  args: 'Ordered extra CLI argv tokens applied to every phase and tool-free one-shot invocation. A supplied list replaces, rather than unions with, the inherited list.',
  extensions:
    'Compatibility-only field. Dispatch warns for each declaring role; migrate explicit runtime options to `args`.',
})

export const roleSchema = runtimeAxesSchema.extend({
  // Wall-clock budget for each session dispatched through this logical role.
  // Absent ⇒ inherit [roles.default], then [policy].sessionBudgetSeconds.
  // Alternates deliberately use runtimeAxesSchema: one logical role owns one
  // budget regardless of which provider target executes the attempt.
  sessionBudgetSeconds: z.number().int().positive().optional(),
  // Extra CLI arguments. Absent ⇒ inherit [roles.default].args; a declared
  // list, including [], replaces the default wholesale rather than unioning.
  args: roleArgsSchema.optional(),
  // Deprecated compatibility field. It is accepted only so dispatch can emit
  // a migration diagnostic; it has no effect on runtime resolution.
  extensions: z.array(z.string().min(1)).optional(),
  // Ordered failure-triggered execution targets. Absent ⇒ inherit the base
  // list; a declared list (including []) replaces it wholesale. Each strict
  // entry overlays the concrete role's resolved primary axes.
  alternates: z.array(runtimeAxesSchema).optional(),
})

documentFields(roleSchema, {
  account:
    'Named billing account; inherits independently. Claude selects the sole subscription account when omitted.',
  runtime: 'Select an agent adapter.',
  model:
    'Select the exact model. Codex uses unqualified `gpt-*`; Antigravity uses unqualified `gemini-*`, `claude-*` or `gpt-*` slugs; Pi ids are provider-qualified.',
  args: 'Ordered extra CLI argv tokens applied to every phase and tool-free one-shot invocation. A supplied list replaces, rather than unions with, the inherited list.',
  extensions:
    'Compatibility-only field. Dispatch warns for each declaring role; migrate explicit runtime options to `args`.',
  sessionBudgetSeconds:
    'Active-time budget for each build phase session routed through this logical role. Suspended intervals are excluded; native continuation retains the original ceiling and accumulated active time. One budget covers the primary and every alternate target.',
  alternates:
    "Failure-triggered execution targets (provider failures and a runtime whose CLI is not installed). A role's list replaces the inherited list wholesale; each entry overlays that role's effective primary axes. `extensions` is accepted there only as the same deprecated no-op.",
})
documentSchema(roleSchema, {
  description:
    'Named role inheriting each omitted axis from roles.default. The default role must name a registered runtime.',
})
documentSchema(roleSchema.shape.runtime, {
  constraints:
    'Required on roles.default by runtime resolution; other roles inherit it. Must name a registered runtime.',
})
documentSchema(roleSchema.shape.model, {
  constraints:
    'Omission inherits the base model, otherwise uses the selected runtime default. Must be compatible with that runtime.',
})
documentSchema(roleSchema.shape.args, {
  constraints:
    'Omission inherits the base list, otherwise resolves to an empty list; an explicit list replaces it.',
})
documentSchema(roleSchema.shape.sessionBudgetSeconds, {
  constraints:
    'Omission inherits roles.default.sessionBudgetSeconds, otherwise policy.sessionBudgetSeconds.',
})
documentSchema(roleSchema.shape.alternates, {
  constraints:
    'Omission inherits the base alternate list, otherwise resolves to an empty list; each alternate overlays the resolved primary axes.',
})
export type RoleConfig = z.infer<typeof roleSchema>

// ── [profiles] ───────────────────────────────────────────────────────────────
//
// Open map: profile → one ticket label plus role entries (SPEC §9). A build
// whose ticket carries the label at claim resolves its roles through this
// overlay. Label uniqueness, nonblank labels, the refused `default` entry and
// overlaid account selection are cross-validated in configSchema below;
// runtime and model compatibility is checked by the eager resolver.

const profileRoleSchema = roleSchema.extend({
  // A distinct field schema so its reference names the profile inheritance
  // order; the repository role's own budget sits between the entry and default.
  sessionBudgetSeconds: z.number().int().positive().optional(),
})
documentSchema(profileRoleSchema.shape.sessionBudgetSeconds, {
  description:
    'Active-time budget for each build phase session routed through this role in a profiled build. Suspended intervals are excluded; native continuation retains the original ceiling and accumulated active time. One budget covers the primary and every alternate target.',
  constraints:
    'Omission inherits roles.<role>.sessionBudgetSeconds, then roles.default.sessionBudgetSeconds, otherwise policy.sessionBudgetSeconds.',
})
documentSchema(profileRoleSchema, {
  description:
    "Role override for builds whose ticket carries the profile's label. Omitted fields inherit `[roles.<role>]`, then `[roles.default]`; a declared alternates list, including [], replaces the inherited list.",
})

const profileSchema = z.strictObject({
  label: z.string(),
  roles: openMap('[profiles.<name>.roles]', profileRoleSchema),
})
documentFields(profileSchema, {
  label:
    "Ticket label that selects this profile, matched case-insensitively after trimming. A ticket carrying two profiles' labels is not claimed.",
  roles:
    'Role entries this profile overrides. Any role name is accepted except the reserved default.',
})
documentSchema(profileSchema.shape.label, {
  constraints: 'Nonblank; unique across profiles after trimming and case folding.',
})
documentSchema(profileSchema.shape.roles, {
  constraints: 'An entry named default is refused',
})
documentSchema(profileSchema, {
  description:
    "Named role profile. The build's profile is fixed when its ticket is claimed; the profile's contents are read at each session boundary.",
})

// ── [policy] ─────────────────────────────────────────────────────────────────

const DISPATCH_LEASE_PAIR_MESSAGE =
  'policy.dispatchLeaseTimeoutSeconds and policy.dispatchLeaseRenewalSeconds must be positive integers, with dispatchLeaseRenewalSeconds less than dispatchLeaseTimeoutSeconds'

export const policySchema = z.strictObject({
  upgradeDrainSeconds: z.number().int().positive().default(900),
  /** Repository dispatch lease lifetime without renewal (SPEC §12). */
  dispatchLeaseTimeoutSeconds: z
    .number()
    .int(DISPATCH_LEASE_PAIR_MESSAGE)
    .positive(DISPATCH_LEASE_PAIR_MESSAGE)
    .default(60),
  /** Interval between repository dispatch lease renewals; below the timeout. */
  dispatchLeaseRenewalSeconds: z
    .number()
    .int(DISPATCH_LEASE_PAIR_MESSAGE)
    .positive(DISPATCH_LEASE_PAIR_MESSAGE)
    .default(20),
  /** Wall-clock bound for an agent phase session; roles may override it. */
  sessionBudgetSeconds: z.number().int().positive().default(3600),
  /** Same-finding survival threshold before auto-escalate (§10, §15.4). */
  stallRounds: z.number().int().positive().default(3),
  maxVerifyAttempts: z.number().int().positive().default(3),
  /** Consecutive dispatch failures before human intervention is required. */
  maxDispatchAttempts: z.number().int().positive().default(3),
  /** Consecutive workspace setup failures before human intervention is required. */
  maxSetupAttempts: z.number().int().positive().default(3),
  /** Consecutive provider lifecycle failures before a setup-targeted escalation; a `retry` answer from any operator, agent or human, re-arms the budget. */
  maxInfrastructureAttempts: z.number().int().positive().default(3),
  maxReconcileAttempts: z.number().int().positive().default(3),
  /** converge's `maxRounds` for the review loops (SPEC §10). */
  maxReviewRounds: z.number().int().positive().default(6),
  /** Unclaimed observation occurrences required to start one harvest run. */
  harvestThreshold: z.number().int().positive().default(5),
  /** Merged builds after the oldest observation that start harvest; zero disables drift. */
  janitorFailureAttentionSeconds: z.number().int().positive().default(600),
  janitorFailureEscalationSeconds: z.number().int().positive().default(3600),
  nodeIdleAfterSeconds: z.number().int().positive().default(600),
  nodeIdlePollSeconds: z.number().int().positive().default(120),
  janitorBackoffMaxSeconds: z.number().int().positive().default(300),
  /** Longest a work build goes without a janitor visit when nothing wakes it (#1493). */
  dispatchBackstopSeconds: z.number().int().positive().default(3600),
  /** Interval between forge safety polls while GitHub webhook delivery is verified (#1509). */
  forgeSafetyPollSeconds: z.number().int().positive().default(600),
  harvestMaxDrift: z.number().int().nonnegative().default(3),
  /** Open unmerged root PRs at which high, normal and low intake pauses; unset disables backpressure. */
  maxOpenPrs: z.number().int().positive().optional(),
  /** Open unmerged root PRs at or below which paused intake resumes; defaults to `maxOpenPrs - 1`. */
  resumeOpenPrs: z.number().int().nonnegative().optional(),
  /** Leave PRs whose active landing command is `hold` out of the backpressure count. */
  excludeHeldOpenPrs: z.boolean().default(false),
})

documentFields(policySchema, {
  upgradeDrainSeconds:
    'Deadline for a retiring generation, relative to handoff start; hot-reloaded during drain.',
  dispatchLeaseTimeoutSeconds:
    "How long the repository dispatch lease survives without renewal. A dispatcher that stalls longer reclaims it on waking unless another run took it; a standby takes over a dead holder within this bound. A change takes effect at the dispatcher's next tick.",
  dispatchLeaseRenewalSeconds:
    'Interval between repository dispatch lease renewals; adopted together with the timeout.',
  sessionBudgetSeconds:
    'Active-time bound for each build agent session unless its logical role overrides it. Native continuation retains the original ceiling; suspension does not consume it.',
  stallRounds: 'Escalate when the same review finding survives this many rounds.',
  maxVerifyAttempts: 'Bound failure-driven verify \u2192 implement retry cycles.',
  maxDispatchAttempts:
    'Bound consecutive dispatch failures before a setup-targeted `dispatch-failure-limit` escalation.',
  maxSetupAttempts:
    'Bound consecutive workspace setup failures before a setup-targeted policy escalation.',
  maxInfrastructureAttempts:
    'Bound consecutive provision/start/wait/cleanup failures before a setup-targeted policy escalation; a `retry` answer from your operator agent or you re-arms this budget. Provisioning abandoned at a recorded dispatcher teardown never consumes it.',
  maxReconcileAttempts:
    'Bound completed reconciles that leave the PR conflicted against an unchanged authoritative base. Moving-base races do not consume the bound.',
  maxReviewRounds:
    'Default bound for each plan/review and implement/review convergence loop. Your agent may replace it for one parked build loop and current spec revision with `ab answer --review-round-ceiling`; other builds are unaffected.',
  harvestThreshold: 'New unclaimed observation occurrences needed to start one harvest run.',
  janitorFailureAttentionSeconds: 'Consecutive janitor failure duration before build attention.',
  janitorFailureEscalationSeconds:
    'Consecutive janitor failure duration before the build raises one escalation; the janitor keeps retrying.',
  nodeIdleAfterSeconds: 'Quiet period before opened integration nodes enter idle polling.',
  nodeIdlePollSeconds: 'Interval between idle node checks; durable activity wakes the next tick.',
  janitorBackoffMaxSeconds: 'Cap on exponential janitor retry delay, starting at 30 seconds.',
  dispatchBackstopSeconds:
    'Longest a work build goes without a janitor visit when nothing wakes it or makes it due; the dispatcher sweeps every work build from digests once per interval.',
  forgeSafetyPollSeconds:
    "Interval between forge safety polls of a build that waits on the forge, while the repository's GitHub webhook delivery is verified. Unverified, degraded or non-GitHub delivery polls every pass.",
  harvestMaxDrift:
    'Other builds merged after the oldest unclaimed observation needed to start a run; `0` disables drift.',
  maxOpenPrs:
    'Open unmerged root build PRs (leaves and integration nodes) at which the dispatcher stops ordinary ready-queue claims of `high`, `normal` and `low` tickets. In-flight work, reconciles, landings, `urgent` claims and every `ab start` (`tickets.start`) request continue, subject to capacity and repository pause. Unset disables open-PR backpressure.',
  resumeOpenPrs:
    'Open root PR count at or below which paused high, normal and low intake resumes; defaults to `maxOpenPrs - 1`. Reaching `maxOpenPrs` takes precedence, so when this equals `maxOpenPrs` intake stays paused at that count and resumes once the count falls below `maxOpenPrs`. Inert without `maxOpenPrs`.',
  excludeHeldOpenPrs:
    'Leave PRs whose active landing command is `hold` out of the open-PR backpressure count. Inert without `maxOpenPrs`.',
})
documentSchema(policySchema.shape.dispatchLeaseTimeoutSeconds, {
  constraints: 'Must be greater than `dispatchLeaseRenewalSeconds`.',
})
documentSchema(policySchema.shape.dispatchLeaseRenewalSeconds, {
  constraints: 'Must be less than `dispatchLeaseTimeoutSeconds`.',
})
documentSchema(policySchema.shape.resumeOpenPrs, {
  constraints: 'Must not exceed `maxOpenPrs`.',
})
export type PolicyConfig = z.infer<typeof policySchema>

// ── [tickets] ────────────────────────────────────────────────────────────────
//
// Which TicketSource the dispatcher drives and the source-vocabulary states
// that govern its lifecycle (§3.2, §3.3, §13). Declarative only: the Linear
// API key comes from the LINEAR_API_KEY environment variable, never from this
// file.

export const ticketsInputSchema = z.strictObject({
  url: z.string().optional(),
  /** Builtin or plugin-registered TicketSource name. Registry membership is
   * validated after configured plugins load. */
  source: z
    .string()
    .refine(
      (value) => value.trim().length > 0,
      '[tickets].source must be a nonblank builtin or plugin ticket source name',
    ),
  /**
   * Ticket labels that additionally narrow the mandatory readyState gate
   * (§3.3). A nonempty list is conjunctive: every configured label must be
   * present. For readyLabels = ["autobuild", "ready"], a ticket carrying only
   * "autobuild" does not satisfy the label gate. An explicit [] disables the
   * label gate; absent uses the ticket source's default (linear and github:
   * ["autobuild"]; file: none). Resolved by readyCriteria in src/processes/dispatcher.ts.
   */
  readyLabels: z.array(z.string().min(1)).optional(),
  /**
   * The single workflow state a ticket must sit in to be dispatchable — the
   * mandatory ready gate (§3.3). Required and non-blank: without it every
   * ticket from the source would be eligible in any state, including completed
   * ones (the AUT-10 mis-gating). Applied by readyCriteria on top of any label
   * gate. Linear matches exactly and case-sensitively; the file source
   * canonicalizes it to a state directory (`ready` → `ready/`).
   */
  readyState: z
    .string({
      error:
        '[tickets].readyState is required — name the one workflow state a ticket must sit in to be dispatched (e.g. "ready"). Omitting it would make every ticket from the source eligible, including completed ones.',
    })
    .refine(
      (s) => s.trim().length > 0,
      '[tickets].readyState must not be blank — name the one workflow state a ticket must sit in to be dispatched (e.g. "ready").',
    )
    .optional(),
  /**
   * Narrows readiness to tickets assigned to one user — a third conjunctive
   * gate beside readyState and readyLabels. A ticket-source capability: the
   * source must declare `readyAssignee`, and it defines the value's forms.
   * `"me"` is the owner of the source's credential (linear: LINEAR_API_KEY;
   * github: the GitHub token); linear also takes an email, github a username.
   * Unassigned tickets are never ready while it is set. Builtin forms are
   * checked below; plugin declarations at the registry-aware seams
   * (`config/ready-assignee.ts`). Absent leaves readiness unchanged.
   */
  readyAssignee: z
    .string()
    .refine(
      (s) => s.trim().length > 0 && s === s.trim(),
      '[tickets].readyAssignee must be a nonblank value with no surrounding whitespace',
    )
    .optional(),
  /**
   * Assigns every ticket Autobuild creates (`ab ticket create`, operator
   * `tickets.create`, harvest proposals) to one user unless the create names
   * its own assignees. A ticket-source capability: the source must declare
   * `assignees`. github takes `"me"` (the owner of the creating credential —
   * for harvest, the filing dispatcher's) or a username. Absent sends no
   * assignee.
   */
  createAssignee: z
    .string()
    .refine(
      (s) => s.trim().length > 0 && s === s.trim(),
      '[tickets].createAssignee must be a nonblank value with no surrounding whitespace',
    )
    .optional(),
  /**
   * Labels added to every ticket Autobuild creates (`ab ticket create`,
   * operator `tickets.create`, harvest proposals, optimization attempts),
   * unioned with any labels the create names — never replacing them. Callers
   * apply them, so `ab ticket import` never does: it preserves the exported
   * labels. Ordinary labels: they never count toward `readyLabels` unless also
   * listed there. Reserved names are refused per source below. Absent or `[]`
   * adds none.
   */
  createLabels: z
    .array(
      z
        .string()
        .refine(
          (s) => s.trim().length > 0 && s === s.trim(),
          '[tickets].createLabels entries must be nonblank label names with no surrounding whitespace',
        ),
    )
    .optional(),
  /** Backend team key (e.g. "ENG") — required for linear and hosted;
   * forbidden for github. */
  teamKey: z.string().min(1).optional(),
  /** Workflow state claim() moves an issue to (§12); Linear and hosted. */
  claimedState: z
    .string()
    .min(1)
    .refine((value) => value.trim().length > 0, 'state must be nonblank')
    .optional(),
  /** Hosted project completion state; defaults to done. */
  doneState: z
    .string()
    .min(1)
    .refine((value) => value.trim().length > 0, 'state must be nonblank')
    .optional(),
  /** State create() files new tickets into. Absent = the provider's default
   * (Linear: the team's default state, e.g. Backlog; file: Triage). */
  createState: z
    .string()
    .min(1)
    .refine((value) => value.trim().length > 0, 'state must be nonblank')
    .optional(),
  /** State the dispatcher hands tickets back to for human triage — spec-gate
   * bounces (§6.3), aborted builds, closed-unmerged PRs. Absent = the
   * provider's default (Linear: Backlog; file: Triage) — resolved by
   * defaultTriageState in src/processes/dispatcher.ts. */
  triageState: z
    .string()
    .min(1)
    .refine((value) => value.trim().length > 0, 'state must be nonblank')
    .optional(),
  /** State harvest files its synthesized proposals into (§12). Absent = the
   * triage state, which keeps the constitutional grooming gate: a proposal
   * waits for a human before it can be dispatched. Setting it to readyState
   * waives that gate for this repository — proposals dispatch unread — and is
   * the only supported way to do so. Separate from triageState so the waiver
   * does not also redirect spec-gate bounces, aborts, and closed-unmerged PRs
   * into the ready state, where a bounce would re-dispatch itself. Resolved by
   * defaultProposalState in src/processes/dispatcher.ts. */
  proposalState: z
    .string()
    .min(1)
    .refine((value) => value.trim().length > 0, 'state must be nonblank')
    .optional(),
  /** State that holds deliberately deferred work — the backlog role. Optional
   * with no default: unset means the role does not exist. Never dispatched
   * from, moved into, or harvested into by the dispatcher. */
  backlogState: z
    .string()
    .min(1)
    .refine((value) => value.trim().length > 0, 'state must be nonblank')
    .optional(),
  /** State that holds considered-and-declined work — the rejected role.
   * Optional with no default. A ticket in it never resolves a blocker and
   * never keeps a node incomplete. The dispatcher moves a ticket into it only
   * for an optimization attempt that settles no-improvement, declined, stopped
   * or aborted. */
  rejectedState: z
    .string()
    .min(1)
    .refine((value) => value.trim().length > 0, 'state must be nonblank')
    .optional(),
  /** Directory of state dirs (`triage/ ready/ doing/ done/`) holding `<id>.md`
   * ticket files; optional — defaults to `.autobuild/tickets`, resolved
   * relative to the repo. Kept schema-optional (not `.default()`) so the
   * linear-only cross-validation below stays meaningful and the factory can
   * still tell a defaulted dir from an explicit one. */
  dir: z.string().min(1).optional(),
})

documentFields(ticketsInputSchema, {
  url: 'Ticket service independent of [store] url and AB_STORE. Required with local builds.',
  source: 'Select the ticket adapter after configured plugins load.',
  readyLabels: 'Require every listed label in addition to the state gate.',
  readyState: 'The one workflow state eligible for dispatch.',
  readyAssignee:
    'Require the ticket to be assigned to one user, in addition to the state and label gates.',
  createAssignee:
    'Assign every ticket Autobuild creates (`ab ticket create`, operator `tickets.create`, harvest proposals) to one user unless the create names its own assignees.',
  createLabels:
    'Add these labels to every ticket Autobuild creates (`ab ticket create`, operator `tickets.create`, harvest proposals, optimization attempts), unioned with any labels the create names.',
  teamKey: 'Backend team key such as `"ENG"`, or an existing plugin config field.',
  claimedState: 'Workflow state entered when a ticket is claimed.',
  doneState: 'Project completion state and merged-ticket transition.',
  createState: 'Default state for newly created tickets when `ab ticket create` omits `--state`.',
  triageState:
    'State used for spec-gate bounces, aborts (unless `ab abort --to ready` with a ticket that meets the spec standard), and closed-unmerged PRs. An optimization attempt never returns here: an abort or closed PR settles it `aborted` and moves its ticket to rejectedState.',
  proposalState:
    'State harvest files its synthesized proposals into. Setting it to `readyState` waives the human grooming gate, not dependency eligibility.',
  backlogState:
    'State that holds deliberately deferred work (the backlog role). Optional and recommended; unset means the role does not exist.',
  rejectedState:
    'State that holds considered-and-declined work (the rejected role). A rejected ticket never resolves a blocker and never keeps a node incomplete. Optional and recommended; an optimization node requires it and is refused at dispatch without it, and the dispatcher moves each attempt that settles no-improvement, declined, stopped or aborted into it.',
  dir: 'Root containing file-source state directories, or an existing plugin config field. Relative file paths resolve from the repository.',
})
documentSchema(ticketsInputSchema, {
  constraints:
    'readyState is required except for hosted and github, which resolve omission to ready. url is forbidden for file, linear and github; hosted URLs are normalized service URLs.',
})
documentSchema(ticketsInputSchema.shape.readyState, {
  required:
    'Required unless source = "hosted" or "github"; omission there resolves to "ready". GitHub states are `autobuild:<state>` labels.',
})
documentSchema(ticketsInputSchema.shape.teamKey, {
  required: 'Required for linear and hosted; forbidden for file and github; optional for plugins.',
})
documentSchema(ticketsInputSchema.shape.claimedState, {
  constraints: 'Forbidden for file.',
})
documentSchema(ticketsInputSchema.shape.dir, {
  constraints: 'Forbidden for linear, hosted and github.',
})
documentSchema(ticketsInputSchema.shape.readyAssignee, {
  constraints:
    'Allowed for sources that can filter by assignee: linear ("me" or an email), github ("me" or a GitHub username, including managed-user logins such as mona_acme), and plugin sources that declare readyAssignee. Refused for file and hosted.',
})
documentSchema(ticketsInputSchema.shape.createAssignee, {
  constraints:
    'Allowed for github ("me" or a GitHub username) and plugin sources that declare assignees. Refused for file, hosted and linear.',
})
documentSchema(ticketsInputSchema.shape.createLabels, {
  constraints:
    'Omission or [] adds none. Refused on github for `autobuild:<state>` and `autobuild-link:` labels and `node`, and on linear for `node`. On hosted, the ticket service must support createLabels in the published ticket policy. Ordinary labels: a name also in readyLabels, or covered by the github/linear default ["autobuild"], makes every Autobuild-filed ticket pass the label gate. `ab ticket import` never applies them.',
})
documentSchema(ticketsInputSchema.shape.readyLabels, {
  constraints:
    'Omission uses source readiness defaults (Linear and GitHub: autobuild label; file: none). Explicit [] disables label gating.',
})
documentSchema(ticketsInputSchema.shape.url, {
  constraints:
    'Forbidden for file, linear and github. Hosted omission uses the selected remote BuildStore URL; with a local BuildStore an explicit hosted URL is required.',
})
documentSchema(ticketsInputSchema.shape.doneState, {
  constraints:
    'Hosted and github resolution uses done when omitted. A github ticket is done when its issue is closed as completed.',
})
documentSchema(ticketsInputSchema.shape.claimedState, {
  constraints:
    'Forbidden for file. Resolution uses In Progress for direct Linear, doing for hosted and github.',
})
documentSchema(ticketsInputSchema.shape.createState, {
  constraints:
    'Omission uses the source creation state (Linear team default; file Triage; github triage).',
})
documentSchema(ticketsInputSchema.shape.triageState, {
  constraints:
    'Omission resolves to Backlog for Linear, triage for hosted and github, Triage for file/plugin sources.',
})
documentSchema(ticketsInputSchema.shape.proposalState, {
  constraints: 'Omission uses the resolved triageState.',
})
documentSchema(ticketsInputSchema.shape.backlogState, {
  constraints:
    'Optional for every source, no default; `ab init` writes it for new configurations. Must differ from the ready, claimed, done, triage and proposal states and from rejectedState (case-insensitive).',
})
documentSchema(ticketsInputSchema.shape.rejectedState, {
  constraints:
    'Optional for every source, no default, but required to open an optimization node; `ab init` writes it for new configurations. On github it maps to an issue closed as not planned. Must differ from the ready, claimed, done, triage and proposal states and from backlogState (case-insensitive).',
})
documentSchema(ticketsInputSchema.shape.dir, {
  constraints:
    'Forbidden for linear, hosted and github. File omission resolves to the selected local state root tickets directory; plugin omission remains omitted.',
})
const FILE_CLAIMED_STATE = 'doing'
const FILE_DONE_STATE = 'Done'
const OPTIONAL_ROLES = [
  ['backlog', 'backlogState'],
  ['rejected', 'rejectedState'],
] as const
const DISPATCHER_ROLES = [
  ['ready', 'readyState'],
  ['claimed', 'claimedState'],
  ['done', 'doneState'],
  ['triage', 'triageState'],
  ['proposal', 'proposalState'],
] as const

/** The backlog and rejected roles must hold their own states: the dispatcher
 * never claims from, moves into, or files proposals into them (except that a
 * settled, non-accepted optimization attempt moves into rejected), whatever the
 * other lifecycle names say, and the two may not share a state. */
function refuseOptionalRoleOverlap(tickets: TicketsConfig, ctx: z.RefinementCtx): void {
  const names = ticketLifecycle({
    ...tickets,
    readyState: tickets.readyState ?? 'ready',
  })
  // The file source ignores claimedState and doneState: claims always move
  // into doing and completion is Done. Check the states it actually uses as
  // well as the configured spellings.
  const file = tickets.source === 'file'
  const resolved: Record<string, (string | undefined)[]> = {
    ready: [names.ready],
    claimed: file ? [FILE_CLAIMED_STATE, tickets.claimedState] : [names.doing],
    done: file ? [FILE_DONE_STATE, tickets.doneState] : [names.done],
    triage: [names.triage],
    proposal: [names.proposal],
    backlog: [names.backlog],
    rejected: [names.rejected],
  }
  for (const [index, [role, key]] of OPTIONAL_ROLES.entries()) {
    const name = tickets[key]
    if (name === undefined) continue
    const others = [...DISPATCHER_ROLES, ...OPTIONAL_ROLES.slice(index + 1)]
    for (const [other, otherKey] of others) {
      const held = resolved[other]?.find((state) => holdsState(name, state))
      if (held === undefined) continue
      ctx.addIssue({
        code: 'custom',
        path: [key],
        message: `[tickets].${key} "${name}" names the same state as the ${other} role ([tickets].${otherKey} resolves to "${held}"); the ${role} and ${other} roles must name different states`,
      })
    }
  }
}

export const ticketsSchema = ticketsInputSchema
  .superRefine((tickets, ctx) => {
    if (tickets.source === 'hosted' && tickets.url !== undefined) {
      try {
        normalizeServiceURL(tickets.url, 'tickets.url')
      } catch (error) {
        ctx.addIssue({
          code: 'custom',
          path: ['url'],
          message: (error as Error).message,
        })
      }
    }
    if (!['hosted', 'github'].includes(tickets.source) && tickets.readyState === undefined)
      ctx.addIssue({
        code: 'custom',
        path: ['readyState'],
        message:
          '[tickets].readyState is required — name the one workflow state a ticket must sit in to be dispatched (e.g. "ready").',
      })
    if (['file', 'linear', 'github'].includes(tickets.source) && tickets.url !== undefined)
      ctx.addIssue({
        code: 'custom',
        path: ['url'],
        message: '[tickets].url applies only to source = "hosted"',
      })
    refuseOptionalRoleOverlap(tickets as TicketsConfig, ctx)
  })
  .transform((tickets) => ({
    ...tickets,
    readyState: tickets.readyState ?? 'ready',
    ...(tickets.source === 'hosted' && tickets.url !== undefined
      ? { url: normalizeServiceURL(tickets.url, 'tickets.url') }
      : {}),
  }))

documentSchema(ticketsSchema, {
  constraints:
    'readyState is required except for hosted and github, whose omitted value resolves to ready. url is forbidden for file, linear and github; hosted URLs must be absolute HTTPS (loopback HTTP allowed), without credentials, query or fragment, and are normalized.',
})
export type TicketsConfig = z.infer<typeof ticketsSchema>

// ── [orchestrator] ──────────────────────────────────────────────────────────
//
// The operator-agent gate (AUT-340). `enabled` has no schema default: an
// unset value resolves per host through `orchestratorEnabled` (enabled when a
// hosted deployment serves the project, disabled for local hosts). When the
// resolved gate is off, the sandbox registry tools are absent from the binding
// and no environment is ever provisioned.

export const orchestratorSandboxSchema = z.strictObject({
  /** Idle minutes without a sandbox tool call before the environment stops,
   * keeping its snapshot for the next resume: the provider timer on
   * vercel-sandbox (extended by every tool call), and the dispatcher tick's
   * janitor from journal evidence. */
  idleMinutes: z.number().int().positive().default(30),
  /** Names of non-secret host environment variables forwarded into the
   * sandbox (during provisioning/setup and tool exec/start alike). These are
   * the ONLY non-toolchain environment the sandbox ever sees; forwarding any
   * store, forge, ticket-provider, model, or Vercel credential name is a
   * config error. Unset means none. */
  environmentVariables: z.array(z.string().min(1)).default([]),
})

documentFields(orchestratorSandboxSchema, {
  idleMinutes:
    "Minutes without a sandbox tool call after which the operator sandbox stops, keeping its snapshot; a later sandbox.open resumes it. On vercel-sandbox the provider's own timer stops it, and every tool call extends that timer, so no dispatcher tick is needed; the dispatcher tick's janitor also stops an environment whose journal evidence is older, so it is no longer the only idle stop.",
  environmentVariables:
    'Names of non-secret host variables forwarded into the sandbox \u2014 the only non-toolchain environment it ever sees, during provisioning/setup and tool exec/start alike. Unset means none.',
})
documentSchema(orchestratorSandboxSchema.shape.environmentVariables, {
  constraints:
    'Unless `enabled = false`, forwarding store, forge, ticket-provider, model or Vercel credentials, or builtin-provider forbidden names, is rejected.',
})
export type OrchestratorSandboxConfig = z.infer<typeof orchestratorSandboxSchema>

export const orchestratorSchema = z.strictObject({
  /** Unset resolves per host through `orchestratorEnabled`. Kept `undefined`
   * (no default) so a deposited effective config can tell "absent" from an
   * explicit `false`. */
  enabled: z.boolean().optional(),
  sandbox: orchestratorSandboxSchema.prefault({}),
})

documentFields(orchestratorSchema, {
  enabled:
    'Enables externally driven sandbox tools, archive cleanup and dispatcher idle settlement. Operators run in external agent harnesses. Unset: enabled when served by a hosted deployment, disabled for local `ab mcp`, dispatch and init; an explicit value wins on every host.',
  sandbox: 'Sandbox behavior knobs.',
})
export type OrchestratorConfig = z.infer<typeof orchestratorSchema>

/** Where `[orchestrator]` is being resolved: a hosted deployment serving the
 * project, or a local host (`ab mcp`, local dispatch, init validation). */
export type OrchestratorHost = 'hosted' | 'local'

/** The one place `[orchestrator].enabled` is resolved: an explicit value wins;
 * an absent value is enabled on a hosted deployment, disabled on local hosts. */
export function orchestratorEnabled(
  config: { readonly orchestrator: Pick<OrchestratorConfig, 'enabled'> },
  host: OrchestratorHost,
): boolean {
  return config.orchestrator.enabled ?? host === 'hosted'
}

// ── Whole file ───────────────────────────────────────────────────────────────

export const storeSchema = z.strictObject({
  url: z.string().transform((value, ctx) => {
    try {
      return normalizeServiceURL(value)
    } catch (error) {
      ctx.addIssue({ code: 'custom', message: (error as Error).message })
      return z.NEVER
    }
  }),
})

documentFields(storeSchema, {
  url: 'Absolute HTTPS service base URL; loopback HTTP is allowed for development. No credentials, query or fragment. Trailing slashes are normalized.',
})
documentSchema(storeSchema.shape.url, {
  constraints:
    'Absolute HTTPS service URL; loopback HTTP allowed. No credentials, query or fragment. Trailing slashes normalized.',
})
// ── Hooks ────────────────────────────────────────────────────────────────────
//
// Observe-only consumers the lease-holding dispatcher feeds: each matching
// `ab watch --json` record is delivered to the hook's command or URL, one at a
// time, in order, at least once. A hook never gates anything.

const LOOPBACK_HOST = /^(localhost|127(\.\d{1,3}){3}|\[::1\])$/

/** A hook endpoint: https, or http only to a loopback host. The original
 * string is kept; credentials and fragments are refused so no secret can sit
 * in `autobuild.toml`. */
const hookUrlSchema = z.string().superRefine((value, ctx) => {
  let url: URL
  try {
    if (value !== value.trim()) throw new Error('surrounding whitespace')
    url = new URL(value)
  } catch {
    ctx.addIssue({ code: 'custom', message: 'hook url must be an absolute URL' })
    return
  }
  if (url.username !== '' || url.password !== '' || url.hash !== '' || value.includes('#'))
    ctx.addIssue({ code: 'custom', message: 'hook url must not contain credentials or a fragment' })
  if (
    !(url.protocol === 'https:' || (url.protocol === 'http:' && LOOPBACK_HOST.test(url.hostname)))
  )
    ctx.addIssue({
      code: 'custom',
      message:
        'hook url must be https (http is allowed only to loopback: localhost, 127.0.0.0/8, [::1])',
    })
})
documentSchema(hookUrlSchema, {
  constraints:
    'Absolute HTTPS URL; HTTP allowed only to loopback (localhost, 127.0.0.0/8, [::1]). No credentials or fragment. Query strings are kept.',
})

export const hookSchema = z.strictObject({
  /** Shell command run once per record with the JSON line on stdin. */
  command: z
    .string()
    .refine((value) => value.trim().length > 0, 'hook command must be nonblank')
    .optional(),
  /** Endpoint that receives each record as a signed JSON POST. */
  url: hookUrlSchema.optional(),
  /** Dispatcher environment variable holding the url hook's signing secret. */
  secretEnv: envNameSchema.optional(),
  /** `ab watch --event` globs; absent means `ab watch`'s default attention set. */
  events: z
    .array(z.string().refine((value) => value.trim().length > 0, 'event globs must be nonblank'))
    .min(1, 'list at least one event glob, or omit events for the default attention filter')
    .optional(),
  timeoutSeconds: z.number().int().positive().max(3600).default(30),
})

documentFields(hookSchema, {
  command:
    'Shell command run from the repository checkout once per record, with the record as one JSON line on stdin. Exit status 0 within the timeout is success. Set exactly one of command or url.',
  url: 'HTTPS endpoint that receives each record as a signed JSON POST; http only to loopback. A 2xx response within the timeout is success; redirects are not followed.',
  secretEnv:
    'Name of the dispatcher environment variable holding the HMAC signing secret; required with url. The value never appears in config, events, status or logs.',
  events:
    'Event globs with `ab watch --event` grammar, validated against the build and repository catalogs. Absent means the default attention filter of `ab watch`.',
  timeoutSeconds:
    'Seconds one delivery may take (a command run or a request) before it is stopped and counted as a failure.',
})
documentSchema(hookSchema, {
  description: 'Named observe-only hook delivered matching watch records by the dispatcher.',
  constraints:
    'Hook names use ASCII letters, digits, ., _ and -. Exactly one of command or url. A url hook requires secretEnv naming a set, nonempty variable in the dispatcher environment. The hosted dispatcher rejects command hooks and delivers url hooks.',
})
export type HookConfig = z.infer<typeof hookSchema>
export const hooksSchema = openMap('[hooks]', hookSchema)

export const configRootSchema = z.strictObject({
  store: storeSchema.optional(),
  operator: z
    .strictObject({
      dispatcher: documentSchema(z.enum(['human', 'agent']).optional(), {
        description:
          'Who runs the dispatcher when none is running. Repository instructions take precedence.',
        default: 'Unset; ask who should run it.',
      }),
    })
    .optional(),
  upgrade: z.strictObject({ automatic: z.boolean().default(true) }).prefault({}),
  hooks: hooksSchema.default({}),
  /** Base branch builds cut from and target (§16.1). */
  baseBranch: z.string().min(1).default('main'),
  /** Concurrent builds for this repository (§16.1). */
  capacity: z.number().int().positive().default(1),
  ticketScanIntervalSeconds: z.number().int().positive().default(60),
  /** Forge adapter selected from builtins and configured plugins. */
  forge: z
    .string()
    .refine((value) => value.trim().length > 0, 'forge adapter name must be nonblank')
    .default('github'),
  /** Trusted in-process plugin modules, loaded in declaration order from the
   * consuming repository before production adapters are constructed. Exact
   * specifier strings must be unique (cross-validated below). */
  plugins: z
    .array(
      z
        .string()
        .refine((value) => value.trim().length > 0, 'plugin module specifiers must be nonblank'),
    )
    .default([]),
  merge: z.array(landingRuleSchema).optional(),
  landing: z.array(landingRuleSchema).optional(),
  pr: prSchema.optional(),
  workspace: workspaceSchema.prefault({}),
  commands: commandsSchema,
  generated: z.array(generatedEntrySchema).optional(),
  verify: verifySectionSchema,
  finalize: finalizeSectionSchema,
  // `default` is reserved inside this open map (§9). The schema preserves the
  // raw map — EVERY declared key, `__proto__` included, or an entry would
  // disappear ahead of both eager resolution and the unconsumed-key warning;
  // the registry-aware eager resolver requires default.runtime and can
  // therefore include the complete materialized runtime list in its diagnostic.
  accounts: openMap('[accounts]', accountSchema).default({}),
  roles: openMap('[roles]', roleSchema),
  profiles: openMap('[profiles]', profileSchema),
  policy: policySchema.prefault({}),
  orchestrator: orchestratorSchema.prefault({}),
  // An absent [tickets] table must NOT silently default past the mandatory
  // ready gate. Prefault feeds the file-source identity through ticketsSchema,
  // which deliberately fails on missing `readyState` at `tickets.readyState`.
  // The cast only satisfies prefault's input type; `{ source: 'file' }` is
  // intentionally invalid until the repository names its ready state.
  tickets: ticketsSchema.prefault({
    source: 'file',
  } as z.input<typeof ticketsSchema>),
})

documentFields(configRootSchema, {
  store: 'Optional remote BuildStore connection. Credentials live outside TOML.',
  operator: 'Local-only dispatcher ownership preference; set in .autobuild/local.toml.',
  upgrade: 'Automatic dispatcher runtime target checks and adoption.',
  hooks:
    'Named observe-only hooks: the dispatcher delivers each matching watch record to a command or URL, in order and at least once.',
  baseBranch: 'Branch used to cut builds, target PRs, and merge during reconciliation.',
  capacity:
    'Slots for this repository. A build holds one from admission (a ticket claim, a start request or an admitted slot request) until it waits on a human, another ticket, the forge or its children, or ends. A build whose outside wait ends is admitted again ahead of ticket claims at its level, higher levels first (see [slot admission order](dispatcher.md#slot-admission-order)). Occupancy never exceeds capacity.',
  ticketScanIntervalSeconds:
    'Ticket-source ready scan cadence; tick spacing is the effective minimum.',
  forge:
    'Forge adapter name. Shipped values are `github` and `local-git`; configured plugins may register other names.',
  plugins:
    'Trusted Bun plugin modules loaded by dispatch, `ab ticket`, and scoped phase CLI processes.',
  merge: 'Ordered merge rules; the first matching rule controls consent.',
  landing: 'Deprecated alias for merge. Do not declare both keys.',
  pr: 'Pull request review image hosting configuration.',
  workspace: 'Workspace provider selector and provider-specific configuration.',
  commands: 'Named shell commands used by setup and deterministic checks.',
  generated:
    'Generated files that a declared command rebuilds. Restack replays that conflict only in these files are regenerated instead of reconciled by an agent, and uncommitted changes to them are discarded before a replay.',
  verify:
    'Ordered verification steps and applicability rules. Step names use ASCII letters, digits, ., _ and -; exactly . and .. are forbidden.',
  finalize:
    'Ordered post-PR steps. Failures are recorded without blocking the PR. Step names use ASCII letters, digits, ., _ and -; exactly . and .. are forbidden.',
  accounts:
    'Named Claude subscription, Kimi Code, or ChatGPT subscription billing accounts. Descriptors contain credential variable names only.',
  roles: 'Named agent roles. The reserved default role provides inherited runtime axes.',
  profiles:
    'Named role profiles selected by ticket label. A profile overrides only the role fields it declares, for the builds that selected it.',
  policy: 'Lifecycle budgets, retries, convergence and harvest limits.',
  orchestrator:
    'Operator-agent sandbox settings. This table does not start or host an operator agent.',
  tickets:
    'Ticket source and lifecycle vocabulary. Omitting the table supplies source=file but still requires readyState.',
})
documentSchema(configRootSchema.shape.upgrade.unwrap().shape.automatic, {
  description: 'Check and adopt changed runtime targets automatically.',
})
documentSchema(configRootSchema.shape.generated, {
  constraints: 'A path selector string may be declared by only one entry.',
})
documentSchema(configRootSchema.shape.plugins, {
  constraints: 'Exact module specifiers must be unique.',
})

/** Root metadata keeps strict error prose and documentation coverage honest. */
export const TOP_LEVEL_SCALARS = [
  'baseBranch',
  'capacity',
  'ticketScanIntervalSeconds',
  'forge',
  'plugins',
] as const
export const TOP_LEVEL_TABLES = Object.keys(configRootSchema.shape).filter(
  (key) => !(TOP_LEVEL_SCALARS as readonly string[]).includes(key),
)
export const TOP_LEVEL_KEYS = Object.keys(configRootSchema.shape)

/**
 * Cross-validation (§16.1): errors carry the path and what would be accepted,
 * because validation failures are feedback to whoever edits the file (D6
 * discipline applied to config).
 */
const normalizedConfigSchema = configRootSchema.transform((input, ctx) => {
  if (input.merge !== undefined && input.landing !== undefined) {
    ctx.addIssue({
      code: 'custom',
      path: ['merge'],
      message: 'merge and deprecated landing cannot both be declared',
    })
    return z.NEVER
  }
  const { merge, landing, ...rest } = input
  return { ...rest, landing: merge ?? landing ?? [] }
})

export const configSchema = normalizedConfigSchema.superRefine((config, ctx) => {
  const generatedOwners = new Map<string, number>()
  for (const [index, entry] of (config.generated ?? []).entries())
    for (const [selectorIndex, selector] of entry.paths.entries()) {
      const owner = generatedOwners.get(selector)
      if (owner === undefined) {
        generatedOwners.set(selector, index)
        continue
      }
      ctx.addIssue({
        code: 'custom',
        path: ['generated', index, 'paths', selectorIndex],
        message: `generated path selector ${JSON.stringify(selector)} is declared by both generated[${owner}] and generated[${index}]`,
      })
    }
  const { dispatchLeaseTimeoutSeconds: leaseTimeout, dispatchLeaseRenewalSeconds: leaseRenewal } =
    config.policy
  if (leaseRenewal >= leaseTimeout)
    ctx.addIssue({
      code: 'custom',
      path: ['policy', 'dispatchLeaseRenewalSeconds'],
      message: `${DISPATCH_LEASE_PAIR_MESSAGE} (dispatchLeaseRenewalSeconds = ${leaseRenewal}, dispatchLeaseTimeoutSeconds = ${leaseTimeout})`,
    })
  const { maxOpenPrs, resumeOpenPrs } = config.policy
  if (maxOpenPrs !== undefined && resumeOpenPrs !== undefined && resumeOpenPrs > maxOpenPrs)
    ctx.addIssue({
      code: 'custom',
      path: ['policy', 'resumeOpenPrs'],
      message: `policy.resumeOpenPrs must not exceed policy.maxOpenPrs (resumeOpenPrs = ${resumeOpenPrs}, maxOpenPrs = ${maxOpenPrs})`,
    })
  for (const [name, account] of Object.entries(config.accounts)) {
    if (account.kind !== 'chatgpt-subscription') continue
    if (
      Object.entries(config.accounts).some(
        ([other, a]) => other !== name && a.credentialEnv === account.credentialEnv,
      )
    )
      ctx.addIssue({
        code: 'custom',
        path: ['accounts', name],
        message: 'ChatGPT accounts require distinct credentialEnv slots',
      })
  }

  const accountVariables = new Set(
    Object.values(config.accounts).map((account) => account.credentialEnv),
  )
  for (const name of config.orchestrator.sandbox.environmentVariables)
    if (accountVariables.has(name))
      ctx.addIssue({
        code: 'custom',
        path: ['orchestrator', 'sandbox', 'environmentVariables'],
        message: `Account credential variable ${JSON.stringify(name)} cannot enter an operator sandbox`,
      })
  const checkRoleAccounts = (
    roles: Record<string, RoleConfig>,
    keys: readonly string[],
    path: (role: string) => (string | number)[],
    label: (role: string) => string,
  ) => {
    const defaults = roles.default ?? {}
    for (const role of keys) {
      const spec = roles[role]!
      const primary = {
        runtime: spec.runtime ?? defaults.runtime,
        account: spec.account ?? defaults.account,
      }
      const targets = [
        primary,
        ...(spec.alternates ?? defaults.alternates ?? []).map((alt) => ({
          runtime: alt.runtime ?? primary.runtime,
          account: alt.account ?? primary.account,
        })),
      ]
      targets.forEach((target, index) => {
        try {
          selectAccount(
            config.accounts,
            target.runtime,
            target.account,
            `${label(role)}${index ? ` alternate[${index - 1}]` : ''}`,
          )
        } catch (error) {
          ctx.addIssue({
            code: 'custom',
            path: path(role),
            message: (error as Error).message,
          })
        }
      })
    }
  }
  checkRoleAccounts(
    config.roles,
    Object.keys(config.roles),
    (role) => ['roles', role],
    (role) => `role ${JSON.stringify(role)}`,
  )

  const profileLabels = new Map<string, string>()
  for (const [name, profile] of Object.entries(config.profiles ?? {})) {
    const normalized = normalizeProfileLabel(profile.label)
    if (normalized.length === 0) {
      ctx.addIssue({
        code: 'custom',
        path: ['profiles', name, 'label'],
        message: `profile ${displayName(name)} needs a nonblank label`,
      })
    } else if (profileLabels.has(normalized)) {
      ctx.addIssue({
        code: 'custom',
        path: ['profiles', name, 'label'],
        message: `profiles ${displayName(profileLabels.get(normalized)!)} and ${displayName(name)} both declare label ${displayName(profile.label.trim())}; each profile needs its own label`,
      })
    } else profileLabels.set(normalized, name)
    const keys = Object.keys(profile.roles).filter((role) => {
      if (role !== RESERVED_ROLE) return true
      ctx.addIssue({
        code: 'custom',
        path: ['profiles', name, 'roles', role],
        message: `profile ${displayName(name)} cannot override the reserved default role; name each role it changes`,
      })
      return false
    })
    if (config.roles !== undefined)
      checkRoleAccounts(
        profileRoles(config.roles, profile.roles),
        keys,
        (role) => ['profiles', name, 'roles', role],
        (role) => `profile ${displayName(name)} role ${JSON.stringify(role)}`,
      )
  }

  for (const kind of ['verify', 'finalize'] as const) {
    const section = config[kind]
    if (!section) continue
    for (const name of new Set([...section.steps, ...Object.keys(section.stepConfigs)])) {
      if (!isSafeStepName(name))
        ctx.addIssue({
          code: 'custom',
          path: [kind, name],
          message: `${kind} step "${name}" must contain only ASCII letters, digits, ., _ or - and cannot be . or ..`,
        })
    }
  }

  for (const [name, hook] of Object.entries(config.hooks ?? {})) {
    if (!isSafeStepName(name)) {
      ctx.addIssue({
        code: 'custom',
        path: ['hooks', name],
        message: `[hooks.${name}] name must contain only ASCII letters, digits, ., _ or - and cannot be . or ..`,
      })
    }
    const target = (message: string): void =>
      ctx.addIssue({ code: 'custom', path: ['hooks', name], message })
    if (hook.command === undefined && hook.url === undefined)
      target(`[hooks.${name}] has no target — set command or url`)
    if (hook.command !== undefined && hook.url !== undefined)
      target(`[hooks.${name}] sets both command and url — set exactly one`)
    if (hook.url !== undefined && hook.secretEnv === undefined)
      target(
        `[hooks.${name}] url hooks require secretEnv naming the signing-secret environment variable`,
      )
    if (hook.command !== undefined && hook.secretEnv !== undefined)
      target(`[hooks.${name}].secretEnv applies only to url hooks`)
    for (const [index, glob] of (hook.events ?? []).entries()) {
      try {
        compileEventGlobs([glob], {
          repository: true,
          additionalCatalog: ['dispatcher.lost'],
          usage: 'hooks',
        })
      } catch {
        ctx.addIssue({
          code: 'custom',
          path: ['hooks', name, 'events', index],
          message: `[hooks.${name}].events: ${JSON.stringify(glob)} matches no known event type in the build or repository catalogs`,
        })
      }
    }
  }

  const firstPluginIndex = new Map<string, number>()
  config.plugins.forEach((specifier, index) => {
    const firstIndex = firstPluginIndex.get(specifier)
    if (firstIndex === undefined) {
      firstPluginIndex.set(specifier, index)
      return
    }
    ctx.addIssue({
      code: 'custom',
      path: ['plugins', index],
      message:
        `duplicate plugin module specifier ${JSON.stringify(specifier)} — first declared at ` +
        `plugins[${firstIndex}]; remove or deduplicate this entry`,
    })
  })

  const workspaceDeclaration = BUILTIN_WORKSPACE_PROVIDER_CONFIG.get(config.workspace.provider)
  // The parse-site refusal fires only for a declaration carrying
  // `configRefusalMessage`; providers absent from the table are plugin-owned
  // pass-throughs and are never refused here.
  if (workspaceDeclaration?.configRefusalMessage !== undefined) {
    if (Object.keys(config.workspace.config).length > 0) {
      ctx.addIssue({
        code: 'custom',
        path: ['workspace', 'config'],
        message: workspaceDeclaration.configRefusalMessage,
      })
    }
  } else if (workspaceDeclaration?.configSchema !== undefined) {
    const parsed = workspaceDeclaration.configSchema.safeParse(config.workspace.config)
    if (!parsed.success) {
      forwardIssues(parsed.error.issues, ctx, ['workspace', 'config'])
    } else if (
      workspaceDeclaration.requireRuntimeProvisioning === true &&
      config.roles !== undefined &&
      config.verify !== undefined &&
      config.finalize !== undefined
    ) {
      for (const group of effectiveRuntimeReferences(config)) {
        if (Object.hasOwn(runtimeProvisioningMap(parsed.data), group.runtime)) continue
        ctx.addIssue({
          code: 'custom',
          path: ['workspace', 'config', 'runtimeProvisioning', group.runtime],
          message: runtimeProvisioningMissingMessage(group),
        })
      }
    }
  }

  const commandNames = Object.keys(config.commands)
  const knownCommands =
    commandNames.length > 0
      ? `known commands: ${commandNames.join(', ')}`
      : '[commands] has no entries'

  // A failed transformed subsection can be absent from Zod's partial object
  // while sibling issues are collected. Guard the cross-check so malformed
  // tables report validation feedback instead of throwing inside validation.
  if (config.verify?.stepConfigs !== undefined) {
    const seen = new Set<string>()
    config.verify.steps.forEach((step, index) => {
      if (seen.has(step))
        ctx.addIssue({
          code: 'custom',
          path: ['verify', 'steps', index],
          message: `duplicate verify step ${JSON.stringify(step)} across or within stages`,
        })
      seen.add(step)
      if (!Object.hasOwn(config.verify.stepConfigs, step)) {
        ctx.addIssue({
          code: 'custom',
          path: ['verify', 'steps', index],
          message:
            `verify step "${step}" is listed in verify.steps but has no [verify.${step}] table — ` +
            `add one with kind = "check" (command = <name in [commands]>) or kind = "agent" (skill = <skill name>)`,
        })
      }
    })

    const listed = new Set(config.verify.steps)
    for (const [step, stepConfig] of Object.entries(config.verify.stepConfigs)) {
      if (!listed.has(step)) {
        ctx.addIssue({
          code: 'custom',
          path: ['verify', step],
          message:
            `[verify.${step}] is defined but "${step}" is not listed in verify.steps — ` +
            `add "${step}" to verify.steps or remove the table`,
        })
      }
      if (stepConfig.kind === 'check' && !Object.hasOwn(config.commands, stepConfig.command)) {
        ctx.addIssue({
          code: 'custom',
          path: ['verify', step, 'command'],
          message: `[verify.${step}].command = "${stepConfig.command}" does not name a key in [commands] — ${knownCommands}`,
        })
      }
    }
  }

  if (config.finalize?.stepConfigs !== undefined) {
    config.finalize.steps.forEach((step, index) => {
      if (!Object.hasOwn(config.finalize.stepConfigs, step)) {
        ctx.addIssue({
          code: 'custom',
          path: ['finalize', 'steps', index],
          message:
            `finalize step "${step}" is listed in finalize.steps but has no [finalize.${step}] table — ` +
            `add one with kind = "check" (command = <name in [commands]>) or kind = "agent" (skill = <skill name>)`,
        })
      }
    })

    const listedFinalize = new Set(config.finalize.steps)
    for (const [step, stepConfig] of Object.entries(config.finalize.stepConfigs)) {
      if (!listedFinalize.has(step)) {
        ctx.addIssue({
          code: 'custom',
          path: ['finalize', step],
          message:
            `[finalize.${step}] is defined but "${step}" is not listed in finalize.steps — ` +
            `add "${step}" to finalize.steps or remove the table`,
        })
      }
      if (stepConfig.kind === 'check' && !Object.hasOwn(config.commands, stepConfig.command)) {
        ctx.addIssue({
          code: 'custom',
          path: ['finalize', step, 'command'],
          message: `[finalize.${step}].command = "${stepConfig.command}" does not name a key in [commands] — ${knownCommands}`,
        })
      }
    }
  }

  const tickets = config.tickets
  if (tickets.source === 'linear' || tickets.source === 'hosted') {
    if (tickets.teamKey === undefined) {
      ctx.addIssue({
        code: 'custom',
        path: ['tickets', 'teamKey'],
        message: `[tickets].source = "${tickets.source}" requires teamKey${
          tickets.source === 'linear' ? ' — the Linear team key (e.g. "ENG")' : ''
        }`,
      })
    }
    if (tickets.dir !== undefined) {
      ctx.addIssue({
        code: 'custom',
        path: ['tickets', 'dir'],
        message: '[tickets].dir applies only to source = "file" — remove it or set source = "file"',
      })
    }
  } else if (tickets.source === 'github') {
    // The forge repository is the tracker: no team or directory. A service
    // url is refused with the other non-hosted sources in ticketsSchema.
    for (const key of ['teamKey', 'dir'] as const) {
      if (tickets[key] !== undefined) {
        ctx.addIssue({
          code: 'custom',
          path: ['tickets', key],
          message: `[tickets].${key} applies only to source = ${key === 'dir' ? '"file"' : '"linear" or "hosted"'} — remove it for source = "github"`,
        })
      }
    }
  } else if (tickets.source === 'file') {
    // dir is optional for the file source: absent = .autobuild/tickets.
    for (const key of ['teamKey', 'claimedState'] as const) {
      if (tickets[key] !== undefined) {
        ctx.addIssue({
          code: 'custom',
          path: ['tickets', key],
          message: `[tickets].${key} applies only to source = "linear" or "hosted" — remove it or select one of those sources`,
        })
      }
    }
  }
  // readyAssignee is a source capability. Builtins are known here; a plugin
  // source passes parse and is checked against its declaration once
  // constructed (createTicketSource, LiveConfig reloads).
  const assignee = tickets.readyAssignee
  if (assignee !== undefined) {
    const form =
      tickets.source === 'linear'
        ? LINEAR_READY_ASSIGNEE
        : tickets.source === 'github'
          ? GITHUB_READY_ASSIGNEE
          : undefined
    if (tickets.source === 'file' || tickets.source === 'hosted') {
      ctx.addIssue({
        code: 'custom',
        path: ['tickets', 'readyAssignee'],
        message: readyAssigneeUnsupported(tickets.source),
      })
    } else if (
      form !== undefined &&
      assignee.trim().length > 0 &&
      assignee === assignee.trim() &&
      !form.accepts(assignee)
    ) {
      ctx.addIssue({
        code: 'custom',
        path: ['tickets', 'readyAssignee'],
        message: form.message,
      })
    }
  }
  // createAssignee is the `assignees` capability, checked the same way.
  const createAssignee = tickets.createAssignee
  if (createAssignee !== undefined) {
    if (tickets.source === 'file' || tickets.source === 'hosted' || tickets.source === 'linear') {
      ctx.addIssue({
        code: 'custom',
        path: ['tickets', 'createAssignee'],
        message: createAssigneeUnsupported(tickets.source),
      })
    } else if (
      tickets.source === 'github' &&
      createAssignee.trim().length > 0 &&
      createAssignee === createAssignee.trim() &&
      !GITHUB_CREATE_ASSIGNEE.accepts(createAssignee)
    ) {
      ctx.addIssue({
        code: 'custom',
        path: ['tickets', 'createAssignee'],
        message: GITHUB_CREATE_ASSIGNEE.message,
      })
    }
  }
  // createLabels: reserved names are refused where the source reserves them.
  // file and hosted reserve none; a plugin source refuses its own at create.
  tickets.createLabels?.forEach((label, index) => {
    const refusal = createLabelRefusal(tickets.source, label)
    if (refusal !== undefined)
      ctx.addIssue({ code: 'custom', path: ['tickets', 'createLabels', index], message: refusal })
  })
  // Plugin sources receive the existing ticket lifecycle/configuration fields
  // unchanged; adapter-specific validation belongs to their factory.

  // The credential-free sandbox rule (AUT-340): a forwarded variable name may
  // never name a store, forge, ticket-provider, model, or Vercel credential.
  // A workspace provider can declare additional forbidden names beyond the
  // shared set. This check is deliberately builtin-only: plugins are not
  // loaded when config is parsed, so a plugin provider's declared names cannot
  // be seen here (AUT-536). The deferral is accepted, not an oversight — the
  // declared extras are enforced at the registry-aware seams instead,
  // `createWorkspaceProvider` (construction) and `validateInitReadiness`
  // (init validation), both of which run after plugin load; no site loads
  // plugins earlier to widen parse-time coverage.
  //
  // No host is known at parse time, so the check resolves the gate for the
  // most permissive host, `hosted`: it runs unless `enabled = false`. A config
  // that never names `enabled` is enabled once a hosted deployment serves it,
  // so its forwarded names must already be valid here.
  if (orchestratorEnabled(config, 'hosted')) {
    const providerForbidden =
      BUILTIN_WORKSPACE_PROVIDER_CONFIG.get(config.workspace.provider)?.sandboxForbiddenEnv ?? []
    config.orchestrator.sandbox.environmentVariables.forEach((name, index) => {
      if (SANDBOX_FORBIDDEN_ENV.includes(name) || providerForbidden.includes(name)) {
        ctx.addIssue({
          code: 'custom',
          path: ['orchestrator', 'sandbox', 'environmentVariables', index],
          message: sandboxForbiddenEnvMessage(name),
        })
      }
    })
  }
})

export type Config = z.infer<typeof configSchema>

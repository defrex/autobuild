/**
 * Pure formatting for failed Vercel sandbox guest commands (#1399): the
 * redacted argv, the stage, and bounded stderr/stdout tails an operator needs
 * to see why a command failed without opening the sandbox. No SDK import, no
 * IO. The first line keeps the `sandbox command <cmd> exited <n>` prefix
 * operators already grep for.
 */

export const REDACTED = '[REDACTED]'

const SECRET_KEY = /(token|password|passwd|secret|credential|api[_-]?key|auth)/i
/** A credential-bearing flag name, optionally prefixed (`--github-token`). */
const SECRET_FLAG_NAME =
  '--?(?:[A-Za-z0-9]+[-_])*(?:token|password|passwd|secret|api[-_]?key|auth|credentials?)'
const SECRET_FLAG = new RegExp(`^${SECRET_FLAG_NAME}$`, 'i')
/** One value as a shell command line spells it: double- or single-quoted
 * (spaces included), or a bare word. */
const VALUE = String.raw`(?:"(?:[^"\\]|\\.)*"|'[^']*'|[^\s"'&;|]+)`

/** Redact explicit secret values plus the credential shapes a command line
 * or its output commonly carries. Works on whole shell command strings too
 * (`sh -c "installer --password x"`), so flag and quoted values inside one
 * argv element are covered. */
export function redactSandboxText(text: string, secrets: readonly string[] = []): string {
  let redacted = text
  for (const secret of [...secrets]
    .filter((value) => value.trim() !== '')
    .sort((left, right) => right.length - left.length)) {
    redacted = redacted.split(secret).join(REDACTED)
  }
  return (
    redacted
      // URL userinfo: scheme://user:pass@host
      .replace(/([a-z][a-z0-9+.-]*:\/\/)[^\s/@]+@/gi, `$1${REDACTED}@`)
      // Authorization headers, including git's http[.<url>].extraheader values.
      .replace(
        new RegExp(`(authorization\\s*[:=]\\s*)(?:(basic|bearer)\\s+)?${VALUE}`, 'gi'),
        (_match, head: string, scheme: string | undefined) =>
          scheme === undefined ? `${head}${REDACTED}` : `${head}${scheme} ${REDACTED}`,
      )
      .replace(/\b(bearer|basic)\s+(?!\[REDACTED\])[A-Za-z0-9._~+/=-]+/gi, `$1 ${REDACTED}`)
      // A credential flag followed by its value, inside one command string.
      .replace(
        new RegExp(`(^|[\\s"'])(${SECRET_FLAG_NAME})(\\s+|=)${VALUE}`, 'gi'),
        (_match, lead: string, flag: string, separator: string) =>
          `${lead}${flag}${separator}${REDACTED}`,
      )
      // key=value where the key names a credential; quoted values whole.
      .replace(
        new RegExp(`([A-Za-z0-9_.-]*)=(${VALUE})`, 'g'),
        (match, key: string, value: string) =>
          SECRET_KEY.test(key) && value !== REDACTED ? `${key}=${REDACTED}` : match,
      )
  )
}

/** Redact each argv element, plus the value following a credential flag. */
export function redactArgv(argv: readonly string[], secrets: readonly string[] = []): string[] {
  return argv.map((arg, index) =>
    index > 0 && SECRET_FLAG.test(argv[index - 1]!) ? REDACTED : redactSandboxText(arg, secrets),
  )
}

/** The trailing `maxLines` lines of `text`, at most `maxChars` characters,
 * marked when truncated; `(empty)` for whitespace-only output. */
export function outputTail(
  text: string,
  opts: { maxLines?: number; maxChars?: number } = {},
): string {
  const maxLines = opts.maxLines ?? 20
  const maxChars = opts.maxChars ?? 2_000
  const trimmed = text.replace(/\s+$/, '')
  if (trimmed.trim() === '') return '(empty)'
  const lines = trimmed.split(/\r?\n/)
  let kept = lines.slice(-maxLines).join('\n')
  const omitted = lines.length - Math.min(lines.length, maxLines)
  let charsCut = false
  if (kept.length > maxChars) {
    kept = kept.slice(kept.length - maxChars)
    charsCut = true
  }
  if (omitted > 0) return `…(${omitted} earlier lines omitted)\n${charsCut ? '…' : ''}${kept}`
  return charsCut ? `…${kept}` : kept
}

export type SandboxCommandOutcome =
  | { kind: 'exit'; code: number }
  | { kind: 'no-status' }
  | { kind: 'timeout'; timeoutMs: number; elapsedMs: number }
  | { kind: 'error'; message: string }

export interface SandboxCommandFailure {
  cmd: string
  args?: readonly string[]
  cwd?: string
  stage?: string
  secrets?: readonly string[]
  outcome: SandboxCommandOutcome
  stdout?: string
  stderr?: string
  /** Why the output could not be read; replaces both tails. */
  outputUnavailable?: string
}

const seconds = (ms: number): string => `${Math.max(0, Math.round(ms / 1000))}s`

function quoteArg(arg: string): string {
  return arg === '' || /\s|"/.test(arg) ? JSON.stringify(arg) : arg
}

/** The multi-line diagnostic for one failed sandbox command. A timeout header
 * says `timeout` (and avoids provider-limit vocabulary) so infrastructure
 * classification records it as one. */
export function formatSandboxCommandFailure(input: SandboxCommandFailure): string {
  const secrets = input.secrets ?? []
  const outcome = input.outcome
  const header =
    outcome.kind === 'exit'
      ? `exited ${outcome.code}`
      : outcome.kind === 'no-status'
        ? 'did not return an exit status'
        : outcome.kind === 'timeout'
          ? `exceeded its ${seconds(outcome.timeoutMs)} provisioning timeout after ${seconds(outcome.elapsedMs)}`
          : `failed: ${redactSandboxText(outcome.message, secrets)}`
  const lines = [`sandbox command ${input.cmd} ${header}`]
  if (input.stage !== undefined) lines.push(`stage: ${input.stage}`)
  lines.push(
    `argv: ${redactArgv([input.cmd, ...(input.args ?? [])], secrets)
      .map(quoteArg)
      .join(' ')}`,
  )
  if (input.cwd !== undefined) lines.push(`cwd: ${input.cwd}`)
  if (input.outputUnavailable !== undefined) {
    lines.push(`output: unavailable (${redactSandboxText(input.outputUnavailable, secrets)})`)
  } else {
    lines.push(
      'stderr (tail):',
      outputTail(redactSandboxText(input.stderr ?? '', secrets)),
      'stdout (tail):',
      outputTail(redactSandboxText(input.stdout ?? '', secrets)),
    )
  }
  return lines.join('\n')
}

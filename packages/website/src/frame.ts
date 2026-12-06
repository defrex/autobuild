import { WEBSITE_HERO_COLUMNS } from './constants'
import { type FrameRun, type Foreground, parseFrame } from './frame-parse'
import { COLOR, esc } from './svg'

/**
 * The hero is a real `ab dispatch` frame, not a drawing of one.
 *
 * `hero-frame.txt` holds the exact ANSI lines the 1.x dashboard painted for
 * its scripted `website-hero` capture. It is frozen until the 2.0 content
 * refresh; the 1.x capture and drift-check tooling was not ported, and the
 * frame parser is vendored in `frame-parse.ts`. This module only translates
 * that terminal vocabulary into preformatted HTML: the same glyphs in the
 * same cells, each terminal colour mapped to the design system's token for
 * the state it encodes.
 */

/** Terminal hue → site token. Blue carries no state in the design system, so
 * the ticket id reads in ink, as it does on the web dashboard. */
const HUE: Record<Foreground, string | undefined> = {
  foreground: undefined,
  red: COLOR.alert,
  green: COLOR.ok,
  yellow: COLOR.title,
  blue: undefined,
  cyan: COLOR.live,
}

/** The lines of a tracked frame file: one per terminal row, final newline dropped. */
export function frameLines(text: string): string[] {
  const lines = text.split('\n')
  if (lines.at(-1) === '') lines.pop()
  return lines
}

function runHtml(run: FrameRun): string {
  const text = esc(run.text)
  // Dim applies the recessive neutral unless a hue already says what the
  // text means; a hyperlink keeps its text and nothing else, since the
  // fixture PR is not a page to send a reader to.
  const color = HUE[run.style.foreground] ?? (run.style.dim ? COLOR.slack : undefined)
  const style = color ? ` style="color: ${color}"` : ''
  if (run.style.bold) return `<b${style}>${text}</b>`
  return style ? `<span${style}>${text}</span>` : text
}

/** The frame with every escape removed, one string per terminal row. */
export function frameText(lines: readonly string[]): string[] {
  return parseFrame(lines, WEBSITE_HERO_COLUMNS).map((line) => line.text)
}

/** Preformatted HTML for the frame, one `<pre>` row per terminal row. */
export function frameHtml(lines: readonly string[]): string {
  const parsed = parseFrame(lines, WEBSITE_HERO_COLUMNS)
  return parsed.map((line) => line.runs.map(runHtml).join('')).join('\n')
}

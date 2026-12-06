/**
 * Unicode text geometry for the hero frame: `graphemes()` vendored from the
 * 1.x dashboard's `cells.ts` (at `b01de2c27e`) so this package builds on its own.
 */

const SEGMENTER = new Intl.Segmenter(undefined, { granularity: 'grapheme' })

export interface Grapheme {
  /** Exact source bytes represented by this cluster. */
  text: string
  /** UTF-16 boundaries, suitable for String.prototype.slice. */
  start: number
  end: number
  /** Terminal display-cell width. */
  width: number
}

/** Segment a string into indivisible extended grapheme clusters. */
export function graphemes(value: string): Grapheme[] {
  return [...SEGMENTER.segment(value)].map(({ segment, index }) => ({
    text: segment,
    start: index,
    end: index + segment.length,
    width: Bun.stringWidth(segment),
  }))
}

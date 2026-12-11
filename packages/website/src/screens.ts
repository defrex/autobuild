/**
 * The landing page's TUI recordings: each scene is recorded at three terminal sizes
 * (`scenes/<scene>-<size>.json`, rendered by `scripts/tui-videos.sh`) so phones and
 * tablets get a layout the TUI drew for their shape rather than a squeezed desktop one.
 */
export type ScreenSize = 'phone' | 'tablet' | 'desktop'

export interface ScreenVariant {
  size: ScreenSize
  /** The media query that picks this variant; the last variant has none and is the default. */
  media?: string
  /** Pixel size of the poster and video (2x device pixels). */
  width: number
  height: number
}

/** Narrowest first: the first variant whose `media` matches wins. */
export const SCREEN_VARIANTS: readonly ScreenVariant[] = [
  { size: 'phone', media: '(max-width: 760px)', width: 784, height: 1488 },
  { size: 'tablet', media: '(max-width: 1100px)', width: 1616, height: 1488 },
  { size: 'desktop', width: 2336, height: 1296 },
]

export const screenAsset = (scene: string, size: ScreenSize, ext: 'png' | 'mp4'): string =>
  `/assets/${scene}-${size}.${ext}`

/** The variant for the current viewport, given a `matchMedia`-like predicate. */
export function pickVariant(matches: (media: string) => boolean): ScreenVariant {
  return (
    SCREEN_VARIANTS.find((v) => v.media === undefined || matches(v.media)) ??
    (SCREEN_VARIANTS[SCREEN_VARIANTS.length - 1] as ScreenVariant)
  )
}

import { createHash } from 'node:crypto'
import { type DecodedPng, decodePng, encodePng } from './website-capture-png'

/** Largest per-channel difference, out of 255, that still counts as an imperceptible
 * rasterization difference rather than a visible change. */
export const IMPERCEPTIBLE_CHANNEL_DELTA = 2
/** Rows each view tile repeats from its predecessor, so a line cut at one edge reads whole in the next. */
export const VIEW_TILE_OVERLAP = 48
/** Longest image edge, and largest pixel count, an image viewer shows without downscaling. */
const VIEW_MAX_EDGE = 1568
const VIEW_MAX_PIXELS = 1_150_000
/** Differing rows at most this far apart join one changed band. */
const BAND_GAP = 16
const MAX_BANDS = 50

/** Zero-padded `NN-of-N` position shared by tile, segment and view-tile ids. */
export const ordinal = (index: number, count: number) =>
  `${String(index).padStart(String(count).length, '0')}-of-${count}`

export function sha256(bytes: Uint8Array): string {
  return createHash('sha256').update(bytes).digest('hex')
}

/** Rows per view tile of a `width`-pixel image: legible without any viewer resize. */
export function viewTileRows(width: number): number {
  return Math.max(
    VIEW_TILE_OVERLAP * 2,
    Math.min(VIEW_MAX_EDGE, Math.floor(VIEW_MAX_PIXELS / width)),
  )
}

/** Balanced ranges covering `0..height`, each at most `rows`, each overlapping its
 * predecessor by exactly `VIEW_TILE_OVERLAP` rows. */
export function viewTileRanges(height: number, rows: number): { top: number; height: number }[] {
  if (!Number.isInteger(height) || height <= 0) {
    throw new Error(`view tile height must be a positive integer, got ${height}`)
  }
  if (rows <= VIEW_TILE_OVERLAP) throw new Error(`view tile rows ${rows} must exceed the overlap`)
  const count = Math.max(1, Math.ceil((height - VIEW_TILE_OVERLAP) / (rows - VIEW_TILE_OVERLAP)))
  const total = height + (count - 1) * VIEW_TILE_OVERLAP
  const base = Math.floor(total / count)
  const extra = total % count
  const ranges: { top: number; height: number }[] = []
  let top = 0
  for (let i = 0; i < count; i++) {
    const size = base + (i < extra ? 1 : 0)
    ranges.push({ top, height: size })
    top += size - VIEW_TILE_OVERLAP
  }
  return ranges
}

export function cutViewTiles(
  image: DecodedPng,
  ranges: readonly { top: number; height: number }[],
): { top: number; height: number; bytes: Uint8Array }[] {
  return ranges.map(({ top, height }) => ({
    top,
    height,
    bytes: encodePng({ ...image, rows: image.rows.slice(top, top + height) }),
  }))
}

/** A legibility aid cut from a capture or its reference; never evidence, never a reference. */
export interface ViewTile {
  id: string
  frame: string
  source: 'capture' | 'reference'
  /** 1-based position in this source's sequence. */
  index: number
  count: number
  top: number
  height: number
  /** Repo-relative PNG path. */
  png: string
  /** True when these rows include a difference from the other image. */
  changed: boolean
}

export type ComparisonResult = 'identical' | 'pixel-identical' | 'imperceptible' | 'differs'

export interface ReferenceComparison {
  reference: string
  result: ComparisonResult
  /** Null when the frame was shot in segments and has no single capture file. */
  captureSha256: string | null
  referenceSha256: string
  captureSize: { width: number; height: number }
  referenceSize: { width: number; height: number }
  differingPixels?: number
  maxChannelDelta?: number
  /** Inclusive row bands containing every differing pixel; absent when sizes differ. */
  changedRows?: { top: number; bottom: number }[]
  viewTiles?: ViewTile[]
  referenceViewTiles?: ViewTile[]
}

export function viewTileId(
  frameId: string,
  source: ViewTile['source'],
  index: number,
  count: number,
): string {
  return `${frameId}-${source === 'reference' ? 'reference-' : ''}view-${ordinal(index, count)}`
}

/** One pixel as RGBA, whatever the PNG colour type. */
function rgba(image: DecodedPng, row: Uint8Array, x: number, out: Uint8Array): void {
  const i = x * image.channels
  if (image.channels >= 3) {
    out[0] = row[i]!
    out[1] = row[i + 1]!
    out[2] = row[i + 2]!
    out[3] = image.channels === 4 ? row[i + 3]! : 255
  } else {
    out[0] = out[1] = out[2] = row[i]!
    out[3] = image.channels === 2 ? row[i + 1]! : 255
  }
}

/**
 * Compare a capture with its approved reference. Equal bytes are `identical`
 * without decoding; otherwise the decoded pixels decide. The decoded images
 * are returned when the caller needs view tiles, so it never decodes twice.
 */
export function compareToReference(
  capture: { bytes?: Uint8Array; image?: DecodedPng },
  referenceBytes: Uint8Array,
  referencePath: string,
): { comparison: ReferenceComparison; images?: { capture: DecodedPng; reference: DecodedPng } } {
  const referenceSha256 = sha256(referenceBytes)
  const captureSha256 = capture.bytes ? sha256(capture.bytes) : null
  const size = (image: Pick<DecodedPng, 'width' | 'height'>) => ({
    width: image.width,
    height: image.height,
  })
  if (capture.bytes && captureSha256 === referenceSha256) {
    const header = pngSize(capture.bytes)
    return {
      comparison: {
        reference: referencePath,
        result: 'identical',
        captureSha256,
        referenceSha256,
        captureSize: header,
        referenceSize: header,
      },
    }
  }
  const image = capture.image ?? decodePng(capture.bytes!)
  const reference = decodePng(referenceBytes)
  const base = {
    reference: referencePath,
    captureSha256,
    referenceSha256,
    captureSize: size(image),
    referenceSize: size(reference),
  }
  const images = { capture: image, reference }
  if (image.width !== reference.width || image.height !== reference.height) {
    return { comparison: { ...base, result: 'differs' }, images }
  }
  let differingPixels = 0
  let maxChannelDelta = 0
  const bands: { top: number; bottom: number }[] = []
  const a = new Uint8Array(4)
  const b = new Uint8Array(4)
  const sameLayout = image.channels === reference.channels
  for (let y = 0; y < image.height; y++) {
    const left = image.rows[y]!
    const right = reference.rows[y]!
    if (sameLayout && Buffer.compare(left, right) === 0) continue
    let rowDiffers = false
    for (let x = 0; x < image.width; x++) {
      rgba(image, left, x, a)
      rgba(reference, right, x, b)
      let pixelDelta = 0
      for (let c = 0; c < 4; c++) pixelDelta = Math.max(pixelDelta, Math.abs(a[c]! - b[c]!))
      if (pixelDelta === 0) continue
      differingPixels++
      rowDiffers = true
      if (pixelDelta > maxChannelDelta) maxChannelDelta = pixelDelta
    }
    if (!rowDiffers) continue
    const last = bands.at(-1)
    if (last && (y - last.bottom - 1 <= BAND_GAP || bands.length === MAX_BANDS)) last.bottom = y
    else bands.push({ top: y, bottom: y })
  }
  if (differingPixels === 0) {
    return { comparison: { ...base, result: 'pixel-identical' } }
  }
  return {
    comparison: {
      ...base,
      result: maxChannelDelta <= IMPERCEPTIBLE_CHANNEL_DELTA ? 'imperceptible' : 'differs',
      differingPixels,
      maxChannelDelta,
      changedRows: bands,
    },
    images,
  }
}

/** Width and height from a PNG's IHDR, without decoding the image. */
function pngSize(bytes: Uint8Array): { width: number; height: number } {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength)
  return { width: view.getUint32(16), height: view.getUint32(20) }
}

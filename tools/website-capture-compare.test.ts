import { expect, test } from 'bun:test'
import {
  compareToReference,
  cutViewTiles,
  sha256,
  VIEW_TILE_OVERLAP,
  viewTileId,
  viewTileRanges,
  viewTileRows,
} from './website-capture-compare'
import { decodePng, encodePng } from './website-capture-png'

const image = (width: number, height: number, channels: 3 | 4 = 3) => ({
  width,
  colorType: channels === 3 ? 2 : 6,
  ancillary: [] as Uint8Array[],
  rows: Array.from({ length: height }, (_, y) => {
    const row = new Uint8Array(width * channels)
    for (let x = 0; x < width; x++)
      for (let c = 0; c < channels; c++)
        row[x * channels + c] = c === 3 ? 255 : (x * 7 + y * 13 + c * 50) & 0xff
    return row
  }),
})
type Image = ReturnType<typeof image>
const withPixel = (source: Image, y: number, x: number, delta: number) => {
  const copy = { ...source, rows: source.rows.map((row) => row.slice()) }
  const row = copy.rows[y]!
  row[x * 3] = (row[x * 3]! + delta) & 0xff
  return copy
}
const compare = (capture: Image, reference: Image) =>
  compareToReference({ bytes: encodePng(capture) }, encodePng(reference), 'ref.png').comparison

test('byte-identical captures are exact matches citing both hashes', () => {
  const bytes = encodePng(image(20, 30))
  const { comparison, images } = compareToReference({ bytes }, bytes.slice(), 'ref.png')
  expect(comparison).toEqual({
    reference: 'ref.png',
    result: 'identical',
    captureSha256: sha256(bytes),
    referenceSha256: sha256(bytes),
    captureSize: { width: 20, height: 30 },
    referenceSize: { width: 20, height: 30 },
  })
  expect(images).toBeUndefined()
})

test('equal pixels in different bytes or colour types are pixel-identical', () => {
  const base = image(20, 30)
  const text = new Uint8Array([0, 0, 0, 1, 116, 69, 88, 116, 120, 0, 0, 0, 0])
  const reencoded = { ...base, ancillary: [text] }
  expect(compare(base, reencoded).result).toBe('pixel-identical')
  expect(compare(base, image(20, 30, 4)).result).toBe('pixel-identical')
  // Without the capture bytes (a segmented frame) the result is never `identical`.
  const segmented = compareToReference(
    { image: decodePng(encodePng(base)) },
    encodePng(base),
    'ref.png',
  ).comparison
  expect([segmented.result, segmented.captureSha256]).toEqual(['pixel-identical', null])
})

test('a one-level rasterization difference is imperceptible, a visible one differs', () => {
  const base = image(20, 300)
  expect(compare(withPixel(base, 120, 4, 1), base)).toMatchObject({
    result: 'imperceptible',
    differingPixels: 1,
    maxChannelDelta: 1,
    changedRows: [{ top: 120, bottom: 120 }],
  })
  const visible = withPixel(withPixel(withPixel(base, 10, 0, 40), 20, 3, 40), 200, 3, 40)
  expect(compare(visible, base)).toMatchObject({
    result: 'differs',
    differingPixels: 3,
    maxChannelDelta: 40,
    changedRows: [
      { top: 10, bottom: 20 },
      { top: 200, bottom: 200 },
    ],
  })
  const resized = compare(image(20, 310), base)
  expect(resized).toMatchObject({
    result: 'differs',
    captureSize: { width: 20, height: 310 },
    referenceSize: { width: 20, height: 300 },
  })
  expect(resized.changedRows).toBeUndefined()
})

test('view tiles fit an image viewer without resizing', () => {
  expect(viewTileRows(1440)).toBe(798)
  expect(viewTileRows(390)).toBe(1568)
  for (let width = 100; width <= 4000; width += 37) {
    const rows = viewTileRows(width)
    expect(rows).toBeLessThanOrEqual(1568)
    expect(width * rows).toBeLessThanOrEqual(1_150_000)
  }
  expect(viewTileId('desktop', 'capture', 3, 10)).toBe('desktop-view-03-of-10')
  expect(viewTileId('desktop', 'reference', 3, 10)).toBe('desktop-reference-view-03-of-10')
})

test('view tile ranges cover the page with exact overlaps and no slivers', () => {
  for (const [height, rows] of [
    [6410, 798],
    [7443, 1568],
    [500, 798],
    [799, 798],
  ] as const) {
    const ranges = viewTileRanges(height, rows)
    expect(ranges[0]!.top).toBe(0)
    expect(ranges.at(-1)!.top + ranges.at(-1)!.height).toBe(height)
    for (const [i, range] of ranges.entries()) {
      expect(range.height).toBeLessThanOrEqual(rows)
      expect(range.height).toBeGreaterThan(VIEW_TILE_OVERLAP)
      if (i > 0) {
        const previous = ranges[i - 1]!
        expect(previous.top + previous.height - range.top).toBe(VIEW_TILE_OVERLAP)
      }
    }
  }
  expect(viewTileRanges(500, 798)).toEqual([{ top: 0, height: 500 }])
  const source = image(10, 400)
  const ranges = viewTileRanges(400, 150)
  for (const tile of cutViewTiles(decodePng(encodePng(source)), ranges)) {
    expect(decodePng(tile.bytes).rows).toEqual(source.rows.slice(tile.top, tile.top + tile.height))
  }
})

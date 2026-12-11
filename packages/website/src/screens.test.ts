import { expect, test } from 'bun:test'
import { existsSync } from 'node:fs'
import { join } from 'node:path'
import { SCREEN_VARIANTS, pickVariant, screenAsset } from './screens'

test('the narrowest matching variant wins, desktop by default', () => {
  expect(pickVariant(() => false).size).toBe('desktop')
  expect(pickVariant((m) => m === '(max-width: 1100px)').size).toBe('tablet')
  expect(pickVariant(() => true).size).toBe('phone')
})

test('every scene has a still and a video at every size, at the declared pixel size', async () => {
  for (const scene of ['dashboard', 'channels']) {
    for (const v of SCREEN_VARIANTS) {
      for (const ext of ['png', 'mp4'] as const) {
        expect(existsSync(join(import.meta.dir, screenAsset(scene, v.size, ext)))).toBe(true)
      }
      const png = new Uint8Array(await Bun.file(join(import.meta.dir, screenAsset(scene, v.size, 'png'))).arrayBuffer())
      const view = new DataView(png.buffer)
      expect([view.getUint32(16), view.getUint32(20)]).toEqual([v.width, v.height])
    }
  }
})

test('every scene recording script matches its variant size', async () => {
  const cols: Record<string, string> = { desktop: '141x38', tablet: '96x44', phone: '44x44' }
  for (const scene of ['dashboard', 'channels']) {
    for (const v of SCREEN_VARIANTS) {
      const script = await Bun.file(join(import.meta.dir, '..', 'scenes', `${scene}-${v.size}.json`)).json()
      expect(script.size).toBe(cols[v.size])
      // 8x16 CSS px cells, 20 CSS px padding, 2x device pixels, rounded up to even.
      const [w, h] = (script.size as string).split('x').map(Number) as [number, number]
      expect([(w * 8 + 40) * 2, (h * 16 + 40) * 2]).toEqual([v.width, v.height])
    }
  }
})

import { describe, expect, test } from 'bun:test'
import { buildFiles } from './build'
import { HEADLINE } from './constants'
import { OG_HEIGHT, OG_WIDTH, renderOgCard } from './og'

describe('renderOgCard', () => {
  test('is a self-contained card page drawing the wordmark, headline, and the dashboard capture', async () => {
    const html = renderOgCard()
    const files = await buildFiles()
    expect(html).toStartWith('<!doctype html>')
    expect(html).toContain('<link rel="stylesheet" href="/home.css">')
    expect(html).toContain(`width: ${OG_WIDTH}px; height: ${OG_HEIGHT}px`)
    expect(html).toContain('<b class="wordmark">Autobuild</b>')
    expect(html).toContain(`<h1 class="display">${HEADLINE}</h1>`)
    for (const [, path] of html.matchAll(/src="\/(assets\/[^"]+)"/g))
      expect(Object.hasOwn(files, path as string)).toBe(true)
  })
})

import { expect, test } from 'bun:test'
import { handleRequest } from './dev'

test('dev HTTP serves directory indexes, explicit files, redirects and 404s', async () => {
  const server = Bun.serve({ port: 0, fetch: handleRequest })
  try {
    for (const path of [
      '/',
      '/index.html',
      '/docs/',
      '/docs/index.html',
      '/docs/getting-started/',
      '/docs/getting-started/index.html',
    ]) {
      const response = await fetch(new URL(path, server.url))
      expect(response.status).toBe(200)
      expect(response.headers.get('content-type')).toBe('text/html; charset=utf-8')
      const html = await response.text()
      expect(html).toContain('<!doctype html>')
      expect(html).toContain('<link rel="icon" href="/favicon.svg"')
      expect(html).toContain('<link rel="icon" href="/favicon.ico"')
    }
    for (const [path, type] of [
      ['/favicon.svg', 'image/svg+xml'],
      ['/favicon.ico', 'image/x-icon'],
    ] as const) {
      const icon = await fetch(new URL(path, server.url))
      expect(icon.status).toBe(200)
      expect(icon.headers.get('content-type')).toBe(type)
      expect((await icon.arrayBuffer()).byteLength).toBeGreaterThan(0)
    }
    for (const path of ['/docs', '/docs/getting-started']) {
      const response = await fetch(new URL(`${path}?source=test`, server.url), {
        redirect: 'manual',
      })
      expect(response.status).toBe(308)
      expect(response.headers.get('location')).toBe(
        new URL(`${path}/?source=test`, server.url).toString(),
      )
    }
    const css = await fetch(new URL('/site.css', server.url))
    expect(css.status).toBe(200)
    expect(css.headers.get('content-type')).toContain('text/css')
    for (const path of ['/missing', '/missing/', '/docs/missing/', '/constructor'])
      expect((await fetch(new URL(path, server.url))).status).toBe(404)
  } finally {
    server.stop(true)
  }
})

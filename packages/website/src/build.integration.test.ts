import { beforeAll, afterAll, describe, expect, test } from 'bun:test'
import { mkdtemp, readdir, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { buildFiles, buildSite } from './build'
import { HEADLINE, LEAD, RELEASE_SERIES, REPO_URL, SETUP_PROMPT, SITE_URL } from './constants'

let defaultFiles: Awaited<ReturnType<typeof buildFiles>>
beforeAll(async () => {
  defaultFiles = Object.freeze(await buildFiles())
})

const tmp: string[] = []
afterAll(async () => {
  for (const dir of tmp) await rm(dir, { recursive: true, force: true })
})

describe('static site', () => {
  test('buildSite writes plain files', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'website-'))
    tmp.push(dir)
    await buildSite(dir)
    expect((await readdir(dir)).sort()).toEqual([
      'assets',
      'docs',
      'favicon.ico',
      'favicon.svg',
      'home.css',
      'index.html',
      'og.png',
      'site.css',
      'site.js',
    ])
    expect((await readdir(join(dir, 'assets'))).sort()).toEqual([
      ...['channels', 'dashboard'].flatMap((scene) =>
        ['desktop', 'phone', 'tablet'].map((size) => `${scene}-${size}.png`),
      ),
      'grain.png',
      'halo-body.png',
      'halo-hero.png',
      'halo-start.png',
    ])
  })

  test('every image, stylesheet and script the page names is a built file', async () => {
    const { 'index.html': html } = defaultFiles
    const local = [...html.matchAll(/(?:src|srcset|href)="\/([^"/][^"]*\.(?:png|css|js|ico|svg))"/g)].map(
      (m) => m[1] as string,
    )
    expect(local.length).toBeGreaterThanOrEqual(9)
    for (const path of local) expect(Object.hasOwn(defaultFiles, path)).toBe(true)
  })

  test('the landing page header links to Docs and GitHub side by side', () => {
    expect(defaultFiles['index.html']).toContain(
      `<nav aria-label="Site"><a href="/docs/">Docs</a><a href="${REPO_URL}">GitHub</a></nav>`,
    )
  })

  test('the hero: headline, lead, the copyable setup prompt, then the dashboard', async () => {
    const { 'index.html': html } = defaultFiles
    const hero = html.slice(html.indexOf('<section id="top"'), html.indexOf('</section>'))
    expect(hero).toContain(`<h1 class="display">${HEADLINE}</h1>`)
    expect(hero).toContain(`<p class="hero-lead">${LEAD}</p>`)
    expect(hero).toContain(`Let's use Autobuild. Check out the <a href="/docs/">Docs</a>.`)
    expect(SETUP_PROMPT).toBe(`Let's use Autobuild. Check out the Docs. ${SITE_URL}/docs/`)
    expect(hero).toContain(`data-copy="${SETUP_PROMPT.replace(/'/g, '&#39;')}"`)
    expect(hero).toContain('>Copy prompt</button>')
    expect(hero.indexOf('class="prompt"')).toBeLessThan(hero.indexOf('class="screen"'))
    expect(html).toContain(`Autobuild <span class="version">${RELEASE_SERIES}</span>`)
    expect(RELEASE_SERIES).toMatch(/^\d+\.\d+$/)
    expect(hero).toContain('data-tui="dashboard"')
    expect(hero).toContain('<source media="(max-width: 760px)" srcset="/assets/dashboard-phone.png" width="784" height="1488">')
    expect(hero).toContain('<source media="(max-width: 1100px)" srcset="/assets/dashboard-tablet.png" width="1616" height="1488">')
    expect(hero).toContain('src="/assets/dashboard-desktop.png" width="2336" height="1296"')
  })

  test('the page opens and closes on the same setup prompt', async () => {
    const { 'index.html': html } = defaultFiles
    const prompts = html.match(/<div class="prompt">[\s\S]*?<\/button><\/div><\/div>/g)
    expect(prompts).toHaveLength(2)
    expect(prompts![0]).toBe(prompts![1] as string)
    expect(html.slice(html.lastIndexOf('<section'))).toContain('Start with one ticket')
  })

  test('structure: one h1, an eyebrow and h2 per body section, described figures', async () => {
    const { 'index.html': html } = defaultFiles
    expect(html.match(/<h1[ >]/g)).toHaveLength(1)
    expect(html.match(/<h2[ >]/g)).toHaveLength(6)
    const eyebrows = [...html.matchAll(/<div class="eyebrow">([^<]+)<\/div>/g)].map((m) => m[1])
    expect(eyebrows).toEqual([
      'autobuild · the board',
      'autobuild · org structure',
      'autobuild · integrations',
      'autobuild · guardrails',
      'autobuild · skills',
      'autobuild · get started',
    ])
    expect(html.match(/role="img" aria-label="[^"]+"/g)).toHaveLength(1)
    // Both captures carry alt text; decorative halos are hidden from assistive tech.
    expect(html.match(/<img src="\/assets\/[a-z]+-desktop\.png"[^>]* alt="[^"]{40,}"/g)).toHaveLength(2)
    expect(html.match(/<img class="halo [^"]+"[^>]* alt="" aria-hidden="true"/g)).toHaveLength(3)
    const ids = [...html.matchAll(/\bid="([^"]+)"/g)].map((m) => m[1])
    expect(new Set(ids).size).toBe(ids.length)
  })

  test('the org chart lines up as a tree', async () => {
    const { 'index.html': html } = defaultFiles
    const pre = html.match(/<div class="org"[^>]*><pre>([\s\S]*?)<\/pre>/)![1]!
    const text = pre.replace(/<[^>]+>/g, '').split('\n')
    expect(text.slice(0, 7)).toEqual([
      'you                   vision and taste',
      '└── director          tickets and merges',
      '    ├── build lead    runs one build',
      '    │   ├── planner   plans the change',
      '    │   ├── coder     writes the code',
      '    │   ├── reviewer  plan, then diff',
      '    │   └── tester    checks criteria',
    ])
  })

  test('each integration group shows an example selection and room for a custom adapter', async () => {
    const { 'index.html': html } = defaultFiles
    expect(html.match(/class="seam-name"/g)).toHaveLength(3)
    expect(html.match(/role="radiogroup"/g)).toHaveLength(3)
    for (const [i, selected] of ['Linear', 'Claude Code', 'GitHub'].entries()) {
      expect(html).toContain(`type="radio" name="seam-${i}" value="${selected}" checked`)
      expect(html).toContain(`type="radio" name="seam-${i}" value="your adapter"`)
    }
    expect(html.match(/class="seam-slot"/g)).toHaveLength(3)
    for (const adapter of ['Local files', 'GitHub Issues', 'Claude Code', 'Codex', 'Local Git'])
      expect(html).toContain(adapter)
  })

  test('a shared link previews with the headline, the lead, and the card image', async () => {
    const { 'index.html': html, 'og.png': png } = defaultFiles
    const head = html.slice(0, html.indexOf('<body'))
    const meta = (selector: string): string | undefined =>
      new RegExp(`<meta (?:property|name)="${selector}" content="([^"]*)">`).exec(head)?.[1]
    expect(meta('description')).toBe(LEAD)
    expect(meta('og:title')).toBe(HEADLINE)
    expect(meta('og:description')).toBe(LEAD)
    expect(meta('og:url')).toBe(`${SITE_URL}/`)
    expect(meta('og:image')).toBe(`${SITE_URL}/og.png`)
    expect(meta('og:image:width')).toBe('1200')
    expect(meta('og:image:height')).toBe('630')
    expect(meta('og:image:alt')).toBeTruthy()
    expect(meta('twitter:card')).toBe('summary_large_image')
    expect(meta('twitter:image')).toBe(`${SITE_URL}/og.png`)
    expect(head).toContain(`<link rel="canonical" href="${SITE_URL}/">`)
    // The tracked card is a 1200x630 PNG: the signature, then IHDR width and height.
    expect([...png.slice(0, 8)]).toEqual([137, 80, 78, 71, 13, 10, 26, 10])
    const view = new DataView(png.buffer, png.byteOffset, png.byteLength)
    expect([view.getUint32(16), view.getUint32(20)]).toEqual([1200, 630])
  })

  test('no resources beyond its own files and the webfont', async () => {
    const { 'index.html': html, 'site.js': js } = defaultFiles
    const hosts = [...html.matchAll(/(?:src|href)="(https?:\/\/[^"]+)"/g)].map(
      (m) => new URL((m[1] ?? '').replace(/&amp;/g, '&')).host,
    )
    expect(new Set(hosts)).toEqual(
      new Set(['fonts.googleapis.com', 'github.com', 'www.autobuild.run']),
    )
    expect(js).not.toContain('fetch(')
  })

  test('the landing palette is the TUI captures\' own', async () => {
    const { 'home.css': css } = defaultFiles
    for (const hex of ['#101219', '#14171d', '#dcdfe5', '#72b8b6', '#d8aa5b', '#74b986'])
      expect(css).toContain(hex)
    expect(css).toContain('url(/assets/grain.png)')
  })

  test('docs styles keep to the flat grid', async () => {
    const { 'site.css': css } = defaultFiles
    expect(css).not.toMatch(/box-shadow|gradient|text-shadow|italic/)
    expect(css).not.toMatch(/border-radius\s*:\s*[^0;\s]/)
    for (const m of css.matchAll(/font-weight\s*:\s*(\d+)/g))
      expect(['400', '700']).toContain(m[1] as string)
  })
})

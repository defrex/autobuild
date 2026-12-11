import { beforeAll, expect, test } from 'bun:test'
import { mkdtemp, readdir, readFile, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { buildFiles, buildSite } from './build'

let defaultFiles: Awaited<ReturnType<typeof buildFiles>>
beforeAll(async () => {
  defaultFiles = Object.freeze(await buildFiles())
})
import {
  renderDocsPage,
  prepareHeadings,
  renderDocsNavigation,
  renderPager,
  REPO_REFERENCES,
} from './docs'
import { DEFAULT_DOCS_ROOT, loadDocsPages } from './docs-content'
import {
  DOCS_BASELINE_DIR,
  REGENERATE,
  renderDocsBaseline,
  writeDocsBaseline,
} from './docs-baseline'
const DOCS_PAGES = await loadDocsPages()

import { CONTENT_SOURCE_URL, REPO_SOURCE_URL, REPO_URL, SITE_URL } from './constants'

test('docs emit complete shared navigation and distinct metadata with rooted assets', async () => {
  const files = defaultFiles
  expect(DOCS_PAGES.map((p) => p.path)).toEqual([
    '/docs/',
    '/docs/getting-started/',
    '/docs/tickets/',
    '/docs/operating/',
    '/docs/configuration/',
  ])
  expect(new Set(DOCS_PAGES.map((p) => p.title)).size).toBe(DOCS_PAGES.length)
  expect(new Set(DOCS_PAGES.map((p) => p.description)).size).toBe(DOCS_PAGES.length)
  for (const page of DOCS_PAGES) {
    const html = files[page.file]!
    expect(html).toContain(`<title>${page.title} · Autobuild docs</title>`)
    expect(html).toContain(`<meta name="description" content="${page.description}">`)
    expect(html).toContain(`<link rel="canonical" href="${SITE_URL}${page.path}">`)
    expect(html).toContain(`<meta property="og:url" content="${SITE_URL}${page.path}">`)
    expect(html).toContain('href="/site.css"')
    expect(html).toContain(`content="${SITE_URL}/og.png"`)
    expect(html).toContain('<script type="module" src="/site.js"></script>')
    expect(html.match(/<h1[ >]/g)).toHaveLength(1)
    expect(html.match(/data-docs-copy/g)).toHaveLength(1)
    expect(html).toContain(
      'type="button" class="docs-copy" data-docs-copy data-markdown-exclude>Copy as Markdown</button>',
    )
    expect(html).toContain('role="status" aria-live="polite" aria-atomic="true"></span>')
    expect(html.match(/aria-current="page"/g)).toHaveLength(3)
    for (const label of ['Site', 'Documentation']) {
      const nav = html.match(new RegExp(`<nav[^>]*aria-label="${label}"[^>]*>[\\s\\S]*?</nav>`))![0]
      expect(nav.match(/aria-current="page"/g)).toHaveLength(label === 'Site' ? 2 : 1)
    }
    expect(html).toContain(`href="${page.path}" aria-current="page"`)
    expect(html).toContain(`href="${REPO_URL}"`)
    expect(html).toContain('href="/"')
    for (const entry of DOCS_PAGES) expect(html).toContain(`href="${entry.path}"`)
  }
})

test('build writes all docs pages and cleans stale output', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'website-docs-'))
  try {
    await Bun.write(join(dir, 'stale.html'), 'stale')
    await buildSite(dir)
    expect(await Bun.file(join(dir, 'stale.html')).exists()).toBe(false)
    for (const page of DOCS_PAGES)
      expect(await readFile(join(dir, page.file), 'utf8')).toBe(renderDocsPage(page, DOCS_PAGES))
  } finally {
    await rm(dir, { recursive: true, force: true })
  }
})

test('all generated local hrefs and fragments resolve to emitted files and IDs', async () => {
  const files = defaultFiles
  for (const [name, html] of Object.entries(files)) {
    if (!name.endsWith('.html') || typeof html !== 'string') continue
    for (const match of html.matchAll(/href="([^"]+)"/g)) {
      const url = new URL(match[1]!, `${SITE_URL}/${name}`)
      if (url.origin !== SITE_URL) continue
      const target = url.pathname.endsWith('/')
        ? `${url.pathname.slice(1)}index.html`
        : url.pathname.slice(1)
      expect(target in files).toBe(true)
      if (url.hash) expect(files[target as `${string}.html`]).toContain(`id="${url.hash.slice(1)}"`)
    }
  }
})

test('articles use on-site navigation and current GitHub references', () => {
  for (const page of DOCS_PAGES) {
    for (const [, href] of page.content.matchAll(/href="([^"]+)"/g)) {
      const url = new URL(href!, SITE_URL + page.path).href
      expect(
        url.startsWith(`${SITE_URL}/docs/`) ||
          url.startsWith(`${REPO_SOURCE_URL}/`) ||
          url === `${REPO_URL}/releases`,
        `${page.source} links to ${url}`,
      ).toBe(true)
    }
    expect(page.content).not.toContain('<script')
  }
})

test('docs pages match the committed per-page baseline', async () => {
  const expected = renderDocsBaseline(DOCS_PAGES)
  const names = (await readdir(DOCS_BASELINE_DIR)).filter((name) => name.endsWith('.json')).sort()
  expect(names, `baseline files differ from published pages; run ${REGENERATE}`).toEqual(
    [...expected.keys()].sort(),
  )
  for (const name of names) {
    const text = await readFile(join(DOCS_BASELINE_DIR, name), 'utf8')
    expect(JSON.parse(text), `${name}: regenerate with ${REGENERATE}`).toEqual(
      JSON.parse(expected.get(name)!),
    )
    expect(text, `${name}: regenerate with ${REGENERATE}`).toBe(expected.get(name)!)
  }
})

test('docs baseline regeneration is idempotent, per page, and removes stale files', async () => {
  const root = await mkdtemp(join(tmpdir(), 'website-docs-baseline-'))
  try {
    const docs = join(root, 'docs')
    const out = join(root, 'baseline')
    await Bun.write(
      join(docs, 'alpha.md'),
      '---\ntitle: Alpha\ngroup: start\ndescription: First page.\norder: 1\n---\n# Alpha\n\n## One\n\nAlpha words.\n',
    )
    await Bun.write(
      join(docs, 'beta.md'),
      '---\ntitle: Beta\ngroup: concepts\ndescription: Second page.\norder: 2\n---\n# Beta\n\nBeta words.\n\n```\nbun ab\n```\n',
    )
    await Bun.write(join(out, 'gone.json'), '{}\n')
    await Bun.write(join(out, 'notes.txt'), 'kept')
    const snapshot = async () => {
      const names = (await readdir(out)).sort()
      return Object.fromEntries(
        await Promise.all(
          names.map(async (name) => [name, await readFile(join(out, name), 'utf8')]),
        ),
      ) as Record<string, string>
    }
    await writeDocsBaseline(out, docs)
    const first = await snapshot()
    expect(Object.keys(first)).toEqual(['alpha.json', 'beta.json', 'notes.txt'])
    await writeDocsBaseline(out, docs)
    expect(await snapshot()).toEqual(first)
    await writeFile(
      join(docs, 'beta.md'),
      '---\ntitle: Beta\ngroup: concepts\ndescription: Second page.\norder: 2\n---\n# Beta\n\nChanged words.\n\n```\nbun ab\n```\n',
    )
    await writeDocsBaseline(out, docs)
    const second = await snapshot()
    expect(second['alpha.json']).toBe(first['alpha.json']!)
    expect(second['beta.json']).not.toBe(first['beta.json']!)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('every discovered article preserves rendering, headings, and shared navigation', () => {
  for (const page of DOCS_PAGES) {
    const html = renderDocsPage(page, DOCS_PAGES)
    const article = html.split('aria-atomic="true"></span>')[1]!.split('</article>')[0]!
    expect(article).toBe(prepareHeadings(page.content).html)
    expect(html).toContain(`${page.group} · ${page.label.toLowerCase()}`)
    expect(html).toContain(`${CONTENT_SOURCE_URL}/${page.source}`)
    const ids = [...html.matchAll(/\bid="([^"]+)"/g)].map((match) => match[1])
    expect(new Set(ids).size).toBe(ids.length)
    for (const [path] of REPO_REFERENCES) expect(html).toContain(`${REPO_SOURCE_URL}/${path}`)
    const nav = renderDocsNavigation(page, DOCS_PAGES)
    expect(html.split(nav)).toHaveLength(3)
    expect([...nav.matchAll(/docs-group-label">([^<]+)/g)].map((m) => m[1])).toEqual([
      'start/',
      'guides/',
      'repo/',
    ])
  }
})

test('pager boundaries and synthetic additions derive from the same registry', () => {
  expect(renderPager(DOCS_PAGES[0]!, DOCS_PAGES)).not.toContain('← previous')
  expect(renderPager(DOCS_PAGES.at(-1)!, DOCS_PAGES)).not.toContain('next →')
  const middle = renderPager(DOCS_PAGES[2]!, DOCS_PAGES)
  expect(middle).toContain('Getting started')
  expect(middle).toContain('Follow a build')
  const extra = { ...DOCS_PAGES.at(-1)!, path: '/docs/new/', label: 'New page' }
  const pages = [...DOCS_PAGES, extra]
  expect(renderDocsNavigation(extra, pages)).toContain('New page')
  expect(renderPager(DOCS_PAGES.at(-1)!, pages)).toContain('New page')
  expect(renderPager(extra, pages)).toContain(DOCS_PAGES.at(-1)!.label)
})

test('guided setup ends with the user opening the dashboard', () => {
  const [human, agent] = DOCS_PAGES.find((p) => p.path === '/docs/getting-started/')!
    .content.split('<h2>For coding agents</h2>')
  expect(human).toBeDefined()
  expect(agent).toBeDefined()
  expect(human!.match(/<pre[^>]*><code[^>]*>[^<]+/g)?.map((s) => s.split('>').pop()!.trim())).toEqual([
    'npm install -D @defrex/autobuild',
    'npx ab init',
    'npx ab up',
  ])
  expect(human).not.toContain('autobuild.toml')
  expect(agent).toContain('npx ab --json init')
})

test('the overview sends agents to a non-interactive setup path before starting work', () => {
  const overview = defaultFiles['docs/index.html']!
  const setup = defaultFiles['docs/getting-started/index.html']!
  expect(overview).toContain('href="/docs/getting-started/#for-coding-agents"')
  expect(setup).toContain('id="for-coding-agents"')
  expect(setup).toContain('ab init --no-agent')
  expect(setup).toContain('ab --json doctor')
  expect(setup).toContain('<blockquote>')
})

test('retired server documentation has no source, route or link in the site', async () => {
  const files = defaultFiles
  for (const slug of [
    'hosted-service',
    'hosted-dispatcher',
    'hosted-dispatcher-cutover-validation',
    'mcp',
  ]) {
    expect(await Bun.file(join(DEFAULT_DOCS_ROOT, `${slug}.md`)).exists()).toBe(false)
    expect(DOCS_PAGES.some((page) => page.path === `/docs/${slug}/`)).toBe(false)
    expect(files[`docs/${slug}/index.html`]).toBeUndefined()
    for (const content of Object.values(files)) {
      if (typeof content !== 'string') continue
      expect(content).not.toMatch(
        new RegExp(`(?:href|src)=["'][^"']*(?:/docs/${slug}/|(?:^|/)${slug}\\.md)`),
      )
    }
  }
})

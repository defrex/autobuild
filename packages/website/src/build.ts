import { mkdir, readdir, rm } from 'node:fs/promises'
import { dirname, join } from 'node:path'
import { renderPage } from './page'
import { renderDocsPage } from './docs'
import { loadDocsPages } from './docs-content'

const SRC = import.meta.dir
export const DEFAULT_OUT = join(SRC, '..', 'dist')

export interface SiteFiles {
  [path: `${string}.html`]: string
  'index.html': string
  'favicon.svg': string
  'favicon.ico': Uint8Array<ArrayBuffer>
  /** The docs stylesheet. */
  'site.css': string
  /** The landing page stylesheet. */
  'home.css': string
  'site.js': string
  /** The link-preview card: a screenshot of `renderOgCard`. */
  'og.png': Uint8Array<ArrayBuffer>
  /** The landing page's TUI captures and background textures. */
  [path: `assets/${string}.png`]: Uint8Array<ArrayBuffer>
}

const bytes = async (path: string): Promise<Uint8Array<ArrayBuffer>> =>
  new Uint8Array(await Bun.file(path).arrayBuffer())

/** Every PNG under `src/assets/`, keyed by its served path. */
export async function assetFiles(): Promise<Record<`assets/${string}.png`, Uint8Array<ArrayBuffer>>> {
  const names = (await readdir(join(SRC, 'assets'))).filter((name) => name.endsWith('.png')).sort()
  return Object.fromEntries(
    await Promise.all(
      names.map(async (name) => [`assets/${name}`, await bytes(join(SRC, 'assets', name))]),
    ),
  )
}

/** Everything the site is made of, as text. */
export async function buildFiles(docsRoot?: string): Promise<SiteFiles> {
  const pages = await loadDocsPages(docsRoot)
  const bundle = await Bun.build({
    entrypoints: [join(SRC, 'client.ts')],
    minify: true,
    target: 'browser',
  })
  if (!bundle.success) throw new Error(bundle.logs.map(String).join('\n'))
  const [output] = bundle.outputs
  return {
    ...Object.fromEntries(pages.map((page) => [page.file, renderDocsPage(page, pages)])),
    'index.html': renderPage(),
    'favicon.svg': await Bun.file(join(SRC, 'favicon.svg')).text(),
    'favicon.ico': await bytes(join(SRC, 'favicon.ico')),
    'site.css': await Bun.file(join(SRC, 'styles.css')).text(),
    'home.css': await Bun.file(join(SRC, 'home.css')).text(),
    'site.js': await (output as Bun.BuildArtifact).text(),
    'og.png': await bytes(join(SRC, 'og.png')),
    ...(await assetFiles()),
  }
}

export async function buildSite(outDir: string = DEFAULT_OUT): Promise<string> {
  const files = await buildFiles()
  await rm(outDir, { recursive: true, force: true })
  await mkdir(outDir, { recursive: true })
  for (const [name, content] of Object.entries(files)) {
    const destination = join(outDir, name)
    await mkdir(dirname(destination), { recursive: true })
    await Bun.write(destination, content)
  }
  return outDir
}

if (import.meta.main) {
  const out = await buildSite()
  console.log(`built the site into ${out}`)
}

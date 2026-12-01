import { existsSync } from 'node:fs'
import { mkdir, mkdtemp, readFile, rm, stat, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join, relative, resolve, sep } from 'node:path'
import { buildFiles, type SiteFiles } from '../packages/website/src/build'
import { SEAMS } from '../packages/website/src/seams'
import {
  compareToReference,
  cutViewTiles,
  ordinal,
  type ReferenceComparison,
  type ViewTile,
  viewTileId,
  viewTileRanges,
  viewTileRows,
} from './website-capture-compare'
import { CaptureError, inspectPaint, type PaintRegion } from './website-capture-paint'
import { ARTIFACT_MAX_BYTES, type DecodedPng, decodePng, tilePng } from './website-capture-png'

const REPO_ROOT = join(import.meta.dir, '..')
export const DEFAULT_OUTPUT_DIR = join(REPO_ROOT, '.ab', 'website-frames')

/** Sanity ceiling on page height; taller pages are captured in segments up to it. */
export const MAX_PAGE_HEIGHT = 262_144
/** Tallest browser window one screenshot uses; taller pages are shot in vertical segments. */
export const SEGMENT_HEIGHT = 16_384
const ATTEMPTS = 2

export type CaptureFiles = Record<string, string | Uint8Array<ArrayBuffer>> & {
  'index.html': string
  'site.css': string
  'site.js': string
}

export interface WebsiteFrame {
  docsState?: 'menu' | 'toc' | 'scrolled'
  viewportHeight?: number
  page?: string
  kind?: 'landing' | 'docs'
  motion?: 'reduce' | 'normal'
  figure?: string
  sample?: 'start' | 'midpoint' | 'final'
  duration?: number
  id: string
  width: number
  /** Switch the seam selector to fully remote before measuring and shooting. */
  remote: boolean
  /** The approved reference screenshot this frame is judged against. */
  reference?: string
}

export const WEBSITE_FRAMES: readonly WebsiteFrame[] = [
  { id: 'desktop', width: 1440, remote: false, reference: 'design/website/reference-desktop.png' },
  { id: 'phone', width: 390, remote: false, reference: 'design/website/reference-phone.png' },
  {
    id: 'desktop-remote',
    width: 1440,
    remote: true,
    reference: 'design/website/reference-desktop-remote.png',
  },
  // The design ships no 390px remote shot: this frame is judged against the local phone
  // reference for layout and spacing only, and its seam states differ by design.
  {
    id: 'phone-remote',
    width: 390,
    remote: true,
    reference: 'design/website/reference-phone-remote.png',
  },
]

/** Encode the complete UTF-8 path, preserving slash/dash and Unicode distinctions. */
export function artifactId(path: string): string {
  return Buffer.from(path).toString('hex')
}

export function discoverFrames(files: CaptureFiles): WebsiteFrame[] {
  return [
    ...WEBSITE_FRAMES.map((f) => ({
      ...f,
      page: 'index.html',
      kind: 'landing' as const,
      motion: 'reduce' as const,
    })),
    ...(Object.hasOwn(files, 'docs/builds/index.html')
      ? [
          { id: 'docs-builds-menu', width: 390, docsState: 'menu' as const },
          { id: 'docs-builds-toc', width: 390, docsState: 'toc' as const },
          { id: 'docs-builds-720', width: 720 },
          { id: 'docs-builds-intermediate', width: 1000 },
          {
            id: 'docs-builds-scrolled',
            width: 1440,
            docsState: 'scrolled' as const,
            viewportHeight: 900,
          },
        ].map((frame) => ({
          ...frame,
          page: 'docs/builds/index.html',
          kind: 'docs' as const,
          motion: 'reduce' as const,
          remote: false,
        }))
      : []),
    ...(Object.hasOwn(files, 'docs/seams/index.html')
      ? [1440, 390].map((width) => ({
          id: `docs-seams-remote-${width}`,
          page: 'docs/seams/index.html',
          kind: 'docs' as const,
          motion: 'reduce' as const,
          width,
          remote: true,
        }))
      : []),
    ...Object.keys(files)
      .filter((p) => p.startsWith('docs/') && p.endsWith('.html'))
      .sort()
      .flatMap((page) =>
        [1440, 390].map((width) => ({
          id: `docs-${artifactId(page)}-${width}`,
          page,
          kind: 'docs' as const,
          motion: 'reduce' as const,
          width,
          remote: false,
        })),
      ),
  ]
}

/** Pixels between consecutive sections, and from the last section to the footer. */
export function expectedSectionGap(frame: WebsiteFrame): number {
  return frame.width >= 720 ? 288 : 192
}

/** The closing section's terminal-to-button gap; in-section spacing is unchanged. */
export const EXPECTED_CTA_GAP = 48

export interface ChipProbe {
  seam: string
  adapter: string
  pressed: string | null
}

export interface FigureProbe {
  id: string
  animated: boolean
  duration?: number
  timeMs?: number
  complete?: boolean
  still?: boolean
}

/** Expand discovered animated figures in stable start/midpoint/final order. */
export function motionFrames(frame: WebsiteFrame, figures: FigureProbe[]): WebsiteFrame[] {
  if (frame.motion !== 'reduce') return []
  return figures
    .filter((figure) => figure.animated)
    .flatMap((figure) =>
      (['start', 'midpoint', 'final'] as const).map((sample) => ({
        ...frame,
        reference: undefined,
        id: `${frame.id}-figure-${artifactId(figure.id)}-${sample}`,
        motion: 'normal' as const,
        figure: figure.id,
        duration: figure.duration,
        sample,
      })),
    )
}

export interface Probe {
  docs?: {
    menuExpanded: boolean
    tocExpanded: boolean
    active: string[]
    expectedActive: string | null
    leftVisible: boolean
    rightVisible: boolean
    leftTop: number
    rightTop: number
    scrollY: number
    codeContained: boolean
    copyPresent: boolean
    copyHeight: number
    copyPlaced: boolean
  }
  paintRegions?: PaintRegion[]
  readiness?: { fonts: string; elapsedMs: number }
  error?: string
  reducedMotion: boolean
  still: boolean
  figures: FigureProbe[]
  scrollWidth: number
  innerWidth: number
  scrollHeight: number
  stylesheetLoaded: boolean
  lean: string | null
  status: string | null
  /** True once the knob has no running animation or transition. */
  knobSettled: boolean
  /** The adapter id pressed in the runtime row. */
  runtime: string | null
  chips: ChipProbe[]
  /** Gap between each pair of consecutive `main .section` elements, in whole pixels. */
  sectionGaps: number[]
  /** Last section's bottom to the footer's top. */
  footerGap: number
  /** Closing section's `.terminal` bottom to its `.actions` top. */
  ctaGap: number
}

export function chromiumBinary(
  env: Record<string, string | undefined> = process.env,
  exists: (path: string) => boolean = existsSync,
  which: (name: string) => string | undefined | null = (name) => Bun.which(name),
): string | undefined {
  for (const value of [env.CHROMIUM_BIN, env.CHROME_BIN]) {
    if (value && exists(value)) return value
  }
  for (const path of [
    '/usr/bin/chromium',
    '/usr/bin/chromium-browser',
    '/usr/bin/google-chrome',
    '/usr/bin/google-chrome-stable',
    '/Applications/Chromium.app/Contents/MacOS/Chromium',
    '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
  ]) {
    if (exists(path)) return path
  }
  for (const name of ['chromium', 'chromium-browser', 'google-chrome', 'google-chrome-stable']) {
    const found = which(name)
    if (found) return found
  }
  return undefined
}

/** Longer than the knob's 200ms glide, so the remote frame is probed after it should have settled. */
const KNOB_SETTLE_MS = 350

function probeScript(frame: WebsiteFrame): string {
  const remote = frame.remote
  const realtime = frame.kind !== 'docs'
  return `<script>
addEventListener('unhandledrejection', event => { window.__captureReadinessError = String(event.reason) })
addEventListener('DOMContentLoaded', () => setTimeout(async () => {
  ${frame.docsState === 'menu' ? `document.querySelector('[data-site-menu]')?.click()` : ''}
  ${frame.docsState === 'toc' ? `document.querySelector('[data-toc-toggle]')?.click()` : ''}
  ${frame.docsState === 'scrolled' ? `window.scrollTo(0, document.querySelectorAll('article h2')[2]?.offsetTop - 24 || 600)` : ''}
  ${remote ? `document.querySelector('[data-set="remote"]')?.click()` : ''}
  setTimeout(async () => {
    const started = performance.now()
    ${
      realtime
        ? `await document.fonts.ready
    await Promise.all([...document.images].map(async image => {
      if (!image.complete) await new Promise(resolve => { image.addEventListener('load', resolve, {once:true}); image.addEventListener('error', resolve, {once:true}) })
      if (image.naturalWidth) await image.decode()
    }))`
        : ''
    }
    ${frame.docsState === 'scrolled' ? `await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))` : ''}
    const knob = document.querySelector('.knob')
    // Chromium's virtual-time budget freezes the animation clock, so the glide never advances on
    // its own; finish it so the shot shows the settled knob, then check it sits at the rail's end.
    knob?.getAnimations().forEach((a) => a.finish())
    const rail = knob?.parentElement
    const knobSettled =
      knob !== null && knob !== undefined && knob.getAnimations().length === 0 &&
      (${remote ? 'true' : 'false'} ? knob.offsetLeft + knob.offsetWidth === rail.clientWidth : knob.offsetLeft === 0)
    const frame = ${JSON.stringify(frame)}
    const figures = []
    let error
    try {
      const ids = new Set()
      for (const node of document.querySelectorAll('[data-capture-figure], [data-capture-animated]')) {
        const id = node.getAttribute('data-capture-figure')
        if (!id || ids.has(id)) throw Error('missing or duplicate figure id')
        ids.add(id)
        const animated = node.hasAttribute('data-capture-animated')
        const record = { id, animated }
        if (animated) {
          const adapter = window.__websiteCapture?.[id]
          if (!adapter || !Number.isFinite(adapter.duration) || adapter.duration <= 0) throw Error('invalid or missing adapter: ' + id)
          await adapter.ready
          const target = frame.figure === id
          const timeMs = target ? (frame.sample === 'final' ? adapter.duration : frame.sample === 'midpoint' ? adapter.duration / 2 : 0) : 0
          const ack = await adapter.seek(timeMs, { still: !target })
          if (!ack || ack.timeMs !== timeMs || (target && frame.sample === 'final' && ack.complete !== true) || (!target && ack.still !== true)) throw Error('invalid seek/final/still acknowledgement: ' + id)
          Object.assign(record, ack, { duration: adapter.duration })
        }
        figures.push(record)
      }
    } catch (e) { error = String(e) }
    ${realtime ? `await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))` : ''}
    const paintRegions = []
    ${
      frame.kind !== 'docs'
        ? `
    for (const selector of ['header', 'h1', 'main .section h2', '[data-capture-figure]', 'footer']) {
      const anchors = [...document.querySelectorAll(selector)]
      if (!anchors.length) error = 'missing expected DOM anchor: ' + selector
      for (const anchor of anchors) {
        const walker = document.createTreeWalker(anchor, NodeFilter.SHOW_TEXT)
        while (walker.nextNode()) {
          const node = walker.currentNode
          if (!node.textContent.trim() || node.parentElement.closest('script,style')) continue
          const style = getComputedStyle(node.parentElement)
          if (style.visibility !== 'visible' || Number(style.opacity) === 0) continue
          let parent = node.parentElement, background
          while (parent) {
            const color = getComputedStyle(parent).backgroundColor
            if (color !== 'rgba(0, 0, 0, 0)' && color !== 'transparent') { background = color; break }
            parent = parent.parentElement
          }
          const rgb = color => (color?.match(/[\\d.]+/g) || ['255','255','255']).slice(0,3).map(Number)
          const range = document.createRange(); range.setStart(node, node.textContent.search(/\\S/)); range.setEnd(node, node.textContent.trimEnd().length)
          for (const rect of range.getClientRects()) {
            if (rect.width < 8 || rect.height < 8) continue
            paintRegions.push({label: selector + ': ' + node.textContent.trim().slice(0,60), x:rect.x, y:rect.y, width:rect.width, height:rect.height, foreground:rgb(style.color), background:rgb(background)})
          }
        }
      }
    }`
        : ''
    }
    const still = !document.getAnimations().some(a => a.playState === 'running' || a.pending)
    const root = document.documentElement
    const sheet = [...document.styleSheets].find((s) => (s.href || '').endsWith('/site.css'))
    const selector = document.querySelector('.seam-selector')
    const sections = [...document.querySelectorAll('main .section')]
    const rects = sections.map((s) => s.getBoundingClientRect())
    const sectionGaps = rects.slice(1).map((r, i) => Math.round(r.top - rects[i].bottom))
    const footer = document.querySelector('footer')
    const footerGap = footer && rects.length ? Math.round(footer.getBoundingClientRect().top - rects[rects.length - 1].bottom) : -1
    const closing = sections[sections.length - 1]
    const terminal = closing?.querySelector('.terminal')
    const actions = closing?.querySelector('.actions')
    const ctaGap = terminal && actions ? Math.round(actions.getBoundingClientRect().top - terminal.getBoundingClientRect().bottom) : -1
    const docsRoot = document.querySelector('[data-docs]')
    const left = document.querySelector('.docs-nav')
    const right = document.querySelector('.docs-toc')
    const visible = (node) => Boolean(node && getComputedStyle(node).display !== 'none')
    const headings = [...document.querySelectorAll('article h2')]
    const expectedHeading = scrollY > 0 && scrollY + innerHeight >= root.scrollHeight - 2 ? headings.at(-1) : headings.filter(h => h.getBoundingClientRect().top <= 24).at(-1) || headings[0]
    const copy = document.querySelector('[data-docs-copy]')
    const copyRect = copy?.getBoundingClientRect()
    const titleRect = document.querySelector('article h1')?.getBoundingClientRect()
    const docs = docsRoot ? {
      menuExpanded: document.querySelector('[data-site-menu]')?.getAttribute('aria-expanded') === 'true',
      tocExpanded: document.querySelector('[data-toc-toggle]')?.getAttribute('aria-expanded') === 'true',
      active: [...document.querySelectorAll('[data-section][aria-current="location"]')].map(a => a.dataset.section),
      expectedActive: expectedHeading?.id || null,
      leftVisible: visible(left), rightVisible: visible(right),
      leftTop: left?.getBoundingClientRect().top || 0, rightTop: right?.getBoundingClientRect().top || 0,
      scrollY,
      copyPresent: Boolean(copy && copy.textContent === 'Copy as Markdown'),
      copyHeight: copyRect?.height || 0,
      copyPlaced: Boolean(copyRect && titleRect && (innerWidth < 720 ? copyRect.top >= titleRect.bottom && copyRect.left === titleRect.left : copyRect.left >= titleRect.right && copyRect.top < titleRect.bottom)),
      codeContained: [...document.querySelectorAll('article pre')].every(pre => pre.getBoundingClientRect().right <= innerWidth && pre.getBoundingClientRect().left >= 0 && getComputedStyle(pre).overflowX === 'auto'),
    } : undefined
    const probe = { docs, paintRegions, readiness: {fonts: document.fonts.status, elapsedMs: performance.now() - started},
      error, figures, still,
      reducedMotion: matchMedia('(prefers-reduced-motion: reduce)').matches,
      sectionGaps,
      footerGap,
      ctaGap,
      scrollWidth: root.scrollWidth,
      innerWidth: innerWidth,
      scrollHeight: root.scrollHeight,
      stylesheetLoaded: Boolean(sheet && sheet.cssRules.length > 0),
      lean: selector ? selector.getAttribute('data-lean') : null,
      status: document.querySelector('[data-status]')?.textContent ?? null,
      knobSettled,
      runtime: document.querySelector('.chip[data-seam="runtime"][aria-pressed="true"]')?.dataset.adapter ?? null,
      chips: [...document.querySelectorAll('.chip')].map((c) => ({
        seam: c.dataset.seam,
        adapter: c.dataset.adapter,
        pressed: c.getAttribute('aria-pressed'),
      })),
    }
    const meta = document.createElement('meta')
    meta.name = 'capture-probe'
    meta.content = JSON.stringify(probe)
    document.head.append(meta)
  }, ${remote ? KNOB_SETTLE_MS : 50})
}, 50))
</script>`
}

/** The built page with a base href and a probe script; the built files stay untouched. */
export function injectProbe(html: string, options: WebsiteFrame | { remote: boolean }): string {
  const frame: WebsiteFrame = { id: 'injected', width: 1440, ...options }
  const base =
    frame.page && frame.page !== 'index.html'
      ? `/${frame.page.split('/').map(encodeURIComponent).join('/')}`
      : '/'
  const withBase = html.replace(/<head[^>]*>/i, (head) => `${head}<base href="${base}">`)
  const script = probeScript(frame)
  return /<\/body>/i.test(withBase)
    ? withBase.replace(/<\/body>/i, `${script}</body>`)
    : `${withBase}${script}`
}

/**
 * Headless Chromium will not lay a page out narrower than ~500px whatever
 * `--window-size` says, so every frame is shot through a wrapper that holds
 * the page in an iframe of the exact frame width. The wrapper copies the
 * probe out of the iframe so `--dump-dom` can read it.
 */
export function wrapperPage(
  frame: WebsiteFrame,
  height: number,
  segment?: { top: number; height: number },
): string {
  // A segment keeps the iframe at full page height, so the page never scrolls,
  // and clips the wrapper to the segment's rows by shifting the iframe up.
  const style = segment
    ? `html,body{margin:0;background:#fff;height:${segment.height}px;overflow:hidden}iframe{display:block;border:0;width:${frame.width}px;height:${height}px;margin-top:-${segment.top}px}`
    : `html,body{margin:0;background:#fff}iframe{display:block;border:0;width:${frame.width}px;height:${height}px}`
  return `<!doctype html><html><head><meta charset="utf-8"><style>${style}</style></head><body><iframe id="page" src="/__page-${frame.id}.html"></iframe><script>
let loaded = false
let copied = false
const timer = setInterval(() => {
 if (!loaded) return
 const probe = document.getElementById('page').contentDocument?.querySelector('meta[name="capture-probe"]')
 if (probe) { document.head.append(probe.cloneNode()); copied = true; clearInterval(timer) }
}, 50)
document.getElementById('page').addEventListener('load', () => { loaded = true })
// Record why no probe was copied in time; a late probe still wins in parseProbe.
setTimeout(() => {
 if (copied) return
 const failure = { loaded }
 try {
  const inner = document.getElementById('page').contentDocument
  Object.assign(failure, { readyState: inner?.readyState ?? null, href: inner?.location.href ?? null, body: Boolean(inner?.body) })
 } catch (e) { failure.error = String(e) }
 const meta = document.createElement('meta')
 meta.name = 'capture-load-failure'
 meta.content = JSON.stringify(failure)
 document.head.append(meta)
}, 4500)
</script></body></html>`
}

function metaContent(dom: string, name: string): string | undefined {
  const match = new RegExp(`<meta[^>]*name="${name}"[^>]*content="([^"]*)"`, 'i').exec(dom)
  return match
    ? (match[1] as string)
        .replace(/&quot;/g, '"')
        .replace(/&#39;/g, "'")
        .replace(/&lt;/g, '<')
        .replace(/&gt;/g, '>')
        .replace(/&amp;/g, '&')
    : undefined
}

/** Read the probe `injectProbe` writes into a `--dump-dom` document. */
export function parseProbe(dom: string, context?: string): Probe {
  const json = metaContent(dom, 'capture-probe')
  if (json === undefined) {
    const failure = metaContent(dom, 'capture-load-failure')
    throw new Error(
      `website capture${context ? ` ${context}` : ''}: the page did not produce its capture probe before the browser's time budget expired (${
        failure === undefined
          ? 'no load diagnostics: the wrapper itself did not run'
          : `load diagnostics ${failure}`
      })`,
    )
  }
  return JSON.parse(json) as Probe
}

/** Why a probe does not show the page as it should look, if it does not. */
export function probeProblems(frame: WebsiteFrame, probe: Probe): string[] {
  const problems: string[] = []
  if (probe.error) problems.push(probe.error)
  if (
    frame.figure &&
    !probe.figures.some(
      (f) =>
        f.id === frame.figure &&
        f.animated &&
        f.duration === frame.duration &&
        f.timeMs ===
          (frame.sample === 'final'
            ? f.duration
            : frame.sample === 'midpoint'
              ? (f.duration ?? NaN) / 2
              : 0) &&
        (frame.sample !== 'final' || f.complete),
    )
  )
    problems.push('missing expected motion evidence')
  if (probe.reducedMotion !== (frame.motion !== 'normal'))
    problems.push('incorrect reduced-motion preference')
  if (!probe.still) problems.push('running or pending animation')
  if (!probe.stylesheetLoaded) problems.push('site.css did not load')
  if (frame.remote) {
    if (probe.lean !== 'remote') problems.push(`seam selector data-lean is ${probe.lean}`)
    if (probe.status !== 'fully remote') problems.push(`status reads "${probe.status}"`)
    if (!probe.knobSettled) problems.push('knob still animating')
    if (probe.runtime !== 'codex') problems.push(`runtime is ${probe.runtime}, expected codex`)
    const sides = new Map<string, string | undefined>()
    for (const seam of SEAMS) for (const a of seam.adapters) sides.set(a.id, a.side)
    for (const chip of probe.chips) {
      const side = sides.get(chip.adapter)
      if (side === 'remote' && chip.pressed !== 'true') {
        problems.push(`remote chip ${chip.seam}/${chip.adapter} is not pressed`)
      }
      if (side === 'local' && chip.pressed !== 'false') {
        problems.push(`local chip ${chip.seam}/${chip.adapter} is still pressed`)
      }
    }
  }
  if (frame.kind !== 'docs') {
    const expected = expectedSectionGap(frame)
    if (probe.sectionGaps.length === 0) problems.push('no sections found to measure')
    for (const gap of probe.sectionGaps) {
      if (gap !== expected) problems.push(`section gap is ${gap}px, expected ${expected}px`)
    }
    if (probe.footerGap !== expected) {
      problems.push(`footer gap is ${probe.footerGap}px, expected ${expected}px`)
    }
    if (probe.ctaGap !== EXPECTED_CTA_GAP) {
      problems.push(`terminal-to-button gap is ${probe.ctaGap}px, expected ${EXPECTED_CTA_GAP}px`)
    }
  }
  if (frame.kind === 'docs' && probe.docs) {
    const docs = probe.docs
    if (!docs.copyPresent) problems.push('missing docs copy action')
    if (docs.copyHeight < (frame.width < 720 ? 44 : 40)) problems.push('docs copy target too short')
    if (!docs.copyPlaced) problems.push('incorrect docs copy placement')
    if (docs.menuExpanded !== (frame.docsState === 'menu'))
      problems.push('incorrect docs menu state')
    if (docs.tocExpanded !== (frame.docsState === 'toc')) problems.push('incorrect docs TOC state')
    if (docs.leftVisible !== frame.width >= 720) problems.push('incorrect left column visibility')
    if (docs.rightVisible !== frame.width >= 1200)
      problems.push('incorrect right column visibility')
    if (!docs.codeContained) problems.push('code overflow escapes its well')
    if (
      docs.expectedActive &&
      (docs.active.length !== 2 || docs.active.some((id) => id !== docs.expectedActive))
    )
      problems.push('section markers are not synchronized with scroll position')
    if (
      frame.docsState === 'scrolled' &&
      (docs.scrollY <= 0 || Math.abs(docs.leftTop - 24) > 1 || Math.abs(docs.rightTop - 24) > 1)
    )
      problems.push('sidebars did not remain sticky while scrolling')
  }
  if ((frame.kind === 'docs' || frame.width <= 390) && probe.scrollWidth > probe.innerWidth) {
    problems.push(`page scrolls sideways (${probe.scrollWidth} > ${probe.innerWidth})`)
  }
  return problems
}

export interface CaptureTile {
  id: string
  /** The frame id this tile belongs to. */
  frame: string
  /** 1-based position in the frame's sequence. */
  index: number
  count: number
  /** First page row this tile covers. */
  top: number
  height: number
  /** Repo-relative PNG path. */
  png: string
  /** 1-based segment this tile was cut from, when the frame was shot in segments. */
  segment?: number
}

/** One vertical browser shot of a page too tall for a single window. */
export interface CaptureSegment {
  id: string
  frame: string
  /** 1-based position in the frame's segment sequence. */
  index: number
  count: number
  /** First page row this segment covers. */
  top: number
  height: number
}

export interface CaptureResult {
  frame: WebsiteFrame
  probe: Probe
  height: number
  /** Present when the frame exceeded the PNG ceiling or was shot in segments; page-ordered. */
  tiles?: CaptureTile[]
  /** Present only when the page was taller than `SEGMENT_HEIGHT` and shot in segments. */
  segments?: CaptureSegment[]
  /** Present for every frame with a `reference`: how the capture compares with it. */
  comparison?: ReferenceComparison
}

/** One segment's screenshot bytes. */
export type SegmentShot = Pick<CaptureSegment, 'index' | 'top' | 'height'> & { bytes: Uint8Array }

/** Join every segment's rows into one page-ordered tile sequence with global
 * numbering: a segment over `maxFrameBytes` is cut into strips, any other is
 * one tile as shot. */
export function segmentTiles(
  frameId: string,
  segments: readonly SegmentShot[],
  maxFrameBytes: number,
): (CaptureTile & { bytes: Uint8Array })[] {
  const pieces: { segment: number; top: number; height: number; bytes: Uint8Array }[] = []
  for (const segment of segments) {
    let tiled: ReturnType<typeof tilePng>
    try {
      tiled = tilePng(segment.bytes, maxFrameBytes)
    } catch (error) {
      throw new Error(
        `website capture ${frameId} tiling: ${error instanceof Error ? error.message : error}`,
      )
    }
    if (tiled)
      for (const tile of tiled)
        pieces.push({
          segment: segment.index,
          top: segment.top + tile.top,
          height: tile.height,
          bytes: tile.bytes,
        })
    else
      pieces.push({
        segment: segment.index,
        top: segment.top,
        height: segment.height,
        bytes: segment.bytes,
      })
  }
  return pieces.map((piece, k) => {
    const id = tileId(frameId, k + 1, pieces.length)
    return {
      id,
      frame: frameId,
      index: k + 1,
      count: pieces.length,
      top: piece.top,
      height: piece.height,
      png: `.ab/website-frames/${id}.png`,
      segment: piece.segment,
      bytes: piece.bytes,
    }
  })
}

/** Safe, in-order id for tile `index` of `count` within a frame. */
export function tileId(frameId: string, index: number, count: number): string {
  return `${frameId}-tile-${ordinal(index, count)}`
}

/** Safe, in-order id for segment `index` of `count` within a frame. */
export function segmentId(frameId: string, index: number, count: number): string {
  return `${frameId}-segment-${ordinal(index, count)}`
}

/** Balanced contiguous row ranges covering `0..height`, each at most `segmentHeight`. */
export function segmentRanges(
  height: number,
  segmentHeight: number = SEGMENT_HEIGHT,
): { top: number; height: number }[] {
  if (!Number.isInteger(height) || height <= 0) {
    throw new Error(`segment height must be a positive integer, got ${height}`)
  }
  const count = Math.ceil(height / segmentHeight)
  const base = Math.floor(height / count)
  const extra = height % count
  const ranges: { top: number; height: number }[] = []
  let top = 0
  for (let i = 0; i < count; i++) {
    const rows = base + (i < extra ? 1 : 0)
    ranges.push({ top, height: rows })
    top += rows
  }
  return ranges
}

function differenceSummary(c: ReferenceComparison): string {
  return c.differingPixels === undefined
    ? `capture ${c.captureSize.width}x${c.captureSize.height}, reference ${c.referenceSize.width}x${c.referenceSize.height}`
    : `${c.differingPixels} ${c.differingPixels === 1 ? 'pixel differs' : 'pixels differ'}, max channel delta ${c.maxChannelDelta}/255, rows ${(
        c.changedRows ?? []
      )
        .map((band) => (band.top === band.bottom ? `${band.top}` : `${band.top}–${band.bottom}`))
        .join(', ')}`
}

function comparisonLines(c: ReferenceComparison): string[] {
  return [
    `  - reference comparison: ${c.result} — capture sha256 ${c.captureSha256 ?? 'n/a (segmented)'}, reference sha256 ${c.referenceSha256}${
      c.result === 'identical' || c.result === 'pixel-identical' ? '' : `; ${differenceSummary(c)}`
    }`,
    ...[...(c.viewTiles ?? []), ...(c.referenceViewTiles ?? [])].map(
      (tile) =>
        `  - view ${tile.source} ${tile.index}/${tile.count} \`${tile.id}\` — \`${tile.png}\`, rows ${tile.top}–${tile.top + tile.height - 1}${tile.changed ? ', changed' : ''}`,
    ),
  ]
}

function comparisonVerdict(id: string, c: ReferenceComparison): string {
  const hashes = `sha256 ${c.captureSha256 ?? 'n/a (segmented)'} = ${c.referenceSha256}`
  switch (c.result) {
    case 'identical':
      return `EXACT MATCH: \`${id}\` is byte-identical to \`${c.reference}\` (${hashes}); no visual judgment required.`
    case 'pixel-identical':
      return `EXACT MATCH (pixels): \`${id}\` decodes to the same pixels as \`${c.reference}\` (capture sha256 ${c.captureSha256 ?? 'n/a (segmented)'}, reference sha256 ${c.referenceSha256}); no visual judgment required.`
    case 'imperceptible':
      return `PIXEL MATCH (imperceptible: ${c.differingPixels} px, max delta ${c.maxChannelDelta}/255): \`${id}\` matches \`${c.reference}\` within rasterization tolerance (capture sha256 ${c.captureSha256 ?? 'n/a (segmented)'}, reference sha256 ${c.referenceSha256}); not a deviation.`
    case 'differs':
      return `DIFFERS: \`${id}\` differs from \`${c.reference}\` (${differenceSummary(c)}) — compare view tiles ${(c.viewTiles ?? []).map((t) => `\`${t.id}\``).join(', ')} against reference view tiles ${(c.referenceViewTiles ?? []).map((t) => `\`${t.id}\``).join(', ')}.`
  }
}

export function renderReport(
  results: readonly CaptureResult[],
  maxFrameBytes: number = ARTIFACT_MAX_BYTES,
): string {
  const lines = ['# Website capture report', '', '## Frames', '']
  for (const { frame, probe, height, tiles, segments, comparison } of results) {
    lines.push(
      `- \`${frame.id}\` — ${
        tiles
          ? `${segments ? `${segments.length} segments, ` : ''}tiled into ${tiles.length} PNGs (each ≤ ${maxFrameBytes} bytes)`
          : `\`.ab/website-frames/${frame.id}.png\``
      }, ${frame.width}x${height}`,
      ...(segments ?? []).map(
        (segment) =>
          `  - segment ${segment.index}/${segment.count} \`${segment.id}\` — rows ${segment.top}–${segment.top + segment.height - 1}`,
      ),
      ...(tiles ?? []).map(
        (tile) =>
          `  - tile ${tile.index}/${tile.count} \`${tile.id}\` — \`${tile.png}\`, rows ${tile.top}–${tile.top + tile.height - 1}${
            tile.segment && segments ? `, segment ${tile.segment}/${segments.length}` : ''
          }`,
      ),
      `  - URL: /${frame.page ?? 'index.html'}; duration: ${frame.duration ?? 'none'}ms; page: ${frame.page ?? 'index.html'}; kind: ${frame.kind ?? 'landing'}; motion: ${frame.motion ?? 'reduce'}; figure: ${frame.figure ?? 'none'}; sample: ${frame.sample ?? 'still'}`,
      `  - reduced-motion: ${probe.reducedMotion}; still: ${probe.still}; figures (${probe.figures.length}): ${JSON.stringify(probe.figures)}`,
      `  - reference: ${frame.reference ? `\`${frame.reference}\`` : 'none (design-system and spec review)'}`,
      ...(comparison ? comparisonLines(comparison) : []),
      ...(probe.docs ? [`  - docs: ${JSON.stringify(probe.docs)}`] : []),
      `  - measured: scrollWidth ${probe.scrollWidth}, innerWidth ${probe.innerWidth}, scrollHeight ${probe.scrollHeight}`,
      ...(frame.kind === 'docs'
        ? []
        : [
            `  - spacing: section gaps [${probe.sectionGaps.join(', ')}]px, footer gap ${probe.footerGap}px (expected ${expectedSectionGap(frame)}px), terminal-to-button gap ${probe.ctaGap}px`,
          ]),
    )
  }
  const compared = results.filter((r) => r.comparison)
  if (compared.length) {
    lines.push('', '## Landing reference comparisons', '')
    for (const { frame, comparison } of compared)
      lines.push(comparisonVerdict(frame.id, comparison!))
  }
  lines.push('', '## Horizontal overflow at 390px', '')
  for (const { frame, probe } of results.filter((r) => r.frame.width <= 390)) {
    const over = probe.scrollWidth > probe.innerWidth
    lines.push(
      over
        ? `FAIL: \`${frame.id}\` scrolls sideways (scrollWidth ${probe.scrollWidth} > innerWidth ${probe.innerWidth}).`
        : `PASS: \`${frame.id}\` has no sideways scroll (scrollWidth ${probe.scrollWidth} <= innerWidth ${probe.innerWidth}).`,
    )
  }
  lines.push(
    '',
    '## Notes',
    '',
    'The page links web fonts; offline, a fallback face renders. Typeface-only differences from the reference are not findings.',
    '',
    '## Website visual verdict',
    '',
    '(the verifier records pass or fail here)',
    '',
  )
  return lines.join('\n')
}

export function assertOutputUnderScratch(repoRoot: string, outputDir: string): void {
  const scratch = resolve(repoRoot, '.ab')
  const rel = relative(scratch, resolve(outputDir))
  if (rel === '' || rel.startsWith('..') || rel.startsWith(sep)) {
    throw new Error(`website capture output must live under ${scratch}, got ${resolve(outputDir)}`)
  }
}

const CONTENT_TYPES: Record<string, string> = {
  html: 'text/html; charset=utf-8',
  css: 'text/css; charset=utf-8',
  js: 'text/javascript; charset=utf-8',
  png: 'image/png',
}

/** Serve the built site on an ephemeral loopback port, plus `/__frame-<id>.html` variants. */
export function serveSite(
  input: CaptureFiles | SiteFiles,
  frames: WebsiteFrame[] = discoverFrames({ ...input }),
): { url: string; stop: () => void } {
  const files: CaptureFiles = { ...input }
  const server = Bun.serve({
    hostname: '127.0.0.1',
    port: 0,
    fetch(request) {
      const pathname = decodeURI(new URL(request.url).pathname)
      const variant = /^\/__(page|frame)-([a-z0-9-]+)\.html$/.exec(pathname)
      if (variant) {
        const frame = frames.find((f) => f.id === variant[2])
        if (!frame) return new Response('unknown frame', { status: 404 })
        const params = new URL(request.url).searchParams
        const height = Number(params.get('h')) || 900
        const seg = Number(params.get('seg'))
        const body =
          variant[1] === 'page'
            ? injectProbe(String(files[frame.page ?? 'index.html']), frame)
            : wrapperPage(
                frame,
                height,
                seg > 0 ? { top: Number(params.get('top')) || 0, height: seg } : undefined,
              )
        return new Response(body, { headers: { 'content-type': CONTENT_TYPES.html as string } })
      }
      const name = pathname.endsWith('/') ? `${pathname.slice(1)}index.html` : pathname.slice(1)
      if (Object.hasOwn(files, name)) {
        const ext = name.split('.').pop() as string
        return new Response(files[name], {
          headers: { 'content-type': CONTENT_TYPES[ext] as string },
        })
      }
      return new Response('not found', { status: 404 })
    },
  })
  return { url: `http://127.0.0.1:${server.port}`, stop: () => void server.stop(true) }
}

/** Scroll evidence uses a real compositor clock: CLI virtual time suspends animation frames. */
interface BrowserReply {
  result?: { value?: string }
  data?: string
  exceptionDetails?: unknown
}

async function withBrowserTemp<T>(run: (env: NodeJS.ProcessEnv) => Promise<T>): Promise<T> {
  // Chromium's singleton socket has a short Unix-domain path limit. Own a
  // short temp directory independently of the potentially long profile name.
  const root = await mkdtemp(join(tmpdir(), 'ab-chromium-'))
  try {
    return await run({ ...process.env, TMPDIR: root, TMP: root, TEMP: root })
  } finally {
    await rm(root, { recursive: true, force: true })
  }
}

export async function runRealtimeChromium(
  chromium: string,
  profileDir: string,
  width: number,
  height: number,
  mode: { dumpDom: true; pressEnterWhen?: string; timeoutMs?: number } | { screenshot: string },
  url: string,
  motion: 'reduce' | 'normal' = 'reduce',
): Promise<string> {
  return withBrowserTemp(async (env) => {
    const proc = Bun.spawn(
      [
        chromium,
        '--headless=new',
        '--no-sandbox',
        '--disable-gpu',
        '--hide-scrollbars',
        ...(motion === 'reduce' ? ['--force-prefers-reduced-motion'] : []),
        '--disable-background-timer-throttling',
        '--disable-renderer-backgrounding',
        '--remote-debugging-port=0',
        `--user-data-dir=${profileDir}`,
        'about:blank',
      ],
      {
        stdout: 'ignore',
        stderr: 'ignore',
        env,
      },
    )
    let socket: WebSocket | undefined
    try {
      let port: string | undefined
      for (let attempt = 0; attempt < 100; attempt++) {
        try {
          port = (await readFile(join(profileDir, 'DevToolsActivePort'), 'utf8')).split('\n')[0]
          break
        } catch {
          await Bun.sleep(50)
        }
      }
      if (!port) throw Error('Chromium debugging port did not become ready')
      const target = (await (
        await fetch(`http://127.0.0.1:${port}/json/new?about:blank`, { method: 'PUT' })
      ).json()) as { webSocketDebuggerUrl: string }
      const ws = new WebSocket(target.webSocketDebuggerUrl)
      socket = ws
      await new Promise<void>((resolve, reject) => {
        const timeout = setTimeout(
          () => reject(new CaptureError('Chromium debugger connection timed out')),
          5000,
        )
        ws.onopen = () => {
          clearTimeout(timeout)
          resolve()
        }
        ws.onerror = () => {
          clearTimeout(timeout)
          reject(new CaptureError('Chromium debugger failed'))
        }
      })
      let sequence = 0
      const pending = new Map<
        number,
        { resolve: (value: BrowserReply) => void; reject: (error: Error) => void }
      >()
      ws.onmessage = (event) => {
        const reply = JSON.parse(String(event.data))
        const request = pending.get(reply.id)
        if (!request) return
        pending.delete(reply.id)
        if (reply.error) request.reject(Error(JSON.stringify(reply.error)))
        else if (reply.result?.exceptionDetails)
          request.reject(Error(JSON.stringify(reply.result.exceptionDetails)))
        else request.resolve(reply.result)
      }
      const send = (method: string, params: Record<string, unknown> = {}): Promise<BrowserReply> =>
        new Promise((resolve, reject) => {
          const id = ++sequence
          const timeout = setTimeout(() => {
            pending.delete(id)
            reject(Error(`Chromium ${method} timed out`))
          }, 10000)
          pending.set(id, {
            resolve: (value) => {
              clearTimeout(timeout)
              resolve(value)
            },
            reject: (error) => {
              clearTimeout(timeout)
              reject(error)
            },
          })
          ws.send(JSON.stringify({ id, method, params }))
        })
      await send('Emulation.setDeviceMetricsOverride', {
        width,
        height,
        deviceScaleFactor: 1,
        mobile: false,
      })
      await send('Page.navigate', { url })
      let dom = ''
      let keySent = false
      const deadline = Date.now() + (('dumpDom' in mode ? mode.timeoutMs : undefined) ?? 10000)
      while (Date.now() < deadline) {
        if ('dumpDom' in mode && mode.pressEnterWhen && !keySent) {
          const ready = await send('Runtime.evaluate', {
            expression: `Boolean(document.querySelector(${JSON.stringify(mode.pressEnterWhen)}))`,
            returnByValue: true,
          })
          if (ready.result?.value) {
            await send('Input.dispatchKeyEvent', {
              type: 'keyDown',
              text: '\r',
              unmodifiedText: '\r',
              key: 'Enter',
              code: 'Enter',
              windowsVirtualKeyCode: 13,
            })
            await send('Input.dispatchKeyEvent', {
              type: 'keyUp',
              key: 'Enter',
              code: 'Enter',
              windowsVirtualKeyCode: 13,
            })
            keySent = true
          }
        }
        const result = await send('Runtime.evaluate', {
          expression:
            'document.querySelector(\'meta[name="capture-probe"]\') ? document.documentElement.outerHTML : ""',
          returnByValue: true,
        })
        dom = result.result?.value || ''
        if (dom) break
        await Bun.sleep(50)
      }
      if (!dom) {
        const state = await send('Runtime.evaluate', {
          expression: `JSON.stringify({url: location.href, ready: document.readyState, progress: document.body?.dataset.progress, inner: (() => { const doc = document.querySelector('iframe')?.contentDocument; return doc ? {ready:doc.readyState, fonts:doc.fonts.status, error:doc.defaultView.__captureReadinessError} : null })()})`,
          returnByValue: true,
        })
        throw new CaptureError(`real-time capture produced no probe: ${state.result?.value}`)
      }
      if ('screenshot' in mode) {
        const shot = await send('Page.captureScreenshot', {
          format: 'png',
          captureBeyondViewport: false,
        })
        if (!shot.data) throw new CaptureError('Chromium returned no screenshot data')
        await writeFile(mode.screenshot, Buffer.from(shot.data, 'base64'))
      }
      return dom
    } finally {
      // Let Chromium reap its renderers and remove singleton sockets before
      // the owner removes the profile; killing only the leader can recreate it.
      if (socket?.readyState === WebSocket.OPEN) {
        socket.send(JSON.stringify({ id: 0, method: 'Browser.close' }))
      }
      const timeout = setTimeout(() => proc.kill(), 5000)
      try {
        await proc.exited
      } finally {
        clearTimeout(timeout)
        socket?.close()
      }
    }
  })
}

async function runChromium(
  chromium: string,
  profileDir: string,
  width: number,
  height: number,
  mode: { dumpDom: true } | { screenshot: string },
  url: string,
  motion: 'reduce' | 'normal' = 'reduce',
  realTime = false,
): Promise<string> {
  await mkdir(profileDir, { recursive: true })
  if (realTime) return runRealtimeChromium(chromium, profileDir, width, height, mode, url, motion)
  return withBrowserTemp(async (env) => {
    const proc = Bun.spawn(
      [
        chromium,
        '--headless=new',
        ...(motion === 'reduce' ? ['--force-prefers-reduced-motion'] : []),
        '--hide-scrollbars',
        '--disable-gpu',
        '--no-sandbox',
        '--no-first-run',
        '--disable-extensions',
        '--run-all-compositor-stages-before-draw',
        '--disable-features=PaintHolding',
        `--user-data-dir=${profileDir}`,
        '--force-device-scale-factor=1',
        `--window-size=${width},${height}`,
        '--virtual-time-budget=5000',
        ...('dumpDom' in mode ? [] : [`--screenshot=${mode.screenshot}`]),
        '--dump-dom',
        url,
      ],
      {
        stdout: 'pipe',
        stderr: 'pipe',
        timeout: 90_000,
        env,
      },
    )
    const [stdout, stderr, code] = await Promise.all([
      new Response(proc.stdout).text(),
      new Response(proc.stderr).text(),
      proc.exited,
    ])
    if (code !== 0) {
      throw new Error(`Chromium exited ${code} for ${url}\n${stderr.trim() || '(no stderr)'}`)
    }
    return stdout
  })
}

async function attempt<T>(label: string, run: (n: number) => Promise<T>): Promise<T> {
  let failure: Error | undefined
  const history: string[] = []
  for (let n = 0; n < ATTEMPTS; n++) {
    try {
      return await run(n)
    } catch (error) {
      failure = error instanceof Error ? error : new Error(String(error))
      history.push(failure.message)
    }
  }
  const ErrorType = failure instanceof CaptureError ? CaptureError : Error
  throw new ErrorType(`website capture ${label}: attempts ${history.join('\nAttempt: ')}`)
}

/**
 * Compare a reference-paired frame with its approved reference. Frames that are
 * not an exact pixel match also get legible view tiles of both images, written
 * beside the evidence but never part of it.
 */
async function compareFrame(
  frame: WebsiteFrame,
  capture: { bytes?: Uint8Array; image?: DecodedPng },
  outputDir: string,
): Promise<ReferenceComparison> {
  const reference = frame.reference as string
  let referenceBytes: Uint8Array
  try {
    referenceBytes = new Uint8Array(await readFile(join(REPO_ROOT, reference)))
  } catch (error) {
    throw new Error(`website capture ${frame.id}: cannot read reference ${reference}: ${error}`)
  }
  let compared: ReturnType<typeof compareToReference>
  try {
    compared = compareToReference(capture, referenceBytes, reference)
  } catch (error) {
    throw new Error(
      `website capture ${frame.id}: cannot compare with reference ${reference}: ${error}`,
    )
  }
  const { comparison, images } = compared
  if (!images) return comparison
  const changed = (top: number, height: number) =>
    !comparison.changedRows ||
    comparison.changedRows.some((band) => band.top < top + height && band.bottom >= top)
  for (const source of ['capture', 'reference'] as const) {
    const image = images[source]
    const pieces = cutViewTiles(image, viewTileRanges(image.height, viewTileRows(image.width)))
    const tiles: ViewTile[] = []
    for (const [i, piece] of pieces.entries()) {
      const id = viewTileId(frame.id, source, i + 1, pieces.length)
      await writeFile(join(outputDir, `${id}.png`), piece.bytes)
      tiles.push({
        id,
        frame: frame.id,
        source,
        index: i + 1,
        count: pieces.length,
        top: piece.top,
        height: piece.height,
        png: `.ab/website-frames/${id}.png`,
        changed: changed(piece.top, piece.height),
      })
    }
    if (source === 'capture') comparison.viewTiles = tiles
    else comparison.referenceViewTiles = tiles
  }
  return comparison
}

export interface CaptureOptions {
  chromium?: string
  /** Defaults to `<repo>/.ab/website-frames`; must stay under `.ab/`. */
  outputDir?: string
  /** Bounded real-site smoke or fixture override; CLI discovers the complete build output. */
  frames?: WebsiteFrame[]
  /** Include extra animated-figure samples; defaults to true for full capture. */
  includeMotionSamples?: boolean
  files?: CaptureFiles
  /** Per-PNG ceiling; defaults to the store's artifact ceiling; tests pass a small value. */
  maxFrameBytes?: number
  /** Internal fault-injection seam: alter bytes before the same production validation. */
  screenshotBytes?: (bytes: Uint8Array, attempt: number) => Uint8Array
}

export async function captureWebsite(options: CaptureOptions = {}): Promise<string> {
  const outputDir = options.outputDir ?? DEFAULT_OUTPUT_DIR
  assertOutputUnderScratch(REPO_ROOT, outputDir)
  await rm(outputDir, { recursive: true, force: true })
  await mkdir(outputDir, { recursive: true })
  await writeFile(
    join(outputDir, 'verify-report.md'),
    '# Website capture report\n\nFAIL: capture incomplete; no complete inventory yet.\n',
  )
  const chromium = options.chromium ?? chromiumBinary()
  if (!chromium) {
    const message =
      'website capture: no Chromium binary found. Install chromium or set CHROMIUM_BIN.'
    await writeFile(
      join(outputDir, 'verify-report.md'),
      `# Website capture report\n\nFAIL: ${message}\n`,
    )
    throw new Error(message)
  }
  const files: CaptureFiles = options.files ?? { ...(await buildFiles()) }
  const frames = [...(options.frames ?? discoverFrames(files))]
  const site = serveSite(files, frames)
  let profileRoot: string | undefined
  const maxFrameBytes = options.maxFrameBytes ?? ARTIFACT_MAX_BYTES
  const results: CaptureResult[] = []
  try {
    profileRoot = await mkdtemp(join(outputDir, 'profiles-'))
    for (const frame of frames) {
      const frameUrl = (height: number, segment?: { top: number; height: number }) =>
        `${site.url}/__frame-${frame.id}.html?h=${height}${segment ? `&top=${segment.top}&seg=${segment.height}` : ''}`
      const probe = await attempt(`${frame.id} probe`, async (n) =>
        parseProbe(
          await runChromium(
            chromium,
            join(profileRoot!, `${frame.id}-probe-${n}`),
            frame.width,
            900,
            { dumpDom: true },
            frameUrl(900),
            frame.motion,
            frame.kind !== 'docs' || frame.docsState === 'scrolled',
          ),
          `${frame.id} probe at ${frame.width}x900`,
        ),
      )
      if (options.includeMotionSamples ?? true) {
        frames.push(...motionFrames(frame, probe.figures))
      }
      const problems = probeProblems(frame, probe)
      if (problems.length > 0) {
        throw new Error(`website capture ${frame.id}: ${problems.join('; ')}`)
      }
      if (!frame.viewportHeight && probe.scrollHeight > MAX_PAGE_HEIGHT) {
        throw new Error(
          `website capture ${frame.id}: page height ${probe.scrollHeight}px exceeds the capture's sanity limit ${MAX_PAGE_HEIGHT}px`,
        )
      }
      const height = frame.viewportHeight ?? probe.scrollHeight
      const ranges = frame.viewportHeight ? [{ top: 0, height }] : segmentRanges(height)
      const segmented = ranges.length > 1
      const segments: CaptureSegment[] = ranges.map((range, i) => ({
        id: segmentId(frame.id, i + 1, ranges.length),
        frame: frame.id,
        index: i + 1,
        count: ranges.length,
        ...range,
      }))
      for (const segment of segments) {
        const where = segmented ? ` segment ${segment.index}/${segment.count}` : ''
        const png = join(outputDir, `${segmented ? segment.id : frame.id}.png`)
        const attemptHistory: unknown[] = []
        try {
          await attempt(`${frame.id}${where} screenshot`, async (n) => {
            await rm(png, { force: true })
            try {
              const shotDom = await runChromium(
                chromium,
                join(profileRoot!, `${segmented ? segment.id : frame.id}-shot-${n}`),
                frame.width,
                segment.height,
                { screenshot: png },
                frameUrl(height, segmented ? segment : undefined),
                frame.motion,
                frame.kind !== 'docs' || frame.docsState === 'scrolled',
              )
              const shotProbe = parseProbe(
                shotDom,
                `${frame.id}${where} screenshot at ${frame.width}x${segment.height}`,
              )
              const shotProblems = probeProblems(frame, shotProbe)
              if (JSON.stringify(shotProbe.figures) !== JSON.stringify(probe.figures))
                shotProblems.push('screenshot figure inventory/state differs from measurement')
              if (segmented && shotProbe.scrollHeight !== probe.scrollHeight)
                shotProblems.push(
                  `page height changed between measurement and${where} (${probe.scrollHeight}px, then ${shotProbe.scrollHeight}px)`,
                )
              if (shotProblems.length) throw Error(shotProblems.join('; '))
              if (!existsSync(png) || (await stat(png)).size === 0) {
                throw new CaptureError(`no screenshot written at ${png}`)
              }
              if (frame.kind !== 'docs') {
                const bytes = new Uint8Array(await readFile(png))
                if (options.screenshotBytes) await writeFile(png, options.screenshotBytes(bytes, n))
                let image: ReturnType<typeof decodePng>
                try {
                  image = decodePng(new Uint8Array(await readFile(png)))
                } catch (error) {
                  throw new CaptureError(`invalid screenshot PNG: ${String(error)}`)
                }
                if (image.width !== frame.width || image.height !== segment.height)
                  throw new CaptureError('incorrect screenshot dimensions')
                const metrics = inspectPaint(image, shotProbe.paintRegions ?? [], segment.top)
                await writeFile(
                  join(outputDir, `${segment.id}-paint-${n}.json`),
                  JSON.stringify(metrics, null, 2),
                )
                if (metrics.some((region) => region.failed)) {
                  await rm(png, { force: true })
                  throw new CaptureError(
                    `incomplete paint: ${JSON.stringify(metrics.filter((region) => region.failed))}`,
                  )
                }
              }
              if (segmented) {
                const bytes = await readFile(png)
                const shot = bytes.byteLength >= 24 ? bytes.readUInt32BE(20) : 0
                if (shot !== segment.height)
                  throw new Error(`${where.trim()} is ${shot}px, expected ${segment.height}px`)
              }
              attemptHistory.push({ attempt: n + 1, status: 'complete' })
            } catch (error) {
              await rm(png, { force: true })
              attemptHistory.push({
                attempt: n + 1,
                status: 'rejected',
                classification:
                  error instanceof CaptureError ? 'capture-error' : 'page-or-tool-error',
                error: String(error),
              })
              throw error
            }
          })
        } finally {
          await writeFile(
            join(outputDir, `${segment.id}-attempts.json`),
            JSON.stringify(attemptHistory, null, 2),
          )
        }
      }
      const result: CaptureResult = { frame, probe, height }
      const tiling = (bytes: Uint8Array) => {
        try {
          return tilePng(bytes, maxFrameBytes)
        } catch (error) {
          throw new Error(
            `website capture ${frame.id} tiling: ${error instanceof Error ? error.message : error}`,
          )
        }
      }
      if (!segmented) {
        const png = join(outputDir, `${frame.id}.png`)
        const bytes = new Uint8Array(await readFile(png))
        if (frame.reference) result.comparison = await compareFrame(frame, { bytes }, outputDir)
        const tiled = tiling(bytes)
        if (tiled) {
          result.tiles = []
          for (const tile of tiled) {
            const id = tileId(frame.id, tile.index, tile.count)
            await writeFile(join(outputDir, `${id}.png`), tile.bytes)
            result.tiles.push({
              id,
              frame: frame.id,
              index: tile.index,
              count: tile.count,
              top: tile.top,
              height: tile.height,
              png: `.ab/website-frames/${id}.png`,
            })
          }
          await rm(png)
        }
      } else {
        const shots: SegmentShot[] = []
        for (const segment of segments) {
          const png = join(outputDir, `${segment.id}.png`)
          shots.push({ ...segment, bytes: new Uint8Array(await readFile(png)) })
          await rm(png)
        }
        if (frame.reference) {
          const decoded = shots.map((shot) => decodePng(shot.bytes))
          const image: DecodedPng = { ...decoded[0]!, rows: decoded.flatMap((d) => d.rows) }
          image.height = image.rows.length
          result.comparison = await compareFrame(frame, { image }, outputDir)
        }
        result.tiles = []
        for (const { bytes, ...tile } of segmentTiles(frame.id, shots, maxFrameBytes)) {
          await writeFile(join(outputDir, `${tile.id}.png`), bytes)
          result.tiles.push(tile)
        }
        result.segments = segments
      }
      results.push(result)
    }
    if (results.length !== frames.length) throw Error('incomplete frame inventory')
    const pngs = results.flatMap((r) => (r.tiles ? r.tiles.map((t) => t.id) : [r.frame.id]))
    const ids = [
      ...results.map((r) => r.frame.id),
      ...results.flatMap((r) => r.tiles ?? []).map((t) => t.id),
      ...results.flatMap((r) => r.segments ?? []).map((s) => s.id),
      ...results
        .flatMap((r) => [
          ...(r.comparison?.viewTiles ?? []),
          ...(r.comparison?.referenceViewTiles ?? []),
        ])
        .map((t) => t.id),
    ]
    const duplicate = ids.find((id, i) => ids.indexOf(id) !== i)
    if (duplicate) throw Error(`duplicate capture id ${duplicate}`)
    for (const id of pngs) {
      const size = (await stat(join(outputDir, `${id}.png`))).size
      if (size === 0 || size > maxFrameBytes) {
        throw Error(`capture PNG ${id} is ${size} bytes; expected 1..${maxFrameBytes}`)
      }
    }
    await writeFile(join(outputDir, 'inventory.json'), JSON.stringify(results, null, 2))
    await writeFile(join(outputDir, 'verify-report.md'), renderReport(results, maxFrameBytes))
    return outputDir
  } catch (error) {
    await writeFile(
      join(outputDir, 'verify-report.md'),
      `${renderReport(results, maxFrameBytes)}\nclassification: ${error instanceof CaptureError ? 'capture-error' : 'page-or-tool-error'}\nFAIL: ${String(error)}\nExpected inventory: ${JSON.stringify(frames)}`,
    )
    throw error
  } finally {
    site.stop()
    if (profileRoot) await rm(profileRoot, { recursive: true, force: true })
  }
}

if (import.meta.main) {
  try {
    console.log(`website frames written to ${await captureWebsite()}`)
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error))
    process.exit(1)
  }
}

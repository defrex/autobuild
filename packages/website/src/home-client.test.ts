import { afterEach, expect, test } from 'bun:test'
import { COPIED_MS, bindCopyButtons, bindTuiVideos } from './home-client'

type Listener = () => Promise<void>

function fakeButton(text: string) {
  const button = { dataset: { copy: text }, textContent: 'Copy', listener: undefined as Listener | undefined,
    addEventListener: (_: string, fn: Listener) => { button.listener = fn } }
  return button
}

const realClipboard = Object.getOwnPropertyDescriptor(globalThis, 'navigator')
afterEach(() => {
  if (realClipboard) Object.defineProperty(globalThis, 'navigator', realClipboard)
})

test('a copy button writes its data-copy text, says Copied, then resets', async () => {
  const written: string[] = []
  Object.defineProperty(globalThis, 'navigator', {
    configurable: true,
    value: { clipboard: { writeText: async (text: string) => void written.push(text) } },
  })
  const button = fakeButton("Let's use Autobuild")
  bindCopyButtons({ querySelectorAll: () => [button] } as unknown as ParentNode)
  await button.listener!()
  expect(written).toEqual(["Let's use Autobuild"])
  expect(button.textContent).toBe('Copied')
  await Bun.sleep(COPIED_MS + 50)
  expect(button.textContent).toBe('Copy')
})

test('a refused clipboard says so instead of claiming a copy', async () => {
  Object.defineProperty(globalThis, 'navigator', {
    configurable: true,
    value: { clipboard: { writeText: async () => { throw new Error('denied') } } },
  })
  const button = fakeButton('x')
  bindCopyButtons({ querySelectorAll: () => [button] } as unknown as ParentNode)
  await button.listener!()
  expect(button.textContent).toBe('Copy failed')
})

function fakeTuiPage(matching: Set<string>) {
  const listeners: (() => void)[] = []
  let observerCb: ((entries: { target: unknown; isIntersecting: boolean }[]) => void) | undefined
  const attrs = new Map<string, string>()
  const video = {
    muted: false, loop: false, playsInline: false, preload: '', poster: '', width: 0, height: 0,
    isConnected: false, playing: false,
    set src(v: string) { attrs.set('src', v) },
    setAttribute: (k: string, v: string) => attrs.set(k, v),
    getAttribute: (k: string) => attrs.get(k) ?? null,
    play: async () => { video.playing = true },
    pause: () => { video.playing = false },
    remove: () => { video.isConnected = false },
  }
  const img = { getAttribute: () => 'the dashboard' }
  const picture = { hidden: false, querySelector: () => img }
  const screen = {
    dataset: { tui: 'dashboard' },
    ownerDocument: { createElement: () => video },
    querySelector: () => picture,
    append: () => { video.isConnected = true },
  }
  const win = {
    matchMedia: (q: string) => ({ get matches() { return matching.has(q) }, addEventListener: (_: string, fn: () => void) => listeners.push(fn) }),
    IntersectionObserver: class {
      constructor(cb: typeof observerCb) { observerCb = cb }
      observe() {}
    },
  }
  bindTuiVideos({ querySelectorAll: () => [screen] } as unknown as ParentNode, win as unknown as Window)
  return {
    video, picture, attrs,
    change: () => { for (const fn of listeners) fn() },
    show: (v: boolean) => observerCb!([{ target: screen, isIntersecting: v }]),
  }
}

test('a TUI still becomes the video for the viewport, playing only while visible', () => {
  const matching = new Set<string>()
  const page = fakeTuiPage(matching)
  expect(page.attrs.get('src')).toBe('/assets/dashboard-desktop.mp4')
  expect(page.video.poster).toBe('/assets/dashboard-desktop.png')
  expect([page.video.width, page.video.height]).toEqual([2336, 1296])
  expect(page.attrs.get('aria-label')).toBe('the dashboard')
  expect(page.picture.hidden).toBe(true)
  expect(page.video.playing).toBe(false)
  page.show(true)
  expect(page.video.playing).toBe(true)

  matching.add('(max-width: 760px)')
  matching.add('(max-width: 1100px)')
  page.change()
  expect(page.attrs.get('src')).toBe('/assets/dashboard-phone.mp4')
  expect([page.video.width, page.video.height]).toEqual([784, 1488])

  page.show(false)
  expect(page.video.playing).toBe(false)
})

test('reduced motion keeps the still', () => {
  const page = fakeTuiPage(new Set(['(prefers-reduced-motion: reduce)']))
  expect(page.video.isConnected).toBe(false)
  expect(page.picture.hidden).toBe(false)
  expect(page.attrs.get('src')).toBeUndefined()
})

import { pickVariant, screenAsset } from './screens'

/** How long a copy button reads "Copied" before it resets. */
export const COPIED_MS = 1600

/** Wire each `[data-copy]` button to put its text on the clipboard. */
export function bindCopyButtons(root: ParentNode = document): void {
  for (const button of root.querySelectorAll<HTMLButtonElement>('button[data-copy]')) {
    let reset: ReturnType<typeof setTimeout> | undefined
    button.addEventListener('click', async () => {
      const text = button.dataset.copy ?? ''
      try {
        await navigator.clipboard.writeText(text)
        button.textContent = 'Copied'
      } catch {
        button.textContent = 'Copy failed'
      }
      clearTimeout(reset)
      reset = setTimeout(() => {
        button.textContent = 'Copy'
      }, COPIED_MS)
    })
  }
}

const REDUCED_MOTION = '(prefers-reduced-motion: reduce)'

/**
 * Swap each `.screen[data-tui]` still for its recording at the size the viewport picks,
 * re-picking when a breakpoint is crossed. Videos play only while on screen. Visitors who
 * prefer reduced motion keep the stills (and get them back if they switch mid-visit).
 */
export function bindTuiVideos(root: ParentNode = document, win: Window = window): void {
  const screens = [...root.querySelectorAll<HTMLElement>('.screen[data-tui]')]
  if (screens.length === 0 || typeof win.matchMedia !== 'function') return
  const reduced = win.matchMedia(REDUCED_MOTION)
  const players = screens.map((screen) => {
    const scene = screen.dataset.tui ?? ''
    const picture = screen.querySelector('picture')
    const alt = picture?.querySelector('img')?.getAttribute('alt') ?? ''
    const video = (screen.ownerDocument ?? document).createElement('video')
    video.muted = true
    video.loop = true
    video.playsInline = true
    video.preload = 'auto'
    video.setAttribute('muted', '')
    video.setAttribute('playsinline', '')
    video.setAttribute('aria-label', alt)
    let visible = false
    const sync = (): void => {
      if (reduced.matches) {
        video.pause()
        video.remove()
        if (picture) picture.hidden = false
        return
      }
      const v = pickVariant((media) => win.matchMedia(media).matches)
      const src = screenAsset(scene, v.size, 'mp4')
      if (video.getAttribute('src') !== src) {
        video.poster = screenAsset(scene, v.size, 'png')
        video.width = v.width
        video.height = v.height
        video.src = src
      }
      if (!video.isConnected) screen.append(video)
      if (picture) picture.hidden = true
      if (visible) void video.play().catch(() => undefined)
      else video.pause()
    }
    return {
      screen,
      sync,
      setVisible: (v: boolean) => {
        visible = v
        sync()
      },
    }
  })
  const syncAll = (): void => {
    for (const p of players) p.sync()
  }
  const queries = [REDUCED_MOTION, '(max-width: 760px)', '(max-width: 1100px)']
  for (const q of queries) win.matchMedia(q).addEventListener('change', syncAll)
  const Observer = (win as Window & { IntersectionObserver?: typeof IntersectionObserver })
    .IntersectionObserver
  if (typeof Observer === 'function') {
    const observer = new Observer((entries: IntersectionObserverEntry[]) => {
      for (const entry of entries) {
        players.find((p) => p.screen === entry.target)?.setVisible(entry.isIntersecting)
      }
    })
    for (const p of players) observer.observe(p.screen)
  } else {
    for (const p of players) p.setVisible(true)
  }
  syncAll()
}

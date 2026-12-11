import { HEADLINE, REPO_URL } from './constants'

export const OG_WIDTH = 1200
export const OG_HEIGHT = 630
export const OG_IMAGE_ALT = `Autobuild: ${HEADLINE}. Above Autobuild's terminal dashboard with a live timeline of builds.`

/**
 * The link-preview card: the wordmark, the display line, and the top of the
 * dashboard capture running off the bottom and right edges, on the landing
 * page's ground, grain and halo. The tracked `og.png` is a screenshot of this
 * page served from a built `dist/`; see the README for how to retake it.
 */
export function renderOgCard(): string {
  return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Autobuild preview card</title>
<link rel="preconnect" href="https://fonts.googleapis.com">
<link rel="stylesheet" href="https://fonts.googleapis.com/css2?family=JetBrains+Mono:wght@400;700;800&amp;display=swap">
<link rel="stylesheet" href="/home.css">
<style>
html, body { width: ${OG_WIDTH}px; height: ${OG_HEIGHT}px; overflow: hidden; }
.card { position: relative; box-sizing: border-box; width: ${OG_WIDTH}px; height: ${OG_HEIGHT}px; padding: 52px 0 0 64px; display: flex; flex-direction: column; gap: 36px; }
.card .halo-hero { width: 1800px; }
.card-mast { position: relative; display: flex; justify-content: space-between; padding-right: 64px; font-size: 18px; }
.card-mast span { color: var(--dim); }
.card .display { position: relative; font-size: 72px; max-width: none; }
.card .screen { position: relative; width: 1240px; }
</style>
</head>
<body>
<div class="page card"><img class="halo halo-hero" src="/assets/halo-hero.png" alt=""><div class="card-mast"><b class="wordmark">Autobuild</b><span>${REPO_URL.replace('https://', '')}</span></div><h1 class="display">${HEADLINE}</h1><div class="screen"><img src="/assets/dashboard-desktop.png" width="2336" height="1296" alt=""></div></div>
</body>
</html>
`
}

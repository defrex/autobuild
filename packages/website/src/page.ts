import { HEADLINE, LEAD, REPO_URL, SETUP_PROMPT, SETUP_URL, SITE_URL } from './constants'
import { OG_HEIGHT, OG_IMAGE_ALT, OG_WIDTH } from './og'
import { SCREEN_VARIANTS, type ScreenVariant, screenAsset } from './screens'

const FONT_URL =
  'https://fonts.googleapis.com/css2?family=JetBrains+Mono:wght@400;500;700;800&amp;display=swap'

/** The setup prompt in a well, with a copy button the client script binds. */
function setupPrompt(): string {
  const text = SETUP_PROMPT.replace(SETUP_URL, `<a href="${SETUP_URL}">${SETUP_URL}</a>`)
  return `<div class="prompt"><div class="prompt-row"><span class="prompt-caret" aria-hidden="true">›</span><code class="prompt-text">${text}</code><button class="copy" type="button" data-copy="${SETUP_PROMPT.replace(/'/g, '&#39;')}">Copy</button></div></div>`
}

/**
 * A real TUI recording in a terminal window. The markup is a responsive still (one per
 * terminal size); the client script swaps in the matching video unless the visitor prefers
 * reduced motion.
 */
function screen(scene: string, alt: string): string {
  const sources = SCREEN_VARIANTS.filter((v) => v.media)
    .map(
      (v) =>
        `<source media="${v.media}" srcset="${screenAsset(scene, v.size, 'png')}" width="${v.width}" height="${v.height}">`,
    )
    .join('')
  const desktop = SCREEN_VARIANTS[SCREEN_VARIANTS.length - 1] as ScreenVariant
  return `<div class="screen" data-tui="${scene}"><div class="screen-bar"><span>ab up</span><span>~/code/your-repo</span></div><picture>${sources}<img src="${screenAsset(scene, desktop.size, 'png')}" width="${desktop.width}" height="${desktop.height}" alt="${alt}"></picture></div>`
}

function intro(eyebrow: string, title: string, lead: string): string {
  return `<div class="intro"><div class="eyebrow">${eyebrow}</div><h2 class="headline">${title}</h2><p class="lead">${lead}</p></div>`
}

const hero = `<section id="top" class="wrap hero">
<h1 class="display">${HEADLINE}</h1>
<p class="hero-lead">${LEAD}</p>
${setupPrompt()}
<div class="actions"><a class="btn primary" href="/docs/">Documentation</a><a class="btn ghost" href="${REPO_URL}">GitHub</a></div>
${screen('dashboard', "Autobuild's terminal dashboard: a live timeline of thirteen builds, including the Observability v2 integration branch with its child builds, above the director chat in #general, where you tell the director to go with 30-day retention and it replies, beside a pinned list of what needs your input")}
</section>`

const t = (s: string): string => `<span class="t">${s}</span>`
const role = (name: string, pad: number, note: string): string =>
  `<b>${name}</b>${' '.repeat(pad)}${note}`

const orgChart = [
  `${role('you', 19, 'vision and taste')}`,
  `${t('└── ')}${role('director', 10, 'tickets and merges')}`,
  `${t('    ├── ')}${role('build lead', 4, 'runs one build')}`,
  `${t('    │   ├── ')}${role('planner', 3, 'plans the change')}`,
  `${t('    │   ├── ')}${role('coder', 5, 'writes the code')}`,
  `${t('    │   ├── ')}${role('reviewer', 2, 'plan, then diff')}`,
  `${t('    │   └── ')}${role('tester', 4, 'checks criteria')}`,
  `${t('    ├── ')}<b class="next">build lead</b>    <span class="later">the next build</span>`,
  `${t('    │   └── ')}…`,
  `${t('    └── ')}…`,
  '',
  '1 director, 1 lead per build, 4 specialists per build',
].join('\n')

const org = `<section class="split">
${intro('autobuild · org structure', 'Organized like an engineering team', 'A director runs your repo. Every build gets its own lead, and the lead brings in a planner, a coder, a reviewer and a tester as the work needs them.')}
<div class="org" role="img" aria-label="Org chart as a tree: you, vision and taste; under you the director, who handles tickets and merges; under the director one build lead per build, each with its own planner, coder, reviewer and tester"><pre>${orgChart}</pre></div>
</section>`

const board = `<section class="stack">
${intro('autobuild · the board', 'Coordinated on a<br>message board', "The team works in channels. The director talks with you in #general and each build has its own channel. Agents hand work to each other with no code deciding what runs next. Nothing depends on an agent's memory, so any agent can crash or run out of context and pick up from the channel.")}
${screen('channels', "Autobuild's Channels view: the build channel for T-5, where the director unblocks the lead, then the coder, code reviewer, tester and lead post in turn until the lead requests a merge in #merges and the pinned summary reads ready to merge")}
</section>`

const receiptCommands: [string, string][] = [
  ['cargo fmt --check', '3s'],
  ['cargo clippy --all-targets', '41s'],
  ['cargo test', '2m18s'],
  ['bun test &amp;&amp; bun run build', '54s'],
]

const guardrails = `<section class="split">
${intro('autobuild · guardrails', 'Verifications Guaranteed', "The rules that shouldn't bend aren't left to agents. Verifications are signed by the exact commit they tested, every agent is evaluated adversarially, and only the director has final approval.")}
<div class="receipt"><div class="receipt-head"><b>VERIFY RECEIPT</b><span class="live">rcpt_7f3a</span></div><div class="receipt-meta">commit <span class="live">a91c2e4</span> · build config-overrides</div><div class="receipt-cmds">${receiptCommands
  .map(
    ([command, time]) =>
      `<div class="receipt-cmd"><span>${command}</span><span class="ok">exit 0</span><span class="time">${time}</span></div>`,
  )
  .join(
    '',
  )}</div><div class="receipt-foot"><span>bound to HEAD</span><span class="ok"><b>PASSED</b></span></div></div>
</section>`

const SEAM_COLUMNS: [string, string[]][] = [
  ['TICKETS', ['Local files', 'GitHub Issues', 'Linear']],
  ['CODING HARNESS', ['Claude Code', 'Codex', 'Antigravity']],
  ['FORGE', ['Local git', 'GitHub']],
]

const seams = `<section class="stack">
${intro('autobuild · seams', 'Your agents, your tickets, your forge', 'Autobuild uses an adapter pattern, so you may select from the built-in adapters or have your agents whip up something custom.')}
<div class="seams">${SEAM_COLUMNS.map(
  ([name, adapters]) =>
    `<div class="seam"><div class="seam-name">${name}</div><ul>${adapters
      .map(
        (adapter, index) =>
          `<li><span class="radio${index === 0 ? ' on' : ''}" aria-hidden="true">(<i></i>)</span> ${adapter}</li>`,
      )
      .join('')}</ul><div class="seam-slot">[+] your adapter</div></div>`,
).join('')}</div>
</section>`

const SKILL_LINES: [number, string, boolean?][] = [
  [24, '2. **Code &amp; Verify:**'],
  [25, '   - Update stage to `coding`.'],
  [26, '   - Spawn `coder` with the approved plan.'],
  [
    27,
    '   - Do not advance to code review until a clean, passing `ab verify` receipt exists for current `HEAD`.',
    true,
  ],
  [28, '3. **Code Review:**'],
]

const skills = `<section class="stack">
${intro('autobuild · skills', 'Skills rule everything around me', 'Each role follows a skill that lives in your repo. Want to change how Autobuild behaves? Ask your agents to update the skills.')}
<div class="skill"><div class="skill-file"><div class="skill-bar">skills/lead/SKILL.md</div><div class="skill-lines">${SKILL_LINES.map(
  ([n, text, hit]) =>
    `<div class="skill-line${hit ? ' hit' : ''}"><span>${n}</span><span>${text}</span></div>`,
).join(
  '',
)}</div></div><div class="skill-link" aria-hidden="true"></div><div class="skill-message"><div class="skill-bar"># build-config-overrides</div><div class="skill-post"><span class="who">lead</span><span><span class="mention">@coder</span> <code>ab verify</code> failed on <span class="live">a91c2e4</span> at cargo clippy. Holding code review until there's a passing receipt for HEAD.</span></div></div></div>
</section>`

const start = `<section class="start">
<img class="halo halo-start" src="/assets/halo-start.png" alt="" aria-hidden="true">
<div class="wrap"><div class="eyebrow">autobuild · get started</div><h2 class="headline">Start with one ticket</h2>${setupPrompt()}</div>
</section>`

export function renderPage(): string {
  return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Autobuild: ${HEADLINE}</title>
<meta name="description" content="${LEAD}">
<link rel="canonical" href="${SITE_URL}/">
<meta property="og:type" content="website">
<meta property="og:site_name" content="Autobuild">
<meta property="og:title" content="${HEADLINE}">
<meta property="og:description" content="${LEAD}">
<meta property="og:url" content="${SITE_URL}/">
<meta property="og:image" content="${SITE_URL}/og.png">
<meta property="og:image:type" content="image/png">
<meta property="og:image:width" content="${OG_WIDTH}">
<meta property="og:image:height" content="${OG_HEIGHT}">
<meta property="og:image:alt" content="${OG_IMAGE_ALT}">
<meta name="twitter:card" content="summary_large_image">
<meta name="twitter:title" content="${HEADLINE}">
<meta name="twitter:description" content="${LEAD}">
<meta name="twitter:image" content="${SITE_URL}/og.png">
<meta name="twitter:image:alt" content="${OG_IMAGE_ALT}">
<link rel="preconnect" href="https://fonts.googleapis.com">
<link rel="stylesheet" href="${FONT_URL}">
<link rel="stylesheet" href="/home.css">
<script type="module" src="/site.js" defer></script>
</head>
<body>
<div class="page">
<img class="halo halo-hero" src="/assets/halo-hero.png" alt="" aria-hidden="true">
<header class="wrap masthead"><a class="wordmark" href="/">Autobuild</a><nav aria-label="Site"><a href="/docs/">Docs</a><a href="${REPO_URL}">GitHub</a></nav></header>
${hero}
<main class="wrap sections">
<img class="halo halo-body" src="/assets/halo-body.png" alt="" aria-hidden="true">
${org}
${board}
${guardrails}
${seams}
${skills}
</main>
${start}
<footer class="wrap foot"><span>Autobuild · Apache-2.0</span><span><a href="/docs/">Docs</a><a href="${REPO_URL}">GitHub</a></span></footer>
</div>
</body>
</html>
`
}

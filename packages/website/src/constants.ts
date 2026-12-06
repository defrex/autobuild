export const REPO_URL = 'https://github.com/defrex/autobuild'
/** The 1.x snapshot the frozen site content was ported from. Repo paths the
 * docs reference (other than the published pages) only exist there. */
export const LEGACY_SOURCE_URL = `${REPO_URL}/blob/b01de2c27e17236a578961befc4be0c35c19c441`
/** Where the published page sources live once `main-v2` becomes `main`. */
export const CONTENT_SOURCE_URL = `${REPO_URL}/blob/main/packages/website/content`
export const INSTALL_COMMAND = 'bun add -D @defrex/autobuild'
/** The site's public origin; every absolute URL in the page is built from it. */
export const SITE_URL = 'https://www.autobuild.run'
export const HEADLINE = 'Tickets in, Product out.'
export const LEAD =
  'Autobuild runs coding agents through a fixed pipeline that plans, implements, reviews, and verifies every ticket before it merges.'
/** Terminal width of the frozen hero frame; `frame.ts` lays it out at exactly
 * this many cells. */
export const WEBSITE_HERO_COLUMNS = 133

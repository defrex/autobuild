export const REPO_URL = 'https://github.com/defrex/autobuild'
/** The 1.x snapshot the frozen site content was ported from. Repo paths the
 * docs reference (other than the published pages) only exist there. */
export const LEGACY_SOURCE_URL = `${REPO_URL}/blob/b01de2c27e17236a578961befc4be0c35c19c441`
/** Where the published page sources live on `main`. */
export const CONTENT_SOURCE_URL = `${REPO_URL}/blob/main/packages/website/content`
/** The site's public origin; every absolute URL in the page is built from it. */
export const SITE_URL = 'https://www.autobuild.run'
export const HEADLINE = 'Engineering team in a box'
export const LEAD =
  'Autobuild is a team of coding agents that turn tickets into product. You provide the vision, they bring it to life at engineering quality.'
/** Where the setup prompt sends a coding agent. */
export const SETUP_URL = 'https://autobuild.run/docs'
/** The one-line setup prompt the hero and the closing section copy. */
export const SETUP_PROMPT = `Let's use Autobuild in this repo. Start here: ${SETUP_URL}`

import { version } from '../package.json'

/** The release script stamps the site manifest alongside the CLI. */
export const RELEASE_SERIES = version.split('.').slice(0, 2).join('.')
export const REPO_URL = 'https://github.com/defrex/autobuild'
export const REPO_SOURCE_URL = `${REPO_URL}/blob/main`
/** Where the published page sources live on `main`. */
export const CONTENT_SOURCE_URL = `${REPO_SOURCE_URL}/packages/website/content`
/** The site's public origin; every absolute URL in the page is built from it. */
export const SITE_URL = 'https://www.autobuild.run'
export const HEADLINE = 'Engineering team in a box'
export const LEAD =
  'Give Autobuild a backlog. A team of coding agents plans, implements, reviews, tests and merges your tickets in parallel. You make the calls that need a human.'
/** Where the setup prompt sends a coding agent. */
export const SETUP_URL = `${SITE_URL}/docs/`
export const SETUP_TEXT = "Let's use Autobuild. Check out the Docs."
export const SETUP_PROMPT = `${SETUP_TEXT} ${SETUP_URL}`

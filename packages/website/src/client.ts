import { bindDocs } from './docs-client'
import { bindCopyButtons } from './home-client'
import { bindSiteHeader } from './site-header-client'

if (typeof document !== 'undefined') {
  bindSiteHeader()
  bindDocs()
  bindCopyButtons()
}

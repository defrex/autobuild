import { afterEach, expect, test } from 'bun:test'
import { COPIED_MS, bindCopyButtons } from './home-client'

type Listener = () => Promise<void>

function fakeButton(text: string) {
  const button = { dataset: { copy: text }, textContent: 'Copy prompt', listener: undefined as Listener | undefined,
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
  expect(button.textContent).toBe('Copy prompt')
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

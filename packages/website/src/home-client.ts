/** How long a copy button reads "Copied" before it resets. */
export const COPIED_MS = 1600

/** Wire each `[data-copy]` button to put its text on the clipboard. */
export function bindCopyButtons(root: ParentNode = document): void {
  for (const button of root.querySelectorAll<HTMLButtonElement>('button[data-copy]')) {
    const label = button.textContent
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
        button.textContent = label
      }, COPIED_MS)
    })
  }
}

// The open page is drawn by one component and the pages around it by another. When
// another page opens, both of them change places and start out empty, and the page
// would blink white. The picture that was there stays on top until the new one is
// drawn.

import type { PDFDocumentProxy } from 'pdfjs-dist'

const left = new Map<string, { doc: PDFDocumentProxy; picture: HTMLElement }>()

/** Called by a page on its way out. Whoever draws the page next takes over in the
 *  same update, so anything still here after that is dropped. */
export function leavePicture(doc: PDFDocumentProxy, pageIndex: number, page: HTMLElement | null): void {
  const picture = page?.querySelector<HTMLElement>('[data-page-picture]')
  if (!picture) return
  if (left.size === 0) window.setTimeout(() => left.clear(), 0)
  left.set(String(pageIndex), { doc, picture })
}

/** Puts the picture of the page into `holder`. The result takes it out again. */
export function showLeftPicture(doc: PDFDocumentProxy, pageIndex: number, holder: HTMLElement | null): () => void {
  const entry = left.get(String(pageIndex))
  left.delete(String(pageIndex))
  if (!entry || entry.doc !== doc || !holder) return () => {}
  const { picture } = entry
  picture.removeAttribute('data-testid')
  picture.removeAttribute('data-ready')
  Object.assign(picture.style, {
    position: 'absolute', top: '0', left: '0', width: '100%', height: '100%', opacity: '1',
  })
  holder.appendChild(picture)
  return () => picture.remove()
}

// Which page is open follows what is on screen. Only the open page can be edited.

import { useUIStore } from '../../stores/uiStore'

/** Pages that fly past are not opened one after the other. */
const REST_MS = 150
/** A jump to a page (a bookmark, a search result) scrolls there by itself. */
const JUMP_MS = 1500

export interface ShownPage {
  index: number
  /** How much of its height is on screen, in pixels. */
  shown: number
}

/** The page with the most of it on screen. The open page stays open when no other
 *  page shows more, which is how the last short page of a document can be open. */
export function pageToOpen(pages: ShownPage[], current: number): number {
  let best = pages.find((p) => p.index === current && p.shown > 0) ?? { index: current, shown: 0 }
  for (const page of pages) if (page.shown > best.shown + 1) best = page
  return best.index
}

const EDITABLE = 'input, textarea, select, [contenteditable="true"]'

/** Opens the page the user scrolled to. Returns a function that stops it. */
export function followScrolling(container: HTMLElement): () => void {
  let timer = 0
  let pressed = false
  let opening = false
  let jumpedAt = -Infinity

  const shownPages = () => {
    const view = container.getBoundingClientRect()
    return Array.from(container.querySelectorAll<HTMLElement>('[data-page-display-index]'), (el) => {
      const box = el.getBoundingClientRect()
      return {
        el,
        index: Number(el.dataset.pageDisplayIndex),
        shown: Math.min(box.bottom, view.bottom) - Math.max(box.top, view.top),
      }
    }).filter((p) => p.shown > 0)
  }

  const atRest = () => {
    if (pressed) {
      wait()
      return
    }
    const pages = shownPages()
    const { currentPage, setCurrentPage } = useUIStore.getState()
    const focused = document.activeElement
    // Changing pages would take the cursor out of the text or field.
    if (focused?.matches(EDITABLE) && pages.some((p) => p.el.contains(focused))) return
    if (performance.now() - jumpedAt < JUMP_MS && pages.some((p) => p.index === currentPage)) return
    const next = pageToOpen(pages, currentPage)
    if (next === currentPage) return
    opening = true
    setCurrentPage(next)
    opening = false
  }

  const wait = () => {
    window.clearTimeout(timer)
    timer = window.setTimeout(atRest, REST_MS)
  }

  // A page must not change while something on it is being drawn or dragged.
  const onDown = (e: PointerEvent) => {
    pressed = e.target instanceof Element && !!e.target.closest('[data-page-display-index]')
  }
  const onMove = (e: PointerEvent) => {
    if (e.buttons === 0) pressed = false
  }
  const onUp = () => {
    pressed = false
  }
  const stopJumps = useUIStore.subscribe((now, before) => {
    if (now.currentPage !== before.currentPage && !opening) jumpedAt = performance.now()
  })

  container.addEventListener('scroll', wait, { passive: true })
  container.addEventListener('pointerdown', onDown, true)
  window.addEventListener('pointermove', onMove, true)
  window.addEventListener('pointerup', onUp, true)
  window.addEventListener('pointercancel', onUp, true)
  // Another tab may have left a page number that this document is not at.
  wait()

  return () => {
    window.clearTimeout(timer)
    stopJumps()
    container.removeEventListener('scroll', wait)
    container.removeEventListener('pointerdown', onDown, true)
    window.removeEventListener('pointermove', onMove, true)
    window.removeEventListener('pointerup', onUp, true)
    window.removeEventListener('pointercancel', onUp, true)
  }
}

// ── A click on a page that is not open ──────────────────────────────

const OPENS_ON_CLICK = new Set([
  'edit_text', 'edit_image',
  'text', 'image', 'sticky_note', 'highlight', 'highlight_area',
  'underline', 'strikethrough', 'mark_redaction', 'redact', 'shape_rect', 'shape_circle',
  'shape_line', 'shape_arrow', 'stamp', 'wipe_off', 'textbox_note',
  'link', 'draw', 'signature',
])

export function opensOnClick(tool: string): boolean {
  return OPENS_ON_CLICK.has(tool)
}

const CLICK_MS = 4000
let pageClick: { displayIndex: number; x: number; y: number; at: number } | null = null

const pageBox = (displayIndex: number) =>
  document.querySelector(`[data-page-display-index="${displayIndex}"]`)?.getBoundingClientRect()

/** Opens the page. The click itself was meant for the text under it, which the open
 *  page gets with `takePageClick` once its text is there. */
export function openPageByClick(displayIndex: number, e: { clientX: number; clientY: number }): void {
  const box = pageBox(displayIndex)
  if (box) {
    pageClick = { displayIndex, x: e.clientX - box.left, y: e.clientY - box.top, at: performance.now() }
  }
  useUIStore.getState().setCurrentPage(displayIndex)
}

/** The click that opened the page `layer` is on, at its place on the screen now. */
export function takePageClick(layer: HTMLElement | null): { x: number; y: number } | null {
  const page = layer?.closest<HTMLElement>('[data-page-display-index]')
  const click = pageClick
  if (!page || !click || Number(page.dataset.pageDisplayIndex) !== click.displayIndex) return null
  pageClick = null
  const box = page.getBoundingClientRect()
  return performance.now() - click.at < CLICK_MS ? { x: box.left + click.x, y: box.top + click.y } : null
}

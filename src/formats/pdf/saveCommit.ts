// What happens to the open document once a save has finished.
//
// A save works from a snapshot and can take seconds. When it ends, the
// document in memory is normally replaced with the saved one and its pending
// edits are cleared. Two situations need care:
//
//  - Something changed while the save was running. The file on disk is right
//    for the moment it was started, but clearing the pending edits would throw
//    the newer ones away. The document stays as it is, still marked unsaved,
//    and the next save writes everything.
//  - The cursor is in a paragraph. Replacing the document rebuilds the text
//    boxes, which moves the cursor. The swap waits until the cursor has left.

import { useFormatStore } from '../../stores/formatStore'
import { withReplay } from '../../stores/historyStore'
import type { PdfFormatState } from './index'

/** Page fields that only drive the display or mirror another field. */
const NOT_CONTENT = new Set([
  '_savePreviewParagraphEdits',
  '_savePreviewImageEdits',
  '_livePreviewParagraphEdits',
  '_nativeStickyNotes',
])

/** JSON with sorted keys, so the same content always gives the same text. */
export function stableJson(value: unknown): string {
  return JSON.stringify(value, (key, v) => {
    if (NOT_CONTENT.has(key)) return undefined
    if (v && typeof v === 'object' && !Array.isArray(v)) {
      return Object.fromEntries(
        Object.keys(v as object).sort().map((k) => [k, (v as Record<string, unknown>)[k]]),
      )
    }
    return v
  }) ?? ''
}

type DocumentState = Pick<PdfFormatState, 'pdfBytes' | 'pageCount' | 'pages'> & Partial<PdfFormatState>

function contentOf(state: DocumentState): string {
  const { pages, pageCount, headerFooter, encryption } = state
  const { _linkedChains } = state as { _linkedChains?: unknown }
  return stableJson({ pages, pageCount, headerFooter, encryption, _linkedChains })
}

/** True when the two states would not save to the same file. */
export function documentChanged(before: DocumentState, after: DocumentState): boolean {
  return before.pdfBytes !== after.pdfBytes || contentOf(before) !== contentOf(after)
}

const TEXT_TOOLBAR = '[data-testid="paragraph-context-toolbar"], [data-group-label="Text"]'

/** True while the user is typing in a paragraph or using its toolbar. */
export function isEditingText(): boolean {
  if (typeof document === 'undefined') return false
  const el = document.activeElement as HTMLElement | null
  if (el?.isContentEditable && el.closest('[data-paragraph-id]')) return true
  if (el?.closest?.(TEXT_TOOLBAR)) return true
  const usedToolbarAt =
    (window as Window & { __openSatchelTextToolbarPointerAt?: number })
      .__openSatchelTextToolbarPointerAt ?? 0
  return Date.now() - usedToolbarAt < 1200
}

interface FinishedSave {
  /** The document the file was made from, or null when it has already
   *  changed again. */
  saved: DocumentState | null
  /** Set while the swap is waiting for the cursor to leave. */
  swap?: (prev: PdfFormatState) => PdfFormatState
  /** The file has been written, so the swap may happen. */
  onDisk?: boolean
}

const finished = new Map<string, FinishedSave>()
let stopWatching: (() => void) | null = null

const stateOf = (tabId: string) =>
  useFormatStore.getState().data[tabId] as PdfFormatState | undefined

function update(tabId: string, updater: (prev: PdfFormatState) => PdfFormatState): void {
  withReplay(() => useFormatStore.getState().updateFormatState<PdfFormatState>(tabId, updater))
}

/** Called by the save as soon as its bytes are final. `unswapped` is applied
 *  instead of `swap` when the document has to stay as it is for now. */
export function settleSave(
  tabId: string,
  snapshot: DocumentState,
  swap: (prev: PdfFormatState) => PdfFormatState,
  options: { mayWait: boolean; unswapped: (prev: PdfFormatState) => PdfFormatState },
): 'swapped' | 'waiting' | 'changed' {
  const live = stateOf(tabId)
  if (live && documentChanged(snapshot, live)) {
    finished.set(tabId, { saved: null })
    update(tabId, options.unswapped)
    return 'changed'
  }
  if (live && options.mayWait && isEditingText()) {
    update(tabId, options.unswapped)
    finished.set(tabId, { saved: live, swap })
    return 'waiting'
  }
  update(tabId, swap)
  noteSavedAsIs(tabId)
  return 'swapped'
}

/** Called by the save when the document in memory already matches the file. */
export function noteSavedAsIs(tabId: string): void {
  const live = stateOf(tabId)
  if (live) finished.set(tabId, { saved: live })
}

/** Called once the file is on disk. Returns false when the document changed
 *  in the meantime, so the tab has to stay marked unsaved. */
export function completeSave(tabId: string): boolean {
  const save = finished.get(tabId)
  if (!save) return true
  const live = stateOf(tabId)
  if (!live) {
    finished.delete(tabId)
    return true
  }
  if (!save.saved || documentChanged(save.saved, live)) {
    finished.delete(tabId)
    return false
  }
  if (!save.swap) {
    finished.delete(tabId)
    if (live._diskIsNewer) update(tabId, (prev) => ({ ...prev, _diskIsNewer: undefined }))
    return true
  }
  save.onDisk = true
  update(tabId, (prev) => ({ ...prev, _diskIsNewer: true }))
  watchForSwap()
  return true
}

/** Called when the file could not be written. */
export function abandonSave(tabId: string): void {
  finished.delete(tabId)
}

function swapWhenPossible(): void {
  for (const [tabId, save] of finished) {
    const live = stateOf(tabId)
    if (!live) {
      finished.delete(tabId)
      continue
    }
    if (!save.swap || !save.onDisk) continue
    if (!save.saved || documentChanged(save.saved, live)) {
      // Edited again after the save. The next save starts from here.
      finished.delete(tabId)
      continue
    }
    if (isEditingText()) continue
    finished.delete(tabId)
    update(tabId, save.swap)
  }
  if (![...finished.values()].some((s) => s.swap)) {
    stopWatching?.()
    stopWatching = null
  }
}

function watchForSwap(): void {
  if (stopWatching || typeof document === 'undefined') return
  const soon = () => window.setTimeout(swapWhenPossible, 0)
  // The timer covers a text box that disappears without losing focus first.
  const timer = window.setInterval(swapWhenPossible, 500)
  document.addEventListener('focusout', soon)
  stopWatching = () => {
    window.clearInterval(timer)
    document.removeEventListener('focusout', soon)
  }
}

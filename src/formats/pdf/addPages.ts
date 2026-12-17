import type { PdfFormatState, PdfPageState } from './index'
import type { ParagraphEdit } from '../../services/pdfParagraphEdits'
import { appendPages } from '../../services/copyPages'
import { expandMovesToEdits, mergeMoveEditsWithExisting, type ParagraphMove } from '../../services/pdfParagraphMove'
import { plainPage } from './shownPage'

/* New pages go into the file right away, at its end, and `pages` says where they
 * are shown. So every tool can work on them before the file is saved. */

type Page = PdfPageState & { _paragraphEdits?: ParagraphEdit[]; _paragraphMoves?: ParagraphMove[] }

/** The document with an empty page at `place` in the list. */
export async function withBlankPage(state: PdfFormatState, place: number): Promise<PdfFormatState> {
  const { bytes } = await appendPages(state.pdfBytes, [null])
  const pages = [...state.pages]
  pages.splice(place, 0, plainPage(state.pageCount))
  return { ...state, pdfBytes: bytes, pageCount: state.pageCount + 1, pages, _pagesAdded: true }
}

/** The document with a copy right after each of these places in the list. */
export async function withCopies(state: PdfFormatState, places: ReadonlySet<number>): Promise<PdfFormatState> {
  const from = [...places].filter((place) => state.pages[place] && !state.pages[place].deleted).sort((a, b) => a - b)
  if (from.length === 0) return state
  const { bytes, renamed } = await appendPages(state.pdfBytes, from.map((place) => state.pages[place].pageIndex))
  const edits = textEdits(state.pages)
  const pages = state.pages.flatMap((page, place) => {
    const i = from.indexOf(place)
    return i < 0 ? [page] : [page, copyOf(page, state.pageCount + i, edits.get(page.pageIndex) ?? [], renamed[i])]
  })
  return { ...state, pdfBytes: bytes, pageCount: state.pageCount + from.length, pages, _pagesAdded: true }
}

/** Unsaved text edits of each page, with text that was moved to another page. */
function textEdits(pages: Page[]): Map<number, ParagraphEdit[]> {
  const typed = new Map(pages.map((page) => [page.pageIndex, page._paragraphEdits ?? []]))
  return mergeMoveEditsWithExisting(typed, expandMovesToEdits(pages.flatMap((page) => page._paragraphMoves ?? [])))
}

/** What is not saved yet on a page, for its copy. */
function copyOf(page: Page, pageIndex: number, edits: ParagraphEdit[], renamed: Map<string, string>): Page {
  const { _paragraphMoves, _paragraphEdits, ...rest } = page
  void _paragraphMoves
  void _paragraphEdits
  // The name of a paragraph starts with the number of its page.
  const own = `p_${page.pageIndex}_`
  const named = edits.map((edit) => (
    edit.paragraphId.startsWith(own)
      ? { ...edit, paragraphId: `p_${pageIndex}_${edit.paragraphId.slice(own.length)}` } : edit
  ))
  const values = page.formValues && Object.fromEntries(Object.entries(page.formValues).map(([name, value]) => {
    const [first, ...others] = name.split('.')
    return [[renamed.get(first) ?? first, ...others].join('.'), value]
  }))
  return {
    ...JSON.parse(JSON.stringify({ ...rest, ...(named.length > 0 ? { _paragraphEdits: named } : {}) })),
    pageIndex,
    formValues: values,
  }
}

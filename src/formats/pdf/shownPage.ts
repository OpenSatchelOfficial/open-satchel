import type { PdfPageState } from './index'

/** Where the page on screen sits in `pages`, or -1.
 *
 *  The page number on screen counts only the pages that are left. `pages`
 *  keeps the deleted ones until the file is saved, so the two drift apart
 *  after a delete. For the page in the file itself use `.pageIndex` of the
 *  entry: pages may also have been moved or added. */
export function placeOfShownPage(
  pages: ReadonlyArray<Pick<PdfPageState, 'deleted'>>,
  shown: number,
): number {
  let left = shown
  return pages.findIndex((page) => !page.deleted && left-- === 0)
}

/** The other way round: where a page of the file is among the pages that are
 *  left, or -1 if it was deleted. */
export function shownPlaceOf(
  pages: ReadonlyArray<Pick<PdfPageState, 'deleted' | 'pageIndex'>>,
  pageIndex: number | undefined,
): number {
  return pages.filter((page) => !page.deleted).findIndex((page) => page.pageIndex === pageIndex)
}

/** The page of the file behind each page that is left, in reading order. */
export function filePagesShown(
  pages: ReadonlyArray<Pick<PdfPageState, 'deleted' | 'pageIndex'>>,
): number[] {
  const inFile = pages.filter((page) => !page.deleted).map((page) => page.pageIndex)
  if (inFile.some((index) => index < 0) || new Set(inFile).size < inFile.length) {
    throw new Error('You added or copied a page that is not in the file yet. Save first, then try again.')
  }
  return inFile
}

/** The entry of a page that is in the file and has no changes yet. */
export function plainPage(pageIndex: number): PdfPageState {
  return { pageIndex, rotation: 0, deleted: false, fabricJSON: null, formValues: null }
}

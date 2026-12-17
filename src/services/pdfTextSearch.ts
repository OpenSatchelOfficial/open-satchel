// Finds text in the pages of an open PDF and says where each match sits.
//
// Covers the text that is in the file, plus paragraph edits and Add Text
// boxes that are not saved yet. Text drawn on the canvas layer (watermarks,
// notes) is searched by pdfTextOps.findAcrossPages.

import type { PDFDocumentProxy } from 'pdfjs-dist'
import type { ParagraphEdit } from './pdfParagraphEdits'
import { boxToPdfRect, textViewOf } from './pdfPageView'

export interface TextSearchOpts {
  caseSensitive?: boolean
  wholeWord?: boolean
  regex?: boolean
  /** A space in the query also matches a line break. */
  acrossLines?: boolean
}

/** [x0, y0, x1, y1] in PDF space (origin bottom left). */
export type PdfRect = [number, number, number, number]

export interface TextMatch {
  /** Page number in the source PDF, from 0. */
  sourcePage: number
  rects: PdfRect[]
  /** Set when the match is in an edit that is not saved yet. */
  editedParagraphId?: string
  /** Position among that edit's matches. */
  editedOrdinal?: number
}

interface Piece {
  str: string
  transform: number[]
  width: number
  height: number
  fontFamily: string
  /** Where this piece starts in the page text. */
  start: number
}

export interface SearchablePage {
  text: string
  pieces: Piece[]
}

/** Joins pdfjs items into one string, with spaces and line breaks where the
 *  page shows them. */
export function buildSearchablePage(
  items: Array<Record<string, unknown>>,
  styles: Record<string, { fontFamily?: string }> = {},
): SearchablePage {
  let text = ''
  const pieces: Piece[] = []
  let last: Piece | null = null
  for (const raw of items) {
    const str = typeof raw.str === 'string' ? raw.str : ''
    const transform = Array.isArray(raw.transform) ? (raw.transform as number[]) : null
    if (str && transform) {
      const width = Number(raw.width) || 0
      const height = Number(raw.height) || Math.hypot(transform[2], transform[3]) || 1
      if (last && !/\s$/.test(text) && !/^\s/.test(str)) {
        const along = transform[4] - last.transform[4]
        const across = transform[5] - last.transform[5]
        const size = Math.hypot(last.transform[0], last.transform[1]) || 1
        const ux = last.transform[0] / size
        const uy = last.transform[1] / size
        const gap = along * ux + across * uy - last.width
        const drop = Math.abs(across * ux - along * uy)
        if (drop > height * 0.5 || gap < -height) text += '\n'
        else if (gap > height * 0.2) text += ' '
      }
      last = {
        str,
        transform,
        width,
        height,
        fontFamily: styles[String(raw.fontName)]?.fontFamily ?? 'sans-serif',
        start: text.length,
      }
      pieces.push(last)
      text += str
    }
    if (raw.hasEOL && !text.endsWith('\n')) text += '\n'
  }
  return { text, pieces }
}

/** Throws on an invalid regular expression. */
export function buildSearchPattern(query: string, opts: TextSearchOpts = {}): RegExp {
  let source = query
  if (!opts.regex) {
    source = source.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
    if (opts.acrossLines) source = source.replace(/\s+/g, '\\s+')
  }
  if (opts.wholeWord) source = `\\b(?:${source})\\b`
  return new RegExp(source, 'g' + (opts.caseSensitive ? '' : 'i'))
}

/** [start, end) of every non-empty match. */
export function matchRanges(text: string, pattern: RegExp): Array<[number, number]> {
  const out: Array<[number, number]> = []
  const re = new RegExp(pattern.source, pattern.flags)
  let m: RegExpExecArray | null
  while ((m = re.exec(text)) !== null) {
    if (m[0].length === 0) re.lastIndex += 1
    else out.push([m.index, m.index + m[0].length])
  }
  return out
}

let measurer: CanvasRenderingContext2D | null | undefined

/** How far into the piece a character sits, from 0 to 1. pdfjs gives only the
 *  total width, so letter widths come from a similar screen font. */
function fractionAt(piece: Piece, offset: number): number {
  if (offset <= 0) return 0
  if (offset >= piece.str.length) return 1
  if (measurer === undefined) {
    measurer = typeof document === 'undefined' ? null : document.createElement('canvas').getContext('2d')
  }
  if (measurer) {
    measurer.font = `100px ${piece.fontFamily}`
    const total = measurer.measureText(piece.str).width
    if (total > 0) return measurer.measureText(piece.str.slice(0, offset)).width / total
  }
  return offset / piece.str.length
}

/** The boxes around text[start, end), one per piece it touches. */
export function rectsForRange(page: SearchablePage, start: number, end: number): PdfRect[] {
  const out: PdfRect[] = []
  for (const piece of page.pieces) {
    const from = Math.max(start, piece.start) - piece.start
    const to = Math.min(end, piece.start + piece.str.length) - piece.start
    if (to <= from || !piece.str.slice(from, to).trim()) continue
    const [a, b, , , e, f] = piece.transform
    const size = Math.hypot(a, b) || 1
    const ux = a / size
    const uy = b / size
    const x0 = fractionAt(piece, from) * piece.width
    const x1 = fractionAt(piece, to) * piece.width
    const corners = [x0, x1].flatMap((along) =>
      [-0.22 * piece.height, 0.95 * piece.height].map((up) => [
        e + ux * along - uy * up,
        f + uy * along + ux * up,
      ]),
    )
    const xs = corners.map((c) => c[0])
    const ys = corners.map((c) => c[1])
    out.push([Math.min(...xs), Math.min(...ys), Math.max(...xs), Math.max(...ys)])
  }
  return out
}

// One entry per open document, dropped with it.
const pageCache = new WeakMap<PDFDocumentProxy, Map<number, Promise<SearchablePage>>>()

function searchablePage(pdfDoc: PDFDocumentProxy, sourcePage: number): Promise<SearchablePage> {
  let pages = pageCache.get(pdfDoc)
  if (!pages) pageCache.set(pdfDoc, (pages = new Map()))
  let entry = pages.get(sourcePage)
  if (!entry) {
    entry = pdfDoc
      .getPage(sourcePage + 1)
      .then((page) => page.getTextContent())
      .then((content) =>
        buildSearchablePage(
          content.items as unknown as Array<Record<string, unknown>>,
          content.styles as Record<string, { fontFamily?: string }>,
        ),
      )
    entry.catch(() => pages!.delete(sourcePage))
    pages.set(sourcePage, entry)
  }
  return entry
}

export function rectContainsCenter(outer: PdfRect, inner: PdfRect): boolean {
  const x = (inner[0] + inner[2]) / 2
  const y = (inner[1] + inner[3]) / 2
  return x >= outer[0] && x <= outer[2] && y >= outer[1] && y <= outer[3]
}

/** Matches on one page, top of the file's reading order first. */
export async function findOnPage(
  pdfDoc: PDFDocumentProxy,
  sourcePage: number,
  edits: ParagraphEdit[],
  pattern: RegExp,
): Promise<{ matches: TextMatch[]; hasText: boolean }> {
  const page = await searchablePage(pdfDoc, sourcePage)
  const matches: TextMatch[] = matchRanges(page.text, pattern).map(([start, end]) => ({
    sourcePage,
    rects: rectsForRange(page, start, end),
  }))
  let visible = matches
  const view = edits.length > 0 ? await textViewOf(pdfDoc, sourcePage) : null
  for (const edit of view ? edits : []) {
    const box = boxToPdfRect(edit.bbox, view!)
    if (!edit.isNewTextBox) {
      // The old words are still in the file but no longer on the page.
      const source = edit.maskBbox ? boxToPdfRect(edit.maskBbox, view!) : box
      visible = visible.filter((m) => !m.rects[0] || !rectContainsCenter(source, m.rects[0]))
    }
    visible.push(
      ...matchRanges(edit.newText, pattern).map((_, i) => ({
        sourcePage,
        rects: [box],
        editedParagraphId: edit.paragraphId,
        editedOrdinal: i,
      })),
    )
  }
  return { matches: visible, hasText: page.text.trim().length > 0 || edits.length > 0 }
}

/** Replaces only the nth match. Null when there is no such match. */
export function replaceNth(text: string, pattern: RegExp, n: number, replacement: string): string | null {
  const range = matchRanges(text, pattern)[n]
  return range ? text.slice(0, range[0]) + replacement + text.slice(range[1]) : null
}

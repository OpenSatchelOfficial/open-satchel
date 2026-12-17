import type { ParagraphBox } from './pdfParagraphs'
import type { ParagraphEdit } from './pdfParagraphEdits'
import { screenFontFamily } from './screenFont'

const DEFAULT_LINE_HEIGHT = 1.2
const MIN_TEXT_BOX_WIDTH = 12

type PageBounds =
  | { w?: number; h?: number; width?: number; height?: number }
  | null
  | undefined

let measureCanvas: HTMLCanvasElement | null = null

function canonicalFontFamily(raw: string | undefined): string {
  const s = (raw || '').toLowerCase()
  if (s.includes('times') || s.replace(/sans-?\s?serif/g, '').includes('serif')) return 'Times-Roman'
  if (s.includes('courier') || s.includes('mono')) return 'Courier'
  return 'Helvetica'
}

function cssFamily(raw: string | undefined): string {
  const family = canonicalFontFamily(raw)
  if (family === 'Times-Roman') return `"Times New Roman", Times, serif`
  if (family === 'Courier') return `"Courier New", Courier, monospace`
  return `Helvetica, Arial, sans-serif`
}

function fallbackWidth(text: string, fontSize: number, fontFamily: string | undefined): number {
  const family = canonicalFontFamily(fontFamily)
  const factor = family === 'Courier' ? 0.62 : family === 'Times-Roman' ? 0.52 : 0.54
  return text.length * fontSize * factor
}

function makeTextMeasurer(
  fontSize: number,
  fontFamily: string | undefined,
  bold: boolean | undefined,
  italic: boolean | undefined,
  family = cssFamily(fontFamily),
): (text: string) => number {
  if (typeof document === 'undefined') {
    return (text) => fallbackWidth(text, fontSize, fontFamily)
  }
  measureCanvas ??= document.createElement('canvas')
  const ctx = measureCanvas.getContext('2d')
  if (!ctx) return (text) => fallbackWidth(text, fontSize, fontFamily)
  ctx.font = `${italic ? 'italic' : 'normal'} ${bold ? 700 : 400} ${fontSize}px ${family}`
  return (text) => ctx.measureText(text).width
}

function wrappedLineCount(text: string, maxWidth: number, measure: (text: string) => number): number {
  const hardLines = (text || ' ').replace(/\r/g, '').split('\n')
  let count = 0
  for (const hardLine of hardLines) {
    if (hardLine.length === 0) {
      count += 1
      continue
    }
    const tokens = hardLine.split(/(\s+)/).filter((token) => token.length > 0)
    let line = ''
    for (const token of tokens) {
      const candidate = line + token
      if (line.trim().length > 0 && measure(candidate.trimEnd()) > maxWidth) {
        count += 1
        line = token.trimStart()
      } else {
        line = candidate
      }
    }
    count += 1
  }
  return Math.max(1, count)
}

function runAwareMetrics(
  edit: ParagraphEdit,
  para: ParagraphBox,
): { widestWord: number; widestHardLine: number; maxFontSize: number } | null {
  const runs = edit.runs
  if (!runs || runs.length === 0) return null
  let widestWord = 0
  const hardLineWidths = [0]
  let maxFontSize = Math.max(1, edit.fontSize ?? para.fontSize ?? 12)

  for (const run of runs) {
    const fontSize = Math.max(1, run.fontSize ?? edit.fontSize ?? para.fontSize ?? 12)
    maxFontSize = Math.max(maxFontSize, fontSize)
    const measure = makeTextMeasurer(
      fontSize,
      edit.fontFamily ?? para.fontFamily,
      run.bold ?? edit.bold ?? para.bold,
      run.italic ?? edit.italic ?? para.italic,
    )
    const parts = run.text.replace(/\r/g, '').split('\n')
    parts.forEach((part, index) => {
      if (index > 0) hardLineWidths.push(0)
      hardLineWidths[hardLineWidths.length - 1] += measure(part)
      for (const word of part.match(/\S+/g) ?? []) {
        widestWord = Math.max(widestWord, measure(word))
      }
    })
  }

  return {
    widestWord,
    widestHardLine: hardLineWidths.reduce((max, width) => Math.max(max, width), 0),
    maxFontSize,
  }
}

function pageLimit(pageSize: PageBounds, axis: 'width' | 'height'): number {
  if (!pageSize) return Number.POSITIVE_INFINITY
  if (axis === 'width') return pageSize.w ?? pageSize.width ?? Number.POSITIVE_INFINITY
  return pageSize.h ?? pageSize.height ?? Number.POSITIVE_INFINITY
}

export function paragraphStylePatchNeedsAutoGrow(patch: Partial<ParagraphEdit>): boolean {
  return (
    patch.bbox === undefined &&
    (
      patch.fontSize !== undefined ||
      patch.fontFamily !== undefined ||
      patch.bold !== undefined ||
      patch.italic !== undefined ||
      patch.lineHeight !== undefined
    )
  )
}

export function growParagraphBboxForStyledText(
  para: ParagraphBox,
  edit: ParagraphEdit,
  pageSize?: PageBounds,
): ParagraphBox['bbox'] {
  const base = edit.bbox ?? para.bbox
  const text = edit.newText ?? para.originalText ?? ''
  const richMetrics = runAwareMetrics(edit, para)
  const fontSize = richMetrics?.maxFontSize ?? Math.max(1, edit.fontSize ?? para.fontSize ?? 12)
  const lineHeight = Math.max(0.5, edit.lineHeight ?? DEFAULT_LINE_HEIGHT)
  const padding = Math.max(2, fontSize * 0.12)
  const measure = makeTextMeasurer(
    fontSize,
    edit.fontFamily ?? para.fontFamily,
    edit.bold ?? para.bold,
    edit.italic ?? para.italic,
  )
  const hardLines = (text || ' ').replace(/\r/g, '').split('\n')
  const words = text.match(/\S+/g) ?? []
  const widestWord = richMetrics?.widestWord ?? words.reduce((max, word) => Math.max(max, measure(word)), 0)
  const widestHardLine = richMetrics?.widestHardLine ?? hardLines.reduce((max, line) => Math.max(max, measure(line)), 0)
  // Browser canvas metrics are close enough for the live editor, but rich-run
  // save draws with pdf-lib's Standard-14 metrics. Give styled runs a modest
  // buffer so a line that barely fits on screen does not wrap after save.
  const richMetricSlack = richMetrics ? Math.max(fontSize * 0.75, widestHardLine * 0.08) : 0
  const maxPageWidth = Math.max(base.width, pageLimit(pageSize, 'width') - base.x)
  const grownWidth = Math.max(
    base.width,
    widestWord + padding * 2 + richMetricSlack,
    widestHardLine + padding * 2 + richMetricSlack,
    MIN_TEXT_BOX_WIDTH,
  )
  const width = Math.min(maxPageWidth, grownWidth)
  const wrapWidth = Math.max(1, width - padding * 2)
  const lineCount = wrappedLineCount(text, wrapWidth, measure)
  const neededHeight = lineCount * fontSize * lineHeight + padding * 2
  const maxPageHeight = Math.max(base.height, pageLimit(pageSize, 'height') - base.y)
  const height = Math.min(maxPageHeight, Math.max(base.height, neededHeight))

  if (Math.abs(width - base.width) < 0.01 && Math.abs(height - base.height) < 0.01) {
    return base
  }
  return { ...base, width, height }
}

/** How much wider the page's own font runs than the one measured with here.
 *  The original lines give both numbers. Only ever widens. Justified lines are
 *  stretched, so the least stretched one counts. */
function pageFontScale(para: ParagraphBox, measure: (text: string) => number): number {
  const lines = (para.lines ?? []).filter((line) => line.text.trim().length >= 3)
  const long = lines.filter((line) => line.text.trim().length >= 12)
  const ratios = (long.length > 0 ? long : lines).map((line) => line.width / measure(line.text))
  const scale = Math.min(...ratios.filter((r) => Number.isFinite(r)))
  return Number.isFinite(scale) ? Math.min(Math.max(scale, 1), 1.6) : 1
}

/** Width of each line with its bold and italic words counted as such. Empty when
 *  the edit has no pieces that say how its words look. */
function widthsInPieces(edit: ParagraphEdit, para: ParagraphBox): number[] {
  if (!edit.runs || edit.runs.map((run) => run.text).join('') !== edit.newText) return []
  const family = edit.fontFamily ?? para.fontFamily
  const widths = [0]
  for (const run of edit.runs) {
    const measure = makeTextMeasurer(
      Math.max(1, run.fontSize ?? edit.fontSize ?? para.fontSize ?? 12),
      family,
      run.bold ?? edit.bold ?? para.bold,
      run.italic ?? edit.italic ?? para.italic,
      family ? screenFontFamily(family) : undefined,
    )
    run.text.split('\n').forEach((part, i) => {
      if (i > 0) widths.push(0)
      widths[widths.length - 1] += measure(part)
    })
  }
  return widths
}

/** Box for a paragraph after its text got longer. Every line stays on one line
 *  for as long as it fits on the page, the same way the save writes it. When
 *  one no longer fits, the box gets taller and `wrapAtWidth` says where the
 *  save has to break it. */
export function growBoxForLongerText(
  para: ParagraphBox,
  edit: ParagraphEdit,
  pageSize?: PageBounds,
): { bbox: ParagraphBox['bbox']; wrapAtWidth?: number } {
  const base = edit.bbox
  const text = edit.newText
  if (text === para.originalText) return { bbox: base }
  const fontSize = Math.max(1, edit.fontSize ?? para.fontSize ?? 12)
  const style = [
    fontSize,
    edit.fontFamily ?? para.fontFamily,
    edit.bold ?? para.bold,
    edit.italic ?? para.italic,
  ] as const
  const measure = makeTextMeasurer(...style)
  // The editor shows the text in the page's own font when Windows has it.
  const onScreen = makeTextMeasurer(...style, style[1] ? screenFontFamily(style[1]) : undefined)
  const original = makeTextMeasurer(para.fontSize, para.fontFamily, para.bold, para.italic)
  // A new text box has no original lines to compare with.
  const scale = edit.isNewTextBox ? 1 : pageFontScale(para, original)
  const widthOf = (t: string) => measure(t) * scale
  const untouched = new Set(para.originalText.split('\n'))
  const inPieces = widthsInPieces(edit, para)
  const widest = text.split('\n').reduce(
    (most, line, i) => untouched.has(line)
      ? most
      : Math.max(most, widthOf(line), onScreen(line), inPieces[i] ?? 0),
    0,
  )
  const needed = widest + Math.max(1, fontSize * 0.08)

  const pageWidth = pageLimit(pageSize, 'width')
  const margin = Math.max(0, Math.min(base.x, 36))
  const align = edit.align ?? para.layout?.align ?? 'left'
  const right = base.x + base.width
  const center = base.x + base.width / 2
  const room =
    align === 'center'
      ? 2 * Math.min(center - margin, pageWidth - margin - center)
      : align === 'right'
        ? right - margin
        : pageWidth - margin - base.x
  const width = Math.min(Math.max(base.width, needed), Math.max(base.width, room))
  const x = align === 'center' ? center - width / 2 : align === 'right' ? right - width : base.x
  const wraps = needed > width + 0.5
  const lines = wraps
    ? wrapLongLines(text, untouched, width, widthOf).split('\n').length
    : text.split('\n').length
  const added = lines - para.originalText.split('\n').length
  const lineHeight = fontSize * Math.max(0.5, edit.lineHeight ?? DEFAULT_LINE_HEIGHT)
  const height =
    added > 0 ? Math.max(base.height + added * lineHeight, lines * lineHeight) : base.height
  if (width === base.width && height === base.height) return { bbox: base }
  const maxHeight = Math.max(base.height, pageLimit(pageSize, 'height') - base.y)
  return {
    bbox: { x, y: base.y, width, height: Math.min(height, maxHeight) },
    ...(wraps ? { wrapAtWidth: width / scale } : {}),
  }
}

/** Lines the edit did not touch stay as they were. */
function wrapLongLines(
  text: string,
  untouched: Set<string>,
  width: number,
  measure: (text: string) => number,
): string {
  return text
    .split('\n')
    .map((line) => (untouched.has(line) ? line : wrapTextToWidth(line, width, measure)))
    .join('\n')
}

/** Break a line that is too long for its box into lines that fit. Words are
 *  kept whole where possible, and no text is ever left out. */
export function wrapTextToWidth(
  text: string,
  width: number,
  measure: (text: string) => number,
): string {
  const lines: string[] = []
  let line = ''
  const start = (token: string) => {
    line = ''
    for (const ch of token) {
      if (line && measure(line + ch) > width) {
        lines.push(line)
        line = ''
      }
      line += ch
    }
  }
  for (const token of text.match(/\S+|\s+/g) ?? []) {
    if (measure(line + token.trimEnd()) <= width) {
      line += token
      continue
    }
    if (line.trim()) lines.push(line.trimEnd())
    if (token.trim()) start(token)
    else line = ''
  }
  lines.push(line)
  return lines.length > 1 ? lines.join('\n').trimEnd() : text
}

/** Break the lines of an edit that are too long for the page, so the saved text
 *  does not run off the edge. */
export function wrapAtPageEdge(edit: ParagraphEdit): ParagraphEdit {
  const { wrapAtWidth, ...rest } = edit
  if (!wrapAtWidth) return edit
  const measure = makeTextMeasurer(edit.fontSize, edit.fontFamily, edit.bold, edit.italic)
  const untouched = new Set(edit.originalText.split('\n'))
  return { ...rest, newText: wrapLongLines(edit.newText, untouched, wrapAtWidth, measure) }
}

export function wrapEditsThatLeaveThePage(
  editsByPage: Map<number, ParagraphEdit[]>,
): Map<number, ParagraphEdit[]> {
  return new Map(
    Array.from(editsByPage, ([pageIndex, edits]) => [pageIndex, edits.map(wrapAtPageEdge)]),
  )
}

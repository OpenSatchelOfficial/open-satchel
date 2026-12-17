// Which way up a page is when its text boxes are measured.
//
// Boxes are measured from the top left of the page, turned so that its text
// reads normally. Nearly always that is the page as it is shown. But when all
// text on it lies on its side, the page is turned until the text is upright, and
// the edit layer is turned back on the screen.

import type { PDFDocumentProxy, PageViewport } from 'pdfjs-dist'
import type { ContentStreamOp } from './contentStreamParser'

export type Turn = 0 | 90 | 180 | 270
export interface Box { x: number; y: number; width: number; height: number }
export type PageView = Pick<
  PageViewport,
  'width' | 'height' | 'rotation' | 'transform' | 'convertToPdfPoint' | 'convertToViewportPoint'
>

interface PlacedText { str: string; transform: number[] }

/** Degrees, clockwise, as a quarter turn. */
export function turnOf(degrees: number): Turn {
  return ((((Math.round(degrees / 90) * 90) % 360) + 360) % 360) as Turn
}

/** How far the page has to be turned for this text to read normally. */
export function turnForText(transform: number[]): Turn {
  return turnOf((Math.atan2(transform[1], transform[0]) * 180) / Math.PI)
}

/** How the page is turned when its boxes are measured. */
export function turnForPage(items: PlacedText[], asShown: number): Turn {
  const shown = turnOf(asShown)
  const letters = new Map<Turn, number>()
  for (const item of items) {
    const count = item.str.replace(/\s/g, '').length
    if (count === 0) continue
    const turn = turnForText(item.transform)
    letters.set(turn, (letters.get(turn) ?? 0) + count)
  }
  if (letters.size === 0 || letters.has(shown)) return shown
  return [...letters].sort((a, b) => b[1] - a[1])[0][0]
}

/** The view of a page that its text boxes are measured in. */
export async function textViewOf(pdfDoc: PDFDocumentProxy, pageIndex: number): Promise<PageView> {
  const page = await pdfDoc.getPage(pageIndex + 1)
  const { items } = await page.getTextContent()
  const placed = items.filter((item) => 'str' in item) as PlacedText[]
  return page.getViewport({ scale: 1, rotation: turnForPage(placed, page.rotate) })
}

/** `first`, then `second`: both [a b c d e f] as PDF writes them. */
export function thenMatrix(first: number[], second: number[]): number[] {
  const [a, b, c, d, e, f] = first
  const [g, h, i, j, k, l] = second
  return [a * g + b * i, a * h + b * j, c * g + d * i, c * h + d * j, e * g + f * i + k, e * h + f * j + l]
}

/** From page coordinates to the view, with y still pointing up. */
export function matrixToView(view: PageView): number[] {
  return thenMatrix(view.transform as number[], [1, 0, 0, -1, 0, view.height])
}

/** The other way round. */
export function matrixFromView(view: PageView): number[] {
  const [a, b, c, d, e, f] = matrixToView(view)
  const size = a * d - b * c
  return [
    d / size, -b / size, -c / size, a / size, (c * f - d * e) / size, (b * e - a * f) / size,
  ].map((n) => n + 0)
}

/** A box of the view as left, bottom, right, top in page coordinates. */
export function boxToPdfRect(box: Box, view: PageView): [number, number, number, number] {
  const [ax, ay] = view.convertToPdfPoint(box.x, box.y)
  const [bx, by] = view.convertToPdfPoint(box.x + box.width, box.y + box.height)
  return [Math.min(ax, bx), Math.min(ay, by), Math.max(ax, bx), Math.max(ay, by)]
}

/** A box measured in one view, measured in another view of the same page. */
export function boxInView(box: Box, from: PageView, to: PageView): Box {
  const [ax, ay, bx, by] = boxToPdfRect(box, from)
  const [x0, y0] = to.convertToViewportPoint(ax, ay)
  const [x1, y1] = to.convertToViewportPoint(bx, by)
  return { x: Math.min(x0, x1), y: Math.min(y0, y1), width: Math.abs(x1 - x0), height: Math.abs(y1 - y0) }
}

/** For each operator, how the coordinates it uses are placed in the view. */
export function operatorsInView(operators: ContentStreamOp[], view: PageView): number[][] {
  const toView = matrixToView(view)
  const saved: number[][] = []
  let placed = toView
  return operators.map(({ operator, args }) => {
    if (operator === 'q') saved.push(placed)
    else if (operator === 'Q') placed = saved.pop() ?? placed
    else if (operator === 'cm') {
      const matrix = args.map(Number)
      if (matrix.length >= 6 && matrix.every(Number.isFinite)) placed = thenMatrix(matrix, placed)
    }
    return placed
  })
}

export function pointAt([a, b, c, d, e, f]: number[], x: number, y: number): { x: number; y: number } {
  return { x: a * x + c * y + e, y: b * x + d * y + f }
}

// ── On the screen ─────────────────────────────────────────────────
// `turn` is how far a layer is turned on the screen, `width` and `height` are
// its size before that.

/** CSS that turns a layer and keeps its top left corner in place. */
export function turnedStyle(turn: Turn, width: number, height: number) {
  const moved = { 0: [0, 0], 90: [height, 0], 180: [width, height], 270: [0, width] }[turn]
  return {
    transformOrigin: '0 0',
    transform: `translate(${moved[0]}px, ${moved[1]}px) rotate(${turn}deg)`,
  }
}

/** A distance on the screen as a distance in the turned layer. */
export function distanceInLayer(dx: number, dy: number, turn: Turn): { dx: number; dy: number } {
  switch (turn) {
    case 90: return { dx: dy, dy: -dx }
    case 180: return { dx: -dx, dy: -dy }
    case 270: return { dx: -dy, dy: dx }
    default: return { dx, dy }
  }
}

/** A point from the top left of the turned layer on the screen, in the layer. */
export function pointInLayer(
  x: number, y: number, turn: Turn, width: number, height: number,
): { x: number; y: number } {
  switch (turn) {
    case 90: return { x: y, y: height - x }
    case 180: return { x: width - x, y: height - y }
    case 270: return { x: width - y, y: x }
    default: return { x, y }
  }
}

/** The other way round: a box in the layer as it is on the screen. */
export function boxOnScreen(box: Box, turn: Turn, width: number, height: number): Box {
  const { x, y, width: w, height: h } = box
  switch (turn) {
    case 90: return { x: height - y - h, y: x, width: h, height: w }
    case 180: return { x: width - x - w, y: height - y - h, width: w, height: h }
    case 270: return { x: y, y: width - x - w, width: h, height: w }
    default: return { ...box }
  }
}

// Auto-detect form-field candidates on a flat PDF.
//
// Heuristic pipeline, no OpenCV dependency:
//
//   1. Rasterize each page at 150dpi via pdfjs (reusing the app's
//      existing pdfjs worker — no extra bundle).
//   2. Binarize to dark/light (gray < 150 = dark).
//   3. Run a row-scan: find horizontal runs of ≥40 consecutive dark
//      pixels with ≥2px of whitespace above and below — classic "fill
//      in your name" underline.
//   4. Look at every shape that stands on its own and keep the ones that
//      are tick boxes, see findTickBoxes.
//
// Output maps pixel coordinates back to PDF user-space for direct
// feeding into FormFieldSpec[]. Confidence field lets the UI sort
// and filter weak hits.

import type { FormFieldSpec } from './pdfForms'
import { PAGE_CANVAS } from './pageCanvas'

export interface DetectedField {
  spec: Omit<FormFieldSpec, 'name'>
  confidence: number
  /** Rendered-page pixel bbox — for UI preview overlays. */
  pxBbox: { x: number; y: number; w: number; h: number }
  /** "underline" | "checkbox" — helps the UI show icons. */
  detectedAs: 'underline' | 'checkbox'
}

export async function detectFieldsOnFlatPdf(
  pdfBytes: Uint8Array,
  pageIndex: number,
  dpi = 150,
): Promise<DetectedField[]> {
  const pdfjsLib = await import('pdfjs-dist')
  const doc = await pdfjsLib.getDocument({ data: pdfBytes.slice() }).promise
  try {
    const page = await doc.getPage(pageIndex + 1)
    const scale = dpi / 72
    const viewport = page.getViewport({ scale })
    const W = Math.floor(viewport.width)
    const H = Math.floor(viewport.height)
    const canvas = new OffscreenCanvas(W, H)
    const ctx = canvas.getContext('2d', PAGE_CANVAS)!
    ctx.fillStyle = '#fff'
    ctx.fillRect(0, 0, W, H)
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    await page.render({ canvasContext: ctx as any, viewport }).promise
    const pageSize = page.getViewport({ scale: 1 })
    page.cleanup()

    // Binarize
    const img = ctx.getImageData(0, 0, W, H).data
    const dark = new Uint8Array(W * H)
    for (let i = 0, j = 0; i < img.length; i += 4, j++) {
      const g = (img[i] + img[i + 1] + img[i + 2]) / 3
      dark[j] = g < 150 ? 1 : 0
    }

    const out: DetectedField[] = []

    // --- Underline scan: horizontal runs with whitespace above/below.
    // For each y, find maximal runs of dark; keep if width ≥ 40px and
    // the 2 rows above + 2 below are majority-light.
    const MIN_W = 40
    const MAX_H_FOR_UNDERLINE = 3  // must be a thin line
    for (let y = 2; y < H - 2; y++) {
      let runStart = -1
      for (let x = 0; x <= W; x++) {
        const d = x < W ? dark[y * W + x] : 0
        if (d === 1 && runStart < 0) runStart = x
        if (d === 0 && runStart >= 0) {
          const runLen = x - runStart
          if (runLen >= MIN_W) {
            // Check that this is a THIN line — rows y-1 and y+1 should be
            // mostly dark too (line is 1-3px tall); rows y-3 and y+3
            // should be mostly light (no dense text below).
            let thickness = 1
            for (let dy = 1; dy <= MAX_H_FOR_UNDERLINE; dy++) {
              let coveredBelow = 0
              for (let xx = runStart; xx < x; xx++) if (dark[(y + dy) * W + xx] === 1) coveredBelow++
              if (coveredBelow / runLen >= 0.6) thickness++
              else break
            }
            if (thickness <= MAX_H_FOR_UNDERLINE) {
              // Whitespace check
              let aboveDark = 0, belowDark = 0
              let immediateAboveDark = 0
              for (let xx = runStart; xx < x; xx++) {
                if (y - 5 >= 0 && dark[(y - 5) * W + xx] === 1) aboveDark++
                if (y + thickness + 4 < H && dark[(y + thickness + 4) * W + xx] === 1) belowDark++
                // Row immediately above the underline (gap between
                // label text and line) is the strongest signal that
                // we're looking at a true underline vs. the bottom
                // edge of a thick filled block (e.g., redaction bar)
                // [V2 P0 #2].
                if (y - 1 >= 0 && dark[(y - 1) * W + xx] === 1) immediateAboveDark++
              }
              const aboveFrac = aboveDark / runLen
              const belowFrac = belowDark / runLen
              const immediateAboveFrac = immediateAboveDark / runLen
              // Above can be text (header label), below MUST be white-ish,
              // and the row immediately above must NOT be ≥70% dark — a
              // mostly-dark row right above the line means this is the
              // bottom edge of a filled block, not a standalone underline.
              if (belowFrac < 0.2 && immediateAboveFrac < 0.7) {
                const confidence = Math.min(1, (1 - belowFrac) * Math.min(1, runLen / 150))
                const pxBbox = { x: runStart, y: y - 16, w: runLen, h: 16 + thickness }
                out.push({
                  spec: {
                    kind: 'text',
                    page: pageIndex,
                    rect: pxToUserSpace(pxBbox, W, H, pageSize.width, pageSize.height),
                  },
                  confidence,
                  pxBbox,
                  detectedAs: 'underline',
                })
                // Skip forward so we don't re-emit from the same run
                // continuing pixel-by-pixel.
                y += 1
              }
            }
          }
          runStart = -1
        }
      }
    }

    for (const box of findTickBoxes(dark, W, H, scale)) {
      const { ticked, ...pxBbox } = box
      out.push({
        spec: {
          kind: 'checkbox',
          page: pageIndex,
          rect: pxToUserSpace(pxBbox, W, H, pageSize.width, pageSize.height),
          defaultValue: ticked,
        },
        confidence: ticked ? 0.6 : 0.9,
        pxBbox,
        detectedAs: 'checkbox',
      })
    }

    return out
  } finally {
    doc.destroy()
  }
}

/** Finds tick boxes in a page of dark (1) and light (0) pixels, `scale` pixels
 *  to a point. A tick box is a shape of its own, about as wide as it is high,
 *  with four straight sides. A letter is round or open on one of them, and the
 *  lines of a table hang together, so they make one large shape. */
export function findTickBoxes(
  dark: Uint8Array,
  W: number,
  H: number,
  scale: number,
): Array<{ x: number; y: number; w: number; h: number; ticked: boolean }> {
  const least = 6 * scale
  const most = 18 * scale
  const found: Array<{ x: number; y: number; w: number; h: number; ticked: boolean }> = []
  const seen = new Uint8Array(W * H)
  const todo: number[] = []
  const share = (x: number, y: number, w: number, h: number): number => {
    let count = 0
    for (let row = y; row < y + h; row++) for (let col = x; col < x + w; col++) count += dark[row * W + col]
    return count / (w * h)
  }
  for (let start = 0; start < dark.length; start++) {
    if (!dark[start] || seen[start]) continue
    let [left, right, top, bottom] = [W, 0, H, 0]
    seen[start] = 1
    todo.push(start)
    while (todo.length > 0) {
      const at = todo.pop() as number
      const x = at % W
      const y = (at - x) / W
      if (x < left) left = x
      if (x > right) right = x
      if (y < top) top = y
      if (y > bottom) bottom = y
      for (let row = Math.max(0, y - 1); row <= Math.min(H - 1, y + 1); row++) {
        for (let col = Math.max(0, x - 1); col <= Math.min(W - 1, x + 1); col++) {
          const next = row * W + col
          if (dark[next] && !seen[next]) { seen[next] = 1; todo.push(next) }
        }
      }
    }
    const w = right - left + 1
    const h = bottom - top + 1
    if (Math.min(w, h) < least || Math.max(w, h) > most || Math.abs(w - h) > Math.max(2, w * 0.15)) continue
    const sides = [share(left, top, w, 1), share(left, bottom, w, 1), share(left, top, 1, h), share(right, top, 1, h)]
    if (Math.min(...sides) < 0.7) continue
    const edge = Math.ceil(w * 0.25)
    const inside = share(left + edge, top + edge, w - 2 * edge, h - 2 * edge)
    if (inside > 0.7) continue // a solid block
    found.push({ x: left, y: top, w, h, ticked: inside > 0.08 })
  }
  return found
}

function pxToUserSpace(
  px: { x: number; y: number; w: number; h: number },
  W: number, H: number,
  userW: number, userH: number,
): { x: number; y: number; width: number; height: number } {
  const sx = userW / W
  const sy = userH / H
  // PDF user-space y grows UP; pixel y grows DOWN. Input px.y is the
  // TOP of the pixel bbox; convert to the BOTTOM-LEFT y in user-space.
  return {
    x: px.x * sx,
    y: (H - px.y - px.h) * sy,
    width: px.w * sx,
    height: px.h * sy,
  }
}

/** Assign unique names to detected fields based on their position so
 *  the caller can pass them through addFormFields. Names default to
 *  "text_1", "check_1" etc., preserving order. */
export function namedFromDetection(detected: DetectedField[]): FormFieldSpec[] {
  let textN = 1, checkN = 1
  return detected.map((d) => {
    const name = d.detectedAs === 'underline' ? `text_${textN++}` : `check_${checkN++}`
    return { ...d.spec, name } as FormFieldSpec
  })
}

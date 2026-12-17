#!/usr/bin/env node
// Checks that text boxes are measured right on pages that are turned, cropped or
// hold text lying on its side, and that new text lands where the old was. The
// files are made up on the spot.
//   node scripts/test-turned-pages.mjs
import esbuild from 'esbuild'
import { mkdirSync, mkdtempSync, rmSync } from 'node:fs'
import path from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import {
  PDFDocument, StandardFonts, concatTransformationMatrix, degrees, popGraphicsState, pushGraphicsState, rgb,
} from 'pdf-lib'

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
mkdirSync(path.join(ROOT, 'node_modules/.cache'), { recursive: true })
const tmp = mkdtempSync(path.join(ROOT, 'node_modules/.cache/os-test-'))
globalThis.localStorage ??= { getItem: () => null, setItem() {}, removeItem() {} }
Promise.withResolvers ??= function () {
  let resolve, reject
  const promise = new this((a, b) => { resolve = a; reject = b })
  return { promise, resolve, reject }
}
const pdfjs = await import('pdfjs-dist/legacy/build/pdf.mjs')

const outfile = path.join(tmp, 'turned.mjs')
await esbuild.build({
  stdin: {
    contents: `
      export * from './services/pdfPageView'
      export * from './services/pdfParagraphs'
      export { applyParagraphEditsToBytes } from './services/pdfParagraphEdits'
      export { stripBoxFor } from './services/pdfEngineBake'
      export { itemIntersectsRegion, textItemsOf } from './services/pdfRedact'
    `,
    resolveDir: path.join(ROOT, 'src'), loader: 'ts',
  },
  outfile, bundle: true, format: 'esm', platform: 'node', target: 'node20',
  packages: 'external', logLevel: 'error',
})
const app = await import(pathToFileURL(outfile).href)

let failed = 0
function check(name, ok, note = '') {
  if (!ok) failed++
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${ok ? '' : `  ${JSON.stringify(note)}`}`)
}
const near = (a, b, by = 1.5) => Math.abs(a - b) <= by
const open = (bytes) => pdfjs.getDocument({ data: bytes.slice(), verbosity: 0 }).promise

/** A page turned `rotate` by the file, with text that is upright when it is turned `turn`. */
async function makePage(rotate, turn, cropped, draw) {
  const doc = await PDFDocument.create()
  const page = doc.addPage([612, 792])
  page.setRotation(degrees(rotate))
  if (cropped) page.setCropBox(10, 20, 560, 720)
  const opened = await open(await doc.save())
  const view = (await opened.getPage(1)).getViewport({ scale: 1, rotation: turn })
  await opened.destroy()
  const again = await PDFDocument.load(await doc.save())
  const target = again.getPage(0)
  target.pushOperators(pushGraphicsState(), concatTransformationMatrix(...app.matrixFromView(view)))
  await draw(target, again, view)
  target.pushOperators(popGraphicsState())
  return { bytes: await again.save({ useObjectStreams: false }), view }
}

const TEXT = 'Delivery note'
async function drawNote(page, doc) {
  const font = await doc.embedFont(StandardFonts.Helvetica)
  page.drawText(TEXT, { x: 72, y: 400, size: 16, font, color: rgb(0.8, 0, 0) })
  const width = font.widthOfTextAtSize(TEXT, 16)
  page.drawLine({ start: { x: 72, y: 398 }, end: { x: 72 + width, y: 398 }, thickness: 1, color: rgb(0.8, 0, 0) })
  page.drawText('Second paragraph', { x: 72, y: 250, size: 12, font })
}

for (const rotate of [0, 90, 180, 270]) {
  for (const turn of [0, 90, 180, 270]) {
    for (const cropped of [false, true]) {
      const { bytes, view } = await makePage(rotate, turn, cropped, drawNote)
      const name = `page turned ${rotate}, text upright at ${turn}${cropped ? ', cropped' : ''}`
      const doc = await open(bytes)
      const found = await app.clusterParagraphs(doc, 0)
      const note = found.paragraphs.find((p) => p.originalText === TEXT)
      const top = view.height - 400 - 16
      check(`${name}: the box is around the text`,
        found.view.rotation === turn && note && near(note.bbox.x, 72) && near(note.bbox.y, top, 4) &&
        near(note.bbox.width, 94, 4) && note.bbox.height < 24, { box: note?.bbox, top })
      if (!note) continue
      const colors = await app.getParagraphTextColorsFromStream(bytes, 0, found.paragraphs, found.view)
      check(`${name}: its color is found`, colors.get(note.id) === '#cc0000', [...colors])
      const runs = await app.getParagraphStyledRunsFromStream(bytes, 0, found.paragraphs, found.view, found.items)
      check(`${name}: its underline is found`, runs.get(note.id)?.every((run) => run.underline) === true, [...runs])

      // The way that is used when the engine cannot save.
      const edit = {
        paragraphId: note.id, bbox: note.bbox, originalText: TEXT, newText: 'Invoice note', fontSize: 16,
        color: '#000000', backgroundColor: '#ffffff', fontFamily: 'Helvetica',
      }
      const saved = await app.applyParagraphEditsToBytes(bytes, 0, [edit], { view: found.view, forceStandardFonts: true })
      const after = await open(saved)
      const now = await app.clusterParagraphs(after, 0)
      const changed = now.paragraphs.find((p) => p.originalText === 'Invoice note')
      check(`${name}: new text lands where the old was`,
        changed && near(changed.bbox.x, note.bbox.x, 2) && near(changed.bbox.y, note.bbox.y, 5) &&
        !now.paragraphs.some((p) => p.originalText.includes('Delivery')) &&
        now.paragraphs.some((p) => p.originalText === 'Second paragraph'),
        now.paragraphs.map((p) => [p.originalText, p.bbox]))
      await after.destroy()
      const strip = app.stripBoxFor(0, edit, new Map([[0, found.view]]))
      check(`${name}: the engine is told how the box was measured`, strip.rotation === turn, strip)
      await doc.destroy()
    }
  }
}

// ── Which text is under a redaction box ─────────────────────────────
{
  const words = ['First ', 'SECRET', ' last']
  for (const turn of [0, 90, 180, 270]) {
    let boxes
    const { bytes, view } = await makePage(0, turn, false, async (page, doc) => {
      const font = await doc.embedFont(StandardFonts.Helvetica)
      page.drawText('Line above', { x: 72, y: 420, size: 14, font })
      let x = 72
      boxes = words.map((word) => {
        page.drawText(word, { x, y: 400, size: 14, font })
        const width = font.widthOfTextAtSize(word, 14)
        x += width
        return { x: x - width, width }
      })
    })
    const doc = await open(bytes)
    const items = app.textItemsOf(await (await doc.getPage(1)).getTextContent())
    const top = view.height - 400
    const [x0, y0, x1, y1] = app.boxToPdfRect({ x: boxes[1].x - 1, y: top - 12, width: boxes[1].width + 2, height: 15 }, view)
    const box = { x: x0, y: y0, width: x1 - x0, height: y1 - y0 }
    const under = items.filter((item) => item.str.trim() && app.itemIntersectsRegion(item, box)).map((item) => item.str)
    check(`text turned ${turn}: only the covered word is under the box`, under.join('|') === 'SECRET', under)
    await doc.destroy()
  }
}

// ── Two directions on one page ──────────────────────────────────────
{
  const { bytes } = await makePage(0, 0, false, async (page, doc) => {
    const font = await doc.embedFont(StandardFonts.Helvetica)
    page.drawText('Upright', { x: 72, y: 400, size: 12, font })
    page.drawText('A much longer text along the side', { x: 40, y: 100, size: 12, font, rotate: degrees(90) })
  })
  const doc = await open(bytes)
  const { paragraphs, view } = await app.clusterParagraphs(doc, 0)
  check('text as the page is shown wins, text along the side gets no box',
    view.rotation === 0 && paragraphs.length === 1 && paragraphs[0].originalText === 'Upright',
    paragraphs.map((p) => p.originalText))
  await doc.destroy()
}

// ── On the screen ───────────────────────────────────────────────────
{
  const [width, height] = [300, 500]
  const box = { x: 20, y: 60, width: 100, height: 30 }
  for (const turn of [0, 90, 180, 270]) {
    const shown = app.boxOnScreen(box, turn, width, height)
    const corners = [[shown.x, shown.y], [shown.x + shown.width, shown.y + shown.height]]
      .map(([x, y]) => app.pointInLayer(x, y, turn, width, height))
    const back = {
      x: Math.min(corners[0].x, corners[1].x), y: Math.min(corners[0].y, corners[1].y),
      width: Math.abs(corners[1].x - corners[0].x), height: Math.abs(corners[1].y - corners[0].y),
    }
    check(`turned ${turn} on the screen: a box goes there and back`, JSON.stringify(back) === JSON.stringify(box), back)
    // What the browser does with the same numbers.
    const [, mx, my] = /translate\(([\d.-]+)px, ([\d.-]+)px\)/.exec(app.turnedStyle(turn, width, height).transform).map(Number)
    const angle = (turn * Math.PI) / 180
    const px = mx + box.x * Math.cos(angle) - box.y * Math.sin(angle)
    const py = my + box.x * Math.sin(angle) + box.y * Math.cos(angle)
    const inside = px >= shown.x - 0.01 && px <= shown.x + shown.width + 0.01 && py >= shown.y - 0.01 && py <= shown.y + shown.height + 0.01
    check(`turned ${turn} on the screen: the browser puts it there too`, inside, { px, py, shown })
    const moved = app.distanceInLayer(10, 4, turn)
    const a = app.pointInLayer(50, 70, turn, width, height)
    const b = app.pointInLayer(60, 74, turn, width, height)
    check(`turned ${turn} on the screen: dragging follows the mouse`, near(b.x - a.x, moved.dx, 0.01) && near(b.y - a.y, moved.dy, 0.01), moved)
  }
}

rmSync(tmp, { recursive: true, force: true })
console.log(failed ? `\n${failed} failed` : '\nAll passed')
process.exit(failed ? 1 : 0)

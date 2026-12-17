#!/usr/bin/env node
// Checks that words which look different from the rest of their paragraph are
// found and keep their look: bold, italic, underlined. Also which font the
// screen shows, and which page is open after scrolling. The files are made up
// on the spot.
//   node scripts/test-text-styles.mjs
import esbuild from 'esbuild'
import { mkdirSync, mkdtempSync, rmSync } from 'node:fs'
import path from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import {
  PDFDocument, StandardFonts, fill, popGraphicsState, pushGraphicsState, rectangle, rgb, setFillingColor,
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

const outfile = path.join(tmp, 'styles.mjs')
await esbuild.build({
  stdin: {
    contents: `
      export * from './services/pdfParagraphs'
      export * from './services/pdfParagraphEdits'
      export { growBoxForLongerText } from './services/pdfParagraphAutoGrow'
      export { screenFontFamily } from './services/screenFont'
      export { pageToOpen } from './formats/pdf/scrollPage'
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
/** "The <b>big</b> <u>red</u> dog" */
const marked = (runs) => (runs ?? []).map((run) => {
  const tags = [run.bold && 'b', run.italic && 'i', run.underline && 'u'].filter(Boolean)
  return tags.reduce((text, tag) => `<${tag}>${text}</${tag}>`, run.text)
}).join('')

// ── Reading a page ──────────────────────────────────────────────────

/** A page with one line of words, each in its own font. `draw` adds to it. */
async function readLine(words, draw = () => {}) {
  const doc = await PDFDocument.create()
  const page = doc.addPage([612, 792])
  const spots = []
  let x = 72
  for (const [text, font = 'Helvetica'] of words) {
    const embedded = await doc.embedFont(StandardFonts[font])
    page.drawText(text, { x, y: 600, size: 12, font: embedded })
    const width = embedded.widthOfTextAtSize(text, 12)
    spots.push({ x, width })
    x += width
  }
  draw(page, spots)
  const bytes = await doc.save({ useObjectStreams: false })
  const opened = await pdfjs.getDocument({ data: bytes.slice(), verbosity: 0 }).promise
  const found = await app.clusterParagraphs(opened, 0)
  const lined = await app.getParagraphStyledRunsFromStream(bytes, 0, found.paragraphs, found.view, found.items)
  await opened.destroy()
  const [paragraph] = found.paragraphs
  return marked(lined.get(paragraph.id) ?? paragraph.runs)
}
const box = (page, x, width, color = rgb(0, 0, 0), y = 598, height = 0.8) => page.pushOperators(
  pushGraphicsState(), setFillingColor(color), rectangle(x, y, width, height), fill(), popGraphicsState())

{
  const bold = await readLine([['Bring the '], ['signed', 'HelveticaBold'], [' form to '], ['Robin', 'HelveticaOblique'], [' today']])
  check('a bold and an italic word are found', bold === 'Bring the <b>signed </b>form to <i>Robin </i>today', bold)
  const plain = await readLine([['Nothing special '], ['in this line']])
  check('a plain line has no pieces', plain === '', plain)

  const words = [['Bring the '], ['signed form'], [' today']]
  const line = await readLine(words, (page, [, at]) =>
    page.drawLine({ start: { x: at.x, y: 598.5 }, end: { x: at.x + at.width, y: 598.5 }, thickness: 0.8 }))
  check('words with a drawn line under them are underlined', line === 'Bring the <u>signed form</u> today', line)
  const flat = await readLine(words, (page, [, at]) => box(page, at.x, at.width))
  check('so are words with a flat box under them, as browsers draw it', flat === 'Bring the <u>signed form</u> today', flat)
  const rule = await readLine(words, (page) => box(page, 40, 520))
  check('a rule across the page is not an underline', rule === '', rule)
  const white = await readLine(words, (page, [, at]) => box(page, at.x, at.width, rgb(1, 1, 1)))
  check('a white box is not an underline', white === '', white)
  const mixed = await readLine([['Bring the '], ['signed', 'HelveticaBold'], [' form']], (page, [, at]) => box(page, at.x, at.width))
  check('a word can be bold and underlined', mixed === 'Bring the <u><b>signed</b></u><b> </b>form', mixed)
  const hidden = await readLine(words, (page, [, at]) => {
    box(page, at.x, at.width)
    box(page, at.x - 1, at.width + 2, rgb(1, 1, 1), 596, 4)
  })
  check('an underline that was painted over is gone', hidden === '', hidden)
}

// ── Bold and italic in font names ───────────────────────────────────
{
  const style = (name) => {
    const { bold, italic } = app.styleOfFontName(name)
    return `${bold ? 'b' : ''}${italic ? 'i' : ''}`
  }
  const names = {
    'ABCDEF+Arial-BoldMT': 'b', 'Georgia-BoldItalic': 'bi', 'Calibri': '', 'CMBX10': 'b', 'CMTI10': 'i', 'CMR10': '',
    'NimbusRomNo9L-Medi': 'b', 'NimbusRomNo9L-ReguItal': 'i', 'NimbusRomNo9L-MediItal': 'bi', 'Medium-Regular': '',
  }
  for (const [name, expected] of Object.entries(names)) {
    check(`${name} is ${{ b: 'bold', i: 'italic', bi: 'bold and italic', '': 'plain' }[expected]}`, style(name) === expected, style(name))
  }
}

// ── When a change has to be drawn again ─────────────────────────────

const source = [
  { text: 'Bring the ' }, { text: 'signed form', bold: true }, { text: ' to Robin' },
]
const text = (runs) => runs.map((run) => run.text).join('')
const look = { bold: false, italic: false, underline: false, strikethrough: false, color: '#000000', fontSize: 12 }
const full = (runs) => runs.map((run) => ({ ...look, ...run }))
const edit = (runs, extra = {}) => ({
  paragraphId: 'p', originalText: text(source), newText: text(runs), sourceRuns: full(source), runs,
  bbox: { x: 72, y: 72, width: 200, height: 14 }, ...look, ...extra,
})
const withWord = (index, changed) => source.map((run, i) => (i === index ? { ...run, ...changed } : run))
{
  const needs = (runs, extra) => app.runsNeedOverlay(edit(runs, extra))
  check('a longer plain word is written in place', !needs(withWord(2, { text: ' to Robin Smith' })))
  check('so is a longer bold word', !needs(withWord(1, { text: 'signed blue form' })))
  check('a plain word typed between bold ones is drawn',
    needs([source[0], { text: 'signed ', bold: true }, { text: 'blue ' }, { text: 'form', bold: true }, source[2]]))
  check('bold taken off a word is drawn', needs(withWord(1, { bold: false })))
  check('bold put on a word is drawn', needs(withWord(2, { bold: true })))
  check('moving it without other changes is not a new look', !needs(source, { positionDelta: { dx: 0, dy: 50 } }))
  const lined = full(withWord(1, { underline: true }))
  check('an underline taken off is drawn', app.runsNeedOverlay({ ...edit(source), sourceRuns: lined }))
  check('an underline moves with its text', app.runsNeedOverlay(
    { ...edit(withWord(1, { underline: true }), { positionDelta: { dx: 0, dy: 50 } }), sourceRuns: lined }))
}

// ── Replacing text ──────────────────────────────────────────────────
{
  const all = text(source)
  const replaced = (from, to) => marked(app.replaceInRuns(source, [{ start: all.indexOf(from), end: all.indexOf(from) + from.length, text: to }]))
  check('a replaced bold word stays bold', replaced('form', 'paper') === 'Bring the <b>signed paper</b> to Robin', replaced('form', 'paper'))
  check('a replaced plain word stays plain', replaced('Robin', 'Kim') === 'Bring the <b>signed form</b> to Kim', replaced('Robin', 'Kim'))
  check('text over two looks takes the first', replaced('the signed', 'a') === 'Bring a<b> form</b> to Robin', replaced('the signed', 'a'))
}

// ── How a paragraph looks in the file ───────────────────────────────
{
  const lines = (step) => [0, 1, 2].map((i) => ({ y: 100 + i * step, fontSize: 10, text: 'x', itemIndices: [], x: 72, width: 100 }))
  const para = { ...look, fontSize: 10, runs: source, lines: lines(14) }
  check('its line spacing is kept', app.sourceLookOf(para).sourceLineHeight === 1.4, app.sourceLookOf(para))
  check('its words are kept', marked(app.sourceLookOf(para).sourceRuns) === marked(source))
  check('a new text box has nothing to keep', Object.keys(app.sourceLookOf({ ...para, isNewTextBox: true })).length === 0)

  const whole = (runs) => app.styleOfWholeText({ bold: false, runs }).bold
  check('B is on when all words are bold', whole([{ text: 'a', bold: true }, { text: ' ' }, { text: 'b', bold: true }]))
  check('and off when one is not', !whole(source))
}

// ── Room for longer text ────────────────────────────────────────────
{
  const base = { x: 72, y: 72, width: 60, height: 14 }
  const para = { ...look, bbox: base, originalText: 'Short', fontFamily: 'Helvetica', lines: [] }
  const grown = (bold) => app.growBoxForLongerText(para, {
    ...look, paragraphId: 'p', originalText: 'Short', bbox: base, fontFamily: 'Helvetica',
    newText: 'Short and much longer words', runs: [{ text: 'Short ' }, { text: 'and much longer words', bold }],
  }, { width: 612, height: 792 }).bbox.width
  check('bold words get at least the room of plain ones', grown(true) >= grown(false) && grown(false) > 60, [grown(false), grown(true)])
}

// ── The font on the screen ──────────────────────────────────────────
{
  const first = (stack, name) => app.screenFontFamily(stack).includes(`"${name}"`)
  check('ArialMT is shown in Arial', first('ArialMT, sans-serif', 'Arial'))
  check('TimesNewRomanPS-BoldMT is shown in Times New Roman', first("'TimesNewRomanPS-BoldMT', serif", 'Times New Roman'))
  check('SegoeUI is shown in Segoe UI', first('ABCDEF+SegoeUI', 'Segoe UI'))
  check('the fallbacks stay', app.screenFontFamily('ArialMT, Helvetica, sans-serif').endsWith(', Helvetica, sans-serif'))
  check('a generic name stays as it is', app.screenFontFamily('sans-serif') === 'sans-serif')
}

// ── Which lines belong together ─────────────────────────────────────
{
  /** Draws lines of [text, font] pieces and gives back the text of each box. */
  async function boxes(lines) {
    const doc = await PDFDocument.create()
    const page = doc.addPage([612, 792])
    const fonts = {}
    let y = 700
    for (const line of lines) {
      let x = 72
      for (const [text, font = 'Helvetica', size = 12] of line) {
        const embedded = (fonts[font] ??= await doc.embedFont(StandardFonts[font]))
        page.drawText(text, { x, y, size, font: embedded })
        x += embedded.widthOfTextAtSize(text, size)
      }
      y -= 14
    }
    const opened = await pdfjs.getDocument({ data: await doc.save({ useObjectStreams: false }), verbosity: 0 }).promise
    const found = await app.clusterParagraphs(opened, 0)
    await opened.destroy()
    return found.paragraphs.map((p) => p.originalText)
  }
  const long = 'The committee met on Tuesday evening to go over the plan and '
  const next = 'went on until everyone had spoken about the part that mattered.'
  const same = (name, got, want) => check(name, JSON.stringify(got.map((t) => t.split('\n').length)) === JSON.stringify(want), got)
  same('a bold word at the end of a line does not end the paragraph', await boxes([[[long], ['agreed', 'HelveticaBold']], [[next]]]), [2])
  same('a bold heading stays apart from the text under it', await boxes([[['What the committee decided', 'HelveticaBold']], [[long]], [[next]]]), [1, 2])
  same('a bold line stays apart from a list under it', await boxes([[[long], ['agreed', 'HelveticaBold']], [['\u2022 the first point, which says a little about the plan for spring']]]), [1, 1])
  same('lines of "Name: value" stay apart', await boxes([[[long], ['agreed', 'HelveticaBold']], [['Meeting room: the large hall on the second floor of the building']]]), [1, 1])
}

// ── Which page is open ──────────────────────────────────────────────
{
  const page = (index, shown) => ({ index, shown })
  check('the page with the most of it on screen is opened', app.pageToOpen([page(0, 100), page(1, 500)], 0) === 1)
  check('the open page stays open when none shows more', app.pageToOpen([page(3, 300), page(4, 300)], 4) === 4)
  check('a page that left the screen does not stay open', app.pageToOpen([page(5, 20), page(6, 10)], 2) === 5)
  check('with nothing on screen nothing changes', app.pageToOpen([], 2) === 2)
}

rmSync(tmp, { recursive: true, force: true })
console.log(failed ? `\n${failed} failed` : '\nAll passed')
process.exit(failed ? 1 : 0)

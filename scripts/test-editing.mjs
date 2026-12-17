#!/usr/bin/env node
// Checks for the parts of editing that can lose work: what a save does with
// changes made while it runs, whose undo Ctrl+Z is, and text that gets longer
// than its box. Also who gets the mouse over a form field, and which built-in
// font stands in for another. Nothing here needs a PDF file.
//   node scripts/test-editing.mjs
import esbuild from 'esbuild'
import { mkdirSync, mkdtempSync, rmSync } from 'node:fs'
import path from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
mkdirSync(path.join(ROOT, 'node_modules/.cache'), { recursive: true })
const tmp = mkdtempSync(path.join(ROOT, 'node_modules/.cache/os-test-'))
globalThis.localStorage ??= { getItem: () => null, setItem() {}, removeItem() {} }
// pdf.js needs this one, and Node only has it from version 22.
Promise.withResolvers ??= function () {
  let resolve, reject
  const promise = new this((a, b) => { resolve = a; reject = b })
  return { promise, resolve, reject }
}

const outfile = path.join(tmp, 'editing.mjs')
await esbuild.build({
  stdin: {
    contents: `
      export * from './formats/pdf/saveCommit'
      export * from './services/pdfParagraphAutoGrow'
      export { buildBodyReplaceEditsFromParagraphs } from './services/pdfFindReplaceBody'
      export { useFormatStore } from './stores/formatStore'
      export { useHistoryStore } from './stores/historyStore'
      export { useTabStore } from './stores/tabStore'
      export { undo, redo } from './lib/undo-redo'
      export { fieldIsOnTop } from './formats/pdf/formFieldStacking'
      export * from './services/pdfFontResolution'
      export { expandParagraphEditMaskForDecorations } from './services/pdfParagraphEdits'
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
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${ok ? '' : `  ${note}`}`)
}

// ── Saving while the document changes ───────────────────────────────

const edit = (newText, extra = {}) => ({
  paragraphId: 'p1', originalText: 'Hello', newText, fontSize: 12,
  bbox: { x: 72, y: 72, width: 60, height: 12 }, ...extra,
})
const page = (edits) => ({ pageIndex: 0, rotation: 0, deleted: false, fabricJSON: null, formValues: null, ...(edits ? { _paragraphEdits: edits } : {}) })
const doc = (edits, extra = {}) => ({ pdfBytes: new Uint8Array([1, 2, 3]), pageCount: 1, pages: [page(edits)], ...extra })
const read = (id) => app.useFormatStore.getState().data[id]
const change = (id, fn) => app.useFormatStore.getState().updateFormatState(id, fn)

const savedBytes = new Uint8Array([9, 9])
const swap = (prev) => ({ ...prev, pdfBytes: savedBytes, pages: [page()] })
const options = { mayWait: true, unswapped: (prev) => ({ ...prev, _lastSaveReport: 'report' }) }
function open(id, state) {
  app.useFormatStore.getState().setFormatState(id, state)
  return read(id)
}

{
  const snapshot = open('a', doc([edit('Hello you')]))
  const outcome = app.settleSave('a', snapshot, swap, options)
  check('a finished save replaces the document', outcome === 'swapped' && read('a').pdfBytes === savedBytes && !read('a').pages[0]._paragraphEdits)
  check('and the tab counts as saved', app.completeSave('a') === true)
}
{
  const snapshot = open('b', doc([edit('Hello you')]))
  change('b', (prev) => ({ ...prev, pages: [page([edit('Hello you and me')])] }))
  const outcome = app.settleSave('b', snapshot, swap, options)
  const kept = read('b').pages[0]._paragraphEdits
  check('text typed during a save stays', outcome === 'changed' && kept?.[0].newText === 'Hello you and me')
  check('it still belongs to the page it was typed on', read('b').pdfBytes === snapshot.pdfBytes)
  check('and the tab stays unsaved', app.completeSave('b') === false)
  check('the save report is kept', read('b')._lastSaveReport === 'report')
}
{
  const snapshot = open('c', doc([edit('Hello you')]))
  app.settleSave('c', snapshot, swap, options)
  change('c', (prev) => ({ ...prev, pages: [page([edit('Hello again', { originalText: 'Hello you' })])] }))
  check('text typed while the file is written keeps the tab unsaved', app.completeSave('c') === false)
}
{
  const snapshot = open('d', doc([edit('Hello you')]))
  change('d', (prev) => ({ ...prev, pages: [{ ...prev.pages[0], _livePreviewParagraphEdits: [edit('x')], _savePreviewParagraphEdits: [] }] }))
  check('display-only changes do not count', app.settleSave('d', snapshot, swap, options) === 'swapped')
}
{
  const a = doc([edit('x'), { ...edit('y'), paragraphId: 'p2' }])
  const reordered = { ...a, pages: [{ _paragraphEdits: a.pages[0]._paragraphEdits, formValues: null, fabricJSON: null, deleted: false, rotation: 0, pageIndex: 0 }] }
  check('the order of fields does not matter', !app.documentChanged(a, reordered))
  check('a rotated page counts as a change', app.documentChanged(a, { ...a, pages: [{ ...a.pages[0], rotation: 90 }] }))
  check('a new password counts as a change', app.documentChanged(a, { ...a, encryption: { userPassword: 'made up', ownerPassword: '' } }))
}

// ── Undo ────────────────────────────────────────────────────────────

{
  const tabs = app.useTabStore.getState()
  app.useHistoryStore.getState().clear()
  const one = tabs.openTab('C:/made-up/one.pdf', 'one.pdf', 'pdf')
  const two = tabs.openTab('C:/made-up/two.pdf', 'two.pdf', 'pdf')
  open(one, doc())
  open(two, doc())
  change(one, (prev) => ({ ...prev, pages: [page([edit('one')])] }))
  change(two, (prev) => ({ ...prev, pages: [page([edit('two')])] }))
  app.useTabStore.getState().setActiveTab(one)
  app.undo()
  check('undo takes back the edit in this tab', !read(one).pages[0]._paragraphEdits)
  check('and leaves the other tab alone', read(two).pages[0]._paragraphEdits?.[0].newText === 'two')
  check('nothing is left to undo here', app.undo() === false)
  change(two, (prev) => ({ ...prev, pages: [page([edit('two more')])] }))
  check('editing another tab keeps redo here', app.redo() === true && read(one).pages[0]._paragraphEdits?.[0].newText === 'one')
}
{
  const tab = app.useTabStore.getState().openTab('C:/made-up/locked.pdf', 'locked.pdf', 'pdf')
  app.useHistoryStore.getState().clear()
  open(tab, doc())
  change(tab, (prev) => ({ ...prev, _openedEncryptedSource: true, encryption: { userPassword: 'made up', ownerPassword: 'made up' } }))
  check('opening a locked file is not something to undo', app.undo() === false)
  change(tab, (prev) => ({ ...prev, pages: [page([edit('x')])] }))
  app.undo()
  check('undo keeps the password', read(tab).encryption?.userPassword === 'made up' && read(tab)._openedEncryptedSource === true)
}

// ── Text that gets longer than its box ──────────────────────────────

{
  const letter = { w: 612, h: 792 }
  const heading = {
    id: 'p1', originalText: 'Quarterly Report', fontSize: 20, fontFamily: 'sans-serif', bold: false, italic: false,
    bbox: { x: 72, y: 72, width: 150, height: 20 }, lines: [{ text: 'Quarterly Report', width: 150 }],
  }
  const longer = (newText, para = heading) => ({ ...edit(newText), originalText: para.originalText, fontSize: 20, fontFamily: para.fontFamily, bbox: para.bbox })
  const fit = (text, para = heading) => app.growBoxForLongerText(para, longer(text, para), letter)
  check('the same text keeps its box', fit('Quarterly Report').bbox === heading.bbox)
  const more = fit('Quarterly Reports')
  check('one more letter makes the box wider, not taller', more.bbox.width > 150 && more.bbox.height === 20 && !more.wrapAtWidth)
  const long = 'Quarterly Report for every office in the north, the south, the east and the west of the country'
  const wrapped = fit(long)
  check('a line too long for the page gets a taller box', wrapped.wrapAtWidth > 0 && wrapped.bbox.height > 40 && wrapped.bbox.x + wrapped.bbox.width <= 612)
  const saved = app.wrapEditsThatLeaveThePage(new Map([[0, [{ ...longer(long), wrapAtWidth: wrapped.wrapAtWidth }]]])).get(0)[0].newText
  check('it is saved on more lines with every word', saved.includes('\n') && saved.replace(/\s+/g, ' ') === long, saved)
  const centered = { ...heading, bbox: { x: 231, y: 72, width: 150, height: 20 }, layout: { align: 'center' } }
  const wider = fit('Quarterly Reports!!', centered).bbox
  check('a centered line grows to both sides', Math.abs(wider.x + wider.width / 2 - 306) < 0.01 && wider.width > 150)
  const lines = ['The first line of a paragraph that is as wide as the others', 'and the second line']
  const body = { ...heading, fontSize: 11, originalText: lines.join('\n'), bbox: { x: 72, y: 200, width: 400, height: 26 }, lines: [{ text: lines[0], width: 400 }, { text: lines[1], width: 130 }] }
  const typed = [lines[0], lines[1] + ' with many more words after it, so many that the line would leave the page on the right side of it']
  const longBody = { ...longer(typed.join('\n'), body), fontSize: 11 }
  const bodyFit = app.growBoxForLongerText(body, longBody, letter)
  const bodySaved = app.wrapAtPageEdge({ ...longBody, ...bodyFit }).newText.split('\n')
  check('a long last line of a paragraph is wrapped', bodySaved.length > 2 && bodySaved.slice(1).join(' ') === typed[1], bodySaved)
  check('the lines above it stay as they were', bodySaved[0] === lines[0])
  check('the box makes room for the extra line', bodyFit.bbox.height > 35)
  const word = 'x'.repeat(50)
  check('one very long word is split, not cut', app.wrapTextToWidth(word, 10, (t) => t.length).replace(/\n/g, '') === word)
}

// ── Replace all ─────────────────────────────────────────────────────
{
  const page = { width: 612, height: 792 }
  const line = 'Keys are next door to the hall.'
  const source = {
    id: 'p1', originalText: line, fontSize: 11, fontFamily: 'Arial', itemIndices: [],
    bbox: { x: 72, y: 100, width: 150, height: 13 }, lines: [{ text: line, width: 150 }],
  }
  const replace = (from, to, unsaved) =>
    app.buildBodyReplaceEditsFromParagraphs([source], new RegExp(from, 'gi'), to, page, unsaved)
  const [first] = replace('hall', 'community hall')
  check('a longer word gets a wider box', first.bbox.width > 150 && first.bbox.height === 13, JSON.stringify(first.bbox))
  check('the old words are still covered', first.maskBbox.width === 150)
  const typed = { ...first, newText: `${line} Ask for Robin at the hall.`, bbox: source.bbox, grownFrom: undefined, maskBbox: undefined }
  const [after] = replace('hall', 'barn', [typed])
  check('text typed before the last save is replaced too, not dropped',
    after.newText === 'Keys are next door to the barn. Ask for Robin at the barn.', after.newText)
  const [again] = replace('barn', 'shed', [after])
  check('replacing twice before a save works', again.newText === 'Keys are next door to the shed. Ask for Robin at the shed.', again.newText)
  check('the box is measured from the first one each time',
    JSON.stringify(again.grownFrom) === JSON.stringify(source.bbox), JSON.stringify(again.grownFrom))
  check('deleted text does not come back', replace('hall', 'barn', [{ ...typed, newText: '' }]).length === 0)
}

// ── Form fields under the drawing layer ─────────────────────────────
{
  const field = { x: 100, y: 100, width: 80, height: 20 }
  const onTop = (tool, drawn = [], readMode = false) => app.fieldIsOnTop(field, tool, readMode, drawn)
  check('a field can be clicked while selecting or editing text', onTop('select') && onTop('edit_text'))
  check('a field can be clicked while reading, whatever the tool', onTop('draw', [], true))
  check('drawing, highlighting and redacting start on top of a field',
    !onTop('draw') && !onTop('highlight') && !onTop('redact'))
  const over = { left: 90, top: 90, width: 20, height: 20 }
  check('something placed over a field keeps the mouse', !onTop('select', [over]))
  check('something elsewhere on the page does not', onTop('select', [{ ...over, left: 300 }]))
  check('its scale and its center count',
    !onTop('select', [{ left: 140, top: 110, width: 10, height: 10, scaleX: 2, scaleY: 2, originX: 'center', originY: 'center' }]) &&
    onTop('select', [{ left: 60, top: 110, width: 10, height: 10, originX: 'center', originY: 'center' }]))
}

// ── The box painted over an underlined paragraph ────────────────────
{
  // Two lines of 10 pt text, with neighbors one line of 12 pt away.
  const bbox = { x: 72, y: 100, width: 200, height: 24 }
  const edit = { paragraphId: 'p', bbox, sourceBbox: bbox, fontSize: 10, newText: 'x', originalText: 'x', underline: true }
  const once = app.expandParagraphEditMaskForDecorations(edit)
  const box = once.maskBbox
  const lastBaseline = bbox.y + bbox.height - 2
  check('underlining does not hide the line above', box.y >= bbox.y, JSON.stringify(box))
  check('or the line below', box.y + box.height <= lastBaseline + 12 - 7.2, JSON.stringify(box))
  check('an old underline is still covered', box.y + box.height >= lastBaseline + 3.3, JSON.stringify(box))
  check('doing it twice changes nothing',
    JSON.stringify(app.expandParagraphEditMaskForDecorations(once).maskBbox) === JSON.stringify(box))
  check('a new text box covers nothing', app.expandParagraphEditMaskForDecorations(
    { ...edit, sourceBbox: undefined, maskBbox: { x: 72, y: 100, width: 0, height: 0 } }).maskBbox.width === 0)
}

// ── Fonts ───────────────────────────────────────────────────────────
{
  const kinds = { Georgia: 'TimesRoman', 'Courier New': 'Courier', Consolas: 'Courier', Arial: 'Helvetica', Calibri: 'Helvetica' }
  for (const [family, kind] of Object.entries(kinds)) {
    check(`${family} is stood in for by ${kind}`, app.builtInFamilyFor(family) === kind, app.builtInFamilyFor(family))
  }
  check('letters the built-in fonts lack are found', app.winAnsiUncoveredCodepoints('Zażółć €5').length === 3,
    app.winAnsiUncoveredCodepoints('Zażółć €5').map((n) => String.fromCodePoint(n)))
}

rmSync(tmp, { recursive: true, force: true })
console.log(failed ? `\n${failed} failed` : '\nAll passed')
process.exit(failed ? 1 : 0)

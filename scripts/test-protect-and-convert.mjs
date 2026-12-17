#!/usr/bin/env node
// Checks for locking a file with a password and for turning it into PDF/A.
// The files are made up on the spot. The vendored encryption library and the
// app's own code are used, and pdf.js opens what comes out.
//   node scripts/test-protect-and-convert.mjs
import esbuild from 'esbuild'
import { mkdirSync, mkdtempSync, readFileSync, rmSync } from 'node:fs'
import path from 'node:path'
import vm from 'node:vm'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { PDFDocument, PDFName, PDFRawStream, PDFString, StandardFonts } from 'pdf-lib'

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
mkdirSync(path.join(ROOT, 'node_modules/.cache'), { recursive: true })
const tmp = mkdtempSync(path.join(ROOT, 'node_modules/.cache/os-test-'))
Promise.withResolvers ??= function () {
  let resolve, reject
  const promise = new this((a, b) => { resolve = a; reject = b })
  return { promise, resolve, reject }
}
const pdfjs = await import('pdfjs-dist/legacy/build/pdf.mjs')

// The encryption library is a browser script. Give it just enough of one.
globalThis.window = globalThis
globalThis.location = { href: 'http://localhost/' }
globalThis.localStorage ??= { getItem: () => null, setItem() {}, removeItem() {} }
globalThis.document = {
  createElement: () => ({}),
  head: {
    appendChild(script) {
      // Node hands these two over one level deeper than a browser build does.
      for (const name of ['forge', 'pako']) globalThis[name] = globalThis[name].default ?? globalThis[name]
      const file = path.join(ROOT, decodeURIComponent(new URL(script.src).pathname))
      vm.runInThisContext(readFileSync(file, 'utf8'), { filename: file })
      script.onload()
    },
  },
}

const outfile = path.join(tmp, 'protect.mjs')
await esbuild.build({
  stdin: {
    contents: `
      export * from './services/pdfCrypto'
      export * from './services/pdfPasswordBytes'
      export { convertToPdfA } from './services/pdfAConvert'
      export { validatePdfA } from './services/pdfAValidation'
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

async function textOf(bytes, password) {
  const doc = await pdfjs.getDocument({ data: bytes.slice(), password, verbosity: 0 }).promise
  const pages = []
  for (let i = 1; i <= doc.numPages; i++) {
    pages.push((await (await doc.getPage(i)).getTextContent()).items.map((t) => t.str).join(' ').trim())
  }
  await doc.destroy()
  return pages
}

// ── Passwords ───────────────────────────────────────────────────────

const plain = await PDFDocument.create()
plain.addPage([300, 200]).drawText('Locked page', { x: 40, y: 100, size: 14, font: await plain.embedFont(StandardFonts.Helvetica) })
const plainBytes = await plain.save({ useObjectStreams: false })

for (const algorithm of ['AES_256', 'AES_128', 'RC4_128', 'RC4_40']) {
  for (const password of ['plain', 'pässwörd', 'señor€']) {
    let note = ''
    let ok = false
    try {
      const locked = await app.encryptPdf(plainBytes, { algorithm, userPassword: password })
      const opened = async (pw) => { try { return (await textOf(locked, pw))[0] } catch (e) { return e.name } }
      // pdf.js has no table for the older kind's special characters, so it gets
      // the bytes one by one there.
      const typed = algorithm === 'AES_256' ? password : app.bytesToBinaryString(app.legacyPasswordBytes(password))
      const right = await opened(typed)
      const wrong = await opened('password')
      ok = right === 'Locked page' && wrong === 'PasswordException'
      note = `right: ${right}, wrong: ${wrong}`
    } catch (e) { note = e.message }
    check(`${algorithm} opens with "${password}" and with nothing else`, ok, note)
  }
}
check('an accent typed as two characters is the same password',
  app.bytesToBinaryString(app.aes256PasswordBytes('pä')) === app.bytesToBinaryString(app.aes256PasswordBytes('pä')))
{
  let error = null
  try { await app.encryptPdf(plainBytes, { algorithm: 'AES_128', userPassword: 'пароль' }) } catch (e) { error = e }
  check('a password the older kinds cannot hold is refused with a reason', error instanceof app.PasswordNotEncodableError, error?.message)
  const locked = await app.encryptPdf(plainBytes, { algorithm: 'AES_256', userPassword: 'пароль' })
  check('AES-256 takes it', (await textOf(locked, 'пароль'))[0] === 'Locked page')
}

// ── PDF/A ───────────────────────────────────────────────────────────

const noto = new Uint8Array(readFileSync(path.join(ROOT, 'scripts/fonts/NotoSans-Regular.ttf')))
const icc = new Uint8Array(200)
icc.set([0x61, 0x63, 0x73, 0x70], 36) // the mark every ICC profile has
const convert = (bytes, profile) => app.convertToPdfA(bytes, {
  profile, iccProvider: async () => icc, standard14Provider: async () => noto, cjkProvider: async () => null,
})

const doc = await PDFDocument.create()
const helvetica = await doc.embedFont(StandardFonts.Helvetica)
await helvetica.embed()
const { context: ctx } = doc
const square = (channels, value) => new Uint8Array(4 * 4 * channels).fill(value)
const mask = ctx.register(ctx.flateStream(square(1, 128), { Type: 'XObject', Subtype: 'Image', Width: 4, Height: 4, ColorSpace: 'DeviceGray', BitsPerComponent: 8 }))
const picture = ctx.register(ctx.flateStream(square(3, 0), { Type: 'XObject', Subtype: 'Image', Width: 4, Height: 4, ColorSpace: 'DeviceRGB', BitsPerComponent: 8, Interpolate: true, SMask: mask }))
const inner = ctx.register(ctx.flateStream('BT /F9 12 Tf 10 10 Td (Deep inside) Tj ET', { Type: 'XObject', Subtype: 'Form', BBox: [0, 0, 200, 50], Resources: { Font: { F9: helvetica.ref } } }))
const form = ctx.register(ctx.flateStream('BT /F8 12 Tf 10 30 Td (In a form) Tj ET /Fm2 Do', { Type: 'XObject', Subtype: 'Form', BBox: [0, 0, 200, 50], Resources: { Font: { F8: helvetica.ref }, XObject: { Fm2: inner } } }))
for (const n of [1, 2, 3]) {
  const page = doc.addPage([300, 200])
  // Each page has a font list of its own that points at the same font.
  page.node.set(PDFName.of('Resources'), ctx.obj({ Font: { F1: helvetica.ref }, XObject: { Im1: picture, Fm1: form } }))
  page.node.set(PDFName.of('Contents'), ctx.register(ctx.flateStream(`BT /F1 12 Tf 20 150 Td (Page ${n}) Tj ET q 40 0 0 40 20 90 cm /Im1 Do Q /Fm1 Do`)))
}
const pages = doc.getPages()
const bookmark = (title, rest) => ctx.register(ctx.obj({ Title: PDFString.of(title), ...rest }))
const inside = bookmark('Inside', { Dest: [pages[1].ref, 'Fit'] })
const third = bookmark('By name', { A: { S: 'GoTo', D: PDFString.of('third') } })
const script = bookmark('Script', { A: { S: 'JavaScript', JS: PDFString.of('app.alert(1)') }, Prev: third })
const first = bookmark('First', { Dest: [pages[0].ref, 'Fit'], Next: third, First: inside, Last: inside, Count: 1 })
ctx.lookup(third).set(PDFName.of('Next'), script)
doc.catalog.set(PDFName.of('Outlines'), ctx.register(ctx.obj({ Type: 'Outlines', First: first, Last: script, Count: 4 })))
doc.catalog.set(PDFName.of('Names'), ctx.obj({ Dests: { Names: [PDFString.of('third'), [pages[2].ref, 'Fit']] } }))
const withPicture = await doc.save({ useObjectStreams: false })
const before = await textOf(withPicture)

/** Every bookmark and the page it goes to, as a reader sees them. */
async function bookmarksOf(bytes) {
  const opened = await pdfjs.getDocument({ data: bytes.slice(), verbosity: 0 }).promise
  const list = async (items) => (await Promise.all((items ?? []).map(async (item) => {
    const dest = typeof item.dest === 'string' ? await opened.getDestination(item.dest) : item.dest
    const page = dest ? (await opened.getPageIndex(dest[0])) + 1 : '-'
    return [`${item.title} ${page}`, ...await list(item.items)]
  }))).flat()
  const all = await list(await opened.getOutline())
  await opened.destroy()
  return all.join(', ')
}

for (const profile of ['A-1B', 'A-2B']) {
  let out = null
  let note = ''
  try { out = await convert(withPicture, profile) } catch (e) { note = e.message }
  check(`${profile}: a file with a picture converts`, !!out, note)
  if (!out) continue
  const after = await textOf(out.bytes)
  check(`${profile}: the text is the same on every page`, JSON.stringify(after) === JSON.stringify(before), JSON.stringify(after))
  const shown = await bookmarksOf(out.bytes)
  check(`${profile}: the bookmarks still go to their pages`, shown === 'First 1, Inside 2, By name 3, Script -', shown)
  check(`${profile}: a bookmark that ran a script is reported`, out.report.warnings.some((w) => /bookmark/.test(w)) && !Buffer.from(out.bytes).includes('JavaScript'))
  const result = await PDFDocument.load(out.bytes)
  const objects = result.context.enumerateIndirectObjects().map(([, o]) => o)
  const lists = result.getPages().map((p) => result.context.lookup(p.node.Resources().get(PDFName.of('Font'))).entries().map(([, r]) => result.context.lookup(r)))
  check(`${profile}: every page uses the embedded font`, lists.flat().every((f) => f.get(PDFName.of('Subtype')).toString() === '/Type0'))
  const images = objects.filter((o) => o instanceof PDFRawStream && o.dict.get(PDFName.of('Subtype'))?.toString() === '/Image')
  const masked = images.filter((o) => o.dict.get(PDFName.of('SMask')))
  check(`${profile}: no picture asks for smoothing`, images.length > 0 && images.every((o) => !o.dict.get(PDFName.of('Interpolate'))))
  check(`${profile}: the see-through picture is ${profile === 'A-1B' ? 'blended onto white' : 'left alone'}`, masked.length === (profile === 'A-1B' ? 0 : 1))
  const { issues } = await app.validatePdfA(out.bytes, profile)
  check(`${profile}: the app's own check finds nothing wrong`, issues.filter((i) => i.severity === 'error').length === 0, JSON.stringify(issues))
}
{
  const { issues } = await app.validatePdfA(withPicture, 'A-1B')
  check('the check reports a see-through picture', issues.some((i) => i.code === 'PDFA-8' && /picture/.test(i.message)))
}

rmSync(tmp, { recursive: true, force: true })
console.log(failed ? `\n${failed} failed` : '\nAll passed')
process.exit(failed ? 1 : 0)

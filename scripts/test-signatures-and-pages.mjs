#!/usr/bin/env node
// Checks for two things that must never go wrong quietly: what the app says
// about a signature, and which pages end up in a saved file.
// Everything here is made up on the spot, no PDF files are needed.
//   node scripts/test-signatures-and-pages.mjs [path to another src folder]
import esbuild from 'esbuild'
import forge from 'node-forge'
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import path from 'node:path'
import vm from 'node:vm'
import { fileURLToPath, pathToFileURL } from 'node:url'
import {
  PDFArray, PDFDict, PDFDocument, PDFName, PDFRawStream, PDFRef, PDFString, StandardFonts, decodePDFRawStream,
} from 'pdf-lib'

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const SRC = process.argv[2] ? path.resolve(process.argv[2]) : path.join(ROOT, 'src')
mkdirSync(path.join(ROOT, 'node_modules/.cache'), { recursive: true })
const tmp = mkdtempSync(path.join(ROOT, 'node_modules/.cache/os-test-'))
globalThis.localStorage ??= { getItem: () => null, setItem() {}, removeItem() {} }

async function load(entry) {
  const file = path.join(tmp, path.basename(entry, '.ts') + '.mjs')
  await esbuild.build({
    entryPoints: [path.join(SRC, entry)], outfile: file, bundle: true, format: 'esm',
    platform: 'node', target: 'node20', packages: 'external', logLevel: 'error',
  })
  return import(pathToFileURL(file).href)
}

let failed = 0
function check(name, ok, note = '') {
  if (!ok) failed++
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${ok ? '' : `  ${note}`}`)
}

// ── Signatures ──────────────────────────────────────────────────────

const { asn1, md, pki } = forge
const latin1 = (bytes) => Buffer.from(bytes).toString('latin1')
const bytesOf = (text) => new Uint8Array(Buffer.from(text, 'latin1'))

function certificate(name, issuer) {
  const keys = pki.rsa.generateKeyPair(2048)
  const cert = pki.createCertificate()
  cert.publicKey = keys.publicKey
  cert.serialNumber = issuer ? '0a02' : '0a01'
  cert.validity.notBefore = new Date(Date.now() - 3600e3)
  cert.validity.notAfter = new Date(Date.now() + 3600e3)
  cert.setSubject([{ name: 'commonName', value: name }])
  cert.setIssuer(issuer ? issuer.cert.subject.attributes : [{ name: 'commonName', value: name }])
  cert.sign(issuer ? issuer.key : keys.privateKey, md.sha256.create())
  return { cert, key: keys.privateKey }
}

const GAP = 12000
const gapOf = (pdf) => {
  const start = pdf.indexOf('/Contents <') + '/Contents '.length
  return [start, pdf.indexOf('>', start) + 1]
}
const covered = (pdf) => { const [a, b] = gapOf(pdf); return pdf.slice(0, a) + pdf.slice(b) }

const SLOT = 64
const withRange = (pdf, ...range) =>
  pdf.replace(/\/ByteRange \[[^\]]*\] */, `/ByteRange [${range.join(' ')}]`.padEnd(SLOT))

function unsigned(text) {
  const pdf = withRange(`%PDF-1.7\n1 0 obj\n(${text})\nendobj\n2 0 obj\n<< /Type /Sig /Filter /Adobe.PPKLite `
    + `/SubFilter /adbe.pkcs7.detached /ByteRange [] /Contents <${'0'.repeat(GAP)}> /Name (Sam Sample) >>\nendobj\n%%EOF\n`)
  const [a, b] = gapOf(pdf)
  return withRange(pdf, 0, a, b, pdf.length - b)
}
const embed = (pdf, der) => {
  const [a] = gapOf(pdf)
  const hex = forge.util.bytesToHex(der)
  return pdf.slice(0, a + 1) + hex + '0'.repeat(GAP - hex.length) + pdf.slice(a + 1 + GAP)
}

function envelope(content, signer, { hash = 'sha256', extraCerts = [] } = {}) {
  const p7 = forge.pkcs7.createSignedData()
  p7.content = forge.util.createBuffer(content)
  for (const cert of [...extraCerts, signer.cert]) p7.addCertificate(cert)
  p7.addSigner({
    key: signer.key, certificate: signer.cert, digestAlgorithm: pki.oids[hash],
    authenticatedAttributes: [
      { type: pki.oids.contentType, value: pki.oids.data },
      { type: pki.oids.messageDigest },
      { type: pki.oids.signingTime, value: new Date() },
    ],
  })
  p7.sign({ detached: true })
  return p7.toAsn1()
}
const der = (node) => asn1.toDer(node).getBytes()
const sha256 = (text) => md.sha256.create().update(text).digest().getBytes()

const { verifySignatures, parseDocMdpLevel } = await load('services/pdfSign.ts')
const verify = async (pdf) => (await verifySignatures(bytesOf(pdf)))[0]

const ca = certificate('Sample Issuer')
const self = certificate('Sam Sample')
const issued = certificate('Sam Issued', ca)
const blank = unsigned('Pay Sam 100')
const signed = embed(blank, der(envelope(covered(blank), self)))

{
  const r = await verify(signed)
  check('a real signature is accepted', r.signatureValid && r.documentUnmodified, JSON.stringify(r))
  check('a self-signed one is not called trusted', r.summary === 'valid-untrusted', r.summary)
}
for (const hash of ['sha1', 'sha384', 'sha512']) {
  const r = await verify(embed(blank, der(envelope(covered(blank), self, { hash }))))
  check(`${hash} signatures are read correctly`, r.signatureValid && r.documentUnmodified, r.message)
}
{
  const r = await verify(signed.replace('Pay Sam 100', 'Pay Sam 900'))
  check('changed text is reported', r.summary === 'modified' && !r.documentUnmodified, r.message)
}
{
  // Change the text, then write the new hash over the signed one.
  const forged = signed.replace('Pay Sam 100', 'Pay Sam 900')
  const hex = (text) => forge.util.bytesToHex(sha256(text))
  const r = await verify(forged.replace(hex(covered(signed)), hex(covered(forged))))
  check('a swapped hash is caught', !r.signatureValid && r.summary === 'invalid', r.message)
}
{
  // Leave the signature alone and plant the new hash earlier in the envelope.
  const forged = blank.replace('Pay Sam 100', 'Pay Sam 900')
  const node = envelope(covered(blank), self)
  const { UNIVERSAL } = asn1.Class
  const decoy = asn1.create(UNIVERSAL, asn1.Type.SEQUENCE, true, [
    asn1.create(UNIVERSAL, asn1.Type.OID, false, asn1.oidToDer(pki.oids.messageDigest).getBytes()),
    asn1.create(UNIVERSAL, asn1.Type.SET, true, [
      asn1.create(UNIVERSAL, asn1.Type.OCTETSTRING, false, sha256(covered(forged))),
    ]),
  ])
  node.value[1].value[0].value[1].value.unshift(decoy)
  const r = await verify(embed(forged, der(node)))
  check('a decoy hash is ignored', !r.documentUnmodified && !r.summary.startsWith('valid'), r.message)
}
{
  const r = await verify(embed(blank, der(envelope(covered(blank), issued))))
  check('an issuer name alone is not called trusted', r.signatureValid && r.summary === 'valid-untrusted' && !/trusted ca/i.test(r.message), r.message)
}
{
  const r = await verify(embed(blank, der(envelope(covered(blank), issued, { extraCerts: [ca.cert] }))))
  check('the signer is found when an issuer comes first', r.signatureValid && /Sam Issued/.test(r.subject ?? ''), r.message)
}
{
  const r = await verify(`${signed}3 0 obj\n(Pay Sam 900)\nendobj\n%%EOF\n`)
  check('content added after signing is pointed out', r.summary !== 'valid' && /added/.test(r.message), r.message)
}
{
  // Sign a file whose /ByteRange leaves out the amount as well.
  const text = blank.indexOf('(Pay')
  const [, b] = gapOf(blank)
  const holey = withRange(blank, 0, text, b, blank.length - b)
  const r = await verify(embed(holey, der(envelope(holey.slice(0, text) + holey.slice(b), self))))
  check('a signature that skips part of the file is refused', !r.summary.startsWith('valid'), r.message)
}
{
  const node = envelope(covered(blank), self)
  const signer = node.value[1].value[0].value.at(-1).value[0]
  signer.value.find((part, i) => i > 3 && part.type === asn1.Type.SEQUENCE && part.tagClass === 0).value[0].value =
    asn1.oidToDer('1.2.840.113549.1.1.10').getBytes()
  const r = await verify(embed(blank, der(node)))
  check('a type it cannot check is not called invalid or valid', r.summary === 'error' && /not checked/i.test(r.message), r.message)
}
{
  // One signature in 256 ends in a zero byte, just like the padding.
  let found
  for (let i = 0; i < 4000 && !found; i++) {
    const pdf = blank.replace('Pay Sam 100', `Pay Sam ${i.toString(36).padStart(3, '0')}`)
    const node = der(envelope(covered(pdf), self))
    if (node.endsWith('\0')) found = embed(pdf, node)
  }
  const r = found && await verify(found)
  check('a signature ending in zero still reads', !!r?.signatureValid, found ? r.message : 'none generated')
}
if (parseDocMdpLevel) {
  const mdp = (gap, p) => `/Reference [<< /TransformMethod /DocMDP /TransformParams << ${gap} ${p} >> >>]`
  check('certified level is read past long entries', parseDocMdpLevel(mdp('/X (' + 'y'.repeat(500) + ')', '/P 2')) === 2)
  check('an unreadable certified level means no changes', parseDocMdpLevel(mdp('', '')) === 1)
  check('a plain signature has no certified level', parseDocMdpLevel('/Type /Sig') === undefined)
}

// ── Signing a file ──────────────────────────────────────────────────

// The signing library is a browser script, so give it what it looks for.
const { getZga } = await (async () => {
  globalThis.window = globalThis
  const loader = await load('services/zgaLoader.ts')
  const require = createRequire(import.meta.url)
  Object.assign(globalThis, { forge, pako: require('pako') })
  vm.runInThisContext(readFileSync(path.join(ROOT, 'vendor/zgapdfsigner/dist/zgapdfsigner.min.js'), 'utf8'))
  return loader
})()
const { PdfSigner } = await getZga()
delete globalThis.window
const me = certificate('Sam Sample')
const p12 = bytesOf(forge.asn1.toDer(forge.pkcs12.toPkcs12Asn1(me.key, [me.cert], 'test', { algorithm: '3des' })).getBytes())
const sign = (file, pageidx = 0) => new PdfSigner({
  p12cert: p12, pwd: 'test', reason: 'Test', signame: 'Sam Sample',
  drawinf: { pageidx, area: { x: 20, y: 20, w: 120, h: 40 }, textInfo: { text: 'Sam Sample', fontData: 'Helvetica', size: 10 } },
}).sign(file)
const numbers = (text) => [...text.matchAll(/(?<!\d)(\d+) 0 obj/g)].map((m) => Number(m[1]))
const containers = (text) => [...text.matchAll(/(?<!\d)(\d+) 0 obj\s*<<[^>]*\/Type \/(?:ObjStm|XRef)/g)].map((m) => Number(m[1]))
const lastIndex = (text) => {
  const at = Number(text.slice(text.lastIndexOf('startxref') + 9).match(/\d+/)[0])
  return /^\s*xref/.test(text.slice(at, at + 8)) ? 'table' : /^\s*\d+ 0 obj[^]{0,400}\/XRef/.test(text.slice(at, at + 400)) ? 'stream' : 'nothing'
}
async function signs(name, options, form) {
  const doc = await PDFDocument.create()
  for (let i = 0; i < 3; i++) doc.addPage([300, 400])
  const plain = new Uint8Array(await doc.save(options))
  const once = await sign(plain, 1)
  const twice = await sign(once, 2)
  for (const [step, before, after] of [['signing', plain, once], ['signing again', once, twice]]) {
    const old = latin1(before)
    const added = latin1(after).slice(old.length)
    const taken = numbers(added).filter((n) => containers(old).includes(n))
    check(`${step} ${name} keeps what is in it`, latin1(after).startsWith(old) && added.includes('/ByteRange') && taken.length === 0, `replaced ${taken}`)
    check(`${step} ${name} keeps its kind of index`, lastIndex(old) === form && lastIndex(latin1(after)) === form, `${lastIndex(old)} then ${lastIndex(latin1(after))}`)
    const r = (await verifySignatures(after)).at(-1)
    check(`${step} ${name} can be verified`, !!r?.signatureValid && r.documentUnmodified, r?.message ?? 'no signature')
  }
}
await signs('a packed file', {}, 'stream')
await signs('a plain file', { useObjectStreams: false }, 'table')

// ── Pages ───────────────────────────────────────────────────────────

const { placeOfShownPage } = await load('formats/pdf/shownPage.ts')
const { serializeEditsToPdf } = await load('services/editSerializer.ts')
const page = (pageIndex, extra = {}) => ({ pageIndex, rotation: 0, deleted: false, fabricJSON: null, formValues: null, ...extra })

// Each page gets its own width, so the order can be read back.
async function makePdf(count) {
  const doc = await PDFDocument.create()
  const font = await doc.embedFont(StandardFonts.Helvetica)
  for (let i = 0; i < count; i++) doc.addPage([300 + i, 400]).drawText(`Page ${i}`, { x: 40, y: 200, font })
  return doc.save()
}
async function layout(bytes) {
  const doc = await PDFDocument.load(bytes)
  return doc.getPages().map((p) => `${p.getWidth() - 300}${p.getRotation().angle ? `@${p.getRotation().angle}` : ''}`).join(' ')
}
async function saves(name, count, pages, expected) {
  const got = await layout(await serializeEditsToPdf(new Uint8Array(await makePdf(count)), pages, 1, {}))
  check(name, got === expected, `got ${got}, wanted ${expected}`)
}
await saves('no change keeps every page', 3, [page(0), page(1), page(2)], '0 1 2')
await saves('moved pages are saved in the new order', 4, [page(2), page(0), page(3), page(1)], '2 0 3 1')
await saves('moving and rotating turns the right page', 3, [page(2, { rotation: 90 }), page(0), page(1)], '2@90 0 1')
await saves('deleting takes out only that page', 4, [page(0), page(1, { deleted: true }), page(2), page(3)], '0 2 3')
await saves('moving and deleting together', 4, [page(3), page(1, { deleted: true }), page(0), page(2)], '3 0 2')
const gone = { deleted: true }
const wide = { pageSize: { width: 350, height: 400 } }
await saves('deleting a page and rotating a later one', 4, [page(0, gone), page(1), page(2, { rotation: 90 }), page(3)], '1 2@90 3')
await saves('deleting a page and resizing a later one', 4, [page(0, gone), page(1, gone), page(2), page(3, wide)], '2 50')
await saves('deleting a page and changing an earlier one', 4, [page(0), page(1, wide), page(2, gone), page(3)], '0 50 3')

const shown = [page(2, gone), page(0), page(3, gone), page(-5), page(1)]
check('the page on screen is found past deleted ones', [0, 1, 2].map((n) => placeOfShownPage(shown, n)).join() === '1,3,4', [0, 1, 2].map((n) => placeOfShownPage(shown, n)).join())
check('a page number that is not there finds nothing', placeOfShownPage(shown, 3) === -1 && placeOfShownPage([], 0) === -1)

const normalizer = await load('formats/pdf/pageNormalize.ts').catch(() => null)
check('saved page edits are cleared afterwards', !!normalizer, 'no pageNormalize.ts')
if (normalizer) {
  const state = [page(2, { rotation: 90 }), page(1, { deleted: true }), page(0), page(3)]
  const first = await serializeEditsToPdf(new Uint8Array(await makePdf(4)), state, 1, {})
  const second = await serializeEditsToPdf(new Uint8Array(first), normalizer.normalizeCommittedPages(state), 1, {})
  check('saving twice changes nothing more', await layout(first) === '2@90 0 3' && await layout(second) === '2@90 0 3', `${await layout(first)} then ${await layout(second)}`)
}

// ── What points at a page ───────────────────────────────────────────
// Every page links to the one two further on, and has a bookmark, a named
// place and a form field of its own.

const N = PDFName.of
const LINKED = 5
async function makeLinked() {
  const doc = await PDFDocument.create()
  const font = await doc.embedFont(StandardFonts.Helvetica)
  const pages = Array.from({ length: LINKED }, (_, i) => {
    const p = doc.addPage([300 + i, 400])
    p.drawText(`Secret ${i}`, { x: 40, y: 200, font })
    return p
  })
  const { context } = doc
  const to = (i) => [pages[i].ref, 'Fit']
  pages.forEach((p, i) => {
    const link = context.obj({ Type: 'Annot', Subtype: 'Link', Rect: [10, 10, 50, 50], Dest: to((i + 2) % LINKED), P: p.ref })
    p.node.addAnnot(context.register(link))
    const field = doc.getForm().createTextField(`field ${i}`)
    field.setText(`filled ${i}`)
    field.addToPage(p, { x: 60, y: 60, width: 100, height: 20 })
    if (i === 1) field.setFontSize(17)
  })
  const root = context.nextRef()
  const items = pages.map(() => context.nextRef())
  items.forEach((ref, i) => context.assign(ref, context.obj({
    Title: context.obj(i), Parent: root, Dest: to(i),
    ...(items[i + 1] && { Next: items[i + 1] }), ...(items[i - 1] && { Prev: items[i - 1] }),
  })))
  context.assign(root, context.obj({ Type: 'Outlines', First: items[0], Last: items.at(-1), Count: LINKED }))
  doc.catalog.set(N('Outlines'), root)
  doc.catalog.set(N('Dests'), context.register(context.obj(Object.fromEntries(pages.map((_, i) => [`place${i}`, to(i)])))))
  return new Uint8Array(await doc.save())
}

/** Reads a file back. Pages are named by the number they had at first. */
async function read(bytes) {
  const doc = await PDFDocument.load(bytes)
  const name = new Map(doc.getPages().map((p) => [p.ref, p.getWidth() - 300]))
  const target = (owner, key) => {
    const dest = owner.lookup(N(key))
    return dest instanceof PDFArray ? name.get(dest.get(0)) ?? 'nowhere' : 'nowhere'
  }
  const out = { links: {}, bookmarks: {}, places: {}, fields: {}, hidden: 0, text: '' }
  for (const p of doc.getPages()) {
    const annots = p.node.Annots()
    for (let i = 0; annots && i < annots.size(); i++) {
      const a = annots.lookup(i, PDFDict)
      if (a.lookup(N('Subtype')) === N('Link')) out.links[name.get(p.ref)] = target(a, 'Dest')
      else out.fields[name.get(p.ref)] = (a.lookup(N('T')) ?? a.lookup(N('Parent'), PDFDict).lookup(N('T'))).decodeText()
    }
  }
  let item = doc.catalog.lookup(N('Outlines'))?.lookup(N('First'))
  for (; item; item = item.lookup(N('Next'))) out.bookmarks[item.lookup(N('Title')).asNumber()] = target(item, 'Dest')
  const places = doc.catalog.lookup(N('Dests'))
  for (const [key] of places?.entries() ?? []) out.places[key.decodeText().slice(5)] = target(places, key.decodeText())
  out.inForm = doc.catalog.has(N('AcroForm')) ? doc.getForm().getFields().map((field) => field.getName().slice(6)).join('') : ''
  for (const [ref, object] of doc.context.enumerateIndirectObjects()) {
    if (object instanceof PDFDict && object.lookup(N('Type')) === N('Page') && !name.has(ref)) out.hidden++
    if (object instanceof PDFRawStream) {
      const raw = Buffer.from(decodePDFRawStream(object).decode()).toString('latin1')
      out.text += raw.replace(/<([0-9A-Fa-f]+)>/g, (_, hex) => Buffer.from(hex, 'hex').toString('latin1'))
    }
  }
  return out
}

/** What is wrong with a file that should have these pages of makeLinked left. */
async function faults(bytes, left) {
  const got = await read(bytes)
  const bad = []
  const want = (what, value, right) => { if (value !== right) bad.push(`${what}: ${value}, not ${right}`) }
  for (const i of left) {
    const next = (i + 2) % LINKED
    want(`link on ${i}`, got.links[i], left.includes(next) ? next : undefined)
    want(`field on ${i}`, got.fields[i], `field ${i}`)
    if (Object.keys(got.bookmarks).length) want(`bookmark ${i}`, got.bookmarks[i], i)
    if (Object.keys(got.places).length) want(`place ${i}`, got.places[i], i)
  }
  want('hidden pages', got.hidden, 0)
  for (let i = 0; i < LINKED; i++) if (!left.includes(i)) want(`text of ${i} still in the file`, new RegExp(`(Secret|filled) ${i}`).test(got.text), false)
  return { bad: bad.join('; '), got }
}

const linked = await makeLinked()
const start = await faults(linked, [0, 1, 2, 3, 4])
check('the test file itself is right', start.bad === '', start.bad)
const keeps = async (name, pages, left) => {
  const { bad, got } = await faults(await serializeEditsToPdf(linked, pages, 1, {}), left)
  check(name, bad === '' && got.inForm === left.toSorted().join(''), bad || `fields in the form: ${got.inForm}`)
}
const all = [0, 1, 2, 3, 4]
await keeps('moving a page keeps links, bookmarks, places and fields', [1, 2, 0, 3, 4].map((i) => page(i)), all)
await keeps('a new blank page keeps them', [page(0), page(-5), ...[1, 2, 3, 4].map((i) => page(i))], all)
await keeps('deleting a page keeps the others and leaves nothing of it', all.map((i) => page(i, { deleted: i === 2 })), [0, 1, 3, 4])
await keeps('moving and deleting do too', [3, 4, 0, 1, 2].map((i) => page(i, { deleted: i === 4 })), [0, 1, 2, 3])
{
  const bytes = await serializeEditsToPdf(linked, [0, 1, 1, 2, 3, 4].map((i) => page(i)), 1, {})
  const { bad } = await faults(bytes, all)
  check('copying a page keeps them', bad === '' && await layout(bytes) === '0 1 1 2 3 4', bad || await layout(bytes))
  const fewer = await serializeEditsToPdf(linked, [page(0), page(1), page(1, gone), page(2), page(3), page(4)], 1, {})
  check('copying a page and deleting the copy keeps the page', await layout(fewer) === '0 1 2 3 4', await layout(fewer))
}

const copier = await load('services/copyPages.ts').catch(() => null)
check('pages can be copied on their own', !!copier, 'no copyPages.ts')
if (copier) {
  const dest = await copier.fileOfPages?.(await PDFDocument.load(linked), [1, 3]) ?? await PDFDocument.create()
  const { bad, got } = await faults(await dest.save(), [1, 3])
  check('taking pages out takes only those', bad === '' && got.links[1] === 3, bad)
  const form = (await PDFDocument.load(await dest.save())).getForm()
  const typed = form.getFields().map((field) => `${field.getName()}=${field.getText()}`).join()
  check('fields on pages that were taken out still work', typed === 'field 1=filled 1,field 3=filled 3', typed)
}
if (copier) {
  // Page 0 has most of the file's weight.
  const doc = await PDFDocument.load(await makePdf(4))
  const noise = Uint8Array.from({ length: 60000 }, (_, i) => (i * 7919) % 251)
  doc.getPage(0).node.set(N('Heavy'), doc.context.register(PDFRawStream.of(doc.context.obj({ Length: noise.length }), noise)))
  for (const useObjectStreams of [true, false]) {
    const heavy = new Uint8Array(await doc.save({ useObjectStreams }))
    const light = await serializeEditsToPdf(heavy, [page(0, gone), page(1), page(2), page(3)], 1, {})
    const ok = await copier.isSmallerByDeletedPages(heavy, light.length, [1, 2, 3])
    const lost = await copier.isSmallerByDeletedPages(heavy, 5000, [0, 1, 2])
    const unread = await copier.isSmallerByDeletedPages(new Uint8Array([...heavy, ...new Uint8Array(200000)]), light.length, [1, 2, 3])
    check(`a file that is smaller for a good reason can be saved${useObjectStreams ? '' : ' (plain)'}`, ok && !lost && !unread, `${light.length} of ${heavy.length}: ${ok} ${lost} ${unread}`)
  }
}
const { insertPagesFromPdf, replacePagesFromPdf, addPageNumbers } = await load('services/pdfConvert.ts')
const { applyBatesNumbering } = await load('services/pdfOps.ts')
{
  const plain = new Uint8Array(await makePdf(2))
  const added = await read(await insertPagesFromPdf(plain, linked, 1, [{ start: 1, end: 1 }]))
  check('adding a page of another file adds only that page', added.hidden === 0 && /Secret 0/.test(added.text) && !/Secret [1-4]/.test(added.text), `${added.hidden} hidden`)
  const { got, bad } = await faults(await replacePagesFromPdf(linked, plain, 3, 3, 1), [0, 1, 3, 4])
  check('replacing a page leaves nothing of the old one', got.hidden === 0 && !/(Secret|filled) 2/.test(got.text), bad)
  const twice = await read(await insertPagesFromPdf(linked, linked, 5, [{ start: 2, end: 3 }]))
  check('fields with a name that is taken get their own', twice.inForm === '012341_22_2', twice.inForm)
}

// ── Links by name, bookmarks under bookmarks, groups of fields ──────

async function makeNested() {
  const doc = await PDFDocument.load(await makePdf(4))
  const { context } = doc
  const pages = doc.getPages()
  const to = (i) => context.obj([pages[i].ref, N('Fit')])
  const link = (p, entries) => p.node.addAnnot(context.register(context.obj({ Type: 'Annot', Subtype: 'Link', Rect: [10, 10, 50, 50], ...entries })))
  link(pages[0], { Dest: PDFString.of('third') })
  link(pages[0], { A: { S: 'GoTo', D: PDFString.of('second') } })
  link(pages[0], { A: { S: 'URI', URI: PDFString.of('https://example.com') } })
  link(pages[0], { Dest: PDFString.of('never there') })
  const names = [['second', to(1)], ['third', context.obj({ D: to(2) })]].flatMap(([name, place]) => [PDFString.of(name), place])
  doc.catalog.set(N('Names'), context.obj({ Dests: { Kids: [{ Names: names, Limits: [names[0], names[2]] }] } }))
  doc.catalog.set(N('OpenAction'), to(1))
  // 0 (1 (2), 3), 2 (2), and a heading with only page 1 under it.
  const tree = [['a', 0, [['b', 1, [['c', 2, []]]], ['d', 3, []]]], ['e', 2, [['f', 2, []]]], ['g', null, [['h', 1, []]]]]
  const build = (list, parent) => {
    const refs = list.map(() => context.nextRef())
    const rows = list.map(([title, at, below], i) => {
      const inside = build(below, refs[i])
      context.assign(refs[i], context.obj({
        Title: PDFString.of(title), Parent: parent, ...(at !== null && { Dest: to(at) }), ...inside.entries,
        ...(refs[i + 1] && { Next: refs[i + 1] }), ...(refs[i - 1] && { Prev: refs[i - 1] }),
      }))
      return 1 + inside.rows
    }).reduce((sum, n) => sum + n, 0)
    return { rows, entries: refs.length ? { First: refs[0], Last: refs.at(-1), Count: rows } : {} }
  }
  const root = context.nextRef()
  context.assign(root, context.obj({ Type: 'Outlines', ...build(tree, root).entries }))
  doc.catalog.set(N('Outlines'), root)
  // One choice with a button on page 1 and one on page 2, and a group with a box on each page.
  const radio = doc.getForm().createRadioGroup('choice')
  radio.addOptionToPage('yes', pages[1], { x: 10, y: 100, width: 10, height: 10 })
  radio.addOptionToPage('no', pages[2], { x: 10, y: 100, width: 10, height: 10 })
  radio.select('no')
  pages.forEach((p, i) => doc.getForm().createTextField(`group.box ${i}`).addToPage(p, { x: 60, y: 60, width: 100, height: 20 }))
  return new Uint8Array(await doc.save())
}
async function outline(bytes) {
  const doc = await PDFDocument.load(bytes)
  const name = new Map(doc.getPages().map((p) => [p.ref, p.getWidth() - 300]))
  const walk = (owner) => {
    const out = []
    let before
    for (let ref = owner?.get(N('First')); ref; ) {
      const item = doc.context.lookup(ref)
      const below = walk(item)
      const at = item.lookup(N('Dest'))?.get(0)
      out.push(`${item.lookup(N('Title')).decodeText()}${at ? name.get(at) ?? '!' : ''}${below ? `(${below})` : ''}`)
      if (item.get(N('Prev')) !== before) out.push('broken')
      before = ref
      ref = item.get(N('Next'))
    }
    if (owner?.get(N('Last')) !== before) out.push('broken')
    const rows = out.join().match(/[a-z]/g)?.length ?? 0
    if (rows !== (owner?.lookup(N('Count'))?.asNumber() ?? 0)) out.push('miscounted')
    return out.join()
  }
  const links = doc.getPages().flatMap((p) => {
    const annots = p.node.Annots()
    return Array.from({ length: annots?.size() ?? 0 }, (_, i) => annots.lookup(i, PDFDict))
      .filter((a) => a.lookup(N('Subtype')) === N('Link'))
      .map((a) => {
        const place = a.lookup(N('Dest')) ?? a.lookup(N('A')).lookup(N('D'))
        return place instanceof PDFArray ? name.get(place.get(0)) ?? '!' : place?.decodeText() ?? 'web'
      })
  }).join()
  return { tree: walk(doc.catalog.lookup(N('Outlines'))), links, opens: doc.catalog.has(N('OpenAction')), form: doc.getForm() }
}
{
  const nested = await makeNested()
  const whole = await outline(nested)
  check('the second test file is right', whole.tree === 'a0(b1(c2),d3),e2(f2),g(h1)' && whole.links === 'third,second,web,never there', `${whole.tree} ${whole.links}`)
  const less = await outline(await serializeEditsToPdf(nested, [page(0), page(1, gone), page(2), page(3)], 1, {}))
  check('a bookmark to a deleted page goes, unless others are under it', less.tree === 'a0(b(c2),d3),e2(f2)', less.tree)
  check('a link to a deleted page goes, the others stay', less.links === 'third,web,never there' && !less.opens && whole.opens, less.links)
  check('a choice keeps its answer when a page goes', less.form.getRadioGroup('choice').getSelected() === 'no', less.form.getRadioGroup('choice').getSelected())
  const none = await outline(await serializeEditsToPdf(nested, [page(0, gone), page(1), page(2, gone), page(3)], 1, {}))
  check('bookmarks stay in order after two deletes', none.tree === 'a(b1,d3),g(h1)', none.tree)
  const taken = copier?.fileOfPages && await outline(await (await copier.fileOfPages(await PDFDocument.load(nested), [0, 2])).save())
  check('links by name work in a file made of some pages', taken?.links === '1,web,never there' || taken?.links === '2,web,never there', taken?.links)
  const fields = taken?.form.getFields().map((field) => field.getName()).sort().join()
  check('a group of fields keeps what is on those pages', fields === 'choice,group.box 0,group.box 2', fields)
  const choice = taken?.form.getRadioGroup('choice')
  check('a choice keeps its answer', choice?.getSelected() === 'no' && choice.acroField.getWidgets().length === 1, `${choice?.getSelected()}`)
}

// ── New and copied pages ────────────────────────────────────────────

const adds = await load('formats/pdf/addPages.ts').catch(() => null)
check('pages can be added to an open file', !!adds, 'no addPages.ts')
if (adds) {
  const { filePagesShown } = await load('formats/pdf/shownPage.ts')
  const open = (extra = {}) => ({ pdfBytes: linked, pageCount: LINKED, pages: all.map((i) => page(i, extra[i])) })
  const save = (state) => serializeEditsToPdf(state.pdfBytes, state.pages, 1, {})

  const blank = await adds.withBlankPage(open({ 1: gone }), 2)
  check('a blank page goes where it was asked for', filePagesShown(blank.pages).join() === '0,5,2,3,4' && blank.pageCount === 6 && await layout(await save(blank)) === '0 295 2 3 4', await layout(await save(blank)))

  const edit = { paragraphId: 'p_1_40_200', originalText: 'a', newText: 'p_1_ b' }
  const away = { paragraphId: 'p_1_40_300', fromPage: 1, toPage: 3, text: 'moved', fromBbox: { x: 1, y: 2, width: 3, height: 4 }, toBbox: { x: 1, y: 2, width: 3, height: 4 }, fontSize: 12 }
  const state = open({ 1: { rotation: 90, formValues: { 'field 1': 'typed' }, _paragraphEdits: [edit], _paragraphMoves: [away] } })
  const copies = await adds.withCopies(state, new Set([1, 3]))
  const [one, three] = [copies.pages[2], copies.pages[5]]
  check('copies come right after their page', copies.pages.map((p) => p.pageIndex).join() === '0,1,5,2,3,6,4' && copies.pageCount === 7, copies.pages.map((p) => p.pageIndex).join())
  check('a copy has what was typed and turned', one.rotation === 90 && one.formValues['field 1_2'] === 'typed' && one._paragraphEdits[0].paragraphId === 'p_5_40_200' && one._paragraphEdits[0].newText === 'p_1_ b', JSON.stringify(one))
  check('text moved to another page is moved in the copies too', one._paragraphEdits[1]?.newText === '' && !one._paragraphMoves && three._paragraphEdits[0].newText === 'moved', JSON.stringify(three))
  check('the page itself keeps its edits', copies.pages[1] === state.pages[1])
  const { bad, got } = await faults(await serializeEditsToPdf(copies.pdfBytes, copies.pages.map((p) => page(p.pageIndex)), 1, {}), all)
  const wrong = bad.split('; ').filter((line) => !/^field on [13]: field [13]_2,/.test(line)).join()
  check('adding copies keeps links, bookmarks, places and fields', wrong === '' && got.inForm === '012341_23_2', bad + got.inForm)

  one.formValues = { 'field 1_2': 'second' }
  const form = (await PDFDocument.load(await save(copies))).getForm()
  const typed = form.getFields().map((field) => `${field.getName().slice(6)}=${field.getText()}`).join()
  check('a form can be filled in twice on a page and its copy', typed === '0=filled 0,1=typed,2=filled 2,3=filled 3,4=filled 4,1_2=second,3_2=filled 3', typed)
  const again = await adds.withCopies(copies, new Set([1]))
  check('a third copy gets a third name', again.pages[2].formValues['field 1_3'] === 'typed', JSON.stringify(again.pages[2].formValues))

  // The first group of pages is turned and cut, and the new page must not be.
  const turned = await PDFDocument.load(await makePdf(2))
  turned.catalog.Pages().set(N('Rotate'), turned.context.obj(90))
  turned.catalog.Pages().set(N('CropBox'), turned.context.obj([0, 0, 50, 50]))
  const bytes = new Uint8Array(await turned.save())
  const fresh = await adds.withBlankPage({ pdfBytes: bytes, pageCount: 2, pages: [page(0), page(1)] }, 1)
  const last = (await PDFDocument.load(fresh.pdfBytes)).getPage(2)
  check('a new page is upright and whole', last.getRotation().angle === 0 && last.getCropBox().width === 595, `${last.getRotation().angle} ${last.getCropBox().width}`)
}

// ── Numbers and form fields ─────────────────────────────────────────

const stampsOn = async (bytes) => {
  const doc = await PDFDocument.load(bytes)
  return doc.getPages().map((p) => {
    const text = []
    const contents = p.node.Contents()
    for (let i = 0; i < (contents instanceof PDFArray ? contents.size() : 0); i++) {
      text.push(Buffer.from(decodePDFRawStream(contents.lookup(i)).decode()).toString('latin1'))
    }
    const shownText = text.join(' ').replace(/<([0-9A-Fa-f]+)>/g, (_, hex) => Buffer.from(hex, 'hex').toString('latin1'))
    return /#0*(\d+(?: of \d+)?)/.exec(shownText)?.[1] ?? '-'
  }).join(' ')
}
const four = new Uint8Array(await makePdf(4))
const order = [3, 0, 2]
const numbered = await stampsOn(await addPageNumbers(four, { prefix: '#', suffix: ' of {total}', pageOrder: order }))
check('page numbers count the pages as shown', numbered === '2 of 3 - 3 of 3 1 of 3', numbered)
const stamped = await stampsOn(await applyBatesNumbering(four, { prefix: '#', start: 7, digits: 4, pageOrder: order }))
check('Bates numbers count the pages as shown', stamped === '8 - 9 7', stamped)

const { filePagesShown, shownPlaceOf } = await load('formats/pdf/shownPage.ts')
check('the windows know the pages as shown', shownPlaceOf?.(shown, 1) === 2 && shownPlaceOf(shown, 2) === -1 && filePagesShown([page(2), page(1, gone), page(0)]).join() === '2,0')
const refuses = (pages) => { try { filePagesShown(pages); return false } catch { return true } }
check('pages that are not in the file yet are refused', refuses([page(0), page(-5)]) && refuses([page(0), page(0)]) && !refuses([page(1), page(0)]))

const sizes = async (bytes) => {
  const form = (await PDFDocument.load(bytes)).getForm()
  return form.getFields().map((field) => /([\d.]+) Tf/.exec(field.acroField.getDefaultAppearance())?.[1])
}
const before = await sizes(linked)
const filled = await sizes(await serializeEditsToPdf(linked, all.map((i) => page(i, { formValues: i === 1 ? { 'field 1': 'new' } : null })), 1, {}))
check('saving leaves the text size of form fields alone', filled.join() === before.join(), `${before} became ${filled}`)

const { listFormFields } = await load('services/pdfForms.ts')
{
  const doc = await PDFDocument.load(linked)
  for (const field of doc.getForm().getFields()) for (const w of field.acroField.getWidgets()) w.dict.delete(N('P'))
  const found = (await listFormFields(new Uint8Array(await doc.save()))).map((field) => field.page).join()
  check('the page of a form field is found', found === '0,1,2,3,4', found)
}

const { findTickBoxes } = await load('services/pdfFormsDetect.ts')
{
  const [W, H] = [400, 300]
  const dots = new Uint8Array(W * H)
  const line = (x, y, w, h) => { for (let r = y; r < y + h; r++) for (let c = x; c < x + w; c++) dots[r * W + c] = 1 }
  const box = (x, y, size) => { line(x, y, size, 2); line(x, y + size - 2, size, 2); line(x, y, 2, size); line(x + size - 2, y, 2, size) }
  box(21, 33, 20)
  box(61, 33, 20); line(65, 42, 12, 2) // ticked
  box(101, 33, 8) // too small
  line(141, 33, 20, 20) // a solid block
  for (let i = 0; i < 360; i++) line(Math.round(200 + 10 * Math.cos(i)), Math.round(43 + 10 * Math.sin(i)), 2, 2) // a letter O
  line(241, 33, 2, 20); line(259, 33, 2, 20); line(241, 42, 20, 2) // a letter H
  for (let i = 0; i < 4; i++) { line(21, 100 + 20 * i, 160, 2); line(21 + 20 * i, 100, 2, 60) } // a table
  const boxes = findTickBoxes?.(dots, W, H, 2).map((b) => `${b.x},${b.y} ${b.w}x${b.h}${b.ticked ? ' ticked' : ''}`).join()
  check('only tick boxes are taken for tick boxes', boxes === '21,33 20x20,61,33 20x20 ticked', boxes)
}

// ── Comments and picture descriptions ───────────────────────────────

const { groupIntoThreads, extractNativeStickyNoteImports, withoutUnchangedNotes, notesInFile } = await load('services/pdfComments.ts')
const note = (pageIndex, id, parentId) => ({ pageIndex, objectIndex: 0, kind: 'note', author: 'A', body: `${pageIndex}${id}`, id, parentId })
const threads = groupIntoThreads([note(0, 'n1'), note(1, 'n1'), note(1, 'n2', 'n1'), note(2, 'n1'), note(3, 'own', 'own')])
  .map((t) => [t.root.body, ...t.replies.map((r) => r.body)].join('+')).join()
check('comments that share an ID are all listed', threads === '0n1,1n1+1n2,2n1,3own', threads)

{
  // Text with odd brackets, a backslash or letters outside ASCII must come back as it was typed.
  const texts = ['ok :)', '(a', 'a (b) c', 'C:\\temp\\', 'Łódź → 5 €', '']
  const asNote = (text, i) => ({
    type: 'Group', __isStickyNote: true, __kind: 'sticky_note', __id: `n${i}`, __author: 'Zoë :)', __contents: text,
    __color: '#f9e2af', left: 100, top: 100 + 40 * i, width: 18, height: 18, __replies: [{ id: `r${i}`, author: 'You', body: `re ${text}` }],
  })
  const plain = await PDFDocument.load(await makePdf(3))
  for (const page of plain.getPages()) page.node.delete(N('Annots')) // pdf-lib adds an empty list
  const source = await plain.save({ useObjectStreams: false })
  const pageOf = (pageIndex, extra) => ({ pageIndex, rotation: 0, deleted: false, fabricJSON: null, formValues: null, ...extra })
  const pages = [pageOf(0), pageOf(1), pageOf(2, { fabricJSON: { objects: texts.map(asNote) } })]
  let saved
  try { saved = await serializeEditsToPdf(source, pages, 1, {}) } catch (err) { saved = String(err) }
  check('a note can be saved on a page that had none', saved instanceof Uint8Array, saved)
  const found = saved instanceof Uint8Array ? await extractNativeStickyNoteImports(saved) : []
  check('notes are found when only one page has them', found.length === texts.length && found.every((n) => n.pageIndex === 2), found.length)
  check('a note keeps its text', JSON.stringify(found.map((n) => [n.object.__contents, n.object.__author, n.object.__replies[0]?.body])) === JSON.stringify(texts.map((t) => [t, 'Zoë :)', `re ${t}`])), JSON.stringify(found.map((n) => n.object.__contents)))

  if (withoutUnchangedNotes) {
    const open = pageOf(2, { fabricJSON: { objects: found.map((n) => n.object) }, _nativeStickyNotes: found.map((n) => n.snapshot) })
    const left = (page) => { const p = withoutUnchangedNotes(page); return `${p.fabricJSON.objects.length}/${p._nativeStickyNotes.length}` }
    const change = (patch) => ({ ...open, fabricJSON: { objects: open.fabricJSON.objects.map((o, i) => (i === 1 ? { ...o, ...patch } : o)) } })
    const last = { left: 300 }
    const results = [open, change({ __contents: 'new' }), change(last), change({ __replies: [] }), { ...open, fabricJSON: { objects: open.fabricJSON.objects.slice(1) } }].map(left).join()
    check('only a note that was changed, moved or removed is written again', results === '0/0,1/1,1/1,1/1,0/1', results)
    const moved = change(last)
    const after = { ...moved, _nativeStickyNotes: notesInFile(moved) }
    check('after a save the new place counts', left(after) === '0/0' && left({ ...open, _nativeStickyNotes: after._nativeStickyNotes }) === '1/1', left(after))
  }
}

const { readBookmarks, writeFlatBookmarks } = await load('services/pdfBookmarks.ts')
{
  const titles = ['1) Start', 'Part (one', 'Plain (and simple)', 'a\\b', 'Überblick']
  const read = await readBookmarks(await writeFlatBookmarks(await makePdf(5), titles.map((title, page) => ({ title, page }))))
  check('bookmark titles come back as typed', JSON.stringify(read.map((b) => b.title)) === JSON.stringify(titles), JSON.stringify(read.map((b) => b.title)))
}

const { extractTagSnapshot, restoreTagsAfterSave } = await load('services/pdfStructPreserve.ts')
for (const start of ['one element', 'a list']) {
  const doc = await PDFDocument.load(await makePdf(3))
  const { context } = doc
  const root = context.nextRef()
  const whole = context.nextRef()
  const figures = doc.getPages().map((p, i) => context.register(context.obj({
    Type: 'StructElem', S: 'Figure', P: whole, Pg: p.ref, Alt: PDFString.of(['Picture 0', 'Picture \\(1', 'Picture 2 \\\\ b'][i]),
  })))
  context.assign(whole, context.obj({ Type: 'StructElem', S: 'Document', P: root, K: figures }))
  context.assign(root, context.obj({ Type: 'StructTreeRoot', K: start === 'a list' ? [whole] : whole }))
  doc.catalog.set(N('StructTreeRoot'), root)
  doc.catalog.set(N('MarkInfo'), context.obj({ Marked: true }))
  const snapshot = await extractTagSnapshot(await doc.save())
  check(`picture descriptions are found (${start})`, snapshot.figures.map((f) => `${f.pageIndex}:${f.alt}`).join() === '0:Picture 0,1:Picture (1,2:Picture 2 \\ b', JSON.stringify(snapshot.figures))
  const again = await PDFDocument.load(await restoreTagsAfterSave(await doc.save(), { ...snapshot, figures: snapshot.figures.slice(1) }, 3))
  const left = again.context.enumerateIndirectObjects().map(([, o]) => (o instanceof PDFDict ? o.get(N('Alt')) : undefined))
    .filter(Boolean).map((alt) => alt.decodeText()).sort().join()
  check(`a description that is gone is not in the file (${start})`, left === 'Picture (1,Picture 2 \\ b', left)
}

rmSync(tmp, { recursive: true, force: true })
console.log(failed ? `\n${failed} failed` : '\nAll passed')
process.exit(failed ? 1 : 0)

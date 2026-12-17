#!/usr/bin/env node
// Makes the PDFs the Rust tests read. Everything in them is made up: no real
// names, numbers or documents may ever go into a test file here.
//
//   node scripts/gen-test-fixtures.mjs
//
// The embedded font is Noto Sans (SIL Open Font License, scripts/fonts/OFL.txt)
// under the invented name "Verdanq", a family no machine has installed.
//
// test-pdfs/roundtrip/encrypt-test-aes256.pdf is the sample invoice below,
// encrypted with pypdf so the test vector comes from another implementation:
//
//   python scripts/gen-encrypted-fixture.py
//
// test-pdfs/redaction-glyph/ holds small synthetic pages with fake SSNs.

import { mkdir, readFile, writeFile } from 'node:fs/promises'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import fontkit from '@pdf-lib/fontkit'
import { PDFDocument, PDFName, StandardFonts } from 'pdf-lib'

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const date = new Date('2026-01-01T00:00:00Z')

async function newDoc() {
  const pdf = await PDFDocument.create()
  pdf.setCreationDate(date)
  pdf.setModificationDate(date)
  pdf.setProducer('gen-test-fixtures.mjs')
  return pdf
}

async function save(pdf, file, options) {
  const out = path.join(root, file)
  await mkdir(path.dirname(out), { recursive: true })
  await writeFile(out, await pdf.save(options))
  console.log(file)
}

/** subset: true drops the font's cmap table, so its letters cannot be reused.
 *  subset: false keeps the whole font. The tests need one of each. */
async function customFont(file, subset, title, lines) {
  const pdf = await newDoc()
  pdf.registerFontkit(fontkit)
  const noto = await readFile(path.join(root, 'scripts/fonts/NotoSans-Regular.ttf'))
  const body = await pdf.embedFont(noto, { subset, customName: 'Verdanq' })
  const plain = await pdf.embedFont(StandardFonts.Helvetica)
  const page = pdf.addPage([612, 792])
  page.drawText(title, { x: 72, y: 744, size: 16, font: plain })
  lines.forEach((line, i) => page.drawText(line, { x: 72, y: 680 - 40 * i, size: 12, font: body }))
  page.drawText('Plain Helvetica footer keeps a standard font on the page.', { x: 72, y: 96, size: 10, font: plain })
  await save(pdf, file)
}

await customFont('test-files/hardening/custom-fonts.pdf', true, 'Custom Font Fixture', [
  'CUSTOM TARGET delta keeps embedded glyph metrics intact.',
  'CUSTOM FOLLOWER echo verifies the subset font survives.',
])
await customFont('test-files/hardening/custom-fonts-full.pdf', false, 'Custom Font Full-Embed Fixture', [
  'FULLFONT TARGET golf carries the complete embedded typeface.',
  'FULLFONT FOLLOWER hotel proves faithful re-embed on style edits.',
])

// An invoice with document info and an uncompressed XMP packet, as PDF/A wants.
{
  const pdf = await newDoc()
  pdf.setTitle('Sample invoice 0001')
  pdf.setAuthor('Example Company')
  pdf.setSubject('Made-up invoice for tests')
  pdf.setKeywords(['sample', 'test'])
  pdf.setCreator('gen-test-fixtures.mjs')
  const font = await pdf.embedFont(StandardFonts.Helvetica)
  const page = pdf.addPage([612, 792])
  const lines = ['Invoice 0001', 'From: Example Company', 'To: Sam Sample', 'Widgets, 2 at $5.00', 'Total: $10.00']
  lines.forEach((line, i) => page.drawText(line, { x: 72, y: 720 - 24 * i, size: 12, font }))
  const xmp = `<?xpacket begin="﻿" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
<rdf:Description rdf:about="" xmlns:dc="http://purl.org/dc/elements/1.1/">
<dc:title><rdf:Alt><rdf:li xml:lang="x-default">Sample invoice 0001</rdf:li></rdf:Alt></dc:title>
</rdf:Description></rdf:RDF></x:xmpmeta>
<?xpacket end="w"?>`
  const metadata = pdf.context.stream(new TextEncoder().encode(xmp), { Type: 'Metadata', Subtype: 'XML' })
  pdf.catalog.set(PDFName.of('Metadata'), pdf.context.register(metadata))
  await save(pdf, 'test-files/fidelity/sample-invoice.pdf', { useObjectStreams: false })
}

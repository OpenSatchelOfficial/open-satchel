# Known Limitations

Honest list of what Open Satchel currently can NOT do, why, and the
workaround / future-fix path. Every entry has a code reference so a
future contributor can find the seam.

This file exists because shipping software with quiet limitations is
a marketing-vs-procurement disaster — the user finds out months in
when their gov / hospital review fails and they file a refund. Better
to catalogue the gaps up front.

---

## 1. AES-256 R=5 / R=6 native decryption

**Symptom.** Password-protected PDFs whose `/Encrypt` dict declares
`/V 5 /R 5` or `/V 5 /R 6` open through Open Satchel when `qpdf` is
available on `PATH`. If `qpdf` is not installed, the app surfaces a
precise error explaining that the high-revision AES-256 decrypt
fallback is unavailable.

**Why.** The native Rust decrypt path routes through `lopdf 0.32`,
which covers RC4-family revisions and partial AES-128, but not the
PDF 2.0 algorithm-2.B KDF used by `/R 5` and `/R 6`. Open Satchel now
detects those PDFs and calls a local `qpdf --decrypt` fallback.

**Workarounds (current).**

  1. Install `qpdf` and make sure it is available on `PATH`, then open
     the protected PDF normally.

  2. Re-save the source PDF in Adobe Acrobat with security removed,
     then open the resaved copy in Open Satchel.

**Future fix.** Implement the `/R 5` and `/R 6` KDF directly in Rust
so this fallback no longer depends on an external `qpdf` install.

**Coverage:** Unit tests pin the detector's accuracy for `/R 5`,
`/R 6`, `/R 4`, RC4, and non-encrypted PDFs.

---

## 2. Edited text whose font is not on the computer

**Symptom.** New letters can look slightly different from the text around
them when the PDF's own font does not include those letters and the font
is not installed either. A save is refused, with the letters named, when no
font on the computer has them.

**Why.** A PDF usually carries only the letters it uses. The engine
(`src-tauri/src/pdf_engine/draw_fonts.rs`) picks a font for each letter in
this order: the font the text already has, the same font from the computer,
a similar one, one that covers many languages, and any font on the page that
has the letter. Bold and italic are drawn from the regular letters when the
font has no such style. Every one of these choices is recorded in the save
report.

**Workarounds (current).** Install or import the font the document uses.

---

## 3. Text that runs in two directions on one page

**Symptom.** When a page has text as the page is shown and also text along
its side (a margin note, a chart label), the text along the side gets no
edit box. It can still be searched and redacted.

**Why.** Boxes are measured in one direction for each page
(`src/services/pdfPageView.ts`): the way the page is shown, or the way most
of its text reads when none of it is upright.

**Workarounds (current).** Redact the text and add new text in its place.

---

## 4. PDF/A-1b conversion of CJK / RTL source PDFs

**Symptom.** Converting a Chinese / Arabic / Hebrew PDF to PDF/A-1b
fails veraPDF cross-validation with a font-metrics rule violation.

**Why.** PDF/A-1b's font-embedding requirement applies to every
glyph the document references. Our embedder (Standard 14 paths +
G2 system-resolve) covers Latin-only families. CJK / RTL sources
typically ship a CIDFontType2 font with custom ToUnicode CMap;
embedding those at the byte level requires honoring the CMap
+ /CIDSystemInfo round-trip, which is in scope for D7 Bucket D
(future) but NOT yet implemented.

**Workarounds (current).**

  1. Convert to PDF/A-2b or PDF/A-3b if the receiving archive accepts a
     basic conformance profile. These are the PDF/A conversion profiles
     currently supported by `src/services/pdfAConvert.ts`.

  2. For PDF/A-2u or PDF/A-3u, use Open Satchel to validate only, then
     use an external converter when the archive requires Unicode
     conformance. The UI marks 2u/3u as validate-only in
     `PdfAdvancedDialog.tsx`.

**Future fix.** D7 — implement Identity-H emission + custom
ToUnicode / ActualText coverage for the PDF/A Unicode paths without
breaking the existing A-1b/A-2b/A-3b converter.

---

## What ISN'T listed here

Standard things we *do* support that occasionally get questioned:

- **AES-256 V=5 / R=4 (legacy AES-128).** Supported via lopdf's
  partial /R 4 path.
- **PDF/A-1b conversion of Latin-text sources.** Fully supported,
  cross-validated by veraPDF (`scripts/cross-validate.mjs`).
- **DocMDP-certified PDFs that DON'T need editing.** Open + view
  fine; the B4 enforce-on-load gate only fires when the user
  attempts a destructive save.
- **Bold / italic in custom fonts.** G3 handles all four (regular /
  bold / italic / bold-italic) variants of the resolved system font;
  the hot-take "Open Satchel doesn't do bold" is wrong as of
  2026-04-26.
- **Multi-page redaction.** Tested forensically under 5 encoding
  variants per fixture.

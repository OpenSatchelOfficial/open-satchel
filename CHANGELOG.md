# Changelog

All notable user-visible changes to Open Satchel will be documented here.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/).

## Unreleased

## [0.5.3] - 2026-12-17

### Fixed

- **Redaction landing in the wrong place after a zoom change** - a box drawn
  at one zoom level and saved at another was applied to the wrong part of the
  page, and the save still reported it as verified. Boxes now remember the zoom
  they were drawn at. If you redacted a file with an earlier version and
  changed the zoom before saving, check that file again.
- **Redaction removing more than the box** - covering a number could also
  remove the rest of its line and the line next to it. Only the text under the
  box is removed now. When a page is built in a way that cannot be split
  safely, the whole piece of text still goes, as before.
- A redaction box drawn by hand now centers on the pointer instead of hanging
  below it, and can be dragged in any direction.
- A gradient under a redaction box now flattens the page, so artwork drawn that
  way is removed and not just covered.
- The check after a redaction also looks for the exact text that was removed,
  not only for the line it came from.
- **Signatures called "Cryptographically valid" without a real check** - the
  app compared a hash that anyone could rewrite, so an edited PDF could still
  show as valid. It now checks the signature against the signer's public key.
  If you relied on this panel in an earlier version, check those files again.
- The signature panel no longer says "Trusted CA chain". Open Satchel does not
  check who issued a certificate, and now says so.
- The signature panel points out when something was added to the file after it
  was signed, and says "Not checked" for signature types it cannot read.
- Adding, copying or moving pages in a certified file is now refused, like other
  changes that break its signature. A signed file gets the usual warning.
- Genuine signatures that use SHA-384 or SHA-512 no longer show as modified.
- **Pages lost on save** - some PDFs that another program had added pages to
  opened with too few pages, and rearranging and saving removed the rest.
- **The wrong page deleted on a second save** - deleting a page, saving,
  editing and saving again could remove another page. Rotations and drawn
  shapes could also be applied twice.
- Dragging pages into a new order is now saved. Before, the save said it worked
  and kept the old order.
- **Find did not search the PDF's own text** - Ctrl+F and the magnifier only
  looked at text added in the app. They now search the whole document, mark
  every match on the page and scroll to the current one.
- **Two search boxes on Ctrl+F** - there is one search panel now. Ctrl+F,
  Ctrl+H, the magnifier, the ribbon and the command palette all open it.
- **The end of a heading cut off on save** - adding a few letters to a single
  line of text could remove its last word from the saved file. The box now
  grows with the text. A line too long for the page is saved on more than one
  line, with every word.
- **Lines saved on top of each other** - in PDFs that store a line in several
  pieces, editing a paragraph could save all of its lines in the place of the
  first one. In some files the edited text also came out far too large. Every
  line now keeps its place and size.
- **Edited text in the wrong place** - in PDFs saved from Chrome and some other
  programs, text that had to be drawn again landed somewhere else on the page,
  small and upside down. It now stays where it was.
- **Text after a small picture deleted** - changing a word on a page that has a
  picture built into its content could remove everything after the picture.
- **Underline cutting off the line above** - underlining or striking through a
  paragraph painted a box around it that was too large, and could hide half of
  the line above it or the top of a table below it.
- **Text on the page wiped by bold** - on some PDFs, making a word bold removed
  the rest of the page's text when saving.
- **Text typed during a save was lost** - it stays now, and the tab stays marked
  as unsaved until the next save.
- **Unsaved work dropped without asking** - closing a tab or the window, and
  installing an update, now ask first: Save, Don't save or Cancel.
- Opening a file that is already open with unsaved changes no longer replaces
  those changes with the copy on disk.
- **Password removed by undo** - undo right after opening a protected PDF could
  drop the password from the next save. The password now stays.
- **Author and title left behind** - "Wipe metadata" in Find & Redact did
  nothing when there was nothing else to save. If you used it on a file with an
  earlier version, check that file's properties again.
- **Redaction turning a page into a picture** - in some PDFs, redacting one
  word saved the whole page as an image. It looked the same, but its text could
  no longer be searched, copied or edited. Only the covered text goes now.
- **Old text still on the page after an edit** - in the same kind of PDF, text
  you had changed was only covered, so search and copy still found it. Now only
  the new text is there. To remove text from a file for good, use Redact.
- **Fonts changing with bold, italic or underline** - text keeps its own font,
  size and place. Letters the PDF's font does not include are drawn with the
  same font from your computer, or with the closest one that has them.
- **Letters such as Ł stopping a save** - they can be typed into any paragraph
  now, also one of several lines.
- **The wrong line changed** - editing one of several equal texts on a page
  changed the first one and removed the others. Only the one you edit changes.
- **The line above removed** - some edits also deleted the line just above. It
  stays now.
- **Bold and italic words turned plain** - changing anything in a paragraph
  saved all of it in one style. Bold, italic and underlined words now keep their
  look, also when you move the paragraph or use Replace.
- Replace all no longer throws away text you typed since the last save, and it
  works when you use it twice before saving. A longer word also keeps its line
  in one piece instead of dropping the last word onto the line below.
- **B, I and U in the ribbon changed the whole paragraph** - with words
  selected, they now change only those words. So do size and color.
- **Underlines that could not be taken off** - an underline or strikethrough
  that is already in the file can now be removed. Underlines in files made by
  browsers and Word are recognized too.
- **Scrolling did not change the page** - the page you scroll to is now the one
  you edit. Before, you had to click its picture on the left first.
- **Edits out of view** - changes you have not saved yet stay visible when you
  go to another page or pick another tool.
- **Two clicks to start typing** - one click puts the cursor where you clicked.
- **Text that looked different while editing** - some fonts, such as Arial,
  were shown wider than they are on the page, and the first line could slip out
  of view.
- **Moving a paragraph** - the first try could let go of it halfway.
- **PDF/A without bookmarks** - converting a file now keeps its bookmarks. The
  report says so when one had to be changed. "Auto-Fix Issues" no longer removes
  more than the problems it lists.
- **Missing letters on the screen** - on some graphics cards, pages showed
  words with letters cut off or left out. The files were fine.
- After a page was deleted, the page list could mark the wrong page and jump to
  the wrong one.
- **Tools using the wrong page** - after you deleted or moved a page, Crop and
  Read Aloud could work on another page than the one in view until you saved. So
  could Page Size after a delete.
- **Changes saved on the wrong page** - if you deleted a page and then rotated,
  resized or drew on a later one, saving put that change on another page.
- **Signed copies that would not open** - signing a file after drawing on it or
  after rotating, moving or deleting pages could give a damaged copy.
- **Form fields only worked in Read** - text boxes and tick boxes can now be
  clicked while selecting and while editing text.
- **Text on turned pages** - text on a page that is turned, or that you turn
  yourself, can now be edited, moved and redacted.
- **Passwords with accents** - a password such as "pässwörd" now locks and opens
  a file.
- **PDF/A with pictures** - converting a file that has pictures no longer fails.
- **Deleted pages still in the file** - the text of a page you deleted could
  stay in the saved file, not shown but still there, if a link, a bookmark or a
  form field pointed to it. Extract, Split, Merge and Insert could take other
  pages along in the same way. Only the pages you see are saved now. If you
  shared a file made like that with an earlier version, make it again from the
  original.
- **Bookmarks and links that stopped working** - after moving, inserting or
  copying a page, bookmarks, links and named places led nowhere, and form fields
  could stop working. They stay with their page now.
- **Files that could not be saved after a delete** - removing the larger part of
  a file was taken for an error, and the save was refused.
- **Page numbers, Bates numbers, bookmarks, links and comments on the wrong
  page** - after you deleted or moved a page, these windows still counted the
  old way until you saved. Form Designer, Auto-detect Fields, named places and
  Snip & Pin did too.
- **New and copied pages** - a page you add or copy can be used right away, with
  every tool. What you change on a copy goes to the copy and not to the first
  page. Pages added or replaced from another PDF show up too.
- **Forms that stopped working** - on pages made with Duplicate, Extract, Split,
  Merge or Insert, the form fields were there but could not be filled in. They
  work now. If two files use the same name for a field, one gets a new name, so
  each keeps its own answer.
- **Links and bookmarks to deleted pages** - they led nowhere. They now go when
  the page goes. A bookmark that has others under it stays as their heading.
- Links that use a name instead of a page number now work in extracted, split
  and merged files.
- **Auto-detect Fields** - it took round letters for tick boxes and missed most
  of the real ones.
- **Paragraphs that opened one line at a time** - in many PDFs each line was a
  box of its own, so text could not move on to the next line. Lines that belong
  together now open as one paragraph.
- **Unsaved changes left out** - Extract, Split, the PDF to Word, Excel,
  PowerPoint, text and picture windows, Flatten and Compare used the file as it
  was last saved. They now use what you see.
- **Form fields changed by every save** - saving set the text of all form fields
  to the same font at size 10. A field keeps its own size now.
- **Form fields shown twice** - the text in a filled field was drawn over itself.
- **Redaction refused** - a page could not be redacted when a link on another
  page pointed to it.
- **Sticky notes that stopped a save** - with a note on a page that had no
  comments yet, the whole file could not be saved. After opening a file again,
  its notes only showed if every page had one. Both work now, and notes you did
  not change stay exactly as they are in the file.
- **Brackets and accents in notes and titles** - a note such as "ok :)" was gone
  after saving, and letters such as Ł came out wrong. The same goes for bookmark
  titles, picture descriptions, page labels and links.
- **Comments missing from the list** - in some files only one comment was listed
  when several pages had one. Replies and status changes go to the right one.
- **Picture descriptions** - after a page was deleted or moved, the descriptions
  that screen readers use could be lost or end up on another page.
- **"Move to page"** - the button closed its own list before you could pick a
  page.
- The page total at the bottom no longer counts deleted pages.
- PDF to Word, Compress and Extract Text open their own window. Before, they
  opened Metadata.
- Headers and footers are no longer added a second time on every save.
- Canceling Save As no longer applies redactions to the open document or clears
  its undo history.
- Undo only changes the tab you are looking at. In a box you type in, such as
  Find, Ctrl+Z undoes your typing there.
- The cursor stays where it was after Ctrl+S.
- **Intel Macs got the wrong page engine** - the Intel Mac download came with the
  engine file for Apple chips, so the parts that need it could not use it. It
  now comes with the right one.

### Changed

- Replace can now change a single match in the PDF's own text, not only all of
  them at once.

## [0.5.2] - 2026-06-28

### Fixed

- **Update flow** - the in-app updater could download a new version but leave
  the app running the old one, with the toast stuck on "Installing..." when
  the installer handoff did not exit the app on its own. The updater now stages
  the download and shows a clear "Update downloaded - Restart to finish" prompt
  with a Restart button, so completing an update is always one click and never
  stalls silently. The app no longer restarts on its own, so an update can
  never close the app while you have unsaved work.

## [0.5.1] - 2026-06-28

### Fixed

- **App icon** - the Windows executable and taskbar icon was blank/generic on
  high-DPI displays because the bundled `.ico` carried only a single 32×32
  image. Regenerated the full icon set (16/24/32/48/64/256) from the brand
  mark so the icon renders crisply at every size. Same artwork, no design
  change. Existing 0.5.0 installs receive this via the auto-updater.

## [0.5.0] - 2026-06-27

Everything since the `0.1.x` public releases: a full document-integrity
hardening pass, an adversarial red/blue testing gauntlet, and the
accessibility + format-conformance work - folded into the public build.

### Redaction you can trust

- **Legal Guarantee** permanent redaction - marked pages flatten to a
  secured image so the underlying content is destroyed at the pixel
  level, and the result is verified by an independent render engine.
- Closed two redaction blind spots found by adversarial testing:
  **glyph-procedure** secrets (Type3 / Form-XObject / image-mask text)
  and **raw vector-graphics** secrets (paths drawn without a font or
  image) are now detected and removed, not merely covered. When a
  redaction overlaps that kind of content the affected page is
  rasterized so nothing recoverable survives.
- A redaction that removes nothing can no longer report success - the
  permanence check fails closed.
- Optional **metadata scrub** offered right after a redaction save
  (author, producer, title, dates, XMP).

### Accessibility (PDF/UA)

- **PDF/UA 9/9** - figures, links, and form fields pass PAC 2024 and
  veraPDF with zero errors.
- Tagged-PDF structure (headings, lists, tables, figures, links, form
  fields) is **preserved on edit-save** in the common cases instead of
  being flattened.

### Format conformance

- **Chinese → PDF/A-1b** (Simplified Chinese, TrueType): veraPDF-clean
  output with selectable text, backed by a bundled Noto Sans SC subset.

### Editing & engine

- True in-place text rewrite, per-selection rich-text formatting, and
  opt-in auto-layout reflow with a live preview (including cross-page
  and linked-block overflow).
- Font substitution / embedding and OCR-text editing, with an honest
  **degradation channel**: when a save can't be done losslessly the app
  records exactly what was approximated rather than failing silently.
- Certificate-based (public-key) PDF encryption now runs through a
  pure-Rust CMS envelope builder.
- pdfium is bundled (V8-free build) and binds with zero setup in the
  packaged app; cross-platform CI is green for the engine.

### Notes

- The auto-updater (signed updates via GitHub Releases, with in-app and
  About-dialog controls) from 0.1.1 is unchanged.
- The vector-graphics redaction safeguard rasterizes a page when a
  redaction overlaps vector content (charts, table borders,
  signatures) - that page loses selectable text. Use it knowingly.
- Tagged-PDF edit-save still flattens an element you directly edit, and
  CJK PDF/A is scoped to Simplified Chinese / TrueType. See
  [docs/KNOWN-LIMITATIONS.md](docs/KNOWN-LIMITATIONS.md).

## [0.1.1] - 2026-05-27

### Added

- In-app update controls in Preferences so users can manually check for,
  download, and install signed releases without leaving Open Satchel.
- Signed Tauri auto-updates via GitHub Releases, including startup
  update checks, an About-dialog manual update flow, updater artifact
  generation, and a release workflow that uploads `latest.json`.

## [0.1.0] - 2026-05-21

Initial public release of Open Satchel.

A local-first, no-paywall desktop file editor built on Tauri 2, Rust,
and React. PDF-focused for this release, with Word / Excel / PowerPoint
round-trips via the LibreOffice headless sidecar.

### Highlights

- **PDF editing** - text edits (inline and structural), paragraph
  reflow, image manipulation (move, scale, rotate, crop), page
  management (insert, delete, reorder, rotate), watermarks,
  headers / footers, page labels, and bookmarks.
- **Signing** - visible and invisible signatures with RFC 3161
  timestamps, PKCS#11 / smart-card / HSM support, /DocMDP certified
  signatures, and long-term validation (LTV) groundwork.
- **Redaction** - rasterized redactions, pattern-based search
  (SSN, credit card, custom regex), and an audit trail of removed
  text plus structure.
- **Forms** - fill, edit, design, and flatten AcroForms with a
  Unicode-aware fallback font.
- **OCR** - Tesseract.js on first use; languages download on demand.
- **Accessibility** - PDF/UA-1 tagging and reading-order tooling.
- **Compliance** - PDF/A-1b output and veraPDF-validated round-trips.
- **Security** - local-only by default. The only network calls are
  opt-in (TSA / OCSP during signing) or one-time (OCR language
  model download). See [PRIVACY.md](PRIVACY.md).
- **Commercial license activation** - offline Ed25519 JWT
  verification. Editions are feature-identical; the license only
  changes the displayed edition label and legal terms.

### Known limitations

See [docs/KNOWN-LIMITATIONS.md](docs/KNOWN-LIMITATIONS.md). Highlights:

- Unsigned installers - code signing is pre-1.0 work.
- AES-256 R=5/R=6 decryption currently uses a local `qpdf` fallback.
- Native Word / Excel / PowerPoint engines remain on the roadmap;
  today those formats round-trip via the LibreOffice sidecar
  (~60% fidelity vs MSO).

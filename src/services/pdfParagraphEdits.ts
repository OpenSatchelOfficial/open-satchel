// Apply paragraph-level text edits to PDF bytes on save.
//
// Architecture: EditableParagraphLayer (UI) stores edits of the form
//   { paragraphId, bbox, originalText, newText, fontSize, fontName }
// per page, in `_paragraphEdits` on PdfPageState. This service consumes
// those edits and produces new PDF bytes.
//
// Strategy (matches Acrobat's block-level repaint):
//   1. Draw a white rectangle covering the paragraph bbox — obliterates
//      the original glyphs in the saved PDF, regardless of font encoding.
//   2. Draw the new text inside the rect using a system-available
//      fallback font (Helvetica by default; user-configurable in M2+).
//      We manually wrap lines to fit the original bbox width, preserving
//      the original layout as closely as a fallback font allows.
//
// Trade-offs:
//   - Simpler than in-place content-stream rewriting and not dependent on
//     the original font being present.
//   - Substituted text won't match original font metrics exactly (same
//     complaint Acrobat users have with its fallback to Minion Pro).
//   - For paragraphs where the original font is available (M2 font
//     import), we skip the whiteout and use the real embedded font.

import {
  PDFDocument,
  StandardFonts,
  concatTransformationMatrix,
  popGraphicsState,
  pushGraphicsState,
  rgb,
  type PDFFont,
  type PDFPage,
} from 'pdf-lib'
import fontkit from '@pdf-lib/fontkit'
import type { PDFDocumentProxy } from 'pdfjs-dist'
import {
  parseContentStream,
  applyTextReplacement,
  getPageContentLayout,
  patchPageContentStreams,
  encodeTextToBytes,
} from './contentStreamParser'
import {
  builtInFamilyFor,
  isStandard14Family,
  primaryFamily,
  resolveSystemFont,
  UnencodableReplacementError,
  WIDE_FONTS,
  winAnsiUncoveredCodepoints,
  type ResolvedFont,
} from './pdfFontResolution'
import type { PdfLayoutRole } from './pdfLayoutIntelligence'
import type { ParagraphBox } from './pdfParagraphs'
import { matrixFromView, operatorsInView, pointAt, type PageView } from './pdfPageView'
import { substitutionDetail } from './saveDegradations'
import type { SaveDegradationCollector } from './saveDegradations'

export type TextAlign = 'left' | 'center' | 'right' | 'justify'

/** One run of character-level-uniform text inside a paragraph. Used for
 *  Acrobat-style per-selection formatting: a box can hold several runs
 *  with different bold/italic/underline/strike/color/size, and only the
 *  selected run(s) change when the user clicks Bold etc. Any omitted
 *  field falls back to the paragraph default (the flat fields on
 *  ParagraphEdit). Font family / alignment / line-spacing are NOT
 *  per-run — they stay paragraph-level. */
export interface StyledRun {
  text: string
  bold?: boolean
  italic?: boolean
  underline?: boolean
  strikethrough?: boolean
  /** Text color hex; falls back to the edit's `color`. */
  color?: string
  /** Font size in pt; falls back to the edit's `fontSize`. */
  fontSize?: number
}

export interface ParagraphEdit {
  paragraphId: string
  /** Paragraph bbox in pdfjs viewport coords (top-left origin, scale=1). */
  bbox: { x: number; y: number; width: number; height: number }
  /** Optional bbox used only for removing/masking the original glyphs.
   *  Style auto-grow and user resizing can make `bbox` larger so the
   *  replacement text has room to draw, but the source whiteout must stay
   *  on the original glyph bounds or it can erase neighboring paragraphs. */
  maskBbox?: { x: number; y: number; width: number; height: number }
  /** The box of the original text itself. `maskBbox` can be wider, to cover old
   *  underlines, and must not decide which text is removed from the file. */
  sourceBbox?: { x: number; y: number; width: number; height: number }
  /** Runtime marker for Add Text boxes created by the paragraph editor.
   *  These start with no source PDF glyphs, so save draws only the new
   *  text and never treats the box as an original paragraph to erase. */
  isNewTextBox?: boolean
  /** True when this edit should draw replacement text without masking
   *  source content. Used by Add Text boxes, which are overlays rather
   *  than edits of an existing PDF text run. */
  skipSourceMask?: boolean
  originalText: string
  newText: string
  /** Font size from the original paragraph (PDF user-space units). */
  fontSize: number
  /** Text color hex (sampled from canvas — white on dark bg, black on light). */
  color?: string
  /** Background color hex (sampled from canvas — used for the "whiteout"
   *  rect which is actually whatever-color-the-background-is to blend in). */
  backgroundColor?: string
  /** Resolved CSS font family from the original paragraph's pdfjs
   *  styles map (e.g. "'Helvetica', -apple-system, ..."). Used by the
   *  save pipeline to look up a matching installed system font for
   *  re-embedding; null/missing → Helvetica Standard fallback. */
  fontFamily?: string
  /** True when the original paragraph was bold/heading; save picks a
   *  bold variant of the fallback font to preserve visual weight. */
  bold?: boolean
  /** True when the original paragraph was italic. */
  italic?: boolean
  /** Draw an underline decoration under each emitted replacement line. */
  underline?: boolean
  /** Draw a strikethrough decoration through each emitted replacement line. */
  strikethrough?: boolean
  /** Alignment within the paragraph bbox. Default 'left'. 'justify' spreads
   *  intra-word space to fill the line width (last line left-aligned). */
  align?: TextAlign
  /** Line spacing multiplier (browser-style). 1.0 = baseline-touching,
   *  1.2 = default body-text leading, 1.5 / 2.0 = wide. The bake path
   *  multiplies fontSize × lineHeight to derive the TL (text-leading)
   *  emit between baked lines. Undefined → engine default 1.2. */
  lineHeight?: number
  /** pdfjs TextLayer indices of every item that belongs to this paragraph. */
  itemIndices?: number[]
  /** Original text for each item — same length as itemIndices. */
  itemOriginalTexts?: string[]
  /** User-dragged displacement from the original bbox, in viewport
   *  (scale=1) coordinates. Only the draw position moves; blanking and
   *  masking still happen at the original bbox so ghost text is removed
   *  from the spot it started, and the new text appears wherever the user
   *  dropped it. dy is positive-down (viewport convention); save converts
   *  to PDF user-space. */
  positionDelta?: { dx: number; dy: number }
  /** Paragraph delete/reflow policy. Undefined/default is `fixed`,
   *  matching Acrobat-style text-box edits: blank or redraw this
   *  paragraph in place without moving neighboring page content.
   *  `flow` is reserved for explicit "delete and close gap" body-text
   *  commands; `linked` is for chain layout that manages its own flow. */
  flowBehavior?: 'fixed' | 'flow' | 'linked'
  /** Layout intelligence snapshot from the paragraph clusterer. Save-time
   *  reflow treats `layoutSafeForAutoReflow === false` as a hard stop. */
  layoutRole?: PdfLayoutRole
  layoutSafeForAutoReflow?: boolean
  layoutFlowId?: string
  layoutReasons?: string[]
  /** Session 5 (R5a): the clusterer's DETECTED alignment for the source
   *  paragraph. 'left' means positively classified left; undefined means
   *  the edit never saw layout metadata (the save seam then enriches it
   *  or records layout.enrichment_unavailable). Distinct from `align`,
   *  which is the alignment the DRAW uses (user-chosen, or attached by
   *  the save seam when it routes/preserves detected alignment). */
  layoutDetectedAlign?: TextAlign
  /** §5b: mirrors PdfParagraphLayout.weakCenterEvidence — the source
   *  paragraph is a lone display line that LOOKS visually centered but
   *  the detector had no confident claim (layoutDetectedAlign undefined).
   *  A width-changing edit on such a paragraph (in a display-line role)
   *  records layout.alignment_weak_evidence instead of shipping a broken
   *  center silently. undefined = no weak hint (the common case). */
  layoutWeakCenterEvidence?: boolean
  /** Session 5 (R5b): mirrors ParagraphBox.fontFamilyIsGenericFallback —
   *  the source paragraph's font is embedded but its family name is
   *  unrecoverable, so `fontFamily` is a generic fallback stack, NOT a
   *  faithful Standard-14 alias. The overlay font resolution records
   *  the substitution loudly for these. false = positively known
   *  recovered/unembedded; undefined = unknown (enrichment fills it). */
  fontFamilyIsGenericFallback?: boolean
  /** User-visible post-save note when auto-layout was requested but
   *  blocked for a complex/ambiguous layout region. */
  layoutWarning?: string
  /** Set when a line is too long for the page even in a wider box: the width at
   *  which save breaks it into more lines. No text is ever cut off. */
  wrapAtWidth?: number
  /** The box as it was before typing made `bbox` larger. Every change starts
   *  from it again, so the box also shrinks back. */
  grownFrom?: { x: number; y: number; width: number; height: number }
  /** True when the user changed any style field (fontSize, color,
   *  fontFamily, bold, italic, align) vs the paragraph's original
   *  pdfjs-detected values. Rewrite-safe style changes such as font
   *  size and fill color are handled by the true text rewrite path;
   *  layout/font-resource changes may still require overlay bake. */
  styleChanged?: boolean
  /** True when a style/layout edit needs a fresh draw path because it
   *  cannot be expressed by rewriting the existing text run in place. */
  requiresOverlay?: boolean
  /** Rich-text character runs. When present and *mixed*, this is the
   *  source of truth for the paragraph's content + per-run character
   *  styling, and `newText` mirrors `runs.map(r => r.text).join('')`.
   *  `runsNeedOverlay` says whether such text can be saved in place. When
   *  absent or uniform, the flat fields above drive rendering exactly as
   *  before. */
  runs?: StyledRun[]
  /** The same for `originalText`, with every field filled in. Only there when the
   *  words of the paragraph do not all look the same in the file. */
  sourceRuns?: StyledRun[]
  /** Distance between the lines in the file, as a multiple of the font size. A
   *  redraw uses it unless the user chose a line spacing. */
  sourceLineHeight?: number
}

/** Concatenated text of a run list — kept in sync with `edit.newText`. */
export function concatRuns(runs: StyledRun[]): string {
  return runs.map((r) => r.text).join('')
}

/** Resolve a run's effective style against the paragraph defaults, as a
 *  comparison key. Two runs with the same key render identically. */
function runStyleKey(run: StyledRun, edit: ParagraphEdit): string {
  return [
    run.bold ?? edit.bold ?? false,
    run.italic ?? edit.italic ?? false,
    run.underline ?? edit.underline ?? false,
    run.strikethrough ?? edit.strikethrough ?? false,
    (run.color ?? edit.color ?? '').toLowerCase(),
    Math.round((run.fontSize ?? edit.fontSize ?? 0) * 100),
  ].join('|')
}

interface Letter {
  c: string
  look: string
}

function lettersPerLine(runs: StyledRun[], edit: ParagraphEdit): Letter[][] {
  const lines: Letter[][] = [[]]
  for (const run of runs) {
    const look = runStyleKey(run, edit)
    for (const c of run.text) {
      if (c === '\n') lines.push([])
      else lines[lines.length - 1].push({ c, look })
    }
  }
  return lines
}

const isVisible = (letter: Letter): boolean => letter.c.trim() !== ''

/** True when two lists of runs spell the same text and look the same. */
export function runsLookTheSame(a: StyledRun[], b: StyledRun[], edit: ParagraphEdit): boolean {
  if (concatRuns(a) !== concatRuns(b)) return false
  const [before, after] = [lettersPerLine(a, edit).flat(), lettersPerLine(b, edit).flat()]
  return before.every((letter, i) => !isVisible(letter) || letter.look === after[i].look)
}

/** True when a changed line has a look that the engine cannot give it in place.
 *  It writes the new text into the piece next to it that looks the same, and
 *  leaves the rest of the line as it is (`new_texts` in line_pieces.rs). */
function lineNeedsOverlay(before: Letter[], after: Letter[]): boolean {
  const shorter = Math.min(before.length, after.length)
  let head = 0
  while (head < shorter && before[head].c === after[head].c) head++
  let tail = 0
  while (tail < shorter - head && before[before.length - 1 - tail].c === after[after.length - 1 - tail].c) tail++
  const oldEnd = before.length - tail
  const newEnd = after.length - tail
  const changed = (from: Letter[], to: Letter[]) =>
    from.some((letter, i) => isVisible(letter) && letter.look !== to[i].look)
  if (changed(before.slice(0, head), after) || changed(before.slice(oldEnd), after.slice(newEnd))) return true
  const typed = after.slice(head, newEnd).filter(isVisible)
  if (typed.length === 0) return false
  const beside = [
    before.slice(head, oldEnd).find(isVisible),
    before.slice(0, head).reverse().find(isVisible),
    before.slice(oldEnd).find(isVisible),
  ]
  return !beside.some((letter) => letter && typed.every((t) => t.look === letter.look))
}

/** True when the words of an edit look different from each other in a way that
 *  only a redraw can show. A bold word that was bold in the file does not need
 *  one: it stays what it is. */
export function runsNeedOverlay(edit: ParagraphEdit): boolean {
  const source = edit.sourceRuns
  if (!source) return editCarriesRunStyling(edit)
  const runs = edit.runs?.length ? edit.runs : [{ text: edit.newText }]
  if (concatRuns(source) !== edit.originalText || concatRuns(runs) !== edit.newText) return true
  const hasLines = [...source, ...runs, edit].some((r) => r.underline || r.strikethrough)
  if (runsLookTheSame(source, runs, edit)) {
    // Lines under the text are drawn apart from it, and do not move with it.
    return hasLines && !!edit.positionDelta && (edit.positionDelta.dx !== 0 || edit.positionDelta.dy !== 0)
  }
  if (hasLines) return true
  const before = lettersPerLine(source, edit)
  const after = lettersPerLine(runs, edit)
  if (after.length > before.length) {
    // Extra lines all go in the font that the last line starts with.
    const last = before.length - 1
    const looks = [...before[last], ...after.slice(last).flat()].filter(isVisible).map((l) => l.look)
    if (new Set(looks).size > 1) return true
  }
  return before.some((line, i) => lineNeedsOverlay(line, after[i] ?? []))
}

/** How the paragraph looks in the file, for an edit of it. */
export function sourceLookOf(
  para: Pick<ParagraphBox, 'runs' | 'bold' | 'italic' | 'color' | 'fontSize' | 'lines'> & { isNewTextBox?: boolean },
): Pick<ParagraphEdit, 'sourceRuns' | 'sourceLineHeight'> {
  if (para.isNewTextBox) return {}
  const tops = (para.lines ?? []).map((line) => line.y + line.fontSize)
  const steps = tops.slice(1).map((top, i) => (top - tops[i]) / para.fontSize).sort((a, b) => a - b)
  const step = steps[steps.length >> 1]
  return {
    ...(para.runs?.length
      ? {
          sourceRuns: para.runs.map((run) => ({
            text: run.text,
            bold: run.bold ?? para.bold,
            italic: run.italic ?? para.italic,
            underline: run.underline ?? false,
            strikethrough: run.strikethrough ?? false,
            color: run.color ?? para.color,
            fontSize: run.fontSize ?? para.fontSize,
          })),
        }
      : {}),
    ...(step >= 0.9 && step <= 2 ? { sourceLineHeight: Math.round(step * 1000) / 1000 } : {}),
  }
}

/** The runs after part of their text is replaced. New text looks like the first
 *  letter it stands in for. */
export function replaceInRuns(
  runs: StyledRun[],
  changes: { start: number; end: number; text: string }[],
): StyledRun[] {
  const out: StyledRun[] = []
  const add = (look: StyledRun | undefined, text: string) => {
    if (!text) return
    const last = out[out.length - 1]
    const { text: _, ...style } = look ?? { text: '' }
    const { text: __, ...before } = last ?? { text: '' }
    if (last && JSON.stringify(before) === JSON.stringify(style)) last.text += text
    else out.push({ ...style, text })
  }
  let at = 0
  for (const run of runs) {
    const end = at + run.text.length
    let from = at
    for (const change of changes) {
      if (change.start >= at && change.start < end) {
        add(run, run.text.slice(from - at, change.start - at))
        add(run, change.text)
      }
      if (change.end > from && change.start < end) from = Math.min(end, change.end)
    }
    add(run, run.text.slice(from - at))
    at = end
  }
  return out
}

/** Whether all of the text of a paragraph is bold, underlined and so on. */
export function styleOfWholeText(
  style: Pick<ParagraphEdit, 'bold' | 'italic' | 'underline' | 'strikethrough' | 'runs'>,
): { bold: boolean; italic: boolean; underline: boolean; strikethrough: boolean } {
  const runs = (style.runs ?? []).filter((run) => run.text.trim() !== '')
  const all = (field: 'bold' | 'italic' | 'underline' | 'strikethrough') =>
    runs.length > 0 ? runs.every((run) => run[field] ?? style[field] ?? false) : Boolean(style[field])
  return { bold: all('bold'), italic: all('italic'), underline: all('underline'), strikethrough: all('strikethrough') }
}

/** True when the edit carries 2+ runs that don't all share one effective
 *  style — i.e. genuine per-selection formatting. */
export function paragraphHasMixedRuns(edit: ParagraphEdit): boolean {
  const runs = edit.runs
  if (!runs || runs.length <= 1) return false
  const first = runStyleKey(runs[0], edit)
  return runs.some((r) => runStyleKey(r, edit) !== first)
}

/** The edit is drawn again with a look of its own for some of the words, in lines
 *  that the save breaks where the box ends. */
export function isRedrawnInRuns(edit: ParagraphEdit): boolean {
  return runsNeedOverlay(edit) || (edit.requiresOverlay === true && editCarriesRunStyling(edit))
}

/** True when the edit carries any explicit per-run character styling. */
export function editCarriesRunStyling(edit: ParagraphEdit): boolean {
  return (
    !!edit.runs &&
    edit.runs.some(
      (r) =>
        r.bold !== undefined ||
        r.italic !== undefined ||
        r.underline !== undefined ||
        r.strikethrough !== undefined ||
        r.color !== undefined ||
        r.fontSize !== undefined,
    )
  )
}

/** Also true when the lines are in the file and the edit takes them away. */
export function paragraphStyleHasDecoration(
  style: Pick<ParagraphEdit, 'underline' | 'strikethrough' | 'runs' | 'sourceRuns'>,
): boolean {
  return Boolean(
    style.underline ||
    style.strikethrough ||
    [...(style.runs ?? []), ...(style.sourceRuns ?? [])].some((run) => run.underline || run.strikethrough),
  )
}

/** The box to paint over, so that an old underline goes with its text. The text
 *  box ends 0.2 of the font size below the baseline, and an underline can sit a
 *  little lower. Any wider, and it hides the lines above and below. */
export function expandParagraphBboxForDecorationMask(
  bbox: ParagraphEdit['bbox'],
  fontSize: number,
  pageSize?: { w?: number; h?: number } | null,
): ParagraphEdit['bbox'] {
  // Add Text boxes have nothing under them to cover.
  if (bbox.width <= 0 || bbox.height <= 0) return bbox
  const pad = Math.max(1, fontSize * 0.15)
  const x0 = Math.max(0, bbox.x - pad)
  const maxX = pageSize?.w && pageSize.w > 0 ? pageSize.w : Number.POSITIVE_INFINITY
  const maxY = pageSize?.h && pageSize.h > 0 ? pageSize.h : Number.POSITIVE_INFINITY
  const x1 = Math.min(maxX, bbox.x + bbox.width + pad)
  const y1 = Math.min(maxY, bbox.y + bbox.height + pad)
  return {
    x: x0,
    y: bbox.y,
    width: Math.max(0, x1 - x0),
    height: Math.max(0, y1 - bbox.y),
  }
}

/** Where the text of an edit was before. */
function sourceBoxOf(edit: ParagraphEdit): ParagraphEdit['bbox'] {
  return edit.sourceBbox ?? edit.maskBbox ?? edit.bbox
}

/** Measured from the old text, so doing it twice changes nothing. */
export function expandParagraphEditMaskForDecorations(
  edit: ParagraphEdit,
  pageSize?: { w?: number; h?: number } | null,
  sourceBbox: ParagraphEdit['bbox'] = sourceBoxOf(edit),
): ParagraphEdit {
  if (edit.skipSourceMask || !paragraphStyleHasDecoration(edit)) return edit
  return {
    ...edit,
    sourceBbox,
    maskBbox: expandParagraphBboxForDecorationMask(sourceBbox, edit.fontSize, pageSize),
  }
}

/** Normalize an edit after its `runs` change: re-derive `newText` from them.
 *  Returns a new edit object (does not mutate the input). No-op when there
 *  are no runs. */
export function syncRunsToEdit(edit: ParagraphEdit): ParagraphEdit {
  if (!edit.runs || edit.runs.length === 0) return edit
  return { ...edit, newText: concatRuns(edit.runs) }
}

export interface ApplyParagraphOptions {
  /** Fallback system font for substitution when the original isn't available. */
  fallbackFont?: keyof typeof StandardFonts
  /** What the boxes are measured in (pdfPageView.ts). */
  view?: PageView
  /**
   * Optional pdfjs document for the content-stream rewrite + whiteout
   * fallback path. When provided, we ask applyTextEditsToBytes to blank
   * the original content-stream ops before we draw the replacement, so
   * pdfjs can't extract ghost text on subsequent edits.
   */
  pdfjsDoc?: PDFDocumentProxy | null
  /**
   * Skip system-font resolution/embedding and draw every paragraph in the
   * Standard-14 fallback family instead. Used as a crash-safe retry: pd-lib's
   * fontkit can throw "Cannot read properties of undefined (reading 'tables')"
   * at save time on certain system fonts; the caller retries with this set so
   * the save still succeeds (Standard-14 substitution) rather than aborting.
   */
  forceStandardFonts?: boolean
  /** Session-1 degradation channel: pd-lib-path font fallbacks record
   *  here instead of degrading silently. (The Rust engine records its
   *  own bake-time substitutions — this covers the LEGACY path, which
   *  only runs when the engine didn't.) */
  collector?: SaveDegradationCollector
}

function hexToRgb01(hex: string | undefined): { r: number; g: number; b: number } {
  if (!hex || !hex.startsWith('#') || (hex.length !== 7 && hex.length !== 4)) {
    return { r: 0, g: 0, b: 0 }
  }
  let h = hex.slice(1)
  if (h.length === 3) h = h.split('').map((c) => c + c).join('')
  return {
    r: parseInt(h.slice(0, 2), 16) / 255,
    g: parseInt(h.slice(2, 4), 16) / 255,
    b: parseInt(h.slice(4, 6), 16) / 255,
  }
}

/** Break text into lines that fit within maxWidth when rendered in `font` at `size`. */
function wrapLines(text: string, font: PDFFont, size: number, maxWidth: number): string[] {
  // Preserve explicit newlines; wrap each paragraph-line separately.
  const paragraphs = text.split('\n')
  const out: string[] = []
  for (const para of paragraphs) {
    if (para.length === 0) {
      out.push('')
      continue
    }
    const words = para.split(/(\s+)/) // keep whitespace groups for round-trip spacing
    let current = ''
    for (const w of words) {
      const candidate = current + w
      const width = font.widthOfTextAtSize(candidate, size)
      if (width <= maxWidth || current.length === 0) {
        current = candidate
      } else {
        out.push(current.trimEnd())
        current = w.trimStart()
      }
    }
    if (current.length > 0) out.push(current)
  }
  return out
}

function drawTextDecorations(
  pdfPage: PDFPage,
  edit: ParagraphEdit,
  lineX: number,
  baselineY: number,
  lineWidth: number,
  size: number,
  color: { r: number; g: number; b: number },
) {
  const clippedWidth = Math.max(0, Math.min(lineWidth, edit.bbox.width))
  if (clippedWidth <= 0) return
  const thickness = Math.max(0.5, size / 16)
  const stroke = rgb(color.r, color.g, color.b)
  if (edit.underline) {
    const y = baselineY - size * 0.12
    pdfPage.drawLine({
      start: { x: lineX, y },
      end: { x: lineX + clippedWidth, y },
      thickness,
      color: stroke,
    })
  }
  if (edit.strikethrough) {
    const y = baselineY + size * 0.32
    pdfPage.drawLine({
      start: { x: lineX, y },
      end: { x: lineX + clippedWidth, y },
      thickness,
      color: stroke,
    })
  }
}

export async function applyParagraphEditsToBytes(
  pdfBytes: Uint8Array,
  pageIndex: number,
  edits: ParagraphEdit[],
  options: ApplyParagraphOptions = {},
): Promise<Uint8Array> {
  if (edits.length === 0) return pdfBytes

  // Phase 1: blank the original text by POSITION, SURGICALLY.
  //
  // We parse the content stream, find each text run whose (x, y) falls
  // inside a paragraph's bbox, and replace JUST that Tj / TJ operator's
  // bytes with an empty string. The rest of the stream — filled
  // rectangles, ExtGState references, other text runs, every byte — is
  // preserved verbatim. The Contents array structure is kept intact
  // too: each affected sub-stream is rewritten in place, the array of
  // sub-stream refs is untouched.
  //
  // History of this code path:
  //   1. First attempt — index-based blanking via pdfjs spanIndex →
  //      parser textRun index. Unreliable because pdfjs emits synthetic
  //      whitespace items the parser doesn't see; the indices diverge
  //      and we'd blank the wrong run.
  //   2. Position-based blanking + replacePageContents. Fixed the
  //      indexing problem AND the stacked-ghost "Statement Receipt"
  //      bug (pd-lib appends new sub-streams to Contents on each save;
  //      writePageContentBytes only wrote to the first, letting later
  //      entries survive blanking). But the flatten-into-single-stream
  //      approach broke rendering of filled rectangles that sat under
  //      edited text (FINDINGS.md #2 — editing "Segment" on the navy
  //      table-header row caused the navy bar to render as a tiny
  //      fragment). The exact mechanism is ambiguous — byte-identical
  //      content in both master and edited — but the restructure is
  //      the only variable.
  //   3. (this version) Surgical byte-patch via patchPageContentStreams.
  //      Changes only the bytes that belong to the blanked operators.
  //      Preserves every other op verbatim AND the Contents array
  //      layout, so pd-lib's subsequent append-on-draw doesn't
  //      interact with a restructured page. This matches how Acrobat
  //      and WPS structure edits: incremental updates on top of an
  //      otherwise byte-for-byte original.
  let workingBytes = pdfBytes
  {
    const prebBlankDoc = await PDFDocument.load(workingBytes)
    const prebBlankPage = prebBlankDoc.getPage(pageIndex)
    const pageH = options.view?.height ?? prebBlankPage.getHeight()
    const layout = getPageContentLayout(prebBlankDoc, pageIndex)
    if (layout) {
      const parsed = parseContentStream(layout.bytes)
      const inView = options.view && operatorsInView(parsed.operators, options.view)
      const textRuns = parsed.textRuns.map((run) =>
        ({ ...run, ...(inView ? pointAt(inView[run.opIndex], run.x, run.y) : {}) }))
      for (const edit of edits) {
        if (edit.skipSourceMask) continue
        const maskBbox = sourceBoxOf(edit)
        // Convert viewport-top-left bbox → PDF user-space Y range.
        const padY = Math.max(3, edit.fontSize * 0.25)
        const padX = Math.max(2, edit.fontSize * 0.15)
        const xMin = maskBbox.x - padX
        const xMax = maskBbox.x + maskBbox.width + padX
        const yMinPdf = pageH - (maskBbox.y + maskBbox.height) - padY
        const yMaxPdf = pageH - maskBbox.y + padY
        for (const run of textRuns) {
          if (run.x >= xMin && run.x <= xMax && run.y >= yMinPdf && run.y <= yMaxPdf) {
            applyTextReplacement(parsed, run.opIndex, encodeTextToBytes(''), run.tjElementIndex)
          }
        }
      }
      // Collect all ops that were tagged __modified and express them as
      // byte-range patches on the concatenated content view.
      const patches: Array<{ start: number; end: number; replacement: Uint8Array }> = []
      for (const op of parsed.operators) {
        if (op.operator === '__modified') {
          patches.push({
            start: op.byteOffset,
            end: op.byteOffset + op.byteLength,
            replacement: op.args[0] as Uint8Array,
          })
        }
      }
      if (patches.length > 0) {
        patchPageContentStreams(layout, patches)
        workingBytes = new Uint8Array(await prebBlankDoc.save())
      }
    }
  }

  const doc = await PDFDocument.load(workingBytes)
  // pd-lib needs fontkit to embed non-Standard (TrueType/OpenType) fonts.
  // Registering is cheap and safe to call unconditionally; if fontkit
  // itself fails to init (rare; happens on very old bundlers) we catch
  // and the resolveSystemFont path returns null → Standard fallback.
  try {
    doc.registerFontkit(fontkit as unknown as Parameters<typeof doc.registerFontkit>[0])
  } catch {
    /* noop — fallback path handles missing fontkit */
  }
  const pdfPage = doc.getPage(pageIndex)
  const pageHeight = options.view?.height ?? pdfPage.getHeight()
  // Everything below is drawn in the view the boxes were measured in.
  if (options.view) {
    const [a, b, c, d, e, f] = matrixFromView(options.view)
    pdfPage.pushOperators(pushGraphicsState(), concatTransformationMatrix(a, b, c, d, e, f))
  }

  // The built-in fonts always work. A font that looks like none of them gets the
  // one the user chose.
  const standardFonts = new Map<StandardFonts, PDFFont>()
  const pickStandard = async (edit: ParagraphEdit, bold: boolean, italic: boolean): Promise<PDFFont> => {
    const uncovered = winAnsiUncoveredCodepoints(edit.newText)
    if (uncovered.length > 0) {
      const wide = options.forceStandardFonts
        ? null
        : await resolveSystemFont(WIDE_FONTS[builtInFamilyFor(edit.fontFamily)], bold, italic)
      if (!wide) throw new UnencodableReplacementError(uncovered, [edit.paragraphId])
      return embedResolved(wide)
    }
    const known = builtInFamilyFor(edit.fontFamily)
    const family = known === 'Helvetica' && !isStandard14Family(primaryFamily(edit.fontFamily ?? ''))
      ? options.fallbackFont ?? known
      : known
    const style = `${bold ? 'Bold' : ''}${italic ? (family === 'TimesRoman' ? 'Italic' : 'Oblique') : ''}`
    const name = StandardFonts[`${family}${style}` as keyof typeof StandardFonts]
    const font = standardFonts.get(name) ?? await doc.embedFont(name)
    standardFonts.set(name, font)
    return font
  }

  // Per-save cache of embedded system fonts, keyed by resolver id. A
  // page with many paragraphs that share a family only embeds bytes
  // once, and pd-lib's embedFont is ~20 KB of work per call so this
  // matters for multi-hundred-paragraph pages.
  const systemFontCache = new Map<string, PDFFont>()
  // Each font gets the letters of every edit on the page, so one embedded for
  // the first edit also has those of the next.
  const textOnPage = edits.map((e) => e.newText).join('')

  const embedResolved = async (resolved: ResolvedFont): Promise<PDFFont> => {
    const cached = systemFontCache.get(resolved.id)
    if (cached) return cached

    // CRITICAL: pre-subset via Rust (Typst's pure-Rust subsetter) before
    // handing bytes to pd-lib. pd-lib's own `subset:true` path drops glyphs
    // from CJK cmaps and mangles GSUB/GPOS for Arabic (ROADMAP M3.5). We then
    // embed with subset:false so pd-lib treats the already-subsetted bytes as
    // a complete font. Net: a CJK single-char edit drops from ~11 MB embed to
    // typically <100 KB.
    let bytesForEmbed = resolved.bytes
    if (textOnPage && window.api?.font?.subsetBytes) {
      try {
        const shrunk = await window.api.font.subsetBytes(resolved.bytes, textOnPage)
        // Guard against the subsetter returning something nonsensical
        // (empty or larger than the original).
        if (shrunk && shrunk.byteLength > 0 && shrunk.byteLength < resolved.bytes.byteLength) {
          bytesForEmbed = shrunk
        }
      } catch {
        // Subsetter can't handle every TTF/OTF; full embed as fallback.
        options.collector?.record({
          area: 'font.subset_failed_full_embed',
          detail: `font_subset failed for '${resolved.id}' (pd-lib path); embedding the full font`,
        })
      }
    }
    const embedded = await doc.embedFont(bytesForEmbed, { subset: false })
    systemFontCache.set(resolved.id, embedded)
    return embedded
  }

  const pickFontFor = async (
    edit: ParagraphEdit,
    boldOverride?: boolean,
    italicOverride?: boolean,
  ): Promise<PDFFont> => {
    // Resolve the original paragraph's font family against the user's
    // installed fonts. The paragraph stores its fontFamily as a CSS
    // stack ("'Helvetica', -apple-system, ..."); pdfFontResolution
    // picks off the primary name and matches by family + style.
    // bold/italic may be overridden per run for mixed-style paragraphs.
    const bold = boldOverride ?? !!edit.bold
    const italic = italicOverride ?? !!edit.italic
    // Crash-safe retry path: never touch system fonts / fontkit.
    // (The CALLER records font.standard14_retry — intent is known.)
    if (options.forceStandardFonts) return pickStandard(edit, bold, italic)
    const family = edit.fontFamily
    // Missing family = the designed default, not a substitution.
    if (!family) return pickStandard(edit, bold, italic)
    // Session 5 (R5b): the source font is embedded but its family is
    // unrecoverable — the generic stack carries no real information,
    // so resolving it would at best fuzzy-match noise. Substitute
    // standard fonts LOUDLY (the engine-path twin of this check lives
    // in resolveOverlayFonts; same sentinel, classifier files it
    // fidelity).
    if (edit.fontFamilyIsGenericFallback === true) {
      options.collector?.record({
        area: 'font.embed_resolution_failed',
        detail:
          `the document embeds the font drawn by paragraph ${edit.paragraphId} but its ` +
          'family name is unrecoverable (CID/Type3/name-table-less subset); the pd-lib ' +
          'redraw substitutes a standard font',
        paragraphId: edit.paragraphId,
      })
      options.collector?.record({
        area: 'font.substituted',
        detail: substitutionDetail(
          'unrecoverable embedded font',
          'standard-14',
          `path=pdlib paragraph=${edit.paragraphId}`,
        ),
        paragraphId: edit.paragraphId,
      })
      return pickStandard(edit, bold, italic)
    }
    try {
      const resolved = await resolveSystemFont(family, bold, italic)
      if (!resolved) {
        // Record the PRIMARY family, not the full CSS stack: the stack
        // begins with its own quote ('X', Helvetica, …) which made the
        // severity classifier's requested='…' capture come up empty →
        // every real custom-font loss was misfiled as designed-alias
        // info. (Session 2 fix; classifier in saveDegradations.ts.)
        options.collector?.record({
          area: 'font.substituted',
          detail: substitutionDetail(primaryFamily(family), 'standard-14', 'path=pdlib (no system font match)'),
          paragraphId: edit.paragraphId,
        })
        return pickStandard(edit, bold, italic)
      }
      return await embedResolved(resolved)
    } catch (err) {
      // Any failure (font file corrupt, fontkit doesn't like it) →
      // Standard fallback. Better to render SOMETHING legible than
      // to crash the save.
      options.collector?.record({
        area: 'font.substituted',
        detail: substitutionDetail(
          primaryFamily(family),
          'standard-14',
          `path=pdlib (embed failed: ${err instanceof Error ? err.message : String(err)})`,
        ),
        paragraphId: edit.paragraphId,
      })
      return pickStandard(edit, bold, italic)
    }
  }

  for (const edit of edits) {
    const maskBbox = paragraphStyleHasDecoration(edit)
      ? expandParagraphBboxForDecorationMask(sourceBoxOf(edit), edit.fontSize)
      : edit.maskBbox ?? edit.bbox
    // Convert viewport top-left origin → pdf user-space bottom-left origin.
    const maskPdfY = pageHeight - maskBbox.y - maskBbox.height
    const { x: maskX, width: maskWidth, height: maskHeight } = maskBbox
    const origPdfY = pageHeight - edit.bbox.y - edit.bbox.height
    const { x: origX, width, height } = edit.bbox

    // Draw a MASK rectangle over the paragraph in the detected
    // BACKGROUND color. On the dark invoice header this draws a dark
    // rect (invisible against the black bar); on white body paragraphs
    // it draws a white rect (invisible against the page).
    //
    // This sidesteps the content-stream blanking's index-mismatch bug
    // (pdfjs emits synthetic space items that the parser doesn't see,
    // so spanIndex → textRun index mapping is unreliable in practice
    // — blanking the wrong run leaves the original "Invoice" text
    // alive in the content stream and you get "InvoiceINV 2026" after
    // save). By painting the exact bg color over the bbox, we fully
    // mask the original glyphs regardless of how the content stream
    // is structured, without any visible rect.
    //
    // The mask ALWAYS paints at the ORIGINAL bbox — that's where the
    // glyphs still live after content-stream blanking does its best
    // effort. If the paragraph was user-dragged, the text is drawn at
    // the new position further down; no second mask is needed because
    // we want the underlying page to show through there.
    const bg = hexToRgb01(edit.backgroundColor ?? '#ffffff')
    // Pad generously — pdfjs's item.width is the advance width and
    // doesn't cover all glyph bearings. 25% of fontSize vertically +
    // 25% of width horizontally covers metric differences and any
    // overhangs.
    // Keep padding modest on the right so the mask doesn't bleed into
    // neighbouring paragraphs (e.g. "Invoice" title and "Date:" column
    // sit very close horizontally). Clustering already trims trailing
    // whitespace from the bbox's right edge, so the bbox itself is
    // accurate; these are just antialiasing + metric-mismatch buffers.
    if (!edit.skipSourceMask) {
      const padY = Math.max(3, edit.fontSize * 0.25)
      const padX = Math.max(2, edit.fontSize * 0.15)
      const widthBuffer = Math.min(edit.fontSize * 0.3, 6)
      pdfPage.drawRectangle({
        x: maskX - padX,
        y: maskPdfY - padY,
        width: maskWidth + padX * 2 + widthBuffer,
        height: maskHeight + padY * 2,
        color: rgb(bg.r, bg.g, bg.b),
        opacity: 1,
      })
    }

    // Apply the user-dragged offset for text drawing only. dx is the
    // horizontal delta in viewport units (same as bbox.x); dy is
    // positive-down in viewport space, but PDF y is positive-up, so we
    // subtract when converting.
    const dx = edit.positionDelta?.dx ?? 0
    const dy = edit.positionDelta?.dy ?? 0
    const drawX = origX + dx
    const drawPdfY = origPdfY - dy

    // 2. Draw new text at the (possibly dragged) position.
    if (edit.newText.trim()) {
      const align: TextAlign = edit.align ?? 'left'
      const lineHeightMult = (edit.lineHeight && edit.lineHeight > 0) ? edit.lineHeight : 1.2

      if (editCarriesRunStyling(edit) && edit.runs && edit.runs.length > 0) {
        // ── Rich-text per-run layout (Acrobat-style per-selection) ────
        // Each segment carries its own bold/italic variant, size, color,
        // and decoration. Font FAMILY stays the box family; only the
        // variant + size + color vary per run.
        interface Seg {
          text: string
          font: PDFFont
          size: number
          color: { r: number; g: number; b: number }
          underline: boolean
          strikethrough: boolean
          width: number
          isSpace: boolean
        }
        // Tokenize runs into words + whitespace, tracking hard newlines.
        const tokens: { text: string; run: StyledRun; newline: boolean }[] = []
        for (const run of edit.runs) {
          run.text.split('\n').forEach((part, pi) => {
            if (pi > 0) tokens.push({ text: '', run, newline: true })
            for (const piece of part.split(/(\s+)/)) {
              if (piece.length > 0) tokens.push({ text: piece, run, newline: false })
            }
          })
        }
        // Resolve each token to a measured segment (or a line break).
        const entries: ({ seg: Seg } | { newline: true })[] = []
        for (const t of tokens) {
          if (t.newline) { entries.push({ newline: true }); continue }
          const b = t.run.bold ?? !!edit.bold
          const i = t.run.italic ?? !!edit.italic
          const f = await pickFontFor(edit, b, i)
          const sz = Math.max(6, Math.min(t.run.fontSize ?? edit.fontSize, 72))
          entries.push({
            seg: {
              text: t.text,
              font: f,
              size: sz,
              color: hexToRgb01(t.run.color ?? edit.color),
              underline: t.run.underline ?? !!edit.underline,
              strikethrough: t.run.strikethrough ?? !!edit.strikethrough,
              width: f.widthOfTextAtSize(t.text, sz),
              isSpace: /^\s+$/.test(t.text),
            },
          })
        }
        // Greedy wrap into lines, breaking on hard newlines or width.
        const lines: Seg[][] = []
        let cur: Seg[] = []
        let curW = 0
        const flush = () => { lines.push(cur); cur = []; curW = 0 }
        for (const entry of entries) {
          if ('newline' in entry) { flush(); continue }
          const seg = entry.seg
          if (!seg.isSpace && cur.length > 0 && curW + seg.width > width) {
            while (cur.length > 0 && cur[cur.length - 1].isSpace) { curW -= cur[cur.length - 1].width; cur.pop() }
            flush()
          }
          if (seg.isSpace && cur.length === 0) continue
          cur.push(seg)
          curW += seg.width
        }
        if (cur.length > 0 || lines.length === 0) flush()
        // Draw each line; baseline advances by the line's tallest run.
        let baselineY = drawPdfY + height
        for (const lineSegs of lines) {
          const lineW = lineSegs.reduce((a, s) => a + s.width, 0)
          const maxSize = lineSegs.reduce((m, s) => Math.max(m, s.size), 6)
          baselineY -= maxSize
          let cx =
            align === 'right' ? drawX + (width - lineW)
            : align === 'center' ? drawX + (width - lineW) / 2
            : drawX
          for (const s of lineSegs) {
            if (s.text.trim().length > 0) {
              pdfPage.drawText(s.text, {
                x: cx, y: baselineY, size: s.size, font: s.font,
                color: rgb(s.color.r, s.color.g, s.color.b),
              })
              if (s.underline || s.strikethrough) {
                const thickness = Math.max(0.5, s.size / 16)
                const stroke = rgb(s.color.r, s.color.g, s.color.b)
                if (s.underline) {
                  const y = baselineY - s.size * 0.12
                  pdfPage.drawLine({ start: { x: cx, y }, end: { x: cx + s.width, y }, thickness, color: stroke })
                }
                if (s.strikethrough) {
                  const y = baselineY + s.size * 0.32
                  pdfPage.drawLine({ start: { x: cx, y }, end: { x: cx + s.width, y }, thickness, color: stroke })
                }
              }
            }
            cx += s.width
          }
          baselineY -= maxSize * (lineHeightMult - 1)
        }
      } else {
        // ── Single-font path (uniform paragraph — unchanged) ──────────
        const color = hexToRgb01(edit.color)
        const size = Math.max(6, Math.min(edit.fontSize, 72))
        const lineHeight = size * lineHeightMult
        const font = await pickFontFor(edit)
        const lines = wrapLines(edit.newText, font, size, width)

        // We do NOT clip at the original bbox bottom. Acrobat and WPS both
        // let a paragraph's content grow downward when the replacement is
        // longer than the original (the box visually expands to fit).
        let baselineY = drawPdfY + height - size
        for (let li = 0; li < lines.length; li++) {
          const line = lines[li]
          if (align === 'justify' && li < lines.length - 1 && line.includes(' ')) {
            // Widen inter-word spaces to fill the full width.
            const words = line.split(' ')
            const wordsWidth = words.reduce((acc, w) => acc + font.widthOfTextAtSize(w, size), 0)
            const gaps = words.length - 1
            const spaceW = (width - wordsWidth) / gaps
            let cx = drawX
            for (let w = 0; w < words.length; w++) {
              pdfPage.drawText(words[w], {
                x: cx, y: baselineY, size, font,
                color: rgb(color.r, color.g, color.b),
              })
              cx += font.widthOfTextAtSize(words[w], size) + (w < gaps ? spaceW : 0)
            }
            drawTextDecorations(pdfPage, edit, drawX, baselineY, width, size, color)
          } else {
            const lineWidth = font.widthOfTextAtSize(line, size)
            const lineX =
              align === 'right' ? drawX + (width - lineWidth)
              : align === 'center' ? drawX + (width - lineWidth) / 2
              : drawX // left (and justify last line)
            pdfPage.drawText(line, {
              x: lineX, y: baselineY, size, font,
              color: rgb(color.r, color.g, color.b),
            })
            drawTextDecorations(pdfPage, edit, lineX, baselineY, lineWidth, size, color)
          }
          baselineY -= lineHeight
        }
      }
    }
  }

  if (options.view) pdfPage.pushOperators(popGraphicsState())
  const out = await doc.save()
  return new Uint8Array(out)
}

/** Convenience: apply paragraph edits across all pages in one pass. */
export async function applyAllParagraphEdits(
  pdfBytes: Uint8Array,
  editsByPage: Map<number, ParagraphEdit[]>,
  options: ApplyParagraphOptions = {},
): Promise<Uint8Array> {
  let working = pdfBytes
  for (const [pageIndex, edits] of editsByPage) {
    if (edits.length === 0) continue
    working = await applyParagraphEditsToBytes(working, pageIndex, edits, options)
  }
  return working
}

// (intentionally unused import to keep PDFPage in scope for future helpers
// that operate on a loaded page directly)
void (null as unknown as PDFPage)

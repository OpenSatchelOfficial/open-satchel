// Frontend bridge to the Rust engine's bake path.
//
// The PDF handler's save flow accumulates paragraph edits per page in
// each `PdfPageState`. This helper converts that per-page edit map into
// the backend's `EditModel` shape and invokes `engine_bake_from_bytes`
// over Tauri IPC.
//
// When the engine is available and the bake succeeds, the returned
// bytes are a signature-safe incremental update: the original document
// prefix is preserved byte-for-byte, and the edits ride on top as an
// appended overlay stream + superseded page dict (see the engine's
// S5.5 series in `src-tauri/src/pdf_engine/bake.rs`).
//
// When anything goes wrong (Tauri not available in dev preview, engine
// returns an error, EditModel has shapes the engine's S5.5 path can't
// handle yet), this returns `null` so the caller can fall through to
// the existing pd-lib bake path without losing the edit.

import { invoke } from '@tauri-apps/api/core'
import {
  expandParagraphEditMaskForDecorations,
  type ParagraphEdit,
} from './pdfParagraphEdits'
import { UnencodableReplacementError } from './pdfFontResolution'
import type { PageView } from './pdfPageView'
import { isOcrParagraphId } from './pdfOcrToParagraphs'
import type {
  EngineFallbackEvent,
  SaveDegradationCollector,
} from './saveDegradations'

/** Path-routed bake/rewrite. Writes `prepBytes` to a tmp input
 *  file via plugin-fs (binary fast path), invokes the path-in/
 *  path-out engine command, then reads the output back via
 *  plugin-fs and deletes the tmp files.
 *
 *  Why: the bytes-based engine commands ship pdfBytes through
 *  Tauri's default Vec<u8> IPC, which Array.from(u8)+JSON.stringify
 *  inflates to ~6 ASCII bytes per source byte — a 33 MB doc becomes
 *  a ~200 MB JSON string IN, and similar OUT. V8 chokes; the
 *  WebView blocks for seconds and the parent process can balloon
 *  past 2 GB. The path route caps IPC at a few KB of JSON
 *  metadata regardless of doc size.
 *
 *  Returns null when the dev preview lacks Tauri or any of the
 *  fs/invoke calls throw; callers can then fall back to the
 *  legacy in-memory path. */
/** Path-routed variant of pdf_strip_text_in_bboxes. Same motivation
 *  as bakeViaPathRoute. */
async function stripViaPathRoute(
  pdfBytes: Uint8Array,
  bboxes: Array<{
    page_index: number
    x: number; y: number; width: number; height: number
    coord_space: 'css' | 'pdf'
  }>,
): Promise<{ bytes: Uint8Array; removedPerBbox: number[] } | null> {
  let inPath: string | null = null
  let outPath: string | null = null
  try {
    const { tempDir, join } = await import('@tauri-apps/api/path')
    const { writeFile, readFile } = await import('@tauri-apps/plugin-fs')
    const dir = await tempDir()
    const stamp = `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`
    inPath = await join(dir, `os-strip-${stamp}.in.pdf`)
    outPath = await join(dir, `os-strip-${stamp}.out.pdf`)
    await writeFile(inPath, pdfBytes)
    // StripPathOutcome: {removed_per_bbox, removed_by_page,
    // removed_total} — per-REGION counts let the caller detect the
    // silent NO-OP strip (zero objects removed for a region whose
    // edit expected removal = original text still recoverable), even
    // when a SIBLING region on the same page stripped fine.
    const outcome = await invoke<{
      removed_per_bbox?: number[]
      removed_by_page?: Record<string, number>
      removed_total?: number
    }>('pdf_strip_text_in_bboxes_to_path', {
      input_path: inPath,
      output_path: outPath,
      bboxes,
    })
    const bytes = await readFile(outPath)
    return {
      bytes: bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes),
      removedPerBbox: Array.isArray(outcome?.removed_per_bbox) ? outcome.removed_per_bbox : [],
    }
  } catch (err) {
    console.warn('[engine-bake] path-routed strip failed:', err)
    return null
  } finally {
    try {
      const { remove } = await import('@tauri-apps/plugin-fs')
      if (inPath) await remove(inPath).catch(() => undefined)
      if (outPath) await remove(outPath).catch(() => undefined)
    } catch { /* swallow */ }
  }
}

async function bakeViaPathRoute(
  cmd: 'engine_bake_to_path' | 'engine_rewrite_to_path',
  prepBytes: Uint8Array,
  model: EngineEditModel,
): Promise<{ bytes: Uint8Array; summary: any; degradations: EngineFallbackEvent[] } | null> {
  let inPath: string | null = null
  let outPath: string | null = null
  try {
    const { tempDir, join } = await import('@tauri-apps/api/path')
    const { writeFile, readFile } = await import('@tauri-apps/plugin-fs')
    const dir = await tempDir()
    const stamp = `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`
    inPath = await join(dir, `os-bake-${stamp}.in.pdf`)
    outPath = await join(dir, `os-bake-${stamp}.out.pdf`)
    await writeFile(inPath, prepBytes)
    // EnginePathSaveResult: WriteSummary fields FLATTENED at the top
    // level (pre-Session-1 wire compat) + additive `degradations`.
    const summary = await invoke<{
      total_bytes: number
      appended_bytes: number
      new_xref_offset: number
      previous_xref_offset: number
      new_objects_emitted: number
      degradations?: EngineFallbackEvent[]
    }>(cmd, { inputPath: inPath, outputPath: outPath, model })
    // Loud shape validation. A serde/IPC drift here must NOT decay
    // into `undefined` telemetry — and because this throw is caught
    // by our own try below (→ null → caller falls back), the
    // distinctive message surfaces as the recorded fallback reason
    // instead of vanishing.
    if (!summary || typeof summary.total_bytes !== 'number') {
      throw new Error(
        `[engine-bake] ${cmd} returned unexpected shape (keys: ${
          summary ? Object.keys(summary).join(',') : String(summary)
        }) - expected flattened WriteSummary`,
      )
    }
    const bytes = await readFile(outPath)
    return {
      bytes: bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes),
      summary,
      degradations: Array.isArray(summary.degradations) ? summary.degradations : [],
    }
  } catch (err) {
    // RETHROW with the real reason (verifier finding): swallowing to
    // null here meant heavy-doc saves reported the generic
    // 'path-routed rewrite returned null' as rewriteFailureReason and
    // every paragraphPaths failureReason, while light docs kept the
    // engine's actual message. Callers catch and route to fallback
    // exactly as before — only the recorded reason improves.
    console.warn(`[engine-bake] path-routed ${cmd} failed:`, err)
    throw err instanceof Error ? err : new Error(String(err))
  } finally {
    // Best-effort cleanup. plugin-fs.remove no-ops if the file
    // already doesn't exist; other errors are non-fatal — the OS
    // tempdir is rotated by the system anyway.
    try {
      const { remove } = await import('@tauri-apps/plugin-fs')
      if (inPath) await remove(inPath).catch(() => undefined)
      if (outPath) await remove(outPath).catch(() => undefined)
    } catch { /* swallow */ }
  }
}

/** Backend `EditModel` shape, as deserialized by serde. Keys match
 *  the `#[serde(rename=...)]` attributes in `src-tauri/src/live/model.rs`. */
interface EngineEditModel {
  sourceHash: string
  /** HashMap<u32, PageEdits>. JSON keys are the page-index strings
   *  (serde accepts either numbers or strings for numeric-keyed maps). */
  pages: Record<string, { paragraphs: ParagraphEdit[]; rotation?: number }>
  version: number
  /** What to draw text in when nothing is known about its font. */
  fallbackFont?: string
}

export interface EngineBakeSummary {
  totalBytes: number
  appendedBytes: number
  newXrefOffset: number
  previousXrefOffset: number
  newObjectsEmitted: number
}

export interface EngineBakeResult {
  bytes: Uint8Array
  summary: EngineBakeSummary
}

/** Which bake path produced the resulting bytes. Callers can surface this
 *  to the user: `rewrite` is the true Acrobat-style edit; `overlay` is an
 *  appended mask+paint and leaves the original text extractable. */
export type BakePath = 'rewrite' | 'overlay'

export interface EngineBakeOutcome extends EngineBakeResult {
  path: BakePath
  /** Which IPC route carried the bake — 'path' for the heavy
   *  engine_*_to_path commands, 'bytes' for in-memory. Surfaced in
   *  the SaveReport so drivers can assert the routing instead of
   *  inferring it from the fixture size alone. */
  route: 'path' | 'bytes'
  /** When the true rewrite couldn't apply, this is the engine's reason
   *  (e.g. "font has no ToUnicode CMap", "multi-run paragraph"). */
  rewriteFailureReason?: string
  /** Session-1 channel: fallback events the Rust engine recorded while
   *  producing these bytes (font substitution, geometry defaults, …).
   *  Already merged into `options.collector` when one was supplied —
   *  exposed here for callers that inspect the outcome directly. */
  degradations: EngineFallbackEvent[]
}

/**
 * Try to bake `paragraphEditsByPage` onto `pdfBytes` via the Rust
 * engine. Resolves to `{ bytes, summary, path, rewriteFailureReason? }`
 * on success, or `null` when the engine is unavailable (Tauri not
 * running) or both the rewrite AND the overlay fallback fail — in
 * which case the caller can fall through to pd-lib.
 *
 * **Two-stage cascade inside:**
 *
 *   1. **True text rewrite** (`engine_rewrite_from_bytes`) — modifies
 *      the page's existing content stream in place, replacing `Tj`/`TJ`
 *      operands via the font's ToUnicode CMap reverse-mapping. Sets
 *      `path: 'rewrite'`. Real edited text — copy-paste, search, and
 *      extraction all see the new content.
 *
 *   2. **Overlay bake** (`engine_bake_from_bytes`) — fallback when
 *      rewrite fails. Draws the new text in an appended content
 *      stream with a mask rect hiding the original. Sets
 *      `path: 'overlay'` AND `rewriteFailureReason`. Works for
 *      anything, but leaves the original text extractable.
 *
 * The caller MUST check `path` — shipping overlay-baked output without
 * telling the user is a data-integrity hazard (reopening extracts the
 * old text).
 */
export async function bakeParagraphEditsViaEngine(
  pdfBytes: Uint8Array,
  paragraphEditsByPage: Map<number, ParagraphEdit[]>,
  options: {
    forceOverlay?: boolean
    /** Session-1 degradation channel. When supplied, this bake
     *  records its own fallbacks (G9 strip skip, font-resolution
     *  outcomes) and merges engine-side events into it. */
    collector?: SaveDegradationCollector
    /** The "Fallback" font chosen in the toolbar. */
    fallbackFont?: string
    /** What the boxes on each page are measured in (pdfPageView.ts). */
    views?: Map<number, PageView>
  } = {},
): Promise<EngineBakeOutcome | null> {
  if (paragraphEditsByPage.size === 0) return null
  const collector = options.collector

  // Cloned so the caller's references stay clean.
  const edits_cloned: Map<number, ParagraphEdit[]> = new Map(
    Array.from(paragraphEditsByPage, ([k, v]) => [
      k,
      v.map((e) => expandParagraphEditMaskForDecorations({
        ...e,
        lineHeight: e.lineHeight ?? e.sourceLineHeight,
      })),
    ]),
  )

  const pages: EngineEditModel['pages'] = {}
  for (const [pageIndex, edits] of edits_cloned) {
    if (edits.length === 0) continue
    pages[String(pageIndex)] = { paragraphs: edits, rotation: options.views?.get(pageIndex)?.rotation }
  }
  if (Object.keys(pages).length === 0) return null

  const model: EngineEditModel = {
    sourceHash: '',
    pages,
    version: 1,
    fallbackFont: options.fallbackFont,
  }

  // Rewrite-stage model: pass `new_text` through verbatim, including
  // embedded `\n`. The engine's true-rewrite path now handles four
  // newline cases (G8 closed):
  //   1. original no \n, new no \n → vanilla single-Tj rewrite.
  //   2. original has \n, new has \n (same line count) → multi-run
  //      fan: each line replaces its own Tj.
  //   3. original has \n, new has different line count → multi-run
  //      collapse / extend with empty Tj sweep.
  //   4. original no \n, new has \n → splice path: the matched Tj's
  //      operand becomes the first line; (Td 0 -leading) (Tj line)
  //      pairs are inserted after for each subsequent line.
  // Standard fonts can't encode U+000A, so we never pack `\n` into a
  // Tj operand — the engine splits on `\n` before calling encode_text.
  // Pre-G8, this stage flattened `\n` to a space so the destructive
  // rewrite path didn't error and force overlay-fallback (which would
  // have left the original text recoverable). With G8 closed, the
  // newline is preserved end-to-end.
  const rewriteModel: EngineEditModel = model

  const forceOverlay = options.forceOverlay === true

  // Heavy-doc threshold for routing through the path-based engine
  // commands (zero IPC byte transfer in either direction). The
  // bytes-based path is fine for sub-MB docs where Array.from +
  // JSON.stringify costs are noise; for anything larger it pays
  // big — and on a 33 MB doc it literally hangs the process.
  const HEAVY_BYTES_THRESHOLD = 1 * 1024 * 1024
  const isHeavy = pdfBytes.byteLength > HEAVY_BYTES_THRESHOLD

  // Stage 1: true text rewrite (skipped when a style edit is present).
  let rewriteFailureReason: string | undefined
  if (forceOverlay) {
    rewriteFailureReason = 'style/layout edit requires overlay'
  } else try {
    let outBytes: Uint8Array
    let rawSummary: any
    let engineEvents: EngineFallbackEvent[] = []
    if (isHeavy) {
      const routed = await bakeViaPathRoute('engine_rewrite_to_path', pdfBytes, rewriteModel)
      if (!routed) throw new Error('path-routed rewrite returned null')
      outBytes = routed.bytes
      rawSummary = routed.summary
      engineEvents = routed.degradations
    } else {
      const raw = await invoke<{
        bytes: number[] | Uint8Array
        summary: {
          total_bytes: number
          appended_bytes: number
          new_xref_offset: number
          previous_xref_offset: number
          new_objects_emitted: number
        }
        degradations?: EngineFallbackEvent[]
      }>('engine_rewrite_from_bytes', {
        bytes: Array.from(pdfBytes),
        model: rewriteModel,
      })
      outBytes = raw.bytes instanceof Uint8Array ? raw.bytes : new Uint8Array(raw.bytes)
      rawSummary = raw.summary
      engineEvents = Array.isArray(raw.degradations) ? raw.degradations : []
    }
    collector?.recordEngineEvents(engineEvents)
    console.log(
      `[engine-rewrite] true text edit: ${rawSummary.appended_bytes} bytes appended,`,
      `${rawSummary.new_objects_emitted} object(s) superseded`,
    )
    return {
      path: 'rewrite',
      route: isHeavy ? 'path' : 'bytes',
      bytes: outBytes,
      degradations: engineEvents,
      summary: {
        totalBytes: rawSummary.total_bytes,
        appendedBytes: rawSummary.appended_bytes,
        newXrefOffset: rawSummary.new_xref_offset,
        previousXrefOffset: rawSummary.previous_xref_offset,
        newObjectsEmitted: rawSummary.new_objects_emitted,
      },
    }
  } catch (rewriteErr) {
    rewriteFailureReason =
      rewriteErr instanceof Error ? rewriteErr.message : String(rewriteErr)
    console.warn(
      '[engine-rewrite] true edit not applicable, falling back to overlay bake:',
      rewriteFailureReason,
    )
  }

  // Stage 2: the engine draws the text again. It picks the fonts itself
  // (draw_fonts.rs): the page's own, the same one installed here, or a similar
  // one, letter by letter.

  // Pre-strip the original text in
  // each edit's bbox via pdf_strip_text_in_bboxes (G9 — destructive
  // overlay backstop). This makes the overlay paint go onto already-
  // clean bytes, so forensic tools / strings(1) / Acrobat extract
  // can't recover the original text from beneath the whiteout. Even
  // when the rewrite stage couldn't find a Tj match (multi-run
  // paragraphs, encoding edge cases, full-line deletes), pdfium's
  // bbox-based text-object removal gets it.
  let prepBytes: Uint8Array = pdfBytes
  // True when at least one bbox genuinely expects text removal (a real
  // text edit overlaying extractable glyphs). False for an all-OCR batch
  // (no extractable text on an image-only page). Gates the
  // strip-INFRASTRUCTURE-failure leak records below so an all-OCR batch
  // hitting a strip failure doesn't raise a FALSE security signal
  // (Session 7, verifier gate-3 P2). Declared outside the try so the
  // catch can read it.
  let anyTextStripExpected = false
  try {
    const stripBboxes: Array<{
      page_index: number
      x: number; y: number; width: number; height: number
      coord_space: 'css'
      rotation?: number
    }> = []
    // Per-REGION expectation tracking (verifier gate-3 finding: per-
    // page totals masked a region that stripped nothing when a sibling
    // region on the same page stripped fine). stripBboxMeta is aligned
    // 1:1 with stripBboxes; an entry expects removal when its edit has
    // real original text being overlaid.
    const stripBboxMeta: Array<{
      pageIndex: number
      paragraphId: string
      expectsRemoval: boolean
    }> = []
    for (const [pageIndex, edits] of paragraphEditsByPage) {
      for (const e of edits) {
        if (e.skipSourceMask) continue
        stripBboxMeta.push({
          pageIndex,
          paragraphId: e.paragraphId,
          // OCR edits (Session 7) do NOT expect strip removal: an
          // image-only page has no extractable TEXT under the overlay —
          // the "original text" is OCR-recognized from raster pixels, so
          // the strip removing ZERO is the correct, expected outcome, not
          // a text-extraction leak. The overlay-over-unchanged-image
          // recoverability is honestly recorded by ocr.overlay_only;
          // flagging strip.skipped_text_recoverable (security) here would
          // be a FALSE leak signal. Real text edits keep the check.
          expectsRemoval:
            !isOcrParagraphId(e.paragraphId) && (e.originalText ?? '').trim() !== '',
        })
        stripBboxes.push(stripBoxFor(pageIndex, e, options.views))
      }
    }
    anyTextStripExpected = stripBboxMeta.some((m) => m.expectsRemoval)
    const recordSilentNoOpStrips = (removedPerBbox: number[]) => {
      stripBboxMeta.forEach((meta, i) => {
        if (!meta.expectsRemoval) return
        const removed = removedPerBbox[i] ?? 0
        if (removed === 0) {
          collector?.record({
            area: 'strip.skipped_text_recoverable',
            detail:
              `destructive strip removed ZERO text objects for paragraph ${meta.paragraphId} ` +
              `on page ${meta.pageIndex}; its original text remains recoverable under the overlay`,
            pageIndex: meta.pageIndex,
            paragraphId: meta.paragraphId,
          })
        }
      })
    }
    if (stripBboxes.length > 0) {
      if (isHeavy) {
        // Path-route the strip pre-pass to avoid the 33 MB
        // Array.from + JSON-array marshal in BOTH directions.
        const stripped = await stripViaPathRoute(pdfBytes, stripBboxes)
        if (stripped) {
          prepBytes = stripped.bytes
          recordSilentNoOpStrips(stripped.removedPerBbox)
          console.log(
            `[engine-bake] G9 destructive backstop (path-routed): stripped ${stripBboxes.length} text bbox(es) before overlay`,
          )
        } else {
          // Path route failed; fall through to overlay without strip.
          // Visual output is still correct, original text is recoverable.
          console.warn('[engine-bake] G9 path-routed strip failed; overlay will leak original text')
          // Only a real text edit can leak extractable text — an all-OCR
          // batch has none, so skip the false security signal there.
          if (anyTextStripExpected) {
            collector?.record({
              area: 'strip.skipped_text_recoverable',
              detail:
                `path-routed destructive strip failed for ${stripBboxes.length} region(s); ` +
                'the overlay masks the original text visually but the bytes remain extractable',
            })
          }
        }
      } else {
        // StripTextOutcome: {bytes, removed_per_bbox, removed_by_page,
        // removed_total}.
        const outcome = await invoke<{
          bytes: number[] | Uint8Array
          removed_per_bbox?: number[]
          removed_by_page?: Record<string, number>
          removed_total?: number
        }>('pdf_strip_text_in_bboxes', {
          bytes: Array.from(pdfBytes),
          bboxes: stripBboxes,
        })
        const strippedBytes = outcome.bytes
        prepBytes = strippedBytes instanceof Uint8Array ? strippedBytes : new Uint8Array(strippedBytes)
        recordSilentNoOpStrips(
          Array.isArray(outcome.removed_per_bbox) ? outcome.removed_per_bbox : [],
        )
        console.log(
          `[engine-bake] G9 destructive backstop: stripped ${outcome.removed_total ?? '?'} text object(s) across ${stripBboxes.length} bbox(es) before overlay`,
        )
      }
    }
  } catch (stripErr) {
    console.warn('[engine-bake] G9 strip pre-pass failed, overlay will leak original:', stripErr)
    // Continue with original bytes — overlay still paints visually
    // correct output, just leaves the original text recoverable.
    // Only record the leak when a real text edit was actually expected to
    // strip (an all-OCR batch has no extractable text — no false signal).
    if (anyTextStripExpected) {
      collector?.record({
        area: 'strip.skipped_text_recoverable',
        detail:
          'destructive strip pre-pass failed; the overlay masks the original text visually ' +
          `but the bytes remain extractable: ${stripErr instanceof Error ? stripErr.message : String(stripErr)}`,
      })
    }
  }

  try {
    let outBytes: Uint8Array
    let rawSummary: any
    let engineEvents: EngineFallbackEvent[] = []
    const isHeavyPrep = prepBytes.byteLength > HEAVY_BYTES_THRESHOLD
    if (isHeavyPrep) {
      const routed = await bakeViaPathRoute('engine_bake_to_path', prepBytes, model)
      if (!routed) throw new Error('path-routed bake returned null')
      outBytes = routed.bytes
      rawSummary = routed.summary
      engineEvents = routed.degradations
    } else {
      const raw = await invoke<{
        bytes: number[] | Uint8Array
        summary: {
          total_bytes: number
          appended_bytes: number
          new_xref_offset: number
          previous_xref_offset: number
          new_objects_emitted: number
        }
        degradations?: EngineFallbackEvent[]
      }>('engine_bake_from_bytes', {
        bytes: Array.from(prepBytes),
        model,
      })
      outBytes = raw.bytes instanceof Uint8Array ? raw.bytes : new Uint8Array(raw.bytes)
      rawSummary = raw.summary
      engineEvents = Array.isArray(raw.degradations) ? raw.degradations : []
    }
    collector?.recordEngineEvents(engineEvents)
    if (collector) recordOverlayNotes(edits_cloned, collector)
    return {
      path: 'overlay',
      route: isHeavyPrep ? 'path' : 'bytes',
      rewriteFailureReason,
      bytes: outBytes,
      degradations: engineEvents,
      summary: {
        totalBytes: rawSummary.total_bytes,
        appendedBytes: rawSummary.appended_bytes,
        newXrefOffset: rawSummary.new_xref_offset,
        previousXrefOffset: rawSummary.previous_xref_offset,
        newObjectsEmitted: rawSummary.new_objects_emitted,
      },
    }
  } catch (bakeErr) {
    // No other way of saving could draw these letters either.
    const undrawable = undrawableLetters(bakeErr)
    if (undrawable) throw undrawable
    console.warn('[engine-bake] overlay also failed, falling back to pd-lib:', bakeErr)
    return null
  }
}

/** The box whose text goes before an edit is drawn. The wider box that covers
 *  old underlines is only for painting: text in it can be another line. */
export function stripBoxFor(pageIndex: number, edit: ParagraphEdit, views?: Map<number, PageView>) {
  const { x, y, width, height } = edit.sourceBbox ?? edit.maskBbox ?? edit.bbox
  const rotation = views?.get(pageIndex)?.rotation
  return { page_index: pageIndex, x, y, width, height, coord_space: 'css' as const, rotation }
}

/** The engine names the letters no font has: "no font can draw U+65E5 in
 *  paragraph p1" (choose_faces in bake.rs). */
function undrawableLetters(error: unknown): UnencodableReplacementError | null {
  const message = error instanceof Error ? error.message : String(error)
  const found = /no font can draw ((?:U\+[0-9A-F]+ )+)in paragraph (\S+)/.exec(message)
  if (!found) return null
  const letters = found[1].trim().split(' ').map((c) => parseInt(c.slice(2), 16))
  return new UnencodableReplacementError(letters, [found[2]])
}

/** What drawing text again leaves different, for the save report. */
function recordOverlayNotes(
  editsByPage: Map<number, ParagraphEdit[]>,
  collector: SaveDegradationCollector,
): void {
  for (const [pageIndex, edits] of editsByPage) {
    for (const edit of edits) {
      if (!edit.newText || edit.isNewTextBox) continue
      const { paragraphId } = edit
      // The page's font has no usable name, so it was not recognized.
      if (edit.fontFamilyIsGenericFallback === true) {
        collector.record({
          area: 'font.embed_resolution_failed',
          detail:
            `the document embeds the font drawn by paragraph ${paragraphId} but its ` +
            'family name is unrecoverable (CID/Type3/name-table-less subset); the overlay ' +
            'redraw cannot reuse it',
          pageIndex,
          paragraphId,
        })
      }
      const lineHeight = edit.lineHeight && edit.lineHeight > 0 ? edit.lineHeight : 1.2
      collector.record({
        area: 'overlay.properties_approximated',
        detail:
          `paragraph ${paragraphId}: leading recomputed (x${lineHeight}); ` +
          'char/word spacing + horizontal scaling not preserved; ' +
          `alignment='${edit.align ?? 'left'}' re-laid from box geometry`,
        pageIndex,
        paragraphId,
      })
    }
  }
}

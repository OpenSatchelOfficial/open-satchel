// Post-commit page-state normalization for the PDF save write-back.
//
// After a committing save, everything the serializer baked into the
// output bytes must be cleared from the in-memory page state, or the
// NEXT save (or an autosave tick) re-applies it against the already-
// modified document. That was a real P0 data-loss bug: a delete +
// second save destroyed the WRONG page; a rotate + second save produced
// /Rotate 180 (editSerializer adds rotation RELATIVELY); blank/duplicate
// inserts re-ran; and every non-sticky fabric object re-baked into
// content (doubled shapes, darkening highlights).
//
// These helpers are pure and dependency-free (only a structural type),
// so they unit-test without the Tauri / store / pd-lib graph.

/** The minimal page shape these normalizers touch. Kept structural so
 *  the module has no dependency on the full PdfPageState (which lives in
 *  the Tauri-heavy save module). */
export interface NormalizablePage {
  pageIndex: number
  rotation: 0 | 90 | 180 | 270
  deleted: boolean
  fabricJSON: Record<string, unknown> | null
  pageSize?: { width: number; height: number }
}

/** True for a fabric object the serializer re-emits as a NATIVE PDF
 *  annotation each save (removeStickyTextAnnotations +
 *  addStickyTextAnnotation) - idempotent across saves, so it MUST
 *  survive in fabricJSON for the snapshot/cleanup path. Everything else
 *  is drawn DESTRUCTIVELY into page content by renderFabricObject and is
 *  therefore already baked into the saved bytes. */
export function isNativeAnnotationFabricObject(obj: unknown): boolean {
  if (!obj || typeof obj !== 'object') return false
  const o = obj as { __isStickyNote?: unknown; __kind?: unknown }
  return o.__isStickyNote === true || o.__kind === 'sticky_note'
}

/** Drop the fabric objects that were baked into content on this save
 *  (everything except native-annotation objects). Returns the input
 *  unchanged when there is nothing to drop, so annotation-free pages are
 *  byte-identical. */
export function clearBakedFabricObjects(
  fabricJSON: Record<string, unknown> | null,
): Record<string, unknown> | null {
  const objects = (fabricJSON as { objects?: unknown[] } | null)?.objects
  if (!Array.isArray(objects) || objects.length === 0) return fabricJSON
  const keep = objects.filter(isNativeAnnotationFabricObject)
  if (keep.length === objects.length) return fabricJSON
  return { ...(fabricJSON ?? { version: '6', objects: [] }), objects: keep }
}

/** Structural half of the post-commit page normalization: reset every
 *  field the serializer baked into the saved bytes so a subsequent save
 *  does not re-apply it. Generic to preserve the caller's page type.
 *  Does NOT touch edit markers or the save-preview handoff (the
 *  write-back layers those on separately). */
export function normalizeCommittedPage<T extends NormalizablePage>(
  page: T,
  newPageIndex: number,
): T {
  return {
    ...page,
    pageIndex: newPageIndex,
    rotation: 0,
    pageSize: undefined,
    fabricJSON: clearBakedFabricObjects(page.fabricJSON),
  }
}

/** Drop deleted pages and structurally normalize the survivors. The
 *  full write-back additionally strips edit markers and wires the
 *  save-preview handoff per page; this covers the reusable, testable
 *  core (which is also exactly what a fresh reopen of the saved bytes
 *  would produce for these fields). */
export function normalizeCommittedPages<T extends NormalizablePage>(
  pages: T[],
): T[] {
  return pages.filter((p) => !p.deleted).map((p, i) => normalizeCommittedPage(p, i))
}

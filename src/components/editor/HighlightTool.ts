import { Canvas, Rect, type TPointerEventInfo } from 'fabric'

export type HighlightMode = 'highlight' | 'underline' | 'strikethrough' | 'redact' | 'redaction_mark'

// Band height for highlight/redact strokes. Redaction bands CENTER on the
// pointer's vertical position (users aim at the middle of a text line, so an
// anchor at the pointer's y made every mark land one half-band too low).
const BAND_HEIGHT = 20

/** Redaction rect geometry for a drag from (startX, startY) to the pointer.
 *  Two-axis: a deliberate vertical drag beyond BAND_HEIGHT sizes the rect to
 *  the drag; a mostly-horizontal swipe along a text line falls back to a
 *  BAND_HEIGHT band centered on the drag's vertical midpoint. The two cases
 *  agree exactly at |dy| = BAND_HEIGHT, so the live preview never jumps. */
// Exported for the geometry unit driver (.test-mcp/test-redact-qol-fixes.mjs).
export function redactDragRect(
  startX: number,
  startY: number,
  pointer: { x: number; y: number },
): { left: number; top: number; width: number; height: number } {
  const left = Math.min(startX, pointer.x)
  const width = Math.abs(pointer.x - startX)
  const dy = Math.abs(pointer.y - startY)
  if (dy >= BAND_HEIGHT) {
    return { left, top: Math.min(startY, pointer.y), width, height: dy }
  }
  return { left, top: (startY + pointer.y) / 2 - BAND_HEIGHT / 2, width, height: BAND_HEIGHT }
}

export function applyHighlightTool(
  canvas: Canvas,
  mode: HighlightMode,
  color: string,
  onSave: () => void
): void {
  const isRedactMode = mode === 'redact' || mode === 'redaction_mark'
  canvas.isDrawingMode = false
  canvas.selection = false
  // Redaction is an area gesture: a centered-hotspot precision cursor, not
  // the text I-beam (whose affordance is selection, not drawing).
  canvas.defaultCursor = isRedactMode ? 'crosshair' : 'text'

  let startX = 0
  let startY = 0
  let rect: Rect | null = null

  canvas.on('mouse:down', (e: TPointerEventInfo) => {
    if (e.target) return // Don't create on existing objects
    ;(canvas as any).__dragCreateActive = true
    const pointer = canvas.getScenePoint(e.e)
    startX = pointer.x
    startY = pointer.y

    const height = mode === 'highlight' || isRedactMode ? BAND_HEIGHT : 3
    const isRedactionMark = mode === 'redaction_mark'

    rect = new Rect({
      left: startX,
      top: isRedactMode
        ? startY - BAND_HEIGHT / 2
        : mode === 'underline' ? startY + 16 : mode === 'strikethrough' ? startY + 8 : startY,
      width: 0,
      height,
      fill: mode === 'redact' ? '#000000' : isRedactionMark ? 'rgba(0,0,0,0.05)' : color,
      stroke: isRedactionMark ? '#000000' : undefined,
      strokeWidth: isRedactionMark ? 3 : 0,
      opacity: mode === 'highlight' ? 0.35 : mode === 'redact' || isRedactionMark ? 1 : 0.8,
      selectable: true,
      rx: mode === 'highlight' ? 2 : 0,
      ry: mode === 'highlight' ? 2 : 0
    })

    // Mark the type so serializer knows what it is
    ;(rect as any).__annotationType = mode

    canvas.add(rect)
  })

  canvas.on('mouse:move', (e: TPointerEventInfo) => {
    if (!rect) return
    const pointer = canvas.getScenePoint(e.e)
    if (isRedactMode) {
      rect.set(redactDragRect(startX, startY, pointer))
      canvas.renderAll()
      return
    }
    // Band annotations keep their fixed height/offset but support dragging
    // in BOTH horizontal directions (leftward drags used to leave width 0
    // and get discarded on mouse:up).
    rect.set({
      left: Math.min(startX, pointer.x),
      width: Math.abs(pointer.x - startX),
    })
    canvas.renderAll()
  })

  canvas.on('mouse:up', () => {
    ;(canvas as any).__dragCreateActive = false
    if (rect && rect.width! < 5) {
      canvas.remove(rect)
      rect = null
      return
    }
    rect = null
    onSave()
  })
}

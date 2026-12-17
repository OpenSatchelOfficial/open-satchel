import type { Tool } from '../../types/pdf'

interface Box { x: number; y: number; width: number; height: number }

const num = (v: unknown, fallback: number) => (typeof v === 'number' && Number.isFinite(v) ? v : fallback)

/** The space a drawn object takes up on screen, or null when it has none. */
function drawnBox(obj: Record<string, unknown>): Box | null {
  const width = num(obj.width, 0) * Math.abs(num(obj.scaleX, 1))
  const height = num(obj.height, 0) * Math.abs(num(obj.scaleY, 1))
  if (width <= 0 && height <= 0) return null
  const left = num(obj.left, 0)
  const top = num(obj.top, 0)
  return {
    x: obj.originX === 'center' ? left - width / 2 : obj.originX === 'right' ? left - width : left,
    y: obj.originY === 'center' ? top - height / 2 : obj.originY === 'bottom' ? top - height : top,
    width,
    height,
  }
}

/**
 * Whether a form field takes the mouse before the drawing layer does.
 *
 * Reading, selecting and editing text: yes, so a form can be filled without
 * switching tools. Drawing, highlighting, adding text or marking a redaction:
 * no, or you could not start a drag on top of a field. Something you already
 * placed over a field keeps the mouse too, or it could not be moved again.
 */
export function fieldIsOnTop(
  field: Box,
  tool: Tool,
  readMode: boolean,
  drawn: ReadonlyArray<Record<string, unknown>>,
): boolean {
  if (readMode) return true
  if (tool !== 'select' && tool !== 'edit_text') return false
  return !drawn.some((obj) => {
    const b = drawnBox(obj)
    return (
      !!b &&
      b.x < field.x + field.width && b.x + b.width > field.x &&
      b.y < field.y + field.height && b.y + b.height > field.y
    )
  })
}

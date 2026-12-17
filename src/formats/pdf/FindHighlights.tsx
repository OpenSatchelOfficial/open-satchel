import { useEffect, useRef, useState } from 'react'
import { create } from 'zustand'
import type { PDFDocumentProxy } from 'pdfjs-dist'
import { useUIStore } from '../../stores/uiStore'
import type { PdfRect, TextMatch } from '../../services/pdfTextSearch'

interface FindHighlightState {
  tabId: string | null
  /** Matches per source page. */
  byPage: Map<number, TextMatch[]>
  focused: TextMatch | null
  set: (tabId: string | null, byPage: Map<number, TextMatch[]>, focused: TextMatch | null) => void
}

export const useFindHighlights = create<FindHighlightState>((set) => ({
  tabId: null,
  byPage: new Map(),
  focused: null,
  set: (tabId, byPage, focused) => set({ tabId, byPage, focused }),
}))

// The match the view last moved to. Pages swap renderers while scrolling, and
// a fresh mount must not pull the reader back to the match.
let shown: TextMatch | null = null

interface Props {
  tabId: string
  pdfDoc: PDFDocumentProxy
  pageIndex: number
  rotation: number
}

/** Marks the search matches on one page. */
export default function FindHighlights({ tabId, pdfDoc, pageIndex, rotation }: Props) {
  const zoom = useUIStore((s) => s.zoom)
  const matches = useFindHighlights((s) => (s.tabId === tabId ? s.byPage.get(pageIndex) : undefined))
  const focused = useFindHighlights((s) => (s.focused?.sourcePage === pageIndex ? s.focused : null))
  const [toScreen, setToScreen] = useState<((r: PdfRect) => number[]) | null>(null)
  const focusRef = useRef<HTMLDivElement>(null)
  const active = !!matches?.length

  useEffect(() => {
    if (!active) return
    let cancelled = false
    // A document that was just saved is closed, and asking it for a page throws.
    Promise.resolve().then(() => pdfDoc.getPage(pageIndex + 1)).then((page) => {
      if (cancelled) return
      const viewport = page.getViewport({ scale: zoom, rotation: (page.rotate + rotation) % 360 })
      setToScreen(() => (r: PdfRect) => viewport.convertToViewportRectangle(r) as number[])
    }).catch(() => { /* the page is gone; nothing to mark */ })
    return () => { cancelled = true }
  }, [active, pdfDoc, pageIndex, zoom, rotation])

  useEffect(() => {
    if (!focused || focused === shown || !focusRef.current) return
    shown = focused
    focusRef.current.scrollIntoView({ block: 'center', inline: 'nearest' })
  }, [focused, toScreen])

  if (!matches || !toScreen) return null
  return (
    <div
      data-testid="find-highlights"
      aria-hidden
      style={{ position: 'absolute', inset: 0, pointerEvents: 'none', zIndex: 40 }}
    >
      {matches.flatMap((match, m) =>
        match.rects.map((rect, r) => {
          const [ax, ay, bx, by] = toScreen(rect)
          const on = match === focused
          return (
            <div
              key={`${m}-${r}`}
              ref={on && r === 0 ? focusRef : undefined}
              data-testid={on ? 'find-highlight-current' : 'find-highlight'}
              style={{
                position: 'absolute',
                left: Math.min(ax, bx) - 1,
                top: Math.min(ay, by),
                width: Math.abs(bx - ax) + 2,
                height: Math.abs(by - ay),
                background: on ? 'rgba(255, 140, 0, 0.45)' : 'rgba(255, 221, 0, 0.35)',
                outline: on ? '2px solid rgba(214, 96, 0, 0.9)' : undefined,
                borderRadius: 2,
                mixBlendMode: 'multiply',
              }}
            />
          )
        }),
      )}
    </div>
  )
}

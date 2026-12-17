import { useState, useEffect, useMemo, useRef } from 'react'
import { useUIStore } from '../../stores/uiStore'
import { useFormatStore } from '../../stores/formatStore'
import { useTabStore } from '../../stores/tabStore'
import type { PdfFormatState } from './index'
import { findAcrossPages, replaceAcrossPages, type FindMatch } from '../../services/pdfTextOps'
import {
  buildBodyReplaceEdits,
  buildBodyReplaceEditsFromParagraphs,
  countReplacementsInEdits,
  editWithText,
} from '../../services/pdfFindReplaceBody'
import {
  buildSearchPattern,
  findOnPage,
  matchRanges,
  rectContainsCenter,
  replaceNth,
  type TextMatch,
} from '../../services/pdfTextSearch'
import { boxToPdfRect } from '../../services/pdfPageView'
import { clusterParagraphs } from '../../services/pdfParagraphs'
import { useFindHighlights } from './FindHighlights'
import { replaceInRuns, type ParagraphEdit, type StyledRun } from '../../services/pdfParagraphEdits'
import { usePdfDocument } from '../../components/viewer/usePdfDocument'
import { t } from '../../lib/i18n'
import { useLocale } from '../../hooks/useLocale'

interface Props {
  tabId: string
}

/** One match: in the page's text, or in an object drawn on the page. */
interface PanelMatch {
  /** Index into state.pages. */
  statePage: number
  /** Position among the pages that are shown. */
  displayIndex: number
  body?: TextMatch
  object?: FindMatch
}

// Pattern presets — common data-discovery patterns. Clicking a preset
// fills the query with a regex literal and enables the regex toggle.
// Kept small and memorable. `\b` anchors prevent false positives mid-
// word for SSN/phone/card; email is intentionally loose (RFC 5322-lite
// — strict grammar would miss valid addresses and add false-negatives).
const PATTERN_PRESETS: Array<{ label: string; pattern: string; title: string }> = [
  { label: 'SSN', pattern: '\\b\\d{3}-\\d{2}-\\d{4}\\b', title: 'US Social Security (###-##-####)' },
  { label: 'Phone', pattern: '\\b\\(?\\d{3}\\)?[\\s.\\-]?\\d{3}[\\s.\\-]?\\d{4}\\b', title: 'US phone (###-###-####, (###) ###-####)' },
  { label: 'Email', pattern: '[A-Za-z0-9._%+\\-]+@[A-Za-z0-9.\\-]+\\.[A-Za-z]{2,}', title: 'Email address' },
  { label: 'Card', pattern: '\\b(?:\\d{4}[\\s\\-]?){3}\\d{4}\\b', title: 'Credit card (16 digits, spaces or dashes allowed)' },
  { label: 'URL', pattern: 'https?://\\S+', title: 'Web URL' },
  { label: 'Date', pattern: '\\b\\d{1,2}[/\\-]\\d{1,2}[/\\-]\\d{2,4}\\b', title: 'Date (M/D/YY, MM-DD-YYYY)' },
]

/** The one search panel: Ctrl+F, Ctrl+H, the magnifier, the ribbon and the
 *  command palette all open it. Docks at the top right and doesn't block the
 *  page. Searches the PDF's own text, unsaved edits, and objects added on top
 *  (text boxes, watermarks, notes).
 */
export default function FindReplaceDialog({ tabId }: Props) {
  const open = useUIStore((s) => s.findReplaceOpen)
  const mode = useUIStore((s) => s.findReplaceMode)
  const close = useUIStore((s) => s.closeFindReplace)
  const state = useFormatStore((s) => s.data[tabId] as PdfFormatState | undefined)
  // pdfDoc for body-text scanning. Hooked here (not just in PdfViewer)
  // so the dialog can re-cluster paragraphs on demand without
  // depending on EditableParagraphLayer's transient state. Returns
  // null while bytes are loading or the document is closed; we guard
  // the body-replace path on it.
  const pdfDoc = usePdfDocument(state?.pdfBytes ?? null)
  // Subscribe to locale changes so the t() lookups below re-render
  // when the user flips the dropdown in Preferences.
  useLocale()

  const [find, setFind] = useState('')
  const [replace, setReplace] = useState('')
  const [caseSensitive, setCaseSensitive] = useState(false)
  const [wholeWord, setWholeWord] = useState(false)
  const [regex, setRegex] = useState(false)
  const [status, setStatus] = useState('')
  // Cursor-based navigation: matches[cursor] is the focused match.
  // Find Prev / Next walk this index; Replace replaces only the
  // focused match (vs Replace All which mutates everything).
  const [cursor, setCursor] = useState(0)

  // Every match in page order: the PDF's own text, unsaved edits and Add
  // Text boxes, then objects drawn on the page. Body text loads page by page,
  // so this runs off the render path, a moment after typing stops.
  const [matches, setMatches] = useState<PanelMatch[]>([])
  const [searching, setSearching] = useState(false)
  const [noText, setNoText] = useState(false)
  const pages = state?.pages
  useEffect(() => {
    if (!open || !find || !pages || !pdfDoc) {
      setMatches([])
      setSearching(false)
      setNoText(false)
      return
    }
    let cancelled = false
    setSearching(true)
    const timer = window.setTimeout(async () => {
      try {
        const opts = { caseSensitive, wholeWord, regex }
        // Replace works line by line, so it must not offer a match that runs
        // across a line break.
        const pattern = buildSearchPattern(find, { ...opts, acrossLines: mode === 'find' })
        const overlay = findAcrossPages(pages, find, opts)
        const found: PanelMatch[] = []
        let anyText = false
        let displayIndex = -1
        for (let i = 0; i < pages.length; i++) {
          const page = pages[i]
          if (page.deleted) continue
          displayIndex += 1
          const at = { statePage: i, displayIndex }
          if (page.pageIndex >= 0 && page.pageIndex < pdfDoc.numPages) {
            const edits = (page as { _paragraphEdits?: ParagraphEdit[] })._paragraphEdits ?? []
            const result = await findOnPage(pdfDoc, page.pageIndex, edits, pattern)
            if (cancelled) return
            anyText = anyText || result.hasText
            found.push(...result.matches.map((body) => ({ ...at, body })))
          }
          found.push(...overlay.filter((m) => m.pageIndex === i).map((object) => ({ ...at, object })))
        }
        setMatches(found)
        setNoText(!anyText && found.length === 0)
        setCursor((c) => Math.min(c, Math.max(0, found.length - 1)))
      } catch (e) {
        if (cancelled) return
        setMatches([])
        setStatus(e instanceof Error ? e.message : 'Search failed')
      }
      setSearching(false)
    }, 150)
    return () => {
      cancelled = true
      window.clearTimeout(timer)
    }
  }, [open, mode, find, caseSensitive, wholeWord, regex, pages, pdfDoc])

  const matchCount = matches.length
  const pageCount = useMemo(() => new Set(matches.map((m) => m.statePage)).size, [matches])

  useEffect(() => {
    setStatus('')
    setCursor(0)
  }, [find, caseSensitive, wholeWord, regex])

  // Show every match on the page and move to the focused one.
  const setCurrentPage = useUIStore((s) => s.setCurrentPage)
  const setHighlights = useFindHighlights((s) => s.set)
  useEffect(() => {
    const byPage = new Map<number, TextMatch[]>()
    for (const { body } of matches) {
      if (body) byPage.set(body.sourcePage, [...(byPage.get(body.sourcePage) ?? []), body])
    }
    const m = matches[cursor]
    setHighlights(tabId, byPage, m?.body ?? null)
    if (!m) return
    // Bring the page in; the highlight then centers itself (FindHighlights).
    const ui = useUIStore.getState()
    if (ui.currentPage === m.displayIndex) return
    setCurrentPage(m.displayIndex)
    const el = document.querySelector(`[data-page-display-index="${m.displayIndex}"]`) as HTMLElement | null
    el?.scrollIntoView({ block: 'start' })
  }, [cursor, matches, tabId, setCurrentPage, setHighlights])
  useEffect(() => () => setHighlights(null, new Map(), null), [setHighlights])

  // Ctrl+F while the panel is already open goes back to the search field.
  const focusRequest = useUIStore((s) => s.findFocusRequest)
  const findInput = useRef<HTMLInputElement>(null)
  useEffect(() => {
    if (!open) return
    findInput.current?.focus()
    findInput.current?.select()
  }, [open, focusRequest])

  const findNext = () => {
    if (matchCount === 0) return
    setCursor((c) => (c + 1) % matchCount)
  }
  const findPrev = () => {
    if (matchCount === 0) return
    setCursor((c) => (c - 1 + matchCount) % matchCount)
  }

  /** Puts a replaced paragraph into the page's pending edits. */
  const stageParagraphEdit = (statePage: number, edit: ParagraphEdit) => {
    useFormatStore.getState().updateFormatState<PdfFormatState>(tabId, (prev) => ({
      ...prev,
      pages: prev.pages.map((p, i) => {
        if (i !== statePage) return p
        const existing = (p as { _paragraphEdits?: ParagraphEdit[] })._paragraphEdits ?? []
        return {
          ...p,
          _paragraphEdits: [...existing.filter((e) => e.paragraphId !== edit.paragraphId), edit],
        } as PdfFormatState['pages'][number]
      }),
    }))
    useTabStore.getState().setTabDirty(tabId, true)
    setStatus(`Replaced 1 of ${matchCount}.`)
  }

  /** Replaces one match in the PDF's own text or in an unsaved edit. */
  const withNthReplaced = (runs: StyledRun[], text: string, pattern: RegExp, nth: number) => {
    const range = matchRanges(text, pattern)[nth]
    return range && replaceInRuns(runs, [{ start: range[0], end: range[1], text: replace }])
  }

  const replaceBodyMatch = async (statePage: number, match: TextMatch) => {
    if (!state || !pdfDoc) return
    try {
      const pattern = buildSearchPattern(find, { caseSensitive, wholeWord, regex })
      const page = state.pages[statePage]
      const edits = (page as { _paragraphEdits?: ParagraphEdit[] })._paragraphEdits ?? []
      const edited = edits.find((e) => e.paragraphId === match.editedParagraphId)
      const { paragraphs, view, pageWidth, pageHeight } = await clusterParagraphs(pdfDoc, match.sourcePage)
      const pageSize = { width: pageWidth, height: pageHeight }
      if (edited) {
        const nth = match.editedOrdinal ?? 0
        const newText = replaceNth(edited.newText, pattern, nth, replace)
        const runs = edited.runs && withNthReplaced(edited.runs, edited.newText, pattern, nth)
        const source = paragraphs.find((p) => p.id === edited.paragraphId)
        if (newText !== null) stageParagraphEdit(statePage, editWithText(edited, newText, runs, source, pageSize))
        return
      }
      const inside = (m: TextMatch, box: ParagraphEdit['bbox']) => {
        if (!m.rects[0]) return false
        return rectContainsCenter(boxToPdfRect(box, view), m.rects[0])
      }
      const paragraph = paragraphs.find((p) => inside(match, p.bbox))
      const siblings = matches.flatMap((m) =>
        m.statePage === statePage && m.body && !m.body.editedParagraphId && paragraph &&
        inside(m.body, paragraph.bbox) ? [m.body] : [])
      // Same count on both sides, or the nth match is not certain to be this one.
      if (!paragraph || matchRanges(paragraph.originalText, pattern).length !== siblings.length) {
        setStatus('This match cannot be replaced on its own. Try Replace all.')
        return
      }
      const nth = siblings.indexOf(match)
      const newText = replaceNth(paragraph.originalText, pattern, nth, replace)
      const [edit] = buildBodyReplaceEditsFromParagraphs([paragraph], pattern, replace, pageSize)
      const runs = paragraph.runs && withNthReplaced(paragraph.runs, paragraph.originalText, pattern, nth)
      if (edit && newText !== null) stageParagraphEdit(statePage, { ...edit, newText, ...(runs ? { runs } : {}) })
    } catch (e) {
      setStatus(e instanceof Error ? e.message : 'Replace failed')
    }
  }

  // Replace ONLY the currently-focused match. Falls back to Replace
  // All semantics if cursor is out of range. Preserves formatting
  // because each fabric object is spread (...obj) before its text
  // is touched — every style field carries through.
  const replaceCurrent = async () => {
    if (!state || matchCount === 0) return
    const focused = matches[cursor]
    if (!focused) return
    if (focused.body) {
      await replaceBodyMatch(focused.statePage, focused.body)
      return
    }
    const m = focused.object
    if (!m) return
    try {
      // Build a position-anchored substitution so we only replace
      // the specific match instance (not all occurrences in the
      // object's text).
      const before = state.pages[m.pageIndex]
      const fj = before.fabricJSON as { objects?: Array<Record<string, unknown>> } | null
      if (!fj?.objects) return
      const obj = fj.objects[m.objectIndex] as { text?: string } | undefined
      if (!obj || typeof obj.text !== 'string') return
      const newText = obj.text.slice(0, m.start) + replace + obj.text.slice(m.end)
      const nextObjs = fj.objects.map((o, i) =>
        i === m.objectIndex ? { ...o, text: newText } : o,
      )
      useFormatStore.getState().updateFormatState<PdfFormatState>(tabId, (prev) => {
        const pages = prev.pages.map((p, idx) =>
          idx === m.pageIndex ? { ...p, fabricJSON: { ...fj, objects: nextObjs } } : p,
        )
        return { ...prev, pages }
      })
      useTabStore.getState().setTabDirty(tabId, true)
      setStatus(`Replaced 1 of ${matchCount}.`)
      // Cursor stays on the same index — the search re-runs on the
      // updated state and the next match (if any) takes this slot.
      // Cap at the new match count.
    } catch (e) {
      setStatus(e instanceof Error ? e.message : 'Replace failed')
    }
  }

  if (!open || !state) return null

  const doReplaceAll = async () => {
    try {
      // Phase A — fabric overlay objects (Add Text, watermarks).
      const res = replaceAcrossPages(state.pages, find, replace, { caseSensitive, wholeWord, regex })
      // Phase B — body PDF paragraphs via cluster + ParagraphEdit
      // synthesis. Routes through engine bake on save so original
      // formatting is preserved (rewrite path keeps the PDF's own
      // font/size). Skipped silently if pdfDoc isn't ready or the
      // body cluster yields nothing.
      let bodyReplacements = 0
      let pagesWithBodyEdits: PdfFormatState['pages'] = res.pages
      if (pdfDoc) {
        const unsavedOn = (sourcePage: number) =>
          (res.pages.find((p) => p.pageIndex === sourcePage) as { _paragraphEdits?: ParagraphEdit[] } | undefined)
            ?._paragraphEdits ?? []
        const bodyEdits = await buildBodyReplaceEdits(
          pdfDoc,
          find,
          replace,
          { caseSensitive, wholeWord, regex },
          unsavedOn,
        )
        bodyReplacements = countReplacementsInEdits(bodyEdits, find, {
          caseSensitive,
          wholeWord,
          regex,
        }, unsavedOn)
        if (bodyEdits.size > 0) {
          // Merge per-page. An edit that was already there has the new words
          // in it by now, so the new one takes its place. Other pages and
          // other paragraphs are untouched.
          pagesWithBodyEdits = res.pages.map((p) => {
            const newEdits = bodyEdits.get(p.pageIndex)
            if (!newEdits || newEdits.length === 0) return p
            const existing = ((p as unknown as { _paragraphEdits?: ParagraphEdit[] })._paragraphEdits ?? []) as ParagraphEdit[]
            const newIds = new Set(newEdits.map((e) => e.paragraphId))
            const merged = [
              ...existing.filter((e) => !newIds.has(e.paragraphId)),
              ...newEdits,
            ]
            return { ...p, _paragraphEdits: merged } as PdfFormatState['pages'][number]
          })
        }
      }
      useFormatStore.getState().updateFormatState<PdfFormatState>(tabId, (prev) => ({
        ...prev,
        pages: pagesWithBodyEdits,
      }))
      useTabStore.getState().setTabDirty(tabId, true)
      const total = res.replacements + bodyReplacements
      setStatus(
        `Replaced ${total} occurrence${total === 1 ? '' : 's'}` +
        (bodyReplacements > 0 ? ` (incl. ${bodyReplacements} in body text).` : '.'),
      )
    } catch (e) {
      setStatus(e instanceof Error ? e.message : 'Replace failed')
    }
  }

  return (
    <div
      data-testid="findreplace-dialog"
      style={{
        position: 'absolute', top: 8, right: 8, zIndex: 100,
        width: 340, padding: 10,
        background: 'var(--bg-primary)', border: '1px solid var(--border)',
        borderRadius: 6, boxShadow: '0 4px 12px rgba(0,0,0,0.4)',
        display: 'flex', flexDirection: 'column', gap: 6,
      }}>
      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
        <span style={{ fontSize: 12, fontWeight: 600, color: 'var(--text-primary)' }}>
          {mode === 'replace' ? `${t('common.find')} & ${t('common.replace')}` : t('common.find')}
        </span>
        <button onClick={close} style={{
          background: 'transparent', border: 'none', color: 'var(--text-muted)',
          cursor: 'pointer', fontSize: 14,
        }}>✕</button>
      </div>

      <input
        data-testid="findreplace-find-input"
        value={find}
        onChange={(e) => setFind(e.target.value)}
        placeholder={t('find.placeholder')}
        ref={findInput}
        onKeyDown={(e) => {
          if (e.key === 'Enter') {
            e.preventDefault()
            if (e.shiftKey) findPrev()
            else findNext()
          } else if (e.key === 'Escape') {
            close()
          }
        }}
        style={inputStyle}
      />

      {mode === 'replace' && (
        <input
          data-testid="findreplace-replace-input"
          value={replace}
          onChange={(e) => setReplace(e.target.value)}
          placeholder={t('find.replace-placeholder')}
          style={inputStyle}
        />
      )}

      <div style={{ display: 'flex', gap: 10, flexWrap: 'wrap', fontSize: 10, color: 'var(--text-secondary)' }}>
        <CheckLabel label={t('find.match-case')} checked={caseSensitive} onChange={setCaseSensitive} testId="findreplace-case" />
        <CheckLabel label={t('find.whole-word')} checked={wholeWord} onChange={setWholeWord} testId="findreplace-word" />
        <CheckLabel label={t('find.regex')} checked={regex} onChange={setRegex} testId="findreplace-regex" />
      </div>

      <div style={{ display: 'flex', gap: 4, flexWrap: 'wrap' }}>
        {PATTERN_PRESETS.map((p) => (
          <button
            key={p.label}
            data-testid={`findreplace-preset-${p.label.toLowerCase()}`}
            onClick={() => {
              setFind(p.pattern)
              setRegex(true)
              setCaseSensitive(false)
              setWholeWord(false)
            }}
            title={p.title}
            style={{ ...secondaryBtnStyle, padding: '2px 6px', fontSize: 10 }}
          >
            {p.label}
          </button>
        ))}
      </div>

      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', fontSize: 10, color: 'var(--text-muted)', gap: 8 }}>
        <span data-testid="findreplace-count">
          {find
            ? matchCount > 0
              ? `${cursor + 1} / ${matchCount} on ${pageCount} page${pageCount === 1 ? '' : 's'}`
              : searching
                ? 'Searching…'
                : noText
                  ? 'No text to search. Run OCR first if this is a scan.'
                  : t('find.no-matches')
            : t('find.type-to-search')}
        </span>
        <div style={{ display: 'flex', gap: 4, alignItems: 'center' }}>
          {/* Find Prev / Next: walk matches one at a time. Cursor
              auto-jumps to the focused match's page on change. */}
          <button
            data-testid="findreplace-find-prev"
            onClick={findPrev}
            disabled={matchCount === 0}
            title="Previous match"
            style={navBtnStyle(matchCount === 0)}
          >
            ‹
          </button>
          <button
            data-testid="findreplace-find-next"
            onClick={findNext}
            disabled={matchCount === 0}
            title="Next match"
            style={navBtnStyle(matchCount === 0)}
          >
            ›
          </button>
          {mode === 'replace' && (
            <>
              <button
                data-testid="findreplace-replace-current"
                onClick={replaceCurrent}
                disabled={!find || matchCount === 0}
                title="Replace this match (preserves formatting via per-object spread)"
                style={secondaryBtnStyle}
              >
                Replace
              </button>
              <button
                data-testid="findreplace-replace-all"
                onClick={doReplaceAll}
                disabled={!find || matchCount === 0}
                style={primaryBtnStyle(!find || matchCount === 0)}
              >
                Replace all
              </button>
            </>
          )}
          {mode !== 'replace' && (
            <button
              data-testid="findreplace-switch-replace"
              onClick={() => useUIStore.getState().openReplace()}
              style={secondaryBtnStyle}
            >
              Replace…
            </button>
          )}
        </div>
      </div>

      {status && (
        <div data-testid="findreplace-status" style={{
          fontSize: 10, color: status.startsWith('Replaced') ? 'var(--success)' : 'var(--danger)',
          padding: '2px 0',
        }}>{status}</div>
      )}
    </div>
  )
}

const inputStyle: React.CSSProperties = {
  width: '100%', padding: '5px 8px', fontSize: 12,
  background: 'var(--bg-surface)', border: '1px solid var(--border)',
  borderRadius: 3, color: 'var(--text-primary)', boxSizing: 'border-box',
}

const primaryBtnStyle = (disabled: boolean): React.CSSProperties => ({
  padding: '4px 10px', fontSize: 11, borderRadius: 3,
  background: disabled ? 'var(--bg-surface)' : 'var(--accent)',
  color: disabled ? 'var(--text-muted)' : 'var(--bg-primary)',
  border: 'none', cursor: disabled ? 'not-allowed' : 'pointer',
  fontWeight: 600, opacity: disabled ? 0.5 : 1,
})

const secondaryBtnStyle: React.CSSProperties = {
  padding: '4px 10px', fontSize: 11, borderRadius: 3,
  background: 'var(--bg-surface)', color: 'var(--text-primary)',
  border: 'none', cursor: 'pointer',
}

const navBtnStyle = (disabled: boolean): React.CSSProperties => ({
  width: 24, height: 24, padding: 0, fontSize: 14, borderRadius: 3,
  background: 'var(--bg-surface)', color: disabled ? 'var(--text-muted)' : 'var(--text-primary)',
  border: '1px solid var(--border)',
  cursor: disabled ? 'not-allowed' : 'pointer',
  opacity: disabled ? 0.5 : 1,
  display: 'inline-grid', placeItems: 'center',
})

function CheckLabel({ label, checked, onChange, testId }: {
  label: string; checked: boolean; onChange: (v: boolean) => void; testId: string
}) {
  return (
    <label style={{ display: 'flex', alignItems: 'center', gap: 3, cursor: 'pointer' }}>
      <input
        type="checkbox"
        data-testid={testId}
        checked={checked}
        onChange={(e) => onChange(e.target.checked)}
        style={{ margin: 0 }}
      />
      {label}
    </label>
  )
}

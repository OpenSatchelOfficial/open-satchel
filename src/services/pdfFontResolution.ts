// Font resolution for PDF paragraph edits.
//
// When the user edits a paragraph, we want the re-drawn text to match
// the original font so the save output looks visually continuous. The
// original paragraph's font name is known (from pdfjs's styles map);
// this service takes that name + style flags and returns the actual
// font-file bytes from the user's system so pd-lib can embed them on
// save. Falls back silently when no match exists — save then uses the
// pd-lib Standard (Helvetica/Times/Courier) placeholder.
//
// Strategy — first slice of M2 font auto-import:
//   1. Cache the system font list once per session (listSystem is
//      walkdir + ttf-parser over the OS Fonts directory; ~100ms on a
//      typical machine, not worth re-querying per edit).
//   2. Match by family name first (normalized: lowercase, strip
//      spaces/hyphens), falling back to fuzzy substring when the
//      family names don't line up exactly (e.g. pdf says "HelveticaNeue"
//      and the system registers "Helvetica Neue").
//   3. Within a matching family, pick the style that best aligns with
//      the paragraph's bold/italic flags.
//   4. Cache loaded bytes per font id so saving a multi-edit page
//      doesn't re-read the same 1-MB .ttf from disk multiple times.
//
// Future slices will add:
//   - Extract fonts embedded IN the PDF (covers fonts the user doesn't
//     have installed), via a new Rust command that pulls /FontFile2
//     streams out of the PDF's Font dicts.
//   - Google Fonts auto-download for free-licensed families the system
//     lacks.
//   - fsType respect (TrueType OS/2 embedding flags) so we don't
//     re-embed fonts the vendor marked no-embedding.
//
// In browser mode (npm run dev + zenlink), window.api.font.listSystem
// returns [] per the shim — resolveSystemFont always returns null and
// callers fall back cleanly. Tauri mode is where this has effect.

interface FontEntry {
  id: string
  name: string
  family: string
  style: string
  /** The name a PDF uses for it: "SegoeUI-Bold". */
  psName?: string
}

export interface ResolvedFont {
  id: string
  family: string
  style: string
  bytes: Uint8Array
  /** How the family name matched (Session 4): 'exact' = normalized
   *  equality; 'fuzzy' = bidirectional substring containment
   *  ("HelveticaNeue" vs "Helvetica Neue", "ArialMT" vs "Arial").
   *  Fuzzy is load-bearing for PS-suffixed names but can borrow a
   *  WRONG family silently — callers on the engine path record
   *  font.system_match_fuzzy (info) so it is never invisible. */
  matchKind: 'exact' | 'fuzzy'
}

let systemListCache: Promise<FontEntry[]> | null = null
const bytesCache = new Map<string, Uint8Array>()

/** Reset caches — used by tests; production code only calls this once
 *  implicitly via first lookup. */
export function _resetFontResolutionCaches(): void {
  systemListCache = null
  bytesCache.clear()
}

async function getSystemFonts(): Promise<FontEntry[]> {
  if (!systemListCache) {
    systemListCache = window.api.font.listSystem().catch(() => [])
  }
  return systemListCache
}

/** Normalize family/style for matching: lowercase, strip whitespace and
 *  hyphens. This lets "Helvetica Neue", "HelveticaNeue", and
 *  "helvetica-neue" all resolve to the same key. */
function norm(s: string): string {
  return s.toLowerCase().replace(/\s+/g, '').replace(/[-_]/g, '')
}

/** Is this style string bold? */
function styleIsBold(style: string): boolean {
  const n = norm(style)
  return /bold|black|heavy|semibold|demibold/.test(n)
}

/** Is this style string italic/oblique? */
function styleIsItalic(style: string): boolean {
  const n = norm(style)
  return /italic|oblique/.test(n)
}

/** Score how well `entry.style` matches the requested bold/italic flags.
 *  Higher is better; we use this to pick between e.g. "Regular", "Light",
 *  "Bold" when the paragraph wants bold. */
function styleScore(entryStyle: string, wantBold: boolean, wantItalic: boolean): number {
  const eBold = styleIsBold(entryStyle)
  const eItalic = styleIsItalic(entryStyle)
  let score = 0
  score += eBold === wantBold ? 2 : 0
  score += eItalic === wantItalic ? 2 : 0
  // Penalty for being further from "Regular" when nothing is requested —
  // picks plain over Light/Thin/Condensed.
  if (!wantBold && !wantItalic) {
    const n = norm(entryStyle)
    if (n === 'regular' || n === 'book' || n === 'roman' || n === '') score += 1
    if (/(light|thin|condensed|narrow|extra|ultra|black)/.test(n) && !eBold) score -= 1
  }
  return score
}

/** Extract the first family name from a font-family CSS-style string.
 *  pdfjs fontFamily looks like `'Helvetica', -apple-system, ...`.
 *  Exported (Session 2): degradation records must name the PRIMARY
 *  family the document asked for — the full stack always carries a
 *  Standard-14 tail (normalizeFontFamily), which both defeats the
 *  alias/severity classifier and reads as noise in the toast. */
export function primaryFamily(family: string): string {
  if (!family) return ''
  const first = family.split(',')[0]?.trim() ?? ''
  return first.replace(/^['"]/, '').replace(/['"]$/, '')
}

async function loadBytes(f: FontEntry, matchKind: 'exact' | 'fuzzy'): Promise<ResolvedFont | null> {
  let bytes = bytesCache.get(f.id)
  if (!bytes) {
    try {
      bytes = await window.api.font.getBytes(f.id)
    } catch {
      return null
    }
    if (!bytes || bytes.byteLength === 0) return null
    bytesCache.set(f.id, bytes)
  }
  return { id: f.id, family: f.family, style: f.style, bytes, matchKind }
}

/**
 * Resolve a PDF paragraph's font description to an installed system font
 * file. Returns null when no reasonable match exists — caller should
 * fall back to a pd-lib Standard font.
 */
export async function resolveSystemFont(
  family: string,
  bold: boolean,
  italic: boolean,
): Promise<ResolvedFont | null> {
  const primary = primaryFamily(family)
  if (!primary) return null

  const fonts = await getSystemFonts()
  if (fonts.length === 0) return null

  const target = norm(primary)

  // Collect every system font whose family matches the target name.
  // Exact family match first, then fuzzy substring in either direction
  // (covers "HelveticaNeue" vs "Helvetica Neue", "TimesNewRoman" vs
  // "Times New Roman", etc.).
  let matchKind: 'exact' | 'fuzzy' = 'exact'
  // A PDF names a font by its PostScript name, which can differ from the
  // family it is installed as ("ArialMT").
  const named = fonts.find((f) => f.psName && norm(f.psName) === target)
  const installedAs = named ? norm(named.family) : target
  let matches: FontEntry[] = fonts.filter((f) => norm(f.family) === installedAs)
  if (matches.length === 0) {
    matchKind = 'fuzzy'
    matches = fonts.filter((f) => {
      const fn = norm(f.family)
      return fn.includes(target) || target.includes(fn)
    })
  }
  if (matches.length === 0) return null

  // Within the matches, pick the best style.
  let best: FontEntry | null = null
  let bestScore = -Infinity
  for (const m of matches) {
    const score = styleScore(m.style, bold, italic)
    if (score > bestScore) {
      bestScore = score
      best = m
    }
  }
  if (!best) return null

  return loadBytes(best, matchKind)
}

/** The built-in family closest to a font, by the first name of its list: lists
 *  of sans fonts end in "sans-serif", which says nothing about serifs.
 *  Mirrors resolve_family in bake.rs. */
export function builtInFamilyFor(family: string | undefined): 'Helvetica' | 'TimesRoman' | 'Courier' {
  const name = primaryFamily(family ?? '').toLowerCase()
  if (/courier|mono(?!type)|consolas|menlo|inconsolata|fixed|typewriter/.test(name)) return 'Courier'
  if (
    /times|serif|roman|georgia|cambria|garamond|palatino|bookman|book antiqua|baskerville|caslon|didot|minion|constantia/.test(name) &&
    !name.includes('sans')
  ) return 'TimesRoman'
  return 'Helvetica'
}

/** An installed font that looks like the built-in one and has many more letters. */
export const WIDE_FONTS = {
  Helvetica: 'Arial',
  TimesRoman: 'Times New Roman',
  Courier: 'Courier New',
} as const

// ── Letters the built-in fonts have ───────────────────────────────

/** The 27 Windows-1252 specials encode_winansi (bake.rs) maps into
 *  0x80–0x9F. PINNED to the Rust table — the same list appears in
 *  bake.rs's winansi tests. */
const WINANSI_SPECIAL_CODEPOINTS = new Set([
  0x20ac, 0x201a, 0x0192, 0x201e, 0x2026, 0x2020, 0x2021, 0x02c6,
  0x2030, 0x0160, 0x2039, 0x0152, 0x017d, 0x2018, 0x2019, 0x201c,
  0x201d, 0x2022, 0x2013, 0x2014, 0x02dc, 0x2122, 0x0161, 0x203a,
  0x0153, 0x017e, 0x0178,
])

/** Mirrors encode_winansi's coverage (bake.rs): ASCII 0x20–0x7E,
 *  Latin-1 0xA0–0xFF, the cp1252 specials. \n and \r never reach the
 *  encoder (line splits). */
export function winAnsiCoversCodepoint(cp: number): boolean {
  if (cp === 0x0a || cp === 0x0d) return true
  if (cp >= 0x20 && cp <= 0x7e) return true
  if (cp >= 0xa0 && cp <= 0xff) return true
  return WINANSI_SPECIAL_CODEPOINTS.has(cp)
}

/** Unique codepoints in `text` that the built-in fonts cannot draw. */
export function winAnsiUncoveredCodepoints(text: string): number[] {
  const missing = new Set<number>()
  for (const ch of text) {
    const cp = ch.codePointAt(0)!
    if (!winAnsiCoversCodepoint(cp)) missing.add(cp)
  }
  return Array.from(missing)
}

/** Deliberate save refusal: replacement text contains characters NO
 *  available font can draw. The alternatives were a silent character
 *  drop (the pre-Session-1 behavior) or a three-layer crash ending in
 *  pdf-lib's WinAnsi error. Thrown OUT of the save — refused saves
 *  write no report (Session-3 contract), so the message itself names
 *  the characters and paragraphs. */
export class UnencodableReplacementError extends Error {
  constructor(codepoints: number[], paragraphIds: string[]) {
    const chars = codepoints
      .slice(0, 8)
      .map((cp) => {
        const printable = (() => {
          try { return String.fromCodePoint(cp) } catch { return '?' }
        })()
        return `U+${cp.toString(16).toUpperCase().padStart(4, '0')} (${printable})`
      })
      .join(', ')
    super(
      `save refused: replacement text contains characters no available font can draw: ${chars}` +
        (codepoints.length > 8 ? ` (+${codepoints.length - 8} more)` : '') +
        ` in paragraph(s) ${paragraphIds.join(', ')}. ` +
        'Remove the characters or install a font that covers them.',
    )
    this.name = 'UnencodableReplacementError'
  }
}

/** Standard 14 family detector: anything that looks Helvetica / Times /
 *  Courier shaped. For the Session-5 alignment-routing faithfulness guard
 *  (pdfLayoutEnrichment.ts). */
export function isStandard14Family(family: string | undefined): boolean {
  const s = (family ?? '').toLowerCase()
  if (!s) return true // missing → Helvetica fallback, no embed needed
  if (
    s.includes('helvetica') || s.includes('arial') || s.includes('sans-serif') ||
    s.includes('calibri') || s.includes('system-ui') || s.includes('-apple-system')
  ) return true
  if (s.includes('times') || s.includes('serif') || s.includes('roman') ||
      s.includes('georgia') || s.includes('cambria')) return true
  if (s.includes('courier') || s.includes('mono') || s.includes('consolas') ||
      s.includes('menlo') || s.includes('inconsolata') || s.includes('fixed')) return true
  return false
}

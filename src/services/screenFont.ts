// Windows lists a font under another name than a PDF does: "ArialMT",
// "TimesNewRomanPS-BoldMT" and "Calibri-Italic" are installed as "Arial",
// "Times New Roman" and "Calibri". With the name from the file the editor falls
// back to another font, and the text runs wider than it does on the page.

const GENERIC = /^(?:-|(?:sans-serif|serif|monospace|system-ui)$)/i

/** "TimesNewRoman" -> "Times New Roman", "SegoeUI" -> "Segoe UI". */
function spaced(name: string): string {
  return name.replace(/([a-z])([A-Z])/g, '$1 $2').replace(/([A-Z])([A-Z][a-z])/g, '$1 $2')
}

/** The CSS font list for showing text in the font a paragraph names. Only for the
 *  screen: an edit keeps the name from the file, which the save looks up itself. */
export function screenFontFamily(stack: string): string {
  const parts = /^\s*(?:'([^']*)'|"([^"]*)"|([^,]*))\s*,?([\s\S]*)$/.exec(stack)
  const name = (parts?.[1] ?? parts?.[2] ?? parts?.[3] ?? '').trim()
  if (!name || GENERIC.test(name)) return stack
  const family = name.replace(/^[A-Z]{6}\+/, '').split(/[-,]/)[0]
  const short = family.replace(/(?:PS)?(?:MT)?$/, '')
  const names = [name, spaced(family), short, spaced(short)].filter((n) => n && !/["\\]/.test(n))
  const rest = parts?.[4].trim()
  return [...new Set(names)].map((n) => `"${n}"`).join(', ') + (rest ? `, ${rest}` : '')
}

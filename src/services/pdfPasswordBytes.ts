// A PDF password is a run of bytes, and which bytes "ä" becomes depends on the
// encryption. AES-256 uses UTF-8 (ISO 32000-2, 7.6.4.3.3). The older kinds use
// PDFDocEncoding, one byte per character, which has no Cyrillic, Greek or CJK.
//
// zgapdfsigner takes a string and uses each character code as one byte, so the
// byte string made here has to be what it gets.

/** PDFDocEncoding where it differs from Latin-1 (ISO 32000-1, Annex D.2). */
const PDF_DOC_SPECIAL: Record<string, number> = {
  '\u02D8': 0x18, '\u02C7': 0x19, '\u02C6': 0x1a, '\u02D9': 0x1b, '\u02DD': 0x1c, '\u02DB': 0x1d, '\u02DA': 0x1e, '\u02DC': 0x1f,
  '\u2022': 0x80, '\u2020': 0x81, '\u2021': 0x82, '\u2026': 0x83, '\u2014': 0x84, '\u2013': 0x85, '\u0192': 0x86, '\u2044': 0x87,
  '\u2039': 0x88, '\u203A': 0x89, '\u2212': 0x8a, '\u2030': 0x8b, '\u201E': 0x8c, '\u201C': 0x8d, '\u201D': 0x8e, '\u2018': 0x8f,
  '\u2019': 0x90, '\u201A': 0x91, '\u2122': 0x92, '\uFB01': 0x93, '\uFB02': 0x94, '\u0141': 0x95, '\u0152': 0x96, '\u0160': 0x97,
  '\u0178': 0x98, '\u017D': 0x99, '\u0131': 0x9a, '\u0142': 0x9b, '\u0153': 0x9c, '\u0161': 0x9d, '\u017E': 0x9e, '\u20AC': 0xa0,
}

/** One spelling per password: "ä" typed as one key or as a + dots is the same. */
export function normalizePassword(password: string): string {
  return password.normalize('NFKC')
}

/** UTF-8 bytes, cut at the 127 the format allows. */
export function aes256PasswordBytes(password: string): Uint8Array {
  return new TextEncoder().encode(normalizePassword(password)).subarray(0, 127)
}

/** PDFDocEncoding bytes, or null when a character has none. */
export function legacyPasswordBytes(password: string): Uint8Array | null {
  const out: number[] = []
  for (const ch of password.normalize('NFC')) {
    const special = PDF_DOC_SPECIAL[ch]
    const code = ch.codePointAt(0)!
    if (special !== undefined) out.push(special)
    else if ((code >= 0x20 && code <= 0x7e) || (code >= 0xa1 && code <= 0xff && code !== 0xad)) out.push(code)
    else return null
  }
  return Uint8Array.from(out)
}

export const bytesToBinaryString = (bytes: Uint8Array): string => {
  let s = ''
  for (const b of bytes) s += String.fromCharCode(b)
  return s
}

/** Shown to the user as it is. */
export class PasswordNotEncodableError extends Error {
  constructor() {
    super('This password has a character that only AES-256 can use. Pick AES-256, or change the password.')
    this.name = 'PasswordNotEncodableError'
  }
}

/** The password as zgapdfsigner has to be given it. */
export function passwordForZga(password: string, aes256: boolean): string {
  if (aes256) return bytesToBinaryString(aes256PasswordBytes(password))
  const bytes = legacyPasswordBytes(password)
  if (!bytes) throw new PasswordNotEncodableError()
  return bytesToBinaryString(bytes)
}

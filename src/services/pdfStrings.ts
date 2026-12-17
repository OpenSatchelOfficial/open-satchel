// Text the user typed, as a string in a PDF.
//
// pdf-lib writes `PDFString.of(text)` between brackets exactly as it is given.
// An odd bracket or a backslash then ends the string in the wrong place, which
// breaks everything around it, so "ok :)" could make a whole note disappear.
// Letters outside ASCII lose half of their bytes.

import { PDFHexString, PDFString } from 'pdf-lib'

/** True when the brackets pair up and no backslash is left over at the end. */
function staysWhole(text: string): boolean {
  let open = 0
  for (let i = 0; i < text.length; i++) {
    if (text[i] === '\\') {
      if (++i === text.length) return false
    } else if (text[i] === '(') open++
    else if (text[i] === ')' && --open < 0) return false
  }
  return open === 0
}

/** For text that people read: titles, notes, descriptions. */
export function pdfText(text: string): PDFString | PDFHexString {
  return /^[^\\\u0080-\uffff]*$/.test(text) && staysWhole(text)
    ? PDFString.of(text)
    : PDFHexString.fromText(text)
}

/** For the name of a place in the file. Links look it up byte by byte, so a
 *  name that was read from the file as it is goes back the same way. */
export function pdfPlaceName(name: string): PDFString | PDFHexString {
  return staysWhole(name) && !/[\u0100-\uffff]/.test(name) ? PDFString.of(name) : PDFHexString.fromText(name)
}

/** For a web address, which may only hold ASCII. */
export function pdfUrl(url: string): PDFString {
  const ascii = url.replace(/[\u0080-\uffff]+/g, encodeURIComponent)
  return PDFString.of(staysWhole(ascii) ? ascii : ascii.replace(/[\\()]/g, '\\$&'))
}

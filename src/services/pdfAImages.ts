// What PDF/A asks of the pictures in a file.
//
// No PDF/A level allows /Interpolate true. PDF/A-1 also has no transparency, so
// a picture with a soft mask (a PNG logo with see-through edges) is blended
// onto white and the mask goes. Pictures stored in a way this code can't read
// are left alone and counted, so the report can say so.

import { PDFArray, PDFBool, PDFDict, PDFDocument, PDFName, PDFNumber, PDFRawStream, PDFRef } from 'pdf-lib'
import pako from 'pako'

export interface ImageCleanup {
  bytes: Uint8Array
  /** Pictures whose see-through parts are now white. */
  blended: number
  /** Pictures that still have a soft mask. */
  left: number
}

interface Pixels { data: Uint8Array; width: number; height: number; channels: 1 | 3 }

type Ctx = PDFDocument['context']
const N = PDFName.of

const intOf = (ctx: Ctx, dict: PDFDict, key: string): number | null => {
  const v = ctx.lookup(dict.get(N(key)))
  return v instanceof PDFNumber ? v.asNumber() : null
}

/** Undo PNG row filters (Predictor 10 and up). */
function undoPngRows(data: Uint8Array, rowBytes: number, pixelBytes: number): Uint8Array {
  const rows = Math.floor(data.length / (rowBytes + 1))
  const out = new Uint8Array(rows * rowBytes)
  for (let y = 0; y < rows; y++) {
    const type = data[y * (rowBytes + 1)]
    const src = y * (rowBytes + 1) + 1
    const dst = y * rowBytes
    for (let x = 0; x < rowBytes; x++) {
      const a = x >= pixelBytes ? out[dst + x - pixelBytes] : 0
      const b = y > 0 ? out[dst + x - rowBytes] : 0
      const c = y > 0 && x >= pixelBytes ? out[dst + x - rowBytes - pixelBytes] : 0
      let add = 0
      if (type === 1) add = a
      else if (type === 2) add = b
      else if (type === 3) add = (a + b) >> 1
      else if (type === 4) {
        const p = a + b - c
        const pa = Math.abs(p - a), pb = Math.abs(p - b), pc = Math.abs(p - c)
        add = pa <= pb && pa <= pc ? a : pb <= pc ? b : c
      }
      out[dst + x] = (data[src + x] + add) & 0xff
    }
  }
  return out
}

function channelsOf(ctx: Ctx, dict: PDFDict): 1 | 3 | null {
  const cs = ctx.lookup(dict.get(N('ColorSpace')))
  const name = cs instanceof PDFArray ? ctx.lookup(cs.get(0))?.toString() : cs?.toString()
  if (name === '/DeviceRGB' || name === '/CalRGB') return 3
  if (name === '/DeviceGray' || name === '/CalGray') return 1
  if (name === '/ICCBased' && cs instanceof PDFArray) {
    const icc = ctx.lookup(cs.get(1))
    const n = icc instanceof PDFRawStream ? intOf(ctx, icc.dict, 'N') : null
    return n === 1 || n === 3 ? n : null
  }
  return null
}

/** Plain 8-bit gray or RGB pixels, or null when the picture is stored as
 *  anything this does not read (JPEG, indexed colour, CMYK, 1-bit). */
function readPixels(ctx: Ctx, image: PDFRawStream): Pixels | null {
  const { dict } = image
  const width = intOf(ctx, dict, 'Width')
  const height = intOf(ctx, dict, 'Height')
  const channels = channelsOf(ctx, dict)
  if (!width || !height || !channels || intOf(ctx, dict, 'BitsPerComponent') !== 8) return null
  if (dict.get(N('Decode')) || dict.get(N('Mask'))) return null

  const single = (key: string) => {
    const v = ctx.lookup(dict.get(N(key)))
    return v instanceof PDFArray ? (v.size() === 1 ? ctx.lookup(v.get(0)) : null) : v
  }
  const filter = single('Filter')
  if (filter === null) return null
  let data = image.contents
  if (filter !== undefined) {
    if (filter.toString() !== '/FlateDecode') return null
    try {
      data = pako.inflate(data)
    } catch {
      return null
    }
    const parms = single('DecodeParms')
    if (parms instanceof PDFDict) {
      const predictor = intOf(ctx, parms, 'Predictor') ?? 1
      if (predictor >= 10) {
        if ((intOf(ctx, parms, 'Columns') ?? 1) !== width || (intOf(ctx, parms, 'Colors') ?? 1) !== channels) return null
        data = undoPngRows(data, width * channels, channels)
      } else if (predictor !== 1) return null
    }
  }
  return data.length >= width * height * channels ? { data, width, height, channels } : null
}

export async function cleanImagesForPdfA(bytes: Uint8Array, noTransparency: boolean): Promise<ImageCleanup> {
  const doc = await PDFDocument.load(bytes)
  const ctx = doc.context
  let changed = false
  let blended = 0
  let left = 0

  const masks = new Set<string>()
  const images: [PDFRef, PDFRawStream][] = []
  for (const [ref, obj] of ctx.enumerateIndirectObjects()) {
    if (!(obj instanceof PDFRawStream) || obj.dict.get(N('Subtype'))?.toString() !== '/Image') continue
    images.push([ref, obj])
    const mask = obj.dict.get(N('SMask'))
    if (mask instanceof PDFRef) masks.add(mask.toString())
  }

  for (const [ref, image] of images) {
    if (ctx.lookup(image.dict.get(N('Interpolate'))) === PDFBool.True) {
      image.dict.delete(N('Interpolate'))
      changed = true
    }
    if (!noTransparency || masks.has(ref.toString())) continue
    const maskStream = ctx.lookup(image.dict.get(N('SMask')))
    if (!(maskStream instanceof PDFRawStream)) continue

    const picture = readPixels(ctx, image)
    const mask = readPixels(ctx, maskStream)
    if (!picture || !mask || mask.channels !== 1 || maskStream.dict.get(N('Matte'))) {
      left++
      continue
    }
    const { data, width, height, channels } = picture
    const out = new Uint8Array(width * height * channels)
    for (let y = 0; y < height; y++) {
      const my = Math.floor((y * mask.height) / height) * mask.width
      for (let x = 0; x < width; x++) {
        const alpha = mask.data[my + Math.floor((x * mask.width) / width)]
        const at = (y * width + x) * channels
        for (let c = 0; c < channels; c++) {
          out[at + c] = Math.round((data[at + c] * alpha + 255 * (255 - alpha)) / 255)
        }
      }
    }
    const dict = image.dict.clone(ctx)
    for (const key of ['SMask', 'DecodeParms', 'Length']) dict.delete(N(key))
    dict.set(N('Filter'), N('FlateDecode'))
    ctx.assign(ref, PDFRawStream.of(dict, pako.deflate(out)))
    blended++
    changed = true
  }
  return { bytes: changed ? new Uint8Array(await doc.save({ useObjectStreams: false })) : bytes, blended, left }
}

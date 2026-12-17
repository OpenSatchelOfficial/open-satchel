import {
  PDFArray, PDFDict, PDFDocument, PDFHexString, PDFName, PDFNull, PDFNumber, PDFObjectCopier, PDFPage,
  PDFRawStream, PDFRef, PDFString,
  type PDFObject,
} from 'pdf-lib'

const key = (name: string): PDFName => PDFName.of(name)

function dictIn(owner: PDFDict, name: string): PDFDict | undefined {
  const value = owner.lookup(key(name))
  return value instanceof PDFDict ? value : undefined
}

function textOf(value: PDFObject | undefined): string | undefined {
  return value instanceof PDFString || value instanceof PDFHexString || value instanceof PDFName
    ? value.decodeText() : undefined
}

/** The boxes, links and notes on a page, last one first so they can be taken out. */
function eachOnPage(page: PDFPage, act: (item: PDFDict, at: number, list: PDFArray) => void): void {
  const annots = page.node.Annots()
  for (let i = annots ? annots.size() - 1 : -1; i >= 0; i--) {
    const item = (annots as PDFArray).lookup(i)
    if (item instanceof PDFDict) act(item, i, annots as PDFArray)
  }
}

/** Copies pages into a document, and nothing but those pages.
 *
 *  pdf-lib's own copyPages follows every link, so a page with a link to another
 *  page took that page along too: not shown, but with all its text in the file.
 *  The link then led to the hidden copy. Here a link leads to the copy of its
 *  page, or nowhere if that page was not asked for. */
export async function copyPagesOnly(
  dest: PDFDocument,
  source: PDFDocument,
  indices: number[],
): Promise<PDFPage[]> {
  await source.flush()
  if (source !== dest) spellOutNamedLinks(source, indices)
  const copier = PDFObjectCopier.for(source.context, dest.context)
  // What the copier has seen already: a page in here is not copied again.
  const seen = (copier as unknown as { traversedObjects: Map<PDFObject, PDFObject> }).traversedObjects
  const pages = source.getPages()
  for (const page of pages) seen.set(page.ref, source === dest ? page.ref : PDFNull)
  const refs = indices.map(() => dest.context.nextRef())
  indices.map((index, i) => [pages[index].ref, refs[i]] as const)
    .reverse()
    .forEach(([from, to]) => seen.set(from, to))
  return indices.map((index, i) => {
    const node = copier.copy(pages[index].node)
    dest.context.assign(refs[i], node)
    return PDFPage.of(node, refs[i], dest)
  })
}

/** Takes a box out of a field. The answers of a choice are listed in the order
 *  of its boxes. */
function takeOut(field: PDFDict, kids: PDFArray, at: number): void {
  const answers = field.lookup(key('Opt'))
  if (field.lookup(key('FT')) === key('Btn') && answers instanceof PDFArray && answers.size() === kids.size()) {
    answers.remove(at)
  }
  kids.remove(at)
}

/** A new file with only these pages, in which forms can still be filled in. */
export async function fileOfPages(source: PDFDocument, indices: number[]): Promise<PDFDocument> {
  const doc = await PDFDocument.create()
  const pages = await copyPagesOnly(doc, source, indices)
  for (const page of pages) doc.addPage(page)
  keepFormFields(doc, source, pages)
  dropDeadLinks(doc)
  pruneUnreachablePdfObjects(doc)
  return doc
}

/** A page can get its turn and its edges from the group it is in. A page that
 *  comes from elsewhere must not pick those up. */
export function standAlone(page: PDFPage): PDFPage {
  for (const [name, value] of [['Rotate', PDFNumber.of(0)], ['CropBox', page.node.MediaBox()]] as const) {
    if (!page.node.get(key(name)) && page.node.getInheritableAttribute(key(name))) page.node.set(key(name), value)
  }
  return page
}

/** Puts pages at the end of a file: a copy of a page for its number, an empty
 *  page for null. `renamed` has the new field names on each copy. */
export async function appendPages(
  bytes: Uint8Array,
  wanted: (number | null)[],
): Promise<{ bytes: Uint8Array; renamed: Map<string, string>[] }> {
  const doc = await PDFDocument.load(bytes, { updateMetadata: false })
  const renamed: Map<string, string>[] = []
  for (const index of wanted) {
    const [copy] = index === null ? [] : await copyPagesOnly(doc, doc, [index])
    const page = standAlone(doc.addPage(copy ?? [595, 842]))
    renamed.push(copy ? keepFormFields(doc, doc, [page]) : new Map())
  }
  pruneUnreachablePdfObjects(doc)
  return { bytes: new Uint8Array(await doc.save()), renamed }
}

/** Where a link or a bookmark leads within its file: the page and the spot on it. */
function placeOf(
  owner: PDFDict,
  named: () => Map<string, PDFObject>,
): { holder: PDFDict; entry: string; place: PDFArray; byName: boolean } | undefined {
  const action = dictIn(owner, 'A')
  const jumps = action?.lookup(key('S')) === key('GoTo') && !action.has(key('Next'))
  const [holder, entry] = owner.has(key('Dest')) ? [owner, 'Dest'] : [jumps ? action : undefined, 'D']
  let place = holder?.lookup(key(entry))
  const name = textOf(place)
  if (name !== undefined) place = named().get(name)
  if (place instanceof PDFDict) place = place.lookup(key('D'))
  return holder && place instanceof PDFArray && place.size() > 0
    ? { holder, entry, place, byName: name !== undefined } : undefined
}

/** The places a file has names for, so that links can use the name. */
function namedPlaces(doc: PDFDocument): () => Map<string, PDFObject> {
  let found: Map<string, PDFObject> | undefined
  return () => {
    if (found) return found
    const places = found = new Map<string, PDFObject>()
    for (const [name, value] of dictIn(doc.catalog, 'Dests')?.entries() ?? []) {
      const place = doc.context.lookup(value)
      if (place) places.set(name.decodeText(), place)
    }
    const visited = new Set<PDFDict>()
    const walk = (node: PDFDict | undefined): void => {
      if (!node || visited.has(node)) return
      visited.add(node)
      const list = node.lookup(key('Names'))
      for (let i = 0; list instanceof PDFArray && i + 1 < list.size(); i += 2) {
        const name = textOf(list.lookup(i))
        const place = list.lookup(i + 1)
        if (name !== undefined && place) places.set(name, place)
      }
      const kids = node.lookup(key('Kids'))
      for (let i = 0; kids instanceof PDFArray && i < kids.size(); i++) {
        const kid = kids.lookup(i)
        if (kid instanceof PDFDict) walk(kid)
      }
    }
    const names = dictIn(doc.catalog, 'Names')
    walk(names && dictIn(names, 'Dests'))
    return places
  }
}

/** The names stay behind when pages are copied, so their links get the place itself. */
function spellOutNamedLinks(source: PDFDocument, indices: number[]): void {
  const named = namedPlaces(source)
  const pages = source.getPages()
  for (const index of new Set(indices)) {
    eachOnPage(pages[index], (item) => {
      if (item.lookup(key('Subtype')) !== key('Link')) return
      const target = placeOf(item, named)
      if (target?.byName) target.holder.set(key(target.entry), target.place)
    })
  }
}

/** Removes the links and bookmarks that lead to a page that is not in the file.
 *  A bookmark with others under it stays as their heading. */
export function dropDeadLinks(doc: PDFDocument, pages = doc.getPages()): void {
  const here = new Set<PDFObject>(doc.getPages().map((page) => page.ref))
  const named = namedPlaces(doc)
  const isDead = (owner: PDFDict): boolean => {
    const page = placeOf(owner, named)?.place.get(0)
    return page === PDFNull || (page instanceof PDFRef && !here.has(page))
  }
  for (const page of pages) {
    eachOnPage(page, (item, at, list) => {
      if (item.lookup(key('Subtype')) !== key('Link') || !isDead(item)) return
      const ref = list.get(at)
      list.remove(at)
      if (ref instanceof PDFRef) doc.context.delete(ref)
    })
  }

  const visited = new Set<PDFObject>()
  /** Tidies what is under a bookmark. True if anything went. */
  const tidy = (owner: PDFDict): boolean => {
    const left: [PDFRef, PDFDict][] = []
    let changed = false
    let ref = owner.get(key('First'))
    while (ref instanceof PDFRef && !visited.has(ref)) {
      visited.add(ref)
      const item = doc.context.lookup(ref)
      if (!(item instanceof PDFDict)) break
      let touched = tidy(item)
      if (isDead(item)) {
        item.delete(key('Dest'))
        item.delete(key('A'))
        touched = true
      }
      const leads = ['First', 'Dest', 'A'].some((entry) => item.has(key(entry)))
      if (!touched || leads) left.push([ref, item])
      changed ||= touched
      ref = item.get(key('Next'))
    }
    if (!changed) return false
    let rows = 0
    left.forEach(([, item], i) => {
      const [before, after] = [left[i - 1]?.[0], left[i + 1]?.[0]]
      if (before) item.set(key('Prev'), before)
      else item.delete(key('Prev'))
      if (after) item.set(key('Next'), after)
      else item.delete(key('Next'))
      const below = item.lookup(key('Count'))
      rows += 1 + (below instanceof PDFNumber ? Math.max(0, below.asNumber()) : 0)
    })
    if (left.length === 0) {
      for (const entry of ['First', 'Last', 'Count']) owner.delete(key(entry))
      return true
    }
    owner.set(key('First'), left[0][0])
    owner.set(key('Last'), left[left.length - 1][0])
    // Less than zero means that the bookmark is folded up.
    const count = owner.lookup(key('Count'))
    const folded = count instanceof PDFNumber && count.asNumber() < 0
    owner.set(key('Count'), PDFNumber.of(folded ? -rows : rows))
    return true
  }
  const outlines = dictIn(doc.catalog, 'Outlines')
  if (outlines && tidy(outlines) && !outlines.has(key('First'))) {
    doc.catalog.delete(key('Outlines'))
    if (doc.catalog.lookup(key('PageMode')) === key('UseOutlines')) doc.catalog.delete(key('PageMode'))
  }

  // Where the file opens. An array here is the place itself.
  const start = doc.catalog.lookup(key('OpenAction'))
  const opening = doc.context.obj({})
  if (start) opening.set(key(start instanceof PDFDict ? 'A' : 'Dest'), start)
  if (isDead(opening)) doc.catalog.delete(key('OpenAction'))
}

/** Lets the form fields on copied pages work in the file they are in now. The
 *  page brings its boxes along, but a field only works if the file lists it.
 *  Two fields with one name would share what is typed in them, so a field gets
 *  another name if its own is taken. Returns those, old name to new name. */
export function keepFormFields(
  dest: PDFDocument,
  source: PDFDocument,
  pages: PDFPage[],
): Map<string, string> {
  const renamed = new Map<string, string>()
  const from = dictIn(source.catalog, 'AcroForm')
  if (!from) return renamed

  // Boxes on these pages, and the groups they are in.
  const kept = new Set<PDFObject>()
  const top = new Map<PDFRef, PDFDict>()
  for (const page of pages) {
    const found: [PDFRef, PDFDict][] = []
    eachOnPage(page, (item, at, list) => {
      if (item.lookup(key('Subtype')) !== key('Widget')) return
      let ref = list.get(at)
      if (!(ref instanceof PDFRef)) list.set(at, ref = dest.context.register(item))
      const line: [PDFRef, PDFDict][] = [[ref as PDFRef, item]]
      for (;;) {
        const [, field] = line[line.length - 1]
        const above = dictIn(field, 'Parent')
        const aboveRef = field.get(key('Parent'))
        if (!above || !(aboveRef instanceof PDFRef) || line.some(([seen]) => seen === aboveRef)) break
        line.push([aboveRef, above])
      }
      const has = (entry: string): PDFObject | undefined =>
        line.map(([, field]) => field.lookup(key(entry))).find((value) => value)
      // A signature is about the file it was made in.
      if (!has('T') || (has('FT') === key('Sig') && has('V'))) return
      for (const [seen] of line) kept.add(seen)
      found.unshift(line[line.length - 1])
    })
    for (const [ref, field] of found) top.set(ref, field)
  }
  if (top.size === 0) return renamed
  const leaveOthers = (field: PDFDict): void => {
    const kids = field.lookup(key('Kids'))
    for (let i = kids instanceof PDFArray ? kids.size() - 1 : -1; i >= 0; i--) {
      const kid = (kids as PDFArray).lookup(i)
      if (kept.has((kids as PDFArray).get(i)) && kid instanceof PDFDict) leaveOthers(kid)
      else takeOut(field, kids as PDFArray, i)
    }
  }

  let form = dictIn(dest.catalog, 'AcroForm')
  if (!form) dest.catalog.set(key('AcroForm'), dest.context.register(form = dest.context.obj({})))
  let fields = form.lookup(key('Fields'))
  if (!(fields instanceof PDFArray)) form.set(key('Fields'), fields = dest.context.obj([]))
  const list = fields as PDFArray
  const taken = new Set<string>()
  for (let i = 0; i < list.size(); i++) {
    const field = list.lookup(i)
    if (field instanceof PDFDict) taken.add(textOf(field.lookup(key('T'))) ?? '')
  }
  const own = new Set([...top.values()].map((field) => textOf(field.lookup(key('T'))) ?? ''))
  for (const [ref, field] of top) {
    leaveOthers(field)
    const name = textOf(field.lookup(key('T'))) ?? ''
    if (taken.has(name)) {
      let next = renamed.get(name)
      for (let n = 2; !next; n++) {
        if (!taken.has(`${name}_${n}`) && !own.has(`${name}_${n}`)) next = `${name}_${n}`
      }
      renamed.set(name, next)
      field.set(key('T'), PDFHexString.fromText(next))
    }
    // What the old file said for all of its fields.
    for (const entry of source === dest ? [] : ['DA', 'Q']) {
      const value = from.lookup(key(entry))
      if (value && !field.has(key(entry))) field.set(key(entry), value.clone(dest.context))
    }
    list.push(ref)
  }

  if (source !== dest) {
    if (from.has(key('NeedAppearances'))) {
      form.set(key('NeedAppearances'), (from.lookup(key('NeedAppearances')) as PDFObject).clone(dest.context))
    }
    // The fonts that are used when something is typed in.
    const fonts = dictIn(from, 'DR')
    const copy = fonts && PDFObjectCopier.for(source.context, dest.context).copy(fonts)
    const have = dictIn(form, 'DR')
    if (copy && !have) form.set(key('DR'), copy)
    for (const [kind] of copy && have ? copy.entries() : []) {
      const [added, mine] = [dictIn(copy as PDFDict, kind.decodeText()), dictIn(have as PDFDict, kind.decodeText())]
      if (added && !mine) have?.set(kind, added)
      for (const [name, value] of added && mine ? added.entries() : []) {
        if (!mine?.has(name)) mine?.set(name, value)
      }
    }
  }
  return renamed
}

/** Clears what nothing in the file points at any more. */
export function pruneUnreachablePdfObjects(doc: PDFDocument): void {
  const ctx = doc.context as any
  const reachable = new Set<string>()

  const visit = (obj: unknown): void => {
    if (!obj) return
    if (obj instanceof PDFRef) {
      const key = obj.toString()
      if (reachable.has(key)) return
      reachable.add(key)
      try { visit(ctx.lookup(obj)) } catch { /* tolerate dangling refs */ }
      return
    }
    if (obj instanceof PDFDict) {
      for (const [, value] of obj.entries()) visit(value)
      return
    }
    if (obj instanceof PDFArray) {
      for (let i = 0; i < obj.size(); i++) visit(obj.get(i))
      return
    }
    const dict = (obj as { dict?: unknown }).dict
    if (dict instanceof PDFDict) visit(dict)
  }

  visit(ctx.trailerInfo.Root)
  visit(ctx.trailerInfo.Info)
  visit(ctx.trailerInfo.Encrypt)
  visit(ctx.trailerInfo.ID)

  for (const [ref] of ctx.enumerateIndirectObjects() as [PDFRef, unknown][]) {
    if (!reachable.has(ref.toString())) ctx.delete(ref)
  }
}

/** Takes pages that were removed out of the file for good. A bookmark, a link or
 *  a form field can still point at such a page, and that kept its text in the
 *  saved file. Objects that nothing points at any more are left for the caller
 *  to clear. */
export function forgetPages(doc: PDFDocument, removed: PDFPage[]): void {
  const gone = new Set<PDFRef>()
  const eachAnnotation = (page: PDFPage, act: (ref: PDFRef) => void): void => {
    const annots = page.node.Annots()
    for (let i = 0; annots && i < annots.size(); i++) {
      const annot = annots.get(i)
      if (annot instanceof PDFRef) act(annot)
    }
  }
  for (const page of removed) {
    gone.add(page.ref)
    eachAnnotation(page, (ref) => gone.add(ref))
  }
  for (const page of doc.getPages()) eachAnnotation(page, (ref) => gone.delete(ref))

  // Form fields that were only on those pages, with what was filled in.
  const visited = new Set<PDFDict>()
  const clear = (owner: PDFDict, key: string): void => {
    if (visited.has(owner)) return
    visited.add(owner)
    const list = owner.lookup(PDFName.of(key))
    if (!(list instanceof PDFArray)) return
    for (let i = list.size() - 1; i >= 0; i--) {
      const ref = list.get(i)
      const field = list.lookup(i)
      if (field instanceof PDFDict && !(ref instanceof PDFRef && gone.has(ref))) {
        const kids = field.lookup(PDFName.of('Kids'))
        if (!(kids instanceof PDFArray) || kids.size() === 0) continue
        clear(field, 'Kids')
        if (kids.size() > 0) continue
        if (ref instanceof PDFRef) gone.add(ref)
      } else if (!(ref instanceof PDFRef && gone.has(ref))) continue
      takeOut(owner, list, i)
    }
  }
  const form = doc.catalog.lookup(PDFName.of('AcroForm'))
  if (form instanceof PDFDict) {
    clear(form, 'Fields')
    const order = form.lookup(PDFName.of('CO'))
    for (let i = order instanceof PDFArray ? order.size() - 1 : -1; i >= 0; i--) {
      const ref = (order as PDFArray).get(i)
      if (ref instanceof PDFRef && gone.has(ref)) (order as PDFArray).remove(i)
    }
  }
  for (const ref of gone) doc.context.delete(ref)
}

/** Whether a file got this small because pages were deleted, and not because
 *  something went missing on the way. `left` are the pages that stay. */
export async function isSmallerByDeletedPages(
  source: Uint8Array,
  outputSize: number,
  left: number[],
): Promise<boolean> {
  // Pictures, fonts and page contents are saved as they are. The rest can be
  // packed, and takes up about a fifth then.
  const packed = new TextDecoder('latin1').decode(source).includes('/ObjStm')
  const weigh = (doc: PDFDocument): { contents: number; rest: number } => {
    const sum = { contents: 0, rest: 0 }
    for (const [, object] of doc.context.enumerateIndirectObjects()) {
      if (object instanceof PDFRawStream) sum.contents += object.contents.length
      else sum.rest += packed ? object.sizeInBytes() / 5 : object.sizeInBytes() + 40
    }
    return sum
  }
  const doc = await PDFDocument.load(source, { updateMetadata: false })
  const whole = weigh(doc)
  if (whole.contents + whole.rest < source.length / 2) return false // not all of it was read
  const rest = await PDFDocument.create()
  for (const page of await copyPagesOnly(rest, doc, left)) rest.addPage(page)
  return outputSize >= weigh(rest).contents / 2
}

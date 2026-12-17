//! Moves the content of form objects into the page itself.
//!
//! A PDF can keep part of a page, or all of it, in a form object that the page
//! draws with one `Do`. Redaction and text editing look at the page's own text,
//! so they used to miss what sits in there: a redacted page had to be turned
//! into a picture, and an edit left the old words in the file.
//!
//! Drawing a form means: save the state, apply its matrix, clip to its box,
//! draw its content, restore the state. This writes exactly that into the page.
//! A form where that would not be the same thing (see `Unpacker::inline`) stays
//! a form, and a page that does not look and read the same afterwards is not
//! changed at all.

use std::collections::{HashMap, HashSet};

use lopdf::content::{Content, Operation};
use lopdf::{Dictionary, Document, Object, ObjectId, Stream};
use pdfium_render::prelude::Pdfium;

use super::redact_split::{page_content, same_page, save, stream_data};

/// More than this and the page is left as it is.
const MAX_OPERATIONS: usize = 400_000;
const MAX_DEPTH: usize = 12;

/// The parts of the drawing state that decide whether a transparency group
/// looks the same as its content drawn directly.
#[derive(Clone, PartialEq)]
struct Blend {
    solid: [bool; 2],
    normal: bool,
    masked: bool,
}

impl Default for Blend {
    fn default() -> Self {
        Blend { solid: [true, true], normal: true, masked: false }
    }
}

fn resolve<'a>(doc: &'a Document, object: &'a Object) -> Option<&'a Object> {
    doc.dereference(object).ok().map(|(_, o)| o)
}

pub(super) fn dict_in<'a>(doc: &'a Document, parent: &'a Dictionary, key: &[u8]) -> Option<&'a Dictionary> {
    resolve(doc, parent.get(key).ok()?)?.as_dict().ok()
}

fn number(object: &Object) -> Option<f32> {
    match object {
        Object::Integer(n) => Some(*n as f32),
        Object::Real(n) => Some(*n),
        _ => None,
    }
}

fn numbers<const N: usize>(doc: &Document, parent: &Dictionary, key: &[u8]) -> Option<[f32; N]> {
    let array = resolve(doc, parent.get(key).ok()?)?.as_array().ok()?;
    let values: Vec<f32> =
        array.iter().map(|o| number(resolve(doc, o)?)).collect::<Option<_>>()?;
    values.try_into().ok()
}

/// The page's resources, its own or the ones it inherits.
pub(super) fn page_resources(doc: &Document, page: ObjectId) -> Option<Dictionary> {
    let mut at = page;
    for _ in 0..32 {
        let dict = doc.get_dictionary(at).ok()?;
        if let Some(found) = dict_in(doc, dict, b"Resources") {
            return Some(found.clone());
        }
        at = dict.get(b"Parent").ok()?.as_reference().ok()?;
    }
    None
}

struct Unpacker<'a> {
    doc: &'a Document,
    /// The page's resources, with those of every unpacked form added.
    resources: Dictionary,
    /// Page-level names of forms that were unpacked.
    unpacked: HashSet<Vec<u8>>,
    operations: usize,
    next_name: usize,
}

impl<'a> Unpacker<'a> {
    fn category(&mut self, category: &str) -> &mut Dictionary {
        let found = dict_in(self.doc, &self.resources, category.as_bytes()).cloned();
        if !matches!(self.resources.get(category.as_bytes()), Ok(Object::Dictionary(_))) {
            self.resources.set(category, found.unwrap_or_default());
        }
        self.resources
            .get_mut(category.as_bytes())
            .and_then(Object::as_dict_mut)
            .expect("set just above")
    }

    /// The name the page has to use for what a form calls `name`.
    fn name_for(&mut self, form: Option<&Dictionary>, category: &str, name: &[u8]) -> Option<Vec<u8>> {
        let Some(form) = form else {
            return Some(name.to_vec());
        };
        let value = dict_in(self.doc, form, category.as_bytes())?.get(name).ok()?.clone();
        let here = self.category(category);
        if let Some((known, _)) = here.iter().find(|(_, v)| **v == value) {
            return Some(known.clone());
        }
        let here = here.clone();
        loop {
            let fresh = format!("Osf{}", self.next_name).into_bytes();
            self.next_name += 1;
            if !here.has(&fresh) {
                self.category(category).set(fresh.clone(), value);
                return Some(fresh);
            }
        }
    }

    /// Follows `gs`, which is how transparency is switched on.
    fn apply_state(&self, form: Option<&Dictionary>, name: &[u8], blend: &mut Blend) -> Option<()> {
        let from = form.unwrap_or(&self.resources);
        let states = dict_in(self.doc, from, b"ExtGState")?;
        let state = resolve(self.doc, states.get(name).ok()?)?.as_dict().ok()?;
        for (i, key) in [b"ca".as_slice(), b"CA"].into_iter().enumerate() {
            if let Some(value) = state.get(key).ok().and_then(|o| resolve(self.doc, o)) {
                blend.solid[i] = number(value)? >= 1.0;
            }
        }
        if let Some(mode) = state.get(b"BM").ok().and_then(|o| resolve(self.doc, o)) {
            let first = mode.as_array().ok().and_then(|a| a.first()).unwrap_or(mode);
            blend.normal = matches!(first.as_name().ok()?, b"Normal" | b"Compatible");
        }
        if let Some(mask) = state.get(b"SMask").ok().and_then(|o| resolve(self.doc, o)) {
            blend.masked = !matches!(mask.as_name(), Ok(b"None"));
        }
        Some(())
    }

    /// Rewrites one content stream. `form` holds the resources its names refer
    /// to, or `None` for the page itself. `None` back means: cannot be moved.
    fn expand(
        &mut self,
        operations: Vec<Operation>,
        form: Option<&Dictionary>,
        blend: Blend,
        in_group: bool,
        inside: &mut Vec<ObjectId>,
    ) -> Option<Vec<Operation>> {
        self.operations += operations.len();
        if self.operations > MAX_OPERATIONS {
            return None;
        }
        let mut blend = blend;
        let mut saved = Vec::new();
        let mut in_text = false;
        let mut out = Vec::with_capacity(operations.len());
        for mut op in operations {
            let named = |op: &Operation, i: usize| -> Option<Vec<u8>> {
                op.operands.get(i)?.as_name().ok().map(<[u8]>::to_vec)
            };
            let mut rename = None;
            match op.operator.as_str() {
                // lopdf cannot write these back, and stops reading at one.
                "BI" | "ID" | "EI" => return None,
                "q" => saved.push(blend.clone()),
                "Q" => match saved.pop() {
                    Some(before) => blend = before,
                    // It would close a state that belongs to the page.
                    None if form.is_some() => return None,
                    None => {}
                },
                "BT" => in_text = true,
                "ET" => in_text = false,
                "gs" => {
                    let name = named(&op, 0)?;
                    let known = self.apply_state(form, &name, &mut blend);
                    if form.is_some() {
                        known?;
                        if in_group && !blend.normal {
                            return None;
                        }
                    }
                    rename = Some(("ExtGState", 0, name));
                }
                "Tf" => rename = Some(("Font", 0, named(&op, 0)?)),
                "sh" => rename = Some(("Shading", 0, named(&op, 0)?)),
                "cs" | "CS" => {
                    let name = named(&op, 0)?;
                    match name.as_slice() {
                        b"DeviceGray" | b"DeviceRGB" | b"DeviceCMYK" => {}
                        // A pattern is placed relative to the form it is in.
                        b"Pattern" if form.is_some() => return None,
                        b"Pattern" => {}
                        _ => rename = Some(("ColorSpace", 0, name)),
                    }
                }
                "scn" | "SCN" if form.is_some() => {
                    if op.operands.last().is_some_and(|o| o.as_name().is_ok()) {
                        return None;
                    }
                }
                "BDC" | "DP" if form.is_some() => {
                    // Numbered parts belong to the form's own entry in the
                    // reading order. On the page they would name other parts.
                    let i = 1;
                    if let Some(name) = named(&op, i) {
                        let listed = dict_in(self.doc, form?, b"Properties")?.get(&name).ok()?;
                        if resolve(self.doc, listed)?.as_dict().ok()?.has(b"MCID") {
                            return None;
                        }
                        rename = Some(("Properties", i, name));
                    } else if op.operands.get(i)?.as_dict().ok()?.has(b"MCID") {
                        return None;
                    }
                }
                "Do" => {
                    let name = named(&op, 0)?;
                    let target = dict_in(self.doc, form.unwrap_or(&self.resources), b"XObject")
                        .and_then(|d| d.get(&name).ok()?.as_reference().ok());
                    if let (Some(id), false) = (target, in_text) {
                        if let Some(content) = self.inline(id, form, &blend, inside) {
                            out.extend(content);
                            if form.is_none() {
                                self.unpacked.insert(name);
                            }
                            continue;
                        }
                    }
                    rename = Some(("XObject", 0, name));
                }
                _ => {}
            }
            if let (Some((category, at, name)), true) = (rename, form.is_some()) {
                op.operands[at] = Object::Name(self.name_for(form, category, &name)?);
            }
            out.push(op);
        }
        if form.is_some() {
            if in_text {
                return None;
            }
            out.extend(saved.iter().map(|_| Operation::new("Q", vec![])));
        }
        Some(out)
    }

    /// A form's content, ready to stand where its `Do` was.
    fn inline(
        &mut self,
        id: ObjectId,
        parent: Option<&Dictionary>,
        blend: &Blend,
        inside: &mut Vec<ObjectId>,
    ) -> Option<Vec<Operation>> {
        let doc: &'a Document = self.doc;
        let stream = doc.get_object(id).ok()?.as_stream().ok()?;
        let dict = &stream.dict;
        let subtype = resolve(doc, dict.get(b"Subtype").ok()?)?.as_name().ok()?;
        if subtype != b"Form" || inside.contains(&id) || inside.len() >= MAX_DEPTH {
            return None;
        }
        // Layers that can be switched off, and content from another file.
        if [b"OC".as_slice(), b"Ref", b"PS", b"Subtype2"].iter().any(|k| dict.has(k)) {
            return None;
        }
        let mut inner = blend.clone();
        let group = dict_in(self.doc, dict, b"Group");
        if let Some(group) = group {
            // A group is drawn as one picture. That only equals drawing its
            // parts one by one when nothing around it is see-through.
            let knockout = group.get(b"K").ok().and_then(|o| resolve(self.doc, o));
            if *blend != Blend::default() || matches!(knockout, Some(Object::Boolean(true))) {
                return None;
            }
            inner = Blend::default();
        }
        let own = match dict.get(b"Resources") {
            Ok(object) => Some(resolve(self.doc, object)?.as_dict().ok()?.clone()),
            Err(_) => None,
        };
        // Without resources of its own a form uses those of whoever draws it.
        let inherited = own.is_none() && parent.is_none();
        let names = match (&own, parent) {
            (Some(own), _) => own.clone(),
            (None, Some(parent)) => parent.clone(),
            (None, None) => self.resources.clone(),
        };
        if !inherited && !self.same_default_colors(&names) {
            return None;
        }
        let [x0, y0, x1, y1] = numbers::<4>(self.doc, dict, b"BBox")?;
        let matrix = match dict.has(b"Matrix") {
            true => Some(numbers::<6>(self.doc, dict, b"Matrix")?),
            false => None,
        };
        let content = Content::decode(&stream_data(stream)?).ok()?;

        inside.push(id);
        let body = self.expand(content.operations, Some(&names), inner, group.is_some(), inside);
        inside.pop();

        let real = |v: &f32| Object::Real(*v);
        let mut out = vec![Operation::new("q", vec![])];
        if let Some(m) = matrix.filter(|m| *m != [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]) {
            out.push(Operation::new("cm", m.iter().map(real).collect()));
        }
        let clip = [x0.min(x1), y0.min(y1), (x1 - x0).abs(), (y1 - y0).abs()];
        out.push(Operation::new("re", clip.iter().map(real).collect()));
        out.push(Operation::new("W", vec![]));
        out.push(Operation::new("n", vec![]));
        out.extend(body?);
        out.push(Operation::new("Q", vec![]));
        Some(out)
    }

    /// `/DefaultRGB` and the like silently change what plain colours mean.
    fn same_default_colors(&self, form: &Dictionary) -> bool {
        [b"DefaultGray".as_slice(), b"DefaultRGB", b"DefaultCMYK"].iter().all(|key| {
            let of = |from: &Dictionary| {
                dict_in(self.doc, from, b"ColorSpace").and_then(|d| d.get(key).ok()).cloned()
            };
            of(form) == of(&self.resources)
        })
    }
}

/// The page with its forms unpacked: new content and new resources. `None` when
/// there is nothing to unpack, or no certain way to.
fn unpack(doc: &Document, page: ObjectId) -> Option<(Vec<u8>, Dictionary)> {
    let mut unpacker = Unpacker {
        doc,
        resources: page_resources(doc, page)?,
        unpacked: HashSet::new(),
        operations: 0,
        next_name: 1,
    };
    let content = Content::decode(&page_content(doc, page)?).ok()?;
    let operations =
        unpacker.expand(content.operations, None, Blend::default(), false, &mut Vec::new())?;
    if unpacker.unpacked.is_empty() {
        return None;
    }
    // A name that is still listed keeps the old form, and its text, in the file.
    let used: HashSet<&[u8]> = operations
        .iter()
        .filter(|op| op.operator == "Do")
        .filter_map(|op| op.operands.first()?.as_name().ok())
        .collect();
    let gone: Vec<Vec<u8>> =
        unpacker.unpacked.iter().filter(|n| !used.contains(n.as_slice())).cloned().collect();
    let xobjects = unpacker.category("XObject");
    for name in gone {
        xobjects.remove(&name);
    }
    let bytes = Content { operations }.encode().ok()?;
    Some((bytes, unpacker.resources))
}

fn page_ids(doc: &Document, pages: &[u32]) -> HashMap<u32, ObjectId> {
    let all = doc.get_pages();
    pages.iter().filter_map(|p| Some((*p, *all.get(&(p + 1))?))).collect()
}

/// Unpacks the forms on `pages` and writes the whole file again, without the
/// forms that nothing uses any more. Pages that cannot be unpacked stay as they
/// are. Returns the pages that changed.
pub fn unpack_forms(pdfium: &Pdfium, mut bytes: Vec<u8>, pages: &[u32]) -> (Vec<u8>, Vec<u32>) {
    let mut changed = Vec::new();
    for &index in pages {
        let Some(out) = Document::load_mem(&bytes).ok().and_then(|mut doc| {
            let page = *page_ids(&doc, &[index]).get(&index)?;
            let (content, resources) = unpack(&doc, page)?;
            let stream = doc.add_object(Stream::new(Dictionary::new(), content));
            let dict = doc.get_object_mut(page).ok()?.as_dict_mut().ok()?;
            dict.set("Contents", Object::Reference(stream));
            dict.set("Resources", Object::Dictionary(resources));
            doc.prune_objects();
            save(&mut doc).ok()
        }) else {
            continue;
        };
        if same_page(pdfium, &bytes, &out, index as u16) {
            bytes = out;
            changed.push(index);
        }
    }
    (bytes, changed)
}

/// The same for an edit that has to leave every existing byte in place: the
/// unpacked pages are added to the end of the file. `None` when no page changed.
pub fn unpack_forms_incremental(original: &[u8], pages: &[u32]) -> Option<Vec<u8>> {
    let doc = Document::load_mem(original).ok()?;
    let mut next_id = doc.max_id + 1;
    let mut out = original.to_vec();
    let mut changed = false;
    for (index, page) in page_ids(&doc, pages) {
        let Some((content, resources)) = unpack(&doc, page) else {
            continue;
        };
        let mut dict = doc.get_dictionary(page).ok()?.clone();
        dict.set("Contents", Object::Reference((next_id, 0)));
        dict.set("Resources", Object::Dictionary(resources));
        let objects = [
            ((next_id, 0), Object::Stream(Stream::new(Dictionary::new(), content))),
            (page, Object::Dictionary(dict)),
        ];
        let with_page = super::writer::write_incremental_objects(&out, &doc, &objects).ok()?;
        let (before, after) = (out.clone(), with_page.clone());
        let same = super::render_thread::submit_blocking(move || {
            super::render::with_pdfium_pub(|pdfium| {
                Ok(same_page(pdfium, &before, &after, index as u16))
            })
        });
        if matches!(same, Ok(true)) {
            out = with_page;
            next_id += 1;
            changed = true;
        }
    }
    changed.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::super::redact_split::tests::{
        on_engine, page_of, page_with, redact_text, text_of, with_pdfium,
    };
    use super::{unpack_forms, unpack_forms_incremental};
    use lopdf::{dictionary, Dictionary, Document, Object, Stream};

    const WORDS: &str = "BT /F1 15 Tf 40 300 Td (Name: Sam Sample) Tj \
        0 -18 Td (Account number: 0000 1234 5678 open) Tj ET";

    /// A page that draws `outer`, which draws `inner`, the way MuPDF writes it.
    /// The forms call their font `/T`, which the page does not know.
    fn nested(inner: &str, outer: &str, group: Option<Dictionary>, page: &str) -> Vec<u8> {
        let mut doc = Document::load_mem(&page_with(page)).expect("load");
        let font = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Times-Roman",
        });
        let form = |content: &str, resources: Dictionary| {
            let dict = dictionary! {
                "Type" => "XObject", "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 468.into(), 428.into()],
                "Resources" => resources,
            };
            Stream::new(dict, content.as_bytes().to_vec())
        };
        let text = doc.add_object(form(
            &inner.replace("/F1", "/T"),
            dictionary! { "Font" => dictionary! { "T" => font } },
        ));
        let mut around = form(outer, dictionary! { "XObject" => dictionary! { "In" => text } });
        around.dict.set("Matrix", vec![1.into(), 0.into(), 0.into(), 1.into(), 72.into(), 292.into()]);
        if let Some(group) = group {
            around.dict.set("Group", group);
        }
        let around = doc.add_object(around);
        let page_id = *doc.get_pages().get(&1).expect("page");
        let page = doc.get_object_mut(page_id).expect("page").as_dict_mut().expect("dict");
        let resources = page.get_mut(b"Resources").expect("resources").as_dict_mut().expect("dict");
        resources.set("XObject", dictionary! { "Fm0" => around });
        let mut out = Vec::new();
        doc.save_to(&mut out).expect("save");
        out
    }

    fn unpacked(bytes: &[u8]) -> Option<Vec<u8>> {
        let (out, changed) = with_pdfium(|pdfium| unpack_forms(pdfium, bytes.to_vec(), &[0]));
        (!changed.is_empty()).then_some(out)
    }

    fn forms_left(bytes: &[u8]) -> usize {
        let doc = Document::load_mem(bytes).expect("load");
        let is_form = |o: &Object| {
            o.as_stream().is_ok_and(|s| matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Form"))
        };
        doc.objects.values().filter(|o| is_form(o)).count()
    }

    #[test]
    fn text_in_nested_forms_becomes_page_text() {
        on_engine(|| {
            let bytes = nested(WORDS, "/In Do", None, "q /Fm0 Do Q");
            let out = unpacked(&bytes).expect("unpacked");
            assert_eq!(text_of(&out), text_of(&bytes));
            assert_eq!(forms_left(&out), 0);
        });
    }

    #[test]
    fn one_word_in_a_form_can_be_redacted() {
        on_engine(|| {
            let bytes = nested(WORDS, "/In Do", None, "q /Fm0 Do Q");
            let out = redact_text(&bytes, "0000 1234 5678", 1.0);
            assert_eq!(text_of(&out), "Name: Sam Sample Account number: open");
            assert_eq!(forms_left(&out), 0);
            assert!(!out.windows(4).any(|w| w == b"1234"));
        });
    }

    #[test]
    fn a_plain_group_is_unpacked_and_a_see_through_one_is_not() {
        on_engine(|| {
            let group = || Some(dictionary! { "S" => "Transparency", "I" => true });
            let plain = nested(WORDS, "/In Do", group(), "q /Fm0 Do Q");
            assert!(unpacked(&plain).is_some());

            let mut doc = Document::load_mem(&plain).expect("load");
            let page_id = *doc.get_pages().get(&1).expect("page");
            let content = doc.add_object(Stream::new(dictionary! {}, b"/Half gs /Fm0 Do".to_vec()));
            let page = doc.get_object_mut(page_id).expect("page").as_dict_mut().expect("dict");
            page.set("Contents", content);
            let resources = page.get_mut(b"Resources").expect("res").as_dict_mut().expect("dict");
            resources.set("ExtGState", dictionary! { "Half" => dictionary! { "ca" => 0.5 } });
            let mut see_through = Vec::new();
            doc.save_to(&mut see_through).expect("save");
            assert!(unpacked(&see_through).is_none());
        });
    }

    #[test]
    fn a_form_that_closes_the_pages_state_stays() {
        on_engine(|| {
            let odd = nested(WORDS, "/In Do Q", None, "q 1 0 0 1 0 9 cm /Fm0 Do Q");
            assert!(unpacked(&odd).is_none());
            let image = "BI /W 1 /H 1 /CS /G /BPC 8 ID a EI";
            assert!(unpacked(&nested(WORDS, &format!("/In Do {image}"), None, "/Fm0 Do")).is_none());
        });
    }

    #[test]
    fn a_page_without_forms_is_not_touched() {
        on_engine(|| {
            let bytes = page_of(vec![Stream::new(dictionary! {}, WORDS.as_bytes().to_vec())]);
            let (out, changed) =
                with_pdfium(|pdfium| unpack_forms(pdfium, bytes.clone(), &[0, 7]));
            assert!(changed.is_empty());
            assert_eq!(out, bytes);
        });
    }

    #[test]
    fn an_edit_reaches_text_in_a_form_and_keeps_the_old_bytes_in_place() {
        use crate::live::{EditModel, PageEdits, ParagraphEdit};
        let bytes = nested(WORDS, "/In Do", None, "q /Fm0 Do Q");
        on_engine(|| with_pdfium(|_| ()));
        let added = unpack_forms_incremental(&bytes, &[0]).expect("unpacked");
        assert!(added.starts_with(&bytes));

        let edit = ParagraphEdit {
            paragraph_id: "p".into(),
            original_text: "Name: Sam Sample".into(),
            new_text: "Name: Pat Sample".into(),
            bbox: crate::live::model::Bbox { x: 112.0, y: 185.0, width: 120.0, height: 15.0 },
            font_size: 15.0,
            ..Default::default()
        };
        let mut model = EditModel::default();
        model.pages.insert(0, PageEdits { paragraphs: vec![edit], ..Default::default() });
        let (out, _) = super::super::text_rewrite::rewrite_text_edits_in_place(&bytes, &model)
            .expect("edit");
        assert!(out.starts_with(&bytes));
        static OUT: once_cell::sync::OnceCell<Vec<u8>> = once_cell::sync::OnceCell::new();
        OUT.set(out).expect("once");
        on_engine(|| {
            let text = text_of(OUT.get().expect("set"));
            assert!(text.starts_with("Name: Pat Sample"), "{text}");
        });
    }
}

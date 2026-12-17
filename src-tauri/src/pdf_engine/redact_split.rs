//! Cuts text runs at the edges of a redaction box.
//!
//! pdfium removes whole text objects, and one object is often a whole line.
//! Removing "0000 1234" from "Account: 0000 1234" used to take "Account:" with
//! it. This pass rewrites the page so the covered characters sit in text
//! objects of their own, and the normal strip then removes only those.
//!
//! It decides nothing about what is safe. The strip, and every permanence
//! check after it, measure the rewritten page with pdfium and pdfjs. If a page
//! cannot be split with certainty, or the split page does not look and read
//! exactly like the original, the page is left alone and the old whole-object
//! removal applies: too much is removed, never too little.
//!
//! How: every shown character becomes its own `TJ`. A `TJ` advances the text
//! position by itself, so no font width maths is needed. pdfium says which
//! characters the box covers, then the original runs are cut only at the
//! places where that answer changes.

use std::collections::HashMap;

use lopdf::content::{Content, Operation};
use lopdf::{Dictionary, Document, Object, ObjectId, Stream};
use pdfium_render::prelude::*;

use crate::commands::verify::{text_object_hit, StripBbox};
use crate::error::AppError;

type Result<T> = std::result::Result<T, AppError>;

/// One character code, plus the TJ spacing that came before and after it.
struct Piece {
    before: Vec<Object>,
    code: Vec<u8>,
    format: lopdf::StringFormat,
    after: Vec<Object>,
}

/// Bytes per character code, or `None` when it is not certain.
fn code_width(doc: &Document, font: &Dictionary) -> Option<usize> {
    let name = |key: &[u8]| {
        font.get(key)
            .ok()
            .and_then(|o| doc.dereference(o).ok())
            .and_then(|(_, o)| o.as_name().ok())
    };
    match name(b"Subtype")? {
        b"Type1" | b"MMType1" | b"TrueType" => Some(1),
        b"Type0" => match name(b"Encoding")? {
            b"Identity-H" | b"Identity-V" => Some(2),
            _ => None,
        },
        _ => None,
    }
}

/// Splits the string operand of `Tj`, `'`, `"` or `TJ` into characters.
fn pieces_of(op: &Operation, width: usize) -> Option<Vec<Piece>> {
    let single;
    let items: &[Object] = match op.operator.as_str() {
        "TJ" => op.operands.first()?.as_array().ok()?,
        "Tj" | "'" => {
            single = [op.operands.first()?.clone()];
            &single
        }
        "\"" => {
            single = [op.operands.get(2)?.clone()];
            &single
        }
        _ => return None,
    };
    let mut out: Vec<Piece> = Vec::new();
    let mut leading: Vec<Object> = Vec::new();
    for item in items {
        match item {
            Object::String(bytes, format) => {
                if bytes.len() % width != 0 {
                    return None;
                }
                for code in bytes.chunks(width) {
                    out.push(Piece {
                        before: std::mem::take(&mut leading),
                        code: code.to_vec(),
                        format: format.clone(),
                        after: Vec::new(),
                    });
                }
            }
            Object::Integer(_) | Object::Real(_) => match out.last_mut() {
                Some(last) => last.after.push(item.clone()),
                None => leading.push(item.clone()),
            },
            _ => return None,
        }
    }
    Some(out)
}

/// The operators `'` and `"` run before they show their text.
fn line_prefix(op: &Operation) -> Vec<Operation> {
    let next_line = Operation::new("T*", vec![]);
    match op.operator.as_str() {
        "'" => vec![next_line],
        "\"" => vec![
            Operation::new("Tw", vec![op.operands[0].clone()]),
            Operation::new("Tc", vec![op.operands[1].clone()]),
            next_line,
        ],
        _ => vec![],
    }
}

/// One `TJ` showing a run of neighbouring characters.
fn show(pieces: &[Piece]) -> Operation {
    let mut array: Vec<Object> = Vec::new();
    for p in pieces {
        array.extend(p.before.iter().cloned());
        let extended = match array.last_mut() {
            Some(Object::String(bytes, _)) => {
                bytes.extend_from_slice(&p.code);
                true
            }
            _ => false,
        };
        if !extended {
            array.push(Object::String(p.code.clone(), p.format.clone()));
        }
        array.extend(p.after.iter().cloned());
    }
    Operation::new("TJ", vec![Object::Array(array)])
}

fn decode_ascii_hex(data: &[u8]) -> Option<Vec<u8>> {
    let mut digits = Vec::new();
    for &b in data.iter().filter(|b| !b.is_ascii_whitespace()) {
        if b == b'>' {
            break;
        }
        digits.push((b as char).to_digit(16)? as u8);
    }
    if digits.len() % 2 == 1 {
        digits.push(0);
    }
    Some(digits.chunks(2).map(|d| d[0] << 4 | d[1]).collect())
}

fn decode_ascii85(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut group: Vec<u32> = Vec::with_capacity(5);
    let mut flush = |group: &mut Vec<u32>| -> Option<()> {
        let used = group.len();
        if used == 1 {
            return None;
        }
        if used > 0 {
            group.resize(5, 84);
            let value = group.iter().try_fold(0u32, |v, d| v.checked_mul(85)?.checked_add(*d))?;
            out.extend_from_slice(&value.to_be_bytes()[..used - 1]);
            group.clear();
        }
        Some(())
    };
    for &b in data.iter().filter(|b| !b.is_ascii_whitespace()) {
        match b {
            b'~' => break,
            b'z' if group.is_empty() => {
                group.resize(5, 0);
                flush(&mut group)?;
            }
            b'!'..=b'u' => {
                group.push(u32::from(b - b'!'));
                if group.len() == 5 {
                    flush(&mut group)?;
                }
            }
            _ => return None,
        }
    }
    flush(&mut group)?;
    Some(out)
}

/// One stream, decoded. lopdf's own version skips the ASCII filters.
pub(super) fn stream_data(stream: &Stream) -> Option<Vec<u8>> {
    let mut filters = match stream.dict.get(b"Filter") {
        Ok(_) => stream.filters().ok()?,
        Err(_) => Vec::new(),
    };
    let mut data = stream.content.clone();
    while let Some(first) = filters.first() {
        data = match first.as_str() {
            "ASCII85Decode" | "A85" => decode_ascii85(&data)?,
            "ASCIIHexDecode" | "AHx" => decode_ascii_hex(&data)?,
            _ => break,
        };
        filters.remove(0);
    }
    if !filters.is_empty() {
        let mut rest = Stream::new(stream.dict.clone(), data);
        let names = filters.into_iter().map(|f| Object::Name(f.into_bytes())).collect();
        rest.dict.set("Filter", Object::Array(names));
        data = rest.decompressed_content().ok()?;
    }
    Some(data)
}

/// The page's content, decoded. The newline keeps the last operator of one
/// stream apart from the first of the next.
pub(super) fn page_content(doc: &Document, page: ObjectId) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for id in doc.get_page_contents(page) {
        out.extend(stream_data(doc.get_object(id).ok()?.as_stream().ok()?)?);
        out.push(b'\n');
    }
    Some(out)
}

/// The page's operators, with the characters of every text-showing one.
/// `None` when any part of the page is not fully understood.
fn read_page(doc: &Document, page: ObjectId) -> Option<Vec<(Operation, Option<Vec<Piece>>)>> {
    let raw = page_content(doc, page)?;
    let content = Content::decode(&raw).ok()?;
    let widths: HashMap<Vec<u8>, Option<usize>> = doc
        .get_page_fonts(page)
        .into_iter()
        .map(|(name, font)| (name, code_width(doc, font)))
        .collect();

    let mut font: Option<usize> = None;
    let mut saved: Vec<Option<usize>> = Vec::new();
    let mut out = Vec::with_capacity(content.operations.len());
    for op in content.operations {
        let mut pieces = None;
        match op.operator.as_str() {
            // Inline images do not survive a decode and encode round trip.
            "BI" | "ID" | "EI" => return None,
            "q" => saved.push(font),
            "Q" => font = saved.pop().unwrap_or(None),
            "Tf" => {
                let name = op.operands.first()?.as_name().ok()?;
                font = widths.get(name).copied().flatten();
            }
            "Tj" | "TJ" | "'" | "\"" => pieces = Some(pieces_of(&op, font?)?),
            _ => {}
        }
        out.push((op, pieces));
    }
    Some(out)
}

/// Writes `operations` as the page's only content stream.
fn set_page_content(doc: &mut Document, page: ObjectId, operations: Vec<Operation>) -> Option<()> {
    let bytes = Content { operations }.encode().ok()?;
    let stream = doc.add_object(Stream::new(Dictionary::new(), bytes));
    doc.get_object_mut(page)
        .ok()?
        .as_dict_mut()
        .ok()?
        .set("Contents", Object::Reference(stream));
    Some(())
}

pub(super) fn save(doc: &mut Document) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    doc.save_to(&mut out)
        .map_err(|e| AppError::Pdf(format!("redact-split: save: {e}")))?;
    Ok(out)
}

/// For every character on the exploded page: is it covered by a box?
/// `None` when pdfium does not see exactly one object per character.
fn covered_characters(
    pdfium: &Pdfium,
    bytes: &[u8],
    page_index: u16,
    boxes: &[StripBbox],
    expected: usize,
) -> Option<Vec<(bool, bool)>> {
    let document = pdfium.load_pdf_from_byte_slice(bytes, None).ok()?;
    let page = document.pages().get(page_index).ok()?;
    let mut out = Vec::with_capacity(expected);
    for object in page.objects().iter() {
        if object.object_type() != PdfPageObjectType::Text {
            continue;
        }
        let bounds = object.bounds().ok()?;
        let blank = bounds.width().value < 0.01 || bounds.height().value < 0.01;
        out.push((text_object_hit(&object, &bounds, boxes), blank));
    }
    (out.len() == expected).then_some(out)
}

/// True when both files draw and read the same on this page.
pub(super) fn same_page(pdfium: &Pdfium, a: &[u8], b: &[u8], page_index: u16) -> bool {
    let read = |bytes: &[u8]| -> Option<(Vec<u8>, String)> {
        let document = pdfium.load_pdf_from_byte_slice(bytes, None).ok()?;
        let page = document.pages().get(page_index).ok()?;
        let config = PdfRenderConfig::new().scale_page_by_factor(1.5);
        let pixels = page.render_with_config(&config).ok()?.as_image().into_rgb8();
        let text = page.text().ok()?.all();
        Some((
            pixels.into_raw(),
            text.chars().filter(|c| !c.is_whitespace()).collect(),
        ))
    };
    let (Some((pixels_a, text_a)), Some((pixels_b, text_b))) = (read(a), read(b)) else {
        return false;
    };
    text_a == text_b
        && pixels_a.len() == pixels_b.len()
        // Allow rounding noise on glyph edges, never a moved glyph.
        && pixels_a.iter().zip(&pixels_b).all(|(x, y)| x.abs_diff(*y) <= 24)
}

/// Splits one page. `Ok(None)` means nothing to split, or not certain.
fn split_page(
    pdfium: &Pdfium,
    bytes: &[u8],
    page_index: u16,
    boxes: &[StripBbox],
) -> Result<Option<Vec<u8>>> {
    let mut doc = Document::load_mem(bytes)
        .map_err(|e| AppError::Pdf(format!("redact-split: load: {e}")))?;
    let Some(page) = doc.get_pages().get(&(u32::from(page_index) + 1)).copied() else {
        return Ok(None);
    };
    let Some(operations) = read_page(&doc, page) else {
        return Ok(None);
    };

    let mut exploded = Vec::new();
    let mut total = 0;
    for (op, pieces) in &operations {
        match pieces {
            Some(pieces) if !pieces.is_empty() => {
                total += pieces.len();
                exploded.extend(line_prefix(op));
                exploded.extend(pieces.iter().map(|p| show(std::slice::from_ref(p))));
            }
            _ => exploded.push(op.clone()),
        }
    }
    let mut probe = doc.clone();
    if set_page_content(&mut probe, page, exploded).is_none() {
        return Ok(None);
    }
    let probe_bytes = save(&mut probe)?;
    let Some(covered) = covered_characters(pdfium, &probe_bytes, page_index, boxes, total) else {
        return Ok(None);
    };

    let mut rebuilt = Vec::new();
    let mut at = 0;
    let mut changed = false;
    for (op, pieces) in operations {
        let Some(pieces) = pieces.filter(|p| !p.is_empty()) else {
            rebuilt.push(op);
            continue;
        };
        let state = &covered[at..at + pieces.len()];
        at += pieces.len();
        let mut remove: Vec<bool> = state.iter().map(|(hit, _)| *hit).collect();
        // Spaces next to a covered character go with it, so the gap between
        // two covered words, and the space before one, do not stay behind.
        for i in 1..remove.len() {
            remove[i] |= state[i].1 && remove[i - 1];
        }
        for i in (0..remove.len().saturating_sub(1)).rev() {
            remove[i] |= state[i].1 && remove[i + 1];
        }
        if remove.iter().all(|r| *r == remove[0]) {
            rebuilt.push(op);
            continue;
        }
        changed = true;
        rebuilt.extend(line_prefix(&op));
        let mut start = 0;
        for end in 1..=pieces.len() {
            if end == pieces.len() || remove[end] != remove[start] {
                rebuilt.push(show(&pieces[start..end]));
                start = end;
            }
        }
    }
    if !changed || set_page_content(&mut doc, page, rebuilt).is_none() {
        return Ok(None);
    }
    // The old content stream still holds the text that is about to go.
    doc.prune_objects();
    let out = save(&mut doc)?;
    Ok(same_page(pdfium, bytes, &out, page_index).then_some(out))
}

/// Cuts text at the edges of every `precise` box. Pages that cannot be split
/// with certainty come back unchanged.
pub fn split_text_at_boxes(
    pdfium: &Pdfium,
    mut bytes: Vec<u8>,
    by_page: &HashMap<u16, Vec<StripBbox>>,
) -> Vec<u8> {
    for (page_index, boxes) in by_page {
        match split_page(pdfium, &bytes, *page_index, boxes) {
            Ok(Some(split)) => bytes = split,
            Ok(None) => {}
            Err(e) => eprintln!("[redact-split] page {page_index} left whole: {e}"),
        }
    }
    bytes
}

#[cfg(test)]
pub(super) mod tests {
    use crate::commands::verify::{strip_text_impl, StripBbox};
    use lopdf::{dictionary, Document, Object, Stream};
    use pdfium_render::prelude::*;

    /// Runs a test on the app's one pdfium thread. pdfium keeps global state,
    /// and tests on several threads at once would tear it down under each other.
    pub(in crate::pdf_engine) fn on_engine(test: fn()) {
        let result = crate::pdf_engine::render_thread::submit_blocking(move || {
            Ok(std::panic::catch_unwind(test).map_err(|e| {
                e.downcast_ref::<String>().cloned()
                    .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default()
            }))
        })
        .expect("pdfium thread");
        if let Err(message) = result {
            panic!("{message}");
        }
    }

    /// `npm install` puts pdfium here, both on a dev machine and in CI.
    pub(in crate::pdf_engine) fn with_pdfium<R>(f: impl FnOnce(&Pdfium) -> R) -> R {
        if std::env::var_os("PDFIUM_DYNAMIC_LIB_PATH").is_none() {
            let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/resources/pdfium");
            std::env::set_var("PDFIUM_DYNAMIC_LIB_PATH", dir);
        }
        crate::pdf_engine::render::with_pdfium_pub(|pdfium| Ok(f(pdfium))).expect("pdfium")
    }

    pub(in crate::pdf_engine) fn page_with(content: &str) -> Vec<u8> {
        page_of(vec![Stream::new(dictionary! {}, content.as_bytes().to_vec())])
    }

    pub(in crate::pdf_engine) fn page_of(streams: Vec<Stream>) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let pages = doc.new_object_id();
        let font = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
        });
        let contents: Vec<Object> =
            streams.into_iter().map(|s| Object::Reference(doc.add_object(s))).collect();
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages, "Contents" => contents,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font } },
        });
        doc.objects.insert(pages, Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1,
        }));
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        doc.trailer.set("Root", catalog);
        let mut out = Vec::new();
        doc.save_to(&mut out).expect("save");
        out
    }

    pub(in crate::pdf_engine) fn text_of(bytes: &[u8]) -> String {
        with_pdfium(|pdfium| {
            let doc = pdfium.load_pdf_from_byte_slice(bytes, None).expect("load");
            let page = doc.pages().get(0).expect("page");
            let text = page.text().expect("text").all();
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        })
    }

    /// Left and right edges of `needle`, from pdfium's own character boxes.
    fn span(bytes: &[u8], needle: &str) -> (f32, f32, f32, f32) {
        with_pdfium(|pdfium| {
            let doc = pdfium.load_pdf_from_byte_slice(bytes, None).expect("load");
            let page = doc.pages().get(0).expect("page");
            let text = page.text().expect("text");
            let page_chars = text.chars();
            let chars: Vec<_> = page_chars.iter().collect();
            let all: String = chars.iter().map(|c| c.unicode_char().unwrap_or(' ')).collect();
            let start = all[..all.find(needle).expect("needle")].chars().count();
            let boxes: Vec<_> = chars[start..start + needle.chars().count()]
                .iter()
                .filter_map(|c| c.tight_bounds().ok())
                .filter(|b| b.width().value > 0.01)
                .collect();
            let min = |f: fn(&PdfRect) -> f32| boxes.iter().map(f).fold(f32::MAX, f32::min);
            let max = |f: fn(&PdfRect) -> f32| boxes.iter().map(f).fold(f32::MIN, f32::max);
            (
                min(|b| b.left().value),
                max(|b| b.right().value),
                min(|b| b.bottom().value),
                max(|b| b.top().value),
            )
        })
    }

    fn redact(bytes: &[u8], x: f32, y: f32, width: f32, height: f32) -> Vec<u8> {
        let bbox = StripBbox {
            page_index: 0, x, y, width, height, coord_space: Some("pdf".into()), rotation: None, precise: true,
        };
        with_pdfium(|_| ());
        strip_text_impl(bytes.to_vec(), vec![bbox]).expect("strip").0
    }

    /// A box drawn around `needle`, `grow` points past it on every side.
    pub(in crate::pdf_engine) fn redact_text(bytes: &[u8], needle: &str, grow: f32) -> Vec<u8> {
        let (left, right, bottom, top) = span(bytes, needle);
        redact(bytes, left - grow, bottom - grow, right - left + 2.0 * grow, top - bottom + 2.0 * grow)
    }

    const A85: &[u8] = br##"6<#'\7PQ#?2'>k1+?)%u2_Zp.<+I+"7VQmaF<FLN6W-?P.3MT)~>"##;

    const LINES: &str = "BT /F1 15 Tf 72 700 Td (Name: Sam Sample) Tj \
        0 -18 Td (Account number: 0000 1234 5678 open) Tj \
        0 -18 Td (Month: November) Tj ET";

    #[test]
    fn only_the_covered_characters_go() {
        on_engine(|| {
            let out = redact_text(&page_with(LINES), "0000 1234 5678", 1.0);
            assert_eq!(text_of(&out), "Name: Sam Sample Account number: open Month: November");
            assert!(!out.windows(4).any(|w| w == b"1234"));
        });
    }

    #[test]
    fn the_removed_text_is_reported() {
        on_engine(|| {
            let bytes = page_with(LINES);
            let (left, right, bottom, top) = span(&bytes, "0000 1234 5678");
            let bbox = StripBbox {
                page_index: 0, x: left, y: bottom, width: right - left, height: top - bottom,
                coord_space: Some("pdf".into()), rotation: None, precise: true,
            };
            let (_, _, texts) = strip_text_impl(bytes, vec![bbox]).expect("strip");
            assert_eq!(texts.len(), 1);
            assert_eq!((texts[0].0, texts[0].1.trim()), (0, "0000 1234 5678"));
        });
    }

    #[test]
    fn one_digit_can_go() {
        on_engine(|| {
            let out = redact_text(&page_with(LINES), "2", 0.0);
            let text = text_of(&out);
            assert!(!text.contains('2') && text.contains("0000 1") && text.contains("34 5678"), "{text}");
        });
    }

    #[test]
    fn grazing_the_next_line_leaves_it_alone() {
        on_engine(|| {
            // 2.5 points past the digits reaches into the lines on both sides.
            let out = redact_text(&page_with(LINES), "0000 1234 5678", 5.5);
            let text = text_of(&out);
            assert!(text.starts_with("Name: Sam Sample"), "{text}");
            assert!(text.ends_with("Month: November"), "{text}");
            assert!(!text.contains("1234"), "{text}");
        });
    }

    #[test]
    fn half_covered_letters_go() {
        on_engine(|| {
            let bytes = page_with(LINES);
            let (left, right, bottom, top) = span(&bytes, "0000 1234 5678");
            let half = (top - bottom) / 2.0;
            for y in [bottom, bottom + half] {
                let text = text_of(&redact(&bytes, left, y, right - left, half));
                assert!(!text.contains("1234"), "half box at {y}: {text}");
            }
            // A thin line through the middle counts as well.
            let text = text_of(&redact(&bytes, left, bottom + half, right - left, 0.5));
            assert!(!text.contains("1234"), "{text}");
        });
    }

    #[test]
    fn kerned_and_quote_operators_split() {
        on_engine(|| {
            let bytes = page_with(
                "BT /F1 12 Tf 14 TL 72 700 Td [(Pub) -30 (lic ) 12 (SEC) -80 (RET tail)] TJ \
                 (next KEEP HIDE) ' 1 0 (third KEEP WIPE) \" ET",
            );
            assert_eq!(
                text_of(&redact_text(&bytes, "SECRET", 0.5)),
                "Public tail next KEEP HIDE third KEEP WIPE"
            );
            assert_eq!(
                text_of(&redact_text(&bytes, "HIDE", 0.5)),
                "Public SECRET tail next KEEP third KEEP WIPE"
            );
            assert_eq!(
                text_of(&redact_text(&bytes, "WIPE", 0.5)),
                "Public SECRET tail next KEEP HIDE third KEEP"
            );
        });
    }

    #[test]
    fn embedded_two_byte_fonts_split() {
        on_engine(|| {
            for name in ["custom-fonts.pdf", "custom-fonts-full.pdf"] {
                let path = format!("{}/../test-files/hardening/{name}", env!("CARGO_MANIFEST_DIR"));
                let bytes = std::fs::read(path).expect("fixture");
                let before = text_of(&bytes);
                let text = text_of(&redact_text(&bytes, "TARGET", 0.5));
                assert_eq!(text, before.replace("TARGET ", ""), "{name}");
            }
        });
    }

    #[test]
    fn text_that_cannot_be_split_is_removed_whole() {
        on_engine(|| {
            // The inline image makes the page unsafe to rewrite.
            let bytes = page_with(
                "q 5 0 0 5 10 10 cm BI /W 1 /H 1 /BPC 8 /CS /G ID a EI Q \
                 BT /F1 15 Tf 72 700 Td (Keep SECRET) Tj 0 -40 Td (Other line) Tj ET",
            );
            let text = text_of(&redact_text(&bytes, "SECRET", 1.0));
            assert_eq!(text, "Other line");
        });
    }

    #[test]
    fn encoded_and_divided_pages_split() {
        on_engine(|| {
            let hex: String = b"0 -20 Td (Keep HIDDEN) Tj ET".iter().map(|b| format!("{b:02x}")).collect();
            let bytes = page_of(vec![
                // "BT /F1 15 Tf 72 700 Td (First SECRET) Tj" in ASCII85
                Stream::new(dictionary! { "Filter" => "ASCII85Decode" }, A85.to_vec()),
                Stream::new(dictionary! { "Filter" => "ASCIIHexDecode" }, format!("{hex}>").into_bytes()),
            ]);
            assert_eq!(text_of(&redact_text(&bytes, "SECRET", 0.5)), "First Keep HIDDEN");
            assert_eq!(text_of(&redact_text(&bytes, "HIDDEN", 0.5)), "First SECRET Keep");
        });
    }

    #[test]
    fn rotated_text_gets_no_slack() {
        on_engine(|| {
            let bytes = page_with("BT /F1 15 Tf 0 1 -1 0 300 300 Tm (SECRETWORD) Tj ET");
            let (left, right, bottom, top) = span(&bytes, "SECRETWORD");
            // Covers a sliver of every letter.
            let text = text_of(&redact(&bytes, left - 5.0, bottom, 5.5, top - bottom));
            assert!(!text.contains("SECRET"), "{text}");
            assert!(right > left);
        });
    }

    #[test]
    fn text_edits_still_remove_the_whole_object() {
        on_engine(|| {
            let bytes = page_with(LINES);
            let (left, right, bottom, top) = span(&bytes, "1234");
            let bbox = StripBbox {
                page_index: 0, x: left, y: bottom, width: right - left, height: top - bottom,
                coord_space: None, rotation: None, precise: false,
            };
            let (out, removed, _) = strip_text_impl(bytes, vec![bbox]).expect("strip");
            assert_eq!(removed, vec![1]);
            assert_eq!(text_of(&out), "Name: Sam Sample Month: November");
        });
    }
}

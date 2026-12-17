//! True text editing — content-stream rewrite in place.
//!
//! Replaces the operands of `Tj` / `TJ` operators in a page's existing
//! content stream with re-encoded replacement text, using the PDF's
//! own font (via its ToUnicode CMap reverse-mapping). Emits the
//! rewritten stream as a new indirect object with the same object
//! number as the original — so readers see the updated content
//! through the incremental update without a separate overlay stream.
//!
//! Contrast with [`super::bake`]:
//! - **Overlay bake** (sessions S5.5-P1/P2): leaves original text
//!   in place, paints a mask rect + draws new text on top. Extracted
//!   text (copy-paste, text-mining) still returns the OLD content;
//!   file size grows by a full overlay stream + font object.
//! - **True text rewrite (here)**: modifies the original text
//!   objects. Extraction returns the NEW content. File size grows
//!   only by the rewritten stream's delta.
//!
//! ## Scope of this session
//!
//! - Single-run paragraph edits (one `Tj`/`TJ` per paragraph) where
//!   the operand's decoded text matches `edit.original_text`, allowing
//!   the whitespace normalization applied by PDF text extraction.
//! - ASCII / Latin-1 / other characters that the page font's
//!   ToUnicode CMap can reverse-map. If ANY character in
//!   `edit.new_text` can't be encoded in the font's available CIDs,
//!   we return `Err` and the caller falls back to overlay bake.
//! - Position-backed rescue when a run's decoded text is close but
//!   not byte-for-byte equivalent to the frontend's extracted text
//!   (common in legacy PDFs with ligatures, soft hyphens, or odd
//!   punctuation mappings).
//! - Multi-run paragraphs (text split across several `TJ` arrays),
//!   multi-page edits: partial support — we rewrite what we can
//!   match, return Err on anything we can't.
//!
//! Future work:
//! - Multi-run reflow (typical for wrapping paragraphs — the engine
//!   would need a layout pass).
//! - Font-substitution when the original font lacks glyphs for new
//!   characters (fall back to a compatible font with matching metrics).

use crate::error::AppError;
use crate::live::{EditModel, ParagraphEdit};
use crate::pdf_engine::line_pieces::{look_different, plan_line, write_piece, Change, Look, NewPiece};
use crate::pdf_engine::page_frame::{then, Matrix, PageFrame};
use crate::pdf_engine::types::WriteSummary;
use crate::pdf_engine::writer::write_incremental_rewrite;
use crate::Result;
use flate2::read::ZlibDecoder;
use lopdf::content::{Content, Operation};
use lopdf::{Document, Object, ObjectId, Stream};
use std::collections::HashMap;
use std::io::{Cursor, Read};

/// Try to bake paragraph edits by rewriting the original content
/// streams in place. On success, returns the full byte stream of the
/// incremental update. On failure (unmappable character, unmatchable
/// paragraph, parse error), returns `Err` — caller falls back to the
/// overlay bake path.
///
/// Text inside a form object is not in the page's own content, so a first try
/// does not find it. The forms are then unpacked into the page and the edit is
/// tried once more.
pub fn rewrite_text_edits_in_place(
    original_bytes: &[u8],
    model: &EditModel,
) -> Result<(Vec<u8>, WriteSummary)> {
    rewrite_page_text(original_bytes, model).or_else(|first_error| {
        let pages: Vec<u32> = model
            .pages
            .iter()
            .filter(|(_, edits)| !edits.paragraphs.is_empty())
            .map(|(index, _)| *index)
            .collect();
        let Some(unpacked) = super::form_unpack::unpack_forms_incremental(original_bytes, &pages)
        else {
            return Err(first_error);
        };
        let (out, mut summary) = rewrite_page_text(&unpacked, model)?;
        summary.appended_bytes = out.len() - original_bytes.len();
        Ok((out, summary))
    })
}

fn rewrite_page_text(
    original_bytes: &[u8],
    model: &EditModel,
) -> Result<(Vec<u8>, WriteSummary)> {
    let mut cursor = Cursor::new(original_bytes);
    let mut doc = Document::load_from(&mut cursor)
        .map_err(|e| AppError::Pdf(format!("true-text: parse original: {e}")))?;

    let pages = doc.get_pages();

    // (content_stream_obj_id, new_bytes) pairs to supersede.
    let mut rewritten: Vec<(ObjectId, Vec<u8>)> = Vec::new();

    // Iterate page-by-page so we can surface clear errors per page.
    let mut page_indices: Vec<u32> = model
        .pages
        .iter()
        .filter(|(_, pe)| !pe.paragraphs.is_empty())
        .map(|(idx, _)| *idx)
        .collect();
    page_indices.sort_unstable();

    for page_idx in page_indices {
        let page_edits = model
            .pages
            .get(&page_idx)
            .expect("present — filtered above");

        // lopdf's get_pages is 1-indexed.
        let page_id = *pages.get(&(page_idx + 1)).ok_or_else(|| {
            AppError::Pdf(format!(
                "true-text: page {page_idx} out of range (doc has {})",
                pages.len()
            ))
        })?;

        // Walk all font resources on this page, build reverse-CMap for each.
        // Tries ToUnicode first, then falls back to /Encoding-derived
        // tables (WinAnsi, MacRoman, Standard) for standard Type1/TrueType
        // fonts without CMaps.
        let fonts = collect_page_fonts(&doc, page_id);
        if fonts.is_empty() {
            return Err(AppError::Pdf(format!(
                "true-text: page {page_idx} has no decodable fonts — \
                 no font has a ToUnicode CMap or a recognized /Encoding \
                (WinAnsi/MacRoman/Standard). Likely a CID-keyed font \
                 without CMap, or a custom /Differences-only encoding."
            )));
        }
        let frame = PageFrame::turned(&doc, page_id, page_edits.rotation);
        let page_height = frame.map(|f| f.height as f32);
        if page_height.is_none() {
            // Geometry-dependent matching (position-backed rescue,
            // bbox checks) silently degrades without the page height —
            // record so a wrong-coordinate rewrite is observable.
            satchel_core::fallback::record(
                "geometry.page_height_unavailable",
                format!("true-text: page {page_idx} MediaBox height unavailable; geometry-dependent matching degraded"),
            );
        }

        // lopdf's get_page_contents returns the Contents stream obj
        // IDs (handles the single-ref AND array cases). Pages may have
        // multiple streams — the original content + any overlay-bake
        // streams appended by prior save attempts that fell back to
        // overlay. We try every edit against every stream (since the
        // clusterer's paragraph might have originated from any of them),
        // and after a successful rewrite we sweep all streams for
        // stale Tj's still matching original_text — those are overlay
        // leftovers and must be blanked so pdfjs's clusterer doesn't
        // surface them as "duplicate" text in the next edit session.
        let content_ids = doc.get_page_contents(page_id);
        if content_ids.is_empty() {
            return Err(AppError::Pdf(format!(
                "true-text: page {page_idx} has no content stream"
            )));
        }

        // Decode every stream once; track modifications in parallel.
        struct StreamState {
            content_id: ObjectId,
            content: Content,
            modified: bool,
            /// Transforms left by the streams before this one.
            start: Transforms,
        }
        let mut transforms = Transforms::on(frame);
        let mut streams: Vec<StreamState> = Vec::with_capacity(content_ids.len());
        for cid in &content_ids {
            let stream = doc
                .get_object(*cid)
                .and_then(Object::as_stream)
                .map_err(|e| {
                    AppError::Pdf(format!("true-text: read content stream {}: {e}", cid.0))
                })?;
            let data = decompress_stream(stream).map_err(|e| {
                AppError::Pdf(format!(
                    "true-text: decompress content stream {}: {e}",
                    cid.0
                ))
            })?;
            let content = Content::decode(&data).map_err(|e| {
                AppError::Pdf(format!("true-text: decode content stream {}: {e}", cid.0))
            })?;
            // Inline-image hazard: lopdf 0.32's content parser has no
            // BI/ID/EI support and no end-of-input anchor, so the raw
            // binary after `ID` stops the parse and decode returns Ok
            // with a silently TRUNCATED op list (everything after the
            // inline image is gone). Re-encoding such a stream would
            // permanently destroy page content, so refuse the in-place
            // rewrite; the caller falls back to the overlay path, which
            // only APPENDS streams and never re-encodes the originals.
            if ops_contain_inline_image(&content.operations) {
                return Err(AppError::Pdf(format!(
                    "true-text: page {page_idx} content stream {} contains an inline \
                     image (BI/ID/EI), which cannot be re-encoded without truncating \
                     the content after it; falling back to overlay",
                    cid.0
                )));
            }
            let next = transforms.after(&content.operations, content.operations.len());
            streams.push(StreamState {
                content_id: *cid,
                content,
                modified: false,
                start: std::mem::replace(&mut transforms, next),
            });
        }

        // Pass 1: apply each edit. Try each stream in order; accept the
        // first one that matches. Edits that match in NO stream are a
        // hard error (caller falls back to overlay).
        for edit in &page_edits.paragraphs {
            // Do not skip same-text edits: a font-size/color-only edit
            // has new_text == original_text and no position_delta, but
            // still needs try_rewrite_run so apply_rewrite_style can wrap
            // the matched Tj/TJ with temporary Tf/rg operators.
            let mut applied = false;
            'found: for letters in [NEAR, AROUND] {
                for s in streams.iter_mut() {
                    let hit = try_rewrite_run(
                        &mut s.content.operations,
                        edit,
                        &fonts,
                        Reach { page_height, letters },
                        &s.start,
                    )?;
                    if hit {
                        s.modified = true;
                        applied = true;
                        break 'found;
                    }
                }
            }
            if !applied {
                return Err(AppError::Pdf(format!(
                    "true-text: could not find a Tj/TJ whose decoded text \
                     matches original_text for paragraph {:?} on page {}",
                    edit.paragraph_id, page_idx
                )));
            }
        }

        // Pass 2: sweep out copies of the old text that an earlier save left
        // behind in the same place.
        let changed: Vec<&ParagraphEdit> =
            page_edits.paragraphs.iter().filter(|e| e.new_text != e.original_text).collect();
        if let Some(height) = page_height.filter(|_| !changed.is_empty()) {
            for s in streams.iter_mut() {
                let operations = &mut s.content.operations;
                if strip_stale_overlay_runs(operations, &fonts, &changed, height, &s.start) {
                    s.modified = true;
                }
            }
        }

        // Emit modified streams.
        for s in streams.into_iter() {
            if !s.modified {
                continue;
            }
            let new_bytes = s.content.encode().map_err(|e| {
                AppError::Pdf(format!(
                    "true-text: re-encode content stream {}: {e}",
                    s.content_id.0
                ))
            })?;
            rewritten.push((s.content_id, new_bytes));
        }
    }

    if rewritten.is_empty() {
        // Nothing actually needed rewriting (all edits were no-ops
        // or the model was empty). Fall through to identity round-trip.
        return crate::pdf_engine::writer::write_incremental(original_bytes, &[]);
    }

    // Mutate the in-memory doc with the new streams, then hand off
    // to the writer's supersede-objects path.
    for (id, bytes) in &rewritten {
        // Overwrite the stream contents. The dict keeps /Length updated
        // by the writer when it re-emits.
        if let Ok(stream) = doc.get_object_mut(*id).and_then(Object::as_stream_mut) {
            stream.content = bytes.clone();
            stream.start_position = None;
            // Drop /Filter if present — we emit uncompressed.
            stream.dict.remove(b"Filter");
            stream.dict.remove(b"Length");
        }
    }

    write_incremental_rewrite(original_bytes, &doc, &rewritten)
}

/// Font resources on a page, keyed by the name used in content-stream
/// `Tf` operators (e.g. `F1`, `TT0`). Value carries the reverse CMap
/// for that font (char → CID byte sequence).
pub(super) struct FontMeta {
    /// Reverse ToUnicode map: Unicode scalar → CID byte sequence.
    /// Multi-byte CIDs are stored as-is (2 bytes for CIDFontType0/2).
    pub(super) reverse_cmap: HashMap<char, Vec<u8>>,
    /// Forward map used to DECODE the original Tj operand so we can
    /// compare it to `edit.original_text`.
    forward_cmap: HashMap<Vec<u8>, String>,
    /// Byte width of one CID code. 1 for Type1/WinAnsi fonts, 2 for
    /// CID-keyed (Type0) fonts. We read this from /Encoding or from
    /// the codespace-range in the ToUnicode CMap.
    pub(super) code_width: usize,
    /// Width of each letter in thousandths of the font size. Empty when the
    /// font does not say.
    pub(super) widths: HashMap<char, f32>,
}

fn collect_page_fonts(doc: &Document, page_id: ObjectId) -> HashMap<String, FontMeta> {
    let mut out = HashMap::new();
    // Walk Resources chain (page then ancestors).
    let fonts_dict = get_page_fonts_dict(doc, page_id);
    let Some(fonts_dict) = fonts_dict else {
        return out;
    };

    for (name, font_ref) in fonts_dict.iter() {
        let font_obj = match font_ref {
            Object::Reference(id) => match doc.get_object(*id) {
                Ok(o) => o,
                Err(_) => continue,
            },
            other => other,
        };
        let Ok(font_dict) = font_obj.as_dict() else {
            continue;
        };

        if let Some(mut meta) = font_meta(doc, font_dict) {
            meta.widths = super::draw_fonts::letter_widths(doc, font_dict);
            out.insert(String::from_utf8_lossy(name).into_owned(), meta);
        }
    }
    out
}

/// Which codes stand for which letters in one font.
///
/// The font's own ToUnicode table comes first: it works for any font. Without
/// one the encoding says it, which covers the standard fonts and most Latin
/// text written by office programs.
pub(super) fn font_meta(doc: &Document, font: &lopdf::Dictionary) -> Option<FontMeta> {
    let mut meta =
        try_build_from_tounicode(doc, font).or_else(|| try_build_from_encoding(doc, font))?;
    // Most files carry only the letters they use. A letter that is not there
    // would be saved as nothing at all.
    if let Some(has) = embedded_letters(doc, font) {
        let visible = |c: &char, code: &Vec<u8>| !c.is_whitespace() && has(*c, code);
        if meta.reverse_cmap.iter().any(|(c, code)| visible(c, code)) {
            meta.reverse_cmap.retain(|c, code| c.is_whitespace() || has(*c, code));
        }
    }
    Some(meta)
}

type HasLetter = Box<dyn Fn(char, &[u8]) -> bool>;

/// Asks the font file inside the PDF whether it can draw a letter. `None` when
/// there is no such file or it cannot tell.
fn embedded_letters(doc: &Document, font: &lopdf::Dictionary) -> Option<HasLetter> {
    let get = |dict: &lopdf::Dictionary, key: &[u8]| {
        doc.dereference(dict.get(key).ok()?).ok().map(|(_, object)| object.clone())
    };
    let inner = match get(font, b"DescendantFonts") {
        Some(list) => {
            let first = list.as_array().ok()?.first()?;
            Some(doc.dereference(first).ok()?.1.as_dict().ok()?.clone())
        }
        None => None,
    };
    let descriptor = get(inner.as_ref().unwrap_or(font), b"FontDescriptor")?;
    let descriptor = descriptor.as_dict().ok()?;
    let file = |key: &[u8]| get(descriptor, key)?.as_stream().ok()?.decompressed_content().ok();

    if let Some(bytes) = file(b"FontFile2") {
        let by_glyph_number = match &inner {
            Some(inner) => match get(inner, b"CIDToGIDMap") {
                None | Some(Object::Name(_)) => true,
                _ => return None,
            },
            None => false,
        };
        let parsed = ttf_parser::Face::parse(&bytes, 0).ok()?;
        if !by_glyph_number && parsed.tables().cmap.is_none() {
            return None;
        }
        return Some(Box::new(move |c, code| {
            let Ok(face) = ttf_parser::Face::parse(&bytes, 0) else {
                return true;
            };
            let drawn = |glyph| face.glyph_bounding_box(glyph).is_some();
            let code = code.iter().fold(0_u32, |all, byte| all << 8 | u32::from(*byte));
            if by_glyph_number {
                return drawn(ttf_parser::GlyphId(code as u16));
            }
            let tables = face.tables().cmap.into_iter().flat_map(|cmap| cmap.subtables);
            face.glyph_index(c).is_some_and(drawn)
                || tables
                    .flat_map(|table| [code, 0xf000 + code].map(|code| table.glyph_index(code)))
                    .flatten()
                    .any(drawn)
        }));
    }
    // The other kinds name their glyphs. With a ToUnicode table the names can
    // be anything, and the table already lists the letters that are used.
    if inner.is_some() || font.get(b"ToUnicode").is_ok() {
        return None;
    }
    let letters: std::collections::BTreeSet<char> = if let Some(bytes) = file(b"FontFile3") {
        let table = ttf_parser::cff::Table::parse(&bytes)?;
        (0..table.number_of_glyphs())
            .filter_map(|glyph| glyph_name_to_char(table.glyph_name(ttf_parser::GlyphId(glyph))?.as_bytes()))
            .collect()
    } else {
        let listed = get(descriptor, b"CharSet")?;
        listed.as_str().ok()?.split(|b| *b == b'/').filter_map(glyph_name_to_char).collect()
    };
    Some(Box::new(move |c, _| letters.contains(&c)))
}

/// Build (forward, reverse, code_width) from the font's ToUnicode
/// CMap, if present. Returns None when the font has no ToUnicode or
/// the CMap is unparseable.
fn try_build_from_tounicode(doc: &Document, font_dict: &lopdf::Dictionary) -> Option<FontMeta> {
    let tu_ref = font_dict.get(b"ToUnicode").ok()?;
    let tu_obj = match tu_ref {
        Object::Reference(id) => doc.get_object(*id).ok()?,
        other => other,
    };
    let tu_stream = tu_obj.as_stream().ok()?;
    let tu_bytes = tu_stream.decompressed_content().ok()?;
    let (forward, reverse, code_width) = parse_tounicode_cmap(&tu_bytes);
    if reverse.is_empty() {
        return None;
    }
    Some(FontMeta {
        reverse_cmap: reverse,
        forward_cmap: forward,
        code_width,
        widths: HashMap::new(),
    })
}

/// Build (forward, reverse, code_width) from the font's /Encoding
/// dictionary. Handles:
///   - `/Encoding /WinAnsiEncoding`   (most common)
///   - `/Encoding /MacRomanEncoding`
///   - `/Encoding /StandardEncoding`
///   - `/Encoding << /BaseEncoding /WinAnsiEncoding /Differences [...] >>`
///
/// Absent `/Encoding` is treated as WinAnsiEncoding for Type1 fonts —
/// this matches Acrobat's behavior for legacy documents. (Spec actually
/// says "font's built-in encoding", but in practice Type1 fonts in PDF
/// default to something compatible with WinAnsi for the printable range.)
///
/// All standard encodings are single-byte, so `code_width` is 1.
fn try_build_from_encoding(doc: &Document, font_dict: &lopdf::Dictionary) -> Option<FontMeta> {
    // Check /Subtype — this fallback makes sense for Type1 / TrueType
    // (single-byte). CIDType0/CIDType2 fonts need ToUnicode; if we
    // don't have one for those, we can't safely rewrite.
    let subtype = font_dict
        .get(b"Subtype")
        .ok()
        .and_then(|o| o.as_name().ok())
        .unwrap_or(b"");
    let is_single_byte = matches!(subtype, b"Type1" | b"TrueType" | b"MMType1" | b"Type3");
    if !is_single_byte {
        return None;
    }

    let encoding = font_dict.get(b"Encoding").ok();

    // Resolve /Encoding to either a name or a dict.
    let (base_name, differences): (&[u8], Option<&lopdf::Object>) = match encoding {
        Some(Object::Name(n)) => (n.as_slice(), None),
        Some(Object::Reference(id)) => match doc.get_object(*id).ok() {
            Some(Object::Name(n)) => (n.as_slice(), None),
            Some(Object::Dictionary(d)) => {
                let base = d
                    .get(b"BaseEncoding")
                    .ok()
                    .and_then(|o| o.as_name().ok())
                    .unwrap_or(b"WinAnsiEncoding");
                let diffs = d.get(b"Differences").ok();
                (base, diffs)
            }
            _ => (b"WinAnsiEncoding", None),
        },
        Some(Object::Dictionary(d)) => {
            let base = d
                .get(b"BaseEncoding")
                .ok()
                .and_then(|o| o.as_name().ok())
                .unwrap_or(b"WinAnsiEncoding");
            let diffs = d.get(b"Differences").ok();
            (base, diffs)
        }
        _ => (b"WinAnsiEncoding", None), // absent /Encoding → treat as WinAnsi
    };

    let mut table: [Option<char>; 256] = base_encoding_table(base_name)?;

    // Apply /Differences: an array of [code /name1 /name2 ... codeN /nameN ...].
    // Each integer sets the starting code; following names fill successive slots.
    //
    // Glyph-name → Unicode mapping comes from the Adobe Glyph List (AGL).
    // We ship a small built-in subset covering ASCII+Latin-1 + common
    // ligatures + common punctuation — enough for 99% of real-world
    // Differences arrays. Unknown names are left as `None` (we can't
    // round-trip through them). Full AGL is future work.
    if let Some(Object::Array(diff_arr)) = differences {
        let mut cur: usize = 0;
        for item in diff_arr {
            match item {
                Object::Integer(i) => cur = *i as usize,
                Object::Name(n) => {
                    if cur < 256 {
                        if let Some(ch) = glyph_name_to_char(n.as_slice()) {
                            table[cur] = Some(ch);
                        } else {
                            table[cur] = None; // Can't round-trip unknown name.
                        }
                        cur += 1;
                    }
                }
                _ => {}
            }
        }
    }

    let mut forward: HashMap<Vec<u8>, String> = HashMap::new();
    let mut reverse: HashMap<char, Vec<u8>> = HashMap::new();
    for (byte, ch_opt) in table.iter().enumerate() {
        if let Some(ch) = ch_opt {
            let code = vec![byte as u8];
            forward.insert(code.clone(), ch.to_string());
            reverse.insert(*ch, code);
        }
    }

    if reverse.is_empty() {
        return None;
    }

    Some(FontMeta {
        reverse_cmap: reverse,
        forward_cmap: forward,
        code_width: 1,
        widths: HashMap::new(),
    })
}

/// Base-encoding byte → char tables. Returns None for unknown names.
/// Tables follow PDF 32000-1 Annex D.
fn base_encoding_table(name: &[u8]) -> Option<[Option<char>; 256]> {
    match name {
        b"WinAnsiEncoding" => Some(build_win_ansi_table()),
        b"MacRomanEncoding" => Some(build_mac_roman_table()),
        b"StandardEncoding" | b"PDFDocEncoding" => Some(build_standard_table()),
        _ => None,
    }
}

/// PDF 32000-1 Annex D.2 WinAnsiEncoding. Matches Windows-1252 in the
/// printable range; control chars (0x00-0x1F, 0x7F) unmapped.
fn build_win_ansi_table() -> [Option<char>; 256] {
    let mut t: [Option<char>; 256] = [None; 256];
    // ASCII printable 0x20-0x7E maps 1:1 to Unicode.
    for b in 0x20u8..=0x7E {
        t[b as usize] = Some(b as char);
    }
    // Windows-1252 specifics 0x80-0x9F.
    let upper_ctrl: &[(u8, char)] = &[
        (0x80, '\u{20AC}'), // €
        (0x82, '\u{201A}'), // ‚
        (0x83, '\u{0192}'), // ƒ
        (0x84, '\u{201E}'), // „
        (0x85, '\u{2026}'), // …
        (0x86, '\u{2020}'), // †
        (0x87, '\u{2021}'), // ‡
        (0x88, '\u{02C6}'), // ˆ
        (0x89, '\u{2030}'), // ‰
        (0x8A, '\u{0160}'), // Š
        (0x8B, '\u{2039}'), // ‹
        (0x8C, '\u{0152}'), // Œ
        (0x8E, '\u{017D}'), // Ž
        (0x91, '\u{2018}'), // '
        (0x92, '\u{2019}'), // '
        (0x93, '\u{201C}'), // "
        (0x94, '\u{201D}'), // "
        (0x95, '\u{2022}'), // •
        (0x96, '\u{2013}'), // –
        (0x97, '\u{2014}'), // —
        (0x98, '\u{02DC}'), // ˜
        (0x99, '\u{2122}'), // ™
        (0x9A, '\u{0161}'), // š
        (0x9B, '\u{203A}'), // ›
        (0x9C, '\u{0153}'), // œ
        (0x9E, '\u{017E}'), // ž
        (0x9F, '\u{0178}'), // Ÿ
    ];
    for (b, c) in upper_ctrl {
        t[*b as usize] = Some(*c);
    }
    // 0xA0-0xFF: ISO Latin-1 Supplement (1:1 with Unicode).
    for b in 0xA0u8..=0xFF {
        t[b as usize] = Some(b as char);
    }
    // Adobe PDF fallback convention (PDF 32000-1 Annex D.2 note):
    // WinAnsi positions with no standard mapping are rendered by
    // Adobe Reader / compliant viewers as U+2022 BULLET. ReportLab
    // relies on this — it emits bullet characters at 0x7F rather than
    // the "correct" 0x95. If we don't mirror the fallback, decoding
    // those Tj's produces a partial string that never matches
    // `original_text`, and every edit on a bulleted ReportLab PDF
    // falls through to overlay.
    //
    // Reverse-map ordering: the reverse_cmap is built by iterating
    // the table in byte order (0..=255). The LAST byte that maps to
    // a given character wins. Adding these fallbacks BEFORE 0x95
    // ensures 0x95 (the canonical bullet slot) remains the encode
    // target for • in round-trips — so if a user types a new bullet
    // into a freshly-edited paragraph, we emit 0x95 not 0x7F.
    for b in [0x7Fu8, 0x81, 0x8D, 0x8F, 0x90, 0x9D] {
        if t[b as usize].is_none() {
            t[b as usize] = Some('\u{2022}');
        }
    }
    t
}

/// PDF 32000-1 Annex D.2 MacRomanEncoding.
/// Covers the printable ASCII range plus the Mac-specific upper half.
/// Only the common subset is populated; rare glyphs fall through as
/// unmapped (the fallback will skip them, matching ToUnicode behavior).
fn build_mac_roman_table() -> [Option<char>; 256] {
    let mut t: [Option<char>; 256] = [None; 256];
    for b in 0x20u8..=0x7E {
        t[b as usize] = Some(b as char);
    }
    let upper: &[(u8, char)] = &[
        (0x80, 'Ä'),
        (0x81, 'Å'),
        (0x82, 'Ç'),
        (0x83, 'É'),
        (0x84, 'Ñ'),
        (0x85, 'Ö'),
        (0x86, 'Ü'),
        (0x87, 'á'),
        (0x88, 'à'),
        (0x89, 'â'),
        (0x8A, 'ä'),
        (0x8B, 'ã'),
        (0x8C, 'å'),
        (0x8D, 'ç'),
        (0x8E, 'é'),
        (0x8F, 'è'),
        (0x90, 'ê'),
        (0x91, 'ë'),
        (0x92, 'í'),
        (0x93, 'ì'),
        (0x94, 'î'),
        (0x95, 'ï'),
        (0x96, 'ñ'),
        (0x97, 'ó'),
        (0x98, 'ò'),
        (0x99, 'ô'),
        (0x9A, 'ö'),
        (0x9B, 'õ'),
        (0x9C, 'ú'),
        (0x9D, 'ù'),
        (0x9E, 'û'),
        (0x9F, 'ü'),
        (0xA0, '†'),
        (0xA1, '°'),
        (0xA2, '¢'),
        (0xA3, '£'),
        (0xA4, '§'),
        (0xA5, '•'),
        (0xA6, '¶'),
        (0xA7, 'ß'),
        (0xA8, '®'),
        (0xA9, '©'),
        (0xAA, '™'),
        (0xAB, '´'),
        (0xAC, '¨'),
        (0xAE, 'Æ'),
        (0xAF, 'Ø'),
        (0xB1, '±'),
        (0xB4, '¥'),
        (0xB5, 'µ'),
        (0xBB, 'ª'),
        (0xBC, 'º'),
        (0xBE, 'æ'),
        (0xBF, 'ø'),
        (0xC0, '¿'),
        (0xC1, '¡'),
        (0xC2, '¬'),
        (0xC4, 'ƒ'),
        (0xC7, '«'),
        (0xC8, '»'),
        (0xC9, '…'),
        (0xCA, '\u{00A0}'),
        (0xCB, 'À'),
        (0xCC, 'Ã'),
        (0xCD, 'Õ'),
        (0xCE, 'Œ'),
        (0xCF, 'œ'),
        (0xD0, '–'),
        (0xD1, '—'),
        (0xD2, '\u{201C}'),
        (0xD3, '\u{201D}'),
        (0xD4, '\u{2018}'),
        (0xD5, '\u{2019}'),
        (0xD6, '÷'),
        (0xD8, 'ÿ'),
        (0xD9, 'Ÿ'),
        (0xDA, '/'),
        (0xDB, '€'),
    ];
    for (b, c) in upper {
        t[*b as usize] = Some(*c);
    }
    t
}

/// PDF 32000-1 Annex D.1 StandardEncoding (Adobe). Printable ASCII
/// subset + classic Type1 glyphs. Just the printable 0x20-0x7E plus
/// the common upper range. Rarely used — most modern PDFs use
/// WinAnsiEncoding — so we ship a minimal table.
fn build_standard_table() -> [Option<char>; 256] {
    let mut t: [Option<char>; 256] = [None; 256];
    // Printable ASCII. Standard encoding matches ASCII in 0x20-0x7E.
    for b in 0x20u8..=0x7E {
        t[b as usize] = Some(b as char);
    }
    t
}

/// Minimal Adobe Glyph List subset — enough for /Differences arrays
/// seen in Office, LibreOffice, Chrome, and legal-industry generators.
/// Unknown names return None (we can't round-trip them safely).
fn glyph_name_to_char(name: &[u8]) -> Option<char> {
    // The full AGL is ~4k entries; this is the practical subset.
    // Names are matched byte-for-byte (no normalization). Ordering
    // is rough frequency — common ASCII aliases first.
    let s = std::str::from_utf8(name).ok()?;
    Some(match s {
        "space" => ' ',
        "exclam" => '!',
        "quotedbl" => '"',
        "numbersign" => '#',
        "dollar" => '$',
        "percent" => '%',
        "ampersand" => '&',
        "quoteright" => '\u{2019}',
        "quoteleft" => '\u{2018}',
        "parenleft" => '(',
        "parenright" => ')',
        "asterisk" => '*',
        "plus" => '+',
        "comma" => ',',
        "hyphen" | "minus" => '-',
        "period" => '.',
        "slash" => '/',
        "colon" => ':',
        "semicolon" => ';',
        "less" => '<',
        "equal" => '=',
        "greater" => '>',
        "question" => '?',
        "at" => '@',
        "bracketleft" => '[',
        "backslash" => '\\',
        "bracketright" => ']',
        "asciicircum" => '^',
        "underscore" => '_',
        "grave" => '`',
        "braceleft" => '{',
        "bar" => '|',
        "braceright" => '}',
        "asciitilde" => '~',
        "quotedblleft" => '\u{201C}',
        "quotedblright" => '\u{201D}',
        "quotedblbase" => '\u{201E}',
        "quotesinglbase" => '\u{201A}',
        "guilsinglleft" => '\u{2039}',
        "guilsinglright" => '\u{203A}',
        "guillemotleft" => '«',
        "guillemotright" => '»',
        "endash" => '\u{2013}',
        "emdash" => '\u{2014}',
        "bullet" => '\u{2022}',
        "ellipsis" => '\u{2026}',
        "dagger" => '\u{2020}',
        "daggerdbl" => '\u{2021}',
        "section" => '§',
        "paragraph" => '¶',
        "copyright" => '©',
        "registered" => '®',
        "trademark" => '\u{2122}',
        "degree" => '°',
        "plusminus" => '±',
        "multiply" => '×',
        "divide" => '÷',
        "currency" => '¤',
        "euro" => '€',
        "cent" => '¢',
        "sterling" => '£',
        "yen" => '¥',
        "florin" => 'ƒ',
        "fi" => '\u{FB01}',
        "fl" => '\u{FB02}',
        "AE" => 'Æ',
        "ae" => 'æ',
        "OE" => 'Œ',
        "oe" => 'œ',
        "Lslash" => 'Ł',
        "lslash" => 'ł',
        "Oslash" => 'Ø',
        "oslash" => 'ø',
        "Scaron" => 'Š',
        "scaron" => 'š',
        "Zcaron" => 'Ž',
        "zcaron" => 'ž',
        "Ydieresis" => 'Ÿ',
        "germandbls" => 'ß',
        "quotesingle" => '\'',
        "Euro" => '€',
        "ff" => '\u{FB00}',
        "ffi" => '\u{FB03}',
        "ffl" => '\u{FB04}',
        "exclamdown" => '¡',
        "questiondown" => '¿',
        "periodcentered" => '·',
        "dotlessi" => 'ı',
        "ordfeminine" => 'ª',
        "ordmasculine" => 'º',
        "Eth" => 'Ð',
        "eth" => 'ð',
        "Thorn" => 'Þ',
        "thorn" => 'þ',
        "mu" => 'µ',
        // Single-letter glyph names: capital and lowercase ASCII.
        s if s.len() == 1 => s.chars().next()?,
        _ => {
            // Digits as words: "zero", "one", ...
            let digit = match s {
                "zero" => Some('0'),
                "one" => Some('1'),
                "two" => Some('2'),
                "three" => Some('3'),
                "four" => Some('4'),
                "five" => Some('5'),
                "six" => Some('6'),
                "seven" => Some('7'),
                "eight" => Some('8'),
                "nine" => Some('9'),
                _ => None,
            };
            digit.or_else(|| accented_letter(s))?
        }
    })
}

/// "eacute" is e with an acute accent, "uni0141" is U+0141.
fn accented_letter(name: &str) -> Option<char> {
    const ACCENTS: [(&str, &str, &str); 12] = [
        ("acute", "AEIOUYCLNRSZaeiouyclnrsz", "ÁÉÍÓÚÝĆĹŃŔŚŹáéíóúýćĺńŕśź"),
        ("grave", "AEIOUaeiou", "ÀÈÌÒÙàèìòù"),
        ("circumflex", "AEIOUaeiou", "ÂÊÎÔÛâêîôû"),
        ("dieresis", "AEIOUYaeiouy", "ÄËÏÖÜŸäëïöüÿ"),
        ("tilde", "ANOano", "ÃÑÕãñõ"),
        ("ring", "AUau", "ÅŮåů"),
        ("cedilla", "CSTcst", "ÇŞŢçşţ"),
        ("caron", "CDENRSTZcdenrstz", "ČĎĚŇŘŠŤŽčďěňřšťž"),
        ("ogonek", "AEIUaeiu", "ĄĘĮŲąęįų"),
        ("macron", "AEIOUaeiou", "ĀĒĪŌŪāēīōū"),
        ("dotaccent", "CEGIZcegz", "ĊĖĠİŻċėġż"),
        ("hungarumlaut", "OUou", "ŐŰőű"),
    ];
    if let Some(hex) = name.strip_prefix("uni").filter(|hex| hex.len() == 4) {
        return char::from_u32(u32::from_str_radix(hex, 16).ok()?);
    }
    let letter = name.chars().next()?;
    let (_, plain, accented) = ACCENTS.iter().find(|(accent, ..)| &name[letter.len_utf8()..] == *accent)?;
    accented.chars().nth(plain.chars().position(|c| c == letter)?)
}

/// Walk up the /Pages tree from `page_id` to find /Resources /Font.
pub(super) fn get_page_fonts_dict<'a>(doc: &'a Document, page_id: ObjectId) -> Option<&'a lopdf::Dictionary> {
    let mut cur = page_id;
    for _ in 0..16 {
        let dict = doc.get_dictionary(cur).ok()?;
        if let Ok(res) = dict.get(b"Resources") {
            let res_dict = match res {
                Object::Dictionary(d) => Some(d),
                Object::Reference(id) => doc.get_dictionary(*id).ok(),
                _ => None,
            };
            if let Some(res_dict) = res_dict {
                if let Ok(fonts) = res_dict.get(b"Font") {
                    let fonts_dict = match fonts {
                        Object::Dictionary(d) => Some(d),
                        Object::Reference(id) => doc.get_dictionary(*id).ok(),
                        _ => None,
                    };
                    if let Some(d) = fonts_dict {
                        return Some(d);
                    }
                }
            }
        }
        match dict.get(b"Parent") {
            Ok(Object::Reference(parent_id)) => cur = *parent_id,
            _ => return None,
        }
    }
    None
}


/// Parse a ToUnicode CMap's bfchar / bfrange mappings.
///
/// Returns `(forward, reverse, code_width)` where:
/// - `forward[cid_bytes] = unicode_string` (covers multi-codepoint
///   ligatures; may have multiple chars per entry)
/// - `reverse[char] = cid_bytes` (only for single-codepoint entries,
///   since a ligature can't be reverse-mapped from one char)
/// - `code_width` is the byte width of one CID code (1 or 2).
fn parse_tounicode_cmap(bytes: &[u8]) -> (HashMap<Vec<u8>, String>, HashMap<char, Vec<u8>>, usize) {
    let text = String::from_utf8_lossy(bytes);
    let mut forward: HashMap<Vec<u8>, String> = HashMap::new();
    let mut reverse: HashMap<char, Vec<u8>> = HashMap::new();

    // Infer code width from codespacerange. Default 2 (most CID fonts).
    let code_width = infer_code_width(&text).unwrap_or(2);

    // bfchar: `<CID> <U+XXXX...>` pairs between beginbfchar/endbfchar.
    for block in extract_blocks(&text, "beginbfchar", "endbfchar") {
        parse_bfchar_block(block, code_width, &mut forward, &mut reverse);
    }
    // bfrange: two shapes — see parse_bfrange_block.
    for block in extract_blocks(&text, "beginbfrange", "endbfrange") {
        parse_bfrange_block(block, code_width, &mut forward, &mut reverse);
    }

    (forward, reverse, code_width)
}

fn infer_code_width(text: &str) -> Option<usize> {
    // Find `N begincodespacerange ... endcodespacerange`. Inside are
    // `<hex_start> <hex_end>` pairs; the hex width tells us code width.
    let start = text.find("begincodespacerange")?;
    let end = text[start..].find("endcodespacerange")? + start;
    let block = &text[start..end];
    // Grab the first `<HEX>` and measure.
    for tok in block.split('<') {
        if let Some(close) = tok.find('>') {
            let hex = &tok[..close];
            if !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit()) {
                return Some(hex.len() / 2);
            }
        }
    }
    None
}

/// Pull substrings between `begin` and `end` markers.
fn extract_blocks<'a>(text: &'a str, begin: &str, end: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut cursor = 0;
    while let Some(bs) = text[cursor..].find(begin) {
        let bs = cursor + bs;
        let Some(after_marker_nl) = text[bs..].find('\n') else {
            break;
        };
        let block_start = bs + after_marker_nl + 1;
        let Some(be) = text[block_start..].find(end) else {
            break;
        };
        out.push(&text[block_start..block_start + be]);
        cursor = block_start + be + end.len();
    }
    out
}

fn parse_bfchar_block(
    block: &str,
    code_width: usize,
    forward: &mut HashMap<Vec<u8>, String>,
    reverse: &mut HashMap<char, Vec<u8>>,
) {
    for line in block.lines() {
        // Two hex groups per line: <CID> <UNICODE>
        let groups = extract_hex_groups(line);
        if groups.len() < 2 {
            continue;
        }
        let cid_bytes = hex_to_bytes(&groups[0]);
        if cid_bytes.len() != code_width {
            continue;
        }
        let unicode_str = hex_to_unicode(&groups[1]);
        if unicode_str.is_empty() {
            continue;
        }
        forward.insert(cid_bytes.clone(), unicode_str.clone());
        if unicode_str.chars().count() == 1 {
            reverse.insert(unicode_str.chars().next().unwrap(), cid_bytes);
        }
    }
}

fn parse_bfrange_block(
    block: &str,
    code_width: usize,
    forward: &mut HashMap<Vec<u8>, String>,
    reverse: &mut HashMap<char, Vec<u8>>,
) {
    // Two shapes:
    //   <from> <to> <unicode_start>
    //   <from> <to> [ <u1> <u2> ... ]
    // We parse line-by-line, handling multi-line arrays too.
    let mut rest = block;
    while !rest.is_empty() {
        // Find first `<` — start of `from`.
        let Some(from_lt) = rest.find('<') else { break };
        let Some(from_gt_rel) = rest[from_lt + 1..].find('>') else {
            break;
        };
        let from_gt = from_lt + 1 + from_gt_rel;
        let from_hex = &rest[from_lt + 1..from_gt];

        // Find next `<` — start of `to`.
        let after_from = from_gt + 1;
        let Some(to_lt_rel) = rest[after_from..].find('<') else {
            break;
        };
        let to_lt = after_from + to_lt_rel;
        let Some(to_gt_rel) = rest[to_lt + 1..].find('>') else {
            break;
        };
        let to_gt = to_lt + 1 + to_gt_rel;
        let to_hex = &rest[to_lt + 1..to_gt];

        // Look at what comes next — `<` (unicode_start) or `[` (array).
        let after_to = to_gt + 1;
        let next_meaningful = rest[after_to..]
            .char_indices()
            .find(|(_, c)| !c.is_whitespace())
            .map(|(i, _)| after_to + i);

        let from_bytes = hex_to_bytes(from_hex);
        let to_bytes = hex_to_bytes(to_hex);
        if from_bytes.len() != code_width || to_bytes.len() != code_width {
            break;
        }
        let from_cid = bytes_to_u32(&from_bytes);
        let to_cid = bytes_to_u32(&to_bytes);

        match next_meaningful.and_then(|p| rest[p..].chars().next()) {
            Some('<') => {
                // Contiguous. <unicode_start>
                let Some(ul) = rest[after_to..].find('<') else {
                    break;
                };
                let ul = after_to + ul;
                let Some(ur_rel) = rest[ul + 1..].find('>') else {
                    break;
                };
                let ur = ul + 1 + ur_rel;
                let ustart_hex = &rest[ul + 1..ur];
                let ustart_str = hex_to_unicode(ustart_hex);
                let Some(ustart_char) = ustart_str.chars().next() else {
                    rest = &rest[ur + 1..];
                    continue;
                };
                let ustart_cp = ustart_char as u32;
                for i in 0..=(to_cid.saturating_sub(from_cid)) {
                    let cid = from_cid + i;
                    let ch = char::from_u32(ustart_cp + i);
                    let Some(ch) = ch else { continue };
                    let cid_bytes = u32_to_bytes(cid, code_width);
                    forward.insert(cid_bytes.clone(), ch.to_string());
                    reverse.insert(ch, cid_bytes);
                }
                rest = &rest[ur + 1..];
            }
            Some('[') => {
                // Explicit array. [ <u1> <u2> ... ]
                let lb = next_meaningful.unwrap();
                let Some(rb_rel) = rest[lb..].find(']') else {
                    break;
                };
                let rb = lb + rb_rel;
                let arr = &rest[lb + 1..rb];
                let groups: Vec<String> = extract_hex_groups(arr);
                let expected = (to_cid - from_cid + 1) as usize;
                for (i, hex) in groups.iter().enumerate().take(expected) {
                    let ustr = hex_to_unicode(hex);
                    if ustr.is_empty() {
                        continue;
                    }
                    let cid_bytes = u32_to_bytes(from_cid + i as u32, code_width);
                    forward.insert(cid_bytes.clone(), ustr.clone());
                    if ustr.chars().count() == 1 {
                        reverse.insert(ustr.chars().next().unwrap(), cid_bytes);
                    }
                }
                rest = &rest[rb + 1..];
            }
            _ => break,
        }
    }
}

fn extract_hex_groups(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_group = false;
    let mut buf = String::new();
    for ch in s.chars() {
        match ch {
            '<' => {
                in_group = true;
                buf.clear();
            }
            '>' => {
                if in_group && !buf.is_empty() {
                    out.push(buf.clone());
                }
                in_group = false;
                buf.clear();
            }
            _ if in_group && ch.is_ascii_hexdigit() => buf.push(ch),
            _ => {}
        }
    }
    out
}

fn hex_to_bytes(hex: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(hex.len() / 2);
    let bytes = hex.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        let hi = hex_digit(bytes[i]);
        let lo = hex_digit(bytes[i + 1]);
        if let (Some(h), Some(l)) = (hi, lo) {
            out.push((h << 4) | l);
        }
        i += 2;
    }
    out
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Convert hex like "20AC" → "€" or "D83D DE80" → "🚀" (via surrogate
/// pair). Handles multi-codepoint strings by reading in 4-digit chunks.
fn hex_to_unicode(hex: &str) -> String {
    let cleaned: String = hex.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    let mut out = String::new();
    let bytes = cleaned.as_bytes();
    let mut i = 0;
    while i + 3 < bytes.len() {
        let mut cp: u32 = 0;
        for j in 0..4 {
            cp = cp * 16 + hex_digit(bytes[i + j]).unwrap_or(0) as u32;
        }
        i += 4;
        // Handle UTF-16 surrogate pair if present.
        if (0xD800..=0xDBFF).contains(&cp) && i + 3 < bytes.len() {
            let mut lo: u32 = 0;
            for j in 0..4 {
                lo = lo * 16 + hex_digit(bytes[i + j]).unwrap_or(0) as u32;
            }
            if (0xDC00..=0xDFFF).contains(&lo) {
                let combined = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                if let Some(ch) = char::from_u32(combined) {
                    out.push(ch);
                }
                i += 4;
                continue;
            }
        }
        if let Some(ch) = char::from_u32(cp) {
            out.push(ch);
        }
    }
    out
}

fn bytes_to_u32(bytes: &[u8]) -> u32 {
    let mut out: u32 = 0;
    for b in bytes {
        out = (out << 8) | (*b as u32);
    }
    out
}

fn u32_to_bytes(value: u32, width: usize) -> Vec<u8> {
    let mut out = vec![0u8; width];
    for i in 0..width {
        out[width - 1 - i] = ((value >> (i * 8)) & 0xFF) as u8;
    }
    out
}

const IDENTITY: Matrix = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

/// An offset on the page, expressed in the units `matrix` starts from.
fn offset_before(matrix: Matrix, dx: f64, dy: f64) -> (f64, f64) {
    let [a, b, c, d, ..] = matrix;
    let det = a * d - b * c;
    if !det.is_finite() || det.abs() < 1e-9 {
        return (dx, dy);
    }
    ((dx * d - dy * c) / det, (dy * a - dx * b) / det)
}

/// The transforms in force while walking through content streams. Programs
/// often set a font to size 1 and scale it with the text matrix, so sizes and
/// offsets in a content stream are not the ones seen on the page.
#[derive(Clone, Debug)]
struct Transforms {
    page: Matrix,
    /// Start of the current line. `None` outside a text block.
    text: Option<Matrix>,
    leading: f64,
    /// False after text was shown: what follows starts where that ended.
    at_line_start: bool,
    saved: Vec<(Matrix, f64)>,
}

impl Default for Transforms {
    fn default() -> Self {
        Transforms {
            page: IDENTITY,
            text: None,
            leading: 0.0,
            at_line_start: false,
            saved: Vec::new(),
        }
    }
}

impl Transforms {
    /// For a page that is shown this way. Everything that follows is then
    /// measured on the page as the app shows it, with y pointing up.
    fn on(frame: Option<PageFrame>) -> Self {
        Transforms { page: frame.map_or(IDENTITY, |f| f.to_shown), ..Self::default() }
    }

    fn pass(&mut self, op: &Operation) {
        let number = |i: usize| op.operands.get(i).and_then(object_to_f64);
        let matrix = || -> Option<Matrix> {
            let mut out = IDENTITY;
            for (i, slot) in out.iter_mut().enumerate() {
                *slot = number(i)?;
            }
            Some(out)
        };
        match op.operator.as_str() {
            "q" => self.saved.push((self.page, self.leading)),
            "Q" => {
                if let Some((page, leading)) = self.saved.pop() {
                    (self.page, self.leading) = (page, leading);
                }
            }
            "cm" => {
                if let Some(m) = matrix() {
                    self.page = then(m, self.page);
                }
            }
            "BT" => (self.text, self.at_line_start) = (Some(IDENTITY), true),
            "ET" => self.text = None,
            "Tm" => {
                if let Some(m) = matrix() {
                    (self.text, self.at_line_start) = (Some(m), true);
                }
            }
            "TL" => self.leading = number(0).unwrap_or(self.leading),
            "Td" | "TD" => {
                let (x, y) = (number(0).unwrap_or(0.0), number(1).unwrap_or(0.0));
                if op.operator == "TD" {
                    self.leading = -y;
                }
                self.next_line(x, y);
            }
            "T*" => self.next_line(0.0, -self.leading),
            "'" | "\"" => {
                self.next_line(0.0, -self.leading);
                self.at_line_start = false;
            }
            "Tj" | "TJ" => self.at_line_start = false,
            _ => {}
        }
    }

    fn next_line(&mut self, x: f64, y: f64) {
        self.text = Some(then([1.0, 0.0, 0.0, 1.0, x, y], self.text.unwrap_or(IDENTITY)));
        self.at_line_start = true;
    }

    /// The transforms after the first `count` operations of a stream that
    /// starts with `self`.
    fn after(&self, operations: &[Operation], count: usize) -> Transforms {
        let mut out = self.clone();
        for op in operations.iter().take(count) {
            out.pass(op);
        }
        out
    }

    fn text_to_page(&self) -> Matrix {
        then(self.text.unwrap_or(IDENTITY), self.page)
    }

    /// Size on the page of text set at size 1.
    fn font_scale(&self) -> f32 {
        let [_, _, c, d, ..] = self.text_to_page();
        let scale = c.hypot(d);
        if scale.is_finite() && scale > 1e-6 {
            scale as f32
        } else {
            1.0
        }
    }

    /// Where the current line starts.
    fn place(&self) -> Option<Place> {
        self.text?;
        let [.., x, y] = self.text_to_page();
        Some(Place { x: x as f32, y: y as f32, exact: self.at_line_start })
    }
}

/// Where a piece of text is on the page as it is shown, with y pointing up.
#[derive(Clone, Copy, Debug)]
pub(super) struct Place {
    pub(super) x: f32,
    y: f32,
    /// False when it only says where the line starts, somewhere to the left.
    pub(super) exact: bool,
}

impl Place {
    /// How far this is from the text an edit changes, in letter heights. The
    /// box around a line of text ends on its baseline.
    fn distance(&self, edit: &ParagraphEdit, page_height: f32) -> f32 {
        let source = edit.mask_bbox.as_ref().unwrap_or(&edit.bbox);
        let outside = |at: f32, from: f32, size: f32| (from - at).max(at - from - size).max(0.0);
        let across = if self.exact || self.x > source.x + source.width {
            outside(self.x, source.x, source.width)
        } else {
            0.0
        };
        let down = outside(page_height - self.y, source.y, source.height);
        across.hypot(down) / edit.font_size.max(8.0)
    }
}

/// How far from its box the text of an edit is looked for: first where it has
/// to be, then around it. Pages often hold the same text more than once, so
/// text further away is another one.
const NEAR: f32 = 0.1;
const AROUND: f32 = 1.25;

/// The part of a page where the text of an edit may be.
#[derive(Clone, Copy)]
struct Reach {
    page_height: Option<f32>,
    letters: f32,
}

impl Reach {
    /// The distance, when it is not too far. What has no known place counts as
    /// right there.
    fn distance(&self, place: Option<Place>, edit: &ParagraphEdit) -> Option<f32> {
        let (Some(place), Some(height)) = (place, self.page_height) else {
            return Some(0.0);
        };
        Some(place.distance(edit, height)).filter(|d| *d <= self.letters)
    }
}

/// Walk `operations`, matching a paragraph edit against the content
/// stream's Tj/TJ runs. Returns `true` if a rewrite was applied.
///
/// Two passes, fast-path first:
///   1. **Single-run.** One `Tj` or `TJ` whose decoded text matches
///      `edit.original_text`, allowing extraction whitespace
///      normalization. Preserves kerning (for `TJ`).
///   2. **Multi-run.** A contiguous slice of `Tj`/`TJ` operators whose
///      concatenated decoded texts match `edit.original_text` under
///      one of several common separators (`\n`, space, empty), with
///      the same whitespace normalization. The
///      frontend paragraph clusterer joins multi-line paragraphs with
///      `\n`, so the `\n` case covers virtually every real paragraph
///      that wraps to 2+ lines. The `space` and empty cases catch
///      paragraphs where the PDF emitted multiple Tj's on the same
///      line (common with letter-by-letter kerning).
///
/// When the multi-run path matches, each changed line is written back to the
/// runs it came from and the other lines are left alone.
fn try_rewrite_run(
    operations: &mut Vec<Operation>,
    edit: &ParagraphEdit,
    fonts: &HashMap<String, FontMeta>,
    reach: Reach,
    start: &Transforms,
) -> Result<bool> {
    // Pass 1: single-run (preserves kerning/layout where possible).
    // Returns (first_op_idx, last_op_idx) — these are the same index
    // for a vanilla single-line replacement, and span the inserted
    // (Td, Tj) pairs when new_text contains newlines (G8 splice path).
    if let Some((first, last)) = try_rewrite_single_run(operations, edit, fonts, reach, start)? {
        let (first, last) = apply_rewrite_style(operations, first, last, edit, start);
        apply_position_delta(operations, first, last, edit.position_delta.as_ref(), start);
        return Ok(true);
    }
    // Pass 2: multi-run match.
    if let Some((first, last)) = try_rewrite_multi_run(operations, edit, fonts, reach, start)? {
        let (first, last) = apply_rewrite_style(operations, first, last, edit, start);
        apply_position_delta(operations, first, last, edit.position_delta.as_ref(), start);
        return Ok(true);
    }
    if let Some((first, last)) = try_rewrite_geometric_run(operations, edit, fonts, reach, start)? {
        let (first, last) = apply_rewrite_style(operations, first, last, edit, start);
        apply_position_delta(operations, first, last, edit.position_delta.as_ref(), start);
        return Ok(true);
    }
    Ok(false)
}

/// Apply `position_delta` to an already-rewritten span [first_op, last_op]
/// in the content stream. Injects a `Td dx -dy` immediately before the
/// first edited Tj and a matching reverse `Td -dx dy` immediately after
/// the last, so text drawn outside the span keeps its original
/// positioning. Intermediate Tm operators inside the span have their
/// translation components shifted too — otherwise an absolute Tm
/// reposition mid-paragraph would clobber the forward Td.
///
/// PDF y-axis is up; UI `dy` is y-down (drag-down = positive). Negate dy.
fn apply_position_delta(
    operations: &mut Vec<Operation>,
    first_op: usize,
    last_op: usize,
    delta: Option<&crate::live::model::PositionDelta>,
    start: &Transforms,
) {
    let Some(delta) = delta else { return };
    if delta.dx.abs() < 0.001 && delta.dy.abs() < 0.001 {
        return;
    }
    // The drag is measured on the page. Td counts in text units, and the
    // translation of a Tm in the units of the page transform.
    let at_first = start.after(operations, first_op);
    let at_last = start.after(operations, last_op + 1);
    let (dx_page, dy_page) = (delta.dx as f64, -(delta.dy as f64));
    let (tm_dx, tm_dy) = offset_before(at_first.page, dx_page, dy_page);
    let (dx, dy) = offset_before(at_first.text_to_page(), dx_page, dy_page);
    let (back_dx, back_dy) = offset_before(at_last.text_to_page(), dx_page, dy_page);

    // 1. Shift any intermediate Tm's e,f components so an absolute
    //    reposition inside the paragraph still honors the drag offset.
    for i in first_op..=last_op {
        let op = &mut operations[i];
        if op.operator == "Tm" && op.operands.len() == 6 {
            // operands: a b c d e f → e,f are translation.
            if let Some(e_obj) = op.operands.get_mut(4) {
                let cur = object_to_f64(e_obj).unwrap_or(0.0);
                *e_obj = Object::Real((cur + tm_dx) as f32);
            }
            if let Some(f_obj) = op.operands.get_mut(5) {
                let cur = object_to_f64(f_obj).unwrap_or(0.0);
                *f_obj = Object::Real((cur + tm_dy) as f32);
            }
        }
    }

    // 2. Insert reverse Td after last_op FIRST (before inserting forward,
    //    so the last_op index isn't shifted by the forward insertion).
    let reverse = Operation {
        operator: "Td".into(),
        operands: vec![Object::Real((-back_dx) as f32), Object::Real((-back_dy) as f32)],
    };
    operations.insert(last_op + 1, reverse);
    // 3. Insert forward Td before first_op.
    let forward = Operation {
        operator: "Td".into(),
        operands: vec![Object::Real(dx as f32), Object::Real(dy as f32)],
    };
    operations.insert(first_op, forward);
}

#[derive(Clone, Copy, Debug)]
enum FillColor {
    Gray(f32),
    Rgb(f32, f32, f32),
    Cmyk(f32, f32, f32, f32),
}

impl FillColor {
    fn emit(self) -> Operation {
        match self {
            FillColor::Gray(v) => Operation {
                operator: "g".into(),
                operands: vec![Object::Real(v)],
            },
            FillColor::Rgb(r, g, b) => Operation {
                operator: "rg".into(),
                operands: vec![Object::Real(r), Object::Real(g), Object::Real(b)],
            },
            FillColor::Cmyk(c, m, y, k) => Operation {
                operator: "k".into(),
                operands: vec![
                    Object::Real(c),
                    Object::Real(m),
                    Object::Real(y),
                    Object::Real(k),
                ],
            },
        }
    }

    fn approx_rgb(self) -> Option<(f32, f32, f32)> {
        match self {
            FillColor::Gray(v) => Some((v, v, v)),
            FillColor::Rgb(r, g, b) => Some((r, g, b)),
            FillColor::Cmyk(..) => None,
        }
    }
}

/// Apply rewrite-safe style changes around the rewritten Tj/TJ span.
/// This keeps font-size/color edits on the true content-stream rewrite
/// path instead of forcing a mask+paint overlay. The current font
/// resource is reused; changes that need a different font resource are
/// routed to overlay by the frontend before they reach this engine path.
fn apply_rewrite_style(
    operations: &mut Vec<Operation>,
    first_op: usize,
    last_op: usize,
    edit: &ParagraphEdit,
    start: &Transforms,
) -> (usize, usize) {
    let mut current_font_name: Option<String> = None;
    let mut current_font_size: Option<f32> = None;
    let mut current_fill: Option<FillColor> = None;

    for op in operations.iter().take(first_op) {
        match op.operator.as_str() {
            "Tf" => {
                if let Some(Object::Name(n)) = op.operands.first() {
                    current_font_name = Some(String::from_utf8_lossy(n).into_owned());
                }
                if let Some(size_obj) = op.operands.get(1) {
                    current_font_size = object_to_f64(size_obj).map(|v| v as f32);
                }
            }
            "g" => {
                if let Some(v) = op.operands.first().and_then(object_to_f64) {
                    current_fill = Some(FillColor::Gray(v as f32));
                }
            }
            "rg" => {
                if op.operands.len() >= 3 {
                    if let (Some(r), Some(g), Some(b)) = (
                        object_to_f64(&op.operands[0]),
                        object_to_f64(&op.operands[1]),
                        object_to_f64(&op.operands[2]),
                    ) {
                        current_fill = Some(FillColor::Rgb(r as f32, g as f32, b as f32));
                    }
                }
            }
            "k" => {
                if op.operands.len() >= 4 {
                    if let (Some(c), Some(m), Some(y), Some(k)) = (
                        object_to_f64(&op.operands[0]),
                        object_to_f64(&op.operands[1]),
                        object_to_f64(&op.operands[2]),
                        object_to_f64(&op.operands[3]),
                    ) {
                        current_fill =
                            Some(FillColor::Cmyk(c as f32, m as f32, y as f32, k as f32));
                    }
                }
            }
            _ => {}
        }
    }

    let mut before: Vec<Operation> = Vec::new();
    let mut after: Vec<Operation> = Vec::new();

    if edit.font_size > 0.0 {
        if let Some(font_name) = current_font_name.as_ref() {
            // `edit.font_size` is the size on the page, Tf the size before scaling.
            let scale = start.after(operations, first_op).font_scale();
            let new_size = edit.font_size / scale;
            let old_size = current_font_size.unwrap_or(new_size);
            if (old_size * scale - edit.font_size).abs() >= (edit.font_size * 0.005).max(0.01) {
                let baseline_delta = new_size - old_size;
                before.push(Operation {
                    operator: "Tf".into(),
                    operands: vec![
                        Object::Name(font_name.as_bytes().to_vec()),
                        Object::Real(new_size),
                    ],
                });
                before.push(Operation {
                    operator: "Td".into(),
                    operands: vec![Object::Integer(0), Object::Real(-baseline_delta)],
                });
                after.push(Operation {
                    operator: "Td".into(),
                    operands: vec![Object::Integer(0), Object::Real(baseline_delta)],
                });
                after.push(Operation {
                    operator: "Tf".into(),
                    operands: vec![
                        Object::Name(font_name.as_bytes().to_vec()),
                        Object::Real(old_size),
                    ],
                });
            }
        }
    }

    if let Some((r, g, b)) = parse_hex_rgb(edit.color.as_deref()) {
        let current_rgb = current_fill
            .and_then(FillColor::approx_rgb)
            .unwrap_or((0.0, 0.0, 0.0));
        if (current_rgb.0 - r).abs() >= 0.001
            || (current_rgb.1 - g).abs() >= 0.001
            || (current_rgb.2 - b).abs() >= 0.001
        {
            before.push(FillColor::Rgb(r, g, b).emit());
            after.push(current_fill.unwrap_or(FillColor::Gray(0.0)).emit());
        }
    }

    if before.is_empty() && after.is_empty() {
        return (first_op, last_op);
    }

    let before_len = before.len();
    for (idx, op) in before.into_iter().enumerate() {
        operations.insert(first_op + idx, op);
    }
    let adjusted_first = first_op + before_len;
    let adjusted_last = last_op + before_len;
    for (idx, op) in after.into_iter().enumerate() {
        operations.insert(adjusted_last + 1 + idx, op);
    }
    (adjusted_first, adjusted_last)
}

fn parse_hex_rgb(spec: Option<&str>) -> Option<(f32, f32, f32)> {
    let s = spec?.trim();
    let h = s.strip_prefix('#').unwrap_or(s);
    let expanded;
    let h = if h.len() == 3 {
        expanded = h.chars().flat_map(|c| [c, c]).collect::<String>();
        expanded.as_str()
    } else {
        h
    };
    if h.len() != 6 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&h[0..2], 16).ok()? as f32 / 255.0;
    let g = u8::from_str_radix(&h[2..4], 16).ok()? as f32 / 255.0;
    let b = u8::from_str_radix(&h[4..6], 16).ok()? as f32 / 255.0;
    Some((r, g, b))
}

/// Best-effort numeric extract from an lopdf Object. Tm operands are
/// usually Real but sometimes emit as Integer for whole-number
/// translations, so accept both.
fn object_to_f64(obj: &Object) -> Option<f64> {
    match obj {
        Object::Real(r) => Some(*r as f64),
        Object::Integer(i) => Some(*i as f64),
        _ => None,
    }
}

/// After a successful rewrite, blank every other copy of the original text in
/// the same place. Those are left over from a save that drew new text over the
/// old (before multi-run support) and would be read as a second paragraph.
///
/// The same text elsewhere on the page ("Total" on every line of a table) is
/// text of its own and stays.
///
/// Returns true if the operations vector was modified.
fn strip_stale_overlay_runs(
    operations: &mut Vec<Operation>,
    fonts: &HashMap<String, FontMeta>,
    edits: &[&ParagraphEdit],
    page_height: f32,
    start: &Transforms,
) -> bool {
    let mut modified = false;
    let mut current_font_name: Option<String> = None;
    let mut transforms = start.clone();
    for op in operations.iter_mut() {
        let place = transforms.place().filter(|place| place.exact);
        transforms.pass(op);
        let is_leftover = |decoded: &str| {
            place.is_some_and(|place| {
                edits.iter().any(|edit| {
                    let source = edit.mask_bbox.as_ref().unwrap_or(&edit.bbox);
                    text_matches_original(decoded, &edit.original_text)
                        && place.distance(edit, page_height) <= NEAR
                        && (place.x - source.x).abs() <= edit.font_size.max(8.0) * 0.5
                })
            })
        };
        match op.operator.as_str() {
            "Tf" => {
                if let Some(Object::Name(n)) = op.operands.first() {
                    current_font_name = Some(String::from_utf8_lossy(n).into_owned());
                }
            }
            "Tj" => {
                let Some(meta) = current_font_name.as_deref().and_then(|n| fonts.get(n)) else {
                    continue;
                };
                let Some(Object::String(bytes, fmt)) = op.operands.first().cloned() else {
                    continue;
                };
                let decoded = decode_text(&bytes, meta);
                if is_leftover(&decoded) {
                    op.operands = vec![Object::String(Vec::new(), fmt)];
                    modified = true;
                }
            }
            "TJ" => {
                let Some(meta) = current_font_name.as_deref().and_then(|n| fonts.get(n)) else {
                    continue;
                };
                let Some(Object::Array(items)) = op.operands.first().cloned() else {
                    continue;
                };
                let mut combined = Vec::new();
                for it in &items {
                    if let Object::String(b, _) = it {
                        combined.extend_from_slice(b);
                    }
                }
                let decoded = decode_text(&combined, meta);
                if is_leftover(&decoded) {
                    op.operands = vec![Object::Array(vec![Object::String(
                        Vec::new(),
                        lopdf::StringFormat::Hexadecimal,
                    )])];
                    modified = true;
                }
            }
            _ => {}
        }
    }
    modified
}

/// On a successful rewrite, returns `Some((first_op_idx, last_op_idx))`
/// so the caller can apply per-paragraph transforms (position_delta)
/// scoped to the rewrite's full op span.
///
/// For a vanilla single-line replacement, first==last (the matched
/// Tj/TJ op). For the G8 splice path — where `edit.original_text` is
/// a single-line single-run match but `edit.new_text` contains '\n'
/// separators — first==matched_idx and last==matched_idx + 2*(N-1)
/// where N is the line count, because we splice (Td 0 -leading) +
/// (Tj line_bytes) pairs after the matched op for each subsequent
/// line.
///
/// Returns `None` if no single Tj/TJ matches the full original text.
fn try_rewrite_single_run(
    operations: &mut Vec<Operation>,
    edit: &ParagraphEdit,
    fonts: &HashMap<String, FontMeta>,
    reach: Reach,
    start: &Transforms,
) -> Result<Option<(usize, usize)>> {
    // Pass 1 — scan immutably for the closest Tj/TJ whose decoded text matches
    // the original.
    // We track the most recent Tf so we can carry the font size into the
    // splice path's leading calculation. We also remember the match's
    // string format so the mutation pass preserves it.
    struct MatchSite {
        idx: usize,
        font_name: String,
        font_size: f32,
        is_tj: bool,
        fmt: lopdf::StringFormat,
        distance: f32,
    }
    let matched: Option<MatchSite> = {
        let mut transforms = start.clone();
        let mut current_font_name: Option<String> = None;
        let mut current_font_size: f32 = 10.0;
        let mut found: Option<MatchSite> = None;
        for (idx, op) in operations.iter().enumerate() {
            let place = transforms.place();
            transforms.pass(op);
            match op.operator.as_str() {
                "Tf" => {
                    if let Some(Object::Name(n)) = op.operands.first() {
                        current_font_name = Some(String::from_utf8_lossy(n).into_owned());
                    }
                    if let Some(size_obj) = op.operands.get(1) {
                        if let Some(s) = object_to_f64(size_obj) {
                            current_font_size = s as f32;
                        }
                    }
                }
                "Tj" => {
                    let Some(meta) = current_font_name.as_deref().and_then(|n| fonts.get(n)) else {
                        continue;
                    };
                    let Some(Object::String(bytes, fmt)) = op.operands.first() else {
                        continue;
                    };
                    let decoded = decode_text(bytes, meta);
                    if !text_matches_original(&decoded, &edit.original_text) {
                        continue;
                    }
                    let closer = reach
                        .distance(place, edit)
                        .filter(|d| found.as_ref().map_or(true, |f| *d < f.distance));
                    if let Some(distance) = closer {
                        found = Some(MatchSite {
                            idx,
                            font_name: current_font_name.clone().unwrap(),
                            font_size: current_font_size,
                            is_tj: true,
                            fmt: *fmt,
                            distance,
                        });
                    }
                }
                "TJ" => {
                    let Some(meta) = current_font_name.as_deref().and_then(|n| fonts.get(n)) else {
                        continue;
                    };
                    let Some(Object::Array(items)) = op.operands.first() else {
                        continue;
                    };
                    let mut combined_bytes = Vec::new();
                    let mut first_fmt = lopdf::StringFormat::Hexadecimal;
                    let mut have_fmt = false;
                    for item in items {
                        if let Object::String(b, f) = item {
                            combined_bytes.extend_from_slice(b);
                            if !have_fmt {
                                first_fmt = *f;
                                have_fmt = true;
                            }
                        }
                    }
                    let decoded = decode_text(&combined_bytes, meta);
                    if !text_matches_original(&decoded, &edit.original_text) {
                        continue;
                    }
                    let closer = reach
                        .distance(place, edit)
                        .filter(|d| found.as_ref().map_or(true, |f| *d < f.distance));
                    if let Some(distance) = closer {
                        found = Some(MatchSite {
                            idx,
                            font_name: current_font_name.clone().unwrap(),
                            font_size: current_font_size,
                            is_tj: false,
                            fmt: first_fmt,
                            distance,
                        });
                    }
                }
                _ => {}
            }
        }
        found
    };

    let Some(m) = matched else {
        return Ok(None);
    };
    // We verified the font in pass 1, so this lookup can't fail.
    let meta = fonts
        .get(&m.font_name)
        .expect("font present in pass 1 but missing in pass 2");

    // G8: original is a single-line single-run match, but new_text
    // contains '\n'. We can't pack '\n' into a Tj — PDF text-show ops
    // have no newline concept. Splice (Td 0 -leading) + (Tj <line>)
    // pairs after the matched op for each subsequent line.
    let needs_multiline_splice = edit.new_text.contains('\n') && !edit.original_text.contains('\n');

    if needs_multiline_splice {
        return splice_multiline_replacement(
            operations,
            m.idx,
            &edit.new_text,
            meta,
            m.font_size,
            m.is_tj,
        )
        .map(Some);
    }

    // Pass 2 — vanilla in-place rewrite.
    let new_bytes = encode_text(&edit.new_text, meta)?;
    let op = &mut operations[m.idx];
    if m.is_tj {
        op.operands = vec![Object::String(new_bytes, m.fmt)];
    } else {
        op.operands = vec![Object::Array(vec![Object::String(
            new_bytes,
            lopdf::StringFormat::Hexadecimal,
        )])];
    }
    Ok(Some((m.idx, m.idx)))
}

/// G8 splice: the matched Tj/TJ at `matched_idx` had decoded text
/// equal to `edit.original_text` (single-line). `new_text` contains
/// '\n' separators. Replace operands[0] of operations[matched_idx]
/// with the encoded first line, then splice
///   `Td 0 -leading`
///   `Tj <encoded_line>`
/// pairs after it for each subsequent line.
///
/// Leading is `font_size * 1.2` (typographic baseline-to-baseline
/// default). PDF default
/// leading is 0 without an explicit `TL`, so emitting `Td` with an
/// explicit `-leading` is the only portable way to drop a line.
///
/// `Td 0 -leading` resets the text-line-matrix to (line_x, prev_y -
/// leading) — i.e. start of next line at the same x as the original
/// run — which matches Acrobat's "press Enter" paragraph behavior.
///
/// A last `Td` goes back up to the first line, so that text placed relative
/// to it does not move.
///
/// Returns the (first_op_idx, last_op_idx) span of the rewritten +
/// inserted ops so apply_position_delta can bracket the whole thing.
fn splice_multiline_replacement(
    operations: &mut Vec<Operation>,
    matched_idx: usize,
    new_text: &str,
    meta: &FontMeta,
    font_size: f32,
    is_tj: bool,
) -> Result<(usize, usize)> {
    let lines: Vec<&str> = new_text.split('\n').collect();
    debug_assert!(lines.len() > 1, "splice called with <2 lines");
    // Standard typographic leading. 1.2× is the default browsers and
    // most word processors use. Many PDFs set the font to size 1 and scale
    // it with the text matrix, and this distance is scaled with it, so it
    // must follow the font size with no minimum.
    let leading = (font_size as f64) * 1.2;

    // Replace the matched op's operand with first-line bytes. If
    // the original op was TJ, simplify to plain Tj — the original
    // kerning array would no longer match the new text anyway, and
    // a single Tj is the canonical shape for a fresh single-line run.
    let first_bytes = encode_text(lines[0], meta)?;
    forget_actual_text(operations, &[matched_idx]);
    let matched = &mut operations[matched_idx];
    if is_tj {
        let fmt = match matched.operands.first() {
            Some(Object::String(_, f)) => *f,
            _ => lopdf::StringFormat::Hexadecimal,
        };
        matched.operands = vec![Object::String(first_bytes, fmt)];
    } else {
        matched.operator = "Tj".into();
        matched.operands = vec![Object::String(
            first_bytes,
            lopdf::StringFormat::Hexadecimal,
        )];
    }

    // Build (Td 0 -leading) (Tj line_bytes) for each subsequent line.
    let mut inserts: Vec<Operation> = Vec::with_capacity((lines.len() - 1) * 2);
    for line in &lines[1..] {
        let bytes = encode_text(line, meta)?;
        inserts.push(Operation {
            operator: "Td".into(),
            operands: vec![Object::Real(0.0), Object::Real(-leading as f32)],
        });
        inserts.push(Operation {
            operator: "Tj".into(),
            operands: vec![Object::String(bytes, lopdf::StringFormat::Hexadecimal)],
        });
    }

    // Text after the paragraph can be placed relative to its first line, so go
    // back there.
    inserts.push(Operation {
        operator: "Td".into(),
        operands: vec![
            Object::Real(0.0),
            Object::Real((leading * (lines.len() - 1) as f64) as f32),
        ],
    });

    let last_idx = matched_idx + inserts.len();
    operations.splice((matched_idx + 1)..(matched_idx + 1), inserts);
    Ok((matched_idx, last_idx))
}

/// Collect ordered (op_idx, font_name, is_tj, decoded_text) for every
/// text-show op in the content stream, so the multi-run matcher can
/// walk slices.
pub(super) struct RunInfo {
    pub(super) op_idx: usize,
    pub(super) font_name: String,
    pub(super) font_size: f32,
    is_tj: bool, // true = Tj, false = TJ
    pub(super) decoded: String,
    pub(super) place: Option<Place>,
    pub(super) setting: Setting,
}

/// How text is spaced, scaled and colored where it is shown.
#[derive(Clone, Debug)]
pub(super) struct Setting {
    pub(super) char_space: f32,
    pub(super) word_space: f32,
    /// Horizontal scaling, 1 for none.
    pub(super) stretch: f32,
    /// Size on the page of one unit along the line.
    pub(super) scale: f32,
    /// The line runs from left to right on the page as it is shown.
    pub(super) upright: bool,
    pub(super) fill: String,
}

impl Default for Setting {
    fn default() -> Self {
        Setting {
            char_space: 0.0,
            word_space: 0.0,
            stretch: 1.0,
            scale: 1.0,
            upright: true,
            fill: String::new(),
        }
    }
}

impl Setting {
    fn pass(&mut self, op: &Operation) {
        let number = op.operands.first().and_then(object_to_f64).map(|n| n as f32);
        match op.operator.as_str() {
            "Tc" => self.char_space = number.unwrap_or(0.0),
            "Tw" => self.word_space = number.unwrap_or(0.0),
            "Tz" => self.stretch = number.unwrap_or(100.0) / 100.0,
            "g" | "rg" | "k" | "cs" | "sc" | "scn" => {
                self.fill = format!("{} {:?}", op.operator, op.operands);
            }
            _ => {}
        }
    }

    fn at(&self, transforms: &Transforms) -> Setting {
        let [a, b, _, d, ..] = transforms.text_to_page();
        let upright = a > 1e-6 && b.abs() < a * 1e-3 && d > 0.0;
        Setting { scale: a as f32, upright, ..self.clone() }
    }
}

fn collect_runs(
    operations: &[Operation],
    fonts: &HashMap<String, FontMeta>,
    start: &Transforms,
) -> Vec<RunInfo> {
    let mut out = Vec::new();
    let mut current_font_name: Option<String> = None;
    let mut current_font_size: f32 = 10.0;
    let mut transforms = start.clone();
    let mut setting = Setting::default();
    let mut saved: Vec<Setting> = Vec::new();
    for (idx, op) in operations.iter().enumerate() {
        let place = transforms.place();
        transforms.pass(op);
        setting.pass(op);
        match op.operator.as_str() {
            "q" => saved.push(setting.clone()),
            "Q" => setting = saved.pop().unwrap_or(setting),
            "Tf" => {
                if let Some(Object::Name(n)) = op.operands.first() {
                    current_font_name = Some(String::from_utf8_lossy(n).into_owned());
                }
                if let Some(size_obj) = op.operands.get(1) {
                    if let Some(size) = object_to_f64(size_obj) {
                        current_font_size = size as f32;
                    }
                }
            }
            "Tj" => {
                let Some(fname) = current_font_name.as_deref() else {
                    continue;
                };
                let Some(meta) = fonts.get(fname) else {
                    continue;
                };
                if let Some(Object::String(bytes, _)) = op.operands.first() {
                    let decoded = decode_text(bytes, meta);
                    out.push(RunInfo {
                        op_idx: idx,
                        font_name: fname.to_string(),
                        font_size: current_font_size,
                        is_tj: true,
                        decoded,
                        place,
                        setting: setting.at(&transforms),
                    });
                }
            }
            "TJ" => {
                let Some(fname) = current_font_name.as_deref() else {
                    continue;
                };
                let Some(meta) = fonts.get(fname) else {
                    continue;
                };
                if let Some(Object::Array(items)) = op.operands.first() {
                    let mut combined = Vec::new();
                    for it in items {
                        if let Object::String(b, _) = it {
                            combined.extend_from_slice(b);
                        }
                    }
                    let decoded = decode_text(&combined, meta);
                    out.push(RunInfo {
                        op_idx: idx,
                        font_name: fname.to_string(),
                        font_size: current_font_size,
                        is_tj: false,
                        decoded,
                        place,
                        setting: setting.at(&transforms),
                    });
                }
            }
            _ => {}
        }
    }
    out
}

/// On success returns `Some((first_op_idx, last_op_idx))` — the indices
/// of the first and last Tj/TJ the rewrite touched, so the caller can
/// bracket them with position_delta transforms.
fn try_rewrite_multi_run(
    operations: &mut Vec<Operation>,
    edit: &ParagraphEdit,
    fonts: &HashMap<String, FontMeta>,
    reach: Reach,
    start: &Transforms,
) -> Result<Option<(usize, usize)>> {
    let runs = collect_runs(operations, fonts, start);
    if runs.len() < 2 {
        return Ok(None);
    }
    // The app joins the lines of a paragraph with "\n". In the file they are
    // separate runs, and a line can itself be written in several runs, with
    // or without spaces between them.
    let original_match_len = extracted_text_match_key(&edit.original_text).len();

    // The window scan is O(start × end). Without an outer-loop length
    // bound it degrades to O(runs³) — a dense page (e.g. a 36-page quiz
    // PDF that decodes to ~2400 short Tj runs) would do billions of
    // joins and never return. Two bounds keep it near O(runs):
    //   1. The combined text grows monotonically as `end` extends, so
    //      once even the tightest join (no separator) overshoots the
    //      original, no larger window can match — break the END loop.
    //   2. We maintain the two candidate joins incrementally instead of
    //      re-joining the whole window each step. Whitespace collapses in
    //      the match key, so one join with spaces and one without are enough.
    let mut closest: Option<(f32, std::ops::RangeInclusive<usize>)> = None;
    for start in 0..runs.len() {
        let distance = reach
            .distance(runs[start].place, edit)
            .filter(|d| closest.as_ref().map_or(true, |(best, _)| d < best));
        let Some(distance) = distance else {
            continue;
        };
        // Rolling joins for this start anchor, grown one run at a time.
        let mut concat_nosep = String::new();
        let mut concat_spaced = String::new();
        for end in start..runs.len() {
            if end > start {
                concat_spaced.push(' ');
            }
            concat_spaced.push_str(&runs[end].decoded);
            concat_nosep.push_str(&runs[end].decoded);
            // The no-sep concat is the shortest possible join; its
            // normalized length is non-decreasing in `end`. Once it
            // overshoots, this window and every longer one are too long.
            if extracted_text_match_key(&concat_nosep).len() > original_match_len + 2 {
                break;
            }
            if text_matches_original(&concat_spaced, &edit.original_text)
                || text_matches_original(&concat_nosep, &edit.original_text)
            {
                closest = Some((distance, start..=end));
                break;
            }
        }
    }
    let Some((_, found)) = closest else {
        return Ok(None);
    };
    let first_idx = runs[*found.start()].op_idx;
    let last_idx = apply_multi_run_rewrite(
        operations,
        &runs[found],
        edit,
        fonts,
    )?;
    Ok(last_idx.map(|last_idx| (first_idx, last_idx)))
}

fn try_rewrite_geometric_run(
    operations: &mut Vec<Operation>,
    edit: &ParagraphEdit,
    fonts: &HashMap<String, FontMeta>,
    reach: Reach,
    start: &Transforms,
) -> Result<Option<(usize, usize)>> {
    if reach.page_height.is_none() {
        return Ok(None);
    }
    if extracted_text_match_key(&edit.original_text)
        .chars()
        .count()
        < 4
    {
        return Ok(None);
    }
    let runs = collect_runs(operations, fonts, start);
    let mut candidates: Vec<(usize, f32)> = Vec::new();

    for (idx, run) in runs.iter().enumerate() {
        if run.place.is_none() || reach.distance(run.place, edit).is_none() {
            continue;
        }
        let score = geometric_text_score(&run.decoded, &edit.original_text);
        if score >= 0.82 {
            candidates.push((idx, score));
        }
    }

    if candidates.is_empty() {
        return Ok(None);
    }
    candidates.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    if candidates.len() > 1 && candidates[0].1 < 0.98 && candidates[0].1 - candidates[1].1 < 0.05 {
        return Ok(None);
    }

    let run = &runs[candidates[0].0];
    let meta = fonts.get(&run.font_name).ok_or_else(|| {
        AppError::Pdf(format!(
            "true-text: font '{}' vanished between geometric collect+rewrite",
            run.font_name
        ))
    })?;

    let needs_multiline_splice = edit.new_text.contains('\n') && !edit.original_text.contains('\n');
    if needs_multiline_splice {
        return splice_multiline_replacement(
            operations,
            run.op_idx,
            &edit.new_text,
            meta,
            run.font_size,
            run.is_tj,
        )
        .map(Some);
    }

    let new_bytes = encode_text(&edit.new_text, meta)?;
    forget_actual_text(operations, &[run.op_idx]);
    replace_text_operand(&mut operations[run.op_idx], run.is_tj, new_bytes);
    Ok(Some((run.op_idx, run.op_idx)))
}

fn geometric_text_score(decoded: &str, original: &str) -> f32 {
    if text_matches_original(decoded, original) {
        return 1.0;
    }
    let decoded_key = loose_text_match_key(decoded);
    let original_key = loose_text_match_key(original);
    if decoded_key.is_empty() || original_key.is_empty() {
        return 0.0;
    }
    if decoded_key == original_key {
        return 0.98;
    }
    let sim = normalized_similarity(&decoded_key, &original_key);
    if sim < 0.82 {
        return 0.0;
    }
    let overlap = token_overlap(&decoded_key, &original_key);
    if overlap < 0.5 && original_key.chars().count() >= 10 {
        return 0.0;
    }
    sim
}

/// The runs that make up each line of the original text. Programs often write
/// a line in several pieces. None when the pieces and the lines do not add up.
fn runs_per_line(runs: &[RunInfo], original_text: &str) -> Option<Vec<std::ops::Range<usize>>> {
    let letters = |text: &str| -> String {
        extracted_text_match_key(text)
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect()
    };
    let mut out = Vec::new();
    let mut next = 0;
    for line in original_text.split('\n') {
        let wanted = letters(line);
        let first = next;
        let mut found = String::new();
        while found != wanted {
            let run = runs.get(next)?;
            found.push_str(&letters(&run.decoded));
            if !wanted.starts_with(&found) {
                return None;
            }
            next += 1;
        }
        while runs.get(next).is_some_and(|run| letters(&run.decoded).is_empty()) {
            next += 1;
        }
        out.push(first..next);
    }
    (next == runs.len()).then_some(out)
}

/// `text` without `piece` in front of it.
fn strip_piece<'a>(text: &'a str, piece: &str) -> Option<&'a str> {
    text.strip_prefix(piece).or_else(|| {
        // The app gets ligatures spelled out, the font can have them as one.
        let mut spelled = String::new();
        for c in piece.chars() {
            match ligature_expansion(c) {
                Some(letters) => spelled.push_str(letters),
                None => spelled.push(c),
            }
        }
        text.strip_prefix(spelled.as_str())
    })
}

/// Where a changed line starts to differ from its pieces, and the text that
/// goes there. The pieces before it keep their place, spacing and font.
fn first_changed_piece<'a>(pieces: &[RunInfo], old: &str, new: &'a str) -> (usize, &'a str) {
    let spaced = |text: &str| text.starts_with(char::is_whitespace);
    let (mut old, mut new) = (old, new);
    let mut index = 0;
    while index + 1 < pieces.len() {
        let piece = pieces[index].decoded.as_str();
        let (Some(old_rest), Some(new_rest)) = (strip_piece(old, piece), strip_piece(new, piece))
        else {
            break;
        };
        if piece.is_empty() || new_rest.trim().is_empty() || spaced(old_rest) != spaced(new_rest) {
            break;
        }
        // A space that is only a gap between two pieces is in neither of them.
        let gap = spaced(old_rest) && !spaced(&pieces[index + 1].decoded);
        old = if gap { old_rest.trim_start() } else { old_rest };
        new = if gap { new_rest.trim_start() } else { new_rest };
        index += 1;
    }
    (index, new)
}

/// How every letter of a paragraph looks, for each of its lines. Without runs, all
/// of the text looks the same.
fn looks_per_line(
    edit: &ParagraphEdit,
    runs: &[crate::live::StyledRun],
    text: &str,
) -> Vec<Vec<Look>> {
    let whole = [crate::live::StyledRun { text: text.to_string(), ..Default::default() }];
    let mut lines = vec![Vec::new()];
    for run in if runs.is_empty() { &whole[..] } else { runs } {
        let look: Look = (
            run.bold.unwrap_or(edit.bold),
            run.italic.unwrap_or(edit.italic),
            run.underline.unwrap_or(edit.underline),
            run.strikethrough.unwrap_or(edit.strikethrough),
            run.color.as_ref().or(edit.color.as_ref()).map(|c| c.to_lowercase()).unwrap_or_default(),
            (run.font_size.unwrap_or(edit.font_size) * 100.0).round() as i64,
        );
        for c in run.text.chars() {
            match c {
                '\n' => lines.push(Vec::new()),
                _ => lines.last_mut().expect("starts with one").push(look.clone()),
            }
        }
    }
    lines
}

/// Write the new text into the runs of a paragraph, line by line. Lines that did
/// not change are left alone. When there are more lines than before, the extra
/// ones go below the last line, but only if the lines before it are unchanged.
///
/// Returns the index of the last operation that now belongs to the paragraph,
/// or None when nothing was changed and the caller has to use the overlay.
fn apply_multi_run_rewrite(
    operations: &mut Vec<Operation>,
    runs: &[RunInfo],
    edit: &ParagraphEdit,
    fonts: &HashMap<String, FontMeta>,
) -> Result<Option<usize>> {
    let (original_text, new_text) = (edit.original_text.as_str(), edit.new_text.as_str());
    let Some(lines) = runs_per_line(runs, original_text) else {
        return Ok(None);
    };
    let old_lines: Vec<&str> = original_text.split('\n').collect();
    let new_lines: Vec<&str> = new_text.split('\n').collect();
    let last_line = lines.len() - 1;
    let has_extra_lines = new_lines.len() > lines.len();
    if has_extra_lines && (old_lines[..last_line] != new_lines[..last_line] || lines[last_line].is_empty()) {
        return Ok(None);
    }
    let new_line = |i: usize| new_lines.get(i).copied().unwrap_or("");
    if (0..lines.len()).any(|i| lines[i].is_empty() && !new_line(i).trim().is_empty()) {
        return Ok(None);
    }
    let font_of = |run: &RunInfo| {
        fonts.get(&run.font_name).ok_or_else(|| {
            AppError::Pdf(format!(
                "true-text: font '{}' vanished between collect+rewrite",
                run.font_name
            ))
        })
    };

    // Lines with a word that looks different are worked out first. When the app
    // knows how the words look, the overlay can draw what does not work here.
    let has_looks = !edit.runs.is_empty() || !edit.source_runs.is_empty();
    let old_looks = looks_per_line(edit, &edit.source_runs, original_text);
    let new_looks = looks_per_line(edit, &edit.runs, new_text);
    let mut planned: HashMap<usize, Vec<NewPiece>> = HashMap::new();
    for (i, range) in lines.iter().enumerate() {
        let pieces = &runs[range.clone()];
        let splices = has_extra_lines && i == last_line;
        if (!splices && old_lines[i] == new_line(i)) || !look_different(pieces) {
            continue;
        }
        let of_line = |looks: &'_ [Vec<Look>]| looks.get(i).cloned().unwrap_or_default();
        let (old_looks, new_looks) = (of_line(&old_looks), of_line(&new_looks));
        let looks = has_looks.then_some((old_looks.as_slice(), new_looks.as_slice()));
        let change = Change { old: old_lines[i], new: new_line(i), looks };
        let plan = match splices {
            true => None,
            false => plan_line(operations, pieces, &change, fonts)?,
        };
        match plan {
            Some(plan) => drop(planned.insert(i, plan)),
            None if has_looks => return Ok(None),
            None => {}
        }
    }

    let mut last_op = runs[runs.len() - 1].op_idx;
    for (i, range) in lines.iter().enumerate() {
        let splices = has_extra_lines && i == last_line;
        if range.is_empty() || (!splices && old_lines[i] == new_line(i)) {
            continue;
        }
        let pieces = &runs[range.clone()];
        if let Some(plan) = planned.remove(&i) {
            let new_text = plan.iter().filter(|p| p.text.is_some()).map(|p| p.op_idx);
            forget_actual_text(operations, &new_text.collect::<Vec<_>>());
            for piece in plan {
                write_piece(&mut operations[piece.op_idx], piece);
            }
            continue;
        }
        // Extra lines start below the first piece, so the text has to as well.
        let (changed, text) = if splices {
            (0, new_line(i))
        } else {
            first_changed_piece(pieces, old_lines[i], new_line(i))
        };
        let changed_ops: Vec<usize> = pieces[changed..].iter().map(|p| p.op_idx).collect();
        forget_actual_text(operations, &changed_ops);
        for piece in &pieces[changed + 1..] {
            replace_text_operand(&mut operations[piece.op_idx], piece.is_tj, Vec::new());
        }
        let piece = &pieces[changed];
        let meta = font_of(piece)?;
        if splices {
            let (_, spliced_to) = splice_multiline_replacement(
                operations,
                piece.op_idx,
                &new_lines[last_line..].join("\n"),
                meta,
                piece.font_size,
                piece.is_tj,
            )?;
            last_op += spliced_to - piece.op_idx;
        } else {
            let bytes = encode_text(text, meta)?;
            replace_text_operand(&mut operations[piece.op_idx], piece.is_tj, bytes);
        }
    }
    Ok(Some(last_op))
}

/// Marked content can say in `/ActualText` what its glyphs read as, which is
/// what search, copy and screen readers use. Once the glyphs are different it
/// is wrong, and it would still hold the old text.
fn forget_actual_text(operations: &mut [Operation], changed_ops: &[usize]) {
    let mut open: Vec<usize> = Vec::new();
    let mut outdated: Vec<usize> = Vec::new();
    for (idx, op) in operations.iter().enumerate() {
        match op.operator.as_str() {
            "BMC" | "BDC" => open.push(idx),
            "EMC" => {
                open.pop();
            }
            _ if !open.is_empty() && changed_ops.contains(&idx) => outdated.extend(&open),
            _ => {}
        }
    }
    for idx in outdated {
        if let Some(Object::Dictionary(properties)) = operations[idx].operands.get_mut(1) {
            properties.remove(b"ActualText");
        }
    }
}

fn replace_text_operand(op: &mut Operation, is_tj: bool, new_bytes: Vec<u8>) {
    if is_tj {
        let fmt = match op.operands.first() {
            Some(Object::String(_, f)) => *f,
            _ => lopdf::StringFormat::Literal,
        };
        op.operands = vec![Object::String(new_bytes, fmt)];
    } else {
        op.operands = vec![Object::Array(vec![Object::String(
            new_bytes,
            lopdf::StringFormat::Hexadecimal,
        )])];
    }
}

/// Decompress a PDF stream through its /Filter chain. Falls back to
/// a manual chain when lopdf's built-in `decompressed_content()`
/// errors — which happens on combinations like `[/ASCII85Decode
/// /FlateDecode]` that lopdf 0.32 doesn't handle natively.
///
/// Supports these filter tokens in chains of up to 4 stages:
///   - FlateDecode / Fl
///   - ASCII85Decode / A85
///   - ASCIIHexDecode / AHx
///
/// Unsupported filters (DCTDecode, CCITTFaxDecode, etc.) still error
/// — those encode raster images, not text content streams, so we
/// wouldn't try to decode them for rewrite anyway.
pub(super) fn decompress_stream(stream: &Stream) -> std::result::Result<Vec<u8>, String> {
    // Happy path — lopdf handles the common single-filter cases and
    // most pairs. Returns Ok on plain /FlateDecode, /ASCIIHexDecode,
    // and direct-bytes streams.
    if let Ok(data) = stream.decompressed_content() {
        return Ok(data);
    }
    // No /Filter key → the stream is already raw bytes. Common case
    // when we read back a stream we previously rewrote: the writer
    // strips /Filter because we emit uncompressed. Return content as-is.
    // Also covers originally-uncompressed streams that lopdf refuses
    // for unrelated reasons.
    let filters = match extract_filter_chain(&stream.dict) {
        Some(fs) if !fs.is_empty() => fs,
        _ => return Ok(stream.content.clone()),
    };
    // Fallback — walk the filter chain manually.
    let mut data = stream.content.clone();
    for (i, filter) in filters.iter().enumerate() {
        data = match filter.as_slice() {
            b"FlateDecode" | b"Fl" => {
                flate_decode(&data).map_err(|e| format!("stage {i} FlateDecode: {e}"))?
            }
            b"ASCII85Decode" | b"A85" => {
                ascii85_decode(&data).map_err(|e| format!("stage {i} ASCII85Decode: {e}"))?
            }
            b"ASCIIHexDecode" | b"AHx" => {
                ascii_hex_decode(&data).map_err(|e| format!("stage {i} ASCIIHexDecode: {e}"))?
            }
            other => {
                return Err(format!(
                    "unsupported filter /{} at chain stage {i}",
                    String::from_utf8_lossy(other)
                ))
            }
        };
    }
    Ok(data)
}

/// Extract the ordered /Filter list from a stream's dict. Handles the
/// single-Name case (`/Filter /FlateDecode`) and the array case
/// (`/Filter [ /ASCII85Decode /FlateDecode ]`).
fn extract_filter_chain(dict: &lopdf::Dictionary) -> Option<Vec<Vec<u8>>> {
    let f = dict.get(b"Filter").ok()?;
    match f {
        Object::Name(n) => Some(vec![n.clone()]),
        Object::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for it in items {
                if let Object::Name(n) = it {
                    out.push(n.clone());
                }
            }
            Some(out)
        }
        _ => None,
    }
}

/// zlib-inflate a buffer.
fn flate_decode(data: &[u8]) -> std::result::Result<Vec<u8>, String> {
    let mut out = Vec::new();
    ZlibDecoder::new(Cursor::new(data))
        .read_to_end(&mut out)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

/// Decode ASCII85 ("base85") per PDF 32000-1 §7.4.3. Terminates on the
/// `~>` sequence; tolerates whitespace inside the stream.
fn ascii85_decode(data: &[u8]) -> std::result::Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(data.len() * 4 / 5);
    let mut group: [u8; 5] = [0; 5];
    let mut glen = 0usize;
    for &b in data {
        // ~> terminates the stream.
        if b == b'~' {
            break;
        }
        // 'z' shortcut for all-zero 4-byte group.
        if glen == 0 && b == b'z' {
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        // Skip whitespace.
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0C) {
            continue;
        }
        if !(b'!'..=b'u').contains(&b) {
            return Err(format!("invalid ASCII85 byte 0x{b:02x}"));
        }
        group[glen] = b - b'!';
        glen += 1;
        if glen == 5 {
            let val: u32 = group[0] as u32 * 85u32.pow(4)
                + group[1] as u32 * 85u32.pow(3)
                + group[2] as u32 * 85u32.pow(2)
                + group[3] as u32 * 85
                + group[4] as u32;
            out.push((val >> 24) as u8);
            out.push((val >> 16) as u8);
            out.push((val >> 8) as u8);
            out.push(val as u8);
            glen = 0;
        }
    }
    if glen > 0 {
        // Final partial group: pad with 'u' (84), decode, truncate.
        for i in glen..5 {
            group[i] = 84;
        }
        let val: u32 = group[0] as u32 * 85u32.pow(4)
            + group[1] as u32 * 85u32.pow(3)
            + group[2] as u32 * 85u32.pow(2)
            + group[3] as u32 * 85
            + group[4] as u32;
        let bytes = [
            (val >> 24) as u8,
            (val >> 16) as u8,
            (val >> 8) as u8,
            val as u8,
        ];
        // A group of glen chars decodes to (glen - 1) bytes.
        out.extend_from_slice(&bytes[..glen.saturating_sub(1)]);
    }
    Ok(out)
}

/// Decode ASCII hex per PDF 32000-1 §7.4.2. Tolerates whitespace;
/// terminates on `>`.
fn ascii_hex_decode(data: &[u8]) -> std::result::Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(data.len() / 2);
    let mut nibble: Option<u8> = None;
    for &b in data {
        if b == b'>' {
            break;
        }
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0C) {
            continue;
        }
        let v = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => return Err(format!("invalid hex byte 0x{b:02x}")),
        };
        nibble = match nibble {
            Some(hi) => {
                out.push((hi << 4) | v);
                None
            }
            None => Some(v),
        };
    }
    if let Some(hi) = nibble {
        // Odd-nibble tail: treat missing low nibble as 0.
        out.push(hi << 4);
    }
    Ok(out)
}

/// Enumerate every `Tj` / `TJ` run on every page, returning the decoded
/// Unicode text per run. Returns `Vec<Vec<String>>` keyed by zero-based
/// page index (not 1-based lopdf index).
///
/// Intended for diagnostic / harness use — e.g. the `invoice_loop`
/// binary iterates this to exercise every text run in a corpus of
/// PDFs through the true-rewrite pipeline.
///
/// Pages where `collect_page_fonts` returns empty yield an empty Vec
/// (not an error — the caller decides what to do).
/// True when a decoded operation list carries an inline image marker.
/// `BI`/`ID`/`EI` are exclusively the inline-image operators (PDF 32000
/// 8.9.7); on well-formed content no other operator uses those names.
/// The presence of ANY of them means lopdf's decode either truncated at
/// the raw image bytes or mis-parsed them into garbage operations, so a
/// re-encode of this stream is unsafe (see the guard in
/// `rewrite_text_edits_in_place`).
pub(super) fn ops_contain_inline_image(ops: &[Operation]) -> bool {
    ops.iter()
        .any(|op| matches!(op.operator.as_str(), "BI" | "ID" | "EI"))
}

pub fn list_page_text_runs(original_bytes: &[u8]) -> Result<Vec<Vec<String>>> {
    let mut cursor = Cursor::new(original_bytes);
    let doc = Document::load_from(&mut cursor)
        .map_err(|e| AppError::Pdf(format!("list-runs: parse: {e}")))?;
    let pages = doc.get_pages();
    let mut sorted: Vec<(u32, ObjectId)> = pages.into_iter().collect();
    sorted.sort_by_key(|(idx, _)| *idx);

    let mut out: Vec<Vec<String>> = Vec::with_capacity(sorted.len());
    for (_, page_id) in sorted {
        let fonts = collect_page_fonts(&doc, page_id);
        let mut page_runs: Vec<String> = Vec::new();
        if fonts.is_empty() {
            out.push(page_runs);
            continue;
        }
        let content_ids = doc.get_page_contents(page_id);
        for content_id in content_ids {
            let Ok(stream_obj) = doc.get_object(content_id).and_then(Object::as_stream) else {
                continue;
            };
            let Ok(data) = decompress_stream(stream_obj) else {
                continue;
            };
            let Ok(content) = Content::decode(&data) else {
                continue;
            };
            let mut current_font: Option<String> = None;
            for op in &content.operations {
                match op.operator.as_str() {
                    "Tf" => {
                        if let Some(Object::Name(n)) = op.operands.first() {
                            current_font = Some(String::from_utf8_lossy(n).into_owned());
                        }
                    }
                    "Tj" => {
                        let Some(meta) = current_font.as_deref().and_then(|n| fonts.get(n)) else {
                            continue;
                        };
                        if let Some(Object::String(bytes, _)) = op.operands.first() {
                            let text = decode_text(bytes, meta);
                            if !text.is_empty() {
                                page_runs.push(text);
                            }
                        }
                    }
                    "TJ" => {
                        let Some(meta) = current_font.as_deref().and_then(|n| fonts.get(n)) else {
                            continue;
                        };
                        if let Some(Object::Array(items)) = op.operands.first() {
                            let mut combined = Vec::new();
                            for it in items {
                                if let Object::String(b, _) = it {
                                    combined.extend_from_slice(b);
                                }
                            }
                            let text = decode_text(&combined, meta);
                            if !text.is_empty() {
                                page_runs.push(text);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        out.push(page_runs);
    }
    Ok(out)
}

fn decode_text(bytes: &[u8], meta: &FontMeta) -> String {
    let mut out = String::new();
    // A malformed ToUnicode codespace (e.g. an odd-length `<F>`) can
    // yield code_width 0; without this guard the loop below never
    // advances `i` and spins forever. Treat width 0 as undecodable.
    let w = meta.code_width.max(1);
    let mut i = 0;
    while i + w <= bytes.len() {
        let code = &bytes[i..i + w];
        if let Some(s) = meta.forward_cmap.get(code) {
            out.push_str(s);
        }
        i += w;
    }
    out
}

fn extracted_text_match_key(text: &str) -> String {
    normalize_match_text(text, false)
}

fn loose_text_match_key(text: &str) -> String {
    normalize_match_text(text, true)
}

fn normalize_match_text(text: &str, loose: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_ws = false;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if is_ignored_extraction_char(ch) {
            continue;
        }
        if is_dash_like(ch) && loose && chars.peek().is_some_and(|next| next.is_whitespace()) {
            while chars.peek().is_some_and(|next| next.is_whitespace()) {
                chars.next();
            }
            in_ws = false;
            continue;
        }
        if ch == '\u{00A0}' || ch.is_whitespace() {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else if let Some(expanded) = ligature_expansion(ch) {
            out.push_str(expanded);
            in_ws = false;
        } else {
            push_normalized_match_char(&mut out, ch, loose);
            in_ws = false;
        }
    }
    out.trim().to_string()
}

fn text_matches_original(decoded: &str, original: &str) -> bool {
    if decoded == original {
        return true;
    }
    let decoded_key = extracted_text_match_key(decoded);
    !decoded_key.is_empty() && decoded_key == extracted_text_match_key(original)
}

fn is_ignored_extraction_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}' // soft hyphen
            | '\u{034F}' // combining grapheme joiner
            | '\u{061C}' // Arabic letter mark
            | '\u{180E}' // Mongolian vowel separator
            | '\u{200B}' // zero-width space
            | '\u{200C}' // zero-width non-joiner
            | '\u{200D}' // zero-width joiner
            | '\u{200E}' // LRM
            | '\u{200F}' // RLM
            | '\u{202A}'..='\u{202E}' // bidi embeddings/overrides
            | '\u{2060}' // word joiner
            | '\u{2066}'..='\u{2069}' // bidi isolates
            | '\u{FEFF}' // BOM / zero-width no-break space
    )
}

pub(super) fn ligature_expansion(ch: char) -> Option<&'static str> {
    match ch {
        '\u{FB00}' => Some("ff"),
        '\u{FB01}' => Some("fi"),
        '\u{FB02}' => Some("fl"),
        '\u{FB03}' => Some("ffi"),
        '\u{FB04}' => Some("ffl"),
        '\u{FB05}' | '\u{FB06}' => Some("st"),
        _ => None,
    }
}

fn is_dash_like(ch: char) -> bool {
    matches!(
        ch,
        '-' | '\u{2010}'
            | '\u{2011}'
            | '\u{2012}'
            | '\u{2013}'
            | '\u{2014}'
            | '\u{2015}'
            | '\u{2212}'
    )
}

fn push_normalized_match_char(out: &mut String, ch: char, loose: bool) {
    let canonical = match ch {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' | '\u{2032}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' | '\u{2033}' => '"',
        c if is_dash_like(c) => '-',
        _ => ch,
    };
    if loose {
        if let Some(expanded) = latin_expansion(canonical) {
            out.push_str(expanded);
        } else if let Some(folded) = latin_base_char(canonical) {
            out.push(folded);
        } else {
            for lower in canonical.to_lowercase() {
                out.push(lower);
            }
        }
    } else {
        out.push(canonical);
    }
}

fn latin_expansion(ch: char) -> Option<&'static str> {
    match ch {
        'Æ' | 'æ' => Some("ae"),
        'Œ' | 'œ' => Some("oe"),
        'ß' => Some("ss"),
        'Þ' | 'þ' => Some("th"),
        _ => None,
    }
}

fn latin_base_char(ch: char) -> Option<char> {
    Some(match ch {
        'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' | 'Ā' | 'Ă' | 'Ą' | 'à' | 'á' | 'â' | 'ã' | 'ä' | 'å'
        | 'ā' | 'ă' | 'ą' => 'a',
        'Ç' | 'Ć' | 'Ĉ' | 'Ċ' | 'Č' | 'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => 'c',
        'Ð' | 'Ď' | 'Đ' | 'ð' | 'ď' | 'đ' => 'd',
        'È' | 'É' | 'Ê' | 'Ë' | 'Ē' | 'Ĕ' | 'Ė' | 'Ę' | 'Ě' | 'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ'
        | 'ė' | 'ę' | 'ě' => 'e',
        'Ĝ' | 'Ğ' | 'Ġ' | 'Ģ' | 'ĝ' | 'ğ' | 'ġ' | 'ģ' => 'g',
        'Ĥ' | 'Ħ' | 'ĥ' | 'ħ' => 'h',
        'Ì' | 'Í' | 'Î' | 'Ï' | 'Ĩ' | 'Ī' | 'Ĭ' | 'Į' | 'İ' | 'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī'
        | 'ĭ' | 'į' | 'ı' => 'i',
        'Ĵ' | 'ĵ' => 'j',
        'Ķ' | 'ķ' => 'k',
        'Ĺ' | 'Ļ' | 'Ľ' | 'Ŀ' | 'Ł' | 'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => 'l',
        'Ñ' | 'Ń' | 'Ņ' | 'Ň' | 'ñ' | 'ń' | 'ņ' | 'ň' => 'n',
        'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' | 'Ō' | 'Ŏ' | 'Ő' | 'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø'
        | 'ō' | 'ŏ' | 'ő' => 'o',
        'Ŕ' | 'Ŗ' | 'Ř' | 'ŕ' | 'ŗ' | 'ř' => 'r',
        'Ś' | 'Ŝ' | 'Ş' | 'Š' | 'ś' | 'ŝ' | 'ş' | 'š' | 'ß' => 's',
        'Ţ' | 'Ť' | 'Ŧ' | 'ţ' | 'ť' | 'ŧ' => 't',
        'Ù' | 'Ú' | 'Û' | 'Ü' | 'Ũ' | 'Ū' | 'Ŭ' | 'Ů' | 'Ű' | 'Ų' | 'ù' | 'ú' | 'û' | 'ü' | 'ũ'
        | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => 'u',
        'Ŵ' | 'ŵ' => 'w',
        'Ý' | 'Ŷ' | 'Ÿ' | 'ý' | 'ÿ' | 'ŷ' => 'y',
        'Ź' | 'Ż' | 'Ž' | 'ź' | 'ż' | 'ž' => 'z',
        _ => return None,
    })
}

fn normalized_similarity(a: &str, b: &str) -> f32 {
    let a_len = a.chars().count();
    let b_len = b.chars().count();
    let max_len = a_len.max(b_len);
    if max_len == 0 {
        return 1.0;
    }
    let distance = levenshtein(a, b);
    1.0 - (distance as f32 / max_len as f32)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let b_chars: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    let mut cur = vec![0; b_chars.len() + 1];
    for (i, ca) in a.chars().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b_chars.iter().enumerate() {
            let cost = usize::from(ca != *cb);
            cur[j + 1] = (cur[j] + 1).min(prev[j + 1] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b_chars.len()]
}

fn token_overlap(a: &str, b: &str) -> f32 {
    let a_tokens: Vec<&str> = a
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    let b_tokens: Vec<&str> = b
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    if a_tokens.is_empty() || b_tokens.is_empty() {
        return 0.0;
    }
    let mut matched = 0usize;
    for token in &a_tokens {
        if b_tokens.iter().any(|other| other == token) {
            matched += 1;
        }
    }
    matched as f32 / a_tokens.len().max(b_tokens.len()) as f32
}

pub(super) fn encode_text(text: &str, meta: &FontMeta) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for ch in text.chars() {
        let Some(cid_bytes) = meta.reverse_cmap.get(&ch) else {
            return Err(AppError::Pdf(format!(
                "true-text: char {:?} (U+{:04X}) not in font's ToUnicode CMap",
                ch, ch as u32
            )));
        };
        out.extend_from_slice(cid_bytes);
    }
    Ok(out)
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use lopdf::dictionary;

    /// Documents the lopdf 0.32 hazard the inline-image guard exists
    /// for: a content stream with raw binary after `ID` decodes Ok but
    /// TRUNCATED (the text after the image is gone from the op list),
    /// and the detector flags it. If a future lopdf version starts
    /// round-tripping inline images, this test tells us the guard can
    /// be reconsidered.
    #[test]
    fn content_decode_truncates_at_inline_image_and_detector_flags_it() {
        let mut data: Vec<u8> = Vec::new();
        data.extend_from_slice(b"BT /F1 12 Tf 72 700 Td (before) Tj ET\n");
        data.extend_from_slice(b"BI /W 2 /H 2 /CS /RGB /BPC 8 ID ");
        data.extend_from_slice(&[
            0xFF, 0x00, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0, 0x01, 0x23,
        ]);
        data.extend_from_slice(b" EI\nBT /F1 12 Tf 72 650 Td (after) Tj ET\n");

        let count_tj_with = |ops: &[Operation], needle: &[u8]| {
            ops.iter()
                .filter(|op| op.operator == "Tj")
                .filter(|op| {
                    matches!(op.operands.first(), Some(Object::String(s, _)) if s == needle)
                })
                .count()
        };

        match Content::decode(&data) {
            Ok(content) => {
                // The detector must flag the stream regardless of how the
                // parser mangled it.
                assert!(
                    ops_contain_inline_image(&content.operations),
                    "detector missed the inline image in decoded ops: {:?}",
                    content
                        .operations
                        .iter()
                        .map(|o| o.operator.as_str())
                        .collect::<Vec<_>>()
                );
                // And this documents WHY the guard matters: the content
                // after the image did not survive the decode.
                assert_eq!(
                    count_tj_with(&content.operations, b"after"),
                    0,
                    "lopdf now preserves post-inline-image content; the \
                     refusal guard may be relaxable"
                );
                assert_eq!(count_tj_with(&content.operations, b"before"), 1);
            }
            Err(_) => {
                // An outright decode error is equally safe: the rewrite
                // path already maps it to Err -> overlay fallback.
            }
        }
    }

    /// End-to-end: a page whose content stream carries an inline image
    /// REFUSES the in-place rewrite (Err naming the construct) instead
    /// of silently truncating everything after the image. The caller
    /// maps this Err to the overlay fallback, which never re-encodes
    /// original streams.
    #[test]
    fn rewrite_refuses_page_with_inline_image() {
        use lopdf::dictionary;

        let mut doc = Document::with_version("1.7");
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        let mut data: Vec<u8> = Vec::new();
        data.extend_from_slice(b"BT /F1 12 Tf 72 700 Td (before) Tj ET\n");
        data.extend_from_slice(b"BI /W 2 /H 2 /CS /RGB /BPC 8 ID ");
        data.extend_from_slice(&[
            0xFF, 0x00, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0, 0x01, 0x23,
        ]);
        data.extend_from_slice(b" EI\nBT /F1 12 Tf 72 650 Td (after) Tj ET\n");
        let content_id = doc.add_object(Stream::new(dictionary! {}, data));
        let pages_id = doc.new_object_id();
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
            "Resources" => dictionary! {
                "Font" => dictionary! { "F1" => font_id },
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("save fixture");

        let mut model = EditModel::default();
        model.pages.entry(0).or_default().paragraphs.push(ParagraphEdit {
            paragraph_id: "p0".into(),
            original_text: "before".into(),
            new_text: "changed".into(),
            ..Default::default()
        });

        let err = rewrite_text_edits_in_place(&bytes, &model)
            .expect_err("must refuse, not truncate");
        let msg = format!("{err}");
        assert!(
            msg.contains("inline image"),
            "refusal must name the construct, got: {msg}"
        );
    }

    #[test]
    fn bfchar_parse_basic() {
        let cmap = b"
/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def
/CMapName /Adobe-Identity-UCS def
/CMapType 2 def
1 begincodespacerange
<0000> <FFFF>
endcodespacerange
3 beginbfchar
<0003> <0020>
<0048> <0048>
<0069> <0069>
endbfchar
endcmap";
        let (forward, reverse, width) = parse_tounicode_cmap(cmap);
        assert_eq!(width, 2);
        assert_eq!(forward.get(&vec![0x00, 0x03]), Some(&" ".to_string()));
        assert_eq!(forward.get(&vec![0x00, 0x48]), Some(&"H".to_string()));
        assert_eq!(reverse.get(&'H'), Some(&vec![0x00, 0x48]));
        assert_eq!(reverse.get(&'i'), Some(&vec![0x00, 0x69]));
    }

    #[test]
    fn bfrange_contiguous() {
        let cmap = b"
1 begincodespacerange <0000> <FFFF> endcodespacerange
1 beginbfrange
<0020> <0024> <0020>
endbfrange";
        let (_, reverse, _) = parse_tounicode_cmap(cmap);
        // 0x0020-0x0024 should map to U+0020-U+0024 (space through $).
        assert_eq!(reverse.get(&' '), Some(&vec![0x00, 0x20]));
        assert_eq!(reverse.get(&'!'), Some(&vec![0x00, 0x21]));
        assert_eq!(reverse.get(&'$'), Some(&vec![0x00, 0x24]));
    }

    #[test]
    fn bfrange_explicit_array() {
        let cmap = b"
1 begincodespacerange <0000> <FFFF> endcodespacerange
1 beginbfrange
<0080> <0082> [<20AC> <201A> <0192>]
endbfrange";
        let (_, reverse, _) = parse_tounicode_cmap(cmap);
        assert_eq!(reverse.get(&'\u{20AC}'), Some(&vec![0x00, 0x80])); // €
        assert_eq!(reverse.get(&'\u{201A}'), Some(&vec![0x00, 0x81])); // ‚
        assert_eq!(reverse.get(&'\u{0192}'), Some(&vec![0x00, 0x82])); // ƒ
    }

    #[test]
    fn encode_text_rejects_unmappable() {
        let mut reverse = HashMap::new();
        reverse.insert('a', vec![0x00, 0x61]);
        let meta = FontMeta {
            reverse_cmap: reverse,
            forward_cmap: HashMap::new(),
            code_width: 2,
            widths: HashMap::new(),
        };
        // 'a' maps, 'z' doesn't → error.
        assert!(encode_text("az", &meta).is_err());
        // Pure 'a' works.
        assert_eq!(encode_text("a", &meta).unwrap(), vec![0x00, 0x61]);
    }

    #[test]
    fn text_match_collapses_extraction_whitespace() {
        assert!(text_matches_original(
            "B  Errol Barrow - father of independence",
            "B Errol Barrow - father of independence"
        ));
        assert!(text_matches_original(
            "bar_001\u{00A0}\u{00A0}Culture\tWhich island?",
            "bar_001 Culture Which island?"
        ));
        assert!(!text_matches_original(
            "B  Errol Barrow - father of independence",
            "B Errol Barrow - father of freedom"
        ));
    }

    #[test]
    fn text_match_expands_ligatures_and_ignores_hidden_marks() {
        assert!(text_matches_original(
            "Of\u{FB01}ce co\u{00AD}operate",
            "Office cooperate"
        ));
        assert!(text_matches_original(
            "Left\u{200B}\u{200E}Right",
            "LeftRight"
        ));
        assert!(
            geometric_text_score(
                "Legacy hyphen-\nated paragraph",
                "Legacy hyphenated paragraph"
            ) >= 0.82
        );
    }

    #[test]
    fn true_rewrite_matches_pdfjs_collapsed_spaces() {
        use crate::live::model::BboxStruct;

        let pdf_text = "B  Errol Barrow - father of independence";
        let ui_original = "B Errol Barrow - father of independence";
        let edited = "B Errol Barrow - father of freedom";
        let mut forward: HashMap<Vec<u8>, String> = HashMap::new();
        let mut reverse: HashMap<char, Vec<u8>> = HashMap::new();
        for ch in format!("{pdf_text}{ui_original}{edited}").chars() {
            let code = ch as u8;
            forward.insert(vec![code], ch.to_string());
            reverse.insert(ch, vec![code]);
        }
        let meta = FontMeta {
            reverse_cmap: reverse,
            forward_cmap: forward,
            code_width: 1,
            widths: HashMap::new(),
        };
        let pdf_bytes = encode_text(pdf_text, &meta).unwrap();
        let mut fonts = HashMap::new();
        fonts.insert("F1".to_string(), meta);

        let mut ops = vec![
            Operation {
                operator: "Tf".into(),
                operands: vec![Object::Name(b"F1".to_vec()), Object::Real(11.0)],
            },
            Operation {
                operator: "Tj".into(),
                operands: vec![Object::String(pdf_bytes, lopdf::StringFormat::Literal)],
            },
        ];
        let edit = ParagraphEdit {
            paragraph_id: "p_0_58_269".into(),
            bbox: BboxStruct {
                x: 58.0,
                y: 269.0,
                width: 240.0,
                height: 14.0,
            },
            mask_bbox: None,
            original_text: ui_original.into(),
            new_text: edited.into(),
            font_size: 11.0,
            color: None,
            background_color: None,
            font_family: None,
            bold: false,
            italic: false,
            underline: false,
            strikethrough: false,
            align: None,
            line_height: None,
            item_indices: vec![],
            item_original_texts: vec![],
            position_delta: None,
            runs: vec![],
            source_runs: vec![],
        };

        assert!(try_rewrite_run(&mut ops, &edit, &fonts, AROUND_HERE, &Transforms::default()).unwrap());
        let meta = fonts.get("F1").unwrap();
        let Some(Object::String(bytes, _)) = ops[1].operands.first() else {
            panic!("rewritten Tj missing string operand");
        };
        assert_eq!(decode_text(bytes, meta), edited);
    }

    #[test]
    fn true_rewrite_uses_geometry_for_close_legacy_text() {
        use crate::live::model::BboxStruct;

        let pdf_text = "B Errol Barrow - father of independance";
        let ui_original = "B Errol Barrow - father of independence";
        let edited = "B Errol Barrow - national hero";
        let mut forward: HashMap<Vec<u8>, String> = HashMap::new();
        let mut reverse: HashMap<char, Vec<u8>> = HashMap::new();
        for ch in format!("{pdf_text}{ui_original}{edited}").chars() {
            let code = ch as u8;
            forward.insert(vec![code], ch.to_string());
            reverse.insert(ch, vec![code]);
        }
        let meta = FontMeta {
            reverse_cmap: reverse,
            forward_cmap: forward,
            code_width: 1,
            widths: HashMap::new(),
        };
        let pdf_bytes = encode_text(pdf_text, &meta).unwrap();
        let mut fonts = HashMap::new();
        fonts.insert("F1".to_string(), meta);

        let mut ops = vec![
            Operation {
                operator: "BT".into(),
                operands: vec![],
            },
            Operation {
                operator: "Tf".into(),
                operands: vec![Object::Name(b"F1".to_vec()), Object::Real(11.0)],
            },
            Operation {
                operator: "Tm".into(),
                operands: vec![
                    Object::Integer(1),
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Integer(1),
                    Object::Real(58.0),
                    Object::Real(514.0),
                ],
            },
            Operation {
                operator: "Tj".into(),
                operands: vec![Object::String(pdf_bytes, lopdf::StringFormat::Literal)],
            },
            Operation {
                operator: "ET".into(),
                operands: vec![],
            },
        ];
        let edit = ParagraphEdit {
            paragraph_id: "p_0_58_269".into(),
            bbox: BboxStruct {
                x: 58.0,
                y: 269.0,
                width: 240.0,
                height: 14.0,
            },
            mask_bbox: None,
            original_text: ui_original.into(),
            new_text: edited.into(),
            font_size: 11.0,
            color: None,
            background_color: None,
            font_family: None,
            bold: false,
            italic: false,
            underline: false,
            strikethrough: false,
            align: None,
            line_height: None,
            item_indices: vec![],
            item_original_texts: vec![],
            position_delta: None,
            runs: vec![],
            source_runs: vec![],
        };

        assert!(try_rewrite_run(&mut ops, &edit, &fonts, AROUND_HERE, &Transforms::default()).unwrap());
        let meta = fonts.get("F1").unwrap();
        let Some(Object::String(bytes, _)) = ops[3].operands.first() else {
            panic!("rewritten geometry Tj missing string operand");
        };
        assert_eq!(decode_text(bytes, meta), edited);
    }

    #[test]
    fn geometry_rewrite_refuses_ambiguous_close_matches() {
        use crate::live::model::BboxStruct;

        let original = "Total due amount";
        let edited = "Total due balance";
        let first = "Total due amoumt";
        let second = "Total due amound";
        let mut forward: HashMap<Vec<u8>, String> = HashMap::new();
        let mut reverse: HashMap<char, Vec<u8>> = HashMap::new();
        for ch in format!("{original}{edited}{first}{second}").chars() {
            let code = ch as u8;
            forward.insert(vec![code], ch.to_string());
            reverse.insert(ch, vec![code]);
        }
        let meta = FontMeta {
            reverse_cmap: reverse,
            forward_cmap: forward,
            code_width: 1,
            widths: HashMap::new(),
        };
        let first_bytes = encode_text(first, &meta).unwrap();
        let second_bytes = encode_text(second, &meta).unwrap();
        let mut fonts = HashMap::new();
        fonts.insert("F1".to_string(), meta);

        let mut ops = vec![
            Operation {
                operator: "BT".into(),
                operands: vec![],
            },
            Operation {
                operator: "Tf".into(),
                operands: vec![Object::Name(b"F1".to_vec()), Object::Real(12.0)],
            },
            Operation {
                operator: "Tm".into(),
                operands: vec![
                    Object::Integer(1),
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Integer(1),
                    Object::Real(72.0),
                    Object::Real(700.0),
                ],
            },
            Operation {
                operator: "Tj".into(),
                operands: vec![Object::String(first_bytes, lopdf::StringFormat::Literal)],
            },
            Operation {
                operator: "Tm".into(),
                operands: vec![
                    Object::Integer(1),
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Integer(1),
                    Object::Real(74.0),
                    Object::Real(701.0),
                ],
            },
            Operation {
                operator: "Tj".into(),
                operands: vec![Object::String(second_bytes, lopdf::StringFormat::Literal)],
            },
            Operation {
                operator: "ET".into(),
                operands: vec![],
            },
        ];
        let edit = ParagraphEdit {
            paragraph_id: "p_0_72_80".into(),
            bbox: BboxStruct {
                x: 72.0,
                y: 80.0,
                width: 140.0,
                height: 20.0,
            },
            mask_bbox: None,
            original_text: original.into(),
            new_text: edited.into(),
            font_size: 12.0,
            color: None,
            background_color: None,
            font_family: None,
            bold: false,
            italic: false,
            underline: false,
            strikethrough: false,
            align: None,
            line_height: None,
            item_indices: vec![],
            item_original_texts: vec![],
            position_delta: None,
            runs: vec![],
            source_runs: vec![],
        };

        assert!(!try_rewrite_run(&mut ops, &edit, &fonts, AROUND_HERE, &Transforms::default()).unwrap());
        let meta = fonts.get("F1").unwrap();
        let Some(Object::String(bytes, _)) = ops[3].operands.first() else {
            panic!("first ambiguous Tj missing string operand");
        };
        assert_eq!(decode_text(bytes, meta), first);
    }

    #[test]
    fn splice_multiline_emits_td_between_tj_runs() {
        // Build a tiny FontMeta covering 'a'..='z', '0'..='9', ' '.
        let mut forward: HashMap<Vec<u8>, String> = HashMap::new();
        let mut reverse: HashMap<char, Vec<u8>> = HashMap::new();
        let chars: Vec<char> = ('a'..='z')
            .chain('0'..='9')
            .chain([' '].iter().copied())
            .collect();
        for (i, ch) in chars.iter().enumerate() {
            // Codes 0x0030..= for printable, packed into 2 bytes.
            let code = 0x0030u16 + i as u16;
            let bytes = vec![(code >> 8) as u8, (code & 0xFF) as u8];
            forward.insert(bytes.clone(), ch.to_string());
            reverse.insert(*ch, bytes);
        }
        let meta = FontMeta {
            reverse_cmap: reverse,
            forward_cmap: forward,
            code_width: 2,
            widths: HashMap::new(),
        };

        // Build a content stream: Tf F1 12 / Tj <encode("hello")>
        let hello_bytes = encode_text("hello", &meta).unwrap();
        let mut ops = vec![
            Operation {
                operator: "Tf".into(),
                operands: vec![Object::Name(b"F1".to_vec()), Object::Real(12.0)],
            },
            Operation {
                operator: "Tj".into(),
                operands: vec![Object::String(
                    hello_bytes,
                    lopdf::StringFormat::Hexadecimal,
                )],
            },
        ];

        // Splice "hello\nworld\n123" at idx=1 with font_size 12.
        let span =
            splice_multiline_replacement(&mut ops, 1, "hello\nworld\n123", &meta, 12.0, true)
                .unwrap();

        // Expected ops vec layout:
        //   [0] Tf F1 12
        //   [1] Tj "hello"               (rewritten, was the matched op)
        //   [2] Td 0 -14.4               (-leading, 12 * 1.2)
        //   [3] Tj "world"
        //   [4] Td 0 -14.4
        //   [5] Tj "123"
        //   [6] Td 0 28.8                (back to the first line)
        // span = (1, 6)
        assert_eq!(span, (1, 6), "expected (1, 6), got {:?}", span);
        assert_eq!(ops.len(), 7, "expected 7 ops total, got {}", ops.len());
        assert_eq!(ops[2].operator, "Td");
        assert_eq!(ops[3].operator, "Tj");
        assert_eq!(ops[4].operator, "Td");
        assert_eq!(ops[5].operator, "Tj");

        // Verify the splice's Td translation: 0, -14.4 (12 * 1.2).
        if let [Object::Real(tx), Object::Real(ty)] = ops[2].operands.as_slice() {
            assert!((tx - 0.0).abs() < 0.001);
            assert!(
                (ty - -14.4).abs() < 0.01,
                "expected -14.4 leading, got {}",
                ty
            );
        } else {
            panic!("Td operands not Real, Real");
        }

        // Round-trip: decode each Tj and confirm the lines.
        let mut decoded_lines: Vec<String> = Vec::new();
        for op in &ops {
            if op.operator == "Tj" {
                if let Some(Object::String(b, _)) = op.operands.first() {
                    decoded_lines.push(decode_text(b, &meta));
                }
            }
        }
        assert_eq!(decoded_lines, vec!["hello", "world", "123"]);
    }

    const AROUND_HERE: Reach = Reach { page_height: Some(792.0), letters: AROUND };

    fn real(values: &[f32]) -> Vec<Object> {
        values.iter().map(|v| Object::Real(*v)).collect()
    }

    pub(in crate::pdf_engine) fn operation(operator: &str, operands: Vec<Object>) -> Operation {
        Operation {
            operator: operator.into(),
            operands,
        }
    }

    fn pieces_edit(original: &str, new: &str, font_size: f32) -> ParagraphEdit {
        ParagraphEdit {
            paragraph_id: "p0".into(),
            bbox: crate::live::model::BboxStruct {
                x: 72.0,
                y: 80.0,
                width: 300.0,
                height: 40.0,
            },
            mask_bbox: None,
            original_text: original.into(),
            new_text: new.into(),
            font_size,
            color: None,
            background_color: None,
            font_family: None,
            bold: false,
            italic: false,
            underline: false,
            strikethrough: false,
            align: None,
            line_height: None,
            item_indices: vec![],
            item_original_texts: vec![],
            position_delta: None,
            runs: vec![],
            source_runs: vec![],
        }
    }

    /// Two lines, each in two pieces, at size 1 with the size in the matrix.
    fn scaled_pieces(meta: &FontMeta) -> Vec<Operation> {
        let mut ops = vec![operation("BT", vec![])];
        for (x, y, text) in [
            (72.0, 700.0, "First"),
            (100.0, 700.0, " line"),
            (72.0, 686.0, "Second"),
            (110.0, 686.0, "line"),
        ] {
            ops.push(operation(
                "Tf",
                vec![Object::Name(b"F1".to_vec()), Object::Real(1.0)],
            ));
            ops.push(operation("Tm", real(&[11.0, 0.0, 0.0, 11.0, x, y])));
            ops.push(tj_op(meta, text));
        }
        ops.push(operation("ET", vec![]));
        ops
    }

    fn shown(ops: &[Operation], fonts: &HashMap<String, FontMeta>) -> Vec<String> {
        collect_runs(ops, fonts, &Transforms::default())
            .into_iter()
            .map(|run| run.decoded)
            .collect()
    }

    #[test]
    fn an_edit_keeps_every_line_in_its_own_place() {
        let fonts = HashMap::from([("F1".to_string(), single_byte_latin_meta())]);
        let mut ops = scaled_pieces(&fonts["F1"]);
        let before = ops.len();
        let edit = pieces_edit("First line\nSecond line", "First line\nSecond lines here", 11.0);
        assert!(
            try_rewrite_run(&mut ops, &edit, &fonts, AROUND_HERE, &Transforms::default()).unwrap()
        );
        assert_eq!(shown(&ops, &fonts), vec!["First", " line", "Second", "lines here"]);
        // The size did not change, so there is no new Tf around the text.
        assert_eq!(ops.len(), before);
    }

    #[test]
    fn a_change_at_a_gap_between_pieces_moves_to_the_piece_before_it() {
        let fonts = HashMap::from([("F1".to_string(), single_byte_latin_meta())]);
        let mut ops = scaled_pieces(&fonts["F1"]);
        let edit = pieces_edit("First line\nSecond line", "First line\nSecondary line", 11.0);
        assert!(
            try_rewrite_run(&mut ops, &edit, &fonts, AROUND_HERE, &Transforms::default()).unwrap()
        );
        assert_eq!(shown(&ops, &fonts), vec!["First", " line", "Secondary line", ""]);
    }

    #[test]
    fn text_after_a_ligature_is_not_hidden_behind_its_label() {
        let start = Transforms { page: [1.0, 0.0, 0.0, 1.0, 72.0, 700.0], ..Default::default() };
        let mut meta = single_byte_latin_meta();
        meta.forward_cmap.insert(vec![0xFB], "\u{FB01}".into());
        let fonts = HashMap::from([("F1".to_string(), meta)]);
        let label = || {
            let mut properties = lopdf::Dictionary::new();
            properties.set("ActualText", Object::string_literal("fi"));
            properties.set("MCID", Object::Integer(3));
            operation("BDC", vec![Object::Name(b"Span".to_vec()), Object::Dictionary(properties)])
        };
        let page = |fonts: &HashMap<String, FontMeta>| {
            vec![
                operation("BT", vec![]),
                operation("Tf", vec![Object::Name(b"F1".to_vec()), Object::Real(11.0)]),
                tj_op(&fonts["F1"], "to "),
                label(),
                operation("Tj", vec![Object::String(vec![0xFB], lopdf::StringFormat::Hexadecimal)]),
                operation("EMC", vec![]),
                tj_op(&fonts["F1"], "ll it"),
                operation("ET", vec![]),
            ]
        };
        let has_label = |ops: &[Operation]| match &ops[3].operands[1] {
            Object::Dictionary(d) => {
                assert!(d.has(b"MCID"));
                d.has(b"ActualText")
            }
            other => panic!("expected properties, got {other:?}"),
        };

        // A change after the ligature leaves it alone.
        let mut ops = page(&fonts);
        let edit = pieces_edit("to fill it", "to fill it now", 11.0);
        assert!(
            try_rewrite_run(&mut ops, &edit, &fonts, AROUND_HERE, &start).unwrap()
        );
        assert_eq!(shown(&ops, &fonts), vec!["to ", "\u{FB01}", "ll it now"]);
        assert!(has_label(&ops));

        // A change in or before it takes the label away with the glyph.
        let mut ops = page(&fonts);
        let edit = pieces_edit("to fill it", "to pull it", 11.0);
        assert!(
            try_rewrite_run(&mut ops, &edit, &fonts, AROUND_HERE, &start).unwrap()
        );
        assert_eq!(shown(&ops, &fonts), vec!["to ", "pull it", ""]);
        assert!(!has_label(&ops));
    }

    #[test]
    fn extra_lines_are_written_below_the_last_line() {
        let fonts = HashMap::from([("F1".to_string(), single_byte_latin_meta())]);
        let mut ops = scaled_pieces(&fonts["F1"]);
        let edit = pieces_edit(
            "First line\nSecond line",
            "First line\nSecond line goes\non and\non",
            11.0,
        );
        assert!(
            try_rewrite_run(&mut ops, &edit, &fonts, AROUND_HERE, &Transforms::default()).unwrap()
        );
        assert_eq!(
            shown(&ops, &fonts),
            vec!["First", " line", "Second line goes", "on and", "on", ""]
        );
        let drops: Vec<f64> = ops
            .iter()
            .filter(|op| op.operator == "Td")
            .filter_map(|op| object_to_f64(&op.operands[1]))
            .collect();
        assert_eq!(drops.len(), 3);
        assert!((drops[0] + 1.2).abs() < 0.001, "got {drops:?}");
        assert!(drops.iter().sum::<f64>().abs() < 0.001, "got {drops:?}");

        // With a change further up as well, the overlay has to do it.
        let mut ops = scaled_pieces(&fonts["F1"]);
        let runs = collect_runs(&ops, &fonts, &Transforms::default());
        let changed = apply_multi_run_rewrite(
            &mut ops,
            &runs,
            &pieces_edit("First line\nSecond line", "First new line\nSecond\nline", 11.0),
            &fonts,
        );
        assert_eq!(changed.unwrap(), None);
    }

    #[test]
    fn the_same_text_on_another_line_is_left_alone() {
        let fonts = HashMap::from([("F1".to_string(), single_byte_latin_meta())]);
        let row = |y: f32| {
            [operation("Tm", real(&[11.0, 0.0, 0.0, 11.0, 72.0, y])), tj_op(&fonts["F1"], "Total")]
        };
        let mut ops = vec![
            operation("BT", vec![]),
            operation("Tf", vec![Object::Name(b"F1".to_vec()), Object::Real(1.0)]),
        ];
        // The last one is what an old version of the app drew over the second.
        ops.extend([700.0, 686.8, 673.6, 688.4].into_iter().flat_map(row));
        ops.push(operation("ET", vec![]));

        let mut edit = pieces_edit("Total", "Sum", 11.0);
        edit.bbox = crate::live::model::BboxStruct {
            x: 72.0,
            y: 792.0 - 686.8 - 11.0,
            width: 26.0,
            height: 11.0,
        };
        let start = Transforms::default();
        for letters in [NEAR, AROUND] {
            let mut ops = ops.clone();
            let reach = Reach { page_height: Some(792.0), letters };
            assert!(try_rewrite_run(&mut ops, &edit, &fonts, reach, &start).unwrap());
            assert_eq!(shown(&ops, &fonts), ["Total", "Sum", "Total", "Total"]);
            assert!(strip_stale_overlay_runs(&mut ops, &fonts, &[&edit], 792.0, &start));
            assert_eq!(shown(&ops, &fonts), ["Total", "Sum", "Total", ""]);
        }

        // Nothing like it where the edit is: the overlay has to do it.
        edit.bbox.y = 400.0;
        assert!(!try_rewrite_run(&mut ops, &edit, &fonts, AROUND_HERE, &start).unwrap());
    }

    #[test]
    fn text_on_a_turned_page_is_found_and_moved_where_it_is_shown() {
        let fonts = HashMap::from([("F1".to_string(), single_byte_latin_meta())]);
        let mut doc = Document::with_version("1.7");
        let page = doc.add_object(dictionary! {
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Rotate" => 90,
        });
        let frame = PageFrame::of(&doc, page);
        // Written sideways, so that it is upright on the turned page: 200 from
        // the left and 100 from the top.
        let mut ops = vec![
            operation("BT", vec![]),
            operation("Tf", vec![Object::Name(b"F1".to_vec()), Object::Real(11.0)]),
            operation("Tm", real(&[0.0, 1.0, -1.0, 0.0, 100.0, 200.0])),
            tj_op(&fonts["F1"], "Upright"),
            operation("ET", vec![]),
        ];
        let mut edit = pieces_edit("Upright", "Moved", 11.0);
        edit.bbox =
            crate::live::model::BboxStruct { x: 200.0, y: 89.0, width: 40.0, height: 11.0 };
        edit.position_delta = Some(crate::live::model::PositionDelta { dx: 30.0, dy: 5.0 });
        let reach = Reach { page_height: frame.map(|f| f.height as f32), letters: NEAR };
        assert!(try_rewrite_run(&mut ops, &edit, &fonts, reach, &Transforms::on(frame)).unwrap());
        assert_eq!(shown(&ops, &fonts), ["Moved"]);
        // Text runs along the shown page, so its own units need no turning.
        assert_eq!(ops[3].operands, real(&[30.0, -5.0]));
    }

    #[test]
    fn size_and_move_follow_the_scale_of_the_text() {
        let fonts = HashMap::from([("F1".to_string(), single_byte_latin_meta())]);
        // The page transform halves everything, in a stream before this one.
        let start = Transforms::default().after(
            &[operation("cm", real(&[0.5, 0.0, 0.0, 0.5, 0.0, 0.0]))],
            1,
        );
        let mut ops = vec![
            operation("BT", vec![]),
            operation("Tf", vec![Object::Name(b"F1".to_vec()), Object::Real(1.0)]),
            operation("Tm", real(&[20.0, 0.0, 0.0, 20.0, 144.0, 1400.0])),
            tj_op(&fonts["F1"], "Heading"),
            operation("ET", vec![]),
        ];
        // 10 on the page becomes 15, and the text moves 30 right and 5 down.
        let mut edit = pieces_edit("Heading", "Heading", 15.0);
        edit.position_delta = Some(crate::live::model::PositionDelta { dx: 30.0, dy: 5.0 });
        assert!(try_rewrite_run(&mut ops, &edit, &fonts, AROUND_HERE, &start).unwrap());
        let sizes: Vec<f64> = ops
            .iter()
            .filter(|op| op.operator == "Tf")
            .filter_map(|op| object_to_f64(&op.operands[1]))
            .collect();
        assert_eq!(sizes, vec![1.0, 1.5, 1.0]);
        let moves: Vec<(f64, f64)> = ops
            .iter()
            .filter(|op| op.operator == "Td")
            .filter_map(|op| Some((object_to_f64(&op.operands[0])?, object_to_f64(&op.operands[1])?)))
            .collect();
        assert!(
            moves.iter().any(|(x, y)| (x - 3.0).abs() < 0.001 && (y + 0.5).abs() < 0.001),
            "got {moves:?}"
        );
        let total = moves.iter().fold((0.0, 0.0), |sum, m| (sum.0 + m.0, sum.1 + m.1));
        assert!(total.0.abs() < 0.001 && total.1.abs() < 0.001, "got {moves:?}");
    }

    #[test]
    fn splice_multiline_handles_empty_lines() {
        // Confirm that a paragraph with consecutive newlines splits into
        // empty Tj operands rather than dropping or merging the lines.
        let mut forward: HashMap<Vec<u8>, String> = HashMap::new();
        let mut reverse: HashMap<char, Vec<u8>> = HashMap::new();
        for (i, ch) in ('a'..='z').enumerate() {
            let code = 0x0030u16 + i as u16;
            let bytes = vec![(code >> 8) as u8, (code & 0xFF) as u8];
            forward.insert(bytes.clone(), ch.to_string());
            reverse.insert(ch, bytes);
        }
        let meta = FontMeta {
            reverse_cmap: reverse,
            forward_cmap: forward,
            code_width: 2,
            widths: HashMap::new(),
        };
        let mut ops = vec![
            Operation {
                operator: "Tf".into(),
                operands: vec![Object::Name(b"F1".to_vec()), Object::Real(10.0)],
            },
            Operation {
                operator: "Tj".into(),
                operands: vec![Object::String(
                    encode_text("aaa", &meta).unwrap(),
                    lopdf::StringFormat::Hexadecimal,
                )],
            },
        ];
        // "aaa\n\nbbb" — empty middle line.
        let span =
            splice_multiline_replacement(&mut ops, 1, "aaa\n\nbbb", &meta, 10.0, true).unwrap();
        // Layout: [0] Tf, [1] Tj "aaa", [2] Td, [3] Tj "", [4] Td, [5] Tj "bbb", [6] Td
        assert_eq!(span, (1, 6));
        assert_eq!(ops.len(), 7);
        if let Some(Object::String(b, _)) = ops[3].operands.first() {
            assert!(
                b.is_empty(),
                "middle empty-line Tj should have empty operand"
            );
        } else {
            panic!("ops[3] not a Tj string");
        }
    }

    #[test]
    fn true_rewrite_wraps_text_with_font_size_and_fill_color() {
        use crate::live::model::BboxStruct;

        let mut forward: HashMap<Vec<u8>, String> = HashMap::new();
        let mut reverse: HashMap<char, Vec<u8>> = HashMap::new();
        for ch in "oldnew ".chars() {
            let code = ch as u8;
            forward.insert(vec![code], ch.to_string());
            reverse.insert(ch, vec![code]);
        }
        let meta = FontMeta {
            reverse_cmap: reverse,
            forward_cmap: forward,
            code_width: 1,
            widths: HashMap::new(),
        };
        let mut fonts = HashMap::new();
        fonts.insert("F1".to_string(), meta);

        let mut ops = vec![
            Operation {
                operator: "Tf".into(),
                operands: vec![Object::Name(b"F1".to_vec()), Object::Real(12.0)],
            },
            Operation {
                operator: "g".into(),
                operands: vec![Object::Real(0.0)],
            },
            Operation {
                operator: "Tj".into(),
                operands: vec![Object::String(
                    b"old".to_vec(),
                    lopdf::StringFormat::Literal,
                )],
            },
        ];

        let edit = ParagraphEdit {
            paragraph_id: "p0".into(),
            bbox: BboxStruct {
                x: 0.0,
                y: 0.0,
                width: 120.0,
                height: 24.0,
            },
            mask_bbox: None,
            original_text: "old".into(),
            new_text: "new".into(),
            font_size: 44.0,
            color: Some("#b91c1c".into()),
            background_color: None,
            font_family: None,
            bold: false,
            italic: false,
            underline: false,
            strikethrough: false,
            align: None,
            line_height: None,
            item_indices: vec![],
            item_original_texts: vec![],
            position_delta: None,
            runs: vec![],
            source_runs: vec![],
        };

        assert!(try_rewrite_run(&mut ops, &edit, &fonts, AROUND_HERE, &Transforms::default()).unwrap());
        let encoded = ops
            .iter()
            .map(|op| op.operator.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            encoded,
            vec!["Tf", "g", "Tf", "Td", "rg", "Tj", "Td", "Tf", "g"]
        );
        assert!(
            matches!(ops[2].operands.as_slice(), [Object::Name(n), Object::Real(s)] if n.as_slice() == b"F1" && (*s - 44.0).abs() < 0.01)
        );
        assert!(
            matches!(ops[3].operands.as_slice(), [Object::Integer(0), Object::Real(y)] if (*y + 32.0).abs() < 0.01)
        );
        assert!(
            matches!(ops[4].operands.as_slice(), [Object::Real(r), Object::Real(g), Object::Real(b)] if (*r - 185.0 / 255.0).abs() < 0.01 && (*g - 28.0 / 255.0).abs() < 0.01 && (*b - 28.0 / 255.0).abs() < 0.01)
        );
        assert!(
            matches!(ops[6].operands.as_slice(), [Object::Integer(0), Object::Real(y)] if (*y - 32.0).abs() < 0.01)
        );
        assert!(
            matches!(ops[7].operands.as_slice(), [Object::Name(n), Object::Real(s)] if n.as_slice() == b"F1" && (*s - 12.0).abs() < 0.01)
        );
        assert!(
            matches!(ops[8].operands.as_slice(), [Object::Real(v)] if (*v - 0.0).abs() < 0.001)
        );
    }

    #[test]
    fn decode_round_trips_via_reverse_map() {
        // Build a tiny CMap with bidirectional entries.
        let mut forward = HashMap::new();
        let mut reverse = HashMap::new();
        for (cid, ch) in &[(0x0048, 'H'), (0x0069, 'i')] {
            let bytes = vec![(*cid >> 8) as u8, (*cid & 0xFF) as u8];
            forward.insert(bytes.clone(), ch.to_string());
            reverse.insert(*ch, bytes);
        }
        let meta = FontMeta {
            reverse_cmap: reverse,
            forward_cmap: forward,
            code_width: 2,
            widths: HashMap::new(),
        };
        // Encode 'Hi' → [0, 0x48, 0, 0x69] → decode → "Hi".
        let encoded = encode_text("Hi", &meta).unwrap();
        assert_eq!(encoded, vec![0x00, 0x48, 0x00, 0x69]);
        assert_eq!(decode_text(&encoded, &meta), "Hi");
    }

    /// Font, start on the page and text of each piece of a line after an edit in
    /// place. `None` when the overlay has to do it.
    pub(in crate::pdf_engine) fn line_after(
        mut ops: Vec<Operation>,
        edit: &ParagraphEdit,
        fonts: &HashMap<String, FontMeta>,
    ) -> Option<Vec<(String, f32, String)>> {
        let runs = collect_runs(&ops, fonts, &Transforms::default());
        apply_multi_run_rewrite(&mut ops, &runs, edit, fonts).unwrap()?;
        let mut pen = 0.0;
        let mut out = Vec::new();
        for run in collect_runs(&ops, fonts, &Transforms::default()) {
            if let Some(place) = run.place.filter(|p| p.exact) {
                pen = place.x;
            }
            let moves: f32 = match &ops[run.op_idx].operands[0] {
                Object::Array(items) => items.iter().filter_map(object_to_f64).sum::<f64>() as f32,
                _ => 0.0,
            };
            pen -= moves * run.font_size / 1000.0;
            let start = (pen * 100.0).round() / 100.0;
            for c in run.decoded.chars() {
                pen += fonts[&run.font_name].widths[&c] * run.font_size / 1000.0;
                pen += if c == ' ' { run.setting.word_space } else { 0.0 };
            }
            if !run.decoded.is_empty() {
                out.push((run.font_name, start, run.decoded));
            }
        }
        Some(out)
    }

    pub(in crate::pdf_engine) fn single_byte_latin_meta() -> FontMeta {
        let mut forward = HashMap::new();
        let mut reverse = HashMap::new();
        for code in 0x20u8..=0x7eu8 {
            let ch = code as char;
            forward.insert(vec![code], ch.to_string());
            reverse.insert(ch, vec![code]);
        }
        FontMeta {
            reverse_cmap: reverse,
            forward_cmap: forward,
            code_width: 1,
            widths: HashMap::new(),
        }
    }

    fn tj_op(meta: &FontMeta, s: &str) -> Operation {
        Operation {
            operator: "Tj".into(),
            operands: vec![Object::String(
                encode_text(s, meta).unwrap(),
                lopdf::StringFormat::Literal,
            )],
        }
    }

    // Regression: a dense page that decodes to thousands of short Tj
    // runs (e.g. caribbean-star-linearized.pdf: ~2400 runs) must not send
    // the multi-run matcher into an O(runs^3) scan. Before the end-loop
    // length bound this hung for minutes; it must now return in well
    // under a second whether or not a match exists.
    #[test]
    fn multi_run_scan_is_bounded_on_dense_page() {
        use std::time::{Duration, Instant};

        let meta = single_byte_latin_meta();
        let mut fonts = HashMap::new();
        fonts.insert("F1".to_string(), meta);
        let meta_ref = fonts.get("F1").unwrap();

        // 3000 single-character runs — no window of them spells the
        // target, so the matcher must scan and bail without matching.
        let mut ops = vec![Operation {
            operator: "Tf".into(),
            operands: vec![Object::Name(b"F1".to_vec()), Object::Real(10.0)],
        }];
        for i in 0..3000usize {
            let ch = ((b'a' + (i % 26) as u8) as char).to_string();
            ops.push(tj_op(&meta_ref, &ch));
        }

        let edit = ParagraphEdit {
            paragraph_id: "p_dense".into(),
            bbox: crate::live::model::BboxStruct {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 12.0,
            },
            mask_bbox: None,
            original_text: "this exact phrase appears nowhere in the runs".into(),
            new_text: "replacement".into(),
            font_size: 10.0,
            color: None,
            background_color: None,
            font_family: None,
            bold: false,
            italic: false,
            underline: false,
            strikethrough: false,
            align: None,
            line_height: None,
            item_indices: vec![],
            item_original_texts: vec![],
            position_delta: None,
            runs: vec![],
            source_runs: vec![],
        };

        let start = Instant::now();
        let got = try_rewrite_multi_run(&mut ops, &edit, &fonts, AROUND_HERE, &Transforms::default()).unwrap();
        let elapsed = start.elapsed();
        assert!(got.is_none(), "no window should match the absent phrase");
        // The bounded scan is O(runs × original_len) ≈ a few hundred K
        // ops here — well under a second even on a debug build. The
        // pre-fix O(runs³) was 27e9 ops (minutes to hours), so a 10s
        // ceiling separates fixed from regressed without flaking.
        assert!(
            elapsed < Duration::from_secs(10),
            "multi-run scan took {elapsed:?} on 3000 runs — O(n^3) regression",
        );
    }

    // The length bound must not break legitimate multi-run matches:
    // a paragraph split across several consecutive Tj runs still gets
    // located and rewritten.
    #[test]
    fn multi_run_still_matches_split_paragraph() {
        let meta = single_byte_latin_meta();
        let mut fonts = HashMap::new();
        fonts.insert("F1".to_string(), meta);
        let meta_ref = fonts.get("F1").unwrap();

        let mut ops = vec![Operation {
            operator: "Tf".into(),
            operands: vec![Object::Name(b"F1".to_vec()), Object::Real(10.0)],
        }];
        // Noise runs, then the target split across three runs, then more noise.
        for _ in 0..50 {
            ops.push(tj_op(&meta_ref, "x"));
        }
        ops.push(tj_op(&meta_ref, "Hello "));
        ops.push(tj_op(&meta_ref, "brave "));
        ops.push(tj_op(&meta_ref, "world"));
        for _ in 0..50 {
            ops.push(tj_op(&meta_ref, "y"));
        }

        let edit = ParagraphEdit {
            paragraph_id: "p_split".into(),
            bbox: crate::live::model::BboxStruct {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 12.0,
            },
            mask_bbox: None,
            original_text: "Hello brave world".into(),
            new_text: "Goodbye".into(),
            font_size: 10.0,
            color: None,
            background_color: None,
            font_family: None,
            bold: false,
            italic: false,
            underline: false,
            strikethrough: false,
            align: None,
            line_height: None,
            item_indices: vec![],
            item_original_texts: vec![],
            position_delta: None,
            runs: vec![],
            source_runs: vec![],
        };

        let got = try_rewrite_multi_run(&mut ops, &edit, &fonts, AROUND_HERE, &Transforms::default()).unwrap();
        assert!(got.is_some(), "consecutive-run paragraph should still match");
    }
}

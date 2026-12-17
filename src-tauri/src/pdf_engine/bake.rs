//! Bake path — drives the incremental-update writer from an
//! [`EditModel`](crate::live::EditModel).
//!
//! # S5 — zero-edit fast path
//!
//! An empty EditModel bakes via [`crate::pdf_engine::write_incremental`]
//! with no patches: output prefix is byte-identical to input, plus a
//! minimal xref/trailer increment. Signatures preserved.
//!
//! # S5.5-P1 — mask-only overlay
//!
//! Non-empty EditModels emit one overlay content-stream per edited
//! page. Each `ParagraphEdit` contributes a filled rectangle covering
//! its bbox — the "whiteout" visual effect that hides the original
//! glyphs underneath. Fill color comes from `edit.background_color`
//! (parsed as `#RRGGBB` or a limited set of named colors) and
//! defaults to white when absent.
//!
//! # Text
//!
//! The overlay also draws the replacement text. [`super::draw_fonts`] picks the
//! fonts: the one the page already has, the same one installed on this computer,
//! or a similar one, letter by letter.
//!
//! Emitted content stream per page (concatenation of per-paragraph
//! mask + text blocks, each wrapped in a save/restore to isolate
//! graphics state):
//!
//! ```text
//! q
//! 1 1 1 rg               % mask fill — white default
//! 50 720 100 14 re       % bbox: x y w h in PDF points (origin bottom-left)
//! f
//! 0 0 0 rg               % text fill — black default
//! BT
//! /Ovl0 12 Tf            % Helvetica at 12pt
//! 1 0 0 1 50 722 Tm      % text matrix — baseline at (50, 722)
//! (Replacement text) Tj  % draw
//! ET
//! Q
//! ```
//!
//! # S5.5-P3 — coordinate conversion + compression
//!
//! `bake_edit_model` now reads `/MediaBox` from each edited page
//! via lopdf and converts `ParagraphEdit.bbox` from the frontend's
//! top-left CSS convention to PDF's bottom-left convention
//! internally. Callers pass CSS-space bboxes as-is — no manual
//! conversion required. The writer also Flate-compresses overlay
//! streams by default, shrinking per-page increments ~2×.

use crate::error::AppError;
use crate::commands::font::{usable_fonts, FontInfo};
use crate::live::{EditModel, ParagraphEdit, TextAlign};
use crate::pdf_engine::draw_fonts::{is_invisible, Chooser, PageFaces, Wanted};
use crate::pdf_engine::page_frame::PageFrame;
use crate::pdf_engine::types::{IncrementalPatch, WriteSummary};
use crate::pdf_engine::writer::write_incremental;
use crate::Result;
use lopdf::{Document, ObjectId};
use satchel_core::fallback::record;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Write};

/// Bake an [`EditModel`] into a new PDF via incremental update.
///
/// Returns `(bytes, summary)`. Empty EditModels take the zero-edit
/// fast path; non-empty ones build per-page mask-overlay streams and
/// route through `write_incremental`.
pub fn bake_edit_model(
    original_bytes: &[u8],
    model: &EditModel,
) -> Result<(Vec<u8>, WriteSummary)> {
    let paragraph_count: usize = model.pages.values().map(|p| p.paragraphs.len()).sum();

    if paragraph_count == 0 {
        // Fast path: no edits → empty incremental update, identical
        // to S2's identity round-trip. Signatures preserved.
        return write_incremental(original_bytes, &[]);
    }

    // Build one patch per page that has edits. Pages with no edits
    // aren't touched — keeps the incremental as small as possible.
    // Sorted by page_index so the xref ordering is deterministic
    // across runs (nice for diffs + testing).
    let mut page_indices: Vec<u32> = model
        .pages
        .iter()
        .filter(|(_, pe)| !pe.paragraphs.is_empty())
        .map(|(idx, _)| *idx)
        .collect();
    page_indices.sort_unstable();

    // Without a readable document the boxes are taken as page coordinates. The
    // writer needs to read it as well, so this is only for what can still be
    // saved that way.
    let doc = match Document::load_from(&mut Cursor::new(original_bytes)) {
        Ok(doc) => Some(doc),
        Err(e) => {
            record(
                "geometry.page_height_unavailable",
                format!("page-height parse failed; bboxes used as PDF-space without conversion: {e}"),
            );
            None
        }
    };
    let page_ids = doc.as_ref().map(Document::get_pages).unwrap_or_default();
    let mut without_size: Vec<String> = Vec::new();

    let mut patches: Vec<IncrementalPatch> = Vec::with_capacity(page_indices.len());
    for page_idx in page_indices {
        let page_edits = model
            .pages
            .get(&page_idx)
            .expect("present — filtered above");
        let page = doc.as_ref().and_then(|doc| Some((doc, *page_ids.get(&(page_idx + 1))?)));
        let frame = page.map(|(doc, id)| {
            PageFrame::turned(doc, id, page_edits.rotation).unwrap_or_else(|| {
                without_size.push((page_idx + 1).to_string());
                PageFrame::plain(792.0)
            })
        });
        // The app measures from the top left of the page as it is shown.
        let converted: Vec<ParagraphEdit> = page_edits
            .paragraphs
            .iter()
            .map(|e| convert_edit_bbox_to_pdf_space(e, frame.map(|f| f.height as f32)))
            .collect();

        let fallback = resolve_family(model.fallback_font.as_deref());
        let faces = choose_faces(&converted, page, &usable_fonts, fallback)?;
        let mut overlay_stream = draw_edits(&converted, &faces);
        if let Some(frame) = frame.filter(|f| !f.is_plain()) {
            let turn: Vec<String> = frame.to_page().iter().map(|n| fmt_real(*n as f32)).collect();
            overlay_stream.splice(0..0, format!("q\n{} cm\n", turn.join(" ")).into_bytes());
            overlay_stream.extend_from_slice(b"Q\n");
        }

        patches.push(IncrementalPatch {
            page_index: page_idx,
            overlay_stream,
            inject_helvetica_font_as: None,
            inject_standard14_fonts: faces.built_in,
            inject_embedded_fonts: faces.embedded,
            shared_fonts: faces.shared,
            // Production path compresses. Integration tests that
            // need to grep stream contents construct IncrementalPatch
            // directly with this flag off.
            compress_overlay: true,
            removed_object_ids: vec![],
        });
    }

    if !without_size.is_empty() {
        let suffix = if without_size.len() > 8 { ", …" } else { "" };
        record(
            "geometry.media_box_default",
            format!(
                "{} page(s) with missing/unreadable MediaBox (pages {}{suffix}); defaulting height to 792pt (US Letter)",
                without_size.len(),
                without_size.iter().take(8).cloned().collect::<Vec<_>>().join(", ")
            ),
        );
    }
    write_incremental(original_bytes, &patches)
}

/// Flip a `ParagraphEdit.bbox` from CSS top-left to PDF bottom-left,
/// given the page height in points. Returns the edit unchanged when
/// `page_height` is `None` (we don't know the height, so we can't
/// convert — pass through and let the caller cope).
fn convert_edit_bbox_to_pdf_space(edit: &ParagraphEdit, page_height: Option<f32>) -> ParagraphEdit {
    match page_height {
        Some(h) => {
            let mut out = edit.clone();
            out.bbox.y = h - (edit.bbox.y + edit.bbox.height);
            if let Some(mask_bbox) = out.mask_bbox.as_mut() {
                mask_bbox.y = h - (mask_bbox.y + mask_bbox.height);
            }
            out
        }
        None => edit.clone(),
    }
}

/// G3-extended: which Standard 14 family did the user pick?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Family {
    Helvetica,
    Times,
    Courier,
}

/// The built-in family closest to a font name: "Times New Roman" → Times,
/// "Andale Mono" → Courier, anything else → Helvetica.
///
/// Only the first name of a list counts. Lists of sans fonts all end in
/// "sans-serif", which is not a serif font either.
pub(super) fn resolve_family(font_family: Option<&str>) -> Family {
    const TYPEWRITER: [&str; 7] =
        ["courier", "mono", "consolas", "menlo", "inconsolata", "fixed", "typewriter"];
    const SERIF: [&str; 14] = [
        "times", "serif", "roman", "georgia", "cambria", "garamond", "palatino", "bookman",
        "book antiqua", "baskerville", "caslon", "didot", "minion", "constantia",
    ];
    let name = primary_family(font_family.unwrap_or("")).to_ascii_lowercase();
    if TYPEWRITER.iter().any(|word| name.contains(word)) && !name.contains("monotype") {
        Family::Courier
    } else if SERIF.iter().any(|word| name.contains(word)) && !name.contains("sans") {
        Family::Times
    } else {
        Family::Helvetica
    }
}

/// Primary family from a possibly-CSS-stack family string:
/// `'Verdanq', -apple-system, Helvetica` → `Verdanq`.
///
/// The `font.substituted` detail format `requested='…'` is read by the app
/// (saveDegradations.ts severityForArea), so it has to be the bare name: a list
/// starts with a quote of its own.
pub(super) fn primary_family(family: &str) -> &str {
    family
        .split(',')
        .next()
        .unwrap_or("")
        .trim()
        .trim_matches(|c| c == '\'' || c == '"')
}

/// Resolve an optional color spec with a recorded degradation when a
/// spec WAS provided but doesn't parse. A missing spec is the
/// designed default (white mask / black text) — no record.
fn resolve_color_or_default(
    spec: Option<&str>,
    default: (f32, f32, f32),
    paragraph_id: &str,
    which: &str,
) -> (f32, f32, f32) {
    match spec {
        None => default,
        Some(s) => match parse_color(Some(s)) {
            Some(c) => c,
            None => {
                record(
                    "color.parse_failed_default",
                    format!("{which} color '{s}' unparseable for paragraph {paragraph_id}; using default"),
                );
                default
            }
        },
    }
}

type Color = (f32, f32, f32);

/// How a letter looks, apart from its font.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Look {
    bold: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
    size: f32,
    color: Color,
}

/// A letter and the font that draws it.
#[derive(Debug, Clone, Copy)]
struct Letter {
    c: char,
    face: usize,
    look: Look,
    width: f32,
}

type Line = Vec<Letter>;

fn width_of(letters: &[Letter]) -> f32 {
    letters.iter().map(|l| l.width).sum()
}

/// The replacement text in pieces that look the same.
fn styled_text(edit: &ParagraphEdit) -> Vec<(Look, &str)> {
    let color = |spec: Option<&str>| {
        resolve_color_or_default(spec, (0.0, 0.0, 0.0), &edit.paragraph_id, "text")
    };
    let whole = Look {
        bold: edit.bold,
        italic: edit.italic,
        underline: edit.underline,
        strikethrough: edit.strikethrough,
        size: edit.font_size,
        color: color(edit.color.as_deref()),
    };
    if edit.runs.is_empty() {
        return vec![(whole, &edit.new_text)];
    }
    let of_run = |run: &crate::live::StyledRun| Look {
        bold: run.bold.unwrap_or(whole.bold),
        italic: run.italic.unwrap_or(whole.italic),
        underline: run.underline.unwrap_or(whole.underline),
        strikethrough: run.strikethrough.unwrap_or(whole.strikethrough),
        size: run.font_size.filter(|s| s.is_finite() && *s > 0.0).unwrap_or(whole.size),
        color: run.color.as_deref().map_or(whole.color, |c| color(Some(c))),
    };
    edit.runs.iter().map(|run| (of_run(run), run.text.as_str())).collect()
}

/// Picks the fonts for everything that is drawn on one page.
fn choose_faces(
    edits: &[ParagraphEdit],
    page: Option<(&Document, ObjectId)>,
    installed: &dyn Fn() -> Vec<FontInfo>,
    fallback: Family,
) -> Result<PageFaces> {
    let mut chooser = Chooser::new(page, installed);
    chooser.fallback = fallback;
    for (i, edit) in edits.iter().enumerate() {
        let mut styles: BTreeMap<(bool, bool), BTreeSet<char>> = BTreeMap::new();
        for (look, text) in styled_text(edit) {
            let letters = text.chars().filter(|c| !is_invisible(*c));
            styles.entry((look.bold, look.italic)).or_default().extend(letters);
        }
        for ((bold, italic), letters) in styles.into_iter().filter(|(_, l)| !l.is_empty()) {
            let wanted = Wanted {
                edit: i,
                paragraph: &edit.paragraph_id,
                family: edit.font_family.as_deref().unwrap_or(""),
                bold,
                italic,
                letters,
            };
            // The app reads the letters from this message, see
            // `undrawableLetters` in pdfEngineBake.ts.
            chooser.choose(&wanted).map_err(|missing| {
                let codes: Vec<String> =
                    missing.iter().map(|c| format!("U+{:04X}", u32::from(*c))).collect();
                AppError::Pdf(format!(
                    "no font can draw {} in paragraph {}",
                    codes.join(" "),
                    edit.paragraph_id
                ))
            })?;
        }
    }
    chooser.finish()
}

/// One block per edit: cover the old text, draw the new.
fn draw_edits(edits: &[ParagraphEdit], faces: &PageFaces) -> Vec<u8> {
    let mut out = Vec::with_capacity(edits.len() * 160);
    for (i, edit) in edits.iter().enumerate() {
        draw_edit(&mut out, i, edit, faces).expect("writing to memory does not fail");
    }
    out
}

/// Same with built-in Helvetica for everything, and whether it drew any text.
#[cfg(test)]
fn build_overlay_stream(edits: &[ParagraphEdit], resource: &str) -> (Vec<u8>, bool) {
    let stream = draw_edits(edits, &PageFaces::helvetica_as(resource));
    let drew_text = String::from_utf8_lossy(&stream).contains("BT\n");
    (stream, drew_text)
}

/// Puts the text in lines, with a font for every letter.
fn set_in_lines(index: usize, edit: &ParagraphEdit, faces: &PageFaces) -> Vec<Line> {
    let mut lines: Vec<Line> = vec![Vec::new()];
    let mut dropped = 0;
    for (look, text) in styled_text(edit) {
        for c in text.chars() {
            if c == '\n' {
                lines.push(Vec::new());
                continue;
            }
            if is_invisible(c) {
                continue;
            }
            let line = lines.last_mut().expect("starts with one");
            // A space stays in the font before it, which keeps words together.
            let before = line.last().filter(|l| c == ' ' && l.look == look).map(|l| l.face);
            let face = before
                .filter(|face| faces.faces[*face].glyph(c).is_some())
                .or_else(|| faces.face_for(index, look.bold, look.italic, c));
            match face.and_then(|face| Some((face, faces.faces[face].glyph(c)?.1))) {
                Some((face, width)) => {
                    line.push(Letter { c, face, look, width: width * look.size / 1000.0 });
                }
                None => dropped += 1,
            }
        }
    }
    if dropped > 0 {
        // `choose_faces` refuses such text, so this is a bug when it happens.
        record(
            "encoding.char_dropped",
            format!("paragraph {}: {dropped} characters have no font and were dropped", edit.paragraph_id),
        );
    }
    if edit.runs.is_empty() {
        return lines;
    }
    lines.iter().flat_map(|line| wrap(line, edit.bbox.width)).collect()
}

/// Breaks a line at spaces so that it fits.
fn wrap(line: &[Letter], width: f32) -> Vec<Line> {
    // The screen measures with a font of its own, so a hair over still fits.
    let room = width * 1.02 + 1.0;
    let mut out = Vec::new();
    let mut rest = line;
    loop {
        let mut used = 0.0;
        let over = rest.iter().position(|l| {
            used += l.width;
            used > room && l.c != ' '
        });
        let first_word = rest.iter().position(|l| l.c != ' ').unwrap_or(0);
        let space = over.and_then(|over| {
            let before = rest[..over].iter().rposition(|l| l.c == ' ').filter(|at| *at > first_word);
            // One word longer than the line stays whole.
            before.or_else(|| rest[over..].iter().position(|l| l.c == ' ').map(|at| over + at))
        });
        let Some(space) = space else {
            out.push(rest.to_vec());
            return out;
        };
        let end = rest[..space].iter().rposition(|l| l.c != ' ').map_or(0, |at| at + 1);
        out.push(rest[..end].to_vec());
        let next = rest[space..].iter().position(|l| l.c != ' ').map_or(rest.len(), |at| space + at);
        rest = &rest[next..];
        if rest.is_empty() {
            return out;
        }
    }
}

/// Writes one edit: a box over the old text, then the new text.
fn draw_edit(
    out: &mut Vec<u8>,
    index: usize,
    edit: &ParagraphEdit,
    faces: &PageFaces,
) -> std::io::Result<()> {
    let rgb = |(r, g, b): Color| format!("{} {} {}", fmt_real(r), fmt_real(g), fmt_real(b));
    let cover = resolve_color_or_default(
        edit.background_color.as_deref(),
        (1.0, 1.0, 1.0),
        &edit.paragraph_id,
        "background",
    );
    // Add Text boxes pass a zero-sized maskBbox, as there is nothing to cover.
    let mask = edit.mask_bbox.as_ref().unwrap_or(&edit.bbox);
    writeln!(out, "q")?;
    writeln!(out, "{} rg", rgb(cover))?;
    writeln!(
        out,
        "{} {} {} {} re",
        fmt_real(mask.x),
        fmt_real(mask.y),
        fmt_real(mask.width),
        fmt_real(mask.height)
    )?;
    writeln!(out, "f")?;

    let lines = set_in_lines(index, edit, faces);
    let Some(last_text) = lines.iter().rposition(|line| !line.is_empty()) else {
        return writeln!(out, "Q");
    };

    // A drag moves the text, not the box over the old text. It is measured with
    // y down, as on the screen.
    let (dx, dy) = edit.position_delta.as_ref().map_or((0.0, 0.0), |d| (d.dx, d.dy));
    let (left, top) = (edit.bbox.x + dx, edit.bbox.y + edit.bbox.height - dy);
    let align = edit.align.unwrap_or(TextAlign::Left);
    let spacing = edit.line_height.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(1.2);

    /// Where a line goes, and how much wider its spaces get.
    struct Place {
        x: f32,
        y: f32,
        extra: f32,
    }
    let mut places: Vec<Place> = Vec::with_capacity(lines.len());
    let mut y = top;
    for (i, line) in lines.iter().enumerate() {
        let size = line.iter().map(|l| l.look.size).reduce(f32::max).unwrap_or(edit.font_size);
        // The app's boxes start one font size above the first baseline.
        y -= if i == 0 { size } else { size * spacing };
        let natural = width_of(line);
        let room = edit.bbox.width - natural;
        let spaces = line.iter().filter(|l| l.c == ' ').count();
        let justified = align == TextAlign::Justify && i < last_text && room > 0.0 && natural > 0.0;
        if justified && spaces == 0 {
            record(
                "layout.justify_no_spaces",
                format!(
                    "paragraph {}: justified line {i} has no spaces; rendered left-aligned",
                    edit.paragraph_id
                ),
            );
        }
        let extra = if justified && spaces > 0 { room / spaces as f32 } else { 0.0 };
        let x = left
            + match align {
                TextAlign::Right => room,
                TextAlign::Center => room / 2.0,
                _ => 0.0,
            };
        places.push(Place { x, y, extra });
    }

    // Clipped to the box, made larger where the text needs it: nothing is ever
    // cut off.
    let (mut x0, mut x1) = (left, left + edit.bbox.width);
    let mut y0 = edit.bbox.y - dy;
    for (line, place) in lines.iter().zip(&places).filter(|(line, _)| !line.is_empty()) {
        let size = line.iter().map(|l| l.look.size).fold(0.0, f32::max);
        let overhang = if line.iter().any(|l| l.look.italic) { size * 0.25 } else { 0.0 };
        x0 = x0.min(place.x);
        x1 = x1.max(place.x + width_of(line) + overhang);
        y0 = y0.min(place.y - size * 0.3);
    }
    writeln!(out, "q")?;
    writeln!(
        out,
        "{} {} {} {} re",
        fmt_real(x0),
        fmt_real(y0),
        fmt_real(x1 - x0),
        fmt_real(top - y0)
    )?;
    writeln!(out, "W")?;
    writeln!(out, "n")?;

    let mut color = lines.iter().flatten().next().expect("has text").look.color;
    writeln!(out, "{} rg", rgb(color))?;
    writeln!(out, "BT")?;
    let mut font: Option<(usize, f32)> = None;
    let (mut spacing_now, mut thick) = (0.0, false);
    // Lines under and through the text: from, baseline, width and look.
    let mut rules: Vec<(f32, f32, f32, Look)> = Vec::new();
    for (line, place) in lines.iter().zip(&places) {
        let mut x = place.x;
        for piece in line.chunk_by(|a, b| a.face == b.face && a.look == b.look) {
            let (face, look) = (&faces.faces[piece[0].face], piece[0].look);
            if font != Some((piece[0].face, look.size)) {
                font = Some((piece[0].face, look.size));
                writeln!(out, "/{} {} Tf", face.resource, fmt_real(look.size))?;
            }
            if look.color != color {
                color = look.color;
                writeln!(out, "{} rg", rgb(color))?;
            }
            if face.embolden {
                // Bold without a bold font: the outline is drawn as well.
                writeln!(out, "{} RG {} w 2 Tr", rgb(color), fmt_real(look.size / 30.0))?;
            } else if thick {
                writeln!(out, "0 Tr")?;
            }
            thick = face.embolden;
            let spacing = if face.one_byte { place.extra } else { 0.0 };
            if spacing != spacing_now {
                spacing_now = spacing;
                writeln!(out, "{} Tw", fmt_real(spacing))?;
            }
            let slant = if face.skew { 0.21 } else { 0.0 };
            writeln!(
                out,
                "1 0 {} 1 {} {} Tm",
                fmt_real(slant),
                fmt_real(x),
                fmt_real(place.y)
            )?;
            // Word spacing only works on one-byte spaces; elsewhere the space
            // itself is followed by a move.
            let codes = |letters: &[Letter]| -> Vec<u8> {
                letters.iter().filter_map(|l| face.glyph(l.c)).flat_map(|(code, _)| code.to_vec()).collect()
            };
            let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02X}")).collect::<String>();
            if face.one_byte {
                out.push(b'(');
                out.extend_from_slice(&escape_pdf_string(&codes(piece)));
                out.extend_from_slice(b") Tj\n");
            } else if place.extra == 0.0 {
                writeln!(out, "<{}> Tj", hex(&codes(piece)))?;
            } else {
                let step = fmt_real(-place.extra * 1000.0 / look.size);
                let words: Vec<String> =
                    piece.split_inclusive(|l| l.c == ' ').map(|word| {
                        let spaced = word.last().is_some_and(|l| l.c == ' ');
                        format!("<{}>{}", hex(&codes(word)), if spaced { &step } else { "" })
                    }).collect();
                writeln!(out, "[{}] TJ", words.concat())?;
            }
            let spaces = piece.iter().filter(|l| l.c == ' ').count();
            let width = width_of(piece) + place.extra * spaces as f32;
            if look.underline || look.strikethrough {
                match rules.last_mut() {
                    Some((from, at, wide, same))
                        if *same == look && *at == place.y && (*from + *wide - x).abs() < 0.01 =>
                    {
                        *wide += width;
                    }
                    _ => rules.push((x, place.y, width, look)),
                }
            }
            x += width;
        }
    }
    if spacing_now != 0.0 {
        writeln!(out, "0 Tw")?;
    }
    if thick {
        writeln!(out, "0 Tr")?;
    }
    writeln!(out, "ET")?;

    let mut pen: Option<(f32, Color)> = None;
    for (x, y, width, look) in rules {
        if pen != Some((look.size, look.color)) {
            pen = Some((look.size, look.color));
            writeln!(out, "{} w", fmt_real((look.size / 16.0).max(0.5)))?;
            writeln!(out, "{} RG", rgb(look.color))?;
        }
        let under = look.underline.then_some(y - look.size * 0.12);
        let through = look.strikethrough.then_some(y + look.size * 0.32);
        for y in under.into_iter().chain(through) {
            let (from, to, y) = (fmt_real(x), fmt_real(x + width), fmt_real(y));
            writeln!(out, "{from} {y} m {to} {y} l S")?;
        }
    }
    writeln!(out, "Q")?;
    writeln!(out, "Q")
}

/// Encode a Rust string to WinAnsiEncoding bytes. Characters outside
/// the encoding map (CJK, emoji, etc.) are dropped rather than
/// replaced with `?` — a missing glyph is less confusing than a
/// placeholder that looks intentional. Callers checking for an empty
/// result can decide whether to fall back to the pd-lib text path.
///
/// WinAnsiEncoding is PDF's flavor of Windows-1252: ASCII (0x20-0x7E)
/// plus a Latin-1 upper range with a few extra glyphs (Euro sign,
/// smart quotes) at positions 0x80-0x9F. We map the overlap with
/// Unicode directly; everything outside is skipped.
pub(super) fn encode_winansi(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for c in s.chars() {
        let cp = c as u32;
        if (0x20..=0x7E).contains(&cp) {
            out.push(cp as u8);
        } else if (0xA0..=0xFF).contains(&cp) {
            // Latin-1 supplement passes through unchanged.
            out.push(cp as u8);
        } else {
            // Handful of Windows-1252 specials (€, smart quotes,
            // em/en dashes). Mapping by codepoint keeps the table
            // compact and easy to audit.
            let mapped: Option<u8> = match c {
                '\u{20AC}' => Some(0x80), // €
                '\u{201A}' => Some(0x82), // ‚
                '\u{0192}' => Some(0x83), // ƒ
                '\u{201E}' => Some(0x84), // „
                '\u{2026}' => Some(0x85), // …
                '\u{2020}' => Some(0x86), // †
                '\u{2021}' => Some(0x87), // ‡
                '\u{02C6}' => Some(0x88), // ˆ
                '\u{2030}' => Some(0x89), // ‰
                '\u{0160}' => Some(0x8A), // Š
                '\u{2039}' => Some(0x8B), // ‹
                '\u{0152}' => Some(0x8C), // Œ
                '\u{017D}' => Some(0x8E), // Ž
                '\u{2018}' => Some(0x91), // '
                '\u{2019}' => Some(0x92), // '
                '\u{201C}' => Some(0x93), // "
                '\u{201D}' => Some(0x94), // "
                '\u{2022}' => Some(0x95), // •
                '\u{2013}' => Some(0x96), // –
                '\u{2014}' => Some(0x97), // —
                '\u{02DC}' => Some(0x98), // ˜
                '\u{2122}' => Some(0x99), // ™
                '\u{0161}' => Some(0x9A), // š
                '\u{203A}' => Some(0x9B), // ›
                '\u{0153}' => Some(0x9C), // œ
                '\u{017E}' => Some(0x9E), // ž
                '\u{0178}' => Some(0x9F), // Ÿ
                _ => None,
            };
            if let Some(b) = mapped {
                out.push(b);
            }
            // Unmappable characters are silently dropped (see fn doc).
        }
    }
    out
}

/// Escape bytes for inclusion inside a PDF literal string (the
/// `(…)` form). Per PDF spec §7.3.4.2, we must escape `(` / `)` /
/// `\`. Non-printables get octal-escaped for robustness across
/// whitespace-sensitive parsers.
fn escape_pdf_string(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 8);
    for &b in bytes {
        match b {
            b'(' | b')' | b'\\' => {
                out.push(b'\\');
                out.push(b);
            }
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            0x20..=0x7E => out.push(b),
            // Printable Latin-1 range: emit raw. PDF readers
            // interpret these per the font's encoding (WinAnsi in
            // our case).
            0xA0..=0xFF => out.push(b),
            // 0x80-0x9F are the Windows-1252 special slots; pass
            // through as raw bytes too.
            0x80..=0x9F => out.push(b),
            _ => {
                // Non-printable control chars: octal escape.
                out.extend_from_slice(format!("\\{:03o}", b).as_bytes());
            }
        }
    }
    out
}

/// Helvetica AFM glyph widths (Adobe Type 1, PostScript names) mapped
/// onto WinAnsiEncoding byte slots. Values are in 1/1000 em — multiply
/// by `font_size` and divide by 1000 to get a width in PDF points.
///
/// These numbers match the AFM Adobe ships with Helvetica, which is
/// what every PDF reader (Acrobat, Foxit, pdfjs) uses to compute glyph
/// widths when the font isn't embedded. Same numbers → same visual
/// placement when the baked overlay re-renders.
///
/// Slots not present in WinAnsiEncoding (or not in Helvetica's glyph
/// set) default to 500 — a neutral middle width that minimizes
/// alignment error for unexpected bytes.
const HELVETICA_WINANSI_WIDTHS: [u16; 256] = build_helvetica_widths();

const fn build_helvetica_widths() -> [u16; 256] {
    let mut w = [500u16; 256];
    // Whitespace + ASCII printable range.
    w[0x20] = 278; // space
    w[0x21] = 278; // !
    w[0x22] = 355; // "
    w[0x23] = 556; // #
    w[0x24] = 556; // $
    w[0x25] = 889; // %
    w[0x26] = 667; // &
    w[0x27] = 191; // '
    w[0x28] = 333; // (
    w[0x29] = 333; // )
    w[0x2A] = 389; // *
    w[0x2B] = 584; // +
    w[0x2C] = 278; // ,
    w[0x2D] = 333; // -
    w[0x2E] = 278; // .
    w[0x2F] = 278; // /
                   // Digits — Helvetica is tabular: every digit is 556.
    let mut i = 0x30;
    while i <= 0x39 {
        w[i] = 556;
        i += 1;
    }
    w[0x3A] = 278; // :
    w[0x3B] = 278; // ;
    w[0x3C] = 584; // <
    w[0x3D] = 584; // =
    w[0x3E] = 584; // >
    w[0x3F] = 556; // ?
    w[0x40] = 1015; // @
                    // Uppercase
    w[0x41] = 667;
    w[0x42] = 667;
    w[0x43] = 722;
    w[0x44] = 722;
    w[0x45] = 667;
    w[0x46] = 611;
    w[0x47] = 778;
    w[0x48] = 722;
    w[0x49] = 278;
    w[0x4A] = 500;
    w[0x4B] = 667;
    w[0x4C] = 556;
    w[0x4D] = 833;
    w[0x4E] = 722;
    w[0x4F] = 778;
    w[0x50] = 667;
    w[0x51] = 778;
    w[0x52] = 722;
    w[0x53] = 667;
    w[0x54] = 611;
    w[0x55] = 722;
    w[0x56] = 667;
    w[0x57] = 944;
    w[0x58] = 667;
    w[0x59] = 667;
    w[0x5A] = 611;
    w[0x5B] = 278; // [
    w[0x5C] = 278; // backslash
    w[0x5D] = 278; // ]
    w[0x5E] = 469; // ^
    w[0x5F] = 556; // _
    w[0x60] = 333; // `
                   // Lowercase
    w[0x61] = 556;
    w[0x62] = 556;
    w[0x63] = 500;
    w[0x64] = 556;
    w[0x65] = 556;
    w[0x66] = 278;
    w[0x67] = 556;
    w[0x68] = 556;
    w[0x69] = 222;
    w[0x6A] = 222;
    w[0x6B] = 500;
    w[0x6C] = 222;
    w[0x6D] = 833;
    w[0x6E] = 556;
    w[0x6F] = 556;
    w[0x70] = 556;
    w[0x71] = 556;
    w[0x72] = 333;
    w[0x73] = 500;
    w[0x74] = 278;
    w[0x75] = 556;
    w[0x76] = 500;
    w[0x77] = 722;
    w[0x78] = 500;
    w[0x79] = 500;
    w[0x7A] = 500;
    w[0x7B] = 334; // {
    w[0x7C] = 260; // |
    w[0x7D] = 334; // }
    w[0x7E] = 584; // ~
                   // Windows-1252 special slots (0x80–0x9F).
    w[0x80] = 556; // €
    w[0x82] = 222; // ‚
    w[0x83] = 556; // ƒ
    w[0x84] = 333; // „
    w[0x85] = 1000; // …
    w[0x86] = 556; // †
    w[0x87] = 556; // ‡
    w[0x88] = 333; // ˆ
    w[0x89] = 1000; // ‰
    w[0x8A] = 667; // Š
    w[0x8B] = 333; // ‹
    w[0x8C] = 1000; // Œ
    w[0x8E] = 611; // Ž
    w[0x91] = 222; // '
    w[0x92] = 222; // '
    w[0x93] = 333; // "
    w[0x94] = 333; // "
    w[0x95] = 350; // •
    w[0x96] = 556; // –
    w[0x97] = 1000; // —
    w[0x98] = 333; // ˜
    w[0x99] = 1000; // ™
    w[0x9A] = 500; // š
    w[0x9B] = 333; // ›
    w[0x9C] = 944; // œ
    w[0x9E] = 500; // ž
    w[0x9F] = 667; // Ÿ
                   // Latin-1 supplement (0xA0–0xFF). Filling in the well-known
                   // accented forms; the rest stay at 500 (covers ½, ¾, etc. close
                   // enough for alignment math).
    w[0xA0] = 278; // NBSP
    w[0xA1] = 333; // ¡
    w[0xA2] = 556; // ¢
    w[0xA3] = 556; // £
    w[0xA4] = 556; // ¤
    w[0xA5] = 556; // ¥
    w[0xA6] = 260; // ¦
    w[0xA7] = 556; // §
    w[0xA8] = 333; // ¨
    w[0xA9] = 737; // ©
    w[0xAA] = 370; // ª
    w[0xAB] = 556; // «
    w[0xAC] = 584; // ¬
    w[0xAD] = 333; // soft hyphen
    w[0xAE] = 737; // ®
    w[0xAF] = 333; // ¯
    w[0xB0] = 400; // °
    w[0xB1] = 584; // ±
    w[0xB2] = 333; // ²
    w[0xB3] = 333; // ³
    w[0xB4] = 333; // ´
    w[0xB5] = 556; // µ
    w[0xB6] = 537; // ¶
    w[0xB7] = 278; // ·
    w[0xB8] = 333; // ¸
    w[0xB9] = 333; // ¹
    w[0xBA] = 365; // º
    w[0xBB] = 556; // »
    w[0xBC] = 834; // ¼
    w[0xBD] = 834; // ½
    w[0xBE] = 834; // ¾
    w[0xBF] = 611; // ¿
                   // Uppercase accented forms — same width as base letter for
                   // Helvetica (the diacritic doesn't widen the glyph).
    let mut i = 0xC0;
    while i <= 0xC5 {
        w[i] = 667;
        i += 1;
    } // À-Å
    w[0xC6] = 1000; // Æ
    w[0xC7] = 722; // Ç
    let mut i = 0xC8;
    while i <= 0xCB {
        w[i] = 667;
        i += 1;
    } // È-Ë
    let mut i = 0xCC;
    while i <= 0xCF {
        w[i] = 278;
        i += 1;
    } // Ì-Ï
    w[0xD0] = 722; // Ð
    w[0xD1] = 722; // Ñ
    let mut i = 0xD2;
    while i <= 0xD6 {
        w[i] = 778;
        i += 1;
    } // Ò-Ö
    w[0xD7] = 584; // ×
    w[0xD8] = 778; // Ø
    let mut i = 0xD9;
    while i <= 0xDC {
        w[i] = 722;
        i += 1;
    } // Ù-Ü
    w[0xDD] = 667; // Ý
    w[0xDE] = 667; // Þ
    w[0xDF] = 611; // ß
                   // Lowercase accented forms — match base letter.
    let mut i = 0xE0;
    while i <= 0xE5 {
        w[i] = 556;
        i += 1;
    } // à-å
    w[0xE6] = 889; // æ
    w[0xE7] = 500; // ç
    let mut i = 0xE8;
    while i <= 0xEB {
        w[i] = 556;
        i += 1;
    } // è-ë
    let mut i = 0xEC;
    while i <= 0xEF {
        w[i] = 278;
        i += 1;
    } // ì-ï
    w[0xF0] = 556; // ð
    w[0xF1] = 556; // ñ
    let mut i = 0xF2;
    while i <= 0xF6 {
        w[i] = 556;
        i += 1;
    } // ò-ö
    w[0xF7] = 584; // ÷
    w[0xF8] = 611; // ø
    let mut i = 0xF9;
    while i <= 0xFC {
        w[i] = 556;
        i += 1;
    } // ù-ü
    w[0xFD] = 500; // ý
    w[0xFE] = 556; // þ
    w[0xFF] = 500; // ÿ
    w
}

/// Compute the rendered width of a WinAnsi-encoded byte slice in PDF
/// points, using the embedded Helvetica AFM table. Spec: each glyph's
/// stored width is in 1/1000 em, so the line width is
/// `Σ widths[b] × font_size / 1000`.
///
/// Kept for back-compat with existing tests. New production callers
/// use `text_width(family, bold, italic, bytes, font_size)` so the
/// alignment math respects Times / Courier glyph metrics.
#[cfg(test)]
fn text_width_helvetica(bytes: &[u8], font_size: f32) -> f32 {
    text_width(Family::Helvetica, false, false, bytes, font_size)
}

/// G1 extension: per-family AFM-based text width. Picks the right
/// Adobe AFM width table for the resolved family (Helvetica / Times /
/// Courier) and returns the rendered width in PDF points. The oblique
/// Helvetica fonts are as wide as the upright ones, the italic Times
/// fonts are not, and Courier is 600 in all four.
pub(super) fn text_width(family: Family, bold: bool, italic: bool, bytes: &[u8], font_size: f32) -> f32 {
    let table: &[u16; 256] = match (family, bold, italic) {
        (Family::Helvetica, false, _) => &HELVETICA_WINANSI_WIDTHS,
        (Family::Helvetica, true, _) => &HELVETICA_BOLD_WINANSI_WIDTHS,
        (Family::Times, false, false) => &TIMES_ROMAN_WINANSI_WIDTHS,
        (Family::Times, true, false) => &TIMES_BOLD_WINANSI_WIDTHS,
        (Family::Times, false, true) => &TIMES_ITALIC_WINANSI_WIDTHS,
        (Family::Times, true, true) => &TIMES_BOLD_ITALIC_WINANSI_WIDTHS,
        (Family::Courier, _, _) => &COURIER_WINANSI_WIDTHS,
    };
    let units: u32 = bytes.iter().map(|&b| table[b as usize] as u32).sum();
    (units as f32) * font_size / 1000.0
}

/// Helvetica-Bold and its oblique, in the same order.
#[rustfmt::skip]
const HELVETICA_BOLD_WINANSI_WIDTHS: [u16; 256] = [
    500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500,
    500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500,
    278, 333, 474, 556, 556, 889, 722, 238, 333, 333, 389, 584, 278, 333, 278, 278,
    556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 333, 333, 584, 584, 584, 611,
    975, 722, 722, 722, 722, 667, 611, 778, 722, 278, 556, 722, 611, 833, 722, 778,
    667, 778, 722, 667, 611, 722, 667, 944, 667, 667, 611, 333, 278, 333, 584, 556,
    333, 556, 611, 556, 611, 556, 333, 611, 611, 278, 278, 556, 278, 889, 611, 611,
    611, 611, 389, 556, 333, 611, 556, 778, 556, 556, 500, 389, 280, 389, 584, 350,
    556, 350, 278, 556, 500, 1000, 556, 556, 333, 1000, 667, 333, 1000, 350, 611, 350,
    350, 278, 278, 500, 500, 350, 556, 1000, 333, 1000, 556, 333, 944, 350, 500, 667,
    278, 333, 556, 556, 556, 556, 280, 556, 333, 737, 370, 556, 584, 333, 737, 333,
    400, 584, 333, 333, 333, 611, 556, 278, 333, 333, 365, 556, 834, 834, 834, 611,
    722, 722, 722, 722, 722, 722, 1000, 722, 667, 667, 667, 667, 278, 278, 278, 278,
    722, 722, 778, 778, 778, 778, 778, 584, 778, 722, 722, 722, 722, 667, 667, 611,
    556, 556, 556, 556, 556, 556, 889, 556, 556, 556, 556, 556, 278, 278, 278, 278,
    611, 611, 611, 611, 611, 611, 611, 584, 611, 611, 611, 611, 611, 556, 611, 556,
];

/// Times-Italic, in the same order.
#[rustfmt::skip]
const TIMES_ITALIC_WINANSI_WIDTHS: [u16; 256] = [
    500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500,
    500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500,
    250, 333, 420, 500, 500, 833, 778, 214, 333, 333, 500, 675, 250, 333, 250, 278,
    500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 333, 333, 675, 675, 675, 500,
    920, 611, 611, 667, 722, 611, 611, 722, 722, 333, 444, 667, 556, 833, 667, 722,
    611, 722, 611, 500, 556, 722, 611, 833, 611, 556, 556, 389, 278, 389, 422, 500,
    333, 500, 500, 444, 500, 444, 278, 500, 500, 278, 278, 444, 278, 722, 500, 500,
    500, 500, 389, 389, 278, 500, 444, 667, 444, 444, 389, 400, 275, 400, 541, 350,
    500, 350, 333, 500, 556, 889, 500, 500, 333, 1000, 500, 333, 944, 350, 556, 350,
    350, 333, 333, 556, 556, 350, 500, 889, 333, 980, 389, 333, 667, 350, 389, 556,
    250, 389, 500, 500, 500, 500, 275, 500, 333, 760, 276, 500, 675, 333, 760, 333,
    400, 675, 300, 300, 333, 500, 523, 250, 333, 300, 310, 500, 750, 750, 750, 500,
    611, 611, 611, 611, 611, 611, 889, 667, 611, 611, 611, 611, 333, 333, 333, 333,
    722, 667, 722, 722, 722, 722, 722, 675, 722, 722, 722, 722, 722, 556, 611, 500,
    500, 500, 500, 500, 500, 500, 667, 444, 444, 444, 444, 444, 278, 278, 278, 278,
    500, 500, 500, 500, 500, 500, 500, 675, 500, 500, 500, 500, 500, 444, 500, 444,
];

/// Times-BoldItalic, in the same order.
#[rustfmt::skip]
const TIMES_BOLD_ITALIC_WINANSI_WIDTHS: [u16; 256] = [
    500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500,
    500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500,
    250, 389, 555, 500, 500, 833, 778, 278, 333, 333, 500, 570, 250, 333, 250, 278,
    500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 333, 333, 570, 570, 570, 500,
    832, 667, 667, 667, 722, 667, 667, 722, 778, 389, 500, 667, 611, 889, 722, 722,
    611, 722, 667, 556, 611, 722, 667, 889, 667, 611, 611, 333, 278, 333, 570, 500,
    333, 500, 500, 444, 500, 444, 333, 500, 556, 278, 278, 500, 278, 778, 556, 500,
    500, 500, 389, 389, 278, 556, 444, 667, 500, 444, 389, 348, 220, 348, 570, 350,
    500, 350, 333, 500, 500, 1000, 500, 500, 333, 1000, 556, 333, 944, 350, 611, 350,
    350, 333, 333, 500, 500, 350, 500, 1000, 333, 1000, 389, 333, 722, 350, 389, 611,
    250, 389, 500, 500, 500, 500, 220, 500, 333, 747, 266, 500, 606, 333, 747, 333,
    400, 570, 300, 300, 333, 576, 500, 250, 333, 300, 300, 500, 750, 750, 750, 500,
    667, 667, 667, 667, 667, 667, 944, 667, 667, 667, 667, 667, 389, 389, 389, 389,
    722, 722, 722, 722, 722, 722, 722, 570, 722, 722, 722, 722, 722, 611, 611, 500,
    500, 500, 500, 500, 500, 500, 722, 444, 444, 444, 444, 444, 278, 278, 278, 278,
    500, 556, 500, 500, 500, 500, 500, 570, 500, 556, 556, 556, 556, 444, 500, 444,
];

/// Times-Roman AFM glyph widths in 1/1000 em. Same layout as the
/// Helvetica table — indexed by WinAnsi byte.
const TIMES_ROMAN_WINANSI_WIDTHS: [u16; 256] = build_times_roman_widths();

const fn build_times_roman_widths() -> [u16; 256] {
    let mut w = [500u16; 256];
    w[0x20] = 250; // space
    w[0x21] = 333; // !
    w[0x22] = 408; // "
    w[0x23] = 500; // #
    w[0x24] = 500; // $
    w[0x25] = 833; // %
    w[0x26] = 778; // &
    w[0x27] = 180; // '
    w[0x28] = 333; // (
    w[0x29] = 333; // )
    w[0x2A] = 500; // *
    w[0x2B] = 564; // +
    w[0x2C] = 250; // ,
    w[0x2D] = 333; // -
    w[0x2E] = 250; // .
    w[0x2F] = 278; // /
    let mut i = 0x30;
    while i <= 0x39 {
        w[i] = 500;
        i += 1;
    } // digits 0-9
    w[0x3A] = 278; // :
    w[0x3B] = 278; // ;
    w[0x3C] = 564;
    w[0x3D] = 564;
    w[0x3E] = 564; // < = >
    w[0x3F] = 444; // ?
    w[0x40] = 921; // @
                   // Uppercase
    w[0x41] = 722;
    w[0x42] = 667;
    w[0x43] = 667;
    w[0x44] = 722;
    w[0x45] = 611;
    w[0x46] = 556;
    w[0x47] = 722;
    w[0x48] = 722;
    w[0x49] = 333;
    w[0x4A] = 389;
    w[0x4B] = 722;
    w[0x4C] = 611;
    w[0x4D] = 889;
    w[0x4E] = 722;
    w[0x4F] = 722;
    w[0x50] = 556;
    w[0x51] = 722;
    w[0x52] = 667;
    w[0x53] = 556;
    w[0x54] = 611;
    w[0x55] = 722;
    w[0x56] = 722;
    w[0x57] = 944;
    w[0x58] = 722;
    w[0x59] = 722;
    w[0x5A] = 611;
    w[0x5B] = 333;
    w[0x5C] = 278;
    w[0x5D] = 333;
    w[0x5E] = 469;
    w[0x5F] = 500;
    w[0x60] = 333;
    // Lowercase
    w[0x61] = 444;
    w[0x62] = 500;
    w[0x63] = 444;
    w[0x64] = 500;
    w[0x65] = 444;
    w[0x66] = 333;
    w[0x67] = 500;
    w[0x68] = 500;
    w[0x69] = 278;
    w[0x6A] = 278;
    w[0x6B] = 500;
    w[0x6C] = 278;
    w[0x6D] = 778;
    w[0x6E] = 500;
    w[0x6F] = 500;
    w[0x70] = 500;
    w[0x71] = 500;
    w[0x72] = 333;
    w[0x73] = 389;
    w[0x74] = 278;
    w[0x75] = 500;
    w[0x76] = 500;
    w[0x77] = 722;
    w[0x78] = 500;
    w[0x79] = 500;
    w[0x7A] = 444;
    w[0x7B] = 480;
    w[0x7C] = 200;
    w[0x7D] = 480;
    w[0x7E] = 541;
    // Latin-1 supplement (representative). The unmapped slots stay at
    // 500 — Times Roman's Latin-1 supplement is mostly dittos of the
    // base Latin glyph widths.
    w[0xA0] = 250; // NBSP
    w[0xA1] = 333;
    w[0xA2] = 500;
    w[0xA3] = 500;
    w[0xA4] = 500;
    w[0xA5] = 500;
    w[0xA6] = 200;
    w[0xA7] = 500;
    w[0xA8] = 333;
    w[0xA9] = 760;
    w[0xAA] = 276;
    w[0xAB] = 500;
    w[0xAC] = 564;
    w[0xAD] = 333;
    w[0xAE] = 760;
    w[0xAF] = 333;
    w[0xB0] = 400;
    w[0xB1] = 564;
    w[0xB2] = 300;
    w[0xB3] = 300;
    w[0xB4] = 333;
    w[0xB5] = 500;
    w[0xB6] = 453;
    w[0xB7] = 250;
    w[0xB8] = 333;
    w[0xB9] = 300;
    w[0xBA] = 310;
    w[0xBB] = 500;
    w[0xBC] = 750;
    w[0xBD] = 750;
    w[0xBE] = 750;
    w[0xBF] = 444;
    // Uppercase accented — same as base letter
    let mut i = 0xC0;
    while i <= 0xC5 {
        w[i] = 722;
        i += 1;
    } // À-Å
    w[0xC6] = 889; // Æ
    w[0xC7] = 667; // Ç
    let mut i = 0xC8;
    while i <= 0xCB {
        w[i] = 611;
        i += 1;
    } // È-Ë
    let mut i = 0xCC;
    while i <= 0xCF {
        w[i] = 333;
        i += 1;
    } // Ì-Ï
    w[0xD0] = 722;
    w[0xD1] = 722;
    let mut i = 0xD2;
    while i <= 0xD6 {
        w[i] = 722;
        i += 1;
    } // Ò-Ö
    w[0xD7] = 564;
    w[0xD8] = 722;
    let mut i = 0xD9;
    while i <= 0xDC {
        w[i] = 722;
        i += 1;
    } // Ù-Ü
    w[0xDD] = 722;
    w[0xDE] = 556;
    w[0xDF] = 500;
    // Lowercase accented
    let mut i = 0xE0;
    while i <= 0xE5 {
        w[i] = 444;
        i += 1;
    }
    w[0xE6] = 667;
    w[0xE7] = 444;
    let mut i = 0xE8;
    while i <= 0xEB {
        w[i] = 444;
        i += 1;
    }
    let mut i = 0xEC;
    while i <= 0xEF {
        w[i] = 278;
        i += 1;
    }
    w[0xF0] = 500;
    w[0xF1] = 500;
    let mut i = 0xF2;
    while i <= 0xF6 {
        w[i] = 500;
        i += 1;
    }
    w[0xF7] = 564;
    w[0xF8] = 500;
    let mut i = 0xF9;
    while i <= 0xFC {
        w[i] = 500;
        i += 1;
    }
    w[0xFD] = 500;
    w[0xFE] = 500;
    w[0xFF] = 500;
    w
}

/// Times-Bold AFM glyph widths in 1/1000 em. Used for Times-Bold AND
/// Times-BoldItalic edits.
const TIMES_BOLD_WINANSI_WIDTHS: [u16; 256] = build_times_bold_widths();

const fn build_times_bold_widths() -> [u16; 256] {
    let mut w = [500u16; 256];
    w[0x20] = 250;
    w[0x21] = 333;
    w[0x22] = 555;
    w[0x23] = 500;
    w[0x24] = 500;
    w[0x25] = 1000;
    w[0x26] = 833;
    w[0x27] = 278;
    w[0x28] = 333;
    w[0x29] = 333;
    w[0x2A] = 500;
    w[0x2B] = 570;
    w[0x2C] = 250;
    w[0x2D] = 333;
    w[0x2E] = 250;
    w[0x2F] = 278;
    let mut i = 0x30;
    while i <= 0x39 {
        w[i] = 500;
        i += 1;
    }
    w[0x3A] = 333;
    w[0x3B] = 333;
    w[0x3C] = 570;
    w[0x3D] = 570;
    w[0x3E] = 570;
    w[0x3F] = 500;
    w[0x40] = 930;
    w[0x41] = 722;
    w[0x42] = 667;
    w[0x43] = 722;
    w[0x44] = 722;
    w[0x45] = 667;
    w[0x46] = 611;
    w[0x47] = 778;
    w[0x48] = 778;
    w[0x49] = 389;
    w[0x4A] = 500;
    w[0x4B] = 778;
    w[0x4C] = 667;
    w[0x4D] = 944;
    w[0x4E] = 722;
    w[0x4F] = 778;
    w[0x50] = 611;
    w[0x51] = 778;
    w[0x52] = 722;
    w[0x53] = 556;
    w[0x54] = 667;
    w[0x55] = 722;
    w[0x56] = 722;
    w[0x57] = 1000;
    w[0x58] = 722;
    w[0x59] = 722;
    w[0x5A] = 667;
    w[0x5B] = 333;
    w[0x5C] = 278;
    w[0x5D] = 333;
    w[0x5E] = 581;
    w[0x5F] = 500;
    w[0x60] = 333;
    w[0x61] = 500;
    w[0x62] = 556;
    w[0x63] = 444;
    w[0x64] = 556;
    w[0x65] = 444;
    w[0x66] = 333;
    w[0x67] = 500;
    w[0x68] = 556;
    w[0x69] = 278;
    w[0x6A] = 333;
    w[0x6B] = 556;
    w[0x6C] = 278;
    w[0x6D] = 833;
    w[0x6E] = 556;
    w[0x6F] = 500;
    w[0x70] = 556;
    w[0x71] = 556;
    w[0x72] = 444;
    w[0x73] = 389;
    w[0x74] = 333;
    w[0x75] = 556;
    w[0x76] = 500;
    w[0x77] = 722;
    w[0x78] = 500;
    w[0x79] = 500;
    w[0x7A] = 444;
    w[0x7B] = 394;
    w[0x7C] = 220;
    w[0x7D] = 394;
    w[0x7E] = 520;
    // Latin-1 representative widths. Defaults to 500 for unmapped.
    w[0xA0] = 250;
    let mut i = 0xC0;
    while i <= 0xC5 {
        w[i] = 722;
        i += 1;
    }
    w[0xC6] = 1000;
    w[0xC7] = 722;
    let mut i = 0xC8;
    while i <= 0xCB {
        w[i] = 667;
        i += 1;
    }
    let mut i = 0xCC;
    while i <= 0xCF {
        w[i] = 389;
        i += 1;
    }
    w[0xD0] = 722;
    w[0xD1] = 722;
    let mut i = 0xD2;
    while i <= 0xD6 {
        w[i] = 778;
        i += 1;
    }
    w[0xD7] = 570;
    w[0xD8] = 778;
    let mut i = 0xD9;
    while i <= 0xDC {
        w[i] = 722;
        i += 1;
    }
    w[0xDD] = 722;
    w[0xDE] = 611;
    w[0xDF] = 556;
    let mut i = 0xE0;
    while i <= 0xE5 {
        w[i] = 500;
        i += 1;
    }
    w[0xE6] = 722;
    w[0xE7] = 444;
    let mut i = 0xE8;
    while i <= 0xEB {
        w[i] = 444;
        i += 1;
    }
    let mut i = 0xEC;
    while i <= 0xEF {
        w[i] = 278;
        i += 1;
    }
    w[0xF0] = 500;
    w[0xF1] = 556;
    let mut i = 0xF2;
    while i <= 0xF6 {
        w[i] = 500;
        i += 1;
    }
    w[0xF7] = 570;
    w[0xF8] = 500;
    let mut i = 0xF9;
    while i <= 0xFC {
        w[i] = 556;
        i += 1;
    }
    w[0xFD] = 500;
    w[0xFE] = 556;
    w[0xFF] = 500;
    w
}

/// Courier AFM glyph widths in 1/1000 em. Courier is a fixed-pitch
/// typewriter font — every Std 14 Courier variant (Courier,
/// Courier-Bold, Courier-Oblique, Courier-BoldOblique) reports 600 for
/// EVERY glyph, including Latin-1 supplement and 0x80–0x9F specials.
/// One uniform table covers all four.
const COURIER_WINANSI_WIDTHS: [u16; 256] = [600; 256];

/// Format a float for embedding in a PDF content stream. PDF spec
/// forbids scientific notation in reals, so we use fixed-point and
/// trim trailing zeros for compactness.
fn fmt_real(v: f32) -> String {
    if v.is_finite() {
        let s = format!("{:.4}", v);
        // Trim trailing zeros; keep at least one digit before decimal.
        let trimmed = s.trim_end_matches('0').trim_end_matches('.');
        if trimmed.is_empty() || trimmed == "-" {
            "0".into()
        } else {
            trimmed.to_string()
        }
    } else {
        // Non-finite values are a programmer bug; emit 0 to keep the
        // stream parseable rather than producing invalid bytes.
        "0".into()
    }
}

/// Parse an `#RRGGBB` hex string (6 or 3 digits, with or without `#`)
/// into normalized `(r, g, b)` floats in `[0, 1]`. Returns `None` on
/// any parse error so the caller can fall back to a sane default.
///
/// S5.5-P1 scope: hex only. Named CSS colors aren't in the
/// `ParagraphEdit.background_color` frontend format; the serializer
/// always emits hex.
fn parse_color(spec: Option<&str>) -> Option<(f32, f32, f32)> {
    let s = spec?.trim();
    let hex = s.strip_prefix('#').unwrap_or(s);
    match hex.len() {
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some((r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0))
        }
        3 => {
            // #RGB → each digit doubled (`#abc` → `#aabbcc`).
            let expand = |c: &str| u8::from_str_radix(&c.repeat(2), 16).ok();
            let r = expand(&hex[0..1])?;
            let g = expand(&hex[1..2])?;
            let b = expand(&hex[2..3])?;
            Some((r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0))
        }
        _ => None,
    }
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::model::{Bbox, ParagraphEdit};

    fn edit_with_bbox(id: &str, x: f32, y: f32, w: f32, h: f32, bg: Option<&str>) -> ParagraphEdit {
        // Default new_text to empty so existing mask-only tests keep
        // validating JUST the rect. Text-emission tests construct
        // their own ParagraphEdit with a non-empty new_text.
        ParagraphEdit {
            paragraph_id: id.into(),
            bbox: Bbox {
                x,
                y,
                width: w,
                height: h,
            },
            mask_bbox: None,
            original_text: "orig".into(),
            new_text: String::new(),
            font_size: 12.0,
            color: None,
            background_color: bg.map(str::to_string),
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

    fn edit_with_text(id: &str, x: f32, y: f32, w: f32, h: f32, new_text: &str) -> ParagraphEdit {
        let mut e = edit_with_bbox(id, x, y, w, h, None);
        e.new_text = new_text.into();
        e
    }

    #[test]
    fn parse_hex_color_rrggbb() {
        assert_eq!(parse_color(Some("#FF0000")), Some((1.0, 0.0, 0.0)));
        assert_eq!(parse_color(Some("00ff00")), Some((0.0, 1.0, 0.0)));
    }

    #[test]
    fn parse_hex_color_rgb_shorthand() {
        let (r, g, b) = parse_color(Some("#FFF")).unwrap();
        assert!((r - 1.0).abs() < 1e-6);
        assert!((g - 1.0).abs() < 1e-6);
        assert!((b - 1.0).abs() < 1e-6);
    }

    #[test]
    fn parse_hex_color_rejects_garbage() {
        assert_eq!(parse_color(Some("not a color")), None);
        assert_eq!(parse_color(Some("#GG00FF")), None);
        assert_eq!(parse_color(None), None);
    }

    #[test]
    fn overlay_stream_emits_white_rect_by_default() {
        let edits = vec![edit_with_bbox("p1", 10.0, 20.0, 100.0, 15.0, None)];
        let (stream, needs_font) = build_overlay_stream(&edits, "Ovl0");
        let s = std::str::from_utf8(&stream).expect("ASCII output");
        // Default color is white (1 1 1 rg).
        assert!(
            s.contains("1 1 1 rg"),
            "default color should be white: {s:?}"
        );
        // Rect in content-stream order.
        assert!(s.contains("10 20 100 15 re"));
        // Fill + restore.
        assert!(s.contains("\nf\n"));
        assert!(s.contains("\nQ\n"));
        // Empty new_text → no font needed.
        assert!(!needs_font);
        assert!(
            !s.contains("BT"),
            "no text block expected for empty new_text"
        );
    }

    #[test]
    fn overlay_stream_respects_background_color() {
        let edits = vec![edit_with_bbox("p1", 0.0, 0.0, 10.0, 10.0, Some("#808080"))];
        let (stream, _) = build_overlay_stream(&edits, "Ovl0");
        let s = std::str::from_utf8(&stream).unwrap();
        // 0x80 / 255 ≈ 0.5020
        assert!(s.contains("0.502 0.502 0.502 rg"), "got: {s}");
    }

    #[test]
    fn overlay_stream_concatenates_multiple_paragraphs() {
        let edits = vec![
            edit_with_bbox("p1", 0.0, 0.0, 10.0, 10.0, None),
            edit_with_bbox("p2", 50.0, 100.0, 20.0, 20.0, Some("#000000")),
        ];
        let (stream, _) = build_overlay_stream(&edits, "Ovl0");
        let s = std::str::from_utf8(&stream).unwrap();
        assert!(s.contains("0 0 10 10 re"));
        assert!(s.contains("50 100 20 20 re"));
        // Two `q` / `Q` pairs.
        assert_eq!(
            s.matches("\nq\n").count() + if s.starts_with("q\n") { 1 } else { 0 },
            2
        );
    }

    #[test]
    fn overlay_stream_emits_text_when_new_text_nonempty() {
        let edits = vec![edit_with_text("p1", 50.0, 700.0, 200.0, 14.0, "Hello")];
        let (stream, needs_font) = build_overlay_stream(&edits, "Ovl0");
        let s = std::str::from_utf8(&stream).expect("ASCII output");
        // Mask still present.
        assert!(s.contains("50 700 200 14 re"));
        assert!(s.contains("\nf\n"));
        // Text block present.
        assert!(s.contains("BT\n"), "expected BT operator: {s}");
        assert!(s.contains("ET\n"), "expected ET operator: {s}");
        assert!(s.contains("/Ovl0 12 Tf"));
        assert!(s.contains("(Hello) Tj"));
        // Needs font injection.
        assert!(needs_font);
    }

    #[test]
    fn overlay_stream_escapes_pdf_string_metachars() {
        let edits = vec![edit_with_text("p1", 0.0, 0.0, 100.0, 14.0, "a (b) c\\d")];
        let (stream, _) = build_overlay_stream(&edits, "Ovl0");
        let s = std::str::from_utf8(&stream).expect("ASCII output");
        // `(`, `)`, `\` inside a PDF literal string must each be
        // preceded by a backslash.
        assert!(
            s.contains("(a \\(b\\) c\\\\d)"),
            "expected escaped string in stream: {s}",
        );
    }

    #[test]
    fn overlay_stream_drops_unmappable_characters_silently() {
        // Emoji isn't in WinAnsiEncoding; it should be dropped.
        // "A🎉B" → "AB". Result still has text-draw because the
        // mapped portion is non-empty.
        let edits = vec![edit_with_text("p1", 0.0, 0.0, 100.0, 14.0, "A\u{1F389}B")];
        let (stream, needs_font) = build_overlay_stream(&edits, "Ovl0");
        let s = std::str::from_utf8(&stream).expect("ASCII output");
        assert!(s.contains("(AB) Tj"), "expected emoji stripped: {s}");
        assert!(needs_font);
    }

    #[test]
    fn overlay_stream_skips_text_block_if_nothing_mappable() {
        // Pure non-WinAnsi → no text block emitted; mask still there.
        // Caller downstream should fall back to pd-lib bake for this
        // paragraph; we just don't draw anything in the engine overlay.
        let edits = vec![edit_with_text("p1", 0.0, 0.0, 100.0, 14.0, "日本語")];
        let (stream, needs_font) = build_overlay_stream(&edits, "Ovl0");
        let s = std::str::from_utf8(&stream).expect("ASCII output");
        assert!(!s.contains("BT\n"), "no text block when nothing maps: {s}");
        // No font needed either.
        assert!(!needs_font);
        // Mask rect still present.
        assert!(s.contains("0 0 100 14 re"));
    }

    /// What the save draws for these edits, with these fonts installed.
    fn drawn_with(
        edits: &[ParagraphEdit],
        installed: &dyn Fn() -> Vec<FontInfo>,
    ) -> Result<(String, PageFaces)> {
        let faces = choose_faces(edits, None, installed, Family::Helvetica)?;
        Ok((String::from_utf8(draw_edits(edits, &faces)).expect("ASCII"), faces))
    }

    fn drawn(edits: &[ParagraphEdit]) -> (String, PageFaces) {
        drawn_with(edits, &Vec::new).expect("every letter has a font")
    }

    fn noto_installed() -> Vec<FontInfo> {
        vec![FontInfo {
            id: "system:test".into(),
            name: "Noto Sans".into(),
            family: "Noto Sans".into(),
            style: "Regular".into(),
            file_name: "NotoSans-Regular.ttf".into(),
            path: concat!(env!("CARGO_MANIFEST_DIR"), "/../scripts/fonts/NotoSans-Regular.ttf").into(),
            source: "system".into(),
            ps_name: "NotoSans-Regular".into(),
        }]
    }

    #[test]
    fn an_unknown_font_becomes_the_chosen_fallback() {
        let faces = |family: &str| {
            let mut edit = edit_with_text("p1", 0.0, 0.0, 100.0, 14.0, "Hello");
            edit.font_family = Some(family.into());
            choose_faces(&[edit], None, &Vec::new, Family::Times).expect("plain letters").built_in
        };
        assert!(faces("Frutiger").values().all(|name| name.starts_with("Times")));
        // A font that is known to have no serifs stays without them.
        assert!(faces("Verdana").values().all(|name| name.starts_with("Helvetica")));
    }

    #[test]
    fn a_letter_without_a_font_stops_the_save_by_name() {
        let edit = edit_with_text("p1", 0.0, 0.0, 100.0, 14.0, "\u{65e5}\u{672c}");
        let err = drawn_with(&[edit], &Vec::new).expect_err("nothing can draw this");
        assert!(err.to_string().contains("no font can draw U+65E5 U+672C in paragraph p1"), "{err}");
    }

    #[test]
    fn deleted_text_is_covered_without_drawing() {
        let (s, _) = drawn(&[edit_with_text("p1", 0.0, 0.0, 100.0, 14.0, "")]);
        assert!(s.contains("0 0 100 14 re") && !s.contains("BT\n"), "{s}");
    }

    #[test]
    fn fmt_real_trims_trailing_zeros() {
        assert_eq!(fmt_real(1.5), "1.5");
        assert_eq!(fmt_real(1.0), "1");
        assert_eq!(fmt_real(0.0), "0");
        assert_eq!(fmt_real(-2.25), "-2.25");
    }

    #[test]
    fn winansi_passes_ascii() {
        assert_eq!(encode_winansi("Hello, world!"), b"Hello, world!");
    }

    #[test]
    fn winansi_passes_latin1_supplement() {
        // é is U+00E9 → WinAnsi 0xE9.
        assert_eq!(encode_winansi("caf\u{00E9}"), b"caf\xE9");
    }

    #[test]
    fn winansi_maps_windows1252_specials() {
        // Euro and smart quote.
        assert_eq!(
            encode_winansi("\u{20AC}\u{201C}hi\u{201D}"),
            &[0x80, 0x93, b'h', b'i', 0x94]
        );
    }

    #[test]
    fn winansi_specials_table_pinned_cross_language() {
        // CROSS-LANGUAGE PIN (Session 4): exactly these 27 codepoints
        // are the cp1252 specials encode_winansi maps into 0x80-0x9F.
        // The TS WinAnsi mirror (winAnsiCoversCodepoint in
        // pdfEngineBake.ts, pinned by test-winansi-mirror.mjs) carries
        // the SAME list — drift between the tables changes which texts
        // the save-time unicode escalation fires for.
        let specials: [char; 27] = [
            '\u{20AC}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}',
            '\u{2021}', '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}',
            '\u{017D}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}',
            '\u{2013}', '\u{2014}', '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}',
            '\u{0153}', '\u{017E}', '\u{0178}',
        ];
        for c in specials {
            assert_eq!(
                encode_winansi(&c.to_string()).len(),
                1,
                "U+{:04X} must encode to exactly one cp1252 byte",
                c as u32
            );
        }
        // And a representative just OUTSIDE the table drops (the TS
        // mirror reports it uncovered → escalation, never silence).
        assert!(encode_winansi("\u{03A9}").is_empty());
        assert!(encode_winansi("\u{4E2D}").is_empty());
    }

    // ── G1 alignment tests ─────────────────────────────────────────

    /// Helper: build an edit with a specific alignment.
    fn edit_aligned(
        text: &str,
        bbox_x: f32,
        bbox_y: f32,
        bbox_w: f32,
        bbox_h: f32,
        align: TextAlign,
        font_size: f32,
    ) -> ParagraphEdit {
        let mut e = edit_with_text("p1", bbox_x, bbox_y, bbox_w, bbox_h, text);
        e.font_size = font_size;
        e.align = Some(align);
        e
    }

    /// Pull every `<x> <y> Tm` operator out of a content stream so a
    /// test can assert on the baseline x for each line. Returns
    /// `(x, y)` floats in the order they appear.
    fn extract_tms(stream: &str) -> Vec<(f32, f32)> {
        let mut out = Vec::new();
        for line in stream.lines() {
            // We always emit `1 0 0 1 <x> <y> Tm` — six tokens.
            if line.ends_with(" Tm") {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() == 7 && parts[0] == "1" && parts[6] == "Tm" {
                    let x: f32 = parts[4].parse().unwrap();
                    let y: f32 = parts[5].parse().unwrap();
                    out.push((x, y));
                }
            }
        }
        out
    }

    #[test]
    fn helvetica_widths_match_known_chars() {
        // 12pt 'A' (width 667) = 667 * 12 / 1000 = 8.004
        let w = text_width_helvetica(b"A", 12.0);
        assert!((w - 8.004).abs() < 1e-3, "got {w}");
        // "AB" = (667 + 667) * 12 / 1000 = 16.008
        let w = text_width_helvetica(b"AB", 12.0);
        assert!((w - 16.008).abs() < 1e-3, "got {w}");
        // Space is 278.
        let w = text_width_helvetica(b" ", 12.0);
        assert!((w - 3.336).abs() < 1e-3, "got {w}");
    }

    #[test]
    fn align_left_baseline_unchanged_from_pre_g1() {
        // No align field → defaults to Left, identical to pre-G1
        // baseline calculation: baseline_x == bbox.x.
        let edit = edit_with_text("p1", 50.0, 700.0, 200.0, 14.0, "Hello");
        let (stream, _) = build_overlay_stream(&[edit], "Ovl0");
        let s = std::str::from_utf8(&stream).expect("ASCII");
        let tms = extract_tms(s);
        assert_eq!(tms.len(), 1);
        assert!(
            (tms[0].0 - 50.0).abs() < 1e-3,
            "left should anchor at bbox.x"
        );
    }

    #[test]
    fn align_right_shifts_baseline_to_bbox_right_minus_width() {
        // bbox 200 wide; "Hello" at 12pt is ~25.34pt.
        // Expected baseline_x = 50 + (200 - 25.34) = ~224.66
        let edit = edit_aligned("Hello", 50.0, 700.0, 200.0, 14.0, TextAlign::Right, 12.0);
        let text_w = text_width_helvetica(b"Hello", 12.0);
        let expected_x = 50.0 + (200.0 - text_w);
        let (stream, _) = build_overlay_stream(&[edit], "Ovl0");
        let s = std::str::from_utf8(&stream).expect("ASCII");
        let tms = extract_tms(s);
        assert_eq!(tms.len(), 1);
        assert!(
            (tms[0].0 - expected_x).abs() < 1e-2,
            "right-align: expected baseline_x={expected_x}, got {}",
            tms[0].0
        );
    }

    #[test]
    fn align_center_shifts_baseline_to_midpoint() {
        let edit = edit_aligned("Hello", 50.0, 700.0, 200.0, 14.0, TextAlign::Center, 12.0);
        let text_w = text_width_helvetica(b"Hello", 12.0);
        let expected_x = 50.0 + (200.0 - text_w) / 2.0;
        let (stream, _) = build_overlay_stream(&[edit], "Ovl0");
        let s = std::str::from_utf8(&stream).expect("ASCII");
        let tms = extract_tms(s);
        assert_eq!(tms.len(), 1);
        assert!(
            (tms[0].0 - expected_x).abs() < 1e-2,
            "center: expected baseline_x={expected_x}, got {}",
            tms[0].0
        );
    }

    #[test]
    fn align_justify_emits_tw_for_non_last_lines() {
        // Two lines so we have a non-last line to justify.
        // Last line keeps natural left alignment.
        let edit = edit_aligned(
            "Hello world\nbye",
            0.0,
            700.0,
            200.0,
            30.0,
            TextAlign::Justify,
            12.0,
        );
        let (stream, _) = build_overlay_stream(&[edit], "Ovl0");
        let s = std::str::from_utf8(&stream).expect("ASCII");
        // First line: must emit `<n> Tw` to widen the inter-word gap
        // before the Tj. Reset to 0 Tw before/after the last line.
        assert!(s.contains(" Tw"), "justify should emit Tw operator: {s}");
        // "0 Tw" should appear before the last line (the "bye" line)
        // so we don't accidentally widen its single space (it has none,
        // but a reset still belongs there for invariant safety).
        assert!(
            s.contains("0 Tw"),
            "justify should reset Tw before the last line: {s}"
        );
        // Both lines should still emit Tj.
        let tj_count = s.matches(") Tj").count();
        assert_eq!(tj_count, 2, "two lines → two Tj: {s}");
    }

    #[test]
    fn align_justify_last_line_anchors_left() {
        // Single-line justify should NOT emit Tw — there's no
        // "non-last" line, so the line is the "last line" and gets
        // left-anchored without inter-word widening.
        let edit = edit_aligned(
            "Hello world",
            0.0,
            700.0,
            500.0,
            14.0,
            TextAlign::Justify,
            12.0,
        );
        let (stream, _) = build_overlay_stream(&[edit], "Ovl0");
        let s = std::str::from_utf8(&stream).expect("ASCII");
        // Tw value should be either absent or zero.
        // Specifically: no `<positive> Tw` line.
        for line in s.lines() {
            if line.ends_with(" Tw") {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if let Some(v) = parts.first() {
                    let val: f32 = v.parse().unwrap_or(0.0);
                    assert!(val == 0.0, "single-line justify must not widen spaces: {s}");
                }
            }
        }
    }

    #[test]
    fn multiline_emits_one_tj_per_line_with_descending_y() {
        // Three lines → three Tj with strictly decreasing baseline y
        // (PDF coords, so descending y is downward visually).
        let edit = edit_with_text("p1", 0.0, 700.0, 200.0, 50.0, "Line 1\nLine 2\nLine 3");
        let (stream, _) = build_overlay_stream(&[edit], "Ovl0");
        let s = std::str::from_utf8(&stream).expect("ASCII");
        let tms = extract_tms(s);
        assert_eq!(tms.len(), 3, "three lines: {s}");
        // Strictly descending y.
        assert!(tms[0].1 > tms[1].1, "line 2 below line 1");
        assert!(tms[1].1 > tms[2].1, "line 3 below line 2");
        // Line height should be ~font_size * 1.2 = 14.4
        let dy = tms[0].1 - tms[1].1;
        assert!((dy - 14.4).abs() < 0.1, "expected line gap ~14.4, got {dy}");
    }

    #[test]
    fn multiline_honors_explicit_line_height() {
        let mut edit = edit_with_text("p1", 0.0, 700.0, 200.0, 80.0, "Line 1\nLine 2");
        edit.font_size = 10.0;
        edit.line_height = Some(2.0);
        let (stream, _) = build_overlay_stream(&[edit], "Ovl0");
        let s = std::str::from_utf8(&stream).expect("ASCII");
        let tms = extract_tms(s);
        assert_eq!(tms.len(), 2, "two lines: {s}");
        let dy = tms[0].1 - tms[1].1;
        assert!((dy - 20.0).abs() < 0.1, "expected line gap 20.0, got {dy}");
    }

    #[test]
    fn the_clip_is_the_box_and_grows_for_text_that_needs_more() {
        let small = edit_with_text("p1", 10.0, 20.0, 90.0, 16.0, "Hi");
        let (s, _) = drawn(std::slice::from_ref(&small));
        assert_eq!(s.matches("10 20 90 16 re").count(), 2, "cover and clip are the box: {s}");
        assert!(s.find("\nW\nn\n").expect("clip") < s.find("\nBT\n").expect("text"), "{s}");

        let huge = ParagraphEdit { font_size: 72.0, ..small };
        let (s, _) = drawn(&[huge]);
        assert_eq!(s.matches("10 20 90 16 re").count(), 1, "only the cover: {s}");
        // "Hi" at 72 is 68 wide and 72 high, and letters hang below the line.
        assert!(s.contains("10 -57.6 90 93.6 re"), "{s}");
    }

    #[test]
    fn moved_autogrown_text_masks_source_but_clips_destination() {
        let mut edit = edit_with_text("p1", 10.0, 20.0, 120.0, 52.0, "Moved huge text");
        edit.font_size = 44.0;
        edit.mask_bbox = Some(Bbox {
            x: 10.0,
            y: 55.0,
            width: 70.0,
            height: 14.0,
        });
        edit.position_delta = Some(crate::live::PositionDelta {
            dx: 160.0,
            dy: 90.0,
        });
        let (stream, _) = build_overlay_stream(&[edit], "Ovl0");
        let s = std::str::from_utf8(&stream).expect("ASCII");
        assert!(
            s.contains("10 55 70 14 re"),
            "source mask should use original glyph bbox, not grown draw bbox: {s}",
        );
        assert!(
            s.contains("170 -75.2 "),
            "text clip should move with destination bbox: {s}",
        );
        assert!(
            s.contains("1 0 0 1 170 "),
            "text baseline x should move with destination bbox: {s}",
        );
    }

    // ── G3 font-variant tests ──────────────────────────────────────

    #[test]
    fn resolve_family_picks_times_for_serif_strings() {
        for name in ["Times New Roman", "times", "Georgia", "'Times', serif", "Cambria", "serif"] {
            assert_eq!(resolve_family(Some(name)), Family::Times, "{name}");
        }
        // The end of the list says nothing about the first font.
        for name in ["'Noto Sans', Helvetica, sans-serif", "sans-serif", "Lucida Sans", "'Arial', serif"] {
            assert_eq!(resolve_family(Some(name)), Family::Helvetica, "{name}");
        }
    }

    #[test]
    fn resolve_family_picks_courier_for_mono_strings() {
        assert_eq!(resolve_family(Some("Courier New")), Family::Courier);
        assert_eq!(resolve_family(Some("Consolas")), Family::Courier);
        assert_eq!(resolve_family(Some("Menlo")), Family::Courier);
        assert_eq!(resolve_family(Some("'Andale Mono'")), Family::Courier);
        assert_eq!(resolve_family(Some("Inconsolata")), Family::Courier);
    }

    #[test]
    fn resolve_family_defaults_to_helvetica() {
        assert_eq!(resolve_family(None), Family::Helvetica);
        assert_eq!(resolve_family(Some("")), Family::Helvetica);
        assert_eq!(resolve_family(Some("Arial")), Family::Helvetica);
        assert_eq!(resolve_family(Some("Calibri")), Family::Helvetica);
        assert_eq!(resolve_family(Some("Helvetica Neue")), Family::Helvetica);
        assert_eq!(resolve_family(Some("system-ui")), Family::Helvetica);
    }

    #[test]
    fn text_width_uses_correct_per_family_table() {
        // 'A' 12pt:
        //   Helvetica regular: 667 × 12 / 1000 = 8.004
        //   Times-Roman:       722 × 12 / 1000 = 8.664
        //   Times-Bold:        722 × 12 / 1000 = 8.664
        //   Courier (any):     600 × 12 / 1000 = 7.2
        let helv = text_width(Family::Helvetica, false, false, b"A", 12.0);
        let timesr = text_width(Family::Times, false, false, b"A", 12.0);
        let timesb = text_width(Family::Times, true, false, b"A", 12.0);
        // A bold word is wider, so the text after it has to start later.
        assert!((text_width(Family::Helvetica, true, false, b"special", 11.0) - 37.301).abs() < 0.2);
        assert!((text_width(Family::Times, false, true, b"m", 10.0) - 7.22).abs() < 1e-3);
        let cour = text_width(Family::Courier, false, false, b"A", 12.0);
        assert!((helv - 8.004).abs() < 1e-3, "helv 'A' got {helv}");
        assert!(
            (timesr - 8.664).abs() < 1e-3,
            "times-roman 'A' got {timesr}"
        );
        assert!((timesb - 8.664).abs() < 1e-3, "times-bold 'A' got {timesb}");
        assert!((cour - 7.2).abs() < 1e-3, "courier 'A' got {cour}");
    }

    #[test]
    fn courier_widths_uniform_600_across_visible_chars() {
        // Property of monospace: every WinAnsi byte in the printable
        // range has the same advance.
        let cases: &[&[u8]] = &[b"A", b"i", b"M", b"!", b"5", b" "];
        let expected = text_width(Family::Courier, false, false, b"A", 12.0);
        for c in cases {
            let w = text_width(Family::Courier, false, false, c, 12.0);
            assert!(
                (w - expected).abs() < 1e-6,
                "courier should be 600-uniform: {c:?} got {w}, expected {expected}",
            );
        }
    }

    // ── G2 bake-side embedded-font integration tests ───────────

    #[test]
    fn an_installed_font_is_embedded_and_drawn_by_glyph_number() {
        let mut e = edit_with_text("p1", 50.0, 700.0, 200.0, 14.0, "Hi");
        e.font_family = Some("Noto Sans".into());
        let (s, faces) = drawn_with(&[e], &noto_installed).expect("drawn");
        assert!(s.contains("/Cu0 12 Tf") && s.contains("> Tj") && !s.contains("(Hi)"), "{s}");
        assert!(faces.embedded["Cu0"].bytes.len() < 20_000, "only its own letters");
        assert!(faces.built_in.is_empty());
    }

    #[test]
    fn one_missing_letter_borrows_a_font_and_the_rest_stays() {
        let e = edit_with_text("p1", 50.0, 700.0, 300.0, 14.0, "Pan \u{141}ukasz wraca");
        let arial = || vec![FontInfo { family: "Arial".into(), ..noto_installed().remove(0) }];
        let (s, _) = drawn_with(&[e], &arial).expect("drawn");
        let order: Vec<usize> =
            ["(Pan ) Tj", "/Cu0 12 Tf", "> Tj", "/Ovl0 12 Tf\n1 0 0 1", "(ukasz wraca) Tj"]
                .iter()
                .map(|part| s.rfind(part).unwrap_or_else(|| panic!("{part} in {s}")))
                .collect();
        assert!(order.is_sorted(), "{s}");
        let x: Vec<f32> = extract_tms(&s).iter().map(|(x, _)| *x).collect();
        let first = text_width(Family::Helvetica, false, false, b"Pan ", 12.0);
        assert!((x[1] - x[0] - first).abs() < 0.01 && x[2] > x[1] + 5.0, "{x:?}");
    }

    fn run(text: &str) -> crate::live::StyledRun {
        crate::live::StyledRun { text: text.into(), ..Default::default() }
    }

    #[test]
    fn each_run_keeps_its_own_look() {
        use crate::live::StyledRun;
        let mut e = edit_with_text("p1", 50.0, 700.0, 300.0, 24.0, "One two three");
        e.font_family = Some("Helvetica".into());
        e.runs = vec![
            run("One "),
            StyledRun { bold: Some(true), underline: Some(true), ..run("two") },
            StyledRun { italic: Some(true), color: Some("#ff0000".into()), font_size: Some(20.0), ..run(" three") },
        ];
        let (s, faces) = drawn(&[e]);
        let font = |name: &str| {
            let found = faces.built_in.iter().find(|(_, base)| *base == name);
            found.unwrap_or_else(|| panic!("{name}: {:?}", faces.built_in)).0.clone()
        };
        for part in [
            format!("/{} 12 Tf", font("Helvetica")),
            format!("/{} 12 Tf", font("Helvetica-Bold")),
            format!("/{} 20 Tf\n1 0 0 rg", font("Helvetica-Oblique")),
        ] {
            assert!(s.contains(&part), "{part} in {s}");
        }
        assert_eq!(s.matches(" l S").count(), 1, "only the second run is underlined: {s}");
        // One baseline, a font size of the largest letter below the top.
        assert!(extract_tms(&s).iter().all(|(_, y)| *y == 704.0), "{s}");
    }

    #[test]
    fn runs_break_at_spaces_and_lines_keep_their_distance() {
        let mut e = edit_with_text("p1", 0.0, 700.0, 60.0, 30.0, "One two three four");
        e.runs = vec![run("One two "), crate::live::StyledRun { bold: Some(true), ..run("three four") }];
        let (s, _) = drawn(&[e]);
        for part in ["(One two) Tj", "(three four) Tj"] {
            assert!(s.contains(part), "{part} in {s}");
        }
        let y: Vec<f32> = extract_tms(&s).iter().map(|(_, y)| *y).collect();
        assert_eq!(y, [718.0, 703.6]);
    }

    #[test]
    fn a_missing_bold_is_imitated_with_the_right_font() {
        let mut e = edit_with_text("p1", 0.0, 700.0, 200.0, 14.0, "Bold");
        (e.font_family, e.bold, e.italic) = (Some("Noto Sans".into()), true, true);
        let (s, _) = drawn_with(&[e], &noto_installed).expect("drawn");
        assert!(s.contains("0 0 0 RG 0.4 w 2 Tr") && s.contains("1 0 0.21 1 0 702 Tm"), "{s}");
    }

    #[test]
    fn align_right_in_times_uses_times_widths_not_helvetica() {
        let mut edit = edit_with_text("p1", 50.0, 700.0, 200.0, 14.0, "Hello");
        edit.font_family = Some("Times New Roman".into());
        edit.align = Some(TextAlign::Right);
        let width = text_width(Family::Times, false, false, b"Hello", 12.0);
        let (s, _) = drawn(&[edit]);
        let x = extract_tms(&s)[0].0;
        assert!((x - (250.0 - width)).abs() < 1e-2, "got {x}: {s}");
    }

    #[test]
    fn edits_share_a_font_only_when_it_is_the_same() {
        let plain = edit_with_text("p1", 0.0, 0.0, 50.0, 14.0, "a");
        let bold = ParagraphEdit { bold: true, ..plain.clone() };
        let (s, faces) = drawn(&[plain.clone(), plain, bold]);
        let mut used: Vec<&str> = faces.built_in.values().map(String::as_str).collect();
        used.sort_unstable();
        assert_eq!(used, ["Helvetica", "Helvetica-Bold"]);
        assert_eq!((s.matches("/Ovl0 ").count(), s.matches("/Ovl1 ").count()), (2, 1), "{s}");
    }

    #[test]
    fn multiline_blank_line_consumes_one_line_height() {
        // Empty middle line should NOT emit a Tj but still advance
        // the y so subsequent lines stay vertically aligned.
        let edit = edit_with_text("p1", 0.0, 700.0, 200.0, 50.0, "First\n\nThird");
        let (stream, _) = build_overlay_stream(&[edit], "Ovl0");
        let s = std::str::from_utf8(&stream).expect("ASCII");
        let tms = extract_tms(s);
        // Two emitted Tjs (first + third); blank middle is skipped.
        assert_eq!(tms.len(), 2, "first + third only: {s}");
        // y delta between them should be 2× line height (12 * 1.2 * 2 = 28.8)
        let dy = tms[0].1 - tms[1].1;
        assert!(
            (dy - 28.8).abs() < 0.1,
            "blank line should still consume a line height: dy={dy}, stream:\n{s}"
        );
    }

    // ── Session-1 degradation-channel recording ──────────────────

    use satchel_core::fallback;

    #[test]
    fn substitution_recorded_for_unknown_family() {
        let mut e = edit_with_text("p1", 0.0, 0.0, 100.0, 14.0, "Hello");
        e.font_family = Some("Calibri".into());
        let (_, events) =
            fallback::capture(|| drawn(&[e]));
        let subs: Vec<_> = events
            .iter()
            .filter(|ev| ev.area == "font.substituted")
            .collect();
        assert_eq!(subs.len(), 1, "expected one substitution event: {events:?}");
        assert!(subs[0].detail.contains("requested='Calibri'"));
        assert!(subs[0].detail.contains("used='Helvetica'"));
        assert!(subs[0].detail.contains("paragraph=p1"));
    }

    #[test]
    fn no_substitution_recorded_for_faithful_families() {
        for family in [None, Some("Helvetica"), Some("Times New Roman"), Some("Courier New"), Some("")] {
            let mut e = edit_with_text("p1", 0.0, 0.0, 100.0, 14.0, "Hello");
            e.font_family = family.map(str::to_string);
            let (_, events) =
                fallback::capture(|| drawn(&[e]));
            assert!(
                events.is_empty(),
                "family {family:?} is faithful/default — no event expected, got {events:?}"
            );
        }
    }

    #[test]
    fn substitution_detail_format_parses() {
        // FORMAT PIN (Session 4, assigned Session-2 debt): the TS
        // severity classifier parses requested='…' out of the detail;
        // a drift here silently downgrades fidelity→info on the TS
        // side. The capture must be NON-EMPTY and the bare primary
        // family even when font_family arrives as a quoted CSS stack
        // (whose own leading quote used to poison the capture).
        let mut e = edit_with_text("p1", 0.0, 0.0, 100.0, 14.0, "Hello");
        e.font_family = Some("'Verdanq', -apple-system, 'Segoe UI', Helvetica, sans-serif".into());
        let (_, events) =
            fallback::capture(|| drawn(&[e]));
        let sub = events
            .iter()
            .find(|ev| ev.area == "font.substituted")
            .expect("stack without a Std-14 token must record font.substituted");
        // Same regex shape the TS classifier uses.
        let start = sub
            .detail
            .find("requested='")
            .expect("detail carries requested='")
            + "requested='".len();
        let end = sub.detail[start..]
            .find('\'')
            .map(|i| start + i)
            .expect("requested capture closes");
        assert_eq!(
            &sub.detail[start..end],
            "Verdanq",
            "capture must be the bare primary family: {}",
            sub.detail
        );
    }

    #[test]
    fn primary_family_strips_stack_and_quotes() {
        assert_eq!(primary_family("'Verdanq', Helvetica"), "Verdanq");
        assert_eq!(primary_family("\"Open Sans\", serif"), "Open Sans");
        assert_eq!(primary_family("Lato"), "Lato");
        assert_eq!(primary_family(""), "");
    }

    #[test]
    fn v2_builder_records_nothing_on_clean_encodable_edit() {
        // Faithful family, encodable ASCII, valid colors, left align:
        // the strict-pass baseline — ZERO events.
        let mut e = edit_with_text("p1", 10.0, 700.0, 300.0, 20.0, "Plain ASCII text");
        e.background_color = Some("#FFFFFF".into());
        e.color = Some("#000000".into());
        let (_, events) = fallback::capture(|| drawn(std::slice::from_ref(&e)));
        assert!(
            events.is_empty(),
            "clean edit must record nothing: {events:?}"
        );
    }

    #[test]
    fn justify_without_spaces_recorded() {
        // Two lines; the FIRST (non-last) justified line has no
        // spaces → Tw fallback to left-aligned, recorded.
        let mut e = edit_with_text("p1", 10.0, 700.0, 500.0, 40.0, "NoSpacesInThisLine\nshort tail");
        e.align = Some(TextAlign::Justify);
        let (_, events) = fallback::capture(|| drawn(std::slice::from_ref(&e)));
        assert!(
            events
                .iter()
                .any(|ev| ev.area == "layout.justify_no_spaces" && ev.detail.contains("p1")),
            "expected layout.justify_no_spaces: {events:?}"
        );
    }

    #[test]
    fn unparseable_color_recorded_missing_color_silent() {
        // Present-but-garbage color records:
        let mut bad = edit_with_text("p1", 0.0, 0.0, 100.0, 14.0, "x");
        bad.background_color = Some("chartreuse-ish".into());
        let (_, events) = fallback::capture(|| drawn(std::slice::from_ref(&bad)));
        assert!(
            events.iter().any(|ev| ev.area == "color.parse_failed_default"
                && ev.detail.contains("chartreuse-ish")),
            "expected color.parse_failed_default: {events:?}"
        );
        // Absent color is the designed default — silent:
        let none = edit_with_text("p2", 0.0, 0.0, 100.0, 14.0, "x");
        let (_, events) = fallback::capture(|| drawn(std::slice::from_ref(&none)));
        assert!(
            events.is_empty(),
            "missing color must stay silent: {events:?}"
        );
    }

    /// What a save does when the text cannot be changed in place: the old text is
    /// removed, then the new text drawn.
    fn drawn_over(bytes: &[u8], edit: &ParagraphEdit, rotation: Option<i32>) -> Vec<u8> {
        let around = crate::commands::verify::StripBbox {
            page_index: 0,
            x: edit.bbox.x,
            y: edit.bbox.y,
            width: edit.bbox.width,
            height: edit.bbox.height,
            coord_space: Some("css".into()),
            rotation,
            precise: false,
        };
        let (bytes, removed, _) =
            crate::commands::verify::strip_text_impl(bytes.to_vec(), vec![around]).expect("strip");
        assert_eq!(removed, [1], "only the edited line goes");
        let mut model = EditModel::default();
        model.pages.insert(0, crate::live::PageEdits { paragraphs: vec![edit.clone()], rotation });
        bake_edit_model(&bytes, &model).expect("bake").0
    }

    use crate::pdf_engine::redact_split::tests::{on_engine, page_with, text_of, with_pdfium};

    #[test]
    fn only_the_edited_line_is_replaced_and_its_font_stays() {
        on_engine(|| {
            with_pdfium(|_| ());
            // Tails of the line above reach into the box around the second one.
            let page = page_with(
                "BT /F1 15 Tf 72 700 Td (Happy gypsy) Tj 0 -18 Td (Second) Tj 0 -18 Td (Third) Tj ET",
            );
            let mut edit = edit_with_text("p1", 70.0, 93.0, 60.0, 19.0, "New");
            (edit.font_size, edit.font_family) = (15.0, Some("Helvetica, sans-serif".into()));
            let out = drawn_over(&page, &edit, None);
            let text = text_of(&out);
            let mut words: Vec<&str> = text.split(' ').collect();
            words.sort_unstable();
            assert_eq!(words, ["Happy", "New", "Third", "gypsy"]);

            // The only text in its font: pdfium takes the font off the page.
            let page = page_with("BT /F1 15 Tf 72 682 Td (Second) Tj ET");
            let out = drawn_over(&page, &edit, None);
            assert_eq!(text_of(&out), "New");
            let doc = Document::load_mem(&out).expect("load");
            let fonts = crate::pdf_engine::form_unpack::page_resources(&doc, doc.get_pages()[&1])
                .and_then(|r| r.get(b"Font").ok()?.as_dict().ok().cloned())
                .expect("fonts");
            let names: Vec<_> = fonts.iter().map(|(name, _)| String::from_utf8_lossy(name)).collect();
            assert_eq!(names, ["F1"], "drawn with the font it had");
        });
    }

    #[test]
    fn new_text_lands_where_the_old_was_on_a_turned_page() {
        on_engine(|| {
            with_pdfium(|_| ());
            let as_shown = [0, 90, 180, 270].map(|turned| (turned, None));
            // Text that lies on its side or upside down on the page as shown.
            let lying = [(0, Some(90)), (90, Some(0)), (270, Some(90))];
            for (turned, rotation) in as_shown.into_iter().chain(lying) {
                let with_content = |content: &str| {
                    let mut doc = Document::load_mem(&page_with(content)).expect("load");
                    let id = doc.get_pages()[&1];
                    let page = doc.get_object_mut(id).expect("page").as_dict_mut().expect("dict");
                    page.set("Rotate", turned);
                    let cropped = [10, 20, 560, 720].map(lopdf::Object::Integer);
                    page.set("CropBox", cropped.to_vec());
                    let frame = PageFrame::turned(&doc, id, rotation).expect("frame");
                    let mut out = Vec::new();
                    doc.save_to(&mut out).expect("save");
                    (out, frame)
                };
                let (_, frame) = with_content("");
                let upright: Vec<String> = frame.to_page().iter().map(|n| n.to_string()).collect();
                let (page, _) = with_content(&format!(
                    "q {} cm BT /F1 15 Tf 72 400 Td (Old) Tj 0 -100 Td (Other) Tj ET Q",
                    upright.join(" ")
                ));
                let y = frame.height as f32 - 400.0 - 15.0;
                let mut edit = edit_with_text("p1", 72.0, y, 30.0, 15.0, "New");
                edit.font_size = 15.0;
                let out = drawn_over(&page, &edit, rotation);
                let place = with_pdfium(|pdfium| {
                    use pdfium_render::prelude::*;
                    let doc = pdfium.load_pdf_from_byte_slice(&out, None).expect("load");
                    let page = doc.pages().get(0).expect("page");
                    let found = page.objects().iter().find_map(|object| {
                        let text = object.as_text_object()?;
                        let m = (text.text() == "New").then(|| text.matrix().ok())??;
                        Some([m.a(), m.b(), m.c(), m.d(), m.e(), m.f()].map(f64::from))
                    });
                    found.expect("new text")
                });
                let shown = crate::pdf_engine::page_frame::then(place, frame.to_shown);
                for (is, wanted) in shown.iter().zip([1.0, 0.0, 0.0, 1.0, 72.0, 400.0]) {
                    assert!((is - wanted).abs() < 0.01, "turned {turned}: {shown:?}");
                }
            }
        });
    }

    #[test]
    fn page_height_parse_failure_recorded() {
        // Garbage bytes: read_page_heights fails → recorded; the bake
        // itself may also fail downstream — the EVENT is the contract.
        let mut pages = std::collections::HashMap::new();
        pages.insert(
            0u32,
            crate::live::PageEdits {
                paragraphs: vec![edit_with_text("p1", 0.0, 0.0, 100.0, 14.0, "x")],
                ..Default::default()
            },
        );
        let model = EditModel {
            pages,
            ..Default::default()
        };
        let (_, events) =
            fallback::capture(|| bake_edit_model(b"not a pdf at all", &model));
        assert!(
            events
                .iter()
                .any(|ev| ev.area == "geometry.page_height_unavailable"),
            "expected geometry.page_height_unavailable: {events:?}"
        );
    }
}

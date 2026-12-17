//! Changes a line of text that is written in pieces that look different, such as
//! a sentence with a bold word in it.
//!
//! Only the pieces that hold the change are written again. The ones after it keep
//! their own font, size and color and are moved along the line.

use std::collections::HashMap;
use std::ops::Range;

use lopdf::content::Operation;
use lopdf::{Object, StringFormat};

use super::text_rewrite::{encode_text, ligature_expansion, FontMeta, RunInfo};
use crate::Result;

/// How letters look. Anything that can be compared will do.
pub(super) type Look = (bool, bool, bool, bool, String, i64);

/// The line before and after the change. The looks are per character, and are
/// `None` when the app could not tell what the pieces look like.
pub(super) struct Change<'a> {
    pub old: &'a str,
    pub new: &'a str,
    pub looks: Option<(&'a [Look], &'a [Look])>,
}

/// What becomes of one piece.
#[derive(Debug, PartialEq)]
pub(super) struct NewPiece {
    pub op_idx: usize,
    /// `None` when its text stays as it is.
    pub text: Option<(Vec<u8>, StringFormat)>,
    /// Put in front of the text to move it, in thousandths of the font size.
    pub kern: f32,
}

/// True when some of these pieces do not look like the first.
pub(super) fn look_different(pieces: &[RunInfo]) -> bool {
    let mut shown = pieces.iter().filter(|p| !p.decoded.trim().is_empty());
    shown.next().is_some_and(|first| {
        shown.any(|p| {
            p.font_name != first.font_name
                || p.setting.fill != first.setting.fill
                || (size_on_page(p) - size_on_page(first)).abs() > 0.05
        })
    })
}

fn size_on_page(piece: &RunInfo) -> f32 {
    piece.font_size * piece.setting.scale
}

/// Where each piece is in the text of the line, in bytes. The app gets a gap
/// between two pieces as a space that is in neither of them.
fn places_in(pieces: &[RunInfo], line: &str) -> Option<Vec<Range<usize>>> {
    let mut at = 0;
    let mut out = Vec::with_capacity(pieces.len());
    for piece in pieces {
        let mut from = None;
        for c in piece.decoded.chars() {
            let one = [c];
            let spelled = ligature_expansion(c).map_or_else(|| one.iter().collect(), String::from);
            for c in spelled.chars() {
                let next = line[at..].chars().next();
                if c.is_whitespace() {
                    if let Some(space) = next.filter(|n| n.is_whitespace()) {
                        from.get_or_insert(at);
                        at += space.len_utf8();
                    }
                    continue;
                }
                let gap = next.filter(|n| n.is_whitespace()).map_or(0, char::len_utf8);
                if !line[at + gap..].starts_with(c) {
                    return None;
                }
                from.get_or_insert(at + gap);
                at += gap + c.len_utf8();
            }
        }
        out.push(from.unwrap_or(at)..at);
    }
    line[at..].trim().is_empty().then_some(out)
}

/// The part of `old` that is different, and what it becomes.
fn difference<'a>(old: &str, new: &'a str) -> (Range<usize>, &'a str) {
    let same = |a: &mut dyn Iterator<Item = char>, b: &mut dyn Iterator<Item = char>| -> usize {
        a.zip(b).take_while(|(a, b)| a == b).map(|(a, _)| a.len_utf8()).sum()
    };
    let head = same(&mut old.chars(), &mut new.chars());
    let tail = same(&mut old[head..].chars().rev(), &mut new[head..].chars().rev());
    (head..old.len() - tail, &new[head..new.len() - tail])
}

/// Width on the page of text set like `piece`. `None` when the font does not say.
fn width_of(text: &str, piece: &RunInfo, meta: &FontMeta) -> Option<f32> {
    let set = &piece.setting;
    let mut width = 0.0;
    for c in text.chars() {
        let space = if c == ' ' && meta.code_width == 1 { set.word_space } else { 0.0 };
        width += meta.widths.get(&c)? * piece.font_size / 1000.0 + set.char_space + space;
    }
    Some(width * set.stretch * set.scale)
}

/// The same for text that is there, with the moves inside it.
fn advance_of(op: &Operation, piece: &RunInfo, meta: &FontMeta) -> Option<f32> {
    let moves: f32 = match op.operands.first() {
        Some(Object::Array(items)) => items
            .iter()
            .map(|item| match item {
                Object::Integer(n) => *n as f32,
                Object::Real(n) => *n,
                _ => 0.0,
            })
            .sum(),
        _ => 0.0,
    };
    let set = &piece.setting;
    let moved = moves * piece.font_size / 1000.0 * set.stretch * set.scale;
    Some(width_of(&piece.decoded, piece, meta)? - moved)
}

/// Works out the pieces of a changed line. `None` when it cannot be done this
/// way, so nothing may be changed before every line is worked out.
pub(super) fn plan_line(
    operations: &[Operation],
    pieces: &[RunInfo],
    change: &Change,
    fonts: &HashMap<String, FontMeta>,
) -> Result<Option<Vec<NewPiece>>> {
    let Some((changed, texts)) = new_texts(pieces, change) else {
        return Ok(None);
    };
    let Some(kerns) = find_places(operations, pieces, change.old, &changed, &texts, fonts) else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for ((piece, text), kern) in pieces.iter().zip(texts).zip(kerns) {
        let text = match text {
            Some(text) => {
                let format = match operations[piece.op_idx].operands.first() {
                    Some(Object::String(_, format)) => *format,
                    _ => StringFormat::Hexadecimal,
                };
                Some((encode_text(&text, &fonts[&piece.font_name])?, format))
            }
            None => None,
        };
        if text.is_some() || kern != 0.0 {
            out.push(NewPiece { op_idx: piece.op_idx, text, kern });
        }
    }
    Ok(Some(out))
}

/// What was worked out about a change.
struct Changed {
    /// In the old line.
    range: Range<usize>,
    /// The piece that takes the new text.
    into: usize,
    places: Vec<Range<usize>>,
    /// Up to here the old line is part of the text of that piece.
    used: usize,
}

/// The new text of every piece, `None` where it stays.
fn new_texts(pieces: &[RunInfo], change: &Change) -> Option<(Changed, Vec<Option<String>>)> {
    let Change { old, new, looks } = *change;
    let places = places_in(pieces, old)?;
    let (range, text) = difference(old, new);

    // The new text goes to the letter next to it that looks the way it should.
    let visible = |(_, c): &(usize, char)| !c.is_whitespace();
    let before = old[..range.start].char_indices().filter(visible).last();
    let replaced = old[range.clone()].char_indices().find(visible).map(|(i, c)| (range.start + i, c));
    let after = old[range.end..].char_indices().find(visible).map(|(i, c)| (range.end + i, c));
    let character = |text: &str, at: usize| text[..at].chars().count();
    let wanted: Vec<&Look> = match looks {
        Some((_, new_looks)) => text
            .char_indices()
            .filter(visible)
            .map(|(i, _)| new_looks.get(character(new, range.start + i)))
            .collect::<Option<_>>()?,
        None => Vec::new(),
    };
    let fits = |at: usize| match looks {
        Some((old_looks, _)) => {
            let look = old_looks.get(character(old, at));
            look.is_some_and(|look| wanted.iter().all(|w| *w == look))
        }
        None => true,
    };
    let (at, _) = [replaced, before, after].into_iter().flatten().find(|(at, _)| fits(*at))?;
    let into = places.iter().position(|place| place.contains(&at))?;

    // A space after the change that no piece holds goes with the new text, unless
    // the change stops where a piece does.
    let next = places.iter().enumerate().position(|(i, p)| i > into && p.end > range.end);
    let mut used = range.end.max(places[into].end);
    if let Some(next) = next.filter(|_| places[into].end <= range.end) {
        let from = places[next].start;
        if from > range.end && !places[..next].iter().any(|p| p.end == range.end) {
            used = from;
        }
    }

    let texts = places
        .iter()
        .enumerate()
        .map(|(i, place)| {
            if i == into {
                let head = &old[place.start.min(range.start)..range.start];
                let head = if place.start < range.start { head } else { "" };
                return Some(format!("{head}{text}{}", &old[range.end..used]));
            }
            let kept = if i < into {
                place.start..place.end.min(range.start)
            } else {
                place.start.max(used)..place.end
            };
            if kept == *place {
                return None;
            }
            Some(old.get(kept).unwrap_or("").to_string())
        })
        .collect();
    Some((Changed { range, into, places, used }, texts))
}

/// How far to move every piece so that the line reads on after the change.
fn find_places(
    operations: &[Operation],
    pieces: &[RunInfo],
    old: &str,
    changed: &Changed,
    texts: &[Option<String>],
    fonts: &HashMap<String, FontMeta>,
) -> Option<Vec<f32>> {
    let Changed { range, into, places, used } = changed;
    // Where the old pieces start and end on the page.
    let mut spans: Vec<Range<f32>> = Vec::with_capacity(pieces.len());
    for piece in pieces {
        let set = &piece.setting;
        if !set.upright || piece.font_size <= 0.0 || set.stretch <= 0.0 {
            return None;
        }
        let own = piece.place.filter(|place| place.exact).map(|place| place.x);
        let start = own.or_else(|| spans.last().map(|before| before.end)).or(piece.place.map(|p| p.x))?;
        let advance = advance_of(&operations[piece.op_idx], piece, fonts.get(&piece.font_name)?)?;
        spans.push(start..start + advance);
    }
    let width = |i: usize, text: &str| width_of(text, &pieces[i], &fonts[&pieces[i].font_name]);
    let inside = |i: usize, at: usize| -> Option<f32> {
        let (place, span) = (&places[i], &spans[i]);
        if at <= place.start {
            return Some(span.start);
        }
        if at >= place.end {
            return Some(span.end);
        }
        let whole = width(i, &old[place.clone()])?;
        Some(span.start + width(i, &old[place.start..at])? * (span.end - span.start) / whole.max(0.01))
    };
    // Where a character of the old line was. Between two pieces it is the end of
    // the first one, so that the space between them stays the same.
    let at = |byte: usize| -> Option<f32> {
        let holds = places.iter().position(|p| p.end == byte && p.start < byte);
        let holds = holds.or_else(|| places.iter().position(|p| byte < p.end))?;
        inside(holds, byte)
    };

    let start = if places[*into].start <= range.start { spans[*into].start } else { at(range.start)? };
    let end = start + width(*into, texts[*into].as_deref()?)?;
    let follows = places.iter().enumerate().any(|(i, p)| i > *into && p.end > *used);
    let moved = if follows { end - at(*used)? } else { 0.0 };

    let mut kerns = vec![0.0; pieces.len()];
    let mut pen = spans[0].start;
    for (i, piece) in pieces.iter().enumerate() {
        // Where it would come out without a move.
        let own = piece.place.is_some_and(|place| place.exact);
        let comes_out = if own || i == 0 { spans[i].start } else { pen };
        if texts[i].as_deref() == Some("") {
            pen = comes_out;
            continue;
        }
        let wanted = match i.cmp(into) {
            std::cmp::Ordering::Less => spans[i].start,
            std::cmp::Ordering::Equal => start,
            std::cmp::Ordering::Greater => inside(i, places[i].start.max(*used))? + moved,
        };
        let length = match &texts[i] {
            Some(text) => width(i, text)?,
            None => spans[i].end - spans[i].start,
        };
        pen = wanted + length;
        let by = wanted - comes_out;
        if by.abs() > 0.01 {
            let set = &piece.setting;
            kerns[i] = -by * 1000.0 / (piece.font_size * set.stretch * set.scale);
        }
    }
    Some(kerns)
}

/// Writes one piece back.
pub(super) fn write_piece(op: &mut Operation, piece: NewPiece) {
    let mut shown = match (piece.text, op.operands.first()) {
        (Some((bytes, format)), _) => vec![Object::String(bytes, format)],
        (None, Some(Object::Array(items))) => items.clone(),
        (None, _) => op.operands.clone(),
    };
    if piece.kern != 0.0 {
        shown.insert(0, Object::Real(piece.kern));
    }
    if shown.len() == 1 && op.operator == "Tj" {
        op.operands = shown;
    } else {
        op.operator = "TJ".into();
        op.operands = vec![Object::Array(shown)];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::{ParagraphEdit, StyledRun};
    use crate::pdf_engine::text_rewrite::tests::{line_after, operation, single_byte_latin_meta};

    /// Plain letters are half the font size wide, bold ones 0.6.
    fn fonts() -> HashMap<String, FontMeta> {
        ["F1", "F2"]
            .into_iter()
            .zip([500.0, 600.0])
            .map(|(name, width)| {
                let mut meta = single_byte_latin_meta();
                meta.widths = meta.reverse_cmap.keys().map(|c| (*c, width)).collect();
                (name.to_string(), meta)
            })
            .collect()
    }

    fn tf(name: &str) -> Operation {
        operation("Tf", vec![Object::Name(name.as_bytes().to_vec()), Object::Real(10.0)])
    }

    fn tj(text: &str) -> Operation {
        operation("Tj", vec![Object::string_literal(text)])
    }

    /// "bring the signed form to us", where one piece follows on the other.
    fn following() -> Vec<Operation> {
        let mut ops = vec![
            operation("BT", vec![]),
            operation("Td", vec![Object::Real(100.0), Object::Real(700.0)]),
        ];
        for (font, text) in [("F1", "bring the "), ("F2", "signed form"), ("F1", " to us")] {
            ops.extend([tf(font), tj(text)]);
        }
        ops.push(operation("ET", vec![]));
        ops
    }

    /// The same with a place of its own for every piece, and the spaces left out.
    fn placed() -> Vec<Operation> {
        let mut ops = Vec::new();
        for (font, x, text) in
            [("F1", 100.0, "bring the"), ("F2", 150.0, "signed form"), ("F1", 221.0, "to us")]
        {
            ops.extend([
                operation("BT", vec![]),
                tf(font),
                operation("Td", vec![Object::Real(x), Object::Real(700.0)]),
                tj(text),
                operation("ET", vec![]),
            ]);
        }
        ops
    }

    const OLD: &str = "bring the signed form to us";

    fn run(text: &str, bold: bool) -> StyledRun {
        StyledRun { text: text.into(), bold: bold.then_some(true), ..Default::default() }
    }

    fn edit(new: &str, runs: Vec<StyledRun>) -> ParagraphEdit {
        let source = vec![run("bring the ", false), run("signed form", true), run(" to us", false)];
        ParagraphEdit {
            original_text: OLD.into(),
            new_text: new.into(),
            font_size: 10.0,
            source_runs: if runs.is_empty() { vec![] } else { source },
            runs,
            ..Default::default()
        }
    }

    /// Font, start and text of every piece after the edit.
    fn after(ops: Vec<Operation>, edit: &ParagraphEdit) -> Option<Vec<(String, f32, String)>> {
        line_after(ops, edit, &fonts())
    }

    fn line(pieces: &[(&str, f32, &str)]) -> Option<Vec<(String, f32, String)>> {
        Some(pieces.iter().map(|(f, x, t)| (f.to_string(), *x, t.to_string())).collect())
    }

    #[test]
    fn a_bold_word_after_the_change_stays_bold() {
        let changed = edit("take the signed form to us", vec![]);
        assert_eq!(
            after(following(), &changed),
            line(&[("F1", 100.0, "take the "), ("F2", 145.0, "signed form"), ("F1", 211.0, " to us")]),
        );
        assert_eq!(
            after(placed(), &changed),
            line(&[("F1", 100.0, "take the"), ("F2", 145.0, "signed form"), ("F1", 216.0, "to us")]),
        );
        // Longer text pushes the rest of the line on.
        assert_eq!(
            after(placed(), &edit("please bring the signed form to us", vec![])),
            line(&[
                ("F1", 100.0, "please bring the"),
                ("F2", 185.0, "signed form"),
                ("F1", 256.0, "to us"),
            ]),
        );
    }

    #[test]
    fn a_change_in_the_bold_word_is_bold() {
        assert_eq!(
            after(placed(), &edit("bring the signed letter to us", vec![])),
            line(&[("F1", 100.0, "bring the"), ("F2", 150.0, "signed letter"), ("F1", 233.0, "to us")]),
        );
        // Without the bold words, the rest moves up.
        assert_eq!(
            after(following(), &edit("bring the to us", vec![])),
            line(&[("F1", 100.0, "bring the "), ("F1", 150.0, "to us")]),
        );
    }

    #[test]
    fn a_new_word_next_to_the_bold_one_looks_the_way_it_was_typed() {
        let new = "bring the new signed form to us";
        let plain = vec![run("bring the new ", false), run("signed form", true), run(" to us", false)];
        assert_eq!(
            after(placed(), &edit(new, plain)),
            line(&[
                ("F1", 100.0, "bring the new "),
                ("F2", 170.0, "signed form"),
                ("F1", 241.0, "to us"),
            ]),
        );
        let bold = vec![run("bring the ", false), run("new signed form", true), run(" to us", false)];
        assert_eq!(
            after(placed(), &edit(new, bold)),
            line(&[("F1", 100.0, "bring the"), ("F2", 150.0, "new signed form"), ("F1", 245.0, "to us")]),
        );
        let after_it = vec![run("bring the ", false), run("signed form now", true), run(" to us", false)];
        assert_eq!(
            after(following(), &edit("bring the signed form now to us", after_it)),
            line(&[
                ("F1", 100.0, "bring the "),
                ("F2", 150.0, "signed form now "),
                ("F1", 246.0, "to us"),
            ]),
        );
    }

    #[test]
    fn a_change_over_two_pieces_leaves_the_rest_of_the_second() {
        assert_eq!(
            after(following(), &edit("bring a stamped form to us", vec![])),
            line(&[
                ("F1", 100.0, "bring a stamp"),
                ("F2", 165.0, "ed form"),
                ("F1", 207.0, " to us"),
            ]),
        );
    }

    #[test]
    fn the_bold_words_can_go_while_the_app_knows_they_were_bold() {
        let mut changed = edit("bring the to us", vec![run("bring the to us", false)]);
        changed.runs = vec![];
        assert_eq!(
            after(placed(), &changed),
            line(&[("F1", 100.0, "bring the"), ("F1", 150.0, "to us")]),
        );
    }

    #[test]
    fn a_look_that_no_piece_has_is_left_to_the_overlay() {
        let mut runs = vec![run("bring the new ", false), run("signed form", true), run(" to us", false)];
        runs.insert(1, StyledRun { text: "red ".into(), color: Some("#ff0000".into()), ..Default::default() });
        assert_eq!(after(placed(), &edit("bring the new red signed form to us", runs)), None);
    }

    #[test]
    fn spaces_set_wider_in_a_full_line_stay_wide() {
        let mut ops = following();
        ops.insert(1, operation("Tw", vec![Object::Real(2.0)]));
        assert_eq!(
            after(ops, &edit("take the signed form to us", vec![])),
            line(&[("F1", 100.0, "take the "), ("F2", 149.0, "signed form"), ("F1", 217.0, " to us")]),
        );
    }
}

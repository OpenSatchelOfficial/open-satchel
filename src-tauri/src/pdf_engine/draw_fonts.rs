//! Decides which font draws which letter when edited text is drawn again.
//!
//! In order: the font the page already has, the same font installed on this
//! computer, the same font with bold or italic imitated, and only then a similar
//! one. A letter the chosen font does not have is drawn by the next font that
//! has it, so one `Ł` does not change the look of the whole paragraph.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use lopdf::{Dictionary, Document, Object, ObjectId};
use satchel_core::fallback::record;
use ttf_parser::Face as TtfFace;

use super::bake::{encode_winansi, primary_family, resolve_family, text_width, Family};
use super::fonts::strip_subset_tag;
use super::text_rewrite::{font_meta, get_page_fonts_dict};
use super::types::EmbeddedFontPayload;
use crate::commands::font::{font_subset, FontInfo};

/// Below this share of its letters a font is not worth starting with: a few
/// letters in one font and the rest in another looks worse than one font.
const WORTH_STARTING_WITH: f32 = 0.6;

/// Fonts that come with the common systems and between them cover most scripts.
const WIDE_COVERAGE: [&str; 16] = [
    "Segoe UI",
    "Microsoft YaHei",
    "Yu Gothic",
    "MS Gothic",
    "Malgun Gothic",
    "Nirmala UI",
    "Leelawadee UI",
    "Segoe UI Symbol",
    "Segoe UI Historic",
    "Arial Unicode MS",
    "PingFang SC",
    "DejaVu Sans",
    "Liberation Sans",
    "Noto Sans",
    "Noto Sans CJK SC",
    "Segoe UI Emoji",
];

/// A font name taken apart: `ABCDEF+Arial-BoldMT` is Arial, bold.
#[derive(Debug, Clone, PartialEq)]
pub struct FontName {
    pub family: String,
    pub bold: bool,
    pub italic: bool,
}

fn letters_only(name: &str) -> String {
    name.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// `name` without `end`, when there is something left of it.
fn without<'a>(name: &'a str, end: &str) -> Option<&'a str> {
    let at = name.len().checked_sub(end.len()).filter(|at| name.is_char_boundary(*at))?;
    let rest = name[..at].trim_end_matches(['-', ' ', '_']);
    (name[at..].eq_ignore_ascii_case(end) && !rest.is_empty()).then_some(rest)
}

/// Bold and italic, when `word` says nothing else.
fn style_word(word: &str) -> Option<(bool, bool)> {
    let name = FontName::parse(&format!("x-{}", word.trim()));
    (name.family == "x").then_some(name.style())
}

impl FontName {
    /// Reads a PDF font name, an installed family or a CSS font list.
    pub fn parse(name: &str) -> Self {
        // "Calibri,Italic" is one font, "Calibri, Arial" is a list.
        let (mut bold, mut italic) =
            name.split(',').nth(1).and_then(style_word).unwrap_or_default();
        let mut head = strip_subset_tag(primary_family(name)).trim();
        loop {
            let before = head.len();
            for end in ["PSMT", "MT", "PS"] {
                if head.ends_with(end) {
                    head = without(head, end).unwrap_or(head);
                }
            }
            for (word, b, i) in [
                ("bold", true, false),
                ("italic", false, true),
                ("oblique", false, true),
                ("regular", false, false),
                ("normal", false, false),
            ] {
                if let Some(rest) = without(head, word) {
                    (head, bold, italic) = (rest, bold || b, italic || i);
                }
            }
            if head.contains('-') && head.ends_with("It") {
                (head, italic) = (without(head, "It").unwrap_or(head), true);
            }
            head = without(head, "-Roman").unwrap_or(head);
            if head.len() == before {
                break;
            }
        }
        let family = letters_only(head);
        // Weights that stay part of the family's name still count as bold.
        bold |= family.contains("black") || family.contains("heavy");
        FontName { family, bold, italic }
    }

    fn style(&self) -> (bool, bool) {
        (self.bold, self.italic)
    }
}

/// Families every PDF reader has built in, and "no family given".
fn is_built_in(family: &str) -> bool {
    matches!(
        family,
        "" | "helvetica"
            | "times"
            | "timesroman"
            | "courier"
            | "sansserif"
            | "serif"
            | "monospace"
            | "systemui"
            | "applesystem"
    )
}

/// True when a built-in font is what was asked for and not a stand-in.
fn is_faithful(family: &str) -> bool {
    let family = FontName::parse(family).family;
    is_built_in(&family) || family == "timesnewroman" || family == "couriernew"
}

/// Letters that leave no mark and may be left out when no font has them.
pub fn is_invisible(c: char) -> bool {
    (c.is_control() && c != '\t')
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}' | '\u{feff}')
        || ('\u{fe00}'..='\u{fe0f}').contains(&c)
}

/// A font that is already in the document.
struct PageFont {
    place: Place,
    name: FontName,
    /// Character code and width (in thousandths) for each letter it can draw.
    codes: HashMap<char, (Vec<u8>, f32)>,
    /// From the font's own description, when that says more than the name.
    look: Option<Family>,
}

#[derive(Debug, Clone, PartialEq)]
enum Place {
    /// On this page, under this name.
    Here(String),
    /// On another page.
    Elsewhere(ObjectId),
}

fn get<'a>(doc: &'a Document, dict: &'a Dictionary, key: &[u8]) -> Option<&'a Object> {
    doc.dereference(dict.get(key).ok()?).ok().map(|(_, o)| o)
}

fn number(doc: &Document, object: &Object) -> Option<f32> {
    match doc.dereference(object).ok()?.1 {
        Object::Integer(n) => Some(*n as f32),
        Object::Real(n) => Some(*n),
        _ => None,
    }
}

/// Widths of a composite font by character number, and the default one.
fn cid_widths(doc: &Document, font: &Dictionary) -> (HashMap<u16, f32>, f32) {
    let default = get(doc, font, b"DW").and_then(|o| number(doc, o)).unwrap_or(1000.0);
    let mut widths = HashMap::new();
    let empty = Vec::new();
    let list = get(doc, font, b"W").and_then(|o| o.as_array().ok()).unwrap_or(&empty);
    let mut at = 0;
    while let Some(first) = list.get(at).and_then(|o| number(doc, o)) {
        let Some((_, next)) = list.get(at + 1).and_then(|o| doc.dereference(o).ok()) else { break };
        if let Ok(each) = next.as_array() {
            for (cid, width) in (first as u16..=u16::MAX).zip(each) {
                widths.extend(number(doc, width).map(|w| (cid, w)));
            }
            at += 2;
        } else {
            let last = number(doc, next).unwrap_or(first);
            let Some(width) = list.get(at + 2).and_then(|o| number(doc, o)) else { break };
            widths.extend((first as u16..=last as u16).map(|cid| (cid, width)));
            at += 3;
        }
    }
    (widths, default)
}

fn base_font(doc: &Document, font: &Dictionary) -> Option<String> {
    Some(String::from_utf8_lossy(get(doc, font, b"BaseFont")?.as_name().ok()?).into_owned())
}

/// `None` for a font new text cannot be written with.
fn page_font(doc: &Document, font: &Dictionary, place: Place) -> Option<PageFont> {
    let letters = font_meta(doc, font)?.reverse_cmap;
    let base = base_font(doc, font)?;
    let name = FontName::parse(&base);
    let mut described = font;
    // A font file can have an order of its own that nothing here tells.
    let carried = |of: &Dictionary| {
        get(doc, of, b"FontDescriptor").and_then(|o| o.as_dict().ok()).is_some_and(|d| {
            [&b"FontFile"[..], b"FontFile2", b"FontFile3"].iter().any(|key| d.has(key))
        })
    };
    if !font.has(b"ToUnicode") && !font.has(b"Encoding") && carried(font) {
        return None;
    }
    let width: Box<dyn Fn(&[u8]) -> Option<f32>> = match get(doc, font, b"Subtype")?.as_name().ok()? {
        b"Type0" => {
            // Other encodings need a table to get from a code to a character.
            if get(doc, font, b"Encoding")?.as_name().ok()? != b"Identity-H" {
                return None;
            }
            let inner = get(doc, font, b"DescendantFonts")?.as_array().ok()?.first()?;
            described = doc.dereference(inner).ok()?.1.as_dict().ok()?;
            let (widths, default) = cid_widths(doc, described);
            Box::new(move |code| {
                let cid = u16::from_be_bytes(code.try_into().ok()?);
                Some(*widths.get(&cid).unwrap_or(&default))
            })
        }
        b"Type1" | b"MMType1" | b"TrueType" => {
            let first = get(doc, font, b"FirstChar").and_then(|o| number(doc, o));
            let widths: Option<Vec<f32>> = get(doc, font, b"Widths")
                .and_then(|o| o.as_array().ok())
                .map(|list| list.iter().map(|o| number(doc, o).unwrap_or(0.0)).collect());
            match (first, widths) {
                (Some(first), Some(widths)) => Box::new(move |code| {
                    let at = usize::from(*code.first()?).checked_sub(first as usize)?;
                    widths.get(at).copied().filter(|w| *w > 0.0)
                }),
                // Only the built-in fonts may leave their widths out.
                _ if is_faithful(&base) || name.family == "arial" => {
                    let (family, bold, italic) = (resolve_family(Some(&base)), name.bold, name.italic);
                    Box::new(move |code| Some(text_width(family, bold, italic, code, 1000.0)))
                }
                _ => return None,
            }
        }
        _ => return None,
    };
    let codes = letters
        .into_iter()
        .filter_map(|(c, code)| {
            let width = width(&code)?;
            Some((c, (code, width)))
        })
        .collect();
    let flags = get(doc, described, b"FontDescriptor")
        .and_then(|o| o.as_dict().ok())
        .and_then(|d| get(doc, d, b"Flags"))
        .and_then(|o| o.as_i64().ok())
        .unwrap_or(0);
    let look = match flags {
        f if f & 1 != 0 => Some(Family::Courier),
        f if f & 2 != 0 => Some(Family::Times),
        _ => None,
    };
    Some(PageFont { place, name, codes, look })
}

/// Widths of the letters of a font, in thousandths of its size. Empty when it
/// does not say.
pub(super) fn letter_widths(doc: &Document, font: &Dictionary) -> HashMap<char, f32> {
    page_font(doc, font, Place::Here(String::new()))
        .map(|font| font.codes.into_iter().map(|(c, (_, width))| (c, width)).collect())
        .unwrap_or_default()
}

fn page_fonts(doc: &Document, page: ObjectId) -> Vec<PageFont> {
    let Some(listed) = get_page_fonts_dict(doc, page) else {
        return Vec::new();
    };
    let mut fonts: Vec<(String, PageFont)> = listed
        .iter()
        .filter_map(|(name, font)| {
            let name = String::from_utf8_lossy(name).into_owned();
            let font = doc.dereference(font).ok()?.1.as_dict().ok()?;
            Some((name.clone(), page_font(doc, font, Place::Here(name))?))
        })
        .collect();
    fonts.sort_by(|a, b| a.0.cmp(&b.0));
    fonts.into_iter().map(|(_, font)| font).collect()
}

#[derive(Debug, Clone, PartialEq)]
enum Source {
    Page(usize),
    BuiltIn(&'static str),
    File(String),
}

/// One way to draw letters: a font, plus the styles it has to imitate.
struct Candidate {
    source: Source,
    family: Family,
    /// What to call it when the user is told about it.
    label: String,
    bold: bool,
    italic: bool,
    embolden: bool,
    skew: bool,
    font: Option<Vec<u8>>,
    /// Letters some edit draws with it.
    used: BTreeSet<char>,
}

/// A font as the drawing code sees it.
#[derive(Debug)]
pub struct Face {
    pub resource: String,
    pub embolden: bool,
    pub skew: bool,
    /// Word spacing (`Tw`) only works on one-byte spaces.
    pub one_byte: bool,
    codes: HashMap<char, (Vec<u8>, f32)>,
}

/// A plainer letter that does the same job when a font lacks the fancy one.
fn plainer(c: char) -> char {
    match c {
        '\u{a0}' | '\u{202f}' | '\u{2009}' | '\t' => ' ',
        '\u{2011}' => '-',
        c => c,
    }
}

impl Face {
    /// Character code and width in thousandths of the font size.
    pub fn glyph(&self, c: char) -> Option<(&[u8], f32)> {
        let (code, width) = self.codes.get(&c).or_else(|| self.codes.get(&plainer(c)))?;
        Some((code, *width))
    }
}

/// What one page needs: the fonts, and which of them each edit uses.
#[derive(Debug, Default)]
pub struct PageFaces {
    pub faces: Vec<Face>,
    /// Per edit and style, the faces to try for each letter, best first.
    per_edit: HashMap<(usize, bool, bool), Vec<usize>>,
    /// Resource name and PostScript name of built-in fonts to add.
    pub built_in: HashMap<String, String>,
    /// Resource name and object of fonts that other pages already use.
    pub shared: HashMap<String, ObjectId>,
    pub embedded: HashMap<String, EmbeddedFontPayload>,
}

impl PageFaces {
    pub fn face_for(&self, edit: usize, bold: bool, italic: bool, c: char) -> Option<usize> {
        let order = self.per_edit.get(&(edit, bold, italic))?;
        order.iter().copied().find(|i| self.faces[*i].glyph(c).is_some())
    }

    /// Built-in Helvetica under one name for every edit.
    #[cfg(test)]
    pub fn helvetica_as(resource: &str) -> Self {
        let face = Face {
            resource: resource.into(),
            embolden: false,
            skew: false,
            one_byte: true,
            codes: built_in_codes(Family::Helvetica, false, false),
        };
        let styles = [(false, false), (false, true), (true, false), (true, true)];
        let per_edit =
            (0..64).flat_map(|edit| styles.map(|(b, i)| ((edit, b, i), vec![0]))).collect();
        PageFaces { faces: vec![face], per_edit, ..Default::default() }
    }
}

fn built_in_codes(family: Family, bold: bool, italic: bool) -> HashMap<char, (Vec<u8>, f32)> {
    ('\u{20}'..='\u{2122}')
        .filter_map(|c| {
            let code = encode_winansi(c.encode_utf8(&mut [0; 4]));
            let width = text_width(family, bold, italic, &code, 1000.0);
            (code.len() == 1).then_some((c, (code, width)))
        })
        .collect()
}

pub fn built_in_name(family: Family, bold: bool, italic: bool) -> &'static str {
    match (family, bold, italic) {
        (Family::Helvetica, false, false) => "Helvetica",
        (Family::Helvetica, true, false) => "Helvetica-Bold",
        (Family::Helvetica, false, true) => "Helvetica-Oblique",
        (Family::Helvetica, true, true) => "Helvetica-BoldOblique",
        (Family::Times, false, false) => "Times-Roman",
        (Family::Times, true, false) => "Times-Bold",
        (Family::Times, false, true) => "Times-Italic",
        (Family::Times, true, true) => "Times-BoldItalic",
        (Family::Courier, false, false) => "Courier",
        (Family::Courier, true, false) => "Courier-Bold",
        (Family::Courier, false, true) => "Courier-Oblique",
        (Family::Courier, true, true) => "Courier-BoldOblique",
    }
}

/// Text that needs a font: the letters one edit draws in one style.
pub struct Wanted<'a> {
    pub edit: usize,
    pub paragraph: &'a str,
    pub family: &'a str,
    pub bold: bool,
    pub italic: bool,
    pub letters: BTreeSet<char>,
}

pub struct Chooser<'a> {
    doc: Option<&'a Document>,
    page_fonts: Vec<PageFont>,
    /// Families that were looked for on the other pages.
    looked_for: BTreeSet<String>,
    /// Names the page already uses. An earlier save may have added `/Ovl0`, and
    /// the text it drew must keep its font.
    taken: BTreeSet<String>,
    installed: &'a dyn Fn() -> Vec<FontInfo>,
    listed: Option<Vec<FontInfo>>,
    candidates: Vec<Candidate>,
    per_edit: HashMap<(usize, bool, bool), Vec<usize>>,
    /// The built-in family for fonts that nothing is known about.
    pub fallback: Family,
}

impl<'a> Chooser<'a> {
    pub fn new(
        page: Option<(&'a Document, ObjectId)>,
        installed: &'a dyn Fn() -> Vec<FontInfo>,
    ) -> Self {
        let taken = page
            .and_then(|(doc, id)| get_page_fonts_dict(doc, id))
            .map(|d| d.iter().map(|(k, _)| String::from_utf8_lossy(k).into_owned()).collect())
            .unwrap_or_default();
        Chooser {
            doc: page.map(|(doc, _)| doc),
            looked_for: BTreeSet::new(),
            page_fonts: page.map(|(doc, id)| page_fonts(doc, id)).unwrap_or_default(),
            taken,
            installed,
            listed: None,
            candidates: Vec::new(),
            per_edit: HashMap::new(),
            fallback: Family::Helvetica,
        }
    }

    fn can_draw(&self, candidate: usize, c: char) -> bool {
        let candidate = &self.candidates[candidate];
        [c, plainer(c)].into_iter().any(|c| match &candidate.source {
            Source::Page(i) => self.page_fonts[*i].codes.contains_key(&c),
            Source::BuiltIn(_) => encode_winansi(c.encode_utf8(&mut [0; 4])).len() == 1,
            Source::File(_) => candidate
                .font
                .as_ref()
                .and_then(|bytes| TtfFace::parse(bytes, 0).ok()?.glyph_index(c))
                .is_some(),
        })
    }

    /// The candidate's number, adding it when it is new.
    fn add(&mut self, new: Candidate) -> usize {
        let same = |c: &Candidate| {
            c.source == new.source && c.embolden == new.embolden && c.skew == new.skew
        };
        self.candidates.iter().position(same).unwrap_or_else(|| {
            self.candidates.push(new);
            self.candidates.len() - 1
        })
    }

    /// A style can be added to a font, but not taken out of it.
    fn fits(has: (bool, bool), wanted: &FontName, exact: bool) -> bool {
        let same = has == wanted.style();
        if exact {
            same
        } else {
            !same && has.0 <= wanted.bold && has.1 <= wanted.italic
        }
    }

    fn on_page(&mut self, wanted: &FontName, exact: bool) -> Vec<usize> {
        let family = self.look_of(wanted);
        let found: Vec<(usize, (bool, bool))> = self
            .page_fonts
            .iter()
            .enumerate()
            .filter(|(_, f)| f.name.family == wanted.family)
            .filter(|(_, f)| Self::fits(f.name.style(), wanted, exact))
            .map(|(i, f)| (i, f.name.style()))
            .collect();
        let mut out = Vec::new();
        for (i, (bold, italic)) in found {
            out.push(self.add(Candidate {
                source: Source::Page(i),
                family,
                label: wanted.family.clone(),
                bold: wanted.bold,
                italic: wanted.italic,
                embolden: wanted.bold && !bold,
                skew: wanted.italic && !italic,
                font: None,
                used: BTreeSet::new(),
            }));
        }
        out
    }

    /// Adds the fonts of this family that only other pages use.
    fn look_on_other_pages(&mut self, family: &str) {
        let Some(doc) = self.doc.filter(|_| self.looked_for.insert(family.into())) else {
            return;
        };
        let mut seen = BTreeSet::new();
        for page in doc.page_iter() {
            let Some(listed) = get_page_fonts_dict(doc, page) else { continue };
            for id in listed.iter().filter_map(|(_, font)| font.as_reference().ok()) {
                let font = doc.get_dictionary(id).ok().filter(|_| seen.insert(id));
                let Some(font) = font else { continue };
                let name = base_font(doc, font).map(|base| FontName::parse(&base).family);
                if name.as_deref() == Some(family) {
                    self.page_fonts.extend(page_font(doc, font, Place::Elsewhere(id)));
                }
            }
        }
    }

    /// Whether the family is a sans, a serif or a typewriter font.
    fn look_of(&self, wanted: &FontName) -> Family {
        let by_name = resolve_family(Some(&wanted.family));
        let known_sans = ["sans", "arial", "helvetica", "calibri", "verdana", "tahoma", "segoe"];
        if by_name != Family::Helvetica || known_sans.iter().any(|s| wanted.family.contains(s)) {
            return by_name;
        }
        let same_family = self.page_fonts.iter().filter(|f| f.name.family == wanted.family);
        same_family.filter_map(|f| f.look).next().unwrap_or(self.fallback)
    }

    fn installed_font(&mut self, wanted: &FontName, exact: bool) -> Option<usize> {
        if wanted.family.is_empty() {
            return None;
        }
        let list = self.listed.get_or_insert_with(self.installed);
        // A PDF names a font by its PostScript name, which can differ from the
        // family it is installed as.
        let family = list
            .iter()
            .find(|f| FontName::parse(&f.ps_name).family == wanted.family)
            .map_or_else(|| wanted.family.clone(), |f| letters_only(&f.family));
        let style = |f: &FontInfo| FontName::parse(&format!("{} {}", f.family, f.style)).style();
        let best = list
            .iter()
            // The writer cannot embed the other kind of outlines.
            .filter(|f| !f.file_name.to_lowercase().ends_with(".otf"))
            .filter(|f| {
                letters_only(&f.family) == family
                    || FontName::parse(&f.family).family == wanted.family
            })
            .filter(|f| Self::fits(style(f), wanted, exact))
            // "Regular" before "Light", and as much of the real style as there is.
            .max_by_key(|f| {
                let (bold, italic) = style(f);
                (style_word(&f.style).is_some(), u8::from(bold) + u8::from(italic))
            })?
            .clone();
        let (bold, italic) = style(&best);
        let (embolden, skew) = (wanted.bold && !bold, wanted.italic && !italic);
        let source = Source::File(best.path.clone());
        let known = |c: &Candidate| c.source == source && c.embolden == embolden && c.skew == skew;
        if let Some(at) = self.candidates.iter().position(known) {
            return Some(at);
        }
        let bytes = std::fs::read(&best.path).ok()?;
        let face = TtfFace::parse(&bytes, 0).ok()?;
        // Some makers do not allow their font inside a document.
        let restricted = face.permissions() == Some(ttf_parser::Permissions::Restricted)
            || (face.tables().os2.is_some() && !face.is_subsetting_allowed());
        if restricted || face.tables().glyf.is_none() {
            return None;
        }
        let family = self.look_of(wanted);
        Some(self.add(Candidate {
            source,
            family,
            label: best.family,
            bold: wanted.bold,
            italic: wanted.italic,
            embolden,
            skew,
            font: Some(bytes),
            used: BTreeSet::new(),
        }))
    }

    fn built_in(&mut self, family: Family, bold: bool, italic: bool) -> usize {
        let name = built_in_name(family, bold, italic);
        self.add(Candidate {
            source: Source::BuiltIn(name),
            family,
            label: name.into(),
            bold,
            italic,
            embolden: false,
            skew: false,
            font: None,
            used: BTreeSet::new(),
        })
    }

    /// Finds letters in the page's fonts, whatever family those are.
    fn from_any_page_font(
        &mut self,
        missing: &mut Vec<char>,
        order: &mut Vec<usize>,
        wanted: &Wanted,
        look: Family,
        which: fn(char) -> bool,
    ) {
        for i in 0..self.page_fonts.len() {
            let before = missing.len();
            missing.retain(|c| !which(*c) || !self.page_fonts[i].codes.contains_key(c));
            if missing.len() < before {
                order.push(self.add(Candidate {
                    source: Source::Page(i),
                    family: look,
                    label: String::new(),
                    bold: wanted.bold,
                    italic: wanted.italic,
                    embolden: false,
                    skew: false,
                    font: None,
                    used: BTreeSet::new(),
                }));
            }
        }
    }

    /// Picks the fonts for one piece of text. The letters that come back as an
    /// error cannot be drawn by anything on this computer.
    pub fn choose(&mut self, wanted: &Wanted) -> Result<(), Vec<char>> {
        let name = FontName {
            bold: wanted.bold,
            italic: wanted.italic,
            ..FontName::parse(wanted.family)
        };
        let built_in = is_built_in(&name.family);
        let look = self.look_of(&name);
        let visible: Vec<char> =
            wanted.letters.iter().copied().filter(|c| !c.is_whitespace()).collect();
        let share = |this: &Self, group: &[usize]| {
            let drawn = |c: &&char| group.iter().any(|g| this.can_draw(*g, **c));
            match visible.len() {
                0 => 1.0,
                all => visible.iter().filter(drawn).count() as f32 / all as f32,
            }
        };

        let mut same = self.on_page(&name, true);
        let complete = |this: &Self, group: &[usize]| !group.is_empty() && share(this, group) >= 1.0;
        if !complete(self, &same) {
            self.look_on_other_pages(&name.family);
            same = self.on_page(&name, true);
        }
        if built_in {
            same.push(self.built_in(look, name.bold, name.italic));
        } else if !complete(self, &same) {
            same.extend(self.installed_font(&name, true));
        }
        let mut imitated = Vec::new();
        if (name.bold || name.italic) && !complete(self, &same) {
            imitated = self.on_page(&name, false);
            if !complete(self, &imitated) {
                imitated.extend(self.installed_font(&name, false));
            }
        }
        let similar = vec![self.built_in(look, name.bold, name.italic)];
        let start = [&same, &imitated]
            .iter()
            .position(|g| !g.is_empty() && share(self, g) >= WORTH_STARTING_WITH)
            .unwrap_or(2);
        let groups = [same, imitated, similar];
        let mut order = groups[start].clone();
        for candidate in groups.iter().flatten() {
            if !order.contains(candidate) {
                order.push(*candidate);
            }
        }

        let mut missing: Vec<char> = wanted
            .letters
            .iter()
            .copied()
            .filter(|c| !order.iter().any(|g| self.can_draw(*g, *c)))
            .collect();
        // A bullet comes from a symbol font, for example.
        self.from_any_page_font(&mut missing, &mut order, wanted, look, |c| !c.is_alphanumeric());
        let relative = match look {
            Family::Helvetica => "Arial",
            Family::Times => "Times New Roman",
            Family::Courier => "Courier New",
        };
        for family in std::iter::once(relative).chain(WIDE_COVERAGE) {
            if missing.is_empty() {
                break;
            }
            let asked = FontName { family: letters_only(family), ..name.clone() };
            let found =
                self.installed_font(&asked, true).or_else(|| self.installed_font(&asked, false));
            let Some(found) = found else { continue };
            let before = missing.len();
            missing.retain(|c| !self.can_draw(found, *c));
            if missing.len() < before {
                order.push(found);
            }
        }
        self.from_any_page_font(&mut missing, &mut order, wanted, look, |_| true);
        if !missing.is_empty() {
            return Err(missing);
        }

        let mut borrowed: BTreeMap<String, String> = BTreeMap::new();
        for c in &wanted.letters {
            let with = *order.iter().find(|g| self.can_draw(**g, *c)).expect("checked above");
            self.candidates[with].used.insert(*c);
            let from_page = matches!(self.candidates[with].source, Source::Page(_));
            if !groups[start].contains(&with) && !from_page && !c.is_whitespace() {
                borrowed.entry(self.candidates[with].label.clone()).or_default().push(*c);
            }
        }
        tell(wanted, start, look, &borrowed);
        self.per_edit.insert((wanted.edit, wanted.bold, wanted.italic), order);
        Ok(())
    }

    /// Turns the choices into fonts for the page, each with only the letters it
    /// has to draw.
    pub fn finish(mut self) -> crate::Result<PageFaces> {
        let mut out = PageFaces::default();
        let mut place: HashMap<usize, usize> = HashMap::new();
        let mut free_name = |prefix: &str| {
            let name = (0..).map(|n| format!("{prefix}{n}")).find(|n| !self.taken.contains(n));
            let name = name.expect("the range does not end");
            self.taken.insert(name.clone());
            name
        };
        for (i, candidate) in self.candidates.iter().enumerate() {
            if candidate.used.is_empty() {
                continue;
            }
            let (embolden, skew) = (candidate.embolden, candidate.skew);
            let face = match &candidate.source {
                Source::Page(at) => {
                    let font = &self.page_fonts[*at];
                    let one_byte = font.codes.values().all(|(code, _)| code.len() == 1)
                        && font.codes.get(&' ').is_none_or(|(code, _)| code == b" ");
                    let resource = match &font.place {
                        Place::Here(name) => name.clone(),
                        Place::Elsewhere(id) => {
                            let name = free_name("Doc");
                            out.shared.insert(name.clone(), *id);
                            name
                        }
                    };
                    Face { resource, embolden, skew, one_byte, codes: font.codes.clone() }
                }
                Source::BuiltIn(name) => {
                    let resource = free_name("Ovl");
                    out.built_in.insert(resource.clone(), name.to_string());
                    let codes = built_in_codes(candidate.family, candidate.bold, candidate.italic);
                    Face { resource, embolden, skew, one_byte: true, codes }
                }
                Source::File(_) => {
                    let resource = free_name("Cu");
                    let full = candidate.font.clone().expect("read when it was chosen");
                    let letters: BTreeSet<char> =
                        candidate.used.iter().flat_map(|c| [*c, plainer(*c)]).collect();
                    let bytes = font_subset(full, letters.iter().map(|c| *c as u32).collect())?;
                    let parsed = TtfFace::parse(&bytes, 0)
                        .map_err(|e| crate::error::AppError::Pdf(format!("cut-down font: {e}")))?;
                    let scale = 1000.0 / f32::from(parsed.units_per_em().max(1));
                    let codes = letters
                        .iter()
                        .filter_map(|c| {
                            let glyph = parsed.glyph_index(*c)?;
                            let width = f32::from(parsed.glyph_hor_advance(glyph)?) * scale;
                            Some((*c, (glyph.0.to_be_bytes().to_vec(), width)))
                        })
                        .collect();
                    let (bold, italic) = (candidate.bold && !embolden, candidate.italic && !skew);
                    let family = candidate.label.chars().filter(char::is_ascii_alphanumeric);
                    let style = match (bold, italic) {
                        (true, true) => "-BoldItalic",
                        (true, false) => "-Bold",
                        (false, true) => "-Italic",
                        (false, false) => "",
                    };
                    let postscript_name = format!("{}{style}", family.collect::<String>());
                    let payload = EmbeddedFontPayload { bytes, postscript_name, bold, italic };
                    out.embedded.insert(resource.clone(), payload);
                    Face { resource, embolden, skew, one_byte: false, codes }
                }
            };
            place.insert(i, out.faces.len());
            out.faces.push(face);
        }
        out.per_edit = self
            .per_edit
            .into_iter()
            .map(|(key, order)| (key, order.iter().filter_map(|i| place.get(i).copied()).collect()))
            .collect();
        Ok(out)
    }
}

/// Says when the text will not look the way it did.
fn tell(wanted: &Wanted, start: usize, look: Family, borrowed: &BTreeMap<String, String>) {
    let (shown, paragraph) = (primary_family(wanted.family), wanted.paragraph);
    let faithful = is_faithful(wanted.family);
    if start == 2 && !faithful {
        let used = built_in_name(look, wanted.bold, wanted.italic);
        record(
            "font.substituted",
            format!("requested='{shown}' used='{used}' paragraph={paragraph}"),
        );
    } else if start == 1 {
        record(
            "font.style_imitated",
            format!("'{shown}' is not here in this style, so the style is imitated; paragraph={paragraph}"),
        );
    }
    for (font, letters) in borrowed {
        let area = if faithful { "font.unicode_escalated" } else { "font.letters_substituted" };
        record(area, format!("'{shown}' does not have {letters}, so '{font}' draws it"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(name: &str) -> (String, bool, bool) {
        let name = FontName::parse(name);
        (name.family, name.bold, name.italic)
    }

    #[test]
    fn font_names_are_taken_apart() {
        for (name, family, bold, italic) in [
            ("ABCDEF+Arial-BoldMT", "arial", true, false),
            ("ArialMT", "arial", false, false),
            ("TimesNewRomanPS-BoldItalicMT", "timesnewroman", true, true),
            ("TimesNewRomanPSMT", "timesnewroman", false, false),
            ("Times New Roman", "timesnewroman", false, false),
            ("Calibri,Italic", "calibri", false, true),
            ("NotoSans-Regular", "notosans", false, false),
            ("'Noto Sans', -apple-system, Helvetica, sans-serif", "notosans", false, false),
            ("Segoe UI Bold Italic", "segoeui", true, true),
            ("MinionPro-It", "minionpro", false, true),
            ("Frutiger-Black", "frutigerblack", true, false),
            ("Open Sans Light", "opensanslight", false, false),
            ("Helvetica-BoldOblique", "helvetica", true, true),
            ("Times-Roman", "times", false, false),
            ("OpenSans-LightItalic", "opensanslight", false, true),
            ("MinionPro-BoldIt", "minionpro", true, true),
            ("-apple-system", "applesystem", false, false),
        ] {
            assert_eq!(parsed(name), (family.to_string(), bold, italic), "{name}");
        }
    }

    const NOTO: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../scripts/fonts/NotoSans-Regular.ttf");

    fn installed_as(family: &str) -> Vec<FontInfo> {
        vec![FontInfo {
            id: "system:test".into(),
            name: family.into(),
            family: family.into(),
            style: "Regular".into(),
            file_name: "NotoSans-Regular.ttf".into(),
            path: NOTO.into(),
            source: "system".into(),
            ps_name: family.replace(' ', ""),
        }]
    }

    fn chosen(
        family: &str,
        style: (bool, bool),
        text: &str,
        installed: &dyn Fn() -> Vec<FontInfo>,
    ) -> Result<PageFaces, Vec<char>> {
        let mut chooser = Chooser::new(None, installed);
        chooser.choose(&Wanted {
            edit: 0,
            paragraph: "p",
            family,
            bold: style.0,
            italic: style.1,
            letters: text.chars().collect(),
        })?;
        Ok(chooser.finish().expect("finish"))
    }

    #[test]
    fn a_sans_list_is_not_drawn_in_times() {
        // Every sans list ends in "sans-serif", and "serif" used to mean Times.
        let css = "'Helvetica', -apple-system, 'Segoe UI', Helvetica, Arial, sans-serif";
        let faces = chosen(css, (false, true), "Hello", &Vec::new).expect("drawn");
        assert_eq!(faces.built_in["Ovl0"], "Helvetica-Oblique");
    }

    #[test]
    fn an_installed_font_keeps_its_look_and_imitates_a_missing_style() {
        let list = || installed_as("Open Sans");
        let plain = chosen("'Open Sans', sans-serif", (false, false), "Hello", &list).expect("drawn");
        assert_eq!(plain.embedded.len(), 1);
        assert!(plain.built_in.is_empty());

        let bold = chosen("Open Sans", (true, true), "Hello", &list).expect("drawn");
        let face = &bold.faces[bold.face_for(0, true, true, 'H').expect("face")];
        assert!(face.embolden && face.skew);
        assert!(bold.built_in.is_empty());
    }

    #[test]
    fn only_the_missing_letter_is_drawn_by_another_font() {
        let faces = chosen("Helvetica", (false, false), "\u{141}od", &|| installed_as("Arial"))
            .expect("drawn");
        let resource = |c| faces.faces[faces.face_for(0, false, false, c).expect("face")].resource.clone();
        assert_eq!((resource('o').as_str(), resource('\u{141}').as_str()), ("Ovl0", "Cu0"));
        assert_eq!(faces.face_for(0, false, false, '\u{4e2d}'), None);
    }

    #[test]
    fn a_letter_no_font_has_is_named() {
        let missing = chosen("Helvetica", (false, false), "ok \u{4e2d}", &Vec::new).unwrap_err();
        assert_eq!(missing, vec!['\u{4e2d}']);
    }
}

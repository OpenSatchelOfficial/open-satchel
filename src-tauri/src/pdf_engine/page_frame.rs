//! Where things on a page are on the screen.
//!
//! The app places everything on the page as it is shown: the visible part only,
//! turned the way the file says. The page itself is written in its own
//! coordinates, which know nothing about that. This converts between the two.
//!
//! Where all text of a page lies on its side, the app turns the page in its mind
//! until the text is upright, and says how far (`PageEdits::rotation`).

use lopdf::{Document, Object, ObjectId};

/// `[a b c d e f]`: x' = ax + cy + e, y' = bx + dy + f.
pub type Matrix = [f64; 6];

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageFrame {
    /// From page coordinates to the shown page, with y pointing up.
    pub to_shown: Matrix,
    pub width: f64,
    pub height: f64,
}

/// `first`, then `second`.
pub fn then(first: Matrix, second: Matrix) -> Matrix {
    let [a, b, c, d, e, f] = first;
    let [g, h, i, j, k, l] = second;
    [a * g + b * i, a * h + b * j, c * g + d * i, c * h + d * j, e * g + f * i + k, e * h + f * j + l]
}

/// A page value that may be set on any level above the page.
fn inherited<'a>(doc: &'a Document, page: ObjectId, key: &[u8]) -> Option<&'a Object> {
    let mut dict = doc.get_dictionary(page).ok()?;
    for _ in 0..32 {
        if let Ok(found) = dict.get(key) {
            return doc.dereference(found).ok().map(|(_, object)| object);
        }
        dict = doc.get_dictionary(dict.get(b"Parent").ok()?.as_reference().ok()?).ok()?;
    }
    None
}

fn number(doc: &Document, object: &Object) -> Option<f64> {
    match doc.dereference(object).ok()?.1 {
        Object::Integer(n) => Some(*n as f64),
        Object::Real(n) => Some(f64::from(*n)),
        _ => None,
    }
}

/// Left, bottom, right, top.
fn page_box(doc: &Document, page: ObjectId, key: &[u8]) -> Option<[f64; 4]> {
    let list = inherited(doc, page, key)?.as_array().ok()?;
    let n: Vec<f64> = list.iter().filter_map(|o| number(doc, o)).collect();
    let [a, b, c, d] = n.try_into().ok()?;
    let sides = [a.min(c), b.min(d), a.max(c), b.max(d)];
    (sides[2] > sides[0] && sides[3] > sides[1]).then_some(sides)
}

impl PageFrame {
    /// The page as it is shown. `None` when it has no readable size.
    pub fn of(doc: &Document, page: ObjectId) -> Option<Self> {
        Self::turned(doc, page, None)
    }

    /// The page turned this far, in degrees, instead of the way the file says.
    pub fn turned(doc: &Document, page: ObjectId, rotation: Option<i32>) -> Option<Self> {
        let media = page_box(doc, page, b"MediaBox")?;
        let shown = page_box(doc, page, b"CropBox")
            .map(|c| [c[0].max(media[0]), c[1].max(media[1]), c[2].min(media[2]), c[3].min(media[3])])
            .filter(|c| c[2] > c[0] && c[3] > c[1])
            .unwrap_or(media);
        let in_file = || inherited(doc, page, b"Rotate").and_then(|o| number(doc, o));
        let turned = rotation.map_or_else(|| in_file().unwrap_or(0.0) as i64, i64::from);
        Some(Self::new(shown, turned))
    }

    fn new([left, bottom, right, top]: [f64; 4], turned: i64) -> Self {
        let (across, up) = (right - left, top - bottom);
        let (to_shown, width, height) = match turned.rem_euclid(360) {
            90 => ([0.0, -1.0, 1.0, 0.0, -bottom, right], up, across),
            180 => ([-1.0, 0.0, 0.0, -1.0, right, top], across, up),
            270 => ([0.0, 1.0, -1.0, 0.0, top, -left], up, across),
            _ => ([1.0, 0.0, 0.0, 1.0, -left, -bottom], across, up),
        };
        PageFrame { to_shown, width, height }
    }

    /// A page of this height that is shown as it is written.
    pub fn plain(height: f64) -> Self {
        Self::new([0.0, 0.0, f64::MAX, height], 0)
    }

    pub fn is_plain(&self) -> bool {
        self.to_shown == [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]
    }

    /// From the shown page back to page coordinates.
    pub fn to_page(&self) -> Matrix {
        let [a, b, c, d, e, f] = self.to_shown;
        // Only ever turned and moved, so the turn undone is its transpose.
        [a, c, b, d, -(a * e + b * f), -(c * e + d * f)]
    }

    /// A box measured from the top left of the shown page, as left, bottom,
    /// width and height in page coordinates.
    pub fn box_on_page(&self, [x, y, width, height]: [f32; 4]) -> [f32; 4] {
        let [a, b, c, d, e, f] = self.to_page();
        let corner = |x: f64, y: f64| (a * x + c * y + e, b * x + d * y + f);
        let (x, y) = (f64::from(x), self.height - f64::from(y));
        let (x0, y0) = corner(x, y);
        let (x1, y1) = corner(x + f64::from(width), y - f64::from(height));
        [x0.min(x1) as f32, y0.min(y1) as f32, (x1 - x0).abs() as f32, (y1 - y0).abs() as f32]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::dictionary;

    #[test]
    fn a_box_finds_its_place_on_a_turned_page() {
        // A page of 200 by 100, seen from its lower left corner at (10, 20).
        let on = |turned| PageFrame::new([10.0, 20.0, 210.0, 120.0], turned);
        // The top left corner of what is shown, 30 wide and 5 high.
        let place = |turned| on(turned).box_on_page([0.0, 0.0, 30.0, 5.0]);
        assert_eq!(place(0), [10.0, 115.0, 30.0, 5.0]);
        assert_eq!(place(90), [10.0, 20.0, 5.0, 30.0]);
        assert_eq!(place(180), [180.0, 20.0, 30.0, 5.0]);
        assert_eq!(place(270), [205.0, 90.0, 5.0, 30.0]);
        assert_eq!(place(-90), place(270));
        assert_eq!((on(90).width, on(90).height), (100.0, 200.0));
        for turned in [0, 90, 180, 270] {
            let there_and_back = then(on(turned).to_shown, on(turned).to_page());
            assert_eq!(there_and_back, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        }
    }

    #[test]
    fn sizes_are_found_wherever_they_are_set() {
        let mut doc = Document::with_version("1.7");
        let size = doc.add_object(vec![0.into(), 0.into(), 595.28_f32.into(), 841.89_f32.into()]);
        let parent = doc.add_object(dictionary! { "MediaBox" => size, "Rotate" => 90 });
        let page = doc.add_object(dictionary! { "Parent" => parent });
        let cropped = doc.add_object(dictionary! {
            "Parent" => parent,
            "Rotate" => 0,
            "CropBox" => vec![10.into(), 20.into(), 110.into(), 9999.into()],
        });
        let turned = PageFrame::of(&doc, page).expect("size from the parent");
        assert!((turned.width - 841.89).abs() < 0.01 && (turned.height - 595.28).abs() < 0.01);
        let cropped = PageFrame::of(&doc, cropped).expect("visible part");
        assert_eq!(cropped.width, 100.0);
        assert!((cropped.height - 821.89).abs() < 0.01);
        assert!(!cropped.is_plain());
        let empty = doc.add_object(dictionary! {});
        assert_eq!(PageFrame::of(&doc, empty), None);
    }
}

// Font subsystem.
//
// Three responsibilities:
//   1. Enumerate system fonts (`font_list_system`) so the paragraph editor
//      can offer proper font substitution when the original isn't
//      embedded. Walks the OS font directory, reads the TTF/OTF name
//      table, emits family + style + path + a stable id.
//   2. Extract embedded fonts from a PDF (`font_scan_pdf`) — lets users
//      re-use the same font that was in the document for their edits,
//      preserving metrics. Returns metadata only; callers follow up with
//      `font_embedded_bytes` if they need the actual bytes for embedding.
//   3. Persist user-imported custom fonts (`font_import_file`,
//      `font_imported_list`, `font_imported_get_bytes`, `font_imported_remove`).
//
// Pure-Rust via ttf-parser + walkdir. No native C deps, so the Windows
// build stays small and the cross-platform port is trivial later.

use crate::error::AppError;
use crate::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::DialogExt;
use uuid::Uuid;
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FontInfo {
    pub id: String,     // stable across runs: "system:<path>" or "imported:<uuid>"
    pub name: String,   // full display name: "Segoe UI Bold"
    pub family: String, // "Segoe UI"
    pub style: String,  // "Regular", "Bold", "Italic", "Bold Italic"
    pub file_name: String,
    pub path: String,
    pub source: String, // "system" | "imported"
    /// The name a PDF uses for it: "SegoeUI-Bold". Empty when the file has none.
    #[serde(default)]
    pub ps_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PdfEmbeddedFont {
    /// pdf-lib-style PostScript name, may be subsetted (prefixed with ABCDEF+)
    pub ps_name: String,
    /// Heuristic family name stripped of the subset prefix
    pub family: String,
    /// True if this is a 6-char-prefix subset font and likely missing glyphs
    pub subsetted: bool,
}

/// Windows Fonts directory. We also scan the per-user variant for fonts
/// the user installed without admin rights.
fn system_font_dirs() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    if cfg!(target_os = "windows") {
        if let Some(windir) = std::env::var_os("WINDIR") {
            out.push(PathBuf::from(windir).join("Fonts"));
        } else {
            out.push(PathBuf::from(r"C:\Windows\Fonts"));
        }
        if let Some(localapp) = std::env::var_os("LOCALAPPDATA") {
            out.push(
                PathBuf::from(localapp)
                    .join("Microsoft")
                    .join("Windows")
                    .join("Fonts"),
            );
        }
    } else if cfg!(target_os = "macos") {
        out.push(PathBuf::from("/System/Library/Fonts"));
        out.push(PathBuf::from("/Library/Fonts"));
        if let Ok(home) = std::env::var("HOME") {
            out.push(PathBuf::from(home).join("Library/Fonts"));
        }
    } else {
        // Linux — common roots
        out.push(PathBuf::from("/usr/share/fonts"));
        out.push(PathBuf::from("/usr/local/share/fonts"));
        if let Ok(home) = std::env::var("HOME") {
            out.push(PathBuf::from(&home).join(".fonts"));
            out.push(PathBuf::from(&home).join(".local/share/fonts"));
        }
    }
    out
}

fn parse_font_names(bytes: &[u8]) -> Option<(String, String, String, String)> {
    // ttf-parser reads the 'name' table. We want Family (id 1 or 16),
    // Subfamily/Style (id 2 or 17), and Full Name (id 4) with preference
    // for English/Unicode records.
    let face = ttf_parser::Face::parse(bytes, 0).ok()?;
    // A file can have its names in many languages, in any order. "Bold" has to be
    // known as such, so English comes first.
    let named = |id: u16| {
        let mut other = None;
        for name in face.names().into_iter().filter(|name| name.name_id == id) {
            let Some(text) = name.to_string().filter(|text| !text.is_empty()) else { continue };
            let windows = name.platform_id == ttf_parser::PlatformId::Windows;
            if !windows || name.language_id & 0x3ff == 0x09 {
                return Some(text);
            }
            other.get_or_insert(text);
        }
        other
    };
    let mut family = named(16).or_else(|| named(1)).unwrap_or_default();
    let mut style = named(17).or_else(|| named(2)).unwrap_or_default();
    let mut full = named(4).unwrap_or_default();
    let ps_name = named(6).unwrap_or_default();
    if family.is_empty() && full.is_empty() {
        return None;
    }
    if family.is_empty() {
        family = full.clone();
    }
    if style.is_empty() {
        style = "Regular".to_string();
    }
    if full.is_empty() {
        full = format!("{} {}", family, style);
    }
    Some((family, style, full, ps_name))
}

fn is_font_file(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("ttf") | Some("otf") | Some("ttc") | Some("otc"),
    )
}

#[tauri::command]
pub fn font_list_system() -> Result<Vec<FontInfo>> {
    Ok(system_fonts().to_vec())
}

/// Every font text can be drawn with: ones added in the app, then installed ones.
pub fn usable_fonts() -> Vec<FontInfo> {
    let mut all = load_imported_index().unwrap_or_default();
    all.extend_from_slice(system_fonts());
    all
}

/// Reading every font file takes a while, so it is done once.
fn system_fonts() -> &'static [FontInfo] {
    static FOUND: once_cell::sync::OnceCell<Vec<FontInfo>> = once_cell::sync::OnceCell::new();
    FOUND.get_or_init(scan_system_fonts)
}

fn scan_system_fonts() -> Vec<FontInfo> {
    let mut out: Vec<FontInfo> = Vec::new();
    for dir in system_font_dirs() {
        if !dir.exists() {
            continue;
        }
        for entry in WalkDir::new(&dir)
            .max_depth(3)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            let p = entry.path();
            if !p.is_file() || !is_font_file(p) {
                continue;
            }
            let Ok(bytes) = fs::read(p) else { continue };
            let Some((family, style, full, ps_name)) = parse_font_names(&bytes) else {
                continue;
            };
            let file_name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            out.push(FontInfo {
                id: format!("system:{}", p.to_string_lossy()),
                name: full,
                family,
                style,
                file_name,
                path: p.to_string_lossy().to_string(),
                source: "system".to_string(),
                ps_name,
            });
        }
    }
    // Dedup by family+style, favoring first occurrence.
    out.sort_by(|a, b| a.family.cmp(&b.family).then_with(|| a.style.cmp(&b.style)));
    out.dedup_by(|a, b| a.family == b.family && a.style == b.style);
    out
}

#[tauri::command]
pub fn font_get_bytes(id: String) -> Result<Vec<u8>> {
    // id format: "system:<path>" or "imported:<uuid>".
    if let Some(path) = id.strip_prefix("system:") {
        let bytes = fs::read(PathBuf::from(path))?;
        Ok(bytes)
    } else if let Some(uuid) = id.strip_prefix("imported:") {
        // imported fonts stored in app-config-dir/fonts/<uuid>.<ext>
        let dir = imported_fonts_dir()?;
        // We glob the uuid prefix since we don't know the extension.
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with(&format!("{}.", uuid)) {
                let bytes = fs::read(entry.path())?;
                return Ok(bytes);
            }
        }
        Err(AppError::NotFound(format!("imported font {}", uuid)))
    } else {
        Err(AppError::InvalidArgument(format!(
            "unknown font id: {}",
            id
        )))
    }
}

fn imported_fonts_dir() -> Result<PathBuf> {
    // dirs::config_dir() returns %APPDATA% on Windows etc.
    let base = dirs::config_dir()
        .ok_or_else(|| AppError::Other(anyhow::anyhow!("no config dir available")))?;
    let dir = base.join("open-satchel").join("fonts");
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn imported_index_path() -> Result<PathBuf> {
    let dir = imported_fonts_dir()?;
    Ok(dir.join("index.json"))
}

fn load_imported_index() -> Result<Vec<FontInfo>> {
    let p = imported_index_path()?;
    if !p.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(&p)?;
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let list: Vec<FontInfo> = serde_json::from_str(&raw).unwrap_or_default();
    Ok(list)
}

fn save_imported_index(list: &[FontInfo]) -> Result<()> {
    let p = imported_index_path()?;
    let raw = serde_json::to_string_pretty(list)?;
    fs::write(p, raw)?;
    Ok(())
}

#[tauri::command]
pub fn font_imported_list() -> Result<Vec<FontInfo>> {
    load_imported_index()
}

#[tauri::command]
pub async fn font_import_file(app: AppHandle) -> Result<Option<FontInfo>> {
    // Dialog pick → copy into app fonts dir → parse names → index.
    let (tx, rx) = tokio::sync::oneshot::channel::<Option<PathBuf>>();
    app.dialog()
        .file()
        .add_filter("Fonts", &["ttf", "otf", "ttc", "otc"])
        .pick_file(move |f| {
            let _ = tx.send(f.and_then(|x| x.into_path().ok()));
        });

    let Some(src) = rx
        .await
        .map_err(|e| AppError::Other(anyhow::anyhow!("dialog channel: {e}")))?
    else {
        return Ok(None);
    };

    let bytes = fs::read(&src)?;
    let Some((family, style, full, ps_name)) = parse_font_names(&bytes) else {
        return Err(AppError::InvalidArgument("not a valid font file".into()));
    };
    let id = Uuid::new_v4().to_string();
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("ttf")
        .to_ascii_lowercase();
    let dst_name = format!("{}.{}", id, ext);
    let dst = imported_fonts_dir()?.join(&dst_name);
    fs::copy(&src, &dst)?;

    let info = FontInfo {
        id: format!("imported:{}", id),
        name: full,
        family,
        style,
        file_name: dst_name,
        path: dst.to_string_lossy().to_string(),
        source: "imported".to_string(),
        ps_name,
    };
    let mut list = load_imported_index()?;
    list.push(info.clone());
    save_imported_index(&list)?;
    Ok(Some(info))
}

#[tauri::command]
pub fn font_imported_remove(id: String) -> Result<()> {
    let Some(uuid) = id.strip_prefix("imported:") else {
        return Err(AppError::InvalidArgument(format!(
            "not an imported font id: {}",
            id
        )));
    };
    let dir = imported_fonts_dir()?;
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with(&format!("{}.", uuid)) {
            let _ = fs::remove_file(entry.path());
        }
    }
    let mut list = load_imported_index()?;
    list.retain(|f| f.id != id);
    save_imported_index(&list)?;
    Ok(())
}

/// Subset a font file to only the glyphs required by the given codepoints.
///
/// Replaces pd-lib's built-in `embedFont({ subset: true })` for complex
/// scripts — that path drops glyphs from dense CJK cmaps and mangles the
/// GSUB/GPOS tables for Arabic, so the stress fixture uses `subset:false`
/// and ships 11 MB per edit. This command lets the frontend pre-subset
/// the font bytes via Typst's pure-Rust subsetter (no C deps), then hand
/// the shrunk bytes to pd-lib with `subset:false` so pd-lib doesn't touch
/// them a second time.
///
/// The input is the FULL font bytes plus the Unicode codepoints we need
/// glyphs for. We resolve each codepoint to a glyph via ttf-parser's
/// cmap, always include glyph 0 (.notdef) and any cmap-referenced
/// components for ligatures. Return value is the subsetted font bytes
/// (TTF/OTF, ready for embedding).
#[tauri::command]
pub fn font_subset(bytes: Vec<u8>, codepoints: Vec<u32>) -> Result<Vec<u8>> {
    // Parse with ttf-parser to resolve codepoints → glyph IDs.
    let face = ttf_parser::Face::parse(&bytes, 0)
        .map_err(|e| AppError::Other(anyhow::anyhow!("ttf-parser: {e}")))?;

    // Build a glyph remapper. Always include .notdef (gid 0) to keep
    // PDF viewers happy; invalid or unmapped codepoints silently fall
    // back to .notdef which is the spec-conformant behavior. subsetter's
    // GlyphRemapper also handles consecutive-GID renumbering required
    // by the font spec — callers that care about the new GIDs can get
    // them from `remapper.get(old_gid)`.
    let mut remapper = subsetter::GlyphRemapper::new();
    remapper.remap(0);
    let mut letters = std::collections::BTreeMap::new();
    for cp in codepoints {
        let Some(c) = char::from_u32(cp) else {
            continue;
        };
        if let Some(gid) = face.glyph_index(c) {
            letters.insert(cp, remapper.remap(gid.0));
        }
    }

    // Font index 0 — TTC support is not wired yet (would need a second
    // arg). Most PDF embeds target the first/only face anyway.
    let subset = subsetter::subset(&bytes, 0, &remapper)
        .map_err(|e| AppError::Other(anyhow::anyhow!("subsetter: {e}")))?;

    Ok(complete_font(&subset, &bytes, &letters).unwrap_or(subset))
}

/// The subsetter leaves out the tables that say which letter is which glyph and
/// what the font is called. Without them nothing can draw new text with the
/// subset, so they are put back.
fn complete_font(
    subset: &[u8],
    original: &[u8],
    letters: &std::collections::BTreeMap<u32, u16>,
) -> Option<Vec<u8>> {
    use ttf_parser::{RawFace, Tag};
    let cut = RawFace::parse(subset, 0).ok()?;
    let full = RawFace::parse(original, 0).ok()?;
    let mut tables: std::collections::BTreeMap<[u8; 4], Vec<u8>> = cut
        .table_records
        .into_iter()
        .filter_map(|r| Some((r.tag.to_bytes(), cut.table(r.tag)?.to_vec())))
        .collect();
    let copy = |tag: &[u8; 4]| full.table(Tag::from_bytes(tag)).map(<[u8]>::to_vec);
    for tag in [b"OS/2", b"name"] {
        if let Some(table) = copy(tag) {
            tables.entry(*tag).or_insert(table);
        }
    }
    if let Some(mut post) = copy(b"post").filter(|t| t.len() >= 32) {
        // Version 3 has no glyph names, which would be those of the full font.
        post.truncate(32);
        post[..4].copy_from_slice(&0x0003_0000_u32.to_be_bytes());
        tables.insert(*b"post", post);
    }

    // One table for Windows, full Unicode, in format 12: first letter, last
    // letter, glyph.
    let groups = letters.len() as u32;
    let mut cmap: Vec<u8> = vec![0, 0, 0, 1, 0, 3, 0, 10, 0, 0, 0, 12, 0, 12, 0, 0];
    let header = [16 + 12 * groups, 0, groups];
    let rows = letters.iter().flat_map(|(c, glyph)| [*c, *c, u32::from(*glyph)]);
    cmap.extend(header.into_iter().chain(rows).flat_map(u32::to_be_bytes));
    tables.insert(*b"cmap", cmap);

    let sum = |data: &[u8]| {
        data.chunks(4).fold(0_u32, |total, part| {
            let mut word = [0; 4];
            word[..part.len()].copy_from_slice(part);
            total.wrapping_add(u32::from_be_bytes(word))
        })
    };
    let count = tables.len() as u16;
    let power = count.ilog2() as u16;
    let mut out = subset.get(..4)?.to_vec();
    out.extend([count, 16 << power, power, 16 * count - (16 << power)].into_iter().flat_map(u16::to_be_bytes));
    let mut at = 12 + 16 * u32::from(count);
    for (tag, data) in &tables {
        out.extend(tag);
        out.extend([sum(data), at, data.len() as u32].into_iter().flat_map(u32::to_be_bytes));
        at += (data.len() as u32).next_multiple_of(4);
    }
    for data in tables.values() {
        out.extend(data);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    Some(out)
}

/// Session 4: which of `codepoints` does this font have NO glyph for?
/// The save-time escalation path (unicode chars outside WinAnsi route
/// to an embedded system font) must check coverage BEFORE embedding —
/// a font that silently lacks the glyph would re-create the exact
/// char-drop the escalation exists to prevent. Cheap: one ttf-parser
/// parse + cmap lookups.
#[tauri::command]
pub fn font_coverage(bytes: Vec<u8>, codepoints: Vec<u32>) -> Result<Vec<u32>> {
    let face = ttf_parser::Face::parse(&bytes, 0)
        .map_err(|e| AppError::Other(anyhow::anyhow!("ttf-parser: {e}")))?;
    Ok(codepoints
        .into_iter()
        .filter(|cp| {
            char::from_u32(*cp)
                .and_then(|c| face.glyph_index(c))
                .is_none()
        })
        .collect())
}

/// Parse a PDF's Font dictionaries and return metadata for each embedded
/// font. We don't load pdf-lib-equivalent heavy machinery here — this is a
/// byte-level scan looking for "/Type /Font" dicts and pulling their
/// /BaseFont names. Cheap, sufficient for the UX.
#[tauri::command]
pub fn font_scan_pdf(bytes: Vec<u8>) -> Result<Vec<PdfEmbeddedFont>> {
    let mut out: Vec<PdfEmbeddedFont> = Vec::new();
    // Super-simple textual scan for "/BaseFont /XXXXXX+FontName" and
    // "/BaseFont /FontName" patterns. This isn't robust to encrypted or
    // compressed xref streams — a full-fidelity parse is M4 work — but
    // catches the common case of uncompressed PDFs which is most of them.
    let haystack = std::str::from_utf8(&bytes).unwrap_or("");
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (idx, _) in haystack.match_indices("/BaseFont") {
        let tail = &haystack[idx + "/BaseFont".len()..];
        let tail = tail.trim_start();
        if !tail.starts_with('/') {
            continue;
        }
        let tail = &tail[1..];
        let end = tail
            .find(|c: char| {
                c.is_whitespace() || c == '/' || c == '>' || c == '<' || c == '[' || c == ']'
            })
            .unwrap_or(tail.len());
        let raw_name = &tail[..end];
        if raw_name.is_empty() {
            continue;
        }
        let ps_name = raw_name.to_string();
        if seen.contains(&ps_name) {
            continue;
        }
        seen.insert(ps_name.clone());

        // Subset prefix: 6 uppercase letters followed by '+' per PDF spec.
        let (family, subsetted) = if ps_name.len() > 7
            && ps_name.as_bytes()[6] == b'+'
            && ps_name[..6].chars().all(|c| c.is_ascii_uppercase())
        {
            (ps_name[7..].to_string(), true)
        } else {
            (ps_name.clone(), false)
        };

        out.push(PdfEmbeddedFont {
            ps_name,
            family,
            subsetted,
        });
    }
    Ok(out)
}

// Keep tauri::Manager in scope for potential future app-handle usage in
// the import path (e.g. scoped config).
#[allow(dead_code)]
fn _manager_marker() -> Option<&'static dyn std::any::Any> {
    None
}
#[allow(dead_code)]
fn _manager_import() {
    let _: fn(&AppHandle) -> Option<tauri::WebviewWindow> =
        |h: &AppHandle| h.get_webview_window("main");
}

#[cfg(test)]
mod tests {
    /// Georgia Bold has its names in Catalan first.
    #[test]
    #[cfg(windows)]
    fn a_style_is_read_in_english() {
        let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\georgiab.ttf") else { return };
        let (family, style, _, ps_name) = super::parse_font_names(&bytes).expect("a font");
        assert_eq!((&*family, &*style, &*ps_name), ("Georgia", "Bold", "Georgia-Bold"));
    }

    use super::*;
    use std::path::PathBuf;

    fn repo_root() -> PathBuf {
        // Tests run with cwd = src-tauri; jump up one level to repo root.
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.pop();
        p
    }

    /// Subsetting Noto Sans SC for a handful of Chinese characters must
    /// produce a font <10% of the original's size. Gates the M3.5 promise
    /// that an edited CJK PDF doesn't explode to 11 MB per save.
    #[test]
    fn subset_noto_sans_sc_cjk_shrinks_to_under_500kb() {
        let fontpath = repo_root()
            .join("scripts")
            .join("fonts")
            .join("NotoSansSC.ttf");
        if !fontpath.exists() {
            eprintln!("skipping: {:?} not downloaded yet", fontpath);
            return;
        }
        let bytes = fs::read(&fontpath).expect("read font");
        let original_len = bytes.len();
        // Five Chinese chars commonly used in tests — chosen to exercise
        // the cmap + horizontal metrics tables for CJK.
        let text = "这是一段中文";
        let codepoints: Vec<u32> = text.chars().map(|c| c as u32).collect();
        let subset = font_subset(bytes, codepoints).expect("subset");
        eprintln!(
            "subset: {} bytes → {} bytes ({:.1}%)",
            original_len,
            subset.len(),
            subset.len() as f64 / original_len as f64 * 100.0,
        );
        assert!(
            subset.len() < 500_000,
            "subset should be <500KB, got {} bytes",
            subset.len()
        );
        assert!(
            subset.len() > 1000,
            "subset shouldn't be suspiciously empty, got {} bytes",
            subset.len()
        );
    }

    /// Arabic subsetting must not crash on complex-script fonts. Amiri
    /// uses GSUB/GPOS for contextual shaping (initial/medial/final forms,
    /// ligatures); subsetter 0.2.x preserves those tables by reference.
    /// We can't easily validate shaping correctness without a renderer,
    /// but we assert the subset is non-empty and well-formed enough for
    /// ttf-parser to re-parse.
    #[test]
    fn subset_amiri_arabic_produces_valid_font() {
        let fontpath = repo_root()
            .join("scripts")
            .join("fonts")
            .join("Amiri-Regular.ttf");
        if !fontpath.exists() {
            eprintln!("skipping: Amiri not downloaded");
            return;
        }
        let bytes = fs::read(&fontpath).expect("read font");
        // Arabic: "السلام عليكم" — requires contextual shaping.
        let text = "السلام عليكم";
        let codepoints: Vec<u32> = text.chars().map(|c| c as u32).collect();
        let subset = font_subset(bytes, codepoints).expect("subset");
        assert!(subset.len() > 1000, "subset shouldn't be empty");
        // Re-parse via ttf-parser to confirm the output is a valid font.
        let reparsed = ttf_parser::Face::parse(&subset, 0);
        assert!(
            reparsed.is_ok(),
            "subsetted Arabic font must re-parse cleanly"
        );
    }

    #[test]
    fn a_subset_can_draw_its_letters_and_knows_its_name() {
        let path = repo_root().join("scripts").join("fonts").join("NotoSans-Regular.ttf");
        let full = fs::read(&path).expect("read font");
        let letters: Vec<u32> = "Hello \u{141}\u{f3}d\u{17a}".chars().map(u32::from).collect();
        let subset = font_subset(full.clone(), letters.clone()).expect("subset");
        assert!(subset.len() < full.len() / 10, "{} bytes", subset.len());
        assert_eq!(font_coverage(subset.clone(), letters).expect("coverage"), Vec::<u32>::new());
        assert_eq!(font_coverage(subset.clone(), vec![0x5a]).expect("coverage"), vec![0x5a]);

        let (family, _, _, ps_name) = parse_font_names(&subset).expect("names");
        assert_eq!((family.as_str(), ps_name.as_str()), ("Noto Sans", "NotoSans-Regular"));
        let width = |font: &[u8]| {
            let face = ttf_parser::Face::parse(font, 0).expect("font");
            face.glyph_hor_advance(face.glyph_index('\u{141}').expect("glyph"))
        };
        assert_eq!(width(&subset), width(&full));
    }

    /// Pure-Latin subset should be tiny — a handful of ASCII glyphs only.
    #[test]
    fn subset_latin_is_tiny() {
        let fontpath = repo_root()
            .join("scripts")
            .join("fonts")
            .join("NotoSansSC.ttf");
        if !fontpath.exists() {
            eprintln!("skipping: font not downloaded");
            return;
        }
        let bytes = fs::read(&fontpath).expect("read font");
        let text = "Hello";
        let codepoints: Vec<u32> = text.chars().map(|c| c as u32).collect();
        let subset = font_subset(bytes, codepoints).expect("subset");
        assert!(
            subset.len() < 50_000,
            "Latin subset <50KB, got {} bytes",
            subset.len()
        );
    }
}

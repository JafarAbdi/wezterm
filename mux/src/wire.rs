use parking_lot::Mutex;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock, Weak};
use termwiz::cell::{Intensity, Underline};
use termwiz::surface::{CursorShape, Line, SequenceNo};
use wezterm_term::color::{ColorAttribute, SrgbaTuple};
use wezterm_term::image::ImageData;
use wezterm_term::{StableRowIndex, Terminal};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WireRunExt {
    #[serde(rename = "u", skip_serializing_if = "Option::is_none")]
    pub underline: Option<u8>,
    #[serde(rename = "uc", skip_serializing_if = "Option::is_none")]
    pub underline_color: Option<i32>,
    #[serde(rename = "h", skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum WireRun {
    /// Coalesced run of printable ASCII (0x20..=0x7e, width=1) sharing (fg, bg, flags).
    Text(String, i32, i32, u8),
    /// Single wide / non-ASCII / grapheme / block cell with explicit cell width.
    Cell(String, i32, i32, u8, u8),
    /// Coalesced run of printable ASCII sharing (fg, bg, flags, ext).
    StyledText(String, i32, i32, u8, WireRunExt),
    /// Single wide / non-ASCII / grapheme / block cell with explicit cell width and ext.
    StyledCell(String, i32, i32, u8, u8, WireRunExt),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WireRowImage {
    pub hash: String,
    pub x: usize,
    pub cols: usize,
    #[serde(rename = "topLeft")]
    pub top_left: [f32; 2],
    #[serde(rename = "bottomRight")]
    pub bottom_right: [f32; 2],
    #[serde(rename = "zIndex")]
    pub z_index: i32,
    #[serde(rename = "imageId", skip_serializing_if = "Option::is_none")]
    pub image_id: Option<u32>,
    #[serde(rename = "placementId", skip_serializing_if = "Option::is_none")]
    pub placement_id: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum WireRow {
    Plain(StableRowIndex, bool, Vec<WireRun>),
    WithImages(StableRowIndex, bool, Vec<WireRun>, Vec<WireRowImage>),
}

impl WireRow {
    pub fn stable_row(&self) -> StableRowIndex {
        match self {
            WireRow::Plain(sr, _, _) | WireRow::WithImages(sr, _, _, _) => *sr,
        }
    }
}

fn wire_image_cache() -> &'static Mutex<HashMap<[u8; 32], Vec<Weak<ImageData>>>> {
    static CACHE: OnceLock<Mutex<HashMap<[u8; 32], Vec<Weak<ImageData>>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn register_wire_images(entries: Vec<([u8; 32], Weak<ImageData>)>) {
    if entries.is_empty() {
        return;
    }
    let mut cache = wire_image_cache().lock();
    if cache.len() >= 128 {
        cache.retain(|_, refs| {
            refs.retain(|w| w.strong_count() > 0);
            !refs.is_empty()
        });
    }
    for (hash, weak) in entries {
        let refs = cache.entry(hash).or_default();
        refs.retain(|w| w.strong_count() > 0);
        if !refs.iter().any(|existing| existing.ptr_eq(&weak)) {
            refs.push(weak);
        }
    }
}

pub fn lookup_wire_image(hash: &[u8; 32]) -> Option<Arc<ImageData>> {
    let mut cache = wire_image_cache().lock();
    let mut found = None;
    let refs = cache.get_mut(hash)?;
    refs.retain(|weak| {
        let Some(image) = weak.upgrade() else {
            return false;
        };
        if image.content_hash() != *hash {
            return false;
        }
        found.get_or_insert(image);
        true
    });
    if refs.is_empty() {
        cache.remove(hash);
    }
    found
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WireCursor {
    pub x: usize,
    pub y: usize,
    pub shape: &'static str,
    pub visible: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PaletteOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub foreground: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor_fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor_bg: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub colors: BTreeMap<u8, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewportSignature {
    pub cols: usize,
    pub rows: usize,
    pub alt_screen: bool,
    pub reverse_video: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PaneRenderDelta {
    pub seqno: SequenceNo,
    pub full: bool,
    pub cols: usize,
    pub rows: usize,
    pub scrollback_rows: usize,
    pub physical_top: StableRowIndex,
    pub scrollback_top: StableRowIndex,
    pub reverse_video: bool,
    pub alt_screen: bool,
    pub mouse_mode: &'static str,
    pub password_input: bool,
    pub title: String,
    pub cwd: Option<String>,
    pub exited: bool,
    pub exit_code: Option<i32>,
    pub close_on_exit: bool,
    pub user_input_sent: bool,
    pub cursor: Option<WireCursor>,
    pub changed_lines: Vec<WireRow>,
    pub palette_overrides: Option<PaletteOverrides>,
}

impl PaneRenderDelta {
    pub fn viewport_signature(&self) -> ViewportSignature {
        ViewportSignature {
            cols: self.cols,
            rows: self.rows,
            alt_screen: self.alt_screen,
            reverse_video: self.reverse_video,
        }
    }
}

pub const STYLE_BOLD: u8 = 1;
pub const STYLE_ITALIC: u8 = 2;
pub const STYLE_FAINT: u8 = 4;
pub const STYLE_UNDERLINE: u8 = 8;
pub const STYLE_STRIKETHROUGH: u8 = 16;
pub const STYLE_OVERLINE: u8 = 32;
pub const STYLE_INVERSE: u8 = 64;
pub const STYLE_INVISIBLE: u8 = 128;

#[inline]
fn pack_color(color: ColorAttribute) -> i32 {
    match color {
        ColorAttribute::Default => -1,
        ColorAttribute::PaletteIndex(idx) => i32::from(idx),
        ColorAttribute::TrueColorWithPaletteFallback(srgba, _)
        | ColorAttribute::TrueColorWithDefaultFallback(srgba) => {
            let (r, g, b, _) = srgba.to_srgb_u8();
            0x0100_0000 | (i32::from(r) << 16) | (i32::from(g) << 8) | i32::from(b)
        }
    }
}

#[inline]
fn srgba_to_hex(c: SrgbaTuple) -> String {
    let (r, g, b, _) = c.to_srgb_u8();
    format!("#{:02x}{:02x}{:02x}", r, g, b)
}

#[inline]
fn pack_style_flags(attrs: &wezterm_term::CellAttributes) -> u8 {
    let mut flags = 0u8;
    match attrs.intensity() {
        Intensity::Bold => flags |= STYLE_BOLD,
        Intensity::Half => flags |= STYLE_FAINT,
        Intensity::Normal => {}
    }
    if attrs.italic() {
        flags |= STYLE_ITALIC;
    }
    if attrs.underline() != Underline::None {
        flags |= STYLE_UNDERLINE;
    }
    if attrs.strikethrough() {
        flags |= STYLE_STRIKETHROUGH;
    }
    if attrs.overline() {
        flags |= STYLE_OVERLINE;
    }
    if attrs.reverse() {
        flags |= STYLE_INVERSE;
    }
    if attrs.invisible() {
        flags |= STYLE_INVISIBLE;
    }
    flags
}

#[inline]
fn is_coalesceable_ascii(s: &str, width: usize) -> bool {
    width == 1 && s.len() == 1 && matches!(s.as_bytes()[0], 0x20..=0x7e)
}

fn push_ascii_spaces(runs: &mut Vec<WireRun>, count: usize) {
    if count == 0 {
        return;
    }
    if let Some(WireRun::Text(buf, -1, -1, 0)) = runs.last_mut() {
        buf.reserve(count);
        for _ in 0..count {
            buf.push(' ');
        }
    } else {
        runs.push(WireRun::Text(" ".repeat(count), -1, -1, 0));
    }
}

#[inline]
fn extract_run_ext(attrs: &wezterm_term::CellAttributes) -> Option<WireRunExt> {
    let underline = match attrs.underline() {
        Underline::Double => Some(2),
        Underline::Curly => Some(3),
        Underline::Dotted => Some(4),
        Underline::Dashed => Some(5),
        Underline::None | Underline::Single => None,
    };
    let underline_color = match attrs.underline_color() {
        ColorAttribute::Default => None,
        c => Some(pack_color(c)),
    };
    let href = attrs
        .hyperlink()
        .map(|h| h.uri())
        .filter(|u| !u.is_empty())
        .map(|u| u.to_string());
    if underline.is_none() && underline_color.is_none() && href.is_none() {
        None
    } else {
        Some(WireRunExt {
            underline,
            underline_color,
            href,
        })
    }
}

pub fn encode_wire_row(stable_row: StableRowIndex, line: &Line) -> WireRow {
    let wrapped = line.last_cell_was_wrapped();
    let mut runs: Vec<WireRun> = Vec::new();
    let mut row_images: Vec<WireRowImage> = Vec::new();
    let mut seen_images: Vec<([u8; 32], Weak<ImageData>)> = Vec::new();
    let mut expected_col: usize = 0;

    for cell in line.visible_cells() {
        let width = cell.width();
        if width == 0 {
            continue;
        }
        let col = cell.cell_index();
        if col > expected_col {
            push_ascii_spaces(&mut runs, col - expected_col);
        }
        let text = cell.str();
        let attrs = cell.attrs();
        let fg = pack_color(attrs.foreground());
        let bg = pack_color(attrs.background());
        let flags = pack_style_flags(attrs);
        let ext = extract_run_ext(attrs);

        if let Some(cell_images) = attrs.images() {
            for img in cell_images {
                let data = img.image_data();
                let hash_bytes = data.content_hash();
                let weak = Arc::downgrade(data);
                if !seen_images
                    .iter()
                    .any(|(h, w)| h == &hash_bytes && w.ptr_eq(&weak))
                {
                    seen_images.push((hash_bytes, weak));
                }
                let hash = hex::encode(hash_bytes);
                let tl = [img.top_left().x.into_inner(), img.top_left().y.into_inner()];
                let br = [
                    img.bottom_right().x.into_inner(),
                    img.bottom_right().y.into_inner(),
                ];
                let z_index = img.z_index();
                let image_id = img.image_id();
                let placement_id = img.placement_id();

                if let Some(existing) = row_images.iter_mut().rev().find(|entry| {
                    entry.x + entry.cols == col
                        && entry.hash == hash
                        && entry.z_index == z_index
                        && entry.image_id == image_id
                        && entry.placement_id == placement_id
                        && (entry.bottom_right[0] - tl[0]).abs() < 1e-4
                        && (entry.top_left[1] - tl[1]).abs() < 1e-4
                        && (entry.bottom_right[1] - br[1]).abs() < 1e-4
                }) {
                    existing.cols += width;
                    existing.bottom_right[0] = br[0];
                } else {
                    row_images.push(WireRowImage {
                        hash,
                        x: col,
                        cols: width,
                        top_left: tl,
                        bottom_right: br,
                        z_index,
                        image_id,
                        placement_id,
                    });
                }
            }
        }

        if is_coalesceable_ascii(text, width) {
            match ext {
                None => {
                    if let Some(WireRun::Text(buf, rfg, rbg, rflags)) = runs.last_mut() {
                        if *rfg == fg && *rbg == bg && *rflags == flags {
                            buf.push_str(text);
                        } else {
                            runs.push(WireRun::Text(text.to_string(), fg, bg, flags));
                        }
                    } else {
                        runs.push(WireRun::Text(text.to_string(), fg, bg, flags));
                    }
                }
                Some(ext) => {
                    if let Some(WireRun::StyledText(buf, rfg, rbg, rflags, rext)) = runs.last_mut()
                    {
                        if *rfg == fg && *rbg == bg && *rflags == flags && *rext == ext {
                            buf.push_str(text);
                        } else {
                            runs.push(WireRun::StyledText(text.to_string(), fg, bg, flags, ext));
                        }
                    } else {
                        runs.push(WireRun::StyledText(text.to_string(), fg, bg, flags, ext));
                    }
                }
            }
        } else {
            let cell_text = if text.is_empty() {
                " ".to_string()
            } else {
                text.to_string()
            };
            let w = width.min(u8::MAX as usize) as u8;
            match ext {
                None => {
                    runs.push(WireRun::Cell(cell_text, fg, bg, flags, w));
                }
                Some(ext) => {
                    runs.push(WireRun::StyledCell(cell_text, fg, bg, flags, w, ext));
                }
            }
        }

        expected_col = col.saturating_add(width);
    }

    // Trim trailing unstyled default spaces so empty/short lines stay compact.
    while let Some(WireRun::Text(buf, -1, -1, 0)) = runs.last_mut() {
        let trimmed_len = buf.trim_end_matches(' ').len();
        if trimmed_len == 0 {
            runs.pop();
        } else {
            buf.truncate(trimmed_len);
            break;
        }
    }

    if row_images.is_empty() {
        WireRow::Plain(stable_row, wrapped, runs)
    } else {
        register_wire_images(seen_images);
        WireRow::WithImages(stable_row, wrapped, runs, row_images)
    }
}

pub(crate) fn compute_palette_overrides(term: &Terminal) -> Option<PaletteOverrides> {
    let pal = term.palette_override()?;
    let base = term.configured_palette();
    let foreground = (pal.foreground != base.foreground).then(|| srgba_to_hex(pal.foreground));
    let background = (pal.background != base.background).then(|| srgba_to_hex(pal.background));
    let cursor_fg = (pal.cursor_fg != base.cursor_fg).then(|| srgba_to_hex(pal.cursor_fg));
    let cursor_bg = (pal.cursor_bg != base.cursor_bg).then(|| srgba_to_hex(pal.cursor_bg));
    let mut colors = BTreeMap::new();
    for idx in 0..256usize {
        if pal.colors.0[idx] != base.colors.0[idx] {
            colors.insert(idx as u8, srgba_to_hex(pal.colors.0[idx]));
        }
    }
    if foreground.is_none()
        && background.is_none()
        && cursor_fg.is_none()
        && cursor_bg.is_none()
        && colors.is_empty()
    {
        None
    } else {
        Some(PaletteOverrides {
            foreground,
            background,
            cursor_fg,
            cursor_bg,
            colors,
        })
    }
}

pub(crate) fn cursor_shape_str(shape: CursorShape) -> &'static str {
    match shape {
        CursorShape::Default | CursorShape::SteadyBlock => "block",
        CursorShape::BlinkingBlock => "blinkingBlock",
        CursorShape::SteadyUnderline => "underline",
        CursorShape::BlinkingUnderline => "blinkingUnderline",
        CursorShape::SteadyBar => "bar",
        CursorShape::BlinkingBar => "blinkingBar",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wezterm_term::image::ImageDataType;

    #[test]
    fn mutated_image_no_longer_matches_its_old_hash() {
        let image = Arc::new(ImageData::with_data(ImageDataType::new_single_frame(
            1,
            1,
            vec![0; 4],
        )));
        let hash = image.content_hash();
        register_wire_images(vec![(hash, Arc::downgrade(&image))]);
        *image.data() = ImageDataType::new_single_frame(1, 1, vec![255; 4]);
        assert!(lookup_wire_image(&hash).is_none());
    }

    #[test]
    fn wire_image_cache_survives_second_pane_close() {
        let pixels = vec![0xaa, 0xbb, 0xcc, 0xff, 0x11, 0x22, 0x33, 0xff];
        let pane_a = Arc::new(ImageData::with_data(ImageDataType::new_single_frame(
            2,
            1,
            pixels.clone(),
        )));
        let pane_b = Arc::new(ImageData::with_data(ImageDataType::new_single_frame(
            2, 1, pixels,
        )));
        let hash = pane_a.content_hash();
        assert_eq!(hash, pane_b.content_hash());

        register_wire_images(vec![(hash, Arc::downgrade(&pane_a))]);
        register_wire_images(vec![(hash, Arc::downgrade(&pane_b))]);

        drop(pane_b);
        let found = lookup_wire_image(&hash).expect("first pane ref must survive");
        assert!(Arc::ptr_eq(&found, &pane_a));

        drop(found);
        drop(pane_a);
        assert!(lookup_wire_image(&hash).is_none());
    }
}

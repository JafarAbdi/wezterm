use crate::domain::DomainId;
use crate::pane::{
    CachePolicy, CloseReason, ForEachPaneLogicalLine, LogicalLine, Pane, PaneId, Pattern,
    SearchResult, WithPaneLines,
};
use crate::renderable::*;
use crate::tmux::{TmuxDomain, TmuxDomainState};
use crate::{Domain, Mux, MuxNotification};
use anyhow::Error;
use async_trait::async_trait;
use config::keyassignment::ScrollbackEraseMode;
use config::{configuration, ExitBehavior, ExitBehaviorMessaging};
use fancy_regex::Regex;
use parking_lot::{MappedMutexGuard, Mutex, MutexGuard};
use portable_pty::{Child, ChildKiller, ExitStatus, MasterPty, PtySize};
use procinfo::LocalProcessInfo;
use rangeset::RangeSet;
use crossbeam::channel::{bounded, Receiver, TryRecvError};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::TryInto;
use std::io::{Result as IoResult, Write};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use termwiz::cell::{Intensity, Underline};
use termwiz::escape::csi::{Sgr, CSI};
use termwiz::escape::{Action, DeviceControlMode};
use termwiz::input::KeyboardEncoding;
use termwiz::surface::{CursorShape, CursorVisibility, Line, SequenceNo};
use url::Url;
use wezterm_dynamic::Value;
use wezterm_term::color::{ColorAttribute, ColorPalette, SrgbaTuple};
use wezterm_term::image::ImageData;
use wezterm_term::{
    Alert, AlertHandler, Clipboard, DownloadHandler, KeyCode, KeyModifiers, MouseEvent, Progress,
    SemanticZone, StableRowIndex, Terminal, TerminalConfiguration, TerminalSize,
};

const PROC_INFO_CACHE_TTL: Duration = Duration::from_millis(300);

#[derive(Debug)]
enum ProcessState {
    Running {
        child_waiter: Receiver<IoResult<ExitStatus>>,
        pid: Option<u32>,
        signaller: Box<dyn ChildKiller + Sync>,
        // Whether we've explicitly killed the child
        killed: bool,
    },
    DeadPendingClose {
        killed: bool,
    },
    Dead,
}

struct CachedProcInfo {
    root: LocalProcessInfo,
    updated: Instant,
    foreground: LocalProcessInfo,
}

/// This is a bit horrible; it can take 700us to tcgetpgrp, so if we have
/// 10 tabs open and run the mouse over them, hovering them each in turn,
/// we can spend 7ms per evaluation of the tab bar state on fetching those
/// pids alone, which can easily lead to stuttering when moving the mouse
/// over all of the tabs.
///
/// This implements a cache holding that fg process and the often queried
/// cwd and process path that allows for stale reads to proceed quickly
/// while the writes can happen in a background thread.
#[cfg(unix)]
#[derive(Clone)]
struct CachedLeaderInfo {
    updated: Instant,
    fd: std::os::fd::RawFd,
    pid: u32,
    path: Option<std::path::PathBuf>,
    current_working_dir: Option<std::path::PathBuf>,
    updating: bool,
}

#[cfg(unix)]
impl CachedLeaderInfo {
    fn new(fd: Option<std::os::fd::RawFd>) -> Self {
        let mut me = Self {
            updated: Instant::now(),
            fd: fd.unwrap_or(-1),
            pid: 0,
            path: None,
            current_working_dir: None,
            updating: false,
        };
        me.update();
        me
    }

    fn can_update(&self) -> bool {
        self.fd != -1 && !self.updating
    }

    fn update(&mut self) {
        self.pid = unsafe { libc::tcgetpgrp(self.fd) } as u32;
        if self.pid > 0 {
            self.path = LocalProcessInfo::executable_path(self.pid);
            self.current_working_dir = LocalProcessInfo::current_working_dir(self.pid);
        } else {
            self.path.take();
            self.current_working_dir.take();
        }
        self.updated = Instant::now();
        self.updating = false;
    }

    fn expired(&self) -> bool {
        self.updated.elapsed() > PROC_INFO_CACHE_TTL
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum LocalPaneConnectionState {
    Connecting,
    Connected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForegroundJob {
    pub pid: u32,
    pub name: String,
}

#[derive(Debug, Clone)]
pub enum ApiViewerEvent {
    Exit {
        exit_code: Option<i32>,
        close_on_exit: bool,
        user_input_sent: bool,
    },
    Gone,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WireRunExt {
    #[serde(rename = "u", skip_serializing_if = "Option::is_none")]
    pub underline: Option<u8>,
    #[serde(rename = "uc", skip_serializing_if = "Option::is_none")]
    pub underline_color: Option<i32>,
    #[serde(rename = "h", skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

    pub fn wrapped(&self) -> bool {
        match self {
            WireRow::Plain(_, w, _) | WireRow::WithImages(_, w, _, _) => *w,
        }
    }

    pub fn runs(&self) -> &[WireRun] {
        match self {
            WireRow::Plain(_, _, runs) | WireRow::WithImages(_, _, runs, _) => runs,
        }
    }

    pub fn images(&self) -> &[WireRowImage] {
        match self {
            WireRow::Plain(_, _, _) => &[],
            WireRow::WithImages(_, _, _, images) => images,
        }
    }
}

pub fn hex_encode_32(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn hex_decode_32(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    fn nibble(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = nibble(bytes[i * 2])?;
        let lo = nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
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
    let mut remove_key = false;
    if let Some(refs) = cache.get_mut(hash) {
        refs.retain(|w| {
            if let Some(arc) = w.upgrade() {
                if found.is_none() {
                    found = Some(arc);
                }
                true
            } else {
                false
            }
        });
        remove_key = refs.is_empty();
    }
    if remove_key {
        cache.remove(hash);
    }
    found
}

fn local_hostname() -> Option<&'static str> {
    static HOSTNAME: OnceLock<Option<String>> = OnceLock::new();
    HOSTNAME
        .get_or_init(|| {
            hostname::get()
                .ok()
                .and_then(|h| h.into_string().ok())
                .filter(|h| !h.is_empty())
        })
        .as_deref()
}

/// Convert a local `file://` URL (empty host, `localhost`, or this machine's
/// hostname) into a decoded filesystem path. Non-file schemes and remote hosts
/// return `None` instead of falling back to raw percent-encoded `url.path()`.
pub fn file_url_to_local_path(url: &Url) -> Option<String> {
    if url.scheme() != "file" {
        return None;
    }
    if let Ok(path) = url.to_file_path() {
        let s = path.to_string_lossy().into_owned();
        return (!s.is_empty()).then_some(s);
    }
    let host = url.host_str()?;
    if local_hostname().is_some_and(|h| h.eq_ignore_ascii_case(host)) {
        let mut local_url = url.clone();
        if local_url.set_host(Some("localhost")).is_ok() {
            if let Ok(path) = local_url.to_file_path() {
                let s = path.to_string_lossy().into_owned();
                return (!s.is_empty()).then_some(s);
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireCursor {
    pub x: usize,
    pub y: usize,
    pub shape: &'static str,
    pub visible: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    #[serde(skip_serializing_if = "BTreeMap::is_empty", default)]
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
                let hash = hex_encode_32(&hash_bytes);
                let tl = [
                    img.top_left().x.into_inner(),
                    img.top_left().y.into_inner(),
                ];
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

fn compute_palette_overrides(term: &Terminal) -> Option<PaletteOverrides> {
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

fn cursor_shape_str(shape: CursorShape) -> &'static str {
    match shape {
        CursorShape::Default | CursorShape::SteadyBlock => "block",
        CursorShape::BlinkingBlock => "blinkingBlock",
        CursorShape::SteadyUnderline => "underline",
        CursorShape::BlinkingUnderline => "blinkingUnderline",
        CursorShape::SteadyBar => "bar",
        CursorShape::BlinkingBar => "blinkingBar",
    }
}

#[derive(Debug, Default)]
struct ApiPaneState {
    /// None = regular WezTerm pane (uses WezTerm exit_behavior config).
    /// Some(b) = API-managed close_on_exit policy.
    close_on_exit: Option<bool>,
    exited: bool,
    exit_code: Option<i32>,
    pty_eof: bool,
    exit_notified: bool,
    pending_auto_close: bool,
}

const API_VIEWER_EVENT_CAP: usize = 8;
static NEXT_API_VIEWER_ID: AtomicUsize = AtomicUsize::new(1);

#[derive(Default)]
struct ApiViewerHub {
    viewers: Mutex<HashMap<usize, smol::channel::Sender<ApiViewerEvent>>>,
}

impl ApiViewerHub {
    fn subscribe(
        self: &Arc<Self>,
        pane_id: PaneId,
        api_state: Arc<Mutex<ApiPaneState>>,
    ) -> ApiViewerSubscription {
        let id = NEXT_API_VIEWER_ID.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = smol::channel::bounded(API_VIEWER_EVENT_CAP);
        self.viewers.lock().insert(id, tx);
        ApiViewerSubscription {
            id,
            rx,
            hub: Arc::clone(self),
            pane_id,
            api_state,
        }
    }

    fn has_viewers(&self) -> bool {
        !self.viewers.lock().is_empty()
    }

    fn broadcast_event(&self, event: ApiViewerEvent) {
        let mut viewers = self.viewers.lock();
        viewers.retain(|_, tx| match tx.try_send(event.clone()) {
            Ok(()) | Err(smol::channel::TrySendError::Full(_)) => true,
            Err(smol::channel::TrySendError::Closed(_)) => false,
        });
    }
}

pub struct ApiViewerSubscription {
    id: usize,
    rx: smol::channel::Receiver<ApiViewerEvent>,
    hub: Arc<ApiViewerHub>,
    pane_id: PaneId,
    api_state: Arc<Mutex<ApiPaneState>>,
}

impl ApiViewerSubscription {
    pub async fn recv(&self) -> Option<ApiViewerEvent> {
        self.rx.recv().await.ok()
    }

    pub fn try_recv(&self) -> Result<ApiViewerEvent, smol::channel::TryRecvError> {
        self.rx.try_recv()
    }
}

impl Drop for ApiViewerSubscription {
    fn drop(&mut self) {
        let remaining = {
            let mut viewers = self.hub.viewers.lock();
            viewers.remove(&self.id);
            viewers.len()
        };
        if remaining == 0 {
            let should_remove = {
                let mut state = self.api_state.lock();
                if state.pending_auto_close {
                    state.pending_auto_close = false;
                    true
                } else {
                    false
                }
            };
            if should_remove {
                let pane_id = self.pane_id;
                promise::spawn::spawn_into_main_thread(async move {
                    if let Some(mux) = Mux::try_get() {
                        mux.remove_pane(pane_id);
                    }
                })
                .detach();
            }
        }
    }
}

pub struct LocalPane {
    pane_id: PaneId,
    terminal: Mutex<Terminal>,
    process: Mutex<ProcessState>,
    pty: Mutex<Box<dyn MasterPty>>,
    writer: Mutex<Box<dyn Write + Send>>,
    domain_id: DomainId,
    tmux_domain: Mutex<Option<Arc<TmuxDomainState>>>,
    proc_list: Mutex<Option<CachedProcInfo>>,
    #[cfg(unix)]
    leader: Arc<Mutex<Option<CachedLeaderInfo>>>,
    command_description: String,
    resume: Mutex<crate::program_resume::ProgramResumeState>,
    root_pid: Option<u32>,
    created_at_ms: i64,
    user_input_sent: AtomicBool,
    api_state: Arc<Mutex<ApiPaneState>>,
    api_viewers: Arc<ApiViewerHub>,
    saved_gui_size: Mutex<Option<TerminalSize>>,
    forced_fit_viewers: AtomicUsize,
}

#[async_trait(?Send)]
impl Pane for LocalPane {
    fn pane_id(&self) -> PaneId {
        self.pane_id
    }

    fn get_metadata(&self) -> Value {
        #[allow(unused_mut)]
        let mut map: BTreeMap<Value, Value> = BTreeMap::new();

        #[cfg(unix)]
        if let Some(tio) = self.pty.lock().get_termios() {
            use nix::sys::termios::LocalFlags;
            // Detect whether we might be in password input mode.
            // If local echo is disabled and canonical input mode
            // is enabled, then we assume that we're in some kind
            // of password-entry mode.
            let pw_input = !tio.local_flags.contains(LocalFlags::ECHO)
                && tio.local_flags.contains(LocalFlags::ICANON);
            map.insert(
                Value::String("password_input".to_string()),
                Value::Bool(pw_input),
            );
        }

        Value::Object(map.into())
    }

    fn get_cursor_position(&self) -> StableCursorPosition {
        let mut cursor = terminal_get_cursor_position(&mut self.terminal.lock());
        if self.tmux_domain.lock().is_some() {
            cursor.visibility = termwiz::surface::CursorVisibility::Hidden;
        }
        cursor
    }

    fn get_keyboard_encoding(&self) -> KeyboardEncoding {
        if self.tmux_domain.lock().is_some() {
            KeyboardEncoding::Xterm
        } else {
            self.terminal.lock().get_keyboard_encoding()
        }
    }

    fn get_current_seqno(&self) -> SequenceNo {
        self.terminal.lock().current_seqno()
    }

    fn get_changed_since(
        &self,
        lines: Range<StableRowIndex>,
        seqno: SequenceNo,
    ) -> RangeSet<StableRowIndex> {
        terminal_get_dirty_lines(&mut self.terminal.lock(), lines, seqno)
    }

    fn for_each_logical_line_in_stable_range_mut(
        &self,
        lines: Range<StableRowIndex>,
        for_line: &mut dyn ForEachPaneLogicalLine,
    ) {
        terminal_for_each_logical_line_in_stable_range_mut(
            &mut self.terminal.lock(),
            lines,
            for_line,
        );
    }

    fn with_lines_mut(&self, lines: Range<StableRowIndex>, with_lines: &mut dyn WithPaneLines) {
        terminal_with_lines_mut(&mut self.terminal.lock(), lines, with_lines)
    }

    fn get_lines(&self, lines: Range<StableRowIndex>) -> (StableRowIndex, Vec<Line>) {
        crate::pane::impl_get_lines_via_with_lines(self, lines)
    }

    fn get_logical_lines(&self, lines: Range<StableRowIndex>) -> Vec<LogicalLine> {
        crate::pane::impl_get_logical_lines_via_get_lines(self, lines)
    }

    fn get_dimensions(&self) -> RenderableDimensions {
        terminal_get_dimensions(&mut self.terminal.lock())
    }

    fn copy_user_vars(&self) -> HashMap<String, String> {
        self.terminal.lock().user_vars().clone()
    }

    fn exit_behavior(&self) -> Option<ExitBehavior> {
        // If we are ssh, and we've not yet fully connected,
        // then override exit_behavior so that we can show
        // connection issues
        let mut pty = self.pty.lock();
        let is_ssh_connecting = pty
            .downcast_mut::<crate::ssh::WrappedSshPty>()
            .map(|s| s.is_connecting())
            .unwrap_or(false);
        let is_failed_spawn = pty.is::<crate::domain::FailedSpawnPty>();

        if is_ssh_connecting || is_failed_spawn {
            Some(ExitBehavior::CloseOnCleanExit)
        } else {
            None
        }
    }

    fn kill(&self) {
        let mut proc = self.process.lock();
        log::debug!(
            "killing process in pane {}, state is {:?}",
            self.pane_id,
            proc
        );
        match &mut *proc {
            ProcessState::Running {
                signaller, killed, ..
            } => {
                let _ = signaller.kill();
                *killed = true;
            }
            ProcessState::DeadPendingClose { killed } => {
                *killed = true;
            }
            _ => {}
        }
        drop(proc);
        self.api_state.lock().pending_auto_close = false;
        self.api_viewers.broadcast_event(ApiViewerEvent::Gone);
    }

    fn is_dead(&self) -> bool {
        let mut proc = self.process.lock();

        const EXIT_BEHAVIOR: &str = "This message is shown because \
            \x1b]8;;https://wezterm.org/\
            config/lua/config/exit_behavior.html\
            \x1b\\exit_behavior\x1b]8;;\x1b\\";

        let mut terse = String::new();
        let mut brief = String::new();
        let mut trailer = String::new();
        let cmd = &self.command_description;

        match &mut *proc {
            ProcessState::Running {
                child_waiter,
                killed,
                ..
            } => {
                let status = match child_waiter.try_recv() {
                    Ok(Ok(s)) => Some(s),
                    Err(TryRecvError::Empty) => None,
                    _ => Some(ExitStatus::with_exit_code(1)),
                };

                if let Some(status) = status {
                    let code = status.exit_code() as i32;
                    let (api_managed, pty_eof) = {
                        let mut api = self.api_state.lock();
                        api.exited = true;
                        if api.exit_code.is_none() {
                            api.exit_code = Some(code);
                        }
                        (api.close_on_exit, api.pty_eof)
                    };

                    if api_managed.is_some() {
                        if *killed {
                            *proc = ProcessState::Dead;
                        } else {
                            // Wait for finalize_exit_on_eof() after PTY EOF has flushed
                            // final output bytes before deciding hold vs auto-close.
                            *proc = ProcessState::DeadPendingClose { killed: false };
                        }
                    } else if self.api_viewers.has_viewers() && !pty_eof && !*killed {
                        // Hold briefly until PTY EOF finishes delivering final output + exit.
                        *proc = ProcessState::DeadPendingClose { killed: false };
                    } else {
                        let success = match status.success() {
                            true => true,
                            false => configuration()
                                .clean_exit_codes
                                .contains(&status.exit_code()),
                        };

                        match (
                            self.exit_behavior()
                                .unwrap_or_else(|| configuration().exit_behavior),
                            success,
                            killed,
                        ) {
                            (ExitBehavior::Close, _, _) => *proc = ProcessState::Dead,
                            (ExitBehavior::CloseOnCleanExit, false, _) => {
                                brief = format!("⚠️  Process {cmd} didn't exit cleanly");
                                terse = format!("{status}.");
                                trailer = format!("{EXIT_BEHAVIOR}=\"CloseOnCleanExit\"");

                                *proc = ProcessState::DeadPendingClose { killed: false }
                            }
                            (ExitBehavior::CloseOnCleanExit, ..) => *proc = ProcessState::Dead,
                            (ExitBehavior::Hold, success, false) => {
                                trailer = format!("{EXIT_BEHAVIOR}=\"Hold\"");

                                if success {
                                    brief = format!("👍 Process {cmd} completed.");
                                    terse = "done".to_string();
                                } else {
                                    brief = format!("⚠️  Process {cmd} didn't exit cleanly");
                                    terse = format!("{status}");
                                }
                                *proc = ProcessState::DeadPendingClose { killed: false }
                            }
                            (ExitBehavior::Hold, _, true) => *proc = ProcessState::Dead,
                        }
                    }
                    log::debug!("child terminated, new state is {:?}", proc);
                }
            }
            ProcessState::DeadPendingClose { killed } => {
                if *killed {
                    *proc = ProcessState::Dead;
                    log::debug!("child state -> {:?}", proc);
                }
            }
            ProcessState::Dead => {}
        }

        let mut notify = None;
        if !terse.is_empty() {
            match configuration().exit_behavior_messaging {
                ExitBehaviorMessaging::Verbose => {
                    if terse == "done" {
                        notify = Some(format!("\r\n{brief}\r\n{trailer}"));
                    } else {
                        notify = Some(format!("\r\n{brief}\r\n{terse}\r\n{trailer}"));
                    }
                }
                ExitBehaviorMessaging::Brief => {
                    if terse == "done" {
                        notify = Some(format!("\r\n{brief}"));
                    } else {
                        notify = Some(format!("\r\n{brief}\r\n{terse}"));
                    }
                }
                ExitBehaviorMessaging::Terse => {
                    notify = Some(format!("\r\n[{terse}]"));
                }
                ExitBehaviorMessaging::None => {}
            }
        }

        if let Some(notify) = notify {
            emit_output_for_pane(self.pane_id, &notify);
        }

        match &*proc {
            ProcessState::Running { .. } => false,
            ProcessState::DeadPendingClose { .. } => false,
            ProcessState::Dead => true,
        }
    }

    fn set_clipboard(&self, clipboard: &Arc<dyn Clipboard>) {
        self.terminal.lock().set_clipboard(clipboard);
    }

    fn set_download_handler(&self, handler: &Arc<dyn DownloadHandler>) {
        self.terminal.lock().set_download_handler(handler);
    }

    fn set_config(&self, config: Arc<dyn TerminalConfiguration>) {
        self.terminal.lock().set_config(config);
    }

    fn get_config(&self) -> Option<Arc<dyn TerminalConfiguration>> {
        Some(self.terminal.lock().get_config())
    }

    fn perform_actions(&self, actions: Vec<termwiz::escape::Action>) {
        for action in &actions {
            if let termwiz::escape::Action::OperatingSystemCommand(osc) = action {
                if let termwiz::escape::OperatingSystemCommand::ProgramResume(body) = &**osc {
                    self.resume.lock().handle_report(body);
                }
            }
        }
        self.terminal.lock().perform_actions(actions);
    }

    fn mouse_event(&self, event: MouseEvent) -> Result<(), Error> {
        Mux::get().record_input_for_current_identity();
        self.terminal.lock().mouse_event(event)
    }

    fn key_down(&self, key: KeyCode, mods: KeyModifiers) -> Result<(), Error> {
        self.user_input_sent.store(true, Ordering::Relaxed);
        Mux::get().record_input_for_current_identity();
        if self.tmux_domain.lock().is_some() {
            log::trace!("key: {:?}", key);
            if key == KeyCode::Char('q') {
                self.terminal.lock().send_paste("detach\n")?;
            }
            return Ok(());
        } else {
            self.terminal.lock().key_down(key, mods)
        }
    }

    fn key_up(&self, key: KeyCode, mods: KeyModifiers) -> Result<(), Error> {
        Mux::get().record_input_for_current_identity();
        self.terminal.lock().key_up(key, mods)
    }

    fn resize(&self, size: TerminalSize) -> Result<(), Error> {
        self.pty.lock().resize(PtySize {
            rows: size.rows.try_into()?,
            cols: size.cols.try_into()?,
            pixel_width: size.pixel_width.try_into()?,
            pixel_height: size.pixel_height.try_into()?,
        })?;
        self.terminal.lock().resize(size);
        if self.api_viewers.has_viewers() {
            Mux::notify_from_any_thread(MuxNotification::PaneOutput(self.pane_id));
        }
        Ok(())
    }

    fn writer(&self) -> MappedMutexGuard<'_, dyn std::io::Write> {
        Mux::get().record_input_for_current_identity();
        MutexGuard::map(self.writer.lock(), |writer| {
            let w: &mut dyn std::io::Write = writer;
            w
        })
    }

    fn reader(&self) -> anyhow::Result<Option<Box<dyn std::io::Read + Send>>> {
        Ok(Some(self.pty.lock().try_clone_reader()?))
    }

    fn send_paste(&self, text: &str) -> Result<(), Error> {
        self.user_input_sent.store(true, Ordering::Relaxed);
        Mux::get().record_input_for_current_identity();
        if self.tmux_domain.lock().is_some() {
            Ok(())
        } else {
            self.terminal.lock().send_paste(text)
        }
    }

    fn get_title(&self) -> String {
        let title = self.terminal.lock().get_title().to_string();
        // If the title is the default pane title, then try to spice
        // things up a bit by returning the process basename instead
        if title == "wezterm" {
            if let Some(proc_name) = self.get_foreground_process_name(CachePolicy::AllowStale) {
                let proc_name = std::path::Path::new(&proc_name);
                if let Some(name) = proc_name.file_name() {
                    return name.to_string_lossy().to_string();
                }
            }
        }

        title
    }

    fn get_progress(&self) -> Progress {
        self.terminal.lock().get_progress()
    }

    fn palette(&self) -> ColorPalette {
        self.terminal.lock().palette()
    }

    fn domain_id(&self) -> DomainId {
        self.domain_id
    }

    fn erase_scrollback(&self, erase_mode: ScrollbackEraseMode) {
        match erase_mode {
            ScrollbackEraseMode::ScrollbackOnly => {
                self.terminal.lock().erase_scrollback();
            }
            ScrollbackEraseMode::ScrollbackAndViewport => {
                self.terminal.lock().erase_scrollback_and_viewport();
            }
        }
    }

    fn focus_changed(&self, focused: bool) {
        self.terminal.lock().focus_changed(focused);
    }

    fn has_unseen_output(&self) -> bool {
        self.terminal.lock().has_unseen_output()
    }

    fn is_mouse_grabbed(&self) -> bool {
        if self.tmux_domain.lock().is_some() {
            false
        } else {
            self.terminal.lock().is_mouse_grabbed()
        }
    }

    fn is_alt_screen_active(&self) -> bool {
        if self.tmux_domain.lock().is_some() {
            false
        } else {
            self.terminal.lock().is_alt_screen_active()
        }
    }

    fn get_current_working_dir(&self, policy: CachePolicy) -> Option<Url> {
        self.terminal
            .lock()
            .get_current_dir()
            .cloned()
            .or_else(|| self.divine_current_working_dir(policy))
    }

    fn tty_name(&self) -> Option<String> {
        #[cfg(unix)]
        {
            let name = self.pty.lock().tty_name()?;
            Some(name.to_string_lossy().into_owned())
        }

        #[cfg(windows)]
        {
            None
        }
    }

    fn get_foreground_process_info(&self, policy: CachePolicy) -> Option<LocalProcessInfo> {
        #[cfg(unix)]
        if let Some(pid) = self.pty.lock().process_group_leader() {
            return LocalProcessInfo::with_root_pid(pid as u32);
        }

        self.divine_foreground_process(policy)
    }

    fn get_foreground_process_name(&self, policy: CachePolicy) -> Option<String> {
        #[cfg(unix)]
        {
            let leader = self.get_leader(policy);
            if let Some(path) = &leader.path {
                return Some(path.to_string_lossy().to_string());
            }
            return None;
        }

        #[cfg(windows)]
        if let Some(fg) = self.divine_foreground_process(policy) {
            return Some(fg.executable.to_string_lossy().to_string());
        }

        #[allow(unreachable_code)]
        None
    }

    fn can_close_without_prompting(&self, _reason: CloseReason) -> bool {
        if let Some(info) = self.divine_process_list(CachePolicy::FetchImmediate) {
            log::trace!(
                "can_close_without_prompting? procs in pane {:#?}",
                info.root
            );

            let hook_result = config::run_immediate_with_lua_config(|lua| {
                let lua = match lua {
                    Some(lua) => lua,
                    None => return Ok(None),
                };
                let v = config::lua::emit_sync_callback(
                    &*lua,
                    ("mux-is-process-stateful".to_string(), (info.root.clone())),
                )?;
                match v {
                    mlua::Value::Nil => Ok(None),
                    mlua::Value::Boolean(v) => Ok(Some(v)),
                    _ => Ok(None),
                }
            });

            fn default_stateful_check(proc_list: &LocalProcessInfo) -> bool {
                // Fig uses `figterm` a pseudo terminal for a lot of functionality, it runs between
                // the shell and terminal. Unfortunately it is typically named `<shell> (figterm)`,
                // which prevents the statuful check from passing. This strips the suffix from the
                // process name to allow the check to pass.
                let names = proc_list
                    .flatten_to_exe_names()
                    .into_iter()
                    .map(|s| match s.strip_suffix(" (figterm)") {
                        Some(s) => s.into(),
                        None => s,
                    })
                    .collect::<HashSet<_>>();

                let skip = configuration()
                    .skip_close_confirmation_for_processes_named
                    .iter()
                    .cloned()
                    .collect::<HashSet<_>>();

                if !names.is_subset(&skip) {
                    // There are other processes running than are listed,
                    // so we consider this to be stateful
                    return true;
                }
                false
            }

            let is_stateful = match hook_result {
                Ok(None) => default_stateful_check(&info.root),
                Ok(Some(s)) => s,
                Err(err) => {
                    log::error!(
                        "Error while running mux-is-process-stateful \
                         hook: {:#}, falling back to default behavior",
                        err
                    );
                    default_stateful_check(&info.root)
                }
            };

            !is_stateful
        } else {
            #[cfg(unix)]
            {
                // If the process is dead but exit_behavior is holding the
                // window, we don't need to prompt to confirm closing.
                // That is detectable as no longer having a process group leader.
                if self.pty.lock().process_group_leader().is_none() {
                    return true;
                }
            }

            false
        }
    }

    fn get_semantic_zones(&self) -> anyhow::Result<Vec<SemanticZone>> {
        let mut term = self.terminal.lock();
        term.get_semantic_zones()
    }

    async fn search(
        &self,
        pattern: Pattern,
        range: Range<StableRowIndex>,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<SearchResult>> {
        let term = self.terminal.lock();
        let screen = term.screen();

        enum CompiledPattern {
            CaseSensitiveString(String),
            CaseInSensitiveString(String),
            Regex(Regex),
        }

        let pattern = match pattern {
            Pattern::CaseSensitiveString(s) => CompiledPattern::CaseSensitiveString(s),
            Pattern::CaseInSensitiveString(s) => {
                // normalize the case so we match everything lowercase
                CompiledPattern::CaseInSensitiveString(s.to_lowercase())
            }
            Pattern::CaseSmartString(s) => {
                if s.chars().any(|c| c.is_uppercase()) {
                    CompiledPattern::CaseSensitiveString(s)
                } else {
                    // normalize the case so we match everything lowercase
                    CompiledPattern::CaseInSensitiveString(s.to_lowercase())
                }
            }
            Pattern::Regex(r) => CompiledPattern::Regex(Regex::new(&r)?),
        };

        let mut results = vec![];
        let mut uniq_matches: HashMap<String, usize> = HashMap::new();

        screen.for_each_logical_line_in_stable_range(range, |sr, lines| {
            if let Some(limit) = limit {
                if results.len() == limit as usize {
                    // We've reach the limit, stop iteration.
                    return false;
                }
            }

            if lines.is_empty() {
                // Nothing to do on this iteration, carry on with the next.
                return true;
            }
            let haystack = if lines.len() == 1 {
                lines[0].as_str()
            } else {
                let mut s = String::new();
                for line in lines {
                    s.push_str(&line.as_str());
                }
                Cow::Owned(s)
            };
            let stable_idx = sr.start;

            if haystack.is_empty() {
                return true;
            }

            let haystack = match &pattern {
                CompiledPattern::CaseInSensitiveString(_) => Cow::Owned(haystack.to_lowercase()),
                _ => haystack,
            };
            let mut coords = None;

            match &pattern {
                CompiledPattern::CaseInSensitiveString(s)
                | CompiledPattern::CaseSensitiveString(s) => {
                    for (idx, s) in haystack.match_indices(s) {
                        found_match(
                            s,
                            idx,
                            lines,
                            stable_idx,
                            &mut uniq_matches,
                            &mut coords,
                            &mut results,
                        );
                    }
                }
                CompiledPattern::Regex(re) => {
                    // Allow for the regex to contain captures
                    for capture_res in re.captures_iter(&haystack) {
                        match capture_res {
                            Ok(c) => {
                                // Look for the captures in reverse order, as index==0 is
                                // the whole matched string.  We can't just call
                                // `c.iter().rev()` as the capture iterator isn't double-ended.
                                for idx in (0..c.len()).rev() {
                                    if let Some(m) = c.get(idx) {
                                        found_match(
                                            m.as_str(),
                                            m.start(),
                                            lines,
                                            stable_idx,
                                            &mut uniq_matches,
                                            &mut coords,
                                            &mut results,
                                        );
                                        break;
                                    }
                                }
                            }
                            Err(err) => {
                                // On errors like max backtracking limit reached, fancy_regex does
                                // NOT advance the iterator position, so silently ignoring Err
                                // would loop forever.
                                log::warn!("line {stable_idx} search error: {err}");
                                log::warn!("stopping collecting matches on line {stable_idx}");
                                break;
                            }
                        }
                    }
                }
            }

            // Keep iterating
            true
        });

        #[derive(Copy, Clone, Debug)]
        struct Coord {
            byte_idx: usize,
            grapheme_idx: usize,
            stable_row: StableRowIndex,
        }

        fn found_match(
            text: &str,
            byte_idx: usize,
            lines: &[&Line],
            stable_idx: StableRowIndex,
            uniq_matches: &mut HashMap<String, usize>,
            coords: &mut Option<Vec<Coord>>,
            results: &mut Vec<SearchResult>,
        ) {
            if coords.is_none() {
                coords.replace(make_coords(lines, stable_idx));
            }
            let coords = coords.as_ref().unwrap();

            let match_id = match uniq_matches.get(text).copied() {
                Some(id) => id,
                None => {
                    let id = uniq_matches.len();
                    uniq_matches.insert(text.to_owned(), id);
                    id
                }
            };
            let (start_x, start_y) = haystack_idx_to_coord(byte_idx, coords);
            let (end_x, end_y) = haystack_idx_to_coord(byte_idx + text.len(), coords);
            results.push(SearchResult {
                start_x,
                start_y,
                end_x,
                end_y,
                match_id,
            });
        }

        fn make_coords(lines: &[&Line], stable_row: StableRowIndex) -> Vec<Coord> {
            let mut byte_idx = 0;
            let mut coords = vec![];

            for (row_idx, line) in lines.iter().enumerate() {
                for cell in line.visible_cells() {
                    coords.push(Coord {
                        byte_idx,
                        grapheme_idx: cell.cell_index(),
                        stable_row: stable_row + row_idx as StableRowIndex,
                    });
                    byte_idx += cell.str().len();
                }
            }

            coords
        }

        fn haystack_idx_to_coord(idx: usize, coords: &[Coord]) -> (usize, StableRowIndex) {
            let c = coords
                .binary_search_by(|ele| ele.byte_idx.cmp(&idx))
                .or_else(|i| -> Result<usize, usize> { Ok(i) })
                .unwrap();
            let coord = coords.get(c).map(|c| *c).unwrap_or_else(|| {
                let last = coords.last().unwrap();
                Coord {
                    grapheme_idx: last.grapheme_idx + 1,
                    ..*last
                }
            });
            (coord.grapheme_idx, coord.stable_row)
        }

        Ok(results)
    }
}

struct LocalPaneDCSHandler {
    pane_id: PaneId,
    tmux_domain: Option<Arc<TmuxDomainState>>,
}

pub(crate) fn emit_output_for_pane(pane_id: PaneId, message: &str) {
    let mut parser = termwiz::escape::parser::Parser::new();
    let mut actions = vec![Action::CSI(CSI::Sgr(Sgr::Reset))];
    parser.parse(message.as_bytes(), |action| actions.push(action));

    promise::spawn::spawn_into_main_thread(async move {
        let mux = Mux::get();
        if let Some(pane) = mux.get_pane(pane_id) {
            pane.perform_actions(actions);
            mux.notify(MuxNotification::PaneOutput(pane_id));
        }
    })
    .detach();
}

impl wezterm_term::DeviceControlHandler for LocalPaneDCSHandler {
    fn handle_device_control(&mut self, control: termwiz::escape::DeviceControlMode) {
        match control {
            DeviceControlMode::Enter(mode) => {
                if !mode.ignored_extra_intermediates
                    && mode.params.len() == 1
                    && mode.params[0] == 1000
                    && mode.intermediates.is_empty()
                {
                    log::info!("tmux -CC mode requested");

                    // Create a new domain to host these tmux tabs
                    let domain = TmuxDomain::new(self.pane_id);
                    let tmux_domain = Arc::clone(&domain.inner);

                    let domain: Arc<dyn Domain> = Arc::new(domain);
                    let mux = Mux::get();
                    mux.add_domain(&domain);

                    if let Some(pane) = mux.get_pane(self.pane_id) {
                        let pane = pane.downcast_ref::<LocalPane>().unwrap();
                        pane.tmux_domain.lock().replace(Arc::clone(&tmux_domain));

                        emit_output_for_pane(
                            self.pane_id,
                            "\r\n[This pane is running tmux control mode. Press q to detach]",
                        );
                    }

                    self.tmux_domain.replace(tmux_domain);

                // TODO: do we need to proactively list available tabs here?
                // if so we should arrange to call domain.attach() and make
                // it do the right thing.
                } else if configuration().log_unknown_escape_sequences {
                    log::warn!("unknown DeviceControlMode::Enter {:?}", mode,);
                }
            }
            DeviceControlMode::Exit => {
                if let Some(tmux) = self.tmux_domain.take() {
                    let mux = Mux::get();
                    if let Some(pane) = mux.get_pane(self.pane_id) {
                        let pane = pane.downcast_ref::<LocalPane>().unwrap();
                        pane.tmux_domain.lock().take();
                    }
                    mux.domain_was_detached(tmux.domain_id);
                }
            }
            DeviceControlMode::Data(c) => {
                if configuration().log_unknown_escape_sequences {
                    log::warn!(
                        "unhandled DeviceControlMode::Data {:x} {}",
                        c,
                        (c as char).escape_debug()
                    );
                }
            }
            DeviceControlMode::TmuxEvents(events) => {
                if let Some(tmux) = self.tmux_domain.as_ref() {
                    tmux.advance(events);
                } else {
                    log::warn!("unhandled DeviceControlMode::TmuxEvents {:?}", &events);
                }
            }
            _ => {
                if configuration().log_unknown_escape_sequences {
                    log::warn!("unhandled: {:?}", control);
                }
            }
        }
    }
}

struct LocalPaneNotifHandler {
    pane_id: PaneId,
}

impl AlertHandler for LocalPaneNotifHandler {
    fn alert(&mut self, alert: Alert) {
        let pane_id = self.pane_id;
        promise::spawn::spawn_into_main_thread(async move {
            let mux = Mux::get();
            match &alert {
                Alert::WindowTitleChanged(title) => {
                    if let Some((_domain, window_id, _tab_id)) = mux.resolve_pane_id(pane_id) {
                        if let Some(mut window) = mux.get_window_mut(window_id) {
                            window.set_title(title);
                        }
                    }
                }
                Alert::TabTitleChanged(title) => {
                    if let Some((_domain, _window_id, tab_id)) = mux.resolve_pane_id(pane_id) {
                        if let Some(tab) = mux.get_tab(tab_id) {
                            tab.set_title(title.as_deref().unwrap_or(""));
                        }
                    }
                }
                _ => {}
            }

            mux.notify(MuxNotification::Alert { pane_id, alert });
        })
        .detach();
    }
}

/// This is a little gross; on some systems, our pipe reader will continue
/// to be blocked in read even after the child process has died.
/// We need to wake up and notice that the child terminated in order
/// for our state to wind down.
/// This block schedules a background thread to wait for the child
/// to terminate, and then nudge the muxer to check for dead processes.
/// Without this, typing `exit` in `cmd.exe` would keep the pane around
/// until something else triggered the mux to prune dead processes.
fn split_child(
    mut process: Box<dyn Child>,
) -> (
    Receiver<IoResult<ExitStatus>>,
    Box<dyn ChildKiller + Sync>,
    Option<u32>,
) {
    let pid = process.process_id();
    let signaller = process.clone_killer();

    let (tx, rx) = bounded(1);

    std::thread::spawn(move || {
        let status = process.wait();
        tx.try_send(status).ok();
        promise::spawn::spawn_into_main_thread(async move {
            let mux = Mux::get();
            mux.prune_dead_windows();
        })
        .detach();
    });

    (rx, signaller, pid)
}

impl LocalPane {
    pub fn new(
        pane_id: PaneId,
        mut terminal: Terminal,
        process: Box<dyn Child + Send>,
        pty: Box<dyn MasterPty>,
        writer: Box<dyn Write + Send>,
        domain_id: DomainId,
        command_description: String,
    ) -> Self {
        let (process, signaller, pid) = split_child(process);
        #[cfg(unix)]
        let pty_rdev = crate::program_resume::pty_rdev(pty.tty_name().as_deref());
        #[cfg(not(unix))]
        let pty_rdev = None;

        let api_viewers = Arc::new(ApiViewerHub::default());
        terminal.set_device_control_handler(Box::new(LocalPaneDCSHandler {
            pane_id,
            tmux_domain: None,
        }));
        terminal.set_notification_handler(Box::new(LocalPaneNotifHandler { pane_id }));

        let created_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;

        Self {
            pane_id,
            terminal: Mutex::new(terminal),
            process: Mutex::new(ProcessState::Running {
                child_waiter: process,
                pid,
                signaller,
                killed: false,
            }),
            pty: Mutex::new(pty),
            writer: Mutex::new(writer),
            domain_id,
            tmux_domain: Mutex::new(None),
            proc_list: Mutex::new(None),
            #[cfg(unix)]
            leader: Arc::new(Mutex::new(None)),
            command_description,
            resume: Mutex::new(crate::program_resume::ProgramResumeState::new(pty_rdev)),
            root_pid: pid,
            created_at_ms,
            user_input_sent: AtomicBool::new(false),
            api_state: Arc::new(Mutex::new(ApiPaneState::default())),
            api_viewers,
            saved_gui_size: Mutex::new(None),
            forced_fit_viewers: AtomicUsize::new(0),
        }
    }

    pub fn root_pid(&self) -> Option<u32> {
        self.root_pid
    }

    pub fn created_at_ms(&self) -> i64 {
        self.created_at_ms
    }

    pub fn user_input_sent(&self) -> bool {
        self.user_input_sent.load(Ordering::Relaxed)
    }

    pub fn mark_user_input_sent(&self) {
        self.user_input_sent.store(true, Ordering::Relaxed);
    }

    pub fn write_user_input(&self, data: &[u8]) -> anyhow::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        self.mark_user_input_sent();
        if let Some(mux) = Mux::try_get() {
            mux.record_input_for_current_identity();
        }
        let mut writer = self.writer.lock();
        writer.write_all(data)?;
        writer.flush()?;
        Ok(())
    }

    pub fn set_close_on_exit(&self, close_on_exit: bool) {
        self.api_state.lock().close_on_exit = Some(close_on_exit);
    }

    fn effective_close_on_exit_locked(&self, state: &ApiPaneState) -> bool {
        state.close_on_exit.unwrap_or_else(|| {
            !matches!(
                self.exit_behavior()
                    .unwrap_or_else(|| configuration().exit_behavior),
                ExitBehavior::Hold
            )
        })
    }

    pub fn close_on_exit(&self) -> bool {
        let state = self.api_state.lock();
        self.effective_close_on_exit_locked(&state)
    }

    pub fn is_exited(&self) -> bool {
        self.api_state.lock().exited
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.api_state.lock().exit_code
    }

    pub fn notify_gone(&self) {
        self.api_state.lock().pending_auto_close = false;
        self.api_viewers.broadcast_event(ApiViewerEvent::Gone);
    }

    pub fn stash_gui_size_once(&self, size: TerminalSize) {
        let mut guard = self.saved_gui_size.lock();
        if guard.is_none() {
            *guard = Some(size);
        }
    }

    pub fn take_saved_gui_size(&self) -> Option<TerminalSize> {
        self.saved_gui_size.lock().take()
    }

    pub fn clear_saved_gui_size(&self) {
        *self.saved_gui_size.lock() = None;
    }

    pub fn add_forced_fit_viewer(&self) {
        self.forced_fit_viewers.fetch_add(1, Ordering::AcqRel);
    }

    /// Decrements the forced-fit viewer count (saturating at 0) and returns the
    /// remaining number of active forced-fit viewers.
    pub fn remove_forced_fit_viewer(&self) -> usize {
        let prev = self
            .forced_fit_viewers
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                Some(n.saturating_sub(1))
            })
            .unwrap_or(0);
        prev.saturating_sub(1)
    }

    pub fn forced_fit_viewers(&self) -> usize {
        self.forced_fit_viewers.load(Ordering::Acquire)
    }

    /// Returns `Some(ForegroundJob)` ONLY when a foreground process group
    /// different from `root_pid` owns the controlling PTY.
    pub fn foreground_job(&self) -> Option<ForegroundJob> {
        if self.is_exited() {
            return None;
        }
        #[cfg(unix)]
        {
            let root_pid = self.root_pid?;
            let fd = self.pty.lock().as_raw_fd()?;
            let fg_pgrp = unsafe { libc::tcgetpgrp(fd) };
            if fg_pgrp <= 0 {
                return None;
            }
            let fg_pid = fg_pgrp as u32;
            if fg_pid == root_pid {
                return None;
            }
            let name = process_name_for_pid(fg_pid).unwrap_or_else(|| fg_pid.to_string());
            Some(ForegroundJob { pid: fg_pid, name })
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    pub fn is_password_input(&self) -> bool {
        #[cfg(unix)]
        {
            if let Some(tio) = self.pty.lock().get_termios() {
                use nix::sys::termios::LocalFlags;
                return !tio.local_flags.contains(LocalFlags::ECHO)
                    && tio.local_flags.contains(LocalFlags::ICANON);
            }
        }
        false
    }

    pub fn subscribe_api_viewer(&self) -> ApiViewerSubscription {
        self.api_viewers
            .subscribe(self.pane_id, Arc::clone(&self.api_state))
    }

    /// Single-lock viewport delta render directly from WezTerm's `Terminal`.
    pub fn render_delta(
        &self,
        since_seqno: Option<SequenceNo>,
        force_full: bool,
    ) -> PaneRenderDelta {
        self.render_delta_checked(since_seqno, None, force_full)
    }

    /// Single-lock viewport delta render that also upgrades `full = true` inside
    /// the same terminal lock whenever `cols`, `rows`, `alt_screen`, or
    /// `reverse_video` differ from `prev_sig`.
    pub fn render_delta_checked(
        &self,
        since_seqno: Option<SequenceNo>,
        prev_sig: Option<ViewportSignature>,
        force_full: bool,
    ) -> PaneRenderDelta {
        let (
            seqno,
            full,
            cols,
            rows,
            scrollback_rows,
            physical_top,
            scrollback_top,
            reverse_video,
            alt_screen,
            mouse_mode,
            raw_title,
            osc7_cwd,
            mut cursor,
            changed_lines,
            palette_overrides,
        ) = {
            let term = self.terminal.lock();
            let seqno = term.current_seqno();
            let screen = term.screen();
            let cols = screen.physical_cols;
            let rows = screen.physical_rows;
            let scrollback_rows = screen.scrollback_rows();
            let physical_top = screen.visible_row_to_stable_row(0);
            let scrollback_top = screen.phys_to_stable_row_index(0);
            let reverse_video = term.get_reverse_video();
            let alt_screen = term.is_alt_screen_active();
            let mouse_mode = if term.any_event_mouse_enabled() {
                "any"
            } else if term.button_event_mouse_enabled() {
                "drag"
            } else if term.mouse_tracking_enabled() {
                "click"
            } else {
                "none"
            };
            let raw_title = term.get_title().to_string();
            let osc7_cwd = term.get_current_dir().cloned();
            let pos = term.cursor_pos();
            let cursor = if pos.y >= 0 && (pos.y as usize) < rows {
                Some(WireCursor {
                    x: pos.x,
                    y: pos.y as usize,
                    shape: cursor_shape_str(pos.shape),
                    visible: pos.visibility == CursorVisibility::Visible,
                })
            } else {
                None
            };
            let palette_overrides = compute_palette_overrides(&term);

            let sig_changed = prev_sig.map_or(false, |prev| {
                prev.cols != cols
                    || prev.rows != rows
                    || prev.alt_screen != alt_screen
                    || prev.reverse_video != reverse_video
            });
            let full = force_full || since_seqno.is_none() || sig_changed;

            let phys_top = screen.phys_row(0);
            let phys_end = phys_top.saturating_add(rows).min(scrollback_rows);
            let mut changed_lines = Vec::new();
            if phys_top < phys_end {
                screen.with_phys_lines(phys_top..phys_end, |lines| {
                    for (idx, line) in lines.iter().enumerate() {
                        let include = full
                            || since_seqno
                                .map(|since| line.changed_since(since))
                                .unwrap_or(true);
                        if include {
                            let stable_row = screen.phys_to_stable_row_index(phys_top + idx);
                            changed_lines.push(encode_wire_row(stable_row, line));
                        }
                    }
                });
            }

            (
                seqno,
                full,
                cols,
                rows,
                scrollback_rows,
                physical_top,
                scrollback_top,
                reverse_video,
                alt_screen,
                mouse_mode,
                raw_title,
                osc7_cwd,
                cursor,
                changed_lines,
                palette_overrides,
            )
        };

        if self.tmux_domain.lock().is_some() {
            if let Some(ref mut c) = cursor {
                c.visible = false;
            }
        }

        let title = if raw_title == "wezterm" {
            self.get_foreground_process_name(CachePolicy::AllowStale)
                .and_then(|p| {
                    std::path::Path::new(&p)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                })
                .unwrap_or(raw_title)
        } else {
            raw_title
        };

        let cwd = osc7_cwd
            .or_else(|| self.divine_current_working_dir(CachePolicy::AllowStale))
            .and_then(|url| file_url_to_local_path(&url));

        let password_input = self.is_password_input();
        let (exited, exit_code, close_on_exit) = {
            let state = self.api_state.lock();
            (
                state.exited,
                state.exit_code,
                self.effective_close_on_exit_locked(&state),
            )
        };
        let user_input_sent = self.user_input_sent();

        PaneRenderDelta {
            seqno,
            full,
            cols,
            rows,
            scrollback_rows,
            physical_top,
            scrollback_top,
            reverse_video,
            alt_screen,
            mouse_mode,
            password_input,
            title,
            cwd,
            exited,
            exit_code,
            close_on_exit,
            user_input_sent,
            cursor,
            changed_lines,
            palette_overrides,
        }
    }

    /// Fetch up to `count` rows starting at `start`, clamped to valid scrollback bounds.
    pub fn get_lines_range(&self, start: StableRowIndex, count: usize) -> Vec<WireRow> {
        if count == 0 {
            return Vec::new();
        }
        let term = self.terminal.lock();
        let screen = term.screen();
        let total = screen.scrollback_rows();
        if total == 0 {
            return Vec::new();
        }
        let scrollback_top = screen.phys_to_stable_row_index(0);
        let scrollback_end = screen.phys_to_stable_row_index(total);
        let clamped_start = start.max(scrollback_top).min(scrollback_end);
        let clamped_end = start
            .saturating_add(count as StableRowIndex)
            .max(clamped_start)
            .min(scrollback_end);
        if clamped_start >= clamped_end {
            return Vec::new();
        }

        let phys_start = match screen.stable_row_to_phys(clamped_start) {
            Some(p) => p,
            None => return Vec::new(),
        };
        let phys_len = (clamped_end - clamped_start) as usize;
        let phys_end = phys_start.saturating_add(phys_len).min(total);
        let mut out = Vec::with_capacity(phys_end.saturating_sub(phys_start));
        screen.with_phys_lines(phys_start..phys_end, |lines| {
            for (idx, line) in lines.iter().enumerate() {
                let stable_row = screen.phys_to_stable_row_index(phys_start + idx);
                out.push(encode_wire_row(stable_row, line));
            }
        });
        out
    }

    /// Called by `read_from_pane_pty` AFTER the parser thread has finished
    /// flushing all final PTY bytes. Captures the child's exit code, broadcasts
    /// `ApiViewerEvent::Exit`, and applies `close_on_exit` / crash retention.
    /// Returns `true` if exit lifecycle was fully handled here (caller should
    /// not run the default `ExitBehavior` removal).
    pub(crate) fn finalize_exit_on_eof(&self) -> bool {
        // Grab the child_waiter channel (if not already consumed by is_dead())
        // without holding self.process across recv_timeout.
        let waiter = {
            let proc = self.process.lock();
            match &*proc {
                ProcessState::Running { child_waiter, .. } => Some(child_waiter.clone()),
                _ => None,
            }
        };

        let mut captured_code: Option<i32> = None;
        if let Some(waiter) = waiter {
            if !self.api_state.lock().exited {
                match waiter.recv_timeout(Duration::from_secs(2)) {
                    Ok(Ok(status)) => {
                        captured_code = Some(status.exit_code() as i32);
                    }
                    Ok(Err(_)) | Err(crossbeam::channel::RecvTimeoutError::Disconnected) => {
                        captured_code = Some(1);
                    }
                    Err(crossbeam::channel::RecvTimeoutError::Timeout) => {}
                }
            }
        }

        let (exit_code, close_on_exit, user_input_sent, should_notify, api_managed) = {
            let mut api = self.api_state.lock();
            api.pty_eof = true;
            api.exited = true;
            if api.exit_code.is_none() && captured_code.is_some() {
                api.exit_code = captured_code;
            }
            let exit_code = api.exit_code;
            let close_on_exit = self.effective_close_on_exit_locked(&api);
            let user_input_sent = self.user_input_sent();
            let should_notify = !api.exit_notified;
            api.exit_notified = true;
            (
                exit_code,
                close_on_exit,
                user_input_sent,
                should_notify,
                api.close_on_exit,
            )
        };

        if should_notify {
            self.api_viewers.broadcast_event(ApiViewerEvent::Exit {
                exit_code,
                close_on_exit,
                user_input_sent,
            });
        }

        if let Some(close_on_exit) = api_managed {
            let should_auto_close = close_on_exit && (exit_code == Some(0) || user_input_sent);
            if !should_auto_close {
                // Early startup crash (non-zero without user input) or closeOnExit=false:
                // hold the pane so clients can inspect crash output until explicit DELETE.
                let mut proc = self.process.lock();
                if !matches!(*proc, ProcessState::Dead) {
                    *proc = ProcessState::DeadPendingClose { killed: false };
                }
                return true;
            }

            if !self.api_viewers.has_viewers() {
                let mut proc = self.process.lock();
                *proc = ProcessState::Dead;
                drop(proc);
                let pane_id = self.pane_id;
                promise::spawn::spawn_into_main_thread(async move {
                    if let Some(mux) = Mux::try_get() {
                        mux.remove_pane(pane_id);
                    }
                })
                .detach();
                return true;
            }

            // Hold briefly while WS viewers receive the Exit message; remove on
            // last WS disconnect or after a 5s safety timeout.
            {
                let mut proc = self.process.lock();
                if !matches!(*proc, ProcessState::Dead) {
                    *proc = ProcessState::DeadPendingClose { killed: false };
                }
            }
            self.api_state.lock().pending_auto_close = true;
            let pane_id = self.pane_id;
            let api_state = Arc::clone(&self.api_state);
            promise::spawn::spawn_into_main_thread(async move {
                smol::Timer::after(Duration::from_secs(5)).await;
                let remove = {
                    let mut api = api_state.lock();
                    if api.pending_auto_close {
                        api.pending_auto_close = false;
                        true
                    } else {
                        false
                    }
                };
                if remove {
                    if let Some(mux) = Mux::try_get() {
                        mux.remove_pane(pane_id);
                    }
                }
            })
            .detach();
            return true;
        }

        // Non-API WezTerm pane: if WS viewers are attached and ExitBehavior::Close
        // would immediately delete the pane before Exit is read, hold briefly.
        if self.api_viewers.has_viewers() {
            let behavior = self
                .exit_behavior()
                .unwrap_or_else(|| configuration().exit_behavior);
            if matches!(behavior, ExitBehavior::Close) {
                {
                    let mut proc = self.process.lock();
                    if !matches!(*proc, ProcessState::Dead) {
                        *proc = ProcessState::DeadPendingClose { killed: false };
                    }
                }
                self.api_state.lock().pending_auto_close = true;
                let pane_id = self.pane_id;
                let api_state = Arc::clone(&self.api_state);
                promise::spawn::spawn_into_main_thread(async move {
                    smol::Timer::after(Duration::from_secs(2)).await;
                    let remove = {
                        let mut api = api_state.lock();
                        if api.pending_auto_close {
                            api.pending_auto_close = false;
                            true
                        } else {
                            false
                        }
                    };
                    if remove {
                        if let Some(mux) = Mux::try_get() {
                            mux.remove_pane(pane_id);
                        }
                    }
                })
                .detach();
                return true;
            }
        }

        false
    }

    pub(crate) fn set_resume_token(&self, token: String) {
        self.resume.lock().set_token(token);
    }

    pub(crate) fn live_resume_record(&self) -> Option<crate::program_resume::ResumeRecord> {
        self.resume.lock().live_record()
    }

    #[cfg(unix)]
    fn get_leader(&self, policy: CachePolicy) -> CachedLeaderInfo {
        let mut leader = self.leader.lock();

        if policy == CachePolicy::FetchImmediate {
            leader.replace(CachedLeaderInfo::new(self.pty.lock().as_raw_fd()));
        } else if let Some(info) = leader.as_mut() {
            // If stale, queue up some work in another thread to update.
            // Right now, we'll return the stale data.
            if info.expired() && info.can_update() {
                info.updating = true;
                let leader_ref = Arc::clone(&self.leader);
                std::thread::spawn(move || {
                    let mut leader = leader_ref.lock();
                    if let Some(leader) = leader.as_mut() {
                        leader.update();
                    }
                });
            }
        } else {
            leader.replace(CachedLeaderInfo::new(self.pty.lock().as_raw_fd()));
        }

        (*leader).clone().unwrap()
    }

    fn divine_current_working_dir(&self, policy: CachePolicy) -> Option<Url> {
        #[cfg(unix)]
        {
            let leader = self.get_leader(policy);
            if let Some(path) = &leader.current_working_dir {
                return Url::from_directory_path(path).ok();
            }
            return None;
        }

        #[cfg(windows)]
        if let Some(fg) = self.divine_foreground_process(policy) {
            return Url::from_directory_path(fg.cwd).ok();
        }

        #[allow(unreachable_code)]
        None
    }

    fn divine_process_list(
        &self,
        policy: CachePolicy,
    ) -> Option<MappedMutexGuard<'_, CachedProcInfo>> {
        if let ProcessState::Running { pid: Some(pid), .. } = &*self.process.lock() {
            let mut proc_list = self.proc_list.lock();

            let expired = policy == CachePolicy::FetchImmediate
                || proc_list
                    .as_ref()
                    .map(|info| info.updated.elapsed() > PROC_INFO_CACHE_TTL)
                    .unwrap_or(true);

            if expired {
                log::trace!("CachedProcInfo expired, refresh");
                let root = LocalProcessInfo::with_root_pid(*pid)?;

                // Windows doesn't have any job control or session concept,
                // so we infer that the equivalent to the process group
                // leader is the most recently spawned program running
                // in the console
                let mut youngest = &root;

                fn find_youngest<'a>(
                    proc: &'a LocalProcessInfo,
                    youngest: &mut &'a LocalProcessInfo,
                ) {
                    if proc.start_time >= youngest.start_time {
                        *youngest = proc;
                    }

                    for child in proc.children.values() {
                        #[cfg(windows)]
                        if child.console == 0 {
                            continue;
                        }
                        find_youngest(child, youngest);
                    }
                }

                find_youngest(&root, &mut youngest);
                let mut foreground = youngest.clone();
                foreground.children.clear();

                proc_list.replace(CachedProcInfo {
                    root,
                    foreground,
                    updated: Instant::now(),
                });
                log::trace!("CachedProcInfo updated");
            }

            return Some(MutexGuard::map(proc_list, |info| info.as_mut().unwrap()));
        }
        None
    }

    #[allow(dead_code)]
    fn divine_foreground_process(&self, policy: CachePolicy) -> Option<LocalProcessInfo> {
        if let Some(info) = self.divine_process_list(policy) {
            Some(info.foreground.clone())
        } else {
            None
        }
    }
}

#[cfg(unix)]
fn process_name_for_pid(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    if let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
        let trimmed = comm.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Some(path) = LocalProcessInfo::executable_path(pid) {
        if let Some(name) = path.file_name() {
            let s = name.to_string_lossy();
            if !s.is_empty() {
                return Some(s.into_owned());
            }
        }
    }
    LocalProcessInfo::with_root_pid(pid).map(|info| info.name)
}

impl Drop for LocalPane {
    fn drop(&mut self) {
        self.api_viewers.broadcast_event(ApiViewerEvent::Gone);
        // Avoid lingering zombies if we can, but don't block forever.
        // <https://github.com/wezterm/wezterm/issues/558>
        if let ProcessState::Running { signaller, .. } = &mut *self.process.lock() {
            let _ = signaller.kill();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wezterm_term::image::ImageDataType;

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

    #[test]
    fn file_url_to_local_path_decodes_local_and_rejects_remote() {
        let local = Url::parse("file:///var/tmp/my%20dir").unwrap();
        assert_eq!(
            file_url_to_local_path(&local).as_deref(),
            Some("/var/tmp/my dir")
        );

        let localhost = Url::parse("file://localhost/var/tmp/a%20b").unwrap();
        assert_eq!(
            file_url_to_local_path(&localhost).as_deref(),
            Some("/var/tmp/a b")
        );

        if let Some(host) = local_hostname() {
            let own = Url::parse(&format!("file://{host}/var/tmp/own%20host")).unwrap();
            assert_eq!(
                file_url_to_local_path(&own).as_deref(),
                Some("/var/tmp/own host")
            );
        }

        let remote = Url::parse("file://remote-box.invalid/var/tmp/my%20dir").unwrap();
        assert_eq!(file_url_to_local_path(&remote), None);

        let http = Url::parse("https://example.com/var/tmp").unwrap();
        assert_eq!(file_url_to_local_path(&http), None);
    }
}

use crate::local::safely_create_socket_at_path;
use anyhow::{anyhow, Context as _};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use futures::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use futures::FutureExt;
use mux::localpane::{
    file_url_to_local_path, hex_decode_32, lookup_wire_image, ApiViewerEvent, ForegroundJob,
    LocalPane, PaletteOverrides, PaneRenderDelta, ViewportSignature, WireCursor, WireRow,
};
use mux::pane::{CachePolicy, Pane, PaneId, Pattern};
use mux::tab::Tab;
use mux::{Mux, MuxNotification};
use portable_pty::cmdbuilder::CommandBuilder;
use promise::spawn::spawn_into_main_thread;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use termwiz::surface::SequenceNo;
use wezterm_term::{
    Alert, ClipboardSelection, KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    SemanticType, StableRowIndex, TerminalSize,
};
use wezterm_uds::{UnixListener, UnixStream};

const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 1024 * 1024;
const MAX_WS_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_IN_FLIGHT_FRAMES: usize = 2;
const INITIAL_SCROLLBACK_PREFETCH_ROWS: usize = 64;
const MAX_GET_LINES_COUNT: usize = 256;
const DEFAULT_SEARCH_LIMIT: usize = 200;
const MAX_SEARCH_LIMIT: usize = 1000;
const MIN_TERMINAL_COLS: usize = 1;
const MAX_TERMINAL_COLS: usize = 1000;
const MIN_TERMINAL_ROWS: usize = 1;
const MAX_TERMINAL_ROWS: usize = 1000;
const DEFAULT_TERMINAL_COLS: usize = 80;
const DEFAULT_TERMINAL_ROWS: usize = 24;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

pub struct ApiListener {
    listener: UnixListener,
    path: PathBuf,
    _socket_lock: Option<File>,
}

impl ApiListener {
    /// Bind the HTTP + WebSocket API Unix domain socket with `0700` parent
    /// directory creation, `0600` socket permissions, `.lock` flock, and
    /// stale-socket probing via `local.rs` helpers.
    pub fn bind(sock_path: &Path) -> anyhow::Result<Self> {
        Self::bind_with_options(sock_path, false, true)
    }

    pub fn bind_with_options(
        sock_path: &Path,
        skip_permissions_check: bool,
        lock_socket: bool,
    ) -> anyhow::Result<Self> {
        let (listener, socket_lock) =
            safely_create_socket_at_path(sock_path, skip_permissions_check, lock_socket, true)?;
        Ok(Self {
            listener,
            path: sock_path.to_path_buf(),
            _socket_lock: socket_lock,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Run the accept loop on the current thread, dispatching each accepted
    /// connection onto the `smol` executor.
    pub fn run(&mut self) {
        log::info!("API listener serving on {}", self.path.display());
        for stream in self.listener.incoming() {
            match stream {
                Ok(stream) => {
                    smol::spawn(async move {
                        if let Err(err) = handle_connection(stream).await {
                            log::debug!("api connection ended: {:#}", err);
                        }
                    })
                    .detach();
                }
                Err(err) => {
                    log::error!("API accept failed on {}: {}", self.path.display(), err);
                    return;
                }
            }
        }
    }
}

/// Dispatch an async operation onto WezTerm's main thread (required for `Mux`
/// mutations and `?Send` `Domain::spawn_pane`) and await its result from `smol`.
async fn run_on_main_thread<F, Fut, T>(f: F) -> anyhow::Result<T>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = anyhow::Result<T>> + 'static,
    T: Send + 'static,
{
    let (tx, rx) = smol::channel::bounded(1);
    spawn_into_main_thread(async move {
        promise::spawn::spawn(async move {
            let res = f().await;
            let _ = tx.send(res).await;
        })
        .detach();
    })
    .detach();
    rx.recv()
        .await
        .map_err(|_| anyhow!("main thread task cancelled"))?
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
    leftover: Vec<u8>,
}

fn decode_form_component(raw: &str) -> String {
    let spaces: std::borrow::Cow<'_, str> = if raw.contains('+') {
        std::borrow::Cow::Owned(raw.replace('+', " "))
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    percent_encoding::percent_decode_str(&spaces)
        .decode_utf8_lossy()
        .into_owned()
}

fn parse_query_string(qs: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in qs.split('&') {
        if pair.is_empty() {
            continue;
        }
        let mut parts = pair.splitn(2, '=');
        let raw_k = parts.next().unwrap_or("");
        let raw_v = parts.next().unwrap_or("");
        map.insert(decode_form_component(raw_k), decode_form_component(raw_v));
    }
    map
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| pos + 4)
}

async fn read_http_request<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> anyhow::Result<Option<ParsedHttpRequest>> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];

    let header_end = loop {
        if let Some(end) = find_header_end(&buf) {
            break end;
        }
        if buf.len() >= MAX_HTTP_HEADER_BYTES {
            anyhow::bail!("HTTP headers exceed limit");
        }
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            anyhow::bail!("unexpected EOF while reading HTTP headers");
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let (method, raw_path, headers) = {
        let mut header_storage = [httparse::EMPTY_HEADER; 64];
        let mut req = httparse::Request::new(&mut header_storage);
        match req.parse(&buf[..header_end])? {
            httparse::Status::Complete(_) => {}
            httparse::Status::Partial => anyhow::bail!("incomplete HTTP request headers"),
        }
        let method = req
            .method
            .ok_or_else(|| anyhow!("missing HTTP method"))?
            .to_string();
        let raw_path = req
            .path
            .ok_or_else(|| anyhow!("missing HTTP path"))?
            .to_string();
        let mut headers = HashMap::new();
        for h in req.headers.iter() {
            let name = h.name.to_ascii_lowercase();
            let value = String::from_utf8_lossy(h.value).trim().to_string();
            headers
                .entry(name)
                .and_modify(|existing: &mut String| {
                    existing.push_str(", ");
                    existing.push_str(&value);
                })
                .or_insert(value);
        }
        (method, raw_path, headers)
    };

    let (path, query) = match raw_path.split_once('?') {
        Some((p, q)) => (p.to_string(), parse_query_string(q)),
        None => (raw_path, HashMap::new()),
    };

    let content_length: usize = match headers.get("content-length") {
        Some(v) => v
            .parse::<usize>()
            .context("invalid Content-Length header")?,
        None => 0,
    };
    if content_length > MAX_HTTP_BODY_BYTES {
        anyhow::bail!("HTTP body exceeds limit");
    }

    let extra = buf[header_end..].to_vec();
    let (body, leftover) = if content_length == 0 {
        (Vec::new(), extra)
    } else if extra.len() >= content_length {
        (
            extra[..content_length].to_vec(),
            extra[content_length..].to_vec(),
        )
    } else {
        let mut body = extra;
        body.reserve(content_length - body.len());
        while body.len() < content_length {
            let need = (content_length - body.len()).min(chunk.len());
            let n = reader.read(&mut chunk[..need]).await?;
            if n == 0 {
                anyhow::bail!("unexpected EOF while reading HTTP body");
            }
            body.extend_from_slice(&chunk[..n]);
        }
        (body, Vec::new())
    };

    Ok(Some(ParsedHttpRequest {
        method,
        path,
        query,
        headers,
        body,
        leftover,
    }))
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

async fn write_json_response<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    status: u16,
    payload: &T,
) -> anyhow::Result<()> {
    let body = serde_json::to_vec(payload)?;
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        status,
        reason_phrase(status),
        body.len()
    );
    writer.write_all(header.as_bytes()).await?;
    writer.write_all(&body).await?;
    writer.flush().await?;
    Ok(())
}

async fn write_empty_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    status: u16,
) -> anyhow::Result<()> {
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        status,
        reason_phrase(status),
    );
    writer.write_all(header.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

async fn write_binary_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    status: u16,
    content_type: &str,
    extra_headers: &str,
    body: &[u8],
) -> anyhow::Result<()> {
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n",
        status,
        reason_phrase(status),
        content_type,
        extra_headers,
        body.len()
    );
    writer.write_all(header.as_bytes()).await?;
    writer.write_all(body).await?;
    writer.flush().await?;
    Ok(())
}

#[derive(Serialize)]
struct ErrorBody {
    error: String,
}

#[derive(Serialize)]
struct ConflictBody {
    error: String,
    foreground: ForegroundJob,
}

#[derive(Serialize)]
struct HealthBody {
    ok: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PaneInfo {
    id: String,
    workspace: String,
    title: String,
    cwd: String,
    cols: usize,
    rows: usize,
    status: &'static str,
    exit_code: Option<i32>,
    close_on_exit: bool,
    user_input_sent: bool,
    foreground: Option<ForegroundJob>,
    shared_with_gui: bool,
    created_at: i64,
}

#[derive(Serialize)]
struct PanesListBody {
    panes: Vec<PaneInfo>,
}

#[derive(Serialize)]
struct PaneCreatedBody {
    pane: PaneInfo,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CreatePaneRequest {
    cwd: Option<String>,
    cols: Option<usize>,
    rows: Option<usize>,
    pixel_width: Option<usize>,
    pixel_height: Option<usize>,
    workspace: Option<String>,
    close_on_exit: Option<bool>,
    command: Option<Vec<String>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ApiSearchMatch {
    stable_row: StableRowIndex,
    start_col: usize,
    end_col: usize,
}

#[derive(Serialize)]
struct SearchResponseBody {
    matches: Vec<ApiSearchMatch>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TreePane {
    id: String,
    title: String,
    cwd: String,
    cols: usize,
    rows: usize,
    is_active: bool,
    local: bool,
    foreground: Option<ForegroundJob>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TreeTab {
    id: String,
    title: String,
    panes: Vec<TreePane>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TreeWindow {
    id: String,
    tabs: Vec<TreeTab>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TreeWorkspace {
    name: String,
    windows: Vec<TreeWindow>,
}

#[derive(Serialize)]
struct TreeBody {
    workspaces: Vec<TreeWorkspace>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PaneInputRequest {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    ctrl: bool,
    #[serde(default)]
    shift: bool,
    #[serde(default)]
    alt: bool,
    #[serde(default)]
    submit: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ApiSemanticZone {
    start_y: i64,
    start_x: usize,
    end_y: i64,
    end_x: usize,
    semantic_type: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PaneTextBody {
    text: String,
    semantic_zones: Vec<ApiSemanticZone>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum WsServerMessage {
    #[serde(rename_all = "camelCase")]
    Frame {
        seqno: SequenceNo,
        full: bool,
        cols: usize,
        rows: usize,
        scrollback_rows: usize,
        physical_top: StableRowIndex,
        scrollback_top: StableRowIndex,
        reverse_video: bool,
        alt_screen: bool,
        mouse_mode: &'static str,
        password_input: bool,
        title: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        status: &'static str,
        exit_code: Option<i32>,
        close_on_exit: bool,
        user_input_sent: bool,
        shared_with_gui: bool,
        cursor: Option<WireCursor>,
        changed: Vec<WireRow>,
        #[serde(skip_serializing_if = "Option::is_none")]
        palette_overrides: Option<PaletteOverrides>,
    },
    #[serde(rename_all = "camelCase")]
    Lines {
        start: StableRowIndex,
        rows: Vec<WireRow>,
    },
    #[serde(rename_all = "camelCase")]
    Clipboard {
        selection: &'static str,
        text: Option<String>,
    },
    Bell,
    Shared {
        #[serde(rename = "sharedWithGui")]
        shared_with_gui: bool,
    },
    #[serde(rename_all = "camelCase")]
    Exit {
        exit_code: Option<i32>,
        close_on_exit: bool,
        user_input_sent: bool,
    },
    Error {
        message: String,
    },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum WsClientMessage {
    Ack {
        seqno: SequenceNo,
    },
    #[serde(rename_all = "camelCase")]
    GetLines {
        start: StableRowIndex,
        count: usize,
    },
    #[serde(rename_all = "camelCase")]
    Key {
        #[serde(default)]
        code: String,
        #[serde(default)]
        key: String,
        #[serde(default)]
        shift: bool,
        #[serde(default)]
        ctrl: bool,
        #[serde(default)]
        alt: bool,
        #[serde(default)]
        meta: bool,
        #[serde(default)]
        #[allow(dead_code)]
        repeat: bool,
    },
    Text {
        data: String,
    },
    Paste {
        data: String,
    },
    #[serde(rename_all = "camelCase")]
    Mouse {
        kind: String,
        #[serde(default)]
        button: Option<String>,
        col: i64,
        row: i64,
        #[serde(default)]
        shift: bool,
        #[serde(default)]
        ctrl: bool,
        #[serde(default)]
        alt: bool,
    },
    #[serde(rename_all = "camelCase")]
    Resize {
        cols: usize,
        rows: usize,
        #[serde(default)]
        pixel_width: Option<usize>,
        #[serde(default)]
        pixel_height: Option<usize>,
        #[serde(default)]
        force: bool,
    },
}

fn is_shared_with_gui(mux: &Mux) -> bool {
    !mux.iter_clients().is_empty()
}

fn pane_cwd_string(pane: &Arc<dyn Pane>) -> String {
    pane.get_current_working_dir(CachePolicy::AllowStale)
        .and_then(|url| file_url_to_local_path(&url))
        .unwrap_or_default()
}

fn build_pane_info(mux: &Mux, pane: &Arc<dyn Pane>) -> PaneInfo {
    let pane_id = pane.pane_id();
    let workspace = mux
        .resolve_pane_id(pane_id)
        .and_then(|(_, window_id, _)| {
            mux.get_window(window_id)
                .map(|w| w.get_workspace().to_string())
        })
        .unwrap_or_else(|| mux.active_workspace());
    let dims = pane.get_dimensions();
    let shared_with_gui = is_shared_with_gui(mux);

    if let Some(local) = pane.downcast_ref::<LocalPane>() {
        let exited = local.is_exited();
        PaneInfo {
            id: pane_id.to_string(),
            workspace,
            title: pane.get_title(),
            cwd: pane_cwd_string(pane),
            cols: dims.cols,
            rows: dims.viewport_rows,
            status: if exited { "exited" } else { "running" },
            exit_code: local.exit_code(),
            close_on_exit: local.close_on_exit(),
            user_input_sent: local.user_input_sent(),
            foreground: local.foreground_job(),
            shared_with_gui,
            created_at: local.created_at_ms(),
        }
    } else {
        let dead = pane.is_dead();
        PaneInfo {
            id: pane_id.to_string(),
            workspace,
            title: pane.get_title(),
            cwd: pane_cwd_string(pane),
            cols: dims.cols,
            rows: dims.viewport_rows,
            status: if dead { "exited" } else { "running" },
            exit_code: None,
            close_on_exit: true,
            user_input_sent: false,
            foreground: None,
            shared_with_gui,
            created_at: 0,
        }
    }
}

fn parse_pane_id(seg: &str) -> Option<PaneId> {
    seg.parse::<PaneId>().ok()
}

fn is_websocket_upgrade(req: &ParsedHttpRequest) -> bool {
    let upgrade_ws = req
        .headers
        .get("upgrade")
        .map(|v| v.to_ascii_lowercase().contains("websocket"))
        .unwrap_or(false);
    let conn_upgrade = req
        .headers
        .get("connection")
        .map(|v| v.to_ascii_lowercase().contains("upgrade"))
        .unwrap_or(false);
    upgrade_ws && conn_upgrade && req.headers.contains_key("sec-websocket-key")
}

fn compute_ws_accept(key: &str) -> String {
    let mut input = Vec::with_capacity(key.len() + WS_GUID.len());
    input.extend_from_slice(key.trim().as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    let digest = openssl::sha::sha1(&input);
    BASE64_STANDARD.encode(digest)
}

async fn handle_connection(stream: UnixStream) -> anyhow::Result<()> {
    let mut async_stream = smol::Async::new(stream)?;
    let req = match read_http_request(&mut async_stream).await {
        Ok(Some(r)) => r,
        Ok(None) => return Ok(()),
        Err(err) => {
            let _ = write_json_response(
                &mut async_stream,
                400,
                &ErrorBody {
                    error: format!("invalid HTTP request: {err}"),
                },
            )
            .await;
            return Ok(());
        }
    };

    let segments: Vec<&str> = req
        .path
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();

    match (req.method.as_str(), segments.as_slice()) {
        ("GET", ["v1", "health"]) => {
            write_json_response(&mut async_stream, 200, &HealthBody { ok: true }).await?;
        }
        ("GET", ["v1", "tree"]) => {
            let tree = run_on_main_thread(|| async {
                let mux = Mux::get();
                let mut workspaces = Vec::new();
                for name in mux.iter_workspaces() {
                    let mut window_ids = mux.iter_windows_in_workspace(&name);
                    window_ids.sort();
                    let mut windows = Vec::with_capacity(window_ids.len());
                    for window_id in window_ids {
                        let tabs_arc: Vec<Arc<Tab>> = match mux.get_window(window_id) {
                            Some(w) => w.iter_tabs().cloned().collect(),
                            None => continue,
                        };
                        let mut tabs = Vec::with_capacity(tabs_arc.len());
                        for tab in tabs_arc {
                            let raw_title = tab.get_title();
                            let title = if raw_title.is_empty() {
                                tab.get_active_pane()
                                    .map(|p| p.get_title())
                                    .unwrap_or_default()
                            } else {
                                raw_title
                            };
                            let panes = tab
                                .iter_panes_ignoring_zoom()
                                .into_iter()
                                .map(|pos| {
                                    let dims = pos.pane.get_dimensions();
                                    let local_pane = pos.pane.downcast_ref::<LocalPane>();
                                    let foreground = local_pane.and_then(|l| l.foreground_job());
                                    TreePane {
                                        id: pos.pane.pane_id().to_string(),
                                        title: pos.pane.get_title(),
                                        cwd: pane_cwd_string(&pos.pane),
                                        cols: dims.cols,
                                        rows: dims.viewport_rows,
                                        is_active: pos.is_active,
                                        local: local_pane.is_some(),
                                        foreground,
                                    }
                                })
                                .collect();
                            tabs.push(TreeTab {
                                id: tab.tab_id().to_string(),
                                title,
                                panes,
                            });
                        }
                        windows.push(TreeWindow {
                            id: window_id.to_string(),
                            tabs,
                        });
                    }
                    workspaces.push(TreeWorkspace { name, windows });
                }
                Ok(TreeBody { workspaces })
            })
            .await?;
            write_json_response(&mut async_stream, 200, &tree).await?;
        }
        ("GET", ["v1", "images", hash_str]) => {
            let hash_bytes = match hex_decode_32(hash_str) {
                Some(h) => h,
                None => {
                    write_json_response(
                        &mut async_stream,
                        400,
                        &ErrorBody {
                            error: "invalid image hash; expected 64-char hex".to_string(),
                        },
                    )
                    .await?;
                    return Ok(());
                }
            };
            let img = match lookup_wire_image(&hash_bytes) {
                Some(img) => img,
                None => {
                    write_json_response(
                        &mut async_stream,
                        404,
                        &ErrorBody {
                            error: format!("image {} not found", hash_str),
                        },
                    )
                    .await?;
                    return Ok(());
                }
            };
            match smol::unblock(move || img.encode_for_http()).await {
                Ok((bytes, mime)) => {
                    write_binary_response(
                        &mut async_stream,
                        200,
                        mime,
                        "Cache-Control: private, max-age=3600\r\n",
                        &bytes,
                    )
                    .await?;
                }
                Err(err) => {
                    write_json_response(
                        &mut async_stream,
                        500,
                        &ErrorBody {
                            error: format!("failed to encode image: {err}"),
                        },
                    )
                    .await?;
                }
            }
        }
        ("GET", ["v1", "panes"]) => {
            let panes = run_on_main_thread(|| async {
                let mux = Mux::get();
                let mut list: Vec<PaneInfo> = mux
                    .iter_panes()
                    .iter()
                    .map(|p| build_pane_info(&mux, p))
                    .collect();
                list.sort_by_key(|p| p.id.parse::<usize>().unwrap_or(0));
                Ok(list)
            })
            .await?;
            write_json_response(&mut async_stream, 200, &PanesListBody { panes }).await?;
        }
        ("POST", ["v1", "panes"]) => {
            let payload: CreatePaneRequest = if req.body.is_empty() {
                CreatePaneRequest::default()
            } else {
                match serde_json::from_slice(&req.body) {
                    Ok(v) => v,
                    Err(err) => {
                        write_json_response(
                            &mut async_stream,
                            400,
                            &ErrorBody {
                                error: format!("invalid JSON body: {err}"),
                            },
                        )
                        .await?;
                        return Ok(());
                    }
                }
            };

            let cols = payload.cols.unwrap_or(DEFAULT_TERMINAL_COLS);
            let rows = payload.rows.unwrap_or(DEFAULT_TERMINAL_ROWS);
            if !(MIN_TERMINAL_COLS..=MAX_TERMINAL_COLS).contains(&cols)
                || !(MIN_TERMINAL_ROWS..=MAX_TERMINAL_ROWS).contains(&rows)
            {
                write_json_response(
                    &mut async_stream,
                    400,
                    &ErrorBody {
                        error: format!(
                            "cols/rows must be in {}..={} / {}..={}",
                            MIN_TERMINAL_COLS,
                            MAX_TERMINAL_COLS,
                            MIN_TERMINAL_ROWS,
                            MAX_TERMINAL_ROWS
                        ),
                    },
                )
                .await?;
                return Ok(());
            }

            if payload.pixel_width.is_some_and(|v| v > usize::from(u16::MAX))
                || payload.pixel_height.is_some_and(|v| v > usize::from(u16::MAX))
            {
                write_json_response(
                    &mut async_stream,
                    400,
                    &ErrorBody {
                        error: format!("pixelWidth/pixelHeight must be <= {}", u16::MAX),
                    },
                )
                .await?;
                return Ok(());
            }

            let workspace = payload
                .workspace
                .filter(|w| !w.trim().is_empty())
                .unwrap_or_else(|| "agibot".to_string());
            let close_on_exit = payload.close_on_exit.unwrap_or(true);
            let cwd = payload.cwd.filter(|c| !c.trim().is_empty());
            let command_argv = payload.command;
            let pixel_width = payload.pixel_width.filter(|&v| v >= cols).unwrap_or(cols * 8);
            let pixel_height = payload
                .pixel_height
                .filter(|&v| v >= rows)
                .unwrap_or(rows * 16);

            let result = run_on_main_thread(move || async move {
                let mux = Mux::get();
                let domain = mux.default_domain();
                let size = TerminalSize {
                    rows,
                    cols,
                    pixel_width,
                    pixel_height,
                    dpi: 96,
                };

                let cmd_builder = match command_argv {
                    Some(argv) if !argv.is_empty() => {
                        let mut cb = CommandBuilder::from_argv(
                            argv.into_iter().map(std::ffi::OsString::from).collect(),
                        );
                        if let Some(ref dir) = cwd {
                            cb.cwd(dir);
                        }
                        Some(cb)
                    }
                    _ => None,
                };

                let pane = domain.spawn_pane(size, cmd_builder, cwd).await?;
                if let Some(local) = pane.downcast_ref::<LocalPane>() {
                    local.set_close_on_exit(close_on_exit);
                }

                let window_id = match mux.iter_windows_in_workspace(&workspace).into_iter().next() {
                    Some(id) => id,
                    None => *mux.new_empty_window(Some(workspace.clone()), None),
                };

                let tab = Arc::new(Tab::new(&size));
                tab.assign_pane(&pane);
                mux.add_tab_and_active_pane(&tab)?;
                mux.add_tab_to_window(&tab, window_id)?;

                Ok(build_pane_info(&mux, &pane))
            })
            .await;

            match result {
                Ok(pane) => {
                    write_json_response(&mut async_stream, 201, &PaneCreatedBody { pane }).await?;
                }
                Err(err) => {
                    write_json_response(
                        &mut async_stream,
                        500,
                        &ErrorBody {
                            error: format!("{err:#}"),
                        },
                    )
                    .await?;
                }
            }
        }
        ("DELETE", ["v1", "panes", id_str]) => {
            let pane_id = match parse_pane_id(id_str) {
                Some(id) => id,
                None => {
                    write_json_response(
                        &mut async_stream,
                        400,
                        &ErrorBody {
                            error: "invalid pane id".to_string(),
                        },
                    )
                    .await?;
                    return Ok(());
                }
            };
            let force = req
                .query
                .get("force")
                .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
                .unwrap_or(false);

            enum DeleteOutcome {
                Deleted,
                NotFound,
                Busy(ForegroundJob),
            }

            let outcome = run_on_main_thread(move || async move {
                let mux = Mux::get();
                let pane = match mux.get_pane(pane_id) {
                    Some(p) => p,
                    None => return Ok(DeleteOutcome::NotFound),
                };

                if !force {
                    if let Some(local) = pane.downcast_ref::<LocalPane>() {
                        if let Some(fg) = local.foreground_job() {
                            return Ok(DeleteOutcome::Busy(fg));
                        }
                    }
                }

                if let Some(local) = pane.downcast_ref::<LocalPane>() {
                    local.notify_gone();
                }
                pane.kill();
                if let Some((_, _, tab_id)) = mux.resolve_pane_id(pane_id) {
                    if let Some(tab) = mux.get_tab(tab_id) {
                        tab.kill_pane(pane_id);
                    }
                }
                mux.remove_pane(pane_id);
                Ok(DeleteOutcome::Deleted)
            })
            .await?;

            match outcome {
                DeleteOutcome::Deleted => {
                    write_empty_response(&mut async_stream, 204).await?;
                }
                DeleteOutcome::NotFound => {
                    write_json_response(
                        &mut async_stream,
                        404,
                        &ErrorBody {
                            error: format!("pane {} not found", pane_id),
                        },
                    )
                    .await?;
                }
                DeleteOutcome::Busy(foreground) => {
                    write_json_response(
                        &mut async_stream,
                        409,
                        &ConflictBody {
                            error: format!(
                                "pane {} has active foreground job {} (pid {})",
                                pane_id, foreground.name, foreground.pid
                            ),
                            foreground,
                        },
                    )
                    .await?;
                }
            }
        }
        ("GET", ["v1", "panes", id_str, "text"]) => {
            let pane_id = match parse_pane_id(id_str) {
                Some(id) => id,
                None => {
                    write_json_response(
                        &mut async_stream,
                        400,
                        &ErrorBody {
                            error: "invalid pane id".to_string(),
                        },
                    )
                    .await?;
                    return Ok(());
                }
            };
            let scope = req
                .query
                .get("scope")
                .map(|s| s.as_str())
                .unwrap_or("screen");
            let include_scrollback = match scope {
                "screen" => false,
                "all" => true,
                other => {
                    write_json_response(
                        &mut async_stream,
                        400,
                        &ErrorBody {
                            error: format!("invalid scope '{}'; expected 'screen' or 'all'", other),
                        },
                    )
                    .await?;
                    return Ok(());
                }
            };

            let result = run_on_main_thread(move || async move {
                let mux = Mux::get();
                let pane = match mux.get_pane(pane_id) {
                    Some(p) => p,
                    None => return Ok(None),
                };

                let dims = pane.get_dimensions();
                let start: StableRowIndex = if include_scrollback {
                    dims.scrollback_top
                } else {
                    dims.physical_top
                };
                let end: StableRowIndex = dims.physical_top + dims.viewport_rows as StableRowIndex;

                let logical_lines = pane.get_logical_lines(start..end);
                let mut text_lines: Vec<String> = logical_lines
                    .into_iter()
                    .map(|ll| ll.logical.as_str().trim_end().to_string())
                    .collect();
                while text_lines.last().map(|l| l.is_empty()).unwrap_or(false) {
                    text_lines.pop();
                }
                let text = text_lines.join("\n");

                let zones = pane
                    .get_semantic_zones()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|z| ApiSemanticZone {
                        start_y: z.start_y as i64,
                        start_x: z.start_x,
                        end_y: z.end_y as i64,
                        end_x: z.end_x,
                        semantic_type: match z.semantic_type {
                            SemanticType::Output => "output",
                            SemanticType::Input => "input",
                            SemanticType::Prompt => "prompt",
                        },
                    })
                    .collect();

                Ok(Some(PaneTextBody {
                    text,
                    semantic_zones: zones,
                }))
            })
            .await?;

            match result {
                Some(body) => {
                    write_json_response(&mut async_stream, 200, &body).await?;
                }
                None => {
                    write_json_response(
                        &mut async_stream,
                        404,
                        &ErrorBody {
                            error: format!("pane {} not found", pane_id),
                        },
                    )
                    .await?;
                }
            }
        }
        ("GET", ["v1", "panes", id_str, "search"]) => {
            let pane_id = match parse_pane_id(id_str) {
                Some(id) => id,
                None => {
                    write_json_response(
                        &mut async_stream,
                        400,
                        &ErrorBody {
                            error: "invalid pane id".to_string(),
                        },
                    )
                    .await?;
                    return Ok(());
                }
            };
            let q = match req.query.get("q").filter(|s| !s.is_empty()) {
                Some(q) => q.clone(),
                None => {
                    write_json_response(
                        &mut async_stream,
                        400,
                        &ErrorBody {
                            error: "missing required non-empty query parameter 'q'".to_string(),
                        },
                    )
                    .await?;
                    return Ok(());
                }
            };
            let parse_bool_param = |name: &str| -> Result<bool, String> {
                match req.query.get(name).map(|s| s.as_str()) {
                    None => Ok(false),
                    Some(v) if v.eq_ignore_ascii_case("true") || v == "1" => Ok(true),
                    Some(v) if v.eq_ignore_ascii_case("false") || v == "0" => Ok(false),
                    Some(other) => Err(format!(
                        "invalid '{}' value '{}'; expected 'true' or 'false'",
                        name, other
                    )),
                }
            };
            let is_regex = match parse_bool_param("regex") {
                Ok(v) => v,
                Err(msg) => {
                    write_json_response(&mut async_stream, 400, &ErrorBody { error: msg }).await?;
                    return Ok(());
                }
            };
            let case_sensitive = match parse_bool_param("case") {
                Ok(v) => v,
                Err(msg) => {
                    write_json_response(&mut async_stream, 400, &ErrorBody { error: msg }).await?;
                    return Ok(());
                }
            };
            let limit: usize = match req.query.get("limit") {
                None => DEFAULT_SEARCH_LIMIT,
                Some(raw) => match raw.parse::<usize>() {
                    Ok(n) => n.min(MAX_SEARCH_LIMIT),
                    Err(_) => {
                        write_json_response(
                            &mut async_stream,
                            400,
                            &ErrorBody {
                                error: format!("invalid 'limit' value '{}'", raw),
                            },
                        )
                        .await?;
                        return Ok(());
                    }
                },
            };

            let pattern = if is_regex {
                if case_sensitive {
                    Pattern::Regex(q)
                } else {
                    Pattern::Regex(format!("(?i){}", q))
                }
            } else if case_sensitive {
                Pattern::CaseSensitiveString(q)
            } else {
                Pattern::CaseInSensitiveString(q)
            };

            enum SearchOutcome {
                NotFound,
                BadPattern(String),
                Ok(Vec<ApiSearchMatch>),
            }

            let outcome = run_on_main_thread(move || async move {
                let mux = Mux::get();
                let pane = match mux.get_pane(pane_id) {
                    Some(p) => p,
                    None => return Ok(SearchOutcome::NotFound),
                };
                if limit == 0 {
                    return Ok(SearchOutcome::Ok(Vec::new()));
                }
                let dims = pane.get_dimensions();
                let start = dims.scrollback_top;
                let end = dims.physical_top + dims.viewport_rows as StableRowIndex;
                let results = match pane.search(pattern, start..end, None).await {
                    Ok(r) => r,
                    Err(err) => return Ok(SearchOutcome::BadPattern(err.to_string())),
                };
                let mut matches = Vec::with_capacity(results.len().min(limit));
                'outer: for m in results {
                    if m.start_y == m.end_y {
                        if matches.len() >= limit {
                            break;
                        }
                        matches.push(ApiSearchMatch {
                            stable_row: m.start_y,
                            start_col: m.start_x,
                            end_col: m.end_x,
                        });
                    } else {
                        for row in m.start_y..=m.end_y {
                            let start_col = if row == m.start_y { m.start_x } else { 0 };
                            let end_col = if row == m.end_y { m.end_x } else { dims.cols };
                            if end_col > start_col {
                                if matches.len() >= limit {
                                    break 'outer;
                                }
                                matches.push(ApiSearchMatch {
                                    stable_row: row,
                                    start_col,
                                    end_col,
                                });
                            }
                        }
                    }
                }
                Ok(SearchOutcome::Ok(matches))
            })
            .await?;

            match outcome {
                SearchOutcome::Ok(matches) => {
                    write_json_response(
                        &mut async_stream,
                        200,
                        &SearchResponseBody { matches },
                    )
                    .await?;
                }
                SearchOutcome::NotFound => {
                    write_json_response(
                        &mut async_stream,
                        404,
                        &ErrorBody {
                            error: format!("pane {} not found", pane_id),
                        },
                    )
                    .await?;
                }
                SearchOutcome::BadPattern(err) => {
                    write_json_response(
                        &mut async_stream,
                        400,
                        &ErrorBody {
                            error: format!("invalid search pattern: {err}"),
                        },
                    )
                    .await?;
                }
            }
        }
        ("POST", ["v1", "panes", id_str, "input"]) => {
            let pane_id = match parse_pane_id(id_str) {
                Some(id) => id,
                None => {
                    write_json_response(
                        &mut async_stream,
                        400,
                        &ErrorBody {
                            error: "invalid pane id".to_string(),
                        },
                    )
                    .await?;
                    return Ok(());
                }
            };
            let payload: PaneInputRequest = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(err) => {
                    write_json_response(
                        &mut async_stream,
                        400,
                        &ErrorBody {
                            error: format!("invalid JSON body: {err}"),
                        },
                    )
                    .await?;
                    return Ok(());
                }
            };

            let text = payload.text.filter(|s| !s.is_empty());
            let key = payload.key.filter(|s| !s.is_empty());
            if text.is_none() && key.is_none() {
                write_json_response(
                    &mut async_stream,
                    400,
                    &ErrorBody {
                        error: "either non-empty 'text' or 'key' is required".to_string(),
                    },
                )
                .await?;
                return Ok(());
            }

            let mapped_key = match key {
                Some(ref k) => match map_dom_key(k, k, payload.shift, payload.ctrl, payload.alt, false) {
                    Some(pair) => Some(pair),
                    None => {
                        write_json_response(
                            &mut async_stream,
                            400,
                            &ErrorBody {
                                error: format!("unsupported key '{}'", k),
                            },
                        )
                        .await?;
                        return Ok(());
                    }
                },
                None => None,
            };
            let submit = payload.submit;

            let pane = run_on_main_thread(move || async move {
                let mux = Mux::get();
                Ok(mux.get_pane(pane_id))
            })
            .await?;

            let pane = match pane {
                Some(p) => p,
                None => {
                    write_json_response(
                        &mut async_stream,
                        404,
                        &ErrorBody {
                            error: format!("pane {} not found", pane_id),
                        },
                    )
                    .await?;
                    return Ok(());
                }
            };

            let send_res: anyhow::Result<()> = if pane.downcast_ref::<LocalPane>().is_some() {
                let pane = Arc::clone(&pane);
                smol::unblock(move || {
                    let local = pane
                        .downcast_ref::<LocalPane>()
                        .expect("verified LocalPane");
                    if let Some(mut buf) = text {
                        if submit {
                            buf.push('\r');
                        }
                        local.write_user_input(buf.as_bytes())?;
                    }
                    if let Some((kc, mods)) = mapped_key {
                        local.mark_user_input_sent();
                        pane.key_down(kc, mods)?;
                    }
                    Ok(())
                })
                .await
            } else {
                // Non-LocalPane implementations (e.g. ClientPane) invoke
                // `promise::spawn::spawn` internally and must run on the main thread.
                run_on_main_thread(move || async move {
                    if let Some(mut buf) = text {
                        if submit {
                            buf.push('\r');
                        }
                        let mut writer = pane.writer();
                        std::io::Write::write_all(&mut *writer, buf.as_bytes())?;
                        std::io::Write::flush(&mut *writer)?;
                    }
                    if let Some((kc, mods)) = mapped_key {
                        pane.key_down(kc, mods)?;
                    }
                    Ok(())
                })
                .await
            };

            match send_res {
                Ok(()) => {
                    write_json_response(&mut async_stream, 200, &HealthBody { ok: true }).await?;
                }
                Err(err) => {
                    write_json_response(
                        &mut async_stream,
                        500,
                        &ErrorBody {
                            error: format!("input failed: {err}"),
                        },
                    )
                    .await?;
                }
            }
        }
        ("GET", ["v1", "panes", id_str, "ws"]) => {
            let pane_id = match parse_pane_id(id_str) {
                Some(id) => id,
                None => {
                    write_json_response(
                        &mut async_stream,
                        400,
                        &ErrorBody {
                            error: "invalid pane id".to_string(),
                        },
                    )
                    .await?;
                    return Ok(());
                }
            };
            if !is_websocket_upgrade(&req) {
                write_json_response(
                    &mut async_stream,
                    400,
                    &ErrorBody {
                        error: "expected WebSocket upgrade request".to_string(),
                    },
                )
                .await?;
                return Ok(());
            }

            let pane = run_on_main_thread(move || async move {
                let mux = Mux::get();
                Ok(mux.get_pane(pane_id))
            })
            .await?;

            let pane = match pane {
                Some(p) => p,
                None => {
                    write_json_response(
                        &mut async_stream,
                        404,
                        &ErrorBody {
                            error: format!("pane {} not found", pane_id),
                        },
                    )
                    .await?;
                    return Ok(());
                }
            };

            if pane.downcast_ref::<LocalPane>().is_none() {
                write_json_response(
                    &mut async_stream,
                    400,
                    &ErrorBody {
                        error: format!("pane {} is not a local PTY pane", pane_id),
                    },
                )
                .await?;
                return Ok(());
            }

            let ws_key = req
                .headers
                .get("sec-websocket-key")
                .cloned()
                .unwrap_or_default();
            let accept = compute_ws_accept(&ws_key);
            let handshake = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                accept
            );
            async_stream.write_all(handshake.as_bytes()).await?;
            async_stream.flush().await?;

            handle_pane_websocket(async_stream, req.leftover, pane_id, pane).await?;
        }
        _ => {
            write_json_response(
                &mut async_stream,
                404,
                &ErrorBody {
                    error: format!("not found: {} {}", req.method, req.path),
                },
            )
            .await?;
        }
    }

    Ok(())
}

fn map_named_key(key: &str) -> Option<KeyCode> {
    match key {
        "Enter" => Some(KeyCode::Enter),
        "Backspace" => Some(KeyCode::Backspace),
        "Tab" => Some(KeyCode::Tab),
        "Escape" | "Esc" => Some(KeyCode::Escape),
        "ArrowUp" | "Up" => Some(KeyCode::UpArrow),
        "ArrowDown" | "Down" => Some(KeyCode::DownArrow),
        "ArrowLeft" | "Left" => Some(KeyCode::LeftArrow),
        "ArrowRight" | "Right" => Some(KeyCode::RightArrow),
        "Home" => Some(KeyCode::Home),
        "End" => Some(KeyCode::End),
        "PageUp" => Some(KeyCode::PageUp),
        "PageDown" => Some(KeyCode::PageDown),
        "Insert" => Some(KeyCode::Insert),
        "Delete" | "Del" => Some(KeyCode::Delete),
        _ => {
            if let Some(rest) = key.strip_prefix('F') {
                if let Ok(n) = rest.parse::<u8>() {
                    if (1..=24).contains(&n) {
                        return Some(KeyCode::Function(n));
                    }
                }
            }
            None
        }
    }
}

fn map_dom_code(code: &str, shift: bool) -> Option<KeyCode> {
    if let Some(kc) = map_named_key(code) {
        return Some(kc);
    }
    match code {
        "NumpadEnter" => Some(KeyCode::Enter),
        "Space" => Some(KeyCode::Char(' ')),
        "BracketLeft" => Some(KeyCode::Char(if shift { '{' } else { '[' })),
        "BracketRight" => Some(KeyCode::Char(if shift { '}' } else { ']' })),
        "Backslash" => Some(KeyCode::Char(if shift { '|' } else { '\\' })),
        "Semicolon" => Some(KeyCode::Char(if shift { ':' } else { ';' })),
        "Quote" => Some(KeyCode::Char(if shift { '"' } else { '\'' })),
        "Comma" => Some(KeyCode::Char(if shift { '<' } else { ',' })),
        "Period" => Some(KeyCode::Char(if shift { '>' } else { '.' })),
        "Slash" => Some(KeyCode::Char(if shift { '?' } else { '/' })),
        "Backquote" => Some(KeyCode::Char(if shift { '~' } else { '`' })),
        "Minus" => Some(KeyCode::Char(if shift { '_' } else { '-' })),
        "Equal" => Some(KeyCode::Char(if shift { '+' } else { '=' })),
        _ => {
            if let Some(rest) = code.strip_prefix("Key") {
                if rest.len() == 1 {
                    let b = rest.as_bytes()[0];
                    if b.is_ascii_uppercase() {
                        let ch = if shift {
                            b as char
                        } else {
                            (b as char).to_ascii_lowercase()
                        };
                        return Some(KeyCode::Char(ch));
                    }
                }
            } else if let Some(rest) = code.strip_prefix("Digit") {
                if rest.len() == 1 && rest.as_bytes()[0].is_ascii_digit() {
                    return Some(KeyCode::Char(rest.as_bytes()[0] as char));
                }
            }
            None
        }
    }
}

fn map_dom_key(
    code: &str,
    key: &str,
    shift: bool,
    ctrl: bool,
    alt: bool,
    meta: bool,
) -> Option<(KeyCode, KeyModifiers)> {
    match key {
        "Shift" | "Control" | "Alt" | "Meta" | "CapsLock" | "NumLock" | "ScrollLock"
        | "AltGraph" | "OS" | "Super" | "Hyper" | "Dead" | "Process" | "Compose" => {
            return None;
        }
        _ => {}
    }

    let mut mods = KeyModifiers::NONE;
    if shift {
        mods |= KeyModifiers::SHIFT;
    }
    if ctrl {
        mods |= KeyModifiers::CTRL;
    }
    if alt {
        mods |= KeyModifiers::ALT;
    }
    if meta {
        mods |= KeyModifiers::SUPER;
    }

    if let Some(kc) = map_named_key(key) {
        return Some((kc, mods));
    }

    let mut chars = key.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        if ctrl {
            if ch.is_ascii() {
                if !shift && ch.is_ascii_uppercase() {
                    return Some((KeyCode::Char(ch.to_ascii_lowercase()), mods));
                }
                if ch.is_ascii_punctuation() && shift {
                    return Some((KeyCode::Char(ch), mods & !KeyModifiers::SHIFT));
                }
                return Some((KeyCode::Char(ch), mods));
            }
            if let Some(kc) = map_dom_code(code, shift) {
                return Some((kc, mods));
            }
        }
        if !ctrl && !alt && !meta && shift && ch != ' ' {
            mods &= !KeyModifiers::SHIFT;
        }
        return Some((KeyCode::Char(ch), mods));
    }

    let kc = map_dom_code(code, shift)?;
    if !ctrl && !alt && !meta && shift {
        if let KeyCode::Char(ch) = kc {
            if ch != ' ' {
                mods &= !KeyModifiers::SHIFT;
            }
        }
    }
    Some((kc, mods))
}

fn map_mouse_event(
    kind: &str,
    button: Option<&str>,
    col: i64,
    row: i64,
    shift: bool,
    ctrl: bool,
    alt: bool,
    cols: usize,
    rows: usize,
) -> Option<(MouseEvent, bool)> {
    let mut modifiers = KeyModifiers::NONE;
    if shift {
        modifiers |= KeyModifiers::SHIFT;
    }
    if ctrl {
        modifiers |= KeyModifiers::CTRL;
    }
    if alt {
        modifiers |= KeyModifiers::ALT;
    }

    let x = col.clamp(0, cols.saturating_sub(1) as i64) as usize;
    let y = row.clamp(0, rows.saturating_sub(1) as i64);

    let (ev_kind, ev_button, marks_input) = match kind {
        "wheel" => {
            let b = match button {
                Some("wheelUp") => MouseButton::WheelUp(1),
                Some("wheelDown") => MouseButton::WheelDown(1),
                Some("wheelLeft") => MouseButton::WheelLeft(1),
                Some("wheelRight") => MouseButton::WheelRight(1),
                _ => return None,
            };
            (MouseEventKind::Press, b, true)
        }
        "press" => {
            let b = match button {
                Some("left") => MouseButton::Left,
                Some("middle") => MouseButton::Middle,
                Some("right") => MouseButton::Right,
                _ => return None,
            };
            (MouseEventKind::Press, b, true)
        }
        "release" => {
            let b = match button {
                Some("left") => MouseButton::Left,
                Some("middle") => MouseButton::Middle,
                Some("right") => MouseButton::Right,
                _ => MouseButton::None,
            };
            (MouseEventKind::Release, b, false)
        }
        "move" => {
            let b = match button {
                Some("left") => MouseButton::Left,
                Some("middle") => MouseButton::Middle,
                Some("right") => MouseButton::Right,
                _ => MouseButton::None,
            };
            (MouseEventKind::Move, b, false)
        }
        _ => return None,
    };

    Some((
        MouseEvent {
            kind: ev_kind,
            x,
            y,
            x_pixel_offset: 0,
            y_pixel_offset: 0,
            button: ev_button,
            modifiers,
        },
        marks_input,
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SentFrameState {
    seqno: SequenceNo,
    viewport: ViewportSignature,
    scrollback_rows: usize,
    physical_top: StableRowIndex,
    scrollback_top: StableRowIndex,
    mouse_mode: &'static str,
    password_input: bool,
    title: String,
    cwd: Option<String>,
    exited: bool,
    exit_code: Option<i32>,
    close_on_exit: bool,
    user_input_sent: bool,
    shared_with_gui: bool,
    cursor: Option<WireCursor>,
    palette_overrides: Option<PaletteOverrides>,
}

impl SentFrameState {
    fn from_delta(delta: &PaneRenderDelta, shared_with_gui: bool) -> Self {
        Self {
            seqno: delta.seqno,
            viewport: delta.viewport_signature(),
            scrollback_rows: delta.scrollback_rows,
            physical_top: delta.physical_top,
            scrollback_top: delta.scrollback_top,
            mouse_mode: delta.mouse_mode,
            password_input: delta.password_input,
            title: delta.title.clone(),
            cwd: delta.cwd.clone(),
            exited: delta.exited,
            exit_code: delta.exit_code,
            close_on_exit: delta.close_on_exit,
            user_input_sent: delta.user_input_sent,
            shared_with_gui,
            cursor: delta.cursor.clone(),
            palette_overrides: delta.palette_overrides.clone(),
        }
    }
}

fn delta_to_ws_frame(delta: PaneRenderDelta, shared_with_gui: bool) -> WsServerMessage {
    WsServerMessage::Frame {
        seqno: delta.seqno,
        full: delta.full,
        cols: delta.cols,
        rows: delta.rows,
        scrollback_rows: delta.scrollback_rows,
        physical_top: delta.physical_top,
        scrollback_top: delta.scrollback_top,
        reverse_video: delta.reverse_video,
        alt_screen: delta.alt_screen,
        mouse_mode: delta.mouse_mode,
        password_input: delta.password_input,
        title: delta.title,
        cwd: delta.cwd,
        status: if delta.exited { "exited" } else { "running" },
        exit_code: delta.exit_code,
        close_on_exit: delta.close_on_exit,
        user_input_sent: delta.user_input_sent,
        shared_with_gui,
        cursor: delta.cursor,
        changed: delta.changed_lines,
        palette_overrides: delta.palette_overrides,
    }
}

async fn send_ws_json<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &WsServerMessage,
) -> anyhow::Result<()> {
    let json = serde_json::to_string(msg)?;
    write_ws_frame(writer, WS_OPCODE_TEXT, json.as_bytes()).await
}

async fn handle_pane_websocket(
    stream: smol::Async<UnixStream>,
    leftover: Vec<u8>,
    pane_id: PaneId,
    pane: Arc<dyn Pane>,
) -> anyhow::Result<()> {
    let local = pane
        .downcast_ref::<LocalPane>()
        .ok_or_else(|| anyhow!("pane {} is not a LocalPane", pane_id))?;

    // Subscribe to viewer lifecycle and Mux notifications BEFORE capturing the
    // initial full frame so no output, clipboard, or exit event is ever missed.
    let viewer_sub = local.subscribe_api_viewer();
    let (dirty_tx, dirty_rx) = smol::channel::bounded::<()>(1);
    let (clients_tx, clients_rx) = smol::channel::bounded::<()>(1);
    let (clipboard_tx, clipboard_rx) =
        smol::channel::bounded::<(ClipboardSelection, Option<String>)>(16);
    let (bell_tx, bell_rx) = smol::channel::bounded::<()>(16);

    let shared_with_gui = run_on_main_thread(move || async move {
        let mux = Mux::get();
        let initial_shared = is_shared_with_gui(&mux);
        mux.subscribe(move |notif| {
            if dirty_tx.is_closed() {
                return false;
            }
            match notif {
                MuxNotification::PaneOutput(id) if id == pane_id => {
                    let _ = dirty_tx.try_send(());
                }
                MuxNotification::Alert {
                    pane_id: id,
                    alert: Alert::Bell,
                } if id == pane_id => {
                    let _ = bell_tx.try_send(());
                }
                MuxNotification::Alert {
                    pane_id: id,
                    alert:
                        Alert::WindowTitleChanged(_)
                        | Alert::TabTitleChanged(_)
                        | Alert::PaletteChanged
                        | Alert::CurrentWorkingDirectoryChanged,
                } if id == pane_id => {
                    let _ = dirty_tx.try_send(());
                }
                MuxNotification::AssignClipboard {
                    pane_id: id,
                    selection,
                    clipboard,
                } if id == pane_id => {
                    let _ = clipboard_tx.try_send((selection, clipboard));
                }
                MuxNotification::ClientsChanged => {
                    let _ = clients_tx.try_send(());
                }
                _ => {}
            }
            !dirty_tx.is_closed()
        });
        Ok(initial_shared)
    })
    .await
    .unwrap_or(false);

    let (read_half, mut write_half) = stream.split();

    // Send initial full frame immediately.
    let initial_delta = local.render_delta(None, true);
    let initial_state = SentFrameState::from_delta(&initial_delta, shared_with_gui);
    let initial_seqno = initial_delta.seqno;
    let initial_physical_top = initial_delta.physical_top;
    let initial_scrollback_top = initial_delta.scrollback_top;

    send_ws_json(
        &mut write_half,
        &delta_to_ws_frame(initial_delta, shared_with_gui),
    )
    .await?;

    // Prefetch up to 64 scrollback rows immediately above the viewport if available.
    let scrollback_avail = (initial_physical_top - initial_scrollback_top).max(0) as usize;
    if scrollback_avail > 0 {
        let count = scrollback_avail.min(INITIAL_SCROLLBACK_PREFETCH_ROWS);
        let start = initial_physical_top - count as StableRowIndex;
        let rows = local.get_lines_range(start, count);
        if !rows.is_empty() {
            let actual_start = rows[0].stable_row();
            send_ws_json(
                &mut write_half,
                &WsServerMessage::Lines {
                    start: actual_start,
                    rows,
                },
            )
            .await?;
        }
    }

    // Dedicated async reader task prevents mid-frame cancellation inside select!.
    let (client_tx, client_rx) = smol::channel::bounded::<WsMessage>(64);
    let _reader_task = smol::spawn(async move {
        let mut reader = WsFrameReader::new(read_half, leftover);
        while let Ok(Some(msg)) = reader.read_message().await {
            let is_close = matches!(msg, WsMessage::Close(_));
            if client_tx.send(msg).await.is_err() {
                break;
            }
            if is_close {
                break;
            }
        }
    });

    enum ResizeOutcome {
        RejectedShared,
        RefusedSplit,
        Resized { forced_while_shared: bool },
        Gone,
    }

    let mut last_state = initial_state;
    let mut in_flight: VecDeque<SequenceNo> = VecDeque::with_capacity(MAX_IN_FLIGHT_FRAMES + 2);
    in_flight.push_back(initial_seqno);
    let mut last_shared = shared_with_gui;
    let mut used_forced_fit = false;

    let loop_res: anyhow::Result<()> = async {
        loop {
            let dirty_fut = if in_flight.len() < MAX_IN_FLIGHT_FRAMES {
                dirty_rx.recv().left_future()
            } else {
                futures::future::pending().right_future()
            }
            .fuse();
            let mut dirty_fut = std::pin::pin!(dirty_fut);
            futures::select! {
                client_msg = client_rx.recv().fuse() => {
                    match client_msg {
                        Ok(WsMessage::Text(text)) => {
                            let parsed = match serde_json::from_str::<WsClientMessage>(&text) {
                                Ok(v) => v,
                                Err(err) => {
                                    let _ = send_ws_json(
                                        &mut write_half,
                                        &WsServerMessage::Error {
                                            message: format!("invalid message: {err}"),
                                        },
                                    )
                                    .await;
                                    continue;
                                }
                            };
                            match parsed {
                                WsClientMessage::Ack { seqno } => {
                                    while in_flight.front().is_some_and(|&s| s <= seqno) {
                                        in_flight.pop_front();
                                    }
                                }
                                WsClientMessage::GetLines { start, count } => {
                                    let clamped = count.min(MAX_GET_LINES_COUNT);
                                    let rows = local.get_lines_range(start, clamped);
                                    let actual_start =
                                        rows.first().map(|r| r.stable_row()).unwrap_or(start);
                                    send_ws_json(
                                        &mut write_half,
                                        &WsServerMessage::Lines {
                                            start: actual_start,
                                            rows,
                                        },
                                    )
                                    .await?;
                                }
                                WsClientMessage::Key {
                                    code,
                                    key,
                                    shift,
                                    ctrl,
                                    alt,
                                    meta,
                                    ..
                                } => {
                                    if let Some((kc, mods)) = map_dom_key(&code, &key, shift, ctrl, alt, meta) {
                                        local.mark_user_input_sent();
                                        let p = Arc::clone(&pane);
                                        if let Err(err) = smol::unblock(move || p.key_down(kc, mods)).await {
                                            let _ = send_ws_json(
                                                &mut write_half,
                                                &WsServerMessage::Error {
                                                    message: format!("key_down failed: {err}"),
                                                },
                                            )
                                            .await;
                                        }
                                    }
                                }
                                WsClientMessage::Text { data } => {
                                    if !data.is_empty() {
                                        let p = Arc::clone(&pane);
                                        let res = smol::unblock(move || {
                                            p.downcast_ref::<LocalPane>()
                                                .expect("verified LocalPane")
                                                .write_user_input(data.as_bytes())
                                        })
                                        .await;
                                        if let Err(err) = res {
                                            let _ = send_ws_json(
                                                &mut write_half,
                                                &WsServerMessage::Error {
                                                    message: format!("write failed: {err}"),
                                                },
                                            )
                                            .await;
                                        }
                                    }
                                }
                                WsClientMessage::Paste { data } => {
                                    if !data.is_empty() {
                                        local.mark_user_input_sent();
                                        let p = Arc::clone(&pane);
                                        if let Err(err) = smol::unblock(move || p.send_paste(&data)).await {
                                            let _ = send_ws_json(
                                                &mut write_half,
                                                &WsServerMessage::Error {
                                                    message: format!("paste failed: {err}"),
                                                },
                                            )
                                            .await;
                                        }
                                    }
                                }
                                WsClientMessage::Mouse {
                                    kind,
                                    button,
                                    col,
                                    row,
                                    shift,
                                    ctrl,
                                    alt,
                                } => {
                                    let dims = pane.get_dimensions();
                                    if let Some((ev, marks_input)) = map_mouse_event(
                                        &kind,
                                        button.as_deref(),
                                        col,
                                        row,
                                        shift,
                                        ctrl,
                                        alt,
                                        dims.cols,
                                        dims.viewport_rows,
                                    ) {
                                        if marks_input {
                                            local.mark_user_input_sent();
                                        }
                                        let p = Arc::clone(&pane);
                                        if let Err(err) = smol::unblock(move || p.mouse_event(ev)).await {
                                            let _ = send_ws_json(
                                                &mut write_half,
                                                &WsServerMessage::Error {
                                                    message: format!("mouse_event failed: {err}"),
                                                },
                                            )
                                            .await;
                                        }
                                    }
                                }
                                WsClientMessage::Resize {
                                    cols,
                                    rows,
                                    pixel_width,
                                    pixel_height,
                                    force,
                                } => {
                                    if !(MIN_TERMINAL_COLS..=MAX_TERMINAL_COLS).contains(&cols)
                                        || !(MIN_TERMINAL_ROWS..=MAX_TERMINAL_ROWS).contains(&rows)
                                        || pixel_width.is_some_and(|v| v > usize::from(u16::MAX))
                                        || pixel_height.is_some_and(|v| v > usize::from(u16::MAX))
                                    {
                                        continue;
                                    }
                                    let already_forced = used_forced_fit;
                                    let resize_res = run_on_main_thread(move || async move {
                                        let mux = Mux::get();
                                        let shared = is_shared_with_gui(&mux);
                                        let pane = match mux.get_pane(pane_id) {
                                            Some(p) => p,
                                            None => return Ok(ResizeOutcome::Gone),
                                        };
                                        let dims = pane.get_dimensions();
                                        if shared && !force {
                                            return Ok(ResizeOutcome::RejectedShared);
                                        }
                                        let tab = mux
                                            .resolve_pane_id(pane_id)
                                            .and_then(|(_, _, tab_id)| mux.get_tab(tab_id));
                                        if shared && force {
                                            if let Some(ref tab) = tab {
                                                if tab.iter_panes_ignoring_zoom().len() > 1 {
                                                    return Ok(ResizeOutcome::RefusedSplit);
                                                }
                                            }
                                        }
                                        let prev_size = TerminalSize {
                                            rows: dims.viewport_rows,
                                            cols: dims.cols,
                                            pixel_width: dims.pixel_width,
                                            pixel_height: dims.pixel_height,
                                            dpi: dims.dpi,
                                        };
                                        let new_size = TerminalSize {
                                            rows,
                                            cols,
                                            pixel_width: pixel_width.unwrap_or(dims.pixel_width),
                                            pixel_height: pixel_height.unwrap_or(dims.pixel_height),
                                            dpi: dims.dpi,
                                        };
                                        pane.resize(new_size)?;
                                        if shared && force {
                                            if let Some(local) = pane.downcast_ref::<LocalPane>() {
                                                local.stash_gui_size_once(prev_size);
                                                if !already_forced {
                                                    local.add_forced_fit_viewer();
                                                }
                                            }
                                        }
                                        if let Some(tab) = tab {
                                            tab.rebuild_splits_sizes_from_contained_panes();
                                        }
                                        Ok(ResizeOutcome::Resized {
                                            forced_while_shared: shared && force,
                                        })
                                    })
                                    .await;

                                    match resize_res {
                                        Ok(ResizeOutcome::RejectedShared)
                                        | Ok(ResizeOutcome::RefusedSplit) => {
                                            last_shared = true;
                                            send_ws_json(
                                                &mut write_half,
                                                &WsServerMessage::Shared {
                                                    shared_with_gui: true,
                                                },
                                            )
                                            .await?;
                                            let delta = local.render_delta_checked(
                                                Some(last_state.seqno),
                                                Some(last_state.viewport),
                                                true,
                                            );
                                            let next_state =
                                                SentFrameState::from_delta(&delta, last_shared);
                                            let seq = delta.seqno;
                                            send_ws_json(
                                                &mut write_half,
                                                &delta_to_ws_frame(delta, last_shared),
                                            )
                                            .await?;
                                            last_state = next_state;
                                            in_flight.push_back(seq);
                                        }
                                        Ok(ResizeOutcome::Resized {
                                            forced_while_shared,
                                        }) => {
                                            if forced_while_shared {
                                                used_forced_fit = true;
                                            }
                                            let delta = local.render_delta_checked(
                                                Some(last_state.seqno),
                                                Some(last_state.viewport),
                                                false,
                                            );
                                            let next_state =
                                                SentFrameState::from_delta(&delta, last_shared);
                                            if delta.full
                                                || !delta.changed_lines.is_empty()
                                                || next_state != last_state
                                            {
                                                let seq = delta.seqno;
                                                send_ws_json(
                                                    &mut write_half,
                                                    &delta_to_ws_frame(delta, last_shared),
                                                )
                                                .await?;
                                                last_state = next_state;
                                                in_flight.push_back(seq);
                                            }
                                        }
                                        Ok(ResizeOutcome::Gone) | Err(_) => {}
                                    }
                                }
                            }
                        }
                        Ok(WsMessage::Binary(_)) => {
                            let _ = send_ws_json(
                                &mut write_half,
                                &WsServerMessage::Error {
                                    message: "binary WebSocket frames are not supported; send JSON text/key/paste messages".to_string(),
                                },
                            )
                            .await;
                        }
                        Ok(WsMessage::Ping(payload)) => {
                            write_ws_frame(&mut write_half, WS_OPCODE_PONG, &payload).await?;
                        }
                        Ok(WsMessage::Pong(_)) => {}
                        Ok(WsMessage::Close(payload)) => {
                            let _ = write_ws_frame(&mut write_half, WS_OPCODE_CLOSE, &payload).await;
                            break;
                        }
                        Err(_) => {
                            break;
                        }
                    }
                }
                dirty_ev = dirty_fut => {
                    if dirty_ev.is_err() {
                        break;
                    }
                    let delta = local.render_delta_checked(
                        Some(last_state.seqno),
                        Some(last_state.viewport),
                        false,
                    );
                    let next_state = SentFrameState::from_delta(&delta, last_shared);
                    if delta.full || !delta.changed_lines.is_empty() || next_state != last_state {
                        let seq = delta.seqno;
                        send_ws_json(
                            &mut write_half,
                            &delta_to_ws_frame(delta, last_shared),
                        )
                        .await?;
                        last_state = next_state;
                        in_flight.push_back(seq);
                    }
                }
                clip_ev = clipboard_rx.recv().fuse() => {
                    match clip_ev {
                        Ok((selection, text)) => {
                            let sel_str = match selection {
                                ClipboardSelection::Clipboard => "clipboard",
                                ClipboardSelection::PrimarySelection => "primary",
                            };
                            send_ws_json(
                                &mut write_half,
                                &WsServerMessage::Clipboard {
                                    selection: sel_str,
                                    text,
                                },
                            )
                            .await?;
                        }
                        Err(_) => break,
                    }
                }
                bell_ev = bell_rx.recv().fuse() => {
                    match bell_ev {
                        Ok(()) => {
                            send_ws_json(&mut write_half, &WsServerMessage::Bell).await?;
                        }
                        Err(_) => break,
                    }
                }
                clients_ev = clients_rx.recv().fuse() => {
                    if clients_ev.is_err() {
                        break;
                    }
                    let prev_shared = last_shared;
                    if let Ok(now_shared) = run_on_main_thread(move || async move {
                        let mux = Mux::get();
                        let shared = is_shared_with_gui(&mux);
                        if prev_shared && !shared {
                            if let Some(pane) = mux.get_pane(pane_id) {
                                if let Some(local) = pane.downcast_ref::<LocalPane>() {
                                    local.clear_saved_gui_size();
                                }
                            }
                        }
                        Ok(shared)
                    })
                    .await
                    {
                        if now_shared != last_shared {
                            last_shared = now_shared;
                            last_state.shared_with_gui = now_shared;
                            send_ws_json(
                                &mut write_half,
                                &WsServerMessage::Shared {
                                    shared_with_gui: now_shared,
                                },
                            )
                            .await?;
                        }
                    }
                }
                viewer_ev = viewer_sub.recv().fuse() => {
                    match viewer_ev {
                        Some(ApiViewerEvent::Exit {
                            exit_code,
                            close_on_exit,
                            user_input_sent,
                        }) => {
                            // Always flush a final dirty frame before sending exit.
                            let _ = dirty_rx.try_recv();
                            let delta = local.render_delta_checked(
                                Some(last_state.seqno),
                                Some(last_state.viewport),
                                false,
                            );
                            let next_state = SentFrameState::from_delta(&delta, last_shared);
                            if delta.full
                                || !delta.changed_lines.is_empty()
                                || next_state != last_state
                            {
                                let seq = delta.seqno;
                                send_ws_json(
                                    &mut write_half,
                                    &delta_to_ws_frame(delta, last_shared),
                                )
                                .await?;
                                last_state = next_state;
                                in_flight.push_back(seq);
                            }
                            send_ws_json(
                                &mut write_half,
                                &WsServerMessage::Exit {
                                    exit_code,
                                    close_on_exit,
                                    user_input_sent,
                                },
                            )
                            .await?;
                        }
                        Some(ApiViewerEvent::Gone) | None => {
                            let _ = write_ws_close(&mut write_half, 1000, "closed").await;
                            break;
                        }
                    }
                }
            }
        }
        Ok(())
    }
    .await;

    // Drop subscriptions before restoring size so auto-close / cleanup triggers promptly.
    drop(viewer_sub);
    drop(dirty_rx);
    drop(clipboard_rx);
    drop(bell_rx);
    drop(clients_rx);

    // When the last forced-fit WS viewer disconnects while a `wezterm-gui` client
    // is still attached, restore the stashed GUI size if present.
    if used_forced_fit {
        let _ = run_on_main_thread(move || async move {
            let mux = Mux::get();
            let Some(pane) = mux.get_pane(pane_id) else {
                return Ok(());
            };
            let Some(local) = pane.downcast_ref::<LocalPane>() else {
                return Ok(());
            };
            let remaining = local.remove_forced_fit_viewer();
            if remaining == 0 && is_shared_with_gui(&mux) {
                if let Some(restore_size) = local.take_saved_gui_size() {
                    let _ = pane.resize(restore_size);
                    if let Some((_, _, tab_id)) = mux.resolve_pane_id(pane_id) {
                        if let Some(tab) = mux.get_tab(tab_id) {
                            tab.rebuild_splits_sizes_from_contained_panes();
                        }
                    }
                }
            }
            Ok(())
        })
        .await;
    }

    loop_res
}

// ============================================================================
// Minimal RFC 6455 WebSocket server framing (no tokio, no hyper)
// ============================================================================

const WS_OPCODE_CONT: u8 = 0x0;
const WS_OPCODE_TEXT: u8 = 0x1;
const WS_OPCODE_BINARY: u8 = 0x2;
const WS_OPCODE_CLOSE: u8 = 0x8;
const WS_OPCODE_PING: u8 = 0x9;
const WS_OPCODE_PONG: u8 = 0xA;

#[derive(Debug, PartialEq, Eq)]
enum WsMessage {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close(Vec<u8>),
}

struct WsFrameReader<R> {
    reader: R,
    buf: Vec<u8>,
    pos: usize,
    frag_opcode: Option<u8>,
    frag_buf: Vec<u8>,
}

impl<R: AsyncRead + Unpin> WsFrameReader<R> {
    fn new(reader: R, initial: Vec<u8>) -> Self {
        Self {
            reader,
            buf: initial,
            pos: 0,
            frag_opcode: None,
            frag_buf: Vec::new(),
        }
    }

    async fn read_exact_bytes(&mut self, n: usize) -> anyhow::Result<Option<Vec<u8>>> {
        let mut out = Vec::with_capacity(n);
        let avail = self.buf.len().saturating_sub(self.pos);
        if avail > 0 {
            let take = avail.min(n);
            out.extend_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            if self.pos == self.buf.len() {
                self.buf.clear();
                self.pos = 0;
            }
        }
        if out.len() == n {
            return Ok(Some(out));
        }
        let start_len = out.len();
        out.resize(n, 0);
        let mut filled = start_len;
        while filled < n {
            let read = self.reader.read(&mut out[filled..]).await?;
            if read == 0 {
                if filled == 0 {
                    return Ok(None);
                }
                anyhow::bail!("unexpected EOF in WebSocket frame");
            }
            filled += read;
        }
        Ok(Some(out))
    }

    async fn read_raw_frame(&mut self) -> anyhow::Result<Option<(bool, u8, Vec<u8>)>> {
        let hdr = match self.read_exact_bytes(2).await? {
            Some(b) => b,
            None => return Ok(None),
        };
        let fin = (hdr[0] & 0x80) != 0;
        let opcode = hdr[0] & 0x0F;
        let masked = (hdr[1] & 0x80) != 0;
        let len7 = (hdr[1] & 0x7F) as u64;

        let payload_len: usize = match len7 {
            0..=125 => len7 as usize,
            126 => {
                let ext = self
                    .read_exact_bytes(2)
                    .await?
                    .ok_or_else(|| anyhow!("EOF in 16-bit WS length"))?;
                u16::from_be_bytes([ext[0], ext[1]]) as usize
            }
            127 => {
                let ext = self
                    .read_exact_bytes(8)
                    .await?
                    .ok_or_else(|| anyhow!("EOF in 64-bit WS length"))?;
                let v = u64::from_be_bytes([
                    ext[0], ext[1], ext[2], ext[3], ext[4], ext[5], ext[6], ext[7],
                ]);
                if v > MAX_WS_MESSAGE_BYTES as u64 {
                    anyhow::bail!("WebSocket frame exceeds max size");
                }
                v as usize
            }
            _ => unreachable!(),
        };

        if payload_len > MAX_WS_MESSAGE_BYTES {
            anyhow::bail!("WebSocket frame exceeds max size");
        }

        let mask = if masked {
            let m = self
                .read_exact_bytes(4)
                .await?
                .ok_or_else(|| anyhow!("EOF in WS mask"))?;
            Some([m[0], m[1], m[2], m[3]])
        } else {
            None
        };

        let mut payload = if payload_len > 0 {
            self.read_exact_bytes(payload_len)
                .await?
                .ok_or_else(|| anyhow!("EOF in WS payload"))?
        } else {
            Vec::new()
        };

        if let Some(m) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i & 3];
            }
        }

        Ok(Some((fin, opcode, payload)))
    }

    async fn read_message(&mut self) -> anyhow::Result<Option<WsMessage>> {
        loop {
            let (fin, opcode, payload) = match self.read_raw_frame().await? {
                Some(f) => f,
                None => return Ok(None),
            };

            match opcode {
                WS_OPCODE_PING => return Ok(Some(WsMessage::Ping(payload))),
                WS_OPCODE_PONG => return Ok(Some(WsMessage::Pong(payload))),
                WS_OPCODE_CLOSE => return Ok(Some(WsMessage::Close(payload))),
                WS_OPCODE_TEXT | WS_OPCODE_BINARY => {
                    if fin && self.frag_opcode.is_none() {
                        return if opcode == WS_OPCODE_TEXT {
                            Ok(Some(WsMessage::Text(String::from_utf8(payload)?)))
                        } else {
                            Ok(Some(WsMessage::Binary(payload)))
                        };
                    }
                    if self.frag_opcode.is_some() {
                        anyhow::bail!("unexpected new data frame while fragmented message open");
                    }
                    self.frag_opcode = Some(opcode);
                    self.frag_buf = payload;
                }
                WS_OPCODE_CONT => {
                    let base_op = self
                        .frag_opcode
                        .ok_or_else(|| anyhow!("unexpected continuation frame"))?;
                    if self.frag_buf.len() + payload.len() > MAX_WS_MESSAGE_BYTES {
                        anyhow::bail!("fragmented WebSocket message exceeds max size");
                    }
                    self.frag_buf.extend_from_slice(&payload);
                    if fin {
                        self.frag_opcode = None;
                        let full = std::mem::take(&mut self.frag_buf);
                        return if base_op == WS_OPCODE_TEXT {
                            Ok(Some(WsMessage::Text(String::from_utf8(full)?)))
                        } else {
                            Ok(Some(WsMessage::Binary(full)))
                        };
                    }
                }
                other => anyhow::bail!("unsupported WebSocket opcode 0x{:x}", other),
            }
        }
    }
}

async fn write_ws_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    opcode: u8,
    payload: &[u8],
) -> anyhow::Result<()> {
    let mut header = Vec::with_capacity(10);
    header.push(0x80 | (opcode & 0x0F));
    let len = payload.len();
    if len <= 125 {
        header.push(len as u8);
    } else if len <= u16::MAX as usize {
        header.push(126);
        header.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        header.push(127);
        header.extend_from_slice(&(len as u64).to_be_bytes());
    }
    writer.write_all(&header).await?;
    if !payload.is_empty() {
        writer.write_all(payload).await?;
    }
    writer.flush().await?;
    Ok(())
}

async fn write_ws_close<W: AsyncWrite + Unpin>(
    writer: &mut W,
    code: u16,
    reason: &str,
) -> anyhow::Result<()> {
    let mut payload = Vec::with_capacity(2 + reason.len());
    payload.extend_from_slice(&code.to_be_bytes());
    payload.extend_from_slice(reason.as_bytes());
    write_ws_frame(writer, WS_OPCODE_CLOSE, &payload).await
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use mux::client::ClientId;
    use mux::domain::{Domain, LocalDomain};
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Mutex as StdMutex, OnceLock};
    use std::time::{Duration, Instant};

    struct TestServer {
        sock_path: PathBuf,
        _tempdir: tempfile::TempDir,
        gui_lock: StdMutex<()>,
    }

    fn test_server() -> &'static TestServer {
        static SERVER: OnceLock<TestServer> = OnceLock::new();
        SERVER.get_or_init(|| {
            let tempdir = tempfile::tempdir().unwrap();
            let sock_dir = tempdir.path().join("api-dir");
            let sock_path = sock_dir.join("api.sock");
            let (ready_tx, ready_rx) = smol::channel::bounded::<()>(1);
            let sock_path_bg = sock_path.clone();

            std::thread::spawn(move || {
                config::designate_this_as_the_main_thread();
                let domain: Arc<dyn Domain> = Arc::new(LocalDomain::new("local").unwrap());
                let mux = Arc::new(Mux::new(Some(domain)));
                Mux::set_mux(&mux);

                let executor = promise::spawn::SimpleExecutor::new();
                let mut api_listener = ApiListener::bind(&sock_path_bg).unwrap();
                std::thread::spawn(move || api_listener.run());

                let _ = ready_tx.send_blocking(());
                loop {
                    let _ = executor.tick();
                }
            });

            ready_rx.recv_blocking().unwrap();
            TestServer {
                sock_path,
                _tempdir: tempdir,
                gui_lock: StdMutex::new(()),
            }
        })
    }

    fn http_request(
        sock_path: &Path,
        method: &str,
        target: &str,
        body: Option<&str>,
    ) -> (u16, String) {
        let mut stream = UnixStream::connect(sock_path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let body_bytes = body.unwrap_or("").as_bytes();
        let req = format!(
            "{} {} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            method,
            target,
            body_bytes.len()
        );
        stream.write_all(req.as_bytes()).unwrap();
        if !body_bytes.is_empty() {
            stream.write_all(body_bytes).unwrap();
        }
        stream.flush().unwrap();

        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).unwrap();
        let split = find_header_end(&resp).expect("valid HTTP response");
        let header_str = std::str::from_utf8(&resp[..split]).unwrap();
        let status: u16 = header_str
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let body_str = String::from_utf8_lossy(&resp[split..]).into_owned();
        (status, body_str)
    }

    struct TestWsClient {
        stream: UnixStream,
        buf: Vec<u8>,
        pos: usize,
    }

    impl TestWsClient {
        fn connect(sock_path: &Path, target: &str) -> Self {
            let mut stream = UnixStream::connect(sock_path).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let key = "dGhlIHNhbXBsZSBub25jZQ==";
            let expected_accept = compute_ws_accept(key);
            let req = format!(
                "GET {} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
                target, key
            );
            stream.write_all(req.as_bytes()).unwrap();
            stream.flush().unwrap();

            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let end = loop {
                if let Some(e) = find_header_end(&buf) {
                    break e;
                }
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0, "EOF waiting for 101");
                buf.extend_from_slice(&chunk[..n]);
            };
            let hdr = std::str::from_utf8(&buf[..end]).unwrap();
            assert!(hdr.starts_with("HTTP/1.1 101"), "expected 101, got: {}", hdr);
            assert!(
                hdr.contains(&expected_accept),
                "missing Sec-WebSocket-Accept in {}",
                hdr
            );
            Self {
                stream,
                buf: buf[end..].to_vec(),
                pos: 0,
            }
        }

        fn send_masked(&mut self, opcode: u8, payload: &[u8]) {
            let mask = [0x12u8, 0x34, 0x56, 0x78];
            let mut frame = Vec::with_capacity(14 + payload.len());
            frame.push(0x80 | (opcode & 0x0F));
            let len = payload.len();
            if len <= 125 {
                frame.push(0x80 | (len as u8));
            } else if len <= u16::MAX as usize {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(len as u16).to_be_bytes());
            } else {
                frame.push(0x80 | 127);
                frame.extend_from_slice(&(len as u64).to_be_bytes());
            }
            frame.extend_from_slice(&mask);
            for (i, b) in payload.iter().enumerate() {
                frame.push(b ^ mask[i & 3]);
            }
            self.stream.write_all(&frame).unwrap();
            self.stream.flush().unwrap();
        }

        fn set_read_timeout(&mut self, timeout: Option<Duration>) {
            self.stream.set_read_timeout(timeout).unwrap();
        }

        fn send_text(&mut self, text: &str) {
            self.send_masked(WS_OPCODE_TEXT, text.as_bytes());
        }

        fn send_json(&mut self, value: &serde_json::Value) {
            self.send_text(&value.to_string());
        }

        fn ack(&mut self, seqno: u64) {
            self.send_json(&serde_json::json!({"type": "ack", "seqno": seqno}));
        }

        fn recv_json(&mut self) -> Option<serde_json::Value> {
            let (op, payload) = self.recv_frame()?;
            assert_eq!(op, WS_OPCODE_TEXT, "expected WS text JSON frame");
            Some(serde_json::from_slice(&payload).unwrap())
        }

        fn read_exact_buf(&mut self, n: usize) -> Option<Vec<u8>> {
            let mut out = Vec::with_capacity(n);
            let avail = self.buf.len().saturating_sub(self.pos);
            if avail > 0 {
                let take = avail.min(n);
                out.extend_from_slice(&self.buf[self.pos..self.pos + take]);
                self.pos += take;
                if self.pos == self.buf.len() {
                    self.buf.clear();
                    self.pos = 0;
                }
            }
            if out.len() == n {
                return Some(out);
            }
            let start = out.len();
            out.resize(n, 0);
            let mut filled = start;
            while filled < n {
                let r = self.stream.read(&mut out[filled..]).ok()?;
                if r == 0 {
                    return None;
                }
                filled += r;
            }
            Some(out)
        }

        fn recv_frame(&mut self) -> Option<(u8, Vec<u8>)> {
            let hdr = self.read_exact_buf(2)?;
            let opcode = hdr[0] & 0x0F;
            let len7 = (hdr[1] & 0x7F) as u64;
            let len = match len7 {
                0..=125 => len7 as usize,
                126 => {
                    let ext = self.read_exact_buf(2)?;
                    u16::from_be_bytes([ext[0], ext[1]]) as usize
                }
                127 => {
                    let ext = self.read_exact_buf(8)?;
                    u64::from_be_bytes([
                        ext[0], ext[1], ext[2], ext[3], ext[4], ext[5], ext[6], ext[7],
                    ]) as usize
                }
                _ => unreachable!(),
            };
            let payload = if len > 0 {
                self.read_exact_buf(len)?
            } else {
                Vec::new()
            };
            Some((opcode, payload))
        }
    }

    #[test]
    fn rfc6455_accept_vector_and_frame_roundtrip() {
        // RFC 6455 Section 4.2.2 test vector
        assert_eq!(
            compute_ws_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );

        // Fragmented masked text frame + ping roundtrip
        let mut wire = Vec::new();
        let mask = [0xAA, 0xBB, 0xCC, 0xDD];
        // Fragment 1: FIN=0, opcode=TEXT, "hel"
        wire.push(0x01);
        wire.push(0x80 | 3);
        wire.extend_from_slice(&mask);
        for (i, b) in b"hel".iter().enumerate() {
            wire.push(b ^ mask[i & 3]);
        }
        // Interleaved Ping: FIN=1, opcode=PING, "hi"
        wire.push(0x80 | WS_OPCODE_PING);
        wire.push(0x80 | 2);
        wire.extend_from_slice(&mask);
        for (i, b) in b"hi".iter().enumerate() {
            wire.push(b ^ mask[i & 3]);
        }
        // Fragment 2: FIN=1, opcode=CONT, "lo"
        wire.push(0x80 | WS_OPCODE_CONT);
        wire.push(0x80 | 2);
        wire.extend_from_slice(&mask);
        for (i, b) in b"lo".iter().enumerate() {
            wire.push(b ^ mask[i & 3]);
        }

        smol::block_on(async {
            let mut reader = WsFrameReader::new(futures::io::Cursor::new(Vec::<u8>::new()), wire);
            assert_eq!(
                reader.read_message().await.unwrap(),
                Some(WsMessage::Ping(b"hi".to_vec()))
            );
            assert_eq!(
                reader.read_message().await.unwrap(),
                Some(WsMessage::Text("hello".to_string()))
            );
        });
    }

    fn rows_text(rows: &serde_json::Value) -> String {
        let mut out = String::new();
        if let Some(arr) = rows.as_array() {
            for row in arr {
                if let Some(runs) = row.get(2).and_then(|v| v.as_array()) {
                    for run in runs {
                        if let Some(t) = run.get(0).and_then(|v| v.as_str()) {
                            out.push_str(t);
                        }
                    }
                }
                out.push('\n');
            }
        }
        out
    }

    #[test]
    fn ws_frame_encoding_deltas_and_palette_overrides() {
        let srv = test_server();
        let create_body = serde_json::json!({
            "cols": 80,
            "rows": 24,
            "workspace": "agibot-encode",
            "closeOnExit": false,
            "command": ["/bin/bash", "--norc", "--noprofile", "-i"]
        })
        .to_string();
        let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
        assert_eq!(status, 201);
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pane_id = created["pane"]["id"].as_str().unwrap().to_string();

        let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
        let init = ws.recv_json().unwrap();
        assert_eq!(init["type"], "frame");
        assert_eq!(init["full"], true);
        assert_eq!(init["cols"], 80);
        assert_eq!(init["rows"], 24);
        assert_eq!(init["altScreen"], false);
        assert_eq!(init["reverseVideo"], false);
        assert_eq!(init["mouseMode"], "none");
        assert!(init["paletteOverrides"].is_null());
        ws.ack(init["seqno"].as_u64().unwrap());

        // Print styled ASCII, TrueColor, PaletteIndex, CJK wide char, block element U+2588, and OSC 11/4 palette override.
        ws.send_json(&serde_json::json!({
            "type": "text",
            "data": "printf '\\033[1;3;4;38;2;18;52;86;48;5;196mHELLO\\033[0m漢█\\033]11;#112233\\007\\033]4;1;#aa00bb\\007\\n'\n"
        }));

        let mut saw_styled = false;
        let mut saw_wide = false;
        let mut saw_block = false;
        let mut saw_palette = false;
        let mut saw_delta = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !(saw_styled && saw_wide && saw_block && saw_palette) {
            let v = ws.recv_json().unwrap();
            if v["type"] == "frame" {
                ws.ack(v["seqno"].as_u64().unwrap());
                if v["full"] == false {
                    saw_delta = true;
                }
                if let Some(pal) = v.get("paletteOverrides").and_then(|p| p.as_object()) {
                    if pal.get("background").and_then(|b| b.as_str()) == Some("#112233")
                        && pal
                            .get("colors")
                            .and_then(|c| c.get("1"))
                            .and_then(|c| c.as_str())
                            == Some("#aa00bb")
                    {
                        saw_palette = true;
                    }
                }
                if let Some(changed) = v["changed"].as_array() {
                    for row in changed {
                        if let Some(runs) = row.get(2).and_then(|r| r.as_array()) {
                            for run in runs {
                                let arr = run.as_array().unwrap();
                                // Coalesced styled ASCII run: 4-tuple [text, fg, bg, flags]
                                if arr.len() == 4
                                    && arr[0] == "HELLO"
                                    && arr[1] == (0x0100_0000 | (18 << 16) | (52 << 8) | 86)
                                    && arr[2] == 196
                                    && arr[3] == (1 | 2 | 8)
                                {
                                    saw_styled = true;
                                }
                                // Wide CJK cell: 5-tuple [text, fg, bg, flags, width=2]
                                if arr.len() == 5 && arr[0] == "漢" && arr[4] == 2 {
                                    saw_wide = true;
                                }
                                // Unicode Block Element U+2588: 5-tuple [text, fg, bg, flags, width=1]
                                if arr.len() == 5 && arr[0] == "█" && arr[4] == 1 {
                                    saw_block = true;
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(saw_delta, "expected incremental full=false delta frame");
        assert!(saw_styled, "expected coalesced styled TrueColor/Palette ASCII run");
        assert!(saw_wide, "expected 5-tuple wide CJK cell");
        assert!(saw_block, "expected 5-tuple block element cell");
        assert!(saw_palette, "expected OSC 4/11 paletteOverrides");

        drop(ws);
        let (st, _) = http_request(
            &srv.sock_path,
            "DELETE",
            &format!("/v1/panes/{}?force=true", pane_id),
            None,
        );
        assert_eq!(st, 204);
    }

    #[test]
    fn ws_ack_seqno_flood_coalescing() {
        let srv = test_server();
        let create_body = serde_json::json!({
            "cols": 80,
            "rows": 24,
            "workspace": "agibot-flood",
            "closeOnExit": false,
            "command": ["/bin/bash", "--norc", "--noprofile", "-i"]
        })
        .to_string();
        let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
        assert_eq!(status, 201);
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pane_id = created["pane"]["id"].as_str().unwrap().to_string();

        let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
        let init = ws.recv_json().unwrap();
        assert_eq!(init["type"], "frame");
        // Intentionally do NOT ack `init` (in_flight == 1).

        // Trigger a large flood followed by a tail marker.
        ws.send_json(&serde_json::json!({
            "type": "text",
            "data": "seq 1 25000; echo FLOOD_TAIL_MARKER_999\n"
        }));

        // Server may send at most 1 more frame (bringing in_flight to MAX_IN_FLIGHT_FRAMES = 2),
        // then must pause and drop intermediate frames until acked.
        let second = ws.recv_json().unwrap();
        assert_eq!(second["type"], "frame");
        let second_seqno = second["seqno"].as_u64().unwrap();

        // Wait until the PTY has finished printing FLOOD_TAIL_MARKER_999.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut tail_ready = false;
        while Instant::now() < deadline {
            let (st, txt_body) = http_request(
                &srv.sock_path,
                "GET",
                &format!("/v1/panes/{}/text?scope=screen", pane_id),
                None,
            );
            assert_eq!(st, 200);
            let parsed: serde_json::Value = serde_json::from_str(&txt_body).unwrap();
            if parsed["text"]
                .as_str()
                .unwrap_or("")
                .contains("FLOOD_TAIL_MARKER_999")
            {
                tail_ready = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(tail_ready, "expected FLOOD_TAIL_MARKER_999 on screen");

        // Verify no third unacked `frame` was pushed while in_flight == 2.
        ws.set_read_timeout(Some(Duration::from_millis(250)));
        while let Some(v) = ws.recv_json() {
            assert_ne!(
                v["type"], "frame",
                "server must not push >2 unacked frames during flood, got: {}",
                v
            );
        }
        ws.set_read_timeout(Some(Duration::from_secs(10)));

        // Ack up to second_seqno -> server must deliver coalesced frame containing tail marker!
        ws.ack(second_seqno);
        let mut saw_tail = rows_text(&second["changed"]).contains("FLOOD_TAIL_MARKER_999");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !saw_tail {
            let v = ws.recv_json().unwrap();
            if v["type"] == "frame" {
                ws.ack(v["seqno"].as_u64().unwrap());
                if rows_text(&v["changed"]).contains("FLOOD_TAIL_MARKER_999") {
                    saw_tail = true;
                }
            }
        }
        assert!(saw_tail, "expected coalesced frame with FLOOD_TAIL_MARKER_999 after ack");

        drop(ws);
        let (st, _) = http_request(
            &srv.sock_path,
            "DELETE",
            &format!("/v1/panes/{}?force=true", pane_id),
            None,
        );
        assert_eq!(st, 204);
    }

    #[test]
    fn ws_get_lines_scrollback_and_initial_prefetch() {
        let srv = test_server();
        let create_body = serde_json::json!({
            "cols": 80,
            "rows": 24,
            "workspace": "agibot-scrollback",
            "closeOnExit": false,
            "command": ["/bin/sh", "-c", "i=1; while [ $i -le 120 ]; do printf 'SCROLL_ROW_%03d\\n' $i; i=$((i+1)); done; sleep 30"]
        })
        .to_string();
        let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
        assert_eq!(status, 201);
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pane_id = created["pane"]["id"].as_str().unwrap().to_string();

        // Wait until all 120 lines are in the terminal model.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut ready = false;
        while Instant::now() < deadline {
            let (st, txt) = http_request(
                &srv.sock_path,
                "GET",
                &format!("/v1/panes/{}/text?scope=screen", pane_id),
                None,
            );
            assert_eq!(st, 200);
            if txt.contains("SCROLL_ROW_120") {
                ready = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(ready, "expected SCROLL_ROW_120 to be rendered");

        // Attach WS -> initial full frame MUST be followed immediately by 64-row scrollback prefetch.
        let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
        let init = ws.recv_json().unwrap();
        assert_eq!(init["type"], "frame");
        assert_eq!(init["full"], true);
        let physical_top = init["physicalTop"].as_i64().unwrap();
        let scrollback_top = init["scrollbackTop"].as_i64().unwrap();
        assert!(physical_top - scrollback_top >= 64);

        let prefetch = ws.recv_json().unwrap();
        assert_eq!(prefetch["type"], "lines");
        let prefetched_rows = prefetch["rows"].as_array().unwrap();
        assert_eq!(prefetched_rows.len(), 64);
        assert_eq!(prefetch["start"].as_i64().unwrap(), physical_top - 64);

        // Request getLines for earliest scrollback with count > 256 (clamped to <= 256).
        ws.send_json(&serde_json::json!({
            "type": "getLines",
            "start": scrollback_top,
            "count": 500
        }));
        let resp = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| v["type"] == "lines");
        assert_eq!(resp["start"].as_i64().unwrap(), scrollback_top);
        assert!(resp["rows"].as_array().unwrap().len() <= 256);
        assert!(rows_text(&resp["rows"]).contains("SCROLL_ROW_001"));

        drop(ws);
        let (st, _) = http_request(
            &srv.sock_path,
            "DELETE",
            &format!("/v1/panes/{}?force=true", pane_id),
            None,
        );
        assert_eq!(st, 204);
    }

    #[test]
    fn ws_alt_screen_and_reverse_video_force_full_frame() {
        let srv = test_server();
        let create_body = serde_json::json!({
            "cols": 80,
            "rows": 24,
            "workspace": "agibot-alt",
            "closeOnExit": false,
            "command": ["/bin/bash", "--norc", "--noprofile", "-i"]
        })
        .to_string();
        let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
        assert_eq!(status, 201);
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pane_id = created["pane"]["id"].as_str().unwrap().to_string();

        let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
        let init = ws.recv_json().unwrap();
        assert_eq!(init["altScreen"], false);
        ws.ack(init["seqno"].as_u64().unwrap());

        // Enter alt screen -> must push full=true with altScreen=true.
        ws.send_json(&serde_json::json!({
            "type": "text",
            "data": "printf '\\033[?1049h\\033[HALT_SCREEN_LINE'\n"
        }));
        let alt_frame = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
            v["type"] == "frame" && v["altScreen"] == true
        });
        assert_eq!(alt_frame["full"], true);
        assert_eq!(alt_frame["changed"].as_array().unwrap().len(), 24);

        // Leave alt screen -> must push full=true with altScreen=false.
        ws.send_json(&serde_json::json!({
            "type": "text",
            "data": "printf '\\033[?1049l'\n"
        }));
        let main_frame = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
            v["type"] == "frame" && v["altScreen"] == false
        });
        assert_eq!(main_frame["full"], true);

        // Toggle reverse video -> must push full=true with reverseVideo=true.
        ws.send_json(&serde_json::json!({
            "type": "text",
            "data": "printf '\\033[?5h'\n"
        }));
        let rev_frame = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
            v["type"] == "frame" && v["reverseVideo"] == true
        });
        assert_eq!(rev_frame["full"], true);

        drop(ws);
        let (st, _) = http_request(
            &srv.sock_path,
            "DELETE",
            &format!("/v1/panes/{}?force=true", pane_id),
            None,
        );
        assert_eq!(st, 204);
    }

    #[test]
    fn ws_key_text_paste_mouse_and_ctrl_d_exit_ordering() {
        let srv = test_server();
        let create_body = serde_json::json!({
            "cols": 80,
            "rows": 24,
            "workspace": "agibot-input",
            "closeOnExit": true,
            "command": ["/bin/bash", "--norc", "--noprofile", "-i"]
        })
        .to_string();
        let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
        assert_eq!(status, 201);
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pane_id = created["pane"]["id"].as_str().unwrap().to_string();

        let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
        let init = ws.recv_json().unwrap();
        assert_eq!(init["type"], "frame");
        assert_eq!(init["status"], "running");
        assert_eq!(init["closeOnExit"], true);
        assert_eq!(init["userInputSent"], false);
        ws.ack(init["seqno"].as_u64().unwrap());

        // 1. Test `paste` + `key` (Enter).
        ws.send_json(&serde_json::json!({"type": "paste", "data": "echo PASTE_AND_KEY_OK"}));
        ws.send_json(&serde_json::json!({"type": "key", "code": "Enter", "key": "Enter"}));
        let _ = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
            v["type"] == "frame" && rows_text(&v["changed"]).contains("PASTE_AND_KEY_OK")
        });

        // 2. Test `mouse` reporting (enable SGR mouse tracking, check mouseMode="click", send press).
        ws.send_json(&serde_json::json!({
            "type": "text",
            "data": "printf '\\033[?1000;1006h'; stty -icanon -echo min 9 time 20; dd bs=9 count=1 2>/dev/null | od -An -tx1; stty sane; printf '\\033[?1000;1006l'\n"
        }));
        let _ = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
            v["type"] == "frame" && v["mouseMode"] == "click"
        });
        ws.send_json(&serde_json::json!({
            "type": "mouse",
            "kind": "press",
            "button": "left",
            "col": 4,
            "row": 2
        }));
        // SGR press at (col=4,row=2) is `\x1b[<0;5;3M` (hex 1b 5b 3c 30 3b 35 3b 33 4d).
        let mouse_frame = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
            v["type"] == "frame" && rows_text(&v["changed"]).contains("1b 5b 3c 30")
        });
        // Wait for shell to re-disable mouse tracking if not already coalesced into mouse_frame.
        if mouse_frame["mouseMode"] != "none" {
            let _ = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
                v["type"] == "frame" && v["mouseMode"] == "none"
            });
        }

        // 3. Install EXIT trap to verify final dirty frame is flushed BEFORE `exit` on Ctrl+D.
        ws.send_json(&serde_json::json!({
            "type": "text",
            "data": "trap 'echo FINAL_EXIT_FRAME_777' EXIT; printf '\\033[2J\\033[HREADY_FOR_EOF\\n'\n"
        }));
        let _ = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
            v["type"] == "frame" && rows_text(&v["changed"]).contains("READY_FOR_EOF")
        });

        // Send Ctrl+D via `key` message.
        ws.send_json(&serde_json::json!({
            "type": "key",
            "code": "KeyD",
            "key": "d",
            "ctrl": true
        }));

        let mut saw_final_frame_before_exit = false;
        let mut exit_msg: Option<serde_json::Value> = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let v = ws.recv_json().expect("ws frame waiting for exit");
            if v["type"] == "frame" {
                ws.ack(v["seqno"].as_u64().unwrap());
                if rows_text(&v["changed"]).contains("FINAL_EXIT_FRAME_777") {
                    saw_final_frame_before_exit = true;
                }
            } else if v["type"] == "exit" {
                exit_msg = Some(v);
                break;
            }
        }
        assert!(
            saw_final_frame_before_exit,
            "final dirty frame with FINAL_EXIT_FRAME_777 must arrive BEFORE exit message"
        );
        let exit_msg = exit_msg.expect("expected exit message after Ctrl+D");
        assert_eq!(exit_msg["exitCode"], 0);
        assert_eq!(exit_msg["closeOnExit"], true);
        assert_eq!(exit_msg["userInputSent"], true);

        // 4. Close WS; pane should auto-close cleanly.
        drop(ws);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut removed = false;
        while Instant::now() < deadline {
            let (st, body) = http_request(&srv.sock_path, "GET", "/v1/panes", None);
            assert_eq!(st, 200);
            let list: serde_json::Value = serde_json::from_str(&body).unwrap();
            if !list["panes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["id"] == pane_id)
            {
                removed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(removed, "expected closeOnExit pane to be removed after WS disconnect");
    }

    #[test]
    fn api_socket_permissions_and_lock() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("secure-dir");
        let sock = dir.join("api.sock");

        let listener = ApiListener::bind(&sock).unwrap();
        let dir_mode = dir.symlink_metadata().unwrap().permissions().mode() & 0o777;
        let sock_mode = sock.symlink_metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(sock_mode, 0o600);

        // Second bind fails because flock + live socket are held.
        assert!(ApiListener::bind(&sock).is_err());
        drop(listener);

        // Stale socket is cleanly replaced.
        let listener2 = ApiListener::bind(&sock).unwrap();
        drop(listener2);
    }

    #[test]
    fn api_health_crud_and_text_endpoint() {
        let srv = test_server();

        let (status, body) = http_request(&srv.sock_path, "GET", "/v1/health", None);
        assert_eq!(status, 200);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["ok"], true);

        let create_body = serde_json::json!({
            "cwd": "/tmp",
            "cols": 90,
            "rows": 30,
            "workspace": "agibot-crud",
            "closeOnExit": false,
            "command": ["/bin/sh", "-c", "printf 'LINE_ONE\\nLINE_TWO\\n'; sleep 30"]
        })
        .to_string();
        let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
        assert_eq!(status, 201, "POST /v1/panes body: {}", body);
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pane_id = created["pane"]["id"].as_str().unwrap().to_string();
        assert_eq!(created["pane"]["workspace"], "agibot-crud");
        assert_eq!(created["pane"]["cols"], 90);
        assert_eq!(created["pane"]["rows"], 30);
        assert_eq!(created["pane"]["closeOnExit"], false);
        assert_eq!(created["pane"]["status"], "running");

        // GET /v1/panes lists our new pane.
        let (status, body) = http_request(&srv.sock_path, "GET", "/v1/panes", None);
        assert_eq!(status, 200);
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(list["panes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == pane_id));

        // Poll GET /v1/panes/:id/text until output appears.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_text = false;
        while Instant::now() < deadline {
            let (st, txt_body) = http_request(
                &srv.sock_path,
                "GET",
                &format!("/v1/panes/{}/text?scope=all", pane_id),
                None,
            );
            assert_eq!(st, 200);
            let parsed: serde_json::Value = serde_json::from_str(&txt_body).unwrap();
            assert!(parsed["semanticZones"].is_array());
            let txt = parsed["text"].as_str().unwrap_or("");
            if txt.contains("LINE_ONE") && txt.contains("LINE_TWO") {
                saw_text = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(saw_text, "expected LINE_ONE and LINE_TWO in /text");

        // DELETE /v1/panes/:id?force=true removes the pane.
        let (status, _) = http_request(
            &srv.sock_path,
            "DELETE",
            &format!("/v1/panes/{}?force=true", pane_id),
            None,
        );
        assert_eq!(status, 204);

        let (status, _) = http_request(
            &srv.sock_path,
            "GET",
            &format!("/v1/panes/{}/text", pane_id),
            None,
        );
        assert_eq!(status, 404);
    }

    #[test]
    fn early_crash_is_retained_until_deleted() {
        let srv = test_server();
        let create_body = serde_json::json!({
            "cols": 80,
            "rows": 24,
            "workspace": "agibot-crash",
            "closeOnExit": true,
            "command": ["/bin/sh", "-c", "echo STARTUP_CRASH_ERR; exit 42"]
        })
        .to_string();
        let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
        assert_eq!(status, 201);
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pane_id = created["pane"]["id"].as_str().unwrap().to_string();

        // Wait until pane transitions to exited with exitCode 42 and stays retained.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_exited = false;
        while Instant::now() < deadline {
            let (st, body) = http_request(&srv.sock_path, "GET", "/v1/panes", None);
            assert_eq!(st, 200);
            let list: serde_json::Value = serde_json::from_str(&body).unwrap();
            if let Some(p) = list["panes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["id"] == pane_id)
            {
                if p["status"] == "exited" {
                    assert_eq!(p["exitCode"], 42);
                    assert_eq!(p["userInputSent"], false);
                    saw_exited = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(saw_exited, "early crash pane should be retained in exited state");

        // Attaching via WS delivers the crash output and exitCode=42 in initial full frame.
        let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
        let frame = ws.recv_json().unwrap();
        assert_eq!(frame["type"], "frame");
        assert_eq!(frame["full"], true);
        assert_eq!(frame["status"], "exited");
        assert_eq!(frame["exitCode"], 42);
        assert_eq!(frame["userInputSent"], false);
        assert!(rows_text(&frame["changed"]).contains("STARTUP_CRASH_ERR"));
        drop(ws);

        // Explicit DELETE removes it.
        let (st, _) = http_request(
            &srv.sock_path,
            "DELETE",
            &format!("/v1/panes/{}", pane_id),
            None,
        );
        assert_eq!(st, 204);
    }

    #[test]
    fn delete_returns_409_when_foreground_job_active_and_force_overrides() {
        let srv = test_server();
        let create_body = serde_json::json!({
            "cols": 80,
            "rows": 24,
            "workspace": "agibot-fg",
            "closeOnExit": true,
            "command": ["/bin/bash", "--norc", "--noprofile", "-i"]
        })
        .to_string();
        let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
        assert_eq!(status, 201);
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pane_id = created["pane"]["id"].as_str().unwrap().to_string();

        let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
        let init = ws.recv_json().unwrap();
        ws.ack(init["seqno"].as_u64().unwrap());
        ws.send_json(&serde_json::json!({"type": "text", "data": "sleep 30\n"}));

        // Wait until tcgetpgrp detects foreground job `sleep`.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut fg_seen = false;
        while Instant::now() < deadline {
            let (st, body) = http_request(&srv.sock_path, "GET", "/v1/panes", None);
            assert_eq!(st, 200);
            let list: serde_json::Value = serde_json::from_str(&body).unwrap();
            if let Some(p) = list["panes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["id"] == pane_id)
            {
                if p["foreground"].is_object() {
                    fg_seen = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(fg_seen, "expected foreground job sleep to be detected");

        // DELETE without force -> 409 Conflict with foreground info.
        let (st, conflict_body) = http_request(
            &srv.sock_path,
            "DELETE",
            &format!("/v1/panes/{}", pane_id),
            None,
        );
        assert_eq!(st, 409, "expected 409, got {} {}", st, conflict_body);
        let conflict: serde_json::Value = serde_json::from_str(&conflict_body).unwrap();
        assert!(conflict["foreground"]["pid"].as_u64().unwrap() > 0);
        assert_eq!(conflict["foreground"]["name"], "sleep");

        // DELETE with ?force=true -> 204 No Content.
        let (st, _) = http_request(
            &srv.sock_path,
            "DELETE",
            &format!("/v1/panes/{}?force=true", pane_id),
            None,
        );
        assert_eq!(st, 204);
        drop(ws);
    }

    #[test]
    fn shared_with_gui_resize_policy_and_restore_on_disconnect() {
        let srv = test_server();
        let _guard = srv.gui_lock.lock().unwrap();

        let create_body = serde_json::json!({
            "cols": 80,
            "rows": 24,
            "workspace": "agibot-resize",
            "closeOnExit": false,
            "command": ["/bin/sh", "-c", "sleep 30"]
        })
        .to_string();
        let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
        assert_eq!(status, 201);
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pane_id = created["pane"]["id"].as_str().unwrap().to_string();

        // Register a mock native wezterm-gui client in Mux.
        let client_id = Arc::new(ClientId::new());
        let cid_reg = Arc::clone(&client_id);
        smol::block_on(run_on_main_thread(move || async move {
            Mux::get().register_client(cid_reg);
            Ok(())
        }))
        .unwrap();

        let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
        let init = ws.recv_json().unwrap();
        assert_eq!(init["type"], "frame");
        assert_eq!(init["sharedWithGui"], true);
        assert_eq!(init["cols"], 80);
        assert_eq!(init["rows"], 24);
        ws.ack(init["seqno"].as_u64().unwrap());

        // Non-forced resize is ignored while GUI is connected.
        ws.send_text(&serde_json::json!({"type": "resize", "cols": 110, "rows": 35}).to_string());
        let _ = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
            v["type"] == "frame" && v["full"] == true && v["cols"] == 80 && v["rows"] == 24
        });
        let (_, body) = http_request(&srv.sock_path, "GET", "/v1/panes", None);
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pane = list["panes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == pane_id)
            .unwrap();
        assert_eq!(pane["cols"], 80);
        assert_eq!(pane["rows"], 24);

        // Forced resize succeeds and pushes a full resized `frame`.
        ws.send_text(
            &serde_json::json!({"type": "resize", "cols": 110, "rows": 35, "force": true})
                .to_string(),
        );
        let resized = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
            v["type"] == "frame" && v["full"] == true && v["cols"] == 110 && v["rows"] == 35
        });
        assert_eq!(resized["cols"], 110);

        // Disconnecting the WS client restores the GUI client's cached 80x24 size!
        drop(ws);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut restored = false;
        while Instant::now() < deadline {
            let (_, body) = http_request(&srv.sock_path, "GET", "/v1/panes", None);
            let list: serde_json::Value = serde_json::from_str(&body).unwrap();
            if let Some(p) = list["panes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["id"] == pane_id)
            {
                if p["cols"] == 80 && p["rows"] == 24 {
                    restored = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(restored, "expected GUI size 80x24 to be restored on WS disconnect");

        // Cleanup mock GUI client and pane.
        smol::block_on(run_on_main_thread(move || async move {
            Mux::get().unregister_client(&client_id);
            Ok(())
        }))
        .unwrap();
        let (st, _) = http_request(
            &srv.sock_path,
            "DELETE",
            &format!("/v1/panes/{}?force=true", pane_id),
            None,
        );
        assert_eq!(st, 204);
    }

    struct MockGuiClient {
        id: Arc<ClientId>,
        unregistered: bool,
    }

    impl MockGuiClient {
        fn register() -> Self {
            let id = Arc::new(ClientId::new());
            let cid = Arc::clone(&id);
            smol::block_on(run_on_main_thread(move || async move {
                Mux::get().register_client(cid);
                Ok(())
            }))
            .unwrap();
            Self {
                id,
                unregistered: false,
            }
        }

        fn unregister(mut self) {
            self.unregister_inner();
        }

        fn unregister_inner(&mut self) {
            if !self.unregistered {
                self.unregistered = true;
                let cid = Arc::clone(&self.id);
                let _ = smol::block_on(run_on_main_thread(move || async move {
                    Mux::get().unregister_client(&cid);
                    Ok(())
                }));
            }
        }
    }

    impl Drop for MockGuiClient {
        fn drop(&mut self) {
            self.unregister_inner();
        }
    }

    fn recv_ws_json_matching(
        ws: &mut TestWsClient,
        timeout: Duration,
        pred: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let (op, data) = ws.recv_frame().expect("ws frame");
            if op == WS_OPCODE_TEXT {
                let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
                if v["type"] == "frame" {
                    if let Some(seq) = v["seqno"].as_u64() {
                        ws.ack(seq);
                    }
                }
                if pred(&v) {
                    return v;
                }
            }
        }
        panic!("timed out waiting for matching WS JSON frame");
    }

    fn send_session_pdu(handler: &mut crate::sessionhandler::SessionHandler, pdu: codec::Pdu, serial: u64, rx: &smol::channel::Receiver<codec::DecodedPdu>) -> codec::Pdu {
        handler.process_one(codec::DecodedPdu { pdu, serial });
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let decoded = smol::block_on(rx.recv()).expect("sessionhandler response");
            if decoded.serial == serial {
                return decoded.pdu;
            }
        }
        panic!("timed out waiting for SessionHandler response for serial {}", serial);
    }

    #[test]
    fn ws_dynamic_clients_changed_and_rejected_resize_resync() {
        let srv = test_server();
        let _guard = srv.gui_lock.lock().unwrap();

        let create_body = serde_json::json!({
            "cols": 80,
            "rows": 24,
            "workspace": "agibot-clients-changed",
            "closeOnExit": false,
            "command": ["/bin/sh", "-c", "sleep 30"]
        })
        .to_string();
        let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
        assert_eq!(status, 201);
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pane_id = created["pane"]["id"].as_str().unwrap().to_string();

        // Connect WS while no GUI client is attached -> sharedWithGui: false.
        let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
        let init = ws.recv_json().unwrap();
        assert_eq!(init["type"], "frame");
        assert_eq!(init["sharedWithGui"], false);
        ws.ack(init["seqno"].as_u64().unwrap());

        // Register first GUI client -> false -> true transition pushes `shared: true`.
        let gui1 = MockGuiClient::register();
        let ev = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| v["type"] == "shared");
        assert_eq!(ev["sharedWithGui"], true);

        // Rejected non-forced resize pushes `shared: true` + full `frame` (80x24).
        ws.send_text(&serde_json::json!({"type": "resize", "cols": 110, "rows": 35}).to_string());
        let rej_shared =
            recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| v["type"] == "shared");
        assert_eq!(rej_shared["sharedWithGui"], true);
        let rej_frame = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
            v["type"] == "frame" && v["full"] == true
        });
        assert_eq!(rej_frame["cols"], 80);
        assert_eq!(rej_frame["rows"], 24);

        // Forced resize stashes 80x24 and resizes pane to 110x35.
        ws.send_text(
            &serde_json::json!({"type": "resize", "cols": 110, "rows": 35, "force": true})
                .to_string(),
        );
        let forced_frame = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
            v["type"] == "frame" && v["full"] == true && v["cols"] == 110 && v["rows"] == 35
        });
        assert_eq!(forced_frame["cols"], 110);

        // Second GUI client attaches (true -> true) and first detaches (true -> true):
        // neither should emit a `shared: false` transition.
        let gui2 = MockGuiClient::register();
        gui1.unregister();

        // Last GUI client detaches (true -> false) -> pushes `shared: false` and clears saved_gui_size.
        gui2.unregister();
        let ev = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| v["type"] == "shared");
        assert_eq!(ev["sharedWithGui"], false);

        // Re-attach a new GUI client (false -> true), then disconnect WS:
        // pane must stay at 110x35 because saved_gui_size was cleared on true -> false.
        let gui3 = MockGuiClient::register();
        let ev = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| v["type"] == "shared");
        assert_eq!(ev["sharedWithGui"], true);
        drop(ws);
        std::thread::sleep(Duration::from_millis(150));

        let (_, body) = http_request(&srv.sock_path, "GET", "/v1/panes", None);
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pane = list["panes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == pane_id)
            .unwrap();
        assert_eq!(pane["cols"], 110);
        assert_eq!(pane["rows"], 35);

        gui3.unregister();
        let (st, _) = http_request(
            &srv.sock_path,
            "DELETE",
            &format!("/v1/panes/{}?force=true", pane_id),
            None,
        );
        assert_eq!(st, 204);
    }

    #[test]
    fn pdu_resize_clears_stale_saved_gui_size() {
        let srv = test_server();
        let _guard = srv.gui_lock.lock().unwrap();

        let create_body = serde_json::json!({
            "cols": 80,
            "rows": 24,
            "workspace": "agibot-pdu-resize",
            "closeOnExit": false,
            "command": ["/bin/sh", "-c", "sleep 30"]
        })
        .to_string();
        let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
        assert_eq!(status, 201);
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pane_id_str = created["pane"]["id"].as_str().unwrap().to_string();
        let pane_id: PaneId = pane_id_str.parse().unwrap();

        let gui = MockGuiClient::register();
        let mut ws =
            TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id_str));
        let init = ws.recv_json().unwrap();
        ws.ack(init["seqno"].as_u64().unwrap());

        // Forced web resize stashes 80x24 and resizes pane to 110x35.
        ws.send_text(
            &serde_json::json!({"type": "resize", "cols": 110, "rows": 35, "force": true})
                .to_string(),
        );
        recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
            v["type"] == "frame" && v["full"] == true && v["cols"] == 110 && v["rows"] == 35
        });

        // GUI resizes pane via Pdu::Resize to 100x30 -> clears stale 80x24 saved_gui_size.
        let tab_id = smol::block_on(run_on_main_thread(move || async move {
            let (_, _, tab_id) = Mux::get()
                .resolve_pane_id(pane_id)
                .ok_or_else(|| anyhow!("missing tab for pane {}", pane_id))?;
            Ok(tab_id)
        }))
        .unwrap();

        let (pdu_tx, pdu_rx) = smol::channel::unbounded();
        let mut handler = crate::sessionhandler::SessionHandler::new(
            crate::sessionhandler::PduSender::new(move |decoded| {
                let _ = pdu_tx.send_blocking(decoded);
                Ok(())
            }),
        );
        let resp = send_session_pdu(
            &mut handler,
            codec::Pdu::Resize(codec::Resize {
                containing_tab_id: tab_id,
                pane_id,
                size: TerminalSize {
                    rows: 30,
                    cols: 100,
                    pixel_width: 0,
                    pixel_height: 0,
                    dpi: 96,
                },
            }),
            1,
            &pdu_rx,
        );
        assert!(matches!(resp, codec::Pdu::UnitResponse(_)));

        // WS observes the GUI's new 100x30 size via full frame.
        recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
            v["type"] == "frame" && v["full"] == true && v["cols"] == 100 && v["rows"] == 30
        });

        // Disconnecting WS must NOT revert to stale 80x24.
        drop(ws);
        std::thread::sleep(Duration::from_millis(150));
        let (_, body) = http_request(&srv.sock_path, "GET", "/v1/panes", None);
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pane = list["panes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == pane_id_str)
            .unwrap();
        assert_eq!(pane["cols"], 100);
        assert_eq!(pane["rows"], 30);

        gui.unregister();
        let (st, _) = http_request(
            &srv.sock_path,
            "DELETE",
            &format!("/v1/panes/{}?force=true", pane_id_str),
            None,
        );
        assert_eq!(st, 204);
    }

    #[test]
    fn pdu_send_key_down_and_paste_reclaim_saved_gui_size() {
        let srv = test_server();
        let _guard = srv.gui_lock.lock().unwrap();

        let create_body = serde_json::json!({
            "cols": 80,
            "rows": 24,
            "workspace": "agibot-pdu-key",
            "closeOnExit": false,
            "command": ["/bin/sh", "-c", "sleep 30"]
        })
        .to_string();
        let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
        assert_eq!(status, 201);
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pane_id_str = created["pane"]["id"].as_str().unwrap().to_string();
        let pane_id: PaneId = pane_id_str.parse().unwrap();

        let gui = MockGuiClient::register();
        let mut ws =
            TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id_str));
        let init = ws.recv_json().unwrap();
        ws.ack(init["seqno"].as_u64().unwrap());

        // Forced web resize stashes 80x24 and resizes pane to 110x35.
        ws.send_text(
            &serde_json::json!({"type": "resize", "cols": 110, "rows": 35, "force": true})
                .to_string(),
        );
        recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
            v["type"] == "frame" && v["full"] == true && v["cols"] == 110 && v["rows"] == 35
        });

        let (pdu_tx, pdu_rx) = smol::channel::unbounded();
        let mut handler = crate::sessionhandler::SessionHandler::new(
            crate::sessionhandler::PduSender::new(move |decoded| {
                let _ = pdu_tx.send_blocking(decoded);
                Ok(())
            }),
        );

        // SendMouseEvent must NOT reclaim saved_gui_size.
        let resp = send_session_pdu(
            &mut handler,
            codec::Pdu::SendMouseEvent(codec::SendMouseEvent {
                pane_id,
                event: wezterm_term::MouseEvent {
                    kind: wezterm_term::MouseEventKind::Move,
                    x: 1,
                    y: 1,
                    x_pixel_offset: 0,
                    y_pixel_offset: 0,
                    button: wezterm_term::MouseButton::None,
                    modifiers: wezterm_term::KeyModifiers::NONE,
                },
            }),
            1,
            &pdu_rx,
        );
        assert!(matches!(resp, codec::Pdu::UnitResponse(_)));
        let (_, body) = http_request(&srv.sock_path, "GET", "/v1/panes", None);
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pane = list["panes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == pane_id_str)
            .unwrap();
        assert_eq!(pane["cols"], 110);
        assert_eq!(pane["rows"], 35);

        // SendKeyDown immediately reclaims saved 80x24 size and notifies WS.
        let resp = send_session_pdu(
            &mut handler,
            codec::Pdu::SendKeyDown(codec::SendKeyDown {
                pane_id,
                event: termwiz::input::KeyEvent {
                    key: termwiz::input::KeyCode::Char('a'),
                    modifiers: termwiz::input::Modifiers::NONE,
                },
                input_serial: codec::InputSerial::empty(),
            }),
            2,
            &pdu_rx,
        );
        assert!(matches!(resp, codec::Pdu::UnitResponse(_)));
        recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
            v["type"] == "frame" && v["full"] == true && v["cols"] == 80 && v["rows"] == 24
        });

        // Forced web resize again to 115x32, then SendPaste also reclaims 80x24.
        ws.send_text(
            &serde_json::json!({"type": "resize", "cols": 115, "rows": 32, "force": true})
                .to_string(),
        );
        recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
            v["type"] == "frame" && v["full"] == true && v["cols"] == 115 && v["rows"] == 32
        });

        let resp = send_session_pdu(
            &mut handler,
            codec::Pdu::SendPaste(codec::SendPaste {
                pane_id,
                data: "hi".to_string(),
            }),
            3,
            &pdu_rx,
        );
        assert!(matches!(resp, codec::Pdu::UnitResponse(_)));
        recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
            v["type"] == "frame" && v["full"] == true && v["cols"] == 80 && v["rows"] == 24
        });

        drop(ws);
        gui.unregister();
        let (st, _) = http_request(
            &srv.sock_path,
            "DELETE",
            &format!("/v1/panes/{}?force=true", pane_id_str),
            None,
        );
        assert_eq!(st, 204);
    }

    #[test]
    fn forced_resize_split_protection_and_last_viewer_restore() {
        let srv = test_server();
        let _guard = srv.gui_lock.lock().unwrap();

        let create_body = serde_json::json!({
            "cols": 80,
            "rows": 24,
            "workspace": "agibot-split-multi",
            "closeOnExit": false,
            "command": ["/bin/sh", "-c", "sleep 30"]
        })
        .to_string();
        let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
        assert_eq!(status, 201);
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pane_id_str = created["pane"]["id"].as_str().unwrap().to_string();
        let pane_id: PaneId = pane_id_str.parse().unwrap();

        let gui = MockGuiClient::register();

        // Two WS viewers both force-resize the pane: restore only when the LAST disconnects.
        let mut ws1 =
            TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id_str));
        let init1 = ws1.recv_json().unwrap();
        ws1.ack(init1["seqno"].as_u64().unwrap());
        let mut ws2 =
            TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id_str));
        let init2 = ws2.recv_json().unwrap();
        ws2.ack(init2["seqno"].as_u64().unwrap());

        ws1.send_text(
            &serde_json::json!({"type": "resize", "cols": 110, "rows": 35, "force": true})
                .to_string(),
        );
        recv_ws_json_matching(&mut ws1, Duration::from_secs(5), |v| {
            v["type"] == "frame" && v["full"] == true && v["cols"] == 110 && v["rows"] == 35
        });

        ws2.send_text(
            &serde_json::json!({"type": "resize", "cols": 95, "rows": 28, "force": true})
                .to_string(),
        );
        recv_ws_json_matching(&mut ws2, Duration::from_secs(5), |v| {
            v["type"] == "frame" && v["full"] == true && v["cols"] == 95 && v["rows"] == 28
        });

        // First forced-fit viewer disconnects -> pane stays 95x28.
        drop(ws1);
        std::thread::sleep(Duration::from_millis(150));
        let (_, body) = http_request(&srv.sock_path, "GET", "/v1/panes", None);
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pane = list["panes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == pane_id_str)
            .unwrap();
        assert_eq!(pane["cols"], 95);
        assert_eq!(pane["rows"], 28);

        // Last forced-fit viewer disconnects -> restores original GUI 80x24 size.
        drop(ws2);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut restored = false;
        while Instant::now() < deadline {
            let (_, body) = http_request(&srv.sock_path, "GET", "/v1/panes", None);
            let list: serde_json::Value = serde_json::from_str(&body).unwrap();
            if let Some(p) = list["panes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["id"] == pane_id_str)
            {
                if p["cols"] == 80 && p["rows"] == 24 {
                    restored = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(restored, "expected 80x24 restore after last forced-fit viewer disconnected");

        // Now split the tab so it has 2 panes -> forced resize while shared must be refused!
        let sibling_id = smol::block_on(run_on_main_thread(move || async move {
            let mux = Mux::get();
            let (_, _, tab_id) = mux
                .resolve_pane_id(pane_id)
                .ok_or_else(|| anyhow!("missing tab"))?;
            let tab = mux.get_tab(tab_id).ok_or_else(|| anyhow!("missing tab"))?;
            let domain = mux.default_domain();
            let mut cb = CommandBuilder::from_argv(vec![
                "/bin/sh".into(),
                "-c".into(),
                "sleep 30".into(),
            ]);
            cb.cwd("/tmp");
            let sibling = domain
                .spawn_pane(
                    TerminalSize {
                        rows: 24,
                        cols: 40,
                        pixel_width: 0,
                        pixel_height: 0,
                        dpi: 96,
                    },
                    Some(cb),
                    Some("/tmp".to_string()),
                )
                .await?;
            let sibling_id = sibling.pane_id();
            tab.split_and_insert(
                0,
                mux::tab::SplitRequest {
                    direction: mux::tab::SplitDirection::Horizontal,
                    target_is_second: true,
                    top_level: false,
                    size: mux::tab::SplitSize::Percent(50),
                },
                Arc::clone(&sibling),
            )?;
            mux.add_pane(&sibling)?;
            assert_eq!(tab.iter_panes_ignoring_zoom().len(), 2);
            Ok(sibling_id)
        }))
        .unwrap();

        let mut ws3 =
            TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id_str));
        let init3 = ws3.recv_json().unwrap();
        ws3.ack(init3["seqno"].as_u64().unwrap());
        let pre_cols = init3["cols"].as_u64().unwrap();
        let pre_rows = init3["rows"].as_u64().unwrap();

        ws3.send_text(
            &serde_json::json!({"type": "resize", "cols": 120, "rows": 40, "force": true})
                .to_string(),
        );
        let refused_shared =
            recv_ws_json_matching(&mut ws3, Duration::from_secs(5), |v| v["type"] == "shared");
        assert_eq!(refused_shared["sharedWithGui"], true);
        let refused_frame = recv_ws_json_matching(&mut ws3, Duration::from_secs(5), |v| {
            v["type"] == "frame" && v["full"] == true
        });
        assert_eq!(refused_frame["cols"].as_u64().unwrap(), pre_cols);
        assert_eq!(refused_frame["rows"].as_u64().unwrap(), pre_rows);

        drop(ws3);
        gui.unregister();
        let (st, _) = http_request(
            &srv.sock_path,
            "DELETE",
            &format!("/v1/panes/{}?force=true", sibling_id),
            None,
        );
        assert_eq!(st, 204);
        let (st, _) = http_request(
            &srv.sock_path,
            "DELETE",
            &format!("/v1/panes/{}?force=true", pane_id_str),
            None,
        );
        assert_eq!(st, 204);
    }

    fn http_request_raw(
        sock_path: &Path,
        method: &str,
        target: &str,
        body: Option<&[u8]>,
    ) -> (u16, HashMap<String, String>, Vec<u8>) {
        let mut stream = UnixStream::connect(sock_path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let body_bytes = body.unwrap_or(&[]);
        let req = format!(
            "{} {} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            method,
            target,
            body_bytes.len()
        );
        stream.write_all(req.as_bytes()).unwrap();
        if !body_bytes.is_empty() {
            stream.write_all(body_bytes).unwrap();
        }
        stream.flush().unwrap();

        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).unwrap();
        let split = find_header_end(&resp).expect("valid HTTP response");
        let header_str = std::str::from_utf8(&resp[..split]).unwrap();
        let mut lines = header_str.lines();
        let status: u16 = lines
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        (status, headers, resp[split..].to_vec())
    }

    #[test]
    fn wire_run_ext_undercurl_underline_color_and_hyperlink() {
        let srv = test_server();
        let create_body = serde_json::json!({
            "cols": 80,
            "rows": 24,
            "workspace": "agibot-run-ext",
            "closeOnExit": false,
            "command": ["/bin/bash", "--norc", "--noprofile", "-i"]
        })
        .to_string();
        let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
        assert_eq!(status, 201);
        let pane_id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["pane"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
        let init = ws.recv_json().unwrap();
        ws.ack(init["seqno"].as_u64().unwrap());

        // Emit plain text + curly underline + truecolor underline color + OSC 8 hyperlink (ASCII & wide).
        ws.send_json(&serde_json::json!({
            "type": "text",
            "data": "printf 'PLAIN \\033[4:3m\\033[58:2::255:0:128m\\033]8;;https://example.com/doc\\007LINK漢\\033]8;;\\007\\033[0m\\n'\n"
        }));

        let expected_uc = 0x0100_0000i64 | (255i64 << 16) | 128i64;
        let mut saw_plain = false;
        let mut saw_styled_ascii = false;
        let mut saw_styled_wide = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !(saw_plain && saw_styled_ascii && saw_styled_wide) {
            let v = ws.recv_json().unwrap();
            if v["type"] != "frame" {
                continue;
            }
            ws.ack(v["seqno"].as_u64().unwrap());
            if let Some(changed) = v["changed"].as_array() {
                for row in changed {
                    let row_arr = row.as_array().unwrap();
                    // Plain rows have no 4th images element.
                    assert_eq!(row_arr.len(), 3, "expected 3-tuple WireRow without images");
                    if let Some(runs) = row_arr[2].as_array() {
                        for run in runs {
                            let arr = run.as_array().unwrap();
                            if arr.len() == 4
                                && arr[0].as_str().is_some_and(|s| s.contains("PLAIN"))
                            {
                                saw_plain = true;
                            }
                            if arr.len() == 5
                                && arr[0].as_str() == Some("LINK")
                                && arr[4].is_object()
                            {
                                let flags = arr[3].as_u64().unwrap();
                                assert_ne!(flags & u64::from(mux::localpane::STYLE_UNDERLINE), 0);
                                let ext = arr[4].as_object().unwrap();
                                assert_eq!(ext.get("u").and_then(|x| x.as_u64()), Some(3));
                                assert_eq!(
                                    ext.get("uc").and_then(|x| x.as_i64()),
                                    Some(expected_uc)
                                );
                                assert_eq!(
                                    ext.get("h").and_then(|x| x.as_str()),
                                    Some("https://example.com/doc")
                                );
                                saw_styled_ascii = true;
                            }
                            if arr.len() == 6
                                && arr[0].as_str() == Some("漢")
                                && arr[4].as_u64() == Some(2)
                                && arr[5].is_object()
                            {
                                let ext = arr[5].as_object().unwrap();
                                assert_eq!(ext.get("u").and_then(|x| x.as_u64()), Some(3));
                                assert_eq!(
                                    ext.get("h").and_then(|x| x.as_str()),
                                    Some("https://example.com/doc")
                                );
                                saw_styled_wide = true;
                            }
                        }
                    }
                }
            }
        }

        assert!(saw_plain, "expected plain 4-tuple run with zero overhead");
        assert!(saw_styled_ascii, "expected StyledText 5-tuple with WireRunExt");
        assert!(saw_styled_wide, "expected StyledCell 6-tuple with WireRunExt");

        drop(ws);
        let (st, _) = http_request(
            &srv.sock_path,
            "DELETE",
            &format!("/v1/panes/{}?force=true", pane_id),
            None,
        );
        assert_eq!(st, 204);
    }

    #[test]
    fn inline_image_placement_and_http_image_endpoint() {
        let srv = test_server();
        // Omit pixelWidth/pixelHeight to verify default cols*8 x rows*16 spawn fix.
        let create_body = serde_json::json!({
            "cols": 80,
            "rows": 24,
            "workspace": "agibot-images",
            "closeOnExit": false,
            "command": ["/bin/bash", "--norc", "--noprofile", "-i"]
        })
        .to_string();
        let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
        assert_eq!(status, 201);
        let pane_id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["pane"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
        let init = ws.recv_json().unwrap();
        ws.ack(init["seqno"].as_u64().unwrap());

        // 2x2 solid red RGBA8 image via Kitty graphics protocol spanning 2 cols x 1 row.
        let rgba: Vec<u8> = vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255,
        ];
        let b64 = BASE64_STANDARD.encode(&rgba);
        let cmd = format!(
            "printf '\\033_Ga=T,i=42,p=7,f=32,s=2,v=2,c=2,r=1;{}\\033\\\\\\n'\n",
            b64
        );
        ws.send_json(&serde_json::json!({ "type": "text", "data": cmd }));

        let mut image_hash: Option<String> = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && image_hash.is_none() {
            let v = ws.recv_json().unwrap();
            if v["type"] != "frame" {
                continue;
            }
            ws.ack(v["seqno"].as_u64().unwrap());
            if let Some(changed) = v["changed"].as_array() {
                for row in changed {
                    let row_arr = row.as_array().unwrap();
                    if row_arr.len() == 4 {
                        if let Some(imgs) = row_arr[3].as_array() {
                            for img in imgs {
                                if img["imageId"].as_u64() == Some(42) {
                                    assert_eq!(img["placementId"].as_u64(), Some(7));
                                    assert_eq!(img["cols"].as_u64(), Some(2));
                                    let h = img["hash"].as_str().unwrap().to_string();
                                    assert_eq!(h.len(), 64);
                                    image_hash = Some(h);
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
        let hash = image_hash.expect("expected 4-tuple WireRow with coalesced WireRowImage");

        // Fetch the image over HTTP and verify PNG payload + private cache headers.
        let (st, hdrs, bytes) =
            http_request_raw(&srv.sock_path, "GET", &format!("/v1/images/{}", hash), None);
        assert_eq!(st, 200);
        assert_eq!(
            hdrs.get("content-type").map(|s| s.as_str()),
            Some("image/png")
        );
        assert_eq!(
            hdrs.get("cache-control").map(|s| s.as_str()),
            Some("private, max-age=3600")
        );
        assert!(
            bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            "expected valid PNG header, got {} bytes",
            bytes.len()
        );

        // Invalid hash -> 400; unknown valid hash -> 404.
        let (st_bad, _) = http_request(&srv.sock_path, "GET", "/v1/images/not-valid-hex", None);
        assert_eq!(st_bad, 400);
        let (st_miss, _) = http_request(
            &srv.sock_path,
            "GET",
            &format!("/v1/images/{}", "0".repeat(64)),
            None,
        );
        assert_eq!(st_miss, 404);

        drop(ws);
        let (st, _) = http_request(
            &srv.sock_path,
            "DELETE",
            &format!("/v1/panes/{}?force=true", pane_id),
            None,
        );
        assert_eq!(st, 204);
    }

    #[test]
    fn ws_bell_and_live_cwd_in_frame() {
        let srv = test_server();
        let create_body = serde_json::json!({
            "cols": 80,
            "rows": 24,
            "cwd": "/tmp",
            "workspace": "agibot-bell-cwd",
            "closeOnExit": false,
            "command": ["/bin/bash", "--norc", "--noprofile", "-i"]
        })
        .to_string();
        let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
        assert_eq!(status, 201);
        let pane_id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["pane"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
        let init = ws.recv_json().unwrap();
        assert_eq!(init["type"], "frame");
        assert_eq!(
            init["cwd"].as_str().map(|s| s.trim_end_matches('/')),
            Some("/tmp")
        );
        ws.ack(init["seqno"].as_u64().unwrap());

        // Trigger BEL and OSC 7 CWD update.
        ws.send_json(&serde_json::json!({
            "type": "text",
            "data": "printf '\\007\\033]7;file://localhost/var/tmp\\007'\n"
        }));

        let mut saw_bell = false;
        let mut saw_new_cwd = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !(saw_bell && saw_new_cwd) {
            let v = ws.recv_json().unwrap();
            if v["type"] == "bell" {
                saw_bell = true;
            } else if v["type"] == "frame" {
                ws.ack(v["seqno"].as_u64().unwrap());
                if v["cwd"].as_str() == Some("/var/tmp") {
                    saw_new_cwd = true;
                }
            }
        }
        assert!(saw_bell, "expected WS bell event on Alert::Bell");
        assert!(saw_new_cwd, "expected WS frame with updated cwd /var/tmp");

        drop(ws);
        let (st, _) = http_request(
            &srv.sock_path,
            "DELETE",
            &format!("/v1/panes/{}?force=true", pane_id),
            None,
        );
        assert_eq!(st, 204);
    }

    #[test]
    fn pane_search_endpoint() {
        let srv = test_server();
        let create_body = serde_json::json!({
            "cols": 80,
            "rows": 10,
            "workspace": "agibot-search",
            "closeOnExit": false,
            "command": ["/bin/sh", "-c", "printf 'NeedleOne\\n'; for i in 1 2 3 4 5 6 7 8 9 10 11 12; do echo filler_$i; done; printf 'needleTwo regex9876\\nNEEDLEthree\\nSEARCH_READY\\n'; sleep 30"]
        })
        .to_string();
        let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
        assert_eq!(status, 201);
        let pane_id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["pane"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        // Wait for output to appear.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (st, txt_body) = http_request(
                &srv.sock_path,
                "GET",
                &format!("/v1/panes/{}/text?scope=all", pane_id),
                None,
            );
            assert_eq!(st, 200);
            if txt_body.contains("SEARCH_READY") {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for search output");
            std::thread::sleep(Duration::from_millis(25));
        }

        // Case-insensitive search across scrollback + screen.
        let (st, body) = http_request(
            &srv.sock_path,
            "GET",
            &format!("/v1/panes/{}/search?q=needle", pane_id),
            None,
        );
        assert_eq!(st, 200);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        let matches = json["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 3, "expected 3 case-insensitive matches: {json}");
        for m in matches {
            assert!(m["stableRow"].is_i64());
            assert_eq!(m["startCol"].as_u64(), Some(0));
            assert_eq!(m["endCol"].as_u64(), Some(6));
        }

        // Case-sensitive search.
        let (st, body) = http_request(
            &srv.sock_path,
            "GET",
            &format!("/v1/panes/{}/search?q=Needle&case=true", pane_id),
            None,
        );
        assert_eq!(st, 200);
        let matches = serde_json::from_str::<serde_json::Value>(&body).unwrap()["matches"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(matches.len(), 1);

        // Regex search.
        let (st, body) = http_request(
            &srv.sock_path,
            "GET",
            &format!("/v1/panes/{}/search?q=regex%5B0-9%5D%2B&regex=true", pane_id),
            None,
        );
        assert_eq!(st, 200);
        let matches = serde_json::from_str::<serde_json::Value>(&body).unwrap()["matches"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0]["startCol"].as_u64(), Some(10));
        assert_eq!(matches[0]["endCol"].as_u64(), Some(19));

        // Form-encoded multi-word search (`+` decoded as space, like URLSearchParams).
        let (st, body) = http_request(
            &srv.sock_path,
            "GET",
            &format!("/v1/panes/{}/search?q=needleTwo+regex9876", pane_id),
            None,
        );
        assert_eq!(st, 200);
        let matches = serde_json::from_str::<serde_json::Value>(&body).unwrap()["matches"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0]["startCol"].as_u64(), Some(0));
        assert_eq!(matches[0]["endCol"].as_u64(), Some(19));

        // Limit enforcement.
        let (st, body) = http_request(
            &srv.sock_path,
            "GET",
            &format!("/v1/panes/{}/search?q=filler_&limit=2", pane_id),
            None,
        );
        assert_eq!(st, 200);
        let matches = serde_json::from_str::<serde_json::Value>(&body).unwrap()["matches"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(matches.len(), 2);

        // Error cases: missing q, invalid regex, missing pane.
        let (st, _) = http_request(
            &srv.sock_path,
            "GET",
            &format!("/v1/panes/{}/search", pane_id),
            None,
        );
        assert_eq!(st, 400);
        let (st, _) = http_request(
            &srv.sock_path,
            "GET",
            &format!("/v1/panes/{}/search?q=%5B&regex=true", pane_id),
            None,
        );
        assert_eq!(st, 400);
        let (st, _) = http_request(&srv.sock_path, "GET", "/v1/panes/999999/search?q=abc", None);
        assert_eq!(st, 404);

        let (st, _) = http_request(
            &srv.sock_path,
            "DELETE",
            &format!("/v1/panes/{}?force=true", pane_id),
            None,
        );
        assert_eq!(st, 204);
    }

    #[test]
    fn tree_endpoint_enumerates_workspaces_windows_tabs_and_panes() {
        let srv = test_server();
        let create_body = serde_json::json!({
            "cols": 90,
            "rows": 30,
            "cwd": "/tmp",
            "workspace": "agibot-tree-test",
            "closeOnExit": false,
            "command": ["/bin/sh", "-c", "sleep 30"]
        })
        .to_string();
        let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
        assert_eq!(status, 201);
        let pane_id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["pane"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        let (st, tree_body) = http_request(&srv.sock_path, "GET", "/v1/tree", None);
        assert_eq!(st, 200);
        let tree: serde_json::Value = serde_json::from_str(&tree_body).unwrap();
        let ws = tree["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["name"] == "agibot-tree-test")
            .expect("workspace agibot-tree-test in /v1/tree");
        let mut found_pane = None;
        for win in ws["windows"].as_array().unwrap() {
            assert!(win["id"].is_string());
            for tab in win["tabs"].as_array().unwrap() {
                assert!(tab["id"].is_string());
                assert!(tab["title"].is_string());
                for p in tab["panes"].as_array().unwrap() {
                    if p["id"] == pane_id {
                        found_pane = Some(p.clone());
                    }
                }
            }
        }
        let p = found_pane.expect("pane present in /v1/tree");
        assert_eq!(p["cols"].as_u64(), Some(90));
        assert_eq!(p["rows"].as_u64(), Some(30));
        assert_eq!(p["isActive"].as_bool(), Some(true));
        assert_eq!(p["local"].as_bool(), Some(true));
        assert_eq!(
            p["cwd"].as_str().map(|s| s.trim_end_matches('/')),
            Some("/tmp")
        );
        assert!(p.get("foreground").is_some());

        let (st, _) = http_request(
            &srv.sock_path,
            "DELETE",
            &format!("/v1/panes/{}?force=true", pane_id),
            None,
        );
        assert_eq!(st, 204);
    }

    #[test]
    fn pane_input_endpoint_text_submit_and_key() {
        let srv = test_server();
        let create_body = serde_json::json!({
            "cols": 80,
            "rows": 24,
            "workspace": "agibot-input-api",
            "closeOnExit": false,
            "command": ["/bin/bash", "--norc", "--noprofile", "-i"]
        })
        .to_string();
        let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
        assert_eq!(status, 201);
        let pane_id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["pane"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        // Validation errors.
        let (st, _) = http_request(
            &srv.sock_path,
            "POST",
            &format!("/v1/panes/{}/input", pane_id),
            Some("{}"),
        );
        assert_eq!(st, 400);
        let (st, _) = http_request(
            &srv.sock_path,
            "POST",
            &format!("/v1/panes/{}/input", pane_id),
            Some(r#"{"key":"NoSuchKeyName"}"#),
        );
        assert_eq!(st, 400);
        let (st, _) = http_request(
            &srv.sock_path,
            "POST",
            "/v1/panes/999999/input",
            Some(r#"{"text":"hi"}"#),
        );
        assert_eq!(st, 404);

        // Send text + submit=true and verify output + userInputSent.
        let (st, resp) = http_request(
            &srv.sock_path,
            "POST",
            &format!("/v1/panes/{}/input", pane_id),
            Some(r#"{"text":"echo INPUT_API_OK","submit":true}"#),
        );
        assert_eq!(st, 200);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&resp).unwrap()["ok"], true);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (_, txt) = http_request(
                &srv.sock_path,
                "GET",
                &format!("/v1/panes/{}/text", pane_id),
                None,
            );
            if txt.contains("INPUT_API_OK") {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for INPUT_API_OK");
            std::thread::sleep(Duration::from_millis(25));
        }

        let (_, list_body) = http_request(&srv.sock_path, "GET", "/v1/panes", None);
        let list: serde_json::Value = serde_json::from_str(&list_body).unwrap();
        let pane_info = list["panes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == pane_id)
            .unwrap();
        assert_eq!(pane_info["userInputSent"], true);

        // Start sleep 30, interrupt with Ctrl+C via key input, then verify shell responds.
        let (st, _) = http_request(
            &srv.sock_path,
            "POST",
            &format!("/v1/panes/{}/input", pane_id),
            Some(r#"{"text":"sleep 30","submit":true}"#),
        );
        assert_eq!(st, 200);
        std::thread::sleep(Duration::from_millis(150));

        let (st, resp) = http_request(
            &srv.sock_path,
            "POST",
            &format!("/v1/panes/{}/input", pane_id),
            Some(r#"{"key":"c","ctrl":true}"#),
        );
        assert_eq!(st, 200);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&resp).unwrap()["ok"], true);

        let (st, _) = http_request(
            &srv.sock_path,
            "POST",
            &format!("/v1/panes/{}/input", pane_id),
            Some(r#"{"text":"echo AFTER_CTRL_C_API","submit":true}"#),
        );
        assert_eq!(st, 200);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (_, txt) = http_request(
                &srv.sock_path,
                "GET",
                &format!("/v1/panes/{}/text", pane_id),
                None,
            );
            if txt.contains("AFTER_CTRL_C_API") {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for AFTER_CTRL_C_API");
            std::thread::sleep(Duration::from_millis(25));
        }

        let (st, _) = http_request(
            &srv.sock_path,
            "DELETE",
            &format!("/v1/panes/{}?force=true", pane_id),
            None,
        );
        assert_eq!(st, 204);
    }

    #[test]
    fn parse_query_string_decodes_form_plus_and_percent() {
        let q = parse_query_string("q=hello+world&expr=a%2Bb+c&k+1=v%202");
        assert_eq!(q.get("q").map(String::as_str), Some("hello world"));
        assert_eq!(q.get("expr").map(String::as_str), Some("a+b c"));
        assert_eq!(q.get("k 1").map(String::as_str), Some("v 2"));
    }

    #[test]
    fn create_pane_rejects_pixel_dimensions_above_u16_max() {
        let srv = test_server();
        let bad_w = serde_json::json!({
            "cols": 80,
            "rows": 24,
            "pixelWidth": 65536
        })
        .to_string();
        let (st, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&bad_w));
        assert_eq!(st, 400, "expected 400 for pixelWidth > u16::MAX, got {body}");

        let bad_h = serde_json::json!({
            "cols": 80,
            "rows": 24,
            "pixelHeight": 70000
        })
        .to_string();
        let (st, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&bad_h));
        assert_eq!(st, 400, "expected 400 for pixelHeight > u16::MAX, got {body}");
    }
}

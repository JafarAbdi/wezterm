use super::http::ParsedHttpRequest;
use super::input::{map_dom_key, map_mouse_event};
use super::{
    is_shared_with_gui, run_on_main_thread, MAX_TERMINAL_COLS, MAX_TERMINAL_ROWS,
    MIN_TERMINAL_COLS, MIN_TERMINAL_ROWS,
};
use anyhow::anyhow;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use futures::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use futures::FutureExt;
use mux::localpane::{ApiViewerEvent, LocalPane};
use mux::pane::{Pane, PaneId};
use mux::wire::{PaletteOverrides, PaneRenderDelta, ViewportSignature, WireCursor, WireRow};
use mux::{Mux, MuxNotification};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::Arc;
use termwiz::surface::SequenceNo;
use wezterm_term::{Alert, ClipboardSelection, StableRowIndex, TerminalSize};
use wezterm_uds::UnixStream;

const MAX_WS_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_IN_FLIGHT_FRAMES: usize = 2;
const INITIAL_SCROLLBACK_PREFETCH_ROWS: usize = 64;
const MAX_GET_LINES_COUNT: usize = 256;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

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

pub(super) fn websocket_key(req: &ParsedHttpRequest) -> Option<&str> {
    let has_token = |name: &str, token: &str| {
        req.headers.get(name).is_some_and(|value| {
            value
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case(token))
        })
    };
    if !has_token("upgrade", "websocket") || !has_token("connection", "upgrade") {
        return None;
    }
    req.headers.get("sec-websocket-key").map(String::as_str)
}

pub(super) fn compute_ws_accept(key: &str) -> String {
    let mut input = Vec::with_capacity(key.len() + WS_GUID.len());
    input.extend_from_slice(key.trim().as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    let digest = openssl::sha::sha1(&input);
    BASE64_STANDARD.encode(digest)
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

pub(super) async fn handle_pane_websocket(
    mut stream: smol::Async<UnixStream>,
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

    let Some(shared_with_gui) = run_on_main_thread(move || async move {
        let mux = Mux::get();
        // DELETE may have completed between the upgrade and viewer registration.
        if mux.get_pane(pane_id).is_none() {
            return Ok(None);
        }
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
        Ok(Some(is_shared_with_gui(&mux)))
    })
    .await?
    else {
        return write_ws_close(&mut stream, 1000, "closed").await;
    };

    let (read_half, mut write_half) = stream.split();

    // Send initial full frame immediately.
    let initial_delta = local.render_delta_checked(None, None, true);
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
        loop {
            let msg = match reader.read_message().await {
                Ok(msg) => msg,
                Err(ReadError::Disconnected) => break,
                Err(ReadError::Protocol) => WsMessage::Close(1002u16.to_be_bytes().to_vec()),
                Err(ReadError::InvalidUtf8) => WsMessage::Close(1007u16.to_be_bytes().to_vec()),
                Err(ReadError::TooLarge) => WsMessage::Close(1009u16.to_be_bytes().to_vec()),
            };
            let is_close = matches!(msg, WsMessage::Close(_));
            if client_tx.send(msg).await.is_err() || is_close {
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
                    let viewer_pane = Arc::clone(&pane);
                    let shared = run_on_main_thread(move || async move {
                        let shared = is_shared_with_gui(&Mux::get());
                        if last_shared && !shared {
                            let local = viewer_pane.downcast_ref::<LocalPane>().expect("verified LocalPane");
                            local.clear_saved_gui_size();
                            if used_forced_fit {
                                local.remove_forced_fit_viewer();
                            }
                        }
                        Ok(shared)
                    }).await?;
                    if shared == last_shared {
                        continue;
                    }
                    if !shared {
                        used_forced_fit = false;
                    }
                    last_shared = shared;
                    last_state.shared_with_gui = shared;
                    send_ws_json(&mut write_half, &WsServerMessage::Shared { shared_with_gui: shared }).await?;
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

pub(super) const WS_OPCODE_CONT: u8 = 0x0;
pub(super) const WS_OPCODE_TEXT: u8 = 0x1;
const WS_OPCODE_BINARY: u8 = 0x2;
pub(super) const WS_OPCODE_CLOSE: u8 = 0x8;
pub(super) const WS_OPCODE_PING: u8 = 0x9;
const WS_OPCODE_PONG: u8 = 0xA;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum WsMessage {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close(Vec<u8>),
}

#[derive(Debug)]
pub(super) enum ReadError {
    Disconnected,
    Protocol,
    InvalidUtf8,
    TooLarge,
}

impl From<std::io::Error> for ReadError {
    fn from(_: std::io::Error) -> Self {
        Self::Disconnected
    }
}

pub(super) struct WsFrameReader<R> {
    reader: futures::io::Chain<futures::io::Cursor<Vec<u8>>, R>,
    fragment: Option<(u8, Vec<u8>)>,
}

impl<R: AsyncRead + Unpin> WsFrameReader<R> {
    pub(super) fn new(reader: R, initial: Vec<u8>) -> Self {
        Self {
            reader: futures::io::Cursor::new(initial).chain(reader),
            fragment: None,
        }
    }

    async fn read_raw_frame(&mut self) -> Result<(bool, u8, Vec<u8>), ReadError> {
        let mut hdr = [0; 2];
        self.reader.read_exact(&mut hdr).await?;
        let fin = hdr[0] & 0x80 != 0;
        let opcode = hdr[0] & 0x0f;
        let masked = hdr[1] & 0x80 != 0;
        let len = hdr[1] & 0x7f;
        if !masked
            || hdr[0] & 0x70 != 0
            || (opcode >= 8 && (!fin || len > 125))
            || (opcode == WS_OPCODE_CLOSE && len == 1)
        {
            return Err(ReadError::Protocol);
        }
        match opcode {
            WS_OPCODE_CONT if self.fragment.is_some() => (),
            WS_OPCODE_TEXT | WS_OPCODE_BINARY if self.fragment.is_none() => (),
            WS_OPCODE_PING | WS_OPCODE_PONG | WS_OPCODE_CLOSE => (),
            _ => return Err(ReadError::Protocol),
        }
        let payload_len = match len {
            126 => {
                let mut bytes = [0; 2];
                self.reader.read_exact(&mut bytes).await?;
                let n = u16::from_be_bytes(bytes);
                if n < 126 {
                    return Err(ReadError::Protocol);
                }
                u64::from(n)
            }
            127 => {
                let mut bytes = [0; 8];
                self.reader.read_exact(&mut bytes).await?;
                let n = u64::from_be_bytes(bytes);
                if n <= u16::MAX as u64 || n > i64::MAX as u64 {
                    return Err(ReadError::Protocol);
                }
                n
            }
            n => u64::from(n),
        };
        let buffered = if opcode == WS_OPCODE_CONT {
            self.fragment.as_ref().map_or(0, |(_, data)| data.len())
        } else {
            0
        };
        if payload_len > (MAX_WS_MESSAGE_BYTES - buffered) as u64 {
            return Err(ReadError::TooLarge);
        }
        let mut mask = [0; 4];
        self.reader.read_exact(&mut mask).await?;
        let mut payload = vec![0; payload_len as usize];
        self.reader.read_exact(&mut payload).await?;
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
        Ok((fin, opcode, payload))
    }

    pub(super) async fn read_message(&mut self) -> Result<WsMessage, ReadError> {
        loop {
            let (fin, opcode, payload) = self.read_raw_frame().await?;
            let (opcode, data) = match opcode {
                WS_OPCODE_PING => return Ok(WsMessage::Ping(payload)),
                WS_OPCODE_PONG => return Ok(WsMessage::Pong(payload)),
                WS_OPCODE_CLOSE => {
                    if let Some(reason) = payload.get(2..) {
                        std::str::from_utf8(reason).map_err(|_| ReadError::InvalidUtf8)?;
                    }
                    return Ok(WsMessage::Close(payload));
                }
                WS_OPCODE_CONT => {
                    let (kind, mut data) = self.fragment.take().ok_or(ReadError::Protocol)?;
                    data.extend_from_slice(&payload);
                    (kind, data)
                }
                _ => (opcode, payload),
            };
            if !fin {
                self.fragment = Some((opcode, data));
                continue;
            }
            return if opcode == WS_OPCODE_TEXT {
                String::from_utf8(data)
                    .map(WsMessage::Text)
                    .map_err(|_| ReadError::InvalidUtf8)
            } else {
                Ok(WsMessage::Binary(data))
            };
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

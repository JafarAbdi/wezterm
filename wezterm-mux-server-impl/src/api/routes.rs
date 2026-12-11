use super::http::{
    read_http_request, write_binary_response, write_empty_response, write_error,
    write_json_response, ParsedHttpRequest,
};
use super::input::map_dom_key;
use super::ws::{compute_ws_accept, handle_pane_websocket, websocket_key};
use super::{
    is_shared_with_gui, run_on_main_thread, ApiSearchMatch, ApiSemanticZone, ConflictBody,
    CreatePaneRequest, HealthBody, PaneCreatedBody, PaneInfo, PaneInputRequest, PaneTextBody,
    PanesListBody, SearchResponseBody, TreeBody, TreePane, TreeTab, TreeWindow, TreeWorkspace,
    MAX_TERMINAL_COLS, MAX_TERMINAL_ROWS, MIN_TERMINAL_COLS, MIN_TERMINAL_ROWS,
};
use futures::io::AsyncWriteExt;
use mux::localpane::{file_url_to_local_path, ForegroundJob, LocalPane};
use mux::pane::{CachePolicy, Pane, PaneId, Pattern};
use mux::tab::Tab;
use mux::wire::lookup_wire_image;
use mux::Mux;
use portable_pty::cmdbuilder::CommandBuilder;
use std::sync::Arc;
use wezterm_term::{SemanticType, StableRowIndex, TerminalSize};
use wezterm_uds::UnixStream;

type Stream = smol::Async<UnixStream>;

const DEFAULT_SEARCH_LIMIT: usize = 200;
const MAX_SEARCH_LIMIT: usize = 1000;
const DEFAULT_TERMINAL_COLS: usize = 80;
const DEFAULT_TERMINAL_ROWS: usize = 24;

pub(super) async fn handle_connection(stream: UnixStream) -> anyhow::Result<()> {
    let mut stream = smol::Async::new(stream)?;
    let req = match read_http_request(&mut stream).await {
        Ok(Some(req)) => req,
        Ok(None) => return Ok(()),
        Err(err) => return write_error(&mut stream, err.status, err.message).await,
    };
    let segments: Vec<_> = req.path.split('/').filter(|s| !s.is_empty()).collect();
    let method = req.method.as_str();
    match (method, segments.as_slice()) {
        ("GET", ["v1", "health"]) => {
            write_json_response(&mut stream, 200, &HealthBody { ok: true }).await
        }
        ("GET", ["v1", "tree"]) => tree(&mut stream).await,
        ("GET", ["v1", "images", hash]) => image(&mut stream, hash).await,
        ("GET", ["v1", "panes"]) => list_panes(&mut stream).await,
        ("POST", ["v1", "panes"]) => create_pane(&mut stream, &req).await,
        (_, ["v1", "panes", id, rest @ ..]) => {
            let Ok(id) = id.parse::<PaneId>() else {
                return write_error(&mut stream, 400, "invalid pane id").await;
            };
            match (method, rest) {
                ("DELETE", []) => delete_pane(&mut stream, id, &req).await,
                ("GET", ["text"]) => pane_text(&mut stream, id, &req).await,
                ("GET", ["search"]) => search(&mut stream, id, &req).await,
                ("POST", ["input"]) => input(&mut stream, id, &req).await,
                ("GET", ["ws"]) => upgrade(stream, id, req).await,
                _ => not_found(&mut stream, &req).await,
            }
        }
        _ => not_found(&mut stream, &req).await,
    }
}

async fn not_found(stream: &mut Stream, req: &ParsedHttpRequest) -> anyhow::Result<()> {
    write_error(
        stream,
        404,
        format!("not found: {} {}", req.method, req.path),
    )
    .await
}

async fn pane_not_found(stream: &mut Stream, pane_id: PaneId) -> anyhow::Result<()> {
    write_error(stream, 404, format!("pane {pane_id} not found")).await
}

async fn lookup_pane(pane_id: PaneId) -> anyhow::Result<Option<Arc<dyn Pane>>> {
    run_on_main_thread(move || async move { Ok(Mux::get().get_pane(pane_id)) }).await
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

async fn tree(stream: &mut Stream) -> anyhow::Result<()> {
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
    write_json_response(stream, 200, &tree).await
}

async fn image(stream: &mut Stream, hash_str: &str) -> anyhow::Result<()> {
    let Ok(hash_bytes) = <[u8; 32] as hex::FromHex>::from_hex(hash_str) else {
        return write_error(stream, 400, "invalid image hash; expected 64-char hex").await;
    };
    let Some(img) = lookup_wire_image(&hash_bytes) else {
        return write_error(stream, 404, format!("image {hash_str} not found")).await;
    };
    match smol::unblock(move || img.encode_for_http()).await {
        Ok((bytes, mime)) => {
            write_binary_response(
                stream,
                200,
                mime,
                "Cache-Control: private, max-age=3600\r\n",
                &bytes,
            )
            .await
        }
        Err(err) => write_error(stream, 500, format!("failed to encode image: {err}")).await,
    }
}

async fn list_panes(stream: &mut Stream) -> anyhow::Result<()> {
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
    write_json_response(stream, 200, &PanesListBody { panes }).await
}

async fn create_pane(stream: &mut Stream, req: &ParsedHttpRequest) -> anyhow::Result<()> {
    let payload: CreatePaneRequest = if req.body.is_empty() {
        CreatePaneRequest::default()
    } else {
        match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(err) => return write_error(stream, 400, format!("invalid JSON body: {err}")).await,
        }
    };

    let cols = payload.cols.unwrap_or(DEFAULT_TERMINAL_COLS);
    let rows = payload.rows.unwrap_or(DEFAULT_TERMINAL_ROWS);
    if !(MIN_TERMINAL_COLS..=MAX_TERMINAL_COLS).contains(&cols)
        || !(MIN_TERMINAL_ROWS..=MAX_TERMINAL_ROWS).contains(&rows)
    {
        return write_error(
            stream,
            400,
            format!(
                "cols/rows must be in {}..={} / {}..={}",
                MIN_TERMINAL_COLS, MAX_TERMINAL_COLS, MIN_TERMINAL_ROWS, MAX_TERMINAL_ROWS
            ),
        )
        .await;
    }

    if payload
        .pixel_width
        .is_some_and(|v| v > usize::from(u16::MAX))
        || payload
            .pixel_height
            .is_some_and(|v| v > usize::from(u16::MAX))
    {
        return write_error(
            stream,
            400,
            format!("pixelWidth/pixelHeight must be <= {}", u16::MAX),
        )
        .await;
    }

    let workspace = payload
        .workspace
        .filter(|w| !w.trim().is_empty())
        .unwrap_or_else(|| "agibot".to_string());
    let close_on_exit = payload.close_on_exit.unwrap_or(true);
    let cwd = payload.cwd.filter(|c| !c.trim().is_empty());
    let command_argv = payload.command;
    let pixel_width = payload
        .pixel_width
        .filter(|&v| v >= cols)
        .unwrap_or(cols * 8);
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
        Ok(pane) => write_json_response(stream, 201, &PaneCreatedBody { pane }).await,
        Err(err) => write_error(stream, 500, format!("{err:#}")).await,
    }
}

async fn delete_pane(
    stream: &mut Stream,
    pane_id: PaneId,
    req: &ParsedHttpRequest,
) -> anyhow::Result<()> {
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

        if let Some(local) = pane.downcast_ref::<LocalPane>() {
            if !force {
                if let Some(fg) = local.foreground_job() {
                    return Ok(DeleteOutcome::Busy(fg));
                }
            }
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
        DeleteOutcome::Deleted => write_empty_response(stream, 204).await,
        DeleteOutcome::NotFound => pane_not_found(stream, pane_id).await,
        DeleteOutcome::Busy(foreground) => {
            write_json_response(
                stream,
                409,
                &ConflictBody {
                    error: format!(
                        "pane {} has active foreground job {} (pid {})",
                        pane_id, foreground.name, foreground.pid
                    ),
                    foreground,
                },
            )
            .await
        }
    }
}

async fn pane_text(
    stream: &mut Stream,
    pane_id: PaneId,
    req: &ParsedHttpRequest,
) -> anyhow::Result<()> {
    let scope = req
        .query
        .get("scope")
        .map(|s| s.as_str())
        .unwrap_or("screen");
    let include_scrollback = match scope {
        "screen" => false,
        "all" => true,
        other => {
            return write_error(
                stream,
                400,
                format!("invalid scope '{}'; expected 'screen' or 'all'", other),
            )
            .await;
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
        Some(body) => write_json_response(stream, 200, &body).await,
        None => pane_not_found(stream, pane_id).await,
    }
}

fn search_params(req: &ParsedHttpRequest) -> Result<(Pattern, usize), String> {
    let q = req
        .query
        .get("q")
        .filter(|s| !s.is_empty())
        .ok_or("missing required non-empty query parameter 'q'")?
        .clone();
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

    let is_regex = parse_bool_param("regex")?;
    let case_sensitive = parse_bool_param("case")?;
    let limit = match req.query.get("limit") {
        None => DEFAULT_SEARCH_LIMIT,
        Some(raw) => raw
            .parse::<usize>()
            .map_err(|_| format!("invalid 'limit' value '{raw}'"))?
            .min(MAX_SEARCH_LIMIT),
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

    Ok((pattern, limit))
}

async fn search(
    stream: &mut Stream,
    pane_id: PaneId,
    req: &ParsedHttpRequest,
) -> anyhow::Result<()> {
    let (pattern, limit) = match search_params(req) {
        Ok(params) => params,
        Err(err) => return write_error(stream, 400, err).await,
    };
    let Some(pane) = lookup_pane(pane_id).await? else {
        return pane_not_found(stream, pane_id).await;
    };

    if limit == 0 {
        return write_json_response(
            stream,
            200,
            &SearchResponseBody {
                matches: Vec::new(),
            },
        )
        .await;
    }
    // LocalPane scans synchronously when its search future is polled.
    let result = smol::unblock(move || -> anyhow::Result<SearchResponseBody> {
        let dims = pane.get_dimensions();
        let start = dims.scrollback_top;
        let end = dims.physical_top + dims.viewport_rows as StableRowIndex;
        let results = smol::block_on(pane.search(pattern, start..end, Some(limit as u32)))?;
        let mut matches = Vec::with_capacity(results.len().min(limit));
        for m in results {
            for row in m.start_y..=m.end_y {
                let start_col = if row == m.start_y { m.start_x } else { 0 };
                let end_col = if row == m.end_y { m.end_x } else { dims.cols };
                if m.start_y == m.end_y || end_col > start_col {
                    matches.push(ApiSearchMatch {
                        stable_row: row,
                        start_col,
                        end_col,
                    });
                    if matches.len() == limit {
                        return Ok(SearchResponseBody { matches });
                    }
                }
            }
        }
        Ok(SearchResponseBody { matches })
    })
    .await;
    match result {
        Ok(body) => write_json_response(stream, 200, &body).await,
        Err(err) => write_error(stream, 400, format!("invalid search pattern: {err}")).await,
    }
}

async fn input(
    stream: &mut Stream,
    pane_id: PaneId,
    req: &ParsedHttpRequest,
) -> anyhow::Result<()> {
    let payload: PaneInputRequest = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(err) => return write_error(stream, 400, format!("invalid JSON body: {err}")).await,
    };

    let text = payload.text.filter(|s| !s.is_empty());
    let key = payload.key.filter(|s| !s.is_empty());
    if text.is_none() && key.is_none() {
        return write_error(stream, 400, "either non-empty 'text' or 'key' is required").await;
    }

    let mapped_key = match key {
        Some(ref k) => match map_dom_key(k, k, payload.shift, payload.ctrl, payload.alt, false) {
            Some(pair) => Some(pair),
            None => return write_error(stream, 400, format!("unsupported key '{k}'")).await,
        },
        None => None,
    };
    let submit = payload.submit;

    let Some(pane) = lookup_pane(pane_id).await? else {
        return pane_not_found(stream, pane_id).await;
    };
    let send_res: anyhow::Result<()> = if pane.downcast_ref::<LocalPane>().is_some() {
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
        Ok(()) => write_json_response(stream, 200, &HealthBody { ok: true }).await,
        Err(err) => write_error(stream, 500, format!("input failed: {err}")).await,
    }
}

async fn upgrade(
    mut async_stream: Stream,
    pane_id: PaneId,
    req: ParsedHttpRequest,
) -> anyhow::Result<()> {
    let Some(key) = websocket_key(&req) else {
        return write_error(&mut async_stream, 400, "expected WebSocket upgrade request").await;
    };

    let Some(pane) = lookup_pane(pane_id).await? else {
        return pane_not_found(&mut async_stream, pane_id).await;
    };
    if pane.downcast_ref::<LocalPane>().is_none() {
        return write_error(
            &mut async_stream,
            400,
            format!("pane {} is not a local PTY pane", pane_id),
        )
        .await;
    }

    let accept = compute_ws_accept(key);
    let handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    async_stream.write_all(handshake.as_bytes()).await?;
    async_stream.flush().await?;

    handle_pane_websocket(async_stream, req.leftover, pane_id, pane).await
}

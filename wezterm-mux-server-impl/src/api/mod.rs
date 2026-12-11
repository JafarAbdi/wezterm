mod http;
mod input;
mod routes;
#[cfg(all(test, unix))]
mod tests;
mod ws;

use crate::local::safely_create_socket_at_path;
use anyhow::anyhow;
use mux::localpane::ForegroundJob;
use mux::Mux;
use promise::spawn::spawn_into_main_thread;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;
use wezterm_term::StableRowIndex;
use wezterm_uds::UnixListener;

const MIN_TERMINAL_COLS: usize = 1;
const MAX_TERMINAL_COLS: usize = 1000;
const MIN_TERMINAL_ROWS: usize = 1;
const MAX_TERMINAL_ROWS: usize = 1000;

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
                        if let Err(err) = routes::handle_connection(stream).await {
                            log::debug!("api connection ended: {:#}", err);
                        }
                    })
                    .detach();
                }
                Err(err) => {
                    if matches!(
                        err.kind(),
                        ErrorKind::Interrupted | ErrorKind::ConnectionAborted
                    ) {
                        continue;
                    }
                    log::error!("API accept failed on {}: {}", self.path.display(), err);
                    if matches!(
                        err.raw_os_error(),
                        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
                    ) {
                        // Brief backoff while descriptors or kernel buffers recover.
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    }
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

fn is_shared_with_gui(mux: &Mux) -> bool {
    !mux.iter_clients().is_empty()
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

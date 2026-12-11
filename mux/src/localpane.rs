use crate::domain::DomainId;
use crate::pane::{
    CachePolicy, CloseReason, ForEachPaneLogicalLine, LogicalLine, Pane, PaneId, Pattern,
    SearchResult, WithPaneLines,
};
use crate::renderable::*;
use crate::tmux::{TmuxDomain, TmuxDomainState};
use crate::wire::{
    compute_palette_overrides, cursor_shape_str, encode_wire_row, PaneRenderDelta,
    ViewportSignature, WireCursor, WireRow,
};
use crate::{Domain, Mux, MuxNotification};
use anyhow::Error;
use async_trait::async_trait;
use config::keyassignment::ScrollbackEraseMode;
use config::{configuration, ExitBehavior, ExitBehaviorMessaging};
use crossbeam::channel::{bounded, Receiver, Select, TryRecvError};
use fancy_regex::Regex;
use parking_lot::{MappedMutexGuard, Mutex, MutexGuard};
use portable_pty::{Child, ChildKiller, ExitStatus, MasterPty, PtySize};
use procinfo::LocalProcessInfo;
use rangeset::RangeSet;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::TryInto;
use std::io::{Result as IoResult, Write};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use termwiz::escape::csi::{Sgr, CSI};
use termwiz::escape::{Action, DeviceControlMode};
use termwiz::input::KeyboardEncoding;
use termwiz::surface::{CursorVisibility, Line, SequenceNo};
use url::Url;
use wezterm_dynamic::Value;
use wezterm_term::color::ColorPalette;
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
    AwaitingEof,
    DeadPendingClose,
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

#[derive(Debug, Default)]
struct ApiPaneState {
    /// None = regular WezTerm pane (uses WezTerm exit_behavior config).
    /// Some(b) = API-managed close_on_exit policy.
    close_on_exit: Option<bool>,
    status: Option<ExitStatus>,
    pty_eof: bool,
    pending_auto_close: bool,
}

impl ApiPaneState {
    fn exit_code(&self) -> Option<i32> {
        self.status.as_ref().map(|status| status.exit_code() as i32)
    }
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
        let mut map = BTreeMap::new();
        if let Some(pw_input) = self.is_password_input() {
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
            ProcessState::AwaitingEof | ProcessState::DeadPendingClose => {
                *proc = ProcessState::Dead
            }
            ProcessState::Dead => {}
        }
        drop(proc);
        self.api_state.lock().pending_auto_close = false;
        self.api_viewers.broadcast_event(ApiViewerEvent::Gone);
    }

    fn is_dead(&self) -> bool {
        let mut process = self.process.lock();
        if matches!(*process, ProcessState::Running { .. }) {
            self.poll_exit(&mut process, &mut self.api_state.lock());
        }
        matches!(*process, ProcessState::Dead)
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
        self.api_state.lock().status.is_some()
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.api_state.lock().exit_code()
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

    fn is_password_input(&self) -> Option<bool> {
        #[cfg(unix)]
        {
            use nix::sys::termios::LocalFlags;
            let flags = self.pty.lock().get_termios()?.local_flags;
            Some(!flags.contains(LocalFlags::ECHO) && flags.contains(LocalFlags::ICANON))
        }
        #[cfg(not(unix))]
        None
    }

    pub fn subscribe_api_viewer(&self) -> ApiViewerSubscription {
        self.api_viewers
            .subscribe(self.pane_id, Arc::clone(&self.api_state))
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

        let password_input = self.is_password_input().unwrap_or(false);
        let (exited, exit_code, close_on_exit) = {
            let state = self.api_state.lock();
            (
                state.status.is_some(),
                state.exit_code(),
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

    /// Wait for child readiness without consuming the status or blocking kill().
    /// If the child outlives its PTY, split_child schedules another poll on exit.
    pub(crate) fn finalize_exit_on_eof(&self) -> bool {
        let waiter = match &*self.process.lock() {
            ProcessState::Running { child_waiter, .. } => Some(child_waiter.clone()),
            _ => None,
        };
        if let Some(waiter) = waiter {
            let mut select = Select::new();
            select.recv(&waiter);
            let _ = select.ready_timeout(Duration::from_secs(2));
        }
        let mut process = self.process.lock();
        let mut api = self.api_state.lock();
        api.pty_eof = true;
        self.poll_exit(&mut process, &mut api);
        !matches!(*process, ProcessState::Dead) || api.close_on_exit.is_some()
    }

    fn poll_exit(&self, process: &mut ProcessState, api: &mut ApiPaneState) {
        let killed = match process {
            ProcessState::Running {
                child_waiter,
                killed,
                ..
            } => {
                api.status = Some(match child_waiter.try_recv() {
                    Ok(Ok(status)) => status,
                    Err(TryRecvError::Empty) => return,
                    _ => ExitStatus::with_exit_code(1),
                });
                *killed
            }
            ProcessState::AwaitingEof => false,
            ProcessState::DeadPendingClose | ProcessState::Dead => return,
        };
        let viewers = self.api_viewers.has_viewers();
        if !killed && !api.pty_eof && (api.close_on_exit.is_some() || viewers) {
            *process = ProcessState::AwaitingEof;
            return;
        }
        let status = api.status.as_ref().unwrap();
        let user_input_sent = self.user_input_sent();
        if api.pty_eof && viewers {
            self.api_viewers.broadcast_event(ApiViewerEvent::Exit {
                exit_code: api.exit_code(),
                close_on_exit: self.effective_close_on_exit_locked(api),
                user_input_sent,
            });
        }
        if killed {
            *process = ProcessState::Dead;
            return;
        }
        let timeout = if let Some(close) = api.close_on_exit {
            if !close || (status.exit_code() != 0 && !user_input_sent) {
                *process = ProcessState::DeadPendingClose;
                return;
            }
            Duration::from_secs(5)
        } else {
            let behavior = self
                .exit_behavior()
                .unwrap_or_else(|| configuration().exit_behavior);
            *process = self.apply_exit_behavior(behavior, status);
            if behavior != ExitBehavior::Close || !viewers {
                return;
            }
            Duration::from_secs(2)
        };

        // Give viewers until the last disconnect or the safety timeout to read Exit.
        *process = if viewers {
            ProcessState::DeadPendingClose
        } else {
            ProcessState::Dead
        };
        api.pending_auto_close = viewers;
        let pane_id = self.pane_id;
        let api_state = Arc::clone(&self.api_state);
        promise::spawn::spawn_into_main_thread(async move {
            if viewers {
                smol::Timer::after(timeout).await;
                if !std::mem::take(&mut api_state.lock().pending_auto_close) {
                    return;
                }
            }
            if let Some(mux) = Mux::try_get() {
                mux.remove_pane(pane_id);
            }
        })
        .detach();
    }

    fn apply_exit_behavior(&self, behavior: ExitBehavior, status: &ExitStatus) -> ProcessState {
        let config = configuration();
        let success = status.success() || config.clean_exit_codes.contains(&status.exit_code());
        if behavior == ExitBehavior::Close
            || (behavior == ExitBehavior::CloseOnCleanExit && success)
        {
            return ProcessState::Dead;
        }
        const EXIT_BEHAVIOR: &str = "This message is shown because \
            \x1b]8;;https://wezterm.org/\
            config/lua/config/exit_behavior.html\
            \x1b\\exit_behavior\x1b]8;;\x1b\\";
        let cmd = &self.command_description;
        let (brief, terse) = if success {
            (format!("👍 Process {cmd} completed."), "done".to_string())
        } else {
            let period = if behavior == ExitBehavior::CloseOnCleanExit {
                "."
            } else {
                ""
            };
            (
                format!("⚠️  Process {cmd} didn't exit cleanly"),
                format!("{status}{period}"),
            )
        };
        let message = match config.exit_behavior_messaging {
            ExitBehaviorMessaging::Verbose | ExitBehaviorMessaging::Brief => {
                let mut message = format!("\r\n{brief}");
                if !success {
                    message.push_str(&format!("\r\n{terse}"));
                }
                if config.exit_behavior_messaging == ExitBehaviorMessaging::Verbose {
                    message.push_str(&format!("\r\n{EXIT_BEHAVIOR}=\"{behavior:?}\""));
                }
                message
            }
            ExitBehaviorMessaging::Terse => format!("\r\n[{terse}]"),
            ExitBehaviorMessaging::None => return ProcessState::DeadPendingClose,
        };
        emit_output_for_pane(self.pane_id, &message);
        ProcessState::DeadPendingClose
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

    #[cfg(unix)]
    #[test]
    fn pane_exit_before_and_after_pty_eof() {
        // Isolate the process-wide configuration and main-thread scheduler.
        const CHILD: &str = "WEZTERM_EXIT_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let domain = crate::domain::LocalDomain::new("local").unwrap();
        let spawn = |command: &str| {
            let mut cmd = portable_pty::CommandBuilder::new("/bin/sh");
            cmd.args(["-c", command]);
            smol::block_on(domain.spawn_pane(TerminalSize::default(), Some(cmd), None)).unwrap()
        };
        let (tx, rx) = crossbeam::channel::unbounded();
        promise::spawn::set_schedulers(
            Box::new(move |task| tx.send(task).unwrap()),
            Box::new(drop),
        );
        use ExitBehavior::{CloseOnCleanExit, Hold};
        for (behavior, code, poll_first, banner) in [
            (CloseOnCleanExit, 0, false, None),
            (CloseOnCleanExit, 0, true, None),
            (CloseOnCleanExit, 1, true, Some("didn't exit cleanly")),
            (Hold, 0, true, Some("completed.")),
        ] {
            config::use_this_configuration(config::Config {
                exit_behavior: behavior,
                ..Default::default()
            });
            let child = spawn(&format!("exit {code}"));
            // Register for banner delivery without starting a competing PTY reader.
            mux.panes.write().insert(child.pane_id(), child.clone());
            let pane = child.downcast_ref::<LocalPane>().unwrap();
            let viewer = poll_first.then(|| pane.subscribe_api_viewer());
            let _prune = rx.recv().unwrap();
            if poll_first {
                assert!(!pane.is_dead());
            }
            pane.finalize_exit_on_eof();
            assert_eq!(pane.is_dead(), banner.is_none());
            assert_eq!(pane.exit_code(), Some(code));
            if let Some(viewer) = viewer {
                assert!(matches!(
                    viewer.try_recv(),
                    Ok(ApiViewerEvent::Exit { exit_code, .. }) if exit_code == Some(code)
                ));
            }
            if let Some(banner) = banner {
                rx.try_recv().unwrap().run();
                let (_, lines) =
                    pane.get_lines(0..pane.get_dimensions().viewport_rows as StableRowIndex);
                assert!(lines.iter().any(|line| line.as_str().contains(banner)));
            }
        }

        let child = spawn("read input");
        let pane = child.downcast_ref::<LocalPane>().unwrap();
        pane.set_close_on_exit(true);
        assert!(pane.finalize_exit_on_eof());
        assert!(!pane.is_exited());
        pane.kill();
        let _prune = rx.recv().unwrap();
        assert!(pane.is_dead());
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

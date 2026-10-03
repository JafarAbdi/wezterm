//! A Domain represents an instance of a multiplexer.
//! For example, the gui frontend has its own domain,
//! and we can connect to a domain hosted by a mux server
//! that may be local, running "remotely" inside a WSL
//! container or actually remote, running on the other end
//! of an ssh session somewhere.

use crate::localpane::LocalPane;
use crate::pane::{alloc_pane_id, Pane, PaneId};
use crate::tab::{SplitRequest, Tab, TabId};
use crate::window::WindowId;
use crate::Mux;
use anyhow::{bail, Context, Error};
use async_trait::async_trait;
use config::keyassignment::{SpawnCommand, SpawnTabDomain};
use config::{configuration, ExecDomain, SerialDomain, ValueOrFunc, WslDomain};
use downcast_rs::{impl_downcast, Downcast};
use parking_lot::Mutex;
use portable_pty::{native_pty_system, CommandBuilder, ExitStatus, MasterPty, PtySize, PtySystem};
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use wezterm_term::TerminalSize;

static DOMAIN_ID: ::std::sync::atomic::AtomicUsize = ::std::sync::atomic::AtomicUsize::new(0);
pub type DomainId = usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DomainState {
    Detached,
    Attached,
}

pub fn alloc_domain_id() -> DomainId {
    DOMAIN_ID.fetch_add(1, ::std::sync::atomic::Ordering::Relaxed)
}

#[derive(Debug, Clone, PartialEq)]
pub enum SplitSource {
    Spawn {
        command: Option<CommandBuilder>,
        command_dir: Option<String>,
    },
    MovePane(PaneId),
}

/// Puts a pane that a failed `SplitSource::MovePane` split took out of
/// `src_tab` into a new tab in `window`, as `Mux::move_pane_to_new_tab`
/// would, so that it is not left running outside every tab.
fn restore_moved_pane(
    mux: &Mux,
    pane: &Arc<dyn Pane>,
    src_tab: &Tab,
    window: WindowId,
) -> anyhow::Result<TabId> {
    let size = src_tab.get_size();
    let tab = Arc::new(Tab::new(&size));
    tab.assign_pane(pane);
    mux.add_tab_and_active_pane(&tab)?;
    // A pane that cannot take the tab's size is still better off in a tab.
    if let Err(err) = pane.resize(size) {
        log::error!("resize restored pane {}: {:#}", pane.pane_id(), err);
    }
    mux.add_tab_to_window(&tab, window)?;
    Ok(tab.tab_id())
}

#[async_trait(?Send)]
pub trait Domain: Downcast + Send + Sync {
    /// Spawn a new command within this domain
    async fn spawn(
        &self,
        size: TerminalSize,
        command: Option<CommandBuilder>,
        command_dir: Option<String>,
        window: WindowId,
    ) -> anyhow::Result<Arc<Tab>> {
        let pane = self
            .spawn_pane(size, command, command_dir)
            .await
            .context("spawn")?;

        let tab = Arc::new(Tab::new(&size));
        tab.assign_pane(&pane);

        let mux = Mux::get();
        mux.add_tab_and_active_pane(&tab)?;
        mux.add_tab_to_window(&tab, window)?;

        Ok(tab)
    }

    async fn split_pane(
        &self,
        source: SplitSource,
        tab: TabId,
        pane_id: PaneId,
        split_request: SplitRequest,
    ) -> anyhow::Result<Arc<dyn Pane>> {
        if let SplitSource::MovePane(src_pane_id) = &source {
            if *src_pane_id == pane_id {
                bail!("cannot split pane {} by moving that same pane", pane_id);
            }
        }

        let mux = Mux::get();
        let tab = match mux.get_tab(tab) {
            Some(t) => t,
            None => anyhow::bail!("Invalid tab id {}", tab),
        };

        let pane_index = match tab
            .iter_panes_ignoring_zoom()
            .iter()
            .find(|p| p.pane.pane_id() == pane_id)
        {
            Some(p) => p.index,
            None => anyhow::bail!("invalid pane id {}", pane_id),
        };

        let register_pane = matches!(&source, SplitSource::Spawn { .. });
        // The tab and window a moved pane came from, to restore it on failure.
        let mut moved_from = None;
        let pane = match source {
            SplitSource::Spawn {
                command,
                command_dir,
            } => {
                let split_size = tab.check_split(pane_index, split_request)?;
                self.spawn_pane(split_size.second, command, command_dir)
                    .await?
            }
            SplitSource::MovePane(src_pane_id) => {
                let (_domain, src_window, src_tab) = mux
                    .resolve_pane_id(src_pane_id)
                    .ok_or_else(|| anyhow::anyhow!("pane {} not found", src_pane_id))?;
                let src_tab = match mux.get_tab(src_tab) {
                    Some(t) => t,
                    None => anyhow::bail!("Invalid tab id {}", src_tab),
                };

                // Removing a sibling can make room for the split.
                if split_request.top_level || src_tab.tab_id() != tab.tab_id() {
                    tab.check_split(pane_index, split_request)?;
                }
                let pane = src_tab.remove_pane(src_pane_id).ok_or_else(|| {
                    anyhow::anyhow!("pane {} not found in its containing tab!?", src_pane_id)
                })?;
                moved_from = Some((src_tab, src_window));

                pane
            }
        };

        // pane_index may have changed if src_pane was also in the same tab,
        // and so may the geometry the split was checked against.
        let split = match tab
            .iter_panes_ignoring_zoom()
            .iter()
            .find(|p| p.pane.pane_id() == pane_id)
        {
            Some(p) => tab.split_and_insert(p.index, split_request, Arc::clone(&pane)),
            None => Err(anyhow::anyhow!("invalid pane id {}", pane_id)),
        };
        if let Some((src_tab, src_window)) = moved_from {
            if let Err(err) = split {
                let restored = restore_moved_pane(&mux, &pane, &src_tab, src_window);
                if src_tab.is_dead() {
                    mux.remove_tab(src_tab.tab_id());
                }
                return Err(match restored {
                    Ok(new_tab) => err.context(format!(
                        "pane {} was moved to new tab {} in window {}",
                        pane.pane_id(),
                        new_tab,
                        src_window
                    )),
                    Err(restore_err) => err.context(format!(
                        "pane {} could not be restored: {:#}",
                        pane.pane_id(),
                        restore_err
                    )),
                });
            }
            if src_tab.is_dead() {
                mux.remove_tab(src_tab.tab_id());
            }
        }
        split?;
        if register_pane {
            if let Err(err) = mux.add_pane(&pane) {
                tab.remove_pane(pane.pane_id());
                return Err(err).context("register split pane");
            }
        }
        Ok(pane)
    }

    /// Create a pane without registering it with the global mux.
    async fn spawn_pane(
        &self,
        size: TerminalSize,
        command: Option<CommandBuilder>,
        command_dir: Option<String>,
    ) -> anyhow::Result<Arc<dyn Pane>>;

    /// The mux will call this method on the domain of the pane that
    /// is being moved to give the domain a chance to handle the movement.
    /// If this method returns Ok(None), then the mux will handle the
    /// movement itself by mutating its local Tabs and Windows.
    async fn move_pane_to_new_tab(
        &self,
        _pane_id: PaneId,
        _window_id: Option<WindowId>,
        _workspace_for_new_window: Option<String>,
    ) -> anyhow::Result<Option<(Arc<Tab>, WindowId)>> {
        Ok(None)
    }

    /// Returns false if the `spawn` method will never succeed.
    /// There are some internal placeholder domains that are
    /// pre-created with local UI that we do not want to allow
    /// to show in the launcher/menu as launchable items.
    fn spawnable(&self) -> bool {
        true
    }

    /// Returns true if the `detach` method can be used
    /// to detach the domain, preserving the associated
    /// panes, or false if the `detach` method will never
    /// succeed
    fn detachable(&self) -> bool;

    /// Returns the domain id, which is useful for obtaining
    /// a handle on the domain later.
    fn domain_id(&self) -> DomainId;

    /// Returns the name of the domain.
    /// Should be a short identifier.
    fn domain_name(&self) -> &str;

    /// Returns a label describing the domain.
    async fn domain_label(&self) -> String {
        self.domain_name().to_string()
    }

    /// Re-attach to any tabs that might be pre-existing in this domain
    async fn attach(&self, window_id: Option<WindowId>) -> anyhow::Result<()>;

    /// Detach all tabs
    fn detach(&self) -> anyhow::Result<()>;

    /// Indicates the state of the domain
    fn state(&self) -> DomainState;
}
impl_downcast!(Domain);

pub struct LocalDomain {
    pty_system: Mutex<Box<dyn PtySystem + Send>>,
    id: DomainId,
    name: String,
}

impl LocalDomain {
    pub fn new(name: &str) -> Result<Self, Error> {
        Ok(Self::with_pty_system(name, native_pty_system()))
    }

    fn resolve_exec_domain(&self) -> Option<ExecDomain> {
        config::configuration()
            .exec_domains
            .iter()
            .find(|ed| ed.name == self.name)
            .cloned()
    }

    fn resolve_wsl_domain(&self) -> Option<WslDomain> {
        config::configuration()
            .wsl_domains()
            .iter()
            .find(|d| d.name == self.name)
            .cloned()
    }

    pub fn with_pty_system(name: &str, pty_system: Box<dyn PtySystem + Send>) -> Self {
        let id = alloc_domain_id();
        Self {
            pty_system: Mutex::new(pty_system),
            id,
            name: name.to_string(),
        }
    }

    pub fn new_wsl(wsl: WslDomain) -> Result<Self, Error> {
        Self::new(&wsl.name)
    }

    pub fn new_exec_domain(exec_domain: ExecDomain) -> anyhow::Result<Self> {
        Self::new(&exec_domain.name)
    }

    pub fn new_serial_domain(serial_domain: SerialDomain) -> anyhow::Result<Self> {
        let port = serial_domain.port.as_ref().unwrap_or(&serial_domain.name);
        let mut serial = portable_pty::serial::SerialTty::new(&port);
        if let Some(baud) = serial_domain.baud {
            serial.set_baud_rate(baud as u32);
        }
        let pty_system = Box::new(serial);
        Ok(Self::with_pty_system(&serial_domain.name, pty_system))
    }

    #[cfg(unix)]
    fn is_conpty(&self) -> bool {
        false
    }

    #[cfg(windows)]
    fn is_conpty(&self) -> bool {
        let pty_system = self.pty_system.lock();
        let pty_system: &dyn PtySystem = &**pty_system;
        pty_system
            .downcast_ref::<portable_pty::win::conpty::ConPtySystem>()
            .is_some()
    }

    async fn fixup_command(&self, cmd: &mut CommandBuilder) -> anyhow::Result<()> {
        if let Some(wsl) = self.resolve_wsl_domain() {
            let mut args: Vec<OsString> = cmd.get_argv().clone();

            if args.is_empty() {
                if let Some(def_prog) = &wsl.default_prog {
                    for arg in def_prog {
                        args.push(arg.into());
                    }
                }
            }

            let mut argv: Vec<OsString> = vec![
                "wsl.exe".into(),
                "--distribution".into(),
                wsl.distribution
                    .as_deref()
                    .unwrap_or(wsl.name.as_str())
                    .into(),
            ];

            if let Some(cwd) = cmd.get_cwd() {
                argv.push("--cd".into());
                argv.push(cwd.into());
            }

            if let Some(user) = &wsl.username {
                argv.push("--user".into());
                argv.push(user.into());
            }

            if !args.is_empty() {
                argv.push("--exec".into());
                for arg in args {
                    argv.push(arg);
                }
            }

            // TODO: process env list and update WLSENV so that they
            // get passed through

            cmd.clear_cwd();
            *cmd.get_argv_mut() = argv;
        } else if let Some(ed) = self.resolve_exec_domain() {
            let mut args = vec![];
            let mut set_environment_variables = HashMap::new();
            for arg in cmd.get_argv() {
                args.push(
                    arg.to_str()
                        .ok_or_else(|| anyhow::anyhow!("command argument is not utf8"))?
                        .to_string(),
                );
            }
            for (k, v) in cmd.iter_full_env_as_str() {
                set_environment_variables.insert(k.to_string(), v.to_string());
            }
            let cwd = match cmd.get_cwd() {
                Some(cwd) => Some(PathBuf::from(cwd)),
                None => None,
            };
            let spawn_command = SpawnCommand {
                label: None,
                domain: SpawnTabDomain::DomainName(ed.name.clone()),
                args: if args.is_empty() { None } else { Some(args) },
                set_environment_variables,
                cwd,
                position: None,
            };

            let spawn_command = config::with_lua_config_on_main_thread(|lua| async {
                let lua = lua.ok_or_else(|| anyhow::anyhow!("missing lua context"))?;
                let value = config::lua::emit_async_callback(
                    &*lua,
                    (ed.fixup_command.clone(), (spawn_command.clone())),
                )
                .await?;
                let cmd: SpawnCommand =
                    luahelper::from_lua_value_dynamic(value).with_context(|| {
                        format!(
                            "interpreting SpawnCommand result from ExecDomain {}",
                            ed.name
                        )
                    })?;
                Ok(cmd)
            })
            .await
            .with_context(|| format!("calling ExecDomain {} function", ed.name))?;

            // Reinterpret the SpawnCommand into the builder

            cmd.get_argv_mut().clear();
            if let Some(args) = &spawn_command.args {
                for arg in args {
                    cmd.get_argv_mut().push(arg.into());
                }
            }
            cmd.env_clear();
            for (k, v) in &spawn_command.set_environment_variables {
                cmd.env(k, v);
            }
            cmd.clear_cwd();
            if let Some(cwd) = &spawn_command.cwd {
                cmd.cwd(cwd);
            }
        } else if Path::new("/.flatpak-info").exists() {
            // We're running inside a flatpak sandbox.
            // Run the command outside the sandbox via flatpak-spawn
            let mut args = vec![
                "flatpak-spawn".to_string(),
                "--host".to_string(),
                "--watch-bus".to_string(),
            ];
            if let Some(cwd) = cmd.get_cwd() {
                args.push(format!("--directory={}", Path::new(cwd).display()));
            }

            let is_default_prog = cmd.is_default_prog();

            // Note: WEZTERM_UNIX_SOCKET, WEZTERM_CONFIG_(FILE|DIR) and other env
            // vars are not included in this.
            // We can't include them: their paths are only meaningful in the sandbox
            // and cannot be reasonably accessed from outside it in the shell.
            for (k, v) in cmd.iter_extra_env_as_str() {
                args.push(format!("--env={k}={v}"));
            }

            for arg in cmd.get_argv() {
                args.push(
                    arg.to_str()
                        .ok_or_else(|| anyhow::anyhow!("command argument is not utf8"))?
                        .to_string(),
                );
            }

            if is_default_prog {
                // We can't read $SHELL from inside the sandbox, so ask the host.
                let output = std::process::Command::new("flatpak-spawn")
                    .args(["--host", "sh", "-c", "echo $SHELL"])
                    .output()?;
                let shell = String::from_utf8_lossy(&output.stdout);

                args.push(shell.trim().to_string());
                // Assume we can pass `-l` for a login shell
                args.push("-l".to_string());
            }

            // Avoid setting up the controlling tty as that is not compatible
            // with flatpak:
            // <https://github.com/flatpak/flatpak/issues/3697>
            // <https://github.com/flatpak/flatpak/issues/3285>
            cmd.set_controlling_tty(false);

            // Re-apply to the builder
            cmd.get_argv_mut().clear();
            for arg in args {
                cmd.get_argv_mut().push(arg.into());
            }
            cmd.clear_cwd();
            log::trace!("made: {cmd:#?}");
        } else if let Some(dir) = cmd.get_cwd() {
            // I'm not normally a fan of existence checking, but not checking here
            // can be painful; in the case where a tab is local but has connected
            // to a remote system and that remote has used OSC 7 to set a path
            // that doesn't exist on the local system, process spawning can fail.
            // Another situation is `sudo -i` has the pane with set to a cwd
            // that is not accessible to the user.
            if let Err(err) = Path::new(&dir).read_dir() {
                log::warn!(
                    "Directory {:?} is not readable and will not be \
                     used for the command we are spawning: {:#}",
                    dir,
                    err
                );
                cmd.clear_cwd();
            }
        }
        Ok(())
    }

    async fn build_command(
        &self,
        command: Option<CommandBuilder>,
        command_dir: Option<String>,
        pane_id: PaneId,
    ) -> anyhow::Result<(CommandBuilder, Option<String>)> {
        let config = configuration();

        let wsl = self.resolve_wsl_domain();
        let default_prog = wsl
            .as_ref()
            .map(|wsl| wsl.default_prog.as_ref())
            .unwrap_or(config.default_prog.as_ref());

        let mut cmd = match command {
            Some(mut cmd) => {
                config.apply_cmd_defaults(&mut cmd, default_prog, config.default_cwd.as_ref());
                cmd
            }
            None => config.build_prog(
                None,
                default_prog,
                wsl.as_ref()
                    .map(|wsl| wsl.default_cwd.as_ref())
                    .unwrap_or(config.default_cwd.as_ref()),
            )?,
        };
        if let Some(dir) = command_dir {
            cmd.cwd(dir);
        }
        if let Ok(sock) = std::env::var("WEZTERM_UNIX_SOCKET") {
            cmd.env("WEZTERM_UNIX_SOCKET", sock);
        }
        cmd.env("WEZTERM_PANE", pane_id.to_string());
        if let Some(agent) = Mux::get().agent.as_ref() {
            cmd.env("SSH_AUTH_SOCK", agent.path());
        }
        self.fixup_command(&mut cmd).await?;
        let resume_token = if wsl.is_none()
            && self.resolve_exec_domain().is_none()
            && !Path::new("/.flatpak-info").exists()
        {
            crate::program_resume::generate_token().map(|token| {
                cmd.env(crate::program_resume::TOKEN_ENV, &token);
                token
            })
        } else {
            None
        };
        Ok((cmd, resume_token))
    }
}

/// Allows sharing the writer between the Pane and the Terminal.
/// This could potentially be eliminated in the future if we can
/// teach the Pane impl to reference the writer in the Termninal,
/// but the Pane trait returns a RefMut and that makes it a bit
/// awkward at the moment.
#[derive(Clone)]
pub(crate) struct WriterWrapper {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
}

impl WriterWrapper {
    pub fn new(writer: Box<dyn Write + Send>) -> Self {
        Self {
            writer: Arc::new(Mutex::new(writer)),
        }
    }
}

impl std::io::Write for WriterWrapper {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.writer.lock().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.lock().flush()
    }
}

/// Wraps the underlying pty; we use this as a marker for when
/// the spawn attempt failed in order to hold the pane open
pub(crate) struct FailedSpawnPty {
    inner: Mutex<Box<dyn MasterPty>>,
}

impl portable_pty::MasterPty for FailedSpawnPty {
    fn resize(&self, new_size: PtySize) -> anyhow::Result<()> {
        self.inner.lock().resize(new_size)
    }
    fn get_size(&self) -> anyhow::Result<PtySize> {
        self.inner.lock().get_size()
    }
    fn try_clone_reader(&self) -> anyhow::Result<Box<dyn std::io::Read + Send + 'static>> {
        self.inner.lock().try_clone_reader()
    }
    fn take_writer(&self) -> anyhow::Result<Box<dyn std::io::Write + Send + 'static>> {
        self.inner.lock().take_writer()
    }

    #[cfg(unix)]
    fn process_group_leader(&self) -> Option<i32> {
        None
    }

    #[cfg(unix)]
    fn as_raw_fd(&self) -> Option<std::os::fd::RawFd> {
        None
    }

    #[cfg(unix)]
    fn tty_name(&self) -> Option<std::path::PathBuf> {
        None
    }
}

/// A fake child process for the case where the spawn attempt
/// failed. It reports as immediately terminated.
#[derive(Debug)]
pub(crate) struct FailedProcessSpawn {}

impl portable_pty::Child for FailedProcessSpawn {
    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        Ok(Some(ExitStatus::with_exit_code(1)))
    }

    fn wait(&mut self) -> std::io::Result<ExitStatus> {
        Ok(ExitStatus::with_exit_code(1))
    }

    fn process_id(&self) -> Option<u32> {
        None
    }

    #[cfg(windows)]
    fn as_raw_handle(&self) -> Option<std::os::windows::io::RawHandle> {
        None
    }
}

impl portable_pty::ChildKiller for FailedProcessSpawn {
    fn kill(&mut self) -> std::io::Result<()> {
        Ok(())
    }
    fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
        Box::new(FailedProcessSpawn {})
    }
}

#[async_trait(?Send)]
impl Domain for LocalDomain {
    async fn spawn_pane(
        &self,
        size: TerminalSize,
        command: Option<CommandBuilder>,
        command_dir: Option<String>,
    ) -> anyhow::Result<Arc<dyn Pane>> {
        let pane_id = alloc_pane_id();
        let (cmd, resume_token) = self
            .build_command(command, command_dir, pane_id)
            .await
            .context("build_command")?;
        let pair = self
            .pty_system
            .lock()
            .openpty(crate::terminal_size_to_pty_size(size)?)?;

        let command_line = cmd
            .as_unix_command_line()
            .unwrap_or_else(|err| format!("error rendering command line: {:?}", err));
        let command_description = format!(
            "\"{}\" in domain \"{}\"",
            if command_line.is_empty() {
                cmd.get_shell()
            } else {
                command_line
            },
            self.name
        );
        let child_result = pair.slave.spawn_command(cmd);
        let mut writer = WriterWrapper::new(pair.master.take_writer()?);

        let mut terminal = wezterm_term::Terminal::new(
            size,
            std::sync::Arc::new(config::TermConfig::new()),
            "WezTerm",
            config::wezterm_version(),
            Box::new(writer.clone()),
        );
        if self.is_conpty() {
            terminal.enable_conpty_quirks();
        }

        let pane: Arc<dyn Pane> = match child_result {
            Ok(child) => {
                let local = LocalPane::new(
                    pane_id,
                    terminal,
                    child,
                    pair.master,
                    Box::new(writer),
                    self.id,
                    command_description,
                );
                if let Some(token) = resume_token {
                    local.set_resume_token(token);
                }
                Arc::new(local)
            }
            Err(err) => {
                // Show the error to the user in the new pane
                write!(writer, "{err:#}").ok();

                // and return a dummy pane that has exited
                Arc::new(LocalPane::new(
                    pane_id,
                    terminal,
                    Box::new(FailedProcessSpawn {}),
                    Box::new(FailedSpawnPty {
                        inner: Mutex::new(pair.master),
                    }),
                    Box::new(writer),
                    self.id,
                    command_description,
                ))
            }
        };

        Ok(pane)
    }

    fn domain_id(&self) -> DomainId {
        self.id
    }

    fn domain_name(&self) -> &str {
        &self.name
    }

    async fn domain_label(&self) -> String {
        if let Some(ed) = self.resolve_exec_domain() {
            match &ed.label {
                Some(ValueOrFunc::Value(wezterm_dynamic::Value::String(s))) => s.to_string(),
                Some(ValueOrFunc::Func(label_func)) => {
                    let label = config::with_lua_config_on_main_thread(|lua| async {
                        let lua = lua.ok_or_else(|| anyhow::anyhow!("missing lua context"))?;
                        let value = config::lua::emit_async_callback(
                            &*lua,
                            (label_func.clone(), (self.name.clone())),
                        )
                        .await?;
                        let label: String =
                            luahelper::from_lua_value_dynamic(value).with_context(|| {
                                format!(
                                    "interpreting SpawnCommand result from ExecDomain {}",
                                    ed.name
                                )
                            })?;
                        Ok(label)
                    })
                    .await;
                    match label {
                        Ok(label) => label,
                        Err(err) => {
                            log::error!(
                                "Error while calling label function for ExecDomain `{}`: {err:#}",
                                self.name
                            );
                            self.name.to_string()
                        }
                    }
                }
                _ => self.name.to_string(),
            }
        } else if let Some(wsl) = self.resolve_wsl_domain() {
            wsl.distribution.unwrap_or_else(|| self.name.to_string())
        } else {
            self.name.to_string()
        }
    }

    async fn attach(&self, _window_id: Option<WindowId>) -> anyhow::Result<()> {
        Ok(())
    }

    fn detachable(&self) -> bool {
        false
    }

    fn detach(&self) -> anyhow::Result<()> {
        bail!("detach not implemented for LocalDomain");
    }

    fn state(&self) -> DomainState {
        DomainState::Attached
    }
}

#[cfg(test)]
mod split_move_tests {
    use super::*;
    use crate::tab::test::FakePane;
    use crate::tab::SplitDirection;
    use crate::window::Window;

    const SIZE: TerminalSize = TerminalSize {
        rows: 24,
        cols: 80,
        pixel_width: 800,
        pixel_height: 600,
        dpi: 96,
    };

    /// `split_pane` is a provided method; this domain only names it.
    struct Splitter;

    #[async_trait(?Send)]
    impl Domain for Splitter {
        async fn spawn_pane(
            &self,
            _size: TerminalSize,
            _command: Option<CommandBuilder>,
            _command_dir: Option<String>,
        ) -> anyhow::Result<Arc<dyn Pane>> {
            bail!("spawns nothing")
        }
        fn detachable(&self) -> bool {
            false
        }
        fn domain_id(&self) -> DomainId {
            1
        }
        fn domain_name(&self) -> &str {
            "splitter"
        }
        async fn attach(&self, _window_id: Option<WindowId>) -> anyhow::Result<()> {
            Ok(())
        }
        fn detach(&self) -> anyhow::Result<()> {
            Ok(())
        }
        fn state(&self) -> DomainState {
            DomainState::Attached
        }
    }

    /// A registered tab of `size` holding `panes`, each split off the last.
    fn tab_of(mux: &Mux, size: TerminalSize, panes: &[&Arc<dyn Pane>]) -> Arc<Tab> {
        let tab = Arc::new(Tab::new(&size));
        tab.assign_pane(panes[0]);
        for (index, pane) in panes.iter().enumerate().skip(1) {
            tab.split_and_insert(index - 1, SplitRequest::default(), Arc::clone(pane))
                .unwrap();
        }
        for pane in panes {
            mux.add_pane(pane).unwrap();
        }
        mux.add_tab_no_panes(&tab);
        tab
    }

    /// A registered window holding `tabs`.  The tabs go in before the window
    /// is registered: concurrent tests prune windows that have none.
    fn window_of(mux: &Mux, tabs: &[&Arc<Tab>]) -> WindowId {
        let mut window = Window::new(None, None);
        for tab in tabs {
            window.push_tab(tab);
        }
        let window_id = window.window_id();
        mux.windows.write().insert(window_id, window);
        window_id
    }

    fn split(target: &Arc<Tab>, target_pane: PaneId, src: PaneId, request: SplitRequest) -> String {
        let result = promise::spawn::block_on(Splitter.split_pane(
            SplitSource::MovePane(src),
            target.tab_id(),
            target_pane,
            request,
        ));
        format!("{:#}", result.err().expect("the split must fail"))
    }

    fn tab_ids(mux: &Mux, window_id: WindowId) -> Vec<TabId> {
        mux.get_window(window_id)
            .unwrap()
            .iter_tabs()
            .map(|t| t.tab_id())
            .collect()
    }

    fn pane_ids(tab: &Tab) -> Vec<PaneId> {
        tab.iter_panes_ignoring_zoom()
            .iter()
            .map(|p| p.pane.pane_id())
            .collect()
    }

    #[test]
    fn moving_a_pane_into_itself_is_refused_and_leaves_it_in_place() {
        let mux = crate::test_mux();
        let pane = FakePane::new(alloc_pane_id(), SIZE);
        let tab = tab_of(&mux, SIZE, &[&pane]);
        let window_id = window_of(&mux, &[&tab]);

        let err = split(
            &tab,
            pane.pane_id(),
            pane.pane_id(),
            SplitRequest::default(),
        );

        assert!(err.contains("same pane"), "{}", err);
        assert_eq!(pane_ids(&tab), vec![pane.pane_id()]);
        assert_eq!(tab_ids(&mux, window_id), vec![tab.tab_id()]);
    }

    #[test]
    fn same_tab_move_can_use_space_freed_by_the_source() {
        let mux = crate::test_mux();
        let size = TerminalSize {
            cols: 3,
            pixel_width: 30,
            ..SIZE
        };
        let moved = FakePane::new(alloc_pane_id(), size);
        let target = FakePane::new(alloc_pane_id(), size);
        let tab = tab_of(&mux, size, &[&moved, &target]);
        window_of(&mux, &[&tab]);

        promise::spawn::block_on(Splitter.split_pane(
            SplitSource::MovePane(moved.pane_id()),
            tab.tab_id(),
            target.pane_id(),
            SplitRequest::default(),
        ))
        .unwrap();

        assert_eq!(pane_ids(&tab), vec![target.pane_id(), moved.pane_id()]);
    }

    #[test]
    fn a_split_without_space_leaves_the_moved_pane_in_its_tab() {
        let mux = crate::test_mux();
        let narrow = TerminalSize {
            cols: 2,
            pixel_width: 20,
            ..SIZE
        };
        let target = FakePane::new(alloc_pane_id(), narrow);
        let moved = FakePane::new(alloc_pane_id(), SIZE);
        let target_tab = tab_of(&mux, narrow, &[&target]);
        target_tab.set_zoomed(true);
        let src_tab = tab_of(&mux, SIZE, &[&moved]);
        let window_id = window_of(&mux, &[&target_tab, &src_tab]);

        let err = split(
            &target_tab,
            target.pane_id(),
            moved.pane_id(),
            SplitRequest::default(),
        );

        assert!(err.contains("No space for split"), "{}", err);
        assert!(target_tab.get_zoomed_pane().is_some());
        assert_eq!(pane_ids(&src_tab), vec![moved.pane_id()]);
        assert_eq!(pane_ids(&target_tab), vec![target.pane_id()]);
        assert_eq!(
            tab_ids(&mux, window_id),
            vec![target_tab.tab_id(), src_tab.tab_id()]
        );
    }

    /// A pane split un-zooms the tab first; a top-level split refuses.
    #[test]
    fn a_top_level_split_of_a_zoomed_tab_leaves_the_moved_pane_in_its_tab() {
        let mux = crate::test_mux();
        let target = FakePane::new(alloc_pane_id(), SIZE);
        let other = FakePane::new(alloc_pane_id(), SIZE);
        let moved = FakePane::new(alloc_pane_id(), SIZE);
        let target_tab = tab_of(&mux, SIZE, &[&target, &other]);
        target_tab.set_active_pane(&target);
        target_tab.set_zoomed(true);
        let src_tab = tab_of(&mux, SIZE, &[&moved]);
        let window_id = window_of(&mux, &[&target_tab, &src_tab]);

        let top_level = SplitRequest {
            top_level: true,
            direction: SplitDirection::Vertical,
            ..SplitRequest::default()
        };
        let err = split(&target_tab, target.pane_id(), moved.pane_id(), top_level);

        assert!(err.contains("cannot split while zoomed"), "{}", err);
        assert_eq!(pane_ids(&src_tab), vec![moved.pane_id()]);
        assert_eq!(
            tab_ids(&mux, window_id),
            vec![target_tab.tab_id(), src_tab.tab_id()]
        );
    }

    /// Within one tab the split is only attempted after the moved pane has
    /// left it; a failure then puts the pane in a new tab of that window.
    #[test]
    fn a_failed_split_within_one_tab_puts_the_moved_pane_in_a_new_tab() {
        let mux = crate::test_mux();
        let target = FakePane::new(alloc_pane_id(), SIZE);
        let (moved, fail_resize) = FakePane::with_resize_failure(alloc_pane_id(), SIZE);
        let tab = tab_of(&mux, SIZE, &[&target, &moved]);
        let window_id = window_of(&mux, &[&tab]);
        fail_resize.store(true, std::sync::atomic::Ordering::Relaxed);

        let err = split(
            &tab,
            target.pane_id(),
            moved.pane_id(),
            SplitRequest::default(),
        );

        assert!(err.contains("cannot be resized"), "{}", err);
        assert_eq!(pane_ids(&tab), vec![target.pane_id()]);
        assert_eq!(
            target.get_dimensions().cols,
            SIZE.cols,
            "target keeps the tab"
        );
        let tabs = tab_ids(&mux, window_id);
        assert_eq!(tabs.len(), 2, "{:?}", tabs);
        assert_eq!(tabs[0], tab.tab_id());
        let (_, moved_window, moved_tab) = mux.resolve_pane_id(moved.pane_id()).unwrap();
        assert_eq!((moved_window, moved_tab), (window_id, tabs[1]));
        assert_eq!(
            pane_ids(&mux.get_tab(tabs[1]).unwrap()),
            vec![moved.pane_id()]
        );
    }
}

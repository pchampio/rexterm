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
use smol::channel::{bounded, Receiver, TryRecvError};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::TryInto;
use std::io::{Result as IoResult, Write};
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};
use termwiz::escape::csi::{Sgr, CSI};
use termwiz::escape::{Action, DeviceControlMode};
use termwiz::input::KeyboardEncoding;
use termwiz::surface::{Line, SequenceNo};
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
        child_waiter: Receiver<(IoResult<ExitStatus>, Duration)>,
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

pub struct LocalPane {
    exit_notice: Receiver<()>,
    pane_id: PaneId,
    terminal: Mutex<Terminal>,
    tmux_status: Mutex<Option<Terminal>>,
    tmux_status_snapshot: Mutex<Vec<u8>>,
    tmux_surface_snapshot: Mutex<Option<(usize, usize, Vec<u8>)>>,
    tmux_selection_cache: Mutex<Option<(String, usize, usize, Arc<crate::pane::TmuxCopySelection>)>>,
    tmux_overlay: std::sync::atomic::AtomicBool,
    tmux_popup_frame: Mutex<Option<crate::pane::PopupFrame>>,
    tmux_client: std::sync::atomic::AtomicBool,
    tmux_strip_hidden: std::sync::atomic::AtomicBool,
    tmux_prompt_cursor: Mutex<Option<usize>>,
    process: Mutex<ProcessState>,
    pty: Mutex<Box<dyn MasterPty>>,
    writer: Mutex<Box<dyn Write + Send>>,
    domain_id: DomainId,
    tmux_domain: Mutex<Option<Arc<TmuxDomainState>>>,
    proc_list: Mutex<Option<CachedProcInfo>>,
    #[cfg(unix)]
    leader: Arc<Mutex<Option<CachedLeaderInfo>>>,
    command_description: String,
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
        let mut cursor = self.cursor_for_terminal(&mut self.terminal.lock());
        if self.tmux_domain.lock().is_some() {
            cursor.visibility = termwiz::surface::CursorVisibility::Hidden;
        }
        if let Some(domain) = Mux::get().get_domain(self.domain_id) {
            if let Some(tmux) = domain.downcast_ref::<TmuxDomain>() {
                if !tmux.cursor_is_active(self.pane_id) {
                    cursor.visibility = termwiz::surface::CursorVisibility::Hidden;
                }
            }
        }
        cursor
    }

    fn get_keyboard_encoding(&self) -> KeyboardEncoding {
        if self.tmux_client.load(std::sync::atomic::Ordering::Relaxed)
            || self.tmux_domain.lock().is_some()
        {
            // tmux owns application keyboard negotiation; keep GUI input on
            // the symbolic key path instead of writing encoded bytes directly.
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
        let mut dirty = terminal_get_dirty_lines(&mut self.terminal.lock(), lines.clone(), seqno);
        if self.tmux_status.lock().is_some() && lines.start < lines.end {
            dirty.add(lines.end - 1);
        }
        dirty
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
        if let Some((alt_top, primary)) = self.tmux_mode_images() {
            let mut merged = ModeImages { inner: with_lines, alt_top, primary };
            return self.with_lines_mut_impl(lines, &mut merged);
        }
        self.with_lines_mut_impl(lines, with_lines)
    }

    fn get_lines(&self, lines: Range<StableRowIndex>) -> (StableRowIndex, Vec<Line>) {
        crate::pane::impl_get_lines_via_with_lines(self, lines)
    }

    fn get_logical_lines(&self, lines: Range<StableRowIndex>) -> Vec<LogicalLine> {
        crate::pane::impl_get_logical_lines_via_get_lines(self, lines)
    }

    fn track_reading_position(&self, top: StableRowIndex) {
        self.terminal.lock().screen_mut().track_reading_position(top);
    }
    fn reading_row(&self) -> Option<StableRowIndex> {
        self.terminal.lock().screen().reading_row()
    }
    fn get_dimensions(&self) -> RenderableDimensions {
        let mut dims = terminal_get_dimensions(&mut self.terminal.lock());
        if self.tmux_status.lock().is_some() {
            dims.viewport_rows += 1;
            dims.scrollback_rows += 1;
        }
        dims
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
                    Ok((Ok(s), elapsed)) => Some((s, elapsed)),
                    Err(TryRecvError::Empty) => None,
                    _ => Some((ExitStatus::with_exit_code(1), Duration::ZERO)),
                };

                if let Some((status, elapsed)) = status {
                    self.terminal.lock().program_status_process_exited();
                    let success = match status.success() {
                        true => true,
                        false => configuration()
                            .clean_exit_codes
                            .contains(&status.exit_code()),
                    };

                    let config = configuration();
                    let quick = !*killed && elapsed < Duration::from_millis(config.quick_exit_hold_ms.unwrap_or(0));
                    let behavior = if quick { ExitBehavior::Hold } else {
                        self.exit_behavior().unwrap_or(config.exit_behavior)
                    };
                    match (behavior, success, killed) {
                        (ExitBehavior::Close, _, _) => *proc = ProcessState::Dead,
                        (ExitBehavior::CloseOnCleanExit, false, _) => {
                            brief = format!("⚠️  Process {cmd} didn't exit cleanly");
                            terse = format!("{status}.");
                            trailer = format!("{EXIT_BEHAVIOR}=\"CloseOnCleanExit\"");

                            *proc = ProcessState::DeadPendingClose { killed: false }
                        }
                        (ExitBehavior::CloseOnCleanExit, ..) => *proc = ProcessState::Dead,
                        (ExitBehavior::Hold, success, false) => {
                            trailer = if quick {
                                format!("Exited after {} ms. Close this pane when ready.", elapsed.as_millis())
                            } else {
                                format!("{EXIT_BEHAVIOR}=\"Hold\"")
                            };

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
        self.terminal.lock().perform_actions(actions)
    }

    fn mouse_event(&self, event: MouseEvent) -> Result<(), Error> {
        Mux::get().record_input_for_current_identity();
        if self.tmux_client.load(std::sync::atomic::Ordering::Relaxed) {
            if let Some(domain) = Mux::get().get_domain(self.domain_id) {
                if let Some(tmux) = domain.downcast_ref::<TmuxDomain>() {
                    if tmux.inner.send_client_mouse(self.pane_id, event)? {
                        return Ok(());
                    }
                }
            }
        }
        self.terminal.lock().mouse_event(event)
    }

    fn key_down(&self, key: KeyCode, mods: KeyModifiers) -> Result<(), Error> {
        Mux::get().record_input_for_current_identity();
        if self.tmux_domain.lock().is_some() {
            log::trace!("key: {:?}", key);
            if key == KeyCode::Char('q') {
                self.terminal.lock().send_paste("detach\n")?;
            }
            return Ok(());
        } else {
            // Preserve the server's actual key tables, prefix state and plugins.
            // Encoded PTY bytes cannot represent a client binding (send-keys -H
            // intentionally bypasses that binding layer).
            if let Some(domain) = Mux::get().get_domain(self.domain_id) {
                if let Some(tmux) = domain.downcast_ref::<TmuxDomain>() {
                    if tmux.inner.send_client_key(self.pane_id, key, mods)? {
                        return Ok(());
                    }
                }
            }
            self.terminal.lock().key_down(key, mods)
        }
    }

    fn key_up(&self, key: KeyCode, mods: KeyModifiers) -> Result<(), Error> {
        // The server's client key engine receives key presses. Sending a raw
        // application-encoded release as well bypasses that engine and can be
        // interpreted as another key by an application behind tmux.
        if self.tmux_client.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(());
        }
        Mux::get().record_input_for_current_identity();
        self.terminal.lock().key_up(key, mods)
    }

    fn resize(&self, size: TerminalSize) -> Result<(), Error> {
        let size = self.resize_status_row(size);
        self.pty.lock().resize(PtySize {
            rows: size.rows.try_into()?,
            cols: size.cols.try_into()?,
            pixel_width: size.pixel_width.try_into()?,
            pixel_height: size.pixel_height.try_into()?,
        })?;
        self.terminal.lock().resize(size);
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
        Ok(Some(self.pty.lock().try_clone_gathering_reader()?))
    }

    fn send_paste(&self, text: &str) -> Result<(), Error> {
        Mux::get().record_input_for_current_identity();
        if let Some(domain) = Mux::get().get_domain(self.domain_id) {
            if let Some(tmux) = domain.downcast_ref::<TmuxDomain>() {
                if tmux.inner.send_client_paste(self.pane_id, text)? {
                    return Ok(());
                }
            }
        }
        if self.tmux_domain.lock().is_some() {
            Ok(())
        } else {
            self.terminal.lock().send_paste(text)
        }
    }

    fn get_title(&self) -> String {
        if let Some(domain) = Mux::get().get_domain(self.domain_id) {
            if let Some(tmux) = domain.downcast_ref::<TmuxDomain>() {
                if let Some(title) = tmux.client_title() {
                    return title;
                }
            }
        }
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

    fn has_server_frame(&self) -> bool {
        self.tmux_overlay.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn popup_frame(&self) -> Option<crate::pane::PopupFrame> {
        self.tmux_popup_frame.lock().clone()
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

    fn tmux_copy_scroll_position(&self) -> Option<(isize, usize)> {
        self.copy_scroll_for_terminal(&self.terminal.lock())
    }

    fn wants_native_scroll(&self) -> bool {
        let virtual_pane = Mux::get()
            .get_domain(self.domain_id)
            .and_then(|d| {
                d.downcast_ref::<TmuxDomain>()
                    .map(|t| t.is_virtual_pane(self.pane_id))
            })
            .unwrap_or(false);
        let term = self.terminal.lock();
        self.tmux_client.load(std::sync::atomic::Ordering::Relaxed)
            && !virtual_pane
            && !term.is_mouse_grabbed()
            && !term.is_alt_screen_active()
    }

    fn is_mouse_grabbed(&self) -> bool {
        if self.tmux_client.load(std::sync::atomic::Ordering::Relaxed) {
            return true;
        }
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

        screen.for_each_display_line_in_stable_range(range, |sr, lines| {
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
            DeviceControlMode::ShortDeviceControl(packet)
                if packet.intermediates == [b'+'] && packet.byte == b'r' => {
                crate::rex_attach::handle(self.pane_id, packet.data);
            }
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
    notify_exit: smol::channel::Sender<()>,
    mut process: Box<dyn Child>,
) -> (
    Receiver<(IoResult<ExitStatus>, Duration)>,
    Box<dyn ChildKiller + Sync>,
    Option<u32>,
) {
    let pid = process.process_id();
    let signaller = process.clone_killer();

    let (tx, rx) = bounded(1);

    let started = Instant::now();
    std::thread::spawn(move || {
        let status = process.wait();
        tx.try_send((status, started.elapsed())).ok();
        drop(notify_exit);
        promise::spawn::spawn_into_main_thread(async move {
            let mux = Mux::get();
            mux.prune_dead_windows();
        })
        .detach();
    });

    (rx, signaller, pid)
}

impl LocalPane {
    /// Closing the channel wakes all observers without consuming the exit status.
    pub fn exit_notice(&self) -> Receiver<()> {
        self.exit_notice.clone()
    }

    pub(crate) fn set_tmux_prompt_cursor(&self, cursor: Option<usize>) {
        *self.tmux_prompt_cursor.lock() = cursor;
    }

    pub(crate) fn mark_tmux_client(&self) {
        self.tmux_client
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Publish an entire UI surface while holding the terminal lock. PTY
    /// writes can be parsed separately, exposing the clear before the labels.
    /// Hide the bottom row of the window chrome (the continuous window tab
    /// strip) while a GUI overlay, such as click copy, shows its indicator
    /// in a pane status row. The strip returns from the last snapshot.
    pub fn set_tmux_strip_hidden(&self, hidden: bool) {
        let snapshot = self.tmux_surface_snapshot.lock();
        if self.tmux_strip_hidden.swap(hidden, std::sync::atomic::Ordering::Relaxed) == hidden {
            return;
        }
        let mut terminal = self.terminal.lock();
        if hidden {
            let rows = terminal.get_size().rows;
            terminal.advance_bytes(format!("\x1b[{rows};1H\x1b[0m\x1b[2K").as_bytes());
        } else if let Some((_, _, bytes)) = snapshot.as_ref() {
            terminal.advance_bytes(bytes);
        }
        drop(terminal);
        drop(snapshot);
        Mux::notify_from_any_thread(MuxNotification::PaneOutput(self.pane_id));
    }

    pub(crate) fn set_tmux_surface(&self, bytes: &[u8]) {
        let mut snapshot = self.tmux_surface_snapshot.lock();
        let mut terminal = self.terminal.lock();
        let size = terminal.get_size();
        if snapshot.as_ref().map(|(cols, rows, old)|
            *cols == size.cols && *rows == size.rows && old.as_slice() == bytes
        ).unwrap_or(false) { return; }
        terminal.advance_bytes(bytes);
        if self.tmux_strip_hidden.load(std::sync::atomic::Ordering::Relaxed) {
            terminal.advance_bytes(format!("\x1b[{};1H\x1b[0m\x1b[2K", size.rows).as_bytes());
        }
        *snapshot = Some((size.cols, size.rows, bytes.to_vec()));
        drop(terminal);
        drop(snapshot);
        Mux::notify_from_any_thread(MuxNotification::PaneOutput(self.pane_id));
    }

    pub(crate) fn mark_tmux_chrome(&self) {
        self.mark_tmux_surface();
        self.terminal.lock().palette_mut().background.3 = 0.0;
    }

    pub(crate) fn mark_tmux_surface(&self) {
        self.mark_tmux_overlay();
        // Snapshot surfaces have explicit rows and columns. They must not
        // reflow into history when a resize races with an older snapshot.
        self.terminal.lock().advance_bytes(b"\x1b[?1049h\x1b[?7l");
    }

    pub(crate) fn set_tmux_popup_frame(&self, frame: Option<crate::pane::PopupFrame>) {
        *self.tmux_popup_frame.lock() = frame;
    }

    pub(crate) fn mark_tmux_overlay(&self) {
        self.tmux_overlay
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Resizes the tmux status row; returns the size left for the terminal.
    fn resize_status_row(&self, mut size: TerminalSize) -> TerminalSize {
        if let Some(status) = self.tmux_status.lock().as_mut() {
            let mut status_size = size;
            status_size.rows = 1;
            if status.get_size().cols != status_size.cols {
                self.tmux_status_snapshot.lock().clear();
            }
            status.resize(status_size);
            size.rows = size.rows.saturating_sub(1).max(1);
        }
        size
    }

    /// Reflows the local terminal (a tmux separator drag) without telling
    /// the pty: tmux is resized once, when the drag ends.
    pub(crate) fn resize_terminal_only(&self, size: TerminalSize) {
        let size = self.resize_status_row(size);
        // Like tmux, so nothing jumps when tmux's own screen arrives.
        self.terminal.lock().resize_like_tmux(size);
        Mux::notify_from_any_thread(MuxNotification::PaneOutput(self.pane_id));
    }

    pub(crate) fn ensure_tmux_status(&self) {
        let missing = self.tmux_status.lock().is_none();
        if missing {
            self.set_tmux_status(&[]);
        }
    }

    pub(crate) fn set_tmux_status(&self, bytes: &[u8]) {
        let mut status_guard = self.tmux_status.lock();
        let mut snapshot = self.tmux_status_snapshot.lock();
        if status_guard.is_some() && snapshot.as_slice() == bytes {
            return;
        }
        snapshot.clear();
        snapshot.extend_from_slice(bytes);
        let mut terminal = self.terminal.lock();
        if status_guard.is_none() {
            let mut size = terminal.get_size();
            size.rows = 1;
            *status_guard = Some(Terminal::new(
                size,
                terminal.get_config(),
                "WezTerm",
                config::wezterm_version(),
                Box::new(std::io::sink()),
            ));
            // A status row is UI, not scrollback: resizing must not reflow it.
            status_guard.as_mut().unwrap().advance_bytes(b"\x1b[?1049h");
            let mut size = terminal.get_size();
            size.rows = size.rows.saturating_sub(1).max(1);
            terminal.resize(size);
        }
        let status = status_guard.as_mut().unwrap();
        status.advance_bytes(b"\x0f\x1b[0m\x1b)0\x1b[?7l\x1b[H\x1b[2J");
        status.advance_bytes(bytes);
        // Bump the pane sequence so the GUI repaints the status row. Never
        // inject bytes into the application terminal here: DECSC would
        // overwrite the application's saved cursor (an instant prompt then
        // restores to the wrong row), and injected bytes can split an escape
        // sequence that the reader thread is in the middle of parsing.
        terminal.increment_seqno();
        drop(terminal);
        drop(status_guard);
        // Status snapshots bypass the PTY reader, so they must explicitly
        // invalidate the visible pane even when the application is idle.
        Mux::notify_from_any_thread(MuxNotification::PaneOutput(self.pane_id));
    }

    fn cursor_for_terminal(&self, terminal: &mut Terminal) -> StableCursorPosition {
        let mut cursor = terminal_get_cursor_position(terminal);
        if let Some(x) = *self.tmux_prompt_cursor.lock() {
            let dims = terminal_get_dimensions(terminal);
            cursor.x = x;
            cursor.y = dims.physical_top + dims.viewport_rows as isize;
            cursor.visibility = termwiz::surface::CursorVisibility::Visible;
        }
        cursor
    }

    fn copy_selection_for_terminal(&self, terminal: &Terminal) -> Option<Arc<crate::pane::TmuxCopySelection>> {
        use base64::Engine;
        if self.copy_scroll_for_terminal(terminal).is_none() { return None; }
        let text = terminal.user_vars().get("WEZTERM_TMUX_COPY_SELECTION")?;
        if text.is_empty() { self.tmux_selection_cache.lock().take(); return None; }
        let size = terminal.get_size();
        let mut cache = self.tmux_selection_cache.lock();
        if let Some((old, cols, rows, selection)) = cache.as_ref() {
            if old == text && *cols == size.cols && *rows == size.rows { return Some(selection.clone()); }
        }
        let mut parts = text.split('|');
        let values: Vec<i64> = parts.next()?.split_whitespace().map(str::parse).collect::<Result<_, _>>().ok()?;
        let endpoints: [i64; 8] = values.try_into().ok()?;
        let mut variants = Vec::new();
        for _ in 0..2 {
            let bytes = base64::engine::general_purpose::STANDARD.decode(parts.next()?).ok()?;
            let escaped = String::from_utf8(bytes).ok()?;
            let raw = termwiz::tmux_cc::unvis(&escaped).ok()?;
            let raw = crate::tmux_keys::tmux_acs_extensions(&raw);
            let raw = raw.strip_suffix('\n').unwrap_or(&raw).replace('\n', "\r\n");
            let mut term = Terminal::new(size, terminal.get_config(), "WezTerm", config::wezterm_version(), Box::new(std::io::sink()));
            term.advance_bytes(b"\x1b[?1049h\x0f\x1b)0\x1b[?7l");
            term.advance_bytes(raw.as_bytes());
            let top = terminal_get_dimensions(&mut term).physical_top;
            variants.push(terminal_get_lines(&mut term, top..top + size.rows as isize).1);
        }
        let selection = Arc::new(crate::pane::TmuxCopySelection { endpoints, plain: variants.remove(0), styled: variants.remove(0) });
        *cache = Some((text.clone(), size.cols, size.rows, selection.clone()));
        Some(selection)
    }

    fn copy_scroll_for_terminal(&self, term: &Terminal) -> Option<(isize, usize)> {
        if !self.tmux_client.load(std::sync::atomic::Ordering::Relaxed) { return None; }
        let position = term.user_vars().get("WEZTERM_TMUX_COPY_SCROLL")?.parse().ok()?;
        Some((position, term.get_size().rows))
    }

    pub fn new(
        pane_id: PaneId,
        mut terminal: Terminal,
        process: Box<dyn Child + Send>,
        pty: Box<dyn MasterPty>,
        writer: Box<dyn Write + Send>,
        domain_id: DomainId,
        command_description: String,
    ) -> Self {
        let (notify_exit, exit_notice) = bounded(1);
        let (process, signaller, pid) = split_child(notify_exit, process);

        terminal.set_device_control_handler(Box::new(LocalPaneDCSHandler {
            pane_id,
            tmux_domain: None,
        }));
        terminal.set_notification_handler(Box::new(LocalPaneNotifHandler { pane_id }));

        Self {
            pane_id,
            exit_notice,
            terminal: Mutex::new(terminal),
            tmux_status: Mutex::new(None),
            tmux_status_snapshot: Mutex::new(Vec::new()),
            tmux_surface_snapshot: Mutex::new(None),
            tmux_selection_cache: Mutex::new(None),
            tmux_overlay: std::sync::atomic::AtomicBool::new(false),
            tmux_popup_frame: Mutex::new(None),
            tmux_client: std::sync::atomic::AtomicBool::new(false),
            tmux_strip_hidden: std::sync::atomic::AtomicBool::new(false),
            tmux_prompt_cursor: Mutex::new(None),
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
        }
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

impl Drop for LocalPane {
    fn drop(&mut self) {
        // Avoid lingering zombies if we can, but don't block forever.
        // <https://github.com/wezterm/wezterm/issues/558>
        if let ProcessState::Running { signaller, .. } = &mut *self.process.lock() {
            let _ = signaller.kill();
        }
    }
}

impl LocalPane {
    fn with_lines_mut_impl(&self, lines: Range<StableRowIndex>, with_lines: &mut dyn WithPaneLines) {
        let mut status = self.tmux_status.lock();
        if let Some(status) = status.as_mut() {
            // The border/status row belongs to the client UI, never to the
            // application scrollback. Keep it pinned while native scrolling.
            // Resizing can reflow the one-row terminal into scrollback. Stable
            // row zero then contains an old tab strip, not the current status.
            let top = terminal_get_dimensions(status).physical_top;
            let (_, mut status_lines) = terminal_get_lines(status, top..top + 1);
            let Some(status_line) = status_lines.first_mut() else {
                return;
            };
            let mut terminal = self.terminal.lock();
            with_lines.set_tmux_copy_selection(self.copy_selection_for_terminal(&terminal));
            with_lines.set_tmux_copy_scroll_position(self.copy_scroll_for_terminal(&terminal), self.cursor_for_terminal(&mut terminal));
            let dims = terminal_get_dimensions(&mut terminal);
            let status_row = dims.physical_top + dims.viewport_rows as isize;
            let pinned_viewport = lines.end - lines.start == dims.viewport_rows as isize + 1;
            if !pinned_viewport && !(lines.start <= status_row && status_row < lines.end) {
                terminal_with_lines_mut(&mut terminal, lines, with_lines);
                return;
            }
            let screen = terminal.screen_mut();
            let content = lines.start..if pinned_viewport {
                lines.end.saturating_sub(1)
            } else {
                lines.end.min(status_row)
            };
            let physical = screen.stable_range(&content);
            let first = if physical.is_empty() {
                lines.start
            } else {
                screen.phys_to_stable_row_index(physical.start)
            };
            screen.with_phys_lines_mut(physical, |content| {
                let mut combined: Vec<&mut Line> = content.iter_mut().map(|l| &mut **l).collect();
                combined.push(status_line);
                with_lines.with_lines_mut(first, &mut combined);
            });
        } else {
            let mut terminal = self.terminal.lock();
            with_lines.set_tmux_copy_selection(self.copy_selection_for_terminal(&terminal));
            with_lines.set_tmux_copy_scroll_position(self.copy_scroll_for_terminal(&terminal), self.cursor_for_terminal(&mut terminal));
            terminal_with_lines_mut(&mut terminal, lines, with_lines)
        }
    }

    /// While a tmux mode screen (copy mode) replaces the primary screen,
    /// return the alt screen's first stable row and the primary/history lines
    /// shown at each mode row. tmux mode captures are text only; images live
    /// in the native history.
    fn tmux_mode_images(&self) -> Option<(StableRowIndex, Vec<Line>)> {
        let terminal = self.terminal.lock();
        if !terminal.tmux_mode_replaces_primary() {
            return None;
        }
        let (position, rows) = self.copy_scroll_for_terminal(&terminal)?;
        let primary = terminal.primary_screen();
        let total = primary.scrollback_rows() as isize;
        let start = total - rows as isize - position;
        let end = (start + rows as isize).min(total);
        if end <= 0 {
            return None;
        }
        // Runs every frame in copy mode: test in place, copy only with images.
        let range = start.max(0) as usize..end as usize;
        if !primary.has_images_in_phys_range(range.clone()) {
            return None;
        }
        let mut lines = vec![Line::with_width(0, 0); (-start).max(0) as usize];
        lines.extend(primary.lines_in_phys_range(range));
        let alt_top = terminal.screen().visible_row_to_stable_row(0);
        Some((alt_top, lines))
    }
}

struct ModeImages<'a> {
    inner: &'a mut dyn WithPaneLines,
    alt_top: StableRowIndex,
    primary: Vec<Line>,
}

impl WithPaneLines for ModeImages<'_> {
    fn set_tmux_copy_selection(&mut self, selection: Option<Arc<crate::pane::TmuxCopySelection>>) {
        self.inner.set_tmux_copy_selection(selection)
    }
    fn set_tmux_copy_scroll_position(&mut self, position: Option<(isize, usize)>, cursor: StableCursorPosition) {
        self.inner.set_tmux_copy_scroll_position(position, cursor)
    }
    fn with_lines_mut(&mut self, first_row: StableRowIndex, lines: &mut [&mut Line]) {
        let mut merged: Vec<Line> = Vec::with_capacity(lines.len());
        for (i, line) in lines.iter().enumerate() {
            let mut line: Line = (**line).clone();
            let row = first_row + i as StableRowIndex - self.alt_top;
            if let Some(src) = (row >= 0).then(|| self.primary.get(row as usize)).flatten() {
                for x in 0..src.len() {
                    let Some(images) = src.get_cell(x).and_then(|c| c.attrs().images()) else {
                        continue;
                    };
                    if line.len() <= x {
                        let seqno = line.current_seqno();
                        line.resize(x + 1, seqno);
                    }
                    if let Some(cell) = line.cells_mut_for_attr_changes_only().get_mut(x) {
                        for image in images {
                            cell.attrs_mut().attach_image(Box::new(image));
                        }
                    }
                }
            }
            merged.push(line);
        }
        let mut refs: Vec<&mut Line> = merged.iter_mut().collect();
        self.inner.with_lines_mut(first_row, &mut refs);
    }
}

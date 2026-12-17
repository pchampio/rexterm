//! GuiWin represents a Gui TermWindow (as opposed to a Mux window) in lua code
use super::luaerr;
use crate::termwindow::TermWindowNotif;
use crate::TermWindow;
use config::keyassignment::{ClipboardCopyDestination, KeyAssignment};
use luahelper::*;
use mlua::{UserData, UserDataMethods, UserDataRef};
use mux::pane::PaneId;
use mux::window::WindowId as MuxWindowId;
use mux::Mux;
use mux_lua::MuxPane;
use termwiz_funcs::lines_to_escapes;
use wezterm_dynamic::{FromDynamic, ToDynamic};
use wezterm_toast_notification::ToastNotification;
use window::{Connection, ConnectionOps, DeadKeyStatus, WindowOps, WindowState};

/// Where the last click on the right status landed, in cells from its right
/// end, for each window: the status holds several buttons (Tailscale, the
/// agents), and `right-status-click` handlers ask which one.
pub static RIGHT_STATUS_CLICK: std::sync::Mutex<Vec<(MuxWindowId, usize)>> = std::sync::Mutex::new(Vec::new());

pub fn set_right_status_click(window: MuxWindowId, from_right: usize) {
    let mut clicks = RIGHT_STATUS_CLICK.lock().unwrap();
    clicks.retain(|(w, _)| *w != window);
    clicks.push((window, from_right));
}

#[derive(Clone)]
pub struct GuiWin {
    pub mux_window_id: MuxWindowId,
    pub window: ::window::Window,
}

impl GuiWin {
    pub fn new(term_window: &TermWindow) -> Self {
        let window = term_window.window.clone().unwrap();
        let mux_window_id = term_window.mux_window_id;
        Self {
            window,
            mux_window_id,
        }
    }
}

impl UserData for GuiWin {
    fn add_methods<'lua, M: UserDataMethods<'lua, Self>>(methods: &mut M) {
        methods.add_meta_method(mlua::MetaMethod::ToString, |_, this, _: ()| {
            Ok(format!(
                "GuiWin(mux_window_id:{}, pid:{})",
                this.mux_window_id,
                unsafe { libc::getpid() }
            ))
        });

        methods.add_method("window_id", |_, this, _: ()| Ok(this.mux_window_id));
        methods.add_method("mux_window", |_, this, _: ()| {
            Ok(mux_lua::MuxWindow(this.mux_window_id))
        });
        methods.add_method("active_tab", |_, this, _: ()| {
            let mux = Mux::try_get().ok_or_else(|| mlua::Error::external("cannot get Mux!?"))?;
            let window = mux.get_window(this.mux_window_id).ok_or_else(|| {
                mlua::Error::external(format!("invalid window {}", this.mux_window_id))
            })?;
            Ok(window
                .get_active_tab()
                .map(|tab| mux_lua::MuxTab(tab.tab_id())))
        });

        methods.add_method(
            "set_inner_size",
            |_, this, (width, height): (usize, usize)| {
                this.window
                    .notify(TermWindowNotif::SetInnerSize { width, height });
                Ok(())
            },
        );
        methods.add_method("set_position", |_, this, (x, y): (isize, isize)| {
            this.window.set_window_position(euclid::point2(x, y));
            Ok(())
        });
        methods.add_method("maximize", |_, this, _: ()| {
            this.window.maximize();
            Ok(())
        });
        methods.add_method("restore", |_, this, _: ()| {
            this.window.restore();
            Ok(())
        });
        methods.add_method("toggle_fullscreen", |_, this, _: ()| {
            this.window.toggle_fullscreen();
            Ok(())
        });
        methods.add_method("focus", |_, this, _: ()| {
            this.window.focus();
            Ok(())
        });
        methods.add_method(
            "toast_notification",
            |_, _, (title, message, url, timeout): (String, String, Option<String>, Option<u64>)| {
                wezterm_toast_notification::show(ToastNotification {
                    title,
                    message,
                    url,
                    timeout: timeout.map(std::time::Duration::from_millis)
                });
                Ok(())
            },
        );
        methods.add_method("get_appearance", |_, _, _: ()| {
            Ok(Connection::get().unwrap().get_appearance().to_string())
        });
        methods.add_method("set_right_status", |_, this, (status, buttons): (String, Option<usize>)| {
            this.window.notify(TermWindowNotif::SetRightStatus(status, buttons.unwrap_or(0)));
            Ok(())
        });
        methods.add_method("set_status_message", |_, this, status: String| {
            this.window.notify(TermWindowNotif::SetStatusMessage(status));
            Ok(())
        });
        methods.add_method("set_marked_pane", |_, this, id: Option<PaneId>| {
            this.window.notify(TermWindowNotif::Apply(Box::new(move |window| {
                window.set_marked_pane(id);
            })));
            Ok(())
        });
        methods.add_method("download_progress", |_, this, _: ()| {
            Ok(Mux::get().get_window(this.mux_window_id).and_then(|w| w.download_progress()))
        });
        methods.add_method("upload_progress", |_, this, _: ()| {
            Ok(Mux::get().get_window(this.mux_window_id).and_then(|w| w.upload_progress()))
        });
        methods.add_method("show_in_folder", |_, _, paths: Vec<String>| {
            std::thread::spawn(move || show_in_folder(&paths));
            Ok(())
        });
        // The cell of the last right-status click, counted from the status's
        // right end (0 is the last cell), or nil.
        methods.add_method("right_status_click", |_, this, _: ()| {
            Ok(RIGHT_STATUS_CLICK.lock().unwrap().iter()
                .find(|(w, _)| *w == this.mux_window_id).map(|(_, c)| *c))
        });
        // The image viewer over the whole window: {path=PATH} (a file of
        // this machine) or {ticket=JSON} (Rex server wezterm.image_preview).
        methods.add_method("preview_image", |_, this, args: mlua::Table| {
            let source = match (args.get::<_, Option<String>>("path")?, args.get::<_, Option<String>>("ticket")?) {
                (_, Some(ticket)) => crate::termwindow::image_viewer::Source::Ticket(ticket),
                (Some(path), None) => crate::termwindow::image_viewer::Source::File(path.into()),
                (None, None) => return Err(mlua::Error::external("preview_image: expected path or ticket")),
            };
            this.window.notify(TermWindowNotif::Apply(Box::new(move |window| {
                window.open_image_viewer(source);
            })));
            Ok(())
        });
        // Screen recording of this window to an mp4 file (built-in H.264 and AAC): its
        // frames without the tab bar and the OSC 7377 audio. {path=FILE} is optional (default
        // ~/Videos/rexterm-DATE.mp4). Event recording-finished at the end.
        methods.add_method("start_recording", |_, this, args: Option<mlua::Table>| {
            let path = match args {
                Some(args) => args.get::<_, Option<String>>("path")?.map(std::path::PathBuf::from),
                None => None,
            };
            this.window.notify(TermWindowNotif::Apply(Box::new(move |window| {
                window.start_recording(path);
            })));
            Ok(())
        });
        methods.add_method("stop_recording", |_, this, _: ()| {
            this.window.notify(TermWindowNotif::Apply(Box::new(|window| {
                window.stop_recording();
            })));
            Ok(())
        });
        // {seconds=N, path=FILE} while this window records, else nil.
        methods.add_method("recording", |lua, this, _: ()| {
            let found = crate::termwindow::recorder::RECORDING.lock().unwrap().iter()
                .find(|(w, _, _)| *w == this.mux_window_id)
                .map(|(_, started, path)| (started.elapsed().as_secs_f64(), path.clone()));
            match found {
                Some((seconds, path)) => {
                    let table = lua.create_table()?;
                    table.set("seconds", seconds)?;
                    table.set("path", path)?;
                    Ok(Some(table))
                }
                None => Ok(None),
            }
        });
        // The end of the last recording: {path=FILE} or {error=TEXT}.
        methods.add_method("recording_result", |lua, this, _: ()| {
            let found = crate::termwindow::recorder::RESULT.lock().unwrap().iter()
                .find(|(w, _)| *w == this.mux_window_id).map(|(_, r)| r.clone());
            match found {
                Some(result) => {
                    let table = lua.create_table()?;
                    match result {
                        Ok(path) => table.set("path", path)?,
                        Err(error) => table.set("error", error)?,
                    }
                    Ok(Some(table))
                }
                None => Ok(None),
            }
        });
        // The file that the image viewer saved last (event image-preview-saved).
        methods.add_method("image_preview_saved", |_, this, _: ()| {
            Ok(crate::termwindow::image_viewer::SAVED.lock().unwrap().iter()
                .find(|(w, _)| *w == this.mux_window_id).map(|(_, p)| p.clone()))
        });
        // The image viewer's state as JSON (tests), or nil when it is closed.
        methods.add_async_method("image_viewer_state", |_, this, _: ()| async move {
            let (tx, rx) = smol::channel::bounded(1);
            this.window.notify(TermWindowNotif::Apply(Box::new(move |term_window| {
                tx.try_send(term_window.image_viewer_state().map(|v| v.to_string())).ok();
            })));
            rx.recv().await.map_err(|e| anyhow::anyhow!("{:#}", e)).map_err(luaerr)
        });
        methods.add_method("set_tab_bar_rule", |_, this, enabled: bool| {
            this.window.notify(TermWindowNotif::SetTabBarRule(enabled));
            Ok(())
        });
        methods.add_method("set_left_status", |_, this, status: String| {
            this.window.notify(TermWindowNotif::SetLeftStatus(status));
            Ok(())
        });
        methods.add_async_method("get_dimensions", |_, this, _: ()| async move {
            let (tx, rx) = smol::channel::bounded(1);
            this.window.notify(TermWindowNotif::GetDimensions(tx));
            let (dims, window_state) = rx
                .recv()
                .await
                .map_err(|e| anyhow::anyhow!("{:#}", e))
                .map_err(luaerr)?;

            #[derive(FromDynamic, ToDynamic)]
            struct Dims {
                pixel_width: usize,
                pixel_height: usize,
                dpi: usize,
                is_full_screen: bool,
            }
            impl_lua_conversion_dynamic!(Dims);

            let dims = Dims {
                pixel_width: dims.pixel_width,
                pixel_height: dims.pixel_height,
                dpi: dims.dpi,
                is_full_screen: window_state.contains(WindowState::FULL_SCREEN),
                // FIXME: expose other states here
            };
            Ok(dims)
        });
        methods.add_async_method(
            "get_selection_text_for_pane",
            |_, this, pane: UserDataRef<MuxPane>| async move {
                let (tx, rx) = smol::channel::bounded(1);
                this.window.notify(TermWindowNotif::GetSelectionForPane {
                    pane_id: pane.0,
                    tx,
                });
                let text = rx
                    .recv()
                    .await
                    .map_err(|e| anyhow::anyhow!("{:#}", e))
                    .map_err(luaerr)?;

                Ok(text)
            },
        );
        methods.add_async_method("selection_state", |lua,this,pane:UserDataRef<MuxPane>| async move {
            let (tx,rx)=smol::channel::bounded(1);let id=pane.0;
            this.window.notify(TermWindowNotif::Apply(Box::new(move |window| {
                let selection=*window.selection(id);tx.try_send(selection).ok();
            })));
            let selection=rx.recv().await.map_err(mlua::Error::external)?;
            let Some(range)=selection.range else{return Ok(mlua::Value::Nil)};
            let result=lua.create_table()?;result.set("block",selection.rectangular)?;
            for (name,coordinate) in [("start",range.start),("end",range.end)] {
                let point=lua.create_table()?;
                point.set("x",match coordinate.x {crate::selection::SelectionX::Cell(x)=>x,crate::selection::SelectionX::BeforeZero=>0})?;
                point.set("y",coordinate.y)?;result.set(name,point)?;
            }
            Ok(mlua::Value::Table(result))
        });
        methods.add_async_method("copy_mode_state", |lua,this,pane:UserDataRef<MuxPane>| async move {
            let (tx,rx)=smol::channel::bounded(1);let id=pane.0;
            this.window.notify(TermWindowNotif::Apply(Box::new(move |window| {
                let state=window.pane_state(id).overlay.as_ref().and_then(|o|o.pane.downcast_ref::<crate::overlay::copy::CopyOverlay>()).map(|o|(o.cursor_and_selection(),o.jump_state()));
                tx.try_send(state).ok();
            })));
            let Some(((x,y,start,block,viewport,results,pattern,editing,commands),(labels,marks,jump_pending)))=rx.recv().await.map_err(mlua::Error::external)? else{return Ok(mlua::Value::Nil)};
            let result=lua.create_table()?;result.set("x",x)?;result.set("y",y)?;result.set("block",block)?;
            result.set("viewport",viewport)?;result.set("search_results",results)?;result.set("pattern",pattern)?;result.set("editing_search",editing)?;result.set("highlight_commands",commands)?;
            // f/t: the labels on the screen, the highlighted matches, and a jump that waits for its target.
            let jump_labels=lua.create_table()?;
            for (label,y,x) in labels {let l=lua.create_table()?;l.set("label",label.to_string())?;l.set("y",y)?;l.set("x",x)?;jump_labels.push(l)?;}
            result.set("jump_labels",jump_labels)?;result.set("jump_marks",marks)?;result.set("jump_pending",jump_pending)?;
            if let Some((x,y))=start {let selection=lua.create_table()?;selection.set("x",x)?;selection.set("y",y)?;result.set("start",selection)?;}
            Ok(mlua::Value::Table(result))
        });
        methods.add_async_method("click_copy_active", |_, this, pane: UserDataRef<MuxPane>| async move {
            let (tx, rx) = smol::channel::bounded(1);
            let id = pane.0;
            this.window.notify(TermWindowNotif::Apply(Box::new(move |window| {
                let active = window.pane_state(id).overlay.as_ref()
                    .and_then(|o| o.pane.downcast_ref::<crate::overlay::QuickSelectOverlay>())
                    .is_some_and(|o| o.is_click_copy());
                tx.try_send(active).ok();
            })));
            rx.recv().await.map_err(mlua::Error::external)
        });
        methods.add_async_method("current_event", |lua, this, _: ()| async move {
            let (tx, rx) = smol::channel::bounded(1);
            this.window
                .notify(TermWindowNotif::Apply(Box::new(move |term_window| {
                    tx.try_send(term_window.current_event.to_dynamic()).ok();
                })));
            let result = rx.recv().await.map_err(mlua::Error::external)?;
            luahelper::dynamic_to_lua_value(lua, result)
        });
        methods.add_async_method(
            "perform_action",
            |_, this, (assignment, pane): (KeyAssignment, UserDataRef<MuxPane>)| async move {
                let (tx, rx) = smol::channel::bounded(1);
                this.window.notify(TermWindowNotif::PerformAssignment {
                    pane_id: pane.0,
                    assignment,
                    tx: Some(tx),
                });
                let result = rx.recv().await.map_err(mlua::Error::external)?;
                result.map_err(mlua::Error::external)
            },
        );
        methods.add_async_method("effective_config", |_, this, _: ()| async move {
            let (tx, rx) = smol::channel::bounded(1);
            this.window.notify(TermWindowNotif::GetEffectiveConfig(tx));
            let config = rx
                .recv()
                .await
                .map_err(|e| anyhow::anyhow!("{:#}", e))
                .map_err(luaerr)?;

            Ok((*config).clone())
        });
        methods.add_async_method("get_config_overrides", |lua, this, _: ()| async move {
            let (tx, rx) = smol::channel::bounded(1);
            this.window.notify(TermWindowNotif::GetConfigOverrides(tx));
            let overrides = rx
                .recv()
                .await
                .map_err(|e| anyhow::anyhow!("{:#}", e))
                .map_err(luaerr)?;

            dynamic_to_lua_value(lua, overrides)
        });
        methods.add_method("set_config_overrides", |_, this, value: mlua::Value| {
            let value = lua_value_to_dynamic(value)?;
            this.window
                .notify(TermWindowNotif::SetConfigOverrides(value));
            Ok(())
        });
        methods.add_async_method("is_focused", |_, this, _: ()| async move {
            let (tx, rx) = smol::channel::bounded(1);
            this.window
                .notify(TermWindowNotif::Apply(Box::new(move |term_window| {
                    tx.try_send(term_window.focused.is_some()).ok();
                })));
            let result = rx
                .recv()
                .await
                .map_err(|e| anyhow::anyhow!("{:#}", e))
                .map_err(luaerr)?;

            Ok(result)
        });
        methods.add_async_method("leader_is_active", |_, this, _: ()| async move {
            let (tx, rx) = smol::channel::bounded(1);
            this.window
                .notify(TermWindowNotif::Apply(Box::new(move |term_window| {
                    tx.try_send(term_window.leader_is_active()).ok();
                })));
            let result = rx
                .recv()
                .await
                .map_err(|e| anyhow::anyhow!("{:#}", e))
                .map_err(luaerr)?;

            Ok(result)
        });
        methods.add_async_method("composition_status", |_, this, _: ()| async move {
            let (tx, rx) = smol::channel::bounded(1);
            this.window
                .notify(TermWindowNotif::Apply(Box::new(move |term_window| {
                    tx.try_send(match term_window.composition_status() {
                        DeadKeyStatus::None => None,
                        DeadKeyStatus::Composing(s) => Some(s.clone()),
                    })
                    .ok();
                })));
            let result = rx
                .recv()
                .await
                .map_err(|e| anyhow::anyhow!("{:#}", e))
                .map_err(luaerr)?;

            Ok(result)
        });
        methods.add_async_method("active_key_table", |_, this, _: ()| async move {
            let (tx, rx) = smol::channel::bounded(1);
            this.window
                .notify(TermWindowNotif::Apply(Box::new(move |term_window| {
                    tx.try_send(term_window.current_key_table_name()).ok();
                })));
            let result = rx
                .recv()
                .await
                .map_err(|e| anyhow::anyhow!("{:#}", e))
                .map_err(luaerr)?;

            Ok(result)
        });
        methods.add_async_method("keyboard_modifiers", |_, this, _: ()| async move {
            let (tx, rx) = smol::channel::bounded(1);
            this.window
                .notify(TermWindowNotif::Apply(Box::new(move |term_window| {
                    tx.try_send(term_window.current_modifier_and_led_state())
                        .ok();
                })));
            let (mods, leds) = rx
                .recv()
                .await
                .map_err(|e| anyhow::anyhow!("{:#}", e))
                .map_err(luaerr)?;

            Ok((mods.to_string(), leds.to_string()))
        });
        methods.add_async_method("active_pane", |_, this, _: ()| async move {
            let (tx, rx) = smol::channel::bounded(1);
            this.window
                .notify(TermWindowNotif::Apply(Box::new(move |term_window| {
                    tx.try_send(
                        term_window
                            .get_active_pane_or_overlay()
                            .map(|pane| MuxPane(pane.pane_id())),
                    )
                    .ok();
                })));
            let result = rx
                .recv()
                .await
                .map_err(|e| anyhow::anyhow!("{:#}", e))
                .map_err(luaerr)?;

            Ok(result)
        });
        methods.add_method("active_workspace", |_, _, _: ()| {
            let mux = Mux::try_get()
                .ok_or_else(|| anyhow::anyhow!("no mux?"))
                .map_err(luaerr)?;
            Ok(mux.active_workspace().to_string())
        });
        methods.add_method(
            "copy_to_clipboard",
            |_, this, (text, clipboard): (String, Option<ClipboardCopyDestination>)| {
                let clipboard = clipboard.unwrap_or_default();
                this.window
                    .notify(TermWindowNotif::Apply(Box::new(move |term_window| {
                        term_window.copy_to_clipboard(clipboard, text);
                    })));
                Ok(())
            },
        );
        methods.add_async_method(
            "get_selection_escapes_for_pane",
            |_, this, pane: UserDataRef<MuxPane>| async move {
                let (tx, rx) = smol::channel::bounded(1);
                let pane_id = pane.0;
                this.window
                    .notify(TermWindowNotif::Apply(Box::new(move |term_window| {
                        fn do_it(
                            pane_id: PaneId,
                            term_window: &mut TermWindow,
                        ) -> anyhow::Result<String> {
                            let mux = Mux::try_get().ok_or_else(|| anyhow::anyhow!("no mux"))?;
                            let pane = mux
                                .get_pane(pane_id)
                                .ok_or_else(|| anyhow::anyhow!("invalid pane {pane_id}"))?;
                            let lines = term_window.selection_lines(&pane);
                            lines_to_escapes(lines)
                        }
                        tx.try_send(do_it(pane_id, term_window).map_err(|err| format!("{err:#}")))
                            .ok();
                    })));
                let result = rx.recv().await.map_err(mlua::Error::external)?;

                Ok(result)
            },
        );
    }
}

/// Reveal saved files on the GUI machine. Never send a file to its default
/// application, even if the desktop has no file selection service.
fn show_in_folder(paths: &[String]) {
    use std::path::Path;
    use std::process::{Command, Stdio};

    let files: Vec<_> = paths.iter().map(Path::new).filter(|p| p.is_absolute()).collect();
    let Some(parent) = files.first().and_then(|p| p.parent()) else { return };
    let cosmic = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default()
        .split(':').any(|name| name.eq_ignore_ascii_case("cosmic"));
    // COSMIC Files accepts a file path directly and selects it in its parent.
    if cosmic && Command::new("cosmic-files").args(&files).status().is_ok_and(|s| s.success()) {
        return;
    }
    let uris: Vec<_> = files.iter().filter_map(|p| url::Url::from_file_path(p).ok()).collect();
    if !uris.is_empty() && Command::new("busctl")
        .args(["--user", "--timeout=5s", "call", "org.freedesktop.FileManager1",
               "/org/freedesktop/FileManager1", "org.freedesktop.FileManager1", "ShowItems", "ass"])
        .arg(uris.len().to_string()).args(uris.iter().map(url::Url::as_str)).arg("")
        .stdout(Stdio::null()).stderr(Stdio::null())
        .status().is_ok_and(|s| s.success()) {
        return;
    }
    wezterm_open_url::open_url(&parent.to_string_lossy());
}

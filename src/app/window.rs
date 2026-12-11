//! The main window going to the tray and back, launch commands, and quitting.

use std::{rc::Rc, time::Duration};

use slint::{
    CloseRequestResponse, ComponentHandle, Timer,
    winit_030::{WinitWindowAccessor, winit::window::Window},
};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_TRANSITIONS_FORCEDISABLED, DwmGetWindowAttribute, DwmSetWindowAttribute,
};

use super::App;
use crate::{
    Api as ApiGlobal, AppWindow,
    api::Route,
    i18n::tr,
    launch::Command,
    platform::tray::{Action, MenuState, Tray},
};

/// How long the window stays minimised before the artwork cache shrinks to
/// what a hidden window needs; going to the tray shrinks it at once.
const TRIM_ARTWORK_AFTER: Duration = Duration::from_secs(10);
/// Going to the tray, the frame that drops the GPU surface is drawn by then.
const HIDE_AFTER: Duration = Duration::from_millis(100);

/// Off, going to the tray and back is immediate.
fn set_animated(window: &Window, on: bool) {
    let Some(hwnd) = crate::hwnd(window) else {
        return;
    };
    let disabled = i32::from(!on);
    // SAFETY: `hwnd` is this live window's; the BOOL is read from `disabled`,
    // which outlives the call.
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_TRANSITIONS_FORCEDISABLED as u32,
            (&raw const disabled).cast(),
            size_of::<i32>() as u32,
        )
    };
}

pub(super) fn is_shown(ui: &AppWindow) -> bool {
    ui.window().is_visible() && !crate::is_minimized(ui)
}

/// Cloaked, as on another virtual desktop, which neither hides nor minimises it.
pub(super) fn is_cloaked(ui: &AppWindow) -> bool {
    ui.window()
        .with_winit_window(|window| {
            let hwnd = crate::hwnd(window)?;
            let mut cloaked = 0u32;
            // SAFETY: `hwnd` is this live window's; DWM writes one DWORD into
            // `cloaked`, which outlives the call.
            let hr = unsafe {
                DwmGetWindowAttribute(
                    hwnd,
                    DWMWA_CLOAKED as u32,
                    (&raw mut cloaked).cast(),
                    size_of::<u32>() as u32,
                )
            };
            Some(hr >= 0 && cloaked != 0)
        })
        .flatten()
        .unwrap_or(false)
}

impl App {
    pub(super) fn attach_tray(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let ui = self.ui.clone();
        let tray = Tray::new(
            move |action| {
                if let Some(app) = weak.upgrade() {
                    app.tray_action(action);
                }
            },
            move || {
                ui.upgrade()
                    .map(|ui| MenuState {
                        shown: is_shown(&ui),
                        mini_open: ui.get_mini_open(),
                        playing: ui.global::<ApiGlobal>().get_is_playing(),
                        has_track: ui.get_has_track(),
                    })
                    .unwrap_or_default()
            },
        );
        if let Some(tray) = tray {
            tray.set_visible(self.state.borrow().settings.close_to_tray);
            let _ = self.tray.set(tray);
        }
    }

    pub(super) fn set_close_to_tray(&self, on: bool) {
        self.update_settings(|s| s.close_to_tray = on);
        if let Some(tray) = self.tray.get() {
            tray.set_visible(on);
        }
    }

    fn tray_action(self: &Rc<Self>, action: Action) {
        match action {
            Action::Toggle if is_shown(&self.ui()) => self.hide_to_tray(),
            Action::ShowHide if self.in_front() => {
                if self.state.borrow().settings.close_to_tray {
                    self.hide_to_tray();
                } else {
                    // No tray icon to come back from, so just minimise.
                    self.ui()
                        .window()
                        .with_winit_window(|window| window.set_minimized(true));
                }
            }
            Action::Toggle | Action::ShowHide | Action::Show => self.show_window(),
            Action::Launch(command) => {
                self.show_window();
                self.launch(command);
            }
            Action::MiniPlayer => self.toggle_mini_player(),
            Action::PlayPause => self.toggle_play(),
            Action::Next => self.skip(),
            Action::Previous => self.previous(),
            Action::Volume(step) => {
                let volume = self.state.borrow().settings.volume + step;
                self.set_volume(volume.clamp(0.0, 1.0));
            }
            Action::Quit => self.quit(),
            Action::EndSession => {
                crate::update::cancel_pending();
                self.quit();
            }
            Action::SettingChanged => self.follow_system_look(),
            Action::PowerChanged => self.power_changed(),
        }
    }

    fn power_changed(self: &Rc<Self>) {
        let saving = crate::platform::battery_saver();
        if self.saving_power.replace(saving) == saving {
            return;
        }
        if saving {
            self.stop_motion();
            self.forget_guess();
            self.cancel_prefetches(None);
            self.stop_quiet_download();
        } else {
            self.refresh_motion();
            self.prefetch_sung();
            self.load_replays();
            self.download_update_quietly();
        }
    }

    /// What a launch asked for, this copy's own or a second one's.
    pub fn launch(self: &Rc<Self>, command: Command) {
        let ui = self.ui();
        match command {
            Command::Search(query) => {
                // The full player hides the search box.
                ui.set_full_player(false);
                if query.is_empty() {
                    ui.invoke_focus_search();
                } else {
                    self.search(&query);
                }
            }
            Command::Downloads => {
                ui.set_full_player(false);
                self.navigate(Route::Downloads, true);
            }
            Command::Play(None) if !ui.get_has_track() => self.toast(tr!("Nothing is queued")),
            Command::Play(None) => {
                if self.stopped() || self.player.is_paused() {
                    self.toggle_play();
                }
            }
            Command::Play(Some(id)) => self.play_song(id),
        }
    }

    pub fn close_requested(self: &Rc<Self>) -> CloseRequestResponse {
        if self.state.borrow().settings.close_to_tray && self.tray.get().is_some() {
            self.hide_to_tray();
            CloseRequestResponse::KeepWindowShown
        } else {
            self.quit();
            CloseRequestResponse::HideWindow
        }
    }

    // Stops hidden timers, animated art, and any lyrics check without cancelling lyric card work.
    fn pause_hidden_work(&self) {
        self.hidden_paused.set(true);
        self.lyric_timer.stop();
        self.pause_motion_hidden();
        drop(self.stop_lyrics_pass());
        self.stop_lyric_preview();
    }

    // Restarts artwork, motion, lyrics, replays, and lyric preview once when visible again.
    fn restore_visible_work(self: &Rc<Self>) {
        if !self.hidden_paused.replace(false) && !self.art_hidden.get() {
            return;
        }
        self.hide_art(false);
        self.resume_motion();
        self.restore_lyrics();
        self.load_related();
        self.load_replays();
        self.sync_lyric_preview();
        self.arm_idle_trim();
        // The tick ignores an open Settings while hidden, so its status may be stale.
        if self.ui().get_settings_open() {
            self.wake_tick();
        }
    }

    /// Minimised first, as a hidden window draws no frame for the renderer to
    /// drop its GPU surface on, and hidden once that frame is drawn.
    fn hide_to_tray(self: &Rc<Self>) {
        let ui = self.ui();
        // Now, as quitting may never come, as when Windows shuts down.
        self.save_geometry(&ui);
        self.pause_hidden_work();
        self.hide_pending.set(true);
        ui.window().with_winit_window(|window| {
            set_animated(window, false);
            window.set_minimized(true);
        });
        let weak = Rc::downgrade(self);
        Timer::single_shot(HIDE_AFTER, move || {
            let Some(app) = weak.upgrade() else { return };
            let ui = app.ui();
            if !crate::is_minimized(&ui) {
                app.cancel_hide();
            } else if app.hide_pending.take() {
                let _ = ui.hide();
                app.trim_hidden();
            }
        });
    }

    /// Run as the window resizes, which minimising and restoring it are.
    pub fn window_resized(self: &Rc<Self>) {
        let ui = self.ui();
        let minimised = crate::is_minimized(&ui);
        let api = ui.global::<ApiGlobal>();
        if api.get_minimised() == minimised {
            return;
        }
        api.set_minimised(minimised);
        self.sync_eq();
        if minimised {
            self.pause_hidden_work();
            // Going to the tray minimises first, so this covers it too.
            self.save_replay_on_hide();
            // The patched renderer drops its GPU surface on this frame. Asked
            // of winit, as Slint drops its own requests while one is pending.
            ui.window()
                .with_winit_window(|window| window.request_redraw());
            // Not at once, so a quick look elsewhere doesn't cost Back its art.
            self.after(&self.art_trim_timer, TRIM_ARTWORK_AFTER, |app| {
                app.trim_hidden()
            });
            return;
        }
        self.art_trim_timer.stop();
        self.cancel_hide();
        self.restore_visible_work();
        // Some drivers show a blank window after restoring until something
        // repaints, so repaint now and after the restore animation, which
        // can swallow frames.
        for delay in [0, 150, 500] {
            let weak = ui.as_weak();
            Timer::single_shot(Duration::from_millis(delay), move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_repaint_flip(!ui.get_repaint_flip());
                    // Frames skipped while minimised leave Slint's redraw
                    // tracker dirty, so a property change alone asks for no
                    // frame.
                    ui.window().request_redraw();
                }
            });
        }
    }

    // Shrinks idle state collections and drops the local library unless Local files or own FLACs need it.
    pub(super) fn shrink_idle_state(&self, playing: bool, hidden: bool) {
        let keep_local = {
            let mut state = self.state.borrow_mut();
            state.shrink_idle(playing, hidden);
            state.route == Route::LocalFiles || state.settings.own_flacs
        };
        if !keep_local && let Ok(mut local) = self.local.try_lock() {
            *local = None;
        }
        if let Ok(mut grid) = self.grid_lines.try_borrow_mut() {
            grid.shrink_to_fit();
        }
        if let Ok(mut handles) = self.prefetch_handles.try_borrow_mut() {
            handles.shrink_to_fit();
        }
        if let Ok(mut checked) = self.embedded_cover_checked.try_borrow_mut() {
            checked.shrink_to_fit();
        }
    }

    // Drops idle art, caches, and helpers once hidden, then asks Windows to trim the heap.
    fn trim_hidden(self: &Rc<Self>) {
        self.art_trim_timer.stop();
        let ui = self.ui();
        if is_shown(&ui) {
            return;
        }
        self.idle_trim_timer.stop();
        self.hide_art(true);
        crate::images::trim_idle();
        self.api.trim_caches();
        self.player.trim_idle();
        crate::streams::evict_po_tokens();
        self.leave_lyrics();
        let playing = ui.global::<ApiGlobal>().get_is_playing();
        self.shrink_idle_state(playing, true);
        if !playing {
            crate::streams::evict_solver();
            crate::streams::evict_player();
        }
        crate::platform::trim_heap();
    }

    /// The window came back before reaching the tray, as from its taskbar button.
    fn cancel_hide(&self) {
        if self.hide_pending.take() {
            self.ui()
                .window()
                .with_winit_window(|window| set_animated(window, true));
        }
    }

    pub(super) fn show_window(self: &Rc<Self>) {
        let ui = self.ui();
        self.art_trim_timer.stop();
        self.hide_pending.set(false);
        if !ui.window().is_visible() {
            let _ = ui.show();
        }
        ui.window().with_winit_window(|window| {
            window.set_minimized(false);
            window.focus_window();
            set_animated(window, true);
        });
        self.restore_visible_work();
    }

    pub fn quit(&self) {
        if self.quit_done.replace(true) {
            return;
        }
        self.close_mini_player();
        let ui = self.ui();
        self.save_geometry(&ui);
        // Gone at once, rather than left frozen while the app winds down.
        let _ = ui.hide();
        self.shutdown();
        let _ = slint::quit_event_loop();
    }

    fn save_geometry(&self, ui: &AppWindow) {
        let window = crate::current_geometry(ui, self.state.borrow().settings.window);
        self.update_settings(|s| s.window = window);
    }
}

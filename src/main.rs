#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![deny(clippy::undocumented_unsafe_blocks)]

mod ai_artists;
mod api;
mod app;
mod audio;
mod audio_cache;
mod autoeq;
mod beat_model;
mod downloads;
mod google_sign_in;
mod http;
mod i18n;
mod images;
mod lastfm;
mod launch;
mod listenbrainz;
mod local;
mod logger;
mod lru;
mod lyrics_cache;
mod lyrics_pass;
mod motion;
mod platform;
mod presence;
mod proto;
mod queue;
mod release_notes;
mod scrobbling;
mod self_test;
mod settings;
mod sponsorblock;
mod streams;
mod update;

use std::{rc::Rc, time::Duration};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::{
    ComponentHandle, PhysicalPosition, PhysicalSize,
    winit_030::{
        EventResult, WinitWindowAccessor,
        winit::{
            dpi,
            event::{ElementState, MouseButton, Touch, TouchPhase, WindowEvent},
            platform::windows::{IconExtWindows, WindowAttributesExtWindows},
            window::{Fullscreen, Icon, Window, WindowAttributes},
        },
    },
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, MB_ICONERROR, MB_OK, MessageBoxW, SM_CXSMICON, SWP_NOACTIVATE, SWP_NOZORDER,
    SetWindowPos,
};

use crate::{app::App, settings::WindowGeometry};

slint::include_modules!();

/// The main window's class, by which a second launch finds it; its title
/// alone would match an Explorer window on a folder named Lily.
const WINDOW_CLASS: &str = "Lily";

fn restore_geometry(ui: &AppWindow, geometry: Option<WindowGeometry>) {
    let Some(g) = geometry else { return };
    if g.width >= 600 && g.height >= 400 {
        ui.window().set_size(PhysicalSize::new(g.width, g.height));
        ui.window().set_position(PhysicalPosition::new(g.x, g.y));
    }
    if g.maximized {
        ui.window().set_maximized(true);
    }
}

pub(crate) fn current_geometry(
    ui: &AppWindow,
    previous: Option<WindowGeometry>,
) -> Option<WindowGeometry> {
    let window = ui.window();
    // The full player's screen-sized window isn't one to reopen at.
    if window.is_minimized() || window.is_fullscreen() {
        return previous;
    }
    if window.is_maximized() {
        // Keep the restored size for when the window is unmaximised.
        return Some(WindowGeometry {
            maximized: true,
            ..previous.unwrap_or_default()
        });
    }
    let size = window.size();
    let position = window.position();
    Some(WindowGeometry {
        x: position.x,
        y: position.y,
        width: size.width,
        height: size.height,
        maximized: false,
    })
}

pub(crate) fn hwnd(window: &impl HasWindowHandle) -> Option<*mut std::ffi::c_void> {
    let handle = window.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get() as *mut std::ffi::c_void),
        _ => None,
    }
}

/// Whether the window is minimised, as winit asks Windows directly.
pub(crate) fn is_minimized(ui: &AppWindow) -> bool {
    ui.window()
        .with_winit_window(|window| window.is_minimized())
        .flatten()
        .unwrap_or_else(|| ui.window().is_minimized())
}

/// Keeps the full player's window a pixel taller than the screen. One that
/// covers the screen exactly is handed to the display past the compositor, and
/// G-Sync then follows the app's frame rate, which swings between idle and a
/// lyric line's glide, flickering the screen and slowing the cursor.
fn keep_composed(window: &Window, size: dpi::PhysicalSize<u32>) {
    // winit names the monitor while making the window cover it.
    let Some(Fullscreen::Borderless(Some(monitor))) = window.fullscreen() else {
        return;
    };
    if size != monitor.size() {
        return;
    }
    let Some(hwnd) = hwnd(window) else { return };
    let at = monitor.position();
    // shortcut: the extra row shows on a monitor directly below; pick a free
    // edge if anyone stacks monitors vertically.
    // SAFETY: `hwnd` is this live window's handle and the call dereferences no
    // memory; winit buffers the events its re-entrant messages raise until
    // this handler returns, so Slint's handler isn't re-entered.
    unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            at.x,
            at.y,
            size.width as i32,
            size.height as i32 + 1,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
}

/// Keeps the full player composed, follows minimising and restoring, closes
/// the search box on a press outside it, as rows and cards take no focus,
/// ends a queue drag released off the panel, steps back and forward on the
/// mouse's side buttons and shows a resting cursor; watched in winit's events so the
/// press still does its own work. A window keeps one winit event filter, so
/// other watchers belong in this one.
fn watch_window_events(ui: &AppWindow, app: &Rc<App>) {
    let weak = ui.as_weak();
    let app = Rc::downgrade(app);
    let mut cursor = dpi::PhysicalPosition::new(0.0_f64, 0.0);
    let mut attached = false;
    ui.window().on_winit_window_event(move |window, event| {
        if !attached
            && matches!(event, WindowEvent::Resized(_) | WindowEvent::Focused(_))
            && let Some(app) = app.upgrade()
            && hwnd(&window.window_handle()).is_some()
        {
            attached = true;
            app.attach_window();
        }
        let pressed_at = match event {
            WindowEvent::Resized(size) => {
                window.with_winit_window(|w| keep_composed(w, *size));
                if let Some(app) = app.upgrade() {
                    app.window_resized();
                }
                None
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                images::set_scale(*scale_factor as f32);
                if let Some(app) = app.upgrade() {
                    app.redraw_thumbbar(*scale_factor as f32);
                }
                None
            }
            // Showing or hiding the cursor can repeat a move where it stands.
            WindowEvent::CursorMoved { position, .. } => {
                if *position != cursor
                    && let Some(app) = app.upgrade()
                {
                    app.pointer_active();
                }
                cursor = *position;
                None
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            }
            | WindowEvent::Touch(Touch {
                phase: TouchPhase::Ended | TouchPhase::Cancelled,
                ..
            }) => {
                // Once Slint has dispatched it, so a drop the panel took still lands.
                let weak = weak.clone();
                slint::Timer::single_shot(Duration::ZERO, move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.global::<Drag>().set_from(-1);
                    }
                });
                None
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button,
                ..
            } => {
                if let Some(app) = app.upgrade() {
                    app.pointer_active();
                }
                // As Alt+Left and Right, once Slint is done with the press.
                let back = match button {
                    MouseButton::Back => Some(true),
                    MouseButton::Forward => Some(false),
                    _ => None,
                };
                if let Some(back) = back {
                    let weak = weak.clone();
                    slint::Timer::single_shot(Duration::ZERO, move || {
                        if let Some(ui) = weak.upgrade().filter(|ui| !ui.get_full_player()) {
                            if back {
                                ui.invoke_back();
                            } else {
                                ui.invoke_forward();
                            }
                        }
                    });
                }
                Some(cursor)
            }
            WindowEvent::Touch(touch) if touch.phase == TouchPhase::Started => Some(touch.location),
            _ => None,
        };
        if let (Some(at), Some(ui)) = (pressed_at, weak.upgrade()) {
            // Converted as Slint converts the same events, so both agree.
            let at = at.to_logical::<f32>(window.scale_factor().into());
            ui.invoke_close_search_outside(at.x, at.y);
        }
        EventResult::Propagate
    });
}

/// The exe's own icon (resource 1), so Windows picks the drawn frame for each
/// size rather than scaling one image down, as Slint's `icon` property would.
fn with_exe_icon(attributes: WindowAttributes) -> WindowAttributes {
    // SAFETY: GetSystemMetrics takes no pointers and only reads a system setting.
    let small = unsafe { GetSystemMetrics(SM_CXSMICON) } as u32;
    let icon = |size| Icon::from_resource(1, size).ok();
    attributes
        .with_window_icon(icon(Some(dpi::PhysicalSize::new(small, small))))
        .with_taskbar_icon(icon(None))
}

/// Says why Lily couldn't start, as the release build has no console to show it, then exits.
fn start_failed(problem: &str, error: impl std::fmt::Display) -> ! {
    log::error!("{problem}: {error}");
    let text = match logger::file_path() {
        Some(log) => format!(
            "{problem}\n\n{}",
            i18n::tr!("The details are in {}", log.display())
        ),
        None => problem.to_owned(),
    };
    let (text, caption) = (platform::wide(&text), platform::wide("Lily"));
    // SAFETY: both strings are null-terminated and outlive the call; no owner window.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_OK | MB_ICONERROR,
        )
    };
    std::process::exit(1);
}

fn window_failed(error: slint::PlatformError) -> ! {
    start_failed(i18n::tr!("Lily couldn't open its window."), error)
}

fn main() {
    // First, so the jump list helper below writes under the same ID.
    platform::set_app_id();
    let mut args = std::env::args_os().skip(1);
    if args
        .next()
        .is_some_and(|a| a == platform::jump_list::UPDATE_ARG)
    {
        // The folder the app settled on, so the stamp lands where it checks.
        let Some(dir) = args.next() else {
            return;
        };
        settings::set_data_dir(dir.into());
        i18n::choose(&settings::Settings::peek().language);
        platform::jump_list::write_now();
        return;
    }
    logger::init();
    let arguments = launch::arguments();
    if launch::is_bad_link(&arguments) {
        return;
    }
    let Some(instance) = platform::single_instance::acquire(WINDOW_CLASS, &arguments) else {
        return;
    };
    settings::move_data_dir();
    let _ = std::fs::create_dir_all(settings::data_dir());
    logger::open_file();
    let settings = settings::Settings::load();
    // Before anything is worded, the jump list's tasks first.
    i18n::choose(&settings.language);
    platform::jump_list::ensure_updated();
    // Before any client is built, as each takes it then.
    http::load_proxy();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(6)
        .thread_keep_alive(Duration::from_secs(3))
        // Only reserved, not committed, so this costs no memory; oxc and QuickJS
        // recurse deep on a new player and need the room.
        .thread_stack_size(8 * 1024 * 1024)
        .thread_name(logger::REQUEST_THREAD)
        .enable_all()
        .build()
        .unwrap_or_else(|e| start_failed(i18n::tr!("Lily couldn't start its background work."), e));
    http::set_runtime(runtime.handle().clone());
    audio_cache::set_budget(settings::mb_bytes(settings.audio_cache_mb));
    // Run every startup cache sweep sequentially on one blocking thread.
    runtime.spawn_blocking(|| {
        update::clean_up();
        images::prune_disk();
        settings::sweep_pages();
        lyrics_cache::sweep();
        local::cache::LocalCache::default().prune();
        let cache = audio_cache::AudioCache::default();
        cache.sweep();
        cache.prune();
    });

    let api = api::Api::new();
    api.set_content_locale(api::ContentLocale::new(
        settings.content_language.clone(),
        settings.content_region.clone(),
    ));
    let signed_in = api.has_cookie();

    // Check disk Home off-thread first; only hit YouTube on a miss.
    let home_ahead = signed_in.then(|| {
        let api = api.clone();
        let language = settings.content_language.clone();
        let region = settings.content_region.clone();
        let ttl = settings::page_ttl(&api::Route::Home);
        runtime.spawn(async move {
            let disk = tokio::task::spawn_blocking(move || {
                settings::fresh_saved_home(language.as_deref(), region.as_deref(), ttl)
            })
            .await
            .ok()
            .flatten();
            match disk {
                Some((feed, fetched_at)) => app::HomeAheadOutcome::FreshDisk(feed, fetched_at),
                None => app::HomeAheadOutcome::Fetched(
                    api.page(&api::Route::Home, true).await.map(Box::new),
                ),
            }
        })
    });

    // winit resets the title bar to the system theme on WM_SETTINGCHANGE unless
    // the window was created with one (`set_theme` doesn't count). Only the
    // main window, made first: the sign-in page is white in every look.
    let title_bar = if settings.look.shown() == settings::Look::Light {
        slint::winit_030::winit::window::Theme::Light
    } else {
        slint::winit_030::winit::window::Theme::Dark
    };
    let main_window = std::cell::Cell::new(true);
    // Skia on Direct3D 12 takes scrolling off the CPU for about 50 MB of
    // driver memory; without a usable GPU it draws into a CPU buffer.
    if std::env::var_os("SLINT_BACKEND").is_none()
        && let Err(e) = slint::BackendSelector::new()
            .backend_name("winit".into())
            .renderer_name("skia".into())
            .with_winit_window_attributes_hook(move |attributes| {
                let attributes = app::mini_window_attributes(with_exe_icon(attributes))
                    .with_drag_and_drop(false);
                if main_window.replace(false) {
                    attributes
                        .with_theme(Some(title_bar))
                        .with_class_name(WINDOW_CLASS)
                } else {
                    attributes
                }
            })
            .select()
    {
        log::warn!("could not select the Skia renderer: {e}");
    }
    let ui = AppWindow::new().unwrap_or_else(|e| window_failed(e));
    i18n::apply_to_ui();
    restore_geometry(&ui, settings.window);

    let app = App::new(&ui, runtime.handle().clone(), api, settings, home_ahead);

    let close_app = Rc::clone(&app);
    ui.window()
        .on_close_requested(move || close_app.close_requested());

    let command = launch::Command::parse(&arguments);
    let tray_start = command == Some(launch::Command::Autostart(true));
    ui.show().unwrap_or_else(|e| window_failed(e));
    if tray_start {
        ui.window().set_minimized(true);
    }
    if hwnd(&ui.window().window_handle()).is_some() {
        app.attach_window();
    }
    watch_window_events(&ui, &app);

    let start_app = Rc::clone(&app);
    slint::Timer::single_shot(Duration::ZERO, move || {
        start_app.start();
        // After start, so restoring the session can't wake hidden work again.
        if tray_start {
            start_app.start_in_tray();
        }
        // --play picks what plays itself.
        if !matches!(command, Some(launch::Command::Play(_))) {
            start_app.resume_on_open();
        }
        if let Some(command) = command {
            start_app.launch(command);
        }
    });
    let _soak = app.soak();

    slint::run_event_loop_until_quit().unwrap_or_else(|e| window_failed(e));
    drop(app);
    runtime.shutdown_timeout(Duration::from_millis(500));
    // A staged update starts only once this copy no longer holds the lock.
    drop(instance);
    update::launch_pending();
}

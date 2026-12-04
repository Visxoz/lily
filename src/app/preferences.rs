//! Settings as the window shows and changes them: the theme and accent, the
//! music folders, the output device, the proxy and backups.

use std::{path::PathBuf, rc::Rc};

use slint::{
    ComponentHandle, Model, ModelRc, SharedString, VecModel,
    winit_030::{WinitWindowAccessor, winit},
};

use super::{App, SPEEDS, opaque, s, updates::up_to_date_status};
use crate::{
    AppWindow, LyricsExtras, Theme,
    audio_cache::AudioCache,
    i18n::{self, tr, trn},
    images, local,
    platform::{
        file_dialog::{self, Pick},
        network,
    },
    settings::{
        self, AUDIO_CACHE_MB, Accent, Blocked, CROSSFADE_SECS, Look, PLAY_COUNT_SECS,
        RADIO_MINUTES, Settings,
    },
};

impl App {
    pub(super) fn apply_settings_to_ui(&self, ui: &AppWindow) {
        let state = self.state.borrow();
        let settings = &state.settings;
        ui.set_volume(settings.volume);
        ui.set_muted(settings.muted);
        ui.set_shuffle(settings.shuffle);
        ui.set_smart_shuffle(settings.smart_shuffle);
        ui.set_repeat_mode(settings.repeat);
        ui.set_normalise(settings.normalise.index());
        ui.set_discord(settings.discord);
        let extras = ui.global::<LyricsExtras>();
        extras.set_translate(settings.lyrics_translations);
        extras.set_romanise(settings.lyrics_romanisation);
        ui.set_autoplay(settings.autoplay);
        ui.set_radio_length(
            (RADIO_MINUTES.iter())
                .position(|&m| m == settings.radio_max_minutes)
                .map_or(0, |i| i as i32),
        );
        ui.set_radio_songs_only(settings.radio_songs_only);
        ui.set_youtube_history(settings.youtube_history);
        ui.set_history_paused(settings.history_paused);
        ui.set_play_counts_after(
            (PLAY_COUNT_SECS.iter())
                .position(|&s| s == settings.play_counts_after)
                .unwrap_or_default() as i32,
        );
        ui.set_rating_buttons(settings.rating_buttons);
        ui.set_quality(settings.quality.index());
        // 0 for the same, then each quality.
        ui.set_metered_quality(settings.metered_quality.map_or(0, |q| q.index() + 1));
        ui.set_crossfade(settings.crossfade);
        ui.set_crossfade_secs(
            CROSSFADE_SECS
                .iter()
                .position(|&s| s == settings.crossfade_secs)
                .map_or(-1, |i| i as i32),
        );
        ui.set_automix(settings.automix);
        ui.set_fade_on_skip(settings.fade_on_skip);
        ui.set_pause_on_unplug(settings.pause_on_unplug);
        ui.set_own_flacs(settings.own_flacs);
        ui.set_speed(
            SPEEDS
                .iter()
                .position(|&s| s == settings.speed)
                .map_or(-1, |i| i as i32),
        );
        ui.set_audio_cache_size(
            AUDIO_CACHE_MB
                .iter()
                .position(|&mb| mb == settings.audio_cache_mb)
                .map_or(-1, |i| i as i32),
        );
        ui.set_close_to_tray(settings.close_to_tray);
        ui.set_albums_by_artist(settings.albums_by_artist);
        ui.set_sidebar_collapsed(settings.sidebar_collapsed);
        ui.set_check_updates(settings.check_updates);
        ui.set_equaliser(settings.equaliser);
        // The user's own first, so one saved from a built-in one can be deleted.
        let preset = (settings.eq_presets().enumerate())
            .filter(|(_, (_, gains))| **gains == settings.equaliser_gains)
            .min_by_key(|(i, _)| *i < crate::audio::eq::PRESETS.len());
        ui.set_eq_preset(preset.map_or(-1, |(i, _)| i as i32));
        ui.set_eq_preset_name(s(preset.map_or(tr!("Custom"), |(i, (name, _))| {
            crate::audio::eq::preset_label(i, name)
        })));
        for (band, &db) in settings.equaliser_gains.iter().enumerate() {
            self.eq_gains.set_row_data(band, db);
        }
        ui.set_crossfeed(settings.crossfeed);
        ui.set_mono(settings.mono);
        ui.set_balance(settings.balance);
        ui.set_reverb(settings.reverb.index());
        ui.set_accent_choice(settings.accent.index());
        ui.set_look_choice(settings.look.index());
        ui.set_language_choice(crate::i18n::choice(&settings.language) as i32);
    }

    /// Lists the music folders, and lets their files be read; run as they change.
    pub(super) fn show_folders(&self) {
        let folders = &self.state.borrow().settings.local_folders;
        crate::local::set_folders(folders);
        self.watcher.take();
        let ui = self.ui.clone();
        *self.watcher.borrow_mut() = local::watch(folders, move || {
            let _ = ui.upgrade_in_event_loop(|ui| ui.invoke_local_files_changed());
        });
        let names: Vec<SharedString> = folders.iter().map(|f| s(f.to_string_lossy())).collect();
        self.ui()
            .set_local_folders(ModelRc::new(VecModel::from(names)));
    }

    /// Colours the window and its title bar. Run only where the look changes,
    /// as it makes Windows restyle the window; the accent alone goes through
    /// `apply_accent`.
    pub(super) fn apply_theme(&self, ui: &AppWindow) {
        let look = self.state.borrow().settings.look.shown();
        ui.global::<Theme>().set_look(look.index());
        self.apply_accent(ui);
        let light = look == Look::Light;
        // Windows draws the title bar. Until the native window exists this
        // does nothing, and `attach_window` applies the theme again.
        ui.window().with_winit_window(|window| {
            window.set_theme(Some(if light {
                winit::window::Theme::Light
            } else {
                winit::window::Theme::Dark
            }));
        });
    }

    /// Run as Windows' settings change, which they do in bursts and for many
    /// reasons, so the window restyles only when System's look moved.
    pub(super) fn follow_system_look(&self) {
        let ui = self.ui();
        let look = self.state.borrow().settings.look;
        if look == Look::System && look.shown().index() != ui.global::<Theme>().get_look() {
            self.apply_theme(&ui);
        }
    }

    /// Sets the accent alone, which leaves the title bar as it is.
    pub(super) fn apply_accent(&self, ui: &AppWindow) {
        let state = self.state.borrow();
        let settings = &state.settings;
        let accent = settings
            .accent
            .rgb()
            .map(opaque)
            .or(state.artwork_accent)
            .unwrap_or_else(|| opaque(settings::LILY));
        let theme = ui.global::<Theme>();
        theme.set_accent(images::readable(accent, theme.get_light()));
        drop(state);
        self.theme_mini();
    }

    /// Keeps the playing artwork's colour, recolouring the window only when
    /// the accent follows the artwork and the colour changed.
    pub(super) fn set_artwork_accent(&self, accent: Option<slint::Color>) {
        let recolour = {
            let mut state = self.state.borrow_mut();
            let changed = state.artwork_accent != accent;
            state.artwork_accent = accent;
            changed && state.settings.accent == Accent::Artwork
        };
        if recolour {
            self.apply_accent(&self.ui());
        }
    }

    pub(super) fn update_settings(&self, change: impl FnOnce(&mut Settings)) {
        change(&mut self.state.borrow_mut().settings);
        self.state.borrow().settings.save();
        self.apply_settings_to_ui(&self.ui());
    }

    /// Changes settings shown at once, saving only once `save`, as a slider
    /// sends every move of a drag.
    pub(super) fn change_settings(&self, save: bool, change: impl FnOnce(&mut Settings)) {
        if save {
            self.update_settings(change);
        } else {
            change(&mut self.state.borrow_mut().settings);
            self.apply_settings_to_ui(&self.ui());
        }
    }

    pub(super) fn change_equaliser(&self, save: bool, change: impl FnOnce(&mut Settings)) {
        self.change_settings(save, change);
        self.apply_equaliser();
    }

    /// Lists the user's own presets, after the built-in ones; run as they change.
    pub(super) fn show_eq_presets(&self) {
        let names: Vec<SharedString> = (self.state.borrow().settings.equaliser_presets.iter())
            .map(|p| s(&p.name))
            .collect();
        self.ui().set_eq_own(ModelRc::new(VecModel::from(names)));
    }

    /// Saves the bands under `name`, refusing a new one once the list is full.
    pub(super) fn save_eq_preset(self: &Rc<Self>, name: &str) {
        if name.trim().is_empty() {
            self.toast(tr!("A preset needs a name"));
        } else if self.state.borrow_mut().settings.save_eq_preset(name) {
            self.update_settings(|_| {});
            self.show_eq_presets();
        } else {
            self.toast(trn!(
                "You can keep {n} preset. Delete one to save another.",
                "You can keep {n} presets. Delete one to save another.",
                settings::MAX_EQ_PRESETS as u64
            ));
        }
    }

    /// Deletes the user's own preset at `index`.
    pub(super) fn delete_eq_preset(&self, index: usize) {
        if index < self.state.borrow().settings.equaliser_presets.len() {
            self.update_settings(|s| {
                s.equaliser_presets.remove(index);
            });
            self.show_eq_presets();
        }
    }

    /// Probed on a thread of their own, as cpal sets up COM on it.
    pub(super) fn list_output_devices(self: &Rc<Self>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let _ = tx.send(crate::audio::output_devices());
        });
        self.spawn(
            async move { rx.await.unwrap_or_default() },
            |app, (devices, default)| {
                *app.output_devices.borrow_mut() = devices;
                *app.default_output.borrow_mut() = default;
                app.show_output_device();
                app.output_changed();
            },
        );
    }

    pub(super) fn show_output_device(&self) {
        let ui = self.ui();
        let devices = self.output_devices.borrow();
        let chosen = &self.state.borrow().settings.output_device;
        let current = chosen.as_ref().map_or(Some(0), |chosen| {
            devices
                .iter()
                .position(|(id, _)| *id == chosen.id)
                .map(|i| i + 1)
        });
        let detail = match chosen {
            None => tr!("Follows the default in Windows.").to_owned(),
            // Plugged in, or not listed yet.
            Some(chosen) if current.is_some() || devices.is_empty() => chosen.name.clone(),
            Some(chosen) => tr!(
                "{} isn't plugged in, so the default plays until it is.",
                chosen.name
            ),
        };
        let names: Vec<SharedString> = std::iter::once(s(tr!("System default")))
            .chain(devices.iter().map(|(_, name)| s(name)))
            .collect();
        ui.set_output_devices(ModelRc::new(VecModel::from(names)));
        ui.set_output_device(current.map_or(-1, |i| i as i32));
        ui.set_output_detail(detail.into());
    }

    /// Measures the audio cache for its Settings row off the UI thread, once
    /// `tidy` (a prune or a clear) has run there.
    pub(super) fn show_audio_cache(
        self: &Rc<Self>,
        tidy: impl FnOnce(&AudioCache) + Send + 'static,
    ) {
        let asked = self.audio_cache_asks.get() + 1;
        self.audio_cache_asks.set(asked);
        let measure = self.rt.spawn_blocking(move || {
            let cache = AudioCache::default();
            tidy(&cache);
            cache.size()
        });
        self.spawn(measure, move |app, size| {
            // The last asked for, as a clear can land after a later look.
            if let Ok(size) = size
                && app.audio_cache_asks.get() == asked
            {
                let detail = tr!(
                    "{} of songs played lately, kept so they play again without the network.",
                    size_text(size)
                );
                app.ui().set_audio_cache_detail(detail.into());
            }
        });
    }

    /// Keeps as much as Settings lists at `index`, pruning to it at once.
    pub(super) fn set_audio_cache(self: &Rc<Self>, index: usize) {
        let Some(&mb) = AUDIO_CACHE_MB.get(index) else {
            return;
        };
        self.update_settings(|s| s.audio_cache_mb = mb);
        self.audio_cache_changed(mb);
    }

    fn audio_cache_changed(self: &Rc<Self>, mb: u32) {
        crate::audio_cache::set_budget(settings::mb_bytes(mb));
        self.show_audio_cache(AudioCache::prune);
    }

    pub(super) fn set_check_updates(self: &Rc<Self>, on: bool) {
        self.update_settings(|s| s.check_updates = on);
        self.ui().set_update_status(up_to_date_status(on).into());
        if on {
            self.check_for_update();
        }
    }

    /// Drops streams resolved at the old quality; the playing song carries on.
    pub(super) fn quality_changed(self: &Rc<Self>) {
        {
            let playback = &mut self.state.borrow_mut().playback;
            playback.prefetched.clear();
            playback.playing = None;
            playback.forget_queued();
        }
        self.player.clear_next();
        self.warm_premium();
    }

    /// Runs `work` on the dialog's thread with the path picked, then `done`
    /// here with its answer.
    pub(super) fn pick<T: Send + 'static>(
        self: &Rc<Self>,
        kind: Pick,
        work: impl FnOnce(PathBuf) -> T + Send + 'static,
        done: impl FnOnce(&Rc<Self>, T) + 'static,
    ) {
        let Some(owner) = crate::hwnd(&self.ui().window().window_handle()) else {
            return;
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        file_dialog::pick(owner as isize, kind, move |path| {
            let _ = tx.send(path.map(work));
        });
        let app = Rc::clone(self);
        let _ = slint::spawn_local(async move {
            if let Ok(Some(answer)) = rx.await {
                done(&app, answer);
            }
        });
    }

    pub(super) fn back_up_settings(self: &Rc<Self>) {
        let backup = self.state.borrow().settings.backup();
        self.pick(
            Pick::Save(format!("{}.json", tr!("Lily settings"))),
            move |path| settings::write_atomic(&path, &backup?),
            |app, written| match written {
                Ok(()) => app.toast(tr!("Settings backed up")),
                Err(e) => app.toast(tr!("Couldn't back up the settings: {}", e)),
            },
        );
    }

    pub(super) fn restore_settings(self: &Rc<Self>) {
        self.pick(
            Pick::Open,
            |path| Settings::read_backup(&path),
            |app, backup| match backup {
                Ok(backup) => app.apply_backup(backup),
                Err(e) => app.toast(e),
            },
        );
    }

    /// Merged as it lands, so nothing changed meanwhile is lost; each change
    /// is followed as its control would.
    fn apply_backup(self: &Rc<Self>, backup: settings::Fields) {
        let new = self.state.borrow().settings.with_backup(backup);
        let mut old = new.clone();
        self.update_settings(|s| std::mem::swap(s, &mut old));
        let ui = self.ui();
        // Set once, as their switches hold them.
        ui.set_block_ai(new.block_ai);
        ui.set_animated_art(new.animated_art);
        if new.look != old.look {
            self.apply_theme(&ui);
        } else if new.accent != old.accent {
            self.apply_accent(&ui);
        }
        if new.blocked_artists != old.blocked_artists {
            self.show_blocked();
            // Only the newly blocked, as a menu's block does.
            let added: Blocked = (new.blocked_artists.artists().iter())
                .filter(|a| !old.blocked_artists.matches(a))
                .cloned()
                .collect();
            self.leave_out_of_queue(&added);
        }
        if new.pinned != old.pinned {
            self.list_library();
            self.show_pins();
            self.mark_pins();
        }
        if new.equaliser_presets != old.equaliser_presets {
            self.show_eq_presets();
        }
        let player = &self.player;
        player.set_normalise(new.normalise);
        self.apply_equaliser();
        player.set_crossfeed(new.crossfeed);
        player.set_mono(new.mono);
        player.set_balance(new.balance);
        player.set_reverb(new.reverb);
        player.set_pause_on_unplug(new.pause_on_unplug);
        if new.speed != old.speed {
            self.speed_changed();
        }
        let metered = network::metered();
        if new.quality_now(|| metered) != old.quality_now(|| metered) {
            self.quality_changed();
        }
        if new.audio_cache_mb != old.audio_cache_mb {
            self.audio_cache_changed(new.audio_cache_mb);
        }
        if new.discord != old.discord {
            self.update_presence();
        }
        if new.animated_art != old.animated_art {
            self.refresh_motion();
        }
        if (new.lyrics_translations, new.lyrics_romanisation)
            != (old.lyrics_translations, old.lyrics_romanisation)
        {
            self.make_lyrics_extras();
        }
        // These save again, so only on a change.
        if new.check_updates != old.check_updates {
            self.set_check_updates(new.check_updates);
        }
        if new.close_to_tray != old.close_to_tray {
            self.set_close_to_tray(new.close_to_tray);
        }
        if new.transition() != old.transition() {
            self.change_transition(|_| ());
        }
        if new.albums_by_artist != old.albums_by_artist {
            self.set_albums_by_artist(new.albums_by_artist);
        }
        if new.block_ai != old.block_ai {
            self.set_block_ai(new.block_ai);
        }
        if new.own_flacs != old.own_flacs {
            self.set_own_flacs(new.own_flacs);
        }
        self.toast(tr!("Settings restored"));
    }

    /// Saves `address` as the proxy for the next start, returning why it
    /// won't do, or nothing.
    pub(super) fn set_proxy(&self, address: &str) -> SharedString {
        match crate::http::save_proxy(address) {
            Ok((saved, pending)) => {
                let ui = self.ui();
                ui.set_proxy_detail(proxy_detail(saved.is_some(), pending).into());
                ui.set_proxy_address(saved.unwrap_or_default().into());
                SharedString::new()
            }
            Err(e) => crate::i18n::text(e).into(),
        }
    }

    /// Plays through the device Settings lists at `index`, 0 being the default.
    pub(super) fn choose_output_device(&self, index: usize) {
        let device = match index.checked_sub(1) {
            None => None,
            Some(i) => match self.output_devices.borrow().get(i) {
                Some((id, name)) => Some(settings::OutputDevice {
                    id: id.clone(),
                    name: name.clone(),
                }),
                None => return,
            },
        };
        if device == self.state.borrow().settings.output_device {
            return;
        }
        self.player
            .set_output_device(device.as_ref().map(|d| d.id.clone()));
        self.update_settings(|s| s.output_device = device);
        self.show_output_device();
        // Until the engine says where it opened, the chosen one is taken.
        self.playing_on.take();
        self.output_changed();
    }
}

/// A size in decimal units, as the audio cache's are offered.
pub(super) fn size_text(bytes: u64) -> String {
    // From where MB would round to 1000.
    if bytes >= 999_500_000 {
        let gb = (bytes as f64 / 1e8).round() / 10.0;
        tr!("{} GB", i18n::decimal(gb.to_string()))
    } else {
        tr!("{} MB", (bytes as f64 / 1e6).round())
    }
}

/// What the proxy row says of the one saved, which is `pending` until the
/// next start, as the clients took theirs at startup.
pub(super) fn proxy_detail(saved: bool, pending: bool) -> &'static str {
    match (saved, pending) {
        (true, false) => tr!("Connects through this proxy."),
        (true, true) => tr!("Connects through this proxy from Lily's next start."),
        (false, false) => tr!(
            "Follows the proxy set in Windows. Enter an http:// or socks5:// address to use another."
        ),
        (false, true) => tr!("Follows the proxy set in Windows from Lily's next start."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_sizes_as_offered() {
        assert_eq!(size_text(0), "0 MB");
        assert_eq!(size_text(12_400_000), "12 MB");
        assert_eq!(size_text(999_499_999), "999 MB");
        assert_eq!(size_text(999_500_000), "1 GB", "never 1000 MB");
        assert_eq!(size_text(1_000_000_000), "1 GB");
        assert_eq!(size_text(1_460_000_000), "1.5 GB");
    }
}

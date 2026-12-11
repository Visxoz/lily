//! Settings as the window shows and changes them: the theme and accent, the
//! music folders, the output device, the proxy and backups.

use std::{
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Mutex, PoisonError},
};

use slint::{
    ComponentHandle, Model, ModelRc, SharedString, VecModel,
    winit_030::{WinitWindowAccessor, winit},
};

use super::{App, SPEEDS, opaque, s, updates::up_to_date_status};
use crate::{
    Api as ApiGlobal, AppWindow, CacheItem, LocaleOption, LocalePicker, LyricsExtras,
    SettingsExtras, Theme,
    api::{ContentLocale, Route, SearchKind},
    audio_cache::AudioCache,
    http::ProxyChoice,
    i18n::{self, tr, trn},
    images, local,
    platform::{
        file_dialog::{self, Pick},
        network,
    },
    settings::{
        self, AUDIO_CACHE_MB, Accent, Blocked, CROSSFADE_SECS, DiscordDisplay, LibraryLayout, Look,
        LyricsTranslation, PLAY_COUNT_SECS, Quality, RADIO_MINUTES, Settings,
    },
    sponsorblock::{self, SegmentCategory},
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
        ui.set_discord_display(settings.discord_display.index());
        ui.set_discord_show_paused(settings.discord_show_paused);
        ui.set_discord_show_button(settings.discord_show_button);
        ui.set_discord_hide_episodes(settings.discord_hide_episodes);
        let extras = ui.global::<LyricsExtras>();
        extras.set_translate(settings.lyrics_translation.is_on());
        extras.set_translate_only(settings.lyrics_translation == LyricsTranslation::Only);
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
        ui.set_mono(settings.mono);
        ui.set_balance(settings.balance);
        ui.set_reverb(settings.reverb.index());
        ui.set_accent_choice(settings.accent.index());
        ui.set_look_choice(settings.look.index());
        ui.set_language_choice(crate::i18n::choice(&settings.language) as i32);

        let prefs = ui.global::<SettingsExtras>();
        prefs.set_skip_silence(settings.skip_silence);
        prefs.set_skip_disliked(settings.skip_disliked);
        prefs.set_crossfeed(settings.crossfeed.index());
        prefs.set_reverb_mix(settings.reverb_mix);
        prefs.set_lyrics_offset(settings.lyrics_offset.into());
        prefs.set_max_lyrics_offset(crate::settings::MAX_LYRICS_OFFSET.into());
        prefs.set_auto_download_updates(settings.auto_download_updates);
        prefs.set_resume_on_open(settings.resume_on_open);
        prefs.set_sponsor_music_offtopic(
            settings
                .sponsor_block
                .contains(&SegmentCategory::MusicOfftopic),
        );
        prefs.set_sponsor_sponsor(settings.sponsor_block.contains(&SegmentCategory::Sponsor));
        prefs.set_sponsor_selfpromo(settings.sponsor_block.contains(&SegmentCategory::Selfpromo));
        prefs.set_sponsor_interaction(
            settings
                .sponsor_block
                .contains(&SegmentCategory::Interaction),
        );
        prefs.set_sponsor_intro(settings.sponsor_block.contains(&SegmentCategory::Intro));
        prefs.set_sponsor_outro(settings.sponsor_block.contains(&SegmentCategory::Outro));
        prefs.set_content_language_label(
            settings
                .content_language
                .as_deref()
                .map(i18n::content_language_name)
                .unwrap_or_else(|| tr!("Follow app language").to_owned())
                .into(),
        );
        prefs.set_content_region_label(
            settings
                .content_region
                .as_deref()
                .map(i18n::content_region_name)
                .unwrap_or_else(|| tr!("Follow Windows").to_owned())
                .into(),
        );
        prefs.set_library_layout(settings.library_layout.index());
        prefs.set_hides_podcasts(settings.hides_podcasts);
        prefs.set_explicit_filter(settings.explicit_filter.index());
        prefs.set_crossfade_curve(settings.crossfade_curve.index());
        prefs.set_song_notifications(settings.song_notifications);
        prefs.set_portable(crate::update::kind() == crate::update::Kind::Portable);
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

    /// Run as Windows' settings change, often and in bursts, so it restyles
    /// only when the system look or accent moved.
    pub(super) fn follow_system_look(&self) {
        let ui = self.ui();
        let (look, accent) = {
            let settings = &self.state.borrow().settings;
            (settings.look, settings.accent)
        };
        if look == Look::System && look.shown().index() != ui.global::<Theme>().get_look() {
            self.apply_theme(&ui);
        }
        // The Windows swatch holds the last colour seen, so a burst recolours once.
        let accents = ui.get_accents();
        let at = Accent::Windows.index() as usize;
        if let (Some(rgb), Some(mut choice)) = (Accent::Windows.rgb(), accents.row_data(at))
            && choice.colour != opaque(rgb)
        {
            choice.colour = opaque(rgb);
            accents.set_row_data(at, choice);
            if accent == Accent::Windows {
                self.apply_accent(&ui);
            }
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
        if !self.restoring.get() {
            self.state.borrow().settings.save();
        }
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

    /// A slider's rounded `value`: taken as it moves only when that changes it,
    /// saved once `done`, then handed to `apply`.
    pub(super) fn slide<T: PartialEq + Copy>(
        self: &Rc<Self>,
        value: T,
        done: bool,
        field: fn(&mut Settings) -> &mut T,
        apply: impl FnOnce(&Rc<Self>, T),
    ) {
        if done || *field(&mut self.state.borrow_mut().settings) != value {
            self.change_settings(done, |s| *field(s) = value);
            apply(self, value);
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

    /// Measures Storage's caches off the UI thread, once `tidy` (a prune or
    /// a clear) has run there.
    pub(super) fn show_storage(self: &Rc<Self>, tidy: impl FnOnce() + Send + 'static) {
        // One at a time, numbered, so a look never measures halfway through a clear.
        static RUNS: Mutex<u64> = Mutex::new(0);
        let measure = self.rt.spawn_blocking(|| {
            let mut run = RUNS.lock().unwrap_or_else(PoisonError::into_inner);
            tidy();
            *run += 1;
            (
                *run,
                AudioCache::default().size(),
                Cache::ALL.map(Cache::size),
            )
        });
        self.spawn(measure, |app, sizes| {
            let Ok((run, audio, sizes)) = sizes else {
                return;
            };
            if run <= app.storage_shown.get() {
                return;
            }
            app.storage_shown.set(run);
            let ui = app.ui();
            let detail = tr!(
                "{} of songs played lately, kept so they play again without the network.",
                size_text(audio)
            );
            ui.set_audio_cache_detail(detail.into());
            let rows: Vec<CacheItem> = (Cache::ALL.iter().zip(sizes))
                .map(|(cache, size)| CacheItem {
                    name: cache.name().into(),
                    size: size_text(size).into(),
                })
                .collect();
            let prefs = ui.global::<SettingsExtras>();
            prefs.set_caches(ModelRc::new(VecModel::from(rows)));
            prefs.set_caches_total(size_text(audio + sizes.iter().sum::<u64>()).into());
        });
    }

    /// Clears the cache Storage lists at `index`, or every one for -1.
    pub(super) fn clear_cache(self: &Rc<Self>, index: i32) {
        if index == -1 {
            self.show_storage(|| {
                AudioCache::default().clear();
                Cache::ALL.into_iter().for_each(Cache::clear);
            });
        } else if let Some(&cache) = usize::try_from(index).ok().and_then(|i| Cache::ALL.get(i)) {
            self.show_storage(move || cache.clear());
        }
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
        self.show_storage(|| AudioCache::default().prune());
    }

    pub(super) fn set_discord_display(&self, index: i32) {
        let display = DiscordDisplay::from_index(index);
        if self.state.borrow().settings.discord_display == display {
            return;
        }
        self.update_settings(|s| s.discord_display = display);
        self.update_presence();
    }

    pub(super) fn set_discord_show_paused(&self, on: bool) {
        if self.state.borrow().settings.discord_show_paused == on {
            return;
        }
        self.update_settings(|s| s.discord_show_paused = on);
        self.update_presence();
    }

    pub(super) fn set_discord_show_button(&self, on: bool) {
        if self.state.borrow().settings.discord_show_button == on {
            return;
        }
        self.update_settings(|s| s.discord_show_button = on);
        self.update_presence();
    }

    pub(super) fn set_discord_hide_episodes(&self, on: bool) {
        if self.state.borrow().settings.discord_hide_episodes == on {
            return;
        }
        self.update_settings(|s| s.discord_hide_episodes = on);
        self.update_presence();
    }

    pub(super) fn set_check_updates(self: &Rc<Self>, on: bool) {
        self.update_settings(|s| s.check_updates = on);
        self.ui().set_update_status(up_to_date_status(on).into());
        if on {
            self.check_for_update_now();
        }
    }

    /// Drops streams resolved at the old quality; the playing song carries on.
    pub(super) fn quality_changed(self: &Rc<Self>) {
        let high = {
            let mut state = self.state.borrow_mut();
            let playback = &mut state.playback;
            playback.prefetched.clear();
            playback.playing = None;
            playback.forget_queued();
            state.settings.quality_now(network::metered) == Quality::High
        };
        if high {
            // Switching back to High lets a backed-off account recheck Premium at once.
            self.premium.clear_recheck();
        }
        self.player.clear_next();
    }

    /// Runs `work` on the dialog's thread with the path picked, then `done`
    /// here with its answer.
    pub(super) fn pick<T: Send + 'static>(
        self: &Rc<Self>,
        kind: Pick,
        work: impl FnOnce(PathBuf) -> T + Send + 'static,
        done: impl FnOnce(&Rc<Self>, T) + 'static,
    ) {
        let Some(owner) = self.main_hwnd() else {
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

    /// Runs `work` on the dialog's thread with the picked files, skipping `done` on cancel.
    pub(super) fn pick_many<T: Send + 'static>(
        self: &Rc<Self>,
        kind: Pick,
        work: impl FnOnce(Vec<PathBuf>) -> T + Send + 'static,
        done: impl FnOnce(&Rc<Self>, T) + 'static,
    ) {
        let Some(owner) = self.main_hwnd() else {
            return;
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        file_dialog::pick_many(owner as isize, kind, move |paths| {
            let answer = (!paths.is_empty()).then(|| work(paths));
            let _ = tx.send(answer);
        });
        let app = Rc::clone(self);
        let _ = slint::spawn_local(async move {
            if let Ok(Some(answer)) = rx.await {
                done(&app, answer);
            }
        });
    }

    pub(super) fn open_sponsorblock() {
        if let Ok(url) = reqwest::Url::parse(sponsorblock::SITE_URL) {
            crate::http::open_in_browser(&url);
        }
    }

    pub(super) fn open_locale_picker(&self, region: bool) {
        let ui = self.ui();
        let picker = ui.global::<LocalePicker>();
        picker.set_region(region);
        picker.set_title(
            if region {
                tr!("Music region")
            } else {
                tr!("Music language")
            }
            .into(),
        );
        picker.set_placeholder(
            if region {
                tr!("Search regions")
            } else {
                tr!("Search languages")
            }
            .into(),
        );
        picker.set_empty_note(SharedString::new());
        picker.set_open(true);
        self.search_locale("");
    }

    pub(super) fn search_locale(&self, query: &str) {
        let ui = self.ui();
        let picker = ui.global::<LocalePicker>();
        let region = picker.get_region();
        let current = {
            let settings = &self.state.borrow().settings;
            if region {
                settings.content_region.clone()
            } else {
                settings.content_language.clone()
            }
        };
        let options = locale_options(region, current.as_deref(), query);
        let trimmed = query.trim();
        let note = if options.is_empty() && !trimmed.is_empty() {
            if region {
                tr!("No regions match “{}”.", trimmed)
            } else {
                tr!("No languages match “{}”.", trimmed)
            }
        } else {
            String::new()
        };
        picker.set_empty_note(note.into());
        picker.set_options(ModelRc::new(VecModel::from(options)));
    }

    pub(super) fn pick_locale(self: &Rc<Self>, code: &str) {
        let ui = self.ui();
        let region = ui.global::<LocalePicker>().get_region();
        self.close_locale_picker();
        let picked = if code.is_empty() {
            None
        } else if (region && i18n::is_valid_content_region(code))
            || (!region && i18n::is_valid_content_language(code))
        {
            Some(code.to_owned())
        } else {
            return;
        };
        let changed = {
            let settings = &self.state.borrow().settings;
            if region {
                settings.content_region != picked
            } else {
                settings.content_language != picked
            }
        };
        if !changed {
            return;
        }
        self.update_settings(|s| {
            if region {
                s.content_region = picked;
            } else {
                s.content_language = picked;
            }
        });
        self.apply_content_locale();
    }

    pub(super) fn close_locale_picker(&self) {
        let ui = self.ui();
        let picker = ui.global::<LocalePicker>();
        picker.set_open(false);
        picker.set_options(ModelRc::default());
        picker.set_empty_note(SharedString::new());
    }

    /// Pushes content language/region into `Api`, clears cached pages and refreshes the open page.
    pub(super) fn apply_content_locale(self: &Rc<Self>) {
        let (language, region) = {
            let mut state = self.state.borrow_mut();
            state.page_cache.clear();
            state.page_generation += 1;
            (
                state.settings.content_language.clone(),
                state.settings.content_region.clone(),
            )
        };
        self.invalidate_explore_artists();
        if let Some(ahead) = self.home_ahead.take() {
            ahead.abort();
        }
        self.rt.spawn_blocking(settings::remove_pages);
        self.api
            .set_content_locale(ContentLocale::new(language, region));
        self.reload();
    }

    pub(super) fn set_library_layout(self: &Rc<Self>, index: i32) {
        let layout = LibraryLayout::from_index(index);
        let changed = self.state.borrow().settings.library_layout != layout;
        self.update_settings(|s| s.library_layout = layout);
        if changed {
            self.refresh_library_view();
        }
    }

    pub(super) fn set_hides_podcasts(self: &Rc<Self>, on: bool) {
        let changed = self.state.borrow().settings.hides_podcasts != on;
        self.update_settings(|s| s.hides_podcasts = on);
        if !changed {
            return;
        }
        self.apply_hides_podcasts(on);
    }

    /// Applies podcast visibility without clearing unrelated cached pages.
    fn apply_hides_podcasts(self: &Rc<Self>, on: bool) {
        if on {
            let route = self.state.borrow().route.clone();
            match route {
                Route::LibraryPodcasts => self.navigate(Route::Library, false),
                Route::Search(query, Some(SearchKind::Podcasts | SearchKind::Episodes)) => {
                    self.navigate(Route::Search(query, None), false);
                }
                Route::Search(_, kind) => {
                    let signed_in = self.state.borrow().signed_in;
                    let filters: Vec<SharedString> = SearchKind::filter_labels(true, signed_in)
                        .map(Into::into)
                        .collect();
                    let ui = self.ui();
                    let global = ui.global::<ApiGlobal>();
                    global.set_page_filters(ModelRc::new(VecModel::from(filters)));
                    // The account's own filters sit past the podcasts, so move up.
                    global.set_page_filter(SearchKind::filter(kind, true, signed_in));
                    self.reshow_page();
                }
                Route::Home | Route::HomeMood(_) | Route::Library => self.reshow_page(),
                _ => {}
            }
            return;
        }
        // Library skipped its Podcasts shelf while hidden, a fetch in flight too,
        // and Search needs podcast filters back.
        self.forget_page(&Route::Library);
        let route = {
            let mut state = self.state.borrow_mut();
            state
                .page_cache
                .retain(|route, _| !matches!(route, Route::Search(..)));
            state.route.clone()
        };
        match route {
            Route::Library | Route::Search(..) => self.reload(),
            Route::Home | Route::HomeMood(_) => self.reshow_page(),
            _ => {}
        }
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
        self.restoring.set(true);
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
        if new.blocked_songs != old.blocked_songs {
            self.show_blocked();
            let added: settings::BlockedSongs = new
                .blocked_songs
                .songs()
                .iter()
                .filter(|song| !old.blocked_songs.contains(&song.id))
                .cloned()
                .collect();
            self.leave_out_blocked_songs(&added);
        }
        let explicit_reload = new.explicit_filter != old.explicit_filter
            && self.follow_explicit_filter(old.explicit_filter, new.explicit_filter);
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
        player.set_reverb_mix(new.reverb_mix);
        player.set_skip_silence(new.skip_silence);
        player.set_pause_on_unplug(new.pause_on_unplug);
        if new.sponsor_block != old.sponsor_block {
            // load or drop the segment cache when sponsorblock turns on or off
            if old.sponsor_block.is_empty() && !new.sponsor_block.is_empty() {
                self.state.borrow_mut().segments = crate::sponsorblock::SegmentMemory::load();
            } else if new.sponsor_block.is_empty() {
                self.state.borrow_mut().segments = crate::sponsorblock::SegmentMemory::default();
            }
            self.refresh_sponsor_bands();
            self.load_sponsorblock();
        }
        let locale_changed = (&new.content_language, &new.content_region)
            != (&old.content_language, &old.content_region);
        // One reload covers the explicit filter, the locale and podcasts.
        if locale_changed || explicit_reload {
            if new.hides_podcasts {
                let mut state = self.state.borrow_mut();
                match &state.route {
                    Route::LibraryPodcasts => state.route = Route::Library,
                    Route::Search(query, Some(SearchKind::Podcasts | SearchKind::Episodes)) => {
                        state.route = Route::Search(query.clone(), None);
                    }
                    _ => {}
                }
            }
            if locale_changed {
                self.apply_content_locale();
            } else {
                self.reload();
            }
        } else if new.hides_podcasts != old.hides_podcasts {
            self.apply_hides_podcasts(new.hides_podcasts);
        }
        if new.library_sorts != old.library_sorts {
            for route in [
                Route::Library,
                Route::LibraryPlaylists,
                Route::LibraryAlbums,
                Route::LibraryArtists,
                Route::LibrarySongs,
                Route::LibraryPodcasts,
            ] {
                self.forget_page(&route);
            }
        }
        if new.folders != old.folders
            || new.library_layout != old.library_layout
            || new.library_sorts != old.library_sorts
        {
            self.refresh_library_view();
        }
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
        if new.discord != old.discord
            || new.discord_display != old.discord_display
            || new.discord_show_paused != old.discord_show_paused
            || new.discord_show_button != old.discord_show_button
            || new.discord_hide_episodes != old.discord_hide_episodes
        {
            self.update_presence();
        }
        if new.animated_art != old.animated_art {
            self.refresh_motion();
        }
        if (new.lyrics_translation, new.lyrics_romanisation)
            != (old.lyrics_translation, old.lyrics_romanisation)
        {
            self.make_lyrics_extras();
        }
        // These act beyond the setting, so only on a change.
        if new.check_updates != old.check_updates {
            self.set_check_updates(new.check_updates);
        }
        if new.auto_download_updates != old.auto_download_updates {
            self.set_auto_download_updates(new.auto_download_updates);
        }
        if new.close_to_tray != old.close_to_tray {
            self.set_close_to_tray(new.close_to_tray);
        }
        if new.hotkeys != old.hotkeys {
            self.apply_hotkeys();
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
        self.restoring.set(false);
        self.state.borrow().settings.save_restored();
        self.toast(tr!("Settings restored"));
    }

    /// Saves `choice` as the proxy for the next start, returning why it
    /// won't do, or nothing.
    pub(super) fn set_proxy(&self, choice: ProxyChoice) -> SharedString {
        match crate::http::save_proxy(choice) {
            Ok((saved, pending)) => {
                let ui = self.ui();
                let prefs = ui.global::<SettingsExtras>();
                let off = choice == ProxyChoice::Direct;
                prefs.set_proxy_mode(proxy_mode(off, saved.is_some()));
                prefs.set_proxy_detail(proxy_detail(off, saved.is_some(), pending).into());
                prefs.set_proxy_address(saved.unwrap_or_default().into());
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

/// Localised equaliser band label (`31 Hz`, `1 kHz`, etc.).
pub(super) fn eq_band_label(hz: f64) -> String {
    if hz >= 1_000.0 {
        tr!("{} kHz", i18n::decimal((hz / 1_000.0).to_string()))
    } else {
        tr!("{} Hz", hz)
    }
}

/// Filtered, alphabetically sorted options for the Music language or region picker.
fn locale_options(region: bool, current: Option<&str>, query: &str) -> Vec<LocaleOption> {
    let needle = query.trim().to_lowercase();
    let default_name = if region {
        tr!("Follow Windows")
    } else {
        tr!("Follow app language")
    };
    let codes: &[&str] = if region {
        &i18n::CONTENT_REGIONS
    } else {
        &i18n::CONTENT_LANGUAGES
    };
    let mut entries: Vec<(&str, String)> = codes
        .iter()
        .map(|&code| {
            let name = if region {
                i18n::content_region_name(code)
            } else {
                i18n::content_language_name(code)
            };
            (code, name)
        })
        .collect();
    entries.sort_unstable_by(|a, b| {
        a.1.to_lowercase()
            .cmp(&b.1.to_lowercase())
            .then_with(|| a.0.cmp(b.0))
    });

    let mut out = Vec::with_capacity(entries.len() + 1);
    if needle.is_empty() || default_name.to_lowercase().contains(&needle) {
        out.push(LocaleOption {
            code: SharedString::new(),
            name: default_name.into(),
            selected: current.is_none(),
        });
    }
    for (code, name) in entries {
        if needle.is_empty()
            || name.to_lowercase().contains(&needle)
            || code.to_lowercase().contains(&needle)
        {
            out.push(LocaleOption {
                code: code.into(),
                name: name.into(),
                selected: current == Some(code),
            });
        }
    }
    out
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

/// The proxy row's pill: Windows', off, or the user's own.
pub(super) fn proxy_mode(off: bool, saved: bool) -> i32 {
    if off { 1 } else { 2 * i32::from(saved) }
}

/// The caches Storage lists under the audio one, each in a folder of its own.
#[derive(Clone, Copy)]
enum Cache {
    Artwork,
    Lyrics,
    Translations,
    Motion,
    Pages,
}

impl Cache {
    const ALL: [Self; 5] = [
        Cache::Artwork,
        Cache::Lyrics,
        Cache::Translations,
        Cache::Motion,
        Cache::Pages,
    ];

    fn name(self) -> &'static str {
        match self {
            Cache::Artwork => tr!("Artwork"),
            Cache::Lyrics => tr!("Lyrics"),
            Cache::Translations => tr!("Lyrics translations"),
            Cache::Motion => tr!("Animated artwork"),
            Cache::Pages => tr!("Saved pages"),
        }
    }

    fn dir(self) -> PathBuf {
        match self {
            Cache::Artwork => images::disk_dir().to_owned(),
            Cache::Lyrics => crate::lyrics_cache::dir(),
            Cache::Translations => crate::api::lyrics::translate::data_dir(),
            Cache::Motion => crate::motion::dir(),
            Cache::Pages => settings::pages_dir(),
        }
    }

    /// Every file in the others is cache; motion keeps its sign-in tokens beside the clips.
    fn counts(self, path: &Path) -> bool {
        !matches!(self, Cache::Motion) || crate::motion::is_clip(path)
    }

    /// Blocking.
    fn size(self) -> u64 {
        settings::size(&self.dir(), |path| self.counts(path))
    }

    /// Blocking; files in use stay, as Windows won't delete them.
    fn clear(self) {
        let remove = |path: &Path| std::fs::remove_file(path).is_ok();
        match self {
            // Its own way, so a save in flight can't bring a page back.
            Cache::Pages => settings::remove_pages(),
            _ => settings::prune(&self.dir(), 0, None, remove, |path| self.counts(path)),
        }
    }
}

/// What the proxy row says of the choice saved, which is `pending` until the
/// next start, as the clients took theirs at startup.
pub(super) fn proxy_detail(off: bool, saved: bool, pending: bool) -> &'static str {
    match (off, saved, pending) {
        (true, _, false) => tr!("Connects directly, without any proxy."),
        (true, _, true) => tr!("Connects directly from Lily's next start."),
        (_, true, false) => tr!("Connects through this proxy."),
        (_, true, true) => tr!("Connects through this proxy from Lily's next start."),
        (_, false, false) => tr!("Follows the proxy set in Windows."),
        (_, false, true) => tr!("Follows the proxy set in Windows from Lily's next start."),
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

    #[test]
    fn counts_only_motion_clips_never_its_tokens() {
        for kept in ["apple-token.txt", "spotify.json", "misses.json"] {
            assert!(!Cache::Motion.counts(Path::new(kept)), "{kept}");
        }
        assert!(Cache::Motion.counts(Path::new("x-canvas.mp4")));
        assert!(Cache::Motion.counts(Path::new("x-canvas.0.part")));
        assert!(Cache::Lyrics.counts(Path::new("dQw4w9WgXcQ.json")));
    }

    #[test]
    fn formats_eq_band_labels_and_filters_locales() {
        assert_eq!(eq_band_label(31.0), "31 Hz");
        assert_eq!(eq_band_label(1_000.0), "1 kHz");
        assert_eq!(eq_band_label(16_000.0), "16 kHz");

        let all_langs = locale_options(false, None, "");
        assert_eq!(all_langs.len(), i18n::CONTENT_LANGUAGES.len() + 1);
        assert!(all_langs[0].code.is_empty() && all_langs[0].selected);

        let by_code = locale_options(true, Some("JP"), "jp");
        assert!(by_code.iter().any(|o| o.code == "JP" && o.selected));

        let missing = locale_options(true, None, "zzzz-no-such-region");
        assert!(missing.is_empty());
    }
}

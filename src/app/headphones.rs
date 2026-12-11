//! AutoEq's correction for the output device playing, kept per device, so a
//! change of device changes the correction.

use std::rc::Rc;

use slint::{ModelRc, SharedString, VecModel};

use super::{App, s};
use crate::{autoeq, i18n::tr, settings::Headphones};

impl App {
    /// The device a correction is for: the one opened, else the one chosen;
    /// idle and following Windows' default, the latest default, as Play opens it.
    fn eq_device(&self) -> Option<String> {
        let chosen = (self.state.borrow().settings.output_device.as_ref()).map(|d| d.id.clone());
        let playing = self.playing_on.borrow().clone();
        let idle = playing.is_none() || self.player.is_paused();
        let default = || self.default_output.borrow().clone();
        match chosen {
            None if idle => default().or(playing),
            chosen => playing.or(chosen),
        }
    }

    /// The user's bands with the device's correction.
    pub(super) fn apply_equaliser(&self) {
        let device = self.eq_device();
        let gains = self.state.borrow().settings.equaliser(device.as_deref());
        self.player.set_equaliser(gains);
    }

    pub(super) fn output_changed(&self) {
        self.apply_equaliser();
        self.show_headphones();
    }

    /// The device's name and its correction, for the equaliser's dialogs.
    pub(super) fn show_headphones(&self) {
        let ui = self.ui();
        let device = self.eq_device();
        let settings = &self.state.borrow().settings;
        let name = device.as_ref().map(|id| {
            let devices = self.output_devices.borrow();
            let listed = devices
                .iter()
                .find(|(listed, _)| listed == id)
                .map(|(_, n)| n);
            let chosen = (settings.output_device.iter()).find(|d| d.id == *id);
            (listed.or(chosen.map(|d| &d.name)))
                .map_or(tr!("This device"), |n| n)
                .to_owned()
        });
        let fix = settings.headphones(device.as_deref());
        ui.set_hp_device(name.unwrap_or_default().into());
        ui.set_hp_model(fix.map(|h| s(&h.name)).unwrap_or_default());
        ui.set_hp_on(fix.is_some_and(|h| h.on));
    }

    /// AutoEq's models matching `query`, replacing any search still running.
    pub(super) fn search_headphones(self: &Rc<Self>, query: SharedString) {
        let ui = self.ui();
        // Clear cached search results once the dialog closes and unmounts.
        if !ui.get_hp_open() {
            if let Some(old) = self.headphones_search.take() {
                old.abort();
            }
            ui.set_hp_results(ModelRc::default());
            let mut found = self.headphones_found.borrow_mut();
            found.clear();
            found.shrink_to_fit();
            return;
        }
        let search = self.spawn(autoeq::search(query.to_string()), move |app, found| {
            let ui = app.ui();
            if !ui.get_hp_open() {
                return;
            }
            let (models, note) = match found {
                Ok(models) if models.is_empty() && !query.trim().is_empty() => {
                    (models, tr!("No headphones match “{}”.", query.trim()))
                }
                Ok(models) => (models, String::new()),
                Err(e) => (Vec::new(), tr!("Couldn't load AutoEq's list: {}", e)),
            };
            ui.set_hp_note(note.into());
            let names: Vec<SharedString> = models.iter().map(|m| s(&m.name)).collect();
            ui.set_hp_results(ModelRc::new(VecModel::from(names)));
            *app.headphones_found.borrow_mut() = models;
        });
        if let Some(old) = self.headphones_search.replace(Some(search)) {
            old.abort();
        }
    }

    /// Fetches the model's correction for the device playing as it is picked,
    /// should the sound move meanwhile.
    pub(super) fn pick_headphones(self: &Rc<Self>, index: usize) {
        let Some(model) = self.headphones_found.borrow().get(index).cloned() else {
            return;
        };
        let Some(device) = self.eq_device() else {
            return;
        };
        self.ui().set_hp_note(s(tr!("Loading the correction…")));
        let pick = self.headphones_pick.get() + 1;
        self.headphones_pick.set(pick);
        let fetch = async move { autoeq::gains(&model).await.map(|gains| (model.name, gains)) };
        self.spawn(fetch, move |app, got| {
            // A later pick, or Remove, took its place.
            if app.headphones_pick.get() != pick {
                return;
            }
            match got {
                Ok((name, gains)) => {
                    app.ui().set_hp_note(SharedString::new());
                    app.update_settings(|s| {
                        s.save_headphones(Headphones {
                            device,
                            name,
                            gains,
                            on: true,
                        });
                    });
                    app.output_changed();
                }
                Err(e) => app
                    .ui()
                    .set_hp_note(tr!("Couldn't load the correction: {}", e).into()),
            }
        });
    }

    /// Removes the device's correction, dropping any still loading.
    pub(super) fn remove_headphones(&self) {
        self.headphones_pick.set(self.headphones_pick.get() + 1);
        let device = self.eq_device();
        self.update_settings(|s| s.headphones.retain(|h| Some(&h.device) != device.as_ref()));
        self.ui().set_hp_note(SharedString::new());
        self.output_changed();
    }

    pub(super) fn set_headphones_on(&self, on: bool) {
        let device = self.eq_device();
        self.update_settings(|s| {
            if let Some(fix) =
                (s.headphones.iter_mut()).find(|h| Some(&h.device) == device.as_ref())
            {
                fix.on = on;
            }
        });
        self.output_changed();
    }
}

//! Translation and romanisation for lyrics without their own: asked of the
//! translation services, and made on the PC, once the user turns them on.

use std::{collections::HashMap, rc::Rc, sync::Arc};

use slint::{ComponentHandle, Model};
use tokio::task::AbortHandle;

use super::super::App;
use crate::{
    LyricsExtras,
    api::{
        self,
        lyrics::translate::{self, Translated},
    },
    platform::romanise,
    settings::LyricsTranslation,
};

/// What is made for the lyrics shown.
#[derive(Default)]
pub(in crate::app) struct Made {
    translation: Kind,
    romanisation: Kind,
    /// Better Lyrics' readings a translation brought, for romanisation made later.
    readings: HashMap<String, String>,
}

impl Made {
    /// Starts afresh for other lyrics, or none.
    pub(in crate::app) fn forget(&mut self) {
        self.translation.reset();
        self.romanisation.reset();
        self.readings = HashMap::new();
    }
}

/// One of translation and romanisation, run apart so neither waits on the other.
#[derive(Default)]
struct Kind {
    /// Moves as it is stopped or other lyrics show, so a late answer is dropped.
    generation: u64,
    made: bool,
    task: Option<AbortHandle>,
}

impl Kind {
    fn reset(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        *self = Self {
            generation: self.generation + 1,
            ..Self::default()
        };
    }

    fn idle(&self) -> bool {
        !self.made && self.task.is_none()
    }

    /// Whether the answer asked at `generation` still counts, marking it made.
    fn landed(&mut self, generation: u64) -> bool {
        if self.generation != generation {
            return false;
        }
        self.task = None;
        self.made = true;
        true
    }
}

impl App {
    /// Cycles Translation through Off -> Under -> Only -> Off.
    pub(in crate::app) fn cycle_lyrics_translation(self: &Rc<Self>) {
        let next = self.state.borrow().settings.lyrics_translation.next();
        self.set_lyrics_translation_mode(next);
    }

    /// Applies a specific 3-state translation mode, keeping legacy `lyrics_translations` in sync.
    pub(in crate::app) fn set_lyrics_translation_mode(self: &Rc<Self>, mode: LyricsTranslation) {
        let was_on = self.state.borrow().settings.lyrics_translation.is_on();
        if !was_on && mode.is_on() {
            self.state.borrow_mut().lyrics.made.translation.made = false;
        }
        self.update_settings(|s| {
            s.lyrics_translation = mode;
            s.lyrics_translations = mode.is_on();
        });
        let ui = self.ui();
        let extras = ui.global::<LyricsExtras>();
        extras.set_translate(mode.is_on());
        extras.set_translate_only(mode == LyricsTranslation::Only);
        self.make_lyrics_extras();
    }

    /// Turning Translation on asks again, as the last ask may have found no
    /// service answering.
    pub(in crate::app) fn set_lyrics_translations(self: &Rc<Self>, on: bool) {
        let mode = if on {
            LyricsTranslation::Under
        } else {
            LyricsTranslation::Off
        };
        self.set_lyrics_translation_mode(mode);
    }

    /// Makes what the toggles turned on that the lyrics shown lack.
    pub(in crate::app) fn make_lyrics_extras(self: &Rc<Self>) {
        let mut guard = self.state.borrow_mut();
        let state = &mut *guard;
        let (panel, settings) = (&mut state.lyrics, &state.settings);
        let id = panel.shown_song().map(str::to_owned);
        let (made, shown) = (&mut panel.made, &panel.shown);
        let translate_on = settings.translates_lyrics();
        let translate_only = settings.lyrics_translation == LyricsTranslation::Only;
        // Turned off while asking, so no more lines are sent.
        if !translate_on && made.translation.task.is_some() {
            made.translation.reset();
        }
        // The lyrics shown are the last song's until the next song's show.
        if self.ui().get_lyrics_loading() {
            return;
        }
        let translate = translate_on && shown.translations.is_empty() && made.translation.idle();
        let romanise = settings.lyrics_romanisation
            && !translate_only
            && shown.romanised.is_empty()
            && made.romanisation.idle();
        let Some(id) = id.filter(|_| translate || romanise) else {
            return;
        };
        let lines = Arc::new(shown.lines.clone());
        if translate {
            let (generation, lines, source) = (
                made.translation.generation,
                Arc::clone(&lines),
                shown.source.clone(),
            );
            let work =
                async move { Ok::<_, String>(translate::translate(&id, &source, &lines).await) };
            made.translation.task = Some(self.spawn(work, move |app, found| {
                app.lyrics_translated(generation, found);
            }));
        }
        if romanise {
            let generation = made.romanisation.generation;
            let work = async move {
                (tokio::task::spawn_blocking(move || romanise::romanised(&lines)).await)
                    .map_err(|e| e.to_string())
            };
            made.romanisation.task = Some(self.spawn(work, move |app, read| {
                app.lyrics_romanised(generation, read);
            }));
        }
    }

    /// Fills in the translations, and Better Lyrics' readings where
    /// romanisation was made, keeping them for it otherwise.
    fn lyrics_translated(self: &Rc<Self>, generation: u64, found: api::Result<Translated>) {
        let (translations, readings) = {
            let mut state = self.state.borrow_mut();
            let panel = &mut state.lyrics;
            let made = &mut panel.made;
            if !made.translation.landed(generation) {
                return;
            }
            let Ok(found) = found else { return };
            let lines = &panel.shown.lines;
            let readings = (made.romanisation.made).then(|| per_line(lines, &found.romanised));
            made.readings.extend(found.romanised);
            (per_line(lines, &found.lines), readings)
        };
        self.fill_lyric_rows(Some(&translations), readings.as_deref());
        if translations.iter().any(|t| !t.is_empty()) {
            (self.ui().global::<LyricsExtras>()).set_machine_translated(true);
        }
    }

    /// Fills in the readings, Better Lyrics' where a translation brought one.
    fn lyrics_romanised(self: &Rc<Self>, generation: u64, read: api::Result<Vec<String>>) {
        let read = {
            let mut state = self.state.borrow_mut();
            let panel = &mut state.lyrics;
            let made = &mut panel.made;
            if !made.romanisation.landed(generation) {
                return;
            }
            let Ok(mut read) = read else { return };
            for (read, line) in read.iter_mut().zip(&panel.shown.lines) {
                if let Some(theirs) = made.readings.get(line) {
                    theirs.clone_into(read);
                }
            }
            read
        };
        self.fill_lyric_rows(None, Some(&read));
    }

    /// Sets each row's translation and reading given, `""` leaving it be.
    fn fill_lyric_rows(&self, translations: Option<&[String]>, romanised: Option<&[String]>) {
        let rows = self.ui().get_lyrics();
        // Skips the empty ones, as a `SharedString` of "" still allocates.
        fn at(lines: Option<&[String]>, i: usize) -> Option<&str> {
            let line = lines?.get(i)?;
            (!line.is_empty()).then_some(line)
        }
        for i in 0..rows.row_count() {
            let (translation, romanised) = (at(translations, i), at(romanised, i));
            let Some(mut row) = rows
                .row_data(i)
                .filter(|_| translation.is_some() || romanised.is_some())
            else {
                continue;
            };
            if let Some(translation) = translation {
                row.translation = translation.into();
            }
            if let Some(romanised) = romanised {
                row.romanised = romanised.into();
            }
            rows.set_row_data(i, row);
        }
    }
}

/// Each line's entry in `by_line`, `""` where none.
fn per_line(lines: &[String], by_line: &HashMap<String, String>) -> Vec<String> {
    (lines.iter())
        .map(|line| by_line.get(line).cloned().unwrap_or_default())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kind_reset_drops_its_late_answer() {
        let mut kind = Kind::default();
        assert!(kind.idle());
        let asked = kind.generation;
        kind.reset();
        assert!(!kind.landed(asked), "stopped since");
        assert!(kind.idle());
        assert!(kind.landed(kind.generation));
        assert!(!kind.idle(), "made");
    }
}

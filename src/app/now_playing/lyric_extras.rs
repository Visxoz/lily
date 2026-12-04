//! Translation and romanisation for lyrics without their own: asked of the
//! translation services, and made on the PC, once the user turns them on.

use std::{rc::Rc, sync::Arc};

use slint::{ComponentHandle, Model};
use tokio::task::AbortHandle;

use super::super::App;
use crate::{
    LyricsExtras,
    api::{self, lyrics::translate},
    platform::romanise,
};

/// What is made for the lyrics shown.
#[derive(Default)]
pub(in crate::app) struct Made {
    /// Moves as other lyrics show, so a late answer is dropped.
    generation: u64,
    translated: bool,
    romanised: bool,
    task: Option<AbortHandle>,
}

impl Made {
    /// Starts afresh for other lyrics, or none.
    pub(in crate::app) fn forget(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        *self = Self {
            generation: self.generation + 1,
            ..Self::default()
        };
    }
}

/// Per line, `""` where none; `None` where not asked.
struct Extras {
    translations: Option<Vec<String>>,
    romanised: Option<Vec<String>>,
}

impl App {
    /// Makes what the toggles turned on that the lyrics shown lack.
    pub(in crate::app) fn make_lyrics_extras(self: &Rc<Self>) {
        // The lyrics shown are the last song's until the next song's show.
        if self.ui().get_lyrics_loading() {
            return;
        }
        let (generation, id, lyrics, translate, romanise) = {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            let (panel, settings) = (&mut state.lyrics, &state.settings);
            let id = panel.shown_song().map(str::to_owned);
            let made = &mut panel.made;
            if made.task.is_some() {
                // Turned off while asking; anything else waits for it.
                if !settings.lyrics_translation && !settings.lyrics_romanisation {
                    made.forget();
                }
                return;
            }
            let shown = &panel.shown;
            let translate =
                settings.lyrics_translation && shown.translations.is_empty() && !made.translated;
            let romanise =
                settings.lyrics_romanisation && shown.romanised.is_empty() && !made.romanised;
            let Some(id) = id.filter(|_| translate || romanise) else {
                return;
            };
            let lyrics = (Arc::new(shown.lines.clone()), shown.source.clone());
            (made.generation, id, lyrics, translate, romanise)
        };
        let (lines, source) = lyrics;
        let work = async move {
            let translating = async {
                if translate {
                    Some(translate::translate(&id, &source, &lines).await)
                } else {
                    None
                }
            };
            let romanising = async {
                if romanise {
                    let lines = Arc::clone(&lines);
                    tokio::task::spawn_blocking(move || romanise::romanised(&lines))
                        .await
                        .ok()
                } else {
                    None
                }
            };
            let (translated, mut romanised) = tokio::join!(translating, romanising);
            let translations = translated.as_ref().map(|found| {
                (lines.iter())
                    .map(|line| found.lines.get(line).cloned().unwrap_or_default())
                    .collect()
            });
            // Better Lyrics' reading, where a translation brought one.
            if let (Some(read), Some(found)) = (&mut romanised, &translated) {
                for (read, line) in read.iter_mut().zip(lines.iter()) {
                    if let Some(theirs) = found.romanised.get(line) {
                        theirs.clone_into(read);
                    }
                }
            }
            Ok::<_, String>(Extras {
                translations,
                romanised,
            })
        };
        let task = self.spawn(work, move |app, extras| {
            app.lyric_extras_made(generation, extras, translate, romanise);
        });
        self.state.borrow_mut().lyrics.made.task = Some(task);
    }

    /// Fills in the rows shown, then makes anything turned on meanwhile.
    fn lyric_extras_made(
        self: &Rc<Self>,
        generation: u64,
        extras: api::Result<Extras>,
        translate: bool,
        romanise: bool,
    ) {
        {
            let made = &mut self.state.borrow_mut().lyrics.made;
            if made.generation != generation {
                return;
            }
            made.task = None;
            made.translated |= translate;
            made.romanised |= romanise;
        }
        if let Ok(extras) = extras {
            let ui = self.ui();
            let rows = ui.get_lyrics();
            // Skips the empty ones, as a `SharedString` of "" still allocates.
            fn at(lines: &Option<Vec<String>>, i: usize) -> Option<&str> {
                let line = lines.as_deref()?.get(i)?;
                (!line.is_empty()).then_some(line)
            }
            for i in 0..rows.row_count() {
                let (translation, romanised) =
                    (at(&extras.translations, i), at(&extras.romanised, i));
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
            if (extras.translations.iter().flatten()).any(|t| !t.is_empty()) {
                ui.global::<LyricsExtras>().set_machine_translated(true);
            }
        }
        self.make_lyrics_extras();
    }
}

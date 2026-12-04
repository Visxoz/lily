//! The playing song's most replayed curve under the scrubber, and where its
//! best part starts.

use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
    rc::Rc,
};

use slint::{ComponentHandle, SharedString};

use super::super::{App, window};
use crate::{Api as ApiGlobal, api::Replays};

/// Songs whose answers are kept for the run, emptied once full.
const KEPT: usize = 32;

/// The path commands and best part shown.
type Shown = (SharedString, f32);

#[derive(Default)]
pub(in crate::app) struct ReplayCurves {
    /// The song whose curve shows or is on its way.
    shown: Option<String>,
    /// Each song's, `None` for one without; failures are never kept.
    kept: HashMap<String, Option<Shown>>,
    /// Songs whose answers are on their way, asked once.
    asking: HashSet<String>,
}

/// The heat as an area in a 100 by 1 box, each point mid its stretch.
fn curve(heat: &[f32]) -> SharedString {
    let mut path = String::with_capacity(16 * (heat.len() + 2));
    path.push_str("M0 1");
    let step = 100.0 / heat.len() as f32;
    for (point, value) in heat.iter().enumerate() {
        let _ = write!(
            path,
            " L{:.2} {:.3}",
            step * (point as f32 + 0.5),
            1.0 - value
        );
    }
    path.push_str(" L100 1 Z");
    path.into()
}

fn shown(replays: Option<Replays>) -> Option<Shown> {
    replays.map(|r| (curve(&r.heat), r.best.unwrap_or(-1.0)))
}

impl App {
    /// Asks for the playing song's curve while the scrubber is on screen,
    /// once per song; the window showing again asks for one it missed.
    pub(in crate::app) fn load_replays(self: &Rc<Self>) {
        let ui = self.ui();
        let Some(id) = (self.state.borrow().queue.current())
            .filter(|t| !t.is_local())
            .map(|t| t.id.clone())
        else {
            return;
        };
        if !window::is_shown(&ui) {
            return;
        }
        let kept = {
            let curves = &mut self.state.borrow_mut().replay_curves;
            if curves.shown.as_ref() == Some(&id) {
                return;
            }
            curves.shown = Some(id.clone());
            let kept = curves.kept.get(&id).cloned();
            // One on its way shows as it lands.
            if kept.is_none() && !curves.asking.insert(id.clone()) {
                return;
            }
            kept
        };
        if let Some(kept) = kept {
            self.show_replays(kept);
            return;
        }
        let api = self.api.clone();
        let asked = id.clone();
        self.spawn(
            async move { api.replays(&asked).await },
            move |app, result| {
                let current = {
                    let curves = &mut app.state.borrow_mut().replay_curves;
                    curves.asking.remove(&id);
                    let current = curves.shown.as_ref() == Some(&id);
                    match result {
                        // Kept even once the song has changed, for when it plays again.
                        Ok(replays) => {
                            if curves.kept.len() >= KEPT {
                                curves.kept.clear();
                            }
                            let shown = shown(replays);
                            curves.kept.insert(id, shown.clone());
                            current.then_some(shown)
                        }
                        Err(e) => {
                            log::debug!("could not load the song's replays: {e}");
                            // Asked again when next shown.
                            if current {
                                curves.shown = None;
                            }
                            None
                        }
                    }
                };
                if let Some(shown) = current {
                    app.show_replays(shown);
                }
            },
        );
    }

    /// Blanks the curve, as a new song starts.
    pub(in crate::app) fn forget_replays(&self) {
        self.state.borrow_mut().replay_curves.shown = None;
        self.show_replays(None);
    }

    fn show_replays(&self, shown: Option<Shown>) {
        let (curve, best) = shown.unwrap_or_else(|| (SharedString::new(), -1.0));
        let ui = self.ui();
        let api = ui.global::<ApiGlobal>();
        api.set_replay_curve(curve);
        api.set_best_part(best);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_the_heat_as_an_area_rising_from_the_track() {
        assert_eq!(
            curve(&[0.0, 1.0]).as_str(),
            "M0 1 L25.00 1.000 L75.00 0.000 L100 1 Z"
        );
        let found = shown(Some(Replays {
            heat: vec![0.5],
            best: None,
        }));
        assert_eq!(found.map(|(_, best)| best), Some(-1.0), "no best part");
    }
}

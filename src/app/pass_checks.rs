//! Running Cloudflare's checks for the passes of the sites behind one, each a
//! WebView2 on the window.

use std::rc::Rc;

use super::{App, window};
use crate::{
    api::lyrics::hub,
    pass_check::{self, Check},
    site_pass::{CheckFailure, Miss, SitePass},
    streams::monochrome,
};

/// A site whose pass only the check gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PassSite {
    Lyrics,
    Lossless,
}

impl PassSite {
    fn pass(self) -> &'static SitePass {
        match self {
            Self::Lyrics => hub::pass(),
            Self::Lossless => monochrome::pass(),
        }
    }

    fn page(self) -> &'static pass_check::Site {
        match self {
            Self::Lyrics => &pass_check::LYRICS,
            Self::Lossless => &pass_check::MONOCHROME,
        }
    }

    /// The lyrics hub is asked only by a fetch that wants it.
    fn is_allowed(self) -> bool {
        self == Self::Lyrics || monochrome::allowed()
    }

    fn failed(self, miss: Miss) {
        log::info!("the {self:?} check didn't pass: {miss:?}");
        // Turned off meanwhile, so turning it back on may check at once.
        if self.is_allowed() {
            self.pass().check_failed(miss);
        } else {
            self.pass().check_skipped();
        }
    }
}

/// A site's pass being checked for, one check at a time.
pub(super) enum PassCheck {
    /// Held for its WebView2, which dropping closes.
    Running { _check: Check },
    /// Its WebView2 being made, which sign-in waits out.
    Starting,
    /// Its WebView2 closing, or its pass verified.
    Verifying { recheck: bool },
}

impl App {
    /// Runs Cloudflare's check for `site`'s pass when it's due, while the
    /// window is on screen, as it passes only there.
    pub(super) fn check_pass(self: &Rc<Self>, site: PassSite) {
        let ui = self.ui();
        // stay out of the way while a sign-in window is open
        let may_run = || {
            self.sign_in_window.borrow().is_none()
                && !ui.get_signing_in_browser()
                && !ui.get_spotify_signing_in()
                && window::is_shown(&ui)
                && site.is_allowed()
        };
        let slot = &self.pass_checks[site as usize];
        if let Some(pass) = slot.borrow_mut().as_mut() {
            if let PassCheck::Verifying { recheck } = pass {
                *recheck = true;
            }
            return;
        }
        if !may_run() || !site.pass().wants_check() {
            site.pass().check_skipped();
            return;
        }
        site.pass().begin_renewal();
        // hold while WebView2 starts since message pumping can re-enter here
        *slot.borrow_mut() = Some(PassCheck::Starting);
        let weak = Rc::downgrade(self);
        let done = move |answer| {
            if let Some(app) = weak.upgrade() {
                app.pass_checked(site, answer);
            }
        };
        let started = Check::start(&ui, site.page(), may_run, done);
        let running = match started {
            Ok(Some(check)) => Some(PassCheck::Running { _check: check }),
            // sign-in opened, the window hid or the site was turned off
            // meanwhile, so wake waiters
            Ok(None) => {
                site.pass().check_skipped();
                None
            }
            Err(e) => {
                log::warn!("could not run the {site:?} check: {e}");
                site.failed(Miss::Failed(CheckFailure::PageFailed));
                None
            }
        };
        *slot.borrow_mut() = running;
    }

    fn pass_checked(self: &Rc<Self>, site: PassSite, answer: Result<String, Miss>) {
        // The first answer ends the check; any after it are dropped.
        let Some(check) = self.take_running_pass(site) else {
            return;
        };
        // Held while its WebView2 closes, so no check starts meanwhile.
        let verifying = PassCheck::Verifying { recheck: false };
        *self.pass_checks[site as usize].borrow_mut() = Some(verifying);
        drop(check);
        let token = match answer {
            Ok(token) => token,
            Err(miss) => {
                site.failed(miss);
                self.pass_verified(site);
                return;
            }
        };
        // `None` for a panic, which leaves the renewal to be ended here.
        match site {
            PassSite::Lyrics => {
                let work = async move { Some(hub::verify(token).await) };
                self.spawn(work, move |app, went_without| {
                    if went_without.is_none() {
                        site.failed(Miss::Refused);
                    }
                    app.pass_verified(site);
                    if went_without == Some(true) && hub::has_pass() {
                        app.refetch_lyrics();
                        app.keep_next_lyrics();
                    }
                });
            }
            PassSite::Lossless => {
                let work = async move {
                    monochrome::verify(token).await;
                    Some(())
                };
                self.spawn(work, move |app, verified| {
                    if verified.is_none() {
                        site.failed(Miss::Refused);
                    }
                    app.pass_verified(site);
                });
            }
        }
    }

    /// Runs the check asked for while the last one's answer was dealt with.
    fn pass_verified(self: &Rc<Self>, site: PassSite) {
        let verified = self.pass_checks[site as usize].borrow_mut().take();
        if matches!(verified, Some(PassCheck::Verifying { recheck: true })) {
            self.check_pass(site);
        }
    }

    fn take_running_pass(&self, site: PassSite) -> Option<PassCheck> {
        self.pass_checks[site as usize]
            .borrow_mut()
            .take_if(|pass| matches!(pass, PassCheck::Running { .. }))
    }

    /// Ends a running check, and fetches waiting on it go on.
    pub(super) fn stop_pass_check(&self, site: PassSite) {
        if let Some(check) = self.take_running_pass(site) {
            site.pass().check_skipped();
            drop(check);
        }
    }

    pub(super) fn stop_pass_checks(&self) {
        for site in [PassSite::Lyrics, PassSite::Lossless] {
            self.stop_pass_check(site);
        }
    }

    /// Whether a check's WebView2 is being made, which pumps messages.
    pub(super) fn is_pass_check_starting(&self) -> bool {
        self.pass_checks
            .iter()
            .any(|pass| matches!(*pass.borrow(), Some(PassCheck::Starting)))
    }
}

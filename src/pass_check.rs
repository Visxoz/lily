//! A site's Cloudflare check, which passes only a real browser: run in a
//! WebView2 a pixel in size on the main window. It passes by itself or fails,
//! unless its site lets one wanting a click show on a card.

use std::{
    cell::Cell,
    rc::{Rc, Weak},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use serde::Deserialize;
use slint::{ComponentHandle, Timer, TimerMode};
use url::Url;
use webview2_com::{
    Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL, COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
        ICoreWebView2_8, ICoreWebView2_22, ICoreWebView2NavigationCompletedEventArgs2,
    },
    NavigationCompletedEventHandler, NavigationStartingEventHandler,
    WebResourceRequestedEventHandler, take_pwstr,
};
use windows::{
    Win32::Foundation::RECT,
    core::{BOOL, Interface, PWSTR, w},
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetParent, SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos,
};
use wry::{
    NewWindowResponse, PermissionResponse, Rect, Theme, WebView, WebViewBuilderExtWindows,
    WebViewExtWindows,
    dpi::{LogicalPosition, LogicalSize},
    http::Request,
};

use crate::{
    AppWindow, CheckCard,
    api::lyrics::hub,
    google_sign_in::{self, PassStore},
    site_pass::{CheckFailure, Miss},
};

/// Time for the widget to retry an error of its own once or twice.
const LIMIT: Duration = Duration::from_secs(20);
/// Time to notice the card and click, within Monochrome's renewal limit.
const CLICK_LIMIT: Duration = Duration::from_secs(120);
/// An ignored card counts too, so none nags song after song.
const CARD_GAP: Duration = Duration::from_secs(30 * 60);
const LOOK_EVERY: Duration = Duration::from_millis(500);
/// Looks in a row the box on the card may fail before it's taken down.
const MISSED_LOOKS: u32 = 3;
/// Looks a page may leave unanswered before that counts as failing one.
const SLOW_LOOKS: u32 = 4;
/// Far longer than any token Cloudflare gives.
const MAX_TOKEN: usize = 8192;
/// A token with room for the rest of its message.
const MAX_MESSAGE: usize = 2 * MAX_TOKEN;
/// Cloudflare's widget, the one host the page's frames may load.
const WIDGET_HOST: &str = "challenges.cloudflare.com";
/// The page's size while its box may show: narrow, so a box as wide as the
/// page still fits the card.
const PAGE: (f64, f64) = (320.0, 600.0);
/// The widest box the card holds, in its own units.
const WIDEST: f64 = 304.0;

/// In every frame. Turnstile probes WebRTC, which would go around the proxy,
/// and passes without it; nothing on the page opens a picker or takes typing.
const GUARD: &str = "for (const name of ['RTCPeerConnection', 'webkitRTCPeerConnection', 'RTCSessionDescription', 'RTCIceCandidate', 'RTCDataChannel']) {
  try { delete window[name]; window[name] = undefined } catch {}
}
for (const name of ['share', 'canShare', 'clipboard']) {
  try { delete Navigator.prototype[name] } catch {}
}
try { Document.prototype.execCommand = () => false } catch {}
{
  const clicked = ['checkbox', 'radio', 'button', 'submit', 'reset', 'image', 'hidden', 'range'];
  const pickers = ['file', 'date', 'datetime-local', 'month', 'week', 'time', 'color'];
  const picker = t => t?.tagName === 'SELECT' || t?.tagName === 'INPUT' && pickers.includes(t.type);
  const typed = t => t?.isContentEditable || t?.tagName === 'TEXTAREA' || t?.tagName === 'SELECT' || t?.tagName === 'INPUT' && !clicked.includes(t.type);
  for (const type of ['click', 'mousedown', 'pointerdown']) {
    addEventListener(type, e => { if (picker(e.composedPath()[0])) { e.preventDefault(); e.stopImmediatePropagation() } }, true);
  }
  addEventListener('focusin', e => { const t = e.composedPath()[0]; if (typed(t)) t.blur() }, true);
}";
/// Better Lyrics' page posts its answer to its parent, which for a page alone
/// is itself.
const LISTENER: &str = "addEventListener('message', e => {
  if (e.source === window && typeof e.data?.type === 'string' && e.data.type.startsWith('turnstile-'))
    window.ipc.postMessage(JSON.stringify(e.data));
});";
/// Monochrome's page posts only to its own app, so the widget's hidden field
/// is read as it fills. Scripts run in every frame, and only the page has it.
const FIELD_READER: &str = "if (window === top) {
  const poll = setInterval(() => {
    const token = document.getElementsByName('cf-turnstile-response')[0]?.value;
    if (typeof token !== 'string' || !token) return;
    clearInterval(poll);
    window.ipc.postMessage(JSON.stringify({ type: 'turnstile-token', token }));
  }, 400);
}";
/// Where the box sits, in the page's pixels, and how many of the screen's each
/// is; `null` if something else covers it. Where the page can see Cloudflare's
/// frame it must be Cloudflare's; in a closed shadow root only its host shows,
/// drawn in to the box's own size.
const FIND_BOX: &str = "(() => {
  const box = document.querySelector('#w, .cf-turnstile');
  const frame = box?.querySelector('iframe');
  const target = frame ?? box;
  if (!target) return null;
  Object.assign(box.style, { display: 'inline-block', lineHeight: 0 });
  if (frame) { try { if (new URL(frame.src).host !== 'challenges.cloudflare.com') return null } catch { return null } }
  const rect = target.getBoundingClientRect();
  const hit = document.elementFromPoint(rect.x + rect.width / 2, rect.y + rect.height / 2);
  if (frame ? hit !== frame : !box.contains(hit)) return null;
  return [rect.x, rect.y, rect.width, rect.height, devicePixelRatio];
})()";

/// A site's check page and how its token is read.
pub struct Site {
    host: &'static str,
    page: &'static str,
    script: &'static str,
    store: &'static PassStore,
    /// Whether a box wanting a click goes on the card.
    shows_card: bool,
}

pub static LYRICS: Site = Site {
    host: hub::HOST,
    page: hub::CHALLENGE_URL,
    script: LISTENER,
    store: &google_sign_in::LYRICS_PASS,
    shows_card: false,
};

pub static MONOCHROME: Site = Site {
    host: "monochrome.st",
    page: "https://monochrome.st/challenge",
    script: FIELD_READER,
    store: &google_sign_in::LOSSLESS_PASS,
    shows_card: true,
};

/// When a card last went up.
static LAST_CARD: Mutex<Option<Instant>> = Mutex::new(None);

fn last_card() -> MutexGuard<'static, Option<Instant>> {
    LAST_CARD.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Empties Monochrome's web data as Lossless goes off. Only the user turns it
/// back on, so a card may then come at once.
pub fn forget_monochrome() {
    *last_card() = None;
    MONOCHROME.store.forget();
}

/// The token, or why there is none.
type Answer = Result<String, Miss>;

/// Dropping it ends the check and takes its card down.
pub struct Check {
    site: &'static Site,
    running: Option<Rc<Running>>,
    /// The only strong reference, so an answer still queued is dropped with it.
    _done: Rc<dyn Fn(Answer)>,
}

impl Drop for Check {
    fn drop(&mut self) {
        if let Some(running) = self.running.take() {
            running.close();
        }
        self.site.store.closed();
    }
}

#[derive(Deserialize)]
struct Message<'a> {
    r#type: &'a str,
    token: Option<String>,
}

impl Check {
    /// `done` gets the answer after the event that brought it, so it may drop
    /// the check. `None` while the site's old web data is still being deleted,
    /// or once `may_run` says no, as making a WebView2 lets other events in.
    pub fn start(
        ui: &AppWindow,
        site: &'static Site,
        may_run: impl Fn() -> bool,
        done: impl Fn(Answer) + 'static,
    ) -> Result<Option<Self>, String> {
        let Some(mut context) = site.store.context() else {
            return Ok(None);
        };
        let done: Rc<dyn Fn(Answer)> = Rc::new(done);
        // Made first, so its store is swept however this ends.
        let mut check = Self {
            site,
            running: None,
            _done: done,
        };
        let weak = Rc::downgrade(&check._done);
        let answer: Rc<dyn Fn(Answer)> = Rc::new(move |answer| {
            let weak = weak.clone();
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(done) = weak.upgrade() {
                    done(answer);
                }
            });
        });
        let theme = if ui.global::<crate::Theme>().get_light() {
            Theme::Light
        } else {
            Theme::Dark
        };
        let from_page = answer.clone();
        // wry reads the context only while building on Windows, so it isn't kept.
        let webview = google_sign_in::pass_view(&mut context)
            .with_transparent(!site.shows_card)
            .with_theme(theme)
            .with_focused(false)
            .with_default_context_menus(false)
            .with_browser_accelerator_keys(false)
            .with_bounds(Rect {
                position: LogicalPosition::new(0, 0).into(),
                size: LogicalSize::new(1, 1).into(),
            })
            .with_initialization_script(GUARD)
            .with_initialization_script(site.script)
            .with_ipc_handler(move |request: Request<String>| {
                if let Some(token) = answer_in(&request, site.host) {
                    from_page(token.ok_or(Miss::Failed(CheckFailure::TimedOut)));
                }
            })
            .with_navigation_handler(move |url| {
                Url::parse(&url)
                    .is_ok_and(|url| is_page(site.host, Some(url.scheme()), url.host_str()))
            })
            .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
            .with_permission_handler(|_| PermissionResponse::Deny)
            .build_as_child(&ui.window().window_handle())
            .map_err(|e| e.to_string())?;
        let page_failed = answer.clone();
        keep_to(&webview, site.host, move || {
            page_failed(Err(Miss::Failed(CheckFailure::PageFailed)));
        })
        .map_err(|e| e.to_string())?;
        let running = Rc::new(Running {
            webview,
            ui: ui.as_weak(),
            answer,
            limit: Timer::default(),
            looks: Timer::default(),
            looked: Arc::default(),
            unanswered: Cell::new(0),
            missed: Cell::new(0),
            seen: Cell::new(Seen::Nothing),
            on_card: Cell::new(None),
            slot: Cell::default(),
        });
        if site.shows_card {
            running.watch(ui).map_err(|e| e.to_string())?;
        }
        running.end_after(LIMIT);
        let running = check.running.insert(running);
        if !may_run() || site.store.is_forgotten() {
            return Ok(None);
        }
        // Only once the page is held to its hosts.
        running
            .webview
            .load_url(site.page)
            .map_err(|e| e.to_string())?;
        Ok(Some(check))
    }
}

/// What has shown of Cloudflare's box, which out of its hidden size is for a
/// click or an error.
#[derive(Clone, Copy, PartialEq)]
enum Seen {
    Nothing,
    /// Only at a size Cloudflare's never has.
    Odd,
    Widget,
}

/// Cloudflare's box in the page's pixels, and the screen's to each of those.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Found {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    scale: f64,
}

impl Found {
    fn read(json: &str) -> Option<Self> {
        let numbers: [f64; 5] = serde_json::from_str(json).ok()?;
        let sane = numbers
            .iter()
            .all(|n| n.is_finite() && n.abs() <= 100_000.0);
        let [x, y, width, height, scale] = numbers;
        (sane && width > 0.0 && height > 0.0 && (0.1..=20.0).contains(&scale)).then_some(Self {
            x,
            y,
            width,
            height,
            scale,
        })
    }

    /// Turnstile's sizes: normal 300x65, compact 150x140, and flexible, 65
    /// high and at least 300 wide.
    fn is_widget(&self) -> bool {
        let near = |value: f64, target: f64| (value - target).abs() <= 2.0;
        near(self.height, 65.0) && self.width >= 298.0
            || near(self.width, 150.0) && near(self.height, 140.0)
    }
}

/// The card's hole for the box, in the window's own units.
#[derive(Default, Clone, Copy)]
struct Slot {
    x: f32,
    y: f32,
    /// Nothing of the app's own is over it, which the page would paint above.
    clear: bool,
}

struct Running {
    webview: WebView,
    ui: slint::Weak<AppWindow>,
    answer: Rc<dyn Fn(Answer)>,
    limit: Timer,
    looks: Timer,
    /// The page's last answer to `FIND_BOX`, unread.
    looked: Arc<Mutex<Option<Option<Found>>>>,
    unanswered: Cell<u32>,
    /// Looks in a row the box on the card failed.
    missed: Cell<u32>,
    seen: Cell<Seen>,
    /// The box on the card, once it's up.
    on_card: Cell<Option<Found>>,
    slot: Cell<Slot>,
}

impl Running {
    /// Ends the check `limit` from now, in place of any limit before.
    fn end_after(self: &Rc<Self>, limit: Duration) {
        let weak = Rc::downgrade(self);
        self.limit.start(TimerMode::SingleShot, limit, move || {
            if let Some(running) = weak.upgrade() {
                running.give_up();
            }
        });
    }

    fn give_up(&self) {
        (self.answer)(Err(match self.seen.get() {
            Seen::Widget => Miss::NeedsTap,
            Seen::Odd => Miss::Failed(CheckFailure::OddBox),
            Seen::Nothing => Miss::Failed(CheckFailure::NoBox),
        }));
    }

    /// Looks for the box, which goes on the card once it shows itself.
    fn watch(self: &Rc<Self>, ui: &AppWindow) -> windows::core::Result<()> {
        // Laid out at a real size behind the pixel that shows.
        self.set_page_at(0, 0)?;
        let card = ui.global::<CheckCard>();
        let on = |action: fn(&Rc<Self>)| {
            let weak: Weak<Self> = Rc::downgrade(self);
            move || {
                if let Some(running) = weak.upgrade() {
                    action(&running);
                }
            }
        };
        // Holds off checking until Lossless is turned on again or Lily restarts.
        card.on_not_now(on(|running| (running.answer)(Err(Miss::Declined))));
        let weak = Rc::downgrade(self);
        card.on_placed(move |x, y, clear| {
            if let Some(running) = weak.upgrade() {
                running.slot.set(Slot { x, y, clear });
                running.place();
            }
        });
        self.looks.start(
            TimerMode::Repeated,
            LOOK_EVERY,
            on(|running| running.look()),
        );
        Ok(())
    }

    /// Reads where the box was as of the last look, and looks again.
    fn look(self: &Rc<Self>) {
        let looked = self
            .looked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if looked.is_none() && self.unanswered.get() < SLOW_LOOKS {
            // The first look, or a page yet to answer one.
            if self.unanswered.replace(self.unanswered.get() + 1) == 0 {
                self.ask();
            }
            return;
        }
        self.unanswered.set(1);
        self.ask();
        let found = looked.flatten();
        let Some(widget) = found.filter(Found::is_widget) else {
            if self.seen.get() == Seen::Nothing && found.is_some_and(|found| found.height > 8.0) {
                self.seen.set(Seen::Odd);
            }
            // Anything else the page shows never stays on the card.
            if self.on_card.get().is_some() {
                self.missed.set(self.missed.get() + 1);
                if self.missed.get() >= MISSED_LOOKS {
                    (self.answer)(Err(Miss::Failed(CheckFailure::RefusedBox)));
                }
            }
            return;
        };
        self.missed.set(0);
        self.seen.set(Seen::Widget);
        self.show(widget);
    }

    fn ask(&self) {
        let looked = self.looked.clone();
        // A failed look goes unanswered, which counts as a miss.
        let _ = self
            .webview
            .evaluate_script_with_callback(FIND_BOX, move |json| {
                *looked.lock().unwrap_or_else(PoisonError::into_inner) = Some(Found::read(&json));
            });
    }

    /// Puts the card up, or keeps it on the box as that moves.
    fn show(self: &Rc<Self>, widget: Found) {
        let Some(ui) = self.ui.upgrade() else { return };
        if self.on_card.get().is_none() {
            let now = Instant::now();
            let mut last = last_card();
            if last.is_some_and(|at| now.saturating_duration_since(at) < CARD_GAP) {
                return self.give_up();
            }
            *last = Some(now);
            self.end_after(CLICK_LIMIT);
        }
        self.on_card.set(Some(widget));
        let card = ui.global::<CheckCard>();
        let to_window = widget.scale / f64::from(ui.window().scale_factor());
        card.set_widget_width((widget.width * to_window).min(WIDEST) as f32);
        card.set_widget_height((widget.height * to_window) as f32);
        card.set_open(true);
        self.place();
    }

    /// Fits the page's window over the card's slot, moved so only the box
    /// shows, a wider one cut evenly from both sides; out of sight otherwise.
    fn place(&self) {
        let (Some(ui), Some(widget)) = (self.ui.upgrade(), self.on_card.get()) else {
            return;
        };
        let slot = self.slot.get();
        if !slot.clear {
            return self.set_hole(0, 0, 1, 1);
        }
        let scale = f64::from(ui.window().scale_factor());
        let px = |length: f64| length.round() as i32;
        let whole = widget.width * widget.scale;
        let width = whole.min(WIDEST * scale);
        let left = widget.x * widget.scale + (whole - width) / 2.0;
        if let Err(e) = self.set_page_at(-px(left), -px(widget.y * widget.scale)) {
            log::warn!("could not place the check: {e}");
        }
        self.set_hole(
            px(f64::from(slot.x) * scale),
            px(f64::from(slot.y) * scale),
            px(width),
            px(widget.height * widget.scale),
        );
    }

    /// Moves the page within its own window, which clips it.
    fn set_page_at(&self, left: i32, top: i32) -> windows::core::Result<()> {
        let scale = self
            .ui
            .upgrade()
            .map_or(1.0, |ui| f64::from(ui.window().scale_factor()));
        let bounds = RECT {
            left,
            top,
            right: left + (PAGE.0 * scale) as i32,
            bottom: top + (PAGE.1 * scale) as i32,
        };
        // SAFETY: a live controller, called on the thread that made it.
        unsafe { self.webview.controller().SetBounds(bounds) }
    }

    fn set_hole(&self, x: i32, y: i32, width: i32, height: i32) {
        // SAFETY: the page's own window, alive as long as `webview`.
        unsafe {
            SetWindowPos(
                self.webview.hwnd().0,
                std::ptr::null_mut(),
                x,
                y,
                width,
                height,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
        }
    }

    /// Stops the timers before WebView2 goes, so its teardown can't fire them.
    fn close(&self) {
        self.limit.stop();
        self.looks.stop();
        if self.on_card.take().is_none() {
            return;
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<CheckCard>().set_open(false);
        }
        // A click on the box took the keyboard, which goes back to the app,
        // never bringing it in front of another.
        // SAFETY: only reads window handles.
        let in_front = unsafe { GetForegroundWindow() == GetParent(self.webview.hwnd().0) };
        if in_front {
            let _ = self.webview.focus_parent();
        }
    }
}

/// Holds the page to its own host and its frames to Cloudflare's, scripts'
/// requests too, silences it, and calls `failed` if it can't be loaded.
fn keep_to(
    webview: &WebView,
    host: &'static str,
    failed: impl Fn() + 'static,
) -> windows::core::Result<()> {
    let view = webview.webview();
    let environment = webview.environment();
    let frames = NavigationStartingEventHandler::create(Box::new(|_, args| {
        let Some(args) = args else { return Ok(()) };
        let mut uri = PWSTR::null();
        // SAFETY: live event arguments, which hand over a string to free.
        unsafe {
            args.Uri(&mut uri)?;
            args.SetCancel(!is_frame(&take_pwstr(uri)))
        }
    }));
    let requests = WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else { return Ok(()) };
        let mut uri = PWSTR::null();
        // SAFETY: live event arguments, which hand over a string to free.
        unsafe {
            args.Request()?.Uri(&mut uri)?;
            if !may_load(host, &take_pwstr(uri)) {
                let refusal =
                    environment.CreateWebResourceResponse(None, 403, w!("Forbidden"), w!(""))?;
                args.SetResponse(&refusal)?;
            }
        }
        Ok(())
    }));
    let loaded = NavigationCompletedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else { return Ok(()) };
        let mut ok = BOOL::default();
        let mut status = 0_i32;
        // SAFETY: live event arguments, written to locals.
        unsafe {
            args.IsSuccess(&mut ok)?;
            args.cast::<ICoreWebView2NavigationCompletedEventArgs2>()?
                .HttpStatusCode(&mut status)?;
        }
        // A site's own error page may still hold the check.
        if !ok.as_bool() && status == 0 {
            failed();
        }
        Ok(())
    }));
    let mut token = 0_i64;
    // SAFETY: a live WebView2 on its own thread, which keeps the handlers.
    unsafe {
        // Without the newer call a worker's requests aren't seen, only a page's.
        match view.cast::<ICoreWebView2_22>() {
            Ok(view) => view.AddWebResourceRequestedFilterWithRequestSourceKinds(
                w!("*"),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
            )?,
            Err(_) => {
                view.AddWebResourceRequestedFilter(w!("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?
            }
        }
        view.add_WebResourceRequested(&requests, &mut token)?;
        view.add_FrameNavigationStarting(&frames, &mut token)?;
        view.add_NavigationCompleted(&loaded, &mut token)?;
        view.cast::<ICoreWebView2_8>()?.SetIsMuted(true)
    }
}

/// The site's page only; the frames inside it are `is_frame`'s.
fn is_page(site: &str, scheme: Option<&str>, host: Option<&str>) -> bool {
    scheme == Some("https") && host == Some(site)
}

/// Cloudflare's frames, and the blank ones it draws its widget in.
fn is_frame(url: &str) -> bool {
    matches!(url, "about:blank" | "about:srcdoc")
        || Url::parse(url)
            .is_ok_and(|url| url.scheme() == "https" && url.host_str() == Some(WIDGET_HOST))
}

/// Anything not fetched from the web is the page's own, such as a blob. The
/// widget also fetches from hosts under its own.
fn may_load(site: &str, url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| match url.scheme() {
        "https" => url.host_str().is_some_and(|host| {
            host == site
                || (host.strip_suffix(WIDGET_HOST))
                    .is_some_and(|sub| sub.is_empty() || sub.ends_with('.'))
        }),
        "http" | "ws" | "wss" | "ftp" | "file" => false,
        _ => true,
    })
}

/// `Some(None)` for a failure, `None` for a message that answers nothing.
fn answer_in(request: &Request<String>, site: &str) -> Option<Option<String>> {
    let uri = request.uri();
    if !is_page(site, uri.scheme_str(), uri.host()) || request.body().len() > MAX_MESSAGE {
        return None;
    }
    let message: Message = serde_json::from_str(request.body()).ok()?;
    // The widget renews an expired token and retries an error itself; the
    // time limit ends one that keeps failing.
    match message.r#type {
        "turnstile-token" => Some(
            message
                .token
                .filter(|t| !t.is_empty() && t.len() <= MAX_TOKEN),
        ),
        "turnstile-timeout" => Some(None),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(uri: &str, body: &str) -> Option<Option<String>> {
        let request = Request::builder().uri(uri).body(body.to_owned()).unwrap();
        answer_in(&request, hub::HOST)
    }

    const PAGE: &str = hub::CHALLENGE_URL;

    #[test]
    fn takes_only_the_pages_answers() {
        let token = r#"{"type":"turnstile-token","token":"abc"}"#;
        assert_eq!(answer(PAGE, token), Some(Some("abc".to_owned())));
        assert_eq!(answer("http://lyrics.api.dacubeking.com/", token), None);
        assert_eq!(
            answer("https://lyrics.api.dacubeking.com.evil.com/", token),
            None
        );
        assert_eq!(answer("https://evil.com/", token), None);
        assert_eq!(answer(MONOCHROME.page, token), None, "another site's");
    }

    #[test]
    fn reads_the_answer() {
        assert_eq!(answer(PAGE, r#"{"type":"turnstile-timeout"}"#), Some(None));
        assert_eq!(
            answer(PAGE, r#"{"type":"turnstile-token","token":""}"#),
            Some(None)
        );
        assert_eq!(answer(PAGE, r#"{"type":"turnstile-token"}"#), Some(None));
        let long = "a".repeat(MAX_TOKEN + 1);
        let body = format!(r#"{{"type":"turnstile-token","token":"{long}"}}"#);
        assert_eq!(answer(PAGE, &body), Some(None));
        assert_eq!(answer(PAGE, r#"{"type":"turnstile-error"}"#), None);
        assert_eq!(answer(PAGE, "not json"), None);
        let huge = format!(
            r#"{{"type":"turnstile-timeout","x":"{}"}}"#,
            "a".repeat(MAX_MESSAGE)
        );
        assert_eq!(answer(PAGE, &huge), None);
    }

    #[test]
    fn keeps_to_the_page_and_cloudflares_frames() {
        for site in [&LYRICS, &MONOCHROME] {
            let page = Url::parse(site.page).unwrap();
            assert!(is_page(site.host, Some(page.scheme()), page.host_str()));
            assert!(!is_page(site.host, Some("http"), Some(site.host)));
            assert!(!is_page(site.host, Some("https"), Some(WIDGET_HOST)));
            assert!(!is_page(site.host, Some("https"), None));
            assert!(may_load(site.host, site.page));
            assert!(may_load(
                site.host,
                "https://challenges.cloudflare.com/a.js"
            ));
            assert!(may_load(
                site.host,
                "blob:https://challenges.cloudflare.com/1"
            ));
            assert!(may_load(
                site.host,
                "https://sub.challenges.cloudflare.com/a"
            ));
            for refused in [
                "https://evil.com/a.js",
                "https://evilchallenges.cloudflare.com/a.js",
                "https://challenges.cloudflare.com.evil.com/a.js",
                "http://challenges.cloudflare.com/a.js",
                "file:///C:/a",
                "",
            ] {
                assert!(!may_load(site.host, refused), "{refused}");
            }
        }
        assert!(!may_load(MONOCHROME.host, hub::CHALLENGE_URL));
        assert!(is_frame("https://challenges.cloudflare.com/turnstile"));
        assert!(is_frame("about:srcdoc") && is_frame("about:blank"));
        assert!(!is_frame("about:settings"));
        assert!(!is_frame("https://monochrome.st/"));
        assert!(!is_frame("http://challenges.cloudflare.com/"));
        assert!(!is_frame("https://sub.challenges.cloudflare.com/"));
        assert!(!is_frame("data:text/html,x"));
    }

    #[test]
    fn knows_cloudflares_box_by_its_size() {
        let is_widget = |json: &str| Found::read(json).map(|found| found.is_widget());
        assert_eq!(is_widget("[8,8,300,65,1.5]"), Some(true));
        assert_eq!(is_widget("[8,8,150,140,1]"), Some(true), "compact");
        assert_eq!(is_widget("[8,8,700,64.5,1]"), Some(true), "flexible");
        assert_eq!(is_widget("[8,8,300,200,1]"), Some(false));
        assert_eq!(is_widget("[8,8,200,65,1]"), Some(false));
        for none in ["null", "", "[8,8,300,65]", "[8,8,0,0,1]", "[8,8,300,65,0]"] {
            assert_eq!(is_widget(none), None, "{none}");
        }
        assert_eq!(is_widget("[1e9,8,300,65,1]"), None);
    }
}

//! Roblox's own sign-in page, shown inside the Add instance window: a WebView2
//! child window over the manager's, InPrivate, so the sign-in is kept nowhere on
//! disk.
//!
//! A `.ROBLOSECURITY` cookie can show up before the sign-in has finished (for
//! example part way through "Continue with Google"), and Roblox replaces it as the
//! page goes on, so the first one seen may already be dead. The page is therefore
//! asked, from inside, whether Roblox counts it as signed in
//! (`users.roblox.com/v1/users/authenticated` with the page's own cookies), and the
//! cookies are taken only once it says yes and they have not changed since.
//!
//! When Roblox's servers fail, the page is their bare error text, with nothing on
//! it to press. A Roblox page that fails to load is therefore hidden and loaded
//! again a few times ([`Reloads`]); after that the window says what is wrong, with
//! a Try again button ([`show_trouble`]).

use std::time::{Duration, Instant};

use eframe::egui;
use nim_core::roblox::{COOKIE_NAME, COOKIE_URL, LOGIN_URL, Secret, is_cookie};

use crate::kit::{self, Icon, Kind};
use crate::theme;

/// How often the page's cookies are looked at.
const LOOK_EVERY: Duration = Duration::from_millis(400);
/// How long to wait for the page to answer whether it is signed in before asking
/// again.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(2);
/// If the page never answers (a script blocked, say), the cookies are taken after
/// they have stayed the same this long on a Roblox page that is not the sign-in
/// page, as before the check existed.
const SETTLED_AFTER: Duration = Duration::from_secs(8);
/// How long to wait before each time a failed page is loaded again by itself; after
/// the last one the person is asked.
const RELOAD_AFTER: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

pub use imp::Login;

/// The page's answer: the status `users/authenticated` gave, and when.
type Answer = std::sync::Arc<std::sync::Mutex<Option<(u16, Instant)>>>;

/// Posts the status of `users/authenticated`, asked with the page's own cookies.
const ASK_SCRIPT: &str = "fetch('https://users.roblox.com/v1/users/authenticated',\
{credentials:'include',cache:'no-store'})\
.then(function(r){window.ipc.postMessage('nim-auth:'+r.status)})\
.catch(function(){window.ipc.postMessage('nim-auth:0')});";

/// What the sign-in page has, as last looked at.
#[derive(Default)]
struct Watch {
    /// The `.ROBLOSECURITY` values, and since when they have been these.
    cookies: Vec<String>,
    since: Option<Instant>,
    asked: Option<Instant>,
}

impl Watch {
    /// Takes the latest cookies; returns them once the page said it is signed in
    /// after they last changed (or they settled on a Roblox page without an answer).
    fn update(
        &mut self,
        now: Instant,
        cookies: Vec<String>,
        answer: Option<(u16, Instant)>,
        on_roblox_page: bool,
    ) -> Step {
        if cookies.is_empty() {
            *self = Self::default();
            return Step::Wait;
        }
        if cookies != self.cookies {
            self.cookies = cookies;
            self.since = Some(now);
            self.asked = None;
        }
        let since = self.since.unwrap_or(now);
        if let Some((200, at)) = answer
            && at >= since
            && self.asked.is_some_and(|asked| at >= asked)
        {
            return Step::Take(self.cookies.clone());
        }
        // Without an answer about these cookies; a "not signed in" answer is not
        // overruled.
        let unanswered = answer.is_none_or(|(_, at)| at < since);
        if on_roblox_page && unanswered && now.duration_since(since) >= SETTLED_AFTER {
            return Step::Take(self.cookies.clone());
        }
        if on_roblox_page
            && self
                .asked
                .is_none_or(|asked| now.duration_since(asked) >= ASK_AGAIN_AFTER)
        {
            self.asked = Some(now);
            return Step::Ask;
        }
        Step::Wait
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Wait,
    /// Ask the page whether it is signed in.
    Ask,
    Take(Vec<String>),
}

/// The page's `.ROBLOSECURITY` values, given as (domain, name, value): each
/// once, www.roblox.com's before .roblox.com's (the browser sends both, the
/// more specific first), anything that is not a Roblox sign-in left out.
fn sign_in_values<'a>(
    cookies: impl IntoIterator<Item = (Option<&'a str>, &'a str, &'a str)>,
) -> Vec<String> {
    let mut cookies: Vec<_> = cookies.into_iter().collect();
    cookies.sort_by_key(|(domain, ..)| std::cmp::Reverse(domain.map_or(0, str::len)));
    let mut values: Vec<String> = Vec::new();
    for (_, name, value) in cookies {
        if name == COOKIE_NAME && is_cookie(value) && !values.iter().any(|v| v == value) {
            values.push(value.to_owned());
        }
    }
    values
}

/// Whether `url` is one of Roblox's pages.
fn roblox_page(url: &str) -> bool {
    url.strip_prefix("https://").is_some_and(|rest| {
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        host == "roblox.com" || host.ends_with(".roblox.com")
    })
}

/// Whether `url` is a Roblox page other than the sign-in page itself.
fn signed_in_page(url: &str) -> bool {
    let path = url
        .strip_prefix("https://")
        .and_then(|rest| rest.find('/').map(|at| &rest[at..]))
        .unwrap_or("");
    roblox_page(url) && !path.to_ascii_lowercase().starts_with("/login")
}

/// Whether `url` is a pop-up a Roblox sign-in method needs: Roblox's own pages,
/// Google's or Apple's sign-in.
fn sign_in_popup(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#', ':']).next().unwrap_or("");
    let under = |domain: &str| host == domain || host.ends_with(&format!(".{domain}"));
    under("roblox.com") || host == "accounts.google.com" || host == "appleid.apple.com"
}

/// Why a page did not load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// Roblox's servers answered with an error (5xx).
    Server(u16),
    /// Nothing answered.
    Unreachable,
}

/// What became of loading a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Loaded {
    Page,
    Failed(Failure),
}

/// What a finished navigation means: its HTTP status (0 when there was no answer)
/// and whether it ended because the connection failed. `None` when it says nothing
/// about the page, like one stopped by the next.
fn loaded(status: u16, no_connection: bool) -> Option<Loaded> {
    match status {
        500..=599 => Some(Loaded::Failed(Failure::Server(status))),
        0 if no_connection => Some(Loaded::Failed(Failure::Unreachable)),
        0 => None,
        _ => Some(Loaded::Page),
    }
}

/// A Roblox page that failed to load, and when it is loaded again.
#[derive(Default)]
struct Reloads {
    failure: Option<Failure>,
    /// How many times it was loaded again by itself.
    done: usize,
    /// When it is loaded again; `None` with a failure: under way, or given up.
    due: Option<Instant>,
    given_up: bool,
}

/// What the window shows in place of a page that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Trouble {
    pub failure: Failure,
    /// It is not loaded again by itself any more.
    pub given_up: bool,
}

impl Reloads {
    fn loaded(&mut self, now: Instant, loaded: Loaded) {
        match loaded {
            Loaded::Page => *self = Self::default(),
            Loaded::Failed(failure) => {
                self.failure = Some(failure);
                match RELOAD_AFTER.get(self.done) {
                    Some(wait) => self.due = Some(now + *wait),
                    None => {
                        self.due = None;
                        self.given_up = true;
                    }
                }
            }
        }
    }

    /// Whether to load the page again now.
    fn take_due(&mut self, now: Instant) -> bool {
        let due = self.due.is_some_and(|due| now >= due);
        if due {
            self.due = None;
            self.done += 1;
        }
        due
    }

    /// The person asked: starts over, the failure shown until the page loads.
    fn again(&mut self) {
        *self = Self {
            failure: self.failure,
            ..Self::default()
        };
    }

    fn trouble(&self) -> Option<Trouble> {
        self.failure.map(|failure| Trouble {
            failure,
            given_up: self.given_up,
        })
    }
}

impl Trouble {
    fn text(self) -> &'static str {
        match (self.failure, self.given_up) {
            (Failure::Server(_), false) => {
                "Roblox's servers are having trouble. Loading the page again…"
            }
            (Failure::Unreachable, false) => "Cannot reach Roblox. Loading the page again…",
            (Failure::Server(_), true) => {
                "Roblox's servers are having trouble. Wait a moment, then try again."
            }
            (Failure::Unreachable, true) => {
                "Cannot reach Roblox. Check this PC's internet connection, then try again."
            }
        }
    }
}

/// Loads a failed page again when it is due and, while there is one, says so in
/// `rect`, where the page is hidden meanwhile. Call it every frame.
pub fn show_trouble(ui: &mut egui::Ui, rect: egui::Rect, login: &mut Login) {
    let Some(trouble) = login.trouble() else {
        return;
    };
    let area = egui::Rect::from_center_size(
        rect.center(),
        egui::vec2((rect.width() - 32.0).max(0.0), 80.0),
    );
    let mut again = false;
    ui.scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
        ui.vertical_centered(|ui| {
            ui.label(
                egui::RichText::new(trouble.text())
                    .size(14.0)
                    .color(if trouble.given_up {
                        theme::TEXT
                    } else {
                        theme::TEXT_MUTED
                    }),
            );
            if trouble.given_up {
                ui.add_space(theme::SPACE_2);
                again = kit::button(ui, Kind::Primary, Some(Icon::Refresh), "Try again").clicked();
            }
        });
    });
    if again {
        login.load_again();
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use raw_window_handle::HasWindowHandle;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_WEB_ERROR_STATUS, COREWEBVIEW2_WEB_ERROR_STATUS_CANNOT_CONNECT,
        COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_RESET, COREWEBVIEW2_WEB_ERROR_STATUS_DISCONNECTED,
        COREWEBVIEW2_WEB_ERROR_STATUS_HOST_NAME_NOT_RESOLVED,
        COREWEBVIEW2_WEB_ERROR_STATUS_SERVER_UNREACHABLE, COREWEBVIEW2_WEB_ERROR_STATUS_TIMEOUT,
        ICoreWebView2NavigationCompletedEventArgs2,
    };
    use webview2_com::NavigationCompletedEventHandler;
    use windows_core::Interface;
    use wry::WebViewExtWindows;
    use wry::dpi::{PhysicalPosition, PhysicalSize};
    use wry::{NewWindowResponse, Rect, WebContext, WebView, WebViewBuilder};

    pub struct Login {
        // Dropped before the context it was made in.
        webview: WebView,
        _context: WebContext,
        /// Where it is, in the window's pixels.
        placed: egui::Rect,
        /// Whether the window wants it shown; it is hidden all the same while its
        /// page has failed.
        wanted: bool,
        visible: bool,
        looked: Instant,
        watch: Watch,
        answer: Answer,
        /// What became of the last navigation, until looked at.
        finished: Finished,
        reloads: Reloads,
    }

    type Finished = std::sync::Arc<std::sync::Mutex<Option<Loaded>>>;

    /// Keeps in `finished` what becomes of the page's navigations, and wakes the
    /// window. Straight through WebView2: wry's page-load handler has no status.
    #[allow(unsafe_code)]
    fn watch_navigations(
        webview: &WebView,
        finished: Finished,
        ctx: egui::Context,
    ) -> windows_core::Result<()> {
        let handler = NavigationCompletedEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let mut status = 0;
            let mut error = COREWEBVIEW2_WEB_ERROR_STATUS::default();
            // SAFETY: COM calls on the event's own arguments.
            unsafe {
                args.WebErrorStatus(&mut error)?;
                args.cast::<ICoreWebView2NavigationCompletedEventArgs2>()?
                    .HttpStatusCode(&mut status)?;
            }
            let no_connection = [
                COREWEBVIEW2_WEB_ERROR_STATUS_CANNOT_CONNECT,
                COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_RESET,
                COREWEBVIEW2_WEB_ERROR_STATUS_DISCONNECTED,
                COREWEBVIEW2_WEB_ERROR_STATUS_HOST_NAME_NOT_RESOLVED,
                COREWEBVIEW2_WEB_ERROR_STATUS_SERVER_UNREACHABLE,
                COREWEBVIEW2_WEB_ERROR_STATUS_TIMEOUT,
            ]
            .contains(&error);
            if let Some(what) = loaded(u16::try_from(status).unwrap_or(0), no_connection) {
                *finished.lock().unwrap_or_else(|e| e.into_inner()) = Some(what);
                ctx.request_repaint();
            }
            Ok(())
        }));
        let mut token = 0;
        // SAFETY: a COM call on this (the UI) thread's WebView2.
        unsafe {
            webview
                .webview()
                .add_NavigationCompleted(&handler, &mut token)
        }
    }

    fn bounds(rect: egui::Rect) -> Rect {
        Rect {
            position: PhysicalPosition::new(rect.min.x.round() as i32, rect.min.y.round() as i32)
                .into(),
            size: PhysicalSize::new(
                rect.width().round().max(1.0) as u32,
                rect.height().round().max(1.0) as u32,
            )
            .into(),
        }
    }

    impl Login {
        /// Opens the sign-in page over `window` at `rect` (in the window's pixels).
        /// `ctx` is woken when a page has loaded or failed.
        pub fn open(
            window: &impl HasWindowHandle,
            rect: egui::Rect,
            ctx: &egui::Context,
        ) -> Result<Self, String> {
            // WebView2 keeps its browser files here; InPrivate keeps cookies in
            // memory only.
            let folder = nim_win::paths::user_data_dir()
                .map_err(|e| e.to_string())?
                .join("WebView2");
            let mut context = WebContext::new(Some(folder));
            let answer = Answer::default();
            let heard = answer.clone();
            let webview = WebViewBuilder::new_with_web_context(&mut context)
                .with_url(LOGIN_URL)
                .with_incognito(true)
                .with_focused(true)
                .with_bounds(bounds(rect))
                // Sign-in pop-ups ("Continue with Google", Apple) open in a window
                // of the same InPrivate browser, so their sign-in reaches the page;
                // anything else (help pages, links) stays out.
                .with_new_window_req_handler(|url, _| {
                    if sign_in_popup(&url) {
                        NewWindowResponse::Allow
                    } else {
                        // Only the host: the query can carry a sign-in code.
                        tracing::info!(
                            "sign-in page: pop-up to {:?} not opened",
                            crate::browser::host_of(&url)
                        );
                        NewWindowResponse::Deny
                    }
                })
                .with_ipc_handler(move |request: wry::http::Request<String>| {
                    if let Some(status) = request
                        .body()
                        .strip_prefix("nim-auth:")
                        .and_then(|s| s.parse::<u16>().ok())
                    {
                        *heard.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some((status, Instant::now()));
                    }
                })
                .build_as_child(window)
                .map_err(|e| format!("cannot open Roblox's sign-in page (WebView2): {e}"))?;
            let finished = Finished::default();
            // Without it the page still works; its errors are shown as they come.
            if let Err(e) = watch_navigations(&webview, finished.clone(), ctx.clone()) {
                tracing::warn!("cannot watch the sign-in page for errors: {e}");
            }
            tracing::info!("Roblox sign-in page opened");
            Ok(Self {
                webview,
                _context: context,
                placed: rect,
                wanted: true,
                visible: true,
                looked: Instant::now(),
                watch: Watch::default(),
                answer,
                finished,
                reloads: Reloads::default(),
            })
        }

        /// Moves it to `rect`, in the window's pixels.
        pub fn place(&mut self, rect: egui::Rect) {
            if rect != self.placed {
                self.placed = rect;
                if let Err(e) = self.webview.set_bounds(bounds(rect)) {
                    tracing::warn!("cannot move the sign-in page: {e}");
                }
            }
        }

        /// Shows it or hides it, keeping the page as it is. Hidden, the keyboard is
        /// the manager's again.
        pub fn show(&mut self, visible: bool) {
            self.wanted = visible;
            self.show_or_hide();
        }

        fn show_or_hide(&mut self) {
            let visible = self.wanted && self.reloads.trouble().is_none();
            if visible == self.visible {
                return;
            }
            self.visible = visible;
            if let Err(e) = self.webview.set_visible(visible) {
                tracing::warn!("cannot show or hide the sign-in page: {e}");
            }
            if !visible && let Err(e) = self.webview.focus_parent() {
                tracing::warn!("cannot take the keyboard from the sign-in page: {e}");
            }
        }

        /// Follows the page: loads it again when it failed and that is due, and
        /// hides it until it has loaded. What to show in its place meanwhile.
        pub fn trouble(&mut self) -> Option<Trouble> {
            let now = Instant::now();
            let finished = self
                .finished
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(what) = finished {
                let url = self.webview.url().unwrap_or_default();
                // Google's and Apple's pages are left as they are.
                let what = if roblox_page(&url) {
                    what
                } else {
                    Loaded::Page
                };
                self.reloads.loaded(now, what);
                if let Loaded::Failed(failure) = what {
                    // Only the host: the rest can carry a sign-in code.
                    tracing::warn!(
                        ?failure,
                        host = crate::browser::host_of(&url),
                        reloads = self.reloads.done,
                        "sign-in page: a page did not load"
                    );
                }
            }
            if self.reloads.take_due(now) {
                self.load();
            }
            self.show_or_hide();
            self.reloads.trouble()
        }

        /// The person asked for the failed page again.
        pub fn load_again(&mut self) {
            self.reloads.again();
            self.load();
        }

        /// Asks for the page's address anew. Not a reload, which would send again
        /// what a form had sent.
        fn load(&mut self) {
            let url = self
                .webview
                .url()
                .ok()
                .filter(|url| roblox_page(url))
                .unwrap_or_else(|| LOGIN_URL.to_owned());
            if let Err(e) = self.webview.load_url(&url) {
                tracing::warn!("cannot load the sign-in page again: {e}");
            }
        }

        /// Forgets what was seen, after Roblox refused it: the page is watched and
        /// asked again.
        pub fn start_over(&mut self) {
            self.watch = Watch::default();
            *self.answer.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }

        /// Gets the page ready for another account: forgets this one's cookies
        /// here only (Roblox is not signed out, so a sign-in already handed to the
        /// service stays valid) and opens the sign-in page again.
        pub fn next_account(&mut self) {
            match self.webview.cookies() {
                Ok(cookies) => {
                    for cookie in cookies {
                        if let Err(e) = self.webview.delete_cookie(&cookie) {
                            tracing::warn!("cannot clear a sign-in page cookie: {e}");
                        }
                    }
                }
                Err(e) => tracing::warn!("cannot read the sign-in page's cookies: {e}"),
            }
            if let Err(e) = self.webview.clear_all_browsing_data() {
                tracing::warn!("cannot clear the sign-in page's data: {e}");
            }
            if let Err(e) = self.webview.load_url(LOGIN_URL) {
                tracing::warn!("cannot open the sign-in page again: {e}");
            }
            *self.finished.lock().unwrap_or_else(|e| e.into_inner()) = None;
            self.reloads = Reloads::default();
            self.start_over();
        }

        /// The sign-in cookies, once the page says Roblox counts it as signed in:
        /// every `.ROBLOSECURITY` value it has, most specific domain first.
        pub fn sign_in(&mut self) -> Option<Vec<Secret>> {
            let now = Instant::now();
            if now.duration_since(self.looked) < LOOK_EVERY {
                return None;
            }
            self.looked = now;
            let cookies = match self.webview.cookies_for_url(COOKIE_URL) {
                Ok(cookies) => cookies,
                Err(e) => {
                    tracing::warn!("cannot read the sign-in page's cookies: {e}");
                    return None;
                }
            };
            let values = sign_in_values(cookies.iter().map(|c| (c.domain(), c.name(), c.value())));
            let url = self.webview.url().unwrap_or_default();
            let answer = *self.answer.lock().unwrap_or_else(|e| e.into_inner());
            match self.watch.update(now, values, answer, signed_in_page(&url)) {
                Step::Wait => None,
                Step::Ask => {
                    if let Err(e) = self.webview.evaluate_script(ASK_SCRIPT) {
                        tracing::warn!("cannot ask the sign-in page whether it is signed in: {e}");
                    }
                    None
                }
                Step::Take(values) => {
                    tracing::info!(
                        cookies = values.len(),
                        answered = answer.is_some_and(|(status, _)| status == 200),
                        "Roblox sign-in found on the page"
                    );
                    Some(values.into_iter().map(Secret::new).collect())
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    pub struct Login;

    impl Login {
        pub fn open<W>(
            _window: &W,
            _rect: egui::Rect,
            _ctx: &egui::Context,
        ) -> Result<Self, String> {
            let _ = (LOGIN_URL, LOOK_EVERY, ASK_SCRIPT, Answer::default());
            Err("Roblox sign-in needs Windows".into())
        }

        pub fn place(&mut self, _rect: egui::Rect) {}

        pub fn show(&mut self, _visible: bool) {}

        pub fn trouble(&mut self) -> Option<Trouble> {
            let mut reloads = Reloads::default();
            if let Some(what) = loaded(0, roblox_page("")) {
                reloads.loaded(Instant::now(), what);
            }
            let _ = reloads.take_due(Instant::now());
            reloads.trouble()
        }

        pub fn load_again(&mut self) {
            Reloads::default().again();
        }

        pub fn start_over(&mut self) {}

        pub fn next_account(&mut self) {}

        pub fn sign_in(&mut self) -> Option<Vec<Secret>> {
            let _ = (COOKIE_URL, sign_in_values([]), signed_in_page(""));
            let _ = sign_in_popup("");
            let _ = Watch::default().update(Instant::now(), Vec::new(), None, false);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_roblox_sign_ins_are_taken_most_specific_first() {
        use nim_core::roblox::COOKIE_MARK;
        let general = format!("{COOKIE_MARK}general");
        let specific = format!("{COOKIE_MARK}specific");
        let values = sign_in_values([
            (Some(".roblox.com"), COOKIE_NAME, general.as_str()),
            (Some("www.roblox.com"), COOKIE_NAME, specific.as_str()),
            (Some("www.roblox.com"), "RBXEventTrackerV2", "CreateDate=1"),
            (Some("www.roblox.com"), COOKIE_NAME, "not a sign-in"),
            (None, COOKIE_NAME, general.as_str()),
        ]);
        assert_eq!(values, vec![specific, general]);
        assert!(sign_in_values([]).is_empty());
    }

    #[test]
    fn sign_in_popups() {
        assert!(sign_in_popup(
            "https://accounts.google.com/o/oauth2/v2/auth?x=1"
        ));
        assert!(sign_in_popup("https://appleid.apple.com/auth/authorize"));
        assert!(sign_in_popup("https://apis.roblox.com/oauth"));
        assert!(!sign_in_popup("https://accounts.google.com.evil.example/"));
        assert!(!sign_in_popup("https://en.help.roblox.com.evil/"));
        assert!(!sign_in_popup("http://accounts.google.com/"));
        assert!(!sign_in_popup("https://www.youtube.com/"));
    }

    #[test]
    fn signed_in_pages() {
        assert!(signed_in_page("https://www.roblox.com/home"));
        assert!(signed_in_page("https://www.roblox.com/"));
        assert!(!signed_in_page("https://www.roblox.com/login"));
        assert!(!signed_in_page("https://www.roblox.com/Login?returnUrl=x"));
        assert!(!signed_in_page("https://accounts.google.com/o/oauth2"));
        assert!(!signed_in_page("https://evilroblox.com/home"));
        assert!(!signed_in_page("http://www.roblox.com/home"));
    }

    #[test]
    fn what_a_finished_navigation_means() {
        assert_eq!(loaded(200, false), Some(Loaded::Page));
        assert_eq!(loaded(404, false), Some(Loaded::Page));
        assert_eq!(
            loaded(503, false),
            Some(Loaded::Failed(Failure::Server(503)))
        );
        assert_eq!(loaded(0, true), Some(Loaded::Failed(Failure::Unreachable)));
        // Stopped by the next navigation.
        assert_eq!(loaded(0, false), None);
        assert!(roblox_page("https://www.roblox.com/CreateAccount"));
        assert!(!roblox_page("https://accounts.google.com/"));
        assert!(!roblox_page("https://evilroblox.com/"));
    }

    #[test]
    fn a_failed_page_is_loaded_again_a_few_times_then_the_person_is_asked() {
        let failed = Loaded::Failed(Failure::Server(503));
        let mut now = Instant::now();
        let mut reloads = Reloads::default();
        assert_eq!(reloads.trouble(), None);
        for wait in RELOAD_AFTER {
            reloads.loaded(now, failed);
            assert!(!reloads.trouble().unwrap().given_up);
            assert!(!reloads.take_due(now));
            now += wait;
            assert!(reloads.take_due(now));
            // Once each.
            assert!(!reloads.take_due(now));
        }
        reloads.loaded(now, failed);
        assert!(reloads.trouble().unwrap().given_up);
        assert!(!reloads.take_due(now + Duration::from_secs(3600)));
        // Try again: the failure stays until the page loads, and a new failure is
        // retried by itself again.
        reloads.again();
        assert!(!reloads.trouble().unwrap().given_up);
        reloads.loaded(now, failed);
        assert!(reloads.take_due(now + RELOAD_AFTER[0]));
        // Loaded: all forgotten.
        reloads.loaded(now, Loaded::Page);
        assert_eq!(reloads.trouble(), None);
        assert_eq!(reloads.done, 0);
    }

    #[test]
    fn cookies_are_taken_only_after_the_page_says_signed_in() {
        let t0 = Instant::now();
        let mut watch = Watch::default();
        let first = vec!["a".to_string()];
        // A cookie on Google's page: wait.
        assert_eq!(watch.update(t0, first.clone(), None, false), Step::Wait);
        // On a Roblox page: ask.
        let t1 = t0 + Duration::from_millis(400);
        assert_eq!(watch.update(t1, first.clone(), None, true), Step::Ask);
        // Roblox replaced it before the answer came: the answer is about the old
        // one, so it is asked again.
        let second = vec!["b".to_string()];
        let t2 = t1 + Duration::from_millis(400);
        let early = Some((200, t1 + Duration::from_millis(100)));
        assert_eq!(watch.update(t2, second.clone(), early, true), Step::Ask);
        // An answer after the last ask and the last change: take it.
        let t3 = t2 + Duration::from_millis(400);
        let answer = Some((200, t2 + Duration::from_millis(50)));
        assert_eq!(
            watch.update(t3, second.clone(), answer, true),
            Step::Take(second.clone())
        );
        // Not signed in (401): keep waiting, and ask again when due.
        let mut watch = Watch::default();
        assert_eq!(watch.update(t0, first.clone(), None, true), Step::Ask);
        let refused = Some((401, t0 + Duration::from_millis(10)));
        assert_eq!(watch.update(t1, first.clone(), refused, true), Step::Wait);
        assert_eq!(
            watch.update(t0 + ASK_AGAIN_AFTER, first.clone(), refused, true),
            Step::Ask
        );
        // No answer at all: taken once settled on a Roblox page.
        let mut watch = Watch::default();
        assert_eq!(watch.update(t0, first.clone(), None, true), Step::Ask);
        assert_eq!(
            watch.update(t0 + SETTLED_AFTER, first.clone(), None, true),
            Step::Take(first.clone())
        );
        // Cookies gone (signed out): start over.
        assert_eq!(
            watch.update(t0 + SETTLED_AFTER, Vec::new(), None, true),
            Step::Wait
        );
        assert!(watch.since.is_none());
    }
}

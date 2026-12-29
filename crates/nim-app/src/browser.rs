//! A browser signed in to an instance's Roblox account, on the manager's desktop.
//!
//! The service makes a Roblox session of its own for it (`Request::BrowserSignIn`):
//! signing out there, or Roblox replacing that cookie, leaves the instance signed
//! in. The manager starts itself again with [`BROWSER_ARG`] and hands the cookie
//! over on that process's standard input, so the browser runs in its own window
//! and process (no graphics device of its own; WebView2 draws it). The browser is
//! InPrivate: the cookie is never written to disk, and closing the window (or
//! Ctrl+W) signs that session out.
//!
//! To join a server the browser stays hidden: Roblox's page for the server starts
//! Roblox by itself, and the browser goes once it has. Only when that takes too
//! long, or Roblox wants a sign-in, is the window shown, to finish by hand.

use nim_core::roblox::{RobloxUser, Secret};
use serde::{Deserialize, Serialize};

/// Starts the manager as a browser instead (reads a [`Start`] on stdin).
pub const BROWSER_ARG: &str = "--roblox-browser";

/// Where the browser opens.
const HOME_URL: &str = "https://www.roblox.com/home";

/// What the manager hands the browser process.
#[derive(Serialize, Deserialize)]
struct Start {
    cookie: Secret,
    user: RobloxUser,
    /// The page of a server to join, hidden, instead of Roblox's home page. Never
    /// logged: a private server's link has its code in it.
    #[serde(default)]
    page: Option<String>,
}

impl Start {
    /// The page the browser opens on: only ever one of Roblox's.
    fn first_page(&self) -> &str {
        self.page
            .as_deref()
            .filter(|page| allowed(page))
            .unwrap_or(HOME_URL)
    }
}

/// Whether a page may open in the browser: Roblox's own sites only, so the
/// session's cookie is only ever used where Roblox sent it.
fn allowed(url: &str) -> bool {
    if url == "about:blank" {
        return true;
    }
    if !url.starts_with("https://") {
        return false;
    }
    let host = host_of(url);
    ["roblox.com", "rbxcdn.com"]
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

/// The host `url` names, lower case, without user, port, path or query: what
/// is logged of a page that is not opened, whose query may carry a sign-in
/// code. Empty when there is none.
pub(crate) fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or("", |(_, rest)| rest);
    rest.split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .rsplit('@')
        .next()
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// "Page · account · NIM".
fn window_title(page: &str, account: &str) -> String {
    let page = page.trim();
    if page.is_empty() {
        format!("Roblox · {account} · NIM")
    } else {
        format!("{page} · {account} · NIM")
    }
}

/// Link schemes Roblox's pages open its apps with (Play, Studio).
const ROBLOX_APP_SCHEMES: [&str; 4] = [
    "roblox-player",
    "roblox",
    "roblox-studio",
    "roblox-studio-auth",
];

/// Whether a Roblox page (`origin`) may open `uri` in an app without the
/// browser asking: only Roblox's own app links, only from Roblox's sites.
fn opens_without_asking(origin: &str, uri: &str) -> bool {
    let Some((scheme, _)) = uri.split_once(':') else {
        return false;
    };
    let scheme = scheme.to_ascii_lowercase();
    ROBLOX_APP_SCHEMES.contains(&scheme.as_str()) && allowed(&format!("{origin}/"))
}

/// Whether an app link starts the player: that is what a server's page is
/// opened for.
fn starts_player(uri: &str) -> bool {
    uri.split_once(':').is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("roblox-player") || scheme.eq_ignore_ascii_case("roblox")
    })
}

/// Whether `url` is where Roblox asks to sign in, which takes a person.
fn asks_to_sign_in(url: &str) -> bool {
    let path = url
        .split_once("://")
        .and_then(|(_, rest)| rest.split_once('/'))
        .map_or("", |(_, path)| path);
    let path = path.split(['?', '#']).next().unwrap_or_default();
    // A language may come first ("/de/login").
    path.split('/')
        .take(2)
        .any(|part| part.eq_ignore_ascii_case("login") || part.eq_ignore_ascii_case("newlogin"))
}

/// What the browser joining a server tells the manager, a line on its standard
/// output: Roblox was started, or its window had to be shown.
const LAUNCHED: &str = "nim-launched";
const SHOWN: &str = "nim-shown";

/// What the manager says once the browser said `line`; `None`: it stopped first.
fn joined(line: Option<&str>) -> Result<Option<String>, String> {
    match line.map(str::trim) {
        Some(LAUNCHED) => Ok(None),
        Some(SHOWN) => Ok(Some(
            "Roblox didn't start by itself. Finish joining in the browser window that opened."
                .into(),
        )),
        _ => Err("the hidden browser stopped before Roblox started; the log says why".into()),
    }
}

/// Browser keys WebView2 has no tab for: Ctrl+W / Ctrl+F4 close the window (its
/// only tab), Alt+Home goes to Roblox's home page. Back, forward and reload
/// (Alt+← / Alt+→, the mouse's side buttons, F5, Ctrl+R) are WebView2's own.
/// Caught before the page sees them.
const SHORTCUTS_SCRIPT: &str = r"if (window.top === window) {
  window.addEventListener('keydown', e => {
    const k = (e.key || '').toLowerCase();
    let a = null;
    if (e.ctrlKey && !e.altKey && (k === 'w' || k === 'f4')) a = 'close';
    else if (e.altKey && !e.ctrlKey && !e.shiftKey && k === 'home') a = 'home';
    if (a) {
      e.preventDefault();
      e.stopImmediatePropagation();
      window.ipc.postMessage('nim-key:' + a);
    }
  }, true);
}";

/// Signs this browser's session out (Roblox's CSRF dance), then says so.
const LOGOUT_SCRIPT: &str = r"(async () => {
  let status = 0;
  try {
    const out = token => fetch('https://auth.roblox.com/v2/logout', {
      method: 'POST', credentials: 'include',
      headers: token ? { 'x-csrf-token': token } : {},
    });
    let r = await out(null);
    const token = r.headers.get('x-csrf-token');
    if (r.status === 403 && token) r = await out(token);
    status = r.status;
  } catch (e) {}
  window.ipc.postMessage('nim-logout:' + status);
})();";

#[cfg(windows)]
pub use imp::{open, run};

#[cfg(windows)]
mod imp {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX, ICoreWebView2_2, ICoreWebView2_18,
    };
    use webview2_com::{LaunchingExternalUriSchemeEventHandler, take_pwstr};
    use windows_core::PWSTR;
    use windows_core::{HSTRING, Interface};
    use winit::application::ApplicationHandler;
    use winit::dpi::LogicalSize;
    use winit::event::WindowEvent;
    use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
    use winit::platform::windows::{IconExtWindows, WindowAttributesExtWindows};
    use winit::window::{Icon, Window, WindowId};
    use wry::WebViewExtWindows;
    use wry::dpi::{PhysicalPosition, PhysicalSize};
    use wry::{NewWindowResponse, PageLoadEvent, Rect, WebContext, WebView, WebViewBuilder};

    use super::*;

    /// How long signing out may take when the window closes.
    const LOGOUT_WITHIN: Duration = Duration::from_secs(4);
    /// How long a server's page may take to start Roblox before its window is shown.
    const SHOW_AFTER: Duration = Duration::from_secs(20);
    /// How long the hidden browser stays signed in once Roblox was started: the
    /// player still has to use the sign-in ticket this session made for it, and
    /// may update itself before that.
    const KEEP_AFTER_LAUNCH: Duration = Duration::from_secs(120);
    /// How long the manager waits for the browser to say how joining went.
    const JOINED_WITHIN: Duration = Duration::from_secs(60);
    /// The most read from stdin.
    const MAX_START: u64 = 64 * 1024;

    /// Asks the service for a browser sign-in for `name` and opens the browser, on
    /// Roblox's home page. With `page`, a server's, it joins that server instead:
    /// hidden, and this returns once Roblox was started or the window had to be
    /// shown. Runs off the UI thread; the answer is a notice for the manager.
    pub fn open(name: String, page: Option<String>) -> Result<Option<String>, String> {
        let (cookie, user) = crate::service::browser_sign_in(name.clone())?;
        let joining = page.is_some();
        let program = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut child = Command::new(program)
            .arg(BROWSER_ARG)
            .stdin(Stdio::piped())
            .stdout(if joining {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot start the browser: {e}"))?;
        let start = Secret::new(
            serde_json::to_string(&Start { cookie, user, page }).map_err(|e| e.to_string())?,
        );
        let written = child
            .stdin
            .take()
            .ok_or_else(|| "the browser has no input".to_string())
            .and_then(|mut stdin| {
                stdin
                    .write_all(start.expose().as_bytes())
                    .map_err(|e| e.to_string())
            });
        if let Err(e) = written {
            let _ = child.kill();
            return Err(format!("cannot hand the sign-in to the browser: {e}"));
        }
        tracing::info!(instance = name, pid = child.id(), joining, "browser opened");
        let Some(output) = child.stdout.take() else {
            return Ok(None);
        };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let read = BufReader::new(output).read_line(&mut line);
            let _ = tx.send(read.is_ok_and(|n| n > 0).then_some(line));
        });
        match rx.recv_timeout(JOINED_WITHIN) {
            Ok(line) => joined(line.as_deref()),
            Err(_) => {
                let _ = child.kill();
                Err("the hidden browser did not answer".into())
            }
        }
    }

    /// The program's own icon (id 1, see build.rs) for a window: the size for `points` at
    /// this PC's scale. `None` leaves Windows' plain one.
    fn icon(points: u32, scale: f64) -> Option<Icon> {
        let size = PhysicalSize::from_logical::<_, f64>((points, points), scale);
        Icon::from_resource(1, Some(size))
            .inspect_err(|e| tracing::warn!("browser: no window icon: {e}"))
            .ok()
    }

    /// The browser process: reads its [`Start`] and runs the window until closed.
    pub fn run() {
        let mut input = String::new();
        if let Err(e) = std::io::stdin().take(MAX_START).read_to_string(&mut input) {
            tracing::error!("browser: cannot read its sign-in: {e}");
            return;
        }
        let input = Secret::new(input);
        // A byte-order mark, as some shells write one.
        let text = input.expose().trim_start_matches('\u{feff}');
        let start: Start = match serde_json::from_str(text) {
            Ok(start) => start,
            Err(e) => {
                tracing::error!(
                    "browser: unexpected sign-in: {}",
                    nim_core::privacy::json_error(&e)
                );
                return;
            }
        };
        drop(input);
        let event_loop = match EventLoop::<Wake>::with_user_event().build() {
            Ok(event_loop) => event_loop,
            Err(e) => {
                tracing::error!("browser: no event loop: {e}");
                return;
            }
        };
        event_loop.set_control_flow(ControlFlow::Wait);
        let mut app = App {
            proxy: event_loop.create_proxy(),
            joining: start.page.is_some(),
            show_at: None,
            leave_at: None,
            reported: false,
            owner: None,
            label: start.user.label(),
            start: Some(start),
            window: None,
            webview: None,
            context: None,
            closing: None,
            signed_out: Arc::default(),
        };
        if let Err(e) = event_loop.run_app(&mut app) {
            tracing::error!("browser: {e}");
        }
    }

    struct App {
        proxy: EventLoopProxy<Wake>,
        /// The account, for the window's title.
        label: String,
        start: Option<Start>,
        /// It was opened to join a server.
        joining: bool,
        /// When the hidden window is shown, unless Roblox was started by then.
        show_at: Option<Instant>,
        /// When it goes, once Roblox was started.
        leave_at: Option<Instant>,
        /// The manager was told how joining went.
        reported: bool,
        /// The file that names the browser whose sign-in the folder holds.
        owner: Option<PathBuf>,
        // Dropped before the window and the context.
        webview: Option<WebView>,
        context: Option<WebContext>,
        window: Option<Window>,
        /// When the window was closed and signing out began.
        closing: Option<Instant>,
        /// The status Roblox answered the sign-out with.
        signed_out: Arc<Mutex<Option<u16>>>,
    }

    impl App {
        fn open(&mut self, event_loop: &ActiveEventLoop, start: Start) -> Result<(), String> {
            let scale = event_loop
                .primary_monitor()
                .map_or(1.0, |monitor| monitor.scale_factor());
            let window = event_loop
                .create_window(
                    Window::default_attributes()
                        .with_title(window_title("", &start.user.label()))
                        .with_window_icon(icon(16, scale))
                        .with_taskbar_icon(icon(32, scale))
                        .with_inner_size(LogicalSize::new(1280.0, 860.0))
                        .with_visible(!self.joining),
                )
                .map_err(|e| e.to_string())?;
            // A folder per account: WebView2 shares one InPrivate profile between
            // the windows of one folder, and two accounts must not share cookies.
            let mut folder = nim_win::paths::user_data_dir()
                .map_err(|e| e.to_string())?
                .join("WebView2-browser")
                .join(start.user.id.to_string());
            if self.joining {
                // Its own, as a hidden browser that goes must not sign out one
                // the person has open.
                folder.push("join");
                let owner = folder.join("owner");
                std::fs::create_dir_all(&folder)
                    .and_then(|()| std::fs::write(&owner, std::process::id().to_string()))
                    .map_err(|e| format!("cannot prepare the browser's folder: {e}"))?;
                self.owner = Some(owner);
            }
            let mut context = WebContext::new(Some(folder));
            let signed_out = self.signed_out.clone();
            let proxy = self.proxy.clone();
            let titles = self.proxy.clone();
            let loads = self.proxy.clone();
            let webview = WebViewBuilder::new_with_web_context(&mut context)
                .with_url("about:blank")
                .with_incognito(true)
                .with_focused(!self.joining)
                .with_bounds(full(&window))
                .with_initialization_script(super::SHORTCUTS_SCRIPT)
                .with_document_title_changed_handler(move |title| {
                    let _ = titles.send_event(Wake::Title(title));
                })
                .with_on_page_load_handler(move |event, url| {
                    if matches!(event, PageLoadEvent::Finished) && asks_to_sign_in(&url) {
                        let _ = loads.send_event(Wake::NeedsPerson);
                    }
                })
                .with_navigation_handler(|url| {
                    let ok = allowed(&url);
                    if !ok {
                        tracing::info!(
                            "browser: not opening a page on {:?} (not Roblox)",
                            host_of(&url)
                        );
                    }
                    ok
                })
                .with_new_window_req_handler(|url, _| {
                    if allowed(&url) {
                        NewWindowResponse::Allow
                    } else {
                        tracing::info!("browser: pop-up to {:?} not opened", host_of(&url));
                        NewWindowResponse::Deny
                    }
                })
                .with_ipc_handler(move |request: wry::http::Request<String>| {
                    if let Some(status) = request
                        .body()
                        .strip_prefix("nim-logout:")
                        .and_then(|s| s.parse::<u16>().ok())
                    {
                        *signed_out.lock().unwrap_or_else(|e| e.into_inner()) = Some(status);
                        let _ = proxy.send_event(Wake::SignedOut);
                    } else if let Some(key) = request.body().strip_prefix("nim-key:") {
                        let wake = match key {
                            "close" => Wake::Close,
                            "home" => Wake::Home,
                            _ => return,
                        };
                        let _ = proxy.send_event(wake);
                    }
                })
                .build(&window)
                .map_err(|e| format!("cannot open the browser (WebView2): {e}"))?;
            set_session_cookie(&webview, &start.cookie)
                .map_err(|e| format!("cannot sign the browser in: {e}"))?;
            if let Err(e) = launch_roblox_without_asking(&webview, self.proxy.clone()) {
                // The browser still works; Roblox's links just ask first.
                tracing::warn!("browser: Roblox's app links will ask before opening: {e}");
            }
            webview
                .load_url(start.first_page())
                .map_err(|e| e.to_string())?;
            tracing::info!(joining = self.joining, "browser signed in");
            if self.joining {
                self.show_at = Some(Instant::now() + SHOW_AFTER);
            }
            self.webview = Some(webview);
            self.context = Some(context);
            self.window = Some(window);
            Ok(())
        }

        /// Tells the manager how joining went, once: it reads one line.
        fn report(&mut self, line: &str) {
            if self.joining && !self.reported {
                self.reported = true;
                let mut out = std::io::stdout();
                if let Err(e) = writeln!(out, "{line}").and_then(|()| out.flush()) {
                    tracing::warn!("browser: cannot tell the manager {line}: {e}");
                }
            }
        }

        /// Shows the hidden window: Roblox did not start by itself.
        fn show(&mut self, why: &str) {
            if self.show_at.take().is_none() {
                return;
            }
            tracing::info!("browser: shown to finish joining: {why}");
            if let Some(window) = &self.window {
                window.set_visible(true);
                window.focus_window();
            }
            self.report(SHOWN);
        }

        /// Roblox was started. A browser joining a server has done its work.
        fn launched(&mut self) {
            if !self.joining || self.leave_at.is_some() {
                return;
            }
            self.show_at = None;
            self.leave_at = Some(Instant::now() + KEEP_AFTER_LAUNCH);
            if let Some(window) = &self.window {
                window.set_visible(false);
            }
            self.report(LAUNCHED);
        }

        /// Whether the folder's sign-in is this browser's: another one joining
        /// with the same account since put its own there, and may need it yet.
        fn owns_sign_in(&self) -> bool {
            self.owner.as_ref().is_none_or(|owner| {
                std::fs::read_to_string(owner)
                    .is_ok_and(|id| id.trim() == std::process::id().to_string())
            })
        }

        /// Shows or closes the hidden browser when it is time to.
        fn check_joining(&mut self, event_loop: &ActiveEventLoop) {
            let now = Instant::now();
            if self.show_at.is_some_and(|at| now >= at) {
                self.show("it took too long");
            }
            if self.closing.is_none() {
                if self.leave_at.is_some_and(|at| now >= at) {
                    self.leave_at = None;
                    self.close(event_loop);
                } else if let Some(at) = self.show_at.or(self.leave_at) {
                    event_loop.set_control_flow(ControlFlow::WaitUntil(at));
                } else {
                    event_loop.set_control_flow(ControlFlow::Wait);
                }
            }
        }

        /// Signs the session out before the window goes, unless that already
        /// happened or takes too long.
        fn close(&mut self, event_loop: &ActiveEventLoop) {
            let Some(webview) = &self.webview else {
                event_loop.exit();
                return;
            };
            if self.closing.is_none() {
                if !self.owns_sign_in() {
                    tracing::info!("browser closed; a newer one uses its sign-in's folder");
                    event_loop.exit();
                    return;
                }
                if let Some(window) = &self.window {
                    window.set_visible(false);
                }
                match webview.evaluate_script(super::LOGOUT_SCRIPT) {
                    Ok(()) => self.closing = Some(Instant::now()),
                    Err(e) => {
                        tracing::warn!("browser: cannot sign out: {e}");
                        event_loop.exit();
                        return;
                    }
                }
            }
            self.check_closed(event_loop);
        }

        fn check_closed(&mut self, event_loop: &ActiveEventLoop) {
            let Some(began) = self.closing else {
                return;
            };
            let status = *self.signed_out.lock().unwrap_or_else(|e| e.into_inner());
            if status.is_some() || began.elapsed() >= LOGOUT_WITHIN {
                // Said once; the loop may run again before it ends.
                self.closing = None;
            }
            match status {
                Some(200) => {
                    tracing::info!("browser closed; its Roblox session is signed out");
                    event_loop.exit();
                }
                Some(status) => {
                    tracing::warn!(
                        status,
                        "browser closed; Roblox did not sign its session out (it expires \
                         by itself)"
                    );
                    event_loop.exit();
                }
                None if began.elapsed() >= LOGOUT_WITHIN => {
                    tracing::warn!(
                        "browser closed; signing its session out took too long (it expires \
                         by itself)"
                    );
                    event_loop.exit();
                }
                None => event_loop.set_control_flow(ControlFlow::WaitUntil(began + LOGOUT_WITHIN)),
            }
        }
    }

    /// Puts the session's cookie in the browser for `.roblox.com` and every
    /// Roblox site under it (www, auth, users…). Straight through WebView2: wry's
    /// `set_cookie` drops the leading dot, which makes it www-less `roblox.com`
    /// only.
    // Unsafe only for WebView2's COM calls.
    #[allow(unsafe_code)]
    fn set_session_cookie(webview: &WebView, cookie: &Secret) -> windows_core::Result<()> {
        let value = HSTRING::from(cookie.expose());
        // SAFETY: COM calls on the WebView2 objects of this (the UI) thread.
        unsafe {
            let manager = webview
                .webview()
                .cast::<ICoreWebView2_2>()?
                .CookieManager()?;
            let made = manager.CreateCookie(
                &HSTRING::from(nim_core::roblox::COOKIE_NAME),
                &value,
                &HSTRING::from(".roblox.com"),
                &HSTRING::from("/"),
            )?;
            made.SetIsHttpOnly(true)?;
            made.SetIsSecure(true)?;
            made.SetSameSite(COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX)?;
            manager.AddOrUpdateCookie(&made)?;
        }
        Ok(())
    }

    /// Opens Roblox's app links (the Play button's `roblox-player:`) from Roblox's
    /// pages straight away, without WebView2's "This site is trying to open"
    /// prompt: the prompt is cancelled and the link handed to Windows, as
    /// WebView2 documents for this. Other links still ask.
    #[allow(unsafe_code)]
    fn launch_roblox_without_asking(
        webview: &WebView,
        proxy: EventLoopProxy<Wake>,
    ) -> windows_core::Result<()> {
        let handler = LaunchingExternalUriSchemeEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let mut uri = PWSTR::null();
            let mut origin = PWSTR::null();
            // SAFETY: COM calls on the event's own arguments; the strings are
            // freed by `take_pwstr`.
            let (uri, origin) = unsafe {
                args.Uri(&mut uri)?;
                args.InitiatingOrigin(&mut origin)?;
                (take_pwstr(uri), take_pwstr(origin))
            };
            if !opens_without_asking(&origin, &uri) {
                return Ok(());
            }
            // SAFETY: as above.
            unsafe { args.SetCancel(true)? };
            let scheme = uri.split(':').next().unwrap_or_default().to_owned();
            // The link carries a one-time sign-in ticket: never logged.
            match std::process::Command::new("rundll32.exe")
                .arg("url.dll,FileProtocolHandler")
                .arg(&uri)
                .spawn()
            {
                Ok(_) => {
                    tracing::info!("browser: opened a {scheme}: link from {origin}");
                    if starts_player(&uri) {
                        let _ = proxy.send_event(Wake::Launched);
                    }
                }
                Err(e) => tracing::warn!("browser: cannot open a {scheme}: link: {e}"),
            }
            Ok(())
        }));
        let mut token = 0;
        // SAFETY: COM calls on this (the UI) thread's WebView2.
        unsafe {
            webview
                .webview()
                .cast::<ICoreWebView2_18>()?
                .add_LaunchingExternalUriScheme(&handler, &mut token)?;
        }
        Ok(())
    }

    /// What wakes the window's loop.
    enum Wake {
        /// The page's title changed.
        Title(String),
        /// Roblox's player was started.
        Launched,
        /// Roblox wants something only a person can do.
        NeedsPerson,
        /// Roblox answered the sign-out.
        SignedOut,
        /// Ctrl+W (or Ctrl+F4): close the window, as closing its only tab.
        Close,
        /// Alt+Home: Roblox's home page.
        Home,
    }

    /// The whole of the window's inside.
    fn full(window: &Window) -> Rect {
        let size = window.inner_size();
        Rect {
            position: PhysicalPosition::new(0, 0).into(),
            size: PhysicalSize::new(size.width.max(1), size.height.max(1)).into(),
        }
    }

    impl ApplicationHandler<Wake> for App {
        fn resumed(&mut self, event_loop: &ActiveEventLoop) {
            let Some(start) = self.start.take() else {
                return;
            };
            if let Err(e) = self.open(event_loop, start) {
                tracing::error!("browser: {e}");
                event_loop.exit();
            }
        }

        fn user_event(&mut self, event_loop: &ActiveEventLoop, wake: Wake) {
            match wake {
                Wake::Title(title) => {
                    if let Some(window) = &self.window {
                        window.set_title(&window_title(&title, &self.label));
                    }
                }
                Wake::Launched => self.launched(),
                Wake::NeedsPerson => self.show("Roblox asks to sign in"),
                Wake::SignedOut => self.check_closed(event_loop),
                Wake::Close => self.close(event_loop),
                Wake::Home => {
                    if let Some(webview) = &self.webview
                        && let Err(e) = webview.load_url(HOME_URL)
                    {
                        tracing::warn!("browser: cannot go home: {e}");
                    }
                }
            }
        }

        fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
            self.check_joining(event_loop);
            self.check_closed(event_loop);
        }

        fn window_event(
            &mut self,
            event_loop: &ActiveEventLoop,
            _id: WindowId,
            event: WindowEvent,
        ) {
            match event {
                WindowEvent::CloseRequested => self.close(event_loop),
                WindowEvent::Resized(_) => {
                    if let (Some(webview), Some(window)) = (&self.webview, &self.window)
                        && let Err(e) = webview.set_bounds(full(window))
                    {
                        tracing::warn!("browser: cannot resize: {e}");
                    }
                }
                WindowEvent::Focused(true) => {
                    if let Some(webview) = &self.webview {
                        let _ = webview.focus();
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(not(windows))]
pub fn open(_name: String, _page: Option<String>) -> Result<Option<String>, String> {
    let _ = (HOME_URL, LOGOUT_SCRIPT, allowed(""), window_title("", ""));
    let _ = (opens_without_asking("", ""), SHORTCUTS_SCRIPT);
    let _ = (starts_player(""), asks_to_sign_in(""), joined(None));
    Err("NIM runs on Windows only".into())
}

#[cfg(not(windows))]
pub fn run() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_host_of_a_page_is_logged() {
        assert_eq!(
            host_of("https://user:pw@Evil.example:8443/cb?code=secret#x"),
            "evil.example"
        );
        assert_eq!(host_of("http://example.com"), "example.com");
        assert_eq!(host_of("mailto:someone"), "");
    }

    #[test]
    fn only_roblox_pages_open() {
        assert!(allowed("https://www.roblox.com/home"));
        assert!(allowed("https://roblox.com/"));
        assert!(allowed("https://create.roblox.com/dashboard"));
        assert!(allowed("https://tr.rbxcdn.com/x.png"));
        assert!(allowed("about:blank"));
        assert!(!allowed("http://www.roblox.com/home"));
        assert!(!allowed("https://roblox.com.evil.example/"));
        assert!(!allowed("https://evilroblox.com/"));
        assert!(!allowed("https://www.roblox.com@evil.example/"));
        assert!(!allowed("https://evil.example/?u=https://www.roblox.com"));
    }

    #[test]
    fn the_browser_opens_on_a_server_or_at_home() {
        let start = |page: &str| {
            serde_json::from_str::<Start>(&format!(
                r#"{{"cookie":"c","user":{{"id":1,"name":"a","display_name":"a"}}{page}}}"#
            ))
            .unwrap()
        };
        let server = "https://www.roblox.com/share?code=1&type=Server";
        assert_eq!(start("").first_page(), HOME_URL);
        assert_eq!(
            start(&format!(r#","page":"{server}""#)).first_page(),
            server
        );
        assert_eq!(
            start(r#","page":"https://evil.example/""#).first_page(),
            HOME_URL
        );
    }

    #[test]
    fn joining_ends_with_the_player_not_with_studio() {
        assert!(starts_player("roblox-player:1+launchmode:play"));
        assert!(starts_player("Roblox://placeId=1"));
        assert!(!starts_player("roblox-studio:1"));
        assert!(!starts_player("roblox-player"));
    }

    #[test]
    fn a_sign_in_page_needs_a_person() {
        assert!(asks_to_sign_in("https://www.roblox.com/login?returnUrl=x"));
        assert!(asks_to_sign_in("https://www.roblox.com/de/Login"));
        assert!(asks_to_sign_in("https://www.roblox.com/NewLogin"));
        assert!(!asks_to_sign_in("https://www.roblox.com/games/1/login"));
        assert!(!asks_to_sign_in("https://www.roblox.com/share?code=login"));
        assert!(!asks_to_sign_in("about:blank"));
    }

    #[test]
    fn the_manager_says_how_joining_went() {
        assert_eq!(joined(Some("nim-launched\r\n")), Ok(None));
        assert!(joined(Some("nim-shown\n")).unwrap().is_some());
        assert!(joined(None).is_err());
    }

    #[test]
    fn only_roblox_app_links_from_roblox_skip_the_prompt() {
        let roblox = "https://www.roblox.com";
        assert!(opens_without_asking(
            roblox,
            "roblox-player:1+launchmode:play"
        ));
        assert!(opens_without_asking(roblox, "ROBLOX-PLAYER:1"));
        assert!(opens_without_asking(
            "https://create.roblox.com",
            "roblox-studio:1"
        ));
        assert!(opens_without_asking(roblox, "roblox://placeId=1"));
        assert!(!opens_without_asking(roblox, "mailto:someone@example.com"));
        assert!(!opens_without_asking(roblox, "ms-settings:privacy"));
        assert!(!opens_without_asking(
            "https://evil.example",
            "roblox-player:1"
        ));
        assert!(!opens_without_asking("", "roblox-player:1"));
        assert!(!opens_without_asking(roblox, "roblox-player"));
    }
}

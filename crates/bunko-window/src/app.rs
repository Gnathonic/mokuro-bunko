//! The window: tao + wry (WebKitGTK 4.1 on Linux, WebView2 on Windows, WKWebView on
//! macOS). What it may show is `bunko_window::policy`; where it keeps its size is
//! `bunko_window::state`.

use bunko_window::policy::{self, Ipc, Nav, Origin};
use bunko_window::state::{self, Paths, WindowState};
use bunko_window::{TITLE, exit};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::{Icon, Window, WindowBuilder};
use url::Url;
use wry::{NewWindowResponse, WebContext, WebViewBuilder};

enum UserEvent {
    /// A page the tray gave on standard input: becomes the window's home, comes to the
    /// front.
    Show(Url),
    /// A page of the home origin the pages asked for (a new-window request, the
    /// `window.open` stand-in).
    Navigate(String),
    /// The tray closed standard input (it quit): the window goes too.
    InputClosed,
    /// A page of the home origin asked for the system's folder dialog (the field's
    /// text, where it opens: `policy::dialog_start`).
    PickFolder(String),
    /// The folder dialog closed: the script that gives the page its answer
    /// (`policy::folder_answer`).
    FolderPicked(String),
    /// A page finished loading (debug builds: the test script runs).
    #[cfg(debug_assertions)]
    Loaded,
}

pub fn run(start: Url) -> i32 {
    // Fail fast, before any window, where there is no web view: the tray then uses the
    // browser. GTK first (tao would panic without a display).
    #[cfg(target_os = "linux")]
    if let Err(e) = gtk::init() {
        eprintln!("Error: no display for the window ({e})");
        return exit::NO_WEB_VIEW;
    }
    // Windows: the WebView2 runtime (GetAvailableCoreWebView2BrowserVersionString).
    match wry::webview_version() {
        Ok(v) => eprintln!(
            "mokuro-bunko-window {}: web view {v}",
            env!("CARGO_PKG_VERSION")
        ),
        Err(e) => {
            eprintln!("Error: no web view runtime ({e})");
            return exit::NO_WEB_VIEW;
        }
    }

    #[allow(unused_mut)]
    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    // macOS: a regular app while the window is open (a Dock icon, the menu bar with
    // Edit, so that copy and paste work in the page), although the bundle around it is
    // an agent (LSUIElement: the tray has no Dock icon).
    #[cfg(target_os = "macos")]
    let _menu = {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        event_loop.set_activation_policy(ActivationPolicy::Regular);
        mac_menu()
    };
    let proxy = event_loop.create_proxy();

    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(std::path::Path::to_path_buf))
        .unwrap_or_default();
    let paths = Paths::new(&exe_dir, &|n| std::env::var_os(n));
    let monitors: Vec<state::Rect> = event_loop
        .available_monitors()
        .map(|m| {
            let (p, s) = (m.position(), m.size());
            (p.x, p.y, s.width, s.height)
        })
        .collect();
    let saved = state::load(&paths.state).sanitized(&monitors);
    // Fit the monitor it opens on: the one its remembered position is on, else the
    // primary one (a 1024x768 screen has no room for the default size).
    let on = event_loop
        .available_monitors()
        .find(|m| {
            let (p, s) = (m.position(), m.size());
            saved.x.zip(saved.y).is_some_and(|(x, y)| {
                x >= p.x
                    && y >= p.y
                    && i64::from(x) < i64::from(p.x) + i64::from(s.width)
                    && i64::from(y) < i64::from(p.y) + i64::from(s.height)
            })
        })
        .or_else(|| event_loop.primary_monitor())
        .or_else(|| event_loop.available_monitors().next());
    // Windows: its work area (the task bar left out) and a standard frame, measured
    // again once the window exists; elsewhere the monitor's whole size with a margin.
    let (area, fit) = match &on {
        Some(m) => {
            let (p, s) = (m.position(), m.size());
            let whole = (p.x, p.y, s.width, s.height);
            #[cfg(windows)]
            let (area, fit) = match work_area(m) {
                Some(work) => (work, state::Fit::WINDOWS_WORK_AREA),
                None => (whole, state::Fit::MONITOR),
            };
            #[cfg(not(windows))]
            let (area, fit) = (whole, state::Fit::MONITOR);
            (Some(area), fit)
        }
        None => (None, state::Fit::MONITOR),
    };
    let scale = on.as_ref().map_or(1.0, |m| m.scale_factor());
    let saved = match area {
        Some(area) => {
            let fitted = saved.fitted(area, scale, fit);
            if cfg!(windows) {
                fitted.placed(area, scale, fit)
            } else {
                fitted
            }
        }
        None => saved,
    };

    let mut wb = WindowBuilder::new()
        .with_title(TITLE)
        .with_inner_size(LogicalSize::new(saved.width, saved.height))
        .with_min_inner_size(LogicalSize::new(state::MIN_SIZE.0, state::MIN_SIZE.1))
        .with_maximized(saved.maximized)
        .with_window_icon(icon());
    if let (Some(x), Some(y)) = (saved.x, saved.y) {
        wb = wb.with_position(PhysicalPosition::new(x, y));
    }
    let window = match wb.build(&event_loop) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("Error: the window could not be made ({e})");
            return exit::NO_WEB_VIEW;
        }
    };
    // Windows: fitted again with the frame it really has (a theme or a scale can make
    // it bigger than the standard one), before the page is in it.
    #[cfg(windows)]
    if let Some(area) = area
        && !saved.maximized
    {
        refit(&window, area, &saved);
    }

    let home = Rc::new(RefCell::new(Origin::of(&start)));
    let mut context = WebContext::new(Some(paths.web_data.clone()));
    let builder = WebViewBuilder::new_with_web_context(&mut context);
    // macOS: WKWebView has no data folder (the context's is ignored): a store of this
    // copy's own, named from that folder (macOS 14+; wry keeps the app's shared default
    // store on older systems).
    #[cfg(target_os = "macos")]
    let builder = {
        use wry::WebViewBuilderExtDarwin;
        builder.with_data_store_identifier(state::data_store_id(&paths.web_data))
    };
    let builder = builder
        .with_url(start.as_str())
        .with_initialization_script_for_main_only(include_str!("shim.js"), true)
        // Web inspector in debug builds only (wry's `devtools` feature is off: release
        // builds have none on any platform).
        .with_devtools(cfg!(debug_assertions))
        .with_clipboard(true)
        .with_navigation_handler({
            let home = home.clone();
            move |url| {
                // Decided before the match: a hand-over changes the home.
                let nav = policy::decide(&home.borrow(), &url);
                match nav {
                    Nav::Show => true,
                    Nav::Rehome(origin) => {
                        rehome(&home, origin);
                        true
                    }
                    Nav::Browser(url) => {
                        to_browser(&url);
                        false
                    }
                    Nav::Refuse => {
                        eprintln!("refused a page ({})", policy::for_log(&url));
                        false
                    }
                }
            }
        })
        // Every new-window request ends here: a page of the app opens in this window,
        // anything else in the browser. No second window, ever.
        .with_new_window_req_handler({
            let (home, proxy) = (home.clone(), proxy.clone());
            move |url, _features| {
                follow(&home, &proxy, &url);
                NewWindowResponse::Deny
            }
        })
        .with_ipc_handler({
            let (home, proxy) = (home.clone(), proxy.clone());
            move |req: wry::http::Request<String>| {
                // Only the app's own pages talk to the window.
                if policy::decide(&home.borrow(), &req.uri().to_string()) != Nav::Show {
                    return;
                }
                #[cfg(debug_assertions)]
                if let Some(text) = serde_json::from_str::<serde_json::Value>(req.body())
                    .ok()
                    .and_then(|v| v.get("log")?.as_str().map(str::to_string))
                {
                    eprintln!("page: {text}");
                    return;
                }
                match policy::ipc_request(&home.borrow(), &req.uri().to_string(), req.body()) {
                    Some(Ipc::Open(url)) => follow(&home, &proxy, &url),
                    Some(Ipc::PickFolder(start)) => {
                        let _ = proxy.send_event(UserEvent::PickFolder(start));
                    }
                    None => {}
                }
            }
        })
        // The pages offer no downloads; one of another site goes to the browser.
        .with_download_started_handler({
            let home = home.clone();
            move |url, _dest| {
                match policy::decide(&home.borrow(), &url) {
                    Nav::Browser(url) => to_browser(&url),
                    _ => eprintln!("cancelled a download ({})", policy::for_log(&url)),
                }
                false
            }
        });
    #[cfg(debug_assertions)]
    let builder = {
        let proxy = proxy.clone();
        builder.with_on_page_load_handler(move |event, _url| {
            if matches!(event, wry::PageLoadEvent::Finished) {
                let _ = proxy.send_event(UserEvent::Loaded);
            }
        })
    };
    #[cfg(target_os = "linux")]
    let built = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        match window.default_vbox() {
            Some(vbox) => builder.build_gtk(vbox),
            None => Err(wry::Error::MessageSender),
        }
    };
    #[cfg(not(target_os = "linux"))]
    let built = builder.build(&window);
    let webview = match built {
        Ok(w) => w,
        Err(e) => {
            eprintln!("Error: the web view could not start ({e})");
            return exit::NO_WEB_VIEW;
        }
    };
    eprintln!(
        "showing the app's page ({})",
        policy::for_log(start.as_str())
    );

    // Further pages from the tray; its end closes the window.
    {
        let proxy = proxy.clone();
        std::thread::spawn(move || {
            for line in std::io::stdin().lines() {
                let Ok(line) = line else { break };
                match policy::start_url(&line) {
                    Ok(url) => {
                        if proxy.send_event(UserEvent::Show(url)).is_err() {
                            return;
                        }
                    }
                    Err(e) => eprintln!("ignored a line on standard input ({e})"),
                }
            }
            let _ = proxy.send_event(UserEvent::InputClosed);
        });
    }

    #[cfg(debug_assertions)]
    let test_js =
        std::env::var_os("BUNKO_WINDOW_TEST_JS").and_then(|p| std::fs::read_to_string(p).ok());
    // The folder dialog open now (one at a time; Linux keeps GTK's dialog object here
    // until it answers).
    let mut picking = Picking::default();
    let mut last = snapshot(&window, &saved);
    let state_file = paths.state.clone();
    let finish = move |window: &Window, last: &WindowState| {
        let s = snapshot(window, last);
        if let Err(e) = state::save(&state_file, &s) {
            eprintln!("could not keep the window's size: {e}");
        }
    };
    event_loop.run(move |event, _target, control_flow| {
        *control_flow = ControlFlow::Wait;
        // The context outlives the web view (WebView2's environment, WebKit's data).
        let _ = &context;
        match event {
            Event::WindowEvent {
                event: WindowEvent::Resized(_) | WindowEvent::Moved(_),
                ..
            } => last = snapshot(&window, &last),
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => *control_flow = ControlFlow::ExitWithCode(exit::CLOSED),
            Event::UserEvent(UserEvent::InputClosed) => {
                eprintln!("the tray closed the window");
                *control_flow = ControlFlow::ExitWithCode(exit::CLOSED);
            }
            // Every way out (closed, the tray quit, macOS's Quit): keep the size.
            Event::LoopDestroyed => finish(&window, &last),
            Event::UserEvent(UserEvent::Show(url)) => {
                *home.borrow_mut() = Origin::of(&url);
                if let Err(e) = webview.load_url(url.as_str()) {
                    eprintln!("could not show the page: {e}");
                }
                window.set_visible(true);
                window.set_minimized(false);
                window.set_focus();
                eprintln!(
                    "showing another page of the app ({})",
                    policy::for_log(url.as_str())
                );
            }
            Event::UserEvent(UserEvent::PickFolder(start)) => {
                if picking.open {
                    eprintln!("ignored a second folder dialog");
                } else {
                    let start =
                        policy::dialog_start(&start, &home_dir(), &|p: &std::path::Path| {
                            p.is_dir()
                        });
                    picking.open = true;
                    pick_folder(&window, &start, &proxy, &mut picking);
                }
            }
            Event::UserEvent(UserEvent::FolderPicked(script)) => {
                picking = Picking::default();
                if let Err(e) = webview.evaluate_script(&script) {
                    eprintln!("could not give the page the folder: {e}");
                }
            }
            Event::UserEvent(UserEvent::Navigate(url)) => {
                if let Err(e) = webview.load_url(&url) {
                    eprintln!("could not show the page: {e}");
                }
            }
            #[cfg(debug_assertions)]
            Event::UserEvent(UserEvent::Loaded) => {
                if let Some(js) = &test_js {
                    let _ = webview.evaluate_script(js);
                }
            }
            _ => {}
        }
    })
}

/// The folder dialog open now.
#[derive(Default)]
struct Picking {
    open: bool,
    /// GTK's dialog lives as long as something holds it.
    #[cfg(target_os = "linux")]
    dialog: Option<gtk::FileChooserNative>,
}

/// The dialog's title: the field it fills is the library folder's, in the setup wizard
/// and in the admin panel alike.
const PICK_TITLE: &str = "Choose the library folder";

/// This user's home folder (where the dialog opens when the field names nothing).
fn home_dir() -> std::path::PathBuf {
    #[allow(deprecated)] // Fixed and no longer deprecated in Rust 1.86; MSRV is newer.
    std::env::home_dir().unwrap_or_else(|| std::path::PathBuf::from("/"))
}

/// Linux: GTK's own folder dialog (`FileChooserNative`: the desktop's portal where one
/// is set up, else GTK's dialog), modal over the window and answered on the main loop,
/// so the window keeps drawing. Its answer comes back as [`UserEvent::FolderPicked`].
#[cfg(target_os = "linux")]
fn pick_folder(
    window: &Window,
    start: &policy::DialogStart,
    proxy: &EventLoopProxy<UserEvent>,
    picking: &mut Picking,
) {
    use gtk::prelude::*;
    use tao::platform::unix::WindowExtUnix;
    let dialog = gtk::FileChooserNative::new(
        Some(PICK_TITLE),
        Some(window.gtk_window()),
        gtk::FileChooserAction::SelectFolder,
        Some("_Choose"),
        Some("_Cancel"),
    );
    dialog.set_modal(true);
    dialog.set_create_folders(true);
    // The named folder selected in its parent (Choose takes it at once), else the
    // folder to look in.
    if !(start.select && dialog.set_filename(&start.folder)) {
        dialog.set_current_folder(&start.folder);
    }
    let proxy = proxy.clone();
    dialog.connect_response(move |d, response| {
        let picked = if response == gtk::ResponseType::Accept {
            d.filename()
        } else {
            None
        };
        eprintln!(
            "the folder dialog closed ({})",
            if picked.is_some() {
                "a folder was chosen"
            } else {
                "cancelled"
            }
        );
        let _ = proxy.send_event(UserEvent::FolderPicked(policy::folder_answer(
            picked.as_deref(),
        )));
    });
    dialog.show();
    eprintln!("opened the folder dialog");
    picking.dialog = Some(dialog);
}

/// Windows and macOS: the system's folder dialog through rfd (IFileOpenDialog,
/// NSOpenPanel), modal over the window until it closes.
#[cfg(not(target_os = "linux"))]
fn pick_folder(
    window: &Window,
    start: &policy::DialogStart,
    proxy: &EventLoopProxy<UserEvent>,
    _picking: &mut Picking,
) {
    eprintln!("opened the folder dialog");
    let picked = rfd::FileDialog::new()
        .set_title(PICK_TITLE)
        .set_directory(&start.folder)
        .set_parent(window)
        .pick_folder();
    eprintln!(
        "the folder dialog closed ({})",
        if picked.is_some() {
            "a folder was chosen"
        } else {
            "cancelled"
        }
    );
    let _ = proxy.send_event(UserEvent::FolderPicked(policy::folder_answer(
        picked.as_deref(),
    )));
}

/// A new-window request or the pages' `window.open`: a page of the app replaces this
/// one (a hand-over to another control listener re-homes the window first), any other
/// address goes to the browser.
fn follow(home: &RefCell<Origin>, proxy: &EventLoopProxy<UserEvent>, url: &str) {
    let nav = policy::decide(&home.borrow(), url);
    match nav {
        Nav::Show if url.starts_with("http") => {
            let _ = proxy.send_event(UserEvent::Navigate(url.to_string()));
        }
        Nav::Show => {}
        Nav::Rehome(origin) => {
            rehome(home, origin);
            let _ = proxy.send_event(UserEvent::Navigate(url.to_string()));
        }
        Nav::Browser(url) => to_browser(&url),
        Nav::Refuse => eprintln!("refused a new window ({})", policy::for_log(url)),
    }
}

/// A page handed the window over to another control listener of this computer
/// (`policy::is_hand_over`): its origin is the home from now on; the old one's pages go
/// to the browser (the setup app that handed over exits: nothing reloads it).
fn rehome(home: &RefCell<Origin>, origin: Origin) {
    eprintln!(
        "the page handed the window over to another listener of this computer ({})",
        origin
    );
    *home.borrow_mut() = origin;
}

/// How many addresses went to the system browser so far.
static HANDED: AtomicUsize = AtomicUsize::new(0);

/// Open `url` (another site) in the system browser, as the tray's links do.
fn to_browser(url: &str) {
    let n = HANDED.fetch_add(1, Ordering::Relaxed) + 1;
    // Tests: never a real browser. BUNKO_WINDOW_BROWSER_LOG names a file that gets
    // the address (without its query) instead; only in debug builds.
    #[cfg(debug_assertions)]
    if let Some(file) = std::env::var_os("BUNKO_WINDOW_BROWSER_LOG") {
        use std::io::Write;
        let line = Url::parse(url)
            .map(|mut u| {
                u.set_query(None);
                u.set_fragment(None);
                u.to_string()
            })
            .unwrap_or_default();
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(file)
            .and_then(|mut f| writeln!(f, "{line}"));
        eprintln!(
            "handed {n} address(es) to the browser (stub): {}",
            policy::for_log(url)
        );
        return;
    }
    match open::that_detached(url) {
        Ok(()) => eprintln!(
            "handed {n} address(es) to the system browser: {}",
            policy::for_log(url)
        ),
        Err(e) => eprintln!(
            "could not open the browser for {}: {e}",
            policy::for_log(url)
        ),
    }
}

/// The monitor's work area (its task bar left out), physical pixels.
#[cfg(windows)]
fn work_area(m: &tao::monitor::MonitorHandle) -> Option<state::Rect> {
    use tao::platform::windows::MonitorHandleExtWindows;
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
    // SAFETY: MONITORINFO is plain data; all zeros is a valid value.
    let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    // SAFETY: a monitor handle the system gave tao, and `info` sized for the call.
    let ok = unsafe { GetMonitorInfoW(m.hmonitor() as HMONITOR, &mut info) };
    if ok == 0 {
        return None;
    }
    let r = info.rcWork;
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    (w > 0 && h > 0).then_some((r.left, r.top, w as u32, h as u32))
}

/// Fit `window` (made from `saved`) to `area` again with its measured frame: a smaller
/// inner size and a position inside the area when the standard frame was too small.
#[cfg(windows)]
fn refit(window: &Window, area: state::Rect, saved: &WindowState) {
    let scale = window.scale_factor();
    let (outer, inner) = (window.outer_size(), window.inner_size());
    let fit = state::Fit::measured(
        (outer.width, outer.height),
        (inner.width, inner.height),
        scale,
    );
    let pos = window.outer_position().ok();
    let now = WindowState {
        x: pos.map(|p| p.x),
        y: pos.map(|p| p.y),
        ..saved.clone()
    };
    let want = now.fitted(area, scale, fit);
    if (want.width, want.height) != (now.width, now.height) {
        window.set_inner_size(LogicalSize::new(want.width, want.height));
    }
    if let (Some(x), Some(y)) = (want.x, want.y)
        && (want.x, want.y) != (now.x, now.y)
    {
        window.set_outer_position(PhysicalPosition::new(x, y));
    }
}

/// The window's size and position now; while it is maximized or minimized, the last
/// normal size and position stay (so that it comes back from maximized at its size).
fn snapshot(window: &Window, last: &WindowState) -> WindowState {
    if window.is_maximized() || window.is_minimized() {
        return WindowState {
            maximized: window.is_maximized(),
            ..last.clone()
        };
    }
    let size: LogicalSize<f64> = window.inner_size().to_logical(window.scale_factor());
    let pos = window.outer_position().ok();
    WindowState {
        width: size.width,
        height: size.height,
        x: pos.map(|p| p.x),
        y: pos.map(|p| p.y),
        maximized: false,
    }
}

/// The app's icon for the window (and its taskbar entry); macOS takes the bundle's.
fn icon() -> Option<Icon> {
    let bytes: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../packaging/icons/png/mokuro-bunko-64.png"
    ));
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => buf
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|&[r, g, b]| [r, g, b, 255])
            .collect(),
        _ => return None,
    };
    Icon::from_rgba(rgba, info.width, info.height).ok()
}

/// macOS: the menu bar of a regular app. Its Edit items are what make the copy and
/// paste keys work in the page; Quit and Close close the window (Bunko keeps running
/// in the tray).
#[cfg(target_os = "macos")]
fn mac_menu() -> Option<muda::Menu> {
    use muda::{Menu, PredefinedMenuItem, Submenu};
    let menu = Menu::new();
    let app = Submenu::with_items(
        TITLE,
        true,
        &[
            &PredefinedMenuItem::hide(None),
            &PredefinedMenuItem::hide_others(None),
            &PredefinedMenuItem::show_all(None),
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::quit(Some("Close Mokuro Bunko's Window")),
        ],
    )
    .ok()?;
    let edit = Submenu::with_items(
        "Edit",
        true,
        &[
            &PredefinedMenuItem::undo(None),
            &PredefinedMenuItem::redo(None),
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::cut(None),
            &PredefinedMenuItem::copy(None),
            &PredefinedMenuItem::paste(None),
            &PredefinedMenuItem::select_all(None),
        ],
    )
    .ok()?;
    let win = Submenu::with_items(
        "Window",
        true,
        &[
            &PredefinedMenuItem::minimize(None),
            &PredefinedMenuItem::close_window(None),
        ],
    )
    .ok()?;
    menu.append_items(&[&app, &edit, &win]).ok()?;
    menu.init_for_nsapp();
    Some(menu)
}

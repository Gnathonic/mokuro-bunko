//! Windows and macOS: the tray icon and its menu are tray-icon + muda, driven by a tao
//! event loop on the main thread (macOS requires it).

use super::{App, Setup, Ui, UserEvent, id};
use crate::icons;
use crate::model::{IconState, MenuModel};
use anyhow::Context;
use std::sync::Arc;
use tao::event::{Event, StartCause};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

/// The menu items whose text or state changes.
struct Items {
    menu: Menu,
    status: Vec<MenuItem>,
    stats: Vec<MenuItem>,
    pause_after: MenuItem,
    pause_now: MenuItem,
    pause_hour: MenuItem,
    pause_tomorrow: MenuItem,
    resume: MenuItem,
    admin: MenuItem,
    library: MenuItem,
    /// The optional items, as built ("Open processor", "Set up…"): a change rebuilds.
    processor_up: bool,
    show_setup: bool,
    sign_in: bool,
    autostart: CheckMenuItem,
    quit: MenuItem,
}

fn build_menu(m: &MenuModel, autostart_on: bool) -> anyhow::Result<Items> {
    let menu = Menu::new();
    menu.append(&MenuItem::new(super::version_line(), false, None))?;
    let status: Vec<MenuItem> = m
        .status_lines
        .iter()
        .map(|l| MenuItem::new(l, false, None))
        .collect();
    for s in &status {
        menu.append(s)?;
    }
    let stats_menu = Submenu::new("Statistics", true);
    let stats: Vec<MenuItem> = m
        .stats_lines
        .iter()
        .map(|l| MenuItem::new(l, false, None))
        .collect();
    for s in &stats {
        stats_menu.append(s)?;
    }
    menu.append(&stats_menu)?;
    menu.append(&PredefinedMenuItem::separator())?;
    let item = |id: &str, text: &str, enabled: bool| MenuItem::with_id(id, text, enabled, None);
    let pause_after = item(
        id::PAUSE_AFTER,
        "Pause after this volume",
        m.can_pause_after,
    );
    let pause_now = item(id::PAUSE_NOW, "Pause now", m.can_pause_now);
    let pause_hour = item(id::PAUSE_HOUR, "Pause for 1 hour", m.can_pause_now);
    let pause_tomorrow = item(
        id::PAUSE_TOMORROW,
        "Pause until tomorrow 08:00",
        m.can_pause_now,
    );
    let resume = item(id::RESUME, "Resume", m.can_resume);
    menu.append_items(&[
        &pause_after,
        &pause_now,
        &pause_hour,
        &pause_tomorrow,
        &resume,
    ])?;
    menu.append(&PredefinedMenuItem::separator())?;
    let admin = item(id::ADMIN, m.admin_text(), m.admin_url.is_some());
    menu.append(&admin)?;
    if m.processor_up {
        menu.append(&item(id::PROCESSOR, "Open processor", true))?;
    }
    let library = item(id::LIBRARY, m.library_text(), m.library_url.is_some());
    menu.append(&library)?;
    if m.sign_in_url.is_some() {
        menu.append(&item(id::SIGN_IN, "Sign in again…", true))?;
    }
    if m.show_setup {
        menu.append(&item(id::SETUP, "Set up…", true))?;
    }
    menu.append(&PredefinedMenuItem::separator())?;
    let autostart =
        CheckMenuItem::with_id(id::AUTOSTART, "Start at login", true, autostart_on, None);
    let quit = item(id::QUIT, &m.quit_text, true);
    menu.append_items(&[&autostart, &quit])?;
    Ok(Items {
        menu,
        status,
        stats,
        pause_after,
        pause_now,
        pause_hour,
        pause_tomorrow,
        resume,
        admin,
        library,
        processor_up: m.processor_up,
        show_setup: m.show_setup,
        sign_in: m.sign_in_url.is_some(),
        autostart,
        quit,
    })
}

impl Items {
    /// Update in place; false when the number of lines changed (rebuild instead).
    fn apply(&self, m: &MenuModel, autostart_on: bool) -> bool {
        if self.status.len() != m.status_lines.len()
            || self.stats.len() != m.stats_lines.len()
            || self.processor_up != m.processor_up
            || self.show_setup != m.show_setup
            || self.sign_in != m.sign_in_url.is_some()
        {
            return false;
        }
        for (item, text) in self.status.iter().zip(&m.status_lines) {
            if item.text() != *text {
                item.set_text(text);
            }
        }
        for (item, text) in self.stats.iter().zip(&m.stats_lines) {
            if item.text() != *text {
                item.set_text(text);
            }
        }
        self.pause_after.set_enabled(m.can_pause_after);
        self.pause_now.set_enabled(m.can_pause_now);
        self.pause_hour.set_enabled(m.can_pause_now);
        self.pause_tomorrow.set_enabled(m.can_pause_now);
        self.resume.set_enabled(m.can_resume);
        self.admin.set_enabled(m.admin_url.is_some());
        if self.admin.text() != m.admin_text() {
            self.admin.set_text(m.admin_text());
        }
        self.library.set_enabled(m.library_url.is_some());
        if self.library.text() != m.library_text() {
            self.library.set_text(m.library_text());
        }
        if self.quit.text() != m.quit_text {
            self.quit.set_text(&m.quit_text);
        }
        if self.autostart.is_checked() != autostart_on {
            self.autostart.set_checked(autostart_on);
        }
        true
    }
}

fn icon(state: IconState) -> Option<Icon> {
    match icons::rgba(state) {
        Ok((rgba, w, h)) => Icon::from_rgba(rgba, w, h).ok(),
        Err(e) => {
            tracing::error!("tray icon {}: {e}", state.name());
            None
        }
    }
}

#[derive(Default)]
struct Native {
    tray: Option<TrayIcon>,
    items: Option<Items>,
    shown: Option<MenuModel>,
}

impl Ui for Native {
    fn show(&mut self, m: &MenuModel, autostart_on: bool) -> anyhow::Result<()> {
        let Some(tray) = &self.tray else {
            let items = build_menu(m, autostart_on)?;
            let mut builder = TrayIconBuilder::new()
                .with_menu(Box::new(items.menu.clone()))
                .with_tooltip(&m.tooltip)
                .with_menu_on_left_click(true);
            if let Some(i) = icon(m.icon) {
                builder = builder.with_icon(i);
            }
            self.tray = Some(builder.build().context("building the tray icon")?);
            self.items = Some(items);
            self.shown = Some(m.clone());
            return Ok(());
        };
        let in_place = self
            .items
            .as_ref()
            .is_some_and(|i| i.apply(m, autostart_on));
        if !in_place {
            let items = build_menu(m, autostart_on)?;
            tray.set_menu(Some(Box::new(items.menu.clone())));
            self.items = Some(items);
        }
        let old = self.shown.as_ref();
        if old.map(|o| o.icon) != Some(m.icon)
            && let Some(i) = icon(m.icon)
        {
            let _ = tray.set_icon(Some(i));
        }
        if old.map(|o| &o.tooltip) != Some(&m.tooltip) {
            let _ = tray.set_tooltip(Some(&m.tooltip));
        }
        self.shown = Some(m.clone());
        Ok(())
    }

    fn hide(&mut self) {
        if let Some(tray) = &self.tray {
            let _ = tray.set_visible(false);
        }
        self.tray = None;
    }
}

pub fn run(setup: Setup) -> anyhow::Result<()> {
    #[allow(unused_mut)]
    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        // A menu-bar agent: no Dock icon even when started outside the .app bundle.
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
    }
    let proxy = event_loop.create_proxy();
    {
        let p = proxy.clone();
        MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
            let _ = p.send_event(UserEvent::Menu(e.id.as_ref().to_string()));
        }));
    }
    let send: super::Sender = {
        let p = std::sync::Mutex::new(proxy);
        Arc::new(move |e| {
            let _ = p.lock().unwrap_or_else(|e| e.into_inner()).send_event(e);
        })
    };
    #[cfg(unix)]
    quit_on_signals(send.clone());
    #[cfg(windows)]
    let on_close = send.clone();
    let (mut app, lock) = App::start(setup, send);
    let mut ui = Native::default();
    event_loop.run(move |event, _, control_flow| {
        let _hold = &lock;
        *control_flow = ControlFlow::Wait;
        match event {
            // The tray must be created once the loop runs (macOS requirement).
            Event::NewEvents(StartCause::Init) => {
                if let Err(e) = app.refresh_or_fail(&mut ui) {
                    tracing::error!("could not create the tray icon: {e:#}");
                    *control_flow = ControlFlow::Exit;
                }
                // Its hidden windows exist now (tao's and the icon's).
                #[cfg(windows)]
                close_request::catch(on_close.clone());
            }
            Event::UserEvent(e) => {
                if app.on_event(&mut ui, e) {
                    if app.wants_restart() {
                        app.restart_process(&lock);
                    }
                    *control_flow = ControlFlow::Exit;
                }
            }
            // The loop ends without a Quit: the session ends (Windows: WM_ENDSESSION,
            // after which tao exits the process; macOS: the app is terminated). Stop
            // as on a signal; after a Quit this does nothing.
            Event::LoopDestroyed => app.quit_by_system(&mut ui),
            _ => {}
        }
    })
}

/// Windows: a request to close the tray (`taskkill /PID` without `/F`, an installer,
/// the Restart Manager: WM_CLOSE to each of its top-level windows) quits it as a
/// signal does elsewhere ([`id::QUIT_ON_SIGNAL`]: the instances stop, a cloud library
/// is not handed over). Left alone, WM_CLOSE destroys tao's hidden event window, and
/// the process lives on with a menu whose clicks reach nobody. The windows are
/// subclassed: WM_CLOSE is answered here, everything else goes on to their own
/// procedure.
#[cfg(windows)]
mod close_request {
    use super::{UserEvent, id};
    use std::sync::{Mutex, OnceLock};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, DefWindowProcW, EnumThreadWindows, GWLP_WNDPROC, SetWindowLongPtrW,
        WM_CLOSE, WNDPROC,
    };

    static SEND: OnceLock<crate::app::Sender> = OnceLock::new();
    /// Each subclassed window and its own procedure (as integers: `HWND` is a pointer).
    static OWN: Mutex<Vec<(isize, isize)>> = Mutex::new(Vec::new());

    /// Subclass every top-level window of this (the UI) thread.
    pub fn catch(send: crate::app::Sender) {
        if SEND.set(send).is_err() {
            return;
        }
        unsafe extern "system" fn each(hwnd: HWND, _: LPARAM) -> i32 {
            // SAFETY: a window of this thread; its old procedure is kept and called.
            let own =
                unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, on_message as *const () as isize) };
            if own != 0 {
                OWN.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((hwnd as isize, own));
            }
            1
        }
        // SAFETY: enumerates this thread's windows; the callback only subclasses them.
        unsafe {
            EnumThreadWindows(GetCurrentThreadId(), Some(each), 0);
        }
        let n = OWN.lock().unwrap_or_else(|e| e.into_inner()).len();
        tracing::debug!("a close request quits the tray ({n} windows)");
    }

    unsafe extern "system" fn on_message(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_CLOSE {
            tracing::info!("asked to close (WM_CLOSE): quitting");
            if let Some(send) = SEND.get() {
                send(UserEvent::Menu(id::QUIT_ON_SIGNAL.to_string()));
            }
            // Not destroyed: the loop ends once the quit is done.
            return 0;
        }
        let own = OWN
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(w, _)| *w == hwnd as isize)
            .map(|(_, p)| *p);
        match own {
            Some(p) => {
                // SAFETY: `p` is the window's own procedure, as SetWindowLongPtrW gave it.
                let own: WNDPROC = unsafe { std::mem::transmute::<isize, WNDPROC>(p) };
                unsafe { CallWindowProcW(own, hwnd, msg, wparam, lparam) }
            }
            None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }
}

/// SIGINT (Ctrl+C in the terminal it was started from) and SIGTERM quit as the menu's
/// Quit does: the instances this tray started stop cleanly instead of running on.
#[cfg(unix)]
fn quit_on_signals(send: super::Sender) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static HIT: AtomicBool = AtomicBool::new(false);
    extern "C" fn on_signal(_: libc::c_int) {
        // Only an atomic store: async-signal-safe.
        HIT.store(true, Ordering::SeqCst);
    }
    // SAFETY: installing a handler that only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
    }
    std::thread::spawn(move || {
        while !HIT.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        tracing::info!("signal: quitting");
        send(UserEvent::Menu(id::QUIT_ON_SIGNAL.to_string()));
    });
}

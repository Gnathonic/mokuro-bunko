//! The window's size and position, kept between runs in `window.json` beside the
//! tray's `tray.json` (`<config>/mokuro-bunko/`, or the portable zip's `data\`), and
//! the web view's own data folder (`<data>/mokuro-bunko/webview`, portable
//! `data\webview`). The same base folders as `bunko_tray::paths`.

use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The default size (logical pixels): the admin panel's four tabs and a settings form
/// side by side without scrolling sideways, on a 1366x768 laptop screen too.
pub const DEFAULT_SIZE: (f64, f64) = (1180.0, 760.0);
/// The smallest size the window can be made (and restored to).
pub const MIN_SIZE: (f64, f64) = (640.0, 480.0);
/// Larger than any screen: a saved size above it is not used.
const MAX_SIZE: f64 = 16384.0;

/// What `window.json` holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowState {
    /// Inner size in logical pixels.
    pub width: f64,
    pub height: f64,
    /// Outer position in physical pixels; none where the system does not say
    /// (Wayland places windows itself).
    #[serde(default)]
    pub x: Option<i32>,
    #[serde(default)]
    pub y: Option<i32>,
    #[serde(default)]
    pub maximized: bool,
}

impl Default for WindowState {
    fn default() -> Self {
        WindowState {
            width: DEFAULT_SIZE.0,
            height: DEFAULT_SIZE.1,
            x: None,
            y: None,
            maximized: false,
        }
    }
}

/// A monitor's rectangle in physical pixels: `(x, y, width, height)`.
pub type Rect = (i32, i32, u32, u32);

impl WindowState {
    /// The state to open with: a size within bounds (else the default), and the
    /// position only while enough of the window's top would be on one of `monitors`
    /// to grab it (a monitor that was unplugged since does not hide the window).
    pub fn sanitized(&self, monitors: &[Rect]) -> WindowState {
        let size_ok = |v: f64, min: f64| v.is_finite() && v >= min && v <= MAX_SIZE;
        let (width, height) = if size_ok(self.width, MIN_SIZE.0) && size_ok(self.height, MIN_SIZE.1)
        {
            (self.width, self.height)
        } else {
            DEFAULT_SIZE
        };
        let on_screen = |x: i32, y: i32| {
            // The title bar's middle, 100 px in and 10 px down from the corner.
            let (px, py) = (i64::from(x) + 100, i64::from(y) + 10);
            monitors.iter().any(|&(mx, my, mw, mh)| {
                let (mx, my) = (i64::from(mx), i64::from(my));
                px >= mx && px < mx + i64::from(mw) && py >= my && py < my + i64::from(mh)
            })
        };
        let (x, y) = match (self.x, self.y) {
            (Some(x), Some(y)) if on_screen(x, y) => (Some(x), Some(y)),
            _ => (None, None),
        };
        WindowState {
            width,
            height,
            x,
            y,
            maximized: self.maximized,
        }
    }
}

/// What is kept free around the window on its monitor, in logical pixels: its frame
/// and title bar, and a task bar or dock (tao gives a monitor's whole size, not the
/// part windows may use).
pub const SCREEN_MARGIN: (f64, f64) = (24.0, 80.0);

/// How a window is fitted to the area it opens in (logical pixels): `frame` is what its
/// frame and title bar add to the page's size (outer size less inner size), `spare`
/// the room kept free beyond the window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fit {
    pub frame: (f64, f64),
    pub spare: (f64, f64),
}

impl Fit {
    /// The area is the monitor's whole size (Linux, macOS: tao gives no work area):
    /// [`SCREEN_MARGIN`], half of it for the frame, half for a task bar or dock.
    pub const MONITOR: Fit = Fit {
        frame: (SCREEN_MARGIN.0 / 2.0, SCREEN_MARGIN.1 / 2.0),
        spare: (SCREEN_MARGIN.0 / 2.0, SCREEN_MARGIN.1 / 2.0),
    };

    /// Windows: the area is the monitor's work area (its task bar left out already),
    /// and the frame a standard one at 100 % until the window's own is measured: 8 px
    /// borders left, right and below (part of them the invisible resize border, part
    /// of the window's outer size all the same) and a 31 px title bar.
    pub const WINDOWS_WORK_AREA: Fit = Fit {
        frame: (16.0, 39.0),
        spare: (0.0, 0.0),
    };

    /// A measured frame (outer less inner size, physical pixels at `scale`) in the
    /// work area.
    pub fn measured(outer: (u32, u32), inner: (u32, u32), scale: f64) -> Fit {
        let scale = sane_scale(scale);
        let d = |o: u32, i: u32| f64::from(o.saturating_sub(i)) / scale;
        Fit {
            frame: (d(outer.0, inner.0), d(outer.1, inner.1)),
            spare: (0.0, 0.0),
        }
    }
}

fn sane_scale(scale: f64) -> f64 {
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

impl WindowState {
    /// The state made to fit `area` (physical pixels, at `scale`: the monitor it opens
    /// on, or its work area where the system says it) as `fit` says: the inner size no
    /// larger than the area less the frame and the spare room (never below
    /// [`MIN_SIZE`]), and a remembered position moved so the whole outer window is in
    /// the area.
    pub fn fitted(&self, area: Rect, scale: f64, fit: Fit) -> WindowState {
        let scale = sane_scale(scale);
        let (mx, my, mw, mh) = area;
        let room_w = (f64::from(mw) / scale - fit.frame.0 - fit.spare.0).max(MIN_SIZE.0);
        let room_h = (f64::from(mh) / scale - fit.frame.1 - fit.spare.1).max(MIN_SIZE.1);
        let width = self.width.min(room_w);
        let height = self.height.min(room_h);
        let (outer_w, outer_h) = outer_size(width, height, scale, fit);
        let clamp = |v: i32, start: i32, len: u32, size: i64| -> i32 {
            let lo = i64::from(start);
            let hi = (lo + i64::from(len) - size).max(lo);
            i64::from(v).clamp(lo, hi) as i32
        };
        WindowState {
            width,
            height,
            x: self.x.map(|x| clamp(x, mx, mw, outer_w)),
            y: self.y.map(|y| clamp(y, my, mh, outer_h)),
            maximized: self.maximized,
        }
    }

    /// A window with no remembered position placed in the middle of `area` (Windows: the
    /// system's own place for a new window is offset from the corner, which puts a
    /// window as tall as the work area partly under the task bar); a remembered
    /// position stays.
    pub fn placed(&self, area: Rect, scale: f64, fit: Fit) -> WindowState {
        if self.x.is_some() && self.y.is_some() {
            return self.clone();
        }
        let scale = sane_scale(scale);
        let (mx, my, mw, mh) = area;
        let (outer_w, outer_h) = outer_size(self.width, self.height, scale, fit);
        let mid = |start: i32, len: u32, size: i64| -> i32 {
            (i64::from(start) + ((i64::from(len) - size) / 2).max(0)) as i32
        };
        WindowState {
            x: Some(mid(mx, mw, outer_w)),
            y: Some(mid(my, mh, outer_h)),
            ..self.clone()
        }
    }
}

/// The outer window for an inner size (logical) at `scale`, in physical pixels.
fn outer_size(width: f64, height: f64, scale: f64, fit: Fit) -> (i64, i64) {
    (
        ((width + fit.frame.0) * scale).round() as i64,
        ((height + fit.frame.1) * scale).round() as i64,
    )
}

/// Read `window.json`; anything missing or unreadable is the default.
pub fn load(path: &Path) -> WindowState {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Write `window.json` (through a temporary file, so a crash never leaves half of it).
pub fn save(path: &Path, state: &WindowState) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(state)?)?;
    std::fs::rename(&tmp, path)
}

/// Where this copy keeps its files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// `window.json`.
    pub state: PathBuf,
    /// The web view's data folder (WebView2's user data folder on Windows: never beside
    /// the program, which may be read-only).
    pub web_data: PathBuf,
}

impl Paths {
    /// For the helper at `exe_dir`, with `var` reading the environment.
    pub fn new(exe_dir: &Path, var: &dyn Fn(&str) -> Option<OsString>) -> Paths {
        let path = |name: &str| var(name).filter(|v| !v.is_empty()).map(PathBuf::from);
        // The Windows portable zip: `PORTABLE.txt` beside the program, data in `data\`.
        if exe_dir.join("PORTABLE.txt").is_file() {
            let data = exe_dir.join("data");
            return Paths {
                state: data.join("window.json"),
                web_data: data.join("webview"),
            };
        }
        let home = path(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .unwrap_or_else(|| PathBuf::from("."));
        let (config, data) = if cfg!(windows) {
            let local = path("LOCALAPPDATA").unwrap_or_else(|| home.join("AppData").join("Local"));
            (local.clone(), local)
        } else {
            (
                path("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config")),
                path("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local").join("share")),
            )
        };
        Paths {
            state: config.join("mokuro-bunko").join("window.json"),
            web_data: data.join("mokuro-bunko").join("webview"),
        }
    }
}

/// The web view's data store for `web_data` where the platform names stores by an
/// identifier, not a folder (macOS 14+: WKWebView ignores a data folder): a UUID
/// (version 8, RFC 9562) made from the folder's path, so each copy of Bunko (another
/// data folder, a portable or test copy) has its own cookies and storage, and the same
/// copy finds its own again at every start. The path is canonical where it exists
/// (the folder, else its parent), so another spelling of it names the same store.
pub fn data_store_id(web_data: &Path) -> [u8; 16] {
    let canonical = std::fs::canonicalize(web_data)
        .ok()
        .or_else(|| {
            let parent = std::fs::canonicalize(web_data.parent()?).ok()?;
            Some(parent.join(web_data.file_name()?))
        })
        .unwrap_or_else(|| web_data.to_path_buf());
    let bytes = canonical.as_os_str().as_encoded_bytes();
    // FNV-1a, 64 bits, twice (two offsets): stable across Rust releases, unlike std's
    // hasher. Not a secret: it only keeps the copies' stores apart.
    let fnv = |seed: u64| {
        bytes.iter().fold(seed, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01B3)
        })
    };
    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&fnv(0xcbf2_9ce4_8422_2325).to_be_bytes());
    id[8..].copy_from_slice(&fnv(0x6c62_272e_07bb_0142).to_be_bytes());
    id[6] = (id[6] & 0x0F) | 0x80; // version 8
    id[8] = (id[8] & 0x3F) | 0x80; // variant RFC 9562
    id
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const SCREEN: Rect = (0, 0, 1920, 1080);

    #[test]
    fn a_saved_state_round_trips_and_a_bad_file_is_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("window.json");
        assert_eq!(load(&path), WindowState::default());
        let s = WindowState {
            width: 900.0,
            height: 700.0,
            x: Some(40),
            y: Some(-3),
            maximized: true,
        };
        save(&path, &s).unwrap();
        assert_eq!(load(&path), s);
        assert!(!path.with_extension("json.tmp").exists());
        std::fs::write(&path, b"{not json").unwrap();
        assert_eq!(load(&path), WindowState::default());
        // An older or hand-written file without a position.
        std::fs::write(&path, br#"{"width": 800, "height": 600}"#).unwrap();
        assert_eq!(
            load(&path),
            WindowState {
                width: 800.0,
                height: 600.0,
                ..WindowState::default()
            }
        );
    }

    #[test]
    fn sizes_out_of_bounds_are_the_default() {
        for (w, h) in [
            (100.0, 700.0),
            (900.0, 10.0),
            (f64::NAN, 700.0),
            (900.0, f64::INFINITY),
            (99999.0, 700.0),
        ] {
            let s = WindowState {
                width: w,
                height: h,
                ..WindowState::default()
            };
            let got = s.sanitized(&[SCREEN]);
            assert_eq!((got.width, got.height), DEFAULT_SIZE, "{w}x{h}");
        }
        let s = WindowState {
            width: MIN_SIZE.0,
            height: 900.0,
            ..WindowState::default()
        };
        assert_eq!(s.sanitized(&[SCREEN]).width, MIN_SIZE.0);
    }

    #[test]
    fn a_position_off_every_screen_is_dropped() {
        let at = |x, y| WindowState {
            x: Some(x),
            y: Some(y),
            ..WindowState::default()
        };
        let pos = |s: WindowState| (s.x, s.y);
        assert_eq!(
            pos(at(200, 100).sanitized(&[SCREEN])),
            (Some(200), Some(100))
        );
        // A second monitor to the left (negative coordinates), then unplugged.
        let left: Rect = (-1280, 0, 1280, 1024);
        assert_eq!(
            pos(at(-1000, 50).sanitized(&[SCREEN, left])),
            (Some(-1000), Some(50))
        );
        assert_eq!(pos(at(-1000, 50).sanitized(&[SCREEN])), (None, None));
        // Title bar above the top or past the right edge.
        assert_eq!(pos(at(200, -40).sanitized(&[SCREEN])), (None, None));
        assert_eq!(pos(at(1900, 100).sanitized(&[SCREEN])), (None, None));
        // No monitor list (the system gave none): no position.
        assert_eq!(pos(at(200, 100).sanitized(&[])), (None, None));
        // Half a position is none.
        let half = WindowState {
            x: Some(10),
            ..WindowState::default()
        };
        assert_eq!(pos(half.sanitized(&[SCREEN])), (None, None));
    }

    fn env(vars: &[(&str, &Path)]) -> HashMap<String, OsString> {
        vars.iter()
            .map(|(k, v)| (k.to_string(), v.as_os_str().to_owned()))
            .collect()
    }

    struct TrayEnv(HashMap<String, OsString>);
    impl bunko_tray::paths::Env for TrayEnv {
        fn var(&self, name: &str) -> Option<OsString> {
            self.0.get(name).cloned()
        }
    }

    /// `window.json` sits beside the tray's `tray.json`, the web view's data in the
    /// app's data folder, for an installed copy and for the portable zip.
    #[test]
    fn the_files_sit_beside_the_trays() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let exe_dir = dir.path().join("bin");
        std::fs::create_dir_all(&exe_dir).unwrap();
        let vars = env(&[
            ("HOME", &home),
            ("USERPROFILE", &home),
            ("XDG_CONFIG_HOME", &dir.path().join("cfg")),
            ("XDG_DATA_HOME", &dir.path().join("data")),
            ("LOCALAPPDATA", &dir.path().join("local")),
        ]);
        let get = |n: &str| vars.get(n).cloned();
        let tray = TrayEnv(vars.clone());
        for portable in [false, true] {
            if portable {
                std::fs::write(exe_dir.join("PORTABLE.txt"), b"").unwrap();
            }
            let p = Paths::new(&exe_dir, &get);
            let layout = bunko_tray::paths::Layout::detect(&exe_dir);
            assert_eq!(
                p.state,
                layout.tray_config(&tray).with_file_name("window.json"),
                "portable: {portable}"
            );
            let data = if portable {
                exe_dir.join("data")
            } else {
                bunko_tray::paths::data_base(&tray).join("mokuro-bunko")
            };
            assert_eq!(p.web_data, data.join("webview"), "portable: {portable}");
        }
    }

    #[test]
    fn without_xdg_variables_the_home_folder_is_used() {
        let home = PathBuf::from("/home/someone");
        let get =
            |n: &str| (n == "HOME" || n == "USERPROFILE").then(|| home.clone().into_os_string());
        let p = Paths::new(Path::new("/nonexistent/bin"), &get);
        if cfg!(windows) {
            assert!(p.state.starts_with(home.join("AppData").join("Local")));
        } else {
            assert_eq!(p.state, home.join(".config/mokuro-bunko/window.json"));
            assert_eq!(p.web_data, home.join(".local/share/mokuro-bunko/webview"));
        }
    }

    /// Each data folder has its own store, the same one at every start, whatever the
    /// spelling of its path.
    #[test]
    fn each_data_folder_has_its_own_store() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a").join("webview");
        let b = dir.path().join("b").join("webview");
        std::fs::create_dir_all(a.parent().unwrap()).unwrap();
        let id = data_store_id(&a);
        assert_eq!(id, data_store_id(&a));
        assert_ne!(id, data_store_id(&b));
        let other_spelling = dir.path().join("a").join(".").join("webview");
        assert_eq!(id, data_store_id(&other_spelling));
        std::fs::create_dir_all(&a).unwrap();
        assert_eq!(id, data_store_id(&a), "the same once the folder exists");
        assert_eq!(id[6] >> 4, 8, "UUID version 8");
        assert_eq!(id[8] >> 6, 0b10, "RFC variant");
    }

    /// A 1024x768 screen: the default 1180x760 window is made to fit, with room for the
    /// frame and a task bar; a big screen keeps it; a remembered position that would put
    /// part of the window off the monitor is moved onto it.
    #[test]
    fn the_window_fits_the_monitor_it_opens_on() {
        let d = WindowState::default();
        let small = d.fitted((0, 0, 1024, 768), 1.0, Fit::MONITOR);
        assert_eq!((small.width, small.height), (1000.0, 688.0));
        let big = d.fitted((0, 0, 1920, 1080), 1.0, Fit::MONITOR);
        assert_eq!((big.width, big.height), (1180.0, 760.0));
        // Scaled 1.5: 1920x1080 physical is 1280x720 logical.
        let scaled = d.fitted((0, 0, 1920, 1080), 1.5, Fit::MONITOR);
        assert_eq!((scaled.width, scaled.height), (1180.0, 640.0));
        // Never below the smallest size, even on a tiny screen.
        let tiny = d.fitted((0, 0, 600, 400), 1.0, Fit::MONITOR);
        assert_eq!((tiny.width, tiny.height), MIN_SIZE);
        // A position past the right and bottom edges comes back on; one on a second
        // monitor at negative coordinates stays there.
        let s = WindowState {
            x: Some(900),
            y: Some(700),
            ..d.clone()
        };
        let f = s.fitted((0, 0, 1024, 768), 1.0, Fit::MONITOR);
        // 1000 + 12 of frame wide, 688 + 40 high: what is left of 1024x768.
        assert_eq!((f.x, f.y), (Some(12), Some(40)));
        let s = WindowState {
            x: Some(-1900),
            y: Some(50),
            ..d.clone()
        };
        let f = s.fitted((-1920, 0, 1920, 1080), 1.0, Fit::MONITOR);
        assert_eq!((f.x, f.y), (Some(-1900), Some(50)));
        let s = WindowState {
            x: Some(-100),
            y: Some(-5),
            ..d
        };
        let f = s.fitted((0, 0, 1920, 1080), 1.0, Fit::MONITOR);
        assert_eq!((f.x, f.y), (Some(0), Some(0)));
    }

    /// The outer rectangle a fitted state gives, physical pixels.
    fn outer(s: &WindowState, scale: f64, fit: Fit) -> (i64, i64, i64, i64) {
        let (w, h) = outer_size(s.width, s.height, scale, fit);
        let (x, y) = (i64::from(s.x.unwrap()), i64::from(s.y.unwrap()));
        (x, y, x + w, y + h)
    }

    /// Windows on a 1024x768 screen with a 48 px task bar (the work area 1024x720): the
    /// whole window, frame and title bar counted, stays above the task bar, wherever it
    /// was remembered and where the system would have put a new one (8, 26).
    #[test]
    fn on_windows_the_window_stays_in_the_work_area() {
        let work = (0, 0, 1024, 720);
        let fit = Fit::WINDOWS_WORK_AREA;
        let d = WindowState::default();
        let f = d.fitted(work, 1.0, fit);
        assert_eq!((f.width, f.height), (1008.0, 681.0));
        // No remembered position: the middle of the work area, not the system's offset.
        let p = f.placed(work, 1.0, fit);
        assert_eq!(outer(&p, 1.0, fit), (0, 0, 1024, 720));
        // The positions the tester saw: moved back in.
        for (x, y) in [(8, 26), (8, 41), (500, 700)] {
            let s = WindowState {
                x: Some(x),
                y: Some(y),
                ..d.clone()
            };
            let (l, t, r, b) = outer(&s.fitted(work, 1.0, fit), 1.0, fit);
            assert!(
                l >= 0 && t >= 0 && r <= 1024 && b <= 720,
                "{x},{y}: {l},{t},{r},{b}"
            );
        }
        // A smaller remembered window keeps its place and size.
        let s = WindowState {
            width: 800.0,
            height: 500.0,
            x: Some(100),
            y: Some(50),
            maximized: false,
        };
        assert_eq!(s.fitted(work, 1.0, fit), s);
        assert_eq!(s.placed(work, 1.0, fit), s);
        let centred = WindowState {
            x: None,
            y: None,
            ..s.clone()
        }
        .placed(work, 1.0, fit);
        assert_eq!((centred.x, centred.y), (Some(104), Some(90)));
        // 150 %, a 1920x1080 screen with a 72 px task bar: 1280x672 logical of work area.
        let work = (0, 0, 1920, 1008);
        let f = d.fitted(work, 1.5, fit).placed(work, 1.5, fit);
        assert_eq!((f.width, f.height), (1180.0, 633.0));
        let (l, t, r, b) = outer(&f, 1.5, fit);
        assert!(
            l >= 0 && t >= 0 && r <= 1920 && b <= 1008,
            "{l},{t},{r},{b}"
        );
        // A work area that does not start at 0 (a task bar on top, a second monitor).
        let work = (-1920, 40, 1920, 1040);
        let s = WindowState {
            x: Some(-100),
            y: Some(0),
            ..d
        };
        let (l, t, r, b) = outer(&s.fitted(work, 1.0, fit), 1.0, fit);
        assert!(
            l >= -1920 && t >= 40 && r <= 0 && b <= 1080,
            "{l},{t},{r},{b}"
        );
    }

    /// The frame the window measures (outer less inner size) is what it fits with; a
    /// bigger frame than the standard one (a theme, a scale) leaves the page less room.
    #[test]
    fn a_measured_frame_is_counted() {
        let fit = Fit::measured((1024, 727), (1008, 688), 1.0);
        assert_eq!(fit.frame, (16.0, 39.0));
        let fit = Fit::measured((1556, 1102), (1530, 1044), 1.5);
        assert_eq!(fit.frame, (26.0 / 1.5, 58.0 / 1.5));
        // An inner size larger than the outer (never seen) counts as no frame.
        assert_eq!(Fit::measured((10, 10), (20, 20), 1.0).frame, (0.0, 0.0));
        let work = (0, 0, 1024, 720);
        let s = WindowState {
            x: Some(8),
            y: Some(26),
            ..WindowState::default()
        };
        let big = Fit::measured((1040, 760), (1000, 700), 1.0);
        let f = s.fitted(work, 1.0, big);
        assert_eq!((f.width, f.height), (984.0, 660.0));
        let (l, t, r, b) = outer(&f, 1.0, big);
        assert!(l >= 0 && t >= 0 && r <= 1024 && b <= 720, "{l},{t},{r},{b}");
    }
}

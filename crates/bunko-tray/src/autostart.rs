//! "Start at login": the tray's own autostart entry.
//!
//! * Linux: `$XDG_CONFIG_HOME/autostart/mokuro-bunko-tray.desktop` (XDG Autostart),
//!   `Exec=<mokuro-bunko> tray`.
//! * macOS: `~/Library/LaunchAgents/io.github.gnathonic.mokuro-bunko-tray.plist`
//!   (RunAtLoad; loaded at the next login), `<app>/Contents/MacOS/mokuro-bunko tray`.
//! * Windows: `Mokuro Bunko.lnk` in the Startup folder — the same shortcut
//!   `install.ps1 -Startup` creates — to the app `mokuro-bunko.exe` (no arguments).

use crate::paths::{self, Env};
use std::path::{Path, PathBuf};

pub const DESKTOP_NAME: &str = "mokuro-bunko-tray.desktop";
pub const LAUNCHD_LABEL: &str = "io.github.gnathonic.mokuro-bunko-tray";
pub const WINDOWS_LINK: &str = "Mokuro Bunko.lnk";

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct AutostartError(pub String);

/// The file whose presence means "starts at login".
pub fn entry_path(env: &dyn Env) -> Option<PathBuf> {
    if cfg!(windows) {
        env.path("APPDATA")
            .map(|a| crate::discover::startup_dir(&a).join(WINDOWS_LINK))
    } else if cfg!(target_os = "macos") {
        Some(
            paths::home(env)
                .join("Library/LaunchAgents")
                .join(format!("{LAUNCHD_LABEL}.plist")),
        )
    } else {
        Some(paths::config_base(env).join("autostart").join(DESKTOP_NAME))
    }
}

pub fn is_enabled(env: &dyn Env) -> bool {
    entry_path(env).is_some_and(|p| p.exists())
}

/// Whose the login item is: `None` when there is none, `Some(true)` when it starts
/// the program `exe` (as [`launch_command`] names it), `Some(false)` when it starts
/// another program (another copy of Bunko).
pub fn entry_is_for(env: &dyn Env, exe: &Path) -> Option<bool> {
    let path = entry_path(env)?;
    let bytes = std::fs::read(&path).ok()?;
    let dir = path.parent().map(|d| d.to_string_lossy().into_owned());
    Some(entry_names_at(
        &bytes,
        dir.as_deref(),
        &launch_command(exe).0,
    ))
}

/// The tray's "Start at login" for a login item that is `whose` ([`entry_is_for`]):
/// `(ticked, a click writes this program's item)`. Ticked only for this program's own
/// item (as the setup's Done page shows it); with another copy's item it is unticked,
/// and a click writes this program's in its place: a deliberate tick, never a silent
/// removal of the other copy's.
pub fn menu_state(whose: Option<bool>) -> (bool, bool) {
    match whose {
        Some(true) => (true, false),
        None | Some(false) => (false, true),
    }
}

/// The login item `entry` (a `.desktop` file, a launchd plist or a Windows shortcut)
/// starts the program `prog` ([`entry_names_at`], not knowing where the entry lies).
pub fn entry_names(entry: &[u8], prog: &Path) -> bool {
    entry_names_at(entry, None, prog)
}

/// [`entry_names`] for an entry in the folder `dir`: a shortcut's relative path is
/// relative to the shortcut's own folder.
pub fn entry_names_at(entry: &[u8], dir: Option<&str>, prog: &Path) -> bool {
    let prog_text = prog.to_string_lossy();
    let text = String::from_utf8_lossy(entry);
    // A .desktop entry: Exec's first word.
    let exec = desktop_exec_quote(&prog_text);
    if text.lines().any(|l| {
        l.strip_prefix("Exec=")
            .is_some_and(|v| v == exec || v.starts_with(&format!("{exec} ")))
    }) {
        return true;
    }
    // A launchd plist: the program is the first of ProgramArguments.
    if text.contains(&format!("<string>{}</string>", xml(&prog_text))) {
        return true;
    }
    // A Windows shortcut: the targets it names, read as [MS-SHLLINK] lays them out.
    let Some(link) = ShellLink::parse(entry) else {
        return false;
    };
    let Some(want) = windows_path_key(&prog_text) else {
        return false;
    };
    link.targets(dir)
        .iter()
        .any(|t| windows_path_key(t).as_ref() == Some(&want))
}

/// What a Windows shortcut (`.lnk`, [MS-SHLLINK]) says about its target. Bunko's own
/// shortcut (written by `mslnk`, by 0.7 as now) holds no full path: only the working
/// folder and `./mokuro-bunko.exe` relative to it. Shortcuts made by Explorer or
/// `WScript.Shell` (`install.ps1`) also keep the full path in their LinkInfo.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ShellLink {
    pub name: Option<String>,
    pub relative_path: Option<String>,
    pub working_dir: Option<String>,
    pub arguments: Option<String>,
    /// LinkInfo's local base path with its common path suffix, when it has one.
    pub local_path: Option<String>,
}

impl ShellLink {
    const HEADER_SIZE: usize = 0x4c;
    const CLSID: [u8; 16] = [
        0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x46,
    ];

    /// Reads a shortcut; `None` when `b` is not one (or is cut short).
    pub fn parse(b: &[u8]) -> Option<ShellLink> {
        let u16_at = |at: usize| -> Option<usize> {
            Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?) as usize)
        };
        let u32_at = |at: usize| -> Option<usize> {
            Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize)
        };
        if u32_at(0)? != Self::HEADER_SIZE || b.get(4..20)? != Self::CLSID {
            return None;
        }
        let flags = u32_at(0x14)?;
        let has = |bit: usize| flags & bit != 0;
        let unicode = has(0x80);
        let mut at = Self::HEADER_SIZE;
        // LinkTargetIDList: its size, then the list (not read: the paths below say it).
        if has(0x01) {
            at = at.checked_add(2 + u16_at(at)?)?;
        }
        let mut link = ShellLink::default();
        // LinkInfo: its size counts itself.
        if has(0x02) {
            let size = u32_at(at)?;
            let info = b.get(at..at.checked_add(size)?)?;
            link.local_path = link_info_local_path(info);
            at += size;
        }
        // StringData: NAME, RELATIVE_PATH, WORKING_DIR, COMMAND_LINE_ARGUMENTS,
        // ICON_LOCATION, each when its flag says so: a count of characters, then them.
        let mut string = |bit: usize| -> Option<Option<String>> {
            if !has(bit) {
                return Some(None);
            }
            let count = u16_at(at)?;
            at += 2;
            let text = if unicode {
                let bytes = b.get(at..at.checked_add(count * 2)?)?;
                at += count * 2;
                let units: Vec<u16> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect();
                String::from_utf16_lossy(&units)
            } else {
                let bytes = b.get(at..at.checked_add(count)?)?;
                at += count;
                decode_ansi(bytes)
            };
            Some(Some(text))
        };
        link.name = string(0x04)?;
        link.relative_path = string(0x08)?;
        link.working_dir = string(0x10)?;
        link.arguments = string(0x20)?;
        Some(link)
    }

    /// The full paths this shortcut may start, it lying in the folder `dir` (when
    /// known): the relative path read from `dir` ([MS-SHLLINK]: relative to the
    /// shortcut's own folder), or itself when it is a full path; `mslnk`'s shape
    /// (`./<name>`, the program's folder as the working folder: what Bunko writes) read
    /// from the working folder; and LinkInfo's path.
    pub fn targets(&self, dir: Option<&str>) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(rel) = &self.relative_path {
            if is_windows_absolute(rel) {
                out.push(rel.clone());
            } else {
                let mslnk = rel
                    .strip_prefix("./")
                    .or_else(|| rel.strip_prefix(".\\"))
                    .is_some_and(|name| !name.is_empty() && !name.contains(['\\', '/']));
                if mslnk {
                    out.extend(
                        self.working_dir
                            .as_deref()
                            .and_then(|d| windows_join(d, rel)),
                    );
                }
                out.extend(dir.and_then(|d| windows_join(d, rel)));
            }
        }
        out.extend(self.local_path.clone());
        out
    }
}

/// A shortcut's ANSI text: in the system's ANSI code page on Windows (a user folder
/// with an accented or Japanese name is not UTF-8 there); elsewhere, where no such
/// shortcut is made, as UTF-8 with replacements.
fn decode_ansi(bytes: &[u8]) -> String {
    #[cfg(windows)]
    if let Some(s) = windows_ansi(bytes) {
        return s;
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// `bytes` in the system's ANSI code page (`MultiByteToWideChar(CP_ACP)`).
#[cfg(windows)]
fn windows_ansi(bytes: &[u8]) -> Option<String> {
    use windows_sys::Win32::Globalization::{CP_ACP, MultiByteToWideChar};
    if bytes.is_empty() {
        return Some(String::new());
    }
    let len = i32::try_from(bytes.len()).ok()?;
    // SAFETY: `bytes` is `len` bytes long; a null output with 0 asks for the length.
    let n = unsafe { MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0) };
    let mut wide = vec![0u16; usize::try_from(n).ok().filter(|&n| n > 0)?];
    // SAFETY: `wide` holds the `n` units the first call asked for.
    let m = unsafe { MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), n) };
    wide.truncate(usize::try_from(m).ok().filter(|&m| m > 0)?);
    Some(String::from_utf16_lossy(&wide))
}

/// LinkInfo's local base path joined with its common path suffix (Unicode when the
/// header carries the Unicode offsets, else ANSI in the system's code page).
fn link_info_local_path(info: &[u8]) -> Option<String> {
    let u32_at = |at: usize| -> Option<usize> {
        Some(u32::from_le_bytes(info.get(at..at + 4)?.try_into().ok()?) as usize)
    };
    let header = u32_at(4)?;
    let flags = u32_at(8)?;
    if flags & 0x01 == 0 {
        return None;
    }
    let ansi = |off: usize| -> Option<String> {
        let rest = info.get(off..)?;
        let end = rest.iter().position(|&c| c == 0)?;
        Some(decode_ansi(&rest[..end]))
    };
    let wide = |off: usize| -> Option<String> {
        let rest = info.get(off..)?;
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .take_while(|&u| u != 0)
            .collect();
        Some(String::from_utf16_lossy(&units))
    };
    if header >= 0x24
        && let (Some(base), Some(suffix)) = (wide(u32_at(0x1c)?), wide(u32_at(0x20)?))
    {
        return Some(join_base_suffix(&base, &suffix));
    }
    let base = ansi(u32_at(0x10)?)?;
    let suffix = ansi(u32_at(0x18)?).unwrap_or_default();
    Some(join_base_suffix(&base, &suffix))
}

fn join_base_suffix(base: &str, suffix: &str) -> String {
    if suffix.is_empty() || base.ends_with(['\\', '/']) {
        format!("{base}{suffix}")
    } else {
        format!("{base}\\{suffix}")
    }
}

fn is_windows_absolute(p: &str) -> bool {
    let b = p.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/'))
        || p.starts_with("\\\\")
        || p.starts_with("//")
}

/// `rel` resolved against the folder `base` as Windows does: a full path stays, one
/// rooted without a drive (`\x`) is on `base`'s drive, a drive-relative one (`C:x`) is
/// not resolved (None), anything else is joined.
fn windows_join(base: &str, rel: &str) -> Option<String> {
    if is_windows_absolute(rel) {
        return Some(rel.to_string());
    }
    let r = rel.as_bytes();
    if r.len() >= 2 && r[0].is_ascii_alphabetic() && r[1] == b':' {
        return None;
    }
    if rel.starts_with(['\\', '/']) {
        let b = base.as_bytes();
        let drive =
            (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':').then(|| &base[..2])?;
        return Some(format!("{drive}{rel}"));
    }
    Some(format!("{}\\{rel}", base.trim_end_matches(['\\', '/'])))
}

/// A full Windows path as one key to compare: either slash, any case, `.` and `..`
/// worked out, no `\\?\` prefix, no trailing slash. None: not a full path (a drive or
/// a UNC share), or one whose `..` climbs above its drive or share.
fn windows_path_key(p: &str) -> Option<String> {
    let p = p.strip_prefix(r"\\?\").unwrap_or(p);
    if !is_windows_absolute(p) {
        return None;
    }
    let unc = p.starts_with("\\\\") || p.starts_with("//");
    // What `..` never leaves: the drive, or the UNC server and its share.
    let root = if unc { 2 } else { 1 };
    let mut parts: Vec<String> = Vec::new();
    for part in p.split(['\\', '/']) {
        match part {
            "" | "." => {}
            ".." if parts.len() <= root => return None,
            ".." => {
                parts.pop();
            }
            _ => parts.push(part.to_lowercase()),
        }
    }
    let joined = parts.join("\\");
    Some(if unc { format!("\\\\{joined}") } else { joined })
}

/// What a login item runs to start the tray of the program `exe`: `(program, args)`.
/// Linux and macOS: `<exe> tray`. Windows: the app `mokuro-bunko.exe` with no arguments
/// (no console window): `exe` itself, or the one next to the console build
/// `mokuro-bunko-cli.exe`.
pub fn launch_command(exe: &Path) -> (PathBuf, Vec<String>) {
    if cfg!(windows) {
        let name = exe
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if name == "mokuro-bunko.exe" {
            return (exe.to_path_buf(), Vec::new());
        }
        let app = exe.with_file_name("mokuro-bunko.exe");
        if name == "mokuro-bunko-cli.exe" && app.is_file() {
            return (app, Vec::new());
        }
    }
    (exe.to_path_buf(), vec!["tray".into()])
}

/// Turn the entry on (starting the tray of the program `exe`) or off.
pub fn set(env: &dyn Env, exe: &Path, enabled: bool) -> Result<(), AutostartError> {
    let path = entry_path(env).ok_or_else(|| AutostartError("no APPDATA folder".into()))?;
    if !enabled {
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(AutostartError(format!(
                "could not remove {}: {e}",
                path.display()
            ))),
        };
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| AutostartError(format!("could not create {}: {e}", dir.display())))?;
    }
    write_entry(&path, exe)
}

#[cfg(windows)]
fn write_entry(path: &Path, exe: &Path) -> Result<(), AutostartError> {
    let (exe, args) = launch_command(exe);
    let exe = exe.as_path();
    let mut link = mslnk::ShellLink::new(exe).map_err(|e| {
        AutostartError(format!(
            "could not make a shortcut to {}: {e}",
            exe.display()
        ))
    })?;
    if let Some(dir) = exe.parent() {
        link.set_working_dir(Some(dir.to_string_lossy().into_owned()));
    }
    link.set_name(Some("Mokuro Bunko".into()));
    if !args.is_empty() {
        link.set_arguments(Some(args.join(" ")));
    }
    link.create_lnk(path)
        .map_err(|e| AutostartError(format!("could not write {}: {e}", path.display())))
}

#[cfg(not(windows))]
fn write_entry(path: &Path, exe: &Path) -> Result<(), AutostartError> {
    let text = if cfg!(target_os = "macos") {
        launchd_plist(exe)
    } else {
        desktop_entry(exe, true)
    };
    std::fs::write(path, text)
        .map_err(|e| AutostartError(format!("could not write {}: {e}", path.display())))
}

/// A freedesktop `.desktop` entry that starts the tray of the program `exe`
/// (`autostart`: the autostart variant).
pub fn desktop_entry(exe: &Path, autostart: bool) -> String {
    let (exe, args) = launch_command(exe);
    let mut exec = desktop_exec_quote(&exe.to_string_lossy());
    for a in &args {
        exec.push(' ');
        exec.push_str(&desktop_exec_quote(a));
    }
    let mut text = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Mokuro Bunko\n\
         GenericName=Manga library tray\n\
         Comment=Status, pause and settings of the mokuro-bunko library and OCR processor\n\
         Exec={exec}\n\
         Icon=mokuro-bunko\n\
         Terminal=false\n\
         Categories=Utility;\n\
         StartupNotify=false\n"
    );
    if autostart {
        text.push_str("X-GNOME-Autostart-enabled=true\nX-KDE-autostart-after=panel\n");
    }
    text
}

/// The Exec key's quoting rules (Desktop Entry Specification, "The Exec key").
fn desktop_exec_quote(arg: &str) -> String {
    let needs = arg
        .chars()
        .any(|c| c.is_whitespace() || "\"'\\><~|&;$*?#()`".contains(c));
    let escaped = arg.replace('%', "%%");
    if !needs {
        return escaped;
    }
    let mut out = String::from("\"");
    for c in escaped.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn launchd_plist(exe: &Path) -> String {
    let (exe, args) = launch_command(exe);
    let args: String = args
        .iter()
        .map(|a| format!("    <string>{}</string>\n", xml(a)))
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \x20 <key>Label</key>\n\
         \x20 <string>{LAUNCHD_LABEL}</string>\n\
         \x20 <key>ProgramArguments</key>\n\
         \x20 <array>\n\
         \x20   <string>{}</string>\n\
         {args}\
         \x20 </array>\n\
         \x20 <key>RunAtLoad</key>\n\
         \x20 <true/>\n\
         \x20 <key>LimitLoadToSessionType</key>\n\
         \x20 <string>Aqua</string>\n\
         \x20 <key>ProcessType</key>\n\
         \x20 <string>Interactive</string>\n\
         </dict>\n\
         </plist>\n",
        xml(&exe.to_string_lossy())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_quoting() {
        assert_eq!(desktop_exec_quote("/usr/bin/x"), "/usr/bin/x");
        assert_eq!(
            desktop_exec_quote("/home/a b/$x/100%"),
            "\"/home/a b/\\$x/100%%\""
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn toggles_the_entry() {
        use crate::paths::test_env::FakeEnv;
        let dir = tempfile::tempdir().unwrap();
        let env = FakeEnv::default()
            .with("HOME", dir.path())
            .with("XDG_CONFIG_HOME", dir.path().join("cfg"));
        assert!(!is_enabled(&env));
        set(&env, Path::new("/opt/mb/mokuro-bunko"), true).unwrap();
        assert!(is_enabled(&env));
        let text = std::fs::read_to_string(entry_path(&env).unwrap()).unwrap();
        if cfg!(target_os = "macos") {
            assert!(
                text.contains("<string>/opt/mb/mokuro-bunko</string>\n    <string>tray</string>\n"),
                "{text}"
            );
        } else {
            assert!(
                text.contains("\nExec=/opt/mb/mokuro-bunko tray\n"),
                "{text}"
            );
        }
        set(&env, Path::new("/x"), false).unwrap();
        assert!(!is_enabled(&env));
        set(&env, Path::new("/x"), false).unwrap();
    }

    #[test]
    fn plist_escapes() {
        let p = launchd_plist(Path::new(
            "/Applications/R&D/Mokuro Bunko.app/Contents/MacOS/mokuro-bunko",
        ));
        assert!(p.contains("R&amp;D"));
        assert!(p.contains(LAUNCHD_LABEL));
        assert!(p.contains("<string>tray</string>"), "{p}");
    }

    /// A login item is this program's only when it starts this program.
    #[test]
    fn whose_login_item_it_is() {
        let mine = Path::new("/opt/bunko/mokuro-bunko");
        let other = Path::new("/home/a/old copy/mokuro-bunko");
        let entry = desktop_entry(mine, true);
        assert!(entry_names(entry.as_bytes(), mine));
        assert!(!entry_names(entry.as_bytes(), other));
        let entry = desktop_entry(other, true);
        assert!(entry_names(entry.as_bytes(), other));
        assert!(!entry_names(entry.as_bytes(), Path::new("/home/a/old")));
        let plist = launchd_plist(mine);
        assert!(entry_names(plist.as_bytes(), mine));
        assert!(!entry_names(plist.as_bytes(), other));
    }

    /// A shell link header with `flags` and an ID list of `id_list` bytes (its items:
    /// opaque here, closed by the 2-byte terminator).
    fn lnk_header(flags: u32, id_list: &[u8]) -> Vec<u8> {
        let mut b = vec![0u8; ShellLink::HEADER_SIZE];
        b[0..4].copy_from_slice(&(ShellLink::HEADER_SIZE as u32).to_le_bytes());
        b[4..20].copy_from_slice(&ShellLink::CLSID);
        b[0x14..0x18].copy_from_slice(&flags.to_le_bytes());
        b[0x3c..0x40].copy_from_slice(&1u32.to_le_bytes()); // SW_SHOWNORMAL
        if flags & 1 != 0 {
            let size = id_list.len() + 2;
            b.extend((size as u16).to_le_bytes());
            b.extend(id_list);
            b.extend([0, 0]);
        }
        b
    }

    fn lnk_string(b: &mut Vec<u8>, s: &str) {
        let units: Vec<u16> = s.encode_utf16().collect();
        b.extend((units.len() as u16).to_le_bytes());
        b.extend(units.iter().flat_map(|u| u.to_le_bytes()));
    }

    /// The shortcut `write_entry` (`mslnk`, as Bunko 0.7 too) makes, byte for byte in
    /// its shape: flags 0x9d (an ID list, NAME, RELATIVE_PATH, WORKING_DIR, Unicode),
    /// no LinkInfo, no full path anywhere.
    fn mslnk_shaped(working_dir: &str) -> Vec<u8> {
        // An ID list item: size, then opaque bytes (a real one names each folder).
        let item = [
            0x14, 0x00, 0x1f, 0x50, 0xe0, 0x4f, 0xd0, 0x20, 0xea, 0x3a, 0x69, 0x10,
        ]
        .into_iter()
        .chain([0xa2, 0xd8, 0x08, 0x00, 0x2b, 0x30, 0x30, 0x9d])
        .collect::<Vec<u8>>();
        let mut b = lnk_header(0x9d, &item);
        lnk_string(&mut b, "Mokuro Bunko");
        lnk_string(&mut b, "./mokuro-bunko.exe");
        lnk_string(&mut b, working_dir);
        b
    }

    #[test]
    fn reads_bunkos_own_shortcut() {
        let lnk = mslnk_shaped(r"C:\Users\a\mb\app");
        let parsed = ShellLink::parse(&lnk).unwrap();
        assert_eq!(parsed.name.as_deref(), Some("Mokuro Bunko"));
        assert_eq!(parsed.relative_path.as_deref(), Some("./mokuro-bunko.exe"));
        assert_eq!(parsed.working_dir.as_deref(), Some(r"C:\Users\a\mb\app"));
        assert_eq!(parsed.local_path, None);
        // This program's, in any case and with either slash.
        assert!(entry_names(
            &lnk,
            Path::new(r"C:\Users\a\mb\app\mokuro-bunko.exe")
        ));
        assert!(entry_names(
            &lnk,
            Path::new(r"c:\users\A\MB\app\Mokuro-Bunko.exe")
        ));
        assert!(entry_names(
            &lnk,
            Path::new("C:/Users/a/mb/app/mokuro-bunko.exe")
        ));
        assert!(entry_names(
            &lnk,
            Path::new(r"\\?\C:\Users\a\mb\app\mokuro-bunko.exe")
        ));
        // Not another folder's, not even one whose name starts the same.
        assert!(!entry_names(
            &lnk,
            Path::new(r"C:\Users\a\mb\app2\mokuro-bunko.exe")
        ));
        assert!(!entry_names(
            &lnk,
            Path::new(r"C:\Users\a\mb\mokuro-bunko.exe")
        ));
        assert!(!entry_names(
            &lnk,
            Path::new(r"D:\Users\a\mb\app\mokuro-bunko.exe")
        ));
        assert!(!entry_names(
            &lnk,
            Path::new(r"C:\Users\a\mb\app\other.exe")
        ));
        let lnk2 = mslnk_shaped(r"C:\Users\a\mb\app2\");
        assert!(entry_names(
            &lnk2,
            Path::new(r"C:\Users\a\mb\app2\mokuro-bunko.exe")
        ));
        assert!(!entry_names(
            &lnk2,
            Path::new(r"C:\Users\a\mb\app\mokuro-bunko.exe")
        ));
    }

    /// An Explorer or `WScript.Shell` shortcut keeps the full path in its LinkInfo.
    #[test]
    fn reads_a_link_info_path() {
        // Flags: ID list, LinkInfo, RELATIVE_PATH, WORKING_DIR, Unicode.
        let mut b = lnk_header(0x9b, &[0x04, 0x00, 0x00, 0x00]);
        // LinkInfo with a 0x1c header (ANSI paths only): base path + suffix.
        let base = b"C:\\Program Files\\Mokuro Bunko\\mokuro-bunko.exe\0";
        let suffix = b"\0";
        let header = 0x1cu32;
        let base_at = header;
        let suffix_at = base_at + base.len() as u32;
        let size = suffix_at + suffix.len() as u32;
        for v in [size, header, 1, 0, base_at, 0, suffix_at] {
            b.extend(v.to_le_bytes());
        }
        b.extend(base);
        b.extend(suffix);
        // RELATIVE_PATH is relative to the shortcut's own folder (the Startup folder).
        lnk_string(&mut b, STARTUP_TO_PROGRAM_FILES);
        lnk_string(&mut b, r"C:\Program Files\Mokuro Bunko");
        let parsed = ShellLink::parse(&b).unwrap();
        assert_eq!(
            parsed.local_path.as_deref(),
            Some(r"C:\Program Files\Mokuro Bunko\mokuro-bunko.exe")
        );
        assert!(entry_names(
            &b,
            Path::new(r"C:\PROGRAM FILES\Mokuro Bunko\mokuro-bunko.exe")
        ));
        assert!(!entry_names(
            &b,
            Path::new(r"C:\Program Files\Mokuro Bunko2\mokuro-bunko.exe")
        ));
        // Without its LinkInfo, the relative path alone names it, read from the
        // shortcut's folder; joined to the working folder it would leave the drive.
        let mut b = lnk_header(0x98, &[]);
        lnk_string(&mut b, STARTUP_TO_PROGRAM_FILES);
        lnk_string(&mut b, r"C:\Program Files\Mokuro Bunko");
        let prog = Path::new(r"C:\Program Files\Mokuro Bunko\mokuro-bunko.exe");
        assert!(entry_names_at(&b, Some(STARTUP), prog));
        assert!(!entry_names(&b, prog), "not from the working folder");
        assert!(!entry_names_at(&b, Some(r"D:\Elsewhere"), prog));
        // A relative path of another shape is not read from the working folder either.
        let mut b = lnk_header(0x98, &[]);
        lnk_string(&mut b, r"..\app\mokuro-bunko.exe");
        lnk_string(&mut b, r"C:\Users\a\mb\app");
        assert!(!entry_names(
            &b,
            Path::new(r"C:\Users\a\mb\app\mokuro-bunko.exe")
        ));
        // A full path as the relative path.
        let mut b = lnk_header(0x88, &[]);
        lnk_string(&mut b, r"D:\Bunko\mokuro-bunko.exe");
        assert!(entry_names(&b, Path::new(r"d:\bunko\MOKURO-BUNKO.EXE")));
        assert!(!entry_names(&b, Path::new(r"D:\Bunko2\mokuro-bunko.exe")));
    }

    const STARTUP: &str =
        r"C:\Users\a\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\Startup";
    /// From [`STARTUP`] (nine folders deep) to the program.
    const STARTUP_TO_PROGRAM_FILES: &str =
        r"..\..\..\..\..\..\..\..\..\Program Files\Mokuro Bunko\mokuro-bunko.exe";

    /// A path whose `..` would climb above its drive names nothing.
    #[test]
    fn a_path_above_its_drive_is_no_path() {
        assert_eq!(windows_path_key(r"C:\a\..\..\x.exe"), None);
        assert_eq!(windows_path_key(r"\\srv\share\..\..\x"), None);
        assert_eq!(
            windows_path_key(r"C:\a\..\x.exe").as_deref(),
            Some(r"c:\x.exe")
        );
        assert_eq!(windows_path_key(r"relative\x.exe"), None);
    }

    /// A LinkInfo with Unicode offsets (header 0x24) is read in Unicode: a user folder
    /// with a Japanese name matches, whatever its ANSI bytes say.
    #[test]
    fn a_link_info_unicode_path_is_preferred() {
        let target = r"C:\Users\たろう\AppData\Local\mokuro-bunko\app\mokuro-bunko.exe";
        let mut b = lnk_header(0x82, &[]);
        let ansi = b"C:\\Users\\??\\AppData\\Local\\mokuro-bunko\\app\\mokuro-bunko.exe\0";
        let wide: Vec<u8> = target
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        let header = 0x24u32;
        let ansi_at = header;
        let suffix_at = ansi_at + ansi.len() as u32; // an empty ANSI suffix
        let wide_at = suffix_at + 1;
        let wide_suffix_at = wide_at + wide.len() as u32; // an empty Unicode suffix
        let size = wide_suffix_at + 2;
        for v in [
            size,
            header,
            1,
            0,
            ansi_at,
            0,
            suffix_at,
            wide_at,
            wide_suffix_at,
        ] {
            b.extend(v.to_le_bytes());
        }
        b.extend(ansi);
        b.push(0);
        b.extend(&wide);
        b.extend([0, 0]);
        assert_eq!(
            ShellLink::parse(&b).unwrap().local_path.as_deref(),
            Some(target)
        );
        assert!(entry_names(&b, Path::new(target)));
    }

    /// Windows: ANSI text is read in the system's code page, as a shortcut made there
    /// writes it.
    #[cfg(windows)]
    #[test]
    fn ansi_text_is_the_system_code_page() {
        use windows_sys::Win32::Globalization::{CP_ACP, WideCharToMultiByte};
        let text = "C:\\Users\\Andr\u{e9}\\mokuro-bunko.exe";
        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut out = vec![0u8; 256];
        let mut defaulted = 0;
        // SAFETY: buffers sized as passed.
        let n = unsafe {
            WideCharToMultiByte(
                CP_ACP,
                0,
                wide.as_ptr(),
                wide.len() as i32,
                out.as_mut_ptr(),
                out.len() as i32,
                std::ptr::null(),
                &mut defaulted,
            )
        };
        assert!(n > 0);
        out.truncate(n as usize);
        if defaulted == 0 {
            // The code page has every character: it comes back as it was.
            assert_eq!(decode_ansi(&out), text);
        }
        assert_eq!(decode_ansi(b"C:\\x\\y.exe"), "C:\\x\\y.exe");
    }

    /// A relative path rooted without a drive (`\mokuro-bunko.exe`) is the root of the
    /// shortcut's drive, never a file in the working folder.
    #[test]
    fn a_rooted_relative_path_is_not_joined() {
        // Flags: NAME, RELATIVE_PATH, WORKING_DIR, Unicode.
        let mut b = lnk_header(0x9c, &[]);
        lnk_string(&mut b, "Mokuro Bunko");
        lnk_string(&mut b, r"\mokuro-bunko.exe");
        lnk_string(&mut b, r"C:\Users\a\mb\app");
        assert!(!entry_names(
            &b,
            Path::new(r"C:\Users\a\mb\app\mokuro-bunko.exe")
        ));
        assert!(!entry_names_at(
            &b,
            Some(STARTUP),
            Path::new(r"C:\Users\a\mb\app\mokuro-bunko.exe")
        ));
        // Rooted on the drive of the shortcut's folder.
        assert!(entry_names_at(
            &b,
            Some(STARTUP),
            Path::new(r"C:\mokuro-bunko.exe")
        ));
        assert!(!entry_names_at(
            &b,
            Some(STARTUP),
            Path::new(r"D:\mokuro-bunko.exe")
        ));
    }

    /// The tray's "Start at login" agrees with the setup's Done page: ticked only for
    /// this program's item; another copy's shows unticked, and a click writes this
    /// program's in its place (never a silent removal of the other's).
    #[test]
    fn the_menu_ticks_only_this_programs_item() {
        assert_eq!(
            menu_state(None),
            (false, true),
            "none: unticked, a click writes"
        );
        assert_eq!(
            menu_state(Some(true)),
            (true, false),
            "ours: ticked, a click removes"
        );
        assert_eq!(
            menu_state(Some(false)),
            (false, true),
            "another copy's: unticked, a click writes ours"
        );
    }

    /// A shortcut cut short anywhere, or bytes that are no shortcut, belong to no one.
    #[test]
    fn a_broken_shortcut_is_nobodys() {
        let prog = Path::new(r"C:\Users\a\mb\app\mokuro-bunko.exe");
        let lnk = mslnk_shaped(r"C:\Users\a\mb\app");
        assert!(entry_names(&lnk, prog));
        for len in 0..lnk.len() {
            assert!(!entry_names(&lnk[..len], prog), "cut at {len}");
        }
        // Lengths that point far past the end.
        let mut big = lnk.clone();
        big[ShellLink::HEADER_SIZE] = 0xff;
        big[ShellLink::HEADER_SIZE + 1] = 0xff;
        assert!(!entry_names(&big, prog));
        let mut info = lnk_header(0x82, &[]);
        info.extend(u32::MAX.to_le_bytes());
        assert!(!entry_names(&info, prog));
        // A LinkInfo whose offsets point outside it.
        let mut info = lnk_header(0x82, &[]);
        for v in [0x1cu32, 0x1c, 1, 0, 0xffff, 0, 0xffff] {
            info.extend(v.to_le_bytes());
        }
        assert_eq!(ShellLink::parse(&info).unwrap().local_path, None);
        // Not a shortcut at all.
        assert!(!entry_names(b"", prog));
        assert!(!entry_names(&[0x4c, 0, 0, 0, 1, 2, 3], prog));
        let noise: Vec<u8> = (0..2000u32).map(|i| (i * 7919 % 251) as u8).collect();
        assert!(!entry_names(&noise, prog));
        let mut noise_lnk = lnk_header(0xff, &[]);
        noise_lnk.extend(&noise);
        assert!(!entry_names(&noise_lnk, prog));
    }

    /// The shortcut `write_entry` writes is this program's.
    #[cfg(windows)]
    #[test]
    fn written_shortcut_is_ours() {
        use crate::paths::test_env::FakeEnv;
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        let exe = app.join("mokuro-bunko.exe");
        std::fs::write(&exe, b"MZ").unwrap();
        let app2 = dir.path().join("app2");
        std::fs::create_dir_all(&app2).unwrap();
        let exe2 = app2.join("mokuro-bunko.exe");
        std::fs::write(&exe2, b"MZ").unwrap();
        let env = FakeEnv::default().with("APPDATA", dir.path().join("roaming"));
        assert_eq!(entry_is_for(&env, &exe), None);
        set(&env, &exe, true).unwrap();
        assert_eq!(entry_is_for(&env, &exe), Some(true));
        assert_eq!(entry_is_for(&env, &exe2), Some(false));
        set(&env, &exe, false).unwrap();
        assert_eq!(entry_is_for(&env, &exe), None);
    }
}

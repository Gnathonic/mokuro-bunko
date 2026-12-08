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
    let bytes = std::fs::read(entry_path(env)?).ok()?;
    Some(entry_names(&bytes, &launch_command(exe).0))
}

/// The login item `entry` (a `.desktop` file, a launchd plist or a Windows shortcut)
/// starts the program `prog`.
pub fn entry_names(entry: &[u8], prog: &Path) -> bool {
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
    // A shortcut (its header starts 4C 00 00 00) keeps its target's path, in ANSI or
    // UTF-16 (any case on Windows).
    if !entry.starts_with(&[0x4c, 0, 0, 0]) {
        return false;
    }
    let lower = prog_text.to_lowercase();
    let ansi = String::from_utf8_lossy(entry).to_lowercase();
    if ansi.contains(&lower) {
        return true;
    }
    // UTF-16 at either byte alignment.
    let utf16 = |bytes: &[u8]| {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16_lossy(&units).to_lowercase()
    };
    utf16(entry).contains(&lower) || utf16(entry.get(1..).unwrap_or_default()).contains(&lower)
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
        // A shortcut's target in UTF-16.
        let target = r"C:\Users\a\AppData\Local\mokuro-bunko\app\mokuro-bunko.exe";
        let mut lnk = vec![0x4c, 0, 0, 0, 1];
        lnk.extend(
            target
                .to_uppercase()
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        );
        assert!(entry_names(&lnk, Path::new(target)));
        assert!(!entry_names(&lnk, Path::new(r"D:\Bunko\mokuro-bunko.exe")));
    }
}

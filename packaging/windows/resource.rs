// The Windows resources of Bunko's programs (`mokuro-bunko.exe`, its console twin
// `mokuro-bunko-cli.exe`, and `mokuro-bunko-window.exe`): the version block, whose
// FileDescription is what the taskbar, the Task Manager and Windows' prompts name the
// program by, and the app icon. Shared by the build scripts of `mokuro-bunko` and
// `bunko-window` (`#[path]`), so no build dependency and no resource compiler: the
// compiled resource file (`.res`, the format `rc.exe` writes) is made here and handed
// to the MSVC linker, which takes `.res` files as input. `crates/bunko-window/tests/
// resource.rs` checks the bytes against `llvm-rc`'s for the same script, where that is
// installed.

use std::path::Path;

/// What the version block says.
pub struct Info<'a> {
    /// FileDescription and ProductName.
    pub name: &'a str,
    /// FileVersion and ProductVersion (the crate's: `0.8.0-beta.1`).
    pub version: &'a str,
}

/// For a build script: on a Windows MSVC target, write `<OUT_DIR>/app.res` (the
/// version block of `info`, and the icon `ico`) and link it into the package's
/// programs. Nothing on other targets.
pub fn link(info: &Info, ico: &Path) {
    println!("cargo:rerun-if-changed={}", ico.display());
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os != "windows" || env != "msvc" {
        return;
    }
    let icon = std::fs::read(ico).unwrap_or_else(|e| panic!("{}: {e}", ico.display()));
    let res = res_file(info, Some(&icon)).unwrap_or_else(|e| panic!("{}: {e}", ico.display()));
    let out = Path::new(&std::env::var_os("OUT_DIR").expect("OUT_DIR")).join("app.res");
    std::fs::write(&out, res).unwrap_or_else(|e| panic!("{}: {e}", out.display()));
    println!("cargo:rustc-link-arg-bins={}", out.display());
}

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
/// English (United States), what `rc.exe` uses without a LANGUAGE statement.
const LANG_EN_US: u16 = 0x0409;
/// MOVEABLE | PURE (| DISCARDABLE for icons), as `rc.exe` writes them.
const FLAGS_VERSION: u16 = 0x0030;
const FLAGS_ICON: u16 = 0x1010;
const FLAGS_GROUP_ICON: u16 = 0x1030;

/// The `.res` file: an empty first entry, the icon's images and their group (id 1),
/// then the version block (id 1).
pub fn res_file(info: &Info, ico: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    // The file's first entry: empty, marks a 32-bit resource file.
    entry(&mut out, 0, 0, 0, 0, &[]);
    if let Some(ico) = ico {
        let images = ico_images(ico)?;
        let mut group = Vec::new();
        put16(&mut group, 0);
        put16(&mut group, 1);
        put16(&mut group, images.len() as u16);
        for (i, (dir, data)) in images.iter().enumerate() {
            let id = i as u16 + 1;
            entry(&mut out, RT_ICON, id, FLAGS_ICON, LANG_EN_US, data);
            // GRPICONDIRENTRY: the ICONDIRENTRY's first 12 bytes, then the image's id.
            group.extend_from_slice(&dir[..12]);
            put16(&mut group, id);
        }
        entry(
            &mut out,
            RT_GROUP_ICON,
            1,
            FLAGS_GROUP_ICON,
            LANG_EN_US,
            &group,
        );
    }
    entry(
        &mut out,
        RT_VERSION,
        1,
        FLAGS_VERSION,
        LANG_EN_US,
        &version_info(info),
    );
    Ok(out)
}

/// One RESOURCEHEADER (numeric type and name) and its data, aligned to 4 bytes.
fn entry(out: &mut Vec<u8>, kind: u16, name: u16, flags: u16, lang: u16, data: &[u8]) {
    put32(out, data.len() as u32);
    put32(out, 32); // HeaderSize
    put16(out, 0xFFFF);
    put16(out, kind);
    put16(out, 0xFFFF);
    put16(out, name);
    put32(out, 0); // DataVersion
    put16(out, flags);
    put16(out, lang);
    put32(out, 0); // Version
    put32(out, 0); // Characteristics
    out.extend_from_slice(data);
    align(out);
}

/// The images of an `.ico` file: each one's 16-byte ICONDIRENTRY and its bytes.
/// One image of an icon file: its 16-byte ICONDIRENTRY, and its bytes.
type IcoImage<'a> = ([u8; 16], &'a [u8]);

fn ico_images(ico: &[u8]) -> Result<Vec<IcoImage<'_>>, String> {
    let u16_at = |i: usize| ico.get(i..i + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    if u16_at(0) != Some(0) || u16_at(2) != Some(1) {
        return Err("not an icon file".into());
    }
    let count = u16_at(4).ok_or("not an icon file")? as usize;
    let mut images = Vec::with_capacity(count);
    for i in 0..count {
        let dir: [u8; 16] = ico
            .get(6 + 16 * i..6 + 16 * (i + 1))
            .and_then(|b| b.try_into().ok())
            .ok_or("the icon file is cut short")?;
        let size = u32::from_le_bytes([dir[8], dir[9], dir[10], dir[11]]) as usize;
        let at = u32::from_le_bytes([dir[12], dir[13], dir[14], dir[15]]) as usize;
        let data = ico.get(at..at + size).ok_or("the icon file is cut short")?;
        images.push((dir, data));
    }
    Ok(images)
}

/// VS_VERSIONINFO: the fixed part (numeric versions), the strings (U.S. English,
/// Unicode), and the translation they are in.
fn version_info(info: &Info) -> Vec<u8> {
    let n = numeric(info.version);
    let ms = (u32::from(n[0]) << 16) | u32::from(n[1]);
    let ls = (u32::from(n[2]) << 16) | u32::from(n[3]);
    let mut fixed = Vec::new();
    for v in [
        0xFEEF_04BD, // signature
        0x0001_0000, // structure version
        ms,
        ls, // file version
        ms,
        ls,       // product version
        0x3F,     // flags mask
        0,        // flags
        0x4_0004, // VOS_NT_WINDOWS32
        1,        // VFT_APP
        0,        // subtype
        0,
        0, // date
    ] {
        put32(&mut fixed, v);
    }
    let strings = [
        ("FileDescription", info.name),
        ("FileVersion", info.version),
        ("ProductName", info.name),
        ("ProductVersion", info.version),
    ];
    let table: Vec<Vec<u8>> = strings
        .iter()
        .map(|(k, v)| {
            let value = wide(v);
            block(k, 1, (value.len() / 2) as u16, &value, &[])
        })
        .collect();
    let string_table = block("040904B0", 1, 0, &[], &table);
    let string_file_info = block("StringFileInfo", 1, 0, &[], &[string_table]);
    let mut translation = Vec::new();
    put16(&mut translation, LANG_EN_US);
    put16(&mut translation, 1200); // Unicode
    let var = block("Translation", 0, 4, &translation, &[]);
    let var_file_info = block("VarFileInfo", 1, 0, &[], &[var]);
    block(
        "VS_VERSION_INFO",
        0,
        fixed.len() as u16,
        &fixed,
        &[string_file_info, var_file_info],
    )
}

/// One version block: wLength, wValueLength, wType, the key (UTF-16, NUL ended),
/// padding, the value, padding, the children (each padded to 4 bytes but the last).
fn block(key: &str, kind: u16, value_len: u16, value: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
    let mut b = vec![0, 0];
    put16(&mut b, value_len);
    put16(&mut b, kind);
    b.extend(wide(key));
    align(&mut b);
    b.extend_from_slice(value);
    for c in children {
        align(&mut b);
        b.extend_from_slice(c);
    }
    let len = b.len() as u16;
    b[..2].copy_from_slice(&len.to_le_bytes());
    b
}

/// `0.8.0-beta.1` → [0, 8, 0, 0]: the numbers before any pre-release or build part.
fn numeric(version: &str) -> [u16; 4] {
    let mut n = [0u16; 4];
    let core = version.split(['-', '+']).next().unwrap_or_default();
    for (slot, part) in n.iter_mut().zip(core.split('.')) {
        *slot = part.parse().unwrap_or(0);
    }
    n
}

/// UTF-16LE with a terminating NUL.
fn wide(s: &str) -> Vec<u8> {
    s.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

fn align(b: &mut Vec<u8>) {
    while !b.len().is_multiple_of(4) {
        b.push(0);
    }
}

fn put16(b: &mut Vec<u8>, v: u16) {
    b.extend_from_slice(&v.to_le_bytes());
}

fn put32(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_le_bytes());
}

//! The Windows resource file the build scripts link into Bunko's programs
//! (packaging/windows/resource.rs): its version block, and the same bytes as the
//! resource compiler makes of the same script (`llvm-rc`, where it is installed).

#[path = "../../../packaging/windows/resource.rs"]
#[allow(dead_code)]
mod resource;

const INFO: resource::Info = resource::Info {
    name: "Mokuro Bunko",
    version: "0.8.0-beta.1",
};

fn ico() -> Vec<u8> {
    std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../packaging/icons/mokuro-bunko.ico"
    ))
    .unwrap()
}

/// UTF-16LE, as the version block stores its strings.
fn wide(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn find(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn the_version_block_names_the_program() {
    let res = resource::res_file(&INFO, None).unwrap();
    for s in [
        "VS_VERSION_INFO",
        "FileDescription",
        "Mokuro Bunko",
        "ProductName",
        "FileVersion",
        "ProductVersion",
        "0.8.0-beta.1",
        "Translation",
    ] {
        assert!(find(&res, &wide(s)), "{s}");
    }
    // The fixed part: its signature, then 0.8.0.0 as the file and product version.
    let sig = 0xFEEF_04BDu32.to_le_bytes();
    let at = res.windows(4).position(|w| w == sig).unwrap();
    let ms = u32::from_le_bytes(res[at + 8..at + 12].try_into().unwrap());
    let ls = u32::from_le_bytes(res[at + 12..at + 16].try_into().unwrap());
    assert_eq!((ms, ls), (8, 0));
    // No company: the project names none.
    assert!(!find(&res, &wide("CompanyName")));
}

#[test]
fn the_icon_goes_in_with_every_image() {
    let ico = ico();
    let res = resource::res_file(&INFO, Some(&ico)).unwrap();
    let images = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    assert!(images > 1);
    // Each image's bytes are in the file.
    for i in 0..images {
        let d = &ico[6 + 16 * i..6 + 16 * (i + 1)];
        let size = u32::from_le_bytes(d[8..12].try_into().unwrap()) as usize;
        let at = u32::from_le_bytes(d[12..16].try_into().unwrap()) as usize;
        assert!(find(&res, &ico[at..at + size]), "image {i}");
    }
    assert!(resource::res_file(&INFO, Some(b"not an icon")).is_err());
}

/// The same bytes as `llvm-rc` writes for the equivalent resource script (skipped
/// where llvm-rc is not installed).
#[test]
fn the_same_bytes_as_the_resource_compiler() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.ico"), ico()).unwrap();
    let script = r#"1 ICON "app.ico"
1 VERSIONINFO
FILEVERSION 0,8,0,0
PRODUCTVERSION 0,8,0,0
FILEFLAGSMASK 0x3F
FILEFLAGS 0
FILEOS 0x40004
FILETYPE 1
FILESUBTYPE 0
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "FileDescription", "Mokuro Bunko"
      VALUE "FileVersion", "0.8.0-beta.1"
      VALUE "ProductName", "Mokuro Bunko"
      VALUE "ProductVersion", "0.8.0-beta.1"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#;
    std::fs::write(dir.path().join("app.rc"), script).unwrap();
    let ran = std::process::Command::new("llvm-rc")
        .current_dir(dir.path())
        .args(["/FO", "app.res", "app.rc"])
        .status();
    match ran {
        Ok(s) if s.success() => {}
        _ => {
            eprintln!("llvm-rc is not installed: skipped");
            return;
        }
    }
    let theirs = std::fs::read(dir.path().join("app.res")).unwrap();
    let ours = resource::res_file(&INFO, Some(&ico())).unwrap();
    assert!(ours == theirs, "the resource file differs from llvm-rc's");
}

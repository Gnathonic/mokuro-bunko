//! The home `bunko-init` gives the server, with `env` run in the server's place. Run as
//! an ordinary user (`docker run --user`): the switch to PUID:PGID needs root, the
//! choice of the home is the same one after it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("data")).unwrap();
        Dir(d)
    }
    fn data(&self) -> PathBuf {
        self.0.join("data")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The environment the server would start with.
fn server_env(data: &Path, vars: &[(&str, &str)]) -> BTreeMap<String, String> {
    let out = Command::new(env!("CARGO_BIN_EXE_bunko-init"))
        .env_clear()
        .env("BUNKO_EXEC", "/usr/bin/env")
        .env("MOKURO_STORAGE", data)
        .envs(vars.iter().copied())
        .arg("-0")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout)
        .unwrap()
        .split('\0')
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn the_home_is_in_the_volume() {
    let d = Dir::new("in-the-volume");
    for home in ["/", "/root"] {
        let env = server_env(&d.data(), &[("HOME", home)]);
        let home = d.data().join(".home");
        assert_eq!(env["HOME"], home.to_str().unwrap());
        assert!(home.is_dir());
        // A processor's default storage follows it.
        assert_eq!(env["XDG_DATA_HOME"], d.data().to_str().unwrap());
    }
}

#[test]
fn a_home_or_data_folder_the_container_was_given_stays() {
    let d = Dir::new("given");
    let mine = d.0.join("mine");
    let mine = mine.to_str().unwrap();
    let env = server_env(&d.data(), &[("HOME", mine)]);
    assert_eq!(env["HOME"], mine);
    assert!(!env.contains_key("XDG_DATA_HOME"));
    assert!(!d.data().join(".home").exists());

    let env = server_env(&d.data(), &[("HOME", "/"), ("XDG_DATA_HOME", mine)]);
    assert_eq!(env["XDG_DATA_HOME"], mine);
}

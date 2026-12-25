//! Corrections under names Windows does not take. A library elsewhere can hold a volume
//! called `Re:Zero 1` or `CON`; an account's correction of it is a file on this server's
//! disk, under a name that disk takes (`bunko_core::local_names`), and is served, listed
//! and moved under the library's name all the same.
//!
//! These run with Windows' rules on a disk that holds the library itself, so not on
//! Windows, where no local library has such names (`cloud_per_user.rs` of bunko-server
//! has a test with a cloud library for every system).
#![cfg(not(windows))]
// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

mod common;

use common::*;

fn layer(text: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "pages": [{"img_path": "001.png", "blocks": [{"lines": [text]}]}],
    }))
    .unwrap()
}

/// The path of the library entry `rel` in a request.
fn uri(rel: &str) -> String {
    let mut out = String::from("/mokuro-reader/");
    for b in rel.bytes() {
        if b.is_ascii_alphanumeric() || b"/.-".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A server with Windows' rules for its own files, and these volumes.
fn env(volumes: &[&str]) -> Env {
    bunko_core::local_names::use_windows_rules();
    let env = Env::new();
    for rel in volumes {
        let path = env.lib(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"volume").unwrap();
    }
    env
}

impl Env {
    async fn put(&self, rel: &str, text: &str) {
        let r = self
            .req(Some("alice"), "PUT", &uri(rel), &[], &layer(text))
            .await;
        assert!(matches!(r.code(), 201 | 204), "{rel}: {}", r.text());
    }

    async fn get(&self, rel: &str) -> (u16, Vec<u8>) {
        let r = self.req(Some("alice"), "GET", &uri(rel), &[], b"").await;
        (r.code(), r.body)
    }

    async fn mv(&self, from: &str, to: &str) {
        let to = format!("http://localhost:8080{}", uri(to));
        let headers = [("destination", to.as_str())];
        let r = self
            .req(Some("editor"), "MOVE", &uri(from), &headers, b"")
            .await;
        assert!(matches!(r.code(), 201 | 204), "{from}: {}", r.text());
    }

    /// Alice's corrections as they are on the disk, each with its text's bytes.
    fn on_disk(&self) -> Vec<(String, Vec<u8>)> {
        let base = self.base.join("users/alice/edits");
        let mut out = Vec::new();
        let mut todo = vec![base.clone()];
        while let Some(dir) = todo.pop() {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = e.path();
                if path.is_dir() {
                    todo.push(path);
                } else {
                    let rel = path.strip_prefix(&base).unwrap().to_str().unwrap();
                    out.push((rel.to_string(), std::fs::read(&path).unwrap()));
                }
            }
        }
        out.sort();
        out
    }

    #[track_caller]
    fn assert_on_disk(&self, want: &[(&str, &str)]) {
        let want: Vec<(String, Vec<u8>)> = want
            .iter()
            .map(|(rel, text)| (rel.to_string(), layer(text)))
            .collect();
        assert_eq!(self.on_disk(), want);
    }
}

#[tokio::test]
async fn a_correction_is_stored_under_a_name_windows_takes() {
    for (volume, file) in [
        ("Re:Zero/Who?", "Re␛058Zero/Who␛063.edit.mokuro"),
        ("CON/con", "␛067ON/␛099on.edit.mokuro"),
        ("Wait.../Vol 1", "Wait..␛046/Vol 1.edit.mokuro"),
        ("a\"b/<c>d", "a␛034b/␛060c␛062d.edit.mokuro"),
        ("␛063/1", "␛␛063/1.edit.mokuro"),
        ("Plain/巻 1：上", "Plain/巻 1：上.edit.mokuro"),
    ] {
        let env = env(&[&format!("{volume}.cbz")]);
        let edit = format!("{volume}.edit.mokuro");
        env.put(&edit, "first").await;
        env.assert_on_disk(&[(file, "first")]);
        assert_eq!(env.get(&edit).await, (200, layer("first")), "{edit}");
        env.put(&edit, "second").await;
        env.assert_on_disk(&[(file, "second")]);

        // Listed beside its volume under the library's name, for its account only.
        let href = uri(&edit);
        let folder = volume.split_once('/').unwrap().0;
        for (path, depth) in [
            (uri(&format!("{folder}/")), "1"),
            ("/mokuro-reader/".to_string(), "infinity"),
            (href.clone(), "0"),
        ] {
            let list = |user: &'static str| {
                let (env, path) = (&env, &path);
                async move {
                    env.req(Some(user), "PROPFIND", path, &[("depth", depth)], b"")
                        .await
                }
            };
            let r = list("alice").await;
            assert_eq!(r.code(), 207, "{path}");
            let text = r.text();
            assert_eq!(
                text.matches(&format!("<D:href>{href}</D:href>")).count(),
                1,
                "{path} {depth}: {text}"
            );
            assert!(volume.contains('␛') || !text.contains('␛'), "{text}");
            let text = list("bob").await.text();
            assert!(!text.contains(&format!("<D:href>{href}")), "{text}");
        }

        // To another number, by its own account.
        let second = uri(&format!("{volume}.edit-2.mokuro"));
        let to = format!("http://localhost:8080{second}");
        let headers = [("destination", to.as_str())];
        let r = env.req(Some("alice"), "MOVE", &href, &headers, b"").await;
        assert_eq!(r.code(), 204, "{edit}: {}", r.text());
        env.assert_on_disk(&[(&file.replace(".edit.", ".edit-2."), "second")]);
        let r = env.req(Some("alice"), "DELETE", &second, &[], b"").await;
        assert_eq!(r.code(), 204, "{edit}");
        env.assert_on_disk(&[]);
    }
}

/// A renamed volume, a renamed folder and one that merges into another take the
/// corrections along; a deleted one drops them.
#[tokio::test]
async fn corrections_under_such_names_follow_their_volume() {
    let env = env(&["Re:Zero/Who?.cbz", "Re:Zero/CON.cbz", "Re:Zero/3.cbz"]);
    for name in ["Who?", "CON", "3"] {
        env.put(&format!("Re:Zero/{name}.edit.mokuro"), name).await;
    }
    env.mv("Re:Zero/Who?.cbz", "Re:Zero/Why?.cbz").await;
    env.mv("Re:Zero/3.cbz", "Re:Zero/NUL.cbz").await;
    let after = [
        ("Why␛063.edit.mokuro", "Who?"),
        ("␛067ON.edit.mokuro", "CON"),
        ("␛078UL.edit.mokuro", "3"),
    ];
    let within = |folder: &str| after.map(|(file, text)| (format!("{folder}/{file}"), text));
    let check = |folder: &str| {
        let want = within(folder);
        env.assert_on_disk(&want.each_ref().map(|(file, text)| (file.as_str(), *text)));
    };
    check("Re␛058Zero");

    // A volume moved into a folder with a name of the same kind.
    std::fs::create_dir_all(env.lib("AUX")).unwrap();
    env.mv("Re:Zero/Why?.cbz", "AUX/Why?.cbz").await;
    assert_eq!(env.get("AUX/Why?.edit.mokuro").await, (200, layer("Who?")));
    env.mv("AUX/Why?.cbz", "Re:Zero/Why?.cbz").await;
    check("Re␛058Zero");

    // The folder, by its name's case only and to another name.
    env.mv("Re:Zero/", "re:zero/").await;
    check("re␛058zero");
    std::fs::remove_dir(env.lib("AUX")).unwrap();
    env.mv("re:zero/", "Aux/").await;
    check("␛065ux");
    env.mv("Aux/", "aUX/").await;
    check("␛097UX");
    env.mv("aUX/", "What?/").await;
    check("What␛063");

    // Into a folder the account has a correction of the same name in.
    let taken = env.base.join("users/alice/edits/Re␛058Zero");
    std::fs::create_dir_all(&taken).unwrap();
    std::fs::write(taken.join("␛067ON.edit.mokuro"), layer("old")).unwrap();
    env.mv("What?/", "Re:Zero/").await;
    env.assert_on_disk(&[
        ("Re␛058Zero/Why␛063.edit.mokuro", "Who?"),
        ("Re␛058Zero/␛067ON.edit-2.mokuro", "CON"),
        ("Re␛058Zero/␛067ON.edit.mokuro", "old"),
        ("Re␛058Zero/␛078UL.edit.mokuro", "3"),
    ]);

    let r = env
        .req(Some("editor"), "DELETE", &uri("Re:Zero/CON.cbz"), &[], b"")
        .await;
    assert_eq!(r.code(), 204);
    env.assert_on_disk(&[
        ("Re␛058Zero/Why␛063.edit.mokuro", "Who?"),
        ("Re␛058Zero/␛078UL.edit.mokuro", "3"),
    ]);
    let r = env
        .req(Some("editor"), "DELETE", &uri("Re:Zero/"), &[], b"")
        .await;
    assert_eq!(r.code(), 204);
    env.assert_on_disk(&[]);
}

/// One correction per account and volume, however a name is spelled: the first letter of
/// a device name is another number in each case, and still the same name.
#[tokio::test]
async fn a_spelling_of_a_device_name_is_the_same_correction() {
    let env = env(&["CON/Con.cbz"]);
    env.put("CON/Con.edit.mokuro", "one").await;
    env.put("CON/CON.edit.mokuro", "two").await;
    env.assert_on_disk(&[("␛067ON/␛067on.edit.mokuro", "two")]);

    // The volume's case changes: its correction is moved to the new name, not beside it.
    env.mv("CON/Con.cbz", "CON/con.cbz").await;
    env.assert_on_disk(&[("␛067ON/␛099on.edit.mokuro", "two")]);
    // A volume that takes the place of one with a correction gets the next free number.
    std::fs::write(env.lib("CON/2.cbz"), b"volume").unwrap();
    env.put("CON/2.edit.mokuro", "three").await;
    std::fs::remove_file(env.lib("CON/con.cbz")).unwrap();
    env.mv("CON/2.cbz", "CON/CON.cbz").await;
    env.assert_on_disk(&[
        ("␛067ON/␛067ON.edit-2.mokuro", "three"),
        ("␛067ON/␛099on.edit.mokuro", "two"),
    ]);
}

/// A name that is on the disk already and is not one this would write (a dot at the end
/// is taken by way of some Windows calls) is found as it is.
#[tokio::test]
async fn a_correction_already_there_is_found_under_its_name() {
    let env = env(&["Wait.../v␛1.cbz"]);
    let dir = env.base.join("users/alice/edits/Wait...");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("v␛1.edit.mokuro"), layer("before")).unwrap();
    let edit = "Wait.../v␛1.edit.mokuro";
    assert_eq!(env.get(edit).await, (200, layer("before")));
    env.put(edit, "after").await;
    env.assert_on_disk(&[(edit, "after")]);
    env.mv("Wait.../", "Wait/").await;
    env.assert_on_disk(&[("Wait/v␛1.edit.mokuro", "after")]);
}

//! The setup wizard's OCR step (0.8): `/setup/api/ocr...`. The presets as the admin
//! panel has them, what each downloads here and whether this build runs it; choosing
//! one saves the layers as `apply_preset` makes them and starts the install; the
//! install's state, part by part. Behind the setup gate like the rest of the setup.

mod accounts_support;

use accounts_support::*;
use bunko_core::Role;
use bunko_core::presets;
use bunko_server::machine::Machine;
use serde_json::{Value, json};
use std::sync::Arc;

/// A machine with OCR of its own: the facts it answers, and what it was asked.
struct FakeMachine {
    /// The licence classes this build runs.
    classes: Vec<&'static str>,
    ram_mb: Option<u64>,
    present: Vec<&'static str>,
    /// What the pack's install fetches on top of its archive (NVIDIA's CUDA wheels).
    pack_external: Value,
    /// Where the pack comes from: `folder` (copied from the install folder) or
    /// `release` (downloaded).
    pack_source: &'static str,
    installs: parking_lot::Mutex<Vec<(String, bool, String)>>,
    retries: parking_lot::Mutex<usize>,
}

impl FakeMachine {
    fn new(classes: &[&'static str]) -> FakeMachine {
        FakeMachine {
            classes: classes.to_vec(),
            ram_mb: Some(16384),
            present: Vec::new(),
            pack_external: json!(0),
            pack_source: "folder",
            installs: parking_lot::Mutex::new(Vec::new()),
            retries: parking_lot::Mutex::new(0),
        }
    }
}

/// The install status the machine answers: one part running.
fn status() -> Value {
    json!({
        "install": {
            "state": "running", "stage": "downloading", "since": "2026-12-08T10:00:00Z",
            "parts": [
                {"id": "pack", "label": "Backend pack for the CPU", "state": "running",
                 "stage": "downloading", "percent": 40, "done_bytes": 40, "total_bytes": 100,
                 "started": 1000},
                {"id": "model:hayai-nova", "label": "hayai-nova", "state": "waiting",
                 "total_bytes": 643825664},
            ],
        },
        "running": true, "ready": false, "local": true, "auto_install": true, "now": 1010,
    })
}

impl Machine for FakeMachine {
    fn overview(&self) -> Value {
        json!({})
    }
    fn setup_options(&self) -> Value {
        json!({"default_on": true, "choices": [{"id": "auto"}, {"id": "cpu"}],
               "hardware": {"auto_variant": "cpu"}})
    }
    fn backend_locked(&self) -> Option<String> {
        None
    }
    fn ocr_changed(&self, _: &bunko_core::Config, _: bool, _: bool) -> Value {
        json!({"installing": true})
    }
    fn install(&self, _: bool) -> Result<Value, String> {
        *self.retries.lock() += 1;
        Ok(json!({"installing": true}))
    }
    fn remove(&self) -> Result<Value, String> {
        Ok(json!({}))
    }
    fn start_job(&self, _: &str, _: Option<&str>) -> Result<Value, String> {
        Err("no".into())
    }
    fn job(&self, _: u64, _: u64) -> Option<Value> {
        None
    }
    fn logs(&self, _: usize) -> Value {
        json!({})
    }
    fn setup_ocr(&self, backend: &str) -> Value {
        json!({
            "backend": backend,
            "variant": "cpu",
            "uses": "the CPU",
            "card": false,
            "hardware": {},
            "choices": [{"id": "auto"}, {"id": "cpu"}],
            "pack": {"variant": "cpu", "bytes": 79_400_091, "about": false, "in_place": false,
                     "source": self.pack_source, "from": "/packs",
                     "external_bytes": self.pack_external},
            "memory": {"ram_mb": self.ram_mb, "card_mb": null, "has_card": false},
            "models_present": self.present,
            "licence_classes": self.classes,
            "auto_install": true,
        })
    }
    fn setup_install(&self, config: &bunko_core::Config) -> Result<Value, String> {
        self.installs.lock().push((
            config.ocr.preset.clone(),
            config.ocr.local_processing,
            config.ocr.backend.clone(),
        ));
        Ok(json!({"installing": true, "message": ""}))
    }
    fn install_status(&self) -> Value {
        status()
    }
}

fn env_with(machine: FakeMachine) -> (Env, Arc<FakeMachine>) {
    let mut env = Env::with_config(|c| c.ocr.local_processing = false);
    let machine = Arc::new(machine);
    env.deps.machine = Some(machine.clone());
    (env, machine)
}

const ALL: &[&str] = &["permissive", "gpl", "non-commercial"];

fn preset<'a>(answer: &'a Value, id: &str) -> &'a Value {
    answer["presets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == id)
        .unwrap_or_else(|| panic!("no preset {id}: {answer}"))
}

const MIB: u64 = 1024 * 1024;

/// The step's presets: the admin panel's, Essential the
/// default, each with its layers, licences, downloads and sizes for this computer.
#[tokio::test]
async fn the_ocr_step_offers_the_presets_with_their_downloads() {
    let (env, _) = env_with(FakeMachine::new(ALL));
    let r = env.send(empty(req("GET", "/setup/api/ocr"))).await;
    assert_eq!(r.status, 200, "{}", r.text());
    let a = r.json();
    assert_eq!(a["offered"], true);
    assert_eq!(a["default"], "cpu-pair");
    assert_eq!(a["machine"]["uses"], "the CPU");
    let ids: Vec<&str> = a["presets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["cpu-pair", "compare", "handwriting", "custom"]);
    let default = preset(&a, "custom");
    assert_eq!(default["offered"], true);
    assert_eq!(default["layers"][0]["engine"], "hayai-nova");
    assert_eq!(default["layers"][0]["licences"], json!([]));
    // hayai-nova (614 MiB at fp32 on the CPU) and its detector (23 MiB), plus the pack once.
    let downloads = default["downloads"].as_array().unwrap();
    assert_eq!(
        downloads
            .iter()
            .map(|d| d["model"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["hayai-nova", "ppocr-manga"]
    );
    assert_eq!(downloads[0]["bytes"], 614 * MIB);
    assert_eq!(default["models_bytes"], (614 + 23) * MIB);
    // The pack is copied from the install folder: nothing to download for it.
    assert_eq!(default["total_bytes"], (614 + 23) * MIB);
    let pair = preset(&a, "cpu-pair");
    assert_eq!(pair["layers"][0]["engine"], "ppocr-manga");
    assert_eq!(pair["layers"][1]["engine"], "charspot-small");
    assert_eq!(pair["downloads"].as_array().unwrap().len(), 3);
    assert_eq!(pair["layers"].as_array().unwrap().len(), 2);
    let handwriting = preset(&a, "handwriting");
    assert_eq!(handwriting["layers"][4]["engine"], "paddle-manga");
    assert_eq!(handwriting["layers"][4]["detector"], "animetext-blocks");
    assert_eq!(handwriting["layers"][4]["licences"], json!(["GPL-3.0"]));
    assert_eq!(handwriting["downloads"].as_array().unwrap().len(), 6);
    let compare = preset(&a, "compare");
    assert_eq!(compare["layers"].as_array().unwrap().len(), 4);
    assert_eq!(compare["downloads"].as_array().unwrap().len(), 5);
    // Licences that are not Apache-2.0 are named on the layer.
    let accurate = preset(&a, "cpu-pair");
    assert_eq!(
        accurate["layers"][1]["licences"],
        json!(["CC-BY-NC-SA-4.0", "GPL-3.0"])
    );
    assert_eq!(accurate["offered"], true);
    // No memory warning where this computer has enough (16 GB).
    assert!(
        a["presets"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["memory"].as_array().unwrap().is_empty()),
        "{a}"
    );
}

/// What the pack's install fetches on top of its archive (NVIDIA's CUDA libraries
/// from PyPI) counts in every preset's download; not known, it counts nothing (the
/// page names it without a figure).
#[tokio::test]
async fn the_download_counts_the_cuda_libraries_the_install_fetches() {
    let mut m = FakeMachine::new(ALL);
    m.pack_external = json!(1429 * MIB);
    let (env, _) = env_with(m);
    let a = env.send(empty(req("GET", "/setup/api/ocr"))).await.json();
    assert_eq!(a["machine"]["pack"]["external_bytes"], 1429 * MIB);
    assert_eq!(
        preset(&a, "custom")["total_bytes"],
        (614 + 23) * MIB + 1429 * MIB
    );
    let mut m = FakeMachine::new(ALL);
    m.pack_external = Value::Null;
    let (env, _) = env_with(m);
    let a = env.send(empty(req("GET", "/setup/api/ocr"))).await.json();
    assert_eq!(a["machine"]["pack"]["external_bytes"], Value::Null);
    assert_eq!(preset(&a, "custom")["total_bytes"], (614 + 23) * MIB);
    // Downloaded with the release: the pack counts.
    let mut m = FakeMachine::new(ALL);
    m.pack_source = "release";
    let (env, _) = env_with(m);
    let a = env.send(empty(req("GET", "/setup/api/ocr"))).await.json();
    assert_eq!(
        preset(&a, "custom")["total_bytes"],
        (614 + 23) * MIB + 79_400_091
    );
}

/// A build without the restricted licence classes shows their presets, but they
/// cannot be picked, and say why; a machine short of memory gets a warning on the
/// presets that need more (memory only, never speed). Models already on disk cost
/// nothing.
#[tokio::test]
async fn a_preset_this_build_cannot_run_is_shown_with_its_reason() {
    let mut machine = FakeMachine::new(&["permissive"]);
    machine.ram_mb = Some(4096);
    machine.present = vec!["ppocr-manga"];
    let (env, _) = env_with(machine);
    let a = env.send(empty(req("GET", "/setup/api/ocr"))).await.json();
    let everything = preset(&a, "handwriting");
    assert_eq!(everything["offered"], false);
    let why = everything["why_not"].as_str().unwrap();
    assert!(
        why.contains("nc-models") && why.contains("this build"),
        "{why}"
    );
    assert_eq!(preset(&a, "cpu-pair")["offered"], false);
    assert_eq!(a["default"], "custom");
    assert_eq!(preset(&a, "custom")["offered"], true);
    // paddle-manga wants 6 GB on the CPU; this computer has 4.
    let warnings = everything["memory"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0]
            .as_str()
            .unwrap()
            .starts_with("paddle-manga needs about"),
        "{warnings:?}"
    );
    assert!(
        preset(&a, "custom")["memory"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    // ppocr-manga is on disk already.
    let default = preset(&a, "custom");
    assert_eq!(default["downloads"][1]["present"], true);
    assert_eq!(default["models_bytes"], 614 * MIB);
    // Choosing it anyway is refused, and nothing is saved.
    let r = env
        .send(json_body(
            req("POST", "/setup/api/ocr"),
            json!({"preset": "handwriting"}),
        ))
        .await;
    assert_eq!(r.status, 400, "{}", r.text());
    assert!(r.json()["error"].as_str().unwrap().contains("nc-models"));
    assert!(!env.deps.core.config.read().ocr.local_processing);
}

/// Choosing a preset saves OCR on this computer with the layers `apply_preset` makes
/// from the list (the admin panel's preset does the same), then starts the install.
#[tokio::test]
async fn choosing_a_preset_saves_its_layers_and_starts_the_install() {
    let (env, machine) = env_with(FakeMachine::new(ALL));
    let before = env.deps.core.config.read().ocr.generations.clone();
    let r = env
        .send(json_body(
            req("POST", "/setup/api/ocr"),
            json!({"preset": "handwriting", "backend": "cpu"}),
        ))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    let a = r.json();
    assert_eq!(a["preset"], "handwriting");
    assert_eq!(a["started"]["installing"], true);
    assert_eq!(a["status"], status());
    let expected = presets::apply_preset(presets::preset("handwriting").unwrap(), &before).rows;
    let c = env.deps.core.config.read().clone();
    assert_eq!(c.ocr.generations, expected);
    assert_eq!(c.ocr.preset, "handwriting");
    assert!(c.ocr.local_processing);
    assert_eq!(c.ocr.backend, "cpu");
    assert_eq!(
        machine.installs.lock().as_slice(),
        &[("handwriting".to_string(), true, "cpu".to_string())]
    );
    // Saved: the file reads the same.
    let saved = bunko_core::config::load_config(Some(&env.dir.path().join("config.yaml"))).unwrap();
    assert_eq!(saved.ocr.generations, expected);
    assert_eq!(saved.ocr.preset, "handwriting");
    // Custom preserves all current recipes, also when showing its install size.
    let info = env.send(empty(req("GET", "/setup/api/ocr"))).await.json();
    assert_eq!(
        preset(&info, "custom")["downloads"],
        preset(&info, "handwriting")["downloads"]
    );
    let r = env
        .send(json_body(
            req("POST", "/setup/api/ocr"),
            json!({"preset":"custom"}),
        ))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    let c = env.deps.core.config.read().clone();
    assert_eq!(c.ocr.generations, expected);
    assert_eq!(c.ocr.preset, "custom");
    for body in [
        json!({"preset": "fastest"}),
        json!({"preset": "default", "backend": "opencl"}),
    ] {
        let r = env
            .send(json_body(req("POST", "/setup/api/ocr"), body.clone()))
            .await;
        assert_eq!(r.status, 400, "{body}: {}", r.text());
    }
}

/// Setup again over an older preset the models still hold (`light-pair`): it is
/// offered as itself, in words, and is the current choice; choosing it again keeps the
/// preset and every row (Custom would end its order by measured speed).
#[tokio::test]
async fn an_older_preset_kept_in_setup_stays_itself() {
    let (env, _machine) = env_with(FakeMachine::new(ALL));
    let rows = vec![
        bunko_core::generations::default_generation("g-1"),
        presets::layer_row("ppocr-manga", "g-2", "ppocr-manga", false),
    ];
    {
        let mut c = env.deps.core.config.write();
        c.ocr.generations = rows.clone();
        c.ocr.preset = "light-pair".into();
    }
    let info = env.send(empty(req("GET", "/setup/api/ocr"))).await.json();
    assert_eq!(info["current"], "light-pair", "{info}");
    let card = preset(&info, "light-pair");
    assert_eq!(card["legacy"], true);
    assert_eq!(card["offered"], true);
    assert!(card["label"].as_str().unwrap().ends_with("(older preset)"));
    let blurb = card["blurb"].as_str().unwrap();
    assert!(
        !blurb.chars().any(|c| c.is_ascii_digit()),
        "no figures: {blurb}"
    );
    assert_eq!(preset(&info, "custom")["offered"], true);
    let r = env
        .send(json_body(
            req("POST", "/setup/api/ocr"),
            json!({"preset": info["current"], "backend": "cpu"}),
        ))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    let c = env.deps.core.config.read().clone();
    assert_eq!(c.ocr.preset, "light-pair");
    assert_eq!(c.ocr.generations, rows);
    let saved = bunko_core::config::load_config(Some(&env.dir.path().join("config.yaml"))).unwrap();
    assert_eq!(saved.ocr.preset, "light-pair");
    assert_eq!(saved.ocr.generations, rows);
    let again = env.send(empty(req("GET", "/setup/api/ocr"))).await.json();
    assert_eq!(again["current"], "light-pair");
    // An older preset the list no longer holds is no choice: Custom is current.
    env.deps.core.config.write().ocr.generations.pop();
    let edited = env.send(empty(req("GET", "/setup/api/ocr"))).await.json();
    assert_eq!(edited["current"], "custom");
    assert!(
        edited["presets"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["id"] != "light-pair")
    );
}

/// The install's state as the page reads it (the machine's, part by part), and its
/// Retry.
#[tokio::test]
async fn the_install_status_and_its_retry() {
    let (env, machine) = env_with(FakeMachine::new(ALL));
    let r = env.send(empty(req("GET", "/setup/api/ocr/install"))).await;
    assert_eq!(r.status, 200, "{}", r.text());
    let s = r.json();
    assert_eq!(s, status());
    let part = &s["install"]["parts"][0];
    for key in [
        "id",
        "label",
        "state",
        "stage",
        "percent",
        "done_bytes",
        "total_bytes",
        "started",
    ] {
        assert!(!part[key].is_null(), "{key}");
    }
    let r = env
        .send(json_body(req("POST", "/setup/api/ocr/install"), json!({})))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(*machine.retries.lock(), 1);
}

/// The gate: another computer without the code is refused, a page of another origin
/// is refused, a cross-site form cannot post; with the code it works; once setup is
/// complete nothing answers or installs, from anywhere.
#[tokio::test]
async fn the_ocr_routes_are_gated_like_the_rest_of_the_setup() {
    let (env, machine) = env_with(FakeMachine::new(ALL));
    let code = bunko_server::accounts::normalize_code(&env.deps.setup.issue_code());
    let far = "203.0.113.10";
    let routes = [
        ("GET", "/setup/api/ocr"),
        ("POST", "/setup/api/ocr"),
        ("GET", "/setup/api/ocr/install"),
        ("POST", "/setup/api/ocr/install"),
    ];
    let request = |b: http::request::Builder, method: &str| {
        if method == "POST" {
            json_body(b, json!({"preset": "default"}))
        } else {
            empty(b)
        }
    };
    for (method, path) in routes {
        let r = env
            .send(request(from_peer(method, path, far), method))
            .await;
        assert_eq!(r.status, 403, "{method} {path}: {}", r.text());
        assert!(!r.text().contains("presets"), "{}", r.text());
        // A page of another origin on this computer.
        let r = env
            .send(request(
                req(method, path)
                    .header("host", "localhost:18100")
                    .header("origin", "http://localhost:5173"),
                method,
            ))
            .await;
        assert_eq!(r.status, 403, "{method} {path} cross-origin: {}", r.text());
        let r = env
            .send(request(
                req(method, path).header("sec-fetch-site", "cross-site"),
                method,
            ))
            .await;
        assert_eq!(r.status, 403, "{method} {path} cross-site: {}", r.text());
    }
    // A cross-site form (not JSON) cannot choose or start anything.
    for path in ["/setup/api/ocr", "/setup/api/ocr/install"] {
        let r = env
            .send(
                req("POST", path)
                    .header("content-type", "text/plain")
                    .body(axum::body::Body::from(r#"{"preset":"default"}"#))
                    .unwrap(),
            )
            .await;
        assert_eq!(r.status, 415, "{path}: {}", r.text());
    }
    assert!(machine.installs.lock().is_empty());
    assert_eq!(*machine.retries.lock(), 0);
    // The code opens them.
    let r = env
        .send(empty(
            from_peer("GET", "/setup/api/ocr", far).header("x-setup-code", code.as_str()),
        ))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    // Setup complete: refused from anywhere, and nothing is started.
    env.user("admin", "password123", Role::Admin);
    for (method, path) in routes {
        for peer in [far, "127.0.0.1"] {
            let r = env
                .send(request(from_peer(method, path, peer), method))
                .await;
            assert_eq!(r.status, 410, "{method} {path} {peer}: {}", r.text());
        }
    }
    assert!(machine.installs.lock().is_empty());
    assert_eq!(*machine.retries.lock(), 0);
}

/// A build without OCR of its own has no OCR step.
#[tokio::test]
async fn no_machine_no_ocr_step() {
    let env = Env::new();
    let r = env.send(empty(req("GET", "/setup/api/ocr"))).await;
    assert_eq!(r.status, 404, "{}", r.text());
}

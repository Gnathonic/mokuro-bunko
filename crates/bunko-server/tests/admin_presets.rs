//! OCR presets over the admin API: `POST /_admin/api/ocr/generations/preset`, the
//! `preset` / `preset_catalog` / `layer_rates` of the generations answer, and what a hand
//! edit does to the active preset.

mod admin_support;

use admin_support::{Harness, Options};
use bunko_core::Config;
use bunko_core::engines::{LicenseClass, MachineMemory};
use bunko_core::generations::Generation;
use bunko_server::admin::ocr::{BenchRequest, MachineRates, NoOcr, OcrAdmin, OcrError};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

/// `NoOcr` with the facts a preset reads set by the test.
#[derive(Default)]
struct Facts {
    classes: Option<Vec<LicenseClass>>,
    rates: Vec<MachineRates>,
    memory: Vec<(String, MachineMemory)>,
}

impl OcrAdmin for Facts {
    fn runtime_status(&self, c: &Config) -> Value {
        NoOcr.runtime_status(c)
    }
    fn processors(&self, c: &Config) -> Value {
        NoOcr.processors(c)
    }
    fn generations_payload(&self, c: &Config) -> Value {
        NoOcr.generations_payload(c)
    }
    fn generation_stats(&self, c: &Config) -> Value {
        NoOcr.generation_stats(c)
    }
    fn apply(&self, c: &Config) -> Option<Value> {
        NoOcr.apply(c)
    }
    fn derive(&self, c: &Config, spec: &Value, p: Option<&str>) -> Result<Value, OcrError> {
        NoOcr.derive(c, spec, p)
    }
    fn set_pools(
        &self,
        c: &Config,
        row: &Generation,
        processor: &str,
        pools: &Value,
    ) -> Result<Value, OcrError> {
        NoOcr.set_pools(c, row, processor, pools)
    }
    fn bench(&self, c: &Config, key: &str, r: BenchRequest) -> Result<(u16, Value), OcrError> {
        NoOcr.bench(c, key, r)
    }
    fn refresh_devices(&self) -> Value {
        NoOcr.refresh_devices()
    }
    fn license_classes(&self, c: &Config) -> Vec<LicenseClass> {
        self.classes
            .clone()
            .unwrap_or_else(|| NoOcr.license_classes(c))
    }
    fn layer_rates(&self, _c: &Config) -> Vec<MachineRates> {
        self.rates.clone()
    }
    fn machine_memory(&self, _c: &Config) -> Vec<(String, MachineMemory)> {
        self.memory.clone()
    }
}

/// The harness and its admin's token.
struct H {
    h: Harness,
    admin: String,
}

impl std::ops::Deref for H {
    type Target = Harness;
    fn deref(&self) -> &Harness {
        &self.h
    }
}

fn harness(facts: Facts, configure: Option<fn(&mut Config)>) -> H {
    let h = Harness::with(Options {
        ocr: Some(Arc::new(facts)),
        configure: configure.map(|f| Box::new(f) as admin_support::Configure),
        ..Options::default()
    });
    let admin = h.admin();
    H { h, admin }
}

async fn preset(h: &H, body: Value) -> (u16, Value) {
    let admin = &h.admin;
    let r = h
        .call(
            "POST",
            "/_admin/api/ocr/generations/preset",
            Some(admin),
            Some(body),
        )
        .await;
    (r.status.as_u16(), r.json())
}

async fn listed(h: &H) -> Value {
    h.call("GET", "/_admin/api/ocr/generations", Some(&h.admin), None)
        .await
        .json()
}

/// `(id, name, enabled, primary)` of every row, in list order.
fn rows(body: &Value) -> Vec<(String, String, bool, bool)> {
    body["generations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| {
            (
                g["id"].as_str().unwrap().to_string(),
                g["name"].as_str().unwrap().to_string(),
                g["enabled"].as_bool().unwrap(),
                g["primary"].as_bool().unwrap(),
            )
        })
        .collect()
}

fn enabled_engines(body: &Value) -> Vec<String> {
    body["generations"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|g| g["enabled"] == true)
        .map(|g| g["engine"].as_str().unwrap().to_string())
        .collect()
}

fn names(list: &Value) -> Vec<&str> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_fresh_install_is_the_default_preset() {
    let h = harness(Facts::default(), None);
    let body = listed(&h).await;
    assert_eq!(body["preset"], "default");
    let ids: Vec<&str> = body["preset_catalog"]["presets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["cpu-pair", "compare", "handwriting", "custom"]);
    let labels: Vec<_> = body["preset_catalog"]["presets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["label"].as_str().unwrap())
        .collect();
    assert_eq!(
        labels,
        ["Essential", "Comprehensive", "Everything", "Custom"]
    );
    let everything = &body["preset_catalog"]["presets"][2];
    let nar = everything["layers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["layer"] == "nar-small")
        .unwrap();
    assert_eq!(nar["detector"], "animetext-blocks");
    assert_eq!(nar["licences"], json!(["CC-BY-NC-SA-4.0", "GPL-3.0"]));
    let templates: Vec<&str> = body["preset_catalog"]["templates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["label"].as_str().unwrap())
        .collect();
    assert_eq!(
        templates,
        [
            "Balanced",
            "Japanese text blocks",
            "Fast on CPU",
            "Lightest",
            "Handwriting",
            "Display text and sound effects"
        ]
    );
    assert_eq!(body["layer_rates"]["g-1"]["text"], "not measured yet");
}

/// Each preset from a fresh install: the preview says what changes, Apply makes the
/// list hold exactly the preset's layers, saved with `ocr.preset`.
#[tokio::test]
async fn each_preset_from_a_fresh_install() {
    for (id, engines) in [
        ("default", vec!["hayai-nova"]),
        ("light-pair", vec!["hayai-nova", "ppocr-manga"]),
        (
            "compare",
            vec!["hayai-nova", "ppocr-manga", "charspot-small", "nar-small"],
        ),
        ("default-then-accurate", vec!["hayai-nova", "nar-small"]),
        (
            "everything",
            vec![
                "hayai-nova",
                "ppocr-manga",
                "charspot-small",
                "nar-small",
                "paddle-manga",
            ],
        ),
        (
            "open-licences",
            vec!["hayai-nova", "ppocr-manga", "paddle-manga"],
        ),
    ] {
        let h = harness(Facts::default(), None);
        let (status, dry) = preset(&h, json!({"preset": id, "dry_run": true})).await;
        assert_eq!(status, 200, "{dry}");
        assert_eq!(dry["dry_run"], true);
        let pv = &dry["preview"];
        assert_eq!(names(&pv["kept"]), ["hayai-nova"], "{id}");
        assert_eq!(pv["added"].as_array().unwrap().len(), engines.len() - 1);
        assert_eq!(pv["turned_off"], json!([]));
        assert_eq!(pv["primary_change"], Value::Null);
        assert_eq!(pv["order"], json!(engines), "{id}");
        // A dry run saves nothing.
        assert_eq!(h.saved_config().ocr.generations.len(), 1);
        let (status, body) = preset(&h, json!({"preset": id})).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(enabled_engines(&body), engines, "{id}");
        assert_eq!(body["preset"], id);
        let saved = h.saved_config();
        assert_eq!(saved.ocr.preset, id);
        assert_eq!(saved.ocr.generations.len(), engines.len());
        assert_eq!(listed(&h).await["preset"], id);
    }
    // The downloads of Everything: what hayai-nova does not already use.
    let h = harness(Facts::default(), None);
    let (_, dry) = preset(&h, json!({"preset": "everything", "dry_run": true})).await;
    let models: Vec<&str> = dry["preview"]["downloads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["model"].as_str().unwrap())
        .collect();
    assert_eq!(
        models,
        [
            "charspot-small",
            "animetext-blocks",
            "nar-small",
            "paddle-manga"
        ]
    );
    assert_eq!(
        dry["preview"]["downloads"][3]["size"],
        "about 3.6 GB (1.8 GB on a card in bf16/fp16)"
    );
}

/// Switching presets back and forth keeps every row's id and name, and turns rows off
/// rather than removing them.
#[tokio::test]
async fn switching_presets_keeps_ids_and_names() {
    let h = harness(Facts::default(), None);
    let (_, all) = preset(&h, json!({"preset": "everything"})).await;
    let before = rows(&all);
    assert_eq!(before.len(), 5);
    let (status, open) = preset(&h, json!({"preset": "open-licences", "dry_run": true})).await;
    assert_eq!(status, 200);
    assert_eq!(
        names(&open["preview"]["turned_off"]),
        ["charspot-small", "nar-small"]
    );
    let (_, open) = preset(&h, json!({"preset": "open-licences"})).await;
    assert_eq!(rows(&open).len(), 5, "nothing is removed");
    let (_, default) = preset(&h, json!({"preset": "default"})).await;
    assert_eq!(enabled_engines(&default), ["hayai-nova"]);
    let (_, dry) = preset(&h, json!({"preset": "everything", "dry_run": true})).await;
    assert_eq!(dry["preview"]["added"], json!([]));
    // Layers turned on again may still need their models where they never ran.
    assert_eq!(dry["preview"]["downloads"].as_array().unwrap().len(), 4);
    assert_eq!(dry["preview"]["turned_on"].as_array().unwrap().len(), 4);
    let (_, back) = preset(&h, json!({"preset": "everything"})).await;
    let mut a = rows(&back);
    let mut b = before.clone();
    a.sort();
    b.sort();
    assert_eq!(a, b);
    // The same preset again changes nothing.
    let (_, again) = preset(&h, json!({"preset": "everything", "dry_run": true})).await;
    assert_eq!(again["preview"]["changes"], false);
}

/// A list edited by hand in the editor is custom; a pools edit (tuning) is not such an
/// edit. Custom chosen in the picker keeps the list.
#[tokio::test]
async fn a_hand_edit_makes_the_list_custom() {
    let h = harness(Facts::default(), None);
    let admin = h.admin.clone();
    let (_, body) = preset(&h, json!({"preset": "default-then-accurate"})).await;
    let mut list: Vec<Value> = body["generations"].as_array().unwrap().clone();
    list[1]["pools"] = json!({"stage_workers": {"engine": 2}});
    let r = h
        .call(
            "PUT",
            "/_admin/api/ocr/generations",
            Some(&admin),
            Some(json!({"generations": list})),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(r.json()["preset"], "default-then-accurate");
    list.swap(0, 1);
    let r = h
        .call(
            "PUT",
            "/_admin/api/ocr/generations",
            Some(&admin),
            Some(json!({"generations": list})),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(r.json()["preset"], "custom");
    assert_eq!(h.saved_config().ocr.preset, "custom");
    // Custom from the picker: the list stays as it is.
    let (_, body) = preset(&h, json!({"preset": "everything"})).await;
    let before = rows(&body);
    let (status, body) = preset(&h, json!({"preset": "custom"})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["preset"], "custom");
    assert_eq!(rows(&body), before);
}

/// A preset whose models no machine of the library runs is shown but not offered, and
/// applying it is refused.
#[tokio::test]
async fn presets_follow_the_licence_classes_the_library_runs() {
    let h = harness(
        Facts {
            classes: Some(vec![LicenseClass::Permissive, LicenseClass::Gpl]),
            ..Facts::default()
        },
        None,
    );
    let body = listed(&h).await;
    let offered: Vec<(String, bool)> = body["preset_catalog"]["presets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            (
                p["id"].as_str().unwrap().to_string(),
                p["offered"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        offered,
        [
            ("cpu-pair".to_string(), false),
            ("compare".to_string(), false),
            ("handwriting".to_string(), false),
            ("custom".to_string(), true),
        ]
    );
    assert!(
        body["preset_catalog"]["presets"][2]["why_not"]
            .as_str()
            .unwrap()
            .contains("nc-models")
    );
    let fast = body["preset_catalog"]["templates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "fast-cpu")
        .unwrap();
    assert_eq!(fast["offered"], false);
    let (status, err) = preset(&h, json!({"preset": "everything"})).await;
    assert_eq!(status, 400, "{err}");
    assert!(
        err["error"].as_str().unwrap().contains("nc-models"),
        "{err}"
    );
    assert_eq!(h.saved_config().ocr.generations.len(), 1);
    let (status, _) = preset(&h, json!({"preset": "open-licences"})).await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn preset_requests_are_validated() {
    let h = harness(Facts::default(), None);
    let (status, err) = preset(&h, json!({})).await;
    assert_eq!(status, 400);
    assert_eq!(err["field"], "preset");
    let (status, err) = preset(&h, json!({"preset": "fastest"})).await;
    assert_eq!(status, 400);
    assert!(
        err["error"].as_str().unwrap().contains("handwriting"),
        "{err}"
    );
    let (status, _) = preset(&h, json!({"preset": 3})).await;
    assert_eq!(status, 400);
    let admin = h.admin.clone();
    let r = h
        .call(
            "GET",
            "/_admin/api/ocr/generations/preset",
            Some(&admin),
            None,
        )
        .await;
    assert_eq!(r.status, 404);
    assert_eq!(h.saved_config().ocr.generations.len(), 1);
}

/// A primary that is not hayai-nova: the preview says what changing it means, and the
/// preset applies only when that is confirmed.
#[tokio::test]
async fn a_primary_change_needs_a_confirmation() {
    fn paddle_primary(c: &mut Config) {
        c.ocr.generations = bunko_core::generations::parse_generation_list(&json!([
            {"id": "g-1", "name": "vl", "engine": "paddle-manga", "primary": true},
        ]))
        .unwrap()
        .rows;
        c.ocr.preset = "custom".into();
    }
    let h = harness(Facts::default(), Some(paddle_primary));
    assert_eq!(listed(&h).await["preset"], "custom");
    let (status, body) = preset(&h, json!({"preset": "open-licences"})).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["code"], "confirm_primary");
    let change = &body["preview"]["primary_change"];
    assert_eq!(change["from"]["name"], "vl");
    assert_eq!(change["from_reads_again"], true);
    let text = change["text"].as_str().unwrap();
    assert!(
        text.contains("Upgrade old OCR") && text.contains("<Volume>.vl.mokuro"),
        "{text}"
    );
    assert_eq!(h.saved_config().ocr.generations.len(), 1);
    let (status, body) = preset(
        &h,
        json!({"preset": "open-licences", "confirm_primary": true}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let r = rows(&body);
    assert!(
        r.iter()
            .any(|(id, name, on, primary)| id == "g-1" && name == "vl" && *on && !*primary)
    );
    assert!(
        r.iter()
            .any(|(_, name, on, primary)| name == "hayai-nova" && *on && *primary)
    );
}

/// The order of a preset's layers follows the measured rates (combined over the
/// machines), the primary first; the rates come labelled.
#[tokio::test]
async fn the_order_follows_measured_speed() {
    let machine = |name: &str, local: bool, rates: &[(&str, f64)]| MachineRates {
        machine: name.into(),
        local,
        rates: rates
            .iter()
            .map(|(k, v)| (k.to_string(), *v))
            .collect::<HashMap<_, _>>(),
    };
    // Ids an Everything preset gets from a fresh install: g-1 hayai-nova, g-2
    // ppocr-manga, g-3 charspot-small, g-4 nar-small, g-5 paddle-manga.
    let h = harness(
        Facts {
            rates: vec![
                machine(
                    "local",
                    true,
                    &[
                        ("g-1", 0.5),
                        ("g-2", 0.2),
                        ("g-3", 2.0),
                        ("g-5", 1.0 / 40.0),
                    ],
                ),
                machine("attic", false, &[("g-2", 0.2), ("g-4", 3.0)]),
            ],
            memory: vec![(
                "this computer".into(),
                MachineMemory {
                    ram_mb: Some(4096),
                    card_mb: None,
                    has_card: false,
                },
            )],
            ..Facts::default()
        },
        None,
    );
    let (status, body) = preset(&h, json!({"preset": "everything"})).await;
    assert_eq!(status, 200, "{body}");
    let order: Vec<String> = rows(&body).into_iter().map(|r| r.1).collect();
    assert_eq!(
        order,
        [
            "hayai-nova",
            "nar-small",
            "charspot-small",
            "ppocr-manga",
            "paddle-manga"
        ]
    );
    assert_eq!(
        body["layer_rates"]["g-5"]["text"],
        "1.5 pages/min · about 11 volumes a day"
    );
    assert_eq!(body["layer_rates"]["g-5"]["basis"], "on this computer");
    assert_eq!(
        body["layer_rates"]["g-2"]["basis"],
        "combined over 2 machines"
    );
    assert_eq!(body["layer_rates"]["g-4"]["basis"], "on attic");
    assert_eq!(body["layer_rates"]["g-2"]["local_pages_per_second"], 0.2);
    assert!(body["layer_rates"]["g-4"]["local_pages_per_second"].is_null());
    assert_eq!(body["preset_catalog"]["volume_pages"], 200.0);
    // The only hardware warning is memory: paddle-manga on a 4 GB computer.
    assert_eq!(
        body["preset_catalog"]["memory"]["paddle-manga"],
        json!(["paddle-manga needs about 6 GB of memory; this computer has 4 GB"])
    );
    assert_eq!(body["preset_catalog"]["memory"]["hayai-nova"], json!([]));
    // A warning never blocks: the preset applied.
    assert_eq!(h.saved_config().ocr.preset, "everything");
}

#[tokio::test]
async fn starter_changes_primary_only_after_confirmation() {
    let h = harness(Facts::default(), None);
    let (status, body) = preset(&h, json!({"preset":"gpu-single"})).await;
    assert_eq!(status, 409);
    assert!(
        body["preview"]["primary_change"]["text"]
            .as_str()
            .unwrap()
            .starts_with("nar-small")
    );
    let (status, body) = preset(&h, json!({"preset":"gpu-single","confirm_primary":true})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(enabled_engines(&body), ["nar-small"]);
}

/// Figures and test machines the preset picker used to show (the project's own
/// benchmark: matches out of 7,789 text boxes, times per 200 pages on the desktop they
/// were measured on), and phrases that report a measurement. The picker compares
/// presets in words and steps; its only times are the user's own computer's.
const REMOVED_FIGURES: &[&str] = &[
    // Scores and counts.
    "7,789",
    "7789",
    "7,299",
    "7299",
    "7,543",
    "7543",
    "7,584",
    "7584",
    "1,847",
    "93.71",
    "96.84",
    "97.37",
    "+244",
    "+41",
    "41 of the 246",
    "605 more",
    "196 boxes",
    // Times per 200 pages (CPU, GPU, and Paddle's own share).
    "1 min 26 s",
    "56 s",
    "1 min 54 s",
    "26 min",
    "58 min",
    "14 min",
    "32 min",
    "12 min",
    // The test devices.
    "Ryzen",
    "7950X",
    "9070",
    "RTX 4060",
    "RTX 3070",
    // Measurement phrases.
    "JMangaBench",
    "Test hardware",
    "How we measured",
    "Exact matches",
    "Extra matches",
    "in our test",
    "We tested",
    "Time estimates use",
];

/// The picker's own files: the shared cards, the admin panel's presets, both setups.
const PICKER_FILES: &[(&str, &str)] = &[
    (
        "web/_static/preset-cards.js",
        include_str!("../../../web/_static/preset-cards.js"),
    ),
    (
        "web/admin/presets.js",
        include_str!("../../../web/admin/presets.js"),
    ),
    (
        "web/setup/setup.js",
        include_str!("../../../web/setup/setup.js"),
    ),
    (
        "web/setup/reconfigure.js",
        include_str!("../../../web/setup/reconfigure.js"),
    ),
    (
        "web/setup/index.html",
        include_str!("../../../web/setup/index.html"),
    ),
];

/// A project measurement does not come back into the preset picker: not in the
/// server's catalog (blurbs a fallback card would show), not in the picker's pages,
/// and the shared card code holds no table of reference numbers (its only numbers are
/// the five steps of the relative scale and the byte units of a download size).
#[tokio::test]
async fn the_picker_shows_no_project_measurements() {
    let h = harness(Facts::default(), None);
    let body = listed(&h).await;
    let catalog = body["preset_catalog"].to_string();
    for (name, text) in [("preset_catalog", catalog.as_str())]
        .into_iter()
        .chain(PICKER_FILES.iter().copied())
    {
        for figure in REMOVED_FIGURES {
            assert!(!text.contains(figure), "{name} shows {figure:?}");
        }
    }
    let cards = PICKER_FILES[0].1;
    // Its code without comments and licence names (`GPL-3.0`) or the `&#39;` entity.
    let code: String = cards
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
        .replace("CC-BY-NC-SA-4.0", "")
        .replace("GPL-3.0", "")
        .replace("Apache-2.0", "")
        .replace("&#39;", "");
    let numbers: Vec<&str> = code
        .split(|c: char| !c.is_ascii_digit() && c != '.' && c != ',')
        .map(|t| t.trim_matches(|c| c == '.' || c == ','))
        .filter(|t| t.starts_with(|c: char| c.is_ascii_digit()))
        .collect();
    let stray: Vec<&&str> = numbers
        .iter()
        .filter(|t| !matches!(t.parse::<u32>(), Ok(0..=10 | 1024)))
        .collect();
    assert!(
        stray.is_empty(),
        "preset-cards.js holds numbers beyond its scale and units: {stray:?}"
    );
    for gone in ["benchmarks", "matchRate", "exact:"] {
        assert!(!cards.contains(gone), "preset-cards.js has {gone:?} again");
    }
}

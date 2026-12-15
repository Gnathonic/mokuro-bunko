//! OCR presets over the admin API: `POST /_admin/api/ocr/generations/preset`, the
//! `preset` / `preset_catalog` / `layer_rates` of the generations answer, and what a hand
//! edit does to the active preset.

mod admin_support;

use admin_support::{Harness, Options};
use bunko_core::Config;
use bunko_core::engines::{LicenseClass, MachineMemory};
use bunko_core::generations::Generation;
use bunko_core::presets::{RunOrderReason, project_measurement_in};
use bunko_server::admin::ocr::{
    BenchRequest, MachineRates, NoOcr, OcrAdmin, OcrError, RowRate, RunOrderFacts,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

fn ids(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// `NoOcr` with the facts a preset reads set by the test.
#[derive(Default)]
struct Facts {
    classes: Option<Vec<LicenseClass>>,
    rates: Vec<MachineRates>,
    memory: Vec<(String, MachineMemory)>,
    /// Every `ocr.preset` the scheduler was told of without a change of rows.
    told: Arc<parking_lot::Mutex<Vec<String>>>,
    /// The scheduler's own decision: the order in force and why.
    decided: Option<(Vec<String>, RunOrderReason)>,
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
    fn preset_changed(&self, c: &Config) {
        self.told.lock().push(c.ocr.preset.clone());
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
    fn run_order(&self, _c: &Config) -> RunOrderFacts {
        RunOrderFacts {
            rates: self.rates.clone(),
            decided: self.decided.clone(),
        }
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
/// edit. Custom chosen in the picker keeps the list and its configured order, and the
/// scheduler is told without the rows being applied again.
#[tokio::test]
async fn a_hand_edit_makes_the_list_custom() {
    let told = Arc::new(parking_lot::Mutex::new(Vec::new()));
    // Everything measured (the ids an Everything preset gets after the edits below):
    // nar-small (g-2) fastest.
    let rates = vec![MachineRates {
        machine: "local".into(),
        local: true,
        remembered: false,
        rates: [
            ("g-1", 1.0),
            ("g-2", 5.0),
            ("g-3", 2.0),
            ("g-4", 3.0),
            ("g-5", 0.5),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), RowRate::benchmark(*v)))
        .collect(),
    }];
    let h = harness(
        Facts {
            rates,
            told: told.clone(),
            ..Facts::default()
        },
        None,
    );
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
    assert_eq!(body["run_order"]["reason"], "measured");
    assert_eq!(body["run_order"]["ids"][0], "g-2");
    let configured = body["run_order"]["configured_ids"].clone();
    assert_ne!(body["run_order"]["ids"], configured);
    let generations = h.saved_config().ocr.generations;
    told.lock().clear();
    let (status, body) = preset(&h, json!({"preset": "custom"})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["preset"], "custom");
    assert_eq!(rows(&body), before);
    assert_eq!(h.saved_config().ocr.generations, generations);
    assert_eq!(body["run_order"]["reason"], "configured");
    assert_eq!(body["run_order"]["ids"], configured);
    assert_eq!(*told.lock(), ["custom"]);
    // The preset again, rows unchanged: told again, and fastest first again.
    let (status, body) = preset(&h, json!({"preset": "everything"})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(h.saved_config().ocr.generations, generations);
    assert_eq!(body["run_order"]["reason"], "measured");
    assert_eq!(*told.lock(), ["custom", "everything"]);
}

/// A legacy preset the list still holds is shown as itself, marked as older, and its
/// run order follows the measurements like any preset's.
#[tokio::test]
async fn a_legacy_preset_is_shown_as_itself() {
    let rates = vec![MachineRates {
        machine: "local".into(),
        local: true,
        remembered: false,
        rates: [("g-1", 1.0), ("g-2", 2.0)]
            .iter()
            .map(|(k, v)| (k.to_string(), RowRate::benchmark(*v)))
            .collect(),
    }];
    let h = harness(
        Facts {
            rates,
            ..Facts::default()
        },
        None,
    );
    let (status, body) = preset(&h, json!({"preset": "light-pair"})).await;
    assert_eq!(status, 200, "{body}");
    let body = listed(&h).await;
    assert_eq!(body["preset"], "light-pair");
    let shown: Vec<(String, bool)> = body["preset_catalog"]["presets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["id"].as_str().unwrap().to_string(), p["legacy"] == true))
        .collect();
    assert!(
        shown.contains(&("light-pair".to_string(), true)),
        "{shown:?}"
    );
    assert_eq!(shown.last().unwrap().0, "custom");
    let legacy = body["preset_catalog"]["presets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "light-pair")
        .unwrap()
        .clone();
    assert!(
        legacy["label"]
            .as_str()
            .unwrap()
            .ends_with("(older preset)")
    );
    assert_eq!(legacy["blurb"], bunko_core::presets::LEGACY_BLURB);
    assert_eq!(legacy["offered"], true);
    assert_eq!(body["run_order"]["reason"], "measured");
    assert_eq!(body["run_order"]["ids"], json!(["g-2", "g-1"]));
    // Custom from the picker: no longer listed, the configured order.
    let (_, body) = preset(&h, json!({"preset": "custom"})).await;
    let ids: Vec<&str> = body["preset_catalog"]["presets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert!(!ids.contains(&"light-pair"));
    assert_eq!(body["run_order"]["reason"], "configured");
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

/// Applying a preset saves its layers in the starting order (primary first) whatever
/// is measured; they run fastest first by the measured rates combined over the
/// machines, which the answer says apart from the configured order. The rates come
/// labelled.
#[tokio::test]
async fn the_order_follows_measured_speed() {
    let machine = |name: &str, local: bool, rates: &[(&str, f64)]| MachineRates {
        machine: name.into(),
        local,
        remembered: false,
        rates: rates
            .iter()
            .map(|(k, v)| (k.to_string(), RowRate::benchmark(*v)))
            .collect::<HashMap<_, _>>(),
    };
    // The rows are there already, turned off (as the real snapshot has them: rates
    // only ever exist for rows that exist): g-1 hayai-nova, g-2 ppocr-manga, g-3
    // charspot-small, g-4 nar-small, g-5 paddle-manga, as Everything makes them.
    fn everything_turned_off(c: &mut Config) {
        c.set_preset("everything").unwrap();
        for r in c.ocr.generations.iter_mut().filter(|r| !r.primary) {
            r.enabled = false;
        }
        c.ocr.preset = bunko_core::presets::CUSTOM.into();
    }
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
                MachineRates {
                    remembered: true,
                    ..machine("attic", false, &[("g-2", 0.2), ("g-4", 3.0)])
                },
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
        Some(everything_turned_off),
    );
    let before: Vec<(String, String, bool)> = rows(&listed(&h).await)
        .into_iter()
        .map(|(id, name, on, _)| (id, name, on))
        .collect();
    assert_eq!(
        before,
        [
            ("g-1", "hayai-nova", true),
            ("g-2", "ppocr-manga", false),
            ("g-3", "charspot-small", false),
            ("g-4", "nar-small", false),
            ("g-5", "paddle-manga", false),
        ]
        .map(|(i, e, on)| (i.to_string(), e.to_string(), on))
    );
    let (status, body) = preset(&h, json!({"preset": "everything", "dry_run": true})).await;
    assert_eq!(status, 200, "{body}");
    let run = [
        "nar-small",
        "charspot-small",
        "hayai-nova",
        "ppocr-manga",
        "paddle-manga",
    ];
    let configured = [
        "hayai-nova",
        "ppocr-manga",
        "charspot-small",
        "nar-small",
        "paddle-manga",
    ];
    assert_eq!(body["preview"]["order"], json!(run));
    assert_eq!(
        body["preview"]["order_ids"],
        json!(["g-4", "g-3", "g-1", "g-2", "g-5"])
    );
    assert_eq!(body["preview"]["primary"], "g-1");
    assert_eq!(body["preview"]["order_reason"], "measured");
    assert_eq!(body["preview"]["configured_order"], json!(configured));
    let (status, body) = preset(&h, json!({"preset": "everything"})).await;
    assert_eq!(status, 200, "{body}");
    // Saved in the starting order; run fastest first.
    let order: Vec<String> = rows(&body).into_iter().map(|r| r.1).collect();
    assert_eq!(order, configured);
    let saved: Vec<String> = h
        .saved_config()
        .ocr
        .generations
        .iter()
        .map(|g| g.name.clone())
        .collect();
    assert_eq!(saved, configured);
    assert_eq!(body["run_order"]["names"], json!(run));
    assert_eq!(body["run_order"]["reason"], "measured");
    assert_eq!(
        body["run_order"]["configured_ids"],
        json!(["g-1", "g-2", "g-3", "g-4", "g-5"])
    );
    assert_eq!(
        body["layer_rates"]["g-5"]["text"],
        "1.5 pages/min · about 11 volumes a day"
    );
    assert_eq!(body["layer_rates"]["g-5"]["basis"], "on this computer");
    assert_eq!(
        body["layer_rates"]["g-2"]["basis"],
        "combined over 2 machines, 1 not connected"
    );
    assert_eq!(
        body["layer_rates"]["g-4"]["basis"],
        "on attic (not connected)"
    );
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

/// The panel shows the scheduler's own decision, rates and order from one request,
/// when it orders these rows: within a tenth the order in force stays, as the scheduler
/// keeps it. A decision of other rows (or none) is decided afresh. Previewing the preset
/// the list already holds shows that same decision; a real change (the preset chosen
/// again from Custom) is decided afresh.
#[tokio::test]
async fn the_panel_shows_the_order_in_force() {
    let rates = |g1: f64, g2: f64| {
        vec![MachineRates {
            machine: "local".into(),
            local: true,
            remembered: false,
            rates: [("g-1", g1), ("g-2", g2)]
                .iter()
                .map(|(k, v)| (k.to_string(), RowRate::benchmark(*v)))
                .collect(),
        }]
    };
    let kept = (ids(&["g-2", "g-1"]), RunOrderReason::Measured);
    let other = (ids(&["g-2"]), RunOrderReason::Measured);
    for (decided, shown) in [
        (None, ["g-1", "g-2"]),
        (Some(kept.clone()), ["g-2", "g-1"]),
        (Some(other), ["g-1", "g-2"]),
    ] {
        let h = harness(
            Facts {
                rates: rates(2.1, 2.0),
                decided: decided.clone(),
                ..Facts::default()
            },
            None,
        );
        let (status, _) = preset(&h, json!({"preset": "light-pair"})).await;
        assert_eq!(status, 200);
        let body = listed(&h).await;
        assert_eq!(body["run_order"]["ids"], json!(shown), "{decided:?}");
        assert_eq!(body["run_order"]["reason"], "measured", "{decided:?}");
        let (_, dry) = preset(&h, json!({"preset": "light-pair", "dry_run": true})).await;
        assert_eq!(dry["preview"]["order_ids"], json!(shown), "{decided:?}");
    }
    // From Custom, the same rows: the preset chosen again is a change, decided afresh.
    let h = harness(
        Facts {
            rates: rates(2.1, 2.0),
            decided: Some(kept),
            ..Facts::default()
        },
        None,
    );
    preset(&h, json!({"preset": "light-pair"})).await;
    let (status, _) = preset(&h, json!({"preset": "custom"})).await;
    assert_eq!(status, 200);
    let (_, dry) = preset(&h, json!({"preset": "light-pair", "dry_run": true})).await;
    assert_eq!(dry["preview"]["order_ids"], json!(["g-1", "g-2"]));
}

/// An older preset whose model class no machine of the library runs any more: its card
/// says so as any other card does, and in words, no figures.
#[tokio::test]
async fn an_older_preset_says_what_it_cannot_run() {
    fn trio(c: &mut Config) {
        let p = bunko_core::presets::preset("trio").unwrap();
        c.ocr.generations = bunko_core::presets::apply_preset(p, &c.ocr.generations).rows;
        c.ocr.preset = "trio".into();
    }
    let h = harness(
        Facts {
            classes: Some(vec![LicenseClass::Permissive, LicenseClass::Gpl]),
            ..Facts::default()
        },
        Some(trio),
    );
    let body = listed(&h).await;
    assert_eq!(body["preset"], "trio");
    let card = body["preset_catalog"]["presets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "trio")
        .unwrap_or_else(|| panic!("{body}"))
        .clone();
    assert_eq!(card["legacy"], true);
    assert_eq!(card["offered"], false, "{card}");
    assert!(
        card["why_not"]
            .as_str()
            .unwrap()
            .ends_with("no machine of this library runs one"),
        "{card}"
    );
    let blurb = card["blurb"].as_str().unwrap();
    assert!(
        !blurb.chars().any(|c| c.is_ascii_digit()),
        "no figures: {blurb}"
    );
    // Applying it is refused, as its card says.
    let (status, _) = preset(&h, json!({"preset": "trio"})).await;
    assert_eq!(status, 400);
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
/// server's catalog (blurbs a fallback card would show) and not in the picker's pages
/// (bunko_core::presets::REMOVED_FROM_THE_PICKER: the removed figures, the test
/// devices, measurement phrases), and the shared card code holds no table of reference
/// numbers.
#[tokio::test]
async fn the_picker_shows_no_project_measurements() {
    let h = harness(Facts::default(), None);
    let body = listed(&h).await;
    let catalog = body["preset_catalog"].to_string();
    for (name, text) in [("preset_catalog", catalog.as_str())]
        .into_iter()
        .chain(PICKER_FILES.iter().copied())
    {
        assert_eq!(project_measurement_in(text), None, "{name}");
    }
    let cards = PICKER_FILES[0].1;
    for gone in ["benchmarks", "matchRate", "exact:"] {
        assert!(!cards.contains(gone), "preset-cards.js has {gone:?} again");
    }
}

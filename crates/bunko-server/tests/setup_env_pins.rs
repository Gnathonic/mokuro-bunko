//! Setup answers that `MOKURO_*` variables pin, and `MOKURO_ADMIN_PASSWORD` leaving the
//! environment. One test: it sets process variables, which no other test may see.

// Fixtures are set up with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

mod accounts_support;

use accounts_support::*;
use serde_json::json;

fn simple_body() -> serde_json::Value {
    json!({"purpose": "simple",
           "admin": {"username": "admin", "password": ""},
           "library": {"serve_readers": false},
           "ocr": {"on": true}})
}

#[derive(Default)]
struct Machine;

impl bunko_server::machine::Machine for Machine {
    fn overview(&self) -> serde_json::Value {
        json!({})
    }
    fn setup_options(&self) -> serde_json::Value {
        json!({"default_on": true, "choices": [{"id": "auto"}]})
    }
    fn backend_locked(&self) -> Option<String> {
        None
    }
    fn ocr_changed(&self, _: &bunko_core::Config, _: bool, _: bool) -> serde_json::Value {
        json!({})
    }
    fn install(&self, _: bool) -> Result<serde_json::Value, String> {
        Ok(json!({}))
    }
    fn remove(&self) -> Result<serde_json::Value, String> {
        Ok(json!({}))
    }
    fn start_job(&self, _: &str, _: Option<&str>) -> Result<serde_json::Value, String> {
        Err("no".into())
    }
    fn job(&self, _: u64, _: u64) -> Option<serde_json::Value> {
        None
    }
    fn logs(&self, _: usize) -> serde_json::Value {
        json!({})
    }
}

/// The simple setup from this computer with a variable set: its answer as the
/// environment makes it.
async fn simple_here(edit: impl FnOnce(&mut bunko_core::Config)) -> (Env, Resp, Resp) {
    let mut env = Env::with_config(edit);
    env.deps.machine = Some(std::sync::Arc::new(Machine));
    let options = env
        .send(empty(
            req("GET", "/setup/api/options").header("host", "localhost:18100"),
        ))
        .await;
    let r = env
        .send(json_body(
            req("POST", "/setup/api/complete").header("host", "localhost:18100"),
            simple_body(),
        ))
        .await;
    (env, options, r)
}

#[tokio::test(flavor = "current_thread")]
async fn pinned_answers_and_the_admin_password_variable() {
    // MOKURO_REGISTRATION_MODE other than disabled: registration opens at the next
    // start, so the simple setup asks for a password, and says why.
    // SAFETY: the only test of this binary, on one thread.
    unsafe { std::env::set_var("MOKURO_REGISTRATION_MODE", "self") };
    let (env, options, r) = simple_here(|c| c.registration.mode = "self".into()).await;
    assert_eq!(
        options.json()["simple"]["passwordless"],
        false,
        "{}",
        options.text()
    );
    assert!(
        options.json()["simple"]["password_reason"]
            .as_str()
            .unwrap()
            .contains("MOKURO_REGISTRATION_MODE"),
        "{}",
        options.text()
    );
    assert_eq!(
        (r.status, r.json()),
        (400, json!({"error": "Password is required"}))
    );
    assert!(env.db.list_users(None).unwrap().is_empty());
    // Pinned to disabled: nothing to fear.
    unsafe { std::env::set_var("MOKURO_REGISTRATION_MODE", "disabled") };
    let (_, options, r) = simple_here(|c| c.registration.mode = "disabled".into()).await;
    assert_eq!(
        options.json()["simple"]["passwordless"],
        true,
        "{}",
        options.text()
    );
    assert_eq!(r.status, 201, "{}", r.text());
    // The variable names the mode at every start: a config that cannot be saved does not
    // hold hosting up.
    let env = Env::with_config(|c| c.registration.mode = "disabled".into());
    std::fs::create_dir(env.dir.path().join("config.yaml.tmp")).unwrap();
    let r = env
        .send(json_body(
            req("POST", "/setup/api/complete"),
            json!({"purpose": "host",
                   "admin": {"username": "admin", "password": "password123"},
                   "library": {"serve_readers": true},
                   "registration": {"mode": "invite"}}),
        ))
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    // It says nothing about readers: that answer is the file's to keep.
    let env = Env::with_config(|c| c.registration.mode = "disabled".into());
    std::fs::create_dir(env.dir.path().join("config.yaml.tmp")).unwrap();
    let no_readers = || {
        json_body(
            req("POST", "/setup/api/complete"),
            json!({"purpose": "host",
                   "admin": {"username": "admin", "password": "password123"},
                   "library": {"serve_readers": false},
                   "registration": {"mode": "disabled"}}),
        )
    };
    let r = env.send(no_readers()).await;
    assert_eq!(r.status, 500, "{}", r.text());
    assert!(
        r.text().contains("or set MOKURO_SERVE_READERS,"),
        "{}",
        r.text()
    );
    // With both variables set, as the error says, setup finishes.
    unsafe { std::env::set_var("MOKURO_SERVE_READERS", "false") };
    env.config().server.serve_readers = false;
    let r = env.send(no_readers()).await;
    assert_eq!(r.status, 201, "{}", r.text());
    unsafe { std::env::remove_var("MOKURO_SERVE_READERS") };
    unsafe { std::env::remove_var("MOKURO_REGISTRATION_MODE") };

    // MOKURO_SERVE_READERS=true serves readers whatever the answer.
    unsafe { std::env::set_var("MOKURO_SERVE_READERS", "true") };
    let (_, options, r) = simple_here(|c| c.server.serve_readers = true).await;
    assert_eq!(options.json()["simple"]["passwordless"], false);
    assert!(
        options.json()["simple"]["password_reason"]
            .as_str()
            .unwrap()
            .contains("MOKURO_SERVE_READERS")
    );
    assert_eq!(r.status, 400, "{}", r.text());
    unsafe { std::env::remove_var("MOKURO_SERVE_READERS") };

    // MOKURO_ADMIN_PASSWORD leaves the environment (children and the re-exec do not
    // inherit it) and is still used.
    unsafe { std::env::set_var("MOKURO_ADMIN_PASSWORD", "from-the-env-1") };
    unsafe { bunko_server::accounts::take_admin_password_env() };
    assert!(std::env::var_os("MOKURO_ADMIN_PASSWORD").is_none());
    let found = bunko_server::accounts::SetupEnv::from_process();
    assert_eq!(found.admin_password.as_deref(), Some("from-the-env-1"));
    assert!(!format!("{found:?}").contains("from-the-env-1"));
}

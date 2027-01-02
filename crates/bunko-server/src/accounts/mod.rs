//! User-facing account pages and APIs: login + tokens, registration, the account page,
//! the first-run setup wizard and the home page (0.5.2 `login/`, `registration/`,
//! `account/`, `setup/`, `home/` WSGI layers).
//!
//! All of these sit OUTSIDE the WebDAV auth gate in 0.5.2 and authenticate requests
//! themselves; the login endpoints count failures in `core.login_limiter`, never in the
//! WebDAV limiter.
//!
//! Wiring (orchestrator):
//! - `router(deps)` serves every route except `GET /`.
//! - `GET /` is decided per request (setup redirect, catalog redirect, home page for
//!   browsers, otherwise WebDAV). Apply [`root_middleware`] as an outer layer of the
//!   app (it must see requests that end up in the WebDAV fallback), or call
//!   [`root_response`] from the fallback yourself.
//! - Methods 0.5.2 let fall through to WebDAV on these paths (e.g. `PUT /login/x`) get
//!   axum's 405 unless the app sets `Router::method_not_allowed_fallback`; routes whose
//!   0.5.2 answer is a JSON 405 (`/api/health`, `/api/stats`, `/api/register*`) carry
//!   their own fallback and are unaffected.

mod account;
mod home;
pub mod local;
mod login;
mod registration;
mod setup;
mod util;

pub use account::format_reading_time;
pub use home::{HealthSource, LibraryCounts, is_browser_request, root_middleware, root_response};
pub use setup::{
    ATTEMPTS_PER_IP, DRAFT_FILE, LEGACY_TOKEN_FILE, PURPOSE_FILE, REMOTE_NEEDS_CODE, ROTATE_AFTER,
    SESSION_COOKIE, SETUP_CODE_HEADER, SetupEnv, SetupFlag, normalize_code, remove_legacy_token,
    store_purpose, stored_purpose, take_admin_password_env,
};
pub(crate) use util::json_error;

use crate::core::Core;
use axum::Router;
use axum::extract::FromRef;
use bunko_db::Database;
use std::sync::Arc;

/// `(username, client_ip)`: a processor's token request was refused (0.5.2
/// `on_processor_login_refused`, fed to the processor registry's failed-login list).
pub type ProcessorLoginRefused = Arc<dyn Fn(&str, &str) + Send + Sync>;
/// `(username, reason)`: cut off every processor connected with this account now.
pub type DropProcessorAccount = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Optional callbacks into services this module does not own.
#[derive(Clone, Default)]
pub struct AccountHooks {
    pub on_processor_login_refused: Option<ProcessorLoginRefused>,
    /// Called after a self-service password change or account deletion. 0.5.2 left
    /// this to the processor API's heartbeat re-check; calling it here cuts a revoked
    /// processor off at once.
    pub drop_processor_account: Option<DropProcessorAccount>,
}

/// What the account/login/registration/setup/home routes need.
#[derive(Clone)]
pub struct AccountsDeps {
    pub core: Core,
    pub db: Arc<Database>,
    pub hooks: AccountHooks,
    /// Library volume counts for `/api/stats` and `/api/health` (the library index).
    /// `None` reports `library_status: "unavailable"` and zero/null counts.
    pub library: Option<Arc<dyn LibraryCounts>>,
    /// The `ocr` block of `/api/health`. `None` reports 0.5.2's no-OCR shape
    /// (`{"backend":"skip","worker_alive":null,"pending":null,"failed":0}`).
    pub health: Option<Arc<dyn HealthSource>>,
    /// First-run state shared by the router and [`root_middleware`]: clone the deps
    /// (not rebuild them) so both see the same flag.
    pub setup: SetupFlag,
    /// The machine (the setup's OCR step); `None`: the setup has no OCR step.
    pub machine: Option<Arc<dyn crate::machine::Machine>>,
    /// Started when the setup turns Dynamic DNS on.
    pub dyndns: Option<crate::ops::dyndns::DynDnsService>,
    /// Restart the server (the setup turned HTTPS on, or connected a cloud library).
    pub restart: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Where the library lives: the setup wizard's Connect and Check (0.8 §11).
    pub storage: Option<Arc<crate::storage::StorageControl>>,
    /// What the process environment fixes for the setup ([`SetupEnv::from_process`]
    /// in the server; empty here).
    pub setup_env: SetupEnv,
}

impl AccountsDeps {
    /// Deps with no hooks or optional sources, and a setup flag of their own (the
    /// server passes its [`crate::app::Services::setup`]).
    pub fn new(core: Core, db: Arc<Database>) -> Self {
        let storage = Some(crate::storage::StorageControl::for_core(&core, None));
        AccountsDeps {
            core,
            db,
            hooks: AccountHooks::default(),
            library: None,
            health: None,
            setup: SetupFlag::default(),
            machine: None,
            dyndns: None,
            restart: None,
            storage,
            setup_env: SetupEnv::default(),
        }
    }
}

impl FromRef<AccountsDeps> for Core {
    fn from_ref(d: &AccountsDeps) -> Core {
        d.core.clone()
    }
}

/// The setup wizard's routes alone: what the desktop app's pages serve of this module
/// (`crate::app::app_pages`). Its owner signs in through the control channel, so no
/// login, account or registration route.
pub fn app_router(deps: AccountsDeps) -> Router {
    setup::routes().with_state(deps)
}

/// Every route of this module except `GET /` (see the module docs).
pub fn router(deps: AccountsDeps) -> Router {
    Router::new()
        .merge(login::routes())
        .merge(account::routes())
        .merge(registration::routes())
        .merge(setup::routes())
        .merge(home::routes())
        .with_state(deps)
}

//! `GET /api/status` and the tunnel / DynDNS wrappers (spec db-auth-admin §18.7, §18.9).

use super::{AdminState, ApiRequest, blocking, error, internal, ok};
use axum::response::Response;
use bunko_db::UserStatus;
use serde_json::{Map, Value, json};

/// `shutil.disk_usage`: (total, used, free); zeros when the path cannot be asked.
// unmounted: statvfs measures the storage disk, not the library store (a remote
// store's `capacity()` arrives in M2).
fn disk_usage(path: &std::path::Path) -> (u64, u64, u64) {
    match fs4::statvfs(path) {
        Ok(st) => {
            let total = st.total_space();
            (
                total,
                total.saturating_sub(st.free_space()),
                st.available_space(),
            )
        }
        Err(_) => (0, 0, 0),
    }
}

/// The `library.storage` block: the cloud store's status (or a library on this disk),
/// with the sign-in in progress.
pub fn storage_block(storage: &crate::storage::StorageControl) -> Value {
    storage.status_json()
}

pub(super) async fn status(s: &AdminState, req: &ApiRequest) -> Response {
    let uptime = s.core().started_at.elapsed().as_secs_f64();
    let (host, port, base, serve_readers) = {
        let c = s.core().config.read();
        (
            c.server.host.clone(),
            c.server.port,
            c.storage.base_path.clone(),
            c.server.serve_readers,
        )
    };
    let local_only = crate::accounts::local::local_only(s.core());
    let in_app = req.ctx.identity.in_app;
    let actor = req.actor().filter(|_| !in_app);
    // A cloud library's root is its store's synthetic mount point (0.8).
    let library = s.core().layout.library();
    let storage = s.storage_control.clone();
    let db = s.db();
    let result = blocking(move || -> Result<Value, bunko_db::DbError> {
        // The signed-in admin has no password (a local-only server's, `accounts::local`);
        // the desktop app's owner has no account: readers then need an admin with one.
        let passwordless = match &actor {
            Some(name) => db.passwordless_user(name)?.is_some(),
            None if in_app => !crate::accounts::local::admin_with_password(&db)?,
            None => false,
        };
        let users = db.list_users(None)?;
        let user_count = users
            .iter()
            .filter(|u| u.status != UserStatus::Deleted)
            .count();
        let storage_path = std::path::absolute(&base).unwrap_or(base);
        let (disk_total, disk_used, disk_free) = disk_usage(&storage_path);
        let memory = crate::analytics::host::read();
        // Series folders: the immediate directories of the library (0.5.2 counts these
        // as "volumes"), not a cloud root owner's reading history.
        let volume_count = bunko_store::fs::read_dir(&library)
            .map(|it| {
                it.filter_map(Result::ok)
                    .filter(|e| {
                        !bunko_core::reader_tree::is_per_user_root_name(
                            &e.file_name().to_string_lossy(),
                        ) && bunko_store::fs::is_dir(e.path())
                    })
                    .count()
            })
            .unwrap_or(0);
        Ok(json!({
            "uptime": uptime,
            "host": host,
            "port": port,
            "storage_path": storage_path.to_string_lossy(),
            "disk_total": disk_total,
            "disk_used": disk_used,
            "disk_free": disk_free,
            "user_count": user_count,
            "volume_count": volume_count,
            "stats": {},
            // 0.7: the running version (the panel's footer).
            "version": bunko_core::VERSION,
            // 0.8: the server process's memory: what the system counts, and what the
            // server has allocated and not freed (null where not known). The first also
            // holds what the allocator keeps for reuse; only growth of the second is
            // growth of what the server holds on to.
            "memory": {
                "rss_bytes": memory.rss,
                "heap_live_bytes": bunko_core::mem::heap_live(),
            },
            // 0.8: where the library lives (spec §11, the Storage panel).
            "library": {"storage": storage_block(&storage)},
            // What the panel shows: without readers, the tabs of an install that
            // hosts none. Turning readers on asks a passwordless admin for a password,
            // and says readers elsewhere need the server on the network.
            "panel": {
                "serve_readers": serve_readers,
                "local_only": local_only,
                "has_password": !passwordless,
                // Shown in the desktop app (admin.in_app): no account is signed in, and
                // turning readers on opens the network port (with an admin account).
                "in_app": in_app,
            },
        }))
    })
    .await;
    match result {
        Ok(Ok(body)) => ok(body),
        Ok(Err(e)) => internal("database error", e),
        Err(r) => r,
    }
}

/// `{"success": true, **status}`.
fn success_with(status: Value) -> Value {
    let mut m = Map::new();
    m.insert("success".into(), json!(true));
    if let Value::Object(st) = status {
        m.extend(st);
    }
    Value::Object(m)
}

pub(super) fn tunnel_status(s: &AdminState) -> Response {
    match &s.deps.tunnel {
        None => ok(json!({"running": false, "url": null, "available": false})),
        Some(t) => ok(t.status()),
    }
}

pub(super) fn tunnel_start(s: &AdminState) -> Response {
    let Some(t) = &s.deps.tunnel else {
        return error(500, "Tunnel service not available");
    };
    let (port, https) = {
        let c = s.core().config.read();
        (c.server.port, c.ssl.enabled)
    };
    match t.start(port, https) {
        Ok(()) => ok(success_with(t.status())),
        Err(e) => error(400, e),
    }
}

pub(super) async fn tunnel_stop(s: &AdminState) -> Response {
    let Some(t) = &s.deps.tunnel else {
        return error(500, "Tunnel service not available");
    };
    t.stop().await;
    ok(success_with(t.status()))
}

pub(super) fn dyndns_status(s: &AdminState) -> Response {
    match &s.deps.dyndns {
        None => ok(json!({"enabled": false, "running": false})),
        Some(d) => ok(d.status()),
    }
}

pub(super) fn dyndns_start(s: &AdminState) -> Response {
    let Some(d) = &s.deps.dyndns else {
        return error(500, "DynDNS service not available");
    };
    d.start();
    ok(success_with(d.status()))
}

pub(super) fn dyndns_stop(s: &AdminState) -> Response {
    let Some(d) = &s.deps.dyndns else {
        return error(500, "DynDNS service not available");
    };
    d.stop();
    ok(success_with(d.status()))
}

pub(super) async fn dyndns_test(s: &AdminState) -> Response {
    let Some(d) = &s.deps.dyndns else {
        return error(500, "DynDNS service not available");
    };
    ok(d.update_now().await)
}

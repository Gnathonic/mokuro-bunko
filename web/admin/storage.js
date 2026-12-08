// The Storage tab (0.8 §11): where the library lives and how its store is doing,
// from `/_admin/api/storage` (the same block as `/api/status` → library.storage).
// Actions: Connect (one button; the server picks the sign-in flow: the browser here,
// a code, or for OneDrive elsewhere the address the browser ends on, pasted), the account
// choice, "Create it?", Sign in again, Change pairing (a Disconnect, then a Connect
// with the other reader), Disconnect (Wait / Export / Discard), Take over, readers,
// "Keep this copy" / "Keep that copy" of a blocked case merge; "Recent merges".
// A library in a folder you choose (Local folder) connects like a cloud one, with a
// typed path or, for an admin on this machine, Browse… (`/_admin/api/fs`).
// Nothing here ever sees a token or a password beyond the form it was typed into.
'use strict';

let storageTimer = null;
let storageState = null;
let storageUsersLoaded = false;

const STORAGE_NAMES = {
    local: 'This computer', folder: 'Local folder', gdrive: 'Google Drive', onedrive: 'OneDrive', mega: 'MEGA', webdav: 'WebDAV server',
};

// "Disconnect the …": the provider as a sentence names it.
function stTheLibrary(st) {
    return st.backend === 'folder' ? 'library folder' : (st.provider || 'cloud') + ' library';
}

function stEl(id) { return document.getElementById(id); }

function stText(id, text) {
    const el = stEl(id);
    if (el) el.textContent = text == null || text === '' ? '-' : String(text);
}

function stPairing(p) {
    if (p === 'release') return 'reader.mokuro.app (release)';
    if (p === 'beta') return 'Mokuro Reader beta';
    if (p && p.startsWith('custom:')) return 'custom (' + p.slice(7) + ')';
    return p || '';
}

function stAgo(unixSeconds) {
    if (!unixSeconds) return '';
    const s = Math.max(0, Math.round(Date.now() / 1000 - unixSeconds));
    if (s < 60) return 'just now';
    if (s < 3600) return Math.round(s / 60) + ' min ago';
    if (s < 86400) return Math.round(s / 3600) + ' h ago';
    return Math.round(s / 86400) + ' days ago';
}

function stHealth(st) {
    const h = st.health || {};
    switch (h.state) {
        case 'online': return 'In sync' + (st.synced_at ? ' (checked ' + stAgo(st.synced_at) + ')' : '');
        case 'syncing': return 'Syncing' + (h.total ? ' ' + h.done + '/' + h.total : h.done ? ' (' + h.done + ' listed)' : '');
        case 'degraded': return 'Slowed down by the provider, until ' + new Date(h.retry_at * 1000).toLocaleTimeString();
        case 'offline': return 'Offline: retrying' + (st.synced_at ? ' (last in sync ' + stAgo(st.synced_at) + ')' : '');
        case 'needs-reauth': return st.connected ? 'Needs sign-in' : 'Not connected';
        case 'blocked': return 'Paused: ' + (h.reason || 'quota');
        case 'suspect': return 'Holding removals (many files disappeared at once)';
        case 'lease-held': return (h.by || 'Another Bunko') + ' is using this library';
        default: return h.state || '-';
    }
}

// How long ago an ISO time was, as "5 min", "2 h", "3 days" ("less than a minute").
function stSince(iso) {
    const t = Date.parse(iso || '');
    if (!Number.isFinite(t)) return 'a while';
    const s = Math.max(0, Math.round((Date.now() - t) / 1000));
    if (s < 60) return 'less than a minute';
    if (s < 3600) return Math.round(s / 60) + ' min';
    if (s < 86400) return Math.round(s / 3600) + ' h';
    return Math.round(s / 86400) + ' days';
}

// The other Bunko the lease question is about (its instance id), for "Leave it to".
let storageLeaseOther = null;

// Another Bunko holds the library (`standby`), or took it from this one (`lost`): ask
// which one should look after it, worded by who the other one seems to be (`kind`).
function renderLeaseAsk(lease) {
    const h = lease.holder || {};
    const ask = (lease.state === 'standby' || lease.state === 'lost') && lease.ask !== false;
    stEl('sl-ask').hidden = !ask;
    storageLeaseOther = ask ? h.instance_id : null;
    if (!ask) return;
    const name = h.name || 'another Bunko';
    const use = stEl('sl-use');
    const leave = stEl('sl-leave');
    const hint = stEl('sl-ask-hint');
    if (lease.state === 'lost') {
        stText('sl-ask-title', 'Another Bunko took over this library');
        stText('sl-ask-text', '"' + name + '" took over this library ' + stSince(h.claimed_at) + ' ago. This Bunko has stopped writing to it.');
        use.textContent = 'Take it back';
    } else {
        stText('sl-ask-title', 'Another Bunko is using this library');
        stText('sl-ask-text', '"' + name + '" last checked in ' + stSince(h.last_seen) + ' ago. Only one Bunko can look after a library at a time.');
        use.textContent = 'Use this computer instead';
    }
    leave.textContent = 'Leave it to ' + name;
    // `earlier-install` rests on a name and `own-copy` on a copied id: either can be
    // another Bunko that is running, so the page says when to choose this computer and
    // marks neither answer as the likelier one. Another computer's Bunko is most
    // likely right to keep the library.
    const mine = lease.kind === 'earlier-install' || lease.kind === 'own-copy';
    const choose = ', choose \u201c' + use.textContent + '\u201d.';
    hint.hidden = !mine;
    hint.textContent = lease.kind === 'earlier-install'
        ? 'If that was this computer before a reinstall' + choose
        : lease.kind === 'own-copy' ? "If this Bunko's data was restored from a backup" + choose : '';
    use.className = 'btn btn--sm btn--secondary';
    leave.className = 'btn btn--sm ' + (mine ? 'btn--secondary' : 'btn--primary');
    const actions = stEl('sl-ask-actions');
    if (mine) actions.replaceChildren(use, leave);
    else actions.replaceChildren(leave, use);
}

// How often the feed asks the provider for changes, and why (0.8 §5.3).
const POLL_BECAUSE = { ocr: 'OCR running', bridge: 'reader requests through Bunko', reader: 'reader changes in the cloud' };
function stPoll(p) {
    if (!p) return '';
    if (p.push) return ' (the provider pushes its changes)';
    const s = p.every_s;
    const every = s >= 60 && s % 60 === 0 ? (s / 60) + ' min' : s + ' s';
    const why = (p.because || []).map((b) => POLL_BECAUSE[b]).filter(Boolean);
    return ' · checks every ' + every + ' (' + (why.length ? why.join(', ') : p.active ? 'active' : 'idle') + ')';
}

function startStoragePolling() {
    stopStoragePolling();
    const tick = async () => {
        await loadStorage();
        const busy = storageState && storageState.connect && ['starting', 'browser', 'paste', 'code', 'checking'].includes(storageState.connect.state);
        storageTimer = setTimeout(tick, busy ? 1500 : 10000);
    };
    storageTimer = setTimeout(tick, 1500);
}

function stopStoragePolling() {
    if (storageTimer) clearTimeout(storageTimer);
    storageTimer = null;
}

async function loadStorage() {
    let st;
    try {
        st = await apiGet('/storage');
    } catch (err) {
        if (err.status !== 404) showToast('Storage: ' + err.message, 'error');
        return;
    }
    storageState = st;
    const cloud = st.backend !== 'local';
    const folder = st.backend === 'folder';
    stText('st-provider', STORAGE_NAMES[st.backend] || st.provider);
    // A library folder has no account: its path is the Folder row.
    stEl('st-account-row').hidden = folder;
    stText('st-account', cloud ? (st.account || 'not signed in') : '');
    stText('st-folder', folder ? (st.path || st.account) : st.folder);
    stEl('st-pairing-row').hidden = !st.pairing;
    stText('st-pairing', stPairing(st.pairing) + (st.pairing_change ? ' — configured ' + stPairing(st.pairing_change.configured) + ', connected ' + stPairing(st.pairing_change.connected) : ''));
    stText('st-health', stHealth(st));
    const sync = st.sync;
    stText('st-sync', st.engine === 'steady' ? 'Up to date' + stPoll(st.poll) : st.engine === 'full-sync' && sync
        ? 'First sync: ' + (sync.total ? sync.done + ' of ' + sync.total : sync.done + ' listed') : st.engine || '-');
    stEl('st-store-row').hidden = !st.store_id;
    stText('st-store', st.store_id);
    const q = st.quota;
    stEl('st-quota-row').hidden = !q || q.total == null;
    if (q && q.total != null) stText('st-quota', formatBytes(q.used) + ' of ' + formatBytes(q.total) + ' (' + formatBytes(q.available) + ' free)');
    // Problems (storage-*).
    const box = stEl('storage-problems');
    box.replaceChildren(...(st.problems || []).map((p) => {
        const el = document.createElement('div');
        el.className = 'alert ' + (p.severity === 'fail' ? 'alert--error' : 'alert--warning') + ' mb-3';
        el.textContent = p.text + (p.hint ? ' — ' + p.hint : '');
        return el;
    }));
    stEl('storage-restart').hidden = !st.restart_pending;
    // Actions.
    const needsAuth = cloud && st.health && st.health.state === 'needs-reauth';
    stEl('st-reauth').hidden = !needsAuth || !!st.pairing_change;
    stEl('st-disconnect').hidden = !cloud;
    stEl('st-pairing-change').hidden = !(st.backend === 'gdrive' && st.pairing && !st.pairing.startsWith('custom'));
    stEl('st-change').textContent = cloud ? 'Use another library…' : 'Keep the library in a folder or the cloud…';
    // Readers. The panel's tabs follow the server (a change made elsewhere too).
    stEl('sr-serve').checked = !!st.serve_readers;
    if (typeof hostsReaders === 'function' && hostsReaders() !== !!st.serve_readers) setPanelMode(!!st.serve_readers);
    stEl('sr-progress-row').hidden = !(cloud && st.serve_readers);
    if (cloud && st.serve_readers) await loadStorageUsers(st.progress_user);
    // Outbox, caches, conflicts.
    const ob = st.outbox;
    stEl('storage-outbox').hidden = !ob;
    if (ob) {
        // Folded away without readers, unless something in it needs attention
        // (the server's `attention`: a conflict, a failed upload, or one held for
        // another reason than the library's first claim, which every upload waits for).
        stFoldAttention('storage-outbox-fold', 'so-badge', typeof ob.attention === 'boolean' ? ob.attention
            : (st.conflicts || []).length > 0 || (ob.held || 0) > 0 || (ob.failed || 0) > 0);
        stText('so-owed', ob.owed + (ob.uploading ? ' (' + ob.uploading + ' uploading now)' : ''));
        stText('so-oldest', ob.oldest ? ob.oldest.path + ' (' + ob.oldest.state.toLowerCase() + ', ' + ob.oldest.attempts + ' tries)' : '');
        stText('so-error', ob.last_error);
        stText('so-held', ob.held + ' / ' + ob.failed);
        const why = stEl('so-held-why');
        why.textContent = ob.held_because || '';
        why.hidden = !ob.held_because;
        const ops = stEl('so-ops');
        ops.replaceChildren(...[...(ob.failed_ops || []), ...(ob.held_ops || [])].slice(0, 20).map((o) => {
            const li = document.createElement('li');
            li.textContent = o.state + ' ' + o.path + (o.last_error ? ': ' + o.last_error : '');
            return li;
        }));
        const c = st.cache || {};
        stText('so-cache', (c.blobs || 0) + ' small files (' + formatBytes(c.blob_bytes || 0) + '), ' + (c.zipdirs || 0) + ' archive directories');
        stText('so-spool', (c.spools || 0) + ' archives (' + formatBytes(c.spool_bytes || 0) + ')');
        const sub = st.submissions || {};
        stText('so-submissions', sub.waiting || 0);
        const conflicts = st.conflicts || [];
        stEl('so-conflicts-none').hidden = conflicts.length > 0;
        stEl('so-conflicts-hint').hidden = conflicts.length === 0;
        stEl('so-conflicts').replaceChildren(...conflicts.map((k) => {
            const li = document.createElement('li');
            li.textContent = k.kind + ': ' + k.path + (k.detail ? ' — ' + k.detail : '');
            if (k.resolvable) {
                const row = document.createElement('div');
                row.className = 'connectivity-section__actions';
                const keep = (choice, paths) => {
                    const b = document.createElement('button');
                    b.className = 'btn btn--secondary btn--sm';
                    b.textContent = (choice === 'this' ? 'Keep this copy' : 'Keep that copy') + ' (' + paths.join(', ') + ')';
                    b.onclick = () => storageKeepCopy(k, choice);
                    return b;
                };
                row.append(keep('this', k.this || []), keep('that', k.that || []));
                li.appendChild(row);
            }
            return li;
        }));
        const merges = st.recent_merges || [];
        stEl('so-merges-none').hidden = merges.length > 0;
        stEl('so-merges').replaceChildren(...merges.map((m) => {
            const li = document.createElement('li');
            const when = stAgo((m.finished_at || m.created_at) / 1000);
            const what = m.origin === 'admin' ? 'Kept one copy in ' + m.winner
                : m.origin === 'dedup' ? 'Merged duplicate folders: ' + (m.winner || 'library root')
                : (m.losers || []).join(', ') + ' → ' + m.winner;
            const counts = m.moved + ' moved, ' + m.trashed + ' to the trash' + (m.blocked ? ', ' + m.blocked + ' left (see Conflicts)' : '');
            li.textContent = what + ': ' + (m.state === 'done' ? counts : 'in progress (' + counts + ')') + (when ? ' · ' + when : '');
            return li;
        }));
    }
    // Lease.
    const lease = st.lease;
    stEl('storage-lease').hidden = !lease;
    if (lease) {
        const asking = ['standby', 'lost'].includes(lease.state) && lease.ask !== false;
        stFoldAttention('storage-lease-fold', 'sl-badge', asking || lease.state === 'heartbeat-failed');
        stText('sl-state', {
            'not-started': 'Starts after the first sync',
            claiming: 'Claiming: uploads wait a moment',
            held: 'Held by this Bunko',
            standby: 'Another Bunko is using this library: this one writes nothing to it',
            lost: 'Taken over by another Bunko: this one writes nothing to it',
            'heartbeat-failed': 'Heartbeat failed, retrying' + (lease.error ? ': ' + lease.error : ''),
            released: 'Released',
        }[lease.state] || lease.state);
        const h = lease.holder || {};
        stText('sl-holder', h.ours ? 'this Bunko' : (h.name || h.instance_id || ''));
        stText('sl-epoch', h.epoch);
        stText('sl-seen', h.last_seen);
        renderLeaseAsk(lease);
        // Left to the other Bunko: no question, but it can still be taken over here.
        stEl('sl-takeover').hidden = !lease.can_take_over || asking;
        const from = lease.state === 'held' ? lease.took_over_from : null;
        stEl('sl-notice').hidden = !from;
        if (from) {
            const when = Date.parse(from.last_seen || '');
            stText('sl-notice', 'Took over from "' + (from.name || from.instance_id) + '", last seen '
                + (Number.isFinite(when) ? new Date(when).toLocaleString() : 'a while ago') + '.');
        }
    }
    renderStorageConnect(st.connect || {}, st);
}

// A folded card that needs attention shows a badge on its title and opens once,
// when the need appears (closing it again is the reader's choice).
function stFoldAttention(foldId, badgeId, needs) {
    const fold = stEl(foldId);
    const badge = stEl(badgeId);
    if (!fold || !badge) return;
    badge.hidden = !needs;
    if (needs && fold.dataset.attention !== '1') fold.open = true;
    fold.dataset.attention = needs ? '1' : '';
}

async function loadStorageUsers(selected) {
    const sel = stEl('sr-progress');
    if (!storageUsersLoaded) {
        try {
            const data = await apiGet('/users');
            const names = (data.users || []).filter((u) => u.status !== 'deleted' && u.role !== 'processor').map((u) => u.username);
            sel.replaceChildren(new Option('(nobody)', ''), ...names.map((n) => new Option(n, n)));
            storageUsersLoaded = true;
        } catch (_) { /* leave it */ }
    }
    sel.value = selected || '';
}

async function saveStorageReaders() {
    const serve = stEl('sr-serve').checked;
    const user = stEl('sr-progress').value || null;
    try {
        await apiPut('/storage/readers', { serve_readers: serve, progress_user: serve ? user : null });
        const cloud = storageState && storageState.backend !== 'local';
        showToast(serve ? 'Readers connect to this Bunko.'
            : cloud ? 'Readers keep reading from the cloud; this Bunko serves none.' : 'Readers no longer connect to this Bunko.', 'success');
        setPanelMode(serve);
        loadStorage();
    } catch (err) {
        if (serve && err.payload && err.payload.password_required) {
            // The admin has no password after all: ask for one.
            panelMode = Object.assign({}, panelMode || {}, { has_password: false });
            stEl('sr-serve').checked = true;
            storageReadersSwitch();
            return;
        }
        showToast(err.message, 'error');
    }
}

// "Let readers connect": off is immediate. On asks first when it needs to: an admin
// with no password (a server set up to listen on this computer only) sets one in
// the same request, and a server that listens on this computer only says that
// readers elsewhere cannot reach it yet (the switch does not open it to the
// network). Until the form is sent, the switch stays off.
//
// In the desktop app (panel.in_app) there is no admin account yet, and Bunko has no
// network port: letting readers connect makes the account `admin` with the password
// asked here (unless an admin with a password exists), opens the port, and the admin
// page moves to the web, where that account signs in.
function storageReadersSwitch() {
    if (!stEl('sr-serve').checked) {
        storageReadersCancel();
        saveStorageReaders();
        return;
    }
    const mode = panelMode || {};
    const needPassword = mode.has_password === false;
    const inApp = !!mode.in_app;
    const local = !inApp && !!mode.local_only;
    if (!needPassword && !local && !inApp) {
        saveStorageReaders();
        return;
    }
    stEl('sr-serve').checked = false;
    if (inApp) {
        stEl('sr-local').textContent = 'Bunko then opens its network port for readers, and its admin page moves from this window to the web, where you sign in as the admin.';
        const hint = stEl('sr-password').querySelector('.form-hint');
        if (hint) hint.textContent = 'Readers sign in with accounts, and so does the admin page on the web: the admin account "admin" is made now, with this password.';
    }
    stEl('sr-local').hidden = !local && !inApp;
    stEl('sr-password').hidden = !needPassword;
    stReadersError('');
    stEl('sr-enable').hidden = false;
    (needPassword ? stEl('sr-password-new') : stEl('sr-enable-btn')).focus();
}

function storageReadersCancel() {
    stEl('sr-enable').hidden = true;
    stEl('sr-password-new').value = '';
    stEl('sr-password-again').value = '';
    stReadersError('');
}

function stReadersError(msg) {
    const el = stEl('sr-enable-error');
    el.textContent = msg || '';
    el.hidden = !msg;
}

async function storageReadersEnable() {
    const needPassword = !stEl('sr-password').hidden;
    const body = { serve_readers: true, progress_user: stEl('sr-progress').value || null };
    const password = stEl('sr-password-new').value;
    if (needPassword) {
        if (password.length < 8) { stReadersError('The password needs at least 8 characters.'); return; }
        if (password !== stEl('sr-password-again').value) { stReadersError('The two passwords are not the same.'); return; }
        body.admin_password = password;
    }
    stReadersError('');
    const btn = stEl('sr-enable-btn');
    btn.disabled = true;
    // A new password ends this tab's session: nothing polls with it meanwhile.
    stopStoragePolling();
    let r;
    try {
        r = await apiPut('/storage/readers', body);
    } catch (err) {
        if (err.payload && err.payload.password_required) stEl('sr-password').hidden = false;
        stReadersError(err.message);
        btn.disabled = false;
        startStoragePolling();
        return;
    }
    if (r.web_admin) {
        // The desktop app's window: the admin page is on the web from now on.
        storageMovedToWeb(r.web_admin, r.admin_created);
        return;
    }
    if (r.password_set) {
        // Sign in again with the password just set (the old session ended with it).
        const user = JSON.parse(sessionStorage.getItem('mokuro_user') || '{}');
        try {
            await window.mokuroAuth.signIn(user.username, password);
        } catch (_) {
            window.mokuroAuth.clear();
            window.location.href = 'login?next=' + encodeURIComponent('_admin#storage');
            return;
        }
    }
    btn.disabled = false;
    storageReadersCancel();
    setPanelMode(true, r.password_set ? { has_password: true } : null);
    showToast(r.password_set ? 'Password set. Readers connect to this Bunko.' : 'Readers connect to this Bunko.', 'success');
    loadStorage();
    startStoragePolling();
}

// Readers connect, and the admin page left the desktop app for the web: say where
// (the link opens in the browser), in place of the panel.
function storageMovedToWeb(url, admin) {
    const main = document.querySelector('.admin-main') || document.body;
    const box = document.createElement('div');
    box.className = 'card';
    const h = document.createElement('h2');
    h.textContent = 'Readers connect to this Bunko';
    const p = document.createElement('p');
    p.textContent = 'Its admin page is on the web now. Sign in there as '
        + (admin || 'the admin') + ', with the password you set: ';
    const a = document.createElement('a');
    a.href = url;
    a.target = '_blank';
    a.rel = 'noopener';
    a.textContent = url;
    p.appendChild(a);
    box.append(h, p);
    main.replaceChildren(box);
    document.querySelectorAll('.tabs').forEach((t) => { t.style.display = 'none'; });
}

// ---- Connect ------------------------------------------------------------------------

function storageShowConnect(reauth) {
    const st = storageState || {};
    stEl('storage-connect').hidden = false;
    const conf = st.configured || {};
    if (reauth && st.backend && st.backend !== 'local') {
        stEl('sc-provider').value = st.backend;
    } else if (conf.backend) {
        stEl('sc-provider').value = conf.backend;
    }
    if (conf.google_project && conf.google_project !== 'custom') stEl('sc-reader-select').value = conf.google_project;
    const pinnedPath = (conf.pinned || {}).path;
    if (pinnedPath || (conf.path && !stEl('sc-folder-path').value)) stEl('sc-folder-path').value = pinnedPath || conf.path;
    stEl('sc-folder-path').readOnly = !!pinnedPath;
    stEl('sc-folder-pinned').hidden = !pinnedPath;
    if (conf.webdav) {
        if (conf.webdav.url) stEl('sc-dav-url').value = conf.webdav.url;
        if (conf.webdav.username) stEl('sc-dav-user').value = conf.webdav.username;
        stEl('sc-dav-http').checked = !!conf.webdav.allow_http;
    }
    storageConnectForm();
    stEl('storage-connect').scrollIntoView({ behavior: 'smooth', block: 'start' });
}

function storageConnectForm() {
    const p = stEl('sc-provider').value;
    const conf = (storageState && storageState.configured) || {};
    const custom = p === 'gdrive' && conf.custom_pairing;
    stEl('sc-reader').hidden = p !== 'gdrive' || custom;
    stEl('sc-custom').hidden = !custom;
    if (custom) stEl('sc-custom').textContent = 'Pairing: ' + (conf.custom_pairing_label || 'custom') + ' (storage.library.oauth.google).';
    stEl('sc-mega').hidden = p !== 'mega';
    stEl('sc-webdav').hidden = p !== 'webdav';
    stEl('sc-folder').hidden = p !== 'folder';
    if (p !== 'folder') stEl('sc-folder-picker').hidden = true;
    // Browse… lists this machine's folders: for a browser on this machine only (the
    // server refuses anyone else).
    stEl('sc-folder-browse').hidden = !STORAGE_LOOPBACK || stEl('sc-folder-path').readOnly;
    // OneDrive's code is for work or school accounts (personal ones cannot use one).
    stEl('sc-code').hidden = !(p === 'gdrive' || p === 'onedrive');
    stEl('sc-code').textContent = p === 'onedrive' ? 'Use a sign-in code (work or school)' : 'Use a code instead';
    stEl('sc-connect').textContent = p === 'local' ? 'Use this computer' : p === 'folder' ? 'Use this folder' : 'Connect';
}

const STORAGE_LOOPBACK = ['localhost', '127.0.0.1', '[::1]'].includes(location.hostname);

// flow: null (the server chooses), 'device', 'paste' or 'loopback'.
async function storageConnect(flow) {
    const p = stEl('sc-provider').value;
    const st = storageState || {};
    if (p === 'local') {
        if (!confirm('Keep the library on this computer? This is a different library from a cloud one.')) return;
        try {
            const r = await apiPost('/storage/local', {});
            showToast(r.restarting ? 'The server restarts with the library on this computer.' : 'The library is on this computer.', 'success');
        } catch (err) { showToast(err.message, 'error'); }
        loadStorage();
        return;
    }
    const path = stEl('sc-folder-path').value.trim();
    if (p === 'folder') {
        // A full path: /…, ~, a drive letter (D:\ or D:/) or a share (\\server\share).
        if (!path) { showToast('Enter the folder\'s full path.', 'error'); return; }
        if (!/^(\/|~|[A-Za-z]:[\\/]|\\\\)/.test(path)) { showToast('Enter the full path: it starts with / or a drive letter.', 'error'); return; }
    }
    const where = p === 'folder' ? path : STORAGE_NAMES[p];
    if (st.backend === 'local' && !confirm('Keep the library in ' + where + ' instead? This is a different library: the one on this computer stays where it is.')) return;
    const body = { provider: p };
    if (p === 'folder') body.path = path;
    if (p === 'gdrive' && !stEl('sc-reader').hidden) body.reader = stEl('sc-reader-select').value;
    if (p === 'mega') body.mega = { email: stEl('sc-mega-email').value.trim(), password: stEl('sc-mega-password').value, totp: stEl('sc-mega-totp').value.trim() || null };
    if (p === 'webdav') body.webdav = { url: stEl('sc-dav-url').value.trim(), username: stEl('sc-dav-user').value.trim(), password: stEl('sc-dav-password').value, allow_http: stEl('sc-dav-http').checked };
    if (flow) body.flow = flow;
    // The loopback sign-in's tab, opened while the click still counts (pop-up blockers).
    let tab = null;
    if ((p === 'gdrive' || p === 'onedrive') && STORAGE_LOOPBACK && flow !== 'device' && flow !== 'paste') tab = window.open('', '_blank');
    stEl('sc-paste-url').value = '';
    try {
        await apiPost('/storage/connect', body);
    } catch (err) {
        if (tab) tab.close();
        showToast(err.message, 'error');
        return;
    }
    stEl('sc-mega-password').value = '';
    stEl('sc-dav-password').value = '';
    storageFollowTab(tab);
    startStoragePolling();
}

// Point the waiting tab at the sign-in page once the server answers with one.
function storageFollowTab(tab) {
    if (!tab) return;
    const tick = async () => {
        let s;
        try { s = await apiGet('/storage/connect'); } catch (_) { tab.close(); return; }
        if (s.state === 'browser' && s.auth_url) { tab.location.href = s.auth_url; return; }
        if (['starting'].includes(s.state)) { setTimeout(tick, 500); return; }
        tab.close();
    };
    tick();
}

// The paste flow: the address the browser ended on after signing in elsewhere.
async function storagePaste() {
    const url = stEl('sc-paste-url').value.trim();
    if (!url) { showToast('Paste the address the browser ended on.', 'error'); return; }
    stEl('sc-paste-btn').disabled = true;
    try {
        await apiPost('/storage/connect/paste', { url });
        stEl('sc-paste-url').value = '';
        stEl('sc-paste').hidden = true;
        loadStorage();
    } catch (err) {
        showToast(err.message, 'error');
    } finally {
        stEl('sc-paste-btn').disabled = false;
    }
}

async function storageCancel() {
    try { await apiPost('/storage/connect/cancel', {}); } catch (_) { /* fine */ }
    stEl('storage-connect').hidden = true;
    loadStorage();
}

function renderStorageConnect(c, st) {
    const live = stEl('sc-live');
    // The paste field sits outside the live area, so a poll does not wipe it.
    stEl('sc-paste').hidden = !(c && c.state === 'paste');
    if (!c || c.state === 'idle') { live.hidden = true; return; }
    stEl('storage-connect').hidden = false;
    live.hidden = false;
    live.replaceChildren();
    const p = (text) => { const el = document.createElement('p'); el.textContent = text; live.appendChild(el); return el; };
    const name = STORAGE_NAMES[c.provider] || 'the provider';
    const link = (href, text) => { const a = document.createElement('a'); a.href = href; a.target = '_blank'; a.rel = 'noopener'; a.textContent = text; return a; };
    switch (c.state) {
        case 'starting': p('Starting the sign-in…'); break;
        case 'browser': p('Sign in to ' + name + ' in the tab that opened. '); live.appendChild(link(c.auth_url, 'Open the sign-in page')); break;
        case 'paste': {
            p('Sign in to ' + name + ' on any device, a phone included:');
            live.appendChild(link(c.auth_url, 'Open the sign-in page'));
            const left = c.expires_at ? Math.max(0, Math.round((new Date(c.expires_at) - Date.now()) / 60000)) : null;
            p('The browser then ends on a page that does not load (' + (c.redirect_uri || 'http://localhost/bunko') + '?code=…). Paste its address below' + (left != null ? ' within about ' + left + ' min' : '') + '.');
            break;
        }
        case 'code': {
            const intro = p('Open ');
            intro.appendChild(link(c.verification_url, c.verification_url));
            intro.appendChild(document.createTextNode(' on any device and enter:'));
            const code = document.createElement('div');
            code.className = 'storage-code';
            code.textContent = c.user_code;
            live.appendChild(code);
            const left = c.expires_at ? Math.max(0, Math.round((new Date(c.expires_at) - Date.now()) / 60000)) : null;
            p('Code ' + c.code_number + ' of ' + c.max_codes + (left != null ? ' · expires in about ' + left + ' min' : '') + '; a new one follows by itself.');
            break;
        }
        case 'checking': p(c.message || 'Checking…'); break;
        case 'account-mismatch': {
            p(c.message || 'This is another account.');
            const use = document.createElement('button');
            use.className = 'btn btn--danger btn--sm';
            use.textContent = c.provider === 'folder' ? 'Use this folder instead' : 'Use this account\'s library instead';
            use.onclick = async () => {
                try { await apiPost('/storage/connect/account', { use_this_account: true }); } catch (err) { showToast(err.message, 'error'); }
                loadStorage();
            };
            const no = document.createElement('button');
            no.className = 'btn btn--secondary btn--sm';
            no.textContent = 'Keep the library on file';
            no.onclick = async () => { await apiPost('/storage/connect/account', { use_this_account: false }).catch(() => {}); loadStorage(); };
            const row = document.createElement('div');
            row.className = 'connectivity-section__actions';
            row.append(use, no);
            live.appendChild(row);
            break;
        }
        case 'connected': {
            const ck = c.check || {};
            p((c.provider === 'folder' ? 'Folder: ' + (ck.folder || c.account || '?') : 'Connected as ' + (c.account || '?')) + '. ' + (ck.summary || ''));
            if (ck.pairing || c.pairing) p('Pairing: ' + stPairing(ck.pairing || c.pairing) + ' · ' + (ck.volumes || 0) + ' volumes visible.');
            if (ck.warning) p(ck.warning);
            if (ck.lease) p(ck.lease);
            const row = document.createElement('div');
            row.className = 'connectivity-section__actions';
            if (!ck.found) {
                const create = document.createElement('button');
                create.className = 'btn btn--primary btn--sm';
                create.textContent = c.provider === 'folder' ? 'Create it' : 'Create ' + (ck.folder || 'mokuro-reader') + '/';
                create.onclick = async () => {
                    try { await apiPost('/storage/connect/create', {}); showToast('Created.', 'success'); } catch (err) { showToast(err.message, 'error'); }
                    loadStorage();
                };
                row.appendChild(create);
            }
            if (ck.offer_switch && ck.other_pairing) {
                const sw = document.createElement('button');
                sw.className = 'btn btn--secondary btn--sm';
                sw.textContent = 'Try ' + stPairing(ck.other_pairing);
                sw.onclick = () => { stEl('sc-provider').value = 'gdrive'; storageConnectForm(); stEl('sc-reader-select').value = ck.other_pairing; storageConnect(null); };
                row.appendChild(sw);
            }
            live.appendChild(row);
            if (c.needs_restart && st.restart_pending) p('The server restarts to open it.');
            break;
        }
        case 'stopped': p(c.message || 'No code was used: click Connect for a new one.'); break;
        case 'failed': {
            p('Not connected: ' + (c.error || 'the sign-in failed'));
            if (c.suggest_flow) {
                // A personal Microsoft account with a code: the browser works.
                const again = document.createElement('button');
                again.className = 'btn btn--primary btn--sm';
                again.textContent = 'Sign in through the browser instead';
                again.onclick = () => { stEl('sc-provider').value = c.provider || 'onedrive'; storageConnectForm(); storageConnect(c.suggest_flow); };
                const row = document.createElement('div');
                row.className = 'connectivity-section__actions';
                row.appendChild(again);
                live.appendChild(row);
            }
            break;
        }
        case 'cancelled': live.hidden = true; break;
        default: live.hidden = true;
    }
}

// ---- Browse… (Local folder, an admin on this machine only) ------------------------------

// An inline folder browser over /_admin/api/fs: the current folder, Up, the drives
// (Windows), the subfolders, and "Use this folder", which fills the path.
function storageBrowse() {
    const box = stEl('sc-folder-picker');
    const input = stEl('sc-folder-path');
    const el = (tag, cls, text) => {
        const e = document.createElement(tag);
        if (cls) e.className = cls;
        if (text != null) e.textContent = text;
        return e;
    };
    const at = el('p', 'fs-picker__path');
    const list = el('ul', 'fs-picker__list');
    const err = el('p', 'form-error');
    err.setAttribute('role', 'alert');
    err.hidden = true;
    const actions = el('div', 'fs-picker__actions');
    const close = el('button', 'btn btn--secondary btn--sm', 'Close');
    const use = el('button', 'btn btn--primary btn--sm', 'Use this folder');
    close.type = use.type = 'button';
    actions.append(close, use);
    box.replaceChildren(at, list, err, actions);
    box.hidden = false;
    let current = null;
    const row = (label, path) => {
        const li = el('li');
        const b = el('button', 'fs-picker__item', label);
        b.type = 'button';
        b.onclick = () => load(path, false);
        li.appendChild(b);
        return li;
    };
    async function load(path, first) {
        let d;
        try {
            d = await apiGet('/fs?path=' + encodeURIComponent(path || ''));
        } catch (e) {
            // A typed path that is not there yet: start at the home folder.
            if (first && path) return load('', false);
            err.textContent = e.message;
            err.hidden = false;
            return;
        }
        err.hidden = true;
        current = d;
        at.textContent = d.path;
        const join = (n) => d.path + (d.path.endsWith(d.sep) ? '' : d.sep) + n;
        const items = [];
        if (d.parent) items.push(row('\u2191 Up', d.parent));
        (d.drives || []).filter((x) => x !== d.path).forEach((x) => items.push(row(x, x)));
        d.dirs.forEach((n) => items.push(row('\u{1F4C1} ' + n, join(n))));
        if (!d.dirs.length) items.push(el('li', 'fs-picker__empty', 'No folders in here.'));
        if (d.truncated) items.push(el('li', 'fs-picker__empty', 'This folder holds more than 5,000 entries: only some are shown. Type the path to go further.'));
        list.replaceChildren(...items);
    }
    close.onclick = () => { box.hidden = true; };
    use.onclick = () => {
        if (current) input.value = current.path;
        box.hidden = true;
        input.focus();
    };
    load(input.value.trim(), true);
}

// ---- Disconnect, pairing, lease -------------------------------------------------------

async function storageDisconnect(mode, waitS) {
    const st = storageState || {};
    let body = { mode: mode };
    if (mode === 'wait') {
        const what = st.backend === 'folder'
            ? 'Bunko writes what it still owes first, then forgets its local index. Disconnect leaves every file in the folder where it is.'
            : 'Bunko uploads what it still owes first, then forgets its sign-in and local index. Nothing in the cloud is deleted.';
        if (waitS == null && !confirm('Disconnect the ' + stTheLibrary(st) + '? ' + what)) return false;
        body.wait_s = waitS || 20;
    } else if (mode === 'export') {
        // Bunko picks the folder (a new one under its storage folder's exports/); the
        // reply names it.
        if (!confirm('Copy the results not yet uploaded into a new folder under Bunko\'s storage folder (exports/), then disconnect?')) return false;
    } else if (mode === 'discard') {
        if (!confirm('Discard the results not yet uploaded and disconnect?')) return false;
    }
    stEl('st-owed').hidden = true;
    stEl('st-owed-actions').hidden = true;
    try {
        const r = await apiPost('/storage/disconnect', body);
        const rep = r.report || {};
        showToast('Disconnected' + (rep.exported && rep.exported.length ? ' (' + rep.exported.length + ' exported to ' + rep.export_dir + ')' : '') + (r.restarting ? '; the server restarts.' : '.'), 'success');
        if (r.restarting) setTimeout(() => window.location.reload(), 6000);
        loadStorage();
        return true;
    } catch (err) {
        if (err.status === 409 && err.payload && err.payload.owed) {
            stEl('st-owed').textContent = err.message;
            stEl('st-owed').hidden = false;
            stEl('st-owed-actions').hidden = false;
        } else {
            showToast(err.message, 'error');
        }
        return false;
    }
}

async function storagePairingChange() {
    const st = storageState || {};
    const other = st.pairing === 'beta' ? 'release' : 'beta';
    if (!confirm('Switch to the ' + stPairing(other) + ' pairing? That is a different library: Bunko disconnects this one (uploading what it owes), then signs in with the other reader\'s project.')) return;
    const done = await storageDisconnect('wait', 20);
    if (!done) return;
    stEl('sc-provider').value = 'gdrive';
    storageConnectForm();
    stEl('sc-reader-select').value = other;
    stEl('storage-connect').hidden = false;
    showToast('Disconnected. Connect with ' + stPairing(other) + ' once the server is back.', 'info');
}

async function storageKeepCopy(k, choice) {
    const keep = choice === 'this' ? (k.this || []) : (k.that || []);
    const gone = choice === 'this' ? (k.that || []) : (k.this || []);
    if (!confirm('Keep ' + keep.join(', ') + '? ' + gone.join(', ') + ' goes to the provider\'s trash (restorable there).')) return;
    try {
        await apiPost('/storage/conflicts/' + encodeURIComponent(k.id) + '/resolve', { choice: choice });
        showToast('The other copy goes to the trash; the merge finishes by itself.', 'success');
    } catch (err) {
        showToast(err.message, 'error');
    }
    loadStorage();
}

// `asked`: the answer to the lease question, which is the confirmation itself.
async function storageTakeOver(asked) {
    if (!asked && !confirm('Take the library over from the other Bunko? It stops writing to the library when it next checks in.')) return;
    try {
        await apiPost('/storage/lease/take-over', {});
        showToast('This Bunko looks after the library now.', 'success');
    } catch (err) {
        showToast(err.message, 'error');
    }
    loadStorage();
}

// "Leave it to {name}": the question is not asked again while that Bunko holds the
// library; this one takes it by itself once that one quits or stops checking in.
async function storageLeaveLease() {
    if (!storageLeaseOther) return;
    try {
        await apiPost('/storage/lease/leave', { instance_id: storageLeaseOther });
        showToast('This Bunko leaves the library to the other one.', 'success');
    } catch (err) {
        showToast(err.message, 'error');
    }
    loadStorage();
}

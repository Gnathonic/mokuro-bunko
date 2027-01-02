// The Storage tab (0.8 §11): where the library lives and how its store is doing,
// from `/_admin/api/storage` (the same block as `/api/status` → library.storage).
// Actions: Connect (one button; the server picks the sign-in flow: the browser here,
// a code, or for OneDrive elsewhere the address the browser ends on, pasted), the account
// choice, "Create it?", Sign in again, Change pairing (a Disconnect, then a Connect
// with the other reader), Disconnect (Wait / Export / Discard), Take over,
// "Keep this copy" / "Keep that copy" of a blocked case merge; "Recent merges".
// A library in a folder you choose (Local folder) connects like a cloud one, through
// the setup wizard's folder field (_static/folder-field.js): the system's folder dialog
// in Bunko's window, a folder sheet for an admin on this machine (`/_admin/api/fs`), a
// typed path elsewhere; what the folder holds shows as soon as it is chosen
// (`/_admin/api/storage/folder`).
// Nothing here ever sees a token or a password beyond the form it was typed into.
'use strict';

let storagePoll = null;
let storageState = null;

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
        case 'suspect': return 'Holding removals (' + (st.sync?.root_changed ? 'the library folder is not in its place' : 'many files disappeared at once') + ')';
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
    const busy = () => storageState && storageState.connect && ['starting', 'browser', 'paste', 'code', 'checking'].includes(storageState.connect.state);
    storagePoll = mokuroPoll(loadStorage, { every: () => (busy() ? 1500 : 10000), first: 0, maxEvery: 10000 });
}

function stopStoragePolling() {
    if (storagePoll) storagePoll.stop();
    storagePoll = null;
}

async function loadStorage(signal) {
    let st;
    try {
        st = await apiGet('/storage', signal);
    } catch (err) {
        if (err.name === 'AbortError') return false;
        if (err.status !== 404) showToast('Storage: ' + err.message, 'error');
        return false;
    }
    storageState = st;
    const cloud = st.backend !== 'local';
    const folder = st.backend === 'folder';
    stText('st-provider', STORAGE_NAMES[st.backend] || st.provider);
    // A library folder has no account: its path is the Folder row.
    stEl('st-account-row').hidden = !cloud || folder;
    stEl('st-sync').closest('div').hidden = !st.engine;
    stEl('st-store-row').closest('details').hidden = !st.store_id;
    stText('st-account', cloud ? (st.account || 'not signed in') : '');
    stText('st-folder', folder ? (st.path || st.account) : st.folder);
    stEl('st-pairing-row').hidden = !st.pairing;
    stText('st-pairing', stPairing(st.pairing) + (st.pairing_change ? ' — configured ' + stPairing(st.pairing_change.configured) + ', connected ' + stPairing(st.pairing_change.connected) : ''));
    stText('st-health', (!cloud || folder) && st.health?.state === 'online' ? 'Ready' : stHealth(st));
    const sync = st.sync;
    const importing = st.engine === 'steady' && st.adopted === false;
    const series = st.submissions;
    const imported = series ? series.total - series.waiting : 0;
    stText('st-sync', importing ? 'Importing series details' + (series?.total ? ' · ' + imported + ' of ' + series.total : '…')
        : st.engine === 'full-sync' && sync ? 'Indexing library · ' + (sync.total ? sync.done + ' of ' + sync.total : sync.done + ' items listed')
        : st.engine === 'steady' ? 'Up to date' + stPoll(st.poll) : st.engine || '-');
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
    stEl('st-change').textContent = cloud ? 'Switch library…' : 'Choose a folder or cloud service…';
    // Readers. The panel's tabs follow the server (a change made elsewhere too).
    if (typeof hostsReaders === 'function' && hostsReaders() !== !!st.serve_readers) setPanelMode(!!st.serve_readers);
    stEl('st-owner-row').hidden = !(cloud && st.serve_readers && st.progress_user);
    stText('st-owner', st.progress_user);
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
        stEl('so-conflicts-hint').hidden = !conflicts.some(({ kind }) =>
            ['dup-file', 'dup-recreated', 'case-merge-blocked'].includes(kind));
        stEl('so-conflicts').replaceChildren(...conflicts.map((k) => {
            const li = document.createElement('li');
            li.textContent = (k.kind === 'case-merge-blocked' ? 'Not merged' : k.kind) + ': ' + k.path + (k.detail ? ' — ' + k.detail : '');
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
            const counts = m.moved + ' moved, ' + m.trashed + ' removed' + (m.blocked ? ', ' + m.blocked + ' left (see Conflicts)' : '');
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
    if (p === 'folder') storageFolderField((storageState && storageState.configured) || {});
    else stEl('sc-connect').disabled = false;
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
    const path = storageFolder ? storageFolder.value() : '';
    if (p === 'folder') {
        if (!path) { showToast('Choose the library folder, or type its path.', 'error'); return; }
        // The server's own refusal, already shown under the field.
        const look = storageFolder.current();
        if (look && look.usable === false) { showToast(look.detail || look.title, 'error'); return; }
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
    if (!c?.state || c.state === 'idle') { live.hidden = true; return; }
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
            // A folder's summary names it ("Found <path>: …").
            p(c.provider === 'folder' ? (ck.summary || 'Folder: ' + (ck.folder || c.account || '?') + '.') : 'Connected as ' + (c.account || '?') + '. ' + (ck.summary || ''));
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

// ---- the library folder (Local folder) -------------------------------------------------

// The setup wizard's folder field, attached once; its context (browse, roots, the
// suggestion) is asked again each time the form opens.
let storageFolder = null;
function storageFolderField(conf) {
    if (storageFolder) {
        storageFolder.refresh();
        return;
    }
    const pinned = (conf.pinned || {}).path || '';
    storageFolder = window.BunkoFolderField.attach(stEl('sc-folder-field'), {
        id: 'sc-folder-path',
        pinned,
        value: pinned || conf.path || '',
        context: () => apiGet('/storage/folder'),
        look: (p) => apiGet('/storage/folder?path=' + encodeURIComponent(p)),
        list: (p) => apiGet('/fs?path=' + encodeURIComponent(p)),
        onEnter: () => storageConnect(null),
        onLook: (look) => {
            if (stEl('sc-provider').value !== 'folder') return;
            stEl('sc-connect').disabled = !!look && look.usable === false;
        },
    });
}

// ---- Disconnect, pairing, lease -------------------------------------------------------

async function storageDisconnect(mode, waitS) {
    const st = storageState || {};
    let body = { mode: mode };
    if (mode === 'wait') {
        const what = st.backend === 'folder'
            ? 'Bunko saves pending changes and removes its local index. All files stay in the folder.'
            : 'Bunko uploads pending changes, signs out and removes its local index. All files stay in the cloud.';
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

// The `detail` of two kinds of conflict (`RECREATING` and `FILE_VS_FOLDER` in merge.rs,
// where a test compares them).
const ST_FOLDER_AGAIN = 'Mokuro Reader keeps recreating this folder';
const ST_FILE_VS_FOLDER = 'a file and a folder whose names differ only in case';

// The question before "Keep this copy" / "Keep that copy": what is kept and what goes, one
// path to a line, as the two may differ in a single capital letter.
function storageKeepQuestion(k, choice) {
    const keep = choice === 'this' ? (k.this || []) : (k.that || []);
    const gone = choice === 'this' ? (k.that || []) : (k.this || []);
    const ask = (kept, removed, note) => (choice === 'this' ? 'Keep this copy?' : 'Keep that copy?')
        + '\n\nKept:\n' + kept.join('\n')
        + '\n\nRemoved, to the provider\'s trash where it has one:\n' + (removed.join('\n') || 'nothing')
        + (note ? '\n\n' + note : '');
    if (k.detail === ST_FOLDER_AGAIN) {
        return ask(keep, gone.map((p) => p + ' (the folder, with everything in it)'));
    }
    // As the server decides it: a file goes when the kept side has one of its name, or the
    // archive (a folder is none, whatever its name). With neither it is the only one there
    // is, and stays. The names to compare come from the server, folded.
    const keepNames = (choice === 'this' ? k.this_names : k.that_names) || [];
    const goneNames = (choice === 'this' ? k.that_names : k.this_names) || [];
    const besideFolder = k.detail === ST_FILE_VS_FOLDER;
    const goes = gone.filter((p, i) => (keep.length === 1 && gone.length === 1)
        || keepNames.some((q) => q === goneNames[i] || (!besideFolder && /\.(cbz|zip)$/.test(q))));
    const stays = gone.filter((p) => !goes.includes(p));
    return ask([...keep, ...stays.map((p) => p + ' (there is no other copy)')], goes,
        besideFolder ? 'A folder with something in it is not removed for a file.'
            // The page cannot tell a folder from a file without an extension.
            : goes.some((p) => !/\.[^./ ]+$/.test(p)) ? 'If what is removed is a folder, everything in it goes too.' : '');
}

async function storageKeepCopy(k, choice) {
    if (!confirm(storageKeepQuestion(k, choice))) return;
    try {
        await apiPost('/storage/conflicts/' + encodeURIComponent(k.id) + '/resolve', { choice: choice });
        showToast('Bunko will remove the other copy and finish merging.', 'success');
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

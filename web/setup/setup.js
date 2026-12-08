// First-run setup (0.8 §11). The first step asks what this Bunko is for:
// - OCR for a Mokuro Reader library (the simple setup, full build): where the reader
//   keeps it (a folder, Google Drive, OneDrive, MEGA or a WebDAV server), Connect,
//   Check, OCR on this machine, Done. No readers, no registration; from this computer
//   no admin password either (the server then listens on this computer only), from
//   another one a single admin password.
// - Hosting a library: where it lives (this computer too), Connect (one button: the
//   server picks the sign-in flow), Check, whether readers connect to this Bunko, the
//   admin account (then who may join and remote access, when readers connect), OCR on
//   this machine (full build) or "Connect a processor" (lite build), Done.
// - A processor for another Bunko (full build).
// Done follows the first sync of a cloud library and the OCR of its first volume; a
// library on this disk opens the admin panel, where the OCR backend install shows its
// progress.
// In the desktop app's own window (options.in_app) its owner is signed in by the app:
// the simple setup makes no admin account and its pages stay in the app; hosting
// readers makes the admin account with a password and moves the admin page to the web.
(function () {
    'use strict';
    const $ = (id) => document.getElementById(id);
    let options = { ocr: null, pinned: {}, library: null, local: false };
    // A browser on this computer, as the folder and sign-in routes judge it (an older
    // server sends only `local`).
    const thisComputer = () => (typeof options.this_computer === 'boolean' ? options.this_computer : !!options.local);
    let storage = null; // /setup/api/storage
    let where = 'local';
    let purpose = 'host'; // 'simple', 'host' or 'processor'
    // The desktop app's first screen asked the purpose already (`?purpose=simple|host`):
    // the wizard starts at the step after it and does not ask again.
    let asked = false;
    let check = null; // the last Check
    let current = 'step-welcome';
    let polling = null;
    let attempting = false; // a Connect this page started that the server still runs
    let signInTab = null; // the tab a browser sign-in opens in

    const NAMES = {
        local: 'this computer', gdrive: 'Google Drive', onedrive: 'OneDrive',
        mega: 'MEGA', webdav: 'the WebDAV server', folder: 'the library folder',
    };
    const OAUTH = ['gdrive', 'onedrive'];
    const isCloud = () => where !== 'local';
    const lite = () => !options.ocr;

    function checked(name) {
        const el = document.querySelector('input[name="' + name + '"]:checked');
        return el ? el.value : '';
    }

    // The simple setup asks for the admin password only where access control needs one
    // (another computer, a listen address the environment fixes); never when the
    // container was given one.
    const simpleOffered = () => !!(options.simple && options.simple.offered)
        && (options.pinned || {}).backend !== 'local';
    const simplePassword = () => !options.admin_preset && !(options.simple && options.simple.passwordless);

    function path() {
        if (purpose === 'processor') return ['step-welcome', 'step-pa', 'step-pa-done'];
        const p = asked ? ['step-where'] : ['step-welcome', 'step-where'];
        if (isCloud()) p.push('step-connect', 'step-check');
        if (purpose === 'simple') {
            if (simplePassword()) p.push('step-admin');
            p.push('step-ocr', 'step-done');
            return p;
        }
        p.push('step-readers');
        if (!options.admin_preset) p.push('step-admin');
        if (checked('readers') === 'yes') p.push('step-registration', 'step-remote');
        p.push(lite() ? 'step-processor' : 'step-ocr');
        p.push('step-done');
        return p;
    }

    function show(id) {
        current = id;
        const steps = path();
        document.querySelectorAll('.setup-step').forEach((el) => el.classList.toggle('active', el.id === id));
        const at = steps.indexOf(id);
        $('setup-progress').innerHTML = steps.slice(0, -1).map((_, i) =>
            '<span class="setup-dot' + (i <= at ? ' active' : '') + '"></span>').join('');
        const first = $(id).querySelector('input:not([type=radio]):not([type=checkbox]):not([disabled]), select, button.btn--primary');
        if (first && at > 0) first.focus();
        if (id === 'step-where') enterWhere();
        if (id === 'step-readers') enterReaders();
        if (id === 'step-admin') enterAdmin();
        if (id === 'step-ocr') enterOcr();
    }
    const next = () => { const p = path(); show(p[Math.min(p.indexOf(current) + 1, p.length - 1)]); };
    const prev = () => { const p = path(); show(p[Math.max(p.indexOf(current) - 1, 0)]); };

    function showError(el, msg) {
        el.textContent = msg || '';
        el.hidden = !msg;
    }

    async function getJSON(url, token) {
        const headers = token ? { Authorization: 'Bearer ' + token } : {};
        const r = await fetch(url, { headers, cache: 'no-store' });
        const data = await r.json().catch(() => ({}));
        if (!r.ok) throw Object.assign(new Error(data.error || ('HTTP ' + r.status)), { status: r.status, data });
        return data;
    }

    async function postJSON(url, body) {
        const r = await fetch(url, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify(body || {}),
        });
        const data = await r.json().catch(() => ({}));
        if (!r.ok) throw Object.assign(new Error(data.error || ('HTTP ' + r.status)), { status: r.status, data });
        return data;
    }

    // ---- what this Bunko is for -------------------------------------------------------

    function setupPurpose() {
        const simple = simpleOffered();
        const processor = !lite();
        $('purpose-simple-card').hidden = !simple;
        $('purpose-processor-card').hidden = !processor;
        // One choice only (a lite build): today's welcome, straight into hosting.
        const choices = simple || processor;
        $('purpose-cards').hidden = !choices;
        if (choices) $('welcome-text').textContent = 'What is this Bunko for?';
        $('purpose-simple-access').textContent = (options.simple && options.simple.passwordless)
            ? 'No accounts, and nothing is reachable from outside this computer.'
            : options.admin_preset
                ? 'Readers do not connect to Bunko; its admin page uses the password set when this Bunko was made.'
                : 'Readers do not connect to Bunko; its admin page asks for a password.';
        const def = document.querySelector('input[name="purpose"][value="' + (simple ? 'simple' : 'host') + '"]');
        if (def) def.checked = true;
    }

    function purposeNext() {
        purpose = checked('purpose') || 'host';
        next();
    }

    // ---- where does the library live ---------------------------------------------

    // The simple setup works on a library Mokuro Reader keeps: not "This computer"
    // (Bunko's own library folder).
    function enterWhere() {
        const simple = purpose === 'simple';
        $('where-title').textContent = simple ? 'Where does Mokuro Reader keep your library?' : 'Where does your library live?';
        $('where-lede').textContent = simple
            ? 'Bunko works on it in place: the volumes stay where they are.'
            : 'Bunko looks after the manga where they already are.';
        $('where-local-card').hidden = simple;
        const local = document.querySelector('input[name="where"][value="local"]');
        if (simple && local && local.checked) {
            const first = document.querySelector('input[name="where"][value="gdrive"]:not([disabled])')
                || document.querySelector('#where-cards input[name="where"]:not([value="local"]):not([disabled])');
            if (first) first.checked = true;
        }
    }

    function setupWhere() {
        const lib = options.library || {};
        if (lib.local_folder) $('where-local-folder').textContent = 'The library folder on this machine: ' + lib.local_folder;
        const configured = (storage && storage.configured && storage.configured.backend) || lib.backend || 'local';
        const radio = document.querySelector('input[name="where"][value="' + configured + '"]');
        if (radio) radio.checked = true;
        const pinned = (options.pinned || {}).backend;
        if (pinned) {
            $('where-pinned').textContent = 'Set by MOKURO_LIBRARY_BACKEND: ' + pinned + '.';
            $('where-pinned').hidden = false;
            document.querySelectorAll('input[name="where"]').forEach((r) => {
                r.checked = r.value === pinned;
                r.disabled = r.value !== pinned;
            });
        }
        // Local folder: the path on file, fixed when MOKURO_LIBRARY_PATH sets it.
        const conf = (storage && storage.configured) || {};
        const libPath = conf.path || lib.path;
        if (libPath && !$('folder-path').value) $('folder-path').value = libPath;
        const pinnedPath = (conf.pinned || {}).path || (options.pinned || {}).path;
        if (pinnedPath) {
            $('folder-path').value = pinnedPath;
            $('folder-path').readOnly = true;
            $('folder-pinned').textContent = 'Set by MOKURO_LIBRARY_PATH.';
            $('folder-pinned').hidden = false;
        }
        // Browse… lists this computer's folders: only for a browser on this computer,
        // which needs no word on Docker or on which computer the path is on.
        $('folder-browse').hidden = !thisComputer() || !!pinnedPath;
        $('folder-hint-here').hidden = !thisComputer() || !!pinnedPath;
        $('folder-hint-server').hidden = thisComputer() || !!pinnedPath;
        if (!storage) {
            // This server cannot change where its library lives (an older one).
            document.querySelectorAll('input[name="where"]').forEach((r) => { r.disabled = r.value !== 'local'; });
        }
    }

    async function whereNext() {
        where = checked('where') || 'local';
        showError($('where-error'), '');
        if (purpose === 'simple' && where === 'local') {
            showError($('where-error'), 'Choose where Mokuro Reader keeps the library.');
            return;
        }
        if (where === 'local') {
            // A Connect since the page loaded may have chosen another library.
            try {
                storage = await getJSON('setup/api/storage');
            } catch (_) { /* the last one known */ }
            if (storage && storage.configured && storage.configured.backend !== 'local') {
                try {
                    await postJSON('setup/api/storage/local', {});
                } catch (e) {
                    showError($('where-error'), e.message);
                    return;
                }
            }
            next();
            return;
        }
        setupConnect();
        next();
    }

    // ---- this computer reads OCR for another Bunko (full build) -------------------------

    function processorForm() {
        const tls = checked('pa-tls') || 'true';
        return {
            url: $('pa-url').value.trim(),
            username: $('pa-user').value.trim(),
            password: $('pa-password').value,
            tls_verify: tls === 'cert' ? $('pa-cert').value.trim() : tls,
            overwrite: $('pa-overwrite').checked,
        };
    }

    function validateProcessor(f) {
        if (!f.url) return 'Enter the library address';
        if (!f.username || !f.password) return 'Enter the processor account\'s username and password';
        if (checked('pa-tls') === 'cert' && !f.tls_verify) return 'Enter the certificate file';
        return null;
    }

    async function processorStep(finish, btn) {
        const f = processorForm();
        showError($('pa-error'), '');
        $('pa-result').hidden = true;
        const bad = validateProcessor(f);
        if (bad) {
            showError($('pa-error'), bad);
            return;
        }
        btn.disabled = true;
        const label = btn.textContent;
        btn.textContent = finish ? 'Setting up…' : 'Testing…';
        try {
            const data = await postJSON(finish ? 'setup/api/processor/setup' : 'setup/api/processor/test', f);
            if (!finish) {
                const notes = (data.notes || []).join(' ');
                $('pa-result').textContent = 'Connected to ' + data.url + ' as ' + data.username
                    + (data.library_version ? ' (Bunko ' + data.library_version + ')' : '') + '.' + (notes ? ' ' + notes : '');
                $('pa-result').hidden = false;
                return;
            }
            processorDone(data);
        } catch (e) {
            showError($('pa-error'), e.message);
            // An earlier processor.yaml is replaced only when asked to.
            if (/already exists/.test(e.message)) $('pa-overwrite-row').hidden = false;
        } finally {
            btn.disabled = false;
            btn.textContent = label;
        }
    }

    function processorDone(data) {
        const start = data.start || {};
        $('pa-done-text').textContent = 'This computer now reads OCR for ' + data.url
            + ' as ' + (data.name || data.username) + '.';
        const notes = [];
        if (start.by_tray) notes.push('The tray runs the processor (' + (start.note || 'started') + ').');
        else if (start.running) notes.push('The processor runs in the background (pid ' + start.pid + '); its output goes to ' + start.log + '.');
        else notes.push('The processor did not stay up: its output is in ' + start.log + '.');
        if (start.state) notes.push('State: ' + start.state + '.');
        // Not connected (yet): what the library answered, e.g. a name another
        // processor account holds.
        const why = start.state !== 'connected' && start.status && start.status.error;
        $('pa-done-title').textContent = why ? 'Set up, not accepted yet' : 'This computer is a processor';
        if (why) {
            $('pa-done-text').textContent = 'This computer is set up to read OCR for ' + data.url
                + ', but the library has not accepted it yet.';
            const text = String(why);
            notes.push(/^the library /i.test(text)
                ? text.charAt(0).toUpperCase() + text.slice(1)
                : 'The processor reports: ' + text);
        }
        notes.push('Its settings: ' + data.config + '.');
        if (data.config_moved_to) notes.push('This server\'s unused config moved to ' + data.config_moved_to + '.');
        if (data.warning) notes.push(String(data.warning));
        $('pa-done-notes').replaceChildren(...notes.map((n) => {
            const li = document.createElement('li');
            li.textContent = n;
            return li;
        }));
        $('pa-done-output').textContent = start.output || '';
        $('pa-done-output').hidden = !start.output;
        show('step-pa-done');
    }

    // ---- Connect ---------------------------------------------------------------------

    function setupConnect() {
        leaveConnect();
        const name = NAMES[where];
        const conf = (storage && storage.configured) || {};
        $('connect-title').textContent = where === 'folder' ? 'Choose the library folder' : 'Connect ' + name;
        $('connect-lede').textContent = where === 'folder'
            ? 'The folder Mokuro Reader\'s Local Folder uses. Bunko reads and writes it in place.'
            : OAUTH.includes(where)
            ? (thisComputer()
                ? 'One sign-in: the ' + (where === 'gdrive' ? 'Google' : 'Microsoft') + ' page opens in a new tab.'
                : where === 'onedrive'
                    ? 'One sign-in: open the Microsoft page on any device, then paste here the address it ends on.'
                    : 'One sign-in: you get a code to enter on any device, a phone included.')
            : where === 'mega' ? 'The email and password of your MEGA account.' : 'The server\'s address, your user and an app password.';
        const custom = where === 'gdrive' && conf.custom_pairing;
        $('connect-reader').hidden = where !== 'gdrive' || custom;
        $('connect-custom').hidden = !custom;
        if (custom) $('connect-custom').textContent = 'Pairing: ' + (conf.custom_pairing_label || 'custom') + ' (storage.library.oauth.google): Bunko signs in with those clients.';
        if (where === 'gdrive' && conf.google_project && conf.google_project !== 'custom') {
            const r = document.querySelector('input[name="reader"][value="' + conf.google_project + '"]');
            if (r) r.checked = true;
        }
        if ((options.pinned || {}).google_project || (conf.pinned || {}).google_project) {
            document.querySelectorAll('input[name="reader"]').forEach((r) => { r.disabled = true; });
        }
        $('connect-mega').hidden = where !== 'mega';
        $('connect-webdav').hidden = where !== 'webdav';
        $('connect-folder').hidden = where !== 'folder';
        $('folder-picker').hidden = true;
        if (where === 'webdav' && conf.webdav) {
            if (conf.webdav.url && !$('dav-url').value) $('dav-url').value = conf.webdav.url;
            if (conf.webdav.username && !$('dav-user').value) $('dav-user').value = conf.webdav.username;
            $('dav-http').checked = !!conf.webdav.allow_http;
        }
        // A code instead: where the browser flow is the default (this computer), and
        // for OneDrive's work or school accounts (personal ones cannot use a code).
        $('connect-code-link').hidden = !(OAUTH.includes(where) && (thisComputer() || where === 'onedrive'));
        $('connect-code-link').textContent = where === 'onedrive'
            ? 'Use a sign-in code instead (work or school accounts)'
            : 'Use a code instead';
        $('connect-btn').textContent = where === 'folder' ? 'Use this folder' : 'Connect';
        $('connect-live').hidden = true;
        $('connect-paste').hidden = true;
        showError($('connect-error'), '');
    }

    // flow: null (the server chooses), 'device', 'paste' or 'loopback'.
    function connectBody(flow) {
        const body = { provider: where };
        if (where === 'gdrive' && $('connect-reader').hidden === false) body.reader = checked('reader') || 'release';
        if (where === 'mega') {
            body.mega = { email: $('mega-email').value.trim(), password: $('mega-password').value, totp: $('mega-totp').value.trim() || null };
        }
        if (where === 'webdav') {
            body.webdav = {
                url: $('dav-url').value.trim(), username: $('dav-user').value.trim(),
                password: $('dav-password').value, allow_http: $('dav-http').checked,
            };
        }
        if (where === 'folder') body.path = $('folder-path').value.trim();
        if (flow) body.flow = flow;
        return body;
    }

    // A full path: /…, ~, a drive letter (D:\ or D:/) or a share (\\server\share).
    const FULL_PATH = /^(\/|~|[A-Za-z]:[\\/]|\\\\)/;

    function validateConnect() {
        if (where === 'folder') {
            const p = $('folder-path').value.trim();
            if (!p) return 'Enter the folder\'s full path.';
            if (!FULL_PATH.test(p)) return 'Enter the full path: it starts with / or a drive letter.';
        }
        if (where === 'mega' && (!$('mega-email').value.trim() || !$('mega-password').value)) return 'Enter the MEGA email and password';
        if (where === 'webdav') {
            const url = $('dav-url').value.trim();
            if (!url || !$('dav-user').value.trim() || !$('dav-password').value) return 'Enter the server address, the user and the app password';
            // A server on this computer (localhost, 127.x.x.x, [::1]) needs no "Allow http".
            const loopback = /^http:\/\/(localhost|127\.\d{1,3}\.\d{1,3}\.\d{1,3}|\[::1\])(:\d+)?(\/|$)/i.test(url);
            if (/^http:\/\//i.test(url) && !loopback && !$('dav-http').checked) return 'http:// sends the password unencrypted: use https://, or allow http for a server on your own network';
        }
        return null;
    }

    async function connect(flow) {
        const err = validateConnect();
        showError($('connect-error'), err);
        if (err) return;
        stopPolling();
        closeSignInTab();
        // The loopback sign-in's tab, opened while this click still counts (pop-up
        // blockers); it gets the sign-in page once the server says which flow runs.
        if (OAUTH.includes(where) && thisComputer() && flow !== 'device' && flow !== 'paste') {
            signInTab = window.open('', '_blank');
        }
        $('connect-btn').disabled = true;
        $('connect-paste-url').value = '';
        showError($('connect-paste-error'), '');
        try {
            await postJSON('setup/api/storage/connect', connectBody(flow));
        } catch (e) {
            closeSignInTab();
            $('connect-btn').disabled = false;
            showError($('connect-error'), e.message);
            return;
        }
        attempting = true;
        // Sent once: the passwords are not kept in the page.
        $('mega-password').value = '';
        $('mega-totp').value = '';
        pollConnect();
    }

    function stopPolling() {
        if (polling) clearTimeout(polling);
        polling = null;
    }

    function closeSignInTab() {
        if (signInTab) {
            try { signInTab.close(); } catch (_) { /* gone already */ }
        }
        signInTab = null;
    }

    // Leaving the Connect step (Back), or entering it for another choice: the page
    // stops following the sign-in, the server stops it (its browser sign-in would
    // otherwise wait minutes, and could still connect that library), and the step's
    // button works again.
    function leaveConnect() {
        stopPolling();
        closeSignInTab();
        if (attempting) {
            attempting = false;
            postJSON('setup/api/storage/connect/cancel', {}).catch(() => { /* ended already */ });
        }
        $('connect-btn').disabled = false;
        $('connect-paste').hidden = true;
        $('connect-live').hidden = true;
    }

    function pollConnect() {
        let opened = false;
        const tick = async () => {
            let s;
            try {
                s = await getJSON('setup/api/storage/connect');
            } catch (e) {
                showError($('connect-error'), e.message);
                $('connect-btn').disabled = false;
                return;
            }
            if (s.state === 'browser' && signInTab && !opened && s.auth_url) {
                try { signInTab.location.href = s.auth_url; opened = true; } catch (_) { /* the link below */ }
            }
            // Another flow than the browser's (still starting: wait for it).
            if (!['starting', 'browser'].includes(s.state) && !opened) closeSignInTab();
            renderConnect(s, opened);
            // Outside the live area, so a tick does not wipe what is being pasted.
            $('connect-paste').hidden = s.state !== 'paste';
            if (s.state === 'connected') {
                check = s.check;
                attempting = false;
                stopPolling();
                $('connect-btn').disabled = false;
                renderCheck(s);
                show('step-check');
                return;
            }
            if (['failed', 'stopped', 'cancelled', 'account-mismatch', 'idle'].includes(s.state)) {
                // An account question still holds the sign-in (Back cancels it).
                attempting = s.state === 'account-mismatch';
                $('connect-btn').disabled = false;
                if (s.state !== 'account-mismatch') return;
                return;
            }
            polling = setTimeout(tick, 1000);
        };
        tick();
    }

    function countdown(iso) {
        if (!iso) return '';
        const left = Math.max(0, Math.round((new Date(iso).getTime() - Date.now()) / 1000));
        return Math.floor(left / 60) + ':' + String(left % 60).padStart(2, '0');
    }

    // tabOpen: the sign-in page went to the tab this page opened (a pop-up blocker
    // may have stopped that tab).
    function renderConnect(s, tabOpen) {
        const live = $('connect-live');
        const name = NAMES[s.provider] || NAMES[where];
        live.hidden = false;
        live.replaceChildren();
        const p = (text) => { const el = document.createElement('p'); el.textContent = text; live.appendChild(el); return el; };
        showError($('connect-error'), '');
        switch (s.state) {
            case 'starting': p('Starting the sign-in…'); break;
            case 'paste': {
                p('Sign in to ' + name + ' on any device, a phone included:');
                const a = document.createElement('a');
                a.href = s.auth_url; a.target = '_blank'; a.rel = 'noopener';
                a.textContent = 'Open the sign-in page';
                live.appendChild(a);
                p('The browser then ends on a page that does not load (' + (s.redirect_uri || 'http://localhost/bunko') + '?code=…). Paste its address below. Waiting ' + countdown(s.expires_at) + ' more.');
                break;
            }
            case 'browser': {
                p(tabOpen
                    ? 'Sign in to ' + name + ' in the tab that opened, then come back here.'
                    : 'Open the sign-in page, sign in to ' + name + ', then come back here.');
                const a = document.createElement('a');
                a.href = s.auth_url; a.target = '_blank'; a.rel = 'noopener';
                a.textContent = 'Open the sign-in page';
                live.appendChild(a);
                p('Waiting ' + countdown(s.expires_at) + ' more.');
                break;
            }
            case 'code': {
                const intro = p('Open ');
                const a = document.createElement('a');
                a.href = s.verification_url; a.target = '_blank'; a.rel = 'noopener';
                a.textContent = s.verification_url;
                intro.appendChild(a);
                intro.appendChild(document.createTextNode(' on any device and enter:'));
                const code = document.createElement('span');
                code.className = 'connect-code';
                code.textContent = s.user_code;
                live.appendChild(code);
                p('Code ' + s.code_number + ' of ' + s.max_codes + ' · expires in ' + countdown(s.expires_at) + '; a new one follows by itself.');
                break;
            }
            case 'checking': p(s.message || ('Checking ' + name + '…')); break;
            case 'account-mismatch': {
                p(s.message || 'This is another account.');
                const row = document.createElement('div');
                row.className = 'setup-actions';
                const use = document.createElement('button');
                use.className = 'btn btn--danger btn--sm';
                use.textContent = s.provider === 'folder' ? 'Use this folder instead' : 'Use this account\'s library instead';
                use.onclick = async () => {
                    try {
                        await postJSON('setup/api/storage/connect/account', { use_this_account: true });
                        pollConnect();
                    } catch (e) { showError($('connect-error'), e.message); }
                };
                const no = document.createElement('button');
                no.className = 'btn btn--secondary btn--sm';
                no.textContent = 'Cancel';
                no.onclick = async () => {
                    await postJSON('setup/api/storage/connect/account', { use_this_account: false }).catch(() => {});
                    live.hidden = true;
                };
                row.append(use, no);
                live.appendChild(row);
                break;
            }
            case 'stopped':
                p(s.message || 'No code was used.');
                $('connect-btn').textContent = 'Get a new code';
                break;
            case 'failed':
                showError($('connect-error'), s.error || 'The sign-in failed.');
                if (s.suggest_flow) {
                    // A personal Microsoft account with a code: the browser works.
                    const again = document.createElement('button');
                    again.className = 'btn btn--primary btn--sm';
                    again.textContent = 'Sign in through the browser instead';
                    again.onclick = () => connect(s.suggest_flow);
                    live.appendChild(again);
                } else {
                    live.hidden = true;
                }
                break;
            case 'cancelled':
                live.hidden = true;
                break;
            case 'connected':
                p(s.provider === 'folder' ? 'Folder: ' + (s.account || '?') + '.' : 'Connected as ' + (s.account || 'your account') + '.');
                break;
            default:
                live.hidden = true;
        }
    }

    // ---- Check -------------------------------------------------------------------------

    function pairingLabel(p) {
        if (p === 'release') return 'reader.mokuro.app (release)';
        if (p === 'beta') return 'Mokuro Reader beta';
        if (p && p.startsWith('custom:')) return 'custom (' + p.slice(7) + ')';
        return p || '';
    }

    function renderCheck(s) {
        const c = s.check || {};
        // A folder: its summary names it ("Found /path: …").
        $('check-account').hidden = s.provider === 'folder' && !!c.summary;
        $('check-account').textContent = s.provider === 'folder'
            ? 'Folder: ' + (c.folder || s.account || '?')
            : 'Signed in to ' + (NAMES[s.provider] || '') + ' as ' + (s.account || '?') + '.';
        $('check-summary').textContent = c.summary || '';
        const pairing = c.pairing || s.pairing;
        $('check-pairing').hidden = !pairing;
        if (pairing) $('check-pairing').textContent = 'Pairing: ' + pairingLabel(pairing) + ' · ' + (c.volumes || 0) + ' volume' + (c.volumes === 1 ? '' : 's') + ' visible.';
        $('check-warning').hidden = !c.warning;
        $('check-warning').textContent = c.warning || '';
        $('check-lease').hidden = !c.lease;
        $('check-lease').textContent = c.lease || '';
        $('check-switch').hidden = !(c.offer_switch && c.other_pairing);
        if (c.other_pairing) $('check-switch').textContent = 'Try ' + pairingLabel(c.other_pairing);
        $('check-create').hidden = !!c.found;
        $('check-create').textContent = s.provider === 'folder' ? 'Create it' : 'Create ' + (c.folder || 'mokuro-reader') + '/';
        $('check-offers').hidden = $('check-switch').hidden && $('check-create').hidden;
        $('check-next').disabled = !c.found;
        showError($('check-error'), '');
    }

    async function createFolder() {
        $('check-create').disabled = true;
        try {
            const r = await postJSON('setup/api/storage/connect/create', {});
            const s = await getJSON('setup/api/storage/connect');
            s.check = r.check;
            renderCheck(s);
        } catch (e) {
            showError($('check-error'), e.message);
        } finally {
            $('check-create').disabled = false;
        }
    }

    function switchPairing() {
        const other = check && check.other_pairing;
        const r = other && document.querySelector('input[name="reader"][value="' + other + '"]');
        if (r) r.checked = true;
        show('step-connect');
        connect(null);
    }

    async function pasteAddress() {
        const url = $('connect-paste-url').value.trim();
        if (!url) { showError($('connect-paste-error'), 'Paste the address the browser ended on'); return; }
        $('connect-paste-btn').disabled = true;
        try {
            await postJSON('setup/api/storage/connect/paste', { url });
            $('connect-paste-url').value = '';
            showError($('connect-paste-error'), '');
            $('connect-paste').hidden = true;
        } catch (e) {
            showError($('connect-paste-error'), e.message);
        } finally {
            $('connect-paste-btn').disabled = false;
        }
    }

    // ---- Browse… (Local folder, a browser on this computer only) ---------------------------

    // An inline folder browser over setup/api/fs: the current folder, Up, the drives
    // (Windows), the subfolders, and "Use this folder", which fills the path.
    function folderPicker() {
        const box = $('folder-picker');
        const input = $('folder-path');
        showError($('connect-error'), '');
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
                d = await getJSON('setup/api/fs?path=' + encodeURIComponent(path || ''));
            } catch (e) {
                // A typed path that is not there yet: start at the home folder.
                if (first && path) return load('', false);
                showError(err, e.message);
                return;
            }
            showError(err, '');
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
        // The folder shown is the choice: it goes in the field and is checked at once.
        use.onclick = () => {
            if (!current) return;
            input.value = current.path;
            box.hidden = true;
            connect(null);
        };
        load(input.value.trim(), true);
    }

    // ---- readers -----------------------------------------------------------------------

    let readersSet = false;
    function enterReaders() {
        const name = NAMES[where];
        $('readers-no-text').textContent = where === 'folder'
            ? 'Mokuro Reader on this computer keeps reading the folder directly (Local Folder, in Chrome or Edge); Bunko adds OCR, covers and series info.'
            : isCloud()
            ? 'Mokuro Reader keeps reading from your ' + (where === 'webdav' ? 'WebDAV server' : name) + '; Bunko adds OCR, covers and series info.'
            : 'Bunko only OCRs the library and adds covers and series info here.';
        if (!readersSet) {
            readersSet = true;
            const def = isCloud() ? 'no' : 'yes';
            const r = document.querySelector('input[name="readers"][value="' + def + '"]');
            if (r) r.checked = true;
        }
        const pinned = (options.pinned || {}).serve_readers;
        if (pinned != null) {
            $('readers-pinned').textContent = 'Set by MOKURO_SERVE_READERS (' + (pinned ? 'yes' : 'no') + ').';
            $('readers-pinned').hidden = false;
            document.querySelectorAll('input[name="readers"]').forEach((r) => {
                r.checked = (r.value === 'yes') === !!pinned;
                r.disabled = true;
            });
        }
        readersLink();
    }

    function readersLink() {
        $('readers-link-row').hidden = !(isCloud() && checked('readers') === 'yes');
    }

    // ---- OCR (full build) ------------------------------------------------------------

    function gpus(hw) {
        const g = [];
        if (hw.nvidia_gpus && hw.nvidia_gpus.length) g.push('NVIDIA ' + hw.nvidia_gpus.join(', '));
        else if (hw.nvidia_driver) g.push('NVIDIA (driver ' + hw.nvidia_driver + ')');
        if (hw.amd_gfx && hw.amd_gfx.length) g.push('AMD ' + hw.amd_gfx.join(', '));
        if (hw.vulkan_gpus && hw.vulkan_gpus.length) g.push(hw.vulkan_gpus.join(', '));
        return g.join('; ');
    }

    function setupOcr(o) {
        if (!o) return;
        const g = gpus(o.hardware);
        $('ocr-hw').textContent = g ? 'Found: ' + g + '.' : 'No GPU found: OCR runs on the CPU (slower).';
        $('ocr-on').checked = !!o.default_on;
        const sel = $('ocr-backend');
        sel.replaceChildren(...o.choices.map((c) => {
            const opt = document.createElement('option');
            opt.value = c.id;
            opt.textContent = c.id === 'auto' ? 'Auto (' + (o.hardware.auto_variant === 'cpu' && !o.hardware.vulkan_pack ? 'CPU' : 'GPU') + ')' : c.label;
            return opt;
        }));
        sel.value = o.backend_locked ? o.backend : 'auto';
        if (o.backend_locked) {
            sel.disabled = true;
            $('ocr-backend-note').textContent = o.backend_locked + '.';
            $('ocr-backend-note').hidden = false;
        }
        if (o.local_locked) {
            $('ocr-on').checked = !/^(0|false|no|off)$/i.test(o.local_locked);
            $('ocr-on').disabled = true;
        }
        const note = () => {
            const on = $('ocr-on').checked;
            $('ocr-backend-group').hidden = !on;
            $('ocr-note').textContent = !on ? 'You can turn it on later in the admin panel (This server).'
                : o.auto_install ? 'The OCR backend downloads in the background after setup (several GB for a GPU).'
                    : 'Automatic installs are off here: install the backend in the admin panel (This server).';
        };
        $('ocr-on').addEventListener('change', note);
        $('ocr-on').addEventListener('click', () => { ocrTouched = true; });
        note();
    }

    // The simple setup is there for the OCR: on by default (unless pinned), also
    // without a GPU, until the toggle was touched.
    let ocrTouched = false;
    function enterOcr() {
        if (purpose !== 'simple' || ocrTouched || $('ocr-on').disabled) return;
        $('ocr-on').checked = true;
        $('ocr-on').dispatchEvent(new Event('change'));
    }

    function setupPinned(p) {
        if (p.registration) {
            $('reg-pinned').textContent = 'Set by MOKURO_REGISTRATION_MODE: ' + p.registration + '.';
            $('reg-pinned').hidden = false;
            document.querySelectorAll('input[name="reg-mode"]').forEach((r) => {
                r.checked = r.value === p.registration;
                r.disabled = true;
            });
        }
        if (p.ssl != null) {
            $('ssl-group').hidden = true;
            $('ssl-pinned').textContent = 'HTTPS is set by MOKURO_SSL_ENABLED (' + (p.ssl ? 'on' : 'off') + ').';
            $('ssl-pinned').hidden = false;
        }
    }

    // ---- admin, remote access ------------------------------------------------------------

    // A server this computer alone reaches, with no readers: the password is optional
    // (the account then signs in from this computer only).
    const passwordOptional = () => purpose !== 'simple' && !!options.local_only && !!options.local && checked('readers') !== 'yes';

    function enterAdmin() {
        // The simple setup: one password for the account admin, and why it is asked.
        const simple = purpose === 'simple';
        $('admin-title').textContent = simple ? 'Admin password' : 'Admin account';
        $('admin-lede').textContent = simple
            ? ((options.simple && options.simple.password_reason) || '') + ' You sign in to it as admin.'
            : 'Manages users, settings and this server.';
        $('admin-username-group').hidden = simple;
        if (simple) $('admin-username').value = 'admin';
        const optional = passwordOptional();
        $('admin-password-optional').hidden = !optional;
        $('admin-password').required = !optional;
        $('admin-password-confirm').required = !optional;
    }

    function validateAdmin() {
        const username = $('admin-username').value.trim();
        const password = $('admin-password').value;
        if (!/^[a-zA-Z0-9_-]{3,32}$/.test(username)) return 'Username: 3–32 letters, digits, _ or -';
        if (!password && !$('admin-password-confirm').value && passwordOptional()) return null;
        if (password.length < 8) return 'Password: at least 8 characters';
        if (password !== $('admin-password-confirm').value) return 'The passwords differ';
        return null;
    }

    function remote() {
        const access = checked('access');
        const r = { access };
        if (access === 'dyndns') {
            r.dyndns = {
                provider: $('dd-provider').value,
                domain: $('dd-domain').value.trim(),
                token: $('dd-token').value.trim(),
                update_url: $('dd-url').value.trim(),
            };
        }
        if (!$('ssl-group').hidden) {
            r.ssl = { mode: $('ssl-mode').value, cert_file: $('cert-file').value.trim(), key_file: $('key-file').value.trim() };
        }
        r.cors_origins = $('cors').value.split('\n').map((s) => s.trim()).filter(Boolean);
        return r;
    }

    function validateRemote() {
        const r = remote();
        if (r.access === 'dyndns') {
            if (!r.dyndns.domain || !r.dyndns.token) return 'Dynamic DNS needs the domain and the token';
            if (r.dyndns.provider === 'generic' && !r.dyndns.update_url) return 'Enter the update URL';
        }
        if (r.ssl && r.ssl.mode === 'files' && (!r.ssl.cert_file || !r.ssl.key_file)) return 'Enter both certificate files';
        return null;
    }

    // ---- finish and Done -------------------------------------------------------------------

    // Sign in with the password (it buys a bearer token for this tab, as
    // /_static/nav.js does; it is not kept). An empty password: the admin without one,
    // from this computer (tries again while the server restarts onto its new address).
    async function signIn(username, password, tries) {
        for (let i = 0; i < (tries || 1); i++) {
            try {
                const t = await fetch('login/api/token', {
                    method: 'POST',
                    headers: { 'Content-Type': 'application/json' },
                    body: JSON.stringify({ username, password, kind: 'web', label: 'web page' }),
                });
                if (t.ok) {
                    const td = await t.json();
                    sessionStorage.setItem('mokuro_token', td.token);
                    sessionStorage.setItem('mokuro_user', JSON.stringify(td.user));
                    return td.token;
                }
            } catch (_) { /* restarting */ }
            if (i + 1 < (tries || 1)) await new Promise((r) => setTimeout(r, 1000));
        }
        return null;
    }

    // The admin without a password, once the server listens on this computer only (the
    // restart may still be draining the old listener): wait until the server names
    // the account to this page (GET login/api/local), then sign in.
    async function signInHere(username) {
        for (let i = 0; i < 60; i++) {
            try {
                const d = await getJSON('login/api/local');
                if (d.username) return signIn(d.username, '');
            } catch (_) { /* restarting */ }
            await new Promise((r) => setTimeout(r, 1000));
        }
        return signIn(username, '');
    }

    async function finish(btn) {
        btn.disabled = true;
        const simple = purpose === 'simple';
        const username = options.admin_preset ? 'admin' : $('admin-username').value.trim();
        const password = options.admin_preset || (simple && !simplePassword()) ? '' : $('admin-password').value;
        const readers = !simple && checked('readers') === 'yes';
        const payload = {
            purpose: simple ? 'simple' : 'host',
            admin: { username, password },
            registration: { mode: readers ? (checked('reg-mode') || 'self') : 'disabled' },
            library: { serve_readers: readers, link_progress: readers && isCloud() && $('readers-link').checked },
        };
        if (readers) payload.remote = remote();
        if (options.ocr) payload.ocr = { on: $('ocr-on').checked, backend: $('ocr-backend').value };
        if (lite()) payload.processor = { create: $('proc-create').checked };
        let data = {};
        let ok = false;
        try {
            const resp = await fetch('setup/api/complete', {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify(payload),
            });
            data = await resp.json().catch(() => ({}));
            ok = resp.ok;
        } catch (err) {
            data = { error: 'Connection error: ' + err.message };
        }
        btn.disabled = false;
        if (!ok) {
            const msg = data.error || 'Setup failed';
            if (readers && (/^(HTTPS|Dynamic DNS|remote|http)/i.test(msg) || /origin/.test(msg))) {
                show('step-remote');
                showError($('remote-error'), msg);
            } else if (path().includes('step-admin')) {
                show('step-admin');
                showError($('admin-error'), msg);
            } else {
                // No admin step here (the simple setup on this computer, a password
                // given at the container's creation): the error shows where Finish was.
                showError($(current === 'step-processor' ? 'proc-error' : 'ocr-error'), msg);
            }
            return;
        }
        // Sign the new admin in. The admin without a password signs in once the server
        // listens on this computer only (after its restart); a password given at the
        // container's creation is not known here (the login page then).
        const passwordless = !!data.passwordless;
        // In the desktop app the app signs this page in (no token: '' sends none).
        const token = data.in_app ? ''
            : passwordless || options.admin_preset ? null : await signIn(username, password);
        const notes = (data.notes || []).slice();
        if (simple) {
            notes.push(...simpleNotes(data));
        } else if (passwordless) {
            notes.push('The admin account has no password: sign in from this computer by leaving the password empty. Set one in Account before you share this server.');
        } else if (options.admin_preset) {
            notes.push('Sign in to the admin panel as admin, with the password given when this Bunko was made (MOKURO_ADMIN_PASSWORD or MOKURO_ADMIN_PASSWORD_FILE).');
        }
        if (data.ocr && data.ocr.message && !data.ocr.installing) notes.push(data.ocr.message);
        try { sessionStorage.setItem('mokuro_setup_notes', JSON.stringify(notes)); } catch (_) { /* fine */ }
        $('done-notes').replaceChildren(...notes.map((n) => {
            const li = document.createElement('li');
            li.textContent = n;
            return li;
        }));
        show('step-done');
        if (data.web_admin) {
            // Readers connect: the admin page left the desktop app for the web.
            $('done-admin').href = data.web_admin;
            $('done-admin').target = '_blank';
            $('done-admin').rel = 'noopener';
            $('done-text').textContent = 'Readers connect to this Bunko. Its admin page is on the web now: sign in there as '
                + (data.admin || username) + ', with the password you chose (' + data.web_admin + ').';
            return;
        }
        const pairing = data.processor && data.processor.username ? data.processor : null;
        if (pairing) showPairing(pairing, token);
        if (data.restarting && data.https) {
            const root = new URL('.', document.baseURI);
            root.protocol = 'https:';
            $('done-admin').href = new URL('_admin#server', root).href;
            $('done-text').textContent = 'Restarting with HTTPS…';
            await waitFor(new URL('api/health', root).href, 30);
            $('done-text').textContent = 'Sign in at the HTTPS address.';
            return;
        }
        if (isCloud()) {
            $('done-admin').href = '_admin#storage';
            let signedIn = token;
            if (data.restarting) {
                $('done-text').textContent = 'Opening the library: the server restarts…';
                // The desktop app's pages have no `api/health`: their own status answers.
                const inApp = !!document.querySelector('meta[name="mokuro-in-app"]');
                await waitFor(inApp ? 'setup/api/status' : 'api/health', 60);
            }
            if (passwordless) signedIn = await signInHere(data.admin || username);
            followFirstSync(signedIn);
            return;
        }
        if (pairing) {
            $('done-text').textContent = 'Pair a processor to start the OCR.';
            return;
        }
        window.location.href = '_admin#server';
    }

    // The simple setup's Done: what was set up, how to open the admin page, and how
    // readers connect later (a switch in the admin panel's Library tab).
    function simpleNotes(data) {
        const name = where === 'folder' ? $('folder-path').value.trim() : NAMES[where];
        const notes = [];
        if (data.in_app) {
            notes.push('Bunko adds OCR to the library in ' + name + '. Its admin page is in the Mokuro Bunko app: '
                + 'Open admin panel in the menu of its tray icon. Nothing is reachable from outside this computer.');
            notes.push('To let readers connect to Bunko later, switch on "Let readers connect" in the admin panel\'s Library tab: '
                + 'it makes an admin account with a password then.');
            return notes;
        }
        if (data.passwordless) {
            notes.push('Bunko adds OCR to the library in ' + name + ' and listens on this computer only. '
                + 'Its admin page opens here without a password: ' + new URL('_admin', document.baseURI).href + '.');
        } else {
            notes.push('Bunko adds OCR to the library in ' + name + '. Sign in to its admin page as admin'
                + (options.admin_preset ? ', with the password given when this Bunko was made.' : ', with the password you chose.'));
        }
        notes.push('To let readers connect to Bunko later, switch on "Let readers connect" in the admin panel\'s Library tab'
            + (data.passwordless ? ': it asks for a password then.' : '.'));
        return notes;
    }

    function showPairing(p, token) {
        // The mount root (the origin, unless the server sits under a sub-path).
        const url = new URL('.', document.baseURI).href.replace(/\/$/, '');
        $('done-pairing').hidden = false;
        $('done-pair-url').textContent = url;
        $('done-pair-user').textContent = p.username;
        $('done-pair-password').textContent = p.password;
        $('done-pair-command').textContent = 'mokuro-bunko processor setup --url ' + url + ' --username ' + p.username + ' --password-stdin';
        if (!token) return;
        const tick = async () => {
            try {
                const r = await getJSON('_admin/api/processors', token);
                const list = (r.processors || []).filter((x) => x && (x.connected !== false));
                if (list.length) {
                    const n = list[0];
                    $('done-pair-wait').textContent = 'Processor ' + (n.public_name || n.name || n.username || '') + ' connected.';
                    return;
                }
            } catch (_) { /* the server may be restarting */ }
            setTimeout(tick, 3000);
        };
        tick();
    }

    // Done for a cloud library: the first sync, then the OCR of the first volume owed.
    function followFirstSync(token) {
        $('done-progress').hidden = false;
        const name = NAMES[where];
        if (!token && !options.in_app) {
            $('done-text').textContent = 'Set up. Sign in to the admin panel to follow the first sync.';
            return;
        }
        $('done-text').textContent = 'Set up. Bunko now reads the library in ' + name + '.';
        let synced = false;
        let firstJob = null;
        let uploading = null; // the first OCR result seen waiting to go up
        let idle = 0; // polls with nothing to OCR and nothing owed
        const tick = async () => {
            let st = null;
            try { st = await getJSON('_admin/api/storage', token); } catch (_) { /* restarting */ }
            if (st && !synced) {
                const h = st.health || {};
                if (h.state === 'syncing') {
                    const d = (st.sync && st.sync.done) || h.done || 0;
                    const t = (st.sync && st.sync.total) || h.total || 0;
                    $('done-sync').textContent = t ? 'First sync: ' + d + ' of ' + t : 'First sync: ' + d + ' files listed so far…';
                    $('done-sync-bar').hidden = !t;
                    if (t) $('done-sync-fill').style.width = Math.min(100, (100 * d) / t).toFixed(1) + '%';
                } else if (h.state === 'online') {
                    synced = true;
                    $('done-sync-bar').hidden = true;
                    $('done-sync').textContent = 'In sync with ' + name + '.';
                } else if ((st.problems || []).length) {
                    const p = st.problems[0];
                    $('done-sync').textContent = p.text + (p.hint ? ' ' + p.hint : '');
                } else {
                    $('done-sync').textContent = 'Connecting to ' + name + '…';
                }
            }
            if (synced) {
                let q = null;
                try { q = await getJSON('queue/api/status', token); } catch (_) { /* OCR starting */ }
                // An OCR result the store still owes the cloud (the setup is accepted
                // once it has gone up).
                const owed = ((st && st.outbox && st.outbox.owed_ops) || []).filter((o) => /^ocr/.test(o.origin || '') && /\.mokuro$/.test(o.path || ''));
                if (owed.length && !uploading) uploading = owed[0].path;
                if (q) {
                    const jobs = [];
                    (q.machines || []).forEach((m) => (m.jobs || []).forEach((j) => jobs.push(j)));
                    const label = (j) => (j.series ? j.series + ' · ' : '') + (j.volume || '');
                    const pending = typeof q.pending_count === 'number' ? q.pending_count : (q.pending || []).length;
                    const claiming = st && st.lease && ['claiming', 'not-started'].includes(st.lease.state);
                    idle = jobs.length || pending || owed.length ? 0 : idle + 1;
                    if (jobs.length) {
                        const j = jobs[0];
                        if (!firstJob) firstJob = label(j);
                        $('done-ocr').textContent = 'OCR: ' + label(j) + ' — ' + Math.round(j.percent || 0) + '%';
                    } else if (uploading && owed.length) {
                        $('done-ocr').textContent = 'OCR\'d ' + uploading.replace(/\.mokuro$/, '') + '. ' + (claiming
                            ? 'Its .mokuro goes up to ' + name + ' once this Bunko holds the library\'s lease (in a moment, unless another Bunko is using the library: the Storage page then asks which one looks after it).'
                            : 'Uploading its .mokuro to ' + name + '…');
                    } else if (uploading) {
                        $('done-ocr').textContent = 'OCR\'d ' + uploading.replace(/\.mokuro$/, '') + ': its .mokuro is in ' + name + '. ' + (pending ? pending + ' more to go.' : 'Nothing else is owed.');
                        return;
                    } else if (pending) {
                        $('done-ocr').textContent = (q.machines || []).length
                            ? pending + ' volume' + (pending === 1 ? '' : 's') + ' wait for OCR…'
                            : pending + ' volume' + (pending === 1 ? '' : 's') + ' wait for OCR: ' + (lite() ? 'pair a processor.' : 'the OCR backend is getting ready (This server shows its install).');
                    } else if (idle >= 8) {
                        $('done-ocr').textContent = 'Every volume already has its OCR.';
                        return;
                    } else {
                        $('done-ocr').textContent = 'Looking for volumes to OCR…';
                    }
                }
            }
            setTimeout(tick, 2500);
        };
        tick();
    }

    // Wait until `url` answers (a restart), up to `secs` seconds.
    async function waitFor(url, secs) {
        const end = Date.now() + secs * 1000;
        await new Promise((r) => setTimeout(r, 1500));
        while (Date.now() < end) {
            try {
                await fetch(url, { mode: 'no-cors', cache: 'no-store' });
                return true;
            } catch (_) { /* not yet */ }
            await new Promise((r) => setTimeout(r, 1000));
        }
        return false;
    }

    document.addEventListener('DOMContentLoaded', async () => {
        try {
            const resp = await fetch('setup/api/status');
            const data = await resp.json();
            if (!data.needs_setup) {
                window.location.href = './';
                return;
            }
        } catch (_) { /* go on */ }
        try {
            const r = await fetch('setup/api/options');
            if (r.ok) options = await r.json();
        } catch (_) { /* the defaults */ }
        try {
            storage = await getJSON('setup/api/storage');
        } catch (_) { storage = null; }
        if (!options.local) {
            // Files on the server can be named on the server itself only.
            const files = document.querySelector('#ssl-mode option[value="files"]');
            if (files) files.remove();
        }
        setupOcr(options.ocr);
        setupPinned(options.pinned || {});
        setupWhere();
        setupPurpose();
        const given = new URLSearchParams(window.location.search).get('purpose');
        if (given === 'host' || (given === 'simple' && simpleOffered())) {
            asked = true;
            purpose = given;
            const radio = document.querySelector('input[name="purpose"][value="' + given + '"]');
            if (radio) radio.checked = true;
            // Nothing to go Back to: the purpose was the app's first screen.
            const back = document.querySelector('#step-where [data-prev]');
            if (back) back.hidden = true;
            show(path()[0]);
        } else {
            show('step-welcome');
        }

        $('start-btn').addEventListener('click', purposeNext);
        document.querySelectorAll('[data-prev]').forEach((b) => b.addEventListener('click', prev));
        document.querySelectorAll('[data-next]').forEach((b) => b.addEventListener('click', next));
        $('where-next').addEventListener('click', whereNext);
        $('pa-test').addEventListener('click', () => processorStep(false, $('pa-test')));
        $('pa-finish').addEventListener('click', () => processorStep(true, $('pa-finish')));
        document.querySelectorAll('input[name="pa-tls"]').forEach((r) => r.addEventListener('change', () => {
            $('pa-cert-group').hidden = checked('pa-tls') !== 'cert';
        }));
        $('connect-btn').addEventListener('click', () => connect(null));
        $('connect-paste-btn').addEventListener('click', pasteAddress);
        $('connect-paste-url').addEventListener('keydown', (ev) => { if (ev.key === 'Enter') { ev.preventDefault(); pasteAddress(); } });
        $('connect-back').addEventListener('click', () => { leaveConnect(); show('step-where'); });
        $('connect-code-link').addEventListener('click', (ev) => { ev.preventDefault(); connect('device'); });
        $('folder-browse').addEventListener('click', folderPicker);
        $('folder-path').addEventListener('keydown', (ev) => { if (ev.key === 'Enter') { ev.preventDefault(); connect(null); } });
        $('check-back').addEventListener('click', () => { setupConnect(); show('step-connect'); });
        $('check-next').addEventListener('click', next);
        $('check-create').addEventListener('click', createFolder);
        $('check-switch').addEventListener('click', switchPairing);
        document.querySelectorAll('input[name="readers"]').forEach((r) => r.addEventListener('change', readersLink));
        $('readers-next').addEventListener('click', next);
        $('admin-next').addEventListener('click', () => {
            const e = validateAdmin();
            showError($('admin-error'), e);
            if (!e) next();
        });
        $('remote-next').addEventListener('click', () => {
            const e = validateRemote();
            showError($('remote-error'), e);
            if (!e) next();
        });
        $('finish-btn').addEventListener('click', () => finish($('finish-btn')));
        $('proc-finish').addEventListener('click', () => finish($('proc-finish')));
        document.querySelectorAll('input[name="access"]').forEach((r) => r.addEventListener('change', () => {
            $('dyndns-fields').hidden = checked('access') !== 'dyndns';
        }));
        $('dd-provider').addEventListener('change', () => { $('dd-url-group').hidden = $('dd-provider').value !== 'generic'; });
        $('ssl-mode').addEventListener('change', () => {
            $('ssl-files').hidden = $('ssl-mode').value !== 'files';
            $('ssl-note').hidden = $('ssl-mode').value === 'off';
        });
    });
})();

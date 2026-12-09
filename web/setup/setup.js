// First-run setup (0.8 §11). The first step asks what this Bunko is for:
// - OCR for a Mokuro Reader library (the simple setup, full build): where the reader
//   keeps it (a folder, Google Drive, OneDrive, MEGA or a WebDAV server), Connect,
//   Check, OCR (a preset), its install, Done. No readers, no registration; from this
//   computer no admin password either (the server then listens on this computer only),
//   from another one a single admin password.
// - Hosting a library: where it lives (this computer too), Connect (one button: the
//   server picks the sign-in flow), Check, whether readers connect to this Bunko, the
//   admin account (then who may join and remote access, when readers connect), OCR
//   (full build: a preset, then its install) or "Connect a processor" (lite build), Done.
// - A processor for another Bunko (full build).
// The OCR step picks a preset (the server's, as the admin panel shows them) and the
// install step fetches what it needs, part by part (the backend pack, each model, a
// check that the engines start), with a Retry for a part that failed; setup may also
// finish while it goes on. Done follows the install, the first sync of a cloud library
// and the OCR of its first volume; a library on this disk opens the admin panel.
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
    let folderField = null; // the library folder field (_static/folder-field.js)
    let folderFieldNew = false; // made by this showing of the step (it looks by itself)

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
        // A folder says what it holds as it is chosen: no Check step of its own.
        if (isCloud()) p.push('step-connect');
        if (isCloud() && where !== 'folder') p.push('step-check');
        if (purpose === 'simple') {
            if (simplePassword()) p.push('step-admin');
            p.push('step-ocr');
            if (ocrHere()) p.push('step-install');
            p.push('step-done');
            return p;
        }
        p.push('step-readers');
        if (!options.admin_preset) p.push('step-admin');
        if (checked('readers') === 'yes') p.push('step-registration', 'step-remote');
        p.push(lite() ? 'step-processor' : 'step-ocr');
        if (ocrHere()) p.push('step-install');
        p.push('step-done');
        return p;
    }

    function show(id) {
        if (current === 'step-install' && id !== 'step-install') leaveInstall();
        current = id;
        const steps = path();
        // The OCR step's preset cards and the install's parts want a wider card.
        document.querySelector('.setup-card').classList.toggle('setup-card--wide', id === 'step-ocr' || id === 'step-install');
        document.querySelectorAll('.setup-step').forEach((el) => el.classList.toggle('active', el.id === id));
        const at = steps.indexOf(id);
        $('setup-progress').innerHTML = steps.slice(0, -1).map((_, i) =>
            '<span class="setup-dot' + (i <= at ? ' active' : '') + '"></span>').join('');
        const first = $(id).querySelector('input:not([type=radio]):not([type=checkbox]):not([disabled]), select, button.btn--primary');
        if (first && at > 0) first.focus();
        if (id === 'step-where') enterWhere();
        // A field made for another step (the wizard resumed past this one) looked at
        // the folder then: shown later, this step looks again.
        if (id === 'step-connect') enterConnect();
        else folderFieldNew = false;
        if (id === 'step-readers') enterReaders();
        if (id === 'step-registration') registrationSeen = true;
        if (id === 'step-admin') enterAdmin();
        if (id === 'step-ocr') enterOcr();
        if (id === 'step-install') enterInstall();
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

    // The simple setup reads OCR here unless told otherwise: known as soon as the
    // purpose is (the steps and their dots count the install step from then on).
    function purposeChosen() {
        if (purpose === 'simple' && !lite() && !ocrTouched && !$('ocr-elsewhere').disabled) {
            $('ocr-on').checked = true;
            $('ocr-elsewhere').checked = false;
        }
    }

    function purposeNext() {
        purpose = checked('purpose') || 'host';
        purposeChosen();
        // Kept by the server while setup is owed: any way back in resumes past this.
        if (purpose === 'simple' || purpose === 'host') {
            postJSON('setup/api/purpose', { purpose }).catch(() => { /* asked again then */ });
        }
        next();
    }

    // An unfinished setup resumes where it stands (the server knows): past a library
    // connected in it, and at the install while one runs, or ended, for it. Back still
    // leads to the earlier steps.
    async function resumeAt() {
        const first = path()[0];
        const conf = (storage && storage.configured) || {};
        if (!storage || !conf.backend || conf.backend === 'local') return first;
        where = conf.backend;
        const radio = document.querySelector('input[name="where"][value="' + where + '"]');
        if (radio) radio.checked = true;
        setupConnect();
        if (where !== 'folder') {
            // A cloud library: its Check, once the sign-in went through.
            let s = null;
            try { s = await getJSON('setup/api/storage/connect'); } catch (_) { /* connect again */ }
            if (!s || s.state !== 'connected') return 'step-connect';
            check = s.check;
            renderCheck(s);
            return 'step-check';
        }
        if (!lite()) {
            let st = null;
            try { st = await getJSON('setup/api/ocr/install'); } catch (_) { /* none */ }
            // The install this setup asked for (not any install of this server: an
            // optional pack, or one the admin pages started, is no step of the setup).
            if (st && st.asked) {
                // OCR is on this computer.
                $('ocr-on').checked = true;
                $('ocr-elsewhere').checked = false;
                try {
                    ocrStep = await getJSON('setup/api/ocr?backend=' + encodeURIComponent($('ocr-backend').value || 'auto'));
                    ocrStepFor = $('ocr-backend').value || 'auto';
                } catch (_) { /* the step loads it again */ }
                const preset = (ocrStep && ocrStep.current) || 'default';
                chosen = { preset, backend: $('ocr-backend').value || 'auto', label: labelOf(preset) };
                adoptInstall(st);
                // The simple setup asks nothing else after the library (the admin
                // password aside): it goes on at the install. Hosting still owes its
                // own steps (readers, who may join, the admin): it goes on after the
                // library, and the install step comes again in its turn.
                if (purpose === 'simple' && !simplePassword()) return 'step-install';
            }
        }
        const p = path();
        return p[p.indexOf('step-connect') + 1] || first;
    }

    // "Change what this Bunko is for": the purpose is forgotten and asked again.
    async function changePurpose(ev) {
        ev.preventDefault();
        try { await postJSON('setup/api/purpose', { purpose: null }); } catch (_) { /* asked anyway */ }
        asked = false;
        const back = document.querySelector('#step-where [data-prev]');
        if (back) back.hidden = false;
        $('where-change').hidden = true;
        show('step-welcome');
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
        let configured = (storage && storage.configured && storage.configured.backend) || lib.backend || 'local';
        // Nothing connected yet, but a library was chosen before the wizard was quit:
        // that one again.
        const draft = options.draft || {};
        if (configured === 'local' && draft.where) configured = draft.where;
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
        if (!storage) {
            // This server cannot change where its library lives (an older one).
            document.querySelectorAll('input[name="where"]').forEach((r) => { r.disabled = r.value !== 'local'; });
        }
    }

    // The library chosen so far (its kind; a folder's typed path), kept by the server
    // until setup ends so a wizard quit before connecting it offers it again. Nothing
    // secret: kind and folder path only.
    let draftSent = '';
    function keepDraft(kind, path) {
        const body = kind === 'folder' && path ? { where: kind, path } : { where: kind };
        const text = JSON.stringify(body);
        if (text === draftSent) return;
        draftSent = text;
        postJSON('setup/api/draft', body).catch(() => { draftSent = ''; });
    }

    async function whereNext() {
        where = checked('where') || 'local';
        showError($('where-error'), '');
        keepDraft(where, where === 'folder' ? ((folderField && folderField.value()) || (options.draft || {}).path || '') : '');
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
            ? 'The folder Mokuro Reader\'s Local Folder uses. Bunko works on it where it is.'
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
        if (where === 'folder') setupFolderField(conf);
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
        // The folder step's one button goes on: what the folder holds is already shown.
        $('connect-btn').textContent = where === 'folder' ? 'Next' : 'Connect';
        // The folder field holds it back while it has no usable folder (its onLook).
        $('connect-btn').disabled = false;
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
        if (where === 'folder') {
            body.path = folderField ? folderField.value() : '';
            // The server refuses a folder it cannot write for this purpose too.
            if (purpose === 'simple') body.purpose = 'simple';
        }
        if (flow) body.flow = flow;
        return body;
    }

    function validateConnect() {
        if (where === 'folder') {
            if (!folderField || !folderField.value()) return 'Choose the library folder, or type its path.';
            // The server's own refusal, already shown under the field.
            const look = folderField.current();
            if (look && look.usable === false) return look.detail || look.title;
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
                if (s.provider === 'folder') {
                    folderConnected(s);
                    return;
                }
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

    // ---- the library folder (Local folder) ---------------------------------------------

    // The field (_static/folder-field.js): the path on file (fixed when
    // MOKURO_LIBRARY_PATH sets it), "Choose folder…" (the system's dialog in Bunko's
    // window, a folder sheet in a browser on this computer), and what the server finds
    // in the folder, shown as soon as it is chosen or typed.
    function setupFolderField(conf) {
        const lib = options.library || {};
        // Made once; the step looks at the folder again each time it is shown
        // (enterConnect).
        if (folderField) return;
        folderFieldNew = true;
        const pinned = (conf.pinned || {}).path || (options.pinned || {}).path || '';
        folderField = window.BunkoFolderField.attach($('folder-field'), {
            id: 'folder-path',
            pinned,
            value: conf.path || (options.draft || {}).path || lib.path || '',
            context: () => getJSON('setup/api/storage/folder'),
            // The simple setup only saves OCR: there a folder Bunko cannot write is refused.
            look: (p) => getJSON('setup/api/storage/folder?path=' + encodeURIComponent(p)
                + (purpose === 'simple' ? '&purpose=simple' : '')),
            list: (p) => getJSON('setup/api/fs?path=' + encodeURIComponent(p)),
            onEnter: () => connect(null),
            onLook: (look) => {
                if (where !== 'folder') return;
                showError($('connect-error'), '');
                // Nothing to go on with: an empty field, or a folder Bunko cannot use.
                const empty = !$('folder-path').value.trim();
                if (look && !empty) keepDraft('folder', $('folder-path').value.trim());
                if (!attempting) $('connect-btn').disabled = empty || (!!look && look.usable === false);
            },
        });
    }

    // The folder step shown (on its way forward, or back from a later step): the field
    // looks at the folder again, as it may have changed meanwhile (Bunko made a folder
    // that was not there; files were added). A field made just now looks by itself.
    function enterConnect() {
        if (where !== 'folder' || !folderField) return;
        if (folderFieldNew) {
            folderFieldNew = false;
            return;
        }
        folderField.refresh();
    }

    // The folder is connected (its Check ran): a folder that is not there yet is made
    // now (what the field said would happen), then the wizard goes on.
    async function folderConnected(s) {
        const c = s.check || {};
        $('connect-live').hidden = true;
        if (!c.found) {
            try {
                await postJSON('setup/api/storage/connect/create', {});
            } catch (e) {
                showError($('connect-error'), e.message);
                return;
            }
        }
        next();
    }

    // ---- readers -----------------------------------------------------------------------

    let readersSet = false;
    let registrationSeen = false;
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

    // ---- OCR (full build): a preset, then its install ---------------------------------

    const P = () => window.BunkoPresets;
    let ocrStep = null; // GET setup/api/ocr for the backend shown
    let ocrStepFor = null; // that backend
    let ocrTouched = false; // the "another computer" choice was touched
    let chosen = null; // {preset, backend} the install was started for
    let installPolling = null;
    let installStatus = null; // the last status, and when it came
    let installAt = 0;

    // OCR here (the install step follows), or on another computer (a processor).
    const ocrHere = () => !lite() && $('ocr-on').checked;

    function gpus(hw) {
        const g = [];
        // A name that starts with its vendor ("NVIDIA GeForce …") is not prefixed again.
        const withVendor = (v, names) => names.map((n) => (String(n).toLowerCase().startsWith(v.toLowerCase() + ' ') ? n : v + ' ' + n)).join(', ');
        if (hw.nvidia_gpus && hw.nvidia_gpus.length) g.push(withVendor('NVIDIA', hw.nvidia_gpus));
        else if (hw.nvidia_driver) g.push('NVIDIA (driver ' + hw.nvidia_driver + ')');
        if (hw.amd_gfx && hw.amd_gfx.length) g.push(withVendor('AMD', hw.amd_gfx));
        if (hw.vulkan_gpus && hw.vulkan_gpus.length) g.push(hw.vulkan_gpus.join(', '));
        return g.join('; ');
    }

    // The admin panel's tab for this machine: "This server" while readers connect.
    const machineTab = () => (purpose !== 'simple' && checked('readers') === 'yes' ? 'This server' : 'This computer');

    function setupOcr(o) {
        if (!o) return;
        // The simple setup is there for the OCR: on, also without a GPU. Hosting: on
        // with a usable GPU, as before.
        $('ocr-on').checked = purpose === 'simple' ? true : !!o.default_on;
        const sel = $('ocr-backend');
        sel.replaceChildren(...o.choices.map((c) => {
            const opt = document.createElement('option');
            opt.value = c.id;
            opt.textContent = c.id === 'auto' ? 'Automatic (' + (o.hardware.auto_variant === 'cpu' && !o.hardware.vulkan_pack ? 'the CPU' : 'the card') + ')' : c.label;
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
            $('ocr-elsewhere').disabled = true;
        }
        $('ocr-elsewhere').checked = !$('ocr-on').checked;
        $('ocr-elsewhere').addEventListener('change', () => {
            ocrTouched = true;
            $('ocr-on').checked = !$('ocr-elsewhere').checked;
            ocrLayout();
        });
        sel.addEventListener('change', () => loadOcrStep());
    }

    function enterOcr() {
        if (lite()) return;
        if (purpose === 'simple' && !ocrTouched && !$('ocr-elsewhere').disabled) {
            $('ocr-on').checked = true;
            $('ocr-elsewhere').checked = false;
        }
        ocrLayout();
        // An install folder that lacked the pack is looked at again: the file may be
        // there now.
        const missing = ocrStep && ocrStep.machine && ocrStep.machine.pack && ocrStep.machine.pack.missing;
        if (!ocrStep || ocrStepFor !== $('ocr-backend').value || missing) loadOcrStep(!!missing);
    }

    // What the step shows for "here" or "another computer".
    function ocrLayout() {
        const here = ocrHere();
        $('ocr-here').hidden = !here;
        $('ocr-next').hidden = !here;
        $('finish-btn').hidden = here;
        $('ocr-elsewhere-text').textContent = purpose === 'simple'
            ? 'Another computer will read the OCR (a processor): install nothing here. It needs this Bunko on the network, set up later in the admin panel (Processors).'
            : 'Another computer will read the OCR (a processor): install nothing here.';
        const note = $('ocr-note');
        note.hidden = here;
        const cpuOnly = ocrStep && ocrStep.machine && !ocrStep.machine.card;
        note.textContent = here ? '' : 'No volume is read until a processor is paired (admin panel, Processors). To read the OCR on this computer instead'
            + (cpuOnly ? ' (it has no graphics card: its CPU reads more slowly)' : '')
            + ', untick the box below; the admin panel (' + machineTab() + ') can also turn it on later.';
        showError($('ocr-error'), '');
        // Here, the line on what this computer reads with says it.
        $('ocr-lede').hidden = here;
        $('ocr-lede').textContent = 'Bunko reads the text of every volume and saves it beside the volume.';
    }

    // `quiet`: a look again (no "Checking…" line; drawn again only when the answer
    // changed), as while the install folder lacks this computer's pack.
    async function loadOcrStep(quiet) {
        const backend = $('ocr-backend').value || 'auto';
        ocrStepFor = backend;
        if (!quiet) $('ocr-uses').textContent = 'Checking this computer…';
        try {
            const d = await getJSON('setup/api/ocr?backend=' + encodeURIComponent(backend));
            if (ocrStepFor !== backend) return;
            const same = quiet && ocrStep && JSON.stringify(d) === JSON.stringify(ocrStep);
            ocrStep = d;
            if (!same) {
                renderOcrStep();
                ocrLayout();
            }
        } catch (e) {
            if (!quiet) {
                $('ocr-uses').textContent = '';
                showError($('ocr-error'), e.message);
            }
        }
        watchPackFolder();
    }

    // While the install folder lacks this computer's pack, the step looks again every
    // few seconds by itself (Bunko's window has no reload), until it is there or the
    // step is left (coming back looks again).
    let packRecheck = null;
    const PACK_RECHECK_MS = 5000;
    function watchPackFolder() {
        clearTimeout(packRecheck);
        packRecheck = null;
        const pack = (ocrStep && ocrStep.machine && ocrStep.machine.pack) || {};
        if (!pack.missing) return;
        packRecheck = setTimeout(() => {
            packRecheck = null;
            if ($('step-ocr').classList.contains('active')) loadOcrStep(true);
        }, PACK_RECHECK_MS);
    }

    // Where the install folder was set, in words, and how to stop using it. A value
    // from the variable is also written to config.yaml when the setup saves the
    // settings (every MOKURO_* value is), so both places are named then.
    function folderSetBy(pack) {
        return pack.from_set_by === 'MOKURO_OCR_INSTALL_FROM'
            ? { by: 'the variable MOKURO_OCR_INSTALL_FROM', undo: 'unset that variable, remove ocr.install_from from config.yaml if it is there too,' }
            : { by: 'ocr.install_from in config.yaml', undo: 'remove that line' };
    }

    function selectedPreset() {
        const r = document.querySelector('input[name="setup-preset"]:checked');
        return r ? r.value : null;
    }

    // The pack's install fetches NVIDIA's CUDA libraries on top of it, and their size
    // is not known before it starts (its pack.json could not be read).
    const cudaUnknown = (pack) => !pack.in_place && !pack.missing && !pack.external_included
        && pack.external_bytes === null && String(pack.variant || '').startsWith('cu');

    // The CUDA libraries' own part of a download line, or null.
    function cudaPart(pack) {
        if (pack.in_place || pack.missing) return null;
        if (cudaUnknown(pack)) return 'NVIDIA\'s CUDA libraries from PyPI (size known once the install starts)';
        if (pack.external_bytes > 0) return 'NVIDIA\'s CUDA libraries ' + P().sizeText(pack.external_bytes) + ' from PyPI (once)';
        return null;
    }

    // `about 614 MB` for an estimate.
    const sizeOf = (bytes, about) => (bytes == null ? 'a size not known yet' : (about ? 'about ' : '') + P().sizeText(bytes));

    function renderOcrStep() {
        const d = ocrStep;
        if (!d || !d.offered) return;
        const m = d.machine || {};
        const uses = $('ocr-uses');
        uses.replaceChildren(document.createTextNode('Bunko reads the text of every volume. This computer reads it with '));
        const strong = document.createElement('strong');
        strong.textContent = m.uses || 'the CPU';
        uses.append(strong, document.createTextNode(
            m.card || gpus(m.hardware || {}) ? '.' : ' (no graphics card found: slower, and every preset works).'));
        const pack = m.pack || {};
        const keep = selectedPreset() || (d.presets.some((p) => p.id === d.current && p.offered) ? d.current : d.default);
        const cards = d.presets.map((p) => {
            // What is already here is named so, and only what remains counts.
            const parts = [];
            // NVIDIA's CUDA libraries, fetched from PyPI by the install on top of the
            // pack: their own part, or without a figure when it is not known yet.
            const cuda = cudaPart(pack);
            parts.push(pack.in_place ? 'backend pack already here'
                : pack.missing ? 'backend pack: not in the install folder'
                : pack.external_included && String(pack.variant || '').startsWith('cu')
                    ? 'backend pack with NVIDIA\'s CUDA libraries ' + P().sizeText(pack.bytes) + ' (once)'
                    : pack.source === 'folder' ? 'backend pack ' + P().sizeText(pack.bytes) + ' from the install folder'
                    : pack.source === 'bundled' ? 'backend pack ' + P().sizeText(pack.bytes) + ' from the files bundled with Bunko'
                    : 'backend pack ' + P().sizeText(pack.bytes) + ' (once)');
            if (cuda) parts.push(cuda);
            (p.downloads || []).forEach((x) => parts.push(x.model + (x.present ? ' already here' : ' ' + P().sizeText(x.bytes))));
            const remains = p.total_bytes > 0;
            const more = cudaUnknown(pack) ? 'Downloads more than ' : 'Downloads about ';
            const foot = '<span class="preset-card__download">' + (remains
                ? '<strong>' + P().esc(more + P().sizeText(p.total_bytes)) + '</strong>: ' + P().esc(parts.join(' · '))
                : '<strong>Nothing to download</strong>: ' + P().esc(parts.join(' · '))) + '</span>';
            return P().cardHtml(p, { name: 'setup-preset', checked: p.id === keep && p.offered, foot });
        });
        $('ocr-presets').innerHTML = cards.join('');
        if (!selectedPreset()) {
            const def = document.querySelector('input[name="setup-preset"][value="' + d.default + '"]');
            if (def && !def.disabled) def.checked = true;
        }
        $('ocr-presets').hidden = !!d.layers_pinned;
        $('ocr-presets-note').textContent = d.layers_pinned
            ? d.layers_pinned + ' sets the layers here: Bunko installs what they need.'
            : 'Each layer writes its own OCR file. Your own list of layers can be set up later, under OCR in the admin panel.';
        if (pack.source === 'folder' && !pack.in_place && !pack.missing) {
            $('ocr-presets-note').textContent += ' The backend pack comes from ' + pack.from + ' (set by ' + folderSetBy(pack).by + ').';
        }
        // The install folder lacks this computer's pack: said before Install (the
        // install takes the pack from that folder only, so it would fail).
        const miss = $('ocr-pack-missing');
        miss.hidden = !pack.missing;
        miss.replaceChildren();
        if (pack.missing) {
            const set = folderSetBy(pack);
            miss.append(document.createTextNode('The install folder ' + pack.from + ' (set by ' + set.by + ') has no ' + pack.missing
                + ', the backend pack this computer needs. Put that file there: this step sees it by itself. To download it instead, '
                + set.undo + ' and start Bunko again. '));
            const again = document.createElement('button');
            again.type = 'button';
            again.className = 'btn btn--secondary btn--sm';
            again.id = 'ocr-pack-recheck';
            again.textContent = 'Check again';
            again.addEventListener('click', async () => {
                again.disabled = true;
                await loadOcrStep(true);
                again.disabled = false;
            });
            miss.append(again);
        }
    }

    // Install: the choice is saved and its install starts (or, already started for the
    // same choice, the install step shows it again).
    async function ocrNext(btn) {
        showError($('ocr-error'), '');
        const preset = selectedPreset() || (ocrStep && ocrStep.default) || 'default';
        const backend = $('ocr-backend').value || 'auto';
        const same = chosen && chosen.preset === preset && chosen.backend === backend;
        if (!same) {
            btn.disabled = true;
            try {
                const r = await postJSON('setup/api/ocr', { preset, backend });
                chosen = { preset, backend, label: labelOf(preset), plan: plannedParts(preset) };
                adoptInstall(r.status);
            } catch (e) {
                showError($('ocr-error'), e.message);
                return;
            } finally {
                btn.disabled = false;
            }
        }
        next();
    }

    // What the install will go through, from the step's facts: shown as waiting until
    // the install itself names its parts.
    function plannedParts(id) {
        const out = [];
        const m = (ocrStep && ocrStep.machine) || {};
        const pack = m.pack || {};
        const p = ocrStep && ocrStep.presets.find((x) => x.id === id);
        if (!pack.in_place) {
            const total = pack.bytes == null ? null : pack.bytes + (pack.external_bytes || 0);
            out.push({ id: 'pack', label: pack.variant === 'cpu' ? 'Backend pack for the CPU' : 'Backend pack for this card', state: 'waiting', total_bytes: total });
        }
        ((p && p.downloads) || []).filter((x) => !x.present).forEach((x) => {
            out.push({ id: 'model:' + x.model, label: x.model, state: 'waiting', total_bytes: x.bytes });
        });
        out.push({ id: 'check', label: 'Check that the engines start', state: 'waiting' });
        return out;
    }

    // The install's own parts, and the planned ones it has not reached yet.
    function shownParts(i, running) {
        const have = (i && i.parts) || [];
        const plan = (chosen && chosen.plan) || [];
        if (!running) return have;
        const models = have.some((p) => p.id.startsWith('model:'));
        const rest = plan.filter((p) => !have.some((h) => h.id === p.id)
            && !(p.id.startsWith('model:') && models)
            && !(p.id === 'pack' && (have.length || chosen.packDone)));
        const out = have.concat(rest);
        // Nothing reported yet: the first planned part is what runs.
        if (!have.length && out.length) {
            out[0] = Object.assign({}, out[0], { state: 'running', stage: 'checking', started: i && i.since ? Math.floor(Date.parse(i.since) / 1000) : null });
        }
        return out;
    }

    function labelOf(id) {
        const p = ocrStep && ocrStep.presets.find((x) => x.id === id);
        return p ? p.label : id;
    }

    function enterInstall() {
        renderInstall();
        pollInstall();
    }

    function leaveInstall() {
        if (installPolling) clearTimeout(installPolling);
        installPolling = null;
    }

    function adoptInstall(s) {
        installStatus = s || null;
        installAt = Date.now();
        // The pack in place: a retry does not fetch it again.
        const parts = (s && s.install && s.install.parts) || [];
        if (chosen && parts.some((p) => p.id === 'pack' && p.state === 'done')) chosen.packDone = true;
    }

    async function pollInstall() {
        leaveInstall();
        const tick = async () => {
            try {
                adoptInstall(await getJSON('setup/api/ocr/install'));
                showError($('install-error'), '');
            } catch (e) {
                showError($('install-error'), e.message);
            }
            renderInstall();
            if (current === 'step-install') installPolling = setTimeout(tick, 1000);
        };
        tick();
    }

    // Seconds since `t` (Unix seconds), on the server's clock.
    function since(t) {
        const now = (installStatus && installStatus.now) || 0;
        return Math.max(0, now + (Date.now() - installAt) / 1000 - t);
    }

    function clock(secs) {
        const s = Math.round(secs);
        return Math.floor(s / 60) + ':' + String(s % 60).padStart(2, '0');
    }

    const STAGES = {
        checking: 'checking what is needed',
        waiting: 'waiting for another install on this computer',
        downloading: 'downloading',
        unpacking: 'unpacking and checking each file',
        libraries: "fetching NVIDIA's CUDA libraries",
        loading: 'starting the engines',
    };

    function partState(p) {
        if (p.state === 'done') return 'done';
        if (p.state === 'failed') return 'failed';
        if (p.state === 'waiting') return 'waiting';
        const what = STAGES[p.stage] || 'working';
        return p.percent != null && p.stage !== 'loading' ? what + ' · ' + p.percent + '%' : what;
    }

    function partLine(p) {
        const bits = [];
        if (p.state === 'failed') return p.message || 'failed';
        if (p.total_bytes != null) {
            bits.push(p.state === 'done' || (p.state === 'waiting' && !p.done_bytes) ? P().sizeText(p.total_bytes)
                : P().sizeText(p.done_bytes || 0) + ' of ' + P().sizeText(p.total_bytes));
        } else if (p.done_bytes) {
            bits.push(P().sizeText(p.done_bytes));
        }
        if (p.message && p.state !== 'waiting') bits.push(p.message);
        else if (p.message && p.state === 'waiting') bits.push(p.message);
        if (p.started != null) {
            const secs = p.state === 'running' ? since(p.started) : (p.ended != null ? p.ended - p.started : null);
            if (secs != null && (p.state === 'running' || secs >= 1)) bits.push(clock(secs) + (p.state === 'running' ? ' so far' : ''));
        }
        return bits.join(' · ');
    }

    function partItem(p, canRetry) {
        const li = document.createElement('li');
        li.className = 'install-part install-part--' + p.state;
        const head = document.createElement('div');
        head.className = 'install-part__head';
        const mark = document.createElement('span');
        mark.className = 'install-part__mark';
        mark.setAttribute('aria-hidden', 'true');
        if (p.state === 'running') {
            const spin = document.createElement('span');
            spin.className = 'install-spin';
            mark.appendChild(spin);
        } else {
            mark.textContent = p.state === 'done' ? '✓' : p.state === 'failed' ? '✕' : '·';
        }
        const name = document.createElement('span');
        name.className = 'install-part__name';
        name.textContent = p.id.startsWith('model:') ? 'Model: ' + p.label : p.label;
        const state = document.createElement('span');
        state.className = 'install-part__state';
        state.textContent = partState(p);
        head.append(mark, name, state);
        li.appendChild(head);
        const text = partLine(p);
        if (text) {
            const line = document.createElement('p');
            line.className = 'install-part__line';
            line.textContent = text;
            li.appendChild(line);
        }
        if (p.state === 'running') {
            const bar = document.createElement('div');
            bar.className = 'progress-bar' + (p.percent == null || p.stage === 'loading' ? ' progress-bar--busy' : '');
            const fill = document.createElement('div');
            fill.className = 'progress-bar__fill';
            if (p.percent != null && p.stage !== 'loading') fill.style.width = Math.min(100, p.percent) + '%';
            bar.appendChild(fill);
            li.appendChild(bar);
        }
        if (p.state === 'failed' && canRetry) {
            const b = document.createElement('button');
            b.type = 'button';
            b.className = 'btn btn--secondary btn--sm install-part__retry';
            b.textContent = 'Retry';
            b.addEventListener('click', () => retryInstall(b));
            li.appendChild(b);
        }
        return li;
    }

    async function retryInstall(btn) {
        btn.disabled = true;
        showError($('install-error'), '');
        try {
            adoptInstall(await postJSON('setup/api/ocr/install', {}));
        } catch (e) {
            showError($('install-error'), e.message);
        } finally {
            btn.disabled = false;
        }
        renderInstall();
    }

    function renderInstall() {
        const s = installStatus || {};
        const i = s.install || null;
        const running = !!s.running;
        const failed = !!(i && i.state === 'failed');
        const ready = !!s.ready;
        const label = chosen ? chosen.label : 'Default';
        $('install-title').textContent = ready ? 'OCR is ready' : failed ? 'The OCR install stopped' : 'Installing OCR';
        $('install-lede').textContent = ready
            ? 'Everything the ' + label + ' preset reads with is on this computer, and its engines start.'
            : failed && !running
                ? 'Part of what the ' + label + ' preset reads with could not be installed.'
                : 'Bunko is fetching what the ' + label + ' preset reads with. You can wait here, or finish now and let it go on.';
        const parts = shownParts(i, running);
        const list = parts.length ? parts.map((p) => partItem(p, failed && !running))
            : [partItem({
                id: 'all', label: ready ? 'Backend and models' : 'Getting ready',
                state: ready ? 'done' : (running ? 'running' : 'waiting'),
                stage: running ? 'checking' : '',
                message: ready ? 'already on this computer' : (i && i.message) || '',
                started: i && i.since ? Math.floor(Date.parse(i.since) / 1000) : null,
            }, false)];
        $('install-parts').replaceChildren(...list);
        const overall = $('install-overall');
        if (ready) {
            overall.textContent = 'OCR on this computer is ready: new volumes are read as soon as setup ends.';
        } else if (failed) {
            const named = parts.some((p) => p.state === 'failed');
            const again = /trying again in (\d+) min/.exec(i.message || '');
            overall.textContent = (named ? '' : (i.message || 'The install failed.') + ' ')
                + (i.action && i.needs_owner ? i.action + ' ' : '')
                + (again
                    ? 'Retry, or finish now: Bunko tries again by itself in ' + again[1] + ' min, and the last page can retry too.'
                    : 'Retry, or finish now and retry from the last page.');
        } else if (running && i && i.since) {
            overall.textContent = 'Working for ' + clock(since(Date.parse(i.since) / 1000)) + '.';
        } else if (!running && !ready) {
            overall.textContent = (i && i.message) || 'The install has not started.';
        } else {
            overall.textContent = '';
        }
        // A failure with nothing listed (it never started): one Retry for it all.
        if (failed && !parts.some((p) => p.state === 'failed') && !running) {
            const b = document.createElement('button');
            b.type = 'button';
            b.className = 'btn btn--secondary btn--sm';
            b.textContent = 'Retry';
            b.addEventListener('click', () => retryInstall(b));
            overall.append(' ', b);
        }
        $('install-back').disabled = running;
        $('install-finish').disabled = !ready;
        $('install-finish').hidden = !ready;
        $('install-background').hidden = ready;
        // A failure: OCR stays chosen, and Bunko tries the install again (in a few
        // minutes, and at its next starts, a few times at most); the tray and the
        // admin page say how it went and keep a Retry.
        $('install-background').textContent = failed ? 'Finish, and try the install again later' : 'Finish now, keep installing';
        $('install-background-note').textContent = failed
            ? 'Bunko tries the install again in a few minutes and when it next starts; the tray icon and the admin page say how it went, with a Retry.'
            : 'Bunko keeps installing after setup: the last page and the tray icon say when OCR is ready.';
        $('install-background-note').hidden = ready;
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
        leaveInstall();
        btn.disabled = true;
        const simple = purpose === 'simple';
        const username = options.admin_preset ? 'admin' : $('admin-username').value.trim();
        const password = options.admin_preset || (simple && !simplePassword()) ? '' : $('admin-password').value;
        const readers = !simple && checked('readers') === 'yes';
        // Only the answers this page was given: a step it never showed (a reload that
        // resumed past it) sends none, and the server asks for it.
        const payload = {
            purpose: simple ? 'simple' : 'host',
            admin: { username, password },
            library: { link_progress: readers && isCloud() && $('readers-link').checked },
        };
        if (simple || checked('readers')) payload.library.serve_readers = readers;
        if (!readers) payload.registration = { mode: 'disabled' };
        else if (registrationSeen) payload.registration = { mode: checked('reg-mode') || 'self' };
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
                showError($(current === 'step-processor' ? 'proc-error'
                    : current === 'step-install' ? 'install-error' : 'ocr-error'), msg);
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
            // The state leads (followFirstSync); two quiet lines say what is for later.
            showLater(simpleLater(data));
            // Nothing there is needed: the button is there for later.
            $('done-admin').classList.replace('btn--primary', 'btn--secondary');
            if (data.in_app) offerAutostart();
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

    // The simple setup's Done, after the state: where the admin page is, and that
    // readers can be let in later. Two short lines.
    function simpleLater(data) {
        const admin = data.in_app
            ? 'Settings: Open admin panel in the Bunko tray icon\'s menu.'
            : data.passwordless
                ? 'Settings: ' + new URL('_admin', document.baseURI).href + ' (on this computer, no password).'
                : 'Settings: the admin page, as admin' + (options.admin_preset ? ' (the password given when this Bunko was made).' : ' (the password you chose).');
        return [admin, 'Readers can be let in later: Let readers connect, in the Library tab.'];
    }

    function showLater(lines) {
        const ul = $('done-later');
        ul.replaceChildren(...lines.map((t) => {
            const li = document.createElement('li');
            li.textContent = t;
            return li;
        }));
        ul.hidden = !lines.length;
    }

    // A long path, shortened in the middle (the whole of it in the title).
    function shortPath(p, max) {
        const n = max || 48;
        if (p.length <= n) return p;
        const head = Math.ceil((n - 1) * 0.4);
        return p.slice(0, head) + '\u2026' + p.slice(p.length - (n - 1 - head));
    }

    // The library, named once: a folder by its (shortened) path, a cloud by its name.
    function libraryName() {
        return where === 'folder' ? $('folder-path').value.trim() : NAMES[where];
    }

    // "Start Bunko when I sign in" (the desktop app's own window only): the tray's login
    // item, through the admin API (the server sets it). This program's item: ticked.
    // Another copy's: unticked with a word, nothing written until it is ticked. None:
    // ticked and written as the page shows it (the default). A change applies at once.
    async function offerAutostart() {
        let a = null;
        try { a = await getJSON('_admin/api/machine/autostart', ''); } catch (_) { return; }
        if (!a || !a.available) return;
        const box = $('done-autostart-on');
        const apply = async (on) => {
            try {
                const r = await fetch('_admin/api/machine/autostart', {
                    method: 'PUT',
                    headers: { 'Content-Type': 'application/json' },
                    body: JSON.stringify({ on }),
                });
                const d = await r.json().catch(() => ({}));
                if (r.ok) box.checked = !!d.on;
            } catch (_) { /* the next change tries again */ }
        };
        box.checked = !a.other;
        $('done-autostart-other').hidden = !a.other;
        $('done-autostart').hidden = false;
        box.addEventListener('change', () => {
            $('done-autostart-other').hidden = true;
            apply(box.checked);
        });
        if (!a.on && !a.other) apply(true);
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

    // Done: the OCR install on this computer, live, until OCR is ready (the admin API:
    // setup is over, so the setup's own routes answer no more).
    let doneInstall = null; // the last state seen
    function followInstall(token) {
        if (!ocrHere()) return;
        const line = $('done-install');
        line.hidden = false;
        const tick = async () => {
            let s = null;
            try { s = await getJSON('_admin/api/machine/install', token); } catch (_) { /* restarting */ }
            if (s) {
                doneInstall = s;
                const i = s.install || {};
                const parts = i.parts || [];
                const now = parts.find((p) => p.state === 'running');
                const bar = $('done-install-bar');
                if (s.ready) {
                    line.textContent = 'OCR is ready on this computer.';
                    bar.hidden = true;
                    $('done-auto').hidden = false;
                    // Followed until this server's OCR answers too (the queue then).
                    if (s.ocr_up) return;
                    setTimeout(tick, 2000);
                    return;
                }
                if (s.running) {
                    const done = parts.filter((p) => p.state === 'done').length;
                    line.textContent = 'OCR is still installing'
                        + (now ? ': ' + (now.id.startsWith('model:') ? 'model ' : '') + now.label + (now.percent != null ? ' ' + now.percent + '%' : '') : '')
                        + (parts.length ? ' (' + done + ' of ' + parts.length + ' parts done)' : '') + '.';
                    bar.hidden = !parts.length;
                    if (parts.length) $('done-install-fill').style.width = ((100 * done) / parts.length).toFixed(1) + '%';
                } else if (i.state === 'failed') {
                    bar.hidden = true;
                    line.textContent = 'The OCR install stopped: ' + (i.message || 'it failed') + '. ';
                    const b = document.createElement('button');
                    b.type = 'button';
                    b.className = 'btn btn--secondary btn--sm';
                    b.textContent = 'Retry';
                    b.addEventListener('click', async () => {
                        b.disabled = true;
                        try {
                            await fetch('_admin/api/machine/install', {
                                method: 'POST',
                                headers: Object.assign({ 'Content-Type': 'application/json' }, token ? { Authorization: 'Bearer ' + token } : {}),
                                body: '{}',
                            });
                        } catch (_) { /* the next tick says */ }
                    });
                    line.appendChild(b);
                } else {
                    line.textContent = 'OCR is getting ready on this computer…';
                }
            }
            setTimeout(tick, 2000);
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
        if (purpose === 'simple') {
            // The state, short: the library named once, then the live lines.
            const full = libraryName();
            const text = $('done-text');
            text.replaceChildren(document.createTextNode('Bunko looks after the library in '));
            const strong = document.createElement('strong');
            strong.textContent = where === 'folder' ? shortPath(full) : full;
            if (where === 'folder') strong.title = full;
            text.append(strong, document.createTextNode('.'));
        } else {
            $('done-text').textContent = 'Set up. Bunko now reads the library in ' + name + '.';
        }
        followInstall(token);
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
                    $('done-sync').textContent = where === 'folder' ? 'Library connected.' : 'In sync with ' + name + '.';
                } else if ((st.problems || []).length) {
                    const p = st.problems[0];
                    $('done-sync').textContent = p.text + (p.hint ? ' ' + p.hint : '');
                } else {
                    $('done-sync').textContent = 'Connecting to ' + name + '…';
                }
            }
            // The queue answers once this server's OCR has started (after the restart):
            // until then the page says it is starting, and asks nothing that would fail.
            const ocrUp = !ocrHere() || lite() || (doneInstall && doneInstall.ocr_up !== false && doneInstall.ocr_up != null);
            if (synced && !ocrUp) $('done-ocr').textContent = 'Starting…';
            if (synced && ocrUp) {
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
                        $('done-auto').hidden = false;
                        return;
                    } else if (firstJob && !pending) {
                        // A folder library: the text is written beside the volume at once.
                        $('done-ocr').textContent = 'Read ' + firstJob + ': its text is saved beside it, in ' + name + '. Nothing else waits.';
                        $('done-auto').hidden = false;
                        return;
                    } else if (pending && q.paused_for_benchmark) {
                        // The first run of an engine on a machine measures its speed first.
                        const b = q.paused_for_benchmark;
                        $('done-ocr').textContent = pending + (pending === 1 ? ' volume waits' : ' volumes wait')
                            + ': Bunko first measures ' + (b.generation || 'the engine') + '\'s speed on '
                            + (b.processor && b.processor !== 'local' ? b.processor : 'this computer') + ' (once, a minute or two)…';
                    } else if (pending) {
                        const installing = doneInstall && !doneInstall.ready;
                        $('done-ocr').textContent = (q.machines || []).length && !installing
                            ? pending + (pending === 1 ? ' volume waits' : ' volumes wait') + ' for OCR…'
                            : pending + (pending === 1 ? ' volume waits' : ' volumes wait') + ' for OCR: ' + (lite() || !ocrHere()
                                ? 'pair a processor (admin panel, Processors).'
                                : (pending === 1 ? 'it is' : 'they are') + ' read as soon as OCR is installed.');
                    } else if (idle >= 8) {
                        $('done-ocr').textContent = 'Every volume already has its OCR.';
                        if (!ocrHere() || (doneInstall && doneInstall.ready)) $('done-auto').hidden = false;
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
        // Chosen before: in the address (the first screen's hand-over), else kept by the
        // server while setup is owed (the tray's "Open admin panel", a reload).
        const given = new URLSearchParams(window.location.search).get('purpose') || options.purpose;
        if (given === 'host' || (given === 'simple' && simpleOffered())) {
            asked = true;
            purpose = given;
            purposeChosen();
            const radio = document.querySelector('input[name="purpose"][value="' + given + '"]');
            if (radio) radio.checked = true;
            // Nothing to go Back to: the purpose was chosen before. One plain way to
            // change it.
            const back = document.querySelector('#step-where [data-prev]');
            if (back) back.hidden = true;
            $('where-change').hidden = false;
            show(await resumeAt());
        } else {
            show('step-welcome');
        }

        $('start-btn').addEventListener('click', purposeNext);
        $('where-change').addEventListener('click', changePurpose);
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
        $('ocr-next').addEventListener('click', () => ocrNext($('ocr-next')));
        $('install-back').addEventListener('click', prev);
        $('install-finish').addEventListener('click', () => finish($('install-finish')));
        $('install-background').addEventListener('click', () => finish($('install-background')));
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

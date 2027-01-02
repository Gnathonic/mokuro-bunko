// Use the first-run screens with the signed-in admin APIs. Loading and navigating
// never submit setup/complete, create accounts, or start a storage connection.
window.bunkoReconfigure = function (wizard) {
    'use strict';
    const $ = id => document.getElementById(id);
    const { show, checked } = wizard;
    const select = (group, value) => {
        for (const radio of document.getElementsByName(group)) radio.checked = radio.value === value;
    };
    let panel, storage, presets, saved, machine, current, saving = false, revision = 0;
    let preview = null, choosing = false, pending = 0;
    const auth = window.mokuroAuth;
    const notice = message => {
        $('returning-message').setAttribute('aria-busy', String(saving && !!message));
        $('returning-message').textContent = message;
        $('returning-message').hidden = !message;
    };
    async function request(path, method = 'GET', body) {
        const response = await fetch('_admin/api/' + path, {
            method, cache: 'no-store',
            headers: { ...auth.headers(), ...(body ? {'Content-Type':'application/json'} : {}) },
            body: body ? JSON.stringify(body) : undefined,
        });
        const data = await response.json().catch(() => ({}));
        if (!response.ok) throw Object.assign(new Error(data.error || 'Unable to load ' + path), {status:response.status, data});
        return data;
    }
    const put = (key, body) => request(key, 'PUT', body);
    const post = (key, body) => request(key, 'POST', body);
    const optional = path => request(path).catch(e => {
        if (e.status !== 404) throw e;
        return null;
    });
    function storageRequest(url, body) {
        if (!/^setup\/api\/(storage\/|fs\?)/.test(url)) throw new Error('Unexpected setup action');
        if (url === 'setup/api/storage/connect' && body) return post('storage/connect/preview', body);
        return request(url.slice('setup/api/'.length), body ? 'POST' : 'GET', body);
    }
    const sourceName = kind => Array.from(document.getElementsByName('where')).find(r => r.value === kind)
        ?.closest('label').querySelector('strong').textContent || kind;
    const currentSource = () => [...new Set([sourceName(storage.backend), storage.account,
        storage.path || storage.folder].filter(Boolean))].join(' · ');
    const targetSource = kind => [sourceName(kind), kind === 'local' ? storage.local_folder : preview?.account,
        preview?.pairing].filter(Boolean).join(' · ');
    function newSource() {
        const kind = checked('where');
        return choosing && !(kind === 'local' && storage.backend === 'local') ? kind : '';
    }
    function showSource() {
        const kind = newSource();
        const pinned = storage.configured?.pinned?.backend;
        const converting = hosting() && !panel.serve_readers;
        $('where-title').textContent = choosing ? 'Choose a library' : 'Your library';
        $('where-lede').hidden = !choosing;
        $('where-cards').hidden = !choosing;
        for (const radio of document.getElementsByName('where')) {
            radio.disabled = !choosing || (!!pinned && pinned !== radio.value);
        }
        $('change-provider').hidden = choosing || converting || pinned === 'local';
        $('current-location').textContent = !choosing ? currentSource() :
            kind ? 'Selected · ' + targetSource(kind) : '';
        $('current-location').hidden = !$('current-location').textContent;
        const note = $('provider-note');
        note.textContent = choosing
            ? (pending ? 'Bunko kept pending changes on this computer for the previous library. Reconnect that library to resume syncing.' : '')
            : converting ? 'To host another library, change providers before turning on hosting.'
            : storage.backend === 'local' ? ''
            : 'Changing provider disconnects this library now. Your books stay where they are.';
        note.hidden = !note.textContent;
        $('where-next').disabled = choosing && !checked('where');
        $('where-next').textContent = kind === 'folder' ? 'Choose folder' :
            kind && kind !== 'local' ? 'Connect ' + sourceName(kind) : 'Next';
    }
    async function waitForStorage(matches) {
        for (let attempt = 0; attempt < 30; attempt++) {
            try {
                const st = await request('storage');
                if (!st.restart_pending && matches(st)) return st;
            } catch (e) {
                if (e.status === 401) break;
                // The server is unavailable during restart.
            }
            await new Promise(resolve => setTimeout(resolve, 1000));
        }
        return null;
    }
    async function changeProvider() {
        if (saving || choosing) return;
        saving = true;
        const button = $('change-provider');
        button.disabled = true;
        $('where-next').disabled = true;
        $('where-error').hidden = true;
        $('provider-note').hidden = true;
        $('current-location').setAttribute('aria-busy', 'true');
        $('current-location').textContent = 'Finishing the current connection…';
        try {
            const result = await post('storage/change-provider', {store_id:storage.store_id || null});
            pending = result.pending;
            if (result.restarting) {
                $('current-location').textContent = 'Disconnected. Waiting for Bunko to restart…';
                if (!await waitForStorage(st => st.disconnected && !st.connected)) {
                    throw new Error('Bunko hasn’t confirmed the disconnect. Reopen setup to check your library.');
                }
            }
            choosing = true;
            select('where', storage.configured?.pinned?.backend || '');
            sync();
            document.querySelector('#where-cards input:enabled')?.focus();
        } catch (e) {
            showSource();
            $('where-error').textContent = e.message;
            $('where-error').hidden = false;
        } finally {
            saving = false;
            button.disabled = false;
            $('current-location').removeAttribute('aria-busy');
        }
    }
    const hosting = () => checked('purpose') === 'host';
    const needsPassword = () => hosting() && !panel.serve_readers && panel.has_password === false;
    function path() {
        if (checked('purpose') === 'processor') return ['step-welcome','step-pa','step-pa-done'];
        const list = ['step-welcome','step-where'];
        const kind = newSource();
        if (kind && kind !== 'local') {
            list.push('step-connect');
            if (kind !== 'folder') list.push('step-check');
        }
        if (needsPassword()) list.push('step-admin');
        if (hosting() && panel.serve_readers) list.push('step-registration', 'step-remote');
        if (presets.length || machine?.ocr_build) list.push('step-ocr');
        return list.concat('step-review');
    }
    function sync() {
        wizard.choose(checked('where'), checked('purpose'));
        showSource();
        $('ocr-backend').disabled = $('ocr-elsewhere').checked || !!machine?.backend?.locked;
        // Local times only where this computer runs OCR (web/_static/preset-cards.js).
        document.querySelectorAll('#ocr-presets .preset-context__note').forEach(n => { n.hidden = $('ocr-elsewhere').checked; });
        $('dyndns-fields').hidden = checked('access') !== 'dyndns';
        $('dd-url-group').hidden = $('dd-provider').value !== 'generic';
        $('review-role-guide').textContent = {
            registered:'Read and save progress.', uploader:'Read, upload and manage their own books.',
            editor:'Edit and delete files throughout the library.', inviter:'Edit library files and manage invitations.',
        }[$('review-role').value] || '';

    }
    function shown(id) {
        current = id;
        revision++;
        if (id === 'step-done') return;
        if (id === 'step-pa-done') {
            saved = null;
            $('pa-close').hidden = $('returning').hidden = $('setup-progress').hidden = true;
            $('pa-settings').hidden = false;
            return;
        }
        sync();
        if (id === 'step-review') review(revision);
        window.scrollTo(0, 0);
    }
    const presetLabel = id => presets.find(p => p.id === id)?.label || id;
    const option = (id, value) => Array.from($(id).options).find(o => o.value === value)?.text || value;
    const on = v => v ? 'On' : 'Off';
    const fields = {
        login: ['Start at login', on], readers: ['Library', v => v ? 'Hosted' : 'Personal'],
        mode: ['Registration', v => Array.from(document.getElementsByName('reg-mode')).find(r => r.value === v)?.closest('label').querySelector('strong').textContent || v],
        role: ['New accounts', v => option('review-role', v)],
        browse: ['Guest browsing', on], download: ['Guest downloads', on],
        cors: ['Allowed websites', v => v || 'None'],
        preset: ['OCR models', presetLabel], local: ['Run OCR here', on],
        backend: ['OCR hardware', v => option('ocr-backend', v)],
    };
    const registration = {mode:'mode',role:'default_role',browse:'allow_anonymous_browse',download:'allow_anonymous_download'};
    function values() {
        const shared = hosting() && panel.serve_readers;
        return {
            readers: hosting(), login: $('start-at-login').checked,
            mode: checked('reg-mode'), role: $('review-role').value,
            browse: $('review-browse').checked, download: $('review-download').checked,
            cors: wizard.remote().cors_origins.join('\n'),
            local: !$('ocr-elsewhere').checked, backend: $('ocr-backend').value,
            preset: checked('return-preset'),
            provider: newSource(),
            remote: shared ? checked('access') : 'keep',
        };
    }
    function changes(v) {
        const keys = Object.keys(fields).filter(k => saved[k] !== v[k] &&
            (!(k in registration || k === 'cors') || (v.readers && panel.serve_readers)));
        if (v.provider) keys.push('provider');
        if (v.remote !== 'keep') keys.push('remote');
        return keys;
    }
    function fail(id, error, msg) {
        show(id);
        $(error).hidden = false;
        $(error).textContent = msg;
    }
    function validPassword() {
        if (needsPassword() && ($('admin-password').value.length < 8 || $('admin-password').value !== $('admin-password-confirm').value)) {
            fail('step-admin','admin-error','Enter the same password twice, using at least 8 characters.');
            return false;
        }
        $('admin-error').hidden = true;
        return true;
    }
    function validSource(v) {
        if (v.provider && v.readers && !saved.readers) {
            fail('step-where','where-error','Keep the current folder to start hosting. To host a different library, switch folders first, then run setup again.');
            return false;
        }
        return true;
    }
    function validate(v) {
        if (!validSource(v) || !validPassword()) return false;
        if (v.provider && v.provider !== 'local' && v.provider !== preview?.provider) {
            fail('step-where','where-error','Check your new library before saving.');
            return false;
        }
        if (v.remote === 'dyndns' && !$('dd-domain').value.trim()) {
            fail('step-remote','remote-error','Enter the domain for Dynamic DNS.');
            return false;
        }
        return true;
    }
    function go(id) {
        if (saving || !path().includes(id)) return;
        if (id === 'step-review' && !validate(values())) return;
        show(id);
    }
    function move(delta) {
        if (delta > 0 && current === 'step-where') {
            if (!validSource(values())) return;
            const kind = newSource();
            if (kind && kind !== 'local') {
                wizard.beginConnection();
                return;
            }
        }
        if (delta > 0 && current === 'step-admin' && !validPassword()) return;
        const steps = path();
        go(steps[steps.indexOf(current) + delta]);
    }
    function line(text) {
        const li = document.createElement('li');
        li.textContent = text;
        $('review-list').append(li);
    }
    async function review(version) {
        const v = values();
        const keys = changes(v);
        $('review-error').hidden = true;
        $('review-list').replaceChildren();
        $('review-preview').replaceChildren();
        $('review-description').textContent = keys.length ? 'Only these changes will be saved.' : 'No changes. Your current setup will stay in place.';
        for (const key of keys) {
            if (key === 'provider') {
                line('Library · ' + targetSource(v.provider));
                if (preview?.check?.found === false) line('Create the library folder when you save.');
                line('Bunko will restart to open this library.');
            } else if (key === 'remote') {
                line(v.remote === 'cloudflare' ? 'Start a temporary public Cloudflare link.' : 'Enable Dynamic DNS for ' + $('dd-domain').value.trim());
            } else {
                const [label, format] = fields[key];
                line(label + ' · ' + format(saved[key]) + ' → ' + format(v[key]));
            }
        }
        const converting = keys.includes('readers') && v.readers;
        if (converting && panel.in_app) line('Bunko will open a network port. You’ll manage the library in your browser.');
        if (converting && panel.local_only && !panel.in_app) line('Only this computer can connect until you allow other devices in Connectivity.');
        if (keys.includes('readers') && !v.readers) line('Users will lose access to the catalog and WebDAV. Their account files will stay on this server.');
        if (needsPassword()) line('Set an admin password to start hosting.');
        const button = $('review-next');
        button.textContent = !keys.length ? 'Done' : v.provider ? 'Save and switch library' : 'Save changes';
        button.disabled = false;
        if (!keys.includes('preset') || v.preset === 'custom') return;
        button.disabled = true;
        try {
            const {preview} = await post('ocr/generations/preset', {preset:v.preset,dry_run:true});
            if (version !== revision) return;
            if (!preview) throw new Error('Could not preview these models.');
            for (const [key,title] of Object.entries({added:'Add',turned_on:'Enable',turned_off:'Disable'})) {
                if (preview[key]?.length) line(title + ' · ' + preview[key].map(r => r.name).join(', '));
            }
            if (preview.downloads?.length) line('Download · ' + preview.downloads.map(r => r.model + ' ' + r.size).join(', '));
            if (preview.primary_change) {
                line(preview.primary_change.text);
                $('review-preview').innerHTML = '<label class="check"><input id="review-confirm" type="checkbox"> Confirm the file change for new volumes</label>';
            }
            button.disabled = false;
        } catch (e) {
            if (version === revision) error(e.message);
        }
    }
    function error(msg) {
        $('review-error').hidden = false;
        $('review-error').textContent = msg;
    }
    function finish(href, message) {
        saved = null;
        for (const id of ['admin-password','admin-password-confirm','dd-token','mega-password','dav-password']) $(id).value = '';
        if (!message) { location.replace(href); return; }
        show('step-done');
        $('returning').hidden = $('setup-progress').hidden = true;
        $('done-text').textContent = message;
        $('done-admin').href = href;
        $('done-admin').textContent = 'Open settings';
        if (href.startsWith('http')) $('done-admin').target = '_blank';
    }
    function ready(status) {
        preview = status;
        move(1);
    }
    async function switchLibrary(kind) {
        notice('Saving your library…');
        const target = targetSource(kind);
        const result = kind === 'local'
            ? await post('storage/local', {})
            : await post('storage/connect/apply', {session:preview.session});
        preview = null;
        // Until the restart, the old mount can still answer requests successfully.
        notice('Opening ' + target + '…');
        const st = await waitForStorage(s => !s.disconnected && s.backend === kind && (!result.store_id || result.store_id === s.store_id));
        if (st) {
            finish('_admin#overview', st.connected === false
                ? 'Bunko saved ' + target + ' but couldn’t connect. Check Overview for details.'
                : 'Bunko is now using ' + target + '.');
            if (kind !== 'local' && st.connected !== false) {
                $('done-admin').classList.replace('btn--primary','btn--secondary');
                $('done-queue').hidden = false;
                wizard.followLibrary(auth.token(), st);
            }
            return;
        }
        finish('_admin#overview','Library saved. Bunko hasn’t confirmed that ' + target + ' is open yet. Check Overview for its status.');
    }
    async function apply() {
        if (saving || $('review-next').disabled) return;
        const v = values();
        const keys = changes(v);
        if ($('review-confirm') && !$('review-confirm').checked) {
            error('Confirm the change for new volumes before saving.');
            return;
        }
        if (!keys.length) return finish('_admin#overview');
        saving = true;
        document.querySelector('.setup-card').inert = true;
        notice('Saving your changes…');
        const done = [];
        let switching = false;
        async function patch(route, map) {
            const changed = Object.keys(map).filter(k => keys.includes(k));
            if (!changed.length) return;
            const result = await put(route, Object.fromEntries(changed.map(k => [map[k],v[k]])));
            if (route === 'machine/autostart' && result.on !== v.login) throw new Error('Could not change Start at login.');
            changed.forEach(k => { saved[k] = v[k]; done.push(fields[k][0]); });
        }
        try {
            await patch('machine/autostart',{login:'on'});
            await patch('settings/registration',registration);
            if (keys.includes('cors')) {
                await put('settings/cors',{allowed_origins:wizard.remote().cors_origins});
                saved.cors = v.cors;
                done.push('Allowed websites');
            }
            if (keys.includes('remote')) {
                if (v.remote === 'cloudflare') await post('tunnel/start',{});
                else {
                    const config = wizard.remote().dyndns;
                    if (!config.token) delete config.token;
                    await put('settings/dyndns',{...config,enabled:true});
                }
                select('access','keep');
                done.push('Remote access');
            }
            await patch('machine/ocr',{local:'local_processing',backend:'backend'});
            if (keys.includes('preset')) {
                await post('ocr/generations/preset',{preset:v.preset,confirm_primary:!!$('review-confirm')?.checked});
                saved.preset = v.preset;
                done.push('OCR models');
            }
            if (keys.includes('readers')) {
                const body = {serve_readers:v.readers};
                if (needsPassword()) body.admin_password = $('admin-password').value;
                const result = await put('storage/readers',body);
                saved.readers = v.readers;
                done.push('Hosting');
                if (result.web_admin) return finish(result.web_admin,'Bunko is now hosting your library. Sign in as ' + (result.admin_created || 'the administrator') + ' to manage registration and remote access.');
                if (result.password_set) {
                    try {
                        const user = JSON.parse(sessionStorage.getItem('mokuro_user'));
                        await auth.signIn(user.username,body.admin_password);
                    } catch {
                        auth.clear();
                        return finish('login?next=' + encodeURIComponent('_admin#connectivity'));
                    }
                }
            }
            if (v.provider) {
                switching = true;
                await switchLibrary(v.provider);
            } else {
                const dest = keys.includes('readers') ? (v.readers ? 'connectivity' : 'overview') : keys.includes('remote') ? 'connectivity' :
                    keys.includes('preset') ? 'ocr' : keys.includes('backend') || keys.includes('local') ? 'server' : 'overview';
                finish('_admin#' + dest, 'Your changes have been saved.' + (['ocr','server'].includes(dest) ? ' You can follow installation and processing in Settings.' : ''));
            }
        } catch (e) {
            const message = (done.length ? 'Already saved · ' + done.join(', ') + '. ' : '') + e.message;
            if (switching && e.status === 409 && preview) {
                wizard.leaveConnect();
                preview = null;
                fail('step-where','where-error',message);
                return;
            }
            await review(++revision);
            error(message);
        } finally {
            saving = false;
            document.querySelector('.setup-card').inert = false;
            notice('');
        }
    }
    function bind() {
        $('review-exit').onclick = e => {
            if (saving || (saved && changes(values()).length && !confirm('Leave setup? Changes you haven’t saved will be lost.'))) {
                e.preventDefault();
                return;
            }
            wizard.leaveConnect();
        };
        document.querySelectorAll('[data-prev]').forEach(b => b.onclick = () => move(-1));
        document.querySelectorAll('[data-next], #start-btn, #where-next, #admin-next, #remote-next, #ocr-next')
            .forEach(b => b.onclick = () => move(1));
        $('start-btn').disabled = false; // the page comes with it disabled: no click is lost
        $('change-provider').onclick = changeProvider;
        document.querySelector('.setup-card').addEventListener('change', event => {
            if (event.target.name === 'where' || event.target.name === 'purpose') $('where-error').hidden = true;
            if (saved) sync();
        });
        $('connect-btn').onclick = () => wizard.connect(null);
        $('connect-code-link').onclick = event => { event.preventDefault(); wizard.connect('device'); };
        $('connect-back').onclick = () => { wizard.leaveConnect(); preview = null; show('step-where'); };
        $('connect-paste-btn').onclick = wizard.pasteAddress;
        $('connect-paste-url').onkeydown = event => { if (event.key === 'Enter') wizard.pasteAddress(); };
        $('check-switch').onclick = wizard.switchPairing;
        $('check-back').onclick = () => show('step-connect');
        $('check-next').onclick = () => move(1);
        $('review-next').onclick = apply;
    }
    async function start() {
        $('step-welcome').classList.remove('active');
        $('returning').hidden = false;
        if (!auth.token()) { location.replace('_admin#setup'); return; }
        try {
            const status = await request('status');
            panel = status.panel;
            if (!panel || typeof panel.serve_readers !== 'boolean') throw new Error('Admin settings unavailable.');
            const [st, settings, models, startup, device, tunnel] = await Promise.all([
                request('storage'), request('settings'), request('ocr/generations'),
                panel.in_app ? optional('machine/autostart') : null, optional('machine'),
                panel.serve_readers ? optional('tunnel/status') : null,
            ]);
            storage = st;
            machine = device;
            presets = models.preset_catalog?.presets || [];
            wizard.prepare(st, panel.in_app || ['127.0.0.1','localhost','[::1]'].includes(location.hostname));
            choosing = !!st.disconnected;
            select('where',choosing ? st.configured?.pinned?.backend || '' : st.backend);
            $('purpose-cards').hidden = false;
            $('purpose-processor-card').hidden = !machine?.ocr_build || !machine.can_pair_processor;
            $('step-pa').querySelector('.setup-lede').textContent = 'Enter the other library’s address and processor account. Your current library will keep running.';
            select('purpose',panel.serve_readers ? 'host' : 'simple');
            $('welcome-text').textContent = 'What would you like to do?';
            $('start-btn').textContent = 'Continue';
            $('login-choice').hidden = !startup?.available;
            $('start-at-login').checked = !!startup?.on;
            if (startup?.other) $('login-note').textContent = 'Another copy starts at login. Select this to use this copy instead.';
            $('current-library').hidden = false;
            $('admin-username-group').hidden = true;
            $('admin-title').textContent = 'Set an admin password';
            $('admin-lede').textContent = 'Use this password to manage your hosted library.';
            const reg = settings.registration || {};
            select('reg-mode',reg.mode || 'disabled');
            $('existing-access').hidden = false;
            $('review-role').value = reg.default_role || 'registered';
            $('review-browse').checked = reg.allow_anonymous_browse ?? !reg.require_login;
            $('review-download').checked = reg.allow_anonymous_download ?? !reg.require_login;
            const dns = settings.dyndns || {};
            $('dd-domain').value = dns.domain || '';
            $('dd-provider').value = dns.provider || 'duckdns';
            $('dd-token').placeholder = dns.token ? 'Leave empty to keep the saved token' : 'Provider token';
            $('dd-url').value = dns.update_url || '';
            $('cors').value = (settings.cors?.allowed_origins || []).join('\n');
            $('ssl-group').hidden = true;
            const access = document.querySelector('input[name="access"][value="lan"]');
            access.value = 'keep';
            access.closest('label').querySelector('strong').textContent = 'Keep current access';
            access.closest('label').querySelector('span').textContent = [
                tunnel?.running && 'Cloudflare tunnel active',dns.enabled && 'Dynamic DNS enabled',
                settings.ssl?.enabled && 'HTTPS enabled',
            ].filter(Boolean).join(' · ') || 'Keep your current network and proxy settings.';
            document.querySelector('input[value="reverse-proxy"]').closest('label').hidden = true;
            document.querySelector('input[value="cloudflare"]').disabled = !tunnel?.available || tunnel.running;
            $('step-remote').querySelector('.setup-lede').textContent = 'Optionally add a way to reach Bunko away from home. Existing connections stay active.';
            $('ocr-advanced').hidden = !machine?.ocr_build;
            $('ocr-elsewhere').checked = !machine?.config?.local_processing;
            $('ocr-downloads').hidden = true;
            $('ocr-next').textContent = 'Next';
            $('ocr-presets-note').hidden = true;
            const choices = machine?.backend?.choices || [];
            const backend = machine?.config?.backend || 'auto';
            $('ocr-backend').replaceChildren(...choices.map(c => new Option(c.label || c.id,c.id)));
            if (!choices.some(c => c.id === backend)) $('ocr-backend').add(new Option(backend,backend));
            $('ocr-backend').value = backend;
            $('ocr-backend-note').textContent = machine?.backend?.locked || 'Changing hardware may install files and restart OCR.';
            $('ocr-backend-note').hidden = false;
            const active = presets.some(p => p.id === models.preset) ? models.preset : 'custom';
            const cards = presets.map(p => window.BunkoPresets.cardHtml(p, {
                name:'return-preset', active:p.id === active, checked:p.id === active,
            })).join('');
            $('ocr-presets').innerHTML = window.BunkoPresets.choicesHtml(presets, cards,
                'Once this computer has measured every model in a preset, the OCR section of the admin page shows how long a volume takes here.');
            $('ocr-model-info').innerHTML = window.BunkoPresets.comparisonHtml(presets);
            bind();
            notice('');
            show('step-welcome');
            saved = values();
        } catch (e) {
            notice('Couldn’t load your setup. ' + e.message + ' Return to Settings and try again.');
        }
    }
    async function pair(action, form) {
        saving = true;
        document.querySelector('.setup-card').inert = true;
        try {
            const data = await post('machine/processor/' + action, form);
            if (action === 'setup' && saved.login !== $('start-at-login').checked) {
                try {
                    const on = $('start-at-login').checked;
                    const result = await put('machine/autostart', {on});
                    if (result.on !== on) throw new Error('Start at login was not changed.');
                } catch (e) {
                    data.warning = [data.warning, e.message].filter(Boolean).join(' ');
                }
            }
            return data;
        } finally {
            saving = false;
            document.querySelector('.setup-card').inert = false;
        }
    }
    return {start, path, shown, storageRequest, ready, pair};
};

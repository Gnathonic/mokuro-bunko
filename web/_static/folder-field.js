// The library folder field: the setup wizard's "Choose the library folder" step and the
// admin panel's "Use another library…" both use it (one file, no copy).
//
// One field holds the folder. "Choose folder…" beside it opens the system's own folder
// dialog in Bunko's window (window.bunkoApp, from the window program), or a folder sheet
// over the page in a browser on this computer; a browser on another computer types the
// path (the operator's allowed folders are offered when there are any). As soon as a
// folder is chosen or typed, the server says what it found there (GET …/storage/folder):
// a Mokuro Reader library with its counts, an empty folder, files without volumes, a
// folder Bunko cannot write… shown under the field, with what happens next. Nothing is
// connected until the page's own button runs the Check.
//
// BunkoFolderField.attach(box, {
//   id,             the input's id
//   pinned,         the path MOKURO_LIBRARY_PATH fixes (read only), or ''
//   value,          the path to start with
//   context(),      → {browse, roots, suggestion}
//   look(path),     → what the server found at path
//   list(path),     → the folder sheet's listing ({path, parent, dirs, sep, drives?, truncated})
//   onEnter(),      Enter in the field
//   onLook(look),   each new answer (null while the field is empty or being looked at)
// }) → {value(), current(), refresh(), focus()}
(function () {
    'use strict';

    const DEBOUNCE_MS = 450;

    function el(tag, cls, text) {
        const e = document.createElement(tag);
        if (cls) e.className = cls;
        if (text != null) e.textContent = text;
        return e;
    }

    function btn(cls, text) {
        const b = el('button', cls, text);
        b.type = 'button';
        return b;
    }

    // The last part of a path, for "Choose “Manga”".
    function baseName(p) {
        const parts = String(p || '').split(/[\\/]+/).filter(Boolean);
        return parts.length ? parts[parts.length - 1] : String(p || '');
    }

    // A path written for this computer's own system (the browser runs on it).
    function examplePath() {
        const p = (navigator.userAgentData && navigator.userAgentData.platform) || navigator.platform || '';
        if (/win/i.test(p)) return 'C:\\Users\\you\\Manga';
        if (/mac/i.test(p)) return '/Users/you/Manga';
        return '/home/you/Manga';
    }

    function attach(box, opts) {
        const id = opts.id || 'folder-path';
        box.classList.add('ff');
        box.replaceChildren();
        const label = el('label', 'form-label', 'The library folder');
        label.htmlFor = id;
        const row = el('div', 'ff__row');
        const input = el('input', 'form-input ff__input');
        input.id = id;
        input.autocomplete = 'off';
        input.setAttribute('autocapitalize', 'off');
        input.spellcheck = false;
        const choose = btn('btn btn--secondary ff__choose', 'Choose folder…');
        choose.hidden = true;
        row.append(input, choose);
        const suggest = el('div', 'ff__suggest');
        suggest.hidden = true;
        const verdict = el('div', 'ff__verdict');
        verdict.setAttribute('role', 'status');
        verdict.setAttribute('aria-live', 'polite');
        verdict.hidden = true;
        const hint = el('p', 'form-hint ff__hint');
        hint.hidden = true;
        const roots = el('div', 'ff__roots');
        roots.hidden = true;
        box.append(label, row, suggest, roots, verdict, hint);

        let ctx = { browse: false, roots: [], suggestion: null };
        let current = null; // the answer for the field's text now
        let seq = 0;
        let timer = null;
        const cache = new Map();
        const pinned = opts.pinned || '';
        const native = () => !!(window.bunkoApp && typeof window.bunkoApp.pickFolder === 'function');

        input.value = pinned || opts.value || '';
        input.readOnly = !!pinned;
        input.placeholder = 'Choose a folder, or type where it is';

        function tell(look) {
            current = look;
            if (opts.onLook) opts.onLook(look);
        }

        function showVerdict(look) {
            verdict.replaceChildren();
            verdict.hidden = !look;
            if (!look) return;
            verdict.className = 'ff__verdict ff__verdict--' + (look.tone || 'info');
            const text = el('div', 'ff__verdict-text');
            text.append(el('strong', null, look.title || ''));
            if (look.detail) text.append(el('span', null, look.detail));
            if (look.lease) text.append(el('span', 'ff__lease', look.lease));
            verdict.append(text);
            if (look.inside) {
                const use = btn('btn btn--secondary btn--sm', 'Use \u201c' + baseName(look.inside) + '\u201d');
                use.onclick = () => setPath(look.inside, true);
                verdict.append(use);
            }
        }

        function showLooking() {
            verdict.hidden = false;
            verdict.className = 'ff__verdict ff__verdict--busy';
            verdict.replaceChildren(el('div', 'ff__verdict-text', 'Looking at the folder…'));
        }

        async function lookNow() {
            const text = input.value.trim();
            clearTimeout(timer);
            updateSuggestion();
            if (!text) {
                showVerdict(null);
                tell(null);
                return;
            }
            if (cache.has(text)) {
                showVerdict(cache.get(text));
                tell(cache.get(text));
                return;
            }
            const mine = ++seq;
            showLooking();
            tell(null);
            let look;
            try {
                look = await opts.look(text);
            } catch (e) {
                look = { verdict: 'error', tone: 'bad', title: 'Bunko could not look at this folder.', detail: e.message, usable: true };
            }
            // A look the server dropped for a later one of this page (one at a time).
            if (mine !== seq || look.superseded) return;
            if (look.verdict !== 'error') cache.set(text, look);
            showVerdict(look);
            tell(look);
        }

        function lookSoon() {
            clearTimeout(timer);
            seq++;
            const text = input.value.trim();
            updateSuggestion();
            if (!text) { showVerdict(null); tell(null); return; }
            if (cache.has(text)) { lookNow(); return; }
            // What was shown is for another path now.
            showLooking();
            tell(null);
            timer = setTimeout(lookNow, DEBOUNCE_MS);
        }

        // The whole path on hover: the field shows only part of a long one.
        function showTitle() { input.title = input.value.trim(); }

        function setPath(p, focusAfter) {
            input.value = p;
            showTitle();
            // The end of the path (the folder's own name) in view.
            input.scrollLeft = input.scrollWidth;
            lookNow();
            if (focusAfter) input.focus();
        }

        function updateSuggestion() {
            const s = ctx.suggestion;
            const show = !!s && !pinned && !input.value.trim();
            suggest.hidden = !show;
            if (!show) return;
            suggest.replaceChildren();
            const text = el('div', 'ff__suggest-text');
            const counts = /: (.*)\.$/.exec(s.title || '');
            text.append(el('strong', null, 'Found a Mokuro Reader library' + (counts ? ': ' + counts[1] : '')));
            // The path on one line, its end (the folder's name) kept in view.
            const where = el('span', 'ff__path');
            where.append(el('bdi', null, s.path));
            where.title = s.path;
            text.append(where);
            const use = btn('btn btn--primary btn--sm', 'Use it');
            use.onclick = () => setPath(s.path, false);
            suggest.append(text, use);
        }

        function showContext() {
            const canChoose = !pinned && (native() || ctx.browse);
            choose.hidden = !canChoose;
            if (!ctx.browse && !pinned) input.placeholder = '/srv/manga or D:\\Manga';
            else if (!pinned) input.placeholder = examplePath();
            if (pinned) {
                hint.textContent = 'Set by MOKURO_LIBRARY_PATH.';
                hint.hidden = false;
            } else if (!ctx.browse && !(ctx.roots || []).length) {
                // Another computer, no folder allowed: say so before anything is typed.
                hint.replaceChildren(
                    document.createTextNode('From another computer, this Bunko takes only the folders its operator allows, and it allows none. Open this page on the computer that runs Bunko, or allow the folder there ('),
                    el('code', null, 'storage.library.folder_roots'),
                    document.createTextNode(' in config.yaml, or '),
                    el('code', null, 'MOKURO_LIBRARY_FOLDER_ROOTS'),
                    document.createTextNode(') and restart Bunko.'));
                hint.hidden = false;
            } else if (!ctx.browse) {
                hint.replaceChildren(
                    document.createTextNode('Type where the folder is on the computer that runs Bunko, not on this device. In Docker, that is the path inside the container (for example '),
                    el('code', null, '/library'),
                    document.createTextNode(').'));
                hint.hidden = false;
            } else {
                hint.hidden = true;
            }
            const list = (!pinned && ctx.roots) || [];
            roots.hidden = !list.length;
            roots.replaceChildren();
            if (list.length) {
                roots.append(el('span', 'form-hint', list.length === 1 ? 'The folder this Bunko lets you use:' : 'The folders this Bunko lets you use:'));
                list.forEach((r) => {
                    const b = btn('ff__chip', r);
                    b.onclick = () => setPath(r, true);
                    roots.append(b);
                });
            }
            updateSuggestion();
        }

        // ---- Choose folder… ----------------------------------------------------------

        async function chooseFolder() {
            if (native()) {
                choose.disabled = true;
                const was = choose.textContent;
                choose.textContent = 'Choosing…';
                try {
                    const r = await window.bunkoApp.pickFolder(input.value.trim());
                    if (r && r.path) setPath(r.path, false);
                    else if (r && r.error) {
                        showVerdict({ tone: 'bad', title: r.error });
                    }
                } catch (_) { /* a dialog is open already */ } finally {
                    choose.disabled = false;
                    choose.textContent = was;
                }
                return;
            }
            openSheet();
        }

        // The folder sheet: one panel over the page. The folder it is in is shown once
        // (the path bar); a subfolder goes into it, Up goes out; "Choose …" takes the
        // folder it is in. A folder that is a library shows what it holds, not a list.
        function openSheet() {
            const back = el('div', 'ff-sheet');
            const panel = el('div', 'ff-sheet__panel');
            panel.setAttribute('role', 'dialog');
            panel.setAttribute('aria-modal', 'true');
            const titleId = id + '-sheet-title';
            panel.setAttribute('aria-labelledby', titleId);
            const head = el('h3', 'ff-sheet__title', 'Choose the library folder');
            head.id = titleId;
            const bar = el('div', 'ff-sheet__bar');
            const up = btn('btn btn--secondary btn--sm ff-sheet__up', '\u2191 Up');
            const crumbs = el('div', 'ff-sheet__crumbs');
            bar.append(up, crumbs);
            const note = el('div', 'ff-sheet__note');
            note.hidden = true;
            const list = el('ul', 'ff-sheet__list');
            const err = el('p', 'form-error');
            err.setAttribute('role', 'alert');
            err.hidden = true;
            const foot = el('div', 'ff-sheet__foot');
            const cancel = btn('btn btn--secondary', 'Cancel');
            const pick = btn('btn btn--primary', 'Choose this folder');
            foot.append(cancel, pick);
            panel.append(head, bar, note, list, err, foot);
            back.append(panel);
            document.body.append(back);
            document.body.classList.add('ff-sheet-open');
            const before = document.activeElement;
            let here = null;
            let showInside = false;
            let lookSeq = 0;

            function close() {
                back.remove();
                document.body.classList.remove('ff-sheet-open');
                document.removeEventListener('keydown', onKey, true);
                if (before && before.focus) before.focus();
            }
            function onKey(e) {
                if (e.key === 'Escape') { e.preventDefault(); close(); }
                if (e.key === 'Tab') {
                    // Focus stays in the sheet.
                    const f = [...panel.querySelectorAll('button:not([disabled])')];
                    if (!f.length) return;
                    const i = f.indexOf(document.activeElement);
                    if (e.shiftKey && i <= 0) { e.preventDefault(); f[f.length - 1].focus(); }
                    else if (!e.shiftKey && i === f.length - 1) { e.preventDefault(); f[0].focus(); }
                }
            }
            document.addEventListener('keydown', onKey, true);
            back.addEventListener('mousedown', (e) => { if (e.target === back) close(); });
            cancel.onclick = close;
            pick.onclick = () => {
                if (!here) return;
                close();
                setPath(here.path, false);
            };

            function crumbsOf(d) {
                // The folder as a path bar: each part goes there.
                crumbs.replaceChildren();
                const sep = d.sep || '/';
                const parts = d.path.split(/[\\/]+/).filter(Boolean);
                let acc = /^[\\/]/.test(d.path) ? sep : '';
                const add = (text, path, last) => {
                    const b = btn('ff-sheet__crumb' + (last ? ' is-here' : ''), text);
                    if (last) b.setAttribute('aria-current', 'location');
                    else b.onclick = () => load(path);
                    crumbs.append(b);
                };
                if (acc) add(sep, sep, !parts.length);
                parts.forEach((p, i) => {
                    acc = (i === 0 && !acc) ? p + sep : acc + (acc.endsWith(sep) ? '' : sep) + p;
                    add(p, acc, i === parts.length - 1);
                });
                crumbs.scrollLeft = crumbs.scrollWidth;
            }

            function renderList(d, look) {
                const items = [];
                const join = (n) => d.path + (d.path.endsWith(d.sep) ? '' : d.sep) + n;
                const row = (label, path, cls) => {
                    const li = el('li');
                    const b = btn('ff-sheet__item' + (cls ? ' ' + cls : ''), label);
                    b.onclick = () => load(path);
                    li.append(b);
                    return li;
                };
                const library = look && look.verdict === 'library' && !showInside;
                list.classList.toggle('is-library', library);
                if (library) {
                    const li = el('li', 'ff-sheet__library');
                    li.append(el('strong', null, look.title));
                    li.append(el('span', null, 'Its series folders are not shown: choose this folder below.'));
                    const peek = btn('btn btn--ghost btn--sm', 'Show its folders');
                    peek.onclick = () => { showInside = true; renderList(d, look); };
                    li.append(peek);
                    list.replaceChildren(li);
                    return;
                }
                (d.drives || []).filter((x) => x !== d.path).forEach((x) => items.push(row(x, x, 'is-drive')));
                d.dirs.forEach((n) => items.push(row(n, join(n))));
                if (!d.dirs.length) items.push(el('li', 'ff-sheet__empty', 'No folders in here.'));
                if (d.truncated) items.push(el('li', 'ff-sheet__empty', 'This folder holds more than 5,000 entries: only some are shown. Type the path in the field to go further.'));
                list.replaceChildren(...items);
            }

            async function load(path) {
                let d;
                try {
                    d = await opts.list(path || '');
                } catch (e) {
                    // A typed folder that is not there (yet): start at the home folder.
                    if (path && !here) return load('');
                    err.textContent = e.message;
                    err.hidden = false;
                    return;
                }
                err.hidden = true;
                here = d;
                showInside = false;
                up.disabled = !d.parent;
                up.onclick = () => d.parent && load(d.parent);
                crumbsOf(d);
                const name = baseName(d.path) || d.path;
                pick.textContent = 'Choose \u201c' + name + '\u201d';
                note.hidden = true;
                renderList(d, null);
                const first = list.querySelector('button') || pick;
                first.focus();
                // What this folder is, as the field would say it.
                const mine = ++lookSeq;
                let look = cache.get(d.path);
                if (!look) {
                    try { look = await opts.look(d.path); } catch (_) { look = null; }
                    if (look && look.superseded) look = null;
                    if (look) cache.set(d.path, look);
                }
                if (mine !== lookSeq || !look) return;
                if (look.verdict === 'library' || look.verdict === 'inside') {
                    note.className = 'ff-sheet__note ff__verdict--' + look.tone;
                    note.textContent = look.verdict === 'inside' ? look.title : '';
                    note.hidden = look.verdict !== 'inside';
                    renderList(d, look);
                    if (look.verdict === 'library') pick.focus();
                }
            }

            const start = input.value.trim();
            load(start);
        }

        input.addEventListener('input', () => { showTitle(); lookSoon(); });
        input.addEventListener('keydown', (ev) => {
            if (ev.key === 'Enter') {
                ev.preventDefault();
                if (opts.onEnter) opts.onEnter();
            }
        });
        choose.addEventListener('click', chooseFolder);

        async function refresh() {
            // Back on the step: the folders may have changed meanwhile.
            cache.clear();
            try {
                ctx = Object.assign({ browse: false, roots: [], suggestion: null }, await opts.context());
            } catch (_) { /* an older server: type the path */ }
            showContext();
            lookNow();
        }

        showTitle();
        showContext();
        refresh();
        return {
            value: () => input.value.trim(),
            current: () => current,
            refresh,
            focus: () => input.focus(),
            set: (p) => setPath(p, false),
            input,
        };
    }

    window.BunkoFolderField = { attach };
})();

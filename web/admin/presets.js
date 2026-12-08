// ============================================
// OCR presets (bunko_core::presets): the picker at the top of the OCR section.
//
// A preset is a named set of layers; picking one shows what applying it does (layers
// added, kept, turned off, downloads, a primary change) and Apply sends it to
// POST /ocr/generations/preset. "Custom" is the generations editor below, folded
// away while a preset is active. For a preset, a compact list of its layers in queue
// order keeps each layer's state, speed and Benchmark & tune at hand. The Add
// generation button of the editor offers the server's recipes (templates).
//
// Every rate is pages a minute with "about N volumes a day"; the server words them
// (`layer_rates`). The only hardware warning is memory (`preset_catalog.memory`).
// ============================================

const PRESET_POLL_MS = 15000;

const presetState = {
    active: null,      // `preset` of the last generations answer
    catalog: null,     // `preset_catalog`
    rates: {},         // `layer_rates`, by row id
    generations: [],   // the rows as the server sent them
    selected: null,    // the card picked here (may differ from `active`)
    preview: null,     // the dry run of `selected`
    previewError: null,
    loading: false,
    applying: false,
    shownActive: null, // the active preset the Custom fold was last set for
};

function presetsAdopt(data) {
    if (!data || !data.preset_catalog) return;
    const changed = presetState.active !== (data.preset || 'custom');
    presetState.active = data.preset || 'custom';
    presetState.catalog = data.preset_catalog;
    presetState.rates = data.layer_rates || {};
    presetState.generations = data.generations || [];
    if (!presetState.selected || changed) {
        presetState.selected = presetState.active;
        presetState.preview = null;
        presetState.previewError = null;
    }
    presetsSyncCustom();
    presetsRender();
}

function presetsList() {
    return (presetState.catalog && presetState.catalog.presets) || [];
}

function presetById(id) {
    return presetsList().find((p) => p.id === id) || null;
}

// The Custom fold: open while the list is Custom, closed under a preset (set when
// the active preset changes, so it never fights the reader's own click).
function presetsSyncCustom() {
    const fold = document.getElementById('gen-custom');
    const summary = document.getElementById('gen-custom-summary');
    if (!fold || !summary) return;
    const custom = presetState.active === 'custom';
    summary.textContent = custom
        ? 'Custom: the generations, edited by hand'
        : 'Edit the generations by hand (saving an edit makes the list Custom)';
    if (presetState.shownActive !== presetState.active) {
        fold.open = custom;
        presetState.shownActive = presetState.active;
    }
}

// ---- rendering ------------------------------------------------------------

function presetsRender() {
    const mount = document.getElementById('ocr-preset-mount');
    if (!mount || !presetState.catalog) return;
    const cards = presetsList().map(presetCardHtml).join('');
    mount.innerHTML =
        '<div class="presets">' +
        '<div class="presets__intro">' +
        '<h4 class="presets__title">OCR setup</h4>' +
        '<p class="form-hint">Each layer writes one OCR file for every volume; the first is the main file readers open. ' +
        'A preset\'s layers run fastest first, by what your machines measured.</p>' +
        '</div>' +
        '<div class="presets__cards" role="radiogroup" aria-label="OCR presets">' + cards + '</div>' +
        '<div class="presets__panel" id="preset-panel">' + presetPanelHtml() + '</div>' +
        '</div>';
    mount.querySelectorAll('input[name="ocr-preset"]').forEach((input) => {
        input.addEventListener('change', () => presetSelect(input.value));
    });
    mount.querySelectorAll('[data-preset-act]').forEach((el) => {
        el.addEventListener('click', onPresetAction);
    });
}

// Only the panel (preview, or the layers' status): what a benchmark poll or a
// stats update changes.
function presetsRenderStatus() {
    const panel = document.getElementById('preset-panel');
    if (!panel || !presetState.catalog) return;
    if (presetState.selected !== presetState.active || presetState.active === 'custom') return;
    panel.innerHTML = presetPanelHtml();
    panel.querySelectorAll('[data-preset-act]').forEach((el) => {
        el.addEventListener('click', onPresetAction);
    });
}

function presetLicenceChips(licences) {
    return (licences || []).map((l) =>
        ' <span class="chip ' + (l.indexOf('GPL') >= 0 ? 'chip--gpl' : 'chip--nc') + '">' + escapeHtml(l) + '</span>').join('');
}

// The row of the list that reads as `layer` (engine, effective detector, and the
// default patch budget where it applies), if there is one.
function presetRowOf(layer) {
    return presetState.generations.find((g) =>
        !g.retired && g.engine === layer.engine &&
        (g.effective_detector || g.detector) === layer.detector &&
        (!g.patch_budget_applies || g.patch_budget === 512)) || null;
}

function presetRateOf(id) {
    const r = id ? presetState.rates[id] : null;
    return r || { measured: false, text: 'not measured yet', basis: null };
}

function presetMemoryOf(engine) {
    const memory = (presetState.catalog && presetState.catalog.memory) || {};
    return memory[engine] || [];
}

function presetCardHtml(p) {
    const active = p.id === presetState.active;
    const checked = p.id === presetState.selected;
    let layers;
    if (p.id === 'custom') {
        const own = presetState.generations.filter((g) => g.enabled !== false && !g.retired).map((g) => g.name);
        layers = active && own.length
            ? '<span class="preset-card__layers">' + own.map((n) => '<span class="preset-layer">' + escapeHtml(n) + '</span>').join('') + '</span>'
            : '';
    } else {
        layers = '<span class="preset-card__layers">' + (p.layers || []).map((l) => {
            const row = presetRowOf(l);
            const rate = presetRateOf(row && row.id);
            // Name and rate on one line, the licence badges on the next.
            const chips = presetLicenceChips(l.licences);
            return '<span class="preset-layer" title="' + escapeHtml(l.engine + ' on the ' + l.detector + ' detector') + '">' +
                '<span class="preset-layer__name">' + escapeHtml(l.engine) + '</span>' +
                (rate.measured ? '<span class="preset-layer__rate">' + escapeHtml(rate.rate) + '</span>' : '') +
                (chips ? '<span class="preset-layer__chips">' + chips + '</span>' : '') +
                '</span>';
        }).join('') + '</span>';
    }
    const warnings = [];
    (p.layers || []).forEach((l) => presetMemoryOf(l.engine).forEach((w) => {
        if (!warnings.includes(w)) warnings.push(w);
    }));
    return (
        '<label class="choice preset-card' + (active ? ' preset-card--active' : '') + (p.offered ? '' : ' preset-card--off') + '">' +
        '<input type="radio" name="ocr-preset" value="' + escapeHtml(p.id) + '"' + (checked ? ' checked' : '') +
        (p.offered ? '' : ' disabled') + '>' +
        '<span class="choice__body">' +
        '<span class="choice__title">' + escapeHtml(p.label) +
        (active ? ' <span class="chip chip--apache">Active</span>' : '') + '</span>' +
        '<span class="choice__desc">' + escapeHtml(p.blurb) + '</span>' +
        layers +
        (p.why_not ? '<span class="preset-card__why">' + escapeHtml(p.why_not) + '</span>' : '') +
        warnings.map((w) => '<span class="preset-warn" role="note">' + escapeHtml(w) + '</span>').join('') +
        '</span></label>'
    );
}

function presetPanelHtml() {
    const sel = presetState.selected;
    if (sel && sel !== presetState.active) {
        if (sel === 'custom') return presetCustomSwitchHtml();
        if (presetState.loading) return '<p class="form-hint preset-preview__loading">Working out what this preset changes…</p>';
        if (presetState.previewError) return '<p class="gen-banner" role="alert">' + escapeHtml(presetState.previewError) + '</p>';
        if (presetState.preview) return presetPreviewHtml(presetState.preview);
        return '';
    }
    if (presetState.active === 'custom') {
        return '<p class="form-hint">Custom: the generations are as edited below.</p>';
    }
    return presetStatusHtml();
}

function presetCustomSwitchHtml() {
    return (
        '<div class="preset-preview">' +
        '<p>Switch to <strong>Custom</strong>? The list stays exactly as it is; from then on you edit it by hand ' +
        'below, and its order no longer follows measured speed.</p>' +
        '<div class="gen-actions">' +
        '<button type="button" class="btn btn--primary btn--sm" data-preset-act="apply"' + (presetState.applying ? ' disabled' : '') + '>Switch to Custom</button>' +
        '<button type="button" class="btn btn--secondary btn--sm" data-preset-act="cancel">Cancel</button>' +
        '</div></div>'
    );
}

function presetRowLineHtml(r, extra) {
    const rate = r.rate || { text: 'not measured yet' };
    const bits = [];
    bits.push('<strong>' + escapeHtml(r.name) + '</strong>' +
        (r.engine !== r.name || r.detector !== r.engine ? ' <span class="preset-dim">(' + escapeHtml(r.engine +
            (r.detector && r.detector !== r.engine ? ' + ' + r.detector : '')) + ')</span>' : '') +
        presetLicenceChips(r.licences));
    bits.push('<span class="preset-rate">' + escapeHtml(rate.text) +
        (rate.basis ? ' <span class="preset-dim">' + escapeHtml(rate.basis) + '</span>' : '') + '</span>');
    if (extra) bits.push(extra);
    return '<li>' + bits.join(' · ') +
        (r.memory || []).map((w) => '<span class="preset-warn" role="note">' + escapeHtml(w) + '</span>').join('') + '</li>';
}

function presetPreviewHtml(pv) {
    const p = presetById(pv.preset) || { label: pv.preset };
    const parts = [];
    const change = pv.primary_change;
    if (change) {
        parts.push(
            '<div class="alert alert--warning preset-preview__primary" role="alert">' +
            '<p><strong>This changes the primary generation.</strong> ' + escapeHtml(change.text) + '</p>' +
            '<label class="check"><input type="checkbox" id="preset-confirm-primary"> ' +
            'Make hayai-nova the primary generation</label></div>');
    }
    const section = (title, list, extra) => list && list.length
        ? '<h5 class="preset-preview__h">' + escapeHtml(title) + '</h5><ul class="preset-preview__list">' +
          list.map((r) => presetRowLineHtml(r, extra)).join('') + '</ul>'
        : '';
    parts.push(section('Added', pv.added));
    parts.push(section('Kept', pv.kept));
    parts.push(section('Turned on again', pv.turned_on, '<span class="preset-dim">its files stay; it reads only the volumes it has not read</span>'));
    parts.push(section('Turned off', pv.turned_off, '<span class="preset-dim">not removed: its files stay, and turning it on again reads nothing twice</span>'));
    if (pv.downloads && pv.downloads.length) {
        parts.push('<p class="form-hint">Downloads, the first time a machine runs them (none where it already has them): ' +
            pv.downloads.map((d) => escapeHtml(d.model + ' ' + d.size)).join(', ') + '.</p>');
    }
    if (pv.order && pv.order.length) {
        parts.push('<p class="form-hint">Queue order: ' + escapeHtml(pv.order.join(' → ')) +
            ' (fastest first by measurement; a layer not measured yet keeps the starting order).</p>');
    }
    if (!pv.changes) parts.push('<p class="form-hint">The list already holds this preset; applying it only marks it active.</p>');
    return (
        '<div class="preset-preview" aria-live="polite">' +
        '<h4 class="presets__title">Apply “' + escapeHtml(p.label) + '”?</h4>' +
        parts.join('') +
        '<div class="gen-actions">' +
        '<button type="button" class="btn btn--primary btn--sm" data-preset-act="apply"' + (presetState.applying ? ' disabled' : '') + '>Apply</button>' +
        '<button type="button" class="btn btn--secondary btn--sm" data-preset-act="cancel">Cancel</button>' +
        '</div></div>'
    );
}

// The active preset's layers in queue order: state, speed, memory, and Benchmark &
// tune (the editor's own, run on the row's machine) with its live progress.
function presetStatusHtml() {
    const rows = (typeof genRows !== 'undefined' ? genRows : []).filter((r) => r.enabled && !r.retired && r.id);
    if (!rows.length) return '';
    const items = rows.map((row) => {
        const index = genRows.indexOf(row);
        const rate = presetRateOf(row.id);
        const live = typeof benchLive === 'function' && !genIsAll(row) ? benchLive(row) : null;
        const active = typeof genIsAll === 'function' && genIsAll(row)
            ? benchActiveMachines(row).length > 0 : benchIsActive(live);
        let state;
        if (row.precisionHold) state = 'on hold: ' + row.precisionHold;
        else if (row.volumesTotal !== null && row.volumesTotal !== undefined) state = row.volumesDone + '/' + row.volumesTotal + ' volumes';
        else state = genStatsPending ? 'counting volumes…' : 'waiting';
        let bench;
        if (active) {
            const where = live ? benchPhase(live) : { head: 'Benchmarking', time: '' };
            bench = '<span class="preset-bench" role="status"><span class="bench-run__spin" aria-hidden="true"></span>' +
                escapeHtml(where.head + (where.time ? ' (' + where.time + ')' : '')) +
                (live && live.progress && live.progress.rate_text ? escapeHtml(' · ' + live.progress.rate_text + ' so far') : '') +
                '</span> <button type="button" class="btn btn--secondary btn--sm" data-preset-act="bench-cancel" data-idx="' + index + '">Cancel</button>' +
                (live && where.note ? '<span class="preset-dim preset-bench__note">' + escapeHtml(where.note) + '</span>' : '');
        } else {
            bench = '<button type="button" class="btn btn--secondary btn--sm" data-preset-act="bench" data-idx="' + index + '"' +
                ' title="Times this layer on real pages from your library, then tunes its pools; the OCR queue pauses meanwhile">Benchmark &amp; tune</button>';
        }
        return (
            '<li class="preset-status__item">' +
            '<span class="preset-status__name">' + escapeHtml(row.name) +
            (row.primary ? ' <span class="chip chip--apache" title="writes the bare <Volume>.mokuro readers open">main file</span>' : '') +
            '</span>' +
            '<span class="preset-status__state">' + escapeHtml(state) + '</span>' +
            '<span class="preset-rate">' + escapeHtml(rate.text) +
            (rate.basis ? ' <span class="preset-dim">' + escapeHtml(rate.basis) + '</span>' : '') + '</span>' +
            '<span class="preset-status__bench">' + bench + '</span>' +
            presetMemoryOf(row.engine).map((w) => '<span class="preset-warn" role="note">' + escapeHtml(w) + '</span>').join('') +
            '</li>'
        );
    });
    const note = presetState.catalog && presetState.catalog.volume_note;
    return (
        '<div class="preset-status">' +
        '<h5 class="preset-preview__h">Layers, in queue order</h5>' +
        '<ol class="preset-status__list">' + items.join('') + '</ol>' +
        (note ? '<p class="form-hint">' + escapeHtml(note) + '</p>' : '') +
        '</div>'
    );
}

// ---- actions ----------------------------------------------------------------

async function presetSelect(id) {
    presetState.selected = id;
    presetState.preview = null;
    presetState.previewError = null;
    if (id === presetState.active || id === 'custom') {
        presetsRender();
        return;
    }
    presetState.loading = true;
    presetsRender();
    try {
        const r = await apiPost('/ocr/generations/preset', { preset: id, dry_run: true });
        if (presetState.selected !== id) return;
        presetState.preview = r.preview || null;
    } catch (err) {
        if (presetState.selected !== id) return;
        presetState.previewError = err.message;
    } finally {
        if (presetState.selected === id) {
            presetState.loading = false;
            presetsRender();
        }
    }
}

async function presetApply() {
    const id = presetState.selected;
    if (!id || presetState.applying) return;
    const confirm = document.getElementById('preset-confirm-primary');
    if (confirm && !confirm.checked) {
        showToast('Tick "Make hayai-nova the primary generation" to apply this preset', 'warning');
        confirm.focus();
        return;
    }
    presetState.applying = true;
    presetsRender();
    try {
        const result = await apiPost('/ocr/generations/preset', {
            preset: id,
            confirm_primary: !!(confirm && confirm.checked),
        });
        presetState.selected = null;
        presetState.preview = null;
        adoptGenerations(result);
        const label = (presetById(id) || { label: id }).label;
        showToast(liveApplyMessage(result, 'Preset ' + label + ' saved'), result?.restart_required ? 'warning' : 'success');
        if (typeof loadUpgrade === 'function') loadUpgrade();
    } catch (err) {
        presetState.previewError = err.message;
        if (err.payload && err.payload.preview) presetState.preview = err.payload.preview;
        showToast(err.message, 'error');
    } finally {
        presetState.applying = false;
        presetsRender();
    }
}

function onPresetAction(event) {
    const el = event.currentTarget;
    const act = el.dataset.presetAct;
    if (act === 'apply') presetApply();
    else if (act === 'cancel') {
        presetState.selected = presetState.active;
        presetState.preview = null;
        presetState.previewError = null;
        presetsRender();
    } else if (act === 'bench') startBench(parseInt(el.dataset.idx, 10));
    else if (act === 'bench-cancel') cancelBench(parseInt(el.dataset.idx, 10));
}

// ---- the editor's rows and its Add menu -------------------------------------

// One line under a row of the editor: its measured speed.
function presetsRowRateHtml(row) {
    if (!row.id || !presetState.catalog) return '';
    const rate = presetRateOf(row.id);
    return '<p class="gen__rate">Speed: ' + escapeHtml(rate.text) +
        (rate.basis ? ' <span class="preset-dim">' + escapeHtml(rate.basis) + '</span>' : '') + '</p>';
}

function genAddMenuToggle(force) {
    const menu = document.getElementById('gen-add-menu');
    const btn = document.getElementById('gen-add-btn');
    if (!menu || !btn) return addGeneration();
    const open = typeof force === 'boolean' ? force : menu.hidden;
    if (open) menu.innerHTML = genAddMenuHtml();
    menu.hidden = !open;
    btn.setAttribute('aria-expanded', open ? 'true' : 'false');
    if (open) {
        const first = menu.querySelector('button:not([disabled])');
        if (first) first.focus();
    }
}

function genAddMenuHtml() {
    const templates = (presetState.catalog && presetState.catalog.templates) || [];
    const items = templates.map((t, i) =>
        '<button type="button" class="gen-add__item" role="menuitem" data-template="' + i + '"' + (t.offered ? '' : ' disabled') + '>' +
        '<span class="gen-add__label">' + escapeHtml(t.label) + presetLicenceChips(t.licences) + '</span>' +
        '<span class="gen-add__blurb">' + escapeHtml(t.blurb) + '</span>' +
        (t.why_not ? '<span class="preset-card__why">' + escapeHtml(t.why_not) + '</span>' : '') +
        (t.memory || []).map((w) => '<span class="preset-warn">' + escapeHtml(w) + '</span>').join('') +
        '</button>').join('');
    return items +
        '<button type="button" class="gen-add__item" role="menuitem" data-template="empty">' +
        '<span class="gen-add__label">Empty row</span>' +
        '<span class="gen-add__blurb">A row to set up yourself, engine by engine.</span></button>';
}

document.addEventListener('click', (event) => {
    const menu = document.getElementById('gen-add-menu');
    if (!menu || menu.hidden) return;
    const item = event.target.closest && event.target.closest('.gen-add__item');
    if (item && menu.contains(item)) {
        const which = item.dataset.template;
        const templates = (presetState.catalog && presetState.catalog.templates) || [];
        genAddMenuToggle(false);
        if (which === 'empty') addGeneration();
        else {
            const t = templates[parseInt(which, 10)];
            if (t) addGeneration({ engine: t.engine, detector: t.detector });
        }
        return;
    }
    if (!event.target.closest('#gen-add-btn')) genAddMenuToggle(false);
});

document.addEventListener('keydown', (event) => {
    const menu = document.getElementById('gen-add-menu');
    if (event.key === 'Escape' && menu && !menu.hidden) {
        genAddMenuToggle(false);
        document.getElementById('gen-add-btn').focus();
    }
});

// While a preset is active and the section is on screen, the list is read again
// now and then: the server re-sorts a preset's layers as measurements arrive.
window.setInterval(() => {
    if (document.hidden || !presetState.active || presetState.active === 'custom') return;
    const mount = document.getElementById('ocr-preset-mount');
    if (!mount || mount.offsetParent === null) return;
    if (presetState.selected !== presetState.active) return;
    if (typeof genIsDirty === 'function' && genIsDirty()) return;
    loadGenerations();
}, PRESET_POLL_MS);

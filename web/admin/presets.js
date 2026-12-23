// ============================================
// OCR presets (bunko_core::presets): the picker at the top of the OCR section.
//
// A preset is a named set of layers; picking one shows what applying it does (layers
// added, kept, turned off, downloads, a primary change) and Apply sends it to
// POST /ocr/generations/preset. "Custom" is the generations editor below, folded
// away while a preset is active. For a preset, a compact list of its layers in the
// order they run (`run_order`: fastest first once every layer is measured) keeps each
// layer's state, speed and Benchmark & tune at hand; the editor keeps the configured
// order. The Add generation button of the editor offers the server's recipes
// (templates).
//
// Show individual model throughput in pages per minute. Only the preset
// estimates use local speeds to calculate daily volume counts. The cards' own
// comparison is relative (web/_static/preset-cards.js): the only times on them are
// this computer's, and a preset with any model not measured here shows none.
// ============================================

const PRESET_POLL_MS = 15000;
const PRESET_CONFLICT = 'Saved OCR settings changed elsewhere. Reload to see them, or save to replace the settings you\u2019re editing.';

const presetState = {
    active: null,      // `preset` of the last generations answer
    catalog: null,     // `preset_catalog`
    rates: {},         // `layer_rates`, by row id
    runOrder: null,    // `run_order`: {ids, names, configured_ids, reason}
    generations: [],   // the rows as the server sent them (saved, not the editor's)
    // The background refresh's, by row id: what the status lines show between full
    // answers. Nothing a request is built from.
    counts: {},        // {done, total} per row id, the freshest known
    listed: null,      // {local, processors: [name]}: the machines the last answer lists
    savedKey: null,    // the saved configuration this tab last took whole, as compared
    conflict: false,   // that configuration changed elsewhere while the editor is edited
    pollSeq: 0,        // the background refresh's own numbering
    selected: null,    // the card picked here (may differ from `active`)
    preview: null,     // the dry run of `selected`
    previewError: null,
    loading: false,
    applying: false,
    shownActive: null, // the active preset the Custom fold was last set for
};

function presetsAdopt(data) {
    if (!data || !data.preset_catalog) return;
    presetState.catalog = data.preset_catalog;
    // Retired combinations still have their original recipes on disk.
    const active = presetById(data.preset) ? data.preset : 'custom';
    const changed = presetState.active !== active;
    presetState.active = active;
    presetState.rates = data.layer_rates || {};
    presetState.runOrder = data.run_order || null;
    presetState.generations = data.generations || [];
    presetState.counts = presetsCountsOf(data.generations);
    presetState.listed = presetsListedOf(data);
    presetState.savedRows = presetsSavedRowsOf(data);
    presetState.savedPreset = data.preset || null;
    presetState.savedKey = presetsKeyOf(presetState.savedPreset, presetState.savedRows);
    presetState.conflict = false;
    genCountsSeq += 1;
    genBenchGoneRecheck();
    if (!presetState.selected || changed) {
        presetState.selected = presetState.active;
        presetState.preview = null;
        presetState.previewError = null;
    }
    presetsSyncCustom();
    presetsRender();
}

// The saved configuration of a generations answer, as two tabs compare it: the rows'
// own settings and each processor's saved pools (never counts, speeds or states).
function presetsSavedRowsOf(data) {
    return (data.generations || []).map((g) => ({
        id: g.id || null, name: g.name, engine: g.engine, detector: g.detector === undefined ? null : g.detector,
        patch_budget: g.patch_budget === undefined ? null : g.patch_budget,
        precision: g.precision === undefined ? null : g.precision,
        primary: !!g.primary, enabled: g.enabled !== false, retired: g.retired || null,
        pools: g.pools || {}, processor_pools: Object.assign({}, g.processor_pools),
    }));
}

function presetsKeyOf(preset, rows) {
    return genStableJson({ preset: preset || null, rows: rows });
}

// The machines an answer lists: this server while it does OCR, and every processor.
function presetsListedOf(data) {
    return {
        local: data.local_processing !== false,
        processors: (data.processors || []).filter((p) => !p.local).map((p) => p.name),
    };
}

function presetsCountsOf(generations) {
    const out = {};
    (generations || []).forEach((g) => {
        if (g.id && typeof g.volumes_total === 'number') {
            out[g.id] = { done: typeof g.volumes_done === 'number' ? g.volumes_done : 0, total: g.volumes_total };
        }
    });
    return out;
}

// Fresh volume counts (the stats answer, by id).
function presetsCounts(byId) {
    Object.keys(byId || {}).forEach((id) => {
        const stats = byId[id];
        if (stats && typeof stats.volumes_total === 'number') {
            presetState.counts[id] = { done: typeof stats.volumes_done === 'number' ? stats.volumes_done : 0, total: stats.volumes_total };
        }
    });
}

// A processor's pools this tab saved: part of what it knows to be saved.
function presetsSavedPools(id, machine, pools) {
    const row = (presetState.savedRows || []).find((r) => r.id === id);
    if (!row) return;
    row.processor_pools[machine] = pools;
    presetState.savedKey = presetsKeyOf(presetState.savedPreset, presetState.savedRows);
}

// Of `machines` ('local' or processor names), the ones the server's last answer no
// longer lists.
function presetsUnlisted(machines) {
    const listed = presetState.listed;
    if (!listed) return [];
    return machines.filter((m) => (m === 'local' ? !listed.local : listed.processors.indexOf(m) < 0));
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
        ? 'Custom OCR settings'
        : 'Customize models and processing order';
    if (presetState.shownActive !== presetState.active) {
        fold.open = custom;
        presetState.shownActive = presetState.active;
    }
}

// ---- rendering ------------------------------------------------------------

// The notice that the saved settings changed elsewhere: beside Save models, outside
// the progress section and any preview.
function presetsShowConflict() {
    const note = document.getElementById('gen-conflict');
    if (!note) return;
    note.hidden = !presetState.conflict;
    note.textContent = presetState.conflict ? PRESET_CONFLICT : '';
}

function presetsRender() {
    presetsShowConflict();
    const mount = document.getElementById('ocr-preset-mount');
    if (!mount || !presetState.catalog) return;
    const estimates = presetsList().map(presetEstimate);
    const cards = presetsList().map((p, i) => presetCardHtml(p, estimates[i])).join('');
    // Concrete times come only from this computer's own measurements, so the cards
    // speak of them only where this server does OCR itself; a server that leaves OCR
    // to processors never has them.
    const local = presetLocal();
    const howTo = 'Local estimates appear after this computer has measured every model in the preset.';
    const untimed = local && presetsList().some((p, i) => !estimates[i] && presetTimeable(p));
    const timing = estimates.some(Boolean)
        ? '<p class="form-hint preset-timing">“This computer” uses your measured speeds. Daily totals assume continuous processing, one model at a time.' +
          (untimed ? ' ' + howTo : '') + '</p>'
        : untimed ? '<p class="form-hint preset-timing">' + howTo + '</p>' : '';
    const expanded = mount.querySelector('.preset-details[open]');
    const progress = mount.querySelector('.preset-status[open]');
    const details = window.BunkoPresets.comparisonHtml(presetsList());
    const panel = '<div class="presets__panel" id="preset-panel">' + presetPanelHtml() + '</div>';
    const preview = presetState.selected !== presetState.active;
    mount.innerHTML =
        '<div class="presets">' +
        '<div class="presets__cards preset-options" role="radiogroup" aria-label="OCR presets">' + window.BunkoPresets.choicesHtml(presetsList(), cards) + '</div>' +
        timing + (preview ? panel : '') +
        '<details class="preset-details"' + (expanded ? ' open' : '') + '><summary>Compare models and licenses</summary>' +
        details + '</details>' +
        (preview ? '' : panel) +
        '</div>';
    if (progress && mount.querySelector('.preset-status')) mount.querySelector('.preset-status').open = true;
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
    const expanded = panel.querySelector('.preset-status')?.open;
    const focus = panel.contains(document.activeElement) ? document.activeElement : null;
    panel.innerHTML = presetPanelHtml();
    const status = panel.querySelector('.preset-status');
    if (status && expanded) status.open = true;
    if (status && focus) {
        const action = focus.dataset.presetAct;
        const target = action && focus.dataset.id && status.querySelector('[data-preset-act="' + action + '"][data-id="' + CSS.escape(focus.dataset.id) + '"]');
        (target || status.querySelector('summary')).focus({ preventScroll: true });
    }
    panel.querySelectorAll('[data-preset-act]').forEach((el) => {
        el.addEventListener('click', onPresetAction);
    });
}

function presetLicenceChips(licences) {
    return window.BunkoPresets.licenceChips(licences);
}

// The row of the list that reads as `layer` (engine, effective detector, and the
// default patch budget where it applies), if there is one.
function presetRowOf(layer) {
    // Match the server's preference for a runnable primary, then enabled rows.
    const matches = presetState.generations.filter((g) =>
        !g.retired && g.engine === layer.engine &&
        (g.effective_detector || g.detector) === layer.detector &&
        (!g.patch_budget_applies || g.patch_budget === 512));
    return matches.find((g) => g.primary && g.enabled) ||
        matches.find((g) => g.enabled) || matches[0] || null;
}

function presetRateOf(id) {
    const r = id ? presetState.rates[id] : null;
    return r || { measured: false, text: 'not measured yet', basis: null };
}

function presetMemoryOf(engine) {
    const memory = (presetState.catalog && presetState.catalog.memory) || {};
    return memory[engine] || [];
}

function presetDuration(seconds) {
    const rounded = Math.max(1, Math.round(seconds));
    if (rounded < 60) return rounded + ' s';
    if (rounded < 600) return Math.floor(rounded / 60) + ' min' +
        (rounded % 60 ? ' ' + (rounded % 60) + ' s' : '');
    const minutes = Math.round(seconds / 60);
    return minutes < 60 ? minutes + ' min' : Math.floor(minutes / 60) + ' h' +
        (minutes % 60 ? ' ' + (minutes % 60) + ' min' : '');
}

// Include all passes, never mix measurements from different processors.
// Only quote upgrade time when the current set is a strict subset.
function presetEstimate(p) {
    const current = presetState.generations.filter((g) => g.enabled !== false && !g.retired);
    const rows = p.id === 'custom' ? current : p.layers.map(presetRowOf);
    if (!rows.length || !p.offered) return '';
    const pages = presetState.catalog.volume_pages || 200;
    const seconds = rows.map((r) => {
        const rate = r && presetRateOf(r.id).local_pages_per_second;
        return Number.isFinite(rate) && rate > 0 ? pages / rate : NaN;
    });
    const total = seconds.reduce((a, b) => a + b, 0);
    if (!Number.isFinite(total) || total <= 0) return '';
    const daily = Number((86400 / total).toPrecision(2));
    let text = 'About ' + presetDuration(total) + ' per ' + pages + ' pages · ' +
        daily + (daily === 1 ? ' volume/day' : ' volumes/day');
    if (current.length && current.length < rows.length && current.every((r) => rows.includes(r))) {
        const extra = seconds.reduce((sum, time, i) => sum + (current.includes(rows[i]) ? 0 : time), 0);
        text += ' · ' + presetDuration(extra) + ' extra per volume';
    }
    return text;
}

// Whether this server does OCR itself (`local_processing`, admin.js): only then can
// it measure anything, and only then do the cards speak of its times.
function presetLocal() {
    return typeof genLocalProcessing === 'undefined' || genLocalProcessing;
}

// A card that could show a time for this computer: offered, and with models to time.
function presetTimeable(p) {
    if (!p.offered) return false;
    return p.id !== 'custom' || presetState.generations.some((g) => g.enabled !== false && !g.retired);
}

function presetCardHtml(p, estimate) {
    const warnings = [];
    const layers = p.id === 'custom'
        ? presetState.generations.filter((g) => g.enabled !== false && !g.retired) : p.layers;
    layers.forEach((l) => presetMemoryOf(l.engine).forEach((w) => {
        if (!warnings.includes(w)) warnings.push(w);
    }));
    return window.BunkoPresets.cardHtml(p, {
        name: 'ocr-preset', checked: p.id === presetState.selected,
        active: p.id === presetState.active, warnings, estimate,
        untimed: !estimate && presetLocal() && presetTimeable(p) ? 'not timed yet' : '',
    });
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
        return '<p class="form-hint">Choose your models and processing order in Custom OCR settings.</p>';
    }
    return presetStatusHtml();
}

function presetCustomSwitchHtml() {
    return (
        '<div class="preset-preview">' +
        '<p>Keep these models and switch to <strong>Custom</strong>? They will run in the order you list them, ' +
        'whatever is measured, instead of by measured speed.</p>' +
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
    bits.push('<span class="preset-rate">' + escapeHtml(rate.rate || rate.text) +
        (rate.basis ? ' <span class="preset-dim">' + escapeHtml(rate.basis) + '</span>' : '') + '</span>');
    if (extra) bits.push(extra);
    return '<li>' + bits.join(' · ') +
        (r.memory || []).map((w) => '<span class="preset-warn" role="note">' + escapeHtml(w) + '</span>').join('') + '</li>';
}

function presetChangesHtml(pv, checkboxId) {
    const parts = [];
    const change = pv.primary_change;
    if (change) {
        parts.push(
            '<div class="alert alert--warning preset-preview__primary" role="alert">' +
            '<p><strong>The file for new volumes will change.</strong> ' + escapeHtml(change.text) + '</p>' +
            '<label class="check"><input type="checkbox" id="' + checkboxId + '"> ' +
            'Confirm the change for new volumes</label></div>');
    }
    const section = (title, list, extra) => list && list.length
        ? '<h5 class="preset-preview__h">' + escapeHtml(title) + '</h5><ul class="preset-preview__list">' +
          list.map((r) => presetRowLineHtml(r, extra)).join('') + '</ul>'
        : '';
    parts.push(section('Added', pv.added));
    parts.push(section('Kept', pv.kept));
    parts.push(section('Turned on again', pv.turned_on, '<span class="preset-dim">its files stay; it reads only the volumes it has not read</span>'));
    parts.push(section('Turned off', pv.turned_off, '<span class="preset-dim">Bunko keeps the saved OCR results and can reuse them if you enable this model again.</span>'));
    if (pv.downloads && pv.downloads.length) {
        parts.push('<details><summary>Download details</summary><p class="form-hint">Only missing files are downloaded. ' +
            pv.downloads.map((d) => escapeHtml(d.model + ' ' + d.size)).join(', ') + '.</p></details>');
    }
    if (pv.order && pv.order.length > 1) {
        const ids = pv.order_ids || [];
        const names = pv.order.map((n, i) => (pv.primary && ids[i] === pv.primary ? n + ' (main file)' : n));
        parts.push('<p class="form-hint">Run order with the speeds measured now: ' + escapeHtml(names.join(' → ')) + ' (' +
            (pv.order_reason === 'measured'
                ? 'by measured speed; it follows new measurements'
                : 'the configured order until every model has a measured speed, then fastest first') +
            ').</p>');
    }
    if (!pv.changes) parts.push('<p class="form-hint">The list already holds this preset; applying it only marks it active.</p>');
    return parts.join('');
}

function presetPreviewHtml(pv) {
    const p = presetById(pv.preset) || { label: pv.preset };
    return (
        '<div class="preset-preview" aria-live="polite">' +
        '<h4 class="presets__title">Apply “' + escapeHtml(p.label) + '”?</h4>' +
        presetChangesHtml(pv, 'preset-confirm-primary') +
        '<div class="gen-actions">' +
        '<button type="button" class="btn btn--primary btn--sm" data-preset-act="apply"' + (presetState.applying ? ' disabled' : '') + '>Apply</button>' +
        '<button type="button" class="btn btn--secondary btn--sm" data-preset-act="cancel">Cancel</button>' +
        '</div></div>'
    );
}

// The rows in the order they run (`run_order.ids`), a sorted copy: the editor's own
// list (`genRows`) keeps the configured order, and actions go to a row by its index
// there.
function presetRunRows(rows) {
    const ids = (presetState.runOrder && presetState.runOrder.ids) || [];
    const at = (row) => {
        const i = ids.indexOf(row.id);
        return i < 0 ? ids.length : i;
    };
    return rows.map((row, i) => [at(row), i, row])
        .sort((a, b) => a[0] - b[0] || a[1] - b[1])
        .map((entry) => entry[2]);
}

// What the order of the list below means.
function presetRunOrderHint() {
    const why = presetState.runOrder && presetState.runOrder.reason;
    if (why === 'measured') return 'Models appear in the order they run, by measured speed. The order stays until a model is about a tenth faster than the one just ahead of it; then all of them are sorted by speed again.';
    if (why === 'waiting') return 'Models appear in the order they run: their configured order until every model has a measured speed, then fastest first.';
    return 'Models appear in the order they run.';
}

// The active preset's layers in the order they run: state, speed, memory, and
// Benchmark & tune (the editor's own, run on the row's machine) with its live
// progress.
function presetStatusHtml() {
    // The saved rows (what runs), not the editor's: an unsaved edit changes nothing here
    // until it is saved.
    const saved = presetRunRows(presetState.generations.filter((g) => g.id && g.enabled !== false && !g.retired));
    if (!saved.length) return '';
    let running = false;
    const items = saved.map((g) => {
        // The editor's row of the same id: its live benchmark and its volume counts. An
        // action needs one (a row deleted in the editor, not yet saved, has none).
        const row = (typeof genRows !== 'undefined' ? genRows : []).find((r) => r.id === g.id) || null;
        const rate = presetRateOf(g.id);
        const live = row && typeof benchLive === 'function' && !genIsAll(row) ? benchLive(row) : null;
        const active = row && typeof genIsAll === 'function' && genIsAll(row)
            ? benchActiveMachines(row).length > 0 : benchIsActive(live);
        const hold = typeof g.precision_hold === 'string' && g.precision_hold ? g.precision_hold : null;
        // The freshest counts: the last answer's, else the editor's, else the saved list's.
        const fresh = presetState.counts[g.id];
        const done = fresh ? fresh.done : (row ? row.volumesDone : g.volumes_done);
        const total = fresh ? fresh.total : (row ? row.volumesTotal : g.volumes_total);
        let state;
        if (hold) state = 'on hold: ' + hold;
        else if (total !== null && total !== undefined) state = (done || 0) + ' of ' + total + ' volumes';
        else state = genStatsPending ? 'Counting volumes…' : 'Progress unavailable';
        // Benchmark times the saved model on the machines the server lists now: never a
        // draft recipe, never a machine that is gone.
        let why = null;
        if (!row) why = 'Removed in the editor: save or revert the editor first';
        else if (typeof genRecipeEdited === 'function' && genRecipeEdited(g.id)) why = 'Changed in the editor: save or revert the editor first';
        else if (presetsUnlisted(genIsAll(row) ? benchEligibleMachines(row) : [genPoolMachine(row)]).length) why = GEN_MACHINES_CHANGED;
        const off = why ? ' disabled title="' + escapeHtml(why) + '"' : '';
        let bench;
        if (active) {
            running = true;
            const where = live ? benchPhase(live) : { head: 'Benchmarking', time: '' };
            bench = '<span class="preset-bench" role="status"><span class="bench-run__spin" aria-hidden="true"></span>' +
                escapeHtml(where.head + (where.time ? ' (' + where.time + ')' : '')) +
                (live && live.progress && live.progress.rate_text ? escapeHtml(' · ' + live.progress.rate_text + ' so far') : '') +
                '</span> <button type="button" class="btn btn--secondary btn--sm" data-preset-act="bench-cancel" data-id="' + escapeHtml(g.id) + '"' + off + '>Cancel</button>' +
                (live && where.note ? '<span class="preset-dim preset-bench__note">' + escapeHtml(where.note) + '</span>' : '');
        } else {
            bench = '<button type="button" class="btn btn--secondary btn--sm" data-preset-act="bench" data-id="' + escapeHtml(g.id) + '"' +
                (off || ' title="Times this layer on real pages from your library, then tunes its pools; the OCR queue pauses meanwhile"') + '>Benchmark &amp; tune</button>';
        }
        return (
            '<li class="preset-status__item">' +
            '<span class="preset-status__name">' + escapeHtml(g.name) +
            (g.primary ? ' <span class="preset-dim">writes the main file</span>' : '') +
            '</span>' +
            '<span class="preset-status__state">' + escapeHtml(state) + '</span>' +
            '<span class="preset-rate">' + escapeHtml(rate.rate || rate.text) +
            (rate.basis ? ' <span class="preset-dim">' + escapeHtml(rate.basis) + '</span>' : '') + '</span>' +
            '<span class="preset-status__bench">' + bench + '</span>' +
            presetMemoryOf(g.engine).map((w) => '<span class="preset-warn" role="note">' + escapeHtml(w) + '</span>').join('') +
            '</li>'
        );
    });
    return (
        '<details class="preset-status fold-tech"' + (running ? ' open' : '') + '>' +
        '<summary>Model progress and benchmarks' + (running ? ' · Benchmark running' : '') + '</summary>' +
        '<p class="form-hint">' + presetRunOrderHint() + ' When several processors have tested a model, its speed is their combined rate. ' +
        'Benchmarking pauses the OCR queue while Bunko tests pages from your library.</p>' +
        '<ol class="preset-status__list">' + items.join('') + '</ol></details>'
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
        showToast('Tick "Confirm the change for new volumes" to apply this preset', 'warning');
        confirm.focus();
        return;
    }
    presetState.applying = true;
    presetsRender();
    const seq = genRequestStart();
    try {
        const result = await apiPost('/ocr/generations/preset', {
            preset: id,
            confirm_primary: !!(confirm && confirm.checked),
        });
        const label = (presetById(id) || { label: id }).label;
        showToast(liveApplyMessage(result, 'Preset ' + label + ' saved'), result?.restart_required ? 'warning' : 'success');
        // A later load, Save or Apply of this tab answers instead: nothing here is
        // touched (the picker, the preview, the list).
        if (seq !== genLoadSeq) return;
        presetState.selected = null;
        presetState.preview = null;
        adoptGenerations(result);
        if (typeof loadUpgrade === 'function') loadUpgrade();
    } catch (err) {
        if (seq !== genLoadSeq) return;
        presetState.previewError = err.message;
        if (err.payload && err.payload.preview) presetState.preview = err.payload.preview;
        showToast(err.message, 'error');
    } finally {
        genRequestEnd();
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
    } else if (act === 'bench' || act === 'bench-cancel') {
        // The saved row's place in the editor, found by its id now: the editor may have
        // moved since this list was drawn.
        const index = genRows.findIndex((r) => r.id && r.id === el.dataset.id);
        if (index < 0) return;
        if (act === 'bench') startBench(index);
        else cancelBench(index);
    }
}

// ---- the editor's rows and its Add menu -------------------------------------

// One line under a row of the editor: its measured speed.
function presetsRowRateHtml(row) {
    if (!row.id || !presetState.catalog) return '';
    const rate = presetRateOf(row.id);
    return '<p class="gen__rate">Speed: ' + escapeHtml(rate.rate || rate.text) +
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

// The background refresh. It asks nothing while a load, Save or Apply of this tab is
// out, and drops its answer if one of them started or finished meanwhile, or a newer
// refresh was asked (theirs is newer). With nothing edited in the editor (the list and
// every processor's pools) the answer is taken whole, as a load would. Otherwise it
// is display-only: the speeds, the run order and its reason, and the volume counts,
// by row id; nothing a Save, Apply or Benchmark is built from, and the editor is never
// marked clean. A saved configuration changed elsewhere meanwhile is said, not taken.
async function presetsRefresh(signal) {
    if (genInFlight > 0 || genBenchApplying > 0) return;
    const epoch = genEpoch;
    const mine = ++presetState.pollSeq;
    let data;
    try {
        data = await apiGet('/ocr/generations', signal);
    } catch (err) {
        return false;
    }
    if (epoch !== genEpoch || mine !== presetState.pollSeq ||
        genInFlight > 0 || genBenchApplying > 0) return;
    if (!data || !data.preset_catalog) return;
    const edited = genIsDirty() || genProcessorDraftsDirty();
    // A preview opened meanwhile is left as the owner has it (its page, its
    // confirmation box, the editor's draft). What keeps a request safe is still taken:
    // the machines the server lists and, with edits, whether the saved settings
    // changed elsewhere (its notice is beside Save, not in the preview).
    if (presetState.selected !== presetState.active) {
        presetState.listed = presetsListedOf(data);
        if (edited) {
            presetState.conflict = presetsKeyOf(data.preset, presetsSavedRowsOf(data)) !== presetState.savedKey;
            presetsShowConflict();
        }
        return;
    }
    if (!edited) {
        adoptGenerations(data);
        return;
    }
    presetState.rates = data.layer_rates || {};
    presetState.runOrder = data.run_order || null;
    const counts = presetsCountsOf(data.generations);
    if (Object.keys(counts).length) {
        genCountsSeq += 1;
        // Complete counts: a stats request still out is overtaken (its answer is
        // dropped), so a later pending answer may ask again.
        if (!data.stats_pending) genStatsPending = false;
    }
    Object.assign(presetState.counts, counts);
    presetState.listed = presetsListedOf(data);
    presetState.conflict = presetsKeyOf(data.preset, presetsSavedRowsOf(data)) !== presetState.savedKey;
    if (data.stats_pending && !genStatsPending) {
        genStatsPending = true;
        loadGenerationStats(0, true);
    }
    if (genBenchGoneRecheck()) benchRefreshAll();
    presetsRender();
    // The editor's speed lines, in place.
    document.querySelectorAll('.gen[data-idx]').forEach((item) => {
        const row = genRows[parseInt(item.dataset.idx, 10)];
        const line = item.querySelector('.gen__rate');
        if (row && line) line.outerHTML = presetsRowRateHtml(row);
    });
}

// While a preset is active and the section is on screen, it is refreshed now and
// then: the rates and the run order change as measurements arrive.
function presetsPollTick(signal) {
    if (document.hidden || !presetState.active || presetState.active === 'custom') return;
    const mount = document.getElementById('ocr-preset-mount');
    if (!mount || mount.offsetParent === null) return;
    if (presetState.selected !== presetState.active) return;
    return presetsRefresh(signal);
}

mokuroPoll(presetsPollTick, { every: PRESET_POLL_MS });

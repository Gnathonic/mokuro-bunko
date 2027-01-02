// Run with node interop/e2e/run-order.mjs. All requests stay in Playwright.
// The admin panel's preset status lists the saved models in the order they run
// (fastest first once measured) while the editor keeps the configured order; a button
// on a moved row acts on that row. The background refresh takes a generations answer
// whole only while nothing is edited and no request of the tab is out; otherwise it
// only shows speeds, the run order and counts, says when the saved models changed
// elsewhere, and never changes what a Save, Apply or Benchmark is built from. An
// answer overtaken by a load, Save, Apply or newer refresh is dropped. The queue page
// says why the order is what it is.
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright';

// Every wait is bounded: a page that never gets there fails the run, it never hangs.
const WAIT = { timeout: 10_000 };

const row = (id, name, engine, detector, primary) => ({
    id, name, engine, detector, effective_detector: detector, primary, enabled: true,
    patch_budget: 512, patch_budget_applies: false, precision: 'auto-accuracy', pools: {},
});
// Configured: ppocr-manga (the primary) first; measured: charspot-small is faster.
const two = [
    row('g-1', 'ppocr-manga', 'ppocr-manga', 'ppocr-manga', true),
    row('g-2', 'charspot-small', 'charspot-small', 'animetext-blocks', false),
];
const four = two.concat([
    row('g-3', 'hayai-nova', 'hayai-nova', 'ppocr-manga', false),
    row('g-4', 'nar-small', 'nar-small', 'animetext-blocks', false),
]);
const rate = (text, basis) => ({ measured: true, text, rate: text, basis });
const layer = (name, detector) => ({ layer: name, engine: name, detector, licences: [], offered: true, memory: [], downloads: [] });
const catalog = {
    presets: [
        { id: 'cpu-pair', label: 'Essential', blurb: 'Two models.', layers: [layer('ppocr-manga', 'ppocr-manga'), layer('charspot-small', 'animetext-blocks')], offered: true, why_not: null },
        { id: 'compare', label: 'Comprehensive', blurb: 'Four models.', layers: [layer('hayai-nova', 'ppocr-manga'), layer('ppocr-manga', 'ppocr-manga'), layer('charspot-small', 'animetext-blocks'), layer('nar-small', 'animetext-blocks')], offered: true, why_not: null },
        { id: 'custom', label: 'Custom', blurb: 'Edit them.', layers: [], offered: true, why_not: null },
    ],
    templates: [], memory: {}, volume_note: '', volume_pages: 200,
};
const answer = (generations, preset, ids, extra) => Object.assign({
    generations,
    catalog: { engines: [], detectors: [], devices: [], patch_budgets: [512], precision_modes: ['auto-accuracy'] },
    processors: [],
    local_processing: true,
    autobench: false,
    preset,
    preset_catalog: catalog,
    layer_rates: { 'g-1': rate('60 pages/min', 'on this computer'), 'g-2': rate('120 pages/min', 'on this computer') },
    run_order: { ids, names: ids.map((id) => generations.find((g) => g.id === id).name), configured_ids: generations.map((g) => g.id), reason: 'measured' },
}, extra || {});

// A gate a test opens when it wants: `held` until `open()`.
const gate = () => {
    let open;
    const held = new Promise((resolve) => { open = resolve; });
    return { held, open };
};

// What the server answers now; tests change it as the server would. A GET takes the
// answer as it is when asked and waits for the next gate in `getGates`, if any; Save
// and Apply wait for theirs.
const server = {
    list: answer(two, 'cpu-pair', ['g-2', 'g-1']), afterPut: null, getGates: [], putGate: null, applyGate: null, applyAnswer: null,
    // A dry run's change of the main file, when a test wants one.
    primaryChange: null,
    // A benchmark's confirmation (GET of a row's bench), held while `benchGate` is.
    benchAnswer: null, benchGate: null,
    // The volume counts answer, each request held by the next gate in `statsGates`.
    stats: { generations: {} }, statsGates: [],
    // How many of the next generations GETs fail (a server error).
    failGets: 0,
};
const queueStatus = {
    pending_count: 0, queue_order: 'generation', run_order: 'measured', level: 'detailed',
    generations: [{ id: 'g-2', name: 'charspot-small' }, { id: 'g-1', name: 'ppocr-manga' }],
    // One machine reading both layers; the speeds come in configured order.
    machines: [{ name: 'box', slots: 2, jobs: [] }],
    speed: [{ generation: 'ppocr-manga', pages_per_minute: 20, machines: 1 }, { generation: 'charspot-small', pages_per_minute: 40, machines: 1 }],
};

const browser = await chromium.launch(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {});
try {
    const page = await browser.newPage();
    page.setDefaultTimeout(WAIT.timeout);
    const errors = [];
    page.on('pageerror', (error) => errors.push(error.message));
    const posts = [];
    const puts = [];
    let gets = 0;
    await page.route('**/*', async (route) => {
        const request = route.request();
        const path = new URL(request.url()).pathname;
        if (path === '/_admin/api/ocr/generations' && request.method() === 'GET') {
            gets += 1;
            if (server.failGets > 0) {
                server.failGets -= 1;
                return route.fulfill({ status: 500, json: { error: 'temporarily unavailable' } });
            }
            const now = server.list;
            const held = server.getGates.shift();
            if (held) await held.held;
            return route.fulfill({ json: now });
        }
        if (path === '/_admin/api/ocr/generations' && request.method() === 'PUT') {
            puts.push(request.postDataJSON());
            const now = server.afterPut || server.list;
            server.list = now;
            if (server.putGate) await server.putGate.held;
            return route.fulfill({ json: now });
        }
        if (path === '/_admin/api/ocr/generations/preset') {
            const body = request.postDataJSON();
            if (body.dry_run) {
                return route.fulfill({ json: { preview: {
                    preset: body.preset, label: 'Comprehensive', added: [], kept: [], turned_on: [], turned_off: [],
                    downloads: [], primary_change: server.primaryChange, order: ['ppocr-manga', 'charspot-small', 'hayai-nova', 'nar-small'],
                    order_ids: ['g-1', 'g-2', 'g-3', 'g-4'], primary: 'g-1', order_reason: 'waiting',
                    configured_order: ['ppocr-manga', 'charspot-small', 'hayai-nova', 'nar-small'], changes: true,
                } } });
            }
            // `applyAnswer`: what this Apply answers when the test says so (the saved
            // list is then left as the test set it).
            const now = server.applyAnswer || (server.list = answer(four, 'compare', ['g-1', 'g-2', 'g-3', 'g-4']));
            if (server.applyGate) await server.applyGate.held;
            return route.fulfill({ json: now });
        }
        if (/\/ocr\/generations\/[^/]+\/bench$/.test(path) && request.method() === 'GET' && server.benchAnswer) {
            const now = server.benchAnswer;
            if (server.benchGate) await server.benchGate.held;
            return route.fulfill({ json: now });
        }
        if (path === '/_admin/api/ocr/generations/derive') {
            // One stage, the one the tests' pools name.
            return route.fulfill({ json: { stages: [{ key: 'engine', name: 'Engine', device: 'cpu', derived_workers: 1, derived_capacity: 2, max_workers: 8 }] } });
        }
        if (path === '/_admin/api/ocr/generations/stats') {
            const now = server.stats;
            const held = server.statsGates.shift();
            if (held) await held.held;
            return route.fulfill({ json: now });
        }
        if (path.includes('/api/')) {
            if (request.method() === 'POST') posts.push(path);
            if (path === '/queue/api/status') return route.fulfill({ json: queueStatus });
            return route.fulfill({ json: {} });
        }
        const asset = path.replace('/_admin', '/admin') + (path.includes('.') ? '' : '/index.html');
        const file = fileURLToPath(new URL('../../web' + asset, import.meta.url));
        if (!file.endsWith('.html')) return route.fulfill({ path: file });
        const html = await readFile(file, 'utf8');
        return route.fulfill({ contentType: 'text/html', body: html.replace('<head>', '<head><base href="/"><meta name="mokuro-in-app">') });
    });
    // A page evaluation that may wait on the network: bounded like every other wait.
    const run = (fn, arg) => {
        let timer;
        const limit = new Promise((_, reject) => {
            timer = setTimeout(() => reject(new Error('page evaluation timed out')), WAIT.timeout);
        });
        return Promise.race([page.evaluate(fn, arg), limit]).finally(() => clearTimeout(timer));
    };
    const until = (fn, arg) => page.waitForFunction(fn, arg, WAIT);
    // Until the route has seen `n` generations GETs in all (bounded).
    const waitGets = async (n) => {
        const deadline = Date.now() + WAIT.timeout;
        while (gets < n) {
            if (Date.now() > deadline) throw new Error('no GET arrived');
            await new Promise((resolve) => setTimeout(resolve, 20));
        }
    };
    // The editor's rows as drawn, top to bottom (by their name fields).
    const editorNames = () => page.$$eval('.gen[data-idx]', (items) =>
        items.map((item) => item.querySelector('[data-act="name"]').value));
    const statusNames = () => page.locator('.preset-status__name').evaluateAll((items) =>
        items.map((item) => item.firstChild.textContent.trim()));
    const statusItem = (name) => page.locator('.preset-status__item').filter({ hasText: name });
    const benchButton = (name) => statusItem(name).getByRole('button', { name: 'Benchmark & tune' });
    const pools = { stage_workers: { engine: 3 }, queue_capacity: {}, stage_device: {} };

    await page.goto('http://localhost/_admin/#ocr');
    await page.waitForSelector('.preset-status__list .preset-status__item', { state: 'attached', ...WAIT });
    assert.deepEqual(await statusNames(), ['charspot-small', 'ppocr-manga'], 'status rows in run order');
    const hint = await page.locator('.preset-status .form-hint').textContent();
    assert.match(hint, /by measured speed/);
    assert.match(hint, /about a tenth faster than the one just ahead/);
    assert.match(await page.locator('.preset-status__item').nth(1).textContent(), /writes the main file/);
    // The editor keeps the configured order, in memory and on screen.
    assert.deepEqual(await run(() => genRows.map((r) => r.id)), ['g-1', 'g-2']);
    assert.deepEqual(await editorNames(), ['ppocr-manga', 'charspot-small'], 'editor drawn in configured order');
    // Benchmark on the first status row (configured second) benchmarks g-2: a real
    // click, which fails if the button is hidden or disabled.
    await page.locator('.preset-status > summary').click(WAIT);
    const benched = page.waitForRequest((r) => r.method() === 'POST' && r.url().includes('/bench'), WAIT);
    await page.locator('.preset-status__item').first().getByRole('button', { name: 'Benchmark & tune' }).click(WAIT);
    assert.equal(new URL((await benched).url()).pathname, '/_admin/api/ocr/generations/g-2/bench');
    assert.ok(!posts.some((p) => p.includes('/g-1/')), 'nothing posted for g-1: ' + JSON.stringify(posts));

    // Edited (a row moved, a processor's pools changed): the refresh only shows. The
    // status follows the new order and the new counts; the move, the pools and the
    // editor's own drawing stay, and the editor stays unsaved.
    await run(() => { document.getElementById('gen-custom').open = true; });
    await page.locator('[data-act="up"][data-idx="1"]').click(WAIT);
    assert.deepEqual(await editorNames(), ['charspot-small', 'ppocr-manga'], 'moved in the editor');
    await run((p) => {
        genRows.find((r) => r.id === 'g-1').machinePools.box = p;
        document.querySelector('.gen[data-idx="0"]').dataset.drawn = 'before the refresh';
    }, pools);
    const counted = two.map((g) => Object.assign({}, g, g.id === 'g-1' ? { volumes_done: 6, volumes_total: 10 } : {}));
    server.list = answer(counted, 'cpu-pair', ['g-1', 'g-2']);
    await run(() => presetsRefresh());
    assert.deepEqual(await statusNames(), ['ppocr-manga', 'charspot-small'], 'status follows the new order');
    assert.match(await statusItem('ppocr-manga').textContent(), /6 of 10 volumes/, 'fresh counts');
    assert.deepEqual(await editorNames(), ['charspot-small', 'ppocr-manga'], 'the move stays');
    assert.equal(await run(() => document.querySelector('.gen[data-idx="0"]').dataset.drawn), 'before the refresh', 'the editor was not drawn again');
    assert.deepEqual(await run(() => genRows.find((r) => r.id === 'g-1').machinePools.box), pools);
    assert.equal(await run(() => genIsDirty()), true, 'still unsaved');
    assert.equal(await page.locator('#gen-conflict').count(), 1);
    assert.ok(await page.locator('#gen-conflict').isHidden(), 'nothing changed elsewhere');

    // A saved model's Benchmark times the saved recipe: with its draft changed, it waits.
    await run(() => { genRows.find((r) => r.id === 'g-2').engine = 'nar-small'; presetsRenderStatus(); });
    assert.ok(await benchButton('charspot-small').isDisabled(), 'a draft recipe is not the saved model');
    assert.match(await benchButton('charspot-small').getAttribute('title'), /Changed in the editor/);
    await run(() => { genRows.find((r) => r.id === 'g-2').engine = 'charspot-small'; presetsRenderStatus(); });
    assert.ok(!(await benchButton('charspot-small').isDisabled()), 'the saved recipe again');

    // A machine the server's last answer no longer lists is never benchmarked.
    server.list = answer(counted, 'cpu-pair', ['g-1', 'g-2'], { local_processing: false });
    await run(() => presetsRefresh());
    assert.ok(await benchButton('charspot-small').isDisabled(), 'this server no longer runs OCR');
    assert.match(await benchButton('charspot-small').getAttribute('title'), /machines changed/);
    server.list = answer(counted, 'cpu-pair', ['g-1', 'g-2']);
    await run(() => presetsRefresh());
    assert.ok(!(await benchButton('charspot-small').isDisabled()), 'listed again');

    // Saved elsewhere meanwhile (another preset, four models): said beside Save, with
    // the progress section closed and during a preview; not taken.
    await run(() => { document.querySelector('.preset-status').open = false; });
    server.list = answer(four, 'compare', ['g-1', 'g-2', 'g-3', 'g-4']);
    await run(() => presetsRefresh());
    const conflict = page.locator('#gen-conflict');
    assert.ok(await conflict.isVisible(), 'the notice shows beside Save');
    assert.equal(await conflict.textContent(), 'Saved OCR settings changed elsewhere. Reload to see them, or save to replace the settings you\u2019re editing.');
    await page.locator('input[name="ocr-preset"][value="compare"]').check({ force: true, ...WAIT });
    await until(() => presetState.selected === 'compare' && !!presetState.preview);
    assert.ok(await conflict.isVisible(), 'and during a preview');
    await page.locator('input[name="ocr-preset"][value="cpu-pair"]').check({ force: true, ...WAIT });
    await until(() => presetState.selected === presetState.active);
    assert.equal(await run(() => genRows.length), 2, 'the editor is untouched');
    assert.equal(await run(() => presetState.active), 'cpu-pair');
    assert.deepEqual(await statusNames(), ['ppocr-manga', 'charspot-small'], 'the saved models this tab knows');
    // Saved anyway: the list as edited, in its configured (edited) order.
    server.afterPut = answer([two[1], two[0]], 'custom', ['g-2', 'g-1'], { run_order: { ids: ['g-2', 'g-1'], names: ['charspot-small', 'ppocr-manga'], configured_ids: ['g-2', 'g-1'], reason: 'configured' } });
    await run(() => saveGenerations());
    assert.deepEqual(puts.at(-1).generations.map((g) => g.id), ['g-2', 'g-1']);
    assert.equal(await run(() => genIsDirty()), false);
    assert.ok(await conflict.isHidden(), 'saved: the notice goes');
    server.afterPut = null;

    // Only a processor's pools edited: still an edit, so the refresh only shows.
    server.list = answer(two, 'cpu-pair', ['g-2', 'g-1']);
    await run((p) => { genRows.find((r) => r.id === 'g-1').machinePools.box = p; }, pools);
    await run(() => presetsRefresh());
    assert.deepEqual(await run(() => genRows.map((r) => r.id)), ['g-2', 'g-1'], 'pools edited: not taken');
    assert.deepEqual(await run(() => genRows.find((r) => r.id === 'g-1').machinePools.box), pools, 'the pools stay');
    await run(() => { delete genRows.find((r) => r.id === 'g-1').machinePools.box; });

    // Nothing edited: a list changed elsewhere is taken whole.
    await run(() => presetsRefresh());
    assert.deepEqual(await run(() => genRows.map((r) => r.id)), ['g-1', 'g-2'], 'taken whole');
    assert.equal(await run(() => presetState.active), 'cpu-pair');

    // While a Save is out, the refresh asks nothing.
    const saved = answer([two[1], two[0]], 'custom', ['g-2', 'g-1']);
    server.afterPut = saved;
    server.putGate = gate();
    const before = puts.length;
    await run(() => { window.saving = saveGenerations(); });
    await until(() => genInFlight > 0);
    const asked = gets;
    await run(() => presetsRefresh());
    assert.equal(gets, asked, 'no refresh while a Save is out');
    server.putGate.open();
    server.putGate = null;
    await run(() => window.saving);
    assert.equal(puts.length, before + 1);
    // A refresh asked before a Save finishes is dropped: the Save's list stays.
    server.list = answer(two, 'cpu-pair', ['g-2', 'g-1']);
    await run(() => loadGenerations());
    const late = gate();
    server.getGates.push(late);
    const sent = gets;
    await run(() => { window.lateRefresh = presetsRefresh(); });
    await waitGets(sent + 1);
    server.afterPut = saved;
    await run(() => { genRows.reverse(); return saveGenerations(); });
    late.open();
    await run(() => window.lateRefresh);
    assert.deepEqual(await run(() => genRows.map((r) => r.id)), ['g-2', 'g-1'], 'the Save stays');
    assert.equal(await run(() => presetState.active), 'custom');
    assert.equal(await run(() => genIsDirty()), false);
    server.afterPut = null;
    // Of two refreshes, the older answer never replaces the newer one.
    server.list = answer(two, 'cpu-pair', ['g-2', 'g-1']);
    await run(() => loadGenerations());
    const older = gate();
    server.getGates.push(older);
    const first = gets;
    await run(() => { window.olderRefresh = presetsRefresh(); });
    await waitGets(first + 1);
    server.list = answer(two, 'cpu-pair', ['g-1', 'g-2'], { run_order: { ids: ['g-1', 'g-2'], names: ['ppocr-manga', 'charspot-small'], configured_ids: ['g-1', 'g-2'], reason: 'waiting' } });
    await run(() => presetsRefresh());
    older.open();
    await run(() => window.olderRefresh);
    assert.equal(await run(() => presetState.runOrder.reason), 'waiting', 'the newer answer stays');
    // A load overtaken by a Save: the Save's list stays.
    server.list = answer(two, 'cpu-pair', ['g-2', 'g-1']);
    await run(() => loadGenerations());
    const slow = gate();
    server.getGates.push(slow);
    const loads = gets;
    await run(() => { window.slowLoad = loadGenerations(); });
    await waitGets(loads + 1);
    server.afterPut = saved;
    await run(() => { genRows.reverse(); return saveGenerations(); });
    slow.open();
    await run(() => window.slowLoad);
    assert.deepEqual(await run(() => genRows.map((r) => r.id)), ['g-2', 'g-1'], 'the Save outlives an older load');
    assert.equal(await run(() => presetState.active), 'custom');
    server.afterPut = null;

    // An Apply overtaken by a Revert: the Revert's list stays, the picker still shows
    // the active preset and the refresh keeps running.
    server.list = answer(two, 'cpu-pair', ['g-2', 'g-1']);
    await run(() => loadGenerations());
    await until(() => genRows.length === 2 && genRows[0].id === 'g-1');
    await run(() => { document.getElementById('gen-custom').open = true; });
    await page.locator('[data-act="up"][data-idx="1"]').click(WAIT);
    // Saved meanwhile in another order: what the Revert reads, unlike the Apply's answer.
    const reordered = [four[1], four[0], four[2], four[3]];
    server.applyAnswer = answer(four, 'compare', ['g-1', 'g-2', 'g-3', 'g-4']);
    server.list = answer(reordered, 'compare', ['g-2', 'g-1', 'g-3', 'g-4']);
    server.applyGate = gate();
    await page.locator('input[name="ocr-preset"][value="compare"]').check({ force: true, ...WAIT });
    const applied = page.waitForRequest((r) => r.url().endsWith('/ocr/generations/preset') && !r.postDataJSON().dry_run, WAIT);
    await page.locator('[data-preset-act="apply"]').click(WAIT);
    await applied;
    await run(() => revertGenerations());
    await until(() => genRows.length === 4 && presetState.active === 'compare');
    server.applyGate.open();
    server.applyGate = null;
    server.applyAnswer = null;
    await until(() => !presetState.applying);
    assert.deepEqual(await run(() => genRows.map((r) => r.id)), ['g-2', 'g-1', 'g-3', 'g-4'], 'the Revert stays');
    assert.equal(await run(() => presetState.selected), 'compare', 'the picker shows the active preset');
    assert.ok(await page.locator('input[name="ocr-preset"][value="compare"]').isChecked());
    const polled = gets;
    await run(() => presetsPollTick());
    await waitGets(polled + 1);
    await until(() => presetState.pollSeq > 0 && genInFlight === 0);
    await run(() => saveGenerations());
    assert.deepEqual(puts.at(-1).generations.map((g) => g.id), ['g-2', 'g-1', 'g-3', 'g-4']);

    // An Apply overtaken by a Revert that still reads the list from before it: the
    // preview goes with the Revert and the timer's refresh asks again.
    server.list = answer(two, 'cpu-pair', ['g-2', 'g-1']);
    await run(() => loadGenerations());
    server.applyAnswer = answer(four, 'compare', ['g-1', 'g-2', 'g-3', 'g-4']);
    server.applyGate = gate();
    await page.locator('input[name="ocr-preset"][value="compare"]').check({ force: true, ...WAIT });
    await until(() => presetState.selected === 'compare' && !!presetState.preview);
    const appliedEarly = page.waitForRequest((r) => r.url().endsWith('/ocr/generations/preset') && !r.postDataJSON().dry_run, WAIT);
    await page.locator('[data-preset-act="apply"]').click(WAIT);
    await appliedEarly;
    await run(() => revertGenerations());
    await until(() => genInFlight === 1);
    server.applyGate.open();
    server.applyGate = null;
    server.applyAnswer = null;
    await until(() => !presetState.applying);
    assert.equal(await run(() => presetState.selected), 'cpu-pair', 'the preview went with the Revert');
    const ticked = gets;
    await run(() => presetsPollTick());
    await waitGets(ticked + 1);

    // A Revert whose load fails leaves the picker on the active preset, so the timer's
    // refresh asks again once the server answers.
    server.list = answer(two, 'cpu-pair', ['g-2', 'g-1']);
    await run(() => loadGenerations());
    await run(() => { document.getElementById('gen-custom').open = true; });
    await page.locator('[data-act="up"][data-idx="1"]').click(WAIT);
    server.failGets = 1;
    await run(() => revertGenerations());
    await until(() => genInFlight === 0);
    assert.equal(server.failGets, 0, 'the Revert met the error');
    assert.equal(await run(() => presetState.selected), 'cpu-pair');
    const afterError = gets;
    await run(() => presetsPollTick());
    await waitGets(afterError + 1);

    // A benchmark's "Apply these settings" waiting for its confirmation: the refresh
    // asks nothing meanwhile, and the settings land on the row as it is now.
    server.list = answer(two, 'cpu-pair', ['g-2', 'g-1']);
    await run(() => loadGenerations());
    const tuning = (spec) => ({
        state: 'done', started_at: '2026-12-01T00:00:00Z', finished_at: '2026-12-01T00:05:00Z',
        can_apply: true, processor: 'local', spec,
        best: { stage_workers: { engine: 2 }, queue_capacity: {}, stage_device: {} },
    });
    const confirmApply = async (between) => {
        server.benchAnswer = await run((r) => {
            const row = genRows.find((g) => g.id === 'g-1');
            const result = Object.assign({}, r, { spec: genSpecFor(row, 'local') });
            genBenchLast[benchSlot('g-1', 'local')] = result;
            return result;
        }, tuning(null));
        server.benchGate = gate();
        const asked = page.waitForRequest((r) => r.method() === 'GET' && new URL(r.url()).pathname.endsWith('/ocr/generations/g-1/bench'), WAIT);
        await run(() => { window.applying = applyBench(genRows.findIndex((g) => g.id === 'g-1')); });
        await asked;
        await between();
        server.benchGate.open();
        await run(() => window.applying);
        server.benchAnswer = null;
        server.benchGate = null;
    };
    await confirmApply(async () => {
        const quiet = gets;
        await run(() => presetsRefresh());
        assert.equal(gets, quiet, 'no refresh while a confirmation is out');
    });
    await until(() => !genRows.find((g) => g.id === 'g-1').stagesStale);
    assert.deepEqual(await run(() => genRows.find((g) => g.id === 'g-1').pools.stage_workers), { engine: 2 });
    assert.equal(await run(() => genIsDirty()), true, 'applied in the editor, waiting for Save');
    // The list loaded again meanwhile (a Revert): the settings land on the row by id.
    await run(() => loadGenerations());
    await confirmApply(() => run(() => loadGenerations()));
    assert.deepEqual(await run(() => genRows.find((g) => g.id === 'g-1').pools.stage_workers), { engine: 2 }, 'on the row loaded since');
    // Loaded again with another recipe for the row: nothing is applied.
    await run(() => loadGenerations());
    const otherRecipe = two.map((g) => (g.id === 'g-1' ? Object.assign({}, g, { engine: 'nar-small', detector: 'animetext-blocks', effective_detector: 'animetext-blocks' }) : g));
    await confirmApply(async () => {
        server.list = answer(otherRecipe, 'custom', ['g-1', 'g-2']);
        await run(() => loadGenerations());
    });
    assert.deepEqual(await run(() => genRows.find((g) => g.id === 'g-1').pools.stage_workers), {}, 'another recipe: not applied');
    assert.match(await run(() => genBenchNote[benchSlot('g-1', 'local')]), /^Not applied: /);
    assert.equal(await run(() => genIsDirty()), false);

    // A refresh answered after a preview opened leaves the preview, its main-file
    // confirmation and the draft as the owner has them, and still takes what keeps a
    // request safe: the notice that the saved settings changed, and the machines the
    // server lists (the editor's Benchmark & tune all then asks no missing one).
    const box = { name: 'box', local: false, catalog: { engines: ['ppocr-manga', 'charspot-small'], devices: [{ id: 'cpu', label: 'CPU' }] } };
    server.list = answer(two, 'cpu-pair', ['g-2', 'g-1'], { processors: [box] });
    await run(() => loadGenerations());
    await run((p) => {
        document.getElementById('gen-custom').open = true;
        const row = genRows.find((g) => g.id === 'g-1');
        row.machinePools.box = p;
        row.machine = GEN_ALL;
        row.open = true;
        renderGenerations();
    }, pools);
    await page.locator('[data-act="up"][data-idx="1"]').click(WAIT);
    // Another tab tunes g-1 on this server, and the processor is gone.
    const tunedElsewhere = two.map((g) => (g.id === 'g-1' ? Object.assign({}, g, { pools: { stage_workers: { engine: 3 } } }) : g));
    server.list = answer(tunedElsewhere, 'cpu-pair', ['g-2', 'g-1'], { processors: [] });
    const lateReply = gate();
    server.getGates.push(lateReply);
    const beforePreview = gets;
    await run(() => { window.lateForPreview = presetsRefresh(); });
    await waitGets(beforePreview + 1);
    server.primaryChange = { text: 'New volumes get their main file from hayai-nova.' };
    await page.locator('input[name="ocr-preset"][value="compare"]').check({ force: true, ...WAIT });
    await page.locator('#preset-confirm-primary').check(WAIT);
    lateReply.open();
    await run(() => window.lateForPreview);
    assert.ok(await page.locator('#preset-confirm-primary').isChecked(), 'still confirmed');
    assert.ok(await conflict.isVisible(), 'the change elsewhere is said beside Save');
    assert.equal(await run(() => presetState.selected), 'compare', 'the preview stays');
    const crossingPosts = posts.length;
    await page.locator('.gen[data-idx="1"] [data-act="bench-start"]').click(WAIT);
    assert.equal(posts.slice(crossingPosts).filter((p) => p.endsWith('/bench')).length, 0,
        'no benchmark for a machine the server no longer lists: ' + JSON.stringify(posts.slice(crossingPosts)));
    server.primaryChange = null;
    await page.locator('input[name="ocr-preset"][value="cpu-pair"]').check({ force: true, ...WAIT });
    await until(() => presetState.selected === presetState.active);

    // A volume counts answer asked before newer counts arrived never takes them back.
    await run(() => {
        const ask = apiGet;
        window.statsSettled = 0;
        // Counted after the caller's own continuation: a later task.
        apiGet = async (path) => {
            try {
                return await ask(path);
            } finally {
                if (path === '/ocr/generations/stats') setTimeout(() => { window.statsSettled += 1; }, 0);
            }
        };
    });
    const oldStats = gate();
    server.statsGates.push(oldStats);
    server.stats = { generations: { 'g-1': { volumes_done: 1, volumes_total: 10 } } };
    server.list = answer(two, 'cpu-pair', ['g-2', 'g-1'], { stats_pending: true });
    const statsAsked = page.waitForRequest((r) => r.url().endsWith('/ocr/generations/stats'), WAIT);
    await run(() => presetsRefresh());
    await statsAsked;
    server.list = answer(counted, 'cpu-pair', ['g-2', 'g-1']);
    await run(() => presetsRefresh());
    assert.match(await statusItem('ppocr-manga').textContent(), /6 of 10 volumes/);
    oldStats.open();
    await until(() => window.statsSettled >= 1);
    assert.match(await statusItem('ppocr-manga').textContent(), /6 of 10 volumes/, 'not rolled back');
    // A current one, asked by the refresh while the editor is edited: the progress
    // lines take it, the editor is not drawn again.
    assert.equal(await run(() => genIsDirty()), true);
    await run(() => { document.querySelector('.gen[data-idx="0"]').dataset.drawn = 'before the counts'; });
    server.stats = { generations: { 'g-1': { volumes_done: 7, volumes_total: 10 } } };
    server.list = answer(two, 'cpu-pair', ['g-2', 'g-1'], { stats_pending: true });
    await run(() => presetsRefresh());
    await until(() => window.statsSettled >= 2);
    assert.match(await statusItem('ppocr-manga').textContent(), /7 of 10 volumes/);
    assert.equal(await run(() => document.querySelector('.gen[data-idx="0"]').dataset.drawn), 'before the counts');
    server.stats = { generations: {} };
    await run(() => revertGenerations());
    await until(() => genInFlight === 0 && !genIsDirty());

    // The editor's own Benchmark & tune all: a processor the server stopped listing is
    // never asked, the reason is shown, and it goes once the processor is back.
    server.list = answer(two, 'cpu-pair', ['g-2', 'g-1'], { processors: [box] });
    await run(() => loadGenerations());
    await run((p) => {
        document.getElementById('gen-custom').open = true;
        const row = genRows.find((g) => g.id === 'g-1');
        row.machinePools.box = p;
        row.machine = GEN_ALL;
        row.open = true;
        renderGenerations();
    }, pools);
    server.list = answer(two, 'cpu-pair', ['g-2', 'g-1'], { processors: [] });
    await run(() => presetsRefresh());
    const benchPosts = posts.length;
    const editorBench = page.locator('.gen[data-idx="0"] [data-act="bench-start"]');
    assert.match(await editorBench.textContent(), / all$/);
    await editorBench.click(WAIT);
    assert.equal(posts.slice(benchPosts).filter((p) => p.endsWith('/bench')).length, 0, 'nothing posted: ' + JSON.stringify(posts.slice(benchPosts)));
    const gone = page.locator('.gen[data-idx="0"] .bench-bar__note').filter({ hasText: 'The machines changed since this list was loaded' });
    assert.ok(await gone.isVisible(), 'the reason is shown');
    server.list = answer(two, 'cpu-pair', ['g-2', 'g-1'], { processors: [box] });
    await run(() => presetsRefresh());
    assert.equal(await gone.count(), 0, 'withdrawn once the processor is back');
    server.list = answer(two, 'cpu-pair', ['g-2', 'g-1']);
    await run(() => revertGenerations());

    await page.goto('http://localhost/queue/');
    await page.waitForSelector('#run-order:not([hidden])', WAIT);
    assert.deepEqual(await page.locator('#run-order-list .queue-order__item').allTextContents(), ['1charspot-small', '2ppocr-manga']);
    assert.equal(await page.textContent('#run-order-why'), '(by measured speed)');
    // The speed lines come in the order the layers run.
    await page.waitForSelector('#speed-section:not([hidden])', WAIT);
    assert.deepEqual(await page.locator('#speed-list .speed__gen').allTextContents(), ['charspot-small', 'ppocr-manga']);
    assert.deepEqual(errors, []);
    console.log('run-order: ok');
} finally {
    await browser.close();
}

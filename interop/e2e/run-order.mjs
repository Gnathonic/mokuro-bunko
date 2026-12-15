// Run with node interop/e2e/run-order.mjs. All requests stay in Playwright.
// The admin panel's preset status lists the saved models in the order they run
// (fastest first once measured) while the editor keeps the configured order; a button
// on a moved row acts on that row. The background refresh updates the speeds and the
// run order without touching the editor, and an answer that comes back after an Apply
// never puts the older list back. The queue page says why the order is what it is.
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
const answer = (generations, preset, ids) => ({
    generations,
    catalog: { engines: [], detectors: [], devices: [], patch_budgets: [512], precision_modes: ['auto-accuracy'] },
    processors: [],
    local_processing: true,
    autobench: false,
    preset,
    preset_catalog: catalog,
    layer_rates: { 'g-1': rate('60 pages/min', 'on this computer'), 'g-2': rate('120 pages/min', 'on this computer') },
    run_order: { ids, names: ids.map((id) => generations.find((g) => g.id === id).name), configured_ids: generations.map((g) => g.id), reason: 'measured' },
});

// What the server answers now; tests change it as the server would.
const server = { list: answer(two, 'cpu-pair', ['g-2', 'g-1']), held: null };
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
    await page.route('**/*', async (route) => {
        const request = route.request();
        const path = new URL(request.url()).pathname;
        if (path === '/_admin/api/ocr/generations' && request.method() === 'GET') {
            // The answer as it is when asked; a held one is sent when released.
            const now = server.list;
            if (server.held) await server.held;
            return route.fulfill({ json: now });
        }
        if (path === '/_admin/api/ocr/generations' && request.method() === 'PUT') {
            puts.push(request.postDataJSON());
            return route.fulfill({ json: server.list });
        }
        if (path === '/_admin/api/ocr/generations/preset') {
            const body = request.postDataJSON();
            if (body.dry_run) {
                return route.fulfill({ json: { preview: {
                    preset: body.preset, label: 'Comprehensive', added: [], kept: [], turned_on: [], turned_off: [],
                    downloads: [], primary_change: null, order: ['ppocr-manga', 'charspot-small', 'hayai-nova', 'nar-small'],
                    order_ids: ['g-1', 'g-2', 'g-3', 'g-4'], primary: 'g-1', order_reason: 'waiting',
                    configured_order: ['ppocr-manga', 'charspot-small', 'hayai-nova', 'nar-small'], changes: true,
                } } });
            }
            server.list = answer(four, 'compare', ['g-1', 'g-2', 'g-3', 'g-4']);
            return route.fulfill({ json: server.list });
        }
        if (path.includes('/api/')) {
            if (request.method() === 'POST') posts.push(path);
            if (path === '/_admin/api/ocr/generations/stats') return route.fulfill({ json: { generations: {} } });
            if (path === '/queue/api/status') return route.fulfill({ json: queueStatus });
            return route.fulfill({ json: {} });
        }
        const asset = path.replace('/_admin', '/admin') + (path.includes('.') ? '' : '/index.html');
        const file = fileURLToPath(new URL('../../web' + asset, import.meta.url));
        if (!file.endsWith('.html')) return route.fulfill({ path: file });
        const html = await readFile(file, 'utf8');
        return route.fulfill({ contentType: 'text/html', body: html.replace('<head>', '<head><base href="/"><meta name="mokuro-in-app">') });
    });
    // The editor's rows as drawn, top to bottom (by their name fields).
    const editorNames = () => page.$$eval('.gen[data-idx]', (items) =>
        items.map((item) => item.querySelector('[data-act="name"]').value));
    const statusNames = () => page.locator('.preset-status__name').evaluateAll((items) =>
        items.map((item) => item.firstChild.textContent.trim()));

    await page.goto('http://localhost/_admin/#ocr');
    await page.waitForSelector('.preset-status__list .preset-status__item', { state: 'attached', ...WAIT });
    assert.deepEqual(await statusNames(), ['charspot-small', 'ppocr-manga'], 'status rows in run order');
    assert.match(await page.locator('.preset-status .form-hint').textContent(), /fastest first, by measured speed/);
    assert.match(await page.locator('.preset-status__item').nth(1).textContent(), /writes the main file/);
    // The editor keeps the configured order, in memory and on screen.
    assert.deepEqual(await page.evaluate(() => genRows.map((r) => r.id)), ['g-1', 'g-2']);
    assert.deepEqual(await editorNames(), ['ppocr-manga', 'charspot-small'], 'editor drawn in configured order');
    // Benchmark on the first status row (configured second) benchmarks g-2: a real
    // click, which fails if the button is hidden or disabled.
    await page.locator('.preset-status > summary').click(WAIT);
    const benched = page.waitForRequest((r) => r.method() === 'POST' && r.url().includes('/bench'), WAIT);
    await page.locator('.preset-status__item').first().getByRole('button', { name: 'Benchmark & tune' }).click(WAIT);
    assert.equal(new URL((await benched).url()).pathname, '/_admin/api/ocr/generations/g-2/bench');
    assert.ok(!posts.some((p) => p.includes('/g-1/')), 'nothing posted for g-1: ' + JSON.stringify(posts));

    // The background refresh: a row moved in the editor and a processor's pools
    // edited there both stay; the status follows the new order.
    await page.evaluate(() => { document.getElementById('gen-custom').open = true; });
    await page.locator('[data-act="up"][data-idx="1"]').click(WAIT);
    assert.deepEqual(await editorNames(), ['charspot-small', 'ppocr-manga'], 'moved in the editor');
    await page.evaluate(() => {
        genRows.find((r) => r.id === 'g-1').machinePools.box = { stage_workers: { engine: 3 }, queue_capacity: {}, stage_device: {} };
        document.querySelector('.gen[data-idx="0"]').dataset.drawn = 'before the refresh';
    });
    server.list = answer(two, 'cpu-pair', ['g-1', 'g-2']);
    await page.evaluate(() => presetsRefresh());
    assert.deepEqual(await statusNames(), ['ppocr-manga', 'charspot-small'], 'status follows the new order');
    assert.deepEqual(await editorNames(), ['charspot-small', 'ppocr-manga'], 'the move stays');
    assert.equal(await page.evaluate(() => document.querySelector('.gen[data-idx="0"]').dataset.drawn), 'before the refresh', 'the editor was not drawn again');
    assert.deepEqual(await page.evaluate(() => genRows.find((r) => r.id === 'g-1').machinePools.box), { stage_workers: { engine: 3 }, queue_capacity: {}, stage_device: {} });
    // Saved: the list as edited, in its configured (edited) order.
    await page.evaluate(() => saveGenerations());
    assert.deepEqual(puts.at(-1).generations.map((g) => g.id), ['g-2', 'g-1']);

    // A row removed in the editor and not saved still runs: the status keeps it, with
    // its buttons off until the editor is saved or reverted.
    await page.locator('[data-act="remove"][data-idx="1"]').click(WAIT);
    await page.locator('[data-act="remove-yes"][data-idx="1"]').click(WAIT);
    assert.equal(await page.evaluate(() => genRows.length), 1, 'removed in the editor');
    assert.deepEqual(await statusNames(), ['ppocr-manga', 'charspot-small'], 'the status lists the saved rows');
    assert.ok(await page.locator('.preset-status__item').nth(1).getByRole('button', { name: 'Benchmark & tune' }).isDisabled(),
        'no action on a row the editor no longer has');

    // An answer held across an Apply: the list the Apply saved stays.
    server.list = answer(two, 'cpu-pair', ['g-2', 'g-1']);
    await page.evaluate(() => loadGenerations());
    await page.waitForFunction(() => genRows.length === 2 && genRows[0].id === 'g-1', null, WAIT);
    let release;
    server.held = new Promise((resolve) => { release = resolve; });
    const late = page.waitForResponse((r) => r.url().endsWith('/_admin/api/ocr/generations') && r.request().method() === 'GET', WAIT);
    await page.evaluate(() => { window.lateAnswers = Promise.all([presetsRefresh(), loadGenerations()]); });
    await page.locator('input[name="ocr-preset"][value="compare"]').check({ force: true, ...WAIT });
    await page.locator('[data-preset-act="apply"]').click(WAIT);
    await page.waitForFunction(() => genRows.length === 4, null, WAIT);
    server.held = null;
    release();
    await late;
    await page.evaluate(() => window.lateAnswers);
    assert.equal(await page.evaluate(() => genRows.length), 4, 'the late answer was dropped');
    assert.equal(await page.evaluate(() => presetState.active), 'compare');
    await page.evaluate(() => saveGenerations());
    assert.deepEqual(puts.at(-1).generations.map((g) => g.id), ['g-1', 'g-2', 'g-3', 'g-4']);

    await page.goto('http://localhost/queue/');
    await page.waitForSelector('#run-order:not([hidden])', WAIT);
    assert.deepEqual(await page.locator('#run-order-list .queue-order__item').allTextContents(), ['1charspot-small', '2ppocr-manga']);
    assert.equal(await page.textContent('#run-order-why'), '(fastest first, by measured speed)');
    // The speed lines come in the order the layers run.
    await page.waitForSelector('#speed-section:not([hidden])', WAIT);
    assert.deepEqual(await page.locator('#speed-list .speed__gen').allTextContents(), ['charspot-small', 'ppocr-manga']);
    assert.deepEqual(errors, []);
    console.log('run-order: ok');
} finally {
    await browser.close();
}

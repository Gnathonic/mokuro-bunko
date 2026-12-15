// Run with node interop/e2e/run-order.mjs. All requests stay in Playwright.
// The admin panel's preset status lists the models in the order they run (fastest
// first once measured) while the editor keeps the configured order, and a button on
// a moved row acts on that row; the queue page says why the order is what it is.
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright';

const row = (id, name, engine, detector, primary) => ({
    id, name, engine, detector, effective_detector: detector, primary, enabled: true,
    patch_budget: 512, patch_budget_applies: false, precision: 'auto-accuracy', pools: {},
});
// Configured: ppocr-manga (the primary) first; measured: charspot-small is faster.
const generations = [
    row('g-1', 'ppocr-manga', 'ppocr-manga', 'ppocr-manga', true),
    row('g-2', 'charspot-small', 'charspot-small', 'animetext-blocks', false),
];
const rate = (text, basis) => ({ measured: true, text, rate: text, basis });
const layers = [
    { layer: 'ppocr-manga', engine: 'ppocr-manga', detector: 'ppocr-manga', licences: [], offered: true, memory: [], downloads: [] },
    { layer: 'charspot-small', engine: 'charspot-small', detector: 'animetext-blocks', licences: [], offered: true, memory: [], downloads: [] },
];
const listed = {
    generations,
    catalog: { engines: [], detectors: [], devices: [], patch_budgets: [512], precision_modes: ['auto-accuracy'] },
    processors: [],
    local_processing: true,
    autobench: false,
    preset: 'cpu-pair',
    preset_catalog: {
        presets: [
            { id: 'cpu-pair', label: 'Essential', blurb: 'Two models.', layers, offered: true, why_not: null },
            { id: 'custom', label: 'Custom', blurb: 'Edit them.', layers: [], offered: true, why_not: null },
        ],
        templates: [], memory: {}, volume_note: '', volume_pages: 200,
    },
    layer_rates: { 'g-1': rate('60 pages/min', 'on this computer'), 'g-2': rate('120 pages/min', 'on this computer') },
    run_order: { ids: ['g-2', 'g-1'], names: ['charspot-small', 'ppocr-manga'], configured_ids: ['g-1', 'g-2'], reason: 'measured' },
};
const responses = {
    '/_admin/api/ocr/generations': listed,
    '/_admin/api/ocr/generations/stats': { generations: {} },
    '/queue/api/status': {
        pending_count: 0, machines: [], queue_order: 'generation', run_order: 'measured',
        generations: [{ id: 'g-2', name: 'charspot-small' }, { id: 'g-1', name: 'ppocr-manga' }],
    },
};

const browser = await chromium.launch(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {});
try {
    const page = await browser.newPage();
    const errors = [];
    page.on('pageerror', (error) => errors.push(error.message));
    const posts = [];
    await page.route('**/*', async (route) => {
        const path = new URL(route.request().url()).pathname;
        if (path.includes('/api/')) {
            if (route.request().method() === 'POST') posts.push(path);
            return route.fulfill({ json: responses[path] || {} });
        }
        const asset = path.replace('/_admin', '/admin') + (path.includes('.') ? '' : '/index.html');
        const file = fileURLToPath(new URL('../../web' + asset, import.meta.url));
        if (!file.endsWith('.html')) return route.fulfill({ path: file });
        const html = await readFile(file, 'utf8');
        return route.fulfill({ contentType: 'text/html', body: html.replace('<head>', '<head><base href="/"><meta name="mokuro-in-app">') });
    });

    await page.goto('http://localhost/_admin/#ocr');
    await page.waitForSelector('.preset-status__list .preset-status__item', { state: 'attached' });
    const shown = await page.locator('.preset-status__name').allTextContents();
    assert.deepEqual(shown, ['charspot-small', 'ppocr-manga'], 'status rows in run order');
    assert.match(await page.locator('.preset-status .form-hint').textContent(), /fastest first, by measured speed/);
    // The editor keeps the configured order.
    const editor = await page.evaluate(() => genRows.map((r) => r.id));
    assert.deepEqual(editor, ['g-1', 'g-2'], 'editor rows in configured order');
    // Benchmark on the first status row (configured second) benchmarks g-2.
    const benched = page.waitForRequest((r) => r.method() === 'POST' && r.url().includes('/bench'));
    await page.locator('[data-preset-act="bench"]').first().dispatchEvent('click');
    assert.equal(new URL((await benched).url()).pathname, '/_admin/api/ocr/generations/g-2/bench');
    assert.ok(!posts.some((p) => p.includes('/g-1/')), 'nothing posted for g-1: ' + JSON.stringify(posts));

    await page.goto('http://localhost/queue/');
    await page.waitForSelector('#run-order:not([hidden])');
    assert.deepEqual(await page.locator('#run-order-list .queue-order__item').allTextContents(), ['1charspot-small', '2ppocr-manga']);
    assert.equal(await page.textContent('#run-order-why'), '(fastest first, by measured speed)');
    assert.deepEqual(errors, []);
    console.log('run-order: ok');
} finally {
    await browser.close();
}

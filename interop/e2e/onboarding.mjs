// Run with node interop/e2e/onboarding.mjs. All requests stay in Playwright.
// The fixture exercises the real pages without downloading models or opening a folder.
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright';

const browser = await chromium.launch(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {});
try {
    const page = await browser.newPage();
    const errors = [];
    page.on('pageerror', (error) => errors.push(error.message));
    const options = {
        local: true, in_app: true, simple: { offered: true, passwordless: true },
        ocr: { default_on: true, hardware: { auto_variant: 'cpu' }, choices: [{ id: 'auto' }] },
    };
    const models = ['ppocr-manga', 'charspot-small', 'nar-small', 'hayai-nova', 'paddle-manga'].map((engine, i) => ({
        engine, detector: i === 0 || i === 3 ? 'ppocr-manga' : 'animetext-blocks',
        licences: i === 1 || i === 2 ? ['CC-BY-NC-SA-4.0', 'GPL-3.0'] : i === 4 ? ['GPL-3.0'] : [],
    }));
    const presets = ['cpu-pair', 'compare', 'handwriting', 'custom'].map((id, i) => ({
        id, label: ['Essential', 'Comprehensive', 'Everything', 'Custom'][i],
        offered: true, layers: models.slice(0, [2, 4, 5, 0][i]), total_bytes: 330000000,
    }));
    const responses = {
        '/setup/api/options': options,
        '/setup/api/status': { needs_setup: true },
        '/setup/api/storage': { configured: { backend: 'local' } },
        '/setup/api/ocr': { offered: true, current: 'default', default: 'cpu-pair', presets, machine: { card: false, uses: 'the CPU', pack: {} } },
        '/setup/api/ocr/install': { running: true, install: { parts: [{ id: 'pack', label: 'Test', state: 'running', percent: 20 }] } },
        '/setup/api/complete': { in_app: true },
        '/_admin/api/storage': { backend: 'folder', path: '/books', health: { state: 'online' } },
        '/_admin/api/machine/install': { ready: true, ocr_up: true },
        '/_admin/api/machine/utilization': { cpu_cores_busy: 1.5, gpu_busy_percent: 60 },
        '/_admin/api/ocr/generations/stats': { generations: { a: { volumes_total: 0 } } },
        '/_admin/api/status': { panel: { serve_readers: false, in_app: true } },
        '/queue/api/status': { pending_count: 0, machines: [] },
    };
    let desktop = true;
    const loginWrites = [];
    let offline = false;
    let optionsFailure = null;
    let held = null; // {path, until}: this answer waits for that promise
    await page.route('**/*', async (route) => {
        const path = new URL(route.request().url()).pathname;
        if (held && path === held.path) await held.until;
        // As over a slow connection: whatever a person can click before it is there is a fault.
        if (path === '/setup/setup.js') await new Promise((done) => setTimeout(done, 300));
        if (optionsFailure && path === '/setup/api/options') return route.fulfill(optionsFailure);
        if (offline && path === '/queue/api/status') return route.fulfill({ status: 503, json: {} });
        if (path.endsWith('/autostart') && route.request().method() !== 'GET') {
            const { on } = route.request().postDataJSON();
            loginWrites.push(on);
            return route.fulfill({ json: { on } });
        }
        if (path.includes('/api/')) return route.fulfill({ json: responses[path] || {} });
        const asset = path.replace('/_admin', '/admin') + (path.includes('.') ? '' : '/index.html');
        const file = fileURLToPath(new URL('../../web' + asset, import.meta.url));
        if (!file.endsWith('.html')) return route.fulfill({ path: file });
        const html = await readFile(file, 'utf8');
        return route.fulfill({
            contentType: 'text/html',
            body: html.replace('<head>', '<head><base href="/">' + (desktop ? '<meta name="mokuro-in-app">' : '')),
        });
    });
    async function fits(screen) {
        for (const width of [390, 1024]) {
            await page.setViewportSize({ width, height: 768 });
            assert(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), screen + ' at ' + width);
        }
    }
    responses['/app/api/info'] = { role: 'gui', ocr_build: true, autostart: { on: false, other: true } };
    responses['/app/api/server/new'] = { up: true, open: '/setup' };
    responses['/_admin/api/machine/autostart'] = { available: true, on: true };
    await page.goto('http://localhost/app/index.html');
    await page.waitForSelector('#start-at-login');
    assert.match(await page.innerText('#login-note'), /Another copy/);
    assert.deepEqual(loginWrites, []);
    await fits('Desktop welcome');
    await page.check('#start-at-login');
    await page.click('#start-btn');
    await page.waitForURL('http://localhost/setup');
    await page.waitForSelector('#start-at-login:checked');
    assert.deepEqual(loginWrites, [true]);
    await page.uncheck('#start-at-login');
    await page.waitForSelector('#start-btn:enabled');
    assert.deepEqual(loginWrites, [true, false]);
    await page.waitForSelector('#purpose-simple-card');
    await fits('Welcome');
    await page.click('#start-btn');
    await page.waitForSelector('#where-next');
    assert(await page.isDisabled('#where-next'));
    await fits('Library');
    await page.click('.icon-gdrive');
    await page.click('#where-next');
    await page.click('#connect-back');
    assert(await page.isChecked('[value="gdrive"]'));

    responses['/setup/api/storage'].configured = { backend: 'folder', path: '/books' };
    await page.goto('http://localhost/setup?purpose=host');
    await page.waitForSelector('#step-admin.active');
    await page.fill('#admin-password', 'example-password');
    await page.fill('#admin-password-confirm', 'example-password');
    await page.click('#admin-next');
    await page.waitForSelector('#step-registration.active');
    assert.equal(await page.locator('#readers-link-row').count(), 0);

    // Who may join. Untouched: nobody signs up by themselves. Each choice is sent as
    // chosen, and a mode MOKURO_REGISTRATION_MODE pins shows as pinned.
    const ocrOptions = options.ocr;
    options.ocr = null; // the lite build: the wizard ends without an install
    async function whoMayJoin(choose, pinned, atStart = async () => {}) {
        options.pinned = { registration: pinned };
        await page.goto('http://localhost/setup?purpose=host');
        await atStart();
        await page.waitForSelector('#step-admin.active');
        await page.fill('#admin-password', 'example-password');
        await page.fill('#admin-password-confirm', 'example-password');
        await page.click('#admin-next');
        await page.waitForSelector('#step-registration.active');
        if (choose === 'none') await page.evaluate(() => document.getElementsByName('reg-mode').forEach((r) => { r.checked = false; }));
        else if (choose) await page.click(`#reg-cards label:has([value="${choose}"])`);
        const cards = await page.locator('[name="reg-mode"]').evaluateAll((els) => els.map((e) => [e.value, e.checked, e.disabled]));
        const note = await page.locator('#reg-pinned').evaluate((e) => (e.hidden ? '' : e.textContent));
        assert.match(await page.innerText('#reg-later'), pinned ? /change the variable.*recreate the container/ : /later in Settings/);
        await page.click('#step-registration [data-next]');
        await page.click('#remote-next');
        const sent = page.waitForRequest('**/setup/api/complete');
        await page.click('#proc-finish');
        return { cards, note, sent: (await sent).postDataJSON().registration };
    }
    const modes = ['self', 'invite', 'approval', 'disabled'];
    const cardsWith = (mode, locked) => modes.map((m) => [m, m === mode, locked]);
    assert.deepEqual(await whoMayJoin(), { cards: cardsWith('disabled', false), note: '', sent: { mode: 'disabled' } });
    for (const mode of modes) {
        assert.deepEqual(await whoMayJoin(mode), { cards: cardsWith(mode, false), note: '', sent: { mode } });
        assert.deepEqual(await whoMayJoin(null, mode),
            { cards: cardsWith(mode, true), note: `Set by MOKURO_REGISTRATION_MODE: ${mode}.`, sent: { mode } });
    }
    // Nothing chosen at all is not an answer that opens sign-up.
    assert.deepEqual((await whoMayJoin('none')).sent, { mode: 'disabled' });
    // The options do not come, or only half of them: the wizard waits, and goes on with
    // what the server has settled.
    for (const failure of [{ status: 500, json: {} }, { status: 200, contentType: 'application/json', body: '{"pinned":' }]) {
        optionsFailure = failure;
        const late = await whoMayJoin(null, 'self', async () => {
            await page.waitForSelector('#options-retry:visible');
            assert(await page.isVisible('#options-error'));
            assert(await page.isHidden('#start-btn'));
            assert.equal(await page.locator('.setup-step.active').getAttribute('id'), 'step-welcome');
            await fits('Setup without its options');
            optionsFailure = null;
            await page.click('#options-retry');
        });
        assert.deepEqual(late, { cards: cardsWith('self', true), note: 'Set by MOKURO_REGISTRATION_MODE: self.', sent: { mode: 'self' } });
    }
    delete options.pinned;
    // "Get started" can be pressed once it leads on, not while an answer is still out.
    for (const path of ['/setup/api/options', '/setup/api/storage']) {
        let answer;
        held = { path, until: new Promise((resolve) => { answer = resolve; }) };
        const asked = page.waitForRequest('**' + path);
        await page.goto('http://localhost/setup');
        await asked;
        assert(await page.isVisible('#start-btn:disabled'), path);
        answer();
        held = null;
        await page.click('#start-btn:enabled');
        await page.waitForSelector('#step-where.active');
    }
    options.ocr = ocrOptions;

    await page.goto('http://localhost/setup?purpose=simple');
    await page.waitForSelector('#ocr-presets .choice');
    const selected = () => page.locator('[name="setup-preset"]:checked').inputValue();
    assert.equal(await selected(), 'cpu-pair');
    const visible = () => page.locator('#ocr-presets > label input').evaluateAll((els) => els.map((e) => e.value));
    assert.deepEqual(await visible(), ['cpu-pair', 'compare', 'handwriting', 'custom']);
    const cardText = () => page.innerText('#ocr-presets');
    // The picker compares presets in words and steps. The project's own benchmark
    // figures and test machines never show; the only times are this computer's
    // (`.preset-cost`, admin only).
    const projectFigures = /7,?789|7,?299|7,?543|7,?584|1,847|93\.71|96\.84|97\.37|Ryzen|7950X|9070|JMangaBench|Test hardware|Exact matches|Extra matches|\b56 s\b|RTX [0-9]/;
    const timeUnits = /\d+ (min|s|h)\b|per 200 pages|pages\/min|pages per/;
    const textWithout = (locator, drop) => locator.evaluate((el, drop) => {
        const copy = el.cloneNode(true);
        copy.querySelectorAll(drop).forEach(x => x.remove());
        return copy.textContent;
    }, drop);
    const noFigures = async (locator, what) => {
        const text = await textWithout(locator, '.preset-cost');
        assert.doesNotMatch(text, projectFigures, what);
        assert.doesNotMatch(text, timeUnits, what);
    };
    const words = { 'cpu-pair': ['Quickest', 'Quickest'], compare: ['Long', 'Short'], handwriting: ['Longest', 'Long'] };
    const checkOptions = async options => {
        assert.deepEqual(await options.locator('.preset-heading span').allTextContents(),
            ['Preset', 'Models', 'Best for', 'Time on CPU', 'Time on GPU']);
        assert.deepEqual(await options.locator('.choice__title + .preset-metric .preset-metric__label').allTextContents(),
            ['Models', 'Models', 'Models']);
        const rows = options.locator('.preset-card .choice__body');
        const metrics = await rows.evaluateAll(items => items.map(row =>
            [...row.querySelectorAll('.preset-metric')].map(cell => cell.lastChild.textContent)));
        assert.deepEqual(metrics, [
            ['2', 'A quick start: line reading and precise character placement', ...words['cpu-pair']],
            ['4', 'Adds NAR-small and Hayai: more readings to choose from', ...words.compare],
            ['5', 'Adds Paddle for difficult handwriting: a smaller additional gain', ...words.handwriting],
            [],
        ]);
        // Filled steps match each word; the steps are hidden from screen readers.
        const steps = await options.locator('.preset-card .preset-effort').evaluateAll(els => els.map(e =>
            [e.dataset.step, e.querySelectorAll('i.on').length, e.querySelectorAll('i').length,
                e.querySelector('.preset-effort__steps').getAttribute('aria-hidden')].join('/')));
        assert.deepEqual(steps, ['1/1/5/true', '1/1/5/true', '4/4/5/true', '2/2/5/true', '5/5/5/true', '4/4/5/true']);
        assert.match(await options.innerText(), /If one model misses a word, switch readings in Mokuro Reader/);
        await noFigures(options, 'preset cards');
    };
    assert.match(await page.innerText('#ocr-lede'), /two different OCR models/);
    await checkOptions(page.locator('#ocr-presets'));
    assert.match(await cardText(), /Once this computer has measured every model in a preset, the OCR section of the admin page shows how long a volume takes here/);
    assert.doesNotMatch(await cardText(), /hayai-nova|MB|GB|% covered|s.page|This computer ·/);
    assert(await page.isHidden('#ocr-model-info'));
    assert.equal(await page.innerText('#ocr-info > summary'), 'Compare models and licenses');
    await page.click('#ocr-info summary');
    async function checkComparison(comparison) {
        const first = comparison.locator('table').first();
        assert.equal(await first.locator('caption').textContent(), 'What each preset adds');
        assert.deepEqual(await first.locator('tbody tr td:nth-last-child(-n+2)').allTextContents(),
            [...words['cpu-pair'], ...words.compare, ...words.handwriting]);
        assert.match(await first.innerText(), /NAR-small and Hayai can catch words the first two miss/);
        assert.match(await comparison.innerText(), /What affects results\?/);
        // The methodology fold is gone: nothing folded inside the comparison.
        assert.equal(await comparison.locator('details').count(), 0);
        await noFigures(comparison, 'comparison');
    }
    const comparison = page.locator('#ocr-model-info .ocr-comparison');
    await checkComparison(comparison);
    assert.equal(await comparison.locator('table').last().locator('tbody tr').count(), 5);
    assert.match(await comparison.innerText(), /CC-BY-NC-SA-4.0/);
    assert.doesNotMatch(await comparison.innerText(), /MB|GB/);
    await fits('OCR details');
    await page.click('#ocr-info > summary');
    await page.click('#ocr-downloads > summary');
    assert.match(await page.innerText('#ocr-download-list'), /Downloads about .*MB/);
    await page.click('#ocr-downloads > summary');
    await fits('Quality');
    const ocr = responses['/setup/api/ocr'];
    ocr.machine.card = true;
    await page.reload();
    assert.equal(await selected(), 'cpu-pair');
    assert.deepEqual(await visible(), ['cpu-pair', 'compare', 'handwriting', 'custom']);
    await checkOptions(page.locator('#ocr-presets'));
    presets[0].memory = ['Low memory'];
    await page.reload();
    await selected();
    assert.doesNotMatch(await cardText(), /Recommended/);
    assert.match(await cardText(), /Low memory/);
    presets[0].memory = [];
    for (const p of presets) p.offered = p.id === 'custom';
    ocr.default = 'custom';
    await page.reload();
    assert.equal(await selected(), 'custom');
    for (const p of presets) p.offered = true;
    ocr.default = 'cpu-pair';
    ocr.current = 'compare';
    await page.reload();
    assert.equal(await selected(), 'compare');
    await page.click('label:has([value="handwriting"])');
    const install = page.waitForRequest((r) => r.method() === 'POST' && r.url().endsWith('/setup/api/ocr'));
    await page.click('#ocr-next');
    assert.equal((await install).postDataJSON().preset, 'handwriting');
    await page.waitForSelector('#install-activity');
    await fits('Install');
    responses['/setup/api/ocr/install'] = { ready: true };
    const firstLibrary = responses['/_admin/api/storage'];
    responses['/_admin/api/storage'] = {backend:'folder',engine:'full-sync',health:{state:'syncing'},sync:{done:128,total:null}};
    await page.click('#install-finish');
    await page.waitForSelector('#done-sync:has-text("128 items")');
    assert(await page.isHidden('#done-empty'));
    assert(await page.isVisible('#done-sync-bar'));
    responses['/_admin/api/storage'] = firstLibrary;
    await page.waitForSelector('#done-empty');
    assert.match(await page.textContent('#done-count'), /0 volumes/);
    const open = page.waitForRequest('**/machine/open-library');
    await page.click('#open-library');
    assert.deepEqual((await open).postDataJSON(), {});
    await fits('Done');

    assert.deepEqual(loginWrites, [true, false]);
    responses['/queue/api/config'] = { public_access: false, show_in_nav: false };
    await page.click('#done-queue');
    await page.waitForSelector('body.queue-ready');
    await fits('Local queue');
    assert.equal(await page.innerText('#header-nav'), 'Settings');
    await page.click('#header-nav a[href="_admin"]');
    await page.waitForSelector('#library-activity');
    await fits('Library tab');
    assert.equal(new URL(page.url()).hash, '#overview');
    assert.match(await page.title(), /Settings/);
    await page.goto('http://localhost/_admin?legacy#storage');
    await page.waitForSelector('#overview-tab.active');
    assert.equal(new URL(page.url()).hash, '#overview');
    assert.equal(await page.locator('#menu-picker option').count(), 7);
    responses['/_admin/api/machine'] = {ocr_build:true, can_pair_processor:true, config:{local_processing:true, backend:'cpu'},
        backend:{choices:[{id:'auto',label:'Automatic'},{id:'cpu',label:'CPU'}]}};
    async function changeProvider() {
        assert.equal(await page.locator('#reconnect').count(), 0);
        assert(await page.isHidden('#where-cards'));
        assert.equal(await page.locator('#where-cards input:enabled').count(), 0);
        const active = responses['/_admin/api/storage'];
        const restarting = active.backend !== 'local';
        responses['/_admin/api/storage/change-provider'] = {pending:restarting ? 1 : 0,restarting};
        if (restarting) responses['/_admin/api/storage'] = {...active,connected:false,disconnected:true};
        const change = page.waitForRequest('**/api/storage/change-provider');
        await page.click('#change-provider');
        assert.deepEqual((await change).postDataJSON(), {store_id:active.store_id || null});
        await page.waitForSelector('#where-cards input:enabled', {state:'attached'});
        assert(await page.isDisabled('#where-next'));
        assert(await page.isHidden('#change-provider'));
        if (restarting) assert.match(await page.innerText('#provider-note'), /pending changes/);
    }
    const firstRunRequests = [];
    const edits = [];
    page.on('request', request => {
        if (request.url().includes('/setup/api/')) firstRunRequests.push(request.url());
        if (request.method() !== 'GET' && request.url().includes('/_admin/api/')) edits.push(request);
    });
    responses['/_admin/api/settings'] = { ocr: { poll_interval: 53, queue_order: 'volume' } };
    responses['/_admin/api/ocr/generations'] = {preset: 'cpu-pair', preset_catalog: {presets}, generations: []};
    responses['/_admin/api/ocr/generations/preset'] = {preview: {preset:'compare', changes:true,
        primary_change: {text:'Test file assignment'}}};
    await page.click('#overview-tab [data-go="setup"]');
    await page.waitForURL('**/setup?reconfigure=1');
    await page.waitForSelector('#purpose-processor-card');
    assert.equal(await page.locator('#jump-step, #step-schedule, #step-readers').count(), 0);
    assert(await page.isVisible('#step-welcome'));
    assert(await page.isHidden('.admin-container'));
    await fits('Setup again');
    assert(await page.isChecked('#start-at-login'));
    assert(await page.isChecked('[name="purpose"][value="simple"]'));
    await page.click('#start-btn');
    await page.waitForSelector('#current-location:has-text("/books")');
    assert(await page.isChecked('[name="where"][value="folder"]'));
    await page.click('#where-next');
    await page.waitForSelector('#step-ocr.active');
    assert.equal(await page.inputValue('#ocr-backend'), 'cpu');
    assert(!await page.isChecked('#ocr-elsewhere'));
    await page.click('#ocr-next');
    await page.waitForSelector('#step-review.active');
    assert.match(await page.innerText('#review-description'), /No changes/);
    await page.click('#review-next');
    assert.equal(edits.length, 0);
    await page.click('[data-tab="setup"]');
    await page.click('#start-btn');
    await page.click('#where-next');
    assert(await page.isChecked('#ocr-presets input[value="cpu-pair"]'));
    await page.click('#ocr-presets input[value="compare"]');
    await checkOptions(page.locator('#ocr-presets'));
    assert.doesNotMatch(await cardText(), /editor below|Choose the hardware/);
    await fits('Review OCR');
    await page.click('#ocr-next');
    await page.waitForSelector('#review-confirm');
    assert.deepEqual(edits.at(-1).postDataJSON(), {preset:'compare',dry_run:true});
    await page.click('#review-next');
    assert(await page.isVisible('#review-error'));
    await page.click('#step-review [data-prev]');
    assert(await page.isChecked('#ocr-presets input[value="compare"]'));
    await page.click('#ocr-presets input[value="cpu-pair"]');
    await page.click('#ocr-advanced summary');
    // Local times are promised only while this computer runs OCR.
    assert(await page.isVisible('#ocr-presets .preset-context__note'));
    await page.check('#ocr-elsewhere');
    assert(await page.isHidden('#ocr-presets .preset-context__note'));
    await page.click('#ocr-next');
    await fits('Review changes');
    await page.click('#review-next');
    await page.click('#done-admin');
    await page.waitForSelector('#server-tab.active');
    assert.equal(edits.length, 2);
    assert.deepEqual(edits[1].postDataJSON(), {local_processing:false});
    await page.click('[data-tab="setup"]');
    await page.click('#start-btn');
    await page.click('#where-next');
    await page.click('#ocr-advanced summary');
    await page.selectOption('#ocr-backend', 'auto');
    await page.click('#ocr-next');
    const hardwareChange = page.waitForRequest('**/api/machine/ocr');
    await page.click('#review-next');
    assert.deepEqual((await hardwareChange).postDataJSON(), {backend:'auto'});
    await page.click('#done-admin');
    await page.waitForSelector('#server-tab.active');
    await page.click('[data-tab="setup"]');
    await page.click('#start-btn');
    await changeProvider();
    await page.click('label:has([name="where"][value="gdrive"])');
    assert.match(await page.innerText('#current-location'), /Selected · Google Drive/);
    assert.doesNotMatch(await page.innerText('#current-location'), /books/);
    await page.click('#where-next');
    await page.waitForSelector('#step-connect.active');
    assert.match(await page.innerText('#connect-title'), /Google Drive/);
    assert.equal(edits.length, 4);
    await page.click('#connect-back');
    assert(await page.isChecked('[name="where"][value="gdrive"]'));
    await page.click('label:has([name="where"][value="folder"])');
    await page.click('#where-next');
    await page.waitForSelector('#folder-path');
    assert.equal(await page.inputValue('#folder-path'), '/books');
    await page.click('#connect-back');
    page.once('dialog', dialog => dialog.accept());
    responses['/_admin/api/storage'] = {backend:'folder',path:'/books',health:{state:'online'}};
    await page.click('#review-exit');
    await page.waitForSelector('#overview-tab.active');
    assert.equal(edits.length, 4);
    responses['/_admin/api/machine/processor/test'] = {url:'https://library.example',username:'helper'};
    responses['/_admin/api/machine/processor/setup'] = {url:'https://library.example',username:'helper',start:{running:true}};
    await page.click('[data-tab="setup"]');
    await page.click('#purpose-processor-card');
    await page.click('#start-btn');
    await page.fill('#pa-url','https://library.example');
    await page.fill('#pa-user','helper');
    await page.fill('#pa-password','example-password');
    await page.click('#pa-test');
    await page.waitForSelector('#pa-result:visible');
    await page.click('#pa-finish');
    await page.click('#pa-settings');
    await page.waitForSelector('#overview-tab.active');
    assert.deepEqual(edits.slice(4).map(r => new URL(r.url()).pathname), [
        '/_admin/api/machine/processor/test', '/_admin/api/machine/processor/setup',
    ]);
    const storageRoutes = edits.length;
    const folder = responses['/_admin/api/storage'];
    const builtIn = '/home/test/.local/share/bunko/this-is-a-long-directory-name-to-check-wrapping/library';
    const mega = {backend:'mega', store_id:'test-mega', account:'me@example.com', folder:'mokuro-reader', local_folder:builtIn};
    responses['/_admin/api/storage'] = mega;
    responses['/_admin/api/storage/connect/preview'] = {state:'starting', session:42};
    responses['/_admin/api/storage/connect'] = {state:'ready', session:42, provider:'folder', account:'/new-books', check:{found:true}};
    responses['/_admin/api/storage/connect/apply'] = {state:'connected', session:42, provider:'folder', store_id:'new-id'};
    await page.click('[data-tab="setup"]');
    await page.click('#start-btn');
    await changeProvider();
    await page.click('label:has([name="where"][value="folder"])');
    assert.equal(await page.innerText('#where-next'), 'Choose folder');
    assert((await page.innerText('#where-local-folder')).includes(builtIn));
    await fits('Library source');
    await page.click('#where-next');
    await page.fill('#folder-path','/new-books');
    await page.click('#connect-btn');
    await page.click('#ocr-next');
    assert.match(await page.innerText('#review-list'), /Library · Local folder · \/new-books/);
    assert.equal(edits.length, storageRoutes + 2);
    assert(edits.at(-1).url().endsWith('/storage/connect/preview'));
    assert.equal(edits.at(-1).postDataJSON().path, '/new-books');
    await fits('Switch library');
    const waitForMount = page.waitForResponse(r => r.url().endsWith('/_admin/api/storage'));
    await page.click('#review-next');
    await waitForMount;
    assert(await page.isHidden('#done-admin'));
    responses['/_admin/api/storage'] = {...folder,path:'/new-books',store_id:'new-id'};
    await page.waitForSelector('#done-admin');
    assert.match(await page.innerText('#done-text'), /now using Local folder · \/new-books/);
    assert(edits.at(-1).url().endsWith('/storage/connect/apply'));
    assert.deepEqual(edits.at(-1).postDataJSON(), {session:42});
    await page.click('#done-admin');
    await page.click('[data-tab="setup"]');
    await page.click('#start-btn');
    assert.match(await page.innerText('#current-location'), /new-books/);
    await changeProvider();
    await page.click('label:has([name="where"][value="local"])');
    await page.click('#where-next');
    await page.click('#ocr-next');
    assert.match(await page.innerText('#review-list'), /Library · This computer/);
    responses['/_admin/api/storage'] = {backend:'local', connected:true};
    await page.click('#review-next');
    await page.waitForSelector('#done-admin');
    assert(edits.at(-1).url().endsWith('/storage/local'));
    assert.deepEqual(edits.at(-1).postDataJSON(), {});
    await page.click('#done-admin');
    await page.click('[data-tab="setup"]');
    await page.click('#start-btn');
    await changeProvider();
    await page.click('label:has([name="where"][value="mega"])');
    await page.click('#where-next');
    await page.fill('#mega-email','me@example.com');
    await page.fill('#mega-password','example-password');
    responses['/_admin/api/storage/connect/preview'] = {state:'starting', session:43};
    responses['/_admin/api/storage/connect'] = {state:'ready',session:43,provider:'mega',account:'me@example.com',check:{found:false}};
    await page.click('#connect-btn');
    await page.waitForSelector('#step-check.active');
    assert.equal(await page.innerText('#check-next'), 'Create folder on save');
    await page.click('#check-next');
    await page.click('#ocr-next');
    assert.match(await page.innerText('#review-list'), /Library · MEGA · me@example.com/);
    assert.match(await page.innerText('#review-list'), /Create the library folder when you save/);
    const cancel = page.waitForRequest('**/api/storage/connect/cancel');
    await page.click('#step-review [data-prev]');
    await page.click('#step-ocr [data-prev]');
    await page.click('#check-back');
    await page.click('#connect-back');
    assert.deepEqual((await cancel).postDataJSON(), {session:43});
    await page.click('label:has([name="where"][value="local"])');
    await page.click('#where-next');
    await page.click('#ocr-next');
    assert.match(await page.innerText('#review-description'), /No changes/);
    responses['/_admin/api/storage'] = folder;
    await page.click('#review-next');
    await page.waitForSelector('#overview-tab.active');
    // Start each switch from the same running MEGA library. No live sign-ins.
    let session = 43;
    for (const [kind, label] of Object.entries({gdrive:'Google Drive', onedrive:'OneDrive',
        webdav:'WebDAV', mega:'MEGA', local:'This computer'})) {
        responses['/_admin/api/storage'] = mega;
        await page.click('[data-tab="setup"]');
        await page.click('#start-btn');
        assert(await page.isChecked('[name="where"][value="mega"]'));
        await changeProvider();
        await page.click('label:has([name="where"][value="' + kind + '"])');
        assert((await page.innerText('#current-location')).includes('Selected · ' + label));
        await page.click('#where-next');
        if (kind !== 'local') {
            session++;
            await page.waitForSelector('#step-connect.active');
            if (kind === 'mega') {
                await page.fill('#mega-email','another@example.com');
                await page.fill('#mega-password','example-password');
            } else if (kind === 'webdav') {
                await page.fill('#dav-url','https://dav.example.com');
                await page.fill('#dav-user','another');
                await page.fill('#dav-password','example-password');
            }
            responses['/_admin/api/storage/connect/preview'] = {state:'starting', session};
            responses['/_admin/api/storage/connect'] = {state:'ready', session, provider:kind,
                account:'another@example.com', check:{found:true}};
            responses['/_admin/api/storage/connect/apply'] = {state:'connected',session,provider:kind,store_id:kind};
            const ready = responses['/_admin/api/storage/connect'];
            if (kind === 'gdrive') responses['/_admin/api/storage/connect'] = {
                state:'checking', session, provider:kind, progress:{stage:'listing',entries:720, volumes:143, series:12},
            };
            await page.click('#connect-btn');
            if (kind === 'gdrive') {
                await page.waitForSelector('#connect-live:has-text("720 items checked · 143 volumes found") progress');
                assert.equal(await page.locator('#connect-live progress').getAttribute('value'), null);
                await fits('Checking cloud library');
                responses['/_admin/api/storage/connect'] = ready;
            }
            await page.waitForSelector('#step-check.active');
            assert.equal(edits.at(-1).postDataJSON().provider,kind);
            await page.click('#check-next');
        }
        await page.click('#ocr-next');
        const summary = await page.innerText('#review-list');
        assert(summary.includes('Library · ' + label),summary);
        if (kind !== 'local') assert(summary.includes('another@example.com'));
        responses['/_admin/api/storage'] = {backend:kind,store_id:kind,connected:true};
        if (kind === 'gdrive') Object.assign(responses['/_admin/api/storage'], {
            engine:'full-sync', health:{state:'syncing'}, sync:{done:720,total:null}, adopted:false,
        });
        await page.click('#review-next');
        await page.waitForSelector('#done-admin');
        assert.deepEqual(edits.at(-1).postDataJSON(),kind === 'local' ? {} : {session});
        assert((await page.innerText('#done-text')).includes('now using ' + label));
        if (kind === 'gdrive') {
            await page.waitForSelector('#done-sync:has-text("720 items")');
            assert.equal(await page.locator('#done-sync-bar').getAttribute('value'), null);
            Object.assign(responses['/_admin/api/storage'], {engine:'steady',submissions:{total:12,waiting:5}});
            responses['/queue/api/status'] = {initial_scan:{stage:'checking',done:84,total:143},machines:[]};
            await page.waitForSelector('#done-scan:has-text("84 of 143")');
            assert.equal(await page.locator('#done-sync-bar').getAttribute('value'), '7');
            assert.equal(await page.locator('#done-sync-bar').getAttribute('max'), '12');
            assert(await page.isHidden('#done-empty'));
            await fits('Importing series');
            responses['/queue/api/status'] = {pending_count:4, machines:[{jobs:[{volume:'Volume 1',percent:32}]}]};
            await page.waitForSelector('#done-ocr:has-text("32%")');
            assert(await page.isVisible('#done-sync-bar'));
            Object.assign(responses['/_admin/api/storage'], {adopted:true,health:{state:'online'}});
            await page.waitForSelector('#done-sync:has-text("Library in sync")');
            assert(await page.isHidden('#done-sync-bar'));
            responses['/queue/api/status'] = {pending_count:0, machines:[]};
        }
        responses['/_admin/api/storage'] = folder;
        await page.click('#done-admin');
        await page.waitForSelector('#overview-tab.active');
    }
    assert.deepEqual(firstRunRequests, []);
    delete responses['/_admin/api/ocr/generations'];
    delete responses['/_admin/api/machine'];
    await page.fill('#menu-search', 'gpu');
    assert.equal(await page.locator('.tab:visible').count(), 1);
    await page.press('#menu-search', 'Enter');
    assert(await page.isVisible('#server-tab'));
    await page.setViewportSize({ width: 390, height: 768 });
    assert.equal(await page.locator('[data-tab="sharing"], #sr-serve, #sr-progress').count(), 0);
    assert.equal(await page.locator('.hosted-only:visible').count(), 0);
    await page.selectOption('#menu-picker', 'overview');
    await page.setViewportSize({ width: 1024, height: 768 });
    assert.equal(await page.innerText('#header-nav'), 'OCR queue');
    // Hidden once the library's state has come, which this tab asks for again.
    await page.waitForSelector('#st-account-row', { state: 'hidden' });
    await page.waitForSelector('#st-sync', { state: 'hidden' });
    assert(await page.isHidden('#storage-connect'));
    await page.click('#header-nav a[href="queue"]');
    await page.waitForSelector('body.queue-ready');
    await page.click('#header-nav a[href="_admin"]');
    await page.waitForSelector('#library-activity');
    await page.click('[data-tab="ocr"]');
    await page.waitForSelector('#ocr-activity');
    // Local timings only. A remote-only rate, even a faster one, must not complete a
    // local estimate; a preset with any model not timed here shows no time.
    await page.evaluate((presets) => {
        const rows = ['ppocr-manga', 'charspot-small', 'nar-small', 'hayai-nova', 'paddle-manga'].map((engine, i) =>
            ({ id: String(i), name: engine, engine, detector: i === 0 || i === 3 ? 'ppocr-manga' : 'animetext-blocks', enabled: i < 2 }));
        presets.forEach((p, i) => p.layers = rows.slice(0, [2, 4, 5, 0][i]));
        const rates = Object.fromEntries(rows.map((r, i) =>
            [r.id, i < 4 ? { measured: true, local_pages_per_second: 2, rate: '120 pages/min' }
                : { measured: true, local_pages_per_second: null, pages_per_minute: 6000, rate: '6000 pages/min', basis: 'on attic' }]));
        rows[1].primary = true;
        genRows = rows.map(r => genRowFromServer(r));
        renderGenerations();
        presetsAdopt({preset: 'cpu-pair', generations: rows, layer_rates: rates, preset_catalog: {presets, volume_pages: 200}});
    }, presets);
    const cards = page.locator('#ocr-preset-mount .presets__cards');
    const costs = () => cards.locator('.preset-card').evaluateAll(els => els.map(e =>
        e.querySelector('.preset-cost')?.textContent || ''));
    assert.deepEqual(await costs(), [
        'This computer · About 3 min 20 s per 200 pages · 430 volumes/day',
        'This computer · About 6 min 40 s per 200 pages · 220 volumes/day · 3 min 20 s extra per volume',
        'This computer · not timed yet',
        'This computer · About 3 min 20 s per 200 pages · 430 volumes/day',
    ]);
    // Partly timed: the sentence follows the note on measured speeds.
    const sentence = 'Local estimates appear after this computer has measured every model in the preset.';
    assert.equal(await page.innerText('.preset-timing'),
        '“This computer” uses your measured speeds. Daily totals assume continuous processing, one model at a time. ' + sentence);
    await noFigures(page.locator('.preset-timing'), 'timing line');
    assert.match(await page.innerText('#settings-ocr .settings-section__header'), /saves each result separately/);
    await checkOptions(cards);
    assert.doesNotMatch(await cards.innerText(), /ppocr-manga|attic|6000/);
    assert(await page.isVisible('.presets__cards + .preset-timing'));
    assert.equal(await page.locator('[data-act="primary"]').count(), 0);
    assert(await page.isHidden('.preset-status__list'));
    await page.click('.preset-status summary');
    assert.equal(await page.locator('.preset-status__item').count(), 2);
    await page.evaluate(() => {
        presetsRenderStatus();
        presetsRender();
    });
    assert(await page.isVisible('.preset-status__list'));
    await fits('Model progress');
    await page.click('.preset-status summary');
    await page.click('.preset-details summary');
    assert.equal(await page.innerText('.preset-details > summary'), 'Compare models and licenses');
    assert.match(await page.innerText('.preset-details'), /PP-OCR/);
    assert.doesNotMatch(await page.innerText('#settings-ocr'), /Reference: quality/);
    await checkComparison(page.locator('.preset-details .ocr-comparison'));
    await fits('OCR models');
    // A complete local set: every card is timed here, and nothing asks for a benchmark.
    await page.evaluate(() => {
        presetState.rates['4'] = { measured: true, local_pages_per_second: 0.5, rate: '30 pages/min' };
        presetsRender();
    });
    assert.deepEqual((await costs())[2], 'This computer · About 13 min per 200 pages · 110 volumes/day · 10 min extra per volume');
    // All timed: no sentence.
    assert.equal(await page.innerText('.preset-timing'),
        '“This computer” uses your measured speeds. Daily totals assume continuous processing, one model at a time.');
    await page.click('.preset-details summary');
    await page.click('#gen-custom-summary');
    assert.doesNotMatch(await page.innerText('#settings-ocr'), /\bprimary\b/i);
    const writers = () => page.evaluate(() => genPutRows().filter(row => row.primary).map(row => row.id));
    assert.deepEqual(await writers(), ['1']);
    const enabled = page.locator('#gen-list [data-act="enabled"]');
    await enabled.nth(1).uncheck();
    assert.deepEqual(await writers(), ['0']);
    await enabled.nth(0).uncheck();
    assert.deepEqual(await writers(), []);
    await enabled.nth(1).check();
    await enabled.nth(0).check();
    assert.deepEqual(await writers(), ['1']);
    await page.evaluate(() => {
        presetState.rates = {};
        presetsRender();
    });
    // No local rate: no time on any card, and the line says how to get one.
    assert.deepEqual(await costs(), Array(4).fill('This computer · not timed yet'));
    assert.equal(await page.innerText('.preset-timing'), sentence);
    await noFigures(page.locator('.preset-timing'), 'timing line');
    // Previewing another preset, and Custom active: the same standalone sentence.
    await page.evaluate(() => {
        presetState.selected = 'compare';
        presetState.preview = null;
        presetsRender();
    });
    assert.equal(await page.innerText('.preset-timing'), sentence);
    await page.evaluate(() => {
        presetState.active = presetState.selected = 'custom';
        presetsRender();
    });
    assert.equal(await page.innerText('.preset-timing'), sentence);
    // A server that leaves OCR to processors never times anything here: no placeholder,
    // no promise, only the relative comparison.
    await page.evaluate(() => {
        genLocalProcessing = false;
        presetState.active = presetState.selected = 'cpu-pair';
        presetsRender();
    });
    assert.deepEqual(await costs(), Array(4).fill(''));
    assert.equal(await page.locator('.preset-timing').count(), 0);
    await checkOptions(cards);
    await page.evaluate(() => {
        genLocalProcessing = true;
        presetsRender();
    });
    await page.click('[data-tab="queue"]');
    assert(await page.isHidden('#settings-ocr'));
    assert(await page.isVisible('#settings-ocr-interval'));
    await page.fill('#settings-ocr-interval', '48');
    await page.click('[data-tab="processors"]');
    await page.waitForSelector('#processors-card');
    await fits('Processors');
    await page.click('[data-tab="queue"]');
    assert.equal(await page.inputValue('#settings-ocr-interval'), '48');
    assert(await page.isHidden('#queue-visibility'));
    await page.selectOption('#settings-queue-display', 'detailed');
    const queueChange = page.waitForRequest('**/api/settings/queue');
    await page.click('#settings-queue button');
    assert.deepEqual((await queueChange).postDataJSON(), { display: 'detailed' });
    await fits('Queue settings');
    await page.reload();
    await page.waitForSelector('#settings-ocr-interval');
    await page.click('[data-tab="server"]');
    await page.waitForSelector('#computer-activity .activity-summary');
    assert.match(await page.textContent('#computer-activity'), /GPU 60%/);
    await fits('Computer');
    await page.click('[data-tab="status"]');
    assert(await page.isHidden('#status-host'));
    await fits('Status');
    const conversionRequests = [];
    page.on('request', r => {
        if (r.url().includes('/_admin/api/storage/')) conversionRequests.push(new URL(r.url()).pathname);
    });
    await page.click('[data-tab="setup"]');
    await page.click('label:has([name="purpose"][value="host"])');
    await page.click('#start-btn');
    await page.click('#where-next');
    await page.waitForSelector('#review-next:enabled');
    assert.match(await page.innerText('#review-list'), /Personal → Hosted/);
    assert.equal(await page.locator('#personal-warning, #personal-zip, #personal-confirm').count(), 0);
    assert.deepEqual(conversionRequests, []);
    await fits('Convert library');
    page.once('dialog', dialog => dialog.accept());
    await page.click('#review-exit');
    await page.waitForSelector('#overview-tab.active');
    assert(!edits.some(r => r.url().endsWith('/storage/readers')));
    responses['/_admin/api/status'].panel.has_password = false;
    await page.click('[data-tab="setup"]');
    await page.click('label:has([name="purpose"][value="host"])');
    await page.click('#start-btn');
    await page.click('#where-next');
    await page.fill('#admin-password', 'example-password');
    await page.fill('#admin-password-confirm', 'example-password');
    await page.click('#admin-next');
    await page.waitForSelector('#review-next:enabled');
    assert.deepEqual(conversionRequests, []);
    const conversion = page.waitForRequest('**/api/storage/readers');
    await page.click('#review-next');
    assert.deepEqual((await conversion).postDataJSON(), {serve_readers:true, admin_password:'example-password'});
    assert.deepEqual(conversionRequests, ['/_admin/api/storage/readers']);
    await page.waitForSelector('#done-admin');
    responses['/_admin/api/status'].panel.has_password = true;
    responses['/_admin/api/status'].panel.serve_readers = true;
    responses['/_admin/api/settings'] = {
        registration: { mode: 'invite', allow_anonymous_browse: true, allow_anonymous_download: false },
    };
    responses['/_admin/api/storage'].serve_readers = true;
    responses['/_admin/api/users'] = { users: [{ username: 'Sora', role: 'registered', status: 'pending' }] };
    responses['/_admin/api/invites'] = { invites: [{ code: 'sample', role: 'registered', status: 'valid' }] };
    await page.goto('http://localhost/_admin?hosting');
    await page.waitForSelector('#overview-tab [data-go="users"]');
    assert.equal(await page.locator('#menu-picker option').count(), 15);
    await page.click('#overview-tab [data-go="users"]');
    await page.waitForSelector('#users-body button:has-text("Approve")');
    await fits('Accounts');
    await page.click('#add-user-btn');
    await page.selectOption('#new-role', 'inviter');
    assert.match(await page.innerText('#new-role-guide'), /delete library files/);
    await fits('Add account');
    await page.keyboard.press('Escape');
    assert(await page.isVisible('#add-user-btn:focus'));
    await page.fill('#users-search', 'absent');
    assert.match(await page.innerText('#users-body'), /No matches/);
    await page.fill('#users-search', 'pending');
    assert.match(await page.innerText('#users-body'), /Sora/);
    await page.click('[data-tab="invites"]');
    await page.waitForSelector('#invites-body button:has-text("Copy")');
    await fits('Invitations');
    await page.click('[data-tab="setup"]');
    await page.waitForSelector('#purpose-cards');
    assert(await page.isChecked('[name="purpose"][value="host"]'));
    await page.click('#start-btn');
    await page.click('#where-next');
    // The saved mode is the one selected; changing guest access below sends no mode.
    assert.equal(await page.locator('[name="reg-mode"]:checked').inputValue(), 'invite');
    await page.click('#existing-access summary');
    assert(await page.isChecked('#review-browse'));
    assert(!await page.isChecked('#review-download'));
    await fits('Review access');
    await page.check('#review-download');
    await page.click('#step-registration [data-next]');
    await page.click('#remote-next');
    if (await page.isVisible('#step-ocr')) await page.click('#ocr-next');
    const registration = page.waitForRequest('**/api/settings/registration');
    await page.click('#review-next');
    assert.deepEqual((await registration).postDataJSON(), {allow_anonymous_download:true});
    await page.click('#done-admin');
    await page.waitForSelector('#overview-tab.active');
    await page.click('[data-tab="settings"]');
    await page.waitForSelector('#settings-anon-browse:checked');
    await fits('Settings');
    await page.selectOption('#settings-reg-role', 'editor');
    const saved = page.waitForRequest('**/api/settings/registration');
    await page.click('#settings-access button');
    const access = (await saved).postDataJSON();
    assert.equal(access.allow_anonymous_browse, true);
    assert.equal(access.allow_anonymous_download, false);
    assert.equal(access.default_role, 'editor');
    await page.click('[data-tab="cors"]');
    assert(await page.isHidden('#settings-access'));
    await page.fill('#cors-new-origin', 'https://example.com');
    const cors = page.waitForRequest('**/api/settings/cors');
    await page.click('#settings-cors .btn--primary');
    assert.deepEqual((await cors).postDataJSON().allowed_origins, ['https://example.com']);
    await page.click('[data-tab="catalog"]');
    await page.check('#reader-url-custom');
    await page.click('#settings-catalog .btn--primary');
    assert(await page.locator('#reader-url-custom-input:invalid').count());
    await page.click('[data-tab="queue"]');
    assert(await page.isVisible('#queue-visibility'));
    await page.fill('#settings-ocr-interval', '1.5');
    assert(await page.locator('#settings-ocr-interval:invalid').count());

    responses['/_admin/api/audit'] = { events: [{ id: 1, actor_username: 'Sora', action: 'login' }] };
    responses['/_admin/api/status'].panel.in_app = false;
    responses['/_admin/api/settings/network'] = {editable:true,local:true};
    await page.goto('http://localhost/_admin?web#processors');
    await page.click('#processors-add summary');
    await page.click('#create-processor');
    assert.equal(await page.inputValue('#new-role'), 'processor');
    await page.fill('#new-username', 'fixture-machine');
    await page.fill('#new-password', 'fixture-password');
    const account = page.waitForRequest(r => r.url().endsWith('/api/users') && r.method() === 'POST');
    await page.click('#add-user-modal button[type="submit"]');
    assert.equal((await account).postDataJSON().role, 'processor');
    responses['/_admin/api/settings'].dyndns = {enabled:true,provider:'duckdns',domain:'library.example'};
    for (const tab of ['connectivity', 'audit', 'analytics', 'processors']) {
        await page.click('[data-tab="' + tab + '"]');
        assert.equal(await page.locator('.tab-content.active').count(), 1);
        assert.equal(await page.inputValue('#menu-picker'), tab);
        if (tab === 'connectivity') {
            await page.waitForSelector('#network-change');
            assert.match(await page.innerText('#network-change'), /Allow network/);
            await page.waitForSelector('#dyndns-enabled:checked');
            await page.uncheck('#dyndns-enabled');
            const dns = page.waitForRequest('**/api/settings/dyndns');
            await page.click('button[onclick="saveDynDNSSettings()"]');
            assert.equal((await dns).postDataJSON().enabled, false);
        }
        if (tab === 'audit') await page.waitForSelector('#audit-body td:has-text("Sora")');
        await fits(tab);
    }
    await page.goto('http://localhost/_admin?legacy#settings-cors');
    await page.waitForSelector('#settings-cors');
    await page.evaluate(() => sessionStorage.setItem('mokuro_user', JSON.stringify({ role: 'inviter' })));
    await page.goto('http://localhost/_admin?inviter#settings-ocr');
    await page.waitForSelector('#invites-body button');
    assert(await page.isHidden('.tabs'));
    assert(await page.isHidden('#settings-tab'));
    await fits('Inviter');
    await page.evaluate(() => sessionStorage.removeItem('mokuro_user'));

    responses['/app/api/info'] = { role: 'processor', processor_config_exists: true };
    responses['/app/api/processor/config'] = {
        exists: true, url: 'https://example.com', username: 'processor', max_sessions: 1, archive_memory_mb: 0,
    };
    responses['/app/api/processor/test'] = { url: 'https://example.com', username: 'processor', role: 'processor' };
    await page.goto('http://localhost/app/settings.html');
    await page.waitForSelector('#p-test');
    await fits('Processor');
    await page.fill('#p-pass', 'fixture');
    await page.click('#p-test');
    await page.waitForSelector('#ptest .result');
    await page.fill('#p-user', 'other');
    assert.equal(await page.innerText('#ptest'), '');
    desktop = false;
    responses['/api/nav/config'] = { serve_readers: false, queue_show_in_nav: false };
    responses['/queue/api/config'] = { public_access: true };
    await page.goto('http://localhost/queue');
    await page.waitForSelector('body.queue-ready');
    assert.equal(await page.innerText('#header-nav'), 'Settings');
    responses['/queue/api/status'] = {initial_scan:{stage:'listing'}, machines:[]};
    await page.reload();
    await page.waitForSelector('#queue-message:has-text("Listing the library")');
    assert(await page.isHidden('#pending-ocr-empty'));
    responses['/queue/api/status'] = {initial_scan:{stage:'checking',done:83,total:143}, machines:[]};
    await page.waitForSelector('#queue-message:has-text("83 of 143")');
    responses['/queue/api/status'] = {pending_count:0,machines:[]};
    await page.waitForSelector('#pending-ocr-empty:visible');
    assert(await page.isHidden('#queue-message'));
    offline = true;
    await page.reload();
    await page.waitForSelector('#queue-message:has-text("OCR is not running")');
    assert(await page.isHidden('#pending-ocr-empty'));
    offline = false;
    responses['/api/nav/config'] = { serve_readers: true, registration_enabled: false };
    await page.goto('http://localhost/login');
    await page.waitForSelector('#header-nav a[href="login"]');
    assert(await page.isHidden('#register-link'));
    assert.doesNotMatch(await page.innerText('#header-nav'), /queue|register/i);
    await fits('Sign in');
    responses['/api/nav/config'] = { serve_readers: true, queue_show_in_nav: true, queue_public_access: true, registration_enabled: true };
    await page.reload();
    await page.waitForSelector('#header-nav a[href="queue"]');
    assert(await page.isVisible('#register-link'));
    assert(await page.isVisible('#header-nav a[href="register"]'));

    // The register page shows what the server says when it refuses.
    await page.route((url) => url.pathname.startsWith('/register'), async (route) => {
        const name = new URL(route.request().url()).pathname.split('/')[2] || 'register.html';
        const file = fileURLToPath(new URL('../../web/registration/' + name, import.meta.url));
        if (name !== 'register.html') return route.fulfill({ path: file });
        const html = await readFile(file, 'utf8');
        return route.fulfill({ contentType: 'text/html', body: html.replace('<head>', '<head><base href="/">') });
    });
    await page.route('**/api/register', (route) => route.fulfill({ status: 403, json: { error: 'Finish setting up this server first' } }));
    await page.goto('http://localhost/register');
    await page.fill('#username', 'reader');
    await page.fill('#password', 'example-password');
    await page.fill('#confirm-password', 'example-password');
    await page.click('#submit-btn');
    await page.waitForSelector('#error-message:has-text("Finish setting up this server first")');
    assert.deepEqual(errors, []);
} finally {
    await browser.close();
}

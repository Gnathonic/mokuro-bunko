// Run with node interop/e2e/polls.mjs. All requests stay in Playwright.
// Pages left open for hours: the browser's clock runs fast, the server is slow, gone or
// restarted, the tab hidden. A page has at most one request of a poll out, asks nothing
// while hidden, asks less often after failures, and stops for good when told to.
// WEB_DIR: another copy of web/ (an older one, to see these fail).
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { readFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright';

const web = process.env.WEB_DIR ?? fileURLToPath(new URL('../../web', import.meta.url));
const NEVER = Symbol('never answered');
const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

const browser = await chromium.launch(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {});

/** A page on a clock the test moves. `api(path, request)` gives a reply for
 * `route.fulfill`, a promise of one, or NEVER; nothing: `{}`. */
async function open(url, api) {
    const context = await browser.newContext();
    const page = await context.newPage();
    page.setDefaultTimeout(10_000);
    const calls = [];
    const errors = [];
    page.on('pageerror', (e) => errors.push(e.message));
    page.on('requestfailed', (r) => calls.forEach((c) => { if (c.request === r) c.out = false; }));
    page.on('requestfinished', (r) => calls.forEach((c) => { if (c.request === r) c.out = false; }));
    await page.route('**/*', async (route) => {
        const request = route.request();
        const at = new URL(request.url()).pathname;
        if (at.includes('/api/') || at.startsWith('/control/')) {
            calls.push({ path: at, request, out: true });
            const reply = await api(at, request);
            if (reply === NEVER) return;
            return route.fulfill(reply ?? { json: {} }).catch(() => {});
        }
        const asset = at.replace('/_admin', '/admin').replace('/app/_static', '/_static');
        const file = path.join(web, asset + (at.includes('.') ? '' : '/index.html'));
        // poll.js is not there in an older copy.
        if (!existsSync(file)) return route.fulfill({ status: 404, body: '' });
        if (!file.endsWith('.html')) return route.fulfill({ path: file });
        const html = await readFile(file, 'utf8');
        return route.fulfill({ contentType: 'text/html', body: html.replace('<head>', '<head><base href="/"><meta name="mokuro-in-app">') });
    });
    await page.clock.install({ time: new Date('2026-01-01T00:00:00Z') });
    await page.addInitScript(() => {
        let hidden = false;
        Object.defineProperty(document, 'hidden', { get: () => hidden, configurable: true });
        Object.defineProperty(document, 'visibilityState', { get: () => (hidden ? 'hidden' : 'visible'), configurable: true });
        window.hide = (v) => { hidden = v; document.dispatchEvent(new Event('visibilitychange')); };
    });
    await page.goto('http://localhost' + url);
    return {
        page,
        errors,
        /** `seconds` of the page's time, a step at a time so answers arrive in between. */
        async pass(seconds, step = 1) {
            for (let t = 0; t < seconds; t += step) {
                await page.clock.runFor(step * 1000);
                await pause(8);
            }
        },
        hide: (v) => page.evaluate((h) => window.hide(h), v),
        count: (p) => calls.filter((c) => c.path === p).length,
        out: (p) => calls.filter((c) => c.path === p && c.out).length,
        close: () => context.close(),
    };
}

/** Until `check()` holds, in real time. */
async function until(check, what) {
    for (let i = 0; i < 500; i++) {
        if (await check()) return;
        await pause(20);
    }
    throw new Error('timed out: ' + what);
}

const tests = {
    async 'catalog: one status request at a time, none on the front page or hidden'() {
        const at = '/catalog/api/ocr-status';
        let answer = { json: { active: false } };
        const p = await open('/catalog', (call) => {
            if (call === '/catalog/api/library') return { json: { series: [{ name: 'A', volume_count: 1 }] } };
            if (call === '/catalog/api/series') return { json: { name: 'A', volumes: [{ name: 'V 1' }] } };
            if (call === at) return answer;
            return undefined;
        });
        await until(() => p.page.evaluate(() => currentView === 'root' && series.length === 1), 'the catalog');
        answer = NEVER;
        const root = p.count(at);
        await p.pass(20);
        assert.equal(p.count(at) - root, 0, 'asked for on the front page, which does not show it');
        await p.page.evaluate(() => openSeries('A'));
        await p.pass(60);
        assert.ok(p.count(at) > root, 'never asked for in a series');
        assert.ok(p.out(at) <= 1, `${p.out(at)} requests out at once`);
        answer = { json: { active: false } };
        await p.pass(90);
        const hiddenFrom = p.count(at);
        await p.hide(true);
        await p.pass(60);
        assert.ok(p.count(at) - hiddenFrom <= 1, `${p.count(at) - hiddenFrom} requests while hidden`);
        const shown = p.count(at);
        await p.hide(false);
        await until(() => p.count(at) > shown, 'a request at once when shown again');
        assert.deepEqual(p.errors, []);
        await p.close();
    },

    async 'storage: a poll stopped while its request is out stays stopped'() {
        const p = await open('/_admin/#users', () => undefined);
        await p.page.evaluate(() => {
            window.asked = 0;
            stopStoragePolling();
            loadStorage = () => { window.asked += 1; return new Promise((resolve) => { window.answer = resolve; }); };
            startStoragePolling();
        });
        await p.pass(2);
        assert.equal(await p.page.evaluate(() => window.asked), 1, 'the first poll');
        await p.page.evaluate(() => { stopStoragePolling(); window.answer(); });
        await p.pass(60);
        assert.equal(await p.page.evaluate(() => window.asked), 1, 'polled on after it was stopped');
        await p.close();
    },

    async 'job: slow answers are not asked for twice, and a restart ends it'() {
        const at = '/_admin/api/machine/jobs/j1';
        const line = (from) => ({ id: 'j1', state: 'running', output: from === 0 ? ['line one'] : [], next: 1 });
        let slow = [];
        let gone = false;
        const p = await open('/_admin/#users', (call, request) => {
            if (call === '/_admin/api/machine/jobs') return { json: { id: 'j1', title: 'Job', state: 'running', output: [], next: 0 } };
            if (call !== at) return undefined;
            if (gone) return { status: 404, json: { error: 'no such job' } };
            const from = Number(new URL(request.url()).searchParams.get('from'));
            return new Promise((resolve) => slow.push(() => resolve({ json: line(from) })));
        });
        await p.page.evaluate(() => machineJob('diagnostics'));
        await p.pass(8);
        const waiting = slow.length;
        slow.forEach((answer) => answer());
        slow = [];
        await until(() => p.page.evaluate(() => document.getElementById('machine-job-output').textContent !== ''), 'output');
        await pause(50);
        assert.equal(await p.page.evaluate(() => document.getElementById('machine-job-output').textContent), 'line one', 'a line shown twice');
        assert.equal(waiting, 1, 'requests out at once');
        gone = true;
        await p.pass(2);
        slow.forEach((answer) => answer());
        await p.pass(10);
        const ended = p.count(at);
        assert.match(await p.page.evaluate(() => document.getElementById('machine-job-state').textContent), /can no longer be followed/);
        await p.pass(60);
        assert.equal(p.count(at), ended, 'still asking for a job the server forgot');
        await p.close();
    },

    async 'queue: lanes taken off the page are let go while it is hidden'() {
        const at = '/queue/api/status';
        const p = await open('/queue', (call) => (call === at ? { json: { level: 'detailed', pending_count: 0, machines: [] } } : undefined));
        await until(() => p.page.evaluate(() => document.body.classList.contains('queue-ready')), 'the queue');
        // Every node a repaint looks at reads `isConnected` or is painted: count the
        // distinct ones left when the page is shown again.
        await p.page.evaluate(() => {
            window.seen = new Set();
            const own = Object.getOwnPropertyDescriptor(Node.prototype, 'isConnected');
            Object.defineProperty(Node.prototype, 'isConnected', { get() { window.seen.add(this); return own.get.call(this); } });
        });
        await p.hide(true);
        let n = 0;
        await p.page.unroute('**/*');
        await p.page.route('**/*', (route) => {
            if (!route.request().url().endsWith(at)) return route.fulfill({ json: {} });
            n += 1;
            const job = { id: 'j' + n, volume: 'V ' + n, series: 'A', state: 'reading', pages_done: 1, pages_total: 9, eta_at: null };
            return route.fulfill({ json: { level: 'detailed', pending_count: 0, machines: n % 2 ? [{ name: 'm' + n, slots: 2, jobs: [job] }] : [] } });
        });
        for (let i = 0; n < 60 && i < 400; i++) { await p.page.clock.runFor(30_000); await pause(8); }
        assert.ok(n >= 60, 'the hidden page went on rendering');
        await p.page.evaluate(() => { window.seen.clear(); Object.defineProperty(document, 'hidden', { get: () => false, configurable: true }); });
        await p.page.clock.runFor(300);
        const kept = await p.page.evaluate(() => [...window.seen].length);
        assert.ok(kept <= 4, `${kept} lanes kept after ${n} renders`);
        assert.deepEqual(p.errors, []);
        await p.close();
    },

    async 'app: the dashboard, log and install pages ask one at a time'() {
        const at = '/control/status';
        const p = await open('/app/dashboard.html', (call) => (call === at ? NEVER : call === '/control/events' ? { status: 503 } : undefined));
        await p.pass(5);
        assert.ok(p.count(at) >= 1, 'the fallback poll');
        await p.pass(20);
        // The page's own first read is not the poll's.
        assert.ok(p.out(at) <= 2, `${p.out(at)} requests out at once`);
        assert.deepEqual(p.errors, []);
        await p.close();
        for (const page of ['settings', 'setup-ocr', 'setup-processor', 'index']) {
            const q = await open('/app/' + page + '.html', () => undefined);
            assert.equal(await q.page.evaluate(() => typeof window.mokuroPoll), 'function', page);
            await q.close();
        }
    },

    async 'helper: backs off, stops, and one round follows another'() {
        const p = await open('/_admin/#users', () => undefined);
        const got = await p.page.evaluate(() => {
            window.at = [];
            window.ok = false;
            window.poll = mokuroPoll(() => { window.at.push(Date.now()); return Promise.resolve(window.ok); }, { every: 1000, maxEvery: 8000 });
            return typeof window.poll.stop;
        });
        assert.equal(got, 'function');
        await p.pass(40);
        const gaps = await p.page.evaluate(() => window.at.slice(1).map((t, i) => Math.round((t - window.at[i]) / 1000)));
        assert.deepEqual(gaps.slice(0, 5), [2, 4, 8, 8, 8]);
        await p.page.evaluate(() => { window.ok = true; });
        await p.pass(12);
        await p.page.evaluate(() => { window.at.length = 0; });
        await p.pass(5);
        assert.ok((await p.page.evaluate(() => window.at.length)) >= 4, 'back to its pace once answered');
        // A round that never ends is given up after its timeout, not joined by others.
        await p.page.evaluate(() => {
            window.poll.stop();
            window.at.length = 0;
            window.aborted = 0;
            window.poll = mokuroPoll((signal) => new Promise((_, reject) => {
                window.at.push(Date.now());
                signal.addEventListener('abort', () => { window.aborted += 1; reject(signal.reason); });
            }), { every: 1000, timeout: 5000 });
        });
        await p.pass(5);
        assert.deepEqual(await p.page.evaluate(() => [window.at.length, window.aborted]), [1, 0]);
        await p.pass(2);
        assert.equal(await p.page.evaluate(() => window.aborted), 1);
        await p.page.evaluate(() => { window.poll.stop(); window.at.length = 0; });
        await p.pass(120, 5);
        assert.equal(await p.page.evaluate(() => window.at.length), 0, 'ran after stop()');
        await p.close();
    },
};

// Each has its own context: they run side by side.
const failed = [];
await Promise.all(Object.entries(tests).map(async ([name, run]) => {
    try {
        await run();
        console.log('ok   ' + name);
    } catch (e) {
        failed.push(name);
        console.log('FAIL ' + name + '\n     ' + (e.message || e).split('\n').slice(0, 6).join('\n     '));
    }
}));
await browser.close();
if (failed.length) process.exitCode = 1;
else console.log('polls: ok');

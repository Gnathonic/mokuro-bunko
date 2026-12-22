// Run with node interop/e2e/polls.mjs. Pages left open: their status polls keep at most
// one request out, ask nothing while hidden, ask less often after failures, and paint
// nothing once stopped. The pages come from a server of this script on a loopback port
// of its own, which can hold back an answer's headers or its body. The browser's clock
// stands still except where a test moves it, and no step waits a fixed time.
// WEB_DIR: another copy of web/ (an older one, to see these fail).
import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright';

const web = process.env.WEB_DIR ?? fileURLToPath(new URL('../../web', import.meta.url));
const T0 = Date.UTC(2026, 0, 1);
const TYPES = { '.html': 'text/html', '.js': 'text/javascript', '.css': 'text/css', '.svg': 'image/svg+xml' };

/** Until `check()` holds. A limit in real time, so a page that never gets there fails. */
async function until(check, what, limit = 10_000) {
    const end = Date.now() + limit;
    for (;;) {
        if (await check()) return;
        if (Date.now() > end) throw new Error('never happened: ' + what);
        await new Promise((resolve) => setImmediate(resolve));
    }
}

/** One request the page made. A test answers it now, or keeps it and answers later. */
class Call {
    constructor(req, res) {
        Object.assign(this, { path: new URL(req.url, 'http://localhost').pathname, req, res, open: true, held: null });
        res.on('close', () => { this.open = false; });
    }
    /** Answered, or given up by the page. */
    closed(limit) { return until(() => !this.open, `the page ends its request for ${this.path}`, limit); }
    json(value, status = 200) {
        if (!this.res.headersSent) this.res.writeHead(status, { 'Content-Type': 'application/json' });
        this.held = null;
        this.res.end(JSON.stringify(value));
    }
    hold() { this.held = 'head'; }
    /** Headers and the start of a body, and no end. */
    holdBody() {
        this.res.writeHead(200, { 'Content-Type': 'application/json' });
        this.res.write('{');
        this.held = 'body';
    }
    /** Headers and the start of a body, then the connection ends. */
    breakOff() {
        this.res.writeHead(200, { 'Content-Type': 'application/json' });
        // Once they are sent: a browser asks again by itself when nothing came at all.
        this.res.write('{', () => this.res.socket.end());
    }
}

const browser = await chromium.launch(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {});

/**
 * The page's clock at T0, standing still. It runs from install() until pauseAt(), which
 * refuses a time already past: hence the hour between them. `gap`: ms lost there.
 */
async function standStill(page, gap = 0) {
    await page.clock.install({ time: T0 - 3_600_000 });
    if (gap) await page.clock.fastForward(gap);
    await page.clock.pauseAt(T0);
}

/** What browsers without abort reasons, or without AbortController, do not have. */
const OLDER = {
    'no abort reasons': () => {
        delete AbortSignal.prototype.throwIfAborted;
        delete AbortSignal.prototype.reason;
        const abort = AbortController.prototype.abort;
        AbortController.prototype.abort = function () { abort.call(this); };
    },
    'no AbortController': () => {
        delete window.AbortController;
        const real = window.fetch;
        window.fetch = (url, options) => real(url, { ...options, signal: undefined }); // not known there
    },
};

/**
 * `url` on a page whose clock the test moves; `api(call)` answers what is not a file.
 * `before` runs in the page ahead of its scripts.
 */
async function open(url, api, before) {
    const calls = [];
    const events = new Set();
    const server = http.createServer((req, res) => {
        const at = new URL(req.url, 'http://localhost').pathname;
        const asset = at.replace(/^\/_admin/, '/admin').replace(/^\/app\/settings\/.*/, '/app/settings.html');
        const file = path.join(web, asset + (path.extname(asset) ? '' : '/index.html'));
        const wanted = req.headers['sec-fetch-dest'];
        if (wanted !== 'empty') {
            if (!existsSync(file)) return res.writeHead(404).end();
            let body = readFileSync(file);
            if (file.endsWith('.html')) body = String(body).replace('<head>', '<head><base href="/"><meta name="mokuro-in-app">');
            return res.writeHead(200, { 'Content-Type': TYPES[path.extname(file)] ?? 'application/octet-stream' }).end(body);
        }
        if ((req.headers.accept ?? '').includes('event-stream')) {
            res.writeHead(200, { 'Content-Type': 'text/event-stream' });
            res.write(':\n\n');
            events.add(res);
            return res.on('close', () => events.delete(res));
        }
        const call = new Call(req, res);
        calls.push(call);
        if (!api(call)) call.json({});
        return undefined;
    });
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
    const context = await browser.newContext();
    const page = await context.newPage();
    page.setDefaultTimeout(10_000);
    const errors = [];
    page.on('pageerror', (e) => errors.push(e.message));
    await standStill(page);
    if (before) await page.addInitScript(before);
    await page.addInitScript(() => {
        let hidden = false;
        Object.defineProperty(document, 'hidden', { get: () => hidden, configurable: true });
        Object.defineProperty(document, 'visibilityState', { get: () => (hidden ? 'hidden' : 'visible'), configurable: true });
        window.setHidden = (v) => { hidden = v; };
        // What the page has asked for and read, for `idle` below.
        const net = window.net = { asked: 0, heads: 0, reads: 0, read: 0, when: [] };
        const real = window.fetch;
        window.fetch = (...a) => { net.asked += 1; net.when.push([String(a[0]), Date.now()]); return real(...a).finally(() => { net.heads += 1; }); };
        for (const kind of ['json', 'text']) {
            const read = Response.prototype[kind];
            Response.prototype[kind] = function () { net.reads += 1; return read.call(this).finally(() => { net.read += 1; }); };
        }
    });
    const p = {
        page,
        errors,
        /** The page has read every answer but those held back. */
        idle: () => until(async () => {
            const net = await page.evaluate(() => window.net);
            const held = (kind) => calls.filter((c) => c.open && c.held === kind).length;
            return net.asked === calls.length && net.asked - net.heads === held('head') && net.reads - net.read === held('body');
        }, 'the page read its answers (more requests out than a browser sends at once?)'),
        /** `seconds` of the page's time, a step at a time. */
        async pass(seconds, step = 1) {
            for (let t = 0; t < seconds; t += step) {
                await page.clock.runFor(step * 1000);
                await p.idle();
            }
        },
        /** Move on until `done()`, at most `seconds`. */
        async passUntil(done, what, seconds, step = 1) {
            for (let t = 0; !done(); t += step) {
                assert.ok(t < seconds, `not within ${seconds} s of the page's time: ${what}`);
                await p.pass(step, step);
            }
        },
        /** The page's time of each request for `at`, in seconds. */
        when: (at) => page.evaluate((a) => window.net.when.filter(([u]) => ('/' + u.split('?')[0]).endsWith(a)).map(([, t]) => t / 1000), at),
        async hide(hidden) {
            await page.evaluate((h) => { window.setHidden(h); document.dispatchEvent(new Event('visibilitychange')); }, hidden);
            await p.idle();
        },
        calls: (at) => calls.filter((c) => c.path === at),
        count: (at) => p.calls(at).length,
        out: (at) => p.calls(at).filter((c) => c.open).length,
        last: (at) => p.calls(at).at(-1),
        event: (name, value) => events.forEach((res) => res.write(`event: ${name}\ndata: ${JSON.stringify(value)}\n\n`)),
        /** End the event streams. */
        drop: () => events.forEach((res) => res.destroy()),
        listening: () => until(() => events.size > 0, 'the page listens for events'),
        text: (id) => page.evaluate((i) => document.getElementById(i).textContent, id),
        async close() {
            await context.close();
            server.closeAllConnections();
            await new Promise((resolve) => server.close(resolve));
        },
    };
    await page.goto(`http://127.0.0.1:${server.address().port}${url}`);
    await p.idle();
    return p;
}

const catalog = (status) => (call) => {
    if (call.path === '/catalog/api/library') return call.json({ series: [{ name: 'A', volume_count: 1 }] }), true;
    if (call.path === '/catalog/api/series') return call.json({ name: 'A', volumes: [{ name: 'V 1' }] }), true;
    if (call.path === '/catalog/api/ocr-status') return status(call), true;
    return false;
};

const tests = {
    async 'catalog: its front page neither asks for the OCR status nor waits for it'() {
        const at = '/catalog/api/ocr-status';
        const p = await open('/catalog', catalog((call) => call.hold()));
        await p.page.waitForSelector('.volume-card[data-series]');
        await p.pass(20);
        assert.equal(p.count(at), 0);
        await p.close();
    },

    async 'catalog: a series asks at once, one at a time, and not while hidden'() {
        const at = '/catalog/api/ocr-status';
        for (const url of ['/catalog', '/catalog#A']) {
            let answer = (call) => call.hold();
            const p = await open(url, catalog((call) => answer(call)));
            if (url === '/catalog') await p.page.click('.volume-card[data-series="A"]');
            await p.page.waitForSelector('.volume-card[data-volume]');
            await p.idle();
            assert.equal(p.count(at), 1, 'one request on opening a series');
            await p.pass(60);
            assert.equal(p.count(at), 1, 'asked again before the answer');
            answer = (call) => call.json({ active: false });
            p.last(at).json({ active: false });
            await p.idle();
            await p.pass(10);
            assert.equal(p.count(at), 6);
            await p.hide(true);
            await p.pass(60);
            assert.equal(p.count(at), 6, 'asked while hidden');
            await p.hide(false);
            assert.equal(p.count(at), 7, 'asked at once when shown again');
            assert.deepEqual(p.errors, []);
            await p.close();
        }
    },

    async 'admin: a tab has one read of its status out, and leaving it ends that'() {
        for (const [tab, at] of [
            ['overview', '/_admin/api/storage'],
            ['status', '/_admin/api/status'],
            ['server', '/_admin/api/machine/utilization'],
            ['processors', '/_admin/api/processors'],
        ]) {
            let holding = false;
            const p = await open('/_admin#users', (call) => {
                if (holding && call.path === at) return call.hold(), true;
                return false;
            });
            await p.page.evaluate(() => openTab('users'));
            await p.pass(1);
            holding = true;
            const before = p.count(at);
            const toasts = () => p.page.evaluate(() => document.querySelectorAll('.toast').length);
            await p.page.evaluate((t) => openTab(t), tab);
            await p.pass(60);
            assert.equal(p.count(at), before + 1, `${tab}: asked again before the answer`);
            const first = p.last(at);
            const shown = await toasts();
            await p.page.evaluate(() => openTab('users'));
            await first.closed();
            await p.pass(60);
            assert.equal(p.count(at), before + 1, `${tab}: polled on after it was left`);
            assert.equal(await toasts(), shown, `${tab}: leaving it was shown as an error`);
            await p.close();
        }
    },

    async 'catalog: a series opened again does not show the progress of the last visit'() {
        const at = '/catalog/api/ocr-status';
        let answer = (call) => call.json({ active: true, series: 'A', volume: 'V 1', percent: 60 });
        const p = await open('/catalog', catalog((call) => answer(call)));
        const badge = () => p.page.evaluate(() => document.querySelector('.volume-card__badge--progress')?.textContent ?? '');
        await p.page.click('.volume-card[data-series="A"]');
        await p.page.waitForSelector('.volume-card[data-volume]');
        await p.pass(1);
        assert.match(await badge(), /60%/);
        await p.page.goBack();
        await p.page.waitForSelector('.volume-card[data-series]');
        await p.pass(60);
        answer = (call) => call.hold();
        await p.page.click('.volume-card[data-series="A"]');
        await p.page.waitForSelector('.volume-card[data-volume]');
        assert.equal(await badge(), '');
        await p.close();
    },

    async 'admin storage and app log: back at their pace after a long outage'() {
        let down = false;
        const answer = (call, value) => (down ? call.json({ error: 'down' }, 503) : call.json(value));
        const p = await open('/_admin#overview', (call) => call.path === '/_admin/api/storage' && (answer(call, { backend: 'local' }), true));
        const q = await open('/app/settings/logs', (call) => {
            if (call.path === '/app/api/info') return call.json({ role: 'processor', nav: [] }), true;
            if (call.path === '/app/api/logs') return call.json({ dirs: [], files: [{ id: 'a', role: 'r', name: 'A', size: 1 }] }), true;
            return call.path === '/app/api/logs/tail' && (answer(call, { text: 'log' }), true);
        });
        await q.page.check('#log-follow');
        await Promise.all([p.pass(5), q.pass(5)]);
        down = true;
        await Promise.all([p.pass(300, 5), q.pass(300, 5)]);
        down = false;
        await Promise.all([p.pass(10), q.pass(10)]);
        for (const [page, at] of [[p, '/_admin/api/storage'], [q, '/app/api/logs/tail']]) {
            const times = await page.when(at);
            assert.ok(times.length > 20, `${at}: ${times.length} reads`);
            const longest = Math.max(...times.slice(1).map((t, i) => t - times[i]));
            // At most 10 s, from an answer that comes within the 5 s step its read went out in.
            assert.ok(longest <= 15, `${at}: waited ${longest} s`);
        }
        assert.equal(await q.text('log-text'), 'log');
        await p.close();
        await q.close();
    },

    async 'admin: a job is followed while the tab is hidden'() {
        const at = '/_admin/api/machine/jobs/j1';
        const p = await open('/_admin#users', (call) => {
            if (call.path === '/_admin/api/machine/jobs') return call.json({ id: 'j1', title: 'Job', state: 'running', output: [], next: 0 }), true;
            if (call.path !== at) return false;
            const from = Number(new URL(call.req.url, 'http://localhost').searchParams.get('from'));
            return call.json({ id: 'j1', state: 'running', output: ['line ' + from], next: from + 1 }), true;
        });
        await p.page.evaluate(() => machineJob('diagnostics'));
        await p.hide(true);
        await p.pass(5);
        assert.equal(await p.text('machine-job-output'), 'line 0\nline 1\nline 2\nline 3\nline 4');
        await p.close();
    },

    async 'queue: lanes taken off the page are let go while it is hidden'() {
        const at = '/queue/api/status';
        let n = 0;
        const p = await open('/queue', (call) => {
            if (call.path !== at) return false;
            n += 1;
            const job = { id: 'j' + n, volume: 'V ' + n, series: 'A', state: 'running', percent: 1, pages_done: 1, total_pages: 9 };
            return call.json({ level: 'detailed', pending_count: 0, machines: [{ name: 'm' + n, slots: 1, jobs: [job] }] }), true;
        });
        await until(() => p.page.evaluate(() => document.body.classList.contains('queue-ready')), 'the queue');
        // The lanes a repaint goes through, whether to paint them or to drop them.
        await p.page.evaluate(() => {
            const seen = window.seen = new Set();
            const own = Object.getOwnPropertyDescriptor(Node.prototype, 'isConnected');
            const note = (node) => { if (node._t0) seen.add(node); };
            Object.defineProperty(Node.prototype, 'isConnected', { get() { note(this); return own.get.call(this); } });
            Object.defineProperty(Element.prototype, '_job', { get() { note(this); return this.job$; }, set(v) { this.job$ = v; } });
        });
        await p.hide(true);
        const enough = n + 30;
        await p.passUntil(() => n >= enough, '30 more renders', 1800, 30);
        await p.page.evaluate(() => { window.setHidden(false); window.seen.clear(); });
        await p.page.clock.runFor(250);
        const [gone, here] = await p.page.evaluate(() => {
            const lanes = [...window.seen];
            return [lanes.filter((l) => !document.contains(l)).length, lanes.filter((l) => document.contains(l)).length];
        });
        assert.equal(gone, 0, `lanes kept after ${n} renders`);
        assert.equal(here, 1, 'the lane on the page is painted');
        assert.deepEqual(p.errors, []);
        await p.close();
    },

    async 'dashboard: a stopped or broken read never paints over the live status'() {
        const at = '/control/status';
        const live = { role: 'server', state: 'working', version: '1' };
        let answer = (call) => call.hold();
        const p = await open('/app/dashboard.html', (call) => (call.path === at ? (answer(call), true) : false));
        await p.pass(20);
        assert.equal(p.count(at), 1, 'one read out');
        // Its headers come, then the live status, then nothing more.
        for (const hold of ['head', 'body']) {
            if (hold === 'body') p.last(at).res.writeHead(200, { 'Content-Type': 'application/json' }).write('{');
            if (hold === 'body') p.last(at).held = 'body';
            await p.idle();
            const read = p.last(at);
            await p.listening();
            p.event('status', live);
            await read.closed();
            await p.idle();
            assert.equal(await p.text('dash-state'), 'Working', hold);
            assert.equal(await p.text('dash-live'), 'live', hold);
            assert.equal(await p.page.locator('#dash-error').isHidden(), true, hold);
            const asked = p.count(at);
            await p.pass(20);
            assert.equal(p.count(at), asked, 'polls beside the live status');
            if (hold === 'body') break;
            // The stream breaks: the page polls again.
            p.drop();
            await until(async () => (await p.text('dash-live')) !== 'live', 'the page sees the stream break');
            await p.pass(2);
            assert.equal(p.count(at), asked + 1);
        }
        await p.close();

        // An answer that breaks off is a failure, not an empty status, and asked for less often.
        answer = (call) => call.json(live);
        const q = await open('/app/dashboard.html', (call) => (call.path === at ? (answer(call), true) : false));
        await q.pass(1);
        assert.equal(await q.text('dash-state'), 'Working');
        answer = (call) => call.breakOff();
        const n = q.count(at);
        await q.passUntil(() => q.count(at) === n + 3, 'three more reads', 20);
        // Each wait counts from the answer, which came within the step the read began in.
        const times = await q.when(at);
        for (const [i, wait] of [2, 4, 8].entries()) {
            const gap = times[n + i] - times[n + i - 1];
            assert.ok(gap >= wait && gap <= wait + 1, `waited ${gap} s, not ${wait}`);
        }
        assert.equal(await q.text('dash-state'), 'Working');
        assert.match(await q.text('dash-error'), /broke off/);
        // One that never comes is not "the app is not running".
        answer = (call) => call.hold();
        await q.passUntil(() => q.out(at) === 1, 'a read that is held', 20);
        const read = q.last(at);
        await q.passUntil(() => !read.open, 'the read is given up', 130, 10);
        await q.idle();
        assert.match(await q.text('dash-error'), /no answer/);
        await q.close();
    },

    async 'dashboard: polls until the first live status, and not after it'() {
        const at = '/control/status';
        const p = await open('/app/dashboard.html', (call) => call.path === at && (call.json({ role: 'server', state: 'idle' }), true));
        await p.listening();
        await p.page.clock.runFor(10);
        await p.idle();
        assert.equal(p.count(at), 1, 'one read on opening');
        await p.pass(7);
        assert.equal(p.count(at), 4, 'every two seconds without a live status');
        p.event('status', { role: 'server', state: 'working' });
        await until(async () => (await p.text('dash-live')) === 'live', 'the live status');
        await p.pass(20);
        assert.equal(p.count(at), 4, 'polls beside the live status');
        await p.close();
    },

    async 'older browsers: reads paint, a stop is silent, a timeout says so, and the next answer paints'() {
        const at = '/control/status';
        for (const [name, before] of Object.entries(OLDER)) {
            let answer = (call) => call.json({ role: 'server', state: 'working' });
            const p = await open('/app/dashboard.html', (call) => (call.path === at ? (answer(call), true) : false), before);
            const error = () => p.text('dash-error');
            await p.pass(1);
            assert.deepEqual([await p.text('dash-state'), await error()], ['Working', ''], name);
            // Stopped by the live status while the body is on its way.
            answer = (call) => call.holdBody();
            await p.passUntil(() => p.out(at) === 1, 'a read that is held', 5);
            const read = p.last(at);
            await p.listening();
            p.event('status', { role: 'server', state: 'paused' });
            await until(async () => (await p.text('dash-live')) === 'live', 'the live status');
            if (name === 'no AbortController') read.res.end('"role":"server","state":"error"}');
            await read.closed();
            read.held = null;
            await p.idle();
            assert.deepEqual([await p.text('dash-state'), await error()], ['Paused', ''], name);
            // Polls again once the stream breaks; the answer never comes.
            answer = (call) => call.hold();
            p.drop();
            await until(async () => (await p.text('dash-live')) !== 'live', 'the page sees the stream break');
            await p.passUntil(() => p.out(at) === 1, 'a read that is held', 5);
            const late = p.last(at);
            await p.pass(130, 10);
            // Without AbortController the request itself cannot be ended.
            if (name === 'no AbortController') { late.json({ role: 'server', state: 'error' }); await p.idle(); }
            await late.closed();
            assert.match(await error(), /no answer/, name);
            assert.equal(await p.text('dash-state'), 'Paused', name);
            answer = (call) => call.json({ role: 'server', state: 'working' });
            for (const held of p.calls(at)) if (held.open) held.json({ role: 'server', state: 'working' });
            await p.pass(12);
            assert.deepEqual([await p.text('dash-state'), await error()], ['Working', ''], name);
            assert.deepEqual(p.errors, [], name);
            await p.close();
        }
        // Given up, then overtaken: neither a stop nor a newer read shows the old timeout.
        for (const [name, before] of Object.entries(OLDER)) {
            const at = '/control/status';
            let answer = (call) => call.hold();
            const p = await open('/app/dashboard.html', (call) => (call.path === at ? (answer(call), true) : false), before);
            await p.listening();
            await p.passUntil(() => p.out(at) === 1, 'a read that is held', 5);
            const held = p.last(at);
            await p.pass(121, 11);
            p.event('status', { role: 'server', state: 'working' });
            await until(async () => (await p.text('dash-live')) === 'live', 'the live status');
            held.json({ role: 'server', state: 'error' });
            await held.closed();
            await p.pass(60, 10);
            assert.deepEqual([await p.text('dash-state'), await p.text('dash-error')], ['Working', ''], name);
            await p.close();

            const tail = '/app/api/logs/tail';
            const id = (call) => new URL(call.req.url, 'http://localhost').searchParams.get('id');
            answer = (call) => (id(call) === 'a' ? call.hold() : call.json({ text: 'log ' + id(call) }));
            const q = await open('/app/settings/logs', (call) => {
                if (call.path === '/app/api/info') return call.json({ role: 'processor', nav: [] }), true;
                if (call.path === '/app/api/logs') return call.json({ dirs: [], files: [{ id: 'a', role: 'r', name: 'A', size: 1 }, { id: 'b', role: 'r', name: 'B', size: 1 }] }), true;
                return call.path === tail ? (answer(call), true) : false;
            }, before);
            await q.passUntil(() => q.out(tail) === 1, 'a read of A that is held', 5);
            const a = q.last(tail);
            await q.pass(121, 11);
            await q.page.selectOption('#log-file', 'b');
            await q.pass(1);
            assert.equal(await q.text('log-text'), 'log b', name);
            a.json({ text: 'log a' });
            await a.closed();
            await q.pass(60, 10);
            assert.equal(await q.text('log-text'), 'log b', name);
            assert.deepEqual(q.errors, [], name);
            await q.close();
        }
        // The answer for log A comes while its read is still out, after B was picked.
        for (const late of [(call) => call.json({ error: 'late' }, 500), (call) => call.json({ text: 'late' })]) {
            const tail = '/app/api/logs/tail';
            const id = (call) => new URL(call.req.url, 'http://localhost').searchParams.get('id');
            const p = await open('/app/settings/logs', (call) => {
                if (call.path === '/app/api/info') return call.json({ role: 'processor', nav: [] }), true;
                if (call.path === '/app/api/logs') return call.json({ dirs: [], files: ['a', 'b'].map((f) => ({ id: f, role: 'r', name: f, size: 1 })) }), true;
                if (call.path !== tail) return false;
                return id(call) === 'a' ? call.hold() : call.json({ text: 'log b' }), true;
            }, OLDER['no AbortController']);
            await p.passUntil(() => p.out(tail) === 1, 'a read of A that is held', 5);
            const old = p.last(tail);
            await p.page.selectOption('#log-file', 'b');
            await p.pass(1);
            assert.equal(await p.text('log-text'), 'log b');
            assert.ok(old.open, 'the read of A is still out');
            late(old);
            await old.closed();
            await p.idle();
            assert.equal(await p.text('log-text'), 'log b');
            assert.deepEqual(p.errors, []);
            await p.close();
        }
        // The admin panel has a reader of its own.
        const storage = '/_admin/api/storage';
        for (const [name, before] of Object.entries(OLDER)) {
            let answer = (call) => call.json({ backend: 'local', provider: 'local' });
            const p = await open('/_admin#overview', (call) => (call.path === storage ? (answer(call), true) : false), before);
            await p.page.evaluate(() => { window.said = []; showToast = (text) => window.said.push(text); });
            const said = () => p.page.evaluate(() => window.said.filter((t) => t.startsWith('Storage')));
            await p.pass(1);
            assert.equal(await p.text('st-provider'), 'This computer', name);
            answer = (call) => call.holdBody();
            await p.passUntil(() => p.out(storage) === 1, 'a read that is held', 12);
            const read = p.last(storage);
            await p.page.evaluate(() => openTab('status'));
            if (name === 'no AbortController') { read.held = null; read.res.end('}'); }
            await read.closed();
            await p.pass(1);
            assert.deepEqual(await said(), [], name);
            // Back on the tab: no answer in time, then one.
            answer = (call) => call.hold();
            await p.page.evaluate(() => { document.getElementById('st-provider').textContent = '-'; openTab('overview'); });
            await p.pass(1);
            const late = p.last(storage);
            await p.pass(120, 10);
            if (name === 'no AbortController') { late.json({ backend: 'folder' }); await p.idle(); }
            await late.closed();
            assert.deepEqual(await said(), ['Storage: no answer from the server'], name);
            assert.equal(await p.text('st-provider'), '-', name);
            answer = (call) => call.json({ backend: 'local', provider: 'local' });
            await p.pass(20);
            assert.equal(await p.text('st-provider'), 'This computer', name);
            await p.close();
        }
    },

    async 'app log: one read at a time, and only the newest wish paints'() {
        const at = '/app/api/logs/tail';
        const list = '/app/api/logs';
        const files = [{ id: 'a', role: 'r', name: 'A', size: 1 }, { id: 'b', role: 'r', name: 'B', size: 1 }];
        const id = (call) => new URL(call.req.url, 'http://localhost').searchParams.get('id');
        const good = (call) => call.json({ text: 'log ' + id(call) });
        let answer = good;
        let answerList = (call) => call.json({ dirs: [], files });
        let out = [];
        let most = 0;
        const start = () => {
            most = 0;
            return open('/app/settings/logs', (call) => {
                if (call.path === '/app/api/info') return call.json({ role: 'processor', nav: [] }), true;
                if (call.path === list) return answerList(call), true;
                if (call.path !== at) return false;
                out = out.filter((c) => c.open).concat(call);
                most = Math.max(most, out.length);
                return answer(call), true;
            });
        };
        const text = (p) => p.text('log-text');
        const pick = (p, log) => p.page.selectOption('#log-file', log);

        // Follow off ends the read that is out.
        let p = await start();
        await p.pass(1);
        assert.equal(await text(p), 'log a');
        await p.pass(10);
        assert.equal(p.count(at), 1, 'read again without Follow');
        for (const hold of ['hold', 'holdBody']) {
            answer = (call) => call[hold]();
            const before = p.count(at);
            await p.page.check('#log-follow');
            await p.pass(30);
            assert.equal(p.count(at), before + 1, hold);
            const read = p.last(at);
            await p.page.uncheck('#log-follow');
            await read.closed();
            await p.pass(10);
            assert.equal(await text(p), 'log a', hold);
            assert.equal(p.count(at), before + 1, hold);
        }

        // Another log is read at once, and the older read is ended.
        answer = (call) => (id(call) === 'a' ? call.hold() : good(call));
        await p.page.check('#log-follow');
        await p.passUntil(() => p.out(at) === 1, 'a read of A that is held', 10);
        const heldA = p.last(at);
        await pick(p, 'b');
        await heldA.closed(); // given up: until the server sees that, it counts as held
        const before = p.count(at);
        await p.pass(0.01, 0.01);
        assert.equal(await text(p), 'log b');
        await p.pass(130, 10); // past the old read's limit too
        assert.equal(await text(p), 'log b');
        assert.ok(p.count(at) >= before + 13, 'B is followed');
        // A, B, A: the first read of A is as old as B's.
        answer = (call) => call.hold();
        await pick(p, 'a');
        await p.pass(0.01, 0.01);
        const first = p.last(at);
        await pick(p, 'b');
        await first.closed();
        await p.pass(0.01, 0.01);
        const second = p.last(at);
        answer = (call) => call.json({ text: 'log a, new' });
        await pick(p, 'a');
        await second.closed();
        await p.pass(0.01, 0.01);
        await p.idle();
        assert.equal(await text(p), 'log a, new');
        await p.page.uncheck('#log-follow');
        // A refresh that is overtaken shows neither its list nor its error.
        answer = good;
        answerList = (call) => call.hold();
        await p.page.click('#log-refresh');
        await p.pass(0.01, 0.01);
        const refresh = p.last(list);
        await pick(p, 'b');
        refresh.json({ error: 'late' }, 500);
        await p.pass(1);
        await refresh.closed();
        await p.idle();
        assert.equal(await text(p), 'log b');
        assert.equal(most, 1, 'reads out at once');
        assert.deepEqual(p.errors, []);
        await p.close();

        // The first read is still out: Follow does not start a second one beside it.
        answerList = (call) => call.json({ dirs: [], files });
        answer = (call) => call.hold();
        p = await start();
        await p.pass(1);
        await p.page.check('#log-follow');
        await p.pass(5);
        assert.equal(p.count(at), 1, 'a read beside the first');
        const old = p.last(at);
        answer = good;
        await p.page.uncheck('#log-follow');
        old.json({ text: 'late' });
        await old.closed();
        await p.pass(10);
        // Read afresh, once: nothing was shown yet.
        assert.equal(await text(p), 'log a');
        assert.equal(p.count(at), 2);
        assert.equal(most, 1, 'reads out at once');
        await p.close();
    },

    async 'this script: a lost moment, a request left open and a count that stands still'() {
        const context = await browser.newContext();
        await standStill(await context.newPage(), 60_000);
        await context.close();
        const p = await open('/_admin#users', (call) => call.path === '/held' && (call.hold(), true));
        await p.page.evaluate(() => { fetch('/held').catch(() => {}); });
        await until(() => p.count('/held') === 1, 'the request');
        await assert.rejects(p.last('/held').closed(50), /never happened: the page ends its request/);
        await assert.rejects(p.passUntil(() => false, 'more renders', 3), /not within 3 s .*more renders/);
        await p.close();
    },

    async 'helper: waits longer after failures, gives a read up, and stays stopped'() {
        const p = await open('/_admin#users', () => false);
        await p.page.evaluate(() => {
            window.at = [];
            window.ok = false;
            window.poll = mokuroPoll(() => { window.at.push(Date.now()); return Promise.resolve(window.ok); }, { every: 1000, maxEvery: 8000 });
        });
        await p.pass(23);
        assert.deepEqual(await p.page.evaluate(() => window.at.slice(1).map((t, i) => (t - window.at[i]) / 1000)), [2, 4, 8, 8]);
        await p.page.evaluate(() => { window.ok = true; });
        await p.pass(8);
        await p.page.evaluate(() => { window.at.length = 0; });
        await p.pass(5);
        assert.equal(await p.page.evaluate(() => window.at.length), 5, 'back to its pace once answered');
        await p.page.evaluate(() => {
            window.poll.stop();
            window.at.length = 0;
            window.why = [];
            window.poll = mokuroPoll((signal) => new Promise((_, reject) => {
                window.at.push(Date.now());
                signal.addEventListener('abort', () => { window.why.push(signal.why.name); reject(signal.why); });
            }), { every: 1000, timeout: 5000 });
        });
        await p.pass(5);
        await p.page.evaluate(() => { window.poll.now(); });
        assert.deepEqual(await p.page.evaluate(() => [window.at.length, window.why]), [1, []]);
        await p.pass(1);
        assert.deepEqual(await p.page.evaluate(() => window.why), ['Error']);
        await p.pass(2);
        await p.page.evaluate(() => { window.poll.stop(); window.at.length = 0; });
        await p.pass(120, 5);
        assert.deepEqual(await p.page.evaluate(() => [window.at.length, window.why]), [0, ['Error', 'AbortError']]);
        await p.close();
    },
};

// Each has its own server and context: they run side by side.
const failed = [];
await Promise.all(Object.entries(tests).map(async ([name, run]) => {
    try {
        await run();
        console.log('ok   ' + name);
    } catch (e) {
        failed.push(name);
        console.log('FAIL ' + name + '\n     ' + (e.stack || String(e)).split('\n').slice(0, 9).join('\n     '));
    }
}));
await browser.close();
if (failed.length) process.exitCode = 1;
else console.log('polls: ok');
process.exit();

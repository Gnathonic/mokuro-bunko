// Run with node interop/e2e/sign-out.mjs. All requests stay in Playwright, but one: the
// sign-out of a person who leaves the page goes to a server here, which sees it cut off.
// Signing out on each page that offers it: the tab forgets its token first, and a
// session the server could not end is said before the next page loads.
// WEB_DIR: another copy of web/ (an older one, to see these fail).
import assert from 'node:assert/strict';
import { once } from 'node:events';
import { readFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import path from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright';

const web = process.env.WEB_DIR ?? fileURLToPath(new URL('../../web', import.meta.url));
const NOT_ENDED = /signed out in this tab/i;
const FOLDERS = { '': 'home', _home: 'home', _admin: 'admin', register: 'registration' };
const PAGES = ['', 'login', 'register', 'account', 'catalog', 'queue', '_admin'];
const REVOKED = { status: 200, json: { revoked: true } };
const DISK_FULL = { status: 507, json: { error: "the server's disk is full or cannot be written" } };

const responses = {
    '/api/nav/config': { catalog_enabled: true, queue_show_in_nav: true, queue_public_access: true, registration_enabled: true },
    '/login/api/me': { authenticated: true, username: 'alice', role: 'admin', permissions: {} },
};

const browser = await chromium.launch(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {});

/**
 * Signs out on `at`; the server answers with `answer` (null: not at all). What was said, and what was sent.
 * `clicks: 2`: a double press, and the answer takes half a second.
 * `leave`: called before the answer, with a function that opens the catalog.
 * `slow`: the answer takes this many ms, and all API calls without a token get a 401.
 * `signedIn`: 'click' or 'wait': a sign-in that was under way brings a new token before
 * the answer, and the person presses again or not.
 */
async function signOut(at, answer, { inApp = false, clicks = 1, origin = 'http://localhost', leave, slow, signedIn } = {}) {
    const context = await browser.newContext();
    const page = await context.newPage();
    page.setDefaultTimeout(15_000);
    const said = [];
    const sent = [];
    page.on('dialog', async (dialog) => {
        said.push([dialog.type(), dialog.message(), new URL(page.url()).pathname]);
        await dialog.accept();
    });
    await page.route('**/*', async (route) => {
        const request = route.request();
        const where = new URL(request.url()).pathname;
        if (where === '/login/api/token') {
            // null: the page has moved on already.
            const stored = await page.evaluate(() => sessionStorage.length).catch(() => null);
            sent.push([request.method(), request.headers().authorization, stored]);
            if (signedIn && sent.length === 1) {
                await page.evaluate(() => sessionStorage.setItem('mokuro_token', 'a-new-token'));
                if (signedIn === 'click') await page.getByRole('button', { name: 'Sign out' }).click({ noWaitAfter: true });
            }
            if (clicks > 1 || signedIn) await sleep(500);
            if (slow) await sleep(slow);
            if (typeof answer === 'function') return answer(route);
            return answer ? route.fulfill(answer) : route.abort();
        }
        if (slow && where.includes('/api/') && !where.startsWith('/api/') && !request.headers().authorization) {
            return route.fulfill({ status: 401, json: { error: 'Authentication required' } });
        }
        if (where.includes('/api/')) return route.fulfill({ json: responses[where] ?? {} });
        const [folder, ...rest] = where.slice(1).split('/');
        const file = path.join(web, FOLDERS[folder] ?? folder, ...(rest.length ? rest : [folder === 'register' ? 'register.html' : 'index.html']));
        if (!file.endsWith('.html')) return route.fulfill({ path: file });
        const html = await readFile(file, 'utf8');
        return route.fulfill({
            contentType: 'text/html',
            body: html.replace('<head>', '<head><base href="/">' + (inApp ? '<meta name="mokuro-in-app">' : '')),
        });
    });
    // Signed in before the page loads.
    await page.goto(origin + '/_static/shared.css');
    await page.evaluate(() => {
        sessionStorage.setItem('mokuro_token', 'the-token');
        sessionStorage.setItem('mokuro_user', JSON.stringify({ username: 'alice', role: 'admin' }));
    });
    await page.goto(origin + '/' + at);
    if (inApp) {
        await page.evaluate(() => window.mokuroAuth.signOut());
    } else {
        const button = page.getByRole('button', { name: 'Sign out' });
        await button.waitFor();
        const next = page.waitForEvent('framenavigated');
        await button.click({ clickCount: clicks });
        if (leave) await leave(() => Promise.all([next, page.getByRole('link', { name: 'Catalog' }).click()]));
        await next;
        assert.equal(new URL(page.url()).pathname, leave ? '/catalog' : '/', 'the next page');
    }
    const left = await page.evaluate(() => sessionStorage.getItem('mokuro_token'));
    await context.close();
    return { said, sent, left };
}

const failed = [];
async function test(name, run) {
    try {
        await run();
        console.log('ok   ' + name);
    } catch (e) {
        failed.push(name);
        console.log('FAIL ' + name + '\n     ' + (e.stack || String(e)).split('\n').slice(0, 9).join('\n     '));
    }
}

for (const at of PAGES) {
    await test(`/${at}: a session that could not be ended is said before the next page`, async () => {
        const { said, sent } = await signOut(at, DISK_FULL);
        assert.deepEqual(sent, [['DELETE', 'Bearer the-token', 0]], 'the tab forgets its token first');
        assert.equal(said.length, 1);
        const [type, message, where] = said[0];
        assert.deepEqual([type, where], ['alert', '/' + at]);
        assert.match(message, NOT_ENDED);
    });
    await test(`/${at}: a session that ended needs no word`, async () => {
        assert.deepEqual((await signOut(at, REVOKED)).said, []);
    });
}
for (const [what, answer, words] of [
    ['a session already gone', { status: 200, json: { revoked: false } }, 0],
    ['a token that did not arrive', { status: 400, json: { error: 'No bearer token' } }, 1],
    ['a refusal by something in front of the server', { status: 401, body: 'Sign in' }, 1],
    ['a page of something in front of the server', { status: 200, contentType: 'text/html', body: 'Sign in' }, 1],
    ['a server error', { status: 500, json: { error: 'Internal server error' } }, 1],
    ['a server that is away', { status: 502, body: 'Bad gateway' }, 1],
    ['no answer', null, 1],
]) {
    await test(`${what}: ${words ? 'said' : 'not said'}`, async () => {
        assert.equal((await signOut('', answer)).said.length, words);
    });
}
for (const [what, answer, words] of [['ended', REVOKED, 0], ['not ended', DISK_FULL, 1]]) {
    await test(`a double press, session ${what}: ${words ? 'said once' : 'not said'}`, async () => {
        const { said, sent } = await signOut('account', answer, { clicks: 2 });
        assert.deepEqual([said.length, sent.length], [words, 1]);
    });
}
for (const signedIn of ['click', 'wait']) {
    for (const [what, answer, words] of [['ended', REVOKED, 0], ['not ended', DISK_FULL, 1]]) {
        await test(`a new token during the sign-out (${signedIn}), sessions ${what}: both revoked, none left`, async () => {
            const { said, sent, left } = await signOut('account', answer, { signedIn });
            assert.deepEqual(sent.map((s) => s[1]), ['Bearer the-token', 'Bearer a-new-token']);
            assert.deepEqual([said.length, left], [words, null]);
        });
    }
}
const waits = []; // these take seconds, and run together
for (const [at, slow] of [['queue', 2800], ['_admin#server', 7000]]) {
    waits.push(test(`/${at}: a poll does not hide a late word`, async () => {
        const { said } = await signOut(at, DISK_FULL, { slow });
        assert.deepEqual(said.map((s) => s[2]), ['/' + at.split('#')[0]]);
    }));
}
for (const [what, options] of [['', {}], [', a new token and a second press', { signedIn: 'click' }]]) {
    waits.push(test(`a server that never answers${what}: said within the limit`, async () => {
        const started = Date.now();
        const { said, left } = await signOut('account', () => {}, options);
        assert.deepEqual([said.length, left], [1, null]);
        assert.ok(Date.now() - started < 13_000, 'took too long');
    }));
}
waits.push(test('a sign-in after a sign-out stays', async () => {
    const context = await browser.newContext();
    const page = await context.newPage();
    await page.route('**/*', (route) => {
        const { pathname } = new URL(route.request().url());
        if (pathname === '/_static/nav.js') return route.fulfill({ path: path.join(web, pathname) });
        if (pathname !== '/login/api/token') return route.fulfill({ contentType: 'text/html', body: '<script src="/_static/nav.js"></script>' });
        return route.fulfill(route.request().method() === 'DELETE' ? REVOKED : { json: { token: 'on-purpose', user: {} } });
    });
    await page.goto('http://localhost/');
    const kept = await page.evaluate(async () => {
        sessionStorage.setItem('mokuro_token', 'the-token');
        await window.mokuroAuth.signOut();
        await window.mokuroAuth.signIn('alice', 'password123');
        await new Promise((resolve) => setTimeout(resolve, 11_000)); // past the limit of the sign-out
        return sessionStorage.getItem('mokuro_token');
    });
    await context.close();
    assert.equal(kept, 'on-purpose');
}));
await Promise.all(waits);
await test('a redirect: said', async () => {
    const server = createServer((request, response) => {
        if (request.method === 'DELETE') response.writeHead(303, { Location: '/login' }).end();
        else response.writeHead(200, { 'Content-Type': 'application/json' }).end('{}');
    }).listen(0, '127.0.0.1').unref();
    await once(server, 'listening');
    const { said } = await signOut('', (route) => route.continue(), { origin: `http://127.0.0.1:${server.address().port}` });
    assert.equal(said.length, 1);
});
await test('a sign-out goes on when the person leaves the page', async () => {
    const { promise: asked, resolve } = Promise.withResolvers();
    const server = createServer((_, response) => resolve(response)).listen(0, '127.0.0.1').unref();
    await once(server, 'listening');
    const { said } = await signOut('account', (route) => route.continue(), {
        origin: `http://127.0.0.1:${server.address().port}`,
        leave: async (openCatalog) => {
            const cut = once(await asked, 'close').then(() => true);
            await openCatalog();
            assert.equal(await Promise.race([cut, sleep(500, false)]), false, 'cut off');
        },
    });
    assert.deepEqual(said, []);
});
await test('the desktop app: nothing is sent or said', async () => {
    assert.deepEqual(await signOut('', DISK_FULL, { inApp: true }), { said: [], sent: [], left: 'the-token' });
});

await browser.close();
if (failed.length) process.exitCode = 1;
else console.log('sign-out: ok');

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
 */
async function signOut(at, answer, { inApp = false, clicks = 1, origin = 'http://localhost', leave } = {}) {
    const context = await browser.newContext();
    const page = await context.newPage();
    page.setDefaultTimeout(10_000);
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
            if (typeof answer === 'function') return answer(route);
            if (clicks > 1) await sleep(500);
            return answer ? route.fulfill(answer) : route.abort();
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
    await context.close();
    return { said, sent };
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
    ['no bearer token', { status: 400, json: { error: 'No bearer token' } }, 0],
    ['an unknown session', { status: 401, json: {} }, 0],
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
    assert.deepEqual(await signOut('', DISK_FULL, { inApp: true }), { said: [], sent: [] });
});

await browser.close();
if (failed.length) process.exitCode = 1;
else console.log('sign-out: ok');

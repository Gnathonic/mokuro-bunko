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
const SIGNED_IN = { status: 200, json: { token: 'a-new-token', user: { username: 'bob', role: 'admin' } } };
const DISK_FULL = { status: 507, json: { error: "the server's disk is full or cannot be written" } };

const responses = {
    '/api/nav/config': { catalog_enabled: true, queue_show_in_nav: true, queue_public_access: true, registration_enabled: true },
    '/login/api/me': { authenticated: true, username: 'alice', role: 'admin', permissions: {} },
};

const browser = await chromium.launch(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {});

/** Named moments of one case. What waits for one that never comes (in a broken page) goes on after `most` ms. */
function moments() {
    const known = {};
    const of = (name) => (known[name] ??= Promise.withResolvers());
    return {
        reached: (name) => of(name).resolve(),
        after: (name, most = 8000) => Promise.race([of(name).promise, sleep(most, null, { ref: false })]),
    };
}

/**
 * Signs out on `at`; the server answers with `answer` (null: not at all; a function: gets the route).
 * What was said, and what was sent.
 * The cases wait for one another, not for a time. The moments: 'pressed' (the first press), 'done' (all
 * of `steps`), 'dialog', 'next page' (asked for), 'account' (the page's own sign-in found one), 'token'
 * (a sign-in has its answer), 'gone' (no Sign out any more), 'second' (its token is being revoked), '401' (a call without a token), 'typed' (the step).
 * `clicks: 2`: a double press.
 * `steps`: 'out' presses Sign out, 'in' sends the sign-in form, which gets `form` as its answer,
 * 'gone' waits until the page offers no Sign out any more. In parts: 'empty' finds nothing in the form,
 * 'type' fills it once the first sign-in has got its token, 'send' finds that still there and sends it.
 * `answerAt`, `tokenAt`, `closeAt`, `nextAt`: when the sign-out and the sign-in get their answer, when the
 * dialog is closed and when the next page comes.
 * `signIn`: a sign-in is under way before the press. `password`: that of a password change.
 * `auto`: the page's own sign-in finds an account only after the press.
 * `closed`: calls without a token get a 401. `hold`: the queue's config comes only after the press.
 * `away`: after the press nothing about the header is answered either.
 * `to`: the page this ends on (null: no other one, as on the sign-in page). `leave`: called before the answer, with a function
 * that opens the catalog.
 */
async function signOut(at, answer, {
    inApp = false, clicks = 1, origin = 'http://localhost', leave, steps = ['out'], form = SIGNED_IN, to = leave ? '/catalog' : at.startsWith('login') ? null : '/',
    answerAt, tokenAt = 'pressed', closeAt, nextAt, signIn, password, auto, closed, hold, away,
} = {}) {
    const context = await browser.newContext();
    const page = await context.newPage();
    page.setDefaultTimeout(40_000);
    const { reached, after } = moments();
    const said = [];
    const sent = [];
    let asked = 0; // for a token
    let pressed = 0;
    let waited = 0; // from the press to the first dialog
    page.on('dialog', async (dialog) => {
        waited ||= Date.now() - pressed;
        said.push([dialog.type(), dialog.message(), new URL(page.url()).pathname]);
        reached('dialog');
        if (closeAt) await after(closeAt);
        await dialog.accept();
    });
    await page.route('**/*', async (route) => {
        const request = route.request();
        const where = new URL(request.url()).pathname;
        if (where === '/login/api/token') {
            if (request.method() === 'POST') {
                asked += 1;
                await after(tokenAt);
                if (steps.includes('in')) await sleep(300); // checking a password takes a while
                await route.fulfill(form).catch(() => {}); // the page can be gone
                return reached('token');
            }
            const one = [request.method(), request.headers().authorization];
            sent.push(one);
            if (sent.length > 1) reached('second');
            else if (answerAt) await after(answerAt);
            // null: the page has moved on already.
            else one.push(await page.evaluate(() => sessionStorage.length).catch(() => null));
            if (typeof answer === 'function') return answer(route);
            return answer ? route.fulfill(answer) : route.abort();
        }
        if (hold && where === '/queue/api/config') await after('pressed');
        if (auto && where === '/login/api/local') {
            await after('pressed');
            await route.fulfill({ json: { username: 'alice' } });
            return reached('account');
        }
        if (closed && where.includes('/api/') && !where.startsWith('/api/') && !request.headers().authorization) {
            await route.fulfill({ status: 401, json: { error: 'Authentication required' } });
            return pressed && reached('401');
        }
        if (away && pressed && where === '/api/nav/config') return;
        if (where === '/api/account/password') await after('pressed');
        if (where.includes('/api/')) return route.fulfill({ json: responses[where] ?? {} });
        const [folder, ...rest] = where.slice(1).split('/');
        const file = path.join(web, FOLDERS[folder] ?? folder, ...(rest.length ? rest : [folder === 'register' ? 'register.html' : 'index.html']));
        if (!file.endsWith('.html')) return route.fulfill({ path: file });
        if (pressed) {
            reached('next page');
            // And a moment for what the old page does with it.
            if (nextAt) await after(nextAt, 1500).then(() => sleep(200));
        }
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
        const next = to && page.waitForEvent('framenavigated');
        if (password) {
            for (const id of ['current', 'new', 'confirm']) await page.fill(`#${id}-password`, 'password123');
            await page.click('#password-btn', { noWaitAfter: true });
        }
        if (signIn) await page.evaluate(() => { window.mokuroAuth.signIn('alice', 'password123').catch(() => {}); });
        const fields = () => Promise.all(['#username', '#password'].map((id) => page.inputValue(id)));
        for (const step of steps) {
            if (step === 'out') {
                pressed ||= Date.now();
                await button.click({ clickCount: clicks, noWaitAfter: true });
                reached('pressed');
            } else if (step === 'gone') {
                await button.waitFor({ state: 'detached' });
            } else if (step === 'empty') {
                assert.deepEqual(await fields(), ['', '']);
            } else {
                if (step === 'type') await after('second'); // after the sign-in under way
                if (step !== 'send') {
                    await page.fill('#username', 'bob');
                    await page.fill('#password', 'password123');
                }
                if (step === 'type') reached('typed');
                else {
                    assert.deepEqual(await fields(), ['bob', 'password123']);
                    await page.click('#submit-btn', { noWaitAfter: true });
                }
            }
        }
        reached('done');
        if (leave) await leave(() => Promise.all([next, page.getByRole('link', { name: 'Catalog' }).click()]));
        if (to) await next;
        else {
            await button.waitFor({ state: 'detached' });
            reached('gone');
            await page.locator('#submit-btn:enabled', { hasText: 'Sign In' }).waitFor();
            // A moment for a broken page to go on.
            await sleep(300);
        }
        assert.equal(new URL(page.url()).pathname, to ?? '/' + at.split('?')[0], 'the next page');
    }
    const left = await page.evaluate(() => sessionStorage.getItem('mokuro_token'));
    const error = to ? '' : await page.locator('#error-message').textContent();
    await page.unrouteAll({ behavior: 'ignoreErrors' });
    await context.close();
    return { said, sent, left, asked, waited, error };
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
    ['an error of it, as JSON', { status: 200, json: { error: 'Sign in' } }, 1],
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
        const { said, sent } = await signOut('account', answer, { clicks: 2, answerAt: 'pressed' });
        assert.deepEqual([said.length, sent.length], [words, 1]);
    });
}
const NEW = ['Bearer the-token', 'Bearer a-new-token'];
const tokens = (sent) => sent.map((one) => one[1]);
for (const [what, answer, words] of [['ended', REVOKED, 0], ['not ended', DISK_FULL, 1]]) {
    await test(`a sign-in under way, sessions ${what}: given up`, async () => {
        const { said, sent, left } = await signOut('account', answer, { signIn: true, answerAt: 'second' });
        assert.deepEqual([tokens(sent), said.length, left], [NEW, words, null]);
    });
}
await test('a sign-in under way that has its answer while the dialog is open: given up', async () => {
    let first = true;
    const answer = (route) => route.fulfill(first ? DISK_FULL : REVOKED).finally(() => { first = false; });
    const { said, left } = await signOut('account', answer, { signIn: true, tokenAt: 'dialog', closeAt: 'token', nextAt: 'token' });
    assert.deepEqual([said.length, left], [1, null]);
});
await test('a sign-in under way that has its answer while the next page loads: given up', async () => {
    // Firefox drops its request by then: no second token to end.
    const { said, left } = await signOut('account', REVOKED, { signIn: true, tokenAt: 'next page', nextAt: 'token' });
    assert.deepEqual([said.length, left], [0, null]);
});
await test('a password change under way does not sign in again', async () => {
    const { sent, left } = await signOut('account', REVOKED, { password: true, nextAt: 'token' });
    assert.deepEqual([tokens(sent), left], [NEW.slice(0, 1), null]);
});
// What the person did last counts. On the sign-in page, with a sign-out that is answered only
// after the last step.
for (const [steps, options, token] of [
    [['out', 'in'], { to: '/queue' }, 'a-new-token'],
    [['in', 'out'], { answerAt: 'second' }, null],
    [['in', 'out'], { tokenAt: 'gone' }, null],
    [['out', 'in', 'out'], {}, null],
    [['out', 'gone', 'in'], { answerAt: 'pressed', to: '/queue' }, 'a-new-token'],
    // The form is emptied at once, and keeps what is typed after that.
    [['in', 'out', 'empty', 'type', 'gone', 'send'], { answerAt: 'typed', to: '/queue' }, 'a-new-token'],
]) {
    for (const [what, answer, words] of [['ended', REVOKED, 0], ['not ended', DISK_FULL, 1]]) {
        await test(`${steps.join(', ')}${options.tokenAt ? ' (late)' : ''}, session ${what}: signed ${token ? 'in' : 'out'}`, async () => {
            const { said, left, asked } = await signOut('login?next=queue', answer, { answerAt: 'done', ...options, steps });
            // A token that came late and could not be ended is said for itself.
            assert.deepEqual([said.length, left], [options.tokenAt ? 2 * words : words, token]);
            if (steps.length === 3 && !token) assert.equal(asked, 0, 'a token asked for in vain');
        });
    }
}
await test('out, in with a wrong password: said on the sign-in page', async () => {
    const form = { status: 401, json: { error: 'Invalid credentials' } };
    const { left, error } = await signOut('login?next=queue', REVOKED, { steps: ['out', 'in'], answerAt: 'done', form, to: null });
    assert.deepEqual([left, error], [null, 'Invalid credentials']);
});
await test('the sign-in page does not sign in by itself after a sign-out', async () => {
    const { left, asked } = await signOut('login?next=queue', REVOKED, { auto: true, answerAt: 'account' });
    assert.deepEqual([left, asked], [null, 0]);
});
const waits = []; // these take seconds, and run together
for (const [at, what, options] of [
    ['queue', 'a poll', {}],
    ['queue', 'the start of the page', { hold: true }],
    ['_admin#server', 'a poll', {}],
]) {
    waits.push(test(`/${at}: ${what} does not hide a late word`, async () => {
        // The answer comes a moment after a call was refused: a broken page is gone by then.
        const answer = (route) => sleep(500).then(() => route.fulfill(DISK_FULL));
        const { said } = await signOut(at, answer, { closed: true, answerAt: '401', ...options });
        assert.deepEqual(said.map((s) => s[2]), ['/' + at.split('#')[0]]);
    }));
}
for (const [what, at, options] of [
    ['', 'account', {}],
    [', out, in, out', 'login', { steps: ['out', 'in', 'out'], away: true }],
]) {
    waits.push(test(`a server that never answers${what}: said within the limit`, async () => {
        const { said, left, waited } = await signOut(at, () => {}, options);
        assert.deepEqual([said.length, left], [1, null]);
        assert.ok(waited > 9_000 && waited < 15_000, `after ${waited} ms`);
    }));
}
waits.push(test('on one page: signed out without a session, in, out, in, and in again while signing out', async () => {
    const context = await browser.newContext();
    const page = await context.newPage();
    const said = [];
    page.on('dialog', (dialog) => said.push(dialog.message()) && dialog.accept());
    await page.route('**/*', (route) => {
        const { pathname } = new URL(route.request().url());
        if (pathname === '/_static/nav.js') return route.fulfill({ path: path.join(web, pathname) });
        if (pathname !== '/login/api/token') return route.fulfill({ contentType: 'text/html', body: '<script src="/_static/nav.js"></script>' });
        return route.fulfill(route.request().method() === 'DELETE' ? DISK_FULL : { json: { token: 'on-purpose', user: {} } });
    });
    await page.goto('http://localhost/');
    const [waiting, waitingAfter, kept] = await page.evaluate(async () => {
        const { signIn, signOut, signingOut } = window.mokuroAuth;
        await signOut();
        const waiting = signingOut();
        await signIn('alice', 'password123');
        await signOut();
        const waitingAfter = signingOut();
        await signIn('alice', 'password123');
        const out = signOut();
        await signIn('alice', 'password123'); // sent when the sign-out is over
        await out;
        await new Promise((resolve) => setTimeout(resolve, 11_000)); // past the limit of the sign-out
        return [waiting, waitingAfter, sessionStorage.getItem('mokuro_token')];
    });
    await context.close();
    assert.deepEqual([waiting, waitingAfter, kept, said.length], [false, false, 'on-purpose', 2]);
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
    const { said, sent, left } = await signOut('', DISK_FULL, { inApp: true });
    assert.deepEqual([said, sent, left], [[], [], 'the-token']);
});

await browser.close();
if (failed.length) process.exitCode = 1;
else console.log('sign-out: ok');

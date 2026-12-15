// Run with: node interop/e2e/catalog.mjs
// Optional differential comparison against another web/ tree:
//   CATALOG_COMPARE_WEB=target/trunk-web node interop/e2e/catalog.mjs
// All requests stay in Playwright (no server or network needed).
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { chromium } from 'playwright';

const REPO_WEB = fileURLToPath(new URL('../../web', import.meta.url));
const COMPARE_WEB = process.env.CATALOG_COMPARE_WEB
    ? path.resolve(process.env.CATALOG_COMPARE_WEB)
    : null;

// Tiny valid 1x1 transparent PNG so cover <img> tags load cleanly without network errors.
const TINY_PNG = Buffer.from(
    'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=',
    'base64',
);

const GENRES = ['Action', 'Adventure', 'Comedy', 'Drama', 'Fantasy', 'Mystery', 'Romance', 'Sci-Fi', 'Slice of Life'];
const TAGS = ['', '(Digital)', '[Tankoubon]', '（高画質）', '【Color】', 'Scan <v2> & "HQ"'];

export function buildStubLibrary(count = 2000) {
    const series = [];
    for (let i = 0; i < count; i++) {
        const idx = String(i).padStart(4, '0');
        const longSuffix = (i % 5 === 0)
            ? ' — The Remarkably Long Chronicle of Everyday Adventures Across Distant Mountain Towns'
            : (i % 3 === 0 ? ' Chronicles' : '');
        const specialChars = (i % 17 === 0) ? ' & <"Vols">' : '';
        const name = i === 42
            ? 'CrossFieldFoo'
            : i === 77
                ? 'UniqueRootMatchSeries'
                : `Series ${idx}${specialChars}${longSuffix}`;
        const tag = i === 42 ? 'BarTag' : TAGS[i % TAGS.length];
        const volumeCount = (i % 11 === 0) ? 1 : (2 + (i % 18));
        const hasCover = (i % 9 !== 0);
        const genres = [GENRES[i % GENRES.length]];
        if (i % 2 === 0) genres.push(GENRES[(i + 3) % GENRES.length]);
        const hasScore = (i % 4 !== 0);
        const damaged = (i % 29 === 0) ? (1 + (i % 3)) : 0;
        const missingPages = damaged ? damaged * 4 : 0;
        const titles = i === 42
            ? { english: 'Alpha Title' }
            : (i % 6 === 0)
                ? null
                : {
                    native: i === 77 ? 'ユニーク検索テスト' : `漫画タイトル ${idx}${longSuffix ? ' 長い副題の物語' : ''}`,
                    romaji: `Manga Taitoru ${idx}`,
                    english: `English Edition ${idx}${longSuffix}`,
                };
        series.push({
            name,
            volume_count: volumeCount,
            cover: hasCover ? `${name}/Volume 01.webp` : null,
            titles,
            tag: tag || undefined,
            popular_rank: (i % 7 === 0) ? (1 + Math.floor(i / 7)) : undefined,
            latest_volume_modified: 1700000000 + ((i * 7919) % 1000000),
            total_pages: 120 + (i % 500),
            total_chars: (i % 8 === 0) ? 0 : (15000 + ((i * 104729) % 200000)),
            damaged_volumes: damaged || undefined,
            missing_pages: missingPages || undefined,
            community: {
                score: hasScore ? (55 + (i % 42)) : undefined,
                genres,
            },
        });
    }
    return series;
}

export function buildStubVolumes(seriesName, count = 24) {
    const volumes = [];
    for (let i = 1; i <= count; i++) {
        const num = String(i).padStart(2, '0');
        volumes.push({
            name: `Volume ${num}`,
            cover: (i % 6 === 0) ? null : `${seriesName}/Volume ${num}.webp`,
            ocr_pending: i === 2 || i === 3,
            ocr_failed: i === 4,
            ocr_failure: i === 4 ? 'Corrupt image <page 3>' : undefined,
            missing_pages: i === 5 ? 3 : 0,
            page_count: 180,
        });
    }
    return volumes;
}

export async function createStubContext(browser, webRoot, options = {}) {
    const {
        seriesList = buildStubLibrary(2000),
        viewport = { width: 1280, height: 900 },
        disableObserver = false,
        initialOcrStatus = { active: false },
        seriesHandler = null,
        ocrHandler = null,
        coverHandler = null,
        volumeCount = 24,
    } = options;

    const context = await browser.newContext({ viewport });
    const page = await context.newPage();
    page.setDefaultTimeout(10_000);
    const errors = [];
    page.on('pageerror', (err) => errors.push(err.message));

    if (disableObserver) {
        await page.addInitScript(() => {
            Object.defineProperty(window, 'IntersectionObserver', {
                value: undefined,
                configurable: true,
                writable: true,
            });
        });
    }

    const state = {
        seriesList,
        ocrStatus: initialOcrStatus,
        ocrRequests: 0,
        seriesRequests: 0,
        coverRequests: 0,
    };

    const fileCache = new Map();
    async function readCached(filePath) {
        if (!fileCache.has(filePath)) {
            fileCache.set(filePath, await readFile(filePath, 'utf8'));
        }
        return fileCache.get(filePath);
    }

    await page.route('**/*', async (route) => {
        const url = new URL(route.request().url());
        const pathname = url.pathname;

        if (pathname === '/api/nav/config') {
            return route.fulfill({
                json: { serve_readers: true, catalog_enabled: true, home_enabled: true, queue_show_in_nav: true },
            });
        }
        if (pathname === '/catalog/api/config') {
            return route.fulfill({ json: { reader_url: 'https://reader.mokuro.app' } });
        }
        if (pathname === '/catalog/api/library') {
            return route.fulfill({ json: { series: state.seriesList } });
        }
        if (pathname === '/catalog/api/ocr-status') {
            state.ocrRequests++;
            if (ocrHandler) return ocrHandler(route, state);
            return route.fulfill({ json: state.ocrStatus });
        }
        if (pathname === '/catalog/api/series') {
            state.seriesRequests++;
            const name = url.searchParams.get('name') || '';
            if (seriesHandler) return seriesHandler(route, name, state);
            return route.fulfill({ json: { name, volumes: buildStubVolumes(name, volumeCount) } });
        }
        if (pathname === '/catalog/api/cover') {
            state.coverRequests++;
            const coverPath = url.searchParams.get('path') || '';
            if (coverHandler) return coverHandler(route, coverPath, state);
            return route.fulfill({ contentType: 'image/png', body: TINY_PNG });
        }

        const rel = pathname === '/catalog' || pathname === '/catalog/'
            ? '/catalog/index.html'
            : pathname;
        const file = path.join(webRoot, rel);
        if (file.endsWith('.html')) {
            const html = await readCached(file);
            return route.fulfill({
                contentType: 'text/html; charset=utf-8',
                body: html.replace('<head>', '<head><base href="/">'),
            });
        }
        const contentType = file.endsWith('.js')
            ? 'application/javascript; charset=utf-8'
            : file.endsWith('.css')
                ? 'text/css; charset=utf-8'
                : 'application/octet-stream';
        const body = await readCached(file);
        return route.fulfill({ contentType, body });
    });

    return { context, page, errors, state };
}

export async function snapshotGrid(page) {
    return page.evaluate(() => {
        const grid = document.getElementById('catalog-grid');
        const empty = document.getElementById('catalog-empty');
        const cards = [...grid.querySelectorAll('.volume-card')];
        return {
            emptyDisplay: empty.style.display,
            count: cards.length,
            cards: cards.map((card) => {
                const img = card.querySelector('.volume-card__cover img');
                const badges = [...card.querySelectorAll('.volume-card__badge')].map((b) => ({
                    className: b.className,
                    text: b.textContent,
                    title: b.getAttribute('title'),
                }));
                return {
                    series: card.dataset.series ?? null,
                    volume: card.dataset.volume ?? null,
                    coverData: card.dataset.cover ?? null,
                    stacked: card.querySelector('.volume-card__cover')?.classList.contains('volume-card__cover--stacked') ?? false,
                    imgSrc: img ? img.getAttribute('src') : null,
                    imgAlt: img ? img.getAttribute('alt') : null,
                    imgLoading: img ? img.getAttribute('loading') : null,
                    hasPlaceholder: !!card.querySelector('.volume-card__placeholder'),
                    title: card.querySelector('.volume-card__title')?.textContent ?? null,
                    count: card.querySelector('.volume-card__count')?.textContent ?? null,
                    badges,
                };
            }),
        };
    });
}

// Independent reference oracle for S26 + S28 filtering and sorting.
const BRACKET_PAIRS = [['(', ')'], ['[', ']'], ['（', '）'], ['【', '】']];
const TITLE_PROGRESSIONS = {
    native: ['native', 'romaji', 'english'],
    english: ['english', 'romaji', 'native'],
    folder: [],
};
const collator = new Intl.Collator(undefined, { numeric: true, sensitivity: 'base' });

function oracleDisplayTitle(s, pref) {
    const chain = TITLE_PROGRESSIONS[pref] || TITLE_PROGRESSIONS.native;
    if (s.titles) {
        for (const lang of chain) {
            if (s.titles[lang]) {
                let base = s.titles[lang];
                const raw = (s.tag || '').trim();
                if (!raw) return base;
                let stripped = raw;
                for (const [open, close] of BRACKET_PAIRS) {
                    if (raw.startsWith(open) && raw.endsWith(close) && raw.length > open.length) {
                        stripped = raw.slice(open.length, raw.length - close.length).trim();
                        break;
                    }
                }
                return stripped ? `${base} (${stripped})` : base;
            }
        }
    }
    return s.name;
}

function oracleFilterAndSort(seriesList, { query = '', pref = 'native', sort = 'title', genre = null, damagedOnly = false }) {
    const sorted = [...seriesList];
    const titleOf = new Map(sorted.map((s) => [s, oracleDisplayTitle(s, pref)]));
    const byTitle = (a, b) => collator.compare(titleOf.get(a), titleOf.get(b));
    if (sort === 'popular') {
        const rank = (s) => (Number.isInteger(s.popular_rank) && s.popular_rank > 0) ? s.popular_rank : Infinity;
        sorted.sort((a, b) => (rank(a) !== rank(b) ? (rank(a) < rank(b) ? -1 : 1) : byTitle(a, b)));
    } else if (sort === 'newest') {
        sorted.sort((a, b) => ((b.latest_volume_modified || 0) - (a.latest_volume_modified || 0)) || byTitle(a, b));
    } else if (sort === 'rating') {
        const score = (s) => (s.community && typeof s.community.score === 'number') ? s.community.score : -1;
        sorted.sort((a, b) => (score(b) - score(a)) || byTitle(a, b));
    } else if (sort === 'densest') {
        const density = (s) => (!s.total_pages || !s.total_chars) ? 0 : (s.total_chars / s.total_pages);
        sorted.sort((a, b) => (density(b) - density(a)) || byTitle(a, b));
    } else {
        sorted.sort(byTitle);
    }

    const q = query.toLowerCase().trim();
    return sorted.filter((s) => {
        if (q) {
            const genres = (s.community && Array.isArray(s.community.genres)) ? s.community.genres : [];
            const ok = s.name.toLowerCase().includes(q)
                || (s.titles && Object.values(s.titles).some((t) => String(t).toLowerCase().includes(q)))
                || (s.tag && s.tag.toLowerCase().includes(q))
                || genres.some((g) => g.toLowerCase().includes(q));
            if (!ok) return false;
        }
        if (genre && !(s.community?.genres || []).includes(genre)) return false;
        if (damagedOnly && !(typeof s.damaged_volumes === 'number' && s.damaged_volumes > 0)) return false;
        return true;
    }).map((s) => {
        const title = titleOf.get(s);
        const volumeCount = s.volume_count || 0;
        const score = (s.community && typeof s.community.score === 'number') ? s.community.score : null;
        const scoreBadge = score !== null ? ` · ★ ${(Math.round(score) / 10).toFixed(1)}` : '';
        const damaged = typeof s.damaged_volumes === 'number' ? s.damaged_volumes : 0;
        const missing = typeof s.missing_pages === 'number' ? s.missing_pages : 0;
        const plural = (n, noun) => `${n} ${noun}${n === 1 ? '' : 's'}`;
        return {
            series: s.name,
            volume: null,
            coverData: null,
            stacked: volumeCount > 1,
            imgSrc: s.cover ? `catalog/api/cover?path=${encodeURIComponent(s.cover)}` : null,
            imgAlt: s.cover ? title : null,
            imgLoading: s.cover ? 'lazy' : null,
            hasPlaceholder: !s.cover,
            title,
            count: `${volumeCount} volume${volumeCount !== 1 ? 's' : ''}${scoreBadge}`,
            badges: damaged > 0
                ? [{
                    className: 'volume-card__badge volume-card__badge--damage',
                    text: `\u26a0 ${plural(damaged, 'volume')} incomplete`,
                    title: `${plural(missing, 'page')} missing`,
                }]
                : [],
        };
    });
}

async function runTests() {
    const browser = await chromium.launch({
        headless: true,
        ...(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {}),
    });

    try {
        const largeLibrary = buildStubLibrary(2000);

        // --- S26: Complete initial grid, last-card click without scroll, deep scroll Back (with & without IO) ---
        for (const disableObserver of [false, true]) {
            const { context, page, errors } = await createStubContext(browser, REPO_WEB, {
                seriesList: largeLibrary,
                disableObserver,
            });
            await page.goto('http://localhost/catalog');
            await page.waitForSelector('.volume-card[data-series]');

            const initial = await snapshotGrid(page);
            assert.equal(initial.count, 2000, `all 2000 cards must exist immediately (disableObserver=${disableObserver})`);
            const expectedInitial = oracleFilterAndSort(largeLibrary, {});
            assert.deepEqual(
                initial.cards,
                expectedInitial,
                'initial 2000-card DOM fields must match reference',
            );

            // Last card exists in DOM without prior scroll and opens its series when clicked.
            const lastSeriesName = expectedInitial[expectedInitial.length - 1].series;
            const lastCardAttached = await page.evaluate((name) => {
                const cards = document.querySelectorAll('.volume-card[data-series]');
                const last = cards[cards.length - 1];
                return last && last.dataset.series === name;
            }, lastSeriesName);
            assert.equal(lastCardAttached, true, 'last card must be attached before scrolling');

            // Deep scroll restoration: scroll deep, click a card there, go Back, assert scrollY restored.
            const targetScrollY = 6000;
            await page.evaluate((y) => window.scrollTo(0, y), targetScrollY);
            const actualBefore = await page.evaluate(() => window.scrollY);
            assert(actualBefore >= targetScrollY - 1, `expected deep scroll >= ${targetScrollY}, got ${actualBefore}`);

            await page.evaluate(() => {
                const cards = document.querySelectorAll('.volume-card[data-series]');
                cards[500].click();
            });
            await page.waitForSelector('.volume-card[data-volume]');
            assert.equal(await page.locator('.volume-card[data-volume]').count(), 24);

            await page.goBack();
            await page.waitForSelector('.volume-card[data-series]:not([data-volume])');
            const afterBack = await page.evaluate(() => ({
                count: document.querySelectorAll('.volume-card[data-series]:not([data-volume])').length,
                scrollY: window.scrollY,
            }));
            assert.equal(afterBack.count, 2000, 'all 2000 cards must be present after Back');
            assert(
                Math.abs(afterBack.scrollY - actualBefore) <= 2,
                `scrollY must restore after Back (disableObserver=${disableObserver}): expected ${actualBefore}, got ${afterBack.scrollY}`,
            );

            // Click the very last card without scrolling to it first.
            await page.evaluate(() => window.scrollTo(0, 0));
            await page.evaluate((name) => {
                const cards = [...document.querySelectorAll('.volume-card[data-series]')];
                const last = cards[cards.length - 1];
                if (!last || last.dataset.series !== name) throw new Error('last card missing');
                last.click();
            }, lastSeriesName);
            await page.waitForSelector('.volume-card[data-volume]');
            assert.equal(await page.locator('.volume-card[data-volume]').count(), 24);

            assert.deepEqual(errors, [], 'no page errors');
            await context.close();
        }

        // --- S26 + S28: Per-keystroke synchronous search, filters, sorts, title-lang invalidation, cross-field non-match ---
        {
            const { context, page, errors, state } = await createStubContext(browser, REPO_WEB, {
                seriesList: largeLibrary,
            });
            let compareCtx = null;
            let comparePage = null;
            let compareState = null;
            if (COMPARE_WEB) {
                const c = await createStubContext(browser, COMPARE_WEB, { seriesList: largeLibrary });
                compareCtx = c.context;
                comparePage = c.page;
                compareState = c.state;
                await comparePage.goto('http://localhost/catalog');
                await comparePage.waitForSelector('.volume-card[data-series]');
            }

            await page.goto('http://localhost/catalog');
            await page.waitForSelector('.volume-card[data-series]');

            async function assertMatches(label, oracleOpts, list = state.seriesList) {
                const snap = await snapshotGrid(page);
                const expected = oracleFilterAndSort(list, oracleOpts);
                assert.equal(snap.count, expected.length, `${label}: count mismatch`);
                assert.deepEqual(snap.cards, expected, `${label}: card DOM mismatch against oracle`);
                if (comparePage) {
                    const refSnap = await snapshotGrid(comparePage);
                    assert.deepEqual(snap, refSnap, `${label}: DOM snapshot differs from trunk`);
                }
            }

            await assertMatches('initial', {});

            // Type query keystroke by keystroke; assert count, order and focus synchronously inside the same evaluate.
            await page.focus('#search');
            if (comparePage) await comparePage.focus('#search');
            const typedSteps = ['m', 'my', 'mys', 'myst', 'myste', 'myster', 'mystery', 'myste', 'm', ''];
            for (const q of typedSteps) {
                const syncCheck = await page.evaluate((val) => {
                    const el = document.getElementById('search');
                    el.value = val;
                    el.dispatchEvent(new Event('input', { bubbles: true }));
                    const cards = [...document.querySelectorAll('#catalog-grid .volume-card')];
                    return {
                        activeId: document.activeElement?.id ?? null,
                        count: cards.length,
                        order: cards.map((c) => c.dataset.series),
                    };
                }, q);
                if (comparePage) {
                    await comparePage.evaluate((val) => {
                        const el = document.getElementById('search');
                        el.value = val;
                        el.dispatchEvent(new Event('input', { bubbles: true }));
                    }, q);
                }
                const expected = oracleFilterAndSort(state.seriesList, { query: q });
                assert.equal(syncCheck.activeId, 'search', `focus must remain on #search after "${q}"`);
                assert.equal(syncCheck.count, expected.length, `sync count mismatch immediately after input "${q}"`);
                assert.deepEqual(
                    syncCheck.order,
                    expected.map((c) => c.series),
                    `sync order mismatch immediately after input "${q}"`,
                );
                await assertMatches(`search "${q}"`, { query: q });
            }

            // Verify repeated root queries reuse precomputed lowercase fields without calling toLowerCase per series.
            const rootLowerCalls = await page.evaluate(() => {
                const orig = String.prototype.toLowerCase;
                let calls = 0;
                String.prototype.toLowerCase = function () {
                    calls++;
                    return orig.call(this);
                };
                try {
                    filterSeries('mystery');
                    filterSeries('chronicles');
                } finally {
                    String.prototype.toLowerCase = orig;
                }
                return calls;
            });
            assert.equal(rootLowerCalls, 0, 'repeated root filterSeries calls must reuse precomputed lowercase fields');
            await page.evaluate(() => { filterSeries(''); });

            // Cross-field query must NOT match ("CrossFieldFoo" + tag "BarTag" != "foobar"),
            // and English-only title ("Alpha Title" on CrossFieldFoo) must match exactly 1 series.
            const specialQueries = [
                ['foobar', 0],
                ['foo', 1],
                ['bartag', 1],
                ['ユニーク', 1],
                ['alpha title', 1],
                ['high-nonexistent-xyz', 0],
            ];
            for (const [q, expectedCount] of specialQueries) {
                await page.fill('#search', q);
                if (comparePage) await comparePage.fill('#search', q);
                const expected = oracleFilterAndSort(state.seriesList, { query: q });
                assert.equal(expected.length, expectedCount, `fixture sanity for "${q}"`);
                await assertMatches(`special query "${q}"`, { query: q });
            }
            await page.fill('#search', '');
            if (comparePage) await comparePage.fill('#search', '');

            // Sort modes
            for (const sort of ['popular', 'newest', 'densest', 'rating', 'title']) {
                await page.selectOption('#sort-mode', sort);
                if (comparePage) await comparePage.selectOption('#sort-mode', sort);
                await assertMatches(`sort ${sort}`, { sort });
            }

            // Title language switching (must invalidate cached cards' title & img alt)
            for (const pref of ['english', 'folder', 'native']) {
                await page.selectOption('#title-lang', pref);
                if (comparePage) await comparePage.selectOption('#title-lang', pref);
                await assertMatches(`lang ${pref}`, { pref });
            }

            // Genre chip + damaged filter + search combined
            await page.click('#genre-chips .genre-chip[data-genre="Fantasy"]');
            if (comparePage) await comparePage.click('#genre-chips .genre-chip[data-genre="Fantasy"]');
            await assertMatches('genre Fantasy', { genre: 'Fantasy' });

            await page.click('#damaged-filter');
            if (comparePage) await comparePage.click('#damaged-filter');
            await assertMatches('genre Fantasy + damaged', { genre: 'Fantasy', damagedOnly: true });

            await page.fill('#search', '00');
            if (comparePage) await comparePage.fill('#search', '00');
            await assertMatches('genre Fantasy + damaged + search 00', { genre: 'Fantasy', damagedOnly: true, query: '00' });

            // Clear filters
            await page.fill('#search', '');
            await page.click('#damaged-filter');
            await page.click('#genre-chips .genre-chip[data-genre="Fantasy"]');
            if (comparePage) {
                await comparePage.fill('#search', '');
                await comparePage.click('#damaged-filter');
                await comparePage.click('#genre-chips .genre-chip[data-genre="Fantasy"]');
            }
            await assertMatches('cleared filters', {});

            // S26 node reuse & invalidation: unchanged card elements survive filter/sort/Back
            // and are rebuilt when title language changes.
            await page.evaluate(() => {
                window.__trackedCard = document.querySelector('.volume-card[data-series="UniqueRootMatchSeries"]');
            });
            await page.fill('#search', 'UniqueRootMatchSeries');
            assert.equal(
                await page.evaluate(() => document.querySelector('.volume-card[data-series="UniqueRootMatchSeries"]') === window.__trackedCard),
                true,
                'matching card node must be reused on filter',
            );
            await page.fill('#search', '');
            await page.selectOption('#sort-mode', 'newest');
            assert.equal(
                await page.evaluate(() => document.querySelector('.volume-card[data-series="UniqueRootMatchSeries"]') === window.__trackedCard),
                true,
                'unchanged card node must be reused on sort',
            );
            await page.click('.volume-card[data-series="UniqueRootMatchSeries"]');
            await page.waitForSelector('.volume-card[data-volume]');
            await page.goBack();
            await page.waitForSelector('.volume-card[data-series]:not([data-volume])');
            assert.equal(
                await page.evaluate(() => document.querySelector('.volume-card[data-series="UniqueRootMatchSeries"]') === window.__trackedCard),
                true,
                'unchanged card node must be reused after Back from series',
            );
            await page.selectOption('#title-lang', 'english');
            assert.equal(
                await page.evaluate(() => document.querySelector('.volume-card[data-series="UniqueRootMatchSeries"]') === window.__trackedCard),
                false,
                'card node must be invalidated when title preference changes',
            );

            // Switching title language while a search is active, then clearing search,
            // exercises partial-cache population via <template> and must match trunk.
            await page.fill('#search', 'mystery');
            await page.selectOption('#title-lang', 'native');
            await page.fill('#search', '');
            if (comparePage) {
                await comparePage.selectOption('#sort-mode', 'newest');
                await comparePage.selectOption('#title-lang', 'english');
                await comparePage.fill('#search', 'mystery');
                await comparePage.selectOption('#title-lang', 'native');
                await comparePage.fill('#search', '');
            }
            await assertMatches('partial-cache lang switch then clear', { sort: 'newest', pref: 'native' });

            // Volume filtering: exercise non-empty volume queries synchronously and verify prepared field reuse.
            await page.click('.volume-card[data-series="UniqueRootMatchSeries"]');
            await page.waitForSelector('.volume-card[data-volume]');
            const volFilterResult = await page.evaluate(() => {
                const el = document.getElementById('search');
                el.value = 'volume 1';
                el.dispatchEvent(new Event('input', { bubbles: true }));
                const first = [...document.querySelectorAll('#catalog-grid .volume-card[data-volume]')].map((c) => c.dataset.volume);
                const orig = String.prototype.toLowerCase;
                let lowerCalls = 0;
                String.prototype.toLowerCase = function () {
                    lowerCalls++;
                    return orig.call(this);
                };
                try {
                    filterVolumes('volume 2');
                } finally {
                    String.prototype.toLowerCase = orig;
                }
                const second = [...document.querySelectorAll('#catalog-grid .volume-card[data-volume]')].map((c) => c.dataset.volume);
                filterVolumes('');
                return { first, second, lowerCalls };
            });
            assert.deepEqual(
                volFilterResult.first,
                ['Volume 10', 'Volume 11', 'Volume 12', 'Volume 13', 'Volume 14', 'Volume 15', 'Volume 16', 'Volume 17', 'Volume 18', 'Volume 19'],
                'volume search must filter synchronously on input',
            );
            assert.deepEqual(
                volFilterResult.second,
                ['Volume 20', 'Volume 21', 'Volume 22', 'Volume 23', 'Volume 24'],
                'repeated volume search must match accurately',
            );
            assert.equal(volFilterResult.lowerCalls, 0, 'repeated volume search must reuse precomputed lowercase names');
            await page.goBack();
            await page.waitForSelector('.volume-card[data-series]:not([data-volume])');

            // Reload a smaller, modified library and verify removed entries drop and changed fields update.
            const smallerLibrary = largeLibrary.slice(0, 12).map((s, idx) => (idx === 0
                ? {
                    ...s,
                    volume_count: 1,
                    cover: `${s.name}/Volume 99.webp`,
                    titles: { native: '更新されたタイトル', english: 'Updated English Title' },
                    damaged_volumes: 2,
                    missing_pages: 7,
                    community: { score: 91, genres: ['Action'] },
                }
                : s));
            state.seriesList = smallerLibrary;
            if (compareState) compareState.seriesList = smallerLibrary;
            await page.evaluate(() => loadCatalog());
            if (comparePage) await comparePage.evaluate(() => loadCatalog());
            await assertMatches('reloaded smaller changed library', { sort: 'newest', pref: 'native' }, smallerLibrary);
            assert.equal(
                await page.evaluate(() => rootCardCache.size),
                smallerLibrary.length,
                'rootCardCache must drop removed entries on library reload',
            );

            assert.deepEqual(errors, [], 'no page errors');
            await context.close();
            if (compareCtx) await compareCtx.close();
        }

        // --- S26 Fix #1: Failed cover image retries on reuse without touching healthy or still-loading images ---
        {
            const smallLib = buildStubLibrary(12).map((s, i) => ({
                ...s,
                cover: `${s.name}/Volume 01.webp`,
                titles: { native: `Cover Series ${String(i).padStart(2, '0')}` },
            }));
            const failCoverPath = smallLib[0].cover;
            const healthyCoverPath = smallLib[1].cover;
            const loadingCoverPath = smallLib[2].cover;
            const failOutInPath = smallLib[3].cover;
            const failBackPath = smallLib[4].cover;
            const coverAttempts = new Map();
            let failCovers = new Set([failCoverPath, failOutInPath, failBackPath]);
            let releaseLoadingCover = null;
            const loadingCoverPromise = new Promise((r) => { releaseLoadingCover = r; });

            const { context, page, errors } = await createStubContext(browser, REPO_WEB, {
                seriesList: smallLib,
                coverHandler: async (route, coverPath) => {
                    coverAttempts.set(coverPath, (coverAttempts.get(coverPath) || 0) + 1);
                    if (failCovers.has(coverPath)) {
                        return route.fulfill({ status: 503, headers: { 'cache-control': 'no-store' }, body: '' });
                    }
                    if (coverPath === loadingCoverPath) {
                        await loadingCoverPromise;
                    }
                    return route.fulfill({ contentType: 'image/png', headers: { 'cache-control': 'no-store' }, body: TINY_PNG });
                },
            });

            await page.goto('http://localhost/catalog');
            await page.waitForSelector('.volume-card[data-series]');
            const failSelector = `.volume-card[data-series="${smallLib[0].name.replace(/"/g, '\\"')}"]`;
            const healthySelector = `.volume-card[data-series="${smallLib[1].name.replace(/"/g, '\\"')}"]`;
            const loadingSelector = `.volume-card[data-series="${smallLib[2].name.replace(/"/g, '\\"')}"]`;
            const failOutInSelector = `.volume-card[data-series="${smallLib[3].name.replace(/"/g, '\\"')}"]`;
            const failBackSelector = `.volume-card[data-series="${smallLib[4].name.replace(/"/g, '\\"')}"]`;

            // Wait for failing covers to settle broken (naturalWidth === 0) and healthy cover to decode.
            await page.waitForFunction(([s0, s1, s3, s4]) => {
                const i0 = document.querySelector(`${s0} .volume-card__cover img`);
                const i1 = document.querySelector(`${s1} .volume-card__cover img`);
                const i3 = document.querySelector(`${s3} .volume-card__cover img`);
                const i4 = document.querySelector(`${s4} .volume-card__cover img`);
                return i0 && i0.complete && i0.naturalWidth === 0
                    && i3 && i3.complete && i3.naturalWidth === 0
                    && i4 && i4.complete && i4.naturalWidth === 0
                    && i1 && i1.complete && i1.naturalWidth > 0;
            }, [failSelector, healthySelector, failOutInSelector, failBackSelector]);

            // Track card/img identity for healthy and still-loading covers.
            await page.evaluate(([s0, s1, s2]) => {
                window.__card0 = document.querySelector(s0);
                window.__healthyImg = document.querySelector(`${s1} .volume-card__cover img`);
                window.__loadingImg = document.querySelector(`${s2} .volume-card__cover img`);
            }, [failSelector, healthySelector, loadingSelector]);
            const healthyAttemptsBefore = coverAttempts.get(healthyCoverPath) || 0;

            // (a) Restore card 0's cover, then trigger reuse via matching search (card stays in grid).
            failCovers.delete(failCoverPath);
            await page.fill('#search', 'Cover Series');
            await page.waitForFunction((s0) => {
                const img = document.querySelector(`${s0} .volume-card__cover img`);
                return img && img.complete && img.naturalWidth > 0;
            }, failSelector);
            assert.equal(
                await page.evaluate((s0) => document.querySelector(s0) === window.__card0, failSelector),
                true,
                'reused card element stays intact while retrying failed cover',
            );
            assert.equal(
                await page.evaluate((s1) => document.querySelector(`${s1} .volume-card__cover img`) === window.__healthyImg, healthySelector),
                true,
                'healthy cover <img> must not be replaced on reuse',
            );
            assert.equal(
                coverAttempts.get(healthyCoverPath),
                healthyAttemptsBefore,
                'healthy cover must not be re-requested on reuse',
            );
            assert.equal(
                await page.evaluate((s2) => document.querySelector(`${s2} .volume-card__cover img`) === window.__loadingImg, loadingSelector),
                true,
                'still-loading cover <img> must not be replaced on reuse',
            );

            releaseLoadingCover();
            await page.fill('#search', '');
            await page.waitForFunction((s2) => {
                const img = document.querySelector(`${s2} .volume-card__cover img`);
                return img && img.complete && img.naturalWidth > 0;
            }, loadingSelector);

            // (b) Restore card 3's cover, then filter it out and back in.
            failCovers.delete(failOutInPath);
            await page.fill('#search', 'Cover Series 01');
            await page.fill('#search', '');
            await page.waitForFunction((s3) => {
                const img = document.querySelector(`${s3} .volume-card__cover img`);
                return img && img.complete && img.naturalWidth > 0;
            }, failOutInSelector);

            // (c) Restore card 4's cover, then open a series and go Back.
            failCovers.delete(failBackPath);
            await page.click(failBackSelector);
            await page.waitForSelector('.volume-card[data-volume]');
            await page.goBack();
            await page.waitForSelector(`${failBackSelector}:not([data-volume])`);
            await page.waitForFunction((s4) => {
                const img = document.querySelector(`${s4} .volume-card__cover img`);
                return img && img.complete && img.naturalWidth > 0;
            }, failBackSelector);

            assert.deepEqual(errors, [], 'no page errors');
            await context.close();
        }

        // --- S28 old debounce defect repro: root query -> immediate series click -> advance > 120ms ---
        {
            const baseNowMs = 1_700_000_000_000;
            const { context, page, errors } = await createStubContext(browser, REPO_WEB, {
                seriesList: largeLibrary,
                volumeCount: 15,
            });
            await page.clock.install({ time: baseNowMs - 100 });
            await page.clock.pauseAt(baseNowMs);
            await page.goto('http://localhost/catalog');
            await page.waitForSelector('.volume-card[data-series]');

            // Type a root-only match, assert synchronously in the same evaluate, then immediately click the card (0ms elapsed).
            const syncCount = await page.evaluate(() => {
                const el = document.getElementById('search');
                el.value = 'UniqueRootMatchSeries';
                el.dispatchEvent(new Event('input', { bubbles: true }));
                return document.querySelectorAll('.volume-card[data-series]').length;
            });
            assert.equal(syncCount, 1, 'root query filters synchronously');
            await page.click('.volume-card[data-series="UniqueRootMatchSeries"]');
            await page.waitForSelector('.volume-card[data-volume]');

            // Advance past the old 120ms debounce window.
            await page.clock.runFor(500);
            assert.equal(
                await page.locator('.volume-card[data-volume]').count(),
                15,
                'all 15 volumes must stay visible after advancing past 120ms',
            );

            // Back restores the root query and filtered card.
            await page.goBack();
            await page.waitForSelector('.volume-card[data-series]:not([data-volume])');
            assert.equal(await page.inputValue('#search'), 'UniqueRootMatchSeries');
            assert.equal(await page.locator('.volume-card[data-series]').count(), 1);

            // Clearing restores all 2000 cards synchronously.
            const restoredCount = await page.evaluate(() => {
                const el = document.getElementById('search');
                el.value = '';
                el.dispatchEvent(new Event('input', { bubbles: true }));
                return document.querySelectorAll('.volume-card[data-series]').length;
            });
            assert.equal(restoredCount, 2000);

            assert.deepEqual(errors, [], 'no page errors');
            await context.close();
        }

        // --- S30: Hidden-tab ETA ticks skipped while hidden, immediate recompute on reveal ---
        {
            const baseNowMs = 1_700_000_000_000;
            const baseNowSec = Math.floor(baseNowMs / 1000);
            let failStatus = false;
            const { context, page, errors } = await createStubContext(browser, REPO_WEB, {
                seriesList: largeLibrary.slice(0, 20),
                volumeCount: 40,
                initialOcrStatus: {
                    active: true,
                    series: 'Series 0000 & <"Vols"> — The Remarkably Long Chronicle of Everyday Adventures Across Distant Mountain Towns',
                    volume: 'Volume 02',
                    percent: 42,
                    eta_seconds: 120,
                    updated_at: baseNowSec,
                },
                ocrHandler: async (route, st) => {
                    if (failStatus) return route.fulfill({ status: 503, body: '' });
                    return route.fulfill({ json: st.ocrStatus });
                },
            });
            await page.clock.install({ time: baseNowMs - 100 });
            await page.clock.pauseAt(baseNowMs);
            await page.addInitScript(() => {
                let hidden = false;
                Object.defineProperty(document, 'hidden', {
                    get: () => hidden,
                    configurable: true,
                });
                Object.defineProperty(document, 'visibilityState', {
                    get: () => (hidden ? 'hidden' : 'visible'),
                    configurable: true,
                });
                window.__setHidden = (next) => {
                    hidden = next;
                    document.dispatchEvent(new Event('visibilitychange'));
                };
            });

            const activeSeries = 'Series 0000 & <"Vols"> — The Remarkably Long Chronicle of Everyday Adventures Across Distant Mountain Towns';
            await page.goto('http://localhost/catalog/#' + encodeURIComponent(activeSeries));
            await page.waitForSelector('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress');
            assert.equal(
                await page.textContent('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress'),
                'OCR 42% ETA 0:2:00',
            );

            // Track cover <img> identity and actual calls to updateVolumeOcrBadges (not just DOM mutations).
            await page.evaluate(() => {
                window.__coverImg = document.querySelector('.volume-card[data-volume="Volume 02"] .volume-card__cover img');
                window.__badgeUpdateCalls = 0;
                const origUpdate = window.updateVolumeOcrBadges;
                window.updateVolumeOcrBadges = function (...args) {
                    window.__badgeUpdateCalls++;
                    return origUpdate.apply(this, args);
                };
            });

            // Hide tab, reset counter after the hide transition clears pre-pause live badges,
            // then advance 25s while hidden: expect zero updateVolumeOcrBadges calls.
            failStatus = true;
            await page.evaluate(() => {
                window.__setHidden(true);
                window.__badgeUpdateCalls = 0;
            });
            await page.clock.runFor(25_000);
            assert.equal(
                await page.evaluate(() => window.__badgeUpdateCalls),
                0,
                'hidden tab must not call updateVolumeOcrBadges',
            );

            // Reveal tab: once status loads (with same updated_at from 25s ago), first visible ETA
            // must reflect exact 25s elapsed wall time (120 - 25 = 95s = 0:1:35) and cover <img> stays untouched.
            failStatus = false;
            const revealResp = page.waitForResponse((r) => r.url().includes('/catalog/api/ocr-status'));
            await page.evaluate(() => window.__setHidden(false));
            await revealResp;
            await page.waitForSelector('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress');
            assert.equal(
                await page.textContent('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress'),
                'OCR 42% ETA 0:1:35',
                'revealed tab must immediately recompute live ETA from elapsed wall time',
            );
            assert.equal(
                await page.evaluate(() => document.querySelector('.volume-card[data-volume="Volume 02"] .volume-card__cover img') === window.__coverImg),
                true,
                'cover <img> node must remain unchanged across hide/reveal',
            );

            // Advance 1s isolated from status polls (next 2s poll is at +2000ms):
            // expect exactly one updateVolumeOcrBadges call and ETA decremented by 1s.
            await page.evaluate(() => { window.__badgeUpdateCalls = 0; });
            await page.clock.runFor(1000);
            assert.equal(
                await page.evaluate(() => window.__badgeUpdateCalls),
                1,
                'one visible 1s tick must call updateVolumeOcrBadges exactly once',
            );
            assert.equal(
                await page.textContent('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress'),
                'OCR 42% ETA 0:1:34',
            );

            assert.deepEqual(errors, [], 'no page errors');
            await context.close();
        }

        // --- S29: OCR status polling paused on root & hidden tab, fresh-before-live, error & race safety ---
        {
            const baseNowMs = 1_700_000_000_000;
            const baseNowSec = Math.floor(baseNowMs / 1000);
            const seriesA = largeLibrary[0].name;
            const seriesB = largeLibrary[1].name;

            function deferred() {
                let resolve;
                const promise = new Promise((r) => { resolve = r; });
                return { promise, resolve };
            }

            let nextOcrMode = 'immediate'; // 'immediate' | 'defer' | 'fail'
            const pendingOcrRoutes = [];
            const ocrWaiters = [];
            const notifyOcr = () => { while (ocrWaiters.length) ocrWaiters.shift()(); };
            const waitOcrPending = async (n, label = 'waitOcrPending') => {
                const deadline = Date.now() + 5000;
                while (pendingOcrRoutes.length < n) {
                    const remaining = deadline - Date.now();
                    if (remaining <= 0) {
                        const diag = await page.evaluate(() => ({
                            currentView,
                            hidden: document.hidden,
                            hasPollTimer: ocrStatusTimer !== null,
                            ocrStatusFresh,
                            ocrStatusGeneration,
                            seriesLoadGeneration,
                        }));
                        throw new Error(`Timeout (${label}): wanted ${n} pending /ocr-status, got ${pendingOcrRoutes.length} (total ocrRequests=${state.ocrRequests}, diag=${JSON.stringify(diag)})`);
                    }
                    await new Promise((r) => {
                        const timer = setTimeout(r, Math.min(remaining, 100));
                        ocrWaiters.push(() => { clearTimeout(timer); r(); });
                    });
                }
            };
            let nextSeriesMode = 'immediate'; // 'immediate' | 'defer'
            const pendingSeriesRoutes = [];
            const seriesWaiters = [];
            const notifySeries = () => { while (seriesWaiters.length) seriesWaiters.shift()(); };
            const waitSeriesPending = async (n, label = 'waitSeriesPending') => {
                const deadline = Date.now() + 5000;
                while (pendingSeriesRoutes.length < n) {
                    const remaining = deadline - Date.now();
                    if (remaining <= 0) {
                        const diag = await page.evaluate(() => ({
                            currentView,
                            hidden: document.hidden,
                            hasPollTimer: ocrStatusTimer !== null,
                            seriesLoadGeneration,
                        }));
                        throw new Error(`Timeout (${label}): wanted ${n} pending /series, got ${pendingSeriesRoutes.length} (total seriesRequests=${state.seriesRequests}, diag=${JSON.stringify(diag)})`);
                    }
                    await new Promise((r) => {
                        const timer = setTimeout(r, Math.min(remaining, 100));
                        seriesWaiters.push(() => { clearTimeout(timer); r(); });
                    });
                }
            };

            const { context, page, errors, state } = await createStubContext(browser, REPO_WEB, {
                seriesList: largeLibrary.slice(0, 30),
                volumeCount: 10,
                initialOcrStatus: {
                    active: true,
                    series: seriesA,
                    volume: 'Volume 02',
                    percent: 55,
                    eta_seconds: 120,
                    updated_at: baseNowSec,
                },
                ocrHandler: async (route, st) => {
                    if (nextOcrMode === 'fail') {
                        return route.fulfill({ status: 503, body: '' });
                    }
                    if (nextOcrMode === 'defer') {
                        const d = deferred();
                        pendingOcrRoutes.push({ route, done: d });
                        notifyOcr();
                        const payload = await d.promise;
                        if (payload && payload.status && payload.status !== 200) {
                            return route.fulfill({ status: payload.status, body: '' });
                        }
                        return route.fulfill({ json: payload ?? st.ocrStatus });
                    }
                    return route.fulfill({ json: st.ocrStatus });
                },
                seriesHandler: async (route, name) => {
                    if (nextSeriesMode === 'defer') {
                        const d = deferred();
                        pendingSeriesRoutes.push({ route, name, done: d });
                        notifySeries();
                        await d.promise;
                    }
                    return route.fulfill({ json: { name, volumes: buildStubVolumes(name, 10) } });
                },
            });

            await page.clock.install({ time: baseNowMs });
            await page.addInitScript(() => {
                let hidden = false;
                Object.defineProperty(document, 'hidden', { get: () => hidden, configurable: true });
                Object.defineProperty(document, 'visibilityState', { get: () => (hidden ? 'hidden' : 'visible'), configurable: true });
                window.__setHidden = (next) => {
                    hidden = next;
                    document.dispatchEvent(new Event('visibilitychange'));
                };
            });

            // 1. Root grid does NOT poll /ocr-status at all (initial load + 10s idle).
            await page.goto('http://localhost/catalog');
            await page.waitForSelector('.volume-card[data-series]');
            await page.clock.runFor(10_000);
            assert.equal(state.ocrRequests, 0, 'root grid must make zero /ocr-status requests');

            // 2. Open Series A: /series and /ocr-status are requested in parallel.
            nextSeriesMode = 'defer';
            nextOcrMode = 'defer';
            await page.click(`.volume-card[data-series="${seriesA.replace(/"/g, '\\"')}"]`);
            await Promise.all([waitSeriesPending(1, 'step2-series'), waitOcrPending(1, 'step2-ocr')]);
            // Both requests must be in flight before /series resolves.
            assert.equal(pendingSeriesRoutes.length, 1, '/series request should be in flight');
            assert.equal(pendingOcrRoutes.length, 1, '/ocr-status must be requested in parallel with /series');

            // Let /ocr-status resolve BEFORE /series: first render immediately shows fresh live badge.
            const ocrResp1 = page.waitForResponse((r) => r.url().includes('/catalog/api/ocr-status'));
            pendingOcrRoutes.shift().done.resolve({
                active: true,
                series: seriesA,
                volume: 'Volume 02',
                percent: 55,
                eta_seconds: 120,
                updated_at: baseNowSec + 10,
            });
            await ocrResp1;
            pendingSeriesRoutes.shift().done.resolve();
            await page.waitForSelector('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress');
            assert.equal(
                await page.textContent('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress'),
                'OCR 55% ETA 0:2:00',
            );

            // Normal visible 2s polling works while viewing Series A.
            nextOcrMode = 'immediate';
            nextSeriesMode = 'immediate';
            const reqsBeforeVisiblePoll = state.ocrRequests;
            state.ocrStatus = {
                active: true,
                series: seriesA,
                volume: 'Volume 02',
                percent: 60,
                eta_seconds: 118,
                updated_at: baseNowSec + 12,
            };
            const visiblePollResp = page.waitForResponse((r) => r.url().includes('/catalog/api/ocr-status'));
            await page.clock.runFor(2000);
            await visiblePollResp;
            await page.waitForFunction(() =>
                document.querySelector('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress')?.textContent === 'OCR 60% ETA 0:1:58',
            );
            assert.equal(state.ocrRequests, reqsBeforeVisiblePoll + 1, 'visible series polls /ocr-status every 2s');

            // 3. Return to root grid: polling pauses (0 requests over 10s), job finishes while on root.
            await page.goBack();
            await page.waitForSelector('.volume-card[data-series]:not([data-volume])');
            const reqsOnRoot = state.ocrRequests;
            state.ocrStatus = { active: false };
            await page.clock.runFor(10_000);
            assert.equal(state.ocrRequests, reqsOnRoot, 'no /ocr-status requests while on root grid');

            // Re-enter Series A with /series resolving BEFORE /ocr-status:
            // pre-pause live badge MUST stay absent on first render; non-live badges stay visible.
            nextSeriesMode = 'immediate';
            nextOcrMode = 'defer';
            await page.click(`.volume-card[data-series="${seriesA.replace(/"/g, '\\"')}"]`);
            await page.waitForSelector('.volume-card[data-volume="Volume 02"]');
            await waitOcrPending(1, 'step3-reenter-ocr');
            assert.equal(
                await page.locator('.volume-card__badge--progress').count(),
                0,
                'first render after root pause must not show stale live OCR badge',
            );
            assert.equal(
                await page.textContent('.volume-card[data-volume="Volume 02"] .volume-card__badge'),
                'OCR pending',
                'non-live volume badges must still render while waiting for fresh status',
            );
            assert.equal(
                await page.locator('.volume-card[data-volume="Volume 04"] .volume-card__badge--failed').count(),
                1,
            );
            assert.equal(
                await page.locator('.volume-card[data-volume="Volume 05"] .volume-card__badge--damage').count(),
                1,
            );
            // Resolve /ocr-status as finished: live badge stays absent.
            assert.equal(pendingOcrRoutes.length, 1);
            const ocrResp2 = page.waitForResponse((r) => r.url().includes('/catalog/api/ocr-status'));
            pendingOcrRoutes.shift().done.resolve({ active: false });
            await ocrResp2;
            await page.waitForFunction(() => true);
            assert.equal(await page.locator('.volume-card__badge--progress').count(), 0);

            // 4. Active job resumes, then tab hides for 10s (0 requests), job finishes while hidden.
            nextOcrMode = 'immediate';
            state.ocrStatus = {
                active: true,
                series: seriesA,
                volume: 'Volume 02',
                percent: 70,
                eta_seconds: 90,
                updated_at: baseNowSec + 24,
            };
            await page.clock.runFor(2000);
            await page.waitForSelector('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress');

            const reqsBeforeHide = state.ocrRequests;
            await page.evaluate(() => window.__setHidden(true));
            await page.clock.runFor(10_000);
            assert.equal(state.ocrRequests, reqsBeforeHide, 'hidden tab must make zero /ocr-status requests');

            // Reveal tab while refresh is deferred -> first visible frame has NO pre-pause live badge!
            nextOcrMode = 'defer';
            await page.evaluate(() => window.__setHidden(false));
            await waitOcrPending(1, 'step4-reveal-ocr');
            assert.equal(
                await page.locator('.volume-card__badge--progress').count(),
                0,
                'first visible frame after hidden-tab pause must not show stale live OCR badge',
            );
            assert.equal(pendingOcrRoutes.length, 1, 'visibility reveal must immediately request /ocr-status');

            // 5. Failed refresh on reveal keeps live badges absent and retains non-live volume state.
            const failResp = page.waitForResponse((r) => r.url().includes('/catalog/api/ocr-status'));
            pendingOcrRoutes.shift().done.resolve({ status: 503 });
            await failResp;
            await page.waitForFunction(() => true);
            assert.equal(await page.locator('.volume-card__badge--progress').count(), 0);
            assert.equal(
                await page.textContent('.volume-card[data-volume="Volume 02"] .volume-card__badge'),
                'OCR pending',
                'non-live state must stay intact on failed status refresh',
            );

            // 6. Reverse completion order: older /ocr-status resolving after newer one must be discarded.
            // Trigger poll #1 (stale 10%) then poll #2 (fresh 88%) and resolve #2 before #1.
            await page.clock.runFor(2000); // poll #1
            await waitOcrPending(1, 'step6-poll1');
            await page.clock.runFor(2000); // poll #2
            await waitOcrPending(2, 'step6-poll2');
            assert.equal(pendingOcrRoutes.length, 2, 'two overlapping /ocr-status polls expected');
            const staleReq = pendingOcrRoutes.shift();
            const freshReq = pendingOcrRoutes.shift();
            freshReq.done.resolve({
                active: true,
                series: seriesA,
                volume: 'Volume 02',
                percent: 88,
                eta_seconds: 30,
                updated_at: baseNowSec + 38,
            });
            await page.waitForSelector('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress');
            assert.match(
                await page.textContent('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress'),
                /^OCR 88% ETA/,
            );
            const staleResp = page.waitForResponse((r) => r.url().includes('/catalog/api/ocr-status'));
            staleReq.done.resolve({
                active: true,
                series: seriesA,
                volume: 'Volume 02',
                percent: 10,
                eta_seconds: 999,
                updated_at: baseNowSec + 36,
            });
            await staleResp;
            await page.waitForFunction(() => true);
            assert.match(
                await page.textContent('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress'),
                /^OCR 88% ETA/,
                'stale out-of-order /ocr-status response must be discarded',
            );

            // 7. Overlapping openSeries navigation in reverse completion order:
            // Navigate to Series A (slow) then Series B (fast); Series B must win even when A resolves later.
            await page.goBack();
            await page.waitForSelector('.volume-card[data-series]:not([data-volume])');
            nextSeriesMode = 'defer';
            nextOcrMode = 'defer';
            await page.click(`.volume-card[data-series="${seriesA.replace(/"/g, '\\"')}"]`);
            await Promise.all([waitSeriesPending(1, 'step7-seriesA'), waitOcrPending(1, 'step7-ocrA')]);
            assert.equal(pendingSeriesRoutes.length, 1);
            assert.equal(pendingOcrRoutes.length, 1);
            const slowSeriesA = pendingSeriesRoutes.shift();
            const slowOcrA = pendingOcrRoutes.shift();

            // Trigger navigation to Series B while A is still in flight (do not return the async Promise to page.evaluate).
            await page.evaluate((b) => { void openSeries(b, false); }, seriesB);
            await Promise.all([waitSeriesPending(1, 'step7-seriesB'), waitOcrPending(1, 'step7-ocrB')]);
            assert.equal(pendingSeriesRoutes.length, 1);
            assert.equal(pendingOcrRoutes.length, 1);
            const fastSeriesB = pendingSeriesRoutes.shift();
            const fastOcrB = pendingOcrRoutes.shift();

            const oBResp = page.waitForResponse((r) => r.url().includes('/catalog/api/ocr-status'));
            fastOcrB.done.resolve({
                active: true,
                series: seriesB,
                volume: 'Volume 03',
                percent: 91,
                eta_seconds: 20,
                updated_at: baseNowSec + 38,
            });
            await oBResp;
            fastSeriesB.done.resolve();
            await page.waitForSelector('.volume-card[data-volume="Volume 03"] .volume-card__badge--progress');

            // Now resolve slow Series A responses: both must be discarded!
            const sAResp = page.waitForResponse((r) => r.url().includes('/catalog/api/series'));
            const oAResp = page.waitForResponse((r) => r.url().includes('/catalog/api/ocr-status'));
            slowSeriesA.done.resolve();
            slowOcrA.done.resolve({
                active: true,
                series: seriesA,
                volume: 'Volume 02',
                percent: 5,
                eta_seconds: 500,
                updated_at: baseNowSec + 38,
            });
            await Promise.all([sAResp, oAResp]);
            await page.waitForFunction(() => true);
            assert.equal(
                await page.getAttribute('.volume-card[data-volume="Volume 03"]', 'data-series'),
                seriesB,
                'older overlapping openSeries response must not overwrite current series',
            );
            assert.match(
                await page.textContent('.volume-card[data-volume="Volume 03"] .volume-card__badge--progress'),
                /^OCR 91% ETA/,
                'older overlapping /ocr-status response must not overwrite current series badges',
            );

            assert.deepEqual(errors, [], 'no page errors');
            await context.close();
        }

        console.log('catalog.mjs: all tests passed');
    } finally {
        await browser.close();
    }
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
    const watchdog = setTimeout(() => {
        console.error('catalog.mjs: overall 120s timeout exceeded');
        process.exit(1);
    }, 120_000);
    watchdog.unref();
    runTests().then(() => clearTimeout(watchdog));
}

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

            // (c) Ensure card 4's current cover attempt has settled broken, then restore, open series and go Back.
            await page.waitForFunction((s4) => {
                const img = document.querySelector(`${s4} .volume-card__cover img`);
                return img && img.complete && img.naturalWidth === 0;
            }, failBackSelector);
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

        // --- S26 Finding A: Cover that fails while its card is detached must retry and decode on reattach ---
        for (const detachVia of ['filter', 'series']) {
            const smallLib = buildStubLibrary(6).map((s, i) => ({
                ...s,
                cover: `${s.name}/Volume 01.webp`,
                titles: { native: `Detached Cover ${String(i).padStart(2, '0')}` },
            }));
            const targetSeries = smallLib[0].name;
            const targetCover = smallLib[0].cover;
            const targetSelector = `.volume-card[data-series="${targetSeries.replace(/"/g, '\\"')}"]`;

            let targetAttempts = 0;
            let failTarget = true;
            let firstSeenResolve = null;
            const firstSeen = new Promise((r) => { firstSeenResolve = r; });
            let releaseFirst = null;
            const firstHold = new Promise((r) => { releaseFirst = r; });

            const { context, page, errors } = await createStubContext(browser, REPO_WEB, {
                seriesList: smallLib,
                volumeCount: 3,
                coverHandler: async (route, coverPath) => {
                    if (coverPath === targetCover) {
                        targetAttempts++;
                        if (targetAttempts === 1) {
                            firstSeenResolve();
                            await firstHold;
                            if (failTarget) {
                                return route.fulfill({ status: 503, headers: { 'cache-control': 'no-store' }, body: '' });
                            }
                        }
                    }
                    return route.fulfill({ contentType: 'image/png', headers: { 'cache-control': 'no-store' }, body: TINY_PNG });
                },
            });

            await page.goto('http://localhost/catalog');
            await page.waitForSelector(targetSelector);
            await firstSeen;
            assert.equal(targetAttempts, 1, `initial cover request expected (${detachVia})`);

            // Detach the card while its first cover response is still held in flight.
            if (detachVia === 'filter') {
                await page.fill('#search', 'Detached Cover 01');
                await page.waitForFunction((sel) => !document.querySelector(sel), targetSelector);
            } else {
                // Open a DIFFERENT series (so Volume 01 cover in the series view does not share targetCover).
                const otherSelector = `.volume-card[data-series="${smallLib[1].name.replace(/"/g, '\\"')}"]`;
                await page.click(otherSelector);
                await page.waitForSelector('.volume-card[data-volume]');
            }

            // Release the held 503 while the cached root card is detached from #catalog-grid.
            releaseFirst();
            await page.waitForFunction((name) => {
                const entry = rootCardCache.get(name);
                const img = entry && entry.node.querySelector('.volume-card__cover img');
                return img && img.complete && img.naturalWidth === 0;
            }, targetSeries);

            // Restore the cover path, reattach the cached card, and assert a 2nd request + decoded image.
            failTarget = false;
            if (detachVia === 'filter') {
                await page.fill('#search', '');
            } else {
                await page.goBack();
            }
            await page.waitForSelector(`${targetSelector}:not([data-volume])`);
            await page.waitForFunction((sel) => {
                const img = document.querySelector(`${sel} .volume-card__cover img`);
                return img && img.complete && img.naturalWidth > 0;
            }, targetSelector);
            assert.equal(
                targetAttempts,
                2,
                `detached-failure cover must make a second request on reattach (${detachVia})`,
            );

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

            // Hide tab and hold polling failures so only the 1s ETA ticker could run;
            // advance 25s while hidden: expect zero updateVolumeOcrBadges calls.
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

            // Reveal tab (still holding status failures to prove S30 works against trunk polling):
            // first visible ETA must synchronously recompute 25s elapsed wall time (120 - 25 = 95s = 0:1:35)
            // and cover <img> stays untouched.
            const revealResult = await page.evaluate(() => {
                window.__setHidden(false);
                return {
                    text: document.querySelector('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress')?.textContent ?? null,
                    sameCover: document.querySelector('.volume-card[data-volume="Volume 02"] .volume-card__cover img') === window.__coverImg,
                    calls: window.__badgeUpdateCalls,
                };
            });
            assert.equal(
                revealResult.text,
                'OCR 42% ETA 0:1:35',
                'revealed tab must immediately recompute live ETA from elapsed wall time',
            );
            assert.equal(revealResult.sameCover, true, 'cover <img> node must remain unchanged across hide/reveal');
            assert.equal(revealResult.calls, 1, 'visibility reveal must recompute badges once');

            // Advance 1s isolated from status polls (failStatus still true):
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

        // --- S30 reveal guard: revealing while next series is loading or errored must not rebuild previous series ---
        {
            const baseNowMs = 1_700_000_000_000;
            const baseNowSec = Math.floor(baseNowMs / 1000);
            const seriesA = largeLibrary[0].name;
            const seriesB = largeLibrary[1].name;
            let seriesBSeenResolve = null;
            const seriesBSeen = new Promise((r) => { seriesBSeenResolve = r; });
            let releaseSeriesB = null;
            const seriesBHold = new Promise((r) => { releaseSeriesB = r; });

            const { context, page, errors } = await createStubContext(browser, REPO_WEB, {
                seriesList: largeLibrary.slice(0, 10),
                volumeCount: 5,
                initialOcrStatus: {
                    active: true,
                    series: seriesA,
                    volume: 'Volume 02',
                    percent: 42,
                    eta_seconds: 120,
                    updated_at: baseNowSec,
                },
                seriesHandler: async (route, name) => {
                    if (name === seriesB) {
                        seriesBSeenResolve();
                        await seriesBHold;
                        return route.fulfill({ status: 404, body: '' });
                    }
                    return route.fulfill({ json: { name, volumes: buildStubVolumes(name, 5) } });
                },
            });

            await page.clock.install({ time: baseNowMs - 100 });
            await page.clock.pauseAt(baseNowMs);
            await page.addInitScript(() => {
                let hidden = false;
                Object.defineProperty(document, 'hidden', { get: () => hidden, configurable: true });
                Object.defineProperty(document, 'visibilityState', { get: () => (hidden ? 'hidden' : 'visible'), configurable: true });
                window.__setHidden = (next) => {
                    hidden = next;
                    document.dispatchEvent(new Event('visibilitychange'));
                };
            });

            await page.goto('http://localhost/catalog/#' + encodeURIComponent(seriesA));
            await page.waitForSelector('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress');

            // Navigate by hash to B with B's /series response held; hide and reveal before B settles.
            await page.evaluate((b) => { window.location.hash = '#' + encodeURIComponent(b); }, seriesB);
            await seriesBSeen;
            assert.match(await page.textContent('#catalog-grid'), /Loading/);
            assert.equal(await page.locator('.volume-card[data-volume]').count(), 0);

            await page.evaluate(() => {
                window.__setHidden(true);
                window.__setHidden(false);
            });
            assert.match(
                await page.textContent('#catalog-grid'),
                /Loading/,
                'reveal while next series is loading must keep Loading visible',
            );
            assert.equal(
                await page.locator('.volume-card[data-volume]').count(),
                0,
                'reveal while next series is loading must not rebuild previous series cards',
            );

            // Let B return 404; hide and reveal again -> error must remain with zero volume cards.
            releaseSeriesB();
            await page.waitForFunction(() => /Error: Series not found/.test(document.getElementById('catalog-grid')?.textContent || ''));
            await page.evaluate(() => {
                window.__setHidden(true);
                window.__setHidden(false);
            });
            assert.match(
                await page.textContent('#catalog-grid'),
                /Error: Series not found/,
                'reveal after failed navigation must keep error visible',
            );
            assert.equal(
                await page.locator('.volume-card[data-volume]').count(),
                0,
                'reveal after failed navigation must not rebuild previous series cards',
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

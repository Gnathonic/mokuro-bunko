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

        // --- S29: OCR status polling paused on root & hidden tab, admission, races, visibility & history ---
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
                            ocrStatusAdmitted,
                            ocrEpoch,
                            lastAppliedOcrPollId,
                            seriesLoadGeneration,
                            pendingSeriesNav,
                            seriesViewReady,
                        }));
                        throw new Error(`Timeout (${label}): wanted ${n} pending /ocr-status, got ${pendingOcrRoutes.length} (total ocrRequests=${state.ocrRequests}, diag=${JSON.stringify(diag)})`);
                    }
                    await new Promise((r) => {
                        const timer = setTimeout(r, Math.min(remaining, 100));
                        ocrWaiters.push(() => { clearTimeout(timer); r(); });
                    });
                }
            };
            let nextSeriesMode = 'immediate'; // 'immediate' | 'defer' | 'fail'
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
                            pendingSeriesNav,
                            seriesViewReady,
                        }));
                        throw new Error(`Timeout (${label}): wanted ${n} pending /series, got ${pendingSeriesRoutes.length} (total seriesRequests=${state.seriesRequests}, diag=${JSON.stringify(diag)})`);
                    }
                    await new Promise((r) => {
                        const timer = setTimeout(r, Math.min(remaining, 100));
                        seriesWaiters.push(() => { clearTimeout(timer); r(); });
                    });
                }
            };

            // Await a specific wrapped app operation promise (refreshOcrStatus or openSeries) with a deadline.
            async function waitOpSettled(p, listName, index, label) {
                await p.evaluate(async ([name, idx, lbl]) => {
                    const ops = window[name];
                    if (!ops || idx >= ops.length) {
                        throw new Error(`waitOpSettled(${lbl}): missing ${name}[${idx}] (len=${ops ? ops.length : 0})`);
                    }
                    const entry = ops[idx];
                    if (entry.settled) return;
                    let timedOut = false;
                    await Promise.race([
                        entry.promise,
                        new Promise((_, reject) => {
                            window.__realSetTimeout(() => {
                                timedOut = true;
                                reject(new Error(`Timeout waiting for ${name}[${idx}] to settle (${lbl})`));
                            }, 5000);
                        }),
                    ]);
                    if (timedOut) throw new Error(`Timeout (${lbl})`);
                }, [listName, index, label]);
            }

            async function opCount(p, listName) {
                return p.evaluate((name) => window[name].length, listName);
            }

            async function installOpWrappers(p) {
                await p.evaluate(() => {
                    window.__ocrOps = [];
                    window.__seriesOps = [];
                    const origRefresh = window.refreshOcrStatus;
                    window.refreshOcrStatus = function (...args) {
                        const entry = { settled: false, promise: null };
                        const pr = Promise.resolve(origRefresh.apply(this, args)).finally(() => {
                            entry.settled = true;
                        });
                        entry.promise = pr;
                        window.__ocrOps.push(entry);
                        return pr;
                    };
                    const origOpen = window.openSeries;
                    window.openSeries = function (...args) {
                        const entry = { settled: false, promise: null };
                        const pr = Promise.resolve(origOpen.apply(this, args)).finally(() => {
                            entry.settled = true;
                        });
                        entry.promise = pr;
                        window.__seriesOps.push(entry);
                        return pr;
                    };
                });
            }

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
                    if (nextSeriesMode === 'fail') {
                        return route.fulfill({ status: 404, body: '' });
                    }
                    if (nextSeriesMode === 'defer') {
                        const d = deferred();
                        pendingSeriesRoutes.push({ route, name, done: d });
                        notifySeries();
                        const outcome = await d.promise;
                        if (outcome && outcome.status && outcome.status !== 200) {
                            return route.fulfill({ status: outcome.status, body: '' });
                        }
                    }
                    return route.fulfill({ json: { name, volumes: buildStubVolumes(name, 10) } });
                },
            });

            // Save real setTimeout before installing the fake clock so waitOpSettled deadlines use real wall time.
            await page.addInitScript(() => {
                window.__realSetTimeout = window.setTimeout.bind(window);
                let hidden = false;
                Object.defineProperty(document, 'hidden', { get: () => hidden, configurable: true });
                Object.defineProperty(document, 'visibilityState', { get: () => (hidden ? 'hidden' : 'visible'), configurable: true });
                window.__setHidden = (next) => {
                    hidden = next;
                    document.dispatchEvent(new Event('visibilitychange'));
                };
            });
            await page.clock.install({ time: baseNowMs - 100 });
            await page.clock.pauseAt(baseNowMs);

            // 1. Root grid does NOT poll /ocr-status at all (initial load + 10s idle).
            await page.goto('http://localhost/catalog');
            await page.waitForSelector('.volume-card[data-series]');
            await installOpWrappers(page);
            await page.clock.runFor(10_000);
            assert.equal(state.ocrRequests, 0, 'root grid must make zero /ocr-status requests');

            // 2. Open Series A: /series and /ocr-status are requested in parallel.
            nextSeriesMode = 'defer';
            nextOcrMode = 'defer';
            const ocrIdx1 = await opCount(page, '__ocrOps');
            const seriesIdx1 = await opCount(page, '__seriesOps');
            await page.click(`.volume-card[data-series="${seriesA.replace(/"/g, '\\"')}"]`);
            await Promise.all([waitSeriesPending(1, 'step2-series'), waitOcrPending(1, 'step2-ocr')]);
            assert.equal(pendingSeriesRoutes.length, 1, '/series request should be in flight');
            assert.equal(pendingOcrRoutes.length, 1, '/ocr-status must be requested in parallel with /series');

            // Let /ocr-status resolve BEFORE /series: first render immediately shows fresh live badge.
            pendingOcrRoutes.shift().done.resolve({
                active: true,
                series: seriesA,
                volume: 'Volume 02',
                percent: 55,
                eta_seconds: 120,
                updated_at: baseNowSec + 10,
            });
            await waitOpSettled(page, '__ocrOps', ocrIdx1, 'step2-ocr');
            pendingSeriesRoutes.shift().done.resolve();
            await waitOpSettled(page, '__seriesOps', seriesIdx1, 'step2-series');
            assert.equal(
                await page.textContent('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress'),
                'OCR 55% ETA 0:2:00',
            );

            // 2b. Normal visible 2s polling + Finding #4 (uninterrupted visible 503 preserves progress & advancing ETA).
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
            const visibleOcrIdx = await opCount(page, '__ocrOps');
            await page.clock.runFor(2000);
            await waitOpSettled(page, '__ocrOps', visibleOcrIdx, 'step2b-visible-poll');
            assert.equal(state.ocrRequests, reqsBeforeVisiblePoll + 1, 'visible series polls /ocr-status every 2s');
            assert.equal(
                await page.textContent('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress'),
                'OCR 60% ETA 0:1:58',
            );

            // Next poll returns 503 in an uninterrupted visible session; advance 3s (> 2s poll interval):
            // progress percentage MUST stay visible and ETA must advance to 0:1:55 (matches trunk).
            nextOcrMode = 'fail';
            const visFailIdx = await opCount(page, '__ocrOps');
            await page.clock.runFor(2000);
            await waitOpSettled(page, '__ocrOps', visFailIdx, 'step2b-visible-503');
            await page.clock.runFor(1000);
            assert.equal(
                await page.textContent('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress'),
                'OCR 60% ETA 0:1:55',
                'transient visible failure must keep admitted progress and advancing ETA',
            );

            // 2c. Finding #2: A -> hashchange to B while B's /series is held and /ocr-status returns immediately.
            // Grid MUST stay on Loading (A's cards must NOT reappear under B's URL), even across visibility/ETA ticks.
            nextSeriesMode = 'defer';
            nextOcrMode = 'defer';
            const hashSeriesIdx = await opCount(page, '__seriesOps');
            const hashOcrIdx = await opCount(page, '__ocrOps');
            await page.evaluate((b) => {
                window.location.hash = '#' + encodeURIComponent(b);
            }, seriesB);
            await Promise.all([waitSeriesPending(1, 'step2c-seriesB'), waitOcrPending(1, 'step2c-ocrB')]);
            pendingOcrRoutes.shift().done.resolve({ active: false });
            await waitOpSettled(page, '__ocrOps', hashOcrIdx, 'step2c-ocrB-inactive');
            await page.clock.runFor(1000);
            assert.equal(
                await page.locator('.volume-card[data-volume]').count(),
                0,
                'A cards must not repopulate while B series fetch is pending',
            );
            assert.match(await page.textContent('#catalog-grid'), /Loading/);

            // If B's /series fails (404), error message must stay visible across visibility and ETA ticks.
            pendingSeriesRoutes.shift().done.resolve({ status: 404 });
            await waitOpSettled(page, '__seriesOps', hashSeriesIdx, 'step2c-seriesB-404');
            assert.match(await page.textContent('#catalog-grid'), /Error: Series not found/);
            await page.evaluate(() => window.__setHidden(true));
            await page.evaluate(() => window.__setHidden(false));
            await page.clock.runFor(1000);
            assert.match(
                await page.textContent('#catalog-grid'),
                /Error: Series not found/,
                'failed navigation error must remain visible until next navigation',
            );
            assert.equal(await page.locator('.volume-card[data-volume]').count(), 0);

            // 3. Return to root grid: polling pauses (0 requests over 10s), job finishes while on root.
            await page.evaluate(() => showRoot(false));
            await page.waitForSelector('.volume-card[data-series]:not([data-volume])');
            const reqsOnRoot = state.ocrRequests;
            state.ocrStatus = { active: false };
            await page.clock.runFor(10_000);
            assert.equal(state.ocrRequests, reqsOnRoot, 'no /ocr-status requests while on root grid');

            // 3b. Entry admission > 2s old (Finding #4): /ocr-status arrives immediately, /series takes 3s ->
            // pre-arrived sample is > 2s old at entry, so live badge stays absent and a fresh refresh is issued.
            nextSeriesMode = 'defer';
            nextOcrMode = 'defer';
            const staleEntrySeriesIdx = await opCount(page, '__seriesOps');
            const staleEntryOcrIdx = await opCount(page, '__ocrOps');
            await page.click(`.volume-card[data-series="${seriesA.replace(/"/g, '\\"')}"]`);
            await Promise.all([waitSeriesPending(1, 'step3b-series'), waitOcrPending(1, 'step3b-ocr')]);
            pendingOcrRoutes.shift().done.resolve({
                active: true,
                series: seriesA,
                volume: 'Volume 02',
                percent: 44,
                eta_seconds: 100,
                updated_at: baseNowSec + 26,
            });
            await waitOpSettled(page, '__ocrOps', staleEntryOcrIdx, 'step3b-ocr-early');
            await page.clock.runFor(3000); // > 2s before /series returns
            const followUpOcrIdx = await opCount(page, '__ocrOps');
            pendingSeriesRoutes.shift().done.resolve();
            await waitOpSettled(page, '__seriesOps', staleEntrySeriesIdx, 'step3b-series-late');
            await waitOcrPending(1, 'step3b-ocr-followup');
            assert.equal(
                await page.locator('.volume-card__badge--progress').count(),
                0,
                'status sample older than 2s on series entry must not be admitted',
            );
            pendingOcrRoutes.shift().done.resolve({ active: false });
            await waitOpSettled(page, '__ocrOps', followUpOcrIdx, 'step3b-ocr-followup');
            assert.equal(await page.locator('.volume-card__badge--progress').count(), 0);

            // 3c. Re-enter Series A after root pause with /series resolving BEFORE /ocr-status:
            // pre-pause live badge MUST stay absent on first render; non-live badges stay visible.
            await page.evaluate(() => showRoot(false));
            await page.waitForSelector('.volume-card[data-series]:not([data-volume])');
            nextSeriesMode = 'immediate';
            nextOcrMode = 'defer';
            const reenterSeriesIdx = await opCount(page, '__seriesOps');
            const reenterOcrIdx = await opCount(page, '__ocrOps');
            await page.click(`.volume-card[data-series="${seriesA.replace(/"/g, '\\"')}"]`);
            await waitOpSettled(page, '__seriesOps', reenterSeriesIdx, 'step3c-series');
            await waitOcrPending(1, 'step3c-ocr');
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
            assert.equal(await page.locator('.volume-card[data-volume="Volume 04"] .volume-card__badge--failed').count(), 1);
            assert.equal(await page.locator('.volume-card[data-volume="Volume 05"] .volume-card__badge--damage').count(), 1);
            pendingOcrRoutes.shift().done.resolve({ active: false });
            await waitOpSettled(page, '__ocrOps', reenterOcrIdx, 'step3c-ocr-inactive');
            assert.equal(await page.locator('.volume-card__badge--progress').count(), 0);

            // 4. Active job resumes, then tab hides for 10s (0 requests).
            nextOcrMode = 'immediate';
            state.ocrStatus = {
                active: true,
                series: seriesA,
                volume: 'Volume 02',
                percent: 70,
                eta_seconds: 90,
                updated_at: baseNowSec + 31,
            };
            const resumePollIdx = await opCount(page, '__ocrOps');
            await page.clock.runFor(2000);
            await waitOpSettled(page, '__ocrOps', resumePollIdx, 'step4-resume-poll');
            await page.waitForSelector('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress');

            const reqsBeforeHide = state.ocrRequests;
            await page.evaluate(() => window.__setHidden(true));
            await page.clock.runFor(10_000);
            assert.equal(state.ocrRequests, reqsBeforeHide, 'hidden tab must make zero /ocr-status requests');

            // Reveal tab while refresh is deferred -> first visible frame has NO pre-pause live badge!
            nextOcrMode = 'defer';
            const revealOcrIdx = await opCount(page, '__ocrOps');
            await page.evaluate(() => window.__setHidden(false));
            await waitOcrPending(1, 'step4-reveal-ocr');
            assert.equal(
                await page.locator('.volume-card__badge--progress').count(),
                0,
                'first visible frame after hidden-tab pause must not show stale live OCR badge',
            );
            assert.equal(pendingOcrRoutes.length, 1, 'visibility reveal must immediately request /ocr-status');

            // 5. Failed first refresh after a pause keeps live badges absent and retains non-live volume state.
            pendingOcrRoutes.shift().done.resolve({ status: 503 });
            await waitOpSettled(page, '__ocrOps', revealOcrIdx, 'step5-reveal-503');
            assert.equal(await page.locator('.volume-card__badge--progress').count(), 0);
            assert.equal(
                await page.textContent('.volume-card[data-volume="Volume 02"] .volume-card__badge'),
                'OCR pending',
                'non-live state must stay intact on failed post-pause refresh',
            );

            // 6a. Finding #3: Sustained slow in-order polling (each request > 2s overlapping the next poll)
            // must apply every in-order success instead of discarding them.
            const slowPercents = [20, 40, 60, 80];
            const firstSlowIdx = await opCount(page, '__ocrOps');
            await page.clock.runFor(2000); // poll 0 starts
            await waitOcrPending(1, 'step6a-poll0');
            for (let k = 0; k < slowPercents.length; k++) {
                // Next poll starts at +2000ms BEFORE poll k finishes!
                await page.clock.runFor(2000);
                await waitOcrPending(2, `step6a-overlap-${k}`);
                const finishing = pendingOcrRoutes.shift();
                finishing.done.resolve({
                    active: true,
                    series: seriesA,
                    volume: 'Volume 02',
                    percent: slowPercents[k],
                    eta_seconds: 80 - k * 2,
                    updated_at: baseNowSec + 45 + k * 2,
                });
                await waitOpSettled(page, '__ocrOps', firstSlowIdx + k, `step6a-settle-${k}`);
                assert.match(
                    await page.textContent('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress'),
                    new RegExp(`^OCR ${slowPercents[k]}% ETA`),
                    `slow in-order poll ${k} (${slowPercents[k]}%) must apply even while next poll is in flight`,
                );
            }
            // Drain the trailing in-flight poll before next subtest.
            const drainIdx = firstSlowIdx + slowPercents.length;
            pendingOcrRoutes.shift().done.resolve({
                active: true,
                series: seriesA,
                volume: 'Volume 02',
                percent: 82,
                eta_seconds: 70,
                updated_at: baseNowSec + 55,
            });
            await waitOpSettled(page, '__ocrOps', drainIdx, 'step6a-drain');

            // 6b. Finding #3 + #5: Reverse completion order — poll 2 resolves before poll 1, then await poll 1 settling.
            const revIdx1 = await opCount(page, '__ocrOps');
            await page.clock.runFor(2000); // poll #1 (stale 10%)
            await waitOcrPending(1, 'step6b-poll1');
            await page.clock.runFor(2000); // poll #2 (fresh 88%)
            await waitOcrPending(2, 'step6b-poll2');
            const staleReq = pendingOcrRoutes.shift();
            const freshReq = pendingOcrRoutes.shift();
            freshReq.done.resolve({
                active: true,
                series: seriesA,
                volume: 'Volume 02',
                percent: 88,
                eta_seconds: 30,
                updated_at: baseNowSec + 59,
            });
            await waitOpSettled(page, '__ocrOps', revIdx1 + 1, 'step6b-fresh');
            assert.match(
                await page.textContent('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress'),
                /^OCR 88% ETA/,
            );
            staleReq.done.resolve({
                active: true,
                series: seriesA,
                volume: 'Volume 02',
                percent: 10,
                eta_seconds: 999,
                updated_at: baseNowSec + 57,
            });
            await waitOpSettled(page, '__ocrOps', revIdx1, 'step6b-stale');
            assert.match(
                await page.textContent('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress'),
                /^OCR 88% ETA/,
                'stale out-of-order /ocr-status response must be discarded',
            );

            // 6c. Finding #3: Newer 503 must NOT discard an older in-flight success.
            const failNewIdx = await opCount(page, '__ocrOps');
            await page.clock.runFor(2000); // older poll (will succeed 92%)
            await waitOcrPending(1, 'step6c-older');
            await page.clock.runFor(2000); // newer poll (will fail 503 first)
            await waitOcrPending(2, 'step6c-newer');
            const olderSuccessReq = pendingOcrRoutes.shift();
            const newerFailReq = pendingOcrRoutes.shift();
            newerFailReq.done.resolve({ status: 503 });
            await waitOpSettled(page, '__ocrOps', failNewIdx + 1, 'step6c-newer-503');
            olderSuccessReq.done.resolve({
                active: true,
                series: seriesA,
                volume: 'Volume 02',
                percent: 92,
                eta_seconds: 18,
                updated_at: baseNowSec + 63,
            });
            await waitOpSettled(page, '__ocrOps', failNewIdx, 'step6c-older-92');
            assert.match(
                await page.textContent('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress'),
                /^OCR 92% ETA/,
                'older succeeding poll must still apply after a newer poll returned 503',
            );

            // 7. Overlapping openSeries navigation in reverse completion order (awaiting settled app operations).
            await page.evaluate(() => showRoot(false));
            await page.waitForSelector('.volume-card[data-series]:not([data-volume])');
            nextSeriesMode = 'defer';
            nextOcrMode = 'defer';
            const sAOpIdx = await opCount(page, '__seriesOps');
            const oAOpIdx = await opCount(page, '__ocrOps');
            await page.click(`.volume-card[data-series="${seriesA.replace(/"/g, '\\"')}"]`);
            await Promise.all([waitSeriesPending(1, 'step7-seriesA'), waitOcrPending(1, 'step7-ocrA')]);
            const slowSeriesA = pendingSeriesRoutes.shift();
            const slowOcrA = pendingOcrRoutes.shift();

            // Trigger navigation to Series B while A is still in flight (non-blocking launch).
            const sBOpIdx = await opCount(page, '__seriesOps');
            const oBOpIdx = await opCount(page, '__ocrOps');
            await page.evaluate((b) => { void openSeries(b, false); }, seriesB);
            await Promise.all([waitSeriesPending(1, 'step7-seriesB'), waitOcrPending(1, 'step7-ocrB')]);
            const fastSeriesB = pendingSeriesRoutes.shift();
            const fastOcrB = pendingOcrRoutes.shift();

            fastOcrB.done.resolve({
                active: true,
                series: seriesB,
                volume: 'Volume 03',
                percent: 91,
                eta_seconds: 20,
                updated_at: baseNowSec + 63,
            });
            await waitOpSettled(page, '__ocrOps', oBOpIdx, 'step7-ocrB');
            fastSeriesB.done.resolve();
            await waitOpSettled(page, '__seriesOps', sBOpIdx, 'step7-seriesB');
            assert.match(
                await page.textContent('.volume-card[data-volume="Volume 03"] .volume-card__badge--progress'),
                /^OCR 91% ETA/,
            );

            // Release slow Series A routes and await BOTH settled app operations before asserting DOM.
            slowSeriesA.done.resolve();
            slowOcrA.done.resolve({
                active: true,
                series: seriesA,
                volume: 'Volume 02',
                percent: 5,
                eta_seconds: 500,
                updated_at: baseNowSec + 63,
            });
            await Promise.all([
                waitOpSettled(page, '__seriesOps', sAOpIdx, 'step7-seriesA-late'),
                waitOpSettled(page, '__ocrOps', oAOpIdx, 'step7-ocrA-late'),
            ]);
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

            // 8. Finding #7: Forward coalesces popstate + hashchange into ONE /series and ONE /ocr-status request.
            nextSeriesMode = 'immediate';
            nextOcrMode = 'immediate';
            await page.goBack();
            await page.waitForSelector('.volume-card[data-series]:not([data-volume])');
            const seriesReqsBeforeFwd = state.seriesRequests;
            const ocrReqsBeforeFwd = state.ocrRequests;
            nextSeriesMode = 'defer';
            nextOcrMode = 'defer';
            const fwdSeriesIdx = await opCount(page, '__seriesOps');
            const fwdOcrIdx = await opCount(page, '__ocrOps');
            await page.goForward();
            await Promise.all([waitSeriesPending(1, 'step8-fwd-series'), waitOcrPending(1, 'step8-fwd-ocr')]);
            // Flush a turn so any duplicate hashchange event would have fired too.
            await page.evaluate(() => new Promise((r) => window.__realSetTimeout(r, 20)));
            assert.equal(
                state.seriesRequests - seriesReqsBeforeFwd,
                1,
                'Forward must coalesce popstate + hashchange into one /series request',
            );
            assert.equal(
                state.ocrRequests - ocrReqsBeforeFwd,
                1,
                'Forward must coalesce popstate + hashchange into one /ocr-status request',
            );
            pendingOcrRoutes.shift().done.resolve({
                active: true,
                series: seriesB,
                volume: 'Volume 03',
                percent: 93,
                eta_seconds: 15,
                updated_at: baseNowSec + 63,
            });
            await waitOpSettled(page, '__ocrOps', fwdOcrIdx, 'step8-fwd-ocr');
            pendingSeriesRoutes.shift().done.resolve();
            await waitOpSettled(page, '__seriesOps', fwdSeriesIdx, 'step8-fwd-series');
            assert.match(
                await page.textContent('.volume-card[data-volume="Volume 03"] .volume-card__badge--progress'),
                /^OCR 93% ETA/,
            );

            // 9. Finding #6 (part b): Visible root-to-series load -> hide then reveal before /series finishes
            // must immediately send a fresh /ocr-status request for the pending navigation.
            await page.evaluate(() => showRoot(false));
            await page.waitForSelector('.volume-card[data-series]:not([data-volume])');
            nextSeriesMode = 'defer';
            nextOcrMode = 'defer';
            const hrSeriesIdx = await opCount(page, '__seriesOps');
            const hrOcr1Idx = await opCount(page, '__ocrOps');
            await page.click(`.volume-card[data-series="${seriesA.replace(/"/g, '\\"')}"]`);
            await Promise.all([waitSeriesPending(1, 'step9-series'), waitOcrPending(1, 'step9-ocr1')]);
            const preHideOcr = pendingOcrRoutes.shift();
            await page.evaluate(() => window.__setHidden(true));
            const hrOcr2Idx = await opCount(page, '__ocrOps');
            await page.evaluate(() => window.__setHidden(false));
            await waitOcrPending(1, 'step9-ocr2-after-reveal');
            const postRevealOcr = pendingOcrRoutes.shift();
            // Pre-hide response must be discarded; post-reveal response must be admitted on entry.
            preHideOcr.done.resolve({
                active: true,
                series: seriesA,
                volume: 'Volume 02',
                percent: 11,
                eta_seconds: 400,
                updated_at: baseNowSec + 63,
            });
            await waitOpSettled(page, '__ocrOps', hrOcr1Idx, 'step9-ocr1-discarded');
            postRevealOcr.done.resolve({
                active: true,
                series: seriesA,
                volume: 'Volume 02',
                percent: 77,
                eta_seconds: 45,
                updated_at: baseNowSec + 63,
            });
            await waitOpSettled(page, '__ocrOps', hrOcr2Idx, 'step9-ocr2-admitted');
            pendingSeriesRoutes.shift().done.resolve();
            await waitOpSettled(page, '__seriesOps', hrSeriesIdx, 'step9-series-done');
            assert.match(
                await page.textContent('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress'),
                /^OCR 77% ETA/,
                'reveal during series load must issue and admit a fresh status request',
            );

            assert.deepEqual(errors, [], 'no page errors');
            await context.close();
        }

        // --- S29 Finding #6 (part a): Direct series link opened in hidden tab, revealed before /series returns ---
        {
            const baseNowMs = 1_700_000_000_000;
            const baseNowSec = Math.floor(baseNowMs / 1000);
            const seriesA = largeLibrary[0].name;
            let releaseSeries = null;
            const seriesGate = new Promise((r) => { releaseSeries = r; });
            let seriesInFlightResolve = null;
            const seriesInFlight = new Promise((r) => { seriesInFlightResolve = r; });

            const { context, page, errors, state } = await createStubContext(browser, REPO_WEB, {
                seriesList: largeLibrary.slice(0, 10),
                volumeCount: 6,
                initialOcrStatus: {
                    active: true,
                    series: seriesA,
                    volume: 'Volume 02',
                    percent: 68,
                    eta_seconds: 50,
                    updated_at: baseNowSec,
                },
                seriesHandler: async (route, name) => {
                    seriesInFlightResolve();
                    await seriesGate;
                    return route.fulfill({ json: { name, volumes: buildStubVolumes(name, 6) } });
                },
            });

            await page.addInitScript(() => {
                let hidden = true;
                Object.defineProperty(document, 'hidden', { get: () => hidden, configurable: true });
                Object.defineProperty(document, 'visibilityState', { get: () => (hidden ? 'hidden' : 'visible'), configurable: true });
                window.__setHidden = (next) => {
                    hidden = next;
                    document.dispatchEvent(new Event('visibilitychange'));
                };
            });
            await page.clock.install({ time: baseNowMs - 100 });
            await page.clock.pauseAt(baseNowMs);

            await page.goto('http://localhost/catalog/#' + encodeURIComponent(seriesA));
            await seriesInFlight;
            assert.equal(state.ocrRequests, 0, 'hidden direct series link must not request /ocr-status while hidden');

            // Reveal tab BEFORE /series returns -> must immediately request /ocr-status (not wait 2s!).
            const revealStatusResp = page.waitForResponse((r) => r.url().includes('/catalog/api/ocr-status'));
            await page.evaluate(() => window.__setHidden(false));
            await revealStatusResp;
            assert.equal(state.ocrRequests, 1, 'revealing a tab during direct series load must immediately request /ocr-status');

            releaseSeries();
            await page.waitForSelector('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress');
            assert.equal(
                await page.textContent('.volume-card[data-volume="Volume 02"] .volume-card__badge--progress'),
                'OCR 68% ETA 0:0:50',
                'direct link revealed during load must show fresh status immediately on render',
            );
            assert.equal(state.ocrRequests, 1, 'ordinary reveal during load must not duplicate /ocr-status request');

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

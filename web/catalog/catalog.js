// Catalog JavaScript

const API_BASE = 'catalog/api';

// State
let series = [];
let filtered = [];
let currentView = 'root'; // 'root' or 'series'
let currentSeries = null;
let currentVolumes = [];
let filteredVolumes = [];
let readerUrl = 'https://reader.mokuro.app';
let serverReaderUrl = 'https://reader.mokuro.app';
const OCR_POLL_INTERVAL_MS = 2000;
let ocrStatus = { active: false };
let ocrStatusTimer = null;
let ocrEtaTickTimer = null;
let lastOcrStatusReceivedAtMs = 0;
let ocrStatusAdmitted = false;
let ocrStatusPendingArrivalAtMs = 0;
let ocrEpoch = 0;
let nextOcrPollId = 0;
let lastAppliedOcrPollId = 0;
let seriesLoadGeneration = 0;
let pendingSeriesNav = null;
let seriesViewReady = false;
// Root-view state, preserved across a series visit and restored on the way back.
let rootSearchQuery = '';
let rootScrollY = 0;
// Precomputed per-item lowercase search fields, invalidated whenever the backing list reloads.
let seriesSearchTerms = new Map();
let volumeSearchNames = new Map();
// Retained root series card nodes, bounded to the current series list and title preference.
let rootCardCache = new Map();
let rootCardCachePref = null;
// Failed cover <img> nodes on cached root cards so reuse retries broken covers without touching healthy ones.
const failedCoverImages = new WeakSet();

// DOM
const grid = document.getElementById('catalog-grid');

// One listener for every card: the names ride in data-* attributes, which the
// browser hands back verbatim, so no name is ever parsed as script.
grid.addEventListener('click', (event) => {
    const card = event.target.closest('.volume-card');
    if (!card || !grid.contains(card)) return;
    const { series, volume, cover } = card.dataset;
    if (volume !== undefined) {
        openVolume(series, volume, cover);
    } else if (series !== undefined) {
        openSeries(series);
    }
});
// Capturing listener because <img> error events do not bubble.
grid.addEventListener('error', (event) => {
    const target = event.target;
    if (target && target.tagName === 'IMG' && target.closest('.volume-card__cover')) {
        failedCoverImages.add(target);
    }
}, true);
const empty = document.getElementById('catalog-empty');
const search = document.getElementById('search');
const breadcrumb = document.getElementById('breadcrumb');
const headerNav = document.getElementById('header-nav');

document.addEventListener('DOMContentLoaded', () => {
    updateNav();
    initTitleLang();
    initSortMode();
    initDamagedFilter();
    loadCatalog();
    startEtaTicker();
    document.addEventListener('visibilitychange', () => {
        if (document.hidden) {
            pauseOcrStatus();
            if (pendingSeriesNav) {
                pendingSeriesNav.statusRequested = false;
            }
            if (seriesViewReady && currentView === 'series') {
                updateVolumeOcrBadges();
            }
        } else if (pendingSeriesNav) {
            if (!pendingSeriesNav.statusRequested) {
                pendingSeriesNav.statusRequested = true;
                refreshOcrStatus(pendingSeriesNav.navGen);
            }
        } else if (seriesViewReady && currentView === 'series') {
            updateVolumeOcrBadges();
            refreshOcrStatus();
            startOcrStatusPolling();
        }
    });
    search.addEventListener('input', () => {
        const query = search.value.toLowerCase().trim();
        if (currentView === 'root') {
            filterSeries(query);
        } else {
            filterVolumes(query);
        }
    });

    // Handle browser back/forward
    window.addEventListener('popstate', (e) => {
        if (e.state && e.state.series) {
            openSeries(e.state.series, true);
        } else {
            const hashSeries = getSeriesFromHash();
            if (hashSeries) {
                openSeries(hashSeries, true);
            } else {
                showRoot(true);
            }
        }
    });

    // Handle direct hash navigation (including pasted URLs).
    window.addEventListener('hashchange', () => {
        const hashSeries = getSeriesFromHash();
        if (!hashSeries) {
            showRoot(true);
            return;
        }
        if (seriesViewReady && currentView === 'series' && currentSeries && currentSeries.name === hashSeries) {
            return;
        }
        openSeries(hashSeries, true);
    });
});

// --- Series title language -------------------------------------------------

const TITLE_PREF_KEY = 'mokuro_catalog_title_lang';
// Each option is a progression, not a single language: fall through the chain,
// ending at the folder name. Default is the Native progression.
const TITLE_PROGRESSIONS = {
    native: ['native', 'romaji', 'english'],
    english: ['english', 'romaji', 'native'],
    folder: [],
};
const titleCollator = new Intl.Collator(undefined, { numeric: true, sensitivity: 'base' });

function getTitlePref() {
    const value = localStorage.getItem(TITLE_PREF_KEY);
    return Object.prototype.hasOwnProperty.call(TITLE_PROGRESSIONS, value) ? value : 'native';
}

// Mirrors the reader's tag rules: one pair of surrounding brackets is
// stripped before wrapping, and the tag is appended ONLY when the base is an
// alt title — folder names already carry the tag, so appending would double it.
const BRACKET_PAIRS = [['(', ')'], ['[', ']'], ['（', '）'], ['【', '】']];

function stripOuterBracketPair(value) {
    for (const [open, close] of BRACKET_PAIRS) {
        if (value.startsWith(open) && value.endsWith(close) && value.length > open.length) {
            return value.slice(open.length, value.length - close.length).trim();
        }
    }
    return value;
}

function withSeriesTag(base, tag) {
    const raw = (tag || '').trim();
    if (!raw) return base;
    const stripped = stripOuterBracketPair(raw);
    return stripped ? base + ' (' + stripped + ')' : base;
}

function displayTitleWithChain(s, chain) {
    if (s.titles) {
        for (const lang of chain) {
            if (s.titles[lang]) return withSeriesTag(s.titles[lang], s.tag);
        }
    }
    return s.name;
}

function displayTitle(s) {
    return displayTitleWithChain(s, TITLE_PROGRESSIONS[getTitlePref()]);
}

function displayTitleForName(name) {
    const entry = series.find(s => s.name === name);
    return entry ? displayTitle(entry) : name;
}

// --- View-dependent toolbar ------------------------------------------------

// Search, sort and the genre chips act on the SERIES GRID; inside a series
// they are dead weight, so they hide there (the title-language select stays —
// it drives the breadcrumb).
function updateToolbarForView() {
    const inRoot = currentView === 'root';
    const searchBar = document.querySelector('.catalog-toolbar .search-bar');
    if (searchBar) searchBar.style.display = inRoot ? '' : 'none';
    const sort = document.getElementById('sort-mode');
    if (sort) sort.style.display = inRoot ? '' : 'none';
    const chips = document.getElementById('genre-chips');
    if (chips && !inRoot) chips.style.display = 'none';
    if (inRoot) renderGenreChips();
    renderDamagedFilter();
}

// --- Genre filter -----------------------------------------------------------

let activeGenre = null;
// Root-view toggle: show only series holding at least one damaged volume.
let damagedOnly = false;

// --- Damaged volumes -------------------------------------------------------

// A volume is damaged when its `.mokuro` references pages the archive does not
// contain (bunko compiles the count into series.json using the reader's own
// matching rules). A volume bunko could not check carries no count at all and
// is never reported here — "unknown" must not read as "broken".
function seriesDamagedVolumes(s) {
    return typeof s.damaged_volumes === 'number' ? s.damaged_volumes : 0;
}

function seriesMissingPages(s) {
    return typeof s.missing_pages === 'number' ? s.missing_pages : 0;
}

function damagedSeriesCount() {
    return series.filter(s => seriesDamagedVolumes(s) > 0).length;
}

function plural(count, noun) {
    return count + ' ' + noun + (count === 1 ? '' : 's');
}

// The filter only appears when the library actually has damage: an always-on
// control for a condition nobody has is just noise in the toolbar.
function renderDamagedFilter() {
    const host = document.getElementById('catalog-filters');
    const button = document.getElementById('damaged-filter');
    if (!host || !button) return;
    const count = currentView === 'root' ? damagedSeriesCount() : 0;
    if (count === 0) {
        host.style.display = 'none';
        return;
    }
    host.style.display = '';
    button.className = 'genre-chip genre-chip--damage' + (damagedOnly ? ' genre-chip--active' : '');
    button.innerHTML = '\u26a0 Missing pages <span class="genre-chip__count">' + count + '</span>';
}

function initDamagedFilter() {
    const button = document.getElementById('damaged-filter');
    if (!button) return;
    button.addEventListener('click', () => {
        damagedOnly = !damagedOnly;
        renderDamagedFilter();
        filterSeries(search.value.toLowerCase().trim());
    });
}

function seriesGenres(s) {
    return (s.community && Array.isArray(s.community.genres)) ? s.community.genres : [];
}

function renderGenreChips() {
    const host = document.getElementById('genre-chips');
    if (!host) return;
    if (currentView !== 'root') {
        host.style.display = 'none';
        return;
    }
    const counts = new Map();
    series.forEach(s => seriesGenres(s).forEach(g => counts.set(g, (counts.get(g) || 0) + 1)));
    if (counts.size === 0) {
        host.innerHTML = '';
        host.style.display = 'none';
        return;
    }
    host.style.display = '';
    const genres = [...counts.keys()].sort((a, b) => (counts.get(b) - counts.get(a)) || a.localeCompare(b));
    host.innerHTML = genres.map(g => {
        const active = g === activeGenre ? ' genre-chip--active' : '';
        return '<button class="genre-chip' + active + '" data-genre="' + escapeAttr(g) + '">'
            + escapeHtml(g) + ' <span class="genre-chip__count">' + counts.get(g) + '</span></button>';
    }).join('');
    host.querySelectorAll('.genre-chip').forEach(chip => {
        chip.addEventListener('click', () => {
            const genre = chip.dataset.genre;
            activeGenre = activeGenre === genre ? null : genre;
            renderGenreChips();
            filterSeries(search.value.toLowerCase().trim());
        });
    });
}

// --- Sorting ----------------------------------------------------------------

const SORT_PREF_KEY = 'mokuro_catalog_sort';
const SORT_MODES = ['title', 'popular', 'newest', 'densest', 'rating'];

function getSortPref() {
    let value = null;
    try {
        value = localStorage.getItem(SORT_PREF_KEY);
    } catch (_) { /* private mode: the default */ }
    return SORT_MODES.includes(value) ? value : 'title';
}

// "Popular" ranks series by whole downloads over the last 30 days. The server
// sends only each series' place (`popular_rank`, 1 = the most downloaded), and
// only while it keeps analytics: without any rank the option is not offered and
// a saved "popular" sorts by title (the choice is kept for when ranks return).
function hasPopularRanks() {
    return series.some(s => Number.isInteger(s.popular_rank));
}

function sortMode() {
    const mode = getSortPref();
    return mode === 'popular' && !hasPopularRanks() ? 'title' : mode;
}

function syncPopularOption() {
    const select = document.getElementById('sort-mode');
    if (!select) return;
    let option = select.querySelector('option[value="popular"]');
    if (hasPopularRanks()) {
        if (!option) {
            option = document.createElement('option');
            option.value = 'popular';
            option.textContent = 'Popular';
            select.insertBefore(option, select.options[1] || null);
        }
    } else if (option) {
        option.remove();
    }
    select.value = sortMode();
}

function seriesDensity(s) {
    if (!s.total_pages || !s.total_chars) return 0;
    return s.total_chars / s.total_pages;
}

function sortSeries() {
    // Cache display titles once before sorting instead of reading localStorage inside O(N log N) comparisons.
    const chain = TITLE_PROGRESSIONS[getTitlePref()];
    const titleOf = new Map();
    for (const s of series) {
        titleOf.set(s, displayTitleWithChain(s, chain));
    }
    const byTitle = (a, b) => titleCollator.compare(titleOf.get(a), titleOf.get(b));
    const mode = sortMode();
    if (mode === 'popular') {
        // Ranked series first, by rank; equal ranks and the unranked by title.
        const rank = s => (Number.isInteger(s.popular_rank) && s.popular_rank > 0) ? s.popular_rank : Infinity;
        series.sort((a, b) => {
            const ra = rank(a);
            const rb = rank(b);
            if (ra !== rb) return ra < rb ? -1 : 1;
            return byTitle(a, b);
        });
    } else if (mode === 'newest') {
        series.sort((a, b) =>
            ((b.latest_volume_modified || 0) - (a.latest_volume_modified || 0)) || byTitle(a, b));
    } else if (mode === 'rating') {
        const score = s => (s.community && typeof s.community.score === 'number') ? s.community.score : -1;
        series.sort((a, b) => (score(b) - score(a)) || byTitle(a, b));
    } else if (mode === 'densest') {
        series.sort((a, b) => (seriesDensity(b) - seriesDensity(a)) || byTitle(a, b));
    } else {
        series.sort(byTitle);
    }
}

function initTitleLang() {
    const select = document.getElementById('title-lang');
    if (!select) return;
    select.value = getTitlePref();
    select.addEventListener('change', () => {
        try {
            localStorage.setItem(TITLE_PREF_KEY, select.value);
        } catch (_) { /* private mode: preference just won't persist */ }
        sortSeries();
        if (currentView === 'root') {
            filterSeries(search.value.toLowerCase().trim());
        } else {
            renderBreadcrumb();
        }
    });
}

function initSortMode() {
    const select = document.getElementById('sort-mode');
    if (!select) return;
    select.value = getSortPref();
    select.addEventListener('change', () => {
        try {
            localStorage.setItem(SORT_PREF_KEY, select.value);
        } catch (_) { /* private mode: preference just won't persist */ }
        sortSeries();
        if (currentView === 'root') {
            filterSeries(search.value.toLowerCase().trim());
        }
    });
}

function getSessionUser() {
    const userStr = sessionStorage.getItem('mokuro_user');
    if (!userStr) return null;
    try {
        return JSON.parse(userStr);
    } catch (_) {
        return null;
    }
}

async function updateNav() {
    if (!headerNav) return;
    if (window.renderMokuroHeaderNav) {
        await window.renderMokuroHeaderNav('catalog');
    }
}

async function logout() {
    await window.mokuroAuth.signOut();
    window.location.href = './';
}

// Load root catalog
async function loadCatalog() {
    try {
        // Fetch config and library in parallel; /ocr-status is fetched on entering a visible series.
        const [configRes, libraryRes] = await Promise.all([
            fetch(API_BASE + '/config'),
            fetch(API_BASE + '/library'),
        ]);
        const config = await configRes.json();
        const data = await libraryRes.json();
        serverReaderUrl = config.reader_url || serverReaderUrl;
        // User override from localStorage takes priority
        const userOverride = localStorage.getItem('mokuro_reader_url');
        readerUrl = userOverride || serverReaderUrl;
        series = data.series || [];
        rebuildSeriesSearchIndex();
        invalidateRootCardCache();
        syncPopularOption();
        sortSeries();
        filtered = series;
        renderGenreChips();
        const hashSeries = getSeriesFromHash();
        if (hashSeries) {
            await openSeries(hashSeries, true);
        } else {
            updateToolbarForView();
            renderRoot();
        }
        initReaderSettings();
    } catch (err) {
        grid.innerHTML = '<div class="loading">Error loading catalog: ' + escapeHtml(err.message) + '</div>';
    }
}

function hasAdmittedOcrStatus() {
    return ocrStatusAdmitted && !document.hidden && seriesViewReady && currentView === 'series';
}

function stopOcrStatusPolling() {
    if (ocrStatusTimer) {
        clearInterval(ocrStatusTimer);
        ocrStatusTimer = null;
    }
}

function pauseOcrStatus() {
    stopOcrStatusPolling();
    ocrEpoch++;
    lastAppliedOcrPollId = 0;
    ocrStatusAdmitted = false;
    ocrStatusPendingArrivalAtMs = 0;
}

function startOcrStatusPolling() {
    stopOcrStatusPolling();
    if (document.hidden || !seriesViewReady || currentView !== 'series') return;
    ocrStatusTimer = setInterval(() => {
        refreshOcrStatus();
    }, OCR_POLL_INTERVAL_MS);
}

function startEtaTicker() {
    if (ocrEtaTickTimer) clearInterval(ocrEtaTickTimer);
    ocrEtaTickTimer = setInterval(() => {
        if (!document.hidden && seriesViewReady && currentView === 'series' && ocrStatusAdmitted && ocrStatus && ocrStatus.active) {
            updateVolumeOcrBadges();
        }
    }, 1000);
}

async function refreshOcrStatus(expectedNavGen) {
    if (document.hidden) return;
    if (expectedNavGen === undefined && (!seriesViewReady || currentView !== 'series')) return;
    const epoch = ocrEpoch;
    const pollId = ++nextOcrPollId;
    const navGen = expectedNavGen !== undefined ? expectedNavGen : seriesLoadGeneration;
    try {
        const response = await fetch(API_BASE + '/ocr-status');
        if (!response.ok) return;
        const nextStatus = await response.json();
        if (epoch !== ocrEpoch || navGen !== seriesLoadGeneration || document.hidden) {
            return;
        }
        if (expectedNavGen === undefined && (!seriesViewReady || currentView !== 'series')) {
            return;
        }
        if (pollId < lastAppliedOcrPollId) {
            return;
        }
        lastAppliedOcrPollId = pollId;
        ocrStatus = nextStatus;
        lastOcrStatusReceivedAtMs = Date.now();
        if (seriesViewReady && currentView === 'series' && !pendingSeriesNav) {
            ocrStatusAdmitted = true;
            ocrStatusPendingArrivalAtMs = 0;
            updateVolumeOcrBadges();
        } else {
            ocrStatusPendingArrivalAtMs = lastOcrStatusReceivedAtMs;
        }
    } catch (_) {
        // Ignore transient polling errors; admitted visible state and non-live volume state remain intact.
    }
}

function getSeriesFromHash() {
    if (!window.location.hash || window.location.hash.length < 2) return null;
    const raw = window.location.hash.slice(1);
    try {
        return decodeURIComponent(raw);
    } catch (_) {
        // Fallback for malformed hashes: treat as literal.
        return raw;
    }
}

function buildSeriesSearchFields(s) {
    const terms = [s.name.toLowerCase()];
    if (s.titles) {
        const values = Object.values(s.titles);
        for (let i = 0; i < values.length; i++) {
            terms.push(String(values[i]).toLowerCase());
        }
    }
    if (s.tag) {
        terms.push(s.tag.toLowerCase());
    }
    const genres = seriesGenres(s);
    for (let i = 0; i < genres.length; i++) {
        terms.push(genres[i].toLowerCase());
    }
    return terms;
}

function rebuildSeriesSearchIndex() {
    seriesSearchTerms = new Map();
    for (let i = 0; i < series.length; i++) {
        seriesSearchTerms.set(series[i], buildSeriesSearchFields(series[i]));
    }
}

function invalidateRootCardCache() {
    rootCardCache.clear();
    rootCardCachePref = null;
}

function seriesMatchesQuery(s, query) {
    if (!query) return true;
    let terms = seriesSearchTerms.get(s);
    if (!terms) {
        terms = buildSeriesSearchFields(s);
        seriesSearchTerms.set(s, terms);
    }
    for (let i = 0; i < terms.length; i++) {
        if (terms[i].includes(query)) return true;
    }
    return false;
}

// Filter series (root view) — matches the folder name and every known title
function filterSeries(query) {
    const out = [];
    for (let i = 0; i < series.length; i++) {
        const s = series[i];
        if (!seriesMatchesQuery(s, query)) continue;
        if (activeGenre && !seriesGenres(s).includes(activeGenre)) continue;
        if (damagedOnly && seriesDamagedVolumes(s) <= 0) continue;
        out.push(s);
    }
    filtered = out;
    renderRoot();
}

// Filter volumes (series view)
function filterVolumes(query) {
    if (!query) {
        filteredVolumes = currentVolumes;
    } else {
        const out = [];
        for (let i = 0; i < currentVolumes.length; i++) {
            const v = currentVolumes[i];
            let lower = volumeSearchNames.get(v);
            if (lower === undefined) {
                lower = v.name.toLowerCase();
                volumeSearchNames.set(v, lower);
            }
            if (lower.includes(query)) out.push(v);
        }
        filteredVolumes = out;
    }
    renderVolumes();
}

// Show root view, restoring the search, active filter and scroll position
// the user left behind when they opened a series.
function showRoot(fromPopState) {
    seriesLoadGeneration++;
    pendingSeriesNav = null;
    seriesViewReady = false;
    pauseOcrStatus();
    currentView = 'root';
    currentSeries = null;
    search.value = rootSearchQuery;
    search.placeholder = 'Search library...';
    renderBreadcrumb();
    updateToolbarForView();
    filterSeries(rootSearchQuery.toLowerCase().trim());
    window.scrollTo(0, rootScrollY);
    if (!fromPopState) {
        // The page's own path, never another depth: the relative <base> must keep
        // naming the mount root.
        history.pushState(null, '', window.location.pathname + window.location.search);
    }
}

// Open a series
async function openSeries(seriesName, fromPopState) {
    // Coalesce back-to-back popstate + hashchange for the same pending navigation.
    if (fromPopState && pendingSeriesNav && pendingSeriesNav.name === seriesName) {
        return;
    }
    if (currentView === 'root' && !pendingSeriesNav) {
        rootSearchQuery = search.value;
        rootScrollY = window.scrollY;
    }
    const navGen = ++seriesLoadGeneration;
    seriesViewReady = false;
    pendingSeriesNav = { name: seriesName, navGen, statusRequested: false };
    pauseOcrStatus();
    grid.innerHTML = '<div class="loading">Loading...</div>';
    empty.style.display = 'none';

    if (!document.hidden) {
        pendingSeriesNav.statusRequested = true;
        refreshOcrStatus(navGen);
    }

    try {
        const response = await fetch(API_BASE + '/series?name=' + encodeURIComponent(seriesName));
        if (navGen !== seriesLoadGeneration) return;
        if (!response.ok) {
            throw new Error('Series not found');
        }
        const data = await response.json();
        if (navGen !== seriesLoadGeneration) return;

        const hadStatusRequest = pendingSeriesNav && pendingSeriesNav.statusRequested;
        pendingSeriesNav = null;
        currentView = 'series';
        currentSeries = data;
        currentVolumes = data.volumes || [];
        volumeSearchNames = new Map();
        for (let i = 0; i < currentVolumes.length; i++) {
            volumeSearchNames.set(currentVolumes[i], currentVolumes[i].name.toLowerCase());
        }
        filteredVolumes = currentVolumes;
        seriesViewReady = true;

        let needsRefresh = false;
        if (!document.hidden) {
            if (ocrStatusPendingArrivalAtMs > 0) {
                if ((Date.now() - ocrStatusPendingArrivalAtMs) <= OCR_POLL_INTERVAL_MS) {
                    ocrStatusAdmitted = true;
                } else {
                    ocrStatusAdmitted = false;
                    needsRefresh = true;
                }
                ocrStatusPendingArrivalAtMs = 0;
            } else if (!hadStatusRequest) {
                needsRefresh = true;
            }
        } else {
            ocrStatusAdmitted = false;
            ocrStatusPendingArrivalAtMs = 0;
        }

        renderBreadcrumb();
        updateToolbarForView();
        window.scrollTo(0, 0);
        renderVolumes();
        if (!document.hidden) {
            if (needsRefresh) {
                refreshOcrStatus(navGen);
            }
            startOcrStatusPolling();
        }

        if (!fromPopState) {
            history.pushState({ series: seriesName }, '', window.location.pathname + window.location.search + '#' + encodeURIComponent(seriesName));
        }
    } catch (err) {
        if (navGen !== seriesLoadGeneration) return;
        pendingSeriesNav = null;
        seriesViewReady = false;
        pauseOcrStatus();
        grid.innerHTML = '<div class="loading">Error: ' + escapeHtml(err.message) + '</div>';
    }
}

// Breadcrumb
function renderBreadcrumb() {
    if (currentView === 'root') {
        breadcrumb.innerHTML =
            '<span class="catalog-breadcrumb__item catalog-breadcrumb__item--active">Catalog</span>';
    } else {
        breadcrumb.innerHTML =
            '<a href="#" class="catalog-breadcrumb__item catalog-breadcrumb__link" onclick="showRoot(); return false;">Catalog</a>' +
            '<span class="catalog-breadcrumb__sep">/</span>' +
            '<span class="catalog-breadcrumb__item catalog-breadcrumb__item--active">' + escapeHtml(displayTitleForName(currentSeries.name)) + '</span>';
    }
}

function renderSeriesCardHtml(s, chain) {
    const volumeCount = s.volume_count || 0;
    const hasMultiple = volumeCount > 1;
    const coverUrl = s.cover ? (API_BASE + '/cover?path=' + encodeURIComponent(s.cover)) : null;
    const stackedClass = hasMultiple ? 'volume-card__cover--stacked' : '';
    const title = displayTitleWithChain(s, chain);
    const score = (s.community && typeof s.community.score === 'number') ? s.community.score : null;
    const scoreBadge = score !== null
        ? ' · ★ ' + (Math.round(score) / 10).toFixed(1)
        : '';
    const damagedVolumes = seriesDamagedVolumes(s);
    const damageBadge = damagedVolumes > 0
        ? '<span class="volume-card__badge volume-card__badge--damage" title="'
            + escapeAttr(plural(seriesMissingPages(s), 'page') + ' missing')
            + '">\u26a0 ' + plural(damagedVolumes, 'volume') + ' incomplete</span>'
        : '';

    return '<div class="volume-card" data-series="' + escapeAttr(s.name) + '">' +
        '<div class="volume-card__cover ' + stackedClass + '">' + coverImg(coverUrl, title) + '</div>' +
        '<div class="volume-card__info">' +
        '<div class="volume-card__title">' + escapeHtml(title) + '</div>' +
        '<div class="volume-card__count">' + volumeCount + ' volume' + (volumeCount !== 1 ? 's' : '') + scoreBadge + '</div>' +
        damageBadge +
        '</div></div>';
}

function reconcileRootGrid(nextNodes, nextSet) {
    const curChildren = grid.children;
    if (curChildren.length === nextNodes.length) {
        let same = true;
        for (let i = 0; i < nextNodes.length; i++) {
            if (curChildren[i] !== nextNodes[i]) {
                same = false;
                break;
            }
        }
        if (same) return;
    }

    // If the grid does not currently hold root series cards (empty, loading, or volume cards),
    // swap in all cached/new cards in one fragment operation.
    if (curChildren.length === 0
        || !curChildren[0].classList.contains('volume-card')
        || curChildren[0].dataset.volume !== undefined) {
        const frag = document.createDocumentFragment();
        for (let i = 0; i < nextNodes.length; i++) {
            frag.appendChild(nextNodes[i]);
        }
        grid.replaceChildren(frag);
        return;
    }

    // Remove cards that no longer match while leaving surviving cards attached.
    let child = grid.firstElementChild;
    while (child) {
        const next = child.nextElementSibling;
        if (!nextSet.has(child)) {
            child.remove();
        }
        child = next;
    }

    if (!grid.firstElementChild) {
        const frag = document.createDocumentFragment();
        for (let i = 0; i < nextNodes.length; i++) {
            frag.appendChild(nextNodes[i]);
        }
        grid.appendChild(frag);
        return;
    }

    // Sync order in place, batching runs of newly attached cards into a DocumentFragment.
    let cursor = grid.firstElementChild;
    let i = 0;
    while (i < nextNodes.length) {
        const node = nextNodes[i];
        if (node === cursor) {
            cursor = cursor.nextElementSibling;
            i++;
        } else if (!node.isConnected) {
            const frag = document.createDocumentFragment();
            while (i < nextNodes.length && nextNodes[i] !== cursor && !nextNodes[i].isConnected) {
                frag.appendChild(nextNodes[i]);
                i++;
            }
            grid.insertBefore(frag, cursor);
        } else {
            grid.insertBefore(node, cursor);
            i++;
        }
    }
}

function retryFailedCoverImage(card) {
    const img = card.querySelector('.volume-card__cover img');
    if (!img || !failedCoverImages.has(img)) return;
    failedCoverImages.delete(img);
    const fresh = document.createElement('img');
    const src = img.getAttribute('src');
    if (src !== null) fresh.setAttribute('src', src);
    fresh.setAttribute('alt', img.getAttribute('alt') || '');
    const loading = img.getAttribute('loading');
    if (loading !== null) fresh.setAttribute('loading', loading);
    img.replaceWith(fresh);
}

// Render root (series grid)
function renderRoot() {
    if (filtered.length === 0) {
        grid.replaceChildren();
        empty.style.display = 'block';
        return;
    }

    empty.style.display = 'none';
    const pref = getTitlePref();
    const chain = TITLE_PROGRESSIONS[pref];
    if (rootCardCachePref !== pref) {
        rootCardCache.clear();
        rootCardCachePref = pref;
    }
    if (rootCardCache.size > series.length) {
        const validNames = new Set();
        for (let i = 0; i < series.length; i++) validNames.add(series[i].name);
        for (const key of rootCardCache.keys()) {
            if (!validNames.has(key)) rootCardCache.delete(key);
        }
    }

    if (rootCardCache.size === 0) {
        const htmlParts = new Array(filtered.length);
        const metas = new Array(filtered.length);
        for (let i = 0; i < filtered.length; i++) {
            const s = filtered[i];
            const title = displayTitleWithChain(s, chain);
            const volumeCount = s.volume_count || 0;
            const cover = s.cover || null;
            const score = (s.community && typeof s.community.score === 'number') ? s.community.score : null;
            const damagedVolumes = seriesDamagedVolumes(s);
            const missingPages = damagedVolumes > 0 ? seriesMissingPages(s) : 0;
            metas[i] = { name: s.name, title, volumeCount, cover, score, damagedVolumes, missingPages };
            htmlParts[i] = renderSeriesCardHtml(s, chain);
        }
        grid.innerHTML = htmlParts.join('');
        const children = grid.children;
        for (let i = 0; i < metas.length && i < children.length; i++) {
            const m = metas[i];
            if (!rootCardCache.has(m.name)) {
                rootCardCache.set(m.name, {
                    title: m.title,
                    volumeCount: m.volumeCount,
                    cover: m.cover,
                    score: m.score,
                    damagedVolumes: m.damagedVolumes,
                    missingPages: m.missingPages,
                    node: children[i],
                });
            }
        }
        return;
    }

    const nextNodes = new Array(filtered.length);
    const usedNodes = new Set();
    const missingIndices = [];
    const missingHtml = [];
    const missingMetas = [];

    for (let i = 0; i < filtered.length; i++) {
        const s = filtered[i];
        const title = displayTitleWithChain(s, chain);
        const volumeCount = s.volume_count || 0;
        const cover = s.cover || null;
        const score = (s.community && typeof s.community.score === 'number') ? s.community.score : null;
        const damagedVolumes = seriesDamagedVolumes(s);
        const missingPages = damagedVolumes > 0 ? seriesMissingPages(s) : 0;
        const cached = rootCardCache.get(s.name);
        if (cached
            && !usedNodes.has(cached.node)
            && cached.title === title
            && cached.volumeCount === volumeCount
            && cached.cover === cover
            && cached.score === score
            && cached.damagedVolumes === damagedVolumes
            && cached.missingPages === missingPages) {
            retryFailedCoverImage(cached.node);
            nextNodes[i] = cached.node;
            usedNodes.add(cached.node);
        } else {
            missingIndices.push(i);
            missingHtml.push(renderSeriesCardHtml(s, chain));
            missingMetas.push({ name: s.name, title, volumeCount, cover, score, damagedVolumes, missingPages });
        }
    }

    if (missingIndices.length > 0) {
        const tpl = document.createElement('template');
        tpl.innerHTML = missingHtml.join('');
        const created = [...tpl.content.children];
        for (let j = 0; j < missingIndices.length; j++) {
            const node = created[j];
            const m = missingMetas[j];
            nextNodes[missingIndices[j]] = node;
            usedNodes.add(node);
            if (!rootCardCache.has(m.name) || rootCardCache.get(m.name).node !== node) {
                rootCardCache.set(m.name, {
                    title: m.title,
                    volumeCount: m.volumeCount,
                    cover: m.cover,
                    score: m.score,
                    damagedVolumes: m.damagedVolumes,
                    missingPages: m.missingPages,
                    node,
                });
            }
        }
    }

    reconcileRootGrid(nextNodes, usedNodes);
}

// Open a volume in mokuro-reader
function openVolume(seriesName, volumeName, coverPath) {
    // Absolute URLs under the mount root (a sub-path mount included), so a reader
    // without manifest support for some paths and one with it both fetch the
    // right files.
    const root = new URL('.', document.baseURI);
    const enc = (p) => p.split('/').map(encodeURIComponent).join('/');
    const cbzUrl = new URL(
        'mokuro-reader/' + encodeURIComponent(seriesName) + '/' + encodeURIComponent(volumeName) + '.cbz',
        root,
    ).toString();
    // The volume's manifest names every file the reader should fetch (OCR,
    // layers, cover, series.json); a reader that doesn't know it keeps using cbz.
    const manifestUrl = new URL(
        API_BASE + '/manifest?series=' + encodeURIComponent(seriesName) + '&volume=' + encodeURIComponent(volumeName),
        root,
    ).toString();
    const params = new URLSearchParams({ cbz: cbzUrl, manifest: manifestUrl });
    if (coverPath) {
        // `<folder>/<Vol>.webp` is library-relative: absolute here, since the reader
        // fetches it as given. The manifest still names the cover for readers
        // that read it.
        params.set('cover', new URL('mokuro-reader/' + enc(coverPath), root).toString());
    }
    const url = readerUrl + '/#/upload?' + params.toString();
    window.open(url, '_blank');
}

function renderVolumeBadgesHtml(v, seriesName) {
    const isActiveVolume =
        hasAdmittedOcrStatus() &&
        ocrStatus &&
        ocrStatus.active &&
        ocrStatus.series === seriesName &&
        ocrStatus.volume === v.name;
    const pendingBadge = (v.ocr_pending && !isActiveVolume)
        ? '<span class="volume-card__badge">OCR pending</span>'
        : '';
    // OCR keeps failing: the server sends what kind of failure it is, in words fit
    // for anyone, as the badge's hover text.
    const failedBadge = (v.ocr_failed && !isActiveVolume)
        ? '<span class="volume-card__badge volume-card__badge--failed" title="'
            + escapeAttr(v.ocr_failure || 'OCR failed') + '">OCR failed</span>'
        : '';
    const missingPages = typeof v.missing_pages === 'number' ? v.missing_pages : 0;
    const damageBadge = missingPages > 0
        ? '<span class="volume-card__badge volume-card__badge--damage" title="'
            + escapeAttr(missingPages + ' of ' + v.page_count
                + ' pages referenced by the .mokuro are not in the archive')
            + '">\u26a0 ' + plural(missingPages, 'page') + ' missing</span>'
        : '';
    const progressBadge = isActiveVolume
        ? (() => {
            const liveEta = getLiveEtaSeconds();
            const etaText = liveEta === null ? 'estimating...' : formatEta(liveEta);
            return '<span class="volume-card__badge volume-card__badge--progress">OCR '
                + (typeof ocrStatus.percent === 'number' ? (ocrStatus.percent + '%') : 'running')
                + ' ETA '
                + etaText
                + '</span>';
        })()
        : '';
    return progressBadge + damageBadge + failedBadge + pendingBadge;
}

// Update only volume badge slots in place on 1s ETA ticks instead of destroying/rebuilding cover <img>s.
function updateVolumeOcrBadges() {
    if (!seriesViewReady || !currentSeries || currentView !== 'series') return;
    const seriesName = currentSeries.name;
    const cards = grid.querySelectorAll('.volume-card[data-volume]');
    if (cards.length !== filteredVolumes.length) {
        renderVolumes();
        return;
    }
    for (let i = 0; i < filteredVolumes.length; i++) {
        const slot = cards[i].querySelector('.volume-card__badges');
        if (!slot) {
            renderVolumes();
            return;
        }
        const nextHtml = renderVolumeBadgesHtml(filteredVolumes[i], seriesName);
        if (slot.innerHTML !== nextHtml) {
            slot.innerHTML = nextHtml;
        }
    }
}

// Render volumes (series detail)
function renderVolumes() {
    if (filteredVolumes.length === 0) {
        grid.innerHTML = '';
        empty.style.display = 'block';
        return;
    }

    empty.style.display = 'none';
    const seriesName = currentSeries.name;
    grid.innerHTML = filteredVolumes.map(v => {
        const coverUrl = v.cover ? (API_BASE + '/cover?path=' + encodeURIComponent(v.cover)) : null;
        const coverAttr = v.cover ? ' data-cover="' + escapeAttr(v.cover) + '"' : '';
        return '<div class="volume-card" data-series="' + escapeAttr(seriesName)
            + '" data-volume="' + escapeAttr(v.name) + '"' + coverAttr + '>' +
            '<div class="volume-card__cover">' + coverImg(coverUrl, v.name) + '</div>' +
            '<div class="volume-card__info">' +
            '<div class="volume-card__title">' + escapeHtml(v.name) + '</div>' +
            '<div class="volume-card__badges">' + renderVolumeBadgesHtml(v, seriesName) + '</div>' +
            '</div></div>';
    }).join('');
}

function formatEta(seconds) {
    const safe = Math.max(0, Math.floor(seconds));
    const hours = Math.floor(safe / 3600);
    const mins = Math.floor((safe % 3600) / 60);
    const secs = safe % 60;
    return hours + ':' + mins + ':' + String(secs).padStart(2, '0');
}

function getLiveEtaSeconds() {
    if (!ocrStatus || typeof ocrStatus.eta_seconds !== 'number' || ocrStatus.eta_seconds < 0) {
        return null;
    }
    const updatedAtSec = typeof ocrStatus.updated_at === 'number'
        ? ocrStatus.updated_at
        : (lastOcrStatusReceivedAtMs / 1000);
    const elapsed = Math.max(0, Math.floor(Date.now() / 1000 - updatedAtSec));
    return Math.max(0, ocrStatus.eta_seconds - elapsed);
}

// Cover image or placeholder
function coverImg(url, alt) {
    if (url) {
        return '<img src="' + url + '" alt="' + escapeAttr(alt) + '" loading="lazy">';
    }
    return '<div class="volume-card__placeholder"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"><path d="M4 19.5A2.5 2.5 0 0 1 6.5 17H20"/><path d="M6.5 2H20v20H6.5A2.5 2.5 0 0 1 4 19.5v-15A2.5 2.5 0 0 1 6.5 2z"/></svg></div>';
}

// Reader URL settings popover
function initReaderSettings() {
    const toolbar = document.querySelector('.catalog-toolbar');
    if (!toolbar || document.getElementById('reader-settings-btn')) return;

    const btn = document.createElement('button');
    btn.id = 'reader-settings-btn';
    btn.className = 'reader-settings-btn';
    btn.title = 'Reader settings';
    btn.innerHTML = '<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 0 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 0 1-2.83-2.83l.06-.06A1.65 1.65 0 0 0 4.68 15a1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 0 1 2.83-2.83l.06.06A1.65 1.65 0 0 0 9 4.68a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 0 1 2.83 2.83l-.06.06A1.65 1.65 0 0 0 19.4 9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 0 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/></svg>';
    btn.addEventListener('click', toggleReaderPopover);
    toolbar.appendChild(btn);
}

function toggleReaderPopover() {
    let popover = document.getElementById('reader-popover');
    if (popover) {
        popover.remove();
        return;
    }

    const btn = document.getElementById('reader-settings-btn');
    popover = document.createElement('div');
    popover.id = 'reader-popover';
    popover.className = 'reader-popover';

    const userOverride = localStorage.getItem('mokuro_reader_url');
    const isDefault = !userOverride;

    popover.innerHTML =
        '<div class="reader-popover__title">Reader URL</div>' +
        '<label class="reader-popover__radio"><input type="radio" name="user-reader" value="default"' + (isDefault ? ' checked' : '') + '> Server default (' + escapeHtml(serverReaderUrl) + ')</label>' +
        '<label class="reader-popover__radio"><input type="radio" name="user-reader" value="custom"' + (!isDefault ? ' checked' : '') + '> Custom</label>' +
        '<input type="text" id="user-reader-input" class="reader-popover__input" placeholder="https://my-reader.example.com" value="' + escapeHtml(userOverride || '') + '"' + (isDefault ? ' style="display:none"' : '') + '>' +
        '<div class="reader-popover__actions">' +
        '<button class="btn btn--primary btn--sm" onclick="saveUserReaderUrl()">Save</button>' +
        '</div>';

    btn.parentElement.style.position = 'relative';
    btn.parentElement.appendChild(popover);

    // Toggle custom input visibility
    popover.querySelectorAll('input[name="user-reader"]').forEach(function(radio) {
        radio.addEventListener('change', function() {
            document.getElementById('user-reader-input').style.display = this.value === 'custom' ? '' : 'none';
        });
    });

    // Close on outside click
    setTimeout(function() {
        document.addEventListener('click', closePopoverOnOutside);
    }, 0);
}

function closePopoverOnOutside(e) {
    const popover = document.getElementById('reader-popover');
    const btn = document.getElementById('reader-settings-btn');
    if (popover && !popover.contains(e.target) && e.target !== btn && !btn.contains(e.target)) {
        popover.remove();
        document.removeEventListener('click', closePopoverOnOutside);
    }
}

function saveUserReaderUrl() {
    const selected = document.querySelector('input[name="user-reader"]:checked');
    if (selected && selected.value === 'custom') {
        const url = document.getElementById('user-reader-input').value.trim().replace(/\/+$/, '');
        if (url) {
            localStorage.setItem('mokuro_reader_url', url);
            readerUrl = url;
        }
    } else {
        localStorage.removeItem('mokuro_reader_url');
        readerUrl = serverReaderUrl;
    }
    var popover = document.getElementById('reader-popover');
    if (popover) popover.remove();
    document.removeEventListener('click', closePopoverOnOutside);
}

function escapeHtml(str) {
    if (!str) return '';
    return str
        .replace(/&/g, '&amp;')
        .replace(/</g, '&lt;')
        .replace(/>/g, '&gt;')
        .replace(/"/g, '&quot;')
        .replace(/'/g, '&#039;');
}

// For an HTML attribute value, and nothing else: names are never spliced into
// inline script (a card carries them in data-* attributes, read back by the
// grid's click listener), so HTML escaping is the whole job.
function escapeAttr(str) {
    return escapeHtml(str);
}

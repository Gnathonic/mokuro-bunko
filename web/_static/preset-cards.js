// The OCR preset cards (bunko_core::presets): one card per preset, its layers with the
// licences that are not Apache-2.0, why it cannot be picked here, and a memory warning
// where a machine has less than it needs (the only hardware warning: never speed).
// Shared by the admin panel's OCR section (web/admin/presets.js) and the setup wizard
// (web/setup/setup.js); each page adds its own lines through the options.
(function () {
    'use strict';

    function esc(value) {
        return String(value == null ? '' : value)
            .replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;')
            .replace(/"/g, '&quot;').replace(/'/g, '&#39;');
    }

    // `CC-BY-NC-SA-4.0`, `GPL-3.0`: a badge each.
    function licenceChips(licences) {
        return (licences || []).map((l) =>
            ' <span class="chip ' + (String(l).indexOf('GPL') >= 0 ? 'chip--gpl' : 'chip--nc') + '">' + esc(l) + '</span>').join('');
    }

    // Paired results and timing methodology in docs/configuration.md.
    const benchmarks = {
        'cpu-pair': { exact: 7299, cpu: '1 min 26 s', gpu: '56 s' },
        compare: { exact: 7543, previous: 'cpu-pair', cpu: '26 min', gpu: '1 min 54 s' },
        handwriting: { exact: 7584, previous: 'compare', cpu: '58 min', gpu: '14 min' },
    };
    const modelNames = {
        'ppocr-manga': 'PP-OCR', 'charspot-small': 'CharSpot', 'nar-small': 'NAR-small',
        'hayai-nova': 'Hayai', 'paddle-manga': 'Paddle',
    };

    function comparisonHtml(presets, rateFor) {
        const tiers = presets.filter(p => Object.hasOwn(benchmarks, p.id));
        if (!tiers.length) return '';
        const table = (caption, headers, rows) =>
            '<table><caption>' + caption + '</caption><thead><tr>' +
            headers.map(h => '<th scope="col">' + h + '</th>').join('') +
            '</tr></thead><tbody>' + rows.map(([label, ...values]) =>
                '<tr><th scope="row">' + esc(label) + '</th>' +
                values.map((v, i) => '<td data-label="' + headers[i + 1] + '">' + v + '</td>').join('') +
                '</tr>').join('') + '</tbody></table>';
        const results = tiers.map(p => {
            const b = benchmarks[p.id];
            const gain = b.previous ? '+' + (b.exact - benchmarks[b.previous].exact) : 'Baseline';
            const coverage = matchRate(b);
            return [p.label, b.exact.toLocaleString('en-US') + ' (' + coverage + ')', gain, b.cpu, b.gpu];
        });
        const seen = new Set();
        const models = [];
        for (const p of tiers) {
            for (const layer of p.layers || []) {
                const key = layer.engine + '/' + layer.detector;
                if (seen.has(key)) continue;
                seen.add(key);
                const rate = rateFor && rateFor(layer);
                const detector = layer.detector === 'animetext-blocks' ? 'AnimeText' :
                    modelNames[layer.detector] || layer.detector;
                const name = modelNames[layer.engine] || layer.engine;
                models.push([rate ? name + ' · ' + rate : name,
                    esc(p.label), esc(detector), (layer.licences || []).filter(l => l !== 'GPL-3.0').map(esc).join(', ') || 'Apache-2.0']);
            }
        }
        return '<div class="ocr-comparison">' +
            table('7,789 Japanese text boxes · Estimated total time per 200 pages', ['Tier', 'Exact matches', 'Extra matches', 'CPU', 'GPU'], results) +
            '<p><strong>Everything</strong> includes Paddle with AnimeText. This additional model takes about 32 min on CPU or 12 min on GPU per 200 pages.</p>' +
            '<p><strong>Test hardware</strong> · Ryzen 9 7950X and RX 9070 XT. Estimates exclude startup. Pages with more text can take longer.</p>' +
            '<p>Extra matches count boxes that all models in the previous tier missed.</p>' +
            '<details><summary>How we measured accuracy and speed</summary>' +
            '<p>We timed each model on pages from one manga volume and added the times for each tier. Paddle estimates use 6 pages on CPU and 32 on GPU, so treat them as rough guides.</p>' +
            '<p>We used all 7,789 text boxes from 1,847 pages in JMangaBench Read. About three quarters were printed. Each tier was scored against the same normalized Japanese text.</p>' +
            '<p>These scores exclude page detection and character placement. NAR-small and Paddle may reflow text on small screens.</p></details>' +
            table('Models and licenses', ['Model', 'Included from', 'Detector', 'Model license'], models) +
            '<p>Higher tiers include all models from earlier tiers. CC-BY-NC-SA-4.0 limits use to noncommercial purposes. The AnimeText detector uses GPL-3.0 and the PP-OCR detector uses Apache-2.0.</p></div>';
    }

    const matchRate = b => (100 * b.exact / 7789).toFixed(2) + '%';
    const labels = ['OCR models', 'Exact matches', 'CPU / 200 pages', 'GPU / 200 pages'];
    const noncommercial = p => p.layers?.some(l => l.licences?.includes('CC-BY-NC-SA-4.0'));
    function choicesHtml(presets, cards) {
        const tiers = presets.filter(p => Object.hasOwn(benchmarks, p.id));
        if (!tiers.length) return cards;
        const restricted = tiers.filter(noncommercial);
        const licence = restricted.length === 0 ? '' : (restricted.length === tiers.length && tiers.length > 1
            ? (tiers.length === 3 ? 'All three tiers' : 'These presets') : restricted.map(p => esc(p.label)).join(', ')) +
            (restricted.length === 1 ? ' includes' : ' include') + ' models for noncommercial use only.';
        return '<div class="preset-heading" aria-hidden="true"><span>Preset</span>' +
            labels.map(label => '<span>' + label + '</span>').join('') + '</div>' + cards +
            '<div class="preset-context">An exact match means at least one model read the entire text box correctly. We tested 7,789 Japanese text boxes. ' +
            'Time estimates use a Ryzen 9 7950X and an RX 9070 XT.</div>' +
            (licence ? '<div class="preset-context">' + licence + '</div>' : '');
    }

    function cardHtml(p, o) {
        o = o || {};
        const b = benchmarks[p.id];
        const custom = o.name === 'ocr-preset' ? 'Edit individual models and detectors below.'
            : o.name === 'return-preset' ? 'Keep your current models. Edit them in Settings → OCR models.'
            : 'Keep the configured models. Edit them in Settings → OCR models after setup.';
        const metrics = b ? [p.layers.length, matchRate(b), b.cpu, b.gpu].map((v, i) =>
            '<span class="preset-metric"><span>' + labels[i] + '</span>' + esc(v) + '</span>').join('')
            : '<span class="choice__desc">' + esc(p.id === 'custom' ? custom : p.blurb) + '</span>';
        const warnings = o.warnings || (function () {
            const out = [];
            (p.memory || []).concat(...(p.layers || []).map((l) => l.memory || [])).forEach((w) => {
                if (!out.includes(w)) out.push(w);
            });
            return out;
        }());
        return (
            '<label class="choice preset-card' + (o.active ? ' preset-card--active' : '') + (p.offered ? '' : ' preset-card--off') + '">' +
            '<input type="radio" name="' + esc(o.name || 'ocr-preset') + '" value="' + esc(p.id) + '"' + (o.checked ? ' checked' : '') +
            (p.offered ? '' : ' disabled') + '>' +
            '<span class="choice__body"><span class="choice__title">' + esc(p.label) +
            (o.active ? ' <small>Current</small>' : o.suggested ? ' <small>Recommended</small>' : '') + '</span>' +
            metrics +
            (!b && noncommercial(p) ? '<span class="preset-warn">Noncommercial use only</span>' : '') +
            (o.estimate ? '<span class="preset-cost">This computer · ' + esc(o.estimate) + '</span>' : '') +
            (p.why_not ? '<span class="preset-card__why">' + esc(p.why_not) + '</span>' : '') +
            warnings.map((w) => '<span class="preset-warn" role="note">' + esc(w) + '</span>').join('') +
            '</span></label>'
        );
    }

    // `614 MB`, `3.6 GB`: binary units, as the docs and the admin panel write them.
    function sizeText(bytes) {
        if (bytes == null) return '';
        const mb = bytes / (1024 * 1024);
        if (mb >= 1024) return (Math.round((mb / 1024) * 10) / 10) + ' GB';
        if (mb >= 10) return Math.round(mb) + ' MB';
        return (Math.round(mb * 10) / 10) + ' MB';
    }

    window.BunkoPresets = { esc, licenceChips, comparisonHtml, choicesHtml, cardHtml, sizeText };
}());

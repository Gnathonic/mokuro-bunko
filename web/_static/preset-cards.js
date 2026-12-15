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

    // What each tier adds, and how long it takes compared with the other tiers: a step
    // on a scale of five, one scale for CPU and GPU together. Relative on purpose: the
    // only times shown are this computer's own (the admin panel's "This computer").
    const STEPS = 5;
    const effortWords = ['Quickest', 'Short', 'Medium', 'Long', 'Longest'];
    const tiers = {
        'cpu-pair': {
            bestFor: 'A quick start: line reading and precise character placement',
            adds: 'PP-OCR reads lines and CharSpot places individual characters. A good starting point on CPU or GPU.',
            cpu: 1, gpu: 1,
        },
        compare: {
            bestFor: 'Adds NAR-small and Hayai: more readings to choose from',
            adds: 'NAR-small and Hayai can catch words the first two miss. Allow considerably more time on CPU; a graphics card helps.',
            cpu: 4, gpu: 2,
        },
        handwriting: {
            bestFor: 'Adds Paddle for difficult handwriting: a smaller additional gain',
            adds: 'Paddle with AnimeText offers another reading for difficult handwriting. Expect a smaller additional gain and a longer wait, even on a graphics card.',
            cpu: 5, gpu: 4,
        },
    };
    const modelNames = {
        'ppocr-manga': 'PP-OCR', 'charspot-small': 'CharSpot', 'nar-small': 'NAR-small',
        'hayai-nova': 'Hayai', 'paddle-manga': 'Paddle',
    };
    const isTier = p => Object.hasOwn(tiers, p.id);

    // Filled steps for the eye, the word for everyone (the steps are hidden from
    // screen readers, the word is not).
    function effortHtml(step) {
        let dots = '';
        for (let i = 1; i <= STEPS; i++) dots += '<i' + (i <= step ? ' class="on"' : '') + '></i>';
        return '<span class="preset-effort" data-step="' + step + '"><span class="preset-effort__steps" aria-hidden="true">' +
            dots + '</span>' + esc(effortWords[step - 1]) + '</span>';
    }

    function comparisonHtml(presets, rateFor) {
        const shown = presets.filter(isTier);
        if (!shown.length) return '';
        const table = (caption, headers, rows) =>
            '<table><caption>' + caption + '</caption><thead><tr>' +
            headers.map(h => '<th scope="col">' + h + '</th>').join('') +
            '</tr></thead><tbody>' + rows.map(([label, ...values]) =>
                '<tr><th scope="row">' + esc(label) + '</th>' +
                values.map((v, i) => '<td data-label="' + headers[i + 1] + '">' + v + '</td>').join('') +
                '</tr>').join('') + '</tbody></table>';
        const adds = shown.map(p => {
            const t = tiers[p.id];
            return [p.label, esc(t.adds), effortHtml(t.cpu), effortHtml(t.gpu)];
        });
        const seen = new Set();
        const models = [];
        for (const p of shown) {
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
            table('What each preset adds', ['Preset', 'Adds', 'Time on CPU', 'Time on GPU'], adds) +
            '<p>Extra models give you more readings to choose from in Mokuro Reader. Times compare the presets with each other; ' +
            'how long a volume takes depends on your hardware and the amount of text.</p>' +
            table('Models and licenses', ['Model', 'Included from', 'Detector', 'Model license'], models) +
            '<p>Higher tiers include all models from earlier tiers. CC-BY-NC-SA-4.0 limits use to noncommercial purposes. The AnimeText detector uses GPL-3.0 and the PP-OCR detector uses Apache-2.0.</p>' +
            '<h4 class="ocr-comparison__h">What affects results?</h4>' +
            '<p>Different models can miss different words, so a word one model misses may be in another’s reading. ' +
            'Page layout matters too. NAR-small and Paddle may reflow text on small screens.</p></div>';
    }

    const labels = ['Models', 'Best for', 'Time on CPU', 'Time on GPU'];
    const noncommercial = p => p.layers?.some(l => l.licences?.includes('CC-BY-NC-SA-4.0'));
    // `note`: the page's own line under the cards (where its local times come from).
    function choicesHtml(presets, cards, note) {
        const shown = presets.filter(isTier);
        if (!shown.length) return cards;
        const restricted = shown.filter(noncommercial);
        const licence = restricted.length === 0 ? '' : (restricted.length === shown.length && shown.length > 1
            ? (shown.length === 3 ? 'All three tiers' : 'These presets') : restricted.map(p => esc(p.label)).join(', ')) +
            (restricted.length === 1 ? ' includes' : ' include') + ' models for noncommercial use only.';
        return '<div class="preset-heading" aria-hidden="true"><span>Preset</span>' +
            labels.map(label => '<span>' + label + '</span>').join('') + '</div>' + cards +
            '<div class="preset-context">If one model misses a word, switch readings in Mokuro Reader. More models take longer. ' +
            'Times compare the presets with each other.' +
            (note ? ' <span class="preset-context__note">' + esc(note) + '</span>' : '') + '</div>' +
            (licence ? '<div class="preset-context">' + licence + '</div>' : '');
    }

    function cardHtml(p, o) {
        o = o || {};
        const t = tiers[p.id];
        const custom = o.name === 'ocr-preset' ? 'Edit individual models and detectors below.'
            : o.name === 'return-preset' ? 'Keep your current models. Edit them in Settings → OCR models.'
            : 'Keep the configured models. Edit them in Settings → OCR models after setup.';
        const metric = (i, html) => '<span class="preset-metric"><span class="preset-metric__label">' + labels[i] + '</span>' + html + '</span>';
        const metrics = t ? metric(0, esc(p.layers.length)) + metric(1, '<span class="preset-best">' + esc(t.bestFor) + '</span>') +
            metric(2, effortHtml(t.cpu)) + metric(3, effortHtml(t.gpu))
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
            (!t && noncommercial(p) ? '<span class="preset-warn">Noncommercial use only</span>' : '') +
            (o.estimate ? '<span class="preset-cost">This computer · ' + esc(o.estimate) + '</span>' : '') +
            (o.untimed ? '<span class="preset-cost preset-cost--none">This computer · ' + esc(o.untimed) + '</span>' : '') +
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

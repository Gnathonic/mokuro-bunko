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

    // The layers of a card: name (and what `layerExtra(layer)` adds on its line), the
    // licence badges on the next line.
    function layersHtml(layers, layerExtra) {
        return '<span class="preset-card__layers">' + (layers || []).map((l) => {
            const chips = licenceChips(l.licences);
            const extra = layerExtra ? layerExtra(l) : '';
            return '<span class="preset-layer" title="' + esc(l.engine + ' on the ' + l.detector + ' detector') + '">' +
                '<span class="preset-layer__name">' + esc(l.engine) + '</span>' +
                (extra || '') +
                (chips ? '<span class="preset-layer__chips">' + chips + '</span>' : '') +
                '</span>';
        }).join('') + '</span>';
    }

    // One card. `o`: {name (the radio group), checked, active (a chip), layerExtra,
    // layers (HTML in place of the layer list), warnings (memory lines; default: the
    // card's `memory` and its layers'), foot (HTML after the rest)}.
    function cardHtml(p, o) {
        o = o || {};
        const layers = o.layers != null ? o.layers : layersHtml(p.layers, o.layerExtra);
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
            '<span class="choice__body">' +
            '<span class="choice__title">' + esc(p.label) +
            (o.active ? ' <span class="chip chip--apache">Active</span>' : '') + '</span>' +
            '<span class="choice__desc">' + esc(p.blurb) + '</span>' +
            layers +
            (p.why_not ? '<span class="preset-card__why">' + esc(p.why_not) + '</span>' : '') +
            warnings.map((w) => '<span class="preset-warn" role="note">' + esc(w) + '</span>').join('') +
            (o.foot || '') +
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

    window.BunkoPresets = { esc, licenceChips, layersHtml, cardHtml, sizeText };
}());

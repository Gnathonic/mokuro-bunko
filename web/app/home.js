// Home. Nothing set up: the first screen, "What is this Bunko for?", asked once. A
// library (simple or host): `/app/api/server/new` makes Bunko's config with the default
// folder, starts the library server (the tray runs it) and the window goes on to the
// server's setup wizard at its next step, the purpose carried over. A processor: the
// pairing page; nothing is made for a library. Something set up: what it is, and what
// can be added (`?add=library` is the first screen without the processor).
(function () {
  'use strict';
  const { esc, post, info, showError, setBusy, wirePickers } = window.App;
  const $ = (id) => document.getElementById(id);
  let i = null;

  const checked = () => {
    const el = document.querySelector('input[name="purpose"]:checked');
    return el ? el.value : '';
  };

  async function getStarted() {
    const purpose = checked() || 'host';
    const btn = $('start-btn');
    const status = $('start-status');
    showError($('home-error'), null);
    setBusy(btn, true, 'Starting…');
    status.textContent = 'Starting Bunko…';
    try {
      const box = $('start-at-login');
      if (i.autostart && box.checked !== i.autostart.on) {
        box.disabled = true;
        const saved = await post('/app/api/autostart', { on: box.checked });
        i.autostart.on = saved.on;
        if (saved.on !== box.checked) throw new Error('Could not change Start at login. You can also set it from the tray menu.');
      }
      if (purpose === 'processor') {
        window.location.href = '/app/setup/processor';
        return;
      }
      const body = { purpose: purpose };
      // Bunko's folder only when the default cannot be written.
      if (!$('storage-group').hidden) body.storage = $('storage').value.trim();
      const r = await post('/app/api/server/new', body);
      if (!r.up || !r.open) {
        status.textContent = '';
        showError($('home-error'), new Error(r.error || ('Bunko did not start.' + (r.output ? '\n' + r.output : ''))));
        return;
      }
      window.location.href = r.open;
    } catch (e) {
      status.textContent = '';
      showError($('home-error'), e);
    } finally {
      $('start-at-login').disabled = false;
      setBusy(btn, false);
    }
  }

  function welcome(addLibrary) {
    const processor = i.ocr_build && !addLibrary;
    const simple = !!i.ocr_build;
    $('purpose-simple-card').hidden = !simple;
    $('purpose-processor-card').hidden = !processor;
    if (!simple && !processor) {
      // One choice only (a lite build): straight into hosting, as the wizard words it.
      $('purpose-cards').hidden = true;
      $('welcome-text').textContent = 'Choose a library folder, who can connect and how to process your manga.';
    }
    const def = document.querySelector('input[name="purpose"][value="' + (simple ? 'simple' : 'host') + '"]');
    if (def) def.checked = true;
    if (i.autostart) {
      $('login-choice').hidden = false;
      $('start-at-login').checked = i.autostart.on;
      if (i.autostart.other) $('login-note').textContent =
        'Another copy of Bunko starts at login. Check this box to use this copy instead.';
    }
    const check = i.server_storage_check;
    if (check && check.writable === false) {
      $('storage').value = i.server_storage;
      $('storage-group').hidden = false;
      window.App.storageNote($('storage-note'), $('storage'), check);
    }
    $('welcome').hidden = false;
    $('start-btn').addEventListener('click', getStarted);
  }

  function overview() {
    const have = [];
    if (i.config_exists) {
      have.push('<li><strong>Library</strong> · <a href="#" id="open-library">' +
        (i.in_app ? 'Open settings' : 'Open admin panel') + '</a></li>');
    }
    if (i.processor_config_exists) {
      have.push('<li><strong>Processor</strong> (OCR for a library on another machine) · <a href="/app/settings">Processor settings</a></li>');
    }
    $('setup-list').innerHTML = have.join('');
    const add = [];
    if (i.config_exists && !i.processor_config_exists && i.ocr_build) {
      add.push('<li><a href="/app/setup/processor">Also use this computer as a processor</a> for a library on another machine</li>');
    }
    if (i.processor_config_exists && !i.config_exists) {
      add.push('<li><a href="/app/?add=library">Add a library on this computer</a></li>');
    }
    $('add-list').innerHTML = add.join('');
    $('add-panel').hidden = add.length === 0;
    $('overview').hidden = false;
    const open = $('open-library');
    if (open) {
      open.addEventListener('click', async (ev) => {
        ev.preventDefault();
        try {
          const r = await post('/app/api/server/start');
          if (!r.up) throw new Error(r.error || 'The library server did not start.');
          window.location.href = r.in_app ? i.app_admin : (r.url + (i.admin_path || '/_admin'));
        } catch (e) {
          showError($('overview-error'), e);
        }
      });
    }
  }

  document.addEventListener('DOMContentLoaded', async () => {
    wirePickers();
    try {
      i = await info(true);
    } catch (e) {
      $('welcome').hidden = false;
      showError($('home-error'), e);
      return;
    }
    const addLibrary = new URLSearchParams(window.location.search).get('add') === 'library';
    if (!i.config_exists && (!i.processor_config_exists || addLibrary)) {
      welcome(addLibrary);
    } else {
      overview();
    }
  });
})();

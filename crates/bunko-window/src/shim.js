// Runs in the main frame of every page Bunko's window shows, before the page's own
// scripts (mokuro-bunko-window, docs/rust-port/GUI.md §8).
(function () {
  'use strict';
  // The window has no tabs. `window.open(url)` and the tab a page opens empty and then
  // points somewhere (`tab.location.href = url`: the cloud sign-in, so that pop-up
  // blockers let it through) both end as one message to the window, which shows a page
  // of the app itself and hands any other address to the system browser.
  var send = function (url) {
    try {
      window.ipc.postMessage(JSON.stringify({ open: String(new URL(String(url), location.href)) }));
    } catch (_) { /* not an address */ }
  };
  var tab = function () {
    var closed = false;
    var loc = {
      assign: send,
      replace: send,
      reload: function () {},
      toString: function () { return 'about:blank'; },
    };
    Object.defineProperty(loc, 'href', { get: function () { return 'about:blank'; }, set: send });
    var t = {
      opener: null,
      focus: function () {},
      blur: function () {},
      postMessage: function () {},
      close: function () { closed = true; },
    };
    Object.defineProperty(t, 'closed', { get: function () { return closed; } });
    Object.defineProperty(t, 'location', { get: function () { return loc; }, set: send });
    return t;
  };
  window.open = function (url) {
    var u = url === undefined || url === null ? '' : String(url);
    if (u !== '' && u !== 'about:blank') send(u);
    return tab();
  };

  // A link to another tab (`target="_blank"`, a middle click) the same way, so it
  // never depends on how the platform's web view treats new windows (the window's
  // new-window handler stays as the backstop).
  var link = function (e) {
    if (e.defaultPrevented || (e.type === 'auxclick' && e.button !== 1)) return;
    var a = e.target && e.target.closest && e.target.closest('a[href]');
    if (!a) return;
    var target = (a.getAttribute('target') || '').toLowerCase();
    var newTab = e.type === 'auxclick' || e.ctrlKey || e.metaKey || e.shiftKey ||
      (target !== '' && target !== '_self' && target !== '_top' && target !== '_parent');
    if (!newTab || a.hasAttribute('download')) return;
    e.preventDefault();
    send(a.href);
  };
  document.addEventListener('click', link);
  document.addEventListener('auxclick', link);

  // The system's folder dialog, for the library folder field: the window opens it at
  // the folder the field names and answers with the chosen folder's path (`null`:
  // cancelled). The page then checks that path with the server, as a typed one.
  var picking = null;
  window.addEventListener('bunko-folder', function (e) {
    var done = picking;
    picking = null;
    if (done) done(e.detail || { path: null });
  });
  Object.defineProperty(window, 'bunkoApp', {
    value: Object.freeze({
      pickFolder: function (start) {
        if (picking) return Promise.reject(new Error('The folder dialog is open already.'));
        return new Promise(function (resolve) {
          picking = resolve;
          window.ipc.postMessage(JSON.stringify({ pick_folder: { start: String(start || '') } }));
        });
      },
    }),
  });

  // The context menu only where it helps: in a text field (cut, copy, paste) and on
  // selected text (copy). Not "reload", "back" or "open link in new window".
  document.addEventListener('contextmenu', function (e) {
    var t = e.target;
    var field = t && t.closest && t.closest('input, textarea, [contenteditable]:not([contenteditable="false"])');
    var selected = window.getSelection && String(window.getSelection()) !== '';
    if (!field && !selected) e.preventDefault();
  }, true);
})();

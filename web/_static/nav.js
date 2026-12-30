(function () {
  'use strict';

  function getSessionUser() {
    const raw = sessionStorage.getItem('mokuro_user');
    if (!raw) return null;
    try {
      return JSON.parse(raw);
    } catch (_) {
      return null;
    }
  }

  // Signed-in state is a bearer token (`POST /login/api/token`), never the
  // password: a page keeps `mokuro_token` and sends `Authorization: Bearer`.
  // `mokuro_auth` held base64 username:password before tokens -- dropped on
  // sight, which signs such a tab out once.
  sessionStorage.removeItem('mokuro_auth');

  const TOKEN_KEY = 'mokuro_token';
  const USER_KEY = 'mokuro_user';
  const NOT_ENDED = "You're signed out in this tab. Your session may still be active on the server.";

  // A page shown in the desktop app (the server marks it): the app's private control
  // channel signs its owner in (a cookie this page cannot read), with no account and
  // no token. `token()` then answers 'in-app' so that a page asking "signed in?" goes
  // on, and no Authorization header is sent.
  const IN_APP = !!document.querySelector('meta[name="mokuro-in-app"]');

  function getSessionAuth() {
    return IN_APP ? 'in-app' : sessionStorage.getItem(TOKEN_KEY);
  }

  const LONGEST_SIGN_OUT = 10000; // for all of it, however often it is pressed
  const revoking = []; // one promise for each token given up: did its session end?
  let ending = null; // the sign-out under way
  let signOuts = 0;

  async function revoke(token) {
    try {
      const response = await fetch('login/api/token', {
        method: 'DELETE',
        headers: { Authorization: 'Bearer ' + token },
        keepalive: true, // it goes on when the person leaves the page, and is no failure then
        redirect: 'error',
      });
      // Bunko's own answer, also for a session that was gone already. What is put in
      // front of the server ends none.
      return response.ok && typeof (await response.json()).revoked === 'boolean';
    } catch (_) {
      return false;
    }
  }

  async function endSessions() {
    const tooLate = new Promise(function (resolve) { setTimeout(resolve, LONGEST_SIGN_OUT, false); });
    let ended = true;
    while (revoking.length) {
      if (!await Promise.race([revoking.shift(), tooLate])) ended = false;
    }
    if (!ended) window.alert(NOT_ENDED);
    ending = null;
  }

  // With nothing to wait for it does not begin: `ending` is set before it can end.
  function end(token) {
    if (token) revoking.push(revoke(token));
    if (!ending && revoking.length) ending = endSessions();
    return ending;
  }

  const mokuroAuth = {
    inApp: IN_APP,
    token: getSessionAuth,
    // Headers carrying the token, or none when signed out (or in the desktop app).
    headers: function () {
      if (IN_APP) return {};
      const token = getSessionAuth();
      return token ? { Authorization: 'Bearer ' + token } : {};
    },
    // Check the password once and keep the token it buys. Throws with the
    // server's message on failure. What the person did last counts: it waits for a
    // sign-out under way, and a sign-out after it ends it, with the token it got.
    signIn: async function (username, password) {
      const before = signOuts;
      while (ending) await ending;
      if (signOuts !== before) throw new Error('Signed out');
      const response = await fetch('login/api/token', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ username: username, password: password, kind: 'web', label: 'web page' }),
      });
      let data = {};
      try { data = await response.json(); } catch (_) { data = {}; }
      if (!response.ok || !data.token) {
        throw new Error(data.error || 'Authentication failed');
      }
      if (signOuts !== before) {
        await end(data.token);
        throw new Error('Signed out');
      }
      sessionStorage.setItem(TOKEN_KEY, data.token);
      sessionStorage.setItem(USER_KEY, JSON.stringify(data.user));
      return data;
    },
    // Forget the token here (nothing is sent: the server may be unreachable).
    clear: function () {
      sessionStorage.removeItem(TOKEN_KEY);
      sessionStorage.removeItem(USER_KEY);
      sessionStorage.removeItem('mokuro_auth');
    },
    // Forget the token here, then revoke it on the server. A dialog says when that
    // failed or took too long: the pages load another one next, and wait for it. Who
    // has left the page by then is not told.
    signOut: async function () {
      if (IN_APP) return;
      const token = getSessionAuth();
      mokuroAuth.clear();
      signOuts += 1;
      await end(token);
    },
    // Is a sign-out waiting for its answer? A poll must not load another page meanwhile.
    signingOut: function () {
      return !!ending;
    },
  };
  window.mokuroAuth = mokuroAuth;

  function link(label, href, currentKey, key) {
    const klass = key === currentKey ? 'btn btn--secondary btn--sm' : 'btn btn--ghost btn--sm';
    return '<a href="' + href + '" class="' + klass + '">' + label + '</a>';
  }

  async function fetchNavConfig() {
    try {
      const response = await fetch('api/nav/config');
      if (!response.ok) throw new Error('bad status');
      return await response.json();
    } catch (_) {
      // A failed refresh must not turn a personal library into a hosted site.
      return null;
    }
  }

  async function renderMokuroHeaderNav(currentKey) {
    const nav = document.getElementById('header-nav');
    if (!nav) return;
    const config = IN_APP ? { serve_readers: false } : await fetchNavConfig();
    if (!config) return;
    const registration = document.getElementById('register-link');
    if (registration) registration.hidden = config.serve_readers === false || !config.registration_enabled;
    const brand = document.querySelector('.mokuro-header__brand');
    const personal = config.serve_readers === false;
    if (brand) {
      brand.href = personal ? '_admin' : './';
      const title = brand.querySelector('.mokuro-header__title');
      if (title) title.textContent = personal ? 'Mokuro Bunko' : 'Mokuro';
    }
    if (personal) {
      // The queue is always reachable from the library. Its public access
      // setting still governs visitors on a web server.
      nav.innerHTML = currentKey === 'admin'
        ? '<a class="btn btn--primary btn--sm" href="queue">OCR queue</a>'
        : link('Settings', '_admin', currentKey, 'admin') +
          (currentKey === 'queue' ? '' : link('OCR queue', 'queue', currentKey, 'queue'));
      return;
    }

    const auth = getSessionAuth();
    const user = getSessionUser();
    const isAuthed = !!(auth && user);

    const showHome = config.home_enabled !== false;
    // Without readers the catalog is not served (it answers 404).
    const showCatalog = !!config.catalog_enabled && config.serve_readers !== false;
    const showQueue = !!config.queue_show_in_nav && (!!config.queue_public_access || isAuthed);

    const parts = [];
    if (showHome) parts.push(link('Home', './', currentKey, 'home'));
    if (showCatalog) parts.push(link('Catalog', 'catalog', currentKey, 'catalog'));
    if (showQueue) parts.push(link('Queue', 'queue', currentKey, 'queue'));

    if (isAuthed) {
      if (user.role === 'admin') {
        parts.push(link('Admin', '_admin', currentKey, 'admin'));
      } else if (user.role === 'inviter') {
        parts.push(link('Invites', '_admin', currentKey, 'admin'));
      }
      parts.push(link('Account', 'account', currentKey, 'account'));
      parts.push('<button onclick="logout()" class="btn btn--secondary btn--sm">Sign out</button>');
    } else {
      parts.push(link('Sign in', 'login', currentKey, 'login'));
      if (config.registration_enabled) {
        parts.push(link('Register', 'register', currentKey, 'register'));
      }
    }

    nav.innerHTML = parts.join('');
  }

  window.renderMokuroHeaderNav = renderMokuroHeaderNav;

  document.addEventListener('DOMContentLoaded', function () {
    const nav = document.getElementById('header-nav');
    if (!nav) return;
    const current = nav.getAttribute('data-current');
    if (current) {
      renderMokuroHeaderNav(current);
    }
  });
})();

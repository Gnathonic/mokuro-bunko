// How the pages' status polls ask the server again and again: the catalog's OCR status,
// the admin panel's storage, status, processors, utilisation and presets, the app's
// dashboard and log view. A page can stay open for weeks, so a bare setInterval is
// refused in these files unless its line says why (the check is in
// crates/bunko-server/tests/web_load_order.rs); the queue page, the activity panel, the
// update card and the job and install follows do not use this yet.
//
//   const poll = mokuroPoll((signal) => apiGet('/x', signal).then(show), { every: 2000 });
//   poll.stop();
//
// - One request at a time: the next one is timed from the end of the last.
// - None while the page is hidden; one at once when it is shown again.
// - After a failure (`run` throws, or answers false) the wait doubles, up to a minute
//   or `maxEvery`.
// - Once stopped, never again, also when a request is still out. `run` checks
//   `poll.stopped` after an await before it touches what a newer poll may own.
(function () {
  'use strict';

  // run(signal): one round; its promise ends the round. `signal` is aborted after
  // `timeout` ms or by stop(). `signal.why` is then the error to throw: an Error after
  // the timeout, an AbortError after stop() (nobody waits, show nothing). It stands in
  // for `signal.reason`, which many browsers in use do not have.
  // options: `every` ms between rounds, or a function giving it; `first` ms before the
  // first one (default `every`); `when()`: false skips a round; `whileHidden: true`;
  // `timeout` ms (default 2 minutes: long enough for a slow connection); `maxEvery` ms,
  // the longest wait after failures.
  window.mokuroPoll = function (run, options) {
    let timer = null;
    let out = null; // the AbortController of the round that is out
    let failures = 0;
    let missed = false; // a round came due while the page was hidden

    const every = () => (typeof options.every === 'function' ? options.every() : options.every);
    const hidden = () => document.hidden && !options.whileHidden;

    function arm(ms) {
      clearTimeout(timer);
      timer = setTimeout(round, ms);
    }

    function wait() {
      const ms = every();
      return failures ? Math.max(ms, Math.min(ms * Math.pow(2, failures), options.maxEvery || 60000)) : ms;
    }

    // `stop`: a stop outranks a timeout that came first, while the read is still out.
    function end(which, why, stop) {
      if (which.signal.aborted && !stop) return;
      which.signal.why = why;
      if (!which.signal.aborted) which.abort();
    }

    // Without AbortController a request runs on; the readers still drop its answer.
    // There the timer cannot unblock a fetch that never settles: the round waits for it.
    function controller() {
      if (window.AbortController) return new AbortController();
      const signal = { aborted: false };
      return { signal: signal, abort: () => { signal.aborted = true; } };
    }

    async function round() {
      if (handle.stopped || out) return;
      clearTimeout(timer);
      missed = hidden();
      if (missed) return; // armed again when the page is shown
      if (options.when && !options.when()) { arm(every()); return; }
      const mine = controller();
      out = mine;
      const limit = setTimeout(() => end(mine, new Error('no answer from the server')), options.timeout || 120000);
      let ok;
      try {
        ok = (await run(mine.signal)) !== false;
      } catch (_) {
        ok = false;
      }
      clearTimeout(limit);
      out = null;
      failures = ok ? 0 : failures + 1;
      if (!handle.stopped) arm(wait());
    }

    function shown() {
      if (missed && !document.hidden) round();
    }

    const handle = {
      stopped: false,
      stop: function () {
        handle.stopped = true;
        clearTimeout(timer);
        document.removeEventListener('visibilitychange', shown);
        if (out) end(out, new DOMException('stopped', 'AbortError'), true);
      },
      // A round now, unless one is out.
      now: round,
    };
    document.addEventListener('visibilitychange', shown);
    arm(options.first === undefined ? every() : options.first);
    return handle;
  };
})();

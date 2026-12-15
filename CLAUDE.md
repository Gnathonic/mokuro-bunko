# CLAUDE.md

Guidance for coding agents working in this repository.

## NEVER NAME A DEPLOYMENT. EVER.

**This is the one rule with no exceptions and no judgement calls. No deployment
is ever named in this repository.** That means:

- nobody's public mokuro-bunko instance, and no community or third-party server;
- none of the maintainer's own servers, NAS boxes or containers;
- no test, staging or rehearsal host.

Never write a real instance's domain, hostname, URL, IP address (public or
LAN), machine name, container name, port mapping or admin path. Nowhere means
nowhere:

- code, comments, tests and fixtures;
- docs, the deploy templates and compose files, the README and this file;
- the CHANGELOG, commit messages and branch names;
- PR titles and bodies, issue comments and release notes.

Use reserved names instead:

- the domains `example.com`, `example.net` and `*.test`, plus `localhost`;
- the documentation addresses `192.0.2.x`, `198.51.100.x` and `203.0.113.x`.

A made-up private address in a test (`192.168.1.5`) is nobody's machine. A real
one never goes in, not even in a test.

- A user's bug report may quote their server. Leave it in their text, and never
  repeat it in ours.
- Before every commit and every push, check the diff, the commit messages and
  the PR body for hostnames and IP addresses.
- If a deployment's name turns up anywhere in the tree, removing it is the first
  job, before anything else.
- This rule itself names none. Keep it that way: never add a "for example" here.

The only real addresses the repo carries are Mokuro Reader's own origins. They
are the default client, CORS origin and reader link (`crates/bunko-core/src/config.rs`).

## Tests and the time limit

- While editing, run what the change touches: `cargo xtask suite -p <crate>`. More
  than one `-p` is fine.
- The whole suite is `cargo xtask suite`. It belongs to the commit: the `pre-commit`
  hook runs it. Do not run it after every edit, and never in a loop.
- `cargo xtask suite setup` turns the hook on in a clone. Add `--enforce` on a machine
  fast enough to hold the limits.
- The limits: a warning over 3 minutes (build and tests together), a stop at 4 minutes
  of test time. A test is reported at 20 s and failed at 60 s. The stop and the 60 s
  failure apply where a clone has turned enforcement on (`suite setup --enforce`);
  elsewhere they are reported, not enforced.
- A `SLOW` summary line means the whole command took over 3 minutes. After a cold
  build it is expected. A warm run that warns is a regression: find the slow test in
  the output and fix it, or say so in the report.
- In a clone where the hook is not on, run `cargo xtask suite` once yourself before
  committing.
- A `STOPPED` run: read the load in the summary. One retry is allowed. A second stop is
  reported, not retried.
- `git commit --no-verify` is the owner's. An agent whose commit is blocked by
  something it did not change stops and reports it.
- A new test that waits on a production timer gets a test setting for that timer, not a
  longer limit.

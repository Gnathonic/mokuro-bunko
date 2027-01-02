# bunko-cloudsim

One HTTP server that plays Google Drive v3, Microsoft Graph (OneDrive) and MEGA for
tests, with a control API for tokens, faults, seeding and accounting. Bunko's driver
tests run on its library form; the reader's provider suite and the interop rig run
against the binary. Nothing here talks to a real cloud. Design: §6 of
`docs/design/interop-testing.md`.

## Running it

```sh
cargo run -p bunko-cloudsim -- --port 0 --seed-dir ./fixture --seed-account default
```

The first line on stdout is `listening on http://HOST:PORT`; after that it logs one line
per request to stderr. A second listener on the same host (its own port, so its own
origin) serves OneDrive's pre-authenticated URLs. It stops on SIGINT or SIGTERM (Ctrl-C on Windows).

| Option | Meaning |
|---|---|
| `--port N` | Listen on port N; `0` (the default) picks a free one. |
| `--host ADDR` | Listen address (default `127.0.0.1`). |
| `--base-url URL` | The address clients reach it at, used in the URLs it hands out (default `http://HOST:PORT`). |
| `--preauth-port N` | The second listener, for OneDrive's pre-authenticated URLs (default `0`: a free port). |
| `--preauth-host NAME` | Advertise the second listener by this host name (its port stays its own): for clients that keep a token across a redirect that changes only the port, as jsdom's XHR does. The reader's suites start it with `--preauth-host localhost`. |
| `--preauth-base-url URL` | The address clients reach the second listener at (default: `--base-url` with the second port, else `http://HOST:PORT2`). |
| `--seed-dir DIR` | Seed every provider's account with DIR's files, and create the MEGA account `NAME@cloudsim.test` with password `cloudsim`. |
| `--seed-account NAME` | The account `--seed-dir` fills (default `default`). |

In Rust tests: `let sim = bunko_cloudsim::start().await;`, then `sim.drive_api_base()`,
`sim.graph_api_base()`, `sim.mega_origin()` and `sim.token_url(provider)` for the driver
configs, `sim.drive(account)` / `sim.onedrive(account)` / `sim.mega(account)` for the
state and knobs. Dropping the `CloudSim` fails the test if it recorded a violation.

## Prefixes

| What | Where |
|---|---|
| Drive v3 (`GDriveConfig.api_base`) | `{base}/google` (uploads under `{base}/google/upload/drive/v3/...`) |
| Graph v1.0 (`OneDriveConfig.api_base`) | `{base}/graph/v1.0` |
| OneDrive download, upload-session and copy-monitor URLs | `{preauth}/graph/{preauth,upload,monitor}/{account hex}/{id}` (no token), where `{preauth}` is a second listener: another origin, so a client following the download redirect drops its token as it would for Microsoft's storage hosts. `GET /_sim/health` names it |
| MEGA gateway (`ClientConfig.api_origin`, megajs `gateway`) | `{base}/mega/` |
| OAuth refresh (`OAuthClient.token_url`) | `{base}/oauth/google/token`, `{base}/oauth/microsoft/token` |
| Control API | `{base}/_sim/` |

State is per (provider, account). A bearer token picks the account; MEGA picks it by
session id, or by the email of a login. Every MEGA password sign-in is a session of its
own with its own `sek`, beside the one `/_sim/mega/account` hands out, as on MEGA: Bunko
and a reader signed in to one account each resume with their own key, and one logging
out leaves the other signed in. MEGA also takes the file attributes megajs puts on an
image it uploads (`ufa`, the bytes POSTed to the URL it answers, `pfa`; a fetch lists
the node's `fa`). Every response carries permissive CORS.

Writes are stamped on the wall clock, the one every response's `Date` header shows (and
at least a millisecond after the account's previous stamp, so stamps stay distinct; a
second on MEGA, whose `ts` is in seconds). Bunko's lease ages its marker as `Date` minus
the marker's modified time; a clock of the simulator's own made every marker look old,
and one running ahead keeps a marker fresh past its ttl. So a `/_sim/node` time, past or
future, is that node's alone and never moves the write clock.

## Control API

JSON in and out. `account` defaults to `default`; `provider` is `google`, `microsoft` or
`mega`. A bad control call is `400 {"error": ...}`.

| Call | Does |
|---|---|
| `GET /_sim/health` | `{"ok":true,"providers":["google","microsoft","mega"],"preauth":"<second listener>"}` |
| `POST /_sim/token {provider, account}` | A new grant: `{access_token, refresh_token, expires_in}` (Google and Microsoft) |
| `POST /_sim/token/revoke {token}` | Kill the grant: API calls 401, refresh answers `invalid_grant` |
| `POST /_sim/token/expire {token}` | The access token 401s; its refresh token still works |
| `POST /_sim/mega/account {account, email, password}` | Enable password login for a MEGA account; answers `{ok, session}`, the account's saved session (what a connected server keeps in its credentials) |
| `POST /_sim/seed {provider, account, files: [{path, content_base64}]}` | Create folders along each path and put the file (replacing one already there) |
| `GET /_sim/files?provider=&account=` | `[{path, size, sha256}]` of every live file |
| `POST /_sim/node {provider, account, parent_id? \| parent_path?, name, folder?, content_base64?, created?, modified?}` | One new file or folder, answered with its own `/_sim/tree` row (`{id, …, modified, …}`, the stamps as made): always a new node, beside any of the same name (two `mokuro-reader` folders, say), which `seed` cannot make. The parent is a folder id (MEGA: also `ROOT0000` or the rubbish bin `RUBBISH0`), else the folders of `parent_path` from the root (created where missing; the first where names repeat), else the root. `created` and `modified` are RFC 3339; either alone stands for both, neither is the simulator's clock. MEGA keeps one time (`ts`): the modified one. OneDrive answers a name the parent has (case folded) with Graph's `409 nameAlreadyExists` |
| `GET /_sim/tree?provider=&account=&include_trashed=1&include_deleted=1` | `[{id, parent_id, name, folder, size, sha256, created, modified, trashed}]`, every node but the roots, by id; `trashed` is true in the trash or under a trashed folder (OneDrive: deleted), and such nodes are listed only with `include_trashed=1`. Folders have `size` 0 and `sha256` null. `include_deleted=1` adds the nodes deleted for good (Drive's `files.delete`, MEGA's `d`), as they last were, with `deleted: true` and `trashed: true` (MEGA's `sha256` null): what a test reads to know every name the account ever held. OneDrive keeps such items as deleted rows already |
| `GET /_sim/content?provider=&account=&id=` | One file's bytes as the provider stores them (MEGA's decrypted), by its `/_sim/tree` id: what a test reads to check a file it did not write, MEGA's being encrypted on the wire. `404` for a folder or an unknown id |
| `POST /_sim/fault {provider, account, method?, path_has, status, reason, retry_after?, times?}` | The next `times` (default 1) matching Drive or Graph requests get `status` with the provider's error body for `reason` |
| `DELETE /_sim/fault {provider, account}` | Lift what is left of the account's faults (MEGA: of its `fail_command`s) |
| `POST /_sim/knobs {provider, account, <knob>: value, ...}` | Drive and OneDrive: `strict_bunko` (check on every request what Bunko's driver must always send: `keepRevisionForever=false`, `$top`). Drive: `page_size`, `reverse_listing`, `sha256`, `keep_revisions`, `revisions_forbidden`, `interrupt_chunk`, `down_after_interrupt`, `session_down`, `quota_limit`. OneDrive: `page_size`, `interrupt_fragment`, `down_after_interrupt`, `session_down`, `send_ctag`, `storage_ctag`, `ignore_range`, `permanent_delete`, `quota_total`, `lost_below`. MEGA: `eagain`, `overquota`, `bandwidth_509`, `garbage_download`, `require_hashcash`, `drop_upload_at`, `lose_cursor`, `kill_session` (every session of the account answers `-15`; a password sign-in opens a new one), `fail_command {command, code, times?}` (the next `times`, default 1) |
| `GET /_sim/log`, `DELETE /_sim/log` | `[{seq, provider, account, method, path, class, units, bytes_in, bytes_out, status}]`; `class` is `list`, `metadata`, `download`, `upload`, `write`, `delete`, `changes` or `auth`; `units` is 1 per Drive request; MEGA entries add `error`, the code MEGA answered in its 200 body (the batch's, else its first command's: `-3` when `eagain` fires). Provider requests only: no control call is logged |
| `GET /_sim/violations`, `DELETE /_sim/violations` | Requests the simulator could not accept (it answered them 4xx); `DELETE` clears them and answers the ones it cleared |
| `POST /_sim/reset` | Forget every account, token, log entry and violation |

## Example

```sh
$ bunko-cloudsim --port 0 &
listening on http://127.0.0.1:41234
$ S=http://127.0.0.1:41234
$ curl -s -XPOST $S/_sim/seed -H 'content-type: application/json' \
    -d '{"provider":"google","files":[{"path":"mokuro-reader/A/v1.cbz","content_base64":"aGVsbG8="}]}'
{"seeded":1}
$ T=$(curl -s -XPOST $S/_sim/token -H 'content-type: application/json' \
    -d '{"provider":"google"}' | jq -r .access_token)
$ curl -s -H "authorization: Bearer $T" \
    "$S/google/drive/v3/files?q=name%3D'v1.cbz'" | jq '.files[0].name'
"v1.cbz"
$ curl -s $S/_sim/log | jq '.[0] | {class, units}'
{"class":"list","units":1}
```

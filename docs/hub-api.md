# pm-hub HTTP API (v1)

The sync hub (`crates/pm-hub`, README §Sync & hub). Clients push their
local op log, pull everyone else's ops, and merge with the same `pm-core`
rules; the hub stores ops opaquely and hands out the one transport order.
JSON in, JSON out.

## Auth

Every route except `GET /health` is under `/w/{workspace}/` and needs
`Authorization: Bearer <token>` with a token minted for that workspace
(`pm-hub token create <name> --workspace <id> --actor <pattern>|--any`,
AGT-1388). Any auth
failure — no header, a malformed one, an unknown or revoked token, a
token for another workspace, a workspace that does not exist — is the
same bare `404` an unknown route gets, so a caller without a grant learns
nothing (think-hub precedent). A wrong method on a real route is that
404 too.

A revoked token's row is kept, with its `revoked_at`, as an audit trail;
`pm-hub` never purges revoked tokens (AGT-2434).

### Transport security

- **Client to hub.** The bearer token rides every request, so `pm hub
  login` refuses an `http://` URL unless the host is loopback (`localhost`,
  `127.0.0.0/8`, `::1`) and exits 2. A non-loopback `http://` URL already in
  config.toml is refused by `pm hub status` and every sync/claim call with
  a message to re-login over `https://`.
- **Hub to Postgres.** `DATABASE_URL`'s `sslmode` picks the transport
  (AGT-1451): absent or `disable` is plaintext — correct for Railway's
  private network (`postgres.railway.internal`) and loopback, and what
  production uses. An *absent* `sslmode` prints one notice line on stderr
  when the first connection is made (`pm-hub: notice: the database URL
  sets no sslmode, …`; AGT-1467), so a database moved off the private
  network without one is not silently plaintext; `sslmode=disable` states
  the choice and prints nothing. `prefer` tries TLS first and falls back to
  plaintext as libpq does (AGT-1467): plaintext when the server offers no
  TLS, and — logged on stderr — when the TLS attempt fails (e.g. a
  certificate the bundled roots do not verify). Like libpq's `prefer`, it
  stops only a passive listener. `require`, `verify-ca` and `verify-full` all use TLS
  via rustls with the bundled Mozilla roots (`webpki-roots`) and always
  verify the certificate chain and host name; there is no
  accept-any-certificate mode, so a private-CA or self-signed server is
  refused. Use TLS for any `pm-hub token ...` run from outside the private
  network or any deployment reaching Postgres over a public address. The
  same applies to the admin CLI, which shares the connect path.

`503` with an empty body means the hub could not reach Postgres; retry.

### Token actor bindings (AGT-1450)

A token authenticates a *machine*, and one machine pushes for several
actors (README decision A7: the owner, `pm-sync`, its `claude:*`
agents). Each token therefore carries a set of **actor patterns** it may
author ops as (`tokens.actors`, schema version 4):

| Pattern | Matches |
|---|---|
| `matt` | exactly the actor `matt` |
| `claude:*` | any actor starting `claude:` (a trailing `*` is a prefix match; `*` may appear only at the end) |
| `*` | any actor |

A binding limits what a token may **write**, not what it may read: any
token for the workspace, whatever its patterns, can pull the full op log
(AGT-2434).

- `pm-hub token create <name> --workspace <id> --actor <pattern> …`
  (repeat `--actor` or comma-separate) mints a bound token;
  `pm-hub token create <name> --workspace <id> --any` mints an
  unrestricted one (recorded as `*`, with a note). One of the two is
  **required** (AGT-1463): a plain `create` is a usage error rather than
  a silent any-actor token. Give `--any` only to the machine that seeds
  the workspace (see below). Tokens minted earlier are not touched.
- `pm-hub token bind <id> --actor <pattern> …` replaces a live token's
  patterns (effective on its next request, no restart). `--actor '*'`
  makes it explicitly unrestricted.
- A token minted before bindings existed has `actors = NULL`: it stays
  **unrestricted** ("legacy") and `pm-hub token list` shows it as `any
  (legacy, unbound)` until `token bind` restricts it. `token list` has
  an `ACTORS` column: `ID WORKSPACE NAME ACTORS CREATED REVOKED`.

On push, every **fresh** op's `actor` must match one of the token's
patterns (`400 actor_not_allowed` otherwise, batch refused whole). An op
the workspace already has is acknowledged whoever authored it — nothing
is stored for it. The actor `hub` is reserved for the hub's own ops:
once the workspace is seeded no client may push it (`400
reserved_actor`, whatever the token); while seeding, only an
unrestricted token (legacy or `*`) may — a hub-to-hub reseed carries the
old hub's number ops. **Seeding** is otherwise ordinary pushing: a
seed's historical ops keep their original actors, so seed with a token
whose patterns cover every actor in the log (an unrestricted one, or
e.g. `matt,pm-sync,claude:*`) — including every actor the log's
payloads name (below).

**Actors named in payloads (AGT-1463).** The same two rules apply to
every payload field of a fresh op that names an actor:

| Kind | Field |
|---|---|
| `claim` | `assignee` |
| `hold.set` | `hold.by` |
| `field.set` (`field: assignee`) | `value`, when not `null` |
| `actor.upsert` | `id` |

A bound token therefore cannot claim, hold or assign a ticket in
another actor's name, nor register an actor it could not act as (`400
actor_not_allowed`, `reason` naming the kind and field; `400
reserved_actor` for `hub`). Two cases pass this check from any token:
unassigning (`field.set assignee null` names nobody; once seeded it is
still judged against the current holder, see AGT-2428 below), and a
`field.set assignee` whose value is the ticket's **current** assignee
at the hub at that point in the batch — it changes nothing, and it is
what a client logs to reconcile after the hub refused its claim
(`field.set assignee` to `rejected.taken_by`, see
[Claims](#claims-agt-1392)). An assignment to a
third actor made on a bound token's machine is refused whole with the
rest of its batch, so bind a machine's token to every actor it assigns
work to (or use `--any`).

**Assignments are arbitrated like claims (AGT-1482).** Once the
workspace is seeded, a bound token's `field.set assignee` naming an
actor goes through the same admissibility as a `claim`
(`TicketView::claim_admissible`, see [Claims](#claims-agt-1392)): it is
admitted only on a ticket that is unstarted and unassigned, and otherwise
refused exactly like a losing claim — `seq: null, stored: false,
rejected: {…}` in a `200`, nothing stored, the rest of the batch landing.
Without it a bound token could skip the `claim` and write itself in as
the assignee of a ticket another actor had won. Exempt: restating the
ticket's current assignee (the reconcile write above, which changes
nothing), unassigning (`null`), seed mode (history, as for claims), and
unrestricted tokens (legacy, `--any`, `*` — the operator, who may author
as anyone and reassigns work deliberately). `pm sync` treats such a
refusal as it treats a refused claim: acknowledged, reconciled to
`rejected.state` / `rejected.taken_by`, and reported with the op's
`kind`.

**Releasing a held ticket (AGT-2428).** Once seeded, a bound token's
unassign (`field.set assignee null`) and its `state.transition` out of a
started state (to any other state) are admitted only if the ticket has
no assignee or the token's binding permits the current one. Otherwise
the op is refused like a losing claim — `rejected` with `code:
held_by_another`, `taken_by` the holder, `at` the stamp of the write that
set the assignee, nothing stored — and the ticket stays held. Without
this a bound token could unassign another actor's ticket, move it back
to an unstarted state and claim it, all in one batch. A token bound to
`claude:*` still releases and re-claims a ticket another `claude:` actor
holds (build loops recover abandoned work this way); a ticket held by an
actor outside the binding is freed by that actor's own token or an
unrestricted one. Restating the current state, seed mode and unrestricted
tokens are not judged.

**Why document identity relies on this (AGT-1467).** A project's
design doc and named documents go to the *earliest* binding
(`project.doc_add` / the create's `doc_id`), and a binding stamped before
the project's `project.create` counts only when its `actor` is the
creator's (`pm_core::DocClaims`, AGT-1464). That `actor` is a field the
op's writer fills in; what stops a peer from backdating a
`project.doc_add` to `hlc 0` under the creator's actor (or `migrate`,
migration 0007's creator) is this binding: the push is `400
actor_not_allowed` unless the token is bound to that actor or
unrestricted — a token that could author as the creator anyway. Legacy
and `--any` tokens are therefore as trusted as the creator; bind every
other machine's token to its own actors.

**Ending the seed (AGT-1463).** `POST /w/{workspace}/seeded` is one-way
and sets the number floor, so only an unrestricted token (legacy, `--any`
or bound to `*`) may call it; a bound token gets `400 seed_not_allowed`
while the workspace is seeding (and the usual `409 already_seeded` once
it is not). A structured 400 rather than the auth 404: the token is valid
for the workspace, and `pm sync` reports a 400's `reason`.

**Seeded numbers (AGT-1482).** For the same reason only an unrestricted
token may push the seed's `field.set number` ops: the largest seeded
number becomes the floor the seed's end adopts (one at `2^53-1` would
leave the allocator nothing to issue), and a number taken now is refused
to the real seed as `duplicate_number`. A bound token's number op while
seeding is `400 number_not_allowed` (its `reason` names the token), and
the batch is refused whole.

**Config before the seed (AGT-2429).** The first config op
(`workspace.set`, `state.upsert`, `actor.upsert`) fixes the workspace
Ulid every later config op must match (`400 foreign_workspace`
otherwise), so while the workspace is seeding, or has no config yet,
only an unrestricted token may push one. A bound token's config op then
is `400 config_not_allowed` (its `reason` names the token and the op's
kind), and the batch is refused whole. Without this, a bound token on a
fresh workspace could pin a random Ulid and leave every batch of the
real seed that carries config refused for good. Once the workspace is
seeded and has config, bound tokens push config ops as before.

**Rollout (AGT-1450).** Deploying this hub runs migration 4 (`ALTER TABLE tokens
ADD COLUMN IF NOT EXISTS actors text[]`), which only adds a nullable
column: every existing token, including the Studio's `studio` token,
keeps authenticating and keeps pushing as any actor exactly as before.
To restrict it afterwards, run `pm-hub token list` to confirm the
actors in use, then `pm-hub token bind <id> --actor matt --actor pm-sync
--actor 'claude:*'` (adjusting to that machine's actors). The admin
subcommands refuse to run against a schema other than the one they were
built for, so upgrade (start) the hub before using a newer `pm-hub token
…` locally.

## Deployment

Environment:

- `DATABASE_URL` (required): the Postgres URL the server serves with —
  auth, pulls, pushes — and the admin subcommands (`pm-hub token …`) use.
- `PORT` (default 8080; Railway sets it).
- `MIGRATION_DATABASE_URL` (optional, AGT-1463): when set, the start-up
  migration (DDL, plus migration 3's view backfill) runs on a connection
  to this URL, which is closed once the schema is current; the server
  itself never uses it. Unset, the migration runs over `DATABASE_URL`, as
  before — the default deployment is unchanged. Same `sslmode` rules as
  `DATABASE_URL`.

**Least privilege.** With `MIGRATION_DATABASE_URL` set to a role that
owns the schema, `DATABASE_URL` can be a role that reads and writes rows
but cannot change or drop tables. The hub never deletes rows outside a
migration. One-time setup, run as the owner role (here the Railway
default `postgres`; `pm_hub_app` is an example name):

```sql
CREATE ROLE pm_hub_app LOGIN PASSWORD '<secret>';
GRANT CONNECT ON DATABASE railway TO pm_hub_app;
GRANT USAGE ON SCHEMA public TO pm_hub_app;
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
-- Tables and sequences migrations create later:
ALTER DEFAULT PRIVILEGES FOR ROLE postgres IN SCHEMA public
    GRANT SELECT, INSERT, UPDATE ON TABLES TO pm_hub_app;
ALTER DEFAULT PRIVILEGES FOR ROLE postgres IN SCHEMA public
    GRANT USAGE, SELECT ON SEQUENCES TO pm_hub_app;
-- Tables that already exist (an upgraded hub):
GRANT SELECT, INSERT, UPDATE ON ALL TABLES IN SCHEMA public TO pm_hub_app;
GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO pm_hub_app;
```

Then set `MIGRATION_DATABASE_URL` to the owner's URL and `DATABASE_URL`
to `pm_hub_app`'s (`crates/pm-hub/tests/health.rs`
`a_separate_migration_role_leaves_the_server_dml_only` runs exactly
this). The default privileges are tied to the role that runs the
migrations: if that role changes, re-run the grants for it.

**Health checks.** Railway ignores a Dockerfile `HEALTHCHECK` and config-as-code
(`railway.toml`); it gates traffic on `/health` only when the service's
Healthcheck Path setting is `/health` (Settings → Deploy in the dashboard). The image also declares `HEALTHCHECK CMD ["pm-hub",
"healthcheck"]` for `docker run` and other runtimes: that subcommand
GETs `http://localhost:$PORT/health` (IPv4, then IPv6 loopback) and
exits 0 only on a 200 — the image has no curl.

**Image.** Base images and the test Postgres
(`crates/pm-hub/tests/common/mod.rs`) are pinned by digest (AGT-1452,
AGT-1463). The build stage copies only `Cargo.toml`, `Cargo.lock`,
`crates/` and `.build-sha` from the context.

## `GET /health` (open)

```json
{"status": "ok", "schema_version": 6, "op_version": 1, "build": "<git sha>"}
```

`schema_version` is read live from the database; `op_version` is the
`pm_core::OP_VERSION` this build writes and understands. `build` is the
git sha the binary was built from (`PM_HUB_BUILD_SHA` at build time;
`"unknown"` when unset). `scripts/deploy-hub.sh` writes the sha to
`.build-sha` in the upload (`railway up` ships no `.git` and takes no
build args), the Dockerfile passes it to cargo, and the script waits for
`/health` to report it. `pm sync` reads `schema_version` before pushing
a `redact` and refuses to send one to a hub below 6 (AGT-2551).

## `GET /w/{workspace}/whoami`

The token's workspace and name — a probe for `pm hub login` — and the
workspace's sync mode.

```json
{"workspace": "saltline", "token_id": 3, "name": "studio", "seeded": false}
```

`seeded: false` means the workspace is still in **seed mode** (see
[Ticket numbers](#ticket-numbers-agt-1391)): the first sync (AGT-1396)
has yet to upload the client's log and end the seed. `true` means the
hub is the workspace's authority for numbers and claims. `seeded` is read from the
database, so this route can answer `503` after the token authenticated
(a transient database error; retry).

## `POST /w/{workspace}/ops` — push (AGT-1389)

Request: `{"ops": [<op>, ...]}`, each op in the op log's wire format,
exactly the JSON `pm backup` writes one per line:

```json
{"op_id": "01K6…", "hlc": {"wall_ms": 1790000000000, "counter": 0},
 "actor": "studio", "entity": "01K6…", "kind": "label.add",
 "payload": {"label": "x"}, "version": 1}
```

Byte payloads (`body.edit`, `project.doc_add`) are base64 in `payload`
(AGT-1378). The hub parses each op as a `pm_core::Op` to reject a
malformed one and to fill its indexed columns (`op_id`, `hlc`, `actor`,
`entity`, `kind`), and stores the op's JSON text exactly as received — a
pull serves the same bytes back. An op's `version` may not be newer than
the hub's `op_version`.

**Stamps (oaudit 2026-09-30).** Every op's `hlc` is checked before
anything is stored or folded, so a forged stamp can neither crash a
replica nor win every last-writer-wins register forever:

- `wall_ms` must be at most `i64::MAX` (both stores keep it in a signed
  64-bit column) and `counter` at most `u32::MAX - 1` (so a clock that
  receives it can still advance) — else `400 invalid_stamp`;
- `wall_ms` may be at most **one day** (`pm_core::MAX_FUTURE_SKEW_MS`,
  86 400 000 ms) ahead of the hub's own wall clock at the time of the
  push — else `400 future_stamp`. A client whose clock runs more than a
  day fast must fix it before it can push.

There is no lower bound: stamps from the past are always accepted, so a
seed's historical ops (years old, or `wall_ms` near 0 from an import)
land as before. A replica applies the same range checks to every op it
pulls (`pm_store::Store::apply_pulled` → `StoreError::InvalidStamp`,
never a panic), with a far looser future bound of 365 days
(`pm_store::PULL_MAX_FUTURE_SKEW_MS`) so a replica whose own clock runs
behind still pulls honest ops; a local commit and `pm backup --restore`
use seven days (`pm_store::LOCAL_MAX_FUTURE_SKEW_MS`, AGT-1482: a local
stamp is only ahead of the wall clock when something dragged the log
ahead or the clock is slow, and a restored backup is history).
`pm_core::Clock` never overflows its counter: a spent counter rolls into
the next millisecond.

**Stamps are unique (AGT-2456).** The merge rules break ties on
`(hlc, actor)` and assume no two ops share the pair. Two machines running
as the same actor can produce two such ops, and replicas would then keep
whichever one they saw first. So a fresh op whose `(hlc, actor)` another
op of the workspace already has (stored before, or earlier in the same
batch) is `400 duplicate_stamp`, and the batch stores nothing. The op that
reached the hub first keeps the stamp. `pm sync` answers the refusal by
giving the named op, and every outbox op after it, a fresh stamp
(`pm_store::Store::restamp_outbox`: same op ids and order, derived tables
rebuilt) and pushing again. None of those ops had reached the hub, so no
other replica has seen the old stamps. The op id check comes first, so
re-pushing an op the hub already has is acknowledged as before. A replica
applies the same rule on every path into its log (`StoreError::DuplicateStamp`).
On pull, the hub's op wins: a local op holding its stamp that the hub has
not acknowledged is re-stamped first, and any other holder means the
pulled op is refused into quarantine. That case only arises with a log
stored before this check, and every replica refuses the same op.
Duplicates already stored are left alone.

**Redactions (AGT-2427).** A `redact` op (`{"kind": "redact", "payload":
{"targets": ["<op_id>", …]}}`, `entity` = the ticket, or a project
document's `doc_id`) erases the text of the ops it names. Inside the push
transaction the hub rewrites the stored `op` of every target that is an op
of the redact's entity with `pm_core::Op::redacted`: a title, comment body
or hold reason becomes `[redacted]`, a `body.edit` update becomes a Loro
update that adds nothing, and the op id, stamp, actor, entity, kind,
version and every other field stay. It then refolds the ticket's view from
the rewritten log. The order does not matter: a target pushed after its
redact is stored already rewritten, and a redact and its target may share
a batch. Pulls serve the rewritten JSON, so the original text is gone from
the hub's database, not just hidden. A target of a kind with no such text
(a label, a claim, …), or of another entity, is left alone.

- A `redact` with no targets, more than 10,000
  (`pm_core::MAX_REDACT_TARGETS`), or itself as a target is `400
  invalid_redact`.
- An unrestricted token may redact any op. An actor-bound token may
  redact only ops it could have written: every target must already be
  stored (or come earlier in the batch) as an op of the redact's entity,
  authored by an actor its binding permits; otherwise `400
  redact_not_allowed`, and the batch stores nothing. So an agent token can
  erase its own comment but not a person's. `pm sync` answers the refusal
  by dropping that redact from its outbox and reporting it, so the rest of
  the outbox still goes up.
- A hub from before redaction (schema 5 or older) refuses a `redact` as
  `invalid_op` (`unknown variant`); `pm sync` reports that the hub needs
  upgrading. Deploy the hub first.
- A replica applies a redact the same way on every path into its log
  (pull, local commit, restore), including to a target parked in its sync
  quarantine.

**Stamps in payloads (AGT-1482).** A `field.set archived_at` value and a
`hold.set`'s `hold.at` are stamps too, copied into the ticket and stored
as integers. They get the same two checks (`pm_core::Op::check_payload_stamps`):
out of range is `400 invalid_stamp`, more than a day ahead of the hub's
clock `400 future_stamp` (the `reason` starts `payload <field>`). They are
not bounded by the op's own stamp: `pm import vault` writes a ticket's
archive month, which can postdate the op carrying it.

Response `200`, one entry per op **in batch order**, plus the number of
every ticket a `ticket.create` in the batch made (see [Ticket
numbers](#ticket-numbers-agt-1391)):

```json
{"ops": [{"op_id": "01K6…", "seq": 42, "stored": true},
         {"op_id": "01K6…", "seq": 17, "stored": false}],
 "numbers": [{"entity": "01K6…", "number": 1378, "seq": 43, "allocated": true,
              "op": {"op_id": "01K6…", "hlc": {"wall_ms": 1790000000100, "counter": 0},
                     "actor": "hub", "entity": "01K6…", "kind": "field.set",
                     "payload": {"field": "number", "value": 1378}, "version": 1}}]}
```

- `seq` is the hub's sequence number for the op: the cursor `GET
  /ops?since=` (AGT-1390) pages by. Per workspace, seqs are assigned in
  commit order — an op with a smaller seq is never committed after one
  with a larger seq is visible — so a puller that records the last seq it
  saw misses nothing. Within a batch, seq order is batch order and the
  batch's seqs are contiguous. Seqs are not contiguous *across* the
  hub (one sequence serves every workspace).
- `stored: false` means the workspace already had that `op_id` (from an
  earlier push, or earlier in this batch): the entry carries the existing
  seq and nothing was written. `op_id` is an op's identity; the content
  of a repeat is neither compared nor overwritten. Re-pushing an
  acknowledged batch is therefore a no-op, which is what makes an
  interrupted push safe to retry.
- A batch is all-or-nothing: on any `4xx` nothing in it was stored.
  The one per-op outcome inside a `200` is a refused `claim` (see
  [Claims](#claims-agt-1392)): its entry is `{"op_id": …, "seq": null,
  "stored": false, "rejected": {…}}`, nothing is stored for it, and the
  rest of the batch lands as usual. `rejected` is present only on such
  an entry.
- `numbers` has one entry per ticket created by a `ticket.create` in the
  batch that has a number, in the order the numbers were issued:
  `allocated: true` when this push allocated it, `false` when the ticket
  already had one (a re-pushed create, or a number the seed carried).
  `op` is the `field.set number` op exactly as the log stores it and
  `seq` its seq, so a client can apply it at once rather than wait for
  the pull that will also deliver it. Empty when nothing in the batch
  is a numbered create.
- An empty batch is `200 {"ops": [], "numbers": []}`.

Errors (all JSON, `error` names the case, `reason` says what to fix):

| Status | `error` | Extra fields | When |
|---|---|---|---|
| `400` | `invalid_op` | `index` (position in the batch), `op_id` (if the JSON had one) | an op does not parse as `pm_core::Op`, its `actor` is empty, its `version` is newer than the hub's, a `field.set number` carries a number outside `1..=2^53-1` (`pm_core::MAX_NUMBER`; a replica refuses the same on pull and local commit, and a restore leaves the ticket unnumbered, AGT-3120), or it does not fold into its ticket with `pm_core::apply` (a relation that does not touch the ticket), or it fails an admission rule (AGT-1464): a `project.create` for a project the log already has one for (`already has a project.create` — a backdated second create would move the stamp document identity is anchored to), or a `ticket.create` whose entity is already bound as a project document (`already a project document`); a replica refuses the same on every commit path, a pull included (`StoreError::DuplicateProjectCreate` / `EntityInUse`) |
| `400` | `invalid_stamp` | `index`, `op_id` | the op's `hlc.wall_ms` exceeds `i64::MAX` or its `hlc.counter` is `u32::MAX`, or so does a stamp in its payload (`archived_at`, `hold.at`; AGT-1482) (see Stamps above) |
| `400` | `future_stamp` | `index`, `op_id` | the op's `hlc.wall_ms`, or a payload stamp's (AGT-1482), is more than one day ahead of the hub's clock |
| `400` | `duplicate_stamp` | `index`, `op_id` | a fresh op's `(hlc, actor)` is already another op's in this workspace, stored or earlier in the batch (AGT-2456, see Stamps are unique above); `reason` names the op that holds it. Re-stamp the op and push again |
| `400` | `op_too_large` | `index`, `op_id` | a `body.edit` whose decoded update is over 32 MiB (`pm_core::MAX_BODY_EDIT_BYTES`, AGT-1467) — every replica would import, snapshot and re-serve it — or an op of any other kind whose payload JSON is over 1 MiB (`pm_core::MAX_OP_PAYLOAD_BYTES`, AGT-1482; the largest honest one on record is a 14 KB comment); a replica refuses the same on pull, local commit and restore (`StoreError::OpTooLarge`) |
| `400` | `invalid_id` | `index`, `op_id` | a `workspace.set prefix`, `project.create` (id or parent), `project.set parent`, or a ticket's project (`ticket.create`, `field.set project`) whose value is not a safe file-path component (`pm_core::ids::is_safe_component`: ASCII letters, digits, `-`, `_`, `.`, at most 64 bytes, not starting with `.` or `-`, not ending with `.`, not a Windows device name); a state name (`state.upsert`, `ticket.create`, `state.transition`, and — AGT-1482 — `claim`, which writes its state into the ticket like a transition) that is not `pm_core::ids::is_safe_segment` (1–255 bytes, not starting with `.` or `-`, not ending with `.` or a space, no `/`, `\`, `:`, control or Unicode format characters (AGT-2434), not a Windows device name — `CON`, `PRN`, `AUX`, `NUL`, `COM1`–`9`, `LPT1`–`9`, `CONIN$`, `CONOUT$`, any case, any extension; AGT-1467); or a `project.doc_add` name that is not `pm_core::ids::is_safe_doc_name` (`/`-separated safe segments, so no `.`/`..`, leading or trailing `/`; at most 255 bytes) — clients use these in export/backup paths (AGT-1453, AGT-1464); a replica refuses the same on pull, local commit and restore (`StoreError::InvalidId`) |
| `400` | `invalid_marker` | `index`, `op_id` | after the seed has ended: a new `field.set not_before` or `parked` whose value is not a `YYYY-MM-DD` date (or, for `parked`, `forever`) (AGT-3120, `pm_core::markers::check_op_markers`). `pm` never writes one. A seed is not held to it, so a log that already has such a value can move to a hub; replicas keep a pulled one and treat it as not set for gating |
| `400` | `invalid_redact` | `index`, `op_id` | a `redact` names no targets, more than 10,000, or itself (AGT-2427, see Redactions above); a replica refuses the same on every ingest path (`StoreError::InvalidRedact`) |
| `400` | `redact_not_allowed` | `index`, `op_id` | an actor-bound token's `redact` names an op the hub does not hold, an op of another entity, or one written by an actor its binding does not permit (AGT-2427); `reason` names the op and why. Only an unrestricted token may redact other actors' ops |
| `400` | `actor_not_allowed` | `index`, `op_id` | a fresh op's `actor`, or an actor its payload names (`claim.assignee`, `hold.by`, `field.set assignee`, `actor.upsert id`), matches none of the token's actor patterns; `reason` names the token, its patterns and the field (see [Token actor bindings](#token-actor-bindings-agt-1450)) |
| `400` | `reserved_actor` | `index`, `op_id` | a fresh op authored as `hub`, or naming `hub` in one of those payload fields — from any token once the workspace is seeded, from a bound token while seeding |
| `400` | `foreign_workspace` | `index`, `op_id` | a config op (`workspace.set`, `state.upsert`, `actor.upsert`) for a workspace Ulid other than the one this hub workspace's config already belongs to |
| `400` | `invalid_batch` | — | the body is not UTF-8 / not JSON / not `{"ops": [...]}`, or the batch has more than 1000 ops (parsing stops at the first op over the limit, AGT-3110) |
| `400` | `config_not_allowed` | `index`, `op_id` | a `workspace.set`, `state.upsert` or `actor.upsert` pushed by an actor-bound token while the workspace is seeding or has no config yet (AGT-2429; only an unrestricted token may fix the workspace's identity) |
| `400` | `number_not_allowed` | `index`, `op_id` | a `field.set number` pushed to a seeded workspace (only the hub numbers tickets then, whatever the op's `actor`), or pushed while seeding by an actor-bound token (only an unrestricted token seeds numbers, AGT-1482) |
| `400` | `duplicate_number` | `index`, `op_id` | in seed mode, a `field.set number` whose number another ticket already holds, or whose ticket is already numbered |
| `413` | `too_large` | — | the body exceeds 64 MiB (by `Content-Length`, answered before reading; or discovered while reading) |
| `408` | `body_timeout` | — | no byte of the body arrived for 30 seconds (`pm_hub::ops::BODY_IDLE_TIMEOUT`, AGT-3120), or all of it did not within 5 minutes (`BODY_READ_TIMEOUT`, AGT-2430); nothing was stored |
| `503` | `busy` | — | the hub's in-flight push budget, or this token's 128 MiB share of it, cannot fit this body right now (AGT-2430, see Limits); answered before reading the body, with `Retry-After: 1`; nothing was stored, retry |

Limits: **1000 ops per batch, 64 MiB per request body**
(`pm_hub::ops::{MAX_BATCH_OPS, MAX_BODY_BYTES}`), **32 MiB per
`body.edit` update** (decoded; `pm_core::MAX_BODY_EDIT_BYTES`, AGT-1467),
and **1 MiB per payload of any other kind** (its JSON;
`pm_core::MAX_OP_PAYLOAD_BYTES`, AGT-1482).
The byte limit leaves room for a single large op — the Studio's seed log
holds one 23 MB `body.edit` (about 17 MiB decoded) — plus a batch around
it; a client should size batches by both count and bytes.

**In-flight bound (AGT-2430).** All pushes in flight, across every
workspace, share **256 MiB of request body**
(`pm_hub::ops::PUSH_BUDGET_BYTES`). A push reserves its `Content-Length`
(rounded up to 1 MiB; the full 64 MiB when it announces none) before its
body is read and holds it until it is answered, so the memory the hub
spends buffering and parsing bodies stays bounded however many pushes
arrive. A push that does not fit is `503 busy` at once. One token's
pushes may hold at most **128 MiB** of it
(`pm_hub::ops::TOKEN_PUSH_BUDGET_BYTES`, two pushes at the limit), so a
single client cannot fill the budget and keep every other client out; a
push past its token's share is also `503 busy`, with a `reason` naming
the token's share. Reading a body is limited to 30 seconds without a
byte and 5 minutes in all (`408 body_timeout`), so a stalled upload
releases its share. `pm sync`
reports a `503 busy` as the hub being busy (retry; nothing was lost),
not as a database outage.

## `GET /w/{workspace}/ops?since=<seq>&limit=<n>` — pull (AGT-1390)

The workspace's ops with `seq > since`, in seq order, at most `limit` of
them. Both parameters are optional: `since` defaults to `0` (the whole
log), `limit` to **500** and is clamped to **1000**
(`pm_hub::pull::{DEFAULT_PAGE_OPS, MAX_PAGE_OPS}`, the push batch cap).
`kind=redact` serves only `redact` ops (below). Any other parameter, or
another `kind`, is a `400`.

**`redact` ops and older clients (AGT-2427).** A client built before
redaction (pm 0.3.0 and earlier) cannot parse a `redact` op, and its pull
fails on an op it does not understand rather than skip it. So a pull
serves `redact` ops only when the request carries the header
`Pm-Accept-Ops: redact` (a comma-separated list of the newer op kinds the
client understands; `pm` 0.4.0 and later send it on every request). For a
request without it, `redact` ops are left out of the page; the targets
they rewrote are still served, already rewritten, and are ops every build
folds. A page left empty only because every op in its range was a
withheld `redact` answers `next` = the last seq it passed over (never past
`head`), so such a client's cursor moves past them. An older client keeps
whatever text it pulled before the redaction until it upgrades: an
upgraded client's first `pm sync` fetches every redact once with
`GET /ops?since=0&kind=redact` (paging as usual; the cursor is not moved)
and applies them. `kind=redact` implies the client understands them, with
or without the header.

**Byte cap (AGT-1467).** Whatever `limit` says, a page stops before
**16 MiB** of op text (`pm_hub::pull::MAX_PAGE_BYTES`): it is the longest
run of ops from `since` whose stored JSON totals at most that, cut in the
database so the hub never buffers more. A page past `since` always holds
at least one op, so an op bigger than the cap (up to a push's 64 MiB) is
served alone and the cursor still moves. A byte-capped page is an
ordinary short page — `next` is its last seq and `next < head` — so every
client that pages until `next >= head` (all of them, old and new) needs
nothing else.

Response `200`:

```json
{"ops": [{"seq": 41, "op": {"op_id": "01K6…", "hlc": {"wall_ms": 1790000000000, "counter": 0},
                              "actor": "studio", "entity": "01K6…", "kind": "label.add",
                              "payload": {"label": "x"}, "version": 1}},
         {"seq": 42, "op": {…}}],
 "next": 42,
 "head": 1207}
```

- Each `op` is the op's JSON text **exactly as the hub stored it** — the
  bytes a client pushed, spacing and key order included (the hub never
  re-serializes an op). Ops the hub authored itself (number allocation,
  AGT-1391) are in the log like any other and come back the same way.
- `next` is the seq to pass as `since` on the next request: the last
  `seq` in `ops`, or the request's own `since` when `ops` is empty.
- `head` is the workspace's largest seq (`0` for an empty log), read in
  the same snapshot as the page. `next < head` means more ops were
  already waiting (the page hit `limit` or the byte cap); `next >= head`
  means the client had everything as of that snapshot. A client pages
  `since = next` until `next >= head`. `pm sync` refuses a page whose
  `next` moves the cursor past `head`, or past the page's highest `seq`
  when it has ops (AGT-2434): either would skip ops for good.
- The cursor is gap-safe: seqs are handed out and committed in order
  per workspace (see "How the order is kept"), so every seq at or below
  `head` is committed when `head` is read, and no op with a seq at or
  below a `next` the client has seen can appear later. Seqs are **not**
  contiguous (one sequence serves every workspace; a rolled-back push
  burns its values) — never count them or infer a missing op from a
  hole.
- `since` at or beyond `head` is `200 {"ops": [], "next": <since>,
  "head": <head>}`.
- Pulls run on a database connection of their own and read only committed
  rows, so a pull never waits for an in-flight push and never sees a
  partial batch, and a run of large pages does not hold up auth or
  `/health` (AGT-3113).

**In-flight bound (AGT-3113).** The hub builds and sends at most **16**
pull pages at once, and **4** for one token
(`pm_hub::pull::{MAX_PULLS, TOKEN_MAX_PULLS}`). A pull over either waits
up to 5 seconds for a slot (`PULL_WAIT`), so a burst of agents sharing a
token is served rather than refused, and is then `503 busy`. A page's slot
is held until the page is sent; a client that takes no byte of it for 30
seconds (`SEND_IDLE_TIMEOUT`), or not all of it within 5 minutes
(`SEND_TIMEOUT`, `pm`'s own request limit), has its connection closed mid-body, which it
sees as a failed read (the body is shorter than its `Content-Length`).
Neither moves the client's cursor: it asks again from the same `since`.
`pm` tries a busy pull three more times, a second apart, before it reports
the hub as busy; a build from before this limit reports it at once.

Errors:

| Status | `error` | When |
|---|---|---|
| `400` | `invalid_query` | `since` is not an integer `>= 0`, `limit` is not an integer `>= 1`, `kind` is anything but `redact`, the query names another parameter, or it is not decodable |
| `503` | `busy` | no pull slot came free within 5 seconds (AGT-3113); sent with `Retry-After: 1`; nothing was read, retry |

The body is `{"error": "…", "reason": "…"}`; an `invalid_query` `reason`
quotes the offending value.

### How the order is kept

Postgres's `bigserial` on its own does not commit in the order it hands
out values: two concurrent transactions can take 5 and 6 and commit 6
first, and a puller that saw 6 would skip 5 forever. Each push runs in
one transaction that first locks the workspace's row (`SELECT … FROM
workspaces … FOR NO KEY UPDATE`, held to commit) and only then inserts,
so a workspace's pushes take sequence values and commit one after
another. That row lock is the ordering guarantee, and it holds across
hub processes and anything else writing to the database.

Write transactions (pushes, seed-ends) run on a small pool of
connections (`pm_hub::writer::WRITER_CONNECTIONS`, 4) behind a
**per-workspace** in-process lock (AGT-1463; before, one connection and
one mutex served every workspace). A push first takes its workspace's
lock (FIFO), then a pooled connection: pushes to one workspace queue in
the hub holding no connection, so one workspace's run of large pushes
never parks every connection on its row lock, and pushes to different
workspaces run side by side (`crates/pm-hub/tests/ops.rs`
`a_stalled_workspace_never_blocks_another`). Reads, auth and pulls use
another connection and never wait for a push. Request bodies are still
buffered before the lock (up to 64 MiB each), within the in-flight budget
(Limits above, AGT-2430).

## Ticket numbers (AGT-1391)

Human numbers (`AGT-1391`) are allocated by one authority and never
merged (README §Conflict semantics), so a number is never issued twice
across machines and never collides with one the vault or the Studio
minted before the hub existed (the workspace's `number_floor`,
AGT-1347). On the wire a number is a `field.set number` op on the
ticket, separate from its `ticket.create` — the same op `pm new` logs
locally when no hub is configured.

A workspace is in one of two modes:

- **Seed mode** — every workspace starts here (`token create` makes it
  so; `whoami` reports `seeded: false`). The client bringing an existing
  log pushes it as is, its own `field.set number` ops included; the hub
  records those numbers and allocates none. A number that collides with
  one already recorded, or a second number for one ticket, is a `400
  duplicate_number` (the client enforces the same rules locally). A
  create the seed leaves unnumbered — a ticket made after `pm hub login`,
  pending a hub number — stays unnumbered until the seed ends.
- **Authoritative** — after `POST /w/{workspace}/seeded`. Every fresh
  `ticket.create` in a push is numbered **in the push's transaction**:
  the hub takes the workspace's `next_number`, appends its own
  `field.set number` op (actor `hub`, fresh `op_id`) to the log right
  after the batch — the batch's seqs stay contiguous and the hub's ops
  follow them — and reports it in the response's `numbers`. A pushed
  `field.set number` is refused with `400 number_not_allowed`. A
  re-pushed create (`stored: false`) allocates nothing: its ticket is
  already numbered, and the response repeats the existing number.

Allocation runs under the same per-workspace row lock that orders seqs,
so pushes to one workspace allocate one at a time, and the `numbers`
table's unique `(workspace, number)` key makes a double issue a database
error rather than a silent duplicate.

**Stamps.** The hub keeps one `pm_core::Clock` per workspace. Before
allocating it observes the greatest HLC in the batch; each hub op is
stamped with `Clock::receive` of the create's HLC, so it is strictly
later than the create, than every op in the batch, and than every op the
hub issued before. Actor `hub` is reserved for the hub, so its `(hlc,
actor)` stamps are unique and a client's LWW register for `number` takes
the hub's op as the ticket's number. Pull (`GET /ops`, AGT-1390) serves
hub ops like any other, so a client that missed a push response learns
its numbers on the next pull (pm-store clears `pending_number` when the
op arrives).

## Claims (AGT-1392)

A `claim` is the one op that is not a CRDT (README §Conflict semantics):
`claim if state is unstarted and unassigned`, decided by the authority
first-come. Once a workspace is seeded, the hub is that authority.

### The hub's view

The hub keeps, per workspace, a materialized `pm_core::TicketView` per
ticket and a `pm_core::WorkspaceView` (the states) — tables
`ticket_views` / `workspace_views` (schema version 3) — and folds every
op it stores into them **inside the push transaction, in batch order**,
with pm-core's own `apply` / `apply_workspace`: the functions pm-store's
commit path runs. The hub applies no merge logic of its own; its view of
a ticket is what a client's `pm doctor --rebuild` of the same ops
produces (state, assignee, deleted, number, title, labels, …), and
`crates/pm-hub/tests/claims.rs` checks exactly that. Hub-authored ops
(numbers) and the ops a seed carries fold like any other. Two kinds are
stored but not folded: `body.edit` (the description is a Loro document
nothing conditional reads, and the Studio's log holds a 23 MB one) and
the `project.*` kinds. Ops fold in any order (a `field.set` ahead of its
`ticket.create` starts a fresh view, as on a client). A hub upgraded over
an existing log rebuilds the views from it in the migration to version 3.

The states come only from the workspace's own `state.upsert` ops: a
workspace that has pushed no config admits no claim (nothing is
`unstarted`), as a client with no states cannot claim either. The first
config op fixes the workspace's Ulid; config for another Ulid is a `400
foreign_workspace` (pm-store's `ForeignWorkspace`).

### Arbitration

**Seeded workspace.** A pushed `claim` is admitted only if
`TicketView::claim_admissible` holds against the hub's view at that point
in the batch — the check pm-store runs locally, unchanged — and only if
it would take effect: its stamp must be later than the stamps of the
state and assignee it sets (AGT-3111, `stale_stamp` below). An admitted
claim is stored and folded. A refused one is **not stored** (no seq, no
`ops` row, never served by a pull) and its ack is:

```json
{"op_id": "01K6…", "seq": null, "stored": false,
 "rejected": {"taken_by": "claude:pm-build",
              "at": {"wall_ms": 1790000000200, "counter": 0},
              "state": "in-progress",
              "code": "not_unstarted",
              "reason": "ticket is in state 'in-progress', which is not unstarted"}}
```

- `taken_by`: the ticket's assignee, or `null` when it left `unstarted`
  without one (done, canceled) or is deleted.
- `at`: when the ticket entered the refusing condition — the stamp of the
  write that set its assignee (`already_assigned`), its state
  (`not_unstarted`) or its tombstone (`deleted`). For a claimed ticket
  that is the admitted claim's HLC, which is what `pm claim --json`
  reports locally.
- `state`: the ticket's state at the hub.
- `code`: `not_unstarted` | `already_assigned` | `deleted`, in
  `claim_admissible`'s order of precedence (a deleted ticket is
  `deleted` whatever else holds; a claimed ticket is `not_unstarted`,
  since the claim moved it to a started state). A bound token's refused
  unassign or transition is `held_by_another` (AGT-2428, below).
  `stale_stamp` (AGT-3111) is none of these: the ticket is free
  (`taken_by: null`, an unstarted `state`), but `at`, the stamp of its last
  state or assignee write, is not before the claim's.
- `reason`: `pm_core::ClaimRejected`'s message, the string `pm claim
  --json` puts in `reason`.

Everything else in the batch is stored (a `200`; a rejected claim is not
an error — the op was understood and decided). Within a batch, views
advance op by op: of two claims on one ticket the first is admitted and
the second refused. Across pushes, the per-workspace lock serialises
every decision: of any number of concurrent claims on one ticket exactly
one is admitted. A re-push of an admitted claim is idempotent (`stored:
false`, the existing seq; not re-arbitrated). A re-push of a refused one
is a fresh claim — arbitrated again, and admitted if the ticket has since
been freed. The hub admits; pm-core's rules then decide what the admitted
claim's write does, and an older write loses its LWW register everywhere.
So a claim stamped at or before the unclaim it follows, or before a write
someone stamped ahead of the clock (up to a day is allowed), is refused as
`stale_stamp` rather than acknowledged and lost (AGT-3111). A client that
gets it pulls, which moves its clock past the later write, and claims
again.

**Assignments from bound tokens (AGT-1482).** Once seeded, a `field.set
assignee` naming an actor, pushed by an actor-bound token, is judged by
the same `claim_admissible` and refused with the same ack — unless it
restates the ticket's current assignee (see [Token actor
bindings](#token-actor-bindings-agt-1450)). It too is `stale_stamp` when
the assignee it would replace has a stamp not before its own.
Unrestricted tokens are not arbitrated. A bound token's unassign, and its transition out of a
started state, are refused with `code: held_by_another` when the ticket
is held by an actor its binding does not permit (AGT-2428, see [Token
actor bindings](#token-actor-bindings-agt-1450)).

**Seeding workspace.** Every claim in a seeding push is stored and folded
as a plain write, never arbitrated. The seed is history: each claim in it
was admitted by the then-authority (the client's own database, README
§Authority) when it happened, and the hub "becomes the authority only
after the seed is fully acknowledged". Re-judging would also be wrong on
its face — the seed's `state.upsert` ops may arrive after the claims that
depend on them, and a claim admitted months ago is not void because the
ticket has since been done and re-claimed. This is pm-store's own
replay/pull behaviour (`Fold::Replay` / `Fold::Foreign`).

### What a client does with `rejected` (AGT-1395 `pm sync`, AGT-1397 `pm claim`)

- **`pm claim` against the hub (AGT-1397)** pushes the `claim` op *alone*,
  before logging anything locally. `stored: true` → commit the op locally
  as a pulled (foreign) op — it is already admitted — together with any
  companion write (`--branch`'s `field.set ext`), which then goes out
  through the normal outbox; `rejected` → log nothing, print
  `{taken_by, at, state, reason}` and exit 75 (`code: deleted` → exit 3,
  as the local path does; `code: stale_stamp` → sync and claim again, once,
  then exit 1: nobody has the ticket, so it is not a 75). Do not batch the
  companion write with the claim: it would be stored even when the claim is
  refused.
- **`pm sync` (AGT-1395)** treats a `rejected` entry as *acknowledged and
  dropped*: call `mark_pushed` for its `op_id` like any other ack, so it
  leaves the outbox and is never re-pushed. Nothing else is required for
  a well-behaved client, because a claim only reaches the outbox when the
  local database was the authority — `pm claim` refuses to claim locally
  while a hub is configured — so a rejected claim in the outbox means a
  claim made before the workspace switched to the hub, i.e. a seed, and
  seeds are never arbitrated. Should one still occur (a log joined after
  another machine's seed), the op stays in the local log — the log is
  append-only and `pm doctor --rebuild` replays it as admitted — so the
  client reconciles by logging a compensating `state.transition` to
  `rejected.state` and `field.set assignee` to `rejected.taken_by`,
  stamped now: both replicas then converge on the hub's answer, and the
  compensation pushes as an ordinary op. `pm sync` should report the
  rejection either way. A `stale_stamp` (an assignee write by a bound
  token, in practice) is reconciled the same way, to a ticket nobody has;
  make the assignment again after the sync.
- **Mixed versions (AGT-3111).** A `pm` from before `stale_stamp` treats it
  as any refusal: `pm claim` writes nothing and exits 75 with `taken_by:
  null` and this `reason` (`--ready` goes on to the next ticket), and `pm
  sync` reconciles. A hub from before it never answers it; `pm claim`
  against one works as it always did, the lost claim included.

### `POST /w/{workspace}/seeded` — end the seed

Request: `{"number_floor": <n>}` — the client's allocator floor
(`workspace.number_floor` in pm-store), the greatest number the seed may
have used.

Response `200`:

```json
{"number_floor": 1376,
 "numbers": [{"entity": "01K6…", "number": 1377, "seq": 12631, "allocated": true, "op": {…}}]}
```

In one transaction under the workspace lock the hub: adopts as the floor
the greater of the request's `number_floor` and the largest number the
seed recorded; sets `next_number` to `floor + 1`; numbers, in log order,
every `ticket.create` the seed left unnumbered (these are `numbers`, the
same shape as a push's, and fold into the hub's views like any other
op); and marks the workspace seeded (`whoami` now says `seeded: true`
and the hub arbitrates claims — see [Claims](#claims-agt-1392)). An empty seed — a workspace with no log to bring —
ends the same way with `{"number_floor": 0}`: allocation then starts at 1.

`number_floor` may be at most 2^53 − 1 (`pm_hub::numbers::MAX_NUMBER`,
the largest integer the views' JavaScript represents exactly), the same
cap a seeded `field.set number` has; all number arithmetic is checked,
so neither can wrap the allocator or leave the workspace stuck in seed
mode.

Errors: `400 invalid_body` (not `{"number_floor": <n>}`, or a floor
above the cap), `400 seed_not_allowed` (the token is bound to actor
patterns; only an unrestricted token may end a seed, AGT-1463), `409
already_seeded` (the seed already ended; the hub is the authority — a
client retrying a lost response treats this as done, whatever its
token). Auth failures are the usual bare `404`.

### How `pm sync` seeds (AGT-1396)

The client's first sync (`crates/pm/src/seed.rs`; `docs/cli-contract.md`
§`pm sync`) drives the seed with the routes above and nothing else:

1. `GET /whoami` — `seeded: false` means seed (or finish seeding);
   `true` means the hub is the authority and the client only pushes and
   pulls. A client that has never pushed yet holds a log refuses to sync
   into a seeded workspace (that log would be a second seed).
2. `GET /ops?since=0&limit=1000` — the probe. `head == 0`: a fresh seed.
   `head > 0`: an interrupted seed being resumed, **only if every op in
   that page is in the client's log**; a page holding an op the client
   lacks means the workspace was seeded from another log, and the client
   refuses. Ops the probe finds count as pushed.
3. `POST /ops` for the whole outbox in batches, exactly as a push — the
   **config ops first** (`workspace.set`, `state.upsert`, `actor.upsert`,
   `project.*`), then the rest in the client's own log order, so the
   hub's seq order has every state, project and document binding ahead
   of the ops that need them (a legacy log's config ops were backfilled
   at its end by pm-store's migrations 0007/0008) and a replica joining
   later can apply the log page by page. The client's own `field.set
   number` ops go up as they are. Re-pushing after an interruption
   relies on `stored: false` being a no-op.
4. `POST /seeded {"number_floor": <client floor>}` — the client applies
   the returned `numbers[].op` at once and raises its floor to the
   answer's `number_floor`; `409 already_seeded` is treated as done.
   Only now does the client mark itself seeded; its first pull then runs
   from `since=0` and skips its own ops.

An empty replica joining a seeded workspace (`pm init --join`) runs step
1, is marked seeded, and pulls from `since=0`.

//! `pm sync [--watch <secs>]` (AGT-1395): the client half of README
//! §Sync & hub. Local ops go up, everyone else's come down, and both sides
//! converge by the same `pm-core` merge rules — the hub only orders.
//!
//! One sync is **seed if needed, then push, then pull**, each in units the
//! database commits on its own:
//!
//! - **Seed** ([`crate::seed`], AGT-1396). A workspace whose hub does not
//!   yet hold its log — `GET whoami` says `seeded: false` — uploads the
//!   whole log first and ends the hub's seed mode, so the hub becomes the
//!   number authority only once it has everything. The seed module decides
//!   between seeding, resuming an interrupted seed, joining an already
//!   seeded hub from an empty replica, and refusing; after it has run once
//!   (`sync_state.seeded`) every later sync is push and pull alone.
//! - **Push.** The outbox ([`Store::outbox`]: local ops the hub has not
//!   acknowledged) goes up in batches sized under both of the hub's limits
//!   — [`MAX_BATCH_OPS`] ops and [`MAX_BATCH_BYTES`] of request body
//!   (`docs/hub-api.md`; the byte cap matters because one document edit can
//!   be tens of megabytes). Ops are marked pushed
//!   ([`Store::mark_pushed`]) only for the `op_id`s the hub's `200`
//!   acknowledges, *after* the response is read. A crash between the hub's
//!   commit and the mark leaves those ops in the outbox; the next push
//!   sends them again and the hub answers `stored: false` for each (push
//!   is idempotent on `op_id`), so nothing is lost or doubled.
//! - **Rejected claims.** The one per-op outcome inside a `200` is a
//!   refused `claim` (`docs/hub-api.md` §Claims, AGT-1392): its ack is
//!   `{seq: null, stored: false, rejected: {…}}` and nothing was stored.
//!   It is *acknowledged and dropped*: marked pushed like any other ack so
//!   it leaves the outbox, then reconciled — the local log keeps the claim
//!   as admitted (append-only; `pm doctor --rebuild` replays it as such),
//!   so a compensating `state.transition` to the hub's `state` and a
//!   `field.set assignee` to its `taken_by`, stamped now, are logged and
//!   go up with the rest of the outbox; both replicas then converge on the
//!   hub's answer. Each rejection is reported on stderr and listed under
//!   `rejected` in `--json`. This only happens to a claim the local
//!   database admitted while it was the authority (a seed, or a log joined
//!   after another machine's seed): `pm claim` itself goes to the hub
//!   (`crate::claim`, AGT-1397) and never leaves a refused claim behind.
//!   Since AGT-1482 the hub judges an actor-bound token's `field.set
//!   assignee` the same way (it may not take a ticket a claim could not);
//!   a refused one is acknowledged, reconciled and reported alike, with
//!   its `kind` in `--json`.
//! - **Duplicate stamps** (AGT-2456). Two machines running as the same
//!   actor can stamp an op with the same `(hlc, actor)`; the hub keeps the
//!   one that reached it first and answers the other's batch `400
//!   duplicate_stamp`, naming the op. That op never reached the hub, nor
//!   did anything after it in the outbox, so the push re-stamps it and
//!   the rest of the outbox ([`Store::restamp_outbox`]: same op ids and
//!   order, fresh stamps, tables rebuilt) and sends the batch again,
//!   noting it on stderr. At most [`MAX_RESTAMPS`] times per push.
//! - **Pull.** Pages of `GET /ops?since=<cursor>&limit=` are applied one
//!   page per transaction ([`Store::apply_pulled_page`]: foreign ops land
//!   through the normal commit path, ops already present by `op_id` — this
//!   replica's own, echoed back — are skipped and counted as pushed), and
//!   the cursor moves to the page's `next` in that same transaction, so a
//!   page is applied exactly once. Paging stops at `next >= head`.
//! - **Quarantine** (AGT-1467). A pulled op that cannot apply does not
//!   fail the pull (which would fail every later one: the hub serves it
//!   again from the same cursor). One waiting on an op not pulled yet is
//!   *parked* and retried when something that could supply it lands; one
//!   that can never apply is *refused*, reported on stderr and under
//!   `refused` in `--json`. Both stay out of the log and are listed by
//!   `pm doctor`; the rules, and why every replica quarantines the same
//!   ops, are `Store::apply_pulled_page`'s.
//! - **Failure.** A transport error, a `404` (the hub's one answer for a
//!   bad token or unknown workspace), a structured `400`/`413`, an op this
//!   build cannot parse, a pulled stamp far ahead of this machine's clock,
//!   or a local database failure all exit `1` with the cause on stderr. Nothing local is
//!   touched beyond what was already committed: every batch the hub had
//!   acknowledged is marked, every page applied has advanced the cursor, and
//!   the rest of the outbox and the cursor are exactly as before.
//! - **`--watch <secs>`** repeats the sync every `secs` seconds until
//!   interrupted; each round's outcome (or error) is printed and a failed
//!   round does not end the loop. Ctrl-C at any point is safe for the same
//!   reason a crash is.
//!
//! Numbers: a `field.set number` the hub authored (AGT-1391) arrives on
//! pull like any other op; `apply_pulled` clears the ticket's pending flag.
//!
//! Two environment hooks exist for the seed tests and nothing else
//! (`crate::workspace::Env`): `PM_SYNC_TEST_BATCH_OPS` shrinks the push
//! batch so a small log takes many batches, and
//! `PM_SYNC_TEST_CRASH_AFTER_BATCHES=n` exits the process after the hub
//! has acknowledged `n` batches and before the `n`th is marked pushed —
//! the worst place a crash can land.

use std::thread::sleep;
use std::time::Duration;

use anyhow::Context;
use pm_core::op::{FieldSet, StateTransition};
use pm_core::{ActorId, Hlc, Op, Payload, Workspace};
use pm_store::Store;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use ulid::Ulid;

use crate::exit::{CliError, Result};
use crate::hub::{HubClient, Transport};
use crate::seed::{self, Seed};
use crate::verbs::{Ctx, SCHEMA, Stamper, print_json};
use crate::workspace::Env;

/// The hub's per-batch op cap (`pm_hub::ops::MAX_BATCH_OPS`, mirrored
/// here: the hub is a binary crate).
pub const MAX_BATCH_OPS: usize = 1000;
/// The hub's per-request body cap (`pm_hub::ops::MAX_BODY_BYTES`).
pub const MAX_BATCH_BYTES: usize = 64 * 1024 * 1024;
/// Ops asked for per pull page (the hub clamps at 1000).
pub(crate) const PAGE_LIMIT: usize = 1000;
/// Per request. A batch can be 64 MiB, and the Studio's uplink is not a
/// data centre's. `pub(crate)`: `pm claim` (`crate::claim`) syncs and
/// pushes through the same client.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(300);

pub struct SyncArgs {
    /// Re-sync every this many seconds, forever.
    pub watch: Option<u64>,
}

/// How pushes are cut, and where a test wants the process to die.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    /// Ops per push batch: [`MAX_BATCH_OPS`] unless a test shrinks it.
    pub batch_ops: usize,
    /// `PM_SYNC_TEST_CRASH_AFTER_BATCHES` (module docs).
    pub crash_after_batches: Option<usize>,
}

impl Limits {
    pub(crate) fn from_env(env: &Env) -> Limits {
        Limits {
            batch_ops: env
                .sync_test_batch_ops
                .map_or(MAX_BATCH_OPS, |n| n.clamp(1, MAX_BATCH_OPS)),
            crash_after_batches: env.sync_test_crash_after_batches,
        }
    }
}

/// What one round moved.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Round {
    /// The seed this round ran, if it was the workspace's first sync.
    seed: Option<Seed>,
    /// Outbox ops the hub acknowledged this round (rejected claims
    /// included: they are acknowledged too; the seed's push too).
    /// `pub(crate)`: the seed reads how much its two passes moved.
    pub(crate) pushed: usize,
    /// Ops received from the hub this round.
    pulled: usize,
    /// Of those, foreign ops committed into the log.
    applied: usize,
    /// Of those, ops already present (this replica's own, echoed back).
    skipped: usize,
    /// Ops parked by an earlier round that landed in this one (AGT-1467).
    unparked: usize,
    /// Ops pulled this round and parked, waiting on an op not pulled yet.
    parked: usize,
    /// Ops refused this round as inadmissible, kept out of the log.
    refused: Vec<pm_store::Quarantined>,
    /// Where the cursor stands now.
    cursor: i64,
    /// The hub's head as of the last page.
    head: i64,
    /// Outbox claims the hub refused this round, each reconciled locally.
    rejected: Vec<RejectedClaim>,
    /// Outbox redacts the hub refused this round (AGT-2427), each dropped
    /// from the log; their targets stay erased here only.
    refused_redacts: Vec<RefusedRedact>,
    /// The hub's `/health` `schema_version`, probed at most once a round
    /// and only when a batch carries a `redact` (AGT-2551): `None` until
    /// probed, `Some(None)` when `/health` gave no usable answer.
    hub_schema: Option<Option<i64>>,
}

/// A `redact` the hub refused (`redact_not_allowed`, AGT-2427): dropped
/// from the outbox so the rest can go up.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct RefusedRedact {
    pub op_id: Ulid,
    /// The ticket or document it named ops of.
    pub entity: Ulid,
    /// The hub's `reason`.
    pub reason: String,
}

pub fn sync(ctx: &Ctx<'_>, args: SyncArgs) -> Result<()> {
    let (mut store, ws) = ctx.open()?;
    let hub = HubClient::resolve(ctx.env, &ws, TIMEOUT)?;
    let limits = Limits::from_env(ctx.env);
    match args.watch {
        None => {
            let round = run_once(ctx, &mut store, &hub, &limits)?;
            report(ctx, &store, &ws, &hub, &round, false)
        }
        Some(secs) => loop {
            match run_once(ctx, &mut store, &hub, &limits) {
                Ok(round) => report(ctx, &store, &ws, &hub, &round, true)?,
                Err(e) => eprintln!(
                    "pm: sync failed: {}",
                    crate::text::printable(&format!("{:#}", e.error))
                ),
            }
            sleep(Duration::from_secs(secs));
        },
    }
}

/// One seed-if-needed, push, pull round. `pub(crate)`: `pm claim` runs
/// one before it asks the hub for a claim, so its candidates and stamps
/// are current.
pub(crate) fn run_once(
    ctx: &Ctx<'_>,
    store: &mut Store,
    hub: &HubClient,
    limits: &Limits,
) -> Result<Round> {
    let mut round = Round::default();
    round.seed = seed::ensure_seeded(ctx, store, hub, limits, &mut round)?;
    push_all(
        ctx,
        store,
        hub,
        limits,
        Outbox::All,
        &mut Progress::quiet(),
        &mut round,
    )?;
    pull_all(store, hub, &mut round)?;
    backfill_redacts(store, hub, &mut round)?;
    // AGT-2427: a pulled redact rewrote ops in place; checkpoint so the
    // pages that held their text leave the write-ahead log too.
    if round.applied > 0 {
        store.scrub_wal()?;
    }
    Ok(round)
}

// ------------------------------------------------------------------- push

/// Where a long push reports to. A plain sync says nothing per batch; a
/// seed ([`Progress::seed`]) prints a line per batch on stderr, since the
/// Studio's seed is thousands of ops and tens of megabytes.
pub(crate) struct Progress {
    total: usize,
    pushed: usize,
    bytes: usize,
    loud: bool,
}

impl Progress {
    pub(crate) fn quiet() -> Progress {
        Progress {
            total: 0,
            pushed: 0,
            bytes: 0,
            loud: false,
        }
    }

    /// Reports every batch of a push of `total` ops.
    pub(crate) fn seed(total: usize) -> Progress {
        Progress {
            total,
            pushed: 0,
            bytes: 0,
            loud: true,
        }
    }

    fn batch(&mut self, ops: usize, bytes: usize) {
        self.pushed += ops;
        self.bytes += bytes;
        if self.loud {
            eprintln!(
                "seed: {}/{} op(s) pushed ({:.1} MiB)",
                self.pushed,
                self.total,
                self.bytes as f64 / (1024.0 * 1024.0)
            );
        }
    }
}

/// How many times one push re-stamps its outbox after a `duplicate_stamp`
/// before giving up (module docs). One is all an honest hub needs: the
/// fresh stamps are past everything this replica has seen.
pub const MAX_RESTAMPS: usize = 3;

/// Which part of the outbox a push drains.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outbox {
    /// Everything, in local `seq` order: a plain sync.
    All,
    /// Only the config ops ([`Store::outbox_config`]): the seed's first
    /// pass, so the hub's log has every state, project and document
    /// binding ahead of the ops that need them.
    Config,
}

/// Pushes the outbox (`which` part of it), batch by batch, marking each
/// batch as the hub acknowledges it and reconciling any claim it refuses
/// (module docs); the compensating ops a rejection logs join the outbox
/// and go up in a later batch of the same call. `pub(crate)`: `pm claim
/// --branch` pushes its companion write this way once the hub has
/// admitted the claim, and the seed pushes through it twice.
pub(crate) fn push_all(
    ctx: &Ctx<'_>,
    store: &mut Store,
    hub: &HubClient,
    limits: &Limits,
    which: Outbox,
    progress: &mut Progress,
    round: &mut Round,
) -> Result<()> {
    let mut batches = 0;
    let mut restamps = 0;
    loop {
        let outbox = match which {
            Outbox::All => store.outbox(limits.batch_ops)?,
            Outbox::Config => store.outbox_config(limits.batch_ops)?,
        };
        if outbox.is_empty() {
            return Ok(());
        }
        let batch = Batch::take(&outbox, MAX_BATCH_BYTES)?;
        // AGT-2551: ask a hub that may predate redaction before sending it
        // a redact, rather than reading its parse error afterwards. The
        // batch is a prefix of the outbox (`Batch::take`).
        if outbox[..batch.op_ids.len()]
            .iter()
            .any(|(_, op)| matches!(op.payload, Payload::Redact(_)))
        {
            let schema = *round.hub_schema.get_or_insert_with(|| hub_schema(hub));
            if let Some(v) = schema
                && v < REDACT_HUB_SCHEMA
            {
                return Err(predates_redaction(Some(v)));
            }
        }
        let acks = match post_batch(hub, &batch)? {
            Posted::Acks(acks) => acks,
            Posted::RedactRefused { op_id, reason } => {
                let entity = outbox
                    .iter()
                    .find(|(_, op)| op.op_id == op_id)
                    .map(|(_, op)| op.entity)
                    .expect("redact_refused names one of the batch's ops");
                store.drop_refused_redact(op_id)?;
                eprintln!(
                    "pm: the hub refused redact {op_id} ({}); dropped it from the outbox. The text \
                     stays erased on this replica, but the hub and other replicas keep it: redact \
                     it again from another replica that syncs with an unrestricted token",
                    crate::text::inline(&reason)
                );
                round.refused_redacts.push(RefusedRedact {
                    op_id,
                    entity,
                    reason,
                });
                continue;
            }
            Posted::DuplicateStamp { op_id, refusal } => {
                restamps += 1;
                if restamps > MAX_RESTAMPS {
                    return Err(refusal);
                }
                let n = store.restamp_outbox(op_id).map_err(|e| {
                    let CliError { code, error } = CliError::from(e);
                    CliError {
                        code,
                        error: error.context(format!(
                            "re-stamping op {op_id} after the hub refused its stamp"
                        )),
                    }
                })?;
                eprintln!(
                    "pm: the hub already holds another op with op {op_id}'s stamp (another \
                     machine running as the same actor?); gave it and {} later outbox op(s) \
                     fresh stamps and pushing again",
                    n.saturating_sub(1)
                );
                continue;
            }
        };
        batches += 1;
        if limits.crash_after_batches == Some(batches) {
            // Test hook (module docs): the hub has this batch, the outbox
            // still does — exactly what a crash here would leave behind.
            eprintln!("pm: PM_SYNC_TEST_CRASH_AFTER_BATCHES: exiting after batch {batches}");
            std::process::exit(1);
        }
        // Only what the hub acknowledged leaves the outbox — a refused
        // claim included: the hub decided it. Anything it did not name
        // stays and goes up again next round.
        let acked: Vec<Ulid> = acks.iter().map(|a| a.op_id).collect();
        store.mark_pushed(&acked)?;
        round.pushed += acked.len();
        progress.batch(acked.len(), batch.body.len());
        // Reconcile after the mark: a crash between the two leaves the
        // claim out of the outbox rather than re-pushing it, since a re-push
        // is a fresh claim the hub may then admit — which would make the
        // compensation below wrong. The window is one local transaction.
        for ack in &acks {
            let Some(rejected) = &ack.rejected else {
                continue;
            };
            let (_, op) = outbox
                .iter()
                .find(|(_, op)| op.op_id == ack.op_id)
                .expect("acknowledged returns only this batch's ops");
            reconcile(ctx, store, op, rejected)?;
            let claim = RejectedClaim {
                op_id: op.op_id,
                kind: op.kind(),
                ticket: op.entity,
                rejected: rejected.clone(),
            };
            eprintln!("pm: {claim}");
            round.rejected.push(claim);
        }
        if acked.len() < batch.op_ids.len() {
            return Err(CliError::error(format!(
                "the hub acknowledged {} of the {} ops sent; run `pm sync` again",
                acked.len(),
                batch.op_ids.len()
            )));
        }
    }
}

/// `POST /ops` with `batch`: the hub's acknowledgement of every op in it,
/// in batch order. Every non-`200` is the error `pm sync` reports; so is a
/// `200` that acknowledges none of the batch.
fn post_batch(hub: &HubClient, batch: &Batch) -> Result<Posted> {
    let (status, body) = hub
        .post_json("ops", &batch.body)
        .map_err(|e| transport(hub, e))?;
    if status == 400
        && let Some((op_id, reason)) = redact_refused(&body, batch)
    {
        return Ok(Posted::RedactRefused { op_id, reason });
    }
    // AGT-2427: a hub from before redaction cannot parse a redact op. Only
    // reached when `/health` could not say so first (AGT-2551).
    if status == 400 && body.contains("unknown variant `redact`") {
        return Err(predates_redaction(None));
    }
    if status == 400
        && let Some(op_id) = duplicate_stamp(&body, batch)
    {
        return Ok(Posted::DuplicateStamp {
            op_id,
            refusal: refused(status, &body),
        });
    }
    match status {
        200 => {}
        404 => return Err(unauthorized(hub)),
        400 | 413 => return Err(refused(status, &body)),
        503 => return Err(unavailable(&body)),
        other => return Err(unexpected(other, "the push")),
    }
    let acks = batch.acknowledged(&body)?;
    if acks.is_empty() {
        return Err(CliError::error(format!(
            "the hub answered the push with no acknowledgement for any of the {} ops sent",
            batch.op_ids.len()
        )));
    }
    Ok(Posted::Acks(acks))
}

/// The first hub schema that stores `redact` ops: pm-hub's migration
/// `0006_redact.sql` (AGT-2427).
const REDACT_HUB_SCHEMA: i64 = 6;

/// The hub's `GET /health` `schema_version` (`docs/hub-api.md`), or `None`
/// when it cannot be had: unreachable, a non-`200`, or no integer there.
/// `None` sends the push on regardless, and the hub's parse error is the
/// fallback ([`post_batch`]).
fn hub_schema(hub: &HubClient) -> Option<i64> {
    match hub.health() {
        Ok((200, body)) => serde_json::from_str::<Value>(&body)
            .ok()?
            .get("schema_version")?
            .as_i64(),
        _ => None,
    }
}

/// The error for a hub too old to store a redact; `schema` is what its
/// `/health` reported, when it did.
fn predates_redaction(schema: Option<i64>) -> CliError {
    let found = schema.map_or(String::new(), |v| format!(" (it reports schema {v})"));
    CliError::error(format!(
        "the hub predates redaction{found} and cannot store a redact op: upgrade pm-hub \
         (schema {REDACT_HUB_SCHEMA} or later), then run `pm sync` again (the redact waits in \
         the outbox, and so does everything after it)"
    ))
}

/// What the hub made of a pushed batch, short of an error.
enum Posted {
    /// The `200`: one acknowledgement per op.
    Acks(Vec<Ack>),
    /// `400 duplicate_stamp` naming `op_id`, one of the batch's ops
    /// (AGT-2456): nothing was stored. `refusal` is the error to report
    /// if re-stamping does not help.
    DuplicateStamp { op_id: Ulid, refusal: CliError },
    /// `400 redact_not_allowed` naming `op_id`, one of the batch's ops
    /// (AGT-2427): nothing was stored; `reason` is the hub's.
    RedactRefused { op_id: Ulid, reason: String },
}

/// The op a `400` refuses as `redact_not_allowed`, with the hub's reason,
/// when the body says so and names one of `batch`'s ops.
fn redact_refused(body: &str, batch: &Batch) -> Option<(Ulid, String)> {
    let detail: Value = serde_json::from_str(body).ok()?;
    if detail.get("error").and_then(Value::as_str) != Some("redact_not_allowed") {
        return None;
    }
    let op_id: Ulid = detail.get("op_id")?.as_str()?.parse().ok()?;
    let reason = detail
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    batch.op_ids.contains(&op_id).then_some((op_id, reason))
}

/// The op a `400` refuses as `duplicate_stamp`, when the body says so
/// and names one of `batch`'s ops.
fn duplicate_stamp(body: &str, batch: &Batch) -> Option<Ulid> {
    let detail: Value = serde_json::from_str(body).ok()?;
    if detail.get("error").and_then(Value::as_str) != Some("duplicate_stamp") {
        return None;
    }
    let op_id: Ulid = detail.get("op_id")?.as_str()?.parse().ok()?;
    batch.op_ids.contains(&op_id).then_some(op_id)
}

/// Pushes one `claim` op on its own — nothing else may ride along, since
/// the rest of a batch is stored even when the claim is refused — and
/// returns the hub's verdict on it. The op is not in the local log; the
/// caller (`crate::claim`) commits it only once admitted.
pub(crate) fn push_claim(hub: &HubClient, claim: &Op) -> Result<Ack> {
    debug_assert!(matches!(claim.payload, Payload::Claim(_)));
    let batch = Batch::take(std::slice::from_ref(&(0, claim.clone())), MAX_BATCH_BYTES)?;
    match post_batch(hub, &batch)? {
        Posted::Acks(mut acks) => Ok(acks.swap_remove(0)),
        // The claim is not in the log, so there is nothing to re-stamp;
        // trying again stamps a fresh one.
        Posted::DuplicateStamp { refusal, .. } => Err(refusal),
        // A claim is never a redact; a hub that names one is answering
        // something else.
        Posted::RedactRefused { op_id, reason } => Err(CliError::error(format!(
            "the hub refused op {op_id} as a redact: {}",
            crate::text::inline(&reason)
        ))),
    }
}

/// Logs the writes that bring a ticket to the hub's answer on a refused
/// claim: its `state` and its `taken_by`, stamped now so they win the LWW
/// registers over the admitted-locally claim (`docs/hub-api.md` §Claims,
/// "What a client does with `rejected`").
fn reconcile(ctx: &Ctx<'_>, store: &mut Store, claim: &Op, rejected: &Rejected) -> Result<()> {
    let mut stamper = Stamper::new(store, ctx.actor()?)?;
    let ops = [
        stamper.op(
            claim.entity,
            Payload::StateTransition(StateTransition {
                state: rejected.state.clone(),
            }),
        ),
        stamper.op(
            claim.entity,
            Payload::FieldSet(FieldSet::Assignee(rejected.taken_by.clone())),
        ),
    ];
    store.commit_batch(&ops, &[]).map(drop).map_err(|e| {
        let CliError { code, error } = CliError::from(e);
        CliError {
            code,
            error: error.context(format!(
                "reconciling ticket {} after the hub refused claim {}",
                claim.entity, claim.op_id
            )),
        }
    })
}

/// One entry of the hub's push acknowledgement (`docs/hub-api.md` §push).
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Ack {
    pub op_id: Ulid,
    /// The op's hub seq; `null` for a refused claim (nothing was stored).
    #[serde(default)]
    pub seq: Option<i64>,
    /// `false` when the hub already had the op (its seq is the existing
    /// one) — or refused it, in which case `rejected` says why.
    #[serde(default)]
    pub stored: bool,
    /// Present only on a refused `claim` (or, AGT-1482, an actor-bound
    /// token's `field.set assignee`; AGT-2428, its unassign or transition
    /// out of a started state on a ticket another actor holds).
    #[serde(default)]
    pub rejected: Option<Rejected>,
}

impl Ack {
    /// The hub holds this op: stored now, or already before (idempotent
    /// re-push). A refused claim is neither.
    pub(crate) fn admitted(&self) -> bool {
        self.rejected.is_none() && (self.stored || self.seq.is_some())
    }
}

/// The hub's verdict on a refused `claim` (`docs/hub-api.md` §Claims): the
/// same fields `pm claim --json` prints on a local `75`, plus `code`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Rejected {
    /// The ticket's assignee, or `null` when it left `unstarted` without
    /// one (done, canceled) or is deleted.
    pub taken_by: Option<ActorId>,
    /// When the ticket entered the refusing condition — for a claimed
    /// ticket, the admitted claim's HLC.
    pub at: Hlc,
    /// The ticket's state at the hub.
    pub state: String,
    /// `not_unstarted` | `already_assigned` | `deleted`, or
    /// `held_by_another` (AGT-2428) or `stale_stamp` (AGT-3111).
    pub code: String,
    /// `pm_core::ClaimRejected`'s message.
    pub reason: String,
}

/// A refused outbox claim as `pm sync` reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct RejectedClaim {
    pub op_id: Ulid,
    /// `claim`, or (AGT-1482) `field.set`: an assignee write from an
    /// actor-bound token, which the hub judges like a claim; or
    /// (AGT-2428) that token's unassign or `state.transition` out of a
    /// started state on a ticket held by an actor it is not bound to.
    pub kind: &'static str,
    pub ticket: Ulid,
    #[serde(flatten)]
    pub rejected: Rejected,
}

impl std::fmt::Display for RejectedClaim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let holder = match &self.rejected.taken_by {
            Some(actor) => format!("taken by {}", crate::text::inline(actor.as_str())),
            None => format!("in state '{}'", crate::text::inline(&self.rejected.state)),
        };
        write!(
            f,
            "the hub refused {} {} on ticket {}: {holder} since {} ({}); \
             reconciled locally to the hub's answer",
            match (self.kind, self.rejected.code.as_str()) {
                ("claim", _) => "claim",
                ("state.transition", _) => "state transition",
                (_, "held_by_another") => "unassign",
                _ => "assignee write",
            },
            self.op_id,
            self.ticket,
            crate::verbs::when(&self.rejected.at),
            crate::text::inline(&self.rejected.reason)
        )
    }
}

/// One push request: the leading run of the outbox that fits under the
/// byte cap, as the request body the hub stores verbatim (each op is the
/// op log's own JSON, `serde_json::to_string`).
#[derive(Debug)]
struct Batch {
    op_ids: Vec<Ulid>,
    body: String,
}

impl Batch {
    fn take(outbox: &[(i64, Op)], max_bytes: usize) -> Result<Batch> {
        const OPEN: &str = "{\"ops\":[";
        const CLOSE: &str = "]}";
        let mut body = String::from(OPEN);
        let mut op_ids = Vec::new();
        for (_, op) in outbox {
            let text = serde_json::to_string(op).expect("an op serializes");
            let separator = usize::from(!op_ids.is_empty());
            if body.len() + separator + text.len() + CLOSE.len() > max_bytes {
                if op_ids.is_empty() {
                    return Err(CliError::error(format!(
                        "op {} ({}) is {} bytes on the wire, over the hub's {} MiB request limit",
                        op.op_id,
                        op.kind(),
                        text.len(),
                        max_bytes / (1024 * 1024)
                    )));
                }
                break;
            }
            if separator == 1 {
                body.push(',');
            }
            body.push_str(&text);
            op_ids.push(op.op_id);
        }
        body.push_str(CLOSE);
        Ok(Batch { op_ids, body })
    }

    /// The acknowledgements in the hub's `200` body (`{"ops": [{"op_id",
    /// "seq", "stored", "rejected"?}, …]}`) for the ops of this batch, in
    /// batch order. An acknowledgement for an op that was not sent is
    /// ignored; an op acknowledged twice takes the first entry.
    fn acknowledged(&self, body: &str) -> Result<Vec<Ack>> {
        #[derive(Deserialize)]
        struct Acks {
            ops: Vec<Ack>,
        }
        let acks: Acks = serde_json::from_str(body)
            .context("the hub's push response is not the expected JSON")?;
        let by_id: std::collections::BTreeMap<Ulid, Ack> =
            acks.ops.into_iter().rev().map(|a| (a.op_id, a)).collect();
        Ok(self
            .op_ids
            .iter()
            .filter_map(|id| by_id.get(id).cloned())
            .collect())
    }
}

// ------------------------------------------------------------------- pull

/// One page of `GET /ops`, as `docs/hub-api.md` describes it.
#[derive(Deserialize)]
pub(crate) struct Page {
    pub(crate) ops: Vec<Item>,
    pub(crate) next: i64,
    pub(crate) head: i64,
}

#[derive(Deserialize)]
pub(crate) struct Item {
    pub(crate) seq: i64,
    pub(crate) op: Value,
}

/// How often a pull the hub is too busy to serve is tried again, and the
/// pause before each try (the hub's `Retry-After`).
const BUSY_RETRIES: usize = 3;
const BUSY_PAUSE: Duration = Duration::from_secs(1);

/// `GET <route>`, a pull: tried again while the hub answers `503 busy`
/// (AGT-3113). A refused pull read nothing and the cursor moves only with
/// an applied page, so trying again, now or at the next sync, loses nothing.
fn get_page(hub: &HubClient, route: &str) -> Result<(u16, String)> {
    let mut retries = BUSY_RETRIES;
    loop {
        let (status, body) = hub.get(route).map_err(|e| transport(hub, e))?;
        if retries == 0 || status != 503 || busy_reason(&body).is_none() {
            return Ok((status, body));
        }
        retries -= 1;
        std::thread::sleep(BUSY_PAUSE);
    }
}

/// `GET /ops?since=<since>&limit=` — one page, or the sync's error for
/// whatever the hub answered instead. `pub(crate)`: the seed's probe.
pub(crate) fn pull_page(hub: &HubClient, since: i64) -> Result<Page> {
    let (status, body) = get_page(hub, &format!("ops?since={since}&limit={PAGE_LIMIT}"))?;
    match status {
        200 => {}
        404 => return Err(unauthorized(hub)),
        400 => return Err(refused(status, &body)),
        503 => return Err(unavailable(&body)),
        other => return Err(unexpected(other, "the pull")),
    }
    let page: Page =
        serde_json::from_str(&body).context("the hub's pull response is not a page")?;
    if page.next < since {
        return Err(CliError::error(format!(
            "the hub answered a pull since {since} with next = {}; refusing to move the cursor backwards",
            page.next
        )));
    }
    check_page_next(&page, since)?;
    Ok(page)
}

/// A page's `next` may move the cursor only as far as what the hub served
/// (AGT-2434): never past the hub's own `head`, and never past the page's
/// highest seq when the page has ops (`docs/hub-api.md`: `next` is the
/// last seq served, or `since` for an empty page). A cursor moved further
/// would skip every op in between for good. An empty page that answers
/// `next = since` is fine even past `head` (a hub restored from an older
/// backup); nothing moves.
fn check_page_next(page: &Page, since: i64) -> Result<()> {
    let highest = page.ops.iter().map(|item| item.seq).max();
    let past_head = page.next > since && page.next > page.head;
    let past_page = highest.is_some_and(|h| page.next > h);
    if past_head || past_page {
        return Err(CliError::error(format!(
            "the hub answered a pull since {since} with next = {} beyond what it served \
             (head {}, highest seq on the page {}); refusing to skip ops",
            page.next,
            page.head,
            highest.map_or_else(|| "none".to_string(), |h| h.to_string())
        )));
    }
    Ok(())
}

/// Pulls from the cursor to the hub's head, a page per transaction, and
/// records the outcome on `round`.
fn pull_all(store: &mut Store, hub: &HubClient, round: &mut Round) -> Result<()> {
    let mut since = store.cursor()?;
    loop {
        let page = pull_page(hub, since)?;
        // An op this build cannot parse is not quarantined: it may be a
        // newer build's kind, and skipping it for good would leave this
        // replica diverged even after an upgrade. The pull fails instead.
        let ops = page
            .ops
            .into_iter()
            .map(|item| {
                serde_json::from_value::<Op>(item.op)
                    .map(|op| (item.seq, op))
                    .with_context(|| {
                        format!("hub seq {}: not an op this build understands", item.seq)
                    })
            })
            .collect::<std::result::Result<Vec<(i64, Op)>, _>>()?;
        // One transaction applies the page and moves the cursor to its
        // `next` (AGT-1467): an op that cannot apply is parked or refused
        // (`Store::apply_pulled_page`) instead of failing every later pull.
        let pulled = store.apply_pulled_page(&ops, page.next)?;
        round.pulled += ops.len();
        round.applied += pulled.applied;
        round.skipped += pulled.skipped;
        round.unparked += pulled.unparked;
        round.parked += pulled.parked;
        for refused in pulled.refused {
            eprintln!(
                "pm: refused pulled op {} ({}, hub seq {}): {}; kept out of the log (see `pm doctor`)",
                refused.op_id,
                refused.kind,
                refused.hub_seq,
                crate::text::inline(&refused.reason)
            );
            round.refused.push(refused);
        }
        round.cursor = page.next.max(since);
        round.head = page.head;
        if page.next >= page.head || ops.is_empty() {
            return Ok(());
        }
        since = page.next;
    }
}

/// The one-off fetch of every `redact` op a replica upgraded from a build
/// before redaction owes (AGT-2427, `Store::redact_backfill_due`): the hub
/// withheld redacts from that build's pulls (`docs/hub-api.md`), so its
/// cursor may be past some. `GET ops?kind=redact` pages through all of
/// them; each is applied as a pulled op would be, and the cursor stays
/// where the pull left it. A hub that does not know the parameter (400
/// `invalid_query`) predates redaction and so holds none: nothing is owed.
fn backfill_redacts(store: &mut Store, hub: &HubClient, round: &mut Round) -> Result<()> {
    if !store.redact_backfill_due()? {
        return Ok(());
    }
    let mut since = 0;
    loop {
        let route = format!("ops?since={since}&limit={PAGE_LIMIT}&kind=redact");
        let (status, body) = get_page(hub, &route)?;
        let page: Page = match status {
            200 => serde_json::from_str(&body)
                .context("the hub's redact backfill response is not a page")?,
            400 if serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
                .as_deref()
                == Some("invalid_query") =>
            {
                break;
            }
            404 => return Err(unauthorized(hub)),
            400 => return Err(refused(status, &body)),
            503 => return Err(unavailable(&body)),
            other => return Err(unexpected(other, "the redact backfill")),
        };
        check_page_next(&page, since)?;
        let ops = page
            .ops
            .into_iter()
            .map(|item| {
                serde_json::from_value::<Op>(item.op)
                    .map(|op| (item.seq, op))
                    .with_context(|| {
                        format!("hub seq {}: not an op this build understands", item.seq)
                    })
            })
            .collect::<std::result::Result<Vec<(i64, Op)>, _>>()?;
        let pulled = store.apply_redact_backfill(&ops)?;
        round.pulled += ops.len();
        round.applied += pulled.applied;
        round.skipped += pulled.skipped;
        round.refused.extend(pulled.refused);
        if ops.is_empty() || page.next >= page.head || page.next <= since {
            break;
        }
        since = page.next;
    }
    store.mark_redact_backfilled()?;
    Ok(())
}

// ----------------------------------------------------------------- errors

/// `pub(crate)`: `crate::claim`'s probe of the hub reports the same way.
pub(crate) fn transport(hub: &HubClient, Transport(e): Transport) -> CliError {
    CliError::error(format!(
        "cannot reach the hub at {}: {e} (nothing was changed locally; the outbox and cursor are as they were)",
        hub.url
    ))
}

/// The hub's bare `404`: a rejected token or an unknown workspace.
pub(crate) fn unauthorized(hub: &HubClient) -> CliError {
    CliError::error(format!(
        "the hub at {} rejected the token or does not know workspace {} (HTTP 404) — run `pm hub status`",
        hub.url, hub.workspace
    ))
}

/// A structured `4xx`: `{"error", "reason", …}` (`docs/hub-api.md`).
/// `pub(crate)`: the seed's end reports the same way.
pub(crate) fn refused(status: u16, body: &str) -> CliError {
    let detail: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let field = |k: &str| detail.get(k).and_then(Value::as_str).map(str::to_string);
    let error = crate::text::inline(&field("error").unwrap_or_else(|| format!("HTTP {status}")));
    let reason = crate::text::inline(&field("reason").unwrap_or_else(|| body.trim().to_string()));
    let mut msg = format!("the hub refused the request ({error}): {reason}");
    if let Some(index) = detail.get("index").and_then(Value::as_u64) {
        msg.push_str(&format!(" (op #{index} of the batch"));
        if let Some(op_id) = field("op_id") {
            msg.push_str(&format!(", {}", crate::text::inline(&op_id)));
        }
        msg.push(')');
    }
    CliError::error(msg)
}

/// The reason in a `503 busy` body, or `None` for any other body.
fn busy_reason(body: &str) -> Option<String> {
    let detail: Value = serde_json::from_str(body).ok()?;
    if detail.get("error").and_then(Value::as_str) != Some("busy") {
        return None;
    }
    let reason = detail.get("reason").and_then(Value::as_str);
    Some(reason.map(crate::text::inline).unwrap_or_default())
}

/// The hub's `503`: it has as many pushes (AGT-2430) or pulls (AGT-3113)
/// in flight as it allows (`busy`: nothing was stored or served, retry
/// shortly), or it cannot reach its database.
pub(crate) fn unavailable(body: &str) -> CliError {
    if let Some(reason) = busy_reason(body) {
        return CliError::error(format!(
            "the hub is busy and did not take the request (HTTP 503 busy: {reason}); \
             nothing was lost, retry in a moment"
        ));
    }
    CliError::error("the hub cannot reach its database right now (HTTP 503); try again")
}

pub(crate) fn unexpected(status: u16, what: &str) -> CliError {
    CliError::error(format!("the hub answered {what} with HTTP {status}"))
}

// ----------------------------------------------------------------- output

/// One round's report. In `--watch` mode (`compact`) each round is one
/// line — one JSON object per line under `--json` — so the stream can be
/// tailed.
fn report(
    ctx: &Ctx<'_>,
    store: &Store,
    ws: &Workspace,
    hub: &HubClient,
    round: &Round,
    compact: bool,
) -> Result<()> {
    let state = store.sync_status()?;
    if ctx.json {
        let value = json!({
            "schema": SCHEMA,
            "hub": hub.url,
            "workspace": ws.id.to_string(),
            "seed": round.seed,
            "seeded": state.seeded,
            "pushed": round.pushed,
            "pulled": round.pulled,
            "applied": round.applied,
            "skipped": round.skipped,
            "cursor": round.cursor,
            "head": round.head,
            "outbox": state.outbox,
            "pending_numbers": state.pending_numbers,
            "rejected": round.rejected,
            "refused_redacts": round.refused_redacts,
            "unparked": round.unparked,
            "parked": round.parked,
            "refused": round.refused,
            "quarantine": {"parked": state.parked, "refused": state.refused},
        });
        if compact {
            println!("{value}");
        } else {
            print_json(&value);
        }
    } else {
        let mut line = String::new();
        if let Some(seed) = &round.seed {
            line.push_str(&format!(
                "seeded hub workspace {} ({}{} op(s), number floor {}, {} ticket(s) numbered by the hub); ",
                crate::text::inline(&hub.workspace),
                if seed.resumed { "resumed; " } else { "" },
                seed.pushed,
                seed.number_floor,
                seed.numbered
            ));
        }
        line.push_str(&format!(
            "pushed {} op(s); pulled {} op(s): {} applied, {} skipped; cursor {} (hub head {})",
            round.pushed, round.pulled, round.applied, round.skipped, round.cursor, round.head
        ));
        if state.outbox > 0 {
            line.push_str(&format!("; {} op(s) still in the outbox", state.outbox));
        }
        if state.pending_numbers > 0 {
            line.push_str(&format!(
                "; {} ticket(s) still awaiting a hub number",
                state.pending_numbers
            ));
        }
        if !round.rejected.is_empty() {
            line.push_str(&format!(
                "; {} claim(s) refused by the hub and reconciled",
                round.rejected.len()
            ));
        }
        if !round.refused_redacts.is_empty() {
            line.push_str(&format!(
                "; {} redact(s) refused by the hub and dropped",
                round.refused_redacts.len()
            ));
        }
        if round.unparked > 0 {
            line.push_str(&format!("; {} parked op(s) applied", round.unparked));
        }
        if !round.refused.is_empty() {
            line.push_str(&format!(
                "; {} pulled op(s) refused and kept out of the log",
                round.refused.len()
            ));
        }
        if state.parked > 0 || state.refused > 0 {
            line.push_str(&format!(
                "; quarantine: {} parked, {} refused (`pm doctor` lists them)",
                state.parked, state.refused
            ));
        }
        println!("{line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_refused_claim_prints_hub_fields_clean() {
        let evil = "a\x1b]52;c;x\x07b\u{202e}c";
        for taken_by in [Some(ActorId::new(evil)), None] {
            let claim = RejectedClaim {
                op_id: Ulid::new(),
                kind: "claim",
                ticket: Ulid::new(),
                rejected: Rejected {
                    taken_by,
                    at: Hlc {
                        wall_ms: 1,
                        counter: 0,
                    },
                    state: evil.into(),
                    code: "already_assigned".into(),
                    reason: evil.into(),
                },
            };
            let shown = claim.to_string();
            assert!(shown.contains("a]52;c;xbc"), "{shown}");
            assert!(!shown.chars().any(char::is_control), "{shown:?}");
            assert!(!shown.contains('\u{202e}'), "{shown:?}");
        }
    }

    use super::*;
    use pm_core::op::CommentAdd;
    use pm_core::{ActorId, Hlc, Payload};

    #[test]
    fn hub_error_bodies_are_stripped_of_terminal_controls() {
        let body =
            r#"{"error":"bad\u001b[2J","reason":"why\u001b]0;x\u0007\u202e!","op_id":"o\u009b"}"#;
        let msg = refused(400, &body.replace("\"op_id\"", "\"index\":1,\"op_id\""))
            .error
            .to_string();
        assert!(
            !msg.chars().any(|c| c.is_control() || c == '\u{202e}'),
            "{msg:?}"
        );
        assert!(msg.contains("why]0;x!"), "{msg}");
        let plain = refused(502, "\x1b[31mgateway\x1b[0m\n").error.to_string();
        assert!(!plain.contains('\x1b'), "{plain:?}");
    }

    fn comment(body: &str) -> (i64, Op) {
        (
            0,
            Op::new(
                Ulid::new(),
                Hlc::new(1_790_000_000_000, 0),
                ActorId::new("t"),
                Ulid::new(),
                Payload::CommentAdd(CommentAdd {
                    body: body.to_string(),
                }),
            ),
        )
    }

    #[test]
    fn batch_is_valid_json_the_hub_can_parse() {
        let outbox = [comment("a"), comment("b")];
        let batch = Batch::take(&outbox, MAX_BATCH_BYTES).unwrap();
        let v: Value = serde_json::from_str(&batch.body).unwrap();
        assert_eq!(v["ops"].as_array().unwrap().len(), 2);
        assert_eq!(batch.op_ids, [outbox[0].1.op_id, outbox[1].1.op_id]);
        let one = Batch::take(&outbox[..1], MAX_BATCH_BYTES).unwrap();
        let v: Value = serde_json::from_str(&one.body).unwrap();
        assert_eq!(v["ops"].as_array().unwrap().len(), 1);
        let none = Batch::take(&[], MAX_BATCH_BYTES).unwrap();
        assert_eq!(none.body, "{\"ops\":[]}");
    }

    #[test]
    fn batch_stops_under_the_byte_cap_and_never_splits_below_one_op() {
        let outbox = [comment("aaaa"), comment("bbbb"), comment("cccc")];
        let one_op = serde_json::to_string(&outbox[0].1).unwrap().len();
        // Room for two ops and the framing, not three.
        let cap = "{\"ops\":[".len() + 2 * one_op + 1 + "]}".len();
        let batch = Batch::take(&outbox, cap).unwrap();
        assert_eq!(batch.op_ids.len(), 2);
        assert!(batch.body.len() <= cap);
        // A single op that cannot fit is an error, not an empty batch.
        let err = Batch::take(&outbox, one_op).unwrap_err();
        assert!(
            err.error.to_string().contains("over the hub's"),
            "{}",
            err.error
        );
    }

    #[test]
    fn acknowledgements_are_filtered_to_the_batch_in_batch_order() {
        let outbox = [comment("a"), comment("b"), comment("c")];
        let batch = Batch::take(&outbox, MAX_BATCH_BYTES).unwrap();
        let stranger = Ulid::new();
        let body = json!({"ops": [
            {"op_id": outbox[2].1.op_id, "seq": 9, "stored": true},
            {"op_id": stranger, "seq": 10, "stored": true},
            {"op_id": outbox[0].1.op_id, "seq": 7, "stored": false},
        ]})
        .to_string();
        let acks = batch.acknowledged(&body).unwrap();
        let ids: Vec<Ulid> = acks.iter().map(|a| a.op_id).collect();
        assert_eq!(ids, [outbox[0].1.op_id, outbox[2].1.op_id]);
        assert_eq!((acks[0].seq, acks[0].stored), (Some(7), false));
        assert!(acks[0].admitted(), "already held is admitted");
        assert_eq!((acks[1].seq, acks[1].stored), (Some(9), true));
        assert!(batch.acknowledged("not json").is_err());
        assert!(batch.acknowledged("{\"ops\": []}").unwrap().is_empty());
    }

    /// A refused claim's ack has `seq: null` (`docs/hub-api.md` §Claims);
    /// it must not break the parse of the whole response (AGT-1392 shape,
    /// which AGT-1395's `seq: i64` could not read).
    /// AGT-2434: a page's `next` may not run past the hub's head, nor past
    /// the page's highest seq when it carries ops.
    #[test]
    fn a_page_next_past_what_was_served_is_refused() {
        let page = |seqs: &[i64], next: i64, head: i64| Page {
            ops: seqs
                .iter()
                .map(|seq| Item {
                    seq: *seq,
                    op: Value::Null,
                })
                .collect(),
            next,
            head,
        };
        for (p, since) in [
            (page(&[11, 12], 12, 20), 10),
            (page(&[11, 12], 12, 12), 10),
            (page(&[], 10, 20), 10),
            // A hub restored behind this replica: nothing moves.
            (page(&[], 30, 20), 30),
        ] {
            assert!(
                check_page_next(&p, since).is_ok(),
                "next {} head {}",
                p.next,
                p.head
            );
        }
        for (p, since) in [
            (page(&[11, 12], 15, 20), 10),
            (page(&[11, 12], 25, 25), 10),
            (page(&[], 11, 10), 5),
            (page(&[], 50, 20), 10),
        ] {
            let err = check_page_next(&p, since).unwrap_err().error.to_string();
            assert!(err.contains("refusing to skip ops"), "{err}");
        }
    }

    /// AGT-3113: a pull is tried again while the hub is busy, and one that
    /// stays busy says so. Any other `503` is reported at once.
    #[test]
    fn a_busy_pull_is_tried_again() {
        use std::io::{Read, Write};
        const BUSY: &str = r#"{"error":"busy","reason":"as many pulls"}"#;
        const PAGE: &str = r#"{"ops":[],"next":7,"head":7}"#;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let hub = HubClient::at(format!("http://{}", listener.local_addr().unwrap()));
        let served = std::thread::spawn(move || {
            let busy = (503, BUSY);
            for (status, body) in [busy, (200, PAGE), busy, busy, busy, busy, (503, "")] {
                let (mut stream, _) = listener.accept().unwrap();
                // A GET's head fits one read on loopback.
                let _ = stream.read(&mut [0u8; 4096]).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        assert_eq!(pull_page(&hub, 7).unwrap().next, 7);
        let Err(busy) = pull_page(&hub, 7) else {
            panic!("a page from a busy hub");
        };
        assert!(busy.error.to_string().contains("nothing was lost"));
        let Err(down) = pull_page(&hub, 7) else {
            panic!("a page from a hub that is down");
        };
        assert!(down.error.to_string().contains("database"));
        served.join().unwrap();
    }

    /// AGT-2434: the hub's in-flight push limit answers `503 busy`; the
    /// client says so (and to retry) rather than blaming the database.
    #[test]
    fn a_busy_503_reads_as_busy_not_a_database_outage() {
        let busy = unavailable(
            r#"{"error":"busy","reason":"the hub is holding as many push bodies as it buffers at once; retry shortly"}"#,
        )
        .error
        .to_string();
        assert!(busy.contains("busy") && busy.contains("retry"), "{busy}");
        assert!(busy.contains("buffers at once"), "{busy}");
        assert!(!busy.contains("database"), "{busy}");
        for other in ["", "{}", r#"{"error":"db"}"#] {
            let msg = unavailable(other).error.to_string();
            assert!(msg.contains("database"), "{other}: {msg}");
        }
    }

    #[test]
    fn a_rejected_claim_ack_parses_alongside_the_rest() {
        let outbox = [comment("a"), comment("b")];
        let batch = Batch::take(&outbox, MAX_BATCH_BYTES).unwrap();
        let body = json!({"ops": [
            {"op_id": outbox[0].1.op_id, "seq": null, "stored": false,
             "rejected": {"taken_by": "claude:pm-build",
                          "at": {"wall_ms": 1_790_000_000_200_u64, "counter": 3},
                          "state": "in-progress", "code": "not_unstarted",
                          "reason": "ticket is in state 'in-progress', which is not unstarted"}},
            {"op_id": outbox[1].1.op_id, "seq": 12, "stored": true},
        ], "numbers": []})
        .to_string();
        let acks = batch.acknowledged(&body).unwrap();
        assert_eq!(acks.len(), 2);
        assert!(!acks[0].admitted());
        assert_eq!(acks[0].seq, None);
        let rejected = acks[0].rejected.as_ref().unwrap();
        assert_eq!(
            *rejected,
            Rejected {
                taken_by: Some(ActorId::new("claude:pm-build")),
                at: Hlc::new(1_790_000_000_200, 3),
                state: "in-progress".into(),
                code: "not_unstarted".into(),
                reason: "ticket is in state 'in-progress', which is not unstarted".into(),
            }
        );
        assert!(acks[1].admitted() && acks[1].rejected.is_none());
        // The report flattens the verdict next to the op and ticket ids.
        let report = serde_json::to_value(RejectedClaim {
            op_id: outbox[0].1.op_id,
            kind: "claim",
            ticket: outbox[0].1.entity,
            rejected: rejected.clone(),
        })
        .unwrap();
        assert_eq!(report["op_id"], outbox[0].1.op_id.to_string());
        assert_eq!(report["kind"], "claim");
        assert_eq!(report["ticket"], outbox[0].1.entity.to_string());
        assert_eq!(report["taken_by"], "claude:pm-build");
        assert_eq!(report["code"], "not_unstarted");
        assert_eq!(report["at"]["counter"], 3);
    }

    #[test]
    fn limits_clamp_the_test_batch_size_to_the_hub_cap() {
        let mut env = Env::default();
        assert_eq!(Limits::from_env(&env).batch_ops, MAX_BATCH_OPS);
        env.sync_test_batch_ops = Some(0);
        assert_eq!(Limits::from_env(&env).batch_ops, 1);
        env.sync_test_batch_ops = Some(7);
        assert_eq!(Limits::from_env(&env).batch_ops, 7);
        env.sync_test_batch_ops = Some(MAX_BATCH_OPS * 2);
        assert_eq!(Limits::from_env(&env).batch_ops, MAX_BATCH_OPS);
        assert_eq!(Limits::from_env(&env).crash_after_batches, None);
    }

    #[test]
    fn refusals_quote_the_hub() {
        let e = refused(
            400,
            r#"{"error":"invalid_op","reason":"actor is empty","index":3,"op_id":"01X"}"#,
        );
        let msg = e.error.to_string();
        assert!(msg.contains("invalid_op") && msg.contains("actor is empty"));
        assert!(msg.contains("op #3 of the batch, 01X"), "{msg}");
        let e = refused(413, "");
        assert!(e.error.to_string().contains("HTTP 413"));
    }

    /// AGT-2456: a `duplicate_stamp` 400 is recognised only when it names
    /// one of the batch's ops; anything else stays a plain refusal.
    #[test]
    fn a_duplicate_stamp_refusal_names_one_of_the_batch() {
        let outbox = [comment("a"), comment("b")];
        let batch = Batch::take(&outbox, MAX_BATCH_BYTES).unwrap();
        let named = outbox[1].1.op_id;
        let body = format!(
            r#"{{"error":"duplicate_stamp","reason":"taken","index":1,"op_id":"{named}"}}"#
        );
        assert_eq!(duplicate_stamp(&body, &batch), Some(named));
        let stranger = format!(
            r#"{{"error":"duplicate_stamp","reason":"taken","index":1,"op_id":"{}"}}"#,
            Ulid::new()
        );
        assert_eq!(duplicate_stamp(&stranger, &batch), None);
        let other = format!(r#"{{"error":"invalid_op","reason":"x","op_id":"{named}"}}"#);
        assert_eq!(duplicate_stamp(&other, &batch), None);
        assert_eq!(duplicate_stamp("not json", &batch), None);
    }
}

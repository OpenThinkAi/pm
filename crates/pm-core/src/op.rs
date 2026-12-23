//! The op envelope: every mutation in pm is one [`Op`], appended to the log
//! and applied to the materialized tables in the same transaction
//! (README §Op log).
//!
//! JSON shape: `{op_id, hlc, actor, entity, kind, payload, version}`. In
//! Rust the `kind` tag and its `payload` are one enum, [`Payload`], so a
//! kind can never be paired with the wrong payload; `Op::kind()` gives the
//! string the store indexes on.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use ulid::Ulid;

use crate::domain::{
    ActorId, ActorKind, Hold, NotBefore, Parked, Priority, ProjectKind, ProjectStatus, Relation,
    Source, StateCategory, Waiver,
};
use crate::hlc::{Hlc, Stamp, StampError};

/// Schema version written into every op this build produces. Bump when a
/// payload shape changes incompatibly; readers branch on `op.version`.
///
/// Adding a *kind* is not a bump: every op already in a log keeps its
/// shape, and a reader dispatches on `kind`, not `version` (the config
/// kinds of AGT-1384 landed this way).
pub const OP_VERSION: u16 = 1;

/// Largest `body.edit` update, in decoded bytes (32 MiB; AGT-1467). A
/// remote update is imported into a Loro document, snapshotted into every
/// view and re-served to every replica, so an unbounded one is a
/// memory and storage denial of service. The bound sits well above the
/// largest honest update on record (the Studio seed's ~17 MiB document
/// edit, 23 MB as base64 JSON) and, as base64 inside a push, under the
/// hub's 64 MiB request limit. Checked at the hub's push and on every
/// client ingest path ([`Op::check_size`]).
pub const MAX_BODY_EDIT_BYTES: usize = 32 * 1024 * 1024;

/// Largest payload of any other kind, in bytes of its JSON (1 MiB;
/// AGT-1482). Every pulled op is folded into a view that is re-serialized
/// on each later op of its ticket, and re-served to every replica, so no
/// kind may be unbounded. The largest honest non-`body.edit` payload on
/// record is a 14 KB comment (the Studio workspace, 2026-09-30); a
/// megabyte leaves room for a pasted log while keeping a hostile peer from
/// making each later op on a ticket slow. Checked, like
/// [`MAX_BODY_EDIT_BYTES`], at the hub's push and on every client ingest
/// path ([`Op::check_size`]).
pub const MAX_OP_PAYLOAD_BYTES: usize = 1024 * 1024;

/// The largest ticket number any op may carry and any allocator may issue
/// (oaudit 2026-09-30; every replica since AGT-3120): 2^53 - 1, the largest
/// integer the views' JavaScript represents exactly. Far below `i64::MAX`,
/// so `number + 1` stays in range for SQLite and Postgres. Checked at the
/// hub's push and on every client ingest path ([`Op::check_number`]).
pub const MAX_NUMBER: u64 = (1 << 53) - 1;

/// A `field.set number` outside `1..=`[`MAX_NUMBER`] ([`Op::check_number`]).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("number {number} is out of range (1 to {MAX_NUMBER})")]
pub struct NumberError {
    pub number: u64,
}

/// An op whose payload is over its size bound ([`Op::check_size`]).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{kind} {what} is {bytes} bytes, over the {max}-byte limit")]
pub struct OpTooLarge {
    pub kind: &'static str,
    /// What was measured: a `body.edit`'s decoded `update`, or any other
    /// kind's `payload` JSON.
    pub what: &'static str,
    pub bytes: usize,
    pub max: usize,
}

/// Counts the bytes serialized into it, so a payload can be measured
/// without being buffered.
struct Counter(usize);

impl std::io::Write for Counter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Op {
    pub op_id: Ulid,
    pub hlc: Hlc,
    pub actor: ActorId,
    /// The ticket (or, for `ticket.create`, the new ticket's id) this op
    /// mutates — or, for a `body.edit` targeting a project document
    /// (AGT-1344), that document's `doc_id`, a Ulid bound to the project
    /// by its `project.create` or a `project.doc_add` (AGT-1413). Never a
    /// project's own kebab-case `id`.
    ///
    /// Config ops (AGT-1384) target the workspace's id for `workspace.set`,
    /// `state.upsert` and `actor.upsert` — states and actors are name-keyed
    /// children of the workspace, the way `ext` keys are of a ticket — and
    /// a per-project Ulid for `project.create` / `project.set`, with the
    /// kebab-case id carried in the create payload the way a ticket's human
    /// number is separate from its Ulid.
    pub entity: Ulid,
    /// Serialized as the sibling keys `kind` and `payload`.
    #[serde(flatten)]
    pub payload: Payload,
    pub version: u16,
}

impl Op {
    /// Build an op at [`OP_VERSION`]. The caller mints `op_id` (a ULID
    /// needs the system clock and randomness, which this crate never
    /// touches) and stamps `hlc` from its [`crate::Clock`].
    pub fn new(op_id: Ulid, hlc: Hlc, actor: ActorId, entity: Ulid, payload: Payload) -> Self {
        Op {
            op_id,
            hlc,
            actor,
            entity,
            payload,
            version: OP_VERSION,
        }
    }

    pub fn kind(&self) -> &'static str {
        self.payload.kind()
    }

    /// The `(hlc, actor)` key every merge rule orders by.
    pub fn stamp(&self) -> Stamp {
        Stamp::new(self.hlc, self.actor.clone())
    }

    /// Refuses a `body.edit` whose update is over [`MAX_BODY_EDIT_BYTES`]
    /// (decoded), and an op of any other kind whose payload serializes to
    /// more than [`MAX_OP_PAYLOAD_BYTES`] of JSON (AGT-1482). A pure
    /// function of the op, so every replica decides alike.
    pub fn check_size(&self) -> Result<(), OpTooLarge> {
        let (what, bytes, max) = match &self.payload {
            Payload::BodyEdit(edit) => ("update", edit.update.len(), MAX_BODY_EDIT_BYTES),
            payload => {
                let mut counter = Counter(0);
                serde_json::to_writer(&mut counter, payload).expect("a payload serializes");
                ("payload", counter.0, MAX_OP_PAYLOAD_BYTES)
            }
        };
        if bytes > max {
            return Err(OpTooLarge {
                kind: self.kind(),
                what,
                bytes,
                max,
            });
        }
        Ok(())
    }

    /// Refuses a `field.set number` outside `1..=`[`MAX_NUMBER`]
    /// (AGT-3120): numbers are never lowered, so one near the integer limit
    /// would end allocation for the whole workspace. Every other op passes.
    /// A pure function of the op, so every replica and the hub decide alike.
    pub fn check_number(&self) -> Result<(), NumberError> {
        match &self.payload {
            Payload::FieldSet(FieldSet::Number(number)) if !(1..=MAX_NUMBER).contains(number) => {
                Err(NumberError { number: *number })
            }
            _ => Ok(()),
        }
    }

    /// Refuses a `redact` with no targets, more than
    /// [`MAX_REDACT_TARGETS`], or itself among them (AGT-2427). Every
    /// other kind passes. A pure function of the op, so every replica and
    /// the hub decide alike.
    pub fn check_redact(&self) -> Result<(), RedactError> {
        let Payload::Redact(r) = &self.payload else {
            return Ok(());
        };
        if r.targets.is_empty() {
            return Err(RedactError::NoTargets { op_id: self.op_id });
        }
        if r.targets.len() > MAX_REDACT_TARGETS {
            return Err(RedactError::TooManyTargets {
                op_id: self.op_id,
                count: r.targets.len(),
                max: MAX_REDACT_TARGETS,
            });
        }
        if r.targets.contains(&self.op_id) {
            return Err(RedactError::SelfTarget { op_id: self.op_id });
        }
        Ok(())
    }

    /// This op with its text erased ([`Payload::redacted`]): same op id,
    /// stamp, actor, entity, kind and version. `None` for a kind that
    /// carries no text a redact erases.
    pub fn redacted(&self) -> Option<Op> {
        Some(Op {
            payload: self.payload.redacted()?,
            ..self.clone()
        })
    }

    /// The stamps this op carries as data in its payload, by field:
    /// a `field.set archived_at` value and a `hold.set`'s `hold.at`
    /// (AGT-1482). The fold copies them into the ticket, where they are
    /// stored as integers like the op's own stamp.
    pub fn payload_stamps(&self) -> Vec<(&'static str, Hlc)> {
        match &self.payload {
            Payload::FieldSet(FieldSet::ArchivedAt(Some(at))) => vec![("archived_at", *at)],
            Payload::HoldSet(set) => vec![("hold.at", set.hold.at)],
            _ => Vec::new(),
        }
    }

    /// Checks every [payload stamp](Op::payload_stamps) the way a trust
    /// boundary checks the op's own stamp: storable ([`Hlc::check_range`],
    /// else [`StampError::PayloadOutOfRange`] — a property of the op) and
    /// at most `max_skew_ms` ahead of the receiver's clock `now_ms`
    /// ([`Hlc::check_not_after`], else [`StampError::PayloadFarFuture`] —
    /// a property of the clock, handled like [`StampError::FarFuture`]).
    /// Not bounded by the op's own stamp: importing the vault writes a
    /// ticket's archive month, which can postdate the op it rides on.
    pub fn check_payload_stamps(&self, now_ms: u64, max_skew_ms: u64) -> Result<(), StampError> {
        for (field, at) in self.payload_stamps() {
            if at.check_range().is_err() {
                return Err(StampError::PayloadOutOfRange {
                    field,
                    wall_ms: at.wall_ms,
                    counter: at.counter,
                });
            }
            if at.check_not_after(now_ms, max_skew_ms).is_err() {
                return Err(StampError::PayloadFarFuture {
                    field,
                    wall_ms: at.wall_ms,
                    now_ms,
                    max_skew_ms,
                });
            }
        }
        Ok(())
    }
}

/// `kind` + `payload`, one variant per op kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload")]
pub enum Payload {
    #[serde(rename = "ticket.create")]
    TicketCreate(TicketCreate),
    #[serde(rename = "field.set")]
    FieldSet(FieldSet),
    #[serde(rename = "label.add")]
    LabelAdd(LabelAdd),
    #[serde(rename = "label.remove")]
    LabelRemove(LabelRemove),
    #[serde(rename = "relation.add")]
    RelationAdd(RelationAdd),
    #[serde(rename = "relation.remove")]
    RelationRemove(RelationRemove),
    #[serde(rename = "comment.add")]
    CommentAdd(CommentAdd),
    #[serde(rename = "state.transition")]
    StateTransition(StateTransition),
    #[serde(rename = "claim")]
    Claim(Claim),
    #[serde(rename = "hold.set")]
    HoldSet(HoldSet),
    #[serde(rename = "hold.clear")]
    HoldClear,
    #[serde(rename = "body.edit")]
    BodyEdit(BodyEdit),
    #[serde(rename = "tombstone")]
    Tombstone,
    // Config kinds (AGT-1384, README §Sync & hub "Config must become ops",
    // decision A4). Folded by `crate::config`, never by a ticket view.
    #[serde(rename = "workspace.set")]
    WorkspaceSet(WorkspaceSet),
    #[serde(rename = "state.upsert")]
    StateUpsert(StateUpsert),
    #[serde(rename = "actor.upsert")]
    ActorUpsert(ActorUpsert),
    #[serde(rename = "project.create")]
    ProjectCreate(ProjectCreate),
    #[serde(rename = "project.set")]
    ProjectSet(ProjectSet),
    /// Tombstones the project (`pm project delete`, AGT-1386): permanent,
    /// like a ticket's [`Payload::Tombstone`]; a later `project.set` or
    /// `project.create` for the same entity folds into the view but never
    /// brings the project back. Re-using the slug takes a fresh
    /// `project.create` under a new project Ulid.
    #[serde(rename = "project.delete")]
    ProjectDelete,
    /// Names one of the project's documents (AGT-1413): binds a `doc_id`
    /// — the entity its `body.edit` ops target — to the design doc or to a
    /// named document, so a replica that pulls the project also learns
    /// where its document edits go.
    #[serde(rename = "project.doc_add")]
    ProjectDocAdd(ProjectDocAdd),
    /// Erases the user-written text of earlier ops on the same entity
    /// (AGT-2427): every replica, and the hub, rewrites each target's
    /// payload with [`Payload::redacted`] — keeping its op id, stamp,
    /// actor and kind, so replay and merge still work — and rebuilds what
    /// it materialized from them. Folds into no view itself. See
    /// [`Redact`].
    #[serde(rename = "redact")]
    Redact(Redact),
}

impl Payload {
    pub fn kind(&self) -> &'static str {
        match self {
            Payload::TicketCreate(_) => "ticket.create",
            Payload::FieldSet(_) => "field.set",
            Payload::LabelAdd(_) => "label.add",
            Payload::LabelRemove(_) => "label.remove",
            Payload::RelationAdd(_) => "relation.add",
            Payload::RelationRemove(_) => "relation.remove",
            Payload::CommentAdd(_) => "comment.add",
            Payload::StateTransition(_) => "state.transition",
            Payload::Claim(_) => "claim",
            Payload::HoldSet(_) => "hold.set",
            Payload::HoldClear => "hold.clear",
            Payload::BodyEdit(_) => "body.edit",
            Payload::Tombstone => "tombstone",
            Payload::WorkspaceSet(_) => "workspace.set",
            Payload::StateUpsert(_) => "state.upsert",
            Payload::ActorUpsert(_) => "actor.upsert",
            Payload::ProjectCreate(_) => "project.create",
            Payload::ProjectSet(_) => "project.set",
            Payload::ProjectDelete => "project.delete",
            Payload::ProjectDocAdd(_) => "project.doc_add",
            Payload::Redact(_) => "redact",
        }
    }

    /// This payload with its user-written text replaced (AGT-2427), or
    /// `None` for a kind that carries none [`Redact`] erases. What is
    /// replaced:
    ///
    /// - a `ticket.create`'s and a `field.set title`'s title, a
    ///   `comment.add`'s body and a `hold.set`'s reason become
    ///   [`REDACTED`] — every other field (state, priority, the hold's
    ///   `by` and `at`, …) is kept, so the op folds exactly as before;
    /// - a `body.edit`'s update becomes [`crate::Body::redacted_update`],
    ///   a valid Loro update that adds nothing, so every build (an older
    ///   one included) imports it as a no-op.
    ///
    /// Idempotent: redacting a redacted payload gives it back unchanged.
    pub fn redacted(&self) -> Option<Payload> {
        Some(match self {
            Payload::TicketCreate(c) => Payload::TicketCreate(TicketCreate {
                title: REDACTED.to_string(),
                ..c.clone()
            }),
            Payload::FieldSet(FieldSet::Title(_)) => {
                Payload::FieldSet(FieldSet::Title(REDACTED.to_string()))
            }
            Payload::CommentAdd(_) => Payload::CommentAdd(CommentAdd {
                body: REDACTED.to_string(),
            }),
            Payload::HoldSet(h) => Payload::HoldSet(HoldSet {
                hold: crate::domain::Hold {
                    reason: REDACTED.to_string(),
                    ..h.hold.clone()
                },
            }),
            Payload::BodyEdit(_) => Payload::BodyEdit(BodyEdit {
                update: crate::body::Body::redacted_update(),
            }),
            _ => return None,
        })
    }

    /// Whether this kind mutates workspace config (the workspace, its
    /// states, its actors) or a project — anything but a ticket or a
    /// document. `entity` is then the workspace or project id, and only
    /// [`crate::config`] folds it.
    pub fn is_config(&self) -> bool {
        matches!(
            self,
            Payload::WorkspaceSet(_)
                | Payload::StateUpsert(_)
                | Payload::ActorUpsert(_)
                | Payload::ProjectCreate(_)
                | Payload::ProjectSet(_)
                | Payload::ProjectDelete
                | Payload::ProjectDocAdd(_)
        )
    }
}

/// What [`Payload::redacted`] writes in place of erased text.
pub const REDACTED: &str = "[redacted]";

/// Most targets one `redact` op may name (AGT-2427). `pm redact` names
/// one op per comment, title, hold reason or description edit, so even a
/// long-lived ticket stays far below it; the bound keeps a hostile op from
/// making every replica rewrite an unbounded set.
pub const MAX_REDACT_TARGETS: usize = 10_000;

/// `redact` (AGT-2427): the op ids whose text to erase. `entity` is the
/// ticket — or, for a project document, the document's `doc_id` — and a
/// target counts only if it is an op of that same entity (one naming
/// another entity's op erases nothing), so a redact is routed, admitted
/// and authorized like any other op on its entity. Targets of a kind
/// [`Payload::redacted`] leaves alone are ignored. The ids themselves are
/// not sensitive: they are what every replica already holds.
///
/// Order-independent like every merge rule: a target that arrives after
/// its redact is stored already redacted, one that arrived before is
/// rewritten in place, and both end the same. Permanent: nothing restores
/// the text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Redact {
    pub targets: Vec<Ulid>,
}

/// A `redact` op that is malformed on its face ([`Op::check_redact`]).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RedactError {
    #[error("redact {op_id} names no targets")]
    NoTargets { op_id: Ulid },
    #[error("redact {op_id} names {count} targets, over the {max} limit")]
    TooManyTargets {
        op_id: Ulid,
        count: usize,
        max: usize,
    },
    #[error("redact {op_id} names itself as a target")]
    SelfTarget { op_id: Ulid },
}

/// Initial scalar fields. Labels, relations, comments and the body follow
/// as their own ops (`pm new` emits `ticket.create` + label ops).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketCreate {
    pub title: String,
    /// Name of the initial workflow state (`triage`).
    pub state: String,
    pub priority: Priority,
    pub project: Option<String>,
    pub repo: Option<String>,
    pub source: Option<Source>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ext: BTreeMap<String, Value>,
}

/// One scalar-field write; every variant is an LWW register on the ticket.
/// Serialized as `{"field": "<name>", "value": …}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "field", content = "value", rename_all = "snake_case")]
pub enum FieldSet {
    Title(String),
    Priority(Priority),
    Project(Option<String>),
    Repo(Option<String>),
    Assignee(Option<ActorId>),
    LinkedGithub(Option<String>),
    LinkedPr(Option<String>),
    Linear(Option<String>),
    Source(Option<Source>),
    Waivers(Vec<Waiver>),
    NotBefore(Option<NotBefore>),
    Parked(Option<Parked>),
    ArchivedAt(Option<Hlc>),
    /// Human number; only the authority issues this (README §Conflict
    /// semantics: numbers are allocated, never merged).
    Number(u64),
    /// One key of the `ext` map; `None` deletes the key.
    Ext {
        key: String,
        value: Option<Value>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelAdd {
    pub label: String,
}

/// Remove a label. `observed` lists the add-tags (op ids) the remover saw,
/// so a concurrent re-add survives (OR-set, add-wins). Read them off the
/// view with [`crate::merge::OrSet::observed`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelRemove {
    pub label: String,
    pub observed: Vec<Ulid>,
}

/// Add a relation; `relation` must have the op's `entity` as one endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationAdd {
    pub relation: Relation,
}

/// Remove a relation; `observed` as in [`LabelRemove`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationRemove {
    pub relation: Relation,
    pub observed: Vec<Ulid>,
}

/// Append a comment. The comment's id, author and hlc are the op's own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentAdd {
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateTransition {
    pub state: String,
}

/// `unstarted → started` with an assignee. **Not a CRDT**: the authority
/// admits it only if the ticket is still unstarted and unassigned (see
/// [`crate::view::TicketView::claim_admissible`]); replicas apply admitted
/// claims as plain LWW writes of `state` and `assignee`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    pub state: String,
    pub assignee: ActorId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldSet {
    pub hold: Hold,
}

/// One text-CRDT update: the bytes of a [`crate::BodyUpdate`] (a Loro
/// update or snapshot, AGT-1338). Opaque to the op log and to pm-hub; the
/// view folds it in with [`crate::Body::apply`].
///
/// On the wire `update` is a base64 string (AGT-1378,
/// [`crate::bytes::base64`]); an op written before that as an array of
/// integers still parses. Op identity is `op_id`, never a hash of this
/// JSON, so the two spellings are the same op.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BodyEdit {
    #[serde(with = "crate::bytes::base64")]
    pub update: Vec<u8>,
}

/// One workspace-config write (`entity` = the workspace id). Scalars are
/// LWW registers; the gate-label set is an OR-set, so its remove cites
/// the add-tags it observed exactly like [`LabelRemove`]; `model_labels`
/// is one register per label, like a ticket's `ext` keys. Serialized as
/// `{"field": "<name>", "value": …}`, the [`FieldSet`] shape.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "field", content = "value", rename_all = "snake_case")]
pub enum WorkspaceSet {
    Prefix(String),
    GateLabelAdd(String),
    GateLabelRemove {
        label: String,
        observed: Vec<Ulid>,
    },
    /// `model_labels[label] = model`; `None` deletes the key.
    ModelLabel {
        label: String,
        model: Option<String>,
    },
    /// The whole ordered list: sections are an ordered template, not a set.
    TemplateSections(Vec<String>),
    StaleDays(u32),
    /// Who owns project design docs (AGT-1406). An additive variant like
    /// the config kinds of AGT-1384: ops already in a log keep their
    /// shape, so [`OP_VERSION`] does not bump.
    DocsOwnedBy(crate::domain::DocsOwner),
}

/// Insert or replace one workflow state, keyed by `name` (`entity` = the
/// workspace id). The record is one LWW register: the later upsert wins
/// whole, since `category` and `position` are never written separately.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateUpsert {
    pub name: String,
    pub category: StateCategory,
    pub position: u32,
}

/// Insert or replace one actor, keyed by `id` (`entity` = the workspace
/// id); `kind` is an LWW register.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorUpsert {
    pub id: ActorId,
    pub kind: ActorKind,
}

/// A project's initial scalars; `entity` is the project's own Ulid and
/// `id` its kebab-case human id (`pm`). Repos follow as `project.set
/// repo_add` ops, the way labels follow a `ticket.create`; named
/// documents as `project.doc_add` ops.
///
/// `doc_id` (AGT-1413) is the design doc's identity, minted with the
/// project so a replica that pulls the create knows where the design
/// doc's `body.edit` ops go. Absent on a create logged before that ticket
/// (the key is omitted, and an old op still parses); such a project gets
/// its design doc from a `project.doc_add` without a `name` instead.
///
/// `kind` (AGT-1488) is fixed here and nowhere else — there is no
/// `project.set` for it. Absent means `project`, and a plain project's
/// create omits the key, so it keeps the bytes it had before `kind`
/// existed; an initiative's create carries `"kind": "initiative"`, which a
/// build without the field (an older hub or replica) ignores, as serde
/// ignores any unknown key here.
///
/// Two replicas creating the same `id` offline mint two Ulids; the
/// authority (the hub, from P3) arbitrates that the way it does ticket
/// numbers — this crate merges, it does not allocate.
///
/// A `parked` status (AGT-1635) is written as `"status": "in-progress"`
/// plus `"parked": true` — see [`ProjectStatus`] and the private
/// `wire` module.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "wire::ProjectCreate", into = "wire::ProjectCreate")]
pub struct ProjectCreate {
    pub id: String,
    pub title: String,
    pub status: ProjectStatus,
    pub parent: Option<String>,
    pub doc_id: Option<Ulid>,
    pub kind: ProjectKind,
}

/// Binds `doc_id` to one of the project's documents (`entity` = the
/// project's Ulid): the design doc when `name` is absent, else the named
/// document `name`. Each document slot keeps the *earliest* eligible
/// binding it has seen (by stamp, then `doc_id`; one stamped before the
/// project's create counts only if its creator made it, AGT-1464) — a
/// document's identity is fixed once made, and two replicas that add the
/// same name offline converge on one of the two ids
/// ([`crate::config::DocClaims`]). `name` must be
/// [`crate::ids::is_safe_doc_name`] (checked at every ingest path).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectDocAdd {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub doc_id: Ulid,
}

/// One project-metadata write; scalars are LWW registers and `repos` an
/// OR-set (remove cites observed add-tags, as [`LabelRemove`]).
/// Serialized as `{"field": "<name>", "value": …}`; a `parked` status
/// (AGT-1635) as `{"field": "status", "value": "in-progress", "parked":
/// true}` — see [`ProjectStatus`] and the private `wire` module.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "wire::ProjectSet", into = "wire::ProjectSet")]
pub enum ProjectSet {
    Title(String),
    Status(ProjectStatus),
    Parent(Option<String>),
    RepoAdd(String),
    RepoRemove { repo: String, observed: Vec<Ulid> },
}

/// The wire shapes of [`ProjectCreate`] and [`ProjectSet`] (AGT-1635).
///
/// A build before `parked` cannot decode it as a status (serde refuses an
/// unknown variant, which would fail the op at an older hub's push and an
/// older replica's whole pull). So a status of `parked` is written as the
/// `in-progress` it reads as on such a build, plus a sibling
/// `"parked": true` key that build ignores — the posture project `kind`
/// took (AGT-1488 AC6). Every other status, and every op without the key,
/// keeps the exact bytes it had before. Reading, `"parked": true` makes
/// the status `parked`; a literal `"parked"` value is read too.
mod wire {
    use serde::{Deserialize, Serialize};
    use ulid::Ulid;

    use crate::domain::{ProjectKind, ProjectStatus};

    fn is_false(b: &bool) -> bool {
        !*b
    }

    /// `status` as an older build can read it, and the flag that restores
    /// `parked` on this one.
    fn split(status: ProjectStatus) -> (ProjectStatus, bool) {
        match status {
            ProjectStatus::Parked => (ProjectStatus::InProgress, true),
            other => (other, false),
        }
    }

    fn join(status: ProjectStatus, parked: bool) -> ProjectStatus {
        if parked {
            ProjectStatus::Parked
        } else {
            status
        }
    }

    #[derive(Serialize, Deserialize)]
    pub(super) struct ProjectCreate {
        id: String,
        title: String,
        status: ProjectStatus,
        parent: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        doc_id: Option<Ulid>,
        #[serde(default, skip_serializing_if = "ProjectKind::is_project")]
        kind: ProjectKind,
        #[serde(default, skip_serializing_if = "is_false")]
        parked: bool,
    }

    impl From<super::ProjectCreate> for ProjectCreate {
        fn from(c: super::ProjectCreate) -> Self {
            let (status, parked) = split(c.status);
            ProjectCreate {
                id: c.id,
                title: c.title,
                status,
                parent: c.parent,
                doc_id: c.doc_id,
                kind: c.kind,
                parked,
            }
        }
    }

    impl From<ProjectCreate> for super::ProjectCreate {
        fn from(c: ProjectCreate) -> Self {
            super::ProjectCreate {
                id: c.id,
                title: c.title,
                status: join(c.status, c.parked),
                parent: c.parent,
                doc_id: c.doc_id,
                kind: c.kind,
            }
        }
    }

    /// [`super::ProjectSet`]'s `{"field", "value"}` pair, verbatim.
    #[derive(Serialize, Deserialize)]
    #[serde(tag = "field", content = "value", rename_all = "snake_case")]
    enum Field {
        Title(String),
        Status(ProjectStatus),
        Parent(Option<String>),
        RepoAdd(String),
        RepoRemove { repo: String, observed: Vec<Ulid> },
    }

    #[derive(Serialize, Deserialize)]
    pub(super) struct ProjectSet {
        #[serde(flatten)]
        field: Field,
        #[serde(default, skip_serializing_if = "is_false")]
        parked: bool,
    }

    impl From<super::ProjectSet> for ProjectSet {
        fn from(set: super::ProjectSet) -> Self {
            use super::ProjectSet as S;
            let mut parked = false;
            let field = match set {
                S::Title(v) => Field::Title(v),
                S::Status(v) => {
                    let (status, flag) = split(v);
                    parked = flag;
                    Field::Status(status)
                }
                S::Parent(v) => Field::Parent(v),
                S::RepoAdd(v) => Field::RepoAdd(v),
                S::RepoRemove { repo, observed } => Field::RepoRemove { repo, observed },
            };
            ProjectSet { field, parked }
        }
    }

    impl From<ProjectSet> for super::ProjectSet {
        fn from(set: ProjectSet) -> Self {
            use super::ProjectSet as S;
            match set.field {
                Field::Title(v) => S::Title(v),
                // The flag means something only on a status write.
                Field::Status(v) => S::Status(join(v, set.parked)),
                Field::Parent(v) => S::Parent(v),
                Field::RepoAdd(v) => S::RepoAdd(v),
                Field::RepoRemove { repo, observed } => S::RepoRemove { repo, observed },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::RelationKind;

    fn op(payload: Payload) -> Op {
        Op::new(
            Ulid::new(),
            Hlc::new(5, 1),
            ActorId::new("matt"),
            Ulid::new(),
            payload,
        )
    }

    /// AGT-1467: a `body.edit` over the bound is refused; at the bound,
    /// and every other kind, passes.
    #[test]
    fn body_edits_are_size_bounded() {
        let edit = |len: usize| {
            op(Payload::BodyEdit(BodyEdit {
                update: vec![0; len],
            }))
        };
        assert_eq!(edit(MAX_BODY_EDIT_BYTES).check_size(), Ok(()));
        assert_eq!(edit(0).check_size(), Ok(()));
        let e = edit(MAX_BODY_EDIT_BYTES + 1).check_size().unwrap_err();
        assert_eq!(
            e,
            OpTooLarge {
                kind: "body.edit",
                what: "update",
                bytes: MAX_BODY_EDIT_BYTES + 1,
                max: MAX_BODY_EDIT_BYTES
            }
        );
        assert!(e.to_string().contains("body.edit update"), "{e}");
        for other in all_kinds() {
            if !matches!(other.payload, Payload::BodyEdit(_)) {
                assert_eq!(other.check_size(), Ok(()), "{}", other.kind());
            }
        }
    }

    /// AGT-1482: every other kind is bounded by its payload's JSON size,
    /// measured exactly as `serde_json` writes it.
    #[test]
    fn every_other_payload_is_size_bounded() {
        let comment = |len: usize| {
            op(Payload::CommentAdd(CommentAdd {
                body: "x".repeat(len),
            }))
        };
        let json_len = |o: &Op| serde_json::to_vec(&o.payload).unwrap().len();
        // `{"kind":"comment.add","payload":{"body":"…"}}` around the body.
        let overhead = json_len(&comment(0));
        let at_bound = comment(MAX_OP_PAYLOAD_BYTES - overhead);
        assert_eq!(json_len(&at_bound), MAX_OP_PAYLOAD_BYTES);
        assert_eq!(at_bound.check_size(), Ok(()));
        let e = comment(MAX_OP_PAYLOAD_BYTES - overhead + 1)
            .check_size()
            .unwrap_err();
        assert_eq!(
            e,
            OpTooLarge {
                kind: "comment.add",
                what: "payload",
                bytes: MAX_OP_PAYLOAD_BYTES + 1,
                max: MAX_OP_PAYLOAD_BYTES
            }
        );
        assert!(e.to_string().contains("comment.add payload"), "{e}");
        // Other shapes too: a title, an ext value, a hold reason, a label.
        let big = "y".repeat(MAX_OP_PAYLOAD_BYTES);
        for o in [
            op(Payload::FieldSet(FieldSet::Title(big.clone()))),
            op(Payload::FieldSet(FieldSet::Ext {
                key: "k".into(),
                value: Some(Value::String(big.clone())),
            })),
            op(Payload::HoldSet(HoldSet {
                hold: Hold {
                    reason: big.clone(),
                    by: ActorId::new("m"),
                    at: Hlc::new(5, 1),
                },
            })),
            op(Payload::LabelAdd(LabelAdd { label: big.clone() })),
        ] {
            assert_eq!(o.check_size().unwrap_err().what, "payload", "{}", o.kind());
        }
    }

    /// AGT-1482: stamps carried in payloads are range-checked, and
    /// skew-checked against the receiver's clock like the op's own stamp
    /// — not against the op (a vault import's archive month may postdate
    /// its op).
    #[test]
    fn payload_stamps_are_range_and_skew_checked() {
        use crate::hlc::MAX_FUTURE_SKEW_MS as DAY;
        let at = |op_wall: u64, payload: Payload| {
            Op::new(
                Ulid::new(),
                Hlc::new(op_wall, 0),
                ActorId::new("matt"),
                Ulid::new(),
                payload,
            )
        };
        let archived = |h: Hlc| Payload::FieldSet(FieldSet::ArchivedAt(Some(h)));
        let hold = |h: Hlc| {
            Payload::HoldSet(HoldSet {
                hold: Hold {
                    reason: "r".into(),
                    by: ActorId::new("m"),
                    at: h,
                },
            })
        };
        const NOW: u64 = 1_790_000_000_000;
        for (field, make) in [
            ("archived_at", &archived as &dyn Fn(Hlc) -> Payload),
            ("hold.at", &hold),
        ] {
            // The op's own stamp, an older one, one later than its op (an
            // imported archive month), one at the bound: fine.
            for ok in [
                Hlc::new(NOW - 90 * DAY, 0),
                Hlc::new(0, 0),
                Hlc::new(NOW - DAY, 3),
                Hlc::new(NOW + DAY, 7),
            ] {
                assert_eq!(
                    at(NOW - 90 * DAY, make(ok)).check_payload_stamps(NOW, DAY),
                    Ok(()),
                    "{ok}"
                );
            }
            let o = at(NOW, make(Hlc::new(NOW + DAY + 1, 0)));
            assert_eq!(
                o.check_payload_stamps(NOW, DAY),
                Err(StampError::PayloadFarFuture {
                    field,
                    wall_ms: NOW + DAY + 1,
                    now_ms: NOW,
                    max_skew_ms: DAY
                })
            );
            // A wider window (a pull's) admits it.
            assert_eq!(o.check_payload_stamps(NOW, 2 * DAY), Ok(()));
            for bad in [
                Hlc::new(u64::MAX, 0),
                Hlc::new(crate::MAX_WALL_MS + 1, 0),
                Hlc::new(5, u32::MAX),
            ] {
                let e = at(NOW, make(bad))
                    .check_payload_stamps(u64::MAX, DAY)
                    .unwrap_err();
                assert!(
                    matches!(e, StampError::PayloadOutOfRange { field: f, .. } if f == field),
                    "{bad}: {e}"
                );
                assert!(e.to_string().contains(field), "{e}");
            }
        }
        // `archived_at: null` and every stamp-free kind carry none.
        assert_eq!(
            at(NOW, Payload::FieldSet(FieldSet::ArchivedAt(None))).payload_stamps(),
            []
        );
        for o in all_kinds() {
            let expected = usize::from(matches!(o.payload, Payload::HoldSet(_)));
            assert_eq!(o.payload_stamps().len(), expected, "{}", o.kind());
            assert_eq!(o.check_payload_stamps(NOW, DAY), Ok(()), "{}", o.kind());
        }
    }

    fn all_kinds() -> Vec<Op> {
        let other = Ulid::new();
        let ticket = Ulid::new();
        let relation = Relation {
            kind: RelationKind::Blocks,
            from: ticket,
            to: other,
        };
        vec![
            op(Payload::TicketCreate(TicketCreate {
                title: "t".into(),
                state: "triage".into(),
                priority: Priority::Medium,
                project: Some("pm".into()),
                repo: None,
                source: None,
                ext: [("x".to_string(), Value::Bool(true))].into(),
            })),
            op(Payload::FieldSet(FieldSet::Title("new".into()))),
            op(Payload::FieldSet(FieldSet::Ext {
                key: "k".into(),
                value: None,
            })),
            op(Payload::LabelAdd(LabelAdd { label: "l".into() })),
            op(Payload::LabelRemove(LabelRemove {
                label: "l".into(),
                observed: vec![Ulid::new()],
            })),
            op(Payload::RelationAdd(RelationAdd { relation })),
            op(Payload::RelationRemove(RelationRemove {
                relation,
                observed: vec![],
            })),
            op(Payload::CommentAdd(CommentAdd { body: "c".into() })),
            op(Payload::StateTransition(StateTransition {
                state: "done".into(),
            })),
            op(Payload::Claim(Claim {
                state: "in-progress".into(),
                assignee: ActorId::new("matt"),
            })),
            op(Payload::HoldSet(HoldSet {
                hold: Hold {
                    reason: "r".into(),
                    by: ActorId::new("matt"),
                    at: Hlc::new(5, 1),
                },
            })),
            op(Payload::HoldClear),
            op(Payload::BodyEdit(BodyEdit {
                update: vec![1, 2, 3],
            })),
            op(Payload::Tombstone),
            op(Payload::WorkspaceSet(WorkspaceSet::Prefix("AGT".into()))),
            op(Payload::WorkspaceSet(WorkspaceSet::GateLabelRemove {
                label: "manual".into(),
                observed: vec![Ulid::new()],
            })),
            op(Payload::WorkspaceSet(WorkspaceSet::ModelLabel {
                label: "model:fable-5".into(),
                model: None,
            })),
            op(Payload::StateUpsert(StateUpsert {
                name: "triage".into(),
                category: StateCategory::Unstarted,
                position: 0,
            })),
            op(Payload::ActorUpsert(ActorUpsert {
                id: ActorId::new("claude:pm-build"),
                kind: ActorKind::Agent,
            })),
            op(Payload::ProjectCreate(ProjectCreate {
                kind: Default::default(),
                id: "pm".into(),
                title: "pm".into(),
                status: ProjectStatus::InProgress,
                parent: None,
                doc_id: Some(Ulid::new()),
            })),
            op(Payload::ProjectSet(ProjectSet::RepoRemove {
                repo: "OpenThinkAi/pm".into(),
                observed: vec![],
            })),
            op(Payload::ProjectDocAdd(ProjectDocAdd {
                name: Some("notes".into()),
                doc_id: Ulid::new(),
            })),
            op(Payload::Redact(Redact {
                targets: vec![Ulid::new()],
            })),
        ]
    }

    /// AGT-2427: redacting replaces only the user-written text, keeps the
    /// envelope and every other field, is idempotent, and leaves kinds
    /// without such text alone.
    #[test]
    fn redacting_blanks_text_and_keeps_everything_else() {
        let mut redactable = 0;
        for o in all_kinds() {
            let Some(r) = o.redacted() else {
                assert!(
                    !matches!(
                        o.payload,
                        Payload::TicketCreate(_)
                            | Payload::FieldSet(FieldSet::Title(_))
                            | Payload::CommentAdd(_)
                            | Payload::HoldSet(_)
                            | Payload::BodyEdit(_)
                    ),
                    "{} should be redactable",
                    o.kind()
                );
                continue;
            };
            redactable += 1;
            assert_eq!(
                (r.op_id, r.hlc, &r.actor, r.entity, r.kind(), r.version),
                (o.op_id, o.hlc, &o.actor, o.entity, o.kind(), o.version)
            );
            assert_eq!(r.redacted().as_ref(), Some(&r), "idempotent: {}", o.kind());
            let json = serde_json::to_string(&r).unwrap();
            assert_eq!(serde_json::from_str::<Op>(&json).unwrap(), r);
            match (&o.payload, &r.payload) {
                (Payload::TicketCreate(a), Payload::TicketCreate(b)) => {
                    assert_eq!(b.title, REDACTED);
                    assert_eq!(
                        (&a.state, a.priority, &a.ext),
                        (&b.state, b.priority, &b.ext)
                    );
                }
                (Payload::FieldSet(_), Payload::FieldSet(FieldSet::Title(t))) => {
                    assert_eq!(t, REDACTED)
                }
                (Payload::CommentAdd(_), Payload::CommentAdd(c)) => assert_eq!(c.body, REDACTED),
                (Payload::HoldSet(a), Payload::HoldSet(b)) => {
                    assert_eq!(b.hold.reason, REDACTED);
                    assert_eq!((&a.hold.by, a.hold.at), (&b.hold.by, b.hold.at));
                }
                (Payload::BodyEdit(_), Payload::BodyEdit(b)) => {
                    assert_eq!(b.update, crate::Body::redacted_update())
                }
                (a, b) => panic!("{a:?} redacted to {b:?}"),
            }
        }
        assert_eq!(redactable, 5);
    }

    /// AGT-2427: a redacted `body.edit` imports as a no-op into an empty
    /// document and into one with text, and is the same bytes every time.
    #[test]
    fn a_redacted_body_update_is_a_deterministic_no_op() {
        let blank = crate::Body::redacted_update();
        assert_eq!(blank, crate::Body::redacted_update());
        let mut empty = crate::Body::new();
        empty
            .apply(&crate::BodyUpdate::from_bytes(blank.clone()))
            .unwrap();
        assert_eq!(empty.text(), "");
        let mut full = crate::Body::new();
        full.diff_from_text("secret\n").unwrap();
        assert!(
            !full
                .apply_awaiting(&crate::BodyUpdate::from_bytes(blank))
                .unwrap()
        );
        assert_eq!(full.text(), "secret\n");
    }

    /// AGT-2427: a redact must name at least one target, not too many,
    /// and not itself.
    #[test]
    fn redact_targets_are_checked() {
        let redact = |targets: Vec<Ulid>| op(Payload::Redact(Redact { targets }));
        assert_eq!(redact(vec![Ulid::new()]).check_redact(), Ok(()));
        assert!(matches!(
            redact(vec![]).check_redact(),
            Err(RedactError::NoTargets { .. })
        ));
        assert!(matches!(
            redact(vec![Ulid::new(); MAX_REDACT_TARGETS + 1]).check_redact(),
            Err(RedactError::TooManyTargets { .. })
        ));
        let mut own = redact(vec![]);
        own.payload = Payload::Redact(Redact {
            targets: vec![own.op_id],
        });
        assert!(matches!(
            own.check_redact(),
            Err(RedactError::SelfTarget { .. })
        ));
        for o in all_kinds() {
            if !matches!(o.payload, Payload::Redact(_)) {
                assert_eq!(o.check_redact(), Ok(()), "{}", o.kind());
            }
        }
    }

    #[test]
    fn every_kind_round_trips_and_carries_its_kind_string() {
        let expected = [
            "ticket.create",
            "field.set",
            "field.set",
            "label.add",
            "label.remove",
            "relation.add",
            "relation.remove",
            "comment.add",
            "state.transition",
            "claim",
            "hold.set",
            "hold.clear",
            "body.edit",
            "tombstone",
            "workspace.set",
            "workspace.set",
            "workspace.set",
            "state.upsert",
            "actor.upsert",
            "project.create",
            "project.set",
            "project.doc_add",
            "redact",
        ];
        let ops = all_kinds();
        assert_eq!(ops.len(), expected.len());
        for (op, kind) in ops.into_iter().zip(expected) {
            assert_eq!(op.kind(), kind);
            let json = serde_json::to_value(&op).unwrap();
            assert_eq!(json["kind"], kind, "{json}");
            assert_eq!(json["version"], OP_VERSION);
            let back: Op = serde_json::from_value(json).unwrap();
            assert_eq!(back, op);
        }
    }

    /// AGT-1384: the config kinds share `field.set`'s `{field, value}`
    /// payload shape, and only they answer `is_config`.
    #[test]
    fn config_kinds_use_the_field_value_shape() {
        let ops = all_kinds();
        let (tickets, config): (Vec<_>, Vec<_>) = ops.iter().partition(|o| !o.payload.is_config());
        assert_eq!(tickets.len(), 15);
        assert_eq!(config.len(), 8);

        let json =
            serde_json::to_value(op(Payload::WorkspaceSet(WorkspaceSet::StaleDays(30)))).unwrap();
        assert_eq!(
            json["payload"],
            serde_json::json!({"field": "stale_days", "value": 30})
        );
        let owned = op(Payload::WorkspaceSet(WorkspaceSet::DocsOwnedBy(
            crate::domain::DocsOwner::Pm,
        )));
        let json = serde_json::to_value(&owned).unwrap();
        assert_eq!(
            json["payload"],
            serde_json::json!({"field": "docs_owned_by", "value": "pm"})
        );
        assert_eq!(json["version"], OP_VERSION, "additive: no version bump");
        assert_eq!(serde_json::from_value::<Op>(json).unwrap(), owned);
        let json = serde_json::to_value(op(Payload::ProjectSet(ProjectSet::RepoRemove {
            repo: "OpenThinkAi/pm".into(),
            observed: vec![],
        })))
        .unwrap();
        assert_eq!(
            json["payload"],
            serde_json::json!({"field": "repo_remove", "value": {"repo": "OpenThinkAi/pm", "observed": []}})
        );
        let json = serde_json::to_value(op(Payload::ProjectSet(ProjectSet::Status(
            ProjectStatus::Complete,
        ))))
        .unwrap();
        assert_eq!(
            json["payload"],
            serde_json::json!({"field": "status", "value": "complete"}),
            "project status keeps its kebab-case frontmatter spelling"
        );
    }

    /// AGT-1413: a create logged before `doc_id` existed still parses,
    /// and one without it omits the key; a design-doc `project.doc_add`
    /// omits `name`.
    #[test]
    fn doc_identity_fields_are_optional_on_the_wire() {
        let legacy = serde_json::json!({
            "id": "pm", "title": "pm", "status": "in-progress", "parent": null
        });
        let create: ProjectCreate = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(create.doc_id, None);
        assert_eq!(serde_json::to_value(&create).unwrap(), legacy);

        let doc_id = Ulid::new();
        let design = ProjectDocAdd { name: None, doc_id };
        assert_eq!(
            serde_json::to_value(&design).unwrap(),
            serde_json::json!({"doc_id": doc_id.to_string()})
        );
        let back: ProjectDocAdd =
            serde_json::from_value(serde_json::json!({"doc_id": doc_id.to_string()})).unwrap();
        assert_eq!(back, design);
    }

    /// AGT-1488: a create without `kind` (every create logged before it)
    /// decodes as a plain project, and a plain project's create omits the
    /// key; an initiative's create carries it.
    #[test]
    fn project_kind_is_optional_on_the_wire() {
        let legacy = serde_json::json!({
            "id": "pm", "title": "pm", "status": "in-progress", "parent": null
        });
        let create: ProjectCreate = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(create.kind, ProjectKind::Project);
        assert_eq!(serde_json::to_value(&create).unwrap(), legacy);

        let initiative = ProjectCreate {
            kind: ProjectKind::Initiative,
            ..create
        };
        let json = serde_json::to_value(&initiative).unwrap();
        assert_eq!(json["kind"], "initiative");
        let back: ProjectCreate = serde_json::from_value(json).unwrap();
        assert_eq!(back, initiative);
    }

    /// AGT-1635: `parked` goes on the wire as `in-progress` plus
    /// `"parked": true`, on a `project.set` and a `project.create` alike,
    /// and reads back as `parked`; every other status keeps its bytes.
    #[test]
    fn parked_rides_beside_an_in_progress_status() {
        let set = op(Payload::ProjectSet(ProjectSet::Status(
            ProjectStatus::Parked,
        )));
        let json = serde_json::to_value(&set).unwrap();
        assert_eq!(
            json["payload"],
            serde_json::json!({"field": "status", "value": "in-progress", "parked": true})
        );
        assert_eq!(serde_json::from_value::<Op>(json).unwrap(), set);
        // A literal `parked` value (never written, but valid) reads too.
        let literal: ProjectSet =
            serde_json::from_value(serde_json::json!({"field": "status", "value": "parked"}))
                .unwrap();
        assert_eq!(literal, ProjectSet::Status(ProjectStatus::Parked));
        for status in [
            ProjectStatus::InProgress,
            ProjectStatus::Complete,
            ProjectStatus::Abandoned,
        ] {
            let json = serde_json::to_value(ProjectSet::Status(status)).unwrap();
            assert_eq!(
                json,
                serde_json::json!({"field": "status", "value": status.as_str()})
            );
        }
        // The flag means nothing beside any other field.
        let title: ProjectSet = serde_json::from_value(
            serde_json::json!({"field": "title", "value": "t", "parked": true}),
        )
        .unwrap();
        assert_eq!(title, ProjectSet::Title("t".into()));

        let create = ProjectCreate {
            id: "api-router".into(),
            title: "api-router".into(),
            status: ProjectStatus::Parked,
            parent: None,
            doc_id: None,
            kind: ProjectKind::Project,
        };
        let json = serde_json::to_value(&create).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "id": "api-router", "title": "api-router", "status": "in-progress",
                "parent": null, "parked": true
            })
        );
        assert_eq!(
            serde_json::from_value::<ProjectCreate>(json).unwrap(),
            create
        );
    }

    /// AGT-1635 AC1: a `parked` write still decodes on a build whose
    /// `ProjectStatus` has no `parked` (an older hub or replica) — as
    /// `in-progress`, the unknown key ignored, the AGT-1488 AC6 posture —
    /// instead of failing the op (and with it the old replica's pull).
    /// `OldProjectSet` / `OldProjectCreate` are that build's types,
    /// verbatim.
    #[test]
    fn a_parked_write_decodes_on_a_build_without_parked() {
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(rename_all = "kebab-case")]
        #[allow(dead_code)] // only some variants are decoded below
        enum OldProjectStatus {
            InProgress,
            Complete,
            Abandoned,
        }
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(tag = "field", content = "value", rename_all = "snake_case")]
        #[allow(dead_code)]
        enum OldProjectSet {
            Title(String),
            Status(OldProjectStatus),
            Parent(Option<String>),
            RepoAdd(String),
            RepoRemove { repo: String, observed: Vec<Ulid> },
        }
        #[derive(Debug, PartialEq, Deserialize)]
        struct OldProjectCreate {
            id: String,
            title: String,
            status: OldProjectStatus,
            parent: Option<String>,
            #[serde(default)]
            doc_id: Option<Ulid>,
        }
        #[derive(Debug, Deserialize)]
        #[serde(tag = "kind", content = "payload")]
        enum OldPayload {
            #[serde(rename = "project.create")]
            ProjectCreate(OldProjectCreate),
            #[serde(rename = "project.set")]
            ProjectSet(OldProjectSet),
        }
        #[derive(Debug, Deserialize)]
        struct OldOp {
            #[serde(flatten)]
            payload: OldPayload,
        }

        let set = op(Payload::ProjectSet(ProjectSet::Status(
            ProjectStatus::Parked,
        )));
        let old: OldOp = serde_json::from_value(serde_json::to_value(&set).unwrap()).unwrap();
        let OldPayload::ProjectSet(old) = old.payload else {
            panic!("decoded as another kind");
        };
        assert_eq!(old, OldProjectSet::Status(OldProjectStatus::InProgress));

        let create = op(Payload::ProjectCreate(ProjectCreate {
            id: "p".into(),
            title: "P".into(),
            status: ProjectStatus::Parked,
            parent: None,
            doc_id: None,
            kind: ProjectKind::Project,
        }));
        let old: OldOp = serde_json::from_value(serde_json::to_value(&create).unwrap()).unwrap();
        let OldPayload::ProjectCreate(old) = old.payload else {
            panic!("decoded as another kind");
        };
        assert_eq!(old.status, OldProjectStatus::InProgress);
        assert_eq!((old.id.as_str(), old.title.as_str()), ("p", "P"));
        assert_eq!((old.parent, old.doc_id), (None, None));
    }

    /// AGT-1488 AC6: an initiative's `project.create` still decodes on a
    /// build whose `ProjectCreate` has no `kind` (the hub deployed before
    /// this field, an older replica) — the unknown key is ignored, so no
    /// hub deploy has to precede it. `OldProjectCreate` is that build's
    /// struct, verbatim.
    #[test]
    fn a_create_with_kind_decodes_without_the_field() {
        #[derive(Debug, PartialEq, Deserialize)]
        struct OldProjectCreate {
            id: String,
            title: String,
            status: ProjectStatus,
            parent: Option<String>,
            #[serde(default)]
            doc_id: Option<Ulid>,
        }
        #[derive(Debug, Deserialize)]
        #[serde(tag = "kind", content = "payload")]
        enum OldPayload {
            #[serde(rename = "project.create")]
            ProjectCreate(OldProjectCreate),
        }
        #[derive(Debug, Deserialize)]
        struct OldOp {
            #[serde(flatten)]
            payload: OldPayload,
        }

        let doc_id = Ulid::new();
        let op = op(Payload::ProjectCreate(ProjectCreate {
            id: "q4".into(),
            title: "Q4".into(),
            status: ProjectStatus::InProgress,
            parent: None,
            doc_id: Some(doc_id),
            kind: ProjectKind::Initiative,
        }));
        let json = serde_json::to_value(&op).unwrap();
        assert_eq!(json["payload"]["kind"], "initiative");
        let old: OldOp = serde_json::from_value(json.clone()).unwrap();
        let OldPayload::ProjectCreate(old) = old.payload;
        assert_eq!(
            old,
            OldProjectCreate {
                id: "q4".into(),
                title: "Q4".into(),
                status: ProjectStatus::InProgress,
                parent: None,
                doc_id: Some(doc_id),
            }
        );
        // And the current build reads it back whole.
        let back: Op = serde_json::from_value(json).unwrap();
        assert_eq!(back, op);
    }

    #[test]
    fn envelope_has_the_documented_keys() {
        let json = serde_json::to_value(op(Payload::FieldSet(FieldSet::Priority(Priority::High))))
            .unwrap();
        let keys: Vec<&str> = json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "actor", "entity", "hlc", "kind", "op_id", "payload", "version"
            ]
        );
        assert_eq!(
            json["payload"],
            serde_json::json!({"field": "priority", "value": "high"})
        );
    }

    /// AGT-1378: the update travels as base64, and the array form every op
    /// log and backup carried before that still reads as the same op.
    #[test]
    fn body_edit_update_is_base64_on_the_wire_and_reads_the_legacy_array() {
        let op = op(Payload::BodyEdit(BodyEdit {
            update: b"loro".to_vec(),
        }));
        let json = serde_json::to_value(&op).unwrap();
        assert_eq!(json["payload"], serde_json::json!({"update": "bG9ybw=="}));

        let mut legacy = json.clone();
        legacy["payload"] = serde_json::json!({"update": [108, 111, 114, 111]});
        let back: Op = serde_json::from_value(legacy).unwrap();
        assert_eq!(back, op);
    }

    #[test]
    fn unit_kinds_omit_the_payload_key() {
        let json = serde_json::to_value(op(Payload::Tombstone)).unwrap();
        assert!(json.get("payload").is_none(), "{json}");
        let back: Op = serde_json::from_value(json).unwrap();
        assert_eq!(back.payload, Payload::Tombstone);
    }
}
